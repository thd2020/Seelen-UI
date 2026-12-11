//! Windows 10: the notification center component of `sluhk.dll`, loaded into the notification
//! host (`ShellExperienceHost.exe`). See `src/hook_dll/src/notification_center` for what it does
//! there and `slu_ipc::notification_center` for the protocol.
//!
//! - The host runs sandboxed and only reads its own package folders, so the DLL is copied into
//!   the host's `LocalState`, named by its content: the host keeps a loaded copy for the rest of
//!   its life (the component pins itself), and a new Seelen build brings a new file instead of
//!   failing to replace a loaded one.
//! - A dedicated long-lived worker thread owns the `WH_CALLWNDPROC` hooks on the host's threads
//!   and `explorer.exe`'s tray thread (Windows unhooks `HHOOK`s automatically if the installing
//!   thread exits) so hooks installed while the host is suspended remain active until it wakes.
//! - The explorer hook patches `twinui.pcshell.dll`'s `DwmpTransitionWindowWithRects` so Action
//!   Center slides smoothly in at card size, and never terminates `explorer.exe` on detach.
//! - The center opens immediately via `ms-actioncenter:` (using Explorer shell execution with
//!   a direct `explorer.exe` fallback) and closes an already-open center via `Escape`.

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use slu_ipc::notification_center::{
    ATTACH_ACK, ATTACH_MESSAGE, CARD_HEIGHT, DETACH_MESSAGE, EXPLORER_ATTACH_MESSAGE,
    EXPLORER_DETACH_MESSAGE, EXPLORER_HOOK_PROC, HOOK_PROC, HOST_PACKAGE_FAMILY, ICONS_FOLDER,
    TARGET_MONITOR_FILE, format_target_monitor,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
            MonitorFromWindow,
        },
        System::{
            LibraryLoader::{GetProcAddress, LoadLibraryW},
            SystemInformation::GetTickCount64,
            Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess},
        },
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
                MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_ESCAPE,
            },
            WindowsAndMessaging::{
                FindWindowExW, GetCursorPos, GetWindowRect, HHOOK, HOOKPROC, IsWindow,
                RegisterWindowMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetWindowsHookExW,
                WH_CALLWNDPROC,
            },
        },
    },
    core::{HSTRING, PCSTR, w},
};
use windows_core::Owned;

use crate::{
    error::{Result, ResultLogExt},
    platform::{
        hook::{HookManager, WindowEvent},
        info::is_windows_10,
        window::{Window, WindowsWindowExt},
    },
    system_modules::native_notification_center::domain::{
        NativeNotificationCenterSystem, ThemeIcons,
    },
    utils::{atomic_write_file, lock_free::TracedMutex, spawn_named_thread},
    windows_api::WindowsApi,
};

const HOST_EXE: &str = "ShellExperienceHost.exe";
const CORE_WINDOW_CLASS: &str = "Windows.UI.Core.CoreWindow";
const TRAY_WINDOW_CLASS: &str = "Shell_TrayWnd";
/// Folder in the host's `LocalState` with the copies of the DLL.
const DLL_FOLDER: &str = "seelen-ui";
const DLL_NAME: &str = "sluhk.dll";
/// How long to wait for the host to take each message.
const SEND_TIMEOUT_MS: u32 = 2000;
/// A click outside the open center closes it right before the click lands: a toggle within this
/// time of the center closing on the same monitor is that same click, and leaves it closed.
const JUST_CLOSED: Duration = Duration::from_millis(600);
/// Max time to wait for Action Center to finish hiding before reopening it on another monitor.
const CROSS_MONITOR_CLOSE_WAIT: Duration = Duration::from_millis(500);
const CROSS_MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Brief settle time when switching monitors right after a click dismissed the old monitor's center.
const CROSS_MONITOR_DISMISS_SETTLE: Duration = Duration::from_millis(150);

pub struct WindowsNativeNotificationCenter {
    shared: Arc<Shared>,
    worker_tx: Option<mpsc::Sender<WorkerCommand>>,
}

impl NativeNotificationCenterSystem for WindowsNativeNotificationCenter {
    fn create() -> Self {
        Self {
            shared: Arc::new(Shared {
                enabled: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                toggling: AtomicBool::new(false),
                closed_at: TracedMutex::new(None),
                icons_generation: AtomicUsize::new(0),
            }),
            worker_tx: None,
        }
    }

    fn init(&mut self) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let worker_shared = self.shared.clone();
        spawn_named_thread("Native Notification Center Worker", move || {
            run_worker(rx, worker_shared);
        });

