//! `AThermal_*` (libandroid, API 30-36): a device without a thermal service, as Android's is
//! when its power HAL lacks the sensors: the manager exists, the status is `NONE`, no listener
//! ever fires, and the headroom forecast is `NaN`, the answer Android's own header gives a
//! device that does not support the functionality. Apps that look the API up (games and
//! renderers pacing their threads) then run without thermal input; the listener functions
//! exist so the imports bind, and the headroom thresholds refuse with `ENOSYS`, the feature
//! being disabled by the current system.
//!
//! Spec reference: NDK `android/thermal.h` @ android-15.0.0_r36.

use std::{
    collections::HashSet,
    ffi::c_int,
    ptr,
    sync::Mutex,
};

pub(super) fn lookup(name: &[u8]) -> Option<usize> {
    Some(match name {
        b"AThermal_acquireManager" => acquire_manager as *const () as usize,
        b"AThermal_releaseManager" => release_manager as *const () as usize,
        b"AThermal_getCurrentThermalStatus" => current_status as *const () as usize,
        b"AThermal_getThermalHeadroom" => headroom as *const () as usize,
        b"AThermal_getThermalHeadroomThresholds" => headroom_thresholds as *const () as usize,
        b"AThermal_registerThermalStatusListener" => register_status as *const () as usize,
        b"AThermal_unregisterThermalStatusListener" => unregister_status as *const () as usize,
        b"AThermal_registerThermalHeadroomListener" => register_headroom as *const () as usize,
        b"AThermal_unregisterThermalHeadroomListener" => unregister_headroom as *const () as usize,
        // Hidden in libandroid, CTS-only: a no-op, its result ignored.
        b"AThermal_setIThermalServiceForTesting" => set_service_for_testing as *const () as usize,
        _ => return None,
    })
}

/// The one manager: its address is all apps see.
static MANAGER: u8 = 0;

/// The listeners registered so far, by (callback, data): the only state a device without
/// a thermal service has, the `EINVAL` cases of register and unregister.
static LISTENERS: Mutex<Option<HashSet<(usize, usize)>>> = Mutex::new(None);

/// Registered or removed, by (callback, data); `EINVAL` per the contract when repeated or
/// missing. Never `EPIPE`: nothing communicates with a system service here.
fn listener(op: impl FnOnce(&mut HashSet<(usize, usize)>) -> bool) -> c_int {
    let mut added = LISTENERS.lock().unwrap_or_else(|e| e.into_inner());
    added.get_or_insert_with(HashSet::new);
    match op(added.as_mut().unwrap()) {
        true => 0,
        false => ::libc::EINVAL,
    }
}

extern "C" fn acquire_manager() -> *const u8 {
    &MANAGER
}

extern "C" fn release_manager(_manager: *const u8) {}

extern "C" fn current_status(_manager: *const u8) -> c_int {
    // ATHERMAL_STATUS_NONE: not under throttling, as a device without sensors reports.
    0
}

extern "C" fn headroom(_manager: *const u8, _forecast_seconds: c_int) -> f32 {
    // The answer Android's header gives a device that does not support the functionality.
    f32::NAN
}

/// # Safety
/// `out_thresholds` and `size` are writable pointers from the caller, or null (then `EINVAL`).
unsafe extern "C" fn headroom_thresholds(
    _manager: *const u8,
    out_thresholds: *mut *const u8,
    size: *mut usize,
) -> c_int {
    if out_thresholds.is_null() || size.is_null() {
        return ::libc::EINVAL;
    }
    // SAFETY: per the contract; the feature is disabled by the current system.
    unsafe {
        *out_thresholds = ptr::null();
        *size = 0;
    }
    ::libc::ENOSYS
}

extern "C" fn register_status(_manager: *const u8, callback: usize, data: usize) -> c_int {
    listener(|set| set.insert((callback, data)))
}

extern "C" fn unregister_status(_manager: *const u8, callback: usize, data: usize) -> c_int {
    listener(|set| set.remove(&(callback, data)))
}

extern "C" fn register_headroom(_manager: *const u8, callback: usize, data: usize) -> c_int {
    listener(|set| set.insert((callback, data)))
}

extern "C" fn unregister_headroom(_manager: *const u8, callback: usize, data: usize) -> c_int {
    listener(|set| set.remove(&(callback, data)))
}

extern "C" fn set_service_for_testing() -> c_int {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_without_thermal_service() {
        let manager = acquire_manager();
        assert!(!manager.is_null());
        assert_eq!(current_status(manager), 0);
        assert!(headroom(manager, 10).is_nan());
        let mut thresholds: *const u8 = ptr::null();
        let mut size: usize = 1;
        // SAFETY: test-owned pointers.
        unsafe {
            assert_eq!(headroom_thresholds(manager, &mut thresholds, &mut size), ::libc::ENOSYS);
            assert!(thresholds.is_null());
            assert_eq!(size, 0);
        }
        assert_eq!(headroom_thresholds(manager, ptr::null_mut(), &mut size), ::libc::EINVAL);
        let cb = 0x1000usize;
        assert_eq!(register_status(manager, cb, 0), 0);
        assert_eq!(register_status(manager, cb, 0), ::libc::EINVAL);
        assert_eq!(unregister_status(manager, cb, 0), 0);
        assert_eq!(unregister_status(manager, cb, 0), ::libc::EINVAL);
        assert_eq!(register_headroom(manager, cb, 0), 0);
        assert_eq!(unregister_headroom(manager, cb, 0), 0);
        assert_eq!(set_service_for_testing(), 0);
        for name in [
            &b"AThermal_acquireManager"[..],
            b"AThermal_releaseManager",
            b"AThermal_getCurrentThermalStatus",
            b"AThermal_getThermalHeadroom",
            b"AThermal_getThermalHeadroomThresholds",
            b"AThermal_registerThermalStatusListener",
            b"AThermal_unregisterThermalStatusListener",
            b"AThermal_registerThermalHeadroomListener",
            b"AThermal_unregisterThermalHeadroomListener",
            b"AThermal_setIThermalServiceForTesting",
        ] {
            assert!(lookup(name).is_some());
        }
    }
}
