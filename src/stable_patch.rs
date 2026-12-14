//! Patches the **stable** Discord Electron client so its built-in "switch to Phoenix" flow is
//! unlocked, instead of Fenice downloading and installing Phoenix itself.
//!
//! The stable client ships the Phoenix switch behind a server-assigned experiment
//! (`2026-11-phoenix-install`) plus a rollout and a native capability check, all evaluated in the
//! `discord_desktop_core` module's `core.asar` (main process) and the remote renderer bundle.
//! Fenice rewrites `core.asar` in place: it forces the native capability gate open and drives the
//! switch from the main process, so the stable client fetches Phoenix through its own updater.
//!
//! `core.asar` is a tiny archive (header + a handful of JS files). We parse it, replace `bundle.js`,
//! and repack it, keeping a `.fenice-backup` of the original so the patch can be reverted and so we
//! can detect whether the live file is Fenice's or a fresh one Discord dropped in on update.
//!
//! No re-signing is needed: the module lives in the client's own data folder (on macOS
//! `~/Library/Application Support/discord`, outside the code-signed `/Applications/Discord.app`,
//! which is only the launcher; on Windows `%LOCALAPPDATA%\Discord`; on Linux `~/.config/discord`,
//! or its Flatpak/snap equivalent).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde_json::Value;

/// Marker string present in `bundle.js` once Fenice has patched it.
const MARKER: &str = "fenice-switch";

/// The anchor Fenice injects after: the stable client's `APP_CAN_INSTALL_PHOENIX` IPC handler,
/// inside the module that also defines `updatePhoenix`, `isPhoenixInstalled` and
/// `selectLauncherDistribution`. The trailing `)` closes the handler registration; our injected
/// comma-expression joins the same handler chain.
const ANCHOR: &str = "APP_CAN_INSTALL_PHOENIX,async _=>canInstallPhoenix())";

/// A one-shot driver injected into the main process. On launch it reads the `fenice-switch` flag
/// Fenice writes (`"phoenix"` or `"app"`), and drives the client's own switch: for Phoenix it first
/// runs the client's updater (`updatePhoenix`) so the client downloads Phoenix itself, then points
/// the launcher at the chosen distribution and clears the flag. Failures leave the flag in place to
/// retry on the next launch.
fn driver() -> String {
    format!(
        ",(()=>{{try{{\
let fs=require(\"fs\"),p=require(\"path\"),{{app:A}}=require(\"electron\"),\
d=A.getPath(\"userData\"),f=p.join(d,\"{MARKER}\"),\
L=m=>{{try{{fs.appendFileSync(p.join(d,\"{MARKER}.log\"),new Date().toISOString()+\" \"+m+\"\\n\")}}catch(e){{}}}},\
t;try{{t=fs.readFileSync(f,\"utf8\").trim()}}catch(e){{return}}\
if(t!==\"phoenix\"&&t!==\"app\")return;\
setTimeout(async()=>{{try{{\
if(t===\"phoenix\"&&!await isPhoenixInstalled()){{let r=await updatePhoenix();L(\"updatePhoenix=\"+r);\
if(!await isPhoenixInstalled()){{L(\"phoenix not ready, retrying next launch\");return}}}}\
let s=await selectLauncherDistribution(t);L(\"select \"+t+\"=\"+s);\
if(s===\"selected\"||s===\"unchanged\"){{try{{fs.unlinkSync(f)}}catch(e){{}}L(\"done; relaunch to start \"+t)}}\
}}catch(e){{L(\"error \"+e)}}}},5000);\
}}catch(e){{}}}})()"
    )
}

/// One place a stable Discord install can live. `root` holds the launcher's `app-<version>` folders
/// (or, on Linux, bare `<version>` folders) with the `modules` inside; `user_data` is Electron's
/// `app.getPath("userData")`, where the injected driver reads its flag and the client keeps
/// `launcher_settings.toml` and its own Phoenix downloads. They're the same folder everywhere except
/// Windows, where Squirrel installs under `%LOCALAPPDATA%\Discord` and user data is in `%APPDATA%`.
#[derive(Clone)]
pub struct Install {
    root: PathBuf,
    user_data: PathBuf,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    kind: InstallKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum InstallKind {
    Native,
    Flatpak,
    Snap,
}

/// A single `core.asar` on disk, located under the active Discord install.
pub struct CoreAsar {
    pub path: PathBuf,
    install: Install,
}

/// What Fenice knows about the stable client's switch state, for the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Distribution {
    Phoenix,
    App,
}

