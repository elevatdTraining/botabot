//! rmcp glue shared by every connector's MCP face. Each connector supplies its own
//! `ServerHandler` (rmcp's `#[tool_router]` needs concrete methods).

use std::sync::Arc;
use std::time::Duration;

use rmcp::ServerHandler;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::ConnectorError;

/// A tool result carrying `value` as pretty JSON text (indented by 2, as the Python servers did).
/// Serialize a struct, not a `serde_json::Value`, when key order matters: a `Value` map sorts keys.
pub fn text_result(value: &impl Serialize) -> CallToolResult {
    let text = serde_json::to_string_pretty(value).expect("tool results serialize");
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// An error as an ordinary tool result, `{"error": "..."}` (agents read it; it isn't `isError`).
pub fn error_result(e: &ConnectorError, service: &str) -> CallToolResult {
    text_result(&e.body(service))
}

/// Sessions close after 30 minutes idle (mcp's `StreamableHTTPSessionManager` default), not rmcp's
/// 5 minutes, which would drop an agent's session during an ordinary pause between calls.
pub fn session_manager() -> LocalSessionManager {
    let mut manager = LocalSessionManager::default();
    manager.session_config.keep_alive = Some(Duration::from_secs(1800));
    manager
}

/// The StreamableHTTP service for `server`. Any Host is accepted (the gateway calls with the
/// cluster service name; the gateway and Substrate egress are the real controls). Cancelling
/// `shutdown` ends every open SSE stream, so graceful shutdown doesn't wait on them.
pub fn mcp_service<S>(server: S, shutdown: CancellationToken) -> StreamableHttpService<S, LocalSessionManager>
where
    S: ServerHandler + Clone + Send + Sync + 'static,
{
    let config = StreamableHttpServerConfig::default()
        .disable_allowed_hosts()
        .with_legacy_session_mode(true)
        .with_cancellation_token(shutdown);
    StreamableHttpService::new(move || Ok(server.clone()), Arc::new(session_manager()), config)
}

/// An axum app serving `server` at `/mcp`.
pub fn router<S>(server: S, shutdown: CancellationToken) -> axum::Router
where
    S: ServerHandler + Clone + Send + Sync + 'static,
{
    axum::Router::new().route_service("/mcp", mcp_service(server, shutdown))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_sessions_last_30_minutes() {
        assert_eq!(session_manager().session_config.keep_alive, Some(Duration::from_secs(1800)));
    }

    #[test]
    fn text_result_is_pretty_json_in_struct_order() {
        #[derive(Serialize)]
        struct S {
            b: u8,
            a: u8,
        }
        let r = text_result(&S { b: 1, a: 2 });
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["content"][0]["text"], "{\n  \"b\": 1,\n  \"a\": 2\n}");
        assert_eq!(r.is_error, Some(false));
    }

    #[test]
    fn error_result_is_an_ordinary_result() {
        let r = error_result(&ConnectorError::Invalid("bad".into()), "x");
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["content"][0]["text"], "{\n  \"error\": \"bad\"\n}");
        assert_eq!(r.is_error, Some(false));
    }
}
