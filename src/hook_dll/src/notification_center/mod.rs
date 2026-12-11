//! Notification center component, running inside Windows 10's notification host
//! (`ShellExperienceHost.exe`) and `explorer.exe`.
//!
//! Seelen UI loads this DLL into the host with a `WH_CALLWNDPROC` hook on the threads of the
//! host's windows, and sends each window the attach message (see `slu_ipc::notification_center`).
//! From then on the component runs on the window's own UI thread:
//!
//! - `iat_hook`: patches `SetWindowPos` (including delay-load IATs) inside the host's UI
//!   DLLs so `SWP_NOSENDCHANGING` calls go through `window` before Win32 applies full-height
//!   bounds, and patches ordinal `#141` (`DwmpTransitionWindowWithRects`) in `explorer.exe`'s
//!   `twinui.pcshell.dll`.
//! - `explorer_transition`: rewrites Action Center's `DwmpTransitionWindowWithRects` rectangles in
//!   `explorer.exe` so DWM's slide-in storyboard animates as a card from the screen edge instead
//!   of shrinking from full monitor height.
//! - `window`: sizes the notification center's window to a card under the top bar and moves the
//!   banners there too, via `SetWindowPos` and `WM_WINDOWPOSCHANGING` before the shell's size is
//!   applied, so the window never shows at full height or shrinks after popping out.
//! - `style`: restyles the center's and banners' XAML as frosted cards.
//! - `cards`: one card per notification, with its app's icon and name on top.
//!
//! The DLL pins itself in each host process: Windows unloads hook DLLs when the hook goes away
//! (Seelen exits or crashes), which would leave window subclasses pointing to unloaded code. Pinned,
//! the host keeps working safely until restart. A newer copy (another build of Seelen) takes over
//! each window from the older one cleanly.

mod cards;
mod explorer_transition;
mod iat_hook;
mod icons;
mod style;
mod window;

#[allow(
    non_snake_case,
    non_upper_case_globals,
    non_camel_case_types,
    dead_code,
    unused_imports,
    clippy::all
)]
mod xaml {
    include!(concat!(env!("OUT_DIR"), "/xaml.rs"));
}

use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use slu_ipc::notification_center::{
    ATTACH_ACK, ATTACH_MESSAGE, DETACH_MESSAGE, TARGET_MONITOR_FILE, parse_target_monitor,
};
use windows::{
    Foundation::EventHandler,
    Win32::{
        Foundation::{HANDLE, HMODULE, HWND, LPARAM, LRESULT, WPARAM},
        System::{
            LibraryLoader::{
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN,
                GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
                GetModuleHandleExW,
            },
            SystemInformation::GetTickCount64,
        },
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                CWPSTRUCT, CallNextHookEx, GetPropW, IsWindow, KillTimer, RegisterWindowMessageW,
                RemovePropW, SET_WINDOW_POS_FLAGS, SWP_HIDEWINDOW, SetPropW, SetTimer, WINDOWPOS,
                WM_ACTIVATE, WM_NCDESTROY, WM_SHOWWINDOW, WM_TIMER, WM_WINDOWPOSCHANGED,
                WM_WINDOWPOSCHANGING,
            },
        },
    },
    core::{BOOL, HSTRING, IInspectable, PCWSTR, Ref, w},
};

use self::xaml::{FrameworkElement, UIElement, Window};

const SUBCLASS_ID: usize = 0x5EE1_0C01;
/// Re-checks the XAML regularly, which also covers list containers recycled for other
/// notifications without a layout pass.
const TICK_TIMER_ID: usize = 0x5EE1_0C01;
const TICK_INTERVAL_MS: u32 = 500;
/// One-shot pass shortly after a layout pass that came too soon after the previous one.
const SOON_TIMER_ID: usize = 0x5EE1_0C02;
const SOON_DELAY_MS: u32 = 40;
/// Layout passes come in bursts while the center animates or scrolls; the XAML is walked at most
/// this often from them.
const MIN_PASS_INTERVAL: Duration = Duration::from_millis(40);
/// Window property holding the detach function of the copy of this DLL attached to the window.
const OWNER_PROP: PCWSTR = w!("SeelenUI.NotificationCenter.Owner");

