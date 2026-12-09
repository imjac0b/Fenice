//! Stable C ABI and ergonomic Rust SDK for Fenice Discord Phoenix plugins.
//!
//! Plugins compile as dynamic libraries (`cdylib`) and export a single C symbol:
//! `fenice_plugin_entry() -> *const PluginVTable`.
//!
//! Use the [`declare_plugin!`] macro to implement the FFI glue safely.

use std::ffi::c_void;
use std::slice;
use std::str;

use serde::{Deserialize, Serialize};

/// Current plugin ABI version. Host refuses plugins with a mismatched version.
pub const ABI_VERSION: u32 = 3;

/// Symbol name looked up by the Fenice mod loader in every plugin dynamic library.
pub const ENTRY_SYMBOL: &[u8] = b"fenice_plugin_entry\0";

/// Non-owning UTF-8 byte slice safe to pass across the C ABI.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct StrSlice {
    pub ptr: *const u8,
    pub len: usize,
}

impl StrSlice {
    pub const EMPTY: Self = Self {
        ptr: std::ptr::null(),
        len: 0,
    };

    pub fn from_str(s: &str) -> Self {
        Self {
            ptr: s.as_ptr(),
            len: s.len(),
        }
    }

    /// # Safety
    /// `self.ptr` must be valid for `self.len` bytes and point to valid UTF-8.
    pub unsafe fn as_str<'a>(self) -> &'a str {
        if self.ptr.is_null() || self.len == 0 {
            return "";
        }
        let bytes = unsafe { slice::from_raw_parts(self.ptr, self.len) };
        str::from_utf8(bytes).unwrap_or("")
    }
}

/// Log severity levels exposed to plugins.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogLevel {
    Debug = 0,
    Info = 1,
    Warn = 2,
    Error = 3,
}

impl LogLevel {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Debug,
            1 => Self::Info,
            2 => Self::Warn,
            _ => Self::Error,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// Metadata and declarative settings schema returned by a plugin.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    #[serde(default)]
    pub settings: Vec<SettingDef>,
}

/// Declarative setting definition rendered natively inside Discord Settings -> Fenice.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SettingDef {
    pub key: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    pub kind: SettingKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SettingKind {
    Toggle {
        default: bool,
    },
    Text {
        default: String,
        #[serde(default)]
        placeholder: String,
    },
    Slider {
        min: f64,
        max: f64,
        step: f64,
        default: f64,
        #[serde(default)]
        unit: String,
    },
    Button {
        button_label: String,
    },
}

/// Runtime value of a plugin setting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SettingValue {
    Bool(bool),
    Number(f64),
    String(String),
}

/// Events broadcast by the Fenice client mod to all loaded plugins.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginEvent {
    /// Discord Phoenix main window gained or lost focus.
    WindowFocusChanged { focused: bool },
    /// Discord User Settings view opened or closed.
    SettingsVisibilityChanged { open: bool },
    /// Fenice Settings section became active or inactive.
    FeniceSectionChanged { active: bool },
    /// Another plugin was hot-loaded.
    PluginLoaded { plugin_id: String, name: String },
    /// Another plugin was hot-unloaded.
    PluginUnloaded { plugin_id: String },
    /// Custom inter-plugin event emitted via `Host::emit_custom_event`.
    Custom {
        source_plugin: String,
        name: String,
        payload: serde_json::Value,
    },
    /// A Discord message arrived over the Gateway (`MESSAGE_CREATE`).
    MessageCreated {
        id: String,
        channel_id: String,
        guild_id: Option<String>,
        author_id: String,
        author_name: String,
        content: String,
        nonce: Option<String>,
        timestamp: String,
    },
    /// A Discord message was edited (`MESSAGE_UPDATE`).
    MessageUpdated {
        id: String,
        channel_id: String,
        content: Option<String>,
        edited_timestamp: Option<String>,
    },
    /// A Discord message was deleted (`MESSAGE_DELETE` / `MESSAGE_DELETE_BULK`).
    MessageDeleted {
        id: String,
        channel_id: String,
        suppressed: bool,
    },
    /// An outgoing Discord REST `POST /channels/{id}/messages` completed.
    MessageSent {
        channel_id: String,
        content: String,
        nonce: Option<String>,
        http_latency_ms: u64,
        status: u16,
    },
    /// A Discord Gateway heartbeat ACK (`op: 11`) round-trip measurement.
    GatewayLatency { rtt_ms: u64 },
}

