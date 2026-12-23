//! Conversation names in the fleet: named by namer after the person's first and second message
//! (in the background, never holding up the conversation), renamed by the person (double-click
//! the title, or Rename), and "Name these for me" for older conversations still under a
//! placeholder. The rules and the network calls are in [`crate::naming`].
//!
//! Everything that comes back from the network is checked against the account [`Naming`] was
//! started for: signing out (or in as someone else) drops it, and stops "Name these for me".

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::time::{Duration, SystemTime};

use gpui::{App, ClickEvent, Context, Entity, Focusable, KeyDownEvent, Task, Window, div, prelude::*, px};
use gpui_component::input::{Escape, Input};

use super::{Fleet, NameConversations};
use crate::backend::BackendKind;
use crate::backend::kagent;
use crate::naming;
use crate::session::{Entry, Session};
use crate::theme;

/// When a member's kagent rename failed, it's tried once more after this.
const RENAME_RETRY: Duration = Duration::from_secs(30);

#[derive(Default)]
pub struct Naming {
    /// Bumped on every sign-in and sign-out: work started for an earlier account is dropped.
    generation: u64,
    /// The account epoch this naming belongs to ([`crate::auth::account_epoch`]): a change made
    /// in Settings drops results in flight even before the fleet takes it in.
    account: u64,
    /// Lead contexts being named after a turn: one naming at a time per conversation.
    busy: HashSet<String>,
    /// A later turn ended while its conversation was being named: name it again afterwards.
    queued: HashSet<String>,
    /// "Name these for me": how it's going, or how it went.
    status: Option<String>,
    running: bool,
    _batch: Option<Task<()>>,
    /// How many conversations "Name these for me" would name, and the fleet state it was
    /// counted for (see [`Fleet::refresh_unnamed`]).
    unnamed: usize,
    unnamed_for: Option<u64>,
}

impl Naming {
    /// Signed out, or someone signed in: forget all naming in flight and stop the batch.
    pub(super) fn reset(&mut self) {
        let generation = self.generation + 1;
        *self = Naming { generation, account: crate::auth::account_epoch(), ..Default::default() };
    }

    /// Starts naming conversation `lead` for the current account. None when it's already being
    /// named: it's queued to run again once that's done.
    fn begin(&mut self, lead: &str) -> Option<u64> {
        if self.busy.insert(lead.to_owned()) {
            Some(self.generation)
        } else {
            self.queued.insert(lead.to_owned());
            None
        }
    }

    /// Naming `lead`, started in `generation`, came back. (still current, run it again).
    fn finish(&mut self, lead: &str, generation: u64) -> (bool, bool) {
        if !self.current(generation) {
            return (false, false);
        }
        self.busy.remove(lead);
        (true, self.queued.remove(lead))
    }

    fn current(&self, generation: u64) -> bool {
        generation == self.generation && self.account == crate::auth::account_epoch()
    }
}

/// One sidebar conversation, as naming sees it.
struct Conversation {
    members: Vec<Entity<Session>>,
    agents: Vec<String>,
    kagent_url: String,
    /// The first member's kagent context: where meter keeps the conversation's [`naming::Meta`].
    lead_ctx: Option<String>,
    name: String,
    manual: bool,
    auto_named: bool,
    /// The person's messages, oldest first (Botabot's automatic ones left out).
    messages: Vec<String>,
}

/// Member names unchanged since `before`, and still not the person's own: safe to name.
fn unchanged(members: &[Entity<Session>], before: &str, cx: &App) -> bool {
    members.iter().all(|m| {
        let c = &m.read(cx).config;
        c.name == before && !c.manual_name
    })
}

/// How a name came about.
#[derive(Clone, Copy, PartialEq)]
enum By {
    Person,
    Namer,
}

