//! Drawing Droiduin's window chrome with Skia: the caption bar with its shadow and the size
//! menu, as vector shapes and shaped text at the surface's scale, so they stay crisp at any
//! scale. The render thread rasterizes a [`Look`] once per change, into images of the parts
//! of the surface outside the content ([`rasterize`]), and blits them over each frame
//! (`render`); the main thread only measures text here, for hit-testing the
//! same layout ([`text_width`]).
//!
//! Text goes through SkParagraph (font fallback, ellipsis), whose setup is slow the first
//! time (fontconfig, ICU, font matching: ~35 ms): one shared font collection serves both
//! threads, and `caption::prewarm` sets it up on a thread of its own while the VM starts.
//!
//! The visual language is the Hub's (gpui-component's default theme): the neutral palette,
//! the system UI font (fontconfig's `sans-serif`) at 14 px, 6-8 px radii, hover and pressed
//! states as a translucent overlay of the text color, and the danger red for Close.

use std::sync::Mutex;

use skia_safe::{
    Canvas, Color, FontStyle, Image, Paint, PaintCap, PaintJoin, PaintStyle, PathBuilder,
    PictureRecorder, RRect, Rect,
    font_style::{Slant, Weight, Width},
    surfaces,
    textlayout::{
        FontCollection, Paragraph, ParagraphBuilder, ParagraphStyle, TextAlign, TextStyle,
    },
};

use super::{BarLayout, Part, menu};

/// Chrome colors (ARGB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::display) struct Theme {
    pub dark: bool,
    /// The bar's background, and whether it is the app's own color.
    pub bar: u32,
    pub app_color: bool,
    /// Text and icons, and their dimmed variant (unfocused window, secondary text).
    pub fg: u32,
    pub muted: u32,
    /// Hairlines: the divider under a neutral bar, menu borders.
    pub line: u32,
    /// Menus.
    pub popover: u32,
    pub popover_fg: u32,
    pub popover_muted: u32,
    /// A hovered menu item.
    pub accent: u32,
}

/// gpui-component's danger red (red-500), Close's hover.
pub(super) const DANGER: u32 = 0xff_ef_44_44;

impl Theme {
    /// The chrome for night mode `dark`, the bar in the app's `color` (opaque ARGB) when it
    /// has one.
    pub(in crate::display) fn new(dark: bool, color: Option<u32>) -> Theme {
        // The Hub's title bar, popover and neutral colors.
        let (bar, fg, muted, line, popover, accent) = if dark {
            (
                0xff_17_17_17,
                0xff_fa_fa_fa,
                0xff_a3_a3_a3,
                0xff_26_26_26,
                0xff_17_17_17,
                0xff_26_26_26,
            )
        } else {
            (
                0xff_f8_f8_f8,
                0xff_0a_0a_0a,
                0xff_73_73_73,
                0xff_e5_e5_e5,
                0xff_ff_ff_ff,
                0xff_f5_f5_f5,
            )
        };
        let neutral = Theme {
            dark,
            bar,
            app_color: false,
            fg,
            muted,
            line,
            popover,
            popover_fg: fg,
            popover_muted: muted,
            accent,
        };
        match color {
            Some(c) if c >> 24 == 0xff => {
                // Text that reads on the app's color: near-white on dark, near-black on light.
                let light_text = luminance(c) < 0.5;
                let (fg, muted) = if light_text {
                    (0xff_ff_ff_ff, 0xb3_ff_ff_ff)
                } else {
                    (0xff_0a_0a_0a, 0xa6_0a_0a_0a)
                };
                Theme {
                    bar: c,
                    app_color: true,
                    fg,
                    muted,
                    ..neutral
                }
            }
            _ => neutral,
        }
    }
}

