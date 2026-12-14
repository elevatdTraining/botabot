//! polygon-mcp: a few read-only Polygon.io market-data tools over MCP StreamableHTTP at
//! `0.0.0.0:8080/mcp`. Holds `POLYGON_API_KEY` from its pod env and sends it to Polygon as a
//! Bearer header; nothing in a sandbox ever sees the key. Five tools are offered; the gateway
//! allow-lists four (`polygon_market_status` is withheld there, to prove the gateway refuses a
//! tool the server offers).

mod mcp;

use connector_core::{Secret, Upstream};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    connector_core::serve::init_logging();
    // A missing or blank key stops the server here, so a broken Secret shows as a crash-looping
    // pod rather than as 401s from Polygon.
    let key = Secret::from_env("POLYGON_API_KEY")?;
    let upstream = Upstream::from_env("polygon-mcp", "POLYGON_BASE_URL", "https://api.polygon.io")?
        .with_version(env!("CARGO_PKG_VERSION"));
    let shutdown = CancellationToken::new();
    let app = connector_core::mcp::router(mcp::Polygon::new(upstream, key), shutdown.clone());
    connector_core::serve("polygon-mcp", "0.0.0.0:8080", app, shutdown).await
}
