//! Native GPUI / Mana widget bindings for rendering Fenice directly inside Discord Phoenix's
//! User Settings scroll viewport (page 24) with zero AppKit overlay.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::process::Command;
use std::sync::{LazyLock, Mutex, OnceLock};

use fenice_plugin_api::{LogLevel, SettingKind, SettingValue};

use crate::host;
use crate::paths;

use super::macho_mem::{LiveImage, decode_bl};

/// `gpui::SharedString` (24 bytes): tag `0x18` = `Static(&'static str)`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SharedString {
    pub tag: u8,
    _pad: [u8; 7],
    pub ptr: *const u8,
    pub len: usize,
}

impl SharedString {
    pub fn from_interned(s: &str) -> Self {
        let static_s = intern_str(s);
        Self {
            tag: 0x18,
            _pad: [0; 7],
            ptr: static_s.as_ptr(),
            len: static_s.len(),
        }
    }
}

static INTERNED: LazyLock<Mutex<HashSet<&'static str>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn intern_str(s: &str) -> &'static str {
    let mut set = INTERNED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&existing) = set.get(s) {
        return existing;
    }
    let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
    set.insert(leaked);
    leaked
}

/// Oversized 16-byte-aligned scratch buffer for Discord's opaque GPUI/Mana structs.
#[repr(C, align(16))]
pub struct Scratch<const N: usize>([u8; N]);

impl<const N: usize> Scratch<N> {
    pub const fn zeroed() -> Self {
        Self([0; N])
    }

    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }

    pub fn write_usize(&mut self, offset: usize, value: usize) {
        if offset + std::mem::size_of::<usize>() <= N {
            unsafe {
                self.0
                    .as_mut_ptr()
                    .add(offset)
                    .cast::<usize>()
                    .write_unaligned(value);
            }
        }
    }
}

pub type RawDiv = Scratch<0x800>;
pub type RawSwitch = Scratch<0x800>;
pub type RawButton = Scratch<0x800>;

#[repr(C, align(8))]
pub struct RawAnyElement([u8; 64]);

/// Dynamically resolved `gpui::StyleRefinement` field offsets (zero hardcoded hex offsets).
#[derive(Clone, Copy, Debug, Default)]
pub struct StyleOffsets {
    pub gap: Option<usize>,
    pub pad_top: Option<usize>,
    pub pad_bottom: Option<usize>,
    pub border_bottom: Option<usize>,
    pub height: Option<usize>,
    pub border_color_tag: Option<usize>,
}

/// Resolved Discord GPUI / Mana builder addresses and callback field offsets.
#[derive(Clone, Copy, Debug)]
pub struct GpuiBuilders {
    pub caller_loc: usize,
    pub div_new: usize,
    pub div_flex: usize,
    pub div_flex_col: usize,
    pub div_style_mut: usize,
    pub style: StyleOffsets,
    pub div_child_div: usize,
    pub div_into_any: usize,
    pub switch_new: usize,
    pub switch_label: usize,
    pub switch_into_div: usize,
    pub switch_on_change_off: usize,
    pub button_new: usize,
    pub button_variant_off: usize,
    pub button_on_click_off: usize,
    pub action_row: usize,
}

static BUILDERS: OnceLock<GpuiBuilders> = OnceLock::new();

pub fn builders() -> Option<&'static GpuiBuilders> {
    BUILDERS.get()
}