impl Distribution {
    fn key(self) -> &'static str {
        match self {
            Distribution::Phoenix => "phoenix",
            Distribution::App => "app",
        }
    }
}

/// A snapshot of the stable client for the UI.
pub struct Status {
    /// The located `core.asar`, or `None` when the stable client isn't installed.
    pub core: Option<CoreAsar>,
    /// Whether that `core.asar` currently carries Fenice's patch.
    pub patched: bool,
    /// The distribution the launcher is set to start, if `launcher_settings.toml` says.
    pub launcher: Option<Distribution>,
    /// A switch Fenice has queued but the client hasn't completed yet.
    pub pending: Option<Distribution>,
    /// Whether a client-installed Phoenix host is present, and whether its access gate is patched.
    pub phoenix_host_patched: Option<bool>,
}

/// Reads the full stable-client status.
pub fn status() -> Status {
    let core = locate();
    let patched = core.as_ref().is_some_and(|core| is_patched(&core.path));
    let launcher = core.as_ref().and_then(|core| launcher_distribution(&core.install));
    let pending = core.as_ref().and_then(|core| pending_switch(&core.install));
    let phoenix_host_patched = core
        .as_ref()
        .and_then(|core| installed_phoenix_dir(&core.install))
        .map(|phoenix| phoenix.join(GATE_MARKER).exists());
    Status { core, patched, launcher, pending, phoenix_host_patched }
}

/// True when the live `core.asar` already carries Fenice's driver.
fn is_patched(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let Ok(archive) = Archive::parse(bytes) else {
        return false;
    };
    archive
        .file_bytes("bundle.js")
        .map(|bundle| contains(&bundle, MARKER.as_bytes()))
        .unwrap_or(false)
}

/// Patches the located `core.asar`, saving the untouched original next to it the first time.
pub fn patch() -> Result<()> {
    let core = locate().context("Discord (stable) isn't installed.")?;
    let bytes = fs::read(&core.path).context("Could not read Discord's core.asar.")?;
    if contains(&bytes, MARKER.as_bytes()) {
        return Ok(());
    }
    let archive = Archive::parse(bytes)?;
    let bundle = archive.file_bytes("bundle.js")?;
    let bundle = String::from_utf8(bundle).context("core.asar bundle.js is not UTF-8.")?;
    let occurrences = bundle.matches(ANCHOR).count();
    if occurrences != 1 {
        bail!(
            "Fenice couldn't find the Phoenix-switch code in this Discord build (anchor matched {occurrences} times). \
             The client may have changed; Fenice needs an update."
        );
    }
    let patched_bundle = bundle.replacen(ANCHOR, &format!("{ANCHOR}{}", driver()), 1);

    let backup = backup_path(&core.path);
    if !backup.exists() {
        fs::write(&backup, fs::read(&core.path)?).context("Could not back up core.asar.")?;
    }
    let rebuilt = archive.repack_with_bundle(patched_bundle.as_bytes())?;
    write_atomic(&core.path, &rebuilt)?;
    Ok(())
}

/// Restores the original `core.asar` from Fenice's backup and clears any queued switch.
pub fn unpatch() -> Result<()> {
    let core = locate().context("Discord (stable) isn't installed.")?;
    let backup = backup_path(&core.path);
    if backup.exists() {
        write_atomic(&core.path, &fs::read(&backup)?)?;
        let _ = fs::remove_file(&backup);
    } else if is_patched(&core.path) {
        // No backup (e.g. patched by an older Fenice): rebuild by stripping the driver.
        let archive = Archive::parse(fs::read(&core.path)?)?;
        let bundle = String::from_utf8(archive.file_bytes("bundle.js")?)?;
        let stripped = bundle.replacen(&format!("{ANCHOR}{}", driver()), ANCHOR, 1);
        if stripped.len() == bundle.len() {
            bail!("Fenice can't automatically unpatch this core.asar; reinstall Discord to restore it.");
        }
        let rebuilt = archive.repack_with_bundle(stripped.as_bytes())?;
        write_atomic(&core.path, &rebuilt)?;
    }
    let _ = fs::remove_file(flag_path(&core.install));
    Ok(())
}

