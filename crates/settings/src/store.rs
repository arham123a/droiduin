//! The settings store, `data/system/settings.toml` under the prefix.
//!
//! One table per namespace, every value a string, as in Android's settings provider:
//!
//! ```toml
//! [global]
//! animator_duration_scale = "0.5"
//!
//! [system]
//! font_scale = "follow_host"
//!
//! [droiduin]
//! night_mode = "dark"
//! accent = "#4285F4"
//! ```
//!
//! The file is the subset of TOML this needs: `[table]` headers, `key = value` lines and `#`
//! comments. Keys are bare (`A-Za-z0-9_-`) or basic strings; values are basic (`"..."`) or
//! literal (`'...'`) strings, or bare tokens such as `1.5` read as their text. Lines that do
//! not parse, and unknown tables, are skipped on read and dropped on the next write, as are
//! comments. Writes go to a temporary file that is then renamed over the store, so readers
//! never see a partial file.
//!
//! Typed preferences use Android's key where Android has one with the same meaning
//! (`system.font_scale`, `global.*_animation_scale`, `system.time_12_24`), and the
//! `droiduin` table otherwise. Each accepts `follow_host`, which is also what a missing or
//! invalid value means.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs, io,
    path::{Path, PathBuf},
};

/// A settings namespace: Android's `Settings.Global`, `Settings.Secure`, `Settings.System`,
/// and Droiduin's own keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Namespace {
    Global,
    Secure,
    System,
    Droiduin,
}

impl Namespace {
    pub const ALL: [Namespace; 4] = [
        Namespace::Global,
        Namespace::Secure,
        Namespace::System,
        Namespace::Droiduin,
    ];

    /// The table name in the store, also the authority path of Android's settings URIs
    /// (`content://settings/global`).
    pub fn name(self) -> &'static str {
        match self {
            Namespace::Global => "global",
            Namespace::Secure => "secure",
            Namespace::System => "system",
            Namespace::Droiduin => "droiduin",
        }
    }

    fn from_name(name: &str) -> Option<Namespace> {
        Namespace::ALL.into_iter().find(|ns| ns.name() == name)
    }
}

/// A preference that either follows the host desktop or is set explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Pref<T> {
    #[default]
    FollowHost,
    Set(T),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NightMode {
    Light,
    Dark,
}

/// Clock format, `Settings.System.TIME_12_24`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeFormat {
    H12,
    H24,
}

/// Rendering backend, `droiduin.renderer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Renderer {
    #[default]
    Auto,
    Vulkan,
    Gl,
    Raster,
}

/// How long full logs stay on once turned on (seconds): apps' logs then hold every line, so
/// the switches turn themselves off (`droiduin.full_logs_until`, an app's
/// `full_logs_until` in the permissions).
pub const FULL_LOGS_FOR: u64 = 24 * 3600;

/// Whether full logs that turn off at `until` are on at `now` (Unix seconds). A time further
/// than [`FULL_LOGS_FOR`] ahead was not set by a switch (or the clock went back): off.
pub fn full_logs_on(until: Option<u64>, now: u64) -> bool {
    until.is_some_and(|u| u > now && u <= now + FULL_LOGS_FOR)
}

/// The value meaning "use the host's setting".
const FOLLOW_HOST: &str = "follow_host";

/// Typed keys: (namespace, key).
pub(crate) const NIGHT_MODE: (Namespace, &str) = (Namespace::Droiduin, "night_mode");
pub(crate) const ACCENT: (Namespace, &str) = (Namespace::Droiduin, "accent");
pub(crate) const LOCALE: (Namespace, &str) = (Namespace::Droiduin, "locale");
pub(crate) const RENDERER: (Namespace, &str) = (Namespace::Droiduin, "renderer");
pub(crate) const DENSITY_FACTOR: (Namespace, &str) = (Namespace::Droiduin, "density_factor");
pub(crate) const RENDER_SCALE: (Namespace, &str) = (Namespace::Droiduin, "render_scale");
pub(crate) const SHOW_FPS: (Namespace, &str) = (Namespace::Droiduin, "show_fps");
/// Replaced by [`FULL_LOGS_UNTIL`] ([`Store::migrate_detailed_logs`]).
const DETAILED_LOGS: (Namespace, &str) = (Namespace::Droiduin, "detailed_logs");
const FULL_LOGS_UNTIL: (Namespace, &str) = (Namespace::Droiduin, "full_logs_until");
const AUTOFILL_SERVICE: (Namespace, &str) = (Namespace::Secure, "autofill_service");
const CREDENTIAL_SERVICE: (Namespace, &str) = (Namespace::Secure, "credential_service");
const CREDENTIAL_SERVICE_PRIMARY: (Namespace, &str) =
    (Namespace::Secure, "credential_service_primary");
