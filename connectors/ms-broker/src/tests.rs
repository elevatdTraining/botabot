//! The link flow and ext_authz, end to end against a fake kagent, a fake Entra (token endpoint and
//! JWKS) and an in-memory store.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use connector_core::Secret;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt as _;

use crate::agentid::{AgentIds, BlueprintCredential as _, StaticCredential};
use crate::identity::Identity;
use crate::store::{Link, LinkStore, MemoryStore};
use crate::testutil::{self, FakeSession, ISSUER, creator_id, jwt};
use crate::{Broker, Config, EntraVerifier, TokenError, authz_router, link_router};

const TENANT: &str = "tenant-1";
const MAIL_CLIENT: &str = "mail-client-id";
const AUDIENCE: &str = "botabot-server";
const CLIENT_SECRET: &str = "client-secret-zz9";
const CALLBACK: &str = "https://lab.example/mail/callback";
const SA: &str = "kagent-sa-token";

/// The fake Entra tenant: its JWKS and its token endpoint. Auth codes and refresh tokens map to
/// the person (oid) they were issued for; every token it mints is recorded.
/// An auth code: who signs in, their roles on the mail app, and the link's PKCE challenge.
type Code = (String, Vec<String>, String);

#[derive(Default)]
struct FakeEntra {
    /// code -> (oid, roles, code_challenge)
    codes: Mutex<HashMap<String, Code>>,
    /// refresh token -> oid
    refresh: Mutex<HashMap<String, String>>,
    revoked: Mutex<HashSet<String>>,
    refresh_calls: AtomicUsize,
    /// The refresh token each refresh call used.
    used: Mutex<Vec<String>>,
    /// Everything secret that passed through: tokens minted, codes, refresh tokens, verifiers.
    secrets: Mutex<Vec<String>>,
    down: std::sync::atomic::AtomicBool,
}

impl FakeEntra {
    fn mint(&self, oid: &str, roles: &[String]) -> (String, String) {
        let access = jwt(json!({
            "aud": MAIL_CLIENT, "oid": oid, "upn": format!("{oid}@example.com"), "roles": roles,
            "nonce": testutil::now().to_string() + &self.secrets.lock().unwrap().len().to_string(),
        }));
        let n = self.secrets.lock().unwrap().len();
        let rt = format!("rt-{oid}-{n}");
        self.refresh.lock().unwrap().insert(rt.clone(), oid.to_string());
        self.secrets.lock().unwrap().extend([access.clone(), rt.clone()]);
        (access, rt)
    }

    /// Issues a refresh token for `oid` as an earlier link would have.
    fn seed(&self, oid: &str) -> String {
        self.mint(oid, &["Botabot.Mail".to_string()]).1
    }
}

async fn fake_entra() -> (String, Arc<FakeEntra>) {
    let fake = Arc::new(FakeEntra::default());
    let token = {
        let fake = fake.clone();
        move |axum::Form(form): axum::Form<HashMap<String, String>>| {
            let fake = fake.clone();
            async move {
                if fake.down.load(Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({"error": "temporarily_unavailable"})));
                }
                let bad =
                    |e: &str| (StatusCode::BAD_REQUEST, axum::Json(json!({"error": e, "error_description": "AADSTS"})));
                if form.get("client_id").map(String::as_str) != Some(MAIL_CLIENT)
                    || form.get("client_secret").map(String::as_str) != Some(CLIENT_SECRET)
                {
                    return bad("invalid_client");
                }
                match form.get("grant_type").map(String::as_str) {
                    Some("authorization_code") => {
                        assert_eq!(form["redirect_uri"], CALLBACK);
                        let scope = &form["scope"];
                        assert!(scope.contains("offline_access") && scope.contains("api://mail/access_as_user"));
                        let Some((oid, roles, challenge)) = fake.codes.lock().unwrap().remove(&form["code"]) else {
                            return bad("invalid_grant");
                        };
                        let verifier = form.get("code_verifier").cloned().unwrap_or_default();
                        fake.secrets.lock().unwrap().push(verifier.clone());
                        if URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) != challenge {
                            return bad("invalid_grant");
                        }
                        let (access, rt) = fake.mint(&oid, &roles);
                        (
                            StatusCode::OK,
                            axum::Json(
                                json!({"access_token": access, "refresh_token": rt, "expires_in": 3600, "token_type": "Bearer"}),
                            ),
                        )
                    }
                    Some("refresh_token") => {
                        fake.refresh_calls.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(form["scope"], "api://mail/access_as_user offline_access");
                        let rt = form["refresh_token"].clone();
                        fake.used.lock().unwrap().push(rt.clone());
                        // Slow enough that concurrent callers overlap.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        if fake.revoked.lock().unwrap().contains(&rt) {
                            return bad("invalid_grant");
                        }
                        let Some(oid) = fake.refresh.lock().unwrap().get(&rt).cloned() else {
                            return bad("invalid_grant");
                        };
                        // Entra rotates the refresh token.
                        let (access, new_rt) = fake.mint(&oid, &["Botabot.Mail".to_string()]);
                        (
                            StatusCode::OK,
                            axum::Json(
                                json!({"access_token": access, "refresh_token": new_rt, "expires_in": 3600, "token_type": "Bearer"}),
                            ),
                        )
                    }
                    _ => bad("unsupported_grant_type"),
                }
            }
        }
    };
    let app = axum::Router::new()
        .route("/keys", axum::routing::get(|| async { axum::Json(testutil::tenant().jwks.clone()) }))
        .route(&format!("/{TENANT}/oauth2/v2.0/token"), axum::routing::post(token));
    (testutil::spawn(app).await, fake)
}

