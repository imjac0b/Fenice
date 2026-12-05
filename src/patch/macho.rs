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
            pointer_format,
            text_base,
        })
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
