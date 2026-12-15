//! kagent backend: drive an agent hosted by kagent (https://kagent.dev) via A2A.
//!
//! Two protocol generations, told apart by where the agent card lives:
//!
//! * **kagent 1.x (A2A 1.0):** `{controller}/agents/{namespace}/{agent}`, every request
//!   carrying `A2A-Version: 1.0`; `SendStreamingMessage` per prompt and `CancelTask` for
//!   interrupts. Replies stream as one `artifactUpdate` per text chunk.
//! * **kagent 0.x (A2A 0.3):** `{controller}/api/a2a/{namespace}/{agent}/`; `message/stream`
//!   and `tasks/cancel`.
//!
//! The controller listens on 8083 (`kubectl -n kagent port-forward svc/kagent-controller 8083`
//! locally). Either way we keep the `contextId`, so a conversation stays in one kagent session.
//! 1.0 replies are rewritten into the 0.3 shapes (`kind`, lower-case roles and states) so one
//! translator serves both.

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, anyhow};
use serde_json::{Value, json};

use super::hitl::{self, Parked};
use super::{QuestionState, SessionCommand, SessionConfig, SessionEvent, SessionHandle};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Proto {
    /// kagent 0.x, A2A 0.3.
    V0,
    /// kagent 1.x, A2A 1.0.
    V1,
}

#[derive(Default)]
struct Shared {
    context_id: Option<String>,
    task_id: Option<String>,
    /// Learned from the agent card on first contact.
    proto: Option<Proto>,
    /// The task is parked on a question or an approval: kagent takes only its answer (with this
    /// task's id) or a CancelTask, so `task_id` is kept when the turn ends.
    parked: Option<Parked>,
    /// Replaying history: a parked request is only shown for the last turn.
    replaying: bool,
    /// The latest task state seen (0.3 spelling: `working`, `failed`, ...).
    last_state: Option<String>,
}

/// Claude Code's question tool: kagent turns it into a HITL request, shown as a card, so the
/// call itself (and its result) isn't shown as a step.
const ASK_TOOL: &str = "AskUserQuestion";

/// Why a typed message isn't sent while the agent waits for an answer: kagent would fail the
/// task (its harness takes only the answer).
pub const WAITING_FOR_ANSWER: &str =
    "The agent is waiting for your answer to its question above. Answer it there (\"Other…\" takes your own words), or Interrupt to cancel the question.";

/// A turn has ended: the task is forgotten unless it is parked on a request.
fn end_turn(shared: &Mutex<Shared>) {
    let mut s = shared.lock().unwrap();
    if s.parked.is_none() {
        s.task_id = None;
    }
}

/// The message for a typed prompt, in the conversation's context. Refused while a task is parked
/// on a request.
fn prompt_message(proto: Proto, text: &str, shared: &Mutex<Shared>) -> anyhow::Result<Value> {
    let s = shared.lock().unwrap();
    if s.parked.is_some() {
        return Err(anyhow!(WAITING_FOR_ANSWER));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let mut message = match proto {
        Proto::V0 => json!({"kind": "message", "role": "user", "messageId": id, "parts": [{"kind": "text", "text": text}]}),
        Proto::V1 => json!({"role": "ROLE_USER", "messageId": id, "parts": [{"text": text}]}),
    };
    if let Some(ctx) = s.context_id.clone() {
        message["contextId"] = json!(ctx);
    }
    Ok(message)
}

/// The message answering a parked request; from here on the task is the one this session follows
/// (also after a restart, when the request came from history).
fn answer_message(proto: Proto, parked: &Parked, response: &hitl::Response, shared: &Mutex<Shared>) -> anyhow::Result<Value> {
    hitl::validate(&parked.request, response).map_err(|e| anyhow!(e))?;
    let mut s = shared.lock().unwrap();
    s.task_id = Some(parked.task_id.clone());
    s.parked = Some(parked.clone());
    Ok(hitl::message(proto == Proto::V1, parked, response))
}

/// Where an agent lives: controller base URL, namespace and name.
#[derive(Clone)]
struct Target {
    base: String,
    ns: String,
    name: String,
}

impl Target {
    fn endpoint(&self, proto: Proto) -> String {
        let Target { base, ns, name } = self;
        match proto {
            Proto::V0 => format!("{base}/api/a2a/{ns}/{name}/"),
            Proto::V1 => format!("{base}/agents/{ns}/{name}"),
        }
    }

    fn card_url(&self, proto: Proto) -> String {
        match proto {
            Proto::V0 => format!("{}.well-known/agent.json", self.endpoint(proto)),
            Proto::V1 => format!("{}/.well-known/agent-card.json", self.endpoint(proto)),
        }
    }
}

/// Finds which protocol the agent speaks by fetching its card (1.0's path first).
fn detect(target: &Target, token: Option<&str>) -> anyhow::Result<(Proto, Value)> {
    let v1 = target.card_url(Proto::V1);
    let e1 = match get_json(&v1, token, Proto::V1) {
        Ok(card) => return Ok((Proto::V1, card)),
        Err(e) => e,
    };
    let v0 = target.card_url(Proto::V0);
    match get_json(&v0, token, Proto::V0) {
        Ok(card) => Ok((Proto::V0, card)),
        Err(e0) => {
            let missing = |e: &anyhow::Error| format!("{e:#}").starts_with("HTTP 404");
            if missing(&e1) && missing(&e0) {
                Err(no_agent(target))
            } else {
                Err(anyhow!("no agent card at {v1} ({e1:#}) or {v0} ({e0:#})"))
            }
        }
    }
}

/// Neither card is there: kagent has no such agent (any more).
fn no_agent(target: &Target) -> anyhow::Error {
    anyhow!(NoAgent(format!(
        "kagent at {} has no agent {}/{} (check the name with `kubectl get agents -A`)",
        target.base, target.ns, target.name
    )))
}

#[derive(Debug)]
struct NoAgent(String);

impl std::fmt::Display for NoAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoAgent {}

/// The protocol a conversation's history is read with. A removed agent (kagent/coder, renamed
/// kagent/forge) has no card any more, but kagent 1.x keeps its conversations and still serves
/// their turns at its endpoint, so they're read as 1.x: read-only, since it no longer answers.
fn history_proto(detected: anyhow::Result<Proto>) -> anyhow::Result<Proto> {
    match detected {
        Err(e) if e.is::<NoAgent>() => Ok(Proto::V1),
        other => other,
    }
}

/// The agent's protocol, detecting it on first use.
fn proto(shared: &Mutex<Shared>, target: &Target, token: Option<&str>) -> anyhow::Result<Proto> {
    if let Some(p) = shared.lock().unwrap().proto {
        return Ok(p);
    }
    let (p, _) = detect(target, token)?;
    shared.lock().unwrap().proto = Some(p);
    Ok(p)
}

pub fn spawn(config: &SessionConfig) -> anyhow::Result<SessionHandle> {
    let target = target(config)?;
    let agent_ref = config.kagent_agent.trim().to_owned();
    let (cmd_tx, cmd_rx) = async_channel::unbounded::<SessionCommand>();
    let (ev_tx, ev_rx) = async_channel::unbounded::<SessionEvent>();
    let shared = Arc::new(Mutex::new(Shared {
        context_id: config.resume.clone().filter(|s| !s.is_empty()),
        task_id: None,
        proto: None,
        parked: None,
        replaying: false,
        last_state: None,
    }));

    // Fetch the agent card up front so a bad URL fails visibly and early.
    {
        let ev_tx = ev_tx.clone();
        let ctx = shared.lock().unwrap().context_id.clone();
        let agent_ref = agent_ref.clone();
        let target = target.clone();
        let shared = shared.clone();
        std::thread::spawn(move || match bearer(&agent_ref).and_then(|t| detect(&target, t.as_deref())) {
            Ok((proto, card)) => {
                shared.lock().unwrap().proto = Some(proto);
                let name = card.get("name").and_then(Value::as_str).unwrap_or("agent");
                let _ = ev_tx.send_blocking(SessionEvent::Started {
                    session_id: ctx,
                    model: Some(format!("kagent:{name}")),
                });
                if let Some(acct) = crate::auth::account() {
                    let _ = ev_tx.send_blocking(SessionEvent::Notice(format!(
                        "Authenticated through the gateway as {} ({})",
                        acct.name, acct.username
                    )));
                }
                if let Some(desc) = card.get("description").and_then(Value::as_str) {
                    let _ = ev_tx.send_blocking(SessionEvent::Notice(desc.to_owned()));
                }
            }
            Err(e) => {
                let _ = ev_tx.send_blocking(SessionEvent::Stderr(format!("could not load the agent card: {e:#}")));
            }
        });
    }

    std::thread::spawn(move || {
        while let Ok(command) = cmd_rx.recv_blocking() {
            match command {
                SessionCommand::Prompt(text) => {
                    let (target, ev_tx, shared, agent_ref) = (target.clone(), ev_tx.clone(), shared.clone(), agent_ref.clone());
                    std::thread::spawn(move || {
                        let _ = run_turn(&target, &agent_ref, &shared, &ev_tx, |proto, shared| prompt_message(proto, &text, shared));
                    });
                }
                SessionCommand::Answer { parked, response } => {
                    let (target, ev_tx, shared, agent_ref) = (target.clone(), ev_tx.clone(), shared.clone(), agent_ref.clone());
                    std::thread::spawn(move || {
                        let result = run_turn(&target, &agent_ref, &shared, &ev_tx, |proto, shared| {
                            answer_message(proto, &parked, &response, shared)
                        });
                        let state = after_answer(&shared, &parked, &result);
                        let _ = ev_tx.send_blocking(SessionEvent::QuestionUpdate { key: parked.key(), state });
                    });
                }
                SessionCommand::CancelQuestion { parked, dismiss } => {
                    let cancel = |t: Option<&str>| -> anyhow::Result<()> {
                        let proto = proto(&shared, &target, t)?;
                        cancel_task(&target, proto, &parked.task_id, t)
                    };
                    let result = bearer(&agent_ref).and_then(|t| cancel(t.as_deref())).map_err(|e| format!("{e:#}"));
                    if let Err(e) = &result
                        && !task_gone(e)
                    {
                        let _ = ev_tx.send_blocking(SessionEvent::Stderr(format!("cancel failed: {e}")));
                    }
                    if let Some(state) = after_cancel(&shared, &parked, &result, dismiss) {
                        let _ = ev_tx.send_blocking(SessionEvent::QuestionUpdate { key: parked.key(), state });
                    }
                }
                // Signed out: the next person never answers this one's question.
                SessionCommand::ForgetQuestions => {
                    let mut s = shared.lock().unwrap();
                    if s.parked.take().is_some() {
                        s.task_id = None;
                    }
                }
                SessionCommand::Interrupt => {
                    let task = shared.lock().unwrap().task_id.clone();
                    if let Some(task_id) = task {
                        let cancel = |t: Option<&str>| -> anyhow::Result<()> {
                            let proto = proto(&shared, &target, t)?;
                            cancel_task(&target, proto, &task_id, t)
                        };
                        let result = bearer(&agent_ref).and_then(|t| cancel(t.as_deref())).map_err(|e| format!("{e:#}"));
                        if let Err(e) = &result
                            && !task_gone(e)
                        {
                            let _ = ev_tx.send_blocking(SessionEvent::Stderr(format!("cancel failed: {e}")));
                        }
                        // A parked task has no stream to say it ended: close its card here.
                        let parked = shared.lock().unwrap().parked.clone().filter(|p| p.task_id == task_id);
                        if let Some(parked) = parked
                            && let Some(state) = after_cancel(&shared, &parked, &result, false)
                        {
                            let _ = ev_tx.send_blocking(SessionEvent::QuestionUpdate { key: parked.key(), state });
                        }
                    }
                }
                // kagent handles tool approval server-side; nothing to answer.
                SessionCommand::Permission { .. } => {}
                SessionCommand::Stop => {
                    let _ = ev_tx.send_blocking(SessionEvent::Exited(Some(0)));
                    break;
                }
            }
        }
    });

    Ok(SessionHandle {
        commands: cmd_tx,
        events: ev_rx,
    })
}

/// Where a request stands after the turn its answer started: still parked on it (kagent didn't
/// take the answer), ended without it (failed, cancelled), or answered.
fn answered_state(s: &Shared, key: &str) -> QuestionState {
    if s.parked.as_ref().is_some_and(|p| p.key() == key) {
        QuestionState::Open
    } else if matches!(s.last_state.as_deref(), Some("failed" | "rejected" | "canceled")) {
        QuestionState::Closed
    } else {
        QuestionState::Answered
    }
}

/// The task an answer or a cancel was for has ended or is gone, as kagent 1.0.1 says it (live):
/// `-32001` TASK_NOT_FOUND (no such task), `-32002` TASK_NOT_CANCELABLE, and for an answer to a
/// finished task `-32004` "task in a terminal state". (CancelTask on a finished task isn't an
/// error: it returns the task.) A plain `-32004` (busy, waiting for another task) is not.
pub(crate) fn task_gone(err: &str) -> bool {
    err.contains("-32001")
        || err.contains("-32002")
        || err.contains("TASK_NOT_FOUND")
        || err.contains("TASK_NOT_CANCELABLE")
        || err.contains("terminal state")
}

/// Forgets `parked` (and its task) if this session still follows it.
fn forget(shared: &Mutex<Shared>, parked: &Parked) {
    let mut s = shared.lock().unwrap();
    if s.parked.as_ref().is_some_and(|p| p.task_id == parked.task_id) {
        s.parked = None;
    }
    if s.task_id.as_deref() == Some(parked.task_id.as_str()) && s.parked.is_none() {
        s.task_id = None;
    }
}

/// After the turn an answer started: a task that ended or is gone closes the card and is
/// forgotten (else the card would stay open and block every message); otherwise as
/// [`answered_state`].
fn after_answer(shared: &Mutex<Shared>, parked: &Parked, result: &Result<(), String>) -> QuestionState {
    if let Err(e) = result
        && task_gone(e)
    {
        forget(shared, parked);
        return QuestionState::Closed;
    }
    answered_state(&shared.lock().unwrap(), &parked.key())
}

/// After a CancelTask for `parked`: cancelled, already ended or gone, or dismissed by the person
/// (whatever kagent said) closes the card and forgets the task. Any other failure leaves both.
fn after_cancel(shared: &Mutex<Shared>, parked: &Parked, result: &Result<(), String>, dismiss: bool) -> Option<QuestionState> {
    let closed = match result {
        Ok(()) => true,
        Err(e) => dismiss || task_gone(e),
    };
    closed.then(|| {
        forget(shared, parked);
        QuestionState::Closed
    })
}

/// One turn: the message `build` makes, streamed to its end, then `TurnFinished`. The error, if
/// any, as shown.
fn run_turn(
    target: &Target,
    agent_ref: &str,
    shared: &Arc<Mutex<Shared>>,
    ev_tx: &async_channel::Sender<SessionEvent>,
    build: impl FnOnce(Proto, &Mutex<Shared>) -> anyhow::Result<Value>,
) -> Result<(), String> {
    let started = std::time::Instant::now();
    let result = bearer(agent_ref).and_then(|t| {
        let proto = proto(shared, target, t.as_deref())?;
        let message = build(proto, shared)?;
        stream_message(target, proto, message, shared, ev_tx, t.as_deref())
    });
    if let Err(e) = &result {
        let _ = ev_tx.send_blocking(SessionEvent::Stderr(format!("{e:#}")));
    }
    end_turn(shared);
    let _ = ev_tx.send_blocking(SessionEvent::TurnFinished {
        is_error: result.is_err(),
        cost_usd: None,
        duration_ms: Some(started.elapsed().as_millis() as u64),
    });
    result.map_err(|e| format!("{e:#}"))
}

/// `CancelTask` (`tasks/cancel` in 0.3); an A2A error in the reply is a failure.
fn cancel_task(target: &Target, proto: Proto, task_id: &str, token: Option<&str>) -> anyhow::Result<()> {
    let method = if proto == Proto::V1 { "CancelTask" } else { "tasks/cancel" };
    let mut resp = post(&target.endpoint(proto), &rpc(method, json!({"id": task_id})), false, token, proto)?;
    let reply: Value = resp.body_mut().read_json().unwrap_or(Value::Null);
    if let Some(err) = reply.get("error") {
        return Err(anyhow!("A2A error: {err}"));
    }
    Ok(())
}

/// The agents a kagent 1.x controller offers, as `namespace/name`, from its MCP endpoint's
/// `list_agents` tool (the controller's only JSON listing; the rest is gRPC).
pub fn list_agents(kagent_url: &str) -> anyhow::Result<Vec<String>> {
    let text = mcp_call(kagent_url, "list_agents", json!({}))?;
    parse_agent_list(&text)
}

pub(crate) fn base_url(kagent_url: &str) -> &str {
    let base = kagent_url.trim().trim_end_matches('/');
    if base.is_empty() { "http://127.0.0.1:8083" } else { base }
}

/// Calls one of kagent's MCP tools (stateless streamable HTTP) and returns the raw reply.
fn mcp_call(kagent_url: &str, tool: &str, arguments: Value) -> anyhow::Result<String> {
    mcp_call_with(kagent_url, bearer("")?.as_deref(), tool, arguments)
}

/// [`mcp_call`] with the token already in hand.
fn mcp_call_with(kagent_url: &str, token: Option<&str>, tool: &str, arguments: Value) -> anyhow::Result<String> {
    let url = format!("{}/mcp", base_url(kagent_url));
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}});
    let resp = with_auth(agent().post(&url), token)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-06-18")
        .send_json(&body)
        .with_context(|| format!("POST {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        return Err(explain_status(status, &resp.into_body().read_to_string().unwrap_or_default()));
    }
    Ok(resp.into_body().read_to_string()?)
}

