//! App windows: the size new ones open at, whether each app's last size is remembered, the
//! [`SizeMode`] of apps without their own and each app's own, the user's lists of sizes and
//! ratios ([`WindowPresets`]), which title bar windows get ([`TitleBar`]) and which
//! shortcuts work as Back ([`BackKeys`]), kept in `permissions.toml` beside the other
//! per-app choices ([`crate::Permissions::window`]):
//!
//! ```toml
//! [default]
//! window_size = "720x960"     # dp; earlier versions wrote "phone", "tablet", ...
//! window_mode = "ratio:9:16"  # the default mode; only written when not "auto"
//! window_remember = "false"   # only written when off
//! title_bar = "desktop"       # or "always"; only written when not Droiduin's own
//! back_escape = "false"       # each Back shortcut only written when off
//! back_mouse = "false"
//! back_alt_left = "false"
//! back_swipe = "false"
//!
//! [window_sizes]              # only written when not the default lists
//! "450x800" = "show Phone"
//!
//! [window_ratios]
//! "9:16" = "show"
//!
//! [app."com.example.game"]
//! window = "ratio:16:9"       # or "auto", "resizable", "size:450x800" (dp); none: the default
//! density_factor = "1.25"     # the app's own Display size; none: `droiduin.density_factor`
//! render_scale = "2"          # the app's own Render resolution; none: `droiduin.render_scale`
//! ```
//!
//! An app's own mode wins over the default mode, which wins over Automatic; a size lock
//! wins over the remembered size, which wins over the default size. The runtime reads
//! modes at launch, and the lists each time the title bar's size menu opens.
//!
//! How apps are drawn is here too. "Display size" is a factor on the output's density (the
//! `droiduin.density_factor` setting): everything in apps gets bigger. "Render resolution"
//! ([`RENDER_SCALES`], the `droiduin.render_scale` setting) makes apps draw at that many
//! times their window's resolution, which the compositor scales down to the window: the
//! window and its layout keep their size. Each app may have its own of both, which wins
//! over the setting ([`crate::Snapshot::density_factor`], [`crate::Snapshot::render_scale`]);
//! both are read when the app starts.

/// Smallest and largest window side in dp anyone can set.
pub const MIN_DP: u32 = 200;
pub const MAX_DP: u32 = 16384;

/// The size new app windows open at when nothing else says: 450 × 800 dp, the Phone preset.
pub const DEFAULT_SIZE: (u32, u32) = (450, 800);

/// The longest name a preset keeps, in characters.
pub const MAX_NAME: usize = 40;

/// The most entries each preset list keeps.
pub const MAX_PRESETS: usize = 12;

/// Reads `window_size`: `"<w>x<h>"` in dp, or the name of one of the fixed presets earlier
/// versions wrote (`phone`, `tall_phone`, `tablet`, `landscape`).
pub fn parse_window_size(key: &str) -> Option<(u32, u32)> {
    match key {
        "phone" => Some(DEFAULT_SIZE),
        "tall_phone" => Some((390, 910)),
        "tablet" => Some((720, 960)),
        "landscape" => Some((1024, 576)),
        _ => parse_size(key),
    }
}

/// Which list a [`WindowPreset`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetKind {
    /// A window size in dp (width × height): [`SizeMode::Size`].
    Size,
    /// A shape (width : height): [`SizeMode::Ratio`].
    Ratio,
}

impl PresetKind {
    /// Parses `"<w>x<h>"` or `"<w>:<h>"`, within [`parse_size`]'s or [`parse_ratio`]'s limits.
    pub fn parse(self, text: &str) -> Option<(u32, u32)> {
        match self {
            PresetKind::Size => parse_size(text),
            PresetKind::Ratio => parse_ratio(text),
        }
    }

    /// The value as the file and the parsers write it.
    pub fn key(self, (w, h): (u32, u32)) -> String {
        match self {
            PresetKind::Size => format!("{w}x{h}"),
            PresetKind::Ratio => format!("{w}:{h}"),
        }
    }

