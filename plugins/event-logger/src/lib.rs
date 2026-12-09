use fenice_plugin_api::{
    FenicePlugin, Host, PluginEvent, PluginManifest, SettingDef, SettingKind, SettingValue,
    declare_plugin,
};

#[derive(Default)]
struct EventLogger {
    verbose: bool,
}

impl FenicePlugin for EventLogger {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "fenice.event-logger".into(),
            name: "Phoenix Event Logger".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            author: "Fenice".into(),
            description: "Records Discord Phoenix window focus, settings, and plugin hot-reload events to the Fenice console.".into(),
            settings: vec![
                SettingDef {
                    key: "verbose".into(),
                    label: "Log Window Focus Events".into(),
                    description: "Include window focus/blur transitions in the Fenice console.".into(),
                    kind: SettingKind::Toggle { default: true },
                },
                SettingDef {
                    key: "send_test_toast".into(),
                    label: "Test Notification".into(),
                    description: "Send a sample toast notification inside Discord Phoenix.".into(),
                    kind: SettingKind::Button {
                        button_label: "Send Toast".into(),
                    },
                },
            ],
        }
    }

    fn on_load(&mut self, host: &Host) -> Result<(), String> {
        self.verbose = host.get_bool("verbose", true);
        let info = host.info();
        host.info_log(format!(
            "Event Logger active (Fenice Mod v{}, {} plugins loaded)",
            info.fenice_mod_version, info.loaded_plugins
        ));
        Ok(())
    }

    fn on_unload(&mut self, host: &Host) {
        host.info_log("Event Logger stopped");
    }

    fn on_event(&mut self, host: &Host, event: &PluginEvent) {
        match event {
            PluginEvent::WindowFocusChanged { focused } => {
                if self.verbose {
                    host.info_log(format!("Phoenix window focus -> {focused}"));
                }
            }
            PluginEvent::SettingsVisibilityChanged { open } => {
                host.info_log(format!("Discord Settings open -> {open}"));
            }
            PluginEvent::FeniceSectionChanged { active } => {
                host.info_log(format!("Fenice Settings section active -> {active}"));
            }
            PluginEvent::PluginLoaded { plugin_id, name } => {
                host.info_log(format!("Observed plugin load: {name} ({plugin_id})"));
            }
            PluginEvent::PluginUnloaded { plugin_id } => {
                host.info_log(format!("Observed plugin unload: {plugin_id}"));
            }
            PluginEvent::Custom {
                source_plugin,
                name,
                payload,
            } => {
                host.info_log(format!("Custom event `{name}` from {source_plugin}: {payload}"));
            }
            _ => {}
        }
    }

    fn on_setting_changed(&mut self, host: &Host, key: &str, value: &SettingValue) {
        if key == "verbose"
            && let SettingValue::Bool(v) = value
        {
            self.verbose = *v;
            host.info_log(format!("Verbose logging = {v}"));
        }
    }

    fn on_action(&mut self, host: &Host, action_id: &str) {
        if action_id == "send_test_toast" {
            let info = host.info();
            host.toast(
                "Fenice Event Logger",
                format!("Hello from Fenice! {} plugin(s) loaded.", info.loaded_plugins),
            );
            host.emit_custom_event(
                "fenice.ping",
                &serde_json::json!({ "loaded_plugins": info.loaded_plugins }),
            );
        }
    }
}

declare_plugin!(EventLogger);