/// Relative luminance (WCAG) of an ARGB color, 0..1.
pub(super) fn luminance(argb: u32) -> f32 {
    let channel = |shift: u32| {
        let c = ((argb >> shift) & 0xff) as f32 / 255.0;
        if c <= 0.039_28 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

/// What to draw for one window, in logical units of its surface.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::display) enum Look {
    Caption(CaptionLook),
    Menu(MenuLook),
}

/// A toplevel's caption bar (and, floating, its shadow).
#[derive(Debug, Clone, PartialEq)]
pub(in crate::display) struct CaptionLook {
    /// The window geometry in the surface: x, y, width, height.
    pub geometry: [f32; 4],
    pub bar: f32,
    /// Floating: rounded top corners and a shadow around the geometry.
    pub floating: bool,
    pub theme: Theme,
    /// The window has focus: full-strength title and icons.
    pub active: bool,
    pub title: String,
    pub layout: BarLayout,
    /// The app's presented-frame rate (`"58 fps"`), once measured.
    pub stats: Option<String>,
    pub size_label: String,
    pub hover: Option<Part>,
    pub pressed: Option<Part>,
    pub maximized: bool,
}

/// The size menu, its content at `content` (x, y, width, height) in a surface with room for
/// its shadow around it.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::display) struct MenuLook {
    pub content: [f32; 4],
    pub rows: Vec<menu::Row>,
    pub hover: Option<usize>,
    pub theme: Theme,
}

/// Caption text sizes, px (the Hub's `text_sm`).
const TITLE_SIZE: f32 = 14.0;
const LABEL_SIZE: f32 = 13.0;
/// Top corner radius of a floating window.
pub(in crate::display) const RADIUS: f32 = 10.0;
/// Menu corner radius and item radius.
const MENU_RADIUS: f32 = 8.0;
const ITEM_RADIUS: f32 = 6.0;

/// The text shaping setup, shared by the main and render threads.
struct Fonts(FontCollection);

// SAFETY: the collection is only used under `FONTS`' lock, one thread at a time; Skia's
// reference counts are atomic, and the font manager behind it is thread-safe
// (`natives::graphics::text::fonts::mgr`).
unsafe impl Send for Fonts {}

static FONTS: Mutex<Option<Fonts>> = Mutex::new(None);

/// Sets up text shaping, so the first window's bar doesn't wait for it.
pub(super) fn warm_up() {
    paragraph("Droiduin", TITLE_SIZE, Weight::SEMI_BOLD, 0xff000000, 200.0);
}

/// One line of `text` in the system UI font, laid out `width` wide (ellipsized past it).
fn paragraph(text: &str, size: f32, weight: Weight, color: u32, width: f32) -> Paragraph {
    lines(text, size, weight, color, width, 1)
}

/// `text` in the system UI font, wrapped `width` wide to at most `max` lines (the last
/// ellipsized).
pub(in crate::display) fn lines(
    text: &str,
    size: f32,
    weight: Weight,
    color: u32,
    width: f32,
    max: usize,
) -> Paragraph {
    styled(&[(text, weight)], size, color, width, max, TextAlign::Left)
}

/// `runs` of text, each in its own weight, in the system UI font, wrapped `width` wide to at
/// most `max` lines (the last ellipsized), aligned by `align`.
pub(in crate::display) fn styled(
    runs: &[(&str, Weight)],
    size: f32,
    color: u32,
    width: f32,
    max: usize,
    align: TextAlign,
) -> Paragraph {
    let mut fonts = FONTS.lock().unwrap_or_else(|e| e.into_inner());
    let Fonts(fonts) = fonts.get_or_insert_with(|| {
        let mut c = FontCollection::new();
        c.set_default_font_manager(crate::natives::graphics::text::fonts::mgr().clone(), None);
        Fonts(c)
    });
    let style = |weight| {
        let mut ts = TextStyle::new();
        ts.set_font_size(size);
        ts.set_font_families(&["sans-serif"]);
        ts.set_font_style(FontStyle::new(weight, Width::NORMAL, Slant::Upright));
        ts.set_color(Color::new(color));
        ts
    };
    let mut ps = ParagraphStyle::new();
    ps.set_text_style(&style(Weight::NORMAL));
    ps.set_max_lines(max);
    ps.set_ellipsis("…");
    ps.set_text_align(align);
    let mut b = ParagraphBuilder::new(&ps, &*fonts);
    for (text, weight) in runs {
        b.push_style(&style(*weight));
        b.add_text(text);
        b.pop();
    }
    let mut p = b.build();
    p.layout(width);
    p
}

