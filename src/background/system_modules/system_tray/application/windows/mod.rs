mod blink;
mod toast_bridge;
mod tray_hook_loader;
mod tray_icon;
mod util;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicIsize, Ordering},
    },
};

use seelen_core::system_state::{SysTrayIcon, SystrayIconAction, WindowHandle, WindowIdentity};
use slu_ipc::messages::Win32TrayEvent;
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_READ},
};

use crate::{
    error::Result,
    platform::{
        hook::{HookManager, WindowEvent},
        window::Window,
    },
    system_modules::system_tray::domain::{SystemTrayEvent, SystemTraySystem, TrayIconConfig},
    utils::{
        lock_free::{SyncHashMap, TracedMutex},
        spawn_named_thread,
    },
    windows_api::{
        WindowsApi,
        event_window::{WM_TASKBAR_CREATED, subscribe_to_background_window},
    },
};

use self::{
    tray_hook_loader::TrayHookLoader,
    tray_icon::{CachedTrayIcon, SavedIconImage},
};

/// Settings Explorer keeps for the icons (Windows 11 only), read once to import them.
const NOTIFY_ICON_SETTINGS: &str = "Control Panel\\NotifyIconSettings";

type EventCallback = Box<dyn Fn(SystemTrayEvent) + Send + Sync>;

pub struct WindowsSystemTray {
    state: Arc<TrayState>,
    /// Injects the hook reporting the icons to the service. Dropping it removes the hook.
    loader: Arc<TracedMutex<Option<TrayHookLoader>>>,
    hooked_tray: Arc<AtomicIsize>,
    toast_bridge_tx: Option<crossbeam_channel::Sender<toast_bridge::BridgeMsg>>,
}

impl SystemTraySystem for WindowsSystemTray {
    fn create() -> Self {
        Self {
            state: Arc::new(TrayState {
                icons: SyncHashMap::new(),
                owners: SyncHashMap::new(),
                images: SyncHashMap::new(),
                icon_versions: SyncHashMap::new(),
                persisted_sessions: SyncHashMap::new(),
                on_event: OnceLock::new(),
                blink_tx: OnceLock::new(),
                toast_bridge_tx: OnceLock::new(),
            }),
            loader: Arc::new(TracedMutex::new(None)),
            hooked_tray: Arc::new(AtomicIsize::new(0)),
            toast_bridge_tx: None,
        }
    }

