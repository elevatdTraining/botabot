//! D1: once a session has had an answer from the mail agent it is tainted for good, and its
//! outbound tools need the person's one-time confirmation in Botabot.
//!
//! - **`:8083`** (internal, from `delegate-mcp` and `git-broker` only):
//!   `POST /taint {"session"}` marks a session tainted (204), persisted in the store so a restart
//!   can't clear it. `POST /taint/status {"session"}` answers delegate-mcp: `{"tainted": bool}`.
//!   `POST /taint/check {actor_token, op, summary}` answers git-broker:
//!   `{"allow": bool, "message"?}`; ops starting `git push ` or `pull request ` are gated.
//!   `POST /shown` keeps a mail answer shown to the person instead of the assistant
//!   ([`crate::shown`]).
//! - **`:8084`** (the tools gateway's ext_authz, with the request's body): the JSON-RPC body (one
//!   message or a batch) is read for `tools/call`s of a gated tool ([`GATED_TOOLS`]; on the Linear
//!   route, [`LINEAR_PATH`], every tool but [`LINEAR_READS`]). With none,
//!   the call passes without asking anyone. Otherwise the actor token is resolved to its session;
//!   untainted, it passes; tainted, each gated call needs a one-shot approval, or the request is
//!   refused with 403 `needs your confirmation in Botabot: <tool> <summary>` and the call is held
//!   for the session's creator to confirm (for an ember's session, the ember's sponsor: see
//!   [`Answerer`]). A body that can't be read while tainted is refused, and
//!   so is an empty POST body (the gateway may have dropped one too big to forward). A call whose
//!   arguments carry hidden characters ([`is_hidden`]) or that is too long to show whole
//!   ([`FULL_CHARS`]) is held for the person to see, escaped, and can only be denied.
//! - **The charts route** (`:8084`, path [`CHARTS_PATH`], which the charts route's ext_authz
//!   sends whatever the request's path): a `tools/call` there passes only from a session of an
//!   agent on `CHARTS_FROM` (the assistant and Forge), and is never held: `show_chart` sends
//!   nothing out. Housekeeping (initialize, tools/list, GET, DELETE) passes without an identity;
//!   a body that can't be read with certainty is refused.
//! - **The person** (`:8080`, routes in [`crate::link`]): lists their held calls and allows or
//!   denies each. An approval is for that exact call (session, tool, arguments) and is spent by
//!   the first request that uses it.
//!
//! D2, asking first: `POST /approval {session, caller, calls: [{tool, arguments}], reason}` on
//! `:8083` (from `delegate-mcp`'s `request_approval`) fingerprints each call with [`Call::new`],
//! the very function the tools gate uses, and holds them as one **batch** for the session's creator
//! (`{"id"}`); an untainted session gets `{"status": "not_needed"}` and no batch.
//! `GET /approval/<id>?session=<s>&wait=<secs>` long-polls (at most [`MAX_WAIT`]) for the answer:
//! `{"status": "allowed"|"denied"|"waiting"}`. Allow records a one-shot approval for each listed
//! fingerprint, so exactly those calls pass, once each; Deny approves nothing.
//!
//! A taint lasts as long as its session: [`sweep`] (hourly) removes the records of sessions kagent
//! no longer lists.
//!
//! Each taint record also counts the session's calls held for the person's OK and what they
//! decided ([`crate::store::Counts`]; [`count`]). Each real call (one fingerprint) counts once:
//! `held` when it is first held, by the gate (however often it's tried while held) or on a new
//! `request_approval` card, and `allowed` or `denied` once, by whichever holds it first (the gate's
//! Allow/Deny, or the card's answer; a gate copy of a call the card counted, or the card's copy of
//! a call the gate counted, adds nothing). The writes run in the background, never on a
//! request's path. The person reads them with `GET /link/taint/summary` ([`crate::link`]), with
//! `pending` from the calls still waiting here.
//!
//! Held calls, batches and approvals live in memory for 24 hours: a restart drops them, and the assistant's
//! next try holds the call again. Audit lines name the session, person, tool and decision; never
//! the arguments, the summary or a token.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::authz::NO_ACTOR;
use crate::identity::{IdentityError, Owner, OwnerKind};
use crate::store::{Counts, LinkStore};
use crate::{Broker, bearer, error_json};

/// The tools whose arguments leave the person's control (MCP tool names, exact), and the ones
/// `request_approval` takes: Exa's two, Linear's only writes (linear.yaml's allow-list admits them
/// by exact name; a test holds the two in step), and Linear's old snake_case writes while
/// deployments still run them. On the Linear route ([`LINEAR_PATH`]) D1 holds more than these:
/// every tool but [`LINEAR_READS`].
pub const GATED_TOOLS: [&str; 7] =
    ["web_fetch_exa", "web_search_exa", "CreateIssue", "UpdateIssue", "PostComment", "save_issue", "save_comment"];
/// The path the Linear route's ext_authz asks on (linear.yaml `linear-taint` sets it). There D1
/// denies by default: after mail, every `tools/call` but [`LINEAR_READS`] is held, so a Linear
/// tool the gateway might expose later (or by mistake) still needs the person's Allow.
pub const LINEAR_PATH: &str = "/linear/mcp";
/// Linear's reads, which pass D1 on the Linear route: exactly the reads linear.yaml allows (every
/// Get*/List* tool in Linear's tools/list on 2026-12-22, and RetrieveEntities), each by name. They
/// reach only this workspace's own data.
pub const LINEAR_READS: [&str; 31] = [
    "GetCurrentUser",
    "GetProjectUpdateDraft",
    "GetRiskAssessment",
    "GetWorkspaceUsageCreditBalance",
    "GetWorkspaceUsageSpend",
    "ListAutomationRepositories",
    "ListAutomations",
    "ListCycles",
    "ListDocumentTemplates",
    "ListDocuments",
    "ListEligibleTeamsForSkillSharing",
    "ListInboxNotifications",
    "ListInitiativeLabels",
    "ListIssueLabels",
    "ListIssueTemplates",
    "ListIssueViews",
    "ListIssues",
    "ListProjectLabels",
    "ListProjectTemplates",
    "ListProjectUpdates",
    "ListProjectViews",
    "ListProjects",
    "ListReviewCriteria",
    "ListTeamMembers",
    "ListTeamResources",
    "ListTeams",
    "ListUserSkills",
    "ListUsers",
    "ListWorkspaceResources",
    "ListWorkspaceUsageSessions",
    "RetrieveEntities",
];
/// The path the charts route's ext_authz asks on (charts.yaml): every request there is checked
/// against `CHARTS_FROM`, and never for taint. It must stay unique to the charts route: no other
/// route may reach `:8084` with this path, so no catch-all route on the tools gateway may send
/// the original path here (a gated call sent to `/charts` would skip D1).
pub const CHARTS_PATH: &str = "/charts";
/// git-broker ops that are gated (prefixes of `op`).
pub const GATED_OPS: [&str; 2] = ["git push ", "pull request "];
/// The start of every refusal for want of a confirmation.
pub const CONFIRM: &str = "needs your confirmation in Botabot";
/// How long a held call, or an approval, is kept.
pub const PENDING_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// A summary's length, in characters.
pub const SUMMARY_CHARS: usize = 200;
/// The most calls one batch may list.
pub const MAX_BATCH_CALLS: usize = 20;
/// The most characters of a call shown in full; a batch call longer than this is refused.
pub const FULL_CHARS: usize = 4000;
/// The most unanswered batches one session may have.
pub const MAX_OPEN_BATCHES: usize = 5;
/// The most body the tools gateway forwards to ext_authz (`forwardBody.maxSize`, exa.yaml and
/// linear.yaml); a longer one arrives cut to this size, so a body this long is unreadable.
pub const FORWARDED_MAX: usize = 1 << 20;
/// The longest an approval's long-poll waits.
pub const MAX_WAIT: Duration = Duration::from_secs(120);
/// Why a held call can't be allowed, for the person: it has characters they can't see.
pub const REFUSED_HIDDEN: &str = "it has hidden characters (shown as ⟨U+…⟩), so it can't be allowed";
/// Why a held call can't be allowed, for the person: it couldn't be shown whole.
pub const REFUSED_TOO_LONG: &str = "too long to show in full, so it can't be allowed";

/// Who may see and settle a held call: the person whose session it is, or for an ember's session
/// the ember's sponsor. Both by the verified sign-in's oid, never by a UPN (which can change).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answerer {
    /// The session creator's oid.
    Person(String),
    /// The sponsor's oid (`EMBER_IDS`).
    Sponsor { ember: String, oid: String },
}

