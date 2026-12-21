//! The interface every event source implements.

use std::fmt;
use std::time::SystemTime;

use crate::CloudEvent;

/// Why a delivery was refused. The reasons never carry payload text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejected {
    /// The signature is missing, not valid hex, or does not match.
    Signature,
    /// The delivery's timestamp is missing or outside the allowed window.
    Stale,
    /// The delivery could not be understood.
    Malformed(String),
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rejected::Signature => write!(f, "bad signature"),
            Rejected::Stale => write!(f, "stale or untimed delivery"),
            Rejected::Malformed(m) => write!(f, "malformed delivery: {m}"),
        }
    }
}

impl std::error::Error for Rejected {}

/// A source of events that pushes webhooks at the receiver.
///
/// The next methods, `subscribe` (register the webhook) and `poll` (pull sources), are not built yet.
pub trait EventSource {
    /// The source's kind, as used in event ids and types (`linear`).
    fn kind(&self) -> &'static str;

    /// Check the delivery is authentic and fresh. Must run before `normalise` and before any
    /// payload content is trusted.
    fn verify(&self, headers: &http::HeaderMap, body: &[u8], now: SystemTime) -> Result<(), Rejected>;

    /// Turn a verified delivery into zero or more events. Every event passes `CloudEvent::validate`.
    fn normalise(&self, headers: &http::HeaderMap, body: &[u8]) -> Result<Vec<CloudEvent>, Rejected>;
}
