//! The app's frame rate, for the window chrome.
//!
//! The rate comes from the app's own log: `run --log` writes `NFrames` lines to
//! `log/<package>.log` with full logs on, one per frame the app finished, and the Hub's
//! readout reads the same lines. The runtime cannot count those frames itself: the guest
//! presents through its own Wayland connection, so the frames never pass this process's
//! renderer (counting here showed one a second — the chrome's own repaints).
//!
//! Reading the tail once a second ([`tick`]) and drawing what it says ([`badge`]) keeps the
//! caption's number the same number the Hub shows, from one definition of "fps".

use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The frame line's tag, as the app's log carries it (`I/NFrames: i=63 req=... d_ns=...`).
const TAG: &[u8] = b"NFrames: i=";

/// How long a rate covers.
pub(super) const INTERVAL: Duration = Duration::from_secs(1);

/// The most of the log one read takes; an app that wrote more than this in a second has its
/// older lines skipped rather than the tick spending longer than a frame on the disk.
const READ_MAX: u64 = 1 << 20;

/// The rate as it is drawn, kept by [`tick`].
static BADGE: Mutex<Badge> = Mutex::new(Badge::new());

/// The app's log, the bytes of it already counted, and the last rate.
struct Badge {
    /// The log being tailed (`log/<package>.log`), once the package is known.
    log: Option<PathBuf>,
    /// How many bytes of it were counted.
    offset: u64,
    /// Frames counted since the process started.
    total: u64,
    /// When the rate being measured started and the count then; `None` before the first
    /// [`tick`].
    start: Option<(Instant, u64)>,
    /// The rate's text (`"58 fps"`), once a rate was measured.
    text: Option<String>,
}

impl Badge {
    const fn new() -> Badge {
        Badge {
            log: None,
            offset: 0,
            total: 0,
            start: None,
            text: None,
        }
    }

    /// The app's log, resolved on the first tick that knows the package.
    fn log(&mut self) -> Option<&PathBuf> {
        if self.log.is_none() {
            let prefix = prefix::Prefix::from_env().ok()?;
            let package = crate::live_settings::package()?;
            self.log = Some(prefix.log_file(package));
        }
        self.log.as_ref()
    }

    /// The frames the log gained since the last read.
    fn count_new(&mut self) -> u64 {
        let Some(path) = self.log.as_ref().map(PathBuf::clone) else {
            return 0;
        };
        let Ok(mut file) = std::fs::File::open(&path) else {
            self.offset = 0;
            return 0;
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.offset {
            // A new session's log (or a rotation): count it from the start.
            self.offset = 0;
        }
        if len - self.offset > READ_MAX {
            self.offset = len - READ_MAX;
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return 0;
        }
        let mut chunk = Vec::new();
        let read = file.take(len - self.offset).read_to_end(&mut chunk).unwrap_or(0);
        self.offset += read as u64;
        chunk.windows(TAG.len()).filter(|w| *w == TAG).count() as u64
    }
}

/// The rate to draw (`"58 fps"`), `None` until a rate was measured.
pub(in crate::display) fn badge() -> Option<String> {
    BADGE.lock().ok().and_then(|b| b.text.clone())
}

/// Measures a rate when `INTERVAL` passed since the last one, and `true` if the text changed
/// (what the chrome draws is then out of date).
pub(super) fn tick(now: Instant) -> bool {
    let Ok(mut badge) = BADGE.lock() else {
        return false;
    };
    badge.log();
    let total = badge.total + badge.count_new();
    badge.total = total;
    let Some((started, counted)) = badge.start else {
        badge.start = Some((now, total));
        return false;
    };
    let elapsed = now.saturating_duration_since(started);
    if elapsed < INTERVAL {
        return false;
    }
    let fps = (total.saturating_sub(counted) as f64 / elapsed.as_secs_f64()).round();
    badge.start = Some((now, total));
    let text = format!("{fps:.0} fps");
    if badge.text.as_deref() == Some(text.as_str()) {
        return false;
    }
    badge.text = Some(text);
    true
}
