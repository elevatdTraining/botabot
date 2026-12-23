//! The CloudEvents 1.0 envelope Botabot uses for every event, and its validation.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::title::MAX_TITLE_CHARS;

/// A CloudEvent with Botabot's extension attributes (names as in the CloudEvents JSON format).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloudEvent {
    pub specversion: String,
    pub id: String,
    pub source: String,
    pub r#type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub time: String,
    pub datacontenttype: String,
    pub data: EventData,
    pub botabotactorkind: String,
    pub botabotactorid: String,
    pub botabotactorname: String,
    pub botabotuntrusted: bool,
}

/// The event's data: identifiers, a link and a (cleaned) title; never free-form third-party text
/// beyond the title.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct EventData {
    #[serde(default)]
    pub ids: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Which mailbox or chats an `m365` event was found in ([`crate::m365::SOURCE_NAVI`],
    /// [`crate::m365::SOURCE_SPONSOR_INBOX`]); no other kind has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Why an event failed [`CloudEvent::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid(pub String);

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid event: {}", self.0)
    }
}

impl std::error::Error for Invalid {}

impl CloudEvent {
    /// A new event: id `<kind>:<delivery>`, type `dev.botabot.<kind>.<object>.<action>`, untrusted.
    /// The actor, subject and data are filled in by the caller.
    pub fn new(kind: &str, delivery: &str, source: String, object: &str, action: &str, time: String) -> CloudEvent {
        CloudEvent {
            specversion: "1.0".into(),
            id: format!("{kind}:{delivery}"),
            source,
            r#type: format!("dev.botabot.{kind}.{object}.{action}"),
            subject: None,
            time,
            datacontenttype: "application/json".into(),
            data: EventData::default(),
            botabotactorkind: String::new(),
            botabotactorid: String::new(),
            botabotactorname: String::new(),
            botabotuntrusted: true,
        }
    }

    /// Check the envelope: version, id and type shapes, RFC 3339 time, untrusted flag, title length.
    pub fn validate(&self) -> Result<(), Invalid> {
        let bad = |m: &str| Err(Invalid(m.to_string()));
        if self.specversion != "1.0" {
            return bad("specversion must be 1.0");
        }
        if !valid_id(&self.id) {
            return bad("id must be <kind>:<delivery> with 1 to 128 of A-Za-z0-9._-");
        }
        if !valid_type(&self.r#type) {
            return bad("type must be dev.botabot.<kind>.<object>.<action>");
        }
        if OffsetDateTime::parse(&self.time, &Rfc3339).is_err() {
            return bad("time must be RFC 3339");
        }
        if !self.botabotuntrusted {
            return bad("botabotuntrusted must be true");
        }
        if self.data.title.as_ref().is_some_and(|t| t.chars().count() > MAX_TITLE_CHARS) {
            return bad("title is too long");
        }
        if let Some(source) = &self.data.source {
            let m365 = self.id.split_once(':').is_some_and(|(k, _)| k == M365)
                && self.r#type.starts_with(&format!("dev.botabot.{M365}."));
            if !m365 {
                return bad("only m365 events have a data.source");
            }
            match source.as_str() {
                crate::m365::SOURCE_NAVI => {}
                crate::m365::SOURCE_SPONSOR_INBOX => {
                    if self.r#type != crate::m365::MAIL_RECEIVED {
                        return bad("the sponsor's Inbox has only mail");
                    }
                    if !self.data.title.as_deref().is_some_and(crate::m365::is_inbox_title) {
                        return bad("a sponsor_inbox event's title is `Mail in <name>'s Inbox`, never a subject");
                    }
                }
                _ => return bad("data.source must be navi or sponsor_inbox"),
            }
        }
        Ok(())
    }
}

/// The kind whose events come from ms-broker's Graph source ([`crate::m365`]): its ids are
/// `m365:<ember>:<Graph id>`. Only it gets the wider id rules.
const M365: &str = "m365";

/// The longest delivery part of an `m365` id: room for `<ember>:<Graph id>`.
pub(crate) const MAX_DELIVERY: usize = 192;

