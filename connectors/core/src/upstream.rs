//! The HTTP client policy for every upstream call from every connector.
//!
//! - **No redirects.** A 3xx is returned as it is (and [`Upstream::get_json`] makes it an
//!   `Upstream` error), so a credential-bearing request is never re-sent anywhere else.
//! - **Timeouts:** connect 5 s, total 15 s; [`Upstream::with_timeouts`] changes them.
//! - **Body cap:** 16 MiB by default; past it the call fails with `response too large`.
//! - **https only,** unless the base URL came from an explicit `*_BASE_URL` override
//!   ([`Upstream::from_env`], [`Upstream::with_override`]): tests and the parity stub use http.
//! - **Auth** ([`UpstreamAuth`]) is added as a header after the request is built: never in the URL
//!   or query, so never in an error string (reqwest's error text names the URL).
//! - **Logging:** one `info` line per call with the connector, method, path, status, latency and
//!   size. Never headers, never the query, never a body.
//! - **User-Agent:** `botabot-connector/<crate> <version>`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

use crate::{ConnectorError, Secret, lenient};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY: usize = 16 * 1024 * 1024;

/// How a call authenticates to the upstream. Chosen per call, so a connector can send a static
/// key (Polygon) or the caller's own delegated token (Graph mail).
#[derive(Clone, Debug)]
pub enum UpstreamAuth {
    None,
    /// `Authorization: Bearer <secret>`.
    Bearer(Secret),
    /// `<name>: <secret>`, for an API that wants its key in its own header.
    Header(&'static str, Secret),
}

/// An upstream reply as it came: any status (3xx included), the headers, and the body as text
/// (lossy UTF-8), read up to the cap.
#[derive(Clone, Debug)]
pub struct UpstreamResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub text: String,
}

impl UpstreamResponse {
    /// `Retry-After` in seconds, when it is given as a number.
    pub fn retry_after(&self) -> Option<u64> {
        self.headers.get("retry-after")?.to_str().ok()?.trim().parse().ok()
    }
}

/// An upstream API at one base URL, with the client policy above. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Upstream {
    client: reqwest::Client,
    crate_name: Arc<str>,
    base: Arc<str>,
    version: Arc<str>,
    connect: Duration,
    total: Duration,
    max_body: usize,
}

impl Upstream {
    /// An upstream at `base_url`, which must be `https`. `crate_name` names the connector in the
    /// User-Agent and the log line.
    pub fn new(crate_name: &str, base_url: &str) -> anyhow::Result<Upstream> {
        Upstream::build(crate_name, base_url, false)
    }

    /// An upstream at a base URL taken from an explicit override (a `*_BASE_URL` variable, a test
    /// stub): `http` is allowed as well as `https`.
    pub fn with_override(crate_name: &str, base_url: &str) -> anyhow::Result<Upstream> {
        Upstream::build(crate_name, base_url, true)
    }

    /// The base URL from `var` when it is set and not blank (an override: `http` allowed),
    /// otherwise `default` (`https` required).
    pub fn from_env(crate_name: &str, var: &str, default: &str) -> anyhow::Result<Upstream> {
        match std::env::var(var) {
            Ok(v) if !v.trim().is_empty() => Upstream::with_override(crate_name, v.trim()),
            _ => Upstream::new(crate_name, default),
        }
    }

    fn build(crate_name: &str, base_url: &str, allow_http: bool) -> anyhow::Result<Upstream> {
        let url = reqwest::Url::parse(base_url).map_err(|e| anyhow!("invalid base URL {base_url:?}: {e}"))?;
        match url.scheme() {
            "https" => {}
            "http" if allow_http => {}
            other => bail!(
                "base URL {base_url:?} must be https (got {other}); http only through an explicit *_BASE_URL override"
            ),
        }
        if url.host_str().is_none() || url.query().is_some() || url.fragment().is_some() {
            bail!("base URL {base_url:?} must be scheme://host[:port][/path], with no query or fragment");
        }
        let mut up = Upstream {
            client: reqwest::Client::new(),
            crate_name: crate_name.into(),
            base: base_url.trim_end_matches('/').into(),
            version: env!("CARGO_PKG_VERSION").into(),
            connect: CONNECT_TIMEOUT,
            total: TOTAL_TIMEOUT,
            max_body: MAX_BODY,
        };
        up.client = up.client();
        Ok(up)
    }