impl Answerer {
    fn admits(&self, who: &Who) -> bool {
        match self {
            Answerer::Person(oid) => who.oid == oid,
            Answerer::Sponsor { oid, .. } => !oid.is_empty() && who.oid == oid,
        }
    }

    fn ember(&self) -> Option<String> {
        match self {
            Answerer::Person(_) => None,
            Answerer::Sponsor { ember, .. } => Some(ember.clone()),
        }
    }
}

/// The person asking to see or settle held calls: their verified Botabot sign-in's oid.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Who<'a> {
    pub oid: &'a str,
}

impl<'a> Who<'a> {
    pub(crate) fn of(claims: &'a crate::Claims) -> Who<'a> {
        Who { oid: &claims.oid }
    }

    #[cfg(test)]
    pub(crate) fn oid(oid: &'a str) -> Who<'a> {
        Who { oid }
    }
}

/// A call held for the person's confirmation.
#[derive(Clone, Debug)]
pub(crate) struct Held {
    pub id: String,
    pub session: String,
    /// The only one who may see or confirm it.
    pub answerer: Answerer,
    pub tool: String,
    pub summary: String,
    full: String,
    full_cut: bool,
    /// Set when the call can never be allowed (only denied): why, for the person.
    refused: Option<&'static str>,
    /// RFC 3339.
    pub created_at: String,
    fingerprint: String,
    until: Instant,
}

/// What the person's app sees of a held call, or of one call in a batch (which then names its
/// batch and reason, and whether the tool call that asked is still waiting for the answer).
#[derive(Serialize)]
pub(crate) struct HeldView {
    id: String,
    session: String,
    /// Set when the session is an ember's (the viewer is its sponsor): the ember's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    ember: Option<String>,
    tool: String,
    /// One line, at most [`SUMMARY_CHARS`]; ends with `…` when cut.
    summary: String,
    /// The whole call (canonical JSON), at most [`FULL_CHARS`]; `full_cut` when that cut it.
    full: String,
    full_cut: bool,
    /// When set, the call can only be denied: why ([`REFUSED_HIDDEN`], [`REFUSED_TOO_LONG`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    refused: Option<&'static str>,
    created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting: Option<bool>,
}

/// The calls the assistant asked for up front, held as one card.
#[derive(Clone, Debug)]
pub(crate) struct Batch {
    pub id: String,
    pub session: String,
    /// The session creator's oid: the only person who may see or answer it.
    pub person: String,
    pub reason: String,
    pub calls: Vec<Call>,
    created_at: String,
    /// `None` until the person answers.
    answer: Option<bool>,
    /// `request_approval` calls waiting on the answer right now.
    waiters: usize,
    /// The fingerprints of the calls this batch counted as held (those the gate didn't hold
    /// already): it counts their decision too.
    fresh: HashSet<String>,
    until: Instant,
}

impl Batch {
    /// The calls' fingerprints, sorted: two asks for the same calls are the same batch.
    fn key(&self) -> Vec<&str> {
        let mut k: Vec<&str> = self.calls.iter().map(|c| c.fingerprint.as_str()).collect();
        k.sort_unstable();
        k
    }
}

/// A batch's state, for `GET /approval/<id>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Allowed,
    Denied,
    Waiting,
}

impl Answer {
    fn name(self) -> &'static str {
        match self {
            Answer::Allowed => "allowed",
            Answer::Denied => "denied",
            Answer::Waiting => "waiting",
        }
    }
    fn of(answer: Option<bool>) -> Answer {
        match answer {
            Some(true) => Answer::Allowed,
            Some(false) => Answer::Denied,
            None => Answer::Waiting,
        }
    }
}

/// Tainted sessions seen (a cache: the store is the record), held calls and approvals.
#[derive(Default)]
pub struct Taints {
    tainted: Mutex<HashSet<String>>,
    state: Mutex<Book>,
    /// Woken whenever a batch is answered.
    answered: tokio::sync::Notify,
    /// Count writes started and not yet done ([`count`]).
    counting: Arc<AtomicUsize>,
}

#[derive(Default)]
struct Book {
    /// id -> held call.
    held: HashMap<String, Held>,
    /// id -> batch (answered ones stay, for their status, until they expire).
    batches: HashMap<String, Batch>,
    /// fingerprint -> until when the one-shot approval may be used.
    approved: HashMap<String, Instant>,
}

impl Book {
    fn expire(&mut self, now: Instant) {
        self.held.retain(|_, h| now < h.until);
        self.batches.retain(|_, b| now < b.until);
        self.approved.retain(|_, until| now < *until);
    }

    /// Whether an unanswered batch counted this call: then it counts its decision too.
    fn carded(&self, fingerprint: &str) -> bool {
        self.batches.values().any(|b| b.answer.is_none() && b.fresh.contains(fingerprint))
    }
}

/// One `GET /approval` waiting: counted on its batch while it waits, so the person's answer can
/// say whether the tool call got it. Uncounted on drop (the caller gave up) unless already done.
struct Waiter<'a> {
    taints: &'a Taints,
    id: String,
    counted: bool,
}

impl Waiter<'_> {
    fn uncount(&mut self, st: &mut Book) {
        if std::mem::take(&mut self.counted)
            && let Some(b) = st.batches.get_mut(&self.id)
        {
            b.waiters = b.waiters.saturating_sub(1);
        }
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        if self.counted {
            let mut st = self.taints.state.lock().unwrap();
            self.uncount(&mut st);
        }
    }
}

impl Taints {
    /// Whether `session` is known tainted here (the cache in front of the store).
    #[cfg(test)]
    pub(crate) fn is_cached(&self, session: &str) -> bool {
        self.tainted.lock().unwrap().contains(session)
    }

    /// Count writes started and not yet done.
    #[cfg(test)]
    pub(crate) fn counts_in_flight(&self) -> usize {
        self.counting.load(Ordering::SeqCst)
    }

    /// Holds a call for `to` to confirm, unless the same call is already held. Whether it is
    /// newly held (and so counted): not when an unanswered card already counted the same call.
    pub(crate) fn hold(&self, session: &str, to: &Answerer, call: &Call, now: Instant) -> bool {
        let mut st = self.state.lock().unwrap();
        st.expire(now);
        if st.held.values().any(|h| h.fingerprint == call.fingerprint) {
            return false;
        }
        let counted = !st.carded(&call.fingerprint);
        let id = hex::encode(random(16));
        st.held.insert(
            id.clone(),
            Held {
                id,
                session: session.to_string(),
                answerer: to.clone(),
                tool: call.tool.clone(),
                summary: call.summary.clone(),
                full: call.full.clone(),
                full_cut: call.full_cut,
                refused: call.refused,
                created_at: rfc3339_now(),
                fingerprint: call.fingerprint.clone(),
                until: now + PENDING_TTL,
            },
        );
        counted
    }

    /// How many of `who`'s calls in `session` wait for their answer now: held calls and the
    /// calls of unanswered batches, each call once (a call both held and on a card is one).
    pub(crate) fn pending_in(&self, session: &str, who: &Who, now: Instant) -> u64 {
        let mut st = self.state.lock().unwrap();
        st.expire(now);
        let mut calls: HashSet<&str> = st
            .held
            .values()
            .filter(|h| h.session == session && h.answerer.admits(who))
            .map(|h| h.fingerprint.as_str())
            .collect();
        for b in st.batches.values().filter(|b| b.session == session && b.person == who.oid && b.answer.is_none()) {
            calls.extend(b.calls.iter().map(|c| c.fingerprint.as_str()));
        }
        calls.len() as u64
    }