/// Outgoing Discord message intercepted before sending to the REST API.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutgoingMessage {
    pub channel_id: String,
    pub content: String,
    #[serde(default)]
    pub nonce: Option<String>,
}

/// Action returned by `FenicePlugin::on_before_send_message`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "action", content = "data", rename_all = "snake_case")]
pub enum OutgoingMessageAction {
    /// Leave the message unchanged.
    #[default]
    Continue,
    /// Replace the message content with a new string.
    Replace(String),
    /// Split the message into multiple sequential messages.
    Split(Vec<String>),
    /// Cancel sending this message.
    Cancel,
}

/// Incoming Discord Gateway message event delivered to `FenicePlugin::on_incoming_message`
/// before it is rendered by Discord Phoenix.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IncomingMessage {
    Create {
        id: String,
        channel_id: String,
        author_id: String,
        author_name: String,
        content: String,
        #[serde(default)]
        nonce: Option<String>,
    },
    Update {
        id: String,
        channel_id: String,
        content: String,
    },
    Delete {
        id: String,
        channel_id: String,
    },
}

/// Action returned by `FenicePlugin::on_incoming_message` to customize how a message is
/// displayed client-side inside Discord Phoenix.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "action", content = "data", rename_all = "snake_case")]
pub enum IncomingMessageAction {
    /// Leave the incoming Gateway frame untouched.
    #[default]
    Continue,
    /// Rewrite the message's client-side `content` (for `Delete`, converts the frame into a
    /// client-side `MESSAGE_UPDATE` showing the rewritten content in place).
    ReplaceContent(String),
    /// Suppress a `Delete` frame without modifying the message content.
    Suppress,
}

/// Snapshot of host runtime information.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HostInfo {
    pub fenice_mod_version: String,
    pub platform: String,
    pub loaded_plugins: usize,
    pub plugins_dir: String,
}

/// C ABI vtable provided by the Fenice host to each plugin.
#[repr(C)]
pub struct HostVTable {
    pub abi_version: u32,
    pub ctx: *const c_void,
    pub log: extern "C" fn(ctx: *const c_void, level: u8, msg: StrSlice),
    pub show_toast: extern "C" fn(ctx: *const c_void, title: StrSlice, body: StrSlice),
    pub get_setting_json:
        extern "C" fn(ctx: *const c_void, key: StrSlice, out_buf: *mut u8, out_cap: usize) -> usize,
    pub set_setting_json: extern "C" fn(ctx: *const c_void, key: StrSlice, value_json: StrSlice),
    pub set_window_title: extern "C" fn(ctx: *const c_void, title: StrSlice),
    pub set_window_always_on_top: extern "C" fn(ctx: *const c_void, enabled: bool),
    pub set_window_opacity: extern "C" fn(ctx: *const c_void, opacity: f64),
    pub emit_custom_event:
        extern "C" fn(ctx: *const c_void, name: StrSlice, payload_json: StrSlice),
    pub get_info_json:
        extern "C" fn(ctx: *const c_void, out_buf: *mut u8, out_cap: usize) -> usize,
}

