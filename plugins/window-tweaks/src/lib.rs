use fenice_plugin_api::{
    FenicePlugin, Host, PluginManifest, SettingDef, SettingKind, SettingValue, declare_plugin,
};

#[derive(Default)]
struct WindowTweaks;

impl WindowTweaks {
    fn apply_all(&self, host: &Host) {
        let always_on_top = host.get_bool("always_on_top", false);
        let opacity = host.get_f64("opacity", 1.0);
        let custom_title = host.get_string("custom_title", "");

        host.set_window_always_on_top(always_on_top);
        host.set_window_opacity(opacity);
        if custom_title.trim().is_empty() {
            host.reset_window_title();
        } else {
            host.set_window_title(custom_title);
        }
    }
}

impl FenicePlugin for WindowTweaks {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "fenice.window-tweaks".into(),
            name: "Window Tweaks".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            author: "Fenice".into(),
            description: "Adds Always-on-Top, window opacity, and a custom window title to Discord Phoenix.".into(),
            settings: vec![
                SettingDef {
                    key: "always_on_top".into(),
                    label: "Always on Top".into(),
                    description: "Keep the Discord Phoenix window floating above other windows.".into(),
                    kind: SettingKind::Toggle { default: false },
                },
                SettingDef {
                    key: "opacity".into(),
                    label: "Window Opacity".into(),
                    description: "Adjust window transparency (0.40 – 1.00).".into(),
                    kind: SettingKind::Slider {
                        min: 0.4,
                        max: 1.0,
                        step: 0.05,
                        default: 1.0,
                        unit: "".into(),
                    },
                },
                SettingDef {
                    key: "custom_title".into(),
                    label: "Custom Window Title".into(),
                    description: "Leave blank to use Discord Phoenix's default title.".into(),
                    kind: SettingKind::Text {
                        default: String::new(),
                        placeholder: "Discord Phoenix (Fenice)".into(),
                    },
                },
                SettingDef {
                    key: "reset_defaults".into(),
                    label: "Reset Window".into(),
                    description: "Restore default title, opacity, and window level.".into(),
                    kind: SettingKind::Button {
                        button_label: "Reset All".into(),
                    },
                },
            ],
        }
    }

    fn on_load(&mut self, host: &Host) -> Result<(), String> {
        self.apply_all(host);
        host.info_log("Window Tweaks applied");
        Ok(())
    }

    fn on_unload(&mut self, host: &Host) {
        // Cleanly restore Discord Phoenix's window state when hot-unloaded.
        host.set_window_always_on_top(false);
        host.set_window_opacity(1.0);
        host.reset_window_title();
        host.info_log("Window Tweaks restored defaults on unload");
    }

    fn on_setting_changed(&mut self, host: &Host, key: &str, value: &SettingValue) {
        match (key, value) {
            ("always_on_top", SettingValue::Bool(enabled)) => {
                host.set_window_always_on_top(*enabled);
                host.info_log(format!("Always on top = {enabled}"));
            }
            ("opacity", SettingValue::Number(alpha)) => {
                host.set_window_opacity(*alpha);
                host.info_log(format!("Window opacity = {alpha:.2}"));
            }
            ("custom_title", SettingValue::String(title)) => {
                if title.trim().is_empty() {
                    host.reset_window_title();
                } else {
                    host.set_window_title(title);
                }
                host.info_log(format!("Window title updated to `{title}`"));
            }
            _ => {}
        }
    }

    fn on_action(&mut self, host: &Host, action_id: &str) {
        if action_id == "reset_defaults" {
            host.set_setting("always_on_top", &SettingValue::Bool(false));
            host.set_setting("opacity", &SettingValue::Number(1.0));
            host.set_setting("custom_title", &SettingValue::String(String::new()));
            self.apply_all(host);
            host.toast("Window Tweaks", "Restored default window settings");
        }
    }
}

declare_plugin!(WindowTweaks);