fn actor(name: &str) -> String {
    // Fixed, so the same name always gives the same token (the broker caps its cache at 5 min).
    testutil::jwt_unsigned(json!({ "sub": name, "exp": 4_102_444_800u64 }))
}

fn session(name: &str, creator: String) -> FakeSession {
    FakeSession {
        actor_token: actor(name),
        session: format!("session-{name}"),
        namespace: "kagent".into(),
        agent: "mail".into(),
        creator,
    }
}

struct Lab {
    broker: Arc<Broker<MemoryStore>>,
    entra: Arc<FakeEntra>,
    entra_url: String,
}

/// Sessions: `a` (created by oid-a), `b` (oid-b), `c` (oid-c, never linked), `sched` (a service
/// account, as a run with no person behind it).
async fn lab_with(ttl: Duration) -> Lab {
    let sessions = vec![
        session("a", creator_id(ISSUER, "oid-a")),
        session("b", creator_id(ISSUER, "oid-b")),
        session("c", creator_id(ISSUER, "oid-c")),
        session("sched", "system:serviceaccount:kagent:scheduler".into()),
        FakeSession { agent: "assistant".into(), ..session("assist", creator_id(ISSUER, "oid-a")) },
        FakeSession { agent: "mail-probe".into(), ..session("probe", creator_id(ISSUER, "oid-a")) },
    ];
    let kagent = testutil::fake_kagent(sessions, SA).await;
    let (entra_url, entra) = fake_entra().await;
    let dir = std::env::temp_dir().join(format!("ms-broker-t5-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // One file per lab: tests run in parallel, and rewriting a shared file races its readers.
    static LABS: AtomicUsize = AtomicUsize::new(0);
    let sa_file = dir.join(format!("kagent-token-{}", LABS.fetch_add(1, Ordering::SeqCst)));
    std::fs::write(&sa_file, SA).unwrap();
    let config = Config {
        entra_audience: AUDIENCE.into(),
        mail_tenant_id: TENANT.into(),
        mail_client_id: MAIL_CLIENT.into(),
        mail_client_secret: Secret::new(CLIENT_SECRET.into()),
        mail_scope: "api://mail/access_as_user".into(),
        callback_url: CALLBACK.into(),
        token_base_url: entra_url.clone(),
        link_ttl: ttl,
        mail_agents: crate::mail_agents(None),
        agent_ids: None,
        uami_client_id: None,
        imds_url: crate::DEFAULT_IMDS_URL.into(),
    };
    let broker = Broker::new(
        config,
        Identity::new(&kagent, sa_file.to_str().unwrap(), ISSUER),
        EntraVerifier::new(ISSUER, &format!("{entra_url}/keys")),
        MemoryStore::default(),
    )
    .unwrap();
    Lab { broker, entra, entra_url }
}

async fn lab() -> Lab {
    lab_with(Duration::from_secs(600)).await
}

/// The person's Botabot sign-in token.
fn botabot(oid: &str) -> String {
    jwt(json!({ "aud": AUDIENCE, "oid": oid, "upn": format!("{oid}@example.com"), "roles": ["Botabot.User"] }))
}

struct Reply {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

async fn call(app: axum::Router, method: &str, uri: &str, bearer: Option<&str>) -> Reply {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(b) = bearer {
        req = req.header("authorization", format!("Bearer {b}"));
    }
    let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    Reply { status, headers, body }
}

impl Lab {
    async fn link(&self, method: &str, path: &str, bearer: Option<&str>) -> Reply {
        call(link_router(self.broker.clone()), method, path, bearer).await
    }

    async fn authz(&self, actor_token: Option<&str>) -> Reply {
        call(authz_router(self.broker.clone()), "POST", "/mail/mcp", actor_token).await
    }

    /// Starts a link as `oid`; returns the authorize URL's query parameters.
    async fn start(&self, oid: &str) -> HashMap<String, String> {
        let r = self.link("POST", "/mail/link", Some(&botabot(oid))).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let url = url::Url::parse(r.json()["url"].as_str().unwrap()).unwrap();
        assert_eq!(url.path(), format!("/{TENANT}/oauth2/v2.0/authorize"));
        url.query_pairs().into_owned().collect()
    }

    /// Entra's side of the browser sign-in: the person `signs_in_as` gets a code for this link.
    fn sign_in(&self, q: &HashMap<String, String>, signs_in_as: &str, roles: &[&str]) -> String {
        let code = format!("code-{}-{}", signs_in_as, &q["state"][..8]);
        let roles = roles.iter().map(|r| r.to_string()).collect();
        self.entra.codes.lock().unwrap().insert(code.clone(), (signs_in_as.into(), roles, q["code_challenge"].clone()));
        self.entra.secrets.lock().unwrap().push(code.clone());
        code
    }

    async fn callback(&self, code: &str, state: &str) -> Reply {
        self.link("GET", &format!("/mail/callback?code={code}&state={state}"), None).await
    }

    /// A link stored as if `oid` had linked earlier.
    async fn linked(&self, oid: &str) -> String {
        let rt = self.entra.seed(oid);
        let link = Link {
            oid: oid.into(),
            upn: format!("{oid}@example.com"),
            refresh_token: Secret::new(rt.clone()),
            linked_at: "2026-12-14T00:00:00Z".into(),
        };
        self.broker.store().put(&link).await.unwrap();
        rt
    }
}

fn claims_of(token: &str) -> Value {
    let payload = token.split('.').nth(1).unwrap();
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
}

// --- the link flow ---

#[tokio::test]
async fn link_needs_a_botabot_sign_in() {
    let lab = lab().await;
    assert_eq!(lab.link("POST", "/mail/link", None).await.status, StatusCode::UNAUTHORIZED);
    let no_role = jwt(json!({ "aud": AUDIENCE, "oid": "oid-a", "roles": [] }));
    assert_eq!(lab.link("POST", "/mail/link", Some(&no_role)).await.status, StatusCode::UNAUTHORIZED);
    let wrong_aud = jwt(json!({ "aud": MAIL_CLIENT, "oid": "oid-a", "roles": ["Botabot.User"] }));
    assert_eq!(lab.link("POST", "/mail/link", Some(&wrong_aud)).await.status, StatusCode::UNAUTHORIZED);
    for path in ["/mail/status", "/mail/unlink"] {
        let method = if path == "/mail/status" { "GET" } else { "POST" };
        assert_eq!(lab.link(method, path, None).await.status, StatusCode::UNAUTHORIZED, "{path}");
    }
}

#[tokio::test]
async fn link_url_is_pkce_auth_code_for_the_mail_app() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    assert_eq!(q["client_id"], MAIL_CLIENT);
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["redirect_uri"], CALLBACK);
    assert_eq!(q["scope"], "api://mail/access_as_user offline_access openid");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["prompt"], "select_account");
    assert!(q["state"].len() >= 32 && q["code_challenge"].len() == 43, "{q:?}");
    // Each link gets its own state and verifier.
    let q2 = lab.start("oid-a").await;
    assert_ne!(q["state"], q2["state"]);
    assert_ne!(q["code_challenge"], q2["code_challenge"]);
}

