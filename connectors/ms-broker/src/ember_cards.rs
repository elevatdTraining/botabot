//! The sponsor's side of an ember's cards, on `:8080` with the person's own Botabot sign-in
//! (checked as `/link/taint/*` are, [`crate::link`]): only a card whose `sponsor_oid` is the
//! caller's verified oid is theirs; anyone else's is the same 404 as an unknown one.
//!
//! - `GET /link/ember/cards`: the caller's Open and Sending cards, each `{id, ember, summary,
//!   channel, draft_text, draft_hash, hold: {start, end} | null, state}` (`state`: `open` or
//!   `sending`), and `created` (RFC 3339, null for a card from before it was kept). `draft_hash`
//!   is the lowercase sha256 hex of `draft_text` (of `""` when null).
//! - `GET /link/ember/mine`: `{"name"}`, the caller's ember (the one whose `sponsor_oid` is
//!   theirs), or `{"name": null}`. The app names the pinned conversation after it.
//! - `POST /link/ember/cards/{id}/approve {seen, text?}`: `seen` is the card's `draft_hash` as
//!   listed, required: if the ember rewrote the draft since, it's 409 `the draft changed since you
//!   looked` and nothing is sent. `text` (Edit) replaces the draft first. A mail card whose text
//!   was never recorded can only be approved with an edit.
//!
//!   **The reply is sent from the sponsor**, through "Botabot approvals", with a token from an
//!   on-behalf-of exchange of **the app's approval token** ([`APPROVAL_HEADER`]: the sponsor's own
//!   token for the blueprint, `api://<blueprint>/access_as_user`, acquired for this click, at most
//!   10 minutes old, the same oid as the bearer [`crate::link::person`] just verified): never the
//!   bearer itself (its audience is Botabot's server API, which an agent identity's OBO refuses),
//!   never the sponsor's stored Microsoft 365 link, and never cached. Missing or invalid: 401
//!   [`APPROVAL_SIGN_IN`]; another person's or an agent's: 403; the card stays Open. Who it goes to comes from the card's request, never from the body or the ember:
//!   - mail found in the sponsor's Inbox ([`Source::SponsorInbox`]): `POST
//!     /me/messages/{message_id}/reply`, to the sender only, the draft as its comment
//!     (`Mail.Send`);
//!   - mail to the ember ([`Source::NaviMail`]): a new mail from the sponsor, `POST /me/sendMail`,
//!     to the sender only, subject `RE: <subject>` (`Mail.Send`);
//!   - a chat with the ember ([`Source::NaviChat`]): the sponsor's own 1:1 chat with the sender
//!     (`POST /chats` oneOnOne with both of them, which gives the chat they already have or makes
//!     it), then `POST /chats/{id}/messages` (`ChatMessage.Send Chat.Create`). Nothing is posted
//!     in the ember's chat.
//!
//!   The hold is left as it is: tentative, for the sponsor to accept in Outlook.
//! - `POST /link/ember/cards/{id}/decline`: the hold is deleted with the ember's token (already
//!   gone is fine). The draft is only text on the card: there's nothing else to remove.
//! - `POST /link/ember/cards/{id}/dismiss`: only for a Sending card (the broker stopped mid-send,
//!   so the reply may have gone): it becomes Dismissed, and the hold stays.
//!
//! Once only: each runs under the lock of the card's thread (the one the ember's tools take), and
//! approve and decline only on an Open card. The card's request is read again under the lock (the
//! sponsor's copy of a mail may have taken it over); if that moved it to another thread, the lock
//! is dropped and the new thread's taken (at most 3 tries, then 409 `try again`). An approve saves
//! the card **Sending** before its Graph send and **Approved** after. A send Graph surely refused
//! (any 4xx or 5xx but 502/503/504, or a failed create-chat) puts it back Open (502) to try again;
//! no answer (unreachable, timed out, unreadable) or 502/503/504 from the sending call leaves it
//! Sending, 502 [`MAYBE_SENT`]. A card found Sending is 409 [`MAYBE_SENT`] to approve or decline:
//! it can only be dismissed. Any other settled state is 409. A request whose sender is the sponsor
//! is 409 `can't reply to yourself`, before any token is asked for. The locked part runs in its own task, so a caller hanging up
//! mid-way can't leave a sent card unrecorded. A card with no draft yet is 409 `nothing to send
//! yet`.
//!
//! One audit line per request (ember, card, sponsor, decision, channel); never a token, the
//! draft's text, a subject or an address.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use connector_core::Secret;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::agentid::{APPROVALS_CHAT_SCOPE, APPROVALS_MAIL_SCOPE};
use crate::ember_store::{Card, CardState, Channel, Draft, Request, Source};
use crate::ember_tools::{BODY_CHARS, GRAPH_SCOPE, GraphFail, graph_call, seg};
use crate::{Broker, Ember, LinkStore, TokenError, error_json};