        let hook_tx = tx.clone();
        let hook_shared = self.shared.clone();
        HookManager::subscribe(move |(event, window)| match event {
            WindowEvent::Created => {
                if hook_shared.enabled.load(Ordering::SeqCst)
                    && !hook_shared.failed.load(Ordering::SeqCst)
                {
                    if is_host_window(&window) {
                        let _ = hook_tx.send(WorkerCommand::Attach(window.handle()));
                    } else if window.class() == TRAY_WINDOW_CLASS {
                        let _ = hook_tx.send(WorkerCommand::AttachExplorer(window.handle()));
                    }
                }
            }
            WindowEvent::Shown | WindowEvent::Uncloaked => {
                if hook_shared.enabled.load(Ordering::SeqCst)
                    && !hook_shared.failed.load(Ordering::SeqCst)
                    && is_host_window(&window)
                {
                    let _ = hook_tx.send(WorkerCommand::Ensure(window.handle()));
                }
            }
            WindowEvent::Cloaked | WindowEvent::Hidden => {
                if is_host_window(&window) && is_center_sized(window.hwnd()) {
                    *hook_shared.closed_at.lock() = Some(ClosedCenter {
                        at: Instant::now(),
                        monitor: monitor_handle_for_window(window.hwnd()),
                    });
                }
            }
            WindowEvent::Destroyed => {
                let _ = hook_tx.send(WorkerCommand::Forget(window.handle()));
            }
            _ => {}
        });

        self.worker_tx = Some(tx);
        Ok(())
    }

    fn set_enabled(&self, enabled: bool) -> Result<()> {
        let enabled = enabled && is_windows_10();
        if self.shared.enabled.swap(enabled, Ordering::SeqCst) == enabled {
            return Ok(());
        }
        self.shared.failed.store(false, Ordering::SeqCst);
        if enabled {
            log::info!("Restyling Windows' notification center");
        } else {
            log::info!("Giving Windows' notification center its own look back");
        }
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerCommand::SetEnabled(enabled));
        }
        Ok(())
    }

    fn set_icons(&self, icons: &ThemeIcons) -> Result<()> {
        if !is_windows_10() {
            return Ok(());
        }
        let map = icons.map_text();
        let mut hasher = DefaultHasher::new();
        map.hash(&mut hasher);
        for file in &icons.files {
            std::fs::metadata(&file.source)
                .and_then(|meta| meta.modified())
                .ok()
                .hash(&mut hasher);
        }
        // zero means "no icons sent yet" to the host
        let generation = (hasher.finish() as usize).max(1);
        if self.shared.icons_generation.load(Ordering::SeqCst) == generation {
            return Ok(());
        }

        let dir = host_local_state()?.join(ICONS_FOLDER);
        std::fs::create_dir_all(&dir)?;
        // files of the previous icons, or of the old script-based setup
        for entry in std::fs::read_dir(&dir)?.flatten() {
            if entry.path().is_file() {
                std::fs::remove_file(entry.path()).log_error();
            }
        }
        for file in &icons.files {
            // read & write instead of copy, as for the hook DLL (see the tray hook loader)
            match std::fs::read(&file.source) {
                Ok(content) => std::fs::write(dir.join(&file.file_name), content).log_error(),
                Err(err) => log::warn!("Missing theme icon {}: {err}", file.source.display()),
            }
        }
        std::fs::write(dir.join("map.txt"), map)?;

        self.shared
            .icons_generation
            .store(generation, Ordering::SeqCst);
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerCommand::ReattachAll);
        }
        Ok(())
    }

    fn toggle(&self, anchor_window: Option<isize>) -> Result<()> {
        let target = anchor_window
            .and_then(|hwnd| monitor_target_for_window(HWND(hwnd as _)))
            .or_else(monitor_target_for_cursor);
        let existing =
            open_center().map(|window| (window.handle(), monitor_handle_for_window(window.hwnd())));
        let closed = *self.shared.closed_at.lock();
        let action = decide_toggle_action(existing, closed, target, Instant::now());
        if action == ToggleAction::Ignore {
            return Ok(());
        }
        if self.shared.toggling.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let shared = self.shared.clone();
        spawn_named_thread("Notification Center Toggle", move || {
            let _guard = ToggleGuard(&shared.toggling);
            toggle_worker(action);
        });
        Ok(())
    }
}

impl Drop for WindowsNativeNotificationCenter {
    fn drop(&mut self) {
        self.worker_tx.take();
    }
}

