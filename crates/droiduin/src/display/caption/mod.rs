//! Droiduin's own title bar on app toplevels (client-side decorations), in the spirit of
//! ChromeOS's caption for Android apps: `[←] Title …… [size ▾] [–] [□] [×]`.
//!
//! A toplevel asks for client-side decorations through `zxdg_decoration_manager_v1` when the
//! Hub's title bar setting is Droiduin's (the default) or Droiduin's always, else for the
//! desktop's. With Droiduin's it draws the bar while the compositor's configure says
//! client-side, which is also the answer on compositors without the protocol (GNOME); a
//! compositor that insists on server-side gets no bar. With Droiduin's always it draws the
//! bar even then (Hyprland answers server-side and draws none). The setting is read when a
//! window opens. `DROIDUIN_CAPTION` wins over the setting (tests, and a quick try without the
//! Hub): `always` draws the bar even where the compositor decorates, `off` never draws it
//! (wl-inject's default, so tests see the content at the origin).
//!
//! The bar is drawn into the window's own buffer by the render thread, above the content
//! (`paint`, `render`): the surface is the window geometry (the bar, then the content area,
//! letterboxed or not) and, while the window floats, room for a shadow around it. The app
//! only ever sees its content: its size, input positions, dialogs, popups and SurfaceViews
//! are all offset below the bar (`letterbox`).
//!
//! The bar handles its own input here, never reaching the app: Back (sent to the framework as
//! [`Event::Back`]), the title (drag moves the window, a double click maximizes, a right click
//! opens the compositor's window menu), the size menu (`menu`), and minimize, maximize and
//! close (xdg_toplevel requests; close is the compositor's close). Around a floating window,
//! the shadow's inner band resizes it with the matching cursor. Keyboard focus never goes to
//! the bar.
//!
//! A window of fixed size (a dialog that is its task's root, `crop`) gets a compact bar: no
//! size menu, no maximize button, no resize band, and a double click doesn't maximize it, as
//! a desktop dialog's title bar.
//!
//! Spec: xdg-shell (`move`, `resize`, `show_window_menu`, `set_minimized`, `set_maximized`,
//! `set_window_geometry`, `wm_capabilities`), xdg-decoration-unstable-v1.

pub(super) mod menu;
pub(in crate::display) mod paint;
pub(in crate::display) mod prompt;

use smithay_client_toolkit::{
    reexports::{
        csd_frame::{WindowManagerCapabilities, WindowState},
        protocols::xdg::shell::client::xdg_toplevel::ResizeEdge,
    },
    seat::pointer::{CursorIcon, PointerEvent, PointerEventKind},
    shell::{WaylandSurface, xdg::XdgSurface},
};
use wayland_client::Connection;

use super::{
    Display, Event, State, WindowId, metrics::logical_to_px, toplevel::Toplevel, window::Shell,
};
use paint::{CaptionLook, Look, Theme};

/// The bar's height, logical px.
pub(super) const BAR: u32 = 40;
/// Room for the shadow around a floating window's geometry: left, top, right, bottom.
const SHADOW: [u32; 4] = [20, 16, 20, 24];
/// How far outside a floating window the pointer resizes it, and how long a corner's zone is
/// along each edge.
const RESIZE: f64 = 10.0;
const CORNER: f64 = 22.0;
/// Slot widths: buttons are 36 wide, the bar keeps 4 px at each end.
const SLOT: f32 = 36.0;
const END: f32 = 4.0;
/// Two presses on the title this close (ms, px) are a double click.
const DOUBLE_CLICK_MS: u32 = 400;
const DOUBLE_CLICK_SLOP: f64 = 6.0;
/// A title press moves the window once dragged this far.
const DRAG_SLOP: f64 = 4.0;
const BTN_LEFT: u32 = 0x110;
/// Room for the frame rate, left of the size menu (px).
const BADGE_W: f32 = 66.0;
const BTN_RIGHT: u32 = 0x111;

/// A part of the bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::display) enum Part {
    Back,
    /// The title and the rest of the bar: drag, double click, window menu.
    Title,
    Size,
    Minimize,
    Maximize,
    Close,
}