/// Queues a switch to `target`: for Phoenix, patches `core.asar` if needed, removes the Phoenix
/// host's account/Nitro access gate when already downloaded, and writes the flag the driver reads.
/// For stable (`App`), updates `launcher_settings.toml` directly because Phoenix does not load
/// Electron's `core.asar` driver. The caller then (re)launches Discord.
pub fn request_switch(target: Distribution) -> Result<()> {
    let core = locate().context("Discord (stable) isn't installed.")?;
    if target == Distribution::App {
        set_launcher_distribution(&core.install, Distribution::App)?;
        let _ = fs::remove_file(flag_path(&core.install));
        return Ok(());
    }
    patch()?;
    // Best effort: if the client hasn't downloaded Phoenix yet, Fenice offers to patch the host
    // once it appears on disk. Fenice never downloads Phoenix here.
    patch_phoenix_host(&core.install)?;
    let flag = flag_path(&core.install);
    fs::create_dir_all(flag.parent().context("No Discord user-data folder.")?)?;
    fs::write(&flag, target.key()).context("Could not queue the switch.")?;
    Ok(())
}

/// Patches the client-installed Phoenix host's access gate if a Phoenix install is present.
pub fn patch_installed_phoenix() -> Result<bool> {
    let core = locate().context("Discord (stable) isn't installed.")?;
    patch_phoenix_host(&core.install)
}

/// Removes the account/Nitro access gate from the client-installed Phoenix host, reusing Fenice's
/// own patcher (Mach-O + re-sign on macOS, PE on Windows, ELF on Linux). Returns whether a Phoenix
/// host was found to patch. A marker file keeps it idempotent: the gate patch clobbers the very
/// code the patcher scans for, so re-running it on an already-patched host would fail to find the
/// gate — the marker says it's already done.
pub fn patch_phoenix_host(install: &Install) -> Result<bool> {
    let Some(phoenix) = installed_phoenix_dir(install) else {
        return Ok(false);
    };
    // The marker lives in the `phoenix-<version>` folder, never inside the app: on macOS a file
    // under Contents/ that isn't in the code signature's seal makes the bundle look tampered.
    let marker = phoenix.join(GATE_MARKER);
    if marker.exists() {
        return Ok(true);
    }

    #[cfg(target_os = "macos")]
    let (exe, app) = {
        let Some(app) = macos_phoenix_app(&phoenix) else {
            return Ok(false);
        };
        (macos_phoenix_exe(&app).context("Phoenix host executable is missing.")?, app)
    };
    #[cfg(not(target_os = "macos"))]
    let Some(exe) = phoenix_host_exe(&phoenix) else {
        return Ok(false);
    };

    let mut bytes = fs::read(&exe).context("Could not read the Phoenix host.")?;
    crate::patch::patch(&mut bytes, crate::platform::host_arch())
        .context("Could not patch the Phoenix host's access gate.")?;
    fs::write(&exe, &bytes).context("Could not write the patched Phoenix host.")?;
    #[cfg(target_os = "macos")]
    crate::sign::resign(&app).context("Could not re-sign the patched Phoenix host.")?;
    let _ = fs::write(&marker, b"");
    Ok(true)
}

/// Marks a `phoenix-<version>` folder whose host Fenice has already patched.
const GATE_MARKER: &str = ".fenice-gate-patched";

/// The newest client-installed `phoenix-<version>` folder. The client keeps it in user data; the
/// install root is checked too in case a platform's launcher keeps its downloads there.
fn installed_phoenix_dir(install: &Install) -> Option<PathBuf> {
    newest_versioned(&install.user_data, "phoenix-").or_else(|| newest_versioned(&install.root, "phoenix-"))
}

/// The `Discord.app` bundle inside a client-installed Phoenix folder on macOS.
#[cfg(target_os = "macos")]
fn macos_phoenix_app(phoenix: &Path) -> Option<PathBuf> {
    fs::read_dir(phoenix)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "app"))
}

/// The host executable inside a Phoenix `.app` bundle on macOS.
#[cfg(target_os = "macos")]
fn macos_phoenix_exe(app: &Path) -> Option<PathBuf> {
    let macos = app.join("Contents").join("MacOS");
    ["Discord", "Discord Development", "Discord Phoenix"]
        .iter()
        .map(|name| macos.join(name))
        .find(|path| path.is_file())
}

/// File names the Phoenix host executable goes by on Windows and Linux.
#[cfg(not(target_os = "macos"))]
const PHOENIX_HOST_NAMES: &[&str] = if cfg!(windows) {
    &["DiscordDevelopment.exe", "Discord Phoenix.exe", "DiscordPhoenix.exe", "Discord.exe"]
} else {
    &["DiscordDevelopment", "discord-phoenix", "DiscordPhoenix", "Discord"]
};

