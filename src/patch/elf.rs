//! Minimal 64-bit ELF reader (port of DiscordPhoenixPatcher's elf.ts and unwindFunctionLookup).

use std::rc::Rc;

use anyhow::{Result, bail};

use super::{CodeRange, FunctionLookup, Section, field, read_u16, read_u32, read_u64};

struct LoadSegment {
    offset: usize,
    address: u64,
    size: usize,
    executable: bool,
}

struct ElfSection {
    name: String,
    kind: u32,
    flags: u64,
    address: u64,
    offset: usize,
    size: usize,
}

pub(super) struct Elf<'a> {
    bytes: &'a [u8],
    pub machine: u16,
    loads: Vec<LoadSegment>,
    sections: Vec<ElfSection>,
}

impl<'a> Elf<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < 64
            || !bytes.starts_with(b"\x7fELF")
            || bytes[4] != 2
            || bytes[5] != 1
            || bytes[6] != 1
        {
            bail!("Expected a 64-bit little-endian ELF executable.");
        }
        let kind = field(read_u16(bytes, 16), "ELF header")?;
        if kind != 2 && kind != 3 {
            bail!("Expected an ELF executable or shared object.");
        }

        let u16_at = |offset| field(read_u16(bytes, offset), "ELF header");
        let u32_at = |offset| field(read_u32(bytes, offset), "ELF header");
        let u64_at = |offset| field(read_u64(bytes, offset), "ELF header");

        let machine = u16_at(18)?;
        let phoff = u64_at(32)? as usize;
        let phentsize = u16_at(54)? as usize;
        let phnum = u16_at(56)? as usize;
        if phoff < 64 || phentsize < 56 || phoff + phentsize * phnum > bytes.len() {
            bail!("Invalid ELF program header table.");
        }

        let mut loads = Vec::new();
        for index in 0..phnum {
            let header = phoff + index * phentsize;
            if u32_at(header)? != 1 {
                continue;
            }
            let flags = u32_at(header + 4)?;
            let offset = u64_at(header + 8)? as usize;
            let address = u64_at(header + 16)?;
            let size = u64_at(header + 32)? as usize;
            let mem_size = u64_at(header + 40)? as usize;
            if size > mem_size || offset.checked_add(size).is_none_or(|end| end > bytes.len()) {
                bail!("Invalid ELF load segment.");
            }
            if size > 0 {
                loads.push(LoadSegment {
                    offset,
                    address,
                    size,
                    executable: flags & 1 != 0,
                });
            }
        }

        let shoff = u64_at(40)? as usize;
        let shentsize = u16_at(58)? as usize;
        let shnum = u16_at(60)? as usize;
        let shstrndx = u16_at(62)? as usize;
        if shoff < 64
            || shentsize < 64
            || shnum == 0
            || shstrndx == 0
            || shstrndx >= shnum
            || shoff + shentsize * shnum > bytes.len()
        {
            bail!("Phoenix host patching requires named ELF sections.");
        }

        let read_raw = |header: usize| -> Result<(u32, u32, u64, u64, usize, usize)> {
            Ok((
                u32_at(header)?,
                u32_at(header + 4)?,
                u64_at(header + 8)?,
                u64_at(header + 16)?,
                u64_at(header + 24)? as usize,
                u64_at(header + 32)? as usize,
            ))
        };

        let (_, names_type, _, _, names_offset, names_size) = read_raw(shoff + shstrndx * shentsize)?;
        if names_type != 3 || names_offset.checked_add(names_size).is_none_or(|end| end > bytes.len()) {
            bail!("Invalid ELF section names.");
        }
        let names = &bytes[names_offset..names_offset + names_size];

        let mut sections = Vec::with_capacity(shnum);
        for index in 0..shnum {
            let (name_offset, kind, flags, address, offset, size) = read_raw(shoff + index * shentsize)?;
            let start = name_offset as usize;
            let rest = field(names.get(start..), "ELF section name")?;
            let end = rest.iter().position(|&b| b == 0).ok_or_else(|| anyhow::anyhow!("Invalid ELF section name."))?;
            sections.push(ElfSection {
                name: String::from_utf8_lossy(&rest[..end]).into_owned(),
                kind,
                flags,
                address,
                offset,
                size,
            });
        }

        Ok(Self {
            bytes,
            machine,
            loads,
            sections,
        })
    }

    fn mapped_section(&self, section: &ElfSection, executable: bool) -> Result<Section> {
        let mapped = self.loads.iter().any(|load| {
            if executable && !load.executable {
                return false;
            }
            let Some(delta) = section.offset.checked_sub(load.offset) else {
                return false;
            };
            delta + section.size <= load.size
                && section.address.checked_sub(load.address) == Some(delta as u64)
        });
        if !mapped || section.size == 0 {
            bail!("ELF section {} is outside its load mapping.", section.name);
        }
        Ok(Section {
            address: section.address,
            range: section.offset..section.offset + section.size,
        })
    }

    pub fn section(&self, name: &str, executable: bool) -> Result<Section> {
        let Some(entry) = self.sections.iter().find(|section| section.name == name) else {
            bail!("Missing mapped ELF section {name}.");
        };
        if entry.flags & 2 == 0 || entry.kind == 8 {
            bail!("Missing mapped ELF section {name}.");
        }
        if executable && (entry.kind != 1 || entry.flags & 4 == 0) {
            bail!("ELF section {name} is not executable code.");
        }
        self.mapped_section(entry, executable)
    }

    pub fn data_segments(&self) -> Vec<Section> {
        self.loads
            .iter()
            .filter(|load| !load.executable)
            .map(|load| Section {
                address: load.address,
                range: load.offset..load.offset + load.size,
            })
            .collect()
    }

    /// Plain ELF64 RELA relative relocations `(slot_address, addend)`.
    pub fn relative_relocations(&self, relative_type: u64) -> Result<Vec<(u64, u64)>> {
        let mut results = Vec::new();
        for entry in &self.sections {
            if entry.kind != 4 || entry.flags & 2 == 0 || entry.size == 0 {
                continue;
            }
            let mapped = self.mapped_section(entry, false)?;
            let data = &self.bytes[mapped.range];
            if data.len() % 24 != 0 {
                bail!("Invalid ELF64 RELA section size.");
            }
            for chunk in data.chunks_exact(24) {
                let info = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
                if info == relative_type {
                    let address = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
                    let addend = i64::from_le_bytes(chunk[16..24].try_into().unwrap());
                    if addend >= 0 {
                        results.push((address, addend as u64));
                    }
                }
            }
        }
        Ok(results)
    }

    pub fn function_lookup(self: Rc<Self>, code: Section) -> Result<FunctionLookup<'a>> {
        let table = self.section(".eh_frame_hdr", false)?;
        let entries = &self.bytes[table.range.clone()];
        let code_end = code.address + code.range.len() as u64;
        const ENTRY_SIZE: usize = 8;

        // DWARF version 1 with a PC-relative frame pointer and data-relative signed table offsets.
        if entries.len() < 12 || &entries[0..4] != &[0x01, 0x1b, 0x03, 0x3b] {
            bail!("Unsupported Phoenix host .eh_frame_hdr encoding.");
        }
        let count = field(read_u32(entries, 8), ".eh_frame_hdr")? as usize;
        if count > (entries.len() - 12) / ENTRY_SIZE {
            bail!("Truncated Phoenix host .eh_frame_hdr.");
        }

        let frame = self.section(".eh_frame", false)?;
        let frame_data = &self.bytes[frame.range.clone()];

        let table_addr = table.address;
        let frame_addr = frame.address;

        let start_at = move |index: usize| -> u64 {
            let rel = read_u32(entries, 12 + index * ENTRY_SIZE).unwrap() as i32 as i64;
            table_addr.wrapping_add_signed(rel)
        };

        let end_at = move |index: usize, start: u64| -> Result<u64> {
            let rel = read_u32(entries, 16 + index * ENTRY_SIZE).unwrap() as i32 as i64;
            let address = table_addr.wrapping_add_signed(rel);
            let Some(offset) = address.checked_sub(frame_addr) else {
                bail!("Phoenix host function has no .eh_frame record.");
            };
            let offset = offset as usize;
            if offset + 16 > frame_data.len() {
                bail!("Phoenix host function has no .eh_frame record.");
            }
            let size = read_u32(frame_data, offset).unwrap() as usize;
            let initial_rel = read_u32(frame_data, offset + 8).unwrap() as i32 as i64;
            let initial_location = (address + 8).wrapping_add_signed(initial_rel);
            let length = read_u32(frame_data, offset + 12).unwrap() as i32;
            if size < 12 || size > frame_data.len() - offset - 4 || initial_location != start || length <= 0 {
                bail!("Unsupported Phoenix host .eh_frame function record.");
            }
            Ok(start + length as u64)
        };

        Ok(Box::new(move |reference: CodeRange, patch_size: usize| {
            let (mut low, mut high) = (0, count);
            while low < high {
                let middle = (low + high) / 2;
                if start_at(middle) <= reference.start {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            if low == 0 {
                bail!("Phoenix host experiment reference has no function boundary.");
            }
            let index = low - 1;
            let start = start_at(index);
            let end = end_at(index, start)?;
            if start < code.address || end > code_end || reference.end > end || start + patch_size as u64 > end {
                bail!("Phoenix host experiment reference is outside a patchable function.");
            }
            Ok((start - code.address) as usize)
        }))
    }
}