static ATTACHED_COUNT: AtomicUsize = AtomicUsize::new(0);
static IAT_HOOK_READY: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// The window of this thread that drives the XAML passes (timers and layout handler), the
    /// first one attached. Other windows of the thread only get the window subclass.
    static DRIVER: RefCell<Option<Driver>> = const { RefCell::new(None) };
    static LAST_PASS: Cell<Option<Instant>> = const { Cell::new(None) };
    /// Windows attached on this thread by this copy of the DLL.
    static ATTACHED: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
    /// Windows explicitly detached on this thread so auto-attach does not re-attach them.
    static DETACHED: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
}

struct Driver {
    hwnd: HWND,
    /// Root element with the `LayoutUpdated` handler, once the XAML content exists.
    layout_root: Option<(FrameworkElement, i64)>,
}

/// Hook procedure installed by Seelen UI on the notification host's UI threads.
///
/// # Safety
/// Called by Windows as a `WH_CALLWNDPROC` hook procedure.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn NotificationCenterCallWndProc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 {
        // SAFETY: for WH_CALLWNDPROC, lParam points to a CWPSTRUCT when code >= 0.
        if let Some(msg) = unsafe { (lparam.0 as *const CWPSTRUCT).as_ref() } {
            if msg.message != detach_message() && !IAT_HOOK_READY.load(Ordering::Acquire) {
                guard(|| {
                    pin_this_module();
                    iat_hook::install(set_window_pos_hook);
                    IAT_HOOK_READY.store(true, Ordering::Release);
                });
            }
            if msg.message == attach_message() {
                let (hwnd, generation) = (msg.hwnd, msg.wParam.0);
                guard(|| {
                    DETACHED.with_borrow_mut(|d| {
                        d.remove(&(hwnd.0 as isize));
                    });
                    attach(hwnd, generation, true);
                });
            } else if msg.message == detach_message() {
                let hwnd = msg.hwnd;
                guard(|| {
                    DETACHED.with_borrow_mut(|d| {
                        d.insert(hwnd.0 as isize);
                    });
                    detach(hwnd);
                });
            } else if matches!(
                msg.message,
                WM_SHOWWINDOW | WM_ACTIVATE | WM_WINDOWPOSCHANGED
            ) {
                let hwnd = msg.hwnd;
                guard(|| {
                    if auto_attach_needed(hwnd) && window::is_core_window(hwnd) {
                        attach(hwnd, 0, true);
                    }
                });
            } else if msg.message == WM_WINDOWPOSCHANGING {
                let hwnd = msg.hwnd;
                guard(|| {
                    if auto_attach_needed(hwnd) && window::is_core_window(hwnd) {
                        // Do not call SetWindowPos inside WH_CALLWNDPROC before subclass_proc
                        // adjusts the in-flight WINDOWPOS itself.
                        attach(hwnd, 0, false);
                    }
                });
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn auto_attach_needed(hwnd: HWND) -> bool {
    let key = hwnd.0 as isize;
    let attached = ATTACHED.with_borrow(|a| a.contains(&key));
    let detached = DETACHED.with_borrow(|d| d.contains(&key));
    !attached && !detached
}

fn attach_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(&HSTRING::from(ATTACH_MESSAGE)) })
}

fn detach_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(&HSTRING::from(DETACH_MESSAGE)) })
}

/// Runs `f`, never letting a panic unwind into the host (it would abort the host).
fn guard<F: FnOnce()>(f: F) {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(f));
}

/// Attaches the component to `hwnd`. Runs inside a message sent by Seelen from another process,
/// where Windows refuses outgoing COM calls, so the XAML work waits for the timers.
fn attach(hwnd: HWND, icons_generation: usize, apply_now: bool) {
    if !window::is_core_window(hwnd) {
        return;
    }
    pin_this_module();
    iat_hook::install(set_window_pos_hook);
    IAT_HOOK_READY.store(true, Ordering::Release);
    let key = hwnd.0 as isize;
    let already_attached = ATTACHED.with_borrow(|a| a.contains(&key));
    if !already_attached {
        take_over(hwnd);
        if ATTACHED.with_borrow_mut(|a| a.insert(key)) {
            ATTACHED_COUNT.fetch_add(1, Ordering::AcqRel);
        }
        unsafe {
            let _ = SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0);
            let _ = SetPropW(hwnd, OWNER_PROP, Some(HANDLE(detach_entry as *mut _)));
        }
    }
    if apply_now {
        window::on_attach(hwnd);
    }
    icons::request(icons_generation);

    DRIVER.with_borrow_mut(|driver| {
        let alive = driver
            .as_ref()
            .is_some_and(|d| unsafe { IsWindow(Some(d.hwnd)) }.as_bool());
        if !alive {
            *driver = Some(Driver {
                hwnd,
                layout_root: None,
            });
            unsafe { SetTimer(Some(hwnd), TICK_TIMER_ID, TICK_INTERVAL_MS, None) };
        }
    });
}

