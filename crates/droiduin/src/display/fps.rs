//! The app's presented-frame rate, for the window chrome.
//!
//! The render thread presents every frame of an app; this keeps the count the app thread
//! turns into a rate about once a second ([`tick`]) and the chrome draws in the caption bar
//! ([`badge`]). The rate is process-wide, as the windows of one app share a renderer.
//!
//! The count is the renderer's own (`crate::swapcount`), taken where every backend's present
//! passes, so the rate is the one frames reach the screen at rather than the one the app
//! asked for.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::swapcount;

/// How long a rate covers.
pub(super) const INTERVAL: Duration = Duration::from_secs(1);

/// The rate as it is drawn, kept by [`tick`].
static BADGE: Mutex<Badge> = Mutex::new(Badge::new());

/// The last rate, and the count and time the next one is measured from.
struct Badge {
    /// The rate's text (`"58 fps"`), once a rate was measured.
    text: Option<String>,
    /// When the rate being measured started; `None` before the first [`tick`].
    since: Option<Instant>,
    /// [`swapcount::total`] when the rate being measured started.
    frames: u64,
}

impl Badge {
    const fn new() -> Badge {
        Badge {
            text: None,
            since: None,
            frames: 0,
        }
    }
}

/// The rate to draw (`"58 fps"`), `None` until a rate was measured.
pub(in crate::display) fn badge() -> Option<String> {
    BADGE.lock().ok().and_then(|b| b.text.clone())
}

/// Measures a rate when `INTERVAL` passed since the last one, and `true` if the text changed
/// (what the chrome draws is then out of date).
pub(super) fn tick(now: Instant) -> bool {
    let total = swapcount::total();
    let Ok(mut badge) = BADGE.lock() else {
        return false;
    };
    let Some(since) = badge.since else {
        badge.since = Some(now);
        badge.frames = total;
        return false;
    };
    let elapsed = now.saturating_duration_since(since);
    if elapsed < INTERVAL {
        return false;
    }
    let fps = ((total.saturating_sub(badge.frames)) as f64 / elapsed.as_secs_f64()).round();
    badge.since = Some(now);
    badge.frames = total;
    let text = format!("{fps:.0} fps");
    if badge.text.as_deref() == Some(text.as_str()) {
        return false;
    }
    badge.text = Some(text);
    true
}