    /// Spends one approval for each of `calls` if every one has one; otherwise spends none.
    /// Returns the calls without an approval. An approval is for one call: a call that appears
    /// more than once in `calls` counts as missing, so one Allow never passes two copies.
    pub(crate) fn take_approvals<'c>(&self, calls: &'c [Call], now: Instant) -> Vec<&'c Call> {
        let mut st = self.state.lock().unwrap();
        st.expire(now);
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for c in calls {
            *seen.entry(c.fingerprint.as_str()).or_default() += 1;
        }
        let missing: Vec<&Call> = calls
            .iter()
            .filter(|c| seen[c.fingerprint.as_str()] > 1 || !st.approved.contains_key(&c.fingerprint))
            .collect();
        if missing.is_empty() {
            for c in calls {
                st.approved.remove(&c.fingerprint);
            }
        }
        missing
    }

    /// `who`'s held calls (their own sessions', and those of the embers they sponsor) and the
    /// calls of their unanswered batches (one entry per call, id `<batch>-<n>`), oldest first.
    pub(crate) fn held_for(&self, who: &Who, now: Instant) -> Vec<HeldView> {
        let mut st = self.state.lock().unwrap();
        st.expire(now);
        let mut mine: Vec<(Instant, usize, HeldView)> = st
            .held
            .values()
            .filter(|h| h.answerer.admits(who))
            .map(|h| {
                let view = HeldView {
                    id: h.id.clone(),
                    session: h.session.clone(),
                    ember: h.answerer.ember(),
                    tool: h.tool.clone(),
                    summary: h.summary.clone(),
                    full: h.full.clone(),
                    full_cut: h.full_cut,
                    refused: h.refused,
                    created_at: h.created_at.clone(),
                    batch: None,
                    reason: None,
                    waiting: None,
                };
                (h.until, 0, view)
            })
            .collect();
        for b in st.batches.values().filter(|b| b.person == who.oid && b.answer.is_none()) {
            for (n, c) in b.calls.iter().enumerate() {
                let view = HeldView {
                    id: format!("{}-{n}", b.id),
                    session: b.session.clone(),
                    ember: None,
                    tool: c.tool.clone(),
                    summary: c.summary.clone(),
                    full: c.full.clone(),
                    full_cut: c.full_cut,
                    refused: c.refused,
                    created_at: b.created_at.clone(),
                    batch: Some(b.id.clone()),
                    reason: Some(b.reason.clone()),
                    waiting: Some(b.waiters > 0),
                };
                mine.push((b.until, n, view));
            }
        }
        mine.sort_by(|a, b| (a.0, a.1, &a.2.id).cmp(&(b.0, b.1, &b.2.id)));
        mine.into_iter().map(|(_, _, v)| v).collect()
    }

    /// Holds `calls` as one batch for `person`, or finds the unanswered batch of this session that
    /// lists the same calls. Returns its id and how many calls were held now (0 for the batch
    /// found), or `None` when the session already has [`MAX_OPEN_BATCHES`] unanswered. Repeated
    /// calls in `calls` count once.
    pub(crate) fn ask(
        &self,
        session: &str,
        person: &str,
        mut calls: Vec<Call>,
        reason: &str,
        now: Instant,
    ) -> Option<(String, u64)> {
        let mut seen = HashSet::new();
        calls.retain(|c| seen.insert(c.fingerprint.clone()));
        let mut st = self.state.lock().unwrap();
        st.expire(now);
        let batch = Batch {
            id: hex::encode(random(16)),
            session: session.to_string(),
            person: person.to_string(),
            reason: one_line(reason),
            calls,
            created_at: rfc3339_now(),
            answer: None,
            waiters: 0,
            fresh: HashSet::new(),
            until: now + PENDING_TTL,
        };
        if let Some(same) = st
            .batches
            .values()
            .find(|b| b.answer.is_none() && b.session == session && b.person == person && b.key() == batch.key())
        {
            return Some((same.id.clone(), 0));
        }
        let open = st.batches.values().filter(|b| b.answer.is_none() && b.session == session).count();
        if open >= MAX_OPEN_BATCHES {
            return None;
        }
        // Calls the gate holds, or another open card counted, are counted there already.
        let mut batch = batch;
        let fresh: HashSet<String> = batch
            .calls
            .iter()
            .map(|c| c.fingerprint.clone())
            .filter(|f| !st.carded(f) && !st.held.values().any(|h| &h.fingerprint == f))
            .collect();
        batch.fresh = fresh;
        let (id, n) = (batch.id.clone(), batch.fresh.len() as u64);
        st.batches.insert(id.clone(), batch);
        Some((id, n))
    }

    /// Answers `who`'s unanswered batch `id`: allowed, each of its calls passes once. Returns
    /// the batch, whether a `request_approval` call was waiting for the answer (and so got it), and
    /// how many calls this answer decides for the counts: the ones the batch counted as held, and
    /// the gate-held copies settled with it (each call once).
    /// `None` when there's no such batch for this person (someone else's included).
    pub(crate) fn answer(&self, who: &Who, id: &str, allow: bool, now: Instant) -> Option<(Batch, bool, u64)> {
        let mut st = self.state.lock().unwrap();
        st.expire(now);
        let b = st.batches.get_mut(id).filter(|b| b.person == who.oid && b.answer.is_none())?;
        b.answer = Some(allow);
        let (batch, waiting) = (b.clone(), b.waiters > 0);
        // The same calls held by the gate are answered with the batch: no second card.
        let listed: HashSet<&str> = batch.calls.iter().map(|c| c.fingerprint.as_str()).collect();
        let mut decided: HashSet<String> = batch.fresh.clone();
        st.held.retain(|_, h| {
            let goes = listed.contains(h.fingerprint.as_str());
            if goes {
                decided.insert(h.fingerprint.clone());
            }
            !goes
        });
        let settled = decided.len() as u64;
        if allow {
            for c in &batch.calls {
                st.approved.insert(c.fingerprint.clone(), now + PENDING_TTL);
            }
        }
        drop(st);
        self.answered.notify_waiters();
        Some((batch, waiting, settled))
    }

    /// Batch `id` of `session`'s state, waiting up to `wait` for the person's answer. `None` when
    /// there's no such batch for this session.
    pub(crate) async fn wait(&self, id: &str, session: &str, wait: Duration) -> Option<Answer> {
        let deadline = tokio::time::Instant::now() + wait.min(MAX_WAIT);
        let mut waiter = Waiter { taints: self, id: id.to_string(), counted: false };
        loop {
            let notified = self.answered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.state.lock().unwrap();
                st.expire(Instant::now());
                let Some(b) = st.batches.get_mut(id).filter(|b| b.session == session) else {
                    waiter.uncount(&mut st);
                    return None;
                };
                if b.answer.is_some() || tokio::time::Instant::now() >= deadline {
                    let answer = Answer::of(b.answer);
                    // Uncounted in the same lock as the last look: an answer after this one
                    // doesn't count it as delivered.
                    waiter.uncount(&mut st);
                    return Some(answer);
                }
                if !waiter.counted {
                    b.waiters += 1;
                    waiter.counted = true;
                }
            }
            let _ = tokio::time::timeout_at(deadline, notified).await;
        }
    }

    /// Settles `who`'s held call `id`: allowed, the same call passes once; denied, it's dropped.
    /// Returns it and whether this decision counts (not when an unanswered card counted the call:
    /// the card's answer does). [`Settle::NotFound`] when there's no such call for this person
    /// (someone else's id included); [`Settle::CannotAllow`] for an Allow of a call that can only
    /// be denied (it stays held).
    pub(crate) fn confirm(&self, who: &Who, id: &str, allow: bool, now: Instant) -> Result<(Held, bool), Settle> {
        let mut st = self.state.lock().unwrap();
        st.expire(now);
        let Some(h) = st.held.get(id).filter(|h| h.answerer.admits(who)) else {
            return Err(Settle::NotFound);
        };
        if let (true, Some(why)) = (allow, h.refused) {
            return Err(Settle::CannotAllow(why));
        }
        let held = st.held.remove(id).ok_or(Settle::NotFound)?;
        if allow {
            st.approved.insert(held.fingerprint.clone(), now + PENDING_TTL);
        }
        let counts = !st.carded(&held.fingerprint);
        Ok((held, counts))
    }
}

/// Why a held call wasn't settled.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Settle {
    NotFound,
    /// An Allow of a call that can only be denied: why, for the person.
    CannotAllow(&'static str),
}

fn random(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf).expect("system randomness");
    buf
}

fn rfc3339_now() -> String {
    let now = time::OffsetDateTime::now_utc();
    now.replace_nanosecond(0).unwrap_or(now).format(&time::format_description::well_known::Rfc3339).unwrap_or_default()
}

/// One gated call: what the person is shown, and what identifies it exactly.
#[derive(Clone, Debug)]
pub(crate) struct Call {
    pub tool: String,
    pub summary: String,
    /// The whole call as the person may read it, at most [`FULL_CHARS`].
    pub full: String,
    pub full_cut: bool,
    pub fingerprint: String,
    /// Set when the call can never be allowed: why, for the person ([`REFUSED_HIDDEN`],
    /// [`REFUSED_TOO_LONG`]).
    pub refused: Option<&'static str>,
}

