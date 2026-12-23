//! Mail answers shown to the person, not given to the assistant (D1, the pinned conversation).
//!
//! When the pinned assistant asks the read-only mail agent something while its own session hasn't
//! seen mail, delegate-mcp doesn't hand the answer to the assistant's model: it keeps it here as a
//! **shown block**, which the app draws in the conversation, and the model is told only that an
//! answer was shown. The person's "Use this" puts the text into the session, and taints it first.
//!
//! - **`:8083`** (internal, delegate-mcp only, by network policy): `POST /shown {session,
//!   owner_oid, agent, caller?, text}` → `{"id"}`. `session` is the asking (parent) session,
//!   `owner_oid` the person behind it (the oid of the token delegate-mcp acted with), `agent` the
//!   agent that answered, `caller` the asking session's agent (kept for the taint's sweep). The
//!   text is at most [`MAX_TEXT_BYTES`]; a session keeps its newest [`MAX_PER_SESSION`] blocks (an
//!   older one is removed when a new one comes).
//! - **The person** (`:8080`, through the `kagent` gateway, the person's own Botabot sign-in as
//!   [`crate::link::person`] checks it): `GET /link/shown?session=<id>` → `[{id, agent, text,
//!   created}]`, oldest first, only the blocks whose `owner_oid` is the caller's (anyone else's
//!   list is empty). `POST /link/shown/{id}/use` → marks the block's session tainted, persisted,
//!   exactly as `POST /taint` does ([`crate::taint::mark_tainted`]), and only once that has
//!   succeeded answers `{"text"}`; a failed taint is 502 with no text. Someone else's block, or an
//!   unknown one, is 404.
//!
//! Blocks are ember-style records ([`crate::ember_store`]: named by a hash, labelled
//! `botabot.dev/ember-rec`): kind `shown` by block id (the block, text included; a Secret), and
//! `shown-session` by session id (`{"ids": [...]}`, oldest first; a ConfigMap). The hourly sweep
//! drops a block after 30 days or once its session is gone ([`sweep_shown`]). The text is never logged:
//! audit lines name the session, person, agent, block id and length.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Broker, LinkStore, error_json};

/// The longest text a block may hold, in bytes (UTF-8).
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
/// The most blocks one session keeps; a newer block replaces the oldest.
pub const MAX_PER_SESSION: usize = 50;
/// The longest session id (as `/taint`'s) and owner oid.
const MAX_SESSION: usize = 256;
const MAX_OID: usize = 64;

const SHOWN: &str = "shown";
const SHOWN_SESSION: &str = "shown-session";

/// One shown block, as kept.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Block {
    pub id: String,
    pub session: String,
    pub owner_oid: String,
    pub agent: String,
    #[serde(default)]
    pub caller: Option<String>,
    pub text: String,
    /// RFC 3339, UTC.
    pub created: String,
}

#[derive(Deserialize)]
struct ShowBody {
    session: String,
    owner_oid: String,
    agent: String,
    #[serde(default)]
    caller: Option<String>,
    text: String,
}

fn session_ok(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= MAX_SESSION && !s.chars().any(char::is_control)
}

/// An Entra object id (a GUID) or the like: letters, digits and `-`, not just `-`.
fn oid_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_OID
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && s.chars().any(|c| c.is_ascii_alphanumeric())
}

/// A block id: 32 lowercase hex.
fn id_ok(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn new_id() -> String {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).expect("system randomness");
    hex::encode(buf)
}

pub(crate) fn rfc3339_now() -> String {
    let now = time::OffsetDateTime::now_utc();
    now.replace_nanosecond(0).unwrap_or(now).format(&time::format_description::well_known::Rfc3339).unwrap_or_default()
}

impl<S: LinkStore> Broker<S> {
    /// The ids of `session`'s blocks, oldest first.
    async fn shown_ids(&self, session: &str) -> anyhow::Result<Vec<String>> {
        let v = self.store().get_record(SHOWN_SESSION, session).await?;
        Ok(v.and_then(|v| serde_json::from_value::<Vec<String>>(v["ids"].clone()).ok()).unwrap_or_default())
    }