/// Detaches the component from `hwnd`. The XAML keeps its current look until the host restarts.
fn detach(hwnd: HWND) {
    let removed = ATTACHED.with_borrow_mut(|a| a.remove(&(hwnd.0 as isize)));
    let mut driver_to_release = None;
    DRIVER.with_borrow_mut(|driver| {
        if driver.as_ref().is_some_and(|d| d.hwnd == hwnd) {
            driver_to_release = driver.take();
        }
    });
    if let Some(driver) = driver_to_release {
        unsafe {
            let _ = KillTimer(Some(hwnd), TICK_TIMER_ID);
            let _ = KillTimer(Some(hwnd), SOON_TIMER_ID);
        }
        if let Some((root, token)) = driver.layout_root {
            let _ = root.RemoveLayoutUpdated(token);
        }
    }
    window::on_detach(hwnd);
    unsafe {
        let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID);
        let _ = RemovePropW(hwnd, OWNER_PROP);
    }
    if removed && ATTACHED_COUNT.fetch_sub(1, Ordering::AcqRel) == 1 {
        IAT_HOOK_READY.store(false, Ordering::Release);
        iat_hook::uninstall(set_window_pos_hook);
    }
}

unsafe extern "system" fn set_window_pos_hook(
    hwnd: HWND,
    after: HWND,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: SET_WINDOW_POS_FLAGS,
) -> BOOL {
    match std::panic::catch_unwind(AssertUnwindSafe(|| {
        window::on_set_window_pos(hwnd, after, x, y, cx, cy, flags)
    })) {
        Ok(ok) => ok,
        Err(_) => unsafe { iat_hook::call_real_set_window_pos(hwnd, after, x, y, cx, cy, flags) },
    }
}

/// Detach entry point stored in `OWNER_PROP`, called by newer copies of this DLL.
extern "system" fn detach_entry(hwnd: HWND) {
    guard(|| detach(hwnd));
}

/// Detaches an older copy of this DLL (from another Seelen build) attached to `hwnd`.
fn take_over(hwnd: HWND) {
    let owner = unsafe { GetPropW(hwnd, OWNER_PROP) };
    let ours = detach_entry as *mut core::ffi::c_void;
    if !owner.is_invalid() && owner.0 != ours {
        // SAFETY: the property is only ever set by a copy of this DLL to its `detach_entry`, and
        // copies pin themselves, so the function is still loaded.
        let theirs: extern "system" fn(HWND) = unsafe { std::mem::transmute(owner.0) };
        theirs(hwnd);
    }
}

/// Keeps this DLL loaded in the host for the rest of the host's life (see the module docs).
pub(super) fn pin_this_module() {
    static PINNED: OnceLock<()> = OnceLock::new();
    PINNED.get_or_init(|| unsafe {
        let mut module = HMODULE::default();
        let _ = GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            PCWSTR(pin_this_module as *const u16),
            &mut module,
        );
    });
}

/// Directory containing this staged `sluhk-*.dll` (`ShellExperienceHost\LocalState\seelen-ui`),
/// directly readable without COM in both `ShellExperienceHost.exe` and `explorer.exe`.
pub(super) fn module_dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| unsafe {
        let mut module = HMODULE::default();
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(module_dir as *const u16),
            &mut module,
        )
        .ok()?;
        let mut buf = vec![0u16; 512];
        loop {
            let len = GetModuleFileNameW(Some(module), &mut buf) as usize;
            if len == 0 {
                return None;
            }
            if len < buf.len() {
                let path = PathBuf::from(String::from_utf16_lossy(&buf[..len]));
                return path.parent().map(Path::to_path_buf);
            }
            buf.resize(buf.len() * 2, 0);
        }
    })
    .as_deref()
}

