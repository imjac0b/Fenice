//! Self-update for Fenice from GitHub Releases (`imjac0b/Fenice`).

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;

use crate::platform::{self, Arch};

const REPO: &str = "imjac0b/Fenice";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppRelease {
    pub version: String,
    pub asset_url: Option<String>,
    pub html_url: String,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(std::time::Duration::from_secs(15)))
        .build()
        .into()
}

fn expected_asset_name(arch: Arch) -> &'static str {
    #[cfg(target_os = "macos")]
    {
        match arch {
            Arch::Arm64 => "Fenice-aarch64-apple-darwin.zip",
            Arch::X64 => "Fenice-x86_64-apple-darwin.zip",
        }
    }
    #[cfg(windows)]
    {
        match arch {
            Arch::Arm64 => "Fenice-aarch64-pc-windows-msvc.exe",
            Arch::X64 => "Fenice-x86_64-pc-windows-msvc.exe",
        }
    }
    #[cfg(target_os = "linux")]
    {
        match arch {
            Arch::Arm64 => "Fenice-aarch64-unknown-linux-gnu.tar.gz",
            Arch::X64 => "Fenice-x86_64-unknown-linux-gnu.tar.gz",
        }
    }
}

fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches('v');
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer(remote: &str, current: &str) -> bool {
    match (parse_version(remote), parse_version(current)) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

/// Checks GitHub Releases for a version of Fenice newer than `CURRENT_VERSION`.
pub fn check() -> Result<Option<AppRelease>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let mut response = agent()
        .get(&url)
        .header("User-Agent", &format!("Fenice/{CURRENT_VERSION}"))
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|error| anyhow!("Could not check Fenice releases: {error}"))?;

    if response.status().as_u16() == 404 {
        return Ok(None);
    }
    if response.status().as_u16() != 200 {
        bail!("GitHub Releases returned HTTP {}.", response.status().as_u16());
    }

    let body = response.body_mut().read_to_vec()?;
    let release: GitHubRelease = serde_json::from_slice(&body)?;
    if release.draft || release.prerelease || !is_newer(&release.tag_name, CURRENT_VERSION) {
        return Ok(None);
    }

    let wanted = expected_asset_name(platform::host_arch());
    let asset_url = release
        .assets
        .into_iter()
        .find(|asset| asset.name == wanted)
        .map(|asset| asset.browser_download_url);

    Ok(Some(AppRelease {
        version: release.tag_name.trim_start_matches('v').to_owned(),
        asset_url,
        html_url: release.html_url,
    }))
}

/// Downloads and installs the Fenice update, returning `true` when the caller should quit to let
/// the replacement launch, or `false` if the release page was opened in the browser instead.
pub fn apply(release: &AppRelease) -> Result<bool> {
    let Some(asset_url) = &release.asset_url else {
        open_url(&release.html_url)?;
        return Ok(false);
    };

    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe()?;
        // Only self-replace when running from a packaged `.app` bundle.
        let Some(bundle) = app_bundle_for(&exe) else {
            open_url(&release.html_url)?;
            return Ok(false);
        };
        let stage = std::env::temp_dir().join(format!("fenice-self-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&stage);
        fs::create_dir_all(&stage)?;
        let zip = stage.join("Fenice.zip");
        download_to(asset_url, &zip)?;

        let unpack = stage.join("unpack");
        fs::create_dir_all(&unpack)?;
        let status = Command::new("/usr/bin/ditto")
            .args(["-xk"])
            .arg(&zip)
            .arg(&unpack)
            .status()?;
        anyhow::ensure!(status.success(), "Could not unpack the Fenice update.");

        let new_app = unpack.join("Fenice.app");
        anyhow::ensure!(new_app.is_dir(), "Fenice.app was missing from the update archive.");
        let _ = Command::new("/usr/bin/xattr").args(["-cr"]).arg(&new_app).status();

        // Replace the bundle after this process exits, then reopen it.
        Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 1 && rm -rf \"$1\" && mv \"$2\" \"$1\" && rm -rf \"$3\" && open \"$1\"")
            .arg("fenice-updater")
            .arg(&bundle)
            .arg(&new_app)
            .arg(&stage)
            .spawn()
            .context("Could not launch the Fenice updater helper.")?;
        Ok(true)
    }

    #[cfg(windows)]
    {
        let exe = std::env::current_exe()?;
        let parent = exe.parent().context("Current executable has no parent folder.")?;
        let new_exe = parent.join("fenice.exe.new");
        let old_exe = parent.join("fenice.exe.old");
        let _ = fs::remove_file(&new_exe);
        let _ = fs::remove_file(&old_exe);
        download_to(asset_url, &new_exe)?;
        fs::rename(&exe, &old_exe).context("Could not move the running Fenice executable aside.")?;
        if let Err(error) = fs::rename(&new_exe, &exe) {
            let _ = fs::rename(&old_exe, &exe);
            return Err(error.into());
        }
        Command::new(&exe).spawn().context("Could not relaunch Fenice.")?;
        Ok(true)
    }

    #[cfg(target_os = "linux")]
    {
        let exe = std::env::current_exe()?;
        let stage = std::env::temp_dir().join(format!("fenice-self-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&stage);
        fs::create_dir_all(&stage)?;
        let archive = stage.join("fenice.tar.gz");
        download_to(asset_url, &archive)?;

        let status = Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(&stage)
            .status()?;
        anyhow::ensure!(status.success(), "Could not unpack the Fenice update.");

        let new_bin = stage.join("fenice");
        anyhow::ensure!(new_bin.is_file(), "fenice binary was missing from the update archive.");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&new_bin, fs::Permissions::from_mode(0o755))?;
        if fs::rename(&new_bin, &exe).is_err() {
            fs::copy(&new_bin, &exe)?;
        }
        let _ = fs::remove_dir_all(&stage);
        Command::new(&exe).spawn().context("Could not relaunch Fenice.")?;
        Ok(true)
    }
}

#[cfg(target_os = "macos")]
fn app_bundle_for(exe: &std::path::Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    if macos.file_name()? != "MacOS" {
        return None;
    }
    let contents = macos.parent()?;
    if contents.file_name()? != "Contents" {
        return None;
    }
    let bundle = contents.parent()?;
    (bundle.extension()? == "app").then(|| bundle.to_path_buf())
}

fn download_to(url: &str, destination: &PathBuf) -> Result<()> {
    let response = agent()
        .get(url)
        .header("User-Agent", &format!("Fenice/{CURRENT_VERSION}"))
        .call()
        .map_err(|error| anyhow!("Could not download Fenice update: {error}"))?;
    if response.status().as_u16() != 200 {
        bail!("Fenice update download returned HTTP {}.", response.status().as_u16());
    }
    let mut reader = response.into_body().into_reader();
    let mut file = fs::File::create(destination)?;
    io::copy(&mut reader, &mut file)?;
    Ok(())
}

fn open_url(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("/usr/bin/open").arg(url).spawn()?;
    }
    #[cfg(windows)]
    {
        Command::new("cmd").args(["/C", "start", "", url]).spawn()?;
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open").arg(url).spawn()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver() {
        assert!(is_newer("v1.0.1", "1.0.0"));
        assert!(is_newer("1.2.0", "1.1.9"));
        assert!(is_newer("v2.0.0", "1.9.9"));
        assert!(!is_newer("v1.0.0", "1.0.0"));
        assert!(!is_newer("0.9.9", "1.0.0"));
    }
}
