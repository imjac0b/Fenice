//! Minimal thin 64-bit Mach-O reader (port of DiscordPhoenixPatcher's macho.ts).

use std::collections::HashMap;

use anyhow::{Result, anyhow, bail};

use super::{CodeRange, FunctionLookup, Section, field, read_u16, read_u32, read_u64};

pub(super) struct MachO<'a> {
    bytes: &'a [u8],
    pub machine: u32,
    pub data_segments: Vec<Section>,
    sections: HashMap<String, (Section, bool)>,
    function_starts: Option<std::ops::Range<usize>>,
    symtab: Option<(usize, usize, usize, usize)>,
    pointer_format: Option<u16>,
    text_base: u64,
}

// S_ZEROFILL, S_GB_ZEROFILL and S_THREAD_LOCAL_ZEROFILL have no file contents.
const ZERO_FILL_TYPES: [u32; 3] = [0x1, 0xC, 0x12];

impl<'a> MachO<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < 32 || read_u32(bytes, 0) != Some(0xFEED_FACF) {
            bail!("Expected a thin 64-bit Mach-O executable.");
        }
        let u32_at = |offset| field(read_u32(bytes, offset), "Mach-O header");
        let u64_at = |offset| field(read_u64(bytes, offset), "Mach-O header");
        let name = |offset: usize| -> Result<String> {
            let raw = field(bytes.get(offset..offset + 16), "Mach-O name")?;
            let end = raw.iter().position(|&b| b == 0).unwrap_or(16);
            Ok(String::from_utf8_lossy(&raw[..end]).into_owned())
        };

        let machine = u32_at(4)?;
        let mut data_segments = Vec::new();
        let mut sections = HashMap::new();
        let mut function_starts = None;
        let mut symtab = None;
        let mut pointer_format = None;
        let mut text_base = 0;

        let mut command = 32usize;
        for _ in 0..u32_at(16)? {
            let kind = u32_at(command)?;
            let size = u32_at(command + 4)? as usize;
            if size < 8 || command + size > bytes.len() {
                bail!("Invalid Mach-O load command.");
            }
            match kind {
                0x19 => {
                    // LC_SEGMENT_64
                    let segment = name(command + 8)?;
                    let address = u64_at(command + 24)?;
                    let offset = u64_at(command + 40)? as usize;
                    let file_size = u64_at(command + 48)? as usize;
                    let executable = u32_at(command + 60)? & 4 != 0;
                    if offset.checked_add(file_size).is_none_or(|end| end > bytes.len()) {
                        bail!("Mach-O segment is outside the file.");
                    }
                    if segment == "__TEXT" {
                        text_base = address;
                    }
                    if file_size > 0 && segment != "__LINKEDIT" && !executable {
                        data_segments.push(Section {
                            address,
                            range: offset..offset + file_size,
                        });
                    }
                    for index in 0..u32_at(command + 64)? as usize {
                        let header = command + 72 + index * 80;
                        let flags = u32_at(header + 64)?;
                        if ZERO_FILL_TYPES.contains(&(flags & 0xFF)) {
                            continue;
                        }
                        let section_offset = u32_at(header + 48)? as usize;
                        let section_size = u64_at(header + 40)? as usize;
                        if section_offset
                            .checked_add(section_size)
                            .is_none_or(|end| end > bytes.len())
                        {
                            bail!("Mach-O section is outside the file.");
                        }
                        let key = format!("{},{}", name(header + 16)?, name(header)?);
                        let section = Section {
                            address: u64_at(header + 32)?,
                            range: section_offset..section_offset + section_size,
                        };
                        sections.insert(key, (section, flags & 0x8000_0400 != 0));
                    }
                }
                0x2 => {
                    // LC_SYMTAB
                    let symoff = u32_at(command + 8)? as usize;
                    let nsyms = u32_at(command + 12)? as usize;
                    let stroff = u32_at(command + 16)? as usize;
                    let strsize = u32_at(command + 20)? as usize;
                    symtab = Some((symoff, nsyms, stroff, strsize));
                }
                0x26 => {
                    // LC_FUNCTION_STARTS
                    let offset = u32_at(command + 8)? as usize;
                    function_starts = Some(offset..offset + u32_at(command + 12)? as usize);
                }
                0x8000_0034 => {
                    // LC_DYLD_CHAINED_FIXUPS
                    let fixups = u32_at(command + 8)? as usize;
                    let starts = fixups + u32_at(fixups + 4)? as usize;
                    for segment in 0..u32_at(starts)? as usize {
                        let offset = u32_at(starts + 4 + segment * 4)? as usize;
                        if offset != 0 {
                            pointer_format =
                                Some(field(read_u16(bytes, starts + offset + 6), "Mach-O fixups")?);
                        }
                    }
                }
                _ => {}
            }
            command += size;
        }

        if let Some(format) = pointer_format
            && format != 2
            && format != 6
        {
            bail!("Unsupported Mach-O chained pointer format {format}.");
        }
        Ok(Self {
            bytes,
            machine,
            data_segments,
            sections,
            function_starts,
            symtab,
            pointer_format,
            text_base,
        })
    }

    /// Resolves a defined Mach-O symbol name to its file offset inside `__TEXT,__text`.
    pub fn find_symbol_offset(&self, symbol: &str) -> Result<usize> {
        let Some((symoff, nsyms, stroff, strsize)) = self.symtab else {
            bail!("Missing Mach-O LC_SYMTAB.");
        };
        let strtab = self
            .bytes
            .get(stroff..stroff + strsize)
            .ok_or_else(|| anyhow!("Mach-O string table is outside the file."))?;
        let text = self.section("__TEXT,__text", true)?;
        let target = symbol.as_bytes();

        for index in 0..nsyms {
            let entry = symoff + index * 16;
            if entry + 16 > self.bytes.len() {
                break;
            }
            let n_type = self.bytes[entry + 4];
            if (n_type & 0x0e) != 0x0e {
                continue;
            }
            let n_strx = read_u32(self.bytes, entry).unwrap_or(0) as usize;
            let Some(rest) = strtab.get(n_strx..) else {
                continue;
            };
            let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
            if &rest[..end] == target {
                let addr = read_u64(self.bytes, entry + 8)
                    .ok_or_else(|| anyhow!("Invalid Mach-O symbol value."))?;
                let rel = addr
                    .checked_sub(text.address)
                    .ok_or_else(|| anyhow!("Symbol {symbol} is outside __TEXT,__text."))?;
                return Ok(text.range.start + rel as usize);
            }
        }
        bail!("Missing Mach-O symbol {symbol}.");
    }

    pub fn section(&self, name: &str, executable: bool) -> Result<Section> {
        match self.sections.get(name) {
            Some((section, is_executable))
                if !section.range.is_empty() && (!executable || *is_executable) =>
            {
                Ok(section.clone())
            }
            _ => bail!("Missing Mach-O section {name}."),
        }
    }

    pub fn decode_pointer(&self, value: u64) -> Option<u64> {
        let Some(format) = self.pointer_format else {
            return Some(value);
        };
        // Chained binds have the top bit set and never point at our strings.
        if value >> 63 != 0 {
            return None;
        }
        // Chained rebases keep the target in the low 36 bits and the top byte in bits 36 to 43.
        let target = (value & 0xF_FFFF_FFFF) + (((value >> 36) & 0xFF) << 56);
        Some(if format == 6 { self.text_base + target } else { target })
    }

    pub fn function_lookup(&self, code: Section) -> Result<FunctionLookup<'static>> {
        let range = self
            .function_starts
            .clone()
            .ok_or_else(|| anyhow!("Phoenix host patching requires Mach-O function starts."))?;
        let table = field(self.bytes.get(range), "Mach-O function starts")?;

        let mut starts = Vec::new();
        let mut address = self.text_base;
        let mut offset = 0;
        while offset < table.len() && table[offset] != 0 {
            let mut delta = 0u64;
            let mut shift = 0;
            loop {
                let byte = *field(table.get(offset), "Mach-O function starts")?;
                offset += 1;
                delta += ((byte & 0x7F) as u64) << shift;
                shift += 7;
                if byte & 0x80 == 0 {
                    break;
                }
            }
            address += delta;
            starts.push(address);
        }
        let code_end = code.address + code.range.len() as u64;

        Ok(Box::new(move |reference: CodeRange, patch_size: usize| {
            let index = starts.partition_point(|&start| start <= reference.start);
            if index == 0 {
                bail!("Phoenix host experiment reference has no function boundary.");
            }
            let start = starts[index - 1];
            let end = starts.get(index).copied().unwrap_or(code_end).min(code_end);
            if start < code.address || reference.end > end || start + patch_size as u64 > end {
                bail!("Phoenix host experiment reference is outside a patchable function.");
            }
            Ok((start - code.address) as usize)
        }))
    }
}

