//! The Microsoft 365 link, the Agent ID exchange and both ext_authz purposes, end to end against a
//! fake kagent, a fake Entra (token endpoint, JWKS) and an in-memory store.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use connector_core::Secret;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt as _;

use crate::agentid::{AgentIds, BlueprintCredential as _, FileCredential, StaticCredential};
use crate::ember::Embers;
use crate::identity::Identity;
use crate::store::{Link, LinkStore, MemoryStore};
use crate::testutil::{self, BLUEPRINT, CALLBACK, FakeEntra, FakeSession, ISSUER, LINK_APP, creator_id, jwt};
use crate::{Broker, Config, EntraVerifier, PersonToken, Purpose, TokenError, authz_router, link_router};

const TENANT: &str = "tenant-1";
const AUDIENCE: &str = "botabot-server";
const SA: &str = "kagent-sa-token";
const SERVER_SCOPE: &str = "api://botabot-server/access_as_user";
const MAIL_SCOPE: &str = "https://graph.microsoft.com/Mail.Read https://graph.microsoft.com/Calendars.Read";
const PROBE_SCOPE: &str = "https://graph.microsoft.com/Mail.Read";
const MAIL_ID: &str = "mail-agent-id";
const MAIL_PROBE_ID: &str = "mail-probe-agent-id";
const ASSIST_ID: &str = "assistant-agent-id";
const PROBE_ID: &str = "probe-agent-id";
/// The Botabot desktop app and Azure CLI: the only clients a person's sign-in may come from.
const BOTABOT_APP: &str = "botabot-app-id";
const AZ_CLI: &str = "az-cli-id";
const UNLINKED: &str =
    "the person hasn't connected Microsoft 365 yet: ask them to choose Connect Microsoft 365 in Botabot";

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
    kagent: String,
    sa_file: String,
}

fn agent_ids() -> AgentIds {
    let mut ids = AgentIds::parse(&format!(
        " kagent/mail={MAIL_ID}, kagent/mail-probe={MAIL_PROBE_ID}, kagent/assistant={ASSIST_ID},kagent/probe={PROBE_ID} ,"
    ))
    .unwrap();
    ids.blueprint = BLUEPRINT.into();
    ids
}

/// A file holding [`testutil::SVID`], as spiffe-helper keeps ms-broker's JWT-SVID. One per call:
/// tests run in parallel, and rewriting a shared file races its readers.
fn svid_file() -> std::path::PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("ms-broker-svid-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("token-{}", N.fetch_add(1, Ordering::SeqCst)));
    std::fs::write(&path, format!("{}\n", testutil::SVID)).unwrap();
    path
}

fn config(entra_url: &str, ttl: Duration) -> Config {
    Config {
        entra_audience: AUDIENCE.into(),
        tenant_id: TENANT.into(),
        link_app_id: LINK_APP.into(),
        callback_url: CALLBACK.into(),
        token_base_url: entra_url.into(),
        graph_base_url: "http://127.0.0.1:9".into(),
        link_ttl: ttl,
        mail_agents: crate::mail_agents(None),
        calendar_agents: crate::calendar_agents(None),
        delegate_from: crate::delegate_from(None),
        charts_from: crate::charts_from(None),
        server_scope: SERVER_SCOPE.into(),
        agent_ids: agent_ids(),
        assertion_file: svid_file(),
        person_clients: vec![BOTABOT_APP.into(), AZ_CLI.into()],
        kagent_gateway_url: "http://127.0.0.1:9".into(),
        ingest_url: "http://127.0.0.1:9/ingest".into(),
        embers: Embers::default(),
        approvals_app_id: String::new(),
    }
}

/// Sessions: `a` (mail, created by oid-a), `b` (mail, oid-b), `c` (mail, oid-c, never linked),
/// `sched` (a service account, as a run with no person behind it), `assist` and `assist-b` (the
/// assistant, for oid-a and oid-b), `probe` (mail-probe, oid-a), `dprobe` (kagent/probe, oid-a),
/// `forge` (an agent with no identity, on no list unless a test adds it), `navi-mail` (mail) and
/// `navi` (the assistant), created by Navi's agent user ([`NAVI_OID`]).
async fn lab_with(ttl: Duration) -> Lab {
    lab_custom(ttl, |_| {}).await
}

/// [`lab_with`], with `change` applied to the config before the broker starts.
async fn lab_custom(ttl: Duration, change: impl FnOnce(&mut Config)) -> Lab {
    let sessions = vec![
        session("a", creator_id(ISSUER, "oid-a")),
        session("b", creator_id(ISSUER, "oid-b")),
        session("c", creator_id(ISSUER, "oid-c")),
        session("sched", "system:serviceaccount:kagent:scheduler".into()),
        FakeSession { agent: "assistant".into(), ..session("assist", creator_id(ISSUER, "oid-a")) },
        FakeSession { agent: "mail-probe".into(), ..session("probe", creator_id(ISSUER, "oid-a")) },
        FakeSession { agent: "probe".into(), ..session("dprobe", creator_id(ISSUER, "oid-a")) },
        FakeSession { agent: "forge".into(), ..session("forge", creator_id(ISSUER, "oid-a")) },
        FakeSession { agent: "assistant".into(), ..session("assist-b", creator_id(ISSUER, "oid-b")) },
        FakeSession { agent: "assistant".into(), ..session("sched-assist", "system:serviceaccount:kagent:x".into()) },
        // Navi's own sessions: created with its agent user's token, so their creator is its oid.
        session("navi-mail", creator_id(ISSUER, NAVI_OID)),
        FakeSession { agent: "assistant".into(), ..session("navi", creator_id(ISSUER, NAVI_OID)) },
    ];
    let kagent = testutil::fake_kagent(sessions, SA).await;
    let (entra_url, entra) = testutil::fake_entra(TENANT).await;
    let dir = std::env::temp_dir().join(format!("ms-broker-t5-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // One file per lab: tests run in parallel, and rewriting a shared file races its readers.
    static LABS: AtomicUsize = AtomicUsize::new(0);
    let sa_file = dir.join(format!("kagent-token-{}", LABS.fetch_add(1, Ordering::SeqCst)));
    std::fs::write(&sa_file, SA).unwrap();
    let mut cfg = config(&entra_url, ttl);
    // The fake kagent serves the gateway's /mcp too.
    cfg.kagent_gateway_url = kagent.clone();
    change(&mut cfg);
    let broker = Broker::new(
        cfg,
        Identity::new(&kagent, sa_file.to_str().unwrap(), ISSUER),
        EntraVerifier::new(ISSUER, &format!("{entra_url}/keys")),
        MemoryStore::default(),
    )
    .unwrap();
    Lab { broker, entra, entra_url, kagent, sa_file: sa_file.to_str().unwrap().to_string() }
}

async fn lab() -> Lab {
    lab_with(Duration::from_secs(600)).await
}

/// The person's Botabot sign-in token.
fn botabot(oid: &str) -> String {
    signed_in_with(oid, json!({ "azp": BOTABOT_APP }))
}

/// A Botabot sign-in token for `oid`, with `client` claims (azp or appid) as given.
fn signed_in_with(oid: &str, client: Value) -> String {
    let mut c = json!({ "aud": AUDIENCE, "oid": oid, "upn": format!("{oid}@example.com"), "roles": ["Botabot.User"] });
    for (k, v) in client.as_object().unwrap() {
        c[k] = v.clone();
    }
    jwt(c)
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

    /// The bearer token in the `authorization` header the broker returned.
    fn bearer(&self) -> String {
        let v = self.headers["authorization"].to_str().unwrap();
        v.strip_prefix("Bearer ").unwrap_or_else(|| panic!("not a bearer token")).to_string()
    }
}

async fn call(app: axum::Router, method: &str, uri: &str, bearer: Option<&str>) -> Reply {
    send(app, method, uri, bearer, String::new()).await
}

async fn send(app: axum::Router, method: &str, uri: &str, bearer: Option<&str>, body: String) -> Reply {
    send_with(app, method, uri, bearer, &[], body).await
}

/// [`send`], with `extra` headers too.
async fn send_with(
    app: axum::Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    extra: &[(&str, &str)],
    body: String,
) -> Reply {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(b) = bearer {
        req = req.header("authorization", format!("Bearer {b}"));
    }
    for (k, v) in extra {
        req = req.header(*k, *v);
    }
    if !body.is_empty() {
        req = req.header("content-type", "application/json");
    }
    let resp = app.oneshot(req.body(Body::from(body)).unwrap()).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    Reply { status, headers, body }
}

/// `POST /link/ember/cards/{card}/approve` with `bearer` and, when given, the approval token.
async fn approve_call(
    b: &Arc<Broker<MemoryStore>>,
    card: &str,
    bearer: &str,
    approval: Option<&str>,
    body: String,
) -> Reply {
    let extra: Vec<(&str, &str)> = approval.map(|a| ("x-botabot-approval-token", a)).into_iter().collect();
    let uri = format!("/link/ember/cards/{card}/approve");
    send_with(link_router(b.clone()), "POST", &uri, Some(bearer), &extra, body).await
}

impl Lab {
    async fn link(&self, method: &str, path: &str, bearer: Option<&str>) -> Reply {
        call(link_router(self.broker.clone()), method, path, bearer).await
    }

    /// The mail gateway's ext_authz (`:8081`).
    async fn authz(&self, actor_token: Option<&str>) -> Reply {
        call(authz_router(self.broker.clone(), Purpose::Mail), "POST", "/mail/mcp", actor_token).await
    }

    /// The delegate gateway's ext_authz (`:8082`).
    async fn delegate(&self, actor_token: Option<&str>) -> Reply {
        call(authz_router(self.broker.clone(), Purpose::Delegate), "POST", "/delegate/mcp", actor_token).await
    }

    /// Starts a link as `oid` at `path`; returns the authorize URL.
    async fn start_at(&self, path: &str, oid: &str) -> url::Url {
        let r = self.link("POST", path, Some(&botabot(oid))).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let url = url::Url::parse(r.json()["url"].as_str().unwrap()).unwrap();
        assert_eq!(url.path(), format!("/{TENANT}/oauth2/v2.0/authorize"));
        url
    }

    /// Starts a link as `oid`; returns the authorize URL's query parameters.
    async fn start(&self, oid: &str) -> HashMap<String, String> {
        self.start_at("/link/m365", oid).await.query_pairs().into_owned().collect()
    }

    /// Entra's side of the browser sign-in: the person `signs_in_as` gets a code for this link,
    /// which redeems for a token with audience `aud`.
    fn sign_in_for(&self, q: &HashMap<String, String>, signs_in_as: &str, aud: &str) -> String {
        let code = format!("code-{}-{}", signs_in_as, &q["state"][..8]);
        let entry = (signs_in_as.to_string(), q["code_challenge"].clone(), aud.to_string());
        self.entra.codes.lock().unwrap().insert(code.clone(), entry);
        self.entra.secrets.lock().unwrap().push(code.clone());
        code
    }

    fn sign_in(&self, q: &HashMap<String, String>, signs_in_as: &str) -> String {
        self.sign_in_for(q, signs_in_as, BLUEPRINT)
    }

    async fn callback(&self, code: &str, state: &str) -> Reply {
        self.link("GET", &format!("/link/m365/callback?code={code}&state={state}"), None).await
    }

    /// A link stored as if `oid` had linked earlier.
    async fn linked(&self, oid: &str) -> String {
        let rt = self.entra.seed(oid);
        self.store_link(oid, &rt).await;
        rt
    }

    async fn store_link(&self, oid: &str, rt: &str) {
        let link = Link {
            oid: oid.into(),
            upn: format!("{oid}@example.com"),
            refresh_token: Secret::new(rt.into()),
            linked_at: "2026-12-14T00:00:00Z".into(),
        };
        self.broker.store().put(&link).await.unwrap();
    }

    /// Who the agent token in a 200 was issued to: (agent identity, oid, scope).
    fn issued_to(&self, r: &Reply) -> (String, String, String) {
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        self.entra.obo(&r.bearer()).unwrap_or_else(|| panic!("not an agent token the tenant issued"))
    }

    fn count(&self, grant: &str) -> usize {
        self.entra.grants().iter().filter(|g| g.as_str() == grant).count()
    }
}

// --- the link flow ---

#[tokio::test]
async fn link_needs_a_botabot_sign_in() {
    let lab = lab().await;
    for start in ["/link/m365", "/mail/link"] {
        assert_eq!(lab.link("POST", start, None).await.status, StatusCode::UNAUTHORIZED);
        let no_role = jwt(json!({ "aud": AUDIENCE, "oid": "oid-a", "roles": [] }));
        assert_eq!(lab.link("POST", start, Some(&no_role)).await.status, StatusCode::UNAUTHORIZED);
        let wrong_aud = jwt(json!({ "aud": BLUEPRINT, "oid": "oid-a", "roles": ["Botabot.User"] }));
        assert_eq!(lab.link("POST", start, Some(&wrong_aud)).await.status, StatusCode::UNAUTHORIZED);
    }
    for (method, path) in
        [("GET", "/link/m365/status"), ("POST", "/link/m365/unlink"), ("GET", "/mail/status"), ("POST", "/mail/unlink")]
    {
        assert_eq!(lab.link(method, path, None).await.status, StatusCode::UNAUTHORIZED, "{path}");
    }
}

#[tokio::test]
async fn link_uses_blueprint_scope() {
    let lab = lab().await;
    let url = lab.start_at("/link/m365", "oid-a").await;
    assert!(url.as_str().contains(&format!("scope=api%3A%2F%2F{BLUEPRINT}%2Faccess_as_user")), "{}", url.as_str());
    let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
    // The link app is the client: the blueprint can't be one (AADSTS82018).
    assert_eq!(q["client_id"], LINK_APP);
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["redirect_uri"], CALLBACK);
    assert_eq!(q["scope"], format!("api://{BLUEPRINT}/access_as_user offline_access openid"));
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["prompt"], "select_account");
    assert!(q["state"].len() >= 32 && q["code_challenge"].len() == 43, "{q:?}");
    // Each link gets its own state and verifier.
    let q2 = lab.start("oid-a").await;
    assert_ne!(q["state"], q2["state"]);
    assert_ne!(q["code_challenge"], q2["code_challenge"]);
}

#[tokio::test]
async fn mail_aliases_still_work() {
    let lab = lab().await;
    let q: HashMap<String, String> = lab.start_at("/mail/link", "oid-a").await.query_pairs().into_owned().collect();
    assert_eq!(q["client_id"], LINK_APP);
    let code = lab.sign_in(&q, "oid-a");
    let r = lab.link("GET", &format!("/mail/callback?code={code}&state={}", q["state"]), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let s = lab.link("GET", "/mail/status", Some(&botabot("oid-a"))).await;
    assert_eq!(s.json()["linked"], true);
    assert_eq!(s.json(), lab.link("GET", "/link/m365/status", Some(&botabot("oid-a"))).await.json());
    let r = lab.link("POST", "/mail/unlink", Some(&botabot("oid-a"))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let s = lab.link("GET", "/link/m365/status", Some(&botabot("oid-a"))).await;
    assert_eq!(s.json(), json!({"linked": false}));
}

#[tokio::test]
async fn link_state_is_single_use_and_expires() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    let code = lab.sign_in(&q, "oid-a");
    assert_eq!(lab.callback(&code, "forged-state").await.status, StatusCode::BAD_REQUEST);
    assert_eq!(lab.callback(&code, &q["state"]).await.status, StatusCode::OK);
    // Used once: a replay is refused, even with a fresh code.
    let again = lab.sign_in(&q, "oid-a");
    assert_eq!(lab.callback(&again, &q["state"]).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(lab.callback(&again, "").await.status, StatusCode::BAD_REQUEST);

    // A state past its lifetime is refused and links nothing.
    let lab = lab_with(Duration::ZERO).await;
    let q = lab.start("oid-b").await;
    let code = lab.sign_in(&q, "oid-b");
    let r = lab.callback(&code, &q["state"]).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(lab.broker.store().get("oid-b").await.unwrap().is_none());
}

#[tokio::test]
async fn callback_rejects_a_different_account() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    let code = lab.sign_in(&q, "oid-b");
    let r = lab.callback(&code, &q["state"]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.body.contains("You signed in as a different account than the one linking."), "{}", r.body);
    assert!(lab.broker.store().get("oid-a").await.unwrap().is_none());
    assert!(lab.broker.store().get("oid-b").await.unwrap().is_none());
    // And A's sessions get nothing from it.
    assert_eq!(lab.authz(Some(&actor("a"))).await.json(), json!({ "error": UNLINKED }));
    assert_eq!(lab.count(OBO), 0);
}

#[tokio::test]
async fn callback_needs_a_token_for_the_blueprint() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    let code = lab.sign_in_for(&q, "oid-a", "some-other-api");
    assert_eq!(lab.callback(&code, &q["state"]).await.status, StatusCode::FORBIDDEN);
    assert!(lab.broker.store().get("oid-a").await.unwrap().is_none());
    // `api://<blueprint>` is the same audience.
    let q = lab.start("oid-a").await;
    let code = lab.sign_in_for(&q, "oid-a", &format!("api://{BLUEPRINT}"));
    assert_eq!(lab.callback(&code, &q["state"]).await.status, StatusCode::OK);
}

#[tokio::test]
async fn callback_reports_a_declined_sign_in() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    let r = lab.link("GET", &format!("/link/m365/callback?error=access_denied&state={}", q["state"]), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("access_denied") && !r.body.contains("<script"), "{}", r.body);
    assert!(lab.broker.store().get("oid-a").await.unwrap().is_none());
}

#[tokio::test]
async fn callback_stores_refresh_token() {
    let lab = lab().await;
    let q = lab.start("oid-a").await;
    let code = lab.sign_in(&q, "oid-a");
    let r = lab.callback(&code, &q["state"]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body.contains("Microsoft 365 connected. You can close this tab."), "{}", r.body);
    assert_eq!(r.headers["cache-control"], "no-store");
    let link = lab.broker.store().get("oid-a").await.unwrap().unwrap();
    assert_eq!(link.upn, "oid-a@example.com");
    assert!(lab.entra.refresh.lock().unwrap().contains_key(link.refresh_token.expose_secret()));
    assert!(link.linked_at.ends_with('Z'), "{}", link.linked_at);

    // The redemption: the link app, with the SPIRE JWT-SVID as its credential.
    let reqs = lab.entra.requests.lock().unwrap().clone();
    let redeem = reqs.iter().find(|f| f["grant_type"] == "authorization_code").unwrap();
    assert_eq!(redeem["client_id"], LINK_APP);
    assert_eq!(redeem["client_assertion_type"], testutil::JWT_BEARER);
    assert_eq!(redeem["client_assertion"], testutil::SVID);
    assert!(!redeem.contains_key("client_secret"));

    let s = lab.link("GET", "/link/m365/status", Some(&botabot("oid-a"))).await;
    assert_eq!(s.json(), json!({"linked": true, "upn": "oid-a@example.com", "linked_at": link.linked_at}));
    let s = lab.link("GET", "/link/m365/status", Some(&botabot("oid-b"))).await;
    assert_eq!(s.json(), json!({"linked": false}));

    // The link is usable right away (the code's own token is cached, no refresh).
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(lab.issued_to(&r), (MAIL_ID.into(), "oid-a".into(), MAIL_SCOPE.into()));
    assert_eq!(lab.entra.refresh_calls.load(Ordering::SeqCst), 0);
}

// --- ext_authz ---