pub const NO_CARD: &str = "no such card";
pub const NOTHING_TO_SEND: &str = "nothing to send yet";
pub const DRAFT_CHANGED: &str = "the draft changed since you looked";
pub const EDIT_FIRST: &str = "open the draft and edit it before approving";
/// A Sending card: the broker stopped mid-send, so the reply may have gone.
pub const MAYBE_SENT: &str = "this may have been sent — check your Sent Items";
pub const APPROVALS_NOT_SET_UP: &str = "Botabot approvals isn't set up to send for you yet; tell the lab's admin";
pub const APPROVALS_REFUSED: &str = "Microsoft 365 wouldn't let Botabot approvals send this as you: sign in to Botabot again and retry; if that doesn't help, tell the lab's admin";

fn audit(tag: &Tag, card: &str, sponsor: &str, decision: &str) {
    let card: String = card.chars().take(64).collect();
    log::info!(
        "audit ember={} card={} sponsor={sponsor} decision={decision} channel={}",
        tag.ember,
        card.escape_default(),
        tag.channel
    );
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

/// What the audit line names besides the card: its ember and channel (`-` until known).
#[derive(Clone)]
struct Tag {
    ember: String,
    channel: &'static str,
}

impl Tag {
    fn none() -> Tag {
        Tag { ember: "-".into(), channel: "-" }
    }

    fn of(ember: &Ember, request: &Request) -> Tag {
        let channel = match request.channel {
            Channel::Mail => "mail",
            Channel::Chat => "chat",
        };
        Tag { ember: ember.name.clone(), channel }
    }
}

/// The draft's text as the sponsor is shown it (`None`: none, or a mail draft whose text was
/// never recorded).
fn draft_text(card: &Card) -> Option<&str> {
    match &card.draft {
        Some(Draft::Mail { text }) if !text.is_empty() => Some(text),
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
        "created": card.created,
    })
}