#[tokio::test]
async fn link_state_is_single_use_and_expires() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    let code = lab.sign_in(&q, "oid-a", &["Botabot.Mail"]);
    assert_eq!(lab.callback(&code, "forged-state").await.status, StatusCode::BAD_REQUEST);
    assert_eq!(lab.callback(&code, &q["state"]).await.status, StatusCode::OK);
    // Used once: a replay is refused, even with a fresh code.
    let again = lab.sign_in(&q, "oid-a", &["Botabot.Mail"]);
    assert_eq!(lab.callback(&again, &q["state"]).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(lab.callback(&again, "").await.status, StatusCode::BAD_REQUEST);

    // A state past its lifetime is refused and links nothing.
    let lab = lab_with(Duration::ZERO).await;
    let q = lab.start("oid-b").await;
    let code = lab.sign_in(&q, "oid-b", &["Botabot.Mail"]);
    let r = lab.callback(&code, &q["state"]).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(lab.broker.store().get("oid-b").await.unwrap().is_none());
}

#[tokio::test]
async fn callback_rejects_a_different_account() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    let code = lab.sign_in(&q, "oid-b", &["Botabot.Mail"]);
    let r = lab.callback(&code, &q["state"]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.body.contains("You signed in as a different account than the one linking."), "{}", r.body);
    assert!(lab.broker.store().get("oid-a").await.unwrap().is_none());
    assert!(lab.broker.store().get("oid-b").await.unwrap().is_none());
    // And A's sessions get nothing from it.
    assert_eq!(lab.authz(Some(&actor("a"))).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn callback_needs_the_mail_role() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    let code = lab.sign_in(&q, "oid-a", &[]);
    assert_eq!(lab.callback(&code, &q["state"]).await.status, StatusCode::FORBIDDEN);
    assert!(lab.broker.store().get("oid-a").await.unwrap().is_none());
}

