//! The sponsor's side of an ember's cards, on `:8080` with the person's own Botabot sign-in
//! (checked as `/link/taint/*` are, [`crate::link`]): only a card whose `sponsor_oid` is the
//! caller's verified oid is theirs; anyone else's is the same 404 as an unknown one.
//!
//! - `GET /link/ember/cards`: the caller's Open cards, each `{id, ember, summary, channel,
//!   draft_text, hold: {start, end} | null, state}`.
//!   `draft_hash` is the lowercase sha256 hex of `draft_text` (of `""` when null).
//! - `POST /link/ember/cards/{id}/approve {seen, text?}`: `seen` is the card's `draft_hash` as
//!   listed, required: if the ember rewrote the draft since, it's 409 `the draft changed since you
//!   looked` and nothing is sent. `text` (Edit) replaces the draft first. A mail card whose text
//!   was never recorded can only be approved with an edit.
//!   - **Mail:** the ember has no `Mail.Send`. "Botabot approvals" (`APPROVALS_APP_ID`, its only
//!     grant `Mail.Send.Shared`) gets a token on the sponsor's behalf, from the sponsor's own
//!     Microsoft 365 link (none: 403, the unlinked message), and sends the ember's draft from the
//!     ember's mailbox: `POST /users/{ember}/messages/{draft}/send`. Before that, the draft is read
//!     back with the ember's token and must be addressed to the request's sender alone (no cc, no
//!     bcc), or it's 409 `the draft's recipients changed` and nothing is sent. An edit PATCHes the
//!     draft's body first, re-pinning its recipients, as `navi_draft_reply` does.
//!   - **Chat:** the ember's own token posts the reply in the request's chat; this approval is
//!     what allows it.
//!   - The hold is left as it is: tentative, for the sponsor to accept in Outlook.
//! - `POST /link/ember/cards/{id}/decline`: the hold and the mail draft are deleted with the
//!   ember's token (already gone is fine).
//!
//! A mail draft that's no longer a draft (Graph: 404, or `isDraft` false), read before the send
//! or after a send's 404, was sent by an earlier approve whose answer was lost: the card is
//! recorded Approved and the answer says `already_sent: true`.
//!
//! Once only: each runs under the lock of the card's thread (the one the ember's tools take), and
//! only on an Open card. The Graph call comes first; only when it succeeds is the new state saved.
//! A failure leaves the card Open (502) to try again; a settled card is 409. The locked part runs
//! in its own task, so a caller hanging up mid-way can't leave a sent card unrecorded. A card with no draft
//! yet is 409 `nothing to send yet`.
//!
//! One audit line per request (ember, card, sponsor, decision); never a token, the draft's text
//! or a message body.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use connector_core::Secret;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::authz::{AGENT_REFUSED, Denied, EXPIRED, NOT_SET_UP, UNLINKED, approvals_token_for};
use crate::ember_store::{Card, CardState, Channel, Draft, Request};
use crate::ember_tools::{BODY_CHARS, GRAPH_SCOPE, GraphFail, graph_call, seg};
use crate::{Broker, Ember, LinkStore, error_json};

pub const NO_CARD: &str = "no such card";
pub const NOTHING_TO_SEND: &str = "nothing to send yet";
pub const RECIPIENTS_CHANGED: &str = "the draft's recipients changed";
pub const DRAFT_CHANGED: &str = "the draft changed since you looked";
pub const EDIT_FIRST: &str = "open the draft and edit it before approving";

fn audit(ember: &str, card: &str, sponsor: &str, decision: &str) {
    let card: String = card.chars().take(64).collect();
    log::info!("audit ember={ember} card={} sponsor={sponsor} decision={decision}", card.escape_default());
}

/// A refusal: its status, what the caller is told, and the audit decision.
struct Answer {
    status: StatusCode,
    msg: String,
    decision: &'static str,
}

fn fail(status: StatusCode, msg: &str, decision: &'static str) -> Answer {
    Answer { status, msg: msg.to_string(), decision }
}

/// The draft's text as the sponsor is shown it (`None`: none, or a mail draft whose text was
/// never recorded).
fn draft_text(card: &Card) -> Option<&str> {
    match &card.draft {
        Some(Draft::Mail { text, .. }) if !text.is_empty() => Some(text),
        Some(Draft::Chat { text }) => Some(text),
        _ => None,
    }
}

