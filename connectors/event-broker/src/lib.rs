//! The event broker: drains the webhook queue into SQLite (deduped on id) and serves the events
//! over HTTP. The kagent gateway in front does all authentication; the broker does none.

mod consumer;
mod health;
mod http;
mod store;

pub use consumer::{Message, Queue, Sqs, drain_once};
pub use health::Health;
pub use http::router;
pub use store::{BadRequest, Store};