    /// The value as users read it: `"450 × 800"` or `"9:16"`.
    pub fn dims(self, (w, h): (u32, u32)) -> String {
        match self {
            PresetKind::Size => format!("{w} × {h}"),
            PresetKind::Ratio => format!("{w}:{h}"),
        }
    }

    /// The mode that locks a window to `dims`.
    pub fn mode(self, (w, h): (u32, u32)) -> SizeMode {
        match self {
            PresetKind::Size => SizeMode::Size(w, h),
            PresetKind::Ratio => SizeMode::Ratio(w, h),
        }
    }
}

/// One entry of the user's size or ratio list: what the Hub offers and, when `shown`, the
/// title bar's size menu. Modes store the value, never the entry, so renaming or deleting
/// one leaves the apps using it as they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowPreset {
    /// The user's name; empty shows the value.
    pub name: String,
    /// Width and height: dp for a size, the terms for a ratio.
    pub dims: (u32, u32),
    /// Listed in the title bar's size menu.
    pub shown: bool,
}

impl WindowPreset {
    fn new(name: &str, dims: (u32, u32)) -> WindowPreset {
        WindowPreset {
            name: name.into(),
            dims,
            shown: true,
        }
    }

    /// Its name, or its value when it has none.
    pub fn label(&self, kind: PresetKind) -> String {
        if self.name.is_empty() {
            kind.dims(self.dims)
        } else {
            self.name.clone()
        }
    }
}

/// A preset's name as stored: trimmed, control characters dropped, at most [`MAX_NAME`]
/// characters.
pub fn clean_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_NAME)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// The user's window sizes and ratios, in their order, kept in `permissions.toml`'s
/// `[window_sizes]` and `[window_ratios]` tables:
///
/// ```toml
/// [window_sizes]
/// "450x800" = "show Phone"
/// "1024x576" = "hide Landscape"
///
/// [window_ratios]
/// "9:16" = "show"
/// ```
///
/// Each key is the value, each value `show` or `hide` (the title bar's menu) and the
/// optional name. A missing table is the default list; entries that don't parse, repeat a
/// value or pass [`MAX_PRESETS`] are skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowPresets {
    pub sizes: Vec<WindowPreset>,
    pub ratios: Vec<WindowPreset>,
}

impl Default for WindowPresets {
    fn default() -> WindowPresets {
        WindowPresets {
            sizes: WindowPresets::defaults(PresetKind::Size),
            ratios: WindowPresets::defaults(PresetKind::Ratio),
        }
    }
}

impl WindowPresets {
    /// The list a fresh prefix has, and "Restore defaults" brings back.
    pub fn defaults(kind: PresetKind) -> Vec<WindowPreset> {
        match kind {
            PresetKind::Size => vec![
                WindowPreset::new("Phone", DEFAULT_SIZE),
                WindowPreset::new("Tall phone", (390, 910)),
                WindowPreset::new("Tablet", (720, 960)),
                WindowPreset::new("Landscape", (1024, 576)),
            ],
            PresetKind::Ratio => [(9, 16), (9, 21), (3, 4), (16, 9)]
                .into_iter()
                .map(|r| WindowPreset::new("", r))
                .collect(),
        }
    }

    pub fn list(&self, kind: PresetKind) -> &Vec<WindowPreset> {
        match kind {
            PresetKind::Size => &self.sizes,
            PresetKind::Ratio => &self.ratios,
        }
    }

    pub fn list_mut(&mut self, kind: PresetKind) -> &mut Vec<WindowPreset> {
        match kind {
            PresetKind::Size => &mut self.sizes,
            PresetKind::Ratio => &mut self.ratios,
        }
    }

    /// The entry `mode` locks to, if one has its value.
    pub fn find(&self, mode: SizeMode) -> Option<&WindowPreset> {
        let (list, dims) = match mode {
            SizeMode::Size(w, h) => (&self.sizes, (w, h)),
            SizeMode::Ratio(w, h) => (&self.ratios, (w, h)),
            _ => return None,
        };
        list.iter().find(|p| p.dims == dims)
    }