impl Fleet {
    /// Session `ix`'s conversation, when it's one naming applies to: kagent, not a read-only view.
    fn naming_target(&self, ix: usize, cx: &App) -> Option<Conversation> {
        let group = self.members(ix, cx);
        let configs: Vec<_> = group.iter().map(|&i| &self.sessions[i].read(cx).config).collect();
        // The pinned conversation is named after the person's ember, never by namer.
        if configs.iter().any(|c| c.read_only || c.pinned || c.backend != BackendKind::Kagent) {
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
            agents: configs.iter().map(|c| c.kagent_agent.clone()).collect(),
            kagent_url: configs[0].kagent_url.clone(),
            lead_ctx,
            name: configs[0].name.clone(),
            manual: configs.iter().any(|c| c.manual_name),
            auto_named: configs[0].auto_named,
            messages: naming::person_messages(timed),
        })
    }

    /// The conversation's members that are still in the fleet.
    fn present(&self, members: &[Entity<Session>]) -> Vec<Entity<Session>> {
        members.iter().filter(|m| self.sessions.contains(m)).cloned().collect()
    }

    /// A kagent turn in `session`'s conversation ended: after the person's first and second
    /// message, ask for a name (unless they named it, or it has a name from before). Runs in the
    /// background; failures are logged.
    pub(super) fn name_after_turn(&mut self, session: &Entity<Session>, cx: &mut Context<Self>) {
        let Some(ix) = self.sessions.iter().position(|s| s == session) else { return };
        let Some(c) = self.naming_target(ix, cx) else { return };
        let turns = u32::try_from(c.messages.len()).unwrap_or(u32::MAX);
        if !(1..=2).contains(&turns) {
            return;
        }
        // The person's own name still goes to meter (and kagent) once; anything else that isn't
        // a placeholder or namer's is left alone.
        if !c.manual && !naming::may_auto_name(&c.name, &c.agents, c.manual, c.auto_named) {
            return;
        }
        let Some(lead) = c.lead_ctx.clone() else { return };
        let Some(generation) = self.naming.begin(&lead) else { return };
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
                let (current, again) = this.naming.finish(&lead, generation);
                if !current {
                    return; // Another account's by now.
                }
                let members = this.present(&c.members);
                match result {
                    Ok(Some(name)) if members.len() == c.members.len() && unchanged(&members, &c.name, cx) => {
                        this.apply_name(&members, name, By::Namer, cx)
                    }
                    Ok(_) => {}
                    Err(e) => log::info!("naming conversation {lead}: {e:#}"),
                }
                if again && let Some(first) = members.first() {
                    this.name_after_turn(first, cx);
                }
            });
        })
        .detach();
    }

    /// Puts `name` on every session of a conversation still in the fleet, here and in kagent
    /// (a failed kagent rename is tried once more, unless the account or the name changed).
    fn apply_name(&mut self, members: &[Entity<Session>], name: String, by: By, cx: &mut Context<Self>) {
        let members = self.present(members);
        if members.is_empty() {
            return;
        }
        for m in &members {
            m.update(cx, |s, _| {
                s.config.name = name.clone();
                s.config.manual_name |= by == By::Person;
                s.config.auto_named = by == By::Namer;
            });
        }
        self.save(cx);
        self.refresh_unnamed(cx);
        cx.notify();
        let configs: Vec<_> = members.iter().map(|m| m.read(cx).config.clone()).collect();
        let contexts: Vec<String> = configs.iter().filter_map(|c| c.resume.clone().filter(|r| !r.trim().is_empty())).collect();
        if contexts.is_empty() || configs.iter().any(|c| c.backend != BackendKind::Kagent || c.read_only) {
            return;
        }
        let url = configs[0].kagent_url.clone();
        let lead = contexts[0].clone();
        let generation = self.naming.generation;
        let manual = by == By::Person;
        cx.spawn(async move |this, cx| {
            for attempt in 0..2 {
                if attempt > 0 {
                    cx.background_executor().timer(RENAME_RETRY).await;
                    let still = this
                        .update(cx, |this, cx| {
                            this.naming.current(generation)
                                && !this.present(&members).is_empty()
                                && members.iter().all(|m| m.read(cx).config.name == name)
                        })
                        .unwrap_or(false);
                    if !still {
                        return;
                    }
                }
                let (u, c, l, n) = (url.clone(), contexts.clone(), lead.clone(), name.clone());
                let result = cx
                    .background_executor()
                    .spawn(async move { kagent::bearer("").and_then(|t| naming::rename(&u, t.as_deref(), &c, Some(&l), &n, manual)) })
                    .await;
                match result {
                    Ok(()) => return,
                    Err(e) => log::info!("renaming conversation {lead} (attempt {}): {e:#}", attempt + 1),
                }
            }
        })
        .detach();
    }

    /// Opens the title for editing (double-click it, or Rename).
    pub(super) fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sel) = self.selected else { return };
        let config = &self.sessions[sel].read(cx).config;
        if config.read_only || config.pinned {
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
                self.apply_name(&members, name, By::Person, cx);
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
            // The field passes Escape on (as an action) when it has nothing of its own to close.
            return div()
                .w(px(360.))
                .on_action(cx.listener(|this, _: &Escape, _, cx| this.cancel_rename(cx)))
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
                // The cheap test first.
                let agents: Vec<String> = self.members(ix, cx).iter().map(|&i| self.sessions[i].read(cx).config.kagent_agent.clone()).collect();
                if !naming::is_placeholder(&self.sessions[ix].read(cx).config.name, &agents) {
                    return None;
                }
                let c = self.naming_target(ix, cx)?;
                naming::batch_candidate(&c.name, &c.agents, c.manual, c.lead_ctx.is_some(), !c.messages.is_empty()).then_some(c)
            })
            .collect()
    }

    /// Recounts [`Self::unnamed`] when anything it depends on changed (sessions, names, flags,
    /// contexts, transcript lengths): called on session changes, not on every repaint.
    pub(super) fn refresh_unnamed(&mut self, cx: &App) {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for s in &self.sessions {
            let s = s.read(cx);
            (s.config.name.as_str(), s.config.manual_name, s.config.resume.is_some(), s.config.conversation.as_deref(), s.transcript.len())
                .hash(&mut h);
        }
        let key = h.finish();
        if self.naming.unnamed_for != Some(key) {
            self.naming.unnamed_for = Some(key);
            self.naming.unnamed = self.unnamed(cx).len();
        }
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
        let generation = self.naming.generation;
        self.naming.running = true;
        self.naming.status = Some(format!("Naming 1 of {total}…"));
        self.naming._batch = Some(cx.spawn(async move |this, cx| {
            let mut named = 0;
            // Stops when the window's gone or the account changed (reset also drops this task).
            let current = |this: &gpui::WeakEntity<Fleet>, cx: &mut gpui::AsyncApp| {
                this.update(cx, |this, _| this.naming.current(generation)).unwrap_or(false)
            };
            for (n, c) in jobs.into_iter().enumerate() {
                if n > 0 {
                    cx.background_executor().timer(naming::BATCH_SPACING).await;
                }
                let alive = this.update(cx, |this, cx| {
                    let ok = this.naming.current(generation);
                    if ok {
                        this.naming.status = Some(format!("Naming {} of {total}…", n + 1));
                        cx.notify();
                    }
                    ok
                });
                if !matches!(alive, Ok(true)) {
                    return;
                }
                let lead = c.lead_ctx.clone().unwrap_or_default();
                let mut result = suggest(cx, &c, &lead).await;
                if result.as_ref().is_err_and(kagent::is_rate_limited) {
                    cx.background_executor().timer(naming::RATE_LIMIT_PAUSE).await;
                    if !current(&this, cx) {
                        return;
                    }
                    result = suggest(cx, &c, &lead).await;
                }
                let _ = this.update(cx, |this, cx| {
                    if !this.naming.current(generation) {
                        return;
                    }
                    let members = this.present(&c.members);
                    match result {
                        Ok(Some(name)) if members.len() == c.members.len() && unchanged(&members, &c.name, cx) => {
                            this.apply_name(&members, name, By::Namer, cx);
                            named += 1;
                        }
                        Ok(_) => {}
                        Err(e) => log::info!("naming conversation {lead}: {e:#}"),
                    }
                });
            }
            let _ = this.update(cx, |this, cx| {
                if !this.naming.current(generation) {
                    return;
                }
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
            cx.background_executor().timer(Duration::from_secs(8)).await;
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
        let count = self.naming.unnamed;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Naming that comes back after a sign-out (or another person's sign-in) is dropped, and
    /// the batch stops.
    #[test]
    fn sign_out_drops_naming_in_flight() {
        let mut n = Naming::default();
        let g = n.begin("c1").unwrap();
        n.running = true;
        n.status = Some("Naming 1 of 3…".into());
        n.reset();
        assert!(!n.current(g));
        assert_eq!(n.finish("c1", g), (false, false), "the old account's name isn't applied");
        assert!(!n.running && n.status.is_none() && n._batch.is_none(), "the batch stopped");
        let g2 = n.begin("c1").expect("the new account can name it");
        assert!(n.current(g2) && g2 != g);
    }

    /// Turn 2 ends while turn 1's naming is still out: it runs after, not never.
    #[test]
    fn a_second_turn_waits_for_the_first_naming() {
        let mut n = Naming::default();
        let g = n.begin("c1").unwrap();
        assert_eq!(n.begin("c1"), None, "one at a time");
        assert_eq!(n.finish("c1", g), (true, true), "turn 2 runs next");
        let g = n.begin("c1").unwrap();
        assert_eq!(n.finish("c1", g), (true, false));
        assert!(n.begin("c2").is_some(), "other conversations aren't held up");
    }
}
