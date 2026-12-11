//! `ASystemHealth_*` (libandroid, API 36): CPU/GPU headroom estimates and their sizing
//! parameters, as a system with the feature disabled refuses them: every function returns
//! `ENOSYS`, the headroom forecasts `NaN` (the answer a device that does not support the
//! functionality gives), and the out-parameters their zero values. Apps that look the API
//! up (games reading headroom to pace themselves) then run without it.
//!
//! Spec reference: NDK `android/system_health.h` @ android-17 (AP4A).

use std::{ffi::c_int, ptr};

pub(super) fn lookup(name: &[u8]) -> Option<usize> {
    Some(match name {
        b"ASystemHealth_getMaxCpuHeadroomTidsSize" => max_tids_size as *const () as usize,
        b"ASystemHealth_getCpuHeadroomCalculationWindowRange"
        | b"ASystemHealth_getGpuHeadroomCalculationWindowRange" => window_range as *const () as usize,
        b"ASystemHealth_getCpuHeadroom"
        | b"ASystemHealth_getGpuHeadroom" => headroom as *const () as usize,
        b"ASystemHealth_getCpuHeadroomMinIntervalMillis"
        | b"ASystemHealth_getGpuHeadroomMinIntervalMillis" => min_interval as *const () as usize,
        // Hidden in libandroid, CTS-only: a no-op, its result ignored.
        b"ASystemHealth_setIHintManagerForTesting" => set_hint_manager_for_testing as *const () as usize,
        _ => return None,
    })
}

/// The feature is disabled by the current system, per the contract.
const REFUSED: c_int = ::libc::ENOSYS;

/// # Safety
/// `out_size` is writable, or null (then `EINVAL`).
unsafe extern "C" fn max_tids_size(out_size: *mut usize) -> c_int {
    if out_size.is_null() {
        return ::libc::EINVAL;
    }
    // SAFETY: per the contract.
    unsafe { *out_size = 0 };
    REFUSED
}

/// # Safety
/// `out_min_millis` and `out_max_millis` are writable, or null (then `EINVAL`).
unsafe extern "C" fn window_range(out_min_millis: *mut i32, out_max_millis: *mut i32) -> c_int {
    if out_min_millis.is_null() || out_max_millis.is_null() {
        return ::libc::EINVAL;
    }
    // SAFETY: per the contract.
    unsafe {
        *out_min_millis = 0;
        *out_max_millis = 0;
    }
    REFUSED
}

/// # Safety
/// `out_headroom` is writable, or null (then `EINVAL`); `params` is null or live.
unsafe extern "C" fn headroom(_params: *const u8, out_headroom: *mut f32) -> c_int {
    if out_headroom.is_null() {
        return ::libc::EINVAL;
    }
    // SAFETY: per the contract.
    unsafe { *out_headroom = f32::NAN };
    REFUSED
}

/// # Safety
/// `out_min_interval_millis` is writable, or null (then `EINVAL`).
unsafe extern "C" fn min_interval(out_min_interval_millis: *mut i64) -> c_int {
    if out_min_interval_millis.is_null() {
        return ::libc::EINVAL;
    }
    // SAFETY: per the contract.
    unsafe { *out_min_interval_millis = 0 };
    REFUSED
}

extern "C" fn set_hint_manager_for_testing() -> c_int {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_disabled() {
        let mut size: usize = 1;
        let mut min: i32 = 1;
        let mut max: i32 = 1;
        let mut headroom_out: f32 = 1.0;
        let mut interval: i64 = 1;
        // SAFETY: test-owned out-parameters.
        unsafe {
            assert_eq!(max_tids_size(&mut size), REFUSED);
            assert_eq!(size, 0);
            assert_eq!(window_range(&mut min, &mut max), REFUSED);
            assert_eq!((min, max), (0, 0));
            assert_eq!(headroom(ptr::null(), &mut headroom_out), REFUSED);
            assert!(headroom_out.is_nan());
            assert_eq!(min_interval(&mut interval), REFUSED);
            assert_eq!(interval, 0);
        }
        assert_eq!(max_tids_size(ptr::null_mut()), ::libc::EINVAL);
        assert_eq!(set_hint_manager_for_testing(), 0);
        for name in [
            &b"ASystemHealth_getMaxCpuHeadroomTidsSize"[..],
            b"ASystemHealth_getCpuHeadroomCalculationWindowRange",
            b"ASystemHealth_getGpuHeadroomCalculationWindowRange",
            b"ASystemHealth_getCpuHeadroom",
            b"ASystemHealth_getGpuHeadroom",
            b"ASystemHealth_getCpuHeadroomMinIntervalMillis",
            b"ASystemHealth_getGpuHeadroomMinIntervalMillis",
            b"ASystemHealth_setIHintManagerForTesting",
        ] {
            assert!(lookup(name).is_some());
        }
    }
}
