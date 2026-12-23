//! Waking the embers: the Graph source, and the wake.
//!
//! **The source** ([`poll`], every [`POLL_EVERY`] per ember, from `main`): as the ember's agent
//! user, with its Graph token (which never leaves ms-broker),
//! - mail: `GET /me/mailFolders/inbox/messages/delta?$select=id,from,subject,conversationId,receivedDateTime,internetMessageId`,
//!   then the stored `@odata.nextLink` / `@odata.deltaLink`;
//! - chats: `GET /me/chats?$expand=lastMessagePreview&$orderby=lastMessagePreview/createdDateTime desc`
//!   (spike 3's fallback: no chat delta), each chat's latest message checked against the chat's
//!   stored mark.
//!
//! Each new message from a trusted sender becomes a CloudEvent ([`events::m365`]: ids, sender and
//! subject, never the body) posted to the event broker's `INGEST_URL`. Trusted: the sender's
//! address is in the ember's own domain (the tenant's: `@insightfullens.com` for Navi), isn't a
//! guest (`#EXT#`), and isn't the ember itself, so an ember never wakes itself (its own replies,
//! and its sponsor's approved mail sent as it). Anything from before the source first ran is
//! skipped (the first delta sync returns the whole Inbox). Mail must also carry Exchange's
//! `X-MS-Exchange-Organization-AuthAs: Internal`, every such header of it (a spoofed tenant `From`
//! from outside doesn't, and a forged `Internal` beside Exchange's own stamp doesn't pass), and the
//! sponsor's 1:1 chat with the ember is never a request (it's the ember's channel to them). An
//! expired delta link (410) starts the delta over; mail and chats each go on if the other fails.
//! The place (delta link, chat marks) moves on only once its events are posted: a failed post is
//! tried again on the next poll, and the ingest dedups on the event id.
//!
//! **The wake** (`EMBER_WAKE_ADDR`, default `0.0.0.0:8086`, [`ember_wake_router`]): `POST
//! /ember/wake {ember, event}` from the event broker. No auth beyond the network policy (only the
//! event broker reaches it), so the body is checked strictly: a known ember that listens for the
//! event's type, the event its own (`subject`, an `m365:<ember>:` id), from a trusted sender, with
//! a thread and a message. Then, holding the thread's wake lock: the thread's kagent session, or a new
//! one (the `kagent` gateway's MCP `create_session` for `kagent/<ember>`, as the ember's agent user
//! with a token for `api://<server>/.default`); the [`Request`]; and the A2A message `New request
//! <event id>. Call navi_read_request.` into that session. 202; 200 for an event already delivered.
//! A thread whose cards are all settled gets a fresh session, and so does one whose session kagent
//! no longer has (the send's 404).
//!
//! Logs carry ember names, ids and states: never a token, a body, a preview or an address.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use connector_core::Secret;
use events::CloudEvent;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::ember_store::{CHAT_MARK, Channel, Request, SOURCE, Source, WOKE};
use crate::ember_tools::{GRAPH_SCOPE, seg};
use crate::{Broker, Ember, LinkStore, error_json};

/// How often each ember's mail and chats are looked at.
pub const POLL_EVERY: Duration = Duration::from_secs(60);
/// The kagent namespace of the embers' Agents (`kagent/<ember>`).
pub const EMBER_NAMESPACE: &str = "kagent";
const MAIL_DELTA: &str = "/me/mailFolders/inbox/messages/delta";
const MAIL_SELECT: &str = "id,from,subject,conversationId,receivedDateTime,internetMessageId";
/// On its first run the source starts this long before now: a message that came just before
/// still wakes the ember, the Inbox's backlog doesn't.
const BASELINE: Duration = Duration::from_secs(600);
/// The most delta pages one poll follows; the next poll goes on from where it stopped.
const MAX_PAGES: usize = 20;
/// How long a woken run's stream is read (and so kept open) before ms-broker lets go of it.
const RUN_TIMEOUT: Duration = Duration::from_secs(3600);
const MAX_WAKE_BODY: usize = 64 << 10;

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_default()
}

