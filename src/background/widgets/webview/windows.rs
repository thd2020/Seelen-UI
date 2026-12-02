use std::{
    collections::HashMap,
    sync::{LazyLock, atomic::Ordering},
    time::Duration,
};

use seelen_core::{
    Rect,
    system_state::{AppBarEdge, ZOrder},
};
use slu_utils::windows::AppBarData;
use tauri::Manager;
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{
        RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow,
    },
    UI::WindowsAndMessaging::{GW_HWNDNEXT, GetTopWindow, GetWindow, IsWindow, SWP_ASYNCWINDOWPOS},
};

use crate::{
    app::get_app_handle,
    error::{Result, ResultLogExt},
    platform::{
        hook::{HookManager, WindowEvent},
        window::Window,
    },
    utils::{lock_free::TracedMutex, spawn_named_thread},
    windows_api::{
        WindowsApi,
        event_window::{WM_TASKBAR_CREATED, subscribe_to_background_window},
    },
};

const WINUI_WINDOW_CLASS: &str = "WinUIDesktopWin32WindowClass";
const SHELL_TRAY_CLASS: &str = "Shell_TrayWnd";
const APP_BAR_RETRY_DELAY: Duration = Duration::from_millis(150);

/// AppBars registered by widgets, tracked with their last bounds and Explorer `Shell_TrayWnd`
/// so workspace reservations can be restored automatically if `explorer.exe` restarts.
static REGISTERED_BARS: LazyLock<TracedMutex<AppBarRegistry>> =
    LazyLock::new(|| TracedMutex::new(AppBarRegistry::default()));

#[derive(Debug, Clone, Copy, PartialEq)]
struct RegisteredAppBar {
    rect: RECT,
    edge: slu_utils::windows::AppBarEdge,
    /// `Shell_TrayWnd` HWND against which `ABM_NEW` was last registered (`0` if unknown/needs retry).
    shell_tray: isize,
}

#[derive(Default)]
struct AppBarRegistry {
    bars: HashMap<isize, RegisteredAppBar>,
}

impl AppBarRegistry {
    fn needs_registration(&self, hwnd: isize, current_tray: isize) -> bool {
        !matches!(
            self.bars.get(&hwnd),
            Some(entry) if entry.shell_tray != 0 && entry.shell_tray == current_tray
        )
    }

    fn had_entry(&self, hwnd: isize) -> bool {
        self.bars.contains_key(&hwnd)
    }

    fn upsert(
        &mut self,
        hwnd: isize,
        rect: RECT,
        edge: slu_utils::windows::AppBarEdge,
        shell_tray: isize,
    ) {
        self.bars.insert(
            hwnd,
            RegisteredAppBar {
                rect,
                edge,
                shell_tray,
            },
        );
    }

    fn remove(&mut self, hwnd: isize) {
        self.bars.remove(&hwnd);
    }

    fn take_stale_for_shell(
        &mut self,
        new_tray: isize,
        is_alive: impl Fn(isize) -> bool,
    ) -> Vec<(isize, RegisteredAppBar)> {
        if new_tray == 0 {
            return Vec::new();
        }
        self.bars.retain(|&hwnd, _| is_alive(hwnd));
        let mut stale = Vec::new();
        for (&hwnd, entry) in &mut self.bars {
            if entry.shell_tray != new_tray {
                stale.push((hwnd, *entry));
                entry.shell_tray = new_tray;
            }
        }
        stale
    }

    fn mark_needs_retry(&mut self, hwnd: isize, failed_tray: isize) {
        if let Some(entry) = self.bars.get_mut(&hwnd)
            && entry.shell_tray == failed_tray
        {
            entry.shell_tray = 0;
        }
    }
}