/// Dynamically resolves Discord's GPUI/Mana widget builders from unique string anchors.
pub fn locate(image: &LiveImage) -> Result<&'static GpuiBuilders, String> {
    if let Some(b) = BUILDERS.get() {
        return Ok(b);
    }

    // 1. Locate Div + Switch builders around `"set-devmodeDeveloper Mode"`.
    let dev_str = *image
        .find_const_bytes(b"set-devmodeDeveloper Mode")
        .first()
        .ok_or("missing anchor `set-devmodeDeveloper Mode`")?;
    let dev_ref = *image
        .find_adrp_add_refs(dev_str)
        .first()
        .ok_or("missing code ref to `set-devmodeDeveloper Mode`")?;

    // Find `adrp x0 + add x0 (caller_loc); bl div_new` in `[dev_ref - 0x48 .. dev_ref]`,
    // followed by `div_flex` and `div_flex_col`.
    let mut caller_loc = 0usize;
    let mut div_new_pc = 0usize;
    let mut pc = dev_ref.saturating_sub(0x48);
    while pc + 8 < dev_ref {
        let w0 = image.read_u32(pc);
        let w1 = image.read_u32(pc + 4);
        let w2 = image.read_u32(pc + 8);
        if (w0 & 0x9F00_0000) == 0x9000_0000
            && (w0 & 31) == 0
            && (w1 & 0xFFC0_0000) == 0x9100_0000
            && ((w1 >> 5) & 31) == 0
            && decode_bl(pc + 8, w2).is_some()
        {
            let imm = (((w0 >> 5) & 0x7FFFF) << 2) | ((w0 >> 29) & 3);
            let signed = ((imm << 11) as i32 >> 11) as i64;
            let page = (pc & !0xFFF).wrapping_add_signed((signed << 12) as isize);
            caller_loc = page + (((w1 >> 10) & 0xFFF) as usize);
            div_new_pc = pc + 8;
        }
        pc += 4;
    }
    if caller_loc == 0 || div_new_pc == 0 {
        return Err("could not find `adrp/add x0; bl div_new` before devmode".into());
    }

    let mut div_calls = Vec::new();
    let mut scan = div_new_pc;
    while scan < dev_ref && div_calls.len() < 3 {
        let w = image.read_u32(scan);
        if let Some(target) = decode_bl(scan, w) {
            let real = image.follow_stub(target);
            if !is_pure_prep_helper(image, real) {
                div_calls.push(real);
            }
        }
        scan += 4;
    }
    if div_calls.len() < 3 {
        return Err(format!("expected 3 Div calls before devmode, found {}", div_calls.len()));
    }
    let (div_new, div_flex, div_flex_col) = (div_calls[0], div_calls[1], div_calls[2]);

    // Collect `BL` instructions after `dev_ref` up to `dev_ref + 0x130`.
    let mut after_calls = Vec::new();
    let mut pc = dev_ref + 4;
    let scan_end = dev_ref + 0x130;
    while pc < scan_end {
        let w = image.read_u32(pc);
        if let Some(target) = decode_bl(pc, w) {
            let real = image.follow_stub(target);
            if !is_pure_prep_helper(image, real) {
                after_calls.push((pc, real));
            }
        }
        pc += 4;
    }

    // `after_calls` order from `set-devmodeDeveloper Mode`:
    //   [0] switch_new
    //   [1] i18n translate("Developer Mode")
    //   [2] switch_label
    //   [3] i18n translate(description)
    //   [4] switch_desc
    //   [5] closure helper
    //   [6] switch_on_change (`str xN, [x19, #off]`)
    //   [7] switch_into_div
    //   [8] search_highlight
    //   [9] div_child_div
    let switch_new = after_calls.first().ok_or("switch_new not found")?.1;
    let switch_label = after_calls.get(2).ok_or("switch_label not found")?.1;

    let mut switch_on_change_off = 0usize;
    let mut switch_on_change_idx = 0usize;
    for (idx, &(_, target)) in after_calls.iter().enumerate().skip(5) {
        if let Some(off) = find_x19_store_offset(image, target) {
            switch_on_change_off = off;
            switch_on_change_idx = idx;
            break;
        }
    }
    if switch_on_change_off == 0 {
        return Err("could not resolve Switch::on_change offset".into());
    }
    let switch_into_div = after_calls
        .get(switch_on_change_idx + 1)
        .ok_or("switch_into_div not found")?
        .1;

    // 2. Locate Button + ActionRow + Div::into_any_element around `"phoenix-updates-sign-out"`.
    let btn_str = *image
        .find_const_bytes(b"phoenix-updates-sign-out")
        .first()
        .ok_or("missing anchor `phoenix-updates-sign-out`")?;
    let btn_ref = *image
        .find_adrp_add_refs(btn_str)
        .first()
        .ok_or("missing code ref to `phoenix-updates-sign-out`")?;

    let mut btn_calls = Vec::new();
    let mut pc = btn_ref + 4;
    while pc < btn_ref + 0xF0 {
        let w = image.read_u32(pc);
        if let Some(target) = decode_bl(pc, w) {
            let real = image.follow_stub(target);
            if !is_pure_prep_helper(image, real) {
                btn_calls.push((pc, real));
            }
        }
        pc += 4;
    }

    let (button_new_pc, button_new) = *btn_calls.first().ok_or("button_new not found")?;
    // `strb wN, [xM, #variant_off]` immediately follows `bl Button::new` at `phoenix-updates-sign-out`.
    let button_variant_off = {
        let w = image.read_u32(button_new_pc + 4);
        if (w & 0xFFC0_0000) == 0x3900_0000 {
            ((w >> 10) & 0xFFF) as usize
        } else {
            0
        }
    };
    let mut button_on_click_off = 0usize;
    for &(_, target) in btn_calls.iter().skip(1).take(5) {
        if let Some(off) = find_x19_store_offset(image, target) {
            button_on_click_off = off;
            break;
        }
    }
    if button_on_click_off == 0 {
        return Err("could not resolve Button::on_click offset".into());
    }

    // `action_row` is the callee that calls `div_new` and `div_flex` early in its body.
    let action_row_idx = btn_calls
        .iter()
        .position(|&(_, target)| calls_div_new_and_flex(image, target, div_new, div_flex))
        .ok_or("action_row not found after `phoenix-updates-sign-out`")?;
    let action_row = btn_calls[action_row_idx].1;
    let div_into_any = btn_calls
        .get(action_row_idx + 1)
        .ok_or("div_into_any not found after action_row")?
        .1;

    // `Div::child(Div)` is the last non-prep `BL` before the second `div_new` call inside `action_row`.
    let div_child_div = find_div_child_div(image, action_row, div_new)
        .ok_or("div_child_div not found inside action_row")?;

    // `div_style_mut` and `StyleRefinement` field offsets resolved from `action_row`'s styled Div helpers.
    let div_style_mut = find_div_style_mut(image, action_row, div_new, div_flex);
    let style = if div_style_mut != 0 {
        resolve_style_offsets(image, action_row, div_style_mut)
    } else {
        StyleOffsets::default()
    };

    let resolved = GpuiBuilders {
        caller_loc,
        div_new,
        div_flex,
        div_flex_col,
        div_style_mut,
        style,
        div_child_div,
        div_into_any,
        switch_new,
        switch_label,
        switch_into_div,
        switch_on_change_off,
        button_new,
        button_variant_off,
        button_on_click_off,
        action_row,
    };
    host::runtime().log(
        "fenice",
        LogLevel::Info,
        format!(
            "Resolved native GPUI builders (div_new={:#x}, switch_off={:#x}, button_off={:#x}, variant_off={:#x}, action_row={:#x}, style={:?})",
            resolved.div_new,
            resolved.switch_on_change_off,
            resolved.button_on_click_off,
            resolved.button_variant_off,
            resolved.action_row,
            resolved.style
        ),
    );
    let _ = BUILDERS.set(resolved);
    Ok(BUILDERS.get().unwrap())
}

