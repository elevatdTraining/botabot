//! The root view: fleet sidebar + the selected session (or the new-session form).

use std::time::{Duration, SystemTime};

use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, Entity, FocusHandle, Focusable, FontWeight,
    Animation, AnimationExt, KeyBinding, PathPromptOptions, Rgba, SharedString, Stateful, Subscription, Task, WeakEntity, Window,
    actions, div, prelude::*, px,
};

use crate::backend::{BackendKind, PermissionMode, SessionConfig};
use crate::backend::hitl::Request;
use crate::session::{CardState, Entry, QuestionCard, Session, Status, truncate};
use crate::history::{self, PastSession};
use gpui_component::clipboard::Clipboard;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::text::TextView;
use crate::commands::{self, Parsed};
use crate::{auth, stars, store, theme};

#[path = "schedules_view.rs"]
mod schedules_view;
#[path = "github_view.rs"]
mod github_view;
#[path = "m365_view.rs"]
mod m365_view;
#[path = "naming_view.rs"]
mod naming_view;
#[path = "info_view.rs"]
mod info_view;
#[path = "events_view.rs"]
mod events_view;
#[path = "embers_view.rs"]
mod embers_view;

actions!(fleet, [NewSession, NextSession, PrevSession, InterruptSession, Quit, OpenSettings, ShowShortcuts, NameConversations, ToggleInfo, ToggleStar, GoTo1, GoTo2, GoTo3, GoTo4, GoTo5, GoTo6, GoTo7, GoTo8, GoToLast]);

/// The platform's primary modifier on `key`: cmd on macOS, ctrl elsewhere.
macro_rules! secondary {
    ($key:literal) => {
        if cfg!(target_os = "macos") { concat!("cmd-", $key) } else { concat!("ctrl-", $key) }
    };
}

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(secondary!("n"), NewSession, None),
        KeyBinding::new("alt-down", NextSession, None),
        KeyBinding::new("alt-up", PrevSession, None),
        KeyBinding::new(secondary!("."), InterruptSession, None),
        KeyBinding::new(secondary!("q"), Quit, None),
        KeyBinding::new(secondary!(","), OpenSettings, None),
        KeyBinding::new(secondary!("/"), ShowShortcuts, None),
        KeyBinding::new(secondary!("i"), ToggleInfo, None),
        KeyBinding::new(secondary!("d"), ToggleStar, None),
        KeyBinding::new(secondary!("1"), GoTo1, None),
        KeyBinding::new(secondary!("2"), GoTo2, None),
        KeyBinding::new(secondary!("3"), GoTo3, None),
        KeyBinding::new(secondary!("4"), GoTo4, None),
        KeyBinding::new(secondary!("5"), GoTo5, None),
        KeyBinding::new(secondary!("6"), GoTo6, None),
        KeyBinding::new(secondary!("7"), GoTo7, None),
        KeyBinding::new(secondary!("8"), GoTo8, None),
        KeyBinding::new(secondary!("9"), GoToLast, None),
    ]);
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &OpenSettings, cx| crate::settings::open(cx));
}

struct NewSessionForm {
    name: Entity<InputState>,
    cwd: Entity<InputState>,
    model: Entity<InputState>,
    kagent_url: Entity<InputState>,
    kagent_agent: Entity<InputState>,
    first_prompt: Entity<TextareaState>,
    backend: BackendKind,
    mode: PermissionMode,
    error: Option<String>,
    /// The agents the kagent controller offers, as `namespace/name`.
    agents: AgentList,
    /// Agents picked in the list; Start opens one session for each.
    picked: Vec<String>,
}

/// Your earlier sessions with the one picked agent, from kagent.
enum KagentPast {
    /// No single agent picked.
    Idle,
    Loading,
    Loaded(Vec<crate::backend::kagent::PastKagentSession>),
    Failed(String),
}

enum AgentList {
    Loading,
    Loaded(Vec<String>),
    /// Couldn't list them: the free-text field takes over.
    Failed(String),
}

pub struct Fleet {
    sessions: Vec<Entity<Session>>,
    selected: Option<usize>,
    composing: bool,
    prompt: Entity<TextareaState>,
    form: NewSessionForm,
    focus: FocusHandle,
    /// When the primary modifier (⌘, or Ctrl) went down, while it is held: drives the number hints.
    modifier_since: Option<std::time::Instant>,
    _hint_task: Option<Task<()>>,
    /// Claude Code sessions previously run in the composer's working directory.
    past: Vec<PastSession>,
    past_loading: bool,
    /// Entra sign-in state (only shown when auth.json exists in the config folder).
    auth_configured: bool,
    account: Option<auth::Account>,
    signing_in: bool,
    auth_error: Option<String>,
    shortcuts_open: bool,
    /// The add-an-agent row under a conversation's agents is open.
    adding: bool,
    /// The Schedules page is showing (instead of a session or the form).
    scheduling: bool,
    /// The Events page is showing (admins only; it asks the event broker).
    eventing: bool,
    events: events_view::Events,
    /// The pinned conversation's cards and mail answers ([`embers_view`]).
    embers: embers_view::Embers,
    board: schedules_view::Board,
    github: github_view::Links,
    m365: m365_view::M365Link,
    confirm: m365_view::Confirmations,
    _confirm_poll: Task<()>,
    _past_task: Option<Task<()>>,
    _agents_task: Option<Task<()>>,
    kagent_past: KagentPast,
    _kagent_past_task: Option<Task<()>>,
    /// The conversation's name field, while the person renames it.
    rename: Entity<InputState>,
    renaming: bool,
    naming: naming_view::Naming,
    /// The conversation's Info pane (⌘I).
    info: info_view::Info,
    /// Starred conversations (meter keeps them; ⌘D).
    stars: stars::Stars,
    /// The account epoch last taken in ([`Self::sync_account`]).
    account_seen: u64,
    _subs: Vec<Subscription>,
    _ticker: gpui::Task<()>,
}

