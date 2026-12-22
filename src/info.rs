//! A conversation's Info (⌘I / Ctrl+I), like Get Info in Finder: what it used and how it was
//! kept safe, in plain words. The rules and the wording are here; the pane is
//! `info_view.rs`, the network calls `backend::kagent::usage` and `backend::confirm::held_summary`.
//!
//! Every name shown comes from the network or a model (agent, model, account names) and is shown
//! as plain text only.

use std::time::{Duration, Instant};

use crate::backend::confirm::HeldCounts;
use crate::backend::kagent::{ModelUsage, Usage};
use crate::session::Step;

/// Where "How Botabot keeps this safe" opens, unless `BOTABOT_SAFETY_URL` says otherwise.
const SAFETY_URL: &str = "https://github.com/elevatdTraining/botabot/wiki/Isolation";

pub fn safety_url() -> String {
    std::env::var("BOTABOT_SAFETY_URL").ok().map(|u| u.trim().to_owned()).filter(|u| u.starts_with("https://")).unwrap_or_else(|| SAFETY_URL.to_owned())
}

/// What one fetch for one kagent context gave.
#[derive(Clone, Debug, PartialEq)]
pub enum Got<T> {
    /// Nothing there (404): a conversation meter or the broker hasn't seen yet.
    Nothing,
    Some(T),
    /// The call failed.
    Failed,
}

impl<T> From<anyhow::Result<Option<T>>> for Got<T> {
    fn from(r: anyhow::Result<Option<T>>) -> Self {
        match r {
            Ok(Some(t)) => Got::Some(t),
            Ok(None) => Got::Nothing,
            Err(_) => Got::Failed,
        }
    }
}

// ---------------------------------------------------------------------------
// Usage
// ---------------------------------------------------------------------------

/// One agent's share of the estimate.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentCost {
    /// "Assistant", "Mail (asked by the assistant)", "Naming the conversation".
    pub label: String,
    pub cost: f64,
    /// Some line has no price: `cost` is a lower bound.
    pub unpriced: bool,
}

/// A conversation's usage: its members' and their delegated conversations', summed.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct UsageTotals {
    /// By model, in first-seen order.
    pub models: Vec<ModelUsage>,
    pub agents: Vec<AgentCost>,
    pub total: f64,
    pub unpriced: bool,
    /// gaps, partial, or a member's usage couldn't be fetched.
    pub missing: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum UsageState {
    #[default]
    Loading,
    /// No kagent context yet, 404s, or nothing recorded.
    NoneYet,
    /// Couldn't fetch any of it.
    Unavailable,
    Recorded(UsageTotals),
}

fn add_model(into: &mut Vec<ModelUsage>, m: &ModelUsage) {
    match into.iter_mut().find(|x| x.model == m.model) {
        Some(x) => {
            x.requests += m.requests;
            x.input += m.input;
            x.output += m.output;
            x.cache_read += m.cache_read;
            x.cache_write += m.cache_write;
            x.cost_usd += m.cost_usd;
            x.price_known &= m.price_known;
        }
        None => into.push(m.clone()),
    }
}

fn cost_of<'a>(lines: impl IntoIterator<Item = &'a ModelUsage>) -> (f64, bool) {
    lines.into_iter().fold((0.0, false), |(c, u), m| (c + m.cost_usd, u || !m.price_known))
}

/// One member's usage: its agent, its kagent context, and what meter said for it.
pub type Part = (String, String, Got<Usage>);

/// Sums the usage of a conversation's members. A delegated conversation is counted once, even
/// when several members list it, and not at all when it's a member itself. Nothing fetched, or
/// only 404s and empty summaries: nothing recorded yet. Nothing recorded and a fetch failed:
/// unavailable. Something recorded and a fetch failed: what came, marked as maybe missing some.
pub fn combine_usage(parts: &[Part]) -> UsageState {
    let mut totals = UsageTotals::default();
    let mut recorded = false;
    let failed = parts.iter().any(|(_, _, g)| *g == Got::Failed);
    let mut counted: Vec<&str> = parts.iter().map(|(_, ctx, _)| ctx.as_str()).collect();
    let mut agents: Vec<AgentCost> = Vec::new();
    let mut add_agent = |label: String, (cost, unpriced): (f64, bool)| match agents.iter_mut().find(|a| a.label == label) {
        Some(a) => {
            a.cost += cost;
            a.unpriced |= unpriced;
        }
        None => agents.push(AgentCost { label, cost, unpriced }),
    };
    for (agent, _, got) in parts {
        let Got::Some(u) = got else { continue };
        recorded |= u.recorded;
        totals.missing |= u.gaps || u.partial;
        for m in &u.models {
            add_model(&mut totals.models, m);
        }
        if !u.models.is_empty() {
            add_agent(crate::agents::human_agent(agent), cost_of(&u.models));
        }
        for child in &u.children {
            if counted.contains(&child.context.as_str()) {
                continue;
            }
            counted.push(&child.context);
            for m in &child.models {
                add_model(&mut totals.models, m);
            }
            if !child.models.is_empty() {
                add_agent(format!("{} (asked by another agent)", crate::agents::human_agent(&child.agent)), cost_of(&child.models));
            }
        }
        if let Some(n) = &u.naming {
            add_model(&mut totals.models, n);
            add_agent("Naming the conversation".to_owned(), cost_of([n]));
        }
    }
    if !recorded {
        return if failed { UsageState::Unavailable } else { UsageState::NoneYet };
    }
    totals.missing |= failed;
    (totals.total, totals.unpriced) = cost_of(&totals.models);
    totals.agents = agents;
    UsageState::Recorded(totals)
}

