//! Ingestion: the `llm` agentgateway's access-log OTLP export (`POST /v1/logs`, OTLP/HTTP
//! protobuf) on the ingest port (`:9101`).
//!
//! The handler answers `200` at once and queues the body; a worker thread decodes it and stores the
//! records, so the gateway's 10 s export timeout is never reached and model calls never wait on
//! meter. When the bounded queue is full the batch is dropped and counted; the count becomes a gap
//! ([`Store::note_gap`]) at the next [`Ingest::flush_drops`]. A body that doesn't decode is a gap.
//!
//! Per LogRecord (attribute keys from the Task 1 spike):
//! - `jwt.sub` must be `actor/kagent/session-<id>` ([`session_from_subject`]); anything else (the
//!   namer, a missing subject) is skipped: the namer's usage comes through `/internal/naming`.
//! - `gen_ai.operation.name = count_tokens` (or a `count_tokens` path) is skipped.
//! - `gen_ai.usage.input_tokens` (TOTAL input), `.output_tokens`, `.cache_read.input_tokens`,
//!   `.cache_creation.input_tokens`; a record with neither input nor output is skipped.
//! - model: `gen_ai.response.model`, else `gen_ai.request.model`.
//! - `gen_ai.response.id` when it is a valid id, else stored without one.
//! - partial: an `error` attribute (the spike's cut stream), or a stream (it has
//!   `agw.ai.time_to_first_token`) whose record has no `gen_ai.response.finish_reasons`. In the
//!   lab every complete real stream carried finish_reasons (284 of 284 over 96 h, 2026-12-15),
//!   and a real client abort mid-stream had none, no `error`, and output 1 (message_start's
//!   placeholder): its output is undercounted, so the conversation says some usage may be missing.
//!
//! The record body (`"POST /v1/messages 200"`) is never decoded. Logs carry counts only.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use prost::Message as _;
use tokio::sync::mpsc;

use crate::{Store, UsageRecord, is_response_id, session_from_subject};

/// The largest export body accepted. The gateway batches at most 512 records of about 1 KiB.
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Batches waiting for the worker.
pub const DEFAULT_QUEUE: usize = 32;

/// Bytes of queued bodies, at most (with [`MAX_BODY_BYTES`] per body, the batch bound alone would
/// allow 256 MiB).
pub const DEFAULT_QUEUE_BYTES: usize = 64 * 1024 * 1024;

