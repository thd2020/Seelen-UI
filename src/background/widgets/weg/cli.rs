use std::{collections::HashSet, path::Path};

pub use slu_ipc::commands::WegCli;
use slu_ipc::commands::WegCommand;

use seelen_core::{
    state::{WegItem, WegItemData},
    system_state::{SysTrayIcon, SystrayIconAction, UserAppWindow},
};

use crate::{
    error::Result,
    platform::{
        shell,
        window::{Window, WindowState},
    },
    state::WEG_ITEMS_MANAGER,
    system_modules::{apps::UserAppsManager, system_tray::SystemTrayManager},
};

/// Executables whose non-blinking tray icons do not restore a main window on left-click
/// (Windows shell tray icons, browser background-app menus, or apps requiring double-click).
const NON_RESTORABLE_TRAY_EXES: &[&str] = &[
    "explorer.exe",
    "chrome.exe",
    "msedge.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "outlook.exe",
    "taskmgr.exe",
];

/// Mirrors `getWindowsForItem` from the frontend (`windows.ts`).
///
/// Grouping rules:
///   1. Window has a umid  → matched only by exact umid equality. Path is not used.
///      If no item has that umid, a new item will be created for it.
///   2. Window has no umid → matched by exact path (item.relaunch.command or item.path).
///
/// note: on update of this function check src\ui\react\weg\modules\shared\state\windows.ts both should work the same
fn get_windows_for_item<'a>(
    item: &WegItemData,
    interactables: &'a [UserAppWindow],
) -> Vec<&'a UserAppWindow> {
    let item_command = item.relaunch.as_ref().map(|r| r.command.to_lowercase());
    let item_path = item.path.to_string_lossy().to_lowercase();

    interactables
        .iter()
        .filter(|w| {
            if let Some(w_umid) = w.umid.as_deref() {
                return item
                    .umid
                    .as_deref()
                    .is_some_and(|item_umid| item_umid.eq_ignore_ascii_case(w_umid));
            }

            let win_path = w
                .process
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().to_lowercase())
                .unwrap_or_default();

            if win_path.is_empty() {
                return false;
            }

            item_command.as_deref() == Some(win_path.as_str()) || item_path == win_path
        })
        .collect()
}

pub fn process(cmd: WegCli) -> Result<()> {
    #[allow(irrefutable_let_patterns)]
    if let WegCommand::ForegroundOrRunApp { index } = cmd.subcommand {
        let weg_items = WEG_ITEMS_MANAGER.get();

        let all_items: Vec<&WegItem> = weg_items
            .left
            .iter()
            .chain(weg_items.center.iter())
            .chain(weg_items.right.iter())
            .filter(|item| matches!(item, WegItem::AppOrFile(_)))
            .collect();

        if all_items.len() <= index {
            return Ok(());
        }

        let WegItem::AppOrFile(inner_data) = all_items[index] else {
            return Ok(());
        };

        let interactables = UserAppsManager::instance().interactable_windows.to_vec();
        let windows = get_windows_for_item(inner_data, &interactables);

        if windows.is_empty() {
            let tray_icons = SystemTrayManager::instance().icons();
            let shortcut_target = shell::shortcut_target(&inner_data.path);
            if let Some(icon) =
                find_restorable_tray_icon(inner_data, &tray_icons, shortcut_target.as_deref())
                && SystemTrayManager::instance()
                    .send_action(&icon.session_id, &SystrayIconAction::LeftClick)
                    .is_ok()
            {
                return Ok(());
            }

            let command = inner_data
                .relaunch
                .as_ref()
                .map(|r| r.command.clone())
                .unwrap_or_else(|| inner_data.path.to_string_lossy().to_string());
            let args = inner_data
                .relaunch
                .as_ref()
                .and_then(|r| r.args.as_ref())
                .map(|a| a.to_string());
            let working_dir = inner_data
                .relaunch
                .as_ref()
                .and_then(|r| r.working_dir.clone());
            shell::execute(&command, args.as_deref(), working_dir.as_deref(), false)?;
        } else {
            let focused = windows
                .iter()
                .find(|w| Window::from(w.id.handle).is_focused());
            if let Some(w) = focused {
                Window::from(w.id.handle).set_state_async(WindowState::Minimized)?;
            } else if let Some(w) = windows.first() {
                let window = Window::from(w.id.handle);
                if window.is_window() {
                    window.unminimize()?;
                    window.focus()?;
                }
            }
        }
    }
    Ok(())
}

/// Mirrors `matchRestorableTrayIcon` from `src/ui/svelte/weg/state/trayBlink.ts`.
fn find_restorable_tray_icon<'a>(
    item: &WegItemData,
    icons: &'a [SysTrayIcon],
    resolved_target_path: Option<&Path>,
) -> Option<&'a SysTrayIcon> {
    let candidates = collect_tray_candidates(item, resolved_target_path);
    if candidates.is_empty() {
        return None;
    }

    if let Some(blinking) = icons.iter().find(|icon| {
        icon.is_blinking
            && is_operable_tray_icon(icon)
            && candidates.contains(&icon.executable_path.to_string_lossy().trim().to_lowercase())
    }) {
        return Some(blinking);
    }

    if is_packaged_app_item(item) {
        return None;
    }

    icons.iter().find(|icon| {
        if !icon.is_visible || !is_operable_tray_icon(icon) {
            return false;
        }
        let exe = icon.executable_path.to_string_lossy().trim().to_lowercase();
        !NON_RESTORABLE_TRAY_EXES.contains(&exe_base_name(&exe)) && candidates.contains(&exe)
    })
}