#[tokio::test]
async fn callback_reports_a_declined_sign_in() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    let r = lab.link("GET", &format!("/mail/callback?error=access_denied&state={}", q["state"]), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("access_denied") && !r.body.contains("<script"), "{}", r.body);
    assert!(lab.broker.store().get("oid-a").await.unwrap().is_none());
}

#[tokio::test]
async fn callback_stores_refresh_token() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    let code = lab.sign_in(&q, "oid-a", &["Botabot.Mail"]);
    let r = lab.callback(&code, &q["state"]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("Mail linked. You can close this tab."), "{}", r.body);
    assert_eq!(r.headers["cache-control"], "no-store");
    let link = lab.broker.store().get("oid-a").await.unwrap().unwrap();
    assert_eq!(link.upn, "oid-a@example.com");
    assert!(lab.entra.refresh.lock().unwrap().contains_key(link.refresh_token.expose_secret()));
    assert!(link.linked_at.ends_with('Z'), "{}", link.linked_at);

    let s = lab.link("GET", "/mail/status", Some(&botabot("oid-a"))).await;
    assert_eq!(s.json(), json!({"linked": true, "upn": "oid-a@example.com", "linked_at": link.linked_at}));
    let s = lab.link("GET", "/mail/status", Some(&botabot("oid-b"))).await;
    assert_eq!(s.json(), json!({"linked": false}));

    // The link is usable right away (the code's own access token is cached, no refresh).
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(lab.entra.refresh_calls.load(Ordering::SeqCst), 0);
}

// --- ext_authz ---