    /// `mode` in words: Automatic, Resizable, the name of the preset with its value, else
    /// the value.
    pub fn label(&self, mode: SizeMode) -> String {
        match mode {
            SizeMode::Auto => "Automatic".into(),
            SizeMode::Resizable => "Resizable".into(),
            SizeMode::Size(w, h) => self.find(mode).map_or_else(
                || PresetKind::Size.dims((w, h)),
                |p| p.label(PresetKind::Size),
            ),
            SizeMode::Ratio(w, h) => self.find(mode).map_or_else(
                || PresetKind::Ratio.dims((w, h)),
                |p| p.label(PresetKind::Ratio),
            ),
        }
    }

    /// Adds the entry `key = value` of the `kind` table, when it is valid and new.
    pub(crate) fn read_entry(
        list: &mut Vec<WindowPreset>,
        kind: PresetKind,
        key: &str,
        value: &str,
    ) {
        let Some(dims) = kind.parse(key) else {
            return;
        };
        let (show, name) = value.split_once(' ').unwrap_or((value, ""));
        let shown = match show {
            "show" => true,
            "hide" => false,
            _ => return,
        };
        if list.len() < MAX_PRESETS && list.iter().all(|p| p.dims != dims) {
            list.push(WindowPreset {
                name: clean_name(name),
                dims,
                shown,
            });
        }
    }

    /// The entry's `key = value` line.
    pub(crate) fn entry(kind: PresetKind, p: &WindowPreset) -> (String, String) {
        let show = if p.shown { "show" } else { "hide" };
        let value = if p.name.is_empty() {
            show.to_owned()
        } else {
            format!("{show} {}", p.name)
        };
        (kind.key(p.dims), value)
    }
}

/// How an app's window may be sized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SizeMode {
    /// As the shown activity's manifest asks: a fixed orientation, an aspect ratio limit or
    /// `resizeableActivity="false"` lock the window's shape; anything else is resizable.
    #[default]
    Auto,
    /// Any size.
    Resizable,
    /// Always this size in dp (width, height); the user can't resize it.
    Size(u32, u32),
    /// Always this shape (width : height); the user can resize it.
    Ratio(u32, u32),
}

impl SizeMode {
    /// The value in `permissions.toml`.
    pub fn key(self) -> String {
        match self {
            SizeMode::Auto => "auto".into(),
            SizeMode::Resizable => "resizable".into(),
            SizeMode::Size(w, h) => format!("size:{w}x{h}"),
            SizeMode::Ratio(w, h) => format!("ratio:{w}:{h}"),
        }
    }

    pub fn from_key(key: &str) -> Option<SizeMode> {
        Some(match key {
            "auto" => SizeMode::Auto,
            "resizable" => SizeMode::Resizable,
            _ => {
                if let Some(size) = key.strip_prefix("size:") {
                    let (w, h) = parse_size(size)?;
                    SizeMode::Size(w, h)
                } else {
                    let (w, h) = parse_ratio(key.strip_prefix("ratio:")?)?;
                    SizeMode::Ratio(w, h)
                }
            }
        })
    }
}

/// Who draws app windows' title bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TitleBar {
    /// Droiduin's own, with Back and the size menu (client-side decorations), where the
    /// desktop lets apps decorate.
    #[default]
    Droiduin,
    /// Droiduin's own even where the desktop insists on decorating windows itself (Hyprland,
    /// which draws no title bar).
    Always,
    /// The desktop's (server-side decorations); none where the desktop draws none.
    Desktop,
}

impl TitleBar {
    /// The value in `permissions.toml`.
    pub fn key(self) -> &'static str {
        match self {
            TitleBar::Droiduin => "droiduin",
            TitleBar::Always => "always",
            TitleBar::Desktop => "desktop",
        }
    }

    pub fn from_key(key: &str) -> Option<TitleBar> {
        match key {
            "droiduin" => Some(TitleBar::Droiduin),
            "always" => Some(TitleBar::Always),
            "desktop" => Some(TitleBar::Desktop),
            _ => None,
        }
    }
}