    fn client(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(self.connect)
            .timeout(self.total)
            .user_agent(format!("botabot-connector/{} {}", self.crate_name, self.version))
            .build()
            .expect("reqwest client")
    }

    /// The connector's own version in the User-Agent (default: connector-core's).
    pub fn with_version(mut self, version: &str) -> Upstream {
        self.version = version.into();
        self.client = self.client();
        self
    }

    pub fn with_timeouts(mut self, connect: Duration, total: Duration) -> Upstream {
        (self.connect, self.total) = (connect, total);
        self.client = self.client();
        self
    }

    pub fn with_max_body(mut self, bytes: usize) -> Upstream {
        self.max_body = bytes;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// `GET <base><path>?<query>` with `headers` and `auth`. Any status comes back as a response;
    /// only transport failures (`Unreachable`), the body cap (`Upstream{msg: "response too
    /// large"}`) and an unusable header or path (`Invalid`) are errors. `path` must start with `/`;
    /// check anything spliced into it first ([`crate::validate::path_segment`]).
    pub async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
        headers: &[(&str, &str)],
        auth: &UpstreamAuth,
    ) -> Result<UpstreamResponse, ConnectorError> {
        if !path.starts_with('/') {
            return Err(ConnectorError::Invalid(format!("upstream path must start with /: {path:?}")));
        }
        let mut header_map = HeaderMap::new();
        for (name, value) in headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| ConnectorError::Invalid(format!("invalid header name {name:?}")))?;
            let value = HeaderValue::from_str(value)
                .map_err(|_| ConnectorError::Invalid(format!("invalid value for header {name}")))?;
            header_map.insert(name, value);
        }
        let unusable = || ConnectorError::Invalid("the upstream credential is not a valid header value".into());
        match auth {
            UpstreamAuth::None => {}
            UpstreamAuth::Bearer(secret) => {
                header_map
                    .insert(reqwest::header::AUTHORIZATION, secret.header_value(Some("Bearer")).ok_or_else(unusable)?);
            }
            UpstreamAuth::Header(name, secret) => {
                let name = HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| ConnectorError::Invalid(format!("invalid header name {name:?}")))?;
                header_map.insert(name, secret.header_value(None).ok_or_else(unusable)?);
            }
        }

        let started = Instant::now();
        let url = format!("{}{path}", self.base);
        let result = self.fetch(&url, query, header_map).await;
        let latency_ms = started.elapsed().as_millis();
        let (status, bytes) = match &result {
            Ok(r) => (r.status.to_string(), r.text.len()),
            Err(ConnectorError::Unreachable(_)) => ("unreachable".to_string(), 0),
            Err(ConnectorError::Upstream { status, .. }) => (format!("{status}-too-large"), 0),
            Err(_) => ("error".to_string(), 0),
        };
        log::info!(
            "upstream connector={} method=GET path={path} status={status} latency_ms={latency_ms} bytes={bytes}",
            self.crate_name
        );
        result
    }

    async fn fetch(
        &self,
        url: &str,
        query: &[(&str, String)],
        headers: HeaderMap,
    ) -> Result<UpstreamResponse, ConnectorError> {
        let unreachable = |e: reqwest::Error| ConnectorError::Unreachable(e.to_string());
        let mut resp = self.client.get(url).query(query).headers(headers).send().await.map_err(unreachable)?;
        let status = resp.status().as_u16();
        let too_large = || ConnectorError::Upstream { status, msg: "response too large".into() };
        if resp.content_length().is_some_and(|len| len > self.max_body as u64) {
            return Err(too_large());
        }
        let headers = resp.headers().clone();
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(unreachable)? {
            if body.len() + chunk.len() > self.max_body {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(UpstreamResponse { status, headers, text: String::from_utf8_lossy(&body).into_owned() })
    }

    /// [`Upstream::get`], then: a 2xx is its JSON body (an empty body is `null`); 401 is
    /// `Unauthorized`; 429 is `RateLimited` with the upstream's `Retry-After`; anything else is
    /// `Upstream{status, msg}`, with the upstream's own message ([`lenient::error_message`]).
    pub async fn get_json(
        &self,
        path: &str,
        query: &[(&str, String)],
        headers: &[(&str, &str)],
        auth: &UpstreamAuth,
    ) -> Result<Value, ConnectorError> {
        let resp = self.get(path, query, headers, auth).await?;
        let status = resp.status;
        match status {
            200..=299 if resp.text.trim().is_empty() => Ok(Value::Null),
            200..=299 => serde_json::from_str(&resp.text)
                .map_err(|_| ConnectorError::Upstream { status, msg: "response is not JSON".into() }),
            401 => Err(ConnectorError::Unauthorized(lenient::error_message(&lenient::parse_body(&resp.text)))),
            429 => Err(ConnectorError::RateLimited { retry_after: resp.retry_after() }),
            _ => {
                Err(ConnectorError::Upstream { status, msg: lenient::error_message(&lenient::parse_body(&resp.text)) })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_log;
    use axum::extract::{Request, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use std::sync::Mutex;

    /// What a stub saw: (path, every header as `name: value`) per request.
    type Seen = Arc<Mutex<Vec<(String, Vec<String>)>>>;

    /// A local upstream. Routes: `/ok` JSON, `/big` 100 bytes, `/slow` (2 s), `/redirect` (302 to
    /// `/target` on the same host), `/away?to=<url>` (302 to that URL), `/target`, `/401`, `/429`,
    /// `/404`, `/empty`, `/text`.
    async fn stub() -> (String, Seen) {
        let seen: Seen = Arc::default();
        async fn handle(State(seen): State<Seen>, req: Request) -> Response {
            let path = req.uri().path().to_string();
            let headers = req.headers().iter().map(|(k, v)| format!("{k}: {}", v.to_str().unwrap_or("?"))).collect();
            seen.lock().unwrap().push((path.clone(), headers));
            let query = req.uri().query().unwrap_or("").to_string();
            match path.as_str() {
                "/ok" => (StatusCode::OK, r#"{"a":1}"#).into_response(),
                "/big" => (StatusCode::OK, "x".repeat(100)).into_response(),
                "/slow" => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    (StatusCode::OK, "{}").into_response()
                }
                "/redirect" => (StatusCode::FOUND, [("location", "/target")], "").into_response(),
                "/away" => {
                    let to = query.strip_prefix("to=").unwrap_or("").to_string();
                    (StatusCode::FOUND, [("location", to)], "").into_response()
                }
                "/target" => (StatusCode::OK, r#"{"reached":true}"#).into_response(),
                "/401" => {
                    (StatusCode::UNAUTHORIZED, r#"{"error":{"code":"InvalidAuthenticationToken","message":"expired"}}"#)
                        .into_response()
                }
                "/429" => {
                    (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "7")], r#"{"error":"slow down"}"#).into_response()
                }
                "/404" => (StatusCode::NOT_FOUND, r#"{"message":"no such thing"}"#).into_response(),
                "/empty" => StatusCode::NO_CONTENT.into_response(),
                "/text" => (StatusCode::OK, "<html>").into_response(),
                _ => (StatusCode::NOT_FOUND, "{}").into_response(),
            }
        }
        let app = axum::Router::new().fallback(handle).with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    fn up(base: &str) -> Upstream {
        Upstream::with_override("core-test", base).unwrap()
    }

    fn paths(seen: &Seen) -> Vec<String> {
        seen.lock().unwrap().iter().map(|(p, _)| p.clone()).collect()
    }

    fn header(seen: &Seen, i: usize, name: &str) -> Option<String> {
        let prefix = format!("{name}: ");
        seen.lock().unwrap()[i].1.iter().find_map(|h| h.strip_prefix(&prefix).map(str::to_string))
    }

    #[tokio::test]
    async fn upstream_per_call_bearer_is_sent_and_never_logged() {
        test_log::install();
        let (base, seen) = stub().await;
        let auth = UpstreamAuth::Bearer(Secret::new("tok-123".into()));
        let got = up(&base).get_json("/ok", &[("q", "per-call-bearer".into())], &[], &auth).await.unwrap();
        assert_eq!(got, serde_json::json!({"a":1}));
        assert_eq!(header(&seen, 0, "authorization").as_deref(), Some("Bearer tok-123"));
        let logs = test_log::lines();
        assert!(logs.iter().any(|l| l.contains("connector=core-test") && l.contains("path=/ok")), "{logs:?}");
        for l in &logs {
            assert!(!l.contains("tok-123"), "token logged: {l}");
            assert!(!l.to_ascii_lowercase().contains("authorization"), "header logged: {l}");
            assert!(!l.contains("per-call-bearer"), "query logged: {l}");
        }
    }

    #[tokio::test]
    async fn bearer_is_trimmed_and_header_auth_works() {
        let (base, seen) = stub().await;
        let u = up(&base);
        u.get("/ok", &[], &[], &UpstreamAuth::Bearer(Secret::new("parity-key\n".into()))).await.unwrap();
        u.get("/ok", &[], &[("prefer", "x")], &UpstreamAuth::Header("x-api-key", Secret::new(" k ".into())))
            .await
            .unwrap();
        u.get("/ok", &[], &[], &UpstreamAuth::None).await.unwrap();
        assert_eq!(header(&seen, 0, "authorization").as_deref(), Some("Bearer parity-key"));
        assert_eq!(header(&seen, 1, "x-api-key").as_deref(), Some("k"));
        assert_eq!(header(&seen, 1, "prefer").as_deref(), Some("x"));
        assert_eq!(header(&seen, 2, "authorization"), None);
        let ua = header(&seen, 0, "user-agent").unwrap();
        assert_eq!(ua, format!("botabot-connector/core-test {}", env!("CARGO_PKG_VERSION")));
        let u = u.with_version("9.9.9");
        u.get("/ok", &[], &[], &UpstreamAuth::None).await.unwrap();
        assert_eq!(header(&seen, 3, "user-agent").as_deref(), Some("botabot-connector/core-test 9.9.9"));
    }

    #[tokio::test]
    async fn redirect_same_host_is_not_followed() {
        let (base, seen) = stub().await;
        let auth = UpstreamAuth::Bearer(Secret::new("k".into()));
        let r = up(&base).get("/redirect", &[], &[], &auth).await.unwrap();
        assert_eq!(r.status, 302);
        let e = up(&base).get_json("/redirect", &[], &[], &auth).await.unwrap_err();
        assert!(matches!(e, ConnectorError::Upstream { status: 302, .. }), "{e:?}");
        assert_eq!(paths(&seen), ["/redirect", "/redirect"], "the redirect target got no request");
    }

    #[tokio::test]
    async fn redirect_to_another_host_is_not_followed() {
        let (base, seen) = stub().await;
        let (other, other_seen) = stub().await;
        let to = [("to", format!("{other}/target"))];
        let e =
            up(&base).get_json("/away", &to, &[], &UpstreamAuth::Bearer(Secret::new("k".into()))).await.unwrap_err();
        assert!(matches!(e, ConnectorError::Upstream { status: 302, .. }), "{e:?}");
        assert_eq!(paths(&seen), ["/away"]);
        assert!(paths(&other_seen).is_empty(), "the other host got a request");
    }

    #[tokio::test]
    async fn total_timeout_fires() {
        let (base, _) = stub().await;
        let u = up(&base).with_timeouts(Duration::from_secs(5), Duration::from_millis(200));
        let started = Instant::now();
        let e = u.get("/slow", &[], &[], &UpstreamAuth::None).await.unwrap_err();
        assert!(matches!(e, ConnectorError::Unreachable(_)), "{e:?}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn connect_timeout_fires() {
        // 10.255.255.1 is unroutable: the SYN goes nowhere, so only the connect timeout ends the
        // call (a host with no route at all fails even sooner; either way it can't take 30 s).
        let u = Upstream::with_override("core-test", "http://10.255.255.1:81")
            .unwrap()
            .with_timeouts(Duration::from_millis(200), Duration::from_secs(30));
        let started = Instant::now();
        let e = u.get("/", &[], &[], &UpstreamAuth::None).await.unwrap_err();
        assert!(matches!(e, ConnectorError::Unreachable(_)), "{e:?}");
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn body_cap() {
        let (base, _) = stub().await;
        let e = up(&base).with_max_body(10).get("/big", &[], &[], &UpstreamAuth::None).await.unwrap_err();
        assert_eq!(e, ConnectorError::Upstream { status: 200, msg: "response too large".into() });
        let r = up(&base).with_max_body(100).get("/big", &[], &[], &UpstreamAuth::None).await.unwrap();
        assert_eq!(r.text.len(), 100);
    }

    #[tokio::test]
    async fn key_is_not_in_error_text_or_logs() {
        test_log::install();
        let auth = UpstreamAuth::Bearer(Secret::new("sekret-key-77".into()));
        let e = up("http://127.0.0.1:1").get("/unreachable-key-test", &[], &[], &auth).await.unwrap_err();
        let ConnectorError::Unreachable(detail) = &e else { panic!("{e:?}") };
        assert!(!detail.contains("sekret-key-77"), "{detail}");
        assert!(!format!("{e:?}").contains("sekret-key-77"));
        assert!(test_log::lines().iter().any(|l| l.contains("path=/unreachable-key-test status=unreachable")));
        assert!(test_log::lines().iter().all(|l| !l.contains("sekret-key-77")));
        assert!(!format!("{auth:?}").contains("sekret-key-77"));
    }

    #[tokio::test]
    async fn get_json_maps_statuses() {
        let (base, _) = stub().await;
        let u = up(&base);
        let j = |p: &'static str| {
            let u = u.clone();
            async move { u.get_json(p, &[], &[], &UpstreamAuth::None).await }
        };
        assert_eq!(j("/401").await, Err(ConnectorError::Unauthorized("expired".into())));
        assert_eq!(j("/429").await, Err(ConnectorError::RateLimited { retry_after: Some(7) }));
        assert_eq!(j("/404").await, Err(ConnectorError::Upstream { status: 404, msg: "no such thing".into() }));
        assert_eq!(j("/empty").await, Ok(Value::Null));
        assert_eq!(j("/text").await, Err(ConnectorError::Upstream { status: 200, msg: "response is not JSON".into() }));
    }

    #[test]
    fn plain_http_needs_an_explicit_override() {
        assert!(Upstream::new("t", "http://127.0.0.1:9000").is_err());
        assert!(Upstream::new("t", "https://api.polygon.io").is_ok());
        assert!(Upstream::with_override("t", "http://stub:9000").is_ok());
        assert!(Upstream::with_override("t", "ftp://stub").is_err());
        assert!(Upstream::new("t", "https://h/?q=1").is_err());
        assert_eq!(
            Upstream::new("t", "https://graph.microsoft.com/").unwrap().base_url(),
            "https://graph.microsoft.com"
        );
        // SAFETY: test-owned variable names only.
        unsafe { std::env::set_var("CONNECTOR_CORE_TEST_BASE_URL", "http://stub:9000") };
        assert_eq!(
            Upstream::from_env("t", "CONNECTOR_CORE_TEST_BASE_URL", "https://x").unwrap().base_url(),
            "http://stub:9000"
        );
        assert_eq!(
            Upstream::from_env("t", "CONNECTOR_CORE_TEST_UNSET_URL", "https://x").unwrap().base_url(),
            "https://x"
        );
        assert!(Upstream::from_env("t", "CONNECTOR_CORE_TEST_UNSET_URL", "http://x").is_err());
    }

    #[tokio::test]
    async fn path_must_be_absolute() {
        let e = up("http://127.0.0.1:1").get("x", &[], &[], &UpstreamAuth::None).await.unwrap_err();
        assert!(matches!(e, ConnectorError::Invalid(_)));
    }
}
