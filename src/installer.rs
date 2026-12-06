//! The install pipeline: download, verify, patch, (re-sign on macOS) and move into place.
//! Runs on a background thread and reports progress through a callback.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result};

use crate::manifest::Release;
use crate::{package, platform};

#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() { Err(Cancelled.into()) } else { Ok(()) }
    }
}

#[derive(Debug)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Cancelled.")
    }
}

impl std::error::Error for Cancelled {}

/// A scratch folder that removes itself.
struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Installs `release` and returns the paths Fenice put Phoenix at.
pub fn install(
    release: &Release,
    cancel: &Cancel,
    report: &dyn Fn(String, Option<f32>),
) -> Result<Vec<PathBuf>> {
    let workspace = create_workspace()?;
    let tar = workspace.0.join("full.tar");
    let staging = workspace.0.join("app");

    let downloading = format!("Downloading Phoenix {}…", release.version);
    report(downloading.clone(), Some(0.0));
    package::download(release, &tar, cancel, |read| {
        report(downloading.clone(), Some(read as f32 / release.size.max(1) as f32));
    })?;

    cancel.check()?;
    report("Patching and extracting…".into(), Some(0.0));
    package::extract(&tar, &staging, release.arch, cancel, |done, total| {
        report("Patching and extracting…".into(), Some(done as f32 / total.max(1) as f32));
    })?;
    let _ = fs::remove_file(&tar);
    cancel.check()?;

    place(&staging, &workspace.0, cancel, report)
}

#[cfg(target_os = "macos")]
fn create_workspace() -> Result<Workspace> {
    // Probe /Applications first so a non-admin account fails before a long download.
    let probe = platform::applications().join(format!(".fenice-probe-{}", std::process::id()));
    fs::write(&probe, b"").map_err(|_| {
        anyhow::anyhow!(
            "Fenice can't write to /Applications. Sign in with an administrator account and try again."
        )
    })?;
    let _ = fs::remove_file(&probe);
    // The temporary folder is on the same APFS volume as /Applications, so the final move is a rename.
    let path = std::env::temp_dir().join(format!("fenice-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path)?;
    Ok(Workspace(path))
}

#[cfg(not(target_os = "macos"))]
fn create_workspace() -> Result<Workspace> {
    // Stage next to the install folder so the final move is a rename.
    let install = platform::install_dir();
    let parent = install.parent().context("The install folder has no parent.")?;
    fs::create_dir_all(parent)?;
    let path = parent.join(format!(".fenice-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path)?;
    Ok(Workspace(path))
}

#[cfg(target_os = "macos")]
fn place(
    staging: &Path,
    workspace: &Path,
    cancel: &Cancel,
    report: &dyn Fn(String, Option<f32>),
) -> Result<Vec<PathBuf>> {
    let mut bundles: Vec<PathBuf> = fs::read_dir(staging)?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "app"))
        .collect();
    bundles.sort();
    if bundles.is_empty() {
        anyhow::bail!("No macOS .app bundle found in the package.");
    }

    for bundle in &bundles {
        report(format!("Injecting Fenice mod into {}…", file_name(bundle)), None);
        let _ = crate::client_mod::inject_staged(bundle);
        report(format!("Re-signing {}…", file_name(bundle)), None);
        crate::sign::resign(bundle)?;
    }

    cancel.check()?;
    let mut installed = Vec::new();
    for bundle in &bundles {
        let destination = platform::applications().join(file_name(bundle));
        report(format!("Installing {}…", file_name(bundle)), None);
        platform::quit_running(&destination)?;
        replace(&destination, bundle, workspace)?;
        installed.push(destination);
    }
    Ok(installed)
}

#[cfg(not(target_os = "macos"))]
fn place(
    staging: &Path,
    workspace: &Path,
    cancel: &Cancel,
    report: &dyn Fn(String, Option<f32>),
) -> Result<Vec<PathBuf>> {
    cancel.check()?;
    let destination = platform::install_dir();
    let _ = crate::client_mod::inject_staged(staging);
    report("Installing Discord Phoenix…".into(), None);
    platform::quit_running(&destination)?;
    replace(&destination, staging, workspace)?;
    // A missing shortcut doesn't make the install fail: Phoenix is still there and Fenice can open it.
    #[cfg(windows)]
    let _ = platform::create_shortcut(&destination);
    #[cfg(target_os = "linux")]
    let _ = platform::create_desktop_entry(&destination);
    Ok(vec![destination])
}

/// Swaps `new` into `destination`, restoring the old copy if the swap fails.
fn replace(destination: &Path, new: &Path, workspace: &Path) -> Result<()> {
    let backup = workspace.join("previous");
    let had_previous = destination.exists();
    if had_previous {
        let _ = fs::remove_dir_all(&backup);
        fs::rename(destination, &backup)
            .with_context(|| format!("Could not move the old {} aside.", file_name(destination)))?;
    }
    if let Err(error) = move_dir(new, destination) {
        if had_previous {
            let _ = fs::rename(&backup, destination);
        }
        return Err(error).with_context(|| format!("Could not install {}.", file_name(destination)));
    }
    if had_previous {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

fn move_dir(from: &Path, to: &Path) -> Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        #[cfg(target_os = "macos")]
        Err(_) => {
            // Different volumes: ditto keeps permissions, symlinks and extended attributes.
            let status = std::process::Command::new("/usr/bin/ditto").arg(from).arg(to).status()?;
            anyhow::ensure!(status.success(), "ditto exited with {status}");
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        Err(error) => Err(error.into()),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}
