//! The Schedules page: prompts kagent sends to an agent on a cron schedule. Each firing is a
//! new kagent session you own; open one to read what the agent did.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use gpui::{ClickEvent, Context, Entity, Focusable, FontWeight, SharedString, Task, Window, div, prelude::*, px};
use gpui_component::input::{InputEvent, InputState, Textarea, TextareaState};

use super::{AgentList, Fleet, Kind, button, chip, field};
use crate::backend::schedules::{self, NewSchedule, Run, Schedule};
use crate::theme;

pub enum Listing {
    Loading,
    Loaded(Vec<Schedule>),
    Failed(String),
}

pub enum Runs {
    Loading,
    Loaded(Vec<Run>),
    Failed(String),
}

pub struct Board {
    name: Entity<InputState>,
    cron: Entity<InputState>,
    time_zone: Entity<InputState>,
    prompt: Entity<TextareaState>,
    agent: Option<String>,
    /// The cron and time zone fields are showing (the presets cover most schedules).
    advanced: bool,
    listing: Listing,
    /// Recent runs of the schedules opened up, by schedule id.
    runs: HashMap<String, Runs>,
    error: Option<String>,
    busy: bool,
    _task: Option<Task<()>>,
    _subs: Vec<gpui::Subscription>,
}

/// Starting points for the cron field.
const PRESETS: &[(&str, &str)] = &[
    ("Weekdays 9:00", "0 9 * * 1-5"),
    ("Every hour", "0 * * * *"),
    ("Mondays 8:00", "0 8 * * 1"),
    ("Daily 18:00", "0 18 * * *"),
];

/// Which preset `cron` is, whitespace aside.
fn preset_of(cron: &str) -> Option<usize> {
    let words = |c: &str| c.split_whitespace().collect::<Vec<_>>().join(" ");
    let cron = words(cron);
    PRESETS.iter().position(|(_, p)| words(p) == cron)
}

/// A schedule's time as the person picked it: the preset's words, else the cron line itself.
fn cron_label(cron: &str) -> String {
    match preset_of(cron) {
        Some(i) => PRESETS[i].0.to_owned(),
        None => cron.trim().to_owned(),
    }
}

impl Board {
    pub fn new(window: &mut Window, cx: &mut Context<Fleet>) -> Self {
        let mk = |ph: &'static str, window: &mut Window, cx: &mut Context<Fleet>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(ph))
        };
        let time_zone = mk("e.g. America/Chicago", window, cx);
        time_zone.update(cx, |i, cx| i.set_value(local_time_zone(), window, cx));
        let name = mk("e.g. morning CI check", window, cx);
        let cron = mk("minute hour day month weekday, e.g. 0 9 * * 1-5", window, cx);
        let mut subs = Vec::new();
        for input in [&name, &cron, &time_zone] {
            subs.push(cx.subscribe_in(input, window, |this: &mut Fleet, _, e: &InputEvent, window, cx| {
                if matches!(e, InputEvent::PressEnter { .. }) {
                    this.create_schedule(window, cx)
                }
            }));
        }
        Board {
            name,
            cron,
            time_zone,
            prompt: cx.new(|cx| {
                TextareaState::new(window, cx).auto_grow(3, 10).placeholder("What the agent should do each time it runs")
            }),
            agent: None,
            advanced: false,
            listing: Listing::Loading,
            runs: HashMap::new(),
            error: None,
            busy: false,
            _task: None,
            _subs: subs,
        }
    }
}

/// The system's IANA time zone (macOS and Linux keep it as the /etc/localtime link), else UTC.
fn local_time_zone() -> String {
    if let Ok(tz) = std::env::var("TZ")
        && tz.contains('/')
    {
        return tz;
    }
    std::fs::read_link("/etc/localtime")
        .ok()
        .and_then(|p| p.to_str().and_then(|s| s.split("zoneinfo/").nth(1)).map(str::to_owned))
        .unwrap_or_else(|| "UTC".into())
}

fn until(t: SystemTime) -> String {
    match t.duration_since(SystemTime::now()) {
        Ok(d) => format!("in {}", span(d)),
        Err(e) => format!("{} ago", span(e.duration())),
    }
}