impl Focusable for Fleet {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Fleet {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 10)
                .submit_on_enter(true)
                .placeholder("Message this session…  (Enter to send, Shift-Enter for a new line)")
        });
        let mk = |ph: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(ph))
        };
        let form = NewSessionForm {
            name: mk("e.g. api-refactor", window, cx),
            cwd: mk("~/Projects/my-repo", window, cx),
            model: mk("default (e.g. opus, sonnet, haiku)", window, cx),
            kagent_url: mk("http://127.0.0.1:8083", window, cx),
            kagent_agent: mk("namespace/name (kubectl get agents -A)", window, cx),
            first_prompt: cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(3, 10)
                    .placeholder("Optional first prompt  (⌘/Ctrl-Enter to start)")
            }),
            // Agents run in kagent by default; the local backends stay one click away.
            backend: BackendKind::Kagent,
            mode: PermissionMode::Default,
            error: None,
            agents: AgentList::Loading,
            picked: Vec::new(),
        };
        if let Ok(cwd) = std::env::current_dir() {
            form.cwd.update(cx, |i, cx| i.set_value(cwd.display().to_string(), window, cx));
        }
        if let Some(url) = crate::store::last_kagent_url(&crate::store::load()) {
            form.kagent_url.update(cx, |i, cx| i.set_value(url, window, cx));
        }

        // Enter sends; Shift-Enter adds a line.
        let mut subs = vec![cx.subscribe_in(&prompt, window, |this, _, e: &InputEvent, window, cx| {
            match e {
                InputEvent::PressEnter { shift: false, .. } => this.send_prompt(window, cx),
                // The hints follow what's typed; agent suggestions need kagent's agent list.
                InputEvent::Change => {
                    let typed = this.prompt.read(cx).value().trim_start().to_owned();
                    let wants_agents = typed.starts_with('@') || typed.starts_with("/add ");
                    // Never asked yet, or the last try failed (refresh_agents waits for typing to pause).
                    let stale = match this.form.agents {
                        AgentList::Loading => this._agents_task.is_none(),
                        AgentList::Failed(_) => true,
                        AgentList::Loaded(_) => false,
                    };
                    if wants_agents && stale {
                        this.refresh_agents(cx);
                    }
                    cx.notify()
                }
                _ => {}
            }
        })];
        // In the form, Enter in a one-line field starts the session; in the first prompt, ⌘/Ctrl-Enter.
        for input in [&form.name, &form.cwd, &form.model, &form.kagent_url, &form.kagent_agent] {
            subs.push(cx.subscribe_in(input, window, |this, _, e: &InputEvent, window, cx| {
                if matches!(e, InputEvent::PressEnter { .. }) {
                    this.create_session(window, cx)
                }
            }));
        }
        subs.push(cx.subscribe_in(&form.first_prompt, window, |this, _, e: &InputEvent, window, cx| {
            if matches!(e, InputEvent::PressEnter { secondary: true, .. }) {
                this.create_session(window, cx)
            }
        }));

        subs.push(cx.subscribe(&form.kagent_url, |this, _, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                this.refresh_agents(cx)
            }
        }));
        subs.push(cx.subscribe(&form.cwd, |this, _, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                this.refresh_past(cx)
            }
        }));

        // Losing the window (⌘-Tab) swallows the key release: drop the number hints.
        subs.push(cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() && this.modifier_since.is_some() {
                this.clear_modifier();
                cx.notify();
            }
        }));

        let board = schedules_view::Board::new(window, cx);

        // Renaming a conversation: Enter keeps the name; leaving the field (or Escape) doesn't.
        let rename = cx.new(|cx| InputState::new(window, cx).placeholder("Conversation name"));
        subs.push(cx.subscribe_in(&rename, window, |this, _, e: &InputEvent, window, cx| match e {
            InputEvent::PressEnter { .. } => this.commit_rename(window, cx),
            InputEvent::Blur => this.cancel_rename(cx),
            _ => {}
        }));

        // Tab in the composer takes the first suggestion. This has to run before key bindings:
        // the textarea binds Tab to indent, and bindings win over key-down handlers.
        let fleet = cx.entity().downgrade();
        let composer = prompt.focus_handle(cx);
        subs.push(cx.intercept_keystrokes(move |e, window, cx| {
            let k = &e.keystroke;
            if k.key != "tab" || k.modifiers.modified() || !composer.is_focused(window) {
                return;
            }
            if fleet.update(cx, |this, cx| this.accept_hint(window, cx)).unwrap_or(false) {
                cx.stop_propagation();
            }
        }));

        theme::sync(window, cx);
        subs.push(cx.observe_window_appearance(window, |_, window, cx| theme::sync(window, cx)));

        // Ask the broker for confirmations waiting on you (it does nothing unless you're signed in
        // and a kagent conversation is open).
        let confirm_poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(m365_view::CONFIRM_EVERY).await;
                if this.update(cx, |this, cx| this.poll_confirmations(cx)).is_err() {
                    break;
                }
            }
        });

        // Repaint once a second so "working 12s" style timers advance, and take in a sign-out or
        // sign-in made in Settings.
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |this, cx| {
                    this.sync_account(cx);
                    cx.notify()
                }).is_err() {
                    break;
                }
            }
        });

        let mut fleet = Self {
            sessions: Vec::new(),
            selected: None,
            composing: false,
            prompt,
            form,
            focus: cx.focus_handle(),
            past: Vec::new(),
            past_loading: false,
            auth_configured: auth::config().is_some(),
            account: auth::account(),
            signing_in: false,
            auth_error: None,
            shortcuts_open: false,
            adding: false,
            scheduling: false,
            eventing: false,
            events: Default::default(),
            embers: Default::default(),
            board,
            github: github_view::Links::default(),
            m365: m365_view::M365Link::default(),
            confirm: m365_view::Confirmations::default(),
            _confirm_poll: confirm_poll,
            _past_task: None,
            _agents_task: None,
            kagent_past: KagentPast::Idle,
            _kagent_past_task: None,
            rename,
            renaming: false,
            modifier_since: None,
            _hint_task: None,
            naming: naming_view::Naming::default(),
            info: info_view::Info::default(),
            stars: stars::Stars::new(auth::account_epoch()),
            account_seen: auth::account_epoch(),
            _subs: subs,
            _ticker: ticker,
        };
        let saved = store::load();
        // Start the form on the kagent controller used last, so it needn't be retyped.
        if let Some(url) = saved.iter().rev().map(|c| c.kagent_url.trim()).find(|u| !u.is_empty()) {
            let url = url.to_owned();
            fleet.form.kagent_url.update(cx, |i, cx| i.set_value(url, window, cx));
        }
        for config in saved {
            fleet.add_session(config, cx);
        }
        if std::env::var("BOTABOT_CHART_DEMO").as_deref() == Ok("1") {
            fleet.add_chart_demo(cx);
        }
        fleet.refresh_past(cx);
        fleet.load_stars(None, cx);
        fleet.check_events(cx);
        fleet.ensure_pinned(cx);
        // The first conversation in the list: the pinned one, when there is one.
        match fleet.leads(cx).first() {
            Some(&first) => fleet.select(first, window, cx),
            None => fleet.new_conversation(window, cx),
        }
        fleet
    }

    fn add_session(&mut self, config: SessionConfig, cx: &mut Context<Self>) -> Entity<Session> {
        // A conversation shows one merged transcript, so its sessions share one scroll position.
        let shared = config.conversation.as_ref().and_then(|c| {
            self.sessions
                .iter()
                .find(|s| s.read(cx).config.conversation.as_ref() == Some(c))
                .map(|s| s.read(cx).scroll.clone())
        });
        let session = cx.new(|_| {
            let mut s = Session::new(config);
            if let Some(scroll) = shared {
                s.scroll = scroll;
            }
            s
        });
        self._subs.push(cx.observe(&session, |this, s, cx| {
            this.watch_turns(&s, cx);
            this.refresh_unnamed(cx);
            cx.notify()
        }));
        self._subs.push(cx.subscribe(&session, |this, _, _: &crate::session::ConfigChanged, cx| this.save(cx)));
        // Another account's pinned conversation is kept, never loaded.
        let hidden = store::is_hidden(&session.read(cx).config, self.pinned_owner_ref());
        if !hidden {
            session.update(cx, |s, cx| s.load_history(cx));
        }
        self.sessions.push(session.clone());
        session
    }

    /// Rescan ~/.claude/projects for the composer's folder (debounced; typing restarts it).
    fn refresh_past(&mut self, cx: &mut Context<Self>) {
        let cwd = self.form.cwd.read(cx).value().trim().to_owned();
        self.past_loading = true;
        self._past_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(250)).await;
            let past = cx.background_executor().spawn(async move { history::list(&cwd) }).await;
            let _ = this.update(cx, |this, cx| {
                this.past = past;
                this.past_loading = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Asks the kagent controller which agents it has (after a pause, so typing a URL
    /// doesn't fire a request per key).
    fn refresh_agents(&mut self, cx: &mut Context<Self>) {
        let url = self.form.kagent_url.read(cx).value().trim().to_owned();
        self.form.agents = AgentList::Loading;
        self._agents_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(400)).await;
            let result = cx
                .background_executor()
                .spawn(async move { crate::backend::kagent::list_agents(&url) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.form.agents = match result {
                    Ok(agents) => {
                        // Probes and test agents only with the developer setting on. Agents already
                        // in open conversations stay reachable: commands address them by name.
                        let agents = crate::agents::visible_agents(&agents, crate::store::load_settings().show_test_agents);
                        this.form.picked.retain(|p| agents.contains(p));
                        let default = crate::store::default_agent(crate::store::load_settings().claude_code_mode);
                        if this.form.picked.is_empty() {
                            if agents.iter().any(|a| a == default) {
                                this.form.picked = vec![default.to_owned()];
                            } else if agents.len() == 1 {
                                this.form.picked = agents.clone();
                            }
                        }
                        AgentList::Loaded(agents)
                    }
                    Err(e) => AgentList::Failed(format!("{e:#}")),
                };
                this.refresh_kagent_past(cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// With exactly one agent picked, asks kagent for your earlier sessions with it.
    fn refresh_kagent_past(&mut self, cx: &mut Context<Self>) {
        let agent = match self.form.picked.as_slice() {
            [one] if self.form.backend == BackendKind::Kagent => one.clone(),
            _ => {
                self.kagent_past = KagentPast::Idle;
                self._kagent_past_task = None;
                return;
            }
        };
        let url = self.form.kagent_url.read(cx).value().trim().to_owned();
        self.kagent_past = KagentPast::Loading;
        self._kagent_past_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::backend::kagent::list_sessions(&url, &agent) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.kagent_past = match result {
                    Ok(list) => KagentPast::Loaded(list),
                    Err(e) => KagentPast::Failed(format!("{e:#}")),
                };
                cx.notify();
            });
        }));
    }

    /// Add an earlier kagent session to the fleet (or jump to it if it's already there).
    fn resume_kagent(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let KagentPast::Loaded(list) = &self.kagent_past else { return };
        let Some(past) = list.get(ix).cloned() else { return };
        let Some(agent) = self.form.picked.first().cloned() else { return };
        self.open_kagent_session(agent, past.id, &past.title, window, cx);
    }

    /// Opens kagent session `id` with `agent` (or jumps to it if it's already in the fleet).
    fn open_kagent_session(&mut self, agent: String, id: String, title: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(existing) = self.sessions.iter().position(|s| s.read(cx).config.resume.as_deref() == Some(id.as_str())) {
            self.select(existing, window, cx);
            return;
        }
        let f = &self.form;
        let text = |e: &Entity<InputState>, cx: &App| e.read(cx).value().trim().to_owned();
        let config = SessionConfig {
            name: truncate(title, 40),
            backend: BackendKind::Kagent,
            cwd: text(&f.cwd, cx),
            model: text(&f.model, cx),
            permission_mode: f.mode,
            resume: Some(id),
            kagent_url: text(&f.kagent_url, cx),
            kagent_agent: agent,
            conversation: None,
            read_only: false,
            manual_name: false,
            auto_named: false,
            demo: false,
            pinned: false,
            earlier: Vec::new(),
            owner: None,
        };
        let session = self.add_session(config, cx);
        session.update(cx, |s, cx| s.start(cx));
        self.save(cx);
        self.select(self.sessions.len() - 1, window, cx);
        // Its star, if it has one (from another device).
        self.load_stars(Some(self.sessions.len() - 1), cx);
    }

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        let Some(config) = auth::config() else { return };
        let pending = match auth::begin_sign_in(config) {
            Ok(p) => p,
            Err(e) => {
                self.auth_error = Some(format!("{e:#}"));
                cx.notify();
                return;
            }
        };
        cx.open_url(&pending.url);
        self.signing_in = true;
        self.auth_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { pending.finish() }).await;
            let _ = this.update(cx, |this, cx| {
                this.signing_in = false;
                match result {
                    Ok(acct) => {
                        this.account = Some(acct);
                        this.sync_account(cx);
                    }
                    Err(e) => this.auth_error = Some(format!("{e:#}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sign_out(&mut self, cx: &mut Context<Self>) {
        auth::sign_out();
        self.sync_account(cx);
        cx.notify();
    }

    /// The one place an account change (a sign-out or sign-in here or in Settings) is taken in:
    /// everything asked for by the previous account is forgotten. Work still in flight checks
    /// `auth::account_epoch()` itself, so nothing lands even before this runs.
    fn sync_account(&mut self, cx: &mut Context<Self>) {
        let now = auth::account_epoch();
        if now == self.account_seen {
            return;
        }
        self.account_seen = now;
        self.account = auth::account();
        self.reset_events();
        self.reset_embers();
        // The new account's own pinned conversation, never the last one's.
        self.switch_pinned(cx);
        // A different person may have signed in: their account, not the last one's.
        self.m365 = Default::default();
        // Names and Info on their way back were asked for by the previous account: dropped.
        self.naming.reset();
        self.info.reset();
        self.stars.reset(now);
        self.clear_confirmations();
        if self.account.is_some() {
            self.refresh_m365(cx);
            self.poll_confirmations(cx);
            self.load_stars(None, cx);
            self.check_events(cx);
            self.ensure_pinned(cx);
            self.watch_pinned(cx);
        } else {
            // The agents' questions were the signed-out person's: the next person never sees them.
            for session in self.sessions.clone() {
                session.update(cx, |s, cx| s.forget_questions(cx));
            }
        }
        cx.notify();
    }

    fn render_shortcuts(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let groups = crate::settings::SHORTCUTS.iter().map(|(group, keys)| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(theme::text_muted()).child(*group))
                .children(keys.iter().map(|(keys, what)| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_6()
                        .py_0p5()
                        .child(*what)
                        .child(div().px_1p5().rounded_sm().border_1().border_color(theme::border()).text_xs().font_family(theme::mono()).child(key_label(keys)))
                }))
        });
        // A centered panel over a dimmed backdrop; clicking the backdrop or ⌘/ closes it.
        div()
            .id("shortcuts-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::hsla(0., 0., 0., 0.4))
            .on_click(move |_, _, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.shortcuts_open = false;
                    cx.notify();
                });
            })
            .child(
                div()
                    .id("shortcuts")
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .min_w(px(380.))
                    .p_5()
                    .rounded_lg()
                    .bg(theme::panel_bg())
                    .border_1()
                    .border_color(theme::border())
                    .text_sm()
                    .text_color(theme::text())
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Keyboard shortcuts"))
                    .children(groups),
            )
    }

    fn render_account(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let body: AnyElement = match (&self.account, self.signing_in) {
            (_, true) => div()
                .text_xs()
                .text_color(theme::text_muted())
                .child("Finish signing in in your browser…")
                .into_any_element(),
            (Some(acct), false) => div()
                .flex()
                .items_center()
                .gap_2()
                .child(dot(theme::green()))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .child(div().text_xs().truncate().child(acct.name.clone()))
                        .child(div().text_xs().text_color(theme::text_faint()).truncate().child(acct.username.clone())),
                )
                .child(
                    button("signout", "Sign out", Kind::Ghost)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.sign_out(cx))),
                )
                .into_any_element(),
            (None, false) => button("signin", "Sign in with Entra ID", Kind::Ghost)
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.sign_in(cx)))
                .into_any_element(),
        };
        div()
            .mx_2()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(theme::border())
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().text_color(theme::text_muted()).child("Account"))
            .child(body)
            .when_some(self.auth_error.clone(), |d, e| {
                d.child(div().text_xs().text_color(theme::red()).child(truncate(&e, 300)))
            })
    }

    fn browse_cwd(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose working directory".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let picked = rx.await;
            let _ = this.update_in(cx, |this, window, cx| match picked {
                Ok(Ok(Some(paths))) => {
                    if let Some(dir) = paths.into_iter().next() {
                        this.form.cwd.update(cx, |i, cx| i.set_value(dir.display().to_string(), window, cx));
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => {
                    this.form.error = Some(format!("Folder picker unavailable: {e:#}"));
                    cx.notify();
                }
                Err(_) => {}
            });
        })
        .detach();
    }

    /// Add a past Claude Code session to the fleet (or jump to it if it's already there).
    fn resume_past(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(past) = self.past.get(ix).cloned() else { return };
        if let Some(existing) = self
            .sessions
            .iter()
            .position(|s| s.read(cx).config.resume.as_deref() == Some(past.id.as_str()))
        {
            self.select(existing, window, cx);
            return;
        }
        let f = &self.form;
        let text = |e: &Entity<InputState>, cx: &App| e.read(cx).value().trim().to_owned();
        let backend = if f.backend == BackendKind::Kagent { BackendKind::ClaudeCli } else { f.backend };
        let config = SessionConfig {
            name: truncate(&past.title, 40),
            backend,
            cwd: text(&f.cwd, cx),
            model: text(&f.model, cx),
            permission_mode: f.mode,
            resume: Some(past.id.clone()),
            kagent_url: String::new(),
            kagent_agent: String::new(),
            conversation: None,
            read_only: false,
            manual_name: false,
            auto_named: false,
            demo: false,
            pinned: false,
            earlier: Vec::new(),
            owner: None,
        };
        let session = self.add_session(config, cx);
        session.update(cx, |s, cx| s.start(cx));
        self.save(cx);
        self.select(self.sessions.len() - 1, window, cx);
    }

    fn save(&self, cx: &App) {
        let configs: Vec<SessionConfig> = self.sessions.iter().map(|s| s.read(cx).config.clone()).collect();
        store::save(&saved_configs(configs));
    }

    /// The chart demo (`BOTABOT_CHART_DEMO=1`): a local, read-only conversation with one
    /// `show_chart` step per chart type, made-up data. Never saved; nothing is sent anywhere.
    fn add_chart_demo(&mut self, cx: &mut Context<Self>) {
        let config = SessionConfig {
            name: "Chart demo".into(),
            backend: BackendKind::Kagent,
            read_only: true,
            manual_name: true,
            demo: true,
            ..Default::default()
        };
        let session = self.add_session(config, cx);
        session.update(cx, |s, cx| {
            s.transcript.push(Entry::Notice("Demo data: these charts are drawn from made-up values, not from an agent.".into()));
            for (i, args) in crate::chart_view::demo_steps().iter().enumerate() {
                let mut entry = crate::session::tool_entry(format!("demo-{i}"), "mcp__charts__show_chart", args);
                crate::session::settle_tool(&mut entry, false, "shown".into());
                s.transcript.push(entry);
            }
            s.times = vec![SystemTime::now(); s.transcript.len()];
            cx.notify();
        });
    }

    fn current(&self) -> Option<&Entity<Session>> {
        self.selected.and_then(|i| self.sessions.get(i))
    }

    /// The first session of each conversation (and every session that isn't in one), in sidebar
    /// order: starred conversations first, then the rest, each in the fleet's order. The sidebar
    /// rows, their number hints and ⌘1–9 all come from here.
    fn leads(&self, cx: &App) -> Vec<usize> {
        self.sidebar_rows(cx).into_iter().map(|r| r.0).collect()
    }

    /// [`Self::leads`], each with where its star lives (None: can't be starred) and whether it's
    /// starred. One pass over the fleet.
    fn sidebar_rows(&self, cx: &App) -> Vec<(usize, Option<String>, bool)> {
        let configs: Vec<&SessionConfig> = self.sessions.iter().map(|s| &s.read(cx).config).collect();
        let mut groups: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
        let mut leads = Vec::new();
        let owner = self.pinned_owner_ref();
        for (i, c) in configs.iter().enumerate() {
            // Another account's pinned conversation isn't listed.
            if store::is_hidden(c, owner) {
                continue;
            }
            match c.conversation.as_deref() {
                Some(conv) => {
                    let members = groups.entry(conv).or_default();
                    if members.is_empty() {
                        leads.push(i);
                    }
                    members.push(i);
                }
                None => leads.push(i),
            }
        }
        let pinned = self.pinned_ix(cx);
        let rows: Vec<(usize, Option<String>, bool)> = leads
            .into_iter()
            .map(|i| {
                // The pinned conversation is always first: it isn't starred.
                if pinned == Some(i) {
                    return (i, None, false);
                }
                let ctx = match configs[i].conversation.as_deref() {
                    Some(conv) => stars::star_context(groups[conv].iter().map(|&j| configs[j])),
                    None => stars::star_context([configs[i]]),
                };
                let starred = ctx.as_deref().is_some_and(|c| self.stars.is_starred(c));
                (i, ctx, starred)
            })
            .collect();
        let is_pinned: Vec<bool> = rows.iter().map(|r| pinned == Some(r.0)).collect();
        let starred: Vec<bool> = rows.iter().map(|r| r.2).collect();
        let mut rows: Vec<Option<_>> = rows.into_iter().map(Some).collect();
        row_order(&is_pinned, &starred).into_iter().filter_map(|r| rows[r].take()).collect()
    }

    /// Where session `ix`'s conversation keeps its star; None when it can't be starred (a
    /// read-only view, a local session, or no kagent context yet).
    fn star_ctx(&self, ix: usize, cx: &App) -> Option<String> {
        // The pinned conversation is always first: it isn't starred.
        if self.sessions.get(ix).is_some_and(|s| s.read(cx).config.pinned) {
            return None;
        }
        stars::star_context(self.members(ix, cx).into_iter().map(|i| &self.sessions[i].read(cx).config))
    }

    fn is_starred(&self, ix: usize, cx: &App) -> bool {
        self.star_ctx(ix, cx).is_some_and(|c| self.stars.is_starred(&c))
    }

    /// Asks meter which conversations in the fleet are starred (at startup and on sign-in), or
    /// only `only`'s (a conversation just opened from kagent). Nothing when signed out. Batches
    /// past the burst wait on a timer; each is taken as it comes back (a later failure keeps the
    /// earlier ones), and answers for another account are dropped.
    fn load_stars(&mut self, only: Option<usize>, cx: &mut Context<Self>) {
        if self.auth_configured && self.account.is_none() {
            return;
        }
        let mut by_url: Vec<(String, Vec<String>)> = Vec::new();
        let rows: Vec<(usize, String)> = match only {
            Some(ix) => self.star_ctx(ix, cx).map(|c| (ix, c)).into_iter().collect(),
            None => self.sidebar_rows(cx).into_iter().filter_map(|(i, c, _)| Some((i, c?))).collect(),
        };
        for (i, ctx) in rows {
            let url = self.sessions[i].read(cx).config.kagent_url.clone();
            match by_url.iter_mut().find(|(u, _)| *u == url) {
                Some((_, ids)) if !ids.contains(&ctx) => ids.push(ctx),
                Some(_) => {}
                None => by_url.push((url, vec![ctx])),
            }
        }
        for (url, ids) in by_url {
            let ticket = self.stars.ticket();
            cx.spawn(async move |this, cx| {
                for (wait, batch) in stars::batches(&ids) {
                    if !wait.is_zero() {
                        cx.background_executor().timer(wait).await;
                    }
                    let (u, b) = (url.clone(), batch.clone());
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            let token = crate::backend::kagent::bearer("")?;
                            stars::read_batch(&u, token.as_deref(), &b)
                        })
                        .await;
                    let go_on = this
                        .update(cx, |this, cx| match result {
                            Ok(starred) => {
                                let taken = this.stars.loaded(ticket, auth::account_epoch(), &starred, &batch);
                                if taken {
                                    cx.notify();
                                }
                                taken
                            }
                            Err(e) => {
                                log::info!("loading stars: {e:#}");
                                false
                            }
                        })
                        .unwrap_or(false);
                    if !go_on {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    /// Stars or unstars session `ix`'s conversation: shown at once, saved in meter, put back
    /// (with a quiet note) if meter doesn't take it.
    fn toggle_star(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(ctx) = self.star_ctx(ix, cx) else { return };
        let url = self.sessions[ix].read(cx).config.kagent_url.clone();
        let toggle = self.stars.toggle(&ctx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (c, on) = (toggle.ctx.clone(), toggle.on);
            let result = cx
                .background_executor()
                .spawn(async move {
                    let token = crate::backend::kagent::bearer("")?;
                    crate::backend::kagent::put_starred(&url, token.as_deref(), &c, on)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(e) = &result {
                    log::info!("starring conversation {}: {e:#}", toggle.ctx);
                }
                if this.stars.toggled(&toggle, auth::account_epoch(), result.is_ok()) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn on_toggle_star(&mut self, _: &ToggleStar, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(sel) = self.selected.filter(|_| !self.composing && !self.scheduling && !self.eventing) {
            self.toggle_star(sel, cx);
        }
    }

    /// The sessions in session `ix`'s conversation (just `ix` when it isn't in one).
    fn members(&self, ix: usize, cx: &App) -> Vec<usize> {
        let Some(conversation) = self.sessions.get(ix).and_then(|s| s.read(cx).config.conversation.clone()) else {
            return vec![ix];
        };
        (0..self.sessions.len())
            .filter(|&i| self.sessions[i].read(cx).config.conversation.as_ref() == Some(&conversation))
            .collect()
    }

    /// How commands address each member: its agent (namespace/name), or its name.
    fn member_names(&self, group: &[usize], cx: &App) -> Vec<String> {
        group
            .iter()
            .map(|&i| {
                let c = &self.sessions[i].read(cx).config;
                if c.backend == BackendKind::Kagent { c.kagent_agent.clone() } else { c.name.clone() }
            })
            .collect()
    }

    /// Suggestions for what's typed in the composer: agents after `@` or `/add `, else commands.
    fn hints(&self, cx: &App) -> Vec<commands::Hint> {
        let Some(sel) = self.selected else { return Vec::new() };
        let group = self.members(sel, cx);
        let names = self.member_names(&group, cx);
        let typed = self.prompt.read(cx).value().to_string();
        let available: &[String] = match &self.form.agents {
            AgentList::Loaded(list) if self.sessions[sel].read(cx).config.backend == BackendKind::Kagent => list,
            _ => &[],
        };
        commands::hints(&typed, &names, available)
    }

    /// Tab takes the first suggestion.
    fn accept_hint(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let hints = self.hints(cx);
        log::debug!("tab: {} suggestion(s)", hints.len());
        let Some(first) = hints.into_iter().next() else { return false };
        self.prompt.update(cx, |p, cx| p.set_value(first.insert, window, cx));
        true
    }

    /// What the other agents and the person said since session `ix` last did anything, for a
    /// conversation of several agents (each has its own kagent session and sees only its own turns).
    fn catch_up_for(&self, ix: usize, group: &[usize], cx: &App) -> Option<String> {
        if group.len() < 2 {
            return None;
        }
        let target = self.sessions[ix].read(cx);
        let since = crate::session::last_turn(&target.transcript, &target.times);
        let mut lines = Vec::new();
        for &other in group.iter().filter(|&&i| i != ix) {
            let s = self.sessions[other].read(cx);
            let agent = s.config.kagent_agent.rsplit('/').next().unwrap_or(&s.config.kagent_agent).to_owned();
            for (entry, at) in s.transcript.iter().zip(&s.times) {
                let (who, text) = match entry {
                    Entry::User(t) => ("You".to_owned(), t),
                    Entry::Assistant(t) => (agent.clone(), t),
                    _ => continue,
                };
                lines.push(crate::catchup::Line { at: *at, who, text: text.clone() });
            }
        }
        crate::catchup::catch_up(&lines, since, crate::catchup::CAP)
    }

    /// Brings `agent` into the selected session's conversation, as a new kagent session.
    fn add_member(&mut self, agent: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sel) = self.selected else { return };
        let base = self.sessions[sel].read(cx).config.clone();
        if base.backend != BackendKind::Kagent {
            self.sessions[sel].update(cx, |s, cx| s.note("Only kagent conversations can bring in other agents.".into(), cx));
            return;
        }
        let group = self.members(sel, cx);
        let names = self.member_names(&group, cx);
        if let Some(pos) = names.iter().position(|n| *n == agent) {
            self.select(group[pos], window, cx);
            return;
        }
        let short = |a: &str| a.rsplit('/').next().unwrap_or(a).to_owned();
        // A conversation still named after its agents (as the app shows them, or the raw names of
        // older ones) is renamed to include the new one.
        let human = names.iter().map(|n| crate::agents::human_agent(n)).collect::<Vec<_>>().join(" + ");
        let raw = names.iter().map(|n| short(n)).collect::<Vec<_>>().join(" + ");
        let name = if base.name == human || base.name == raw {
            format!("{human} + {}", crate::agents::human_agent(&agent))
        } else {
            base.name.clone()
        };
        let conversation = base.conversation.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        for &i in &group {
            let (conversation, name) = (conversation.clone(), name.clone());
            self.sessions[i].update(cx, |s, _| {
                s.config.conversation = Some(conversation);
                s.config.name = name;
            });
        }
        let config = SessionConfig { name, kagent_agent: agent, resume: None, conversation: Some(conversation), read_only: false, ..base };
        let session = self.add_session(config, cx);
        session.update(cx, |s, cx| s.start(cx));
        self.adding = false;
        self.save(cx);
        self.select(self.sessions.len() - 1, window, cx);
    }

    fn select(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.sessions.len() {
            return;
        }
        let switching = self.selected.is_none_or(|sel| !self.members(sel, cx).contains(&ix));
        // Back from a page (Schedules, Events, the form): the conversation shows again.
        let was_hidden = self.composing || self.scheduling || self.eventing;
        self.selected = Some(ix);
        self.composing = false;
        self.scheduling = false;
        self.eventing = false;
        self.renaming = false;
        if switching {
            self.adding = false;
        }
        for i in self.members(ix, cx) {
            self.sessions[i].update(cx, |s, _| s.unread = false);
        }
        self.sessions[ix].update(cx, |s, _| s.scroll.scroll_to_bottom());
        if switching || was_hidden {
            self.watch_pinned(cx);
            // Any conversation's mail answers (the pinned one's were just asked for).
            if self.pinned_ix(cx) != Some(ix) {
                self.check_shown_in(ix, cx);
            }
        }
        window.focus(&self.prompt.focus_handle(cx), cx);
        cx.notify();
    }

    fn open_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composing = true;
        self.scheduling = false;
        self.eventing = false;
        self.form.error = None;
        if self.form.backend == BackendKind::Kagent {
            // Start from the default agent (assistant, or Forge in Claude Code mode) each time.
            self.form.picked.clear();
            self.refresh_agents(cx);
        }
        window.focus(&self.form.name.focus_handle(cx), cx);
        cx.notify();
    }

    fn create_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let f = &self.form;
        let text = |e: &Entity<InputState>, cx: &App| e.read(cx).value().trim().to_owned();
        let mut name = text(&f.name, cx);
        if name.is_empty() {
            name = format!("session-{}", self.sessions.len() + 1);
        }
        let base = SessionConfig {
            name: name.clone(),
            backend: f.backend,
            cwd: text(&f.cwd, cx),
            model: text(&f.model, cx),
            permission_mode: f.mode,
            resume: None,
            kagent_url: text(&f.kagent_url, cx),
            kagent_agent: String::new(),
            conversation: None,
            read_only: false,
            // A name typed here is the person's own.
            manual_name: !text(&f.name, cx).is_empty(),
            auto_named: false,
            demo: false,
            pinned: false,
            earlier: Vec::new(),
            owner: None,
        };
        let mut configs = Vec::new();
        if base.backend == BackendKind::Kagent {
            // Picked agents when the list loaded; otherwise whatever was typed.
            let agents = match &f.agents {
                AgentList::Loaded(_) => f.picked.clone(),
                _ => Some(text(&f.kagent_agent, cx)).filter(|a| !a.is_empty()).into_iter().collect(),
            };
            if agents.is_empty() {
                self.form.error = Some("Pick at least one agent".into());
                cx.notify();
                return;
            }
            // Several agents make one conversation, named once for all of them.
            let named = !text(&f.name, cx).is_empty();
            let title = if named {
                name.clone()
            } else {
                agents.iter().map(|a| crate::agents::human_agent(a)).collect::<Vec<_>>().join(" + ")
            };
            let conversation = (agents.len() > 1).then(|| uuid::Uuid::new_v4().to_string());
            for agent in agents {
                configs.push(SessionConfig {
                    name: title.clone(),
                    kagent_agent: agent,
                    conversation: conversation.clone(),
                    ..base.clone()
                });
            }
        } else {
            configs.push(base);
        }
        let first = f.first_prompt.read(cx).value().trim().to_owned();
        let count = configs.len();
        for (n, config) in configs.into_iter().enumerate() {
            // In a conversation the first prompt goes to its first agent; @name picks another.
            let send = !first.is_empty() && (n == 0 || config.conversation.is_none());
            let session = self.add_session(config, cx);
            session.update(cx, |s, cx| {
                s.start(cx);
                if send {
                    s.send_prompt(first.clone(), cx);
                }
            });
        }
        self.form.name.update(cx, |i, cx| i.set_value("", window, cx));
        self.form.first_prompt.update(cx, |i, cx| i.set_value("", window, cx));
        self.save(cx);
        let ix = self.sessions.len() - count;
        // The first controller is known now: the person's pinned conversation can be made.
        self.ensure_pinned(cx);
        self.select(ix, window, cx);
    }

    fn remove_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.selected else { return };
        if !can_remove(&self.sessions[ix].read(cx).config) {
            return;
        }
        let session = self.sessions.remove(ix);
        session.update(cx, |s, cx| s.stop(cx));
        self.save(cx);
        self.refresh_unnamed(cx);
        if self.sessions.is_empty() {
            self.selected = None;
            self.new_conversation(window, cx);
        } else {
            self.select(ix.min(self.sessions.len() - 1), window, cx);
        }
    }

    fn send_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let line = self.prompt.read(cx).value().trim().to_owned();
        if line.is_empty() {
            return;
        }
        let Some(sel) = self.selected else { return };
        if self.sessions[sel].read(cx).config.read_only {
            return;
        }
        let group = self.members(sel, cx);
        let names = self.member_names(&group, cx);
        let current = group.iter().position(|&i| i == sel).unwrap_or(0);
        match commands::parse(&line, &names, current) {
            Parsed::Send { to, text } => {
                if text.is_empty() {
                    return;
                }
                // Whoever was addressed stays the one you're talking to.
                let ix = to.map_or(sel, |m| group[m]);
                self.selected = Some(ix);
                let sent = match self.catch_up_for(ix, &group, cx) {
                    Some(context) => format!("{context}{text}"),
                    None => text.clone(),
                };
                // Refused while the agent waits for the answer to its question: keep the line.
                if !self.sessions[ix].update(cx, |s, cx| s.send_prompt_with(text, sent, cx)) {
                    return;
                }
            }
            Parsed::Add(_) if self.sessions[sel].read(cx).config.pinned => {
                self.sessions[sel].update(cx, |s, cx| {
                    s.note("This conversation stays with your assistant. Start a new conversation to bring in other agents.".into(), cx)
                });
                return;
            }
            Parsed::Add(agent) if agent.is_empty() => {
                self.adding = true;
                self.refresh_agents(cx);
            }
            Parsed::Add(agent) => self.add_member(agent, window, cx),
            Parsed::Schedule { to, prompt } => {
                let agent = names[to.unwrap_or(current)].clone();
                self.open_schedules(Some(agent), Some(prompt), window, cx);
            }
            Parsed::Unknown(name) => {
                // Keep the line so it can be fixed.
                self.sessions[sel].update(cx, |s, cx| {
                    s.note(format!("No agent in this conversation has /{name}. Type / to see the commands."), cx)
                });
                return;
            }
        }
        self.prompt.update(cx, |i, cx| i.set_value("", window, cx));
    }

    fn on_new(&mut self, _: &NewSession, window: &mut Window, cx: &mut Context<Self>) {
        self.new_conversation(window, cx);
    }

    /// Start a conversation with the default agent on the kagent controller used last: no form,
    /// no agent or runtime to pick. The form is only for the first run, before a controller is known.
    fn new_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let f = &self.form;
        let text = |e: &Entity<InputState>, cx: &App| e.read(cx).value().trim().to_owned();
        let Some(config) = quick_config(
            &text(&f.kagent_url, cx),
            store::default_agent(store::load_settings().claude_code_mode),
            &text(&f.cwd, cx),
            &text(&f.model, cx),
            f.mode,
        ) else {
            self.open_composer(window, cx);
            return;
        };
        let session = self.add_session(config, cx);
        session.update(cx, |s, cx| s.start(cx));
        self.save(cx);
        self.select(self.sessions.len() - 1, window, cx);
    }

    fn on_next(&mut self, _: &NextSession, window: &mut Window, cx: &mut Context<Self>) {
        let leads = self.leads(cx);
        if !leads.is_empty() {
            let pos = self.selected.and_then(|sel| {
                let group = self.members(sel, cx);
                leads.iter().position(|l| group.contains(l))
            });
            let ix = leads[pos.map_or(0, |p| (p + 1) % leads.len())];
            self.select(ix, window, cx);
        }
    }

    /// Jumps to the `n`th conversation in sidebar order (9 = the last); nothing if there isn't one.
    fn go_to(&mut self, n: u8, window: &mut Window, cx: &mut Context<Self>) {
        let leads = self.leads(cx);
        let Some(lead) = number_target(&leads, n) else { return };
        // Back to whichever member of that conversation you last talked to, as a click does.
        let group = self.members(lead, cx);
        let ix = self.selected.filter(|sel| group.contains(sel)).unwrap_or(lead);
        self.select(ix, window, cx);
    }

    fn on_modifiers(&mut self, e: &gpui::ModifiersChangedEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.track_modifier(&e.modifiers, cx);
    }

    fn on_key_down_hints(&mut self, e: &gpui::KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        // A key event whose modifiers say it isn't held means the release was missed.
        if self.modifier_since.is_some() {
            self.track_modifier(&e.keystroke.modifiers, cx);
        }
    }

    fn track_modifier(&mut self, m: &gpui::Modifiers, cx: &mut Context<Self>) {
        let held = modifier_held(m.platform, m.control, m.alt, cfg!(target_os = "macos"));
        match (held, self.modifier_since) {
            (true, None) => {
                self.modifier_since = Some(std::time::Instant::now());
                // Ctrl is only a hint after a pause; come back to draw them then.
                if !cfg!(target_os = "macos") {
                    self._hint_task = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(Duration::from_millis(HINT_DELAY_MS as u64)).await;
                        this.update(cx, |_, cx| cx.notify()).ok();
                    }));
                }
            }
            (false, Some(_)) => self.clear_modifier(),
            _ => return,
        }
        cx.notify();
    }

    fn clear_modifier(&mut self) {
        self.modifier_since = None;
        self._hint_task = None;
    }

    fn on_prev(&mut self, _: &PrevSession, window: &mut Window, cx: &mut Context<Self>) {
        let leads = self.leads(cx);
        if !leads.is_empty() {
            let n = leads.len();
            let pos = self.selected.and_then(|sel| {
                let group = self.members(sel, cx);
                leads.iter().position(|l| group.contains(l))
            });
            let ix = leads[pos.map_or(0, |p| (p + n - 1) % n)];
            self.select(ix, window, cx);
        }
    }

    fn on_go_1(&mut self, _: &GoTo1, w: &mut Window, cx: &mut Context<Self>) { self.go_to(1, w, cx) }
    fn on_go_2(&mut self, _: &GoTo2, w: &mut Window, cx: &mut Context<Self>) { self.go_to(2, w, cx) }
    fn on_go_3(&mut self, _: &GoTo3, w: &mut Window, cx: &mut Context<Self>) { self.go_to(3, w, cx) }
    fn on_go_4(&mut self, _: &GoTo4, w: &mut Window, cx: &mut Context<Self>) { self.go_to(4, w, cx) }
    fn on_go_5(&mut self, _: &GoTo5, w: &mut Window, cx: &mut Context<Self>) { self.go_to(5, w, cx) }
    fn on_go_6(&mut self, _: &GoTo6, w: &mut Window, cx: &mut Context<Self>) { self.go_to(6, w, cx) }
    fn on_go_7(&mut self, _: &GoTo7, w: &mut Window, cx: &mut Context<Self>) { self.go_to(7, w, cx) }
    fn on_go_8(&mut self, _: &GoTo8, w: &mut Window, cx: &mut Context<Self>) { self.go_to(8, w, cx) }
    fn on_go_last(&mut self, _: &GoToLast, w: &mut Window, cx: &mut Context<Self>) { self.go_to(9, w, cx) }

    fn on_shortcuts(&mut self, _: &ShowShortcuts, _: &mut Window, cx: &mut Context<Self>) {
        self.shortcuts_open = !self.shortcuts_open;
        cx.notify();
    }

    fn on_interrupt(&mut self, _: &InterruptSession, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = self.current().cloned() {
            s.update(cx, |s, cx| s.interrupt(cx));
        }
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Primary,
    Ghost,
    Danger,
}

