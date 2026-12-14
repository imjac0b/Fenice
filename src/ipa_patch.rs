//! Patches a stable Discord iOS `.ipa` so it boots Discord Phoenix past the access experiment and
//! Nitro gate.
//!
//! Two binaries inside the app are patched:
//!
//! 1. **`PhoenixFatClient.framework`** — the bundled Rust Phoenix host. Like the desktop host it gates
//!    itself behind the `*-phoenix-app-access` experiment (and shows "Get Nitro" when the gate is
//!    closed); Fenice runs the same access-gate patch on it (see [`crate::patch`]).
//! 2. **`DiscordExtensionShared.framework`** — the native launcher's input. At startup
//!    `DCDPhoenixLaunchManager` reads `NSUserDefaults.phoenixLaunchClient`; if it is nil (or not the
//!    string `"phoenix"`) it boots React Native. On iOS the React Native layer decides eligibility
//!    (Nitro/rollout) and only sets that value once you pass — so without Nitro it stays nil and the
//!    app always boots React Native, before Phoenix's own gate ever runs. Fenice overwrites the
//!    `phoenixLaunchClient` getter so it returns the small string `"phoenix"` unconditionally. The
//!    launcher then runs its normal path (valid, non-nil, equal to `"phoenix"`), `dlopen`s the bundled
//!    `PhoenixFatClient` and boots Phoenix. `"phoenix"` is 7 bytes, so it is a Swift *small string*
//!    held inline in the return registers — no allocation, ARC-safe.
//!
//! The patched `.ipa` is **unsigned**: patching the Mach-Os invalidates the bundle's code signature.
//! Install it with a sideloading tool that re-signs for your device (TrollStore, Sideloadly, AltStore).

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::installer::Cancel;
use crate::patch;
use crate::platform::Arch;

/// Path suffix, inside a Discord `.app`, of the bundled Phoenix host (access-gate patch).
const PHOENIX_FRAMEWORK: &str = "/Frameworks/PhoenixFatClient.framework/PhoenixFatClient";
/// Path suffix of the framework defining the launch-client getter (force-launch patch).
const EXT_SHARED_FRAMEWORK: &str = "/Frameworks/DiscordExtensionShared.framework/DiscordExtensionShared";
/// Mangled symbol of `static NSUserDefaults.phoenixLaunchClient: String?` getter (ExtensionCommonSwift).
const LAUNCH_CLIENT_GETTER: &str =
    "_$sSo14NSUserDefaultsC20ExtensionCommonSwiftE19phoenixLaunchClientSSSgvgZ";

/// `arm64` that returns the Swift small string `"phoenix"`: `x0` holds the 7 inline bytes, `x1` holds
/// the small-string discriminator (`0xE7` = flags | count 7) — exactly the value the launcher compares
/// `phoenixLaunchClient` against. Overwrites the start of the getter; the rest becomes dead code.
///
/// ```text
/// movz x0, #0x6870              ; "ph"
/// movk x0, #0x656f, lsl #16     ; "oe"
/// movk x0, #0x696e, lsl #32     ; "ni"
/// movk x0, #0x78,   lsl #48     ; "x"
/// movz x1, #0xe700, lsl #48     ; small-string header, count 7
/// ret
/// ```
const RETURN_PHOENIX: [u8; 24] = [
    0x00, 0x0e, 0x8d, 0xd2, // movz x0, #0x6870
    0xe0, 0xad, 0xac, 0xf2, // movk x0, #0x656f, lsl #16
    0xc0, 0x2d, 0xcd, 0xf2, // movk x0, #0x696e, lsl #32
    0x00, 0x0f, 0xe0, 0xf2, // movk x0, #0x78,   lsl #48
    0x01, 0xe0, 0xfc, 0xd2, // movz x1, #0xe700, lsl #48
    0xc0, 0x03, 0x5f, 0xd6, // ret
];

/// What Fenice patched inside the IPA.
enum Target {
    /// Patch the Phoenix host's `*-phoenix-app-access` experiment evaluators.
    AccessGate,
    /// Force the `phoenixLaunchClient` getter to return `"phoenix"` so the launcher boots Phoenix.
    LaunchClient,
}