fn span(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d {}h", s / 86_400, s % 86_400 / 3600),
    }
}

impl Fleet {
    fn kagent_url(&self, cx: &gpui::App) -> String {
        self.form.kagent_url.read(cx).value().trim().to_owned()
    }

    /// Shows the Schedules page, optionally with the new-schedule form filled in.
    pub(super) fn open_schedules(
        &mut self,
        agent: Option<String>,
        prompt: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scheduling = true;
        self.eventing = false;
        self.embering = false;
        self.composing = false;
        self.board.error = None;
        if agent.is_some() {
            self.board.agent = agent;
        }
        if let Some(prompt) = prompt.filter(|p| !p.is_empty()) {
            self.board.prompt.update(cx, |i, cx| i.set_value(prompt, window, cx));
        }
        // Each time: the "Show test agents" setting may have changed since the list was loaded.
        self.refresh_agents(cx);
        self.refresh_schedules(cx);
        window.focus(&self.board.name.focus_handle(cx), cx);
        cx.notify();
    }

    fn refresh_schedules(&mut self, cx: &mut Context<Self>) {
        let url = self.kagent_url(cx);
        if !matches!(self.board.listing, Listing::Loaded(_)) {
            self.board.listing = Listing::Loading;
        }
        self.board._task = Some(cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { schedules::list(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                this.board.listing = match result {
                    Ok(mut list) => {
                        list.sort_by(|a, b| a.name.cmp(&b.name));
                        Listing::Loaded(list)
                    }
                    Err(e) => Listing::Failed(format!("{e:#}")),
                };
                cx.notify();
            });
        }));
    }

    /// Runs `work` against kagent off the UI thread, then reloads the list (and the runs of
    /// `runs_of`, if given). Errors show above the list.
    fn schedule_action(
        &mut self,
        runs_of: Option<String>,
        work: impl FnOnce(&str) -> anyhow::Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let url = self.kagent_url(cx);
        self.board.busy = true;
        self.board.error = None;
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { work(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                this.board.busy = false;
                if let Err(e) = result {
                    this.board.error = Some(format!("{e:#}"));
                }
                this.refresh_schedules(cx);
                if let Some(id) = runs_of {
                    this.load_runs(id, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn create_schedule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let b = &self.board;
        let text = |e: &Entity<InputState>| e.read(cx).value().trim().to_owned();
        let new = NewSchedule {
            agent: b.agent.clone().unwrap_or_default(),
            name: text(&b.name),
            cron: text(&b.cron),
            time_zone: text(&b.time_zone),
            prompt: b.prompt.read(cx).value().trim().to_owned(),
        };
        let missing = [
            (new.agent.is_empty(), "an agent"),
            (new.name.is_empty(), "a name"),
            (new.cron.split_whitespace().count() != 5, "a time to run: pick one, or write a five-part cron line under Advanced"),
            (new.prompt.is_empty(), "a prompt"),
        ];
        if let Some((_, what)) = missing.iter().find(|(m, _)| *m) {
            self.board.error = Some(format!("A schedule needs {what}."));
            cx.notify();
            return;
        }
        self.board.name.update(cx, |i, cx| i.set_value("", window, cx));
        self.board.prompt.update(cx, |i, cx| i.set_value("", window, cx));
        self.schedule_action(None, move |url| schedules::create(url, &new).map(|_| ()), cx);
    }

    fn load_runs(&mut self, id: String, cx: &mut Context<Self>) {
        let url = self.kagent_url(cx);
        self.board.runs.entry(id.clone()).or_insert(Runs::Loading);
        cx.spawn(async move |this, cx| {
            let key = id.clone();
            let result = cx.background_executor().spawn(async move { schedules::runs(&url, &id) }).await;
            let _ = this.update(cx, |this, cx| {
                // Only if the runs are still open.
                if let Some(slot) = this.board.runs.get_mut(&key) {
                    *slot = match result {
                        Ok(runs) => Runs::Loaded(runs),
                        Err(e) => Runs::Failed(format!("{e:#}")),
                    };
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_schedules(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let b = &self.board;
        // The agents on offer (no probes or test agents unless that setting is on), and the one
        // already picked, even when it's hidden (a /schedule from that agent's conversation).
        let mut agents: Vec<String> = match &self.form.agents {
            AgentList::Loaded(list) => list.clone(),
            _ => Vec::new(),
        };
        if let Some(picked) = b.agent.as_ref().filter(|a| !agents.contains(a)) {
            agents.push(picked.clone());
        }
        let cron_now = b.cron.read(cx).value().to_string();
        let preset = preset_of(&cron_now);
        let custom = (preset.is_none() && !cron_now.trim().is_empty()).then(|| cron_now.trim().to_owned());
        let form = div()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme::border())
            .bg(theme::panel_bg())
            .flex()
            .flex_col()
            .gap_3()
            .child(div().font_weight(FontWeight::SEMIBOLD).child("New schedule"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(div().text_xs().text_color(theme::text_muted()).child("Agent"))
                    .children(agents.into_iter().map(|a| {
                        let pick = a.clone();
                        chip(SharedString::from(format!("sched-agent-{a}")), crate::agents::human_agent(&a), b.agent.as_deref() == Some(a.as_str()))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.board.agent = Some(pick.clone());
                                cx.notify();
                            }))
                    }))
                    .when(matches!(self.form.agents, AgentList::Loading), |d| {
                        d.child(div().text_sm().text_color(theme::text_faint()).child("Loading agents…"))
                    }),
            )
            .child(field("Name", &b.name))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(div().text_xs().text_color(theme::text_muted()).child("When"))
                    .children(PRESETS.iter().enumerate().map(|(i, (label, cron))| {
                        chip(("preset", i), *label, preset == Some(i)).on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.board.cron.update(cx, |c, cx| c.set_value(*cron, window, cx));
                            cx.notify();
                        }))
                    }))
                    .child(
                        div()
                            .id("schedule-advanced")
                            .text_xs()
                            .text_color(theme::text_muted())
                            .cursor_pointer()
                            .hover(|st| st.underline())
                            .child(if b.advanced { "Advanced ▾" } else { "Advanced ▸" })
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.board.advanced = !this.board.advanced;
                                cx.notify();
                            })),
                    ),
            )
            .when_some(custom.filter(|_| !b.advanced), |d, cron| {
                d.child(div().text_xs().text_color(theme::text_faint()).child(format!("Custom: {cron} (see Advanced)")))
            })
            .when(b.advanced, |d| {
                d.child(
                    div()
                        .flex()
                        .gap_3()
                        .child(div().flex_1().child(field("Schedule (cron)", &b.cron)))
                        .child(div().w(px(220.)).child(field("Time zone", &b.time_zone))),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().text_color(theme::text_muted()).child("Prompt"))
                    .child(Textarea::new(&b.prompt)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        button("create-schedule", if b.busy { "Working…" } else { "Create schedule" }, Kind::Primary)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.create_schedule(window, cx))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::text_faint())
                            .child("Each run is a new conversation of yours; a run stops after 15 minutes."),
                    ),
            );

        let list: AnyElementList = match &b.listing {
            Listing::Loading => vec![note("Loading your schedules…")],
            Listing::Failed(e) => vec![note(&format!("Couldn't load schedules: {e}"))],
            Listing::Loaded(list) if list.is_empty() => vec![note("No schedules yet.")],
            Listing::Loaded(list) => list.iter().map(|s| self.render_schedule(s, cx)).collect(),
        };

        div()
            .id("schedules-page")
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
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xl().font_weight(FontWeight::BOLD).child("Schedules"))
                            .child(button("reload-schedules", "Reload", Kind::Ghost).on_click(cx.listener(
                                |this, _: &ClickEvent, _, cx| this.refresh_schedules(cx),
                            ))),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme::text_muted())
                            .child("Send an agent the same prompt on a schedule. Type /schedule in a conversation to start one there."),
                    )
                    .when_some(b.error.clone(), |d, e| d.child(div().text_sm().text_color(theme::red()).child(e)))
                    .child(form)
                    .children(list),
            )
    }

    fn render_schedule(&self, s: &Schedule, cx: &mut Context<Self>) -> gpui::AnyElement {
        let id = s.id.clone();
        let open = self.board.runs.contains_key(&id);
        let when = if s.paused {
            "paused".to_owned()
        } else {
            s.next.map(|t| format!("next {}", until(t))).unwrap_or_else(|| "not scheduled".into())
        };
        let tz = if s.time_zone.is_empty() { "UTC" } else { s.time_zone.as_str() };
        let (pause_s, run_s, del_s, runs_s) = (s.clone(), id.clone(), id.clone(), id.clone());
        let mut card = div()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(s.name.clone()))
                    .child(div().text_xs().text_color(theme::text_muted()).child(crate::agents::human_agent(&s.agent)))
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_xs()
                            .text_color(if s.paused { theme::yellow() } else { theme::text_muted() })
                            .child(format!("{} ({tz}) · {when}", cron_label(&s.cron))),
                    ),
            )
            .child(div().text_sm().text_color(theme::text_muted()).child(crate::session::truncate(&s.prompt, 300)))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(button(SharedString::from(format!("run-{id}")), "Run now", Kind::Primary).on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            let id = run_s.clone();
                            this.board.runs.insert(id.clone(), Runs::Loading);
                            this.schedule_action(Some(id.clone()), move |url| schedules::run_now(url, &id).map(|_| ()), cx);
                        },
                    )))
                    .child(
                        button(SharedString::from(format!("pause-{id}")), if s.paused { "Resume" } else { "Pause" }, Kind::Ghost)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                let s = pause_s.clone();
                                this.schedule_action(None, move |url| schedules::set_paused(url, &s, !s.paused).map(|_| ()), cx);
                            })),
                    )
                    .child(
                        button(SharedString::from(format!("runs-{id}")), if open { "Hide runs" } else { "Runs" }, Kind::Ghost)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                if this.board.runs.remove(&runs_s).is_none() {
                                    this.load_runs(runs_s.clone(), cx);
                                }
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(button(SharedString::from(format!("delete-{id}")), "Delete", Kind::Danger).on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            let id = del_s.clone();
                            this.board.runs.remove(&id);
                            this.schedule_action(None, move |url| schedules::delete(url, &id), cx);
                        },
                    ))),
            );
        if let Some(runs) = self.board.runs.get(&id) {
            card = card.child(match runs {
                Runs::Loading => note("Loading runs…"),
                Runs::Failed(e) => note(&format!("Couldn't load runs: {e}")),
                Runs::Loaded(list) if list.is_empty() => note("No runs yet."),
                Runs::Loaded(list) => div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(list.iter().enumerate().map(|(i, r)| {
                        let color = match r.state {
                            "succeeded" => theme::green(),
                            "failed" | "timed out" => theme::red(),
                            "running" => theme::blue(),
                            _ => theme::text_faint(),
                        };
                        let (agent, session, title) = (s.agent.clone(), r.session_id.clone(), format!("{} (scheduled)", s.name));
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .text_sm()
                            .child(div().w(px(80.)).text_color(color).child(r.state))
                            .child(
                                div()
                                    .w(px(110.))
                                    .text_color(theme::text_muted())
                                    .child(r.started.map(until).unwrap_or_default()),
                            )
                            .child(div().flex_1().min_w(px(0.)).truncate().text_color(theme::red()).child(r.failure.clone()))
                            .when(!r.session_id.is_empty(), |d| {
                                d.child(button(SharedString::from(format!("open-run-{id}-{i}")), "Open", Kind::Ghost).on_click(
                                    cx.listener(move |this, _: &ClickEvent, window, cx| {
                                        this.open_kagent_session(agent.clone(), session.clone(), &title, window, cx)
                                    }),
                                ))
                            })
                    }))
                    .into_any_element(),
            });
        }
        card.into_any_element()
    }
}

type AnyElementList = Vec<gpui::AnyElement>;

fn note(text: &str) -> gpui::AnyElement {
    div().text_sm().text_color(theme::text_faint()).child(text.to_owned()).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_read_as_their_preset() {
        assert_eq!(cron_label("0 9 * * 1-5"), "Weekdays 9:00");
        assert_eq!(cron_label(" 0 *  * * * "), "Every hour");
        assert_eq!(cron_label("*/5 * * * *"), "*/5 * * * *");
        assert_eq!(preset_of("0 18 * * *"), Some(3));
        assert_eq!(preset_of("1 2 3 4 5"), None);
    }
}
