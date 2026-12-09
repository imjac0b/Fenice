//! Message Latency plugin for Fenice (Discord Phoenix).
//!
//! Measures:
//! 1. REST send latency (`POST /channels/{id}/messages` round-trip in ms)
//! 2. Gateway echo latency (outgoing send -> matching `MESSAGE_CREATE` arrival in ms)
//! 3. Gateway heartbeat ping (`op: 1` -> `op: 11` ACK in ms)

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use fenice_plugin_api::{
    FenicePlugin, Host, OutgoingMessage, OutgoingMessageAction, PluginEvent, PluginManifest,
    SettingDef, SettingKind, SettingValue, declare_plugin,
};

const MAX_SAMPLES: usize = 50;

#[derive(Default)]
struct RollingStats {
    samples: VecDeque<u64>,
}

impl RollingStats {
    fn push(&mut self, ms: u64) {
        if self.samples.len() >= MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(ms);
    }

    fn last(&self) -> Option<u64> {
        self.samples.back().copied()
    }

    fn avg(&self) -> Option<u64> {
        if self.samples.is_empty() {
            return None;
        }
        let sum: u64 = self.samples.iter().sum();
        Some(sum / self.samples.len() as u64)
    }

    fn min_max(&self) -> Option<(u64, u64)> {
        let min = *self.samples.iter().min()?;
        let max = *self.samples.iter().max()?;
        Some((min, max))
    }

    fn clear(&mut self) {
        self.samples.clear();
    }
}

#[derive(Default)]
pub struct MessageLatencyPlugin {
    toast_on_send: bool,
    show_in_title: bool,
    pending_by_nonce: HashMap<String, Instant>,
    rest_rtt: RollingStats,
    echo_rtt: RollingStats,
    gateway_rtt: RollingStats,
}

impl MessageLatencyPlugin {
    fn update_title(&self, host: &Host) {
        if !self.show_in_title {
            return;
        }
        let mut parts = Vec::new();
        if let Some(ms) = self.rest_rtt.last() {
            parts.push(format!("Send {ms}ms"));
        }
        if let Some(ms) = self.echo_rtt.last() {
            parts.push(format!("Echo {ms}ms"));
        }
        if let Some(ms) = self.gateway_rtt.last() {
            parts.push(format!("GW {ms}ms"));
        }
        if !parts.is_empty() {
            host.set_window_title(format!("Discord · {}", parts.join(" · ")));
        }
    }

    fn prune_stale_pending(&mut self) {
        let cutoff = Duration::from_secs(30);
        self.pending_by_nonce
            .retain(|_, started| started.elapsed() < cutoff);
    }

    fn summary_text(&self) -> String {
        let fmt_stat = |label: &str, s: &RollingStats| -> String {
            match (s.last(), s.avg(), s.min_max()) {
                (Some(last), Some(avg), Some((min, max))) => {
                    format!("{label}: {last}ms (avg {avg}ms, {min}-{max}ms)")
                }
                _ => format!("{label}: —"),
            }
        };
        format!(
            "{} | {} | {}",
            fmt_stat("REST", &self.rest_rtt),
            fmt_stat("Echo", &self.echo_rtt),
            fmt_stat("GW", &self.gateway_rtt),
        )
    }
}

