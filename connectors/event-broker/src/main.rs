use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use event_broker::{Sqs, Store, drain_once, router};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    connector_core::serve::init_logging();
    let queue_url = std::env::var("QUEUE_URL").map_err(|_| anyhow::anyhow!("QUEUE_URL is not set"))?;
    let db_path = PathBuf::from(std::env::var("DB_PATH").unwrap_or_else(|_| "/data/events.db".into()));
    let listen = std::env::var("LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());

    let store = Arc::new(Store::open(&db_path)?);
    let config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let queue = Sqs::new(aws_sdk_sqs::Client::new(&config), queue_url);
    let shutdown = CancellationToken::new();

    let consumer = tokio::spawn({
        let (store, shutdown) = (store.clone(), shutdown.clone());
        async move {
            let mut backoff = Duration::from_secs(1);
            loop {
                let step = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    r = drain_once(&queue, &store) => r,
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

    let served = connector_core::serve("event-broker", &listen, router(store), shutdown.clone()).await;
    shutdown.cancel();
    let _ = tokio::join!(consumer, pruner);
    served
}
