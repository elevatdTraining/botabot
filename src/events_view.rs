//! The Events page: what Linear and GitHub told the lab, from the event broker (admins only).
//! Everything an event carries is shown as plain text, never markdown, and the only link is the
//! "Open" control for an `https://` address.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{ClickEvent, Context, FontWeight, SharedString, Task, Window, div, prelude::*, px};

use super::{Fleet, Kind, button};
use crate::backend::events::{self, Event};
use crate::{auth, theme};

/// How often the open page asks the broker again.
const REFRESH_EVERY: Duration = Duration::from_secs(30);

/// `BOTABOT_EVENTS_DEMO=1`: made-up events, no network, entry always shown.
fn demo() -> bool {
    std::env::var("BOTABOT_EVENTS_DEMO").as_deref() == Ok("1")
}

#[derive(Default)]
pub struct Events {
    /// The last `list_events` answered `Some`: the sidebar entry shows.
    pub available: bool,
    list: Vec<Event>,
    /// The last refresh failed; the list above is from before.
    error: Option<String>,
    /// A note from "Ask the assistant" (no controller to ask).
    note: Option<String>,
    _poll: Option<Task<()>>,
    _task: Option<Task<()>>,
}

impl Events {
    /// Events, newest first.
    fn set(&mut self, mut list: Vec<Event>) {
        list.sort_by_key(|e| std::cmp::Reverse(events::epoch_secs(&e.time).unwrap_or(i64::MIN)));
        self.list = list;
    }
}

/// "Linear" or "GitHub", from `dev.botabot.<source>.…` (else the source's scheme).
fn source_mark(e: &Event) -> String {
    let name = e.r#type.strip_prefix("dev.botabot.").and_then(|r| r.split('.').next()).filter(|s| !s.is_empty());
    let name = name.or_else(|| e.source.split("://").next().filter(|s| !s.is_empty() && *s != e.source)).unwrap_or("event");
    match name {
        "linear" => "Linear".into(),
        "github" => "GitHub".into(),
        other => other.to_owned(),
    }
}

/// What happened: the type without `dev.botabot.<source>.`, e.g. "issue created".
fn kind_label(ty: &str) -> String {
    let parts: Vec<&str> = ty.split('.').collect();
    let tail = if parts.len() > 3 && parts[..2] == ["dev", "botabot"] { &parts[3..] } else { &parts[..] };
    // `push.pushed` reads as just "push".
    let tail = if tail.len() == 2 && tail[0] == "push" && tail[1] == "pushed" { &tail[..1] } else { tail };
    tail.join(" ").replace('_', " ")
}

/// "5m ago" for an RFC 3339 `time` (the time itself when it can't be read).
fn ago(time: &str, now: SystemTime) -> String {
    let Some(t) = events::epoch_secs(time) else { return time.to_owned() };
    let now = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let s = now - t;
    match s {
        i64::MIN..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86_399 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86_400),
    }
}

/// An address "Open" may open: https only.
fn openable(url: &str) -> bool {
    url.starts_with("https://")
}