impl Call {
    /// `tool` with `args` in `session`: the one fingerprint both the tools gate and batches use.
    /// The fingerprint is sha256 over the session, the tool and the arguments as canonical JSON
    /// (keys sorted), so key order doesn't make another call.
    pub(crate) fn new(session: &str, tool: &str, args: &Value) -> Call {
        let canonical = canonical(args);
        let text = match args {
            Value::String(s) => s.as_str(),
            _ => canonical.as_str(),
        };
        Call::build(session, tool, &canonical, text, text, hidden_in(args))
    }

    /// A git-broker step: `summary` (one line) and `full` (the whole step, e.g. a pull request's
    /// body), both part of the fingerprint and both shown.
    pub(crate) fn described(session: &str, op: &str, summary: &str, full: &str) -> Call {
        let args = json!({ "summary": summary, "full": full });
        Call::build(session, op, &canonical(&args), summary, full, hidden_in(&args))
    }

    fn build(session: &str, tool: &str, fingerprinted: &str, summary: &str, full: &str, hidden: bool) -> Call {
        let mut h = Sha256::new();
        for part in [session, tool, fingerprinted] {
            h.update((part.len() as u64).to_be_bytes());
            h.update(part.as_bytes());
        }
        let (full, full_cut) = shown(full, FULL_CHARS);
        let hidden = hidden || tool.chars().any(is_hidden);
        let refused = if hidden {
            Some(REFUSED_HIDDEN)
        } else if full_cut {
            Some(REFUSED_TOO_LONG)
        } else {
            None
        };
        Call {
            tool: one_line(tool),
            summary: one_line(summary),
            full,
            full_cut,
            fingerprint: hex::encode(h.finalize()),
            refused,
        }
    }

    /// What the caller is told when the call is held (or refused outright).
    fn message(&self) -> String {
        match self.refused {
            Some(REFUSED_HIDDEN) => format!(
                "refused: this {} call's arguments contain hidden characters (control, zero-width, bidi, variation or tag characters), which Botabot never sends once a conversation has read mail: make the call again without them",
                self.tool
            ),
            Some(_) => format!(
                "refused: this {} call is too long to show the person in full (at most {FULL_CHARS} characters of arguments), so they can't allow it: make it shorter",
                self.tool
            ),
            None => format!("{CONFIRM}: {} {}", self.tool, self.summary),
        }
    }
}

/// Whether any string in `v` (keys included) has a character the person couldn't see.
fn hidden_in(v: &Value) -> bool {
    match v {
        Value::String(s) => s.chars().any(is_hidden),
        Value::Array(a) => a.iter().any(hidden_in),
        Value::Object(m) => m.iter().any(|(k, v)| k.chars().any(is_hidden) || hidden_in(v)),
        _ => false,
    }
}

/// Characters a gated call may not carry after mail: they're invisible (or move text around), so
/// they could carry or disguise text the person never sees. Control characters but line feed and
/// tab, Unicode format characters ([`is_format`], tags included), variation selectors, the
/// combining grapheme joiner, Hangul and Khmer fillers, Mongolian selectors, and the line and
/// paragraph separators.
pub(crate) fn is_hidden(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || is_format(c)
        || matches!(c as u32,
            0x034F | 0x115F | 0x1160 | 0x17B4 | 0x17B5 | 0x180B..=0x180F | 0x2028 | 0x2029 | 0x3164
            | 0xFE00..=0xFE0F | 0xFFA0 | 0xE0100..=0xE01EF)
}

/// How `c` is shown: hidden characters and whitespace other than space, line feed and tab as
/// `⟨U+XXXX⟩`, so nothing invisible or look-alike reaches the person; everything else as is.
fn visible(c: char, out: &mut String) {
    if is_hidden(c) || (c.is_whitespace() && !matches!(c, ' ' | '\n' | '\t')) {
        out.push_str(&format!("⟨U+{:04X}⟩", c as u32));
    } else {
        out.push(c);
    }
}

/// Compact JSON with object keys sorted, at every depth.
fn canonical(v: &Value) -> String {
    fn write(v: &Value, out: &mut String) {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String(k.clone()).to_string());
                    out.push(':');
                    write(&m[k], out);
                }
                out.push('}');
            }
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(x, out);
                }
                out.push(']');
            }
            scalar => out.push_str(&scalar.to_string()),
        }
    }
    let mut out = String::new();
    write(v, &mut out);
    out
}

/// One line: line feeds and tabs as spaces, hidden characters and odd whitespace escaped
/// ([`visible`]), at most [`SUMMARY_CHARS`] characters, the last of them `…` when it was cut.
fn one_line(s: &str) -> String {
    let flat: String = s.chars().map(|c| if matches!(c, '\n' | '\t') { ' ' } else { c }).collect();
    let (mut line, cut) = shown(&flat, SUMMARY_CHARS);
    if cut {
        line = line.chars().take(SUMMARY_CHARS - 1).collect();
        line.push('…');
    }
    line
}

/// `s` exactly, but with hidden characters and odd whitespace escaped ([`visible`]), cut to `max`
/// characters; and whether it was cut. The embers' tools show mail and chat text with it too.
pub(crate) fn shown(s: &str, max: usize) -> (String, bool) {
    let mut out = String::new();
    for c in s.chars() {
        visible(c, &mut out);
    }
    let n = out.chars().count();
    if n <= max {
        return (out, false);
    }
    (out.chars().take(max).collect(), true)
}

/// Unicode General_Category Cf (format): bidi embeddings, overrides and isolates, zero-width
/// joiners and spaces, word joiners, the BOM, interlinear annotation and tag characters.
pub(crate) fn is_format(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF
        | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

/// A JSON value that refuses duplicate object keys: different parsers keep different duplicates
/// (`{"name":"ListIssues","name":"CreateIssue"}`), so a body with any is unreadable.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("JSON")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(v).map(Value::Number).ok_or_else(|| E::custom("not a JSON number"))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_string()))
    }
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(Strict(v)) = seq.next_element()? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(k) = map.next_key::<String>()? {
            let Strict(v) = map.next_value()?;
            if out.contains_key(&k) {
                return Err(de::Error::custom("duplicate key"));
            }
            out.insert(k, v);
        }
        Ok(Value::Object(out))
    }
}

/// The gated `tools/call`s in a JSON-RPC body (one message or a batch), as (tool, arguments).
/// `Err` when the body can't be read with certainty. An empty body has none on a GET (the SSE
/// stream) or a DELETE (closing the MCP session); on a POST it's unreadable: the gateway may have
/// dropped a body too big to forward, so it fails closed.
///
/// Which calls are gated depends on the route: on [`LINEAR_PATH`] every tool but
/// [`LINEAR_READS`] (deny by default), elsewhere (Exa) the [`GATED_TOOLS`].
fn gated_calls(method: &Method, path: &str, body: &[u8]) -> Result<Vec<(String, Value)>, ()> {
    if path == LINEAR_PATH {
        tool_calls(method, body, |name| GATED_TOOLS.contains(&name) || !LINEAR_READS.contains(&name))
    } else {
        tool_calls(method, body, |name| GATED_TOOLS.contains(&name))
    }
}

/// The `tools/call`s in a JSON-RPC body whose tool name `pick` chooses, as (tool, arguments);
/// `Err` when the body can't be read with certainty (see [`gated_calls`]).
fn tool_calls(method: &Method, body: &[u8], pick: impl Fn(&str) -> bool) -> Result<Vec<(String, Value)>, ()> {
    if body.len() >= FORWARDED_MAX {
        // The gateway cuts a longer body to this size (seen with mocks): never read a prefix.
        return Err(());
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return if method == Method::POST { Err(()) } else { Ok(Vec::new()) };
    }
    let Strict(v) = serde_json::from_slice(body).map_err(|_| ())?;
    let messages = match v {
        Value::Array(a) => a,
        m @ Value::Object(_) => vec![m],
        _ => return Err(()),
    };
    let mut out = Vec::new();
    for m in messages {
        let Value::Object(mut m) = m else { return Err(()) };
        if m.get("method").and_then(Value::as_str) != Some("tools/call") {
            continue;
        }
        let Some(Value::Object(mut params)) = m.remove("params") else { return Err(()) };
        let Some(Value::String(name)) = params.remove("name") else { return Err(()) };
        if pick(&name) {
            out.push((name, params.remove("arguments").unwrap_or(Value::Null)));
        }
    }
    Ok(out)
}