fn parse_time(s: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(s, &Rfc3339).ok()
}

/// Whether `address` may wake `ember`: in the ember's own domain, not a guest, not the ember.
pub(crate) fn trusted(ember: &Ember, address: &str) -> bool {
    let a = address.trim().to_lowercase();
    let own = ember.address.trim().to_lowercase();
    let (Some((local, domain)), Some((_, tenant))) = (a.rsplit_once('@'), own.rsplit_once('@')) else {
        return false;
    };
    !local.is_empty() && !tenant.is_empty() && domain == tenant && !a.contains("#ext#") && a != own
}

/// Where an ember's source is: when it first ran, and where the mail delta goes on from.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Place {
    since: String,
    #[serde(default)]
    mail_delta: Option<String>,
}

fn graph_base<S: LinkStore>(broker: &Broker<S>) -> String {
    format!("{}/v1.0/", broker.config().graph_base_url.trim_end_matches('/'))
}

/// Graph answered with an HTTP error: its status and error code (never its message).
#[derive(Debug)]
struct GraphRefused(u16, String);

impl std::fmt::Display for GraphRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Graph refused: HTTP {} {}", self.0, self.1)
    }
}

impl std::error::Error for GraphRefused {}

/// The HTTP status of a Graph refusal, if `e` is one.
fn graph_status(e: &anyhow::Error) -> Option<u16> {
    e.downcast_ref::<GraphRefused>().map(|r| r.0)
}

/// One Graph GET of `url` (a full URL under the Graph base, so a next or delta link can't point
/// elsewhere) with the ember's token. A refusal is a [`GraphRefused`].
async fn graph_get<S: LinkStore>(
    broker: &Broker<S>,
    token: &Secret,
    url: &str,
    query: &[(&str, &str)],
) -> anyhow::Result<Value> {
    let base = graph_base(broker);
    if !url.starts_with(&base) {
        bail!("Graph pointed outside {base}");
    }
    let auth = token.header_value(Some("Bearer")).ok_or_else(|| anyhow!("the ember's token is unusable"))?;
    let mut req = broker.http.get(url).header(reqwest::header::AUTHORIZATION, auth);
    if !query.is_empty() {
        req = req.query(query);
    }
    let resp = req.send().await.map_err(|e| anyhow!("Graph unreachable: {}", e.without_url()))?;
    let status = resp.status().as_u16();
    let data = crate::identity::read_capped(resp, 4 << 20).await.map_err(|e| anyhow!("Graph's answer: {e}"))?;
    let v: Value = serde_json::from_slice(&data).unwrap_or(Value::Null);
    if status >= 400 {
        let code = v["error"]["code"].as_str().unwrap_or("").escape_default().to_string();
        return Err(GraphRefused(status, code).into());
    }
    Ok(v)
}

/// Posts `e` to the event broker's ingest: 202 (new) and 200 (seen) are both fine.
async fn post_event<S: LinkStore>(broker: &Broker<S>, e: &CloudEvent) -> anyhow::Result<()> {
    let resp = broker
        .http
        .post(&broker.config().ingest_url)
        .json(e)
        .send()
        .await
        .map_err(|err| anyhow!("the event broker's ingest is unreachable: {}", err.without_url()))?;
    match resp.status().as_u16() {
        200 | 202 => Ok(()),
        s => bail!("the event broker's ingest answered {s} for {}", e.id),
    }
}

/// Every ember, once: what `main` runs every [`POLL_EVERY`]. One ember's failure doesn't stop
/// the others.
pub async fn poll_all<S: LinkStore>(broker: &Broker<S>) {
    for ember in broker.config().embers.iter() {
        match poll(broker, ember).await {
            Ok(0) => {}
            Ok(n) => log::info!("ember source: ember={} posted={n}", ember.name),
            Err(e) => log::warn!("ember source skipped: ember={}: {e:#}", ember.name),
        }
    }
}