/// Workaround for microsoft/microsoft-ui-xaml#9990 (Seelen UI #2020).
///
/// Since Windows App SDK 1.6, creating a WinUI 3 window (`WinUIDesktopWin32WindowClass`, e.g.
/// WhatsApp) corrupts the z-order of every always-on-top window of any process: they keep
/// `WS_EX_TOPMOST` but end up below normal windows until they are activated again. Per the
/// WinUI team, it comes from WinUI attaching its `DesktopWindowXamlSource` to the host window
/// during `WM_NCCREATE` instead of `WM_CREATE`. The fix is on its way upstream, but each affected
/// app has to ship the updated runtime.
///
/// The z-order only breaks on the creation of a WinUI 3 window, so on each one this re-asserts
/// topmost on all our visible topmost widgets, keeping their relative order. No detection is done:
/// at creation time the WinUI window is still hidden, so a "normal window above a topmost one"
/// check would miss it.
pub fn start_topmost_guard() {
    HookManager::subscribe(|(event, origin)| {
        if event == WindowEvent::Created && origin.class() == WINUI_WINDOW_CLASS {
            restore_broken_topmost();
        }
    });

    subscribe_to_background_window(|msg, _w_param, _l_param| {
        let taskbar_created = WM_TASKBAR_CREATED.load(Ordering::Relaxed);
        if taskbar_created != u32::MAX && msg == taskbar_created {
            recover_app_bars_after_shell_restart();
        }
        Ok(())
    });
}

fn recover_app_bars_after_shell_restart() {
    let current_tray = current_shell_tray_hwnd();
    let stale = REGISTERED_BARS
        .lock()
        .take_stale_for_shell(current_tray, is_window_alive);
    if stale.is_empty() {
        return;
    }

    spawn_named_thread("AppBar Shell Recovery", move || {
        log::info!(
            "Explorer taskbar recreated (0x{current_tray:x}); re-registering {} AppBar(s)",
            stale.len()
        );
        for (addr, bar) in stale {
            if !is_window_alive(addr) {
                continue;
            }
            let app_bar = AppBarData::from_handle(HWND(addr as _))
                .with_rect(bar.rect)
                .with_edge(bar.edge);
            let mut ok = app_bar.register();
            if !ok {
                std::thread::sleep(APP_BAR_RETRY_DELAY);
                if !is_window_alive(addr) {
                    continue;
                }
                ok = app_bar.register();
            }
            if ok {
                app_bar.set_pos();
            } else {
                log::warn!("Failed to re-register App Bar 0x{addr:x} after Explorer restart");
                REGISTERED_BARS.lock().mark_needs_retry(addr, current_tray);
            }
        }
        restore_broken_topmost();
    });
}

fn restore_broken_topmost() {
    let mut pending: Vec<HWND> = get_app_handle()
        .webview_windows()
        .values()
        .filter_map(|webview| hwnd(webview).ok())
        .filter(|hwnd| {
            let window = Window::from(*hwnd);
            window.is_visible() && window.is_always_on_top()
        })
        .collect();

    if pending.is_empty() {
        return;
    }

    // Single walk of the z-order from top to bottom, until all our topmost widgets are found.
    let mut ordered = Vec::with_capacity(pending.len());
    let mut current = unsafe { GetTopWindow(None) }.ok();
    while let Some(hwnd) = current {
        if hwnd.is_invalid() {
            break;
        }

        if let Some(idx) = pending.iter().position(|w| *w == hwnd) {
            pending.swap_remove(idx);
            ordered.push(hwnd);
            if pending.is_empty() {
                break;
            }
        }

        current = unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok();
    }

    log::debug!("WinUI 3 window created, restoring the topmost widgets");
    // bottom to top, so the originally highest one ends on top again
    for hwnd in ordered.into_iter().rev() {
        Window::from(hwnd).set_z_order(ZOrder::TopMost).log_error();
    }
}

pub fn native_window(webview: &tauri::WebviewWindow) -> Result<Window> {
    Ok(Window::from(hwnd(webview)?))
}

pub fn set_owner<'a, R: tauri::Runtime, M: tauri::Manager<R>>(
    builder: tauri::WebviewWindowBuilder<'a, R, M>,
    owner: &Window,
) -> tauri::WebviewWindowBuilder<'a, R, M> {
    // SAFETY: HWND in windows 0.61 (tauri) and 0.62 (ours) share the same memory layout
    #[allow(clippy::missing_transmute_annotations)]
    builder.owner_raw(unsafe { std::mem::transmute(owner.handle()) })
}

pub fn disable_system_transitions(webview: &tauri::WebviewWindow) -> Result<()> {
    WindowsApi::set_system_transitions_disabled(hwnd(webview)?, true)
}