/// The Phoenix host executable inside a client-installed Phoenix folder on Windows or Linux: the
/// shallowest file with a known host name, searching a few levels down (the package may nest it
/// under `files/` or `bin/`).
#[cfg(not(target_os = "macos"))]
fn phoenix_host_exe(phoenix: &Path) -> Option<PathBuf> {
    let mut level = vec![phoenix.to_path_buf()];
    for _ in 0..4 {
        let mut next = Vec::new();
        for dir in &level {
            let Ok(entries) = fs::read_dir(dir) else { continue };
            let mut entries: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            entries.sort();
            for name in PHOENIX_HOST_NAMES {
                if let Some(found) = entries.iter().find(|path| {
                    path.is_file() && path.file_name().is_some_and(|file| file.eq_ignore_ascii_case(name))
                }) {
                    return Some(found.clone());
                }
            }
            next.extend(entries.into_iter().filter(|path| path.is_dir()));
        }
        level = next;
    }
    None
}

/// Launches the stable Discord launcher (which reads `launcher_settings.toml` and runs either
/// the stable Electron client or Phoenix).
///
/// - macOS: `/Applications/Discord.app`, which loads the real app from the patched user-data folder.
/// - Windows: `%LOCALAPPDATA%\Discord\Discord.exe` (the launcher that honours `launcher_settings.toml`),
///   falling back to Squirrel's legacy `Update.exe --processStart Discord.exe` or the active app exe.
/// - Linux: `flatpak run` / the snap for those installs, else the first `discord` launcher found.
pub fn open_discord() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/open").args(["-a", "Discord"]).spawn()?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::process::Command;
        let install = located_install();
        let root = &install.root;
        // Prefer the root `Discord.exe` launcher over legacy `Update.exe`: on modern installs both
        // exist, and only `Discord.exe` reads `launcher_settings.toml` to launch `phoenix-*`.
        let launcher = root.join("Discord.exe");
        if launcher.is_file() {
            Command::new(&launcher).current_dir(root).spawn()?;
            return Ok(());
        }
        let update = root.join("Update.exe");
        if update.is_file() {
            Command::new(&update).args(["--processStart", "Discord.exe"]).current_dir(root).spawn()?;
            return Ok(());
        }
        let app_exe = active_app_dir(root)
            .map(|dir| dir.join("Discord.exe"))
            .filter(|path| path.is_file())
            .context("Could not find Discord's launcher. Open Discord yourself to finish.")?;
        Command::new(&app_exe).current_dir(app_exe.parent().unwrap_or(root)).spawn()?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let install = located_install();
        let candidates: &[(&str, &[&str])] = match install.kind {
            InstallKind::Flatpak => &[("flatpak", &["run", "com.discordapp.Discord"])],
            InstallKind::Snap => &[("/snap/bin/discord", &[]), ("snap", &["run", "discord"])],
            InstallKind::Native => &[
                ("discord", &[]),
                ("/usr/bin/discord", &[]),
                ("/usr/share/discord/Discord", &[]),
                ("/opt/discord/Discord", &[]),
                ("/usr/lib/discord/Discord", &[]),
                ("/usr/lib64/discord/Discord", &[]),
            ],
        };
        for (program, args) in candidates {
            match std::process::Command::new(program).args(*args).spawn() {
                Ok(mut child) => {
                    // Reap the launcher when it exits so it doesn't linger as a zombie.
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                    return Ok(());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error).with_context(|| format!("Could not start {program}.")),
            }
        }
        bail!("Could not find Discord's launcher. Open Discord yourself to finish.")
    }
}

/// Gracefully quits a running Discord (stable or Phoenix) and waits for it to exit, so Fenice can
/// patch its files without touching a live, memory-mapped binary. A graceful quit lets Discord tear
/// down cleanly (e.g. leave a call) rather than a hard kill, where the platform allows one.
pub fn quit_discord() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        use std::time::{Duration, Instant};
        let _ = Command::new("/usr/bin/osascript")
            .args(["-e", "tell application \"Discord\" to quit"])
            .status();
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            let running = Command::new("/usr/bin/pgrep")
                .args(["-f", "Discord.app/Contents/MacOS/Discord"])
                .output()
                .map(|output| !output.stdout.is_empty())
                .unwrap_or(false);
            if !running {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        quit_discord_processes();
        Ok(())
    }
}

