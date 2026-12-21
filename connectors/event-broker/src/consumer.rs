//! Draining the SQS queue into the store. Per message: parse, validate, insert, then delete.

use anyhow::Result;
use events::CloudEvent;

use crate::health::Health;
use crate::store::Store;

pub struct Message {
    pub receipt: String,
    pub body: String,
}

#[allow(async_fn_in_trait)]
pub trait Queue {
    /// Up to a batch of messages; long-polls, so an empty queue returns an empty batch after a wait.
    async fn receive(&self) -> Result<Vec<Message>>;
    async fn delete(&self, receipt: &str) -> Result<()>;
}

/// Receives one batch and handles each message in order; returns how many were handled.
/// A malformed or invalid message is logged (never its body) and deleted. A store error leaves
/// that message on the queue for redelivery, stops the batch and is returned.
pub async fn drain_once<Q: Queue>(q: &Q, store: &Store, health: &Health) -> Result<usize> {
    let batch = q.receive().await?;
    health.record_ok();
    let mut handled = 0;
    for m in batch {
        match serde_json::from_str::<CloudEvent>(&m.body) {
            Err(e) => log::warn!("dropping message that is not a CloudEvent: {}", e.classify_name()),
            Ok(ev) => match ev.validate() {
                Err(e) => log::warn!("dropping invalid event: {e}"),
                Ok(()) => {
                    let new = store.insert(&ev)?;
                    log::info!("{} {} ({})", if new { "stored" } else { "duplicate" }, ev.id, ev.r#type);
                }
            },
        }
        q.delete(&m.receipt).await?;
        handled += 1;
    }
    Ok(handled)
}

trait ClassifyName {
    fn classify_name(&self) -> &'static str;
}

impl ClassifyName for serde_json::Error {
    fn classify_name(&self) -> &'static str {
        use serde_json::error::Category::*;
        match self.classify() {
            Io => "io error",
            Syntax => "not JSON",
            Data => "JSON of the wrong shape",
            Eof => "truncated JSON",
        }
    }
}

/// The real queue: long polling, 10 messages at a time.
pub struct Sqs {
    client: aws_sdk_sqs::Client,
    queue_url: String,
}

impl Sqs {
    pub fn new(client: aws_sdk_sqs::Client, queue_url: String) -> Sqs {
        Sqs { client, queue_url }
    }
}

impl Queue for Sqs {
    async fn receive(&self) -> Result<Vec<Message>> {
        let out = self
            .client
            .receive_message()
            .queue_url(&self.queue_url)
            .wait_time_seconds(20)
            .max_number_of_messages(10)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("sqs receive: {}", aws_sdk_sqs::error::DisplayErrorContext(&e)))?;
        let mut messages = Vec::new();
        for m in out.messages.unwrap_or_default() {
            match (m.receipt_handle, m.body) {
                (Some(receipt), Some(body)) => messages.push(Message { receipt, body }),
                (Some(receipt), None) => {
                    log::warn!("dropping message without a body");
                    self.delete(&receipt).await?;
                }
                (None, _) => log::warn!("skipping message without a receipt handle"),
            }
        }
        Ok(messages)
    }

    async fn delete(&self, receipt: &str) -> Result<()> {
        self.client
            .delete_message()
            .queue_url(&self.queue_url)
            .receipt_handle(receipt)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("sqs delete: {}", aws_sdk_sqs::error::DisplayErrorContext(&e)))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use events::CloudEvent;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        pending: Mutex<Vec<String>>,
        log: Mutex<Vec<String>>,
        next: Mutex<usize>,
    }
    impl Fake {
        fn with(bodies: Vec<String>) -> Fake {
            Fake { pending: Mutex::new(bodies), ..Default::default() }
        }
    }
    impl Queue for Fake {
        async fn receive(&self) -> anyhow::Result<Vec<Message>> {
            self.log.lock().unwrap().push("receive".into());
            let mut p = self.pending.lock().unwrap();
            let n = p.len().min(10);
            let mut next = self.next.lock().unwrap();
            Ok(p.drain(..n)
                .map(|body| {
                    *next += 1;
                    Message { receipt: format!("r{next}"), body }
                })
                .collect())
        }
        async fn delete(&self, receipt: &str) -> anyhow::Result<()> {
            self.log.lock().unwrap().push(format!("delete {receipt}"));
            Ok(())
        }
    }
    fn good(i: usize) -> String {
        let mut e = CloudEvent::new(
            "linear",
            &format!("d{i}"),
            "linear://o".into(),
            "issue",
            "created",
            "2026-12-21T10:00:00Z".into(),
        );
        e.data.title = Some("t".into());
        serde_json::to_string(&e).unwrap()
    }
    fn deletes(f: &Fake) -> usize {
        f.log.lock().unwrap().iter().filter(|l| l.starts_with("delete")).count()
    }

    #[tokio::test]
    async fn invalid_message_is_dropped_not_retried() {
        let h = Health::new(std::time::Duration::from_secs(300));
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("e.db")).unwrap();
        let mut bad = serde_json::from_str::<serde_json::Value>(&good(9)).unwrap();
        bad["specversion"] = "2.0".into();
        let q = Fake::with(vec!["not json".into(), bad.to_string(), good(1)]);
        assert_eq!(drain_once(&q, &s, &h).await.unwrap(), 3);
        assert_eq!(s.list(None, None, 50).unwrap().len(), 1);
        assert_eq!(deletes(&q), 3);
    }

    #[tokio::test]
    async fn store_failure_leaves_message_on_queue() {
        let h = Health::new(std::time::Duration::from_secs(300));
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("e.db");
        drop(Store::open(&p).unwrap());
        let mut perm = std::fs::metadata(&p).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o444);
        std::fs::set_permissions(&p, perm).unwrap();
        let s = Store::open(&p).unwrap();
        let q = Fake::with(vec![good(1), good(2)]);
        assert!(drain_once(&q, &s, &h).await.is_err());
        assert_eq!(deletes(&q), 0);
    }

    #[tokio::test]
    async fn backlog_drains_completely() {
        let h = Health::new(std::time::Duration::from_secs(300));
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("e.db")).unwrap();
        let q = Fake::with((0..250).map(good).collect());
        let mut total = 0;
        loop {
            let n = drain_once(&q, &s, &h).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
        }
        assert_eq!(total, 250);
        assert_eq!(deletes(&q), 250);
        assert_eq!(s.list(None, None, 200).unwrap().len(), 200);
        // Every receive is preceded by all deletes of the batch before it.
        let log = q.log.lock().unwrap();
        let mut deleted = 0;
        for (i, l) in log.iter().enumerate() {
            if l.starts_with("delete") {
                deleted += 1;
            } else if i > 0 {
                assert_eq!(deleted % 10, 0, "receive at {i} before the batch's deletes finished");
            }
        }
    }
}