/// One look at `ember`'s Inbox and chats (each only if it listens for it); how many events went
/// to the ingest.
pub async fn poll<S: LinkStore>(broker: &Broker<S>, ember: &Ember) -> anyhow::Result<usize> {
    let listens = |k: &str| ember.listens.iter().any(|l| l == k);
    if !listens("mail.received") && !listens("chat.message") {
        return Ok(0);
    }
    let token = broker
        .ember_token(ember, GRAPH_SCOPE)
        .await
        .map_err(|e| anyhow!("{} couldn't sign in to Microsoft 365: {e:?}", ember.name))?;
    let mut place: Place = match broker.store().get_record(SOURCE, &ember.name).await? {
        Some(v) => serde_json::from_value(v).context("reading the source's place")?,
        None => {
            let p = Place { since: rfc3339(OffsetDateTime::now_utc() - BASELINE), mail_delta: None };
            broker.store().put_record(SOURCE, &ember.name, &serde_json::to_value(&p)?).await?;
            p
        }
    };
    let since = parse_time(&place.since).ok_or_else(|| anyhow!("the source's start time is unreadable"))?;
    // Mail and chats each go on whatever the other does: both errors are reported.
    let mail = match listens("mail.received") {
        true => poll_mail(broker, ember, &token, &mut place, since).await,
        false => Ok(0),
    };
    let chats = match listens("chat.message") {
        true => poll_chats(broker, ember, &token, since).await,
        false => Ok(0),
    };
    match (mail, chats) {
        (Ok(m), Ok(c)) => Ok(m + c),
        (Err(m), Ok(c)) => Err(m.context(format!("mail (chats posted {c})"))),
        (Ok(m), Err(c)) => Err(c.context(format!("chats (mail posted {m})"))),
        (Err(m), Err(c)) => Err(anyhow!("mail: {m:#}; chats: {c:#}")),
    }
}

/// Whether Exchange authenticated the mail as from inside the organisation
/// (`X-MS-Exchange-Organization-AuthAs`: at least one, and every one `Internal`): a spoofed tenant
/// `From` from outside isn't. `Ok(false)` when the message is gone.
async fn authenticated_internal<S: LinkStore>(broker: &Broker<S>, token: &Secret, id: &str) -> anyhow::Result<bool> {
    let url = format!("{}me/messages/{}", graph_base(broker), seg(id));
    let m = match graph_get(broker, token, &url, &[("$select", "internetMessageHeaders")]).await {
        Ok(m) => m,
        Err(e) if graph_status(&e) == Some(404) => return Ok(false),
        Err(e) => return Err(e),
    };
    // Every AuthAs header, not any: a sender can add their own `Internal` line beside Exchange's
    // stamp, and if Exchange keeps it, only "all of them" refuses that mail.
    let stamps: Vec<&str> = m["internetMessageHeaders"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|h| {
            h["name"].as_str().is_some_and(|n| n.trim().eq_ignore_ascii_case("X-MS-Exchange-Organization-AuthAs"))
        })
        .map(|h| h["value"].as_str().unwrap_or("").trim())
        .collect();
    Ok(!stamps.is_empty() && stamps.iter().all(|v| v.eq_ignore_ascii_case("Internal")))
}

