//! Live in-process ARM64 Mach-O image scanner, code patcher, and inline entry hooker.
//!
//! Operates directly on Discord Phoenix's mapped `__TEXT` segment via `_dyld_get_image_header(0)`.

use std::ffi::c_void;
use std::slice;

unsafe extern "C" {
    fn _dyld_get_image_header(image_index: u32) -> *const u8;
    fn _dyld_get_image_vmaddr_slide(image_index: u32) -> isize;
    fn mach_task_self() -> u32;
    fn mach_vm_protect(
        target_task: u32,
        address: u64,
        size: u64,
        set_maximum: i32,
        new_protection: i32,
    ) -> i32;
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
    fn fenice_trampoline_slot();
}

// Dedicated 16KB-aligned executable page in `libfenice_mod.dylib` so `mach_vm_protect(RW)`
// never removes `PROT_EXEC` from `write_code` itself while patching the trampoline.
core::arch::global_asm!(
    ".section __TEXT,__fenice_tramp,regular,pure_instructions",
    ".p2align 14",
    ".globl _fenice_trampoline_slot",
    "_fenice_trampoline_slot:",
    ".rept 32",
    "nop",
    ".endr",
    ".p2align 14",
);

const VM_PROT_READ: i32 = 0x01;
const VM_PROT_WRITE: i32 = 0x02;
const VM_PROT_EXECUTE: i32 = 0x04;
const VM_PROT_COPY: i32 = 0x10;

pub struct LiveImage {
    pub text_addr: usize,
    pub text_len: usize,
    pub const_addr: usize,
    pub const_len: usize,
    data_ranges: Vec<(usize, usize)>,
    pub func_starts: Vec<usize>,
}

impl LiveImage {
    /// Inspects image 0 (the main Discord Phoenix executable) in memory.
    pub fn main_executable() -> Option<Self> {
        let header = unsafe { _dyld_get_image_header(0) };
        if header.is_null() {
            return None;
        }
        let slide = unsafe { _dyld_get_image_vmaddr_slide(0) };
        let magic = unsafe { header.cast::<u32>().read_unaligned() };
        if magic != 0xFEED_FACF {
            return None;
        }
        let ncmds = unsafe { header.add(16).cast::<u32>().read_unaligned() };

        let mut text_base = 0usize;
        let mut text_addr = 0usize;
        let mut text_len = 0usize;
        let mut const_addr = 0usize;
        let mut const_len = 0usize;
        let mut data_ranges: Vec<(usize, usize)> = Vec::new();
        let mut linkedit_vm = 0usize;
        let mut linkedit_fileoff = 0usize;
        let mut fstarts_off = 0usize;
        let mut fstarts_size = 0usize;

        let mut off = 32usize;
        for _ in 0..ncmds {
            let cmd = unsafe { header.add(off).cast::<u32>().read_unaligned() };
            let cmdsize = unsafe { header.add(off + 4).cast::<u32>().read_unaligned() } as usize;
            if cmdsize < 8 {
                break;
            }
            match cmd {
                0x19 => {
                    // LC_SEGMENT_64
                    let segname = unsafe { cstr16(header.add(off + 8)) };
                    let vmaddr = unsafe { header.add(off + 24).cast::<u64>().read_unaligned() } as usize;
                    let fileoff = unsafe { header.add(off + 40).cast::<u64>().read_unaligned() } as usize;
                    let nsects = unsafe { header.add(off + 64).cast::<u32>().read_unaligned() } as usize;
                    if segname == "__TEXT" {
                        text_base = (vmaddr as isize + slide) as usize;
                    } else if segname == "__LINKEDIT" {
                        linkedit_vm = (vmaddr as isize + slide) as usize;
                        linkedit_fileoff = fileoff;
                    }
                    for s in 0..nsects {
                        let so = off + 72 + s * 80;
                        let sectname = unsafe { cstr16(header.add(so)) };
                        let s_segname = unsafe { cstr16(header.add(so + 16)) };
                        let s_addr = unsafe { header.add(so + 32).cast::<u64>().read_unaligned() } as usize;
                        let s_size = unsafe { header.add(so + 40).cast::<u64>().read_unaligned() } as usize;
                        if s_segname == "__TEXT" && sectname == "__text" {
                            text_addr = (s_addr as isize + slide) as usize;
                            text_len = s_size;
                        } else if s_segname == "__TEXT" && sectname == "__const" {
                            const_addr = (s_addr as isize + slide) as usize;
                            const_len = s_size;
                        } else if (s_segname == "__DATA_CONST" || s_segname == "__DATA")
                            && (sectname == "__const" || sectname == "__data")
                            && s_size >= 16
                        {
                            data_ranges.push(((s_addr as isize + slide) as usize, s_size));
                        }
                    }
                }
                0x26 => {
                    // LC_FUNCTION_STARTS
                    fstarts_off = unsafe { header.add(off + 8).cast::<u32>().read_unaligned() } as usize;
                    fstarts_size = unsafe { header.add(off + 12).cast::<u32>().read_unaligned() } as usize;
                }
                _ => {}
            }
            off += cmdsize;
        }

        if text_addr == 0 || const_addr == 0 {
            return None;
        }

        let mut func_starts = Vec::new();
        if fstarts_size > 0 && linkedit_vm != 0 && fstarts_off >= linkedit_fileoff {
            let table_ptr = (linkedit_vm + (fstarts_off - linkedit_fileoff)) as *const u8;
            let table = unsafe { slice::from_raw_parts(table_ptr, fstarts_size) };
            let mut addr = text_base;
            let mut p = 0usize;
            while p < table.len() && table[p] != 0 {
                let mut delta = 0usize;
                let mut shift = 0u32;
                while p < table.len() {
                    let b = table[p];
                    p += 1;
                    delta |= ((b & 0x7F) as usize) << shift;
                    shift += 7;
                    if b & 0x80 == 0 {
                        break;
                    }
                }
                addr += delta;
                func_starts.push(addr);
            }
        }

        Some(Self {
            text_addr,
            text_len,
            const_addr,
            const_len,
            data_ranges,
            func_starts,
        })
    }

