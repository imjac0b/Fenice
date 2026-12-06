# Fenice Client Mod & Plugin Ecosystem

Fenice includes a native client mod (`libfenice_mod`) injected directly into Discord Phoenix, with a **Fenice** section inside Discord Settings and a **hot-loadable / unloadable plugin ecosystem**.

## Where Fenice Appears in Discord Phoenix

- **Inside Discord Settings**: Open Discord User Settings — a **FENICE** section (`Plugins` and `Console & Logs`) appears directly in the Settings sidebar.
- **Menu Bar & Shortcut (macOS)**: Use the **Fenice** menu in Discord's menu bar or press `⌘⇧F` (`Cmd+Shift+F`) to open Fenice Settings at any time, or `⌘⇧R` to reload all plugins.

## Hot-Loading & Unloading Plugins

Plugins live in:
- **macOS**: `~/Library/Application Support/Fenice/plugins/`
- **Linux**: `~/.local/share/Fenice/plugins/`
- **Windows**: `%LOCALAPPDATA%\Fenice\plugins\`

How hot-loading works without restarting Discord Phoenix:
1. Drop any compiled `.dylib` (macOS), `.so` (Linux), or `.dll` (Windows) plugin into the plugins folder.
2. Fenice's background file watcher detects it within ~1.5 seconds (or click **Rescan** in Discord Settings → Fenice → Plugins).
3. Each load stages the binary to a versioned cache file (`plugin_cache/<id>-gen<N>.dylib`) before `dlopen`, so macOS `dyld` always loads freshly rebuilt binaries cleanly.
4. Toggle any plugin **off** to call `on_unload` and unload it immediately, toggle it **on** to hot-load it, or click **Reload** (or leave **Auto-reload on change** enabled while iterating with `cargo build`).

## Writing a Plugin

Create a Rust `cdylib` crate depending on `fenice-plugin-api`:

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
fenice-plugin-api = { path = "path/to/Fenice/crates/fenice-plugin-api" }
```

Implement `FenicePlugin` and export it with `declare_plugin!`:

```rust
use fenice_plugin_api::{
    FenicePlugin, Host, PluginEvent, PluginManifest, SettingDef, SettingKind, SettingValue,
    declare_plugin,
};

#[derive(Default)]
struct MyPlugin;

impl FenicePlugin for MyPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "com.example.my-plugin".into(),
            name: "My Plugin".into(),
            version: "0.1.0".into(),
            author: "You".into(),
            description: "Does something cool inside Discord Phoenix.".into(),
            settings: vec![SettingDef {
                key: "enabled_feature".into(),
                label: "Enable Feature".into(),
                description: "Toggles my custom behavior.".into(),
                kind: SettingKind::Toggle { default: true },
            }],
        }
    }

    fn on_load(&mut self, host: &Host) -> Result<(), String> {
        host.toast("My Plugin", "Hot-loaded into Discord Phoenix!");
        Ok(())
    }

    fn on_unload(&mut self, host: &Host) {
        host.info_log("Cleanly unloaded.");
    }

    fn on_event(&mut self, host: &Host, event: &PluginEvent) {
        host.info_log(format!("Event: {event:?}"));
    }

    fn on_setting_changed(&mut self, host: &Host, key: &str, value: &SettingValue) {
        host.info_log(format!("{key} changed to {value:?}"));
    }
}

declare_plugin!(MyPlugin);
```

Build and copy the `.dylib` into the plugins folder:

```sh
cargo build --release
cp target/release/libmy_plugin.dylib "$HOME/Library/Application Support/Fenice/plugins/"
```

See `plugins/window-tweaks` and `plugins/event-logger` for complete working examples.
