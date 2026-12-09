//! Core Fenice client mod runtime: hot-loadable plugin manager, config store, event bus, and logs.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow, bail};
use fenice_plugin_api::{
    ABI_VERSION, ENTRY_SYMBOL, HostInfo, HostVTable, IncomingMessage, IncomingMessageAction,
    LogLevel, OutgoingMessage, OutgoingMessageAction, PluginEvent, PluginManifest, PluginVTable,
    SettingDef, SettingKind, SettingValue, StrSlice,
};
use libloading::Library;
use serde::{Deserialize, Serialize};

use crate::paths;

pub const MOD_VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_LOG_ENTRIES: usize = 250;

static RUNTIME: OnceLock<Arc<FeniceRuntime>> = OnceLock::new();
static GENERATION: AtomicU64 = AtomicU64::new(1);

pub fn runtime() -> &'static Arc<FeniceRuntime> {
    RUNTIME.get_or_init(|| Arc::new(FeniceRuntime::new()))
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub timestamp_secs: u64,
    pub source: String,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct ToastMessage {
    pub title: String,
    pub body: String,
}

#[derive(Clone, Debug)]
pub enum WindowCommand {
    SetTitle(Option<String>),
    SetAlwaysOnTop(bool),
    SetOpacity(f64),
}

/// Persisted state for which plugins are enabled and mod-level options.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModState {
    #[serde(default)]
    pub disabled_plugins: HashMap<String, bool>,
    #[serde(default = "default_true")]
    pub auto_reload: bool,
}

fn default_true() -> bool {
    true
}

/// Snapshot of a discovered plugin (loaded or unloaded) for rendering in Discord Settings -> Fenice.
#[derive(Clone, Debug)]
pub struct PluginSnapshot {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub source_path: PathBuf,
    pub loaded: bool,
    pub error: Option<String>,
    pub settings: Vec<SettingDef>,
    pub values: HashMap<String, SettingValue>,
    pub generation: u64,
}

/// Per-plugin opaque context passed in `HostVTable::ctx`.
struct PluginHostCtx {
    plugin_id: String,
    runtime: Arc<FeniceRuntime>,
}

struct LoadedPlugin {
    manifest: PluginManifest,
    cached_path: PathBuf,
    generation: u64,
    vtable: &'static PluginVTable,
    host_vtable: Box<HostVTable>,
    _host_ctx: Box<PluginHostCtx>,
    // Dropped last so `on_unload` can run before `dlclose`.
    _library: Library,
}

/// Metadata kept for plugins that are discovered on disk but currently unloaded (or failed to load).
#[derive(Clone, Debug)]
struct DiscoveredPlugin {
    manifest: Option<PluginManifest>,
    source_path: PathBuf,
    error: Option<String>,
}

#[derive(Default)]
struct PluginStore {
    /// Active, loaded plugins keyed by `manifest.id`.
    loaded: BTreeMap<String, Arc<LoadedPlugin>>,
    /// All known plugins on disk keyed by canonical `id` (or filename stem if never loaded).
    discovered: BTreeMap<String, DiscoveredPlugin>,
    /// Maps source path -> (mtime_nanos, size) for hot-reload file watching.
    file_stamps: HashMap<PathBuf, (u128, u64)>,
    /// Maps source path -> plugin id.
    path_to_id: HashMap<PathBuf, String>,
    /// Persisted mod state.
    state: ModState,
}

pub struct FeniceRuntime {
    store: Mutex<PluginStore>,
    ui_revision: AtomicU64,
    logs: Mutex<VecDeque<LogEntry>>,
    toasts: Mutex<VecDeque<ToastMessage>>,
    window_cmds: Mutex<VecDeque<WindowCommand>>,
    watcher_started: Mutex<bool>,
}

