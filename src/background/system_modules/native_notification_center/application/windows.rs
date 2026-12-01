//! Windows 10: the notification center component of `sluhk.dll`, loaded into the notification
//! host (`ShellExperienceHost.exe`). See `src/hook_dll/src/notification_center` for what it does
//! there and `slu_ipc::notification_center` for the protocol.
//!
//! - The host runs sandboxed and only reads its own package folders, so the DLL is copied into
//!   the host's `LocalState`, named by its content: the host keeps a loaded copy for the rest of
//!   its life (the component pins itself), and a new Seelen build brings a new file instead of
//!   failing to replace a loaded one.
//! - A dedicated long-lived worker thread owns the `WH_CALLWNDPROC` hooks on the host's threads
//!   (Windows unhooks `HHOOK`s automatically if the installing thread exits) so hooks installed
//!   while the host is suspended remain active until it wakes.
//! - The center opens and closes through the shell's own Win + A hotkey handler when supported,
//!   verified against the live host window with fallbacks to `ms-actioncenter:` and `Escape`.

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
    ATTACH_ACK, ATTACH_MESSAGE, CARD_HEIGHT, DETACH_MESSAGE, HOOK_PROC, HOST_PACKAGE_FAMILY,
    ICONS_FOLDER,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::{
            LibraryLoader::{GetProcAddress, LoadLibraryW},
            Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess},
        },
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
                MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_ESCAPE,
            },
            WindowsAndMessaging::{
                EnumThreadWindows, FindWindowExW, FindWindowW, GetClassNameW, GetWindowRect, HHOOK,
                HOOKPROC, IsWindow, PostMessageW, RegisterWindowMessageW, SMTO_ABORTIFHUNG,
                SendMessageTimeoutW, SetWindowsHookExW, WH_CALLWNDPROC, WM_HOTKEY,
            },
        },
    },
    core::{BOOL, HSTRING, PCSTR, w},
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
    utils::{lock_free::TracedMutex, spawn_named_thread},
    windows_api::WindowsApi,
};