/// Where the bar's parts are, x ranges from the window's left edge (logical).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::display) struct BarLayout {
    pub back: (f32, f32),
    pub title: (f32, f32),
    pub size: (f32, f32),
    /// The frame rate's text, right of the title and left of the size menu.
    pub badge: (f32, f32),
    /// The size menu's label width, its icon included (`paint::SIZE_ICON`); 0: only its icon
    /// fits.
    pub label_w: f32,
    pub min: Option<(f32, f32)>,
    pub max: Option<(f32, f32)>,
    pub close: (f32, f32),
}

impl BarLayout {
    /// The bar of a window `width` wide whose size menu label is `label_w` wide (no size
    /// menu unless `size`), with minimize and maximize buttons when the compositor supports
    /// them.
    pub(super) fn new(width: f32, label_w: f32, size: bool, min: bool, max: bool) -> BarLayout {
        let back = (END, END + SLOT);
        let close = (width - END - SLOT, width - END);
        let mut right = close.0;
        let mut slot = |on: bool| {
            on.then(|| {
                right -= SLOT;
                (right, right + SLOT)
            })
        };
        let max = slot(max);
        let min = slot(min);
        let title_x = back.1 + 8.0;
        if !size {
            let badge = ((right - 8.0 - BADGE_W).max(title_x), right - 8.0);
            return BarLayout {
                back,
                title: (title_x, (badge.0 - 12.0).max(title_x)),
                size: (right, right),
                badge,
                label_w: 0.0,
                min,
                max,
                close,
            };
        }
        let with_label = |label_w: f32| {
            let pill = if label_w > 0.0 { label_w + 36.0 } else { 28.0 };
            (right - 8.0 - pill, right - 8.0)
        };
        let mut label_w = label_w;
        let mut size = with_label(label_w);
        if size.0 - 12.0 - title_x < 64.0 {
            label_w = 0.0;
            size = with_label(0.0);
        }
        let badge = ((size.0 - 12.0 - BADGE_W).max(title_x), size.0 - 12.0);
        BarLayout {
            back,
            title: (title_x, (badge.0 - 12.0).max(title_x)),
            size,
            badge,
            label_w,
            min,
            max,
            close,
        }
    }

    /// The part at `x` from the window's left edge.
    fn hit(&self, x: f32) -> Part {
        let within = |(a, b): (f32, f32)| x >= a && x < b;
        if within(self.back) {
            Part::Back
        } else if within(self.size) {
            Part::Size
        } else if self.min.is_some_and(within) {
            Part::Minimize
        } else if self.max.is_some_and(within) {
            Part::Maximize
        } else if within(self.close) {
            Part::Close
        } else {
            Part::Title
        }
    }
}

/// What the pointer is over on a window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Hit {
    /// The app's content.
    Content,
    /// Letterbox bars, or a shadow too far out to resize: nothing.
    Nothing,
    Part(Part),
    Edge(ResizeEdge),
}

/// A toplevel's title bar state (main thread).
pub(super) struct Decor {
    /// The compositor lets us decorate, or `forced`: the bar and shadow are drawn.
    pub drawn: bool,
    /// Drawn even where the compositor says it decorates (Droiduin's always).
    forced: bool,
    /// Neither maximized, fullscreen nor tiled: shadow, rounded corners, resize band.
    floating: bool,
    /// The window has a fixed size: a compact bar and no resize band.
    pub fixed: bool,
    fullscreen: bool,
    maximized: bool,
    activated: bool,
    caps: WindowManagerCapabilities,
    pub title: String,
    /// The app's bar color (opaque ARGB), if it has one.
    pub color: Option<u32>,
    /// What the size menu shows as the current mode, and its width.
    label: String,
    label_w: f32,
    hover: Option<Part>,
    pressed: Option<Part>,
    /// A title press not yet turned into a move: its position.
    drag: Option<(f64, f64)>,
    /// The last title press: time (ms) and position, for double clicks.
    last_press: Option<(u32, (f64, f64))>,
}

impl Decor {
    pub(super) fn new(title: &str, forced: bool) -> Decor {
        Decor {
            drawn: false,
            forced,
            floating: true,
            fixed: false,
            fullscreen: false,
            maximized: false,
            activated: false,
            caps: WindowManagerCapabilities::all(),
            title: title.to_owned(),
            color: None,
            label: String::new(),
            label_w: 0.0,
            hover: None,
            pressed: None,
            drag: None,
            last_press: None,
        }
    }

