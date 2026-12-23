//! The Embers page: what your embers (Navi, the first) have prepared for you. Each card is one
//! request: who asked and what for, the tentative hold placed on your calendar, and the reply,
//! with Approve (sends it as shown, or as you edited it), Edit and Decline (removes the hold and
//! the draft). Every word on a card comes from an agent that read mail or chat from outside:
//! plain text only, nothing invisible.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui::{ClickEvent, Context, Entity, Focusable, FontWeight, SharedString, Task, Window, div, prelude::*, px};
use gpui_component::input::{Textarea, TextareaState};

use super::{Fleet, Kind, button};
use crate::backend::confirm::{exact, one_line};
use crate::backend::embers::{self, Channel, EmberCard, Reply};
use crate::{auth, theme};

/// How often the open page asks the broker again.
const REFRESH_EVERY: Duration = Duration::from_secs(30);
/// The longest a card's summary line gets.
const SUMMARY_MAX: usize = 300;

/// `BOTABOT_EMBERS_DEMO=1`: two made-up cards, no network.
fn demo() -> bool {
    std::env::var("BOTABOT_EMBERS_DEMO").as_deref() == Ok("1")
}

#[derive(Default)]
pub struct Embers {
    list: Vec<EmberCard>,
    /// Asked at least once (so "nothing waiting" isn't shown before the first answer).
    loaded: bool,
    /// The last refresh failed; the list above is from before.
    error: Option<String>,
    /// Cards being edited: the reply as you're writing it, and the `draft_hash` of the draft you
    /// started from (what Approve says you saw, even if a refresh brings a newer one meanwhile).
    editing: HashMap<String, (Entity<TextareaState>, String)>,
    /// Being approved or declined right now.
    busy: HashSet<String>,
    /// What happened to a card's last approve or decline, shown on it.
    notes: HashMap<String, String>,
    /// What happened to a card that's no longer listed (sent, declined).
    flash: Option<String>,
    /// The broker needs your Microsoft 365 connected to send mail for you.
    needs_link: bool,
    _poll: Option<Task<()>>,
    _task: Option<Task<()>>,
}

impl Embers {
    fn set(&mut self, list: Vec<EmberCard>) {
        self.editing.retain(|id, _| list.iter().any(|c| &c.id == id));
        // A card that went away with something to say (settled elsewhere): said at the top.
        let listed = |id: &String| list.iter().any(|c| &c.id == id);
        if let Some(gone) = self.notes.iter().find(|(id, _)| !listed(id)).map(|(_, n)| n.clone()) {
            self.flash = Some(gone);
        }
        self.notes.retain(|id, _| listed(id));
        self.list = list;
        self.loaded = true;
    }

    /// Card `id` is settled: off the page, with `what` said at the top.
    fn settle(&mut self, id: &str, what: String) {
        let list = self.list.iter().filter(|c| c.id != id).cloned().collect();
        self.set(list);
        self.flash = Some(what);
    }
}

/// "Navi" for "navi".
fn ember_name(raw: &str) -> String {
    let name = one_line(raw, 40);
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Your ember".into(),
    }
}

/// The draft as shown: its own lines, anything invisible or look-alike named (`⟨U+…⟩`).
fn draft_lines(text: &str) -> Vec<String> {
    text.split('\n').map(exact).collect()
}

/// What Approve sends: the edited text (None while it's empty), or the draft as shown. Outer None:
/// nothing to send (a mail draft whose text the broker doesn't have, not yet edited).
fn to_send(card: &EmberCard, edited: Option<&str>) -> Option<Option<String>> {
    match edited {
        Some(t) if t.trim().is_empty() => None,
        Some(t) => Some(Some(t.to_owned())),
        None if card.draft_text.is_some() => Some(None),
        None => None,
    }
}

impl Fleet {
    fn embers_url(&self, cx: &gpui::App) -> String {
        self.form.kagent_url.read(cx).value().trim().to_owned()
    }

    /// Whether the sidebar shows Embers: signed in (the broker answers only you), or the demo.
    pub(super) fn embers_available(&self) -> bool {
        demo() || self.account.is_some()
    }

