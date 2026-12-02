//! Bridges tray-icon blink alerts (used by desktop IM apps such as WeChat and WeCom instead of
//! native Windows toasts) into real Windows toast notifications so they appear as banners and
//! cards in Action Center, and focus the originating app when clicked.

use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    ffi::c_void,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rust_i18n::t;
use seelen_core::system_state::{AppNotification, SystrayIconAction, WindowIdentity};
use slu_utils::windows::WindowsString;
use windows::{
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{ToastNotification, ToastNotificationManager},
    Win32::{
        Foundation::{CLASS_E_NOAGGREGATION, E_POINTER, HWND},
        System::Com::{
            CLSCTX_LOCAL_SERVER, COINIT_MULTITHREADED, CoInitializeEx, CoRegisterClassObject,
            CoRevokeClassObject, CoUninitialize, IClassFactory, IClassFactory_Impl,
            REGCLS_MULTIPLEUSE,
        },
        UI::{
            Notifications::{
                INotificationActivationCallback, INotificationActivationCallback_Impl,
                NOTIFICATION_USER_INPUT_DATA,
            },
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, GetForegroundWindow, GetWindowThreadProcessId,
            },
        },
    },
    core::{BOOL, GUID, HSTRING, Interface, PCWSTR},
};
use winreg::{RegKey, enums::HKEY_CURRENT_USER};

use crate::{
    error::ResultLogExt,
    platform::window::Window,
    system_modules::notifications::current_notifications,
    utils::{constants::SEELEN_COMMON, spawn_named_thread},
};

use super::TrayState;

const AUMID_PREFIX: &str = "Seelen.TrayBridge.";
const TOAST_GROUP: &str = "slu-tray";
const CONFIRM_DELAY: Duration = Duration::from_millis(500);
const RECENT_NATIVE_TOAST_WINDOW_MS: i64 = 10_000;
const REPOP_COOLDOWN: Duration = Duration::from_secs(2);
const MAX_TAG_LEN: usize = 16;

/// Fixed COM CLSID for handling toast clicks on tray-bridged AUMIDs inside this process.
const TRAY_BRIDGE_CLSID: GUID = GUID::from_u128(0x8a7d_4c1e_9b3f_4d2a_8e61_5c3b_2a9f_1042);
const TRAY_BRIDGE_CLSID_STR: &str = "{8A7D4C1E-9B3F-4D2A-8E61-5C3B2A9F1042}";

pub(super) enum BridgeMsg {
    BlinkStarted {
        session_id: String,
    },
    BlinkStopped {
        session_id: String,
        by_user_action: bool,
    },
    Activate {
        session_id: String,
        exe_path: String,
    },
    Shutdown,
}

#[derive(Default)]
struct BridgeState {
    pending: HashMap<String, Instant>,
    active: HashMap<String, ActiveToast>,
    /// Last automatic (non-user-click) clear timestamp per session id, preventing rapid re-pops.
    last_cleared: HashMap<String, Instant>,
}

