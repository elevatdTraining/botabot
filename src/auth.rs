//! Microsoft Entra ID sign-in for the kagent backend.
//!
//! Botabot is a public client: it signs the user in with the authorization-code
//! flow + PKCE on a loopback redirect (`http://localhost:<random port>`), keeps the
//! refresh token, and mints an access token per agent API scope on demand. Entra
//! refresh tokens work across resources, so one sign-in covers every agent.
//!
//! Configuration comes from `auth.json` in the config folder (`dirs::config_dir()/botabot`:
//! Application Support on macOS, `~/.config` on Linux, `%APPDATA%` on Windows) (or `BOTABOT_AUTH_FILE`),
//! which `lab/tofu` generates:
//! `{"tenant_id": "...", "client_id": "...", "agent_scopes": {"kagent/k8s-agent": "api://.../access_as_user"}}`
//!
//! Tokens are cached in `tokens.json` beside it with 0600 permissions.
//! (Lab-grade; an OS keychain would be the production choice.)

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Deserialize)]
pub struct AuthConfig {
    pub tenant_id: String,
    pub client_id: String,
    #[serde(default)]
    pub agent_scopes: HashMap<String, String>,
    /// Scope for agents not listed in `agent_scopes`.
    #[serde(default)]
    pub default_scope: Option<String>,
    /// Login host override (sovereign clouds, tests). Default https://login.microsoftonline.com
    #[serde(default)]
    pub authority_host: Option<String>,
    /// The Agent ID blueprint's scope (`api://<blueprint>/access_as_user`): a fresh token for it
    /// goes with each approve of an ember's card, as the assertion "Botabot approvals" sends with
    /// (an agent identity takes no other). `lab/tofu` writes it.
    #[serde(default)]
    pub approval_scope: Option<String>,
}

impl AuthConfig {
    pub fn scope_for(&self, agent: &str) -> Option<&str> {
        self.agent_scopes
            .get(agent)
            .or(self.default_scope.as_ref())
            .map(String::as_str)
    }

    fn authority(&self) -> String {
        let host = self.authority_host.as_deref().unwrap_or("https://login.microsoftonline.com");
        format!("{}/{}/oauth2/v2.0", host.trim_end_matches('/'), self.tenant_id)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    pub username: String,
    pub object_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedToken {
    token: String,
    expires_at: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct TokenCache {
    account: Option<Account>,
    refresh_token: Option<String>,
    access: HashMap<String, CachedToken>,
}

static CACHE: Mutex<Option<TokenCache>> = Mutex::new(None);

fn config_dir() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("botabot"))
}

pub fn config() -> Option<AuthConfig> {
    let path = std::env::var_os("BOTABOT_AUTH_FILE")
        .map(PathBuf::from)
        .or_else(|| Some(config_dir()?.join("auth.json")))?;
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(c) => Some(c),
        Err(e) => {
            log::warn!("ignoring malformed auth.json: {e}");
            None
        }
    }
}

fn cache_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BOTABOT_TOKEN_FILE") {
        return Some(PathBuf::from(p));
    }
    Some(config_dir()?.join("tokens.json"))
}

fn with_cache<R>(f: impl FnOnce(&mut TokenCache) -> R) -> R {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = guard.get_or_insert_with(|| {
        cache_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    });
    f(cache)
}

fn persist(cache: &TokenCache) {
    let Some(path) = cache_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(json) = serde_json::to_vec_pretty(cache) else { return };
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(&path) {
        let _ = f.write_all(&json);
    }
}

pub fn account() -> Option<Account> {
    with_cache(|c| c.refresh_token.as_ref().and(c.account.clone()))
}

pub fn sign_out() {
    with_cache(|c| {
        *c = TokenCache::default();
        persist(c);
    });
    note_account_change();
}

/// Bumped on every sign-out and sign-in, wherever it happens (the sidebar or Settings): work
/// started for the account before must not be applied after.
#[cfg(not(test))]
static ACCOUNT_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(not(test))]
pub fn account_epoch() -> u64 {
    ACCOUNT_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(test))]