#[tokio::test]
async fn mail_authz_returns_agent_token_not_assertion() {
    let lab = lab().await;
    lab.linked("oid-a").await;
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.headers.get("x-user-assertion").is_none(), "the person's own token must not leave the broker");
    assert!(r.headers.get("x-botabot-caller").is_none() && r.headers.get("x-botabot-session").is_none());
    assert!(r.headers["authorization"].is_sensitive());
    // The mail agent's token for oid-a, for Graph Mail.Read: the three-step exchange.
    assert_eq!(lab.issued_to(&r), (MAIL_ID.into(), "oid-a".into(), MAIL_SCOPE.into()));
    let grants = lab.entra.grants();
    assert_eq!(grants, ["refresh_token", "client_credentials", "urn:ietf:params:oauth:grant-type:jwt-bearer"]);
    // The refresh: the link app, its credential the JWT-SVID, the blueprint's scope.
    let reqs = lab.entra.requests.lock().unwrap().clone();
    assert_eq!(reqs[0]["client_id"], LINK_APP);
    assert_eq!(reqs[0]["scope"], format!("api://{BLUEPRINT}/access_as_user offline_access"));
    assert_eq!(reqs[0]["client_assertion"], testutil::SVID);
    // Cached: a second call makes no request.
    let r2 = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r2.bearer(), r.bearer());
    assert_eq!(lab.entra.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn delegate_authz_returns_three_headers() {
    let lab = lab().await;
    lab.linked("oid-a").await;
    let r = lab.delegate(Some(&actor("assist"))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(lab.issued_to(&r), (ASSIST_ID.into(), "oid-a".into(), SERVER_SCOPE.into()));
    assert_eq!(r.headers["x-botabot-caller"], "kagent/assistant");
    assert_eq!(r.headers["x-botabot-session"], "session-assist");
    assert!(r.headers.get("x-user-assertion").is_none());
    // kagent/probe is on DELEGATE_FROM too.
    let r = lab.delegate(Some(&actor("dprobe"))).await;
    assert_eq!(lab.issued_to(&r), (PROBE_ID.into(), "oid-a".into(), SERVER_SCOPE.into()));
    assert_eq!(r.headers["x-botabot-caller"], "kagent/probe");
    assert_eq!(r.headers["x-botabot-session"], "session-dprobe");
    // One refresh served both agents.
    assert_eq!(lab.entra.refresh_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn delegate_refuses_other_callers() {
    let lab = lab().await;
    lab.linked("oid-a").await;
    for (who, agent) in [("probe", "kagent/mail-probe"), ("a", "kagent/mail"), ("forge", "kagent/forge")] {
        let r = lab.delegate(Some(&actor(who))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
        assert_eq!(r.json(), json!({ "error": format!("{agent} may not use delegate") }));
        assert!(r.headers.get("authorization").is_none() && r.headers.get("x-botabot-caller").is_none());
    }
    assert!(lab.entra.requests.lock().unwrap().is_empty(), "no token was minted for them");
}

#[tokio::test]
async fn unlinked_message() {
    let lab = lab().await;
    for r in [lab.authz(Some(&actor("c"))).await, lab.delegate(Some(&actor("assist"))).await] {
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert_eq!(
            r.json(),
            json!({"error": "the person hasn't connected Microsoft 365 yet: ask them to choose Connect Microsoft 365 in Botabot"})
        );
        assert!(r.headers.get("authorization").is_none());
    }

    // A session no person created (a run under a service account) gets nothing either.
    for r in [lab.authz(Some(&actor("sched"))).await, lab.delegate(Some(&actor("sched-assist"))).await] {
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
        assert!(r.json()["error"].as_str().unwrap().contains("signed-in person"), "{}", r.body);
        assert!(r.headers.get("authorization").is_none());
    }

    // Unlinking ends it, even with tokens cached.
    lab.linked("oid-a").await;
    assert_eq!(lab.authz(Some(&actor("a"))).await.status, StatusCode::OK);
    let r = lab.link("POST", "/link/m365/unlink", Some(&botabot("oid-a"))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(lab.broker.store().get("oid-a").await.unwrap().is_none());
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r.json(), json!({ "error": UNLINKED }));
    assert!(r.headers.get("authorization").is_none());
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
            assert_eq!(lab.issued_to(&r).1, oid);
        }
        for (who, oid) in [("assist-b", "oid-b"), ("assist", "oid-a")] {
            assert_eq!(lab.issued_to(&lab.delegate(Some(&actor(who))).await).1, oid);
        }
    }
    let used = lab.entra.used.lock().unwrap().clone();
    assert_eq!(used, vec![rt_b, rt_a], "each person's token comes from their own refresh token");
}

/// The actor token's audience (`kagent-agent-info`) is shared with other services every agent
/// calls. Only the mail agents may get a mail token, so a session of an agent with a way out (the
/// assistant, with Exa) never gets one, however its actor token reached the mail gateway.
#[tokio::test]
async fn authz_only_for_the_mail_agents() {
    let lab = lab().await;
    lab.linked("oid-a").await;
    let r = lab.authz(Some(&actor("assist"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.json(), json!({"error": "kagent/assistant may not use mail"}));
    assert!(r.headers.get("authorization").is_none());
    assert!(lab.entra.requests.lock().unwrap().is_empty(), "no token was minted for it");
    // The same person's mail-probe session gets its own agent's token.
    let r = lab.authz(Some(&actor("probe"))).await;
    assert_eq!(lab.issued_to(&r), (MAIL_PROBE_ID.into(), "oid-a".into(), PROBE_SCOPE.into()));
}

#[test]
fn agent_list_settings() {
    use crate::{delegate_from, mail_agents};
    assert_eq!(mail_agents(None), vec!["kagent/mail".to_string(), "kagent/mail-probe".to_string()]);
    assert_eq!(mail_agents(Some(" kagent/mail , ,other/x ")), vec!["kagent/mail".to_string(), "other/x".to_string()]);
    assert_eq!(mail_agents(Some("  ")), mail_agents(None));
    assert_eq!(delegate_from(None), vec!["kagent/assistant".to_string(), "kagent/probe".to_string()]);
    assert_eq!(delegate_from(Some("kagent/x")), vec!["kagent/x".to_string()]);
}

#[test]
fn purposes_fix_their_scopes() {
    let c = config("http://127.0.0.1:9", Duration::from_secs(1));
    assert_eq!(Purpose::Mail.scope(&c, "kagent/mail"), MAIL_SCOPE);
    // mail-probe has no calendar consent: exactly Mail.Read.
    assert_eq!(Purpose::Mail.scope(&c, "kagent/mail-probe"), PROBE_SCOPE);
    assert_eq!(Purpose::Delegate.scope(&c, "kagent/mail"), SERVER_SCOPE);
    assert_eq!(crate::calendar_agents(Some(" x/y ")), vec!["x/y".to_string()]);
    assert_eq!(Purpose::Mail.callers(&c), crate::mail_agents(None).as_slice());
    assert_eq!(Purpose::Delegate.callers(&c), crate::delegate_from(None).as_slice());
    assert_eq!((Purpose::Mail.name(), Purpose::Delegate.name()), ("mail", "delegate"));
}

#[tokio::test]
async fn authz_invalid_grant_says_connect_again() {
    let lab = lab().await;
    let rt = lab.linked("oid-a").await;
    lab.entra.revoked.lock().unwrap().insert(rt);
    for r in [lab.authz(Some(&actor("a"))).await, lab.delegate(Some(&actor("assist"))).await] {
        assert_eq!(r.status, StatusCode::FORBIDDEN);
        assert_eq!(r.json(), json!({"error": crate::authz::EXPIRED}));
        assert!(r.json()["error"].as_str().unwrap().contains("Connect Microsoft 365"));
        assert!(r.headers.get("authorization").is_none());
    }
}

/// A refreshed token that names someone else is never used, and never passed on.
#[tokio::test]
async fn refreshed_token_for_someone_else_is_refused() {
    let lab = lab().await;
    let rt_b = lab.entra.seed("oid-b");
    lab.store_link("oid-a", &rt_b).await;
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    assert!(r.headers.get("authorization").is_none());
    assert_eq!(lab.count(OBO), 0, "no agent token for anyone");
}

/// The rotated refresh token continues the grant stored under this oid whatever the access token
/// says: it is saved even when the access token then fails to verify (say, the JWKS is mid-rotation).
#[tokio::test]
async fn rotated_refresh_token_saved_even_if_verification_fails() {
    let lab = lab().await;
    let old_rt = lab.linked("oid-a").await;
    *lab.entra.refresh_aud.lock().unwrap() = Some("not-the-blueprint".into());
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    assert!(r.headers.get("authorization").is_none());
    assert_eq!(lab.count(OBO), 0, "the unverified token was not used");
    let stored = lab.broker.store().get("oid-a").await.unwrap().unwrap();
    assert_ne!(stored.refresh_token.expose_secret(), old_rt, "rotated refresh token lost");
    assert!(lab.entra.refresh.lock().unwrap().contains_key(stored.refresh_token.expose_secret()));
    // The next call uses the saved one and works.
    *lab.entra.refresh_aud.lock().unwrap() = None;
    assert_eq!(lab.authz(Some(&actor("a"))).await.status, StatusCode::OK);
    assert_eq!(lab.entra.used.lock().unwrap().last().unwrap(), stored.refresh_token.expose_secret());
}

/// An OBO grant error (not a consent gap) isn't "your link expired": connecting again may not fix
/// it, so the message says to try and then tell the admin, and the audit line names Entra's code.
#[tokio::test]
async fn agent_grant_error_has_its_own_message() {
    testutil::log_lines();
    let lab = lab().await;
    lab.linked("oid-b").await;
    lab.entra.obo_grant_error.lock().unwrap().insert(ASSIST_ID.into());
    let r = lab.delegate(Some(&actor("assist-b"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(
        r.json(),
        json!({"error": "Microsoft 365 refused this agent for the person: try Connect Microsoft 365 again; if that doesn't help, tell the lab's admin"})
    );
    assert!(r.headers.get("authorization").is_none());
    let lines = testutil::log_lines();
    assert!(
        lines.iter().any(|l| l.contains("person=oid-b")
            && l.contains("decision=deny-agent-refused")
            && l.contains("invalid_grant")),
        "no audit line with Entra's code"
    );
}

#[tokio::test]
async fn expired_audit_names_entras_code() {
    testutil::log_lines();
    let lab = lab().await;
    let rt = lab.linked("oid-c").await;
    lab.entra.revoked.lock().unwrap().insert(rt);
    assert_eq!(lab.authz(Some(&actor("c"))).await.json(), json!({"error": crate::authz::EXPIRED}));
    let lines = testutil::log_lines();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("person=oid-c") && l.contains("decision=deny-expired") && l.contains("invalid_grant")),
        "deny-expired carries no code"
    );
}

#[tokio::test]
async fn agent_without_consent_is_a_setup_gap() {
    let lab = lab().await;
    lab.linked("oid-a").await;
    lab.entra.no_consent.lock().unwrap().insert(MAIL_ID.into());
    let r = lab.authz(Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.json(), json!({"error": "this agent isn't set up for Microsoft 365 yet; tell the lab's admin"}));
    assert!(r.headers.get("authorization").is_none());
    // The link is untouched: once the grant exists, the same link works.
    assert!(lab.broker.store().get("oid-a").await.unwrap().is_some());
    lab.entra.no_consent.lock().unwrap().clear();
    assert_eq!(lab.authz(Some(&actor("a"))).await.status, StatusCode::OK);

    // An allowed caller with no agent identity is the same gap.
    let mut c = config(&lab.entra_url, Duration::from_secs(600));
    c.mail_agents.push("kagent/forge".into());
    let broker = Broker::new(
        c,
        Identity::new(&lab.kagent, &lab.sa_file, ISSUER),
        EntraVerifier::new(ISSUER, &format!("{}/keys", lab.entra_url)),
        MemoryStore::default(),
    )
    .unwrap();
    let rt = lab.entra.seed("oid-a");
    broker
        .store()
        .put(&Link { oid: "oid-a".into(), upn: "a".into(), refresh_token: Secret::new(rt), linked_at: String::new() })
        .await
        .unwrap();
    let r = call(authz_router(broker, Purpose::Mail), "GET", "/", Some(&actor("forge"))).await;
    assert_eq!(r.json(), json!({"error": crate::authz::NOT_SET_UP}), "{}", r.body);
}

#[tokio::test]
async fn authz_concurrent_refresh_is_single_flight() {
    let lab = lab().await;
    let old_rt = lab.linked("oid-a").await;
    let calls = (0..10).map(|i| {
        let broker = lab.broker.clone();
        let (purpose, who) = if i % 2 == 0 { (Purpose::Mail, "a") } else { (Purpose::Delegate, "assist") };
        tokio::spawn(async move { call(authz_router(broker, purpose), "GET", "/", Some(&actor(who))).await })
    });
    let replies: Vec<Reply> = futures_join(calls).await;
    let tokens: HashSet<String> = replies
        .iter()
        .map(|r| {
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
            r.bearer()
        })
        .collect();
    assert_eq!(tokens.len(), 2, "one token per agent");
    assert_eq!(lab.entra.refresh_calls.load(Ordering::SeqCst), 1, "one refresh for ten calls");
    assert_eq!(lab.count(OBO), 2, "one OBO per agent");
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
    // Warm the session lookup and the credential, so the call below is in Entra's 100 ms refresh
    // when it's dropped.
    lab.broker.identity.owner(&actor("a")).await.unwrap();
    lab.broker.agents.credential.assertion().await.unwrap();
    // The gateway gives up on ext_authz (its timeout) while Entra is still answering.
    let r = tokio::time::timeout(Duration::from_millis(40), lab.authz(Some(&actor("a")))).await;
    assert!(r.is_err(), "the fake Entra takes 100 ms to answer");
    // The refresh still finishes, and the rotated refresh token is saved.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let stored = lab.broker.store().get("oid-a").await.unwrap().unwrap();
    assert_ne!(stored.refresh_token.expose_secret(), old_rt, "rotated refresh token lost");
    assert!(lab.entra.refresh.lock().unwrap().contains_key(stored.refresh_token.expose_secret()));
    // And its tokens are cached for the next call.
    assert_eq!(lab.authz(Some(&actor("a"))).await.status, StatusCode::OK);
    assert_eq!(lab.entra.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(lab.count(OBO), 1);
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
        for r in [lab.authz(bearer).await, lab.delegate(bearer).await] {
            assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{bearer:?}");
            assert_eq!(r.json(), json!({"error": "no session identity on this request"}));
            assert!(r.headers.get("authorization").is_none());
        }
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
    assert!(r.headers.get("authorization").is_none());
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
    let r = call(authz_router(down, Purpose::Mail), "GET", "/", Some(&actor("a"))).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
}

#[tokio::test]
async fn logs_never_contain_tokens() {
    testutil::log_lines();
    let lab = lab().await;
    // A full life: link, use, rotate, expire, unlink.
    let q = lab.start("oid-a").await;
    let code = lab.sign_in(&q, "oid-a");
    assert_eq!(lab.callback(&code, &q["state"]).await.status, StatusCode::OK);
    lab.linked("oid-b").await;
    assert_eq!(lab.authz(Some(&actor("a"))).await.status, StatusCode::OK);
    assert_eq!(lab.authz(Some(&actor("b"))).await.status, StatusCode::OK);
    assert_eq!(lab.delegate(Some(&actor("assist-b"))).await.status, StatusCode::OK);
    assert_eq!(lab.authz(Some(&actor("c"))).await.status, StatusCode::FORBIDDEN);
    let wrong = lab.start("oid-a").await;
    let other = lab.sign_in(&wrong, "oid-b");
    assert_eq!(lab.callback(&other, &wrong["state"]).await.status, StatusCode::FORBIDDEN);
    // A link that stops working (invalid_grant) is logged too.
    let rt_c = lab.linked("oid-c").await;
    lab.entra.revoked.lock().unwrap().insert(rt_c.clone());
    let r = lab.authz(Some(&actor("c"))).await;
    assert_eq!(r.json(), json!({"error": crate::authz::EXPIRED}));
    lab.link("POST", "/link/m365/unlink", Some(&botabot("oid-a"))).await;
    let stored_b = lab.broker.store().get("oid-b").await.unwrap().unwrap();
    lab.link("POST", "/link/m365/unlink", Some(&botabot("oid-b"))).await;

    let mut secret: Vec<String> = lab.entra.secrets.lock().unwrap().clone();
    secret.extend([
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

// --- Settings ----------------------------------------------------------------------------------

fn env(over: &[(&str, Option<&str>)]) -> impl Fn(&str) -> Option<String> {
    let mut m: HashMap<String, String> = [
        ("ENTRA_AUDIENCE", AUDIENCE),
        ("TENANT_ID", TENANT),
        ("LINK_APP_ID", LINK_APP),
        ("CALLBACK_URL", CALLBACK),
        ("BLUEPRINT_APP_ID", "0b1c-bp"),
        ("AGENT_IDS", "kagent/mail=aa-1,kagent/assistant=bb-2"),
        ("BLUEPRINT_ASSERTION_FILE", "/run/spire/jwt/token"),
        ("SERVER_SCOPE", SERVER_SCOPE),
        ("PERSON_CLIENTS", "dd-4, 04b07795-8ddb-461a-bbee-02f9e1bf7b46"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    for (k, v) in over {
        match v {
            Some(v) => m.insert(k.to_string(), v.to_string()),
            None => m.remove(*k),
        };
    }
    move |k| m.get(k).cloned()
}

#[test]
fn from_env_reads_every_setting() {
    let c = Config::from_lookup(env(&[])).unwrap();
    assert_eq!((c.tenant_id.as_str(), c.link_app_id.as_str()), (TENANT, LINK_APP));
    assert_eq!(c.agent_ids.blueprint, "0b1c-bp");
    assert_eq!(c.agent_ids.identity("kagent/assistant"), Some("bb-2"));
    assert_eq!(c.assertion_file, std::path::Path::new("/run/spire/jwt/token"));
    assert_eq!(c.server_scope, SERVER_SCOPE);
    assert_eq!(c.token_base_url, "https://login.microsoftonline.com");
    assert_eq!(c.mail_agents, crate::mail_agents(None));
    assert_eq!(c.delegate_from, crate::delegate_from(None));
    assert_eq!(c.charts_from, crate::charts_from(None));
    assert_eq!(c.blueprint_scope(), "api://0b1c-bp/access_as_user");
    assert_eq!(c.person_clients, ["dd-4", "04b07795-8ddb-461a-bbee-02f9e1bf7b46"]);
    assert_eq!(c.kagent_gateway_url, "http://kagent.agentgateway-system.svc.cluster.local:8083");

    let c = Config::from_lookup(env(&[
        ("DELEGATE_FROM", Some("kagent/assistant")),
        ("CHARTS_FROM", Some("kagent/assistant")),
        ("MAIL_AGENTS", Some("kagent/mail")),
        ("TOKEN_BASE_URL", Some("http://127.0.0.1:2/")),
        ("KAGENT_GATEWAY_URL", Some("http://127.0.0.1:3/")),
    ]))
    .unwrap();
    assert_eq!(c.kagent_gateway_url, "http://127.0.0.1:3");
    assert_eq!(c.delegate_from, ["kagent/assistant"]);
    assert_eq!(c.charts_from, ["kagent/assistant"]);
    assert_eq!(c.mail_agents, ["kagent/mail"]);
    assert_eq!(c.token_base_url, "http://127.0.0.1:2");
}

/// Agent ID's settings go together: the link, mail and delegation all need every one of them, so
/// a broker with only some (or none) refuses to start, naming what's missing.
#[test]
fn from_env_agent_id_settings_all_or_none_refused() {
    let agent_id =
        ["BLUEPRINT_APP_ID", "AGENT_IDS", "BLUEPRINT_ASSERTION_FILE", "LINK_APP_ID", "SERVER_SCOPE", "PERSON_CLIENTS"];
    for k in agent_id.iter().chain(&["ENTRA_AUDIENCE", "TENANT_ID", "CALLBACK_URL"]) {
        for v in [None, Some("  ")] {
            let e = Config::from_lookup(env(&[(k, v)])).unwrap_err().to_string();
            assert!(e.contains(k), "{k}={v:?}: {e}");
        }
    }
    let none: Vec<(&str, Option<&str>)> = agent_id.iter().map(|k| (*k, None)).collect();
    assert!(Config::from_lookup(env(&none)).is_err(), "none of them: still refused");
    for (k, v) in [
        ("CALLBACK_URL", "http://lab.example/link/m365/callback"),
        ("TENANT_ID", "tenant/../x"),
        ("BLUEPRINT_APP_ID", "bp/../x"),
        ("AGENT_IDS", "kagent/mail"),
        ("TOKEN_BASE_URL", "file:///etc/passwd"),
        ("SERVER_SCOPE", "https://graph.microsoft.com/.default"),
        ("SERVER_SCOPE", "api://botabot-server"),
        ("SERVER_SCOPE", "api://botabot server/access_as_user"),
        ("SERVER_SCOPE", "api://botabot-server/access_as_user extra"),
        ("SERVER_SCOPE", "api:///access_as_user"),
        ("SERVER_SCOPE", "api://botabot-server/"),
        ("SERVER_SCOPE", "api://botabot-server/a/b"),
        ("SERVER_SCOPE", "api://bot/abot/access_as_user"),
        // A person's client can never be an agent identity or the blueprint.
        ("PERSON_CLIENTS", "dd-4,bb-2"),
        ("PERSON_CLIENTS", "0b1c-bp"),
        ("PERSON_CLIENTS", "dd/../4"),
        ("PERSON_CLIENTS", " , "),
    ] {
        assert!(Config::from_lookup(env(&[(k, Some(v))])).is_err(), "{k}={v} accepted");
    }
}

// --- The Agent ID exchange -------------------------------------------------------------------

/// A person's token as the fake tenant knows it, with the oid it belongs to.
fn person(oid: &str) -> PersonToken {
    PersonToken { oid: oid.into(), token: Secret::new(format!("user-{oid}")) }
}

impl Lab {
    async fn token(&self, agent: &str, oid: &str, purpose: Purpose) -> Result<String, TokenError> {
        self.broker.agent_token(agent, &person(oid), purpose).await.map(|t| t.expose_secret().to_string())
    }
}

const CC: &str = "client_credentials";
const OBO: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

#[tokio::test]
async fn agent_token_does_three_steps() {
    testutil::log_lines();
    let lab = lab().await;
    let token = lab.token("kagent/mail", "oid-sam", Purpose::Mail).await.unwrap();
    assert!(token.starts_with(&format!("obo-{MAIL_ID}-user-oid-sam-")), "{token}");

    let reqs = lab.entra.requests.lock().unwrap().clone();
    assert_eq!(lab.entra.grants(), [CC, OBO], "T1, then OBO");
    let (t1, obo) = (&reqs[0], &reqs[1]);
    assert_eq!(t1["client_id"], BLUEPRINT);
    assert_eq!(t1["client_assertion_type"], testutil::JWT_BEARER);
    assert_eq!(t1["client_assertion"], testutil::SVID, "the blueprint's credential is the JWT-SVID");
    assert_eq!(t1["scope"], "api://AzureADTokenExchange/.default");
    assert_eq!(t1["fmi_path"], MAIL_ID);
    let issued: Vec<String> = lab.entra.t1s.lock().unwrap().keys().cloned().collect();
    assert_eq!(issued.len(), 1);
    assert_eq!(obo["client_id"], MAIL_ID);
    assert_eq!(obo["client_assertion_type"], testutil::JWT_BEARER);
    assert_eq!(obo["client_assertion"], issued[0], "the OBO's credential is the T1 it was issued");
    assert_eq!(obo["assertion"], "user-oid-sam");
    assert_eq!(obo["scope"], MAIL_SCOPE);
    assert_eq!(obo["requested_token_use"], "on_behalf_of");
    assert!(!obo.contains_key("fmi_path") && !t1.contains_key("assertion"));

    // Nothing secret in the logs: not the JWT-SVID, T1, the user's token or the result.
    let mut secrets = lab.entra.secrets.lock().unwrap().clone();
    secrets.push(person("oid-sam").token.expose_secret().to_string());
    for line in testutil::log_lines() {
        for s in &secrets {
            assert!(!line.contains(s.as_str()), "a secret was logged: {line}");
        }
    }
}

#[tokio::test]
async fn t1_cached_per_agent() {
    let lab = lab().await;
    lab.token("kagent/mail", "oid-sam", Purpose::Mail).await.unwrap();
    lab.token("kagent/mail", "oid-jamie", Purpose::Mail).await.unwrap();
    assert_eq!(lab.count(CC), 1, "one T1 for two calls as the same agent");
    assert_eq!(lab.count(OBO), 2);
    // Another agent gets its own T1, for its own identity, with the same JWT-SVID.
    lab.token("kagent/assistant", "oid-sam", Purpose::Delegate).await.unwrap();
    assert_eq!(lab.count(CC), 2);
    let reqs = lab.entra.requests.lock().unwrap().clone();
    let last_t1 = reqs.iter().rfind(|f| f["grant_type"] == CC).unwrap();
    assert_eq!(last_t1["fmi_path"], ASSIST_ID);
    assert_eq!(reqs.last().unwrap()["client_id"], ASSIST_ID);
    assert_eq!(reqs.last().unwrap()["scope"], SERVER_SCOPE);
}

#[tokio::test]
async fn final_token_cached_per_person() {
    let lab = lab().await;
    let sam = lab.token("kagent/mail", "oid-sam", Purpose::Mail).await.unwrap();
    let jamie = lab.token("kagent/mail", "oid-jamie", Purpose::Mail).await.unwrap();
    assert_eq!(lab.count(OBO), 2, "one OBO per person");
    assert_ne!(sam, jamie);
    assert!(sam.contains("user-oid-sam-") && jamie.contains("user-oid-jamie-"), "each gets their own");
    let again = lab.token("kagent/mail", "oid-sam", Purpose::Mail).await.unwrap();
    assert_eq!(again, sam);
    assert_eq!(lab.count(OBO), 2, "sam again: cached, no request");
    // The cache is per agent and per purpose (scope) too.
    let other_purpose = lab.token("kagent/mail", "oid-sam", Purpose::Delegate).await.unwrap();
    assert_ne!(other_purpose, sam);
    let other_agent = lab.token("kagent/assistant", "oid-sam", Purpose::Mail).await.unwrap();
    assert!(other_agent.starts_with(&format!("obo-{ASSIST_ID}-")), "{other_agent}");
    assert_eq!(lab.count(OBO), 4);
}

#[tokio::test]
async fn agent_token_concurrent_is_single_flight() {
    let lab = lab().await;
    let calls = (0..10).map(|_| {
        let broker = lab.broker.clone();
        tokio::spawn(async move {
            broker
                .agent_token("kagent/mail", &person("oid-sam"), Purpose::Mail)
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
}

#[tokio::test]
async fn unknown_agent_refused() {
    let lab = lab().await;
    let r = lab.token("kagent/forge", "oid-sam", Purpose::Mail).await;
    assert!(matches!(r, Err(TokenError::NotSetUp(_))), "{r:?}");
    assert!(lab.entra.requests.lock().unwrap().is_empty(), "no token request");
}

#[tokio::test]
async fn obo_consent_error_is_a_setup_gap() {
    let lab = lab().await;
    lab.entra.no_consent.lock().unwrap().insert(MAIL_ID.into());
    let r = lab.token("kagent/mail", "oid-sam", Purpose::Mail).await;
    assert!(matches!(r, Err(TokenError::NotSetUp(_))), "{r:?}");
    // Failures aren't cached: once consent is granted, the next call works.
    lab.entra.no_consent.lock().unwrap().clear();
    assert!(lab.token("kagent/mail", "oid-sam", Purpose::Mail).await.is_ok());
    assert_eq!(lab.count(CC), 1, "the T1 was still good: kept");
}

#[tokio::test]
async fn t1_dropped_only_on_invalid_client() {
    let lab = lab().await;
    lab.token("kagent/mail", "oid-sam", Purpose::Mail).await.unwrap();
    assert_eq!(lab.count(CC), 1);
    // Entra stops accepting the T1 (invalid_client): the next call fails, and the one after gets
    // a new T1.
    lab.entra.t1s.lock().unwrap().clear();
    let r = lab.token("kagent/mail", "oid-jamie", Purpose::Mail).await;
    assert!(matches!(&r, Err(TokenError::Refused(c)) if c == "invalid_client"), "{r:?}");
    assert!(lab.token("kagent/mail", "oid-jamie", Purpose::Mail).await.is_ok());
    assert_eq!(lab.count(CC), 2, "a new T1 after invalid_client");
    // Entra down (503) keeps the T1.
    lab.entra.down.store(true, Ordering::SeqCst);
    let r = lab.token("kagent/mail", "oid-other", Purpose::Mail).await;
    assert!(matches!(r, Err(TokenError::Unreachable(_))), "{r:?}");
    lab.entra.down.store(false, Ordering::SeqCst);
    assert!(lab.token("kagent/mail", "oid-other", Purpose::Mail).await.is_ok());
    assert_eq!(lab.count(CC), 2, "the T1 was kept through an outage");
    // Another refusal (here: Entra doesn't take the person's token) keeps it too.
    let bogus = PersonToken { oid: "oid-x".into(), token: Secret::new("not-a-user-token".into()) };
    let r = lab.broker.agent_token("kagent/mail", &bogus, Purpose::Mail).await;
    assert!(matches!(&r, Err(TokenError::Refused(c)) if c == "invalid_request"), "{r:?}");
    assert!(lab.token("kagent/mail", "oid-y", Purpose::Mail).await.is_ok());
    assert_eq!(lab.count(CC), 2, "the T1 was kept after invalid_request");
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
    assert_eq!(ids.identity("kagent/forge"), None);
    assert_eq!(ids.identity("mail"), None);
    assert!(AgentIds::parse("").unwrap().map.is_empty());
    for bad in ["kagent/mail", "kagent/mail=", "=abc", "mail=abc", "kagent/mail=a,kagent/mail=b", "kagent/mail=a b"] {
        assert!(AgentIds::parse(bad).is_err(), "{bad}");
    }
}

// --- Embers: an agent with its own agent user ---------------------------------------------------

const NAVI_ID: &str = "11111111-aaaa-4bbb-8ccc-000000000001";
const NAVI_OID: &str = "22222222-aaaa-4bbb-8ccc-000000000002";
const NAVI_UPN: &str = "navi@insightfullens.com";
/// Sam's oid: Navi's sponsor, the third field of its `EMBER_IDS` entry.
const SPONSOR_OID: &str = "33333333-aaaa-4bbb-8ccc-000000000003";

/// Navi's `EMBER_IDS` entry.
fn navi_ids() -> String {
    format!("navi={NAVI_ID}:{NAVI_OID}:{SPONSOR_OID}")
}
const GRAPH_DEFAULT: &str = "https://graph.microsoft.com/.default";
const USER_FIC: &str = "user_fic";
const EXCHANGE: &str = "api://AzureADTokenExchange/.default";

/// The registry file `ember.py render` puts in Navi's ConfigMap.
fn navi_json() -> Value {
    json!({
        "name": "Navi", "address": NAVI_UPN, "sponsor": "sam@insightfullens.com", "kind": "calendar",
        "listens": ["mail.received", "chat.message"],
        "can": ["read_freebusy", "hold_tentative", "draft_reply", "message_sponsor"],
    })
}

/// A fresh `EMBERS_DIR` holding `files` (`<name>.json`).
fn embers_dir(files: &[(&str, Value)]) -> std::path::PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ms-broker-embers-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, v) in files {
        std::fs::write(dir.join(format!("{name}.json")), v.to_string()).unwrap();
    }
    dir
}

async fn ember_lab() -> Lab {
    let dir = embers_dir(&[("navi", navi_json())]);
    let embers = Embers::load(&navi_ids(), &dir).unwrap();
    let lab = lab_custom(Duration::from_secs(600), |c| c.embers = embers).await;
    lab.entra.agent_users.lock().unwrap().insert(NAVI_UPN.into(), NAVI_OID.into());
    lab
}

impl Lab {
    async fn ember(&self, name: &str, scope: &str) -> Result<String, TokenError> {
        let ember = self.broker.config().embers.get(name).unwrap().clone();
        self.broker.ember_token(&ember, scope).await.map(|t| t.expose_secret().to_string())
    }
}

#[tokio::test]
async fn ember_token_runs_the_three_steps() {
    let lab = ember_lab().await;
    let token = lab.ember("navi", GRAPH_DEFAULT).await.unwrap();
    assert_eq!(
        lab.entra.fics.lock().unwrap().get(&token).cloned(),
        Some((NAVI_ID.to_string(), NAVI_UPN.to_string(), GRAPH_DEFAULT.to_string())),
        "the agent user's token, as the tenant issued it"
    );

    let reqs = lab.entra.requests.lock().unwrap().clone();
    assert_eq!(lab.entra.grants(), [CC, CC, USER_FIC], "T1, T2, then user_fic");
    let t1s: Vec<String> = lab.entra.t1s.lock().unwrap().keys().cloned().collect();
    let t2s: Vec<String> = lab.entra.t2s.lock().unwrap().keys().cloned().collect();
    assert_eq!((t1s.len(), t2s.len()), (1, 1));
    let (one, two, three) = (&reqs[0], &reqs[1], &reqs[2]);
    // 1. T1: the blueprint, with the JWT-SVID, pointed at Navi's agent identity.
    assert_eq!(one["client_id"], BLUEPRINT);
    assert_eq!(one["client_assertion"], testutil::SVID);
    assert_eq!(one["scope"], EXCHANGE);
    assert_eq!(one["fmi_path"], NAVI_ID);
    // 2. T2: the agent identity itself, with T1.
    assert_eq!(two["client_id"], NAVI_ID);
    assert_eq!(two["client_assertion_type"], testutil::JWT_BEARER);
    assert_eq!(two["client_assertion"], t1s[0]);
    assert_eq!(two["scope"], EXCHANGE);
    assert!(!two.contains_key("fmi_path") && !two.contains_key("username"));
    // 3. user_fic: T1 again as the client's credential, T2 as the agent user's.
    assert_eq!(three["client_id"], NAVI_ID);
    assert_eq!(three["client_assertion_type"], testutil::JWT_BEARER);
    assert_eq!(three["client_assertion"], t1s[0]);
    assert_eq!(three["user_federated_identity_credential"], t2s[0]);
    assert_eq!(three["username"], NAVI_UPN);
    assert_eq!(three["scope"], GRAPH_DEFAULT);
}

#[tokio::test]
async fn ember_token_is_cached_per_scope() {
    let lab = ember_lab().await;
    let first = lab.ember("navi", GRAPH_DEFAULT).await.unwrap();
    let again = lab.ember("navi", GRAPH_DEFAULT).await.unwrap();
    assert_eq!(first, again);
    assert_eq!(lab.entra.grants(), [CC, CC, USER_FIC], "the same scope again: one chain");
    // Another scope: T1 and T2 are kept (both are per agent identity), only user_fic is new.
    let other = lab.ember("navi", "https://graph.microsoft.com/Calendars.Read").await.unwrap();
    assert_ne!(other, first);
    assert_eq!(lab.entra.grants(), [CC, CC, USER_FIC, USER_FIC]);
    assert_eq!(lab.entra.requests.lock().unwrap()[3]["scope"], "https://graph.microsoft.com/Calendars.Read");
}

#[tokio::test]
async fn ember_token_concurrent_is_single_flight() {
    let lab = ember_lab().await;
    let ember = lab.broker.config().embers.get("navi").unwrap().clone();
    let calls = (0..10).map(|_| {
        let (broker, ember) = (lab.broker.clone(), ember.clone());
        tokio::spawn(
            async move { broker.ember_token(&ember, GRAPH_DEFAULT).await.unwrap().expose_secret().to_string() },
        )
    });
    let tokens: HashSet<String> = futures_join(calls).await.into_iter().collect();
    assert_eq!(tokens.len(), 1);
    assert_eq!(lab.entra.grants(), [CC, CC, USER_FIC]);
}

#[tokio::test]
async fn ember_token_logs_no_token() {
    testutil::log_lines();
    let lab = ember_lab().await;
    lab.ember("navi", GRAPH_DEFAULT).await.unwrap();
    lab.ember("navi", "https://graph.microsoft.com/Calendars.Read").await.unwrap();
    // A refusal is logged too.
    lab.entra.no_consent.lock().unwrap().insert(NAVI_ID.into());
    assert!(lab.ember("navi", "https://graph.microsoft.com/Mail.Send").await.is_err());
    let lines = testutil::log_lines();
    assert!(
        lines.iter().any(|l| l.contains("ember=navi") && l.contains(NAVI_OID) && l.contains(GRAPH_DEFAULT)),
        "the issue is logged by ember name, oid and scope"
    );
    let secrets = lab.entra.secrets.lock().unwrap().clone();
    assert!(secrets.iter().any(|s| s.starts_with("t1-")) && secrets.iter().any(|s| s.starts_with("t2-")));
    for s in &secrets {
        let needles: Vec<&str> = std::iter::once(s.as_str()).chain(s.split('.').filter(|p| p.len() > 20)).collect();
        for line in &lines {
            for n in &needles {
                assert!(!line.contains(n), "a secret was logged: {line}");
            }
        }
    }
}

#[tokio::test]
async fn ember_refusals_map_like_agent_token() {
    let lab = ember_lab().await;
    // No permission grant for the agent identity: the lab's setup.
    lab.entra.no_consent.lock().unwrap().insert(NAVI_ID.into());
    let r = lab.ember("navi", GRAPH_DEFAULT).await;
    assert!(matches!(r, Err(TokenError::NotSetUp(_))), "{r:?}");
    lab.entra.no_consent.lock().unwrap().clear();
    lab.ember("navi", GRAPH_DEFAULT).await.unwrap();
    assert_eq!(lab.count(CC), 2, "failures aren't cached; T1 and T2 were kept");
    // Entra stops taking the T1 (invalid_client at step 2 or 3): it's fetched again next time.
    lab.entra.t1s.lock().unwrap().clear();
    let r = lab.ember("navi", "https://graph.microsoft.com/Calendars.Read").await;
    assert!(matches!(&r, Err(TokenError::Refused(c)) if c == "invalid_client (AADSTS700024)"), "{r:?}");
    lab.ember("navi", "https://graph.microsoft.com/Calendars.Read").await.unwrap();
    let t1_requests = lab.entra.requests.lock().unwrap().iter().filter(|f| f.get("fmi_path").is_some()).count();
    assert_eq!(t1_requests, 2, "a new T1 after invalid_client");
    // Entra stops taking the T2: a step-3 invalid_grant drops it, and is never "link again".
    lab.entra.t2s.lock().unwrap().clear();
    let r = lab.ember("navi", "https://graph.microsoft.com/Mail.Send").await;
    assert!(matches!(&r, Err(TokenError::Refused(c)) if c.starts_with("invalid_grant")), "{r:?}");
    lab.ember("navi", "https://graph.microsoft.com/Mail.Send").await.unwrap();
}

#[tokio::test]
async fn ember_refusal_names_the_aadsts_number() {
    testutil::log_lines();
    let lab = ember_lab().await;
    lab.ember("navi", GRAPH_DEFAULT).await.unwrap();
    // The stub refuses an unknown T2 with `error_codes: [700211]`.
    lab.entra.t2s.lock().unwrap().clear();
    let r = crate::ember::check(&lab.broker, "navi", Some("https://graph.microsoft.com/Mail.Send")).await;
    assert!(matches!(&r, Err(TokenError::Refused(c)) if c == "invalid_grant (AADSTS700211)"), "{r:?}");
    let lines = testutil::log_lines();
    let logged: Vec<&String> = lines.iter().filter(|l| l.contains("ember token refused: ember=navi")).collect();
    assert!(logged.iter().any(|l| l.contains("AADSTS700211")), "{logged:?}");
    assert!(lines.iter().all(|l| !l.contains("AADSTS700211: no")), "never the description");
}

#[tokio::test]
async fn ember_check_refuses_another_users_token() {
    let lab = ember_lab().await;
    lab.entra.agent_users.lock().unwrap().insert(NAVI_UPN.into(), "someone-else".into());
    let r = crate::ember::check(&lab.broker, "navi", None).await;
    let Err(TokenError::NotSetUp(msg)) = &r else { panic!("{r:?}") };
    assert!(msg.contains("someone-else") && msg.contains(NAVI_OID), "{msg}");
    for s in lab.entra.secrets.lock().unwrap().iter() {
        assert!(!msg.contains(s.as_str()));
    }
}

const SPONSOR_UPN: &str = "sam@insightfullens.com";

/// Sam's Botabot sign-in: his oid is Navi's sponsor oid.
fn sams_sign_in() -> String {
    signed_in_with(SPONSOR_OID, json!({ "azp": BOTABOT_APP, "upn": SPONSOR_UPN }))
}

#[tokio::test]
async fn sessions_resolve_to_a_person_or_an_ember() {
    let lab = ember_lab().await;
    let navi = lab.broker.resolve(&actor("navi")).await.unwrap();
    assert_eq!(navi.kind, crate::OwnerKind::Ember("navi".into()));
    assert_eq!(navi.creator, NAVI_OID);
    let sam = lab.broker.resolve(&actor("assist")).await.unwrap();
    assert_eq!(sam.kind, crate::OwnerKind::Person);
    // With no embers registered, Navi's oid is just someone (unlinked).
    let plain = self::lab().await;
    assert_eq!(plain.broker.resolve(&actor("navi")).await.unwrap().kind, crate::OwnerKind::Person);
}

#[tokio::test]
async fn ember_session_cannot_get_mail_or_delegate_token() {
    let lab = ember_lab().await;
    // Even if someone had linked Microsoft 365 under Navi's oid.
    lab.linked(NAVI_OID).await;
    let before = lab.entra.grants().len();
    let r = lab.authz(Some(&actor("navi-mail"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.json()["error"], "embers can't use mail");
    assert!(r.headers.get("authorization").is_none());
    let r = lab.delegate(Some(&actor("navi"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.json()["error"], "embers can't use delegate");
    assert!(r.headers.get("authorization").is_none() && r.headers.get("x-botabot-session").is_none());
    assert_eq!(lab.entra.grants().len(), before, "no token request reached Entra");
}

#[tokio::test]
async fn unknown_oid_is_refused() {
    let lab = ember_lab().await;
    // oid-c is neither an ember nor linked: refused as before.
    let r = lab.authz(Some(&actor("c"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.json()["error"], UNLINKED);
    let r = lab.authz(Some(&actor("sched"))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(lab.entra.grants().is_empty());
}

#[tokio::test]
async fn ember_held_call_goes_to_sponsor() {
    let lab = ember_lab().await;
    lab.taint("session-navi").await;
    let r = lab.tool("navi", "web_search_exa", json!({"query": "free slots"})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    let pending = |token: String| {
        let b = lab.broker.clone();
        async move {
            let r = call(link_router(b), "GET", "/link/taint/pending", Some(&token)).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
            r.json().as_array().unwrap().clone()
        }
    };
    let confirm = |token: String, id: String| {
        let b = lab.broker.clone();
        async move {
            let body = json!({ "id": id, "allow": true }).to_string();
            send(link_router(b), "POST", "/link/taint/confirm", Some(&token), body).await.status
        }
    };
    let sams = pending(sams_sign_in()).await;
    assert_eq!(sams.len(), 1, "{sams:?}");
    assert_eq!(sams[0]["ember"], "navi");
    assert_eq!(sams[0]["session"], "session-navi");
    assert_eq!(sams[0]["tool"], "web_search_exa");
    let id = sams[0]["id"].as_str().unwrap().to_string();
    // Jamie sees nothing of it and can't confirm it; nor can anyone signed in as Navi's oid.
    let jamie = signed_in_with("oid-jamie", json!({ "azp": BOTABOT_APP, "upn": "jamie@insightfullens.com" }));
    assert!(pending(jamie.clone()).await.is_empty());
    assert_eq!(confirm(jamie, id.clone()).await, StatusCode::NOT_FOUND);
    let as_navi = signed_in_with(NAVI_OID, json!({ "azp": BOTABOT_APP, "upn": NAVI_UPN }));
    assert!(pending(as_navi.clone()).await.is_empty());
    assert_eq!(confirm(as_navi, id.clone()).await, StatusCode::NOT_FOUND);
    // A sign-in with the sponsor's UPN (any case) but another oid isn't the sponsor: the UPN
    // can change hands, the oid can't.
    for upn in [SPONSOR_UPN, "Sam@InsightfulLens.com"] {
        let lookalike = signed_in_with("oid-other", json!({ "azp": BOTABOT_APP, "upn": upn }));
        assert!(pending(lookalike.clone()).await.is_empty(), "{upn}");
        assert_eq!(confirm(lookalike, id.clone()).await, StatusCode::NOT_FOUND, "{upn}");
    }
    // Sam's oid, but a token from an agent, not Sam's own sign-in.
    let agents = signed_in_with(SPONSOR_OID, json!({ "azp": ASSIST_ID, "upn": SPONSOR_UPN }));
    assert_eq!(confirm(agents, id.clone()).await, StatusCode::FORBIDDEN);
    // Sam confirms it: the call passes, once.
    assert_eq!(confirm(sams_sign_in(), id.clone()).await, StatusCode::NO_CONTENT);
    assert!(pending(sams_sign_in()).await.is_empty());
    assert_eq!(lab.tool("navi", "web_search_exa", json!({"query": "free slots"})).await.status, StatusCode::OK);
    // A person's own held calls carry no ember.
    lab.taint("session-assist").await;
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "a"})).await.status, StatusCode::FORBIDDEN);
    let mine = lab.pending("oid-a").await;
    assert_eq!(mine.len(), 1);
    assert!(mine[0].get("ember").is_none(), "{mine:?}");
    assert!(pending(sams_sign_in()).await.is_empty(), "oid-a's call isn't Sam's");
}

/// An ember the registry doesn't know has no one to hold its calls for: refused, never held.
#[tokio::test]
async fn ember_without_registry_entry_fails_closed() {
    let lab = ember_lab().await;
    let ghost = crate::Owner {
        session: "session-ghost".into(),
        creator: "44444444-aaaa-4bbb-8ccc-000000000004".into(),
        agent: "kagent/assistant".into(),
        kind: crate::OwnerKind::Ember("ghost".into()),
    };
    assert_eq!(crate::taint::answerer(&lab.broker, &ghost), None);
    let navi = lab.broker.resolve(&actor("navi")).await.unwrap();
    assert_eq!(
        crate::taint::answerer(&lab.broker, &navi),
        Some(crate::taint::Answerer::Sponsor { ember: "navi".into(), oid: SPONSOR_OID.into() })
    );
}

#[tokio::test]
async fn ember_git_check_goes_to_sponsor() {
    let lab = ember_lab().await;
    lab.taint("session-navi").await;
    let r = lab.check("navi", "git push origin main", "push").await;
    assert_eq!(r["allow"], false, "{r}");
    let r = call(link_router(lab.broker.clone()), "GET", "/link/taint/pending", Some(&sams_sign_in())).await;
    let held = r.json();
    assert_eq!(held.as_array().unwrap().len(), 1, "{held}");
    assert_eq!(held[0]["ember"], "navi");
}

#[tokio::test]
async fn ember_check_prints_only_the_claims() {
    let lab = ember_lab().await;
    let line = crate::ember::check(&lab.broker, "navi", None).await.unwrap();
    assert_eq!(
        line,
        format!("upn={NAVI_UPN} oid={NAVI_OID} scp=Calendars.ReadWrite Mail.Send aud=https://graph.microsoft.com")
    );
    assert_eq!(lab.entra.requests.lock().unwrap()[2]["scope"], GRAPH_DEFAULT, "the default scope");
    for s in lab.entra.secrets.lock().unwrap().iter() {
        assert!(!line.contains(s.as_str()));
    }
    let r = crate::ember::check(&lab.broker, "nobody", None).await;
    assert!(matches!(r, Err(TokenError::NotSetUp(_))), "{r:?}");
    lab.entra.no_consent.lock().unwrap().insert(NAVI_ID.into());
    let r = crate::ember::check(&lab.broker, "navi", Some("https://graph.microsoft.com/Mail.Send")).await;
    assert!(matches!(&r, Err(TokenError::NotSetUp(c)) if c.contains("AADSTS65001")), "{r:?}");
}

#[test]
fn embers_registry_reads_ids_and_configmap() {
    let dir = embers_dir(&[("navi", navi_json())]);
    let ids = format!(" {} ,", navi_ids());
    let with = |approvals: Option<&str>| {
        Config::from_lookup(env(&[
            ("EMBER_IDS", Some(&ids)),
            ("EMBERS_DIR", dir.to_str()),
            ("APPROVALS_APP_ID", approvals),
        ]))
    };
    // Embers need Botabot approvals; it's never a person's client, and it's an appId.
    let e = with(None).unwrap_err().to_string();
    assert!(e.contains("APPROVALS_APP_ID"), "{e}");
    assert!(with(Some("ap/../x")).is_err());
    let clients = "dd-4,aa-7";
    let e = Config::from_lookup(env(&[
        ("EMBER_IDS", Some(&ids)),
        ("EMBERS_DIR", dir.to_str()),
        ("APPROVALS_APP_ID", Some("aa-7")),
        ("PERSON_CLIENTS", Some(clients)),
    ]));
    assert!(e.is_err(), "approvals accepted as a person's client");
    // ...nor the blueprint, an agent's identity or an ember's.
    for taken in ["0b1c-bp", "aa-1", NAVI_ID] {
        assert!(with(Some(taken)).is_err(), "APPROVALS_APP_ID={taken} accepted");
    }
    let c = with(Some(" aa-7 ")).unwrap();
    assert_eq!(c.approvals_app_id, "aa-7");
    let navi = c.embers.get("navi").unwrap();
    assert_eq!((navi.name.as_str(), navi.identity.as_str(), navi.user_oid.as_str()), ("navi", NAVI_ID, NAVI_OID));
    assert_eq!((navi.address.as_str(), navi.sponsor.as_str()), (NAVI_UPN, "sam@insightfullens.com"));
    assert_eq!(navi.sponsor_oid, SPONSOR_OID);
    assert_eq!(navi.listens, ["mail.received", "chat.message"]);
    assert_eq!(navi.can.len(), 4);
    assert_eq!(c.embers.by_oid(NAVI_OID).map(|e| e.name.as_str()), Some("navi"));
    assert!(c.embers.by_oid(NAVI_ID).is_none() && c.embers.get("Navi").is_none());
    // No EMBER_IDS, or a blank one: no embers, and the directory is never read.
    for v in [None, Some(" ")] {
        let c = Config::from_lookup(env(&[("EMBER_IDS", v), ("EMBERS_DIR", Some("/nonexistent"))])).unwrap();
        assert!(c.embers.get("navi").is_none());
    }
}

#[test]
fn embers_registry_rejects_missing_configmap() {
    let empty = embers_dir(&[]);
    let ids = navi_ids();
    let e = Config::from_lookup(env(&[("EMBER_IDS", Some(&ids)), ("EMBERS_DIR", empty.to_str())])).unwrap_err();
    assert!(format!("{e:#}").contains("navi.json"), "{e:#}");
    // ...nor a broken one, or bad ids.
    let dir = embers_dir(&[
        ("navi", navi_json()),
        ("bad", json!({"name": "Bad"})),
        (
            "other",
            json!({"name": "Navi", "address": NAVI_UPN, "sponsor": "s@x", "kind": "calendar", "listens": [], "can": []}),
        ),
    ]);
    for bad in [
        "bad=aa-1:bb-2:cc-3".to_string(),
        "other=aa-1:bb-2:cc-3".to_string(),
        "navi".to_string(),
        format!("navi={NAVI_ID}"),
        // The old two-field form: no sponsor oid.
        format!("navi={NAVI_ID}:{NAVI_OID}"),
        format!("navi={NAVI_ID}:{NAVI_OID}:"),
        format!("navi={NAVI_ID}:{NAVI_OID}:a b"),
        format!("navi={NAVI_ID}:{NAVI_OID}:{SPONSOR_OID}:extra"),
        format!("navi={NAVI_ID}:{NAVI_OID}:{NAVI_OID}"),
        format!("navi=:{NAVI_OID}:{SPONSOR_OID}"),
        format!("navi={NAVI_ID}::{SPONSOR_OID}"),
        format!("navi={NAVI_ID}:a b:{SPONSOR_OID}"),
        format!("navi=a/b:{NAVI_OID}:{SPONSOR_OID}"),
        format!("../{}", navi_ids()),
        format!("Navi={NAVI_ID}:{NAVI_OID}:{SPONSOR_OID}"),
        format!("{},{}", navi_ids(), navi_ids()),
    ] {
        assert!(Embers::load(&bad, &dir).is_err(), "{bad} accepted");
    }
    // An ember's agent identity is never a person's client.
    let ids = navi_ids();
    let clients = format!("dd-4,{NAVI_ID}");
    assert!(
        Config::from_lookup(env(&[
            ("EMBER_IDS", Some(&ids)),
            ("EMBERS_DIR", dir.to_str()),
            ("PERSON_CLIENTS", Some(&clients))
        ]))
        .is_err()
    );
}

// --- D1: the taint store and confirmations ---

const CONFIRM: &str = "needs your confirmation in Botabot: ";

/// A JSON-RPC `tools/call`.
fn rpc(tool: &str, args: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}})
}

impl Lab {
    /// The tools gateway's ext_authz (`:8084`), with the session's actor token and the body.
    async fn tools(&self, actor_token: Option<&str>, body: impl Into<String>) -> Reply {
        send(crate::tools_authz_router(self.broker.clone()), "POST", "/mcp", actor_token, body.into()).await
    }

    async fn tool(&self, session: &str, tool: &str, args: Value) -> Reply {
        self.tools(Some(&actor(session)), rpc(tool, args).to_string()).await
    }

    /// A `tools/call` on the Linear route (ext_authz asked on LINEAR_PATH, linear.yaml).
    async fn linear_tool(&self, session: &str, tool: &str, args: Value) -> Reply {
        let body = rpc(tool, args).to_string();
        send(
            crate::tools_authz_router(self.broker.clone()),
            "POST",
            crate::taint::LINEAR_PATH,
            Some(&actor(session)),
            body,
        )
        .await
    }

    /// The internal taint API (`:8083`).
    async fn taint_api(&self, path: &str, body: Value) -> Reply {
        send(crate::taint_router(self.broker.clone()), "POST", path, None, body.to_string()).await
    }

    async fn taint(&self, session: &str) {
        let r = self.taint_api("/taint", json!({ "session": session })).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    }

    async fn pending(&self, oid: &str) -> Vec<Value> {
        let r = self.link("GET", "/link/taint/pending", Some(&botabot(oid))).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        r.json().as_array().unwrap().clone()
    }

    async fn confirm(&self, oid: &str, id: &str, allow: bool) -> Reply {
        let body = json!({ "id": id, "allow": allow }).to_string();
        send(link_router(self.broker.clone()), "POST", "/link/taint/confirm", Some(&botabot(oid)), body).await
    }

    async fn check(&self, session: &str, op: &str, summary: &str) -> Value {
        let r =
            self.taint_api("/taint/check", json!({"actor_token": actor(session), "op": op, "summary": summary})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        r.json()
    }
}

#[tokio::test]
async fn untainted_passes() {
    let lab = lab().await;
    let r = lab.tool("assist", "web_search_exa", json!({"query": "a"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(lab.pending("oid-a").await.is_empty());
    // Another session being tainted changes nothing for this one.
    lab.taint("session-assist-b").await;
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "a"})).await.status, StatusCode::OK);
}

#[tokio::test]
async fn taint_api_needs_a_session() {
    let lab = lab().await;
    for body in [json!({}), json!({"session": ""}), json!({"session": 7}), json!("x")] {
        let r = lab.taint_api("/taint", body.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.body);
    }
    let r = send(crate::taint_router(lab.broker.clone()), "POST", "/taint", None, "{nope".into()).await;
    assert!(r.status.is_client_error(), "{}", r.status);
}

#[tokio::test]
async fn tainted_gated_call_refused_and_pending() {
    testutil::log_lines();
    let lab = lab().await;
    lab.taint("session-assist").await;
    let args = json!({"query": "zz-private-query-1"});
    let r = lab.tool("assist", "web_search_exa", args.clone()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.json()["error"], format!("{CONFIRM}web_search_exa {{\"query\":\"zz-private-query-1\"}}"));

    let pending = lab.pending("oid-a").await;
    assert_eq!(pending.len(), 1, "{pending:?}");
    let p = &pending[0];
    assert_eq!(p["session"], "session-assist");
    assert_eq!(p["tool"], "web_search_exa");
    assert_eq!(p["summary"], "{\"query\":\"zz-private-query-1\"}");
    let id = p["id"].as_str().unwrap();
    assert!(id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
    let created = p["created_at"].as_str().unwrap();
    assert!(created.len() == 20 && created.ends_with('Z') && created.as_bytes()[10] == b'T', "{created}");

    // The same call again is one pending confirmation, not two.
    assert_eq!(lab.tool("assist", "web_search_exa", args).await.status, StatusCode::FORBIDDEN);
    assert_eq!(lab.pending("oid-a").await.len(), 1);

    // Pending needs a Botabot sign-in.
    assert_eq!(lab.link("GET", "/link/taint/pending", None).await.status, StatusCode::UNAUTHORIZED);

    // Audit lines name the session and tool, never the arguments or the actor token.
    let logged = testutil::log_lines();
    assert!(logged.iter().any(|l| l.contains("session=session-assist") && l.contains("web_search_exa")), "no audit");
    assert!(!logged.iter().any(|l| l.contains("zz-private-query-1")), "arguments were logged");
    assert!(!logged.iter().any(|l| l.contains(&actor("assist"))), "actor token was logged");
}

#[tokio::test]
async fn confirm_allows_once() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let args = json!({"title": "Bug", "team": "BOT"});
    assert_eq!(lab.tool("assist", "CreateIssue", args.clone()).await.status, StatusCode::FORBIDDEN);
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    assert_eq!(lab.confirm("oid-a", &id, true).await.status, StatusCode::NO_CONTENT);
    assert!(lab.pending("oid-a").await.is_empty());
    // Replaying the confirmation does nothing.
    assert_eq!(lab.confirm("oid-a", &id, true).await.status, StatusCode::NOT_FOUND);

    // Key order doesn't make it another call.
    let reordered = json!({"team": "BOT", "title": "Bug"});
    assert_eq!(lab.tool("assist", "CreateIssue", reordered).await.status, StatusCode::OK);
    // Once.
    assert_eq!(lab.tool("assist", "CreateIssue", args).await.status, StatusCode::FORBIDDEN);
    assert_eq!(lab.pending("oid-a").await.len(), 1);
}

/// On the Linear route D1 denies by default: after mail Linear's three writes, the old snake_case
/// ones, a delete and a tool nobody has heard of are each held; only the reads pass. Off it (the
/// Exa route) only GATED_TOOLS are held, as before. request_approval takes GATED_TOOLS only: any
/// other Linear call is still held by the gate when it's made.
#[tokio::test]
async fn linear_route_denies_by_default() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let held = [
        ("CreateIssue", json!({"title": "Bug", "team": "BOT"})),
        ("UpdateIssue", json!({"id": "BOT-1", "state": "Done"})),
        ("PostComment", json!({"issueId": "BOT-1", "body": "hi"})),
        ("save_issue", json!({"title": "Bug"})),
        ("save_comment", json!({"body": "hi"})),
        ("DeleteIssue", json!({"id": "BOT-1"})),
        ("SomeNewTool", json!({})),
    ];
    for (tool, args) in &held {
        let r = lab.linear_tool("assist", tool, args.clone()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{tool}: {}", r.body);
        assert!(r.json()["error"].as_str().unwrap().starts_with(&format!("{CONFIRM}{tool} ")), "{}", r.body);
    }
    assert_eq!(lab.pending("oid-a").await.len(), held.len());
    for read in crate::taint::LINEAR_READS {
        let r = lab.linear_tool("assist", read, json!({"query": "x"})).await;
        assert_eq!(r.status, StatusCode::OK, "{read}: {}", r.body);
    }
    // An untainted session's calls pass, whatever the tool.
    assert_eq!(lab.linear_tool("assist-b", "DeleteIssue", json!({})).await.status, StatusCode::OK);
    // Off the Linear route, unchanged: only GATED_TOOLS are held.
    assert_eq!(lab.tool("assist", "DeleteIssue", json!({})).await.status, StatusCode::OK);
    assert_eq!(lab.tool("assist", "SomeNewTool", json!({})).await.status, StatusCode::OK);
    assert_eq!(lab.tool("assist", "PostComment", json!({"body": "x"})).await.status, StatusCode::FORBIDDEN);
    for other in ["DeleteIssue", "SearchEntities", "RetrieveEntities", "SomeNewTool"] {
        let calls = json!([{"tool": other, "arguments": {}}]);
        let r = lab.ask_approval("session-assist", "kagent/assistant", calls, "why").await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{other}: {}", r.body);
    }
}

#[tokio::test]
async fn deny_drops_it() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    assert_eq!(lab.tool("assist", "PostComment", json!({"body": "hi"})).await.status, StatusCode::FORBIDDEN);
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    assert_eq!(lab.confirm("oid-a", &id, false).await.status, StatusCode::NO_CONTENT);
    assert!(lab.pending("oid-a").await.is_empty());
    assert_eq!(lab.confirm("oid-a", &id, true).await.status, StatusCode::NOT_FOUND);
    assert_eq!(lab.tool("assist", "PostComment", json!({"body": "hi"})).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn confirm_is_per_call() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    lab.taint("session-assist-b").await;
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "a"})).await.status, StatusCode::FORBIDDEN);
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    assert_eq!(lab.confirm("oid-a", &id, true).await.status, StatusCode::NO_CONTENT);
    // Other arguments, another tool, another session: each still needs its own confirmation.
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "b"})).await.status, StatusCode::FORBIDDEN);
    assert_eq!(lab.tool("assist", "web_fetch_exa", json!({"query": "a"})).await.status, StatusCode::FORBIDDEN);
    assert_eq!(lab.tool("assist-b", "web_search_exa", json!({"query": "a"})).await.status, StatusCode::FORBIDDEN);
    // The approved one still passes, once.
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "a"})).await.status, StatusCode::OK);
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "a"})).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn other_person_cannot_see_or_confirm() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "a"})).await.status, StatusCode::FORBIDDEN);
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    // jamie (oid-b) sees nothing and can't confirm sam's call.
    assert!(lab.pending("oid-b").await.is_empty());
    assert_eq!(lab.confirm("oid-b", &id, true).await.status, StatusCode::NOT_FOUND);
    assert_eq!(lab.confirm("oid-b", &id, false).await.status, StatusCode::NOT_FOUND);
    // Nor can anyone without a sign-in, or with no role.
    let body = json!({ "id": id, "allow": true }).to_string();
    let r = send(link_router(lab.broker.clone()), "POST", "/link/taint/confirm", None, body.clone()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let no_role = jwt(json!({ "aud": AUDIENCE, "oid": "oid-a", "roles": [] }));
    let r = send(link_router(lab.broker.clone()), "POST", "/link/taint/confirm", Some(&no_role), body).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // Still pending for sam, still held.
    assert_eq!(lab.pending("oid-a").await.len(), 1);
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "a"})).await.status, StatusCode::FORBIDDEN);
    // An unknown id is the same 404.
    assert_eq!(lab.confirm("oid-a", "00000000000000000000000000000000", true).await.status, StatusCode::NOT_FOUND);
    // A bad body is a 4xx, never a confirmation.
    let r =
        send(link_router(lab.broker.clone()), "POST", "/link/taint/confirm", Some(&botabot("oid-a")), "{".into()).await;
    assert!(r.status.is_client_error(), "{}", r.status);
}