impl BridgeState {
    fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().copied().min()
    }

    fn due_sessions(&mut self, now: Instant) -> Vec<String> {
        let due: Vec<String> = self
            .pending
            .iter()
            .filter_map(|(id, deadline)| (*deadline <= now).then_some(id.clone()))
            .collect();
        for id in &due {
            self.pending.remove(id);
        }
        due
    }

    fn on_blink_started(&mut self, session_id: String, now: Instant) {
        if self.active.contains_key(&session_id) || self.pending.contains_key(&session_id) {
            return;
        }
        if self
            .last_cleared
            .get(&session_id)
            .is_some_and(|cleared_at| now.saturating_duration_since(*cleared_at) < REPOP_COOLDOWN)
        {
            return;
        }
        self.pending.insert(session_id, now + CONFIRM_DELAY);
    }

    fn on_blink_stopped(
        &mut self,
        session_id: &str,
        by_user_action: bool,
        now: Instant,
    ) -> Option<ActiveToast> {
        self.pending.remove(session_id);
        let entry = self.active.remove(session_id)?;
        if by_user_action {
            self.last_cleared.remove(session_id);
        } else {
            self.last_cleared.insert(session_id.to_string(), now);
        }
        Some(entry)
    }

    fn has_active_aumid(&self, aumid: &str) -> bool {
        self.active.values().any(|entry| entry.aumid == aumid)
    }

    fn take_by_activation(&mut self, session_id: &str, exe_path: &str) -> Vec<ActiveToast> {
        self.pending.remove(session_id);
        self.last_cleared.remove(session_id);

        if let Some(entry) = self.active.remove(session_id) {
            return vec![entry];
        }

        if exe_path.is_empty() {
            return Vec::new();
        }
        let mut taken = Vec::new();
        let mut cleared_ids = Vec::new();
        self.active.retain(|id, entry| {
            if entry.exe_path.eq_ignore_ascii_case(exe_path) {
                cleared_ids.push(id.clone());
                taken.push(entry.clone());
                false
            } else {
                true
            }
        });
        for id in cleared_ids {
            self.last_cleared.remove(&id);
        }
        taken
    }

    fn drain_all(&mut self) -> Vec<ActiveToast> {
        self.pending.clear();
        self.active.drain().map(|(_, entry)| entry).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveToast {
    aumid: String,
    tag: String,
    exe_path: String,
}

struct BridgeComRegistration {
    cookie: Option<u32>,
    com_initialized: bool,
}

impl BridgeComRegistration {
    fn register(tx: &crossbeam_channel::Sender<BridgeMsg>) -> Self {
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = com_hr.is_ok();
        if com_hr.is_err() {
            log::warn!(
                "Tray toast bridge CoInitializeEx returned 0x{:08x}",
                com_hr.0 as u32
            );
        }

        ensure_clsid_registered().log_error();

        let factory: IClassFactory = TrayToastActivatorFactory { tx: tx.clone() }.into();
        let unknown = factory.cast::<windows_core::IUnknown>().ok();
        let cookie = unknown.and_then(|unk| {
            match unsafe {
                CoRegisterClassObject(
                    &TRAY_BRIDGE_CLSID,
                    &unk,
                    CLSCTX_LOCAL_SERVER,
                    REGCLS_MULTIPLEUSE,
                )
            } {
                Ok(cookie) => Some(cookie),
                Err(err) => {
                    log::warn!("Failed to register tray toast activator class object: {err}");
                    None
                }
            }
        });

        Self {
            cookie,
            com_initialized,
        }
    }
}

impl Drop for BridgeComRegistration {
    fn drop(&mut self) {
        if let Some(cookie) = self.cookie.take() {
            unsafe { CoRevokeClassObject(cookie) }.log_error();
        }
        if self.com_initialized {
            unsafe { CoUninitialize() };
        }
    }
}

#[windows_core::implement(IClassFactory)]
struct TrayToastActivatorFactory {
    tx: crossbeam_channel::Sender<BridgeMsg>,
}

impl IClassFactory_Impl for TrayToastActivatorFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: windows_core::Ref<windows_core::IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> windows_core::Result<()> {
        if !punkouter.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        if ppvobject.is_null() || riid.is_null() {
            return Err(E_POINTER.into());
        }
        let activator: INotificationActivationCallback = TrayToastActivator {
            tx: self.tx.clone(),
        }
        .into();
        unsafe { activator.query(riid, ppvobject) }.ok()
    }

    fn LockServer(&self, _flock: BOOL) -> windows_core::Result<()> {
        Ok(())
    }
}

#[windows_core::implement(INotificationActivationCallback)]
struct TrayToastActivator {
    tx: crossbeam_channel::Sender<BridgeMsg>,
}

impl INotificationActivationCallback_Impl for TrayToastActivator_Impl {
    fn Activate(
        &self,
        _appusermodelid: &PCWSTR,
        invokedargs: &PCWSTR,
        _data: *const NOTIFICATION_USER_INPUT_DATA,
        _count: u32,
    ) -> windows_core::Result<()> {
        let args = WindowsString::from(*invokedargs).to_string();
        if let Some((session_id, exe_path)) = decode_launch_args(&args) {
            let _ = self.tx.send(BridgeMsg::Activate {
                session_id,
                exe_path,
            });
        }
        Ok(())
    }
}

