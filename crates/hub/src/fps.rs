//! The running game's frame rate, for the hub's own FPS readout.
//!
//! The game's own frame instrument (`framework/src/droiduin/ndk/NativeFrames.java`)
//! prints one line per frame to the app's log:
//!
//! ```text
//! I/NFrames: i=63 req=85610721628449 cb=85610737750134 d_ns=16121685 ft=85610737746381 h=...
//! ```
//!
//! (`req` and `cb` are the request's and the callback's `System.nanoTime()`, `ft` the
//! vsync time the frame targets; one SUMMARY line per 9 s window.) The rate the
//! readout shows is frames over the span of the `req` timestamps in the newest
//! frames' window — the same arithmetic the measurement tooling uses — so what it
//! shows is the game's own frame clock, not an estimate. The SUMMARY medians cover a
//! whole 9 s window, too laggy for a live readout; the per-frame `req`s are the
//! fresh source.
//!
//! The log is `~/.droiduin/log/<package>.log` (`run --log`, which the hub's launches
//! use), and it carries NFrames lines only with Full logs on for the app: the
//! standard filter keeps warnings and errors, not other `I/` lines. The reader picks
//! the most recently written log with frames in it (the running game's), and reads
//! at most [`TAIL_BYTES`] from its end, never the whole file.
//!
//! Sampling costs the hub one directory scan and a short tail read a second, and
//! adds nothing to the game: the lines are already written on its frame path. The
//! readout hides while the log stops advancing (no session, or the game paused or
//! gone — after [`STALE_TICKS`] seconds), hides for one interval when an older log
//! takes over (a rotation, or another app's file), and shows nothing while fewer
//! frames than a window's worth exist (a session that just started).

use std::{
    fs,
    io::{Read as _, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

/// How often the readout samples while it is on. The instrument prints every
/// frame, so this sees every frame the game clocks.
pub const INTERVAL: Duration = Duration::from_secs(1);

/// After how many intervals without a new frame the readout hides.
const STALE_TICKS: u32 = 3;

/// How much of a log's end one read looks at: over half a minute of frames at
/// 60 fps (~70 bytes a line), far past the rate window.
const TAIL_BYTES: u64 = 256 * 1024;

/// A rate window spans at least this much `req` time, and never reaches further
/// back behind the newest frame than this.
const WINDOW_MIN_NS: u64 = 1_000_000_000;
const WINDOW_MAX_NS: u64 = 2_000_000_000;

/// A log this old cannot hold fresh frames; it is not read.
const FRESH_LOG: Duration = Duration::from_secs(5);

/// The frame lines' tag, and the field this reader needs.
const TAG: &[u8] = b"NFrames: i=";
const REQ: &[u8] = b" req=";

/// One read of the newest frames: the newest `req` (the staleness clock) and the
/// rate over the window, `None` while fewer frames than a window's worth exist.
type Read = (u64, Option<f32>);

/// The FPS readout's state: the newest `req` of the last read (for the staleness
/// and restart checks), the rate it last showed, and how long the log has gone
/// without a new frame.
pub struct Counter {
    log_dir: PathBuf,
    prev: Option<u64>,
    last: Option<f32>,
    stale: u32,
}

impl Counter {
    /// Watches `log_dir`, the prefix's `log/`.
    pub fn new(log_dir: PathBuf) -> Counter {
        Counter {
            log_dir,
            prev: None,
            last: None,
            stale: 0,
        }
    }

    /// What the hub's readout shows for this sample of the game's log.
    pub fn poll(&mut self) -> Option<f32> {
        match read_frames(&self.log_dir) {
            Some((req, rate)) => self.observe(req, rate),
            None => {
                self.missing();
                None
            }
        }
    }

    /// The read for one sample that found frames: the state machine, on values,
    /// so the tests can run it without the log.
    fn observe(&mut self, req: u64, rate: Option<f32>) -> Option<f32> {
        let Some(prev) = self.prev else {
            // First read of a session: nothing to show yet.
            self.prev = Some(req);
            return None;
        };
        if req == prev {
            // No new frames: the game is not presenting right now (it paused, or
            // its window is gone). Keep the last rate for a moment, so a
            // one-second pause does not flash.
            self.stale += 1;
            if self.stale > STALE_TICKS {
                self.prev = None;
                self.last = None;
            }
            return self.last;
        }
        self.stale = 0;
        if req < prev {
            // An older log took over (a rotation, or another app's file): skip
            // one interval rather than show a rate from a log that changed.
            self.prev = Some(req);
            self.last = None;
            return None;
        }
        self.prev = Some(req);
        match rate {
            Some(rate) => {
                self.last = Some(rate);
                Some(rate)
            }
            None => {
                // Fewer frames than a window's worth (a session that just
                // started): hide this tick; the next read has the window.
                self.last = None;
                None
            }
        }
    }

    /// The read when no log has frames: forget the session, so a new one starts
    /// its showing from its second read.
    fn missing(&mut self) {
        self.prev = None;
        self.last = None;
        self.stale = 0;
    }
}

/// What the hub's readout polls, shared with its sampling task (the same shape
/// as the Monitor page's sampler).
pub type Shared = Arc<Mutex<Counter>>;

/// Makes the readout's shared counter for a prefix's `log/`.
pub fn shared(log_dir: PathBuf) -> Shared {
    Arc::new(Mutex::new(Counter::new(log_dir)))
}

/// The newest frames in the freshest log that has any.
///
/// The candidates are the app logs that end in `.log` (each app's current run),
/// newest first; logs too old to hold fresh frames are not read. The first one
/// with NFrames frames in its tail wins.
fn read_frames(log_dir: &Path) -> Option<Read> {
    recent_logs(log_dir)?.iter().find_map(|path| read_log(path))
}

/// The app logs in `log_dir` that end in `.log` (each app's current run), newest
/// first, none older than [`FRESH_LOG`].
fn recent_logs(log_dir: &Path) -> Option<Vec<PathBuf>> {
    let mut logs: Vec<(SystemTime, PathBuf)> = fs::read_dir(log_dir)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let name = entry.file_name();
            let name = name.to_str()?;
            if name.len() <= ".log".len() || !name.ends_with(".log") {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            if modified.elapsed().is_ok_and(|age| age > FRESH_LOG) {
                return None;
            }
            Some((modified, entry.path()))
        })
        .collect();
    logs.sort_by(|a, b| b.0.cmp(&a.0));
    Some(logs.into_iter().map(|(_, path)| path).collect())
}

/// The newest frames in one log, read from its end. `None` when the tail has no
/// NFrames frame lines.
fn read_log(path: &Path) -> Option<Read> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    parse_tail(&tail)
}

