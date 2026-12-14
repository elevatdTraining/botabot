//! Mail, offered where it's needed: a conversation with the `mail` agent shows a card offering to
//! connect your mailbox until you have. Connecting is Microsoft's own sign-in in your browser; the
//! lasting permission goes from Microsoft straight to the lab's ms-broker, never through Botabot,
//! and it can only read. Settings → Mail shows the connection, with Disconnect.

use std::time::Duration;

use gpui::{ClickEvent, Context, FontWeight, Task, div, prelude::*};

use super::{Fleet, Kind, button};
use crate::backend::mail_link::{self, Status};
use crate::theme;

/// How long to wait for the browser sign-in to finish, and how often to ask the broker.
const WAIT: Duration = Duration::from_secs(300);
const EVERY: Duration = Duration::from_secs(3);

#[derive(Default)]
pub struct MailLink {
    /// What the broker last said; None until asked.
    status: Option<Status>,
    /// A status request is in flight (so rendering doesn't ask again).
    asking: bool,
    connecting: bool,
    /// Just connected: the mailbox, so the conversation can say so.
    connected: Option<String>,
    error: Option<String>,
    _task: Option<Task<()>>,
}

impl Fleet {
    fn mail_url(&self, cx: &gpui::App) -> String {
        self.form.kagent_url.read(cx).value().trim().to_owned()
    }

    pub(super) fn refresh_mail(&mut self, cx: &mut Context<Self>) {
        if self.mail.asking || self.account.is_none() {
            return;
        }
        self.mail.asking = true;
        let url = self.mail_url(cx);
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { mail_link::status(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                this.mail.asking = false;
                // No broker here, or not signed in: nothing to offer.
                this.mail.status = Some(result.unwrap_or_default());
                cx.notify();
            });
        })
        .detach();
    }

    /// Called whenever a session changes: a conversation with the mail agent needs to know whether
    /// your mailbox is connected (asked once, and again when one of its turns ends, in case the
    /// link expired or was disconnected).
    pub(super) fn watch_mail(&mut self, agent: &str, turn_ended: bool, cx: &mut Context<Self>) {
        if mail_link::is_mail_agent(agent) && (self.mail.status.is_none() || turn_ended) {
            self.refresh_mail(cx);
        }
    }

    fn connect_mail(&mut self, cx: &mut Context<Self>) {
        if self.mail.connecting {
            return;
        }
        let url = self.mail_url(cx);
        let before = self.mail.status.as_ref().and_then(|s| s.linked_at.clone());
        self.mail.error = None;
        self.mail.connecting = true;
        self.mail._task = Some(cx.spawn(async move |this, cx| {
            let u = url.clone();
            let started = cx.background_executor().spawn(async move { mail_link::start(&u) }).await;
            let page = match started {
                Ok(p) => p,
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.mail.connecting = false;
                        this.mail.error = Some(format!("{e:#}"));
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
                let Ok(status) = cx.background_executor().spawn(async move { mail_link::status(&u) }).await else { continue };
                if status.linked && status.linked_at != before {
                    let _ = this.update(cx, |this, cx| {
                        this.mail.connecting = false;
                        this.mail.connected = status.upn.clone().or(Some("your mailbox".into()));
                        this.mail.status = Some(status);
                        cx.notify();
                    });
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.mail.connecting = false;
                this.mail.error = Some(
                    "Mail wasn't connected. If you signed in as a different account than the one you use \
                     for Botabot, try again with the same one."
                        .into(),
                );
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The card for a conversation with the mail agent while your mailbox isn't connected (or that
    /// just got connected).
    pub(super) fn render_mail_prompt(&self, agent: &str, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !mail_link::is_mail_agent(agent) || self.account.is_none() {
            return None;
        }
        let card = || div().mx_5().mb_3().p_3().rounded_lg().border_1().flex().flex_col().gap_2().text_sm();
        if let Some(upn) = self.mail.connected.clone() {
            return Some(
                card()
                    .border_color(theme::green())
                    .bg(theme::with_alpha(theme::green(), 0.08))
                    .flex_row()
                    .items_center()
                    .child(div().flex_1().child(format!("Mail connected as {upn}. Ask away.")))
                    .child(button("mail-connected-ok", "OK", Kind::Ghost).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.mail.connected = None;
                        cx.notify();
                    })))
                    .into_any_element(),
            );
        }
        match &self.mail.status {
            None => None,
            Some(s) if s.linked => None,
            Some(_) => {
                let busy = self.mail.connecting;
                Some(
                    card()
                        .border_color(theme::accent())
                        .bg(theme::with_alpha(theme::accent(), 0.08))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child("Connect your mail"))
                        .child(div().text_color(theme::text_muted()).child(
                            "The mail agent reads your Outlook mail as you, and can only read: it can't send, move or \
                             delete anything, and it can't see anyone else's mail. You sign in with Microsoft once; \
                             the agent never sees your credentials. Disconnect any time in Settings → Mail.",
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    button("mail-connect", if busy { "Waiting for Microsoft…" } else { "Connect mail" }, Kind::Primary)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.connect_mail(cx))),
                                )
                                .when(busy, |d| d.child(div().text_xs().text_color(theme::text_faint()).child("Finish signing in in your browser.")))
                                .when_some(self.mail.error.clone(), |d, e| d.child(div().text_xs().text_color(theme::red()).child(e))),
                        )
                        .into_any_element(),
                )
            }
        }
    }
}
