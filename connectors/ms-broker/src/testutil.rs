//! Test helpers: a fake Entra tenant (its own RSA key, served as a JWKS like Entra's), token
//! minting, local axum stubs, and a logger that captures every record.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::traits::PublicKeyParts;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const KID: &str = "test-key";
pub const ISSUER: &str = "https://login.example/tenant-1/v2.0";

pub struct Tenant {
    pub signing: EncodingKey,
    /// A key Entra never published: tokens signed with it must be refused.
    pub stranger: EncodingKey,
    pub jwks: Value,
}

/// One tenant for the whole test run (generating RSA keys is slow).
pub fn tenant() -> &'static Tenant {
    static T: OnceLock<Tenant> = OnceLock::new();
    T.get_or_init(|| {
        let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        let stranger = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        let public = key.to_public_key();
        Tenant {
            signing: EncodingKey::from_rsa_der(key.to_pkcs1_der().unwrap().as_bytes()),
            stranger: EncodingKey::from_rsa_der(stranger.to_pkcs1_der().unwrap().as_bytes()),
            jwks: json!({ "keys": [{
                "kty": "RSA", "use": "sig", "alg": "RS256", "kid": KID,
                "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
                "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
            }]}),
        }
    })
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// A token as Entra would issue it: RS256, our key id, issuer [`ISSUER`], an hour to live.
/// `claims` are merged over those defaults (a `null` value removes the claim).
pub fn jwt(claims: Value) -> String {
    jwt_signed(claims, &tenant().signing, KID)
}

pub fn jwt_signed(claims: Value, key: &EncodingKey, kid: &str) -> String {
    let mut c = json!({ "iss": ISSUER, "exp": now() + 3600, "iat": now(), "nbf": now() - 10 });
    for (k, v) in claims.as_object().unwrap() {
        if v.is_null() {
            c.as_object_mut().unwrap().remove(k);
        } else {
            c[k] = v.clone();
        }
    }
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.into());
    encode(&header, &c, key).unwrap()
}

/// An unsigned-looking JWT: `{"alg":"none"}` header, the claims, no signature check possible.
pub fn jwt_unsigned(claims: Value) -> String {
    let h = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("{h}.{p}.")
}

/// Serves `app` on a free local port; returns `http://127.0.0.1:<port>`.
pub async fn spawn(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

struct Capture(Mutex<Vec<String>>);

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        let line = format!("{} {} {}", record.level(), record.target(), record.args());
        self.0.lock().unwrap().push(line);
    }
    fn flush(&self) {}
}

/// Installs a logger capturing every record from every crate at every level (once per process),
/// behind the same [`crate::NoRmcpTrace`] filter `main` installs, and returns everything logged
/// so far. Tests run in parallel: filter by something unique.
pub fn log_lines() -> Vec<String> {
    static CAPTURE: OnceLock<&'static Capture> = OnceLock::new();
    let capture = CAPTURE.get_or_init(|| {
        let c: &'static Capture = Box::leak(Box::new(Capture(Mutex::new(Vec::new()))));
        let _ = log::set_boxed_logger(Box::new(crate::NoRmcpTrace(c)));
        log::set_max_level(log::LevelFilter::Trace);
        c
    });
    capture.0.lock().unwrap().clone()
}

/// A gRPC-Web reply: one message frame, then a trailer frame with `grpc-status`.
pub fn grpc_frame(msg: &[u8], status: u32) -> Vec<u8> {
    let mut out = vec![0u8];
    out.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    out.extend_from_slice(msg);
    let trailer = format!("grpc-status: {status}\r\ngrpc-message: test%20message\r\n");
    out.push(0x80);
    out.extend_from_slice(&(trailer.len() as u32).to_be_bytes());
    out.extend_from_slice(trailer.as_bytes());
    out
}

/// kagent's user id for someone who signed in with `issuer`'s Entra ID: base64url of
/// `trusted-proxy:<issuer>`, a dot, base64url of the oid.
pub fn creator_id(issuer: &str, oid: &str) -> String {
    format!("{}.{}", URL_SAFE_NO_PAD.encode(format!("trusted-proxy:{issuer}")), URL_SAFE_NO_PAD.encode(oid))
}

/// One live session as the fake kagent knows it.
#[derive(Clone)]
pub struct FakeSession {
    pub actor_token: String,
    pub session: String,
    pub namespace: String,
    pub agent: String,
    pub creator: String,
}