#[tokio::test]
async fn batch_with_one_gated_is_refused() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let batch = json!([
        {"jsonrpc": "2.0", "id": 1, "method": "tools/list"},
        rpc("ListIssues", json!({"id": "BOT-1"})),
        rpc("PostComment", json!({"issueId": "BOT-1", "body": "x"})),
    ]);
    let r = lab.tools(Some(&actor("assist")), batch.to_string()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.json()["error"], format!("{CONFIRM}PostComment {{\"body\":\"x\",\"issueId\":\"BOT-1\"}}"));
    // Confirming the held call lets the same batch through once.
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    assert_eq!(lab.confirm("oid-a", &id, true).await.status, StatusCode::NO_CONTENT);
    assert_eq!(lab.tools(Some(&actor("assist")), batch.to_string()).await.status, StatusCode::OK);
    assert_eq!(lab.tools(Some(&actor("assist")), batch.to_string()).await.status, StatusCode::FORBIDDEN);

    // Two gated calls: both must be confirmed; one approval isn't spent on a refused batch.
    let two = json!([rpc("web_search_exa", json!({"query": "p"})), rpc("web_search_exa", json!({"query": "q"}))]);
    assert_eq!(lab.tools(Some(&actor("assist")), two.to_string()).await.status, StatusCode::FORBIDDEN);
    let pending = lab.pending("oid-a").await;
    let p = pending.iter().find(|p| p["summary"] == "{\"query\":\"p\"}").expect("p held");
    assert_eq!(lab.confirm("oid-a", p["id"].as_str().unwrap(), true).await.status, StatusCode::NO_CONTENT);
    assert_eq!(lab.tools(Some(&actor("assist")), two.to_string()).await.status, StatusCode::FORBIDDEN);
    let pending = lab.pending("oid-a").await;
    let q = pending.iter().find(|p| p["summary"] == "{\"query\":\"q\"}").expect("q held");
    assert_eq!(lab.confirm("oid-a", q["id"].as_str().unwrap(), true).await.status, StatusCode::NO_CONTENT);
    assert_eq!(lab.tools(Some(&actor("assist")), two.to_string()).await.status, StatusCode::OK);
}

#[tokio::test]
async fn unparsable_body_refused_when_tainted() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let unreadable = format!("{CONFIRM}unreadable request");
    let dup = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"ListIssues","name":"PostComment","arguments":{}}}"#;
    for body in [
        "{not json",
        "\"tools/call\"",
        "[1, 2]",
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":7}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#,
        dup,
    ] {
        let r = lab.tools(Some(&actor("assist")), body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{body}: {}", r.body);
        assert_eq!(r.json()["error"], unreadable, "{body}");
    }
    assert!(lab.pending("oid-a").await.is_empty(), "nothing to confirm in an unreadable request");
    // Untainted, an unreadable body isn't the broker's business.
    assert_eq!(lab.tools(Some(&actor("assist-b")), "{not json").await.status, StatusCode::OK);
    // Without a session identity, it can't tell: refused.
    assert_eq!(lab.tools(None, "{not json").await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn gated_call_needs_a_person_session() {
    let lab = lab().await;
    let r = lab.tools(None, rpc("web_search_exa", json!({"query": "a"})).to_string()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    let r = lab.tool("sched-assist", "web_search_exa", json!({"query": "a"})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
}

// --- The charts route (`/charts` on `:8084`): only CHARTS_FROM's agents call a tool there ---

impl Lab {
    /// The tools gateway's ext_authz as the charts route calls it (path `/charts`).
    async fn charts(&self, method: &str, actor_token: Option<&str>, body: impl Into<String>) -> Reply {
        send(crate::tools_authz_router(self.broker.clone()), method, crate::CHARTS_PATH, actor_token, body.into()).await
    }
}

fn chart() -> Value {
    json!({"type": "line", "title": "t", "x": {"kind": "number"}, "series": [{"name": "a", "points": [[1, 2]]}]})
}

#[tokio::test]
async fn show_chart_only_for_charts_from() {
    testutil::log_lines();
    let lab = lab().await;
    let call = rpc("show_chart", chart()).to_string();
    // The assistant and Forge pass.
    for who in ["assist", "forge"] {
        let r = lab.charts("POST", Some(&actor(who)), call.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{who}: {}", r.body);
    }
    // Any other agent's session is refused, whatever tool it names on this route: the probe too,
    // though it holds the same origin.
    for (who, agent) in [("dprobe", "kagent/probe"), ("probe", "kagent/mail-probe"), ("a", "kagent/mail")] {
        for tool in ["show_chart", "other_tool"] {
            let r = lab.charts("POST", Some(&actor(who)), rpc(tool, chart()).to_string()).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{who} {tool}: {}", r.body);
            assert_eq!(r.json(), json!({ "error": format!("{agent} may not use show_chart") }));
        }
    }
    // In a batch too.
    let batch = json!([{"jsonrpc": "2.0", "id": 9, "method": "ping"}, rpc("show_chart", chart())]).to_string();
    assert_eq!(lab.charts("POST", Some(&actor("dprobe")), batch).await.status, StatusCode::FORBIDDEN);
    // No identity, or a session no person started: refused as on the gated tools.
    assert_eq!(lab.charts("POST", None, call.clone()).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(lab.charts("POST", Some(&actor("sched-assist")), call).await.status, StatusCode::FORBIDDEN);
    // Audit names the session, agent and decision, never the chart.
    let logged = testutil::log_lines();
    assert!(
        logged.iter().any(|l| l.contains("session=session-dprobe")
            && l.contains("agent=kagent/probe")
            && l.contains("decision=deny-agent")),
        "{logged:?}"
    );
    assert!(logged.iter().any(|l| l.contains("session=session-assist") && l.contains("decision=allow-agent")));
    assert!(!logged.iter().any(|l| l.contains("\"title\"")), "the chart was logged");
}

#[tokio::test]
async fn show_chart_is_never_held() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let r = lab.charts("POST", Some(&actor("assist")), rpc("show_chart", chart()).to_string()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(lab.pending("oid-a").await.is_empty());
    // Off the charts route it isn't gated either (it isn't an outbound tool).
    assert_eq!(lab.tool("assist", "show_chart", chart()).await.status, StatusCode::OK);
}

#[tokio::test]
async fn charts_route_housekeeping_passes_and_unreadable_is_refused() {
    let lab = lab().await;
    // Tool discovery and session housekeeping need no identity (kagent lists tools itself).
    for body in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    ] {
        assert_eq!(lab.charts("POST", None, body.to_string()).await.status, StatusCode::OK, "{body}");
    }
    for method in ["GET", "DELETE"] {
        assert_eq!(lab.charts(method, None, String::new()).await.status, StatusCode::OK, "{method}");
    }
    // A body the broker can't read with certainty never passes here, whoever sends it: a
    // duplicate key could name another tool to the gateway than to the broker.
    let dup = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"x","name":"show_chart"}}"#;
    for who in ["assist", "forge"] {
        for body in [dup, "", "{nope"] {
            let r = lab.charts("POST", Some(&actor(who)), body).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{who} {body:?}: {}", r.body);
        }
    }
}

#[test]
fn charts_from_defaults_to_the_assistant_and_forge() {
    // Forge was kagent/coder: the old name is on no list (that agent no longer exists).
    assert_eq!(crate::charts_from(None), ["kagent/assistant", "kagent/forge"]);
    assert_eq!(crate::charts_from(Some(" kagent/assistant ,")), ["kagent/assistant"]);
}

#[tokio::test]
async fn housekeeping_passes() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    for body in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        rpc("ListIssues", json!({"id": "BOT-1"})),
        json!([rpc("ListTeams", json!({})), {"jsonrpc": "2.0", "id": 3, "method": "ping"}]),
    ] {
        let r = lab.tools(Some(&actor("assist")), body.to_string()).await;
        assert_eq!(r.status, StatusCode::OK, "{body}: {}", r.body);
    }
    // No body at all on a GET (the SSE stream) or a DELETE (closing the MCP session).
    for method in ["GET", "DELETE"] {
        let r =
            send(crate::tools_authz_router(lab.broker.clone()), method, "/mcp", Some(&actor("assist")), String::new())
                .await;
        assert_eq!(r.status, StatusCode::OK, "{method}: {}", r.body);
    }
    assert!(lab.pending("oid-a").await.is_empty());
}

#[tokio::test]
async fn summary_is_capped_single_line() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let long = format!("line1\nline2\n{}", "x".repeat(500));
    let r = lab.tool("assist", "web_fetch_exa", json!({"url": long})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let p = &lab.pending("oid-a").await[0];
    let summary = p["summary"].as_str().unwrap();
    assert!(!summary.contains('\n'), "{summary:?}");
    assert_eq!(summary.chars().count(), 200, "{summary:?}");
    assert!(summary.starts_with("{\"url\":\"line1"), "{summary:?}");
    assert_eq!(r.json()["error"], format!("{CONFIRM}web_fetch_exa {summary}"));
}

#[tokio::test]
async fn taint_survives_restart() {
    let (api, secrets, _) = crate::store::tests::fake_api().await;
    let dir = std::env::temp_dir().join(format!("ms-broker-taint-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let token_file = dir.join("sa-token");
    std::fs::write(&token_file, "kube-sa").unwrap();
    let lab = lab().await;
    let broker = |store| {
        Broker::new(
            lab.broker.config().clone(),
            Identity::new(&lab.kagent, &lab.sa_file, ISSUER),
            EntraVerifier::new(ISSUER, &format!("{}/keys", lab.entra_url)),
            store,
        )
        .unwrap()
    };
    let store = || crate::KubeStore::new(&api, "mail", token_file.to_str().unwrap(), None).unwrap();

    let first = broker(store());
    let r = send(
        crate::taint_router(first.clone()),
        "POST",
        "/taint",
        None,
        json!({"session": "session-assist"}).to_string(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    // Tainting twice is fine.
    let r = send(crate::taint_router(first), "POST", "/taint", None, json!({"session": "session-assist"}).to_string())
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);

    // What's stored: a hashed name and a label, nothing of the session.
    let name = format!("taint-{}", &hex::encode(Sha256::digest(b"session-assist"))[..20]);
    let stored = secrets.lock().unwrap().get(&name).cloned().expect("taint secret");
    assert_eq!(stored["metadata"]["labels"]["botabot.dev/taint"], "true");
    assert!(!stored.to_string().contains("session-assist"), "{stored}");
    assert!(stored.get("data").is_none_or(|d| d.as_object().is_none_or(|m| m.is_empty())), "{stored}");

    // A new broker (a restart) sees it; an untainted session still passes.
    let second = broker(store());
    let body = rpc("web_search_exa", json!({"query": "a"})).to_string();
    let r = send(crate::tools_authz_router(second.clone()), "POST", "/mcp", Some(&actor("assist")), body.clone()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    let r = send(crate::tools_authz_router(second), "POST", "/mcp", Some(&actor("assist-b")), body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn git_check_push_needs_confirmation() {
    let lab = lab().await;
    let push = "git push sam/botabot";
    assert_eq!(lab.check("assist", push, "main: 2 commits").await, json!({"allow": true}));
    lab.taint("session-assist").await;
    let r = lab.check("assist", push, "main: 2 commits").await;
    assert_eq!(r, json!({"allow": false, "message": format!("{CONFIRM}{push} main: 2 commits")}));
    let r = lab.check("assist", "pull request sam/botabot", "Fix the bug").await;
    assert_eq!(r["allow"], false);
    // Not gated: other ops.
    assert_eq!(lab.check("assist", "git fetch sam/botabot", "").await, json!({"allow": true}));

    let pending = lab.pending("oid-a").await;
    assert_eq!(pending.len(), 2, "{pending:?}");
    let p = pending.iter().find(|p| p["tool"] == push).expect("push held");
    assert_eq!(p["summary"], "main: 2 commits");
    assert_eq!(lab.confirm("oid-a", p["id"].as_str().unwrap(), true).await.status, StatusCode::NO_CONTENT);
    assert_eq!(lab.check("assist", push, "main: 2 commits").await, json!({"allow": true}));
    assert_eq!(lab.check("assist", push, "main: 2 commits").await["allow"], false);
    // Another summary is another push.
    assert_eq!(lab.check("assist", push, "main: 3 commits").await["allow"], false);

    // An actor token kagent doesn't know: refused.
    let r = lab.taint_api("/taint/check", json!({"actor_token": actor("nobody"), "op": push, "summary": ""})).await;
    assert_eq!(r.json()["allow"], false, "{}", r.body);
}

#[tokio::test]
async fn one_approval_never_passes_a_call_twice_in_a_batch() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let x = rpc("web_search_exa", json!({"query": "x"}));
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "x"})).await.status, StatusCode::FORBIDDEN);
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    assert_eq!(lab.confirm("oid-a", &id, true).await.status, StatusCode::NO_CONTENT);
    let twice = json!([x.clone(), x]).to_string();
    let r = lab.tools(Some(&actor("assist")), twice).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.json()["error"], format!("{CONFIRM}web_search_exa {{\"query\":\"x\"}}"));
    // The approval wasn't spent on the refused batch: the single call still passes, once.
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "x"})).await.status, StatusCode::OK);
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "x"})).await.status, StatusCode::FORBIDDEN);
}

// --- D2: asking first (request_approval batches) ---

impl Lab {
    /// `POST /approval` on the internal taint API, as delegate-mcp sends it.
    async fn ask_approval(&self, session: &str, caller: &str, calls: Value, reason: &str) -> Reply {
        let body = json!({"session": session, "caller": caller, "calls": calls, "reason": reason});
        self.taint_api("/approval", body).await
    }

    /// `GET /approval/<id>?session=..&wait=<s>`.
    async fn approval(&self, id: &str, session: &str, wait: u64) -> Reply {
        let uri = format!("/approval/{id}?session={session}&wait={wait}");
        call(crate::taint_router(self.broker.clone()), "GET", &uri, None).await
    }

    async fn answer_batch(&self, oid: &str, batch: &str, allow: bool) -> Reply {
        let body = json!({ "batch": batch, "allow": allow }).to_string();
        send(link_router(self.broker.clone()), "POST", "/link/taint/confirm", Some(&botabot(oid)), body).await
    }
}

fn search(q: &str) -> Value {
    json!({"tool": "web_search_exa", "arguments": {"query": q, "numResults": 1}})
}

#[tokio::test]
async fn batch_allow_approves_exactly_listed_calls() {
    testutil::log_lines();
    let lab = lab().await;
    lab.taint("session-assist").await;
    let calls = json!([search("zz-batch-one"), search("zz-batch-two")]);
    let r = lab.ask_approval("session-assist", "kagent/assistant", calls, "compare two vendors").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let batch = r.json()["id"].as_str().expect("an id").to_string();
    assert!(batch.len() == 32 && batch.chars().all(|c| c.is_ascii_hexdigit()), "{batch}");

    // The person sees one entry per call, each naming the batch and its reason.
    let pending = lab.pending("oid-a").await;
    assert_eq!(pending.len(), 2, "{pending:?}");
    for p in &pending {
        assert_eq!(p["batch"], batch.as_str());
        assert_eq!(p["reason"], "compare two vendors");
        assert_eq!(p["session"], "session-assist");
        assert_eq!(p["tool"], "web_search_exa");
    }
    assert!(pending.iter().any(|p| p["summary"] == "{\"numResults\":1,\"query\":\"zz-batch-one\"}"), "{pending:?}");

    // Asking again for the same calls is the same card, not a second one.
    let again = lab
        .ask_approval(
            "session-assist",
            "kagent/assistant",
            json!([search("zz-batch-two"), search("zz-batch-one")]),
            "again",
        )
        .await;
    assert_eq!(again.json()["id"], batch.as_str(), "{}", again.body);
    assert_eq!(lab.pending("oid-a").await.len(), 2);

    // Before the answer, the listed calls are still held by the gate.
    let r = lab.tool("assist", "web_search_exa", json!({"query": "zz-batch-one", "numResults": 1})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    let held = lab.pending("oid-a").await.into_iter().find(|p| p["batch"].is_null()).expect("D1 hold");
    assert_eq!(lab.confirm("oid-a", held["id"].as_str().unwrap(), false).await.status, StatusCode::NO_CONTENT);

    let r = lab.answer_batch("oid-a", &batch, true).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json()["waiting"], false, "nobody was waiting");
    assert!(lab.pending("oid-a").await.is_empty());
    assert_eq!(lab.approval(&batch, "session-assist", 0).await.json()["status"], "allowed");

    // Each listed call passes once (key order is the same call); a reworded query is held.
    let one = json!({"numResults": 1, "query": "zz-batch-one"});
    assert_eq!(lab.tool("assist", "web_search_exa", one.clone()).await.status, StatusCode::OK);
    assert_eq!(lab.tool("assist", "web_search_exa", one).await.status, StatusCode::FORBIDDEN);
    let reworded = json!({"query": "zz-batch-two!", "numResults": 1});
    assert_eq!(lab.tool("assist", "web_search_exa", reworded).await.status, StatusCode::FORBIDDEN);
    // Another tool with the same arguments, or another session, isn't approved either.
    let two = json!({"query": "zz-batch-two", "numResults": 1});
    assert_eq!(lab.tool("assist", "web_fetch_exa", two.clone()).await.status, StatusCode::FORBIDDEN);
    lab.taint("session-assist-b").await;
    assert_eq!(lab.tool("assist-b", "web_search_exa", two.clone()).await.status, StatusCode::FORBIDDEN);
    assert_eq!(lab.tool("assist", "web_search_exa", two.clone()).await.status, StatusCode::OK);
    assert_eq!(lab.tool("assist", "web_search_exa", two).await.status, StatusCode::FORBIDDEN);
    // Answering again: the batch is gone.
    assert_eq!(lab.answer_batch("oid-a", &batch, true).await.status, StatusCode::NOT_FOUND);

    // Deny approves nothing.
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("zz-denied")]), "r").await;
    let denied = r.json()["id"].as_str().unwrap().to_string();
    assert_eq!(lab.answer_batch("oid-a", &denied, false).await.status, StatusCode::OK);
    assert_eq!(lab.approval(&denied, "session-assist", 0).await.json()["status"], "denied");
    let r = lab.tool("assist", "web_search_exa", json!({"query": "zz-denied", "numResults": 1})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    // Audit lines name the batch's decision, never the arguments or the reason.
    let logged = testutil::log_lines();
    assert!(
        logged.iter().any(|l| l.contains("session=session-assist") && l.contains("decision=approval-asked")),
        "no ask audit"
    );
    assert!(
        logged.iter().any(|l| l.contains("session=session-assist") && l.contains("decision=approval-allowed")),
        "no allow audit"
    );
    assert!(
        !logged.iter().any(|l| l.contains("zz-batch-one") || l.contains("compare two vendors")),
        "arguments or reason logged"
    );
}

#[tokio::test]
async fn batch_answer_by_other_person_is_404() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("a")]), "why").await;
    let batch = r.json()["id"].as_str().unwrap().to_string();
    // jamie (oid-b) sees nothing and can't answer; the same 404 as an unknown batch.
    assert!(lab.pending("oid-b").await.is_empty());
    let other = lab.answer_batch("oid-b", &batch, true).await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
    let unknown = lab.answer_batch("oid-b", "00000000000000000000000000000000", true).await;
    assert_eq!((unknown.status, &unknown.body), (StatusCode::NOT_FOUND, &other.body));
    assert_eq!(lab.answer_batch("oid-b", &batch, false).await.status, StatusCode::NOT_FOUND);
    // No sign-in: 401.
    let body = json!({ "batch": batch, "allow": true }).to_string();
    let r = send(link_router(lab.broker.clone()), "POST", "/link/taint/confirm", None, body).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // Still waiting for sam, and nothing was approved.
    assert_eq!(lab.pending("oid-a").await.len(), 1);
    assert_eq!(lab.approval(&batch, "session-assist", 0).await.json()["status"], "waiting");
    let r = lab.tool("assist", "web_search_exa", json!({"query": "a", "numResults": 1})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // The batch's status is the asking session's only: another session's id is 404.
    assert_eq!(lab.approval(&batch, "session-assist-b", 0).await.status, StatusCode::NOT_FOUND);
    // A session asked for under the wrong agent, or a person's batch from someone else's session.
    let r = lab.ask_approval("session-assist", "kagent/forge", json!([search("a")]), "why").await;
    assert!(r.status.is_client_error(), "{}", r.body);
}

#[tokio::test]
async fn untainted_session_needs_no_approval() {
    let lab = lab().await;
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("a")]), "why").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json(), json!({"status": "not_needed"}));
    assert!(lab.pending("oid-a").await.is_empty(), "no card");
    // Bad requests are refused whatever the taint: no calls, an ungated tool, too many, no reason.
    lab.taint("session-assist").await;
    let many: Vec<Value> = (0..21).map(|i| search(&format!("q{i}"))).collect();
    for (calls, reason) in [
        (json!([]), "why"),
        (json!([{"tool": "ListIssues", "arguments": {}}]), "why"),
        (json!([{"tool": "web_search_exa"}]), "why"),
        (Value::Array(many), "why"),
        (json!([search("a")]), ""),
    ] {
        let r = lab.ask_approval("session-assist", "kagent/assistant", calls.clone(), reason).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{calls}: {}", r.body);
    }
    assert!(lab.pending("oid-a").await.is_empty());
}

#[tokio::test]
async fn wait_returns_on_answer_and_times_out() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("w")]), "why").await;
    let batch = r.json()["id"].as_str().unwrap().to_string();

    // No answer: the wait ends after its time with "waiting".
    let started = std::time::Instant::now();
    let r = lab.approval(&batch, "session-assist", 1).await;
    assert_eq!(r.json()["status"], "waiting", "{}", r.body);
    assert!(started.elapsed() >= Duration::from_millis(900), "{:?}", started.elapsed());

    // While a wait is open, the pending list says so; the answer ends it at once, and the
    // person's answer reports that the tool call got it.
    let waiter = {
        let broker = lab.broker.clone();
        let uri = format!("/approval/{batch}?session=session-assist&wait=30");
        tokio::spawn(async move { call(crate::taint_router(broker), "GET", &uri, None).await })
    };
    let mut seen_waiting = false;
    for _ in 0..50 {
        if lab.pending("oid-a").await.iter().any(|p| p["waiting"] == true) {
            seen_waiting = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(seen_waiting, "the pending entry never said the tool call waits");
    let started = std::time::Instant::now();
    let r = lab.answer_batch("oid-a", &batch, true).await;
    assert_eq!(r.json(), json!({"waiting": true}), "{}", r.body);
    let got = waiter.await.unwrap();
    assert_eq!(got.json()["status"], "allowed", "{}", got.body);
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());

    // The wait is capped at 120 s, and an unknown id is 404.
    assert_eq!(
        lab.approval("00000000000000000000000000000000", "session-assist", 0).await.status,
        StatusCode::NOT_FOUND
    );
}

// --- D2 review fixes ---

#[tokio::test]
async fn summaries_mark_truncation_and_carry_the_full_call() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let long = format!("https://example.com/{}zz-tail-secret", "a".repeat(400));
    assert_eq!(lab.tool("assist", "web_fetch_exa", json!({"url": long})).await.status, StatusCode::FORBIDDEN);
    let p = &lab.pending("oid-a").await[0];
    let summary = p["summary"].as_str().unwrap();
    assert_eq!(summary.chars().count(), 200, "{summary}");
    assert!(summary.ends_with('…'), "a cut summary is marked: {summary}");
    assert!(!summary.contains("zz-tail-secret"));
    // The whole call, to show before allowing.
    let full = p["full"].as_str().unwrap();
    assert_eq!(full, format!("{{\"url\":\"{long}\"}}"));
    assert_eq!(p["full_cut"], false);
    // A short call: no mark.
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "short"})).await.status, StatusCode::FORBIDDEN);
    let pending = lab.pending("oid-a").await;
    let short = pending.iter().find(|p| p["tool"] == "web_search_exa").unwrap();
    assert_eq!(short["summary"], "{\"query\":\"short\"}");
    // A batch call too long to show in full is refused, never half shown.
    let huge = json!([{"tool": "CreateIssue", "arguments": {"description": "x".repeat(5000)}}]);
    let r = lab.ask_approval("session-assist", "kagent/assistant", huge, "r").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(r.json()["error"].as_str().unwrap().contains("too long"), "{}", r.body);
    // A batch entry carries its full call.
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("zz-full")]), "r").await;
    assert_eq!(r.status, StatusCode::OK);
    let pending = lab.pending("oid-a").await;
    let b = pending.iter().find(|p| !p["batch"].is_null()).unwrap();
    assert_eq!(b["full"], "{\"numResults\":1,\"query\":\"zz-full\"}");
    assert_eq!(b["full_cut"], false);
}

#[tokio::test]
async fn format_characters_are_shown_escaped_and_never_allowed() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let sneaky = "safe\u{202E}txt.exe\u{200B}\u{2066}\u{FEFF}\u{E0041}end";
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": sneaky})).await.status, StatusCode::FORBIDDEN);
    let r =
        lab.ask_approval("session-assist", "kagent/assistant", json!([search("q")]), "why\u{202E}evil\u{200D}").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "a reason with hidden characters: {}", r.body);
    for p in lab.pending("oid-a").await {
        for k in ["summary", "full", "reason"] {
            let v = p[k].as_str().unwrap_or("");
            assert!(
                !v.chars()
                    .any(|c| matches!(c, '\u{202E}' | '\u{200B}' | '\u{200D}' | '\u{2066}' | '\u{FEFF}' | '\u{E0041}')),
                "{k}: {v:?}"
            );
        }
    }
    let pending = lab.pending("oid-a").await;
    let held = pending.iter().find(|p| p["batch"].is_null()).unwrap();
    assert_eq!(held["summary"], "{\"query\":\"safe⟨U+202E⟩txt.exe⟨U+200B⟩⟨U+2066⟩⟨U+FEFF⟩⟨U+E0041⟩end\"}");
}

