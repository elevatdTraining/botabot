//! The embers' records: the requests that wake them, the cards they leave for their sponsor, and
//! (Task 7) the delta tokens of their mail and chat sources.
//!
//! Each record is a ConfigMap or Secret in the broker's namespace, through the same store as the
//! links ([`LinkStore::put_record`]): named `ember-rec-<first 20 hex of sha256(kind/id)>`, labelled
//! `botabot.dev/ember-rec: <kind>`, holding `kind`, `id` and the record as JSON. Nothing token-like
//! goes in one: ids, addresses, a subject, a summary, a hold's times and a draft's text.
//!
//! Kinds: `request` (by request id), `session` (by kagent session id: the session's latest
//! request, `{"request": <id>}`), `card` (by card id), and for the wake ([`crate::ember_source`]):
//! `thread` (by `<ember>:<thread>`: its session, `{"session": <id>}`), `woke` (by event id: the
//! wake's message went to the session), `source` (by ember: `{since, mail_delta}`, where the mail
//! delta goes on from; by `<ember>:sponsor_inbox`: the same for the sponsor's Inbox), `chat-mark`
//! (by `<ember>:<chat id>`: the last message seen, `{"message_id": <id>}`) and `message` (by
//! `<ember>:<internetMessageId>`: the request that message made, `{"request": <id>}`, so its copy
//! in the other mailbox makes no second one).
//!
//! The kinds that can hold mail text (`request`, `card`, `message`, and `shown`,
//! [`crate::shown`]) are Secrets; the rest ConfigMaps ([`crate::store::SECRET_KINDS`]). The hourly
//! [`sweep`] removes settled cards and unreferenced requests, `woke` and `message` records after
//! [`RETENTION`] (30 days), and shown blocks then or once their session is gone.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Broker, LinkStore};

const REQUEST: &str = "request";
const SESSION: &str = "session";
const CARD: &str = "card";
pub(crate) const THREAD: &str = "thread";
pub(crate) const WOKE: &str = "woke";
pub(crate) const SOURCE: &str = "source";
pub(crate) const CHAT_MARK: &str = "chat-mark";
const MESSAGE: &str = "message";

/// Where a request came from, and where its reply goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Mail,
    Chat,
}

/// Which mailbox or chat a request was found in: where `navi_read_request` reads it from (always
/// with the ember's own token).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The ember's own mailbox (`/me`). What a request recorded before sources existed was.
    #[default]
    NaviMail,
    /// One of the ember's Teams chats.
    NaviChat,
    /// The sponsor's Inbox, shared with the ember (`/users/{sponsor}`).
    SponsorInbox,
}

/// One message that woke an ember, as its wake recorded it (Task 7). The tools take every target
/// from here (and from the [`crate::Ember`]), never from their arguments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    /// The ember's name.
    pub ember: String,
    /// The kagent session working on it.
    pub session: String,
    /// The mail conversation id, or the chat id.
    pub thread: String,
    pub channel: Channel,
    pub sender_oid: String,
    pub sender_address: String,
    pub subject: String,
    /// RFC 3339.
    pub received: String,
    /// The Graph id of the message, in the mailbox or chat its `source` names.
    pub message_id: String,
    #[serde(default)]
    pub source: Source,
    /// The mail's RFC 5322 `Message-ID` (Graph's `internetMessageId`); `None` for a chat.
    #[serde(default)]
    pub internet_message_id: Option<String>,
}

impl Request {
    /// What [`Locks`] keys this request's thread by.
    pub(crate) fn lock_key(&self) -> String {
        format!("{}:{}", self.ember, self.thread)
    }
}

/// The reply an ember drafted: only text on the card (what the sponsor is shown). The ember writes
/// to no mailbox; a mail reply is sent from the sponsor's when they approve it. (A record from
/// before this still carries a `message_id`: it's ignored.)
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Draft {
    Mail {
        #[serde(default)]
        text: String,
    },
    Chat {
        text: String,
    },
}

/// When the tentative hold is, as placed: RFC 3339, UTC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldTimes {
    pub start: String,
    pub end: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CardState {
    Open,
    /// The sponsor approved it and the reply is on its way; left so if the broker stopped
    /// mid-send. Never sent again: only dismissed.
    Sending,
    Approved,
    Declined,
    /// A Sending card the sponsor dismissed (the reply may or may not have gone).
    Dismissed,
}

/// What an ember asks its sponsor to approve: one per request, Open until the sponsor acts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub id: String,
    pub ember: String,
    /// The only one who may see and settle it.
    pub sponsor_oid: String,
    pub request_id: String,
    /// Empty until `navi_ask_sponsor`.
    pub summary: String,
    /// The tentative hold on the sponsor's calendar.
    pub hold_event_id: Option<String>,
    /// When that hold is (shown on the card).
    #[serde(default)]
    pub hold: Option<HoldTimes>,
    /// `None` until `navi_draft_reply`.
    pub draft: Option<Draft>,
    pub state: CardState,
    /// Whether the sponsor was messaged in Teams about it: at most once per card.
    #[serde(default)]
    pub asked: bool,
    /// The request's thread: a later request in it (Jamie replying) works on this card while it
    /// is Open, and makes no second one.
    #[serde(default)]
    pub thread: String,
    /// When the card was made (RFC 3339, UTC): where the app places it among the sponsor's
    /// messages. None: a card from before this was kept.
    #[serde(default)]
    pub created: Option<String>,
}