/// Which shortcuts work as Android's Back, besides the title bar's Back button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackKeys {
    /// Escape, when the app doesn't handle it.
    pub escape: bool,
    /// The mouse's back (side) button.
    pub mouse: bool,
    /// Alt+Left, when the app doesn't handle it.
    pub alt_left: bool,
    /// A two-finger touchpad swipe right where nothing scrolls further left.
    pub swipe: bool,
}

impl Default for BackKeys {
    fn default() -> BackKeys {
        BackKeys {
            escape: true,
            mouse: true,
            alt_left: true,
            swipe: true,
        }
    }
}

impl BackKeys {
    /// The `permissions.toml` keys, each with its switch.
    pub fn fields(&mut self) -> [(&'static str, &mut bool); 4] {
        [
            ("back_escape", &mut self.escape),
            ("back_mouse", &mut self.mouse),
            ("back_alt_left", &mut self.alt_left),
            ("back_swipe", &mut self.swipe),
        ]
    }
}

/// The window defaults of apps: the size they open at, the size mode of apps without
/// their own, whether each app's last size is remembered, their title bar and their Back
/// shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowDefaults {
    /// Width and height in dp.
    pub size: (u32, u32),
    pub mode: SizeMode,
    pub remember: bool,
    pub title_bar: TitleBar,
    pub back: BackKeys,
}

impl Default for WindowDefaults {
    fn default() -> WindowDefaults {
        WindowDefaults {
            size: DEFAULT_SIZE,
            mode: SizeMode::Auto,
            remember: true,
            title_bar: TitleBar::Droiduin,
            back: BackKeys::default(),
        }
    }
}

/// The Render resolution choices: how many times the window's resolution an app draws at.
pub const RENDER_SCALES: [f32; 3] = [1.0, 1.5, 2.0];

/// A stored render scale: a finite number. The Hub offers 1x/1.5x/2x (RENDER_SCALES), but
/// the store also accepts values below 1x: an app drawing at a fraction of the window's
/// resolution (e.g. 0.5x, a quarter of the pixels) is the cheapest way to lift a game that
/// the ARM translator makes CPU-bound, and every engine's own scaling handles it.
pub fn render_scale(text: &str) -> Option<f32> {
    let r = text.trim().parse::<f32>().ok()?;
    r.is_finite().then(|| r.clamp(0.25, 2.0))
}

/// A stored density factor ("Display size"): a finite number above 0.
pub fn density_factor(text: &str) -> Option<f32> {
    let f = text.trim().parse::<f32>().ok()?;
    (f.is_finite() && f > 0.0).then_some(f)
}

/// `"<w>x<h>"` in dp, each side in [`MIN_DP`]`..=`[`MAX_DP`].
pub fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    let (w, h) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    let ok = |v: u32| (MIN_DP..=MAX_DP).contains(&v);
    (ok(w) && ok(h)).then_some((w, h))
}