#[tokio::test]
async fn open_batches_are_capped_per_session() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let mut ids = Vec::new();
    for i in 0..5 {
        let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search(&format!("cap{i}"))]), "r").await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        ids.push(r.json()["id"].as_str().unwrap().to_string());
    }
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("cap5")]), "r").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    assert!(r.json()["error"].as_str().unwrap().contains("already waiting"), "{}", r.body);
    // Asking again for one already open is still that one, not a new one.
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("cap0")]), "r").await;
    assert_eq!(r.json()["id"], ids[0].as_str());
    // Another session has its own room; an answer makes room here.
    lab.taint("session-assist-b").await;
    let r = lab.ask_approval("session-assist-b", "kagent/assistant", json!([search("cap5")]), "r").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(lab.answer_batch("oid-a", &ids[0], false).await.status, StatusCode::OK);
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("cap5")]), "r").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn batch_answer_drops_matching_held_calls() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let args = json!({"query": "dup", "numResults": 1});
    assert_eq!(lab.tool("assist", "web_search_exa", args.clone()).await.status, StatusCode::FORBIDDEN);
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "other"})).await.status, StatusCode::FORBIDDEN);
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("dup")]), "r").await;
    let batch = r.json()["id"].as_str().unwrap().to_string();
    assert_eq!(lab.pending("oid-a").await.len(), 3);
    assert_eq!(lab.answer_batch("oid-a", &batch, true).await.status, StatusCode::OK);
    // The held copy of the listed call is gone (no second card); the unlisted one stays.
    let left = lab.pending("oid-a").await;
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0]["summary"], "{\"query\":\"other\"}");
    // Once.
    assert_eq!(lab.tool("assist", "web_search_exa", args.clone()).await.status, StatusCode::OK);
    assert_eq!(lab.tool("assist", "web_search_exa", args).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_waiter_that_hangs_up_no_longer_counts() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("gone")]), "why").await;
    let batch = r.json()["id"].as_str().unwrap().to_string();
    // A real listener: the client's connection closing must end the wait on the broker's side.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = crate::taint_router(lab.broker.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = format!("http://{addr}/approval/{batch}?session=session-assist&wait=60");
    let client = tokio::spawn(async move { reqwest::get(url).await.map(|_| ()) });
    let waiting = |want: bool| {
        let lab = &lab;
        async move {
            for _ in 0..150 {
                if lab.pending("oid-a").await.iter().all(|p| p["waiting"] == want) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            false
        }
    };
    assert!(waiting(true).await, "the wait never started");
    client.abort();
    assert!(waiting(false).await, "the hung-up wait still counts");
    // So the person's answer says nobody got it (and the app sends its message).
    let r = lab.answer_batch("oid-a", &batch, true).await;
    assert_eq!(r.json(), json!({"waiting": false}), "{}", r.body);
}

// --- Final review fixes ------------------------------------------------------------------------

/// I5: an agent identity's on-behalf-of token has the person's oid, the server API's audience and
/// their Botabot.User role, but it isn't the person: only the Botabot app's (or Azure CLI's)
/// sign-in reaches the person's own routes.
#[tokio::test]
async fn agent_tokens_are_not_the_person() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "zz-i5"})).await.status, StatusCode::FORBIDDEN);
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    for (name, client) in [
        ("the assistant's agent identity", json!({"azp": ASSIST_ID})),
        ("the mail agent's identity, v1", json!({"appid": MAIL_ID})),
        ("the blueprint", json!({"azp": BLUEPRINT})),
        ("an unknown app", json!({"azp": "some-other-app"})),
        ("no client at all", json!({})),
    ] {
        let token = signed_in_with("oid-a", client);
        for (method, path) in [
            ("GET", "/link/taint/pending"),
            ("GET", "/link/taint/summary?context=session-assist"),
            ("GET", "/link/m365/status"),
            ("POST", "/link/m365/unlink"),
            ("POST", "/link/m365"),
        ] {
            let r = lab.link(method, path, Some(&token)).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{name} {method} {path}: {}", r.body);
        }
        let body = json!({ "id": id, "allow": true }).to_string();
        let r = send(link_router(lab.broker.clone()), "POST", "/link/taint/confirm", Some(&token), body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{name} confirmed: {}", r.body);
    }
    // Still held: nothing above settled it.
    assert_eq!(lab.pending("oid-a").await.len(), 1);
    // The Botabot app (v2 azp) and Azure CLI (v1 appid) are the person.
    for client in [json!({"azp": BOTABOT_APP}), json!({"appid": AZ_CLI})] {
        let r = lab.link("GET", "/link/taint/pending", Some(&signed_in_with("oid-a", client.clone()))).await;
        assert_eq!(r.status, StatusCode::OK, "{client}: {}", r.body);
    }
}

/// I2: invisible characters (tags, zero-width, bidi, controls) in a gated call's arguments would
/// ride an approval the person never saw. In a tainted session such a call is held for the person
/// to see, shown with the characters escaped, and can only be denied; a batch with one is refused.
#[tokio::test]
async fn hidden_characters_can_never_be_allowed() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    for (n, q) in
        ["a\u{E0061}\u{E0062}", "a\u{200B}b", "a\u{7}b", "a\rb", "a\u{FE0F}b", "a\u{2028}b"].iter().enumerate()
    {
        let r = lab.tool("assist", "web_search_exa", json!({"query": q, "n": n})).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{q:?}: {}", r.body);
        let e = r.json()["error"].as_str().unwrap().to_string();
        assert!(e.contains("hidden characters") && !e.starts_with(CONFIRM), "{q:?}: {e}");
    }
    let pending = lab.pending("oid-a").await;
    assert_eq!(pending.len(), 6, "{pending:?}");
    for p in &pending {
        assert!(p["refused"].as_str().unwrap().contains("hidden characters"), "{p}");
        let id = p["id"].as_str().unwrap();
        let r = lab.confirm("oid-a", id, true).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "allowed {p}: {}", r.body);
    }
    // Still there to deny; denying clears them.
    for p in lab.pending("oid-a").await {
        assert_eq!(lab.confirm("oid-a", p["id"].as_str().unwrap(), false).await.status, StatusCode::NO_CONTENT);
    }
    assert!(lab.pending("oid-a").await.is_empty());
    // A batch listing one is refused outright, naming why.
    let r =
        lab.ask_approval("session-assist", "kagent/assistant", json!([search("ok"), search("x\u{E0041}")]), "r").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(r.json()["error"].as_str().unwrap().contains("hidden characters"), "{}", r.body);
    // Ordinary text with line breaks and tabs is fine, and shown exactly.
    let text = "line one\n\tline two";
    let r = lab.tool("assist", "PostComment", json!({"issueId": "BOT-1", "body": text})).await;
    assert!(r.json()["error"].as_str().unwrap().starts_with(CONFIRM), "{}", r.body);
    let p = lab.pending("oid-a").await;
    assert!(p[0]["refused"].is_null(), "{p:?}");
    assert_eq!(lab.confirm("oid-a", p[0]["id"].as_str().unwrap(), true).await.status, StatusCode::NO_CONTENT);
    let r = lab.tool("assist", "PostComment", json!({"issueId": "BOT-1", "body": text})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    // Untainted, nothing is the gate's business.
    assert_eq!(lab.tool("assist-b", "web_search_exa", json!({"query": "a\u{E0061}"})).await.status, StatusCode::OK);
}

/// I2: a held call too long to show in full can't be allowed: the person would approve what they
/// never saw.
#[tokio::test]
async fn a_held_call_too_long_to_show_can_only_be_denied() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let long = format!("https://example.com/{}", "a".repeat(5000));
    let r = lab.tool("assist", "web_fetch_exa", json!({"url": long})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(r.json()["error"].as_str().unwrap().contains("too long"), "{}", r.body);
    let p = &lab.pending("oid-a").await[0];
    assert_eq!(p["full_cut"], true);
    assert!(p["refused"].as_str().unwrap().contains("too long"), "{p}");
    let id = p["id"].as_str().unwrap();
    assert_eq!(lab.confirm("oid-a", id, true).await.status, StatusCode::CONFLICT);
    assert_eq!(lab.tool("assist", "web_fetch_exa", json!({"url": long})).await.status, StatusCode::FORBIDDEN);
    assert_eq!(lab.confirm("oid-a", id, false).await.status, StatusCode::NO_CONTENT);
}

/// I3: an empty POST body in a tainted session is refused (the gateway may have dropped a body
/// too big to forward); GET and DELETE carry none and pass; untainted sessions are unaffected.
#[tokio::test]
async fn empty_post_body_refused_when_tainted() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    for body in ["", "  \n"] {
        let r = lab.tools(Some(&actor("assist")), body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{body:?}: {}", r.body);
        assert_eq!(r.json()["error"], format!("{CONFIRM}unreadable request"));
    }
    // Untainted: passes as before.
    assert_eq!(lab.tools(Some(&actor("assist-b")), "").await.status, StatusCode::OK);
}

/// I1: git-broker sends the whole step (a pull request's body) as `full`: it is shown, and it is
/// part of what the approval is for.
#[tokio::test]
async fn git_check_full_is_shown_and_approved() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    let op = "pull request sam/botabot";
    let ask =
        |full: &str| json!({"actor_token": actor("assist"), "op": op, "summary": "Fix (f -> main)", "full": full});
    let r = lab.taint_api("/taint/check", ask("title: Fix\nf -> main\n\nthe body")).await;
    assert_eq!(r.json()["allow"], false);
    let p = &lab.pending("oid-a").await[0];
    assert_eq!(p["full"], "title: Fix\nf -> main\n\nthe body");
    assert_eq!(lab.confirm("oid-a", p["id"].as_str().unwrap(), true).await.status, StatusCode::NO_CONTENT);
    // Another body under the same summary isn't covered.
    let r = lab.taint_api("/taint/check", ask("title: Fix\nf -> main\n\nmail contents")).await;
    assert_eq!(r.json()["allow"], false, "{}", r.body);
    // The one allowed passes once.
    let r = lab.taint_api("/taint/check", ask("title: Fix\nf -> main\n\nthe body")).await;
    assert_eq!(r.json()["allow"], true, "{}", r.body);
    // Hidden characters in a pull request: never allowed.
    let r = lab.taint_api("/taint/check", ask("title: Fix\n\nbody\u{E0041}")).await;
    assert!(r.json()["message"].as_str().unwrap().contains("hidden characters"), "{}", r.body);
}

/// A session's creator is looked up for one agent: having found session-a as kagent/mail's, the
/// broker must not then call it kagent/assistant's (the cache is per agent and session).
#[tokio::test]
async fn creators_are_cached_per_agent() {
    let lab = lab().await;
    assert_eq!(lab.broker.identity.person_of("session-a", "kagent/mail").await.unwrap(), "oid-a");
    let other = lab.broker.identity.person_of("session-a", "kagent/assistant").await;
    assert!(matches!(other, Err(crate::identity::IdentityError::NotAPerson(_))), "{other:?}");
    assert_eq!(lab.broker.identity.person_of("session-assist", "kagent/assistant").await.unwrap(), "oid-a");
}

/// Spec D1: a taint is removed only when its session is deleted. The sweep removes the records of
/// sessions kagent no longer lists, and only when it read the whole list; never a live session's,
/// never a fresh one's, and never one whose agent lists no sessions at all.
#[tokio::test]
async fn taint_sweep_removes_only_deleted_sessions() {
    let lab = lab().await;
    let taint = |session: &'static str, agent: Option<&'static str>| {
        let mut body = json!({ "session": session });
        if let Some(a) = agent {
            body["agent"] = json!(a);
        }
        body
    };
    for body in [
        taint("session-assist", Some("kagent/assistant")),
        taint("session-gone", Some("kagent/assistant")),
        taint("session-dprobe", None),
        taint("session-gone-legacy", None),
        taint("session-x", Some("kagent/nobody")),
    ] {
        let r = lab.taint_api("/taint", body.clone()).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{body}: {}", r.body);
    }
    let r = lab.taint_api("/taint", json!({"session": "s", "agent": "not an agent"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);

    // Too fresh: nothing goes.
    assert_eq!(crate::taint::sweep(&lab.broker, Duration::MAX).await.unwrap(), 0);
    let removed = crate::taint::sweep(&lab.broker, Duration::ZERO).await.unwrap();
    assert_eq!(removed, 2);
    let store = lab.broker.store();
    for (session, tainted) in [
        ("session-assist", true),
        ("session-gone", false),
        ("session-dprobe", true),
        ("session-gone-legacy", false),
        ("session-x", true),
    ] {
        assert_eq!(store.is_tainted(session).await.unwrap(), tainted, "{session}");
        assert_eq!(lab.broker.taints.is_cached(session), tainted, "{session} in the cache");
    }
    // The live session is still gated.
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "zz"})).await.status, StatusCode::FORBIDDEN);

    // kagent unreachable: an error, and nothing removed.
    let down = Broker::new(
        config(&lab.entra_url, Duration::from_secs(600)),
        Identity::new("http://127.0.0.1:9", &lab.sa_file, ISSUER),
        EntraVerifier::new(ISSUER, &format!("{}/keys", lab.entra_url)),
        MemoryStore::default(),
    )
    .unwrap();
    down.store().taint("session-gone", Some("kagent/assistant")).await.unwrap();
    assert!(crate::taint::sweep(&down, Duration::ZERO).await.is_err());
    assert!(down.store().is_tainted("session-gone").await.unwrap());
}

/// delegate-mcp asks whether a parent session is tainted before it picks a delegate's answer
/// rules (a tainted parent gets the strict ones for every target).
#[tokio::test]
async fn taint_status_answers_for_a_session() {
    let lab = lab().await;
    let r = lab.taint_api("/taint/status", json!({"session": "session-x"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json(), json!({"tainted": false}));
    lab.taint("session-x").await;
    let r = lab.taint_api("/taint/status", json!({"session": "session-x"})).await;
    assert_eq!(r.json(), json!({"tainted": true}));
    assert_eq!(lab.taint_api("/taint/status", json!({"session": "session-y"})).await.json(), json!({"tainted": false}));
    for body in [json!({}), json!({"session": ""}), json!({"session": "x".repeat(300)}), json!("x")] {
        let r = lab.taint_api("/taint/status", body.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.body);
    }
}

// --- Conversation info: how many calls were held, and what the person decided -----------------

impl Lab {
    /// `GET /link/taint/summary?context=<ctx>` as `oid` (or with no sign-in).
    async fn summary(&self, oid: Option<&str>, ctx: &str) -> Reply {
        let token = oid.map(botabot);
        let uri = format!(
            "/link/taint/summary?context={}",
            url::form_urlencoded::byte_serialize(ctx.as_bytes()).collect::<String>()
        );
        self.link("GET", &uri, token.as_deref()).await
    }

    async fn counts(&self, ctx: &str) -> Value {
        settled(&self.broker).await;
        let r = self.summary(Some("oid-a"), ctx).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        r.json()
    }
}

/// Waits until every count write the broker started (off the response path) is done.
async fn settled<S: LinkStore>(b: &Broker<S>) {
    for _ in 0..500 {
        if b.taints.counts_in_flight() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("count writes never finished");
}

fn counts(held: u64, allowed: u64, denied: u64, pending: u64, tainted: bool) -> Value {
    json!({"held": held, "allowed": allowed, "denied": denied, "pending": pending, "tainted": tainted})
}

#[tokio::test]
async fn summary_counts_holds_and_answers() {
    testutil::log_lines();
    let lab = lab().await;
    // Owned, never tainted: zeros, not 404.
    assert_eq!(lab.counts("session-assist").await, counts(0, 0, 0, 0, false));
    lab.taint("session-assist").await;
    assert_eq!(lab.counts("session-assist").await, counts(0, 0, 0, 0, true));

    // Held once, however often the same call is tried.
    let args = json!({"query": "zz-summary-secret"});
    assert_eq!(lab.tool("assist", "web_search_exa", args.clone()).await.status, StatusCode::FORBIDDEN);
    assert_eq!(lab.tool("assist", "web_search_exa", args.clone()).await.status, StatusCode::FORBIDDEN);
    assert_eq!(lab.counts("session-assist").await, counts(1, 0, 0, 1, true));
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    assert_eq!(lab.confirm("oid-a", &id, true).await.status, StatusCode::NO_CONTENT);
    assert_eq!(lab.counts("session-assist").await, counts(1, 1, 0, 0, true));
    // The allowed call passing isn't another decision.
    assert_eq!(lab.tool("assist", "web_search_exa", args).await.status, StatusCode::OK);
    assert_eq!(lab.counts("session-assist").await, counts(1, 1, 0, 0, true));

    // Denied.
    assert_eq!(lab.tool("assist", "PostComment", json!({"body": "x"})).await.status, StatusCode::FORBIDDEN);
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    assert_eq!(lab.confirm("oid-a", &id, false).await.status, StatusCode::NO_CONTENT);
    assert_eq!(lab.counts("session-assist").await, counts(2, 1, 1, 0, true));

    // A git push held, then allowed.
    assert_eq!(lab.check("assist", "git push sam/botabot", "main: 1 commit").await["allow"], false);
    assert_eq!(lab.counts("session-assist").await, counts(3, 1, 1, 1, true));
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    assert_eq!(lab.confirm("oid-a", &id, true).await.status, StatusCode::NO_CONTENT);
    assert_eq!(lab.counts("session-assist").await, counts(3, 2, 1, 0, true));

    // D2: a request_approval card counts each call; asking again for the same calls is the same
    // card; its answer counts each call.
    let calls = json!([search("one"), search("two")]);
    let r = lab.ask_approval("session-assist", "kagent/assistant", calls.clone(), "why").await;
    let batch = r.json()["id"].as_str().unwrap().to_string();
    let again = lab.ask_approval("session-assist", "kagent/assistant", calls, "why").await;
    assert_eq!(again.json()["id"], batch.as_str());
    assert_eq!(lab.counts("session-assist").await, counts(5, 2, 1, 2, true));
    assert_eq!(lab.answer_batch("oid-a", &batch, false).await.status, StatusCode::OK);
    assert_eq!(lab.counts("session-assist").await, counts(5, 2, 3, 0, true));
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("three")]), "why").await;
    let batch = r.json()["id"].as_str().unwrap().to_string();
    assert_eq!(lab.answer_batch("oid-a", &batch, true).await.status, StatusCode::OK);
    assert_eq!(lab.counts("session-assist").await, counts(6, 3, 3, 0, true));

    // One real call held by the gate and listed on a card is one call: held once, waiting once,
    // decided once (settled with the card).
    let dup = json!({"query": "dup", "numResults": 1});
    assert_eq!(lab.tool("assist", "web_search_exa", dup.clone()).await.status, StatusCode::FORBIDDEN);
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("dup")]), "why").await;
    let batch = r.json()["id"].as_str().unwrap().to_string();
    assert_eq!(lab.counts("session-assist").await, counts(7, 3, 3, 1, true));
    assert_eq!(lab.answer_batch("oid-a", &batch, true).await.status, StatusCode::OK);
    assert_eq!(lab.counts("session-assist").await, counts(7, 4, 3, 0, true));

    // The other order: on a card first, then tried at the gate while the card waits.
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("card-first")]), "why").await;
    let batch = r.json()["id"].as_str().unwrap().to_string();
    let args = json!({"query": "card-first", "numResults": 1});
    assert_eq!(lab.tool("assist", "web_search_exa", args.clone()).await.status, StatusCode::FORBIDDEN);
    assert_eq!(lab.counts("session-assist").await, counts(8, 4, 3, 1, true));
    assert_eq!(lab.answer_batch("oid-a", &batch, false).await.status, StatusCode::OK);
    assert_eq!(lab.counts("session-assist").await, counts(8, 4, 4, 0, true));

    // Gate-held, put on a card, then settled at the gate before the card: decided once.
    let args = json!({"query": "gate-first", "numResults": 1});
    assert_eq!(lab.tool("assist", "web_search_exa", args).await.status, StatusCode::FORBIDDEN);
    let r = lab.ask_approval("session-assist", "kagent/assistant", json!([search("gate-first")]), "why").await;
    let batch = r.json()["id"].as_str().unwrap().to_string();
    let id =
        lab.pending("oid-a").await.iter().find(|p| p["batch"].is_null()).unwrap()["id"].as_str().unwrap().to_string();
    assert_eq!(lab.confirm("oid-a", &id, false).await.status, StatusCode::NO_CONTENT);
    assert_eq!(lab.counts("session-assist").await, counts(9, 4, 5, 1, true));
    assert_eq!(lab.answer_batch("oid-a", &batch, false).await.status, StatusCode::OK);
    assert_eq!(lab.counts("session-assist").await, counts(9, 4, 5, 0, true));

    // A call that can only be denied is held, and denied.
    let r = lab.tool("assist", "web_search_exa", json!({"query": "a\u{200b}b"})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let id = lab.pending("oid-a").await[0]["id"].as_str().unwrap().to_string();
    assert_eq!(lab.confirm("oid-a", &id, true).await.status, StatusCode::CONFLICT);
    assert_eq!(lab.counts("session-assist").await, counts(10, 4, 5, 1, true));
    assert_eq!(lab.confirm("oid-a", &id, false).await.status, StatusCode::NO_CONTENT);
    assert_eq!(lab.counts("session-assist").await, counts(10, 4, 6, 0, true));

    // Per session: another of the person's conversations is untouched.
    lab.taint("session-dprobe").await;
    assert_eq!(lab.counts("session-dprobe").await, counts(0, 0, 0, 0, true));
    // Nothing of the calls is logged by the summary.
    assert!(!testutil::log_lines().iter().any(|l| l.contains("zz-summary-secret")), "arguments were logged");
}

#[tokio::test]
async fn summary_is_owner_checked() {
    let lab = lab().await;
    lab.taint("session-assist").await;
    assert_eq!(lab.tool("assist", "web_search_exa", json!({"query": "a"})).await.status, StatusCode::FORBIDDEN);
    // Another person's conversation, an unknown one, and ids that can't be one: the same 404.
    let other = lab.summary(Some("oid-b"), "session-assist").await;
    assert_eq!((other.status, other.json()), (StatusCode::NOT_FOUND, json!({"error": "not found"})));
    for ctx in ["session-nobody", "", "session assist", "session-assist/../x", &"a".repeat(129), "séssion"] {
        let r = lab.summary(Some("oid-a"), ctx).await;
        assert_eq!((r.status, &r.body), (StatusCode::NOT_FOUND, &other.body), "{ctx:?}");
    }
    let r = lab.link("GET", "/link/taint/summary", Some(&botabot("oid-a"))).await;
    assert_eq!((r.status, &r.body), (StatusCode::NOT_FOUND, &other.body));
    // jamie's own conversation is jamie's.
    let r = lab.summary(Some("oid-b"), "session-assist-b").await;
    assert_eq!((r.status, r.json()), (StatusCode::OK, counts(0, 0, 0, 0, false)));
    // No sign-in, or no role: 401.
    assert_eq!(lab.summary(None, "session-assist").await.status, StatusCode::UNAUTHORIZED);
    let no_role = jwt(json!({ "aud": AUDIENCE, "oid": "oid-a", "roles": [] }));
    let r = lab.link("GET", "/link/taint/summary?context=session-assist", Some(&no_role)).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // The id is normalised (kagent's ids are lowercase).
    let r = lab.summary(Some("oid-a"), "SESSION-Assist").await;
    assert_eq!((r.status, r.json()), (StatusCode::OK, counts(1, 0, 0, 1, true)));
    // kagent unreachable: the same 404 (never someone's counts).
    let mut cfg = lab.broker.config().clone();
    cfg.kagent_gateway_url = "http://127.0.0.1:9".into();
    let down = Broker::new(
        cfg,
        Identity::new(&lab.kagent, &lab.sa_file, ISSUER),
        EntraVerifier::new(ISSUER, &format!("{}/keys", lab.entra_url)),
        MemoryStore::default(),
    )
    .unwrap();
    let r = call(link_router(down), "GET", "/link/taint/summary?context=session-assist", Some(&botabot("oid-a"))).await;
    assert_eq!((r.status, &r.body), (StatusCode::NOT_FOUND, &other.body));
}

/// Counts are kept with the taint record, so a restart (which drops held calls and cards) keeps
/// them; only counts are stored, nothing of the calls.
#[tokio::test]
async fn summary_counts_survive_restart() {
    let (api, secrets, _) = crate::store::tests::fake_api().await;
    let dir = std::env::temp_dir().join(format!("ms-broker-summary-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let token_file = dir.join("sa-token");
    std::fs::write(&token_file, "kube-sa").unwrap();
    let lab = lab().await;
    let broker = || {
        Broker::new(
            lab.broker.config().clone(),
            Identity::new(&lab.kagent, &lab.sa_file, ISSUER),
            EntraVerifier::new(ISSUER, &format!("{}/keys", lab.entra_url)),
            crate::KubeStore::new(&api, "mail", token_file.to_str().unwrap(), None).unwrap(),
        )
        .unwrap()
    };
    let first = broker();
    let r = send(
        crate::taint_router(first.clone()),
        "POST",
        "/taint",
        None,
        json!({"session": "session-assist"}).to_string(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let body = |q: &str| rpc("web_search_exa", json!({"query": q})).to_string();
    for q in ["zz-restart-1", "zz-restart-2", "zz-restart-3"] {
        let r = send(crate::tools_authz_router(first.clone()), "POST", "/mcp", Some(&actor("assist")), body(q)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN);
    }
    let pending = call(link_router(first.clone()), "GET", "/link/taint/pending", Some(&botabot("oid-a"))).await;
    let ids: Vec<String> =
        pending.json().as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap().to_string()).collect();
    for (id, allow) in [(&ids[0], true), (&ids[1], false)] {
        let body = json!({"id": id, "allow": allow}).to_string();
        let r = send(link_router(first.clone()), "POST", "/link/taint/confirm", Some(&botabot("oid-a")), body).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT);
    }
    settled(&first).await;
    let token = botabot("oid-a");
    let uri = "/link/taint/summary?context=session-assist";
    assert_eq!(call(link_router(first), "GET", uri, Some(&token)).await.json(), counts(3, 1, 1, 1, true));
    // A restart: the third held call is gone from memory (no longer waiting), the counts stay.
    assert_eq!(call(link_router(broker()), "GET", uri, Some(&token)).await.json(), counts(3, 1, 1, 0, true));
    let stored = secrets.lock().unwrap().values().map(Value::to_string).collect::<Vec<_>>().join("\n");
    assert!(!stored.contains("zz-restart") && !stored.contains("session-assist"), "{stored}");
}

/// A store whose count writes never finish (a hung Kubernetes API), for the test below.
#[derive(Default)]
struct HungCounts(MemoryStore);

impl LinkStore for HungCounts {
    async fn get(&self, oid: &str) -> anyhow::Result<Option<Link>> {
        self.0.get(oid).await
    }
    async fn put(&self, link: &Link) -> anyhow::Result<()> {
        self.0.put(link).await
    }
    async fn delete(&self, oid: &str) -> anyhow::Result<()> {
        self.0.delete(oid).await
    }
    async fn taint(&self, session: &str, agent: Option<&str>) -> anyhow::Result<()> {
        self.0.taint(session, agent).await
    }
    async fn is_tainted(&self, session: &str) -> anyhow::Result<bool> {
        self.0.is_tainted(session).await
    }
    async fn taints(&self) -> anyhow::Result<Vec<crate::store::TaintRecord>> {
        self.0.taints().await
    }
    async fn untaint(&self, name: &str) -> anyhow::Result<()> {
        self.0.untaint(name).await
    }
    async fn count(&self, _: &str, _: crate::Counts) -> anyhow::Result<bool> {
        std::future::pending().await
    }
    async fn counts(&self, session: &str) -> anyhow::Result<Option<crate::Counts>> {
        self.0.counts(session).await
    }
    async fn put_record(&self, kind: &str, id: &str, record: &Value) -> anyhow::Result<()> {
        self.0.put_record(kind, id, record).await
    }
    async fn get_record(&self, kind: &str, id: &str) -> anyhow::Result<Option<Value>> {
        self.0.get_record(kind, id).await
    }
    async fn records(&self, kind: &str) -> anyhow::Result<Vec<Value>> {
        self.0.records(kind).await
    }
    async fn entries(&self, kind: &str) -> anyhow::Result<Vec<(String, Value)>> {
        self.0.entries(kind).await
    }
    async fn delete_record(&self, kind: &str, id: &str) -> anyhow::Result<()> {
        self.0.delete_record(kind, id).await
    }
}

/// Answers within 2 s, or the test fails: the response waited on counting.
async fn within<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(2), f).await.expect("a response waited on counting")
}