    /// Asks the broker for your cards. A failed call keeps the last list.
    pub(super) fn check_embers(&mut self, cx: &mut Context<Self>) {
        if demo() {
            if !self.embers.loaded {
                self.embers.set(embers::demo_cards());
            }
            cx.notify();
            return;
        }
        if self.account.is_none() {
            return;
        }
        let url = self.embers_url(cx);
        let epoch = auth::account_epoch();
        self.embers._task = Some(cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { embers::cards(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                // Another person signed in meanwhile: this answer was for the last one.
                if auth::account_epoch() != epoch {
                    return;
                }
                match result {
                    Ok(list) => {
                        this.embers.error = None;
                        this.embers.set(list);
                    }
                    Err(e) => {
                        log::info!("embers: {e:#}");
                        this.embers.error = Some(format!("{e:#}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Forgets the last person's cards (the next sign-in asks again).
    pub(super) fn reset_embers(&mut self) {
        self.embers = Embers::default();
        if !self.embers_available() {
            self.embering = false;
        }
    }

    pub(super) fn open_embers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.embering = true;
        self.eventing = false;
        self.scheduling = false;
        self.composing = false;
        self.embers.flash = None;
        self.check_embers(cx);
        // Refresh while the page stays open; a new poll replaces (and so stops) any older one.
        if !demo() {
            self.embers._poll = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(REFRESH_EVERY).await;
                    let open = this
                        .update(cx, |this, cx| {
                            if this.embering {
                                this.check_embers(cx);
                            }
                            this.embering
                        })
                        .unwrap_or(false);
                    if !open {
                        break;
                    }
                }
            }));
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn edit_ember(&mut self, card: &EmberCard, window: &mut Window, cx: &mut Context<Self>) {
        if self.embers.editing.contains_key(&card.id) {
            // Edit again: back to the draft as prepared.
            self.embers.editing.remove(&card.id);
            cx.notify();
            return;
        }
        let text = card.draft_text.clone().unwrap_or_default();
        let editor = cx.new(|cx| {
            let mut t = TextareaState::new(window, cx).auto_grow(4, 16).placeholder("Write the reply");
            t.set_value(text, window, cx);
            t
        });
        window.focus(&editor.focus_handle(cx), cx);
        self.embers.editing.insert(card.id.clone(), (editor, card.draft_hash.clone()));
        self.embers.notes.remove(&card.id);
        cx.notify();
    }

    fn answer_ember(&mut self, card: EmberCard, approve: bool, cx: &mut Context<Self>) {
        let edit = self.embers.editing.get(&card.id).map(|(e, seen)| (e.read(cx).value().to_string(), seen.clone()));
        let (edited, seen) = match edit {
            Some((text, seen)) => (Some(text), seen),
            None => (None, card.draft_hash.clone()),
        };
        let text = if approve {
            match to_send(&card, edited.as_deref()) {
                Some(t) => t,
                None => return,
            }
        } else {
            None
        };
        if !self.embers.busy.insert(card.id.clone()) {
            return;
        }
        self.embers.notes.remove(&card.id);
        self.embers.flash = None;
        let who = ember_name(&card.ember);
        if demo() {
            self.embers.busy.remove(&card.id);
            let what = if approve { "approved" } else { "declined" };
            self.embers.settle(&card.id, format!("Demo: {who}'s card {what}. Nothing was sent."));
            cx.notify();
            return;
        }
        let url = self.embers_url(cx);
        let epoch = auth::account_epoch();
        let id = card.id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if approve { embers::approve(&url, &id, &seen, text.as_deref()) } else { embers::decline(&url, &id) }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if auth::account_epoch() != epoch {
                    return;
                }
                let e = &mut this.embers;
                e.busy.remove(&card.id);
                match result {
                    Ok(Reply::Done { already_sent }) => {
                        let what = match (approve, already_sent, card.channel) {
                            (false, ..) => format!("Declined. {who}'s hold and draft are removed."),
                            (true, true, _) => "That reply had already been sent.".to_owned(),
                            (true, false, Channel::Mail) => format!("Sent {who}'s reply by mail. The hold stays on your calendar."),
                            (true, false, Channel::Chat) => format!("Sent {who}'s reply in the chat."),
                        };
                        e.settle(&card.id, what);
                    }
                    Ok(Reply::DraftChanged) => {
                        // Show the new draft, to look at before approving again.
                        e.editing.remove(&card.id);
                        e.notes.insert(card.id.clone(), format!("{who} changed the reply since you looked. Here's the new one; nothing was sent."));
                        this.check_embers(cx);
                    }
                    Ok(Reply::Refused(why)) => {
                        e.notes.insert(card.id.clone(), format!("Not sent: {}", one_line(&why, SUMMARY_MAX)));
                        this.check_embers(cx);
                    }
                    Ok(Reply::Unlinked(_)) => {
                        e.needs_link = true;
                        e.notes.insert(card.id.clone(), "Not sent: connect Microsoft 365 first (above), then approve again.".into());
                    }
                    Err(err) => {
                        log::info!("embers: {err:#}");
                        e.notes.insert(card.id.clone(), format!("Couldn't reach the broker: {err:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Microsoft 365 isn't connected (or the connection expired): the same offer as in a
    /// conversation, and what happened after.
    fn render_embers_link(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let card = || div().p_3().rounded_lg().border_1().flex().flex_col().gap_2().text_sm();
        if let Some(upn) = self.m365.connected.clone().filter(|_| self.embers.needs_link) {
            return Some(
                card()
                    .border_color(theme::green())
                    .bg(theme::with_alpha(theme::green(), 0.08))
                    .flex_row()
                    .items_center()
                    .child(div().flex_1().child(format!("Microsoft 365 connected as {upn}. Approve again to send.")))
                    .child(button("embers-connected-ok", "OK", Kind::Ghost).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.m365.connected = None;
                        this.embers.needs_link = false;
                        cx.notify();
                    })))
                    .into_any_element(),
            );
        }
        if !self.embers.needs_link {
            return None;
        }
        let busy = self.m365.connecting;
        Some(
            card()
                .border_color(theme::accent())
                .bg(theme::with_alpha(theme::accent(), 0.08))
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Connect Microsoft 365"))
                .child(div().text_color(theme::text_muted()).child("Mail replies go out on your behalf, so Microsoft 365 needs to be connected first."))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            button("embers-m365-connect", if busy { "Waiting for Microsoft…" } else { "Connect Microsoft 365" }, Kind::Primary)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.connect_m365(cx))),
                        )
                        .when(busy, |d| d.child(div().text_xs().text_color(theme::text_faint()).child("Finish signing in in your browser.")))
                        .when_some(self.m365.error.clone(), |d, e| d.child(div().text_xs().text_color(theme::red()).child(e))),
                )
                .into_any_element(),
        )
    }

    fn render_ember_card(&self, i: usize, card: &EmberCard, cx: &mut Context<Self>) -> impl IntoElement {
        let tz = jiff::tz::TimeZone::system();
        let who = ember_name(&card.ember);
        let editor = self.embers.editing.get(&card.id).map(|(e, _)| e.clone());
        let busy = self.embers.busy.contains(&card.id);
        let edited = editor.as_ref().map(|e| e.read(cx).value().to_string());
        let can_send = to_send(card, edited.as_deref()).is_some() && !busy;
        let note = self.embers.notes.get(&card.id).cloned();
        let hold = card.hold.as_ref().map(|h| match embers::hold_label(h, &tz) {
            Some(when) => format!("Hold: {when}"),
            None => "Hold: placed on your calendar".to_owned(),
        });
        let channel = match card.channel {
            Channel::Mail => "Mail",
            Channel::Chat => "Chat",
        };
        let (approve, edit, decline) = (card.clone(), card.clone(), card.clone());
        let body: gpui::AnyElement = match (&editor, &card.draft_text) {
            (Some(e), _) => div().child(Textarea::new(e)).into_any_element(),
            (None, Some(text)) => div()
                .pl_3()
                .border_l_2()
                .border_color(theme::border())
                .text_color(theme::text_muted())
                .children(draft_lines(text).into_iter().map(|l| div().min_h(px(16.)).child(SharedString::from(l))))
                .into_any_element(),
            (None, None) => div()
                .text_xs()
                .text_color(theme::yellow())
                .child("Open the draft to edit it before approving")
                .into_any_element(),
        };
        let approve_label = if editor.is_some() { "Approve edited reply" } else { "Approve" };
        let approve_btn = button(SharedString::from(format!("ember-approve-{i}")), approve_label, Kind::Primary);
        let approve_btn = if can_send {
            approve_btn.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.answer_ember(approve.clone(), true, cx)))
        } else {
            approve_btn.opacity(0.5).cursor_default()
        };
        div()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme::accent())
            .bg(theme::with_alpha(theme::accent(), 0.08))
            .flex()
            .flex_col()
            .gap_2()
            .text_sm()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(who)))
                    .child(div().px_2().rounded_md().text_xs().bg(theme::tool_bg()).text_color(theme::text_muted()).child(channel)),
            )
            .child(div().child(SharedString::from(one_line(&card.summary, SUMMARY_MAX))))
            .when_some(hold, |d, h| d.child(div().text_xs().text_color(theme::accent()).child(SharedString::from(h))))
            .child(body)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(approve_btn)
                    .child(
                        button(SharedString::from(format!("ember-edit-{i}")), if editor.is_some() { "Undo edit" } else { "Edit" }, Kind::Ghost)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.edit_ember(&edit, window, cx))),
                    )
                    .child(button(SharedString::from(format!("ember-decline-{i}")), "Decline", Kind::Danger).when(!busy, |b| {
                        b.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.answer_ember(decline.clone(), false, cx)))
                    }))
                    .when(busy, |d| d.child(div().text_xs().text_color(theme::text_faint()).child("Sending…"))),
            )
            .when_some(note, |d, n| d.child(div().text_xs().text_color(theme::red()).child(SharedString::from(n))))
    }

    pub(super) fn render_embers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cards: Vec<_> = self.embers.list.iter().enumerate().map(|(i, c)| self.render_ember_card(i, c, cx).into_any_element()).collect();
        let link = self.render_embers_link(cx);
        div()
            .id("embers-page")
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .overflow_y_scroll()
            .child(
                div()
                    .max_w(px(820.))
                    .px_6()
                    .py_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xl().font_weight(FontWeight::BOLD).child("Embers"))
                            .child(button("reload-embers", "Reload", Kind::Ghost).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                // The demo's Reload brings its cards back.
                                if demo() {
                                    this.embers.loaded = false;
                                }
                                this.check_embers(cx)
                            }))),
                    )
                    .child(div().text_sm().text_color(theme::text_muted()).child(if demo() {
                        "Demo: made-up cards, shown here only (BOTABOT_EMBERS_DEMO=1). Nothing is sent."
                    } else {
                        "Replies your embers prepared and holds they placed. Nothing is sent until you approve it."
                    }))
                    .children(link)
                    .when_some(self.embers.error.clone(), |d, e| {
                        d.child(div().text_xs().text_color(theme::red()).child(SharedString::from(format!("Couldn't refresh: {e}"))))
                    })
                    .when_some(self.embers.flash.clone(), |d, f| d.child(div().text_sm().text_color(theme::green()).child(SharedString::from(f))))
                    .when(self.embers.loaded && self.embers.list.is_empty(), |d| {
                        d.child(div().text_color(theme::text_faint()).child("Nothing waiting for you."))
                    })
                    .children(cards),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(draft: Option<&str>) -> EmberCard {
        EmberCard { id: "c".into(), ember: "navi".into(), draft_text: draft.map(Into::into), ..Default::default() }
    }

    #[test]
    fn approve_needs_something_to_send() {
        // A mail draft the broker has no text for: only once it's been written in Edit.
        assert_eq!(to_send(&card(None), None), None);
        assert_eq!(to_send(&card(None), Some("  \n")), None);
        assert_eq!(to_send(&card(None), Some("Tuesday works.")), Some(Some("Tuesday works.".into())));
        // As shown, or as edited.
        assert_eq!(to_send(&card(Some("Friday?")), None), Some(None));
        assert_eq!(to_send(&card(Some("Friday?")), Some("Friday at 3?")), Some(Some("Friday at 3?".into())));
    }

    #[test]
    fn names_and_drafts_are_plain() {
        assert_eq!(ember_name("navi"), "Navi");
        assert_eq!(ember_name("na\u{202E}vi\nApp:"), "Navi App:");
        assert_eq!(ember_name(""), "Your ember");
        assert_eq!(draft_lines("Hi Dana,\n\nTuesday\u{200B} works."), vec!["Hi Dana,", "", "Tuesday⟨U+200B⟩ works."]);
    }
}
