//! Filesystem paths for the Fenice client mod, plugins, config, and hot-reload cache.

use std::fs;
use std::path::{Path, PathBuf};

pub const PLUGIN_EXT: &str = if cfg!(target_os = "macos") {
    "dylib"
} else if cfg!(windows) {
    "dll"
} else {
    "so"
};

/// Base Fenice data directory (`~/Library/Application Support/Fenice` on macOS).
/// Can be overridden with `FENICE_DATA_DIR` for isolated testing or portable setups.
pub fn data_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("FENICE_DATA_DIR")
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("Fenice")
}

/// Directory where users drop `.dylib` / `.so` / `.dll` plugins.
pub fn plugins_dir() -> PathBuf {
    data_dir().join("plugins")
}

/// Directory storing per-plugin JSON configuration files.
pub fn config_dir() -> PathBuf {
    data_dir().join("config")
}

/// Temporary staging directory for versioned hot-reload plugin copies.
pub fn cache_dir() -> PathBuf {
    data_dir().join("plugin_cache")
}

/// Persisted enabled/disabled state and mod preferences.
pub fn state_file() -> PathBuf {
    data_dir().join("mod_state.json")
}

/// Log file written by the Fenice client mod.
pub fn log_file() -> PathBuf {
    data_dir().join("fenice-mod.log")
}

/// Ensures all Fenice runtime directories exist.
pub fn ensure_dirs() {
    let _ = fs::create_dir_all(plugins_dir());
    let _ = fs::create_dir_all(config_dir());
    let _ = fs::create_dir_all(cache_dir());
}

/// Returns true if `path` looks like a loadable Fenice plugin binary.
pub fn is_plugin_binary(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(PLUGIN_EXT))
}
