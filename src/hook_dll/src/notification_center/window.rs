//! Size, place and shape of the notification host's windows.
//!
//! - The notification center: the shell opens it at the monitor's full height on the right edge,
//!   passing `SWP_NOSENDCHANGING` to `SetWindowPos`. Our IAT hook and `WM_WINDOWPOSCHANGING`
//!   handler rewrite the call to the card under the top bar and apply its rounded region before
//!   the first frame is shown, so the window is never full height and never shrinks after popping
//!   out, while keeping `DWMWA_TRANSITIONS_FORCEDISABLED = false` for a smooth slide.
//! - Banners: Windows puts them in the bottom-right corner. They move under the top bar, cut to
//!   their card's rounded shape.
//!
//! Window shapes (regions) have no anti-aliasing, so each rounded corner keeps only the pixels the
//! card's corner fully covers: the visible edge is then the card's own solid pixels.

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

use slu_ipc::notification_center::{CARD_GAP, CARD_HEIGHT, CARD_WIDTH};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::{
        Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute},
        Gdi::{
            CombineRgn, CreateRectRgn, DeleteObject, GetMonitorInfoW, GetWindowRgnBox, HMONITOR,
            HRGN, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromRect,
            MonitorFromWindow, RGN_DIFF, RGN_ERROR, SetWindowRgn,
        },
    },
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::{
            GetClassNameW, GetWindowRect, IsWindow, SET_WINDOW_POS_FLAGS, SWP_HIDEWINDOW,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WINDOWPOS,
        },
    },
};
use windows::core::BOOL;

use super::iat_hook;

const CORE_WINDOW_CLASS: &str = "Windows.UI.Core.CoreWindow";

/// Corner radius of the center's card. Values in this file are at 96 DPI.
const CARD_RADIUS: i32 = 12;

/// A banner's card sits this far in from its window's sides, top and bottom: the rest of the
/// window is the shadow Windows draws around it.
const BANNER_SIDE: i32 = 16;
const BANNER_TOP: i32 = 71;
const BANNER_BOTTOM: i32 = 11;
const BANNER_RADIUS: i32 = 14;
/// Windows places banners with their bottom within this distance of the work area's bottom.
const BANNER_BOTTOM_ZONE: i32 = 80;
/// Right-edge tolerance when matching bottom-right banners/flyouts.
const BANNER_RIGHT_MARGIN: i32 = 32;

/// Process-wide classification of host `CoreWindow`s so IAT `SetWindowPos` calls from any host
/// thread can identify the notification center vs toast banners without holding locks across Win32
/// calls.
static KINDS: LazyLock<Mutex<HashMap<isize, Kind>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The notification center, with the target monitor point pinned for the current open session.
    Center { target: Option<(i32, i32)> },
    /// A banner, with the window size its shape was cut for.
    Banner { shaped: (i32, i32) },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PosRewrite {
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: SET_WINDOW_POS_FLAGS,
    kind: Kind,
    shape_center: Option<(i32, i32)>,
}

/// A monitor's areas and scale.
pub(super) struct Screen {
    pub(super) monitor: RECT,
    pub(super) work: RECT,
    pub(super) dpi: u32,
}

impl Screen {
    pub(super) fn for_rect(rect: &RECT) -> Option<Self> {
        Self::new(unsafe { MonitorFromRect(rect, MONITOR_DEFAULTTONEAREST) })
    }

    pub(super) fn for_point(x: i32, y: i32) -> Option<Self> {
        Self::new(unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) })
    }

    pub(super) fn for_window(hwnd: HWND) -> Option<Self> {
        Self::new(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })
    }

    fn new(monitor: HMONITOR) -> Option<Self> {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return None;
        }
        let (mut dpi, mut _dpi_y) = (96, 96);
        if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut _dpi_y) }.is_err() {
            dpi = 96;
        }
        Some(Self {
            monitor: info.rcMonitor,
            work: info.rcWork,
            dpi,
        })
    }

    pub(super) fn scale(&self, value: i32) -> i32 {
        scale_for_dpi(value, self.dpi)
    }

    pub(super) fn monitor_height(&self) -> i32 {
        self.monitor.bottom - self.monitor.top
    }

    /// The center's card: at the right of the work area, under the top bar.
    pub(super) fn card_rect(&self) -> RECT {
        card_rect_for_work(self.work, self.dpi)
    }

    /// Top of a banner's window that puts its card's top level with the center's.
    fn banner_top(&self) -> i32 {
        self.work.top + self.scale(CARD_GAP) - self.scale(BANNER_TOP)
    }
}