const PICKER_APP: (Namespace, &str) = (Namespace::Droiduin, "picker_app");
const TTS_ENGINE: (Namespace, &str) = (Namespace::Droiduin, "tts_engine");
const TTS_RATE: (Namespace, &str) = (Namespace::Droiduin, "tts_rate");
const TTS_PITCH: (Namespace, &str) = (Namespace::Droiduin, "tts_pitch");
pub(crate) const FONT_SCALE: (Namespace, &str) = (Namespace::System, "font_scale");
pub(crate) const TIME_12_24: (Namespace, &str) = (Namespace::System, "time_12_24");
pub(crate) const ANIMATOR_DURATION_SCALE: (Namespace, &str) =
    (Namespace::Global, "animator_duration_scale");
pub(crate) const TRANSITION_ANIMATION_SCALE: (Namespace, &str) =
    (Namespace::Global, "transition_animation_scale");
pub(crate) const WINDOW_ANIMATION_SCALE: (Namespace, &str) =
    (Namespace::Global, "window_animation_scale");

/// The settings of one prefix: a string map per [`Namespace`], plus typed accessors.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Store {
    tables: [BTreeMap<String, String>; 4],
}

/// `<prefix>/data/system/settings.toml`.
pub fn store_path(prefix: &Path) -> PathBuf {
    prefix.join("data/system/settings.toml")
}

