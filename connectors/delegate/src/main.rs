//! delegate-mcp: two MCP tools, `ask_agent` and `request_approval`, served over StreamableHTTP at `0.0.0.0:8080/mcp`
//! behind the `delegate` gateway. It holds no credential: each call carries the person's own
//! token for the Botabot server API, which is sent to the `kagent` gateway for that call only and
//! never logged.
//!
//! Config: `DELEGATE_TARGETS` (`caller=target[,target];...`), `TAINTING_TARGETS` (default
//! `kagent/mail`), `KAGENT_URL`, `BROKER_TAINT_URL`, `DELEGATE_TIMEOUT_SECS` (default 300), `APPROVAL_FROM`
//! (default `kagent/assistant`), `APPROVAL_WAIT_SECS` (default 120).

use delegate_mcp::mcp::DelegateServer;
use delegate_mcp::{Config, Delegate};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    delegate_mcp::init_logging();
    let config = Config::from_env()?;
    log::info!(
        "delegate-mcp: targets={:?} tainting={:?} timeout_s={} approval_from={:?} approval_wait_s={}",
        config.targets,
        config.tainting,
        config.timeout.as_secs(),
        config.approval_from,
        config.approval_wait.as_secs()
    );
    let shutdown = CancellationToken::new();
    let app = connector_core::mcp::router(DelegateServer::new(Delegate::new(config)?), shutdown.clone());
    connector_core::serve("delegate-mcp", "0.0.0.0:8080", app, shutdown).await
}