/// Spawns the worker thread that posts, updates, activates, and clears bridged tray toasts.
pub(super) fn spawn_toast_bridge(state: Arc<TrayState>) -> crossbeam_channel::Sender<BridgeMsg> {
    let (tx, rx) = crossbeam_channel::unbounded::<BridgeMsg>();
    let thread_tx = tx.clone();

    spawn_named_thread("TrayToastBridge", move || {
        run_bridge_thread(state, thread_tx, rx);
    });

    tx
}

fn run_bridge_thread(
    state: Arc<TrayState>,
    tx: crossbeam_channel::Sender<BridgeMsg>,
    rx: crossbeam_channel::Receiver<BridgeMsg>,
) {
    let _com = BridgeComRegistration::register(&tx);
    clear_all_bridge_toasts();

    let mut bridge = BridgeState::default();

    loop {
        let received = match bridge.next_deadline() {
            Some(deadline) => rx.recv_deadline(deadline),
            None => rx.recv().map_err(Into::into),
        };

        let now = Instant::now();
        match received {
            Ok(BridgeMsg::BlinkStarted { session_id }) => {
                bridge.on_blink_started(session_id, now);
            }
            Ok(BridgeMsg::BlinkStopped {
                session_id,
                by_user_action,
            }) => {
                if let Some(entry) = bridge.on_blink_stopped(&session_id, by_user_action, now) {
                    remove_toast(&entry.aumid, &entry.tag);
                }
            }
            Ok(BridgeMsg::Activate {
                session_id,
                exe_path,
            }) => {
                handle_activation(&state, &mut bridge, &session_id, &exe_path);
            }
            Ok(BridgeMsg::Shutdown) => break,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                for session_id in bridge.due_sessions(now) {
                    confirm_and_post(&state, &mut bridge, &session_id);
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }

    for entry in bridge.drain_all() {
        remove_toast(&entry.aumid, &entry.tag);
    }
    clear_all_bridge_toasts();
}

fn handle_activation(
    state: &TrayState,
    bridge: &mut BridgeState,
    session_id: &str,
    exe_path: &str,
) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    for entry in bridge.take_by_activation(session_id, exe_path) {
        remove_toast(&entry.aumid, &entry.tag);
    }

    let target_id = state.icons.with_lock(|icons| {
        if icons.contains_key(session_id) {
            return Some(session_id.to_string());
        }
        if exe_path.is_empty() {
            return None;
        }
        icons.values().find_map(|icon| {
            icon.executable_path
                .to_string_lossy()
                .eq_ignore_ascii_case(exe_path)
                .then(|| icon.session_id.clone())
        })
    });

    if let Some(target_id) = target_id {
        if let Err(err) = state.send_action(&target_id, &SystrayIconAction::LeftClick) {
            log::debug!("Failed to activate tray icon '{target_id}' from toast click: {err}");
        }
    } else {
        log::debug!("No live tray icon found for activated toast ({session_id}, {exe_path})");
    }
}

fn confirm_and_post(state: &TrayState, bridge: &mut BridgeState, session_id: &str) {
    let Some(icon) = state.icons.get(session_id, |icon| icon.clone()) else {
        return;
    };

    if !icon.is_blinking || icon.executable_path.as_os_str().is_empty() {
        return;
    }

    if is_process_in_foreground(icon.window_handle, &icon.executable_path) {
        return;
    }

    let slug = app_slug(&icon.executable_path);
    let aumid = format!("{AUMID_PREFIX}{slug}");
    if bridge.has_active_aumid(&aumid) {
        return;
    }

    let exe_stem = icon
        .executable_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let display_name =
        resolve_display_name(icon.window_handle, &icon.tooltip, &icon.executable_path);
    if has_recent_native_toast(&exe_stem, &display_name) {
        return;
    }

    let cached_icon = cache_tray_icon(icon.icon_path.as_deref(), &slug);
    if let Err(err) = register_aumid(&aumid, &display_name, cached_icon.as_deref()) {
        log::warn!("Failed to register tray bridge AUMID '{aumid}': {err}");
        return;
    }

    let tag = toast_tag(&slug);
    let exe_str = icon.executable_path.to_string_lossy().into_owned();
    let launch_args = encode_launch_args(&icon.session_id, &exe_str);
    let body = t!("notifications.tray_bridge.new_message").to_string();
    let xml = build_toast_xml(&display_name, &body, &launch_args);

    match show_toast(&aumid, &tag, &xml) {
        Ok(()) => {
            bridge.active.insert(
                icon.session_id.clone(),
                ActiveToast {
                    aumid,
                    tag,
                    exe_path: exe_str,
                },
            );
        }
        Err(err) => {
            log::warn!("Failed to show bridged toast for '{aumid}': {err}");
        }
    }
}

fn ensure_clsid_registered() -> crate::Result<()> {
    let exe = std::env::current_exe()?;
    let command = format!("\"{}\" --silent", exe.display());
    let key_path = format!(r"Software\Classes\CLSID\{TRAY_BRIDGE_CLSID_STR}\LocalServer32");
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(&key_path)?;
    key.set_value("", &command)?;
    Ok(())
}

fn register_aumid(aumid: &str, display_name: &str, icon_path: Option<&Path>) -> crate::Result<()> {
    let key_path = format!(r"Software\Classes\AppUserModelId\{aumid}");
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(&key_path)?;
    key.set_value("DisplayName", &display_name)?;
    if let Some(icon_path) = icon_path {
        let icon_uri = icon_path.to_string_lossy().into_owned();
        key.set_value("IconUri", &icon_uri)?;
    }
    key.set_value("IconBackgroundColor", &"0")?;
    key.set_value("CustomActivator", &TRAY_BRIDGE_CLSID_STR)?;
    key.set_value("ShowInSettings", &1u32)?;
    Ok(())
}

fn show_toast(aumid: &str, tag: &str, xml_str: &str) -> crate::Result<()> {
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml_str))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    toast.SetTag(&HSTRING::from(tag))?;
    toast.SetGroup(&HSTRING::from(TOAST_GROUP))?;
    toast.SetExpiresOnReboot(true)?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(aumid))?;
    notifier.Show(&toast)?;
    Ok(())
}