/// What the size menu's resize icon and its gap to the label take before the label, px.
pub(super) const SIZE_ICON: f32 = 18.0;

/// The width `text` takes in the caption's label style, px (logical).
pub(super) fn text_width(text: &str) -> f32 {
    paragraph(text, LABEL_SIZE, Weight::MEDIUM, 0xff000000, f32::MAX)
        .max_intrinsic_width()
        .ceil()
}

/// `look` rasterized for a surface `size_px` big at `scale` (buffer px per logical unit), as
/// images of the parts outside `area` (px `[x, y, w, h]`, the content and its letterbox), or
/// of the whole surface when `area` is empty: the chrome is never under the content. Each
/// frame then only blits these, which costs about as much as the pixels they cover.
pub(in crate::display) fn rasterize(
    look: &Look,
    scale: f32,
    size_px: (i32, i32),
    area: [i32; 4],
) -> Vec<((i32, i32), Image)> {
    let mut rec = PictureRecorder::new();
    let canvas = rec.begin_recording(Rect::from_iwh(size_px.0, size_px.1), false);
    let pen = Pen::new(scale);
    canvas.scale((scale, scale));
    match look {
        Look::Caption(c) => caption(canvas, c, &pen),
        Look::Menu(m) => menu_popup(canvas, m, &pen),
    }
    let Some(picture) = rec.finish_recording_as_picture(None) else {
        return Vec::new();
    };
    chrome_regions(size_px, area)
        .into_iter()
        .filter_map(|[x, y, w, h]| {
            let mut surface = surfaces::raster_n32_premul((w, h))?;
            let c = surface.canvas();
            c.clear(Color::TRANSPARENT);
            c.translate((-x as f32, -y as f32));
            c.draw_picture(&picture, None, None);
            Some(((x, y), surface.image_snapshot()))
        })
        .collect()
}

/// The non-empty parts of a `size` surface outside `area`: above, below, left and right of
/// it; the whole surface when `area` is empty.
fn chrome_regions((w, h): (i32, i32), area: [i32; 4]) -> Vec<[i32; 4]> {
    let [ax, ay, aw, ah] = area;
    if aw <= 0 || ah <= 0 {
        return vec![[0, 0, w, h]];
    }
    let below = ay + ah;
    [
        [0, 0, w, ay],
        [0, below, w, h - below],
        [0, ay, ax, ah],
        [ax + aw, ay, w - ax - aw, ah],
    ]
    .into_iter()
    .filter(|r| r[2] > 0 && r[3] > 0)
    .collect()
}

/// Stroke width and pixel snapping for crisp icons at one scale.
struct Pen {
    scale: f32,
    /// Stroke width, logical: 1.5 px at 1x, a whole number of buffer px.
    width: f32,
}

impl Pen {
    fn new(scale: f32) -> Pen {
        let px = (1.5 * scale).round().max(1.0);
        Pen {
            scale,
            width: px / scale,
        }
    }

    /// `v` (logical) moved to where a stroke of this width covers whole buffer pixels.
    fn snap(&self, v: f32) -> f32 {
        let px = (self.width * self.scale).round() as i32;
        let base = (v * self.scale).round();
        let at = if px % 2 == 1 { base + 0.5 } else { base };
        at / self.scale
    }

    /// One buffer px, logical.
    fn hairline(&self) -> f32 {
        1.0 / self.scale
    }

    fn stroke(&self, color: u32) -> Paint {
        let mut p = Paint::default();
        p.set_anti_alias(true);
        p.set_style(PaintStyle::Stroke);
        p.set_stroke_width(self.width);
        p.set_stroke_cap(PaintCap::Round);
        p.set_stroke_join(PaintJoin::Round);
        p.set_color(Color::new(color));
        p
    }
}

