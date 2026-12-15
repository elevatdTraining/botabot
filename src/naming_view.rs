//! Conversation names in the fleet: named by namer after the person's first and second message
//! (in the background, never holding up the conversation), renamed by the person (double-click
//! the title, or Rename), and "Name these for me" for older conversations still under a
//! placeholder. The rules and the network calls are in [`crate::naming`].

use std::collections::HashSet;
use std::time::SystemTime;

use gpui::{App, ClickEvent, Context, Entity, Focusable, KeyDownEvent, Task, Window, div, prelude::*, px};
use gpui_component::input::Input;

use super::{Fleet, NameConversations};
use crate::backend::BackendKind;
use crate::backend::kagent;
use crate::naming;
use crate::session::{Entry, Session};
use crate::theme;

#[derive(Default)]
pub struct Naming {
    /// Lead contexts being named after a turn: one naming at a time per conversation.
    busy: HashSet<String>,
    /// "Name these for me": how it's going, or how it went.
    status: Option<String>,
    running: bool,
    _batch: Option<Task<()>>,
}

/// One sidebar conversation, as naming sees it.
struct Conversation {
    members: Vec<Entity<Session>>,
    kagent_url: String,
    /// The first member's kagent context: where meter keeps the conversation's [`naming::Meta`].
    lead_ctx: Option<String>,
    name: String,
    manual: bool,
    /// The person's messages, oldest first (at most two).
    messages: Vec<String>,
}

/// Member names unchanged since `before`, and still not the person's own: safe to name.
fn unchanged(members: &[Entity<Session>], before: &str, cx: &App) -> bool {
    members.iter().all(|m| {
        let c = &m.read(cx).config;
        c.name == before && !c.manual_name
    })
}

impl Fleet {
    /// Session `ix`'s conversation, when it's one naming applies to: kagent, not a read-only view.
    fn naming_target(&self, ix: usize, cx: &App) -> Option<Conversation> {
        let group = self.members(ix, cx);
        let configs: Vec<_> = group.iter().map(|&i| &self.sessions[i].read(cx).config).collect();
        if configs.iter().any(|c| c.read_only || c.backend != BackendKind::Kagent) {
            return None;
        }
        let lead_ctx = configs.iter().find_map(|c| c.resume.clone().filter(|r| !r.trim().is_empty()));
        let mut timed: Vec<(SystemTime, String)> = Vec::new();
        for &i in &group {
            let s = self.sessions[i].read(cx);
            for (e, at) in s.transcript.iter().zip(&s.times) {
                if let Entry::User(t) = e {
                    timed.push((*at, t.clone()));
                }
            }
        }
        Some(Conversation {
            members: group.iter().map(|&i| self.sessions[i].clone()).collect(),
            kagent_url: configs[0].kagent_url.clone(),
            lead_ctx,
            name: configs[0].name.clone(),
            manual: configs.iter().any(|c| c.manual_name),
            messages: naming::person_messages(timed),
        })
    }