/// C ABI vtable exported by every plugin.
#[repr(C)]
pub struct PluginVTable {
    pub abi_version: u32,
    pub manifest_json: extern "C" fn() -> StrSlice,
    pub on_load: extern "C" fn(host: *const HostVTable) -> i32,
    pub on_unload: extern "C" fn(host: *const HostVTable),
    pub on_event: extern "C" fn(host: *const HostVTable, event_json: StrSlice),
    pub on_setting_changed:
        extern "C" fn(host: *const HostVTable, key: StrSlice, value_json: StrSlice),
    pub on_action: extern "C" fn(host: *const HostVTable, action_id: StrSlice),
    pub on_before_send_message: extern "C" fn(
        host: *const HostVTable,
        msg_json: StrSlice,
        out_buf: *mut u8,
        out_cap: usize,
    ) -> usize,
    pub on_incoming_message: extern "C" fn(
        host: *const HostVTable,
        msg_json: StrSlice,
        out_buf: *mut u8,
        out_cap: usize,
    ) -> usize,
    pub should_suppress_message_delete:
        extern "C" fn(host: *const HostVTable, channel_id: StrSlice, message_id: StrSlice) -> bool,
}

// SAFETY: HostVTable contains function pointers and an opaque thread-safe host context pointer.
unsafe impl Send for HostVTable {}
unsafe impl Sync for HostVTable {}
unsafe impl Send for PluginVTable {}
unsafe impl Sync for PluginVTable {}

/// Safe, ergonomic wrapper around [`HostVTable`] passed to plugin callbacks.
pub struct Host<'a> {
    vtable: &'a HostVTable,
}

impl<'a> Host<'a> {
    /// # Safety
    /// `ptr` must be a valid non-null pointer to a [`HostVTable`] for the duration of `'a`.
    pub unsafe fn from_raw(ptr: *const HostVTable) -> Option<Self> {
        let vtable = unsafe { ptr.as_ref()? };
        if vtable.abi_version != ABI_VERSION {
            return None;
        }
        Some(Self { vtable })
    }

    pub fn log(&self, level: LogLevel, message: impl AsRef<str>) {
        (self.vtable.log)(
            self.vtable.ctx,
            level as u8,
            StrSlice::from_str(message.as_ref()),
        );
    }

    pub fn info_log(&self, message: impl AsRef<str>) {
        self.log(LogLevel::Info, message);
    }

    pub fn warn_log(&self, message: impl AsRef<str>) {
        self.log(LogLevel::Warn, message);
    }

    pub fn error_log(&self, message: impl AsRef<str>) {
        self.log(LogLevel::Error, message);
    }

    pub fn toast(&self, title: impl AsRef<str>, body: impl AsRef<str>) {
        (self.vtable.show_toast)(
            self.vtable.ctx,
            StrSlice::from_str(title.as_ref()),
            StrSlice::from_str(body.as_ref()),
        );
    }

    pub fn get_setting(&self, key: &str) -> Option<SettingValue> {
        let mut buf = vec![0u8; 8192];
        let written = (self.vtable.get_setting_json)(
            self.vtable.ctx,
            StrSlice::from_str(key),
            buf.as_mut_ptr(),
            buf.len(),
        );
        if written == 0 || written > buf.len() {
            return None;
        }
        serde_json::from_slice(&buf[..written]).ok()
    }

    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        match self.get_setting(key) {
            Some(SettingValue::Bool(b)) => b,
            _ => default,
        }
    }

    pub fn get_f64(&self, key: &str, default: f64) -> f64 {
        match self.get_setting(key) {
            Some(SettingValue::Number(n)) => n,
            _ => default,
        }
    }

    pub fn get_string(&self, key: &str, default: &str) -> String {
        match self.get_setting(key) {
            Some(SettingValue::String(s)) => s,
            _ => default.to_owned(),
        }
    }

    pub fn set_setting(&self, key: &str, value: &SettingValue) {
        if let Ok(json) = serde_json::to_string(value) {
            (self.vtable.set_setting_json)(
                self.vtable.ctx,
                StrSlice::from_str(key),
                StrSlice::from_str(&json),
            );
        }
    }

    pub fn set_window_title(&self, title: impl AsRef<str>) {
        (self.vtable.set_window_title)(self.vtable.ctx, StrSlice::from_str(title.as_ref()));
    }

    pub fn reset_window_title(&self) {
        (self.vtable.set_window_title)(self.vtable.ctx, StrSlice::EMPTY);
    }

    pub fn set_window_always_on_top(&self, enabled: bool) {
        (self.vtable.set_window_always_on_top)(self.vtable.ctx, enabled);
    }

    pub fn set_window_opacity(&self, opacity: f64) {
        (self.vtable.set_window_opacity)(self.vtable.ctx, opacity.clamp(0.25, 1.0));
    }

    pub fn emit_custom_event(&self, name: &str, payload: &serde_json::Value) {
        if let Ok(json) = serde_json::to_string(payload) {
            (self.vtable.emit_custom_event)(
                self.vtable.ctx,
                StrSlice::from_str(name),
                StrSlice::from_str(&json),
            );
        }
    }

    pub fn info(&self) -> HostInfo {
        let mut buf = vec![0u8; 4096];
        let written = (self.vtable.get_info_json)(self.vtable.ctx, buf.as_mut_ptr(), buf.len());
        if written == 0 || written > buf.len() {
            return HostInfo::default();
        }
        serde_json::from_slice(&buf[..written]).unwrap_or_default()
    }
}

