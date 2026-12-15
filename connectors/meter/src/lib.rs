//! meter: per-conversation model usage, collected from the `llm` agentgateway's access log.
//!
//! The gateway exports one record per model call (Task 3 decodes it into a [`UsageRecord`]).
//! [`store::Store`] keeps them in SQLite, together with the delegated child conversations each
//! conversation started ([`store::Store::link_child`]), per-conversation naming state ([`Meta`]),
//! the windows in which records may have been lost ([`store::Store::note_gap`], meter's own
//! down-windows), and answers [`Summary`] for one conversation: its own usage per model, each
//! delegated child's (and their children's), the namer's usage for it, and a cost estimate from a
//! [`price::Prices`] table.
//!
//! What counts:
//! - Only records whose `jwt.sub` is `actor/kagent/session-<id>` are conversation usage
//!   ([`session_from_subject`]); ids are compared lowercased.
//! - The namer's usage for a conversation is stored under the session `naming:<context>` and
//!   reported as its own line ([`Summary::naming`]). It is included in
//!   [`Summary::total_cost_usd`]: naming is spent on the person's behalf for that conversation.
//! - `input` is the gateway's `gen_ai.usage.input_tokens`, which is the TOTAL input including
//!   cache reads and cache writes. Cost prices the uncached part
//!   (`input − cache_read − cache_write`), cache reads, cache writes and output separately.
//!
//! - Uncached input is computed per record, then summed; a record whose cache counts exceed its
//!   total is malformed (its uncached part counts as 0) and marks the summary `partial`.
//!
//! The store holds counts and ids only: never prompt, reply, tool-argument or title text.
//! Timestamps are Unix seconds.

pub mod http;
pub mod ingest;
pub mod namer;
pub mod owner;
pub mod price;
pub mod store;
pub mod title;

pub use price::{Price, Prices};
pub use store::Store;

use serde::{Deserialize, Serialize};

/// The subject prefix of a kagent conversation's actor token.
pub const SESSION_SUBJECT_PREFIX: &str = "actor/kagent/session-";

/// The session key under which the namer's usage for `context` is stored.
pub fn naming_session(context: &str) -> String {
    format!("naming:{}", context.to_lowercase())
}

/// The conversation id in a gateway `jwt.sub`, lowercased, if the subject is a kagent session
/// (`actor/kagent/session-<id>`). Anything else is not conversation usage and must not be recorded.
pub fn session_from_subject(sub: &str) -> Option<String> {
    let id = sub.strip_prefix(SESSION_SUBJECT_PREFIX)?.to_ascii_lowercase();
    is_id(&id).then_some(id)
}

/// The longest id, model or agent name the store accepts.
pub const MAX_NAME_LEN: usize = 128;

fn charset(s: &str, extra: &[u8]) -> bool {
    !s.is_empty() && s.len() <= MAX_NAME_LEN && s.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

/// A conversation id as the store keeps it: lowercase `[a-z0-9_-]`, at most [`MAX_NAME_LEN`].
pub fn is_id(s: &str) -> bool {
    charset(s, b"-_") && !s.bytes().any(|b| b.is_ascii_uppercase())
}

/// A model name the store keeps as is (`[A-Za-z0-9._:/@-]`); anything else is stored as `unknown`.
pub fn is_model_name(s: &str) -> bool {
    charset(s, b"._:/@-")
}

/// An agent name (`[A-Za-z0-9._/-]`, e.g. `kagent/coder`).
pub fn is_agent_name(s: &str) -> bool {
    charset(s, b"._/-")
}

/// A response id (`[A-Za-z0-9_-]`).
pub fn is_response_id(s: &str) -> bool {
    charset(s, b"_-")
}

/// One model call, as the gateway reported it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UsageRecord {
    /// Conversation id without the `actor/kagent/session-` prefix, or `naming:<context>` for the
    /// namer. The store lowercases it.
    pub session: String,
    /// The model the call used (`gen_ai.response.model`, else the requested one).
    pub model: String,
    /// TOTAL input tokens, including `cache_read` and `cache_write`.
    pub input: u64,
    pub output: u64,
    /// Input tokens read from the prompt cache (part of `input`).
    pub cache_read: u64,
    /// Input tokens written to the prompt cache (part of `input`).
    pub cache_write: u64,
    /// When the call ended, Unix seconds.
    pub at: i64,
    /// `gen_ai.response.id`, or `None` when the gateway gave none (never `Some("")`, which is
    /// refused). A record whose id is already stored is ignored, except that a complete record
    /// replaces a partial one with the same id.
    pub response_id: Option<String>,
    /// The response stream ended abnormally, so `output` is undercounted. Kept, and the
    /// conversation's [`Summary::partial`] is set.
    pub partial: bool,
}

/// Usage of one model, summed over a set of records.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelLine {
    pub model: String,
    pub requests: u64,
    /// Total input, including cache reads and writes (as [`UsageRecord::input`]).
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Estimated cost in USD; 0 when `price_known` is false.
    pub cost_usd: f64,
    /// Whether the model is in the price table. When false, show the tokens but no cost.
    pub price_known: bool,
}

/// A delegated child conversation's usage, rolled into its parent's [`Summary`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ChildLine {
    /// The agent the child conversation is with.
    pub agent: String,
    /// The child conversation id (lowercased).
    pub context: String,
    /// Empty when the child has no records yet.
    pub models: Vec<ModelLine>,
}