/// State shared with the window events subscription, worker thread, and toggle calls.
struct Shared {
    enabled: AtomicBool,
    /// Loading or hooking failed: don't retry (and log) on every window event until the next
    /// time the module is enabled.
    failed: AtomicBool,
    /// Prevents overlapping toggle sequences while waiting to verify open/close.
    toggling: AtomicBool,
    /// When and on which monitor the center last closed.
    closed_at: TracedMutex<Option<ClosedCenter>>,
    icons_generation: AtomicUsize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClosedCenter {
    at: Instant,
    monitor: Option<isize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MonitorTarget {
    handle: isize,
    center: (i32, i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToggleAction {
    Ignore,
    Close(isize),
    Open {
        target: Option<MonitorTarget>,
        settle: Duration,
    },
    MoveAndOpen {
        close_hwnd: isize,
        target: MonitorTarget,
    },
}

enum WorkerCommand {
    SetEnabled(bool),
    Attach(isize),
    Ensure(isize),
    AttachExplorer(isize),
    ReattachAll,
    Forget(isize),
}

/// Result of sending [`ATTACH_MESSAGE`] to a notification host window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachReply {
    Ack,
    TimedOut,
    NotHandled,
}

/// Resets the toggle-in-progress flag even if the toggle thread exits early.
struct ToggleGuard<'a>(&'a AtomicBool);

impl Drop for ToggleGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// The component loaded in Seelen (to hook with it), the host threads hooked, and the
/// `explorer.exe` tray thread hooked for Action Center transition rects.
struct Injection {
    /// Dropped first: unhooking before the module is freed.
    threads: HashMap<u32, HookedThread>,
    explorer: Option<ExplorerHook>,
    hook_proc: HOOKPROC,
    explorer_hook_proc: HOOKPROC,
    module: Owned<HMODULE>,
}

// SAFETY: the handles are plain identifiers, usable from any thread.
unsafe impl Send for Injection {}

impl Injection {
    fn load() -> Result<Self> {
        let path = prepare_dll()?;
        let module = unsafe { Owned::new(LoadLibraryW(&HSTRING::from(path.as_os_str()))?) };
        let hook_proc = resolve_hook_proc(*module, HOOK_PROC)?;
        let explorer_hook_proc = resolve_hook_proc(*module, EXPLORER_HOOK_PROC)?;
        log::info!(
            "Notification center component loaded from {}",
            path.display()
        );
        Ok(Self {
            threads: HashMap::new(),
            explorer: None,
            hook_proc,
            explorer_hook_proc,
            module,
        })
    }

    /// Hooks the window's thread if needed. Returns whether the window still needs `attach`.
    fn track(&mut self, hwnd: isize) -> Result<bool> {
        let (_pid, thread_id) = WindowsApi::window_thread_process_id(HWND(hwnd as _));
        if thread_id == 0 {
            // the window is already gone
            return Ok(false);
        }
        if let Some(thread) = self.threads.get_mut(&thread_id) {
            thread.windows.insert(hwnd);
            return Ok(!thread.attached.contains(&hwnd));
        }
        let hook = install_wh_callwndproc(self.hook_proc, *self.module, thread_id)?;
        self.threads.insert(
            thread_id,
            HookedThread {
                _hook: hook,
                windows: HashSet::from([hwnd]),
                attached: HashSet::new(),
            },
        );
        Ok(true)
    }

    /// Reinstalls the `WH_CALLWNDPROC` hook on `hwnd`'s thread without forgetting other windows
    /// on that thread.
    fn rehook_thread(&mut self, hwnd: isize) -> Result<bool> {
        let (_pid, thread_id) = WindowsApi::window_thread_process_id(HWND(hwnd as _));
        if thread_id == 0 {
            return Ok(false);
        }
        if let Some(thread) = self.threads.get_mut(&thread_id) {
            thread._hook = install_wh_callwndproc(self.hook_proc, *self.module, thread_id)?;
            thread.windows.insert(hwnd);
            thread.attached.remove(&hwnd);
            Ok(true)
        } else {
            self.track(hwnd)
        }
    }

    fn mark_attached(&mut self, hwnd: isize) {
        for thread in self.threads.values_mut() {
            if thread.windows.contains(&hwnd) {
                thread.attached.insert(hwnd);
                break;
            }
        }
    }

    fn prune_dead(&mut self) {
        self.threads.retain(|_, thread| {
            thread
                .windows
                .retain(|hwnd| unsafe { IsWindow(Some(HWND(*hwnd as _))) }.as_bool());
            thread.attached.retain(|hwnd| thread.windows.contains(hwnd));
            !thread.windows.is_empty()
        });
        if self
            .explorer
            .as_ref()
            .is_some_and(|hook| !unsafe { IsWindow(Some(HWND(hook.hwnd as _))) }.as_bool())
        {
            self.explorer = None;
        }
    }

    /// Stops tracking a window, unhooking its thread when it was the last one there.
    fn forget(&mut self, hwnd: isize) {
        self.threads.retain(|_, thread| {
            thread.windows.remove(&hwnd);
            thread.attached.remove(&hwnd);
            !thread.windows.is_empty()
        });
        if self.explorer.as_ref().is_some_and(|hook| hook.hwnd == hwnd) {
            self.explorer = None;
        }
    }

    fn windows(&self) -> Vec<isize> {
        self.threads
            .values()
            .flat_map(|thread| thread.windows.iter().copied())
            .collect()
    }
}

struct HookedThread {
    _hook: Owned<HHOOK>,
    windows: HashSet<isize>,
    attached: HashSet<isize>,
}

struct ExplorerHook {
    _hook: Owned<HHOOK>,
    thread_id: u32,
    hwnd: isize,
    attached: bool,
}

/// The registered messages of the protocol.
struct Messages {
    attach: u32,
    detach: u32,
    explorer_attach: u32,
    explorer_detach: u32,
}

impl Messages {
    fn get() -> &'static Self {
        static MESSAGES: std::sync::LazyLock<Messages> = std::sync::LazyLock::new(|| unsafe {
            Messages {
                attach: RegisterWindowMessageW(&HSTRING::from(ATTACH_MESSAGE)),
                detach: RegisterWindowMessageW(&HSTRING::from(DETACH_MESSAGE)),
                explorer_attach: RegisterWindowMessageW(&HSTRING::from(EXPLORER_ATTACH_MESSAGE)),
                explorer_detach: RegisterWindowMessageW(&HSTRING::from(EXPLORER_DETACH_MESSAGE)),
            }
        });
        &MESSAGES
    }
}

/// Runs on the dedicated persistent worker thread so `SetWindowsHookExW` hooks stay alive.
fn run_worker(rx: mpsc::Receiver<WorkerCommand>, shared: Arc<Shared>) {
    let mut injection: Option<Injection> = None;
    for cmd in rx {
        match cmd {
            WorkerCommand::SetEnabled(true) => {
                if shared.enabled.load(Ordering::SeqCst) {
                    for window in host_windows() {
                        attach_window(&mut injection, &shared, window.handle(), false);
                    }
                    attach_explorer(&mut injection, &shared, None);
                }
            }
            WorkerCommand::SetEnabled(false) => {
                detach_all(&mut injection);
            }
            WorkerCommand::Attach(hwnd) => {
                attach_window(&mut injection, &shared, hwnd, false);
            }
            WorkerCommand::Ensure(hwnd) => {
                attach_window(&mut injection, &shared, hwnd, true);
            }
            WorkerCommand::AttachExplorer(hwnd) => {
                attach_explorer(&mut injection, &shared, Some(hwnd));
            }
            WorkerCommand::ReattachAll => {
                reattach_all(&mut injection, &shared);
            }
            WorkerCommand::Forget(hwnd) => {
                if let Some(inj) = injection.as_mut() {
                    inj.forget(hwnd);
                }
            }
        }
    }
}

fn ensure_injection<'a>(
    injection: &'a mut Option<Injection>,
    shared: &Shared,
) -> Option<&'a mut Injection> {
    if injection.is_none() {
        match Injection::load() {
            Ok(loaded) => *injection = Some(loaded),
            Err(err) => {
                log::error!("Can't load the notification center component: {err}");
                shared.failed.store(true, Ordering::SeqCst);
                return None;
            }
        }
    }
    injection.as_mut()
}