/// Trait implemented by Rust plugins for Fenice.
pub trait FenicePlugin: Default + Send + 'static {
    fn manifest(&self) -> PluginManifest;

    fn on_load(&mut self, _host: &Host) -> Result<(), String> {
        Ok(())
    }

    fn on_unload(&mut self, _host: &Host) {}

    fn on_event(&mut self, _host: &Host, _event: &PluginEvent) {}

    fn on_setting_changed(&mut self, _host: &Host, _key: &str, _value: &SettingValue) {}

    fn on_action(&mut self, _host: &Host, _action_id: &str) {}

    /// Called before an outgoing Discord message is sent. Return `Replace`, `Split`, or `Cancel`
    /// to modify or intercept it.
    fn on_before_send_message(
        &mut self,
        _host: &Host,
        _msg: &OutgoingMessage,
    ) -> OutgoingMessageAction {
        OutgoingMessageAction::Continue
    }

    /// Called before an incoming Discord Gateway message (`Create`, `Update`, or `Delete`) is
    /// forwarded to Discord Phoenix. Return `ReplaceContent` to annotate or restyle the message
    /// client-side inside Discord's chat UI, or `Suppress` to keep a deleted message.
    fn on_incoming_message(
        &mut self,
        _host: &Host,
        _msg: &IncomingMessage,
    ) -> IncomingMessageAction {
        IncomingMessageAction::Continue
    }

    /// Called when a `MESSAGE_DELETE` / `MESSAGE_DELETE_BULK` frame arrives from the Gateway.
    /// Return `true` to suppress the delete frame so the message remains visible in Discord.
    fn should_suppress_message_delete(
        &mut self,
        _host: &Host,
        _channel_id: &str,
        _message_id: &str,
    ) -> bool {
        false
    }
}

#[doc(hidden)]
pub mod __private {
    pub use serde_json;
    pub use std::panic::{AssertUnwindSafe, catch_unwind};
    pub use std::sync::{Mutex, OnceLock};
}

