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
//! No re-signing is needed: the module lives under `~/Library/Application Support/discord`, outside
//! the code-signed `/Applications/Discord.app`, which is only the launcher.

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

/// A single `core.asar` on disk, located under the active Discord install.
pub struct CoreAsar {
    pub path: PathBuf,
}

/// What Fenice knows about the stable client's switch state, for the UI.
#[derive(Clone, Copy, PartialEq, Eq)]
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
}

/// Reads the full stable-client status.
pub fn status() -> Status {
    let core = locate();
    let patched = core.as_ref().is_some_and(|core| is_patched(&core.path));
    Status {
        core,
        patched,
        launcher: launcher_distribution(),
        pending: pending_switch(),
    }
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
    let _ = fs::remove_file(flag_path());
    Ok(())
}

/// Queues a switch to `target`: patches `core.asar` if needed and writes the flag the driver reads.
/// When switching to Phoenix, Fenice also removes the Phoenix host's account/Nitro access gate (the
/// same Mach-O patch Fenice applies when it installs Phoenix) so the switched client isn't blocked
/// behind "Get Nitro". The caller then (re)launches Discord so the client performs the switch.
pub fn request_switch(target: Distribution) -> Result<()> {
    patch()?;
    if target == Distribution::Phoenix {
        // Best effort: if the client hasn't downloaded Phoenix yet, the host is patched on the next
        // switch once it exists. Fenice never downloads Phoenix here.
        patch_phoenix_host()?;
    }
    let flag = flag_path();
    fs::create_dir_all(flag.parent().context("No Discord user-data folder.")?)?;
    fs::write(&flag, target.key()).context("Could not queue the switch.")?;
    Ok(())
}

/// Removes the account/Nitro access gate from the client-installed Phoenix host, reusing Fenice's
/// Mach-O patcher and re-signer. Returns whether a Phoenix host was found to patch. A marker file
/// keeps it idempotent: the gate patch clobbers the very code the patcher scans for, so re-running
/// it on an already-patched host would fail to find the gate — the marker says it's already done.
pub fn patch_phoenix_host() -> Result<bool> {
    let Some(app) = installed_phoenix_app() else {
        return Ok(false);
    };
    #[cfg(target_os = "macos")]
    {
        // The marker lives beside the .app, never inside it: a file under Contents/ that isn't in
        // the code signature's seal makes macOS reject the bundle as tampered.
        let marker = app.with_file_name(".fenice-gate-patched");
        if marker.exists() {
            return Ok(true);
        }
        let exe = macos_phoenix_exe(&app).context("Phoenix host executable is missing.")?;
        let mut bytes = fs::read(&exe).context("Could not read the Phoenix host.")?;
        crate::patch::patch(&mut bytes, crate::platform::host_arch())
            .context("Could not patch the Phoenix host's access gate.")?;
        fs::write(&exe, &bytes).context("Could not write the patched Phoenix host.")?;
        crate::sign::resign(&app).context("Could not re-sign the patched Phoenix host.")?;
        let _ = fs::write(&marker, b"");
        Ok(true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Ok(false)
    }
}

/// The `Discord.app` bundle of the newest client-installed Phoenix build, if present.
fn installed_phoenix_app() -> Option<PathBuf> {
    let phoenix = newest_versioned(&discord_user_data()?, "phoenix-")?;
    fs::read_dir(&phoenix)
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

/// Launches the stable Discord launcher (which runs the injected driver). On macOS the launcher is
/// `/Applications/Discord.app`; it loads the real app from the user-data folder Fenice patched.
pub fn open_discord() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/usr/bin/open").args(["-a", "Discord"]).spawn()?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        bail!("Patching the stable Discord client is only supported on macOS for now.")
    }
}

/// Gracefully quits a running Discord (stable or Phoenix) and waits for it to exit, so Fenice can
/// patch its files without touching a live, memory-mapped binary. A graceful quit lets Discord tear
/// down cleanly (e.g. leave a call) rather than a hard kill.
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
        bail!("Patching the stable Discord client is only supported on macOS for now.")
    }
}

/// Finds the `core.asar` of the newest installed `discord_desktop_core` module in the active
/// stable Discord install, or `None` when the stable client isn't installed.
pub fn locate() -> Option<CoreAsar> {
    let root = discord_user_data()?;
    // The launcher records the running build in install-state/app.toml ("next = \"0.0.427\"").
    // Fall back to the newest app-* folder when that file is missing.
    let app_dir = active_app_dir(&root)?;
    let modules = app_dir.join("modules");
    let core_module = newest_versioned(&modules, "discord_desktop_core-")?;
    let path = core_module.join("discord_desktop_core").join("core.asar");
    path.is_file().then_some(CoreAsar { path })
}

/// `~/Library/Application Support/discord` (the stable channel's user-data folder).
fn discord_user_data() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("discord"))
}

/// The `app-<version>` folder the launcher currently runs, else the highest-versioned one present.
fn active_app_dir(root: &Path) -> Option<PathBuf> {
    if let Ok(text) = fs::read_to_string(root.join("install-state").join("app.toml"))
        && let Some(version) = toml_root_string(&text, "next")
    {
        let dir = root.join(format!("app-{version}"));
        if dir.is_dir() {
            return Some(dir);
        }
    }
    newest_versioned(root, "app-")
}

/// The child of `dir` named `<prefix><a.b.c>` with the highest numeric version.
fn newest_versioned(dir: &Path, prefix: &str) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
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

/// The flag file the injected driver reads; `app.getPath("userData")` is the Discord root.
fn flag_path() -> PathBuf {
    discord_user_data().unwrap_or_default().join("fenice-switch")
}

/// The distribution the launcher is set to start next, from `launcher_settings.toml`.
fn launcher_distribution() -> Option<Distribution> {
    let text = fs::read_to_string(discord_user_data()?.join("launcher_settings.toml")).ok()?;
    match toml_root_string(&text, "distribution").as_deref() {
        Some("phoenix") => Some(Distribution::Phoenix),
        // The launcher defaults to the stable app when the key is absent or anything else.
        _ => Some(Distribution::App),
    }
}

/// A switch Fenice has queued that the client hasn't completed (the flag file still exists).
fn pending_switch() -> Option<Distribution> {
    match fs::read_to_string(flag_path()).ok()?.trim() {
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
        let app = installed_phoenix_app().expect("client-installed Phoenix present");
        println!("phoenix app: {}", app.display());
        assert!(patch_phoenix_host().unwrap(), "a Phoenix host was patched");
        assert!(app.with_file_name(".fenice-gate-patched").exists(), "marker written");
        // Idempotent: a second run is a no-op via the marker, not a failed re-scan.
        assert!(patch_phoenix_host().unwrap());
        println!("gate patched + re-signed OK");
    }
}
