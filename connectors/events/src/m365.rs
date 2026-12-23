//! Microsoft 365 events: mail and chat messages that reach an ember, found by ms-broker's Graph
//! source (no webhook: ms-broker polls as the ember and posts each new item to the event broker's
//! in-cluster `/ingest`).
//!
//! - Types: [`MAIL_RECEIVED`] and [`CHAT_MESSAGE`]; `subject` is the ember's name.
//! - `id`: `m365:<ember>:<graph message id>` (a Graph id that doesn't fit an event id's
//!   characters or length is replaced by `h.` and the first 40 hex of its SHA-256).
//! - `data.ids`: `thread` (the mail conversation id, or the chat id), `sender_oid` (chat only:
//!   mail's `from` has no oid), `sender_address`, `message_id`, `internet_message_id` (mail only:
//!   its RFC 5322 `Message-ID`, `""` when Graph gave none); `data.title`: the subject, cleaned.
//!   Never the message's body or preview.
//! - `data.source`: [`SOURCE_NAVI`] (the ember's own mailbox and chats) or [`SOURCE_SPONSOR_INBOX`]
//!   (the sponsor's Inbox, shared with the ember). An event from the sponsor's Inbox carries no
//!   subject: its `data.title` is exactly `Mail in <sponsor's name>'s Inbox`.
//! - The actor is the sender.

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{CloudEvent, clean_title};

pub const MAIL_RECEIVED: &str = "dev.botabot.m365.mail.received";
pub const CHAT_MESSAGE: &str = "dev.botabot.m365.chat.message";
const PREFIX: &str = "dev.botabot.m365.";
/// `data.source` of what the ember found in its own mailbox or chats.
pub const SOURCE_NAVI: &str = "navi";
/// `data.source` of mail found in the sponsor's Inbox.
pub const SOURCE_SPONSOR_INBOX: &str = "sponsor_inbox";
const INBOX_TITLE_START: &str = "Mail in ";
const INBOX_TITLE_END: &str = "'s Inbox";
/// The most characters of the sponsor's name an Inbox title keeps.
const MAX_NAME_CHARS: usize = 100;

/// `Mail in <name>'s Inbox`: the title of mail from the sponsor's Inbox (`name` cleaned and cut).
pub fn inbox_title(sponsor_name: &str) -> String {
    let name: String = clean_title(sponsor_name).chars().take(MAX_NAME_CHARS).collect();
    let name = match name.trim() {
        "" => "the sponsor",
        n => n,
    };
    format!("{INBOX_TITLE_START}{name}{INBOX_TITLE_END}")
}

/// Whether `title` is shaped like an [`inbox_title`].
pub(crate) fn is_inbox_title(title: &str) -> bool {
    title
        .strip_prefix(INBOX_TITLE_START)
        .and_then(|t| t.strip_suffix(INBOX_TITLE_END))
        .is_some_and(|name| !name.trim().is_empty() && name.chars().count() <= MAX_NAME_CHARS)
}

/// What an ember's `listens` calls an event type: `mail.received`, `chat.message`; `None` for any
/// type that isn't a Microsoft 365 one.
pub fn listens_key(r#type: &str) -> Option<&str> {
    match r#type {
        MAIL_RECEIVED | CHAT_MESSAGE => r#type.strip_prefix(PREFIX),
        _ => None,
    }
}

fn delivery(ember: &str, graph_id: &str) -> String {
    let plain = format!("{ember}:{graph_id}");
    let fits = !graph_id.is_empty()
        && plain.len() <= crate::cloudevent::MAX_DELIVERY
        && graph_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'='));
    if fits { plain } else { format!("{ember}:h.{}", &hex::encode(Sha256::digest(graph_id.as_bytes()))[..40]) }
}

fn str_at<'a>(v: &'a Value, path: &str) -> &'a str {
    v.pointer(path).and_then(Value::as_str).unwrap_or("")
}

fn event(ember: &str, graph_id: &str, object: &str, action: &str, time: &str) -> CloudEvent {
    let mut e = CloudEvent::new(
        "m365",
        &delivery(ember, graph_id),
        format!("m365://{ember}/{object}"),
        object,
        action,
        time.to_string(),
    );
    e.subject = Some(ember.to_string());
    e.botabotactorkind = "user".into();
    e
}

fn put(e: &mut CloudEvent, k: &str, v: &str) {
    e.data.ids.insert(k.into(), v.into());
}

