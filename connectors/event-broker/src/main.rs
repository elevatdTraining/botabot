use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use event_broker::{
    DEFAULT_EMBERS_DIR, DEFAULT_WAKE_URL, Embers, Health, Ingest, Sqs, Store, drain_once, ingest_router, router,
};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    connector_core::serve::init_logging();
    let queue_url = std::env::var("QUEUE_URL").map_err(|_| anyhow::anyhow!("QUEUE_URL is not set"))?;
    let db_path = PathBuf::from(std::env::var("DB_PATH").unwrap_or_else(|_| "/data/events.db".into()));
    let listen = std::env::var("LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let env_or = |k: &str, d: &str| {
        std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| d.into())
    };
    // ms-broker's Graph source posts here; never the `/events` listener (behind the admin gateway).
    let ingest_listen = env_or("INGEST_ADDR", "0.0.0.0:8081");
    let embers = Embers::load(std::path::Path::new(&env_or("EMBERS_DIR", DEFAULT_EMBERS_DIR)))?;
    let wake_url = env_or("MS_BROKER_WAKE_URL", DEFAULT_WAKE_URL);

    let store = Arc::new(Store::open(&db_path)?);
    // IMDS is blocked in the cluster, so nothing else supplies a region: default it, env still wins.
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(
            aws_config::meta::region::RegionProviderChain::default_provider()
                .or_else(aws_config::Region::new("us-east-2")),
        )
        // A dead long-poll connection must fail (the poll itself is 20 s) instead of hanging.
        .timeout_config(
            aws_config::timeout::TimeoutConfig::builder().operation_timeout(Duration::from_secs(30)).build(),
        )
        .load()
        .await;
    let queue = Sqs::new(aws_sdk_sqs::Client::new(&config), queue_url);
    // Healthy while a receive has succeeded in the last 5 minutes (also the startup grace).
    let health = Arc::new(Health::new(Duration::from_secs(300)));
    let shutdown = CancellationToken::new();

    let consumer = tokio::spawn({
        let (store, shutdown, health) = (store.clone(), shutdown.clone(), health.clone());
        async move {
            let mut backoff = Duration::from_secs(1);
            loop {
                let step = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    r = drain_once(&queue, &store, &health) => r,
                };
                match step {
                    Ok(_) => backoff = Duration::from_secs(1),
                    Err(e) => {
                        log::error!("queue drain failed, retrying in {backoff:?}: {e:#}");
                        tokio::select! {
                            _ = shutdown.cancelled() => return,
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(60));
                    }
                }
            }
        }
    });
    let pruner = tokio::spawn({
        let (store, shutdown) = (store.clone(), shutdown.clone());
        async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3600));
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tick.tick() => {}
                }
                match store.prune(SystemTime::now()) {
                    Ok(n) if n > 0 => log::info!("pruned {n} events"),
                    Ok(_) => {}
                    Err(e) => log::error!("prune failed: {e:#}"),
                }
            }
        }
    });

    let ingest = Arc::new(Ingest::new(store.clone(), embers, wake_url, Duration::from_secs(1))?);
    // Either listener ending (a signal, or a failure) ends both.
    let run = |name: &'static str, addr: String, app| {
        let shutdown = shutdown.clone();
        async move {
            let r = connector_core::serve(name, &addr, app, shutdown.clone()).await;
            shutdown.cancel();
            r
        }
    };
    let (served, ingested) = tokio::join!(
        run("event-broker", listen, router(store, health)),
        run("event-broker ingest", ingest_listen, ingest_router(ingest)),
    );
    let _ = tokio::join!(consumer, pruner);
    served.and(ingested)
}
