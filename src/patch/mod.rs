//! Port of DiscordPhoenixPatcher's `patchPhoenixHost` (src/native/host.ts, macho.ts, pe.ts, elf.ts).
//!
//! The Phoenix host gates access behind the `2026-11-phoenix-app-access` and (since 2.0.101024)
//! `2026-12-phoenix-app-access-desktop` experiments. The patch finds every function referencing
//! each present experiment's table entry and makes it return `Some(true)`.

mod elf;
pub mod macho;
mod pe;

use std::collections::{BTreeSet, HashSet};
use std::ops::Range;

use anyhow::{Result, anyhow, bail};

use crate::platform::Arch;

// The gate moved from a shared experiment to a platform-specific one in 2.0.101024,
// so every experiment present in the host is patched.
// Later monthly names are listed ahead of time, matching the web patcher.
pub const EXPERIMENTS: &[&str] = &[
    "2026-11-phoenix-app-access",
    "2026-12-phoenix-app-access",
    "2026-12-phoenix-app-access-desktop",
    "2027-01-phoenix-app-access",
    "2027-01-phoenix-app-access-desktop",
    "2027-02-phoenix-app-access",
    "2027-02-phoenix-app-access-desktop",
    "2027-03-phoenix-app-access",
    "2027-03-phoenix-app-access-desktop",
];

impl Arch {
    fn macho_machine(self) -> u32 {
        match self {
            Arch::Arm64 => 0x0100_000C,
            Arch::X64 => 0x0100_0007,
        }
    }

    fn pe_machine(self) -> u16 {
        match self {
            Arch::Arm64 => 0xAA64,
            Arch::X64 => 0x8664,
        }
    }

    fn elf_machine(self) -> u16 {
        match self {
            Arch::Arm64 => 0xB7,
            Arch::X64 => 0x3E,
        }
    }

    fn elf_relative_type(self) -> u64 {
        match self {
            Arch::Arm64 => 1027,
            Arch::X64 => 8,
        }
    }

    /// `mov w0, #1; ret` on arm64, `mov al, 1; ret` on x86_64.
    fn return_true(self) -> &'static [u8] {
        match self {
            Arch::Arm64 => &[0x20, 0x00, 0x80, 0x52, 0xC0, 0x03, 0x5F, 0xD6],
            Arch::X64 => &[0xB0, 0x01, 0xC3],
        }
    }
}

/// Virtual addresses of an instruction sequence that loads the experiment's table entry.
#[derive(Clone, Copy)]
pub(crate) struct CodeRange {
    pub start: u64,
    pub end: u64,
}

/// A mapped region of the image: its virtual address and where its bytes sit in the file.
#[derive(Clone)]
pub(crate) struct Section {
    pub address: u64,
    pub range: Range<usize>,
}

/// Finds the function containing a reference and returns its offset from the start of the code section.
pub(crate) type FunctionLookup<'a> = Box<dyn Fn(CodeRange, usize) -> Result<usize> + 'a>;

struct Image<'a> {
    code: Section,
    rodata: Section,
    data_segments: Vec<Section>,
    relocations: Vec<(u64, u64)>,
    decode_pointer: Box<dyn Fn(u64) -> Option<u64> + 'a>,
    find_function: FunctionLookup<'a>,
}