/// A held call's name for the log: the tool, or for git ops only the kind (`git-push`,
/// `pull-request`), so the repository stays out of it.
pub(crate) fn log_name(tool: &str) -> &str {
    if tool.starts_with("git push ") {
        "git-push"
    } else if tool.starts_with("pull request ") {
        "pull-request"
    } else {
        tool
    }
}

/// Adds `add` to `session`'s counts in the store, in the background: never on a request's path,
/// so a slow store delays no decision. Concurrent writes are ordered by the store (the taint
/// Secret's resourceVersion). A failure is logged; the decision it counts stands.
pub(crate) fn count<S: LinkStore>(b: &Arc<Broker<S>>, session: &str, add: Counts) {
    if add.is_zero() {
        return;
    }
    /// Uncounts the write when its task ends, however it ends.
    struct InFlight(Arc<AtomicUsize>);
    impl Drop for InFlight {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    b.taints.counting.fetch_add(1, Ordering::SeqCst);
    let flight = InFlight(b.taints.counting.clone());
    let (b, session) = (b.clone(), session.to_string());
    tokio::spawn(async move {
        let _flight = flight;
        match b.store().count(&session, add).await {
            Ok(true) => {}
            Ok(false) => {
                log::warn!("audit session={} decision=count-skipped-no-taint-record", session.escape_default())
            }
            Err(e) => log::error!("audit session={} decision=count-failed error={e:#}", session.escape_default()),
        }
    });
}

/// `n` calls held now.
pub(crate) fn held(n: u64) -> Counts {
    Counts { held: n, ..Counts::default() }
}

/// `n` calls the person allowed (or denied).
pub(crate) fn decided(allow: bool, n: u64) -> Counts {
    if allow { Counts { allowed: n, ..Counts::default() } } else { Counts { denied: n, ..Counts::default() } }
}

fn audit(session: &str, person: &str, tool: &str, decision: &str) {
    log::info!("audit session={session} person={person} tool={tool} decision={decision}");
}

/// Whether `session` is tainted: known here, or in the store (and then remembered: a taint is
/// never lifted while the session lives).
async fn is_tainted<S: LinkStore>(b: &Broker<S>, session: &str) -> anyhow::Result<bool> {
    if b.taints.tainted.lock().unwrap().contains(session) {
        return Ok(true);
    }
    let tainted = b.store().is_tainted(session).await?;
    if tainted {
        b.taints.tainted.lock().unwrap().insert(session.to_string());
    }
    Ok(tainted)
}

/// How often [`sweep`] runs, and how old a taint must be before it may go.
pub const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);
pub const SWEEP_GRACE: Duration = Duration::from_secs(60 * 60);

/// Removes the taints of deleted sessions (spec D1: a taint lasts as long as its session). A
/// taint older than `grace` goes when its session isn't in kagent's list of its agent's sessions
/// (the agent it was recorded with; for older records, every agent in `DELEGATE_FROM`). Fails
/// closed: any list that can't be read whole stops the sweep, and an agent that lists no sessions
/// at all removes nothing. Returns how many were removed.
pub async fn sweep<S: LinkStore>(b: &Broker<S>, grace: Duration) -> anyhow::Result<usize> {
    let records = b.store().taints().await?;
    let old: Vec<_> = records.into_iter().filter(|r| r.age.is_some_and(|a| a >= grace)).collect();
    if old.is_empty() {
        return Ok(0);
    }
    let mut agents: Vec<String> = b.config().delegate_from.clone();
    agents.extend(old.iter().filter_map(|r| r.agent.clone()));
    agents.sort();
    agents.dedup();
    // agent -> its sessions' taint names.
    let mut live: HashMap<String, HashSet<String>> = HashMap::new();
    for a in &agents {
        let Some((ns, name)) = a.split_once('/') else { continue };
        let sessions =
            b.identity.sessions_of(ns, name).await.map_err(|e| anyhow::anyhow!("listing {a}'s sessions: {e}"))?;
        live.insert(a.clone(), sessions.iter().map(|s| crate::store::taint_secret_name(s)).collect());
    }
    let legacy: HashSet<String> =
        b.config().delegate_from.iter().filter_map(|a| live.get(a)).flatten().cloned().collect();
    let mut removed = HashSet::new();
    for r in &old {
        let listed = match &r.agent {
            Some(a) => live.get(a).cloned().unwrap_or_default(),
            None => legacy.clone(),
        };
        if listed.is_empty() || listed.contains(&r.name) {
            continue;
        }
        b.store().untaint(&r.name).await?;
        log::info!(
            "audit taint={} agent={} decision=taint-removed-session-gone",
            r.name,
            r.agent.as_deref().unwrap_or("-")
        );
        removed.insert(r.name.clone());
    }
    if !removed.is_empty() {
        b.taints.tainted.lock().unwrap().retain(|s| !removed.contains(&crate::store::taint_secret_name(s)));
    }
    Ok(removed.len())
}

/// The internal taint API (`:8083`): `delegate-mcp` and `git-broker` only.
pub fn taint_router<S: LinkStore>(broker: Arc<Broker<S>>) -> Router {
    Router::new()
        .route("/taint", post(taint::<S>))
        .route("/taint/check", post(check::<S>))
        .route("/taint/status", post(status::<S>))
        .route("/approval", post(ask_approval::<S>))
        .route("/approval/{id}", get(approval_status::<S>))
        .route("/shown", post(crate::shown::show::<S>))
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .with_state(broker)
}

#[derive(Deserialize)]
struct TaintBody {
    session: String,
    /// The session's agent (`namespace/name`), so the sweep knows whose session list to check.
    #[serde(default)]
    agent: Option<String>,
}

/// `namespace/name`, each part letters, digits, `-` and `.`.
pub(crate) fn agent_name(a: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty() && p.len() <= 253 && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    };
    a.split_once('/').is_some_and(|(ns, name)| part(ns) && part(name))
}

/// Marks `session` tainted for good: persisted in the store first (so a restart can't clear it),
/// then remembered here. `POST /taint` and a shown answer's "Use this" ([`crate::shown`]) both
/// taint through this.
pub(crate) async fn mark_tainted<S: LinkStore>(
    b: &Broker<S>,
    session: &str,
    agent: Option<&str>,
) -> anyhow::Result<()> {
    b.store().taint(session, agent).await?;
    b.taints.tainted.lock().unwrap().insert(session.to_string());
    Ok(())
}

async fn taint<S: LinkStore>(State(b): State<Arc<Broker<S>>>, body: Bytes) -> Response {
    let (session, agent) = match serde_json::from_slice::<TaintBody>(&body) {
        Ok(t)
            if !t.session.trim().is_empty() && t.session.len() <= 256 && t.agent.as_deref().is_none_or(agent_name) =>
        {
            (t.session, t.agent)
        }
        _ => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "expected {\"session\": \"<session id>\", \"agent\"?: \"<namespace/name>\"}",
            );
        }
    };
    if let Err(e) = mark_tainted(&b, &session, agent.as_deref()).await {
        log::error!("audit session={} decision=taint-failed error={e:#}", session.escape_default());
        return error_json(StatusCode::BAD_GATEWAY, "couldn't record the taint");
    }
    log::info!("audit session={} decision=tainted", session.escape_default());
    StatusCode::NO_CONTENT.into_response()
}

/// delegate-mcp's question before it picks a delegate's answer rules: `{"tainted": bool}` for
/// `{"session"}`. 502 when the store can't be read (delegate-mcp then applies the strict rules).
async fn status<S: LinkStore>(State(b): State<Arc<Broker<S>>>, body: Bytes) -> Response {
    let session = match serde_json::from_slice::<TaintBody>(&body) {
        Ok(t) if !t.session.trim().is_empty() && t.session.len() <= 256 => t.session,
        _ => return error_json(StatusCode::BAD_REQUEST, "expected {\"session\": \"<session id>\"}"),
    };
    match is_tainted(&b, &session).await {
        Ok(tainted) => axum::Json(json!({ "tainted": tainted })).into_response(),
        Err(e) => {
            log::error!("audit session={} decision=status-error error={e:#}", session.escape_default());
            error_json(StatusCode::BAD_GATEWAY, "couldn't read the taint")
        }
    }
}

#[derive(Deserialize)]
struct CheckBody {
    actor_token: String,
    op: String,
    #[serde(default)]
    summary: String,
    /// The whole step (pushed refs, a pull request's title, branches and body): shown, and part
    /// of what's approved.
    #[serde(default)]
    full: Option<String>,
}