/// `draft_hash`: lowercase sha256 hex of the draft's text as shown (of `""` when there is none).
/// Approve must send it back as `seen`: what the sponsor approves is what they were shown.
pub fn draft_hash(card: &Card) -> String {
    hex::encode(Sha256::digest(draft_text(card).unwrap_or("").as_bytes()))
}

/// What the app shows of a card.
fn view(card: &Card, channel: Option<Channel>) -> Value {
    json!({
        "id": card.id,
        "ember": card.ember,
        "summary": card.summary,
        "channel": channel,
        "draft_text": draft_text(card),
        "draft_hash": draft_hash(card),
        "hold": card.hold.as_ref().map(|h| json!({"start": h.start, "end": h.end})),
        "state": card.state,
    })
}

pub(crate) async fn list<S: LinkStore>(State(b): State<Arc<Broker<S>>>, headers: HeaderMap) -> Response {
    let who = match crate::link::person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let cards = match b.pending_cards(&who.oid).await {
        Ok(c) => c,
        Err(e) => {
            log::error!("ember cards: listing {}'s cards failed: {e:#}", who.oid);
            return error_json(StatusCode::BAD_GATEWAY, "couldn't read your cards: try again shortly");
        }
    };
    let mut out = Vec::with_capacity(cards.len());
    for card in &cards {
        let channel = match b.request(&card.request_id).await {
            Ok(r) => r.map(|r| r.channel),
            Err(e) => {
                log::warn!("ember cards: reading card {}'s request failed: {e:#}", card.id);
                None
            }
        };
        out.push(view(card, channel));
    }
    axum::Json(out).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveBody {
    /// The `draft_hash` of the card as the sponsor was shown it.
    seen: String,
    #[serde(default)]
    text: Option<String>,
}

/// The approve's body: `seen`, and the edit (trimmed: not empty, at most [`BODY_CHARS`]).
fn approve_body(body: &[u8]) -> Result<(String, Option<String>), Answer> {
    let parsed = serde_json::from_slice::<ApproveBody>(body).map_err(|_| {
        let msg = "expected {\"seen\": \"<the card's draft_hash>\"} or {\"seen\": \"...\", \"text\": \"...\"}";
        fail(StatusCode::BAD_REQUEST, msg, "deny-invalid")
    })?;
    let seen = parsed.seen.trim().to_ascii_lowercase();
    let Some(text) = parsed.text else { return Ok((seen, None)) };
    let text = text.trim();
    if text.is_empty() {
        return Err(fail(StatusCode::BAD_REQUEST, "the reply is empty", "deny-invalid"));
    }
    if text.chars().count() > BODY_CHARS {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            &format!("the reply is too long (at most {BODY_CHARS} characters)"),
            "deny-invalid",
        ));
    }
    Ok((seen, Some(text.to_string())))
}

/// A card's request and ember, once the card is found to be the caller's.
struct Target {
    request: Request,
    ember: Ember,
}

async fn target<S: LinkStore>(b: &Broker<S>, oid: &str, id: &str) -> Result<Target, Answer> {
    let card = match b.card(id).await {
        Ok(Some(c)) if !c.sponsor_oid.is_empty() && c.sponsor_oid == oid => c,
        Ok(_) => return Err(fail(StatusCode::NOT_FOUND, NO_CARD, "deny-not-found")),
        Err(e) => {
            log::error!("ember cards: reading a card failed: {e:#}");
            return Err(fail(StatusCode::BAD_GATEWAY, "couldn't read the card: try again shortly", "error-store"));
        }
    };
    let request = match b.request(&card.request_id).await {
        Ok(Some(r)) => r,
        Ok(None) => return Err(fail(StatusCode::BAD_GATEWAY, "the card's request is missing", "error-store")),
        Err(e) => {
            log::error!("ember cards: reading card {}'s request failed: {e:#}", card.id);
            return Err(fail(StatusCode::BAD_GATEWAY, "couldn't read the card: try again shortly", "error-store"));
        }
    };
    let Some(ember) = b.config().embers.get(&card.ember).cloned() else {
        return Err(fail(StatusCode::BAD_GATEWAY, "this card's ember isn't registered with the broker", "error-ember"));
    };
    // The ember's sponsor changed since the card was made: nobody settles it.
    if ember.sponsor_oid != card.sponsor_oid {
        let msg = "this card's ember has another sponsor now";
        return Err(fail(StatusCode::CONFLICT, msg, "deny-sponsor-changed"));
    }
    Ok(Target { request, ember })
}