    /// A kagent turn in `session`'s conversation ended: after the person's first and second
    /// message, ask for a name (unless they named it). Runs in the background; failures are logged.
    pub(super) fn name_after_turn(&mut self, session: &Entity<Session>, cx: &mut Context<Self>) {
        let Some(ix) = self.sessions.iter().position(|s| s == session) else { return };
        let Some(c) = self.naming_target(ix, cx) else { return };
        let turns = u32::try_from(c.messages.len()).unwrap_or(u32::MAX);
        if !(1..=2).contains(&turns) {
            return;
        }
        let Some(lead) = c.lead_ctx.clone() else { return };
        if !self.naming.busy.insert(lead.clone()) {
            return;
        }
        let contexts: Vec<String> =
            c.members.iter().filter_map(|m| m.read(cx).config.resume.clone().filter(|r| !r.trim().is_empty())).collect();
        let (url, messages, manual, name) = (c.kagent_url.clone(), c.messages.clone(), c.manual, c.name.clone());
        let l = lead.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let token = kagent::bearer("")?;
                    if manual && turns == 1 {
                        // Named before kagent had the session: give kagent the name too.
                        let _ = naming::rename(&url, token.as_deref(), &contexts, None, &name, false);
                    }
                    naming::auto_name(&url, token.as_deref(), &l, turns, &messages, manual)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.naming.busy.remove(&lead);
                match result {
                    Ok(Some(name)) if unchanged(&c.members, &c.name, cx) => this.apply_name(&c.members, name, false, cx),
                    Ok(_) => {}
                    Err(e) => log::info!("naming conversation {lead}: {e:#}"),
                }
            });
        })
        .detach();
    }

    /// Puts `name` on every session of a conversation, here and in kagent. `manual`: the person
    /// chose it, so it's never named automatically again.
    fn apply_name(&mut self, members: &[Entity<Session>], name: String, manual: bool, cx: &mut Context<Self>) {
        for m in members {
            m.update(cx, |s, _| {
                s.config.name = name.clone();
                s.config.manual_name |= manual;
            });
        }
        self.save(cx);
        cx.notify();
        let configs: Vec<_> = members.iter().map(|m| m.read(cx).config.clone()).collect();
        let contexts: Vec<String> = configs.iter().filter_map(|c| c.resume.clone().filter(|r| !r.trim().is_empty())).collect();
        if contexts.is_empty() || configs.iter().any(|c| c.backend != BackendKind::Kagent || c.read_only) {
            return;
        }
        let url = configs[0].kagent_url.clone();
        let lead = contexts[0].clone();
        cx.background_executor()
            .spawn(async move {
                let result = kagent::bearer("").and_then(|t| naming::rename(&url, t.as_deref(), &contexts, Some(&lead), &name, manual));
                if let Err(e) = result {
                    log::info!("renaming conversation {lead}: {e:#}");
                }
            })
            .detach();
    }

    /// Opens the title for editing (double-click it, or Rename).
    pub(super) fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sel) = self.selected else { return };
        let config = &self.sessions[sel].read(cx).config;
        if config.read_only {
            return;
        }
        let name = config.name.clone();
        self.renaming = true;
        self.rename.update(cx, |i, cx| i.set_value(name, window, cx));
        window.focus(&self.rename.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.renaming {
            return;
        }
        self.renaming = false;
        if let Some(sel) = self.selected
            && let Some(name) = naming::clean_name(&self.rename.read(cx).value())
        {
            let members: Vec<Entity<Session>> = self.members(sel, cx).into_iter().map(|i| self.sessions[i].clone()).collect();
            let same = members.iter().all(|m| m.read(cx).config.name == name && m.read(cx).config.manual_name);
            if !same {
                self.apply_name(&members, name, true, cx);
            }
        }
        window.focus(&self.prompt.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.renaming {
            self.renaming = false;
            cx.notify();
        }
    }

    /// The conversation title in the header: plain text (names are untrusted), double-click to
    /// rename; the name field while renaming.
    pub(super) fn render_title(&self, name: String, read_only: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.renaming {
            return div()
                .w(px(360.))
                .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                    if e.keystroke.key == "escape" {
                        this.cancel_rename(cx)
                    }
                }))
                .child(Input::new(&self.rename))
                .into_any_element();
        }
        div()
            .id("conversation-title")
            .min_w(px(0.))
            .truncate()
            .text_lg()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .child(name)
            .when(!read_only, |d| {
                d.on_click(cx.listener(|this, e: &ClickEvent, window, cx| {
                    if e.click_count() == 2 {
                        this.start_rename(window, cx)
                    }
                }))
            })
            .into_any_element()
    }

    /// Conversations "Name these for me" would name: kagent, a placeholder name, not named by
    /// the person, with something said in them.
    fn unnamed(&self, cx: &App) -> Vec<Conversation> {
        self.leads(cx)
            .into_iter()
            .filter_map(|ix| {
                let agents: Vec<String> = self.members(ix, cx).iter().map(|&i| self.sessions[i].read(cx).config.kagent_agent.clone()).collect();
                // The cheap test first: this runs on every repaint of the sidebar.
                if !naming::is_placeholder(&self.sessions[ix].read(cx).config.name, &agents) {
                    return None;
                }
                let c = self.naming_target(ix, cx)?;
                naming::batch_candidate(&c.name, &agents, c.manual, c.lead_ctx.is_some(), !c.messages.is_empty()).then_some(c)
            })
            .collect()
    }

    /// "Name these for me": names each unnamed conversation in turn, spaced for namer's limit.
    pub(super) fn on_name_conversations(&mut self, _: &NameConversations, _: &mut Window, cx: &mut Context<Self>) {
        self.name_conversations(cx);
    }

    fn name_conversations(&mut self, cx: &mut Context<Self>) {
        if self.naming.running {
            return;
        }
        let jobs = self.unnamed(cx);
        let total = jobs.len();
        if total == 0 {
            self.naming.status = Some("Every conversation has a name.".into());
            self.clear_naming_status_later(cx);
            cx.notify();
            return;
        }
        self.naming.running = true;
        self.naming.status = Some(format!("Naming 1 of {total}…"));
        self.naming._batch = Some(cx.spawn(async move |this, cx| {
            let mut named = 0;
            for (n, c) in jobs.into_iter().enumerate() {
                if n > 0 {
                    cx.background_executor().timer(naming::BATCH_SPACING).await;
                }
                let alive = this.update(cx, |this, cx| {
                    this.naming.status = Some(format!("Naming {} of {total}…", n + 1));
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
                let lead = c.lead_ctx.clone().unwrap_or_default();
                let mut result = suggest(cx, &c, &lead).await;
                if result.as_ref().is_err_and(kagent::is_rate_limited) {
                    cx.background_executor().timer(naming::RATE_LIMIT_PAUSE).await;
                    result = suggest(cx, &c, &lead).await;
                }
                let _ = this.update(cx, |this, cx| match result {
                    Ok(Some(name)) if unchanged(&c.members, &c.name, cx) => {
                        this.apply_name(&c.members, name, false, cx);
                        named += 1;
                    }
                    Ok(_) => {}
                    Err(e) => log::info!("naming conversation {lead}: {e:#}"),
                });
            }
            let _ = this.update(cx, |this, cx| {
                this.naming.running = false;
                this.naming.status = Some(match named {
                    0 => "No new names this time.".to_owned(),
                    1 => "Named 1 conversation.".to_owned(),
                    n => format!("Named {n} conversations."),
                });
                this.clear_naming_status_later(cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn clear_naming_status_later(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_secs(8)).await;
            let _ = this.update(cx, |this, cx| {
                if !this.naming.running {
                    this.naming.status = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The sidebar's "Name these for me" row: offered while conversations are unnamed, and how
    /// it's going once started.
    pub(super) fn render_name_these(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let row = || div().px_3().py_1().text_xs();
        if let Some(status) = &self.naming.status {
            return Some(row().text_color(theme::text_muted()).child(status.clone()).into_any_element());
        }
        let count = self.unnamed(cx).len();
        (count > 0).then(|| {
            row()
                .id("name-these")
                .rounded_md()
                .cursor_pointer()
                .text_color(theme::accent())
                .hover(|st| st.bg(theme::hover_bg()))
                .child(if count == 1 { "Name this conversation for me".to_owned() } else { format!("Name these {count} for me") })
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.name_conversations(cx)))
                .into_any_element()
        })
    }
}

/// namer's name for one conversation of "Name these for me", off the UI thread.
async fn suggest(cx: &mut gpui::AsyncApp, c: &Conversation, lead: &str) -> anyhow::Result<Option<String>> {
    let (url, lead, messages) = (c.kagent_url.clone(), lead.to_owned(), c.messages.clone());
    cx.background_executor()
        .spawn(async move {
            let token = kagent::bearer("")?;
            naming::suggest(&url, token.as_deref(), &lead, &messages)
        })
        .await
}
