//! Minimal 64-bit PE reader (port of DiscordPhoenixPatcher's pe.ts).

use std::collections::HashSet;
use std::rc::Rc;

use anyhow::{Result, bail};

use super::{CodeRange, FunctionLookup, Section, field, read_u16, read_u32, read_u64};

struct PeSection {
    name: String,
    rva: u32,
    address: u64,
    executable: bool,
    range: std::ops::Range<usize>,
}

pub(super) struct Pe<'a> {
    bytes: &'a [u8],
    pub machine: u16,
    image_base: u64,
    sections: Vec<PeSection>,
    exception_rva: u32,
    exception_size: u32,
}

const ARM64: u16 = 0xAA64;
const X64: u16 = 0x8664;

impl<'a> Pe<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < 64 || read_u16(bytes, 0) != Some(0x5A4D) {
            bail!("Expected a PE image.");
        }
        let u16_at = |offset| field(read_u16(bytes, offset), "PE header");
        let u32_at = |offset| field(read_u32(bytes, offset), "PE header");

        let header = u32_at(0x3C)? as usize;
        let optional = header + 24;
        if optional + 112 + 16 * 8 > bytes.len()
            || u32_at(header)? != 0x4550
            || u16_at(optional)? != 0x20B
        {
            bail!("Expected a 64-bit PE image.");
        }

        let image_base = field(read_u64(bytes, optional + 24), "PE header")?;
        let section_count = u16_at(header + 6)? as usize;
        let section_table = optional + u16_at(header + 20)? as usize;
        if section_table + section_count * 40 > bytes.len() {
            bail!("Invalid PE section table.");
        }

        let mut sections = Vec::with_capacity(section_count);
        for index in 0..section_count {
            let entry = section_table + index * 40;
            let raw_name = &bytes[entry..entry + 8];
            let end = raw_name.iter().position(|&b| b == 0).unwrap_or(8);
            let rva = u32_at(entry + 12)?;
            let offset = u32_at(entry + 20)? as usize;
            let size = u32_at(entry + 8)?.min(u32_at(entry + 16)?) as usize;
            if offset + size > bytes.len() {
                bail!("PE section is outside the file.");
            }
            sections.push(PeSection {
                name: String::from_utf8_lossy(&raw_name[..end]).into_owned(),
                rva,
                address: image_base + rva as u64,
                executable: u32_at(entry + 36)? & 0x2000_0000 != 0,
                range: offset..offset + size,
            });
        }

        Ok(Self {
            bytes,
            machine: u16_at(header + 4)?,
            image_base,
            sections,
            exception_rva: u32_at(optional + 112 + 3 * 8)?,
            exception_size: u32_at(optional + 112 + 3 * 8 + 4)?,
        })
    }

    pub fn section(&self, name: &str, executable: bool) -> Result<Section> {
        match self.sections.iter().find(|section| section.name == name) {
            Some(entry) if !entry.range.is_empty() && (!executable || entry.executable) => {
                Ok(Section {
                    address: entry.address,
                    range: entry.range.clone(),
                })
            }
            _ => bail!("Missing PE section {name}."),
        }
    }

    pub fn data_sections(&self) -> Vec<Section> {
        self.sections
            .iter()
            .filter(|section| !section.executable && !section.range.is_empty())
            .map(|section| Section {
                address: section.address,
                range: section.range.clone(),
            })
            .collect()
    }

    /// The file bytes at `rva..rva + size`, which must sit inside one section.
    fn mapped(&self, rva: u32, size: u32) -> Result<&'a [u8]> {
        let (rva, size) = (rva as usize, size as usize);
        for section in &self.sections {
            let start = section.rva as usize;
            if rva >= start && rva + size <= start + section.range.len() {
                let offset = section.range.start + rva - start;
                return Ok(&self.bytes[offset..offset + size]);
            }
        }
        bail!("PE data is outside its section.")
    }

    fn mapped_u32(&self, rva: u32) -> Result<u32> {
        Ok(u32::from_le_bytes(self.mapped(rva, 4)?.try_into()?))
    }

    fn arm64_function_length(&self, unwind: u32) -> Result<u32> {
        match unwind & 3 {
            1 => return Ok(((unwind >> 2) & 0x7FF) * 4),
            0 => {}
            _ => bail!("Cannot patch an ARM64 function fragment or jump island."),
        }

        let header = self.mapped_u32(unwind)?;
        if (header >> 18) & 3 != 0 {
            bail!("Unsupported ARM64 unwind version.");
        }
        let mut epilogs = (header >> 22) & 31;
        let mut code_words = header >> 27;
        let mut codes_rva = unwind + 4;
        if epilogs == 0 && code_words == 0 {
            let extended = self.mapped_u32(codes_rva)?;
            epilogs = extended & 0xFFFF;
            code_words = (extended >> 16) & 0xFF;
            codes_rva += 4;
        }
        if header & (1 << 21) == 0 {
            codes_rva += epilogs * 4;
        }

        // A prologue ending in end_c belongs to a fragment with a parent frame.
        let codes = self.mapped(codes_rva, code_words * 4)?;
        let mut offset = 0;
        while offset < codes.len() {
            let opcode = codes[offset];
            match opcode {
                0xE4 => return Ok((header & 0x3FFFF) * 4),
                0xE5 => bail!("Cannot patch an ARM64 function fragment."),
                _ => offset += arm64_unwind_opcode_size(opcode)?,
            }
        }
        bail!("Unterminated ARM64 unwind prologue.")
    }

    /// x64 chained unwind info points back to the entry that holds the function's prologue.
    fn primary_x64(&self, mut begin: u32, mut end: u32, mut unwind: u32) -> Result<(u32, u32)> {
        let mut visited = HashSet::new();
        while visited.insert(unwind) {
            let info = self.mapped(unwind, 4)?;
            if info[0] >> 3 != 4 {
                return Ok((begin, end));
            }
            let codes = (info[2] as u32 + 1) & !1;
            let chained = self.mapped(unwind + 4 + codes * 2, 12)?;
            begin = u32::from_le_bytes(chained[0..4].try_into()?);
            end = u32::from_le_bytes(chained[4..8].try_into()?);
            unwind = u32::from_le_bytes(chained[8..12].try_into()?);
        }
        bail!("Cyclic x64 unwind chain.")
    }

    pub fn function_lookup(self: Rc<Self>, code: Section) -> Result<FunctionLookup<'a>> {
        let entry_size: u32 = if self.machine == ARM64 { 8 } else { 12 };
        let table = self.mapped(self.exception_rva, self.exception_size)?;
        let count = (self.exception_size / entry_size) as usize;
        let entry_size = entry_size as usize;
        let code_end = code.address + code.range.len() as u64;
        let at = move |offset: usize| -> u32 {
            u32::from_le_bytes(table[offset..offset + 4].try_into().unwrap())
        };

        Ok(Box::new(move |reference: CodeRange, patch_size: usize| {
            let rva = reference.start - self.image_base;
            let (mut found, mut high) = (0, count);
            while found < high {
                let middle = (found + high) / 2;
                if at(middle * entry_size) as u64 <= rva {
                    found = middle + 1;
                } else {
                    high = middle;
                }
            }
            if found > 0 {
                let index = found - 1;
                let mut begin = at(index * entry_size);
                let unwind_or_end = at(index * entry_size + 4);
                let mut end = if self.machine == ARM64 {
                    begin + self.arm64_function_length(unwind_or_end)?
                } else {
                    unwind_or_end
                };
                if reference.end - self.image_base <= end as u64 {
                    if self.machine == X64 {
                        (begin, end) = self.primary_x64(begin, end, at(index * entry_size + 8))?;
                    }
                    let start = self.image_base + begin as u64;
                    if start < code.address
                        || self.image_base + end as u64 > code_end
                        || begin as usize + patch_size > end as usize
                    {
                        bail!("Phoenix host experiment reference is outside a patchable function.");
                    }
                    return Ok((start - code.address) as usize);
                }
                if self.machine == X64 {
                    let gap_end = if found < count {
                        at(found * entry_size) as u64
                    } else {
                        code_end - self.image_base
                    };
                    return self.x64_leaf_function(&code, end as u64, gap_end, reference, patch_size);
                }
            } else if self.machine == X64 {
                let gap_start = code.address - self.image_base;
                let gap_end = if count > 0 { at(0) as u64 } else { code_end - self.image_base };
                return self.x64_leaf_function(&code, gap_start, gap_end, reference, patch_size);
            }
            bail!("Phoenix host experiment reference has no function boundary.")
        }))
    }

    /// Windows x64 omits `.pdata` unwind entries for leaf functions (e.g. tail-calling experiment
    /// wrappers that never touch `rsp`). Locate the 16-byte-aligned leaf start preceded by `int3`
    /// (`0xCC`) padding inside the `.pdata` gap `[gap_start, gap_end)`.
    fn x64_leaf_function(
        &self,
        code: &Section,
        gap_start: u64,
        gap_end: u64,
        reference: CodeRange,
        patch_size: usize,
    ) -> Result<usize> {
        let code_rva = code.address - self.image_base;
        let ref_start = reference.start - self.image_base;
        let ref_end = reference.end - self.image_base;
        if ref_start < gap_start || ref_end > gap_end || ref_start < code_rva {
            bail!("Phoenix host experiment reference has no function boundary.");
        }
        let code_bytes = &self.bytes[code.range.clone()];
        let mut cand = ref_start & !15;
        while cand >= gap_start && cand >= code_rva {
            let off = (cand - code_rva) as usize;
            let preceded_by_pad = cand == gap_start || (off > 0 && code_bytes[off - 1] == 0xCC);
            if preceded_by_pad && code_bytes.get(off).is_some_and(|&b| b != 0xCC) {
                if cand + patch_size as u64 > ref_end {
                    bail!("Phoenix host experiment reference is outside a patchable function.");
                }
                return Ok(off);
            }
            let Some(prev) = cand.checked_sub(16) else { break };
            cand = prev;
        }
        bail!("Phoenix host experiment reference has no function boundary.")
    }
}

fn arm64_unwind_opcode_size(opcode: u8) -> Result<usize> {
    Ok(match opcode {
        0xE0 => 4,
        0xE7 => 3,
        0xC0..=0xDF | 0xE2 => 2,
        0..=0xEC | 0xFC => 1,
        _ => bail!("Unsupported ARM64 unwind opcode."),
    })
}