impl FeniceRuntime {
    fn new() -> Self {
        paths::ensure_dirs();
        // Clean stale cache files from previous sessions.
        if let Ok(entries) = fs::read_dir(paths::cache_dir()) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        let state = load_mod_state();
        Self {
            store: Mutex::new(PluginStore {
                state,
                ..Default::default()
            }),
            ui_revision: AtomicU64::new(0),
            logs: Mutex::new(VecDeque::with_capacity(MAX_LOG_ENTRIES)),
            toasts: Mutex::new(VecDeque::new()),
            window_cmds: Mutex::new(VecDeque::new()),
            watcher_started: Mutex::new(false),
        }
    }

    pub fn ui_revision(&self) -> u64 {
        self.ui_revision.load(Ordering::Relaxed)
    }

    fn bump_ui(&self) {
        self.ui_revision.fetch_add(1, Ordering::Relaxed);
    }

    pub fn log(&self, source: impl Into<String>, level: LogLevel, message: impl Into<String>) {
        let source = source.into();
        let message = message.into();
        let timestamp_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(paths::log_file())
        {
            let _ = writeln!(file, "[{timestamp_secs}] [{}] [{source}] {message}", level.label());
        }

        let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        if logs.len() >= MAX_LOG_ENTRIES {
            logs.pop_front();
        }
        logs.push_back(LogEntry {
            timestamp_secs,
            source,
            level,
            message,
        });
        drop(logs);
        self.bump_ui();
    }

    pub fn recent_logs(&self, limit: usize) -> Vec<LogEntry> {
        let logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        logs.iter().rev().take(limit).cloned().collect()
    }

    pub fn clear_logs(&self) {
        self.logs.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.bump_ui();
    }

    pub fn push_toast(&self, title: impl Into<String>, body: impl Into<String>) {
        let mut toasts = self.toasts.lock().unwrap_or_else(|e| e.into_inner());
        toasts.push_back(ToastMessage {
            title: title.into(),
            body: body.into(),
        });
    }

    pub fn pop_toast(&self) -> Option<ToastMessage> {
        self.toasts.lock().unwrap_or_else(|e| e.into_inner()).pop_front()
    }

    pub fn push_window_command(&self, cmd: WindowCommand) {
        self.window_cmds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(cmd);
    }

    pub fn drain_window_commands(&self) -> Vec<WindowCommand> {
        let mut cmds = self.window_cmds.lock().unwrap_or_else(|e| e.into_inner());
        cmds.drain(..).collect()
    }

    pub fn auto_reload(&self) -> bool {
        self.store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .auto_reload
    }

    pub fn set_auto_reload(&self, enabled: bool) {
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        store.state.auto_reload = enabled;
        save_mod_state(&store.state);
        drop(store);
        self.bump_ui();
    }

    pub fn host_info(&self) -> HostInfo {
        let loaded_plugins = self
            .store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .loaded
            .len();
        HostInfo {
            fenice_mod_version: MOD_VERSION.to_owned(),
            platform: std::env::consts::OS.to_owned(),
            loaded_plugins,
            plugins_dir: paths::plugins_dir().display().to_string(),
        }
    }

    /// Scans `plugins_dir()`, loads all enabled plugins, and starts the hot-reload watcher.
    pub fn initialize(self: &Arc<Self>) {
        self.log(
            "fenice",
            LogLevel::Info,
            format!("Fenice Client Mod v{MOD_VERSION} initialized"),
        );
        self.scan_and_sync(true);
        self.start_watcher();
    }

    /// Scans the plugins directory, discovers new plugins, hot-reloads modified ones, and unloads removed ones.
    pub fn scan_and_sync(self: &Arc<Self>, initial: bool) {
        paths::ensure_dirs();
        let found = collect_plugin_binaries(&paths::plugins_dir());

        // 1. Detect removed files.
        let removed_ids: Vec<String> = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let found_set: HashMap<PathBuf, (u128, u64)> = found
                .iter()
                .filter_map(|p| file_stamp(p).map(|s| (p.clone(), s)))
                .collect();
            let gone_paths: Vec<PathBuf> = store
                .path_to_id
                .keys()
                .filter(|p| !found_set.contains_key(*p))
                .cloned()
                .collect();
            let mut ids = Vec::new();
            for p in gone_paths {
                store.file_stamps.remove(&p);
                if let Some(id) = store.path_to_id.remove(&p) {
                    store.discovered.remove(&id);
                    if store.loaded.contains_key(&id) {
                        ids.push(id);
                    }
                }
            }
            ids
        };
        for id in removed_ids {
            let _ = self.unload_plugin(&id, false);
        }