    fn init<F>(&mut self, on_event: F) -> Result<()>
    where
        F: Fn(SystemTrayEvent) + Send + Sync + 'static,
    {
        let _ = self.state.on_event.set(Box::new(on_event));
        self.state.init_version_cache();
        self.state.init_session_cache();
        let bridge_tx = toast_bridge::spawn_toast_bridge(self.state.clone());
        let _ = self.state.toast_bridge_tx.set(bridge_tx.clone());
        self.toast_bridge_tx = Some(bridge_tx);
        let _ = self
            .state
            .blink_tx
            .set(blink::spawn_blink_tracking(self.state.clone()));

        // Explorer drops the icons of dead windows without notifying the
        // hook, so react to the owner window being destroyed instead.
        // Also clear blinking once a window of the icon's app receives focus.
        let state = self.state.clone();
        HookManager::subscribe(move |(event, window)| match event {
            WindowEvent::Destroyed => state.on_window_destroyed(window.handle()),
            WindowEvent::Focused | WindowEvent::Foregrounded => {
                let target = if event == WindowEvent::Foregrounded {
                    Window::get_foregrounded()
                } else {
                    window
                };
                state.on_window_focused(&target);
            }
            _ => {}
        });

        // Re-attach the tray hook whenever Explorer restarts with a new `Shell_TrayWnd`.
        let loader_slot = self.loader.clone();
        let hooked_tray = self.hooked_tray.clone();
        let reattach_state = self.state.clone();
        subscribe_to_background_window(move |msg, _w_param, _l_param| {
            let taskbar_created = WM_TASKBAR_CREATED.load(Ordering::Relaxed);
            if taskbar_created == u32::MAX || msg != taskbar_created {
                return Ok(());
            }

            let Ok(shell_tray) = WindowsApi::find_window(None, None, None, Some("Shell_TrayWnd"))
            else {
                return Ok(());
            };
            let tray_addr = shell_tray.0 as isize;
            if tray_addr == 0 || hooked_tray.load(Ordering::Acquire) == tray_addr {
                return Ok(());
            }
            if hooked_tray.swap(tray_addr, Ordering::AcqRel) == tray_addr {
                return Ok(());
            }

            let loader_slot = loader_slot.clone();
            let hooked_tray = hooked_tray.clone();
            let state = reattach_state.clone();
            spawn_named_thread("Tray Hook Reattach", move || {
                let shell_tray = windows::Win32::Foundation::HWND(tray_addr as _);
                match TrayHookLoader::install(shell_tray) {
                    Ok(new_loader) => {
                        *loader_slot.lock() = Some(new_loader);
                        log::info!(
                            "Reattached system tray hook to new Shell_TrayWnd (0x{tray_addr:x})"
                        );
                        if state.prune_dead_icons() {
                            state.notify_changed();
                        }
                        TrayHookLoader::refresh();
                    }
                    Err(err) => {
                        log::warn!("Failed to reattach system tray hook to 0x{tray_addr:x}: {err}");
                        let _ = hooked_tray.compare_exchange(
                            tray_addr,
                            0,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                    }
                }
            });
            Ok(())
        });

        log::trace!("Creating system tray hook loader");
        let loader = TrayHookLoader::new()?;
        self.hooked_tray
            .store(loader.shell_tray_hwnd(), Ordering::Release);
        *self.loader.lock() = Some(loader);
        Ok(())
    }

    fn handle_hook_event(&self, event: Win32TrayEvent) {
        self.state.handle_event(event);
    }

    fn prune_dead_icons(&self) -> bool {
        self.state.prune_dead_icons()
    }

    fn icons(&self) -> Vec<SysTrayIcon> {
        self.state.icons.values()
    }

    fn send_action(&self, session_id: &str, action: &SystrayIconAction) -> Result<()> {
        self.state.send_action(session_id, action)
    }

    fn legacy_icon_configs(&self) -> Result<Vec<TrayIconConfig>> {
        let settings = RegKey::predef(HKEY_CURRENT_USER).open_subkey(NOTIFY_ICON_SETTINGS)?;
        let order = get_registry_ui_order().unwrap_or_default();

        let mut entries: Vec<RegistryNotifyIcon> = settings
            .enum_keys()
            .flatten()
            .filter_map(|key| read_registry_notify_icon(&settings, &key).ok())
            .collect();
        entries.sort_by_key(|entry| {
            order
                .iter()
                .position(|key| *key == entry.key)
                .unwrap_or(usize::MAX)
        });

        let mut configs: Vec<TrayIconConfig> = Vec::with_capacity(entries.len());
        for entry in entries {
            let Some(key) =
                TrayIconConfig::key_for(&entry.executable_path, entry.icon_uid, entry.icon_guid)
            else {
                continue;
            };
            if configs.iter().any(|config| config.key == key) {
                continue;
            }
            configs.push(TrayIconConfig {
                key,
                is_promoted: entry.is_promoted,
            });
        }
        Ok(configs)
    }
}

impl Drop for WindowsSystemTray {
    fn drop(&mut self) {
        *self.loader.lock() = None;
        if let Some(tx) = self.toast_bridge_tx.take() {
            let _ = tx.send(toast_bridge::BridgeMsg::Shutdown);
        }
    }
}

/// Known icons, shared with the hook subscription.
pub(super) struct TrayState {
    /// Icons by their session id.
    icons: SyncHashMap<String, SysTrayIcon>,
    /// Process that owned each icon's window when it was registered, used to
    /// detect a recycled window handle.
    owners: SyncHashMap<String, u32>,
    /// Icon images already written to disk, by owner (see `image_owner_key`) and `HICON`.
    /// Apps like Task Manager switch between a few hidden icons on every update, so
    /// each `HICON` is converted and written only once.
    images: SyncHashMap<String, HashMap<isize, SavedIconImage>>,
    /// Last known shell protocol version (3 or 4) per `(executable_path, uid)` so icons
    /// discovered mid-session via `NIM_MODIFY` keep their click/menu protocol across restarts.
    icon_versions: SyncHashMap<String, u32>,
    /// Persisted live tray icon metadata so apps that skip `TaskbarCreated` (e.g. Qt6 Weixin 4.x)
    /// stay tracked and clickable across Seelen UI restarts without waiting for a blink/modify.
    persisted_sessions: SyncHashMap<String, CachedTrayIcon>,
    on_event: OnceLock<EventCallback>,
    blink_tx: OnceLock<crossbeam_channel::Sender<blink::BlinkMsg>>,
    toast_bridge_tx: OnceLock<crossbeam_channel::Sender<toast_bridge::BridgeMsg>>,
}

impl TrayState {
    fn notify_blink(&self, msg: blink::BlinkMsg) {
        if let Some(tx) = self.blink_tx.get() {
            let _ = tx.send(msg);
        }
    }

