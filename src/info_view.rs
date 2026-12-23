//! The conversation's Info pane (⌘I / Ctrl+I, or ⓘ in the conversation header): a panel on the
//! right with what the conversation used and how it was kept safe, like Get Info in Finder. The
//! wording and the sums are in [`crate::info`].
//!
//! It never holds up the conversation: everything from the network is fetched in the background
//! when the pane opens (or shows another conversation) and when a turn ends, and a failed fetch
//! only says "unavailable". Results that come back after a sign-out or sign-in, or after a newer
//! fetch started, are dropped.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::{Instant, SystemTime};

use gpui::{App, ClickEvent, Context, Entity, EntityId, FontWeight, SharedString, Task, div, prelude::*, px};

use super::{Fleet, Kind, ToggleInfo, button};
use crate::backend::confirm::{self, HeldCounts};
use crate::backend::{BackendKind, SessionConfig, kagent};
use crate::info::{self, Got, HeldState, UsageState};
use crate::session::{Entry, Session, Step};
use crate::{auth, theme};

/// The pane's width.
const WIDTH: f32 = 340.;

#[derive(Default)]
pub struct Info {
    pub(super) open: bool,
    epoch: info::Epoch,
    schedule: info::Schedule<EntityId>,
    /// The conversation shown (its first session).
    shown: Option<EntityId>,
    /// What was fetched, per conversation (its first session).
    fetched: HashMap<EntityId, Fetched>,
    /// The pane's figures, worked out again only when what they're made of changed.
    model: Option<(u64, Model)>,
    _fetch: Option<Task<()>>,
    _debounce: Option<Task<()>>,
}

impl Info {
    /// Signed out, or someone signed in: drop what's shown and anything on its way back.
    pub(super) fn reset(&mut self) {
        let (open, mut epoch) = (self.open, std::mem::take(&mut self.epoch));
        epoch.reset();
        *self = Info { open, epoch, ..Default::default() };
    }
}

/// What the network said about one conversation.
#[derive(Default)]
struct Fetched {
    usage: UsageState,
    held: HeldState,
    /// Delegated conversations' agents meter confirmed (for the agents line).
    child_agents: Vec<String>,
    /// Each member's stored history in kagent.
    history: HashMap<EntityId, Stored>,
    /// Accounts the delegated Forge conversations used, from their own stored history.
    child_accounts: Vec<&'static str>,
    /// Bumped on every change, for the figures' cache.
    version: u64,
}

/// What a member's whole stored history says (its transcript holds only the latest part).
struct Stored {
    steps: Vec<Step>,
    first: Option<SystemTime>,
    messages: usize,
}

/// The pane's figures.
struct Model {
    first: Option<SystemTime>,
    last: Option<SystemTime>,
    messages: usize,
    models: Vec<String>,
    agent_lines: Vec<String>,
    usage: info::UsageText,
    held: Vec<String>,
    activity: Vec<String>,
    accounts: Vec<&'static str>,
    protection: Vec<String>,
}

/// What a fetch needs of one member.
struct Member {
    id: EntityId,
    config: SessionConfig,
}

/// The first conversational entry's time and the person's messages, in entries.
fn first_and_messages<'a>(entries: impl IntoIterator<Item = (&'a Entry, &'a SystemTime)>) -> (Option<SystemTime>, usize) {
    let (mut first, mut messages) = (None::<SystemTime>, 0);
    for (e, at) in entries {
        if *at != SystemTime::UNIX_EPOCH && matches!(e, Entry::User(_) | Entry::Assistant(_)) {
            first = Some(first.map_or(*at, |f| f.min(*at)));
        }
        if let Entry::User(t) = e
            && !crate::naming::is_automatic(t)
        {
            messages += 1;
        }
    }
    (first, messages)
}

fn ctx_of(c: &SessionConfig) -> Option<String> {
    c.resume.clone().map(|r| r.trim().to_owned()).filter(|r| !r.is_empty())
}

impl Fleet {
    pub(super) fn on_toggle_info(&mut self, _: &ToggleInfo, _: &mut gpui::Window, cx: &mut Context<Self>) {
        self.toggle_info(cx);
    }