impl FenicePlugin for MessageLatencyPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "message-latency".into(),
            name: "Message Latency".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            author: "Fenice".into(),
            description: "Measures message send RTT, Gateway echo latency, and heartbeat ping.".into(),
            settings: vec![
                SettingDef {
                    key: "toast_on_send".into(),
                    label: "Toast Latency on Send".into(),
                    description: "Show a quick toast with REST and Gateway echo latency after sending a message.".into(),
                    kind: SettingKind::Toggle { default: true },
                },
                SettingDef {
                    key: "show_in_title".into(),
                    label: "Show Latency in Window Title".into(),
                    description: "Display live Send / Echo / GW latency in the Discord Phoenix titlebar.".into(),
                    kind: SettingKind::Toggle { default: false },
                },
                SettingDef {
                    key: "show_stats".into(),
                    label: "Latency Summary".into(),
                    description: "Display rolling REST, Gateway echo, and heartbeat ping statistics.".into(),
                    kind: SettingKind::Button {
                        button_label: "Show Stats".into(),
                    },
                },
                SettingDef {
                    key: "reset_stats".into(),
                    label: "Reset Latency History".into(),
                    description: "Clear all recorded latency samples.".into(),
                    kind: SettingKind::Button {
                        button_label: "Reset".into(),
                    },
                },
            ],
        }
    }

    fn on_load(&mut self, host: &Host) -> Result<(), String> {
        self.toast_on_send = host.get_bool("toast_on_send", true);
        self.show_in_title = host.get_bool("show_in_title", false);
        host.info_log("Message Latency plugin active");
        Ok(())
    }

    fn on_unload(&mut self, host: &Host) {
        if self.show_in_title {
            host.reset_window_title();
        }
    }

    fn on_setting_changed(&mut self, host: &Host, key: &str, value: &SettingValue) {
        if let SettingValue::Bool(b) = value {
            match key {
                "toast_on_send" => self.toast_on_send = *b,
                "show_in_title" => {
                    self.show_in_title = *b;
                    if *b {
                        self.update_title(host);
                    } else {
                        host.reset_window_title();
                    }
                }
                _ => {}
            }
        }
    }

    fn on_before_send_message(
        &mut self,
        _host: &Host,
        msg: &OutgoingMessage,
    ) -> OutgoingMessageAction {
        self.prune_stale_pending();
        if let Some(nonce) = &msg.nonce {
            self.pending_by_nonce.insert(nonce.clone(), Instant::now());
        }
        OutgoingMessageAction::Continue
    }

    fn on_event(&mut self, host: &Host, event: &PluginEvent) {
        match event {
            PluginEvent::MessageSent {
                http_latency_ms,
                status,
                ..
            } => {
                self.rest_rtt.push(*http_latency_ms);
                host.info_log(format!("Message REST send: {http_latency_ms}ms (HTTP {status})"));
                if self.toast_on_send {
                    let gw_part = self
                        .gateway_rtt
                        .last()
                        .map(|ms| format!(" · GW {ms}ms"))
                        .unwrap_or_default();
                    host.toast(
                        "Message Latency",
                        format!("REST {http_latency_ms}ms{gw_part}"),
                    );
                }
                self.update_title(host);
            }
            PluginEvent::MessageCreated { nonce: Some(nonce), .. } => {
                if let Some(started) = self.pending_by_nonce.remove(nonce) {
                    let echo_ms = started.elapsed().as_millis() as u64;
                    self.echo_rtt.push(echo_ms);
                    host.info_log(format!("Message Gateway echo: {echo_ms}ms"));
                    self.update_title(host);
                }
            }
            PluginEvent::GatewayLatency { rtt_ms } => {
                self.gateway_rtt.push(*rtt_ms);
                host.info_log(format!("Gateway heartbeat RTT: {rtt_ms}ms"));
                self.update_title(host);
            }
            _ => {}
        }
    }

    fn on_action(&mut self, host: &Host, action_id: &str) {
        match action_id {
            "show_stats" => {
                let summary = self.summary_text();
                host.info_log(&summary);
                host.toast("Message Latency", summary);
            }
            "reset_stats" => {
                self.rest_rtt.clear();
                self.echo_rtt.clear();
                self.gateway_rtt.clear();
                self.pending_by_nonce.clear();
                if self.show_in_title {
                    host.reset_window_title();
                }
                host.toast("Message Latency", "Latency stats cleared");
            }
            _ => {}
        }
    }
}

declare_plugin!(MessageLatencyPlugin);