        // 2. Discover new or modified files.
        for path in found {
            let Some(stamp) = file_stamp(&path) else {
                continue;
            };
            let (known_id, changed, auto_reload) = {
                let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                let known_id = store.path_to_id.get(&path).cloned();
                let changed = store.file_stamps.get(&path).copied() != Some(stamp);
                (known_id, changed, store.state.auto_reload)
            };

            if known_id.is_none() {
                // Brand new plugin discovered!
                match self.load_from_path(&path, !initial) {
                    Ok(id) => {
                        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                        store.file_stamps.insert(path.clone(), stamp);
                        store.path_to_id.insert(path, id);
                    }
                    Err(err) => {
                        let fallback_id = fallback_plugin_id(&path);
                        self.log(
                            &fallback_id,
                            LogLevel::Error,
                            format!("Failed to load {}: {err:#}", path.display()),
                        );
                        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                        store.file_stamps.insert(path.clone(), stamp);
                        store.path_to_id.insert(path.clone(), fallback_id.clone());
                        store.discovered.insert(
                            fallback_id,
                            DiscoveredPlugin {
                                manifest: None,
                                source_path: path,
                                error: Some(format!("{err:#}")),
                            },
                        );
                        drop(store);
                        self.bump_ui();
                    }
                }
            } else if changed {
                let id = known_id.unwrap();
                {
                    let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                    store.file_stamps.insert(path.clone(), stamp);
                }
                let is_loaded = self
                    .store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .loaded
                    .contains_key(&id);
                if is_loaded && auto_reload {
                    self.log(&id, LogLevel::Info, "Binary changed on disk — hot-reloading…");
                    let _ = self.reload_plugin(&id);
                }
            }
        }
    }

    fn start_watcher(self: &Arc<Self>) {
        let mut started = self.watcher_started.lock().unwrap_or_else(|e| e.into_inner());
        if *started {
            return;
        }
        *started = true;
        drop(started);

        let rt = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("fenice-plugin-watcher".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(1500));
                    rt.scan_and_sync(false);
                }
            });
    }

    /// Loads a plugin from `source_path`. Respects persisted disabled state unless explicitly enabled.
    fn load_from_path(self: &Arc<Self>, source_path: &Path, show_toast: bool) -> Result<String> {
        let (manifest, cached_path, generation, library, vtable) =
            open_plugin_library(source_path)?;
        let id = manifest.id.clone();

        let is_disabled = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.state.disabled_plugins.get(&id).copied().unwrap_or(false)
        };

        if is_disabled {
            // Unload immediately — we only probed its manifest so it shows up cleanly in Settings.
            drop(library);
            let _ = fs::remove_file(&cached_path);
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.discovered.insert(
                id.clone(),
                DiscoveredPlugin {
                    manifest: Some(manifest),
                    source_path: source_path.to_path_buf(),
                    error: None,
                },
            );
            drop(store);
            self.bump_ui();
            return Ok(id);
        }

        self.activate_loaded(id.clone(), manifest, source_path.to_path_buf(), cached_path, generation, library, vtable, show_toast)?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    fn activate_loaded(
        self: &Arc<Self>,
        id: String,
        manifest: PluginManifest,
        source_path: PathBuf,
        cached_path: PathBuf,
        generation: u64,
        library: Library,
        vtable: &'static PluginVTable,
        show_toast: bool,
    ) -> Result<()> {
        let host_ctx = Box::new(PluginHostCtx {
            plugin_id: id.clone(),
            runtime: Arc::clone(self),
        });
        let ctx_ptr: *const c_void = (&*host_ctx as *const PluginHostCtx).cast();
        let host_vtable = Box::new(make_host_vtable(ctx_ptr));

        let status = (vtable.on_load)(&*host_vtable);
        if status != 0 {
            drop(library);
            let _ = fs::remove_file(&cached_path);
            bail!("Plugin `{id}` on_load returned error code {status}");
        }

        let name = manifest.name.clone();
        {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.discovered.insert(
                id.clone(),
                DiscoveredPlugin {
                    manifest: Some(manifest.clone()),
                    source_path: source_path.clone(),
                    error: None,
                },
            );
            store.loaded.insert(
                id.clone(),
                Arc::new(LoadedPlugin {
                    manifest,
                    cached_path,
                    generation,
                    vtable,
                    host_vtable,
                    _host_ctx: host_ctx,
                    _library: library,
                }),
            );
            store.state.disabled_plugins.remove(&id);
            save_mod_state(&store.state);
        }
        self.bump_ui();

        self.log(&id, LogLevel::Info, format!("Loaded `{name}` (gen #{generation})"));
        if show_toast {
            self.push_toast("Plugin Loaded", format!("{name} is now active"));
        }
        self.broadcast_event(&PluginEvent::PluginLoaded {
            plugin_id: id,
            name,
        });
        Ok(())
    }

    /// Hot-loads a currently unloaded plugin by id.
    pub fn load_plugin(self: &Arc<Self>, id: &str) -> Result<()> {
        let source_path = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            if store.loaded.contains_key(id) {
                return Ok(());
            }
            store
                .discovered
                .get(id)
                .map(|d| d.source_path.clone())
                .ok_or_else(|| anyhow!("Unknown plugin `{id}`"))?
        };

        match open_plugin_library(&source_path) {
            Ok((manifest, cached_path, generation, library, vtable)) => {
                let real_id = manifest.id.clone();
                self.activate_loaded(
                    real_id,
                    manifest,
                    source_path,
                    cached_path,
                    generation,
                    library,
                    vtable,
                    true,
                )
            }
            Err(err) => {
                self.log(id, LogLevel::Error, format!("Load failed: {err:#}"));
                let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(d) = store.discovered.get_mut(id) {
                    d.error = Some(format!("{err:#}"));
                }
                drop(store);
                self.bump_ui();
                Err(err)
            }
        }
    }

    /// Hot-unloads a currently loaded plugin by id.
    pub fn unload_plugin(self: &Arc<Self>, id: &str, persist_disabled: bool) -> Result<()> {
        let removed = {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            if persist_disabled {
                store.state.disabled_plugins.insert(id.to_owned(), true);
                save_mod_state(&store.state);
            }
            let plugin = store.loaded.remove(id);
            plugin
        };
        self.bump_ui();

        if let Some(plugin) = removed {
            let name = plugin.manifest.name.clone();
            let cached = plugin.cached_path.clone();
            (plugin.vtable.on_unload)(&*plugin.host_vtable);
            // Drop the LoadedPlugin -> drops `Library` (`dlclose`).
            drop(plugin);
            let _ = fs::remove_file(&cached);

            self.log(id, LogLevel::Info, format!("Unloaded `{name}`"));
            self.push_toast("Plugin Unloaded", format!("{name} was unloaded"));
            self.broadcast_event(&PluginEvent::PluginUnloaded {
                plugin_id: id.to_owned(),
            });
        }
        Ok(())
    }

    /// Hot-reloads a plugin without restarting Discord Phoenix.
    pub fn reload_plugin(self: &Arc<Self>, id: &str) -> Result<()> {
        let _ = self.unload_plugin(id, false);
        self.load_plugin(id)
    }

    /// Reloads all currently loaded plugins and rescans the plugins directory.
    pub fn reload_all(self: &Arc<Self>) {
        let ids: Vec<String> = self
            .store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .loaded
            .keys()
            .cloned()
            .collect();
        for id in ids {
            let _ = self.reload_plugin(&id);
        }
        self.scan_and_sync(false);
        self.push_toast("Fenice", "Reloaded all plugins");
    }

    /// Broadcasts an event to all currently loaded plugins without holding `self.store`.
    pub fn broadcast_event(&self, event: &PluginEvent) {
        let Ok(json) = serde_json::to_string(event) else {
            return;
        };
        let plugins: Vec<Arc<LoadedPlugin>> = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.loaded.values().cloned().collect()
        };
        let slice = StrSlice::from_str(&json);
        for plugin in plugins {
            (plugin.vtable.on_event)(&*plugin.host_vtable, slice);
        }
    }

    /// Runs all loaded plugins' `on_before_send_message` pipeline in deterministic plugin-ID order.
    pub fn run_before_send_message(&self, msg: &OutgoingMessage) -> OutgoingMessageAction {
        let mut plugins: Vec<(String, Arc<LoadedPlugin>)> = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store
                .loaded
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        if plugins.is_empty() {
            return OutgoingMessageAction::Continue;
        }
        plugins.sort_by(|a, b| a.0.cmp(&b.0));

        let mut chunks = vec![msg.content.clone()];
        let mut buf = vec![0u8; 256 * 1024];

        for (_, plugin) in plugins {
            let mut next_chunks = Vec::with_capacity(chunks.len());
            for chunk in chunks {
                let sub = OutgoingMessage {
                    channel_id: msg.channel_id.clone(),
                    content: chunk.clone(),
                    nonce: msg.nonce.clone(),
                };
                let Ok(json) = serde_json::to_string(&sub) else {
                    next_chunks.push(chunk);
                    continue;
                };
                let written = (plugin.vtable.on_before_send_message)(
                    &*plugin.host_vtable,
                    StrSlice::from_str(&json),
                    buf.as_mut_ptr(),
                    buf.len(),
                );
                if written == 0 || written > buf.len() {
                    next_chunks.push(chunk);
                    continue;
                }
                match serde_json::from_slice::<OutgoingMessageAction>(&buf[..written]) {
                    Ok(OutgoingMessageAction::Continue) => next_chunks.push(chunk),
                    Ok(OutgoingMessageAction::Replace(new_text)) => next_chunks.push(new_text),
                    Ok(OutgoingMessageAction::Split(parts)) => {
                        if parts.is_empty() {
                            next_chunks.push(chunk);
                        } else {
                            next_chunks.extend(parts);
                        }
                    }
                    Ok(OutgoingMessageAction::Cancel) => return OutgoingMessageAction::Cancel,
                    Err(_) => next_chunks.push(chunk),
                }
            }
            chunks = next_chunks;
        }

        if chunks.len() > 1 {
            OutgoingMessageAction::Split(chunks)
        } else if chunks.len() == 1 && chunks[0] != msg.content {
            OutgoingMessageAction::Replace(chunks.into_iter().next().unwrap())
        } else {
            OutgoingMessageAction::Continue
        }
    }

    /// Queries all loaded plugins to customize or suppress an incoming Gateway message client-side.
    pub fn run_on_incoming_message(&self, msg: &IncomingMessage) -> IncomingMessageAction {
        let mut plugins: Vec<(String, Arc<LoadedPlugin>)> = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store
                .loaded
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        if plugins.is_empty() {
            return IncomingMessageAction::Continue;
        }
        plugins.sort_by(|a, b| a.0.cmp(&b.0));

        let mut current = msg.clone();
        let mut replaced: Option<String> = None;
        let mut suppressed = false;
        let mut buf = vec![0u8; 256 * 1024];

        for (_, plugin) in plugins {
            let Ok(json) = serde_json::to_string(&current) else {
                continue;
            };
            let written = (plugin.vtable.on_incoming_message)(
                &*plugin.host_vtable,
                StrSlice::from_str(&json),
                buf.as_mut_ptr(),
                buf.len(),
            );
            if written == 0 || written > buf.len() {
                continue;
            }
            match serde_json::from_slice::<IncomingMessageAction>(&buf[..written]) {
                Ok(IncomingMessageAction::Continue) => {}
                Ok(IncomingMessageAction::ReplaceContent(new_content)) => {
                    match &mut current {
                        IncomingMessage::Create { content, .. }
                        | IncomingMessage::Update { content, .. } => {
                            *content = new_content.clone();
                        }
                        IncomingMessage::Delete { .. } => {}
                    }
                    replaced = Some(new_content);
                }
                Ok(IncomingMessageAction::Suppress) => {
                    suppressed = true;
                }
                Err(_) => {}
            }
        }

        if let Some(content) = replaced {
            IncomingMessageAction::ReplaceContent(content)
        } else if suppressed {
            IncomingMessageAction::Suppress
        } else {
            IncomingMessageAction::Continue
        }
    }

    /// Queries all loaded plugins to see whether a Gateway `MESSAGE_DELETE` frame should be suppressed.
    pub fn should_suppress_message_delete(&self, channel_id: &str, message_id: &str) -> bool {
        let plugins: Vec<Arc<LoadedPlugin>> = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.loaded.values().cloned().collect()
        };
        let ch = StrSlice::from_str(channel_id);
        let id = StrSlice::from_str(message_id);
        for plugin in plugins {
            if (plugin.vtable.should_suppress_message_delete)(&*plugin.host_vtable, ch, id) {
                return true;
            }
        }
        false
    }

    /// Updates a plugin setting, persists it, and notifies the live plugin without holding `self.store`.
    pub fn set_plugin_setting(&self, plugin_id: &str, key: &str, value: SettingValue) {
        let mut config = load_plugin_config(plugin_id);
        config.insert(key.to_owned(), value.clone());
        save_plugin_config(plugin_id, &config);

        if let Ok(json) = serde_json::to_string(&value) {
            let plugin = {
                let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
                store.loaded.get(plugin_id).cloned()
            };
            if let Some(plugin) = plugin {
                (plugin.vtable.on_setting_changed)(
                    &*plugin.host_vtable,
                    StrSlice::from_str(key),
                    StrSlice::from_str(&json),
                );
            }
        }
        self.bump_ui();
    }

    /// Invokes a button action on a live plugin without holding `self.store`.
    pub fn trigger_plugin_action(&self, plugin_id: &str, action_id: &str) {
        let plugin = {
            let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.loaded.get(plugin_id).cloned()
        };
        if let Some(plugin) = plugin {
            (plugin.vtable.on_action)(&*plugin.host_vtable, StrSlice::from_str(action_id));
        }
    }

    /// Returns a UI-friendly snapshot of all discovered plugins and their current setting values.
    pub fn plugin_snapshots(&self) -> Vec<PluginSnapshot> {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for (id, disc) in &store.discovered {
            let loaded = store.loaded.get(id);
            let config = load_plugin_config(id);
            let (name, version, author, description, settings) =
                if let Some(m) = loaded.map(|l| &l.manifest).or(disc.manifest.as_ref()) {
                    (
                        m.name.clone(),
                        m.version.clone(),
                        m.author.clone(),
                        m.description.clone(),
                        m.settings.clone(),
                    )
                } else {
                    (
                        id.clone(),
                        "—".into(),
                        "Unknown".into(),
                        "Failed to read plugin manifest.".into(),
                        Vec::new(),
                    )
                };
            let mut values = HashMap::new();
            for def in &settings {
                let v = config.get(&def.key).cloned().unwrap_or_else(|| match &def.kind {
                    SettingKind::Toggle { default } => SettingValue::Bool(*default),
                    SettingKind::Text { default, .. } => SettingValue::String(default.clone()),
                    SettingKind::Slider { default, .. } => SettingValue::Number(*default),
                    SettingKind::Button { .. } => SettingValue::Bool(false),
                });
                values.insert(def.key.clone(), v);
            }
            out.push(PluginSnapshot {
                id: id.clone(),
                name,
                version,
                author,
                description,
                source_path: disc.source_path.clone(),
                loaded: loaded.is_some(),
                error: disc.error.clone(),
                settings,
                values,
                generation: loaded.map(|l| l.generation).unwrap_or(0),
            });
        }
        out
    }
}