pub fn set_position(webview: &tauri::WebviewWindow, rect: &Rect) -> Result<()> {
    let hwnd = hwnd(webview)?;
    let rect = to_win32_rect(rect);

    // pre set position for resize in case of multiples dpi
    WindowsApi::move_window(hwnd, &rect)?;
    WindowsApi::set_position(hwnd, None, &rect, SWP_ASYNCWINDOWPOS)?;
    // ensure child windows are redrawn
    unsafe {
        let _ = RedrawWindow(
            Some(hwnd),
            None,
            None,
            RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN | RDW_FRAME | RDW_ERASE,
        );
    }
    Ok(())
}

pub fn register_app_bar(
    webview: &tauri::WebviewWindow,
    rect: &Rect,
    edge: AppBarEdge,
) -> Result<()> {
    let target_hwnd = hwnd(webview)?;
    let addr = target_hwnd.0 as isize;
    let win_rect = to_win32_rect(rect);
    let win_edge = to_native_edge(edge);
    let current_tray = current_shell_tray_hwnd();

    let (needs_new, existed) = {
        let registry = REGISTERED_BARS.lock();
        (
            registry.needs_registration(addr, current_tray),
            registry.had_entry(addr),
        )
    };

    let app_bar = AppBarData::from_handle(target_hwnd)
        .with_rect(win_rect)
        .with_edge(win_edge);

    let recorded_tray = if needs_new {
        let ok = app_bar.register();
        if !ok && !existed {
            return Err("Failed to register App Bar".into());
        }
        if ok { current_tray } else { 0 }
    } else {
        current_tray
    };
    app_bar.set_pos();

    REGISTERED_BARS
        .lock()
        .upsert(addr, win_rect, win_edge, recorded_tray);
    Ok(())
}

pub fn unregister_app_bar(webview: &tauri::WebviewWindow) -> Result<()> {
    let target_hwnd = hwnd(webview)?;
    let addr = target_hwnd.0 as isize;
    REGISTERED_BARS.lock().remove(addr);
    AppBarData::from_handle(target_hwnd).remove();
    Ok(())
}

/// Makes the webview render 1 CSS px = 1 physical px (`devicePixelRatio` = 1) on every monitor.
///
/// By default WebView2 tracks the monitor DPI itself (`ShouldDetectMonitorScaleChanges`) and
/// updates its `RasterizationScale` asynchronously after the window crosses monitors, so any
/// zoom-based compensation done from the webview races against it (and against `WM_DPICHANGED`
/// not being delivered to hidden windows). Taking ownership of the scale and pinning it to 1.0
/// removes the race entirely: the scale never changes again, whatever monitor the window is on.
pub fn lock_rasterization_scale_to_one(webview: &tauri::WebviewWindow) -> Result<()> {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Controller3;
    use windows_core::Interface;

    webview.with_webview(|platform_webview| {
        let controller = platform_webview.controller();
        let result = (|| unsafe {
            // reset any zoom compensation applied before (zoom persists across reloads)
            controller.SetZoomFactor(1.0)?;
            let controller = controller.cast::<ICoreWebView2Controller3>()?;
            controller.SetShouldDetectMonitorScaleChanges(false)?;
            controller.SetRasterizationScale(1.0)
        })();

        if let Err(err) = result {
            log::error!("Failed to lock webview rasterization scale: {err:?}");
        }
    })?;
    Ok(())
}