/// The OTLP logs messages meter reads (opentelemetry-proto `logs/v1`, `collector/logs/v1`,
/// `common/v1`). Fields meter doesn't need (resources, scopes, bodies, arrays) aren't declared,
/// so prost skips them.
pub mod otlp {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ExportLogsServiceRequest {
        #[prost(message, repeated, tag = "1")]
        pub resource_logs: Vec<ResourceLogs>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ResourceLogs {
        #[prost(message, repeated, tag = "2")]
        pub scope_logs: Vec<ScopeLogs>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ScopeLogs {
        #[prost(message, repeated, tag = "2")]
        pub log_records: Vec<LogRecord>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct LogRecord {
        #[prost(fixed64, tag = "1")]
        pub time_unix_nano: u64,
        #[prost(message, repeated, tag = "6")]
        pub attributes: Vec<KeyValue>,
        #[prost(fixed64, tag = "11")]
        pub observed_time_unix_nano: u64,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct KeyValue {
        #[prost(string, tag = "1")]
        pub key: String,
        #[prost(message, optional, tag = "2")]
        pub value: Option<AnyValue>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct AnyValue {
        #[prost(oneof = "any_value::Value", tags = "1, 2, 3, 4")]
        pub value: Option<any_value::Value>,
    }

    pub mod any_value {
        #[derive(Clone, PartialEq, prost::Oneof)]
        pub enum Value {
            #[prost(string, tag = "1")]
            StringValue(String),
            #[prost(bool, tag = "2")]
            BoolValue(bool),
            #[prost(int64, tag = "3")]
            IntValue(i64),
            #[prost(double, tag = "4")]
            DoubleValue(f64),
        }
    }
}

use otlp::any_value::Value as Av;

/// What one LogRecord turned into.
#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Usage(UsageRecord),
    /// Not conversation usage (another subject, count_tokens, no usage counts).
    Skipped,
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// One LogRecord, read.
pub fn parse_record(r: &otlp::LogRecord, received_at: i64) -> Parsed {
    let attr = |k: &str| r.attributes.iter().find(|a| a.key == k);
    let has = |k: &str| attr(k).is_some();
    let string = |k: &str| match attr(k).and_then(|a| a.value.as_ref()).and_then(|v| v.value.as_ref()) {
        Some(Av::StringValue(s)) => Some(s.as_str()),
        _ => None,
    };
    let count = |k: &str| match attr(k).and_then(|a| a.value.as_ref()).and_then(|v| v.value.as_ref()) {
        Some(Av::IntValue(n)) => Some((*n).max(0) as u64),
        Some(Av::DoubleValue(d)) if d.is_finite() => Some(d.max(0.0) as u64),
        Some(Av::StringValue(s)) => s.trim().parse().ok(),
        _ => None,
    };

    let Some(session) = string("jwt.sub").and_then(session_from_subject) else { return Parsed::Skipped };
    if string("gen_ai.operation.name") == Some("count_tokens")
        || string("url.path").is_some_and(|p| p.ends_with("/count_tokens"))
    {
        return Parsed::Skipped;
    }
    let (input, output) = (count("gen_ai.usage.input_tokens"), count("gen_ai.usage.output_tokens"));
    if input.is_none() && output.is_none() {
        return Parsed::Skipped;
    }
    let model = string("gen_ai.response.model")
        .filter(|m| !m.is_empty())
        .or(string("gen_ai.request.model"))
        .unwrap_or("unknown")
        .to_string();
    let nanos = if r.time_unix_nano > 0 { r.time_unix_nano } else { r.observed_time_unix_nano };
    let at = if nanos > 0 { (nanos / 1_000_000_000) as i64 } else { received_at };
    let response_id = string("gen_ai.response.id").filter(|id| is_response_id(id)).map(str::to_string);
    let partial = has("error") || (has("agw.ai.time_to_first_token") && !has("gen_ai.response.finish_reasons"));
    Parsed::Usage(UsageRecord {
        session,
        model,
        input: input.unwrap_or(0),
        output: output.unwrap_or(0),
        cache_read: count("gen_ai.usage.cache_read.input_tokens").unwrap_or(0),
        cache_write: count("gen_ai.usage.cache_creation.input_tokens").unwrap_or(0),
        at,
        response_id,
        partial,
    })
}

/// Every LogRecord in an export body; `Err` when the body isn't an `ExportLogsServiceRequest`.
pub fn decode(body: &[u8], received_at: i64) -> Result<Vec<Parsed>, prost::DecodeError> {
    let req = otlp::ExportLogsServiceRequest::decode(body)?;
    Ok(req
        .resource_logs
        .iter()
        .flat_map(|r| &r.scope_logs)
        .flat_map(|s| &s.log_records)
        .map(|r| parse_record(r, received_at))
        .collect())
}

/// Decodes and stores one export body; failures become gaps. Logs counts and ids only.
pub fn store_batch(store: &Store, body: &[u8], received_at: i64) {
    let parsed = match decode(body, received_at) {
        Ok(p) => p,
        Err(_) => {
            log::warn!("ingest batch bytes={} decode=failed", body.len());
            if let Err(e) = store.note_gap(received_at, 1) {
                log::error!("ingest note_gap failed: {e:#}");
            }
            return;
        }
    };
    let (mut stored, mut skipped, mut failed) = (0u64, 0u64, 0u64);
    for p in parsed {
        match p {
            Parsed::Skipped => skipped += 1,
            Parsed::Usage(r) => match store.record(&r) {
                Ok(()) => stored += 1,
                Err(e) => {
                    failed += 1;
                    log::warn!(
                        "ingest record session={} response_id={} failed: {e:#}",
                        r.session,
                        r.response_id.as_deref().unwrap_or("-")
                    );
                    if let Err(e) = store.note_gap(r.at, 1) {
                        log::error!("ingest note_gap failed: {e:#}");
                    }
                }
            },
        }
    }
    log::info!("ingest batch stored={stored} skipped={skipped} failed={failed}");
}

/// The receiving side: a queue to the worker bounded in batches and in bytes, and the count of
/// batches dropped because it was full.
#[derive(Clone)]
pub struct Ingest {
    tx: mpsc::Sender<(i64, Bytes)>,
    dropped: Arc<AtomicU64>,
    queued_bytes: Arc<AtomicUsize>,
    max_bytes: usize,
}

/// The worker's end of the queue.
pub type Queue = mpsc::Receiver<(i64, Bytes)>;

impl Ingest {
    /// A queue of `capacity` batches and at most [`DEFAULT_QUEUE_BYTES`].
    pub fn channel(capacity: usize) -> (Ingest, Queue) {
        Ingest::with_limits(capacity, DEFAULT_QUEUE_BYTES)
    }

    /// A queue of `capacity` batches and at most `max_bytes` of bodies.
    pub fn with_limits(capacity: usize, max_bytes: usize) -> (Ingest, Queue) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let ingest =
            Ingest { tx, dropped: Arc::new(AtomicU64::new(0)), queued_bytes: Arc::new(AtomicUsize::new(0)), max_bytes };
        (ingest, rx)
    }

    /// Queues a body; never waits. `false` when it was dropped (the queue is full in batches or
    /// bytes).
    pub fn offer(&self, body: Bytes) -> bool {
        let len = body.len();
        let before = self.queued_bytes.fetch_add(len, Ordering::AcqRel);
        let fits = before.saturating_add(len) <= self.max_bytes;
        if fits && self.tx.try_send((now(), body)).is_ok() {
            return true;
        }
        self.taken(len);
        let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        log::warn!("ingest queue full: batch dropped (dropped_total_unflushed={n})");
        false
    }

    /// The worker took a body of `len` bytes off the queue.
    pub fn taken(&self, len: usize) {
        self.queued_bytes.fetch_sub(len, Ordering::AcqRel);
    }

    /// Notes the batches dropped since the last flush as a gap at `now`.
    pub fn flush_drops(&self, store: &Store, now: i64) {
        let n = self.dropped.swap(0, Ordering::Relaxed);
        if n > 0
            && let Err(e) = store.note_gap(now, n)
        {
            log::error!("ingest note_gap failed: {e:#}");
            self.dropped.fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// Stores queued batches on a thread of its own (SQLite is blocking) until every sender is gone.
pub fn spawn_worker(store: Arc<Store>, ingest: &Ingest, mut queue: Queue) -> std::thread::JoinHandle<()> {
    let queued_bytes = ingest.queued_bytes.clone();
    std::thread::Builder::new()
        .name("meter-ingest".into())
        .spawn(move || {
            while let Some((at, body)) = queue.blocking_recv() {
                queued_bytes.fetch_sub(body.len(), Ordering::AcqRel);
                store_batch(&store, &body, at);
            }
        })
        .expect("spawning the ingest worker")
}

async fn logs(State(ingest): State<Ingest>, body: Bytes) -> Response {
    ingest.offer(body);
    // An empty ExportLogsServiceResponse: full success as far as the gateway is concerned.
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/x-protobuf")], Bytes::new()).into_response()
}

/// The ingest port's routes: `POST /v1/logs`, `GET /healthz`.
pub fn router(ingest: Ingest) -> Router {
    Router::new()
        .route("/v1/logs", post(logs))
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(ingest)
}

#[cfg(test)]
mod tests {
    use super::otlp::*;
    use super::*;

    fn kv(key: &str, v: Av) -> KeyValue {
        KeyValue { key: key.into(), value: Some(AnyValue { value: Some(v) }) }
    }

    fn base() -> Vec<KeyValue> {
        vec![
            kv("jwt.sub", Av::StringValue("actor/kagent/session-abc".into())),
            kv("gen_ai.request.model", Av::StringValue("req-model".into())),
            kv("gen_ai.usage.input_tokens", Av::IntValue(10)),
            kv("gen_ai.usage.output_tokens", Av::IntValue(2)),
        ]
    }

    fn parse(attrs: Vec<KeyValue>) -> Parsed {
        parse_record(&LogRecord { attributes: attrs, ..LogRecord::default() }, 77)
    }

    #[test]
    fn minimal_record() {
        let Parsed::Usage(r) = parse(base()) else { panic!() };
        assert_eq!(r.session, "abc");
        assert_eq!(r.model, "req-model");
        assert_eq!((r.input, r.output, r.cache_read, r.cache_write), (10, 2, 0, 0));
        assert_eq!(r.at, 77, "no time on the record: when it was received");
        assert_eq!(r.response_id, None);
        assert!(!r.partial);
    }

    #[test]
    fn an_error_or_an_unfinished_stream_is_partial() {
        // A complete stream: finish_reasons present.
        let mut a = base();
        a.push(kv("agw.ai.time_to_first_token", Av::DoubleValue(0.7)));
        let mut done = a.clone();
        done.push(kv("gen_ai.response.finish_reasons", Av::StringValue("[\"end_turn\"]".into())));
        let Parsed::Usage(r) = parse(done.clone()) else { panic!() };
        assert!(!r.partial);
        // A stream the client aborted (lab, 2026-12-15): no finish_reasons, no error.
        let Parsed::Usage(r) = parse(a) else { panic!() };
        assert!(r.partial);
        // A cut stream: an error attribute, whatever else it has.
        done.push(kv("error", Av::StringValue("response body failed".into())));
        let Parsed::Usage(r) = parse(done) else { panic!() };
        assert!(r.partial);
        // Not a stream (no time to first token): finish_reasons isn't needed.
        let Parsed::Usage(r) = parse(base()) else { panic!() };
        assert!(!r.partial);
    }

    #[test]
    fn counts_may_be_strings_or_doubles() {
        let mut a = base();
        a.retain(|k| !k.key.starts_with("gen_ai.usage"));
        a.push(kv("gen_ai.usage.input_tokens", Av::StringValue("12".into())));
        a.push(kv("gen_ai.usage.output_tokens", Av::DoubleValue(3.0)));
        let Parsed::Usage(r) = parse(a) else { panic!() };
        assert_eq!((r.input, r.output), (12, 3));
    }

    #[test]
    fn no_usage_is_skipped() {
        let mut a = base();
        a.retain(|k| !k.key.starts_with("gen_ai.usage"));
        assert_eq!(parse(a), Parsed::Skipped);
        let mut a = base();
        a.push(kv("url.path", Av::StringValue("/v1/messages/count_tokens".into())));
        assert_eq!(parse(a), Parsed::Skipped);
    }

    #[test]
    fn queue_is_bounded_by_bytes() {
        let (ingest, mut queue) = Ingest::with_limits(100, 10);
        assert!(ingest.offer(Bytes::from(vec![0u8; 6])));
        assert!(!ingest.offer(Bytes::from(vec![0u8; 6])), "over the byte budget");
        assert!(ingest.offer(Bytes::from(vec![0u8; 4])));
        // The worker taking a batch frees its bytes.
        let (_, b) = queue.try_recv().unwrap();
        ingest.taken(b.len());
        assert!(ingest.offer(Bytes::from(vec![0u8; 6])));
    }

    #[test]
    fn full_queue_drops_and_flushes_a_gap() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("m.db")).unwrap();
        let (ingest, _queue) = Ingest::channel(1);
        assert!(ingest.offer(Bytes::from_static(b"a")));
        assert!(!ingest.offer(Bytes::from_static(b"b")));
        let t = 1_000_000;
        let prices = crate::Prices::default();
        assert!(!store.summary_with_activity("abc", &prices, &[t]).unwrap().gaps);
        ingest.flush_drops(&store, t);
        assert!(store.summary_with_activity("abc", &prices, &[t]).unwrap().gaps);
        assert_eq!(ingest.dropped.load(Ordering::Relaxed), 0);
    }
}