async fn poll_mail<S: LinkStore>(
    broker: &Broker<S>,
    ember: &Ember,
    token: &Secret,
    place: &mut Place,
    since: OffsetDateTime,
) -> anyhow::Result<usize> {
    let base = graph_base(broker);
    let first = format!("{}{}", base.trim_end_matches('/'), MAIL_DELTA);
    let mut posted = 0;
    let mut resynced = false;
    for _ in 0..MAX_PAGES {
        let got = match &place.mail_delta {
            Some(link) => graph_get(broker, token, link, &[]).await,
            None => graph_get(broker, token, &first, &[("$select", MAIL_SELECT)]).await,
        };
        let page = match got {
            Ok(p) => p,
            // The stored link expired (syncStateNotFound, resyncRequired): start the delta over,
            // keeping `since`; what comes again is deduped (the ingest, and the wake's `woke`).
            Err(e) if graph_status(&e) == Some(410) && place.mail_delta.is_some() && !resynced => {
                log::warn!("ember source: ember={} the mail delta link expired: starting over", ember.name);
                place.mail_delta = None;
                broker.store().put_record(SOURCE, &ember.name, &serde_json::to_value(&*place)?).await?;
                resynced = true;
                continue;
            }
            Err(e) => return Err(e),
        };
        for m in page["value"].as_array().map(Vec::as_slice).unwrap_or_default() {
            if m.get("@removed").is_some() {
                continue;
            }
            let from = m.pointer("/from/emailAddress/address").and_then(Value::as_str).unwrap_or("");
            let received = m["receivedDateTime"].as_str().and_then(parse_time);
            let id = m["id"].as_str().unwrap_or("");
            if id.is_empty() || !trusted(ember, from) || received.is_none_or(|t| t < since) {
                continue;
            }
            let e = events::m365::mail_event(&ember.name, m);
            if e.data.ids.get("thread").is_none_or(|t| t.is_empty()) || e.validate().is_err() {
                log::warn!("ember source: ember={} skipped a mail with no usable thread or time", ember.name);
                continue;
            }
            if !authenticated_internal(broker, token, id).await? {
                log::warn!("ember source: ember={} event={} decision=untrusted-auth", ember.name, e.id);
                continue;
            }
            post_event(broker, &e).await?;
            posted += 1;
        }
        // The page's events are posted: go on from its link next time.
        let next = page["@odata.nextLink"].as_str();
        let Some(link) = next.or(page["@odata.deltaLink"].as_str()) else {
            bail!("Graph's delta page had no next or delta link");
        };
        if !link.starts_with(&base) {
            bail!("Graph's delta link points outside {base}");
        }
        place.mail_delta = Some(link.to_string());
        broker.store().put_record(SOURCE, &ember.name, &serde_json::to_value(&*place)?).await?;
        if next.is_none() {
            break;
        }
    }
    Ok(posted)
}

async fn poll_chats<S: LinkStore>(
    broker: &Broker<S>,
    ember: &Ember,
    token: &Secret,
    since: OffsetDateTime,
) -> anyhow::Result<usize> {
    let base = graph_base(broker);
    let q = [("$expand", "lastMessagePreview"), ("$orderby", "lastMessagePreview/createdDateTime desc")];
    let page = graph_get(broker, token, &format!("{base}me/chats"), &q).await?;
    let mut posted = 0;
    for chat in page["value"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let (chat_id, last) = (chat["id"].as_str().unwrap_or(""), &chat["lastMessagePreview"]);
        let id = last["id"].as_str().unwrap_or("");
        if chat_id.is_empty() || id.is_empty() {
            continue;
        }
        let mark_id = format!("{}:{chat_id}", ember.name);
        let mark = broker.store().get_record(CHAT_MARK, &mark_id).await?;
        if mark.as_ref().and_then(|m| m["message_id"].as_str()) == Some(id) {
            continue;
        }
        let fresh = last["createdDateTime"].as_str().and_then(parse_time).is_some_and(|t| t >= since);
        let sender = last.pointer("/from/user/id").and_then(Value::as_str).unwrap_or("");
        let message = last["messageType"].as_str().is_none_or(|t| t == "message") && last["isDeleted"] != true;
        // The 1:1 chat with the sponsor (its two members: the ember, and the sponsor who wrote
        // last) is the ember's channel to them, never a request: approval is in Botabot.
        let sponsor_chat = chat["chatType"] == "oneOnOne" && sender == ember.sponsor_oid;
        if fresh && message && !sponsor_chat && !sender.is_empty() && sender != ember.user_oid {
            // A chat message names its sender by oid only: their UPN, to check the domain.
            let path = format!("{base}users/{}", seg(sender));
            let upn = match graph_get(broker, token, &path, &[("$select", "userPrincipalName")]).await {
                Ok(user) => user["userPrincipalName"].as_str().unwrap_or("").to_string(),
                // Not a user the ember can see (an external, federated sender): untrusted.
                Err(e) if matches!(graph_status(&e), Some(403 | 404)) => String::new(),
                // Anything else: this chat waits for the next poll; the others go on.
                Err(e) => {
                    log::warn!(
                        "ember source: ember={} chat sender lookup failed, retrying next poll: {e:#}",
                        ember.name
                    );
                    continue;
                }
            };
            if trusted(ember, &upn) {
                let e = events::m365::chat_event(&ember.name, chat, &upn);
                if e.validate().is_ok() {
                    post_event(broker, &e).await?;
                    posted += 1;
                }
            }
        }
        broker.store().put_record(CHAT_MARK, &mark_id, &json!({ "message_id": id })).await?;
    }
    Ok(posted)
}