pub struct Patched {
    pub output: PathBuf,
    /// Access-gate functions overwritten in `PhoenixFatClient`.
    pub gate_sites: usize,
    /// Whether the `phoenixLaunchClient` getter was overwritten in `DiscordExtensionShared`.
    pub forced_launch: bool,
}

/// Patches the Phoenix host and the native launch-client getter inside `input`, writing a new `.ipa`
/// to `output`.
///
/// iOS binaries are always arm64, so patches run with [`Arch::Arm64`]. Every entry other than the two
/// patched Mach-Os is copied across without recompressing.
pub fn patch_ipa(
    input: &Path,
    output: &Path,
    cancel: &Cancel,
    report: &dyn Fn(String, Option<f32>),
) -> Result<Patched> {
    report("Reading the IPA…".into(), None);
    let reader = BufReader::new(File::open(input).context("Could not open the IPA.")?);
    let mut archive = ZipArchive::new(reader).context("The IPA is not a valid zip archive.")?;

    // Locate the binaries to patch. by_index_raw reads the entry header only (no decompression).
    let mut phoenix = None;
    let mut ext_shared = None;
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index)?;
        if !entry.is_file() {
            continue;
        }
        let name = entry.name();
        if name.ends_with(PHOENIX_FRAMEWORK) {
            phoenix = Some(index);
        } else if name.ends_with(EXT_SHARED_FRAMEWORK) {
            ext_shared = Some(index);
        }
    }
    let Some(phoenix_index) = phoenix else {
        bail!(
            "No PhoenixFatClient.framework inside the IPA. This needs a recent stable Discord iOS build that bundles Phoenix."
        );
    };

    // Stage next to the target so a failure (or cancellation) never leaves a half-written .ipa.
    let mut temp = output.as_os_str().to_owned();
    temp.push(".part");
    let temp = PathBuf::from(temp);
    let _ = std::fs::remove_file(&temp);
    let result = write_patched(&mut archive, phoenix_index, ext_shared, &temp, cancel, report);
    match result {
        Ok((gate_sites, forced_launch)) => {
            std::fs::rename(&temp, output).context("Could not save the output IPA.")?;
            Ok(Patched { output: output.to_owned(), gate_sites, forced_launch })
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error)
        }
    }
}

fn write_patched(
    archive: &mut ZipArchive<BufReader<File>>,
    phoenix_index: usize,
    ext_shared_index: Option<usize>,
    temp: &Path,
    cancel: &Cancel,
    report: &dyn Fn(String, Option<f32>),
) -> Result<(usize, bool)> {
    let writer = BufWriter::new(File::create(temp).context("Could not create the output IPA.")?);
    let mut zip = ZipWriter::new(writer);

    let total = archive.len();
    let mut gate_sites = 0;
    let mut forced_launch = false;
    for index in 0..total {
        cancel.check()?;
        let target = if index == phoenix_index {
            Some(Target::AccessGate)
        } else if Some(index) == ext_shared_index {
            Some(Target::LaunchClient)
        } else {
            None
        };

        let Some(target) = target else {
            report("Repackaging the IPA…".into(), Some(index as f32 / total as f32));
            let entry = archive.by_index_raw(index)?;
            zip.raw_copy_file(entry).context("Could not copy an entry into the output IPA.")?;
            continue;
        };

        let mut entry = archive.by_index(index)?;
        let method = entry.compression();
        let mode = entry.unix_mode().unwrap_or(0o755);
        let modified = entry.last_modified();
        let name = entry.name().to_owned();
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes).context("Could not read a binary from the IPA.")?;
        drop(entry);

        match target {
            Target::AccessGate => {
                report("Patching the Phoenix access gate…".into(), Some(index as f32 / total as f32));
                let offsets = patch::patch(&mut bytes, Arch::Arm64)
                    .context("Could not patch the Phoenix framework.")?;
                gate_sites = offsets.len();
            }
            Target::LaunchClient => {
                report("Forcing the Phoenix launch client…".into(), Some(index as f32 / total as f32));
                forced_launch = patch_launch_client(&mut bytes).context("Could not patch the launcher.")?;
            }
        }

        report("Repackaging a binary…".into(), Some(index as f32 / total as f32));
        // Only `deflate` is compiled in, so anything else falls back to it; the bytes recompress.
        let stored = method == CompressionMethod::Stored;
        let mut options = SimpleFileOptions::default()
            .compression_method(if stored { CompressionMethod::Stored } else { CompressionMethod::Deflated })
            .unix_permissions(mode)
            .large_file(bytes.len() as u64 > u32::MAX as u64);
        if let Some(modified) = modified {
            options = options.last_modified_time(modified);
        }
        zip.start_file(&name, options)?;
        zip.write_all(&bytes).context("Could not write a patched binary.")?;
    }

    report("Finalizing the IPA…".into(), None);
    zip.finish().context("Could not finalize the output IPA.")?;
    Ok((gate_sites, forced_launch))
}

