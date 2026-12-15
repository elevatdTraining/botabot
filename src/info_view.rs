//! The conversation's Info pane (⌘I / Ctrl+I, or ⓘ in the conversation header): a panel on the
//! right with what the conversation used and how it was kept safe, like Get Info in Finder. The
//! wording and the sums are in [`crate::info`].
//!
//! It never holds up the conversation: everything from the network is fetched in the background
//! when the pane opens (or shows another conversation) and when a turn ends, and a failed fetch
//! only says "unavailable". Results that come back after a sign-out or sign-in, or after a newer
//! fetch started, are dropped.

use std::collections::HashMap;
use std::time::SystemTime;

use gpui::{App, ClickEvent, Context, Entity, EntityId, FontWeight, SharedString, Task, div, prelude::*, px};

use super::{Fleet, Kind, ToggleInfo, button};
use crate::backend::confirm::{self, HeldCounts};
use crate::backend::{BackendKind, SessionConfig, kagent};
use crate::info::{self, Got, HeldState, UsageState};
use crate::session::{Entry, Session, Step};
use crate::theme;

/// The pane's width.
const WIDTH: f32 = 340.;

#[derive(Default)]
pub struct Info {
    pub(super) open: bool,
    epoch: info::Epoch,
    /// The conversation (its first session) the results below are for.
    shown: Option<EntityId>,
    usage: UsageState,
    held: HeldState,
    /// Delegated conversations meter confirmed (for the agents line).
    child_agents: Vec<String>,
    /// Each member's steps from kagent's stored history, when that has more than its transcript.
    history: HashMap<EntityId, Vec<Step>>,
    _task: Option<Task<()>>,
}

impl Info {
    /// Signed out, or someone signed in: drop what's shown and anything on its way back.
    pub(super) fn reset(&mut self) {
        let (open, mut epoch) = (self.open, std::mem::take(&mut self.epoch));
        epoch.reset();
        *self = Info { open, epoch, ..Default::default() };
    }
}

/// What a fetch needs of one member.
struct Member {
    id: EntityId,
    config: SessionConfig,
}

impl Fleet {
    pub(super) fn on_toggle_info(&mut self, _: &ToggleInfo, _: &mut gpui::Window, cx: &mut Context<Self>) {
        self.toggle_info(cx);
    }