// ---- The wake ----

/// The wake listener: `POST /ember/wake`.
pub fn ember_wake_router<S: LinkStore>(broker: Arc<Broker<S>>) -> Router {
    Router::new()
        .route("/ember/wake", post(wake::<S>))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_WAKE_BODY))
        .with_state(broker)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WakeBody {
    ember: String,
    event: CloudEvent,
}

/// Why a wake was refused (4xx) or failed (5xx): the status, the message, the audit decision.
struct WakeError(StatusCode, String, &'static str);

fn bad(m: &str) -> WakeError {
    WakeError(StatusCode::BAD_REQUEST, m.into(), "deny-invalid")
}

async fn wake<S: LinkStore>(State(b): State<Arc<Broker<S>>>, body: axum::body::Bytes) -> Response {
    let (name, id, result) = match serde_json::from_slice::<WakeBody>(&body) {
        Err(_) => ("-".to_string(), "-".to_string(), Err(bad("not a wake: {ember, event}"))),
        Ok(w) => {
            let r = wake_inner(&b, &w).await;
            (w.ember, w.event.id, r)
        }
    };
    let (name, id) = (name.escape_default().to_string(), id.escape_default().to_string());
    match result {
        Ok((status, v)) => {
            let decision = v["decision"].as_str().unwrap_or("ok");
            log::info!("audit route=ember-wake ember={name} event={id} decision={decision}");
            (status, axum::Json(v)).into_response()
        }
        Err(WakeError(status, m, decision)) => {
            log::info!("audit route=ember-wake ember={name} event={id} decision={decision}");
            error_json(status, &m)
        }
    }
}

/// What a wake's event says, checked.
struct Wake<'a> {
    ember: &'a Ember,
    channel: Channel,
    thread: String,
}

fn check<'a, S: LinkStore>(b: &'a Broker<S>, w: &WakeBody) -> Result<Wake<'a>, WakeError> {
    let Some(ember) = b.config().embers.get(&w.ember) else {
        return Err(WakeError(StatusCode::NOT_FOUND, "no such ember".into(), "deny-no-ember"));
    };
    let e = &w.event;
    e.validate().map_err(|err| bad(&err.to_string()))?;
    let (channel, key) = match e.r#type.as_str() {
        events::m365::MAIL_RECEIVED => (Channel::Mail, "mail.received"),
        events::m365::CHAT_MESSAGE => (Channel::Chat, "chat.message"),
        _ => return Err(bad("not a Microsoft 365 message event")),
    };
    if !ember.listens.iter().any(|l| l == key) {
        return Err(bad("the ember doesn't listen for this"));
    }
    if e.subject.as_deref() != Some(ember.name.as_str()) || !e.id.starts_with(&format!("m365:{}:", ember.name)) {
        return Err(bad("the event is for another ember"));
    }
    let id = |k: &str| e.data.ids.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
    let thread = id("thread");
    if thread.is_empty() || id("message_id").is_empty() {
        return Err(bad("the event names no thread or message"));
    }
    if !trusted(ember, &id("sender_address")) {
        return Err(WakeError(StatusCode::FORBIDDEN, "the sender may not wake this ember".into(), "deny-sender"));
    }
    Ok(Wake { ember, channel, thread })
}