/// Overwrites the `phoenixLaunchClient` getter so it returns the small string `"phoenix"`. Returns
/// whether the symbol was found. The getter body (which builds the `"launch_client"` key and reads
/// `UserDefaults`) is far larger than [`RETURN_PHOENIX`], so the tail becomes unreachable dead code.
fn patch_launch_client(bytes: &mut [u8]) -> Result<bool> {
    let Some(offset) = symbol_file_offset(bytes, LAUNCH_CLIENT_GETTER)? else {
        return Ok(false);
    };
    let end = offset
        .checked_add(RETURN_PHOENIX.len())
        .filter(|end| *end <= bytes.len())
        .context("The launch-client getter points outside the binary.")?;
    bytes[offset..end].copy_from_slice(&RETURN_PHOENIX);
    Ok(true)
}

/// Finds a symbol in a thin 64-bit Mach-O's symbol table and maps its address to a file offset.
fn symbol_file_offset(bytes: &[u8], symbol: &str) -> Result<Option<usize>> {
    if read_u32(bytes, 0) != Some(0xFEED_FACF) {
        bail!("DiscordExtensionShared is not a thin 64-bit Mach-O.");
    }
    let ncmds = read_u32(bytes, 16).context("Truncated Mach-O header.")? as usize;
    let mut segments: Vec<(u64, u64, u64)> = Vec::new(); // (vmaddr, vmsize, fileoff)
    let mut symtab: Option<(usize, usize, usize)> = None; // (symoff, nsyms, stroff)

    let mut command = 32usize;
    for _ in 0..ncmds {
        let kind = read_u32(bytes, command).context("Truncated Mach-O load command.")?;
        let size = read_u32(bytes, command + 4).context("Truncated Mach-O load command.")? as usize;
        if size < 8 || command.checked_add(size).is_none_or(|end| end > bytes.len()) {
            bail!("Invalid Mach-O load command.");
        }
        match kind {
            0x19 => {
                // LC_SEGMENT_64: vmaddr @ +24, vmsize @ +32, fileoff @ +40.
                let vmaddr = read_u64(bytes, command + 24).context("Truncated segment.")?;
                let vmsize = read_u64(bytes, command + 32).context("Truncated segment.")?;
                let fileoff = read_u64(bytes, command + 40).context("Truncated segment.")?;
                segments.push((vmaddr, vmsize, fileoff));
            }
            0x2 => {
                // LC_SYMTAB: symoff, nsyms, stroff, strsize.
                let symoff = read_u32(bytes, command + 8).context("Truncated symtab.")? as usize;
                let nsyms = read_u32(bytes, command + 12).context("Truncated symtab.")? as usize;
                let stroff = read_u32(bytes, command + 16).context("Truncated symtab.")? as usize;
                symtab = Some((symoff, nsyms, stroff));
            }
            _ => {}
        }
        command += size;
    }

    let Some((symoff, nsyms, stroff)) = symtab else {
        return Ok(None);
    };
    let wanted = symbol.as_bytes();
    for index in 0..nsyms {
        // nlist_64: n_strx(u32), n_type(u8), n_sect(u8), n_desc(u16), n_value(u64) = 16 bytes.
        let entry = symoff + index * 16;
        let Some(n_strx) = read_u32(bytes, entry) else { break };
        let n_type = match bytes.get(entry + 4) {
            Some(value) => *value,
            None => break,
        };
        // Only defined symbols (N_SECT, type bits 0xE == 0xE) carry a usable address.
        if n_type & 0x0E != 0x0E {
            continue;
        }
        let name_start = stroff + n_strx as usize;
        let name_end = match bytes[name_start.min(bytes.len())..].iter().position(|&b| b == 0) {
            Some(nul) => name_start + nul,
            None => continue,
        };
        if &bytes[name_start..name_end] != wanted {
            continue;
        }
        let Some(address) = read_u64(bytes, entry + 8) else { continue };
        let offset = segments
            .iter()
            .find(|(vmaddr, vmsize, _)| address >= *vmaddr && address < vmaddr + vmsize)
            .map(|(vmaddr, _, fileoff)| (address - vmaddr + fileoff) as usize)
            .context("The launch-client getter is outside every segment.")?;
        return Ok(Some(offset));
    }
    Ok(None)
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Patches a real decrypted Discord `.ipa` and checks the output unzips, the Phoenix framework
    /// carries the access-gate patch, and the launch-client getter now returns `"phoenix"`. Opt-in:
    /// `FENICE_IPA=/path/to/discord.ipa cargo test --release -- --ignored patches_real_ipa --nocapture`.
    /// Set `FENICE_IPA_OUT` to keep the patched IPA at a chosen path.
    #[test]
    #[ignore]
    fn patches_real_ipa() {
        let input = PathBuf::from(std::env::var("FENICE_IPA").expect("set FENICE_IPA"));
        let keep = std::env::var("FENICE_IPA_OUT").ok().map(PathBuf::from);
        let output = keep
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join(format!("fenice-ipa-test-{}.ipa", std::process::id())));
        let _ = std::fs::remove_file(&output);

        let patched = patch_ipa(&input, &output, &Cancel::default(), &|status, fraction| {
            if let Some(fraction) = fraction {
                println!("{status} {:.0}%", fraction * 100.0);
            } else {
                println!("{status}");
            }
        })
        .expect("patch_ipa failed");

        println!("gate sites: {}, forced launch: {}", patched.gate_sites, patched.forced_launch);
        assert!(patched.gate_sites > 0, "no access-gate functions were patched");
        assert!(patched.forced_launch, "launch-client getter was not patched");

        let mut archive =
            ZipArchive::new(BufReader::new(File::open(&output).unwrap())).expect("output is not a zip");
        let (mut phoenix, mut ext_shared) = (Vec::new(), Vec::new());
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            if entry.name().ends_with(PHOENIX_FRAMEWORK) {
                entry.read_to_end(&mut phoenix).unwrap();
            } else if entry.name().ends_with(EXT_SHARED_FRAMEWORK) {
                entry.read_to_end(&mut ext_shared).unwrap();
            }
        }
        // Phoenix access-gate patch is idempotent.
        assert!(!phoenix.is_empty(), "Phoenix framework missing from output");
        let before = phoenix.clone();
        let again = patch::patch(&mut phoenix, Arch::Arm64).expect("re-patch failed");
        assert_eq!(again.len(), patched.gate_sites, "patched-site count is not stable");
        assert_eq!(before, phoenix, "Phoenix framework was not already patched");

        // The getter now begins with the return-"phoenix" stub.
        assert!(!ext_shared.is_empty(), "DiscordExtensionShared missing from output");
        let offset = symbol_file_offset(&ext_shared, LAUNCH_CLIENT_GETTER).unwrap().expect("symbol gone");
        assert_eq!(&ext_shared[offset..offset + RETURN_PHOENIX.len()], &RETURN_PHOENIX, "getter not forced");

        if keep.is_some() {
            println!("kept patched IPA at {}", output.display());
        } else {
            let _ = std::fs::remove_file(&output);
        }
    }
}
