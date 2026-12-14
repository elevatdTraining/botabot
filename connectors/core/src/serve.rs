//! Serving a connector: logging setup, the listener, and graceful shutdown on SIGTERM or ctrl-c.

use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

/// `env_logger` from `RUST_LOG`, `info` by default.
pub fn init_logging() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
}

/// Serves `app` on `addr` until SIGTERM or ctrl-c. On a signal it cancels `shutdown` (which the
/// MCP service was built with, so rmcp's open SSE streams end; otherwise graceful shutdown would
/// wait on them until SIGKILL), then waits for in-flight requests.
pub async fn serve(name: &str, addr: &str, app: axum::Router, shutdown: CancellationToken) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    log::info!("{name} listening on {addr}");
    let mut term = signal(SignalKind::terminate())?;
    let cancel = shutdown.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
                _ = cancel.cancelled() => {}
            }
            log::info!("shutting down");
            cancel.cancel();
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn serves_until_cancelled() {
        let token = CancellationToken::new();
        let app = axum::Router::new().route("/x", axum::routing::get(|| async { "ok" }));
        // Find a free port, then serve on it.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let addr = format!("127.0.0.1:{port}");
        let task = tokio::spawn({
            let (addr, token) = (addr.clone(), token.clone());
            async move { serve("t", &addr, app, token).await }
        });
        let url = format!("http://{addr}/x");
        let mut body = String::new();
        for _ in 0..50 {
            if let Ok(r) = reqwest::get(&url).await {
                body = r.text().await.unwrap();
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(body, "ok");
        token.cancel();
        let done = tokio::time::timeout(Duration::from_secs(2), task).await.expect("serve returns after cancel");
        done.unwrap().unwrap();
    }
}