/// The card as it is now (read again under its lock), if still Open.
async fn open_now<S: LinkStore>(b: &Broker<S>, id: &str) -> Result<Card, Answer> {
    match b.card(id).await {
        Ok(Some(c)) if c.state == CardState::Open => Ok(c),
        Ok(Some(c)) => {
            let was = if c.state == CardState::Approved { "approved" } else { "declined" };
            Err(fail(StatusCode::CONFLICT, &format!("this card was already {was}"), "deny-settled"))
        }
        Ok(None) => Err(fail(StatusCode::NOT_FOUND, NO_CARD, "deny-not-found")),
        Err(e) => {
            log::error!("ember cards: reading a card failed: {e:#}");
            Err(fail(StatusCode::BAD_GATEWAY, "couldn't read the card: try again shortly", "error-store"))
        }
    }
}

fn graph_failed(e: GraphFail) -> Answer {
    log::warn!("ember cards: {}", e.message.escape_default());
    Answer { status: StatusCode::BAD_GATEWAY, msg: e.message, decision: e.decision }
}

/// The ember's Graph token.
async fn ember_token<S: LinkStore>(b: &Broker<S>, ember: &Ember) -> Result<Secret, Answer> {
    b.ember_token(ember, GRAPH_SCOPE).await.map_err(|e| {
        log::warn!("ember cards: {}'s token: {e:?}", ember.name);
        let msg = format!("{} couldn't sign in to Microsoft 365: try again shortly", ember.name);
        fail(StatusCode::BAD_GATEWAY, &msg, "error-token")
    })
}

async fn graph<S: LinkStore>(
    b: &Broker<S>,
    token: &Secret,
    method: reqwest::Method,
    path: &str,
    query: &[(&str, &str)],
    body: Option<&Value>,
) -> Result<Value, Answer> {
    let url = format!("{}/v1.0{path}", b.config().graph_base_url.trim_end_matches('/'));
    graph_call(b, token, method, &url, query, body).await.map_err(graph_failed)
}

/// A DELETE that's done when the item is already gone.
async fn delete<S: LinkStore>(b: &Broker<S>, token: &Secret, path: &str) -> Result<(), Answer> {
    let url = format!("{}/v1.0{path}", b.config().graph_base_url.trim_end_matches('/'));
    match graph_call(b, token, reqwest::Method::DELETE, &url, &[], None).await {
        Ok(_) | Err(GraphFail { status: Some(404), .. }) => Ok(()),
        Err(e) => Err(graph_failed(e)),
    }
}

async fn save<S: LinkStore>(b: &Broker<S>, card: &Card, done: &str) -> Result<(), Answer> {
    b.put_card(card).await.map_err(|e| {
        log::error!("ember cards: saving card {} failed: {e:#}", card.id);
        fail(StatusCode::BAD_GATEWAY, &format!("{done}, but the broker couldn't record it"), "error-store")
    })
}

/// Whether a draft (as Graph returns it) goes to `sender` and no one else.
fn only_to(draft: &Value, sender: &str) -> bool {
    let addresses = |k: &str| -> Vec<String> {
        draft[k]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|r| r["emailAddress"]["address"].as_str().unwrap_or("").to_string())
            .collect()
    };
    let to = addresses("toRecipients");
    to.len() == 1
        && !sender.is_empty()
        && to[0].eq_ignore_ascii_case(sender)
        && addresses("ccRecipients").is_empty()
        && addresses("bccRecipients").is_empty()
}

fn denied(d: Denied) -> Answer {
    match d {
        Denied::Unlinked => fail(StatusCode::FORBIDDEN, UNLINKED, "deny-unlinked"),
        Denied::Expired(_) => fail(StatusCode::FORBIDDEN, EXPIRED, "deny-expired"),
        Denied::NotSetUp => fail(StatusCode::FORBIDDEN, NOT_SET_UP, "deny-not-set-up"),
        Denied::AgentRefused(_) => fail(StatusCode::FORBIDDEN, AGENT_REFUSED, "deny-agent-refused"),
        Denied::Down(m) => {
            log::warn!("ember cards: the approvals token: {}", m.escape_default());
            let msg = "the Microsoft 365 broker couldn't get a token: try again shortly";
            fail(StatusCode::BAD_GATEWAY, msg, "error-token")
        }
    }
}

