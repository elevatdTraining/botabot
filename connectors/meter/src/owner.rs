//! Who owns a conversation: kagent's `/mcp` `get_session`, through the Entra-checked `kagent`
//! gateway, with the caller's own `Authorization` header (as delegate-mcp's `owns_child`). kagent
//! shows a person only their own sessions, so a session it returns with the same id is theirs.
//! meter holds no kagent credential and is not on the controller's trusted-proxy list.
//!
//! Any failure (unreachable, non-2xx, a JSON-RPC error, `isError`, another id) is "not owned":
//! callers answer it like a missing id. The token is never logged.

use std::time::{Duration, Instant};

use anyhow::Result;
use axum::http::HeaderValue;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CALL_TIMEOUT: Duration = Duration::from_secs(15);
/// `get_session` with one turn capped at 4 KiB stays far below this.
const MAX_REPLY_BYTES: usize = 256 * 1024;

/// A session kagent showed the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Lowercased.
    pub id: String,
    /// `namespace/name`, as kagent gives it (may be empty).
    pub agent: String,
    /// Unix seconds, when kagent gave a parseable RFC 3339 time.
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
}

/// The `kagent` gateway's `/mcp`.
#[derive(Clone)]
pub struct Kagent {
    url: String,
    client: reqwest::Client,
}

impl Kagent {
    /// `base` is the `kagent` gateway (e.g. `http://kagent.agentgateway-system:8083`), without
    /// `/mcp`. The client follows no redirects and uses no proxy from the environment (the
    /// person's token must not go elsewhere).
    pub fn new(base: &str) -> Result<Kagent> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(CALL_TIMEOUT)
            .build()?;
        Ok(Kagent { url: format!("{}/mcp", base.trim_end_matches('/')), client })
    }

    /// The session `ctx` (a lowercase id) as kagent shows it to the holder of `auth`, or `None`
    /// when kagent doesn't show it (or answers for another id, or fails).
    pub async fn session(&self, auth: &HeaderValue, ctx: &str) -> Option<Session> {
        let mut auth = auth.clone();
        auth.set_sensitive(true);
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "get_session", "arguments": {"session_id": ctx, "last_turns": 1, "max_bytes": 4096}}});
        let started = Instant::now();
        let sent = self
            .client
            .post(&self.url)
            .header(reqwest::header::AUTHORIZATION, auth)
            .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18")
            .json(&body)
            .send()
            .await;
        let status = sent.as_ref().map(|r| r.status().as_u16().to_string()).unwrap_or_else(|_| "unreachable".into());
        log::info!(
            "upstream method=get_session context={ctx} status={status} latency_ms={}",
            started.elapsed().as_millis()
        );
        let resp = sent.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let text = read_capped(resp).await?;
        let found = parse_session(&text);
        if found.as_ref().is_none_or(|s| s.id != ctx) {
            log::info!("get_session context={ctx}: not shown to the caller");
            return None;
        }
        found
    }

    /// Whether the holder of `auth` owns conversation `ctx` (a lowercase id).
    pub async fn owns(&self, auth: &HeaderValue, ctx: &str) -> bool {
        self.session(auth, ctx).await.is_some()
    }
}

async fn read_capped(mut resp: reqwest::Response) -> Option<String> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if buf.len() + chunk.len() > MAX_REPLY_BYTES {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).ok()
}

/// The session in a `tools/call get_session` reply (plain JSON or one SSE `data:` line).
fn parse_session(text: &str) -> Option<Session> {
    let json = text.lines().find_map(|l| l.strip_prefix("data:")).map(str::trim).unwrap_or(text.trim());
    let reply: Value = serde_json::from_str(json).ok()?;
    if reply.get("error").is_some() || reply.pointer("/result/isError").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let s = reply.pointer("/result/structuredContent/session")?;
    let id = s.get("id")?.as_str()?.to_ascii_lowercase();
    let time = |k: &str| {
        s.get(k)
            .and_then(Value::as_str)
            .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok())
            .map(|t| t.unix_timestamp())
    };
    Some(Session {
        id,
        agent: s.get("agent").and_then(Value::as_str).unwrap_or("").to_string(),
        created_at: time("created_at"),
        updated_at: time("updated_at"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_sse_replies() {
        let plain = r#"{"jsonrpc":"2.0","id":1,"result":{"structuredContent":{"session":
            {"id":"01A2-X","agent":"kagent/assistant","created_at":"2026-12-15T10:00:00Z","updated_at":"2026-12-15T10:00:05.123+00:00"}}}}"#;
        let s = parse_session(plain).unwrap();
        assert_eq!(s.id, "01a2-x");
        assert_eq!(s.agent, "kagent/assistant");
        assert_eq!(s.updated_at, Some(s.created_at.unwrap() + 5));
        let sse = format!("event: message\ndata: {}\n\n", plain.replace('\n', ""));
        assert_eq!(parse_session(&sse), Some(s));
    }

    #[test]
    fn errors_are_not_sessions() {
        assert_eq!(parse_session(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"x"}}"#), None);
        assert_eq!(parse_session(r#"{"result":{"isError":true,"structuredContent":{"session":{"id":"a"}}}}"#), None);
        assert_eq!(parse_session(r#"{"result":{"content":[]}}"#), None);
        assert_eq!(parse_session("not json"), None);
    }

    #[test]
    fn bad_times_are_dropped() {
        let s = parse_session(r#"{"result":{"structuredContent":{"session":{"id":"a","updated_at":"yesterday"}}}}"#)
            .unwrap();
        assert_eq!(s.updated_at, None);
    }
}