pub(crate) fn note_account_change() {
    ACCOUNT_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

// Per test thread, so one test's sign-out doesn't reach another running alongside.
#[cfg(test)]
thread_local! {
    static ACCOUNT_EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub fn account_epoch() -> u64 {
    ACCOUNT_EPOCH.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn note_account_change() {
    ACCOUNT_EPOCH.with(|e| e.set(e.get() + 1));
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// A pending interactive sign-in: open `url` in a browser, then call `finish`.
pub struct PendingSignIn {
    pub url: String,
    listener: TcpListener,
    redirect_uri: String,
    verifier: String,
    state: String,
    config: AuthConfig,
    scope: String,
}

/// Step 1 (main thread, fast): bind the loopback port and build the authorize URL.
pub fn begin_sign_in(config: AuthConfig) -> anyhow::Result<PendingSignIn> {
    // Ask for an agent scope up front so the first token is immediately useful.
    let resource = config
        .agent_scopes
        .values()
        .next()
        .cloned()
        .or_else(|| config.default_scope.clone())
        .unwrap_or_else(|| "User.Read".into());
    let scope = format!("openid profile offline_access {resource}");

    let listener = TcpListener::bind("127.0.0.1:0").context("binding loopback port")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://localhost:{port}");
    let verifier = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = uuid::Uuid::new_v4().simple().to_string();

    let url = format!(
        "{}/authorize?client_id={}&response_type=code&response_mode=query&redirect_uri={}&scope={}&state={}&code_challenge={}&code_challenge_method=S256&prompt=select_account",
        config.authority(),
        enc(&config.client_id),
        enc(&redirect_uri),
        enc(&scope),
        state,
        challenge,
    );
    Ok(PendingSignIn { url, listener, redirect_uri, verifier, state, config, scope })
}

impl PendingSignIn {
    /// Step 2 (background thread, blocking): wait for the redirect and redeem the code.
    pub fn finish(self) -> anyhow::Result<Account> {
        self.listener.set_nonblocking(false)?;
        let deadline = SystemTime::now() + Duration::from_secs(300);
        let code = loop {
            if SystemTime::now() > deadline {
                bail!("timed out waiting for the browser sign-in");
            }
            let (mut stream, _) = self.listener.accept()?;
            let mut request_line = String::new();
            BufReader::new(&stream).read_line(&mut request_line)?;
            let target = request_line.split_whitespace().nth(1).unwrap_or("/");
            let params = parse_query(target.split_once('?').map_or("", |(_, q)| q));
            if params.is_empty() {
                // favicon.ico and friends
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                continue;
            }
            let (ok, body) = if let Some(err) = params.get("error") {
                let desc = params.get("error_description").cloned().unwrap_or_default();
                (Err(anyhow!("{err}: {desc}")), format!("Sign-in failed: {err}. You can close this tab."))
            } else if params.get("state") != Some(&self.state) {
                (Err(anyhow!("state mismatch in redirect")), "Sign-in failed (state mismatch).".into())
            } else if let Some(code) = params.get("code") {
                (Ok(code.clone()), "Signed in to Botabot. You can close this tab.".into())
            } else {
                (Err(anyhow!("redirect had no code")), "Sign-in failed.".into())
            };
            let html = format!(
                "<!doctype html><meta charset=utf-8><title>Botabot</title><body style=\"font:16px system-ui;padding:3em\">{body}</body>"
            );
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                html.len()
            );
            break ok?;
        };

        let resp = token_request(
            &self.config,
            &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", &self.redirect_uri),
                ("code_verifier", &self.verifier),
                ("scope", &self.scope),
            ],
        )?;
        let account = resp
            .get("id_token")
            .and_then(Value::as_str)
            .and_then(account_from_id_token)
            .unwrap_or_default();
        let resource = self.scope.split(' ').next_back().unwrap_or_default().to_owned();
        with_cache(|c| {
            c.account = Some(account.clone());
            c.access.clear();
            store_tokens(c, &resource, &resp);
            persist(c);
        });
        note_account_change();
        Ok(account)
    }
}

/// A valid access token for `scope`, refreshing if needed. Blocking; call off the UI thread.
pub fn access_token(config: &AuthConfig, scope: &str) -> anyhow::Result<String> {
    let (cached, refresh) = with_cache(|c| (c.access.get(scope).cloned(), c.refresh_token.clone()));
    if let Some(t) = cached
        && t.expires_at > now() + 120
    {
        return Ok(t.token);
    }
    let refresh = refresh.ok_or_else(|| anyhow!("not signed in to Entra — use “Sign in” in the sidebar"))?;
    let full_scope = format!("{scope} offline_access");
    let resp = token_request(
        config,
        &[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("scope", &full_scope)],
    )
    .context("refreshing Entra token (try signing in again)")?;
    with_cache(|c| {
        store_tokens(c, scope, &resp);
        persist(c);
        c.access.get(scope).map(|t| t.token.clone())
    })
    .ok_or_else(|| anyhow!("token response had no access_token"))
}

/// A new access token for `scope`, never a cached one, and not cached either: for a token that
/// must have been issued just now (the approval token, at most 10 minutes old at the broker). The
/// refresh token Entra rotates in is kept. Blocking; call off the UI thread.
pub fn fresh_access_token(config: &AuthConfig, scope: &str) -> anyhow::Result<String> {
    let refresh = with_cache(|c| c.refresh_token.clone())
        .ok_or_else(|| anyhow!("not signed in to Entra — use “Sign in” in the sidebar"))?;
    let full_scope = format!("{scope} offline_access");
    let resp = token_request(
        config,
        &[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("scope", &full_scope)],
    )
    .context("asking Entra for a new token (try signing in again)")?;
    let token = resp.get("access_token").and_then(Value::as_str).map(str::to_owned);
    with_cache(|c| {
        if let Some(rt) = resp.get("refresh_token").and_then(Value::as_str) {
            c.refresh_token = Some(rt.to_owned());
            persist(c);
        }
    });
    token.ok_or_else(|| anyhow!("token response had no access_token"))
}

fn store_tokens(cache: &mut TokenCache, scope: &str, resp: &Value) {
    if let Some(rt) = resp.get("refresh_token").and_then(Value::as_str) {
        cache.refresh_token = Some(rt.to_owned());
    }
    if let Some(at) = resp.get("access_token").and_then(Value::as_str) {
        let ttl = resp.get("expires_in").and_then(Value::as_u64).unwrap_or(3600);
        cache.access.insert(scope.to_owned(), CachedToken { token: at.to_owned(), expires_at: now() + ttl });
    }
}

fn token_request(config: &AuthConfig, form: &[(&str, &str)]) -> anyhow::Result<Value> {
    let mut fields: Vec<(&str, &str)> = vec![("client_id", &config.client_id)];
    fields.extend_from_slice(form);
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    let mut resp = agent
        .post(format!("{}/token", config.authority()))
        .send_form(fields)
        .context("contacting login.microsoftonline.com")?;
    let body: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
    if !resp.status().is_success() {
        let desc = body
            .get("error_description")
            .and_then(Value::as_str)
            .map(|d| d.lines().next().unwrap_or(d).to_owned())
            .unwrap_or_else(|| format!("HTTP {}", resp.status()));
        bail!("{desc}");
    }
    Ok(body)
}

/// Decode (without verifying — it came straight from Entra over TLS) the id_token claims.
fn account_from_id_token(jwt: &str) -> Option<Account> {
    let claims = jwt_claims(jwt)?;
    let s = |k: &str| claims.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    Some(Account { name: s("name"), username: s("preferred_username"), object_id: s("oid") })
}

pub fn jwt_claims(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?).ok()
}

fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn dec(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(v) => {
                        out.push(v);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            Some((dec(k), dec(v)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_roundtrip() {
        let q = parse_query("code=0.AX%2Fy-z&state=abc&error_description=a+b%20c");
        assert_eq!(q["code"], "0.AX/y-z");
        assert_eq!(q["error_description"], "a b c");
        assert_eq!(enc("api://x/y z"), "api%3A%2F%2Fx%2Fy%20z");
    }

    #[test]
    fn pkce_and_url() {
        let cfg = AuthConfig {
            tenant_id: "t".into(),
            client_id: "c".into(),
            agent_scopes: [("kagent/k8s-agent".to_owned(), "api://a/access_as_user".to_owned())].into(),
            default_scope: None,
            authority_host: None,
            approval_scope: None,
        };
        let p = begin_sign_in(cfg).unwrap();
        assert!(p.url.contains("code_challenge_method=S256"));
        assert!(p.url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A"));
        assert!(p.url.contains("api%3A%2F%2Fa%2Faccess_as_user"));
        assert_eq!(p.verifier.len(), 64);
    }

    /// Full flow against a fake Entra: loopback redirect -> code exchange -> refresh for a 2nd scope.
    #[test]
    fn sign_in_and_refresh_against_mock_entra() {
        use std::io::Read;
        let dir = std::env::temp_dir().join(format!("botabot-auth-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: single-threaded at this point in this test; only this test reads it.
        unsafe { std::env::set_var("BOTABOT_TOKEN_FILE", dir.join("tokens.json")) };

        let idp = TcpListener::bind("127.0.0.1:0").unwrap();
        let idp_url = format!("http://127.0.0.1:{}", idp.local_addr().unwrap().port());
        let idp_thread = std::thread::spawn(move || {
            let mut grants = Vec::new();
            for _ in 0..4 {
                let (mut s, _) = idp.accept().unwrap();
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                let req = loop {
                    let n = s.read(&mut buf).unwrap();
                    data.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&data).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let len = head
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        if body.len() >= len || n == 0 {
                            break text;
                        }
                    }
                };
                let form = parse_query(req.split("\r\n\r\n").nth(1).unwrap_or(""));
                assert!(req.starts_with("POST /tenant/oauth2/v2.0/token"));
                grants.push(form.clone());
                let id = URL_SAFE_NO_PAD.encode(br#"{"name":"Test User","preferred_username":"test@lab","oid":"u1"}"#);
                let body = serde_json::json!({
                    "access_token": format!("AT-{}", form["scope"]),
                    "refresh_token": format!("RT-{}", grants.len()),
                    "expires_in": 3600,
                    "id_token": format!("h.{id}.s"),
                })
                .to_string();
                write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
            grants
        });

        let cfg = AuthConfig {
            tenant_id: "tenant".into(),
            client_id: "client".into(),
            agent_scopes: [("kagent/k8s-agent".to_owned(), "api://agent/access_as_user".to_owned())].into(),
            default_scope: Some("api://other/access_as_user".into()),
            authority_host: Some(idp_url),
            approval_scope: Some("api://bp/access_as_user".into()),
        };
        let pending = begin_sign_in(cfg.clone()).unwrap();
        let (redirect, state) = (pending.redirect_uri.clone(), pending.state.clone());
        // Play the browser: Entra redirects back to the loopback listener.
        let browser = std::thread::spawn(move || {
            let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
            agent.get(format!("{redirect}/favicon.ico")).call().unwrap();
            let mut r = agent.get(format!("{redirect}/?code=abc%2F123&state={state}")).call().unwrap();
            r.body_mut().read_to_string().unwrap()
        });
        let acct = pending.finish().unwrap();
        assert!(browser.join().unwrap().contains("Signed in"));
        assert_eq!(acct.username, "test@lab");

        // Cached token for the sign-in scope; refresh for a scope we haven't seen.
        assert_eq!(access_token(&cfg, "api://agent/access_as_user").unwrap(), "AT-openid profile offline_access api://agent/access_as_user");
        assert_eq!(access_token(&cfg, "api://other/access_as_user").unwrap(), "AT-api://other/access_as_user offline_access");
        // A fresh token is asked for every time (the approval token: at most 10 minutes old).
        let approval = cfg.approval_scope.clone().unwrap();
        assert_eq!(fresh_access_token(&cfg, &approval).unwrap(), "AT-api://bp/access_as_user offline_access");
        assert_eq!(fresh_access_token(&cfg, &approval).unwrap(), "AT-api://bp/access_as_user offline_access");

        let grants = idp_thread.join().unwrap();
        assert_eq!(grants[0]["grant_type"], "authorization_code");
        assert_eq!(grants[0]["code"], "abc/123");
        assert_eq!(grants[0]["code_verifier"].len(), 64);
        assert_eq!(grants[1]["grant_type"], "refresh_token");
        assert_eq!(grants[1]["refresh_token"], "RT-1");
        assert_eq!(grants[2]["grant_type"], "refresh_token");
        assert_eq!(grants[3]["grant_type"], "refresh_token");
        assert_eq!(grants[3]["refresh_token"], "RT-3", "the rotated refresh token is kept");
        assert!(dir.join("tokens.json").is_file());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn approval_scope_is_read_from_auth_json() {
        let c: AuthConfig = serde_json::from_str(r#"{"tenant_id": "t", "client_id": "c", "approval_scope": "api://bp/access_as_user"}"#).unwrap();
        assert_eq!(c.approval_scope.as_deref(), Some("api://bp/access_as_user"));
        let c: AuthConfig = serde_json::from_str(r#"{"tenant_id": "t", "client_id": "c"}"#).unwrap();
        assert_eq!(c.approval_scope, None);
    }

    #[test]
    fn decodes_claims() {
        let payload = URL_SAFE_NO_PAD.encode(br#"{"name":"Sam","preferred_username":"sam@x","oid":"1"}"#);
        let acct = account_from_id_token(&format!("h.{payload}.s")).unwrap();
        assert_eq!(acct.username, "sam@x");
    }
}