/// Forces the WebView2 renderer to react as if the OS was under memory pressure,
/// via the same CDP call DevTools issues internally. Unlike `window.gc()`, this
/// actually makes V8/Blink release freed pages back to the OS, because real pressure
/// almost never reaches an individual background widget when the system overall has
/// plenty of RAM free.
pub fn simulate_memory_pressure(webview: &tauri::WebviewWindow) {
    if webview.is_focused().unwrap_or(false) {
        return;
    }

    webview
        .with_webview(|platform_webview| {
            let controller = platform_webview.controller();
            let core_webview = match unsafe { controller.CoreWebView2() } {
                Ok(core_webview) => core_webview,
                Err(err) => {
                    log::warn!("Failed to get ICoreWebView2 for memory pressure simulation: {err}");
                    return;
                }
            };

            // Can't use our own `WindowsString` here: webview2-com pins its own `windows`
            // crate version (0.61) which is semver-incompatible with the one this project
            // depends on directly (0.62.2), so their `PCWSTR` types don't unify. Must go
            // through webview2-com's own string helper, built against its own `windows`.
            let result =
                webview2_com::CallDevToolsProtocolMethodCompletedHandler::wait_for_async_operation(
                    Box::new(move |handler| unsafe {
                        let method = webview2_com::CoTaskMemPWSTR::from(
                            "Memory.simulatePressureNotification",
                        );
                        let params = webview2_com::CoTaskMemPWSTR::from(r#"{"level":"critical"}"#);
                        core_webview
                            .CallDevToolsProtocolMethod(
                                *method.as_ref().as_pcwstr(),
                                *params.as_ref().as_pcwstr(),
                                &handler,
                            )
                            .map_err(webview2_com::Error::WindowsError)
                    }),
                    Box::new(|error_code, _result| error_code),
                );

            if let Err(err) = result {
                log::warn!("Memory.simulatePressureNotification failed: {err:?}");
            }
        })
        .log_error();
}

fn current_shell_tray_hwnd() -> isize {
    WindowsApi::find_window(None, None, None, Some(SHELL_TRAY_CLASS))
        .map(|h| h.0 as isize)
        .unwrap_or(0)
}

fn is_window_alive(hwnd: isize) -> bool {
    unsafe { IsWindow(Some(HWND(hwnd as _))) }.as_bool()
}

// SAFETY: HWND in windows 0.61 (tauri) and 0.62 (ours) share the same memory layout
fn hwnd(webview: &tauri::WebviewWindow) -> Result<HWND> {
    Ok(HWND(webview.hwnd()?.0))
}

fn to_native_edge(edge: AppBarEdge) -> slu_utils::windows::AppBarEdge {
    use slu_utils::windows::AppBarEdge as Native;
    match edge {
        AppBarEdge::Left => Native::Left,
        AppBarEdge::Top => Native::Top,
        AppBarEdge::Right => Native::Right,
        AppBarEdge::Bottom => Native::Bottom,
    }
}

fn to_win32_rect(rect: &Rect) -> RECT {
    RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

#[cfg(test)]
mod tests {
    use slu_utils::windows::AppBarEdge as NativeEdge;

    use super::*;

    fn sample_rect(top: i32, bottom: i32) -> RECT {
        RECT {
            left: 0,
            top,
            right: 1920,
            bottom,
        }
    }

    #[test]
    fn initial_register_needs_new_but_resize_on_same_shell_does_not() {
        let mut reg = AppBarRegistry::default();
        assert!(reg.needs_registration(101, 500));

        reg.upsert(101, sample_rect(0, 32), NativeEdge::Top, 500);
        assert!(reg.had_entry(101));
        assert!(!reg.needs_registration(101, 500));

        // Explorer restart gives a new Shell_TrayWnd HWND.
        assert!(reg.needs_registration(101, 600));
    }

    #[test]
    fn synthetic_taskbar_created_is_noop_and_real_restart_prunes_dead() {
        let mut reg = AppBarRegistry::default();
        reg.upsert(101, sample_rect(0, 32), NativeEdge::Top, 500);
        reg.upsert(102, sample_rect(1012, 1080), NativeEdge::Bottom, 500);

        // Same shell HWND (synthetic TaskbarCreated broadcast on startup): nothing to do.
        assert!(reg.take_stale_for_shell(500, |_| true).is_empty());

        // New shell HWND (Explorer restarted): surviving 101 is returned, dead 102 is pruned.
        let stale = reg.take_stale_for_shell(600, |h| h == 101);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].0, 101);
        assert_eq!(stale[0].1.rect, sample_rect(0, 32));
        assert_eq!(stale[0].1.edge, NativeEdge::Top);
        assert!(!reg.had_entry(102));

        // Duplicate TaskbarCreated for the same new shell HWND is a no-op.
        assert!(reg.take_stale_for_shell(600, |_| true).is_empty());
    }

    #[test]
    fn mark_needs_retry_resets_shell_tray_for_next_recovery() {
        let mut reg = AppBarRegistry::default();
        reg.upsert(101, sample_rect(0, 32), NativeEdge::Top, 500);
        let stale = reg.take_stale_for_shell(600, |_| true);
        assert_eq!(stale.len(), 1);

        reg.mark_needs_retry(101, 600);
        assert!(reg.needs_registration(101, 600));
        let retry = reg.take_stale_for_shell(600, |_| true);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].0, 101);
    }
}