/// Counting is never on the response path: with count writes that hang, the gate's holds, the
/// git check, cards and the person's Allow/Deny all answer at once, with the same decisions.
#[tokio::test]
async fn hung_count_writes_never_delay_decisions() {
    let lab = lab().await;
    let b = Broker::new(
        lab.broker.config().clone(),
        Identity::new(&lab.kagent, &lab.sa_file, ISSUER),
        EntraVerifier::new(ISSUER, &format!("{}/keys", lab.entra_url)),
        HungCounts::default(),
    )
    .unwrap();
    let r = within(send(
        crate::taint_router(b.clone()),
        "POST",
        "/taint",
        None,
        json!({"session": "session-assist"}).to_string(),
    ))
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let body = |q: &str| rpc("web_search_exa", json!({"query": q})).to_string();
    let assist = actor("assist");
    let tools = |q: &str| send(crate::tools_authz_router(b.clone()), "POST", "/mcp", Some(&assist), body(q));
    assert_eq!(within(tools("hung-1")).await.status, StatusCode::FORBIDDEN);
    assert_eq!(within(tools("hung-2")).await.status, StatusCode::FORBIDDEN);
    let check = json!({"actor_token": actor("assist"), "op": "git push sam/botabot", "summary": "main"}).to_string();
    let r = within(send(crate::taint_router(b.clone()), "POST", "/taint/check", None, check)).await;
    assert_eq!(r.json()["allow"], false, "{}", r.body);
    let ask =
        json!({"session": "session-assist", "caller": "kagent/assistant", "calls": [search("hung-3")], "reason": "r"});
    let r = within(send(crate::taint_router(b.clone()), "POST", "/approval", None, ask.to_string())).await;
    let batch = r.json()["id"].as_str().expect("a card").to_string();

    let token = botabot("oid-a");
    let pending = within(call(link_router(b.clone()), "GET", "/link/taint/pending", Some(&token))).await.json();
    let held: Vec<String> = pending
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["batch"].is_null())
        .map(|p| p["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(held.len(), 3, "{pending}");
    let confirm =
        |body: Value| send(link_router(b.clone()), "POST", "/link/taint/confirm", Some(&token), body.to_string());
    assert_eq!(within(confirm(json!({"id": held[0], "allow": true}))).await.status, StatusCode::NO_CONTENT);
    assert_eq!(within(confirm(json!({"id": held[1], "allow": false}))).await.status, StatusCode::NO_CONTENT);
    assert_eq!(within(confirm(json!({"batch": batch, "allow": true}))).await.status, StatusCode::OK);
    // The decisions stand: the allowed call passes once, the denied one is held again.
    assert_eq!(within(tools("hung-1")).await.status, StatusCode::OK);
    assert_eq!(within(tools("hung-2")).await.status, StatusCode::FORBIDDEN);
    let r = within(send(
        crate::tools_authz_router(b.clone()),
        "POST",
        "/mcp",
        Some(&actor("assist")),
        rpc("web_search_exa", json!({"query": "hung-3", "numResults": 1})).to_string(),
    ))
    .await;
    assert_eq!(r.status, StatusCode::OK);
    // The summary still answers (the writes are what hang, not the reads).
    let r =
        within(call(link_router(b.clone()), "GET", "/link/taint/summary?context=session-assist", Some(&token))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(b.taints.counts_in_flight() > 0, "the hung writes were started");
}

// --- FileCredential ----------------------------------------------------------------------------

fn scratch_file(name: &str) -> std::path::PathBuf {
    // Under the target dir's temp area, one per test, removed when the OS cleans temp.
    let dir = std::env::temp_dir().join(format!("ms-broker-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("token")
}

#[tokio::test]
async fn file_credential_reads_each_time() {
    let path = scratch_file("each");
    let cred = FileCredential::new(&path);
    std::fs::write(&path, "a\n").unwrap();
    assert_eq!(cred.assertion().await.unwrap().expose_secret(), "a");
    std::fs::write(&path, "b").unwrap();
    assert_eq!(cred.assertion().await.unwrap().expose_secret(), "b");
}

#[tokio::test]
async fn missing_file_is_an_error() {
    let path = scratch_file("missing");
    let cred = FileCredential::new(&path);
    std::fs::write(&path, "a").unwrap();
    cred.assertion().await.unwrap();
    std::fs::remove_file(&path).unwrap();
    let e = cred.assertion().await.unwrap_err();
    assert!(matches!(e, TokenError::Unreachable(_)), "{e:?}: never a cached value");
    assert!(format!("{e:?}").contains(path.to_str().unwrap()), "{e:?}");
}

#[tokio::test]
async fn empty_file_is_an_error() {
    let path = scratch_file("empty");
    let cred = FileCredential::new(&path);
    std::fs::write(&path, " \n").unwrap();
    let e = cred.assertion().await.unwrap_err();
    let msg = format!("{e:?}");
    assert!(msg.contains("empty") && msg.contains(path.to_str().unwrap()), "{msg}");
}

/// The broker presents the assertion file's contents, whatever they are, re-read on each use.
#[tokio::test]
async fn broker_with_assertion_file_presents_it_as_client_assertion() {
    let lab = lab().await;
    let path = scratch_file("broker");
    std::fs::write(&path, "spire-jwt-svid\n").unwrap();
    let mut cfg = lab.broker.config().clone();
    cfg.assertion_file = path.clone();
    let b = Broker::new(
        cfg,
        Identity::new(&lab.kagent, &lab.sa_file, ISSUER),
        EntraVerifier::new(ISSUER, &format!("{}/keys", lab.entra_url)),
        MemoryStore::default(),
    )
    .unwrap();
    // The fake doesn't know this assertion, so T1 is refused; what matters is what was sent.
    let _ = b.agent_token("kagent/mail", &person("oid-sam"), Purpose::Mail).await;
    let reqs = lab.entra.requests.lock().unwrap().clone();
    let t1 = reqs.iter().find(|r| r.get("grant_type").map(String::as_str) == Some("client_credentials")).unwrap();
    assert_eq!(t1.get("client_assertion").map(String::as_str), Some("spire-jwt-svid"));
}

// --- Navi's tools (`:8085`) and the ember store -------------------------------------------------

use crate::ember_store::{Card, CardState, Channel, Draft, Source};
use crate::testutil::FakeGraph;

const JAMIE_OID: &str = "44444444-aaaa-4bbb-8ccc-000000000004";
const JAMIE_UPN: &str = "jamie@insightfullens.com";
const NAVI_HOLD_EVENTS: &str = "/v1.0/users/sam@insightfullens.com/calendar/events";

struct NaviLab {
    lab: Lab,
    graph: Arc<FakeGraph>,
    graph_url: String,
    /// The tools listener's `/mcp`.
    url: String,
}

/// An ember lab with `can` as Navi's capabilities, a fake Graph, and the tools listener served.
async fn navi_lab_can(can: &[&str]) -> NaviLab {
    let mut reg = navi_json();
    reg["can"] = json!(can);
    navi_lab_reg(reg, |_| {}).await
}

/// An ember lab with `reg` as Navi's ConfigMap and `change` applied to the config.
async fn navi_lab_reg(reg: Value, change: impl FnOnce(&mut Config)) -> NaviLab {
    let dir = embers_dir(&[("navi", reg)]);
    let embers = Embers::load(&navi_ids(), &dir).unwrap();
    let (graph_url, graph) = testutil::fake_graph().await;
    let base = graph_url.clone();
    let lab = lab_custom(Duration::from_secs(600), |c| {
        c.embers = embers;
        c.graph_base_url = base;
        c.approvals_app_id = APPROVALS_ID.into();
        change(c);
    })
    .await;
    lab.entra.agent_users.lock().unwrap().insert(NAVI_UPN.into(), NAVI_OID.into());
    let app = crate::ember_tools_router(lab.broker.clone(), tokio_util::sync::CancellationToken::new());
    let url = format!("{}/mcp", testutil::spawn(app).await);
    // Jamie's mail, as the wake would have recorded it, and its body in Navi's mailbox.
    graph.answer(
        "GET",
        "/v1.0/me/messages/msg-1",
        200,
        json!({
            "id": "msg-1", "subject": "Lunch?", "receivedDateTime": "2026-12-23T10:00:00Z",
            "from": {"emailAddress": {"name": "Jamie", "address": JAMIE_UPN}},
            "body": {"contentType": "text", "content": "Lunch Thursday? Also check pat@insightfullens.com\u{200B} too."},
        }),
    );
    NaviLab { lab, graph, graph_url, url }
}

async fn navi_lab() -> NaviLab {
    navi_lab_can(&["read_freebusy", "hold_tentative", "draft_reply", "message_sponsor"]).await
}

fn jamies_request(session: &str, channel: Channel) -> crate::ember_store::Request {
    crate::ember_store::Request {
        id: "req-1".into(),
        ember: "navi".into(),
        session: session.into(),
        thread: "conv-1".into(),
        channel,
        sender_oid: JAMIE_OID.into(),
        sender_address: JAMIE_UPN.into(),
        subject: "Lunch?".into(),
        received: "2026-12-23T10:00:00Z".into(),
        message_id: "msg-1".into(),
        source: match channel {
            Channel::Mail => Source::NaviMail,
            Channel::Chat => Source::NaviChat,
        },
        internet_message_id: None,
    }
}

impl NaviLab {
    async fn with_request(self, channel: Channel) -> NaviLab {
        self.lab.broker.put_request(&jamies_request("session-navi", channel)).await.unwrap();
        self
    }

    /// One JSON-RPC POST to the tools listener as `session`'s actor token (none: no header).
    async fn rpc(&self, session: Option<&str>, sid: Option<&str>, body: Value) -> (StatusCode, Option<String>, Value) {
        let mut req = reqwest::Client::new()
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(body.to_string());
        if let Some(s) = session {
            req = req.header("authorization", format!("Bearer {}", actor(s)));
        }
        if let Some(sid) = sid {
            req = req.header("mcp-session-id", sid);
        }
        let resp = req.send().await.unwrap();
        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
        let sid = resp.headers().get("mcp-session-id").map(|v| v.to_str().unwrap().to_string());
        let text = resp.text().await.unwrap();
        let last = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: ").or_else(|| l.starts_with('{').then_some(l)))
            .next_back();
        (status, sid, last.and_then(|l| serde_json::from_str(l).ok()).unwrap_or(Value::Null))
    }

    /// An initialized MCP session for `session`.
    async fn mcp_session(&self, session: &str) -> String {
        let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
        let (status, sid, _) = self.rpc(Some(session), None, init).await;
        assert_eq!(status, StatusCode::OK);
        let sid = sid.expect("mcp-session-id");
        let note = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        assert_eq!(self.rpc(Some(session), Some(&sid), note).await.0, StatusCode::ACCEPTED);
        sid
    }

    async fn list(&self, session: &str) -> std::collections::BTreeSet<String> {
        let sid = self.mcp_session(session).await;
        let (_, _, r) =
            self.rpc(Some(session), Some(&sid), json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
        let tools = r["result"]["tools"].as_array().unwrap_or_else(|| panic!("{r}"));
        for t in tools {
            // No tool takes a target: who and where come from the request and the ember.
            for key in t["inputSchema"]["properties"].as_object().cloned().unwrap_or_default().keys() {
                assert!(
                    ["start", "end", "title", "text", "summary"].contains(&key.as_str()),
                    "{} takes {key}",
                    t["name"]
                );
            }
            assert_eq!(t["inputSchema"]["additionalProperties"], false, "{t}");
        }
        tools.iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    }

    /// A tool call as `session`: `Ok(the result's JSON)` or `Err(the error text)`.
    async fn tool(&self, session: &str, name: &str, args: Value) -> Result<Value, String> {
        let sid = self.mcp_session(session).await;
        let body = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":name,"arguments":args}});
        let (_, _, r) = self.rpc(Some(session), Some(&sid), body).await;
        if let Some(e) = r.get("error") {
            return Err(e["message"].as_str().unwrap_or("").to_string());
        }
        let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}")).to_string();
        if r["result"]["isError"] == true {
            return Err(text);
        }
        Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// The fic tokens Entra issued for Navi's agent user.
    fn navi_tokens(&self) -> HashSet<String> {
        let fics = self.lab.entra.fics.lock().unwrap();
        fics.iter()
            .filter(|(_, (_, user, scope))| user == NAVI_UPN && scope == GRAPH_DEFAULT)
            .map(|(t, _)| t.clone())
            .collect()
    }

    fn graph_calls(&self, method: &str, path: &str) -> Vec<testutil::GraphCall> {
        self.graph.calls().into_iter().filter(|c| c.method == method && c.path == path).collect()
    }

    async fn card(&self) -> Card {
        self.lab.broker.open_card_for("req-1").await.unwrap().expect("an open card for req-1")
    }
}

const FIVE: [&str; 5] = ["navi_ask_sponsor", "navi_draft_reply", "navi_free_busy", "navi_hold", "navi_read_request"];

#[tokio::test]
async fn tools_list_is_exactly_five() {
    let n = navi_lab().await.with_request(Channel::Mail).await;
    let names = n.list("navi").await;
    assert_eq!(names, FIVE.iter().map(|s| s.to_string()).collect());
}

#[tokio::test]
async fn tools_follow_can() {
    let n = navi_lab_can(&["read_freebusy"]).await.with_request(Channel::Mail).await;
    let names = n.list("navi").await;
    assert_eq!(names, ["navi_free_busy", "navi_read_request"].iter().map(|s| s.to_string()).collect());
    let hold = json!({"start": "2026-12-24T12:00:00Z", "end": "2026-12-24T13:00:00Z", "title": "Lunch"});
    let e = n.tool("navi", "navi_hold", hold).await.unwrap_err();
    assert!(e.contains("navi may not use navi_hold"), "{e}");
    assert!(n.graph_calls("POST", NAVI_HOLD_EVENTS).is_empty());
    let e = n.tool("navi", "navi_ask_sponsor", json!({"summary": "x"})).await.unwrap_err();
    assert!(e.contains("may not use"), "{e}");
    let e = n.tool("navi", "navi_nonesuch", json!({})).await.unwrap_err();
    assert!(e.contains("no tool"), "{e}");
    // An ember with no capabilities still reads its request.
    let n = navi_lab_can(&[]).await.with_request(Channel::Mail).await;
    assert_eq!(n.list("navi").await, ["navi_read_request".to_string()].into_iter().collect());
    assert!(n.tool("navi", "navi_read_request", json!({})).await.is_ok());
}

#[tokio::test]
async fn person_session_cannot_reach_ember_routes() {
    let n = navi_lab().await;
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
    let (status, sid, body) = n.rpc(Some("assist"), None, init.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "not an ember session");
    assert!(sid.is_none());
    // A person's actor token on an ember's MCP session is refused too.
    let sid = n.mcp_session("navi").await;
    let (status, _, body) =
        n.rpc(Some("assist"), Some(&sid), json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "not an ember session");
    // No actor token at all, or one kagent doesn't know.
    assert_eq!(n.rpc(None, None, init.clone()).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(n.rpc(Some("nobody"), None, init).await.0, StatusCode::UNAUTHORIZED);
    assert!(n.graph.calls().is_empty());
    assert!(n.navi_tokens().is_empty(), "no Navi token was even fetched");
}

#[tokio::test]
async fn tool_without_request_is_refused() {
    let n = navi_lab().await;
    // `navi-mail` is Navi's session too, but no request was recorded for it.
    n.lab.broker.put_request(&jamies_request("session-navi", Channel::Mail)).await.unwrap();
    for (tool, args) in [
        ("navi_read_request", json!({})),
        ("navi_free_busy", json!({"start": "2026-12-24T09:00:00Z", "end": "2026-12-24T17:00:00Z"})),
        ("navi_hold", json!({"start": "2026-12-24T12:00:00Z", "end": "2026-12-24T13:00:00Z", "title": "x"})),
        ("navi_draft_reply", json!({"text": "hi"})),
        ("navi_ask_sponsor", json!({"summary": "x"})),
    ] {
        let e = n.tool("navi-mail", tool, args).await.unwrap_err();
        assert_eq!(e, "no request for this session", "{tool}");
    }
    assert!(n.graph.calls().is_empty());
}

#[tokio::test]
async fn read_request_escapes_hidden_characters() {
    let n = navi_lab().await.with_request(Channel::Mail).await;
    n.graph.answer(
        "GET",
        "/v1.0/me/messages",
        200,
        json!({"value": [
            {"id": "msg-0", "receivedDateTime": "2026-12-22T09:00:00Z", "from": {"emailAddress": {"address": SPONSOR_UPN}}, "bodyPreview": "earlier\u{202E}note"},
            {"id": "msg-1", "receivedDateTime": "2026-12-23T10:00:00Z", "from": {"emailAddress": {"address": JAMIE_UPN}}, "bodyPreview": "Lunch Thursday?"},
        ]}),
    );
    let v = n.tool("navi", "navi_read_request", json!({})).await.unwrap();
    assert_eq!(v["sender"], JAMIE_UPN);
    assert_eq!(v["subject"], "Lunch?");
    let body = v["body"].as_str().unwrap();
    assert!(body.contains("pat@insightfullens.com⟨U+200B⟩"), "{body}");
    assert!(!body.contains('\u{200B}'));
    assert_eq!(v["history"][0]["text"], "earlier⟨U+202E⟩note");
    assert_eq!(v["history"][1]["from"], JAMIE_UPN);
    // The thread is the request's own conversation.
    let list = n.graph_calls("GET", "/v1.0/me/messages");
    assert!(list[0].query.contains("conversationId eq 'conv-1'"), "{}", list[0].query);
}

#[tokio::test]
async fn free_busy_ignores_names_in_text() {
    testutil::log_lines();
    let n = navi_lab().await.with_request(Channel::Mail).await;
    n.graph.answer(
        "POST",
        "/v1.0/me/calendar/getSchedule",
        200,
        json!({"value": [
            {"scheduleId": SPONSOR_UPN, "availabilityView": "0020", "scheduleItems": [{"status": "busy", "subject": "Secret 1:1", "start": {"dateTime": "2026-12-24T10:00:00", "timeZone": "UTC"}, "end": {"dateTime": "2026-12-24T11:00:00", "timeZone": "UTC"}}]},
            {"scheduleId": JAMIE_UPN, "availabilityView": "0000", "scheduleItems": []},
        ]}),
    );
    let body = n.tool("navi", "navi_read_request", json!({})).await.unwrap();
    assert!(body["body"].as_str().unwrap().contains("pat@insightfullens.com"));
    let v = n
        .tool("navi", "navi_free_busy", json!({"start": "2026-12-24T09:00:00Z", "end": "2026-12-24T17:00:00Z"}))
        .await
        .unwrap();
    let calls = n.graph_calls("POST", "/v1.0/me/calendar/getSchedule");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body["schedules"], json!([SPONSOR_UPN, JAMIE_UPN]));
    assert!(n.navi_tokens().contains(&calls[0].bearer), "Graph is called with Navi's own token");
    // Busy times only: no subjects.
    assert!(!v.to_string().contains("Secret 1:1"), "{v}");
    assert_eq!(v["schedules"][0]["busy"][0]["status"], "busy");
    // A name can't be passed in either.
    let e = n
        .tool(
            "navi",
            "navi_free_busy",
            json!({"start": "2026-12-24T09:00:00Z", "end": "2026-12-24T17:00:00Z", "schedules": ["pat@insightfullens.com"]}),
        )
        .await
        .unwrap_err();
    assert!(e.contains("schedules"), "{e}");
    assert_eq!(n.graph_calls("POST", "/v1.0/me/calendar/getSchedule").len(), 1);
    assert!(!n.graph.calls().iter().any(|c| c.body.to_string().contains("pat@")));
    // Neither the mail's text nor the busy times reach the log (rmcp's payload traces included).
    let lines = testutil::log_lines();
    assert!(lines.iter().any(|l| l.contains("audit ember=navi session=session-navi tool=navi_free_busy")));
    assert!(!lines.iter().any(|l| l.contains("pat@insightfullens.com") || l.contains("Secret 1:1")), "text was logged");
}

#[tokio::test]
async fn free_busy_range_capped() {
    let n = navi_lab().await.with_request(Channel::Mail).await;
    let e = n
        .tool("navi", "navi_free_busy", json!({"start": "2026-12-24T00:00:00Z", "end": "2027-01-08T00:00:00Z"}))
        .await
        .unwrap_err();
    assert!(e.contains("14 days"), "{e}");
    for (start, end) in [("2026-12-24T10:00:00Z", "2026-12-24T09:00:00Z"), ("tomorrow", "2026-12-24T09:00:00Z")] {
        assert!(n.tool("navi", "navi_free_busy", json!({"start": start, "end": end})).await.is_err());
    }
    assert!(n.graph.calls().is_empty());
    n.tool("navi", "navi_free_busy", json!({"start": "2026-12-24T00:00:00Z", "end": "2027-01-07T00:00:00Z"}))
        .await
        .unwrap();
}

#[tokio::test]
async fn hold_goes_on_sponsor_calendar_tentative() {
    testutil::log_lines();
    let n = navi_lab().await.with_request(Channel::Mail).await;
    let v = n
        .tool(
            "navi",
            "navi_hold",
            json!({"start": "2026-12-24T12:00:00Z", "end": "2026-12-24T13:00:00Z", "title": "Lunch\u{200B} with Jamie"}),
        )
        .await
        .unwrap();
    let calls = n.graph_calls("POST", NAVI_HOLD_EVENTS);
    assert_eq!(calls.len(), 1, "{:?}", n.graph.calls());
    let e = &calls[0].body;
    assert_eq!(e["showAs"], "tentative");
    assert_eq!(e["isReminderOn"], false);
    assert_eq!(e["categories"], json!(["Navi hold"]));
    assert!(e.get("attendees").is_none(), "{e}");
    assert_eq!(e["subject"], "Lunch⟨U+200B⟩ with Jamie");
    assert_eq!(e["start"], json!({"dateTime": "2026-12-24T12:00:00", "timeZone": "UTC"}));
    assert!(n.navi_tokens().contains(&calls[0].bearer));
    // The hold is on the request's open card, made just now.
    let card = n.card().await;
    let made =
        card.created.as_deref().map(|t| time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339));
    assert!(matches!(made, Some(Ok(_))), "{:?}", card.created);
    assert_eq!(card.hold_event_id.as_deref(), Some("events-0"));
    let times = card.hold.clone().map(|h| (h.start, h.end));
    assert_eq!(times, Some(("2026-12-24T12:00:00Z".into(), "2026-12-24T13:00:00Z".into())));
    assert_eq!((card.state, card.summary.as_str(), card.ember.as_str()), (CardState::Open, "", "navi"));
    assert_eq!(card.sponsor_oid, SPONSOR_OID);
    assert_eq!(v["held"], true);
    // A second hold for the same request is refused (one hold per card).
    let again = json!({"start": "2026-12-24T14:00:00Z", "end": "2026-12-24T15:00:00Z", "title": "x"});
    assert!(n.tool("navi", "navi_hold", again).await.unwrap_err().contains("already"));
    // One audit line per call; no token in the log or the results.
    let lines = testutil::log_lines();
    assert!(
        lines.iter().any(|l| l.contains("audit ember=navi session=session-navi tool=navi_hold decision=ok")),
        "{lines:?}"
    );
    assert!(!lines.iter().any(|l| l.contains("Lunch") && l.contains("audit ember=")), "arguments in the audit");
    let secrets = n.lab.entra.secrets.lock().unwrap().clone();
    for s in &secrets {
        assert!(!lines.iter().any(|l| l.contains(s.as_str())), "a token reached the log");
        assert!(!v.to_string().contains(s.as_str()));
    }
}

#[tokio::test]
async fn draft_reply_writes_no_mailbox() {
    let n = navi_lab().await.with_request(Channel::Mail).await;
    let v = n.tool("navi", "navi_draft_reply", json!({"text": "Thursday 12:00 works.\u{202E}"})).await.unwrap();
    assert_eq!(v["drafted"], true);
    // Navi writes to no mailbox: the draft is only text on the card.
    assert!(n.graph.calls().is_empty(), "{:?}", n.graph.calls());
    assert_eq!(n.card().await.draft, Some(Draft::Mail { text: "Thursday 12:00 works.⟨U+202E⟩".into() }));
    // A second draft replaces the text.
    n.tool("navi", "navi_draft_reply", json!({"text": "Thursday 12:30?"})).await.unwrap();
    assert!(n.graph.calls().is_empty(), "{:?}", n.graph.calls());
    assert_eq!(n.card().await.draft, Some(Draft::Mail { text: "Thursday 12:30?".into() }));
    // In a chat, the same.
    let c = navi_lab().await.with_request(Channel::Chat).await;
    c.tool("navi", "navi_draft_reply", json!({"text": "Sure, 12:00."})).await.unwrap();
    assert!(c.graph.calls().is_empty(), "{:?}", c.graph.calls());
    assert_eq!(c.card().await.draft, Some(Draft::Chat { text: "Sure, 12:00.".into() }));
}

#[tokio::test]
async fn read_request_reads_from_its_source() {
    // Sam's mailbox is shared only as its Inbox folder: everything there is read under it.
    let sam = format!("/v1.0/users/{SPONSOR_UPN}/mailFolders/inbox");
    for (source, mailbox) in [(Source::NaviMail, "/v1.0/me".to_string()), (Source::SponsorInbox, sam)] {
        let n = navi_lab().await;
        let mut r = jamies_request("session-navi", Channel::Mail);
        r.source = source;
        n.lab.broker.put_request(&r).await.unwrap();
        let message = format!("{mailbox}/messages/msg-1");
        let body = json!({"body": {"contentType": "text", "content": "Lunch Thursday, from this mailbox."}});
        n.graph.answer("GET", &message, 200, body);
        let v = n.tool("navi", "navi_read_request", json!({})).await.unwrap();
        assert_eq!(v["body"], "Lunch Thursday, from this mailbox.", "{source:?}");
        let got = n.graph_calls("GET", &message);
        assert_eq!(got.len(), 1, "{source:?}: {:?}", n.graph.calls());
        assert!(n.navi_tokens().contains(&got[0].bearer), "{source:?}: not Navi's token");
        // The thread comes from the same mailbox, and nothing else is read.
        let list = n.graph_calls("GET", &format!("{mailbox}/messages"));
        assert_eq!(list.len(), 1, "{source:?}: {:?}", n.graph.calls());
        assert!(list[0].query.contains("conversationId eq 'conv-1'"), "{}", list[0].query);
        assert!(n.navi_tokens().contains(&list[0].bearer));
        assert_eq!(n.graph.calls().len(), 2, "{source:?}: {:?}", n.graph.calls());
    }
}

/// The thread's history is best-effort: Graph refusing the list (403) still gives the body.
#[tokio::test]
async fn sponsor_history_is_best_effort() {
    let n = navi_lab().await;
    let mut r = jamies_request("session-navi", Channel::Mail);
    r.source = Source::SponsorInbox;
    n.lab.broker.put_request(&r).await.unwrap();
    let inbox = format!("/v1.0/users/{SPONSOR_UPN}/mailFolders/inbox/messages");
    let body = json!({"body": {"contentType": "text", "content": "Lunch Thursday?"}});
    n.graph.answer("GET", &format!("{inbox}/msg-1"), 200, body);
    n.graph.answer("GET", &inbox, 403, json!({"error": {"code": "ErrorAccessDenied", "message": "Access is denied."}}));
    let v = n.tool("navi", "navi_read_request", json!({})).await.unwrap();
    assert_eq!(v["body"], "Lunch Thursday?");
    assert_eq!(n.graph_calls("GET", &inbox).len(), 1, "{:?}", n.graph.calls());
    // Nothing read outside the Inbox folder.
    let outside: Vec<_> = n
        .graph
        .calls()
        .into_iter()
        .filter(|c| c.path.starts_with(&format!("/v1.0/users/{SPONSOR_UPN}/")) && !c.path.starts_with(&inbox))
        .collect();
    assert!(outside.is_empty(), "{outside:?}");
}

#[tokio::test]
async fn ask_sponsor_posts_only_to_sponsor_chat() {
    let n = navi_lab().await.with_request(Channel::Mail).await;
    let member = |oid: &str| json!({"@odata.type": "#microsoft.graph.aadUserConversationMember", "userId": oid});
    // Navi's 1:1 with Jamie, and a group chat with Sam in it: neither is Sam's 1:1.
    n.graph.answer(
        "GET",
        "/v1.0/me/chats",
        200,
        json!({"value": [
            {"id": "chat-jamie", "chatType": "oneOnOne", "members": [member(NAVI_OID), member(JAMIE_OID)]},
            {"id": "chat-group", "chatType": "group", "members": [member(NAVI_OID), member(SPONSOR_OID), member(JAMIE_OID)]},
        ]}),
    );
    n.tool("navi", "navi_ask_sponsor", json!({"summary": "Jamie wants lunch Thursday\u{2066}; held 12-1."}))
        .await
        .unwrap();
    let created = n.graph_calls("POST", "/v1.0/chats");
    assert_eq!(created.len(), 1, "{:?}", n.graph.calls());
    assert_eq!(created[0].body["chatType"], "oneOnOne");
    let members: Vec<String> = created[0].body["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["user@odata.bind"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        members,
        [NAVI_OID, SPONSOR_OID].map(|o| format!("https://graph.microsoft.com/v1.0/users('{o}')")).to_vec()
    );
    let posted = n.graph_calls("POST", "/v1.0/chats/chats-0/messages");
    assert_eq!(posted.len(), 1, "{:?}", n.graph.calls());
    assert_eq!(
        posted[0].body["body"],
        json!({"contentType": "text", "content": "Jamie wants lunch Thursday⟨U+2066⟩; held 12-1.\n\nOpen Botabot to approve."})
    );
    let messages: Vec<_> =
        n.graph.calls().into_iter().filter(|c| c.path.ends_with("/messages") && c.method == "POST").collect();
    assert_eq!(messages.len(), 1, "posted nowhere else");
    assert_eq!(n.card().await.summary, "Jamie wants lunch Thursday⟨U+2066⟩; held 12-1.");
    // With a 1:1 with Sam already there, it posts there and creates none.
    let n = navi_lab().await.with_request(Channel::Mail).await;
    n.graph.answer(
        "GET",
        "/v1.0/me/chats",
        200,
        json!({"value": [{"id": "chat-sam", "chatType": "oneOnOne", "members": [member(SPONSOR_OID), member(NAVI_OID)]}]}),
    );
    n.tool("navi", "navi_ask_sponsor", json!({"summary": "Lunch?"})).await.unwrap();
    assert!(n.graph_calls("POST", "/v1.0/chats").is_empty());
    assert_eq!(n.graph_calls("POST", "/v1.0/chats/chat-sam/messages").len(), 1);
    let listed = n.graph_calls("GET", "/v1.0/me/chats");
    assert!(listed[0].query.contains("chatType eq 'oneOnOne'") && listed[0].query.contains("$expand=members"));
}

#[tokio::test]
async fn cards_survive_a_restart() {
    let lab = ember_lab().await;
    let (api, objects, _) = crate::store::tests::fake_api().await;
    let token_file = std::env::temp_dir().join(format!("ms-broker-cards-{}", std::process::id()));
    std::fs::write(&token_file, "kube-sa").unwrap();
    let broker = || {
        Broker::new(
            lab.broker.config().clone(),
            Identity::new(&lab.kagent, &lab.sa_file, ISSUER),
            EntraVerifier::new(ISSUER, &format!("{}/keys", lab.entra_url)),
            crate::KubeStore::new(&api, "mail", token_file.to_str().unwrap(), None).unwrap(),
        )
        .unwrap()
    };
    let first = broker();
    first.put_request(&jamies_request("session-navi", Channel::Mail)).await.unwrap();
    let card = Card {
        id: "card-1".into(),
        ember: "navi".into(),
        sponsor_oid: SPONSOR_OID.into(),
        request_id: "req-1".into(),
        summary: "Lunch Thursday".into(),
        hold_event_id: Some("evt-1".into()),
        hold: Some(crate::ember_store::HoldTimes {
            start: "2026-12-24T12:00:00Z".into(),
            end: "2026-12-24T13:00:00Z".into(),
        }),
        draft: Some(Draft::Mail { text: "Thursday works.".into() }),
        state: CardState::Open,
        asked: true,
        thread: "conv-1".into(),
        created: None,
    };
    first.put_card(&card).await.unwrap();
    drop(first);
    let second = broker();
    assert_eq!(second.pending_cards(SPONSOR_OID).await.unwrap(), vec![card.clone()]);
    assert!(second.pending_cards(JAMIE_OID).await.unwrap().is_empty());
    assert_eq!(second.request_for_session("session-navi").await.unwrap().unwrap().id, "req-1");
    assert!(second.request_for_session("session-other").await.unwrap().is_none());
    // Settled cards aren't pending.
    second.put_card(&Card { state: CardState::Approved, ..card }).await.unwrap();
    assert!(second.pending_cards(SPONSOR_OID).await.unwrap().is_empty());
    // `ember-rec-<hash>`, labelled by kind: the request and card (mail text) as Secrets, the
    // session's index as a ConfigMap; nothing token-like.
    let objects = objects.lock().unwrap();
    let names: Vec<&String> = objects.keys().collect();
    assert!(names.iter().all(|n| n.starts_with("configmaps/ember-rec-") || n.starts_with("ember-rec-")), "{names:?}");
    let kinds = |secret: bool| -> HashSet<&str> {
        objects
            .iter()
            .filter(|(n, _)| n.starts_with("configmaps/") != secret)
            .map(|(_, o)| o["metadata"]["labels"]["botabot.dev/ember-rec"].as_str().unwrap())
            .collect()
    };
    assert_eq!(kinds(true), HashSet::from(["request", "card"]));
    assert_eq!(kinds(false), HashSet::from(["session"]));
    // (A Secret's data is base64 JSON, which starts `eyJ` too: decoded, nothing token-like.)
    let decoded = |o: &Value| -> String {
        let data = o["data"].as_object().unwrap();
        data.values()
            .map(|v| {
                let v = v.as_str().unwrap();
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, v)
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_else(|| v.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let all = objects.values().map(decoded).collect::<Vec<_>>().join("\n");
    assert!(!all.contains("kube-sa") && !all.contains("eyJ"), "{all}");
}

/// Records that can hold mail text (shown blocks, cards, requests, messages) are Secrets, not
/// ConfigMaps (which the built-in `view` role reads); the rest stay ConfigMaps. Both round-trip.
#[tokio::test]
async fn records_with_mail_text_are_secrets() {
    let (api, objects, _) = crate::store::tests::fake_api().await;
    let token_file = std::env::temp_dir().join(format!("ms-broker-recs-{}", std::process::id()));
    std::fs::write(&token_file, "kube-sa").unwrap();
    let s = crate::KubeStore::new(&api, "mail", token_file.to_str().unwrap(), None).unwrap();
    let text = json!({"id": "x-1", "text": "Lunch Thursday? Dana"});
    for kind in ["shown", "card", "request", "message", "woke", "source", "thread", "session"] {
        s.put_record(kind, "x-1", &text).await.unwrap();
        s.put_record(kind, "x-1", &text).await.unwrap(); // replaced, not added
        assert_eq!(s.get_record(kind, "x-1").await.unwrap(), Some(text.clone()), "{kind}");
        assert_eq!(s.records(kind).await.unwrap(), vec![text.clone()], "{kind}");
        assert_eq!(s.entries(kind).await.unwrap(), vec![("x-1".to_string(), text.clone())], "{kind}");
        let name = crate::store::ember_rec_name(kind, "x-1");
        let secret = matches!(kind, "shown" | "card" | "request" | "message");
        {
            let objects = objects.lock().unwrap();
            let (as_secret, as_cm) = (objects.get(&name), objects.get(&format!("configmaps/{name}")));
            assert_eq!((as_secret.is_some(), as_cm.is_some()), (secret, !secret), "{kind}");
            if let Some(o) = as_secret {
                assert_eq!(o["type"], "Opaque");
                assert!(!o.to_string().contains("Lunch Thursday"), "{kind}: the text isn't base64 in data");
            }
        }
        s.delete_record(kind, "x-1").await.unwrap();
        assert_eq!(s.get_record(kind, "x-1").await.unwrap(), None, "{kind}");
        assert!(objects.lock().unwrap().is_empty(), "{kind}");
    }
    // The name's hash keeps kind and id apart.
    assert_ne!(crate::store::ember_rec_name("card", "s-1"), crate::store::ember_rec_name("cards", "-1"));
}

/// RFC 3339 for `days` ago from `now`.
fn days_ago(now: time::OffsetDateTime, days: i64) -> String {
    (now - time::Duration::days(days)).format(&time::format_description::well_known::Rfc3339).unwrap()
}

/// The sweep drops a shown block whose asking session is gone, or that is older than 30 days, and
/// keeps its session's index in step.
#[tokio::test]
async fn sweep_drops_old_blocks() {
    let lab = lab().await;
    let b = &lab.broker;
    let now = time::OffsetDateTime::now_utc();
    let block = |id: &str, session: &str, caller: Option<&str>, days: i64| {
        json!({"id": id, "session": session, "owner_oid": "oid-a", "agent": "kagent/mail", "caller": caller,
               "text": "Two mails from Dana", "created": days_ago(now, days)})
    };
    let blocks = [
        ("b-live", "session-assist", Some("kagent/assistant"), 1),
        ("b-old", "session-assist", Some("kagent/assistant"), 31),
        ("b-gone", "session-gone", Some("kagent/assistant"), 1),
        ("b-nocaller", "session-elsewhere", None, 1),
    ];
    for (id, session, caller, days) in blocks {
        b.store().put_record("shown", id, &block(id, session, caller, days)).await.unwrap();
    }
    b.store().put_record("shown-session", "session-assist", &json!({"ids": ["b-old", "b-live"]})).await.unwrap();
    b.store().put_record("shown-session", "session-gone", &json!({"ids": ["b-gone"]})).await.unwrap();
    b.store().put_record("shown-session", "session-elsewhere", &json!({"ids": ["b-nocaller"]})).await.unwrap();
    let removed = crate::ember_store::sweep_at(b, now).await.unwrap();
    assert_eq!(removed, 2);
    let mut left: Vec<String> = b.store().entries("shown").await.unwrap().into_iter().map(|(id, _)| id).collect();
    left.sort();
    assert_eq!(left, ["b-live", "b-nocaller"]);
    assert_eq!(
        b.store().get_record("shown-session", "session-assist").await.unwrap(),
        Some(json!({"ids": ["b-live"]}))
    );
    assert_eq!(b.store().get_record("shown-session", "session-gone").await.unwrap(), None);
    // Again: nothing more.
    assert_eq!(crate::ember_store::sweep_at(b, now).await.unwrap(), 0);
}

/// Open and Sending cards (and their requests) stay however old; settled cards, unreferenced
/// requests, woke and message records go after 30 days. A record with no time is stamped now and
/// kept.
#[tokio::test]
async fn sweep_keeps_open_cards() {
    let n = navi_lab().await;
    let b = &n.lab.broker;
    let now = time::OffsetDateTime::now_utc();
    let card = |id: &str, request: &str, state: CardState, days: i64| Card {
        id: id.into(),
        ember: "navi".into(),
        sponsor_oid: SPONSOR_OID.into(),
        request_id: request.into(),
        summary: "Lunch".into(),
        hold_event_id: None,
        hold: None,
        draft: Some(Draft::Mail { text: "Thursday works.".into() }),
        state,
        asked: true,
        thread: format!("conv-{id}"),
        created: Some(days_ago(now, days)),
    };
    let request = |id: &str, days: i64| crate::ember_store::Request {
        id: id.into(),
        received: days_ago(now, days),
        ..jamies_request("session-navi", Channel::Mail)
    };
    for (c, r) in [
        (card("c-open", "r-open", CardState::Open, 40), request("r-open", 40)),
        (card("c-sending", "r-sending", CardState::Sending, 40), request("r-sending", 40)),
        (card("c-approved-old", "r-approved-old", CardState::Approved, 40), request("r-approved-old", 40)),
        (card("c-declined-new", "r-declined-new", CardState::Declined, 2), request("r-declined-new", 2)),
    ] {
        b.put_request(&r).await.unwrap();
        b.put_card(&c).await.unwrap();
    }
    let mut undated = card("c-undated", "r-open", CardState::Dismissed, 0);
    undated.created = None;
    b.put_card(&undated).await.unwrap();
    b.store().put_record("woke", "e-old", &json!({"session": "s", "at": days_ago(now, 31)})).await.unwrap();
    b.store().put_record("woke", "e-new", &json!({"session": "s", "at": days_ago(now, 1)})).await.unwrap();
    b.store().put_record("woke", "e-undated", &json!({"session": "s"})).await.unwrap();
    b.store()
        .put_record("message", "navi:<old@x>", &json!({"request": "r-approved-old", "at": days_ago(now, 31)}))
        .await
        .unwrap();
    b.store()
        .put_record("message", "navi:<new@x>", &json!({"request": "r-open", "at": days_ago(now, 1)}))
        .await
        .unwrap();

    crate::ember_store::sweep_at(b, now).await.unwrap();
    let ids = |kind: &'static str| async move {
        let mut v: Vec<String> = b.store().entries(kind).await.unwrap().into_iter().map(|(id, _)| id).collect();
        v.sort();
        v
    };
    assert_eq!(ids("card").await, ["c-declined-new", "c-open", "c-sending", "c-undated"]);
    assert_eq!(ids("request").await, ["r-declined-new", "r-open", "r-sending"]);
    assert_eq!(ids("woke").await, ["e-new", "e-undated"]);
    assert_eq!(ids("message").await, ["navi:<new@x>"]);
    // The undated ones now carry when the sweep first saw them.
    let woke = b.store().get_record("woke", "e-undated").await.unwrap().unwrap();
    assert!(woke["at"].is_string(), "{woke}");
    assert_eq!(woke["session"], "s");
    let c = b.store().get_record("card", "c-undated").await.unwrap().unwrap();
    assert!(c["at"].is_string(), "{c}");
    assert!(b.card("c-undated").await.unwrap().is_some(), "still reads as a card");
    // 31 days on, the undated settled card and woke go too; the Open card stays.
    let later = now + time::Duration::days(31);
    crate::ember_store::sweep_at(b, later).await.unwrap();
    assert_eq!(ids("card").await, ["c-open", "c-sending"]);
    assert_eq!(ids("woke").await, Vec::<String>::new());
    assert_eq!(ids("request").await, ["r-open", "r-sending"]);
}

#[tokio::test]
async fn ask_sponsor_messages_once_per_card() {
    let n = navi_lab().await.with_request(Channel::Mail).await;
    let first = n.tool("navi", "navi_ask_sponsor", json!({"summary": "Lunch Thursday?"})).await.unwrap();
    assert_eq!(first["messaged"], true);
    for i in 0..3 {
        let again = n.tool("navi", "navi_ask_sponsor", json!({"summary": format!("Lunch, take {i}")})).await.unwrap();
        assert_eq!(again["messaged"], false, "{again}");
        assert!(again["note"].as_str().unwrap().contains("no new message"), "{again}");
    }
    let posts: Vec<_> =
        n.graph.calls().into_iter().filter(|c| c.method == "POST" && c.path.ends_with("/messages")).collect();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(n.graph_calls("POST", "/v1.0/chats").len(), 1);
    let card = n.card().await;
    assert_eq!(card.summary, "Lunch, take 2");
    assert!(card.asked);
}

#[tokio::test]
async fn read_request_normalizes_line_ends() {
    let n = navi_lab().await.with_request(Channel::Mail).await;
    n.graph.answer(
        "GET",
        "/v1.0/me/messages/msg-1",
        200,
        json!({"id": "msg-1", "body": {"contentType": "text", "content": "Hi Navi,\r\nLunch Thursday?\rThanks\r\n"}}),
    );
    n.graph.answer(
        "GET",
        "/v1.0/me/messages",
        200,
        json!({"value": [{"id": "msg-1", "receivedDateTime": "2026-12-23T10:00:00Z", "from": {"emailAddress": {"address": JAMIE_UPN}}, "bodyPreview": "Hi Navi,\r\nLunch"}]}),
    );
    let v = n.tool("navi", "navi_read_request", json!({})).await.unwrap();
    assert_eq!(v["body"], "Hi Navi,\nLunch Thursday?\nThanks\n");
    assert_eq!(v["history"][0]["text"], "Hi Navi,\nLunch");
    assert!(!v.to_string().contains("U+000D"), "{v}");
}

// ---- Task 7: the Graph source, and the wake ----

use crate::ember_source;
use crate::testutil::{FakeGateway, FakeIngest};

const DELTA: &str = "/v1.0/me/mailFolders/inbox/messages/delta";
const CHATS: &str = "/v1.0/me/chats";
const SPONSOR_DELTA: &str = "/v1.0/users/sam@insightfullens.com/mailFolders/inbox/messages/delta";

/// Navi's lab with a fake event broker ingest and a fake kagent gateway (handing out
/// `session-navi`, then `session-navi-2`, ...).
struct SourceLab {
    n: NaviLab,
    ingest: Arc<FakeIngest>,
    gateway: Arc<FakeGateway>,
    /// ms-broker's wake listener: `<base>/ember/wake`.
    wake_url: String,
}

async fn source_lab_reg(reg: Value) -> SourceLab {
    let (ingest_url, ingest) = testutil::fake_ingest().await;
    let (gateway_url, gateway) = testutil::fake_gateway(&["session-navi", "session-navi-2", "session-navi-3"]).await;
    let n = navi_lab_reg(reg, |c| {
        c.ingest_url = ingest_url;
        c.kagent_gateway_url = gateway_url;
    })
    .await;
    let wake = ember_source::ember_wake_router(n.lab.broker.clone());
    let wake_url = format!("{}/ember/wake", testutil::spawn(wake).await);
    let l = SourceLab { n, ingest, gateway, wake_url };
    // Sam's Inbox is quiet unless a test says otherwise.
    l.n.graph.answer("GET", SPONSOR_DELTA, 200, l.sponsor_page(vec![], "s0"));
    l
}

async fn source_lab() -> SourceLab {
    source_lab_reg(navi_json()).await
}

/// Now, as Graph writes it: in the source's window.
fn recent() -> String {
    time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339).unwrap()
}

fn mail_from(address: &str, id: &str, conversation: &str) -> Value {
    json!({
        "id": id, "subject": "Lunch?", "conversationId": conversation, "receivedDateTime": recent(),
        "from": {"emailAddress": {"name": "Someone", "address": address}},
        "internetMessageId": format!("<{id}@insightfullens.com>"),
    })
}

impl SourceLab {
    /// Exchange's header on mail `id`: `AuthAs: <auth_as>`.
    fn auth_as(&self, id: &str, auth_as: &str) {
        let headers = json!({"internetMessageHeaders": [
            {"name": "Received", "value": "from x"},
            {"name": "X-MS-Exchange-Organization-AuthAs", "value": auth_as}]});
        self.n.graph.answer("GET", &format!("/v1.0/me/messages/{id}"), 200, headers);
    }

    /// Exchange's header on mail `id` in Sam's Inbox.
    fn sponsor_auth_as(&self, id: &str, auth_as: &str) {
        let headers = json!({"internetMessageHeaders": [
            {"name": "X-MS-Exchange-Organization-AuthAs", "value": auth_as}]});
        self.n.graph.answer(
            "GET",
            &format!("/v1.0/users/sam@insightfullens.com/mailFolders/inbox/messages/{id}"),
            200,
            headers,
        );
    }

    fn sponsor_page(&self, msgs: Vec<Value>, token: &str) -> Value {
        json!({"value": msgs, "@odata.deltaLink": format!("{}{SPONSOR_DELTA}?$deltatoken={token}", self.n.graph_url)})
    }

    fn navi(&self) -> crate::Ember {
        self.n.lab.broker.config().embers.get("navi").unwrap().clone()
    }

    async fn poll(&self) -> usize {
        ember_source::poll(&self.n.lab.broker, &self.navi()).await.unwrap()
    }

    fn delta_page(&self, msgs: Vec<Value>, token: &str) -> Value {
        json!({"value": msgs, "@odata.deltaLink": format!("{}{DELTA}?$deltatoken={token}", self.n.graph_url)})
    }

    fn ids(&self) -> Vec<String> {
        self.ingest.events().iter().map(|e| e["id"].as_str().unwrap().to_string()).collect()
    }

    async fn wake(&self, body: Value) -> (u16, Value) {
        let r = reqwest::Client::new().post(&self.wake_url).json(&body).send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    async fn wake_mail(&self, id: &str, conversation: &str) -> u16 {
        let e = events::m365::mail_event("navi", &mail_from(JAMIE_UPN, id, conversation));
        self.wake(json!({"ember": "navi", "event": e})).await.0
    }
}

#[tokio::test]
async fn source_drops_messages_from_the_ember() {
    let l = source_lab().await;
    // Navi's own mail (Sam's approved reply, sent as navi@, in any case), and Jamie's.
    let page = l.delta_page(
        vec![mail_from("Navi@InsightfulLens.com", "m-navi", "conv-1"), mail_from(JAMIE_UPN, "m-jamie", "conv-1")],
        "t1",
    );
    l.n.graph.answer("GET", DELTA, 200, page);
    l.auth_as("m-navi", "Internal");
    l.auth_as("m-jamie", "Internal");
    // Navi's own chat message is the last in its chat.
    l.n.graph.answer(
        "GET",
        CHATS,
        200,
        json!({"value": [{"id": "chat-1", "lastMessagePreview": {"id": "100", "createdDateTime": recent(),
            "messageType": "message", "from": {"user": {"id": NAVI_OID}}}}]}),
    );
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.ids(), ["m365:navi:m-jamie"]);
    let e = &l.ingest.events()[0];
    assert_eq!(e["type"], "dev.botabot.m365.mail.received");
    assert_eq!(e["subject"], "navi");
    assert_eq!(e["data"]["ids"]["thread"], "conv-1");
    // Navi's token went to Graph and nowhere else: not to the ingest.
    let tokens = l.n.navi_tokens();
    assert!(!tokens.is_empty());
    assert!(l.n.graph.calls().iter().all(|c| tokens.contains(&c.bearer)));
    let posted = serde_json::to_string(&l.ingest.events()).unwrap();
    assert!(tokens.iter().all(|t| !posted.contains(t.as_str())));
    let delta = &l.n.graph_calls("GET", DELTA)[0];
    assert!(
        delta.query.contains("$select=id,from,subject,conversationId,receivedDateTime,internetMessageId"),
        "{}",
        delta.query
    );
    let chats = &l.n.graph_calls("GET", CHATS)[0];
    assert!(
        chats.query.contains("$expand=lastMessagePreview")
            && chats.query.contains("$orderby=lastMessagePreview/createdDateTime desc"),
        "{}",
        chats.query
    );
}

#[tokio::test]
async fn source_drops_outside_senders() {
    let l = source_lab().await;
    let page = l.delta_page(
        vec![
            mail_from("eve@evil.example", "m-1", "conv-1"),
            mail_from("jamie@insightfullens.com.evil.example", "m-2", "conv-2"),
            mail_from("", "m-3", "conv-3"),
            json!({"id": "m-4", "@removed": {"reason": "deleted"}}),
        ],
        "t1",
    );
    l.n.graph.answer("GET", DELTA, 200, page);
    for id in ["m-1", "m-2", "m-3"] {
        l.auth_as(id, "Internal");
    }
    // A guest in a chat: their UPN is in the tenant's domain, but they are a guest.
    l.n.graph.answer(
        "GET",
        CHATS,
        200,
        json!({"value": [
            {"id": "chat-guest", "lastMessagePreview": {"id": "200", "createdDateTime": recent(), "from": {"user": {"id": "oid-guest"}}}},
            {"id": "chat-app", "lastMessagePreview": {"id": "201", "createdDateTime": recent(), "from": {"application": {"id": "app"}}}},
        ]}),
    );
    l.n.graph.answer(
        "GET",
        "/v1.0/users/oid-guest",
        200,
        json!({"userPrincipalName": "eve_evil.example#EXT#@insightfullens.com"}),
    );
    assert_eq!(l.poll().await, 0);
    assert!(l.ingest.events().is_empty(), "{:?}", l.ingest.events());
}

#[tokio::test]
async fn source_posts_a_chat_message_once() {
    let l = source_lab().await;
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![], "t1"));
    let chats = |id: &str| {
        json!({"value": [{"id": "chat-jamie", "topic": null, "lastMessagePreview": {"id": id, "createdDateTime": recent(),
            "messageType": "message", "body": {"content": "the words"}, "from": {"user": {"id": JAMIE_OID}}}}]})
    };
    l.n.graph.answer("GET", CHATS, 200, chats("300"));
    l.n.graph.answer("GET", &format!("/v1.0/users/{JAMIE_OID}"), 200, json!({"userPrincipalName": JAMIE_UPN}));
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.poll().await, 0, "the chat's mark holds it");
    l.n.graph.answer("GET", CHATS, 200, chats("301"));
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.ids(), ["m365:navi:300", "m365:navi:301"]);
    let e = &l.ingest.events()[0];
    assert_eq!(e["type"], "dev.botabot.m365.chat.message");
    assert_eq!(e["data"]["ids"]["thread"], "chat-jamie");
    assert_eq!(e["data"]["ids"]["sender_oid"], JAMIE_OID);
    assert_eq!(e["data"]["ids"]["sender_address"], JAMIE_UPN);
    assert!(!e.to_string().contains("the words"), "{e}");
}

#[tokio::test]
async fn source_skips_what_came_before_it() {
    let l = source_lab().await;
    let mut old = mail_from(JAMIE_UPN, "m-old", "conv-1");
    old["receivedDateTime"] = json!("2026-01-01T00:00:00Z");
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![old], "t1"));
    assert_eq!(l.poll().await, 0, "the first sync's backlog wakes no one");
}

