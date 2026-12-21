//! The request logic, free of AWS and Lambda types so it can be tested with fakes.

use std::time::SystemTime;

use events::{CloudEvent, EventSource, GitHub, Linear, Rejected};
use http::HeaderMap;

/// The largest body accepted, in bytes.
pub const MAX_BODY: usize = 1_048_576;

/// Where webhook signing secrets come from.
pub trait SecretSource {
    /// The secret for `kind` (`linear`, `github`); `None` if missing, empty or unreachable.
    async fn get(&self, kind: &str) -> Option<Vec<u8>>;
}

/// Where verified events go.
pub trait EventQueue {
    async fn send(&self, e: &CloudEvent) -> anyhow::Result<()>;
}

/// Handle one request and return the HTTP status. The response body is always empty.
///
/// Order: path, size, secret, verify, normalise, send. One log line per request: path and
/// status, plus event ids and types on success. Never headers, body, signatures or secrets.
pub async fn handle<S: SecretSource, Q: EventQueue>(
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    now: SystemTime,
    secrets: &S,
    queue: &Q,
) -> u16 {
    let (status, detail) = process(path, headers, body, now, secrets, queue).await;
    // The path is logged only when it is one of ours: it is attacker-controlled otherwise.
    let shown = if matches!(path, "/linear" | "/github") { path } else { "(unknown)" };
    if detail.is_empty() {
        log::info!("{shown} {status}");
    } else {
        log::info!("{shown} {status} {detail}");
    }
    status
}