/// Executable names a running stable or client-installed Phoenix Discord goes by on Linux, where
/// the stable app usually lives outside the user-data folder (`/usr/share/discord`, `/opt/discord`,
/// a Flatpak or a snap), so matching on the install folder alone would miss it.
#[cfg(target_os = "linux")]
const LINUX_PROCESS_NAMES: &[&str] = &["Discord", "DiscordDevelopment", "discord-phoenix", "DiscordPhoenix"];

/// Ends every Discord process: on Windows those running from the install or user-data folders
/// (a hard kill, as Windows has no graceful signal and closing the window only hides Discord in the
/// tray), on Linux also any process with a Discord executable name (SIGTERM first, so Electron can
/// shut down cleanly, then a kill for any that outlive the wait).
#[cfg(not(target_os = "macos"))]
fn quit_discord_processes() {
    use std::time::{Duration, Instant};
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System, UpdateKind};

    let roots: Vec<PathBuf> = installs()
        .into_iter()
        .flat_map(|install| [install.root, install.user_data])
        .filter(|path| path.exists())
        .map(|path| normalize_for_match(&path))
        .collect();
    let own = sysinfo::get_current_pid().ok();
    let refresh = ProcessRefreshKind::nothing().with_exe(UpdateKind::Always);
    let mut system = System::new_with_specifics(RefreshKind::nothing().with_processes(refresh));

    let running = |system: &System| -> Vec<Pid> {
        system
            .processes()
            .iter()
            .filter(|(pid, process)| {
                if Some(**pid) == own {
                    return false;
                }
                let Some(exe) = process.exe() else {
                    #[cfg(target_os = "linux")]
                    return LINUX_PROCESS_NAMES.iter().any(|name| process.name() == *name);
                    #[cfg(not(target_os = "linux"))]
                    return false;
                };
                let name = exe.file_name().unwrap_or_default();
                // Squirrel's updater may be mid-update; leave it alone.
                if name.eq_ignore_ascii_case("Update.exe") {
                    return false;
                }
                #[cfg(target_os = "linux")]
                if LINUX_PROCESS_NAMES.iter().any(|known| name == *known) {
                    return true;
                }
                let normalized = normalize_for_match(exe);
                roots.iter().any(|root| normalized.starts_with(root))
            })
            .map(|(pid, _)| *pid)
            .collect()
    };

    let pids = running(&system);
    if pids.is_empty() {
        return;
    }
    for pid in &pids {
        if let Some(process) = system.process(*pid)
            && process.kill_with(sysinfo::Signal::Term).is_none()
        {
            process.kill();
        }
    }
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        std::thread::sleep(Duration::from_millis(300));
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, refresh);
        let left = running(&system);
        if left.is_empty() {
            return;
        }
        if Instant::now() >= deadline {
            for pid in &left {
                if let Some(process) = system.process(*pid) {
                    process.kill();
                }
            }
            std::thread::sleep(Duration::from_millis(500));
            return;
        }
    }
}

