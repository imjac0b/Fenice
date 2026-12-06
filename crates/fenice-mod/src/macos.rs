//! Minimal macOS AppKit bridge for plugin window commands (title, always-on-top, opacity),
//! window focus events, and menu bar shortcuts (`Reload All Plugins`, `Open Plugins Folder`).
//!
//! Discord Settings itself is rendered natively in GPUI by `native_settings` — no AppKit overlay.

#![allow(non_snake_case, non_upper_case_globals)]

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_double, c_void};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use fenice_plugin_api::PluginEvent;

use crate::host::{self, WindowCommand};
use crate::paths;

type Id = *mut c_void;
type Sel = *mut c_void;
type Class = *mut c_void;
type NSUInteger = usize;
type NSInteger = isize;
type CGFloat = c_double;

const NIL: Id = std::ptr::null_mut();

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSPoint {
    x: CGFloat,
    y: CGFloat,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSSize {
    width: CGFloat,
    height: CGFloat,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSRect {
    origin: NSPoint,
    size: NSSize,
}

impl NSRect {
    const fn new(x: CGFloat, y: CGFloat, width: CGFloat, height: CGFloat) -> Self {
        Self {
            origin: NSPoint { x, y },
            size: NSSize { width, height },
        }
    }
}

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Class;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra_bytes: usize) -> Class;
    fn class_addMethod(cls: Class, name: Sel, imp: *const c_void, types: *const c_char) -> bool;
    fn objc_registerClassPair(cls: Class);
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "System")]
unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
}

fn cls(name: &CStr) -> Class {
    unsafe { objc_getClass(name.as_ptr()) }
}

fn sel(name: &CStr) -> Sel {
    unsafe { sel_registerName(name.as_ptr()) }
}

unsafe fn msg0<R>(obj: Id, s: Sel) -> R {
    let f: unsafe extern "C" fn(Id, Sel) -> R = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s) }
}

unsafe fn msg1<A, R>(obj: Id, s: Sel, a: A) -> R {
    let f: unsafe extern "C" fn(Id, Sel, A) -> R =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a) }
}

unsafe fn msg2<A, B, R>(obj: Id, s: Sel, a: A, b: B) -> R {
    let f: unsafe extern "C" fn(Id, Sel, A, B) -> R =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a, b) }
}

unsafe fn msg3<A, B, C, R>(obj: Id, s: Sel, a: A, b: B, c: C) -> R {
    let f: unsafe extern "C" fn(Id, Sel, A, B, C) -> R =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a, b, c) }
}

unsafe fn msg4<A, B, C, D, R>(obj: Id, s: Sel, a: A, b: B, c: C, d: D) -> R {
    let f: unsafe extern "C" fn(Id, Sel, A, B, C, D) -> R =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a, b, c, d) }
}

unsafe fn msg5<A, B, C, D, E, R>(obj: Id, s: Sel, a: A, b: B, c: C, d: D, e: E) -> R {
    let f: unsafe extern "C" fn(Id, Sel, A, B, C, D, E) -> R =
        unsafe { std::mem::transmute(objc_msgSend as *const ()) };
    unsafe { f(obj, s, a, b, c, d, e) }
}

unsafe fn ns_string(text: &str) -> Id {
    let cstr = CString::new(text.replace('\0', "")).unwrap_or_default();
    unsafe { msg1::<*const c_char, Id>(cls(c"NSString"), sel(c"stringWithUTF8String:"), cstr.as_ptr()) }
}

unsafe fn from_ns_string(obj: Id) -> Option<String> {
    if obj.is_null() {
        return None;
    }
    let ptr: *const c_char = unsafe { msg0(obj, sel(c"UTF8String")) };
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
}

struct BridgeState {
    target: Id,
    menu_installed: bool,
    window: Id,
    original_title: Option<String>,
    last_focused: Option<bool>,
    toast_view: Id,
    toast_ticks_left: u32,
}

impl Default for BridgeState {
    fn default() -> Self {
        Self {
            target: NIL,
            menu_installed: false,
            window: NIL,
            original_title: None,
            last_focused: None,
            toast_view: NIL,
            toast_ticks_left: 0,
        }
    }
}