pub(crate) fn button(id: impl Into<ElementId>, label: impl Into<SharedString>, kind: Kind) -> Stateful<gpui::Div> {
    let (bg, hover, fg) = match kind {
        Kind::Primary => (theme::accent(), theme::accent_hover(), theme::on_accent()),
        Kind::Ghost => (theme::panel_bg(), theme::hover_bg(), theme::text()),
        Kind::Danger => (theme::panel_bg(), theme::hover_bg(), theme::red()),
    };
    div()
        .id(id.into())
        .px_3()
        .py_1()
        .rounded_md()
        .text_sm()
        .cursor_pointer()
        .bg(bg)
        .text_color(fg)
        .border_1()
        .border_color(theme::border())
        .hover(move |s| s.bg(hover))
        .child(label.into())
}

pub fn chip(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool) -> Stateful<gpui::Div> {
    div()
        .id(id.into())
        .px_3()
        .py_1()
        .rounded_md()
        .text_sm()
        .cursor_pointer()
        .border_1()
        .border_color(if active { theme::accent() } else { theme::border() })
        .bg(if active { theme::with_alpha(theme::accent(), 0.15) } else { theme::panel_bg().into() })
        .text_color(if active { theme::accent() } else { theme::text_muted() })
        .hover(|s| s.bg(theme::hover_bg()))
        .child(label.into())
}

