//! Session backends.
//!
//! Every backend turns a [`SessionConfig`] into a running agent and exposes it
//! through the same pair of channels: the UI sends [`SessionCommand`]s and
//! receives normalized [`SessionEvent`]s. The UI never knows which transport
//! is underneath.

pub mod embers;
pub mod shown;
pub mod events;
pub mod hitl;
pub mod kagent;
pub mod schedules;
pub mod github_link;
pub mod confirm;
pub mod m365_link;
pub mod stream_json;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BackendKind {
    /// Spawn the `claude` CLI headless and speak stream-json to it directly.
    #[default]
    ClaudeCli,
    /// Run `sidecar/sdk-bridge.mjs`, which drives `@anthropic-ai/claude-agent-sdk`.
    AgentSdk,
    /// Talk A2A (JSON-RPC over HTTP) to an agent hosted by kagent in Kubernetes.
    Kagent,
}

impl BackendKind {
    pub const ALL: [BackendKind; 3] = [Self::ClaudeCli, Self::AgentSdk, Self::Kagent];

    pub fn label(self) -> &'static str {
        match self {
            Self::ClaudeCli => "Claude Code CLI",
            Self::AgentSdk => "Agent SDK",
            Self::Kagent => "kagent (A2A)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PermissionMode {
    /// Every tool that needs permission is routed to the UI for approval.
    #[default]
    Default,
    AcceptEdits,
    Plan,
    BypassPermissions,
}

impl PermissionMode {
    pub const ALL: [PermissionMode; 4] = [
        Self::Default,
        Self::AcceptEdits,
        Self::Plan,
        Self::BypassPermissions,
    ];

    pub fn as_cli(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::BypassPermissions => "bypassPermissions",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Ask",
            Self::AcceptEdits => "Accept edits",
            Self::Plan => "Plan",
            Self::BypassPermissions => "Bypass",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SessionConfig {
    pub name: String,
    pub backend: BackendKind,
    /// Working directory (CLI/SDK).
    pub cwd: String,
    /// Model alias or id; empty means the CLI default.
    pub model: String,
    pub permission_mode: PermissionMode,
    /// Claude session id to resume (CLI/SDK), or A2A contextId (kagent).
    pub resume: Option<String>,
    /// kagent: base URL of the controller, e.g. http://127.0.0.1:8083
    #[serde(default)]
    pub kagent_url: String,
    /// kagent: "namespace/agent-name"
    #[serde(default)]
    pub kagent_agent: String,
    /// Sessions sharing this id are one conversation, each with its own agent. None: a
    /// conversation of its own (and every session saved before conversations existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    /// Shown, never driven: another agent's conversation opened from a step's link (Forge's
    /// work for the assistant). Its transcript is loaded; nothing is sent to it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// The person named this conversation (typed in the form, or renamed it): it's never named
    /// automatically. meter's `manual_name` says the same for other devices.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual_name: bool,
    /// The name came from namer (after a turn, or "Name these for me"): naming may replace it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_named: bool,
    /// The person's one assistant conversation, pinned at the top of the list: it can't be
    /// removed, and its embers' cards and mail answers are drawn in it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// The pinned conversation's earlier sessions (kagent context ids, oldest first), kept by
    /// Start fresh so their messages still show above the divider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<String>,
    /// Whose pinned conversation this is (the account's Entra oid; None where sign-in isn't set
    /// up). Each account has its own; another's is never shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The local chart demo (`BOTABOT_CHART_DEMO=1`): made-up data, never saved to fleet.json.
    #[serde(skip)]
    pub demo: bool,
}

/// Commands from the UI to a running session.
#[derive(Debug)]
pub enum SessionCommand {
    Prompt(String),
    Permission {
        request_id: String,
        allow: bool,
        input: Value,
    },
    Interrupt,
    /// Answer a kagent task parked on a question or an approval (kagent only).
    Answer {
        parked: hitl::Parked,
        response: hitl::Response,
    },
    /// Cancel a kagent task parked on a question (kagent only). `dismiss`: the person closed the
    /// card, so it closes whatever kagent answers.
    CancelQuestion { parked: hitl::Parked, dismiss: bool },
    /// Forget any parked question without a word to kagent (signed out).
    ForgetQuestions,
    Stop,
}

/// Where a parked request stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionState {
    /// Waiting for the person (again, after an answer kagent didn't take).
    Open,
    /// The answer was taken: the turn went on.
    Answered,
    /// The task was cancelled (Interrupt) or ended without the answer.
    Closed,
}

/// Normalized events from any backend to the UI.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Started {
        session_id: Option<String>,
        model: Option<String>,
    },
    /// The backend learned or changed its resumable id.
    SessionId(String),
    /// When the events that follow happened: only from history replay.
    At(std::time::SystemTime),
    /// A prompt the person sent earlier: only from history replay (live prompts are added by the UI).
    UserPrompt(String),
    AssistantText(String),
    /// A streamed piece of the assistant's reply: appended to the reply in progress.
    AssistantChunk(String),
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        id: String,
        is_error: bool,
        text: String,
    },
    PermissionRequest {
        request_id: String,
        tool_name: String,
        input: Value,
        description: Option<String>,
    },
    /// The agent asked the person something (or wants a tool call approved) and its task is
    /// parked until the answer: kagent's HITL extension.
    Question(hitl::Parked),
    /// A question answered earlier (history replay): the request and what was sent.
    QuestionAnswered {
        parked: hitl::Parked,
        answer: String,
    },
    /// A parked request, by [`hitl::Parked::key`], changed state.
    QuestionUpdate {
        key: String,
        state: QuestionState,
    },
    Notice(String),
    TurnFinished {
        is_error: bool,
        cost_usd: Option<f64>,
        duration_ms: Option<u64>,
    },
    Stderr(String),
    Exited(Option<i32>),
}

pub struct SessionHandle {
    pub commands: async_channel::Sender<SessionCommand>,
    pub events: async_channel::Receiver<SessionEvent>,
}

pub fn spawn(config: &SessionConfig) -> anyhow::Result<SessionHandle> {
    match config.backend {
        BackendKind::ClaudeCli => stream_json::spawn_cli(config),
        BackendKind::AgentSdk => stream_json::spawn_sdk_bridge(config),
        BackendKind::Kagent => kagent::spawn(config),
    }
}
