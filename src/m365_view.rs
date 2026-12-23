//! Microsoft 365, offered where it's needed: a conversation with the `mail` agent, or one where the
//! assistant passes on the broker's "not connected" refusal, shows a card offering to connect it
//! until you have. Connecting is Microsoft's own sign-in in your browser; the lasting permission
//! goes from Microsoft straight to the lab's ms-broker, never through Botabot, and it can only
//! read. Settings → Microsoft 365 shows the connection, with Disconnect.
//!
//! Confirmations live here too: once an agent has read your mail, an outbound step it wants to
//! take waits at the broker for your yes. While a kagent conversation is open and you're signed
//! in, the app asks the broker every few seconds and shows each one, with Allow and Deny, in the
//! conversation that asked. Calls the assistant asked for up front (D2) are one card for them all;
//! while its request_approval call waits, the answer reaches it directly and no message is sent.

use std::collections::HashSet;
use std::time::Duration;

use gpui::{ClickEvent, Context, FontWeight, SharedString, Task, div, prelude::*, px};

use super::{Fleet, Kind, button};
use crate::backend::BackendKind;
use crate::backend::confirm::{self, CONFIRMED, Card, Nudges, Pending};
use crate::session::{Session, Status as Turn};
use crate::backend::m365_link::{self, Status};
use crate::theme;

/// How long to wait for the browser sign-in to finish, and how often to ask the broker.
const WAIT: Duration = Duration::from_secs(300);
const EVERY: Duration = Duration::from_secs(3);
/// How often to ask the broker for confirmations waiting on you.
pub(super) const CONFIRM_EVERY: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct M365Link {
    /// What the broker last said; None until asked.
    status: Option<Status>,
    /// A status request is in flight (so rendering doesn't ask again).
    asking: bool,
    pub(super) connecting: bool,
    /// Just connected: the account, so the conversation can say so.
    pub(super) connected: Option<String>,
    pub(super) error: Option<String>,
    _task: Option<Task<()>>,
}

/// Steps your agents want to take that wait for your yes.
#[derive(Default)]
pub struct Confirmations {
    pending: Vec<Pending>,
    /// A pending request is in flight.
    polling: bool,
    /// Answered here: kept out even if a poll already under way still lists them.
    answered: HashSet<String>,
    /// Being answered right now.
    answering: HashSet<String>,
    /// Cards showing their calls in full ("Show full"), by card key.
    expanded: HashSet<String>,
    /// A failed answer: (id, why).
    error: Option<(String, String)>,
    /// When to send "Confirmed: go ahead".
    nudges: Nudges,
    /// Bumped on every sign-in and sign-out: a poll fetched for an earlier account is dropped.
    generation: u64,
}

impl Confirmations {
    /// Forgets everything (sign-out, or another person signing in), and starts a new generation.
    pub(super) fn reset(&mut self) {
        let generation = self.generation + 1;
        *self = Confirmations { generation, ..Default::default() };
    }

    /// An answer to `card`, sent while `generation` was signed in, came back. True: tell the
    /// session that asked "Confirmed: go ahead". An answer that lands after a sign-out (a new
    /// generation) changes nothing and nudges nobody: the session is the previous person's.
    fn settle(&mut self, generation: u64, card: &Card, allow: bool, delivered: bool, running: bool) -> bool {
        if generation != self.generation {
            return false;
        }
        let ids: Vec<String> = card.ids().into_iter().map(str::to_owned).collect();
        self.answered.extend(ids.iter().cloned());
        self.pending.retain(|q| !ids.contains(&q.id));
        // Once for the whole batch, after its last card is answered, and not into a turn that's
        // still running. A request_approval call that was waiting got the answer itself: nothing.
        let others = confirm::cards(&self.pending).iter().filter(|c| c.session == card.session).count();
        self.nudges.answered(&card.session, allow, others, running, delivered)
    }
}

impl Fleet {
    fn m365_url(&self, cx: &gpui::App) -> String {
        self.form.kagent_url.read(cx).value().trim().to_owned()
    }

