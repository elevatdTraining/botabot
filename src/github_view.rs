//! GitHub, asked for when it's first needed: when a coding agent's git or pull-request request
//! is refused because you haven't linked GitHub, the conversation shows a card offering to link
//! it. Linking is GitHub's own sign-in in your browser; the token goes from GitHub straight to the
//! lab's git-broker, never through Botabot. Settings lists your links, with Unlink.

use std::collections::HashMap;
use std::time::Duration;

use gpui::{ClickEvent, Context, Entity, EntityId, FontWeight, SharedString, Task, div, prelude::*};

use super::{Fleet, Kind, button};
use crate::backend::BackendKind;
use crate::backend::github_link::{self, Need, Poll};
use crate::session::{Session, Status};
use crate::theme;

#[derive(Default)]
pub struct Links {
    /// Requests from your agents to use GitHub where you haven't linked it, from the broker.
    needed: Vec<Need>,
    /// The organization being linked right now.
    linking: Option<String>,
    /// Just linked: org and GitHub login, so the conversation can say so.
    linked: Option<(String, String)>,
    error: Option<String>,
    /// Each session's last status, to notice when a turn ends.
    last: HashMap<EntityId, Status>,
    _task: Option<Task<()>>,
}

impl Fleet {
    fn broker_url(&self, cx: &gpui::App) -> String {
        self.form.kagent_url.read(cx).value().trim().to_owned()
    }

    /// Called whenever a session changes: when a kagent turn ends, ask the broker whether the
    /// agent tried to use GitHub before it was linked, and maybe name the conversation.
    pub(super) fn watch_turns(&mut self, session: &Entity<Session>, cx: &mut Context<Self>) {
        let s = session.read(cx);
        // A demo (charts, embers) is made-up and local: nothing is asked about it.
        if s.config.demo {
            return;
        }
        let (status, kagent) = (s.status, s.config.backend == BackendKind::Kagent);
        let agent = s.config.kagent_agent.clone();
        let context = s.config.resume.clone();
        let before = self.github.last.insert(session.entity_id(), status);
        let turn_ended = before == Some(Status::Working) && status != Status::Working;
        if kagent && self.account.is_some() && turn_ended {
            self.refresh_github(cx);
        }
        if kagent && turn_ended {
            self.name_after_turn(session, cx);
        }
        if turn_ended {
            self.info_after_turn(session, cx);
            self.pinned_turn_ended(session, cx);
        }
        if kagent {
            self.watch_m365(&agent, context.as_deref(), turn_ended, cx);
        }
    }

    pub(super) fn refresh_github(&mut self, cx: &mut Context<Self>) {
        let url = self.broker_url(cx);
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { github_link::status(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                // No broker here, or not signed in: nothing to offer.
                this.github.needed = result.map(|s| s.needed).unwrap_or_default();
                cx.notify();
            });
        })
        .detach();
    }

    fn link_github(&mut self, org: String, cx: &mut Context<Self>) {
        let url = self.broker_url(cx);
        self.github.error = None;
        self.github.linking = Some(org.clone());
        self.github._task = Some(cx.spawn(async move |this, cx| {
            let (u, o) = (url.clone(), org.clone());
            let started = cx.background_executor().spawn(async move { github_link::start_web(&u, &o) }).await;
            let started = match started {
                Ok(s) => s,
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.github.linking = None;
                        this.github.error = Some(format!("{e:#}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update(cx, |_, cx| cx.open_url(&started.verification_uri));
            // The broker hears from GitHub; ask it until it knows (10 minutes at most).
            for _ in 0..(600 / started.interval_secs.max(1)) {
                cx.background_executor().timer(Duration::from_secs(started.interval_secs)).await;
                let (u, o, id) = (url.clone(), org.clone(), started.link_id.clone());
                let result = cx.background_executor().spawn(async move { github_link::poll(&u, &o, &id) }).await;
                let finished = this
                    .update(cx, |this, cx| {
                        let outcome = match result {
                            Ok(Poll::Pending) => return false,
                            Ok(Poll::Linked(login)) => {
                                this.github.linked = Some((org.clone(), login));
                                None
                            }
                            Ok(Poll::Denied) => Some("GitHub access was declined.".to_owned()),
                            Ok(Poll::Expired) => Some("The GitHub sign-in expired; try again.".to_owned()),
                            Err(e) => Some(format!("{e:#}")),
                        };
                        this.github.linking = None;
                        this.github.error = outcome;
                        this.refresh_github(cx);
                        cx.notify();
                        true
                    })
                    .unwrap_or(true);
                if finished {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.github.linking = None;
                this.github.error = Some("The GitHub sign-in timed out; try again.".into());
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The card for a conversation whose agent asked for GitHub (or that just got it).
    pub(super) fn render_github_prompt(
        &self,
        resume: Option<String>,
        agent: String,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let id = resume?;
        let id = id.as_str();
        let agent = agent.rsplit('/').next().filter(|a| !a.is_empty()).unwrap_or("the agent").to_owned();
        let need = self.github.needed.iter().find(|n| n.session == id);
        let card = || {
            div()
                .mx_5()
                .mb_3()
                .p_3()
                .rounded_lg()
                .border_1()
                .flex()
                .flex_col()
                .gap_2()
                .text_sm()
        };
        if let Some(n) = need {
            let org = n.org.clone();
            let busy = self.github.linking.as_deref() == Some(org.as_str());
            return Some(
                card()
                    .border_color(theme::accent())
                    .bg(theme::with_alpha(theme::accent(), 0.08))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("{agent} wants to use GitHub ({org}) as you")))
                    .child(div().text_color(theme::text_muted()).child(
                        "Link your GitHub account so it can clone, push branches and open pull requests in your name, \
                         with your permissions. It never sees your credentials, and it can't push to the default branch or delete anything.",
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                button(SharedString::from(format!("gh-link-{org}")), if busy { "Waiting for GitHub…" } else { "Link GitHub" }, Kind::Primary)
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        if this.github.linking.is_none() {
                                            this.link_github(org.clone(), cx)
                                        }
                                    })),
                            )
                            .when(busy, |d| d.child(div().text_xs().text_color(theme::text_faint()).child("Finish signing in in your browser.")))
                            .when_some(self.github.error.clone(), |d, e| d.child(div().text_xs().text_color(theme::red()).child(e))),
                    )
                    .into_any_element(),
            );
        }
        let (org, login) = self.github.linked.clone()?;
        Some(
            card()
                .border_color(theme::green())
                .bg(theme::with_alpha(theme::green(), 0.08))
                .flex_row()
                .items_center()
                .child(div().flex_1().child(format!("GitHub ({org}) linked as @{login}. Ask {agent} to try again.")))
                .child(button("gh-linked-ok", "OK", Kind::Ghost).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.github.linked = None;
                    cx.notify();
                })))
                .into_any_element(),
        )
    }
}