thread_local! {
    static BRIDGE: RefCell<BridgeState> = RefCell::new(BridgeState::default());
}

static STARTED: AtomicBool = AtomicBool::new(false);
static NEEDS_REDRAW: AtomicBool = AtomicBool::new(false);

pub fn request_redraw() {
    NEEDS_REDRAW.store(true, Ordering::Release);
}

pub fn start_ui() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(900));
        unsafe {
            dispatch_async_f(
                std::ptr::addr_of!(_dispatch_main_q),
                std::ptr::null_mut(),
                main_thread_init,
            );
        }
    });
}

extern "C" fn main_thread_init(_ctx: *mut c_void) {
    unsafe {
        if cls(c"FeniceBridgeTarget").is_null() {
            let target_cls =
                objc_allocateClassPair(cls(c"NSObject"), c"FeniceBridgeTarget".as_ptr(), 0);
            if !target_cls.is_null() {
                class_addMethod(
                    target_cls,
                    sel(c"onTick:"),
                    on_tick as *const c_void,
                    c"v@:@".as_ptr(),
                );
                class_addMethod(
                    target_cls,
                    sel(c"onMenuReloadAll:"),
                    on_menu_reload_all as *const c_void,
                    c"v@:@".as_ptr(),
                );
                class_addMethod(
                    target_cls,
                    sel(c"onMenuOpenFolder:"),
                    on_menu_open_folder as *const c_void,
                    c"v@:@".as_ptr(),
                );
                objc_registerClassPair(target_cls);
            }
        }

        let target: Id = msg0(msg0(cls(c"FeniceBridgeTarget"), sel(c"alloc")), sel(c"init"));
        BRIDGE.with(|b| b.borrow_mut().target = target);

        let _timer: Id = msg5::<CGFloat, Id, Sel, Id, bool, Id>(
            cls(c"NSTimer"),
            sel(c"scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:"),
            0.25,
            target,
            sel(c"onTick:"),
            NIL,
            true,
        );
    }
}

extern "C" fn on_menu_reload_all(_self: Id, _cmd: Sel, _sender: Id) {
    host::runtime().reload_all();
}

extern "C" fn on_menu_open_folder(_self: Id, _cmd: Sel, _sender: Id) {
    paths::ensure_dirs();
    let _ = Command::new("/usr/bin/open").arg(paths::plugins_dir()).spawn();
}

extern "C" fn on_tick(_self: Id, _cmd: Sel, _timer: Id) {
    BRIDGE.with(|cell| {
        let mut st = cell.borrow_mut();
        unsafe {
            let app: Id = msg0(cls(c"NSApplication"), sel(c"sharedApplication"));
            if app.is_null() {
                return;
            }
            if !st.menu_installed {
                install_fenice_menu(app, st.target);
                st.menu_installed = true;
            }
            let win = find_phoenix_window(app);
            if win.is_null() {
                return;
            }
            if st.window != win {
                st.window = win;
                let title_obj: Id = msg0(win, sel(c"title"));
                st.original_title = from_ns_string(title_obj);
            }

            let focused: bool = msg0(win, sel(c"isKeyWindow"));
            if st.last_focused != Some(focused) {
                st.last_focused = Some(focused);
                host::runtime().broadcast_event(&PluginEvent::WindowFocusChanged { focused });
            }

            for cmd in host::runtime().drain_window_commands() {
                match cmd {
                    WindowCommand::SetTitle(Some(title)) => {
                        msg1::<Id, ()>(win, sel(c"setTitle:"), ns_string(&title));
                    }
                    WindowCommand::SetTitle(None) => {
                        let title = st.original_title.as_deref().unwrap_or("Discord");
                        msg1::<Id, ()>(win, sel(c"setTitle:"), ns_string(title));
                    }
                    WindowCommand::SetAlwaysOnTop(enabled) => {
                        let level: NSInteger = if enabled { 3 } else { 0 };
                        msg1::<NSInteger, ()>(win, sel(c"setLevel:"), level);
                    }
                    WindowCommand::SetOpacity(opacity) => {
                        msg1::<CGFloat, ()>(win, sel(c"setAlphaValue:"), opacity.clamp(0.25, 1.0));
                    }
                }
            }

            if NEEDS_REDRAW.swap(false, Ordering::AcqRel) {
                let cv: Id = msg0(win, sel(c"contentView"));
                if !cv.is_null() {
                    msg1::<bool, ()>(cv, sel(c"setNeedsDisplay:"), true);
                }
            }

            update_toast(&mut st, win);
        }
    });
}

