//! Everything that differs between macOS and Windows: where Phoenix lives, how to open it, and
//! how to tell which CPU this is.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    Arm64,
    X64,
}

impl Arch {
    /// The name Discord's update server uses.
    pub fn name(self) -> &'static str {
        match self {
            Arch::Arm64 => "arm64",
            Arch::X64 => "x64",
        }
    }

    pub fn label(self) -> &'static str {
        match (self, cfg!(target_os = "macos")) {
            (Arch::Arm64, true) => "Apple silicon",
            (Arch::X64, true) => "Intel",
            (Arch::Arm64, false) => "ARM64",
            (Arch::X64, false) => "x64",
        }
    }
}

/// The platform name in Discord's Phoenix manifest.
pub const MANIFEST_PLATFORM: &str = if cfg!(target_os = "macos") {
    "osx"
} else if cfg!(target_os = "linux") {
    "linux"
} else {
    "win"
};

/// The Phoenix host executables inside the package's `files/` tree, either of which may be present.
pub const EXECUTABLES: &[&str] = if cfg!(target_os = "macos") {
    &[
        "Discord Development.app/Contents/MacOS/Discord Development",
        "Discord Phoenix.app/Contents/MacOS/Discord",
    ]
} else if cfg!(target_os = "linux") {
    &["bin/DiscordDevelopment", "bin/discord-phoenix"]
} else {
    &["DiscordDevelopment.exe", "Discord.exe"]
};

/// The real CPU, even when Fenice itself runs under Rosetta or x64 emulation.
pub fn host_arch() -> Arch {
    #[cfg(target_os = "macos")]
    {
        let mut value: i32 = 0;
        let mut size = std::mem::size_of::<i32>();
        // SAFETY: the name is NUL-terminated and `value`/`size` describe a valid i32 buffer.
        let found = unsafe {
            libc::sysctlbyname(
                c"hw.optional.arm64".as_ptr(),
                (&mut value as *mut i32).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } == 0;
        if found && value == 1 { Arch::Arm64 } else { Arch::X64 }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
        // IsWow64Process2 reports the native CPU even when Fenice runs under x64 emulation.
        let (mut process, mut native) = (0u16, 0u16);
        // SAFETY: both out-pointers are valid u16s and the pseudo-handle needs no closing.
        let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } != 0;
        match (ok, native) {
            (true, 0xAA64) => Arch::Arm64,
            (true, _) => Arch::X64,
            (false, _) if cfg!(target_arch = "aarch64") => Arch::Arm64,
            (false, _) => Arch::X64,
        }
    }
    #[cfg(target_os = "linux")]
    {
        if cfg!(target_arch = "aarch64") { Arch::Arm64 } else { Arch::X64 }
    }
}

// MARK: - Install locations

#[cfg(target_os = "macos")]
pub fn applications() -> PathBuf {
    PathBuf::from("/Applications")
}

/// Where Fenice installs Phoenix on Windows: a per-user folder, so no administrator rights are needed.
#[cfg(windows)]
pub fn install_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from(r"C:\Users\Public"))
        .join("Programs")
        .join("Discord Phoenix")
}

/// Where Fenice installs Phoenix on Linux: a per-user folder under `~/.local/share`.
#[cfg(target_os = "linux")]
pub fn install_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("discord-phoenix")
}

/// Candidate install paths, the first one that exists counts as installed.
pub fn installed_candidates() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        ["Discord Development.app", "Discord Phoenix.app"]
            .iter()
            .map(|name| applications().join(name))
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        vec![install_dir()]
    }
}

pub fn is_installed(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        path.is_dir()
    }
    #[cfg(not(target_os = "macos"))]
    {
        main_executable(path).is_some()
    }
}

/// A version for an install Fenice did not record, read from the app itself.
pub fn foreign_version(path: &Path) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let info = plist::Value::from_file(path.join("Contents/Info.plist")).ok()?;
        info.as_dictionary()?
            .get("CFBundleShortVersionString")?
            .as_string()
            .map(str::to_owned)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        None
    }
}

#[cfg(not(target_os = "macos"))]
fn main_executable(dir: &Path) -> Option<PathBuf> {
    EXECUTABLES.iter().map(|name| dir.join(name)).find(|path| path.is_file())
}