impl Store {
    /// Reads the store at `path`; empty if the file does not exist.
    pub fn load(path: &Path) -> io::Result<Store> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(Store::parse(&text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Store::default()),
            Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        }
    }

    /// Writes the store to `path` atomically (temporary file, fsync, rename), creating the
    /// directory if needed.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        write_atomic(path, &self.format())
    }

    pub fn get(&self, ns: Namespace, key: &str) -> Option<&str> {
        self.tables[ns as usize].get(key).map(String::as_str)
    }

    pub fn set(&mut self, ns: Namespace, key: &str, value: impl Into<String>) {
        self.tables[ns as usize].insert(key.to_owned(), value.into());
    }

    pub fn remove(&mut self, ns: Namespace, key: &str) -> Option<String> {
        self.tables[ns as usize].remove(key)
    }

    /// All keys of a namespace with their raw values, sorted by key.
    pub fn entries(&self, ns: Namespace) -> impl Iterator<Item = (&str, &str)> {
        self.tables[ns as usize]
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn night_mode(&self) -> Pref<NightMode> {
        self.pref(NIGHT_MODE, |v| match v {
            "light" => Some(NightMode::Light),
            "dark" => Some(NightMode::Dark),
            _ => None,
        })
    }

    pub fn set_night_mode(&mut self, v: Pref<NightMode>) {
        self.set_pref(NIGHT_MODE, v, |m| match m {
            NightMode::Light => "light".into(),
            NightMode::Dark => "dark".into(),
        });
    }

    /// The accent seed as `0xRRGGBB`, stored as `#RRGGBB`.
    pub fn accent(&self) -> Pref<u32> {
        self.pref(ACCENT, parse_hex_color)
    }

    pub fn set_accent(&mut self, v: Pref<u32>) {
        self.set_pref(ACCENT, v, |rgb| format!("#{:06X}", rgb & 0xff_ffff));
    }

    /// `Settings.System.FONT_SCALE`: a positive float.
    pub fn font_scale(&self) -> Pref<f32> {
        self.pref(FONT_SCALE, |v| parse_float(v).filter(|f| *f > 0.0))
    }

    pub fn set_font_scale(&mut self, v: Pref<f32>) {
        self.set_pref(FONT_SCALE, v, f32::to_string);
    }

    /// Locales as BCP-47 tags in priority order, stored comma-separated like
    /// `LocaleList.toLanguageTags()`.
    pub fn locales(&self) -> Pref<Vec<String>> {
        self.pref(LOCALE, |v| {
            let tags: Vec<String> = v
                .split(',')
                .map(str::trim)
                .filter(|t| is_language_tag(t))
                .map(str::to_owned)
                .collect();
            (!tags.is_empty()).then_some(tags)
        })
    }

    pub fn set_locales(&mut self, v: Pref<Vec<String>>) {
        self.set_pref(LOCALE, v, |tags| tags.join(","));
    }

    /// `Settings.Global.ANIMATOR_DURATION_SCALE`: 0 (off) or more.
    pub fn animator_duration_scale(&self) -> Pref<f32> {
        self.pref(ANIMATOR_DURATION_SCALE, parse_animation_scale)
    }

    pub fn set_animator_duration_scale(&mut self, v: Pref<f32>) {
        self.set_pref(ANIMATOR_DURATION_SCALE, v, f32::to_string);
    }

    /// `Settings.Global.TRANSITION_ANIMATION_SCALE`.
    pub fn transition_animation_scale(&self) -> Pref<f32> {
        self.pref(TRANSITION_ANIMATION_SCALE, parse_animation_scale)
    }

    pub fn set_transition_animation_scale(&mut self, v: Pref<f32>) {
        self.set_pref(TRANSITION_ANIMATION_SCALE, v, f32::to_string);
    }

    /// `Settings.Global.WINDOW_ANIMATION_SCALE`.
    pub fn window_animation_scale(&self) -> Pref<f32> {
        self.pref(WINDOW_ANIMATION_SCALE, parse_animation_scale)
    }

    pub fn set_window_animation_scale(&mut self, v: Pref<f32>) {
        self.set_pref(WINDOW_ANIMATION_SCALE, v, f32::to_string);
    }

    /// `Settings.System.TIME_12_24`: `12` or `24`.
    pub fn time_12_24(&self) -> Pref<TimeFormat> {
        self.pref(TIME_12_24, |v| match v {
            "12" => Some(TimeFormat::H12),
            "24" => Some(TimeFormat::H24),
            _ => None,
        })
    }

    pub fn set_time_12_24(&mut self, v: Pref<TimeFormat>) {
        self.set_pref(TIME_12_24, v, |t| match t {
            TimeFormat::H12 => "12".into(),
            TimeFormat::H24 => "24".into(),
        });
    }

    /// `droiduin.renderer`: `auto` (also when missing or invalid), `vulkan`, `gl` or `raster`.
    pub fn renderer(&self) -> Renderer {
        match self.get(RENDERER.0, RENDERER.1) {
            Some("vulkan") => Renderer::Vulkan,
            Some("gl") => Renderer::Gl,
            Some("raster") => Renderer::Raster,
            _ => Renderer::Auto,
        }
    }

    pub fn set_renderer(&mut self, r: Renderer) {
        let value = match r {
            Renderer::Auto => {
                self.remove(RENDERER.0, RENDERER.1);
                return;
            }
            Renderer::Vulkan => "vulkan",
            Renderer::Gl => "gl",
            Renderer::Raster => "raster",
        };
        self.set(RENDERER.0, RENDERER.1, value);
    }

    /// `droiduin.show_fps`: whether the hub shows the running game's presented
    /// frame rate, from the swap counter the runtime writes for measurement
    /// tooling. Off when missing (the default) or not `"1"`; apps never read it.
    pub fn show_fps(&self) -> bool {
        self.get(SHOW_FPS.0, SHOW_FPS.1) == Some("1")
    }

    pub fn set_show_fps(&mut self, on: bool) {
        match on {
            true => self.set(SHOW_FPS.0, SHOW_FPS.1, "1"),
            false => {
                self.remove(SHOW_FPS.0, SHOW_FPS.1);
            }
        }
    }

    /// `droiduin.density_factor`: the user's multiplier on the output's density, `None` for
    /// the default (missing, `auto`, or not a positive float).
    pub fn density_factor(&self) -> Option<f32> {
        self.get(DENSITY_FACTOR.0, DENSITY_FACTOR.1)
            .and_then(parse_float)
            .filter(|f| *f > 0.0)
    }

    pub fn set_density_factor(&mut self, factor: Option<f32>) {
        match factor {
            Some(f) => self.set(DENSITY_FACTOR.0, DENSITY_FACTOR.1, f.to_string()),
            None => {
                self.remove(DENSITY_FACTOR.0, DENSITY_FACTOR.1);
            }
        }
    }

    /// `droiduin.render_scale`: how many times the window's resolution apps draw at
    /// ([`crate::window::render_scale`]), `None` for the default (missing or not such a
    /// value).
    pub fn render_scale(&self) -> Option<f32> {
        self.get(RENDER_SCALE.0, RENDER_SCALE.1)
            .and_then(crate::window::render_scale)
    }

    pub fn set_render_scale(&mut self, scale: Option<f32>) {
        match scale {
            Some(r) => self.set(RENDER_SCALE.0, RENDER_SCALE.1, r.to_string()),
            None => {
                self.remove(RENDER_SCALE.0, RENDER_SCALE.1);
            }
        }
    }

    /// `droiduin.full_logs_until`: when the full logs of every app turn themselves off, in
    /// seconds since the Unix epoch (see [`full_logs_on`]); `None` when they are off.
    pub fn full_logs_until(&self) -> Option<u64> {
        self.get(FULL_LOGS_UNTIL.0, FULL_LOGS_UNTIL.1)
            .and_then(|v| v.trim().parse().ok())
    }

    pub fn set_full_logs_until(&mut self, until: Option<u64>) {
        self.set_or_remove(FULL_LOGS_UNTIL, until.map(|u| u.to_string()));
    }

    /// Replaces an older version's `droiduin.detailed_logs = "1"` with full logs on for
    /// [`FULL_LOGS_FOR`] from `now` (Unix seconds). Returns whether the store changed.
    pub fn migrate_detailed_logs(&mut self, now: u64) -> bool {
        let Some(old) = self.remove(DETAILED_LOGS.0, DETAILED_LOGS.1) else {
            return false;
        };
        if old == "1" && self.full_logs_until().is_none() {
            self.set_full_logs_until(Some(now + FULL_LOGS_FOR));
        }
        true
    }

    /// `secure.autofill_service` (Android's `Settings.Secure.AUTOFILL_SERVICE`): the autofill
    /// service apps fill with, as a flattened component (`<package>/<class>`); `None` for no
    /// autofill (the default). Only the hub and Droiduin's own confirmation write it.
    pub fn autofill_service(&self) -> Option<(&str, &str)> {
        let (package, class) = self
            .get(AUTOFILL_SERVICE.0, AUTOFILL_SERVICE.1)?
            .trim()
            .split_once('/')?;
        (!package.is_empty() && !class.is_empty()).then_some((package, class))
    }

    /// Sets the autofill service to `class` of `package` (a class starting with `.` is in the
    /// package), or none.
    pub fn set_autofill_service(&mut self, service: Option<(&str, &str)>) {
        self.set_or_remove(AUTOFILL_SERVICE, service.map(flatten));
    }

    /// The credential providers the user enabled (Android 14+'s "Passwords, passkeys &
    /// accounts"), primary first: `secure.credential_service_primary` and
    /// `secure.credential_service` (Android's `Settings.Secure` keys: flattened components
    /// separated by `:`), without repeats; none by default. Only the hub and Droiduin's own
    /// confirmation write them.
    pub fn credential_providers(&self) -> Vec<(&str, &str)> {
        let mut out: Vec<(&str, &str)> = Vec::new();
        for key in [CREDENTIAL_SERVICE_PRIMARY, CREDENTIAL_SERVICE] {
            for c in self.get(key.0, key.1).unwrap_or("").split(':') {
                if let Some((p, class)) = c.trim().split_once('/')
                    && !p.is_empty()
                    && !class.is_empty()
                    && !out.contains(&(p, class))
                {
                    out.push((p, class));
                }
            }
        }
        out
    }

    /// The primary credential provider (`secure.credential_service_primary`), if any.
    pub fn credential_primary(&self) -> Option<(&str, &str)> {
        let (p, c) = self
            .get(CREDENTIAL_SERVICE_PRIMARY.0, CREDENTIAL_SERVICE_PRIMARY.1)?
            .split(':')
            .next()?
            .trim()
            .split_once('/')?;
        (!p.is_empty() && !c.is_empty()).then_some((p, c))
    }

    /// Enables or disables provider `class` of `package` (a class starting with `.` is in
    /// the package); disabling the primary leaves no primary.
    pub fn set_credential_provider(&mut self, (package, class): (&str, &str), enabled: bool) {
        let me = flatten((package, class));
        let mut list: Vec<String> = self
            .get(CREDENTIAL_SERVICE.0, CREDENTIAL_SERVICE.1)
            .unwrap_or("")
            .split(':')
            .map(str::trim)
            .filter(|c| !c.is_empty() && *c != me)
            .map(str::to_owned)
            .collect();
        if enabled {
            list.push(me.clone());
        } else if self
            .get(CREDENTIAL_SERVICE_PRIMARY.0, CREDENTIAL_SERVICE_PRIMARY.1)
            .is_some_and(|p| p.trim() == me)
        {
            self.set_or_remove(CREDENTIAL_SERVICE_PRIMARY, None);
        }
        self.set_or_remove(
            CREDENTIAL_SERVICE,
            (!list.is_empty()).then(|| list.join(":")),
        );
    }

    /// Makes `provider` the primary credential provider (enabled too), or none.
    pub fn set_credential_primary(&mut self, provider: Option<(&str, &str)>) {
        if let Some(p) = provider {
            self.set_credential_provider(p, true);
        }
        self.set_or_remove(CREDENTIAL_SERVICE_PRIMARY, provider.map(flatten));
    }

    /// `droiduin.picker_app`: the package of the installed app that picks pictures, videos
    /// and files for the other apps (their implicit `ACTION_PICK` and `ACTION_GET_CONTENT`
    /// that its activities take); `None` for the desktop's file chooser (the default). Only
    /// the hub writes it.
    pub fn picker_app(&self) -> Option<&str> {
        self.get(PICKER_APP.0, PICKER_APP.1)
            .map(str::trim)
            .filter(|p| !p.is_empty())
    }

    pub fn set_picker_app(&mut self, package: Option<&str>) {
        self.set_or_remove(PICKER_APP, package.map(str::to_owned));
    }

    /// `droiduin.tts_engine`: the id of the user's text-to-speech engine (`speechd`, ...);
    /// `None` for the first one available.
    pub fn tts_engine(&self) -> Option<&str> {
        self.get(TTS_ENGINE.0, TTS_ENGINE.1)
            .map(str::trim)
            .filter(|e| !e.is_empty())
    }

    pub fn set_tts_engine(&mut self, id: Option<&str>) {
        self.set_or_remove(TTS_ENGINE, id.map(str::to_owned));
    }

    /// `droiduin.tts_rate`: the speech rate apps get when they don't set one (Android's
    /// `Settings.Secure.TTS_DEFAULT_RATE`, as a multiplier: 1.0 is normal); `None` for normal.
    pub fn tts_rate(&self) -> Option<f32> {
        self.tts_factor(TTS_RATE)
    }

    pub fn set_tts_rate(&mut self, rate: Option<f32>) {
        self.set_or_remove(TTS_RATE, rate.map(|r| r.to_string()));
    }

    /// `droiduin.tts_pitch`: the pitch apps get when they don't set one (Android's
    /// `Settings.Secure.TTS_DEFAULT_PITCH`, as a multiplier); `None` for normal.
    pub fn tts_pitch(&self) -> Option<f32> {
        self.tts_factor(TTS_PITCH)
    }

    pub fn set_tts_pitch(&mut self, pitch: Option<f32>) {
        self.set_or_remove(TTS_PITCH, pitch.map(|p| p.to_string()));
    }

    /// `droiduin.tts_voice_<engine>`: the voice of `engine` that apps get when they choose
    /// none.
    pub fn tts_voice(&self, engine: &str) -> Option<&str> {
        self.get(Namespace::Droiduin, &format!("tts_voice_{engine}"))
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }

    pub fn set_tts_voice(&mut self, engine: &str, voice: Option<&str>) {
        let key = format!("tts_voice_{engine}");
        self.set_or_remove((Namespace::Droiduin, &key), voice.map(str::to_owned));
    }

    fn tts_factor(&self, (ns, key): (Namespace, &str)) -> Option<f32> {
        self.get(ns, key)
            .and_then(|v| parse_float(v.trim()))
            .filter(|f| *f > 0.0)
    }

    pub(crate) fn set_or_remove(&mut self, (ns, key): (Namespace, &str), value: Option<String>) {
        match value {
            Some(v) => self.set(ns, key, v),
            None => {
                self.remove(ns, key);
            }
        }
    }

    fn pref<T>(&self, (ns, key): (Namespace, &str), parse: impl Fn(&str) -> Option<T>) -> Pref<T> {
        match self.get(ns, key).map(str::trim) {
            None | Some(FOLLOW_HOST) => Pref::FollowHost,
            Some(v) => parse(v).map_or(Pref::FollowHost, Pref::Set),
        }
    }

    /// `FollowHost` removes the key, the same meaning with less to read.
    fn set_pref<T>(
        &mut self,
        (ns, key): (Namespace, &str),
        v: Pref<T>,
        fmt: impl Fn(&T) -> String,
    ) {
        match v {
            Pref::FollowHost => {
                self.remove(ns, key);
            }
            Pref::Set(v) => self.set(ns, key, fmt(&v)),
        }
    }

    fn parse(text: &str) -> Store {
        let mut store = Store::default();
        let mut table = None;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                table = rest
                    .split_once(']')
                    .filter(|(_, tail)| is_blank_or_comment(tail))
                    .and_then(|(name, _)| Namespace::from_name(name.trim()));
                continue;
            }
            if let (Some(ns), Some((key, value))) = (table, parse_entry(line)) {
                store.tables[ns as usize].insert(key, value);
            }
        }
        store
    }

    fn format(&self) -> String {
        let mut out = String::from(
            "# Droiduin settings. Values are strings; follow_host means the desktop's.\n",
        );
        for ns in Namespace::ALL {
            let table = &self.tables[ns as usize];
            if table.is_empty() {
                continue;
            }
            let _ = write!(out, "\n[{}]\n", ns.name());
            for (key, value) in table {
                if is_bare_key(key) {
                    out.push_str(key);
                } else {
                    push_quoted(&mut out, key);
                }
                out.push_str(" = ");
                push_quoted(&mut out, value);
                out.push('\n');
            }
        }
        out
    }
}