/// A tool call's `structuredContent`, from a reply sent as plain JSON or one SSE `data:` event.
fn mcp_result(tool: &str, text: &str) -> anyhow::Result<Value> {
    let json = text
        .lines()
        .find_map(|l| l.strip_prefix("data:"))
        .map(str::trim)
        .unwrap_or(text.trim());
    let reply: Value = serde_json::from_str(json).with_context(|| format!("kagent's {tool} reply isn't JSON"))?;
    if let Some(err) = reply.get("error") {
        return Err(anyhow!("{tool} failed: {err}"));
    }
    let result = reply.get("result").ok_or_else(|| anyhow!("{tool} returned no result"))?;
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let msg = result.pointer("/content/0/text").and_then(Value::as_str).unwrap_or("unknown error");
        return Err(anyhow!("{tool} failed: {msg}"));
    }
    Ok(result.get("structuredContent").cloned().unwrap_or(Value::Null))
}

fn parse_agent_list(text: &str) -> anyhow::Result<Vec<String>> {
    let result = mcp_result("list_agents", text)?;
    let mut agents: Vec<String> = result
        .pointer("/agents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| Some(format!("{}/{}", a.get("namespace")?.as_str()?, a.get("name")?.as_str()?)))
        .collect();
    agents.sort();
    Ok(agents)
}

/// One of your earlier sessions with an agent, newest first.
#[derive(Clone, Debug)]
pub struct PastKagentSession {
    pub id: String,
    /// Its kagent name, else its first prompt.
    pub title: String,
    pub last_prompt: Option<String>,
    pub turns: usize,
    pub updated: std::time::SystemTime,
}

/// The signed-in person's sessions with `agent_ref` (kagent lists only the caller's own).
pub fn list_sessions(kagent_url: &str, agent_ref: &str) -> anyhow::Result<Vec<PastKagentSession>> {
    let (ns, name) = agent_ref
        .split_once('/')
        .ok_or_else(|| anyhow!("agent should be namespace/name, got {agent_ref:?}"))?;
    let text = mcp_call(kagent_url, "list_sessions", json!({"agent": {"namespace": ns, "name": name}, "page_size": 50}))?;
    let mut sessions = parse_session_list(&text)?;
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated));
    sessions.truncate(12);
    // Prompts make the list recognisable; a session whose turns can't be read still shows.
    let target = Target { base: base_url(kagent_url).to_owned(), ns: ns.to_owned(), name: name.to_owned() };
    let token = bearer(agent_ref)?;
    for s in &mut sessions {
        if let Ok(prompts) = session_prompts(&target, token.as_deref(), &s.id) {
            s.turns = prompts.len();
            if s.title.is_empty() {
                s.title = prompts.first().cloned().unwrap_or_default();
            }
            s.last_prompt = prompts.last().filter(|p| **p != s.title).cloned();
        }
        if s.title.is_empty() {
            s.title = format!("Session {}", &s.id[..s.id.len().min(8)]);
        }
    }
    Ok(sessions)
}

fn parse_session_list(text: &str) -> anyhow::Result<Vec<PastKagentSession>> {
    let result = mcp_result("list_sessions", text)?;
    Ok(result
        .pointer("/sessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let when = s.get("updated_at").or(s.get("created_at")).and_then(Value::as_str).unwrap_or_default();
            Some(PastKagentSession {
                id: s.get("id")?.as_str()?.to_owned(),
                title: s.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(),
                last_prompt: None,
                turns: 0,
                updated: parse_rfc3339(when).unwrap_or(std::time::UNIX_EPOCH),
            })
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Conversation names: kagent's `rename_session`, meter's `/conversation-meta`, `/namer`.
// All reached through the kagent gateway with the person's own token (`bearer("")`).
// ---------------------------------------------------------------------------

/// meter's state for one kagent context: whether the person named the conversation themselves,
/// after how many of their messages it was last named automatically, and whether it is starred.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Meta {
    pub manual_name: bool,
    pub named_turns: u8,
    /// meter before 0.1.3 doesn't send it.
    #[serde(default)]
    pub starred: bool,
}

/// Naming calls are small; a stuck gateway mustn't hold a naming thread for long.
const NAMING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn naming_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(NAMING_TIMEOUT))
        .build()
        .into()
}

fn meta_url(kagent_url: &str, ctx: &str) -> String {
    format!("{}/conversation-meta/{ctx}", base_url(kagent_url))
}

/// `GET /conversation-meta/{ctx}` from meter.
pub fn meta(kagent_url: &str, token: Option<&str>, ctx: &str) -> anyhow::Result<Meta> {
    let url = meta_url(kagent_url, ctx);
    let mut resp = with_auth(naming_agent().get(&url), token).call().with_context(|| format!("GET {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        return Err(explain_status(status, &resp.into_body().read_to_string().unwrap_or_default()));
    }
    Ok(resp.body_mut().read_json()?)
}

/// `PUT /conversation-meta/{ctx}` with `body`: meter sets the fields named and keeps the rest.
fn patch_meta(kagent_url: &str, token: Option<&str>, ctx: &str, body: &Value) -> anyhow::Result<()> {
    let url = meta_url(kagent_url, ctx);
    let resp = with_auth(naming_agent().put(&url), token).send_json(body).with_context(|| format!("PUT {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        return Err(explain_status(status, &resp.into_body().read_to_string().unwrap_or_default()));
    }
    Ok(())
}

/// Writes `meta`'s naming fields only: the star is left as meter has it, so naming never undoes
/// a star made meanwhile (here or on another device).
pub fn put_meta(kagent_url: &str, token: Option<&str>, ctx: &str, meta: &Meta) -> anyhow::Result<()> {
    patch_meta(kagent_url, token, ctx, &json!({"manual_name": meta.manual_name, "named_turns": meta.named_turns}))
}

/// Stars (or unstars) conversation `ctx`, and nothing else.
pub fn put_starred(kagent_url: &str, token: Option<&str>, ctx: &str, on: bool) -> anyhow::Result<()> {
    patch_meta(kagent_url, token, ctx, &json!({"starred": on}))
}

/// `GET /conversation-meta?ids=…` (at most 50, meter's cap): the [`Meta`] of each id meter showed
/// (the person's own); others are absent.
pub fn metas(kagent_url: &str, token: Option<&str>, ids: &[String]) -> anyhow::Result<std::collections::HashMap<String, Meta>> {
    let url = format!("{}/conversation-meta?ids={}", base_url(kagent_url), ids.join(","));
    let mut resp = with_auth(naming_agent().get(&url), token).call().with_context(|| format!("GET {}/conversation-meta?ids=", base_url(kagent_url)))?;
    if !resp.status().is_success() {
        let status = resp.status();
        return Err(explain_status(status, &resp.into_body().read_to_string().unwrap_or_default()));
    }
    Ok(resp.body_mut().read_json()?)
}

/// The longest message sent to `/namer`, in characters (the first words carry the topic).
pub const NAMER_MESSAGE_CHARS: usize = 1000;

/// Asks namer for a name for conversation `ctx` from the person's first (and second) message.
/// `Ok(None)`: namer has no usable name, keep the current one. Any other answer (404 not yours
/// or no such conversation, 401, 400, 413, 429) is an error starting `HTTP <status>`.
pub fn name_conversation(kagent_url: &str, token: Option<&str>, ctx: &str, messages: &[String]) -> anyhow::Result<Option<String>> {
    let url = format!("{}/namer", base_url(kagent_url));
    let messages: Vec<String> = messages.iter().take(2).map(|m| m.chars().take(NAMER_MESSAGE_CHARS).collect()).collect();
    let body = json!({"context": ctx, "messages": messages});
    let mut resp = with_auth(naming_agent().post(&url), token).send_json(&body).with_context(|| format!("POST {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        return Err(explain_status(status, &resp.into_body().read_to_string().unwrap_or_default()));
    }
    let reply: Value = resp.body_mut().read_json().context("namer's reply isn't JSON")?;
    Ok(reply.get("name").and_then(Value::as_str).map(str::to_owned))
}

/// An error from [`name_conversation`] that is namer's rate limit.
pub fn is_rate_limited(e: &anyhow::Error) -> bool {
    format!("{e:#}").starts_with("HTTP 429")
}

/// Renames kagent session `ctx` (kagent's `rename_session` MCP tool).
pub fn rename_session(kagent_url: &str, token: Option<&str>, ctx: &str, name: &str) -> anyhow::Result<()> {
    let text = mcp_call_with(kagent_url, token, "rename_session", json!({"session_id": ctx, "name": name}))?;
    mcp_result("rename_session", &text).map(|_| ())
}

// ---------------------------------------------------------------------------
// Conversation usage: meter's `GET /usage/{ctx}` through the kagent gateway.
// ---------------------------------------------------------------------------

/// One model's usage, as meter's `ModelLine` (`connectors/meter/src/lib.rs`).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct ModelUsage {
    pub model: String,
    pub requests: u64,
    /// Total input, cache reads and writes included.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Estimated USD; 0 when `price_known` is false.
    pub cost_usd: f64,
    pub price_known: bool,
}

/// A delegated descendant conversation's usage (meter's `ChildLine`): listed only when kagent
/// confirmed it's the asking person's.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct ChildUsage {
    pub agent: String,
    pub context: String,
    pub models: Vec<ModelUsage>,
}

/// What one kagent context used, as meter's `Summary`.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct Usage {
    pub models: Vec<ModelUsage>,
    pub children: Vec<ChildUsage>,
    /// The namer's usage for this conversation.
    pub naming: Option<ModelUsage>,
    pub total_cost_usd: f64,
    pub gaps: bool,
    pub partial: bool,
    /// Some line has no price: the total is a lower bound.
    pub unpriced: bool,
    pub recorded: bool,
}