pub(in crate::display) fn fill(color: u32) -> Paint {
    let mut p = Paint::default();
    p.set_anti_alias(true);
    p.set_color(Color::new(color));
    p
}

/// `argb` at `alpha` (0..255) times its own alpha.
pub(in crate::display) fn with_alpha(argb: u32, alpha: u32) -> u32 {
    let a = ((argb >> 24) * alpha / 255).min(255);
    (a << 24) | (argb & 0x00ff_ffff)
}

/// A rect with only the top corners rounded.
fn top_rounded(r: Rect, radius: f32) -> RRect {
    let c = skia_safe::Vector::new(radius, radius);
    let z = skia_safe::Vector::new(0.0, 0.0);
    RRect::new_rect_radii(r, &[c, c, z, z])
}

fn caption(canvas: &Canvas, c: &CaptionLook, pen: &Pen) {
    let [gx, gy, gw, gh] = c.geometry;
    let t = c.theme;
    let geometry = Rect::from_xywh(gx, gy, gw, gh);
    let radius = if c.floating { RADIUS } else { 0.0 };
    if c.floating {
        shadow(canvas, top_rounded(geometry, radius), t.dark, pen);
    }
    if c.bar <= 0.0 {
        return;
    }
    let bar = Rect::from_xywh(gx, gy, gw, c.bar);
    canvas.draw_rrect(top_rounded(bar, radius), &fill(t.bar));
    if !t.app_color {
        let h = pen.hairline();
        canvas.draw_rect(Rect::from_xywh(gx, gy + c.bar - h, gw, h), &fill(t.line));
    }
    canvas.save();
    canvas.translate((gx, gy));
    let fg = if c.active { t.fg } else { t.muted };
    let l = &c.layout;
    let state = |part: Part| {
        if c.pressed == Some(part) {
            Some(0x29)
        } else if c.hover == Some(part) && c.pressed.is_none() {
            Some(0x17)
        } else {
            None
        }
    };
    // Back.
    button_bg(canvas, l.back, c.bar, state(Part::Back), t.fg);
    back_arrow(canvas, center(l.back, c.bar), fg, pen);
    // Title.
    let title_w = l.title.1 - l.title.0;
    if title_w > 8.0 {
        let p = paragraph(&c.title, TITLE_SIZE, Weight::SEMI_BOLD, fg, title_w);
        p.paint(canvas, (l.title.0, ((c.bar - p.height()) / 2.0).round()));
    }
    // The frame rate, right of the title (left of the size menu).
    if let Some(stats) = c.stats.as_deref() {
        let (bx0, bx1) = l.badge;
        if bx1 - bx0 > 8.0 {
            let color = if c.active { t.fg } else { t.muted };
            let p = styled(
                &[(stats, Weight::MEDIUM)],
                LABEL_SIZE,
                color,
                bx1 - bx0,
                1,
                TextAlign::Right,
            );
            p.paint(canvas, (bx0, ((c.bar - p.height()) / 2.0).round()));
        }
    }
    // Size menu: a pill with a resize icon, the current mode and a chevron; only the icon
    // when the label doesn't fit (no pill on a fixed-size window).
    let (sx0, sx1) = l.size;
    if sx1 > sx0 {
        let pill = Rect::from_xywh(sx0, (c.bar - 28.0) / 2.0, sx1 - sx0, 28.0);
        let pill_alpha = state(Part::Size).unwrap_or(if t.app_color { 0x14 } else { 0x0d });
        canvas.draw_round_rect(pill, 8.0, 8.0, &fill(with_alpha(t.fg, pill_alpha)));
        if l.label_w > 0.0 {
            resize(canvas, (sx0 + 16.0, c.bar / 2.0), fg, pen);
            let p = paragraph(
                &c.size_label,
                LABEL_SIZE,
                Weight::MEDIUM,
                fg,
                l.label_w - SIZE_ICON + 2.0,
            );
            let x = sx0 + 10.0 + SIZE_ICON;
            p.paint(canvas, (x, ((c.bar - p.height()) / 2.0).round()));
            chevron(canvas, (sx1 - 14.0, c.bar / 2.0), fg, pen);
        } else {
            resize(canvas, (pill.center_x(), c.bar / 2.0), fg, pen);
        }
    }
    // Window buttons.
    if let Some(r) = l.min {
        button_bg(canvas, r, c.bar, state(Part::Minimize), t.fg);
        let (cx, cy) = center(r, c.bar);
        let y = pen.snap(cy + 0.5);
        let mut path = PathBuilder::new();
        path.move_to((cx - 5.0, y)).line_to((cx + 5.0, y));
        canvas.draw_path(&path.detach(), &pen.stroke(fg));
    }
    if let Some(r) = l.max {
        button_bg(canvas, r, c.bar, state(Part::Maximize), t.fg);
        let (cx, cy) = center(r, c.bar);
        if c.maximized {
            // Restore: a square with another behind it.
            let front = snapped_square(pen, cx - 1.5, cy + 1.5, 7.0);
            canvas.draw_round_rect(front, 1.5, 1.5, &pen.stroke(fg));
            let mut path = PathBuilder::new();
            let (l, t, r) = (front.left + 3.0, front.top - 3.0, front.right + 3.0);
            path.move_to((l, front.top))
                .line_to((l, t))
                .line_to((r, t))
                .line_to((r, front.bottom - 3.0))
                .line_to((front.right, front.bottom - 3.0));
            canvas.draw_path(&path.detach(), &pen.stroke(fg));
        } else {
            let sq = snapped_square(pen, cx, cy, 10.0);
            canvas.draw_round_rect(sq, 1.5, 1.5, &pen.stroke(fg));
        }
    }
    let close_state = state(Part::Close);
    if close_state.is_some() {
        let (x0, x1) = l.close;
        let r = Rect::from_xywh(x0 + 2.0, (c.bar - 32.0) / 2.0, x1 - x0 - 4.0, 32.0);
        let color = if c.pressed == Some(Part::Close) {
            0xff_dc_26_26
        } else {
            DANGER
        };
        canvas.draw_round_rect(r, 8.0, 8.0, &fill(color));
    }
    let (cx, cy) = center(l.close, c.bar);
    let x_color = if close_state.is_some() {
        0xff_ff_ff_ff
    } else {
        fg
    };
    let mut path = PathBuilder::new();
    path.move_to((cx - 5.0, cy - 5.0))
        .line_to((cx + 5.0, cy + 5.0))
        .move_to((cx + 5.0, cy - 5.0))
        .line_to((cx - 5.0, cy + 5.0));
    canvas.draw_path(&path.detach(), &pen.stroke(x_color));
    canvas.restore();
}