fn remove_toast(aumid: &str, tag: &str) {
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.RemoveGroupedTagWithId(
            &HSTRING::from(tag),
            &HSTRING::from(TOAST_GROUP),
            &HSTRING::from(aumid),
        );
    }
}

fn clear_all_bridge_toasts() {
    let Ok(root) =
        RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Classes\AppUserModelId")
    else {
        return;
    };
    let Ok(history) = ToastNotificationManager::History() else {
        return;
    };
    let group = HSTRING::from(TOAST_GROUP);
    for aumid in root.enum_keys().flatten() {
        if aumid.starts_with(AUMID_PREFIX) {
            let _ = history.RemoveGroupWithId(&group, &HSTRING::from(aumid.as_str()));
        }
    }
}

fn has_recent_native_toast(exe_stem: &str, display_name: &str) -> bool {
    let Ok(duration) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return false;
    };
    let now_ms = duration.as_millis() as i64;
    current_notifications()
        .iter()
        .any(|notification| matches_native_toast(notification, exe_stem, display_name, now_ms))
}

fn matches_native_toast(
    notification: &AppNotification,
    exe_stem: &str,
    display_name: &str,
    now_ms: i64,
) -> bool {
    if notification.app_umid.starts_with(AUMID_PREFIX) {
        return false;
    }
    if now_ms.saturating_sub(notification.date) > RECENT_NATIVE_TOAST_WINDOW_MS {
        return false;
    }

    let umid_lower = notification.app_umid.trim().to_lowercase();
    let name_lower = notification.app_name.trim().to_lowercase();
    let stem_lower = exe_stem.trim().to_lowercase();
    let disp_lower = display_name.trim().to_lowercase();

    let matches_token = |token: &str| -> bool {
        !token.is_empty() && (name_lower == token || umid_has_token(&umid_lower, token))
    };

    matches_token(&stem_lower) || matches_token(&disp_lower)
}

