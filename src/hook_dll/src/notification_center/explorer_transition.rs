//! Explorer-side DWM transition hook for Windows 10's Action Center.
//!
//! `ShellExperienceHost.exe`'s own `SetWindowPos` hook keeps the Action Center `CoreWindow` sized
//! to the card (`396 × 560`), but `explorer.exe`'s `twinui.pcshell.dll` (`CActionCenterExperienceManager`)
//! still submits the open animation via `DwmpTransitionWindowWithRects` (`dwmapi` ordinal `#141`)
//! using full-height monitor coordinates, causing DWM's `CSlideInCharm` storyboard to shrink the
//! window from full height down to the card. Patching that delay-load IAT slot in
//! `twinui.pcshell.dll` rewrites those rects to a pure card-sized slide-in from the screen edge,
//! with fail-open owner tracking so `explorer.exe` stops rewriting automatically if Seelen exits.

use std::{
    ffi::c_void,
    panic::AssertUnwindSafe,
    sync::{
        LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
};

use slu_ipc::notification_center::{ATTACH_ACK, EXPLORER_ATTACH_MESSAGE, EXPLORER_DETACH_MESSAGE};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_TIMEOUT, WPARAM},
        System::{
            LibraryLoader::{GetProcAddress, LoadLibraryW},
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
            },
        },
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                CWPSTRUCT, CallNextHookEx, GetClassNameW, GetWindowThreadProcessId,
                RegisterWindowMessageW, SendMessageW, WM_NCDESTROY,
            },
        },
    },
    core::{HSTRING, PCSTR, PCWSTR, PWSTR, w},
};

use super::{
    iat_hook, pin_this_module,
    window::{self, Screen},
};

const SUBCLASS_ID: usize = 0x5EE1_0C03;
const TRAY_CLASS: &str = "Shell_TrayWnd";
const HOST_EXE_SUFFIX: &str = "\\shellexperiencehost.exe";
const TARGET_MODULE: PCWSTR = w!("twinui.pcshell.dll");
const DWMAPI_DLL: PCWSTR = w!("dwmapi.dll");
const DWMAPI_IMPORT_SUBSTR: &[u8] = b"dwmapi";
const DWMP_TRANSITION_WINDOW_WITH_RECTS_ORDINAL: u16 = 141;
const TARGET_ID_MASK: u32 = 0x0FFF;
const ACTION_CENTER_TARGET_ID: u32 = 0x002A;

type DwmpTransitionWindowWithRectsFn = unsafe extern "system" fn(
    HWND,
    u32,
    *const RECT,
    *const RECT,
    *const RECT,
    *const RECT,
    *const RECT,
) -> i32;

static OWNER: LazyLock<Mutex<Option<ProcessHandle>>> = LazyLock::new(|| Mutex::new(None));
static ATTACHED_TRAY: AtomicIsize = AtomicIsize::new(0);
static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq)]
struct TransitionRects {
    start: RECT,
    dest: RECT,
}

struct ProcessHandle(isize);

// SAFETY: Win32 process handles are process-wide kernel handles valid across threads.
unsafe impl Send for ProcessHandle {}

impl ProcessHandle {
    fn open(
        pid: u32,
        access: windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS,
    ) -> Option<Self> {
        if pid == 0 {
            return None;
        }
        unsafe { OpenProcess(access, false, pid) }
            .ok()
            .map(|handle| Self(handle.0 as isize))
    }

    fn raw(&self) -> HANDLE {
        HANDLE(self.0 as *mut c_void)
    }

    fn is_running(&self) -> bool {
        unsafe { WaitForSingleObject(self.raw(), 0) == WAIT_TIMEOUT }
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.raw());
        }
    }
}

