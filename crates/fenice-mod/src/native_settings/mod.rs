//! Native GPUI Settings integration for Discord Phoenix on ARM64 macOS.
//!
//! Injects **Fenice** directly into Discord Phoenix's native GPUI User Settings sidebar
//! (page 24, right below Developer and above Log Out) and renders native Mana GPUI
//! controls directly inside Discord's Settings scroll viewport — no AppKit overlay.

mod gpui;
pub(crate) mod macho_mem;

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use fenice_plugin_api::{LogLevel, PluginEvent};

use crate::host;

use self::gpui::RawAnyElement;
use self::macho_mem::{LiveImage, install_arm64_hook};

const FENICE_PAGE: u8 = 24;

static ORIG_SECTION_TRAMP: AtomicUsize = AtomicUsize::new(0);
static PAGE_OFFSET: AtomicUsize = AtomicUsize::new(0);
static LAST_PAGE: AtomicUsize = AtomicUsize::new(usize::MAX);

core::arch::global_asm!(
    ".globl _fenice_section_entry",
    "_fenice_section_entry:",
    "mov x5, x8",
    "b _fenice_section_detour",
);

unsafe extern "C" {
    fn fenice_section_entry();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn fenice_section_detour(
    host_state: *mut c_void,
    host_data: *mut c_void,
    host_vtable: *const c_void,
    window: *mut c_void,
    cx: *mut c_void,
    sret: *mut RawAnyElement,
) {
    if !host_state.is_null() && !sret.is_null() {
        let off = PAGE_OFFSET.load(Ordering::Acquire);
        let page = unsafe { *host_state.cast::<u8>().add(off) };
        let prev = LAST_PAGE.swap(usize::from(page), Ordering::AcqRel);
        if prev != usize::from(page) {
            if page == FENICE_PAGE {
                host::runtime()
                    .broadcast_event(&PluginEvent::FeniceSectionChanged { active: true });
            } else if prev == usize::from(FENICE_PAGE) {
                host::runtime()
                    .broadcast_event(&PluginEvent::FeniceSectionChanged { active: false });
            }
        }
        if page == FENICE_PAGE {
            let ok = std::panic::catch_unwind(|| gpui::render_fenice_page(sret)).unwrap_or(false);
            if ok {
                return;
            }
        }
    }

    let tramp = ORIG_SECTION_TRAMP.load(Ordering::Acquire);
    if tramp != 0 {
        unsafe {
            core::arch::asm!(
                "blr {tramp}",
                tramp = in(reg) tramp,
                in("x8") sret,
                in("x0") host_state,
                in("x1") host_data,
                in("x2") host_vtable,
                in("x3") window,
                in("x4") cx,
                clobber_abi("C"),
            );
        }
    }
}

/// Installs the native GPUI **Fenice** sidebar entry and section render hook.
/// Must run synchronously from the dylib constructor before Discord's threads start.
pub fn install() {
    let Some(image) = LiveImage::main_executable() else {
        return;
    };

    if let Err(err) = install_inner(&image) {
        host::runtime().log(
            "fenice",
            LogLevel::Warn,
            format!("Native GPUI Settings hook skipped: {err}"),
        );
    }

    crate::proxy::install_and_start(&image);
}

fn install_inner(image: &LiveImage) -> Result<(), String> {
    // 1. Locate sidebar label (`Phoenix DevDESKTOP_PHOENIX_DEV` or `PhoenixDESKTOP_PHOENIX`).
    let (label_addr, orig_len) = if let Some(&addr) = image
        .find_const_bytes(b"Phoenix DevDESKTOP_PHOENIX_DEV")
        .first()
    {
        (addr, 11u32)
    } else if let Some(&addr) = image.find_const_bytes(b"PhoenixDESKTOP_PHOENIX").first() {
        (addr, 7u32)
    } else {
        return Err("page 24 label string not found".into());
    };

    let len_insn_addr = image
        .find_adrp_add_refs(label_addr)
        .into_iter()
        .find_map(|add_pc| {
            let next = add_pc + 4;
            let w = image.read_u32(next);
            // `movz wRd, #orig_len`: `(w & 0xFFE0_0000) == 0x5280_0000`
            let imm = (w >> 5) & 0xFFFF;
            ((w & 0xFFE0_0000) == 0x5280_0000 && imm == orig_len).then_some(next)
        })
        .ok_or("page 24 label length immediate not found")?;

    // 2. Locate page 24 visibility guards (`sub wA, wB, #9; cmp wA, #0xf; b.hi`).
    let guards = find_visibility_guards(image);
    if guards.is_empty() || guards.len() > 4 {
        return Err(format!("expected 1-4 visibility guards, found {}", guards.len()));
    }

    // 3. Locate `host::section` and its active-page byte offset.
    let (section_fn, page_offset) = find_settings_section(image)?;

    // 4. Resolve Discord's native GPUI / Mana builders before patching anything.
    gpui::locate(image)?;

    // 5. Install the `host::section` inline entry hook.
    PAGE_OFFSET.store(page_offset, Ordering::Release);
    let tramp = unsafe {
        install_arm64_hook(image, section_fn, fenice_section_entry as *const () as usize)?
    };
    ORIG_SECTION_TRAMP.store(tramp, Ordering::Release);

    // 6. Patch page 24 label -> "Fenice" (len 6) and unlock visibility guard (`#0xf` -> `#0xe`).
    unsafe {
        image.write_code(label_addr, b"Fenice")?;
        let orig_mov = image.read_u32(len_insn_addr);
        let new_mov = (orig_mov & !(0xFFFF << 5)) | (6 << 5);
        image.write_code(len_insn_addr, &new_mov.to_le_bytes())?;

        for &cmp_addr in &guards {
            let orig_cmp = image.read_u32(cmp_addr);
            let new_cmp = (orig_cmp & !(0xFFF << 10)) | (0xE << 10);
            image.write_code(cmp_addr, &new_cmp.to_le_bytes())?;
        }
    }

    host::runtime().log(
        "fenice",
        LogLevel::Info,
        format!(
            "Native GPUI Settings active: page 24 -> Fenice, {} guard(s) unlocked, section @ {section_fn:#x} (page +{page_offset:#x})",
            guards.len()
        ),
    );
    Ok(())
}

/// Scans `__TEXT,__text` for `sub wA, wB, #9; cmp wA, #0xf; b.hi`.
fn find_visibility_guards(image: &LiveImage) -> Vec<usize> {
    let code = image.text_bytes();
    let mut found = Vec::new();
    let mut i = 0usize;
    while i + 12 <= code.len() {
        let w0 = u32::from_le_bytes(code[i..i + 4].try_into().unwrap());
        if (w0 & 0xFFFF_FC00) == 0x5100_2400 {
            let rd = w0 & 31;
            let w1 = u32::from_le_bytes(code[i + 4..i + 8].try_into().unwrap());
            let w2 = u32::from_le_bytes(code[i + 8..i + 12].try_into().unwrap());
            let rn1 = (w1 >> 5) & 31;
            if (w1 & 0xFFFF_FC1F) == 0x7100_3C1F
                && rn1 == rd
                && (w2 & 0xFF00_001F) == 0x5400_0008
            {
                found.push(image.text_addr + i + 4);
            }
        }
        i += 4;
    }
    found
}

/// Locates `host::section` via `"privacy-loading"` (or `"account-loading"`) and extracts `page_offset`.
fn find_settings_section(image: &LiveImage) -> Result<(usize, usize), String> {
    let anchor = image
        .find_const_bytes(b"privacy-loading")
        .into_iter()
        .next()
        .or_else(|| image.find_const_bytes(b"account-loading").into_iter().next())
        .ok_or("missing `privacy-loading` / `account-loading` anchor")?;
    let ref_pc = *image
        .find_adrp_add_refs(anchor)
        .first()
        .ok_or("missing code reference to section anchor")?;
    let (fn_start, fn_end) = image
        .function_bounds(ref_pc)
        .ok_or("section function has no LC_FUNCTION_STARTS entry")?;

    // Track registers holding `x0` (`host_state`) and find `ldrb wN, [xS, #offset]`,
    // or match `ldrb wRt, [xRn, #off]; cmp wRt, #pages` (when LLVM outlines the prologue `mov`).
    let mut state_regs: Vec<u32> = vec![0];
    let limit = (fn_start + 0x180).min(fn_end);
    let mut pc = fn_start;
    while pc < limit {
        let w = image.read_u32(pc);
        // `mov xRd, x0` (`orr xRd, xzr, x0` -> `0xAA00_03E0 | rd`)
        if (w & 0xFFFF_FFE0) == 0xAA00_03E0 {
            state_regs.push(w & 31);
        }
        // `ldrb wRt, [xRn, #imm]` (`(w & 0xFFC0_0000) == 0x3940_0000`)
        if (w & 0xFFC0_0000) == 0x3940_0000 {
            let rt = w & 31;
            let rn = (w >> 5) & 31;
            let off = ((w >> 10) & 0xFFF) as usize;
            if (0x100..=0x2000).contains(&off) {
                if state_regs.contains(&rn) {
                    return Ok((fn_start, off));
                }
                // Check next 1..=2 instructions for `cmp wRt, #imm` (switch over SettingsPage enum).
                for delta in [4usize, 8usize] {
                    if pc + delta < fn_end {
                        let nw = image.read_u32(pc + delta);
                        // 32-bit `subs wzr, wRn, #imm12` (`(nw & 0xFFC0_001F) == 0x7100_001F`).
                        if (nw & 0xFFC0_001F) == 0x7100_001F {
                            let cmp_rn = (nw >> 5) & 31;
                            let cmp_imm = (nw >> 10) & 0xFFF;
                            if cmp_rn == rt && (16..=48).contains(&cmp_imm) {
                                return Ok((fn_start, off));
                            }
                        }
                    }
                }
            }
        }
        pc += 4;
    }

    Err("active page offset load not found in host::section".into())
}