fn resolve_hook_proc(module: HMODULE, symbol: &str) -> Result<HOOKPROC> {
    let name = std::ffi::CString::new(symbol).map_err(|_| "invalid hook procedure name")?;
    let proc = unsafe { GetProcAddress(module, PCSTR(name.as_ptr() as _)) }
        .ok_or_else(|| format!("the hook procedure `{symbol}` is missing from the DLL"))?;
    // SAFETY: the export has the HOOKPROC signature.
    Ok(Some(unsafe {
        std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
        >(proc)
    }))
}

fn install_wh_callwndproc(
    hook_proc: HOOKPROC,
    module: HMODULE,
    thread_id: u32,
) -> Result<Owned<HHOOK>> {
    let hook =
        unsafe { SetWindowsHookExW(WH_CALLWNDPROC, hook_proc, Some(module.into()), thread_id)? };
    Ok(unsafe { Owned::new(hook) })
}

fn attach_window(
    injection: &mut Option<Injection>,
    shared: &Shared,
    hwnd: isize,
    ensure_if_attached: bool,
) {
    if !shared.enabled.load(Ordering::SeqCst) || shared.failed.load(Ordering::SeqCst) {
        return;
    }
    let generation = shared.icons_generation.load(Ordering::SeqCst);
    let Some(inj) = ensure_injection(injection, shared) else {
        return;
    };
    let newly = match inj.track(hwnd) {
        Ok(newly) => newly,
        Err(err) => {
            log::error!("Can't hook the notification host: {err}");
            shared.failed.store(true, Ordering::SeqCst);
            return;
        }
    };
    if newly {
        send_and_verify_attach(inj, hwnd, generation, true);
    } else if ensure_if_attached {
        // Reused host windows (e.g. toast banners) still need attach verification on Show/Uncloak
        // so the subclass runs `on_attach` before painting.
        send_and_verify_attach(inj, hwnd, generation, false);
    }
}

