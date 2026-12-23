//! The in-cluster ingest (`INGEST_ADDR`, default `0.0.0.0:8081`; never on the `/events` listener,
//! which sits behind the admin-only gateway): `POST /ingest` takes one CloudEvent from ms-broker's
//! Graph source. No auth: the network policy lets only ms-broker reach it.
//!
//! Only Microsoft 365 events (`m365:` ids, `dev.botabot.m365.*` types) come in here. Each is
//! validated and stored (202 new, 200 duplicate). A new event whose `subject` is an ember (its
//! registry JSON in `EMBERS_DIR`) that listens for the type wakes it: `POST {MS_BROKER_WAKE_URL}
//! {ember, event}`, in the background, retried 3 times with backoff. A failed wake is logged; the
//! stored event stays.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use events::CloudEvent;
use serde_json::{Value, json};

use crate::store::Store;

/// ms-broker's wake endpoint, in the cluster.
pub const DEFAULT_WAKE_URL: &str = "http://ms-broker.mail.svc.cluster.local:8086/ember/wake";
/// Where the embers' ConfigMaps are mounted, by default.
pub const DEFAULT_EMBERS_DIR: &str = "/etc/embers";
const MAX_BODY: usize = 64 << 10;
const RETRIES: u32 = 3;

/// The embers, by lowercase name, with what each listens for (`mail.received`, `chat.message`).
#[derive(Clone, Debug, Default)]
pub struct Embers(HashMap<String, Vec<String>>);

impl Embers {
    /// Every `<name>.json` in `dir` (keys `name`, `listens`, ...). A missing directory is no
    /// embers; a file that isn't an ember, or whose name isn't its file's, is an error.
    pub fn load(dir: &Path) -> anyhow::Result<Embers> {
        let mut out = HashMap::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Embers::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };
        for entry in entries {
            let path = entry?.path();
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            if path.extension().and_then(|e| e.to_str()) != Some("json") || stem.starts_with('.') {
                continue;
            }
            let v: Value = serde_json::from_slice(&std::fs::read(&path)?)
                .with_context(|| format!("{} is not JSON", path.display()))?;
            let name = v["name"].as_str().unwrap_or("").to_lowercase();
            anyhow::ensure!(name == stem, "{} is for {:?}", path.display(), v["name"]);
            let listens = v["listens"]
                .as_array()
                .map(|l| l.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default();
            out.insert(name, listens);
        }
        Ok(Embers(out))
    }

    pub fn from_pairs(pairs: &[(&str, &[&str])]) -> Embers {
        Embers(pairs.iter().map(|(n, l)| (n.to_string(), l.iter().map(|s| s.to_string()).collect())).collect())
    }

    /// The ember `e` wakes, if any: its subject, when that ember listens for its type.
    fn woken_by(&self, e: &CloudEvent) -> Option<&str> {
        let key = events::m365::listens_key(&e.r#type)?;
        let (name, listens) = self.0.get_key_value(e.subject.as_deref()?)?;
        listens.iter().any(|l| l == key).then_some(name.as_str())
    }
}

/// What `/ingest` needs: the store, the embers, and how to reach ms-broker.
pub struct Ingest {
    pub store: Arc<Store>,
    pub embers: Embers,
    pub wake_url: String,
    /// The first retry's wait; each next one doubles.
    pub backoff: Duration,
    http: reqwest::Client,
}

impl Ingest {
    pub fn new(store: Arc<Store>, embers: Embers, wake_url: String, backoff: Duration) -> anyhow::Result<Ingest> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Ingest { store, embers, wake_url, backoff, http })
    }

    /// Asks ms-broker to wake `ember` with `e`: up to 1 + [`RETRIES`] tries. Only ids in the log.
    async fn wake(&self, ember: &str, e: &CloudEvent) {
        let body = json!({ "ember": ember, "event": e });
        let mut wait = self.backoff;
        for attempt in 0..=RETRIES {
            if attempt > 0 {
                tokio::time::sleep(wait).await;
                wait *= 2;
            }
            match self.http.post(&self.wake_url).json(&body).send().await {
                Ok(r) if r.status().is_success() => {
                    log::info!("woke {ember} for {} (HTTP {})", e.id, r.status().as_u16());
                    return;
                }
                // ms-broker refused it: trying again changes nothing.
                Ok(r) if r.status().is_client_error() => {
                    log::warn!("wake refused: {ember} for {} (HTTP {})", e.id, r.status().as_u16());
                    return;
                }
                Ok(r) => {
                    log::warn!("wake failed: {ember} for {} (HTTP {}), try {}", e.id, r.status().as_u16(), attempt + 1)
                }
                Err(err) => {
                    log::warn!("wake failed: {ember} for {} ({}), try {}", e.id, err.without_url(), attempt + 1)
                }
            }
        }
        log::error!("wake gave up: {ember} for {} (the event is stored)", e.id);
    }
}