    pub(super) fn refresh_m365(&mut self, cx: &mut Context<Self>) {
        if self.m365.asking || self.account.is_none() {
            return;
        }
        self.m365.asking = true;
        let url = self.m365_url(cx);
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { m365_link::status(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                this.m365.asking = false;
                // No broker here, or not signed in: nothing to offer.
                this.m365.status = Some(result.unwrap_or_default());
                cx.notify();
            });
        })
        .detach();
    }

    /// Called whenever a kagent session changes: a conversation with an agent that reaches
    /// Microsoft 365 needs to know whether you've connected it (asked once, and again when one of
    /// its turns ends, in case the link expired or was disconnected). A turn's end is also when a
    /// confirmation is most likely to have just been asked for.
    pub(super) fn watch_m365(&mut self, agent: &str, context: Option<&str>, turn_ended: bool, cx: &mut Context<Self>) {
        if m365_link::uses_m365(agent) && (self.m365.status.is_none() || turn_ended) {
            self.refresh_m365(cx);
        }
        if turn_ended {
            // Allowed while this turn ran: tell it now that it's over.
            if let Some(ctx) = context
                && self.confirm.nudges.turn_ended(ctx)
                && let Some(s) = self.session_for_context(ctx, cx)
            {
                s.update(cx, |s, cx| s.send_auto(CONFIRMED.to_owned(), cx));
            }
            self.poll_confirmations(cx);
        }
    }

    /// The session whose kagent context id is `ctx`.
    fn session_for_context(&self, ctx: &str, cx: &gpui::App) -> Option<gpui::Entity<Session>> {
        self.sessions.iter().find(|s| s.read(cx).config.resume.as_deref() == Some(ctx)).cloned()
    }

    pub(super) fn connect_m365(&mut self, cx: &mut Context<Self>) {
        if self.m365.connecting {
            return;
        }
        let url = self.m365_url(cx);
        let before = self.m365.status.as_ref().and_then(|s| s.linked_at.clone());
        self.m365.error = None;
        self.m365.connecting = true;
        self.m365._task = Some(cx.spawn(async move |this, cx| {
            let u = url.clone();
            let started = cx.background_executor().spawn(async move { m365_link::start(&u) }).await;
            let page = match started {
                Ok(p) => p,
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.m365.connecting = false;
                        this.m365.error = Some(format!("{e:#}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update(cx, |_, cx| cx.open_url(&page));
            // The broker hears from Microsoft; ask it until a new link appears.
            for _ in 0..(WAIT.as_secs() / EVERY.as_secs()) {
                cx.background_executor().timer(EVERY).await;
                let u = url.clone();
                let Ok(status) = cx.background_executor().spawn(async move { m365_link::status(&u) }).await else { continue };
                if status.linked && status.linked_at != before {
                    let _ = this.update(cx, |this, cx| {
                        this.m365.connecting = false;
                        this.m365.connected = status.upn.clone().or(Some("your account".into()));
                        this.m365.status = Some(status);
                        cx.notify();
                    });
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.m365.connecting = false;
                this.m365.error = Some(
                    "Microsoft 365 wasn't connected. If you signed in as a different account than the one \
                     you use for Botabot, try again with the same one."
                        .into(),
                );
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The card for a conversation that needs Microsoft 365 while it isn't connected (or that just
    /// got connected): with the mail agent always, with the assistant once its reply passes on the
    /// broker's "not connected" refusal.
    pub(super) fn render_m365_prompt(&self, agent: &str, last_reply: Option<&str>, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let mail_agent = agent.rsplit('/').next() == Some("mail");
        let refused = last_reply.is_some_and(m365_link::is_unlinked_message);
        if !m365_link::uses_m365(agent) || !(mail_agent || refused) || self.account.is_none() {
            return None;
        }
        let card = || div().mx_5().mb_3().p_3().rounded_lg().border_1().flex().flex_col().gap_2().text_sm();
        if let Some(upn) = self.m365.connected.clone() {
            return Some(
                card()
                    .border_color(theme::green())
                    .bg(theme::with_alpha(theme::green(), 0.08))
                    .flex_row()
                    .items_center()
                    .child(div().flex_1().child(format!("Microsoft 365 connected as {upn}")))
                    .child(button("m365-connected-ok", "OK", Kind::Ghost).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.m365.connected = None;
                        cx.notify();
                    })))
                    .into_any_element(),
            );
        }
        match &self.m365.status {
            None => None,
            Some(s) if s.linked => None,
            Some(_) => {
                let busy = self.m365.connecting;
                Some(
                    card()
                        .border_color(theme::accent())
                        .bg(theme::with_alpha(theme::accent(), 0.08))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child("Connect Microsoft 365"))
                        .child(div().text_color(theme::text_muted()).child("Lets Botabot's agents read your mail and work for you, read-only."))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    button("m365-connect", if busy { "Waiting for Microsoft…" } else { "Connect Microsoft 365" }, Kind::Primary)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.connect_m365(cx))),
                                )
                                .when(busy, |d| d.child(div().text_xs().text_color(theme::text_faint()).child("Finish signing in in your browser.")))
                                .when_some(self.m365.error.clone(), |d, e| d.child(div().text_xs().text_color(theme::red()).child(e))),
                        )
                        .into_any_element(),
                )
            }
        }
    }

    /// Asks the broker what's waiting for you, unless nothing could be: only while you're signed
    /// in and a kagent conversation is open. A failed ask is quiet; the next tick tries again.
    pub(super) fn poll_confirmations(&mut self, cx: &mut Context<Self>) {
        let open = self.sessions.iter().any(|s| {
            let c = &s.read(cx).config;
            c.backend == BackendKind::Kagent && c.resume.as_deref().is_some_and(|r| !r.is_empty())
        });
        if self.account.is_none() || !open {
            if !self.confirm.pending.is_empty() {
                self.confirm.pending.clear();
                cx.notify();
            }
            return;
        }
        if self.confirm.polling {
            return;
        }
        self.confirm.polling = true;
        let generation = self.confirm.generation;
        let url = self.m365_url(cx);
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { confirm::pending(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.confirm.generation != generation {
                    // Fetched for an account that's since signed out (or for the one before).
                    return;
                }
                this.confirm.polling = false;
                match result {
                    Ok(list) => {
                        let answered = &this.confirm.answered;
                        let list: Vec<Pending> = list.into_iter().filter(|p| !answered.contains(&p.id)).collect();
                        if list != this.confirm.pending {
                            this.confirm.pending = list;
                            cx.notify();
                        }
                    }
                    Err(e) => log::debug!("confirmations: {e:#}"),
                }
            });
        })
        .detach();
    }

    /// Forgets confirmations (on sign-out, or when a different person signs in).
    pub(super) fn clear_confirmations(&mut self) {
        self.confirm.reset();
    }

    fn answer_confirmation(&mut self, card: Card, allow: bool, cx: &mut Context<Self>) {
        let key = card.key().to_owned();
        if !self.confirm.answering.insert(key.clone()) {
            return;
        }
        self.confirm.error = None;
        let url = self.m365_url(cx);
        let generation = self.confirm.generation;
        cx.spawn(async move |this, cx| {
            let sent = card.clone();
            let result = cx.background_executor().spawn(async move { confirm::answer(&url, &sent, allow) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.confirm.generation != generation {
                    // Signed out while it was on its way: nothing here is that person's any more.
                    return;
                }
                this.confirm.answering.remove(&key);
                match result {
                    Ok(delivered) => {
                        // Tell the agent that asked, so it goes on (see Confirmations::settle).
                        let asker = this.session_for_context(&card.session, cx);
                        let running = asker.as_ref().is_some_and(|s| s.read(cx).status == Turn::Working);
                        if this.confirm.settle(generation, &card, allow, delivered, running)
                            && let Some(s) = asker
                        {
                            s.update(cx, |s, cx| s.send_auto(CONFIRMED.to_owned(), cx));
                        }
                    }
                    Err(e) => this.confirm.error = Some((key.clone(), format!("{e:#}"))),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The card waiting for you that this conversation's sessions asked for first (a held step, or
    /// every call of a batch), with how many more wait behind it (answering it reveals the next).
    /// `children`: the Forge conversations among `sessions`; a card one of them asked for says so.
    pub(super) fn render_confirmations(&self, sessions: &[String], children: &[String], cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (card, more) = confirm::first_for(&self.confirm.pending, sessions);
        let card = card?;
        let from_forge = children.contains(&card.session);
        let key = card.key().to_owned();
        let busy = self.confirm.answering.contains(&key);
        let error = self.confirm.error.as_ref().filter(|(id, _)| *id == key).map(|(_, e)| e.clone());
        let waiting = card.waiting();
        let expanded = self.confirm.expanded.contains(&key);
        let toggle = key.clone();
        let full = expanded.then(|| card.full_lines());
        let refused = card.refused();
        let (allow, deny) = (card.clone(), card.clone());
        Some(
            div()
                .mx_5()
                .mb_3()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(theme::accent())
                .bg(theme::with_alpha(theme::accent(), 0.08))
                .flex()
                .flex_col()
                .gap_2()
                .text_sm()
                .child(div().child(card.title()))
                .when(from_forge, |d| {
                    d.child(div().text_xs().text_color(theme::text_muted()).child(
                        "Forge asked for this while working for your assistant. Once you've answered, ask your assistant to go on.",
                    ))
                })
                .children(card.lines().into_iter().map(|l| div().pl_3().text_xs().text_color(theme::text_muted()).child(l)))
                // The broker won't take an Allow for this one (hidden characters, or too long to
                // show whole): say why, and offer only Deny.
                .when_some(refused.clone(), |d, why| {
                    d.child(div().text_xs().text_color(theme::red()).child(format!("Can't be allowed: {why}. Deny it; the assistant can ask again without that.")))
                })
                // Exactly what Allow lets through, every character of it (sanitised, wrapped).
                .when_some(full, |d, lines| {
                    d.child(
                        div()
                            .id(SharedString::from(format!("confirm-full-{key}")))
                            .max_h(px(320.))
                            .overflow_y_scroll()
                            .pl_3()
                            .text_xs()
                            .font_family("monospace")
                            .text_color(theme::text_muted())
                            .children(lines.into_iter().map(|l| div().child(l))),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .when(refused.is_none(), |d| {
                            d.child(button(SharedString::from(format!("confirm-allow-{key}")), "Allow", Kind::Primary).on_click(cx.listener(
                                move |this, _: &ClickEvent, _, cx| this.answer_confirmation(allow.clone(), true, cx),
                            )))
                        })
                        .child(button(SharedString::from(format!("confirm-deny-{key}")), "Deny", Kind::Danger).on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| this.answer_confirmation(deny.clone(), false, cx),
                        )))
                        .child(
                            button(SharedString::from(format!("confirm-full-toggle-{key}")), if expanded { "Hide full" } else { "Show full" }, Kind::Ghost)
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    if !this.confirm.expanded.remove(&toggle) {
                                        this.confirm.expanded.insert(toggle.clone());
                                    }
                                    cx.notify();
                                })),
                        )
                        .when(busy, |d| d.child(div().text_xs().text_color(theme::text_faint()).child("Sending…")))
                        .when(waiting && !busy, |d| d.child(div().text_xs().text_color(theme::text_faint()).child("The assistant is waiting for your answer")))
                        .when(more > 0, |d| d.child(div().text_xs().text_color(theme::text_muted()).child(format!("+{more} more waiting"))))
                        .when_some(error, |d, e| d.child(div().text_xs().text_color(theme::red()).child(e))),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(id: &str, session: &str) -> Card {
        Card {
            batch: None,
            session: session.into(),
            entries: vec![Pending { id: id.into(), session: session.into(), tool: "t".into(), ..Default::default() }],
        }
    }

    #[test]
    fn an_answer_that_lands_after_sign_out_nudges_nobody() {
        let mut c = Confirmations::default();
        let asked = card("c1", "s");
        c.pending = asked.entries.clone();
        let before = c.generation;
        // Signed out (and someone else signed in) while the answer was on its way.
        c.reset();
        c.pending = vec![card("c9", "s").entries[0].clone()];
        assert!(!c.settle(before, &asked, true, false, false), "nudged the previous person's session");
        assert!(c.answered.is_empty() && c.pending.len() == 1, "touched the new sign-in's state");
        // For the current sign-in, it settles and nudges as before.
        let now = c.generation;
        let mine = card("c9", "s");
        assert!(c.settle(now, &mine, true, false, false));
        assert!(c.answered.contains("c9") && c.pending.is_empty());
    }
}