/// Writes `text` to `path` atomically (temporary file, fsync, rename), creating the
/// directory if needed.
pub(crate) fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let file = fs::File::create(&tmp)?;
        io::Write::write_all(&mut &file, text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// `#RRGGBB` (or `RRGGBB`) to `0xRRGGBB`.
pub(crate) fn parse_hex_color(v: &str) -> Option<u32> {
    let hex = v.strip_prefix('#').unwrap_or(v);
    (hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()
}

/// `<package>/<class>`, a class starting with `.` completed with the package (Android's
/// `ComponentName.flattenToString`).
fn flatten((package, class): (&str, &str)) -> String {
    match class.strip_prefix('.') {
        Some(rest) => format!("{package}/{package}.{rest}"),
        None => format!("{package}/{class}"),
    }
}

fn parse_float(v: &str) -> Option<f32> {
    v.parse::<f32>().ok().filter(|f| f.is_finite())
}

fn parse_animation_scale(v: &str) -> Option<f32> {
    parse_float(v).filter(|f| *f >= 0.0)
}

/// A plausible BCP-47 tag: alphanumeric subtags joined by `-`, the first 2 to 8 letters.
pub(crate) fn is_language_tag(tag: &str) -> bool {
    let mut subtags = tag.split('-');
    let lang = subtags.next().unwrap_or("");
    (2..=8).contains(&lang.len())
        && lang.bytes().all(|b| b.is_ascii_alphabetic())
        && subtags
            .all(|s| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

pub(crate) fn is_bare_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn is_blank_or_comment(s: &str) -> bool {
    let s = s.trim_start();
    s.is_empty() || s.starts_with('#')
}

/// `key = value` with an optional trailing comment.
pub(crate) fn parse_entry(line: &str) -> Option<(String, String)> {
    let (key, rest) = if line.starts_with('"') {
        parse_string(line)?
    } else {
        let end = line.find(|c: char| c == '=' || c.is_whitespace())?;
        let key = &line[..end];
        is_bare_key(key).then(|| (key.to_owned(), &line[end..]))?
    };
    let rest = rest.trim_start().strip_prefix('=')?.trim_start();
    let (value, tail) = if rest.starts_with(['"', '\'']) {
        parse_string(rest)?
    } else {
        let end = rest.find('#').unwrap_or(rest.len());
        let token = rest[..end].trim_end();
        (!token.is_empty()).then(|| (token.to_owned(), &rest[end..]))?
    };
    is_blank_or_comment(tail).then_some((key, value))
}

/// A basic (`"..."`, with escapes) or literal (`'...'`) string at the start of `s`, and the
/// text after it.
pub(crate) fn parse_string(s: &str) -> Option<(String, &str)> {
    let quote = s.chars().next()?;
    let body = &s[1..];
    if quote == '\'' {
        let end = body.find('\'')?;
        return Some((body[..end].to_owned(), &body[end + 1..]));
    }
    let mut out = String::new();
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((out, &body[i + 1..])),
            '\\' => {
                let (_, e) = chars.next()?;
                out.push(match e {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    '"' => '"',
                    '\\' => '\\',
                    'u' | 'U' => {
                        let len = if e == 'u' { 4 } else { 8 };
                        let hex: String = (0..len)
                            .map(|_| chars.next().map(|(_, h)| h))
                            .collect::<Option<_>>()?;
                        char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?
                    }
                    _ => return None,
                });
            }
            c => out.push(c),
        }
    }
    None
}

pub(crate) fn push_quoted(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_providers_are_enabled_with_one_primary() {
        let mut store = Store::default();
        assert!(store.credential_providers().is_empty());
        store.set_credential_provider(("com.v", ".Keys"), true);
        store.set_credential_provider(("com.w", "com.w.P"), true);
        assert_eq!(
            store.get(Namespace::Secure, "credential_service"),
            Some("com.v/com.v.Keys:com.w/com.w.P")
        );
        store.set_credential_primary(Some(("com.w", "com.w.P")));
        assert_eq!(store.credential_primary(), Some(("com.w", "com.w.P")));
        // The primary first, once.
        assert_eq!(
            store.credential_providers(),
            [("com.w", "com.w.P"), ("com.v", "com.v.Keys")]
        );
        store.set_credential_provider(("com.w", "com.w.P"), false);
        assert_eq!(store.credential_primary(), None);
        assert_eq!(store.credential_providers(), [("com.v", "com.v.Keys")]);
        store.set_credential_provider(("com.v", "com.v.Keys"), false);
        assert_eq!(store.get(Namespace::Secure, "credential_service"), None);
        // Something else in the key: no provider.
        store.set(Namespace::Secure, "credential_service", "garbage::/x");
        assert!(store.credential_providers().is_empty());
    }

    #[test]
    fn picker_app_is_a_package_or_the_desktop() {
        let mut store = Store::default();
        assert_eq!(store.picker_app(), None);
        store.set_picker_app(Some("com.g"));
        assert_eq!(store.get(Namespace::Droiduin, "picker_app"), Some("com.g"));
        assert_eq!(store.picker_app(), Some("com.g"));
        store.set_picker_app(None);
        assert_eq!(store.get(Namespace::Droiduin, "picker_app"), None);
        store.set(Namespace::Droiduin, "picker_app", " ");
        assert_eq!(store.picker_app(), None);
    }

    #[test]
    fn autofill_service_is_a_flattened_component() {
        let mut store = Store::default();
        assert_eq!(store.autofill_service(), None);
        store.set_autofill_service(Some(("com.v", ".Fill")));
        assert_eq!(
            store.get(Namespace::Secure, "autofill_service"),
            Some("com.v/com.v.Fill")
        );
        assert_eq!(store.autofill_service(), Some(("com.v", "com.v.Fill")));
        store.set_autofill_service(None);
        assert_eq!(store.get(Namespace::Secure, "autofill_service"), None);
        // Something else in the key (an app can't write it): no service.
        store.set(Namespace::Secure, "autofill_service", "garbage");
        assert_eq!(store.autofill_service(), None);
    }

    #[test]
    fn parses_toml_subset() {
        let store = Store::parse(
            r##"
# comment
[global]
animator_duration_scale = 0.5   # bare token
"weird key" = "a\"b\\cé"

[ system ]
font_scale = 'follow_host'
broken line
time_12_24 = "24" trailing

[unknown]
x = "1"

[droiduin]
night_mode = "dark"
accent = "#4285f4"
"##,
        );
        assert_eq!(
            store.get(Namespace::Global, "animator_duration_scale"),
            Some("0.5")
        );
        assert_eq!(store.get(Namespace::Global, "weird key"), Some("a\"b\\cé"));
        assert_eq!(
            store.get(Namespace::System, "font_scale"),
            Some("follow_host")
        );
        assert_eq!(store.get(Namespace::System, "time_12_24"), None);
        assert_eq!(store.entries(Namespace::System).count(), 1);
        assert_eq!(store.animator_duration_scale(), Pref::Set(0.5));
        assert_eq!(store.font_scale(), Pref::FollowHost);
        assert_eq!(store.night_mode(), Pref::Set(NightMode::Dark));
        assert_eq!(store.accent(), Pref::Set(0x4285f4));
    }

    #[test]
    fn invalid_values_follow_host() {
        let mut store = Store::default();
        store.set(Namespace::System, "font_scale", "-1");
        store.set(Namespace::Droiduin, "accent", "blue");
        store.set(Namespace::Droiduin, "locale", "en_US.UTF-8");
        store.set(Namespace::Droiduin, "density_factor", "auto");
        assert_eq!(store.font_scale(), Pref::FollowHost);
        assert_eq!(store.accent(), Pref::FollowHost);
        assert_eq!(store.locales(), Pref::FollowHost);
        assert_eq!(store.density_factor(), None);
        store.set(Namespace::Droiduin, "render_scale", "sharp");
        assert_eq!(store.render_scale(), None);
        // Held to what the display takes.
        store.set(Namespace::Droiduin, "render_scale", "3");
        assert_eq!(store.render_scale(), Some(2.0));
        store.set(Namespace::Droiduin, "render_scale", "0.5");
        assert_eq!(store.render_scale(), Some(1.0));
        assert_eq!(store.renderer(), Renderer::Auto);
        assert_eq!(store.full_logs_until(), None);
    }

    #[test]
    fn typed_setters_round_trip_through_text() {
        let mut store = Store::default();
        store.set_night_mode(Pref::Set(NightMode::Light));
        store.set_accent(Pref::Set(0x0a0b0c));
        store.set_font_scale(Pref::Set(1.15));
        store.set_locales(Pref::Set(vec!["fr-CA".into(), "en-US".into()]));
        store.set_animator_duration_scale(Pref::Set(0.0));
        store.set_transition_animation_scale(Pref::Set(2.0));
        store.set_window_animation_scale(Pref::Set(0.5));
        store.set_time_12_24(Pref::Set(TimeFormat::H24));
        store.set_renderer(Renderer::Vulkan);
        store.set_density_factor(Some(1.25));
        store.set_render_scale(Some(1.5));
        store.set_full_logs_until(Some(1_800_000_000));
        store.set(Namespace::Secure, "odd\nkey", "tab\there \"q\" \u{1}");

        let text = store.format();
        assert!(text.contains("accent = \"#0A0B0C\""));
        let back = Store::parse(&text);
        assert_eq!(back, store);
        assert_eq!(
            back.locales(),
            Pref::Set(vec!["fr-CA".into(), "en-US".into()])
        );
        assert_eq!(back.time_12_24(), Pref::Set(TimeFormat::H24));
        assert_eq!(back.animator_duration_scale(), Pref::Set(0.0));
        assert_eq!(back.renderer(), Renderer::Vulkan);
        assert_eq!(back.density_factor(), Some(1.25));
        assert_eq!(back.render_scale(), Some(1.5));
        assert_eq!(back.full_logs_until(), Some(1_800_000_000));

        store.set_night_mode(Pref::FollowHost);
        store.set_renderer(Renderer::Auto);
        assert_eq!(store.get(Namespace::Droiduin, "night_mode"), None);
        assert_eq!(store.get(Namespace::Droiduin, "renderer"), None);
    }

    #[test]
    fn full_logs_turn_themselves_off() {
        let now = 1_800_000_000;
        assert!(full_logs_on(Some(now + FULL_LOGS_FOR), now));
        assert!(!full_logs_on(Some(now), now));
        assert!(!full_logs_on(Some(now + FULL_LOGS_FOR + 1), now));
        assert!(!full_logs_on(None, now));

        // Detailed logs on: full logs for a day from the upgrade; off: nothing.
        let mut store = Store::parse("[droiduin]\ndetailed_logs = \"1\"\n");
        assert!(store.migrate_detailed_logs(now));
        assert_eq!(store.full_logs_until(), Some(now + FULL_LOGS_FOR));
        assert_eq!(store.get(Namespace::Droiduin, "detailed_logs"), None);
        assert!(!store.migrate_detailed_logs(now + 5));
        let mut store = Store::parse("[droiduin]\ndetailed_logs = \"0\"\n");
        assert!(store.migrate_detailed_logs(now));
        assert_eq!(store.full_logs_until(), None);
    }

    #[test]
    fn speech_defaults_round_trip() {
        let mut store = Store::default();
        assert_eq!((store.tts_rate(), store.tts_pitch()), (None, None));
        store.set_tts_engine(Some("kokoro"));
        store.set_tts_rate(Some(1.5));
        store.set_tts_pitch(Some(0.75));
        store.set_tts_voice("kokoro", Some("bf_emma"));
        let back = Store::parse(&store.format());
        assert_eq!(back.tts_engine(), Some("kokoro"));
        assert_eq!(back.tts_rate(), Some(1.5));
        assert_eq!(back.tts_pitch(), Some(0.75));
        assert_eq!(back.tts_voice("kokoro"), Some("bf_emma"));
        assert_eq!(back.tts_voice("speechd"), None);
        store.set_tts_engine(None);
        store.set_tts_rate(None);
        store.set_tts_voice("kokoro", None);
        assert_eq!(store.get(Namespace::Droiduin, "tts_engine"), None);
        assert_eq!(store.get(Namespace::Droiduin, "tts_rate"), None);
        assert_eq!(store.tts_voice("kokoro"), None);
        store.set(Namespace::Droiduin, "tts_pitch", "0");
        assert_eq!(store.tts_pitch(), None);
    }

    #[test]
    fn save_is_atomic_and_loads_back() {
        let dir = std::env::temp_dir().join(format!("settings-store-{}", std::process::id()));
        let path = store_path(&dir);
        assert_eq!(Store::load(&path).unwrap(), Store::default());

        let mut store = Store::default();
        store.set(Namespace::Global, "adb_enabled", "0");
        store.save(&path).unwrap();
        assert_eq!(Store::load(&path).unwrap(), store);
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, ["settings.toml"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