pub fn ingest_router(ingest: Arc<Ingest>) -> Router {
    Router::new().route("/ingest", post(take)).layer(axum::extract::DefaultBodyLimit::max(MAX_BODY)).with_state(ingest)
}

fn refuse(status: StatusCode, m: &str) -> Response {
    (status, axum::Json(json!({ "error": m }))).into_response()
}

async fn take(State(ingest): State<Arc<Ingest>>, body: axum::body::Bytes) -> Response {
    let e: CloudEvent = match serde_json::from_slice(&body) {
        Ok(e) => e,
        Err(_) => return refuse(StatusCode::BAD_REQUEST, "not a CloudEvent"),
    };
    if let Err(err) = e.validate() {
        log::warn!("ingest refused an invalid event: {err}");
        return refuse(StatusCode::BAD_REQUEST, &err.to_string());
    }
    if !e.id.starts_with("m365:") || events::m365::listens_key(&e.r#type).is_none() {
        log::warn!("ingest refused {} ({}): only Microsoft 365 events come in here", e.id, e.r#type);
        return refuse(StatusCode::BAD_REQUEST, "only Microsoft 365 events come in here");
    }
    let new = match ingest.store.insert(&e) {
        Ok(n) => n,
        Err(err) => {
            log::error!("ingest store failed for {}: {err:#}", e.id);
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    log::info!("ingest {} {} ({})", if new { "stored" } else { "duplicate" }, e.id, e.r#type);
    if !new {
        return StatusCode::OK.into_response();
    }
    if let Some(ember) = ingest.embers.woken_by(&e).map(String::from) {
        let ingest = ingest.clone();
        tokio::spawn(async move { ingest.wake(&ember, &e).await });
    }
    StatusCode::ACCEPTED.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fake ms-broker wake endpoint: records bodies; answers `fail_first` times with 503.
    #[derive(Default)]
    struct FakeWake {
        bodies: Mutex<Vec<Value>>,
        fail_first: AtomicUsize,
    }

    async fn fake_wake(fail_first: usize) -> (String, Arc<FakeWake>) {
        let fake = Arc::new(FakeWake { fail_first: AtomicUsize::new(fail_first), ..FakeWake::default() });
        let f = fake.clone();
        let app = Router::new().route(
            "/ember/wake",
            post(move |axum::Json(v): axum::Json<Value>| {
                let f = f.clone();
                async move {
                    f.bodies.lock().unwrap().push(v);
                    let left = f.fail_first.load(Ordering::SeqCst);
                    if left > 0 {
                        f.fail_first.store(left - 1, Ordering::SeqCst);
                        return StatusCode::SERVICE_UNAVAILABLE;
                    }
                    StatusCode::ACCEPTED
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/ember/wake", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        (url, fake)
    }

    async fn serve(embers: Embers, wake_url: String) -> (tempfile::TempDir, String, Arc<Store>) {
        let d = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&d.path().join("e.db")).unwrap());
        let ingest = Ingest::new(store.clone(), embers, wake_url, Duration::from_millis(10)).unwrap();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, ingest_router(Arc::new(ingest))).await });
        (d, base, store)
    }

    fn mail(id: &str) -> CloudEvent {
        events::m365::mail_event(
            "navi",
            &json!({"id": id, "subject": "Lunch?", "conversationId": "conv-1", "receivedDateTime": "2026-12-23T10:00:00Z",
                "from": {"emailAddress": {"address": "jamie@insightfullens.com"}}}),
        )
    }

    fn chat(id: &str) -> CloudEvent {
        events::m365::chat_event(
            "navi",
            &json!({"id": "19:c@thread.v2", "lastMessagePreview": {"id": id, "createdDateTime": "2026-12-23T10:00:00Z",
                "from": {"user": {"id": "oid-jamie"}}}}),
            "jamie@insightfullens.com",
        )
    }

    async fn post_event(base: &str, e: &Value) -> u16 {
        reqwest::Client::new().post(format!("{base}/ingest")).json(e).send().await.unwrap().status().as_u16()
    }

    /// Waits up to 2 s for `n` wake calls, then a little more to catch extras.
    async fn wakes(fake: &FakeWake, n: usize) -> Vec<Value> {
        for _ in 0..200 {
            if fake.bodies.lock().unwrap().len() >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        fake.bodies.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn ingest_dedups() {
        let (url, fake) = fake_wake(0).await;
        let embers = Embers::from_pairs(&[("navi", &["mail.received", "chat.message"])]);
        let (_d, base, store) = serve(embers, url).await;
        let e = serde_json::to_value(mail("msg-1")).unwrap();
        assert_eq!(post_event(&base, &e).await, 202);
        assert_eq!(post_event(&base, &e).await, 200);
        let woke = wakes(&fake, 1).await;
        assert_eq!(woke.len(), 1, "{woke:?}");
        assert_eq!(woke[0]["ember"], "navi");
        assert_eq!(woke[0]["event"], e);
        assert!(store.get("m365:navi:msg-1").unwrap().is_some());
    }

    #[tokio::test]
    async fn ingest_wakes_only_listening_ember() {
        let (url, fake) = fake_wake(0).await;
        let embers = Embers::from_pairs(&[("navi", &["mail.received"])]);
        let (_d, base, store) = serve(embers, url).await;
        assert_eq!(post_event(&base, &serde_json::to_value(chat("100")).unwrap()).await, 202);
        // An ember the broker doesn't know.
        let mut other = mail("msg-2");
        other.subject = Some("pip".into());
        assert_eq!(post_event(&base, &serde_json::to_value(other).unwrap()).await, 202);
        assert!(wakes(&fake, 1).await.is_empty());
        // Both are stored all the same.
        assert!(store.get("m365:navi:100").unwrap().is_some());
        assert_eq!(post_event(&base, &serde_json::to_value(mail("msg-3")).unwrap()).await, 202);
        assert_eq!(wakes(&fake, 1).await.len(), 1);
    }

    #[tokio::test]
    async fn ingest_retries_a_failed_wake_and_keeps_the_event() {
        let (url, fake) = fake_wake(2).await;
        let (_d, base, store) = serve(Embers::from_pairs(&[("navi", &["mail.received"])]), url).await;
        assert_eq!(post_event(&base, &serde_json::to_value(mail("msg-1")).unwrap()).await, 202);
        assert_eq!(wakes(&fake, 3).await.len(), 3, "two 503s, then a success");
        // ms-broker down for good: 1 + 3 tries, and the event is still there.
        let (url, fake) = fake_wake(100).await;
        let (_d2, base, store2) = serve(Embers::from_pairs(&[("navi", &["mail.received"])]), url).await;
        assert_eq!(post_event(&base, &serde_json::to_value(mail("msg-9")).unwrap()).await, 202);
        assert_eq!(wakes(&fake, 4).await.len(), 4);
        assert!(store2.get("m365:navi:msg-9").unwrap().is_some());
        assert!(store.get("m365:navi:msg-1").unwrap().is_some());
    }

    #[tokio::test]
    async fn ingest_takes_only_valid_m365_events() {
        let (url, fake) = fake_wake(0).await;
        let (_d, base, store) = serve(Embers::from_pairs(&[("navi", &["mail.received"])]), url).await;
        assert_eq!(post_event(&base, &json!({"not": "an event"})).await, 400);
        let mut linear =
            CloudEvent::new("linear", "d-1", "linear://o".into(), "issue", "created", "2026-12-23T10:00:00Z".into());
        linear.subject = Some("navi".into());
        assert_eq!(post_event(&base, &serde_json::to_value(&linear).unwrap()).await, 400);
        let mut trusted = mail("msg-1");
        trusted.botabotuntrusted = false;
        assert_eq!(post_event(&base, &serde_json::to_value(&trusted).unwrap()).await, 400);
        assert!(wakes(&fake, 1).await.is_empty());
        assert!(store.list(None, None, 50).unwrap().is_empty());
    }

    #[test]
    fn embers_load_from_the_configmaps() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("navi.json"), r#"{"name":"Navi","address":"navi@x","listens":["chat.message"]}"#)
            .unwrap();
        let e = Embers::load(d.path()).unwrap();
        assert_eq!(e.0["navi"], ["chat.message"]);
        assert!(Embers::load(&d.path().join("missing")).unwrap().0.is_empty());
        std::fs::write(d.path().join("pip.json"), r#"{"name":"Navi"}"#).unwrap();
        assert!(Embers::load(d.path()).is_err());
    }
}