fn status_color(status: Status) -> Rgba {
    match status {
        Status::Stopped => theme::text_faint(),
        Status::Idle => theme::green(),
        Status::Working => theme::blue(),
        Status::NeedsInput | Status::Asked => theme::yellow(),
        Status::Error => theme::red(),
    }
}

/// Which status a conversation shows: the one that most needs you.
fn status_rank(status: Status) -> u8 {
    match status {
        Status::NeedsInput | Status::Asked => 4,
        Status::Error => 3,
        Status::Working => 2,
        Status::Idle => 1,
        Status::Stopped => 0,
    }
}

fn dot(color: Rgba) -> gpui::Div {
    div().size(px(8.)).rounded_full().bg(color).flex_none()
}

fn ago(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        _ => format!("{}h", s / 3600),
    }
}

fn field(label: &'static str, input: &Entity<InputState>) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_xs().text_color(theme::text_muted()).child(label))
        .child(Input::new(input))
}

impl Fleet {
    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.sidebar_rows(cx);
        let mut waiting = 0;
        let count = rows.len();
        let show_hints = hints_visible(self.modifier_since.map(|t| t.elapsed().as_millis()), cfg!(target_os = "macos"));
        let pinned = self.pinned_ix(cx);
        let pinned_rows = rows.iter().take_while(|r| Some(r.0) == pinned).count();
        let starred_rows = rows.iter().skip(pinned_rows).take_while(|r| r.2).count();
        let cards_waiting = self.cards_waiting();
        // One row per conversation: its name, and a dot only for a status that matters (the one
        // that most needs you), and a star (shown on hover, filled when starred). Nothing about
        // agents, backends or money.
        let mut cards: Vec<AnyElement> = rows
            .into_iter()
            .enumerate()
            .map(|(pos, (ix, star_ctx, starred))| {
                let can_star = star_ctx.is_some();
                let row_group = SharedString::from(format!("session-row-{ix}"));
                let group = self.members(ix, cx);
                let s = self.sessions[ix].read(cx);
                let all: Vec<&Session> = group.iter().map(|&i| self.sessions[i].read(cx)).collect();
                let selected = !self.composing && !self.scheduling && !self.eventing && self.selected.is_some_and(|sel| group.contains(&sel));
                // The pinned conversation's row counts the cards waiting in it.
                let waiting_cards = (Some(ix) == pinned && cards_waiting > 0).then_some(cards_waiting);
                let status = all.iter().map(|m| m.status).max_by_key(|st| status_rank(*st)).unwrap_or(s.status);
                if matches!(status, Status::NeedsInput | Status::Asked) {
                    waiting += 1;
                }
                let unread = all.iter().any(|m| m.unread);
                // Back to whichever agent you last talked to there.
                let target = self.selected.filter(|sel| group.contains(sel)).unwrap_or(ix);
                div()
                    .id(("session", ix))
                    .group(row_group.clone())
                    .min_w(px(0.))
                    .overflow_hidden()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if selected { theme::selected_bg() } else { theme::sidebar_bg() })
                    .hover(|st| st.bg(theme::hover_bg()))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.select(target, window, cx)))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_sm()
                            .font_weight(if unread && !selected { FontWeight::BOLD } else { FontWeight::MEDIUM })
                            .child(s.config.name.clone()),
                    )
                    .children(row_status(status).map(|st| dot(status_color(st))))
                    .children(waiting_cards.map(|n| {
                        div().flex_none().px_2().rounded_md().text_xs().bg(theme::with_alpha(theme::accent(), 0.15)).text_color(theme::accent()).child(n.to_string())
                    }))
                    .when(can_star, |d| {
                        d.child(
                            div()
                                .id(("star", ix))
                                .flex_none()
                                .text_xs()
                                .cursor_pointer()
                                .text_color(if starred { theme::yellow() } else { theme::text_faint() })
                                .hover(|st| st.text_color(theme::yellow()))
                                .when(!starred, |d| d.invisible().group_hover(row_group.clone(), |st| st.visible()))
                                .child(if starred { "★" } else { "☆" })
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_star(ix, cx);
                                })),
                        )
                    })
                    .children(row_hint(pos, count).filter(|_| show_hints).map(|n| {
                        div().flex_none().text_xs().text_color(theme::text_faint()).child(shortcut_label(&n.to_string()))
                    }))
                    .into_any_element()
            })
            .collect();
        // Starred conversations sit in their own section at the top.
        // (The pinned conversation stays above both.)
        if starred_rows > 0 {
            let label = |text: &'static str| {
                div().px_3().pt_1().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(theme::text_faint()).child(text)
            };
            let mut starred = cards.split_off(pinned_rows);
            let rest = starred.split_off(starred_rows);
            let any_rest = !rest.is_empty();
            cards.push(label("Starred").when(pinned_rows > 0, |d| d.pt_2()).into_any_element());
            cards.extend(starred);
            if any_rest {
                cards.push(label("Conversations").pt_2().into_any_element());
            }
            cards.extend(rest);
        }
        let star_note = self.stars.note.as_ref().filter(|(_, at)| at.elapsed() < STAR_NOTE_FOR).map(|(n, _)| n.clone());

        div()
            .w(px(280.))
            .flex_none()
            .overflow_hidden()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme::sidebar_bg())
            .border_r_1()
            .border_color(theme::border())
            .child(
                div()
                    .px_4()
                    .pt_4()
                    .pb_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_lg().font_weight(FontWeight::BOLD).child("Botabot")),
            )
            .children(needs_you_line(waiting).map(|line| {
                div().px_4().pb_3().text_xs().text_color(theme::yellow()).child(line)
            }))
            .when(waiting == 0, |d| d.child(div().pb_1()))
            .children(star_note.map(|note| div().px_4().pb_2().text_xs().text_color(theme::text_muted()).child(note)))
            .child(
                div()
                    .id("session-list")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .px_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(cards),
            )
            .children(self.render_name_these(cx).map(|row| div().px_2().pt_1().child(row)))
            .child(
                div().px_2().pt_2().border_t_1().border_color(theme::border()).child(
                    div()
                        .id("new-conversation")
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .cursor_pointer()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .hover(|st| st.bg(theme::hover_bg()))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child("+ New conversation")
                        .child(div().text_xs().text_color(theme::text_faint()).child(shortcut_label("N")))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.new_conversation(window, cx))),
                ),
            )
            .child(
                div().px_2().pb_2().child(
                    div()
                        .id("schedules")
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .cursor_pointer()
                        .text_sm()
                        .bg(if self.scheduling { theme::selected_bg() } else { theme::sidebar_bg() })
                        .hover(|st| st.bg(theme::hover_bg()))
                        .child("Schedules")
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.open_schedules(None, None, window, cx))),
                ),
            )
            .when(self.events.available, |d| {
                d.child(
                    div().px_2().pb_2().child(
                        div()
                            .id("events")
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .cursor_pointer()
                            .text_sm()
                            .bg(if self.eventing { theme::selected_bg() } else { theme::sidebar_bg() })
                            .hover(|st| st.bg(theme::hover_bg()))
                            .child("Events")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.open_events(window, cx))),
                    ),
                )
            })
            // Sign-in sits at the very bottom. Settings (⌘,) and shortcuts (⌘/) are in the app menu.
            .when(self.auth_configured, |d| d.child(self.render_account(cx)))
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let f = &self.form;
        let backends = BackendKind::ALL.iter().enumerate().map(|(i, &b)| {
            chip(("backend", i), b.label(), f.backend == b)
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.form.backend = b;
                    if b == BackendKind::Kagent {
                        this.refresh_agents(cx);
                    }
                    window.focus(&this.form.name.focus_handle(cx), cx);
                    cx.notify();
                }))
        });
        let modes = PermissionMode::ALL.iter().enumerate().map(|(i, &m)| {
            chip(("mode", i), m.label(), f.mode == m).on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.form.mode = m;
                window.focus(&this.form.first_prompt.focus_handle(cx), cx);
                cx.notify();
            }))
        });
        let is_kagent = f.backend == BackendKind::Kagent;
        let hint = match f.backend {
            BackendKind::ClaudeCli => "Spawns `claude -p` with the stream-json protocol. Permission prompts come back here.",
            BackendKind::AgentSdk => "Runs sidecar/sdk-bridge.mjs with @anthropic-ai/claude-agent-sdk (needs Node + `npm install` in sidecar/).",
            BackendKind::Kagent => "Talks A2A to a kagent Agent. Port-forward first: kubectl -n kagent port-forward svc/kagent-controller 8083",
        };

        div()
            .id("composer")
            .flex_1()
            .h_full()
            .overflow_y_scroll()
            .flex()
            .justify_center()
            .items_start()
            .pt(px(48.))
            .child(
                div()
                    .w(px(560.))
                    .flex()
                    .flex_col()
                    .gap_4()
                    .p_6()
                    .rounded_lg()
                    .bg(theme::panel_bg())
                    .border_1()
                    .border_color(theme::border())
                    .child(div().text_xl().font_weight(FontWeight::BOLD).child("New session"))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().text_color(theme::text_muted()).child("Backend"))
                            .child(div().flex().gap_2().children(backends))
                            .child(div().text_xs().text_color(theme::text_faint()).child(hint)),
                    )
                    .child(field("Name", &f.name))
                    .when(!is_kagent, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(div().text_xs().text_color(theme::text_muted()).child("Working directory"))
                                .child(
                                    div()
                                        .flex()
                                        .gap_2()
                                        .items_center()
                                        .child(div().flex_1().min_w(px(0.)).child(f.cwd.clone()))
                                        .child(
                                            button("browse", "Browse…", Kind::Ghost)
                                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.browse_cwd(window, cx))),
                                        ),
                                ),
                        )
                            .child(field("Model", &f.model))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_xs().text_color(theme::text_muted()).child("Permissions"))
                                    .child(div().flex().gap_2().children(modes)),
                            )
                    })
                    .when(is_kagent, |d| {
                        d.child(field("kagent controller URL", &f.kagent_url))
                            .child(self.render_agent_picker(cx))
                            .child(self.render_kagent_past(cx))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_xs().text_color(theme::text_muted()).child("First prompt"))
                            .child(Textarea::new(&f.first_prompt)),
                    )
                    .when(!is_kagent, |d| d.child(self.render_past(cx)))
                    .when_some(f.error.clone(), |d, e| d.child(div().text_sm().text_color(theme::red()).child(e)))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .when(!self.sessions.is_empty(), |d| {
                                d.child(button("cancel", "Cancel", Kind::Ghost).on_click(cx.listener(
                                    |this, _: &ClickEvent, window, cx| {
                                        let ix = this.selected.unwrap_or(0);
                                        this.select(ix, window, cx)
                                    },
                                )))
                            })
                            .child(
                                button("create", "Start session", Kind::Primary)
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.create_session(window, cx))),
                            ),
                    ),
            )
    }

    fn render_agent_picker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let f = &self.form;
        let label = |t: String| div().text_xs().text_color(theme::text_muted()).child(t);
        let note = |t: String| div().text_xs().text_color(theme::text_faint()).child(t);
        let col = div().flex().flex_col().gap_1();
        match &f.agents {
            AgentList::Loading => col.child(label("Agents".into())).child(note("Asking kagent for its agents…".into())),
            AgentList::Failed(e) => col
                .child(field("Agent (namespace/name)", &f.kagent_agent))
                .child(note(format!("Couldn't list agents: {e}"))),
            AgentList::Loaded(agents) if agents.is_empty() => {
                col.child(label("Agents".into())).child(note("This kagent has no agents yet.".into()))
            }
            AgentList::Loaded(agents) => {
                let chips = agents.iter().enumerate().map(|(i, agent)| {
                    let on = f.picked.contains(agent);
                    let agent = agent.clone();
                    chip(("agent", i), crate::agents::human_agent(&agent), on).on_click(cx.listener(
                        move |this, _: &ClickEvent, _, cx| {
                            let picked = &mut this.form.picked;
                            match picked.iter().position(|p| *p == agent) {
                                Some(ix) => {
                                    picked.remove(ix);
                                }
                                None => picked.push(agent.clone()),
                            }
                            this.form.error = None;
                            this.refresh_kagent_past(cx);
                            cx.notify();
                        },
                    ))
                });
                let n = f.picked.len();
                col.child(label("Agents".into()))
                    .child(div().flex().flex_wrap().gap_2().children(chips))
                    .child(note(match n {
                        0 => "Pick one or more; each gets its own session.".into(),
                        1 => "1 agent picked.".into(),
                        n => format!("{n} agents picked: Start opens a session for each."),
                    }))
            }
        }
    }

    fn render_past(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let in_fleet: Vec<String> =
            self.sessions.iter().filter_map(|s| s.read(cx).config.resume.clone()).collect();
        let header = if self.past_loading {
            "Previous sessions in this folder · scanning…".to_owned()
        } else if self.past.is_empty() {
            "No previous Claude Code sessions in this folder".to_owned()
        } else {
            format!("Previous sessions in this folder ({})", self.past.len())
        };
        let rows = self.past.iter().take(8).enumerate().map(|(ix, p)| {
            let age = p.modified.elapsed().unwrap_or_default();
            let already = in_fleet.contains(&p.id);
            let meta = [
                Some(format!("{} ago", ago(age))),
                Some(format!("{} msgs", p.messages)),
                p.git_branch.clone(),
                Some(truncate(&p.id, 8)),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
            div()
                .id(("past", ix))
                .px_3()
                .py_2()
                .rounded_md()
                .cursor_pointer()
                .bg(theme::input_bg())
                .hover(|s| s.bg(theme::hover_bg()))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.resume_past(ix, window, cx)))
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .child(div().text_sm().truncate().child(p.title.clone()))
                        .when_some(p.last_prompt.clone().filter(|lp| *lp != p.title), |d, lp| {
                            d.child(div().text_xs().text_color(theme::text_muted()).truncate().child(lp))
                        })
                        .child(div().text_xs().text_color(theme::text_faint()).child(meta)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if already { theme::text_muted() } else { theme::accent() })
                        .child(if already { "Open" } else { "Resume →" }),
                )
        });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().text_color(theme::text_muted()).child(header))
            .children(rows)
            .when(self.past.len() > 8, |d| {
                d.child(div().text_xs().text_color(theme::text_faint()).child(format!("…and {} older", self.past.len() - 8)))
            })
    }

    fn render_kagent_past(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let note = |t: String| div().text_xs().text_color(theme::text_faint()).child(t);
        let header = |t: String| div().text_xs().text_color(theme::text_muted()).child(t);
        let col = div().flex().flex_col().gap_1();
        let list = match &self.kagent_past {
            KagentPast::Idle => return col,
            KagentPast::Loading => return col.child(header("Your earlier sessions · loading…".into())),
            KagentPast::Failed(e) => return col.child(note(format!("Couldn't list earlier sessions: {e}"))),
            KagentPast::Loaded(list) if list.is_empty() => {
                return col.child(note("No earlier sessions of yours with this agent.".into()));
            }
            KagentPast::Loaded(list) => list,
        };
        let in_fleet: Vec<String> =
            self.sessions.iter().filter_map(|s| s.read(cx).config.resume.clone()).collect();
        let rows = list.iter().take(8).enumerate().map(|(ix, p)| {
            let already = in_fleet.contains(&p.id);
            let age = p.updated.elapsed().unwrap_or_default();
            let meta = [
                Some(format!("{} ago", ago(age))),
                (p.turns > 0).then(|| format!("{} turns", p.turns)),
                Some(truncate(&p.id, 8)),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
            div()
                .id(("kagent-past", ix))
                .px_3()
                .py_2()
                .rounded_md()
                .cursor_pointer()
                .bg(theme::input_bg())
                .hover(|s| s.bg(theme::hover_bg()))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.resume_kagent(ix, window, cx)))
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .child(div().text_sm().truncate().child(p.title.clone()))
                        .when_some(p.last_prompt.clone(), |d, lp| {
                            d.child(div().text_xs().text_color(theme::text_muted()).truncate().child(lp))
                        })
                        .child(div().text_xs().text_color(theme::text_faint()).child(meta)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if already { theme::text_muted() } else { theme::accent() })
                        .child(if already { "Open" } else { "Resume →" }),
                )
        });
        col.child(header(format!("Your earlier sessions ({})", list.len()))).children(rows)
    }

    /// Opens another agent's conversation read-only (a step's "Open Forge's work"): its
    /// transcript, loaded with the person's own sign-in, so kagent shows it only if it's theirs.
    /// Jumps to it if it's already open.
    pub(crate) fn open_child(&mut self, agent: String, context: String, kagent_url: String, title: &str, window: &mut Window, cx: &mut Context<Self>) {
        // The same conversation of the same agent; a context id alone could be another agent's.
        if let Some(existing) = self.sessions.iter().position(|s| {
            let c = &s.read(cx).config;
            c.resume.as_deref() == Some(context.as_str()) && c.kagent_agent == agent && c.backend == BackendKind::Kagent
        }) {
            self.select(existing, window, cx);
            return;
        }
        let config = SessionConfig {
            name: truncate(title, 40),
            backend: BackendKind::Kagent,
            resume: Some(context),
            kagent_url,
            kagent_agent: agent,
            read_only: true,
            ..Default::default()
        };
        self.add_session(config, cx);
        self.save(cx);
        self.select(self.sessions.len() - 1, window, cx);
    }

    fn render_session(&self, session: &Entity<Session>, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The conversation's agents, each its own session; one transcript, merged by time.
        let group: Vec<usize> = self.selected.map(|sel| self.members(sel, cx)).unwrap_or_default();
        let names = self.member_names(&group, cx);
        let shorts: Vec<String> = names.iter().map(|n| crate::agents::human_agent(n)).collect();
        let several = group.len() > 1;

        // Entries first: rendering them needs `cx`, which the reads below then borrow.
        let fleet = cx.entity().downgrade();
        let mut timed: Vec<(SystemTime, usize, usize, bool, AnyElement)> = Vec::new();
        for (m, &i) in group.iter().enumerate() {
            let member = self.sessions[i].clone();
            let sid = member.entity_id().as_u64();
            member.update(cx, |s, cx| {
                // The session is being updated here: entries get what they need of it by value
                // (reading it again would panic).
                let me = EntrySession {
                    entity: cx.entity(),
                    status: s.status,
                    kagent_url: s.config.kagent_url.clone(),
                    read_only: s.config.read_only,
                    forge: crate::agents::is_forge(&s.config.kagent_agent),
                };
                for (ix, e) in s.transcript.iter().enumerate() {
                    let at = s.times.get(ix).copied().unwrap_or(SystemTime::UNIX_EPOCH);
                    timed.push((at, m, ix, matches!(e, Entry::User(_)), render_entry(sid, ix, e, &me, &fleet, window, cx)));
                }
            });
        }
        if several {
            timed.sort_by_key(|(at, m, ix, ..)| (*at, *m, *ix));
        }
        // The pinned conversation: its ember's cards and the mail answers shown in it; any other
        // kagent conversation: the mail answers shown in it. Drawn here between its messages by
        // time (never put in its transcript, so never sent to its model).
        let one = self.selected.filter(|_| !several);
        let mut inline: Vec<Option<AnyElement>> = Vec::new();
        let mut slots: Vec<embers_view::Slot> = (0..timed.len()).map(embers_view::Slot::Entry).collect();
        if let Some(ix) = one {
            let items = if self.pinned_ix(cx) == Some(ix) { self.pinned_inline(ix, cx) } else { self.shown_inline(ix, cx) };
            let (times, elements): (Vec<SystemTime>, Vec<AnyElement>) = items.into_iter().unzip();
            let entry_times: Vec<SystemTime> = timed.iter().map(|t| t.0).collect();
            slots = embers_view::merge_by_time(&entry_times, &times);
            inline = elements.into_iter().map(Some).collect();
        }
        let mut timed: Vec<Option<_>> = timed.into_iter().map(Some).collect();
        let mut entries: Vec<AnyElement> = Vec::with_capacity(slots.len());
        let mut last = None;
        for slot in slots {
            let (m, user, element) = match slot {
                embers_view::Slot::Inline(j) => {
                    if let Some(element) = inline[j].take() {
                        entries.push(element);
                    }
                    continue;
                }
                embers_view::Slot::Entry(i) => match timed[i].take() {
                    Some((_, m, _, user, element)) => (m, user, element),
                    None => continue,
                },
            };
            // Say who's speaking whenever it changes.
            if several && last != Some((m, user)) {
                let who = if user { format!("You → {}", shorts[m]) } else { shorts[m].clone() };
                entries.push(
                    div()
                        .flex()
                        .when(user, |d| d.justify_end())
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::text_faint())
                        .child(who)
                        .into_any_element(),
                );
            }
            last = Some((m, user));
            entries.push(element);
        }
        let empty = entries.is_empty();
        let chips: Vec<(usize, String, Status)> =
            group.iter().zip(&shorts).map(|(&i, short)| (i, short.clone(), self.sessions[i].read(cx).status)).collect();
        let hints = self.hints(cx);
        let (name, ro) = (session.read(cx).config.name.clone(), session.read(cx).config.read_only);
        let is_pinned = one.is_some_and(|ix| self.pinned_ix(cx) == Some(ix));
        // The pinned conversation is named after the ember, not renamed.
        let title = self.render_title(name, ro || is_pinned, cx);
        let embers_link = if is_pinned { self.render_embers_link(cx) } else { None };
        let renaming = self.renaming;
        let s = session.read(cx);
        let kagent = s.config.backend == BackendKind::Kagent;
        let running = s.is_running();
        let read_only = s.config.read_only;
        let demo = s.config.demo;
        // Model, id and usage are in the conversation's Info, not here.
        let shown = row_status(s.status);
        let star = self.selected.filter(|&sel| self.star_ctx(sel, cx).is_some()).map(|sel| (sel, self.is_starred(sel, cx)));

        let header = div()
            .px_5()
            .py_3()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(title)
                    .children(shown.map(|st| {
                        div().flex().items_center().gap_2().child(dot(status_color(st))).child(
                            div().text_sm().text_color(status_color(st)).child(st.label()),
                        )
                    })),
            )
            .when(running, |d| {
                let a = session.clone();
                let b = session.clone();
                d.child(button("interrupt", "Interrupt", Kind::Ghost).on_click(move |_, _, cx| {
                    a.update(cx, |s, cx| s.interrupt(cx))
                }))
                .child(button("stop", "Stop", Kind::Ghost).on_click(move |_, _, cx| b.update(cx, |s, cx| s.stop(cx))))
            })
            .when(!running && !read_only, |d| {
                let a = session.clone();
                let label = if s.config.resume.is_some() { "Resume" } else { "Start" };
                d.child(button("start", label, Kind::Primary).on_click(move |_, _, cx| a.update(cx, |s, cx| s.start(cx))))
            })
            .when(read_only, |d| {
                let a = session.clone();
                d.child(button("refresh", "Refresh", Kind::Ghost).on_click(move |_, _, cx| a.update(cx, |s, cx| s.reload_history(cx))))
            })
            .child(
                button("info", "ⓘ", Kind::Ghost)
                    .when(self.info.open, |d| d.bg(theme::selected_bg()))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_info(cx))),
            )
            .when(is_pinned, |d| {
                d.child(
                    button("start-fresh", "Start fresh", Kind::Ghost)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.start_fresh(cx))),
                )
            })
            .when(!read_only && !renaming && !is_pinned, |d| {
                d.child(
                    button("rename", "Rename", Kind::Ghost)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.start_rename(window, cx))),
                )
            })
            .children(star.map(|(ix, starred)| {
                button("star", if starred { "★ Unstar" } else { "☆ Star" }, Kind::Ghost)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_star(ix, cx)))
            }))
            .when(can_remove(&s.config), |d| {
                d.child(
                    button("remove", "Remove", Kind::Danger)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.remove_current(window, cx))),
                )
            });

        let transcript = div()
            .id("transcript")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&s.scroll)
            .child(
                div()
                    .px_5()
                    .py_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(entries)
                    .when(empty, |d| {
                        d.child(div().text_color(theme::text_faint()).child("No messages yet. Say hello below."))
                    }),
            );

        let permission = s.pending.front().map(|req| {
            let allow = session.clone();
            let deny = session.clone();
            div()
                .mx_5()
                .mb_3()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(theme::yellow())
                .bg(theme::with_alpha(theme::yellow(), 0.08))
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .text_sm()
                        .child(div().text_color(theme::yellow()).font_weight(FontWeight::SEMIBOLD).child("Permission needed"))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(req.tool_name.clone()))
                        .when(s.pending.len() > 1, |d| {
                            d.child(div().text_color(theme::text_muted()).child(format!("(+{} more)", s.pending.len() - 1)))
                        }),
                )
                .when_some(req.description.clone(), |d, desc| {
                    d.child(div().text_sm().text_color(theme::text_muted()).child(desc))
                })
                .child(
                    div()
                        .font_family(theme::mono())
                        .text_xs()
                        .p_2()
                        .rounded_md()
                        .bg(theme::tool_bg())
                        .child(truncate(
                            &serde_json::to_string_pretty(&req.input).unwrap_or_else(|_| req.summary.clone()),
                            1500,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(button("allow", "Allow", Kind::Primary).on_click(move |_, _, cx| {
                            allow.update(cx, |s, cx| s.answer_permission(true, cx))
                        }))
                        .child(button("deny", "Deny", Kind::Danger).on_click(move |_, _, cx| {
                            deny.update(cx, |s, cx| s.answer_permission(false, cx))
                        })),
                )
        });

        // The agents in this conversation: pick who you're talking to, or bring in another.
        let agents_row = kagent.then(|| {
            let mut row = div()
                .px_5()
                .py_2()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .border_b_1()
                .border_color(theme::border())
                .child(div().text_xs().text_color(theme::text_muted()).child(if several { "Talking to" } else { "Agent" }));
            for (ix, short, status) in chips {
                row = row.child(
                    chip(SharedString::from(format!("member-{ix}")), short, Some(ix) == self.selected)
                        .flex()
                        .items_center()
                        .gap_2()
                        .children(row_status(status).map(|st| dot(status_color(st))))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.select(ix, window, cx))),
                );
            }
            // The pinned conversation stays with the assistant alone.
            row.when(!is_pinned, |row| {
                row.child(chip("add-agent", "+ Add agent", self.adding).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.adding = !this.adding;
                    if this.adding {
                        this.refresh_agents(cx);
                    }
                    cx.notify();
                })))
            })
        });
        let picker = (kagent && self.adding && !is_pinned).then(|| {
            let row = div()
                .px_5()
                .py_2()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .border_b_1()
                .border_color(theme::border())
                .text_sm()
                .text_color(theme::text_muted());
            match &self.form.agents {
                AgentList::Loading => row.child("Loading agents…"),
                AgentList::Failed(e) => row.child(format!("Couldn't list agents ({e}). Type /add namespace/name instead.")),
                AgentList::Loaded(list) => {
                    let others: Vec<String> = list.iter().filter(|a| !names.contains(a)).cloned().collect();
                    if others.is_empty() {
                        return row.child("Every agent is already in this conversation.");
                    }
                    row.child("Add:").children(others.into_iter().map(|a| {
                        let pick = a.clone();
                        chip(SharedString::from(format!("pick-{a}")), crate::agents::human_agent(&a), false).on_click(cx.listener(
                            move |this, _: &ClickEvent, window, cx| this.add_member(pick.clone(), window, cx),
                        ))
                    }))
                }
            }
        });
        // While a slash command is being typed: the ones that fit, click to fill one in.
        let hint_list = (!hints.is_empty()).then(|| {
            div()
                .mx_5()
                .p_1()
                .rounded_md()
                .border_1()
                .border_color(theme::border())
                .bg(theme::panel_bg())
                .flex()
                .flex_col()
                .children(hints.into_iter().enumerate().map(|(i, h)| {
                    let insert = h.insert.clone();
                    div()
                        .id(("hint", i))
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(|st| st.bg(theme::hover_bg()))
                        .flex()
                        .gap_3()
                        .items_center()
                        .child(div().flex_none().font_family(theme::mono()).child(h.usage))
                        .child(div().flex_1().min_w(px(0.)).truncate().text_color(theme::text_muted()).child(h.description))
                        .when_some(h.agent, |d, a| d.child(div().flex_none().text_xs().text_color(theme::text_faint()).child(a)))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.prompt.update(cx, |p, cx| p.set_value(insert.clone(), window, cx));
                            window.focus(&this.prompt.focus_handle(cx), cx);
                        }))
                }))
        });
        // An agent here tried to use GitHub before you linked it: offer to link, right here.
        let (resume, agent) = (s.config.resume.clone(), s.config.kagent_agent.clone());
        let last_reply = s.transcript.iter().rev().find_map(|e| match e {
            Entry::Assistant(t) => Some(t.clone()),
            _ => None,
        });
        let m365 = self.render_m365_prompt(&agent, last_reply.as_deref(), cx);
        // Steps this conversation's agents want to take that wait for your yes.
        // That includes Forge's, working for this conversation's assistant: their held calls are
        // answered here, where the person is working, not only in Forge's read-only view.
        let mut contexts: Vec<String> = group.iter().filter_map(|&i| self.sessions[i].read(cx).config.resume.clone()).filter(|r| !r.is_empty()).collect();
        let children: Vec<String> = group
            .iter()
            .flat_map(|&i| crate::session::child_contexts(&self.sessions[i].read(cx).transcript))
            .filter(|c| !contexts.contains(c))
            .collect();
        contexts.extend(children.iter().cloned());
        let confirmations = self.render_confirmations(&contexts, &children, cx);
        let github = self.render_github_prompt(resume, agent, cx);

        let composer = if read_only {
            div()
                .px_5()
                .pb_4()
                .pt_2()
                .text_sm()
                .text_color(theme::text_muted())
                .child(if demo && is_pinned {
                    "Embers demo: made-up cards and a mail answer, shown here only (BOTABOT_EMBERS_DEMO=1). It isn't saved and nothing is sent."
                } else if demo {
                    "Chart demo: made-up data, shown here only (BOTABOT_CHART_DEMO=1). It isn't saved and nothing is sent."
                } else {
                    "Read-only: this is the work another agent did for your assistant. To change anything, ask your assistant."
                })
        } else {
            div()
                .px_5()
                .pb_4()
                .pt_2()
                .flex()
                .gap_2()
                .items_center()
                .child(div().flex_1().child(Textarea::new(&self.prompt)))
                .child(button("send", "Send", Kind::Primary).on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.send_prompt(window, cx))))
        };

        div()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .flex()
            .flex_col()
            .child(header)
            .children(agents_row)
            .children(picker)
            .child(transcript)
            .children(permission)
            .children(hint_list)
            .children(confirmations)
            .children(github)
            .children(m365)
            .children(embers_link)
            .child(composer)
    }
}