/// A kagent context id as it may go into a URL path: `[A-Za-z0-9_-]`, at most 128.
pub fn is_context_id(ctx: &str) -> bool {
    !ctx.is_empty() && ctx.len() <= 128 && ctx.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// meter's answer to `/usage/{ctx}`: 404 (no such conversation yet, or not yours) is None, not
/// an error.
pub fn parse_usage(status: u16, body: &str) -> anyhow::Result<Option<Usage>> {
    match status {
        404 => Ok(None),
        200..=299 => Ok(Some(serde_json::from_str(body).context("meter's usage isn't the expected JSON")?)),
        _ => Err(explain_status(ureq::http::StatusCode::from_u16(status).unwrap_or(ureq::http::StatusCode::BAD_GATEWAY), body)),
    }
}

/// `GET /usage/{ctx}` from meter: what conversation `ctx` (and the delegated conversations kagent
/// confirms are yours) used. None: meter has nothing for it (404).
pub fn usage(kagent_url: &str, token: Option<&str>, ctx: &str) -> anyhow::Result<Option<Usage>> {
    if !is_context_id(ctx) {
        return Ok(None);
    }
    let url = format!("{}/usage/{ctx}", base_url(kagent_url));
    let resp = with_auth(naming_agent().get(&url), token).call().with_context(|| format!("GET {url}"))?;
    let status = resp.status().as_u16();
    parse_usage(status, &resp.into_body().read_to_string().unwrap_or_default())
}

/// The session's prompts, oldest first (one per turn; replies aren't fetched).
fn session_prompts(target: &Target, token: Option<&str>, context: &str) -> anyhow::Result<Vec<String>> {
    let body = rpc("ListTasks", json!({"contextId": context, "historyLength": 1, "includeArtifacts": false, "pageSize": 100}));
    let mut resp = post(&target.endpoint(Proto::V1), &body, false, token, Proto::V1)?;
    let reply: Value = resp.body_mut().read_json()?;
    let mut tasks: Vec<Value> = reply.pointer("/result/tasks").and_then(Value::as_array).cloned().unwrap_or_default();
    tasks.sort_by_key(|t| t.pointer("/status/timestamp").and_then(Value::as_str).unwrap_or_default().to_owned());
    Ok(tasks
        .iter()
        .filter_map(|t| {
            t.get("history")?.as_array()?.iter().find(|m| m.get("role").and_then(Value::as_str) == Some("ROLE_USER"))
        })
        .filter_map(|m| m.pointer("/parts/0/text").and_then(Value::as_str))
        .map(|t| t.lines().next().unwrap_or_default().trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect())
}

/// `2026-12-08T19:35:00.123Z` (or with an offset) as a SystemTime.
fn parse_rfc3339(s: &str) -> Option<std::time::SystemTime> {
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, sec) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    // Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let mut secs = days * 86_400 + h * 3600 + mi * 60 + sec;
    let tail = &s[19..];
    let tz = tail.find(['+', '-']).map(|i| &tail[i..]);
    if let Some(tz) = tz.filter(|t| t.len() >= 6) {
        let off = tz[1..3].parse::<i64>().ok()? * 3600 + tz[4..6].parse::<i64>().ok()? * 60;
        secs -= if tz.starts_with('+') { off } else { -off };
    }
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(u64::try_from(secs).ok()?))
}

/// A kagent 1.x session's earlier turns, replayed as the events a live session produces:
/// each turn's prompt, then its reply (text, tool calls and results) in order.
pub fn load_history(config: &SessionConfig) -> anyhow::Result<Vec<SessionEvent>> {
    let Some(context) = config.resume.as_deref().map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(Vec::new());
    };
    let target = target(config)?;
    let token = bearer(config.kagent_agent.trim())?;
    let proto = history_proto(detect(&target, token.as_deref()).map(|(p, _)| p))?;
    if proto != Proto::V1 {
        return Err(anyhow!("restoring history needs kagent 1.x"));
    }
    let tasks = list_tasks(&agent(), &target, token.as_deref(), proto, context, usize::MAX)?;
    if tasks.is_empty() {
        return Err(anyhow!(
            "kagent has no turns for session {context}; it may have been deleted with its agent"
        ));
    }
    let mut events = replay_tasks(tasks);
    // A restored card must still be answerable: ask kagent for the task itself (it may have been
    // answered or cancelled since the list was read). Unreadable: keep it (Dismiss closes it).
    events.retain(|e| match e {
        SessionEvent::Question(p) => task_state(&target, token.as_deref(), &p.task_id)
            .is_none_or(|st| matches!(st.as_str(), "TASK_STATE_INPUT_REQUIRED" | "TASK_STATE_AUTH_REQUIRED")),
        _ => true,
    });
    Ok(events)
}

/// The turns (tasks) of conversation `context`, with their history and artifacts, as the token's
/// person may see them (kagent shows only their own): at most `max_pages` pages of 100, through
/// `http` (whose timeouts apply).
fn list_tasks(
    http: &ureq::Agent,
    target: &Target,
    token: Option<&str>,
    proto: Proto,
    context: &str,
    max_pages: usize,
) -> anyhow::Result<Vec<Value>> {
    let mut tasks = Vec::new();
    let mut page_token = String::new();
    for _ in 0..max_pages {
        let body = rpc("ListTasks", json!({
            "contextId": context,
            "historyLength": 100,
            "includeArtifacts": true,
            "pageSize": 100,
            "pageToken": page_token,
        }));
        let mut resp = post_with(http, &target.endpoint(proto), &body, false, token, proto)?;
        let reply: Value = resp.body_mut().with_config().limit(64 * 1024 * 1024).read_json()?;
        if let Some(err) = reply.get("error") {
            return Err(anyhow!("kagent couldn't list this session's turns: {err}"));
        }
        let result = reply.get("result").cloned().unwrap_or(Value::Null);
        tasks.extend(result.get("tasks").and_then(Value::as_array).cloned().unwrap_or_default());
        page_token = result.get("nextPageToken").and_then(Value::as_str).unwrap_or_default().to_owned();
        if page_token.is_empty() {
            break;
        }
    }
    Ok(tasks)
}

/// A `show_chart` call's arguments in some stored turns, by the call's id: an artifact part of
/// type `function_call` whose tool is `show_chart` (any prefix), whose result (a
/// `function_response` part with that id) was exactly `shown`. Arguments kept as text are
/// parsed. None when there is no such call.
pub fn find_chart_call(tasks: &[Value], call: &str) -> Option<Value> {
    let parts = || {
        tasks
            .iter()
            .flat_map(|t| t.get("artifacts").and_then(Value::as_array).into_iter().flatten())
            .flat_map(|a| a.get("parts").and_then(Value::as_array).into_iter().flatten())
    };
    let of_type = |p: &&Value, kind: &str| p.pointer("/metadata/kagent.dev~1a2a~1part-type").and_then(Value::as_str) == Some(kind);
    let shown = parts().filter(|p| of_type(p, "function_response")).filter_map(|p| p.get("data")).any(|d| {
        let r = d.get("response");
        let text = match (r.and_then(|r| r.get("result")), r.and_then(|r| r.get("content"))) {
            (Some(Value::String(t)), _) => t.clone(),
            (Some(c @ Value::Array(_)), _) | (_, Some(c @ Value::Array(_))) => super::stream_json::content_text(c),
            _ => String::new(),
        };
        d.get("id").and_then(Value::as_str) == Some(call)
            && d.get("name").and_then(Value::as_str).is_some_and(crate::chart_view::is_show_chart)
            && text.trim() == "shown"
    });
    if !shown {
        return None;
    }
    parts()
        .filter(|p| of_type(p, "function_call"))
        .filter_map(|p| p.get("data"))
        .find(|d| {
            d.get("id").and_then(Value::as_str) == Some(call)
                && d.get("name").and_then(Value::as_str).is_some_and(crate::chart_view::is_show_chart)
                && d.get("response").is_none()
        })
        .and_then(|d| match d.get("args")? {
            Value::String(s) => serde_json::from_str(s).ok(),
            v => Some(v.clone()),
        })
}

/// The longest a chart reference's load may take, end to end per request.
const CHART_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// The most pages (of 100 turns) read from a child conversation to find a chart.
const CHART_LOAD_PAGES: usize = 10;

/// `agent`'s conversation `ctx`, the turns a chart reference is looked up in, loaded once for all
/// of its refs with the person's own sign-in (kagent shows a conversation only to its person):
/// each request at most [`CHART_LOAD_TIMEOUT`], at most [`CHART_LOAD_PAGES`] pages.
pub fn child_tasks(kagent_url: &str, agent: &str, ctx: &str) -> anyhow::Result<Vec<Value>> {
    if !is_context_id(ctx) {
        return Ok(Vec::new());
    }
    let config = SessionConfig { kagent_url: kagent_url.to_owned(), kagent_agent: agent.to_owned(), ..Default::default() };
    let target = target(&config)?;
    let token = bearer(agent)?;
    let http: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(CHART_LOAD_TIMEOUT))
        .build()
        .into();
    list_tasks(&http, &target, token.as_deref(), Proto::V1, ctx, CHART_LOAD_PAGES)
}

/// The arguments of `show_chart` call `call` in `agent`'s conversation `ctx` ([`child_tasks`],
/// [`find_chart_call`]). None when the conversation has no such call.
#[cfg(test)]
pub fn chart_args(kagent_url: &str, agent: &str, ctx: &str, call: &str) -> anyhow::Result<Option<Value>> {
    Ok(find_chart_call(&child_tasks(kagent_url, agent, ctx)?, call))
}

/// A task's state as kagent has it now (`GetTask`), or None when it can't be read.
fn task_state(target: &Target, token: Option<&str>, task_id: &str) -> Option<String> {
    let body = rpc("GetTask", json!({"id": task_id, "historyLength": 0}));
    let mut resp = post(&target.endpoint(Proto::V1), &body, false, token, Proto::V1).ok()?;
    let reply: Value = resp.body_mut().read_json().ok()?;
    if reply.pointer("/error/code").and_then(Value::as_i64) == Some(-32001) {
        return Some("TASK_NOT_FOUND".into());
    }
    reply.pointer("/result/status/state").and_then(Value::as_str).map(str::to_owned)
}

/// Turns A2A 1.0 tasks (one per turn) into session events, oldest turn first.
fn replay_tasks(mut tasks: Vec<Value>) -> Vec<SessionEvent> {
    let when = |t: &Value| t.pointer("/status/timestamp").and_then(Value::as_str).unwrap_or_default().to_owned();
    tasks.sort_by_key(when);
    let shared = Arc::new(Mutex::new(Shared { replaying: true, ..Shared::default() }));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let last = tasks.len().saturating_sub(1);
    for (n, task) in tasks.into_iter().enumerate() {
        if let Some(at) = task.pointer("/status/timestamp").and_then(Value::as_str).and_then(parse_rfc3339) {
            out.push(SessionEvent::At(at));
        }
        // An answered question: the agent's request, then the person's answer, both in history.
        // Shown as an answered card (plain text), never as the person's own (markdown) message.
        let mut asked: Option<hitl::Request> = None;
        for message in task.get("history").and_then(Value::as_array).into_iter().flatten() {
            if message.get("role").and_then(Value::as_str) != Some("ROLE_USER") {
                if let Some(request) = hitl::parse(Some(message)) {
                    asked = Some(request);
                }
                continue;
            }
            if let Some(response) = hitl::parse_response(message) {
                let request = asked.take().unwrap_or_else(|| hitl::Request::Unsupported(String::new()));
                let str_of = |k: &str| task.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
                let parked = Parked { task_id: str_of("id"), context_id: str_of("contextId"), request };
                let answer = hitl::summary(&parked, &response);
                out.push(SessionEvent::QuestionAnswered { parked, answer });
                continue;
            }
            let text: Vec<&str> = message
                .get("parts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect();
            if !text.is_empty() {
                // Botabot sends a catch-up ahead of the prompt; show only what the person typed.
                out.push(SessionEvent::UserPrompt(crate::catchup::strip(&text.join("\n")).to_owned()));
            }
        }
        let ids = json!({"taskId": task.get("id"), "contextId": task.get("contextId")});
        for artifact in task.get("artifacts").and_then(Value::as_array).into_iter().flatten() {
            let mut update = ids.clone();
            update["artifact"] = artifact.clone();
            out.extend(translate(&from_v1(&json!({"artifactUpdate": update})), &shared, &mut seen, true));
        }
        // Say how a turn ended when it didn't finish normally.
        let mut status = ids.clone();
        status["status"] = json!({"state": task.pointer("/status/state").cloned().unwrap_or(Value::Null)});
        // The last turn may still be parked on a question: its status message carries it, so the
        // card comes back after a restart.
        let state = task.pointer("/status/state").and_then(Value::as_str).unwrap_or_default();
        if n == last
            && matches!(state, "TASK_STATE_INPUT_REQUIRED" | "TASK_STATE_AUTH_REQUIRED")
            && let Some(message) = task.pointer("/status/message")
        {
            status["status"]["message"] = message.clone();
        }
        out.extend(translate(&from_v1(&json!({"statusUpdate": status})), &shared, &mut seen, true));
        // A turn that ended mid-handoff never got the answer that closes the card.
        seen.retain(|k| !k.starts_with(SUBAGENT_OPEN));
    }
    out.retain(|e| !matches!(e, SessionEvent::SessionId(_)));
    out
}

fn target(config: &SessionConfig) -> anyhow::Result<Target> {
    let base = config.kagent_url.trim().trim_end_matches('/');
    let base = if base.is_empty() { "http://127.0.0.1:8083" } else { base };
    let agent = config.kagent_agent.trim().trim_matches('/');
    let (ns, name) = match agent.split_once('/') {
        Some((ns, name)) => (ns, name),
        None if !agent.is_empty() => ("kagent", agent),
        None => return Err(anyhow!("set the kagent agent as namespace/name, e.g. kagent/k8s-agent")),
    };
    Ok(Target { base: base.to_owned(), ns: ns.to_owned(), name: name.to_owned() })
}

fn rpc(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": uuid::Uuid::new_v4().to_string(), "method": method, "params": params})
}

pub(crate) fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into()
}

