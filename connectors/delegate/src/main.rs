//! delegate-mcp: two MCP tools, `ask_agent` and `request_approval`, served over StreamableHTTP at `0.0.0.0:8080/mcp`
//! behind the `delegate` gateway. It holds no credential: each call carries the person's own
//! token for the Botabot server API, which is sent to the `kagent` gateway for that call only and
//! never logged.
//!
//! Config: `DELEGATE_TARGETS` (`caller=target[,target];...`), `TAINTING_TARGETS` (default
//! `kagent/mail`), `KAGENT_URL`, `BROKER_TAINT_URL`, `DELEGATE_TIMEOUT_SECS` (default 300), `APPROVAL_FROM`
//! (default `kagent/assistant`), `APPROVAL_WAIT_SECS` (default 120), `ANSWER_LIMITS`
//! (`target=chars[,keep-links];...`, default none: every answer strict), `CHILDREN_STORE`
//! (`kubernetes`: keep child conversations in ConfigMaps of the pod's namespace; unset: memory),
//! and `METER_URL` with `METER_CHILD_TOKEN` (meter's internal API, where each new child
//! conversation is reported; unset `METER_URL`: not reported).

use delegate_mcp::mcp::DelegateServer;
use delegate_mcp::{Config, Delegate};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    delegate_mcp::init_logging();
    let config = Config::from_env()?;
    log::info!(
        "delegate-mcp: targets={:?} tainting={:?} limits={:?} timeout_s={} approval_from={:?} approval_wait_s={}",
        config.targets,
        config.tainting,
        config.limits,
        config.timeout.as_secs(),
        config.approval_from,
        config.approval_wait.as_secs()
    );
    match &config.meter {
        Some(m) => log::info!("delegate-mcp: new child conversations reported to {}", m.url),
        None => log::info!("delegate-mcp: METER_URL not set: child conversations aren't reported to meter"),
    }
    let mut delegate = Delegate::new(config)?;
    if std::env::var("CHILDREN_STORE").is_ok_and(|v| v.trim() == "kubernetes") {
        delegate = delegate.with_store(delegate_mcp::children::KubeChildren::in_cluster()?);
        log::info!("delegate-mcp: child conversations kept in ConfigMaps");
        let sweeper = delegate.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(60 * 60));
            loop {
                every.tick().await;
                match sweeper.sweep(delegate_mcp::children::TTL).await {
                    Ok(n) => log::info!("children sweep removed={n}"),
                    Err(e) => log::warn!("children sweep failed: {e:#}"),
                }
            }
        });
    }
    let shutdown = CancellationToken::new();
    let app = connector_core::mcp::router(DelegateServer::new(delegate), shutdown.clone());
    connector_core::serve("delegate-mcp", "0.0.0.0:8080", app, shutdown).await
}
