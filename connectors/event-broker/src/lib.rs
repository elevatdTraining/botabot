//! The event broker: drains the webhook queue into SQLite (deduped on id) and serves the events
//! over HTTP. The kagent gateway in front does all authentication; the broker does none. A second,
//! in-cluster listener takes Microsoft 365 events from ms-broker and wakes the embers
//! ([`ingest_router`]).

mod consumer;
mod health;
mod http;
mod ingest;
mod store;

pub use consumer::{Message, Queue, Sqs, drain_once};
pub use health::Health;
pub use http::router;
pub use ingest::{DEFAULT_EMBERS_DIR, DEFAULT_WAKE_URL, Embers, Ingest, ingest_router};
pub use store::{BadRequest, Store};