/// `GET /link/ember/mine`: the caller's ember's name, or null.
pub(crate) async fn mine<S: LinkStore>(State(b): State<Arc<Broker<S>>>, headers: HeaderMap) -> Response {
    let who = match crate::link::person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let name = b
        .config()
        .embers
        .iter()
        .find(|e| !e.sponsor_oid.is_empty() && e.sponsor_oid == who.oid)
        .map(|e| e.name.clone());
    axum::Json(json!({ "name": name })).into_response()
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

fn store_failed(e: anyhow::Error) -> Answer {
    log::error!("ember cards: reading the store failed: {e:#}");
    fail(StatusCode::BAD_GATEWAY, "couldn't read the card: try again shortly", "error-store")
}

/// A card's request and ember, once the card is found to be the caller's.
struct Target {
    request: Request,
    ember: Ember,
}

async fn target<S: LinkStore>(b: &Broker<S>, oid: &str, id: &str) -> Result<Target, Answer> {
    let card = match b.card(id).await.map_err(store_failed)? {
        Some(c) if !c.sponsor_oid.is_empty() && c.sponsor_oid == oid => c,
        _ => return Err(fail(StatusCode::NOT_FOUND, NO_CARD, "deny-not-found")),
    };
    let request = request_of(b, &card).await?;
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

/// The card's request, as stored now.
async fn request_of<S: LinkStore>(b: &Broker<S>, card: &Card) -> Result<Request, Answer> {
    match b.request(&card.request_id).await.map_err(store_failed)? {
        Some(r) => Ok(r),
        None => Err(fail(StatusCode::BAD_GATEWAY, "the card's request is missing", "error-store")),
    }
}

/// The card as it is now (read again under its lock).
async fn card_now<S: LinkStore>(b: &Broker<S>, id: &str) -> Result<Card, Answer> {
    match b.card(id).await.map_err(store_failed)? {
        Some(c) => Ok(c),
        None => Err(fail(StatusCode::NOT_FOUND, NO_CARD, "deny-not-found")),
    }
}

/// How often [`lock_thread`] follows a request that moved to another thread.
const LOCK_TRIES: usize = 3;

/// The lock of `first`'s thread, and the request as it is under it. A takeover re-points the
/// request's thread while holding the old thread's lock, so the key read before locking may be
/// stale: then the lock is dropped and the new thread's taken, a few times at most (then 409).
async fn lock_thread<S: LinkStore>(
    b: &Broker<S>,
    first: &Request,
) -> Result<(tokio::sync::OwnedMutexGuard<()>, Request), Answer> {
    let mut key = first.lock_key();
    for _ in 0..LOCK_TRIES {
        let held = b.ember_locks.get(&key).lock_owned().await;
        let now = match b.request(&first.id).await.map_err(store_failed)? {
            Some(r) => r,
            None => return Err(fail(StatusCode::BAD_GATEWAY, "the card's request is missing", "error-store")),
        };
        if now.lock_key() == key {
            return Ok((held, now));
        }
        drop(held);
        key = now.lock_key();
    }
    Err(fail(StatusCode::CONFLICT, "try again", "deny-moved"))
}

/// The card as it is now, if still Open.
async fn open_now<S: LinkStore>(b: &Broker<S>, id: &str) -> Result<Card, Answer> {
    let c = card_now(b, id).await?;
    let (msg, decision) = match c.state {
        CardState::Open => return Ok(c),
        CardState::Sending => (MAYBE_SENT, "deny-maybe-sent"),
        CardState::Approved => ("this card was already approved", "deny-settled"),
        CardState::Dismissed => ("this card was dismissed", "deny-settled"),
        CardState::Declined => ("this card was already declined", "deny-settled"),
    };
    Err(fail(StatusCode::CONFLICT, msg, decision))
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
    body: Option<&Value>,
) -> Result<Value, GraphFail> {
    let url = format!("{}/v1.0{path}", b.config().graph_base_url.trim_end_matches('/'));
    graph_call(b, token, method, &url, &[], body).await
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

/// Why Botabot approvals got no token for this click. Entra's error code is logged; nothing else.
fn token_refused(e: TokenError) -> Answer {
    log::warn!("ember cards: the approvals token: {e:?}");
    match e {
        TokenError::NotSetUp(_) => fail(StatusCode::FORBIDDEN, APPROVALS_NOT_SET_UP, "deny-not-set-up"),
        TokenError::Grant(_) | TokenError::Consent(_) => {
            fail(StatusCode::FORBIDDEN, APPROVALS_REFUSED, "deny-approvals-refused")
        }
        TokenError::Refused(_) | TokenError::Unreachable(_) => {
            let msg = "the Microsoft 365 broker couldn't get a token: try again shortly";
            fail(StatusCode::BAD_GATEWAY, msg, "error-token")
        }
    }
}

/// The settled card's view, or a refusal; either way what its audit line names.
type Settled = Result<(Tag, Value), (Tag, Answer)>;

/// The answer to an approve, decline or dismiss, after its one audit line.
fn finish(oid: &str, id: &str, done: &'static str, r: Settled) -> Response {
    match r {
        Ok((tag, card)) => {
            audit(&tag, id, oid, done);
            axum::Json(card).into_response()
        }
        Err((tag, a)) => {
            audit(&tag, id, oid, a.decision);
            error_json(a.status, &a.msg)
        }
    }
}

fn task_failed(e: tokio::task::JoinError) -> (Tag, Answer) {
    log::error!("ember cards: the task failed: {e}");
    (Tag::none(), fail(StatusCode::BAD_GATEWAY, "the broker failed: try again", "error-task"))
}

/// Where an approved reply goes, all from the card's request.
enum Reply {
    /// A reply to the message in the sponsor's Inbox, to its sender only.
    Inbox { message_id: String, to: String },
    /// A new mail from the sponsor to the sender of mail that came to the ember.
    NewMail { subject: String, to: String },
    /// A message in the sponsor's own 1:1 chat with the sender (the sender's oid).
    Chat { with: String },
}

impl Reply {
    fn of(r: &Request, card: &Card) -> Result<Reply, Answer> {
        let mismatch = || {
            let msg = "the card's draft doesn't match its request";
            fail(StatusCode::BAD_GATEWAY, msg, "error-draft")
        };
        let no_sender = || fail(StatusCode::BAD_GATEWAY, "the card's request has no usable sender", "error-request");
        let address = || {
            let a = r.sender_address.trim();
            let plain = a.contains('@') && !a.chars().any(|c| c.is_whitespace() || c.is_control());
            if plain { Ok(a.to_string()) } else { Err(no_sender()) }
        };
        match (r.source, r.channel, &card.draft) {
            (Source::SponsorInbox, Channel::Mail, Some(Draft::Mail { .. })) => {
                if r.message_id.trim().is_empty() {
                    return Err(no_sender());
                }
                Ok(Reply::Inbox { message_id: r.message_id.trim().to_string(), to: address()? })
            }
            (Source::NaviMail, Channel::Mail, Some(Draft::Mail { .. })) => {
                Ok(Reply::NewMail { subject: re_subject(&r.subject), to: address()? })
            }
            (Source::NaviChat, Channel::Chat, Some(Draft::Chat { .. })) => {
                let oid = r.sender_oid.trim();
                if oid.is_empty() || !oid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
                    return Err(no_sender());
                }
                Ok(Reply::Chat { with: oid.to_string() })
            }
            _ => Err(mismatch()),
        }
    }

    fn scope(&self) -> &'static str {
        match self {
            Reply::Inbox { .. } | Reply::NewMail { .. } => APPROVALS_MAIL_SCOPE,
            Reply::Chat { .. } => APPROVALS_CHAT_SCOPE,
        }
    }
}

/// `RE: <subject>`, unless it already starts with `RE:` (any case).
fn re_subject(subject: &str) -> String {
    let s = subject.trim();
    if s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("re:")) {
        s.to_string()
    } else if s.is_empty() {
        "RE:".to_string()
    } else {
        format!("RE: {s}")
    }
}