fn store_failed(err: anyhow::Error) -> WakeError {
    log::error!("ember wake: the store failed: {err:#}");
    WakeError(StatusCode::SERVICE_UNAVAILABLE, "the broker's store failed: try again".into(), "error-store")
}

async fn wake_inner<S: LinkStore>(b: &Broker<S>, w: &WakeBody) -> Result<(StatusCode, Value), WakeError> {
    let checked = check(b, w)?;
    let (ember, e) = (checked.ember, &w.event);
    if b.store().get_record(WOKE, &e.id).await.map_err(store_failed)?.is_some() {
        return Ok((StatusCode::OK, json!({"decision": "duplicate"})));
    }
    let token = b.ember_token(ember, &b.config().server_default_scope()).await.map_err(|err| {
        log::warn!("ember wake: ember={} token refused: {err:?}", ember.name);
        WakeError(StatusCode::BAD_GATEWAY, "the ember couldn't sign in".into(), "error-token")
    })?;
    // One session per thread: two wakes for it at once must not each make one. The wake's own
    // lock, not the tools' (a run's tool call must never wait on the send that started it), and
    // let go before the send.
    let lock = b.ember_locks.get(&format!("wake:{}:{}", ember.name, checked.thread));
    let held = lock.lock().await;
    if b.store().get_record(WOKE, &e.id).await.map_err(store_failed)?.is_some() {
        return Ok((StatusCode::OK, json!({"decision": "duplicate"})));
    }
    // The thread's session, unless its work is settled (it has cards and none is Open): then a
    // fresh one, so a long-lived thread (a 1:1 chat) doesn't pile every request into one session.
    let settled = b.thread_settled(&ember.name, &checked.thread).await.map_err(store_failed)?;
    let session = match b.thread_session(&ember.name, &checked.thread).await.map_err(store_failed)? {
        Some(s) if !settled => s,
        old => {
            if old.is_some() {
                log::info!("ember wake: ember={} the thread's card is settled: a new session", ember.name);
            }
            new_session(b, ember, &token, &checked.thread).await?
        }
    };
    let ids = |k: &str| e.data.ids.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
    let mut request = Request {
        id: e.id.clone(),
        ember: ember.name.clone(),
        session: session.clone(),
        thread: checked.thread.clone(),
        channel: checked.channel,
        sender_oid: ids("sender_oid"),
        sender_address: ids("sender_address").to_lowercase(),
        subject: e.data.title.clone().unwrap_or_default(),
        received: e.time.clone(),
        message_id: ids("message_id"),
        // R3 adds the sponsor's Inbox: until then every request is the ember's own.
        source: match checked.channel {
            Channel::Mail => Source::NaviMail,
            Channel::Chat => Source::NaviChat,
        },
        internet_message_id: match checked.channel {
            Channel::Mail => Some(ids("internet_message_id")).filter(|m| !m.is_empty()),
            Channel::Chat => None,
        },
    };
    // Written before the message, so the session's first tool call finds it.
    b.put_request(&request).await.map_err(store_failed)?;
    drop(held);
    let text = format!("New request {}. Call navi_read_request.", e.id);
    let send_failed = |session: &str, err: anyhow::Error| {
        log::warn!("ember wake: ember={} session={session} send failed: {err:#}", ember.name);
        WakeError(StatusCode::BAD_GATEWAY, "kagent took no message".into(), "error-kagent")
    };
    match send(b, ember, &token, &request.session, &text).await {
        Ok(()) => {}
        // kagent no longer has the session (deleted): a new one takes the thread, once.
        Err(err) if err.downcast_ref::<SendRefused>().is_some_and(|r| r.0 == 404) => {
            log::info!("ember wake: ember={} session={} is gone: a new session", ember.name, request.session);
            let held = lock.lock().await;
            request.session = new_session(b, ember, &token, &checked.thread).await?;
            b.put_request(&request).await.map_err(store_failed)?;
            drop(held);
            send(b, ember, &token, &request.session, &text).await.map_err(|err| send_failed(&request.session, err))?;
        }
        Err(err) => return Err(send_failed(&request.session, err)),
    }
    let session = request.session;
    b.store().put_record(WOKE, &e.id, &json!({ "session": session })).await.map_err(store_failed)?;
    Ok((StatusCode::ACCEPTED, json!({"decision": "woke", "session": session})))
}