/// Hook procedure installed by Seelen UI on `explorer.exe`'s tray window thread.
///
/// # Safety
/// Called by Windows as a `WH_CALLWNDPROC` hook procedure.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn NotificationCenterExplorerCallWndProc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0
        && let Some(msg) = unsafe { (lparam.0 as *const CWPSTRUCT).as_ref() }
        && msg.message == explorer_attach_message()
    {
        let (hwnd, owner_pid) = (msg.hwnd, msg.wParam.0);
        guard(|| attach(hwnd, owner_pid));
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn attach(hwnd: HWND, owner_pid: usize) {
    if !is_tray_window(hwnd) {
        return;
    }
    let Ok(pid) = u32::try_from(owner_pid) else {
        return;
    };
    let Some(owner) = ProcessHandle::open(pid, PROCESS_SYNCHRONIZE) else {
        return;
    };
    if !owner.is_running() || real_transition_fn().is_none() {
        return;
    }

    pin_this_module();

    let prev_owner = OWNER.lock().ok().map(|mut slot| slot.replace(owner));
    drop(prev_owner);

    let key = hwnd.0 as isize;
    if ATTACHED_TRAY.load(Ordering::Acquire) != key {
        take_over(hwnd);
        if !unsafe { SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0) }.as_bool() {
            clear_owner();
            return;
        }
        ATTACHED_TRAY.store(key, Ordering::Release);
    }

    let installed = install_hook();
    HOOK_INSTALLED.store(installed, Ordering::Release);
}

fn detach(hwnd: HWND) {
    uninstall_hook();
    HOOK_INSTALLED.store(false, Ordering::Release);
    clear_owner();
    let _ = ATTACHED_TRAY.compare_exchange(hwnd.0 as isize, 0, Ordering::AcqRel, Ordering::Acquire);
    unsafe {
        let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID);
    }
}

