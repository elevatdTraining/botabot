//! One managed agent session: its config, live transport, transcript and status.

use std::collections::VecDeque;
use std::time::{Instant, SystemTime};

use gpui::{Context, EventEmitter, ScrollHandle, Task};
use serde_json::Value;

use crate::backend::hitl::{self, Parked, Request};
use crate::backend::{self, BackendKind, QuestionState, SessionCommand, SessionConfig, SessionEvent};
use crate::history;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not running (fresh from disk, stopped, or exited).
    Stopped,
    /// Running and waiting for a prompt.
    Idle,
    /// A turn is in progress.
    Working,
    /// Blocked on a permission decision from us.
    NeedsInput,
    /// The agent asked you something (a question card) and waits for your answer.
    Asked,
    /// The last turn or the process failed.
    Error,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Stopped => "stopped",
            Status::Idle => "idle",
            Status::Working => "working",
            Status::NeedsInput => "needs you",
            Status::Asked => "waiting for your answer",
            Status::Error => "error",
        }
    }
}

pub enum Entry {
    User(String),
    Assistant(String),
    Tool {
        id: String,
        /// The step's title: what it's doing while it runs, what it did once settled.
        name: String,
        summary: String,
        result: Option<(bool, String)>,
        step: Step,
    },
    /// The agent's question (or a tool call it wants approved), answered right here.
    Question(QuestionCard),
    Notice(String),
    Error(String),
    TurnEnd {
        is_error: bool,
        cost_usd: Option<f64>,
        duration_ms: Option<u64>,
    },
    /// The pinned conversation was started fresh here: what's above is an earlier session's.
    Fresh,
}

/// What a delegation step knows beyond its title: the agent it handed work to whose conversation
/// the person can open, and that conversation's id once the answer names it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Step {
    /// `kagent/forge` for a handoff to Forge (`kagent/coder` in transcripts from before its rename).
    pub child_agent: Option<String>,
    /// The child's kagent context id, from the tool result's `context_id`.
    pub child: Option<String>,
    /// What the step did in plain words ([`activity`]), for the conversation's Info: None when
    /// there's no phrase for it (its title is then the tool's own name).
    pub activity: Option<&'static str>,
    /// The agent a delegation (`ask_agent`) went to, as `namespace/name`.
    pub agent: Option<String>,
    /// The connected account the step used ([`account`]).
    pub account: Option<&'static str>,
    /// A `show_chart` call: the chart it draws in place of the step row.
    pub chart: Option<ChartSlot>,
    /// Forge's progress phrases for this step while it runs ([`forge_phrases`]): shown for a
    /// handoff to Forge anywhere, and for Forge's own steps in a Forge conversation.
    pub forge: Option<&'static [&'static str]>,
}

/// A `show_chart` step's chart, shared (a transcript is rebuilt from it on every render). Two
/// slots are equal when they're the same chart.
#[derive(Clone, Debug)]
pub struct ChartSlot(pub std::sync::Arc<crate::chart_view::ChartStep>);

impl PartialEq for ChartSlot {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ChartSlot {}

impl std::ops::Deref for ChartSlot {
    type Target = crate::chart_view::ChartStep;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// A tool step as the transcript shows it (see [`tool_display`]).
pub fn tool_entry(id: String, name: &str, input: &Value) -> Entry {
    let (title, summary) = tool_display(name, input);
    let child_agent = forge_handoff(name, input).map(str::to_owned);
    let activity = activity(name, input).or_else(|| legacy_coder(name, input).then_some("Writing code"));
    let agent = (name.rsplit("__").next() == Some("ask_agent"))
        .then(|| input.get("agent").and_then(Value::as_str).map(|a| truncate(a.trim(), 80)))
        .flatten()
        .filter(|a| !a.is_empty());
    let chart = crate::chart_view::is_show_chart(name).then(|| ChartSlot(std::sync::Arc::new(crate::chart_view::model(input))));
    let step = Step { child_agent, child: None, activity, agent, account: account(name, input), chart, forge: forge_phrases(name, input) };
    Entry::Tool { id, name: title, summary, result: None, step }
}

/// Claude Code's in-process coder (`Agent`, `subagent_type: coder`): old histories only.
fn legacy_coder(name: &str, input: &Value) -> bool {
    name == "Agent" && input.get("subagent_type").and_then(Value::as_str) == Some("coder")
}

/// The connected account a tool call uses: mail is Microsoft 365, Linear's tools are Linear, and
/// GitHub is a step that really reached it, through the git gateway: a clone, fetch, pull or push
/// (Forge's `github.com` remotes go to the gateway), or a pull request posted to the gateway.
/// Handing work to Forge isn't GitHub, and neither is local git. None for anything else.
/// The git gateway's host (`lab/cluster/forge.yaml`).
const GIT_GATEWAY: &str = "git.agentgateway-system";
/// Linear's reads an agent can make (lab/cluster/linear.yaml names them all; these are the ones
/// agents are given), and the snake_case names older conversations show.
const LINEAR_READS: [&str; 12] = [
    "GetCurrentUser", "ListIssues", "ListTeams", "ListIssueLabels", "ListProjects", "ListUsers", "RetrieveEntities",
    "list_issues", "get_issue", "list_comments", "list_projects", "list_teams",
];
/// The prefix kagent gives every tool of the `linear` MCP server: any such step is Linear's,
/// whatever the tool.
const LINEAR_PREFIX: &str = "mcp__linear__";
/// Linear's writes (D1-gated: ms-broker's GATED_TOOLS), and their older snake_case names.
const LINEAR_WRITES: [&str; 5] = ["CreateIssue", "UpdateIssue", "PostComment", "save_issue", "save_comment"];

/// Whether a shell command reaches GitHub through the git gateway: a git subcommand that talks
/// to a remote, or a request to the gateway's pull-request API.
fn reaches_github(cmd: &str) -> bool {
    if cmd.contains(GIT_GATEWAY) && cmd.contains("/api/repos/") {
        return true;
    }
    cmd.split(['\n', ';', '&', '|']).any(|part| {
        // Only a command's first word runs it (after `VAR=x` settings): `echo git push` doesn't.
        let mut words = part.split_whitespace().skip_while(|w| w.contains('=') && !w.starts_with('-'));
        let Some(first) = words.next() else { return false };
        if matches!(first, "bash" | "sh" | "zsh") {
            // `bash -c "git push"`: the quoted script is the command.
            let rest: Vec<&str> = words.collect();
            return rest.first() == Some(&"-c") && reaches_github(&rest[1..].join(" ").replace(['"', '\''], ""));
        }
        if first != "git" && !first.ends_with("/git") {
            return false;
        }
        // Skip git's own options (`-C dir`, `-c k=v`, `--no-pager`) to the subcommand.
        let mut sub = None;
        while let Some(w) = words.next() {
            match w {
                "-C" | "-c" => {
                    words.next();
                }
                o if o.starts_with('-') => {}
                s => {
                    sub = Some(s);
                    break;
                }
            }
        }
        matches!(sub, Some("clone" | "fetch" | "pull" | "push" | "ls-remote"))
    })
}

pub fn account(name: &str, input: &Value) -> Option<&'static str> {
    const M365: &str = "Microsoft 365";
    let tool = name.rsplit("__").next().unwrap_or(name);
    if tool == "ask_agent" {
        let agent = input.get("agent").and_then(Value::as_str).unwrap_or_default();
        return match agent.rsplit('/').next().unwrap_or(agent) {
            "mail" | "mail-probe" => Some(M365),
            "linear" => Some("Linear"),
            _ => None,
        };
    }
    match tool {
        "list_messages" | "get_message" | "search_messages" => Some(M365),
        t if LINEAR_READS.contains(&t) || LINEAR_WRITES.contains(&t) || name.starts_with(LINEAR_PREFIX) => Some("Linear"),
        "Bash" => reaches_github(input.get("command").and_then(Value::as_str).unwrap_or_default()).then_some("GitHub"),
        _ => None,
    }
}

/// A handoff to Forge (`ask_agent` to kagent/forge, or kagent/coder before the rename): the agent
/// it went to, whose conversation the step links.
fn forge_handoff<'a>(name: &str, input: &'a Value) -> Option<&'a str> {
    let agent = input.get("agent").and_then(Value::as_str)?;
    (name.rsplit("__").next() == Some("ask_agent") && crate::agents::is_forge(agent) && agent.trim() == agent).then_some(agent)
}

/// The child conversations (Forge's) this transcript's steps link to, once each, in order.
pub fn child_contexts(transcript: &[Entry]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in transcript {
        if let Entry::Tool { step: Step { child: Some(c), .. }, .. } = e
            && !out.contains(c)
        {
            out.push(c.clone());
        }
    }
    out
}

/// The child conversations this transcript's handoffs started, with the agent each is with:
/// (context, agent), once each. The only conversations a chart reference may load from.
#[cfg(test)]
pub fn child_agents(transcript: &[Entry]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for e in transcript {
        if let Entry::Tool { step: Step { child: Some(c), child_agent: Some(a), .. }, .. } = e
            && !out.iter().any(|(oc, _)| oc == c)
        {
            out.push((c.clone(), a.clone()));
        }
    }
    out
}