/// Returns true if `addr` is a tiny LLVM outlined arg-setup helper (2-4 insns ending in `ret`).
fn is_pure_prep_helper(image: &LiveImage, addr: usize) -> bool {
    for step in 0..5 {
        let w = image.read_u32(addr + step * 4);
        if w == 0xD65F_03C0 {
            return true;
        }
        if decode_bl(addr + step * 4, w).is_some() {
            return false;
        }
    }
    false
}

/// Scans a `Switch::on_change` or `Button::on_click` body for `str xN, [x19, #off]` (`0x180..=0x380`).
fn find_x19_store_offset(image: &LiveImage, func: usize) -> Option<usize> {
    for step in 0..24 {
        let w = image.read_u32(func + step * 4);
        // 64-bit unsigned-offset `str xRt, [xRn, #imm*8]`: `(w & 0xFFC0_0000) == 0xF900_0000`.
        if (w & 0xFFC0_0000) == 0xF900_0000 {
            let rn = (w >> 5) & 31;
            let off = (((w >> 10) & 0xFFF) as usize) * 8;
            if rn == 19 && (0x180..=0x380).contains(&off) {
                return Some(off);
            }
        }
    }
    None
}

fn calls_div_new_and_flex(image: &LiveImage, func: usize, div_new: usize, div_flex: usize) -> bool {
    let mut saw_new = false;
    let mut saw_flex = false;
    for step in 0..24 {
        let pc = func + step * 4;
        let w = image.read_u32(pc);
        if let Some(target) = decode_bl(pc, w) {
            let real = image.follow_stub(target);
            if real == div_new {
                saw_new = true;
            } else if real == div_flex {
                saw_flex = true;
            }
        }
    }
    saw_new && saw_flex
}

