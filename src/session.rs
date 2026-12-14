//! One managed agent session: its config, live transport, transcript and status.

use std::collections::VecDeque;
use std::time::{Instant, SystemTime};

use gpui::{Context, EventEmitter, ScrollHandle, Task};
use serde_json::Value;

use crate::backend::{self, BackendKind, SessionCommand, SessionConfig, SessionEvent};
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
            Status::Error => "error",
        }
    }
}

pub enum Entry {
    User(String),
    Assistant(String),
    Tool {
        id: String,
        name: String,
        summary: String,
        result: Option<(bool, String)>,
    },
    Notice(String),
    Error(String),
    TurnEnd {
        is_error: bool,
        cost_usd: Option<f64>,
        duration_ms: Option<u64>,
    },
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
        }
    }

    /// Replay a resumable session's earlier transcript: Claude Code's from its session file on
    /// disk, kagent's from the controller (which keeps every session's turns).
    pub fn load_history(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.config.resume.clone().filter(|s| !s.is_empty()) else { return };
        let config = self.config.clone();
        cx.spawn(async move |this, cx| {
            let (entries, source) = cx
                .background_executor()
                .spawn(async move {
                    if config.backend == BackendKind::Kagent {
                        match backend::kagent::load_history(&config) {
                            Ok(events) => (history::timed_entries_from_events(events, 400), "kagent"),
                            Err(e) => (
                                vec![(SystemTime::now(), Entry::Notice(format!("Couldn't load earlier messages from kagent: {e:#}")))],
                                "",
                            ),
                        }
                    } else {
                        let entries = history::load_transcript(&config.cwd, &id, 400);
                        (entries.into_iter().map(|e| (SystemTime::UNIX_EPOCH, e)).collect(), "disk")
                    }
                })
                .await;
            if entries.is_empty() {
                return;
            }
            let _ = this.update(cx, |s, cx| {
                let count = entries.len();
                let last = entries.last().map(|(t, _)| *t).unwrap_or(SystemTime::UNIX_EPOCH);
                let (mut times, mut merged): (Vec<SystemTime>, Vec<Entry>) = entries.into_iter().unzip();
                if !source.is_empty() {
                    merged.push(Entry::Notice(format!("— {count} earlier messages loaded from {source} —")));
                    times.push(last);
                }
                merged.append(&mut s.transcript);
                times.append(&mut s.times);
                s.transcript = merged;
                s.times = times;
                s.scroll.scroll_to_bottom();
                cx.notify();
            });
        })
        .detach();
    }

    pub fn is_running(&self) -> bool {
        self.commands.is_some()
    }

    pub fn start(&mut self, cx: &mut Context<Self>) {
        if self.is_running() {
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
    pub fn send_prompt_with(&mut self, shown: String, sent: String, cx: &mut Context<Self>) {
        if !self.is_running() {
            self.start(cx);
        }
        let Some(tx) = &self.commands else { return };
        if tx.try_send(SessionCommand::Prompt(sent)).is_ok() {
            self.status = Status::Working;
            self.push(Entry::User(shown), cx);
        }
    }

    /// Shows a note in the transcript (Botabot's own, not the agent's).
    pub fn note(&mut self, text: String, cx: &mut Context<Self>) {
        self.push(Entry::Notice(text), cx);
    }

    pub fn interrupt(&mut self, cx: &mut Context<Self>) {
        if let Some(tx) = &self.commands {
            let _ = tx.try_send(SessionCommand::Interrupt);
            self.push(Entry::Notice("Interrupt requested".into()), cx);
        }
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
                let (name, summary) = tool_display(&name, &input);
                self.push(Entry::Tool { id, name, summary, result: None }, cx);
            }
            SessionEvent::ToolResult { id, is_error, text } => {
                let slot = self.transcript.iter_mut().rev().find_map(|e| match e {
                    Entry::Tool { id: tid, result, .. } if *tid == id => Some(result),
                    _ => None,
                });
                match slot {
                    Some(result) => *result = Some((is_error, text)),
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
            SessionEvent::Notice(text) => self.push(Entry::Notice(text), cx),
            SessionEvent::Stderr(text) => {
                log::debug!("[{}] {text}", self.config.name);
                // CLI stderr is mostly noise; surface only things that look like problems.
                let lower = text.to_lowercase();
                if lower.contains("error") || lower.contains("failed") || lower.contains("could not") {
                    self.push(Entry::Error(text), cx);
                }
            }
            SessionEvent::TurnFinished { is_error, cost_usd, duration_ms } => {
                // The CLI reports cumulative cost for the process, the bridge too.
                if let Some(c) = cost_usd {
                    self.cost_usd = self.cost_usd.max(c);
                }
                self.turns += 1;
                self.pending.clear();
                self.status = if is_error { Status::Error } else { Status::Idle };
                self.push(Entry::TurnEnd { is_error, cost_usd, duration_ms }, cx);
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

/// A delegation step's label: `ask_agent` (however kagent prefixes the MCP tool's name) reads
/// "Asked <agent>: <first line of the task>". None for every other tool.
pub fn tool_label(name: &str, input: &Value) -> Option<String> {
    if !name.ends_with("ask_agent") {
        return None;
    }
    let agent = input.get("agent").and_then(Value::as_str).unwrap_or_default();
    let short = agent.rsplit('/').next().unwrap_or(agent);
    let task = input.get("task").and_then(Value::as_str).unwrap_or_default();
    Some(format!("Asked {short}: {}", truncate(task.lines().next().unwrap_or(task), 160)))
}

/// How a tool call is shown: the assistant's handoff to its coder subagent (Claude Code's `Agent`
/// tool) is a "Coding agent" card titled with the task, a handoff to another kagent agent
/// (`ask_agent`) reads "Asked <agent>: <task>"; anything else keeps its own name.
pub fn tool_display(name: &str, input: &Value) -> (String, String) {
    if let Some(label) = tool_label(name, input) {
        return (label, String::new());
    }
    if name == "Agent" && input.get("subagent_type").and_then(Value::as_str) == Some("coder") {
        let task = input.get("description").or_else(|| input.get("prompt")).and_then(Value::as_str).unwrap_or_default();
        return ("Coding agent".to_owned(), truncate(task.lines().next().unwrap_or(task), 160));
    }
    (name.to_owned(), summarize_input(input))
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
    fn subagent_call_is_a_coding_agent_card() {
        let handoff = json!({"description": "Create and run hello.sh", "prompt": "Create the file…", "subagent_type": "coder"});
        assert_eq!(tool_display("Agent", &handoff), ("Coding agent".to_owned(), "Create and run hello.sh".to_owned()));
        let bash = json!({"command": "ls -la"});
        assert_eq!(tool_display("Bash", &bash), ("Bash".to_owned(), summarize_input(&bash)));
    }

    #[test]
    fn ask_agent_step_label() {
        let input = json!({"agent": "kagent/mail", "task": "what did Dana send?\nmore"});
        assert_eq!(tool_label("ask_agent", &input).as_deref(), Some("Asked mail: what did Dana send?"));
        assert_eq!(tool_label("delegate__ask_agent", &input).as_deref(), Some("Asked mail: what did Dana send?"));
        assert_eq!(tool_label("Bash", &json!({"command": "ls"})), None);
        assert_eq!(tool_display("ask_agent", &input).0, "Asked mail: what did Dana send?");
    }
}
