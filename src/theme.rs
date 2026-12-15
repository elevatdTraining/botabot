//! The app's palettes, light and dark. Everything visual pulls from here, and gpui-component's
//! theme is laid over with the same colors, so the two never drift apart.
//!
//! The accessors (`theme::bg()` and friends) read the palette for the current mode. It lives
//! in a thread-local because GPUI renders on one thread and the free helper functions that
//! build elements have no `cx`; [`sync`] is the only writer, and it redraws every window.
use std::cell::Cell;

use gpui::{App, Global, Hsla, Rgba, Window, WindowAppearance, rgb, rgba};
use gpui_component::{Theme, ThemeMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Light,
    Dark,
}
use serde::{Deserialize, Serialize};

/// What the user picked: follow the OS, or force one mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub fn label(self) -> &'static str {
        match self {
            Appearance::System => "System",
            Appearance::Light => "Light",
            Appearance::Dark => "Dark",
        }
    }
}

struct AppearanceSetting(Appearance);
impl Global for AppearanceSetting {}

#[derive(Clone, Copy)]
struct Colors {
    bg: Rgba,
    sidebar_bg: Rgba,
    panel_bg: Rgba,
    input_bg: Rgba,
    hover_bg: Rgba,
    selected_bg: Rgba,
    border: Rgba,
    text: Rgba,
    text_muted: Rgba,
    text_faint: Rgba,
    accent: Rgba,
    accent_hover: Rgba,
    /// Text on an accent-colored fill.
    on_accent: Rgba,
    selection: Rgba,
    green: Rgba,
    yellow: Rgba,
    red: Rgba,
    blue: Rgba,
    user_bubble: Rgba,
    tool_bg: Rgba,
    /// Series colours for charts, in order: distinct hues, each readable on this mode's
    /// background.
    chart: [Rgba; 8],
}

impl Colors {
    fn dark() -> Self {
        Self {
            bg: rgb(0x16181d),
            sidebar_bg: rgb(0x1c1f26),
            panel_bg: rgb(0x21252d),
            input_bg: rgb(0x111317),
            hover_bg: rgb(0x2a2f39),
            selected_bg: rgb(0x2d3442),
            border: rgb(0x323844),
            text: rgb(0xe3e6ec),
            text_muted: rgb(0x9aa3b2),
            text_faint: rgb(0x5f6878),
            accent: rgb(0xd97757), // warm clay
            accent_hover: rgb(0xe58a6c),
            on_accent: rgb(0x16181d),
            selection: rgba(0xd9775740),
            green: rgb(0x6cc58a),
            yellow: rgb(0xe6c063),
            red: rgb(0xe5676a),
            blue: rgb(0x6ea8f0),
            user_bubble: rgb(0x2b3140),
            tool_bg: rgb(0x1a1d23),
            chart: [
                rgb(0x6ea8f0), // blue
                rgb(0xe58a6c), // clay
                rgb(0x6cc58a), // green
                rgb(0xe6c063), // yellow
                rgb(0xb59af0), // violet
                rgb(0x5cc6cf), // teal
                rgb(0xe57ba8), // pink
                rgb(0x9aa3b2), // grey
            ],
        }
    }

    /// Warm paper greys. The clay is a step darker than in
    /// dark mode so it holds up as text and under white labels.
    fn light() -> Self {
        Self {
            bg: rgb(0xfcfaf7),
            sidebar_bg: rgb(0xf4f1ed),
            panel_bg: rgb(0xffffff),
            input_bg: rgb(0xffffff),
            hover_bg: rgb(0xebe7e2),
            selected_bg: rgb(0xe4ddd5),
            border: rgb(0xdcd6cf),
            text: rgb(0x1c1a17),
            text_muted: rgb(0x5c5752),
            text_faint: rgb(0x77716b),
            accent: rgb(0xb14f2c),
            accent_hover: rgb(0x9b4425),
            on_accent: rgb(0xffffff),
            selection: rgba(0xb14f2c33),
            green: rgb(0x267b4c),
            yellow: rgb(0x9a5a10),
            red: rgb(0xb83b35),
            blue: rgb(0x2e69b2),
            user_bubble: rgb(0xf0e7de),
            tool_bg: rgb(0xf6f4f1),
            chart: [
                rgb(0x2e69b2), // blue
                rgb(0xb14f2c), // clay
                rgb(0x267b4c), // green
                rgb(0x9a5a10), // amber
                rgb(0x6b4fb0), // violet
                rgb(0x16747c), // teal
                rgb(0xa33a74), // pink
                rgb(0x5c5752), // grey
            ],
        }
    }

    fn for_mode(mode: Mode) -> Self {
        match mode {
            Mode::Light => Self::light(),
            Mode::Dark => Self::dark(),
        }
    }