// MARK: - Dynamic library loading

fn open_plugin_library(
    source_path: &Path,
) -> Result<(PluginManifest, PathBuf, u64, Library, &'static PluginVTable)> {
    paths::ensure_dirs();
    let gen_num = GENERATION.fetch_add(1, Ordering::Relaxed);
    let stem = fallback_plugin_id(source_path);
    let cached_path = paths::cache_dir().join(format!("{stem}-gen{gen_num}.{}", paths::PLUGIN_EXT));
    fs::copy(source_path, &cached_path).with_context(|| {
        format!(
            "Could not stage {} to {}",
            source_path.display(),
            cached_path.display()
        )
    })?;

    // SAFETY: Loading a native plugin dynamic library into the process.
    let library = unsafe { Library::new(&cached_path) }
        .with_context(|| format!("dlopen failed for {}", source_path.display()))?;

    let vtable: &'static PluginVTable = unsafe {
        let entry: libloading::Symbol<extern "C" fn() -> *const PluginVTable> = library
            .get(ENTRY_SYMBOL)
            .with_context(|| "Plugin does not export `fenice_plugin_entry`")?;
        let ptr = entry();
        if ptr.is_null() {
            bail!("`fenice_plugin_entry` returned null");
        }
        &*ptr
    };

    if vtable.abi_version != ABI_VERSION {
        bail!(
            "Plugin ABI version mismatch (plugin={}, host={ABI_VERSION})",
            vtable.abi_version
        );
    }

    let manifest_raw = (vtable.manifest_json)();
    let manifest_str = unsafe { manifest_raw.as_str() };
    let manifest: PluginManifest = serde_json::from_str(manifest_str)
        .with_context(|| "Plugin returned invalid manifest JSON")?;
    if manifest.id.trim().is_empty() {
        bail!("Plugin manifest has an empty `id`");
    }

    Ok((manifest, cached_path, gen_num, library, vtable))
}

