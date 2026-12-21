//! AWS-backed implementations: secrets from Secrets Manager, events to SQS.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use events::CloudEvent;

use crate::handler::{EventQueue, SecretSource};

const CACHE_FOR: Duration = Duration::from_secs(300);

/// Reads each webhook secret from Secrets Manager by ARN and caches it for five minutes.
/// Only successes are cached, so setting a missing secret takes effect at once.
pub struct SecretsManager {
    client: aws_sdk_secretsmanager::Client,
    linear_arn: String,
    github_arn: String,
    cache: Mutex<HashMap<&'static str, (Instant, Vec<u8>)>>,
}

impl SecretsManager {
    pub fn new(client: aws_sdk_secretsmanager::Client, linear_arn: String, github_arn: String) -> Self {
        SecretsManager { client, linear_arn, github_arn, cache: Mutex::new(HashMap::new()) }
    }
}

impl SecretSource for SecretsManager {
    async fn get(&self, kind: &str) -> Option<Vec<u8>> {
        let (key, arn) = match kind {
            "linear" => ("linear", &self.linear_arn),
            "github" => ("github", &self.github_arn),
            _ => return None,
        };
        if let Some((at, v)) = self.cache.lock().ok()?.get(key)
            && at.elapsed() < CACHE_FOR
        {
            return Some(v.clone());
        }
        let out = match self.client.get_secret_value().secret_id(arn).send().await {
            Ok(o) => o,
            Err(e) => {
                log::error!(
                    "secret fetch failed for {key}: {}",
                    aws_sdk_secretsmanager::error::DisplayErrorContext(&e)
                );
                return None;
            }
        };
        let bytes = out.secret_string().filter(|s| !s.is_empty())?.as_bytes().to_vec();
        self.cache.lock().ok()?.insert(key, (Instant::now(), bytes.clone()));
        Some(bytes)
    }
}

/// Sends each event to the SQS queue as its JSON.
pub struct Sqs {
    client: aws_sdk_sqs::Client,
    queue_url: String,
}

impl Sqs {
    pub fn new(client: aws_sdk_sqs::Client, queue_url: String) -> Self {
        Sqs { client, queue_url }
    }
}

impl EventQueue for Sqs {
    async fn send(&self, e: &CloudEvent) -> anyhow::Result<()> {
        let body = serde_json::to_string(e)?;
        self.client
            .send_message()
            .queue_url(&self.queue_url)
            .message_body(body)
            .send()
            .await
            .map_err(|err| anyhow::anyhow!("sqs send: {}", aws_sdk_sqs::error::DisplayErrorContext(&err)))?;
        Ok(())
    }
}