/// Dynamically resolves `StyleRefinement` offsets (`gap`, `padding`, `border_widths.bottom`,
/// `size.height`, `border_color`) from `action_row`'s styled Div helpers and their `gpui::Styled`
/// neighbors around `div_py`.
fn resolve_style_offsets(image: &LiveImage, action_row: usize, div_style_mut: usize) -> StyleOffsets {
    let mut out = StyleOffsets::default();
    let mut py_helper = 0usize;

    // 1. Extract `gap` (`stp x8, x8, [x0, #off]`) and `pad_top`/`pad_bottom` (`str x8, [x0, #t]; str x8, [x0, #b]`)
    // directly from the styled Div helpers called by `action_row`.
    for step in 0..40 {
        let pc = action_row + step * 4;
        let Some(target) = decode_bl(pc, image.read_u32(pc)) else {
            continue;
        };
        let func = image.follow_stub(target);
        for i in 0..12 {
            let ipc = func + i * 4;
            let Some(sub) = decode_bl(ipc, image.read_u32(ipc)) else {
                continue;
            };
            if image.follow_stub(sub) != div_style_mut {
                continue;
            }
            let w1 = image.read_u32(ipc + 4);
            let w2 = image.read_u32(ipc + 8);
            let w3 = image.read_u32(ipc + 12);
            let w4 = image.read_u32(ipc + 16);
            // `fmov w8, s8` (0x1e260108) + `lsl x8, x8, #32` (0xd3607d08)
            if w1 == 0x1E26_0108 && w2 == 0xD360_7D08 {
                // `stp x8, x8, [x0, #imm*8]`: `(w3 & 0xFFC0_7FFF) == 0xA900_2008`
                if (w3 & 0xFFC0_7FFF) == 0xA900_2008 {
                    let imm7 = ((w3 >> 15) & 0x7F) as i32;
                    let signed = (imm7 << 25) >> 25;
                    if signed > 0 {
                        out.gap = Some((signed as usize) * 8);
                    }
                }
                // `str x8, [x0, #a*8]; str x8, [x0, #b*8]`: `(w & 0xFFC0_03FF) == 0xF900_0008`
                if (w3 & 0xFFC0_03FF) == 0xF900_0008 && (w4 & 0xFFC0_03FF) == 0xF900_0008 {
                    let a = (((w3 >> 10) & 0xFFF) as usize) * 8;
                    let b = (((w4 >> 10) & 0xFFF) as usize) * 8;
                    if b == a + 0x10 {
                        out.pad_top = Some(a);
                        out.pad_bottom = Some(b);
                        py_helper = func;
                    }
                }
            }
            break;
        }
    }

    if py_helper == 0 {
        return out;
    }

    // 2. Scan the surrounding `gpui::Styled` block around `py_helper` (`±0x1000` bytes) for
    // `border_color`, `border_widths`, and `size.height`.
    let scan_start = py_helper.saturating_sub(0x1000).max(image.text_addr);
    let scan_end = (py_helper + 0x1000).min(image.text_addr + image.text_len - 24);
    let mut border_edge_offs: Vec<usize> = Vec::new();
    let mut single_len_offs: Vec<usize> = Vec::new();

    let mut pc = scan_start;
    while pc < scan_end {
        if let Some(sub) = decode_bl(pc, image.read_u32(pc))
            && image.follow_stub(sub) == div_style_mut
        {
            let w1 = image.read_u32(pc + 4);
            let w2 = image.read_u32(pc + 8);
            let w3 = image.read_u32(pc + 12);
            let w4 = image.read_u32(pc + 16);

            // `border_color`: `mov w8, #1` (0x52800028), `str w8, [x0, #tag]` (0xB9000008 mask 0xFFC003FF),
            // `ldr q0, ...`, `stur q0, [x0, #tag+4]`
            if w1 == 0x5280_0028 && (w2 & 0xFFC0_03FF) == 0xB900_0008 && (w4 & 0xFFE0_0C1F) == 0x3C80_0000
            {
                let tag_off = (((w2 >> 10) & 0xFFF) as usize) * 4;
                let q_off = ((w4 >> 12) & 0x1FF) as usize;
                if q_off == tag_off + 4 {
                    out.border_color_tag = Some(tag_off);
                }
            }

            // `border_widths` edge: `str wzr, [x0, #off*4]; str s8, [x0, #(off+1)*4]`
            if (w1 & 0xFFC0_03FF) == 0xB900_001F && (w2 & 0xFFC0_03FF) == 0xBD00_0008 {
                let off0 = (((w1 >> 10) & 0xFFF) as usize) * 4;
                let off1 = (((w2 >> 10) & 0xFFF) as usize) * 4;
                if off1 == off0 + 4 {
                    border_edge_offs.push(off0);
                }
            }

            // Single pixel length setter (`fmov w8, s8; lsl x8, x8, #32; str x8, [x0, #off]`)
            if w1 == 0x1E26_0108 && w2 == 0xD360_7D08 && (w3 & 0xFFC0_03FF) == 0xF900_0008 {
                let off = (((w3 >> 10) & 0xFFF) as usize) * 8;
                single_len_offs.push(off);
            }
        }
        pc += 4;
    }

    // `border_widths` has 4 consecutive 8-byte edges `[top, right, bottom, left]`.
    border_edge_offs.sort_unstable();
    border_edge_offs.dedup();
    for win in border_edge_offs.windows(4) {
        if win[1] == win[0] + 8 && win[2] == win[0] + 16 && win[3] == win[0] + 24 {
            out.border_bottom = Some(win[2]);
            break;
        }
    }

    // `size` has `(width, height)` separated by 16 bytes (`0x1f8`, `0x208`), strictly after `gap`.
    if let Some(gap_off) = out.gap {
        single_len_offs.sort_unstable();
        single_len_offs.dedup();
        for &h in &single_len_offs {
            if h > gap_off + 0x20 && single_len_offs.contains(&(h - 0x10)) {
                out.height = Some(h);
                break;
            }
        }
    }

    out
}