/// One lock per thread (`<ember>:<thread>`), held while a tool reads, changes and writes back the
/// thread's card, so two tool calls at once can't each make a card or lose the other's change. The
/// wake keys its own (`wake:<ember>:<thread>`) while it finds or makes the thread's session.
#[derive(Default)]
pub(crate) struct Locks(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl Locks {
    pub(crate) fn get(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.0.lock().unwrap().entry(key.to_string()).or_default().clone()
    }
}

impl<S: LinkStore> Broker<S> {
    /// Records `r`, and makes it its session's request. (The wake writes them.)
    pub(crate) async fn put_request(&self, r: &Request) -> anyhow::Result<()> {
        self.store().put_record(REQUEST, &r.id, &serde_json::to_value(r)?).await?;
        self.store().put_record(SESSION, &r.session, &json!({ "request": r.id })).await
    }

    /// The latest request recorded for `session`, if any.
    pub(crate) async fn request_for_session(&self, session: &str) -> anyhow::Result<Option<Request>> {
        let Some(pointer) = self.store().get_record(SESSION, session).await? else { return Ok(None) };
        let Some(id) = pointer["request"].as_str() else { return Ok(None) };
        let Some(r) = self.store().get_record(REQUEST, id).await? else { return Ok(None) };
        let r: Request = serde_json::from_value(r).context("reading an ember request")?;
        Ok((r.session == session).then_some(r))
    }

    /// The request `id`, if recorded.
    pub(crate) async fn request(&self, id: &str) -> anyhow::Result<Option<Request>> {
        let Some(r) = self.store().get_record(REQUEST, id).await? else { return Ok(None) };
        Ok(Some(serde_json::from_value(r).context("reading an ember request")?))
    }

    /// The card `id`, if there is one.
    pub(crate) async fn card(&self, id: &str) -> anyhow::Result<Option<Card>> {
        let Some(c) = self.store().get_record(CARD, id).await? else { return Ok(None) };
        Ok(Some(serde_json::from_value(c).context("reading an ember card")?))
    }

    pub(crate) async fn put_card(&self, c: &Card) -> anyhow::Result<()> {
        self.store().put_record(CARD, &c.id, &serde_json::to_value(c)?).await
    }

    /// Every card, in no order. One that can't be read is skipped.
    pub(crate) async fn cards(&self) -> anyhow::Result<Vec<Card>> {
        Ok(self.store().records(CARD).await?.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect())
    }

    /// The Open and Sending cards whose sponsor is `sponsor_oid` (`/link/ember/cards` lists them:
    /// a Sending one so the sponsor can check their Sent Items and dismiss it).
    pub(crate) async fn pending_cards(&self, sponsor_oid: &str) -> anyhow::Result<Vec<Card>> {
        let mut cards: Vec<Card> = self
            .cards()
            .await?
            .into_iter()
            .filter(|c| {
                matches!(c.state, CardState::Open | CardState::Sending)
                    && !c.sponsor_oid.is_empty()
                    && c.sponsor_oid == sponsor_oid
            })
            .collect();
        cards.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(cards)
    }

    /// `request_id`'s Open card, if it has one.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn open_card_for(&self, request_id: &str) -> anyhow::Result<Option<Card>> {
        Ok(self.cards().await?.into_iter().find(|c| c.request_id == request_id && c.state == CardState::Open))
    }

    /// The card `r` works on: its own, or the one an earlier request in its thread left, while
    /// it is Open or Sending (an Open one first). The tools refuse to change a Sending one.
    pub(crate) async fn open_card_in_thread(&self, r: &Request) -> anyhow::Result<Option<Card>> {
        let mine: Vec<Card> = self
            .cards()
            .await?
            .into_iter()
            .filter(|c| {
                matches!(c.state, CardState::Open | CardState::Sending)
                    && (c.request_id == r.id || (c.ember == r.ember && !c.thread.is_empty() && c.thread == r.thread))
            })
            .collect();
        let open = mine.iter().position(|c| c.state == CardState::Open);
        Ok(open.or((!mine.is_empty()).then_some(0)).map(|i| mine[i].clone()))
    }

    /// Whether `ember`'s `thread` has cards and none of them is Open or Sending: its work is
    /// settled. (A Sending card's reply may be on its way, or may have gone before the broker
    /// stopped: the thread stays in its session until the sponsor dismisses it.)
    pub(crate) async fn thread_settled(&self, ember: &str, thread: &str) -> anyhow::Result<bool> {
        let cards: Vec<Card> =
            self.cards().await?.into_iter().filter(|c| c.ember == ember && c.thread == thread).collect();
        Ok(!cards.is_empty() && cards.iter().all(|c| !matches!(c.state, CardState::Open | CardState::Sending)))
    }

    /// The request the mail with RFC 5322 `Message-ID` `imid` made for `ember`, if it made one.
    pub(crate) async fn message_request(&self, ember: &str, imid: &str) -> anyhow::Result<Option<Request>> {
        let Some(v) = self.store().get_record(MESSAGE, &format!("{ember}:{imid}")).await? else { return Ok(None) };
        let Some(id) = v["request"].as_str() else { return Ok(None) };
        self.request(id).await
    }

    pub(crate) async fn put_message_request(&self, ember: &str, imid: &str, request: &str) -> anyhow::Result<()> {
        let at = format_rfc3339(time::OffsetDateTime::now_utc());
        self.store().put_record(MESSAGE, &format!("{ember}:{imid}"), &json!({ "request": request, AT: at })).await
    }

    /// The kagent session working on `ember`'s `thread`, if one was made.
    pub(crate) async fn thread_session(&self, ember: &str, thread: &str) -> anyhow::Result<Option<String>> {
        let v = self.store().get_record(THREAD, &format!("{ember}:{thread}")).await?;
        Ok(v.and_then(|v| v["session"].as_str().map(String::from)))
    }

    pub(crate) async fn put_thread_session(&self, ember: &str, thread: &str, session: &str) -> anyhow::Result<()> {
        self.store().put_record(THREAD, &format!("{ember}:{thread}"), &json!({ "session": session })).await
    }
}