/// The delegated conversations meter confirmed for these summaries, once each: their held calls
/// count for this conversation too.
pub fn usage_children(parts: &[Part]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (_, _, g) in parts {
        if let Got::Some(u) = g {
            for c in &u.children {
                if !out.contains(&c.context) {
                    out.push(c.context.clone());
                }
            }
        }
    }
    out
}

/// "$0.42"; under a cent, "less than $0.01".
pub fn money(c: f64) -> String {
    if c > 0.0 && c < 0.005 { "less than $0.01".to_owned() } else { format!("${c:.2}") }
}

/// A cost that may leave out unpriced models: "at least $0.42", or "cost unknown" when what's
/// priced rounds to nothing (never "at least $0.00").
pub fn cost_words(c: f64, unpriced: bool) -> String {
    match (unpriced, c >= 0.005) {
        (true, true) => format!("at least {}", money(c)),
        (true, false) => "cost unknown".to_owned(),
        (false, _) => money(c),
    }
}

/// The estimate's headline: "≈ $0.42 estimate", "Less than $0.01 (estimate)", "At least $0.42
/// (estimate)" when a model has no price, or "Cost unknown".
pub fn total_text(total: f64, unpriced: bool) -> String {
    let words = cost_words(total, unpriced);
    if unpriced && total < 0.005 {
        capitalize(&words)
    } else if unpriced || (total > 0.0 && total < 0.005) {
        format!("{} (estimate)", capitalize(&words))
    } else {
        format!("≈ {words} estimate")
    }
}

/// 950, 12.3k, 1.2M.
pub fn tokens(n: u64) -> String {
    // Bounds by what rounds to one decimal: 999,950 is "1M", not "1000k".
    match n {
        0..=999 => n.to_string(),
        1_000..=999_949 => trim_point(format!("{:.1}", n as f64 / 1_000.0)) + "k",
        _ => trim_point(format!("{:.1}", n as f64 / 1_000_000.0)) + "M",
    }
}

fn trim_point(s: String) -> String {
    s.strip_suffix(".0").map(str::to_owned).unwrap_or(s)
}

/// `claude-sonnet-5-5` → "Claude Sonnet 5.5", `claude-haiku-4-5-20251001` → "Claude Haiku 4.5";
/// anything else as given (cut short).
pub fn human_model(id: &str) -> String {
    let id = id.trim();
    if let Some(rest) = id.strip_prefix("claude-") {
        let mut words: Vec<String> = Vec::new();
        let mut version: Vec<&str> = Vec::new();
        for part in rest.split('-') {
            if part.chars().all(|c| c.is_ascii_digit()) {
                if part.len() >= 6 {
                    break; // a date stamp
                }
                version.push(part);
            } else if version.is_empty() {
                let mut c = part.chars();
                words.extend(c.next().map(|f| f.to_uppercase().chain(c).collect::<String>()));
            } else {
                break;
            }
        }
        if !words.is_empty() {
            let mut out = format!("Claude {}", words.join(" "));
            if !version.is_empty() {
                out.push(' ');
                out.push_str(&version.join("."));
            }
            return out;
        }
    }
    crate::session::truncate(id, 60)
}

/// The Usage section, as text.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct UsageText {
    pub headline: String,
    pub note: Option<&'static str>,
    /// Model, tokens, cost.
    pub rows: Vec<[String; 3]>,
    /// Agent, cost.
    pub by_agent: Vec<[String; 2]>,
}

pub const MAY_BE_MISSING: &str = "Some usage may be missing.";

pub fn usage_text(state: &UsageState) -> UsageText {
    let headline = |s: &str| UsageText { headline: s.to_owned(), ..Default::default() };
    match state {
        UsageState::Loading => headline("Loading…"),
        UsageState::NoneYet => headline("No model usage recorded yet"),
        UsageState::Unavailable => headline("Usage unavailable right now"),
        UsageState::Recorded(t) => UsageText {
            headline: total_text(t.total, t.unpriced),
            note: t.missing.then_some(MAY_BE_MISSING),
            rows: t
                .models
                .iter()
                .map(|m| {
                    let calls = if m.requests == 1 { "1 call".to_owned() } else { format!("{} calls", m.requests) };
                    let cost = if m.price_known { money(m.cost_usd) } else { "no price".to_owned() };
                    [human_model(&m.model), format!("{calls} · {} in · {} out", tokens(m.input), tokens(m.output)), cost]
                })
                .collect(),
            by_agent: if t.agents.len() > 1 {
                t.agents
                    .iter()
                    .map(|a| [a.label.clone(), cost_words(a.cost, a.unpriced)])
                    .collect()
            } else {
                Vec::new()
            },
        },
    }
}