/// Bearer token for this agent: an explicit env token, else Entra (if configured).
pub(crate) fn bearer(agent_ref: &str) -> anyhow::Result<Option<String>> {
    if let Ok(t) = std::env::var("BOTABOT_KAGENT_TOKEN")
        && !t.is_empty()
    {
        return Ok(Some(t));
    }
    let Some(cfg) = crate::auth::config() else { return Ok(None) };
    let Some(scope) = cfg.scope_for(agent_ref) else { return Ok(None) };
    crate::auth::access_token(&cfg, scope).map(Some)
}

pub(crate) fn with_auth<B>(req: ureq::RequestBuilder<B>, token: Option<&str>) -> ureq::RequestBuilder<B> {
    match token {
        Some(t) => req.header("Authorization", format!("Bearer {t}")),
        None => req,
    }
}

pub(crate) fn explain_status(status: ureq::http::StatusCode, body: &str) -> anyhow::Error {
    let body = body.trim();
    match status.as_u16() {
        401 => anyhow!("401 Unauthorized from the gateway: sign in with Entra (sidebar), or the token's issuer/audience doesn't match the gateway policy. {body}"),
        403 => anyhow!("403 Forbidden: you're signed in, but your account has no Botabot role (Botabot.User) for this kagent. Ask an admin to assign one. {body}"),
        _ => anyhow!("HTTP {status}: {body}"),
    }
}

/// Every A2A 1.0 request names the protocol version; without it kagent 1.x answers as 0.3. Every
/// request also asks for kagent's HITL extension, so a question or an approval the agent needs
/// arrives as a request the app can answer (0.3 names the header `X-A2A-Extensions`).
fn versioned<B>(req: ureq::RequestBuilder<B>, proto: Proto) -> ureq::RequestBuilder<B> {
    match proto {
        Proto::V1 => req.header("A2A-Version", "1.0").header("A2A-Extensions", hitl::EXTENSION),
        Proto::V0 => req.header("X-A2A-Extensions", hitl::EXTENSION),
    }
}

fn get_json(url: &str, token: Option<&str>, proto: Proto) -> anyhow::Result<Value> {
    let mut resp = versioned(with_auth(agent().get(url), token), proto).call()?;
    if !resp.status().is_success() {
        let status = resp.status();
        return Err(explain_status(status, &resp.into_body().read_to_string().unwrap_or_default()));
    }
    Ok(resp.body_mut().read_json()?)
}

fn post(
    url: &str,
    body: &Value,
    stream: bool,
    token: Option<&str>,
    proto: Proto,
) -> anyhow::Result<ureq::http::Response<ureq::Body>> {
    post_with(&agent(), url, body, stream, token, proto)
}