/// A fake kagent controller: ResolveAgentIdentity answers for the actor tokens it knows (gRPC
/// status 16 otherwise); ListSessions (which must carry `sa_token`) lists every session; `/mcp`
/// `get_session` (the `kagent` gateway's) shows a person the sessions they created.
pub async fn fake_kagent(sessions: Vec<FakeSession>, sa_token: &'static str) -> String {
    use crate::identity::pb;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    let resolve = {
        let sessions = sessions.clone();
        move |headers: HeaderMap| {
            let sessions = sessions.clone();
            async move {
                let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                let found = sessions.iter().find(|s| auth == format!("Bearer {}", s.actor_token));
                let body = match found {
                    Some(s) => {
                        let agent = pb::put_str(pb::put_str(Vec::new(), 1, &s.namespace), 2, &s.agent);
                        grpc_frame(&pb::put_str(pb::put_bytes(Vec::new(), 1, &agent), 2, &s.session), 0)
                    }
                    None => grpc_frame(&[], 16),
                };
                (StatusCode::OK, body)
            }
        }
    };
    let mcp_sessions = sessions.clone();
    let list = move |headers: HeaderMap, body: axum::body::Bytes| {
        let sessions = sessions.clone();
        async move {
            if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some(&format!("Bearer {sa_token}")) {
                return (StatusCode::OK, grpc_frame(&[], 16));
            }
            // ListSessionsRequest's agent (field 6: namespace 1, name 2), as kagent filters.
            let req = body.get(5..).unwrap_or_default();
            let agent = pb::field(req, 6);
            let (ns, name) = (pb::field(agent, 1), pb::field(agent, 2));
            let mut reply = Vec::new();
            for s in sessions
                .iter()
                .filter(|s| agent.is_empty() || (s.namespace.as_bytes() == ns && s.agent.as_bytes() == name))
            {
                reply = pb::put_bytes(reply, 1, &pb::put_str(pb::put_str(Vec::new(), 1, &s.session), 2, &s.creator));
            }
            (StatusCode::OK, grpc_frame(&reply, 0))
        }
    };
    // The kagent gateway's `/mcp` `get_session`, as a person sees it: only sessions they created
    // (the caller is the bearer token's oid, read unverified: the broker verified it already).
    let mcp = move |headers: HeaderMap, body: axum::body::Bytes| {
        let sessions = mcp_sessions.clone();
        async move {
            let oid = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .and_then(|t| t.split('.').nth(1))
                .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
                .and_then(|p| serde_json::from_slice::<Value>(&p).ok())
                .and_then(|c| c["oid"].as_str().map(String::from));
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let wanted = req.pointer("/params/arguments/session_id").and_then(Value::as_str).unwrap_or("");
            let found = oid.and_then(|oid| {
                sessions.iter().find(|s| s.session == wanted && s.creator == creator_id(ISSUER, &oid)).cloned()
            });
            let reply = match (req["method"].as_str(), req.pointer("/params/name").and_then(Value::as_str), found) {
                (Some("tools/call"), Some("get_session"), Some(s)) => json!({"jsonrpc": "2.0", "id": 1, "result": {
                    "structuredContent": {"session": {"id": s.session, "agent": format!("{}/{}", s.namespace, s.agent)}}}}),
                _ => json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true,
                    "content": [{"type": "text", "text": "session not found"}]}}),
            };
            (StatusCode::OK, axum::Json(reply))
        }
    };
    spawn(
        axum::Router::new()
            .route("/api/kagent.api.v1.AgentIdentityService/ResolveAgentIdentity", post(resolve))
            .route("/api/kagent.api.v1.SessionService/ListSessions", post(list))
            .route("/mcp", post(mcp)),
    )
    .await
}

