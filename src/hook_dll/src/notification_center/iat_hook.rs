//! Patches regular and delay-load Import Address Table (IAT) slots in target Windows UI DLLs
//! loaded inside `ShellExperienceHost.exe` and `explorer.exe`.
//!
//! - `ShellExperienceHost.exe`: hooks `SetWindowPos` across UI DLLs so `SWP_NOSENDCHANGING` calls
//!   go through `window` before Win32 applies full-height bounds.
//! - `explorer.exe`: hooks `dwmapi` ordinal `#141` (`DwmpTransitionWindowWithRects`) in
//!   `twinui.pcshell.dll` so Action Center's open storyboard animates from the card's bounds.

use std::{
    ffi::c_void,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use windows::{
    Win32::{
        Foundation::{HMODULE, HWND},
        System::{
            LibraryLoader::{GetModuleHandleW, GetProcAddress},
            Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect},
        },
        UI::WindowsAndMessaging::{SET_WINDOW_POS_FLAGS, SetWindowPos},
    },
    core::{BOOL, PCWSTR, s, w},
};

const DOS_MAGIC: u16 = 0x5A4D;
const NT_SIGNATURE: u32 = 0x0000_4550;
const PE32_PLUS_MAGIC: u16 = 0x020B;
const DIR_IMPORT: usize = 1;
const DIR_DELAY_IMPORT: usize = 13;
const DELAY_ATTR_RVA_BASED: u32 = 1;
const ORDINAL_FLAG_64: u64 = 1 << 63;
const IMPORT_DESCRIPTOR_SIZE: usize = 20;
const DELAY_DESCRIPTOR_SIZE: usize = 32;
const THUNK_64_SIZE: usize = 8;
const MAX_IMPORT_NAME_LEN: usize = 256;

const HOOK_MODULES: &[PCWSTR] = &[
    w!("Windows.UI.Immersive.dll"),
    w!("Windows.UI.dll"),
    w!("Windows.UI.Xaml.dll"),
    w!("WindowManagementAPI.dll"),
    w!("twinapi.dll"),
];

pub type SetWindowPosFn =
    unsafe extern "system" fn(HWND, HWND, i32, i32, i32, i32, SET_WINDOW_POS_FLAGS) -> BOOL;

#[derive(Clone, Copy)]
enum ImportTarget<'a> {
    Name(&'a [u8]),
    Ordinal {
        dll_substr_lower: &'a [u8],
        ordinal: u16,
    },
}

trait PeView {
    fn limit(&self) -> usize;
    fn read_u8(&self, rva: usize) -> Option<u8>;

    fn read_u16(&self, rva: usize) -> Option<u16> {
        let b0 = self.read_u8(rva)?;
        let b1 = self.read_u8(rva.checked_add(1)?)?;
        Some(u16::from_le_bytes([b0, b1]))
    }

    fn read_u32(&self, rva: usize) -> Option<u32> {
        let b0 = self.read_u8(rva)?;
        let b1 = self.read_u8(rva.checked_add(1)?)?;
        let b2 = self.read_u8(rva.checked_add(2)?)?;
        let b3 = self.read_u8(rva.checked_add(3)?)?;
        Some(u32::from_le_bytes([b0, b1, b2, b3]))
    }

    fn read_u64(&self, rva: usize) -> Option<u64> {
        let lo = u64::from(self.read_u32(rva)?);
        let hi = u64::from(self.read_u32(rva.checked_add(4)?)?);
        Some(lo | (hi << 32))
    }

    fn matches_cstr(&self, rva: usize, target: &[u8]) -> bool {
        if target.len() >= MAX_IMPORT_NAME_LEN {
            return false;
        }
        let Some(end) = rva.checked_add(target.len()).and_then(|v| v.checked_add(1)) else {
            return false;
        };
        if end > self.limit() {
            return false;
        }
        for (i, &expected) in target.iter().enumerate() {
            if self.read_u8(rva + i) != Some(expected) {
                return false;
            }
        }
        self.read_u8(rva + target.len()) == Some(0)
    }