async fn process<S: SecretSource, Q: EventQueue>(
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    now: SystemTime,
    secrets: &S,
    queue: &Q,
) -> (u16, String) {
    let kind = match path {
        "/linear" => "linear",
        "/github" => "github",
        _ => return (404, String::new()),
    };
    if body.len() > MAX_BODY {
        return (413, String::new());
    }
    let secret = match secrets.get(kind).await {
        Some(s) if !s.is_empty() => s,
        _ => return (401, "no secret".into()),
    };
    // Sync, so the source is gone before any await.
    let events = match accept(kind, &secret, headers, body, now) {
        Ok(e) => e,
        Err(Refused::NoSecret) => return (401, "no secret".into()),
        Err(Refused::Delivery(r)) => return (rejection_status(&r), r.to_string()),
    };
    let mut sent = Vec::new();
    for e in &events {
        if let Err(err) = queue.send(e).await {
            log::error!("queue send failed: {err}");
            return (500, String::new());
        }
        sent.push(format!("{} {}", e.id, e.r#type));
    }
    (200, sent.join(", "))
}

fn rejection_status(r: &Rejected) -> u16 {
    match r {
        Rejected::Signature | Rejected::Stale => 401,
        Rejected::Malformed(_) => 400,
    }
}

enum Refused {
    NoSecret,
    Delivery(Rejected),
}

/// Verify then normalise. `new` refuses an empty secret too; that is also a refusal.
fn accept(
    kind: &str,
    secret: &[u8],
    headers: &HeaderMap,
    body: &[u8],
    now: SystemTime,
) -> Result<Vec<CloudEvent>, Refused> {
    let source: Box<dyn EventSource> = match kind {
        "linear" => Box::new(Linear::new(secret).map_err(|_| Refused::NoSecret)?),
        _ => Box::new(GitHub::new(secret).map_err(|_| Refused::NoSecret)?),
    };
    source.verify(headers, body, now).map_err(Refused::Delivery)?;
    source.normalise(headers, body).map_err(Refused::Delivery)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmac::{Hmac, Mac};
    use http::{HeaderName, HeaderValue};
    use sha2::Sha256;
    use std::sync::Mutex;
    use std::time::{Duration, UNIX_EPOCH};

    const LINEAR_ISSUE: &[u8] = include_bytes!("../../events/tests/fixtures/linear-issue-create.json");
    const GH_PING: &[u8] = include_bytes!("../../events/tests/fixtures/github-ping.json");
    const GH_ISSUES: &[u8] = include_bytes!("../../events/tests/fixtures/github-issues-opened.json");

    struct Secrets(Option<Vec<u8>>);
    impl SecretSource for Secrets {
        async fn get(&self, _kind: &str) -> Option<Vec<u8>> {
            self.0.clone()
        }
    }
    #[derive(Default)]
    struct Queue {
        sent: Mutex<Vec<CloudEvent>>,
        fail: bool,
    }
    impl Queue {
        fn sent(&self) -> Vec<CloudEvent> {
            self.sent.lock().unwrap().clone()
        }
    }
    impl EventQueue for Queue {
        async fn send(&self, e: &CloudEvent) -> anyhow::Result<()> {
            if self.fail {
                anyhow::bail!("queue down");
            }
            self.sent.lock().unwrap().push(e.clone());
            Ok(())
        }
    }

    fn secrets() -> Secrets {
        Secrets(Some(b"s3cret".to_vec()))
    }
    fn sign(key: &[u8], body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }
    fn set(m: &mut HeaderMap, name: &'static str, value: &str) {
        m.insert(HeaderName::from_static(name), HeaderValue::from_str(value).unwrap());
    }
    fn linear_headers(key: &[u8], body: &[u8]) -> HeaderMap {
        let mut m = HeaderMap::new();
        set(&mut m, "linear-signature", &sign(key, body));
        set(&mut m, "linear-delivery", "d-1");
        m
    }
    fn github_headers(key: &[u8], body: &[u8], event: &str) -> HeaderMap {
        let mut m = HeaderMap::new();
        set(&mut m, "x-hub-signature-256", &format!("sha256={}", sign(key, body)));
        set(&mut m, "x-github-event", event);
        set(&mut m, "x-github-delivery", "gh-1");
        m
    }
    /// The instant of the Linear fixture's webhookTimestamp.
    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(1_797_847_200_000)
    }

    #[tokio::test]
    async fn signed_linear_issue_is_queued() {
        let q = Queue::default();
        let h = linear_headers(b"s3cret", LINEAR_ISSUE);
        assert_eq!(handle("/linear", &h, LINEAR_ISSUE, now(), &secrets(), &q).await, 200);
        assert_eq!(q.sent().len(), 1);
    }

    #[tokio::test]
    async fn signed_github_issue_is_queued() {
        let q = Queue::default();
        let h = github_headers(b"s3cret", GH_ISSUES, "issues");
        assert_eq!(handle("/github", &h, GH_ISSUES, now(), &secrets(), &q).await, 200);
        assert_eq!(q.sent().len(), 1);
    }

    #[tokio::test]
    async fn forged_is_401_and_queues_nothing() {
        let q = Queue::default();
        let h = linear_headers(b"wrong", LINEAR_ISSUE);
        assert_eq!(handle("/linear", &h, LINEAR_ISSUE, now(), &secrets(), &q).await, 401);
        let h = github_headers(b"wrong", GH_ISSUES, "issues");
        assert_eq!(handle("/github", &h, GH_ISSUES, now(), &secrets(), &q).await, 401);
        assert_eq!(handle("/linear", &HeaderMap::new(), LINEAR_ISSUE, now(), &secrets(), &q).await, 401);
        assert!(q.sent().is_empty());
    }

    #[tokio::test]
    async fn stale_linear_is_401() {
        let q = Queue::default();
        let h = linear_headers(b"s3cret", LINEAR_ISSUE);
        let late = now() + Duration::from_secs(3600);
        assert_eq!(handle("/linear", &h, LINEAR_ISSUE, late, &secrets(), &q).await, 401);
        assert!(q.sent().is_empty());
    }

    #[tokio::test]
    async fn empty_secret_rejects_everything() {
        let q = Queue::default();
        for s in [Secrets(None), Secrets(Some(Vec::new()))] {
            // signed with an empty key, which a source built on an empty secret would accept
            let h = linear_headers(b"", LINEAR_ISSUE);
            assert_eq!(handle("/linear", &h, LINEAR_ISSUE, now(), &s, &q).await, 401);
            let h = github_headers(b"", GH_ISSUES, "issues");
            assert_eq!(handle("/github", &h, GH_ISSUES, now(), &s, &q).await, 401);
        }
        assert!(q.sent().is_empty());
    }

    #[tokio::test]
    async fn unknown_path_is_404() {
        let q = Queue::default();
        let h = linear_headers(b"s3cret", LINEAR_ISSUE);
        for p in ["/other", "/", "", "/linear/x", "/linear/", "/Linear"] {
            assert_eq!(handle(p, &h, LINEAR_ISSUE, now(), &secrets(), &q).await, 404, "{p}");
        }
        assert!(q.sent().is_empty());
    }

    #[tokio::test]
    async fn oversize_body_is_413() {
        let q = Queue::default();
        let big = vec![b'x'; MAX_BODY + 1];
        let h = linear_headers(b"s3cret", &big);
        assert_eq!(handle("/linear", &h, &big, now(), &secrets(), &q).await, 413);
        // exactly at the limit is not too big (it fails later, on content)
        let edge = vec![b'x'; MAX_BODY];
        let h = linear_headers(b"s3cret", &edge);
        assert_ne!(handle("/linear", &h, &edge, now(), &secrets(), &q).await, 413);
        assert!(q.sent().is_empty());
    }

    #[tokio::test]
    async fn malformed_signed_body_is_400() {
        let q = Queue::default();
        // GitHub does not read the body before normalising, so signed junk is malformed
        let body = b"not json";
        let h = github_headers(b"s3cret", body, "issues");
        assert_eq!(handle("/github", &h, body, now(), &secrets(), &q).await, 400);
        assert!(q.sent().is_empty());
    }

    #[tokio::test]
    async fn ignored_event_is_200_and_queues_nothing() {
        let q = Queue::default();
        let h = github_headers(b"s3cret", GH_PING, "ping");
        assert_eq!(handle("/github", &h, GH_PING, now(), &secrets(), &q).await, 200);
        assert!(q.sent().is_empty());
    }

    #[tokio::test]
    async fn queue_failure_is_500_so_the_provider_retries() {
        let q = Queue { fail: true, ..Queue::default() };
        let h = linear_headers(b"s3cret", LINEAR_ISSUE);
        assert_eq!(handle("/linear", &h, LINEAR_ISSUE, now(), &secrets(), &q).await, 500);
    }
}