/// `"<w>:<h>"`, each term 1..=10000, the long side at most 10 times the short one.
pub fn parse_ratio(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once(':')?;
    let (w, h): (u32, u32) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    let ok = |v: u32| (1..=10_000).contains(&v);
    (ok(w) && ok(h) && w.max(h) <= w.min(h) * 10).then_some((w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_sizes_read_old_names_and_dp() {
        assert_eq!(parse_window_size("phone"), Some((450, 800)));
        assert_eq!(parse_window_size("tall_phone"), Some((390, 910)));
        assert_eq!(parse_window_size("tablet"), Some((720, 960)));
        assert_eq!(parse_window_size("landscape"), Some((1024, 576)));
        assert_eq!(parse_window_size("500x800"), Some((500, 800)));
        assert_eq!(parse_window_size("100x800"), None);
        assert_eq!(parse_window_size("tiny"), None);
    }

    #[test]
    fn default_sizes_have_the_default_ratios_shapes() {
        let sizes = WindowPresets::defaults(PresetKind::Size);
        let ratios = WindowPresets::defaults(PresetKind::Ratio);
        assert_eq!(sizes[0].dims, DEFAULT_SIZE);
        assert_eq!(sizes.len(), ratios.len());
        for (s, r) in sizes.iter().zip(&ratios) {
            let ((w, h), (rw, rh)) = (s.dims, r.dims);
            assert_eq!(w * rh, h * rw, "{} is not {rw}:{rh}", s.name);
        }
    }

    #[test]
    fn modes_round_trip_through_keys() {
        for m in [
            SizeMode::Auto,
            SizeMode::Resizable,
            SizeMode::Size(420, 900),
            SizeMode::Ratio(16, 9),
        ] {
            assert_eq!(SizeMode::from_key(&m.key()), Some(m));
        }
        assert_eq!(
            SizeMode::from_key("ratio:21:9"),
            Some(SizeMode::Ratio(21, 9))
        );
        assert_eq!(SizeMode::from_key("ratio:0:9"), None);
        assert_eq!(SizeMode::from_key("ratio:1:11"), None);
        assert_eq!(SizeMode::from_key("size:50x900"), None);
        assert_eq!(SizeMode::from_key("16:9"), None);
    }

    #[test]
    fn title_bars_round_trip_through_keys() {
        for t in [TitleBar::Droiduin, TitleBar::Always, TitleBar::Desktop] {
            assert_eq!(TitleBar::from_key(t.key()), Some(t));
        }
        assert_eq!(TitleBar::from_key("none"), None);
    }

    #[test]
    fn default_presets() {
        let p = WindowPresets::default();
        let labels = |kind| {
            p.list(kind)
                .iter()
                .map(|e| e.label(kind))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            labels(PresetKind::Size),
            ["Phone", "Tall phone", "Tablet", "Landscape"]
        );
        assert_eq!(labels(PresetKind::Ratio), ["9:16", "9:21", "3:4", "16:9"]);
        assert!(p.sizes.iter().chain(&p.ratios).all(|e| e.shown));
        assert_eq!(p.label(SizeMode::Size(720, 960)), "Tablet");
        assert_eq!(p.label(SizeMode::Size(500, 700)), "500 × 700");
        assert_eq!(p.label(SizeMode::Ratio(9, 21)), "9:21");
        assert_eq!(p.label(SizeMode::Auto), "Automatic");
    }

    #[test]
    fn preset_entries_validate_on_read() {
        let mut list = Vec::new();
        let kind = PresetKind::Ratio;
        for (key, value) in [
            ("4:3", "show Old TV"),
            ("21:9", "hide"),
            ("4:3", "show Again"), // repeats a value
            ("0:3", "show"),       // out of range
            ("1:11", "show"),      // too long
            ("16x9", "show"),      // a size, not a ratio
            ("2:1", "maybe Wide"), // neither show nor hide
            ("1:1", "show \u{7}  Square  "),
        ] {
            WindowPresets::read_entry(&mut list, kind, key, value);
        }
        assert_eq!(
            list,
            [
                WindowPreset::new("Old TV", (4, 3)),
                WindowPreset {
                    shown: false,
                    ..WindowPreset::new("", (21, 9))
                },
                WindowPreset::new("Square", (1, 1)),
            ]
        );
        assert_eq!(
            WindowPresets::entry(kind, &list[1]),
            ("21:9".into(), "hide".into())
        );
        let mut sizes = Vec::new();
        for i in 0..MAX_PRESETS + 3 {
            let w = 300 + i as u32;
            WindowPresets::read_entry(&mut sizes, PresetKind::Size, &format!("{w}x600"), "show");
        }
        assert_eq!(sizes.len(), MAX_PRESETS);
        WindowPresets::read_entry(&mut sizes, PresetKind::Size, "99999x600", "show");
        assert_eq!(sizes.len(), MAX_PRESETS);
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  Phone\n "), "Phone");
        assert_eq!(clean_name(&"x".repeat(60)).len(), MAX_NAME);
        assert_eq!(clean_name("   "), "");
    }
}