fn recipient(address: &str) -> Value {
    json!([{"emailAddress": {"address": address}}])
}

/// Why a send failed: whether it surely didn't go (`maybe_sent: false`: the card can be Open
/// again) or it may have.
struct SendFail {
    answer: Answer,
    maybe_sent: bool,
}

impl SendFail {
    /// Before the sending call: nothing went.
    fn before(e: GraphFail) -> SendFail {
        SendFail { answer: graph_failed(e), maybe_sent: false }
    }

    /// The sending call itself: no answer (unreachable, timed out, unreadable), or 502/503/504
    /// (a gateway's answer, after the request may have reached Exchange or Teams), may have
    /// sent; any other refusal didn't.
    fn sending(e: GraphFail) -> SendFail {
        let maybe_sent = matches!(e.status, None | Some(502..=504));
        SendFail { answer: graph_failed(e), maybe_sent }
    }
}

/// Sends `text` as the sponsor `oid`, with the approvals `token`.
async fn send<S: LinkStore>(
    b: &Broker<S>,
    token: &Secret,
    oid: &str,
    reply: &Reply,
    text: &str,
) -> Result<(), SendFail> {
    let post = reqwest::Method::POST;
    match reply {
        Reply::Inbox { message_id, to } => {
            let body = json!({"message": {"toRecipients": recipient(to)}, "comment": text});
            let path = format!("/me/messages/{}/reply", seg(message_id));
            graph(b, token, post, &path, Some(&body)).await.map_err(SendFail::sending)?;
        }
        Reply::NewMail { subject, to } => {
            let body = json!({
                "message": {
                    "subject": subject,
                    "toRecipients": recipient(to),
                    "body": {"contentType": "Text", "content": text},
                },
                "saveToSentItems": true,
            });
            graph(b, token, post, "/me/sendMail", Some(&body)).await.map_err(SendFail::sending)?;
        }
        Reply::Chat { with } => {
            let member = |id: &str| {
                json!({
                    "@odata.type": "#microsoft.graph.aadUserConversationMember",
                    "roles": ["owner"],
                    "user@odata.bind": format!("https://graph.microsoft.com/v1.0/users('{id}')"),
                })
            };
            // A oneOnOne create gives back the chat the two already have, if they do.
            let chat = json!({"chatType": "oneOnOne", "members": [member(oid), member(with)]});
            let made = graph(b, token, post.clone(), "/chats", Some(&chat)).await.map_err(SendFail::before)?;
            let Some(id) = made["id"].as_str().filter(|i| !i.is_empty()) else {
                let msg = "Microsoft Graph didn't say which chat to reply in";
                return Err(SendFail { answer: fail(StatusCode::BAD_GATEWAY, msg, "error-graph"), maybe_sent: false });
            };
            let message = json!({"body": {"contentType": "text", "content": text}});
            let path = format!("/chats/{}/messages", seg(id));
            graph(b, token, post, &path, Some(&message)).await.map_err(SendFail::sending)?;
        }
    }
    Ok(())
}

