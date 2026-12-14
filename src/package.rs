//! Downloads `full.distro`, checks it, and unpacks its `files/` tree with the host patched on the way
//! out. Port of `desktopFiles` and `extractDesktop` from DiscordPhoenixPatcher.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail};
use sha2::{Digest, Sha256};

use crate::installer::Cancel;
use crate::manifest::{self, Release};
use crate::platform::{Arch, EXECUTABLES};

/// Streams the package through SHA-256 and the Brotli decoder into `tar`.
pub fn download(
    release: &Release,
    tar: &Path,
    cancel: &Cancel,
    mut on_progress: impl FnMut(u64),
) -> Result<()> {
    let response = manifest::agent()
        .get(&release.url)
        .call()
        .map_err(|error| anyhow!("Could not download Phoenix: {error}"))?;
    let status = response.status().as_u16();
    if status != 200 {
        bail!("Discord's desktop package returned HTTP {status}.");
    }
    if let Some(length) = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
        && length != release.size
    {
        bail!("Discord's desktop package size differs from its manifest.");
    }

    let mut source = Hashing {
        inner: response.into_body().into_reader(),
        hash: Sha256::new(),
        read: 0,
        cancel,
        on_progress: &mut on_progress,
    };
    let mut output = BufWriter::new(File::create(tar)?);
    {
        let mut decoder = brotli_decompressor::Decompressor::new(&mut source, 1 << 16);
        io::copy(&mut decoder, &mut output).map_err(|error| {
            if cancel.is_cancelled() {
                anyhow!(crate::installer::Cancelled)
            } else if error.kind() == io::ErrorKind::InvalidData {
                anyhow!("The desktop package is not valid Brotli data.")
            } else {
                anyhow!("The download failed: {error}")
            }
        })?;
    }
    output.flush()?;
    // Drain anything after the Brotli stream so the hash covers the whole file.
    io::copy(&mut source, &mut io::sink())?;

    if source.read != release.size {
        bail!("The download ended unexpectedly.");
    }
    let digest = source.hash.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if hex != release.sha256 {
        bail!("The downloaded package does not match Discord's SHA-256 digest.");
    }
    Ok(())
}

struct Hashing<'a, R, F> {
    inner: R,
    hash: Sha256,
    read: u64,
    cancel: &'a Cancel,
    on_progress: &'a mut F,
}

impl<R: Read, F: FnMut(u64)> Read for Hashing<'_, R, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("cancelled"));
        }
        let count = self.inner.read(buf)?;
        self.hash.update(&buf[..count]);
        self.read += count as u64;
        (self.on_progress)(self.read);
        Ok(count)
    }
}

/// Unpacks the decompressed tar's `files/` tree into `directory`, patching the Phoenix host.
pub fn extract(
    tar: &Path,
    directory: &Path,
    arch: Arch,
    cancel: &Cancel,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<()> {
    let mut file = File::open(tar)?;
    let total = file.metadata()?.len();
    let mut names = HashSet::new();
    let mut long_name: Option<String> = None;
    let mut offset = 0u64;

    loop {
        cancel.check()?;
        let mut header = [0u8; 512];
        read_exactly(&mut file, &mut header)?;
        if header.iter().all(|&b| b == 0) {
            break;
        }

        let checksum = octal_field(&header[148..156])?;
        let mut unsigned = header;
        unsigned[148..156].fill(b' ');
        if unsigned.iter().map(|&b| b as u64).sum::<u64>() != checksum {
            bail!("Invalid desktop tar header checksum.");
        }

        let size = octal_field(&header[124..136])?;
        let padding = (512 - size % 512) % 512;
        let start = offset + 512;
        offset = start + size + padding;
        let kind = header[156];

        if kind == b'L' {
            // GNU long-name record, used for paths inside the macOS bundle.
            let mut name = vec![0; size as usize];
            read_exactly(&mut file, &mut name)?;
            long_name = Some(string_field(&name));
            file.seek(SeekFrom::Start(offset))?;
            continue;
        }
        let path = long_name.take().unwrap_or_else(|| string_field(&header[0..100]));
        if path == "delta_manifest.json" {
            file.seek(SeekFrom::Start(offset))?;
            continue;
        }
        let name = match path.strip_prefix("files/") {
            Some(name) if kind == 0 || kind == b'0' => name.to_owned(),
            _ => bail!("Unexpected desktop tar entry: {path}"),
        };
        let parts: Vec<&str> = name.split('/').collect();
        if parts.iter().any(|part| part.is_empty() || *part == "." || *part == "..")
            || name.contains(['\\', ':', '\0'])
            || (cfg!(windows) && parts.iter().any(|part| part.ends_with([' ', '.'])))
            || !names.insert(name.clone())
        {
            bail!("Invalid or duplicate desktop file: {name}");
        }

        let destination = parts.iter().fold(directory.to_path_buf(), |path, part| path.join(part));
        fs::create_dir_all(destination.parent().unwrap())?;
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
            .with_context(|| format!("Could not create {name}."))?;

        on_progress(start, total);
        if EXECUTABLES.contains(&name.as_str()) {
            let mut bytes = vec![0; size as usize];
            read_exactly(&mut file, &mut bytes)?;
            crate::patch::patch(&mut bytes, arch)?;
            writer.write_all(&bytes)?;
        } else {
            let copied = io::copy(&mut (&mut file).take(size), &mut writer)?;
            if copied != size {
                bail!("Incomplete desktop tar archive.");
            }
        }
        drop(writer);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = octal_field(&header[100..108])? as u32 & 0o777;
            fs::set_permissions(&destination, fs::Permissions::from_mode(permissions))?;
        }
        file.seek(SeekFrom::Start(offset))?;
    }

    if !EXECUTABLES.iter().any(|path| names.contains(*path)) {
        bail!("The archive is missing {}.", EXECUTABLES.join(" or "));
    }
    Ok(())
}

