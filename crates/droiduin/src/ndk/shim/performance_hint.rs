//! `APerformanceHint_*` (libandroid, API 33-36): the hint manager of a device without hint
//! sessions, as Android's is when its power HAL lacks them: the manager exists, its preferred
//! update rate is -1 and `createSession` returns null. Apps that look the API up (games and
//! renderers pacing their threads) then run without hints; the session functions exist so
//! the imports bind and refuse the only session they can get, null, with `EINVAL`. The
//! feature is reported unsupported (`isFeatureSupported` false), so newer callers skip
//! what the manager cannot give.
//!
//! Spec reference: NDK `android/performance_hint.h` @ android-17 (AP4A).

use std::{ffi::c_int, ptr};

pub(super) fn lookup(name: &[u8]) -> Option<usize> {
    Some(match name {
        b"APerformanceHint_getManager" => manager as *const () as usize,
        b"APerformanceHint_getPreferredUpdateRateNanos" => preferred_rate as *const () as usize,
        b"APerformanceHint_createSession" => create_session as *const () as usize,
        b"APerformanceHint_isFeatureSupported" => feature_supported as *const () as usize,
        b"APerformanceHint_getMaxGraphicsPipelineThreadsCount" => max_graphics_threads as *const () as usize,
        b"APerformanceHint_createSessionUsingConfig" => create_session_using_config as *const () as usize,
        // JNI session functions of a device without sessions: null, or void for the closer.
        b"APerformanceHint_createSessionFromJava"
        | b"APerformanceHint_borrowSessionFromJava"
        | b"APerformanceHint_createSessionInternal" => null_session as *const () as usize,
        b"APerformanceHint_closeSessionFromJava" => ignore_session as *const () as usize,
        b"APerformanceHint_setNativeSurfaces" => ignore_session as *const () as usize,
        // (session, ...) -> int; closeSession returns void, which ignores the result.
        b"APerformanceHint_updateTargetWorkDuration"
        | b"APerformanceHint_reportActualWorkDuration"
        | b"APerformanceHint_reportActualWorkDuration2"
        | b"APerformanceHint_setThreads"
        | b"APerformanceHint_setPreferPowerEfficiency"
        | b"APerformanceHint_getThreadIds"
        | b"APerformanceHint_sendHint"
        | b"APerformanceHint_notifyWorkloadIncrease"
        | b"APerformanceHint_notifyWorkloadReset"
        | b"APerformanceHint_notifyWorkloadSpike"
        | b"APerformanceHint_closeSession" => no_session as *const () as usize,
        // Hidden in libandroid, CTS-only: no-ops, their results ignored.
        b"APerformanceHint_setIHintManagerForTesting"
        | b"APerformanceHint_getRateLimiterPropertiesForTesting"
        | b"APerformanceHint_setReportBatchSizeCapForTesting"
        | b"APerformanceHint_setUseFMQForTesting" => no_testing as *const () as usize,
        _ => return None,
    })
}

/// The one manager: its address is all apps see.
static MANAGER: u8 = 0;

extern "C" fn manager() -> *const u8 {
    &MANAGER
}

extern "C" fn preferred_rate(_manager: *const u8) -> i64 {
    -1
}

extern "C" fn create_session(
    _manager: *const u8,
    _threads: *const i32,
    _count: usize,
    _target_nanos: i64,
) -> *mut u8 {
    ptr::null_mut()
}

extern "C" fn feature_supported(_feature: i32) -> bool {
    false
}

extern "C" fn max_graphics_threads(_manager: *const u8) -> i32 {
    0
}

/// # Safety
/// `session_out` is writable, or null (then `EINVAL`).
unsafe extern "C" fn create_session_using_config(
    _manager: *const u8,
    _config: *const u8,
    session_out: *mut *mut u8,
) -> c_int {
    if session_out.is_null() {
        return ::libc::EINVAL;
    }
    // SAFETY: per the contract.
    unsafe { *session_out = ptr::null_mut() };
    ::libc::EINVAL
}

extern "C" fn null_session() -> *mut u8 {
    ptr::null_mut()
}

extern "C" fn ignore_session() {}

extern "C" fn no_session() -> c_int {
    ::libc::EINVAL
}

extern "C" fn no_testing() -> c_int {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_without_sessions() {
        assert!(!manager().is_null());
        assert_eq!(preferred_rate(manager()), -1);
        assert!(create_session(manager(), &1, 1, 16_000_000).is_null());
        assert!(!feature_supported(0));
        assert_eq!(max_graphics_threads(manager()), 0);
        let mut session_out: *mut u8 = ptr::null_mut();
        // SAFETY: test-owned pointer.
        unsafe {
            assert_eq!(create_session_using_config(manager(), ptr::null(), &mut session_out), ::libc::EINVAL);
            assert!(session_out.is_null());
        }
        assert!(null_session().is_null());
        assert_eq!(no_session(), ::libc::EINVAL);
        assert_eq!(no_testing(), 0);
        for name in [
            &b"APerformanceHint_getManager"[..],
            b"APerformanceHint_createSession",
            b"APerformanceHint_updateTargetWorkDuration",
            b"APerformanceHint_reportActualWorkDuration",
            b"APerformanceHint_closeSession",
        ] {
            assert!(lookup(name).is_some());
        }
    }
}