/// Patches a Mach-O, PE, or ELF Phoenix host in place and returns the file offsets that were overwritten.
pub fn patch(bytes: &mut [u8], arch: Arch) -> Result<Vec<usize>> {
    let (code_start, evaluators) = {
        let bytes: &[u8] = bytes;
        let image = if bytes.starts_with(b"MZ") {
            let pe = std::rc::Rc::new(pe::Pe::parse(bytes)?);
            if pe.machine != arch.pe_machine() {
                bail!("Phoenix host PE architecture does not match {}.", arch.name());
            }
            let code = pe.section(".text", true)?;
            Image {
                rodata: pe.section(".rdata", false)?,
                data_segments: pe.data_sections(),
                relocations: Vec::new(),
                // PE stores absolute pointers in the image.
                decode_pointer: Box::new(Some),
                find_function: pe.clone().function_lookup(code.clone())?,
                code,
            }
        } else if read_u32(bytes, 0) == Some(0xFEED_FACF) {
            let macho = macho::MachO::parse(bytes)?;
            if macho.machine != arch.macho_machine() {
                bail!("Phoenix host Mach-O architecture does not match {}.", arch.name());
            }
            let code = macho.section("__TEXT,__text", true)?;
            // Desktop Rust builds keep read-only data (including the experiment name strings) in
            // __TEXT,__const. The iOS Phoenix framework uses a dedicated __RODATA segment instead.
            let rodata = ["__TEXT,__const", "__RODATA,__const"]
                .into_iter()
                .find_map(|name| macho.section(name, false).ok())
                .ok_or_else(|| {
                    anyhow!("Missing Mach-O read-only data section (__TEXT,__const or __RODATA,__const).")
                })?;
            let macho = std::rc::Rc::new(macho);
            let decoder = macho.clone();
            Image {
                rodata,
                data_segments: macho.data_segments.clone(),
                relocations: Vec::new(),
                decode_pointer: Box::new(move |value| decoder.decode_pointer(value)),
                find_function: macho.function_lookup(code.clone())?,
                code,
            }
        } else if bytes.starts_with(b"\x7fELF") {
            let elf = std::rc::Rc::new(elf::Elf::parse(bytes)?);
            if elf.machine != arch.elf_machine() {
                bail!("Phoenix host ELF architecture does not match {}.", arch.name());
            }
            let code = elf.section(".text", true)?;
            Image {
                rodata: elf.section(".rodata", false)?,
                data_segments: elf.data_segments(),
                relocations: elf.relative_relocations(arch.elf_relative_type())?,
                decode_pointer: Box::new(Some),
                find_function: elf.clone().function_lookup(code.clone())?,
                code,
            }
        } else {
            bail!("The Phoenix host is not a Mach-O, PE, or ELF executable.");
        };

        let patch_size = arch.return_true().len();
        let mut evaluators = BTreeSet::new();
        let mut present = false;
        for &experiment in EXPERIMENTS {
            // Builds older than the experiment simply do not carry it, and a name with no
            // table is only a string, not a definition.
            let Some(slots) = experiment_slots(bytes, &image, experiment)? else {
                continue;
            };
            present = true;
            let references = match arch {
                Arch::Arm64 => arm64_references(bytes, &image.code, &slots),
                Arch::X64 => x64_references(bytes, &image.code, &slots),
            };
            for reference in references {
                evaluators.insert((image.find_function)(reference, patch_size)?);
            }
        }
        if !present {
            bail!("Missing Phoenix host experiment {}.", EXPERIMENTS.join(" or "));
        }
        if evaluators.is_empty() {
            bail!("No Phoenix host function references {}.", EXPERIMENTS.join(" or "));
        }
        (image.code.range.start, evaluators)
    };

    // Rust returns Some(true) as 1 in the low byte of the return register.
    let return_true = arch.return_true();
    let mut offsets = Vec::with_capacity(evaluators.len());
    for evaluator in evaluators {
        let offset = code_start + evaluator;
        bytes[offset..offset + return_true.len()].copy_from_slice(return_true);
        offsets.push(offset);
    }
    Ok(offsets)
}

/// Patches `DiscordExtensionShared.framework` on iOS so `NSUserDefaults.phoenixLaunchClient`
/// always returns `"phoenix"`, causing the outer `Discord` app to launch `PhoenixFatClient`
/// on startup instead of falling back to React Native (which gates the switch behind Nitro).
pub fn patch_ios_launch_gate(bytes: &mut [u8]) -> Result<usize> {
    // Swift small-string representation of `"phoenix"` (7 bytes) returned in (x0, x1):
    //   mov  x0, #0x6870
    //   movk x0, #0x656f, lsl #16
    //   movk x0, #0x696e, lsl #32
    //   movk x0, #0x78, lsl #48
    //   mov  x1, #-0x1900000000000000   (0xe700_0000_0000_0000)
    //   ret
    const RETURN_PHOENIX: [u8; 24] = [
        0x00, 0x0e, 0x8d, 0xd2, 0xe0, 0xad, 0xac, 0xf2, 0xc0, 0x2d, 0xcd, 0xf2, 0x00, 0x0f, 0xe0,
        0xf2, 0x01, 0xe0, 0xfc, 0xd2, 0xc0, 0x03, 0x5f, 0xd6,
    ];
    const SYMBOL: &str = "_$sSo14NSUserDefaultsC20ExtensionCommonSwiftE19phoenixLaunchClientSSSgvgZ";

    let offset = {
        let macho = macho::MachO::parse(bytes)?;
        if macho.machine != Arch::Arm64.macho_machine() {
            bail!("DiscordExtensionShared Mach-O architecture is not arm64.");
        }
        macho.find_symbol_offset(SYMBOL)?
    };
    let end = offset + RETURN_PHOENIX.len();
    if end > bytes.len() {
        bail!("phoenixLaunchClient getter is outside the Mach-O file.");
    }
    bytes[offset..end].copy_from_slice(&RETURN_PHOENIX);
    Ok(offset)
}

