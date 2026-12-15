//! namer: a short descriptive name for a conversation, from Haiku.
//!
//! `POST /namer` `{"context":"<ctx>","messages":["<first message>","<reply or second message>"]}`
//! with the person's own `Authorization` (it arrives through the Entra-checked `kagent` gateway).
//! - The caller must own `context`: kagent's `/mcp` `get_session` with their token
//!   ([`crate::owner::Kagent::owns`]). A missing, malformed or someone else's id is answered the
//!   same way, `404 {"error":"not found"}`. No bearer token → 401; a malformed body → 400; a body
//!   over [`MAX_BODY_BYTES`] → 413; more than [`IN_FLIGHT`] namings at once → 429.
//! - Otherwise `200 {"name":"<title>"}`, or `200 {"name":null}` when there is no usable name
//!   (blank messages, the model failed or was unreachable, or its reply sanitized to nothing). The
//!   app then keeps the current name. namer only suggests: whether a conversation may be renamed
//!   (never once the person named it) is the app's call, from meter's `/conversation-meta`.
//!
//! The model call goes to the namer-only route of the `llm` gateway ([`Config::llm_url`]) with
//! namer's projected ServiceAccount token, read fresh from [`Config::token_file`] on every call
//! (kubelet rotates it). The person's token never goes there. The body is an Anthropic Messages
//! request with the fixed [`SYSTEM_PROMPT`], `max_tokens` [`MAX_TOKENS`] and no tools; the
//! conversation text goes only in the user turn, capped ([`crate::title::user_turn`]). The reply
//! is used only through [`sanitize_title`].
//!
//! The call's token usage is reported to meter's `/internal/naming` with `METER_NAMING_TOKEN`,
//! fire-and-forget with a short timeout, whether or not a name came out of it.
//!
//! Logs carry ids, counts, statuses and timings only: never message, prompt, reply or title text,
//! and never a token.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use connector_core::secret::Secret;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::owner::Kagent;
use crate::title::{MAX_TOKENS, SYSTEM_PROMPT, sanitize_title, user_turn};
use crate::{is_id, is_model_name};

/// The largest `/namer` request body.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

/// Namings in flight at once; more are refused with 429.
pub const IN_FLIGHT: usize = 8;

/// The Messages API version header sent to the model route.
const ANTHROPIC_VERSION: &str = "2023-06-01";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MODEL_TIMEOUT: Duration = Duration::from_secs(20);
const REPORT_TIMEOUT: Duration = Duration::from_secs(3);
/// A 24-token reply is tiny; anything near this is not a Messages reply.
const MAX_REPLY_BYTES: usize = 64 * 1024;

/// Where namer sends its calls.
pub struct Config {
    /// The namer-only Messages endpoint on the `llm` gateway (full URL, e.g.
    /// `http://llm.agentgateway-system:8080/namer/v1/messages`).
    pub llm_url: String,
    /// namer's projected ServiceAccount token for the model route.
    pub token_file: PathBuf,
    /// The model id (Haiku).
    pub model: String,
    /// meter's internal port (e.g. `http://meter.meter:9102`), without `/internal/naming`.
    pub meter_url: String,
    pub naming_token: Secret,
}

/// The service state. Cheap to clone.
#[derive(Clone)]
pub struct Namer {
    kagent: Kagent,
    cfg: Arc<Config>,
    http: reqwest::Client,
    slots: Arc<Semaphore>,
}

impl Namer {
    pub fn new(kagent: Kagent, cfg: Config) -> Result<Namer> {
        // No redirects (a token must not follow one), no proxy from the environment.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()?;
        Ok(Namer { kagent, cfg: Arc::new(cfg), http, slots: Arc::new(Semaphore::new(IN_FLIGHT)) })
    }
}

fn error(status: StatusCode, msg: &str) -> Response {
    (status, axum::Json(json!({ "error": msg }))).into_response()
}

fn named(name: Option<String>) -> Response {
    axum::Json(json!({ "name": name })).into_response()
}