// ---------------------------------------------------------------------------
// Held calls
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Default)]
pub enum HeldState {
    #[default]
    Loading,
    Unavailable,
    /// Summed over the conversation's contexts; `missing`: some couldn't be fetched.
    Counts { counts: HeldCounts, missing: bool },
}

/// Sums the broker's counts for each context (a 404 counts nothing). No contexts: none held.
pub fn combine_held(parts: &[Got<HeldCounts>]) -> HeldState {
    let failed = parts.iter().filter(|g| **g == Got::Failed).count();
    if failed > 0 && failed == parts.len() {
        return HeldState::Unavailable;
    }
    let mut sum = HeldCounts::default();
    for g in parts {
        if let Got::Some(c) = g {
            sum.held += c.held;
            sum.allowed += c.allowed;
            sum.denied += c.denied;
            sum.pending += c.pending;
            sum.tainted |= c.tainted;
        }
    }
    HeldState::Counts { counts: sum, missing: failed > 0 }
}

/// The held calls in words, each number as the broker gave it (never one worked out from the
/// others: a held call may also be settled some other way).
pub fn held_text(state: &HeldState) -> Vec<String> {
    let HeldState::Counts { counts: c, missing } = state else {
        return vec![if *state == HeldState::Loading { "Loading…" } else { "Unavailable right now" }.to_owned()];
    };
    let mut out = Vec::new();
    if c.held == 0 && c.allowed == 0 && c.denied == 0 && c.pending == 0 {
        out.push("No calls needed your OK".to_owned());
    } else {
        let calls = if c.held == 1 { "call" } else { "calls" };
        out.push(format!("{} {calls} waited for your OK", c.held));
        let mut decided = Vec::new();
        if c.allowed > 0 {
            decided.push(format!("you allowed {}", c.allowed));
        }
        if c.denied > 0 {
            decided.push(format!("you denied {}", c.denied));
        }
        if c.pending > 0 {
            decided.push(format!("{} still waiting", c.pending));
        }
        if let Some(first) = decided.first_mut() {
            *first = capitalize(first);
            out.push(decided.join(" · "));
        }
    }
    if *missing {
        out.push("Some may be missing.".to_owned());
    }
    out
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Activity, agents, accounts, protection
// ---------------------------------------------------------------------------

/// The order accounts are listed in.
const ACCOUNTS: [&str; 3] = ["Microsoft 365", "GitHub", "Linear"];

/// What a conversation's steps add up to.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Facts {
    /// Plain-words activity and how often, most frequent first (ties in first-seen order).
    pub activity: Vec<(String, u32)>,
    /// Steps with no plain-words phrase, counted, never named.
    pub other_steps: u32,
    /// Agents work was handed to (`namespace/name`), and how often.
    pub delegated: Vec<(String, u32)>,
    pub accounts: Vec<&'static str>,
    pub read_mail: bool,
}

pub fn facts<'a>(steps: impl IntoIterator<Item = &'a Step>) -> Facts {
    let mut f = Facts::default();
    let bump = |list: &mut Vec<(String, u32)>, key: &str| match list.iter_mut().find(|(k, _)| k == key) {
        Some((_, n)) => *n += 1,
        None => list.push((key.to_owned(), 1)),
    };
    for s in steps {
        match s.activity {
            Some(a) => bump(&mut f.activity, a),
            None => f.other_steps += 1,
        }
        if let Some(a) = &s.agent {
            bump(&mut f.delegated, a);
        }
        if let Some(acc) = s.account
            && !f.accounts.contains(&acc)
        {
            f.accounts.push(acc);
        }
        f.read_mail |= matches!(s.activity, Some("Reading your email" | "Searching your email"));
    }
    // Stable: ties keep first-seen order.
    f.activity.sort_by_key(|a| std::cmp::Reverse(a.1));
    f.accounts.sort_by_key(|a| ACCOUNTS.iter().position(|x| x == a));
    f
}

/// "Reading your email ×3" (just the words for once).
pub fn counted(label: &str, n: u32) -> String {
    if n == 1 { label.to_owned() } else { format!("{label} ×{n}") }
}

/// The activity lines: plain words with counts, then "Other steps ×n".
pub fn activity_lines(f: &Facts) -> Vec<String> {
    let mut out: Vec<String> = f.activity.iter().map(|(l, n)| counted(l, *n)).collect();
    if f.other_steps > 0 {
        out.push(counted("Other steps", f.other_steps));
    }
    out
}