/// The charts delegate-mcp offered in this transcript's Forge handoffs: (conversation, agent,
/// call) for each `chart: {"conversation":…,"call":…}` line at the start of a line in a handoff's
/// answer, naming that handoff's own child. A line Forge's model wrote is quoted by
/// delegate-mcp (`(quoted) chart: …`), so it is never one of these.
pub fn offered_charts(transcript: &[Entry]) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    for e in transcript {
        let Entry::Tool { step: Step { child: Some(c), child_agent: Some(a), .. }, result: Some((false, text)), .. } = e else {
            continue;
        };
        let answer = serde_json::from_str::<Value>(text).ok().and_then(|v| v.get("answer")?.as_str().map(str::to_owned)).unwrap_or_default();
        for line in answer.lines() {
            let Some(r) = line.strip_prefix("chart: ").and_then(|j| serde_json::from_str::<Value>(j).ok()) else { continue };
            let (Some(conv), Some(call)) = (r.get("conversation").and_then(Value::as_str), r.get("call").and_then(Value::as_str)) else {
                continue;
            };
            if conv == c && chart_spec::is_ref_id(call) && !out.iter().any(|(oc, _, ok)| oc == conv && ok == call) {
                out.push((conv.to_owned(), a.clone(), call.to_owned()));
            }
        }
    }
    out
}

/// How long to wait before loading a child conversation's charts again after `failures` failed
/// loads in a row: once, after a short wait; then the refs show they couldn't be loaded (until
/// the conversation is opened or refreshed again).
pub fn chart_load_retry(failures: u32) -> Option<std::time::Duration> {
    (failures <= 1).then_some(std::time::Duration::from_secs(3))
}

