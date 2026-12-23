//! The embers' records: the requests that wake them, the cards they leave for their sponsor, and
//! (Task 7) the delta tokens of their mail and chat sources.
//!
//! Each record is a ConfigMap in the broker's namespace, through the same store as the links
//! ([`LinkStore::put_record`]): named `ember-rec-<first 20 hex of sha256(kind + id)>`, labelled
//! `botabot.dev/ember-rec: <kind>`, holding `kind`, `id` and the record as JSON. Nothing token-like
//! goes in one: ids, addresses, a subject, a summary and a chat draft's text.
//!
//! Kinds: `request` (by request id), `session` (by kagent session id: the session's latest
//! request, `{"request": <id>}`) and `card` (by card id).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Broker, LinkStore};

const REQUEST: &str = "request";
const SESSION: &str = "session";
const CARD: &str = "card";

/// Where a request came from, and where its reply goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Mail,
    Chat,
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
    /// The Graph id of the message, in the ember's mailbox or in the chat.
    pub message_id: String,
}

/// The reply an ember drafted: a mail draft in its own mailbox, or a chat message's text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Draft {
    Mail { message_id: String },
    Chat { text: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CardState {
    Open,
    Approved,
    Declined,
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
    /// `None` until `navi_draft_reply`.
    pub draft: Option<Draft>,
    pub state: CardState,
    /// Whether the sponsor was messaged in Teams about it: at most once per card.
    #[serde(default)]
    pub asked: bool,
}

/// One lock per request, held while a tool reads, changes and writes back the request's card, so
/// two tool calls at once can't each make a card or lose the other's change.
#[derive(Default)]
pub(crate) struct Locks(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl Locks {
    pub(crate) fn get(&self, request_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.0.lock().unwrap().entry(request_id.to_string()).or_default().clone()
    }
}

impl<S: LinkStore> Broker<S> {
    /// Records `r`, and makes it its session's request. (Task 7's wake writes them.)
    #[cfg_attr(not(test), allow(dead_code))]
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

    pub(crate) async fn put_card(&self, c: &Card) -> anyhow::Result<()> {
        self.store().put_record(CARD, &c.id, &serde_json::to_value(c)?).await
    }

    /// Every card, in no order. One that can't be read is skipped.
    pub(crate) async fn cards(&self) -> anyhow::Result<Vec<Card>> {
        Ok(self.store().records(CARD).await?.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect())
    }

    /// The Open cards whose sponsor is `sponsor_oid`. (Task 8's `/link/ember/cards` lists them.)
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn pending_cards(&self, sponsor_oid: &str) -> anyhow::Result<Vec<Card>> {
        let mut cards: Vec<Card> = self
            .cards()
            .await?
            .into_iter()
            .filter(|c| c.state == CardState::Open && !c.sponsor_oid.is_empty() && c.sponsor_oid == sponsor_oid)
            .collect();
        cards.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(cards)
    }

    /// `request_id`'s Open card, if it has one.
    pub(crate) async fn open_card_for(&self, request_id: &str) -> anyhow::Result<Option<Card>> {
        Ok(self.cards().await?.into_iter().find(|c| c.request_id == request_id && c.state == CardState::Open))
    }
}