// MARK: - HostVTable C callbacks

fn make_host_vtable(ctx: *const c_void) -> HostVTable {
    HostVTable {
        abi_version: ABI_VERSION,
        ctx,
        log: host_log,
        show_toast: host_show_toast,
        get_setting_json: host_get_setting_json,
        set_setting_json: host_set_setting_json,
        set_window_title: host_set_window_title,
        set_window_always_on_top: host_set_window_always_on_top,
        set_window_opacity: host_set_window_opacity,
        emit_custom_event: host_emit_custom_event,
        get_info_json: host_get_info_json,
    }
}

unsafe fn ctx_ref<'a>(ctx: *const c_void) -> Option<&'a PluginHostCtx> {
    unsafe { ctx.cast::<PluginHostCtx>().as_ref() }
}

extern "C" fn host_log(ctx: *const c_void, level: u8, msg: StrSlice) {
    if let Some(c) = unsafe { ctx_ref(ctx) } {
        let text = unsafe { msg.as_str() };
        c.runtime
            .log(c.plugin_id.clone(), LogLevel::from_u8(level), text);
    }
}

extern "C" fn host_show_toast(ctx: *const c_void, title: StrSlice, body: StrSlice) {
    if let Some(c) = unsafe { ctx_ref(ctx) } {
        let title = unsafe { title.as_str() };
        let body = unsafe { body.as_str() };
        c.runtime.push_toast(title, body);
    }
}