/// Finds `div_style_mut` by checking the first `BL` inside the styled Div helpers called by `action_row`.
fn find_div_style_mut(image: &LiveImage, action_row: usize, div_new: usize, div_flex: usize) -> usize {
    let mut counts: HashMap<usize, usize> = HashMap::new();
    for step in 0..40 {
        let pc = action_row + step * 4;
        let w = image.read_u32(pc);
        if let Some(target) = decode_bl(pc, w) {
            let real = image.follow_stub(target);
            if real == div_new || real == div_flex || is_pure_prep_helper(image, real) {
                continue;
            }
            // Look at the first `BL` in `real`'s prologue (first 12 insns).
            for inner in 0..12 {
                let ipc = real + inner * 4;
                if let Some(sub) = decode_bl(ipc, image.read_u32(ipc)) {
                    let sub_real = image.follow_stub(sub);
                    *counts.entry(sub_real).or_insert(0) += 1;
                    break;
                }
            }
        }
    }
    counts
        .into_iter()
        .filter(|&(_, c)| c >= 3)
        .max_by_key(|&(_, c)| c)
        .map(|(addr, _)| addr)
        .unwrap_or(0)
}

/// Finds `Div::child(Div)` inside `action_row`: the last non-prep `BL` before the second `div_new`.
fn find_div_child_div(image: &LiveImage, action_row: usize, div_new: usize) -> Option<usize> {
    let mut div_new_count = 0usize;
    let mut last_call = None;
    for step in 0..80 {
        let pc = action_row + step * 4;
        let w = image.read_u32(pc);
        if let Some(target) = decode_bl(pc, w) {
            let real = image.follow_stub(target);
            if real == div_new {
                div_new_count += 1;
                if div_new_count == 2 {
                    return last_call;
                }
            } else if !is_pure_prep_helper(image, real) {
                last_call = Some(real);
            }
        }
    }
    None
}

// MARK: - AAPCS64 sret (`x8`) calls

#[inline(always)]
unsafe fn sret1(func: usize, out: *mut u8, a0: usize) {
    unsafe {
        core::arch::asm!(
            "blr {func}",
            func = in(reg) func,
            in("x8") out,
            in("x0") a0,
            clobber_abi("C"),
        );
    }
}

#[inline(always)]
unsafe fn sret2(func: usize, out: *mut u8, a0: usize, a1: usize) {
    unsafe {
        core::arch::asm!(
            "blr {func}",
            func = in(reg) func,
            in("x8") out,
            in("x0") a0,
            in("x1") a1,
            clobber_abi("C"),
        );
    }
}

#[inline(always)]
unsafe fn sret3(func: usize, out: *mut u8, a0: usize, a1: usize, a2: usize) {
    unsafe {
        core::arch::asm!(
            "blr {func}",
            func = in(reg) func,
            in("x8") out,
            in("x0") a0,
            in("x1") a1,
            in("x2") a2,
            clobber_abi("C"),
        );
    }
}

// MARK: - Pinned `Rc<dyn Fn>` callbacks for native Mana Switch & Button

#[repr(C)]
struct PinnedRc {
    strong: usize,
    weak: usize,
    action_id: u64,
}

#[derive(Clone)]
enum NativeAction {
    ToggleAutoReload,
    ReloadAllPlugins,
    OpenPluginsFolder,
    TogglePlugin(String),
    TogglePluginExpanded(String),
    ReloadPlugin(String),
    PluginToggle { plugin_id: String, key: String },
    PluginButton { plugin_id: String, action_id: String },
}

static EXPANDED_PLUGINS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

static ACTIONS: LazyLock<Mutex<HashMap<u64, NativeAction>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static PINNED_RCS: LazyLock<Mutex<HashMap<u64, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

const PINNED_SENTINEL: usize = usize::MAX / 4;

fn register_action(key: &str, action: NativeAction) -> usize {
    let id = fnv1a(key);
    ACTIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, action);

    let mut rcs = PINNED_RCS.lock().unwrap_or_else(|e| e.into_inner());
    *rcs.entry(id).or_insert_with(|| {
        let boxed = Box::new(PinnedRc {
            strong: PINNED_SENTINEL,
            weak: PINNED_SENTINEL,
            action_id: id,
        });
        Box::into_raw(boxed) as usize
    })
}

unsafe extern "C" fn noop_drop(_ptr: *mut c_void) {}

unsafe fn read_action_id(rc_data: *const c_void) -> u64 {
    let first = unsafe { *(rc_data.cast::<u64>()) };
    if first == PINNED_SENTINEL as u64 {
        unsafe { *(rc_data.cast::<u64>().add(2)) }
    } else {
        first
    }
}