pub fn is_core_window(hwnd: HWND) -> bool {
    let mut class = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut class) };
    usize::try_from(len)
        .is_ok_and(|len| String::from_utf16_lossy(&class[..len]) == CORE_WINDOW_CLASS)
}

pub fn on_attach(hwnd: HWND) {
    ensure_card(hwnd);
}

pub fn on_detach(hwnd: HWND) {
    if let Ok(mut kinds) = KINDS.lock() {
        kinds.remove(&(hwnd.0 as isize));
    }
}

pub fn on_show(hwnd: HWND) {
    ensure_card(hwnd);
}

pub fn on_hide(hwnd: HWND) {
    if let Ok(mut kinds) = KINDS.lock()
        && let Some(Kind::Center { target }) = kinds.get_mut(&(hwnd.0 as isize))
    {
        *target = None;
    }
}

/// Re-checks every known toast banner's position and rounded shape (e.g. when a reused banner is
/// shown via DWM uncloak without emitting a fresh `WM_WINDOWPOSCHANGING`).
pub fn ensure_known_banners() {
    let banners: Vec<(isize, (i32, i32))> = KINDS
        .lock()
        .map(|kinds| {
            kinds
                .iter()
                .filter_map(|(&hwnd, &kind)| match kind {
                    Kind::Banner { shaped } => Some((hwnd, shaped)),
                    Kind::Center { .. } => None,
                })
                .collect()
        })
        .unwrap_or_default();
    for (hwnd, shaped) in banners {
        let hwnd = HWND(hwnd as *mut _);
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            ensure_banner(hwnd, Some(shaped));
        }
    }
}

/// Intercepts in-process `SetWindowPos` calls (including `SWP_NOSENDCHANGING` calls from
/// `Windows.UI.Immersive.dll`) so the Action Center never renders a full-height frame first.
pub fn on_set_window_pos(
    hwnd: HWND,
    after: HWND,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: SET_WINDOW_POS_FLAGS,
) -> BOOL {
    if !is_core_window(hwnd) {
        return unsafe { iat_hook::call_real_set_window_pos(hwnd, after, x, y, cx, cy, flags) };
    }

    let current = window_rect(hwnd);
    if let Some((screen, rw)) = plan_rewrite(hwnd, current, x, y, cx, cy, flags) {
        if matches!(rw.kind, Kind::Center { .. }) {
            restore_transitions(hwnd);
        }
        set_kind(hwnd, rw.kind);
        let ok = unsafe {
            iat_hook::call_real_set_window_pos(hwnd, after, rw.x, rw.y, rw.cx, rw.cy, rw.flags)
        };
        if let Some((card_w, card_h)) = rw.shape_center {
            ensure_center_region(hwnd, card_w, card_h, screen.scale(CARD_RADIUS));
        }
        return ok;
    }

    unsafe { iat_hook::call_real_set_window_pos(hwnd, after, x, y, cx, cy, flags) }
}

/// Adjusts the size and place the window is about to get.
pub fn on_pos_changing(hwnd: HWND, pos: &mut WINDOWPOS) {
    let current = window_rect(hwnd);
    let Some((_screen, rw)) = plan_rewrite(hwnd, current, pos.x, pos.y, pos.cx, pos.cy, pos.flags)
    else {
        return;
    };
    if matches!(rw.kind, Kind::Center { .. }) {
        restore_transitions(hwnd);
    }
    pos.x = rw.x;
    pos.y = rw.y;
    pos.cx = rw.cx;
    pos.cy = rw.cy;
    pos.flags = rw.flags;
    set_kind(hwnd, rw.kind);
}