fn valid_id(id: &str) -> bool {
    let Some((kind, delivery)) = id.split_once(':') else { return false };
    if kind == M365 {
        return (1..=MAX_DELIVERY).contains(&delivery.len())
            && delivery.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'='));
    }
    !kind.is_empty()
        && kind.bytes().all(|b| b.is_ascii_lowercase())
        && (1..=128).contains(&delivery.len())
        && delivery.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_type(t: &str) -> bool {
    let Some(rest) = t.strip_prefix("dev.botabot.") else { return false };
    let parts: Vec<&str> = rest.split('.').collect();
    parts.len() == 3
        && (parts[0] == M365 || parts[0].bytes().all(|b| b.is_ascii_lowercase()))
        && parts[1..].iter().all(|p| p.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
        && parts.iter().all(|p| !p.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CloudEvent {
        let mut e = CloudEvent::new(
            "linear",
            "d-1",
            "linear://org/o/team/t".into(),
            "issue",
            "created",
            "2026-12-21T10:00:00Z".into(),
        );
        e.subject = Some("BOT-1".into());
        e.data.ids.insert("issue".into(), "BOT-1".into());
        e.data.title = Some("Fix login".into());
        e
    }
    fn with_id(id: &str) -> CloudEvent {
        CloudEvent { id: id.into(), ..sample() }
    }
    fn with_type(t: &str) -> CloudEvent {
        CloudEvent { r#type: t.into(), ..sample() }
    }
    fn with_untrusted(u: bool) -> CloudEvent {
        CloudEvent { botabotuntrusted: u, ..sample() }
    }
    fn with_title(t: &str) -> CloudEvent {
        let mut e = sample();
        e.data.title = Some(t.into());
        e
    }
    fn with_time(t: &str) -> CloudEvent {
        CloudEvent { time: t.into(), ..sample() }
    }
    fn with_specversion(v: &str) -> CloudEvent {
        CloudEvent { specversion: v.into(), ..sample() }
    }

    #[test]
    fn new_sets_id_type_and_untrusted() {
        let e = CloudEvent::new(
            "linear",
            "d-1",
            "linear://org/o/team/t".into(),
            "issue",
            "created",
            "2026-12-21T10:00:00Z".into(),
        );
        assert_eq!(e.id, "linear:d-1");
        assert_eq!(e.r#type, "dev.botabot.linear.issue.created");
        assert_eq!(e.specversion, "1.0");
        assert!(e.botabotuntrusted);
    }

    #[test]
    fn json_round_trips_with_cloudevents_names() {
        let e = sample();
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();
        assert_eq!(v["type"], "dev.botabot.linear.issue.created");
        assert_eq!(v["botabotuntrusted"], true);
        assert_eq!(serde_json::from_value::<CloudEvent>(v).unwrap(), e);
    }

    #[test]
    fn absent_optionals_are_omitted_and_accepted() {
        let mut e = sample();
        e.subject = None;
        e.data = EventData::default();
        let v = serde_json::to_value(&e).unwrap();
        assert!(v.get("subject").is_none());
        assert!(v["data"].get("url").is_none() && v["data"].get("title").is_none());
        assert_eq!(serde_json::from_value::<CloudEvent>(v).unwrap(), e);
    }

    #[test]
    fn valid_sample_passes() {
        sample().validate().unwrap();
        with_title(&"x".repeat(200)).validate().unwrap();
        // Microsoft 365's: a kind with a digit, `<ember>:<Graph id>` with `=` padding.
        with_id("m365:navi:AAMk-x_y=").validate().unwrap();
        with_type("dev.botabot.m365.mail.received").validate().unwrap();
    }

    #[test]
    fn validate_rejects() {
        for bad in [
            with_id(""),
            with_id("noprefix"),
            with_id("1x:a"),
            with_id("m365:a/b"),
            with_id(&format!("m365:{}", "x".repeat(193))),
            with_type("dev.botabot.9x.mail.received"),
            // The wider rules are m365's only.
            with_id("linear:a:b"),
            with_id("linear:a="),
            with_id(&format!("linear:{}", "x".repeat(129))),
            with_id("m366:a"),
            with_type("dev.botabot.m366.mail.received"),
            with_type("linear.issue.created"),
            with_untrusted(false),
            with_title(&"x".repeat(201)),
            with_time("yesterday"),
            with_specversion("0.3"),
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }
}