/// Exports the C ABI entrypoint for a [`FenicePlugin`] implementation.
#[macro_export]
macro_rules! declare_plugin {
    ($plugin_ty:ty) => {
        static __FENICE_PLUGIN: $crate::__private::OnceLock<
            $crate::__private::Mutex<$plugin_ty>,
        > = $crate::__private::OnceLock::new();
        static __FENICE_MANIFEST_JSON: $crate::__private::OnceLock<String> =
            $crate::__private::OnceLock::new();

        fn __fenice_instance() -> &'static $crate::__private::Mutex<$plugin_ty> {
            __FENICE_PLUGIN.get_or_init(|| $crate::__private::Mutex::new(<$plugin_ty>::default()))
        }

        extern "C" fn __fenice_manifest_json() -> $crate::StrSlice {
            let json = __FENICE_MANIFEST_JSON.get_or_init(|| {
                let guard = __fenice_instance().lock().unwrap_or_else(|e| e.into_inner());
                let manifest = <$plugin_ty as $crate::FenicePlugin>::manifest(&*guard);
                $crate::__private::serde_json::to_string(&manifest).unwrap_or_default()
            });
            $crate::StrSlice::from_str(json)
        }

        extern "C" fn __fenice_on_load(host: *const $crate::HostVTable) -> i32 {
            let result = $crate::__private::catch_unwind($crate::__private::AssertUnwindSafe(
                || {
                    let Some(host) = (unsafe { $crate::Host::from_raw(host) }) else {
                        return -1;
                    };
                    let mut guard = __fenice_instance().lock().unwrap_or_else(|e| e.into_inner());
                    match <$plugin_ty as $crate::FenicePlugin>::on_load(&mut *guard, &host) {
                        Ok(()) => 0,
                        Err(err) => {
                            host.error_log(format!("on_load failed: {err}"));
                            1
                        }
                    }
                },
            ));
            result.unwrap_or(-2)
        }

        extern "C" fn __fenice_on_unload(host: *const $crate::HostVTable) {
            let _ = $crate::__private::catch_unwind($crate::__private::AssertUnwindSafe(|| {
                if let Some(host) = (unsafe { $crate::Host::from_raw(host) }) {
                    let mut guard = __fenice_instance().lock().unwrap_or_else(|e| e.into_inner());
                    <$plugin_ty as $crate::FenicePlugin>::on_unload(&mut *guard, &host);
                }
            }));
        }

        extern "C" fn __fenice_on_event(
            host: *const $crate::HostVTable,
            event_json: $crate::StrSlice,
        ) {
            let _ = $crate::__private::catch_unwind($crate::__private::AssertUnwindSafe(|| {
                let Some(host) = (unsafe { $crate::Host::from_raw(host) }) else {
                    return;
                };
                let raw = unsafe { event_json.as_str() };
                if let Ok(event) = $crate::__private::serde_json::from_str::<$crate::PluginEvent>(raw)
                {
                    let mut guard = __fenice_instance().lock().unwrap_or_else(|e| e.into_inner());
                    <$plugin_ty as $crate::FenicePlugin>::on_event(&mut *guard, &host, &event);
                }
            }));
        }

        extern "C" fn __fenice_on_setting_changed(
            host: *const $crate::HostVTable,
            key: $crate::StrSlice,
            value_json: $crate::StrSlice,
        ) {
            let _ = $crate::__private::catch_unwind($crate::__private::AssertUnwindSafe(|| {
                let Some(host) = (unsafe { $crate::Host::from_raw(host) }) else {
                    return;
                };
                let key = unsafe { key.as_str() };
                let raw = unsafe { value_json.as_str() };
                if let Ok(value) =
                    $crate::__private::serde_json::from_str::<$crate::SettingValue>(raw)
                {
                    let mut guard = __fenice_instance().lock().unwrap_or_else(|e| e.into_inner());
                    <$plugin_ty as $crate::FenicePlugin>::on_setting_changed(
                        &mut *guard,
                        &host,
                        key,
                        &value,
                    );
                }
            }));
        }

        extern "C" fn __fenice_on_action(
            host: *const $crate::HostVTable,
            action_id: $crate::StrSlice,
        ) {
            let _ = $crate::__private::catch_unwind($crate::__private::AssertUnwindSafe(|| {
                let Some(host) = (unsafe { $crate::Host::from_raw(host) }) else {
                    return;
                };
                let action_id = unsafe { action_id.as_str() };
                let mut guard = __fenice_instance().lock().unwrap_or_else(|e| e.into_inner());
                <$plugin_ty as $crate::FenicePlugin>::on_action(&mut *guard, &host, action_id);
            }));
        }

        extern "C" fn __fenice_on_before_send_message(
            host: *const $crate::HostVTable,
            msg_json: $crate::StrSlice,
            out_buf: *mut u8,
            out_cap: usize,
        ) -> usize {
            let result = $crate::__private::catch_unwind($crate::__private::AssertUnwindSafe(|| {
                let Some(host) = (unsafe { $crate::Host::from_raw(host) }) else {
                    return 0;
                };
                let raw = unsafe { msg_json.as_str() };
                let Ok(msg) = $crate::__private::serde_json::from_str::<$crate::OutgoingMessage>(raw)
                else {
                    return 0;
                };
                let mut guard = __fenice_instance().lock().unwrap_or_else(|e| e.into_inner());
                let action = <$plugin_ty as $crate::FenicePlugin>::on_before_send_message(
                    &mut *guard,
                    &host,
                    &msg,
                );
                if matches!(action, $crate::OutgoingMessageAction::Continue) {
                    return 0;
                }
                let Ok(bytes) = $crate::__private::serde_json::to_vec(&action) else {
                    return 0;
                };
                if bytes.is_empty() || out_buf.is_null() || out_cap < bytes.len() {
                    return 0;
                }
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
                }
                bytes.len()
            }));
            result.unwrap_or(0)
        }

        extern "C" fn __fenice_on_incoming_message(
            host: *const $crate::HostVTable,
            msg_json: $crate::StrSlice,
            out_buf: *mut u8,
            out_cap: usize,
        ) -> usize {
            let result = $crate::__private::catch_unwind($crate::__private::AssertUnwindSafe(|| {
                let Some(host) = (unsafe { $crate::Host::from_raw(host) }) else {
                    return 0;
                };
                let raw = unsafe { msg_json.as_str() };
                let Ok(msg) = $crate::__private::serde_json::from_str::<$crate::IncomingMessage>(raw)
                else {
                    return 0;
                };
                let mut guard = __fenice_instance().lock().unwrap_or_else(|e| e.into_inner());
                let action = <$plugin_ty as $crate::FenicePlugin>::on_incoming_message(
                    &mut *guard,
                    &host,
                    &msg,
                );
                if matches!(action, $crate::IncomingMessageAction::Continue) {
                    return 0;
                }
                let Ok(bytes) = $crate::__private::serde_json::to_vec(&action) else {
                    return 0;
                };
                if bytes.is_empty() || out_buf.is_null() || out_cap < bytes.len() {
                    return 0;
                }
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
                }
                bytes.len()
            }));
            result.unwrap_or(0)
        }

        extern "C" fn __fenice_should_suppress_message_delete(
            host: *const $crate::HostVTable,
            channel_id: $crate::StrSlice,
            message_id: $crate::StrSlice,
        ) -> bool {
            let result = $crate::__private::catch_unwind($crate::__private::AssertUnwindSafe(|| {
                let Some(host) = (unsafe { $crate::Host::from_raw(host) }) else {
                    return false;
                };
                let channel_id = unsafe { channel_id.as_str() };
                let message_id = unsafe { message_id.as_str() };
                let mut guard = __fenice_instance().lock().unwrap_or_else(|e| e.into_inner());
                <$plugin_ty as $crate::FenicePlugin>::should_suppress_message_delete(
                    &mut *guard,
                    &host,
                    channel_id,
                    message_id,
                )
            }));
            result.unwrap_or(false)
        }

        static __FENICE_VTABLE: $crate::PluginVTable = $crate::PluginVTable {
            abi_version: $crate::ABI_VERSION,
            manifest_json: __fenice_manifest_json,
            on_load: __fenice_on_load,
            on_unload: __fenice_on_unload,
            on_event: __fenice_on_event,
            on_setting_changed: __fenice_on_setting_changed,
            on_action: __fenice_on_action,
            on_before_send_message: __fenice_on_before_send_message,
            on_incoming_message: __fenice_on_incoming_message,
            should_suppress_message_delete: __fenice_should_suppress_message_delete,
        };

        #[unsafe(no_mangle)]
        pub extern "C" fn fenice_plugin_entry() -> *const $crate::PluginVTable {
            &__FENICE_VTABLE
        }
    };
}