/// Cuts the window to its card once its new size is applied.
pub fn on_pos_changed(hwnd: HWND) {
    match kind(hwnd) {
        Some(Kind::Banner { shaped }) => ensure_banner(hwnd, Some(shaped)),
        _ => ensure_card(hwnd),
    }
}

fn should_skip_pos_changing(flags: SET_WINDOW_POS_FLAGS, cx: i32, cy: i32) -> bool {
    !flags.contains(SWP_NOSIZE) && cx == 0 && cy == 0
}

fn proposed_rect(
    current: RECT,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: SET_WINDOW_POS_FLAGS,
) -> (RECT, bool) {
    let size_given = !flags.contains(SWP_NOSIZE);
    let (px, py) = if flags.contains(SWP_NOMOVE) {
        (current.left, current.top)
    } else {
        (x, y)
    };
    let (w, h) = if size_given {
        (cx, cy)
    } else {
        (current.right - current.left, current.bottom - current.top)
    };
    (
        RECT {
            left: px,
            top: py,
            right: px + w,
            bottom: py + h,
        },
        size_given,
    )
}

#[allow(clippy::too_many_arguments)]
fn compute_pos_rewrite(
    current: RECT,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: SET_WINDOW_POS_FLAGS,
    existing_kind: Option<Kind>,
    source_monitor_height: i32,
    source_work: RECT,
    source_card: RECT,
    center_card: RECT,
    center_target: Option<(i32, i32)>,
    banner_top: i32,
    bottom_zone: i32,
    right_margin: i32,
) -> Option<PosRewrite> {
    if should_skip_pos_changing(flags, cx, cy) {
        return None;
    }

    let (proposed, size_given) = proposed_rect(current, x, y, cx, cy, flags);
    let (w, h) = (
        proposed.right - proposed.left,
        proposed.bottom - proposed.top,
    );
    let (source_card_w, source_card_h) = (
        source_card.right - source_card.left,
        source_card.bottom - source_card.top,
    );
    let (card_w, card_h) = (
        center_card.right - center_card.left,
        center_card.bottom - center_card.top,
    );
    let is_center = matches!(existing_kind, Some(Kind::Center { .. }))
        || h >= source_monitor_height * 6 / 10
        || (w, h) == (source_card_w, source_card_h)
        || (w, h) == (card_w, card_h);

    if is_center {
        if flags.contains(SWP_HIDEWINDOW)
            && flags.contains(SWP_NOMOVE)
            && flags.contains(SWP_NOSIZE)
        {
            return None;
        }
        // A zero width is the shell collapsing the window: keep that.
        let collapsing = if size_given { cx == 0 } else { w == 0 };
        let mut out_flags = flags & !SWP_NOMOVE;
        let (out_cx, out_cy, shape_center) = if collapsing {
            (cx, if size_given { card_h } else { cy }, None)
        } else {
            out_flags &= !SWP_NOSIZE;
            (card_w, card_h, Some((card_w, card_h)))
        };
        let target = if flags.contains(SWP_HIDEWINDOW) {
            None
        } else {
            center_target
        };
        return Some(PosRewrite {
            x: center_card.left,
            y: center_card.top,
            cx: out_cx,
            cy: out_cy,
            flags: out_flags,
            kind: Kind::Center { target },
            shape_center,
        });
    }

    if h <= 0 || h >= source_monitor_height / 2 {
        return None;
    }

    let target_y = reposition_bottom_right_banner(
        proposed,
        source_work,
        banner_top,
        bottom_zone,
        right_margin,
    )?;
    let next_kind = match existing_kind {
        Some(banner @ Kind::Banner { .. }) => banner,
        _ => Kind::Banner { shaped: (0, 0) },
    };
    Some(PosRewrite {
        x: proposed.left,
        y: target_y,
        cx,
        cy,
        flags: flags & !SWP_NOMOVE,
        kind: next_kind,
        shape_center: None,
    })
}