/// A `side` square centered on (`cx`, `cy`), its edges on whole pixels for the pen.
fn snapped_square(pen: &Pen, cx: f32, cy: f32, side: f32) -> Rect {
    let l = pen.snap(cx - side / 2.0);
    let t = pen.snap(cy - side / 2.0);
    Rect::from_ltrb(l, t, l + side, t + side)
}

/// The center of a button slot (x range) in a bar `bar` tall.
fn center((x0, x1): (f32, f32), bar: f32) -> (f32, f32) {
    ((x0 + x1) / 2.0, bar / 2.0)
}

/// A button's hover or pressed background: a 32 px rounded square of the text color at
/// `alpha`.
fn button_bg(canvas: &Canvas, (x0, x1): (f32, f32), bar: f32, alpha: Option<u32>, fg: u32) {
    if let Some(a) = alpha {
        let r = Rect::from_xywh(x0 + 2.0, (bar - 32.0) / 2.0, x1 - x0 - 4.0, 32.0);
        canvas.draw_round_rect(r, 8.0, 8.0, &fill(with_alpha(fg, a)));
    }
}

/// Material's arrow_back, 14 px wide.
fn back_arrow(canvas: &Canvas, (cx, cy): (f32, f32), color: u32, pen: &Pen) {
    let y = pen.snap(cy);
    let mut path = PathBuilder::new();
    path.move_to((cx + 7.0, y))
        .line_to((cx - 7.0, y))
        .move_to((cx - 1.0, y - 6.0))
        .line_to((cx - 7.0, y))
        .line_to((cx - 1.0, y + 6.0));
    canvas.draw_path(&path.detach(), &pen.stroke(color));
}