    /// The bar's height, logical (0 when none is drawn, or fullscreen).
    pub(super) fn bar(&self) -> u32 {
        if self.drawn && !self.fullscreen {
            BAR
        } else {
            0
        }
    }

    /// The shadow's room around the geometry: left, top, right, bottom.
    pub(super) fn insets(&self) -> [u32; 4] {
        if self.drawn && self.floating && !self.fullscreen {
            SHADOW
        } else {
            [0; 4]
        }
    }

    /// Takes a configure: `client_mode` is its decoration mode, then its state and capabilities.
    pub(super) fn configure(
        &mut self,
        client_mode: bool,
        state: WindowState,
        caps: WindowManagerCapabilities,
    ) {
        self.drawn = client_mode || self.forced;
        self.fullscreen = state.contains(WindowState::FULLSCREEN);
        self.maximized = state.contains(WindowState::MAXIMIZED);
        self.floating = !self.maximized && !state.intersects(WindowState::TILED);
        self.activated = state.contains(WindowState::ACTIVATED);
        self.caps = caps;
    }

    /// Shows `label` as the size menu's current mode.
    pub(super) fn set_label(&mut self, label: String) {
        if label != self.label {
            self.label_w = if label.is_empty() {
                0.0
            } else {
                paint::SIZE_ICON + paint::text_width(&label)
            };
            self.label = label;
        }
    }

    fn layout(&self, width: u32) -> BarLayout {
        BarLayout::new(
            width as f32,
            self.label_w,
            !self.fixed,
            self.caps.contains(WindowManagerCapabilities::MINIMIZE),
            !self.fixed && self.caps.contains(WindowManagerCapabilities::MAXIMIZE),
        )
    }

    /// What is at `pos` (surface-local, logical) on a window whose geometry is `g` (x, y,
    /// width, height).
    fn hit(&self, (x, y): (f64, f64), g: [u32; 4]) -> Hit {
        let [gx, gy, gw, gh] = g.map(f64::from);
        let inside_x = x >= gx && x < gx + gw;
        let inside_y = y >= gy && y < gy + gh;
        if inside_x && inside_y {
            return if y < gy + self.bar() as f64 {
                Hit::Part(self.layout(g[2]).hit((x - gx) as f32))
            } else {
                Hit::Content
            };
        }
        if self.insets() == [0; 4]
            || self.fixed
            || x < gx - RESIZE
            || x >= gx + gw + RESIZE
            || y < gy - RESIZE
            || y >= gy + gh + RESIZE
        {
            return Hit::Nothing;
        }
        let left = x < gx + CORNER;
        let right = x >= gx + gw - CORNER;
        let top = y < gy + CORNER;
        let bottom = y >= gy + gh - CORNER;
        let horizontal = !inside_x;
        let edge = match (top, bottom, left, right) {
            (true, _, true, _) if horizontal || y < gy => ResizeEdge::TopLeft,
            (true, _, _, true) if horizontal || y < gy => ResizeEdge::TopRight,
            (_, true, true, _) if horizontal || y >= gy + gh => ResizeEdge::BottomLeft,
            (_, true, _, true) if horizontal || y >= gy + gh => ResizeEdge::BottomRight,
            _ if y < gy => ResizeEdge::Top,
            _ if y >= gy + gh => ResizeEdge::Bottom,
            _ if x < gx => ResizeEdge::Left,
            _ => ResizeEdge::Right,
        };
        Hit::Edge(edge)
    }
}

/// The cursor for resizing from `edge`.
fn edge_cursor(edge: ResizeEdge) -> CursorIcon {
    match edge {
        ResizeEdge::Top => CursorIcon::NResize,
        ResizeEdge::Bottom => CursorIcon::SResize,
        ResizeEdge::Left => CursorIcon::WResize,
        ResizeEdge::Right => CursorIcon::EResize,
        ResizeEdge::TopLeft => CursorIcon::NwResize,
        ResizeEdge::TopRight => CursorIcon::NeResize,
        ResizeEdge::BottomLeft => CursorIcon::SwResize,
        ResizeEdge::BottomRight => CursorIcon::SeResize,
        _ => CursorIcon::Default,
    }
}

/// Sets up the bar's text on a thread of its own while the VM starts, unless no bar will be
/// drawn.
pub(super) fn prewarm() {
    if env_override() == Some(false) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("droiduin-chrome".into())
        .spawn(|| {
            let none = crate::live_settings::with(|s| {
                choice(s.permissions.window_defaults.title_bar).is_none()
            });
            if none != Some(true) {
                paint::warm_up();
            }
        });
}