    /// Opening the pane fetches afresh.
    pub(super) fn toggle_info(&mut self, cx: &mut Context<Self>) {
        // Only a conversation has Info: not the new-conversation form or Schedules.
        if !self.info.open && (self.composing || self.scheduling || self.selected.is_none()) {
            return;
        }
        self.info.open = !self.info.open;
        if self.info.open
            && let Some(lead) = self.info_lead(cx).map(|i| self.sessions[i].entity_id())
        {
            self.info.shown = Some(lead);
            self.info.schedule.force();
            self.fetch_info(lead, cx);
        }
        cx.notify();
    }

    /// The first session of the shown conversation.
    fn info_lead(&self, cx: &App) -> Option<usize> {
        let sel = self.selected?;
        self.members(sel, cx).first().copied()
    }

    /// A turn ended in `session`: refresh the pane if it shows that conversation.
    pub(super) fn info_after_turn(&mut self, session: &Entity<Session>, cx: &mut Context<Self>) {
        if !self.info.open {
            return;
        }
        let Some(lead_ix) = self.info_lead(cx) else { return };
        if self.members(lead_ix, cx).iter().any(|&i| &self.sessions[i] == session) {
            let lead = self.sessions[lead_ix].entity_id();
            self.info.schedule.force();
            self.fetch_info(lead, cx);
        }
    }