extern "C" fn host_get_setting_json(
    ctx: *const c_void,
    key: StrSlice,
    out_buf: *mut u8,
    out_cap: usize,
) -> usize {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return 0;
    };
    let key = unsafe { key.as_str() };
    let config = load_plugin_config(&c.plugin_id);
    let Some(val) = config.get(key) else {
        return 0;
    };
    let Ok(json) = serde_json::to_vec(val) else {
        return 0;
    };
    if json.len() > out_cap || out_buf.is_null() {
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(json.as_ptr(), out_buf, json.len());
    }
    json.len()
}

extern "C" fn host_set_setting_json(ctx: *const c_void, key: StrSlice, value_json: StrSlice) {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return;
    };
    let key = unsafe { key.as_str() };
    let raw = unsafe { value_json.as_str() };
    if let Ok(val) = serde_json::from_str::<SettingValue>(raw) {
        let mut config = load_plugin_config(&c.plugin_id);
        config.insert(key.to_owned(), val);
        save_plugin_config(&c.plugin_id, &config);
        c.runtime.bump_ui();
    }
}

extern "C" fn host_set_window_title(ctx: *const c_void, title: StrSlice) {
    if let Some(c) = unsafe { ctx_ref(ctx) } {
        let s = unsafe { title.as_str() };
        let title = if s.is_empty() {
            None
        } else {
            Some(s.to_owned())
        };
        c.runtime.push_window_command(WindowCommand::SetTitle(title));
    }
}