/// The header the app sends its approval token in.
pub const APPROVAL_HEADER: &str = "x-botabot-approval-token";
/// How old an approval token may be: the app acquires one for each approve.
pub const APPROVAL_MAX_AGE: u64 = 10 * 60;
pub const APPROVAL_SIGN_IN: &str = "sign in to Botabot again to approve this";
pub const APPROVAL_NOT_YOURS: &str = "this approval isn't from your own Botabot sign-in";

/// The approve's OBO assertion: the [`APPROVAL_HEADER`] token, the sponsor's own token for the
/// blueprint (`api://<blueprint>/access_as_user`, the only audience an agent identity's OBO
/// takes), acquired by the Botabot app for this click. It must verify for the blueprint, name the
/// same oid as the request's bearer `who`, come from one of `PERSON_CLIENTS` (no agent's), and be
/// at most [`APPROVAL_MAX_AGE`] old. Never cached, never logged, never the stored link. Missing or
/// invalid: 401 [`APPROVAL_SIGN_IN`]; someone else's or an agent's: 403 [`APPROVAL_NOT_YOURS`].
async fn approval_token<S: LinkStore>(
    b: &Broker<S>,
    headers: &HeaderMap,
    who: &crate::Claims,
) -> Result<Secret, Answer> {
    let sign_in = || fail(StatusCode::UNAUTHORIZED, APPROVAL_SIGN_IN, "deny-no-approval-token");
    let raw = headers.get(APPROVAL_HEADER).and_then(|v| v.to_str().ok()).map(str::trim).unwrap_or("");
    if raw.is_empty() {
        return Err(sign_in());
    }
    let claims = b.verify_person_token(raw).await.map_err(|_| sign_in())?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    // A minute's leeway for a clock ahead of ours, as the verifier allows.
    if !claims.iat.is_some_and(|t| t <= now + 60 && now.saturating_sub(t) <= APPROVAL_MAX_AGE) {
        return Err(fail(StatusCode::UNAUTHORIZED, APPROVAL_SIGN_IN, "deny-old-approval-token"));
    }
    let client = claims.client.as_deref().unwrap_or("");
    if !claims.oid.eq_ignore_ascii_case(&who.oid) || !crate::link::is_person_client(b.config(), client) {
        return Err(fail(StatusCode::FORBIDDEN, APPROVAL_NOT_YOURS, "deny-approval-not-yours"));
    }
    Ok(Secret::new(raw.to_string()))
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
    // The app's approval token, checked as `who`'s own: the only assertion the send uses.
    let click = match approval_token(&b, &headers, &who).await {
        Ok(t) => t,
        Err(a) => return finish(&who.oid, &id, "approved", Err((Tag::none(), a))),
    };
    // In its own task: a caller who hangs up after the send can't stop the card being recorded.
    let (b2, oid, id2) = (b.clone(), who.oid.clone(), id.clone());
    let settled = tokio::spawn(async move { approve_inner(&b2, &oid, &id2, &body, &click).await }).await;
    finish(&who.oid, &id, "approved", settled.unwrap_or_else(|e| Err(task_failed(e))))
}