fn experiment_slots(bytes: &[u8], image: &Image, experiment: &str) -> Result<Option<HashSet<u64>>> {
    let name = experiment.as_bytes();
    let rodata = &bytes[image.rodata.range.clone()];
    let strings: HashSet<u64> = rodata
        .windows(name.len())
        .enumerate()
        .filter(|(_, window)| *window == name)
        .map(|(index, _)| image.rodata.address + index as u64)
        .collect();
    if strings.is_empty() {
        return Ok(None);
    }

    // Rust &str values are stored as (pointer, length) pairs.
    let mut slots = HashSet::new();
    for segment in &image.data_segments {
        let data = &bytes[segment.range.clone()];
        let mut offset = ((8 - segment.address % 8) % 8) as usize;
        while offset + 16 <= data.len() {
            if read_u32(data, offset + 8) == Some(name.len() as u32)
                && read_u32(data, offset + 12) == Some(0)
                && read_u64(data, offset)
                    .and_then(|value| (image.decode_pointer)(value))
                    .is_some_and(|pointer| strings.contains(&pointer))
            {
                slots.insert(segment.address + offset as u64);
            }
            offset += 8;
        }
    }
    // ELF64 RELA stores some pointers only as relocation addends.
    for &(address, addend) in &image.relocations {
        if !strings.contains(&addend) || address % 8 != 0 {
            continue;
        }
        let mapped = image.data_segments.iter().any(|segment| {
            let Some(offset) = address.checked_sub(segment.address) else {
                return false;
            };
            let offset = offset as usize;
            let data = &bytes[segment.range.clone()];
            offset + 16 <= data.len()
                && read_u32(data, offset + 8) == Some(name.len() as u32)
                && read_u32(data, offset + 12) == Some(0)
        });
        if mapped {
            slots.insert(address);
        }
    }

    if slots.is_empty() {
        return Ok(None);
    }

    // Since 2.0.101497 experiment definitions may put slice fields (such as treatment values)
    // before the name slice, so code points at the struct base. Walk back up to two slices.
    let image_end = image
        .data_segments
        .iter()
        .map(|segment| segment.address + segment.range.len() as u64)
        .chain([image.rodata.address + image.rodata.range.len() as u64])
        .max()
        .unwrap_or(0);
    let is_data_pointer = |pointer: u64| pointer >= image.rodata.address && pointer < image_end;
    let has_small_length = |data: &[u8], offset: usize| {
        read_u32(data, offset + 8).is_some_and(|length| length > 0 && length <= 256)
            && read_u32(data, offset + 12) == Some(0)
    };
    let relocated: HashSet<u64> = image
        .relocations
        .iter()
        .filter(|(_, addend)| is_data_pointer(*addend))
        .map(|(address, _)| *address)
        .collect();
    let mut preceding = Vec::new();
    for &slot in &slots {
        let Some(segment) = image
            .data_segments
            .iter()
            .find(|segment| slot >= segment.address && slot < segment.address + segment.range.len() as u64)
        else {
            continue;
        };
        let data = &bytes[segment.range.clone()];
        let offset = (slot - segment.address) as usize;
        for step in 1..=2 {
            let Some(previous) = offset.checked_sub(step * 16) else { break };
            if !has_small_length(data, previous) {
                break;
            }
            let address = segment.address + previous as u64;
            let inline = read_u64(data, previous)
                .and_then(|value| (image.decode_pointer)(value))
                .is_some_and(is_data_pointer);
            // ELF RELA leaves the pointer zero and keeps it in a relocation addend.
            if !inline && !relocated.contains(&address) {
                break;
            }
            preceding.push(address);
        }
    }
    slots.extend(preceding);

    // Some builds reach the experiment definition through a pointer table such as the GOT,
    // so follow one level of indirection and let the reference scan see those loads too.
    let definitions = slots.clone();
    if image.relocations.is_empty() {
        for segment in &image.data_segments {
            let data = &bytes[segment.range.clone()];
            let mut offset = ((8 - segment.address % 8) % 8) as usize;
            while offset + 8 <= data.len() {
                if read_u64(data, offset)
                    .and_then(|value| (image.decode_pointer)(value))
                    .is_some_and(|pointer| definitions.contains(&pointer))
                {
                    slots.insert(segment.address + offset as u64);
                }
                offset += 8;
            }
        }
    } else {
        for &(address, addend) in &image.relocations {
            if definitions.contains(&addend) && address % 8 == 0 {
                slots.insert(address);
            }
        }
    }

    Ok(Some(slots))
}

