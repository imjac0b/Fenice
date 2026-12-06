//! Ad-hoc re-signs the patched bundle, following DiscordPhoenixPatcher PR #5 (scripts/macosSign.ts).
//!
//! Patching 8 bytes of `__TEXT,__text` breaks one CodeDirectory page hash, so macOS SIGKILLs the app
//! with "Invalid Page" the moment that page is loaded. Re-signing the outer bundle fixes the hash.
//! Only the outer `.app` is signed (no `--deep`) so Discord's helper apps keep their own signatures.

use std::path::Path;
use std::process::Command;

use anyhow::{Result, bail};

const CODESIGN: &str = "/usr/bin/codesign";

const ALLOWED_PREFIXES: &[&str] = &[
    "com.apple.security.automation.",
    "com.apple.security.cs.",
    "com.apple.security.device.",
    "com.apple.security.files.",
    "com.apple.security.network.",
    "com.apple.security.personal-information.",
];
const ALLOWED_EXACT: &[&str] = &["com.apple.security.print"];

pub fn resign(app: &Path) -> Result<()> {
    let entitlements = safe_entitlements(app)?;
    let file = std::env::temp_dir().join(format!(
        "fenice-entitlements-{}-{}.plist",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    plist::to_file_xml(&file, &entitlements)?;
    let result = (|| {
        let app = app.to_string_lossy();
        let file = file.to_string_lossy();
        run(&["--force", "--sign", "-", "--options", "runtime", "--entitlements", &file, &app])?;
        run(&["--verify", "--strict", &app])
    })();
    let _ = std::fs::remove_file(&file);
    result.map(drop)
}

/// Ad-hoc signs a standalone `.dylib` so Hardened Runtime can load it cleanly.
pub fn sign_dylib(dylib: &Path) -> Result<()> {
    let path = dylib.to_string_lossy();
    run(&["--force", "--sign", "-", &path]).map(drop)
}

/// Keeps boolean, non-team-bound entitlements and adds library validation opt-out.
fn safe_entitlements(app: &Path) -> Result<plist::Dictionary> {
    let mut result = plist::Dictionary::new();
    match run(&["-d", "--entitlements", "-", "--xml", &app.to_string_lossy()]) {
        Ok(xml) if !xml.is_empty() => {
            if let Ok(plist::Value::Dictionary(dictionary)) = plist::from_bytes(&xml) {
                for (key, value) in dictionary {
                    // Team-bound keys (keychain-access-groups, com.apple.developer.*,
                    // application-identifier) fall outside the allow-list and would get an
                    // ad-hoc app killed at launch.
                    let allowed = ALLOWED_EXACT.contains(&key.as_str())
                        || ALLOWED_PREFIXES.iter().any(|prefix| key.starts_with(prefix));
                    if let (true, plist::Value::Boolean(flag)) = (allowed, value) {
                        result.insert(key, plist::Value::Boolean(flag));
                    }
                }
            }
        }
        Ok(_) => {}
        // An unsigned bundle has no entitlements to carry over.
        Err(error) if error.to_string().contains("not signed at all") => {}
        Err(error) => return Err(error),
    }
    // Ad-hoc signing clears Discord's Team ID, so Hardened Runtime needs library validation opt-out,
    // plus unsigned executable memory for Fenice's in-process native GPUI Settings hooks.
    result.insert(
        "com.apple.security.cs.disable-library-validation".into(),
        plist::Value::Boolean(true),
    );
    result.insert(
        "com.apple.security.cs.allow-unsigned-executable-memory".into(),
        plist::Value::Boolean(true),
    );
    result.insert(
        "com.apple.security.cs.allow-jit".into(),
        plist::Value::Boolean(true),
    );
    Ok(result)
}

fn run(arguments: &[&str]) -> Result<Vec<u8>> {
    // `output` drains stdout and stderr together, so a chatty codesign can't deadlock on a pipe.
    let output = Command::new(CODESIGN).args(arguments).output()?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if detail.is_empty() {
            bail!("codesign failed: exit code {}", output.status.code().unwrap_or(-1));
        }
        bail!("codesign failed: {detail}");
    }
    Ok(output.stdout)
}