    fn notify_toast_bridge(&self, msg: toast_bridge::BridgeMsg) {
        if let Some(tx) = self.toast_bridge_tx.get() {
            let _ = tx.send(msg);
        }
    }

    fn on_blink_change(&self, change: &blink::BlinkChange) {
        self.set_icon_blinking(&change.session_id, change.blinking);
        if change.from_clear {
            if change.blinking {
                self.notify_toast_bridge(toast_bridge::BridgeMsg::BlinkStarted {
                    session_id: change.session_id.clone(),
                });
            } else {
                self.notify_toast_bridge(toast_bridge::BridgeMsg::BlinkStopped {
                    session_id: change.session_id.clone(),
                    by_user_action: change.by_user_action,
                });
            }
        }
    }

    fn set_icon_blinking(&self, session_id: &str, blinking: bool) {
        let changed = self.icons.with_lock(|icons| {
            let Some(icon) = icons.get_mut(session_id) else {
                return false;
            };
            if icon.is_blinking == blinking {
                return false;
            }
            icon.is_blinking = blinking;
            true
        });
        if changed {
            self.notify_changed();
        }
    }

    fn notify_changed(&self) {
        if let Some(on_event) = self.on_event.get() {
            on_event(SystemTrayEvent::Changed);
        }
    }

    /// Stops blinking on any icon belonging to a newly focused window/app.
    fn on_window_focused(&self, window: &Window) {
        let handle = window.handle();
        if handle == 0 {
            return;
        }
        let blinking: Vec<(String, Option<WindowIdentity>, PathBuf)> =
            self.icons.with_lock(|icons| {
                icons
                    .values()
                    .filter(|icon| icon.is_blinking)
                    .map(|icon| {
                        (
                            icon.session_id.clone(),
                            icon.window_handle,
                            icon.executable_path.clone(),
                        )
                    })
                    .collect()
            });
        if blinking.is_empty() {
            return;
        }
        let pid = window.process_id();
        let mut exe_path: Option<Option<PathBuf>> = None;
        for (session_id, icon_window, icon_exe) in blinking {
            let owner_pid = self.owners.get(&session_id, |owner_pid| *owner_pid);
            let matches_identity =
                icon_matches_window_identity(icon_window, owner_pid, handle, pid);
            let matches_exe = !matches_identity
                && !icon_exe.as_os_str().is_empty()
                && exe_path
                    .get_or_insert_with(|| window.exe_path().ok())
                    .as_ref()
                    .is_some_and(|path| paths_equal_case_insensitive(path, &icon_exe));
            if matches_identity || matches_exe {
                self.notify_blink(blink::BlinkMsg::Stop {
                    id: session_id,
                    by_user_action: false,
                });
            }
        }
    }

    /// Drops the icons owned by a window that was just destroyed.
    fn on_window_destroyed(&self, address: WindowHandle) {
        let mut owns_icon = false;
        let mut blinking_ids = Vec::new();
        self.icons.with_lock(|icons| {
            for icon in icons.values() {
                if icon.window_handle.is_some_and(|w| w.handle == address) {
                    owns_icon = true;
                    if icon.is_blinking {
                        blinking_ids.push(icon.session_id.clone());
                    }
                }
            }
        });
        for id in blinking_ids {
            self.notify_blink(blink::BlinkMsg::Stop {
                id,
                by_user_action: false,
            });
        }
        if owns_icon && self.prune_dead_icons() {
            self.notify_changed();
        }
    }