/// The settled card's view, or a refusal; either way the ember's name for the audit line.
type Settled = Result<(String, Value), (String, Answer)>;

/// The answer to an approve or decline, after its one audit line.
fn finish(oid: &str, id: &str, done: &'static str, r: Settled) -> Response {
    match r {
        Ok((ember, card)) => {
            audit(&ember, id, oid, done);
            axum::Json(card).into_response()
        }
        Err((ember, a)) => {
            audit(&ember, id, oid, a.decision);
            error_json(a.status, &a.msg)
        }
    }
}

pub(crate) async fn approve<S: LinkStore>(
    State(b): State<Arc<Broker<S>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let who = match crate::link::person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    // In its own task: a caller who hangs up after the send can't stop the card being recorded.
    let (b2, oid, id2) = (b.clone(), who.oid.clone(), id.clone());
    let settled = tokio::spawn(async move { approve_inner(&b2, &oid, &id2, &body).await }).await;
    finish(&who.oid, &id, "approved", settled.unwrap_or_else(|e| Err(task_failed(e))))
}

fn task_failed(e: tokio::task::JoinError) -> (String, Answer) {
    log::error!("ember cards: the task failed: {e}");
    ("-".to_string(), fail(StatusCode::BAD_GATEWAY, "the broker failed: try again", "error-task"))
}

/// Whether Graph's answer for the draft (`None`: 404) says it's no longer a draft: it was sent.
fn sent_already(draft: Option<&Value>) -> bool {
    draft.is_none_or(|d| d["isDraft"] == false)
}

/// The draft (`None`: Graph has no such message).
async fn read_draft<S: LinkStore>(b: &Broker<S>, token: &Secret, path: &str) -> Result<Option<Value>, Answer> {
    let url = format!("{}/v1.0{path}", b.config().graph_base_url.trim_end_matches('/'));
    let select = [("$select", "isDraft,toRecipients,ccRecipients,bccRecipients")];
    match graph_call(b, token, reqwest::Method::GET, &url, &select, None).await {
        Ok(v) => Ok(Some(v)),
        Err(GraphFail { status: Some(404), .. }) => Ok(None),
        Err(e) => Err(graph_failed(e)),
    }
}

