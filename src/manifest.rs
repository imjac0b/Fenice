//! Mirrors `downloadDesktop` in DiscordPhoenixPatcher's src/lib/desktop/download.ts.

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;

use crate::platform::{Arch, MANIFEST_PLATFORM};

/// The latest full Phoenix desktop package, as listed in Discord's update manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub sha256: String,
    pub size: u64,
    pub url: String,
    pub arch: Arch,
}

#[derive(Deserialize)]
struct Response {
    full: Option<Full>,
}

#[derive(Deserialize)]
struct Full {
    host_version: Vec<i64>,
    package_sha256: String,
    package_size: i64,
    url: String,
}

pub fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        // Refuse redirects, like the web patcher does.
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_connect(Some(std::time::Duration::from_secs(30)))
        .build()
        .into()
}

pub fn latest(arch: Arch) -> Result<Release> {
    latest_for(MANIFEST_PLATFORM, arch)
}

/// The latest release for any platform; the app only ever asks for its own.
pub(crate) fn latest_for(platform: &str, arch: Arch) -> Result<Release> {
    let url = format!(
        "https://updates.discord.com/distributions/phoenix/manifests/latest?platform={platform}&arch={}&channel=development",
        arch.name()
    );
    let mut response = agent()
        .get(&url)
        .header("Cache-Control", "no-cache")
        .call()
        .map_err(|error| anyhow!("Could not reach Discord's update server: {error}"))?;
    let status = response.status().as_u16();
    if status != 200 {
        bail!("Discord's desktop manifest returned HTTP {status}.");
    }
    let body = response.body_mut().read_to_vec()?;
    let full = serde_json::from_slice::<Response>(&body)
        .ok()
        .and_then(|response| response.full)
        .filter(|full| {
            !full.host_version.is_empty()
                && full.host_version.iter().all(|part| *part >= 0)
                && full.package_size > 0
                && full.package_sha256.len() == 64
                && full
                    .package_sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or_else(|| anyhow!("Missing full package in Discord's desktop manifest."))?;

    let version = full
        .host_version
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(".");
    let expected = format!(
        "https://development.dl2.discordapp.net/distro/phoenix/development/{platform}/{}/{version}/full.distro",
        arch.name()
    );
    // Same origin and path as the web patcher checks; a query string is allowed.
    let path = full.url.split(['?', '#']).next().unwrap_or_default();
    if path != expected {
        bail!("Unexpected desktop package URL in Discord's manifest.");
    }

    Ok(Release {
        version,
        sha256: full.package_sha256,
        size: full.package_size as u64,
        url: full.url,
        arch,
    })
}
