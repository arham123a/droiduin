//! Window size and density math: dp, Wayland logical units and buffer pixels.
//!
//! Android density is `dpi / 160` with an integer `dpi`, and phones ship one of the standard
//! `DisplayMetrics.DENSITY_*` buckets (apps' size thresholds assume them). We take
//! `160 × compositor scale × user factor` and snap it to the nearest bucket ([`snap_dpi`]);
//! `density` is that dpi times AOSP's `DENSITY_DEFAULT_SCALE`, exactly the
//! `DisplayMetrics.density` the framework derives from `densityDpi`. Explicit factors (the
//! `DROIDUIN_DENSITY_FACTOR` override, the setting) snap the same way, so a bucket's own
//! `dpi / 160` gives exactly that dpi. One Wayland logical unit is `scale` buffer pixels, and
//! window sizes in dp become `dp × factor` logical units ([`dp_to_logical`]): a dp is about
//! `factor` logical units, off by the snap (a window of N dp shows `N × factor × scale / density`
//! dp, within a few percent of N). Fractional scales come from `wp_fractional_scale_v1` in
//! 120ths; integer `wl_surface` buffer scales are expressed in the same unit (`n × 120`).
//!
//! Render scale ("Render resolution"): an app can draw at more pixels than its window has,
//! and the compositor scales the buffer down to the window (`wp_viewport`, on the GPU). The
//! dpi above is then multiplied by the render scale and snapped again, and one logical unit
//! is `compositor scale × render dpi / plain dpi` buffer pixels ([`buffer_scale_120`]): the
//! ratio of the two buckets, not the render scale itself, so the window shows the same dp
//! at every render scale (off by the rounding to 120ths, under 0.5%; exact at whole
//! compositor scales). The table ends at 640 dpi, so a window already above 320 dpi gets
//! less than twice its pixels. [`WindowSize::scale_120`] is that buffer scale, which
//! everything between logical units and px uses; the compositor's own scale is only what
//! the next size is computed from. At render scale 1 the two are the same number.

/// Fixed-point denominator of `wp_fractional_scale_v1.preferred_scale`.
pub(crate) const SCALE_DENOM: u32 = 120;

/// Android's baseline density (`DisplayMetrics.DENSITY_DEFAULT`).
pub const BASE_DPI: f32 = 160.0;

/// Current size and density of a window, as the framework sees it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowSize {
    /// Buffer size in pixels (Android `px`).
    pub width_px: u32,
    pub height_px: u32,
    /// Surface size in Wayland logical units.
    pub width_logical: u32,
    pub height_logical: u32,
    /// Buffer pixels per logical unit in 120ths (120 = 1.0): the compositor's scale, times
    /// the render ratio (see the module docs).
    pub scale_120: u32,
    /// The compositor's scale in 120ths: what a new size of this window starts from.
    pub(crate) host_scale_120: u32,
    /// Android density: px per dp, `dpi() / 160` (see the module docs).
    pub density: f32,
}

impl WindowSize {
    /// The size of a `width_logical` x `height_logical` surface at the compositor's scale
    /// `host_scale_120`, for a user `factor` and render scale `render`.
    pub(crate) fn new(
        width_logical: u32,
        height_logical: u32,
        host_scale_120: u32,
        Scaling { factor, render }: Scaling,
    ) -> Self {
        let (plain, dpi) = dpis(host_scale_120, factor, render);
        let scale_120 = ratio_120(host_scale_120, plain, dpi);
        WindowSize {
            width_px: logical_to_px(width_logical, scale_120),
            height_px: logical_to_px(height_logical, scale_120),
            width_logical,
            height_logical,
            scale_120,
            host_scale_120,
            density: dpi as f32 * (1.0 / BASE_DPI),
        }
    }

    /// `densityDpi` for `DisplayMetrics`.
    pub fn dpi(&self) -> f32 {
        (BASE_DPI * self.density).round()
    }

    pub fn width_dp(&self) -> f32 {
        self.width_px as f32 / self.density
    }

    pub fn height_dp(&self) -> f32 {
        self.height_px as f32 / self.density
    }

    /// Converts a surface-local logical coordinate (input events) to buffer pixels.
    pub(crate) fn to_px(self, logical: f64) -> f32 {
        (logical * self.scale_120 as f64 / SCALE_DENOM as f64) as f32
    }
}

/// The `DisplayMetrics.DENSITY_*` constants (AOSP android-15.0.0_r36), ascending.
const STANDARD_DPIS: [u32; 24] = [
    120, 140, 160, 180, 200, 213, 220, 240, 260, 280, 300, 320, 340, 360, 390, 400, 420, 440, 450,
    480, 520, 560, 600, 640,
];