fn umid_has_token(umid_lower: &str, token_lower: &str) -> bool {
    umid_lower == token_lower
        || umid_lower
            .split(['.', '\\', '/', '!', '_', '-', ' '])
            .any(|part| part == token_lower)
}

fn is_process_in_foreground(window_handle: Option<WindowIdentity>, exe_path: &Path) -> bool {
    let fg_hwnd = unsafe { GetForegroundWindow() };
    if fg_hwnd.is_invalid() {
        return false;
    }

    let mut fg_pid = 0u32;
    unsafe { GetWindowThreadProcessId(fg_hwnd, Some(&mut fg_pid)) };
    if fg_pid == 0 {
        return false;
    }

    if let Some(wh) = window_handle {
        let mut icon_pid = 0u32;
        unsafe { GetWindowThreadProcessId(HWND(wh.handle as _), Some(&mut icon_pid)) };
        if icon_pid != 0 && icon_pid == fg_pid {
            return true;
        }
    }

    Window::from(fg_hwnd.0 as isize)
        .exe_path()
        .is_ok_and(|fg_exe| {
            fg_exe
                .to_string_lossy()
                .eq_ignore_ascii_case(&exe_path.to_string_lossy())
        })
}

fn resolve_display_name(
    window_handle: Option<WindowIdentity>,
    tooltip: &str,
    exe_path: &Path,
) -> String {
    let exe_stem = exe_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let app_name = window_handle.and_then(|wh| Window::from(wh.handle).app_display_name().ok());
    pick_display_name(app_name.as_deref(), tooltip, exe_stem)
}

fn pick_display_name(app_display_name: Option<&str>, tooltip: &str, exe_stem: &str) -> String {
    let app_trimmed = app_display_name.map(str::trim).filter(|s| !s.is_empty());
    // Prefer a real OS display name (Start Menu / FileDescription) over raw tooltips, but
    // fall back to a cleaned tooltip prefix (e.g. "WeCom: <user>" -> "WeCom") when the OS
    // display name only fell back to the bare executable stem (e.g. "WXWork").
    if let Some(name) = app_trimmed
        && (exe_stem.is_empty() || !name.eq_ignore_ascii_case(exe_stem))
    {
        return name.to_string();
    }
    if let Some(name) = clean_tooltip_name(tooltip) {
        return name;
    }
    if let Some(name) = app_trimmed {
        return name.to_string();
    }
    let fallback = exe_stem.trim();
    if fallback.is_empty() {
        "App".to_string()
    } else {
        fallback.to_string()
    }
}

fn clean_tooltip_name(tooltip: &str) -> Option<String> {
    let first_line = tooltip.lines().next().unwrap_or_default().trim();
    let before_colon = first_line
        .split([':', '：'])
        .next()
        .unwrap_or_default()
        .trim();
    (!before_colon.is_empty()).then(|| before_colon.to_string())
}

fn cache_tray_icon(source_path: Option<&Path>, slug: &str) -> Option<PathBuf> {
    let cache_dir = SEELEN_COMMON.app_cache_dir().join("tray-bridge");
    let target = cache_dir.join(format!("{slug}.png"));

    if let Some(src) = source_path
        && let Ok(bytes) = std::fs::read(src)
    {
        let already_same = std::fs::read(&target).is_ok_and(|existing| existing == bytes);
        if !already_same && std::fs::create_dir_all(&cache_dir).is_ok() {
            let _ = std::fs::write(&target, &bytes);
        }
    }

    target.exists().then_some(target)
}