/// git-broker's check: `{allow, message?}`.
async fn check<S: LinkStore>(State(b): State<Arc<Broker<S>>>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<CheckBody>(&body) else {
        return error_json(StatusCode::BAD_REQUEST, "expected {\"actor_token\", \"op\", \"summary\"}");
    };
    let allow = || axum::Json(json!({ "allow": true })).into_response();
    let deny = |m: &str| axum::Json(json!({ "allow": false, "message": m })).into_response();
    if !GATED_OPS.iter().any(|p| req.op.starts_with(p)) {
        return allow();
    }
    let kind = log_name(&req.op);
    let owner = match owner(&b, &req.actor_token).await {
        Ok(o) => o,
        Err(r) => {
            return match r {
                OwnerError::Down(m) => error_json(StatusCode::BAD_GATEWAY, &m),
                OwnerError::Refused(_, m) => deny(&m),
            };
        }
    };
    let Some(to) = answerer(&b, &owner) else {
        audit(&owner.session, &owner.creator, kind, "deny-no-sponsor");
        return deny(NO_SPONSOR);
    };
    match is_tainted(&b, &owner.session).await {
        Ok(false) => {
            audit(&owner.session, &owner.creator, kind, "allow-untainted");
            allow()
        }
        Ok(true) => {
            let call = match &req.full {
                Some(full) => Call::described(&owner.session, &req.op, &req.summary, full),
                None => Call::new(&owner.session, &req.op, &Value::String(req.summary.clone())),
            };
            let calls = [call];
            let now = Instant::now();
            if calls[0].refused.is_some() {
                let new = b.taints.hold(&owner.session, &to, &calls[0], now);
                audit(&owner.session, &owner.creator, kind, "held-refused");
                count(&b, &owner.session, held(new.into()));
                return deny(&calls[0].message());
            }
            if b.taints.take_approvals(&calls, now).is_empty() {
                audit(&owner.session, &owner.creator, kind, "allow-confirmed");
                return allow();
            }
            let new = b.taints.hold(&owner.session, &to, &calls[0], now);
            audit(&owner.session, &owner.creator, kind, "held");
            count(&b, &owner.session, held(new.into()));
            deny(&calls[0].message())
        }
        Err(e) => {
            log::error!("audit session={} person={} decision=error-store error={e:#}", owner.session, owner.creator);
            error_json(StatusCode::BAD_GATEWAY, "the broker couldn't read the session's taint: try again shortly")
        }
    }
}

#[derive(Deserialize)]
struct AskBody {
    session: String,
    caller: String,
    calls: Vec<AskCall>,
    reason: String,
}

#[derive(Deserialize)]
struct AskCall {
    tool: String,
    arguments: Map<String, Value>,
}

/// delegate-mcp's `request_approval`: `{id}` for a batch the person must answer, or
/// `{status: "not_needed"}` in an untainted session. The session and caller come from the
/// headers this broker's own ext_authz (`:8082`) set on the call.
async fn ask_approval<S: LinkStore>(State(b): State<Arc<Broker<S>>>, body: Bytes) -> Response {
    let bad = |m: &str| error_json(StatusCode::BAD_REQUEST, m);
    let Ok(Strict(v)) = serde_json::from_slice::<Strict>(&body) else {
        return bad("expected {\"session\", \"caller\", \"calls\": [{\"tool\", \"arguments\"}], \"reason\"}");
    };
    let Ok(req) = serde_json::from_value::<AskBody>(v) else {
        return bad("expected {\"session\", \"caller\", \"calls\": [{\"tool\", \"arguments\"}], \"reason\"}");
    };
    let unprintable = |v: &str| v.chars().any(char::is_control);
    if req.session.trim().is_empty()
        || req.session.len() > 256
        || req.caller.len() > 256
        || unprintable(&req.session)
        || unprintable(&req.caller)
    {
        return bad("expected a session and a caller");
    }
    if req.calls.is_empty() || req.calls.len() > MAX_BATCH_CALLS {
        return bad(&format!("list 1 to {MAX_BATCH_CALLS} calls"));
    }
    if let Some(c) = req.calls.iter().find(|c| !GATED_TOOLS.contains(&c.tool.as_str())) {
        return bad(&format!(
            "{} doesn't need asking first: only {} do",
            one_line(&c.tool).chars().take(64).collect::<String>(),
            GATED_TOOLS.join(", ")
        ));
    }
    if req.reason.trim().is_empty() {
        return bad("say in a few words why you need these calls (reason)");
    }
    if req.reason.chars().any(is_hidden) {
        return bad(
            "the reason contains hidden characters (control, zero-width, bidi, variation or tag characters): write it without them",
        );
    }
    let (session, caller) = (req.session.as_str(), req.caller.as_str());
    let tools: Vec<&str> = req.calls.iter().map(|c| c.tool.as_str()).collect();
    let tools = tools.join(",");
    if !b.config().delegate_from.iter().any(|a| a == caller) {
        log::info!(
            "audit session={} caller={} decision=approval-refused-caller",
            session.escape_default(),
            caller.escape_default()
        );
        return error_json(StatusCode::FORBIDDEN, &format!("{} may not ask for approval", caller.escape_default()));
    }
    let person = match b.identity.person_of(session, caller).await {
        Ok(p) => p,
        Err(IdentityError::Unreachable(m)) => {
            log::warn!("audit decision=error-kagent detail={}", m.escape_default());
            return error_json(StatusCode::BAD_GATEWAY, "the broker couldn't reach kagent: try again shortly");
        }
        Err(e) => {
            log::info!(
                "audit session={} decision=approval-refused-session detail={}",
                session.escape_default(),
                e.to_string().escape_default()
            );
            return error_json(
                StatusCode::FORBIDDEN,
                "approval is asked only in a session a person started in Botabot",
            );
        }
    };
    // An ember's session never reaches here (the delegate gateway refuses it); if one did, its
    // creator is no person who could answer the card.
    if b.config().embers.by_oid(&person).is_some() {
        log::info!("audit session={} decision=approval-refused-ember", session.escape_default());
        return error_json(StatusCode::FORBIDDEN, "approval is asked only in a session a person started in Botabot");
    }
    match is_tainted(&b, session).await {
        Ok(false) => {
            audit(session, &person, &tools, "approval-not-needed");
            axum::Json(json!({ "status": "not_needed" })).into_response()
        }
        Ok(true) => {
            let calls: Vec<Call> =
                req.calls.iter().map(|c| Call::new(session, &c.tool, &Value::Object(c.arguments.clone()))).collect();
            if let Some(c) = calls.iter().find(|c| c.refused == Some(REFUSED_HIDDEN)) {
                return bad(&format!(
                    "a {} call's arguments contain hidden characters (control, zero-width, bidi, variation or tag characters), which Botabot never sends once a conversation has read mail: list it without them",
                    c.tool
                ));
            }
            if let Some(c) = calls.iter().find(|c| c.full_cut) {
                return bad(&format!(
                    "a {} call is too long to show the person in full (at most {FULL_CHARS} characters of arguments): make it shorter",
                    c.tool
                ));
            }
            let Some((id, new)) = b.taints.ask(session, &person, calls, &req.reason, Instant::now()) else {
                audit(session, &person, &tools, "approval-refused-too-many");
                return error_json(
                    StatusCode::TOO_MANY_REQUESTS,
                    &format!(
                        "{MAX_OPEN_BATCHES} requests are already waiting for the person's answer in this conversation: wait for their answer before asking again"
                    ),
                );
            };
            log::info!("audit session={session} person={person} tool={tools} batch={id} decision=approval-asked");
            count(&b, session, held(new));
            axum::Json(json!({ "id": id })).into_response()
        }
        Err(e) => {
            log::error!("audit session={session} person={person} decision=error-store error={e:#}");
            error_json(StatusCode::BAD_GATEWAY, "the broker couldn't read the session's taint: try again shortly")
        }
    }
}

#[derive(Deserialize)]
struct WaitQuery {
    #[serde(default)]
    session: String,
    #[serde(default)]
    wait: u64,
}

/// `GET /approval/<id>?session=<s>&wait=<secs>`: the batch's state, after up to `wait` seconds
/// (at most [`MAX_WAIT`]) for the person's answer.
async fn approval_status<S: LinkStore>(
    State(b): State<Arc<Broker<S>>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<WaitQuery>,
) -> Response {
    let wait = Duration::from_secs(q.wait).min(MAX_WAIT);
    match b.taints.wait(&id, &q.session, wait).await {
        Some(answer) => axum::Json(json!({ "status": answer.name() })).into_response(),
        None => error_json(StatusCode::NOT_FOUND, "no such approval for this session"),
    }
}