/// The agents in a conversation in human words: its members, then the agents work was handed to
/// (with how often), then any other delegated conversation meter knows of.
pub fn agent_lines(members: &[String], delegated: &[(String, u32)], children: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for m in members {
        let h = crate::agents::human_agent(m);
        if !seen.contains(&h) {
            seen.push(h.clone());
            out.push(h);
        }
    }
    for (a, n) in delegated {
        let h = crate::agents::human_agent(a);
        if !seen.contains(&h) {
            seen.push(h.clone());
            let times = if *n == 1 { "once".to_owned() } else { format!("{n} times") };
            out.push(format!("{h} (asked {times})"));
        }
    }
    for c in children {
        let h = crate::agents::human_agent(c);
        if !seen.contains(&h) {
            seen.push(h.clone());
            out.push(h);
        }
    }
    out
}

/// Agents built without a command line (their harness has no shell).
fn no_shell(agent: &str) -> bool {
    matches!(agent.trim().rsplit('/').next().unwrap_or_default(), "assistant" | "mail")
}

/// How the conversation was kept safe, only the clauses that apply (wording held to
/// `docs/wiki/Isolation.md`): kagent agents run sandboxed, reaching only Botabot's gateways, which
/// hold the keys; mail is read-only and, once mail was read, the outbound steps waited for the
/// person's OK; the assistant and mail have no command line. A group with both kagent agents and
/// Claude Code on this computer gets both kinds.
pub fn protection(kagent: bool, local: bool, read_mail: bool, agents: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if kagent {
        out.push("Agents ran in isolated sandboxes that reach only Botabot's gateways".to_owned());
        out.push("Agents never held your passwords or keys: the gateways hold them".to_owned());
        if read_mail {
            out.push("Mail could only be read, never sent or changed".to_owned());
            out.push("After mail was read, web searches, Linear posts and code pushes waited for your OK".to_owned());
        }
        let mut shell_free: Vec<String> = Vec::new();
        for a in agents.iter().filter(|a| no_shell(a)) {
            let h = crate::agents::human_agent(a);
            if !shell_free.contains(&h) {
                shell_free.push(h);
            }
        }
        if !shell_free.is_empty() {
            out.push(format!("{} couldn't run commands", shell_free.join(" and ")));
        }
    }
    if local {
        out.push("Claude Code ran on this computer, outside Botabot's sandbox".to_owned());
    }
    out
}

/// "just now", "5 minutes ago", "3 hours ago", "2 days ago".
pub fn ago(d: Duration) -> String {
    let s = d.as_secs();
    let unit = |n: u64, one: &str| if n == 1 { format!("1 {one} ago") } else { format!("{n} {one}s ago") };
    match s {
        0..=59 => "just now".to_owned(),
        60..=3_599 => unit(s / 60, "minute"),
        3_600..=86_399 => unit(s / 3_600, "hour"),
        _ => unit(s / 86_400, "day"),
    }
}

// ---------------------------------------------------------------------------
// Account epoch
// ---------------------------------------------------------------------------

/// Which fetch the pane is waiting for: a fetch's results are kept only if no later fetch started
/// and no one signed out or in since it began (in the sidebar or in Settings).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Ticket {
    generation: u64,
    account: u64,
    seq: u64,
}

#[derive(Debug, Default)]
pub struct Epoch {
    generation: u64,
    seq: u64,
}

impl Epoch {
    /// The account changed: everything in flight is dropped.
    pub fn reset(&mut self) {
        self.generation += 1;
    }

    /// A new fetch, for the account at `account` ([`crate::auth::account_epoch`]); earlier
    /// fetches are dropped when they come back.
    pub fn begin(&mut self, account: u64) -> Ticket {
        self.seq += 1;
        Ticket { generation: self.generation, account, seq: self.seq }
    }

    /// Whether `t`'s results may be applied now that the account is at `account`.
    pub fn current(&self, t: Ticket, account: u64) -> bool {
        t.generation == self.generation && t.account == account && t.seq == self.seq
    }
}

// ---------------------------------------------------------------------------
// When to fetch
// ---------------------------------------------------------------------------

/// How long the pane waits after switching conversations before it fetches (holding ⌥↓ moves
/// through many).
pub const DEBOUNCE: Duration = Duration::from_millis(300);
/// A conversation fetched this recently isn't fetched again on a switch (only on reopening the
/// pane or at a turn's end).
pub const FRESH: Duration = Duration::from_secs(15);

/// Decides which switches lead to a fetch: only the conversation still shown after [`DEBOUNCE`],
/// and not one whose every section landed from a fetch started within [`FRESH`]. A fetch whose
/// results were dropped (a later fetch replaced it) leaves its conversation not fresh, so coming
/// back to it fetches again rather than showing "Loading…".
#[derive(Debug)]
pub struct Schedule<K> {
    pending: Option<(K, Instant)>,
    landed: std::collections::HashMap<K, Instant>,
}