/// A message from the ember's Inbox delta (`id`, `from`, `subject`, `conversationId`,
/// `receivedDateTime`, `internetMessageId`).
pub fn mail_event(ember: &str, msg: &Value) -> CloudEvent {
    let mut e = mail(ember, msg);
    e.data.title = Some(clean_title(str_at(msg, "/subject")));
    e.data.source = Some(SOURCE_NAVI.into());
    e
}

/// A message from the sponsor's Inbox delta (as [`mail_event`]'s): no subject, only
/// [`inbox_title`] of `sponsor_name`.
pub fn sponsor_mail_event(ember: &str, msg: &Value, sponsor_name: &str) -> CloudEvent {
    let mut e = mail(ember, msg);
    e.data.title = Some(inbox_title(sponsor_name));
    e.data.source = Some(SOURCE_SPONSOR_INBOX.into());
    e
}

fn mail(ember: &str, msg: &Value) -> CloudEvent {
    let id = str_at(msg, "/id");
    let address = str_at(msg, "/from/emailAddress/address").to_lowercase();
    let mut e = event(ember, id, "mail", "received", str_at(msg, "/receivedDateTime"));
    put(&mut e, "thread", str_at(msg, "/conversationId"));
    put(&mut e, "sender_oid", "");
    put(&mut e, "sender_address", &address);
    put(&mut e, "message_id", id);
    put(&mut e, "internet_message_id", str_at(msg, "/internetMessageId"));
    e.botabotactorid = address.clone();
    e.botabotactorname = address;
    e
}