    pub(super) fn toggle_info(&mut self, cx: &mut Context<Self>) {
        // Only a conversation has Info: not the new-conversation form or Schedules.
        if !self.info.open && (self.composing || self.scheduling || self.selected.is_none()) {
            return;
        }
        self.info.open = !self.info.open;
        if self.info.open {
            self.info.shown = None; // fetch afresh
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
        let Some(sel) = self.selected else { return };
        if self.members(sel, cx).iter().any(|&i| &self.sessions[i] == session) {
            self.refresh_info(cx);
        }
    }

    /// Fetches usage, held calls and stored history for the shown conversation, in the background.
    fn refresh_info(&mut self, cx: &mut Context<Self>) {
        let Some(sel) = self.selected else { return };
        let group = self.members(sel, cx);
        let lead = self.sessions[group[0]].entity_id();
        if self.info.shown != Some(lead) {
            self.info.usage = UsageState::Loading;
            self.info.held = HeldState::Loading;
            self.info.child_agents.clear();
            self.info.history.clear();
        }
        self.info.shown = Some(lead);
        let ticket = self.info.epoch.begin();
        let members: Vec<Member> = group
            .iter()
            .map(|&i| Member { id: self.sessions[i].entity_id(), config: self.sessions[i].read(cx).config.clone() })
            .filter(|m| m.config.backend == BackendKind::Kagent)
            .collect();
        // The coder conversations the steps link to: their held calls are this conversation's too.
        let linked: Vec<String> =
            group.iter().flat_map(|&i| crate::session::child_contexts(&self.sessions[i].read(cx).transcript)).collect();
        let transcript_steps: HashMap<EntityId, usize> =
            group.iter().map(|&i| (self.sessions[i].entity_id(), steps_of(&self.sessions[i].read(cx).transcript).len())).collect();

        self.info._task = Some(cx.spawn(async move |this, cx| {
            let ctx_of = |c: &SessionConfig| c.resume.clone().map(|r| r.trim().to_owned()).filter(|r| !r.is_empty());
            let jobs: Vec<(String, String, String)> =
                members.iter().filter_map(|m| Some((m.config.kagent_agent.clone(), ctx_of(&m.config)?, m.config.kagent_url.clone()))).collect();
            let url = members.first().map(|m| m.config.kagent_url.clone()).unwrap_or_default();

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
            let child_agents: Vec<String> = parts
                .iter()
                .filter_map(|(_, _, g)| if let Got::Some(u) = g { Some(u.children.iter().map(|c| c.agent.clone())) } else { None })
                .flatten()
                .collect();
            let current = this
                .update(cx, |this, cx| {
                    let ok = this.info.epoch.current(ticket);
                    if ok {
                        this.info.usage = info::combine_usage(&parts);
                        this.info.child_agents = child_agents;
                        cx.notify();
                    }
                    ok
                })
                .unwrap_or(false);
            if !current {
                return;
            }

            // Held calls, from the broker: every member's context and every delegated one.
            let mut contexts: Vec<String> = jobs.iter().map(|(_, c, _)| c.clone()).collect();
            for c in children.into_iter().chain(linked) {
                if !contexts.contains(&c) {
                    contexts.push(c);
                }
            }
            let held: Vec<Got<HeldCounts>> = cx
                .background_executor()
                .spawn(async move {
                    let token = kagent::bearer("");
                    contexts
                        .iter()
                        .map(|ctx| match &token {
                            Ok(t) => Got::from(confirm::held_summary(&url, t.as_deref(), ctx)),
                            Err(_) => Got::Failed,
                        })
                        .collect()
                })
                .await;
            let current = this
                .update(cx, |this, cx| {
                    let ok = this.info.epoch.current(ticket);
                    if ok {
                        this.info.held = info::combine_held(&held);
                        cx.notify();
                    }
                    ok
                })
                .unwrap_or(false);
            if !current {
                return;
            }

            // Activity from kagent's stored history: the transcript holds only its latest part.
            let history: Vec<(EntityId, Vec<Step>)> = cx
                .background_executor()
                .spawn(async move {
                    members
                        .iter()
                        .filter(|m| ctx_of(&m.config).is_some())
                        .filter_map(|m| {
                            let events = kagent::load_history(&m.config).ok()?;
                            let entries = crate::history::timed_entries_from_events(events, usize::MAX);
                            let steps: Vec<Step> = entries.iter().filter_map(|(_, e)| step_of(e).cloned()).collect();
                            Some((m.id, steps))
                        })
                        .collect()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.info.epoch.current(ticket) {
                    this.info.history =
                        history.into_iter().filter(|(id, steps)| steps.len() > transcript_steps.get(id).copied().unwrap_or(0)).collect();
                    cx.notify();
                }
            });
        }));
    }

    pub(super) fn render_info(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.info.open || self.composing || self.scheduling {
            return None;
        }
        let lead_ix = self.info_lead(cx)?;
        let lead = self.sessions[lead_ix].entity_id();
        if self.info.shown != Some(lead) {
            self.refresh_info(cx);
        }
        let group = self.members(lead_ix, cx);

        // General.
        let lead_cfg = self.sessions[lead_ix].read(cx).config.clone();
        let mut agents: Vec<String> = Vec::new();
        let mut models: Vec<String> = Vec::new();
        let mut steps: Vec<Step> = Vec::new();
        let (mut first, mut last): (Option<SystemTime>, Option<SystemTime>) = (None, None);
        let mut messages = 0usize;
        let mut kagent_any = false;
        for &i in &group {
            let s = self.sessions[i].read(cx);
            agents.push(if s.config.backend == BackendKind::Kagent { s.config.kagent_agent.clone() } else { "Claude Code".to_owned() });
            kagent_any |= s.config.backend == BackendKind::Kagent;
            let model = s.model.clone().filter(|m| !m.is_empty()).or_else(|| Some(s.config.model.clone()).filter(|m| !m.trim().is_empty()));
            if let Some(m) = model.map(|m| info::human_model(&m))
                && !models.contains(&m)
            {
                models.push(m);
            }
            match self.info.history.get(&self.sessions[i].entity_id()) {
                Some(h) => steps.extend(h.iter().cloned()),
                None => steps.extend(steps_of(&s.transcript).into_iter().cloned()),
            }
            for (e, at) in s.transcript.iter().zip(&s.times) {
                if *at == SystemTime::UNIX_EPOCH {
                    continue;
                }
                if matches!(e, Entry::User(_) | Entry::Assistant(_)) {
                    first = Some(first.map_or(*at, |f| f.min(*at)));
                }
                if let Entry::User(t) = e
                    && !crate::naming::is_automatic(t)
                {
                    messages += 1;
                }
            }
            if let Some(t) = crate::session::last_turn(&s.transcript, &s.times) {
                last = Some(last.map_or(t, |l| l.max(t)));
            }
        }
        let facts = info::facts(&steps);
        let mut all_agents = agents.clone();
        all_agents.extend(facts.delegated.iter().map(|(a, _)| a.clone()));
        all_agents.extend(self.info.child_agents.iter().cloned());
        let agent_lines = info::agent_lines(&agents, &facts.delegated, &self.info.child_agents);
        let now = SystemTime::now();
        let since = |t: Option<SystemTime>| t.and_then(|t| now.duration_since(t).ok()).map(info::ago);

        let mut general: Vec<(&'static str, String)> = Vec::new();
        if let Some(s) = since(first) {
            general.push(("Started", s));
        }
        if let Some(s) = since(last) {
            general.push(("Last activity", s));
        }
        general.push(("Your messages", messages.to_string()));
        if !models.is_empty() {
            general.push(("Model", models.join(", ")));
        }

        let usage = info::usage_text(&self.info.usage);
        // Read-only views and old conversations still get the broker's counts; the protection
        // clause about mail also follows a conversation the broker saw read mail.
        let tainted = matches!(self.info.held, HeldState::Counts { counts: HeldCounts { tainted: true, .. }, .. });
        let protection = info::protection(kagent_any, facts.read_mail || tainted, &all_agents);
        let held = info::held_text(&self.info.held);
        let activity = info::activity_lines(&facts);

        let read_only = lead_cfg.read_only;
        let name = lead_cfg.name.clone();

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
            .child(row("Agents".into(), agent_lines.join(", ").into()))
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
            .when(facts.accounts.is_empty(), |d| d.child(faint("No connected accounts used".into())))
            .children(facts.accounts.iter().map(|a| line((*a).to_owned())))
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
