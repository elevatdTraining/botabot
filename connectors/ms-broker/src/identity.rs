//! Whose session is this? Actor token -> kagent session -> the person who created it.
//!
//! A port of `lab/git-broker/identity.go`. Substrate's egress puts a signed actor token for the
//! calling session on each request, outside the sandbox. kagent's AgentIdentityService verifies
//! it (audience `kagent-agent-info`, signed by Substrate, bound to a live session) and names the
//! session and agent. The session's creator comes from kagent's session list, read with the
//! broker's own service-account token (audience `kagent-invocation`). Creators never change, so
//! each is looked up once; an actor token's answer is cached until it expires, at most 5 minutes.
//!
//! kagent speaks gRPC-Web here; the few messages involved are encoded by hand ([`pb`]), with the
//! field numbers noted beside each.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

/// Who a request is for: the kagent session it came from, who created that session (their Entra
/// object id), the agent running it (`namespace/name`), and whether the creator is a person or an
/// ember's agent user. [`Identity::owner`] knows no embers and always says [`OwnerKind::Person`];
/// [`crate::Broker::resolve`] sets the kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub session: String,
    pub creator: String,
    pub agent: String,
    pub kind: OwnerKind,
}

/// Whose a session is: a person's, or an ember's (its name), when the creator's oid is that
/// ember's agent user. An ember's session never gets a person's token, nor a person's an ember's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OwnerKind {
    Person,
    Ember(String),
}