extern "C" fn host_set_window_always_on_top(ctx: *const c_void, enabled: bool) {
    if let Some(c) = unsafe { ctx_ref(ctx) } {
        c.runtime
            .push_window_command(WindowCommand::SetAlwaysOnTop(enabled));
    }
}

extern "C" fn host_set_window_opacity(ctx: *const c_void, opacity: f64) {
    if let Some(c) = unsafe { ctx_ref(ctx) } {
        c.runtime
            .push_window_command(WindowCommand::SetOpacity(opacity.clamp(0.25, 1.0)));
    }
}

extern "C" fn host_emit_custom_event(ctx: *const c_void, name: StrSlice, payload_json: StrSlice) {
    if let Some(c) = unsafe { ctx_ref(ctx) } {
        let name = unsafe { name.as_str() }.to_owned();
        let raw = unsafe { payload_json.as_str() };
        let payload = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
        let event = PluginEvent::Custom {
            source_plugin: c.plugin_id.clone(),
            name,
            payload,
        };
        // Dispatch on a detached thread to avoid re-entrant mutex deadlocks if called from a callback.
        let rt = Arc::clone(&c.runtime);
        std::thread::spawn(move || rt.broadcast_event(&event));
    }
}

extern "C" fn host_get_info_json(ctx: *const c_void, out_buf: *mut u8, out_cap: usize) -> usize {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return 0;
    };
    let info = c.runtime.host_info();
    let Ok(json) = serde_json::to_vec(&info) else {
        return 0;
    };
    if json.len() > out_cap || out_buf.is_null() {
        return 0;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(json.as_ptr(), out_buf, json.len());
    }
    json.len()
}