const HOST_EXE: &str = "ShellExperienceHost.exe";
const CORE_WINDOW_CLASS: &str = "Windows.UI.Core.CoreWindow";
/// Folder in the host's `LocalState` with the copies of the DLL.
const DLL_FOLDER: &str = "seelen-ui";
const DLL_NAME: &str = "sluhk.dll";
/// How long to wait for the host to take each message.
const SEND_TIMEOUT_MS: u32 = 2000;
/// The shell's id for its Win + A (notification center) hotkey.
const NOTIFICATION_CENTER_HOTKEY: usize = 500;
/// `MOD_WIN` modifier in `WM_HOTKEY` `lParam`.
const HOTKEY_MOD_WIN: u16 = 0x0008;
/// `'A'` virtual key in `WM_HOTKEY` `lParam`.
const HOTKEY_VK_A: u16 = 0x41;
/// Time to wait for the shell hotkey to show the center before falling back.
const OPEN_VERIFY_TIMEOUT: Duration = Duration::from_millis(250);
/// Time to wait for the shell hotkey to close the center before falling back to Escape.
const CLOSE_VERIFY_TIMEOUT: Duration = Duration::from_millis(150);
/// Poll interval while waiting for the center window to reflect a toggle.
const TOGGLE_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// A click outside the open center closes it right before the click lands: a toggle within this
/// time of the center closing is that same click, and leaves it closed.
const JUST_CLOSED: Duration = Duration::from_millis(600);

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
                    && is_host_window(&window)
                {
                    let _ = hook_tx.send(WorkerCommand::Attach(window.handle()));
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
                    *hook_shared.closed_at.lock() = Some(Instant::now());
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

    fn toggle(&self) -> Result<()> {
        let existing = open_center().map(|window| window.handle());
        if existing.is_none() {
            let closed_at = *self.shared.closed_at.lock();
            if closed_at.is_some_and(|at| at.elapsed() < JUST_CLOSED) {
                return Ok(());
            }
        }
        if self.shared.toggling.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let shared = self.shared.clone();
        spawn_named_thread("Notification Center Toggle", move || {
            let _guard = ToggleGuard(&shared.toggling);
            toggle_worker(existing);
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
    /// When the center last closed.
    closed_at: TracedMutex<Option<Instant>>,
    icons_generation: AtomicUsize,
}

enum WorkerCommand {
    SetEnabled(bool),
    Attach(isize),
    Ensure(isize),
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

/// The component loaded in Seelen (to hook with it) and the host threads hooked.
struct Injection {
    /// Dropped first: unhooking before the module is freed.
    threads: HashMap<u32, HookedThread>,
    hook_proc: HOOKPROC,
    module: Owned<HMODULE>,
}

// SAFETY: the handles are plain identifiers, usable from any thread.
unsafe impl Send for Injection {}

impl Injection {
    fn load() -> Result<Self> {
        let path = prepare_dll()?;
        let module = unsafe { Owned::new(LoadLibraryW(&HSTRING::from(path.as_os_str()))?) };
        let name = std::ffi::CString::new(HOOK_PROC).map_err(|_| "invalid hook procedure name")?;
        let proc = unsafe { GetProcAddress(*module, PCSTR(name.as_ptr() as _)) }
            .ok_or("the hook procedure is missing from the DLL")?;
        // SAFETY: the export has the HOOKPROC signature.
        let hook_proc: HOOKPROC = Some(unsafe {
            std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
            >(proc)
        });
        log::info!(
            "Notification center component loaded from {}",
            path.display()
        );
        Ok(Self {
            threads: HashMap::new(),
            hook_proc,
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
        let hook = unsafe {
            SetWindowsHookExW(
                WH_CALLWNDPROC,
                self.hook_proc,
                Some((*self.module).into()),
                thread_id,
            )?
        };
        self.threads.insert(
            thread_id,
            HookedThread {
                _hook: unsafe { Owned::new(hook) },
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
            let hook = unsafe {
                SetWindowsHookExW(
                    WH_CALLWNDPROC,
                    self.hook_proc,
                    Some((*self.module).into()),
                    thread_id,
                )?
            };
            thread._hook = unsafe { Owned::new(hook) };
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
    }

    /// Stops tracking a window, unhooking its thread when it was the last one there.
    fn forget(&mut self, hwnd: isize) {
        self.threads.retain(|_, thread| {
            thread.windows.remove(&hwnd);
            thread.attached.remove(&hwnd);
            !thread.windows.is_empty()
        });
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

/// The registered messages of the protocol.
struct Messages {
    attach: u32,
    detach: u32,
}

impl Messages {
    fn get() -> &'static Self {
        static MESSAGES: std::sync::LazyLock<Messages> = std::sync::LazyLock::new(|| unsafe {
            Messages {
                attach: RegisterWindowMessageW(&HSTRING::from(ATTACH_MESSAGE)),
                detach: RegisterWindowMessageW(&HSTRING::from(DETACH_MESSAGE)),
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
    if injection.is_none() {
        match Injection::load() {
            Ok(loaded) => *injection = Some(loaded),
            Err(err) => {
                log::error!("Can't load the notification center component: {err}");
                shared.failed.store(true, Ordering::SeqCst);
                return;
            }
        }
    }
    let Some(inj) = injection.as_mut() else {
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

fn reattach_all(injection: &mut Option<Injection>, shared: &Shared) {
    if !shared.enabled.load(Ordering::SeqCst) {
        return;
    }
    let generation = shared.icons_generation.load(Ordering::SeqCst);
    let Some(inj) = injection.as_mut() else {
        return;
    };
    inj.prune_dead();
    for hwnd in inj.windows() {
        send_and_verify_attach(inj, hwnd, generation, true);
    }
}

fn detach_all(injection: &mut Option<Injection>) {
    let Some(mut inj) = injection.take() else {
        return;
    };
    inj.prune_dead();
    let windows = inj.windows();
    for hwnd in &windows {
        send_detach(*hwnd);
    }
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
    match send_attach(hwnd, generation) {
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
                Ok(true) => match send_attach(hwnd, generation) {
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

/// Sends `ATTACH_MESSAGE` to a host window and checks whether our subclass acknowledged it.
fn send_attach(hwnd: isize, generation: usize) -> AttachReply {
    let mut result = 0usize;
    let taken = unsafe {
        SendMessageTimeoutW(
            HWND(hwnd as _),
            Messages::get().attach,
            WPARAM(generation),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            SEND_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    classify_attach_reply(taken.0, result)
}

fn send_detach(hwnd: isize) {
    let _ = unsafe {
        SendMessageTimeoutW(
            HWND(hwnd as _),
            Messages::get().detach,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            SEND_TIMEOUT_MS,
            None,
        )
    };
}

fn toggle_worker(existing: Option<isize>) {
    let lparam = hotkey_lparam(HOTKEY_MOD_WIN, HOTKEY_VK_A);
    let hotkey_posted = invoke_shell_hotkey(NOTIFICATION_CENTER_HOTKEY, lparam).is_ok();

    if let Some(center_hwnd) = existing {
        if hotkey_posted && wait_until(|| open_center().is_none(), CLOSE_VERIFY_TIMEOUT) {
            return;
        }
        log::debug!("Shell hotkey did not close notification center; falling back to Escape");
        close_center_with_escape(HWND(center_hwnd as _)).log_error();
    } else {
        if hotkey_posted && wait_until(|| open_center().is_some(), OPEN_VERIFY_TIMEOUT) {
            return;
        }
        log::debug!(
            "Shell hotkey did not open notification center; falling back to ms-actioncenter:"
        );
        if let Err(err) = std::process::Command::new("explorer.exe")
            .arg("ms-actioncenter:")
            .spawn()
        {
            log::error!("Failed to open native notification center via ms-actioncenter: {err}");
        }
    }
}

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(TOGGLE_POLL_INTERVAL.min(deadline - now));
    }
}

fn close_center_with_escape(hwnd: HWND) -> Result<()> {
    slu_utils::windows::set_foreground(hwnd.0 as isize)
        .map_err(|err| format!("Failed to focus notification center: {err}"))?;
    let inputs = [
        keyboard_input(VK_ESCAPE, KEYBD_EVENT_FLAGS(0)),
        keyboard_input(VK_ESCAPE, KEYEVENTF_KEYUP),
    ];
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

fn hotkey_lparam(modifiers: u16, vk: u16) -> LPARAM {
    LPARAM(((usize::from(vk) << 16) | usize::from(modifiers)) as isize)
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

/// Runs a hotkey of the shell (the `WM_HOTKEY` ids explorer registers for its Win + key
/// shortcuts), the same way the keyboard shortcut does.
fn invoke_shell_hotkey(id: usize, lparam: LPARAM) -> Result<()> {
    let shell = unsafe { FindWindowW(w!("ApplicationManager_ImmersiveShellWindow"), None)? };
    let (_pid, thread_id) = WindowsApi::window_thread_process_id(shell);

    unsafe extern "system" fn collect(hwnd: HWND, found: LPARAM) -> BOOL {
        let mut class = [0u16; 16];
        let len = unsafe { GetClassNameW(hwnd, &mut class) };
        if String::from_utf16_lossy(&class[..len.max(0) as usize]) == "WorkerW" {
            // SAFETY: `found` is the Vec passed below, alive for the whole enumeration.
            unsafe { (*(found.0 as *mut Vec<HWND>)).push(hwnd) };
        }
        true.into()
    }
    let mut workers: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumThreadWindows(
            thread_id,
            Some(collect),
            LPARAM(&mut workers as *mut Vec<HWND> as isize),
        );
    }
    if workers.is_empty() {
        return Err("the shell's hotkey window was not found".into());
    }
    for worker in workers {
        unsafe { PostMessageW(Some(worker), WM_HOTKEY, WPARAM(id), lparam)? };
    }
    Ok(())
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
    fn hotkey_lparam_packs_modifiers_and_vk() {
        assert_eq!(hotkey_lparam(0x0008, 0x41).0, 0x0041_0008);
    }

    #[test]
    fn classify_attach_reply_distinguishes_ack_timeout_and_unhandled() {
        assert_eq!(classify_attach_reply(0, 0), AttachReply::TimedOut);
        assert_eq!(classify_attach_reply(0, ATTACH_ACK), AttachReply::TimedOut);
        assert_eq!(classify_attach_reply(1, ATTACH_ACK), AttachReply::Ack);
        assert_eq!(classify_attach_reply(1, 0), AttachReply::NotHandled);
        assert_eq!(classify_attach_reply(1, 123), AttachReply::NotHandled);
    }
}