/// Why a request has no owner. Each maps to one answer at the gateway.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityError {
    /// No actor token on the request (or not JWT-shaped): 401.
    NoActor,
    /// kagent didn't accept the actor token, or it can't be read: 401.
    Rejected(String),
    /// The session's creator isn't someone signed in with our Entra ID: 403.
    NotAPerson(String),
    /// kagent couldn't be reached, or failed: 502.
    Unreachable(String),
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IdentityError::NoActor => f.write_str("no session identity on this request"),
            IdentityError::Rejected(m) | IdentityError::NotAPerson(m) | IdentityError::Unreachable(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for IdentityError {}

/// Resolves actor tokens to [`Owner`]s through kagent.
pub struct Identity {
    kagent_url: String,
    sa_token_file: String,
    issuer: String,
    http: reqwest::Client,
    /// sha256(actor token) -> (owner, until when the answer may be reused).
    owners: Mutex<HashMap<String, (Owner, Instant)>>,
    /// (agent `namespace/name`, session id) -> creator (kagent's user id), for every session
    /// seen: per agent, so a session found under one agent is never taken for another's.
    creators: Mutex<HashMap<(String, String), String>>,
}

const MAX_REPLY: usize = 8 << 20;

impl Identity {
    /// `kagent_url`: the controller (`KAGENT_URL`); `sa_token_file`: the broker's own kagent
    /// credential, reread on each use (kubelet rotates it); `issuer`: the Entra issuer a session's
    /// creator must have signed in with.
    pub fn new(kagent_url: &str, sa_token_file: &str, issuer: &str) -> Identity {
        Identity {
            kagent_url: kagent_url.trim_end_matches('/').to_string(),
            sa_token_file: sa_token_file.to_string(),
            issuer: issuer.to_string(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .build()
                .expect("reqwest client"),
            owners: Mutex::new(HashMap::new()),
            creators: Mutex::new(HashMap::new()),
        }
    }

    /// Whose session `actor_token` (the bare token, no `Bearer `) belongs to.
    pub async fn owner(&self, actor_token: &str) -> Result<Owner, IdentityError> {
        let token = actor_token.trim();
        if token.is_empty() || !token.contains('.') {
            return Err(IdentityError::NoActor);
        }
        let key = hex::encode(Sha256::digest(token.as_bytes()));
        if let Some((o, until)) = self.owners.lock().unwrap().get(&key)
            && Instant::now() < *until
        {
            return Ok(o.clone());
        }
        let until = token_expiry(token).map_err(IdentityError::Rejected)?;
        let owner = self.get_session(token).await?;
        let mut owners = self.owners.lock().unwrap();
        let now = Instant::now();
        owners.retain(|_, (_, u)| now < *u); // drop expired entries while we're here
        owners.insert(key, (owner.clone(), until));
        Ok(owner)
    }

    /// Two steps: kagent verifies the actor token and names the session and agent; then the
    /// session's creator, from kagent's session list.
    async fn get_session(&self, token: &str) -> Result<Owner, IdentityError> {
        let reply =
            self.grpc_web("AgentIdentityService/ResolveAgentIdentity", token, &[]).await.map_err(|e| match e {
                GrpcError::Status(s) => IdentityError::Rejected(format!("kagent didn't accept the session token: {s}")),
                GrpcError::Transport(s) => IdentityError::Unreachable(format!("could not reach kagent: {s}")),
            })?;
        // ResolveAgentIdentityResponse { AgentIdentity agent = 1; string session_id = 2; }
        // AgentIdentity { string namespace = 1; string name = 2; }
        let agent = pb::field(&reply, 1);
        let session = String::from_utf8_lossy(pb::field(&reply, 2)).into_owned();
        let ns = String::from_utf8_lossy(pb::field(agent, 1)).into_owned();
        let name = String::from_utf8_lossy(pb::field(agent, 2)).into_owned();
        if session.is_empty() || ns.is_empty() {
            return Err(IdentityError::Rejected("kagent's answer names no session".into()));
        }
        let creator = self.creator_of(&session, &ns, &name).await?;
        let creator = person_from_creator(&creator, &self.issuer)?;
        Ok(Owner { session, creator, agent: format!("{ns}/{name}"), kind: OwnerKind::Person })
    }

    /// The person (Entra oid) who created `session` of `agent` (`namespace/name`), from kagent's
    /// session list: for callers that name the session themselves (delegate-mcp, from the headers
    /// the broker's own ext_authz set). A session that isn't that agent's isn't found.
    pub(crate) async fn person_of(&self, session: &str, agent: &str) -> Result<String, IdentityError> {
        let (ns, name) = agent
            .split_once('/')
            .ok_or_else(|| IdentityError::NotAPerson(format!("{agent:?} is not namespace/name")))?;
        let creator = self.creator_of(session, ns, name).await?;
        person_from_creator(&creator, &self.issuer)
    }

    pub(crate) async fn creator_of(&self, session: &str, ns: &str, name: &str) -> Result<String, IdentityError> {
        let agent = format!("{ns}/{name}");
        let key = (agent, session.to_string());
        if let Some(c) = self.creators.lock().unwrap().get(&key) {
            return Ok(c.clone());
        }
        let mut found = None;
        self.list_sessions(ns, name, |id, _| {
            if id == session {
                found = Some(());
            }
            found.is_some()
        })
        .await?;
        match (found, self.creators.lock().unwrap().get(&key)) {
            (Some(()), Some(c)) => Ok(c.clone()),
            _ => Err(IdentityError::NotAPerson("kagent has no creator for this session".into())),
        }
    }

    /// Every live session of `ns/name`, from kagent's session list. `Err` unless the whole list
    /// was read: a caller deciding that a session is gone must have seen them all.
    pub(crate) async fn sessions_of(&self, ns: &str, name: &str) -> Result<HashSet<String>, IdentityError> {
        let mut all = HashSet::new();
        let complete = self
            .list_sessions(ns, name, |id, _| {
                all.insert(id.to_string());
                false
            })
            .await?;
        if !complete {
            return Err(IdentityError::Unreachable("kagent's session list didn't end".into()));
        }
        Ok(all)
    }

    /// Reads `ns/name`'s sessions page by page (at most 50 pages of 100), caching each creator and
    /// calling `seen(id, creator)` for each, until it returns true. Returns whether the list ended
    /// (rather than `seen` stopping it, or the page cap).
    async fn list_sessions(
        &self,
        ns: &str,
        name: &str,
        mut seen: impl FnMut(&str, &str) -> bool,
    ) -> Result<bool, IdentityError> {
        let agent = format!("{ns}/{name}");
        let sa = std::fs::read_to_string(&self.sa_token_file)
            .map_err(|e| IdentityError::Unreachable(format!("broker has no kagent credential: {e}")))?;
        // ListSessionsRequest { bool all_creators = 2; PageRequest page = 3; ResourceReference agent = 6; }
        // ResourceReference { string namespace = 1; string name = 2; }
        // PageRequest { int32 page_size = 1; string page_token = 2; }
        let reference = pb::put_str(pb::put_str(Vec::new(), 1, ns), 2, name);
        let mut page_token = String::new();
        for _ in 0..50 {
            let mut page = pb::put_varint_field(Vec::new(), 1, 100);
            if !page_token.is_empty() {
                page = pb::put_str(page, 2, &page_token);
            }
            let req = pb::put_varint_field(Vec::new(), 2, 1);
            let req = pb::put_bytes(req, 3, &page);
            let req = pb::put_bytes(req, 6, &reference);
            let reply = self
                .grpc_web("SessionService/ListSessions", sa.trim(), &req)
                .await
                .map_err(|e| IdentityError::Unreachable(format!("listing sessions: {e}")))?;
            // ListSessionsResponse { repeated Session sessions = 1; PageResponse page = 2; }
            // Session { string id = 1; string creator = 2; }  PageResponse { string next_page_token = 1; }
            let mut stop = false;
            {
                let mut creators = self.creators.lock().unwrap();
                for s in pb::fields(&reply, 1) {
                    let id = String::from_utf8_lossy(pb::field(&s, 1)).into_owned();
                    let creator = String::from_utf8_lossy(pb::field(&s, 2)).into_owned();
                    if id.is_empty() {
                        continue;
                    }
                    if !creator.is_empty() {
                        creators.insert((agent.clone(), id.clone()), creator.clone());
                    }
                    stop = stop || seen(&id, &creator);
                }
            }
            if stop {
                return Ok(false);
            }
            page_token = String::from_utf8_lossy(pb::field(pb::field(&reply, 2), 1)).into_owned();
            if page_token.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Calls `kagent.api.v1.<method>` over gRPC-Web (HTTP/1.1) and returns the reply message.
    async fn grpc_web(&self, method: &str, token: &str, msg: &[u8]) -> Result<Vec<u8>, GrpcError> {
        let mut body = Vec::with_capacity(5 + msg.len());
        body.push(0);
        body.extend_from_slice(&(msg.len() as u32).to_be_bytes());
        body.extend_from_slice(msg);
        let url = format!("{}/api/kagent.api.v1.{method}", self.kagent_url);
        let mut bearer = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| GrpcError::Status("the token is not a valid header value".into()))?;
        bearer.set_sensitive(true);
        let resp = self
            .http
            .post(&url)
            .header("content-type", "application/grpc-web+proto")
            .header("x-grpc-web", "1")
            .header(reqwest::header::AUTHORIZATION, bearer)
            .body(body)
            .send()
            .await
            // reqwest's text names the URL, which carries nothing secret.
            .map_err(|e| GrpcError::Transport(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let data = read_capped(resp, MAX_REPLY).await.map_err(GrpcError::Transport)?;
        match status {
            200 => {}
            401 | 403 => return Err(GrpcError::Status(format!("HTTP {status}"))),
            _ => return Err(GrpcError::Transport(format!("HTTP {status}"))),
        }
        let (reply, status, message) = pb::unframe(&data, &headers);
        if status != "0" {
            // 14 Unavailable, 4 DeadlineExceeded, 13 Internal: kagent's trouble, not the token's.
            return Err(match status.as_str() {
                "14" | "4" | "13" | "missing" => GrpcError::Transport(format!("gRPC {status} {message}")),
                _ => GrpcError::Status(format!("gRPC {status} {message}")),
            });
        }
        Ok(reply)
    }
}

#[derive(Debug)]
enum GrpcError {
    /// kagent answered and refused.
    Status(String),
    /// kagent couldn't be reached or failed.
    Transport(String),
}

impl fmt::Display for GrpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GrpcError::Status(s) | GrpcError::Transport(s) => f.write_str(s),
        }
    }
}

/// Reads a response body up to `cap` bytes.
pub(crate) async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.without_url().to_string())? {
        if data.len() + chunk.len() > cap {
            return Err("response too large".into());
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

/// Reads (does not verify) the token's `exp`, to bound how long its answer is cached: until
/// `exp`, and never more than 5 minutes from now.
pub fn token_expiry(token: &str) -> Result<Instant, String> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err("session token is not a JWT".into());
    }
    let payload = URL_SAFE_NO_PAD
        .decode(parts[1].trim_end_matches('='))
        .map_err(|_| "session token payload is not base64url".to_string())?;
    let exp = serde_json::from_slice::<serde_json::Value>(&payload)
        .ok()
        .and_then(|c| c.get("exp").and_then(|e| e.as_i64()))
        .filter(|e| *e != 0)
        .ok_or_else(|| "session token has no expiry".to_string())?;
    let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let left = Duration::from_secs(exp.saturating_sub(now_unix).max(0) as u64);
    Ok(Instant::now() + left.min(Duration::from_secs(5 * 60)))
}

/// Turns kagent's user id for a session's creator into the Entra object id the person signs in
/// to Botabot with. Under trusted-proxy auth kagent stores
/// `base64url("trusted-proxy:" + issuer) + "." + base64url(oid)`; only our own issuer counts.
pub fn person_from_creator(creator: &str, issuer: &str) -> Result<String, IdentityError> {
    let not_a_person = || IdentityError::NotAPerson("the session's creator isn't a signed-in person".into());
    let (who, id) = creator.split_once('.').ok_or_else(not_a_person)?;
    let source = URL_SAFE_NO_PAD.decode(who.trim_end_matches('=')).map_err(|_| not_a_person())?;
    let oid = URL_SAFE_NO_PAD.decode(id.trim_end_matches('=')).map_err(|_| not_a_person())?;
    let oid = String::from_utf8(oid).map_err(|_| not_a_person())?;
    if oid.is_empty() {
        return Err(not_a_person());
    }
    if source != format!("trusted-proxy:{issuer}").as_bytes() {
        return Err(IdentityError::NotAPerson(
            "the session wasn't created by someone signed in with this organization's Entra ID".into(),
        ));
    }
    Ok(oid)
}

/// The protobuf wire format, as much as kagent's few messages need.
pub mod pb {
    use axum::http::HeaderMap;

    pub fn put_varint(mut buf: Vec<u8>, mut v: u64) -> Vec<u8> {
        while v >= 0x80 {
            buf.push((v as u8) | 0x80);
            v >>= 7;
        }
        buf.push(v as u8);
        buf
    }

    fn put_tag(buf: Vec<u8>, num: u32, wire: u8) -> Vec<u8> {
        put_varint(buf, (u64::from(num) << 3) | u64::from(wire))
    }

    pub fn put_varint_field(buf: Vec<u8>, num: u32, v: u64) -> Vec<u8> {
        put_varint(put_tag(buf, num, 0), v)
    }

    pub fn put_bytes(buf: Vec<u8>, num: u32, v: &[u8]) -> Vec<u8> {
        let mut buf = put_varint(put_tag(buf, num, 2), v.len() as u64);
        buf.extend_from_slice(v);
        buf
    }

    pub fn put_str(buf: Vec<u8>, num: u32, v: &str) -> Vec<u8> {
        put_bytes(buf, num, v.as_bytes())
    }

    fn varint(msg: &[u8]) -> Option<(u64, usize)> {
        let mut v = 0u64;
        for (i, b) in msg.iter().enumerate().take(10) {
            v |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                return Some((v, i + 1));
            }
        }
        None
    }

    /// One field: its number, wire type, the value's bytes (for length-delimited fields) and the
    /// total length consumed. `None` on malformed input (and on groups, which kagent never sends).
    fn next(msg: &[u8]) -> Option<(u64, u8, &[u8], usize)> {
        let (tag, l) = varint(msg)?;
        let (num, wire) = (tag >> 3, (tag & 7) as u8);
        if num == 0 {
            return None;
        }
        let rest = &msg[l..];
        let (value, used): (&[u8], usize) = match wire {
            0 => (&[], varint(rest)?.1),
            1 => (&[], 8),
            2 => {
                let (n, vl) = varint(rest)?;
                let n = usize::try_from(n).ok()?;
                let end = vl.checked_add(n)?;
                (rest.get(vl..end)?, end)
            }
            5 => (&[], 4),
            _ => return None,
        };
        if used > rest.len() {
            return None;
        }
        Some((num, wire, value, l + used))
    }

    /// The first length-delimited field `num` of a message (empty if absent).
    pub fn field(mut msg: &[u8], num: u32) -> &[u8] {
        while !msg.is_empty() {
            let Some((n, wire, value, used)) = next(msg) else { return &[] };
            if n == u64::from(num) && wire == 2 {
                return value;
            }
            msg = &msg[used..];
        }
        &[]
    }

    /// Every length-delimited occurrence of field `num` (a repeated field).
    pub fn fields(mut msg: &[u8], num: u32) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while !msg.is_empty() {
            let Some((n, wire, value, used)) = next(msg) else { return out };
            if n == u64::from(num) && wire == 2 {
                out.push(value.to_vec());
            }
            msg = &msg[used..];
        }
        out
    }

    /// Splits a gRPC-Web reply into its message and status (from the trailer frame, or from the
    /// headers for a trailers-only reply). A reply with no status says `missing`, never `0`.
    pub fn unframe(mut data: &[u8], headers: &HeaderMap) -> (Vec<u8>, String, String) {
        let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").trim().to_string();
        let (mut status, mut message) = (header("grpc-status"), header("grpc-message"));
        let mut msg = Vec::new();
        while data.len() >= 5 {
            let flag = data[0];
            let n = u32::from_be_bytes([data[1], data[2], data[3], data[4]]) as usize;
            let Some(frame) = data.get(5..5 + n) else { break };
            if flag & 0x80 != 0 {
                for line in String::from_utf8_lossy(frame).split("\r\n") {
                    let Some((k, v)) = line.split_once(':') else { continue };
                    match k.trim().to_ascii_lowercase().as_str() {
                        "grpc-status" => status = v.trim().to_string(),
                        "grpc-message" => {
                            message = percent_encoding::percent_decode_str(v.trim()).decode_utf8_lossy().into_owned()
                        }
                        _ => {}
                    }
                }
            } else {
                msg = frame.to_vec();
            }
            data = &data[5 + n..];
        }
        if status.is_empty() {
            status = "missing".into();
        }
        (msg, status, message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{self, FakeSession, creator_id, grpc_frame};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use std::sync::Arc;

    const ISSUER: &str = "https://issuer/v2.0";

    // --- broker_test.go TestTokenExpiry ---
    #[test]
    fn token_expiry_caps_cache_lifetime() {
        let payload = URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{}}}"#, testutil::now() + 3600));
        let exp = token_expiry(&format!("x.{payload}.y")).unwrap();
        assert!(exp <= Instant::now() + Duration::from_secs(5 * 60 + 1), "cache lifetime not capped");
        assert!(token_expiry("not-a-jwt").is_err(), "accepted a non-JWT");
    }

    #[test]
    fn token_expiry_needs_exp() {
        let payload = URL_SAFE_NO_PAD.encode(r#"{"sub":"x"}"#);
        assert!(token_expiry(&format!("x.{payload}.y")).is_err());
        assert!(token_expiry("x.!!!.y").is_err());
        // An exp in the past is a lifetime of zero, never a cache entry that outlives the token.
        let past = URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{}}}"#, testutil::now() - 10));
        assert!(token_expiry(&format!("x.{past}.y")).unwrap() <= Instant::now());
    }

    // --- broker_test.go TestPersonFromCreator ---
    #[test]
    fn person_from_creator_accepts_only_our_issuer() {
        let ours = creator_id(ISSUER, "oid-1");
        assert_eq!(person_from_creator(&ours, ISSUER).unwrap(), "oid-1");
        for bad in [
            creator_id("https://elsewhere/v2.0", "oid-1"),
            "system:serviceaccount:kagent:something".to_string(),
            "plain-id".to_string(),
            format!("{}.", URL_SAFE_NO_PAD.encode(format!("trusted-proxy:{ISSUER}"))),
        ] {
            assert!(person_from_creator(&bad, ISSUER).is_err(), "accepted {bad:?}");
        }
        // Padded base64url (Go trims '=') is accepted too.
        let padded = format!(
            "{}.{}",
            base64::engine::general_purpose::URL_SAFE.encode(format!("trusted-proxy:{ISSUER}")),
            base64::engine::general_purpose::URL_SAFE.encode("oid-22")
        );
        assert_eq!(person_from_creator(&padded, ISSUER).unwrap(), "oid-22");
    }

    // --- protobuf field / fields / unframe ---
    #[test]
    fn field_finds_first_bytes_field_and_skips_others() {
        let mut msg = Vec::new();
        msg = pb::put_varint_field(msg, 1, 300);
        msg.extend_from_slice(&[0x11, 1, 2, 3, 4, 5, 6, 7, 8]); // field 2, fixed64
        msg.extend_from_slice(&[0x1d, 1, 2, 3, 4]); // field 3, fixed32
        msg = pb::put_str(msg, 4, "four");
        msg = pb::put_str(msg, 4, "again");
        assert_eq!(pb::field(&msg, 4), b"four");
        assert_eq!(pb::field(&msg, 9), b"");
        assert_eq!(pb::fields(&msg, 4), vec![b"four".to_vec(), b"again".to_vec()]);
        // Truncated input: no panic, no bogus value.
        assert_eq!(pb::field(&msg[..msg.len() - 2], 9), b"");
        assert_eq!(pb::fields(&[0x22, 0x7f, 1], 4), Vec::<Vec<u8>>::new());
        assert_eq!(pb::field(&[0x00, 0x00], 1), b""); // field number 0 is malformed
    }

    #[test]
    fn unframe_reads_message_and_trailer() {
        let (msg, status, message) = pb::unframe(&grpc_frame(b"hello", 0), &HeaderMap::new());
        assert_eq!((msg.as_slice(), status.as_str(), message.as_str()), (&b"hello"[..], "0", "test message"));
        // Status in the headers (a trailers-only reply), no frames.
        let mut h = HeaderMap::new();
        h.insert("grpc-status", "16".parse().unwrap());
        h.insert("grpc-message", "unauthenticated".parse().unwrap());
        let (msg, status, message) = pb::unframe(&[], &h);
        assert_eq!((msg.len(), status.as_str(), message.as_str()), (0, "16", "unauthenticated"));
        // Nothing at all: "missing", never "0".
        assert_eq!(pb::unframe(&[], &HeaderMap::new()).1, "missing");
        // A frame claiming more bytes than there are is ignored.
        assert_eq!(pb::unframe(&[0, 0, 0, 0, 9, 1], &HeaderMap::new()).1, "missing");
    }

    // --- broker_test.go TestOwnerLookup ---
    #[tokio::test]
    async fn owner_lookup_pages_sessions_with_the_right_credentials() {
        let identity_reply = {
            let agent = pb::put_str(pb::put_str(Vec::new(), 1, "kagent"), 2, "coder");
            pb::put_str(pb::put_bytes(Vec::new(), 1, &agent), 2, "s2")
        };
        let page1 = {
            let s = pb::put_str(pb::put_str(Vec::new(), 1, "s1"), 2, "someone-else");
            pb::put_bytes(pb::put_bytes(Vec::new(), 1, &s), 2, &pb::put_str(Vec::new(), 1, "next"))
        };
        let page2 = {
            let s = pb::put_str(pb::put_str(Vec::new(), 1, "s2"), 2, &creator_id(ISSUER, "oid-123"));
            pb::put_bytes(Vec::new(), 1, &s)
        };
        let saw = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let app = axum::Router::new().fallback(post({
            let saw = saw.clone();
            move |uri: axum::http::Uri, headers: HeaderMap, body: axum::body::Bytes| {
                let (saw, identity_reply, page1, page2) =
                    (saw.clone(), identity_reply.clone(), page1.clone(), page2.clone());
                async move {
                    let auth = headers.get("authorization").unwrap().to_str().unwrap().to_string();
                    saw.lock().unwrap().push(format!("{} {auth}", uri.path()));
                    assert_eq!(headers.get("content-type").unwrap(), "application/grpc-web+proto");
                    let reply = if uri.path().ends_with("ResolveAgentIdentity") {
                        identity_reply
                    } else if body.windows(4).any(|w| w == b"next") {
                        page2
                    } else {
                        page1
                    };
                    (StatusCode::OK, grpc_frame(&reply, 0))
                }
            }
        }));
        let url = testutil::spawn(app).await;
        let dir = std::env::temp_dir().join(format!("ms-broker-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("owner-lookup-token");
        std::fs::write(&token_file, "sa-token\n").unwrap();
        let id = Identity::new(&url, token_file.to_str().unwrap(), ISSUER);

        let o = id.owner(&actor("actor-tok")).await.unwrap();
        assert_eq!(
            o,
            Owner {
                session: "s2".into(),
                creator: "oid-123".into(),
                agent: "kagent/coder".into(),
                kind: OwnerKind::Person
            }
        );
        let saw_now = saw.lock().unwrap().clone();
        assert!(saw_now[0].ends_with(&format!("Bearer {}", actor("actor-tok"))), "{saw_now:?}");
        assert!(saw_now[1].ends_with("Bearer sa-token"), "{saw_now:?}");
        assert_eq!(saw_now.len(), 3, "two pages of sessions: {saw_now:?}");

        // The same token again comes from the cache; the session's creator is cached too.
        id.owner(&actor("actor-tok")).await.unwrap();
        assert_eq!(saw.lock().unwrap().len(), 3);
        id.creator_of("s2", "kagent", "coder").await.unwrap();
        assert_eq!(saw.lock().unwrap().len(), 3, "creator not cached");
    }

    /// A JWT-shaped actor token with an hour to live (kagent checks the signature, not us).
    fn actor(name: &str) -> String {
        testutil::jwt_unsigned(serde_json::json!({ "sub": name, "exp": testutil::now() + 3600 }))
    }

    #[tokio::test]
    async fn owner_errors_are_classified() {
        let s = FakeSession {
            actor_token: actor("a"),
            session: "s-a".into(),
            namespace: "kagent".into(),
            agent: "mail".into(),
            creator: "system:serviceaccount:kagent:scheduler".into(),
        };
        let url = testutil::fake_kagent(vec![s.clone()], "sa").await;
        let dir = std::env::temp_dir().join(format!("ms-broker-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("classify-token");
        std::fs::write(&token_file, "sa").unwrap();
        let id = Identity::new(&url, token_file.to_str().unwrap(), ISSUER);

        assert_eq!(id.owner("").await.unwrap_err(), IdentityError::NoActor);
        assert_eq!(id.owner("no-dots").await.unwrap_err(), IdentityError::NoActor);
        assert!(matches!(id.owner(&actor("unknown")).await.unwrap_err(), IdentityError::Rejected(_)));
        assert!(matches!(id.owner(&s.actor_token).await.unwrap_err(), IdentityError::NotAPerson(_)));
        let down = Identity::new("http://127.0.0.1:9", token_file.to_str().unwrap(), ISSUER);
        assert!(matches!(down.owner(&actor("x")).await.unwrap_err(), IdentityError::Unreachable(_)));
    }

    #[tokio::test]
    async fn owner_cache_is_per_token() {
        let sessions = vec![
            FakeSession {
                actor_token: actor("a"),
                session: "s-a".into(),
                namespace: "kagent".into(),
                agent: "mail".into(),
                creator: creator_id(ISSUER, "oid-a"),
            },
            FakeSession {
                actor_token: actor("b"),
                session: "s-b".into(),
                namespace: "kagent".into(),
                agent: "mail".into(),
                creator: creator_id(ISSUER, "oid-b"),
            },
        ];
        let inner = testutil::fake_kagent(sessions, "sa").await;
        let dir = std::env::temp_dir().join(format!("ms-broker-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("per-token");
        std::fs::write(&token_file, "sa").unwrap();
        let id = Identity::new(&inner, token_file.to_str().unwrap(), ISSUER);
        assert_eq!(id.owner(&actor("a")).await.unwrap().creator, "oid-a");
        assert_eq!(id.owner(&actor("b")).await.unwrap().creator, "oid-b");
        assert_eq!(id.owner(&actor("a")).await.unwrap().creator, "oid-a");
    }
}