/// Parses the newest frames from a log tail (`I/NFrames: i=.. req=.. ..` lines,
/// oldest first in the file), newest first here.
fn parse_tail(tail: &[u8]) -> Option<Read> {
    // A mid-file start cuts a line in half: drop up to its first newline.
    let tail = match tail.iter().position(|&b| b == b'\n') {
        Some(nl) => &tail[nl + 1..],
        None => return None,
    };
    // A line without its newline yet is still being written: skip it.
    let complete = tail.ends_with(b"\n");
    let mut lines = tail.split(|&b| b == b'\n').rev();
    if !complete {
        lines.next();
    }
    let mut reqs: Vec<u64> = Vec::new();
    for line in lines {
        let Some(req) = frame_req(line) else {
            continue;
        };
        match reqs.first() {
            Some(&newest) if newest.saturating_sub(req) > WINDOW_MAX_NS => break,
            _ => {}
        }
        reqs.push(req);
    }
    let newest = *reqs.first()?;
    let oldest = reqs[reqs.len() - 1];
    let span = newest.saturating_sub(oldest);
    if span < WINDOW_MIN_NS {
        return Some((newest, None));
    }
    // Frames over the span of their `req`s: n frames cover n-1 intervals, and
    // the span is nanoseconds.
    Some((newest, Some((reqs.len() - 1) as f32 * 1e9 / span as f32)))
}

/// The `req=` value of one `NFrames: i=` frame line.
fn frame_req(line: &[u8]) -> Option<u64> {
    let tag = line.windows(TAG.len()).position(|w| w == TAG)?;
    let rest = &line[tag + TAG.len()..];
    let req = rest.windows(REQ.len()).position(|w| w == REQ)?;
    digits(&rest[req + REQ.len()..])
}