/// Settles a tool step with its result. A Forge handoff's title says what really happened (the
/// app sees nothing of Forge's own progress mid-call, so "Writing code" is all it claims while
/// it runs), and the result's `context_id` (delegate-mcp's JSON, never prose) links Forge's
/// conversation.
pub fn settle_tool(entry: &mut Entry, is_error: bool, text: String) {
    let Entry::Tool { name, result, step, .. } = entry else { return };
    if step.child_agent.is_some() {
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let err = v.get("error").and_then(Value::as_str);
        *name = if is_error || v.is_null() {
            "Couldn't finish the code"
        } else if err.is_some_and(|e| e.contains("still working")) {
            "Forge is still working"
        } else if err.is_some() {
            "Couldn't finish the code"
        } else if v.get("needs_input").and_then(Value::as_bool) == Some(true) {
            "Forge has a question"
        } else {
            "Forged"
        }
        .to_owned();
        step.child = v
            .get("context_id")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty() && c.len() <= 128 && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
            .map(str::to_owned);
    }
    *result = Some((is_error, text));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardState {
    Open,
    /// The answer is on its way.
    Sending,
    Answered,
    /// Cancelled, or the task ended without the answer.
    Closed,
}

/// A question card: the parked request, and what the person has picked so far.
#[derive(Clone, Debug)]
pub struct QuestionCard {
    pub parked: Parked,
    pub state: CardState,
    /// Per question: the choices picked (the agent's own text).
    pub picks: Vec<Vec<String>>,
    /// Per question: "Other…" is on (its text is in the card's input).
    pub other: Vec<bool>,
    /// What was sent, once it was.
    pub answer: Option<String>,
    /// Why the last answer didn't go.
    pub error: Option<String>,
}

impl QuestionCard {
    pub fn new(parked: Parked) -> Self {
        let n = match &parked.request {
            Request::Ask { questions, .. } => questions.len(),
            _ => 0,
        };
        Self { parked, state: CardState::Open, picks: vec![Vec::new(); n], other: vec![false; n], answer: None, error: None }
    }

    /// Picks or unpicks a choice: a single-choice question keeps only the latest (and turns
    /// "Other…" off); a multiple-choice question toggles it.
    pub fn toggle(&mut self, question: usize, value: &str) {
        let Request::Ask { questions, .. } = &self.parked.request else { return };
        let Some(q) = questions.get(question) else { return };
        let picks = &mut self.picks[question];
        if let Some(at) = picks.iter().position(|p| p == value) {
            picks.remove(at);
        } else if q.multiple {
            picks.push(value.to_owned());
        } else {
            *picks = vec![value.to_owned()];
            self.other[question] = false;
        }
        self.error = None;
    }

    /// Turns "Other…" on or off; on a single-choice question it replaces the picked choice.
    pub fn toggle_other(&mut self, question: usize) {
        let Request::Ask { questions, .. } = &self.parked.request else { return };
        let Some(q) = questions.get(question) else { return };
        self.other[question] = !self.other[question];
        if self.other[question] && !q.multiple {
            self.picks[question].clear();
        }
        self.error = None;
    }

    /// The answer from the picks and each question's "Other…" text (`others`, by question).
    pub fn response(&self, others: &[String]) -> Option<hitl::Response> {
        let Request::Ask { id, .. } = &self.parked.request else { return None };
        let answers = self
            .picks
            .iter()
            .enumerate()
            .map(|(i, picks)| {
                let mut a = picks.clone();
                if self.other[i]
                    && let Some(text) = others.get(i).map(|t| t.trim()).filter(|t| !t.is_empty())
                {
                    a.push(text.to_owned());
                }
                a
            })
            .collect();
        Some(hitl::Response::Ask { id: id.clone(), answers })
    }
}

pub struct PermissionRequest {
    pub request_id: String,
    pub tool_name: String,
    pub input: Value,
    pub summary: String,
    pub description: Option<String>,
}

/// Emitted when something worth persisting changed (e.g. a new resumable id).
pub struct ConfigChanged;

pub struct Session {
    pub config: SessionConfig,
    pub status: Status,
    pub transcript: Vec<Entry>,
    /// When each transcript entry happened, parallel to `transcript` (merges conversations).
    pub times: Vec<SystemTime>,
    pub pending: VecDeque<PermissionRequest>,
    pub model: Option<String>,
    pub cost_usd: f64,
    pub turns: u32,
    pub last_activity: Instant,
    pub unread: bool,
    pub scroll: ScrollHandle,
    commands: Option<async_channel::Sender<SessionCommand>>,
    _pump: Option<Task<()>>,
    /// Prompts sent whose turn hasn't finished yet.
    inflight: u32,
    /// A message Botabot sent on its own (after Allow), whose refusal isn't shown.
    auto: Option<AutoPrompt>,
    _retry: Option<Task<()>>,
    /// Child conversations being loaded for their chart references.
    charts_loading: std::collections::HashSet<String>,
    /// Failed loads per child conversation, since the last that worked or the last reload.
    charts_failed: std::collections::HashMap<String, u32>,
    /// Bumped when the transcript is dropped (a reload, an account switch): a history load
    /// started before lands nowhere.
    history_gen: u64,
}

/// Questions left open in a session that's over (started fresh): closed.
fn close_questions(transcript: &mut [Entry]) {
    for e in transcript {
        if let Entry::Question(c) = e
            && matches!(c.state, CardState::Open | CardState::Sending)
        {
            c.state = CardState::Closed;
        }
    }
}

fn close_timed_questions(entries: &mut [(SystemTime, Entry)]) {
    for (_, e) in entries {
        close_questions(std::slice::from_mut(e));
    }
}

/// Botabot's own message to the agent ("Confirmed: go ahead"). If kagent refuses it because a
/// turn is still running there (A2A -32004), that's logged, not shown, and it's sent once more
/// when the turn ends.
struct AutoPrompt {
    text: String,
    /// Already sent a second time.
    retried: bool,
    /// The refusal was seen: its turn's (failed) end isn't shown either.
    swallow_finish: bool,
    /// Send again when the next turn ends.
    retry_at_turn_end: bool,
    /// Waiting for the agent's question to be answered or closed (kagent takes nothing else).
    held: bool,
    /// Shown in the transcript (a held message isn't until it goes).
    shown: bool,
}

/// How long to wait before sending an auto message again when kagent was busy with a turn this
/// app didn't start.
const AUTO_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

/// kagent's A2A refusal of a message while the session's turn is still running.
pub fn is_conflict(text: &str) -> bool {
    text.contains("-32004")
}

impl EventEmitter<ConfigChanged> for Session {}

impl Session {
    pub fn new(config: SessionConfig) -> Self {
        Self {
            config,
            status: Status::Stopped,
            transcript: Vec::new(),
            times: Vec::new(),
            pending: VecDeque::new(),
            model: None,
            cost_usd: 0.0,
            turns: 0,
            last_activity: Instant::now(),
            unread: false,
            scroll: ScrollHandle::new(),
            commands: None,
            _pump: None,
            inflight: 0,
            auto: None,
            _retry: None,
            charts_loading: Default::default(),
            charts_failed: Default::default(),
            history_gen: 0,
        }
    }

    /// Loads the transcript afresh (a read-only conversation's Refresh).
    pub fn reload_history(&mut self, cx: &mut Context<Self>) {
        // A demo's transcript is made here: there's nothing to load it from.
        if self.config.demo {
            return;
        }
        self.transcript.clear();
        self.times.clear();
        self.history_gen += 1;
        // Charts that couldn't be loaded are tried afresh.
        self.charts_failed.clear();
        self.load_history(cx);
        cx.notify();
    }

    /// Replay a resumable session's earlier transcript: Claude Code's from its session file on
    /// disk, kagent's from the controller (which keeps every session's turns).
    pub fn load_history(&mut self, cx: &mut Context<Self>) {
        if self.config.demo {
            return;
        }
        let current = self.config.resume.clone().filter(|s| !s.is_empty());
        // The pinned conversation's earlier sessions (Start fresh) come first, each above a divider.
        let earlier: Vec<String> = if self.config.backend == BackendKind::Kagent { self.config.earlier.clone() } else { Vec::new() };
        if current.is_none() && earlier.is_empty() {
            return;
        }
        let config = self.config.clone();
        let generation = self.history_gen;
        cx.spawn(async move |this, cx| {
            let (entries, source) = cx
                .background_executor()
                .spawn(async move {
                    if config.backend == BackendKind::Kagent {
                        let load = |id: &str| {
                            let config = SessionConfig { resume: Some(id.to_owned()), ..config.clone() };
                            match backend::kagent::load_history(&config) {
                                Ok(events) => (history::timed_entries_from_events(events, 400), true),
                                Err(e) => (
                                    vec![(SystemTime::now(), Entry::Notice(format!("Couldn't load earlier messages from kagent: {e:#}")))],
                                    false,
                                ),
                            }
                        };
                        let mut all = Vec::new();
                        let mut ok = true;
                        for id in &earlier {
                            let (mut part, loaded) = load(id);
                            ok &= loaded;
                            // An earlier session's question can't be answered from here.
                            close_timed_questions(&mut part);
                            all.append(&mut part);
                            let at = all.last().map(|(t, _)| *t).unwrap_or(SystemTime::UNIX_EPOCH);
                            all.push((at, Entry::Fresh));
                        }
                        if let Some(id) = &current {
                            let (mut part, loaded) = load(id);
                            ok &= loaded;
                            all.append(&mut part);
                        }
                        (all, if ok { "kagent" } else { "" })
                    } else {
                        let id = current.unwrap_or_default();
                        let entries = history::load_transcript(&config.cwd, &id, 400);
                        (entries.into_iter().map(|e| (SystemTime::UNIX_EPOCH, e)).collect(), "disk")
                    }
                })
                .await;
            if entries.is_empty() {
                return;
            }
            let _ = this.update(cx, |s, cx| {
                // Dropped since (an account switch, a reload): this load is for what was.
                if s.history_gen != generation {
                    return;
                }
                let count = entries.iter().filter(|(_, e)| !matches!(e, Entry::Fresh)).count();
                let last = entries.last().map(|(t, _)| *t).unwrap_or(SystemTime::UNIX_EPOCH);
                let (mut times, mut merged): (Vec<SystemTime>, Vec<Entry>) = entries.into_iter().unzip();
                if !source.is_empty() && count > 0 {
                    merged.push(Entry::Notice(format!("— {count} earlier messages loaded from {source} —")));
                    times.push(last);
                }
                merged.append(&mut s.transcript);
                times.append(&mut s.times);
                s.transcript = merged;
                s.times = times;
                s.resolve_charts(cx);
                // A restored question still waiting for you.
                if s.inflight == 0 && s.open_question().is_some() {
                    s.status = Status::Asked;
                }
                s.scroll.scroll_to_bottom();
                cx.notify();
            });
        })
        .detach();
    }

    /// Start fresh (the pinned conversation's menu): the next message opens a new kagent session.
    /// The current one's id is kept in `earlier`, so its messages stay above the divider.
    pub fn start_fresh(&mut self, cx: &mut Context<Self>) {
        self.stop(cx);
        // The old session's events stop here (a late id or reply mustn't land in the new one),
        // and its questions can't be answered any more.
        self._pump = None;
        close_questions(&mut self.transcript);
        self.inflight = 0;
        self.auto = None;
        self._retry = None;
        if let Some(id) = self.config.resume.take().filter(|id| !id.is_empty()) {
            self.config.earlier.push(id);
        }
        self.push(Entry::Fresh, cx);
        cx.emit(ConfigChanged);
    }

    /// Another account signed in: this (their pinned) conversation is stopped and its messages
    /// dropped from memory. They're loaded afresh when its account is back.
    pub fn forget_history(&mut self, cx: &mut Context<Self>) {
        self.stop(cx);
        self._pump = None;
        self.transcript.clear();
        self.times.clear();
        self.inflight = 0;
        self.auto = None;
        self._retry = None;
        self.unread = false;
        self.history_gen += 1;
        cx.notify();
    }

    /// The embers demo's Use this: the message is shown as the person's, and never sent.
    pub fn show_demo_prompt(&mut self, text: String, cx: &mut Context<Self>) {
        if self.config.demo {
            self.push(Entry::User(text), cx);
            self.push(Entry::Notice("Demo: nothing was sent.".into()), cx);
        }
    }

    /// Loads the chart references in the transcript that are waiting ([`ChartStep::Loading`]):
    /// only those delegate-mcp offered from this conversation's own Forge children
    /// ([`offered_charts`]), with the person's own sign-in, each child conversation loaded once
    /// for all of its refs (and not again while it is loading). A reference to anything else can't
    /// be loaded. A load that comes back after an account change is dropped and asked again.
    ///
    /// [`ChartStep::Loading`]: crate::chart_view::ChartStep::Loading
    fn resolve_charts(&mut self, cx: &mut Context<Self>) {
        use crate::chart_view::{self, ChartStep};
        let offered = offered_charts(&self.transcript);
        let kagent = self.config.backend == BackendKind::Kagent;
        // Per child conversation: its agent and the calls asked for. A conversation already
        // loading isn't asked again: its refs wait, and are taken up when that load lands.
        let mut fetch: Vec<(String, String, Vec<String>)> = Vec::new();
        for e in self.transcript.iter_mut() {
            let Entry::Tool { step: Step { chart: Some(slot), .. }, .. } = e else { continue };
            let ChartStep::Loading(r) = &**slot else { continue };
            let found = offered.iter().find(|(c, _, k)| *c == r.conversation && *k == r.call);
            match found {
                Some((ctx, agent, call)) if kagent => {
                    if let Some(step) = chart_view::cached(r) {
                        *slot = ChartSlot(step);
                    } else if !self.charts_loading.contains(ctx) {
                        match fetch.iter_mut().find(|(c, _, _)| c == ctx) {
                            Some((_, _, calls)) => calls.push(call.clone()),
                            None => fetch.push((ctx.clone(), agent.clone(), vec![call.clone()])),
                        }
                    }
                }
                _ => *slot = ChartSlot(std::sync::Arc::new(ChartStep::Unloadable)),
            }
        }
        // One load per child conversation, shared by all of its refs.
        for (ctx, agent, calls) in fetch {
            self.charts_loading.insert(ctx.clone());
            let url = self.config.kagent_url.clone();
            let epoch = crate::auth::account_epoch();
            cx.spawn(async move |this, cx| {
                let (c, a) = (ctx.clone(), agent.clone());
                let tasks = cx.background_executor().spawn(async move { backend::kagent::child_tasks(&url, &a, &c) }).await;
                let retry = this
                    .update(cx, |s, cx| {
                        s.charts_loading.remove(&ctx);
                        // Loaded for the account before: dropped, and asked again as the one now.
                        if crate::auth::account_epoch() != epoch {
                            s.resolve_charts(cx);
                            return None;
                        }
                        let retry = match &tasks {
                            Err(_) => {
                                let failures = s.charts_failed.entry(ctx.clone()).or_default();
                                *failures += 1;
                                chart_load_retry(*failures)
                            }
                            Ok(_) => {
                                s.charts_failed.remove(&ctx);
                                None
                            }
                        };
                        if retry.is_some() {
                            return retry; // the refs stay Loading until the retry lands
                        }
                        let children = [(ctx.clone(), agent.clone())];
                        for e in s.transcript.iter_mut() {
                            let Entry::Tool { step: Step { chart: Some(slot), .. }, .. } = e else { continue };
                            let ChartStep::Loading(r) = &**slot else { continue };
                            // Only the calls this load was for: one that came in meanwhile gets a
                            // load of its own (the list read may predate it).
                            if r.conversation != ctx || !calls.contains(&r.call) {
                                continue;
                            }
                            let step = std::sync::Arc::new(chart_view::resolve(r, &children, |_| match &tasks {
                                Ok(t) => Ok(backend::kagent::find_chart_call(t, &r.call)),
                                Err(e) => Err(anyhow::anyhow!("{e:#}")),
                            }));
                            chart_view::remember(r, &step, epoch);
                            *slot = ChartSlot(step);
                        }
                        s.resolve_charts(cx);
                        cx.notify();
                        None
                    })
                    .ok()
                    .flatten();
                if let Some(wait) = retry {
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |s, cx| s.resolve_charts(cx));
                }
            })
            .detach();
        }
    }

    pub fn is_running(&self) -> bool {
        self.commands.is_some()
    }

    /// Connects the backend. Never for a read-only conversation: nothing is ever sent to it.
    pub fn start(&mut self, cx: &mut Context<Self>) {
        if self.is_running() || self.config.read_only {
            return;
        }
        match backend::spawn(&self.config) {
            Ok(handle) => {
                self.commands = Some(handle.commands);
                self.status = Status::Idle;
                let what = match &self.config.resume {
                    Some(id) if !id.is_empty() => format!("Resumed {} session {id}", self.config.backend.label()),
                    _ => format!("Started {} session", self.config.backend.label()),
                };
                self.push(Entry::Notice(what), cx);
                let events = handle.events;
                self._pump = Some(cx.spawn(async move |this, cx| {
                    while let Ok(ev) = events.recv().await {
                        if this.update(cx, |s, cx| s.apply(ev, cx)).is_err() {
                            break;
                        }
                    }
                }));
            }
            Err(e) => {
                self.status = Status::Error;
                self.push(Entry::Error(format!("{e:#}")), cx);
            }
        }
        cx.notify();
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(tx) = self.commands.take() {
            let _ = tx.try_send(SessionCommand::Stop);
        }
        self.pending.clear();
        self.status = Status::Stopped;
        cx.notify();
    }

    pub fn send_prompt(&mut self, text: String, cx: &mut Context<Self>) {
        self.send_prompt_with(text.clone(), text, cx);
    }

    /// Sends `sent` to the agent and shows `shown` in the transcript (they differ when Botabot
    /// adds the conversation's catch-up to the person's message).
    /// Not sent while the agent waits for the answer to its question (kagent would fail the
    /// task): a note says to answer the card or Interrupt. False when not sent.
    pub fn send_prompt_with(&mut self, shown: String, sent: String, cx: &mut Context<Self>) -> bool {
        if self.open_question().is_some() {
            self.push(Entry::Notice(backend::kagent::WAITING_FOR_ANSWER.to_owned()), cx);
            return false;
        }
        if !self.is_running() {
            self.start(cx);
        }
        let Some(tx) = &self.commands else { return false };
        if tx.try_send(SessionCommand::Prompt(sent)).is_ok() {
            self.status = Status::Working;
            self.inflight += 1;
            self.push(Entry::User(shown), cx);
            return true;
        }
        false
    }

    /// Sends Botabot's own message (shown like the person's): a refusal because a turn is still
    /// running is logged, not shown, and the message goes once more when that turn ends.
    /// While the agent waits for the answer to its question, it's held and goes once the question
    /// is answered or closed.
    pub fn send_auto(&mut self, text: String, cx: &mut Context<Self>) {
        // Naming tells these apart from the person's own messages by their text.
        debug_assert!(crate::naming::is_automatic(&text), "list {text:?} in naming::is_automatic");
        let held = self.open_question().is_some();
        self.auto = Some(AutoPrompt { text: text.clone(), retried: false, swallow_finish: false, retry_at_turn_end: false, held, shown: !held });
        if held {
            self.push(Entry::Notice(format!("Botabot will send \"{text}\" once the agent's question is answered or closed.")), cx);
        } else {
            self.send_prompt(text, cx);
        }
    }

    /// Sends a held auto message once no question waits and no turn runs.
    fn release_auto(&mut self, cx: &mut Context<Self>) {
        let ready = self.open_question().is_none() && self.inflight == 0;
        let Some(auto) = self.auto.as_mut().filter(|a| a.held && ready) else { return };
        auto.held = false;
        if auto.shown {
            self.resend_auto(cx);
        } else {
            auto.shown = true;
            let text = auto.text.clone();
            self.send_prompt(text, cx);
        }
    }

    /// Sends the auto message again, without showing it a second time (held while a question
    /// waits).
    fn resend_auto(&mut self, cx: &mut Context<Self>) {
        if self.open_question().is_some() {
            if let Some(auto) = self.auto.as_mut() {
                auto.held = true;
                auto.retry_at_turn_end = false;
            }
            return;
        }
        let Some(auto) = self.auto.as_mut() else { return };
        auto.retried = true;
        auto.retry_at_turn_end = false;
        let text = auto.text.clone();
        let Some(tx) = &self.commands else { return };
        if tx.try_send(SessionCommand::Prompt(text)).is_ok() {
            self.status = Status::Working;
            self.inflight += 1;
            cx.notify();
        }
    }

    /// Shows a note in the transcript (Botabot's own, not the agent's).
    pub fn note(&mut self, text: String, cx: &mut Context<Self>) {
        self.push(Entry::Notice(text), cx);
    }

    pub fn interrupt(&mut self, cx: &mut Context<Self>) {
        if !self.is_running() && self.open_question().is_some() {
            self.start(cx);
        }
        let open = self.open_question().and_then(|i| self.card(i)).map(|c| c.parked.clone());
        if let Some(tx) = &self.commands {
            // A parked question has no turn running: cancel its task.
            let command = match open {
                Some(parked) => SessionCommand::CancelQuestion { parked, dismiss: false },
                None => SessionCommand::Interrupt,
            };
            let _ = tx.try_send(command);
            self.push(Entry::Notice("Interrupt requested".into()), cx);
        }
    }

    /// The transcript index of the question card still waiting for an answer, if any.
    pub fn open_question(&self) -> Option<usize> {
        self.transcript
            .iter()
            .rposition(|e| matches!(e, Entry::Question(c) if matches!(c.state, CardState::Open | CardState::Sending)))
    }

    fn card(&self, ix: usize) -> Option<&QuestionCard> {
        match self.transcript.get(ix) {
            Some(Entry::Question(card)) => Some(card),
            _ => None,
        }
    }

    /// Where the card for request `key` is now (history loading moves cards, so buttons name
    /// their card by key, not position).
    fn card_ix(&self, key: &str) -> Option<usize> {
        self.transcript.iter().rposition(|e| matches!(e, Entry::Question(c) if c.parked.key() == key))
    }

    /// Changes the open card for `key` (a pick, "Other…").
    pub fn edit_card(&mut self, key: &str, cx: &mut Context<Self>, edit: impl FnOnce(&mut QuestionCard)) {
        if let Some(ix) = self.card_ix(key)
            && let Some(Entry::Question(card)) = self.transcript.get_mut(ix)
            && card.state == CardState::Open
        {
            edit(card);
            cx.notify();
        }
    }

    /// Closes the card for `key` here, whatever kagent says: its task is cancelled if it can be
    /// and forgotten either way, so a dead card never blocks the conversation.
    pub fn dismiss_card(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(ix) = self.card_ix(key) else { return };
        let Some(Entry::Question(card)) = self.transcript.get_mut(ix) else { return };
        card.state = CardState::Closed;
        let parked = card.parked.clone();
        // A restored conversation may not have its backend running yet: start it so the cancel
        // reaches kagent, as `interrupt` does; otherwise the task stays parked.
        if !self.is_running() {
            self.start(cx);
        }
        if let Some(tx) = &self.commands {
            let _ = tx.try_send(SessionCommand::CancelQuestion { parked, dismiss: true });
        }
        self.status = settled(self.status, self.open_question().is_some(), self.inflight);
        self.release_auto(cx);
        cx.notify();
    }

    /// Signed out: every question card goes (the next person never sees or answers it), and the
    /// session forgets the parked task.
    pub fn forget_questions(&mut self, cx: &mut Context<Self>) {
        let keep: Vec<bool> = self.transcript.iter().map(|e| !matches!(e, Entry::Question(_))).collect();
        if keep.iter().all(|k| *k) {
            return;
        }
        let mut k = keep.iter();
        self.transcript.retain(|_| *k.next().unwrap());
        let mut k = keep.iter();
        self.times.retain(|_| *k.next().unwrap_or(&true));
        if let Some(tx) = &self.commands {
            let _ = tx.try_send(SessionCommand::ForgetQuestions);
        }
        self.auto = None;
        self.status = settled(self.status, false, self.inflight);
        cx.notify();
    }

    /// Sends the answer on the card for `key`: its picks and "Other…" texts for a question, or
    /// `approve` for a tool approval. A card that can't be answered says why.
    pub fn answer_card(&mut self, key: &str, others: Vec<String>, approve: Option<bool>, cx: &mut Context<Self>) {
        let Some(ix) = self.card_ix(key) else { return };
        let Some(Entry::Question(card)) = self.transcript.get(ix) else { return };
        if card.state != CardState::Open {
            return;
        }
        let response = match (&card.parked.request, approve) {
            (Request::Approve { tools, .. }, Some(approved)) => {
                Some(hitl::Response::Approve { ids: tools.iter().map(|t| t.id.clone()).collect(), approved })
            }
            (Request::Ask { .. }, None) => card.response(&others),
            _ => None,
        };
        let Some(response) = response else { return };
        let parked = card.parked.clone();
        let checked = hitl::validate(&parked.request, &response);
        if !self.is_running() {
            self.start(cx);
        }
        let Some(Entry::Question(card)) = self.transcript.get_mut(ix) else { return };
        if let Err(e) = checked {
            card.error = Some(e);
            cx.notify();
            return;
        }
        let Some(tx) = &self.commands else { return };
        card.answer = Some(hitl::summary(&parked, &response));
        if tx.try_send(SessionCommand::Answer { parked, response }).is_ok() {
            card.state = CardState::Sending;
            card.error = None;
            self.status = Status::Working;
            self.inflight += 1;
        }
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    pub fn answer_permission(&mut self, allow: bool, cx: &mut Context<Self>) {
        let Some(req) = self.pending.pop_front() else { return };
        if let Some(tx) = &self.commands {
            let _ = tx.try_send(SessionCommand::Permission {
                request_id: req.request_id,
                allow,
                input: req.input,
            });
        }
        if !allow {
            self.push(Entry::Notice(format!("Denied {}", req.tool_name)), cx);
        }
        self.status = if self.pending.is_empty() { Status::Working } else { Status::NeedsInput };
        cx.notify();
    }

    fn push(&mut self, entry: Entry, cx: &mut Context<Self>) {
        self.transcript.push(entry);
        self.times.push(SystemTime::now());
        self.last_activity = Instant::now();
        self.unread = true;
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn apply(&mut self, ev: SessionEvent, cx: &mut Context<Self>) {
        match ev {
            SessionEvent::Started { session_id, model } => {
                if model.is_some() {
                    self.model = model;
                }
                if let Some(id) = session_id {
                    self.set_resume_id(id, cx);
                }
                cx.notify();
            }
            SessionEvent::SessionId(id) => self.set_resume_id(id, cx),
            SessionEvent::UserPrompt(text) => self.push(Entry::User(text), cx),
            SessionEvent::At(_) => {}
            SessionEvent::AssistantText(text) => self.push(Entry::Assistant(text), cx),
            SessionEvent::AssistantChunk(text) => match self.transcript.last_mut() {
                Some(Entry::Assistant(reply)) => {
                    reply.push_str(&text);
                    self.last_activity = Instant::now();
                    self.unread = true;
                    self.scroll.scroll_to_bottom();
                    cx.notify();
                }
                _ => self.push(Entry::Assistant(text), cx),
            },
            SessionEvent::ToolUse { id, name, input } => {
                self.push(tool_entry(id, &name, &input), cx);
                self.resolve_charts(cx);
            }
            SessionEvent::ToolResult { id, is_error, text } => {
                let slot = self.transcript.iter_mut().rev().find(|e| matches!(e, Entry::Tool { id: tid, .. } if *tid == id));
                match slot {
                    Some(entry) => settle_tool(entry, is_error, text),
                    None if is_error => {
                        self.transcript.push(Entry::Error(text));
                        self.times.push(SystemTime::now());
                    }
                    None => {}
                }
                self.scroll.scroll_to_bottom();
                cx.notify();
            }
            SessionEvent::PermissionRequest { request_id, tool_name, input, description } => {
                let summary = summarize_input(&input);
                self.pending.push_back(PermissionRequest { request_id, tool_name, input, summary, description });
                self.status = Status::NeedsInput;
                self.unread = true;
                self.scroll.scroll_to_bottom();
                cx.notify();
            }
            SessionEvent::Question(parked) => {
                let key = parked.key();
                let known = self.transcript.iter_mut().rev().find_map(|e| match e {
                    Entry::Question(c) if c.parked.key() == key => Some(c),
                    _ => None,
                });
                match known {
                    Some(card) => card.state = CardState::Open,
                    None => self.push(Entry::Question(QuestionCard::new(parked)), cx),
                }
                self.unread = true;
                cx.notify();
            }
            SessionEvent::QuestionAnswered { parked, answer } => {
                let mut card = QuestionCard::new(parked);
                card.state = CardState::Answered;
                card.answer = Some(answer);
                self.push(Entry::Question(card), cx);
            }
            SessionEvent::QuestionUpdate { key, state } => {
                for e in self.transcript.iter_mut().rev() {
                    if let Entry::Question(card) = e
                        && card.parked.key() == key
                    {
                        card.state = match state {
                            QuestionState::Open => CardState::Open,
                            QuestionState::Answered => CardState::Answered,
                            QuestionState::Closed => CardState::Closed,
                        };
                        if state == QuestionState::Open {
                            card.error = Some("kagent didn't take the answer (see the error below); try again, Interrupt, or Dismiss.".into());
                        }
                        break;
                    }
                }
                self.status = settled(self.status, self.open_question().is_some(), self.inflight);
                self.release_auto(cx);
                cx.notify();
            }
            SessionEvent::Notice(text) => self.push(Entry::Notice(text), cx),
            SessionEvent::Stderr(text) if self.auto.is_some() && is_conflict(&text) => {
                log::debug!("[{}] auto message refused while a turn runs: {text}", self.config.name);
                if let Some(auto) = self.auto.as_mut() {
                    auto.swallow_finish = true;
                }
            }
            SessionEvent::Stderr(text) => {
                log::debug!("[{}] {text}", self.config.name);
                // CLI stderr is mostly noise; surface only things that look like problems.
                let lower = text.to_lowercase();
                if lower.contains("error") || lower.contains("failed") || lower.contains("could not") {
                    self.push(Entry::Error(text), cx);
                }
            }
            SessionEvent::TurnFinished { is_error: true, .. } if self.auto.as_ref().is_some_and(|a| a.swallow_finish) => {
                // The refused auto message's own end: nothing to show, the other turn goes on.
                self.inflight = self.inflight.saturating_sub(1);
                self.status = if self.inflight > 0 { Status::Working } else { Status::Idle };
                let auto = self.auto.as_mut().expect("checked above");
                auto.swallow_finish = false;
                if auto.retried {
                    self.auto = None;
                } else if self.inflight > 0 {
                    auto.retry_at_turn_end = true;
                } else {
                    // The running turn isn't one this app streams: try again shortly.
                    self._retry = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(AUTO_RETRY).await;
                        let _ = this.update(cx, |s, cx| s.resend_auto(cx));
                    }));
                }
                cx.notify();
            }
            SessionEvent::TurnFinished { is_error, cost_usd, duration_ms } => {
                self.inflight = self.inflight.saturating_sub(1);
                let resend = match self.auto.as_ref().map(|a| (a.retry_at_turn_end, a.held)) {
                    Some((true, _)) => true,
                    Some((false, false)) if self.inflight == 0 => {
                        self.auto = None;
                        false
                    }
                    _ => false,
                };
                // The CLI reports cumulative cost for the process, the bridge too.
                if let Some(c) = cost_usd {
                    self.cost_usd = self.cost_usd.max(c);
                }
                self.turns += 1;
                self.pending.clear();
                self.status = settled(if is_error { Status::Error } else { Status::Idle }, self.open_question().is_some(), self.inflight);
                self.push(Entry::TurnEnd { is_error, cost_usd, duration_ms }, cx);
                if resend {
                    // The turn that refused Botabot's message is over: send it again.
                    self.resend_auto(cx);
                } else {
                    self.release_auto(cx);
                }
            }
            SessionEvent::Exited(code) => {
                self.commands = None;
                self.pending.clear();
                let was_stopped = self.status == Status::Stopped;
                self.status = match code {
                    Some(0) | None if was_stopped => Status::Stopped,
                    Some(0) => Status::Stopped,
                    _ => Status::Error,
                };
                self.push(Entry::Notice(match code {
                    Some(c) => format!("Process exited with code {c}"),
                    None => "Process exited".into(),
                }), cx);
            }
        }
    }

    fn set_resume_id(&mut self, id: String, cx: &mut Context<Self>) {
        if self.config.resume.as_deref() != Some(id.as_str()) {
            self.config.resume = Some(id);
            cx.emit(ConfigChanged);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(tx) = self.commands.take() {
            let _ = tx.try_send(SessionCommand::Stop);
        }
    }
}