/// The standard `densityDpi` nearest `raw` dpi; a tie goes to the higher one, and values
/// outside the table get its ends.
fn snap_dpi(raw: f64) -> u32 {
    let mut best = STANDARD_DPIS[0];
    for &dpi in &STANDARD_DPIS[1..] {
        if (dpi as f64 - raw).abs() <= (raw - best as f64).abs() {
            best = dpi;
        }
    }
    best
}

/// What the user (or the app's own settings) puts on top of the compositor's scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Scaling {
    /// The density factor ("Display size"): everything gets this much bigger.
    pub(crate) factor: f32,
    /// The render scale ("Render resolution"), 1.0..=2.0: this many times the pixels in the
    /// same window. 1.0 where the compositor can't scale buffers down (no `wp_viewporter`).
    pub(crate) render: f32,
}

impl Scaling {
    /// `DROIDUIN_DENSITY_FACTOR` and `DROIDUIN_RENDER_SCALE` (overrides; invalid values
    /// ignored, the render scale held to 1.0..=2.0), else the app's own values, else the
    /// `droiduin.density_factor` and `droiduin.render_scale` settings, else 1.0.
    pub(crate) fn of_user() -> Scaling {
        let env = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|f| f.is_finite() && *f > 0.0)
        };
        let (factor, render) = crate::live_settings::display_scaling().unwrap_or((1.0, 1.0));
        Scaling {
            factor: env("DROIDUIN_DENSITY_FACTOR").unwrap_or(factor),
            // 0.25..=2.0, not 1.0..=2.0: drawing below the window's resolution is the
            // cheapest speedup for an app the ARM translator makes CPU-bound (see
            // settings::window::render_scale).
            render: env("DROIDUIN_RENDER_SCALE")
                .unwrap_or(render)
                .clamp(0.25, 2.0),
        }
    }
}

/// The standard `densityDpi` of a window without and with the render scale: the one nearest
/// `160 × scale × factor`, and the one nearest `render` times that. `density` is the latter
/// times AOSP's `DENSITY_DEFAULT_SCALE` (`1 / 160` as a float), so it is bit for bit the
/// `DisplayMetrics.density` Java derives from that `densityDpi`.
fn dpis(host_scale_120: u32, factor: f32, render: f32) -> (u32, u32) {
    let raw = BASE_DPI as f64 * (host_scale_120 as f64 / SCALE_DENOM as f64) * factor as f64;
    let plain = snap_dpi(raw);
    (plain, snap_dpi(plain as f64 * render as f64))
}

/// `host_scale_120 × dpi / plain`, rounded to the nearest 120th.
fn ratio_120(host_scale_120: u32, plain: u32, dpi: u32) -> u32 {
    let (host, plain, dpi) = (host_scale_120 as u64, plain.max(1) as u64, dpi as u64);
    ((host * dpi * 2 + plain) / (plain * 2)) as u32
}

/// Buffer pixels per logical unit, in 120ths, at the compositor's scale `host_scale_120`:
/// that scale times the ratio of the window's density with the render scale to its density
/// without (see the module docs).
pub(crate) fn buffer_scale_120(host_scale_120: u32, Scaling { factor, render }: Scaling) -> u32 {
    let (plain, dpi) = dpis(host_scale_120, factor, render);
    ratio_120(host_scale_120, plain, dpi)
}

/// Buffer pixels for a logical length, rounded half away from zero as
/// `wp_fractional_scale_v1` requires.
pub(crate) fn logical_to_px(logical: u32, scale_120: u32) -> u32 {
    ((logical as u64 * scale_120 as u64 + SCALE_DENOM as u64 / 2) / SCALE_DENOM as u64) as u32
}

/// Logical length that covers `px` buffer pixels at `scale_120` (rounded up, at least 1): a
/// window sized from measured content in px.
pub(crate) fn px_to_logical(px: u32, scale_120: u32) -> u32 {
    ((px as u64 * SCALE_DENOM as u64).div_ceil(scale_120.max(1) as u64) as u32).max(1)
}

/// Scale to assume until the compositor names the surface's own, which it does only once a
/// buffer is mapped (`wl_surface.enter`, `preferred_buffer_scale`, fractional
/// `preferred_scale`): the largest output scale. On one output, or several at the same scale,
/// the first frame then already has its final density, so the framework never inflates at the
/// wrong one.
pub(crate) fn initial_scale_120(output_scales: impl IntoIterator<Item = i32>) -> u32 {
    output_scales.into_iter().max().unwrap_or(1).max(1) as u32 * SCALE_DENOM
}

