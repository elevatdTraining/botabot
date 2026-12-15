//! charts-mcp: one MCP tool, `show_chart`, over StreamableHTTP at `0.0.0.0:8080/mcp`, and
//! `/healthz`. It validates a chart and answers "shown" or "invalid: ..."; the desktop app draws
//! the chart from the tool call's arguments. No upstream, no secrets, nothing stored.

use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    charts_mcp::init_logging();
    let shutdown = CancellationToken::new();
    let app = charts_mcp::app(shutdown.clone());
    connector_core::serve("charts-mcp", "0.0.0.0:8080", app, shutdown).await
}