    pub fn text_bytes(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.text_addr as *const u8, self.text_len) }
    }

    pub fn const_bytes(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.const_addr as *const u8, self.const_len) }
    }

    pub fn read_u32(&self, addr: usize) -> u32 {
        unsafe { (addr as *const u32).read_unaligned() }
    }

    /// Finds every occurrence of `needle` inside `__TEXT,__const`.
    pub fn find_const_bytes(&self, needle: &[u8]) -> Vec<usize> {
        let hay = self.const_bytes();
        if needle.is_empty() || needle.len() > hay.len() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(pos) = find_subslice(&hay[start..], needle) {
            let abs = start + pos;
            out.push(self.const_addr + abs);
            start = abs + 1;
        }
        out
    }

    /// Returns `(start, end)` of the function containing `addr`, from `LC_FUNCTION_STARTS`.
    pub fn function_bounds(&self, addr: usize) -> Option<(usize, usize)> {
        let idx = self.func_starts.partition_point(|&s| s <= addr);
        if idx == 0 {
            return None;
        }
        let start = self.func_starts[idx - 1];
        let end = self
            .func_starts
            .get(idx)
            .copied()
            .unwrap_or(self.text_addr + self.text_len);
        Some((start, end))
    }

    /// Finds every `ADRP + ADD` pair in `__TEXT,__text` that materializes `target_addr`.
    /// Returns the address of the `ADD` instruction.
    pub fn find_adrp_add_refs(&self, target_addr: usize) -> Vec<usize> {
        let target_page = target_addr & !0xFFF;
        let target_off = (target_addr & 0xFFF) as u32;
        let code = self.text_bytes();
        let mut out = Vec::new();
        let mut i = 0usize;
        while i + 8 <= code.len() {
            let w = u32::from_le_bytes(code[i..i + 4].try_into().unwrap());
            if (w & 0x9F00_0000) == 0x9000_0000 {
                let imm = (((w >> 5) & 0x7FFFF) << 2) | ((w >> 29) & 3);
                let signed = ((imm << 11) as i32 >> 11) as i64;
                let pc = self.text_addr + i;
                let page = (pc & !0xFFF).wrapping_add_signed((signed << 12) as isize);
                if page == target_page {
                    let rd = w & 31;
                    for d in [4usize, 8, 12] {
                        if i + d + 4 > code.len() {
                            break;
                        }
                        let w2 = u32::from_le_bytes(code[i + d..i + d + 4].try_into().unwrap());
                        if (w2 & 0xFFC0_0000) == 0x9100_0000
                            && ((w2 >> 5) & 31) == rd
                            && ((w2 >> 10) & 0xFFF) == target_off
                        {
                            out.push(pc + d);
                            break;
                        }
                    }
                }
            }
            i += 4;
        }
        out
    }

    /// Finds every 8-byte-aligned 16-byte Rust `&str` `(ptr, len)` slot in `__DATA_CONST`/`__DATA`
    /// matching `(target_ptr, target_len)`.
    pub fn find_static_str_slots(&self, target_ptr: usize, target_len: usize) -> Vec<usize> {
        let mut out = Vec::new();
        for &(base, len) in &self.data_ranges {
            let bytes = unsafe { slice::from_raw_parts(base as *const u8, len) };
            let mut off = 0usize;
            while off + 16 <= bytes.len() {
                let ptr = usize::from_ne_bytes(bytes[off..off + 8].try_into().unwrap());
                let slen = usize::from_ne_bytes(bytes[off + 8..off + 16].try_into().unwrap());
                if ptr == target_ptr && slen == target_len {
                    out.push(base + off);
                }
                off += 8;
            }
        }
        out
    }

    /// Writes bytes into `__DATA_CONST` / `__DATA` via `mach_vm_protect(VM_PROT_COPY)`.
    pub unsafe fn write_data(&self, addr: usize, bytes: &[u8]) -> Result<(), String> {
        let page_size = 0x4000usize;
        let page = addr & !(page_size - 1);
        let end = (addr + bytes.len() + page_size - 1) & !(page_size - 1);
        let size = (end - page) as u64;
        let task = unsafe { mach_task_self() };

        let kr = unsafe {
            mach_vm_protect(
                task,
                page as u64,
                size,
                0,
                VM_PROT_READ | VM_PROT_WRITE | VM_PROT_COPY,
            )
        };
        if kr != 0 {
            return Err(format!("mach_vm_protect RW failed (kr={kr}) at {addr:#x}"));
        }

        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len());
        }
        Ok(())
    }

    /// Writes bytes into `__TEXT` (code or `__const`) via `mach_vm_protect(VM_PROT_COPY)`.
    pub unsafe fn write_code(&self, addr: usize, bytes: &[u8]) -> Result<(), String> {
        let page_size = 0x4000usize; // 16 KB pages on Apple Silicon
        let page = addr & !(page_size - 1);
        let end = (addr + bytes.len() + page_size - 1) & !(page_size - 1);
        let size = (end - page) as u64;
        let task = unsafe { mach_task_self() };

        let kr = unsafe {
            mach_vm_protect(
                task,
                page as u64,
                size,
                0,
                VM_PROT_READ | VM_PROT_WRITE | VM_PROT_COPY,
            )
        };
        if kr != 0 {
            return Err(format!("mach_vm_protect RW failed (kr={kr}) at {addr:#x}"));
        }

        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr as *mut u8, bytes.len());
        }

        let kr2 = unsafe {
            mach_vm_protect(task, page as u64, size, 0, VM_PROT_READ | VM_PROT_EXECUTE)
        };
        if kr2 != 0 {
            return Err(format!("mach_vm_protect RX failed (kr={kr2}) at {addr:#x}"));
        }
        unsafe { sys_icache_invalidate(addr as *mut c_void, bytes.len()) };
        Ok(())
    }

    /// Follows a short LLVM outlined stub (1-6 instructions ending in unconditional `B target`).
    pub fn follow_stub(&self, addr: usize) -> usize {
        for step in 0..6 {
            let pc = addr + step * 4;
            let w = self.read_u32(pc);
            if let Some(target) = decode_b(pc, w) {
                return target;
            }
            if w == 0xD65F_03C0 {
                // `ret` — not a tail-branch stub
                break;
            }
        }
        addr
    }
}