/// Logical surface length for a dp length at a user density factor.
pub(crate) fn dp_to_logical(dp: u32, factor: f32) -> u32 {
    ((dp as f32 * factor).round() as u32).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A user factor alone, as before render scales.
    fn plain(factor: f32) -> Scaling {
        Scaling {
            factor,
            render: 1.0,
        }
    }

    #[test]
    fn unscaled_dp_equals_px() {
        let s = WindowSize::new(400, 300, 120, plain(1.0));
        assert_eq!((s.width_px, s.height_px), (400, 300));
        assert_eq!(s.density, 1.0);
        assert_eq!(s.dpi(), 160.0);
        assert_eq!(s.width_dp(), 400.0);
    }

    #[test]
    fn fractional_scale_rounds_half_up() {
        // 1.25 × 401 = 501.25 -> 501; 1.5 × 401 = 601.5 -> 602.
        assert_eq!(logical_to_px(401, 150), 501);
        assert_eq!(logical_to_px(401, 180), 602);
        let s = WindowSize::new(800, 600, 180, plain(1.0));
        assert_eq!((s.width_px, s.height_px), (1200, 900));
        assert_eq!(s.density, 1.5);
        assert_eq!(s.dpi(), 240.0);
        assert_eq!(s.to_px(10.0), 15.0);
    }

    #[test]
    fn dpi_snaps_to_the_nearest_standard_density() {
        assert_eq!(snap_dpi(160.0), 160);
        assert_eq!(snap_dpi(320.0), 320);
        assert_eq!(snap_dpi(208.0), 213);
        assert_eq!(snap_dpi(228.8), 220);
        assert_eq!(snap_dpi(229.0), 220);
        assert_eq!(snap_dpi(192.0), 200);
        // Ties go up.
        assert_eq!(snap_dpi(130.0), 140);
        assert_eq!(snap_dpi(150.0), 160);
        assert_eq!(snap_dpi(216.5), 220);
        assert_eq!(snap_dpi(206.5), 213);
        // Outside the table: its ends.
        assert_eq!(snap_dpi(80.0), 120);
        assert_eq!(snap_dpi(900.0), 640);
    }

    #[test]
    fn density_is_snapped_dpi_over_160() {
        // Scale × factor 1.0 / 1.25 / 1.5 / 2.0 × 1.3: 208, 260, 312, 416 dpi.
        for (scale_120, dpi) in [(120, 213), (150, 260), (180, 320), (240, 420)] {
            let s = WindowSize::new(400, 300, scale_120, plain(1.3));
            assert_eq!(s.dpi(), dpi as f32, "scale {scale_120}/120");
            assert_eq!(
                s.density.to_bits(),
                (dpi as f32 * (1.0f32 / 160.0)).to_bits()
            );
        }
        // Scale 4/3 (160/120): 213.33 dpi, the TV bucket.
        assert_eq!(WindowSize::new(360, 640, 160, plain(1.0)).dpi(), 213.0);
    }

    #[test]
    fn a_standard_dpi_as_factor_gives_exactly_that_dpi() {
        // The fidelity harness asks for a dpi with factor dpi / 160 at scale 1.
        for dpi in STANDARD_DPIS {
            let s = WindowSize::new(400, 300, 120, plain(dpi as f32 / 160.0));
            assert_eq!(s.dpi(), dpi as f32);
            assert_eq!(s.density, dpi as f32 * (1.0 / 160.0));
        }
    }

    #[test]
    fn px_to_logical_covers_the_content() {
        assert_eq!(px_to_logical(300, 120), 300);
        assert_eq!(px_to_logical(301, 240), 151);
        assert!(logical_to_px(px_to_logical(301, 180), 180) >= 301);
        assert_eq!(px_to_logical(0, 120), 1);
    }

    #[test]
    fn initial_scale_is_largest_output_scale() {
        assert_eq!(initial_scale_120([]), 120);
        assert_eq!(initial_scale_120([2]), 240);
        assert_eq!(initial_scale_120([1, 3, 2]), 360);
        assert_eq!(initial_scale_120([0]), 120);
    }

    #[test]
    fn user_factor_scales_density_and_logical_size() {
        // factor 2 at scale 1.5: one dp is 2 logical units, 3 px.
        assert_eq!(dp_to_logical(360, 2.0), 720);
        let s = WindowSize::new(720, 1280, 180, plain(2.0));
        assert_eq!(s.density, 3.0);
        assert_eq!(s.width_px, 1080);
        assert_eq!(s.width_dp(), 360.0);
        assert_eq!(dp_to_logical(0, 1.0), 1);
    }

    #[test]
    fn render_scale_multiplies_pixels_and_density_and_keeps_dp() {
        let at = |host, factor, render| WindowSize::new(450, 800, host, Scaling { factor, render });
        // Scale 1: 160 dpi, then 240 and 320.
        let one = at(120, 1.0, 1.0);
        for (render, dpi, px) in [(1.5, 240.0, (675, 1200)), (2.0, 320.0, (900, 1600))] {
            let s = at(120, 1.0, render);
            assert_eq!(s.dpi(), dpi);
            assert_eq!((s.width_px, s.height_px), px);
            assert_eq!((s.width_logical, s.height_logical), (450, 800));
            assert_eq!(s.host_scale_120, 120);
            assert_eq!(
                (s.width_dp(), s.height_dp()),
                (one.width_dp(), one.height_dp())
            );
            assert_eq!(s.density.to_bits(), (dpi * (1.0f32 / 160.0)).to_bits());
        }
        // Input maps logical units to the larger buffer.
        assert_eq!(at(120, 1.0, 2.0).to_px(10.0), 20.0);
        assert_eq!(at(180, 1.0, 1.5).to_px(10.0), 22.5);
        // Fractional compositor scales with whole bucket ratios: 1.25 (200 dpi), 1.5, 1.75.
        // (A 480-wide window: whole px at each, so no px rounding in the dp.)
        let at = |host, render| {
            WindowSize::new(
                480,
                800,
                host,
                Scaling {
                    factor: 1.0,
                    render,
                },
            )
        };
        for (host, plain_dpi) in [(150, 200.0), (180, 240.0), (210, 280.0), (240, 320.0)] {
            let base = at(host, 1.0);
            assert_eq!(base.dpi(), plain_dpi);
            for render in [1.5, 2.0] {
                let s = at(host, render);
                assert_eq!(s.dpi(), plain_dpi * render, "{host}/120 x {render}");
                assert_eq!(s.scale_120 as f32, host as f32 * render);
                assert_eq!(s.width_dp(), base.width_dp());
            }
        }
    }

    #[test]
    fn render_scale_one_changes_nothing() {
        for host in [120, 135, 150, 160, 180, 210, 240, 300, 360] {
            for factor in [0.5, 0.85, 1.0, 1.3, 2.0] {
                let s = WindowSize::new(401, 733, host, plain(factor));
                assert_eq!(s.scale_120, host);
                assert_eq!(buffer_scale_120(host, plain(factor)), host);
                assert_eq!(
                    (s.width_px, s.height_px),
                    (logical_to_px(401, host), logical_to_px(733, host))
                );
                let raw = 160.0 * host as f64 / 120.0 * factor as f64;
                assert_eq!(s.dpi(), snap_dpi(raw) as f32);
            }
        }
    }

    #[test]
    fn render_scale_follows_the_buckets_so_dp_stay() {
        // Factor 1.3 at scale 1: 213 dpi; twice that is 426, the 420 bucket. The buffer is
        // 420/213 of the window, not 2: the dp size is the plain one, within the 120ths.
        let base = WindowSize::new(450, 800, 120, plain(1.3));
        let s = WindowSize::new(
            450,
            800,
            120,
            Scaling {
                factor: 1.3,
                render: 2.0,
            },
        );
        assert_eq!((base.dpi(), s.dpi()), (213.0, 420.0));
        assert_eq!(s.scale_120, 237);
        assert!((s.width_dp() / base.width_dp() - 1.0).abs() < 0.005);
        // Never further off than half a 120th of the buffer scale, at any setting.
        for host in 120..=480 {
            for factor in [0.5, 0.75, 1.0, 1.15, 1.3, 1.6, 2.0] {
                for render in [1.25, 1.5, 2.0] {
                    let base = WindowSize::new(1000, 1000, host, plain(factor));
                    let s = WindowSize::new(1000, 1000, host, Scaling { factor, render });
                    let off = (s.width_dp() / base.width_dp() - 1.0).abs();
                    assert!(off < 0.0048, "{host}/120 x{factor} r{render}: {off}");
                    assert!(s.scale_120 >= host && s.dpi() <= 640.0);
                }
            }
        }
        // The table ends at 640 dpi: scale 2.5 (400 dpi) gets 1.6 times its pixels.
        let s = WindowSize::new(
            100,
            100,
            300,
            Scaling {
                factor: 1.0,
                render: 2.0,
            },
        );
        assert_eq!((s.dpi(), s.scale_120, s.width_px), (640.0, 480, 400));
    }
}