    /// The block `id`, if kept.
    async fn shown_block(&self, id: &str) -> anyhow::Result<Option<Block>> {
        let Some(v) = self.store().get_record(SHOWN, id).await? else { return Ok(None) };
        Ok(serde_json::from_value::<Block>(v).ok().filter(|b| b.id == id))
    }

    /// Keeps `block` as its session's newest, dropping the oldest past [`MAX_PER_SESSION`].
    async fn put_shown(&self, block: &Block) -> anyhow::Result<()> {
        let lock = self.ember_locks.get(&format!("shown:{}", block.session));
        let _held = lock.lock().await;
        self.store().put_record(SHOWN, &block.id, &serde_json::to_value(block)?).await?;
        let mut ids = self.shown_ids(&block.session).await?;
        ids.push(block.id.clone());
        let drop_n = ids.len().saturating_sub(MAX_PER_SESSION);
        let dropped: Vec<String> = ids.drain(..drop_n).collect();
        self.store().put_record(SHOWN_SESSION, &block.session, &json!({ "ids": ids })).await?;
        for id in dropped {
            if let Err(e) = self.store().delete_record(SHOWN, &id).await {
                // Unlisted already, so never shown again; the record is left over.
                log::warn!("audit shown={id} decision=shown-drop-failed error={e:#}");
            }
        }
        Ok(())
    }
}

/// The shown blocks' part of the retention sweep ([`crate::ember_store::sweep_at`]): drops each
/// block older than [`crate::ember_store::RETENTION`] at `now`, or whose asking session is gone
/// (its `caller` agent's kagent session list doesn't have it; a block with no caller, or whose
/// agent's list can't be had or is empty, goes by age alone), and keeps each session's index in
/// step (removed once empty). Returns how many blocks went. Never logs a block's text.
pub(crate) async fn sweep_shown<S: LinkStore>(b: &Broker<S>, now: time::OffsetDateTime) -> anyhow::Result<usize> {
    let blocks: Vec<Block> = b
        .store()
        .entries(SHOWN)
        .await?
        .into_iter()
        .filter_map(|(id, v)| serde_json::from_value::<Block>(v).ok().filter(|blk| blk.id == id))
        .collect();
    let mut callers: Vec<String> = blocks.iter().filter_map(|blk| blk.caller.clone()).collect();
    callers.sort();
    callers.dedup();
    let mut live: std::collections::HashMap<String, std::collections::HashSet<String>> = Default::default();
    for a in &callers {
        let Some((ns, name)) = a.split_once('/') else { continue };
        match b.identity.sessions_of(ns, name).await {
            Ok(sessions) if !sessions.is_empty() => {
                live.insert(a.clone(), sessions);
            }
            Ok(_) => {}
            Err(e) => log::warn!("shown sweep: {a}'s sessions couldn't be listed, by age only: {e}"),
        }
    }
    let mut gone: std::collections::HashMap<String, Vec<String>> = Default::default();
    for blk in &blocks {
        let old = time::OffsetDateTime::parse(&blk.created, &time::format_description::well_known::Rfc3339)
            .map(|t| now - t > crate::ember_store::RETENTION)
            .unwrap_or(false);
        let ended = blk.caller.as_ref().and_then(|a| live.get(a)).is_some_and(|l| !l.contains(&blk.session));
        if old || ended {
            gone.entry(blk.session.clone()).or_default().push(blk.id.clone());
        }
    }
    let mut removed = 0;
    for (session, ids) in gone {
        let lock = b.ember_locks.get(&format!("shown:{session}"));
        let _held = lock.lock().await;
        let mut index = b.shown_ids(&session).await?;
        index.retain(|i| !ids.contains(i));
        if index.is_empty() {
            b.store().delete_record(SHOWN_SESSION, &session).await?;
        } else {
            b.store().put_record(SHOWN_SESSION, &session, &json!({ "ids": index })).await?;
        }
        for id in ids {
            b.store().delete_record(SHOWN, &id).await?;
            log::info!("audit shown={id} decision=shown-swept");
            removed += 1;
        }
    }
    Ok(removed)
}