/// A fake Entra tenant for the whole Microsoft 365 flow: its JWKS (`/keys`), its token endpoint
/// (`/{tenant}/oauth2/v2.0/token`: the link app's code redemption and refresh, the blueprint's
/// T1, the agent identities' OBO), all on one base URL. The blueprint's and the link app's
/// credential is [`SVID`]. Every token it issues is unique and recorded; every request it sees is
/// kept.
#[derive(Default)]
pub struct FakeEntra {
    /// The forms the token endpoint received, in order.
    pub requests: Mutex<Vec<HashMap<String, String>>>,
    /// T1 -> the agent identity it was issued for (`fmi_path`).
    pub t1s: Mutex<HashMap<String, String>>,
    /// T2 (an agent identity's own exchange token, for its agent user) -> that agent identity.
    pub t2s: Mutex<HashMap<String, String>>,
    /// An agent user's token (`user_fic`) -> (agent identity, username, scope).
    pub fics: Mutex<HashMap<String, (String, String, String)>>,
    /// Agent user UPN -> its oid, as the token says (`oid-<upn>` when not here).
    pub agent_users: Mutex<HashMap<String, String>>,
    /// Agent identities with no delegated permission grant: their OBO fails with AADSTS65001.
    pub no_consent: Mutex<HashSet<String>>,
    /// code -> who signs in, the link's PKCE challenge, the audience of the token it redeems for.
    pub codes: Mutex<HashMap<String, Code>>,
    /// refresh token -> oid
    pub refresh: Mutex<HashMap<String, String>>,
    pub revoked: Mutex<HashSet<String>>,
    pub refresh_calls: AtomicUsize,
    /// The refresh token each refresh call used.
    pub used: Mutex<Vec<String>>,
    /// The person's token for the blueprint -> their oid.
    pub users: Mutex<HashMap<String, String>>,
    /// OBO token -> (agent identity, oid, scope).
    pub obos: Mutex<HashMap<String, (String, String, String)>>,
    /// When set, a refresh returns a token with this audience (one the broker won't verify).
    pub refresh_aud: Mutex<Option<String>>,
    /// Agent identities whose OBO fails with `invalid_grant` (AADSTS50173, not a consent gap).
    pub obo_grant_error: Mutex<HashSet<String>>,
    /// The token endpoint answers 503.
    pub down: AtomicBool,
    /// Everything secret that passed through: tokens, codes, refresh tokens, verifiers.
    pub secrets: Mutex<Vec<String>>,
    n: AtomicUsize,
}

/// An auth code: who signs in, the link's PKCE challenge, the audience of the token it gives.
pub type Code = (String, String, String);

pub const BLUEPRINT: &str = "blueprint-app-id";
/// ms-broker's SPIRE JWT-SVID as the fake tenant trusts it (the blueprint's and the link app's
/// federated credential).
pub const SVID: &str = "spire-jwt-svid";
pub const LINK_APP: &str = "link-app-id";
pub const CALLBACK: &str = "https://lab.example/link/m365/callback";
pub const JWT_BEARER: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";

impl FakeEntra {
    fn issue(&self, prefix: &str) -> String {
        let t = format!("{prefix}-{}-{}", self.n.fetch_add(1, Ordering::SeqCst), now());
        self.secrets.lock().unwrap().push(t.clone());
        t
    }

    /// The `grant_type` of each token request, in order.
    pub fn grants(&self) -> Vec<String> {
        self.requests.lock().unwrap().iter().map(|f| f.get("grant_type").cloned().unwrap_or_default()).collect()
    }

    /// What a redemption or refresh returns for `oid`: their token (audience `aud`) and a new
    /// refresh token.
    pub fn mint(&self, oid: &str, aud: &str) -> (String, String) {
        let n = self.n.fetch_add(1, Ordering::SeqCst);
        let access = jwt(json!({
            "aud": aud, "oid": oid, "upn": format!("{oid}@example.com"), "azp": LINK_APP,
            "scp": "access_as_user", "n": n,
        }));
        let rt = format!("rt-{oid}-{n}");
        self.refresh.lock().unwrap().insert(rt.clone(), oid.to_string());
        self.users.lock().unwrap().insert(access.clone(), oid.to_string());
        self.secrets.lock().unwrap().extend([access.clone(), rt.clone()]);
        (access, rt)
    }

    /// A refresh token for `oid`, as an earlier link would have left.
    pub fn seed(&self, oid: &str) -> String {
        self.mint(oid, BLUEPRINT).1
    }

    /// Who an OBO token was issued to: (agent identity, oid, scope).
    pub fn obo(&self, token: &str) -> Option<(String, String, String)> {
        self.obos.lock().unwrap().get(token).cloned()
    }
}

/// The `aud` of a JWT's (unverified) payload, if `token` is one.
fn jwt_aud(token: &str) -> Option<String> {
    let payload = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    let claims: Value = serde_json::from_slice(&payload).ok()?;
    claims.get("aud")?.as_str().map(String::from)
}

type Reply = (axum::http::StatusCode, axum::Json<Value>);