/// The sidebar's order of its rows: the pinned conversation first, then the starred ones, then the
/// rest, each in the fleet's order.
fn row_order(pinned: &[bool], starred: &[bool]) -> Vec<usize> {
    let rest: Vec<usize> = (0..pinned.len()).filter(|&r| !pinned[r]).collect();
    (0..pinned.len()).filter(|&r| pinned[r]).chain(stars::starred_first(&rest, |r| starred[r])).collect()
}

/// Whether a conversation can be removed: any but the pinned one.
fn can_remove(config: &SessionConfig) -> bool {
    !config.pinned
}

/// What fleet.json keeps: every conversation but the chart demo.
fn saved_configs(configs: Vec<SessionConfig>) -> Vec<SessionConfig> {
    configs.into_iter().filter(|c| !c.demo).collect()
}

/// Most of a tool result the card shows; Claude's own transcript has the rest.
const TOOL_RESULT_LIMIT: usize = 8_000;

/// `sid` and `ix` key each entry's element state (an open tool card stays open) per session.
/// Messages are selectable text views: one selection can run across the whole transcript.
/// What rendering an entry needs of its session, read before the session is leased for the
/// render: `entity` is only for click handlers (they run later), never read while rendering.
struct EntrySession {
    entity: Entity<Session>,
    status: Status,
    kagent_url: String,
    read_only: bool,
    /// A conversation with Forge itself: its own running steps get Forge's phrases.
    forge: bool,
}