/// A status after a turn or a card changed: waiting for your answer while a question card is
/// open and nothing runs; once it isn't, "waiting for your answer" becomes working or idle.
pub fn settled(status: Status, question_open: bool, inflight: u32) -> Status {
    if question_open && inflight == 0 {
        Status::Asked
    } else if status == Status::Asked {
        if inflight > 0 { Status::Working } else { Status::Idle }
    } else {
        status
    }
}

/// When the person or the agent last said something: Botabot's own notices (started, resumed,
/// denied) don't count, so an agent that just joined hasn't spoken yet.
pub fn last_turn(transcript: &[Entry], times: &[std::time::SystemTime]) -> Option<std::time::SystemTime> {
    transcript
        .iter()
        .zip(times)
        .rev()
        .find(|(e, _)| matches!(e, Entry::User(_) | Entry::Assistant(_)))
        .map(|(_, t)| *t)
}

/// A plain-words activity for an agent step: what it is doing ("Reading your email"), not which
/// tool it called. Tool names arrive however kagent prefixes them (`delegate__ask_agent`,
/// `mcp__tools__web_search_exa`), so only the last part counts. None when there's no good phrase.
pub fn activity(name: &str, input: &Value) -> Option<&'static str> {
    let tool = name.rsplit("__").next().unwrap_or(name);
    if tool == "ask_agent" {
        let agent = input.get("agent").and_then(Value::as_str).unwrap_or_default();
        return Some(match agent.rsplit('/').next().unwrap_or(agent) {
            "mail" | "mail-probe" => "Reading your email",
            "forge" | "coder" | "coder-worker" => "Writing code",
            "linear" => "Checking Linear",
            _ => "Checking with another agent",
        });
    }
    Some(match tool {
        "list_messages" | "get_message" => "Reading your email",
        "search_messages" => "Searching your email",
        "web_search_exa" => "Searching the web",
        "web_fetch_exa" | "crawling_exa" => "Reading a web page",
        t if LINEAR_READS.contains(&t) => "Checking Linear",
        t if LINEAR_WRITES.contains(&t) => "Updating Linear",
        _ if name.starts_with(LINEAR_PREFIX) => "Using Linear",
        t if t.starts_with("polygon_") => "Looking up market data",
        t if crate::chart_view::is_show_chart(t) => "Showing a chart",
        "Read" => "Reading a file",
        "Edit" | "Write" | "MultiEdit" => "Editing a file",
        "Grep" | "Glob" => "Searching files",
        "Bash" => "Running a command",
        "WebSearch" => "Searching the web",
        "WebFetch" => "Reading a web page",
        _ => return None,
    })
}