/// `POST /shown` (`:8083`, delegate-mcp): keeps a block, answers `{"id"}`.
pub(crate) async fn show<S: LinkStore>(State(b): State<Arc<Broker<S>>>, body: Bytes) -> Response {
    let req = match serde_json::from_slice::<ShowBody>(&body) {
        Ok(r)
            if session_ok(&r.session)
                && oid_ok(&r.owner_oid)
                && crate::taint::agent_name(&r.agent)
                && r.caller.as_deref().is_none_or(crate::taint::agent_name)
                && !r.text.trim().is_empty() =>
        {
            r
        }
        _ => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "expected {\"session\", \"owner_oid\", \"agent\": \"<namespace/name>\", \"caller\"?, \"text\"}",
            );
        }
    };
    if req.text.len() > MAX_TEXT_BYTES {
        return error_json(StatusCode::PAYLOAD_TOO_LARGE, "the text is too long to show");
    }
    let block = Block {
        id: new_id(),
        session: req.session,
        owner_oid: req.owner_oid,
        agent: req.agent,
        caller: req.caller,
        text: req.text,
        created: rfc3339_now(),
    };
    if let Err(e) = b.put_shown(&block).await {
        log::error!("audit session={} decision=shown-failed error={e:#}", block.session.escape_default());
        return error_json(StatusCode::BAD_GATEWAY, "couldn't keep the answer to show");
    }
    log::info!(
        "audit session={} person={} agent={} shown={} bytes={} decision=shown",
        block.session.escape_default(),
        block.owner_oid,
        block.agent,
        block.id,
        block.text.len()
    );
    axum::Json(json!({ "id": block.id })).into_response()
}

/// `GET /link/shown?session=<id>`: the caller's blocks in that session, oldest first.
pub(crate) async fn list<S: LinkStore>(
    State(b): State<Arc<Broker<S>>>,
    headers: HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let who = match crate::link::person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let raw = query.as_deref().unwrap_or("");
    let mut sessions = url::form_urlencoded::parse(raw.as_bytes()).filter(|(k, _)| k == "session").map(|(_, v)| v);
    let session = match (sessions.next(), sessions.next()) {
        (Some(s), None) if session_ok(&s) => s.into_owned(),
        _ => return error_json(StatusCode::BAD_REQUEST, "expected ?session=<conversation id>"),
    };
    let read = async {
        let mut out = Vec::new();
        for id in b.shown_ids(&session).await? {
            if let Some(block) = b.shown_block(&id).await?
                && block.session == session
                && block.owner_oid == who.oid
            {
                out.push(json!({"id": block.id, "agent": block.agent, "text": block.text, "created": block.created}));
            }
        }
        anyhow::Ok(out)
    };
    match read.await {
        Ok(blocks) => axum::Json(blocks).into_response(),
        Err(e) => {
            log::error!("audit person={} decision=shown-list-error error={e:#}", who.oid);
            error_json(StatusCode::BAD_GATEWAY, "couldn't read the shown answers: try again shortly")
        }
    }
}

/// `POST /link/shown/{id}/use`: taints the block's session, then gives its text.
pub(crate) async fn use_block<S: LinkStore>(
    State(b): State<Arc<Broker<S>>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let who = match crate::link::person(&b, &headers).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let not_found = || error_json(StatusCode::NOT_FOUND, "no such answer");
    if !id_ok(&id) {
        return not_found();
    }
    let block = match b.shown_block(&id).await {
        Ok(Some(block)) if block.owner_oid == who.oid => block,
        Ok(_) => {
            log::info!("audit person={} shown={id} decision=shown-use-not-found", who.oid);
            return not_found();
        }
        Err(e) => {
            log::error!("audit person={} shown={id} decision=shown-use-error error={e:#}", who.oid);
            return error_json(StatusCode::BAD_GATEWAY, "couldn't read the answer: try again shortly");
        }
    };
    // Taint first: the text reaches the session only once the session is marked.
    if let Err(e) = crate::taint::mark_tainted(&b, &block.session, block.caller.as_deref()).await {
        log::error!(
            "audit session={} person={} shown={id} decision=shown-use-taint-failed error={e:#}",
            block.session.escape_default(),
            who.oid
        );
        return error_json(StatusCode::BAD_GATEWAY, "couldn't record that this conversation has read your mail");
    }
    log::info!(
        "audit session={} person={} shown={id} bytes={} decision=shown-used",
        block.session.escape_default(),
        who.oid,
        block.text.len()
    );
    axum::Json(json!({ "text": block.text })).into_response()
}