async fn approve_inner<S: LinkStore>(b: &Arc<Broker<S>>, oid: &str, id: &str, body: &[u8]) -> Settled {
    let none = |a: Answer| ("-".to_string(), a);
    let (seen, text) = approve_body(body).map_err(none)?;
    let t = target(b, oid, id).await.map_err(none)?;
    let name = t.ember.name.clone();
    let at = |a: Answer| (name.clone(), a);
    let lock = b.ember_locks.get(&t.request.lock_key());
    let _held = lock.lock().await;
    let mut card = open_now(b, id).await.map_err(at)?;
    if card.draft.is_none() {
        return Err(at(fail(StatusCode::CONFLICT, NOTHING_TO_SEND, "deny-no-draft")));
    }
    if text.is_none() && draft_text(&card).is_none() {
        // A mail draft whose text was never recorded: the sponsor hasn't seen what it says.
        return Err(at(fail(StatusCode::CONFLICT, EDIT_FIRST, "deny-unseen-draft")));
    }
    // What the sponsor saw, even when editing: the ember may have rewritten it since.
    if seen != draft_hash(&card) {
        return Err(at(fail(StatusCode::CONFLICT, DRAFT_CHANGED, "deny-draft-changed")));
    }
    let mut already_sent = false;
    match (t.request.channel, card.draft.clone()) {
        (_, None) => unreachable!("checked above"),
        (Channel::Mail, Some(Draft::Mail { message_id, text: drafted })) => {
            // The sponsor's own link first: unlinked, nothing is touched.
            let approvals = approvals_token_for(b, oid).await.map_err(|d| at(denied(d)))?;
            let token = ember_token(b, &t.ember).await.map_err(at)?;
            let draft_path = format!("/me/messages/{}", seg(&message_id));
            let mut text_now = drafted;
            if let Some(text) = text {
                let patch = json!({
                    "body": {"contentType": "text", "content": text},
                    "toRecipients": [{"emailAddress": {"address": t.request.sender_address}}],
                    "ccRecipients": [],
                    "bccRecipients": [],
                });
                graph(b, &token, reqwest::Method::PATCH, &draft_path, &[], Some(&patch)).await.map_err(at)?;
                // The draft says this now, whether or not the send below goes through.
                card.draft = Some(Draft::Mail { message_id: message_id.clone(), text: text.clone() });
                save(b, &card, "the draft was edited").await.map_err(at)?;
                text_now = text;
            }
            let draft = read_draft(b, &token, &draft_path).await.map_err(at)?;
            if sent_already(draft.as_ref()) {
                // An earlier approve sent it and couldn't record it: record it now.
                already_sent = true;
            } else if !draft.as_ref().is_some_and(|d| only_to(d, &t.request.sender_address)) {
                return Err(at(fail(StatusCode::CONFLICT, RECIPIENTS_CHANGED, "deny-recipients-changed")));
            } else {
                let send = format!("/users/{}/messages/{}/send", seg(&t.ember.address), seg(&message_id));
                let url = format!("{}/v1.0{send}", b.config().graph_base_url.trim_end_matches('/'));
                match graph_call(b, &approvals, reqwest::Method::POST, &url, &[], None).await {
                    Ok(_) => {}
                    // Gone: sent by an approve whose answer was lost, if Graph says it's no draft.
                    Err(e @ GraphFail { status: Some(404), .. }) => {
                        if !sent_already(read_draft(b, &token, &draft_path).await.map_err(at)?.as_ref()) {
                            return Err(at(graph_failed(e)));
                        }
                        already_sent = true;
                    }
                    Err(e) => return Err(at(graph_failed(e))),
                }
            }
            card.draft = Some(Draft::Mail { message_id, text: text_now });
        }
        (Channel::Chat, Some(Draft::Chat { text: drafted })) => {
            let text = text.unwrap_or(drafted);
            let token = ember_token(b, &t.ember).await.map_err(at)?;
            let message = json!({"body": {"contentType": "text", "content": text}});
            let path = format!("/chats/{}/messages", seg(&t.request.thread));
            graph(b, &token, reqwest::Method::POST, &path, &[], Some(&message)).await.map_err(at)?;
            card.draft = Some(Draft::Chat { text });
        }
        _ => {
            let msg = "the card's draft doesn't match its request";
            return Err(at(fail(StatusCode::BAD_GATEWAY, msg, "error-draft")));
        }
    }
    card.state = CardState::Approved;
    save(b, &card, "the reply was sent").await.map_err(at)?;
    let mut v = view(&card, Some(t.request.channel));
    if already_sent {
        v["already_sent"] = json!(true);
    }
    Ok((name, v))
}

pub(crate) async fn decline<S: LinkStore>(
    State(b): State<Arc<Broker<S>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let who = match crate::link::person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let (b2, oid, id2) = (b.clone(), who.oid.clone(), id.clone());
    let settled = tokio::spawn(async move { decline_inner(&b2, &oid, &id2).await }).await;
    finish(&who.oid, &id, "declined", settled.unwrap_or_else(|e| Err(task_failed(e))))
}

async fn decline_inner<S: LinkStore>(b: &Broker<S>, oid: &str, id: &str) -> Settled {
    let t = target(b, oid, id).await.map_err(|a| ("-".to_string(), a))?;
    let name = t.ember.name.clone();
    let at = |a: Answer| (name.clone(), a);
    let lock = b.ember_locks.get(&t.request.lock_key());
    let _held = lock.lock().await;
    let mut card = open_now(b, id).await.map_err(at)?;
    let token = ember_token(b, &t.ember).await.map_err(at)?;
    if let Some(event) = &card.hold_event_id {
        let path = format!("/users/{}/calendar/events/{}", seg(&t.ember.sponsor), seg(event));
        delete(b, &token, &path).await.map_err(at)?;
    }
    if let Some(Draft::Mail { message_id, .. }) = &card.draft {
        delete(b, &token, &format!("/me/messages/{}", seg(message_id))).await.map_err(at)?;
    }
    card.state = CardState::Declined;
    save(b, &card, "the hold and the draft were removed").await.map_err(at)?;
    Ok((name, view(&card, Some(t.request.channel))))
}
