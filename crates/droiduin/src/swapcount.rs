//! Counts guest `eglSwapBuffers` completions, so a measurement can read the rate the app actually
//! presents at, *after* droiduin's own pacing.
//!
//! Why this exists: the app's own frame log proves it calls `doFrame` once per vsync and finishes
//! one frame per vsync, but that is the app's cadence, not necessarily the compositor's accept rate.
//! A swap that is paced by a frame callback only returns when the compositor has taken the previous
//! frame, so the rate of returns here is the presented rate. If this reads ~60/s while the game is in
//! the world, 60 fps is delivered; if it reads ~30/s, the cap is in the presentation path and is ours
//! to fix.
//!
//! The count goes to a file rather than the app log on purpose: the app log belongs to the guest, and
//! a host-side counter written into it would be indistinguishable from an app-side one in later
//! analysis. `/tmp/droiduin-swaps.txt` holds `<total swaps> <unix ns>` and is rewritten at most once a
//! second, so a sampler needs only two reads.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SWAPS: AtomicU64 = AtomicU64::new(0);
static LAST_WRITE_NS: AtomicU64 = AtomicU64::new(0);

/// Path of the counter. Fixed so tooling can read it without configuration.
pub const PATH: &str = "/tmp/droiduin-swaps.txt";

/// Swaps completed since the process started.
pub fn total() -> u64 {
    SWAPS.load(Ordering::Relaxed)
}

/// Records one completed swap. Cheap enough for the frame path: one atomic add, and a stat every
/// 60 calls or so.
pub fn tick() {
    let n = SWAPS.fetch_add(1, Ordering::Relaxed) + 1;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let last = LAST_WRITE_NS.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= 1_000_000_000
        && LAST_WRITE_NS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        let _ = std::fs::write(PATH, format!("{n} {now}\n"));
    }
}