#[tokio::test]
async fn delta_token_is_persisted() {
    let l = source_lab().await;
    l.auth_as("m-1", "Internal");
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![mail_from(JAMIE_UPN, "m-1", "conv-1")], "tok-1"));
    assert_eq!(l.poll().await, 1);
    let state = l.n.lab.broker.store().get_record("source", "navi").await.unwrap().expect("the source's record");
    assert_eq!(state["mail_delta"], format!("{}{DELTA}?$deltatoken=tok-1", l.n.graph_url));
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![], "tok-2"));
    assert_eq!(l.poll().await, 0);
    let calls = l.n.graph_calls("GET", DELTA);
    assert_eq!(calls.len(), 2);
    assert!(calls[1].query.contains("$deltatoken=tok-1"), "{}", calls[1].query);
    let state = l.n.lab.broker.store().get_record("source", "navi").await.unwrap().unwrap();
    assert!(state["mail_delta"].as_str().unwrap().ends_with("tok-2"));
    // A next page is followed; a link away from Graph is not.
    l.n.graph.answer("GET", DELTA, 200, json!({"value": [], "@odata.deltaLink": "https://evil.example/v1.0/x"}));
    assert!(ember_source::poll(&l.n.lab.broker, &l.navi()).await.is_err());
    let state = l.n.lab.broker.store().get_record("source", "navi").await.unwrap().unwrap();
    assert!(state["mail_delta"].as_str().unwrap().ends_with("tok-2"));
}

#[tokio::test]
async fn source_keeps_its_place_when_ingest_is_down() {
    let l = source_lab().await;
    l.auth_as("m-1", "Internal");
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![mail_from(JAMIE_UPN, "m-1", "conv-1")], "tok-1"));
    l.ingest.down.store(true, Ordering::SeqCst);
    assert!(ember_source::poll(&l.n.lab.broker, &l.navi()).await.is_err());
    let state = l.n.lab.broker.store().get_record("source", "navi").await.unwrap().unwrap();
    assert!(state["mail_delta"].is_null(), "{state}");
    l.ingest.down.store(false, Ordering::SeqCst);
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.ids(), ["m365:navi:m-1"]);
}

#[tokio::test]
async fn wake_reuses_the_thread_session() {
    testutil::log_lines();
    let l = source_lab().await;
    assert_eq!(l.wake_mail("msg-1", "conv-1").await, 202);
    // Jamie: "actually Wednesday", in the same thread.
    assert_eq!(l.wake_mail("msg-2", "conv-1").await, 202);
    let creates = l.gateway.creates();
    assert_eq!(creates.len(), 1, "{creates:?}");
    assert_eq!(creates[0].1["agent"], json!({"namespace": "kagent", "name": "navi"}));
    // As Navi's agent user, for the Botabot server API.
    let fics = l.n.lab.entra.fics.lock().unwrap().clone();
    let (_, user, scope) = fics.get(&creates[0].0).expect("a Navi token");
    assert_eq!((user.as_str(), scope.as_str()), (NAVI_UPN, "api://botabot-server/.default"));
    let sends = l.gateway.sends();
    assert_eq!(sends.len(), 2, "{sends:?}");
    for (s, id) in sends.iter().zip(["m365:navi:msg-1", "m365:navi:msg-2"]) {
        assert_eq!(s.path, "/agents/kagent/navi");
        assert_eq!(s.bearer, creates[0].0);
        assert_eq!(s.body["method"], "SendStreamingMessage");
        let m = &s.body["params"]["message"];
        assert_eq!(m["contextId"], "session-navi");
        assert_eq!(m["parts"], json!([{"text": format!("New request {id}. Call navi_read_request.")}]));
    }
    let r = l.n.lab.broker.request_for_session("session-navi").await.unwrap().unwrap();
    assert_eq!((r.id.as_str(), r.thread.as_str(), r.message_id.as_str()), ("m365:navi:msg-2", "conv-1", "msg-2"));
    assert_eq!((r.channel, r.sender_address.as_str(), r.subject.as_str()), (Channel::Mail, JAMIE_UPN, "Lunch?"));
    // The same event again (the event broker retrying): nothing new.
    assert_eq!(l.wake_mail("msg-2", "conv-1").await, 200);
    assert_eq!(l.gateway.sends().len(), 2);
    // Another thread: its own session.
    assert_eq!(l.wake_mail("msg-3", "conv-2").await, 202);
    assert_eq!(l.gateway.creates().len(), 2);
    assert_eq!(l.gateway.sends()[2].body["params"]["message"]["contextId"], "session-navi-2");
    // The audit lines name the ember and the event: no token, no address, no subject.
    let lines: Vec<String> = testutil::log_lines()
        .into_iter()
        .filter(|l| l.contains("m365:navi:msg-") || l.contains("session-navi"))
        .collect();
    assert!(lines.iter().any(|l| l.contains("route=ember-wake") && l.contains("decision=woke")), "{lines:?}");
    let fics = l.n.lab.entra.fics.lock().unwrap().clone();
    for line in &lines {
        assert!(fics.keys().all(|t| !line.contains(t.as_str())), "{line}");
        assert!(!line.contains(JAMIE_UPN) && !line.contains("Lunch?"), "{line}");
    }
}

#[tokio::test]
async fn wake_records_where_a_request_came_from() {
    let l = source_lab().await;
    assert_eq!(l.wake_mail("msg-1", "conv-1").await, 202);
    let r = l.n.lab.broker.request("m365:navi:msg-1").await.unwrap().unwrap();
    assert_eq!(r.source, Source::NaviMail);
    assert_eq!(r.internet_message_id.as_deref(), Some("<msg-1@insightfullens.com>"));
    let chat = events::m365::chat_event(
        "navi",
        &json!({"id": "chat-jamie", "lastMessagePreview": {"id": "300", "createdDateTime": recent(), "from": {"user": {"id": JAMIE_OID}}}}),
        JAMIE_UPN,
    );
    assert_eq!(l.wake(json!({"ember": "navi", "event": chat})).await.0, 202);
    let r = l.n.lab.broker.request("m365:navi:300").await.unwrap().unwrap();
    assert_eq!((r.source, r.internet_message_id.clone()), (Source::NaviChat, None));
    // A request recorded before sources existed reads as Navi's mail.
    let mut old = serde_json::to_value(&r).unwrap();
    let old = old.as_object_mut().unwrap();
    old.remove("source");
    old.remove("internet_message_id");
    let old: crate::ember_store::Request = serde_json::from_value(Value::Object(old.clone())).unwrap();
    assert_eq!((old.source, old.internet_message_id), (Source::NaviMail, None));
    // ...and an old mail draft's `message_id` (a draft in Navi's mailbox) is dropped.
    let old: Draft = serde_json::from_value(json!({"kind": "mail", "message_id": "draft-1", "text": "Hi."})).unwrap();
    assert_eq!(old, Draft::Mail { text: "Hi.".into() });
    assert_eq!(serde_json::to_value(Source::SponsorInbox).unwrap(), "sponsor_inbox");
}

#[tokio::test]
async fn wake_failed_send_is_retried_whole() {
    let l = source_lab().await;
    l.gateway.send_status.store(502, Ordering::SeqCst);
    assert_eq!(l.wake_mail("msg-1", "conv-1").await, 502);
    l.gateway.send_status.store(0, Ordering::SeqCst);
    assert_eq!(l.wake_mail("msg-1", "conv-1").await, 202, "not taken for a duplicate");
    assert_eq!(l.gateway.creates().len(), 1, "the thread's session is kept");
    assert_eq!(l.gateway.sends().len(), 2);
}

#[tokio::test]
async fn wake_refuses_what_doesnt_add_up() {
    let mut reg = navi_json();
    reg["listens"] = json!(["mail.received"]);
    let l = source_lab_reg(reg).await;
    let mail = || events::m365::mail_event("navi", &mail_from(JAMIE_UPN, "msg-1", "conv-1"));
    let chat = events::m365::chat_event(
        "navi",
        &json!({"id": "chat-1", "lastMessagePreview": {"id": "1", "createdDateTime": recent(), "from": {"user": {"id": JAMIE_OID}}}}),
        JAMIE_UPN,
    );
    let mut other_subject = mail();
    other_subject.subject = Some("pip".into());
    let mut other_id = mail();
    other_id.id = "m365:pip:msg-1".into();
    let mut untrusted = mail();
    untrusted.botabotuntrusted = false;
    let mut outsider = mail();
    outsider.data.ids.insert("sender_address".into(), "eve@evil.example".into());
    let mut itself = mail();
    itself.data.ids.insert("sender_address".into(), NAVI_UPN.into());
    let mut no_thread = mail();
    no_thread.data.ids.remove("thread");
    let mut wrong_kind = mail();
    wrong_kind.r#type = "dev.botabot.linear.issue.created".into();
    for (why, body) in [
        ("unknown ember", json!({"ember": "pip", "event": mail()})),
        ("not listened for", json!({"ember": "navi", "event": chat})),
        ("another subject", json!({"ember": "navi", "event": other_subject})),
        ("another ember's id", json!({"ember": "navi", "event": other_id})),
        ("not untrusted", json!({"ember": "navi", "event": untrusted})),
        ("an outsider", json!({"ember": "navi", "event": outsider})),
        ("the ember itself", json!({"ember": "navi", "event": itself})),
        ("no thread", json!({"ember": "navi", "event": no_thread})),
        ("not m365", json!({"ember": "navi", "event": wrong_kind})),
        ("extra keys", json!({"ember": "navi", "event": mail(), "session": "session-x"})),
        ("not JSON", json!("nope")),
    ] {
        let (status, _) = l.wake(body).await;
        assert!((400..500).contains(&status), "{why}: {status}");
    }
    assert!(l.gateway.creates().is_empty() && l.gateway.sends().is_empty());
    assert!(l.n.lab.broker.store().records("request").await.unwrap().is_empty());
}

#[tokio::test]
async fn wake_open_card_no_second_card() {
    let l = source_lab().await;
    assert_eq!(l.wake_mail("msg-1", "conv-1").await, 202);
    // Navi's session (`session-navi`, created by its agent user) asks Sam.
    let first = l.n.tool("navi", "navi_ask_sponsor", json!({"summary": "Lunch Thursday?"})).await.unwrap();
    assert_eq!(first["messaged"], true);
    // Jamie replies in the thread: the session's request is the new one, and the card the same.
    assert_eq!(l.wake_mail("msg-2", "conv-1").await, 202);
    let again = l.n.tool("navi", "navi_ask_sponsor", json!({"summary": "Lunch Wednesday?"})).await.unwrap();
    assert_eq!(again["card"], first["card"]);
    assert_eq!(again["messaged"], false, "{again}");
    let cards = l.n.lab.broker.cards().await.unwrap();
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert_eq!(cards[0].summary, "Lunch Wednesday?");
    assert_eq!(cards[0].thread, "conv-1");
    let posts: Vec<_> =
        l.n.graph.calls().into_iter().filter(|c| c.method == "POST" && c.path.ends_with("/messages")).collect();
    assert_eq!(posts.len(), 1, "{posts:?}");
    // Another thread gets its own card.
    assert_eq!(l.wake_mail("msg-3", "conv-2").await, 202);
}

// ---- Task 7, fix round 1 ----

#[tokio::test]
async fn expired_delta_link_starts_over_and_chats_still_run() {
    let l = source_lab().await;
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![], "tok-1"));
    assert_eq!(l.poll().await, 0);
    // The stored link has expired; a chat message waits too.
    l.n.graph.answer("GET", DELTA, 410, json!({"error": {"code": "syncStateNotFound", "message": "x"}}));
    l.n.graph.answer(
        "GET",
        CHATS,
        200,
        json!({"value": [{"id": "chat-jamie", "lastMessagePreview": {"id": "500", "createdDateTime": recent(),
            "from": {"user": {"id": JAMIE_OID}}}}]}),
    );
    l.n.graph.answer("GET", &format!("/v1.0/users/{JAMIE_OID}"), 200, json!({"userPrincipalName": JAMIE_UPN}));
    // The mail error doesn't stop the chats, and is reported.
    let err = ember_source::poll(&l.n.lab.broker, &l.navi()).await.unwrap_err();
    assert!(format!("{err:#}").contains("410"), "{err:#}");
    assert_eq!(l.ids(), ["m365:navi:500"]);
    let calls = l.n.graph_calls("GET", DELTA);
    // tok-1's link, then a fresh delta (no token, with $select): the 410 on it is not a second resync.
    assert!(calls[1].query.contains("$deltatoken=tok-1"), "{}", calls[1].query);
    assert!(calls[2].query.contains("$select=") && !calls[2].query.contains("deltatoken"), "{}", calls[2].query);
    assert_eq!(calls.len(), 3);
    // Graph is back: the fresh delta goes through and its link is kept.
    l.auth_as("m-7", "Internal");
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![mail_from(JAMIE_UPN, "m-7", "conv-7")], "tok-new"));
    assert_eq!(l.poll().await, 1);
    let state = l.n.lab.broker.store().get_record("source", "navi").await.unwrap().unwrap();
    assert!(state["mail_delta"].as_str().unwrap().ends_with("tok-new"), "{state}");
}

#[tokio::test]
async fn unresolvable_chat_sender_doesnt_stop_the_others() {
    let l = source_lab().await;
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![], "t1"));
    let preview = |id: &str, oid: &str| json!({"id": id, "createdDateTime": recent(), "from": {"user": {"id": oid}}});
    l.n.graph.answer(
        "GET",
        CHATS,
        200,
        json!({"value": [
            {"id": "chat-fed", "lastMessagePreview": preview("600", "oid-federated")},
            {"id": "chat-flaky", "lastMessagePreview": preview("601", "oid-flaky")},
            {"id": "chat-jamie", "lastMessagePreview": preview("602", JAMIE_OID)},
        ]}),
    );
    l.n.graph.answer("GET", "/v1.0/users/oid-federated", 404, json!({"error": {"code": "Request_ResourceNotFound"}}));
    l.n.graph.answer("GET", "/v1.0/users/oid-flaky", 503, json!({"error": {"code": "serviceUnavailable"}}));
    l.n.graph.answer("GET", &format!("/v1.0/users/{JAMIE_OID}"), 200, json!({"userPrincipalName": JAMIE_UPN}));
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.ids(), ["m365:navi:602"]);
    let store = l.n.lab.broker.store();
    assert!(store.get_record("chat-mark", "navi:chat-fed").await.unwrap().is_some(), "a 404 is untrusted, and marked");
    assert!(store.get_record("chat-mark", "navi:chat-flaky").await.unwrap().is_none(), "a 503 waits for the next poll");
    // Next poll: the flaky lookup works and its chat posts; the federated one isn't asked again.
    l.n.graph.answer("GET", "/v1.0/users/oid-flaky", 200, json!({"userPrincipalName": "pat@insightfullens.com"}));
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.ids(), ["m365:navi:602", "m365:navi:601"]);
    assert_eq!(l.n.graph_calls("GET", "/v1.0/users/oid-federated").len(), 1);
}

#[tokio::test]
async fn source_skips_the_sponsors_chat() {
    let l = source_lab().await;
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![], "t1"));
    l.n.graph.answer(
        "GET",
        &format!("/v1.0/users/{SPONSOR_OID}"),
        200,
        json!({"userPrincipalName": "sam@insightfullens.com"}),
    );
    // Sam answering Navi in their 1:1 (members exactly Navi and Sam), and Sam in a group chat.
    l.n.graph.answer(
        "GET",
        CHATS,
        200,
        json!({"value": [
            {"id": "chat-sam", "chatType": "oneOnOne", "lastMessagePreview": {"id": "700", "createdDateTime": recent(),
                "from": {"user": {"id": SPONSOR_OID}}}},
            {"id": "chat-group", "chatType": "group", "lastMessagePreview": {"id": "701", "createdDateTime": recent(),
                "from": {"user": {"id": SPONSOR_OID}}}},
        ]}),
    );
    // Revision 2: Sam never wakes Navi, in the 1:1 or anywhere else (he talks to it in Botabot).
    assert_eq!(l.poll().await, 0);
    assert!(l.ids().is_empty(), "{:?}", l.ids());
    l.auth_as("m-sam", "Internal");
    l.n.graph.answer(
        "GET",
        DELTA,
        200,
        l.delta_page(vec![mail_from("sam@insightfullens.com", "m-sam", "conv-s")], "t2"),
    );
    assert_eq!(l.poll().await, 0);
}

#[tokio::test]
async fn mail_needs_exchanges_internal_auth() {
    testutil::log_lines();
    let l = source_lab().await;
    // A tenant `From` that Exchange took from outside (anonymous), one with no header, and one internal.
    l.auth_as("m-spoof", "Anonymous");
    l.auth_as("m-ok", "Internal");
    // A sender's own forged `Internal` line beside Exchange's `Anonymous` stamp.
    l.n.graph.answer(
        "GET",
        "/v1.0/me/messages/m-forged",
        200,
        json!({"internetMessageHeaders": [
            {"name": "X-MS-Exchange-Organization-AuthAs", "value": "Internal"},
            {"name": "Received", "value": "from outside"},
            {"name": "x-ms-exchange-organization-authas", "value": "Anonymous"}]}),
    );
    let page = l.delta_page(
        vec![
            mail_from(JAMIE_UPN, "m-spoof", "conv-1"),
            mail_from(JAMIE_UPN, "m-bare", "conv-2"),
            mail_from(JAMIE_UPN, "m-forged", "conv-4"),
            mail_from(JAMIE_UPN, "m-ok", "conv-3"),
        ],
        "t1",
    );
    l.n.graph.answer("GET", DELTA, 200, page);
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.ids(), ["m365:navi:m-ok"]);
    let asked = l.n.graph_calls("GET", "/v1.0/me/messages/m-spoof");
    assert!(asked[0].query.contains("$select=internetMessageHeaders"), "{}", asked[0].query);
    // The place moved on past the untrusted ones.
    let state = l.n.lab.broker.store().get_record("source", "navi").await.unwrap().unwrap();
    assert!(state["mail_delta"].as_str().unwrap().ends_with("t1"));
    let lines = testutil::log_lines();
    assert!(lines.iter().any(|l| l.contains("event=m365:navi:m-spoof decision=untrusted-auth")), "logged");
    assert!(lines.iter().any(|l| l.contains("event=m365:navi:m-forged decision=untrusted-auth")), "forged: logged");
}

#[tokio::test]
async fn wake_replaces_a_session_kagent_lost() {
    let l = source_lab().await;
    assert_eq!(l.wake_mail("msg-1", "conv-1").await, 202);
    // kagent deleted session-navi: the next send in the thread gets 404.
    l.gateway.fail_next.store(404, Ordering::SeqCst);
    assert_eq!(l.wake_mail("msg-2", "conv-1").await, 202);
    assert_eq!(l.gateway.creates().len(), 2);
    let sends = l.gateway.sends();
    let ctx: Vec<&Value> = sends.iter().map(|s| &s.body["params"]["message"]["contextId"]).collect();
    assert_eq!(ctx, [&json!("session-navi"), &json!("session-navi"), &json!("session-navi-2")]);
    let r = l.n.lab.broker.request_for_session("session-navi-2").await.unwrap().unwrap();
    assert_eq!(r.id, "m365:navi:msg-2");
    assert_eq!(l.n.lab.broker.thread_session("navi", "conv-1").await.unwrap().as_deref(), Some("session-navi-2"));
    // The thread goes on in the new session.
    assert_eq!(l.wake_mail("msg-3", "conv-1").await, 202);
    assert_eq!(l.gateway.creates().len(), 2);
    assert_eq!(l.gateway.sends()[3].body["params"]["message"]["contextId"], "session-navi-2");
}

#[tokio::test]
async fn wake_after_a_settled_card_starts_a_fresh_session() {
    let l = source_lab().await;
    assert_eq!(l.wake_mail("msg-1", "conv-1").await, 202);
    l.n.tool("navi", "navi_ask_sponsor", json!({"summary": "Lunch Thursday?"})).await.unwrap();
    // Open card: Jamie's reply stays in the session.
    assert_eq!(l.wake_mail("msg-2", "conv-1").await, 202);
    assert_eq!(l.gateway.creates().len(), 1);
    // Sam approves (Task 8 settles cards): the next message in the thread is a new request.
    let mut card = l.n.lab.broker.cards().await.unwrap().remove(0);
    card.state = CardState::Approved;
    l.n.lab.broker.put_card(&card).await.unwrap();
    assert_eq!(l.wake_mail("msg-3", "conv-1").await, 202);
    assert_eq!(l.gateway.creates().len(), 2);
    assert_eq!(l.gateway.sends()[2].body["params"]["message"]["contextId"], "session-navi-2");
    assert_eq!(l.n.lab.broker.thread_session("navi", "conv-1").await.unwrap().as_deref(), Some("session-navi-2"));
}

// ---- R3: the sponsor's Inbox as a second mail source ----

const SAM_UPN: &str = "sam@insightfullens.com";

#[tokio::test]
async fn sponsor_inbox_delta_is_polled() {
    let l = source_lab().await;
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![], "navi-1"));
    l.sponsor_auth_as("s-1", "Internal");
    l.n.graph.answer("GET", SPONSOR_DELTA, 200, l.sponsor_page(vec![mail_from(JAMIE_UPN, "s-1", "conv-s")], "sam-1"));
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.ids(), ["m365:navi:s-1"]);
    let e = &l.ingest.events()[0];
    assert_eq!(e["data"]["source"], "sponsor_inbox");
    assert_eq!(e["data"]["ids"]["thread"], "conv-s");
    // As Navi, with the same $select as Navi's own delta, and the headers from Sam's mailbox.
    let tokens = l.n.navi_tokens();
    let calls = l.n.graph_calls("GET", SPONSOR_DELTA);
    assert_eq!(calls.len(), 1);
    assert!(tokens.contains(&calls[0].bearer));
    // Both mailboxes ask for big pages, so a large Inbox's first sync catches up sooner.
    assert_eq!(calls[0].prefer, "odata.maxpagesize=100");
    assert_eq!(l.n.graph_calls("GET", DELTA)[0].prefer, "odata.maxpagesize=100");
    assert!(
        calls[0].query.contains("$select=id,from,subject,conversationId,receivedDateTime,internetMessageId"),
        "{}",
        calls[0].query
    );
    let asked = l.n.graph_calls("GET", "/v1.0/users/sam@insightfullens.com/mailFolders/inbox/messages/s-1");
    assert!(asked[0].query.contains("$select=internetMessageHeaders"), "{}", asked[0].query);
    assert!(l.n.graph_calls("GET", "/v1.0/me/messages/s-1").is_empty());
    // Its own place, apart from Navi's.
    let store = l.n.lab.broker.store();
    let navi = store.get_record("source", "navi").await.unwrap().unwrap();
    let sam = store.get_record("source", "navi:sponsor_inbox").await.unwrap().expect("the Inbox's record");
    assert!(navi["mail_delta"].as_str().unwrap().ends_with("navi-1"), "{navi}");
    assert_eq!(sam["mail_delta"], format!("{}{SPONSOR_DELTA}?$deltatoken=sam-1", l.n.graph_url));
    assert!(sam["since"].is_string());
    // Next poll goes on from its link; an expired one starts over once.
    l.n.graph.answer("GET", SPONSOR_DELTA, 200, l.sponsor_page(vec![], "sam-2"));
    assert_eq!(l.poll().await, 0);
    let calls = l.n.graph_calls("GET", SPONSOR_DELTA);
    assert!(calls[1].query.contains("$deltatoken=sam-1"), "{}", calls[1].query);
    assert_eq!(calls[1].prefer, "odata.maxpagesize=100", "on the delta link too");
    l.n.graph.answer("GET", SPONSOR_DELTA, 410, json!({"error": {"code": "syncStateNotFound"}}));
    assert!(ember_source::poll(&l.n.lab.broker, &l.navi()).await.is_err());
    let calls = l.n.graph_calls("GET", SPONSOR_DELTA);
    assert_eq!(calls.len(), 4, "the link, then one fresh delta");
    assert!(calls[3].query.contains("$select=") && !calls[3].query.contains("deltatoken"), "{}", calls[3].query);
    let sam = store.get_record("source", "navi:sponsor_inbox").await.unwrap().unwrap();
    assert!(sam["mail_delta"].is_null(), "{sam}");
    let navi = store.get_record("source", "navi").await.unwrap().unwrap();
    assert!(navi["mail_delta"].as_str().unwrap().ends_with("navi-1"), "Navi's place is its own: {navi}");
}

/// A 403 on one message's AuthAs check skips that message (logged by id), and the source goes on:
/// the next one is posted and the delta link is kept.
#[tokio::test]
async fn sponsor_auth_check_403_skips_the_message() {
    testutil::log_lines();
    let l = source_lab().await;
    let denied = "/v1.0/users/sam@insightfullens.com/mailFolders/inbox/messages/s-1";
    l.n.graph.answer(
        "GET",
        denied,
        403,
        json!({"error": {"code": "ErrorAccessDenied", "message": "Access is denied."}}),
    );
    l.sponsor_auth_as("s-2", "Internal");
    let page =
        l.sponsor_page(vec![mail_from(JAMIE_UPN, "s-1", "conv-1"), mail_from(JAMIE_UPN, "s-2", "conv-2")], "sam-1");
    l.n.graph.answer("GET", SPONSOR_DELTA, 200, page);
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![], "t1"));
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.ids(), ["m365:navi:s-2"]);
    let sam = l.n.lab.broker.store().get_record("source", "navi:sponsor_inbox").await.unwrap().unwrap();
    assert!(sam["mail_delta"].as_str().unwrap().ends_with("sam-1"), "the source moved on: {sam}");
    let lines = testutil::log_lines();
    assert!(lines.iter().any(|l| l.contains("m365:navi:s-1") && l.contains("403")), "{lines:?}");
}