/// Decodes an ARM64 unconditional `B` instruction (`0x14000000` mask `0xFC000000`).
pub fn decode_b(pc: usize, w: u32) -> Option<usize> {
    if (w & 0xFC00_0000) == 0x1400_0000 {
        let imm = ((w & 0x03FF_FFFF) << 6) as i32 >> 6;
        Some(pc.wrapping_add_signed((imm as isize) * 4))
    } else {
        None
    }
}

/// Decodes an ARM64 `BL` instruction (`0x94000000` mask `0xFC000000`).
pub fn decode_bl(pc: usize, w: u32) -> Option<usize> {
    if (w & 0xFC00_0000) == 0x9400_0000 {
        let imm = ((w & 0x03FF_FFFF) << 6) as i32 >> 6;
        Some(pc.wrapping_add_signed((imm as isize) * 4))
    } else {
        None
    }
}

/// Installs an ARM64 16-byte inline entry hook (`ldr x16, #8; br x16; .quad detour`) at `func`,
/// writing the relocated trampoline into our signed `__TEXT,__text` slot (`fenice_trampoline_slot`).
pub unsafe fn install_arm64_hook(
    image: &LiveImage,
    func: usize,
    detour: usize,
) -> Result<usize, String> {
    let mut orig = [0u32; 4];
    for (idx, slot) in orig.iter_mut().enumerate() {
        *slot = image.read_u32(func + idx * 4);
    }

    let mut code: Vec<u32> = Vec::with_capacity(24);
    for (idx, &w) in orig.iter().enumerate() {
        let pc = func + idx * 4;
        if let Some(bl_target) = decode_bl(pc, w) {
            // Relocate `bl target` using IP1 (`x17`):
            //   ldr x17, #12  (0x58000071)
            //   blr x17       (0xD63F0220)
            //   b   #12       (0x14000003)
            //   .quad bl_target
            code.push(0x5800_0071);
            code.push(0xD63F_0220);
            code.push(0x1400_0003);
            code.push(bl_target as u32);
            code.push((bl_target >> 32) as u32);
        } else if decode_b(pc, w).is_some() || (w & 0x9F00_0000) == 0x9000_0000 {
            return Err(format!("Unsupported PC-relative instruction {w:#010x} at {pc:#x}"));
        } else {
            code.push(w);
        }
    }

    // Jump back to `func + 16`:
    let resume = func + 16;
    code.push(0x5800_0050);
    code.push(0xD61F_0200);
    code.push(resume as u32);
    code.push((resume >> 32) as u32);

    if code.len() > 32 {
        return Err("trampoline exceeds 128-byte slot".into());
    }
    let mut tramp_bytes = Vec::with_capacity(code.len() * 4);
    for w in &code {
        tramp_bytes.extend_from_slice(&w.to_le_bytes());
    }
    let tramp = fenice_trampoline_slot as *const () as usize;
    unsafe { image.write_code(tramp, &tramp_bytes)? };

    // Overwrite `func` with 16-byte jump to `detour`:
    let patch: [u32; 4] = [
        0x5800_0050, // ldr x16, #8
        0xD61F_0200, // br x16
        detour as u32,
        (detour >> 32) as u32,
    ];
    let mut patch_bytes = [0u8; 16];
    for (idx, w) in patch.iter().enumerate() {
        patch_bytes[idx * 4..idx * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    unsafe { image.write_code(func, &patch_bytes)? };

    Ok(tramp)
}

unsafe fn cstr16(ptr: *const u8) -> String {
    let raw = unsafe { slice::from_raw_parts(ptr, 16) };
    let end = raw.iter().position(|&b| b == 0).unwrap_or(16);
    String::from_utf8_lossy(&raw[..end]).into_owned()
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}