unsafe fn ns_color_hex(hex: u32, alpha: f64) -> Id {
    let r = ((hex >> 16) & 0xFF) as f64 / 255.0;
    let g = ((hex >> 8) & 0xFF) as f64 / 255.0;
    let b = (hex & 0xFF) as f64 / 255.0;
    unsafe {
        msg4::<CGFloat, CGFloat, CGFloat, CGFloat, Id>(
            cls(c"NSColor"),
            sel(c"colorWithSRGBRed:green:blue:alpha:"),
            r,
            g,
            b,
            alpha,
        )
    }
}

unsafe fn make_toast_label(text: &str, rect: NSRect, size: f64, weight: f64, hex: u32) -> Id {
    unsafe {
        let lbl: Id = msg1(msg0(cls(c"NSTextField"), sel(c"alloc")), sel(c"initWithFrame:"), rect);
        msg1::<Id, ()>(lbl, sel(c"setStringValue:"), ns_string(text));
        msg1::<bool, ()>(lbl, sel(c"setEditable:"), false);
        msg1::<bool, ()>(lbl, sel(c"setBezeled:"), false);
        msg1::<bool, ()>(lbl, sel(c"setDrawsBackground:"), false);
        msg1::<bool, ()>(lbl, sel(c"setSelectable:"), false);
        let font: Id = msg2(cls(c"NSFont"), sel(c"systemFontOfSize:weight:"), size, weight);
        msg1::<Id, ()>(lbl, sel(c"setFont:"), font);
        msg1::<Id, ()>(lbl, sel(c"setTextColor:"), ns_color_hex(hex, 1.0));
        lbl
    }
}

unsafe fn update_toast(st: &mut BridgeState, win: Id) {
    if st.toast_ticks_left > 0 {
        st.toast_ticks_left -= 1;
        if st.toast_ticks_left == 0 && !st.toast_view.is_null() {
            unsafe { msg1::<bool, ()>(st.toast_view, sel(c"setHidden:"), true) };
        }
        return;
    }

    let Some(toast) = host::runtime().pop_toast() else {
        return;
    };
    let content_view: Id = unsafe { msg0(win, sel(c"contentView")) };
    if content_view.is_null() {
        return;
    }

    unsafe {
        let bounds: NSRect = msg0(content_view, sel(c"bounds"));
        let rect = NSRect::new(bounds.size.width - 332.0, 24.0, 308.0, 62.0);
        if st.toast_view.is_null() {
            let v: Id = msg1(msg0(cls(c"NSView"), sel(c"alloc")), sel(c"initWithFrame:"), rect);
            msg1::<bool, ()>(v, sel(c"setWantsLayer:"), true);
            let layer: Id = msg0(v, sel(c"layer"));
            if !layer.is_null() {
                let bg: Id = msg0(ns_color_hex(0x18181B, 0.96), sel(c"CGColor"));
                let border: Id = msg0(ns_color_hex(0x3F3F46, 1.0), sel(c"CGColor"));
                msg1::<Id, ()>(layer, sel(c"setBackgroundColor:"), bg);
                msg1::<Id, ()>(layer, sel(c"setBorderColor:"), border);
                msg1::<CGFloat, ()>(layer, sel(c"setBorderWidth:"), 1.0);
                msg1::<CGFloat, ()>(layer, sel(c"setCornerRadius:"), 10.0);
                msg1::<bool, ()>(layer, sel(c"setMasksToBounds:"), true);
            }
            msg1::<Id, ()>(content_view, sel(c"addSubview:"), v);
            st.toast_view = v;
        } else {
            msg1::<NSRect, ()>(st.toast_view, sel(c"setFrame:"), rect);
            msg1::<bool, ()>(st.toast_view, sel(c"setHidden:"), false);
        }

        // Clear previous labels
        let subviews: Id = msg0(st.toast_view, sel(c"subviews"));
        if !subviews.is_null() {
            let copy: Id = msg0(subviews, sel(c"copy"));
            let count: NSUInteger = msg0(copy, sel(c"count"));
            for i in 0..count {
                let child: Id = msg1(copy, sel(c"objectAtIndex:"), i);
                msg0::<()>(child, sel(c"removeFromSuperview"));
            }
        }

        // Standard NSView origin is bottom-left: title on top (y=34), body below (y=12).
        let t = make_toast_label(&toast.title, NSRect::new(14.0, 34.0, 280.0, 18.0), 12.0, 0.4, 0xF2F3F5);
        let b = make_toast_label(&toast.body, NSRect::new(14.0, 12.0, 280.0, 18.0), 12.0, 0.0, 0xA1A1AA);
        msg1::<Id, ()>(st.toast_view, sel(c"addSubview:"), t);
        msg1::<Id, ()>(st.toast_view, sel(c"addSubview:"), b);
        st.toast_ticks_left = 14; // ~3.5s at 250ms tick
    }
}