    /// Returns whether the NUL-terminated ASCII string at `rva` contains `needle_lower`.
    fn contains_ascii_ci(&self, rva: usize, needle_lower: &[u8]) -> bool {
        if needle_lower.is_empty() || needle_lower.len() >= MAX_IMPORT_NAME_LEN {
            return false;
        }
        let mut buf = [0u8; MAX_IMPORT_NAME_LEN];
        let mut len = 0usize;
        while len < MAX_IMPORT_NAME_LEN {
            let Some(pos) = rva.checked_add(len) else {
                return false;
            };
            let Some(byte) = self.read_u8(pos) else {
                return false;
            };
            if byte == 0 {
                return buf[..len]
                    .windows(needle_lower.len())
                    .any(|window| window == needle_lower);
            }
            buf[len] = byte.to_ascii_lowercase();
            len += 1;
        }
        false
    }
}

impl PeView for &[u8] {
    fn limit(&self) -> usize {
        self.len()
    }

    fn read_u8(&self, rva: usize) -> Option<u8> {
        self.get(rva).copied()
    }
}

#[cfg(target_arch = "x86_64")]
struct LoadedModule {
    base: *const u8,
    limit: usize,
}

#[cfg(target_arch = "x86_64")]
impl LoadedModule {
    /// # Safety
    /// `module` must be a currently loaded DLL base in this process that will remain mapped for the
    /// lifetime of the returned view.
    unsafe fn from_hmodule(module: HMODULE) -> Option<Self> {
        let base = module.0 as *const u8;
        if base.is_null() {
            return None;
        }
        let probe = Self {
            base,
            limit: 0x1000,
        };
        if probe.read_u16(0) != Some(DOS_MAGIC) {
            return None;
        }
        let e_lfanew = usize::try_from(probe.read_u32(0x3C)?).ok()?;
        if !(0x40..=0x1000).contains(&e_lfanew) {
            return None;
        }
        let header_end = e_lfanew.checked_add(24 + 240)?;
        let header_probe = Self {
            base,
            limit: header_end,
        };
        if header_probe.read_u32(e_lfanew) != Some(NT_SIGNATURE) {
            return None;
        }
        if header_probe.read_u16(e_lfanew + 24) != Some(PE32_PLUS_MAGIC) {
            return None;
        }
        let size_of_image = usize::try_from(header_probe.read_u32(e_lfanew + 24 + 56)?).ok()?;
        if size_of_image < header_end {
            return None;
        }
        Some(Self {
            base,
            limit: size_of_image,
        })
    }

    fn slot_ptr(&self, rva: usize) -> Option<*mut usize> {
        let end = rva.checked_add(size_of::<usize>())?;
        if end > self.limit {
            return None;
        }
        // SAFETY: `rva..rva+8` lies inside the mapped PE image.
        Some(unsafe { self.base.add(rva) as *mut usize })
    }
}

#[cfg(target_arch = "x86_64")]
impl PeView for LoadedModule {
    fn limit(&self) -> usize {
        self.limit
    }

    fn read_u8(&self, rva: usize) -> Option<u8> {
        if rva >= self.limit {
            return None;
        }
        // SAFETY: `rva < self.limit` stays within the mapped module image.
        Some(unsafe { std::ptr::read(self.base.add(rva)) })
    }
}

struct Pe64Header {
    limit: usize,
    data_dir_rva: usize,
    num_dirs: usize,
}

/// Resolves and caches the real `user32!SetWindowPos` address.
pub fn real_set_window_pos() -> Option<SetWindowPosFn> {
    static REAL: OnceLock<Option<usize>> = OnceLock::new();
    let addr = *REAL.get_or_init(|| unsafe {
        let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
        GetProcAddress(user32, s!("SetWindowPos")).map(|proc| proc as usize)
    });
    addr.map(|ptr| unsafe { std::mem::transmute::<usize, SetWindowPosFn>(ptr) })
}