fn plan_rewrite(
    hwnd: HWND,
    current: RECT,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: SET_WINDOW_POS_FLAGS,
) -> Option<(Screen, PosRewrite)> {
    let existing = kind(hwnd);
    if flags.contains(SWP_HIDEWINDOW) && matches!(existing, Some(Kind::Center { .. })) {
        on_hide(hwnd);
    }

    let (proposed, _) = proposed_rect(current, x, y, cx, cy, flags);
    let (w, h) = (
        proposed.right - proposed.left,
        proposed.bottom - proposed.top,
    );
    let source_screen = if w == 0 || h == 0 {
        Screen::for_window(hwnd).or_else(|| Screen::for_rect(&proposed))
    } else {
        Screen::for_rect(&proposed)
    }?;

    let existing_target = match existing {
        Some(Kind::Center { target }) => target,
        _ => None,
    };
    let center_target = if flags.contains(SWP_HIDEWINDOW) {
        None
    } else {
        super::fresh_target_monitor_point().or(existing_target)
    };
    let target_screen = center_target.and_then(|(px, py)| Screen::for_point(px, py));
    let source_card = source_screen.card_rect();
    let center_card = target_screen
        .as_ref()
        .map_or(source_card, Screen::card_rect);

    let rewrite = compute_pos_rewrite(
        current,
        x,
        y,
        cx,
        cy,
        flags,
        existing,
        source_screen.monitor_height(),
        source_screen.work,
        source_card,
        center_card,
        center_target,
        source_screen.banner_top(),
        source_screen.scale(BANNER_BOTTOM_ZONE),
        source_screen.scale(BANNER_RIGHT_MARGIN),
    )?;
    let out_screen = if matches!(rewrite.kind, Kind::Center { .. }) {
        target_screen.unwrap_or(source_screen)
    } else {
        source_screen
    };
    Some((out_screen, rewrite))
}

/// Returns the target `top` under the top bar for a banner/flyout currently proposed in the
/// bottom-right of `work`, or `None` if it is not in the bottom-right region.
fn reposition_bottom_right_banner(
    proposed: RECT,
    work: RECT,
    banner_top: i32,
    bottom_zone: i32,
    right_margin: i32,
) -> Option<i32> {
    let height = proposed.bottom - proposed.top;
    if height <= 0 {
        return None;
    }
    let at_right = proposed.right >= work.right - right_margin;
    let work_mid_y = work.top + (work.bottom - work.top) / 2;
    let in_bottom_region =
        proposed.bottom >= work.bottom - bottom_zone || proposed.top >= work_mid_y;
    if !(at_right && in_bottom_region) {
        return None;
    }
    let offset = (work.bottom - proposed.bottom).max(0);
    let target_y = if offset <= bottom_zone {
        banner_top
    } else {
        (banner_top + offset).min(work.bottom - height)
    };
    Some(target_y)
}

