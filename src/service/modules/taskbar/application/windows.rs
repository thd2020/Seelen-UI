use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use slu_utils::windows::{AppBarData, AppBarDataState, WindowEnumerator};
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL},
};

use crate::{
    error::Result,
    modules::taskbar::domain::{HideCheckOutcome, ReshowTracker, TaskbarSystem},
    windows_api::WindowsApi,
};

const PRIMARY_TASKBAR_CLASS: &str = "Shell_TrayWnd";
const SECONDARY_TASKBAR_CLASS: &str = "Shell_SecondaryTrayWnd";
/// How long the taskbar keeps the foreground during the recovery.
const RECOVERY_ACTIVE_TIME: Duration = Duration::from_millis(300);

pub struct WindowsTaskbar {
    /// Per taskbar handle, how often it had to be hidden again.
    reshow_trackers: Mutex<HashMap<isize, ReshowTracker>>,
}

impl TaskbarSystem for WindowsTaskbar {
    fn create() -> Self {
        Self {
            reshow_trackers: Mutex::new(HashMap::new()),
        }
    }

    fn hide<F>(&self, may_move_focus: bool, still_hidden: F) -> Result<HideCheckOutcome>
    where
        F: Fn() -> bool,
    {
        // Enumerated on every check: taskbars can be created (explorer restart, new monitor)
        // or destroyed while a pass is running.
        let handles = get_taskbars_handles()?;
        if handles.is_empty() {
            return Ok(HideCheckOutcome::default());
        }

        // ABM_SETSTATE makes explorer re-run its auto-hide logic and show the taskbar again,
        // which fires a new show event and so a new hide request. On Windows 10 21H2 that code
        // path can also crash explorer, so only send it when the state really has to change.
        // The auto-hide state is shared by all the taskbars, it belongs to the primary one.
        let primary = handles
            .iter()
            .find(|hwnd| WindowsApi::get_class(**hwnd) == PRIMARY_TASKBAR_CLASS)
            .unwrap_or(&handles[0]);
        let app_bar = AppBarData::from_handle(*primary);
        if !app_bar.is_auto_hide() {
            app_bar.set_state(AppBarDataState::AutoHide);
        }

        // Explorer keeps a focused taskbar shown, so move the focus to the desktop first.
        // Only once per pass, as it can fall back to simulating an alt tap.
        let mut focus_moved = false;
        let foreground = WindowsApi::get_foreground_window();
        if may_move_focus && handles.contains(&foreground) {
            focus_moved = true;
            let desktop = WindowsApi::get_shell_window();
            if !desktop.is_invalid() {
                log::debug!("Native taskbar is focused, moving the focus to the desktop");
                if let Err(err) = WindowsApi::set_foreground(desktop.0 as isize) {
                    log::warn!("Failed to move the focus out of the native taskbar: {err:?}");
                }
            }
        }

        // moving the focus can take a while, don't hide a taskbar restored meanwhile
        if !still_hidden() {
            return Ok(HideCheckOutcome {
                focus_moved,
                recovered: false,
            });
        }
        let mut stuck_now = Vec::new();
        for hwnd in &handles {
            if WindowsApi::is_window_visible(*hwnd) {
                log::debug!("Hiding visible native taskbar {:?}", hwnd.0);
                let _ = WindowsApi::show_window_async(hwnd.0 as isize, SW_HIDE.0);
                if self.record_hide(*hwnd) && !stuck_now.contains(hwnd) {
                    stuck_now.push(*hwnd);
                }
            }
        }

        // Recover immediately so continuous re-show requests never starve auto-hide reset.
        if !stuck_now.is_empty() && still_hidden() {
            for hwnd in stuck_now {
                if !still_hidden() {
                    return Ok(HideCheckOutcome {
                        focus_moved,
                        recovered: false,
                    });
                }
                finish_auto_hide(hwnd);
                if still_hidden() {
                    let _ = WindowsApi::show_window_async(hwnd.0 as isize, SW_HIDE.0);
                }
            }
            return Ok(HideCheckOutcome {
                focus_moved,
                recovered: true,
            });
        }

        Ok(HideCheckOutcome {
            focus_moved,
            recovered: false,
        })
    }

    fn restore(&self) -> Result<()> {
        for hwnd in get_taskbars_handles()? {
            AppBarData::from_handle(hwnd).set_state(AppBarDataState::AlwaysOnTop);
            WindowsApi::show_window_async(hwnd.0 as isize, SW_SHOWNORMAL.0)?;
        }
        Ok(())
    }
}

impl WindowsTaskbar {
    /// Returns true when `hwnd` is stuck being re-shown by explorer and should be recovered.
    fn record_hide(&self, hwnd: HWND) -> bool {
        let mut trackers = self
            .reshow_trackers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        trackers
            .entry(hwnd.0 as isize)
            .or_default()
            .record_hide(Instant::now())
    }
}

fn get_taskbars_handles() -> Result<Vec<HWND>> {
    let mut founds = Vec::new();
    WindowEnumerator::new().for_each(|hwnd| {
        let class = WindowsApi::get_class(hwnd);
        if (class == PRIMARY_TASKBAR_CLASS || class == SECONDARY_TASKBAR_CLASS)
            && WindowsApi::get_title(hwnd).is_empty()
        {
            founds.push(hwnd);
        }
    })?;
    Ok(founds)
}

/// Makes explorer leave the "revealed" state of a stuck auto-hide taskbar.
///
/// Explorer always finishes the auto-hide cycle when the taskbar loses activation, so this
/// activates the taskbar for a moment and then gives the foreground back to the window that
/// had it (or the desktop).
fn finish_auto_hide(taskbar: HWND) {
    log::warn!(
        "Native taskbar {taskbar:?} keeps being re-shown by explorer, resetting its auto-hide"
    );
    let previous = WindowsApi::get_foreground_window();
    if let Err(err) = WindowsApi::set_foreground(taskbar.0 as isize) {
        log::error!("Failed to activate the native taskbar: {err:?}");
        return;
    }
    std::thread::sleep(RECOVERY_ACTIVE_TIME);

    let back = if previous.is_invalid() || previous == taskbar {
        WindowsApi::get_shell_window()
    } else {
        previous
    };
    if back.is_invalid() {
        return;
    }
    if let Err(err) = WindowsApi::set_foreground(back.0 as isize) {
        log::error!("Failed to give the foreground back after resetting the taskbar: {err:?}");
    }
}