/// A new session for `ember`, made the thread's.
async fn new_session<S: LinkStore>(
    b: &Broker<S>,
    ember: &Ember,
    token: &Secret,
    thread: &str,
) -> Result<String, WakeError> {
    let s = create_session(b, ember, token).await.map_err(|err| {
        log::warn!("ember wake: ember={} create_session failed: {err:#}", ember.name);
        WakeError(StatusCode::BAD_GATEWAY, "kagent made no session".into(), "error-kagent")
    })?;
    b.put_thread_session(&ember.name, thread, &s).await.map_err(store_failed)?;
    Ok(s)
}

/// The kagent gateway refused an A2A send with this HTTP status.
#[derive(Debug)]
struct SendRefused(u16);

impl std::fmt::Display for SendRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the kagent gateway answered {}", self.0)
    }
}

impl std::error::Error for SendRefused {}

fn random_id() -> String {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).expect("system randomness");
    hex::encode(buf)
}

/// A new kagent session for `kagent/<ember>`, made as the ember (its agent user is the creator, so
/// the session resolves to the ember, [`Broker::resolve`]). No message: nothing runs yet.
async fn create_session<S: LinkStore>(b: &Broker<S>, ember: &Ember, token: &Secret) -> anyhow::Result<String> {
    let url = format!("{}/mcp", b.config().kagent_gateway_url.trim_end_matches('/'));
    let auth = token.header_value(Some("Bearer")).ok_or_else(|| anyhow!("the ember's token is unusable"))?;
    let agent = json!({"namespace": EMBER_NAMESPACE, "name": ember.name});
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "create_session",
        "arguments": {"agent": agent, "request_id": random_id()}}});
    let resp = b
        .gateway
        .post(&url)
        .header(reqwest::header::AUTHORIZATION, auth)
        .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-06-18")
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow!("the kagent gateway is unreachable: {}", e.without_url()))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        bail!("the kagent gateway answered {status}");
    }
    let data = crate::identity::read_capped(resp, 1 << 20).await.map_err(|e| anyhow!("kagent's answer: {e}"))?;
    let text = String::from_utf8_lossy(&data);
    let json = text.lines().find_map(|l| l.strip_prefix("data:")).map(str::trim).unwrap_or(text.trim());
    let reply: Value = serde_json::from_str(json).map_err(|_| anyhow!("kagent's answer isn't JSON"))?;
    if reply.get("error").is_some() || reply.pointer("/result/isError") == Some(&Value::Bool(true)) {
        bail!("kagent refused create_session");
    }
    let id = reply.pointer("/result/structuredContent/session/id").and_then(Value::as_str).unwrap_or("");
    let made_for = reply.pointer("/result/structuredContent/session/agent").and_then(Value::as_str).unwrap_or("");
    if id.is_empty() || id.len() > 128 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("kagent's new session has no usable id");
    }
    if made_for != format!("{EMBER_NAMESPACE}/{}", ember.name) {
        bail!("kagent made the session for another agent");
    }
    Ok(id.to_string())
}