fn post_with(
    http: &ureq::Agent,
    url: &str,
    body: &Value,
    stream: bool,
    token: Option<&str>,
    proto: Proto,
) -> anyhow::Result<ureq::http::Response<ureq::Body>> {
    let accept = if stream { "text/event-stream" } else { "application/json" };
    let resp = versioned(with_auth(http.post(url), token), proto)
        .header("Accept", accept)
        .send_json(body)
        .with_context(|| format!("POST {url}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.into_body().read_to_string().unwrap_or_default();
        return Err(explain_status(status, &text));
    }
    Ok(resp)
}

fn stream_message(
    target: &Target,
    proto: Proto,
    message: Value,
    shared: &Arc<Mutex<Shared>>,
    ev_tx: &async_channel::Sender<SessionEvent>,
    token: Option<&str>,
) -> anyhow::Result<()> {
    let method = match proto {
        Proto::V0 => "message/stream",
        Proto::V1 => "SendStreamingMessage",
    };
    let body = rpc(method, json!({"message": message}));
    let resp = post(&target.endpoint(proto), &body, true, token, proto)?;
    let is_sse = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/event-stream"));

    let mut seen = HashSet::new();
    let mut handle = |envelope: Value| -> anyhow::Result<()> {
        if let Some(err) = envelope.get("error") {
            return Err(anyhow!("A2A error: {err}"));
        }
        if let Some(result) = envelope.get("result") {
            let result = match proto {
                Proto::V1 => from_v1(result),
                Proto::V0 => result.clone(),
            };
            for ev in translate(&result, shared, &mut seen, proto == Proto::V1) {
                let _ = ev_tx.send_blocking(ev);
            }
        }
        Ok(())
    };

    let reader = BufReader::new(resp.into_body().into_reader());
    if is_sse {
        let mut data = String::new();
        for line in reader.lines() {
            let line = line?;
            if let Some(rest) = line.strip_prefix("data:") {
                data.push_str(rest.trim_start());
            } else if line.is_empty() && !data.is_empty() {
                handle(serde_json::from_str(&std::mem::take(&mut data))?)?;
            }
        }
        if !data.is_empty() {
            handle(serde_json::from_str(&data)?)?;
        }
    } else {
        handle(serde_json::from_reader(reader)?)?;
    }
    Ok(())
}

/// Rewrites an A2A 1.0 `StreamResponse` (or `SendMessage` result) into the 0.3 shape:
/// `{task|message|statusUpdate|artifactUpdate}` becomes the inner object with a `kind`,
/// `ROLE_AGENT` becomes `agent`, `TASK_STATE_INPUT_REQUIRED` becomes `input-required`, and
/// each part gains the `kind` (`text`, `data`, `file`) that 1.0 leaves implicit.
fn from_v1(result: &Value) -> Value {
    let (kind, inner) = [("task", "task"), ("message", "message"), ("statusUpdate", "status-update"), ("artifactUpdate", "artifact-update")]
        .into_iter()
        .find_map(|(key, kind)| result.get(key).map(|v| (kind, v.clone())))
        .unwrap_or(("", result.clone()));
    let mut out = inner;
    fix_v1(&mut out);
    if !kind.is_empty() {
        out["kind"] = json!(kind);
    }
    out
}

fn fix_v1(v: &mut Value) {
    match v {
        Value::Object(map) => {
            if let Some(Value::String(role)) = map.get_mut("role")
                && let Some(r) = role.strip_prefix("ROLE_")
            {
                *role = r.to_lowercase();
            }
            if let Some(Value::String(state)) = map.get_mut("state")
                && let Some(st) = state.strip_prefix("TASK_STATE_")
            {
                *state = st.to_lowercase().replace('_', "-");
            }
            if let Some(Value::Array(parts)) = map.get_mut("parts") {
                for part in parts.iter_mut() {
                    if let Value::Object(p) = part
                        && !p.contains_key("kind")
                    {
                        let kind = if p.contains_key("text") {
                            "text"
                        } else if p.contains_key("data") {
                            "data"
                        } else {
                            "file"
                        };
                        p.insert("kind".into(), json!(kind));
                    }
                }
            }
            for value in map.values_mut() {
                fix_v1(value);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(fix_v1),
        _ => {}
    }
}

/// Translate one A2A result object (Task, Message, status or artifact update).
///
/// With `chunked` (A2A 1.0), artifact updates are pieces of the reply: their text is appended
/// as it arrives, and a final Task repeating an artifact already streamed is skipped.
fn translate(
    result: &Value,
    shared: &Arc<Mutex<Shared>>,
    seen: &mut HashSet<String>,
    chunked: bool,
) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    if let Some(ctx) = result.get("contextId").and_then(Value::as_str) {
        let mut s = shared.lock().unwrap();
        if s.context_id.as_deref() != Some(ctx) {
            s.context_id = Some(ctx.to_owned());
            out.push(SessionEvent::SessionId(ctx.to_owned()));
        }
    }
    let kind = result.get("kind").and_then(Value::as_str).unwrap_or_default();
    match kind {
        "task" => {
            if let Some(id) = result.get("id").and_then(Value::as_str) {
                shared.lock().unwrap().task_id = Some(id.to_owned());
            }
            push_status(result.get("status"), result.get("id"), result, shared, &mut out, seen);
            for artifact in result.get("artifacts").and_then(Value::as_array).into_iter().flatten() {
                let streamed = artifact
                    .get("artifactId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| seen.contains(&format!("artifact:{id}")));
                if !streamed {
                    push_parts(artifact.get("parts"), &mut out, seen);
                }
            }
        }
        "status-update" => {
            if let Some(id) = result.get("taskId").and_then(Value::as_str) {
                shared.lock().unwrap().task_id = Some(id.to_owned());
            }
            push_status(result.get("status"), result.get("taskId"), result, shared, &mut out, seen);
        }
        "artifact-update" if chunked => {
            if let Some(id) = result.pointer("/artifact/artifactId").and_then(Value::as_str) {
                seen.insert(format!("artifact:{id}"));
            }
            for part in result.pointer("/artifact/parts").and_then(Value::as_array).into_iter().flatten() {
                let thought = part.pointer("/metadata/kagent.dev~1a2a~1thought").and_then(Value::as_bool) == Some(true);
                match part.get("text").and_then(Value::as_str) {
                    Some(t) if !thought && !t.is_empty() => out.push(SessionEvent::AssistantChunk(t.to_owned())),
                    Some(_) => {}
                    None => push_parts(Some(&json!([part])), &mut out, seen),
                }
            }
        }
        "artifact-update" => push_parts(result.pointer("/artifact/parts"), &mut out, seen),
        "message" if result.get("role").and_then(Value::as_str) != Some("user") => {
            push_parts(result.get("parts"), &mut out, seen);
        }
        _ => {}
    }
    out
}

/// A task's status: its message's parts, and how the turn ended when that's not "completed". A
/// task parked on a request (`input-required`, `auth-required`) becomes a question card (or a
/// note saying it can't be answered here) and is remembered; any other state forgets it.
fn push_status(
    status: Option<&Value>,
    task_id: Option<&Value>,
    result: &Value,
    shared: &Mutex<Shared>,
    out: &mut Vec<SessionEvent>,
    seen: &mut HashSet<String>,
) {
    let Some(status) = status else { return };
    if let Some(msg) = status.get("message")
        && msg.get("role").and_then(Value::as_str) != Some("user")
    {
        push_parts(msg.get("parts"), out, seen);
    }
    let state = status.get("state").and_then(Value::as_str);
    let mut s = shared.lock().unwrap();
    if let Some(st) = state {
        s.last_state = Some(st.to_owned());
    }
    // An earlier turn of a restored conversation: only how it ended.
    if s.replaying && status.get("message").is_none() {
        if let Some(st @ ("input-required" | "auth-required" | "failed" | "rejected" | "canceled")) = state {
            out.push(SessionEvent::Notice(format!("task {st}")));
        }
        return;
    }
    match state {
        Some("input-required" | "auth-required") => {
            let task_id = task_id.and_then(Value::as_str).map(str::to_owned).or_else(|| s.task_id.clone());
            let context_id = result.get("contextId").and_then(Value::as_str).map(str::to_owned).or_else(|| s.context_id.clone());
            let (Some(task_id), Some(context_id)) = (task_id, context_id) else {
                out.push(SessionEvent::Notice(format!("task {}", state.unwrap_or_default())));
                return;
            };
            let request = hitl::parse(status.get("message")).unwrap_or_else(|| {
                hitl::Request::Unsupported("The agent is waiting for input it didn't describe, so Botabot can't show it.".into())
            });
            let parked = Parked { task_id, context_id, request };
            if seen.insert(format!("hitl:{}", parked.key())) {
                out.push(SessionEvent::Question(parked.clone()));
            }
            s.parked = Some(parked);
        }
        Some(st @ ("failed" | "rejected" | "canceled")) => {
            s.parked = None;
            out.push(SessionEvent::Notice(format!("task {st}")));
        }
        Some(_) => s.parked = None,
        None => {}
    }
}

/// Marks, in a stream's `seen` set, a subagent handoff that hasn't answered yet.
const SUBAGENT_OPEN: &str = "subagent-open:";

/// The subagent's own report from Claude Code's hand-back text: the fixed preamble (up to "The
/// report follows:"), the two-space indent of each line, and the `agentId:` / `<usage>` trailer
/// removed. Text in any other shape is returned as it is.
fn handback_report(text: &str) -> String {
    let Some((_, report)) = text.split_once("The report follows:\n") else { return text.to_owned() };
    let mut lines: Vec<&str> = report.lines().collect();
    if let Some(end) = lines.iter().position(|l| l.starts_with("agentId:")) {
        lines.truncate(end);
    }
    lines.iter().map(|l| l.strip_prefix("  ").unwrap_or(l)).collect::<Vec<_>>().join("\n").trim().to_owned()
}

fn push_parts(parts: Option<&Value>, out: &mut Vec<SessionEvent>, seen: &mut HashSet<String>) {
    for part in parts.and_then(Value::as_array).into_iter().flatten() {
        // Streams repeat content (status updates, then the final artifact); show it once.
        if !seen.insert(part.to_string()) {
            continue;
        }
        match part.get("kind").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = part.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty())
                    && seen.insert(format!("text:{t}"))
                {
                    out.push(SessionEvent::AssistantText(t.to_owned()));
                }
            }
            Some("data") => {
                let data = part.get("data").cloned().unwrap_or(Value::Null);
                // kagent (ADK) encodes tool calls as data parts.
                if let Some(name) = data.get("name").and_then(Value::as_str) {
                    if name == ASK_TOOL {
                        continue;
                    }
                    let id = data.get("id").and_then(Value::as_str).unwrap_or(name).to_owned();
                    // A handoff to a subagent (Claude Code's `Agent` tool) is one card. kagent
                    // streams the subagent's own tool calls between the handoff and its answer
                    // with nothing marking them as the subagent's, so they're folded by position.
                    let open_key = format!("{SUBAGENT_OPEN}{id}");
                    if name == "Agent" {
                        if data.get("response").is_some() {
                            seen.remove(&open_key);
                        } else {
                            seen.insert(open_key);
                        }
                    } else if seen.iter().any(|k| k.starts_with(SUBAGENT_OPEN)) {
                        continue;
                    }
                    if let Some(response) = data.get("response") {
                        let text = match response {
                            Value::String(s) => s.clone(),
                            // ADK wraps plain results as {"result": "..."}; MCP tools as {"content": [...]}.
                            // Claude Code's subagent answers come as {"result": [content blocks]}.
                            other => match (other.get("result"), other.get("content")) {
                                (Some(Value::String(r)), _) => r.clone(),
                                (Some(content @ Value::Array(_)), _) | (_, Some(content @ Value::Array(_))) => {
                                    super::stream_json::content_text(content)
                                }
                                _ => serde_json::to_string_pretty(other).unwrap_or_default(),
                            },
                        };
                        let is_error = response.get("isError").and_then(Value::as_bool).unwrap_or(false);
                        let text = if name == "Agent" { handback_report(&text) } else { text };
                        out.push(SessionEvent::ToolResult { id, is_error, text });
                    } else {
                        out.push(SessionEvent::ToolUse {
                            id,
                            name: name.to_owned(),
                            input: data.get("args").cloned().unwrap_or(Value::Null),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A removed agent's conversations (kagent/coder's, after the rename to kagent/forge) are
    /// read as kagent 1.x: its card is gone, but kagent still serves the turns. Anything else that
    /// went wrong is still an error.
    #[test]
    fn a_removed_agents_history_is_read_as_1x() {
        let gone = |name: &str| Target { base: "http://k".into(), ns: "kagent".into(), name: name.into() };
        assert_eq!(history_proto(Err(no_agent(&gone("coder")))).unwrap(), Proto::V1);
        assert_eq!(history_proto(Ok(Proto::V0)).unwrap(), Proto::V0);
        assert!(history_proto(Err(anyhow!("HTTP 500: boom"))).is_err());
    }

    #[test]
    fn endpoint_shapes() {
        let mut c = SessionConfig { kagent_agent: "kagent/k8s-agent".into(), ..Default::default() };
        let t = target(&c).unwrap();
        assert_eq!(t.endpoint(Proto::V0), "http://127.0.0.1:8083/api/a2a/kagent/k8s-agent/");
        assert_eq!(t.card_url(Proto::V0), "http://127.0.0.1:8083/api/a2a/kagent/k8s-agent/.well-known/agent.json");
        assert_eq!(t.endpoint(Proto::V1), "http://127.0.0.1:8083/agents/kagent/k8s-agent");
        assert_eq!(t.card_url(Proto::V1), "http://127.0.0.1:8083/agents/kagent/k8s-agent/.well-known/agent-card.json");
        c.kagent_url = "https://kagent.example.com/".into();
        c.kagent_agent = "helm-agent".into();
        assert_eq!(target(&c).unwrap().endpoint(Proto::V0), "https://kagent.example.com/api/a2a/kagent/helm-agent/");
    }

    /// Two turns as kagent 1.0.1's ListTasks returns them (newest first): the prompts come
    /// back, replies join their chunks, tool calls pair with their results, and a failed turn
    /// says so.
    #[test]
    fn replays_tasks_in_order() {
        let tasks: Vec<Value> = serde_json::from_str(r#"[
          {"id":"t2","contextId":"c","status":{"state":"TASK_STATE_FAILED","timestamp":"2026-12-08T19:40:00Z"},
           "history":[{"role":"ROLE_USER","parts":[{"text":"second"}]}],"artifacts":[]},
          {"id":"t1","contextId":"c","status":{"state":"TASK_STATE_COMPLETED","timestamp":"2026-12-08T19:35:00Z"},
           "history":[{"role":"ROLE_USER","parts":[{"text":"first"}]}],
           "artifacts":[
             {"artifactId":"a1","parts":[{"data":{"id":"f1","name":"Bash","args":{"command":"ls"}},
               "metadata":{"kagent.dev/a2a/part-type":"function_call"}}]},
             {"artifactId":"a2","parts":[{"data":{"id":"f1","name":"Bash","response":{"result":"fizzbuzz.py"}},
               "metadata":{"kagent.dev/a2a/part-type":"function_response"}}]},
             {"artifactId":"a3","parts":[{"text":"Found "}]},
             {"artifactId":"a3","parts":[{"text":"it."}]}
           ]}
        ]"#).unwrap();
        let entries = crate::history::entries_from_events(replay_tasks(tasks), 100);
        use crate::session::Entry;
        assert!(matches!(&entries[0], Entry::User(t) if t == "first"));
        assert!(matches!(&entries[1], Entry::Tool { name, result: Some((false, r)), .. } if name == "Running a command" && r == "fizzbuzz.py"));
        assert!(matches!(&entries[2], Entry::Assistant(t) if t == "Found it."));
        assert!(matches!(&entries[3], Entry::User(t) if t == "second"));
        assert!(matches!(&entries[4], Entry::Notice(t) if t == "task failed"));
        assert_eq!(entries.len(), 5);
    }

    /// A `show_chart` call, live (streamed) and replayed from history, becomes a chart step;
    /// one whose arguments kagent kept cut off becomes the fallback.
    #[test]
    fn show_chart_steps_live_and_from_history() {
        use crate::chart_view::ChartStep;
        use crate::session::Entry;
        let chart = r#"{"type":"line","title":"MDY vs SPY","subtitle":"rebased to 100 on 1 Oct","x":{"kind":"date"},
            "series":[{"name":"MDY","points":[["2026-10-01",100],["2026-10-02",100.8]]},{"name":"SPY","points":[["2026-10-01",100],["2026-10-02",100.4]]}]}"#;
        let chart_of = |e: &Entry| match e {
            Entry::Tool { name, step, .. } => (name.clone(), step.chart.as_ref().map(|c| (*c.0).clone())),
            other => panic!("not a step: {:?}", std::mem::discriminant(other)),
        };

        // Live: the stream's function_call part.
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut seen = HashSet::new();
        let raw = format!(r#"{{"statusUpdate":{{"taskId":"t1","contextId":"c1","status":{{"state":"TASK_STATE_WORKING",
            "message":{{"role":"ROLE_AGENT","parts":[{{"data":{{"id":"f1","name":"charts_show_chart","args":{chart}}},
              "metadata":{{"kagent.dev/a2a/part-type":"function_call"}}}}]}}}}}}}}"#);
        let evs = translate(&from_v1(&serde_json::from_str(&raw).unwrap()), &shared, &mut seen, true);
        let entries = crate::history::entries_from_events(evs, 100);
        let (name, step) = chart_of(entries.iter().find(|e| matches!(e, Entry::Tool { .. })).unwrap());
        assert_eq!(name, "Showing a chart");
        let Some(ChartStep::Drawn(d)) = step else { panic!("{step:?}") };
        assert_eq!(d.subtitle.as_deref(), Some("rebased to 100 on 1 Oct"));
        assert_eq!(d.series, ["MDY", "SPY"]);

        // Live, as the lab sends it: the call as an artifact part (artifactUpdate), and again
        // in the final Task's artifacts (shown once).
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut seen = HashSet::new();
        let part = format!(r#"{{"data":{{"args":{chart},"id":"f9","name":"mcp__charts__show_chart"}},"metadata":{{"kagent.dev/a2a/part-type":"function_call"}}}}"#);
        let update = format!(r#"{{"artifactUpdate":{{"taskId":"t9","contextId":"c9","artifact":{{"artifactId":"a9","parts":[{part}]}}}}}}"#);
        let mut evs = translate(&from_v1(&serde_json::from_str(&update).unwrap()), &shared, &mut seen, true);
        let task = format!(r#"{{"task":{{"id":"t9","contextId":"c9","status":{{"state":"TASK_STATE_COMPLETED"}},"artifacts":[{{"artifactId":"a9","parts":[{part}]}}]}}}}"#);
        evs.extend(translate(&from_v1(&serde_json::from_str(&task).unwrap()), &shared, &mut seen, true));
        let entries = crate::history::entries_from_events(evs, 100);
        let steps: Vec<&Entry> = entries.iter().filter(|e| matches!(e, Entry::Tool { .. })).collect();
        assert_eq!(steps.len(), 1);
        let (name, step) = chart_of(steps[0]);
        assert_eq!(name, "Showing a chart");
        assert!(matches!(step, Some(ChartStep::Drawn(_))), "{step:?}");

        // History: the call and its result as artifacts; a second call kagent kept cut off.
        let cut = &chart[..chart.len() / 2];
        let tasks: Vec<Value> = vec![json!({"id":"t1","contextId":"c","status":{"state":"TASK_STATE_COMPLETED","timestamp":"2026-12-15T10:00:00Z"},
            "history":[{"role":"ROLE_USER","parts":[{"text":"chart it"}]}],
            "artifacts":[
              {"artifactId":"a1","parts":[{"data":{"id":"f1","name":"mcp__charts__show_chart","args":serde_json::from_str::<Value>(chart).unwrap()},
                "metadata":{"kagent.dev/a2a/part-type":"function_call"}}]},
              {"artifactId":"a2","parts":[{"data":{"id":"f1","name":"mcp__charts__show_chart","response":{"content":[{"type":"text","text":"shown"}]}},
                "metadata":{"kagent.dev/a2a/part-type":"function_response"}}]},
              {"artifactId":"a3","parts":[{"data":{"id":"f2","name":"mcp__charts__show_chart","args":cut},
                "metadata":{"kagent.dev/a2a/part-type":"function_call"}}]}
            ]})];
        let entries = crate::history::entries_from_events(replay_tasks(tasks), 100);
        let steps: Vec<&Entry> = entries.iter().filter(|e| matches!(e, Entry::Tool { .. })).collect();
        assert_eq!(steps.len(), 2);
        assert!(matches!(steps[0], Entry::Tool { result: Some((false, r)), .. } if r == "shown"));
        let (name, step) = chart_of(steps[0]);
        assert_eq!(name, "Showing a chart");
        assert!(matches!(step, Some(ChartStep::Drawn(_))), "{step:?}");
        let (_, step) = chart_of(steps[1]);
        assert!(matches!(step, Some(ChartStep::Fallback(_))), "{step:?}");
    }

    /// A referenced chart is found in the child's stored turns by its call id: a `show_chart`
    /// call (not its result, not another tool with that id), its arguments as kagent kept them.
    #[test]
    fn finds_a_chart_call_by_id() {
        let chart = json!({"type": "line", "title": "T", "x": {"kind": "number"}, "series": [{"name": "a", "points": [[1, 2]]}]});
        let part = |data: Value, kind: &str| json!({"parts": [{"data": data, "metadata": {"kagent.dev/a2a/part-type": kind}}]});
        let result = |id: &str, name: &str, text: &str| {
            part(json!({"id": id, "name": name, "response": {"result": [{"type": "text", "text": text}]}}), "function_response")
        };
        let tasks = vec![
            json!({"id": "t1", "contextId": "c", "artifacts": [
                part(json!({"id": "toolu_1", "name": "mcp__polygon__polygon_daily_bars", "args": {"ticker": "SPY"}}), "function_call"),
                result("toolu_1", "mcp__polygon__polygon_daily_bars", "shown"),
                result("toolu_2", "mcp__charts__show_chart", "shown"),
            ]}),
            json!({"id": "t2", "contextId": "c", "artifacts": [
                part(json!({"id": "toolu_2", "name": "mcp__charts__show_chart", "args": chart}), "function_call"),
                part(json!({"id": "toolu_3", "name": "mcp__charts__show_chart", "args": chart.to_string()}), "function_call"),
                result("toolu_3", "mcp__charts__show_chart", "shown"),
                part(json!({"id": "toolu_4", "name": "mcp__charts__show_chart", "args": chart}), "text"),
                result("toolu_4", "mcp__charts__show_chart", "shown"),
                part(json!({"id": "toolu_5", "name": "mcp__charts__show_chart", "args": chart}), "function_call"),
                part(json!({"id": "toolu_6", "name": "mcp__charts__show_chart", "args": chart}), "function_call"),
                result("toolu_6", "mcp__charts__show_chart", "invalid: title: empty"),
            ]}),
        ];
        assert_eq!(find_chart_call(&tasks, "toolu_2"), Some(chart.clone()));
        assert_eq!(find_chart_call(&tasks, "toolu_3"), Some(chart.clone()), "arguments kept as text are read");
        assert_eq!(find_chart_call(&tasks, "toolu_1"), None, "not a show_chart call");
        assert_eq!(find_chart_call(&tasks, "toolu_4"), None, "not a function_call part");
        assert_eq!(find_chart_call(&tasks, "toolu_5"), None, "no result: never shown");
        assert_eq!(find_chart_call(&tasks, "toolu_6"), None, "refused, not shown");
        assert_eq!(find_chart_call(&tasks, "toolu_9"), None);
    }

    /// Against the lab (`BOTABOT_LIVE_KAGENT=... BOTABOT_LIVE_CONTEXT=<assistant conversation>
    /// cargo test --features runtime-shaders -- --ignored live_chart_ref --nocapture`): the
    /// assistant conversation's chart references, resolved as the app does (its Forge children
    /// only, the person's sign-in), one line each for scripts (lab/isolation.sh):
    /// `CHARTREF <conversation> <call> drawn|fallback|unloadable ...`, and the same ref under a
    /// conversation id that isn't a child: `CHARTREF-NONCHILD <result>`.
    #[test]
    #[ignore]
    fn live_chart_ref() {
        use crate::chart_view::{ChartStep, Plot, resolve};
        use crate::session::{Entry, offered_charts};
        let url = std::env::var("BOTABOT_LIVE_KAGENT").expect("BOTABOT_LIVE_KAGENT");
        let context = std::env::var("BOTABOT_LIVE_CONTEXT").expect("BOTABOT_LIVE_CONTEXT");
        let config = SessionConfig {
            kagent_url: url.clone(),
            kagent_agent: "kagent/assistant".into(),
            resume: Some(context),
            ..Default::default()
        };
        let entries = crate::history::entries_from_events(load_history(&config).unwrap(), 400);
        // As the app does: only the refs delegate-mcp offered, from that handoff's child.
        let offered = offered_charts(&entries);
        let children: Vec<(String, String)> = offered.iter().map(|(c, a, _)| (c.clone(), a.clone())).collect();
        println!("OFFERED {}", offered.iter().map(|(c, _, k)| format!("{c}/{k}")).collect::<Vec<_>>().join(","));
        println!("CHILDREN {}", children.iter().map(|(c, a)| format!("{a}={c}")).collect::<Vec<_>>().join(","));
        let describe = |step: &ChartStep| match step {
            ChartStep::Drawn(d) => {
                let rows = match &d.plot {
                    Plot::Lines { rows, .. } => rows.len(),
                    _ => 0,
                };
                format!("drawn series={} rows={rows} title={:?} subtitle={:?}", d.series.len(), d.title, d.subtitle)
            }
            ChartStep::Fallback(f) => format!("fallback {:?}", f.reasons),
            other => format!("{other:?}").to_lowercase(),
        };
        for e in &entries {
            let Entry::Tool { step, .. } = e else { continue };
            let Some(ChartStep::Loading(r)) = step.chart.as_deref() else { continue };
            let step = if offered.iter().any(|(c, _, k)| *c == r.conversation && *k == r.call) {
                resolve(r, &children, |agent| chart_args(&url, agent, &r.conversation, &r.call))
            } else {
                ChartStep::Unloadable
            };
            println!("CHARTREF {} {} {}", r.conversation, r.call, describe(&step));
            let mut other = r.clone();
            other.conversation = format!("{}x", r.conversation.trim_end_matches('x'));
            let step = resolve(&other, &children, |agent| chart_args(&url, agent, &other.conversation, &other.call));
            println!("CHARTREF-NONCHILD {}", describe(&step));
        }
    }

    /// Against the lab (`BOTABOT_LIVE_KAGENT=http://host:8083 cargo test --features runtime-shaders
    /// -- --ignored live_show_chart --nocapture`): loads the assistant conversation with a
    /// `show_chart` call (`BOTABOT_LIVE_CONTEXT`, or the newest that has one) and builds its chart.
    #[test]
    #[ignore]
    fn live_show_chart() {
        let url = std::env::var("BOTABOT_LIVE_KAGENT").expect("BOTABOT_LIVE_KAGENT");
        let agent = std::env::var("BOTABOT_LIVE_AGENT").unwrap_or_else(|_| "kagent/assistant".into());
        let contexts = match std::env::var("BOTABOT_LIVE_CONTEXT") {
            Ok(c) => vec![c],
            Err(_) => list_sessions(&url, &agent).unwrap().into_iter().take(30).map(|s| s.id).collect(),
        };
        for context in contexts {
            let config = SessionConfig { kagent_url: url.clone(), kagent_agent: agent.clone(), resume: Some(context.clone()), ..Default::default() };
            let Ok(events) = load_history(&config) else { continue };
            let charts: Vec<_> = events
                .into_iter()
                .filter_map(|e| match e {
                    SessionEvent::ToolUse { name, input, .. } if crate::chart_view::is_show_chart(&name) => Some(crate::chart_view::model(&input)),
                    _ => None,
                })
                .collect();
            if charts.is_empty() {
                continue;
            }
            println!("context {context}: {} show_chart call(s)", charts.len());
            for c in &charts {
                match c {
                    crate::chart_view::ChartStep::Drawn(d) => println!("  drawn {:?} · {} series · {:?}", d.title, d.series.len(), d.subtitle),
                    crate::chart_view::ChartStep::Fallback(f) => println!("  fallback {:?}: {:?}", f.title, f.reasons),
                    other => println!("  {other:?}"),
                }
            }
            assert!(charts.iter().any(|c| matches!(c, crate::chart_view::ChartStep::Drawn(_))));
            return;
        }
        panic!("no conversation of {agent} has a show_chart call");
    }

    /// A turn that ended during a handoff leaves the coding agent's card open; the next turn's
    /// tool calls are still shown. A prompt sent with a catch-up shows as what the person typed.
    #[test]
    fn replay_closes_an_unanswered_handoff_and_hides_catch_up() {
        let tasks: Vec<Value> = serde_json::from_str(r#"[
          {"id":"t1","contextId":"c","status":{"state":"TASK_STATE_CANCELED","timestamp":"2026-12-08T19:35:00Z"},
           "history":[{"role":"ROLE_USER","parts":[{"text":"Earlier in this conversation:\n\nYou: hi\n\n---\n\nbuild it"}]}],
           "artifacts":[
             {"artifactId":"a1","parts":[{"data":{"id":"h1","name":"Agent","args":{"subagent_type":"coder","description":"Build"}},
               "metadata":{"kagent.dev/a2a/part-type":"function_call"}}]}
           ]},
          {"id":"t2","contextId":"c","status":{"state":"TASK_STATE_COMPLETED","timestamp":"2026-12-08T19:40:00Z"},
           "history":[{"role":"ROLE_USER","parts":[{"text":"again"}]}],
           "artifacts":[
             {"artifactId":"b1","parts":[{"data":{"id":"f2","name":"Bash","args":{"command":"ls"}},
               "metadata":{"kagent.dev/a2a/part-type":"function_call"}}]}
           ]}
        ]"#).unwrap();
        let entries = crate::history::entries_from_events(replay_tasks(tasks), 100);
        use crate::session::Entry;
        assert!(matches!(&entries[0], Entry::User(t) if t == "build it"));
        assert!(entries.iter().any(|e| matches!(e, Entry::Tool { name, .. } if name == "Running a command")));
    }

    /// Against a real kagent: `BOTABOT_LIVE_KAGENT=http://host:8083
    /// BOTABOT_LIVE_AGENT=ns/name BOTABOT_LIVE_CONTEXT=<session id> cargo test -- --ignored live_history`
    #[test]
    #[ignore]
    fn live_history() {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let config = SessionConfig {
            kagent_url: var("BOTABOT_LIVE_KAGENT"),
            kagent_agent: var("BOTABOT_LIVE_AGENT"),
            resume: Some(var("BOTABOT_LIVE_CONTEXT")),
            ..Default::default()
        };
        let entries = crate::history::entries_from_events(load_history(&config).unwrap(), 400);
        use crate::session::Entry;
        for e in &entries {
            let line = match e {
                Entry::User(t) => format!("User: {t}"),
                Entry::Assistant(t) => format!("Assistant: {t}"),
                Entry::Tool { name, result, .. } => format!("Tool: {name} (result: {})", result.is_some()),
                Entry::Notice(t) => format!("Notice: {t}"),
                _ => "Other".into(),
            };
            println!("{}", line.replace('\n', " "));
        }
        assert!(!entries.is_empty());
    }

    /// The whole loop as the signed-in person: a real turn, then the session in their list,
    /// then its transcript restored.
    /// `BOTABOT_LIVE_KAGENT=http://host:8083 BOTABOT_LIVE_AGENT=ns/name cargo test -- --ignored live_roundtrip`
    #[test]
    #[ignore]
    fn live_roundtrip() {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let (url, agent_ref) = (var("BOTABOT_LIVE_KAGENT"), var("BOTABOT_LIVE_AGENT"));
        let (ns, name) = agent_ref.split_once('/').unwrap();
        let target = Target { base: base_url(&url).to_owned(), ns: ns.into(), name: name.into() };
        let token = bearer(&agent_ref).unwrap();
        let body = rpc("SendMessage", json!({
            "message": {"role": "ROLE_USER", "messageId": uuid::Uuid::new_v4().to_string(),
                        "parts": [{"text": "Round-trip check from Botabot: reply with just the word ready."}]},
            "configuration": {"blocking": true}}));
        let mut resp = post(&target.endpoint(Proto::V1), &body, false, token.as_deref(), Proto::V1).unwrap();
        let reply: Value = resp.body_mut().read_json().unwrap();
        let context = reply.pointer("/result/task/contextId").and_then(Value::as_str)
            .unwrap_or_else(|| panic!("no task in reply: {reply}")).to_owned();
        println!("TURN session {context}, state {}", reply.pointer("/result/task/status/state").unwrap_or(&Value::Null));

        let listed = list_sessions(&url, &agent_ref).unwrap();
        let mine = listed.iter().find(|s| s.id == context).expect("the new session is in my list");
        println!("LISTED {} sessions; this one: {:?}, {} turns", listed.len(), mine.title, mine.turns);

        let config = SessionConfig { kagent_url: url, kagent_agent: agent_ref, resume: Some(context), ..Default::default() };
        let entries = crate::history::entries_from_events(load_history(&config).unwrap(), 400);
        use crate::session::Entry;
        let users = entries.iter().filter(|e| matches!(e, Entry::User(_))).count();
        let replies: Vec<&String> = entries.iter().filter_map(|e| if let Entry::Assistant(t) = e { Some(t) } else { None }).collect();
        println!("RESTORED {} entries: {users} prompt(s), reply {:?}", entries.len(), replies.last());
        assert_eq!(users, 1);
        assert!(!replies.is_empty());
    }

    /// Sends one prompt as the signed-in person in a new session (or, with
    /// `BOTABOT_LIVE_CONTEXT=<session id>`, in that one) and prints the reply.
    /// `BOTABOT_LIVE_KAGENT=… BOTABOT_LIVE_AGENT=ns/name BOTABOT_LIVE_PROMPT='…' cargo test -- --ignored live_prompt --nocapture`
    #[test]
    #[ignore]
    fn live_prompt() {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let (url, agent_ref, prompt) = (var("BOTABOT_LIVE_KAGENT"), var("BOTABOT_LIVE_AGENT"), var("BOTABOT_LIVE_PROMPT"));
        let (ns, name) = agent_ref.split_once('/').unwrap();
        let target = Target { base: base_url(&url).to_owned(), ns: ns.into(), name: name.into() };
        let token = bearer(&agent_ref).unwrap();
        let mut message = json!({"role": "ROLE_USER", "messageId": uuid::Uuid::new_v4().to_string(), "parts": [{"text": prompt}]});
        if let Ok(ctx) = std::env::var("BOTABOT_LIVE_CONTEXT") {
            message["contextId"] = json!(ctx);
        }
        let body = rpc("SendMessage", json!({"message": message, "configuration": {"blocking": true}}));
        let mut resp = post(&target.endpoint(Proto::V1), &body, false, token.as_deref(), Proto::V1).unwrap();
        let reply: Value = resp.body_mut().read_json().unwrap();
        let task = reply.pointer("/result/task").cloned().unwrap_or(reply);
        println!("SESSION {}", task.pointer("/contextId").and_then(Value::as_str).unwrap_or("?"));
        let mut all = String::new();
        for a in task.get("artifacts").and_then(Value::as_array).into_iter().flatten() {
            for p in a.get("parts").and_then(Value::as_array).into_iter().flatten() {
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    println!("REPLY {t}");
                    all.push_str(t);
                }
            }
        }
        // Every step, as kagent recorded it (not as the model retells it), one line each, for
        // scripts (lab/isolation.sh): TOOLCALL <name> <args JSON>, TOOLRESULT <name> <text>.
        for part in task_steps(&task) {
            println!("{part}");
        }
        // The whole reply in one piece, for scripts (lab/isolation.sh).
        println!("REPLY-BEGIN\n{all}\nREPLY-END");
    }

    /// A finished task's tool steps from its history and artifacts, one line each.
    fn task_steps(task: &Value) -> Vec<String> {
        let mut parts: Vec<&Value> = Vec::new();
        for m in task.get("history").and_then(Value::as_array).into_iter().flatten() {
            parts.extend(m.get("parts").and_then(Value::as_array).into_iter().flatten());
        }
        for a in task.get("artifacts").and_then(Value::as_array).into_iter().flatten() {
            parts.extend(a.get("parts").and_then(Value::as_array).into_iter().flatten());
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for p in parts {
            let Some(name) = p.pointer("/data/name").and_then(Value::as_str) else { continue };
            let line = match p.pointer("/data/response") {
                Some(r) => {
                    let text = match (r.get("result"), r.get("content")) {
                        (Some(Value::String(t)), _) => t.clone(),
                        (Some(c @ Value::Array(_)), _) | (_, Some(c @ Value::Array(_))) => super::super::stream_json::content_text(c),
                        _ => r.to_string(),
                    };
                    format!("TOOLRESULT {name} {}", text.replace(['\n', '\r'], " "))
                }
                None => format!("TOOLCALL {name} {}", p.pointer("/data/args").cloned().unwrap_or(Value::Null)),
            };
            if seen.insert(line.clone()) {
                out.push(line);
            }
        }
        out
    }

    #[test]
    fn task_steps_lists_calls_and_results() {
        let task = json!({"history": [{"parts": [{"data": {"id": "1", "name": "delegate__ask_agent", "args": {"agent": "kagent/forge"}}}]}],
            "artifacts": [{"parts": [{"text": "hi"}, {"data": {"id": "1", "name": "delegate__ask_agent", "response": {"content": [{"type": "text", "text": "{\"a\":1}\nx"}]}}},
                {"data": {"id": "1", "name": "delegate__ask_agent", "args": {"agent": "kagent/forge"}}}]}]});
        assert_eq!(task_steps(&task), vec![
            r#"TOOLCALL delegate__ask_agent {"agent":"kagent/forge"}"#.to_owned(),
            r#"TOOLRESULT delegate__ask_agent {"a":1} x"#.to_owned(),
        ]);
    }

    /// The assistant hands a coding task to Forge (ask_agent) and reports the result.
    /// `BOTABOT_LIVE_KAGENT=http://host:8083 BOTABOT_LIVE_AGENT=kagent/assistant cargo test -- --ignored live_assistant_hands_off --nocapture`
    #[test]
    #[ignore]
    fn live_assistant_hands_off() {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let (url, agent_ref) = (var("BOTABOT_LIVE_KAGENT"), var("BOTABOT_LIVE_AGENT"));
        let (ns, name) = agent_ref.split_once('/').unwrap();
        let target = Target { base: base_url(&url).to_owned(), ns: ns.into(), name: name.into() };
        let token = bearer(&agent_ref).unwrap();
        let prompt = "Have the coding agent write and run a Python one-liner that prints 6*7, then tell me the answer.";
        let body = rpc("SendMessage", json!({
            "message": {"role": "ROLE_USER", "messageId": uuid::Uuid::new_v4().to_string(), "parts": [{"text": prompt}]},
            "configuration": {"blocking": true}}));
        let mut resp = post(&target.endpoint(Proto::V1), &body, false, token.as_deref(), Proto::V1).unwrap();
        let reply: Value = resp.body_mut().read_json().unwrap();
        let task = reply.pointer("/result/task").cloned().unwrap_or(reply);
        let mut handed_off = false;
        let mut text = String::new();
        for a in task.get("artifacts").and_then(Value::as_array).into_iter().flatten() {
            for p in a.get("parts").and_then(Value::as_array).into_iter().flatten() {
                if p.pointer("/data/name").and_then(Value::as_str).is_some_and(|n| n.ends_with("ask_agent"))
                    && p.pointer("/data/args/agent").and_then(Value::as_str) == Some("kagent/forge")
                {
                    handed_off = true;
                }
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    text.push_str(t);
                }
            }
        }
        println!("REPLY {text}");
        assert!(handed_off, "the assistant didn't ask kagent/forge");
        assert!(text.contains("42"), "reply without the answer: {text}");
    }

    /// The question loop against a real kagent, through the app's own code: a new session asked
    /// to use AskUserQuestion parks on a question card (no raw step), a typed message is refused
    /// here, the answer (the first choice of each question) resumes the turn to completion, and
    /// nothing is left parked (any failure cancels the task).
    /// `BOTABOT_LIVE_KAGENT=http://host:8083 BOTABOT_LIVE_AGENT=kagent/assistant cargo test -- --ignored live_question_roundtrip --nocapture`
    #[test]
    #[ignore]
    fn live_question_roundtrip() {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        let (url, agent_ref) = (var("BOTABOT_LIVE_KAGENT"), var("BOTABOT_LIVE_AGENT"));
        let (ns, name) = agent_ref.split_once('/').unwrap();
        let target = Target { base: base_url(&url).to_owned(), ns: ns.into(), name: name.into() };
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = async_channel::unbounded();
        let drain = |rx: &async_channel::Receiver<SessionEvent>| -> Vec<SessionEvent> { std::iter::from_fn(|| rx.try_recv().ok()).collect() };
        let prompt = "This is a test of the question tool. Call AskUserQuestion now, before anything else, with exactly one \
            single-choice question, \"Which colour should the test use?\", with the options Red, Green and Blue. After I answer, \
            reply with one short sentence naming the colour I picked.";
        let _ = run_turn(&target, &agent_ref, &shared, &tx, |proto, shared| prompt_message(proto, prompt, shared));
        let events = drain(&rx);
        let parked = events.iter().find_map(|e| if let SessionEvent::Question(p) = e { Some(p.clone()) } else { None });
        // Leaves nothing parked, then fails.
        let cleanup = |why: &str, events: &[SessionEvent]| -> String {
            let task = shared.lock().unwrap().task_id.clone();
            if let Some(task) = task {
                let _ = cancel_task(&target, Proto::V1, &task, bearer(&agent_ref).unwrap().as_deref());
            }
            format!("{why}: {events:?}")
        };
        let Some(parked) = parked else { panic!("{}", cleanup("no question", &events)) };
        println!("PARKED task {} context {} request {:?}", parked.task_id, parked.context_id, parked.request);
        if events.iter().any(|e| matches!(e, SessionEvent::ToolUse { name, .. } if name == ASK_TOOL)) {
            panic!("{}", cleanup("the raw AskUserQuestion step was shown", &events));
        }
        if shared.lock().unwrap().task_id.as_deref() != Some(parked.task_id.as_str()) {
            panic!("{}", cleanup("the parked task wasn't kept", &events));
        }
        if prompt_message(Proto::V1, "Green", &shared).is_ok() {
            panic!("{}", cleanup("a typed message wasn't refused", &events));
        }
        let hitl::Request::Ask { id, questions } = &parked.request else { panic!("{}", cleanup("not an ask", &events)) };
        let answers: Vec<Vec<String>> = questions.iter().map(|q| vec![q.choices.first().map_or("Green".into(), |c| c.value.clone())]).collect();
        println!("ANSWER {answers:?}");
        let response = hitl::Response::Ask { id: id.clone(), answers };
        let _ = run_turn(&target, &agent_ref, &shared, &tx, |proto, shared| answer_message(proto, &parked, &response, shared));
        let events = drain(&rx);
        let state = answered_state(&shared.lock().unwrap(), &parked.key());
        let text: String = events.iter().filter_map(|e| match e { SessionEvent::AssistantChunk(t) | SessionEvent::AssistantText(t) => Some(t.as_str()), _ => None }).collect();
        println!("RESUMED state {state:?}, last task state {:?}, reply {text:?}", shared.lock().unwrap().last_state);
        if state != QuestionState::Answered || shared.lock().unwrap().last_state.as_deref() != Some("completed") {
            panic!("{}", cleanup("the answer didn't complete the turn", &events));
        }
        assert_eq!(shared.lock().unwrap().task_id, None, "nothing parked");
        assert!(events.iter().all(|e| !matches!(e, SessionEvent::ToolUse { name, .. } | SessionEvent::ToolResult { id: name, .. } if name.contains(ASK_TOOL))));
    }

    /// `BOTABOT_LIVE_KAGENT=http://host:8083 BOTABOT_LIVE_AGENT=ns/name cargo test -- --ignored live_sessions`
    #[test]
    #[ignore]
    fn live_sessions() {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
        for s in list_sessions(&var("BOTABOT_LIVE_KAGENT"), &var("BOTABOT_LIVE_AGENT")).unwrap() {
            println!("SESSION {} | {} turns | {:?} | last: {:?}", s.title, s.turns, s.updated, s.last_prompt);
        }
    }

    /// A handoff, as kagent 1.0.1 streamed it (recorded in the spike): one Coding agent card with
    /// the coder's report, none of the coder's own tool calls, then the assistant's reply.
    #[test]
    fn subagent_stream_shows_one_card() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut seen = HashSet::new();
        let mut events = Vec::new();
        for line in include_str!("testdata/subagent_stream.jsonl").lines().filter(|l| !l.trim().is_empty()) {
            let v: Value = serde_json::from_str(line).unwrap();
            events.extend(translate(&from_v1(&v), &shared, &mut seen, true));
        }
        let uses: Vec<&String> = events.iter().filter_map(|e| match e { SessionEvent::ToolUse { name, .. } => Some(name), _ => None }).collect();
        assert_eq!(uses, ["Agent"], "only the handoff is a card");
        let results: Vec<&String> = events.iter().filter_map(|e| match e { SessionEvent::ToolResult { text, .. } => Some(text), _ => None }).collect();
        assert_eq!(results.len(), 1);
        assert!(results[0].starts_with("I created `/data/workspace/hello.sh`"), "report only: {:?}", results[0]);
        assert!(!results[0].contains("Subagent hand-back") && !results[0].contains("agentId:") && !results[0].contains("<usage>"));
        let text: String = events.iter().filter_map(|e| match e { SessionEvent::AssistantChunk(t) | SessionEvent::AssistantText(t) => Some(t.as_str()), _ => None }).collect();
        assert!(text.contains("hello"), "the assistant's reply: {text}");
    }

    #[test]
    fn parses_session_list_and_times() {
        let reply = concat!(
            r#"data: {"jsonrpc":"2.0","id":1,"result":{"structuredContent":{"sessions":["#,
            r#"{"id":"a","agent":"kagent/forge","state":"READY","updated_at":"2026-12-08T19:35:00Z"},"#,
            r#"{"id":"b","agent":"kagent/forge","name":"Cart bug","state":"READY","created_at":"2026-12-08T20:00:00.5+01:00"}]}}}"#
        );
        let s = parse_session_list(reply).unwrap();
        assert_eq!((s[0].id.as_str(), s[0].title.as_str()), ("a", ""));
        assert_eq!(s[1].title, "Cart bug");
        let secs = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs(s[0].updated), 1_796_758_500);
        assert_eq!(secs(s[1].updated), 1_796_756_400); // 19:00Z
    }

    #[test]
    fn parses_agent_list() {
        // As kagent 1.0.1 sends it: one SSE event.
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[],\"structuredContent\":{\"agents\":[{\"name\":\"k8s-helper\",\"namespace\":\"kagent\"},{\"name\":\"a\",\"namespace\":\"team\"}]}}}\n\n";
        assert_eq!(parse_agent_list(sse).unwrap(), ["kagent/k8s-helper", "team/a"]);
        let err = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"denied"}]}}"#;
        assert!(format!("{:#}", parse_agent_list(err).unwrap_err()).contains("denied"));
    }

    /// The shapes kagent 1.0.1 sends: status updates, then one artifact update per text chunk,
    /// all sharing an artifactId; a final Task may repeat the artifact.
    #[test]
    fn translates_a2a_v1_stream() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut seen = HashSet::new();
        let run = |raw: &str, seen: &mut HashSet<String>| translate(&from_v1(&serde_json::from_str(raw).unwrap()), &shared, seen, true);

        let evs = run(r#"{"statusUpdate":{"taskId":"t1","contextId":"c1","status":{"state":"TASK_STATE_WORKING",
            "message":{"role":"ROLE_AGENT","parts":[{"data":{"id":"f1","name":"k8s_get_resources","args":{"resource_type":"namespace"}},
              "metadata":{"kagent.dev/a2a/part-type":"function_call"}}]}}}}"#, &mut seen);
        assert!(matches!(evs[0], SessionEvent::SessionId(ref c) if c == "c1"));
        assert!(matches!(evs[1], SessionEvent::ToolUse { ref name, .. } if name == "k8s_get_resources"));
        assert_eq!(shared.lock().unwrap().task_id.as_deref(), Some("t1"));

        let evs = run(r#"{"artifactUpdate":{"taskId":"t1","contextId":"c1","append":true,
            "artifact":{"artifactId":"a1","parts":[{"text":"Nine "}]}}}"#, &mut seen);
        assert!(matches!(evs.as_slice(), [SessionEvent::AssistantChunk(t)] if t == "Nine "));
        // The same chunk text twice is still two chunks.
        let evs = run(r#"{"artifactUpdate":{"taskId":"t1","contextId":"c1","append":true,
            "artifact":{"artifactId":"a1","parts":[{"text":"Nine "}]}}}"#, &mut seen);
        assert_eq!(evs.len(), 1);

        let evs = run(r#"{"task":{"id":"t1","contextId":"c1","status":{"state":"TASK_STATE_COMPLETED"},
            "artifacts":[{"artifactId":"a1","parts":[{"text":"Nine Nine "}]}]}}"#, &mut seen);
        assert!(evs.is_empty(), "the streamed artifact isn't repeated");

        // Parked on input it doesn't describe: a card saying it can't be answered here.
        let evs = run(r#"{"statusUpdate":{"taskId":"t1","contextId":"c1","status":{"state":"TASK_STATE_INPUT_REQUIRED"}}}"#, &mut seen);
        assert!(matches!(evs.as_slice(), [SessionEvent::Question(Parked { request: hitl::Request::Unsupported(_), .. })]), "{evs:?}");
        let evs = run(r#"{"statusUpdate":{"taskId":"t1","contextId":"c1","status":{"state":"TASK_STATE_FAILED"}}}"#, &mut seen);
        assert!(matches!(evs.as_slice(), [SessionEvent::Notice(n)] if n == "task failed"));
        assert!(shared.lock().unwrap().parked.is_none());
    }

    /// The AskUserQuestion turn as kagent 1.0.1 streamed it (recorded live, HITL requested): the
    /// tool call, then the final Task parked input-required with the ask_user request.
    const ASK_STREAM: [&str; 3] = [
        r#"{"statusUpdate":{"contextId":"c1","status":{"state":"TASK_STATE_WORKING"},"taskId":"t1"}}"#,
        r#"{"artifactUpdate":{"artifact":{"artifactId":"a1","parts":[{"data":{"args":{"questions":[{"header":"Colour","multiSelect":false,
            "options":[{"description":"Red","label":"Red"},{"description":"Green","label":"Green"}],"question":"Which colour?"}]},
            "id":"toolu_1","name":"AskUserQuestion"},"metadata":{"kagent.dev/a2a/part-type":"function_call"}}]},"contextId":"c1","taskId":"t1"}}"#,
        r#"{"task":{"id":"t1","contextId":"c1","artifacts":[{"artifactId":"a1","parts":[{"data":{"args":{},"id":"toolu_1","name":"AskUserQuestion"},
            "metadata":{"kagent.dev/a2a/part-type":"function_call"}}]}],
            "status":{"state":"TASK_STATE_INPUT_REQUIRED","message":{"messageId":"m1","contextId":"c1","taskId":"t1","role":"ROLE_AGENT",
              "extensions":["https://kagent.dev/extensions/hitl/v1"],
              "metadata":{"https://kagent.dev/extensions/hitl/v1":{"id":"req-1","type":"ask_user_request",
                "questions":[{"choices":["Red","Green"],"multiple":false,"question":"Which colour?"}]}},
              "parts":[{"text":""}]}}}}"#,
    ];

    fn run_ask_stream(shared: &Arc<Mutex<Shared>>) -> Vec<SessionEvent> {
        let mut seen = HashSet::new();
        let mut events = Vec::new();
        for raw in ASK_STREAM {
            events.extend(translate(&from_v1(&serde_json::from_str(raw).unwrap()), shared, &mut seen, true));
        }
        events
    }

    /// An input-required status with an ask_user request is a question, not a raw step or a
    /// "task input-required" note, and the parked task is kept when the turn ends.
    #[test]
    fn input_required_ask_is_a_question_and_keeps_the_task() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let events = run_ask_stream(&shared);
        assert!(!events.iter().any(|e| matches!(e, SessionEvent::ToolUse { .. } | SessionEvent::ToolResult { .. })), "{events:?}");
        assert!(!events.iter().any(|e| matches!(e, SessionEvent::Notice(_))), "{events:?}");
        let questions: Vec<&Parked> = events.iter().filter_map(|e| if let SessionEvent::Question(p) = e { Some(p) } else { None }).collect();
        assert_eq!(questions.len(), 1);
        let p = questions[0];
        assert_eq!((p.task_id.as_str(), p.context_id.as_str()), ("t1", "c1"));
        let hitl::Request::Ask { id, questions } = &p.request else { panic!("an ask: {p:?}") };
        assert_eq!(id, "req-1");
        assert_eq!(questions[0].text, "Which colour?");
        end_turn(&shared);
        let s = shared.lock().unwrap();
        assert_eq!(s.task_id.as_deref(), Some("t1"), "the parked task is kept");
        assert_eq!(s.parked.as_ref(), Some(p));
    }

    /// A turn that ends any other way forgets its task.
    #[test]
    fn a_finished_turn_forgets_its_task() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut seen = HashSet::new();
        translate(&from_v1(&json!({"statusUpdate": {"taskId": "t9", "contextId": "c1", "status": {"state": "TASK_STATE_COMPLETED"}}})), &shared, &mut seen, true);
        end_turn(&shared);
        assert_eq!(shared.lock().unwrap().task_id, None);
    }

    /// While parked, a typed prompt is refused here (kagent would fail the task); the answer
    /// goes with the parked taskId and contextId. Once the task works again, prompts flow.
    #[test]
    fn next_message_while_parked_carries_the_task_id() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        run_ask_stream(&shared);
        end_turn(&shared);
        let err = prompt_message(Proto::V1, "Green", &shared).unwrap_err();
        assert_eq!(format!("{err}"), WAITING_FOR_ANSWER);
        let parked = shared.lock().unwrap().parked.clone().unwrap();
        let response = hitl::Response::Ask { id: "req-1".into(), answers: vec![vec!["Green".into()]] };
        let m = answer_message(Proto::V1, &parked, &response, &shared).unwrap();
        assert_eq!(m["taskId"], "t1");
        assert_eq!(m["contextId"], "c1");
        assert_eq!(m["extensions"], json!([hitl::EXTENSION]));
        assert_eq!(m["metadata"][hitl::EXTENSION]["answers"], json!([{"answer": ["Green"]}]));
        // A wrong answer isn't sent.
        let bad = hitl::Response::Ask { id: "req-1".into(), answers: vec![vec!["Red".into(), "Green".into()]] };
        assert!(answer_message(Proto::V1, &parked, &bad, &shared).is_err());
        // kagent resumes the task: the request is answered and prompts go again, in the context.
        let mut seen = HashSet::new();
        translate(&from_v1(&json!({"statusUpdate": {"taskId": "t1", "contextId": "c1", "status": {"state": "TASK_STATE_WORKING"}}})), &shared, &mut seen, true);
        assert_eq!(answered_state(&shared.lock().unwrap(), &parked.key()), QuestionState::Answered);
        translate(&from_v1(&json!({"statusUpdate": {"taskId": "t1", "contextId": "c1", "status": {"state": "TASK_STATE_COMPLETED"}}})), &shared, &mut seen, true);
        end_turn(&shared);
        let m = prompt_message(Proto::V1, "thanks", &shared).unwrap();
        assert_eq!(m["contextId"], "c1");
        assert!(m.get("taskId").is_none(), "{m}");
    }

    /// An answer kagent refused leaves the card open; one whose task then failed closes it.
    #[test]
    fn answer_outcomes() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        run_ask_stream(&shared);
        let key = shared.lock().unwrap().parked.as_ref().unwrap().key();
        assert_eq!(answered_state(&shared.lock().unwrap(), &key), QuestionState::Open);
        let mut seen = HashSet::new();
        translate(&from_v1(&json!({"task": {"id": "t1", "contextId": "c1", "status": {"state": "TASK_STATE_FAILED"}}})), &shared, &mut seen, true);
        assert_eq!(answered_state(&shared.lock().unwrap(), &key), QuestionState::Closed);
    }

    /// The errors kagent 1.0.1 gives (recorded live) for a task that ended or is gone.
    #[test]
    fn recognises_an_ended_or_missing_task() {
        let missing = r#"A2A error: {"code":-32001,"message":"task not found","data":[{"reason":"TASK_NOT_FOUND"}]}"#;
        let terminal = r#"A2A error: {"code":-32004,"message":"executor setup failed: failed to load exec ctx: task in a terminal state \"TASK_STATE_COMPLETED\": this operation is not supported"}"#;
        let busy = r#"A2A error: {"code":-32004,"message":"native session is waiting for another task"}"#;
        assert!(task_gone(missing) && task_gone(terminal));
        assert!(task_gone(r#"A2A error: {"code":-32002,"message":"task cannot be canceled"}"#));
        assert!(!task_gone(busy));
        assert!(!task_gone("POST http://x: Connection refused"));
    }

    fn parked_shared() -> (Arc<Mutex<Shared>>, Parked) {
        let shared = Arc::new(Mutex::new(Shared::default()));
        run_ask_stream(&shared);
        end_turn(&shared);
        let parked = shared.lock().unwrap().parked.clone().unwrap();
        (shared, parked)
    }

    /// Interrupt / CancelQuestion: cancelled or gone closes the card and forgets the task; a
    /// failure that may be passing (unreachable) leaves both, unless the person dismissed it.
    #[test]
    fn cancel_outcomes() {
        let (shared, parked) = parked_shared();
        assert_eq!(after_cancel(&shared, &parked, &Err("POST: Connection refused".into()), false), None);
        assert_eq!(shared.lock().unwrap().task_id.as_deref(), Some("t1"), "still parked");
        assert_eq!(after_cancel(&shared, &parked, &Ok(()), false), Some(QuestionState::Closed));
        let s = shared.lock().unwrap();
        assert!(s.parked.is_none() && s.task_id.is_none());
        drop(s);
        let (shared, parked) = parked_shared();
        let gone = Err(r#"A2A error: {"code":-32001,"message":"task not found"}"#.to_owned());
        assert_eq!(after_cancel(&shared, &parked, &gone, false), Some(QuestionState::Closed));
        assert!(shared.lock().unwrap().task_id.is_none());
        let (shared, parked) = parked_shared();
        assert_eq!(after_cancel(&shared, &parked, &Err("unreachable".into()), true), Some(QuestionState::Closed), "dismissed");
        assert!(prompt_message(Proto::V1, "hi", &shared).is_ok(), "typed messages go again");
    }

    /// A restored card whose task was answered or cancelled elsewhere: the answer is refused as
    /// ended, the card closes and the conversation is free again; a passing failure keeps it open.
    #[test]
    fn stale_restored_card_closes() {
        let (shared, parked) = parked_shared();
        let terminal = Err(r#"A2A error: {"code":-32004,"message":"task in a terminal state \"TASK_STATE_CANCELED\""}"#.to_owned());
        assert_eq!(after_answer(&shared, &parked, &terminal), QuestionState::Closed);
        assert!(shared.lock().unwrap().parked.is_none() && shared.lock().unwrap().task_id.is_none());
        let (shared, parked) = parked_shared();
        assert_eq!(after_answer(&shared, &parked, &Err("POST: timed out".into())), QuestionState::Open);
        assert_eq!(after_answer(&shared, &parked, &Ok(())), QuestionState::Open, "still parked on it");
    }

    /// An answered question comes back from history as an answered card, never as the person's
    /// own (markdown) message.
    #[test]
    fn replay_shows_an_answered_question_as_a_card() {
        let mut task: Value = serde_json::from_str(ASK_STREAM[2]).unwrap();
        let mut task = task["task"].take();
        let agent_msg = task["status"]["message"].clone();
        task["status"] = json!({"state": "TASK_STATE_COMPLETED", "timestamp": "2026-12-15T11:30:00Z"});
        task["history"] = json!([
            {"role": "ROLE_USER", "parts": [{"text": "ask me"}]},
            agent_msg,
            {"role": "ROLE_USER", "extensions": [hitl::EXTENSION], "parts": [{"text": "Which colour? **Green**"}],
             "metadata": {hitl::EXTENSION: {"type": "ask_user_response", "id": "req-1", "answers": [{"answer": ["Green"]}]}}}
        ]);
        let entries = crate::history::entries_from_events(replay_tasks(vec![task]), 100);
        use crate::session::{CardState, Entry};
        let users: Vec<&String> = entries.iter().filter_map(|e| if let Entry::User(t) = e { Some(t) } else { None }).collect();
        assert_eq!(users, ["ask me"]);
        let card = entries.iter().find_map(|e| if let Entry::Question(c) = e { Some(c) } else { None }).expect("a card");
        assert_eq!(card.state, CardState::Answered);
        assert_eq!(card.answer.as_deref(), Some("Which colour? Green"));
    }

    /// After a restart, a conversation whose last turn is parked gets its card back; an earlier
    /// turn that was parked only says so.
    #[test]
    fn replay_restores_a_parked_question() {
        let parked_task: Value = serde_json::from_str(&ASK_STREAM[2].replace(r#""status":{"state""#, r#""status":{"timestamp":"2026-12-15T11:24:01Z","state""#)).unwrap();
        let mut parked_task = parked_task["task"].clone();
        parked_task["history"] = json!([{"role": "ROLE_USER", "parts": [{"text": "ask me"}]}]);
        let mut earlier = parked_task.clone();
        earlier["id"] = json!("t0");
        earlier["status"]["timestamp"] = json!("2026-12-15T10:00:00Z");
        let events = replay_tasks(vec![parked_task.clone(), earlier]);
        let questions = events.iter().filter(|e| matches!(e, SessionEvent::Question(_))).count();
        assert_eq!(questions, 1, "{events:?}");
        assert!(events.iter().any(|e| matches!(e, SessionEvent::Notice(n) if n == "task input-required")), "the earlier turn");
        let entries = crate::history::entries_from_events(events, 100);
        use crate::session::Entry;
        assert!(matches!(entries.last(), Some(Entry::Question(card)) if card.parked.task_id == "t1"), "the card is last");
        assert!(!entries.iter().any(|e| matches!(e, Entry::Tool { .. })), "no raw AskUserQuestion step");
    }

    #[test]
    fn translates_stream_and_dedupes() {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut seen = HashSet::new();
        let status: Value = serde_json::from_str(r#"{"kind":"status-update","taskId":"t1","contextId":"c1","final":false,
            "status":{"state":"working","message":{"role":"agent","parts":[
              {"kind":"data","data":{"id":"f1","name":"k8s_get_resources","args":{"kind":"pod"}}},
              {"kind":"text","text":"Looking at pods"}]}}}"#).unwrap();
        let evs = translate(&status, &shared, &mut seen, false);
        assert!(matches!(evs[0], SessionEvent::SessionId(_)));
        assert!(matches!(evs[1], SessionEvent::ToolUse { .. }));
        assert!(matches!(evs[2], SessionEvent::AssistantText(_)));
        let artifact: Value = serde_json::from_str(r#"{"kind":"artifact-update","taskId":"t1","contextId":"c1",
            "artifact":{"parts":[{"kind":"text","text":"Looking at pods"}]}}"#).unwrap();
        assert!(translate(&artifact, &shared, &mut seen, false).is_empty());
        assert_eq!(shared.lock().unwrap().task_id.as_deref(), Some("t1"));
    }
}
