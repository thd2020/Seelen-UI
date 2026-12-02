//! Queries and subscribes to Windows Notification Facility (`WNF`) shell notification count.
//!
//! Windows 10's Action Center maintains its unseen toast count in `WNF_SHEL_NOTIFICATIONS`
//! (updated by `NotificationController.dll`). When Seelen UI delegates banners and the
//! notification center back to Windows, reading this state keeps the toolbar bell badge aligned
//! with what Action Center actually displays, instead of counting orphaned `wpndatabase.db` rows.

use std::ffi::c_void;

use windows::{
    Win32::{
        Foundation::STATUS_SUCCESS,
        System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
    },
    core::{PCSTR, s, w},
};

use super::WindowsApi;
use crate::error::Result;

/// `WNF_SHEL_NOTIFICATIONS` (`{ 0xA3BC1035, 0x0D83063E }`).
const WNF_SHEL_NOTIFICATIONS: u64 = (0x0D83_063E_u64 << 32) | 0xA3BC_1035_u64;

type BadgeCallback = Box<dyn Fn(u32) + Send + Sync>;

type NtQueryWnfStateDataFn = unsafe extern "system" fn(
    state_name: *const u64,
    type_id: *const c_void,
    explicit_scope: *const c_void,
    change_stamp: *mut u32,
    buffer: *mut c_void,
    buffer_size: *mut u32,
) -> i32;

type WnfUserCallback = unsafe extern "system" fn(
    state_name: u64,
    change_stamp: u32,
    type_id: *const c_void,
    callback_context: *mut c_void,
    buffer: *const c_void,
    length: u32,
) -> i32;

type RtlSubscribeWnfStateChangeNotificationFn = unsafe extern "system" fn(
    subscription: *mut *mut c_void,
    state_name: u64,
    change_stamp: u32,
    callback: WnfUserCallback,
    callback_context: *mut c_void,
    type_id: *const c_void,
    serialization_group: u32,
    unknown: u32,
) -> i32;

type RtlUnsubscribeWnfNotificationWaitForCompletionFn =
    unsafe extern "system" fn(subscription: *mut c_void) -> i32;

/// Keeps a WNF change subscription alive for `WNF_SHEL_NOTIFICATIONS` and unsubscribes on drop.
pub struct WnfNotificationsWatcher {
    subscription: *mut c_void,
    context: *mut BadgeCallback,
}

// SAFETY: `RtlSubscribeWnfStateChangeNotification` handles thread-safe callback delivery and
// `RtlUnsubscribeWnfNotificationWaitForCompletion` waits for in-flight callbacks from any thread.
unsafe impl Send for WnfNotificationsWatcher {}
unsafe impl Sync for WnfNotificationsWatcher {}

impl WnfNotificationsWatcher {
    pub fn new<F>(on_change: F) -> Result<Self>
    where
        F: Fn(u32) + Send + Sync + 'static,
    {
        let subscribe: RtlSubscribeWnfStateChangeNotificationFn = unsafe {
            ntdll_symbol(
                s!("RtlSubscribeWnfStateChangeNotification"),
                "RtlSubscribeWnfStateChangeNotification",
            )?
        };
        let (_, stamp) = query_state_with_stamp()?;

        let boxed: BadgeCallback = Box::new(on_change);
        let context = Box::into_raw(Box::new(boxed));
        let mut subscription: *mut c_void = std::ptr::null_mut();

        let status = unsafe {
            subscribe(
                &mut subscription,
                WNF_SHEL_NOTIFICATIONS,
                stamp,
                wnf_callback,
                context.cast(),
                std::ptr::null(),
                0,
                0,
            )
        };
        if status != STATUS_SUCCESS.0 {
            // Reclaim the leaked callback box before returning the error.
            unsafe { drop(Box::from_raw(context)) };
            return Err(format!(
                "RtlSubscribeWnfStateChangeNotification failed: 0x{:08x}",
                status as u32
            )
            .into());
        }

        Ok(Self {
            subscription,
            context,
        })
    }
}