/// Sends `text` into `session` (A2A 1.0 `SendStreamingMessage` at `/agents/kagent/<ember>`, as
/// the ember). Returns once kagent has taken it (a 2xx); the run's stream is then read in the
/// background, so the run isn't cut off, and only its final state is logged.
async fn send<S: LinkStore>(
    b: &Broker<S>,
    ember: &Ember,
    token: &Secret,
    session: &str,
    text: &str,
) -> anyhow::Result<()> {
    let base = b.config().kagent_gateway_url.trim_end_matches('/');
    let url = format!("{base}/agents/{EMBER_NAMESPACE}/{}", ember.name);
    let auth = token.header_value(Some("Bearer")).ok_or_else(|| anyhow!("the ember's token is unusable"))?;
    let message =
        json!({"role": "ROLE_USER", "messageId": random_id(), "contextId": session, "parts": [{"text": text}]});
    let body =
        json!({"jsonrpc": "2.0", "id": random_id(), "method": "SendStreamingMessage", "params": {"message": message}});
    let resp = b
        .gateway
        .post(&url)
        .timeout(RUN_TIMEOUT)
        .header(reqwest::header::AUTHORIZATION, auth)
        .header("A2A-Version", "1.0")
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow!("the kagent gateway is unreachable: {}", e.without_url()))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(SendRefused(status).into());
    }
    let (name, session) = (ember.name.clone(), session.to_string());
    tokio::spawn(async move {
        let state = last_state(resp).await;
        log::info!("ember run: ember={name} session={session} state={state}");
    });
    Ok(())
}

/// The last task state a run's stream named (`TASK_STATE_COMPLETED`, ...), or how it ended.
async fn last_state(mut resp: reqwest::Response) -> String {
    let (mut buf, mut state) = (Vec::new(), "none".to_string());
    loop {
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(_) => return format!("{state} (the stream broke)"),
        };
        buf.extend_from_slice(&chunk);
        while let Some(nl) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            let Some(data) = std::str::from_utf8(&line).ok().and_then(|l| l.trim().strip_prefix("data:")) else {
                continue;
            };
            let Ok(v) = serde_json::from_str::<Value>(data.trim()) else { continue };
            let found = ["/result/task/status/state", "/result/statusUpdate/status/state", "/result/status/state"]
                .iter()
                .find_map(|p| v.pointer(p).and_then(Value::as_str));
            if let Some(s) = found {
                state = s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(40).collect();
            }
        }
        // Only states are wanted: a line that never ends isn't kept past a cap.
        if buf.len() > 1 << 20 {
            buf.clear();
        }
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn navi() -> Ember {
        Ember {
            name: "navi".into(),
            identity: "id".into(),
            user_oid: "oid".into(),
            address: "navi@insightfullens.com".into(),
            sponsor: "sam@insightfullens.com".into(),
            sponsor_oid: "sam".into(),
            listens: vec![],
            can: vec![],
        }
    }

    #[test]
    fn trusted_is_the_tenant_but_not_the_ember() {
        let n = navi();
        assert!(trusted(&n, "jamie@insightfullens.com"));
        assert!(trusted(&n, " Jamie@InsightfulLens.com "));
        for a in [
            "navi@insightfullens.com",
            "NAVI@insightfullens.com",
            "eve@evil.example",
            "jamie@insightfullens.com.evil.example",
            "jamie@sub.insightfullens.com",
            "eve_evil.example#EXT#@insightfullens.com",
            "@insightfullens.com",
            "insightfullens.com",
            "",
        ] {
            assert!(!trusted(&n, a), "{a}");
        }
    }
}