fn attach_explorer(injection: &mut Option<Injection>, shared: &Shared, tray_hwnd: Option<isize>) {
    if !shared.enabled.load(Ordering::SeqCst) || shared.failed.load(Ordering::SeqCst) {
        return;
    }
    let Some(hwnd) = tray_hwnd.or_else(tray_window_handle) else {
        return;
    };
    let Some(inj) = ensure_injection(injection, shared) else {
        return;
    };
    let (_pid, thread_id) = WindowsApi::window_thread_process_id(HWND(hwnd as _));
    if thread_id == 0 {
        return;
    }
    let needs_hook = inj.explorer.as_ref().is_none_or(|existing| {
        existing.hwnd != hwnd
            || existing.thread_id != thread_id
            || !unsafe { IsWindow(Some(HWND(existing.hwnd as _))) }.as_bool()
    });
    if needs_hook {
        match install_wh_callwndproc(inj.explorer_hook_proc, *inj.module, thread_id) {
            Ok(hook) => {
                inj.explorer = Some(ExplorerHook {
                    _hook: hook,
                    thread_id,
                    hwnd,
                    attached: false,
                });
            }
            Err(err) => {
                log::warn!("Can't hook explorer notification transition thread: {err}");
                return;
            }
        }
    }
    if inj
        .explorer
        .as_ref()
        .is_some_and(|existing| existing.hwnd == hwnd && existing.attached)
    {
        return;
    }

    let pid = std::process::id() as usize;
    let attach_msg = Messages::get().explorer_attach;
    let reply = send_message_reply(hwnd, attach_msg, pid);
    if !matches!(reply, AttachReply::NotHandled) {
        record_explorer_attach_reply(inj, hwnd, reply, false);
        return;
    }

    log::debug!(
        "Explorer tray window 0x{hwnd:x} did not acknowledge transition hook; re-hooking thread"
    );
    match install_wh_callwndproc(inj.explorer_hook_proc, *inj.module, thread_id) {
        Ok(hook) => {
            inj.explorer = Some(ExplorerHook {
                _hook: hook,
                thread_id,
                hwnd,
                attached: false,
            });
            let retry_reply = send_message_reply(hwnd, attach_msg, pid);
            record_explorer_attach_reply(inj, hwnd, retry_reply, true);
        }
        Err(err) => {
            log::warn!("Failed to re-hook explorer tray window 0x{hwnd:x}: {err}");
        }
    }
}

fn record_explorer_attach_reply(
    inj: &mut Injection,
    hwnd: isize,
    reply: AttachReply,
    retried: bool,
) {
    match reply {
        AttachReply::Ack => {
            if let Some(existing) = inj.explorer.as_mut().filter(|hook| hook.hwnd == hwnd) {
                existing.attached = true;
            }
            let suffix = if retried { " after re-hook" } else { "" };
            log::debug!(
                "Attached notification center transition hook to explorer (0x{hwnd:x}){suffix}"
            );
        }
        AttachReply::TimedOut => {
            let phase = if retried { "retry" } else { "attach" };
            log::debug!("Explorer tray window 0x{hwnd:x} timed out on transition hook {phase}");
        }
        AttachReply::NotHandled => {
            log::warn!("Explorer tray window 0x{hwnd:x} did not acknowledge transition hook");
        }
    }
}

fn reattach_all(injection: &mut Option<Injection>, shared: &Shared) {
    if !shared.enabled.load(Ordering::SeqCst) {
        return;
    }
    let generation = shared.icons_generation.load(Ordering::SeqCst);
    if let Some(inj) = injection.as_mut() {
        inj.prune_dead();
        for hwnd in inj.windows() {
            send_and_verify_attach(inj, hwnd, generation, true);
        }
    }
    attach_explorer(injection, shared, None);
}