impl Drop for WnfNotificationsWatcher {
    fn drop(&mut self) {
        if !self.subscription.is_null() {
            if let Ok(unsubscribe) = unsafe {
                ntdll_symbol::<RtlUnsubscribeWnfNotificationWaitForCompletionFn>(
                    s!("RtlUnsubscribeWnfNotificationWaitForCompletion"),
                    "RtlUnsubscribeWnfNotificationWaitForCompletion",
                )
            } {
                // Waits for any running callback before we free `self.context`.
                unsafe {
                    unsubscribe(self.subscription);
                }
            }
            self.subscription = std::ptr::null_mut();
        }
        if !self.context.is_null() {
            unsafe { drop(Box::from_raw(self.context)) };
            self.context = std::ptr::null_mut();
        }
    }
}

impl WindowsApi {
    /// Returns the unseen notification count published by Windows Action Center via WNF.
    pub fn get_shell_notifications_count() -> Result<u32> {
        let (count, _) = query_state_with_stamp()?;
        Ok(count)
    }
}

fn query_state_with_stamp() -> Result<(u32, u32)> {
    let query: NtQueryWnfStateDataFn =
        unsafe { ntdll_symbol(s!("NtQueryWnfStateData"), "NtQueryWnfStateData")? };
    let mut stamp = 0u32;
    let mut buf = [0u8; 16];
    let mut buf_size = buf.len() as u32;
    let status = unsafe {
        query(
            &WNF_SHEL_NOTIFICATIONS,
            std::ptr::null(),
            std::ptr::null(),
            &mut stamp,
            buf.as_mut_ptr().cast(),
            &mut buf_size,
        )
    };
    if status != STATUS_SUCCESS.0 {
        return Err(format!("NtQueryWnfStateData failed: 0x{:08x}", status as u32).into());
    }
    let len = (buf_size as usize).min(buf.len());
    Ok((parse_u32_payload(&buf[..len]), stamp))
}

fn parse_u32_payload(bytes: &[u8]) -> u32 {
    if bytes.len() >= 4 {
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    } else {
        0
    }
}

unsafe extern "system" fn wnf_callback(
    state_name: u64,
    _change_stamp: u32,
    _type_id: *const c_void,
    callback_context: *mut c_void,
    buffer: *const c_void,
    length: u32,
) -> i32 {
    if state_name != WNF_SHEL_NOTIFICATIONS || callback_context.is_null() {
        return STATUS_SUCCESS.0;
    }

    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let slice = if buffer.is_null() || length == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(buffer.cast::<u8>(), length as usize) }
        };
        let count = parse_u32_payload(slice);
        let callback = unsafe { &*callback_context.cast::<BadgeCallback>() };
        callback(count);
    }));

    STATUS_SUCCESS.0
}

unsafe fn ntdll_symbol<T: Copy>(symbol: PCSTR, label: &str) -> Result<T> {
    let ntdll = unsafe { GetModuleHandleW(w!("ntdll.dll"))? };
    let proc_addr = unsafe { GetProcAddress(ntdll, symbol) }
        .ok_or_else(|| format!("ntdll.dll missing {label}"))?;
    let fn_ptr: usize = proc_addr as usize;
    const {
        assert!(std::mem::size_of::<T>() == std::mem::size_of::<usize>());
    }
    Ok(unsafe { std::mem::transmute_copy(&fn_ptr) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_u32_payload_handles_empty_short_exact_and_long() {
        assert_eq!(parse_u32_payload(&[]), 0);
        assert_eq!(parse_u32_payload(&[5]), 0);
        assert_eq!(parse_u32_payload(&[1, 2, 3]), 0);
        assert_eq!(parse_u32_payload(&[0, 0, 0, 0]), 0);
        assert_eq!(parse_u32_payload(&[3, 0, 0, 0]), 3);
        assert_eq!(parse_u32_payload(&[0x34, 0x12, 0, 0, 0xFF, 0xAA]), 0x1234);
    }
}