fn bad(e: &str, code: u32) -> Reply {
    (
        axum::http::StatusCode::BAD_REQUEST,
        axum::Json(json!({"error": e, "error_description": format!("AADSTS{code}: no"), "error_codes": [code]})),
    )
}

fn ok(access: &str, refresh: Option<&str>) -> Reply {
    let mut body = json!({"access_token": access, "expires_in": 3599, "token_type": "Bearer"});
    if let Some(rt) = refresh {
        body["refresh_token"] = json!(rt);
    }
    (axum::http::StatusCode::OK, axum::Json(body))
}

async fn token_endpoint(fake: &FakeEntra, form: HashMap<String, String>) -> Reply {
    fake.requests.lock().unwrap().push(form.clone());
    if fake.down.load(Ordering::SeqCst) {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({"error": "temporarily_unavailable"})));
    }
    let get = |k: &str| form.get(k).map(String::as_str).unwrap_or("");
    if get("client_assertion_type") != JWT_BEARER || form.contains_key("client_secret") {
        return bad("invalid_client", 7000216);
    }
    let svid_assertion = get("client_assertion") == SVID;
    let link_scope = format!("api://{BLUEPRINT}/access_as_user offline_access");
    match get("grant_type") {
        "authorization_code" => {
            if get("client_id") != LINK_APP || !svid_assertion {
                return bad("invalid_client", 700016);
            }
            if get("redirect_uri") != CALLBACK || get("scope") != format!("{link_scope} openid") {
                return bad("invalid_request", 50011);
            }
            let Some((oid, challenge, aud)) = fake.codes.lock().unwrap().remove(get("code")) else {
                return bad("invalid_grant", 70008);
            };
            let verifier = get("code_verifier").to_string();
            fake.secrets.lock().unwrap().push(verifier.clone());
            if URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) != challenge {
                return bad("invalid_grant", 501481);
            }
            let (access, rt) = fake.mint(&oid, &aud);
            ok(&access, Some(&rt))
        }
        "refresh_token" => {
            if get("client_id") != LINK_APP || !svid_assertion {
                return bad("invalid_client", 700016);
            }
            fake.refresh_calls.fetch_add(1, Ordering::SeqCst);
            if get("scope") != link_scope {
                return bad("invalid_request", 70011);
            }
            let rt = get("refresh_token").to_string();
            fake.used.lock().unwrap().push(rt.clone());
            // Slow enough that concurrent callers overlap.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if fake.revoked.lock().unwrap().contains(&rt) {
                return bad("invalid_grant", 700082);
            }
            let Some(oid) = fake.refresh.lock().unwrap().get(&rt).cloned() else {
                return bad("invalid_grant", 9002313);
            };
            // Entra rotates the refresh token.
            let aud = fake.refresh_aud.lock().unwrap().clone().unwrap_or_else(|| BLUEPRINT.into());
            let (access, new_rt) = fake.mint(&oid, &aud);
            ok(&access, Some(&new_rt))
        }
        // T2: the agent identity's own client_credentials, with its T1 as the assertion.
        "client_credentials" if get("client_id") != BLUEPRINT => {
            let agent = get("client_id");
            if fake.t1s.lock().unwrap().get(get("client_assertion")).map(String::as_str) != Some(agent)
                || get("scope") != "api://AzureADTokenExchange/.default"
                || form.contains_key("fmi_path")
            {
                return bad("invalid_client", 700024);
            }
            let t2 = fake.issue("t2");
            fake.t2s.lock().unwrap().insert(t2.clone(), agent.to_string());
            ok(&t2, None)
        }
        "client_credentials" => {
            if get("client_id") != BLUEPRINT
                || get("scope") != "api://AzureADTokenExchange/.default"
                || !svid_assertion
                || get("fmi_path").is_empty()
            {
                return bad("invalid_client", 700027);
            }
            let t1 = fake.issue("t1");
            fake.t1s.lock().unwrap().insert(t1.clone(), get("fmi_path").to_string());
            ok(&t1, None)
        }
        "urn:ietf:params:oauth:grant-type:jwt-bearer" => {
            // Slow enough that concurrent callers overlap.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let agent = get("client_id");
            if fake.t1s.lock().unwrap().get(get("client_assertion")).map(String::as_str) != Some(agent) {
                return bad("invalid_client", 700024);
            }
            // The person's token: one this tenant issued, or `user-<oid>` (unit tests).
            let assertion = get("assertion");
            let oid = fake
                .users
                .lock()
                .unwrap()
                .get(assertion)
                .cloned()
                .or_else(|| assertion.strip_prefix("user-").map(String::from));
            let Some(oid) = oid.filter(|_| get("requested_token_use") == "on_behalf_of" && !get("scope").is_empty())
            else {
                return bad("invalid_request", 50027);
            };
            // An agent identity takes only an assertion issued to its blueprint (AADSTS50013 for
            // one issued to another API, such as Botabot's server).
            if jwt_aud(assertion).is_some_and(|aud| aud != BLUEPRINT && aud != format!("api://{BLUEPRINT}")) {
                return bad("invalid_grant", 50013);
            }
            if fake.no_consent.lock().unwrap().contains(agent) {
                return bad("invalid_grant", 65001);
            }
            if fake.obo_grant_error.lock().unwrap().contains(agent) {
                return bad("invalid_grant", 50173);
            }
            let t = fake.issue(&format!("obo-{agent}-user-{oid}"));
            fake.obos.lock().unwrap().insert(t.clone(), (agent.to_string(), oid, get("scope").to_string()));
            ok(&t, None)
        }
        // The agent user's token: T1 as the client's assertion, T2 as the user's credential.
        "user_fic" => {
            let agent = get("client_id");
            if fake.t1s.lock().unwrap().get(get("client_assertion")).map(String::as_str) != Some(agent) {
                return bad("invalid_client", 700024);
            }
            let t2 = get("user_federated_identity_credential");
            if fake.t2s.lock().unwrap().get(t2).map(String::as_str) != Some(agent) {
                return bad("invalid_grant", 700211);
            }
            let (user, scope) = (get("username"), get("scope"));
            if user.is_empty() || scope.is_empty() {
                return bad("invalid_request", 900144);
            }
            if fake.no_consent.lock().unwrap().contains(agent) {
                return bad("invalid_grant", 65001);
            }
            let n = fake.n.fetch_add(1, Ordering::SeqCst);
            let oid = fake.agent_users.lock().unwrap().get(user).cloned().unwrap_or_else(|| format!("oid-{user}"));
            let t = jwt(json!({
                "aud": "https://graph.microsoft.com", "upn": user, "oid": oid,
                "scp": "Calendars.ReadWrite Mail.Send", "azp": agent, "n": n,
            }));
            fake.secrets.lock().unwrap().push(t.clone());
            fake.fics.lock().unwrap().insert(t.clone(), (agent.to_string(), user.to_string(), scope.to_string()));
            ok(&t, None)
        }
        _ => bad("unsupported_grant_type", 70003),
    }
}