/// Calls `user32!SetWindowPos` directly, bypassing our IAT hook (and falling back to the import
/// if `GetProcAddress` was unavailable).
pub unsafe fn call_real_set_window_pos(
    hwnd: HWND,
    after: HWND,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: SET_WINDOW_POS_FLAGS,
) -> BOOL {
    if let Some(real) = real_set_window_pos() {
        return unsafe { real(hwnd, after, x, y, cx, cy, flags) };
    }
    unsafe { SetWindowPos(hwnd, Some(after), x, y, cx, cy, flags) }
        .is_ok()
        .into()
}

/// Patches every loaded target module's regular and delay-load `SetWindowPos` IAT slots to `hook`.
#[cfg(target_arch = "x86_64")]
pub fn install(hook: SetWindowPosFn) {
    if real_set_window_pos().is_none() {
        return;
    }
    let hook_addr = hook as usize;
    for &module_name in HOOK_MODULES {
        install_slots(module_name, ImportTarget::Name(b"SetWindowPos"), hook_addr);
    }
}

#[cfg(not(target_arch = "x86_64"))]
pub fn install(_hook: SetWindowPosFn) {}

/// Restores `user32!SetWindowPos` only in slots that still point to `hook`, so a newer pinned
/// copy of this DLL never loses its hook during takeover.
#[cfg(target_arch = "x86_64")]
pub fn uninstall(hook: SetWindowPosFn) {
    let Some(real) = real_set_window_pos() else {
        return;
    };
    let hook_addr = hook as usize;
    let real_addr = real as usize;
    for &module_name in HOOK_MODULES {
        uninstall_slots(
            module_name,
            ImportTarget::Name(b"SetWindowPos"),
            hook_addr,
            real_addr,
        );
    }
}

#[cfg(not(target_arch = "x86_64"))]
pub fn uninstall(_hook: SetWindowPosFn) {}

/// Patches every regular and RVA-based delay-load IAT slot importing `ordinal` from a DLL whose
/// name contains `dll_substr_lower` (case-insensitively) inside loaded `module_name`.
#[cfg(target_arch = "x86_64")]
pub fn install_ordinal(
    module_name: PCWSTR,
    dll_substr_lower: &[u8],
    ordinal: u16,
    hook_addr: usize,
) -> bool {
    install_slots(
        module_name,
        ImportTarget::Ordinal {
            dll_substr_lower,
            ordinal,
        },
        hook_addr,
    )
}

#[cfg(not(target_arch = "x86_64"))]
pub fn install_ordinal(
    _module_name: PCWSTR,
    _dll_substr_lower: &[u8],
    _ordinal: u16,
    _hook_addr: usize,
) -> bool {
    false
}

/// Restores `real_addr` only in matching ordinal IAT slots that still point to `hook_addr`.
#[cfg(target_arch = "x86_64")]
pub fn uninstall_ordinal(
    module_name: PCWSTR,
    dll_substr_lower: &[u8],
    ordinal: u16,
    hook_addr: usize,
    real_addr: usize,
) {
    uninstall_slots(
        module_name,
        ImportTarget::Ordinal {
            dll_substr_lower,
            ordinal,
        },
        hook_addr,
        real_addr,
    );
}

#[cfg(not(target_arch = "x86_64"))]
pub fn uninstall_ordinal(
    _module_name: PCWSTR,
    _dll_substr_lower: &[u8],
    _ordinal: u16,
    _hook_addr: usize,
    _real_addr: usize,
) {
}