/// Material's open_in_full: a diagonal arrow pointing both ways, 12 px square, centered.
fn resize(canvas: &Canvas, (cx, cy): (f32, f32), color: u32, pen: &Pen) {
    let (l, t) = (pen.snap(cx - 5.0), pen.snap(cy - 5.0));
    let (r, b) = (l + 10.0, t + 10.0);
    let mut path = PathBuilder::new();
    path.move_to((l, b))
        .line_to((r, t))
        .move_to((r - 4.0, t))
        .line_to((r, t))
        .line_to((r, t + 4.0))
        .move_to((l, b - 4.0))
        .line_to((l, b))
        .line_to((l + 4.0, b));
    canvas.draw_path(&path.detach(), &pen.stroke(color));
}

/// A downward chevron, 8 px wide, centered.
fn chevron(canvas: &Canvas, (cx, cy): (f32, f32), color: u32, pen: &Pen) {
    let mut path = PathBuilder::new();
    path.move_to((cx - 4.0, cy - 2.0))
        .line_to((cx, cy + 2.0))
        .line_to((cx + 4.0, cy - 2.0));
    canvas.draw_path(&path.detach(), &pen.stroke(color));
}

/// A check mark in a 16 px box at (`x`, `cy`).
fn check(canvas: &Canvas, (x, cy): (f32, f32), color: u32, pen: &Pen) {
    let mut path = PathBuilder::new();
    path.move_to((x + 3.0, cy))
        .line_to((x + 6.5, cy + 3.5))
        .line_to((x + 13.0, cy - 3.5));
    canvas.draw_path(&path.detach(), &pen.stroke(color));
}

/// A soft drop shadow and a hairline outline around `shape` (a rect whose top corners may be
/// rounded), lit from above: it reaches further below than above. The shadow is a nine-patch
/// of gradients (edges linear, corners radial) that only touches the pixels around the shape.
fn shadow(canvas: &Canvas, shape: RRect, dark: bool, pen: &Pen) {
    let alpha = if dark { 0x80 } else { 0x30 };
    let radius = shape.radii(skia_safe::rrect::Corner::UpperLeft).x;
    soft_edge(
        canvas,
        *shape.rect(),
        radius,
        [14.0, 10.0, 14.0, 20.0],
        alpha,
    );
    // The outline, one buffer px outside the shape: light on dark desktops, dark on light.
    let h = pen.hairline();
    let mut outline = Paint::default();
    outline.set_anti_alias(true);
    outline.set_style(PaintStyle::Stroke);
    outline.set_stroke_width(h);
    outline.set_color(Color::new(if dark { 0x24_ff_ff_ff } else { 0x1f_00_00_00 }));
    let mut ring = shape;
    ring.outset((h / 2.0, h / 2.0));
    canvas.draw_rrect(ring, &outline);
}