/// Serves [`FakeEntra`] for `tenant_id`; returns its base URL.
pub async fn fake_entra(tenant_id: &str) -> (String, Arc<FakeEntra>) {
    let fake = Arc::new(FakeEntra::default());
    fake.secrets.lock().unwrap().push(SVID.into());
    let token = {
        let fake = fake.clone();
        move |axum::Form(form): axum::Form<HashMap<String, String>>| {
            let fake = fake.clone();
            async move { token_endpoint(&fake, form).await }
        }
    };
    let app = axum::Router::new()
        .route("/keys", axum::routing::get(|| async { axum::Json(tenant().jwks.clone()) }))
        .route(&format!("/{tenant_id}/oauth2/v2.0/token"), axum::routing::post(token));
    (spawn(app).await, fake)
}

/// One request the fake Graph saw.
#[derive(Clone, Debug)]
pub struct GraphCall {
    pub method: String,
    /// The path, `/v1.0/...`.
    pub path: String,
    /// The raw query string, percent-decoded.
    pub query: String,
    /// The JSON body (`null` when there was none).
    pub body: Value,
    /// The bearer token it carried.
    pub bearer: String,
    /// Its `Prefer` header (`""` when none).
    pub prefer: String,
}

/// Answers used once each, in order.
pub type Queue = std::collections::VecDeque<(u16, Value)>;

