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
//! - The actor is the sender.

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{CloudEvent, clean_title};

pub const MAIL_RECEIVED: &str = "dev.botabot.m365.mail.received";
pub const CHAT_MESSAGE: &str = "dev.botabot.m365.chat.message";
const PREFIX: &str = "dev.botabot.m365.";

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
    let id = str_at(msg, "/id");
    let address = str_at(msg, "/from/emailAddress/address").to_lowercase();
    let mut e = event(ember, id, "mail", "received", str_at(msg, "/receivedDateTime"));
    put(&mut e, "thread", str_at(msg, "/conversationId"));
    put(&mut e, "sender_oid", "");
    put(&mut e, "sender_address", &address);
    put(&mut e, "message_id", id);
    put(&mut e, "internet_message_id", str_at(msg, "/internetMessageId"));
    e.data.title = Some(clean_title(str_at(msg, "/subject")));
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
