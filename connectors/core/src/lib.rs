//! connector-core: what every Botabot upstream connector shares.
//!
//! - [`Secret`]: a trimmed credential whose `Debug`/`Display` are redacted.
//! - [`Upstream`]: the HTTP client policy for every upstream call (no redirects, timeouts, a
//!   body cap, https only unless overridden, auth added as a header, a log line without secrets).
//! - [`ConnectorError`]: one error type, its `{"error": "..."}` body and its HTTP status.
//! - [`lenient`]: Python-style lenient JSON access, so a missing or odd field never panics.
//! - [`validate`]: checks for values spliced into an upstream URL path.
//! - [`mcp`] and [`serve`]: the rmcp StreamableHTTP glue and the listener with graceful shutdown.

pub mod error;
pub mod lenient;
pub mod mcp;
pub mod secret;
pub mod serve;
pub mod upstream;
pub mod validate;

pub use error::{ConnectorError, ErrorBody};
pub use secret::Secret;
pub use serve::serve;
pub use upstream::{Upstream, UpstreamAuth, UpstreamResponse};

#[cfg(test)]
pub(crate) mod test_log;
