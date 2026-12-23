//! The Botabot event format: a CloudEvents 1.0 envelope shared by the receiver, the broker and the app.

mod cloudevent;
mod github;
mod linear;
pub mod m365;
mod source;
mod title;

pub use cloudevent::{CloudEvent, EventData, Invalid};
pub use github::GitHub;
pub use linear::Linear;
pub use source::{EventSource, Rejected};
pub use title::{MAX_TITLE_CHARS, clean_title};