fn read_exactly(file: &mut File, buffer: &mut [u8]) -> Result<()> {
    file.read_exact(buffer).map_err(|_| anyhow!("Incomplete desktop tar archive."))
}

fn string_field(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn octal_field(bytes: &[u8]) -> Result<u64> {
    let field = string_field(bytes);
    let field = field.trim();
    if field.is_empty() || !field.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        bail!("Invalid number in the desktop tar header.");
    }
    Ok(u64::from_str_radix(field, 8)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Downloads every desktop build and patches its host in memory. Slow and online, so opt-in:
    /// `FENICE_TEST_DIR=/some/dir cargo test --release -- --ignored real_packages --nocapture`.
    /// The unpatched hosts are left in that folder for comparison with the web patcher.
    /// Set `FENICE_TEST_PLATFORM=osx` (or `win`, `linux`) to test one platform only.
    #[test]
    #[ignore]
    fn real_packages() {
        let out = PathBuf::from(std::env::var("FENICE_TEST_DIR").expect("set FENICE_TEST_DIR"));
        let targets = [
            ("osx", Arch::Arm64, &["Discord Development.app/Contents/MacOS/Discord Development", "Discord Phoenix.app/Contents/MacOS/Discord"][..]),
            ("osx", Arch::X64, &["Discord Development.app/Contents/MacOS/Discord Development", "Discord Phoenix.app/Contents/MacOS/Discord"][..]),
            ("win", Arch::X64, &["DiscordDevelopment.exe", "Discord.exe"][..]),
            ("win", Arch::Arm64, &["DiscordDevelopment.exe", "Discord.exe"][..]),
            ("linux", Arch::X64, &["bin/DiscordDevelopment", "bin/discord-phoenix"][..]),
            ("linux", Arch::Arm64, &["bin/DiscordDevelopment", "bin/discord-phoenix"][..]),
        ];
        let only = std::env::var("FENICE_TEST_PLATFORM").ok();
        let handles: Vec<_> = targets
            .into_iter()
            .filter(|(platform, ..)| only.as_deref().is_none_or(|only| only == *platform))
            .map(|(platform, arch, executables)| {
                let out = out.clone();
                std::thread::spawn(move || -> Result<String> {
                    let release = manifest::latest_for(platform, arch)?;
                    let tar = out.join(format!("{platform}-{}.tar", arch.name()));
                    download(&release, &tar, &Cancel::default(), |_| {})?;
                    let host = find(&tar, executables)?;
                    let _ = fs::remove_file(&tar);
                    let mut bytes = host.clone();
                    let offsets = crate::patch::patch(&mut bytes, arch)?;
                    let path = out.join(format!("{platform}-{}.host", arch.name()));
                    fs::write(&path, &host)?;
                    Ok(format!("{platform} {} {} offsets {offsets:?}", arch.name(), release.version))
                })
            })
            .collect();
        let mut failed = false;
        for handle in handles {
            match handle.join().unwrap() {
                Ok(line) => println!("OK {line}"),
                Err(error) => {
                    failed = true;
                    println!("FAILED {error:#}");
                }
            }
        }
        assert!(!failed);
    }

    use std::path::PathBuf;

    /// Installs into FENICE_TEST_DIR instead of the real location: download, patch, extract and,
    /// on macOS, re-sign (which also runs `codesign --verify --strict`).
    #[test]
    #[ignore]
    fn extract_and_sign() {
        let out = PathBuf::from(std::env::var("FENICE_TEST_DIR").expect("set FENICE_TEST_DIR"));
        let release = manifest::latest(crate::platform::host_arch()).unwrap();
        let tar = out.join("host.tar");
        let staging = out.join("staging");
        let _ = fs::remove_dir_all(&staging);
        download(&release, &tar, &Cancel::default(), |_| {}).unwrap();
        extract(&tar, &staging, release.arch, &Cancel::default(), |_, _| {}).unwrap();
        fs::remove_file(&tar).unwrap();
        #[cfg(target_os = "macos")]
        for entry in fs::read_dir(&staging).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "app") {
                crate::sign::resign(&path).unwrap();
                println!("signed {}", path.display());
            }
        }
    }

    fn find(tar: &Path, executables: &[&str]) -> Result<Vec<u8>> {
        let mut file = File::open(tar)?;
        let mut long_name = None;
        let mut offset = 0u64;
        loop {
            let mut header = [0u8; 512];
            read_exactly(&mut file, &mut header)?;
            if header.iter().all(|&b| b == 0) {
                bail!("No host executable in the package.");
            }
            let size = octal_field(&header[124..136])?;
            offset += 512 + size + (512 - size % 512) % 512;
            let mut data = vec![0; size as usize];
            read_exactly(&mut file, &mut data)?;
            if header[156] == b'L' {
                long_name = Some(string_field(&data));
            } else {
                let path = long_name.take().unwrap_or_else(|| string_field(&header[0..100]));
                if executables.iter().any(|name| path == format!("files/{name}")) {
                    return Ok(data);
                }
            }
            file.seek(SeekFrom::Start(offset))?;
        }
    }
}
