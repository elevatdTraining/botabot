//! The Settings window (⌘, / Ctrl-,) and the list of keyboard shortcuts shown in the shortcuts panel.

use std::cell::RefCell;

use gpui_component::Root;
use gpui_component::input::{Input, InputState};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, Entity, FontWeight, SharedString, TitlebarOptions,
    Window, WindowBounds, WindowHandle, WindowOptions, div, prelude::*, px, size,
};

use crate::fleet::{Kind, button, chip};
use crate::theme::{self, Appearance};
use crate::{auth, server, store};

/// Every shortcut, in gpui key syntax (`secondary` is ⌘ on macOS, Ctrl elsewhere), and what it does.
pub const SHORTCUTS: &[(&str, &[(&str, &str)])] = &[
    (
        "Sessions",
        &[
            ("secondary-n", "New session"),
            ("alt-down", "Next session"),
            ("alt-up", "Previous session"),
            ("secondary-.", "Interrupt the running turn"),
            ("secondary-1", "Jump to conversation 1–8 in the sidebar"),
            ("secondary-9", "Jump to the last conversation"),
            ("secondary-i", "Show or hide the conversation's Info"),
            ("secondary-d", "Star or unstar the conversation"),
        ],
    ),
    ("Prompt", &[("enter", "Send"), ("shift-enter", "New line")]),
    (
        "App",
        &[
            ("secondary-,", "Settings"),
            ("secondary-/", "Keyboard shortcuts"),
            ("secondary-q", "Quit"),
        ],
    ),
];

thread_local! {
    static WINDOW: RefCell<Option<WindowHandle<Root>>> = const { RefCell::new(None) };
}

/// Brings the Settings window forward, opening it if needed.
pub fn open(cx: &mut App) {
    if let Some(handle) = WINDOW.with(|w| *w.borrow()) {
        if handle.update(cx, |_, window, _| window.activate_window()).is_ok() {
            return;
        }
    }
    let bounds = Bounds::centered(None, size(px(720.), px(480.)), cx);
    let opening = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("Settings".into()), ..Default::default() }),
            ..Default::default()
        },
        |window, cx| {
            let view = cx.new(|cx| {
                cx.observe_window_appearance(window, |_, window, cx| theme::sync(window, cx)).detach();
                SettingsView::new(window, cx)
            });
            cx.new(|cx| Root::new(view, window, cx))
        },
    );
    cx.spawn(async move |_| match opening.await {
        Ok(handle) => WINDOW.with(|w| *w.borrow_mut() = Some(handle)),
        Err(e) => log::error!("couldn't open the Settings window: {e:#}"),
    })
    .detach();
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    General,
    Server,
    GitHub,
    M365,
}

/// Your Microsoft 365 connection on the lab's ms-broker (see m365_view.rs: a conversation that
/// needs it offers to connect it too).
enum M365Conn {
    Idle,
    Loading,
    Loaded(crate::backend::m365_link::Status),
    /// Waiting for the Microsoft sign-in in the browser.
    Connecting,
    Failed(String),
}

/// Your GitHub links on the lab's git-broker (see github_view.rs: you're asked to link the first
/// time an agent needs it).
enum GitHubLinks {
    Idle,
    Loading,
    Loaded(Vec<crate::backend::github_link::OrgLink>),
    Failed(String),
}