fn detach_all(injection: &mut Option<Injection>) {
    if let Ok(dir) = host_local_state() {
        let _ = std::fs::remove_file(dir.join(DLL_FOLDER).join(TARGET_MONITOR_FILE));
    }
    let Some(mut inj) = injection.take() else {
        return;
    };
    inj.prune_dead();
    if let Some(explorer) = inj.explorer.as_ref() {
        send_message_no_reply(explorer.hwnd, Messages::get().explorer_detach);
    }
    let windows = inj.windows();
    for hwnd in &windows {
        send_message_no_reply(*hwnd, Messages::get().detach);
    }
    // Never terminate `explorer.exe`: `windows` holds only `ShellExperienceHost` windows.
    let processes: HashSet<u32> = windows
        .iter()
        .map(|hwnd| Window::from(*hwnd).process_id())
        .filter(|pid| *pid != 0)
        .collect();
    drop(inj);
    for pid in processes {
        terminate(pid).log_error();
    }
}

fn send_and_verify_attach(inj: &mut Injection, hwnd: isize, generation: usize, log_ack: bool) {
    let attach_msg = Messages::get().attach;
    match send_message_reply(hwnd, attach_msg, generation) {
        AttachReply::Ack => {
            inj.mark_attached(hwnd);
            if log_ack {
                log::debug!("Attached notification center component to 0x{hwnd:x}");
            }
        }
        AttachReply::TimedOut => {
            // UWP hosts are suspended at startup so SMTO_ABORTIFHUNG returns immediately.
            // Keep the WH_CALLWNDPROC hook installed on the worker thread so the DLL
            // attaches when the host wakes.
            log::debug!(
                "Notification host window 0x{hwnd:x} didn't take attach message; keeping hook"
            );
        }
        AttachReply::NotHandled => {
            log::debug!(
                "Notification host window 0x{hwnd:x} did not acknowledge attach; re-hooking thread"
            );
            match inj.rehook_thread(hwnd) {
                Ok(true) => match send_message_reply(hwnd, attach_msg, generation) {
                    AttachReply::Ack => {
                        inj.mark_attached(hwnd);
                        log::debug!(
                            "Attached notification center component to 0x{hwnd:x} after re-hook"
                        );
                    }
                    AttachReply::TimedOut => {
                        log::debug!(
                            "Notification host window 0x{hwnd:x} timed out on attach retry; keeping hook"
                        );
                    }
                    AttachReply::NotHandled => {
                        log::warn!(
                            "Notification host window 0x{hwnd:x} did not acknowledge attach message"
                        );
                    }
                },
                Ok(false) => {}
                Err(err) => {
                    log::warn!("Failed to re-hook notification host window 0x{hwnd:x}: {err}");
                }
            }
        }
    }
}

fn classify_attach_reply(taken: isize, result: usize) -> AttachReply {
    if taken == 0 {
        AttachReply::TimedOut
    } else if result == ATTACH_ACK {
        AttachReply::Ack
    } else {
        AttachReply::NotHandled
    }
}

fn send_message_reply(hwnd: isize, message: u32, wparam: usize) -> AttachReply {
    let mut result = 0usize;
    let taken = unsafe {
        SendMessageTimeoutW(
            HWND(hwnd as _),
            message,
            WPARAM(wparam),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            SEND_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    classify_attach_reply(taken.0, result)
}

fn send_message_no_reply(hwnd: isize, message: u32) {
    let _ = unsafe {
        SendMessageTimeoutW(
            HWND(hwnd as _),
            message,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            SEND_TIMEOUT_MS,
            None,
        )
    };
}

fn tray_window_handle() -> Option<isize> {
    unsafe { FindWindowExW(None, None, w!("Shell_TrayWnd"), None) }
        .ok()
        .filter(|hwnd| !hwnd.is_invalid())
        .map(|hwnd| hwnd.0 as isize)
}

fn decide_toggle_action(
    existing: Option<(isize, Option<isize>)>,
    closed: Option<ClosedCenter>,
    target: Option<MonitorTarget>,
    now: Instant,
) -> ToggleAction {
    if let Some((hwnd, existing_monitor)) = existing {
        return match target {
            Some(t) if existing_monitor != Some(t.handle) => ToggleAction::MoveAndOpen {
                close_hwnd: hwnd,
                target: t,
            },
            _ => ToggleAction::Close(hwnd),
        };
    }
    if let Some(closed) = closed {
        let elapsed = now.saturating_duration_since(closed.at);
        if elapsed < JUST_CLOSED {
            let same_monitor = match (closed.monitor, target) {
                (Some(closed_mon), Some(t)) => closed_mon == t.handle,
                _ => true,
            };
            if same_monitor {
                return ToggleAction::Ignore;
            }
            let settle = CROSS_MONITOR_DISMISS_SETTLE.saturating_sub(elapsed);
            return ToggleAction::Open { target, settle };
        }
    }
    ToggleAction::Open {
        target,
        settle: Duration::ZERO,
    }
}

fn toggle_worker(action: ToggleAction) {
    match action {
        ToggleAction::Ignore => {}
        ToggleAction::Close(center_hwnd) => {
            close_center_with_escape(HWND(center_hwnd as _)).log_error();
        }
        ToggleAction::Open { target, settle } => {
            if !settle.is_zero() {
                std::thread::sleep(settle);
            }
            write_target_monitor(target).log_error();
            open_action_center().log_error();
        }
        ToggleAction::MoveAndOpen { close_hwnd, target } => {
            close_center_with_escape(HWND(close_hwnd as _)).log_error();
            wait_for_center_closed(CROSS_MONITOR_CLOSE_WAIT);
            write_target_monitor(Some(target)).log_error();
            open_action_center().log_error();
        }
    }
}

fn wait_for_center_closed(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if open_center().is_none() {
            std::thread::sleep(Duration::from_millis(50));
            return;
        }
        std::thread::sleep(CROSS_MONITOR_POLL_INTERVAL);
    }
}

fn write_target_monitor(target: Option<MonitorTarget>) -> Result<()> {
    if !is_windows_10() {
        return Ok(());
    }
    let Some(target) = target else {
        return Ok(());
    };
    let path = host_local_state()?
        .join(DLL_FOLDER)
        .join(TARGET_MONITOR_FILE);
    let tick_ms = unsafe { GetTickCount64() };
    let content = format_target_monitor(target.center.0, target.center.1, tick_ms);
    atomic_write_file(&path, content.as_bytes())
}

fn monitor_handle_for_window(hwnd: HWND) -> Option<isize> {
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    (!monitor.is_invalid()).then_some(monitor.0 as isize)
}

fn monitor_target_for_window(hwnd: HWND) -> Option<MonitorTarget> {
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    monitor_target_from_handle(monitor)
}

fn monitor_target_for_cursor() -> Option<MonitorTarget> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.ok()?;
    let monitor = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    monitor_target_from_handle(monitor)
}