fn app_slug(exe_path: &Path) -> String {
    let stem = exe_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let slug: String = stem
        .chars()
        .filter_map(|ch| {
            if ch.is_ascii_alphanumeric() {
                Some(ch.to_ascii_lowercase())
            } else if matches!(ch, '-' | '_' | ' ') {
                Some('-')
            } else {
                None
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    if !trimmed.is_empty() {
        return trimmed.chars().take(48).collect();
    }

    let mut hasher = DefaultHasher::new();
    exe_path.to_string_lossy().to_lowercase().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn toast_tag(slug: &str) -> String {
    // Windows toast tags are limited to 16 chars before Creators Update and best kept short.
    let clean: String = slug
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .take(MAX_TAG_LEN)
        .collect();
    if clean.is_empty() {
        "tray".to_string()
    } else {
        clean
    }
}

fn encode_launch_args(session_id: &str, exe_path: &str) -> String {
    format!(
        "session={}&exe={}",
        urlencoding::encode(session_id),
        urlencoding::encode(exe_path),
    )
}

fn decode_launch_args(args: &str) -> Option<(String, String)> {
    let mut session = None;
    let mut exe = None;
    for pair in args.split('&') {
        let (key, value) = pair.split_once('=')?;
        let decoded = urlencoding::decode(value).ok()?.into_owned();
        match key {
            "session" => session = Some(decoded),
            "exe" => exe = Some(decoded),
            _ => {}
        }
    }
    let session = session.filter(|s| !s.is_empty())?;
    let exe = exe.unwrap_or_default();
    Some((session, exe))
}

fn build_toast_xml(title: &str, body: &str, launch_args: &str) -> String {
    format!(
        r#"<toast launch="{}"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual></toast>"#,
        escape_xml(launch_args),
        escape_xml(title),
        escape_xml(body),
    )
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use seelen_core::system_state::Toast;

    use super::*;

    fn sample_notification(app_umid: &str, app_name: &str, date: i64) -> AppNotification {
        AppNotification {
            id: 1,
            app_umid: app_umid.to_string(),
            app_name: app_name.to_string(),
            app_description: String::new(),
            date,
            content: Toast::default(),
        }
    }

    #[test]
    fn app_slug_normalizes_ascii_and_hashes_non_ascii() {
        assert_eq!(
            app_slug(Path::new(r"C:\Program Files\Tencent\Weixin\Weixin.exe")),
            "weixin"
        );
        assert_eq!(
            app_slug(Path::new(r"C:\Program Files (x86)\WXWork\WXWork.exe")),
            "wxwork"
        );
        assert_eq!(
            app_slug(Path::new(r"C:\Apps\My App_v2\My App.exe")),
            "my-app"
        );
        let chinese_slug = app_slug(Path::new(r"C:\Tools\企业微信.exe"));
        assert_eq!(chinese_slug.len(), 16);
        assert!(chinese_slug.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn toast_tag_stays_within_sixteen_chars() {
        assert_eq!(toast_tag("weixin"), "weixin");
        assert_eq!(
            toast_tag("very-long-application-executable-name"),
            "very-long-applic"
        );
        assert_eq!(toast_tag(""), "tray");
    }

    #[test]
    fn clean_tooltip_name_extracts_prefix_across_colons_and_lines() {
        assert_eq!(clean_tooltip_name("WeCom: 向雨潇"), Some("WeCom".into()));
        assert_eq!(
            clean_tooltip_name("企业微信：新消息\n详情"),
            Some("企业微信".into())
        );
        assert_eq!(clean_tooltip_name("Weixin"), Some("Weixin".into()));
        assert_eq!(clean_tooltip_name("   \n  "), None);
    }

    #[test]
    fn pick_display_name_handles_wecom_and_weixin() {
        assert_eq!(
            pick_display_name(Some("WXWork"), "WeCom: 向雨潇", "WXWork"),
            "WeCom"
        );
        assert_eq!(
            pick_display_name(Some("Weixin"), "Weixin", "Weixin"),
            "Weixin"
        );
        assert_eq!(
            pick_display_name(Some("Microsoft Teams"), "Teams - Ready", "ms-teams"),
            "Microsoft Teams"
        );
        assert_eq!(pick_display_name(None, "", "WXWork"), "WXWork");
    }

    #[test]
    fn launch_args_round_trip_with_unicode_and_symbols() {
        let session = "7cd35de4-6956-bce7-df07-4dbc94642fff";
        let exe = r"C:\Program Files (x86)\企业微信 & Test\WXWork=1.exe";
        let encoded = encode_launch_args(session, exe);
        let decoded = decode_launch_args(&encoded).unwrap();
        assert_eq!(decoded, (session.to_string(), exe.to_string()));
        assert_eq!(decode_launch_args(""), None);
    }

    #[test]
    fn build_toast_xml_escapes_and_emits_two_text_elements() {
        let xml = build_toast_xml("WeCom & <Chat>", "New 'message'", "session=a&exe=b");
        assert!(xml.contains(r#"launch="session=a&amp;exe=b""#));
        assert!(
            xml.contains(
                "<text>WeCom &amp; &lt;Chat&gt;</text><text>New &apos;message&apos;</text>"
            )
        );
    }

    #[test]
    fn matches_native_toast_dedupes_only_recent_non_bridge_toasts() {
        let now_ms = 1_000_000;
        let qq_recent = sample_notification("QQ", "QQ", now_ms - 2_000);
        assert!(matches_native_toast(&qq_recent, "QQ", "QQ", now_ms));

        let qq_stale = sample_notification("QQ", "QQ", now_ms - 20_000);
        assert!(!matches_native_toast(&qq_stale, "QQ", "QQ", now_ms));

        let bridge_toast = sample_notification("Seelen.TrayBridge.qq", "QQ", now_ms - 500);
        assert!(!matches_native_toast(&bridge_toast, "QQ", "QQ", now_ms));

        let unrelated =
            sample_notification("electron.app.Antigravity", "Antigravity", now_ms - 500);
        assert!(!matches_native_toast(
            &unrelated, "Weixin", "Weixin", now_ms
        ));
    }

    #[test]
    fn bridge_state_handles_confirm_cooldown_and_activation() {
        let mut bridge = BridgeState::default();
        let t0 = Instant::now();

        bridge.on_blink_started("s1".into(), t0);
        assert_eq!(bridge.next_deadline(), Some(t0 + CONFIRM_DELAY));
        assert!(
            bridge
                .due_sessions(t0 + CONFIRM_DELAY - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(
            bridge.due_sessions(t0 + CONFIRM_DELAY),
            vec!["s1".to_string()]
        );

        bridge.active.insert(
            "s1".into(),
            ActiveToast {
                aumid: "Seelen.TrayBridge.weixin".into(),
                tag: "weixin".into(),
                exe_path: r"C:\Program Files\Tencent\Weixin\Weixin.exe".into(),
            },
        );
        assert!(bridge.has_active_aumid("Seelen.TrayBridge.weixin"));

        // Non-user stop enforces cooldown; user click clears cooldown immediately.
        let removed = bridge.on_blink_stopped("s1", false, t0 + Duration::from_secs(1));
        assert!(removed.is_some());
        bridge.on_blink_started("s1".into(), t0 + Duration::from_millis(1500));
        assert_eq!(bridge.next_deadline(), None);

        bridge.on_blink_started("s1".into(), t0 + Duration::from_secs(3));
        assert_eq!(
            bridge.next_deadline(),
            Some(t0 + Duration::from_secs(3) + CONFIRM_DELAY)
        );
        bridge.due_sessions(t0 + Duration::from_secs(4));
        bridge.active.insert(
            "s1".into(),
            ActiveToast {
                aumid: "Seelen.TrayBridge.weixin".into(),
                tag: "weixin".into(),
                exe_path: r"C:\Program Files\Tencent\Weixin\Weixin.exe".into(),
            },
        );
        let removed_by_user = bridge.on_blink_stopped("s1", true, t0 + Duration::from_secs(5));
        assert!(removed_by_user.is_some());
        bridge.on_blink_started("s1".into(), t0 + Duration::from_millis(5100));
        assert!(bridge.next_deadline().is_some());

        // Activation removes by exe path when session id changed across restart.
        bridge.active.insert(
            "s_new".into(),
            ActiveToast {
                aumid: "Seelen.TrayBridge.wxwork".into(),
                tag: "wxwork".into(),
                exe_path: r"C:\Program Files (x86)\WXWork\WXWork.exe".into(),
            },
        );
        let activated =
            bridge.take_by_activation("s_old", r"c:\program files (x86)\wxwork\wxwork.exe");
        assert_eq!(activated.len(), 1);
        assert_eq!(activated[0].aumid, "Seelen.TrayBridge.wxwork");
    }
}