/// `DROIDUIN_CAPTION`: `Some(true)` (`always`) draws the bar even where the compositor
/// decorates, `Some(false)` (`off`) never draws it; `None` follows the Hub's setting.
fn env_override() -> Option<bool> {
    match std::env::var("DROIDUIN_CAPTION").ok()?.as_str() {
        "always" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

/// Which bar a new toplevel gets with title bar setting `setting`: `None` (the desktop's),
/// `Some(false)` (Droiduin's where the compositor lets us decorate) or `Some(true)` (Droiduin's
/// always). `DROIDUIN_CAPTION` wins over the setting.
pub(super) fn choice(setting: settings::TitleBar) -> Option<bool> {
    choose(env_override(), setting)
}

fn choose(env: Option<bool>, setting: settings::TitleBar) -> Option<bool> {
    match (env, setting) {
        (Some(true), _) => Some(true),
        (Some(false), _) | (None, settings::TitleBar::Desktop) => None,
        (None, settings::TitleBar::Droiduin) => Some(false),
        (None, settings::TitleBar::Always) => Some(true),
    }
}

impl State {
    /// Toplevel `id`'s title bar, while it is drawn.
    pub(super) fn decor(&self, id: WindowId) -> Option<&Decor> {
        self.win(id)?.decor.as_ref().filter(|d| d.drawn)
    }

    /// Where window `id`'s content area (the content, or its letterbox) starts in its
    /// surface, and the shadow's room around its geometry. Logical.
    pub(super) fn frame_origin(&self, id: WindowId) -> ((u32, u32), [u32; 4]) {
        match self.decor(id) {
            Some(d) => {
                let i = d.insets();
                ((i[0], i[1] + d.bar()), i)
            }
            None => ((0, 0), [0; 4]),
        }
    }

    /// Window `id`'s geometry in its surface: x, y, width, height (logical).
    pub(super) fn geometry(&self, id: WindowId) -> Option<[u32; 4]> {
        if let Some(g) = self.crop_geometry(id) {
            return Some(g);
        }
        let w = self.win(id)?;
        let (area_w, area_h) = w
            .letterbox
            .map_or((w.size.width_logical, w.size.height_logical), |l| l.outer);
        let bar = self.decor(id).map_or(0, Decor::bar);
        let ((x, y), _) = self.frame_origin(id);
        Some([x, y - bar, area_w, area_h + bar])
    }

    /// Where toplevel `id`'s Close button is, surface-local and logical (x, y, width,
    /// height), while its bar is drawn.
    pub(super) fn close_button(&self, id: WindowId) -> Option<[f32; 4]> {
        let d = self.decor(id)?;
        let [gx, gy, gw, _] = self.geometry(id)?;
        if d.bar() == 0 {
            return None;
        }
        let (x0, x1) = d.layout(gw).close;
        Some([gx as f32 + x0, gy as f32, x1 - x0, d.bar() as f32])
    }

    /// Sets a decorated toplevel's window geometry, input region (its geometry and the resize
    /// band) and opaque region, after its layout changed. Pending state, applied with the
    /// render thread's next commit.
    pub(super) fn apply_frame(&mut self, id: WindowId) {
        let Some(g) = self.geometry(id) else {
            return;
        };
        let cropped = self.crop_geometry(id).is_some();
        let Some(w) = self.win_mut(id) else {
            return;
        };
        if w.applied_geometry == Some(g) {
            return;
        }
        w.applied_geometry = Some(g);
        let Shell::Toplevel(window) = &w.shell else {
            return;
        };
        let [x, y, gw, gh] = g.map(|v| v as i32);
        window
            .xdg_surface()
            .set_window_geometry(x, y, gw.max(1), gh.max(1));
        let floating = w.decor.as_ref().is_some_and(|d| d.insets() != [0; 4]);
        let surface = window.wl_surface().clone();
        match smithay_client_toolkit::compositor::Region::new(&self.compositor) {
            Ok(region) if floating => {
                let r = RESIZE as i32;
                region.add(x - r, y - r, gw + 2 * r, gh + 2 * r);
                surface.set_input_region(Some(region.wl_region()));
            }
            Ok(region) if cropped => {
                region.add(x, y, gw, gh);
                surface.set_input_region(Some(region.wl_region()));
            }
            _ => surface.set_input_region(None),
        }
        self.apply_opaque_region(id);
    }

    /// Takes a toplevel configure's decoration mode, state and capabilities.
    pub(super) fn configure_decor(
        &mut self,
        id: WindowId,
        client_mode: bool,
        state: WindowState,
        caps: WindowManagerCapabilities,
    ) {
        let Some(d) = self.win_mut(id).and_then(|w| w.decor.as_mut()) else {
            return;
        };
        let was = d.drawn;
        d.configure(client_mode, state, caps);
        let drawn = d.drawn;
        if was != drawn || drawn {
            self.redecorate(id);
        }
        if was != drawn && crate::run::verbose() {
            eprintln!(
                "I/droiduin: window {id}: title bar {}",
                if drawn { "Droiduin's" } else { "none drawn" }
            );
        }
    }

    /// Queues window `id`'s chrome to be drawn again (`Display::flush_chrome`).
    pub(super) fn redecorate(&mut self, id: WindowId) {
        if !self.redecorate.contains(&id) {
            self.redecorate.push(id);
        }
    }

    /// What the render thread draws as window `id`'s chrome.
    pub(super) fn look(&self, id: WindowId) -> Option<Look> {
        if let Some(m) = self.menu.as_ref().filter(|m| m.popup == id) {
            return Some(m.look(self.theme(None)));
        }
        let w = self.win(id)?;
        let d = self.decor(id)?;
        let [x, y, gw, gh] = self.geometry(id)?;
        Some(Look::Caption(CaptionLook {
            geometry: [x as f32, y as f32, gw as f32, gh as f32],
            bar: d.bar() as f32,
            floating: d.insets() != [0; 4],
            theme: self.theme(d.color),
            active: d.activated,
            title: d.title.clone(),
            layout: d.layout(gw),
            stats: super::fps::badge(),
            size_label: d.label.clone(),
            hover: d.hover,
            pressed: d.pressed,
            maximized: d.maximized || !w.floating,
        }))
    }

    /// The chrome's colors now (night mode from the settings), with the app's bar color.
    pub(super) fn theme(&self, color: Option<u32>) -> Theme {
        let dark =
            crate::live_settings::with(|s| s.effective.night_mode == settings::NightMode::Dark)
                .unwrap_or(false);
        Theme::new(dark, color)
    }

    /// What is at `pos` (surface-local, logical) on window `id`.
    pub(super) fn hit(&self, id: WindowId, pos: (f64, f64)) -> Hit {
        if let Some(edge) = self.overlay_edge(id, pos) {
            return Hit::Edge(edge);
        }
        if let (Some(d), Some(g)) = (self.decor(id), self.geometry(id)) {
            let hit = d.hit(pos, g);
            if hit != Hit::Content {
                return hit;
            }
        }
        if self.content_px(id, pos).2 {
            Hit::Content
        } else {
            Hit::Nothing
        }
    }

    fn toplevel(&self, id: WindowId) -> Option<&Toplevel> {
        match &self.win(id)?.shell {
            Shell::Toplevel(w) => Some(w),
            _ => None,
        }
    }

    fn set_hover(&mut self, id: WindowId, hover: Option<Part>) {
        if let Some(d) = self.win_mut(id).and_then(|w| w.decor.as_mut())
            && d.hover != hover
        {
            d.hover = hover;
            self.redecorate(id);
        }
    }

    /// The pointer left the chrome of window `id` (for the content, or the surface).
    pub(super) fn chrome_leave(&mut self, conn: &Connection, id: WindowId) {
        self.set_hover(id, None);
        self.chrome_grab = false;
        if let Some(d) = self.win_mut(id).and_then(|w| w.decor.as_mut()) {
            d.drag = None;
            if d.pressed.take().is_some() {
                self.redecorate(id);
            }
        }
        self.set_chrome_cursor(conn, None);
    }

    /// A pointer event on window `id`'s chrome (`hit`), or anywhere during a press that
    /// started there.
    pub(super) fn chrome_pointer(
        &mut self,
        conn: &Connection,
        id: WindowId,
        e: &PointerEvent,
        hit: Hit,
    ) {
        let part = match hit {
            Hit::Part(p) => Some(p),
            _ => None,
        };
        let cursor = match hit {
            Hit::Edge(edge) => edge_cursor(edge),
            _ => CursorIcon::Default,
        };
        match e.kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                if !self.chrome_grab {
                    self.set_chrome_cursor(conn, Some(cursor));
                    self.set_hover(id, part);
                }
                let drag = self.win(id).and_then(|w| w.decor.as_ref()?.drag);
                if let Some((x0, y0)) = drag
                    && (e.position.0 - x0).hypot(e.position.1 - y0) >= DRAG_SLOP
                {
                    if let Some(d) = self.win_mut(id).and_then(|w| w.decor.as_mut()) {
                        d.drag = None;
                        d.pressed = None;
                    }
                    self.chrome_grab = false;
                    self.redecorate(id);
                    if let (Some(w), Some(seat)) = (self.toplevel(id), self.seat.seats().next()) {
                        w.move_(&seat, self.input_serial);
                    }
                }
            }
            PointerEventKind::Press {
                button,
                serial,
                time,
            } => {
                self.input_serial = serial;
                match (button, hit) {
                    (BTN_LEFT, Hit::Edge(edge)) => self.start_resize(id, serial, edge),
                    (BTN_LEFT, Hit::Part(Part::Size)) => {
                        self.pending.push((id, super::Pending::Menu));
                    }
                    (BTN_LEFT, Hit::Part(p)) => {
                        self.chrome_grab = true;
                        let double = p == Part::Title && self.double_click(id, e.position, time);
                        if let Some(d) = self.win_mut(id).and_then(|w| w.decor.as_mut()) {
                            d.pressed = Some(p);
                            if p == Part::Title {
                                d.drag = (!double).then_some(e.position);
                            }
                        }
                        self.redecorate(id);
                        if double {
                            self.chrome_grab = false;
                            self.toggle_maximized(id);
                        }
                    }
                    (BTN_RIGHT, Hit::Part(_)) => {
                        let ((ox, oy), _) = self.frame_origin(id);
                        let bar = self.decor(id).map_or(0, Decor::bar);
                        let at = (
                            (e.position.0 - ox as f64) as i32,
                            (e.position.1 - (oy - bar) as f64) as i32,
                        );
                        if let (Some(w), Some(seat)) = (self.toplevel(id), self.seat.seats().next())
                        {
                            w.show_window_menu(&seat, serial, at);
                        }
                    }
                    _ => {}
                }
            }
            PointerEventKind::Release { button, .. } if button == BTN_LEFT => {
                self.chrome_grab = false;
                let pressed = self
                    .win_mut(id)
                    .and_then(|w| w.decor.as_mut())
                    .and_then(|d| {
                        d.drag = None;
                        d.pressed.take()
                    });
                self.redecorate(id);
                self.set_hover(id, part);
                self.set_chrome_cursor(conn, Some(cursor));
                if let Some(p) = pressed
                    && part == Some(p)
                {
                    self.activate_part(id, p);
                }
            }
            _ => {}
        }
    }

    /// A touch down on window `id`'s chrome: buttons act at once, the title moves the window.
    pub(super) fn chrome_touch(&mut self, id: WindowId, serial: u32, hit: Hit) {
        match hit {
            Hit::Part(Part::Title) => {
                if let (Some(w), Some(seat)) = (self.toplevel(id), self.seat.seats().next()) {
                    w.move_(&seat, serial);
                }
            }
            Hit::Part(Part::Size) => self.pending.push((id, super::Pending::Menu)),
            Hit::Part(p) => self.activate_part(id, p),
            Hit::Edge(edge) => self.start_resize(id, serial, edge),
            _ => {}
        }
    }

    /// Starts the compositor's interactive resize of window `id` from `edge`.
    fn start_resize(&mut self, id: WindowId, serial: u32, edge: ResizeEdge) {
        self.begin_overlay_resize(id);
        if let (Some(w), Some(seat)) = (self.toplevel(id), self.seat.seats().next()) {
            w.resize(&seat, serial, edge);
        }
    }

    /// Whether a title press at `pos`, `time` (ms) completes a double click.
    fn double_click(&mut self, id: WindowId, pos: (f64, f64), time: u32) -> bool {
        let Some(d) = self.win_mut(id).and_then(|w| w.decor.as_mut()) else {
            return false;
        };
        let double = d.last_press.is_some_and(|(t, (x, y))| {
            time.wrapping_sub(t) <= DOUBLE_CLICK_MS
                && (pos.0 - x).hypot(pos.1 - y) <= DOUBLE_CLICK_SLOP
        });
        d.last_press = (!double).then_some((time, pos));
        double
    }

    fn activate_part(&mut self, id: WindowId, part: Part) {
        if !matches!(part, Part::Title | Part::Size) && crate::run::verbose() {
            eprintln!("I/droiduin: window {id}: title bar {part:?}");
        }
        match part {
            Part::Back => self.events.push_back(Event::Back { window: id }),
            Part::Close => self.close_requested(id),
            Part::Minimize => {
                if let Some(w) = self.toplevel(id) {
                    w.set_minimized();
                }
            }
            Part::Maximize => self.toggle_maximized(id),
            Part::Title | Part::Size => {}
        }
    }

    fn toggle_maximized(&mut self, id: WindowId) {
        if self.decor(id).is_some_and(|d| d.fixed) {
            return;
        }
        let maximized = self.decor(id).is_some_and(|d| d.maximized);
        let Some(w) = self.toplevel(id) else {
            return;
        };
        if maximized {
            w.unset_maximized();
        } else {
            w.set_maximized();
        }
    }

    /// Shows `icon` while the pointer is on chrome, or the app's cursor again (`None`).
    fn set_chrome_cursor(&mut self, conn: &Connection, icon: Option<CursorIcon>) {
        if self.chrome_cursor != icon {
            self.chrome_cursor = icon;
            self.apply_cursor(conn);
        }
    }
}