// MARK: - Persistence & discovery helpers

fn collect_plugin_binaries(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if paths::is_plugin_binary(&path) {
            found.push(path);
        } else if path.is_dir() {
            if let Ok(sub) = fs::read_dir(&path) {
                for sub_entry in sub.flatten() {
                    let sub_path = sub_entry.path();
                    if paths::is_plugin_binary(&sub_path) {
                        found.push(sub_path);
                    }
                }
            }
        }
    }
    found.sort();
    found
}

fn file_stamp(path: &Path) -> Option<(u128, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime, meta.len()))
}

fn fallback_plugin_id(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .trim_start_matches("lib")
        .to_owned()
}

fn load_mod_state() -> ModState {
    fs::read(paths::state_file())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_mod_state(state: &ModState) {
    paths::ensure_dirs();
    if let Ok(bytes) = serde_json::to_vec_pretty(state) {
        let _ = fs::write(paths::state_file(), bytes);
    }
}

fn config_path(plugin_id: &str) -> PathBuf {
    let safe: String = plugin_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    paths::config_dir().join(format!("{safe}.json"))
}

pub fn load_plugin_config(plugin_id: &str) -> HashMap<String, SettingValue> {
    fs::read(config_path(plugin_id))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_plugin_config(plugin_id: &str, config: &HashMap<String, SettingValue>) {
    paths::ensure_dirs();
    if let Ok(bytes) = serde_json::to_vec_pretty(config) {
        let _ = fs::write(config_path(plugin_id), bytes);
    }
}