enum OwnerError {
    /// A denial: its status and message.
    Refused(StatusCode, String),
    /// kagent couldn't be reached.
    Down(String),
}

/// The refusal when an ember's session has no sponsor to hold its calls for.
pub const NO_SPONSOR: &str = "this ember has no sponsor on record, so its calls can't be held for anyone";

/// Who settles `owner`'s held calls: the person, or for an ember's session its sponsor. `None`
/// (fail closed: the caller refuses) for an ember the registry doesn't know.
pub(crate) fn answerer<S: LinkStore>(b: &Broker<S>, owner: &Owner) -> Option<Answerer> {
    match &owner.kind {
        OwnerKind::Person => Some(Answerer::Person(owner.creator.clone())),
        OwnerKind::Ember(name) => {
            b.config().embers.get(name).map(|e| Answerer::Sponsor { ember: name.clone(), oid: e.sponsor_oid.clone() })
        }
    }
}

async fn owner<S: LinkStore>(b: &Broker<S>, actor: &str) -> Result<Owner, OwnerError> {
    match b.resolve(actor).await {
        Ok(o) => Ok(o),
        Err(e @ (IdentityError::NoActor | IdentityError::Rejected(_))) => {
            log::info!("audit decision=deny-no-actor detail={}", e.to_string().escape_default());
            Err(OwnerError::Refused(StatusCode::UNAUTHORIZED, NO_ACTOR.into()))
        }
        Err(IdentityError::NotAPerson(m)) => {
            log::info!("audit decision=deny-not-a-person detail={}", m.escape_default());
            Err(OwnerError::Refused(
                StatusCode::FORBIDDEN,
                format!("{m}: this tool is used only in a session a person started in Botabot"),
            ))
        }
        Err(IdentityError::Unreachable(m)) => {
            log::warn!("audit decision=error-kagent detail={}", m.escape_default());
            Err(OwnerError::Down("the broker couldn't reach kagent: try again shortly".into()))
        }
    }
}

/// The tools gateway's ext_authz (`:8084`): every method and path; the body is the original
/// request's.
pub fn tools_authz_router<S: LinkStore>(broker: Arc<Broker<S>>) -> Router {
    Router::new().fallback(tools_check::<S>).with_state(broker)
}

async fn tools_check<S: LinkStore>(
    State(b): State<Arc<Broker<S>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Only the charts route's ext_authz asks on this path (see CHARTS_PATH: keep it unique).
    if uri.path() == CHARTS_PATH {
        return charts_check(&b, &method, &headers, &body).await;
    }
    let calls = gated_calls(&method, uri.path(), &body);
    if matches!(calls, Ok(ref c) if c.is_empty()) {
        // Housekeeping and ungated tools: nothing to decide.
        return StatusCode::OK.into_response();
    }
    let owner = match owner(&b, bearer(&headers).unwrap_or("")).await {
        Ok(o) => o,
        Err(OwnerError::Refused(status, m)) => return error_json(status, &m),
        Err(OwnerError::Down(m)) => return error_json(StatusCode::BAD_GATEWAY, &m),
    };
    let (session, person) = (owner.session.as_str(), owner.creator.as_str());
    let Some(to) = answerer(&b, &owner) else {
        audit(session, person, "-", "deny-no-sponsor");
        return error_json(StatusCode::FORBIDDEN, NO_SPONSOR);
    };
    let tools = match &calls {
        Ok(c) => c.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join(","),
        Err(()) => "-".into(),
    };
    match is_tainted(&b, session).await {
        Ok(false) => {
            audit(session, person, &tools, "allow-untainted");
            return StatusCode::OK.into_response();
        }
        Ok(true) => {}
        Err(e) => {
            log::error!("audit session={session} person={person} decision=error-store error={e:#}");
            return error_json(
                StatusCode::BAD_GATEWAY,
                "the broker couldn't read the session's taint: try again shortly",
            );
        }
    }
    let Ok(calls) = calls else {
        audit(session, person, "-", "deny-unreadable");
        return error_json(StatusCode::FORBIDDEN, &format!("{CONFIRM}: unreadable request"));
    };
    let calls: Vec<Call> = calls.iter().map(|(tool, args)| Call::new(session, tool, args)).collect();
    let now = Instant::now();
    // Calls the person could never allow are held for them to see, and refused.
    let refused: Vec<&Call> = calls.iter().filter(|c| c.refused.is_some()).collect();
    if let Some(first) = refused.first() {
        let mut new = 0;
        for c in &refused {
            new += u64::from(b.taints.hold(session, &to, c, now));
            audit(session, person, log_name(&c.tool), "held-refused");
        }
        count(&b, session, held(new));
        return error_json(StatusCode::FORBIDDEN, &first.message());
    }
    let missing = b.taints.take_approvals(&calls, now);
    let Some(first) = missing.first() else {
        audit(session, person, &tools, "allow-confirmed");
        return StatusCode::OK.into_response();
    };
    let mut new = 0;
    for c in &missing {
        new += u64::from(b.taints.hold(session, &to, c, now));
        audit(session, person, log_name(&c.tool), "held");
    }
    count(&b, session, held(new));
    error_json(StatusCode::FORBIDDEN, &first.message())
}