fn monitor_target_from_handle(monitor: HMONITOR) -> Option<MonitorTarget> {
    if monitor.is_invalid() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return None;
    }
    let rect = info.rcMonitor;
    Some(MonitorTarget {
        handle: monitor.0 as isize,
        center: (
            rect.left + (rect.right - rect.left) / 2,
            rect.top + (rect.bottom - rect.top) / 2,
        ),
    })
}

fn open_action_center() -> Result<()> {
    if crate::platform::shell::execute("ms-actioncenter:", None, None, false).is_ok() {
        return Ok(());
    }
    std::process::Command::new("explorer.exe")
        .arg("ms-actioncenter:")
        .spawn()
        .map_err(|err| {
            format!("Failed to open native notification center via ms-actioncenter: {err}")
        })?;
    Ok(())
}

fn escape_inputs() -> [INPUT; 2] {
    [
        keyboard_input(VK_ESCAPE, KEYBD_EVENT_FLAGS(0)),
        keyboard_input(VK_ESCAPE, KEYEVENTF_KEYUP),
    ]
}

fn close_center_with_escape(hwnd: HWND) -> Result<()> {
    slu_utils::windows::set_foreground(hwnd.0 as isize)
        .map_err(|err| format!("Failed to focus notification center: {err}"))?;
    let inputs = escape_inputs();
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err("Failed to send Escape key to notification center".into());
    }
    Ok(())
}

fn keyboard_input(key: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: unsafe { MapVirtualKeyW(u32::from(key.0), MAPVK_VK_TO_VSC) } as u16,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn is_host_window(window: &Window) -> bool {
    window.class() == CORE_WINDOW_CLASS
        && window.exe_path().is_ok_and(|path| path.ends_with(HOST_EXE))
}

/// The host's windows: the notification center, the banners and the shell's flyouts.
fn host_windows() -> Vec<Window> {
    let mut found = Vec::new();
    let mut after: Option<HWND> = None;
    while let Ok(hwnd) =
        unsafe { FindWindowExW(None, after, w!("Windows.UI.Core.CoreWindow"), None) }
    {
        let window = Window::from(hwnd);
        if is_host_window(&window) {
            found.push(window);
        }
        after = Some(hwnd);
    }
    found
}

/// The notification center's window when it is open.
fn open_center() -> Option<Window> {
    host_windows().into_iter().find(|window| {
        window.is_visible()
            && !window.is_cloaked()
            && has_non_empty_rect(window.hwnd())
            && is_center_sized(window.hwnd())
    })
}

fn has_non_empty_rect(hwnd: HWND) -> bool {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok()
        && rect.right > rect.left
        && rect.bottom > rect.top
}

/// The center's window is the card, or still at the shell's full height; banners are far lower.
fn is_center_sized(hwnd: HWND) -> bool {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return false;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
    let card_height = CARD_HEIGHT * dpi / 96;
    rect.bottom - rect.top >= card_height - 2
}

/// The host's own `LocalState` folder, the only place outside its install it can read.
fn host_local_state() -> Result<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
    let dir = PathBuf::from(local_app_data)
        .join("Packages")
        .join(HOST_PACKAGE_FAMILY)
        .join("LocalState");
    if !dir.is_dir() {
        return Err(format!("{} doesn't exist", dir.display()).into());
    }
    Ok(dir)
}