/// Forge's progress phrases while a step runs, by the phase Forge is really in (the step's own
/// tool), rotated within that phase by `tick` (the app passes a clock that moves every few
/// seconds). Starting out and reading: stoking and smelting; editing: hammering, folding,
/// shaping; a command or build: quenching; tests: tempering; committing, pushing, opening a pull
/// request: polishing. The assistant's handoff to Forge only says it's forging: the app sees
/// nothing of Forge's phase mid-call, so it claims none. None for any other step. Finished
/// steps keep their plain titles ("Forged" for a handoff; a failure says so in plain words).
#[cfg(test)]
pub fn forge_phrase(name: &str, input: &Value, tick: u64) -> Option<&'static str> {
    forge_phrases(name, input).map(|p| rotate(p, tick))
}

/// One of `phrases` for clock `tick`.
pub fn rotate(phrases: &[&'static str], tick: u64) -> &'static str {
    phrases[(tick % phrases.len().max(1) as u64) as usize]
}

/// The phrases [`forge_phrase`] rotates through for this step.
pub fn forge_phrases(name: &str, input: &Value) -> Option<&'static [&'static str]> {
    let tool = name.rsplit("__").next().unwrap_or(name);
    let phrases: &'static [&'static str] = match tool {
        "ask_agent" => {
            forge_handoff(name, input)?;
            &["Forging…"]
        }
        "Read" | "Grep" | "Glob" | "LS" => &["Stoking the forge…", "Smelting the ore…"],
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => &["Hammering…", "Folding the steel…", "Shaping…"],
        "Bash" => {
            let command = input.get("command").and_then(Value::as_str).unwrap_or_default();
            if runs_tests(command) {
                &["Tempering…"]
            } else if finishes(command) {
                &["Polishing…"]
            } else {
                &["Quenching…"]
            }
        }
        _ => return None,
    };
    Some(phrases)
}