/// A shadow around `r` (top corners rounded by `radius`) reaching `spread` (left, top,
/// right, bottom) from it, `alpha` (0..255) at its edge and fading out like a gaussian.
fn soft_edge(canvas: &Canvas, r: Rect, radius: f32, spread: [f32; 4], alpha: u32) {
    use skia_safe::{
        Color4f, Matrix, Point, TileMode,
        gradient::{Colors, Gradient, Interpolation, shaders},
    };
    // Gaussian-like falloff from the edge (0) to the end of the spread (1).
    const STOPS: [(f32, f32); 5] = [
        (0.0, 1.0),
        (0.2, 0.62),
        (0.45, 0.28),
        (0.7, 0.08),
        (1.0, 0.0),
    ];
    let colors = STOPS.map(|(_, a)| Color4f::new(0.0, 0.0, 0.0, alpha as f32 / 255.0 * a));
    let fill = |shader, area: Rect| {
        let mut p = Paint::default();
        p.set_shader(shader);
        // Inside the shape (a top corner's rounding), the bar is drawn over it.
        canvas.draw_rect(area, &p);
    };
    let linear = |from: Point, to: Point, area: Rect| {
        let positions = STOPS.map(|s| s.0);
        let g = Gradient::new(
            Colors::new(&colors, Some(&positions[..]), TileMode::Clamp, None),
            Interpolation::default(),
        );
        fill(shaders::linear_gradient((from, to), &g, None), area);
    };
    // A corner: an ellipse around `center`, from `inner` out by `sx` across and `sy` down.
    let corner = |center: Point, inner: f32, (sx, sy): (f32, f32), area: Rect| {
        let (ox, oy) = (inner + sx, inner + sy);
        let positions = STOPS.map(|s| (inner + s.0 * sx.max(sy)) / ox.max(oy));
        let g = Gradient::new(
            Colors::new(&colors, Some(&positions[..]), TileMode::Clamp, None),
            Interpolation::default(),
        );
        let mut m = Matrix::scale((ox, oy));
        m.post_translate(center);
        fill(
            shaders::radial_gradient(((0.0, 0.0), 1.0), &g, Some(&m)),
            area,
        );
    };
    let (l, t, rr, b) = (r.left, r.top, r.right, r.bottom);
    let [sl, st, sr, sb] = spread;
    let rad = radius;
    // Edges.
    linear(
        (l, t).into(),
        (l, t - st).into(),
        Rect::from_ltrb(l + rad, t - st, rr - rad, t),
    );
    linear(
        (l, b).into(),
        (l, b + sb).into(),
        Rect::from_ltrb(l, b, rr, b + sb),
    );
    linear(
        (l, t).into(),
        (l - sl, t).into(),
        Rect::from_ltrb(l - sl, t + rad, l, b),
    );
    linear(
        (rr, t).into(),
        (rr + sr, t).into(),
        Rect::from_ltrb(rr, t + rad, rr + sr, b),
    );
    // Corners: the top ones around their rounding, the bottom ones square.
    let top_left = Rect::from_ltrb(l - sl, t - st, l + rad, t + rad);
    corner((l + rad, t + rad).into(), rad, (sl, st), top_left);
    let top_right = Rect::from_ltrb(rr - rad, t - st, rr + sr, t + rad);
    corner((rr - rad, t + rad).into(), rad, (sr, st), top_right);
    corner(
        (l, b).into(),
        0.0,
        (sl, sb),
        Rect::from_ltrb(l - sl, b, l, b + sb),
    );
    corner(
        (rr, b).into(),
        0.0,
        (sr, sb),
        Rect::from_ltrb(rr, b, rr + sr, b + sb),
    );
}

