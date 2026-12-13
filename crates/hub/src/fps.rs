//! The running game's presented frame rate, for the hub's own FPS readout.
//!
//! `droiduin`'s swap counter (`crates/droiduin/src/swapcount.rs`) writes
//! `<total swaps> <unix ns>` to [`SWAPS_PATH`] at most once a second while a
//! game session presents. The rate the hub shows is the counter's delta over
//! the interval between two reads — the same arithmetic the measurement
//! tooling uses (frames divided by the seconds two reads are apart) — so what
//! the setting shows is the presented rate itself, not an estimate.
//!
//! Sampling costs the hub one stat and one read of a ~20-byte file a second,
//! and adds nothing to the game process: the counter is already written on the
//! frame path. The readout hides while the counter is not advancing (no
//! session, or the game stopped presenting — its window is gone, or it ended),
//! and after a counter reset (a new session) it stays hidden one interval, so
//! a restart never shows a bogus spike.

use std::{fs, sync::{Arc, Mutex}, time::Duration};

/// What the FPS readout polls. Written by crates/droiduin/src/swapcount.rs
/// (which owns the format); fixed there so tooling can read it without
/// configuration.
const SWAPS_PATH: &str = "/tmp/droiduin-swaps.txt";

/// How often the readout samples while it is on. The counter writes at most
/// once a second, so this reads every write and nothing more.
pub const INTERVAL: Duration = Duration::from_secs(1);

/// After how many intervals without a new counter write the readout hides.
const STALE_TICKS: u32 = 3;

/// One read of the counter file: the swap total and when it was written.
/// `None` when the file cannot be read or parsed (no session, or the file is
/// not what the counter writes).
fn read_swaps() -> Option<(u64, u64)> {
    let text = fs::read_to_string(SWAPS_PATH).ok()?;
    let line = text.lines().next()?.trim();
    let (total, ns) = line.split_once(' ')?;
    let total = total.parse().ok()?;
    let ns = ns.parse().ok()?;
    Some((total, ns))
}

/// The FPS readout's state: the counter's last read (for the delta), the rate
/// it last computed, and how long the counter has gone without advancing.
#[derive(Default)]
pub struct Counter {
    prev: Option<(u64, u64)>,
    last: Option<f32>,
    stale: u32,
}

impl Counter {
    /// Takes one read of the counter file and returns the rate to show, or
    /// `None` while nothing shows (no session yet, a restarted counter, or one
    /// too old to trust).
    pub fn poll(&mut self) -> Option<f32> {
        match read_swaps() {
            Some((total, ns)) => self.observe(total, ns),
            None => {
                self.missing();
                None
            }
        }
    }

    /// The read for a counter the sampler just read: the state machine, on
    /// values, so the tests can run it without the file.
    fn observe(&mut self, total: u64, ns: u64) -> Option<f32> {
        let Some((prev_total, prev_ns)) = self.prev else {
            // First read of a session: nothing to differ from yet.
            self.prev = Some((total, ns));
            return None;
        };
        if ns == prev_ns {
            // The counter has not written again: the game is not presenting
            // right now (it stopped, or its window is gone). Keep the last
            // rate for a moment, so a one-second pause does not flash.
            self.stale += 1;
            if self.stale > STALE_TICKS {
                self.prev = None;
                self.last = None;
            }
            return self.last;
        }
        self.stale = 0;
        if total < prev_total {
            // A new session: the counter restarted with it. Skip one interval.
            self.prev = Some((total, ns));
            self.last = None;
            return None;
        }
        let rate = (total - prev_total) as f32 * 1e9 / (ns - prev_ns) as f32;
        self.prev = Some((total, ns));
        self.last = Some(rate);
        Some(rate)
    }

    /// The read when the counter file is gone: forget the session, so a new
    /// one starts its interval from its second read.
    fn missing(&mut self) {
        self.prev = None;
        self.last = None;
        self.stale = 0;
    }
}

/// What the hub's readout polls, shared with its sampling task (the same
/// shape as the Monitor page's sampler).
pub type Shared = Arc<Mutex<Counter>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_until_the_first_delta_and_shows_the_rate() {
        let mut c = Counter::default();
        assert_eq!(c.observe(100, 0), None);
        assert_eq!(c.observe(160, 1_000_000_000), Some(60.0));
        assert_eq!(c.observe(220, 2_000_000_000), Some(60.0));
    }

    #[test]
    fn keeps_the_rate_while_the_counter_stalls_then_hides() {
        let mut c = Counter::default();
        _ = c.observe(100, 0);
        assert_eq!(c.observe(160, 1_000_000_000), Some(60.0));
        // No new write (the counter repeats itself): the same rate shows for a
        // moment, then it hides.
        assert_eq!(c.observe(160, 1_000_000_000), Some(60.0));
        assert_eq!(c.observe(160, 1_000_000_000), Some(60.0));
        assert_eq!(c.observe(160, 1_000_000_000), Some(60.0));
        assert_eq!(c.observe(160, 1_000_000_000), None);
        // A new write after that is a fresh session's first read: hidden once.
        assert_eq!(c.observe(300, 5_500_000_000), None);
        assert_eq!(c.observe(360, 6_500_000_000), Some(60.0));
    }

    #[test]
    fn skips_one_interval_when_the_counter_restarts() {
        let mut c = Counter::default();
        _ = c.observe(100, 0);
        assert_eq!(c.observe(160, 1_000_000_000), Some(60.0));
        // The counter restarted (a new session): the total went backwards.
        assert_eq!(c.observe(50, 2_000_000_000), None);
        assert_eq!(c.observe(110, 3_000_000_000), Some(60.0));
    }

    #[test]
    fn hides_when_the_counter_file_is_gone() {
        let mut c = Counter::default();
        c.prev = Some((160, 1_000_000_000));
        c.last = Some(60.0);
        c.missing();
        assert_eq!(c.prev, None);
        // The first read of the next session still shows nothing.
        assert_eq!(c.observe(220, 2_000_000_000), None);
        assert_eq!(c.observe(280, 3_000_000_000), Some(60.0));
    }
}