/// The charts route: any `tools/call` needs a session of an agent on `CHARTS_FROM`; nothing is
/// held (the tool sends nothing out, so taint doesn't matter). Audit lines name the session,
/// person, agent and decision, never the chart.
async fn charts_check<S: LinkStore>(b: &Broker<S>, method: &Method, headers: &HeaderMap, body: &[u8]) -> Response {
    let calls = match tool_calls(method, body, |_| true) {
        Ok(c) if c.is_empty() => return StatusCode::OK.into_response(),
        Ok(c) => c,
        Err(()) => {
            log::info!("audit route=charts decision=deny-unreadable");
            return error_json(StatusCode::FORBIDDEN, "unreadable request");
        }
    };
    let owner = match owner(b, bearer(headers).unwrap_or("")).await {
        Ok(o) => o,
        Err(OwnerError::Refused(status, m)) => return error_json(status, &m),
        Err(OwnerError::Down(m)) => return error_json(StatusCode::BAD_GATEWAY, &m),
    };
    let tools: String = calls.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join(",").chars().take(100).collect();
    let allowed = b.config().charts_from.contains(&owner.agent);
    let decision = if allowed { "allow-agent" } else { "deny-agent" };
    // Tool names are free text from the caller: capped and escaped.
    log::info!(
        "audit session={} person={} agent={} tool={} decision={decision}",
        owner.session,
        owner.creator,
        owner.agent,
        tools.escape_default()
    );
    if allowed {
        StatusCode::OK.into_response()
    } else {
        error_json(StatusCode::FORBIDDEN, &format!("{} may not use show_chart", owner.agent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_lists_each_call_once() {
        let t = Taints::default();
        let now = Instant::now();
        let (id, n) = t
            .ask("s", "oid-a", vec![call(json!({"q": 1})), call(json!({"q": 1})), call(json!({"q": 2}))], "r", now)
            .unwrap();
        assert_eq!(n, 2);
        let mine = t.held_for(&Who::oid("oid-a"), now);
        assert_eq!(mine.len(), 2);
        assert!(mine.iter().all(|v| v.batch.as_deref() == Some(id.as_str())));
        assert!(t.held_for(&Who::oid("oid-b"), now).is_empty());
        assert!(t.answer(&Who::oid("oid-b"), &id, true, now).is_none());
        let (b, waiting, _) = t.answer(&Who::oid("oid-a"), &id, true, now).unwrap();
        assert_eq!((b.calls.len(), waiting), (2, false));
        assert!(t.take_approvals(&[call(json!({"q": 1}))], now).is_empty());
        assert!(t.take_approvals(&[call(json!({"q": 2}))], now).is_empty());
        assert_eq!(t.take_approvals(&[call(json!({"q": 1}))], now).len(), 1);
    }

    fn call(args: Value) -> Call {
        Call::new("s", "web_search_exa", &args)
    }

    #[test]
    fn held_calls_and_approvals_expire_after_a_day() {
        let t = Taints::default();
        let now = Instant::now();
        t.hold("s", &Answerer::Person("oid-a".into()), &call(json!({"q": 1})), now);
        assert_eq!(t.held_for(&Who::oid("oid-a"), now + PENDING_TTL - Duration::from_secs(1)).len(), 1);
        assert!(t.held_for(&Who::oid("oid-a"), now + PENDING_TTL).is_empty());

        t.hold("s", &Answerer::Person("oid-a".into()), &call(json!({"q": 2})), now);
        let id = t.held_for(&Who::oid("oid-a"), now)[0].id.clone();
        assert!(t.confirm(&Who::oid("oid-a"), &id, true, now).is_ok());
        let calls = [call(json!({"q": 2}))];
        assert_eq!(t.take_approvals(&calls, now + PENDING_TTL).len(), 1, "a day-old approval was used");
    }

    #[test]
    fn fingerprint_separates_its_parts() {
        let a = Call::new("ab", "c", &json!(null));
        let b = Call::new("a", "bc", &json!(null));
        assert_ne!(a.fingerprint, b.fingerprint);
        assert_eq!(
            Call::new("s", "t", &json!({"a": 1, "b": [{"y": 1, "x": 2}]})).fingerprint,
            Call::new("s", "t", &json!({"b": [{"x": 2, "y": 1}], "a": 1})).fingerprint
        );
    }

    #[test]
    fn gated_calls_reads_batches_and_refuses_the_odd() {
        let body = json!([{"method": "tools/list"}, {"method": "tools/call", "params": {"name": "CreateIssue"}}]);
        let got = gated_calls(&Method::POST, "/mcp", body.to_string().as_bytes()).unwrap();
        assert_eq!(got, vec![("CreateIssue".to_string(), Value::Null)]);
        assert!(gated_calls(&Method::GET, "/mcp", b"  \n").unwrap().is_empty());
        assert!(gated_calls(&Method::POST, "/mcp", b"  \n").is_err(), "an empty POST is unreadable");
        // A body as long as the gateway's cap may be a cut one, even if its prefix parses.
        let mut cut = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#.to_vec();
        cut.resize(FORWARDED_MAX, b' ');
        assert!(gated_calls(&Method::POST, "/mcp", &cut).is_err());
        assert!(gated_calls(&Method::POST, "/mcp", &cut[..FORWARDED_MAX - 1]).unwrap().is_empty());
        for bad in [&b"nope"[..], b"null", b"[null]", br#"{"a":1,"a":2}"#, br#"{"method":"tools/call","params":[]}"#] {
            assert!(gated_calls(&Method::POST, "/mcp", bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    /// On the Linear route D1 denies by default: every tool but the reads is gated, a new or
    /// unknown one included; elsewhere (Exa) only GATED_TOOLS are, exactly as before.
    #[test]
    fn linear_route_gates_all_but_reads() {
        let names = |path: &str, tool: &str| {
            let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool}});
            gated_calls(&Method::POST, path, body.to_string().as_bytes()).unwrap().len()
        };
        for t in [
            "CreateIssue",
            "UpdateIssue",
            "PostComment",
            "save_issue",
            "save_comment",
            "DeleteIssue",
            "SearchEntities",
            "SomeNewTool",
            "web_search_exa",
            "listissues",
        ] {
            assert_eq!(names(LINEAR_PATH, t), 1, "{t} isn't gated on the Linear route");
        }
        for t in LINEAR_READS {
            assert_eq!(names(LINEAR_PATH, t), 0, "{t} is gated on the Linear route");
        }
        for t in ["DeleteIssue", "SomeNewTool", "ListIssues", "get_code_context_exa"] {
            assert_eq!(names("/exa/mcp", t), 0, "{t} is gated off the Linear route");
        }
        for t in GATED_TOOLS {
            assert_eq!(names("/exa/mcp", t), 1, "{t}");
            assert!(!LINEAR_READS.contains(&t), "{t} is both gated and a read");
        }
        // Only the exact path is the Linear route; anything else keeps the old rule.
        assert_eq!(names("/linear/mcp/", "DeleteIssue"), 0);
    }

    /// linear.yaml, parsed: its `linear-tools` policy is an Allow that names each tool exactly
    /// (no prefix, so a tool Linear adds later is refused); its reads are [`LINEAR_READS`] and its
    /// other names are exactly the Linear writes in [`GATED_TOOLS`]; no other policy in
    /// lab/cluster targets the Linear backend; and `linear-taint` asks on [`LINEAR_PATH`].
    #[test]
    fn linear_allow_list_matches_the_broker() {
        use std::collections::BTreeSet;
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab/cluster");
        let docs = |file: &std::path::Path| -> Vec<Value> {
            let yaml = std::fs::read_to_string(file).unwrap_or_else(|e| panic!("reading {}: {e}", file.display()));
            serde_saphyr::from_multiple::<Value>(&yaml).unwrap_or_else(|e| panic!("parsing {}: {e}", file.display()))
        };
        let linear = docs(&dir.join("linear.yaml"));
        let named = |kind: &str, name: &str| {
            linear
                .iter()
                .find(|d| d["kind"] == kind && d["metadata"]["name"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("no {kind} {name}"))
        };
        let policy = named("AgentgatewayPolicy", "linear-tools");
        assert_eq!(
            policy["spec"]["targetRefs"],
            json!([{"group": "agentgateway.dev", "kind": "AgentgatewayBackend", "name": "linear"}])
        );
        let authz = &policy["spec"]["backend"]["mcp"]["authorization"];
        assert_eq!(authz["action"], "Allow");
        assert_eq!(
            authz["policy"].as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()),
            Some(vec!["matchExpressions".to_string()])
        );
        let exprs = authz["policy"]["matchExpressions"].as_array().expect("matchExpressions is a list");
        let allowed: BTreeSet<&str> = exprs
            .iter()
            .map(|e| {
                let e = e.as_str().unwrap_or_else(|| panic!("{e}: not a string"));
                let name = e.strip_prefix("mcp.tool.name == \"").and_then(|r| r.strip_suffix('"'));
                let name =
                    name.unwrap_or_else(|| panic!("{e}: only exact `mcp.tool.name == \"…\"` matches are allowed"));
                assert!(!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'), "{e}");
                name
            })
            .collect();
        assert_eq!(allowed.len(), exprs.len(), "a name is listed twice");
        let reads: BTreeSet<&str> = LINEAR_READS.into_iter().collect();
        let writes: BTreeSet<&str> = allowed.difference(&reads).copied().collect();
        assert_eq!(writes, BTreeSet::from(["CreateIssue", "PostComment", "UpdateIssue"]), "Linear's non-read tools");
        assert_eq!(
            allowed.intersection(&reads).copied().collect::<BTreeSet<_>>(),
            reads,
            "linear.yaml's reads are LINEAR_READS"
        );
        let gated_linear: BTreeSet<&str> =
            GATED_TOOLS.into_iter().filter(|t| !t.ends_with("_exa") && !t.starts_with("save_")).collect();
        assert_eq!(gated_linear, writes, "every Linear write the gateway allows is in GATED_TOOLS, and only those");
        // Deletes, other writes, search and file readers, the old snake_case names and a tool
        // Linear might add later are all off the list.
        for refused in [
            "DeleteIssue",
            "DeleteComment",
            "EditComment",
            "CreateProject",
            "UpdateProject",
            "BulkUpdateIssue",
            "SearchEntities",
            "SearchDocumentation",
            "ReadFile",
            "ExtractImages",
            "ViewImage",
            "PrepareFileUpload",
            "save_issue",
            "save_comment",
            "list_teams",
            "GetIssueSecrets",
            "ListEverything",
            "SomeNewTool",
        ] {
            assert!(!allowed.contains(refused), "{refused} is allowed");
        }
        // The Linear route's ext_authz asks on LINEAR_PATH.
        let taint = named("AgentgatewayPolicy", "linear-taint");
        assert_eq!(taint["spec"]["traffic"]["extAuth"]["http"]["path"], format!("\"{LINEAR_PATH}\""));
        // No other policy anywhere in lab/cluster targets the Linear backend (or widens it).
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        files.retain(|f| f.extension().is_some_and(|x| x == "yaml"));
        files.sort();
        let mut others = Vec::new();
        for f in &files {
            for d in docs(f) {
                let targets_linear = d["spec"]["targetRefs"]
                    .as_array()
                    .is_some_and(|t| t.iter().any(|r| r["kind"] == "AgentgatewayBackend" && r["name"] == "linear"));
                if d["kind"] == "AgentgatewayPolicy" && targets_linear && d["metadata"]["name"] != "linear-tools" {
                    others.push(format!("{}: {}", f.display(), d["metadata"]["name"]));
                }
            }
        }
        assert!(others.is_empty(), "other policies on the Linear backend: {others:?}");
        assert!(files.len() > 5, "found only {} manifests", files.len());
    }
}