    /// Handles a tray event reported by the hook.
    fn handle_event(&self, event: Win32TrayEvent) {
        let changed = self.process_event(event).is_some();
        let pruned = self.prune_dead_icons();
        if changed || pruned {
            self.notify_changed();
        }
    }
}

/// Entry of an icon under `NotifyIconSettings`.
struct RegistryNotifyIcon {
    key: String,
    executable_path: PathBuf,
    icon_guid: Option<uuid::Uuid>,
    icon_uid: Option<u32>,
    is_promoted: bool,
}

fn read_registry_notify_icon(settings: &RegKey, key: &str) -> Result<RegistryNotifyIcon> {
    let regkey = settings.open_subkey_with_flags(key, KEY_READ)?;
    let path_with_guid: String = regkey.get_value("ExecutablePath")?;
    Ok(RegistryNotifyIcon {
        key: key.to_string(),
        executable_path: WindowsApi::resolve_guid_path(path_with_guid)?,
        icon_guid: regkey
            .get_value::<String, _>("IconGuid")
            .ok()
            .and_then(|guid| uuid::Uuid::parse_str(&guid).ok()),
        icon_uid: regkey.get_value("UID").ok(),
        is_promoted: regkey
            .get_value::<u32, _>("IsPromoted")
            .is_ok_and(|v| v != 0),
    })
}

/// Seeds missing protocol versions from per-icon `SluVersion` entries stored under
/// `Control Panel\NotifyIconSettings` so running v3/v4 apps stay clickable after an upgrade.
pub(super) fn seed_versions_from_registry(
    versions: &mut HashMap<String, u32>,
    key_for: impl Fn(&std::path::Path, Option<u32>) -> Option<String>,
) -> bool {
    let Ok(settings) =
        RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(NOTIFY_ICON_SETTINGS, KEY_READ)
    else {
        return false;
    };
    let mut changed = false;
    for key in settings.enum_keys().flatten() {
        let Ok(regkey) = settings.open_subkey_with_flags(&key, KEY_READ) else {
            continue;
        };
        let Ok(slu_version) = regkey.get_value::<u32, _>("SluVersion") else {
            continue;
        };
        if !matches!(slu_version, 3 | 4) {
            continue;
        }
        let Ok(path_with_guid) = regkey.get_value::<String, _>("ExecutablePath") else {
            continue;
        };
        let exe_path = WindowsApi::resolve_guid_path(&path_with_guid)
            .unwrap_or_else(|_| PathBuf::from(path_with_guid));
        let uid = regkey.get_value::<u32, _>("UID").ok();
        if let Some(cache_key) = key_for(&exe_path, uid)
            && let std::collections::hash_map::Entry::Vacant(slot) = versions.entry(cache_key)
        {
            slot.insert(slu_version);
            changed = true;
        }
    }
    changed
}

/// Registry keys of the icons in the order they are displayed on the Win Taskbar and Win Tray Overflow.
fn get_registry_ui_order() -> Result<Vec<String>> {
    let settings = RegKey::predef(HKEY_CURRENT_USER).open_subkey(NOTIFY_ICON_SETTINGS)?;
    let list = settings.get_raw_value("UIOrderList")?.bytes;
    Ok(list
        .chunks_exact(8)
        .map(|chunk| {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(chunk);
            u64::from_le_bytes(bytes).to_string()
        })
        .collect())
}

fn icon_matches_window_identity(
    icon_window: Option<WindowIdentity>,
    owner_pid: Option<u32>,
    focused_handle: WindowHandle,
    focused_pid: u32,
) -> bool {
    if icon_window.is_some_and(|w| w.handle == focused_handle) {
        return true;
    }
    focused_pid != 0
        && (icon_window.is_some_and(|w| w.pid == focused_pid) || owner_pid == Some(focused_pid))
}

fn paths_equal_case_insensitive(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_matches_window_identity_by_handle_or_pid() {
        let identity = WindowIdentity {
            handle: 0x100,
            pid: 42,
            process_created_at: 1,
        };
        assert!(icon_matches_window_identity(
            Some(identity),
            Some(42),
            0x100,
            99
        ));
        assert!(icon_matches_window_identity(
            Some(identity),
            Some(42),
            0x200,
            42
        ));
        assert!(icon_matches_window_identity(None, Some(42), 0x200, 42));
        assert!(!icon_matches_window_identity(
            Some(identity),
            Some(42),
            0x200,
            77
        ));
        assert!(!icon_matches_window_identity(None, None, 0x200, 0));
    }

    #[test]
    fn paths_equal_case_insensitive_ignores_windows_casing() {
        assert!(paths_equal_case_insensitive(
            Path::new(r"C:\Program Files\Tencent\WeChat\WeChat.exe"),
            Path::new(r"c:\program files\tencent\wechat\wechat.exe")
        ));
        assert!(!paths_equal_case_insensitive(
            Path::new(r"C:\Apps\WeChat.exe"),
            Path::new(r"C:\Apps\WeCom.exe")
        ));
    }
}