#[tokio::test]
async fn sponsor_inbox_drops_outside_mail() {
    testutil::log_lines();
    let l = source_lab().await;
    // Outside mail with a forged `Internal`, a guest, a spoofed tenant From (Exchange: Anonymous),
    // one with no stamp, one with a forged `Internal` beside Exchange's stamp, and Jamie's.
    for id in ["s-eve", "s-guest", "s-ok"] {
        l.sponsor_auth_as(id, "Internal");
    }
    l.sponsor_auth_as("s-spoof", "Anonymous");
    l.n.graph.answer(
        "GET",
        "/v1.0/users/sam@insightfullens.com/mailFolders/inbox/messages/s-forged",
        200,
        json!({"internetMessageHeaders": [
            {"name": "X-MS-Exchange-Organization-AuthAs", "value": "Internal"},
            {"name": "X-MS-Exchange-Organization-AuthAs", "value": "Anonymous"}]}),
    );
    l.n.graph.answer(
        "GET",
        "/v1.0/users/sam@insightfullens.com/mailFolders/inbox/messages/s-bare",
        200,
        json!({"internetMessageHeaders": [{"name": "Received", "value": "from x"}]}),
    );
    let page = l.sponsor_page(
        vec![
            mail_from("eve@evil.example", "s-eve", "conv-1"),
            mail_from("eve_evil.example#EXT#@insightfullens.com", "s-guest", "conv-2"),
            mail_from(JAMIE_UPN, "s-spoof", "conv-3"),
            mail_from(JAMIE_UPN, "s-bare", "conv-4"),
            mail_from(JAMIE_UPN, "s-forged", "conv-5"),
            mail_from(JAMIE_UPN, "s-ok", "conv-6"),
        ],
        "sam-1",
    );
    l.n.graph.answer("GET", SPONSOR_DELTA, 200, page);
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![], "t1"));
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.ids(), ["m365:navi:s-ok"]);
    let lines = testutil::log_lines();
    for (id, decision) in [
        ("s-eve", "untrusted-sender"),
        ("s-guest", "untrusted-sender"),
        ("s-spoof", "untrusted-auth"),
        ("s-bare", "untrusted-auth"),
        ("s-forged", "untrusted-auth"),
    ] {
        let want = format!("event=m365:navi:{id} decision={decision}");
        assert!(lines.iter().any(|l| l.contains(&want)), "{want}: {lines:?}");
    }
    for line in lines.iter().filter(|l| l.contains("ember source")) {
        assert!(!line.contains("evil.example") && !line.contains(JAMIE_UPN) && !line.contains("Lunch"), "{line}");
    }
}

#[tokio::test]
async fn source_drops_the_sponsor_everywhere() {
    let l = source_lab().await;
    l.auth_as("n-sam", "Internal");
    l.sponsor_auth_as("s-sam", "Internal");
    l.n.graph.answer(
        "GET",
        DELTA,
        200,
        l.delta_page(vec![mail_from("Sam@InsightfulLens.com", "n-sam", "conv-1")], "t1"),
    );
    l.n.graph.answer("GET", SPONSOR_DELTA, 200, l.sponsor_page(vec![mail_from(SAM_UPN, "s-sam", "conv-2")], "s1"));
    l.n.graph.answer("GET", &format!("/v1.0/users/{SPONSOR_OID}"), 200, json!({"userPrincipalName": SAM_UPN}));
    l.n.graph.answer(
        "GET",
        CHATS,
        200,
        json!({"value": [
            {"id": "chat-sam", "chatType": "oneOnOne", "lastMessagePreview": {"id": "800", "createdDateTime": recent(),
                "from": {"user": {"id": SPONSOR_OID}}}},
            {"id": "chat-group", "chatType": "group", "lastMessagePreview": {"id": "801", "createdDateTime": recent(),
                "from": {"user": {"id": SPONSOR_OID}}}},
        ]}),
    );
    assert_eq!(l.poll().await, 0);
    assert!(l.ids().is_empty(), "{:?}", l.ids());
    // Matched by oid in a chat: no lookup of Sam's UPN.
    assert!(l.n.graph_calls("GET", &format!("/v1.0/users/{SPONSOR_OID}")).is_empty());
    // Both chats are marked: not looked at again.
    let store = l.n.lab.broker.store();
    assert!(store.get_record("chat-mark", "navi:chat-group").await.unwrap().is_some());
    // Nor does a wake with Sam as the sender go through.
    let e = events::m365::mail_event("navi", &mail_from(SAM_UPN, "n-sam", "conv-1"));
    assert_eq!(l.wake(json!({"ember": "navi", "event": e})).await.0, 403);
    assert!(l.gateway.sends().is_empty());
}

#[tokio::test]
async fn invitations_are_skipped() {
    testutil::log_lines();
    let l = source_lab().await;
    let typed = |id: &str, t: &str| {
        let mut m = mail_from(JAMIE_UPN, id, &format!("conv-{id}"));
        m["@odata.type"] = json!(t);
        m
    };
    for id in ["n-inv", "n-ok", "s-resp", "s-cancel", "s-inv"] {
        l.auth_as(id, "Internal");
        l.sponsor_auth_as(id, "Internal");
    }
    l.n.graph.answer(
        "GET",
        DELTA,
        200,
        l.delta_page(
            vec![typed("n-inv", "#microsoft.graph.eventMessageRequest"), typed("n-ok", "#microsoft.graph.message")],
            "t1",
        ),
    );
    l.n.graph.answer(
        "GET",
        SPONSOR_DELTA,
        200,
        l.sponsor_page(
            vec![
                typed("s-resp", "#microsoft.graph.eventMessageResponse"),
                typed("s-cancel", "#microsoft.graph.eventMessage"),
                typed("s-inv", "#microsoft.graph.eventMessageRequest"),
            ],
            "s1",
        ),
    );
    assert_eq!(l.poll().await, 1);
    assert_eq!(l.ids(), ["m365:navi:n-ok"]);
    let lines = testutil::log_lines();
    for id in ["n-inv", "s-resp", "s-cancel", "s-inv"] {
        let want = format!("event=m365:navi:{id} decision=invitation");
        assert!(lines.iter().any(|l| l.contains(&want)), "{want}: {lines:?}");
    }
    let state = l.n.lab.broker.store().get_record("source", "navi:sponsor_inbox").await.unwrap().unwrap();
    assert!(state["mail_delta"].as_str().unwrap().ends_with("s1"), "the place moves past them");
}

#[tokio::test]
async fn one_request_for_both_copies() {
    let l = source_lab().await;
    let navi_copy = |id: &str, conv: &str, imid: &str| {
        let mut m = mail_from(JAMIE_UPN, id, conv);
        m["internetMessageId"] = json!(imid);
        events::m365::mail_event("navi", &m)
    };
    let sam_copy = |id: &str, conv: &str, imid: &str| {
        let mut m = mail_from(JAMIE_UPN, id, conv);
        m["internetMessageId"] = json!(imid);
        events::m365::sponsor_mail_event("navi", &m, "Sam")
    };
    let wake = |e: events::CloudEvent| l.wake(json!({"ember": "navi", "event": e}));
    let broker = &l.n.lab.broker;

    // Navi's copy first: it makes the request; Sam's copy takes it over.
    assert_eq!(wake(navi_copy("n-1", "conv-n", "<lunch@insightfullens.com>")).await.0, 202);
    let first = l.n.tool("navi", "navi_ask_sponsor", json!({"summary": "Lunch Thursday?"})).await.unwrap();
    let (status, v) = wake(sam_copy("s-1", "conv-s", " <lunch@insightfullens.com> ")).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(l.gateway.creates().len(), 1, "no second session");
    assert_eq!(l.gateway.sends().len(), 1, "no second wake");
    let requests = broker.store().records("request").await.unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let r = broker.request("m365:navi:n-1").await.unwrap().unwrap();
    assert_eq!(r.source, Source::SponsorInbox);
    assert_eq!((r.message_id.as_str(), r.thread.as_str()), ("s-1", "conv-s"));
    assert_eq!(r.session, "session-navi");
    assert_eq!(r.internet_message_id.as_deref(), Some("<lunch@insightfullens.com>"));
    assert_eq!(r.subject, "Lunch?", "a takeover keeps the real subject");
    let cards = broker.cards().await.unwrap();
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert_eq!(cards[0].id, first["card"].as_str().unwrap());
    assert_eq!(cards[0].thread, "conv-s", "the card follows the request");
    // The same copy again: a duplicate.
    assert_eq!(wake(sam_copy("s-1", "conv-s", "<lunch@insightfullens.com>")).await.0, 200);
    assert_eq!(broker.store().records("request").await.unwrap().len(), 1);

    // Sam's copy first: it owns the request; Navi's later copy is dropped.
    assert_eq!(wake(sam_copy("s-2", "conv-s2", "<walk@insightfullens.com>")).await.0, 202);
    assert_eq!(wake(navi_copy("n-2", "conv-n2", "<walk@insightfullens.com>")).await.0, 200);
    assert_eq!(l.gateway.creates().len(), 2);
    assert_eq!(l.gateway.sends().len(), 2);
    assert!(broker.request("m365:navi:n-2").await.unwrap().is_none());
    let r = broker.request("m365:navi:s-2").await.unwrap().unwrap();
    assert_eq!((r.source, r.message_id.as_str(), r.thread.as_str()), (Source::SponsorInbox, "s-2", "conv-s2"));
    assert_ne!(r.subject, "Mail in Sam's Inbox", "never the placeholder");

    // Another sender reusing the Message-ID is not a copy: its own request, and the first keeps it.
    let mut pat = mail_from("pat@insightfullens.com", "s-5", "conv-s5");
    pat["internetMessageId"] = json!("<walk@insightfullens.com>");
    let pat = events::m365::sponsor_mail_event("navi", &pat, "Sam");
    assert_eq!(wake(pat).await.0, 202);
    assert_eq!(broker.request("m365:navi:s-2").await.unwrap().unwrap().message_id, "s-2");
    assert!(broker.request("m365:navi:s-5").await.unwrap().is_some());
    assert_eq!(wake(navi_copy("n-5", "conv-n5", "<walk@insightfullens.com>")).await.0, 200);

    // A Message-ID that isn't one (a control character, or too long) is none: no merging on it.
    let bad = "<x\r\ny@insightfullens.com>";
    assert_eq!(wake(navi_copy("n-3", "conv-n3", bad)).await.0, 202);
    assert_eq!(broker.request("m365:navi:n-3").await.unwrap().unwrap().internet_message_id, None);
    assert_eq!(wake(sam_copy("s-3", "conv-s3", bad)).await.0, 202);
    let long = format!("<{}@insightfullens.com>", "x".repeat(1000));
    assert_eq!(wake(navi_copy("n-4", "conv-n4", &long)).await.0, 202);
    assert_eq!(broker.request("m365:navi:n-4").await.unwrap().unwrap().internet_message_id, None);
}

#[tokio::test]
async fn sponsor_inbox_event_has_no_subject() {
    let mut reg = navi_json();
    let l = source_lab().await;
    let mut secret = mail_from(JAMIE_UPN, "s-1", "conv-s");
    secret["subject"] = json!("Secret plans");
    l.sponsor_auth_as("s-1", "Internal");
    l.n.graph.answer("GET", SPONSOR_DELTA, 200, l.sponsor_page(vec![secret.clone()], "s1"));
    let mut navi = mail_from(JAMIE_UPN, "n-1", "conv-n");
    navi["subject"] = json!("Navi's own subject");
    l.auth_as("n-1", "Internal");
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![navi], "t1"));
    assert_eq!(l.poll().await, 2);
    let events = l.ingest.events();
    let sam = events.iter().find(|e| e["id"] == "m365:navi:s-1").unwrap();
    // No display name in the registry: the address's local part.
    assert_eq!(sam["data"]["title"], "Mail in sam's Inbox");
    assert_eq!(sam["data"]["source"], "sponsor_inbox");
    assert!(!sam.to_string().contains("Secret"), "{sam}");
    let own = events.iter().find(|e| e["id"] == "m365:navi:n-1").unwrap();
    assert_eq!(own["data"]["source"], "navi");
    assert_eq!(own["data"]["title"], "Navi's own subject");

    // With the sponsor's display name in the registry.
    reg["sponsor_name"] = json!("Sam");
    let l = source_lab_reg(reg).await;
    l.sponsor_auth_as("s-1", "Internal");
    l.n.graph.answer("GET", SPONSOR_DELTA, 200, l.sponsor_page(vec![secret], "s1"));
    l.n.graph.answer("GET", DELTA, 200, l.delta_page(vec![], "t1"));
    assert_eq!(l.poll().await, 1);
    let e = &l.ingest.events()[0];
    assert_eq!(e["data"]["title"], "Mail in Sam's Inbox");
    assert!(!e.to_string().contains("Secret"), "{e}");
    assert_eq!(e["subject"], "navi", "the CloudEvent subject is the ember, never the mail's");
}

#[tokio::test]
async fn sponsor_inbox_request_has_the_real_subject() {
    let l = source_lab().await;
    const SAM_MSG: &str = "/v1.0/users/sam@insightfullens.com/mailFolders/inbox/messages/s-1";
    let e = events::m365::sponsor_mail_event("navi", &mail_from(JAMIE_UPN, "s-1", "conv-s"), "Sam");
    assert!(!serde_json::to_string(&e).unwrap().contains("Lunch"), "the event has no subject");
    // Graph can't say: the wake fails (the event broker tries again), and stores no placeholder.
    l.n.graph.answer("GET", SAM_MSG, 503, json!({"error": {"code": "serviceUnavailable"}}));
    assert_eq!(l.wake(json!({"ember": "navi", "event": e.clone()})).await.0, 502);
    assert!(l.n.lab.broker.request("m365:navi:s-1").await.unwrap().is_none());
    assert!(l.gateway.creates().is_empty() && l.gateway.sends().is_empty());
    // Graph answers: the request has the mail's subject, read as Navi from Sam's mailbox.
    l.n.graph.answer(
        "GET",
        SAM_MSG,
        200,
        json!({"id": "s-1", "subject": "Lunch?\u{202E}", "body": {"contentType": "text", "content": "Thursday?"}}),
    );
    assert_eq!(l.wake(json!({"ember": "navi", "event": e})).await.0, 202);
    let r = l.n.lab.broker.request("m365:navi:s-1").await.unwrap().unwrap();
    assert_eq!((r.source, r.subject.as_str()), (Source::SponsorInbox, "Lunch?"));
    let asked = l.n.graph_calls("GET", SAM_MSG);
    assert!(asked[1].query.contains("$select=subject"), "{}", asked[1].query);
    assert!(l.n.navi_tokens().contains(&asked[1].bearer));
    let v = l.n.tool("navi", "navi_read_request", json!({})).await.unwrap();
    assert_eq!(v["subject"], "Lunch?");
    assert_eq!(v["body"], "Thursday?");
    // The event the ingest would hold still has none.
    assert!(l.ingest.events().iter().all(|e| !e.to_string().contains("Lunch")));
}

// --- Task 8 / R4: the sponsor's cards: approve (sent from the sponsor), edit, decline, dismiss ---

const APPROVALS_ID: &str = "55555555-aaaa-4bbb-8ccc-000000000005";
const MAIL_SEND: &str = "https://graph.microsoft.com/Mail.Send";
const CHAT_SEND: &str = "https://graph.microsoft.com/ChatMessage.Send https://graph.microsoft.com/Chat.Create";
const SEND_MAIL: &str = "/v1.0/me/sendMail";
/// The reply to Jamie's mail in Sam's own Inbox (`sam-msg-1`).
const SAM_REPLY: &str = "/v1.0/me/messages/sam-msg-1/reply";
const CREATE_CHAT: &str = "/v1.0/chats";
/// Sam's own 1:1 chat with Jamie, as Graph finds or makes it.
const SAM_CHAT_POST: &str = "/v1.0/chats/chat-sam-jamie/messages";
/// Navi's chat with Jamie: nothing is ever posted there by an approve.
const CHAT_POST: &str = "/v1.0/chats/conv-1/messages";
const HOLD_1: &str = "/v1.0/users/sam@insightfullens.com/calendar/events/evt-1";
const OBO_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const MAYBE_SENT: &str = "this may have been sent — check your Sent Items";

impl NaviLab {
    /// Jamie's request (`req-1`, in `conv-1`) on `channel`, and its Open card `card-1`: a hold
    /// (`evt-1`), Navi's draft (text on the card) and a summary.
    async fn with_card(self, channel: Channel) -> NaviLab {
        let n = self.with_request(channel).await;
        let draft = match channel {
            Channel::Mail => Draft::Mail { text: "Thursday 12:00 works.".into() },
            Channel::Chat => Draft::Chat { text: "Thursday 12:00 works.".into() },
        };
        n.put_card("card-1", "req-1", Some(draft)).await;
        // Graph's create-chat answers with the oneOnOne chat Sam and Jamie already have, or a new one.
        n.graph.answer("POST", CREATE_CHAT, 201, json!({"id": "chat-sam-jamie", "chatType": "oneOnOne"}));
        n
    }

    /// [`NaviLab::with_card`] for mail that came to Sam's own Inbox (`sam-msg-1` there).
    async fn with_inbox_card(self) -> NaviLab {
        let n = self.with_card(Channel::Mail).await;
        let r = crate::ember_store::Request {
            source: Source::SponsorInbox,
            message_id: "sam-msg-1".into(),
            ..jamies_request("session-navi", Channel::Mail)
        };
        n.lab.broker.put_request(&r).await.unwrap();
        n
    }

    async fn put_card(&self, id: &str, request: &str, draft: Option<Draft>) {
        let card = Card {
            id: id.into(),
            ember: "navi".into(),
            sponsor_oid: SPONSOR_OID.into(),
            request_id: request.into(),
            summary: "Jamie wants lunch Thursday; held 12-1.".into(),
            hold_event_id: Some("evt-1".into()),
            hold: Some(crate::ember_store::HoldTimes {
                start: "2026-12-24T12:00:00Z".into(),
                end: "2026-12-24T13:00:00Z".into(),
            }),
            draft,
            state: CardState::Open,
            asked: true,
            thread: "conv-1".into(),
            created: Some("2026-12-23T07:00:00Z".into()),
        };
        self.lab.broker.put_card(&card).await.unwrap();
    }

    /// `oid`'s Botabot sign-in, one the fake tenant knows it issued (an OBO may use it).
    fn sign_in(&self, oid: &str) -> String {
        let token = botabot(oid);
        self.lab.entra.users.lock().unwrap().insert(token.clone(), oid.into());
        self.lab.entra.secrets.lock().unwrap().push(token.clone());
        token
    }

    /// A call on the person routes (`:8080`) with `oid`'s Botabot sign-in (none: no token).
    async fn person_call(&self, oid: Option<&str>, method: &str, path: &str, body: Option<Value>) -> Reply {
        let token = oid.map(|o| self.sign_in(o));
        self.call_with(token.as_deref(), method, path, body).await
    }

    async fn call_with(&self, token: Option<&str>, method: &str, path: &str, body: Option<Value>) -> Reply {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        send(link_router(self.lab.broker.clone()), method, path, token, body).await
    }

    /// The approve's body: with no `seen` in `body`, the card's `draft_hash` as it is now (as if
    /// the sponsor had just listed it).
    async fn approve_body(&self, card: &str, body: Option<Value>) -> Value {
        let mut body = body.unwrap_or_else(|| json!({}));
        if body.get("seen").is_none() {
            let seen = match self.lab.broker.card(card).await.unwrap() {
                Some(c) => crate::ember_cards::draft_hash(&c),
                None => hex::encode(Sha256::digest(b"")),
            };
            body["seen"] = json!(seen);
        }
        body
    }

    /// An approve as `oid`: their Botabot sign-in as the bearer, and their approval token.
    async fn approve(&self, oid: &str, card: &str, body: Option<Value>) -> Reply {
        let body = self.approve_body(card, body).await;
        let (bearer, approval) = (self.sign_in(oid), self.approval(oid));
        approve_call(&self.lab.broker, card, &bearer, Some(&approval), body.to_string()).await
    }

    /// `oid`'s approval token: the Botabot app's own token for the blueprint
    /// (`api://<blueprint>/access_as_user`), just acquired, as the app sends it on approve.
    fn approval(&self, oid: &str) -> String {
        self.approval_with(oid, json!({}))
    }

    /// [`NaviLab::approval`] with `claims` merged over it.
    fn approval_with(&self, oid: &str, claims: Value) -> String {
        let mut c = json!({ "aud": BLUEPRINT, "oid": oid, "azp": BOTABOT_APP, "scp": "access_as_user" });
        for (k, v) in claims.as_object().unwrap() {
            c[k] = v.clone();
        }
        let token = jwt(c);
        self.lab.entra.users.lock().unwrap().insert(token.clone(), oid.into());
        self.lab.entra.secrets.lock().unwrap().push(token.clone());
        token
    }

    async fn decline(&self, oid: &str, card: &str) -> Reply {
        self.person_call(Some(oid), "POST", &format!("/link/ember/cards/{card}/decline"), None).await
    }

    async fn dismiss(&self, oid: &str, card: &str) -> Reply {
        self.person_call(Some(oid), "POST", &format!("/link/ember/cards/{card}/dismiss"), None).await
    }

    async fn stored(&self, id: &str) -> Card {
        self.lab.broker.card(id).await.unwrap().expect("the card")
    }

    async fn set_state(&self, id: &str, state: CardState) {
        let card = Card { state, ..self.stored(id).await };
        self.lab.broker.put_card(&card).await.unwrap();
    }

    /// Every token Entra issued Navi's agent user, for any scope.
    fn all_navi_tokens(&self) -> HashSet<String> {
        let fics = self.lab.entra.fics.lock().unwrap();
        fics.iter().filter(|(_, (_, user, _))| user == NAVI_UPN).map(|(t, _)| t.clone()).collect()
    }

    /// Everything that reached someone: mail sent or replied, and chat messages posted.
    fn sends(&self) -> Vec<testutil::GraphCall> {
        self.graph
            .calls()
            .into_iter()
            .filter(|c| {
                c.method == "POST"
                    && (c.path == SEND_MAIL || c.path.ends_with("/reply") || c.path.ends_with("/messages"))
            })
            .collect()
    }

    /// The chat replies posted in Sam's own chat with Jamie.
    fn posts(&self) -> Vec<testutil::GraphCall> {
        self.graph_calls("POST", SAM_CHAT_POST)
    }

    /// The OBO requests Entra saw.
    fn obo_forms(&self) -> Vec<HashMap<String, String>> {
        let forms = self.lab.entra.requests.lock().unwrap().clone();
        forms.into_iter().filter(|f| f.get("grant_type").map(String::as_str) == Some(OBO_GRANT)).collect()
    }

    /// Asserts every send was made with a Botabot approvals token for Sam, for `scope`.
    fn sent_as_sam(&self, scope: &str) {
        let sends = self.sends();
        assert!(!sends.is_empty());
        for s in sends {
            let issued = self.lab.entra.obo(&s.bearer);
            assert_eq!(issued, Some((APPROVALS_ID.into(), SPONSOR_OID.into(), scope.into())), "{}", s.path);
        }
    }
}