/// Normalizes a path for prefix comparison against `sysinfo::Process::exe()`.
/// On Windows, `Path::canonicalize()` returns `\\?\C:\...` verbatim paths while `sysinfo` returns
/// normal `C:\...` paths, so `starts_with` would never match without stripping `\\?\` and
/// lowercasing.
#[cfg(not(target_os = "macos"))]
fn normalize_for_match(path: &Path) -> PathBuf {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let text = resolved.to_string_lossy();
        let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
        PathBuf::from(stripped.to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

/// Finds the `core.asar` of the newest installed `discord_desktop_core` module in the active
/// stable Discord install, or `None` when the stable client isn't installed.
pub fn locate() -> Option<CoreAsar> {
    installs().into_iter().find_map(|install| {
        // The launcher records the running build in install-state/app.toml ("next = \"0.0.427\"").
        // Fall back to the newest app-* (or, on Linux, bare-version) folder when that's missing.
        let modules = active_app_dir(&install.root)?.join("modules");
        // Modules are `discord_desktop_core-<n>/discord_desktop_core` on macOS and Windows, and
        // plain `discord_desktop_core` on Linux.
        let module = newest_versioned(&modules, "discord_desktop_core-")
            .map(|dir| dir.join("discord_desktop_core"))
            .unwrap_or_else(|| modules.join("discord_desktop_core"));
        let path = module.join("core.asar");
        path.is_file().then_some(CoreAsar { path, install })
    })
}

/// The install `locate()` finds, else the platform's usual one (for launching Discord).
#[cfg(not(target_os = "macos"))]
fn located_install() -> Install {
    locate()
        .map(|core| core.install)
        .or_else(|| installs().into_iter().next())
        .expect("every platform has at least one install location")
}

/// Where the stable channel can be installed, most common first.
///
/// - macOS: `~/Library/Application Support/discord`.
/// - Windows: Squirrel under `%LOCALAPPDATA%\Discord` with user data in `%APPDATA%\discord`, or
///   everything in `%APPDATA%\discord`.
/// - Linux: `~/.config/discord` (deb, tar.gz, AUR), then the Flatpak and snap sandboxes.
fn installs() -> Vec<Install> {
    let Some(config) = dirs::config_dir() else {
        return Vec::new();
    };
    let user_data = config.join("discord");
    let same = |dir: PathBuf, kind: InstallKind| Install { root: dir.clone(), user_data: dir, kind };
    let mut installs = Vec::new();
    #[cfg(windows)]
    if let Some(local) = dirs::data_local_dir() {
        installs.push(Install { root: local.join("Discord"), user_data: user_data.clone(), kind: InstallKind::Native });
    }
    installs.push(same(user_data, InstallKind::Native));
    #[cfg(target_os = "linux")]
    if let Some(home) = dirs::home_dir() {
        installs.push(same(
            home.join(".var/app/com.discordapp.Discord/config/discord"),
            InstallKind::Flatpak,
        ));
        installs.push(same(home.join("snap/discord/current/.config/discord"), InstallKind::Snap));
    }
    installs
}

/// The `app-<version>` folder the launcher currently runs, else the highest-versioned one present.
/// Linux installs name the folder by the bare version (`0.0.76`) instead.
fn active_app_dir(root: &Path) -> Option<PathBuf> {
    if let Ok(text) = fs::read_to_string(root.join("install-state").join("app.toml"))
        && let Some(version) = toml_root_string(&text, "next")
    {
        let dir = root.join(format!("app-{version}"));
        if dir.is_dir() {
            return Some(dir);
        }
    }
    newest_versioned(root, "app-").or_else(|| newest_versioned(root, ""))
}

/// The child folder of `dir` named `<prefix><a.b.c>` with the highest numeric version.
fn newest_versioned(dir: &Path, prefix: &str) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let version = name.strip_prefix(prefix)?;
            let parts: Vec<u64> = version.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
            Some((parts, entry.path()))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, path)| path)
}