/// A fake Microsoft Graph: records every request and answers from [`FakeGraph::answers`] by
/// `(method, path)`; otherwise a POST gets 201 `{"id": "<path's last segment>-<n>"}` (for
/// `createReply`, `draft-<n>`), a PATCH 200 `{}`, a GET 200 `{"value": []}`.
#[derive(Default)]
pub struct FakeGraph {
    pub calls: Mutex<Vec<GraphCall>>,
    /// (method, path) -> (status, body).
    pub answers: Mutex<HashMap<(String, String), (u16, Value)>>,
    /// (method, path) -> answers used once each, in order, before `answers`.
    pub queued: Mutex<HashMap<(String, String), Queue>>,
    /// (method, path) -> how long to wait before answering.
    pub delays: Mutex<HashMap<(String, String), std::time::Duration>>,
    n: AtomicUsize,
}

impl FakeGraph {
    pub fn answer(&self, method: &str, path: &str, status: u16, body: Value) {
        self.answers.lock().unwrap().insert((method.into(), path.into()), (status, body));
    }

    /// `(status, body)` for the next `method path` only (then the next queued, then [`answer`]).
    pub fn answer_once(&self, method: &str, path: &str, status: u16, body: Value) {
        self.queued.lock().unwrap().entry((method.into(), path.into())).or_default().push_back((status, body));
    }

    /// The next `method path` gets no answer: the connection is dropped once the request is in.
    pub fn hang_up_once(&self, method: &str, path: &str) {
        self.answer_once(method, path, 0, Value::Null);
    }

    pub fn delay(&self, method: &str, path: &str, d: std::time::Duration) {
        self.delays.lock().unwrap().insert((method.into(), path.into()), d);
    }

    pub fn calls(&self) -> Vec<GraphCall> {
        self.calls.lock().unwrap().clone()
    }
}

/// Serves a [`FakeGraph`]; returns its base URL (calls go to `<base>/v1.0/...`).
pub async fn fake_graph() -> (String, Arc<FakeGraph>) {
    use axum::http::{HeaderMap, Method, StatusCode, Uri};
    let fake = Arc::new(FakeGraph::default());
    let handler = {
        let fake = fake.clone();
        move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
            let fake = fake.clone();
            async move {
                let bearer = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("Bearer "))
                    .unwrap_or("")
                    .to_string();
                let prefer = headers.get("prefer").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                let path = uri.path().to_string();
                let query = uri.query().unwrap_or("").replace('+', " ");
                let query = percent_encoding::percent_decode_str(&query).decode_utf8_lossy().into_owned();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                fake.calls.lock().unwrap().push(GraphCall {
                    method: method.to_string(),
                    path: path.clone(),
                    query,
                    body,
                    bearer,
                    prefer,
                });
                let key = (method.to_string(), path.clone());
                let delay = fake.delays.lock().unwrap().get(&key).copied();
                if let Some(d) = delay {
                    tokio::time::sleep(d).await;
                }
                let once = fake.queued.lock().unwrap().get_mut(&key).and_then(|q| q.pop_front());
                let answer = once.or_else(|| fake.answers.lock().unwrap().get(&key).cloned());
                let (status, body) = match answer {
                    Some(a) => a,
                    None => {
                        let n = fake.n.fetch_add(1, Ordering::SeqCst);
                        let last = path.rsplit('/').next().unwrap_or("x");
                        match method {
                            Method::POST if last == "createReply" => (201, json!({"id": format!("draft-{n}")})),
                            Method::POST => (201, json!({"id": format!("{last}-{n}")})),
                            Method::PATCH => (200, json!({})),
                            _ => (200, json!({"value": []})),
                        }
                    }
                };
                // 0: hang up (the task serving the connection ends without an answer).
                assert!(status != 0, "fake Graph hangs up on {path}");
                (StatusCode::from_u16(status).unwrap(), axum::Json(body))
            }
        }
    };
    (spawn(axum::Router::new().fallback(handler)).await, fake)
}

/// A fake event broker `/ingest`: records each event posted; 202 for a new id, 200 for one seen.
/// `down` makes it answer 503.
#[derive(Default)]
pub struct FakeIngest {
    pub events: Mutex<Vec<Value>>,
    pub down: AtomicBool,
}

impl FakeIngest {
    pub fn events(&self) -> Vec<Value> {
        self.events.lock().unwrap().clone()
    }
}