/// Copies the DLL into the host's `LocalState`, named by its content, and removes the copies of
/// other builds the host no longer has loaded.
fn prepare_dll() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let source = exe
        .parent()
        .ok_or("Failed to get executable directory")?
        .join(DLL_NAME);
    let content = std::fs::read(&source)?;
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    let file_name = format!("sluhk-{:016x}.dll", hasher.finish());

    let dir = host_local_state()?.join(DLL_FOLDER);
    std::fs::create_dir_all(&dir)?;
    let target = dir.join(&file_name);
    if !target.exists() {
        std::fs::write(&target, content)?;
    }
    remove_old_copies(&dir, &file_name);
    Ok(target)
}

fn remove_old_copies(dir: &Path, keep: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name != keep && name.starts_with("sluhk-") && name.ends_with(".dll") {
            // fails while a running host has it loaded, which is fine
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn terminate(pid: u32) -> Result<()> {
    unsafe {
        let process = OpenProcess(PROCESS_TERMINATE, false, pid)?;
        let result = TerminateProcess(process, 0);
        let _ = CloseHandle(process);
        result?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_inputs_press_and_release_escape_key() {
        let inputs = escape_inputs();
        let summary: Vec<(VIRTUAL_KEY, KEYBD_EVENT_FLAGS)> = unsafe {
            inputs
                .iter()
                .map(|input| {
                    assert_eq!(input.r#type, INPUT_KEYBOARD);
                    (input.Anonymous.ki.wVk, input.Anonymous.ki.dwFlags)
                })
                .collect()
        };
        assert_eq!(
            summary,
            vec![
                (VK_ESCAPE, KEYBD_EVENT_FLAGS(0)),
                (VK_ESCAPE, KEYEVENTF_KEYUP),
            ]
        );
    }

    #[test]
    fn classify_attach_reply_distinguishes_ack_timeout_and_unhandled() {
        assert_eq!(classify_attach_reply(0, 0), AttachReply::TimedOut);
        assert_eq!(classify_attach_reply(0, ATTACH_ACK), AttachReply::TimedOut);
        assert_eq!(classify_attach_reply(1, ATTACH_ACK), AttachReply::Ack);
        assert_eq!(classify_attach_reply(1, 0), AttachReply::NotHandled);
        assert_eq!(classify_attach_reply(1, 123), AttachReply::NotHandled);
    }

    #[test]
    fn toggle_action_handles_same_monitor_and_cross_monitor_clicks() {
        let now = Instant::now();
        let mon1 = MonitorTarget {
            handle: 101,
            center: (960, 540),
        };
        let mon2 = MonitorTarget {
            handle: 202,
            center: (2880, 540),
        };

        // Closed -> opens on clicked monitor immediately.
        assert_eq!(
            decide_toggle_action(None, None, Some(mon2), now),
            ToggleAction::Open {
                target: Some(mon2),
                settle: Duration::ZERO,
            }
        );

        // Open on mon1, clicked mon1 bell -> closes.
        assert_eq!(
            decide_toggle_action(Some((0x10, Some(101))), None, Some(mon1), now),
            ToggleAction::Close(0x10)
        );

        // Open on mon1, clicked mon2 bell -> closes mon1 and opens on mon2.
        assert_eq!(
            decide_toggle_action(Some((0x10, Some(101))), None, Some(mon2), now),
            ToggleAction::MoveAndOpen {
                close_hwnd: 0x10,
                target: mon2,
            }
        );

        // Just closed on mon1 (100ms ago), clicked mon1 bell -> stays closed.
        let closed_mon1 = ClosedCenter {
            at: now,
            monitor: Some(101),
        };
        assert_eq!(
            decide_toggle_action(
                None,
                Some(closed_mon1),
                Some(mon1),
                now + Duration::from_millis(100)
            ),
            ToggleAction::Ignore
        );

        // Just closed on mon1 (50ms ago) because clicking mon2 toolbar dismissed it -> opens on mon2.
        assert_eq!(
            decide_toggle_action(
                None,
                Some(closed_mon1),
                Some(mon2),
                now + Duration::from_millis(50)
            ),
            ToggleAction::Open {
                target: Some(mon2),
                settle: Duration::from_millis(100),
            }
        );
    }
}