/// How often Forge's progress phrases move on to the next one of the same phase.
const FORGE_PHRASE_EVERY: Duration = Duration::from_secs(3);

fn render_entry(
    sid: u64,
    ix: usize,
    entry: &Entry,
    session: &EntrySession,
    fleet: &WeakEntity<Fleet>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let id = SharedString::from(format!("entry-{sid}-{ix}"));
    let text_view = |key: &str, text: &str| {
        TextView::markdown(SharedString::from(format!("{id}-{key}")), text.to_owned()).selectable(true)
    };
    match entry {
        Entry::User(text) => div()
            .group(id.clone())
            .w_full()
            .flex()
            .flex_col()
            .items_end()
            .gap_1()
            .child(
                div()
                    .max_w(relative_w())
                    .min_w(px(0.))
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .bg(theme::user_bubble())
                    .child(text_view("text", text)),
            )
            .child(hover_copy(&id, text.clone().into()))
            .into_any_element(),
        Entry::Assistant(text) => div()
            .group(id.clone())
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap_1()
            .text_color(theme::text())
            .child(text_view("text", text))
            .child(hover_copy(&id, text.clone().into()))
            .into_any_element(),
        // A chart is drawn in place of its step row.
        Entry::Tool { step: crate::session::Step { chart: Some(chart), .. }, .. } => crate::chart_view::render(&id, &chart.0, window, cx),
        Entry::Tool { name, summary, result, step, .. } => {
            let live = session.status == Status::Working;
            // While it runs, a handoff to Forge, or Forge's own step in its conversation, reads as
            // Forge at work in the phase it's really in, the phrase moving on every few seconds.
            let forging = step.forge.filter(|_| result.is_none() && live && (step.child_agent.is_some() || session.forge));
            let tick = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs() / FORGE_PHRASE_EVERY.as_secs();
            let name = forging.map_or(name.as_str(), |p| crate::session::rotate(p, tick));
            // The link to Forge's own conversation, opened read-only with this session's kagent.
            let open = step.child.clone().zip(step.child_agent.clone()).map(|(context, agent)| {
                let (fleet, url, title) = (fleet.clone(), session.kagent_url.clone(), format!("{} · {summary}", crate::agents::human_agent(&agent)));
                move |window: &mut Window, cx: &mut App| {
                    let _ = fleet.update(cx, |f, cx| f.open_child(agent.clone(), context.clone(), url.clone(), &title, window, cx));
                }
            });
            tool_card(&id, name, summary, result.as_ref(), live, open, window, cx)
        }
        Entry::Question(card) => question_card(card, session, window, cx),
        Entry::Notice(text) => div()
            .text_xs()
            .text_color(theme::text_faint())
            .child(text_view("text", text))
            .into_any_element(),
        Entry::Error(text) => div()
            .px_3()
            .py_2()
            .rounded_md()
            .text_sm()
            .text_color(theme::red())
            .bg(theme::with_alpha(theme::red(), 0.08))
            .child(text_view("text", &truncate(text, 2000)))
            .into_any_element(),
        Entry::Fresh => div()
            .flex()
            .items_center()
            .gap_2()
            .py_2()
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme::text_muted())
            .child(div().h(px(1.)).flex_1().bg(theme::border()))
            .child("Started fresh")
            .child(div().h(px(1.)).flex_1().bg(theme::border()))
            .into_any_element(),
        Entry::TurnEnd { is_error, cost_usd, duration_ms } => {
            let line = turn_end_text(*is_error, *duration_ms, *cost_usd);
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_xs()
                .text_color(if *is_error { theme::red() } else { theme::text_faint() })
                .child(div().h(px(1.)).flex_1().bg(theme::border()))
                .child(line)
                .child(div().h(px(1.)).flex_1().bg(theme::border()))
                .into_any_element()
        }
    }
}