fn ensure_banner(hwnd: HWND, current_shaped: Option<(i32, i32)>) {
    let Some(screen) = Screen::for_window(hwnd) else {
        return;
    };
    let mut r = window_rect(hwnd);
    if let Some(target_y) = reposition_bottom_right_banner(
        r,
        screen.work,
        screen.banner_top(),
        screen.scale(BANNER_BOTTOM_ZONE),
        screen.scale(BANNER_RIGHT_MARGIN),
    ) && r.top != target_y
    {
        if kind(hwnd).is_none() {
            set_kind(
                hwnd,
                Kind::Banner {
                    shaped: current_shaped.unwrap_or((0, 0)),
                },
            );
        }
        unsafe {
            let _ = iat_hook::call_real_set_window_pos(
                hwnd,
                HWND::default(),
                r.left,
                target_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        r = window_rect(hwnd);
    }

    let size = (r.right - r.left, r.bottom - r.top);
    if size.0 <= 0 || size.1 <= 0 {
        return;
    }
    let mut bounds = RECT::default();
    let has_rgn = unsafe { GetWindowRgnBox(hwnd, &mut bounds) } != RGN_ERROR;
    if current_shaped == Some(size) && has_rgn {
        return;
    }

    let (side, top, bottom) = (
        screen.scale(BANNER_SIDE),
        screen.scale(BANNER_TOP),
        screen.scale(BANNER_BOTTOM),
    );
    let region = card_region(
        side,
        top,
        size.0 - 2 * side,
        size.1 - top - bottom,
        screen.scale(BANNER_RADIUS),
    );
    unsafe { SetWindowRgn(hwnd, Some(region), true) };
    set_kind(hwnd, Kind::Banner { shaped: size });
}

/// Makes the center's window the card if it is at the shell's full height, and gives a card-sized
/// window the card's shape if it has none. The shell keeps the window's size from one opening to
/// the next, so this also runs when the component attaches, not only on resizes.
fn ensure_card(hwnd: HWND) {
    let Some(source_screen) = Screen::for_window(hwnd) else {
        return;
    };
    let r = window_rect(hwnd);
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let source_card = source_screen.card_rect();
    let (source_card_w, source_card_h) = (
        source_card.right - source_card.left,
        source_card.bottom - source_card.top,
    );
    let existing = kind(hwnd);
    let existing_target = match existing {
        Some(Kind::Center { target }) => target,
        _ => None,
    };

    let is_center = matches!(existing, Some(Kind::Center { .. }))
        || h >= source_screen.monitor_height() * 6 / 10
        || (w, h) == (source_card_w, source_card_h);

    if is_center {
        let target = super::fresh_target_monitor_point().or(existing_target);
        let screen = target
            .and_then(|(px, py)| Screen::for_point(px, py))
            .unwrap_or(source_screen);
        let card = screen.card_rect();
        let (card_w, card_h) = (card.right - card.left, card.bottom - card.top);

        restore_transitions(hwnd);
        set_kind(hwnd, Kind::Center { target });
        if w > 0 && h > 0 {
            if (r.left, r.top, w, h) != (card.left, card.top, card_w, card_h) {
                unsafe {
                    let _ = iat_hook::call_real_set_window_pos(
                        hwnd,
                        HWND::default(),
                        card.left,
                        card.top,
                        card_w,
                        card_h,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            ensure_center_region(hwnd, card_w, card_h, screen.scale(CARD_RADIUS));
        }
        return;
    }

    if let Some(Kind::Banner { shaped }) = existing {
        ensure_banner(hwnd, Some(shaped));
        return;
    }

    if h > 0
        && h < source_screen.monitor_height() / 2
        && reposition_bottom_right_banner(
            r,
            source_screen.work,
            source_screen.banner_top(),
            source_screen.scale(BANNER_BOTTOM_ZONE),
            source_screen.scale(BANNER_RIGHT_MARGIN),
        )
        .is_some()
    {
        ensure_banner(hwnd, None);
    }
}

fn ensure_center_region(hwnd: HWND, card_w: i32, card_h: i32, radius: i32) {
    let mut bounds = RECT::default();
    let shaped = unsafe { GetWindowRgnBox(hwnd, &mut bounds) } != RGN_ERROR;
    let expected = RECT {
        left: 0,
        top: 0,
        right: card_w,
        bottom: card_h,
    };
    if !shaped || bounds != expected {
        let region = card_region(0, 0, card_w, card_h, radius);
        unsafe { SetWindowRgn(hwnd, Some(region), true) };
    }
}

/// Keeps Windows' native slide transitions enabled for the notification center window.
fn restore_transitions(hwnd: HWND) {
    let disabled = BOOL::from(false);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            &disabled as *const BOOL as *const _,
            size_of::<BOOL>() as u32,
        );
    }
}

fn kind(hwnd: HWND) -> Option<Kind> {
    KINDS
        .lock()
        .ok()
        .and_then(|kinds| kinds.get(&(hwnd.0 as isize)).copied())
}

fn set_kind(hwnd: HWND, kind: Kind) {
    if let Ok(mut kinds) = KINDS.lock() {
        kinds.insert(hwnd.0 as isize, kind);
    }
}

pub(super) fn scale_for_dpi(value: i32, dpi: u32) -> i32 {
    (value * dpi as i32 + 48) / 96
}

/// The center's card rectangle at the right of `work`, under the top bar, scaled by `dpi`.
pub(super) fn card_rect_for_work(work: RECT, dpi: u32) -> RECT {
    let (w, h, gap) = (
        scale_for_dpi(CARD_WIDTH, dpi),
        scale_for_dpi(CARD_HEIGHT, dpi),
        scale_for_dpi(CARD_GAP, dpi),
    );
    let left = work.right - gap - w;
    let top = work.top + gap;
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

fn window_rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rect);
    }
    rect
}

/// The window shape of a card at (x, y) of size w × h with corners of radius r, built row by row
/// so all four corners are exact mirrors (`CreateRoundRectRgn` is off by one on two sides).
fn card_region(x: i32, y: i32, w: i32, h: i32, r: i32) -> HRGN {
    unsafe {
        let region = CreateRectRgn(x, y, x + w, y + h);
        for row in 0..r {
            // distance from the corner's centre to the row's outer edge
            let dy = (r - row) as f64;
            let inside = ((r * r) as f64 - dy * dy).max(0.0).sqrt();
            let cut = (r as f64 - inside).ceil() as i32;
            if cut <= 0 {
                continue;
            }
            for yy in [y + row, y + h - 1 - row] {
                let left = CreateRectRgn(x, yy, x + cut, yy + 1);
                let right = CreateRectRgn(x + w - cut, yy, x + w, yy + 1);
                CombineRgn(Some(region), Some(region), Some(left), RGN_DIFF);
                CombineRgn(Some(region), Some(region), Some(right), RGN_DIFF);
                let _ = DeleteObject(left.into());
                let _ = DeleteObject(right.into());
            }
        }
        region
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{
        SWP_ASYNCWINDOWPOS, SWP_NOSENDCHANGING, SWP_SHOWWINDOW,
    };

    use super::*;

    const WORK: RECT = RECT {
        left: 0,
        top: 28,
        right: 1920,
        bottom: 1080,
    };
    const CARD: RECT = RECT {
        left: 1920 - CARD_GAP - CARD_WIDTH,
        top: 28 + CARD_GAP,
        right: 1920 - CARD_GAP,
        bottom: 28 + CARD_GAP + CARD_HEIGHT,
    };
    const BANNER_TOP_POS: i32 = 28 + CARD_GAP - BANNER_TOP;
    const BOTTOM_ZONE: i32 = 80;
    const RIGHT_MARGIN: i32 = 32;
    const MONITOR_HEIGHT: i32 = 1080;

    #[test]
    fn repositions_primary_banner_at_bottom_right() {
        let proposed = RECT {
            left: 1500,
            top: 880,
            right: 1920,
            bottom: 1068,
        };
        assert_eq!(
            reposition_bottom_right_banner(
                proposed,
                WORK,
                BANNER_TOP_POS,
                BOTTOM_ZONE,
                RIGHT_MARGIN
            ),
            Some(BANNER_TOP_POS)
        );
    }

    #[test]
    fn repositions_stacked_banner_in_bottom_half_keeping_offset() {
        let proposed = RECT {
            left: 1500,
            top: 700,
            right: 1920,
            bottom: 868,
        };
        assert_eq!(
            reposition_bottom_right_banner(
                proposed,
                WORK,
                BANNER_TOP_POS,
                BOTTOM_ZONE,
                RIGHT_MARGIN
            ),
            Some(BANNER_TOP_POS + (1080 - 868))
        );
    }

    #[test]
    fn repositions_slightly_inset_right_edge_banner() {
        let proposed = RECT {
            left: 1480,
            top: 880,
            right: 1900,
            bottom: 1068,
        };
        assert_eq!(
            reposition_bottom_right_banner(
                proposed,
                WORK,
                BANNER_TOP_POS,
                BOTTOM_ZONE,
                RIGHT_MARGIN
            ),
            Some(BANNER_TOP_POS)
        );
    }

    #[test]
    fn ignores_banner_already_at_top_right_or_on_left() {
        let already_top = RECT {
            left: 1500,
            top: BANNER_TOP_POS,
            right: 1920,
            bottom: BANNER_TOP_POS + 188,
        };
        assert_eq!(
            reposition_bottom_right_banner(
                already_top,
                WORK,
                BANNER_TOP_POS,
                BOTTOM_ZONE,
                RIGHT_MARGIN
            ),
            None
        );

        let left_side = RECT {
            left: 0,
            top: 880,
            right: 420,
            bottom: 1068,
        };
        assert_eq!(
            reposition_bottom_right_banner(
                left_side,
                WORK,
                BANNER_TOP_POS,
                BOTTOM_ZONE,
                RIGHT_MARGIN
            ),
            None
        );
    }

    #[test]
    fn skips_pos_changing_only_for_zero_sized_updates() {
        assert!(should_skip_pos_changing(SET_WINDOW_POS_FLAGS(0), 0, 0));
        assert!(!should_skip_pos_changing(SWP_NOSIZE, 0, 0));
        assert!(!should_skip_pos_changing(SWP_HIDEWINDOW, 400, 188));
        assert!(!should_skip_pos_changing(SWP_HIDEWINDOW | SWP_NOSIZE, 0, 0));
    }

    #[test]
    fn rewrites_full_height_center_open_with_nosendchanging() {
        let flags = SWP_NOSENDCHANGING | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS | SWP_NOMOVE;
        let rw = compute_pos_rewrite(
            RECT::default(),
            0,
            0,
            CARD_WIDTH,
            MONITOR_HEIGHT,
            flags,
            None,
            MONITOR_HEIGHT,
            WORK,
            CARD,
            CARD,
            None,
            BANNER_TOP_POS,
            BOTTOM_ZONE,
            RIGHT_MARGIN,
        )
        .expect("center open must be rewritten");

        assert_eq!(
            (rw.x, rw.y, rw.cx, rw.cy),
            (CARD.left, CARD.top, CARD_WIDTH, CARD_HEIGHT)
        );
        assert!(
            rw.flags
                .contains(SWP_NOSENDCHANGING | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS)
        );
        assert!(!rw.flags.contains(SWP_NOMOVE | SWP_NOSIZE));
        assert_eq!(rw.kind, Kind::Center { target: None });
        assert_eq!(rw.shape_center, Some((CARD_WIDTH, CARD_HEIGHT)));
    }

    #[test]
    fn routes_center_to_secondary_monitor_card_and_leaves_banners_on_source() {
        let secondary_work = RECT {
            left: 1920,
            top: 28,
            right: 3840,
            bottom: 1080,
        };
        let secondary_card = card_rect_for_work(secondary_work, 144);
        let secondary_w = secondary_card.right - secondary_card.left;
        let secondary_h = secondary_card.bottom - secondary_card.top;

        // Windows proposes full-height Action Center on Monitor 1 (1080p); target is Monitor 2 (150% DPI).
        let center_rw = compute_pos_rewrite(
            RECT::default(),
            1524,
            0,
            CARD_WIDTH,
            MONITOR_HEIGHT,
            SWP_NOSENDCHANGING | SWP_SHOWWINDOW,
            None,
            MONITOR_HEIGHT,
            WORK,
            CARD,
            secondary_card,
            Some((2880, 540)),
            BANNER_TOP_POS,
            BOTTOM_ZONE,
            RIGHT_MARGIN,
        )
        .expect("center must move to targeted secondary monitor");
        assert_eq!(
            (center_rw.x, center_rw.y, center_rw.cx, center_rw.cy),
            (
                secondary_card.left,
                secondary_card.top,
                secondary_w,
                secondary_h
            )
        );
        assert_eq!(
            center_rw.kind,
            Kind::Center {
                target: Some((2880, 540))
            }
        );

        // A toast banner on Monitor 1 must NOT be moved to Monitor 2 even while target is set.
        let banner_rw = compute_pos_rewrite(
            RECT::default(),
            1500,
            880,
            420,
            188,
            SWP_NOSENDCHANGING | SWP_NOACTIVATE,
            None,
            MONITOR_HEIGHT,
            WORK,
            CARD,
            secondary_card,
            Some((2880, 540)),
            BANNER_TOP_POS,
            BOTTOM_ZONE,
            RIGHT_MARGIN,
        )
        .expect("banner must stay on source monitor");
        assert_eq!(banner_rw.x, 1500);
        assert_eq!(banner_rw.y, BANNER_TOP_POS);
        assert_eq!(banner_rw.kind, Kind::Banner { shaped: (0, 0) });
    }

    #[test]
    fn keeps_zero_width_on_center_collapse_without_shaping() {
        let rw = compute_pos_rewrite(
            CARD,
            1524,
            0,
            0,
            MONITOR_HEIGHT,
            SWP_NOSENDCHANGING | SWP_NOACTIVATE,
            Some(Kind::Center { target: None }),
            MONITOR_HEIGHT,
            WORK,
            CARD,
            CARD,
            None,
            BANNER_TOP_POS,
            BOTTOM_ZONE,
            RIGHT_MARGIN,
        )
        .expect("center collapse must keep card Y and height");

        assert_eq!(
            (rw.x, rw.y, rw.cx, rw.cy),
            (CARD.left, CARD.top, 0, CARD_HEIGHT)
        );
        assert_eq!(rw.shape_center, None);
    }

    #[test]
    fn ignores_pure_hide_for_center() {
        let rw = compute_pos_rewrite(
            CARD,
            0,
            0,
            0,
            0,
            SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            Some(Kind::Center { target: None }),
            MONITOR_HEIGHT,
            WORK,
            CARD,
            CARD,
            None,
            BANNER_TOP_POS,
            BOTTOM_ZONE,
            RIGHT_MARGIN,
        );
        assert!(rw.is_none());
    }

    #[test]
    fn rewrites_warm_center_reopen_with_nosize() {
        let rw = compute_pos_rewrite(
            RECT {
                left: 1524,
                top: 0,
                right: 1920,
                bottom: MONITOR_HEIGHT,
            },
            1524,
            0,
            0,
            0,
            SWP_NOSIZE | SWP_SHOWWINDOW | SWP_NOSENDCHANGING,
            Some(Kind::Center { target: None }),
            MONITOR_HEIGHT,
            WORK,
            CARD,
            CARD,
            None,
            BANNER_TOP_POS,
            BOTTOM_ZONE,
            RIGHT_MARGIN,
        )
        .expect("warm center reopen must force card size and shape");

        assert_eq!(
            (rw.x, rw.y, rw.cx, rw.cy),
            (CARD.left, CARD.top, CARD_WIDTH, CARD_HEIGHT)
        );
        assert!(!rw.flags.contains(SWP_NOMOVE | SWP_NOSIZE));
        assert_eq!(rw.shape_center, Some((CARD_WIDTH, CARD_HEIGHT)));
    }

    #[test]
    fn rewrites_bottom_right_banner_even_with_nosendchanging_or_hidewindow() {
        for extra in [SWP_NOSENDCHANGING, SWP_HIDEWINDOW] {
            let rw = compute_pos_rewrite(
                RECT::default(),
                1500,
                880,
                420,
                188,
                extra | SWP_NOACTIVATE,
                None,
                MONITOR_HEIGHT,
                WORK,
                CARD,
                CARD,
                None,
                BANNER_TOP_POS,
                BOTTOM_ZONE,
                RIGHT_MARGIN,
            )
            .expect("bottom-right banner must move to top-right");

            assert_eq!(rw.x, 1500);
            assert_eq!(rw.y, BANNER_TOP_POS);
            assert!(!rw.flags.contains(SWP_NOMOVE));
            assert_eq!(rw.kind, Kind::Banner { shaped: (0, 0) });
            assert_eq!(rw.shape_center, None);
        }
    }
}