#[cfg(target_arch = "x86_64")]
fn install_slots(module_name: PCWSTR, target: ImportTarget<'_>, hook_addr: usize) -> bool {
    let Ok(module) = (unsafe { GetModuleHandleW(module_name) }) else {
        return false;
    };
    let Some(view) = (unsafe { LoadedModule::from_hmodule(module) }) else {
        return false;
    };
    let mut patched = false;
    for rva in find_import_slots_in(&view, target) {
        let Some(slot_ptr) = view.slot_ptr(rva) else {
            continue;
        };
        // SAFETY: IAT slot is 8-byte aligned inside the module's import table.
        let slot = unsafe { AtomicUsize::from_ptr(slot_ptr) };
        if slot.load(Ordering::Acquire) == hook_addr {
            patched = true;
            continue;
        }
        if patch_slot(slot_ptr, |slot| {
            slot.store(hook_addr, Ordering::SeqCst);
        }) {
            patched = true;
        }
    }
    patched
}

#[cfg(target_arch = "x86_64")]
fn uninstall_slots(
    module_name: PCWSTR,
    target: ImportTarget<'_>,
    hook_addr: usize,
    real_addr: usize,
) {
    let Ok(module) = (unsafe { GetModuleHandleW(module_name) }) else {
        return;
    };
    let Some(view) = (unsafe { LoadedModule::from_hmodule(module) }) else {
        return;
    };
    for rva in find_import_slots_in(&view, target) {
        let Some(slot_ptr) = view.slot_ptr(rva) else {
            continue;
        };
        // SAFETY: IAT slot is 8-byte aligned inside the module's import table.
        let slot = unsafe { AtomicUsize::from_ptr(slot_ptr) };
        if slot.load(Ordering::Acquire) != hook_addr {
            continue;
        }
        let _ = patch_slot(slot_ptr, |slot| {
            let _ =
                slot.compare_exchange(hook_addr, real_addr, Ordering::SeqCst, Ordering::Acquire);
        });
    }
}

#[cfg(target_arch = "x86_64")]
fn patch_slot(slot_ptr: *mut usize, update: impl FnOnce(&AtomicUsize)) -> bool {
    let mut old = PAGE_PROTECTION_FLAGS::default();
    let ok = unsafe {
        VirtualProtect(
            slot_ptr as *const c_void,
            size_of::<usize>(),
            PAGE_READWRITE,
            &mut old,
        )
    };
    if ok.is_err() {
        return false;
    }
    // SAFETY: VirtualProtect succeeded for `size_of::<usize>()` bytes at `slot_ptr`.
    let slot = unsafe { AtomicUsize::from_ptr(slot_ptr) };
    update(slot);
    let mut dummy = PAGE_PROTECTION_FLAGS::default();
    let _ = unsafe {
        VirtualProtect(
            slot_ptr as *const c_void,
            size_of::<usize>(),
            old,
            &mut dummy,
        )
    };
    true
}

/// Finds the RVA of every PE32+ regular or RVA-based delay-load IAT slot importing `target_name`.
#[cfg(test)]
fn find_import_slots(image: &[u8], target_name: &[u8]) -> Vec<usize> {
    find_import_slots_in(&image, ImportTarget::Name(target_name))
}

/// Finds the RVA of every PE32+ regular or RVA-based delay-load IAT slot importing `ordinal`
/// from a DLL matching `dll_substr_lower`.
#[cfg(test)]
fn find_ordinal_import_slots(image: &[u8], dll_substr_lower: &[u8], ordinal: u16) -> Vec<usize> {
    find_import_slots_in(
        &image,
        ImportTarget::Ordinal {
            dll_substr_lower,
            ordinal,
        },
    )
}