unsafe extern "C" fn switch_call(
    rc_data: *const c_void,
    checked: bool,
    _window: *mut c_void,
    _cx: *mut c_void,
) {
    if rc_data.is_null() {
        return;
    }
    let id = unsafe { read_action_id(rc_data) };
    host::runtime().log(
        "fenice",
        LogLevel::Info,
        format!("switch_call id={id:#x} val={checked}"),
    );
    dispatch_action(id, Some(checked));
    crate::macos::request_redraw();
}

unsafe extern "C" fn button_call(
    rc_data: *const c_void,
    _event: *const c_void,
    _window: *mut c_void,
    _cx: *mut c_void,
) {
    if rc_data.is_null() {
        return;
    }
    let id = unsafe { read_action_id(rc_data) };
    host::runtime().log("fenice", LogLevel::Info, format!("button_call id={id:#x}"));
    dispatch_action(id, None);
    crate::macos::request_redraw();
}

#[repr(C)]
struct FnVtable {
    drop_in_place: unsafe extern "C" fn(*mut c_void),
    size: usize,
    align: usize,
    call: *const c_void,
    call_mut: *const c_void,
    call_once: *const c_void,
}

unsafe impl Sync for FnVtable {}

static SWITCH_VTABLE: FnVtable = FnVtable {
    drop_in_place: noop_drop,
    size: 8,
    align: 8,
    call: switch_call as *const c_void,
    call_mut: switch_call as *const c_void,
    call_once: switch_call as *const c_void,
};

static BUTTON_VTABLE: FnVtable = FnVtable {
    drop_in_place: noop_drop,
    size: 8,
    align: 8,
    call: button_call as *const c_void,
    call_mut: button_call as *const c_void,
    call_once: button_call as *const c_void,
};

fn dispatch_action(id: u64, bool_val: Option<bool>) {
    let action = ACTIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned();
    let Some(action) = action else {
        return;
    };
    let rt = host::runtime();
    match action {
        NativeAction::ToggleAutoReload => {
            if let Some(v) = bool_val {
                rt.set_auto_reload(v);
            }
        }
        NativeAction::ReloadAllPlugins => {
            rt.reload_all();
        }
        NativeAction::OpenPluginsFolder => {
            paths::ensure_dirs();
            let _ = Command::new("/usr/bin/open").arg(paths::plugins_dir()).spawn();
        }
        NativeAction::TogglePlugin(plugin_id) => {
            if bool_val.unwrap_or(false) {
                let _ = rt.load_plugin(&plugin_id);
            } else {
                let _ = rt.unload_plugin(&plugin_id, true);
            }
        }
        NativeAction::TogglePluginExpanded(plugin_id) => {
            let mut set = EXPANDED_PLUGINS.lock().unwrap_or_else(|e| e.into_inner());
            if !set.remove(&plugin_id) {
                set.insert(plugin_id);
            }
        }
        NativeAction::ReloadPlugin(plugin_id) => {
            let _ = rt.reload_plugin(&plugin_id);
        }
        NativeAction::PluginToggle { plugin_id, key } => {
            if let Some(v) = bool_val {
                rt.set_plugin_setting(&plugin_id, &key, SettingValue::Bool(v));
            }
        }
        NativeAction::PluginButton {
            plugin_id,
            action_id,
        } => {
            rt.trigger_plugin_action(&plugin_id, &action_id);
        }
    }
}

// MARK: - Native Fenice Settings Page Builder