fn menu_popup(canvas: &Canvas, m: &MenuLook, pen: &Pen) {
    let [x, y, w, h] = m.content;
    let t = m.theme;
    let shape = RRect::new_rect_xy(Rect::from_xywh(x, y, w, h), MENU_RADIUS, MENU_RADIUS);
    shadow(canvas, shape, t.dark, pen);
    canvas.draw_rrect(shape, &fill(t.popover));
    let mut border = Paint::default();
    border.set_anti_alias(true);
    border.set_style(PaintStyle::Stroke);
    border.set_stroke_width(pen.hairline());
    border.set_color(Color::new(t.line));
    let mut inner = shape;
    inner.inset((pen.hairline() / 2.0, pen.hairline() / 2.0));
    canvas.draw_rrect(inner, &border);
    canvas.save();
    canvas.translate((x, y));
    for (i, row) in m.rows.iter().enumerate() {
        let (top, height) = (row.top, row.height);
        match &row.item {
            menu::Item::Separator => {
                let hy = top + height / 2.0;
                canvas.draw_rect(Rect::from_xywh(0.0, hy, w, pen.hairline()), &fill(t.line));
            }
            menu::Item::Heading(text) => {
                let p = paragraph(text, 12.0, Weight::SEMI_BOLD, t.popover_muted, w - 24.0);
                p.paint(canvas, (12.0, top + (height - p.height()) / 2.0 + 2.0));
            }
            menu::Item::Action {
                label,
                detail,
                checked,
                enabled,
                ..
            } => {
                let area = Rect::from_xywh(menu::PAD, top, w - 2.0 * menu::PAD, height);
                if m.hover == Some(i) && *enabled {
                    canvas.draw_round_rect(area, ITEM_RADIUS, ITEM_RADIUS, &fill(t.accent));
                }
                let color = if *enabled {
                    t.popover_fg
                } else {
                    t.popover_muted
                };
                if *checked {
                    check(canvas, (menu::PAD + 6.0, top + height / 2.0), color, pen);
                }
                let text_x = menu::PAD + 30.0;
                let detail_w = if detail.is_empty() {
                    0.0
                } else {
                    text_width(detail) + 12.0
                };
                let p = paragraph(
                    label,
                    TITLE_SIZE,
                    Weight::NORMAL,
                    color,
                    w - text_x - menu::PAD - 10.0 - detail_w,
                );
                p.paint(
                    canvas,
                    (text_x, top + ((height - p.height()) / 2.0).round()),
                );
                if !detail.is_empty() {
                    let d = paragraph(
                        detail,
                        LABEL_SIZE,
                        Weight::NORMAL,
                        t.popover_muted,
                        f32::MAX,
                    );
                    let dw = d.max_intrinsic_width();
                    d.paint(
                        canvas,
                        (
                            w - menu::PAD - 10.0 - dw,
                            top + ((height - d.height()) / 2.0).round(),
                        ),
                    );
                }
            }
        }
    }
    canvas.restore();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_on_app_colors_keeps_contrast() {
        // A dark app color gets white text, a light one near-black.
        assert_eq!(Theme::new(false, Some(0xff_1a_23_7e)).fg, 0xff_ff_ff_ff);
        assert_eq!(Theme::new(true, Some(0xff_ff_eb_3b)).fg, 0xff_0a_0a_0a);
        // Translucent colors (an edge-to-edge status bar) fall back to the neutral bar.
        let t = Theme::new(false, Some(0x00_00_00_00));
        assert!(!t.app_color);
        assert_eq!(t.bar, 0xff_f8_f8_f8);
    }

    #[test]
    fn chrome_covers_only_what_is_outside_the_content() {
        // A floating window: shadow room around, the bar above the content.
        assert_eq!(
            chrome_regions((460, 980), [20, 56, 420, 900]),
            vec![
                [0, 0, 460, 56],
                [0, 956, 460, 24],
                [0, 56, 20, 900],
                [440, 56, 20, 900]
            ]
        );
        // Maximized: only the bar.
        assert_eq!(
            chrome_regions((420, 900), [0, 40, 420, 860]),
            vec![[0, 0, 420, 40]]
        );
        // The menu: all chrome.
        assert_eq!(chrome_regions((276, 380), [0; 4]), vec![[0, 0, 276, 380]]);
    }

    #[test]
    fn strokes_snap_to_whole_pixels() {
        let pen = Pen::new(1.0);
        assert_eq!(pen.width, 2.0);
        assert_eq!(pen.snap(10.3), 10.0);
        let pen = Pen::new(2.0);
        assert_eq!(pen.width, 1.5);
        // 3 px wide: centered on a pixel's middle.
        assert_eq!(pen.snap(10.0), 10.25);
    }
}