enum ServerStatus {
    NotSignedIn,
    Working(&'static str),
    SignedIn(server::Me),
    Failed(String),
}

pub struct SettingsView {
    tab: Tab,
    github: GitHubLinks,
    m365: M365Conn,
    _m365_task: Option<gpui::Task<()>>,
    server_url: Entity<InputState>,
    status: ServerStatus,
    claude_code_mode: bool,
    show_test_agents: bool,
}

impl SettingsView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = store::load_settings();
        let claude_code_mode = settings.claude_code_mode;
        let show_test_agents = settings.show_test_agents;
        let saved = settings.server_url;
        let server_url = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("https://botabot.example.org");
            if let Some(url) = &saved {
                input.set_value(url.clone(), window, cx);
            }
            input
        });
        let mut this = Self { tab: Tab::General, github: GitHubLinks::Idle, m365: M365Conn::Idle, _m365_task: None, server_url, status: ServerStatus::NotSignedIn, claude_code_mode, show_test_agents };
        if let (Some(url), Some(_)) = (saved, auth::account()) {
            this.refresh(url, cx);
        }
        this
    }

    /// The kagent gateway the fleet used last: the broker sits behind it.
    fn kagent_url() -> Option<String> {
        store::last_kagent_url(&store::load())
    }

    fn refresh_github(&mut self, cx: &mut Context<Self>) {
        let Some(url) = Self::kagent_url() else {
            self.github = GitHubLinks::Failed("No kagent sessions yet, so there's no GitHub to link.".into());
            return;
        };
        self.github = GitHubLinks::Loading;
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { crate::backend::github_link::status(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                this.github = match result {
                    Ok(s) => GitHubLinks::Loaded(s.orgs),
                    Err(e) => GitHubLinks::Failed(format!("{e:#}")),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn unlink_github(&mut self, org: String, cx: &mut Context<Self>) {
        let Some(url) = Self::kagent_url() else { return };
        self.github = GitHubLinks::Loading;
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { crate::backend::github_link::unlink(&url, &org) }).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.refresh_github(cx),
                    Err(e) => this.github = GitHubLinks::Failed(format!("{e:#}")),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh_m365(&mut self, cx: &mut Context<Self>) {
        let Some(url) = Self::kagent_url() else {
            self.m365 = M365Conn::Failed("No kagent sessions yet, so there's no Microsoft 365 to connect.".into());
            return;
        };
        self.m365 = M365Conn::Loading;
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { crate::backend::m365_link::status(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                this.m365 = match result {
                    Ok(s) => M365Conn::Loaded(s),
                    Err(e) => M365Conn::Failed(format!("{e:#}")),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn connect_m365(&mut self, cx: &mut Context<Self>) {
        let Some(url) = Self::kagent_url() else { return };
        let before = match &self.m365 {
            M365Conn::Loaded(s) => s.linked_at.clone(),
            _ => None,
        };
        self.m365 = M365Conn::Connecting;
        self._m365_task = Some(cx.spawn(async move |this, cx| {
            let u = url.clone();
            let page = match cx.background_executor().spawn(async move { crate::backend::m365_link::start(&u) }).await {
                Ok(p) => p,
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        this.m365 = M365Conn::Failed(format!("{e:#}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update(cx, |_, cx| cx.open_url(&page));
            for _ in 0..100 {
                cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
                let u = url.clone();
                let Ok(s) = cx.background_executor().spawn(async move { crate::backend::m365_link::status(&u) }).await else { continue };
                if s.linked && s.linked_at != before {
                    let _ = this.update(cx, |this, cx| {
                        this.m365 = M365Conn::Loaded(s);
                        cx.notify();
                    });
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.m365 = M365Conn::Failed("Microsoft 365 wasn't connected. Sign in with the same account you use for Botabot, then try again.".into());
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn disconnect_m365(&mut self, cx: &mut Context<Self>) {
        let Some(url) = Self::kagent_url() else { return };
        self.m365 = M365Conn::Loading;
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { crate::backend::m365_link::unlink(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.refresh_m365(cx),
                    Err(e) => this.m365 = M365Conn::Failed(format!("{e:#}")),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn render_m365(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let note = |t: String| div().text_xs().text_color(theme::text_muted()).child(t);
        let connect = |label: &'static str| {
            button("m365-connect", label, Kind::Primary).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.connect_m365(cx)))
        };
        let body: AnyElement = match &self.m365 {
            M365Conn::Idle | M365Conn::Loading => note("Checking…".into()).into_any_element(),
            M365Conn::Connecting => note("Finish signing in with Microsoft in your browser…".into()).into_any_element(),
            M365Conn::Failed(e) => div().flex().flex_col().gap_2().child(note(e.clone())).child(connect("Connect Microsoft 365")).into_any_element(),
            M365Conn::Loaded(s) if s.linked => div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().flex_1().text_color(theme::green()).child(format!("Microsoft 365 connected as {}", s.upn.as_deref().unwrap_or("your account"))))
                .child(chip("m365-reconnect", "Reconnect", false).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.connect_m365(cx))))
                .child(chip("m365-disconnect", "Disconnect", false).on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.disconnect_m365(cx))))
                .into_any_element(),
            M365Conn::Loaded(_) => div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().flex_1().text_color(theme::text_muted()).child("Not connected"))
                .child(connect("Connect Microsoft 365"))
                .into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .max_w(px(560.))
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Microsoft 365"))
            .child(note(
                "Lets Botabot's agents read your mail and work for you, read-only: they can't send, move or \
                 delete anything, and they can't see anyone else's mail. Connecting is a Microsoft sign-in in \
                 your browser; the permission stays in the cluster, never on this Mac or with an agent. \
                 Disconnect revokes it."
                    .into(),
            ))
            .child(div().pt_2().child(body))
    }

    fn render_github(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let note = |t: String| div().text_xs().text_color(theme::text_muted()).child(t);
        let body: AnyElement = match &self.github {
            GitHubLinks::Idle | GitHubLinks::Loading => note("Checking…".into()).into_any_element(),
            GitHubLinks::Failed(e) => note(e.clone()).into_any_element(),
            GitHubLinks::Loaded(orgs) if orgs.is_empty() => note("No GitHub organizations are set up on this kagent.".into()).into_any_element(),
            GitHubLinks::Loaded(orgs) => div()
                .flex()
                .flex_col()
                .gap_2()
                .children(orgs.iter().map(|o| {
                    let org = o.org.clone();
                    let row = div().flex().items_center().gap_3().child(div().w(px(200.)).child(o.org.clone()));
                    if o.linked {
                        row.child(div().flex_1().text_color(theme::green()).child(format!("linked as @{}", o.login.clone().unwrap_or_default())))
                            .child(chip(SharedString::from(format!("unlink-{org}")), "Unlink", false).on_click(cx.listener(
                                move |this, _: &ClickEvent, _, cx| this.unlink_github(org.clone(), cx),
                            )))
                    } else {
                        row.child(div().flex_1().text_color(theme::text_muted()).child("not linked"))
                    }
                }))
                .into_any_element(),
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .max_w(px(560.))
            .child(div().font_weight(FontWeight::SEMIBOLD).child("GitHub"))
            .child(note(
                "Coding agents use GitHub as you: your permissions, your name on commits and pull requests. \
                 You're asked to link an organization the first time an agent needs it; the GitHub token stays \
                 in the cluster, never on this Mac or with an agent. Unlink revokes it."
                    .into(),
            ))
            .child(div().pt_2().child(body))
    }

    /// Asks the server who we are, with the token we already hold.
    fn refresh(&mut self, url: String, cx: &mut Context<Self>) {
        self.status = ServerStatus::Working("Checking your sign-in…");
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { server::check(&url) }).await;
            let _ = this.update(cx, |this, cx| {
                this.status = match result {
                    Ok(me) => ServerStatus::SignedIn(me),
                    Err(e) => ServerStatus::Failed(format!("{e:#}")),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Discovery, then the browser sign-in, then `/me`.
    fn connect(&mut self, cx: &mut Context<Self>) {
        let url = server::normalize_url(&self.server_url.read(cx).value());
        if url.is_empty() {
            self.status = ServerStatus::Failed("Enter the server's URL".into());
            cx.notify();
            return;
        }
        let mut settings = store::load_settings();
        settings.server_url = Some(url.clone());
        store::save_settings(&settings);
        self.status = ServerStatus::Working("Contacting the server…");
        cx.notify();

        cx.spawn(async move |this, cx| {
            let fail = |this: &gpui::WeakEntity<Self>, cx: &mut gpui::AsyncApp, e: anyhow::Error| {
                let _ = this.update(cx, |this, cx| {
                    this.status = ServerStatus::Failed(format!("{e:#}"));
                    cx.notify();
                });
            };
            let u = url.clone();
            let discovery = match cx.background_executor().spawn(async move { server::discover(&u) }).await {
                Ok(d) => d,
                Err(e) => return fail(&this, cx, e),
            };
            let pending = match auth::begin_sign_in(discovery.auth_config()) {
                Ok(p) => p,
                Err(e) => return fail(&this, cx, e),
            };
            let _ = this.update(cx, |this, cx| {
                cx.open_url(&pending.url);
                this.status = ServerStatus::Working("Finish signing in in your browser…");
                cx.notify();
            });
            let result = cx
                .background_executor()
                .spawn(async move {
                    pending.finish()?;
                    server::check(&url)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.status = match result {
                    Ok(me) => ServerStatus::SignedIn(me),
                    Err(e) => ServerStatus::Failed(format!("{e:#}")),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn sign_out(&mut self, cx: &mut Context<Self>) {
        auth::sign_out();
        self.status = ServerStatus::NotSignedIn;
        cx.notify();
    }

    fn render_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let current = theme::appearance(cx);
        let choices = [Appearance::System, Appearance::Light, Appearance::Dark].into_iter().map(|a| {
            chip(SharedString::from(format!("appearance-{}", a.label())), a.label(), a == current)
                .on_click(move |_, window, cx| theme::set_appearance(a, window, cx))
        });
        let mode = self.claude_code_mode;
        let modes = [(false, "Off"), (true, "On")].into_iter().map(|(on, label)| {
            chip(SharedString::from(format!("claude-code-mode-{label}")), label, on == mode).on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    this.claude_code_mode = on;
                    let mut settings = store::load_settings();
                    settings.claude_code_mode = on;
                    store::save_settings(&settings);
                    cx.notify();
                },
            ))
        });
        let test_agents = self.show_test_agents;
        let test_choices = [(false, "Off"), (true, "On")].into_iter().map(|(on, label)| {
            chip(SharedString::from(format!("show-test-agents-{label}")), label, on == test_agents).on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    this.show_test_agents = on;
                    let mut settings = store::load_settings();
                    settings.show_test_agents = on;
                    store::save_settings(&settings);
                    cx.notify();
                },
            ))
        });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .max_w(px(520.))
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Appearance"))
            .child(div().text_xs().text_color(theme::text_muted()).child("Follow the system, or always use light or dark."))
            .child(div().pt_2().flex().gap_2().children(choices))
            .child(div().pt_6().font_weight(FontWeight::SEMIBOLD).child("Claude Code mode"))
            .child(div().text_xs().text_color(theme::text_muted()).child(
                "Work with the coding agent directly. Off: your assistant hands coding work to it and reports back.",
            ))
            .child(div().pt_2().flex().gap_2().children(modes))
            .child(div().pt_6().font_weight(FontWeight::SEMIBOLD).child("Show test agents"))
            .child(div().text_xs().text_color(theme::text_muted()).child(
                "For developers: also offer the lab's probe and test agents when picking an agent.",
            ))
            .child(div().pt_2().flex().gap_2().children(test_choices))
    }

    fn render_server(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = matches!(self.status, ServerStatus::Working(_));
        let status: AnyElement = match &self.status {
            ServerStatus::NotSignedIn => div().text_color(theme::text_muted()).child("Not signed in.").into_any_element(),
            ServerStatus::Working(what) => div().text_color(theme::text_muted()).child(*what).into_any_element(),
            ServerStatus::Failed(e) => div().text_color(theme::red()).child(e.clone()).into_any_element(),
            ServerStatus::SignedIn(me) => div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().size_2().rounded_full().bg(theme::green()))
                        .child(format!(
                            "Signed in as {}",
                            me.name.clone().or_else(|| me.username.clone()).unwrap_or_else(|| "you".into())
                        )),
                )
                .when_some(me.username.clone(), |d, u| d.child(div().text_xs().text_color(theme::text_muted()).child(u)))
                .when(!me.roles.is_empty(), |d| {
                    d.child(div().text_xs().text_color(theme::text_muted()).child(format!("Roles: {}", me.roles.join(", "))))
                })
                .into_any_element(),
        };
        let signed_in = matches!(self.status, ServerStatus::SignedIn(_));
        div()
            .flex()
            .flex_col()
            .gap_4()
            .max_w(px(520.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Botabot server"))
                    .child(div().text_xs().text_color(theme::text_muted()).child(
                        "Your organization's Botabot server runs your agents and keeps your sessions. \
                         Enter its address and sign in with your work account.",
                    )),
            )
            .child(Input::new(&self.server_url))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("connect", if signed_in { "Sign in again" } else { "Connect and sign in" }, Kind::Primary)
                            .when(!busy, |b| b.on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.connect(cx)))),
                    )
                    .when(signed_in, |d| {
                        d.child(
                            button("signout", "Sign out", Kind::Ghost)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.sign_out(cx))),
                        )
                    }),
            )
            .child(status)
    }
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = [(Tab::General, "General"), (Tab::Server, "Server"), (Tab::GitHub, "GitHub"), (Tab::M365, "Microsoft 365")].into_iter().map(|(tab, label)| {
            chip(SharedString::from(format!("tab-{label}")), label, self.tab == tab).on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    this.tab = tab;
                    if tab == Tab::GitHub {
                        this.refresh_github(cx);
                    }
                    if tab == Tab::M365 {
                        this.refresh_m365(cx);
                    }
                    cx.notify();
                },
            ))
        }).collect::<Vec<_>>();
        let page: AnyElement = match self.tab {
            Tab::General => self.render_general(cx).into_any_element(),
            Tab::Server => self.render_server(cx).into_any_element(),
            Tab::GitHub => self.render_github(cx).into_any_element(),
            Tab::M365 => self.render_m365(cx).into_any_element(),
        };
        div()
            .size_full()
            .p_4()
            .flex()
            .flex_col()
            .gap_4()
            .bg(theme::bg())
            .text_color(theme::text())
            .text_sm()
            .child(div().flex().gap_2().children(tabs))
            .child(div().flex_1().min_h(px(0.)).child(page))
    }
}