/// A chat's latest message (`chat` as `GET /me/chats?$expand=lastMessagePreview` lists it), from
/// `sender_address` (the sender's UPN: a chat message carries only their oid).
pub fn chat_event(ember: &str, chat: &Value, sender_address: &str) -> CloudEvent {
    let id = str_at(chat, "/lastMessagePreview/id");
    let address = sender_address.to_lowercase();
    let oid = str_at(chat, "/lastMessagePreview/from/user/id");
    let mut e = event(ember, id, "chat", "message", str_at(chat, "/lastMessagePreview/createdDateTime"));
    put(&mut e, "thread", str_at(chat, "/id"));
    put(&mut e, "sender_oid", oid);
    put(&mut e, "sender_address", &address);
    put(&mut e, "message_id", id);
    e.data.title = Some(clean_title(str_at(chat, "/topic")));
    e.data.source = Some(SOURCE_NAVI.into());
    e.botabotactorid = oid.to_string();
    e.botabotactorname = address;
    e
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mail() -> Value {
        json!({
            "id": "AAMkAGI2-THVSAAA_x=",
            "subject": "Lunch?\u{202E}",
            "conversationId": "conv-1",
            "receivedDateTime": "2026-12-23T10:00:00Z",
            "from": {"emailAddress": {"name": "Jamie", "address": "Jamie@insightfullens.com"}},
            "internetMessageId": "<lunch-1@insightfullens.com>",
            "body": {"content": "the secret body"},
            "bodyPreview": "the secret preview",
        })
    }

    #[test]
    fn mail_event_has_ids_and_no_body() {
        let e = mail_event("navi", &mail());
        e.validate().unwrap();
        assert_eq!(e.id, "m365:navi:AAMkAGI2-THVSAAA_x=");
        assert_eq!(e.r#type, MAIL_RECEIVED);
        assert_eq!(e.subject.as_deref(), Some("navi"));
        assert_eq!(e.time, "2026-12-23T10:00:00Z");
        assert_eq!(e.data.ids["thread"], "conv-1");
        assert_eq!(e.data.ids["sender_address"], "jamie@insightfullens.com");
        assert_eq!(e.data.ids["message_id"], "AAMkAGI2-THVSAAA_x=");
        assert_eq!(e.data.ids["internet_message_id"], "<lunch-1@insightfullens.com>");
        assert_eq!(e.data.title.as_deref(), Some("Lunch?"));
        assert_eq!(e.botabotactorname, "jamie@insightfullens.com");
        let text = serde_json::to_string(&e).unwrap();
        assert!(!text.contains("secret"), "{text}");
        assert_eq!(listens_key(&e.r#type), Some("mail.received"));
    }

    #[test]
    fn chat_event_names_the_chat_and_sender() {
        let chat = json!({"id": "19:abc@thread.v2", "topic": null, "lastMessagePreview": {
            "id": "1703325600000", "createdDateTime": "2026-12-23T10:00:00.123Z",
            "body": {"content": "secret words"},
            "from": {"user": {"id": "oid-jamie", "displayName": "Jamie"}}}});
        let e = chat_event("navi", &chat, "jamie@insightfullens.com");
        e.validate().unwrap();
        assert_eq!(e.id, "m365:navi:1703325600000");
        assert_eq!(e.r#type, CHAT_MESSAGE);
        assert_eq!(e.data.ids["thread"], "19:abc@thread.v2");
        assert_eq!(e.data.ids["sender_oid"], "oid-jamie");
        assert!(!serde_json::to_string(&e).unwrap().contains("secret"));
        assert_eq!(listens_key(&e.r#type), Some("chat.message"));
        assert_eq!(listens_key("dev.botabot.linear.issue.created"), None);
    }

    #[test]
    fn navi_events_say_navi_and_keep_the_subject() {
        let e = mail_event("navi", &mail());
        assert_eq!(e.data.source.as_deref(), Some(SOURCE_NAVI));
        assert_eq!(e.data.title.as_deref(), Some("Lunch?"));
        let chat = json!({"id": "c", "lastMessagePreview": {"id": "1", "createdDateTime": "2026-12-23T10:00:00Z",
            "from": {"user": {"id": "oid-jamie"}}}});
        let c = chat_event("navi", &chat, "jamie@insightfullens.com");
        assert_eq!(c.data.source.as_deref(), Some(SOURCE_NAVI));
        c.validate().unwrap();
    }

    #[test]
    fn sponsor_inbox_event_has_no_subject() {
        let e = sponsor_mail_event("navi", &mail(), "Sam");
        e.validate().unwrap();
        assert_eq!(e.id, "m365:navi:AAMkAGI2-THVSAAA_x=");
        assert_eq!(e.r#type, MAIL_RECEIVED);
        assert_eq!(e.data.source.as_deref(), Some(SOURCE_SPONSOR_INBOX));
        assert_eq!(e.data.title.as_deref(), Some("Mail in Sam's Inbox"));
        assert_eq!(e.data.ids["thread"], "conv-1");
        assert_eq!(e.data.ids["sender_address"], "jamie@insightfullens.com");
        assert_eq!(e.data.ids["internet_message_id"], "<lunch-1@insightfullens.com>");
        let text = serde_json::to_string(&e).unwrap();
        assert!(!text.contains("Lunch") && !text.contains("secret"), "{text}");
        assert_eq!(serde_json::to_value(&e).unwrap()["data"]["source"], "sponsor_inbox");
        // A name that is too long or odd still makes a valid title.
        let long = sponsor_mail_event("navi", &mail(), &format!("S\u{202E}am{}", "x".repeat(300)));
        long.validate().unwrap();
        assert!(long.data.title.as_deref().unwrap().ends_with("'s Inbox"));
    }

    #[test]
    fn data_source_is_m365s_and_sponsor_inbox_has_no_subject() {
        let mut e = sponsor_mail_event("navi", &mail(), "Sam");
        e.data.title = Some("Lunch?".into());
        assert!(e.validate().is_err(), "a sponsor_inbox event carries no subject");
        e.data.title = None;
        assert!(e.validate().is_err());
        let mut e = mail_event("navi", &mail());
        e.data.source = Some("elsewhere".into());
        assert!(e.validate().is_err());
        let mut chat = chat_event(
            "navi",
            &json!({"id": "c", "lastMessagePreview": {"id": "1", "createdDateTime": "2026-12-23T10:00:00Z"}}),
            "jamie@insightfullens.com",
        );
        chat.data.source = Some(SOURCE_SPONSOR_INBOX.into());
        chat.data.title = Some("Mail in Sam's Inbox".into());
        assert!(chat.validate().is_err(), "the sponsor's Inbox has only mail");
        // Not for any other kind.
        let mut other =
            CloudEvent::new("linear", "d-1", "linear://o".into(), "issue", "created", "2026-12-23T10:00:00Z".into());
        other.data.source = Some(SOURCE_NAVI.into());
        assert!(other.validate().is_err());
        other.data.source = None;
        other.validate().unwrap();
        // An m365 event from before sources existed still validates.
        let mut old = mail_event("navi", &mail());
        old.data.source = None;
        old.validate().unwrap();
    }

    #[test]
    fn odd_or_long_graph_ids_are_hashed() {
        let mut m = mail();
        m["id"] = json!("a/b+c");
        let e = mail_event("navi", &m);
        assert!(e.id.starts_with("m365:navi:h.") && e.id.len() == "m365:navi:h.".len() + 40, "{}", e.id);
        assert_eq!(e.data.ids["message_id"], "a/b+c");
        e.validate().unwrap();
        m["id"] = json!("A".repeat(300));
        mail_event("navi", &m).validate().unwrap();
    }
}