/// Whether a shell command runs tests (npm/yarn/pnpm test, vitest, jest, pytest, cargo/go test).
fn runs_tests(command: &str) -> bool {
    let words: Vec<&str> = command.split(|c: char| c.is_whitespace() || c == ';' || c == '&' || c == '|').filter(|w| !w.is_empty()).collect();
    words.windows(2).any(|w| matches!(w[0], "npm" | "yarn" | "pnpm" | "cargo" | "go") && w[1] == "test")
        || words.windows(3).any(|w| matches!(w[0], "npm" | "yarn" | "pnpm") && w[1] == "run" && w[2] == "test")
        || words.iter().any(|w| matches!(*w, "vitest" | "jest" | "pytest"))
}

/// Whether a shell command finishes the work off: a commit, a push, a pull request.
fn finishes(command: &str) -> bool {
    command.contains("git commit") || command.contains("git push") || command.contains("/pulls")
}

/// A delegation step's detail line: the first line of the task the assistant handed over, kept
/// so the step still says exactly what was asked. None for every other tool.
pub fn tool_label(name: &str, input: &Value) -> Option<String> {
    if !name.ends_with("ask_agent") {
        return None;
    }
    let task = input.get("task").and_then(Value::as_str).unwrap_or_default();
    Some(truncate(task.lines().next().unwrap_or(task), 160))
}

/// How a tool call is shown: a plain-words activity as the title ("Reading your email",
/// "Searching the web") with what exactly was asked or looked up as the detail. The coder handoff
/// (Claude Code's `Agent` tool) reads "Writing code"; tools with no phrase keep their own name.
pub fn tool_display(name: &str, input: &Value) -> (String, String) {
    if let Some(task) = tool_label(name, input) {
        let title = activity(name, input).unwrap_or("Checking with another agent");
        return (title.to_owned(), task);
    }
    if crate::chart_view::is_show_chart(name) {
        // The chart's own title; the arguments are the chart, not a line of text.
        let title = input.get("title").and_then(Value::as_str).map(chart_spec::sanitize).unwrap_or_default();
        return ("Showing a chart".to_owned(), truncate(&title, 80));
    }
    if legacy_coder(name, input) {
        let task = input.get("description").or_else(|| input.get("prompt")).and_then(Value::as_str).unwrap_or_default();
        return ("Writing code".to_owned(), truncate(task.lines().next().unwrap_or(task), 160));
    }
    let title = activity(name, input).map(str::to_owned).unwrap_or_else(|| name.to_owned());
    (title, summarize_input(input))
}