impl Display {
    /// Draws the chrome of windows whose look changed, shows the last frame of windows whose
    /// letterbox moved (both with their dialogs placed again), and acts on bar clicks that need more than the protocol state.
    pub(super) fn flush_chrome(&mut self) {
        for (id, pending) in std::mem::take(&mut self.state.pending) {
            match pending {
                super::Pending::Hide => self.hide(id),
                super::Pending::Menu => self.toggle_menu(id),
                super::Pending::CloseMenu => self.close_menu(id),
                super::Pending::Action(action) => self.menu_action(id, action),
            }
        }
        let mut ids = std::mem::take(&mut self.state.moved);
        for id in std::mem::take(&mut self.state.redecorate) {
            self.renderer.set_look(id, self.state.look(id));
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        for id in ids {
            self.state.place_dialogs(id);
            if let Some(w) = self.state.win(id)
                && w.configured
                && let Some((size, layout)) = self.state.frame_target(id)
            {
                self.renderer.redraw(id, size, layout);
            }
        }
    }

    /// Measures the frame rate the bars draw, redecorating the windows whose text changed.
    /// Called from the event loop: the rate is the app's, one for every window of it.
    pub fn tick_fps(&mut self) {
        if !super::fps::tick(std::time::Instant::now()) {
            return;
        }
        for id in 0..self.state.windows.len() as WindowId {
            if self.state.decor(id).is_some() {
                self.state.redecorate(id);
            }
        }
    }

    /// Paints toplevel `id`'s bar in the app's status bar color (opaque ARGB; 0 or a
    /// translucent one: the neutral bar), and re-reads the night mode.
    pub fn set_caption_color(&mut self, id: WindowId, argb: u32) {
        let color = (argb >> 24 == 0xff).then_some(argb);
        if let Some(d) = self.state.win_mut(id).and_then(|w| w.decor.as_mut()) {
            d.color = color;
            self.state.redecorate(id);
            self.flush_chrome();
        }
    }
}

/// The px rect `[x, y, w, h]` of a logical rect at `scale_120`.
pub(super) fn px_rect([x, y, w, h]: [u32; 4], scale_120: u32) -> [i32; 4] {
    let px = |v: u32| logical_to_px(v, scale_120) as i32;
    [px(x), px(y), px(w), px(h)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_layout_keeps_buttons_and_shrinks_the_title() {
        let l = BarLayout::new(420.0, 60.0, true, true, true);
        assert_eq!(l.back, (4.0, 40.0));
        assert_eq!(l.close, (380.0, 416.0));
        assert_eq!(l.max, Some((344.0, 380.0)));
        assert_eq!(l.min, Some((308.0, 344.0)));
        assert_eq!(l.size, (204.0, 300.0));
        assert_eq!(l.title, (48.0, 192.0));
        assert_eq!(l.hit(10.0), Part::Back);
        assert_eq!(l.hit(100.0), Part::Title);
        assert_eq!(l.hit(250.0), Part::Size);
        assert_eq!(l.hit(320.0), Part::Minimize);
        assert_eq!(l.hit(400.0), Part::Close);
        // Narrow: the size menu keeps only its icon; no minimize without the capability.
        let l = BarLayout::new(220.0, 60.0, true, false, true);
        assert_eq!(l.label_w, 0.0);
        assert_eq!(l.min, None);
        assert_eq!(l.size.1 - l.size.0, 28.0);
    }

    #[test]
    fn a_fixed_size_bar_has_no_size_menu() {
        let l = BarLayout::new(353.0, 60.0, false, true, false);
        assert_eq!((l.size.1 - l.size.0, l.label_w, l.max), (0.0, 0.0, None));
        assert_eq!(l.min, Some((277.0, 313.0)));
        assert_eq!(l.title, (48.0, 269.0));
        assert_eq!(l.hit(260.0), Part::Title);
    }

    fn decor(floating: bool) -> Decor {
        let mut d = Decor::new("t", false);
        let state = if floating {
            WindowState::ACTIVATED
        } else {
            WindowState::MAXIMIZED
        };
        d.configure(true, state, WindowManagerCapabilities::all());
        d
    }

    #[test]
    fn hits_parts_content_and_resize_edges() {
        let d = decor(true);
        let g = [20, 16, 400, 540];
        assert_eq!(d.hit((30.0, 30.0), g), Hit::Part(Part::Back));
        assert_eq!(d.hit((200.0, 30.0), g), Hit::Part(Part::Title));
        assert_eq!(d.hit((200.0, 60.0), g), Hit::Content);
        assert_eq!(d.hit((200.0, 10.0), g), Hit::Edge(ResizeEdge::Top));
        assert_eq!(d.hit((15.0, 300.0), g), Hit::Edge(ResizeEdge::Left));
        assert_eq!(d.hit((425.0, 300.0), g), Hit::Edge(ResizeEdge::Right));
        assert_eq!(d.hit((15.0, 12.0), g), Hit::Edge(ResizeEdge::TopLeft));
        assert_eq!(d.hit((30.0, 12.0), g), Hit::Edge(ResizeEdge::TopLeft));
        assert_eq!(d.hit((425.0, 560.0), g), Hit::Edge(ResizeEdge::BottomRight));
        assert_eq!(d.hit((200.0, 558.0), g), Hit::Edge(ResizeEdge::Bottom));
        // Too far out: the shadow takes no input.
        assert_eq!(d.hit((2.0, 300.0), g), Hit::Nothing);
        // Maximized: no shadow, no resize band.
        let d = decor(false);
        assert_eq!(d.insets(), [0; 4]);
        assert_eq!(d.hit((200.0, -2.0), [0, 0, 400, 540]), Hit::Nothing);
    }

    #[test]
    fn fullscreen_hides_the_bar() {
        let mut d = Decor::new("t", false);
        d.configure(
            true,
            WindowState::FULLSCREEN,
            WindowManagerCapabilities::all(),
        );
        assert_eq!((d.bar(), d.insets()), (0, [0; 4]));
        d.configure(true, WindowState::empty(), WindowManagerCapabilities::all());
        assert_eq!((d.bar(), d.insets()), (BAR, SHADOW));
        d.configure(
            false,
            WindowState::empty(),
            WindowManagerCapabilities::all(),
        );
        assert_eq!((d.bar(), d.insets()), (0, [0; 4]));
        // Droiduin's always: drawn where the compositor says it decorates.
        let mut d = Decor::new("t", true);
        d.configure(
            false,
            WindowState::empty(),
            WindowManagerCapabilities::all(),
        );
        assert_eq!(d.bar(), BAR);
    }

    #[test]
    fn the_environment_wins_over_the_title_bar_setting() {
        use settings::TitleBar::{Always, Desktop, Droiduin};
        assert_eq!(choose(None, Droiduin), Some(false));
        assert_eq!(choose(None, Always), Some(true));
        assert_eq!(choose(None, Desktop), None);
        assert_eq!(choose(Some(true), Desktop), Some(true));
        assert_eq!(choose(Some(true), Droiduin), Some(true));
        assert_eq!(choose(Some(false), Always), None);
    }
}
