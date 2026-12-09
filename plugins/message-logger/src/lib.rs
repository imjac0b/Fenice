//! Message Logger plugin for Fenice (Discord Phoenix).
//!
//! Caches incoming Discord messages, logs edits (`before -> after`) and deletes to
//! `~/Library/Application Support/Fenice/message-log.jsonl` + the Fenice log, and can optionally
//! suppress `MESSAGE_DELETE` frames so deleted messages stay visible in Discord Phoenix.

use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use fenice_plugin_api::{
    FenicePlugin, Host, PluginEvent, PluginManifest, SettingDef, SettingKind, SettingValue,
    declare_plugin,
};
use serde_json::json;

const MAX_CACHED_MESSAGES: usize = 4000;

#[derive(Clone, Debug)]
struct CachedMessage {
    channel_id: String,
    guild_id: Option<String>,
    author_id: String,
    author_name: String,
    content: String,
    timestamp: String,
}

#[derive(Default)]
pub struct MessageLoggerPlugin {
    keep_deleted_in_chat: bool,
    log_deletes: bool,
    log_edits: bool,
    toast_notifications: bool,
    save_to_disk: bool,
    cache: HashMap<String, CachedMessage>,
    order: VecDeque<String>,
    deleted_count: u64,
    edited_count: u64,
}

impl MessageLoggerPlugin {
    fn log_file_path(host: &Host) -> PathBuf {
        let plugins_dir = PathBuf::from(host.info().plugins_dir);
        plugins_dir
            .parent()
            .map(|p| p.join("message-log.jsonl"))
            .unwrap_or_else(|| PathBuf::from("message-log.jsonl"))
    }

    fn remember(&mut self, id: String, msg: CachedMessage) {
        if !self.cache.contains_key(&id) {
            self.order.push_back(id.clone());
            while self.order.len() > MAX_CACHED_MESSAGES {
                if let Some(oldest) = self.order.pop_front() {
                    self.cache.remove(&oldest);
                }
            }
        }
        self.cache.insert(id, msg);
    }

