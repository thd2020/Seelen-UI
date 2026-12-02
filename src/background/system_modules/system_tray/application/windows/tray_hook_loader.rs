use std::{
    fs::OpenOptions,
    io::Write,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use slu_utils::checksums::calculate_sha256;
use windows::{
    Win32::{
        Foundation::{HMODULE, HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::{GetProcAddress, LoadLibraryW},
        UI::WindowsAndMessaging::{GetPropW, HHOOK, SetWindowsHookExW, WH_CALLWNDPROC},
    },
    core::{PCWSTR, w},
};
use windows_core::Owned;

use crate::{
    error::{Result, ResultLogExt},
    system_modules::system_tray::application::windows::util::Util,
    utils::constants::SEELEN_COMMON,
    windows_api::WindowsApi,
};

const DLL_FOLDER: &str = "tray-hook";
const DLL_NAME: &str = "sluhk.dll";

/// Type for the CallWndProc hook procedure exported by the DLL.
type GetMsgProcFn = unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT;

// SAFETY: HHOOK is a Windows handle that is safe to share between threads
// even though it contains a raw pointer internally.
unsafe impl Send for TrayHookLoader {}
unsafe impl Sync for TrayHookLoader {}

pub struct TrayHookLoader {
    shell_tray_hwnd: isize,
    // Drop order matches declaration order: hook is uninstalled before DLL is freed.
    _hook_handle: Option<Owned<HHOOK>>,
    _dll_handle: Option<Owned<HMODULE>>,
}

impl TrayHookLoader {
    /// Finds the current native taskbar, installs the tray hook, and broadcasts refresh messages.
    pub fn new() -> Result<Self> {
        let shell_tray = WindowsApi::find_window(None, None, None, Some("Shell_TrayWnd"))?;
        let loader = Self::install(shell_tray)?;
        Self::refresh();
        Ok(loader)
    }

    /// Loads `sluhk.dll` and installs `WH_CALLWNDPROC` on `shell_tray`'s thread without
    /// broadcasting `TaskbarCreated`.
    pub fn install(shell_tray: HWND) -> Result<Self> {
        let dll_path = Self::get_dll_path()?;
        let dll_handle = Self::load_dll(&dll_path)?;
        let call_msg_proc = Self::get_proc_address::<GetMsgProcFn>(*dll_handle, "CallWndProc")?;

        let (_pid, thread_id) = WindowsApi::window_thread_process_id(shell_tray);
        Self::log_taskband_info(shell_tray, thread_id);

        let hook_handle = unsafe {
            SetWindowsHookExW(
                WH_CALLWNDPROC,
                Some(call_msg_proc),
                Some((*dll_handle).into()),
                thread_id,
            )
            .map_err(|e| format!("Failed to install hook: {:?}", e))?
        };

        log::info!("Tray hook DLL loaded and installed successfully");

        Ok(Self {
            shell_tray_hwnd: shell_tray.0 as isize,
            _hook_handle: Some(unsafe { Owned::new(hook_handle) }),
            _dll_handle: Some(dll_handle),
        })
    }

    /// Broadcasts `TaskbarCreated` and `TaskbarButtonCreated` so running apps re-register state.
    pub fn refresh() {
        Util::refresh_tray_icons().log_error();
        Util::refresh_taskbar_buttons().log_error();
    }

    pub fn shell_tray_hwnd(&self) -> isize {
        self.shell_tray_hwnd
    }

    /// Diagnostic: the hook is only installed on the `Shell_TrayWnd` thread, so `ITaskbarList3`
    /// messages sent to the taskband are only captured if both windows share the same thread.
    fn log_taskband_info(shell_tray: HWND, tray_thread_id: u32) {
        let taskband = HWND(unsafe { GetPropW(shell_tray, w!("TaskbandHWND")) }.0);
        if taskband.is_invalid() {
            log::warn!("TaskbandHWND prop not found on Shell_TrayWnd");
            return;
        }
        let (_pid, taskband_thread_id) = WindowsApi::window_thread_process_id(taskband);
        log::info!(
            "TaskbandHWND: {:?}, class: {:?}, same thread as Shell_TrayWnd: {}",
            taskband,
            WindowsApi::get_class(taskband),
            taskband_thread_id == tray_thread_id
        );
    }

    /// Stages `sluhk.dll` to a content-hashed path under the temp directory so live Explorer
    /// processes never collide on or overwrite an in-use hook DLL path across updates.
    fn get_dll_path() -> Result<PathBuf> {
        let exe_path = std::env::current_exe()?;
        let exe_dir = exe_path
            .parent()
            .ok_or("Failed to get executable directory")?;

        let source_dll_path = exe_dir.join(DLL_NAME);
        if !source_dll_path.exists() {
            return Err(format!("DLL not found at: {}", source_dll_path.display()).into());
        }

        let content = std::fs::read(&source_dll_path)?;
        let temp_root = SEELEN_COMMON.app_temp_dir();
        let _ = std::fs::remove_file(temp_root.join(DLL_NAME));
        let staged_dir = temp_root.join(DLL_FOLDER);
        std::fs::create_dir_all(&staged_dir)?;

        let target_dll_path = stage_dll_in_dir(&staged_dir, &content, std::process::id())?;
        log::info!(
            "Tray hook DLL staged from {} to {}",
            source_dll_path.display(),
            target_dll_path.display()
        );

        Ok(target_dll_path)
    }

    /// Loads the DLL into memory.
    fn load_dll(path: &Path) -> Result<Owned<HMODULE>> {
        let path_wide: Vec<u16> = path
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            let handle = LoadLibraryW(PCWSTR(path_wide.as_ptr()))?;
            Ok(Owned::new(handle))
        }
    }

    /// Gets the address of an exported function.
    fn get_proc_address<F>(dll_handle: HMODULE, name: &str) -> Result<F> {
        let name_cstr = std::ffi::CString::new(name)
            .map_err(|e| format!("Invalid function name '{}': {}", name, e))?;

        unsafe {
            let proc_addr =
                GetProcAddress(dll_handle, windows::core::PCSTR(name_cstr.as_ptr() as _));

            match proc_addr {
                Some(addr) => Ok(std::mem::transmute_copy(&addr)),
                None => Err(format!("Failed to get proc address for: {}", name).into()),
            }
        }
    }
}

impl Drop for TrayHookLoader {
    fn drop(&mut self) {
        // Owned<HHOOK> calls UnhookWindowsHookEx, Owned<HMODULE> calls FreeLibrary automatically.
        // Fields drop in declaration order: hook_handle first, then _dll_handle.
        log::info!("Tray hook unloaded");
    }
}

fn stage_dll_in_dir(dir: &Path, content: &[u8], pid: u32) -> Result<PathBuf> {
    let hash = calculate_sha256(content);
    let primary_name = format!("sluhk-{hash}.dll");
    let primary = dir.join(&primary_name);

    if std::fs::read(&primary).ok().as_deref() == Some(content) {
        remove_old_copies(dir, &primary_name);
        return Ok(primary);
    }

    let _ = std::fs::remove_file(&primary);
    if write_exclusive(&primary, content).is_ok() {
        remove_old_copies(dir, &primary_name);
        return Ok(primary);
    }

    for idx in 0u32..8 {
        let name = format!("sluhk-{hash}-{pid}-{idx}.dll");
        let candidate = dir.join(&name);
        if std::fs::read(&candidate).ok().as_deref() == Some(content)
            || write_exclusive(&candidate, content).is_ok()
        {
            remove_old_copies(dir, &name);
            return Ok(candidate);
        }
    }

    Err(format!("Failed to stage tray hook DLL in {}", dir.display()).into())
}

fn write_exclusive(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(path)?;
    file.write_all(content)?;
    file.sync_all()
}

fn remove_old_copies(dir: &Path, keep: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name != keep && name.starts_with("sluhk-") && name.ends_with(".dll") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "seelen-tray-hook-{label}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn stage_reuses_identical_file_and_cleans_stale_copies() {
        let dir = TempDir::new("stage");
        let stale = dir.0.join("sluhk-old.dll");
        std::fs::write(&stale, b"old").expect("write stale");

        let payload = b"dll-payload-v1";
        let first = stage_dll_in_dir(&dir.0, payload, 1234).expect("first stage");
        assert!(!stale.exists(), "stale DLL copy should be removed");
        assert_eq!(std::fs::read(&first).expect("read staged"), payload);

        let second = stage_dll_in_dir(&dir.0, payload, 1234).expect("reuse stage");
        assert_eq!(first, second);
    }

    #[test]
    fn stage_falls_back_when_primary_target_is_locked() {
        let dir = TempDir::new("fallback");
        let payload = b"dll-payload-v2";
        let hash = calculate_sha256(payload);
        let primary = dir.0.join(format!("sluhk-{hash}.dll"));

        // Lock primary path with different contents so read mismatches and exclusive removal fails.
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&primary)
            .expect("open lock");

        let staged = stage_dll_in_dir(&dir.0, payload, 4321).expect("fallback stage");
        assert_ne!(staged, primary);
        assert!(
            staged
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&format!("sluhk-{hash}-4321-"))),
            "expected pid-scoped fallback path, got {}",
            staged.display()
        );
        assert_eq!(std::fs::read(&staged).expect("read fallback"), payload);
        drop(lock);
    }
}