fn collect_tray_candidates(
    item: &WegItemData,
    resolved_target_path: Option<&Path>,
) -> HashSet<String> {
    let mut candidates = HashSet::new();
    let mut add = |value: &str| {
        let normalized = value.trim().to_lowercase();
        if !normalized.is_empty() {
            candidates.insert(normalized);
        }
    };
    add(&item.path.to_string_lossy());
    if let Some(relaunch) = &item.relaunch {
        add(&relaunch.command);
    }
    if let Some(target) = resolved_target_path {
        add(&target.to_string_lossy());
    }
    candidates
}

fn is_operable_tray_icon(icon: &SysTrayIcon) -> bool {
    icon.window_handle.is_some() && icon.uid.is_some() && icon.callback_message.is_some()
}

fn is_packaged_app_item(item: &WegItemData) -> bool {
    let path_lower = item.path.to_string_lossy().trim().to_lowercase();
    if path_lower.contains("\\windowsapps\\") || path_lower.contains("/windowsapps/") {
        return true;
    }
    item.relaunch.is_none() && item.umid.as_deref().is_some_and(|umid| umid.contains('!'))
}

fn exe_base_name(path_lower: &str) -> &str {
    path_lower.rsplit(['\\', '/']).next().unwrap_or(path_lower)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use seelen_core::system_state::WindowIdentity;

    use super::*;

    fn make_item(path: &str, umid: Option<&str>) -> WegItemData {
        WegItemData {
            id: uuid::Uuid::new_v4(),
            display_name: "App".to_string(),
            umid: umid.map(str::to_string),
            path: PathBuf::from(path),
            pinned: true,
            prevent_pinning: false,
            relaunch: None,
        }
    }

    fn make_icon(session_id: &str, exe: &str, is_visible: bool, is_blinking: bool) -> SysTrayIcon {
        SysTrayIcon {
            session_id: session_id.to_string(),
            key: None,
            executable_path: PathBuf::from(exe),
            uid: Some(0),
            window_handle: Some(WindowIdentity {
                handle: 0x100,
                pid: 42,
                process_created_at: 1,
            }),
            guid: None,
            tooltip: String::new(),
            icon_handle: None,
            icon_path: None,
            icon_image_hash: None,
            is_glyph: false,
            callback_message: Some(33669),
            version: Some(4),
            is_visible,
            is_promoted: true,
            is_blinking,
        }
    }

    #[test]
    fn restores_non_blinking_live_tray_icon_for_desktop_apps() {
        let weixin = make_item(r"C:\Program Files\Tencent\Weixin\Weixin.exe", None);
        let qq = make_item(r"C:\Program Files\Tencent\QQNT\QQ.exe", Some("QQ"));
        let icons = vec![
            make_icon(
                "weixin_0",
                r"c:\program files\tencent\weixin\weixin.exe",
                true,
                false,
            ),
            make_icon("qq_3", r"C:\Program Files\Tencent\QQNT\QQ.exe", true, false),
        ];

        assert_eq!(
            find_restorable_tray_icon(&weixin, &icons, None).map(|i| i.session_id.as_str()),
            Some("weixin_0")
        );
        assert_eq!(
            find_restorable_tray_icon(&qq, &icons, None).map(|i| i.session_id.as_str()),
            Some("qq_3")
        );
    }

    #[test]
    fn skips_packaged_apps_shell_and_browsers_for_non_blinking_restore() {
        let claude = make_item(
            r"C:\Program Files\WindowsApps\Claude_5.0_x64__abc\app\Claude.exe",
            Some("Claude_abc!Claude"),
        );
        let explorer = make_item(r"C:\Windows\explorer.exe", None);
        let chrome = make_item(
            r"C:\Users\Alice\AppData\Local\Google\Chrome\Application\chrome.exe",
            Some("Chrome.ABC"),
        );
        let icons = vec![
            make_icon(
                "claude_3",
                r"C:\Program Files\WindowsApps\Claude_5.0_x64__abc\app\Claude.exe",
                true,
                false,
            ),
            make_icon("explorer_501", r"C:\Windows\explorer.exe", true, false),
            make_icon(
                "chrome_1",
                r"C:\Users\Alice\AppData\Local\Google\Chrome\Application\chrome.exe",
                true,
                false,
            ),
        ];

        assert!(find_restorable_tray_icon(&claude, &icons, None).is_none());
        assert!(find_restorable_tray_icon(&explorer, &icons, None).is_none());
        assert!(find_restorable_tray_icon(&chrome, &icons, None).is_none());
    }

    #[test]
    fn resolves_lnk_shortcut_target_and_prefers_blinking_icon() {
        let shortcut = make_item(r"C:\Users\Alice\TaskBar\WeChat.lnk", None);
        let icons = vec![
            make_icon(
                "weixin_idle",
                r"C:\Program Files\Tencent\Weixin\Weixin.exe",
                true,
                false,
            ),
            make_icon(
                "weixin_blink",
                r"C:\Program Files\Tencent\Weixin\Weixin.exe",
                true,
                true,
            ),
        ];
        let target = Path::new(r"C:\Program Files\Tencent\Weixin\Weixin.exe");
        assert_eq!(
            find_restorable_tray_icon(&shortcut, &icons, Some(target))
                .map(|i| i.session_id.as_str()),
            Some("weixin_blink")
        );
    }
}
