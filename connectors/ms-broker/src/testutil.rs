//! Test helpers: a fake Entra tenant (its own RSA key, served as a JWKS like Entra's), token
//! minting, local axum stubs, and a logger that captures every record.

use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::traits::PublicKeyParts;
use serde_json::{Value, json};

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
/// and returns everything logged so far. Tests run in parallel: filter by something unique.
pub fn log_lines() -> Vec<String> {
    static CAPTURE: OnceLock<&'static Capture> = OnceLock::new();
    let capture = CAPTURE.get_or_init(|| {
        let c: &'static Capture = Box::leak(Box::new(Capture(Mutex::new(Vec::new()))));
        let _ = log::set_logger(c);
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
/// status 16 otherwise); ListSessions (which must carry `sa_token`) lists every session.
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
    let list = move |headers: HeaderMap| {
        let sessions = sessions.clone();
        async move {
            if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some(&format!("Bearer {sa_token}")) {
                return (StatusCode::OK, grpc_frame(&[], 16));
            }
            let mut reply = Vec::new();
            for s in &sessions {
                reply = pb::put_bytes(reply, 1, &pb::put_str(pb::put_str(Vec::new(), 1, &s.session), 2, &s.creator));
            }
            (StatusCode::OK, grpc_frame(&reply, 0))
        }
    };
    spawn(
        axum::Router::new()
            .route("/api/kagent.api.v1.AgentIdentityService/ResolveAgentIdentity", post(resolve))
            .route("/api/kagent.api.v1.SessionService/ListSessions", post(list)),
    )
    .await
}

/// A fake Entra token endpoint for the Agent ID exchange, and a fake IMDS. Every token it issues
/// is unique and recorded, every request it sees is kept (in order).
#[derive(Default)]
pub struct FakeAgentEntra {
    /// The forms the token endpoint received, in order.
    pub requests: Mutex<Vec<std::collections::HashMap<String, String>>>,
    /// T1 -> the agent identity it was issued for (`fmi_path`).
    pub t1s: Mutex<std::collections::HashMap<String, String>>,
    /// IMDS tokens issued.
    pub imds: Mutex<Vec<String>>,
    /// Agent identities with no delegated permission grant: their OBO fails with AADSTS65001.
    pub no_consent: Mutex<std::collections::HashSet<String>>,
    /// Every secret that passed through (IMDS tokens, T1s, OBO tokens).
    pub secrets: Mutex<Vec<String>>,
}

pub const BLUEPRINT: &str = "blueprint-app-id";
pub const UAMI: &str = "uami-client-id";
pub const JWT_BEARER: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";

impl FakeAgentEntra {
    fn issue(&self, prefix: &str) -> String {
        let mut s = self.secrets.lock().unwrap();
        let t = format!("{prefix}-{}-{}", s.len(), now());
        s.push(t.clone());
        t
    }

    /// The `grant_type` of each token request, in order.
    pub fn grants(&self) -> Vec<String> {
        self.requests.lock().unwrap().iter().map(|f| f.get("grant_type").cloned().unwrap_or_default()).collect()
    }
}

/// Serves the fake tenant's token endpoint at `/{tenant}/oauth2/v2.0/token` and IMDS at
/// `/metadata/identity/oauth2/token`, both on one base URL. User tokens are `user-<oid>`; an OBO
/// token is `obo-<n>-…` and recorded as issued for (agent identity, oid, scope) in `requests`.
pub async fn fake_agent_entra(tenant: &str) -> (String, std::sync::Arc<FakeAgentEntra>) {
    use axum::http::{HeaderMap, StatusCode};
    use std::collections::HashMap;
    use std::sync::Arc;
    let fake = Arc::new(FakeAgentEntra::default());
    let imds = {
        let fake = fake.clone();
        move |headers: HeaderMap, axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
            let fake = fake.clone();
            async move {
                assert_eq!(headers.get("metadata").and_then(|v| v.to_str().ok()), Some("true"));
                assert_eq!(q.get("api-version").map(String::as_str), Some("2018-02-01"));
                assert_eq!(q.get("resource").map(String::as_str), Some("api://AzureADTokenExchange"));
                assert_eq!(q.get("client_id").map(String::as_str), Some(UAMI));
                let t = fake.issue("imds");
                fake.imds.lock().unwrap().push(t.clone());
                axum::Json(json!({"access_token": t, "expires_in": "86399", "token_type": "Bearer"}))
            }
        }
    };
    let token = {
        let fake = fake.clone();
        move |axum::Form(form): axum::Form<HashMap<String, String>>| {
            let fake = fake.clone();
            async move {
                fake.requests.lock().unwrap().push(form.clone());
                let bad = |e: &str, code: u32| {
                    (
                        StatusCode::BAD_REQUEST,
                        axum::Json(
                            json!({"error": e, "error_description": format!("AADSTS{code}: no"), "error_codes": [code]}),
                        ),
                    )
                };
                let get = |k: &str| form.get(k).map(String::as_str).unwrap_or("");
                if get("client_assertion_type") != JWT_BEARER || form.contains_key("client_secret") {
                    return bad("invalid_client", 7000216);
                }
                match get("grant_type") {
                    "client_credentials" => {
                        if get("client_id") != BLUEPRINT
                            || get("scope") != "api://AzureADTokenExchange/.default"
                            || !fake.imds.lock().unwrap().iter().any(|t| t == get("client_assertion"))
                            || get("fmi_path").is_empty()
                        {
                            return bad("invalid_client", 700027);
                        }
                        let t1 = fake.issue("t1");
                        fake.t1s.lock().unwrap().insert(t1.clone(), get("fmi_path").to_string());
                        (
                            StatusCode::OK,
                            axum::Json(json!({"access_token": t1, "expires_in": 3599, "token_type": "Bearer"})),
                        )
                    }
                    "urn:ietf:params:oauth:grant-type:jwt-bearer" => {
                        // Slow enough that concurrent callers overlap.
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        let agent = get("client_id");
                        if fake.t1s.lock().unwrap().get(get("client_assertion")).map(String::as_str) != Some(agent) {
                            return bad("invalid_client", 700024);
                        }
                        if get("requested_token_use") != "on_behalf_of"
                            || !get("assertion").starts_with("user-")
                            || get("scope").is_empty()
                        {
                            return bad("invalid_request", 50027);
                        }
                        if fake.no_consent.lock().unwrap().contains(agent) {
                            return bad("invalid_grant", 65001);
                        }
                        let t = fake.issue(&format!("obo-{agent}-{}", get("assertion")));
                        (
                            StatusCode::OK,
                            axum::Json(json!({"access_token": t, "expires_in": 3599, "token_type": "Bearer"})),
                        )
                    }
                    _ => bad("unsupported_grant_type", 70003),
                }
            }
        }
    };
    let app = axum::Router::new()
        .route("/metadata/identity/oauth2/token", axum::routing::get(imds))
        .route(&format!("/{tenant}/oauth2/v2.0/token"), axum::routing::post(token));
    (spawn(app).await, fake)
}