/// The `Authorization` header when it is `Bearer <non-empty token>`.
fn bearer(headers: &HeaderMap) -> Option<&HeaderValue> {
    headers.get(header::AUTHORIZATION).filter(|v| {
        v.to_str()
            .ok()
            .and_then(|v| v.trim().split_once(' '))
            .is_some_and(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty())
    })
}

#[derive(Deserialize)]
struct NameBody {
    context: String,
    messages: Vec<String>,
}

/// Token counts from a Messages reply's `usage`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Usage {
    model: String,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

/// What the model call gave: the raw reply text (untrusted) and its usage, either possibly absent.
struct Reply {
    text: Option<String>,
    usage: Option<Usage>,
}

/// The first text block and the usage of a Messages reply. `usage.input` is the TOTAL input
/// (uncached + cache reads + cache writes), as meter's records keep it.
fn parse_reply(v: &Value, requested_model: &str) -> Reply {
    let text = v
        .get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| blocks.iter().find(|b| b.get("type").and_then(Value::as_str) == Some("text")))
        .and_then(|b| b.get("text"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let usage = v.get("usage").filter(|u| u.is_object()).map(|u| {
        let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        let (cache_read, cache_write) = (n("cache_read_input_tokens"), n("cache_creation_input_tokens"));
        let model = v.get("model").and_then(Value::as_str).filter(|m| is_model_name(m)).unwrap_or(requested_model);
        Usage {
            model: model.to_string(),
            input: n("input_tokens").saturating_add(cache_read).saturating_add(cache_write),
            output: n("output_tokens"),
            cache_read,
            cache_write,
        }
    });
    Reply { text, usage }
}

async fn read_capped(mut resp: reqwest::Response) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if buf.len() + chunk.len() > MAX_REPLY_BYTES {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    Some(buf)
}

impl Namer {
    /// namer's ServiceAccount token as a header value, read fresh (kubelet rotates the file).
    fn sa_token(&self) -> Option<HeaderValue> {
        let raw = std::fs::read_to_string(&self.cfg.token_file).ok()?;
        let token = Secret::new(raw);
        if token.is_empty() {
            return None;
        }
        token.header_value(Some("Bearer"))
    }

    /// One Messages call. `None` when it couldn't be made or failed; the reasons are logged
    /// without any text.
    async fn call_model(&self, ctx: &str, turn: String) -> Option<Reply> {
        let Some(auth) = self.sa_token() else {
            log::error!("namer context={ctx}: the ServiceAccount token file is missing or empty");
            return None;
        };
        let body = json!({
            "model": self.cfg.model,
            "max_tokens": MAX_TOKENS,
            "system": SYSTEM_PROMPT,
            "messages": [{"role": "user", "content": turn}],
        });
        let started = Instant::now();
        let sent = self
            .http
            .post(&self.cfg.llm_url)
            .timeout(MODEL_TIMEOUT)
            .header(header::AUTHORIZATION, auth)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(&body)
            .send()
            .await;
        let status = sent.as_ref().map(|r| r.status().as_u16().to_string()).unwrap_or_else(|_| "unreachable".into());
        log::info!("upstream model context={ctx} status={status} latency_ms={}", started.elapsed().as_millis());
        let resp = sent.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let bytes = read_capped(resp).await;
        let parsed = bytes.as_deref().and_then(|b| serde_json::from_slice::<Value>(b).ok());
        let Some(v) = parsed else {
            log::warn!("namer context={ctx}: the model reply is not JSON or too large");
            return None;
        };
        Some(parse_reply(&v, &self.cfg.model))
    }

    /// Reports a call's usage to meter in the background; a failure is logged, never retried.
    fn report(&self, ctx: &str, usage: Usage) {
        let (http, cfg, ctx) = (self.http.clone(), self.cfg.clone(), ctx.to_string());
        tokio::spawn(async move {
            let Some(auth) = cfg.naming_token.header_value(Some("Bearer")) else {
                log::error!("namer: METER_NAMING_TOKEN can't be sent as a header");
                return;
            };
            let url = format!("{}/internal/naming", cfg.meter_url.trim_end_matches('/'));
            let body = json!({"context": ctx, "model": usage.model, "input": usage.input, "output": usage.output,
                "cache_read": usage.cache_read, "cache_write": usage.cache_write});
            let sent =
                http.post(url).timeout(REPORT_TIMEOUT).header(header::AUTHORIZATION, auth).json(&body).send().await;
            match sent {
                Ok(r) if r.status().is_success() => {}
                Ok(r) => log::warn!("naming usage report context={ctx} status={}", r.status().as_u16()),
                Err(_) => log::warn!("naming usage report context={ctx} status=unreachable"),
            }
        });
    }
}

/// Logs the request's one line (route, status, id, counts) and passes the response on.
fn done(ctx: &str, counts: &str, resp: Response) -> Response {
    log::info!("request route=/namer status={} context={ctx}{counts}", resp.status().as_u16());
    resp
}

async fn name(State(n): State<Namer>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(auth) = bearer(&headers) else {
        return done("-", "", error(StatusCode::UNAUTHORIZED, "unauthorized"));
    };
    let Some(b) = serde_json::from_slice::<NameBody>(&body).ok().filter(|b| !b.messages.is_empty()) else {
        return done(
            "-",
            "",
            error(StatusCode::BAD_REQUEST, "expected {\"context\": \"<ctx>\", \"messages\": [\"<text>\", ...]}"),
        );
    };
    let ctx = b.context.to_ascii_lowercase();
    if !is_id(&ctx) {
        return done("-", "", error(StatusCode::NOT_FOUND, "not found"));
    }
    if !n.kagent.owns(auth, &ctx).await {
        return done(&ctx, "", error(StatusCode::NOT_FOUND, "not found"));
    }
    let chars: usize = b.messages.iter().map(|m| m.chars().count()).sum();
    let counts = format!(" messages={} chars={chars}", b.messages.len());
    let Some(turn) = user_turn(&b.messages) else {
        return done(&ctx, &counts, named(None));
    };
    let Ok(_slot) = n.slots.clone().try_acquire_owned() else {
        return done(&ctx, &counts, error(StatusCode::TOO_MANY_REQUESTS, "busy"));
    };
    let Some(reply) = n.call_model(&ctx, turn).await else {
        return done(&ctx, &counts, named(None));
    };
    if let Some(usage) = reply.usage {
        n.report(&ctx, usage);
    }
    let title = reply.text.as_deref().and_then(sanitize_title);
    let words = title.as_deref().map_or(0, |t| t.split(' ').count());
    done(&ctx, &format!("{counts} title_words={words}"), named(title))
}

/// The namer's routes.
pub fn router(n: Namer) -> Router {
    Router::new()
        .route("/namer", post(name))
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_counts_total_input() {
        let v = json!({"model": "claude-haiku-5-5", "content": [{"type": "text", "text": "A name"}],
            "usage": {"input_tokens": 10, "output_tokens": 3, "cache_read_input_tokens": 4, "cache_creation_input_tokens": 2}});
        let r = parse_reply(&v, "fallback");
        assert_eq!(r.text.as_deref(), Some("A name"));
        assert_eq!(
            r.usage,
            Some(Usage { model: "claude-haiku-5-5".into(), input: 16, output: 3, cache_read: 4, cache_write: 2 })
        );
    }

    #[test]
    fn odd_replies() {
        let r = parse_reply(&json!({"model": "bad model!", "usage": {"input_tokens": 1}}), "claude-haiku-5-5");
        assert_eq!(r.text, None);
        assert_eq!(r.usage.unwrap().model, "claude-haiku-5-5");
        let r = parse_reply(&json!({"content": "not an array", "usage": "nope"}), "m");
        assert!(r.text.is_none() && r.usage.is_none());
    }
}
