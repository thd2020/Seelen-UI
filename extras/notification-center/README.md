> Updated 2026-12-02: When Windows handles notifications, the top-bar bell count now follows Windows' own unseen count
> (`WNF_SHEL_NOTIFICATIONS`) so stale database rows that Windows hides never leave a phantom badge, and desktop apps
> that only blink their tray icon instead of sending Windows toasts (such as WeChat and WeCom) are bridged into native
> Windows notifications and Action Center cards with click-to-open activation.
>
> Updated 2026-12-01: Seelen now also hooks `DwmpTransitionWindowWithRects` (`dwmapi` ordinal `#141`) inside
> `explorer.exe`'s `twinui.pcshell.dll` alongside `SetWindowPos` in `ShellExperienceHost.exe` so the Action Center
> slides in smoothly as a fixed `396 × 560` card from the screen edge instead of shrinking from full height; the bell
> opens via `ms-actioncenter:` and closes with `Escape`.
>
> Updated 2026-11-13: Seelen UI does all of this itself now. Windhawk, its two mods, `CenterPlacer.exe` and the scripts
> are no longer used; see "Moving from the Windhawk setup" below.

# Windows' notification center in Seelen's style

With Seelen's notification popups turned off, this fork leaves notifications to Windows, so banners, the notification
center and clicks all work natively: a click opens the exact chat or page, for every app. On Windows 10, Seelen then
makes Windows' notification center and banners look and sit like part of Seelen:

- The center is a compact frosted card (396 × 560 at 100% scale) right under the top bar, without the quick-action
  tiles, since Seelen's own quick settings replace them. It opens and closes without a zoom.
- Notifications are rounded cards with their app's icon and name on top, Android-style. Apps the active theme has a
  small icon for show that icon instead of their logo, and Windows' default app icon fills in when neither is available.
  Conversation headers are hidden, and matching cards in the same app group show once at a time (dismissing one may
  reveal the next copy, since Windows' notifications stay as they are).
- Settings and clear-all are round icon buttons (gear and broom).
- Banners appear under the top bar as the same rounded card, with the theme icon too.

## How it works

The code lives in the app itself:

- `src/hook_dll/src/notification_center/` is a component of `sluhk.dll` that runs inside both the notification host
  (`ShellExperienceHost.exe`, on each window's UI thread) and `explorer.exe` (`Shell_TrayWnd`'s UI thread). Inside
  `ShellExperienceHost.exe`, it intercepts `SetWindowPos` via IAT hooks (covering `SWP_NOSENDCHANGING` calls) and
  `WM_WINDOWPOSCHANGING` to keep the center at card size with its rounded region and move banners under the top bar,
  while restyling the XAML (`style.rs` has the rules that used to be `styles.txt`; `cards.rs` the per-card rows). Inside
  `explorer.exe`, `explorer_transition.rs` patches `twinui.pcshell.dll`'s delay-load import of `dwmapi` ordinal `#141`
  (`DwmpTransitionWindowWithRects`) so DWM's `CSlideInCharm` storyboard animates the `396 × 560` card sliding from the
  screen edge instead of shrinking from full monitor height.
- `src/background/system_modules/native_notification_center/` loads the component into both `ShellExperienceHost.exe`
  (copying `sluhk.dll` into the host's `LocalState`, hooking host window threads, and copying the active theme's small
  icons from `tray-icons/apps.json`) and `explorer.exe` (`Shell_TrayWnd`).
- The component pins itself in each host process and checks Seelen UI's PID on `explorer.exe` transitions so it fails
  open if Seelen exits. Turning Seelen's notification popups back on detaches the `explorer.exe` hook cleanly and
  restarts `ShellExperienceHost.exe`, giving Windows' center its own look back.

It is on whenever Seelen's notification popups are off, on Windows 10 only (Windows 11's center is a different one).

## The top-bar bell

The bell opens Windows' center via `ms-actioncenter:` and closes an open center with `Escape`. Use an inline toolbar
item with the `Notifications` scope:

```yaml
badge: "return count > 0 ? count : null"
onClick: "invoke(SeelenCommand.ToggleNativeNotificationCenter)"
```

A click elsewhere closes the open center just before the click lands; a bell click right after that leaves it closed.

## Moving from the Windhawk setup

1. In Windhawk, remove the "Windows 11 Notification Center Styler" and "Seelen notification cards" mods (or quit
   Windhawk), and remove the `windhawk.exe -tray-only` and `CenterPlacer.exe` shortcuts from the Startup folder.
2. Change the bell's `onClick` from `open("seelen-center:toggle")` to the one above, then remove the link: `Remove-Item
   HKCU:\Software\Classes\seelen-center -Recurse`.
3. Sign out and in (or end `ShellExperienceHost.exe` in Task Manager), so the host starts without the old mods.

The old `LocalState\seelen-icons` folder is reused: Seelen replaces its PNG files with the theme's icons.

Known limit: Windows 10 draws a faint one-pixel line just outside the left edge of the center's window (the shell's own
decoration for edge panels, outside the window and its XAML). It runs straight along the card's left side for the card's
full height, so it doesn't follow the rounded corners.