fn take_over(hwnd: HWND) {
    unsafe {
        let _ = SendMessageW(
            hwnd,
            explorer_detach_message(),
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        );
    }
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
        m if m == explorer_attach_message() => {
            let mut installed = HOOK_INSTALLED.load(Ordering::Acquire);
            if !installed {
                guard(|| {
                    installed = install_hook();
                    if installed {
                        HOOK_INSTALLED.store(true, Ordering::Release);
                    }
                });
            }
            return if installed {
                LRESULT(ATTACH_ACK as isize)
            } else {
                LRESULT(0)
            };
        }
        m if m == explorer_detach_message() => {
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            guard(|| detach(hwnd));
            return result;
        }
        WM_NCDESTROY => {
            guard(|| detach(hwnd));
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn transition_hook(
    hwnd: HWND,
    target: u32,
    prc1: *const RECT,
    prc2: *const RECT,
    prc3: *const RECT,
    prc4: *const RECT,
    prc5: *const RECT,
) -> i32 {
    match std::panic::catch_unwind(AssertUnwindSafe(|| {
        if !is_owner_alive() {
            uninstall_hook();
            HOOK_INSTALLED.store(false, Ordering::Release);
            clear_dead_owner();
            return unsafe { call_real_transition(hwnd, target, prc1, prc2, prc3, prc4, prc5) };
        }
        if let Some(rw) = rewrite_transition(hwnd, target, prc1, prc2, prc3, prc4) {
            let p1 = if prc1.is_null() {
                std::ptr::null()
            } else {
                &rw.start
            };
            let p2 = if prc2.is_null() {
                std::ptr::null()
            } else {
                &rw.start
            };
            let p3 = if prc3.is_null() {
                std::ptr::null()
            } else {
                &rw.start
            };
            let p4 = if prc4.is_null() {
                std::ptr::null()
            } else {
                &rw.dest
            };
            return unsafe { call_real_transition(hwnd, target, p1, p2, p3, p4, prc5) };
        }
        unsafe { call_real_transition(hwnd, target, prc1, prc2, prc3, prc4, prc5) }
    })) {
        Ok(hr) => hr,
        Err(_) => unsafe { call_real_transition(hwnd, target, prc1, prc2, prc3, prc4, prc5) },
    }
}

fn rewrite_transition(
    hwnd: HWND,
    target: u32,
    _prc1: *const RECT,
    prc2: *const RECT,
    _prc3: *const RECT,
    prc4: *const RECT,
) -> Option<TransitionRects> {
    if (target & TARGET_ID_MASK) != ACTION_CENTER_TARGET_ID {
        return None;
    }
    if prc2.is_null() && prc4.is_null() {
        return None;
    }
    if !is_action_center_window(hwnd) {
        return None;
    }

    let rc2 = unsafe { prc2.as_ref().copied() };
    let rc4 = unsafe { prc4.as_ref().copied() };
    // Prefer destination rects or window placement over rc2, because rc2 sits off-screen to the
    // right and can land inside an adjacent monitor in multi-monitor setups.
    let source_screen = rc4
        .and_then(|rect| Screen::for_rect(&rect))
        .or_else(|| Screen::for_window(hwnd))
        .or_else(|| rc2.and_then(|rect| Screen::for_rect(&rect)))?;
    let source_monitor_height = source_screen.monitor_height();
    let target_screen = super::fresh_target_monitor_point()
        .and_then(|(x, y)| Screen::for_point(x, y))
        .unwrap_or(source_screen);

    rewrite_transition_rects(
        target,
        rc2,
        rc4,
        source_monitor_height,
        target_screen.monitor,
        target_screen.work,
        target_screen.dpi,
    )
}

fn rewrite_transition_rects(
    target: u32,
    rc2: Option<RECT>,
    rc4: Option<RECT>,
    source_monitor_height: i32,
    monitor: RECT,
    work: RECT,
    dpi: u32,
) -> Option<TransitionRects> {
    if (target & TARGET_ID_MASK) != ACTION_CENTER_TARGET_ID {
        return None;
    }
    let reference = rc4.or(rc2)?;
    let ref_height = reference.bottom - reference.top;
    if source_monitor_height <= 0 || ref_height <= 0 || ref_height < source_monitor_height * 6 / 10
    {
        return None;
    }

    let dest = window::card_rect_for_work(work, dpi);
    let card_w = dest.right - dest.left;
    let from_left = matches!((rc2, rc4), (Some(start), Some(end)) if start.left < end.left);
    let start_left = if from_left {
        monitor.left - card_w
    } else {
        monitor.right
    };
    let start = RECT {
        left: start_left,
        top: dest.top,
        right: start_left + card_w,
        bottom: dest.bottom,
    };
    Some(TransitionRects { start, dest })
}

/// Resolves and caches the real `dwmapi` ordinal `#141` (`DwmpTransitionWindowWithRects`).
/// Never read an unresolved delay-load IAT slot: invoking its stub would overwrite our hook.
fn real_transition_fn() -> Option<DwmpTransitionWindowWithRectsFn> {
    static REAL: OnceLock<Option<usize>> = OnceLock::new();
    let addr = *REAL.get_or_init(|| unsafe {
        let dwmapi = LoadLibraryW(DWMAPI_DLL).ok()?;
        GetProcAddress(
            dwmapi,
            PCSTR(usize::from(DWMP_TRANSITION_WINDOW_WITH_RECTS_ORDINAL) as *const u8),
        )
        .map(|proc| proc as usize)
    });
    addr.map(|ptr| unsafe { std::mem::transmute::<usize, DwmpTransitionWindowWithRectsFn>(ptr) })
}

unsafe fn call_real_transition(
    hwnd: HWND,
    target: u32,
    prc1: *const RECT,
    prc2: *const RECT,
    prc3: *const RECT,
    prc4: *const RECT,
    prc5: *const RECT,
) -> i32 {
    if let Some(real) = real_transition_fn() {
        return unsafe { real(hwnd, target, prc1, prc2, prc3, prc4, prc5) };
    }
    0
}

fn install_hook() -> bool {
    iat_hook::install_ordinal(
        TARGET_MODULE,
        DWMAPI_IMPORT_SUBSTR,
        DWMP_TRANSITION_WINDOW_WITH_RECTS_ORDINAL,
        transition_hook as *const () as usize,
    )
}

fn uninstall_hook() {
    let Some(real) = real_transition_fn() else {
        return;
    };
    iat_hook::uninstall_ordinal(
        TARGET_MODULE,
        DWMAPI_IMPORT_SUBSTR,
        DWMP_TRANSITION_WINDOW_WITH_RECTS_ORDINAL,
        transition_hook as *const () as usize,
        real as usize,
    );
}

fn is_owner_alive() -> bool {
    OWNER
        .lock()
        .ok()
        .is_some_and(|owner| owner.as_ref().is_some_and(ProcessHandle::is_running))
}

fn clear_owner() {
    let old = OWNER.lock().ok().and_then(|mut slot| slot.take());
    drop(old);
}

fn clear_dead_owner() {
    let old = OWNER.lock().ok().and_then(|mut slot| {
        if slot.as_ref().is_some_and(|owner| !owner.is_running()) {
            slot.take()
        } else {
            None
        }
    });
    drop(old);
}

fn is_tray_window(hwnd: HWND) -> bool {
    let mut class = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut class) };
    usize::try_from(len).is_ok_and(|len| String::from_utf16_lossy(&class[..len]) == TRAY_CLASS)
}

