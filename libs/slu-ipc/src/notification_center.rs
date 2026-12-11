//! What Seelen UI and the notification center component of `sluhk.dll` agree on.
//!
//! On Windows 10, when Seelen leaves notifications to Windows (its own popups are off), Seelen
//! loads `sluhk.dll` into the notification host (`ShellExperienceHost.exe`) with a
//! `WH_CALLWNDPROC` hook on the threads of the host's windows, and then sends each window
//! [`ATTACH_MESSAGE`]. The component, running on the window's own UI thread, restyles Windows'
//! notification center as a card under the top bar and its banners to match. Seelen also loads
//! `sluhk.dll` into `explorer.exe` (`Shell_TrayWnd`) so the Action Center's DWM slide-in
//! transition uses the card's bounds instead of animating from full monitor height.

/// Name of the hook procedure exported by `sluhk.dll` for the notification host.
pub const HOOK_PROC: &str = "NotificationCenterCallWndProc";

/// Registered window message (`RegisterWindowMessageW`) that attaches the component to the
/// window it is sent to. `wParam` is the generation of the theme icons in the host's
/// `LocalState\seelen-icons` folder: a new value makes the component load them again.
pub const ATTACH_MESSAGE: &str = "SeelenUI.NotificationCenter.Attach";

/// Registered window message that detaches the component from the window it is sent to.
pub const DETACH_MESSAGE: &str = "SeelenUI.NotificationCenter.Detach";

/// Name of the hook procedure exported by `sluhk.dll` for `explorer.exe`'s transition hook.
pub const EXPLORER_HOOK_PROC: &str = "NotificationCenterExplorerCallWndProc";

/// Registered window message that attaches the transition hook to `explorer.exe`'s
/// `Shell_TrayWnd` (`wParam` is Seelen UI's PID for fail-open owner checks).
pub const EXPLORER_ATTACH_MESSAGE: &str = "SeelenUI.NotificationCenter.ExplorerAttach";

/// Registered window message that detaches the transition hook from `explorer.exe`.
pub const EXPLORER_DETACH_MESSAGE: &str = "SeelenUI.NotificationCenter.ExplorerDetach";

/// Non-zero `LRESULT` returned by the subclassed host window for [`ATTACH_MESSAGE`], proving
/// this DLL copy is loaded and actively subclassing the window (unlike `DefWindowProc`'s `0`).
pub const ATTACH_ACK: usize = 0x5EE1_0A77;

/// Folder, in the notification host's `LocalState`, with the theme icons for the cards and
/// banners. It is the only place the sandboxed host can read. `map.txt` in it maps app names to
/// icon files, one `name=file` per line, names compared case-insensitively.
pub const ICONS_FOLDER: &str = "seelen-icons";

/// Package family name of the notification host.
pub const HOST_PACKAGE_FAMILY: &str = "Microsoft.Windows.ShellExperienceHost_cw5n1h2txyewy";

/// Size of the notification center's card, in effective (96 DPI) pixels: the width is the one
/// Windows gives the center. The window is scaled by the monitor's DPI.
pub const CARD_WIDTH: i32 = 396;
pub const CARD_HEIGHT: i32 = 560;
/// Space between the card and the edges of the work area (under the top bar, and the right).
pub const CARD_GAP: i32 = 8;

/// File next to the staged `sluhk-*.dll` under the host's `LocalState\seelen-ui` holding the
/// screen point and `GetTickCount64` timestamp of the monitor where Seelen asked to open the
/// notification center. Both `ShellExperienceHost.exe` and `explorer.exe` read it synchronously.
pub const TARGET_MONITOR_FILE: &str = "target-monitor.txt";

/// How long a target-monitor request stays fresh for an incoming Action Center open.
pub const TARGET_MONITOR_TTL_MS: u64 = 5_000;

/// Encodes a monitor point and monotonic tick timestamp for [`TARGET_MONITOR_FILE`].
pub fn format_target_monitor(x: i32, y: i32, tick_ms: u64) -> String {
    format!("{x},{y},{tick_ms}\n")
}

/// Parses [`TARGET_MONITOR_FILE`] and returns its point only when `tick_ms` is within
/// [`TARGET_MONITOR_TTL_MS`] of `now_tick_ms`.
pub fn parse_target_monitor(text: &str, now_tick_ms: u64) -> Option<(i32, i32)> {
    let line = text.lines().next()?.trim();
    let mut parts = line.split(',');
    let x: i32 = parts.next()?.trim().parse().ok()?;
    let y: i32 = parts.next()?.trim().parse().ok()?;
    let tick_ms: u64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let age_ms = now_tick_ms.checked_sub(tick_ms)?;
    (age_ms <= TARGET_MONITOR_TTL_MS).then_some((x, y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_monitor_round_trips_and_enforces_ttl() {
        let encoded = format_target_monitor(2880, 540, 10_000);
        assert_eq!(parse_target_monitor(&encoded, 10_000), Some((2880, 540)));
        assert_eq!(
            parse_target_monitor(&encoded, 10_000 + TARGET_MONITOR_TTL_MS),
            Some((2880, 540))
        );
        assert_eq!(
            parse_target_monitor(&encoded, 10_000 + TARGET_MONITOR_TTL_MS + 1),
            None
        );
        // Reject future timestamps (e.g. from before a reboot or corrupted file).
        assert_eq!(parse_target_monitor(&encoded, 9_999), None);

        // Negative monitor coordinates (monitors left of or above primary).
        let negative = format_target_monitor(-960, -540, 20_000);
        assert_eq!(parse_target_monitor(&negative, 20_100), Some((-960, -540)));

        // Malformed lines are rejected.
        assert_eq!(parse_target_monitor("", 20_000), None);
        assert_eq!(parse_target_monitor("100,200", 20_000), None);
        assert_eq!(parse_target_monitor("100,200,20000,extra", 20_000), None);
    }
}