/// Reads the monitor point Seelen requested for an incoming Action Center open, if fresh.
pub(super) fn fresh_target_monitor_point() -> Option<(i32, i32)> {
    let path = module_dir()?.join(TARGET_MONITOR_FILE);
    let text = std::fs::read_to_string(path).ok()?;
    let now_tick = unsafe { GetTickCount64() };
    parse_target_monitor(&text, now_tick)
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        m if m == attach_message() => {
            return LRESULT(ATTACH_ACK as isize);
        }
        WM_WINDOWPOSCHANGING => {
            // Rewrite before CoreWindow's own handler runs, and clamp again afterwards so any
            // adjustment made by DefSubclassProc stays within the card bounds.
            // SAFETY: lParam of WM_WINDOWPOSCHANGING points to the WINDOWPOS being applied.
            if let Some(pos) = unsafe { (lparam.0 as *mut WINDOWPOS).as_mut() } {
                guard(|| window::on_pos_changing(hwnd, pos));
            }
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            if let Some(pos) = unsafe { (lparam.0 as *mut WINDOWPOS).as_mut() } {
                guard(|| window::on_pos_changing(hwnd, pos));
            }
            return result;
        }
        WM_WINDOWPOSCHANGED => {
            // SAFETY: lParam of WM_WINDOWPOSCHANGED points to the applied WINDOWPOS.
            let hiding = unsafe { (lparam.0 as *const WINDOWPOS).as_ref() }
                .is_some_and(|pos| pos.flags.contains(SWP_HIDEWINDOW));
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            if hiding {
                guard(|| window::on_hide(hwnd));
            } else {
                guard(|| window::on_pos_changed(hwnd));
            }
            return result;
        }
        WM_SHOWWINDOW => {
            if wparam.0 != 0 {
                guard(|| window::on_show(hwnd));
            } else {
                guard(|| window::on_hide(hwnd));
            }
        }
        WM_TIMER if wparam.0 == TICK_TIMER_ID => {
            guard(|| pass(hwnd));
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == SOON_TIMER_ID => {
            unsafe {
                let _ = KillTimer(Some(hwnd), SOON_TIMER_ID);
            }
            guard(|| pass(hwnd));
            return LRESULT(0);
        }
        WM_NCDESTROY => {
            guard(|| {
                DETACHED.with_borrow_mut(|d| {
                    d.remove(&(hwnd.0 as isize));
                });
                detach(hwnd);
            });
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// One pass over this thread's XAML: restyles it and updates the notification cards.
fn pass(driver_hwnd: HWND) {
    window::ensure_known_banners();
    LAST_PASS.set(Some(Instant::now()));
    let Ok(content) = Window::Current().and_then(|w| w.Content()) else {
        return;
    };
    watch_layout(driver_hwnd, &content);
    let mut walker = cards::CardsPass::default();
    style::walk(&content, &mut |element, chain| {
        style::apply(element, chain);
        walker.visit(element, chain);
    });
}

/// Walks the XAML again after each layout pass, so new cards and banners are styled before the
/// frame that shows them is drawn, instead of up to a tick later.
fn watch_layout(driver_hwnd: HWND, content: &UIElement) {
    let needs_handler = DRIVER.with_borrow(|driver| {
        driver
            .as_ref()
            .is_some_and(|d| d.hwnd == driver_hwnd && d.layout_root.is_none())
    });
    if !needs_handler {
        return;
    }
    let Ok(root) = windows::core::Interface::cast::<FrameworkElement>(content) else {
        return;
    };
    // Handlers must be `Send`: carry the window handle as a plain number.
    let driver_address = driver_hwnd.0 as isize;
    let handler =
        EventHandler::<IInspectable>::new(move |_: Ref<IInspectable>, _: Ref<IInspectable>| {
            guard(|| on_layout_updated(HWND(driver_address as *mut _)));
            Ok(())
        });
    if let Ok(token) = root.LayoutUpdated(&handler) {
        DRIVER.with_borrow_mut(|driver| {
            if let Some(d) = driver.as_mut().filter(|d| d.hwnd == driver_hwnd) {
                d.layout_root = Some((root, token));
            }
        });
    }
}

fn on_layout_updated(driver_hwnd: HWND) {
    let recent = LAST_PASS
        .get()
        .is_some_and(|last| last.elapsed() < MIN_PASS_INTERVAL);
    if recent {
        // A pass changes the layout itself: don't loop on it, look again shortly instead.
        unsafe { SetTimer(Some(driver_hwnd), SOON_TIMER_ID, SOON_DELAY_MS, None) };
        return;
    }
    pass(driver_hwnd);
}