/// Renders the native GPUI **Fenice** Settings page directly into `sret` (`*mut RawAnyElement`).
pub fn render_fenice_page(sret: *mut RawAnyElement) -> bool {
    let Some(b) = builders() else {
        return false;
    };

    let rt = host::runtime();
    let snapshots = rt.plugin_snapshots();
    let info = rt.host_info();
    let auto_reload = rt.auto_reload();
    let expanded = EXPANDED_PLUGINS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    unsafe {
        let mut root = make_flex_col(b);

        // 1. Fenice Overview (Primary CTA)
        let overview = make_action_row(
            b,
            "fenice-reload-all",
            &format!("Fenice Client Mod v{}", info.fenice_mod_version),
            &format!("{} plugin(s) active", info.loaded_plugins),
            "Reload All",
            true,
            register_action("fenice:reload_all", NativeAction::ReloadAllPlugins),
        );
        root = append_child(b, root, overview);

        // 2. Plugins Folder (Secondary button)
        let folder_row = make_action_row(
            b,
            "fenice-open-folder",
            "Plugins Folder",
            &info.plugins_dir,
            "Open Folder",
            false,
            register_action("fenice:open_folder", NativeAction::OpenPluginsFolder),
        );
        root = append_child(b, root, folder_row);

        // 3. Auto-reload toggle (concise label)
        let auto_row = make_switch_row(
            b,
            "fenice-auto-reload",
            "Auto-reload plugins on file change",
            auto_reload,
            register_action("fenice:auto_reload", NativeAction::ToggleAutoReload),
        );
        root = append_child(b, root, auto_row);

        // 4. Discovered Plugins (separated by crisp 1px native hairlines when style offsets resolved)
        let can_divide = b.div_style_mut != 0
            && b.style.border_bottom.is_some()
            && b.style.height.is_some()
            && b.style.border_color_tag.is_some();
        for plugin in &snapshots {
            if can_divide {
                let sep = make_divider(b);
                root = append_child(b, root, sep);
            }
            let toggle_id = intern_str(&format!("fenice-plugin-{}", plugin.id));
            let label = if plugin.loaded {
                format!("{}  v{}  (gen #{})", plugin.name, plugin.version, plugin.generation)
            } else {
                format!("{}  v{}  (Unloaded)", plugin.name, plugin.version)
            };
            let plugin_switch = make_switch_row(
                b,
                toggle_id,
                &label,
                plugin.loaded,
                register_action(
                    &format!("plugin:toggle:{}", plugin.id),
                    NativeAction::TogglePlugin(plugin.id.clone()),
                ),
            );
            root = append_child(b, root, plugin_switch);

            if plugin.loaded {
                let is_open = expanded.contains(&plugin.id);
                let sub = if let Some(err) = &plugin.error {
                    format!("Error: {err}")
                } else {
                    format!("{} · by {}", plugin.description, plugin.author)
                };
                let cfg_id = intern_str(&format!("fenice-cfg-{}", plugin.id));
                let cfg_row = make_action_row(
                    b,
                    cfg_id,
                    &plugin.name,
                    &sub,
                    if is_open { "Hide Settings" } else { "Settings" },
                    false,
                    register_action(
                        &format!("plugin:expand:{}", plugin.id),
                        NativeAction::TogglePluginExpanded(plugin.id.clone()),
                    ),
                );
                root = append_child(b, root, cfg_row);

                if is_open {
                    let reload_id = intern_str(&format!("fenice-reload-{}", plugin.id));
                    let reload_row = make_action_row(
                        b,
                        reload_id,
                        "Hot-reload",
                        "Reloads this plugin binary without restarting Discord.",
                        "Reload",
                        false,
                        register_action(
                            &format!("plugin:reload:{}", plugin.id),
                            NativeAction::ReloadPlugin(plugin.id.clone()),
                        ),
                    );
                    root = append_child(b, root, reload_row);

                    for def in &plugin.settings {
                        let current = plugin.values.get(&def.key);
                        match &def.kind {
                            SettingKind::Toggle { default } => {
                                let on = match current {
                                    Some(SettingValue::Bool(v)) => *v,
                                    _ => *default,
                                };
                                let sid =
                                    intern_str(&format!("fenice-set-{}-{}", plugin.id, def.key));
                                let srow = make_switch_row(
                                    b,
                                    sid,
                                    &def.label,
                                    on,
                                    register_action(
                                        &format!("setting:toggle:{}:{}", plugin.id, def.key),
                                        NativeAction::PluginToggle {
                                            plugin_id: plugin.id.clone(),
                                            key: def.key.clone(),
                                        },
                                    ),
                                );
                                root = append_child(b, root, srow);
                            }
                            SettingKind::Button { button_label } => {
                                let bid =
                                    intern_str(&format!("fenice-btn-{}-{}", plugin.id, def.key));
                                let brow = make_action_row(
                                    b,
                                    bid,
                                    &def.label,
                                    &def.description,
                                    button_label,
                                    false,
                                    register_action(
                                        &format!("setting:btn:{}:{}", plugin.id, def.key),
                                        NativeAction::PluginButton {
                                            plugin_id: plugin.id.clone(),
                                            action_id: def.key.clone(),
                                        },
                                    ),
                                );
                                root = append_child(b, root, brow);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        sret1(b.div_into_any, sret.cast::<u8>(), root.as_mut_ptr() as usize);
    }

    true
}

unsafe fn make_flex_col(b: &GpuiBuilders) -> RawDiv {
    let mut d0 = RawDiv::zeroed();
    let mut d1 = RawDiv::zeroed();
    let mut d2 = RawDiv::zeroed();
    unsafe {
        sret1(b.div_new, d0.as_mut_ptr(), b.caller_loc);
        sret1(b.div_flex, d1.as_mut_ptr(), d0.as_mut_ptr() as usize);
        sret1(b.div_flex_col, d2.as_mut_ptr(), d1.as_mut_ptr() as usize);
        if b.div_style_mut != 0
            && let Some(gap_off) = b.style.gap
        {
            let style_fn: unsafe extern "C" fn(*mut u8) -> *mut u8 =
                std::mem::transmute(b.div_style_mut);
            let style = style_fn(d2.as_mut_ptr());
            if !style.is_null() {
                let gap = u64::from(6.0f32.to_bits()) << 32;
                style.add(gap_off).cast::<u64>().write_unaligned(gap);
                style.add(gap_off + 8).cast::<u64>().write_unaligned(gap);
            }
        }
    }
    d2
}

unsafe fn make_divider(b: &GpuiBuilders) -> RawDiv {
    let mut d = RawDiv::zeroed();
    unsafe {
        sret1(b.div_new, d.as_mut_ptr(), b.caller_loc);
        let style_fn: unsafe extern "C" fn(*mut u8) -> *mut u8 =
            std::mem::transmute(b.div_style_mut);
        let style = style_fn(d.as_mut_ptr());
        if !style.is_null() {
            let one_px = u64::from(1.0f32.to_bits()) << 32;
            let pad = u64::from(4.0f32.to_bits()) << 32;
            if let Some(bb) = b.style.border_bottom {
                style.add(bb).cast::<u64>().write_unaligned(one_px);
            }
            if let Some(h) = b.style.height {
                style.add(h).cast::<u64>().write_unaligned(one_px);
            }
            if let (Some(pt), Some(pb)) = (b.style.pad_top, b.style.pad_bottom) {
                style.add(pt).cast::<u64>().write_unaligned(pad);
                style.add(pb).cast::<u64>().write_unaligned(pad);
            }
            if let Some(bc) = b.style.border_color_tag {
                style.add(bc).cast::<u32>().write_unaligned(1);
                style
                    .add(bc + 4)
                    .cast::<[f32; 4]>()
                    .write_unaligned([0.62, 0.05, 0.55, 0.22]);
            }
        }
    }
    d
}

unsafe fn append_child(b: &GpuiBuilders, mut parent: RawDiv, mut child: RawDiv) -> RawDiv {
    let mut out = RawDiv::zeroed();
    unsafe {
        sret2(
            b.div_child_div,
            out.as_mut_ptr(),
            parent.as_mut_ptr() as usize,
            child.as_mut_ptr() as usize,
        );
    }
    out
}

unsafe fn make_switch_row(
    b: &GpuiBuilders,
    id: &'static str,
    label: &str,
    checked: bool,
    rc_ptr: usize,
) -> RawDiv {
    let mut s0 = RawSwitch::zeroed();
    let mut s1 = RawSwitch::zeroed();
    let lbl = SharedString::from_interned(label);
    let mut out = RawDiv::zeroed();

    unsafe {
        sret3(
            b.switch_new,
            s0.as_mut_ptr(),
            id.as_ptr() as usize,
            id.len(),
            usize::from(checked),
        );
        sret2(
            b.switch_label,
            s1.as_mut_ptr(),
            s0.as_mut_ptr() as usize,
            (&lbl as *const SharedString) as usize,
        );
        s1.write_usize(b.switch_on_change_off, rc_ptr);
        s1.write_usize(
            b.switch_on_change_off + 8,
            (&SWITCH_VTABLE as *const FnVtable) as usize,
        );
        sret1(b.switch_into_div, out.as_mut_ptr(), s1.as_mut_ptr() as usize);
    }
    out
}

unsafe fn make_action_row(
    b: &GpuiBuilders,
    id: &'static str,
    title: &str,
    description: &str,
    button_label: &str,
    primary: bool,
    rc_ptr: usize,
) -> RawDiv {
    let mut btn = RawButton::zeroed();
    let btn_text = SharedString::from_interned(button_label);
    let title_s = SharedString::from_interned(title);
    let desc_s = SharedString::from_interned(description);
    let mut out = RawDiv::zeroed();

    unsafe {
        sret3(
            b.button_new,
            btn.as_mut_ptr(),
            id.as_ptr() as usize,
            id.len(),
            (&btn_text as *const SharedString) as usize,
        );
        if !primary && b.button_variant_off != 0 {
            // `0` = Primary (Blurple), `1` = Secondary (dark grey).
            *btn.as_mut_ptr().add(b.button_variant_off) = 1;
        }
        btn.write_usize(b.button_on_click_off, rc_ptr);
        btn.write_usize(
            b.button_on_click_off + 8,
            (&BUTTON_VTABLE as *const FnVtable) as usize,
        );
        sret3(
            b.action_row,
            out.as_mut_ptr(),
            (&title_s as *const SharedString) as usize,
            (&desc_s as *const SharedString) as usize,
            btn.as_mut_ptr() as usize,
        );
    }
    out
}