#[tokio::test]
async fn authz_returns_assertion_for_session_creator() {
    let lab = lab().await;
    lab.linked("oid-a").await;
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let assertion = r.headers["x-user-assertion"].to_str().unwrap();
    let c = claims_of(assertion);
    assert_eq!((c["oid"].as_str(), c["aud"].as_str()), (Some("oid-a"), Some(MAIL_CLIENT)));
    // Cached: a second call doesn't refresh again.
    let r2 = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r2.headers["x-user-assertion"], r.headers["x-user-assertion"]);
    assert_eq!(lab.entra.refresh_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn authz_unlinked_is_403() {
    let lab = lab().await;
    let r = lab.authz(Some(&actor("c"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(
        r.json(),
        json!({"error": "the person hasn't linked mail yet: ask them to choose Connect mail in Botabot (the card in this conversation, or Settings → Mail)"})
    );
    assert!(r.headers.get("x-user-assertion").is_none());

    // A session no person created (a run under a service account) gets nothing either.
    let r = lab.authz(Some(&actor("sched"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(r.json()["error"].as_str().unwrap().contains("signed-in person"), "{}", r.body);
    assert!(r.headers.get("x-user-assertion").is_none());

    // Unlinking ends it, even with a token cached.
    lab.linked("oid-a").await;
    assert_eq!(lab.authz(Some(&actor("a"))).await.status, StatusCode::OK);
    let r = lab.link("POST", "/mail/unlink", Some(&botabot("oid-a"))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(lab.broker.store().get("oid-a").await.unwrap().is_none());
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.headers.get("x-user-assertion").is_none());
}

#[tokio::test]
async fn authz_never_crosses_people() {
    let lab = lab().await;
    let rt_a = lab.linked("oid-a").await;
    let rt_b = lab.linked("oid-b").await;
    for _ in 0..2 {
        for (who, oid) in [("b", "oid-b"), ("a", "oid-a"), ("c", "oid-c")] {
            let r = lab.authz(Some(&actor(who))).await;
            if who == "c" {
                assert_eq!(r.status, StatusCode::FORBIDDEN, "C must never get A's or B's token");
                continue;
            }
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
            let c = claims_of(r.headers["x-user-assertion"].to_str().unwrap());
            assert_eq!(c["oid"], oid);
        }
    }
    let used = lab.entra.used.lock().unwrap().clone();
    assert_eq!(used, vec![rt_b, rt_a], "each person's token comes from their own refresh token");
}

/// The actor token's audience (`kagent-agent-info`) is shared with whoami-mcp and the git
/// gateway, which every agent calls. Only the mail agents may turn one into a mail token, so a
/// session of an agent with a way out (the assistant, with Exa) never gets one, however its
/// actor token reached the mail gateway.
#[tokio::test]
async fn authz_only_for_the_mail_agents() {
    let lab = lab().await;
    lab.linked("oid-a").await;
    let r = lab.authz(Some(&actor("assist"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.json(), json!({"error": "agent kagent/assistant may not read mail"}));
    assert!(r.headers.get("x-user-assertion").is_none());
    assert_eq!(lab.entra.refresh_calls.load(Ordering::SeqCst), 0, "no token was minted for it");
    // The same person's mail-probe session still gets their token.
    let r = lab.authz(Some(&actor("probe"))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(claims_of(r.headers["x-user-assertion"].to_str().unwrap())["oid"], "oid-a");
}

#[test]
fn mail_agents_setting() {
    use crate::mail_agents;
    assert_eq!(mail_agents(None), vec!["kagent/mail".to_string(), "kagent/mail-probe".to_string()]);
    assert_eq!(mail_agents(Some(" kagent/mail , ,other/x ")), vec!["kagent/mail".to_string(), "other/x".to_string()]);
    assert_eq!(mail_agents(Some("  ")), mail_agents(None));
}

#[tokio::test]
async fn authz_invalid_grant_says_relink() {
    let lab = lab().await;
    let rt = lab.linked("oid-a").await;
    lab.entra.revoked.lock().unwrap().insert(rt);
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json(), json!({"error": "your mail link has expired: link your mail again in Botabot"}));
    assert!(r.headers.get("x-user-assertion").is_none());
}

#[tokio::test]
async fn authz_concurrent_refresh_is_single_flight() {
    let lab = lab().await;
    let old_rt = lab.linked("oid-a").await;
    let calls = (0..10).map(|_| {
        let broker = lab.broker.clone();
        tokio::spawn(async move { call(authz_router(broker), "GET", "/", Some(&actor("a"))).await })
    });
    let replies: Vec<Reply> = futures_join(calls).await;
    let tokens: HashSet<String> = replies
        .iter()
        .map(|r| {
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
            r.headers["x-user-assertion"].to_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(tokens.len(), 1);
    assert_eq!(lab.entra.refresh_calls.load(Ordering::SeqCst), 1, "one refresh for ten calls");
    // Entra rotated the refresh token: the new one is saved.
    let stored = lab.broker.store().get("oid-a").await.unwrap().unwrap();
    assert_ne!(stored.refresh_token.expose_secret(), old_rt);
    assert!(lab.entra.refresh.lock().unwrap().contains_key(stored.refresh_token.expose_secret()));
    assert_eq!(stored.linked_at, "2026-12-14T00:00:00Z", "rotation keeps the link's other fields");
}

#[tokio::test]
async fn authz_refresh_survives_a_cancelled_call() {
    let lab = lab().await;
    let old_rt = lab.linked("oid-a").await;
    // Warm the session lookup, so the call below is in Entra's 100 ms refresh when it's dropped.
    lab.broker.identity.owner(&actor("a")).await.unwrap();
    // The gateway gives up on ext_authz (its timeout) while Entra is still answering.
    let r = tokio::time::timeout(Duration::from_millis(40), lab.authz(Some(&actor("a")))).await;
    assert!(r.is_err(), "the fake Entra takes 100 ms to answer");
    // The refresh still finishes, and the rotated refresh token is saved.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let stored = lab.broker.store().get("oid-a").await.unwrap().unwrap();
    assert_ne!(stored.refresh_token.expose_secret(), old_rt, "rotated refresh token lost");
    assert!(lab.entra.refresh.lock().unwrap().contains_key(stored.refresh_token.expose_secret()));
    // And its access token is cached for the next call.
    assert_eq!(lab.authz(Some(&actor("a"))).await.status, StatusCode::OK);
    assert_eq!(lab.entra.refresh_calls.load(Ordering::SeqCst), 1);
}

async fn futures_join<T: Send + 'static>(handles: impl Iterator<Item = tokio::task::JoinHandle<T>>) -> Vec<T> {
    let mut out = Vec::new();
    for h in handles.collect::<Vec<_>>() {
        out.push(h.await.unwrap());
    }
    out
}

#[tokio::test]
async fn authz_without_actor_is_401() {
    let lab = lab().await;
    lab.linked("oid-a").await;
    for bearer in [None, Some(""), Some("no-dots"), Some(actor("stranger").as_str())] {
        let r = lab.authz(bearer).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{bearer:?}");
        assert_eq!(r.json(), json!({"error": "no session identity on this request"}));
        assert!(r.headers.get("x-user-assertion").is_none());
    }
    // A Botabot sign-in token isn't a session identity either.
    assert_eq!(lab.authz(Some(&botabot("oid-a"))).await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn authz_502_when_entra_or_kagent_is_down() {
    let lab = lab().await;
    lab.linked("oid-a").await;
    lab.entra.down.store(true, Ordering::SeqCst);
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    assert!(r.headers.get("x-user-assertion").is_none());
    // The link survives an outage.
    assert!(lab.broker.store().get("oid-a").await.unwrap().is_some());
    lab.entra.down.store(false, Ordering::SeqCst);
    assert_eq!(lab.authz(Some(&actor("a"))).await.status, StatusCode::OK);

    let down = Broker::new(
        lab.broker.config().clone(),
        Identity::new("http://127.0.0.1:9", "/nonexistent", ISSUER),
        EntraVerifier::new(ISSUER, &format!("{}/keys", lab.entra_url)),
        MemoryStore::default(),
    )
    .unwrap();
    let r = call(authz_router(down), "GET", "/", Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
}

#[tokio::test]
async fn logs_never_contain_tokens() {
    testutil::log_lines();
    let lab = lab().await;
    // A full life: link, use, rotate, expire, unlink.
    let q = lab.start("oid-a").await;
    let code = lab.sign_in(&q, "oid-a", &["Botabot.Mail"]);
    assert_eq!(lab.callback(&code, &q["state"]).await.status, StatusCode::OK);
    lab.linked("oid-b").await;
    assert_eq!(lab.authz(Some(&actor("a"))).await.status, StatusCode::OK);
    assert_eq!(lab.authz(Some(&actor("b"))).await.status, StatusCode::OK);
    assert_eq!(lab.authz(Some(&actor("c"))).await.status, StatusCode::FORBIDDEN);
    let wrong = lab.start("oid-a").await;
    let other = lab.sign_in(&wrong, "oid-b", &["Botabot.Mail"]);
    assert_eq!(lab.callback(&other, &wrong["state"]).await.status, StatusCode::FORBIDDEN);
    // A link that stops working (invalid_grant) is logged too.
    let rt_c = lab.linked("oid-c").await;
    lab.entra.revoked.lock().unwrap().insert(rt_c.clone());
    let r = lab.authz(Some(&actor("c"))).await;
    assert_eq!(r.json(), json!({"error": crate::authz::EXPIRED}));
    lab.link("POST", "/mail/unlink", Some(&botabot("oid-a"))).await;
    let stored_b = lab.broker.store().get("oid-b").await.unwrap().unwrap();
    lab.link("POST", "/mail/unlink", Some(&botabot("oid-b"))).await;

    let mut secret: Vec<String> = lab.entra.secrets.lock().unwrap().clone();
    secret.extend([
        CLIENT_SECRET.to_string(),
        SA.to_string(),
        actor("a"),
        actor("b"),
        actor("c"),
        q["state"].clone(),
        wrong["state"].clone(),
        stored_b.refresh_token.expose_secret().to_string(),
    ]);
    let lines = testutil::log_lines();
    // The broker did log its decisions...
    assert!(lines.iter().any(|l| l.contains("audit") && l.contains("person=oid-a")), "no audit lines");
    // ...and nothing secret, from any crate, at any level. (JWT signatures are long; checking
    // whole tokens and their signature parts catches a token logged in part.)
    for s in &secret {
        let needles: Vec<&str> = std::iter::once(s.as_str()).chain(s.split('.').filter(|p| p.len() > 20)).collect();
        for line in &lines {
            for n in &needles {
                assert!(!line.contains(n), "a secret was logged: {line}");
            }
        }
    }
}

// --- The Agent ID exchange -------------------------------------------------------------------

const MAIL_ID: &str = "mail-agent-id";
const ASSIST_ID: &str = "assistant-agent-id";
const SCOPE: &str = "https://graph.microsoft.com/Mail.Read";

struct AgentLab {
    broker: Arc<Broker<MemoryStore>>,
    fake: Arc<testutil::FakeAgentEntra>,
}

/// A broker set up for Agent ID (blueprint, two agent identities, IMDS) against the fake tenant.
async fn agent_lab() -> AgentLab {
    let (url, fake) = testutil::fake_agent_entra(TENANT).await;
    let mut ids = AgentIds::parse(&format!(" kagent/mail={MAIL_ID}, kagent/assistant={ASSIST_ID} ,")).unwrap();
    ids.blueprint = testutil::BLUEPRINT.into();
    let config = Config {
        entra_audience: AUDIENCE.into(),
        mail_tenant_id: TENANT.into(),
        mail_client_id: MAIL_CLIENT.into(),
        mail_client_secret: Secret::new(CLIENT_SECRET.into()),
        mail_scope: "api://mail/access_as_user".into(),
        callback_url: CALLBACK.into(),
        token_base_url: url.clone(),
        link_ttl: Duration::from_secs(600),
        mail_agents: crate::mail_agents(None),
        agent_ids: Some(ids),
        uami_client_id: Some(testutil::UAMI.into()),
        imds_url: url,
    };
    let broker = Broker::new(
        config,
        Identity::new("http://127.0.0.1:9", "/nonexistent", ISSUER),
        EntraVerifier::new(ISSUER, "http://127.0.0.1:9/keys"),
        MemoryStore::default(),
    )
    .unwrap();
    AgentLab { broker, fake }
}

/// The person's own token, as the fake tenant knows it.
fn user(oid: &str) -> Secret {
    Secret::new(format!("user-{oid}"))
}

impl AgentLab {
    async fn token(&self, agent: &str, oid: &str, scope: &str) -> Result<String, TokenError> {
        self.broker.agent_token(agent, oid, &user(oid), scope).await.map(|t| t.expose_secret().to_string())
    }

    fn count(&self, grant: &str) -> usize {
        self.fake.grants().iter().filter(|g| g.as_str() == grant).count()
    }
}

const CC: &str = "client_credentials";
const OBO: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

#[tokio::test]
async fn agent_token_does_three_steps() {
    testutil::log_lines();
    let lab = agent_lab().await;
    let token = lab.token("kagent/mail", "oid-sam", SCOPE).await.unwrap();
    assert!(token.starts_with(&format!("obo-{MAIL_ID}-user-oid-sam-")), "{token}");

    let imds = lab.fake.imds.lock().unwrap().clone();
    assert_eq!(imds.len(), 1, "one IMDS call");
    let reqs = lab.fake.requests.lock().unwrap().clone();
    assert_eq!(lab.fake.grants(), [CC, OBO], "T1, then OBO");
    let (t1, obo) = (&reqs[0], &reqs[1]);
    assert_eq!(t1["client_id"], testutil::BLUEPRINT);
    assert_eq!(t1["client_assertion_type"], testutil::JWT_BEARER);
    assert_eq!(t1["client_assertion"], imds[0], "the blueprint's credential is the IMDS token");
    assert_eq!(t1["scope"], "api://AzureADTokenExchange/.default");
    assert_eq!(t1["fmi_path"], MAIL_ID);
    let issued: Vec<String> = lab.fake.t1s.lock().unwrap().keys().cloned().collect();
    assert_eq!(issued.len(), 1);
    assert_eq!(obo["client_id"], MAIL_ID);
    assert_eq!(obo["client_assertion_type"], testutil::JWT_BEARER);
    assert_eq!(obo["client_assertion"], issued[0], "the OBO's credential is the T1 it was issued");
    assert_eq!(obo["assertion"], "user-oid-sam");
    assert_eq!(obo["scope"], SCOPE);
    assert_eq!(obo["requested_token_use"], "on_behalf_of");
    assert!(!obo.contains_key("fmi_path") && !t1.contains_key("assertion"));

    // Nothing secret in the logs: not the IMDS token, T1, the user's token or the result.
    let mut secrets = lab.fake.secrets.lock().unwrap().clone();
    secrets.push(user("oid-sam").expose_secret().to_string());
    for line in testutil::log_lines() {
        for s in &secrets {
            assert!(!line.contains(s.as_str()), "a secret was logged: {line}");
        }
    }
}

#[tokio::test]
async fn t1_cached_per_agent() {
    let lab = agent_lab().await;
    lab.token("kagent/mail", "oid-sam", SCOPE).await.unwrap();
    lab.token("kagent/mail", "oid-jamie", SCOPE).await.unwrap();
    assert_eq!(lab.count(CC), 1, "one T1 for two calls as the same agent");
    assert_eq!(lab.count(OBO), 2);
    // Another agent gets its own T1, for its own identity; the IMDS token is reused.
    lab.token("kagent/assistant", "oid-sam", "api://botabot/.default").await.unwrap();
    assert_eq!(lab.count(CC), 2);
    let reqs = lab.fake.requests.lock().unwrap().clone();
    let last_t1 = reqs.iter().rfind(|f| f["grant_type"] == CC).unwrap();
    assert_eq!(last_t1["fmi_path"], ASSIST_ID);
    assert_eq!(reqs.last().unwrap()["client_id"], ASSIST_ID);
    assert_eq!(lab.fake.imds.lock().unwrap().len(), 1, "IMDS token cached");
}

#[tokio::test]
async fn final_token_cached_per_person() {
    let lab = agent_lab().await;
    let sam = lab.token("kagent/mail", "oid-sam", SCOPE).await.unwrap();
    let jamie = lab.token("kagent/mail", "oid-jamie", SCOPE).await.unwrap();
    assert_eq!(lab.count(OBO), 2, "one OBO per person");
    assert_ne!(sam, jamie);
    assert!(sam.contains("user-oid-sam-") && jamie.contains("user-oid-jamie-"), "each gets their own");
    let again = lab.token("kagent/mail", "oid-sam", SCOPE).await.unwrap();
    assert_eq!(again, sam);
    assert_eq!(lab.count(OBO), 2, "sam again: cached, no request");
    // The cache is per agent and per scope too.
    let other_scope = lab.token("kagent/mail", "oid-sam", "https://graph.microsoft.com/User.Read").await.unwrap();
    assert_ne!(other_scope, sam);
    let other_agent = lab.token("kagent/assistant", "oid-sam", SCOPE).await.unwrap();
    assert!(other_agent.starts_with(&format!("obo-{ASSIST_ID}-")), "{other_agent}");
    assert_eq!(lab.count(OBO), 4);
}

#[tokio::test]
async fn agent_token_concurrent_is_single_flight() {
    let lab = agent_lab().await;
    let calls = (0..10).map(|_| {
        let broker = lab.broker.clone();
        tokio::spawn(async move {
            broker
                .agent_token("kagent/mail", "oid-sam", &user("oid-sam"), SCOPE)
                .await
                .unwrap()
                .expose_secret()
                .to_string()
        })
    });
    let tokens: HashSet<String> = futures_join(calls).await.into_iter().collect();
    assert_eq!(tokens.len(), 1);
    assert_eq!(lab.count(CC), 1, "one T1 for ten calls");
    assert_eq!(lab.count(OBO), 1, "one OBO for ten calls");
    assert_eq!(lab.fake.imds.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn unknown_agent_refused() {
    let lab = agent_lab().await;
    let r = lab.token("kagent/coder", "oid-sam", SCOPE).await;
    assert!(matches!(r, Err(TokenError::Refused(_))), "{r:?}");
    assert!(lab.fake.requests.lock().unwrap().is_empty(), "no token request");
    assert!(lab.fake.imds.lock().unwrap().is_empty(), "no IMDS call");

    // A broker with no Agent ID settings (mail only, as today) refuses every agent.
    let mut config = lab.broker.config().clone();
    config.agent_ids = None;
    config.uami_client_id = None;
    let plain = Broker::new(
        config,
        Identity::new("http://127.0.0.1:9", "/nonexistent", ISSUER),
        EntraVerifier::new(ISSUER, "http://127.0.0.1:9/keys"),
        MemoryStore::default(),
    )
    .unwrap();
    let r = plain.agent_token("kagent/mail", "oid-sam", &user("oid-sam"), SCOPE).await;
    assert!(matches!(r, Err(TokenError::Refused(_))), "{r:?}");
    assert!(lab.fake.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn obo_consent_error_is_grant_error() {
    let lab = agent_lab().await;
    lab.fake.no_consent.lock().unwrap().insert(MAIL_ID.into());
    let r = lab.token("kagent/mail", "oid-sam", SCOPE).await;
    assert!(matches!(r, Err(TokenError::Grant(_))), "{r:?}");
    // Failures aren't cached: once consent is granted, the next call works.
    lab.fake.no_consent.lock().unwrap().clear();
    assert!(lab.token("kagent/mail", "oid-sam", SCOPE).await.is_ok());
    assert_eq!(lab.count(CC), 1, "the T1 was still good");
}

#[tokio::test]
async fn static_credential_is_the_assertion() {
    let cred = StaticCredential(Secret::new("cert-assertion".into()));
    assert_eq!(cred.assertion().await.unwrap().expose_secret(), "cert-assertion");
}

#[test]
fn agent_ids_parse() {
    let ids = AgentIds::parse("kagent/assistant=aaa-1, kagent/mail=bbb-2,,").unwrap();
    assert_eq!(ids.identity("kagent/assistant"), Some("aaa-1"));
    assert_eq!(ids.identity("kagent/mail"), Some("bbb-2"));
    assert_eq!(ids.identity("kagent/coder"), None);
    assert_eq!(ids.identity("mail"), None);
    assert!(AgentIds::parse("").unwrap().map.is_empty());
    for bad in ["kagent/mail", "kagent/mail=", "=abc", "mail=abc", "kagent/mail=a,kagent/mail=b", "kagent/mail=a b"] {
        assert!(AgentIds::parse(bad).is_err(), "{bad}");
    }
}
