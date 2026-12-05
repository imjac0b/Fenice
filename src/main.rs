#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod installer;
mod manifest;
mod package;
mod patch;
mod platform;
#[cfg(target_os = "macos")]
mod sign;
mod ui;

use gpui::{
    App, AppContext as _, Application, Bounds, KeyBinding, Menu, MenuItem,
    TitlebarOptions, WindowBounds, WindowOptions, px, size,
};

use ui::{CheckForUpdates, Fenice, Install, Quit};

fn main() {
    Application::new().run(|cx: &mut App| {
        cx.bind_keys([
            KeyBinding::new("secondary-r", CheckForUpdates, None),
            KeyBinding::new("enter", Install, None),
            KeyBinding::new("secondary-q", Quit, None),
        ]);
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        cx.set_menus(vec![Menu {
            name: "Fenice".into(),
            items: vec![
                MenuItem::action("Check for Updates…", CheckForUpdates),
                MenuItem::separator(),
                MenuItem::action("Quit Fenice", Quit),
            ],
        }]);
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(440.), px(470.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Fenice".into()),
                    ..Default::default()
                }),
                is_resizable: false,
                is_minimizable: true,
                app_id: Some("fenice".into()),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| Fenice::new(window, cx)),
        )
        .expect("Could not open the Fenice window.");
        cx.activate(true);
    });
}