/// What a conversation has used. Served as JSON by Task 3 and mirrored by the app's Info pane
/// (Task 9), so the field names and shape are part of the interface.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Summary {
    /// The conversation's own usage, one line per model, by model name.
    pub models: Vec<ModelLine>,
    /// Every delegated descendant conversation (children, their children, …), in link order.
    pub children: Vec<ChildLine>,
    /// The namer's usage for this conversation, all its models summed in one line.
    pub naming: Option<ModelLine>,
    /// Own + children + naming.
    pub total_cost_usd: f64,
    /// Records may be missing: a noted gap, or a meter down-window, falls inside this
    /// conversation's activity window.
    pub gaps: bool,
    /// Some record's stream ended abnormally (output undercounted) or its cache counts exceeded
    /// its total input (malformed). The UI says usage may be incomplete when `gaps || partial`.
    pub partial: bool,
    /// Some line (own, child or naming) is for a model not in the price table, so
    /// `total_cost_usd` leaves it out. The UI must label the total incomplete (e.g. "at least").
    pub unpriced: bool,
    /// Any record exists for the conversation, its descendants or its naming.
    pub recorded: bool,
}

/// Per-conversation state the app keeps, on the conversation's lead context: naming, and the
/// person's star. Flags and counts only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Meta {
    /// The person named the conversation: never name it automatically again.
    pub manual_name: bool,
    /// The last turn after which the namer named it (0: never).
    pub named_turns: u8,
    /// The person starred it: it sits in the sidebar's Starred section, on every device.
    #[serde(default)]
    pub starred: bool,
}

/// A `PUT /conversation-meta/{ctx}` body: the fields it names are set, the rest are kept (so a
/// naming write never clears a star, and a star never touches naming). Unknown fields are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetaUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_name: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named_turns: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starred: Option<bool>,
}

impl From<Meta> for MetaUpdate {
    fn from(m: Meta) -> MetaUpdate {
        MetaUpdate { manual_name: Some(m.manual_name), named_turns: Some(m.named_turns), starred: Some(m.starred) }
    }
}

/// Whether the namer should (re)name a conversation after `turns_done` finished turns: only after
/// turns 1 and 2, once each, and never once the person has named it.
pub fn should_name(meta: &Meta, turns_done: u32) -> bool {
    !meta.manual_name && (1..=2).contains(&turns_done) && u32::from(meta.named_turns) < turns_done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_from_subject_only_accepts_kagent_sessions() {
        assert_eq!(session_from_subject("actor/kagent/session-ABC-1").as_deref(), Some("abc-1"));
        assert_eq!(session_from_subject("actor/kagent/session-"), None);
        assert_eq!(session_from_subject("system/serviceaccount/namer"), None);
        assert_eq!(session_from_subject("actor/kagent/sessions-abc"), None);
        assert_eq!(session_from_subject("actor/kagent/session-a/b"), None);
    }

    #[test]
    fn should_name_turns_one_and_two_only() {
        let fresh = Meta::default();
        assert!(should_name(&fresh, 1));
        assert!(should_name(&Meta { manual_name: false, named_turns: 1, starred: false }, 2));
        assert!(!should_name(&Meta { manual_name: false, named_turns: 2, starred: false }, 3));
        assert!(!should_name(&fresh, 3));
        assert!(!should_name(&fresh, 0));
        assert!(!should_name(&Meta { manual_name: false, named_turns: 1, starred: false }, 1));
        assert!(!should_name(&Meta { manual_name: true, named_turns: 0, starred: false }, 1));
    }

    #[test]
    fn summary_json_shape_is_stable() {
        let line = ModelLine {
            model: "m".into(),
            requests: 1,
            input: 2,
            output: 3,
            cache_read: 4,
            cache_write: 5,
            cost_usd: 0.5,
            price_known: true,
        };
        let s = Summary {
            models: vec![line.clone()],
            children: vec![ChildLine { agent: "coder".into(), context: "c".into(), models: vec![line.clone()] }],
            naming: Some(line),
            total_cost_usd: 1.5,
            gaps: false,
            partial: true,
            unpriced: false,
            recorded: true,
        };
        let line_json = serde_json::json!({
            "model": "m", "requests": 1, "input": 2, "output": 3, "cache_read": 4,
            "cache_write": 5, "cost_usd": 0.5, "price_known": true
        });
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({
                "models": [line_json],
                "children": [{"agent": "coder", "context": "c", "models": [line_json]}],
                "naming": line_json,
                "total_cost_usd": 1.5,
                "gaps": false,
                "partial": true,
                "unpriced": false,
                "recorded": true
            })
        );
        let back: Summary = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        let empty = serde_json::to_value(Summary::default()).unwrap();
        assert_eq!(empty["naming"], serde_json::Value::Null);
    }

    #[test]
    fn meta_json_shape_is_stable() {
        let m = Meta { manual_name: true, named_turns: 2, starred: true };
        assert_eq!(
            serde_json::to_value(m).unwrap(),
            serde_json::json!({"manual_name": true, "named_turns": 2, "starred": true})
        );
    }

    #[test]
    fn meta_update_takes_any_subset_and_nothing_else() {
        let u: MetaUpdate = serde_json::from_value(serde_json::json!({"starred": true})).unwrap();
        assert_eq!(u, MetaUpdate { starred: Some(true), ..MetaUpdate::default() });
        let u: MetaUpdate = serde_json::from_value(serde_json::json!({"manual_name": true, "named_turns": 2})).unwrap();
        assert_eq!(u, MetaUpdate { manual_name: Some(true), named_turns: Some(2), starred: None });
        // A misspelt field is refused rather than silently doing nothing.
        assert!(serde_json::from_value::<MetaUpdate>(serde_json::json!({"stared": true})).is_err());
        assert!(serde_json::from_value::<MetaUpdate>(serde_json::json!({"starred": "yes"})).is_err());
        let full = Meta { manual_name: true, named_turns: 1, starred: false };
        assert_eq!(
            MetaUpdate::from(full),
            MetaUpdate { manual_name: Some(true), named_turns: Some(1), starred: Some(false) }
        );
    }
}