impl<K> Default for Schedule<K> {
    fn default() -> Self {
        Schedule { pending: None, landed: std::collections::HashMap::new() }
    }
}

impl<K: Copy + Eq + std::hash::Hash> Schedule<K> {
    /// The pane now shows `k`: fetch it once the switching stops.
    pub fn switch_to(&mut self, k: K, now: Instant) {
        self.pending = Some((k, now + DEBOUNCE));
    }

    /// The conversation to fetch now, if any.
    pub fn due(&mut self, now: Instant) -> Option<K> {
        let (k, at) = self.pending?;
        if now < at {
            return None;
        }
        self.pending = None;
        if self.landed.get(&k).is_some_and(|t| now.duration_since(*t) < FRESH) {
            return None;
        }
        Some(k)
    }

    /// A fetch is starting now anyway (the pane opened, a turn ended): nothing pending.
    pub fn force(&mut self) {
        self.pending = None;
    }

    /// Every section of `k`'s fetch, started at `started`, landed.
    pub fn landed(&mut self, k: K, started: Instant) {
        self.landed.insert(k, started);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::SessionEvent;
    use crate::backend::kagent::{ChildUsage, parse_usage};
    use crate::backend::confirm::parse_held;
    use crate::session::Entry;
    use serde_json::json;

    fn line(model: &str, input: u64, output: u64, cost: f64, priced: bool) -> ModelUsage {
        ModelUsage { model: model.into(), requests: 2, input, output, cost_usd: cost, price_known: priced, ..Default::default() }
    }

    fn summary(models: Vec<ModelUsage>) -> Usage {
        let total_cost_usd = models.iter().map(|m| m.cost_usd).sum();
        Usage { models, total_cost_usd, recorded: true, ..Default::default() }
    }

    #[test]
    fn info_usage_states() {
        // Recorded: a table by model with tokens, and the estimate.
        let s = combine_usage(&[("kagent/assistant".into(), "x".into(), Got::Some(summary(vec![line("claude-sonnet-5-5", 12_345, 800, 0.4213, true)])))]);
        let t = usage_text(&s);
        assert_eq!(t.headline, "≈ $0.42 estimate");
        assert_eq!(t.note, None);
        assert_eq!(t.rows, vec![["Claude Sonnet 5.5".to_owned(), "2 calls · 12.3k in · 800 out".to_owned(), "$0.42".to_owned()]]);

        // recorded:false, a 404, or no context yet: nothing yet, never an error.
        let empty = Usage { recorded: false, ..Default::default() };
        assert_eq!(combine_usage(&[("a".into(), "x".into(), Got::Some(empty))]), UsageState::NoneYet);
        assert_eq!(combine_usage(&[("a".into(), "x".into(), Got::Nothing)]), UsageState::NoneYet);
        assert_eq!(combine_usage(&[]), UsageState::NoneYet);
        assert_eq!(usage_text(&UsageState::NoneYet).headline, "No model usage recorded yet");
        assert!(matches!(parse_usage(404, r#"{"error":"not found"}"#), Ok(None)));
        assert!(matches!(parse_usage(200, r#"{"models":[],"recorded":false}"#), Ok(Some(u)) if !u.recorded));
        assert!(parse_usage(502, "bad gateway").is_err());

        // The fetch failed.
        assert_eq!(combine_usage(&[("a".into(), "x".into(), Got::Failed)]), UsageState::Unavailable);
        assert_eq!(usage_text(&UsageState::Unavailable).headline, "Usage unavailable right now");

        // gaps, partial, or one member's fetch failed: some usage may be missing.
        for u in [Usage { gaps: true, ..summary(vec![line("m", 1, 1, 0.1, true)]) }, Usage { partial: true, ..summary(vec![line("m", 1, 1, 0.1, true)]) }] {
            assert_eq!(usage_text(&combine_usage(&[("a".into(), "x".into(), Got::Some(u))])).note, Some("Some usage may be missing."));
        }
        let mixed = combine_usage(&[("a".into(), "x".into(), Got::Some(summary(vec![line("m", 1, 1, 0.1, true)]))), ("b".into(), "y".into(), Got::Failed)]);
        assert_eq!(usage_text(&mixed).note, Some(MAY_BE_MISSING));

        // A model with no price: the total is "at least".
        let u = summary(vec![line("claude-sonnet-5-5", 10, 10, 1.5, true), line("mystery-model", 10, 10, 0.0, false)]);
        let t = usage_text(&combine_usage(&[("a".into(), "x".into(), Got::Some(u))]));
        assert_eq!(t.headline, "At least $1.50 (estimate)");
        assert_eq!(t.rows[1][2], "no price");
        assert_eq!(money(0.001), "less than $0.01");
        // Tiny, unpriced-only, and both: never "at least less than" or "at least $0.00".
        assert_eq!(total_text(0.001, false), "Less than $0.01 (estimate)");
        assert_eq!(total_text(0.0, true), "Cost unknown");
        assert_eq!(total_text(0.001, true), "Cost unknown");
        assert_eq!(total_text(0.0, false), "≈ $0.00 estimate");
        assert_eq!(cost_words(0.0, true), "cost unknown");
        assert_eq!(cost_words(0.2, true), "at least $0.20");
    }

    /// A conversation of two members, the assistant having asked mail: one table by model, each
    /// agent's share, a delegated conversation counted once even when two members list it.
    #[test]
    fn usage_sums_members_and_children_once() {
        let child = ChildUsage { agent: "kagent/mail".into(), context: "c-1".into(), models: vec![line("claude-sonnet-5-5", 100, 10, 0.25, true)] };
        let a = Usage { children: vec![child.clone()], naming: Some(line("claude-haiku-4-5", 50, 5, 0.01, true)), ..summary(vec![line("claude-sonnet-5-5", 1000, 100, 1.0, true)]) };
        let b = Usage { children: vec![child], ..summary(vec![line("claude-sonnet-5-5", 1000, 100, 0.5, true)]) };
        let parts = [("kagent/assistant".to_owned(), "x".to_owned(), Got::Some(a)), ("kagent/forge".to_owned(), "y".to_owned(), Got::Some(b))];
        let UsageState::Recorded(t) = combine_usage(&parts) else { panic!() };
        assert!((t.total - 1.76).abs() < 1e-9);
        assert_eq!(t.models.len(), 2);
        assert_eq!(t.models[0].input, 2100);
        let labels: Vec<&str> = t.agents.iter().map(|a| a.label.as_str()).collect();
        assert_eq!(labels, ["Assistant", "Mail (asked by another agent)", "Naming the conversation", "Forge"]);
        assert_eq!(usage_children(&parts), ["c-1"]);
        assert_eq!(usage_text(&UsageState::Recorded(t)).by_agent.len(), 4);
    }

    #[test]
    fn model_names_and_tokens_read_plainly() {
        assert_eq!(human_model("claude-sonnet-5-5"), "Claude Sonnet 5.5");
        assert_eq!(human_model("claude-haiku-4-5-20251001"), "Claude Haiku 4.5");
        assert_eq!(human_model("claude-opus-4"), "Claude Opus 4");
        assert_eq!(human_model("gpt-x"), "gpt-x");
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(12_000), "12k");
        assert_eq!(tokens(1_250_000), "1.2M");
        assert_eq!(tokens(999_949), "999.9k");
        assert_eq!(tokens(999_950), "1M");
    }

    /// Three mail reads in the stored history are "Reading your email ×3"; tools without a phrase
    /// are counted, never named; accounts and mail reading come from the same steps.
    #[test]
    fn activity_counts_from_history() {
        let mut events = Vec::new();
        for i in 0..3 {
            events.push(SessionEvent::ToolUse { id: format!("m{i}"), name: "delegate__ask_agent".into(), input: json!({"agent": "kagent/mail", "task": "what's new?"}) });
        }
        events.push(SessionEvent::ToolUse { id: "w1".into(), name: "mcp__tools__web_search_exa".into(), input: json!({"query": "x"}) });
        events.push(SessionEvent::ToolUse { id: "w2".into(), name: "WebSearch".into(), input: json!({"query": "y"}) });
        events.push(SessionEvent::ToolUse { id: "z".into(), name: "kagent__secret_internal_tool".into(), input: json!({}) });
        events.push(SessionEvent::ToolUse { id: "l".into(), name: "mcp__linear__CreateIssue".into(), input: json!({}) });
        let entries = crate::history::timed_entries_from_events(events, usize::MAX);
        let steps: Vec<&Step> = entries.iter().filter_map(|(_, e)| if let Entry::Tool { step, .. } = e { Some(step) } else { None }).collect();
        let f = facts(steps);
        let lines = activity_lines(&f);
        assert_eq!(lines, ["Reading your email ×3", "Searching the web ×2", "Updating Linear", "Other steps"]);
        assert!(lines.iter().all(|l| !l.contains("kagent") && !l.contains("__")));
        assert_eq!(f.delegated, [("kagent/mail".to_owned(), 3)]);
        assert!(f.read_mail);
        assert_eq!(f.accounts, ["Microsoft 365", "Linear"]);
        assert_eq!(agent_lines(&["kagent/assistant".into()], &f.delegated, &["kagent/mail".into(), "kagent/forge".into()]), ["Assistant", "Mail (asked 3 times)", "Forge"]);
    }

    #[test]
    fn accounts_from_history() {
        let steps = [
            crate::session::tool_entry("1".into(), "ask_agent", &json!({"agent": "kagent/forge", "task": "x"})),
            crate::session::tool_entry("2".into(), "list_messages", &json!({})),
            crate::session::tool_entry("3".into(), "Read", &json!({"file_path": "a"})),
        ];
        let f = facts(steps.iter().filter_map(|e| if let Entry::Tool { step, .. } = e { Some(step) } else { None }));
        // Handing work to Forge isn't using GitHub.
        assert_eq!(f.accounts, ["Microsoft 365"]);
        assert!(facts([].iter()).accounts.is_empty());

        // Forge's own history: arithmetic only, no GitHub; a push through the gateway, GitHub.
        let arithmetic = [
            crate::session::tool_entry("a".into(), "Bash", &json!({"command": "python3 -c 'print(6*7)'"})),
            crate::session::tool_entry("b".into(), "Bash", &json!({"command": "git status"})),
        ];
        let f = facts(arithmetic.iter().filter_map(|e| if let Entry::Tool { step, .. } = e { Some(step) } else { None }));
        assert!(f.accounts.is_empty());
        let push = crate::session::tool_entry("c".into(), "Bash", &json!({"command": "git push -u origin fix"}));
        let f = facts([&push].into_iter().filter_map(|e| if let Entry::Tool { step, .. } = e { Some(step) } else { None }));
        assert_eq!(f.accounts, ["GitHub"]);
    }

    #[test]
    fn held_calls_summary() {
        let c = HeldCounts { held: 2, allowed: 1, denied: 1, pending: 0, tainted: true };
        let s = combine_held(&[Got::Some(c)]);
        assert_eq!(held_text(&s), ["2 calls waited for your OK", "You allowed 1 · you denied 1"]);
        // Members and children summed; a 404 counts nothing; numbers as given, never derived
        // (held exceeds the decisions here).
        let child = HeldCounts { held: 3, allowed: 0, denied: 0, pending: 1, tainted: false };
        let s = combine_held(&[Got::Some(c), Got::Nothing, Got::Some(child)]);
        assert_eq!(s, HeldState::Counts { counts: HeldCounts { held: 5, allowed: 1, denied: 1, pending: 1, tainted: true }, missing: false });
        assert_eq!(held_text(&s), ["5 calls waited for your OK", "You allowed 1 · you denied 1 · 1 still waiting"]);
        assert_eq!(held_text(&combine_held(&[])), ["No calls needed your OK"]);
        assert_eq!(held_text(&combine_held(&[Got::Nothing])), ["No calls needed your OK"]);
        assert_eq!(combine_held(&[Got::Failed]), HeldState::Unavailable);
        assert_eq!(held_text(&combine_held(&[Got::Some(c), Got::Failed])).last().map(String::as_str), Some("Some may be missing."));
        let one = HeldCounts { held: 1, ..Default::default() };
        assert_eq!(held_text(&combine_held(&[Got::Some(one)])), ["1 call waited for your OK"]);
        assert!(matches!(parse_held(404, ""), Ok(None)));
        assert!(matches!(parse_held(200, r#"{"held":2,"allowed":1,"denied":1,"pending":0,"tainted":true}"#), Ok(Some(h)) if h == c));
        assert!(parse_held(500, "x").is_err());
    }

    #[test]
    fn protection_only_what_applies() {
        let base = ["Agents ran in isolated sandboxes that reach only Botabot's gateways", "Agents never held your passwords or keys: the gateways hold them"];
        assert_eq!(protection(true, false, false, &["kagent/forge".into()]), base);
        assert_eq!(
            protection(true, false, true, &["kagent/assistant".into(), "kagent/mail".into(), "kagent/forge".into()]),
            [
                base[0],
                base[1],
                "Mail could only be read, never sent or changed",
                "After mail was read, web searches, Linear posts and code pushes waited for your OK",
                "Assistant and Mail couldn't run commands",
            ]
        );
        let local = "Claude Code ran on this computer, outside Botabot's sandbox";
        assert_eq!(protection(false, true, true, &[]), [local]);
        // A group of both kinds gets both.
        assert_eq!(protection(true, true, false, &[]), [base[0], base[1], local]);
        assert!(safety_url().starts_with("https://"));
    }

    /// A fetch started before a sign-out or sign-in (in the sidebar or in Settings: both bump
    /// the account epoch), or before a later fetch, is dropped.
    #[test]
    fn epoch_drops_stale_results() {
        let mut e = Epoch::default();
        let first = e.begin(7);
        assert!(e.current(first, 7));
        let second = e.begin(7);
        assert!(!e.current(first, 7) && e.current(second, 7));
        // A Settings sign-out while the fetch is out: the account moved on, the result is dropped.
        assert!(!e.current(second, 8));
        e.reset();
        assert!(!e.current(second, 7));
        let third = e.begin(8);
        assert!(e.current(third, 8));
    }

    /// Settings' sign-out goes through `auth::sign_out`, which moves the account epoch every
    /// fetch checks, so a pane result in flight across it is dropped.
    #[test]
    fn settings_sign_out_drops_results_in_flight() {
        let mut e = Epoch::default();
        let t = e.begin(crate::auth::account_epoch());
        crate::auth::note_account_change(); // what auth::sign_out and a finished sign-in do
        assert!(!e.current(t, crate::auth::account_epoch()));
    }

    /// Holding ⌥↓ through 40 conversations (a switch every 30 ms) fetches once, for the one it
    /// stops on; switching back to one fetched seconds ago doesn't fetch again; a turn's end
    /// (force) does.
    #[test]
    fn switching_fast_fetches_once() {
        let start = Instant::now();
        let mut s: Schedule<u32> = Schedule::default();
        let mut fetches = Vec::new();
        let mut now = start;
        for i in 0..40u32 {
            s.switch_to(i % 10, now);
            fetches.extend(s.due(now));
            now += Duration::from_millis(30);
            fetches.extend(s.due(now));
        }
        fetches.extend(s.due(now + DEBOUNCE));
        assert_eq!(fetches, [9]);
        s.landed(9, now + DEBOUNCE);
        // Back to 9 shortly after: fresh, no fetch. After FRESH: fetched again.
        let later = now + DEBOUNCE + Duration::from_secs(2);
        s.switch_to(9, later);
        assert_eq!(s.due(later + DEBOUNCE), None);
        let much_later = later + FRESH + DEBOUNCE;
        s.switch_to(9, much_later);
        assert_eq!(s.due(much_later + DEBOUNCE), Some(9));
        // A forced fetch cancels a pending one.
        s.switch_to(3, much_later);
        s.force();
        assert_eq!(s.due(much_later + DEBOUNCE), None);
    }

    /// B's fetch starts, the pane moves to C for more than the debounce (C's fetch replaces B's,
    /// whose results are dropped), and back to B within FRESH: B is fetched again, not left on
    /// "Loading…"; once B's sections all land, it's fresh.
    #[test]
    fn a_dropped_fetch_is_fetched_again() {
        let t0 = Instant::now();
        let mut s: Schedule<char> = Schedule::default();
        let mut e = Epoch::default();
        s.switch_to('B', t0);
        assert_eq!(s.due(t0 + DEBOUNCE), Some('B'));
        let b = e.begin(0);
        s.switch_to('C', t0 + DEBOUNCE);
        let t1 = t0 + DEBOUNCE * 3;
        assert_eq!(s.due(t1), Some('C'));
        let c = e.begin(0);
        assert!(!e.current(b, 0), "B's results are dropped");
        assert!(e.current(c, 0));
        s.landed('C', t1);
        let t2 = t1 + Duration::from_secs(2);
        s.switch_to('B', t2);
        assert_eq!(s.due(t2 + DEBOUNCE), Some('B'), "B never landed: fetch it again");
        s.landed('B', t2 + DEBOUNCE);
        // C landed and is fresh; B now too.
        s.switch_to('C', t2 + DEBOUNCE);
        assert_eq!(s.due(t2 + DEBOUNCE * 2), None);
        s.switch_to('B', t2 + DEBOUNCE * 2);
        assert_eq!(s.due(t2 + DEBOUNCE * 3), None);
    }

    /// Against the lab with this app's sign-in (`BOTABOT_LIVE_KAGENT=http://host:8083 cargo test
    /// -- --ignored live_info`): a conversation that isn't yours (or doesn't exist) is "nothing
    /// yet" from meter and the broker, never an error; `BOTABOT_LIVE_CONTEXT` (one of yours)
    /// prints its Info.
    #[test]
    #[ignore]
    fn live_info() {
        let url = std::env::var("BOTABOT_LIVE_KAGENT").expect("BOTABOT_LIVE_KAGENT");
        let token = crate::backend::kagent::bearer("").expect("sign in to Botabot first");
        let nobody = "00000000-0000-0000-0000-000000000000";
        assert!(matches!(crate::backend::kagent::usage(&url, token.as_deref(), nobody), Ok(None)));
        assert!(matches!(crate::backend::confirm::held_summary(&url, token.as_deref(), nobody), Ok(None)));
        if let Ok(ctx) = std::env::var("BOTABOT_LIVE_CONTEXT") {
            let u = Got::from(crate::backend::kagent::usage(&url, token.as_deref(), &ctx));
            let children = usage_children(&[("kagent/assistant".into(), ctx.clone(), u.clone())]);
            println!("USAGE {:?}", usage_text(&combine_usage(&[("kagent/assistant".into(), ctx.clone(), u)])));
            let held: Vec<_> = std::iter::once(ctx).chain(children).map(|c| Got::from(crate::backend::confirm::held_summary(&url, token.as_deref(), &c))).collect();
            println!("HELD {:?}", held_text(&combine_held(&held)));
        }
    }

    #[test]
    fn ago_in_words() {
        assert_eq!(ago(Duration::from_secs(5)), "just now");
        assert_eq!(ago(Duration::from_secs(60)), "1 minute ago");
        assert_eq!(ago(Duration::from_secs(7_200)), "2 hours ago");
        assert_eq!(ago(Duration::from_secs(3 * 86_400)), "3 days ago");
    }
}