fn arm64_references(bytes: &[u8], code: &Section, slots: &HashSet<u64>) -> Vec<CodeRange> {
    let code_bytes = &bytes[code.range.clone()];
    let length = code_bytes.len();
    let mut references = Vec::new();
    let mut offset = 0;
    while offset + 8 <= length {
        let instruction = read_u32(code_bytes, offset).unwrap_or(0);
        if instruction & 0x9F00_0000 == 0x9000_0000 {
            // ADRP forms the page address. A nearby ADD or LDR supplies the offset.
            let immediate = ((instruction >> 5) & 0x7FFFF) * 4 + ((instruction >> 29) & 3);
            let signed = ((immediate << 11) as i32 >> 11) as i64;
            let pc = code.address + offset as u64;
            let page = (pc - pc % 4096).wrapping_add_signed(signed * 4096);
            let register = instruction & 31;
            let end = (offset + 16).min(length - 4);
            let mut next = offset + 4;
            while next <= end {
                let partner = read_u32(code_bytes, next).unwrap_or(0);
                if (partner >> 5) & 31 == register {
                    let displacement = ((partner >> 10) & 0xFFF) as u64;
                    let opcode = partner & 0xFFC0_0000;
                    if (opcode == 0x9100_0000 && slots.contains(&(page + displacement)))
                        || (opcode == 0xF940_0000 && slots.contains(&(page + displacement * 8)))
                    {
                        references.push(CodeRange {
                            start: pc,
                            end: code.address + next as u64 + 4,
                        });
                        break;
                    }
                }
                next += 4;
            }
        }
        offset += 4;
    }
    references
}

fn x64_references(bytes: &[u8], code: &Section, slots: &HashSet<u64>) -> Vec<CodeRange> {
    let code_bytes = &bytes[code.range.clone()];
    let length = code_bytes.len();
    let mut references = Vec::new();
    for opcode in [0x8B_u8, 0x8D] {
        let mut index = 1;
        while index + 6 <= length {
            let prefix = code_bytes[index - 1];
            if code_bytes[index] == opcode
                && (prefix == 0x48 || prefix == 0x4C)
                && code_bytes[index + 1] & 0xC7 == 5
            {
                // RIP-relative MOV or LEA addresses are based on the next instruction.
                let pc = code.address + index as u64 - 1;
                let displacement = read_u32(code_bytes, index + 2).unwrap_or(0) as i32 as i64;
                if slots.contains(&(pc + 7).wrapping_add_signed(displacement)) {
                    references.push(CodeRange { start: pc, end: pc + 7 });
                }
            }
            index += 1;
        }
    }
    references
}

pub(crate) fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?))
}

pub(crate) fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?))
}

pub(crate) fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?))
}

/// Reads a field and turns a truncated file into an error.
pub(crate) fn field<T>(value: Option<T>, what: &str) -> Result<T> {
    value.ok_or_else(|| anyhow!("Truncated {what}."))
}