/// Reads an unquoted/quoted TOML root string value such as `next = "0.0.427"`.
fn toml_root_string(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix(key)
            && let Some(rest) = rest.trim_start().strip_prefix('=')
        {
            let value = rest.trim().trim_matches('"');
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

// MARK: - paths & state

fn backup_path(core: &Path) -> PathBuf {
    core.with_extension("asar.fenice-backup")
}

/// The flag file the injected driver reads, in `app.getPath("userData")`.
fn flag_path(install: &Install) -> PathBuf {
    install.user_data.join(MARKER)
}

/// The distribution the launcher is set to start next, from `launcher_settings.toml`.
fn launcher_distribution(install: &Install) -> Option<Distribution> {
    let text = [&install.user_data, &install.root]
        .iter()
        .find_map(|dir| fs::read_to_string(dir.join("launcher_settings.toml")).ok())?;
    match toml_root_string(&text, "distribution").as_deref() {
        Some("phoenix") => Some(Distribution::Phoenix),
        // The launcher defaults to the stable app when the key is absent or anything else.
        _ => Some(Distribution::App),
    }
}

/// Updates `launcher_settings.toml` directly so the launcher starts `target` on next launch.
fn set_launcher_distribution(install: &Install, target: Distribution) -> Result<()> {
    let path = [&install.user_data, &install.root]
        .iter()
        .map(|dir| dir.join("launcher_settings.toml"))
        .find(|path| path.is_file());
    let Some(path) = path else {
        return Ok(());
    };
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let replacement = format!("distribution = \"{}\"", target.key());
    let mut replaced = false;
    let mut lines: Vec<String> = existing
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("distribution")
                && rest.trim_start().starts_with('=')
            {
                replaced = true;
                replacement.clone()
            } else {
                line.to_owned()
            }
        })
        .collect();
    if !replaced {
        lines.push(replacement);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    fs::write(&path, out).with_context(|| format!("Could not update {}.", path.display()))?;
    Ok(())
}

/// A switch Fenice has queued that the client hasn't completed (the flag file still exists).
fn pending_switch(install: &Install) -> Option<Distribution> {
    match fs::read_to_string(flag_path(install)).ok()?.trim() {
        "phoenix" => Some(Distribution::Phoenix),
        "app" => Some(Distribution::App),
        _ => None,
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

/// Writes `bytes` to `path` via a temp file and rename, so a crash can't leave a half-written asar.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = path.with_extension("asar.fenice-tmp");
    fs::write(&temp, bytes).with_context(|| format!("Could not write {}.", temp.display()))?;
    fs::rename(&temp, path).with_context(|| format!("Could not replace {}.", path.display()))?;
    Ok(())
}

// MARK: - asar container

/// A parsed asar: its JSON header and the raw file bytes that follow it.
struct Archive {
    header: Value,
    base: usize,
    bytes: Vec<u8>,
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes.get(offset..offset + 4).context("Truncated asar header.")?;
    Ok(u32::from_le_bytes(slice.try_into().unwrap()))
}

impl Archive {
    /// Parses the asar framing: `[4][size1][size2][jsonLen][json + pad][data…]`, data at `8+size1`.
    fn parse(bytes: Vec<u8>) -> Result<Self> {
        if read_u32(&bytes, 0)? != 4 {
            bail!("Not an asar archive.");
        }
        let size1 = read_u32(&bytes, 4)? as usize;
        let json_len = read_u32(&bytes, 12)? as usize;
        let json = bytes.get(16..16 + json_len).context("Truncated asar header JSON.")?;
        let header: Value = serde_json::from_slice(json).context("Invalid asar header JSON.")?;
        Ok(Self { header, base: 8 + size1, bytes })
    }

    /// The bytes of a top-level file entry (e.g. `bundle.js`).
    fn file_bytes(&self, name: &str) -> Result<Vec<u8>> {
        let node = self.header["files"][name]
            .as_object()
            .with_context(|| format!("{name} is missing from core.asar."))?;
        let offset: usize = node["offset"].as_str().context("asar offset is not a string.")?.parse()?;
        let size = node["size"].as_u64().context("asar size is missing.")? as usize;
        let start = self.base + offset;
        self.bytes.get(start..start + size).context("asar file runs past the archive.").map(<[u8]>::to_vec)
    }

    /// Rebuilds the archive with `bundle.js` replaced, preserving every other file's bytes and the
    /// original file order. Per-file `integrity` is dropped: it is not validated for a `require`d
    /// module asar, and a stale hash would be the only thing left wrong.
    fn repack_with_bundle(mut self, bundle: &[u8]) -> Result<Vec<u8>> {
        // Collect leaf files in original offset order.
        let mut leaves: Vec<Vec<String>> = Vec::new();
        collect_paths(&self.header, &mut Vec::new(), &mut leaves);
        leaves.sort_by_key(|path| {
            node_at(&self.header, path)["offset"].as_str().and_then(|s| s.parse::<usize>().ok()).unwrap_or(0)
        });

        let mut data: Vec<u8> = Vec::new();
        for path in &leaves {
            let payload = if path.len() == 1 && path[0] == "bundle.js" {
                bundle.to_vec()
            } else {
                let node = node_at(&self.header, path);
                let offset: usize = node["offset"].as_str().context("asar offset is not a string.")?.parse()?;
                let size = node["size"].as_u64().context("asar size is missing.")? as usize;
                self.bytes[self.base + offset..self.base + offset + size].to_vec()
            };
            let node = node_at_mut(&mut self.header, path);
            node.as_object_mut().unwrap().remove("integrity");
            node["offset"] = Value::String(data.len().to_string());
            node["size"] = Value::Number(payload.len().into());
            data.extend_from_slice(&payload);
        }

        let json = serde_json::to_vec(&self.header)?;
        let pad = (4 - json.len() % 4) % 4;
        let padded = json.len() + pad;
        let mut out = Vec::with_capacity(16 + padded + data.len());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&((8 + padded) as u32).to_le_bytes());
        out.extend_from_slice(&((4 + padded) as u32).to_le_bytes());
        out.extend_from_slice(&(json.len() as u32).to_le_bytes());
        out.extend_from_slice(&json);
        out.extend(std::iter::repeat_n(0u8, pad));
        out.extend_from_slice(&data);
        Ok(out)
    }
}

/// Collects the path (as name segments) of every leaf file in header order.
fn collect_paths(node: &Value, prefix: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
    let Some(files) = node.get("files").and_then(Value::as_object) else {
        return;
    };
    for (name, child) in files {
        prefix.push(name.clone());
        if child.get("files").is_some() {
            collect_paths(child, prefix, out);
        } else if child.get("offset").is_some() {
            out.push(prefix.clone());
        }
        prefix.pop();
    }
}

fn node_at<'a>(header: &'a Value, path: &[String]) -> &'a Value {
    let mut node = header;
    for name in path {
        node = &node["files"][name];
    }
    node
}

