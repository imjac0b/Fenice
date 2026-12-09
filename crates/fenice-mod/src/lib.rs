//! Fenice Client Mod entrypoint.
//!
//! When injected into Discord Phoenix (via `LC_LOAD_WEAK_DYLIB` on macOS, `LD_PRELOAD` / `DT_NEEDED`
//! on Linux, or DLL injection on Windows), the dynamic loader automatically invokes [`fenice_mod_boot`].

pub mod host;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native_settings;
pub mod paths;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod proxy;

use std::sync::atomic::{AtomicBool, Ordering};

static BOOTED: AtomicBool = AtomicBool::new(false);

/// Starts the Fenice client mod runtime and native Discord Settings integration.
#[unsafe(no_mangle)]
pub extern "C" fn fenice_mod_boot() {
    if std::env::var_os("FENICE_NO_AUTO_BOOT").is_some() {
        return;
    }
    if BOOTED.swap(true, Ordering::SeqCst) {
        return;
    }

    // Install native GPUI Settings hooks synchronously before Discord's threads start.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    native_settings::install();

    // Boot plugin discovery and hot-loader off the dyld loader lock.
    let _ = std::thread::Builder::new()
        .name("fenice-mod-boot".into())
        .spawn(|| {
            host::runtime().initialize();
        });

    #[cfg(target_os = "macos")]
    macos::start_ui();
}

// macOS dynamic library constructor (`__DATA,__mod_init_func`).
#[cfg(target_os = "macos")]
#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static FENICE_INIT: extern "C" fn() = fenice_mod_boot;

// Linux dynamic library constructor (`.init_array`).
#[cfg(target_os = "linux")]
#[used]
#[unsafe(link_section = ".init_array")]
static FENICE_INIT: extern "C" fn() = fenice_mod_boot;

// Windows DLL entrypoint.
#[cfg(windows)]
#[unsafe(no_mangle)]
pub extern "system" fn DllMain(
    _module: *mut std::ffi::c_void,
    reason: u32,
    _reserved: *mut std::ffi::c_void,
) -> i32 {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason == DLL_PROCESS_ATTACH {
        fenice_mod_boot();
    }
    1
}
