//! Installs and injects the Fenice Client Mod (`libfenice_mod`) and starter plugins into Discord Phoenix.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow};

pub const MOD_DYLIB_NAME: &str = if cfg!(target_os = "macos") {
    "libfenice_mod.dylib"
} else if cfg!(windows) {
    "fenice_mod.dll"
} else {
    "libfenice_mod.so"
};

#[cfg(target_os = "macos")]
const DYLIB_LOAD_PATH: &str = "@executable_path/../Frameworks/libfenice_mod.dylib";

const STARTER_PLUGINS: &[&str] = if cfg!(target_os = "macos") {
    &[
        "libwindow_tweaks.dylib",
        "libevent_logger.dylib",
        "libmessage_logger.dylib",
        "libmessage_latency.dylib",
        "libsplit_large_messages.dylib",
        "libfix_vg.dylib",
    ]
} else if cfg!(windows) {
    &[
        "window_tweaks.dll",
        "event_logger.dll",
        "message_logger.dll",
        "message_latency.dll",
        "split_large_messages.dll",
        "fix_vg.dll",
    ]
} else {
    &[
        "libwindow_tweaks.so",
        "libevent_logger.so",
        "libmessage_logger.so",
        "libmessage_latency.so",
        "libsplit_large_messages.so",
        "libfix_vg.so",
    ]
};

/// Directory where Fenice plugins live (`~/Library/Application Support/Fenice/plugins` on macOS).
pub fn plugins_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("Fenice")
        .join("plugins")
}

/// Opens the Fenice plugins directory in the OS file manager, creating it if needed.
pub fn open_plugins_dir() -> Result<()> {
    let dir = plugins_dir();
    fs::create_dir_all(&dir)?;
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/open").arg(&dir).spawn()?;
    }
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe").arg(&dir).spawn()?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open").arg(&dir).spawn()?;
    }
    Ok(())
}

/// Searches standard bundle and Cargo build locations for a compiled artifact (mod dylib or starter plugin).
fn find_artifact(filename: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(filename));
            candidates.push(dir.join("plugins").join(filename));
            // macOS Fenice.app/Contents/MacOS/Fenice -> ../Resources/ or ../Frameworks/
            if let Some(contents) = dir.parent() {
                candidates.push(contents.join("Resources").join(filename));
                candidates.push(contents.join("Resources").join("plugins").join(filename));
                candidates.push(contents.join("Frameworks").join(filename));
            }
        }
    }
    // Development fallbacks when running via `cargo run`.
    candidates.push(PathBuf::from("target/release").join(filename));
    candidates.push(PathBuf::from("target/debug").join(filename));
    candidates.into_iter().find(|p| p.is_file())
}

/// Copies any bundled starter plugins into the user's plugins directory if not already installed.
pub fn install_starter_plugins() -> usize {
    let dir = plugins_dir();
    if fs::create_dir_all(&dir).is_err() {
        return 0;
    }
    let mut installed = 0;
    for name in STARTER_PLUGINS {
        let dest = dir.join(name);
        if dest.exists() {
            continue;
        }
        if let Some(src) = find_artifact(name)
            && fs::copy(&src, &dest).is_ok()
        {
            #[cfg(target_os = "macos")]
            let _ = crate::sign::sign_dylib(&dest);
            installed += 1;
        }
    }
    installed
}

/// Returns how many plugin binaries are currently in the user's plugins directory.
pub fn installed_plugin_count() -> usize {
    let Ok(entries) = fs::read_dir(plugins_dir()) else {
        return 0;
    };
    let ext = if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(windows) {
        "dll"
    } else {
        "so"
    };
    entries
        .flatten()
        .filter(|e| {
            let p = e.path();
            p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case(ext))
        })
        .count()
}

/// Returns true if `phoenix_path` already has the Fenice client mod injected.
pub fn is_injected(phoenix_path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let dylib = phoenix_path.join("Contents/Frameworks").join(MOD_DYLIB_NAME);
        if !dylib.is_file() {
            return false;
        }
        let Some(exe) = macos_host_executable(phoenix_path) else {
            return false;
        };
        // Read just the first 64 KB (Mach-O header + load commands) instead of the entire 340 MB binary.
        let Ok(mut file) = fs::File::open(&exe) else {
            return false;
        };
        let mut header = vec![0u8; 65536];
        let Ok(n) = std::io::Read::read(&mut file, &mut header) else {
            return false;
        };
        crate::patch::macho::has_dylib(&header[..n], DYLIB_LOAD_PATH)
    }
    #[cfg(not(target_os = "macos"))]
    {
        phoenix_path.join(MOD_DYLIB_NAME).is_file()
    }
}

/// Injects `libfenice_mod` into a staged bundle (before re-signing and moving into place).
pub fn inject_staged(phoenix_path: &Path) -> Result<()> {
    let mod_src = find_artifact(MOD_DYLIB_NAME).ok_or_else(|| {
        anyhow!(
            "Could not find {MOD_DYLIB_NAME}. Build the workspace with `cargo build --workspace` first."
        )
    })?;

    #[cfg(target_os = "macos")]
    {
        let frameworks = phoenix_path.join("Contents/Frameworks");
        fs::create_dir_all(&frameworks)?;
        let dylib_dest = frameworks.join(MOD_DYLIB_NAME);
        fs::copy(&mod_src, &dylib_dest)
            .with_context(|| format!("Could not copy {MOD_DYLIB_NAME} into Phoenix."))?;
        crate::sign::sign_dylib(&dylib_dest)?;

        let exe = macos_host_executable(phoenix_path)
            .ok_or_else(|| anyhow!("Could not locate Phoenix host executable inside bundle."))?;
        let mut bytes = fs::read(&exe)?;
        if crate::patch::macho::inject_dylib(&mut bytes, DYLIB_LOAD_PATH)? {
            fs::write(&exe, &bytes)?;
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let dylib_dest = phoenix_path.join(MOD_DYLIB_NAME);
        fs::copy(&mod_src, &dylib_dest)
            .with_context(|| format!("Could not copy {MOD_DYLIB_NAME} into Phoenix."))?;
    }

    install_starter_plugins();
    Ok(())
}

/// Injects the Fenice client mod into an already-installed Discord Phoenix copy (quitting and re-signing it).
pub fn inject_installed(phoenix_path: &Path) -> Result<()> {
    crate::platform::quit_running(phoenix_path)?;
    inject_staged(phoenix_path)?;
    #[cfg(target_os = "macos")]
    crate::sign::resign(phoenix_path)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_host_executable(bundle: &Path) -> Option<PathBuf> {
    let macos = bundle.join("Contents/MacOS");
    for name in ["Discord Development", "Discord"] {
        let candidate = macos.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