    fn append_jsonl(&self, host: &Host, record: &serde_json::Value) {
        if !self.save_to_disk {
            return;
        }
        let path = Self::log_file_path(host);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path)
            && let Ok(line) = serde_json::to_string(record)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let single_line = s.replace('\n', " ");
    let mut chars = single_line.chars();
    let preview: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

impl FenicePlugin for MessageLoggerPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: "message-logger".into(),
            name: "Message Logger".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            author: "Fenice".into(),
            description: "Logs deleted and edited Discord messages and keeps deleted messages visible in chat.".into(),
            settings: vec![
                SettingDef {
                    key: "keep_deleted_in_chat".into(),
                    label: "Keep Deleted Messages in Chat".into(),
                    description: "Suppress MESSAGE_DELETE frames so deleted messages remain visible in Discord.".into(),
                    kind: SettingKind::Toggle { default: true },
                },
                SettingDef {
                    key: "log_deletes".into(),
                    label: "Log Deleted Messages".into(),
                    description: "Record deleted messages with author and original text.".into(),
                    kind: SettingKind::Toggle { default: true },
                },
                SettingDef {
                    key: "log_edits".into(),
                    label: "Log Edited Messages".into(),
                    description: "Record message edits with before and after content.".into(),
                    kind: SettingKind::Toggle { default: true },
                },
                SettingDef {
                    key: "toast_notifications".into(),
                    label: "Toast Notifications".into(),
                    description: "Show a toast when a cached message is deleted or edited.".into(),
                    kind: SettingKind::Toggle { default: true },
                },
                SettingDef {
                    key: "save_to_disk".into(),
                    label: "Save to message-log.jsonl".into(),
                    description: "Persist deleted and edited messages to Fenice's data directory.".into(),
                    kind: SettingKind::Toggle { default: true },
                },
                SettingDef {
                    key: "open_log_file".into(),
                    label: "Message Log File".into(),
                    description: "Open message-log.jsonl in Finder / default editor.".into(),
                    kind: SettingKind::Button {
                        button_label: "Open Log".into(),
                    },
                },
                SettingDef {
                    key: "clear_cache".into(),
                    label: "Message Cache".into(),
                    description: "Clear in-memory cached messages and reset session counters.".into(),
                    kind: SettingKind::Button {
                        button_label: "Clear Cache".into(),
                    },
                },
            ],
        }
    }

    fn on_load(&mut self, host: &Host) -> Result<(), String> {
        self.keep_deleted_in_chat = host.get_bool("keep_deleted_in_chat", true);
        self.log_deletes = host.get_bool("log_deletes", true);
        self.log_edits = host.get_bool("log_edits", true);
        self.toast_notifications = host.get_bool("toast_notifications", true);
        self.save_to_disk = host.get_bool("save_to_disk", true);
        host.info_log(format!(
            "Message Logger active (keep_deleted={}, save_to_disk={})",
            self.keep_deleted_in_chat, self.save_to_disk
        ));
        Ok(())
    }

    fn on_setting_changed(&mut self, host: &Host, key: &str, value: &SettingValue) {
        if let SettingValue::Bool(b) = value {
            match key {
                "keep_deleted_in_chat" => self.keep_deleted_in_chat = *b,
                "log_deletes" => self.log_deletes = *b,
                "log_edits" => self.log_edits = *b,
                "toast_notifications" => self.toast_notifications = *b,
                "save_to_disk" => self.save_to_disk = *b,
                _ => {}
            }
            host.info_log(format!("Message Logger `{key}` = {b}"));
        }
    }

    fn should_suppress_message_delete(
        &mut self,
        _host: &Host,
        _channel_id: &str,
        _message_id: &str,
    ) -> bool {
        self.keep_deleted_in_chat
    }

    fn on_event(&mut self, host: &Host, event: &PluginEvent) {
        match event {
            PluginEvent::MessageCreated {
                id,
                channel_id,
                guild_id,
                author_id,
                author_name,
                content,
                timestamp,
                ..
            } => {
                if !id.is_empty() {
                    self.remember(
                        id.clone(),
                        CachedMessage {
                            channel_id: channel_id.clone(),
                            guild_id: guild_id.clone(),
                            author_id: author_id.clone(),
                            author_name: author_name.clone(),
                            content: content.clone(),
                            timestamp: timestamp.clone(),
                        },
                    );
                }
            }
            PluginEvent::MessageUpdated {
                id,
                channel_id,
                content: Some(new_content),
                edited_timestamp,
            } => {
                if !self.log_edits {
                    return;
                }
                if let Some(prev) = self.cache.get_mut(id) {
                    if prev.content == *new_content {
                        return;
                    }
                    let old_content = prev.content.clone();
                    let author = prev.author_name.clone();
                    let author_id = prev.author_id.clone();
                    let guild_id = prev.guild_id.clone();
                    prev.content = new_content.clone();
                    self.edited_count += 1;

                    host.info_log(format!(
                        "[EDIT] {author} in #{channel_id}: {:?} -> {:?}",
                        old_content, new_content
                    ));
                    self.append_jsonl(
                        host,
                        &json!({
                            "type": "edit",
                            "logged_at_ms": unix_ms(),
                            "message_id": id,
                            "channel_id": channel_id,
                            "guild_id": guild_id,
                            "author_id": author_id,
                            "author_name": author,
                            "before": old_content,
                            "after": new_content,
                            "edited_timestamp": edited_timestamp,
                        }),
                    );
                    if self.toast_notifications {
                        host.toast(
                            format!("Edited · {author}"),
                            format!(
                                "{} → {}",
                                truncate_preview(&old_content, 48),
                                truncate_preview(new_content, 48)
                            ),
                        );
                    }
                }
            }
            PluginEvent::MessageDeleted {
                id,
                channel_id,
                suppressed,
            } => {
                if !self.log_deletes {
                    return;
                }
                self.deleted_count += 1;
                if let Some(cached) = self.cache.get(id).cloned() {
                    host.info_log(format!(
                        "[DELETE{}] {} in #{channel_id}: {:?}",
                        if *suppressed { " (kept)" } else { "" },
                        cached.author_name,
                        cached.content
                    ));
                    self.append_jsonl(
                        host,
                        &json!({
                            "type": "delete",
                            "logged_at_ms": unix_ms(),
                            "message_id": id,
                            "channel_id": cached.channel_id,
                            "guild_id": cached.guild_id,
                            "author_id": cached.author_id,
                            "author_name": cached.author_name,
                            "content": cached.content,
                            "original_timestamp": cached.timestamp,
                            "kept_in_chat": suppressed,
                        }),
                    );
                    if self.toast_notifications && !cached.content.is_empty() {
                        host.toast(
                            format!(
                                "Deleted{} · {}",
                                if *suppressed { " (Kept)" } else { "" },
                                cached.author_name
                            ),
                            truncate_preview(&cached.content, 96),
                        );
                    }
                } else {
                    host.info_log(format!(
                        "[DELETE{}] uncached message {id} in #{channel_id}",
                        if *suppressed { " (kept)" } else { "" }
                    ));
                    self.append_jsonl(
                        host,
                        &json!({
                            "type": "delete",
                            "logged_at_ms": unix_ms(),
                            "message_id": id,
                            "channel_id": channel_id,
                            "kept_in_chat": suppressed,
                        }),
                    );
                }
            }
            _ => {}
        }
    }

    fn on_action(&mut self, host: &Host, action_id: &str) {
        match action_id {
            "open_log_file" => {
                let path = Self::log_file_path(host);
                if !path.exists() {
                    let _ = OpenOptions::new().create(true).append(true).open(&path);
                }
                #[cfg(target_os = "macos")]
                let _ = Command::new("open").arg(&path).spawn();
                host.toast("Message Logger", format!("Opened {}", path.display()));
            }
            "clear_cache" => {
                let count = self.cache.len();
                self.cache.clear();
                self.order.clear();
                self.deleted_count = 0;
                self.edited_count = 0;
                host.toast("Message Logger", format!("Cleared {count} cached message(s)"));
            }
            _ => {}
        }
    }
}

declare_plugin!(MessageLoggerPlugin);