    /// The pane now shows `lead`: fetch it once switching has paused, unless it's fresh.
    fn info_switched(&mut self, lead: EntityId, cx: &mut Context<Self>) {
        self.info.shown = Some(lead);
        self.info.schedule.switch_to(lead, Instant::now());
        self.info._debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(info::DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                if this.info.open
                    && this.info.shown == Some(lead)
                    && let Some(k) = this.info.schedule.due(Instant::now())
                {
                    this.fetch_info(k, cx);
                }
            });
        }));
    }

    /// Fetches usage, held calls and stored history for conversation `lead`, in the background.
    /// A later fetch, or an account change, drops this one's results.
    fn fetch_info(&mut self, lead: EntityId, cx: &mut Context<Self>) {
        let Some(lead_ix) = self.sessions.iter().position(|s| s.entity_id() == lead) else { return };
        let group = self.members(lead_ix, cx);
        // A demo's made-up session isn't kagent's: nothing to fetch.
        if group.iter().any(|&i| self.sessions[i].read(cx).config.demo) {
            return;
        }
        let ticket = self.info.epoch.begin(auth::account_epoch());
        let started = Instant::now();
        let members: Vec<Member> = group
            .iter()
            .map(|&i| Member { id: self.sessions[i].entity_id(), config: self.sessions[i].read(cx).config.clone() })
            .filter(|m| m.config.backend == BackendKind::Kagent)
            .collect();

        self.info._fetch = Some(cx.spawn(async move |this, cx| {
            let jobs: Vec<(String, String, String)> =
                members.iter().filter_map(|m| Some((m.config.kagent_agent.clone(), ctx_of(&m.config)?, m.config.kagent_url.clone()))).collect();
            let url = members.first().map(|m| m.config.kagent_url.clone()).unwrap_or_default();
            // Applies `f` to this conversation's results if the fetch is still current.
            let apply = |this: &gpui::WeakEntity<Fleet>, cx: &mut gpui::AsyncApp, f: Box<dyn FnOnce(&mut Fetched)>| {
                this.update(cx, |this, cx| {
                    let ok = this.info.epoch.current(ticket, auth::account_epoch());
                    if ok {
                        let entry = this.info.fetched.entry(lead).or_default();
                        f(entry);
                        entry.version += 1;
                        cx.notify();
                    }
                    ok
                })
                .unwrap_or(false)
            };

            // Usage, from meter.
            let j = jobs.clone();
            let parts: Vec<info::Part> = cx
                .background_executor()
                .spawn(async move {
                    let token = kagent::bearer("");
                    j.into_iter()
                        .map(|(agent, ctx, url)| {
                            let got = match &token {
                                Ok(t) => Got::from(kagent::usage(&url, t.as_deref(), &ctx)),
                                Err(_) => Got::Failed,
                            };
                            if got == Got::Failed {
                                log::info!("info: usage for {ctx} unavailable");
                            }
                            (agent, ctx, got)
                        })
                        .collect()
                })
                .await;
            let children = info::usage_children(&parts);
            let confirmed: Vec<(String, String)> = parts
                .iter()
                .filter_map(|(_, _, g)| if let Got::Some(u) = g { Some(u.children.iter().map(|c| (c.agent.clone(), c.context.clone()))) } else { None })
                .flatten()
                .collect();
            let child_agents: Vec<String> = confirmed.iter().map(|(a, _)| a.clone()).collect();
            let usage = info::combine_usage(&parts);
            if !apply(&this, cx, Box::new(move |f| {
                f.usage = usage;
                f.child_agents = child_agents;
            })) {
                return;
            }

            // Held calls, from the broker: the members' own and the delegated conversations meter
            // confirmed are the person's, each once.
            let mut contexts: Vec<String> = jobs.iter().map(|(_, c, _)| c.clone()).collect();
            for c in children {
                if !contexts.contains(&c) {
                    contexts.push(c);
                }
            }
            let u = url.clone();
            let held: Vec<Got<HeldCounts>> = cx
                .background_executor()
                .spawn(async move {
                    let token = kagent::bearer("");
                    contexts
                        .iter()
                        .map(|ctx| match &token {
                            Ok(t) => Got::from(confirm::held_summary(&u, t.as_deref(), ctx)),
                            Err(_) => Got::Failed,
                        })
                        .collect()
                })
                .await;
            let held = info::combine_held(&held);
            if !apply(&this, cx, Box::new(move |f| f.held = held)) {
                return;
            }

            // Stored history: the members' whole conversations (the transcript holds only the
            // latest part), and the delegated Forge conversations' own steps for Accounts.
            let (history, child_accounts): (Vec<(EntityId, Stored)>, Vec<&'static str>) = cx
                .background_executor()
                .spawn(async move {
                    let steps_of = |config: &SessionConfig| -> Option<Vec<(SystemTime, Entry)>> {
                        let events = kagent::load_history(config).ok()?;
                        Some(crate::history::timed_entries_from_events(events, usize::MAX))
                    };
                    let history = members
                        .iter()
                        .filter(|m| ctx_of(&m.config).is_some())
                        .filter_map(|m| {
                            let entries = steps_of(&m.config)?;
                            let (first, messages) = first_and_messages(entries.iter().map(|(t, e)| (e, t)));
                            let steps = entries.iter().filter_map(|(_, e)| step_of(e).cloned()).collect();
                            Some((m.id, Stored { steps, first, messages }))
                        })
                        .collect();
                    let mut accounts: Vec<&'static str> = Vec::new();
                    for (agent, ctx) in confirmed.iter().filter(|(a, _)| crate::agents::is_forge(a)) {
                        let config = SessionConfig {
                            backend: BackendKind::Kagent,
                            kagent_url: url.clone(),
                            kagent_agent: agent.clone(),
                            resume: Some(ctx.clone()),
                            read_only: true,
                            ..Default::default()
                        };
                        for (_, e) in steps_of(&config).unwrap_or_default() {
                            if let Some(a) = step_of(&e).and_then(|s| s.account)
                                && !accounts.contains(&a)
                            {
                                accounts.push(a);
                            }
                        }
                    }
                    (history, accounts)
                })
                .await;
            if apply(&this, cx, Box::new(move |f| {
                f.history = history.into_iter().collect();
                f.child_accounts = child_accounts;
            })) {
                // Every section landed: fresh for a while. A dropped fetch never gets here.
                let _ = this.update(cx, |this, _| this.info.schedule.landed(lead, started));
            }
        }));
    }

    /// A key for everything the figures are made of but the network results' version.
    fn info_key(&self, group: &[usize], version: u64, cx: &App) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        version.hash(&mut h);
        for &i in group {
            let s = self.sessions[i].read(cx);
            (self.sessions[i].entity_id(), s.transcript.len(), s.times.last(), s.model.as_deref(), s.config.backend == BackendKind::Kagent).hash(&mut h);
            // A step settles in place (Forge's title), without changing the length.
            if let Some(Entry::Tool { result, .. }) = s.transcript.last() {
                result.is_some().hash(&mut h);
            }
        }
        h.finish()
    }

    fn info_model(&self, group: &[usize], fetched: Option<&Fetched>, cx: &App) -> Model {
        let mut agents: Vec<String> = Vec::new();
        let mut models: Vec<String> = Vec::new();
        let mut steps: Vec<Step> = Vec::new();
        let (mut first, mut last): (Option<SystemTime>, Option<SystemTime>) = (None, None);
        let mut messages = 0usize;
        let (mut kagent_any, mut local_any) = (false, false);
        for &i in group {
            let s = self.sessions[i].read(cx);
            let kagent = s.config.backend == BackendKind::Kagent;
            kagent_any |= kagent;
            local_any |= !kagent;
            agents.push(if kagent { s.config.kagent_agent.clone() } else { "Claude Code".to_owned() });
            let model = s.model.clone().filter(|m| !m.is_empty()).or_else(|| Some(s.config.model.clone()).filter(|m| !m.trim().is_empty()));
            if let Some(m) = model.map(|m| info::human_model(&m))
                && !models.contains(&m)
            {
                models.push(m);
            }
            let live: Vec<&Step> = steps_of(&s.transcript);
            let (t_first, t_messages) = first_and_messages(s.transcript.iter().zip(&s.times));
            let stored = fetched.and_then(|f| f.history.get(&self.sessions[i].entity_id()));
            match stored {
                // The longer of the two: the stored history may miss a turn still running.
                Some(h) if h.steps.len() > live.len() => steps.extend(h.steps.iter().cloned()),
                _ => steps.extend(live.into_iter().cloned()),
            }
            let m_first = [t_first, stored.and_then(|h| h.first)].into_iter().flatten().min();
            first = [first, m_first].into_iter().flatten().min();
            messages += t_messages.max(stored.map_or(0, |h| h.messages));
            if let Some(t) = crate::session::last_turn(&s.transcript, &s.times) {
                last = Some(last.map_or(t, |l| l.max(t)));
            }
        }
        let mut facts = info::facts(&steps);
        let child_agents = fetched.map(|f| f.child_agents.clone()).unwrap_or_default();
        for a in fetched.map(|f| f.child_accounts.clone()).unwrap_or_default() {
            if !facts.accounts.contains(&a) {
                facts.accounts.push(a);
            }
        }
        facts.accounts.sort_by_key(|a| ["Microsoft 365", "GitHub", "Linear"].iter().position(|x| x == a));
        let mut all_agents = agents.clone();
        all_agents.extend(facts.delegated.iter().map(|(a, _)| a.clone()));
        all_agents.extend(child_agents.iter().cloned());
        let (usage, held) = match fetched {
            Some(f) => (&f.usage, &f.held),
            None => (&UsageState::Loading, &HeldState::Loading),
        };
        // The broker saw the conversation read mail: the after-mail clauses apply too.
        let tainted = matches!(held, HeldState::Counts { counts: HeldCounts { tainted: true, .. }, .. });
        Model {
            first,
            last,
            messages,
            models,
            agent_lines: info::agent_lines(&agents, &facts.delegated, &child_agents),
            usage: info::usage_text(usage),
            held: info::held_text(held),
            activity: info::activity_lines(&facts),
            protection: info::protection(kagent_any, local_any, facts.read_mail || tainted, &all_agents),
            accounts: facts.accounts,
        }
    }

    pub(super) fn render_info(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.info.open || self.composing || self.scheduling {
            return None;
        }
        let lead_ix = self.info_lead(cx)?;
        let lead = self.sessions[lead_ix].entity_id();
        if self.info.shown != Some(lead) {
            self.info_switched(lead, cx);
        }
        let group = self.members(lead_ix, cx);
        let fetched = self.info.fetched.get(&lead);
        let key = self.info_key(&group, fetched.map_or(0, |f| f.version), cx);
        if self.info.model.as_ref().is_none_or(|(k, _)| *k != key) {
            let model = self.info_model(&group, fetched, cx);
            self.info.model = Some((key, model));
        }
        let (_, m) = self.info.model.as_ref()?;

        let lead_cfg = &self.sessions[lead_ix].read(cx).config;
        let (read_only, name) = (lead_cfg.read_only, lead_cfg.name.clone());
        let now = SystemTime::now();
        let since = |t: Option<SystemTime>| t.and_then(|t| now.duration_since(t).ok()).map(info::ago);
        let mut general: Vec<(&'static str, String)> = Vec::new();
        if let Some(s) = since(m.first) {
            general.push(("Started", s));
        }
        if let Some(s) = since(m.last) {
            general.push(("Last activity", s));
        }
        general.push(("Your messages", m.messages.to_string()));
        if !m.models.is_empty() {
            general.push(("Model", m.models.join(", ")));
        }
        let usage = m.usage.clone();
        let (held, activity, accounts, protection, agent_lines) =
            (m.held.clone(), m.activity.clone(), m.accounts.clone(), m.protection.clone(), m.agent_lines.join(", "));

        let section = |title: &'static str| {
            div()
                .pt_3()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::text_muted())
                .child(title)
        };
        let row = |label: SharedString, value: SharedString| {
            div()
                .flex()
                .justify_between()
                .gap_3()
                .child(div().text_color(theme::text_muted()).child(label))
                .child(div().min_w(px(0.)).text_right().child(value))
        };
        let line = |text: String| div().child(text);
        let faint = |text: String| div().text_xs().text_color(theme::text_faint()).child(text);

        let panel = div()
            .id("info-pane")
            .w(px(WIDTH))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_l_1()
            .border_color(theme::border())
            .bg(theme::panel_bg())
            .px_4()
            .py_3()
            .flex()
            .flex_col()
            .gap_1()
            .text_sm()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Info"))
                    .child(
                        button("info-close", "Close", Kind::Ghost)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_info(cx))),
                    ),
            )
            // General
            .child(section("GENERAL"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w(px(0.)).font_weight(FontWeight::SEMIBOLD).child(name))
                    .when(!read_only, |d| {
                        d.child(
                            button("info-rename", "Rename", Kind::Ghost)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.start_rename(window, cx))),
                        )
                    }),
            )
            .when(read_only, |d| d.child(faint("A read-only view of work another agent did for your assistant.".into())))
            .children(general.into_iter().map(|(l, v)| row(l.into(), v.into())))
            .child(row("Agents".into(), agent_lines.into()))
            // Usage
            .child(section("USAGE"))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(usage.headline))
            .children(usage.note.map(|n| faint(n.to_owned())))
            .children(usage.rows.into_iter().map(|[model, tokens, cost]| {
                div()
                    .flex()
                    .flex_col()
                    .child(row(model.into(), cost.into()))
                    .child(faint(tokens))
            }))
            .when(!usage.by_agent.is_empty(), |d| {
                d.child(faint("By agent".into()))
                    .children(usage.by_agent.into_iter().map(|[agent, cost]| row(agent.into(), cost.into())))
            })
            .child(faint("Estimates for your information, not a bill.".into()))
            // Activity
            .child(section("ACTIVITY"))
            .when(activity.is_empty(), |d| d.child(faint("No steps yet".into())))
            .children(activity.into_iter().map(line))
            .child(faint("Held for your OK".into()))
            .children(held.into_iter().map(line))
            // Accounts
            .child(section("ACCOUNTS"))
            .when(accounts.is_empty(), |d| d.child(faint("No connected accounts used".into())))
            .children(accounts.iter().map(|a| line((*a).to_owned())))
            // Protection
            .child(section("PROTECTION"))
            .children(protection.into_iter().map(|p| line(format!("· {p}"))))
            .child(
                div()
                    .id("info-safety")
                    .pt_1()
                    .text_color(theme::accent())
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .child("How Botabot keeps this safe")
                    .on_click(|_, _, cx| cx.open_url(&info::safety_url())),
            );
        Some(panel.into_any_element())
    }
}

fn step_of(e: &Entry) -> Option<&Step> {
    if let Entry::Tool { step, .. } = e { Some(step) } else { None }
}

fn steps_of(transcript: &[Entry]) -> Vec<&Step> {
    transcript.iter().filter_map(step_of).collect()
}