// ---------------------------------------------------------------------------
// Retention
// ---------------------------------------------------------------------------

/// How long a settled record, or a shown block, is kept.
pub const RETENTION: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 3600);

/// When the sweep first saw a record that says no time of its own (RFC 3339).
const AT: &str = "at";

fn parse_rfc3339(t: &str) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(t.trim(), &time::format_description::well_known::Rfc3339).ok()
}

pub(crate) fn format_rfc3339(t: time::OffsetDateTime) -> String {
    t.replace_nanosecond(0).unwrap_or(t).format(&time::format_description::well_known::Rfc3339).unwrap_or_default()
}

/// Whether `record` (of `kind`, id `id`) is older than [`RETENTION`] at `now`, by its first
/// readable time among `fields` (then `at`). With none, it is stamped `at` = `now` and kept: it
/// goes [`RETENTION`] after the sweep first saw it.
async fn expired<S: LinkStore>(
    b: &Broker<S>,
    kind: &str,
    id: &str,
    record: &serde_json::Value,
    fields: &[&str],
    now: time::OffsetDateTime,
) -> anyhow::Result<bool> {
    let when = fields.iter().chain(&[AT]).find_map(|f| record[*f].as_str().and_then(parse_rfc3339));
    match when {
        Some(t) => Ok(now - t > RETENTION),
        None => {
            let mut stamped = record.clone();
            if let Some(o) = stamped.as_object_mut() {
                o.insert(AT.into(), json!(format_rfc3339(now)));
                b.store().put_record(kind, id, &stamped).await?;
            }
            Ok(false)
        }
    }
}

/// The retention sweep (hourly, beside [`crate::taint::sweep`]): mail text isn't kept for ever.
pub async fn sweep<S: LinkStore>(b: &Broker<S>) -> anyhow::Result<usize> {
    sweep_at(b, time::OffsetDateTime::now_utc()).await
}

/// [`sweep`] as of `now`. Removes shown blocks whose asking session is gone or that are older than
/// [`RETENTION`] ([`crate::shown::sweep_shown`]); settled cards (approved, declined, dismissed)
/// older than that; requests older than that that no Open or Sending card names; and `woke` and
/// `message` records older than that. Open and Sending cards are never removed. Returns how many
/// records went.
pub async fn sweep_at<S: LinkStore>(b: &Broker<S>, now: time::OffsetDateTime) -> anyhow::Result<usize> {
    let mut removed = crate::shown::sweep_shown(b, now).await?;
    let mut keep_requests = std::collections::HashSet::new();
    for (id, v) in b.store().entries(CARD).await? {
        let Ok(card) = serde_json::from_value::<Card>(v.clone()) else { continue };
        if matches!(card.state, CardState::Open | CardState::Sending) {
            keep_requests.insert(card.request_id);
            continue;
        }
        if expired(b, CARD, &id, &v, &["created"], now).await? {
            b.store().delete_record(CARD, &id).await?;
            log::info!("audit ember-rec=card id={} decision=swept", id.escape_default());
            removed += 1;
        }
    }
    for (id, v) in b.store().entries(REQUEST).await? {
        if keep_requests.contains(&id) {
            continue;
        }
        if expired(b, REQUEST, &id, &v, &["received"], now).await? {
            b.store().delete_record(REQUEST, &id).await?;
            log::info!("audit ember-rec=request id={} decision=swept", id.escape_default());
            removed += 1;
        }
    }
    for kind in [WOKE, MESSAGE] {
        for (id, v) in b.store().entries(kind).await? {
            if expired(b, kind, &id, &v, &[], now).await? {
                b.store().delete_record(kind, &id).await?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}
