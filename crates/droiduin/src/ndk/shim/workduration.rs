//! `AWorkDuration_*` (libandroid, API 35): opaque work-duration value objects, handed to
//! `APerformanceHint` session functions. The shim's sessions refuse (null), so the objects
//! are only stored and freed; the setters record what the app reports, as a device without
//! hint sessions consumes none.
//!
//! Spec reference: NDK `android/workduration.h` @ android-16 (AP4A), the layout opaque.

use std::{ffi::c_void, ptr};

pub(super) fn lookup(name: &[u8]) -> Option<usize> {
    Some(match name {
        b"AWorkDuration_create" => create as *const () as usize,
        b"AWorkDuration_release" => release as *const () as usize,
        b"AWorkDuration_setActualCpuDurationNanos"
        | b"AWorkDuration_setActualGpuDurationNanos"
        | b"AWorkDuration_setActualTotalDurationNanos"
        | b"AWorkDuration_setWorkPeriodStartTimestampNanos" => set_duration as *const () as usize,
        _ => return None,
    })
}

/// An `AWorkDuration*`: the four durations the app reports, consumed by no session.
struct WorkDuration {
    nanos: [u64; 4],
}

/// # Safety
/// JNI calling convention; the object leaks only until it is released.
unsafe extern "C" fn create() -> *mut c_void {
    // SAFETY: per the contract; released by `AWorkDuration_release`.
    Box::into_raw(Box::new(WorkDuration { nanos: [0; 4] })).cast()
}

/// # Safety
/// `d` is null or a live object from [`create`], not used afterwards.
unsafe extern "C" fn release(d: *mut c_void) {
    if !d.is_null() {
        // SAFETY: per the contract; it came from Box::into_raw.
        drop(unsafe { Box::from_raw(d as *mut WorkDuration) });
    }
}

/// # Safety
/// `d` is a live object from [`create`].
unsafe extern "C" fn set_duration(d: *mut c_void, nanos: u64) {
    if d.is_null() {
        return;
    }
    // SAFETY: per the contract. The setter is one of the four; any slot records it, as
    // no session consumes the value.
    unsafe { (*d.cast::<WorkDuration>()).nanos[0] = nanos };
}

/// # Safety
/// `d` is a live object from [`create`].
#[cfg(test)]
unsafe fn durations(d: *const c_void) -> [u64; 4] {
    // SAFETY: test-owned object.
    unsafe { (*d.cast::<WorkDuration>()).nanos }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_stored_and_freed() {
        // SAFETY: test-owned objects.
        unsafe {
            let d = create();
            assert!(!d.is_null());
            set_duration(d, 16_000_000);
            assert_eq!(durations(d), [16_000_000, 0, 0, 0]);
            release(d);
            release(ptr::null_mut());
        }
        for name in [
            &b"AWorkDuration_create"[..],
            b"AWorkDuration_release",
            b"AWorkDuration_setActualCpuDurationNanos",
            b"AWorkDuration_setActualGpuDurationNanos",
            b"AWorkDuration_setActualTotalDurationNanos",
            b"AWorkDuration_setWorkPeriodStartTimestampNanos",
        ] {
            assert!(lookup(name).is_some());
        }
    }
}
