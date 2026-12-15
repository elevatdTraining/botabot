// No console window for release builds on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod agents;
mod auth;
mod backend;
mod catchup;
mod chart_view;
mod commands;
mod fleet;
mod history;
mod info;
mod naming;
mod server;
mod session;
mod settings;
mod stars;
mod store;
mod theme;

use gpui::{App, Bounds, Menu, MenuItem, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size};

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    gpui_platform::application().with_assets(gpui_kit_assets::Assets).run(|cx: &mut App| {
        gpui_component::init(cx);
        theme::install(cx);
        fleet::bind_keys(cx);
        cx.set_menus(vec![Menu {
            name: "Botabot".into(),
            items: vec![
                MenuItem::action("Settings…", fleet::OpenSettings),
                MenuItem::action("Keyboard Shortcuts", fleet::ShowShortcuts),
                MenuItem::action("Name These for Me", fleet::NameConversations),
                MenuItem::separator(),
                MenuItem::action("Quit Botabot", fleet::Quit),
            ],
            disabled: false,
        }]);

        let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Botabot".into()),
                    ..Default::default()
                }),
                app_id: Some("dev.botabot.Botabot".into()),
                ..Default::default()
            },
            // gpui-component's Root hosts dialogs and the window-wide text selection.
            |window, cx| {
                let fleet = cx.new(|cx| fleet::Fleet::new(window, cx));
                cx.new(|cx| gpui_component::Root::new(fleet, window, cx))
            },
        )
        .detach();

        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}