fn is_action_center_window(hwnd: HWND) -> bool {
    window::is_core_window(hwnd) && is_shell_experience_host(hwnd)
}

fn is_shell_experience_host(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let Some(process) = ProcessHandle::open(pid, PROCESS_QUERY_LIMITED_INFORMATION) else {
        return false;
    };
    let mut buf = [0u16; 512];
    let mut len = u32::try_from(buf.len()).unwrap_or(512);
    let ok = unsafe {
        QueryFullProcessImageNameW(
            process.raw(),
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    ok.is_ok()
        && usize::try_from(len)
            .ok()
            .filter(|&len| len <= buf.len())
            .is_some_and(|len| {
                String::from_utf16_lossy(&buf[..len])
                    .to_ascii_lowercase()
                    .ends_with(HOST_EXE_SUFFIX)
            })
}

fn explorer_attach_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE
        .get_or_init(|| unsafe { RegisterWindowMessageW(&HSTRING::from(EXPLORER_ATTACH_MESSAGE)) })
}

fn explorer_detach_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    *MESSAGE
        .get_or_init(|| unsafe { RegisterWindowMessageW(&HSTRING::from(EXPLORER_DETACH_MESSAGE)) })
}

/// Runs `f`, never letting a panic unwind into `explorer.exe`.
fn guard<F: FnOnce()>(f: F) {
    let _ = std::panic::catch_unwind(AssertUnwindSafe(f));
}

#[cfg(test)]
mod tests {
    use slu_ipc::notification_center::{CARD_GAP, CARD_HEIGHT, CARD_WIDTH};

    use super::*;

    const MONITOR: RECT = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    const WORK: RECT = RECT {
        left: 0,
        top: 28,
        right: 1920,
        bottom: 1080,
    };

    #[test]
    fn rewrites_full_height_ltr_open_to_card_slide_from_right_edge() {
        let rc_start = RECT {
            left: 1920,
            top: 0,
            right: 2316,
            bottom: 1080,
        };
        let rc_dest = RECT {
            left: 1524,
            top: 0,
            right: 1920,
            bottom: 1080,
        };

        let rw = rewrite_transition_rects(
            0x03A0_002A,
            Some(rc_start),
            Some(rc_dest),
            1080,
            MONITOR,
            WORK,
            96,
        )
        .expect("Action Center open transition must be rewritten");

        let expected_dest = RECT {
            left: 1920 - CARD_GAP - CARD_WIDTH,
            top: 28 + CARD_GAP,
            right: 1920 - CARD_GAP,
            bottom: 28 + CARD_GAP + CARD_HEIGHT,
        };
        let expected_start = RECT {
            left: 1920,
            top: expected_dest.top,
            right: 1920 + CARD_WIDTH,
            bottom: expected_dest.bottom,
        };
        assert_eq!(rw.dest, expected_dest);
        assert_eq!(rw.start, expected_start);
        assert_eq!(
            (
                rw.start.right - rw.start.left,
                rw.start.bottom - rw.start.top
            ),
            (CARD_WIDTH, CARD_HEIGHT)
        );
        assert_eq!(
            (rw.dest.right - rw.dest.left, rw.dest.bottom - rw.dest.top),
            (CARD_WIDTH, CARD_HEIGHT)
        );
        assert_eq!(rw.start.top, rw.dest.top);
    }

