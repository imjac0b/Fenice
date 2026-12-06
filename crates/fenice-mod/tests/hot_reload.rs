//! Integration test verifying live hot-loading, setting updates, event delivery,
//! hot-unloading, and hot-reloading of real compiled Fenice plugins.

use std::fs;
use std::path::PathBuf;

use fenice_mod::host::{self, WindowCommand};
use fenice_mod::paths;
use fenice_plugin_api::{PluginEvent, SettingValue};

fn built_plugin_path(stem: &str) -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let target_debug = manifest_dir.join("../../target/debug");
    let filename = if cfg!(target_os = "macos") {
        format!("lib{stem}.dylib")
    } else if cfg!(windows) {
        format!("{stem}.dll")
    } else {
        format!("lib{stem}.so")
    };
    target_debug.join(filename)
}

#[test]
fn hot_load_unload_and_reload_real_plugins() {
    let tmp = std::env::temp_dir().join(format!("fenice-hot-reload-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join("plugins")).unwrap();
    // SAFETY: Single-threaded test setup before runtime initialization.
    unsafe { std::env::set_var("FENICE_DATA_DIR", &tmp) };

    let tweaks_src = built_plugin_path("window_tweaks");
    let logger_src = built_plugin_path("event_logger");
    assert!(
        tweaks_src.is_file() && logger_src.is_file(),
        "Build starter plugins first: expected {} and {}",
        tweaks_src.display(),
        logger_src.display()
    );

    fs::copy(&tweaks_src, paths::plugins_dir().join(tweaks_src.file_name().unwrap())).unwrap();
    fs::copy(&logger_src, paths::plugins_dir().join(logger_src.file_name().unwrap())).unwrap();

    let rt = host::runtime();
    rt.scan_and_sync(true);

    let snaps = rt.plugin_snapshots();
    assert_eq!(snaps.len(), 2, "Expected both starter plugins to be discovered");
    assert!(snaps.iter().all(|p| p.loaded), "Expected both plugins to be loaded");

    let tweaks_gen1 = snaps
        .iter()
        .find(|p| p.id == "fenice.window-tweaks")
        .unwrap()
        .generation;
    assert!(tweaks_gen1 >= 1);

    // Update a live setting on window-tweaks and verify it emits a WindowCommand.
    let _ = rt.drain_window_commands();
    rt.set_plugin_setting(
        "fenice.window-tweaks",
        "custom_title",
        SettingValue::String("My Custom Phoenix".into()),
    );
    let cmds = rt.drain_window_commands();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, WindowCommand::SetTitle(Some(t)) if t == "My Custom Phoenix")),
        "Expected SetTitle window command, got {cmds:?}"
    );

    // Trigger action button on event-logger and verify toast notification.
    while rt.pop_toast().is_some() {}
    rt.trigger_plugin_action("fenice.event-logger", "send_test_toast");
    let toast = rt.pop_toast().expect("Expected toast from event-logger action");
    assert_eq!(toast.title, "Fenice Event Logger");

    // Broadcast a settings event and verify it's logged.
    rt.broadcast_event(&PluginEvent::SettingsVisibilityChanged { open: true });
    let logs = rt.recent_logs(20);
    assert!(
        logs.iter()
            .any(|l| l.source == "fenice.event-logger" && l.message.contains("Discord Settings open -> true")),
        "Expected event-logger to log SettingsVisibilityChanged"
    );

    // Hot-unload window-tweaks and verify it restores window defaults!
    let _ = rt.drain_window_commands();
    rt.unload_plugin("fenice.window-tweaks", true).unwrap();
    let after_unload = rt.plugin_snapshots();
    let tweaks_unloaded = after_unload
        .iter()
        .find(|p| p.id == "fenice.window-tweaks")
        .unwrap();
    assert!(!tweaks_unloaded.loaded);
    let restore_cmds = rt.drain_window_commands();
    assert!(
        restore_cmds.iter().any(|c| matches!(c, WindowCommand::SetTitle(None))),
        "Expected window-tweaks to reset title on unload"
    );

    // Hot-reload window-tweaks and verify generation increments!
    rt.load_plugin("fenice.window-tweaks").unwrap();
    let after_reload = rt.plugin_snapshots();
    let tweaks_reloaded = after_reload
        .iter()
        .find(|p| p.id == "fenice.window-tweaks")
        .unwrap();
    assert!(tweaks_reloaded.loaded);
    assert!(tweaks_reloaded.generation > tweaks_gen1);

    // Full atomic reload_plugin() call.
    let gen_before = tweaks_reloaded.generation;
    rt.reload_plugin("fenice.window-tweaks").unwrap();
    let gen_after = rt
        .plugin_snapshots()
        .into_iter()
        .find(|p| p.id == "fenice.window-tweaks")
        .unwrap()
        .generation;
    assert!(gen_after > gen_before);

    let _ = fs::remove_dir_all(&tmp);
}