async fn approve_inner<S: LinkStore>(b: &Arc<Broker<S>>, oid: &str, id: &str, body: &[u8], click: &Secret) -> Settled {
    let none = |a: Answer| (Tag::none(), a);
    let (seen, text) = approve_body(body).map_err(none)?;
    let t = target(b, oid, id).await.map_err(none)?;
    // The request as it is under its thread's lock: the sponsor's copy of the mail may have
    // taken it over (and moved it to another thread) meanwhile.
    let (_held, request) = lock_thread(b, &t.request).await.map_err(|a| (Tag::of(&t.ember, &t.request), a))?;
    let tag = Tag::of(&t.ember, &request);
    let at = |a: Answer| (tag.clone(), a);
    let card = open_now(b, id).await.map_err(at)?;
    // Never to the sponsor themself (their own message should never have woken the ember).
    if !request.sender_oid.is_empty() && request.sender_oid.eq_ignore_ascii_case(oid) {
        return Err(at(fail(StatusCode::CONFLICT, "can't reply to yourself", "deny-self")));
    }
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
    let reply = Reply::of(&request, &card).map_err(at)?;
    let text = text.or_else(|| draft_text(&card).map(String::from)).unwrap_or_default();
    // The click's token, exchanged for this send only: nothing has changed if it's refused.
    let token = b.approvals_token_from(oid, click, reply.scope()).await.map_err(|e| at(token_refused(e)))?;
    let mut sending = card.clone();
    sending.draft = match &card.draft {
        Some(Draft::Mail { .. }) => Some(Draft::Mail { text: text.clone() }),
        _ => Some(Draft::Chat { text: text.clone() }),
    };
    sending.state = CardState::Sending;
    b.put_card(&sending).await.map_err(|e| {
        log::error!("ember cards: saving card {} as sending failed: {e:#}", card.id);
        let msg = "the broker couldn't record the approval, so nothing was sent: try again";
        at(fail(StatusCode::BAD_GATEWAY, msg, "error-store"))
    })?;
    if let Err(f) = send(b, &token, oid, &reply, &text).await {
        let maybe = || at(fail(StatusCode::BAD_GATEWAY, MAYBE_SENT, "error-maybe-sent"));
        if f.maybe_sent {
            // It may have gone: the card stays Sending, never to be sent again.
            return Err(maybe());
        }
        // Not sent: Open again, as the sponsor last saw it. (If that can't be saved, it stays
        // Sending, and they're told to check their Sent Items: never sent twice.)
        if let Err(e) = b.put_card(&card).await {
            log::error!("ember cards: putting card {} back to open failed: {e:#}", card.id);
            return Err(maybe());
        }
        return Err(at(f.answer));
    }
    sending.state = CardState::Approved;
    save(b, &sending, "the reply was sent").await.map_err(at)?;
    Ok((tag, view(&sending, Some(request.channel))))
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
    let t = target(b, oid, id).await.map_err(|a| (Tag::none(), a))?;
    let (_held, request) = lock_thread(b, &t.request).await.map_err(|a| (Tag::of(&t.ember, &t.request), a))?;
    let tag = Tag::of(&t.ember, &request);
    let at = |a: Answer| (tag.clone(), a);
    let mut card = open_now(b, id).await.map_err(at)?;
    let token = ember_token(b, &t.ember).await.map_err(at)?;
    if let Some(event) = &card.hold_event_id {
        let path = format!("/users/{}/calendar/events/{}", seg(&t.ember.sponsor), seg(event));
        delete(b, &token, &path).await.map_err(at)?;
    }
    card.state = CardState::Declined;
    save(b, &card, "the hold was removed").await.map_err(at)?;
    Ok((tag, view(&card, Some(request.channel))))
}

pub(crate) async fn dismiss<S: LinkStore>(
    State(b): State<Arc<Broker<S>>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let who = match crate::link::person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let (b2, oid, id2) = (b.clone(), who.oid.clone(), id.clone());
    let settled = tokio::spawn(async move { dismiss_inner(&b2, &oid, &id2).await }).await;
    finish(&who.oid, &id, "dismissed", settled.unwrap_or_else(|e| Err(task_failed(e))))
}

/// A Sending card becomes Dismissed; nothing in Graph changes (the hold stays).
async fn dismiss_inner<S: LinkStore>(b: &Broker<S>, oid: &str, id: &str) -> Settled {
    let t = target(b, oid, id).await.map_err(|a| (Tag::none(), a))?;
    let (_held, request) = lock_thread(b, &t.request).await.map_err(|a| (Tag::of(&t.ember, &t.request), a))?;
    let tag = Tag::of(&t.ember, &request);
    let at = |a: Answer| (tag.clone(), a);
    let mut card = card_now(b, id).await.map_err(at)?;
    if card.state != CardState::Sending {
        let msg = "only a card whose reply may have been sent can be dismissed";
        return Err(at(fail(StatusCode::CONFLICT, msg, "deny-not-sending")));
    }
    card.state = CardState::Dismissed;
    save(b, &card, "dismissed").await.map_err(at)?;
    Ok((tag, view(&card, Some(request.channel))))
}