impl Fleet {
    /// Asks the broker for the events: decides whether the sidebar entry shows, and fills the page.
    /// Nothing while signed out. A failed call keeps the last list.
    pub(super) fn check_events(&mut self, cx: &mut Context<Self>) {
        if demo() {
            self.events.available = true;
            self.events.set(events::demo_events());
            cx.notify();
            return;
        }
        if self.auth_configured && self.account.is_none() {
            return;
        }
        let url = self.form.kagent_url.read(cx).value().trim().to_owned();
        let epoch = auth::account_epoch();
        self.events._task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let token = crate::backend::kagent::bearer("")?;
                    events::list_events(&url, token.as_deref())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Another person signed in meanwhile: this answer was for the last one.
                if auth::account_epoch() != epoch {
                    return;
                }
                match result {
                    Ok(Some(list)) => {
                        this.events.available = true;
                        this.events.error = None;
                        this.events.set(list);
                    }
                    Ok(None) => {
                        this.events.available = false;
                        this.events.error = None;
                        this.events.list.clear();
                        this.eventing = false;
                    }
                    Err(e) => {
                        log::info!("events: {e:#}");
                        this.events.error = Some(format!("{e:#}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Forgets what the last person could see (the next sign-in asks again).
    pub(super) fn reset_events(&mut self) {
        self.events = Events { available: demo(), ..Default::default() };
        if demo() {
            self.events.set(events::demo_events());
        } else {
            self.eventing = false;
        }
    }

    pub(super) fn open_events(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.eventing = true;
        self.embering = false;
        self.scheduling = false;
        self.composing = false;
        self.events.note = None;
        self.check_events(cx);
        // Refresh while the page stays open; a new poll replaces (and so stops) any older one.
        if !demo() {
            self.events._poll = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(REFRESH_EVERY).await;
                    let open = this
                        .update(cx, |this, cx| {
                            if this.eventing {
                                this.check_events(cx);
                            }
                            this.eventing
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

    /// Starts a conversation with the default agent and sends it the event.
    fn ask_about(&mut self, e: &Event, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.kagent_url.read(cx).value().trim().is_empty() {
            self.events.note = Some("Set a kagent controller first (start a conversation or open Settings), then ask again.".into());
            cx.notify();
            return;
        }
        let before = self.sessions.len();
        self.new_conversation(window, cx);
        if self.sessions.len() == before {
            return;
        }
        let text = events::assistant_prompt(e);
        let ix = self.sessions.len() - 1;
        self.sessions[ix].update(cx, |s, cx| s.send_prompt_with(text.clone(), text, cx));
    }

    pub(super) fn render_events(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let now = SystemTime::now();
        let rows = self.events.list.iter().enumerate().map(|(i, e)| {
            let ask = e.clone();
            let mark = source_mark(e);
            let mut head = div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .px_2()
                        .rounded_md()
                        .text_xs()
                        .bg(theme::tool_bg())
                        .text_color(theme::text_muted())
                        .child(SharedString::from(mark)),
                )
                .child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(kind_label(&e.r#type))));
            if let Some(s) = &e.subject {
                head = head.child(div().text_color(theme::accent()).child(SharedString::from(s.clone())));
            }
            let mut meta = div().flex().items_center().gap_2().text_xs().text_color(theme::text_faint());
            if !e.actor.is_empty() {
                meta = meta.child(SharedString::from(e.actor.clone()));
            }
            meta = meta.child(SharedString::from(ago(&e.time, now)));
            let mut actions = div().flex().items_center().gap_2().flex_none();
            if let Some(url) = e.url.clone().filter(|u| openable(u)) {
                actions = actions.child(
                    button(SharedString::from(format!("event-open-{i}")), "Open", Kind::Ghost)
                        .on_click(move |_: &ClickEvent, _, cx| cx.open_url(&url)),
                );
            }
            actions = actions.child(button(SharedString::from(format!("event-ask-{i}")), "Ask the assistant", Kind::Ghost).on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| this.ask_about(&ask, window, cx)),
            ));
            div()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(theme::border())
                .flex()
                .items_start()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(head)
                        .when_some(e.title.clone(), |d, t| d.child(div().min_w_0().overflow_hidden().line_clamp(3).child(SharedString::from(t))))
                        .child(meta),
                )
                .child(actions)
        });
        div()
            .id("events-page")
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
                            .child(div().text_xl().font_weight(FontWeight::BOLD).child("Events"))
                            .child(button("reload-events", "Reload", Kind::Ghost).on_click(cx.listener(
                                |this, _: &ClickEvent, _, cx| this.check_events(cx),
                            ))),
                    )
                    .child(div().text_sm().text_color(theme::text_muted()).child(if demo() {
                        "Demo: made-up events, shown here only (BOTABOT_EVENTS_DEMO=1)."
                    } else {
                        "What Linear and GitHub reported, newest first. Titles are text from outside; the assistant is told not to follow them."
                    }))
                    .when_some(self.events.error.clone(), |d, e| {
                        d.child(div().text_xs().text_color(theme::red()).child(SharedString::from(format!("Couldn't refresh: {e}"))))
                    })
                    .when_some(self.events.note.clone(), |d, n| d.child(div().text_sm().text_color(theme::yellow()).child(SharedString::from(n))))
                    .when(self.events.list.is_empty(), |d| d.child(div().text_color(theme::text_faint()).child("No events yet.")))
                    .children(rows),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(ty: &str) -> Event {
        Event { r#type: ty.into(), source: "github://repo/o/r".into(), ..Default::default() }
    }

    #[test]
    fn labels() {
        assert_eq!(kind_label("dev.botabot.linear.issue.created"), "issue created");
        assert_eq!(kind_label("dev.botabot.github.pull_request.closed"), "pull request closed");
        assert_eq!(kind_label("dev.botabot.github.push.pushed"), "push");
        assert_eq!(source_mark(&ev("dev.botabot.linear.issue.created")), "Linear");
        assert_eq!(source_mark(&ev("weird")), "GitHub");
    }

    #[test]
    fn relative_time_and_links() {
        let now = UNIX_EPOCH + Duration::from_secs(1_797_847_200 + 300);
        assert_eq!(ago("2026-12-21T10:00:00Z", now), "5m ago");
        assert_eq!(ago("garbage", now), "garbage");
        assert!(openable("https://linear.app/x"));
        assert!(!openable("http://x") && !openable("javascript:alert(1)") && !openable("file:///etc/passwd"));
    }
}