const LC_LOAD_DYLIB: u32 = 0x0C;
const LC_LOAD_WEAK_DYLIB: u32 = 0x8000_0018;

/// Returns true if the 64-bit Mach-O already contains a load command referencing `dylib_path`.
pub fn has_dylib(bytes: &[u8], dylib_path: &str) -> bool {
    if bytes.len() < 32 || read_u32(bytes, 0) != Some(0xFEED_FACF) {
        return false;
    }
    let Some(ncmds) = read_u32(bytes, 16) else {
        return false;
    };
    let mut off = 32usize;
    for _ in 0..ncmds {
        let (Some(cmd), Some(size)) = (read_u32(bytes, off), read_u32(bytes, off + 4)) else {
            return false;
        };
        let size = size as usize;
        if size < 8 || off + size > bytes.len() {
            return false;
        }
        if cmd == LC_LOAD_DYLIB || cmd == LC_LOAD_WEAK_DYLIB {
            if let Some(name_off) = read_u32(bytes, off + 8) {
                let start = off + name_off as usize;
                let end = off + size;
                if start < end {
                    let raw = &bytes[start..end];
                    let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                    if &raw[..nul] == dylib_path.as_bytes() {
                        return true;
                    }
                }
            }
        }
        off += size;
    }
    false
}