unsafe fn find_phoenix_window(app: Id) -> Id {
    let windows: Id = unsafe { msg0(app, sel(c"windows")) };
    if windows.is_null() {
        return NIL;
    }
    let count: NSUInteger = unsafe { msg0(windows, sel(c"count")) };
    let mut fallback = NIL;
    for i in 0..count {
        let win: Id = unsafe { msg1(windows, sel(c"objectAtIndex:"), i) };
        if win.is_null() {
            continue;
        }
        let visible: bool = unsafe { msg0(win, sel(c"isVisible")) };
        if !visible {
            continue;
        }
        let is_main: bool = unsafe { msg0(win, sel(c"isMainWindow")) };
        if is_main {
            return win;
        }
        if fallback.is_null() {
            fallback = win;
        }
    }
    fallback
}

unsafe fn install_fenice_menu(app: Id, target: Id) {
    unsafe {
        let main_menu: Id = msg0(app, sel(c"mainMenu"));
        if main_menu.is_null() {
            return;
        }
        let top_item: Id = msg3::<Id, Sel, Id, Id>(
            msg0(cls(c"NSMenuItem"), sel(c"alloc")),
            sel(c"initWithTitle:action:keyEquivalent:"),
            ns_string("Fenice"),
            std::ptr::null_mut(),
            ns_string(""),
        );
        let submenu: Id = msg1::<Id, Id>(
            msg0(cls(c"NSMenu"), sel(c"alloc")),
            sel(c"initWithTitle:"),
            ns_string("Fenice"),
        );

        let reload_item: Id = msg3::<Id, Sel, Id, Id>(
            msg0(cls(c"NSMenuItem"), sel(c"alloc")),
            sel(c"initWithTitle:action:keyEquivalent:"),
            ns_string("Reload All Plugins"),
            sel(c"onMenuReloadAll:"),
            ns_string("r"),
        );
        msg1::<Id, ()>(reload_item, sel(c"setTarget:"), target);
        msg1::<NSUInteger, ()>(reload_item, sel(c"setKeyEquivalentModifierMask:"), (1 << 20) | (1 << 17));
        msg1::<Id, ()>(submenu, sel(c"addItem:"), reload_item);

        let folder_item: Id = msg3::<Id, Sel, Id, Id>(
            msg0(cls(c"NSMenuItem"), sel(c"alloc")),
            sel(c"initWithTitle:action:keyEquivalent:"),
            ns_string("Open Plugins Folder"),
            sel(c"onMenuOpenFolder:"),
            ns_string(""),
        );
        msg1::<Id, ()>(folder_item, sel(c"setTarget:"), target);
        msg1::<Id, ()>(submenu, sel(c"addItem:"), folder_item);

        msg1::<Id, ()>(top_item, sel(c"setSubmenu:"), submenu);
        msg1::<Id, ()>(main_menu, sel(c"addItem:"), top_item);
    }
}