/// One-line, human-friendly summary of a tool input.
pub fn summarize_input(input: &Value) -> String {
    for key in ["command", "file_path", "path", "pattern", "url", "query", "description", "prompt", "skill"] {
        if let Some(s) = input.get(key).and_then(Value::as_str) {
            return truncate(s.lines().next().unwrap_or(s), 160);
        }
    }
    match input {
        Value::Null => String::new(),
        other => truncate(&other.to_string(), 160),
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut t: String = s.chars().take(max).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn last_turn_ignores_notices() {
        use std::time::{Duration, SystemTime};
        let t = |n| SystemTime::UNIX_EPOCH + Duration::from_secs(n);
        let transcript = vec![Entry::User("hi".into()), Entry::Assistant("hello".into()), Entry::Notice("Resumed kagent session".into())];
        assert_eq!(last_turn(&transcript, &[t(1), t(2), t(3)]), Some(t(2)));
        assert_eq!(last_turn(&[Entry::Notice("Started kagent session".into())], &[t(5)]), None);
    }

    #[test]
    fn subagent_call_is_a_coding_card() {
        let handoff = json!({"description": "Create and run hello.sh", "prompt": "Create the file…", "subagent_type": "coder"});
        assert_eq!(tool_display("Agent", &handoff), ("Writing code".to_owned(), "Create and run hello.sh".to_owned()));
        let bash = json!({"command": "ls -la"});
        assert_eq!(tool_display("Bash", &bash), ("Running a command".to_owned(), summarize_input(&bash)));
    }

    #[test]
    fn delegation_reads_as_what_the_agent_is_doing() {
        let input = json!({"agent": "kagent/mail", "task": "what did Dana send?\nmore"});
        let want = ("Reading your email".to_owned(), "what did Dana send?".to_owned());
        assert_eq!(tool_display("ask_agent", &input), want);
        assert_eq!(tool_display("delegate__ask_agent", &input), want);
        let other = json!({"agent": "kagent/k8s", "task": "list pods"});
        assert_eq!(tool_display("ask_agent", &other).0, "Checking with another agent");
        assert_eq!(tool_label("Bash", &json!({"command": "ls"})), None);
    }

    /// The coder conversations a transcript's steps link to, once each, in order: their held calls
    /// are shown in this conversation.
    #[test]
    fn child_contexts_lists_linked_conversations() {
        let input = json!({"agent": "kagent/forge", "task": "x"});
        let done = |ctx: &str| {
            let mut e = tool_entry("t".into(), "ask_agent", &input);
            settle_tool(&mut e, false, json!({"answer": "ok", "context_id": ctx}).to_string());
            e
        };
        let running = tool_entry("t".into(), "ask_agent", &input);
        let other = tool_entry("t".into(), "Bash", &json!({"command": "ls"}));
        let t = vec![done("c-1"), running, other, done("c-2"), done("c-1")];
        assert_eq!(child_contexts(&t), ["c-1", "c-2"]);
        assert!(child_contexts(&[]).is_empty());
    }

    /// A chart reference may load only from these: the coder conversations this transcript's
    /// handoffs started (delegate-mcp's context_id), with their agent; mail's never.
    #[test]
    fn child_agents_are_the_handoffs_children() {
        let input = json!({"agent": "kagent/forge", "task": "x"});
        let done = |ctx: &str| {
            let mut e = tool_entry("t".into(), "ask_agent", &input);
            settle_tool(&mut e, false, json!({"answer": "ok", "context_id": ctx}).to_string());
            e
        };
        let mut mail = tool_entry("m".into(), "ask_agent", &json!({"agent": "kagent/mail", "task": "x"}));
        settle_tool(&mut mail, false, json!({"answer": "ok", "context_id": "m-1"}).to_string());
        // A chart step whose ref names a conversation is not a child by that.
        let chart = tool_entry("s".into(), "mcp__charts__show_chart", &json!({"ref": {"conversation": "x-1", "call": "k"}}));
        let t = vec![done("c-1"), mail, chart, done("c-2"), done("c-1")];
        let want = [("c-1".to_string(), "kagent/forge".to_string()), ("c-2".to_string(), "kagent/forge".to_string())];
        assert_eq!(child_agents(&t), want);
    }

    /// A ref may load only what delegate-mcp offered: its own `chart:` lines for that handoff's
    /// child, never a quoted line the coder's model wrote, nor one naming another conversation.
    #[test]
    fn a_failed_chart_load_is_tried_once_more() {
        assert_eq!(chart_load_retry(1), Some(std::time::Duration::from_secs(3)));
        assert_eq!(chart_load_retry(2), None);
    }

    #[test]
    fn offered_charts_are_delegate_mcps_own_lines() {
        let input = json!({"agent": "kagent/forge", "task": "x"});
        let mut e = tool_entry("t".into(), "ask_agent", &input);
        let answer = "Made it.\n(quoted) chart: {\"conversation\":\"c-1\",\"call\":\"old\"}\nchart: {\"conversation\":\"c-9\",\"call\":\"k9\"}\n\nchart: {\"conversation\":\"c-1\",\"call\":\"toolu_1\"}";
        settle_tool(&mut e, false, json!({"answer": answer, "context_id": "c-1"}).to_string());
        let mut mail = tool_entry("m".into(), "ask_agent", &json!({"agent": "kagent/mail", "task": "x"}));
        settle_tool(&mut mail, false, json!({"answer": "chart: {\"conversation\":\"m-1\",\"call\":\"k\"}", "context_id": "m-1"}).to_string());
        assert_eq!(offered_charts(&[e, mail]), [("c-1".to_string(), "kagent/forge".to_string(), "toolu_1".to_string())]);
    }

    /// A handoff to the coder reads "Writing code" while it runs and settles on what really
    /// happened; its answer's context id becomes the link to the coder's own conversation.
    #[test]
    fn forge_step_settles_with_a_link() {
        let input = json!({"agent": "kagent/forge", "task": "Write hello.sh\nand run it"});
        let mut e = tool_entry("t1".into(), "delegate__ask_agent", &input);
        let Entry::Tool { name, summary, step, .. } = &e else { panic!() };
        assert_eq!((name.as_str(), summary.as_str()), ("Writing code", "Write hello.sh"));
        assert_eq!(step.child_agent.as_deref(), Some("kagent/forge"));
        let answer = json!({"agent": "kagent/forge", "answer": "done", "context_id": "01a2-ctx", "note": "x"}).to_string();
        settle_tool(&mut e, false, answer.clone());
        let Entry::Tool { name, result, step, .. } = &e else { panic!() };
        assert_eq!(name, "Forged");
        assert_eq!(result.as_ref().map(|r| r.1.as_str()), Some(answer.as_str()));
        assert_eq!(step.child.as_deref(), Some("01a2-ctx"));

        // Still running at the timeout: the link still opens its conversation.
        let mut e = tool_entry("t2".into(), "ask_agent", &input);
        settle_tool(&mut e, false, json!({"error": "forge is still working; open its conversation (c-9)", "agent": "kagent/forge", "context_id": "c-9"}).to_string());
        let Entry::Tool { name, step, .. } = &e else { panic!() };
        assert_eq!((name.as_str(), step.child.as_deref()), ("Forge is still working", Some("c-9")));
        // Refused or failed: never "Wrote code"; a question for the person says so.
        for (text, is_error, want) in [
            (json!({"error": "I can't ask kagent/forge"}).to_string(), false, "Couldn't finish the code"),
            ("boom".to_owned(), true, "Couldn't finish the code"),
            (json!({"answer": "forge needed an answer", "needs_input": true, "context_id": "c"}).to_string(), false, "Forge has a question"),
        ] {
            let mut e = tool_entry("t".into(), "ask_agent", &input);
            settle_tool(&mut e, is_error, text);
            let Entry::Tool { name, .. } = &e else { panic!() };
            assert_eq!(name, want);
        }
        // A context id that isn't plainly an id isn't linked; mail's steps have no link.
        let mut e = tool_entry("t".into(), "ask_agent", &input);
        settle_tool(&mut e, false, json!({"answer": "x", "context_id": "../evil"}).to_string());
        assert!(matches!(&e, Entry::Tool { step, .. } if step.child.is_none()));
        let mut e = tool_entry("t".into(), "ask_agent", &json!({"agent": "kagent/mail", "task": "x"}));
        settle_tool(&mut e, false, json!({"answer": "x", "context_id": "c"}).to_string());
        assert!(matches!(&e, Entry::Tool { name, step, .. } if name == "Reading your email" && step.child.is_none()));
    }

    /// Old transcripts handed work to Forge under its old name, kagent/coder: the step still reads
    /// as Forge's and links the old conversation with the agent it was with (kagent still serves
    /// a removed agent's turns), so its charts and its read-only view load from there.
    #[test]
    fn an_old_coder_handoff_is_forges_and_links_its_conversation() {
        let input = json!({"agent": "kagent/coder", "task": "Write hello.sh"});
        let mut e = tool_entry("t".into(), "delegate__ask_agent", &input);
        let Entry::Tool { name, step, .. } = &e else { panic!() };
        assert_eq!((name.as_str(), step.child_agent.as_deref(), step.activity), ("Writing code", Some("kagent/coder"), Some("Writing code")));
        let answer = "done\nchart: {\"conversation\":\"c-old\",\"call\":\"toolu_1\"}";
        settle_tool(&mut e, false, json!({"answer": answer, "context_id": "c-old"}).to_string());
        let Entry::Tool { name, step, .. } = &e else { panic!() };
        assert_eq!((name.as_str(), step.child.as_deref()), ("Forged", Some("c-old")));
        assert_eq!(offered_charts(&[e]), [("c-old".to_string(), "kagent/coder".to_string(), "toolu_1".to_string())]);
        let mut e = tool_entry("t".into(), "ask_agent", &input);
        settle_tool(&mut e, false, json!({"answer": "?", "needs_input": true, "context_id": "c"}).to_string());
        assert!(matches!(&e, Entry::Tool { name, .. } if name == "Forge has a question"));
    }

    /// Forge's steps while they run: a forge phrase for the phase Forge is really in, rotating
    /// within that phase only; nothing for other tools, other agents' steps or a finished step.
    #[test]
    fn forge_phrases_follow_the_real_phase() {
        let rot = |name: &str, input: Value| (0..6).map(|t| forge_phrase(name, &input, t)).collect::<Vec<_>>();
        let set = |v: Vec<Option<&'static str>>| { let mut v: Vec<_> = v.into_iter().flatten().collect(); v.sort(); v.dedup(); v };
        assert_eq!(set(rot("Read", json!({"file_path": "a.ts"}))), ["Smelting the ore…", "Stoking the forge…"]);
        assert_eq!(set(rot("Grep", json!({}))), ["Smelting the ore…", "Stoking the forge…"]);
        assert_eq!(set(rot("Edit", json!({}))), ["Folding the steel…", "Hammering…", "Shaping…"]);
        assert_eq!(set(rot("Write", json!({}))), ["Folding the steel…", "Hammering…", "Shaping…"]);
        assert_eq!(set(rot("Bash", json!({"command": "nix develop --command npm run build"}))), ["Quenching…"]);
        for c in ["npm test", "cd app && npm run test", "npx vitest run", "cargo test -q", "python3 -m pytest", "go test ./..."] {
            assert_eq!(set(rot("Bash", json!({"command": c}))), ["Tempering…"], "{c}");
        }
        for c in ["git commit -m x", "git push origin feature", "curl -X POST http://git.agentgateway-system.svc.cluster.local:8080/api/repos/o/r/pulls"] {
            assert_eq!(set(rot("Bash", json!({"command": c}))), ["Polishing…"], "{c}");
        }
        // It rotates: consecutive ticks differ where the phase has more than one phrase.
        assert_ne!(forge_phrase("Edit", &json!({}), 0), forge_phrase("Edit", &json!({}), 1));
        // The handoff to Forge (from the assistant): the app can't see Forge's phase mid-call, so
        // it claims none, only that Forge is forging.
        for agent in ["kagent/forge", "kagent/coder"] {
            assert_eq!(set(rot("delegate__ask_agent", json!({"agent": agent, "task": "x"}))), ["Forging…"]);
        }
        assert_eq!(forge_phrase("ask_agent", &json!({"agent": "kagent/mail", "task": "x"}), 0), None);
        assert_eq!(forge_phrase("web_search_exa", &json!({}), 0), None);
    }

    /// Done is themed ("Forged"); anything that went wrong keeps its plain words.
    #[test]
    fn a_finished_handoff_is_forged_and_a_failure_says_so_plainly() {
        let input = json!({"agent": "kagent/forge", "task": "x"});
        let mut e = tool_entry("t".into(), "ask_agent", &input);
        settle_tool(&mut e, false, json!({"answer": "ok", "context_id": "c"}).to_string());
        assert!(matches!(&e, Entry::Tool { name, .. } if name == "Forged"));
        let mut e = tool_entry("t".into(), "ask_agent", &input);
        settle_tool(&mut e, true, "boom".into());
        assert!(matches!(&e, Entry::Tool { name, .. } if name == "Couldn't finish the code"));
    }

    #[test]
    fn show_chart_is_a_chart_step() {
        let args = json!({"type":"bar","title":"Quarterly return\u{200b}","x":{"kind":"category"},"y":{"format":"percent"},
            "series":[{"name":"MDY","points":[["Q1",0.031]]}]});
        for name in ["mcp__charts__show_chart", "charts_show_chart", "show_chart"] {
            let Entry::Tool { name: title, summary, step, .. } = tool_entry("t".into(), name, &args) else { panic!() };
            assert_eq!((title.as_str(), summary.as_str(), step.activity), ("Showing a chart", "Quarterly return", Some("Showing a chart")));
            assert!(matches!(step.chart.as_deref(), Some(crate::chart_view::ChartStep::Drawn(_))), "{name}");
            assert_eq!(step.account, None);
        }
        let Entry::Tool { step, .. } = tool_entry("t".into(), "show_chart", &json!({"title": 5})) else { panic!() };
        assert!(matches!(step.chart.as_deref(), Some(crate::chart_view::ChartStep::Fallback(_))));
        let Entry::Tool { step, .. } = tool_entry("t".into(), "Bash", &json!({"command": "ls"})) else { panic!() };
        assert!(step.chart.is_none());
    }

    #[test]
    fn steps_know_their_activity_agent_and_account() {
        let step = |name: &str, input: Value| match tool_entry("t".into(), name, &input) {
            Entry::Tool { step, .. } => step,
            _ => unreachable!(),
        };
        let mail = step("delegate__ask_agent", json!({"agent": "kagent/mail", "task": "x"}));
        assert_eq!((mail.activity, mail.agent.as_deref(), mail.account), (Some("Reading your email"), Some("kagent/mail"), Some("Microsoft 365")));
        let forge = step("ask_agent", json!({"agent": "kagent/forge", "task": "x"}));
        // Handing work to Forge isn't GitHub: only its own steps that reach it are.
        assert_eq!((forge.activity, forge.account), (Some("Writing code"), None));
        let legacy = step("Agent", json!({"subagent_type": "coder", "description": "x"}));
        assert_eq!((legacy.activity, legacy.agent, legacy.account), (Some("Writing code"), None, None));
        assert_eq!(step("save_issue", json!({})).account, Some("Linear"));
        assert_eq!(step("mcp__linear__CreateIssue", json!({})).account, Some("Linear"));
        assert_eq!(step("ListTeams", json!({})).account, Some("Linear"));
        assert_eq!(step("mcp__linear__SomeNewTool", json!({})).account, Some("Linear"));
        assert_eq!(step("mcp__ms__search_messages", json!({})).account, Some("Microsoft 365"));
        let bash = |c: &str| step("Bash", json!({"command": c})).account;
        for c in [
            "git push origin main",
            "cd /data/workspace/app && git push -u origin feature",
            "git -C /data/workspace/app fetch",
            "git clone https://github.com/elevatdTraining/app /data/workspace/app",
            r#"bash -c "cd app && git push origin fix""#,
            "GIT_TERMINAL_PROMPT=0 git fetch",
            r#"curl -s -X POST -H "X-Botabot-Actor: placeholder" http://git.agentgateway-system.svc.cluster.local:8080/api/repos/o/r/pulls -d '{}'"#,
        ] {
            assert_eq!(bash(c), Some("GitHub"), "{c}");
        }
        for c in ["ls", "echo git push", "echo 'run git push later'", r#"bash -c "git status""#, "git status", "git commit -m 'x'", "git config --global user.name x", "echo https://github.com/x", "python3 -c 'print(6*7)'"] {
            assert_eq!(bash(c), None, "{c}");
        }
        let unknown = step("some_new_tool", json!({}));
        assert_eq!((unknown.activity, unknown.agent, unknown.account), (None, None, None));
    }

    #[test]
    fn tools_read_as_plain_activities() {
        let q = json!({"query": "AAPL earnings"});
        assert_eq!(tool_display("mcp__tools__web_search_exa", &q), ("Searching the web".to_owned(), "AAPL earnings".to_owned()));
        assert_eq!(tool_display("save_issue", &json!({})).0, "Updating Linear");
        assert_eq!(tool_display("list_issues", &json!({})).0, "Checking Linear");
        for t in ["CreateIssue", "UpdateIssue", "mcp__linear__PostComment"] {
            assert_eq!(tool_display(t, &json!({})).0, "Updating Linear", "{t}");
        }
        assert_eq!(tool_display("mcp__linear__ListIssues", &json!({})).0, "Checking Linear");
        assert_eq!(tool_display("DeleteIssue", &json!({})).0, "DeleteIssue");
        assert_eq!(tool_display("mcp__linear__RetrieveEntities", &json!({})).0, "Checking Linear");
        assert_eq!(tool_display("mcp__linear__SomeNewTool", &json!({})).0, "Using Linear");
        assert_eq!(tool_display("search_messages", &json!({})).0, "Searching your email");
        assert_eq!(tool_display("polygon_daily_bars", &json!({})).0, "Looking up market data");
        assert_eq!(tool_display("some_new_tool", &json!({})).0, "some_new_tool");
    }

    fn ask_card() -> QuestionCard {
        let q = |text: &str, multiple| hitl::Question {
            text: text.into(),
            raw: text.into(),
            choices: ["A", "B"].iter().map(|c| hitl::Choice { label: c.to_string(), value: c.to_string() }).collect(),
            multiple,
        };
        QuestionCard::new(Parked {
            task_id: "t1".into(),
            context_id: "c1".into(),
            request: Request::Ask { id: "r1".into(), questions: vec![q("one?", false), q("many?", true)] },
        })
    }

    /// Single choice keeps the latest pick and "Other…" replaces it; multiple toggles; the answer
    /// adds "Other…" text only when it's on and not blank.
    #[test]
    fn question_card_picks() {
        let mut card = ask_card();
        assert_eq!(card.state, CardState::Open);
        card.toggle(0, "A");
        card.toggle(0, "B");
        assert_eq!(card.picks[0], ["B"]);
        card.toggle_other(0);
        assert!(card.picks[0].is_empty() && card.other[0]);
        card.toggle(0, "A");
        assert_eq!(card.picks[0], ["A"]);
        assert!(!card.other[0], "a pick turns Other off on a single choice");
        card.toggle(1, "A");
        card.toggle(1, "B");
        card.toggle(1, "A");
        assert_eq!(card.picks[1], ["B"]);
        card.toggle_other(1);
        let r = card.response(&["ignored".into(), "  mine ".into()]).unwrap();
        assert_eq!(r, hitl::Response::Ask { id: "r1".into(), answers: vec![vec!["A".into()], vec!["B".into(), "mine".into()]] });
        let r = card.response(&[String::new(), "   ".into()]).unwrap();
        assert!(matches!(r, hitl::Response::Ask { ref answers, .. } if answers[1] == ["B"]));
        assert_eq!(card.parked.key(), "t1/r1");
    }

    /// "Waiting for your answer" while a card is open and nothing runs; working while its answer
    /// goes; back to idle (or as the turn ended) once it's settled.
    #[test]
    fn settled_status() {
        assert_eq!(settled(Status::Idle, true, 0), Status::Asked);
        assert_eq!(settled(Status::Error, true, 0), Status::Asked);
        assert_eq!(settled(Status::Asked, true, 1), Status::Working);
        assert_eq!(settled(Status::Asked, false, 0), Status::Idle);
        assert_eq!(settled(Status::Error, false, 0), Status::Error);
        assert_eq!(settled(Status::Working, false, 1), Status::Working);
    }

    #[test]
    fn a2a_resource_conflict_is_recognized() {
        assert!(is_conflict(r#"A2A error: {"code":-32004,"message":"resource conflict","data":{"reason":"UNSUPPORTED_OPERATION"}}"#));
        assert!(!is_conflict("A2A error: {\"code\":-32603,\"message\":\"internal\"}"));
        assert!(!is_conflict("could not load the agent card"));
    }
}