// MARK: - Actions

pub fn open(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("/usr/bin/open").arg(path).spawn()?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let exe = main_executable(path).context("Phoenix's executable is missing.")?;
        Command::new(&exe).current_dir(path).spawn()?;
    }
    Ok(())
}

pub fn reveal(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("/usr/bin/open").arg("-R").arg(path).spawn()?;
    }
    #[cfg(windows)]
    {
        let target = main_executable(path).unwrap_or_else(|| path.to_path_buf());
        let mut select = std::ffi::OsString::from("/select,");
        select.push(target);
        Command::new("explorer.exe").arg(select).spawn()?;
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open").arg(path).spawn()?;
    }
    Ok(())
}

/// Quits every process whose executable lives inside `path`, waiting up to 15 seconds.
pub fn quit_running(path: &Path) -> Result<()> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System, UpdateKind};

    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let refresh = ProcessRefreshKind::nothing().with_exe(UpdateKind::Always);
    let mut system = System::new_with_specifics(RefreshKind::nothing().with_processes(refresh));
    let running = |system: &System| -> Vec<sysinfo::Pid> {
        system
            .processes()
            .iter()
            .filter(|(_, process)| process.exe().is_some_and(|exe| exe.starts_with(&target)))
            .map(|(pid, _)| *pid)
            .collect()
    };

    let pids = running(&system);
    if pids.is_empty() {
        return Ok(());
    }
    for pid in &pids {
        if let Some(process) = system.process(*pid) {
            // SIGTERM lets the app quit cleanly on macOS; Windows has only a hard kill.
            if process.kill_with(sysinfo::Signal::Term).is_none() {
                process.kill();
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, refresh);
        if running(&system).is_empty() {
            return Ok(());
        }
    }
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    bail!("{name} is still running. Quit it and try again.")
}

/// Adds a Start Menu shortcut so Phoenix can be found like any other app.
#[cfg(windows)]
pub fn create_shortcut(install: &Path) -> Result<()> {
    let exe = main_executable(install).context("Phoenix's executable is missing.")?;
    let programs = dirs::data_dir()
        .context("No roaming AppData folder.")?
        .join(r"Microsoft\Windows\Start Menu\Programs");
    let link = programs.join("Discord Phoenix.lnk");
    let quote = |path: &Path| path.display().to_string().replace('\'', "''");
    let script = format!(
        "$s = (New-Object -ComObject WScript.Shell).CreateShortcut('{}'); \
         $s.TargetPath = '{}'; $s.WorkingDirectory = '{}'; $s.Save()",
        quote(&link),
        quote(&exe),
        quote(install),
    );
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    if !status.success() {
        bail!("Could not create the Start Menu shortcut.");
    }
    Ok(())
}

/// Adds a `.desktop` entry so Phoenix appears in Linux application launchers.
#[cfg(target_os = "linux")]
pub fn create_desktop_entry(install: &Path) -> Result<()> {
    let exe = main_executable(install).context("Phoenix's executable is missing.")?;
    let apps = dirs::data_local_dir()
        .context("No local data folder.")?
        .join("applications");
    std::fs::create_dir_all(&apps)?;
    let entry = format!(
        "[Desktop Entry]\nType=Application\nName=Discord Phoenix\nExec=\"{}\"\nPath={}\nCategories=Network;InstantMessaging;\n",
        exe.display(),
        install.display(),
    );
    std::fs::write(apps.join("discord-phoenix.desktop"), entry)?;
    Ok(())
}

// MARK: - Install record

fn record_path() -> Option<PathBuf> {
    Some(dirs::data_local_dir()?.join("Fenice").join("installed.json"))
}

/// The Phoenix version Fenice installed at each path.
pub fn recorded_versions() -> HashMap<String, String> {
    record_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

pub fn record_version(version: &str, paths: &[PathBuf]) -> Result<()> {
    let mut versions = recorded_versions();
    for path in paths {
        versions.insert(path.display().to_string(), version.to_owned());
    }
    let file = record_path().context("No local data folder to record the install in.")?;
    std::fs::create_dir_all(file.parent().unwrap())?;
    std::fs::write(file, serde_json::to_vec_pretty(&versions)?)?;
    Ok(())
}