fn find_import_slots_in<V: PeView>(view: &V, target: ImportTarget<'_>) -> Vec<usize> {
    let mut slots = Vec::new();
    let Some(header) = parse_pe64_header(view) else {
        return slots;
    };

    if header.num_dirs > DIR_IMPORT
        && let Some((imp_rva, _)) = read_data_dir(view, header.data_dir_rva, DIR_IMPORT)
    {
        collect_regular_imports(view, header.limit, imp_rva, target, &mut slots);
    }

    if header.num_dirs > DIR_DELAY_IMPORT
        && let Some((delay_rva, _)) = read_data_dir(view, header.data_dir_rva, DIR_DELAY_IMPORT)
    {
        collect_delay_imports(view, header.limit, delay_rva, target, &mut slots);
    }

    slots
}

fn parse_pe64_header<V: PeView>(view: &V) -> Option<Pe64Header> {
    if view.read_u16(0) != Some(DOS_MAGIC) {
        return None;
    }
    let e_lfanew = usize::try_from(view.read_u32(0x3C)?).ok()?;
    if !(0x40..=0x1000).contains(&e_lfanew) {
        return None;
    }
    let opt = e_lfanew.checked_add(24)?;
    if view.read_u32(e_lfanew) != Some(NT_SIGNATURE) {
        return None;
    }
    if view.read_u16(opt) != Some(PE32_PLUS_MAGIC) {
        return None;
    }
    let size_of_image = usize::try_from(view.read_u32(opt.checked_add(56)?)?).ok()?;
    let limit = view.limit().min(size_of_image);
    let data_dir_rva = opt.checked_add(112)?;
    if data_dir_rva > limit {
        return None;
    }
    let num_dirs = usize::try_from(view.read_u32(opt.checked_add(108)?)?).ok()?;
    Some(Pe64Header {
        limit,
        data_dir_rva,
        num_dirs,
    })
}

fn read_data_dir<V: PeView>(view: &V, data_dir_rva: usize, index: usize) -> Option<(usize, usize)> {
    let entry_rva = data_dir_rva.checked_add(index.checked_mul(8)?)?;
    let rva = usize::try_from(view.read_u32(entry_rva)?).ok()?;
    let size = usize::try_from(view.read_u32(entry_rva.checked_add(4)?)?).ok()?;
    (rva != 0).then_some((rva, size))
}

fn collect_regular_imports<V: PeView>(
    view: &V,
    limit: usize,
    imp_rva: usize,
    target: ImportTarget<'_>,
    slots: &mut Vec<usize>,
) {
    let mut off = imp_rva;
    while off
        .checked_add(IMPORT_DESCRIPTOR_SIZE)
        .is_some_and(|e| e <= limit)
    {
        let Some(orig_first_thunk) = view.read_u32(off).and_then(|v| usize::try_from(v).ok())
        else {
            break;
        };
        let Some(name_rva) = view.read_u32(off + 12) else {
            break;
        };
        let Some(first_thunk) = view
            .read_u32(off + 16)
            .and_then(|v| usize::try_from(v).ok())
        else {
            break;
        };
        if name_rva == 0 {
            break;
        }
        let int_rva = if orig_first_thunk != 0 {
            orig_first_thunk
        } else {
            first_thunk
        };
        if int_rva != 0 && first_thunk != 0 && descriptor_matches_target(view, name_rva, target) {
            collect_matching_thunks(view, limit, int_rva, first_thunk, target, slots);
        }
        let Some(next) = off.checked_add(IMPORT_DESCRIPTOR_SIZE) else {
            break;
        };
        off = next;
    }
}

fn collect_delay_imports<V: PeView>(
    view: &V,
    limit: usize,
    delay_rva: usize,
    target: ImportTarget<'_>,
    slots: &mut Vec<usize>,
) {
    let mut off = delay_rva;
    while off
        .checked_add(DELAY_DESCRIPTOR_SIZE)
        .is_some_and(|e| e <= limit)
    {
        let Some(attributes) = view.read_u32(off) else {
            break;
        };
        let Some(dll_name_rva) = view.read_u32(off + 4) else {
            break;
        };
        let Some(iat_rva) = view
            .read_u32(off + 12)
            .and_then(|v| usize::try_from(v).ok())
        else {
            break;
        };
        let Some(int_rva) = view
            .read_u32(off + 16)
            .and_then(|v| usize::try_from(v).ok())
        else {
            break;
        };
        if dll_name_rva == 0 {
            break;
        }
        if (attributes & DELAY_ATTR_RVA_BASED) != 0
            && int_rva != 0
            && iat_rva != 0
            && descriptor_matches_target(view, dll_name_rva, target)
        {
            collect_matching_thunks(view, limit, int_rva, iat_rva, target, slots);
        }
        let Some(next) = off.checked_add(DELAY_DESCRIPTOR_SIZE) else {
            break;
        };
        off = next;
    }
}