/// Serves a [`FakeIngest`]; returns its `/ingest` URL.
pub async fn fake_ingest() -> (String, Arc<FakeIngest>) {
    use axum::http::StatusCode;
    let fake = Arc::new(FakeIngest::default());
    let f = fake.clone();
    let app = axum::Router::new().route(
        "/ingest",
        axum::routing::post(move |axum::Json(v): axum::Json<Value>| {
            let f = f.clone();
            async move {
                if f.down.load(Ordering::SeqCst) {
                    return StatusCode::SERVICE_UNAVAILABLE;
                }
                let mut events = f.events.lock().unwrap();
                let seen = events.iter().any(|e| e["id"] == v["id"]);
                if seen {
                    return StatusCode::OK;
                }
                events.push(v);
                StatusCode::ACCEPTED
            }
        }),
    );
    (format!("{}/ingest", spawn(app).await), fake)
}

/// One A2A send the fake gateway took: the agent path, the bearer, the JSON-RPC body.
#[derive(Clone, Debug)]
pub struct A2aSend {
    pub path: String,
    pub bearer: String,
    pub body: Value,
}

/// A fake `kagent` gateway, as an ember's wake uses it: `/mcp` `create_session` (recorded with
/// its bearer and arguments) hands out the ids in [`FakeGateway::ids`] in order, for the agent
/// asked; `/agents/{ns}/{name}` records the A2A `SendStreamingMessage` and streams one completed
/// task.
#[derive(Default)]
pub struct FakeGateway {
    pub ids: Mutex<Vec<String>>,
    pub creates: Mutex<Vec<(String, Value)>>,
    pub sends: Mutex<Vec<A2aSend>>,
    /// The A2A endpoint answers this status instead (0: 200).
    pub send_status: std::sync::atomic::AtomicU16,
    /// The next A2A send only answers this status (0: none).
    pub fail_next: std::sync::atomic::AtomicU16,
}

impl FakeGateway {
    pub fn creates(&self) -> Vec<(String, Value)> {
        self.creates.lock().unwrap().clone()
    }
    pub fn sends(&self) -> Vec<A2aSend> {
        self.sends.lock().unwrap().clone()
    }
}

fn bearer_of(headers: &axum::http::HeaderMap) -> String {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string()
}

/// Serves a [`FakeGateway`] handing out `ids`; returns its base URL.
pub async fn fake_gateway(ids: &[&str]) -> (String, Arc<FakeGateway>) {
    use axum::http::{HeaderMap, StatusCode, Uri};
    let fake = Arc::new(FakeGateway {
        ids: Mutex::new(ids.iter().rev().map(|s| s.to_string()).collect()),
        ..FakeGateway::default()
    });
    let f = fake.clone();
    let mcp = move |headers: HeaderMap, axum::Json(req): axum::Json<Value>| {
        let f = f.clone();
        async move {
            let args = req.pointer("/params/arguments").cloned().unwrap_or(Value::Null);
            if req.pointer("/params/name").and_then(Value::as_str) != Some("create_session") {
                return axum::Json(json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true}}));
            }
            f.creates.lock().unwrap().push((bearer_of(&headers), args.clone()));
            let id = f.ids.lock().unwrap().pop().unwrap_or_else(|| "no-more-ids".into());
            let agent = format!(
                "{}/{}",
                args.pointer("/agent/namespace").and_then(Value::as_str).unwrap_or(""),
                args.pointer("/agent/name").and_then(Value::as_str).unwrap_or("")
            );
            axum::Json(json!({"jsonrpc": "2.0", "id": 1, "result": {
                "structuredContent": {"session": {"id": id, "agent": agent}}}}))
        }
    };
    let f = fake.clone();
    let a2a = move |uri: Uri, headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
        let f = f.clone();
        async move {
            f.sends.lock().unwrap().push(A2aSend {
                path: uri.path().to_string(),
                bearer: bearer_of(&headers),
                body: body.clone(),
            });
            let once = f.fail_next.swap(0, Ordering::SeqCst);
            let status = if once != 0 { once } else { f.send_status.load(Ordering::SeqCst) };
            if status != 0 {
                return (StatusCode::from_u16(status).unwrap(), String::new());
            }
            let ctx = body.pointer("/params/message/contextId").cloned().unwrap_or(Value::Null);
            let done = json!({"jsonrpc": "2.0", "id": body["id"], "result": {"task": {"id": "t1", "contextId": ctx,
                "status": {"state": "TASK_STATE_COMPLETED"}}}});
            (StatusCode::OK, format!("data: {done}\n\n"))
        }
    };
    let app = axum::Router::new()
        .route("/mcp", axum::routing::post(mcp))
        .route("/agents/{ns}/{name}", axum::routing::post(a2a));
    (spawn(app).await, fake)
}