    /// Lays these colors over gpui-component's theme, on the tokens its components paint with.
    fn apply(&self, t: &mut Theme) {
        let c = |x: Rgba| -> Hsla { x.into() };
        t.background = c(self.bg);
        t.foreground = c(self.text);
        t.border = c(self.border);
        t.input = c(self.border);
        t.ring = c(self.accent);
        t.caret = c(self.accent);
        t.selection = c(self.selection);
        t.muted = c(self.tool_bg);
        t.muted_foreground = c(self.text_muted);
        t.accent = c(self.hover_bg);
        t.accent_foreground = c(self.text);
        t.primary = c(self.accent);
        t.primary_hover = c(self.accent_hover);
        t.primary_active = c(self.accent_hover);
        t.primary_foreground = c(self.on_accent);
        t.secondary = c(self.panel_bg);
        t.secondary_hover = c(self.hover_bg);
        t.secondary_active = c(self.selected_bg);
        t.secondary_foreground = c(self.text);
        t.popover = c(self.panel_bg);
        t.popover_foreground = c(self.text);
        t.list_hover = c(self.hover_bg);
        t.list_active = c(self.selected_bg);
        t.link = c(self.accent);
        t.link_hover = c(self.accent_hover);
        t.sidebar = c(self.sidebar_bg);
        t.sidebar_foreground = c(self.text);
        t.sidebar_border = c(self.border);
        t.sidebar_accent = c(self.selected_bg);
        t.sidebar_accent_foreground = c(self.text);
        t.success = c(self.green);
        t.warning = c(self.yellow);
        t.danger = c(self.red);
        t.info = c(self.blue);
        t.chart_1 = c(self.chart[0]);
        t.chart_2 = c(self.chart[1]);
        t.chart_3 = c(self.chart[2]);
        t.chart_4 = c(self.chart[3]);
        t.chart_5 = c(self.chart[4]);
        t.chart_bullish = c(self.green);
        t.chart_bearish = c(self.red);
        t.chart_grid = c(self.border);
    }
}

thread_local! {
    static MODE: Cell<Option<Mode>> = const { Cell::new(None) };
    static CURRENT: Cell<Colors> = Cell::new(Colors::dark());
}

fn current() -> Colors {
    CURRENT.with(Cell::get)
}

macro_rules! accessors {
    ($($name:ident),* $(,)?) => {
        $(pub fn $name() -> Rgba { current().$name })*
    };
}

accessors!(
    bg, sidebar_bg, panel_bg, input_bg, hover_bg, selected_bg, border, text, text_muted, text_faint,
    accent, accent_hover, on_accent, green, yellow, red, blue, user_bubble, tool_bg,
);

/// Loads the saved appearance. Call once, after `gpui_component::init`; the first [`sync`]
/// sets the mode.
pub fn install(cx: &mut App) {
    cx.set_global(AppearanceSetting(crate::store::load_settings().appearance));
}

pub fn appearance(cx: &App) -> Appearance {
    cx.try_global::<AppearanceSetting>().map(|s| s.0).unwrap_or_default()
}

/// Saves `appearance` and applies it.
pub fn set_appearance(appearance: Appearance, window: &Window, cx: &mut App) {
    cx.set_global(AppearanceSetting(appearance));
    let mut settings = crate::store::load_settings();
    settings.appearance = appearance;
    crate::store::save_settings(&settings);
    sync(window, cx);
}

/// Applies the mode that the setting and `window`'s OS appearance call for, to the app and to
/// gpui-component, and redraws. Call at startup and whenever the OS appearance changes.
pub fn sync(window: &Window, cx: &mut App) {
    let mode = match appearance(cx) {
        Appearance::Light => Mode::Light,
        Appearance::Dark => Mode::Dark,
        Appearance::System => match window.appearance() {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Mode::Dark,
            WindowAppearance::Light | WindowAppearance::VibrantLight => Mode::Light,
        },
    };
    if MODE.with(Cell::get) == Some(mode) {
        return;
    }
    log::info!("appearance: {:?} -> {mode:?}", appearance(cx));
    MODE.with(|m| m.set(Some(mode)));
    CURRENT.with(|c| c.set(Colors::for_mode(mode)));
    let colors = Colors::for_mode(mode);
    Theme::change(if mode == Mode::Dark { ThemeMode::Dark } else { ThemeMode::Light }, None, cx);
    Theme::update(cx, |t| colors.apply(t));
    cx.refresh_windows();
}

/// The chart series colours for the current mode.
pub fn chart_palette() -> [Rgba; 8] {
    current().chart
}

pub fn mono() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(target_os = "windows") {
        "Consolas"
    } else {
        "DejaVu Sans Mono"
    }
}

pub fn with_alpha(c: Rgba, a: f32) -> Hsla {
    let mut h: Hsla = c.into();
    h.a = a;
    h
}
