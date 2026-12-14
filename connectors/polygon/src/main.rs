//! polygon-mcp: a few read-only Polygon.io market-data tools over MCP StreamableHTTP at
//! `0.0.0.0:8080/mcp`. Holds `POLYGON_API_KEY` from its pod env and sends it to Polygon as a
//! Bearer header; nothing in a sandbox ever sees the key. Five tools are offered; the gateway
//! allow-lists four (`polygon_market_status` is withheld there, to prove the gateway refuses a
//! tool the server offers).

mod face;

use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let key = std::env::var("POLYGON_API_KEY").unwrap_or_default();
    let base = std::env::var("POLYGON_BASE_URL").unwrap_or_else(|_| "https://api.polygon.io".into());

    let token = CancellationToken::new();
    let app = face::router(face::Polygon::new(base, &key), token.clone());
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
    log::info!("polygon-mcp listening on 0.0.0.0:8080/mcp");

    let mut term = signal(SignalKind::terminate())?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            log::info!("shutting down");
            // End rmcp's open SSE streams, or graceful shutdown waits on them until SIGKILL.
            token.cancel();
        })
        .await?;
    Ok(())
}