/// The agent's question, answered here: each question with its choices as buttons (several may
/// be picked when it allows), "Other…" for your own words, then Send. A tool approval has Approve
/// and Deny, with "Show full" for the exact call; one the person can't fully see (too long, or
/// with hidden characters) can only be denied. Everything on it comes from the agent, so it is
/// plain text (never markdown), already one capped line each (`hitl::parse`). Dismiss closes a card
/// whatever kagent says. Buttons name their card by its request key: history loading moves cards.
fn question_card(card: &QuestionCard, entry_session: &EntrySession, window: &mut Window, cx: &mut App) -> AnyElement {
    let session = &entry_session.entity;
    let key = card.parked.key();
    let id = SharedString::from(format!("q-{}-{key}", session.entity_id().as_u64()));
    // In a read-only conversation (Forge's work for the assistant) nothing can be answered:
    // no choice, no button; the assistant passed the question on.
    let read_only = entry_session.read_only;
    let open = card.state == CardState::Open && !read_only;
    let (title, color) = match card.state {
        CardState::Open if read_only => ("The agent asked this; your assistant passed it on to you", theme::text_muted()),
        CardState::Open => ("The agent is asking you", theme::yellow()),
        CardState::Sending => ("Sending your answer…", theme::text_muted()),
        CardState::Answered => ("You answered", theme::green()),
        CardState::Closed => ("Question closed", theme::text_faint()),
    };
    let mut body = div().flex().flex_col().gap_2();
    let mut others: Vec<Entity<InputState>> = Vec::new();
    let mut refused: Option<String> = None;
    match &card.parked.request {
        Request::Ask { questions, .. } => {
            for (q, question) in questions.iter().enumerate() {
                let picks = card.picks.get(q).cloned().unwrap_or_default();
                let other_on = card.other.get(q).copied().unwrap_or(false);
                let input = window.use_keyed_state(SharedString::from(format!("{id}-other-{q}")), cx, |window, cx| {
                    InputState::new(window, cx).placeholder("Your answer")
                });
                others.push(input.clone());
                let mut row = div().flex().flex_wrap().gap_2();
                for (c, choice) in question.choices.iter().enumerate() {
                    let picked = picks.contains(&choice.value);
                    let (s, value, k) = (session.clone(), choice.value.clone(), key.clone());
                    row = row.child(
                        chip(SharedString::from(format!("{id}-q{q}-c{c}")), choice.label.clone(), picked).when(open, |d| {
                            d.on_click(move |_, _, cx| s.update(cx, |s, cx| s.edit_card(&k, cx, |card| card.toggle(q, &value))))
                        }),
                    );
                }
                let (s, k) = (session.clone(), key.clone());
                row = row.child(
                    chip(SharedString::from(format!("{id}-q{q}-other")), "Other…", other_on)
                        .when(open, |d| d.on_click(move |_, _, cx| s.update(cx, |s, cx| s.edit_card(&k, cx, |card| card.toggle_other(q))))),
                );
                body = body
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(question.text.clone())
                            .when(question.multiple, |d| d.child(div().text_color(theme::text_faint()).child("(pick any)"))),
                    )
                    .when(open, |d| d.child(row))
                    .when(open && other_on, |d| d.child(Input::new(&input)));
            }
        }
        Request::Approve { hint, tools } => {
            refused = tools.iter().find_map(|t| t.refused.clone());
            if !hint.is_empty() {
                body = body.child(div().text_sm().child(hint.clone()));
            }
            let show = window.use_keyed_state(SharedString::from(format!("{id}-full")), cx, |_, _| false);
            let showing = *show.read(cx);
            for tool in tools {
                body = body.child(
                    div()
                        .flex()
                        .gap_2()
                        .text_sm()
                        .child(div().font_weight(FontWeight::MEDIUM).child(tool.name.clone()))
                        .child(div().flex_1().min_w(px(0.)).font_family(theme::mono()).text_xs().text_color(theme::text_muted()).child(tool.args.clone())),
                );
                if showing {
                    body = body.child(
                        div()
                            .font_family(theme::mono())
                            .text_xs()
                            .p_2()
                            .rounded_md()
                            .bg(theme::tool_bg())
                            .flex()
                            .flex_col()
                            .children(tool.full.iter().map(|l| div().child(if l.is_empty() { " ".to_owned() } else { l.clone() }))),
                    );
                }
            }
            body = body.child(
                div()
                    .id(SharedString::from(format!("{id}-show")))
                    .text_xs()
                    .cursor_pointer()
                    .text_color(theme::accent())
                    .child(if showing { "Hide full" } else { "Show full" })
                    .on_click(move |_, _, cx| show.update(cx, |v, cx| {
                        *v = !*v;
                        cx.notify();
                    })),
            );
            if let Some(why) = refused.clone().filter(|_| open) {
                body = body.child(div().text_sm().text_color(theme::red()).child(why));
            }
        }
        Request::Unsupported(why) if open && !why.is_empty() => {
            body = body.child(div().text_sm().child(format!("{why} Interrupt or Dismiss closes it.")));
        }
        Request::Unsupported(_) => {}
    }
    let answer = card.answer.clone().filter(|_| card.state != CardState::Open);
    let actions = open.then(|| {
        let mut row = div().flex().gap_2().items_center();
        match &card.parked.request {
            Request::Ask { .. } => {
                let (s, k) = (session.clone(), key.clone());
                row = row.child(button(SharedString::from(format!("{id}-send")), "Send answer", Kind::Primary).on_click(move |_, _, cx| {
                    let texts: Vec<String> = others.iter().map(|i| i.read(cx).value().to_string()).collect();
                    s.update(cx, |s, cx| s.answer_card(&k, texts, None, cx))
                }));
            }
            Request::Approve { .. } => {
                if refused.is_none() {
                    let (a, k) = (session.clone(), key.clone());
                    row = row.child(button(SharedString::from(format!("{id}-approve")), "Approve", Kind::Primary).on_click(move |_, _, cx| {
                        a.update(cx, |s, cx| s.answer_card(&k, Vec::new(), Some(true), cx))
                    }));
                }
                let (d, k) = (session.clone(), key.clone());
                row = row.child(button(SharedString::from(format!("{id}-deny")), "Deny", Kind::Danger).on_click(move |_, _, cx| {
                    d.update(cx, |s, cx| s.answer_card(&k, Vec::new(), Some(false), cx))
                }));
            }
            Request::Unsupported(_) => {}
        }
        let s = session.clone();
        let (d, k) = (session.clone(), key.clone());
        row.child(button(SharedString::from(format!("{id}-cancel")), "Interrupt", Kind::Ghost).on_click(move |_, _, cx| {
            s.update(cx, |s, cx| s.interrupt(cx))
        }))
        .child(button(SharedString::from(format!("{id}-dismiss")), "Dismiss", Kind::Ghost).on_click(move |_, _, cx| {
            d.update(cx, |s, cx| s.dismiss_card(&k, cx))
        }))
    });
    div()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(if open { theme::yellow() } else { theme::border() })
        .bg(if open { theme::with_alpha(theme::yellow(), 0.08) } else { theme::tool_bg().into() })
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(color).child(title))
        .child(body)
        .when_some(answer, |d, a| d.child(div().text_sm().text_color(theme::text_muted()).child(a)))
        .when_some(card.error.clone().filter(|_| open), |d, e| d.child(div().text_sm().text_color(theme::red()).child(e)))
        .children(actions)
        .into_any_element()
}

/// A copy button that shows while the pointer is over its message (the `group` named `id`).
fn hover_copy(id: &SharedString, text: SharedString) -> impl IntoElement {
    div()
        .invisible()
        .group_hover(id.clone(), |s| s.visible())
        .child(Clipboard::new(SharedString::from(format!("{id}-copy"))).value(text))
}

/// How long the sidebar says a star didn't save.
const STAR_NOTE_FOR: Duration = Duration::from_secs(8);

/// A tool call: status, name and summary on one line; click to show its result.
/// Three small dots in the green accent that rise and fall like an equalizer, each on its own
/// phase (a sine, 120° apart, one cycle a second), before a running step's title. Animated only
/// while the session is working (`live`); otherwise, and under reduced motion (GPUI's
/// `with_animation` then draws the first frame only), they stand still.
fn equalizer(id: &SharedString, live: bool) -> AnyElement {
    let dot = |k: usize| {
        let base = div().w(px(3.)).rounded_full().bg(theme::green());
        if !live {
            return base.h(px(4. + 2. * k as f32)).opacity(0.5).into_any_element();
        }
        base.with_animation(
            SharedString::from(format!("{id}-eq-{k}")),
            Animation::new(Duration::from_millis(1000)).repeat_synced().with_max_fps(30.),
            move |d, t| {
                let v = ((t + k as f32 / 3.) * std::f32::consts::TAU).sin() * 0.5 + 0.5;
                d.h(px(3. + 8. * v)).opacity(0.45 + 0.55 * v)
            },
        )
        .into_any_element()
    };
    div().w(px(14.)).h(px(12.)).flex().items_center().gap(px(2.)).children((0..3).map(dot)).into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn tool_card(
    id: &SharedString,
    name: &str,
    summary: &str,
    result: Option<&(bool, String)>,
    live: bool,
    open_child: Option<impl Fn(&mut Window, &mut App) + 'static>,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let open = window.use_keyed_state(SharedString::from(format!("{id}-open")), cx, |_, _| false);
    let is_open = *open.read(cx);
    let mark = match result {
        None => equalizer(id, live),
        Some((false, _)) => div().w(px(14.)).text_color(theme::green()).child("✓").into_any_element(),
        Some((true, _)) => div().w(px(14.)).text_color(theme::red()).child("✕").into_any_element(),
    };
    let body = result.map(|(_, t)| t.trim()).filter(|t| !t.is_empty()).map(|t| truncate(t, TOOL_RESULT_LIMIT));
    let has_body = body.is_some();
    div()
        .rounded_md()
        .border_1()
        .border_color(theme::border())
        .bg(theme::tool_bg())
        .text_sm()
        .child(
            div()
                .id(SharedString::from(format!("{id}-head")))
                .px_3()
                .py_1p5()
                .flex()
                .items_center()
                .gap_2()
                .when(has_body, |d| {
                    d.cursor_pointer().hover(|s| s.bg(theme::hover_bg())).on_click(move |_, _, cx| {
                        open.update(cx, |o, cx| {
                            *o = !*o;
                            cx.notify();
                        })
                    })
                })
                .child(mark)
                .child(div().font_weight(FontWeight::MEDIUM).child(name.to_owned()))
                .child(div().flex_1().min_w(px(0.)).truncate().text_color(theme::text_muted()).child(summary.to_owned()))
                .when_some(open_child, |d, open_child| {
                    d.child(
                        div()
                            .id(SharedString::from(format!("{id}-child")))
                            .flex_none()
                            .text_xs()
                            .text_color(theme::accent())
                            .cursor_pointer()
                            .hover(|s| s.underline())
                            .child("Open Forge's work")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                open_child(window, cx)
                            }),
                    )
                })
                .when(has_body, |d| d.child(div().text_xs().text_color(theme::text_faint()).child(if is_open { "▾" } else { "▸" }))),
        )
        .when_some(body.filter(|_| is_open), |d, body| {
            d.child(
                div()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(theme::border())
                    .font_family(theme::mono())
                    .text_xs()
                    .child(TextView::markdown(SharedString::from(format!("{id}-result")), format!("```\n{body}\n```")).selectable(true)),
            )
        })
        .into_any_element()
}

