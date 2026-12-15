//! meter: per-conversation model usage. Three listeners:
//! - `PUBLIC_ADDR` (default `0.0.0.0:8080`): `/usage/{ctx}`, `/conversation-meta/{ctx}`, reached
//!   only through the `kagent` gateway; owner-checked with the caller's own token.
//! - `INGEST_ADDR` (default `0.0.0.0:9101`): OTLP/HTTP `/v1/logs` from the `llm` gateway only.
//! - `INTERNAL_ADDR` (default `0.0.0.0:9102`): `/internal/child` (delegate-mcp) and
//!   `/internal/naming` (namer) only.
//!
//! Environment: `KAGENT_URL` (the `kagent` gateway, required), `METER_CHILD_TOKEN` and
//! `METER_NAMING_TOKEN` (required, from a Secret), `METER_DB` (default `/var/lib/meter/meter.db`),
//! `METER_PRICES` (default `/etc/meter/prices.toml`; a missing file means every model is unpriced),
//! `METER_QUEUE` (batches, default 32; also capped at 64 MiB queued), `RUST_LOG`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use connector_core::secret::Secret;
use connector_core::serve::{init_logging, serve};
use meter::http::{App, internal_router, public_router};
use meter::ingest::{DEFAULT_QUEUE, Ingest};
use meter::owner::Kagent;
use meter::{Prices, Store};
use tokio_util::sync::CancellationToken;

/// How often meter notes that it is up (and turns dropped batches into gaps). Well inside the
/// store's gap slack, so a running meter never looks down.
const HEARTBEAT: Duration = Duration::from_secs(30);

fn env_or(k: &str, default: &str) -> String {
    std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| default.into())
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let kagent_url = std::env::var("KAGENT_URL").context("KAGENT_URL is not set")?;
    let kagent = Kagent::new(kagent_url.trim())?;
    let child_token = Secret::from_env("METER_CHILD_TOKEN")?;
    let naming_token = Secret::from_env("METER_NAMING_TOKEN")?;
    anyhow::ensure!(child_token != naming_token, "METER_CHILD_TOKEN and METER_NAMING_TOKEN must differ");

    let prices_path = env_or("METER_PRICES", "/etc/meter/prices.toml");
    let prices = if std::path::Path::new(&prices_path).exists() {
        Prices::load(prices_path.as_ref())?
    } else {
        log::warn!("meter: no price table at {prices_path}; every model is unpriced");
        Prices::default()
    };
    let store = Arc::new(Store::open(env_or("METER_DB", "/var/lib/meter/meter.db").as_ref())?);
    let run = store.begin_run(now())?;
    let queue: usize = env_or("METER_QUEUE", &DEFAULT_QUEUE.to_string()).parse().context("METER_QUEUE")?;
    let (ingest, rx) = Ingest::channel(queue);
    meter::ingest::spawn_worker(store.clone(), &ingest, rx);
    log::info!("meter: run={run} queue={queue}");

    {
        let (store, ingest) = (store.clone(), ingest.clone());
        tokio::spawn(async move {
            let mut every = tokio::time::interval(HEARTBEAT);
            loop {
                every.tick().await;
                let (store, ingest) = (store.clone(), ingest.clone());
                let beat = tokio::task::spawn_blocking(move || {
                    let t = now();
                    ingest.flush_drops(&store, t);
                    store.heartbeat(run, t)
                })
                .await;
                match beat {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => log::error!("heartbeat failed: {e:#}"),
                    Err(e) => log::error!("heartbeat task failed: {e}"),
                }
            }
        });
    }

    let app = App::new(store, Arc::new(prices), kagent, child_token, naming_token);
    let shutdown = CancellationToken::new();
    // Any listener ending (a signal, or a failure) ends them all.
    let listen = |name: &'static str, addr_var: &str, default: &str, router| {
        let (shutdown, addr) = (shutdown.clone(), env_or(addr_var, default));
        async move {
            let r = serve(name, &addr, router, shutdown.clone()).await;
            shutdown.cancel();
            r
        }
    };
    let (a, b, c) = tokio::join!(
        listen("meter public", "PUBLIC_ADDR", "0.0.0.0:8080", public_router(app.clone())),
        listen("meter ingest", "INGEST_ADDR", "0.0.0.0:9101", meter::ingest::router(ingest)),
        listen("meter internal", "INTERNAL_ADDR", "0.0.0.0:9102", internal_router(app)),
    );
    a.and(b).and(c)
}