/// The leading digits of `rest` as a number (the fields are decimal, then a space).
fn digits(rest: &[u8]) -> Option<u64> {
    let end = rest
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end]
        .iter()
        .try_fold(0u64, |n, b| n.checked_mul(10)?.checked_add(u64::from(b - b'0')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_nothing_on_the_first_read_then_the_rate() {
        let mut c = Counter::new(PathBuf::new());
        assert_eq!(c.observe(85610721628449, Some(60.0)), None);
        assert_eq!(c.observe(85610737628449, Some(60.0)), Some(60.0));
        assert_eq!(c.observe(85610753628449, Some(60.0)), Some(60.0));
    }

    #[test]
    fn keeps_the_rate_while_the_log_stalls_then_hides() {
        let mut c = Counter::new(PathBuf::new());
        _ = c.observe(100, Some(60.0));
        assert_eq!(c.observe(116_000_000, Some(60.0)), Some(60.0));
        // No new frames (the game paused): the same rate shows for a moment,
        // then it hides.
        assert_eq!(c.observe(116_000_000, Some(60.0)), Some(60.0));
        assert_eq!(c.observe(116_000_000, Some(60.0)), Some(60.0));
        assert_eq!(c.observe(116_000_000, Some(60.0)), Some(60.0));
        assert_eq!(c.observe(116_000_000, Some(60.0)), None);
        // Frames again after that: the first read of the new stretch shows
        // nothing, the next one shows the rate.
        assert_eq!(c.observe(300_000_000, Some(60.0)), None);
        assert_eq!(c.observe(316_000_000, Some(60.0)), Some(60.0));
    }

    #[test]
    fn skips_one_interval_when_an_older_log_takes_over() {
        let mut c = Counter::new(PathBuf::new());
        _ = c.observe(100, Some(60.0));
        assert_eq!(c.observe(116_000_000, Some(60.0)), Some(60.0));
        // The read moved to an older log (a rotation, or another app's file):
        // the newest req went backwards.
        assert_eq!(c.observe(50_000_000, Some(60.0)), None);
        assert_eq!(c.observe(66_000_000, Some(60.0)), Some(60.0));
    }

    #[test]
    fn hides_while_fewer_frames_than_a_window_exist() {
        let mut c = Counter::new(PathBuf::new());
        _ = c.observe(100, None);
        assert_eq!(c.observe(116_000_000, None), None);
        // A full window's worth of frames arrives with the next read.
        assert_eq!(c.observe(216_000_000, Some(60.0)), Some(60.0));
    }

    #[test]
    fn forgets_the_session_when_no_log_has_frames() {
        let mut c = Counter::new(PathBuf::new());
        c.prev = Some(116_000_000);
        c.last = Some(60.0);
        c.missing();
        assert_eq!(c.prev, None);
        // The first read of the next session still shows nothing.
        assert_eq!(c.observe(216_000_000, Some(60.0)), None);
        assert_eq!(c.observe(232_000_000, Some(60.0)), Some(60.0));
    }

    #[test]
    fn counts_frames_over_the_req_span_of_a_tail() {
        // 121 frames on a 60 Hz grid, one per line, newest last, after a cut
        // first line (a mid-file tail start): the read is the newest req and
        // ~119 intervals over ~1.98 s, i.e. ~60 fps. This is the test that
        // catches a rate left in per-nanosecond units.
        let mut tail = b"449 cb=85610737750134 d_ns=16121685 ft=85610737746381\n".to_vec();
        for i in 0u64..=120 {
            let req = i * 16_666_667;
            tail.extend_from_slice(
                format!(
                    "I/NFrames: i={i} req={req} cb={} d_ns=16000000 ft={} h=7\n",
                    req + 16_000_000,
                    req + 16_000_000
                )
                .as_bytes(),
            );
        }
        let (req, rate) = parse_tail(&tail).expect("frames in the tail");
        assert_eq!(req, 120 * 16_666_667);
        let rate = rate.expect("a full window");
        assert!((rate - 60.0).abs() < 0.01, "got {rate}");
    }

    #[test]
    fn hides_a_window_shorter_than_a_second() {
        let tail = b"I/NFrames: i=0 req=1000000000 cb=1016000000 d_ns=16000000 ft=1016000000 h=7\n\
                     I/NFrames: i=1 req=1100000000 cb=1116000000 d_ns=16000000 ft=1116000000 h=7\n\
                     I/NFrames: i=2 req=1200000000 cb=1216000000 d_ns=16000000 ft=1216000000 h=7\n";
        let (req, rate) = parse_tail(tail).expect("frames in the tail");
        assert_eq!(req, 1_200_000_000);
        assert_eq!(rate, None);
    }
}