    #[test]
    fn rewrites_rtl_open_to_card_slide_from_left_edge() {
        let rc_start = RECT {
            left: -396,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let rc_dest = RECT {
            left: 0,
            top: 0,
            right: 396,
            bottom: 1080,
        };

        let rw = rewrite_transition_rects(
            0x03A0_002A,
            Some(rc_start),
            Some(rc_dest),
            1080,
            MONITOR,
            WORK,
            96,
        )
        .expect("RTL Action Center open transition must be rewritten");

        assert_eq!(rw.start.left, -CARD_WIDTH);
        assert_eq!(rw.start.right, 0);
        assert_eq!(rw.start.top, rw.dest.top);
        assert_eq!(rw.start.bottom, rw.dest.bottom);
    }

    #[test]
    fn scales_transition_rects_for_high_dpi() {
        let monitor = RECT {
            left: 0,
            top: 0,
            right: 2880,
            bottom: 1620,
        };
        let work = RECT {
            left: 0,
            top: 42,
            right: 2880,
            bottom: 1620,
        };
        let rc_start = RECT {
            left: 2880,
            top: 0,
            right: 3474,
            bottom: 1620,
        };
        let rc_dest = RECT {
            left: 2286,
            top: 0,
            right: 2880,
            bottom: 1620,
        };

        let rw = rewrite_transition_rects(
            0x03A0_002A,
            Some(rc_start),
            Some(rc_dest),
            1620,
            monitor,
            work,
            144,
        )
        .expect("150% DPI transition must be rewritten");

        let card_w = CARD_WIDTH * 3 / 2;
        let card_h = CARD_HEIGHT * 3 / 2;
        let gap = CARD_GAP * 3 / 2;
        assert_eq!(
            rw.dest,
            RECT {
                left: 2880 - gap - card_w,
                top: 42 + gap,
                right: 2880 - gap,
                bottom: 42 + gap + card_h,
            }
        );
        assert_eq!(
            rw.start,
            RECT {
                left: 2880,
                top: 42 + gap,
                right: 2880 + card_w,
                bottom: 42 + gap + card_h,
            }
        );
    }

    #[test]
    fn ignores_close_with_null_rects_other_targets_and_short_windows() {
        let full_start = RECT {
            left: 1920,
            top: 0,
            right: 2316,
            bottom: 1080,
        };
        let full_dest = RECT {
            left: 1524,
            top: 0,
            right: 1920,
            bottom: 1080,
        };

        // Close transition passes NULL rects.
        assert_eq!(
            rewrite_transition_rects(0x2200_002A, None, None, 1080, MONITOR, WORK, 96),
            None
        );

        // Other storyboard target IDs must not be rewritten.
        assert_eq!(
            rewrite_transition_rects(
                0x03A0_002B,
                Some(full_start),
                Some(full_dest),
                1080,
                MONITOR,
                WORK,
                96
            ),
            None
        );

        // Short windows (e.g. banners or already card-sized) are left alone.
        let short_start = RECT {
            left: 1920,
            top: 36,
            right: 2316,
            bottom: 596,
        };
        let short_dest = RECT {
            left: 1516,
            top: 36,
            right: 1912,
            bottom: 596,
        };
        assert_eq!(
            rewrite_transition_rects(
                0x03A0_002A,
                Some(short_start),
                Some(short_dest),
                1080,
                MONITOR,
                WORK,
                96
            ),
            None
        );
    }

    #[test]
    fn rewrites_primary_transition_onto_secondary_monitor_with_different_height() {
        // Explorer animates on primary (1080p), while user clicked the bell on secondary (4K 150%).
        let rc_start = RECT {
            left: 1920,
            top: 0,
            right: 2316,
            bottom: 1080,
        };
        let rc_dest = RECT {
            left: 1524,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let sec_monitor = RECT {
            left: 1920,
            top: 0,
            right: 5760,
            bottom: 2160,
        };
        let sec_work = RECT {
            left: 1920,
            top: 42,
            right: 5760,
            bottom: 2160,
        };

        let rw = rewrite_transition_rects(
            0x03A0_002A,
            Some(rc_start),
            Some(rc_dest),
            1080,
            sec_monitor,
            sec_work,
            144,
        )
        .expect("must classify using primary height and animate onto secondary monitor");

        let card_w = CARD_WIDTH * 3 / 2;
        let card_h = CARD_HEIGHT * 3 / 2;
        let gap = CARD_GAP * 3 / 2;
        assert_eq!(
            rw.dest,
            RECT {
                left: 5760 - gap - card_w,
                top: 42 + gap,
                right: 5760 - gap,
                bottom: 42 + gap + card_h,
            }
        );
        assert_eq!(
            rw.start,
            RECT {
                left: 5760,
                top: 42 + gap,
                right: 5760 + card_w,
                bottom: 42 + gap + card_h,
            }
        );
    }
}
