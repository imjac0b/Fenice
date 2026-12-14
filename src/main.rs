#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod client_mod;
mod installer;
mod ipa_patch;
mod manifest;
mod notify;
mod package;
mod patch;
mod platform;
mod self_update;
#[cfg(target_os = "macos")]
mod sign;
mod stable_patch;
mod tray;
mod ui;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    App, AppContext as _, Application, Bounds, Global, KeyBinding, Menu, MenuItem, TitlebarOptions,
    WindowBounds, WindowOptions, px, size,
};

use self_update::AppRelease;
use tray::{Tray, TrayAction};
use ui::{CheckForUpdates, Fenice, Install, Quit};

/// Latest available Fenice app update from GitHub Releases, shared with the UI.
#[derive(Clone, Default)]
pub struct FeniceUpdate(pub Option<AppRelease>);

impl Global for FeniceUpdate {}

#[derive(Default)]
struct NotifiedVersions {
    phoenix: Option<String>,
    fenice: Option<String>,
}

const POLL_INTERVAL: Duration = Duration::from_secs(30 * 60);

fn open_or_focus_window(cx: &mut App) {
    if let Some(window) = cx.windows().into_iter().next() {
        let _ = window.update(cx, |_, window, _| {
            window.activate_window();
        });
        cx.activate(true);
        return;
    }

    let bounds = Bounds::centered(None, size(px(460.), px(560.)), cx);
    let _ = cx.open_window(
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
    );
    cx.activate(true);
}

fn installed_phoenix_version() -> Option<String> {
    let versions = platform::recorded_versions();
    let path = platform::installed_candidates()
        .into_iter()
        .find(|path| platform::is_installed(path))?;
    versions
        .get(&path.display().to_string())
        .cloned()
        .or_else(|| platform::foreign_version(&path))
}

fn spawn_background_check(
    tray: Option<Arc<Tray>>,
    notified: Arc<Mutex<NotifiedVersions>>,
    cx: &mut App,
) {
    let arch = platform::host_arch();
    let task = cx.background_executor().spawn(async move {
        let phoenix = manifest::latest(arch).ok();
        let fenice = self_update::check().ok().flatten();
        (phoenix, fenice)
    });

    cx.spawn(async move |cx| {
        let (phoenix, fenice) = task.await;
        let _ = cx.update(|cx| {
            let mut state = notified.lock().unwrap();

            if let Some(release) = &phoenix {
                let installed = installed_phoenix_version();
                let update_available = installed.as_deref() != Some(release.version.as_str());
                if let Some(tray) = &tray {
                    if update_available {
                        tray.set_status(&format!("Phoenix update available: {}", release.version));
                    } else {
                        tray.set_status(&format!("Discord Phoenix {}", release.version));
                    }
                }
                if update_available
                    && installed.is_some()
                    && state.phoenix.as_deref() != Some(release.version.as_str())
                {
                    state.phoenix = Some(release.version.clone());
                    notify::send(
                        "Discord Phoenix Update",
                        &format!("Version {} is available. Open Fenice to update.", release.version),
                    );
                }
            }

            if let Some(app_release) = &fenice {
                if state.fenice.as_deref() != Some(app_release.version.as_str()) {
                    state.fenice = Some(app_release.version.clone());
                    notify::send(
                        "Fenice Update",
                        &format!("Fenice {} is available.", app_release.version),
                    );
                }
            }
            drop(state);

            cx.set_global(FeniceUpdate(fenice));
            cx.refresh_windows();
        });
    })
    .detach();
}

fn main() {
    Application::new().run(|cx: &mut App| {
        cx.set_global(FeniceUpdate(None));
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

        let tray = Tray::new().ok().map(Arc::new);
        if tray.is_none() {
            // Without a menu bar / tray icon, closing the last window should exit the app.
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        }

        open_or_focus_window(cx);

        let notified = Arc::new(Mutex::new(NotifiedVersions::default()));
        spawn_background_check(tray.clone(), notified.clone(), cx);

        // Periodic background update check.
        let poll_tray = tray.clone();
        let poll_notified = notified.clone();
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let _ = cx.update(|cx| {
                    spawn_background_check(poll_tray.clone(), poll_notified.clone(), cx);
                });
            }
        })
        .detach();

        // Poll menu bar / tray events.
        if let Some(tray) = tray {
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(100)).await;
                    while let Some(action) = tray.poll_action() {
                        let _ = cx.update(|cx| match action {
                            TrayAction::Open => open_or_focus_window(cx),
                            TrayAction::CheckForUpdates => {
                                spawn_background_check(Some(tray.clone()), notified.clone(), cx);
                                open_or_focus_window(cx);
                            }
                            TrayAction::Quit => cx.quit(),
                        });
                    }
                }
            })
            .detach();
        }
    });
}