fn node_at_mut<'a>(header: &'a mut Value, path: &[String]) -> &'a mut Value {
    let mut node = header;
    for name in path {
        node = &mut node["files"][name];
    }
    node
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Patches the live stable client, checks structural validity, then restores it and confirms the
    /// bytes match the original. Opt-in: `cargo test -- --ignored patch_roundtrip --nocapture`.
    #[test]
    #[ignore]
    fn patch_roundtrip() {
        let core = locate().expect("stable Discord is installed");
        let original = fs::read(&core.path).unwrap();

        patch().unwrap();
        assert!(is_patched(&core.path), "core.asar reports patched");

        // The rebuilt archive parses and every file is still extractable at its recorded offset.
        let archive = Archive::parse(fs::read(&core.path).unwrap()).unwrap();
        let bundle = archive.file_bytes("bundle.js").unwrap();
        assert!(contains(&bundle, MARKER.as_bytes()), "driver present in bundle.js");
        assert!(contains(&bundle, ANCHOR.as_bytes()), "anchor preserved");
        let mut leaves = Vec::new();
        collect_paths(&archive.header, &mut Vec::new(), &mut leaves);
        for path in &leaves {
            archive.file_bytes(path.last().unwrap()).ok();
            let node = node_at(&archive.header, path);
            let offset: usize = node["offset"].as_str().unwrap().parse().unwrap();
            let size = node["size"].as_u64().unwrap() as usize;
            assert!(archive.base + offset + size <= archive.bytes.len(), "{path:?} in bounds");
        }
        println!("patched OK: {} files, bundle.js {} bytes", leaves.len(), bundle.len());

        unpatch().unwrap();
        assert!(!is_patched(&core.path));
        assert_eq!(fs::read(&core.path).unwrap(), original, "restored to original bytes");
        println!("restored OK");
    }

    /// Leaves the live client patched so Discord can be launched by hand to confirm it still boots.
    /// `cargo test -- --ignored apply_only --nocapture`, then launch Discord, then `remove_only`.
    #[test]
    #[ignore]
    fn apply_only() {
        patch().unwrap();
        println!("patched {}", locate().unwrap().path.display());
    }

    #[test]
    #[ignore]
    fn remove_only() {
        unpatch().unwrap();
        println!("restored");
    }

    /// Patches the client-installed Phoenix host's access gate (quit Discord first).
    /// `cargo test -- --ignored patch_host --nocapture`.
    #[test]
    #[ignore]
    fn patch_host() {
        let install = locate().expect("stable Discord is installed").install;
        let phoenix = installed_phoenix_dir(&install).expect("client-installed Phoenix present");
        println!("phoenix: {}", phoenix.display());
        assert!(patch_phoenix_host(&install).unwrap(), "a Phoenix host was patched");
        assert!(phoenix.join(GATE_MARKER).exists(), "marker written");
        // Idempotent: a second run is a no-op via the marker, not a failed re-scan.
        assert!(patch_phoenix_host(&install).unwrap());
        println!("gate patched OK");
    }

    #[test]
    fn set_launcher_distribution_updates_existing_file() {
        let dir = std::env::temp_dir().join(format!("fenice-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("launcher_settings.toml");
        fs::write(&settings, "# comment\ndistribution = \"phoenix\"\nother = \"value\"\n").unwrap();
        let install = Install { root: dir.clone(), user_data: dir.join("missing"), kind: InstallKind::Native };

        assert_eq!(launcher_distribution(&install), Some(Distribution::Phoenix));
        set_launcher_distribution(&install, Distribution::App).unwrap();
        assert_eq!(launcher_distribution(&install), Some(Distribution::App));
        let text = fs::read_to_string(&settings).unwrap();
        assert!(text.contains("# comment"));
        assert!(text.contains("distribution = \"app\""));
        assert!(text.contains("other = \"value\""));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn normalize_matches_verbatim_and_plain_windows_paths() {
        let root = normalize_for_match(Path::new(r"\\?\C:\Users\Jacob\AppData\Local\Discord"));
        let exe = normalize_for_match(Path::new(r"c:\users\jacob\appdata\local\discord\app-1.0.9273\Discord.exe"));
        assert!(exe.starts_with(&root), "{exe:?} should start with {root:?}");
    }
}