fn descriptor_matches_target<V: PeView>(
    view: &V,
    dll_name_rva: u32,
    target: ImportTarget<'_>,
) -> bool {
    match target {
        ImportTarget::Name(_) => true,
        ImportTarget::Ordinal {
            dll_substr_lower, ..
        } => usize::try_from(dll_name_rva)
            .is_ok_and(|rva| view.contains_ascii_ci(rva, dll_substr_lower)),
    }
}

fn collect_matching_thunks<V: PeView>(
    view: &V,
    limit: usize,
    int_rva: usize,
    iat_rva: usize,
    target: ImportTarget<'_>,
    slots: &mut Vec<usize>,
) {
    let mut idx = 0usize;
    while let Some(delta) = idx.checked_mul(THUNK_64_SIZE) {
        let Some(t_rva) = int_rva.checked_add(delta) else {
            break;
        };
        let Some(slot_rva) = iat_rva.checked_add(delta) else {
            break;
        };
        if t_rva.checked_add(THUNK_64_SIZE).is_none_or(|e| e > limit)
            || slot_rva
                .checked_add(THUNK_64_SIZE)
                .is_none_or(|e| e > limit)
        {
            break;
        }
        let Some(val) = view.read_u64(t_rva) else {
            break;
        };
        if val == 0 {
            break;
        }
        let matched = match target {
            ImportTarget::Name(target_name) => {
                (val & ORDINAL_FLAG_64) == 0
                    && usize::try_from(val)
                        .ok()
                        .filter(|&hint_rva| hint_rva < limit)
                        .and_then(|hint_rva| hint_rva.checked_add(2))
                        .is_some_and(|name_rva| view.matches_cstr(name_rva, target_name))
            }
            ImportTarget::Ordinal { ordinal, .. } => {
                (val & ORDINAL_FLAG_64) != 0 && (val & 0xFFFF) as u16 == ordinal
            }
        };
        if matched {
            slots.push(slot_rva);
        }
        idx += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_u16(buf: &mut [u8], off: usize, val: u16) {
        buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
    }

    fn put_u32(buf: &mut [u8], off: usize, val: u32) {
        buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    fn put_u64(buf: &mut [u8], off: usize, val: u64) {
        buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
    }

    fn put_hint_name(buf: &mut [u8], rva: usize, name: &[u8]) {
        put_u16(buf, rva, 0);
        buf[rva + 2..rva + 2 + name.len()].copy_from_slice(name);
        buf[rva + 2 + name.len()] = 0;
    }

    fn build_pe64_skeleton(size: usize) -> Vec<u8> {
        let mut buf = vec![0u8; size];
        let e_lfanew = 0x80usize;
        put_u16(&mut buf, 0, DOS_MAGIC);
        put_u32(&mut buf, 0x3C, e_lfanew as u32);
        put_u32(&mut buf, e_lfanew, NT_SIGNATURE);
        let opt = e_lfanew + 24;
        put_u16(&mut buf, opt, PE32_PLUS_MAGIC);
        put_u32(&mut buf, opt + 56, size as u32);
        put_u32(&mut buf, opt + 108, 16);
        buf
    }

    #[test]
    fn finds_regular_iat_slot_ignoring_ordinals_and_other_functions() {
        let mut pe = build_pe64_skeleton(0x1000);
        let dir_rva = 0x80 + 24 + 112;
        let imp_rva = 0x400;
        put_u32(&mut pe, dir_rva + DIR_IMPORT * 8, imp_rva as u32);
        put_u32(&mut pe, dir_rva + DIR_IMPORT * 8 + 4, 40);

        let int_rva = 0x480;
        let iat_rva = 0x500;
        let dll_name_rva = 0x580;
        pe[dll_name_rva..dll_name_rva + 11].copy_from_slice(b"USER32.dll\0");

        put_u32(&mut pe, imp_rva, int_rva as u32);
        put_u32(&mut pe, imp_rva + 12, dll_name_rva as u32);
        put_u32(&mut pe, imp_rva + 16, iat_rva as u32);

        put_hint_name(&mut pe, 0x600, b"MoveWindow");
        put_hint_name(&mut pe, 0x630, b"SetWindowPos");

        // Entry 0: ordinal import (must be skipped)
        put_u64(&mut pe, int_rva, ORDINAL_FLAG_64 | 42);
        // Entry 1: MoveWindow (different function)
        put_u64(&mut pe, int_rva + 8, 0x600);
        // Entry 2: SetWindowPos -> IAT slot at iat_rva + 16
        put_u64(&mut pe, int_rva + 16, 0x630);
        put_u64(&mut pe, int_rva + 24, 0);

        assert_eq!(find_import_slots(&pe, b"SetWindowPos"), vec![iat_rva + 16]);
    }

    #[test]
    fn finds_rva_delay_load_slot_and_skips_va_descriptors() {
        let mut pe = build_pe64_skeleton(0x1000);
        let dir_rva = 0x80 + 24 + 112;
        let delay_rva = 0x400;
        put_u32(&mut pe, dir_rva + DIR_DELAY_IMPORT * 8, delay_rva as u32);
        put_u32(&mut pe, dir_rva + DIR_DELAY_IMPORT * 8 + 4, 96);

        let va_int_rva = 0x500;
        let va_iat_rva = 0x540;
        let rva_int_rva = 0x600;
        let rva_iat_rva = 0x640;
        let dll_name_rva = 0x700;
        pe[dll_name_rva..dll_name_rva + 11].copy_from_slice(b"USER32.dll\0");
        put_hint_name(&mut pe, 0x740, b"SetWindowPos");

        // Descriptor 0: attributes == 0 (legacy VA-based, ignored)
        put_u32(&mut pe, delay_rva, 0);
        put_u32(&mut pe, delay_rva + 4, dll_name_rva as u32);
        put_u32(&mut pe, delay_rva + 12, va_iat_rva as u32);
        put_u32(&mut pe, delay_rva + 16, va_int_rva as u32);
        put_u64(&mut pe, va_int_rva, 0x740);

        // Descriptor 1: attributes == 1 (RVA-based, matched)
        let d1 = delay_rva + DELAY_DESCRIPTOR_SIZE;
        put_u32(&mut pe, d1, DELAY_ATTR_RVA_BASED);
        put_u32(&mut pe, d1 + 4, dll_name_rva as u32);
        put_u32(&mut pe, d1 + 12, rva_iat_rva as u32);
        put_u32(&mut pe, d1 + 16, rva_int_rva as u32);
        put_u64(&mut pe, rva_int_rva, 0x740);

        assert_eq!(find_import_slots(&pe, b"SetWindowPos"), vec![rva_iat_rva]);
    }

    #[test]
    fn ignores_malformed_or_out_of_bounds_pe_inputs() {
        assert!(find_import_slots(&[], b"SetWindowPos").is_empty());
        assert!(find_import_slots(&[0u8; 64], b"SetWindowPos").is_empty());

        let mut bad_magic = build_pe64_skeleton(0x400);
        put_u16(&mut bad_magic, 0x80 + 24, 0x010B); // PE32, not PE32+
        assert!(find_import_slots(&bad_magic, b"SetWindowPos").is_empty());

        let mut oob = build_pe64_skeleton(0x400);
        let dir_rva = 0x80 + 24 + 112;
        put_u32(&mut oob, dir_rva + DIR_IMPORT * 8, 0xFFFF_FFF0);
        assert!(find_import_slots(&oob, b"SetWindowPos").is_empty());
    }

    #[test]
    fn finds_ordinal_import_in_regular_and_delay_tables_matching_dll_case_insensitively() {
        let mut pe = build_pe64_skeleton(0x1000);
        let dir_rva = 0x80 + 24 + 112;

        // Regular import directory: USER32.dll (#141) + DwMApI.dll (#140, #141)
        let imp_rva = 0x400;
        put_u32(&mut pe, dir_rva + DIR_IMPORT * 8, imp_rva as u32);
        put_u32(&mut pe, dir_rva + DIR_IMPORT * 8 + 4, 60);

        let user32_name = 0x500;
        pe[user32_name..user32_name + 11].copy_from_slice(b"USER32.dll\0");
        let user32_int = 0x520;
        let user32_iat = 0x540;
        put_u32(&mut pe, imp_rva, user32_int as u32);
        put_u32(&mut pe, imp_rva + 12, user32_name as u32);
        put_u32(&mut pe, imp_rva + 16, user32_iat as u32);
        put_u64(&mut pe, user32_int, ORDINAL_FLAG_64 | 141);

        let dwm_name = 0x560;
        pe[dwm_name..dwm_name + 11].copy_from_slice(b"DwMApI.dll\0");
        let dwm_int = 0x580;
        let dwm_iat = 0x5A0;
        let d_reg = imp_rva + IMPORT_DESCRIPTOR_SIZE;
        put_u32(&mut pe, d_reg, dwm_int as u32);
        put_u32(&mut pe, d_reg + 12, dwm_name as u32);
        put_u32(&mut pe, d_reg + 16, dwm_iat as u32);
        put_u64(&mut pe, dwm_int, ORDINAL_FLAG_64 | 140);
        put_u64(&mut pe, dwm_int + 8, ORDINAL_FLAG_64 | 141);

        // Delay-load import directory: ext-ms-win-dwmapi-ext-l1-1-0.dll (DwmFlush, #140, #141)
        let delay_rva = 0x700;
        put_u32(&mut pe, dir_rva + DIR_DELAY_IMPORT * 8, delay_rva as u32);
        put_u32(&mut pe, dir_rva + DIR_DELAY_IMPORT * 8 + 4, 64);

        let ext_name = 0x780;
        let ext_bytes = b"ext-ms-win-dwmapi-ext-l1-1-0.dll\0";
        pe[ext_name..ext_name + ext_bytes.len()].copy_from_slice(ext_bytes);
        put_hint_name(&mut pe, 0x7C0, b"DwmFlush");
        let dly_int = 0x800;
        let dly_iat = 0x840;
        put_u32(&mut pe, delay_rva, DELAY_ATTR_RVA_BASED);
        put_u32(&mut pe, delay_rva + 4, ext_name as u32);
        put_u32(&mut pe, delay_rva + 12, dly_iat as u32);
        put_u32(&mut pe, delay_rva + 16, dly_int as u32);
        put_u64(&mut pe, dly_int, 0x7C0);
        put_u64(&mut pe, dly_int + 8, ORDINAL_FLAG_64 | 140);
        put_u64(&mut pe, dly_int + 16, ORDINAL_FLAG_64 | 141);

        assert_eq!(
            find_ordinal_import_slots(&pe, b"dwmapi", 141),
            vec![dwm_iat + 8, dly_iat + 16]
        );
        assert!(find_ordinal_import_slots(&pe, b"", 141).is_empty());
    }
}