/// Injects an `LC_LOAD_WEAK_DYLIB` command for `dylib_path` into a thin 64-bit Mach-O executable.
/// Returns `Ok(true)` if injected, or `Ok(false)` if already present.
pub fn inject_dylib(bytes: &mut [u8], dylib_path: &str) -> Result<bool> {
    if bytes.len() < 32 || read_u32(bytes, 0) != Some(0xFEED_FACF) {
        bail!("Expected a thin 64-bit Mach-O executable for dylib injection.");
    }
    if has_dylib(bytes, dylib_path) {
        return Ok(false);
    }

    let ncmds = field(read_u32(bytes, 16), "Mach-O ncmds")?;
    let sizeofcmds = field(read_u32(bytes, 20), "Mach-O sizeofcmds")? as usize;
    let header_end = 32usize
        .checked_add(sizeofcmds)
        .ok_or_else(|| anyhow!("Mach-O header size overflow."))?;

    // Locate the start of the first section to verify available header padding.
    let mut first_section = bytes.len();
    let mut off = 32usize;
    for _ in 0..ncmds {
        let kind = field(read_u32(bytes, off), "Mach-O load command")?;
        let size = field(read_u32(bytes, off + 4), "Mach-O load command size")? as usize;
        if size < 8 || off + size > bytes.len() {
            bail!("Invalid Mach-O load command.");
        }
        if kind == 0x19 {
            // LC_SEGMENT_64
            let nsects = field(read_u32(bytes, off + 64), "Mach-O nsects")? as usize;
            for index in 0..nsects {
                let sect = off + 72 + index * 80;
                let sect_off = field(read_u32(bytes, sect + 48), "Mach-O section offset")? as usize;
                if sect_off > 0 && sect_off < first_section {
                    first_section = sect_off;
                }
            }
        }
        off += size;
    }

    let name_bytes = dylib_path.as_bytes();
    let unpadded = 24 + name_bytes.len() + 1;
    let cmdsize = (unpadded + 7) & !7;
    if header_end + cmdsize > first_section {
        bail!(
            "Not enough Mach-O header padding to inject dylib ({} needed, {} available).",
            cmdsize,
            first_section.saturating_sub(header_end)
        );
    }

    // Build `dylib_command`: cmd, cmdsize, name_offset(24), timestamp(2), current_ver, compat_ver.
    let mut cmd = vec![0u8; cmdsize];
    cmd[0..4].copy_from_slice(&LC_LOAD_WEAK_DYLIB.to_le_bytes());
    cmd[4..8].copy_from_slice(&(cmdsize as u32).to_le_bytes());
    cmd[8..12].copy_from_slice(&24u32.to_le_bytes());
    cmd[12..16].copy_from_slice(&2u32.to_le_bytes());
    cmd[16..20].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    cmd[20..24].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    cmd[24..24 + name_bytes.len()].copy_from_slice(name_bytes);

    bytes[header_end..header_end + cmdsize].copy_from_slice(&cmd);
    bytes[16..20].copy_from_slice(&(ncmds + 1).to_le_bytes());
    bytes[20..24].copy_from_slice(&((sizeofcmds + cmdsize) as u32).to_le_bytes());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_dylib_is_idempotent_and_valid() {
        // Minimal 64-bit Mach-O header with 1 LC_SEGMENT_64 whose first section starts at 4096.
        let mut buf = vec![0u8; 8192];
        buf[0..4].copy_from_slice(&0xFEED_FACFu32.to_le_bytes());
        buf[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        let seg_size: u32 = 72 + 80; // LC_SEGMENT_64 + 1 section_64
        buf[20..24].copy_from_slice(&seg_size.to_le_bytes()); // sizeofcmds
        buf[32..36].copy_from_slice(&0x19u32.to_le_bytes()); // LC_SEGMENT_64
        buf[36..40].copy_from_slice(&seg_size.to_le_bytes());
        buf[32 + 64..32 + 68].copy_from_slice(&1u32.to_le_bytes()); // nsects = 1
        buf[32 + 72 + 48..32 + 72 + 52].copy_from_slice(&4096u32.to_le_bytes()); // section offset

        let dylib = "@executable_path/../Frameworks/libfenice_mod.dylib";
        assert!(!has_dylib(&buf, dylib));
        assert!(inject_dylib(&mut buf, dylib).unwrap());
        assert!(has_dylib(&buf, dylib));
        // Second call is a no-op.
        assert!(!inject_dylib(&mut buf, dylib).unwrap());
        assert_eq!(read_u32(&buf, 16), Some(2));
    }
}