/// `secondary-n` as the platform shows it: ⌘N on macOS, Ctrl+N elsewhere.
fn key_label(keys: &str) -> String {
    let mac = cfg!(target_os = "macos");
    let parts: Vec<String> = keys
        .split('-')
        .map(|k| match k {
            "secondary" if mac => "⌘".into(),
            "secondary" => "Ctrl".into(),
            "alt" if mac => "⌥".into(),
            "alt" => "Alt".into(),
            "shift" if mac => "⇧".into(),
            "shift" => "Shift".into(),
            "enter" => "Enter".into(),
            "down" => "↓".into(),
            "up" => "↑".into(),
            k => k.to_uppercase(),
        })
        .collect();
    parts.join(if mac { "" } else { "+" })
}

fn relative_w() -> gpui::DefiniteLength {
    gpui::relative(0.8)
}

impl Render for Fleet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let main: AnyElement = match (self.scheduling, self.composing, self.current().cloned()) {
            _ if self.eventing => self.render_events(cx).into_any_element(),
            (true, ..) => self.render_schedules(cx).into_any_element(),
            (false, false, Some(session)) => self.render_session(&session, window, cx).into_any_element(),
            _ => self.render_composer(cx).into_any_element(),
        };
        let info = self.render_info(cx);
        div()
            .key_context("Fleet")
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::on_new))
            .on_action(cx.listener(Self::on_next))
            .on_action(cx.listener(Self::on_prev))
            .on_action(cx.listener(Self::on_interrupt))
            .on_action(cx.listener(Self::on_shortcuts))
            .on_action(cx.listener(Self::on_name_conversations))
            .on_action(cx.listener(Self::on_toggle_info))
            .on_action(cx.listener(Self::on_toggle_star))
            .on_action(cx.listener(Self::on_go_1))
            .on_action(cx.listener(Self::on_go_2))
            .on_action(cx.listener(Self::on_go_3))
            .on_action(cx.listener(Self::on_go_4))
            .on_action(cx.listener(Self::on_go_5))
            .on_action(cx.listener(Self::on_go_6))
            .on_action(cx.listener(Self::on_go_7))
            .on_action(cx.listener(Self::on_go_8))
            .on_action(cx.listener(Self::on_go_last))
            .on_modifiers_changed(cx.listener(Self::on_modifiers))
            .on_key_down(cx.listener(Self::on_key_down_hints))
            .relative()
            .size_full()
            .flex()
            .bg(theme::bg())
            .text_color(theme::text())
            .text_sm()
            .child(self.render_sidebar(cx))
            .child(main)
            .children(info)
            .when(self.shortcuts_open, |d| d.child(self.render_shortcuts(cx)))
    }
}

/// The conversation New conversation starts: the default agent on the controller used last, under a
/// placeholder name (naming replaces it). None until a kagent controller is known.
fn quick_config(kagent_url: &str, agent: &str, cwd: &str, model: &str, mode: PermissionMode) -> Option<SessionConfig> {
    let url = kagent_url.trim();
    (!url.is_empty()).then(|| SessionConfig {
        name: NEW_CONVERSATION.to_owned(),
        backend: BackendKind::Kagent,
        cwd: cwd.to_owned(),
        model: model.to_owned(),
        permission_mode: mode,
        resume: None,
        kagent_url: url.to_owned(),
        kagent_agent: agent.to_owned(),
        conversation: None,
        read_only: false,
        manual_name: false,
        auto_named: false,
        demo: false,
        pinned: false,
        earlier: Vec::new(),
        owner: None,
    })
}

/// The status a sidebar row (and the conversation header) shows: only one that matters to the
/// person (working, needs you, error). Stopped and idle say nothing.
fn row_status(st: Status) -> Option<Status> {
    matches!(st, Status::Working | Status::NeedsInput | Status::Asked | Status::Error).then_some(st)
}

/// The sidebar's one header line: how many conversations need the person, when any do.
fn needs_you_line(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some("1 needs you".into()),
        n => Some(format!("{n} need you")),
    }
}

/// The line between turns: how the turn ended and how long it took. Never a cost: the usage moves
/// to the conversation's Info.
fn turn_end_text(is_error: bool, duration_ms: Option<u64>, _cost_usd: Option<f64>) -> String {
    let ended = if is_error { "turn failed" } else { "turn complete" };
    match duration_ms {
        Some(ms) => format!("{ended} · {:.1}s", ms as f64 / 1000.0),
        None => ended.to_owned(),
    }
}

/// The placeholder name of a conversation nobody has named yet.
pub const NEW_CONVERSATION: &str = "New conversation";

/// Pause before Ctrl-held shows the number hints, so they don't flash on every Ctrl shortcut.
const HINT_DELAY_MS: u128 = 300;

/// The lead index ⌘`n` goes to: 1–8 the nth conversation, 9 the last; None when there isn't one.
fn number_target(leads: &[usize], n: u8) -> Option<usize> {
    match n {
        1..=8 => leads.get(n as usize - 1).copied(),
        9 => leads.last().copied(),
        _ => None,
    }
}

/// The number shown on sidebar row `pos` of `count`: its own 1–8, and 9 on the last row when
/// there are more than eight (⌘9 goes to the last one). Rows ⌘9 doesn't reach stay bare.
fn row_hint(pos: usize, count: usize) -> Option<u8> {
    if count > 8 {
        return match pos {
            0..=7 => Some(pos as u8 + 1),
            p if p + 1 == count => Some(9),
            _ => None,
        };
    }
    (pos < 8).then(|| pos as u8 + 1)
}

/// Whether the primary modifier counts as held. Off macOS, Ctrl+Alt is AltGr (typing @ and the
/// like on some layouts), not a shortcut.
fn modifier_held(platform: bool, control: bool, alt: bool, macos: bool) -> bool {
    if macos { platform } else { control && !alt }
}

/// Whether the hints show: on macOS as soon as ⌘ is down; elsewhere once Ctrl has been held 300 ms.
fn hints_visible(held_ms: Option<u128>, macos: bool) -> bool {
    held_ms.is_some_and(|ms| macos || ms >= HINT_DELAY_MS)
}

/// "⌘N" on macOS, "Ctrl+N" elsewhere, matching `secondary!`.
fn shortcut_label(key: &str) -> String {
    if cfg!(target_os = "macos") { format!("⌘{key}") } else { format!("Ctrl+{key}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chart_demo_is_never_saved() {
        let demo = SessionConfig { name: "Chart demo".into(), read_only: true, demo: true, ..Default::default() };
        let kept = saved_configs(vec![SessionConfig { name: "a".into(), ..Default::default() }, demo.clone()]);
        assert_eq!(kept.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["a"]);
        // And the flag itself never reaches the file.
        let json = serde_json::to_value(&demo).unwrap();
        assert!(json.get("demo").is_none(), "{json}");
    }

    #[test]
    fn pinned_conversation_sorts_first_and_cannot_be_deleted() {
        // Rows 0..4: 2 is pinned, 1 and 3 are starred. The pinned one comes first, then the starred,
        // then the rest, each in the fleet's order.
        assert_eq!(row_order(&[false, false, true, false], &[false, true, false, true]), vec![2, 1, 3, 0]);
        // Nothing else pinned: as before (starred first).
        assert_eq!(row_order(&[false, false, false], &[false, true, false]), vec![1, 0, 2]);
        // A star on the pinned conversation doesn't move it, and it never counts as starred.
        assert_eq!(row_order(&[false, true], &[true, true]), vec![1, 0]);
        let pinned = SessionConfig { pinned: true, ..Default::default() };
        assert!(!can_remove(&pinned), "the pinned conversation can't be removed");
        assert!(can_remove(&SessionConfig::default()));
        // The demo's pinned conversation is never saved either.
        let demo = SessionConfig { pinned: true, demo: true, ..Default::default() };
        assert!(saved_configs(vec![demo]).is_empty());
    }

    #[test]
    fn quick_config_starts_the_default_agent_on_the_last_controller() {
        let c = quick_config(" http://botabot-lab:8083 ", "kagent/assistant", "", "", PermissionMode::ALL[0]).unwrap();
        assert_eq!(c.backend, BackendKind::Kagent);
        assert_eq!(c.kagent_url, "http://botabot-lab:8083");
        assert_eq!(c.kagent_agent, "kagent/assistant");
        assert_eq!(c.name, NEW_CONVERSATION);
        assert!(c.conversation.is_none() && c.resume.is_none() && !c.read_only);
    }

    #[test]
    fn number_shortcut_targets() {
        let two = [4, 7];
        assert_eq!(number_target(&two, 1), Some(4));
        assert_eq!(number_target(&two, 2), Some(7));
        assert_eq!(number_target(&two, 3), None);
        assert_eq!(number_target(&two, 9), Some(7));
        for n in 1..=9 {
            assert_eq!(number_target(&[], n), None);
        }
        assert_eq!(number_target(&[5], 9), Some(5));
        assert_eq!(number_target(&[5], 0), None);
        let twelve: Vec<usize> = (10..22).collect();
        assert_eq!(number_target(&twelve, 8), Some(17));
        assert_eq!(number_target(&twelve, 9), Some(21));
    }

    #[test]
    fn number_shortcuts_follow_the_starred_order() {
        // Sessions 0..5 in today's order; 2 and 4 starred: the sidebar (and ⌘1–9) go 2, 4, 0, 1, 3.
        let starred = [false, false, true, false, true];
        let order = crate::stars::starred_first(&[0, 1, 2, 3, 4], |i| starred[i]);
        assert_eq!(order, vec![2, 4, 0, 1, 3]);
        assert_eq!(number_target(&order, 1), Some(2));
        assert_eq!(number_target(&order, 2), Some(4));
        assert_eq!(number_target(&order, 3), Some(0));
        assert_eq!(number_target(&order, 9), Some(3));
        // The hint on each row is the number that goes to it.
        for (pos, &ix) in order.iter().enumerate() {
            let n = row_hint(pos, order.len()).unwrap();
            assert_eq!(number_target(&order, n), Some(ix));
        }
    }

    #[test]
    fn hints_label_rows_the_way_the_shortcuts_go() {
        assert_eq!((0..3).map(|p| row_hint(p, 3)).collect::<Vec<_>>(), [Some(1), Some(2), Some(3)]);
        assert_eq!(row_hint(7, 8), Some(8));
        let rows: Vec<_> = (0..12).map(|p| row_hint(p, 12)).collect();
        assert_eq!(&rows[..8], &[Some(1), Some(2), Some(3), Some(4), Some(5), Some(6), Some(7), Some(8)]);
        assert_eq!(&rows[8..11], &[None, None, None]);
        assert_eq!(rows[11], Some(9));
        assert_eq!(row_hint(8, 9), Some(9));
    }

    #[test]
    fn altgr_is_not_the_primary_modifier() {
        assert!(modifier_held(false, true, false, false));
        assert!(!modifier_held(false, true, true, false));
        assert!(modifier_held(true, false, true, true));
        assert!(!modifier_held(false, true, false, true));
    }

    #[test]
    fn hints_hide_when_the_modifier_state_is_cleared() {
        // Deactivation / a key event without the modifier both end up as "not held": no hints.
        assert!(hints_visible(Some(500), false));
        assert!(!hints_visible(None, false) && !hints_visible(None, true));
    }

    #[test]
    fn hints_wait_for_ctrl_but_not_for_command() {
        assert!(!hints_visible(None, true) && !hints_visible(None, false));
        assert!(hints_visible(Some(0), true));
        assert!(!hints_visible(Some(299), false));
        assert!(hints_visible(Some(300), false));
    }

    #[test]
    fn row_status_only_when_it_matters() {
        for st in [Status::Working, Status::NeedsInput, Status::Asked, Status::Error] {
            assert_eq!(row_status(st), Some(st));
        }
        for st in [Status::Stopped, Status::Idle] {
            assert_eq!(row_status(st), None);
        }
    }

    #[test]
    fn header_counts_only_conversations_needing_you() {
        assert_eq!(needs_you_line(0), None);
        assert_eq!(needs_you_line(1).as_deref(), Some("1 needs you"));
        assert_eq!(needs_you_line(3).as_deref(), Some("3 need you"));
    }

    #[test]
    fn turn_end_never_shows_money() {
        assert_eq!(turn_end_text(false, Some(2_345), Some(0.0)), "turn complete · 2.3s");
        assert_eq!(turn_end_text(false, None, Some(1.25)), "turn complete");
        assert_eq!(turn_end_text(true, None, None), "turn failed");
    }

    #[test]
    fn quick_config_needs_a_controller() {
        assert!(quick_config("  ", "kagent/assistant", "", "", PermissionMode::ALL[0]).is_none());
    }
}