#[tokio::test]
async fn mine_names_the_callers_ember() {
    let n = navi_lab().await;
    let r = n.person_call(Some(SPONSOR_OID), "GET", "/link/ember/mine", None).await;
    assert_eq!((r.status, r.json()), (StatusCode::OK, json!({"name": "navi"})));
    // Anyone else has none.
    let r = n.person_call(Some(JAMIE_OID), "GET", "/link/ember/mine", None).await;
    assert_eq!((r.status, r.json()), (StatusCode::OK, json!({"name": null})));
    // Only the person's own sign-in.
    assert_eq!(n.person_call(None, "GET", "/link/ember/mine", None).await.status, StatusCode::UNAUTHORIZED);
    let agents = signed_in_with(SPONSOR_OID, json!({"azp": NAVI_ID}));
    let r = send(link_router(n.lab.broker.clone()), "GET", "/link/ember/mine", Some(&agents), String::new()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_old_card_reads_with_no_created() {
    let old: Card = serde_json::from_value(json!({
        "id": "c", "ember": "navi", "sponsor_oid": SPONSOR_OID, "request_id": "r", "summary": "",
        "hold_event_id": null, "draft": null, "state": "open"
    }))
    .unwrap();
    assert_eq!(old.created, None);
}

#[tokio::test]
async fn only_sponsor_sees_cards() {
    let n = navi_lab().await.with_card(Channel::Mail).await;
    // A settled card isn't listed.
    n.put_card("card-0", "req-0", None).await;
    n.set_state("card-0", CardState::Declined).await;
    let r = n.person_call(Some(SPONSOR_OID), "GET", "/link/ember/cards", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        r.json(),
        json!([{
            "id": "card-1", "ember": "navi", "summary": "Jamie wants lunch Thursday; held 12-1.", "channel": "mail",
            "draft_text": "Thursday 12:00 works.",
            "draft_hash": hex::encode(Sha256::digest(b"Thursday 12:00 works.")),
            "hold": {"start": "2026-12-24T12:00:00Z", "end": "2026-12-24T13:00:00Z"}, "state": "open",
            "created": "2026-12-23T07:00:00Z",
        }])
    );
    // Jamie (or anyone but the sponsor) sees none, and can't settle Sam's.
    let r = n.person_call(Some(JAMIE_OID), "GET", "/link/ember/cards", None).await;
    assert_eq!((r.status, r.json()), (StatusCode::OK, json!([])));
    assert_eq!(n.approve(JAMIE_OID, "card-1", None).await.status, StatusCode::NOT_FOUND);
    assert_eq!(n.decline(JAMIE_OID, "card-1").await.status, StatusCode::NOT_FOUND);
    assert_eq!(n.dismiss(JAMIE_OID, "card-1").await.status, StatusCode::NOT_FOUND);
    assert_eq!(n.approve(SPONSOR_OID, "card-404", None).await.status, StatusCode::NOT_FOUND);
    // No sign-in, or an agent's token for Sam: refused as the other person routes are.
    let r = n.person_call(None, "GET", "/link/ember/cards", None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let agents = signed_in_with(SPONSOR_OID, json!({"azp": NAVI_ID}));
    for path in
        ["/link/ember/cards/card-1/approve", "/link/ember/cards/card-1/decline", "/link/ember/cards/card-1/dismiss"]
    {
        let r = send(link_router(n.lab.broker.clone()), "POST", path, Some(&agents), String::new()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
    }
    let approvals = signed_in_with(SPONSOR_OID, json!({"azp": APPROVALS_ID}));
    let r = send(link_router(n.lab.broker.clone()), "GET", "/link/ember/cards", Some(&approvals), String::new()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(n.graph.calls().is_empty(), "{:?}", n.graph.calls());
    assert!(n.obo_forms().is_empty());
    assert_eq!(n.stored("card-1").await.state, CardState::Open);
}

#[tokio::test]
async fn approve_uses_only_the_clicks_token() {
    testutil::log_lines();
    for (channel, scope) in [(Channel::Mail, MAIL_SEND), (Channel::Chat, CHAT_SEND)] {
        let n = navi_lab().await.with_card(channel).await;
        // Sam has a stored Microsoft 365 link: it's never read on this path.
        n.lab.linked(SPONSOR_OID).await;
        let (token, approval) = (n.sign_in(SPONSOR_OID), n.approval(SPONSOR_OID));
        let body = n.approve_body("card-1", None).await;
        let r = approve_call(&n.lab.broker, "card-1", &token, Some(&approval), body.to_string()).await;
        assert_eq!(r.status, StatusCode::OK, "{channel:?}: {}", r.body);
        assert_eq!(r.json()["state"], "approved");
        // T1 for Botabot approvals, then one OBO: its own client id, exactly the click's token.
        let forms = n.lab.entra.requests.lock().unwrap().clone();
        assert!(forms.iter().any(|f| f.get("fmi_path").map(String::as_str) == Some(APPROVALS_ID)));
        let obo = n.obo_forms();
        assert_eq!(obo.len(), 1, "{forms:?}");
        assert_eq!(obo[0]["client_id"], APPROVALS_ID);
        assert_eq!(obo[0]["scope"], scope);
        assert_eq!(obo[0]["assertion"], approval, "not the click's own approval token");
        assert_eq!(obo[0]["requested_token_use"], "on_behalf_of");
        // The stored link: never refreshed.
        assert!(!n.lab.entra.grants().iter().any(|g| g == "refresh_token"), "{:?}", n.lab.entra.grants());
        assert_eq!(n.lab.entra.refresh_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        n.sent_as_sam(scope);
        // A second approve (another card) does its own OBO: the token isn't cached.
        n.put_card("card-2", "req-1", n.stored("card-1").await.draft).await;
        let body = n.approve_body("card-2", None).await;
        let (bearer, again) = (n.sign_in(SPONSOR_OID), n.approval(SPONSOR_OID));
        let r = approve_call(&n.lab.broker, "card-2", &bearer, Some(&again), body.to_string()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let obo = n.obo_forms();
        assert_eq!(obo.len(), 2, "cached: {obo:?}");
        assert_eq!(obo[1]["assertion"], again);
    }
    // With no stored link at all, the approve still goes through: only the click is used.
    let n = navi_lab().await.with_card(Channel::Mail).await;
    let r = n.approve(SPONSOR_OID, "card-1", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    // Someone other than the sponsor clicking: 404, no OBO, nothing sent.
    let j = navi_lab().await.with_card(Channel::Mail).await;
    j.lab.linked(SPONSOR_OID).await;
    assert_eq!(j.approve(JAMIE_OID, "card-1", None).await.status, StatusCode::NOT_FOUND);
    assert!(j.obo_forms().is_empty());
    assert!(j.sends().is_empty());
    assert_eq!(j.stored("card-1").await.state, CardState::Open);
    // Entra refusing the click's OBO: 403, nothing sent, the card stays Open.
    let e = navi_lab().await.with_card(Channel::Mail).await;
    e.lab.entra.obo_grant_error.lock().unwrap().insert(APPROVALS_ID.into());
    let r = e.approve(SPONSOR_OID, "card-1", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(e.sends().is_empty());
    assert_eq!(e.stored("card-1").await.state, CardState::Open);
    // One audit line per decision, with the channel; no token, draft, subject or address logged.
    let lines = testutil::log_lines();
    let audit = format!("audit ember=navi card=card-1 sponsor={SPONSOR_OID} decision=approved channel=mail");
    assert!(lines.iter().any(|l| l.contains(&audit)), "{lines:?}");
    let audit = format!("audit ember=navi card=card-1 sponsor={SPONSOR_OID} decision=approved channel=chat");
    assert!(lines.iter().any(|l| l.contains(&audit)), "{lines:?}");
    for l in &lines {
        assert!(!l.contains("Thursday 12:00 works"), "draft text in the log: {l}");
        assert!(!l.contains("Lunch?"), "the subject in the log: {l}");
        assert!(!l.contains(JAMIE_UPN), "an address in the log: {l}");
    }
    for lab in [&n, &j, &e] {
        let secrets = lab.lab.entra.secrets.lock().unwrap().clone();
        for s in &secrets {
            assert!(!lines.iter().any(|l| l.contains(s.as_str())), "a token reached the log");
        }
    }
}

/// Approve needs the app's approval token (the sponsor's own token for the blueprint) beside its
/// bearer: without it, or with one that isn't a fresh, valid blueprint token from the Botabot
/// app, nothing is exchanged or sent and the card stays Open.
#[tokio::test]
async fn approve_needs_the_approval_token() {
    testutil::log_lines();
    let n = navi_lab().await.with_card(Channel::Mail).await;
    let body = || async { n.approve_body("card-1", None).await.to_string() };
    let bearer = n.sign_in(SPONSOR_OID);
    let old = testutil::now() - 11 * 60;
    let refused = [
        (None, StatusCode::UNAUTHORIZED),
        // The server API's token (the bearer itself) isn't one for the blueprint.
        (Some(bearer.clone()), StatusCode::UNAUTHORIZED),
        (Some(n.approval_with(SPONSOR_OID, json!({"iat": old, "nbf": old}))), StatusCode::UNAUTHORIZED),
        (Some(n.approval_with(SPONSOR_OID, json!({"iat": null}))), StatusCode::UNAUTHORIZED),
        (Some("not-a-token".to_string()), StatusCode::UNAUTHORIZED),
        // A blueprint token for Sam that an agent identity holds, or one from Navi: not the app's.
        (Some(n.approval_with(SPONSOR_OID, json!({"azp": NAVI_ID}))), StatusCode::FORBIDDEN),
        (Some(n.approval_with(SPONSOR_OID, json!({"azp": "some-other-app"}))), StatusCode::FORBIDDEN),
    ];
    for (approval, status) in refused {
        let r = approve_call(&n.lab.broker, "card-1", &bearer, approval.as_deref(), body().await).await;
        assert_eq!(r.status, status, "{approval:?}: {}", r.body);
        assert!(r.json()["error"].is_string(), "{}", r.body);
    }
    assert!(n.obo_forms().is_empty());
    assert!(n.sends().is_empty());
    assert_eq!(n.stored("card-1").await.state, CardState::Open);
    // Never logged.
    let lines = testutil::log_lines();
    let secrets = n.lab.entra.secrets.lock().unwrap().clone();
    for s in &secrets {
        assert!(!lines.iter().any(|l| l.contains(s.as_str())), "a token reached the log");
    }
    // With it, the same approve goes through.
    assert_eq!(n.approve(SPONSOR_OID, "card-1", None).await.status, StatusCode::OK);
}

/// The approval token must name the caller: Jamie's token beside Sam's bearer is refused.
#[tokio::test]
async fn approval_token_must_match_the_caller() {
    let n = navi_lab().await.with_card(Channel::Mail).await;
    let (bearer, jamies) = (n.sign_in(SPONSOR_OID), n.approval(JAMIE_OID));
    let body = n.approve_body("card-1", None).await.to_string();
    let r = approve_call(&n.lab.broker, "card-1", &bearer, Some(&jamies), body).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(n.obo_forms().is_empty());
    assert!(n.sends().is_empty());
    assert_eq!(n.stored("card-1").await.state, CardState::Open);
}

/// The OBO's assertion is the approval token, never the bearer (whose audience is Botabot's server
/// API, which Entra refuses for an agent identity: AADSTS50013).
#[tokio::test]
async fn approval_token_is_the_obo_assertion() {
    let n = navi_lab().await.with_card(Channel::Mail).await;
    let (bearer, approval) = (n.sign_in(SPONSOR_OID), n.approval(SPONSOR_OID));
    let body = n.approve_body("card-1", None).await.to_string();
    let r = approve_call(&n.lab.broker, "card-1", &bearer, Some(&approval), body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let obo = n.obo_forms();
    assert_eq!(obo.len(), 1, "{obo:?}");
    assert_eq!(obo[0]["client_id"], APPROVALS_ID);
    assert_eq!(obo[0]["assertion"], approval);
    assert_ne!(obo[0]["assertion"], bearer);
    n.sent_as_sam(MAIL_SEND);
}

#[tokio::test]
async fn approve_replies_from_the_sponsor_inbox() {
    let n = navi_lab().await.with_inbox_card().await;
    let r = n.approve(SPONSOR_OID, "card-1", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let sends = n.sends();
    assert_eq!(sends.len(), 1, "{:?}", n.graph.calls());
    assert_eq!(sends[0].path, SAM_REPLY);
    // Exactly the sender, nobody else; the draft as the comment.
    assert_eq!(
        sends[0].body,
        json!({
            "message": {"toRecipients": [{"emailAddress": {"address": JAMIE_UPN}}]},
            "comment": "Thursday 12:00 works.",
        })
    );
    n.sent_as_sam(MAIL_SEND);
    // Nothing else: no sendMail, no chat, nothing in Navi's mailbox, the hold left as it is.
    assert_eq!(n.graph.calls().len(), 1, "{:?}", n.graph.calls());
    assert_eq!(n.stored("card-1").await.state, CardState::Approved);
}

#[tokio::test]
async fn approve_writes_new_mail_for_navi_requests() {
    for (subject, sent) in [("Lunch?", "RE: Lunch?"), ("Re: Lunch?", "Re: Lunch?"), ("RE:Lunch?", "RE:Lunch?")] {
        let n = navi_lab().await.with_card(Channel::Mail).await;
        let r =
            crate::ember_store::Request { subject: subject.into(), ..jamies_request("session-navi", Channel::Mail) };
        n.lab.broker.put_request(&r).await.unwrap();
        let r = n.approve(SPONSOR_OID, "card-1", None).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let sends = n.sends();
        assert_eq!(sends.len(), 1, "{:?}", n.graph.calls());
        assert_eq!(sends[0].path, SEND_MAIL);
        assert_eq!(
            sends[0].body,
            json!({
                "message": {
                    "subject": sent,
                    "toRecipients": [{"emailAddress": {"address": JAMIE_UPN}}],
                    "body": {"contentType": "Text", "content": "Thursday 12:00 works."},
                },
                "saveToSentItems": true,
            })
        );
        n.sent_as_sam(MAIL_SEND);
        assert_eq!(n.graph.calls().len(), 1, "{:?}", n.graph.calls());
    }
}

#[tokio::test]
async fn approve_chat_from_the_sponsor() {
    let n = navi_lab().await.with_card(Channel::Chat).await;
    let r = n.approve(SPONSOR_OID, "card-1", None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    // Sam's 1:1 chat with Jamie: Graph returns the one they have, or makes it.
    let made = n.graph_calls("POST", CREATE_CHAT);
    assert_eq!(made.len(), 1, "{:?}", n.graph.calls());
    let bind = |oid: &str| {
        json!({
            "@odata.type": "#microsoft.graph.aadUserConversationMember",
            "roles": ["owner"],
            "user@odata.bind": format!("https://graph.microsoft.com/v1.0/users('{oid}')"),
        })
    };
    assert_eq!(made[0].body, json!({"chatType": "oneOnOne", "members": [bind(SPONSOR_OID), bind(JAMIE_OID)]}));
    let posted = n.posts();
    assert_eq!(posted.len(), 1, "{:?}", n.graph.calls());
    assert_eq!(posted[0].body, json!({"body": {"contentType": "text", "content": "Thursday 12:00 works."}}));
    n.sent_as_sam(CHAT_SEND);
    assert_eq!(n.lab.entra.obo(&made[0].bearer).map(|o| o.2), Some(CHAT_SEND.into()));
    // Nothing in Navi's chat with Jamie, and no Navi token on any of it.
    assert!(n.graph_calls("POST", CHAT_POST).is_empty());
    let navi = n.all_navi_tokens();
    assert!(n.graph.calls().iter().all(|c| !navi.contains(&c.bearer)));
    assert_eq!(n.graph.calls().len(), 2, "{:?}", n.graph.calls());
    assert_eq!(n.stored("card-1").await.state, CardState::Approved);
    // Graph answering without a chat id: nothing posted, the card stays Open.
    let m = navi_lab().await.with_card(Channel::Chat).await;
    m.graph.answer("POST", CREATE_CHAT, 201, json!({}));
    assert_eq!(m.approve(SPONSOR_OID, "card-1", None).await.status, StatusCode::BAD_GATEWAY);
    assert!(m.sends().is_empty());
    assert_eq!(m.stored("card-1").await.state, CardState::Open);
}

#[tokio::test]
async fn sending_card_is_never_resent() {
    // The store says Sending before the Graph call.
    let n = navi_lab().await.with_card(Channel::Mail).await;
    n.graph.delay("POST", SEND_MAIL, Duration::from_millis(400));
    let (b, body) = (n.lab.broker.clone(), n.approve_body("card-1", None).await);
    let (token, approval) = (n.sign_in(SPONSOR_OID), n.approval(SPONSOR_OID));
    let approving =
        tokio::spawn(async move { approve_call(&b, "card-1", &token, Some(&approval), body.to_string()).await });
    let mut seen = None;
    for _ in 0..100 {
        if n.graph.calls().iter().any(|c| c.path == SEND_MAIL) {
            seen = Some(n.stored("card-1").await.state);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(seen, Some(CardState::Sending));
    assert_eq!(approving.await.unwrap().status, StatusCode::OK);
    assert_eq!(n.stored("card-1").await.state, CardState::Approved);

    // Graph refusing the send outright: back to Open (with the draft as it was), 502, and it can
    // be tried again.
    let f = navi_lab().await.with_card(Channel::Mail).await;
    f.graph.answer_once("POST", SEND_MAIL, 500, json!({"error": {"code": "InternalServerError", "message": "Lunch?"}}));
    let r = f.approve(SPONSOR_OID, "card-1", Some(json!({"text": "12:30?"}))).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    assert!(!r.body.contains("Lunch?"), "{}", r.body);
    let card = f.stored("card-1").await;
    assert_eq!(card.state, CardState::Open);
    assert_eq!(card.draft, Some(Draft::Mail { text: "Thursday 12:00 works.".into() }));
    assert_eq!(f.approve(SPONSOR_OID, "card-1", None).await.status, StatusCode::OK);
    assert_eq!(f.sends().len(), 2);

    // No answer to the send (dropped, timed out) or a gateway's 502/503/504: it may have gone.
    // The card stays Sending (502 "may have been sent"), and approving again is 409.
    for (channel, path, status) in [
        (Channel::Mail, SEND_MAIL, 0),
        (Channel::Mail, SEND_MAIL, 504),
        (Channel::Mail, SAM_REPLY, 503),
        (Channel::Chat, SAM_CHAT_POST, 0),
        (Channel::Chat, SAM_CHAT_POST, 502),
    ] {
        let m = if path == SAM_REPLY {
            navi_lab().await.with_inbox_card().await
        } else {
            navi_lab().await.with_card(channel).await
        };
        if status == 0 {
            m.graph.hang_up_once("POST", path);
        } else {
            m.graph.answer_once("POST", path, status, json!({"error": {"code": "Gateway"}}));
        }
        let r = m.approve(SPONSOR_OID, "card-1", None).await;
        assert_eq!(
            (r.status, r.json()["error"].clone()),
            (StatusCode::BAD_GATEWAY, json!(MAYBE_SENT)),
            "{path} {status}"
        );
        assert_eq!(m.stored("card-1").await.state, CardState::Sending, "{path} {status}");
        let r = m.approve(SPONSOR_OID, "card-1", None).await;
        assert_eq!((r.status, r.json()["error"].clone()), (StatusCode::CONFLICT, json!(MAYBE_SENT)));
        assert_eq!(m.graph_calls("POST", path).len(), 1, "sent twice: {path} {status}");
    }
    // A chat whose create-chat fails sent nothing: Open again, whatever the status.
    for status in [0, 503] {
        let c = navi_lab().await.with_card(Channel::Chat).await;
        if status == 0 {
            c.graph.hang_up_once("POST", CREATE_CHAT);
        } else {
            c.graph.answer_once("POST", CREATE_CHAT, status, json!({"error": {"code": "Gateway"}}));
        }
        assert_eq!(c.approve(SPONSOR_OID, "card-1", None).await.status, StatusCode::BAD_GATEWAY);
        assert_eq!(c.stored("card-1").await.state, CardState::Open, "{status}");
        assert!(c.posts().is_empty());
    }

    // A card found Sending (the broker restarted mid-send): listed, never approved again,
    // not declined, only dismissed — and the hold stays.
    let s = navi_lab().await.with_card(Channel::Mail).await;
    s.set_state("card-1", CardState::Sending).await;
    let listed = s.person_call(Some(SPONSOR_OID), "GET", "/link/ember/cards", None).await.json();
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
    assert_eq!(listed[0]["state"], "sending");
    let r = s.approve(SPONSOR_OID, "card-1", None).await;
    assert_eq!((r.status, r.json()["error"].clone()), (StatusCode::CONFLICT, json!(MAYBE_SENT)));
    assert_eq!(s.decline(SPONSOR_OID, "card-1").await.status, StatusCode::CONFLICT);
    assert!(s.graph.calls().is_empty(), "{:?}", s.graph.calls());
    assert!(s.obo_forms().is_empty());
    let r = s.dismiss(SPONSOR_OID, "card-1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json()["state"], "dismissed");
    let card = s.stored("card-1").await;
    assert_eq!(card.state, CardState::Dismissed);
    assert_eq!(card.hold_event_id.as_deref(), Some("evt-1"));
    assert!(s.graph.calls().is_empty(), "the hold was touched: {:?}", s.graph.calls());
    let listed = s.person_call(Some(SPONSOR_OID), "GET", "/link/ember/cards", None).await.json();
    assert_eq!(listed, json!([]));
    // Dismiss only settles a Sending card.
    for state in [CardState::Open, CardState::Approved, CardState::Declined, CardState::Dismissed] {
        let d = navi_lab().await.with_card(Channel::Chat).await;
        d.set_state("card-1", state).await;
        assert_eq!(d.dismiss(SPONSOR_OID, "card-1").await.status, StatusCode::CONFLICT, "{state:?}");
        assert_eq!(d.stored("card-1").await.state, state);
    }
}

#[tokio::test]
async fn dismissed_cards_are_not_open() {
    let n = navi_lab().await.with_card(Channel::Chat).await;
    n.set_state("card-1", CardState::Dismissed).await;
    let r = n.person_call(Some(SPONSOR_OID), "GET", "/link/ember/cards", None).await;
    assert_eq!((r.status, r.json()), (StatusCode::OK, json!([])));
    assert_eq!(n.approve(SPONSOR_OID, "card-1", None).await.status, StatusCode::CONFLICT);
    assert_eq!(n.decline(SPONSOR_OID, "card-1").await.status, StatusCode::CONFLICT);
    assert!(n.graph.calls().is_empty(), "{:?}", n.graph.calls());
    assert_eq!(n.stored("card-1").await.state, CardState::Dismissed);
    // Stored lowercase, as the others are.
    assert_eq!(serde_json::to_value(CardState::Sending).unwrap(), "sending");
    assert_eq!(serde_json::to_value(CardState::Dismissed).unwrap(), "dismissed");
}

#[tokio::test]
async fn approve_without_a_draft_is_409() {
    let n = navi_lab().await.with_request(Channel::Mail).await;
    n.put_card("card-1", "req-1", None).await;
    let r = n.approve(SPONSOR_OID, "card-1", None).await;
    assert_eq!((r.status, r.json()["error"].clone()), (StatusCode::CONFLICT, json!("nothing to send yet")));
    assert!(n.graph.calls().is_empty());
    assert!(n.obo_forms().is_empty());
}

#[tokio::test]
async fn navi_token_never_sends_mail() {
    let n = navi_lab().await.with_card(Channel::Mail).await;
    assert_eq!(n.approve(SPONSOR_OID, "card-1", Some(json!({"text": "12:30?"}))).await.status, StatusCode::OK);
    let i = navi_lab().await.with_inbox_card().await;
    assert_eq!(i.approve(SPONSOR_OID, "card-1", None).await.status, StatusCode::OK);
    let c = navi_lab().await.with_card(Channel::Chat).await;
    assert_eq!(c.approve(SPONSOR_OID, "card-1", None).await.status, StatusCode::OK);
    for lab in [&n, &i, &c] {
        assert_eq!(lab.sends().len(), 1);
        // No Graph call of an approve is made with Navi's token.
        let navi = lab.all_navi_tokens();
        for call in lab.graph.calls() {
            assert!(!navi.contains(&call.bearer), "Navi's token: {} {}", call.method, call.path);
        }
    }
}

#[tokio::test]
async fn approve_is_once_only() {
    let n = navi_lab().await.with_card(Channel::Chat).await;
    let (a, b) = tokio::join!(n.approve(SPONSOR_OID, "card-1", None), n.approve(SPONSOR_OID, "card-1", None));
    let mut statuses = [a.status, b.status];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT], "{} / {}", a.body, b.body);
    assert_eq!(n.posts().len(), 1);
    // Again, later: 409; and declining an approved card too.
    assert_eq!(n.approve(SPONSOR_OID, "card-1", None).await.status, StatusCode::CONFLICT);
    assert_eq!(n.decline(SPONSOR_OID, "card-1").await.status, StatusCode::CONFLICT);
    assert_eq!(n.posts().len(), 1);
    assert_eq!(n.stored("card-1").await.state, CardState::Approved);
    // Approve after decline: 409, nothing sent.
    let d = navi_lab().await.with_card(Channel::Chat).await;
    assert_eq!(d.decline(SPONSOR_OID, "card-1").await.status, StatusCode::OK);
    assert_eq!(d.approve(SPONSOR_OID, "card-1", None).await.status, StatusCode::CONFLICT);
    assert!(d.posts().is_empty());
    assert_eq!(d.stored("card-1").await.state, CardState::Declined);
}

#[tokio::test]
async fn failed_send_leaves_the_card_open() {
    let n = navi_lab().await.with_card(Channel::Chat).await;
    n.graph.answer(
        "POST",
        SAM_CHAT_POST,
        500,
        json!({"error": {"code": "InternalServerError", "message": "Thursday"}}),
    );
    let r = n.approve(SPONSOR_OID, "card-1", None).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    assert!(!r.body.contains("Thursday"), "{}", r.body);
    assert_eq!(n.stored("card-1").await.state, CardState::Open);
    // Graph is back: the approve goes through.
    n.graph.answer("POST", SAM_CHAT_POST, 201, json!({"id": "1"}));
    assert_eq!(n.approve(SPONSOR_OID, "card-1", None).await.status, StatusCode::OK);
    assert_eq!(n.posts().len(), 2);
}

#[tokio::test]
async fn decline_removes_the_hold() {
    testutil::log_lines();
    // The draft is only text on the card: the hold is all there is to remove.
    let n = navi_lab().await.with_card(Channel::Mail).await;
    let r = n.decline(SPONSOR_OID, "card-1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json()["state"], "declined");
    let held = n.graph_calls("DELETE", HOLD_1);
    assert_eq!(held.len(), 1, "{:?}", n.graph.calls());
    assert!(n.navi_tokens().contains(&held[0].bearer));
    assert_eq!(n.graph.calls().len(), 1, "{:?}", n.graph.calls());
    assert!(n.obo_forms().is_empty());
    assert_eq!(n.stored("card-1").await.state, CardState::Declined);
    let audit = format!("audit ember=navi card=card-1 sponsor={SPONSOR_OID} decision=declined channel=mail");
    assert!(testutil::log_lines().iter().any(|l| l.contains(&audit)));
    // Already gone (Sam deleted it himself): still declined.
    let n = navi_lab().await.with_card(Channel::Mail).await;
    n.graph.answer("DELETE", HOLD_1, 404, json!({"error": {"code": "ErrorItemNotFound"}}));
    assert_eq!(n.decline(SPONSOR_OID, "card-1").await.status, StatusCode::OK);
    assert_eq!(n.stored("card-1").await.state, CardState::Declined);
    // Graph failing: 502, and the card stays Open to decline again.
    let n = navi_lab().await.with_card(Channel::Mail).await;
    n.graph.answer("DELETE", HOLD_1, 503, json!({"error": {"code": "ServiceUnavailable"}}));
    assert_eq!(n.decline(SPONSOR_OID, "card-1").await.status, StatusCode::BAD_GATEWAY);
    assert_eq!(n.stored("card-1").await.state, CardState::Open);
    // A chat card: the same.
    let c = navi_lab().await.with_card(Channel::Chat).await;
    assert_eq!(c.decline(SPONSOR_OID, "card-1").await.status, StatusCode::OK);
    assert_eq!(c.graph.calls().len(), 1, "{:?}", c.graph.calls());
    assert_eq!(c.graph_calls("DELETE", HOLD_1).len(), 1);
}

#[tokio::test]
async fn edit_then_approve_sends_edited_text() {
    // In a chat, the edited text is what's posted.
    let c = navi_lab().await.with_card(Channel::Chat).await;
    let r = c.approve(SPONSOR_OID, "card-1", Some(json!({"text": "  12:30, then?\n"}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let posted = c.posts();
    assert_eq!(posted.len(), 1, "{:?}", c.graph.calls());
    assert_eq!(posted[0].body["body"], json!({"contentType": "text", "content": "12:30, then?"}));
    assert_eq!(c.stored("card-1").await.draft, Some(Draft::Chat { text: "12:30, then?".into() }));
    // In mail too, from either mailbox.
    let m = navi_lab().await.with_card(Channel::Mail).await;
    assert_eq!(m.approve(SPONSOR_OID, "card-1", Some(json!({"text": "12:30?"}))).await.status, StatusCode::OK);
    assert_eq!(m.sends()[0].body["message"]["body"]["content"], "12:30?");
    assert_eq!(m.stored("card-1").await.draft, Some(Draft::Mail { text: "12:30?".into() }));
    let i = navi_lab().await.with_inbox_card().await;
    assert_eq!(i.approve(SPONSOR_OID, "card-1", Some(json!({"text": "12:30?"}))).await.status, StatusCode::OK);
    assert_eq!(i.sends()[0].body["comment"], "12:30?");
    // An empty or unknown edit is refused before anything happens.
    let e = navi_lab().await.with_card(Channel::Chat).await;
    for body in [json!({"text": "  "}), json!({"txt": "x"}), json!({"text": "x".repeat(8001)})] {
        assert_eq!(e.approve(SPONSOR_OID, "card-1", Some(body)).await.status, StatusCode::BAD_REQUEST);
    }
    assert!(e.graph.calls().is_empty());
}

#[tokio::test]
async fn approve_pins_what_the_sponsor_saw() {
    let n = navi_lab().await.with_card(Channel::Chat).await;
    let listed = n.person_call(Some(SPONSOR_OID), "GET", "/link/ember/cards", None).await.json();
    let seen = listed[0]["draft_hash"].as_str().unwrap().to_string();
    // Jamie writes again; Navi wakes and rewrites the draft before Sam clicks Approve.
    n.tool("navi", "navi_draft_reply", json!({"text": "Friday instead, and cc pat."})).await.unwrap();
    for body in [json!({"seen": seen}), json!({"seen": seen, "text": "Thursday 12:00 works."})] {
        let r = n.approve(SPONSOR_OID, "card-1", Some(body)).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
        assert_eq!(r.json()["error"], "the draft changed since you looked");
    }
    assert!(n.posts().is_empty());
    assert_eq!(n.stored("card-1").await.state, CardState::Open);
    // `seen` is required.
    for body in ["{}", r#"{"text": "x"}"#, ""] {
        let approval = n.approval(SPONSOR_OID);
        let r = approve_call(&n.lab.broker, "card-1", &botabot(SPONSOR_OID), Some(&approval), body.into()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.body);
    }
    // Listed again, Sam sees the new text, and approves that.
    let listed = n.person_call(Some(SPONSOR_OID), "GET", "/link/ember/cards", None).await.json();
    assert_eq!(listed[0]["draft_text"], "Friday instead, and cc pat.");
    let seen = listed[0]["draft_hash"].clone();
    assert_eq!(n.approve(SPONSOR_OID, "card-1", Some(json!({"seen": seen}))).await.status, StatusCode::OK);
    assert_eq!(n.posts().len(), 1);
}

#[tokio::test]
async fn approve_of_an_unrecorded_mail_text_needs_an_edit() {
    let n = navi_lab().await.with_card(Channel::Mail).await;
    let card = n.stored("card-1").await;
    let blank = Card { draft: Some(Draft::Mail { text: String::new() }), ..card };
    n.lab.broker.put_card(&blank).await.unwrap();
    let listed = n.person_call(Some(SPONSOR_OID), "GET", "/link/ember/cards", None).await.json();
    assert_eq!(listed[0]["draft_text"], Value::Null);
    let r = n.approve(SPONSOR_OID, "card-1", None).await;
    assert_eq!(
        (r.status, r.json()["error"].clone()),
        (StatusCode::CONFLICT, json!("open the draft and edit it before approving"))
    );
    assert!(n.graph.calls().is_empty());
    // With an edit it's sent: the edited text.
    let r = n.approve(SPONSOR_OID, "card-1", Some(json!({"seen": listed[0]["draft_hash"], "text": "Thursday?"}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(n.sends().len(), 1);
    assert_eq!(n.sends()[0].body["message"]["body"]["content"], "Thursday?");
}

#[tokio::test]
async fn card_of_an_ember_with_a_new_sponsor_is_refused() {
    let n = navi_lab().await.with_card(Channel::Mail).await;
    let card = n.stored("card-1").await;
    n.lab.broker.put_card(&Card { sponsor_oid: JAMIE_OID.into(), ..card }).await.unwrap();
    assert_eq!(n.approve(JAMIE_OID, "card-1", None).await.status, StatusCode::CONFLICT);
    assert_eq!(n.decline(JAMIE_OID, "card-1").await.status, StatusCode::CONFLICT);
    assert!(n.graph.calls().is_empty());
    assert!(n.obo_forms().is_empty());
}

#[tokio::test]
async fn approve_survives_a_caller_hanging_up() {
    let n = navi_lab().await.with_card(Channel::Chat).await;
    n.graph.delay("POST", SAM_CHAT_POST, Duration::from_millis(400));
    // The app gives up while the post is in flight.
    let gave_up = tokio::time::timeout(Duration::from_millis(250), n.approve(SPONSOR_OID, "card-1", None)).await;
    assert!(gave_up.is_err(), "answered before the post finished");
    for _ in 0..40 {
        if n.stored("card-1").await.state == CardState::Approved {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(n.stored("card-1").await.state, CardState::Approved);
    assert_eq!(n.posts().len(), 1);
    // A decline that's dropped still finishes too.
    let d = navi_lab().await.with_card(Channel::Mail).await;
    d.graph.delay("DELETE", HOLD_1, Duration::from_millis(400));
    assert!(tokio::time::timeout(Duration::from_millis(150), d.decline(SPONSOR_OID, "card-1")).await.is_err());
    for _ in 0..40 {
        if d.stored("card-1").await.state == CardState::Declined {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(d.stored("card-1").await.state, CardState::Declined);
}

#[tokio::test]
async fn approve_sends_where_the_request_points_under_the_lock() {
    // The sponsor's Inbox copy takes the request over while the approve waits for the thread's
    // lock: the reply goes from Sam's Inbox, to the message there.
    let n = navi_lab().await.with_card(Channel::Mail).await;
    let lock = n.lab.broker.ember_locks.get("navi:conv-1");
    let held = lock.lock().await;
    let (b, body) = (n.lab.broker.clone(), n.approve_body("card-1", None).await);
    let (token, approval) = (n.sign_in(SPONSOR_OID), n.approval(SPONSOR_OID));
    let approving =
        tokio::spawn(async move { approve_call(&b, "card-1", &token, Some(&approval), body.to_string()).await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(n.sends().is_empty());
    let r = crate::ember_store::Request {
        source: Source::SponsorInbox,
        message_id: "sam-msg-1".into(),
        ..jamies_request("session-navi", Channel::Mail)
    };
    n.lab.broker.put_request(&r).await.unwrap();
    drop(held);
    assert_eq!(approving.await.unwrap().status, StatusCode::OK);
    let sends = n.sends();
    assert_eq!(sends.len(), 1, "{:?}", n.graph.calls());
    assert_eq!(sends[0].path, SAM_REPLY);
}

#[tokio::test]
async fn a_sending_card_keeps_its_thread_session() {
    let l = source_lab().await;
    assert_eq!(l.wake_mail("msg-1", "conv-1").await, 202);
    l.n.tool("navi", "navi_ask_sponsor", json!({"summary": "Lunch Thursday?"})).await.unwrap();
    let mut card = l.n.lab.broker.cards().await.unwrap().remove(0);
    // A send may be in flight (or the broker died mid-send): the thread isn't settled.
    card.state = CardState::Sending;
    l.n.lab.broker.put_card(&card).await.unwrap();
    assert!(!l.n.lab.broker.thread_settled("navi", "conv-1").await.unwrap());
    assert_eq!(l.wake_mail("msg-2", "conv-1").await, 202);
    assert_eq!(l.gateway.creates().len(), 1, "a fresh session while a send may be in flight");
    // Dismissed: settled; the next message is a fresh session.
    card.state = CardState::Dismissed;
    l.n.lab.broker.put_card(&card).await.unwrap();
    assert!(l.n.lab.broker.thread_settled("navi", "conv-1").await.unwrap());
    assert_eq!(l.wake_mail("msg-3", "conv-1").await, 202);
    assert_eq!(l.gateway.creates().len(), 2);
}

#[tokio::test]
async fn tools_refuse_a_thread_whose_card_is_sending() {
    let n = navi_lab().await.with_card(Channel::Mail).await;
    n.set_state("card-1", CardState::Sending).await;
    // Jamie writes again in the thread: a new request, the same session.
    let r = crate::ember_store::Request { id: "req-2".into(), ..jamies_request("session-navi", Channel::Mail) };
    n.lab.broker.put_request(&r).await.unwrap();
    let before = n.stored("card-1").await;
    let calls = [
        ("navi_draft_reply", json!({"text": "Friday?"})),
        ("navi_hold", json!({"start": "2026-12-28T12:00:00Z", "end": "2026-12-28T13:00:00Z", "title": "Lunch"})),
        ("navi_ask_sponsor", json!({"summary": "Friday?"})),
    ];
    for (tool, args) in calls {
        let e = n.tool("navi", tool, args).await.unwrap_err();
        assert_eq!(e, crate::ember_tools::MAYBE_SENT_TOOL, "{tool}");
    }
    // No second card, the Sending one unchanged, nothing in Graph.
    let cards = n.lab.broker.cards().await.unwrap();
    assert_eq!(cards, vec![before]);
    assert!(n.graph.calls().iter().all(|c| c.method == "GET"), "{:?}", n.graph.calls());
}

#[tokio::test]
async fn approve_follows_a_request_moved_to_another_thread() {
    // Two clicks, with the sponsor's Inbox copy taking the request over (to `sam-conv-1`) between
    // them: the first waited on the old thread's lock, the second takes the new one. Still once.
    let n = navi_lab().await.with_card(Channel::Mail).await;
    n.graph.delay("POST", SAM_REPLY, Duration::from_millis(300));
    let old = n.lab.broker.ember_locks.get("navi:conv-1");
    let held = old.lock().await;
    let click = |n: &NaviLab| {
        let b = n.lab.broker.clone();
        let (token, approval) = (n.sign_in(SPONSOR_OID), n.approval(SPONSOR_OID));
        async move {
            let seen = crate::ember_cards::draft_hash(&b.card("card-1").await.unwrap().unwrap());
            let body = json!({"seen": seen}).to_string();
            approve_call(&b, "card-1", &token, Some(&approval), body).await
        }
    };
    let first = tokio::spawn(click(&n));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let moved = crate::ember_store::Request {
        source: Source::SponsorInbox,
        message_id: "sam-msg-1".into(),
        thread: "sam-conv-1".into(),
        ..jamies_request("session-navi", Channel::Mail)
    };
    n.lab.broker.put_request(&moved).await.unwrap();
    drop(held);
    let second = tokio::spawn(click(&n));
    let (a, b) = (first.await.unwrap(), second.await.unwrap());
    let mut statuses = [a.status, b.status];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT], "{} / {}", a.body, b.body);
    assert_eq!(n.sends().len(), 1, "{:?}", n.graph.calls());
    // A request that keeps moving: 409 "try again" after a few tries, nothing sent.
    let m = navi_lab().await.with_card(Channel::Chat).await;
    let mut held = m.lab.broker.ember_locks.get("navi:conv-1").lock_owned().await;
    let going = tokio::spawn(click(&m));
    tokio::time::sleep(Duration::from_millis(100)).await;
    for i in 2..5 {
        // Moved on while the approve waits: it finds the key changed each time it gets a lock.
        let thread = format!("conv-{i}");
        let next = m.lab.broker.ember_locks.get(&format!("navi:{thread}")).lock_owned().await;
        let r = crate::ember_store::Request { thread, ..jamies_request("session-navi", Channel::Chat) };
        m.lab.broker.put_request(&r).await.unwrap();
        drop(std::mem::replace(&mut held, next));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let r = tokio::time::timeout(Duration::from_secs(5), going).await.expect("the approve gave up").unwrap();
    drop(held);
    assert_eq!((r.status, r.json()["error"].clone()), (StatusCode::CONFLICT, json!("try again")), "{}", r.body);
    assert!(m.sends().is_empty());
    assert_eq!(m.stored("card-1").await.state, CardState::Open);
}

#[tokio::test]
async fn approve_never_replies_to_the_sponsor() {
    let n = navi_lab().await.with_card(Channel::Chat).await;
    let r =
        crate::ember_store::Request { sender_oid: SPONSOR_OID.into(), ..jamies_request("session-navi", Channel::Chat) };
    n.lab.broker.put_request(&r).await.unwrap();
    let r = n.approve(SPONSOR_OID, "card-1", None).await;
    assert_eq!((r.status, r.json()["error"].clone()), (StatusCode::CONFLICT, json!("can't reply to yourself")));
    assert!(n.obo_forms().is_empty());
    assert!(n.graph.calls().is_empty());
    assert_eq!(n.stored("card-1").await.state, CardState::Open);
}

// --- R6: mail answers shown to the person, not given to the assistant ------------------------

impl Lab {
    /// `POST /shown` on the internal taint API, as delegate-mcp sends it.
    async fn show(&self, session: &str, owner: &str, text: &str) -> Reply {
        self.taint_api(
            "/shown",
            json!({"session": session, "owner_oid": owner, "agent": "kagent/mail", "caller": "kagent/assistant", "text": text}),
        )
        .await
    }

    async fn shown_list(&self, oid: &str, session: &str) -> Reply {
        let q: String = url::form_urlencoded::byte_serialize(session.as_bytes()).collect();
        self.link("GET", &format!("/link/shown?session={q}"), Some(&botabot(oid))).await
    }

    async fn use_shown(&self, oid: &str, id: &str) -> Reply {
        self.link("POST", &format!("/link/shown/{id}/use"), Some(&botabot(oid))).await
    }
}

/// A store whose taint writes fail (the Kubernetes API refusing), for "Use this".
#[derive(Default)]
struct FailTaint(MemoryStore);

impl LinkStore for FailTaint {
    async fn get(&self, oid: &str) -> anyhow::Result<Option<Link>> {
        self.0.get(oid).await
    }
    async fn put(&self, link: &Link) -> anyhow::Result<()> {
        self.0.put(link).await
    }
    async fn delete(&self, oid: &str) -> anyhow::Result<()> {
        self.0.delete(oid).await
    }
    async fn taint(&self, _: &str, _: Option<&str>) -> anyhow::Result<()> {
        anyhow::bail!("the API server refused")
    }
    async fn is_tainted(&self, session: &str) -> anyhow::Result<bool> {
        self.0.is_tainted(session).await
    }
    async fn taints(&self) -> anyhow::Result<Vec<crate::store::TaintRecord>> {
        self.0.taints().await
    }
    async fn untaint(&self, name: &str) -> anyhow::Result<()> {
        self.0.untaint(name).await
    }
    async fn count(&self, session: &str, add: crate::Counts) -> anyhow::Result<bool> {
        self.0.count(session, add).await
    }
    async fn counts(&self, session: &str) -> anyhow::Result<Option<crate::Counts>> {
        self.0.counts(session).await
    }
    async fn put_record(&self, kind: &str, id: &str, record: &Value) -> anyhow::Result<()> {
        self.0.put_record(kind, id, record).await
    }
    async fn get_record(&self, kind: &str, id: &str) -> anyhow::Result<Option<Value>> {
        self.0.get_record(kind, id).await
    }
    async fn records(&self, kind: &str) -> anyhow::Result<Vec<Value>> {
        self.0.records(kind).await
    }
    async fn entries(&self, kind: &str) -> anyhow::Result<Vec<(String, Value)>> {
        self.0.entries(kind).await
    }
    async fn delete_record(&self, kind: &str, id: &str) -> anyhow::Result<()> {
        self.0.delete_record(kind, id).await
    }
}

/// "Use this" taints the pinned session (persisted, as `/taint` does) and only then gives the
/// text; while it isn't used the session stays untainted. If the taint can't be recorded, no text.
#[tokio::test]
async fn use_this_taints_before_answering() {
    let lab = lab().await;
    let r = lab.show("session-assist", "oid-a", "Your boss wrote at 9 mail-text-marker").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let id = r.json()["id"].as_str().expect("an id").to_string();
    assert!(id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
    // Shown, not used: the session is still untainted.
    let status = lab.taint_api("/taint/status", json!({"session": "session-assist"})).await;
    assert_eq!(status.json(), json!({"tainted": false}));
    let list = lab.shown_list("oid-a", "session-assist").await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    let blocks = list.json();
    assert_eq!(blocks.as_array().unwrap().len(), 1, "{blocks}");
    assert_eq!(blocks[0]["id"], id);
    assert_eq!(blocks[0]["agent"], "kagent/mail");
    assert_eq!(blocks[0]["text"], "Your boss wrote at 9 mail-text-marker");
    assert!(blocks[0]["created"].as_str().unwrap().ends_with('Z'), "{blocks}");
    assert_eq!(blocks[0].as_object().unwrap().len(), 4, "only id, agent, text, created: {blocks}");

    let r = lab.use_shown("oid-a", &id).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json(), json!({"text": "Your boss wrote at 9 mail-text-marker"}));
    // Tainted, in the store (a restart keeps it), with the session's agent for the sweep.
    assert!(lab.broker.store().is_tainted("session-assist").await.unwrap());
    let records = lab.broker.store().taints().await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].agent.as_deref(), Some("kagent/assistant"));
    let status = lab.taint_api("/taint/status", json!({"session": "session-assist"})).await;
    assert_eq!(status.json(), json!({"tainted": true}));
    assert!(!testutil::log_lines().iter().any(|l| l.contains("mail-text-marker")), "the text is never logged");

    // The taint can't be recorded: 502 and no text; nothing is marked.
    let b = Broker::new(
        lab.broker.config().clone(),
        Identity::new(&lab.kagent, &lab.sa_file, ISSUER),
        EntraVerifier::new(ISSUER, &format!("{}/keys", lab.entra_url)),
        FailTaint::default(),
    )
    .unwrap();
    let body =
        json!({"session": "session-assist", "owner_oid": "oid-a", "agent": "kagent/mail", "text": "secret-text"});
    let r = send(crate::taint_router(b.clone()), "POST", "/shown", None, body.to_string()).await;
    let id = r.json()["id"].as_str().expect("an id").to_string();
    let r =
        send(link_router(b.clone()), "POST", &format!("/link/shown/{id}/use"), Some(&botabot("oid-a")), String::new())
            .await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    assert!(!r.body.contains("secret-text"), "{}", r.body);
    assert!(!b.store().is_tainted("session-assist").await.unwrap());
    let status = send(
        crate::taint_router(b.clone()),
        "POST",
        "/taint/status",
        None,
        json!({"session": "session-assist"}).to_string(),
    )
    .await;
    assert_eq!(status.json(), json!({"tainted": false}));
}

/// A block is its owner's only: another person lists none of it and can't use it (404, as for an
/// unknown id), and nothing is tainted by their try.
#[tokio::test]
async fn shown_blocks_are_the_owners_only() {
    let lab = lab().await;
    let id = lab.show("session-assist", "oid-a", "for a only").await.json()["id"].as_str().unwrap().to_string();
    let list = lab.shown_list("oid-b", "session-assist").await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert_eq!(list.json(), json!([]));
    let r = lab.use_shown("oid-b", &id).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert!(!r.body.contains("for a only"));
    assert_eq!(lab.use_shown("oid-a", "0123456789abcdef0123456789abcdef").await.status, StatusCode::NOT_FOUND);
    assert_eq!(lab.use_shown("oid-a", "../x").await.status, StatusCode::NOT_FOUND);
    assert!(!lab.broker.store().is_tainted("session-assist").await.unwrap());
    // Another session's list doesn't carry it; no sign-in, or an agent's token, gets nothing.
    assert_eq!(lab.shown_list("oid-a", "session-other").await.json(), json!([]));
    let r = lab.link("GET", "/link/shown?session=session-assist", None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let agent = signed_in_with("oid-a", json!({"azp": ASSIST_ID}));
    let r = lab.link("POST", &format!("/link/shown/{id}/use"), Some(&agent)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(!lab.broker.store().is_tainted("session-assist").await.unwrap());
}

/// `POST /shown` takes only a well-formed block, a capped text, and keeps the newest blocks per
/// session.
#[tokio::test]
async fn shown_blocks_are_checked_and_capped() {
    let lab = lab().await;
    let ok = json!({"session": "session-assist", "owner_oid": "oid-a", "agent": "kagent/mail", "text": "t"});
    let with = |k: &str, v: Value| {
        let mut b = ok.clone();
        b[k] = v;
        b
    };
    for bad in [
        with("session", json!("")),
        with("session", json!("x".repeat(300))),
        with("owner_oid", json!("")),
        with("owner_oid", json!("-")),
        with("agent", json!("mail")),
        with("caller", json!("not an agent")),
        with("text", json!("")),
        json!({"session": "s"}),
    ] {
        let r = lab.taint_api("/shown", bad.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}: {}", r.body);
    }
    let r = lab.taint_api("/shown", with("text", json!("x".repeat(crate::shown::MAX_TEXT_BYTES + 1)))).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.body);
    let mut ids = Vec::new();
    for n in 0..crate::shown::MAX_PER_SESSION + 2 {
        let r = lab.taint_api("/shown", with("text", json!(format!("answer {n}")))).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        ids.push(r.json()["id"].as_str().unwrap().to_string());
    }
    let list = lab.shown_list("oid-a", "session-assist").await.json();
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), crate::shown::MAX_PER_SESSION);
    assert_eq!(list[0]["text"], "answer 2", "the oldest go first");
    assert_eq!(list.last().unwrap()["text"], format!("answer {}", crate::shown::MAX_PER_SESSION + 1));
    assert_eq!(lab.use_shown("oid-a", &ids[0]).await.status, StatusCode::NOT_FOUND, "a dropped block is gone");
}
