//! Wayland display layer: `xdg_toplevel` windows drawn with Skia, paced by `wl_surface.frame`,
//! with pointer/touch/keyboard input surfaced as [`Event`]s.
//!
//! Drawing is record, then replay: [`Display::begin_frame`] hands out a recording canvas and
//! [`Display::present`] passes the finished `Picture` to the render thread (see `render`), which
//! replays it on the GPU (Vulkan, else GL) or into `wl_shm` buffers and commits. The main
//! thread never waits for the GPU.
//!
//! Besides Activity toplevels there are sub-windows (`window`): dialogs (`wl_subsurface`s of
//! their parent's surface, placed by the framework as Android places a dialog in its parent
//! window) and popups (`xdg_popup`, positioned by an `xdg_positioner` relative to the parent,
//! with or without a grab). Every surface is a window here: it has its own id, size, scale,
//! frame callbacks and render-thread state, and input is reported surface-local. Keyboard
//! focus is a toplevel's (or grabbing popup's): the framework routes keys to its topmost
//! focusable window, a dialog included.
//!
//! An app's toplevel is exported (`foreign`): dialogs of other processes (Droiduin's system
//! dialogs, another app's activity started for it) become its children, not windows of their
//! own.
//!
//! Overlay windows (Android's "display over other apps" types) are toplevels of their own,
//! without decorations and sized by the framework, or by the user from their edges
//! (`overlay`).
//!
//! SurfaceViews get `wl_subsurface`s of their window (`subsurface`), which app threads fill
//! directly.
//!
//! Only other threads read the socket: a reader thread (`reader`) drains it whenever it turns
//! readable, so a busy main thread never gets the client disconnected, and signals
//! [`Display::wake_fd`] when events are waiting. Pointer motion queued behind a busy main
//! thread is coalesced (`input`); everything else is kept in order.
//!
//! The seat's clipboard (`wl_data_device` selection) is in `clipboard`: set on the main
//! thread, read from any thread through a [`Selection`] handle.
//!
//! The caller owns the event loop: register [`Display::wake_fd`] with epoll, call
//! [`Display::flush`] before sleeping and, when the fd is readable (and before sleeping),
//! [`Display::drain_wake`] and [`Display::dispatch_pending`], then drain
//! [`Display::next_event`]. Nothing here blocks.
//!
//! Scaling: with `wp_fractional_scale_v1` + `wp_viewporter`, buffers are rendered at the
//! fractional scale and mapped to the logical size by the viewport; otherwise the integer
//! `wl_surface` buffer scale is used: `preferred_buffer_scale` (`wl_compositor` v6), else the
//! largest scale of the outputs the surface is on (both tracked by sctk). The compositor only
//! names a surface's scale once it is mapped, so the first configure assumes the largest output
//! scale (`metrics::initial_scale_120`). See `metrics` for the density formula.
//!
//! Render scale: with the user's render scale above 1 (`metrics::Scaling`) every buffer has
//! more pixels than the compositor's scale gives it, and its viewport maps it to the same
//! logical size, so the compositor scales it down. A window's [`WindowSize::scale_120`] is
//! its buffer's scale, the only one the code between logical units and px uses (input,
//! sub-windows, subsurfaces, the cursor, the title bar, the prompts); the compositor's own
//! scale is kept beside it for the next resize. Without `wp_viewporter` the render scale is
//! 1 (logged once).
//!
//! A window that keeps the screen on carries an idle inhibitor (`idle`). Input methods reach
//! the focused editor through `zwp_text_input_v3` (`text_input`). The keyboard's layouts and
//! the active one are in `keyboard_layout`, readable from any thread.
//!
//! Desktop identity: a toplevel's `app_id` is the app's desktop file id (`desktop::app_id`),
//! so the compositor groups its windows under the launcher entry and icon.
//! Toplevels draw Droiduin's own title bar (`caption`: Back, title, size menu, window
//! buttons) where the compositor lets clients decorate, or, with the Hub's "the desktop's
//! title bar", request server-side decorations (`zxdg_decoration_manager_v1`, `toplevel`)
//! and draw none. Focus requests go through xdg-activation (`activation`); output modes for
//! Android's `Display` come from `output`. The pointer's cursor (shapes, theme, bitmap icons)
//! is in `cursor`.
//!
//! Window size: a toplevel opens at the size its app's size mode, remembered size or the
//! default preset give, and keeps the shape the app's mode or its shown activity asks for
//! (`sizing`, set with [`Display::set_shape`]): answered configures while floating, and
//! letterboxed content (`letterbox`) when the compositor forces a size. A toplevel can also
//! show only part of its content ([`Display::set_crop`]): a dialog that is its task's root
//! gets a window of its own size while the app's display keeps the window's.

mod activation;
mod backdrop;
mod caption;
mod capture;
mod clipboard;
mod cursor;
pub mod demo;
pub mod dmabuf;
mod event;
mod fold;
mod foreign;
mod fps;
mod hang;
mod idle;
pub(crate) mod import;
mod input;
mod keyboard_layout;
mod letterbox;
mod metrics;
mod output;
mod overlay;
mod reader;
mod render;
mod sizing;
mod subsurface;
pub(crate) mod system_dialog;
mod text_input;
mod toplevel;
mod visibility;
mod window;

use std::{
    collections::VecDeque,
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    sync::Arc,
};

use skia_safe::{Canvas, Picture, PictureRecorder, Rect};
use smithay_client_toolkit::{
    activation::ActivationState,
    compositor::{CompositorHandler, CompositorState, Region},
    data_device_manager::DataDeviceManagerState,
    delegate_dispatch2, delegate_registry,
    dispatch2::Dispatch2,
    output::OutputState,
    reexports::protocols::wp::{
        alpha_modifier::v1::client::wp_alpha_modifier_v1::WpAlphaModifierV1,
        fractional_scale::v1::client::{
            wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
            wp_fractional_scale_v1::{self, WpFractionalScaleV1},
        },
        idle_inhibit::zv1::client::{
            zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1,
            zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
        },
        viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        SeatState,
        keyboard::Modifiers,
        pointer::{CursorIcon, ThemedPointer},
    },
    shell::{
        WaylandSurface,
        xdg::{
            XdgShell,
            window::{DecorationMode, WindowConfigure},
        },
    },
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    Connection, EventQueue, Proxy, QueueHandle,
    backend::WaylandError,
    globals::{GlobalList, registry_queue_init},
    protocol::{
        wl_buffer, wl_keyboard, wl_output, wl_subcompositor::WlSubcompositor,
        wl_surface::WlSurface, wl_touch,
    },
};

pub use clipboard::{Selection, SelectionState};
pub use event::{Event, PointerKind, TouchKind, WindowId};
pub use keyboard_layout::layouts as keyboard_layouts;
pub use metrics::WindowSize;
use metrics::{SCALE_DENOM, Scaling, dp_to_logical, initial_scale_120};
use render::{Renderer, Target};
pub use sizing::{Policy, Shape};
pub use subsurface::{SubPlacement, Subsurface, SurfaceFactory};
pub use text_input::Editor;
pub use window::Placement;

/// A Wayland connection and the windows created on it.
pub struct Display {
    /// First field: dropping it joins the render thread before any window is destroyed.
    renderer: Renderer,
    /// Reads the socket for every queue (`reader`).
    reader: reader::Reader,
    recorder: PictureRecorder,
    /// Window and size of the frame between `begin_frame` and `present`.
    recording: Option<(WindowId, WindowSize)>,
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    /// Eventfd other threads signal after reading the socket (`reader`, `subsurface`).
    wake: Arc<OwnedFd>,
}

struct State {
    registry: RegistryState,
    seat: SeatState,
    output: OutputState,
    compositor: CompositorState,
    xdg: XdgShell,
    shm: Shm,
    /// Both present, or neither: fractional scaling needs the viewport to map the buffer.
    fractional: Option<(WpFractionalScaleManagerV1, WpViewporter)>,
    viewporter: Option<WpViewporter>,
    subcompositor: Option<WlSubcompositor>,
    /// Per-surface alpha for SurfaceControl layers; optional (shown opaque without it).
    alpha_modifier: Option<WpAlphaModifierV1>,
    idle_inhibit: Option<ZwpIdleInhibitManagerV1>,
    /// A window asked for an inhibitor without the global; logged once.
    idle_inhibit_missing_logged: bool,
    /// The user's density factor and render scale (`metrics`); the render scale is 1 where
    /// the compositor can't scale buffers.
    factor: f32,
    render: f32,
    /// Indexed by [`WindowId`]; `None` once destroyed (ids are not reused).
    windows: Vec<Option<Win>>,
    events: VecDeque<Event>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// With its cursor surface, or cursor-shape device (`cursor`).
    pointer: Option<ThemedPointer>,
    /// What the cursor shows; set again on every pointer enter.
    cursor: cursor::Cursor,
    custom_cursor: Option<cursor::CustomCursor>,
    touch: Option<wl_touch::WlTouch>,
    key_focus: Option<WindowId>,
    modifiers: Modifiers,
    /// Active touch points: id, window, last position in px.
    touches: Vec<(i32, WindowId, f32, f32)>,
    /// Serial of the latest button, key or touch press: popup grabs and the selection need
    /// one.
    input_serial: u32,
    clipboard: clipboard::Clipboard,
    text_input: text_input::TextInput,
    activation: Option<ActivationState>,
    /// `XDG_ACTIVATION_TOKEN` from the launcher, for the first toplevel once it is mapped.
    startup_token: Option<String>,
    /// Windows whose letterbox moved around content of the same size: their last frame is
    /// drawn again ([`Display::redraw_moved`]).
    moved: Vec<WindowId>,
    /// Pointer buttons held (an implicit grab: input follows the press off the content).
    pointer_buttons: u32,
    /// The pointer is on letterbox bars or the title bar: the window was told it left.
    pointer_out: bool,
    /// A press that started on a title bar holds the pointer until released.
    chrome_grab: bool,
    /// The cursor while the pointer is on window chrome (it hides the app's).
    chrome_cursor: Option<CursorIcon>,
    /// Pointer capture: the pointer lock and relative motion (`capture`).
    capture: capture::Capture,
    /// Windows whose chrome changed (`caption`), and bar clicks for `Display` to act on.
    redecorate: Vec<WindowId>,
    pending: Vec<(WindowId, Pending)>,
    /// The open size menu, and when the last one closed.
    menu: Option<caption::menu::Menu>,
    menu_closed: Option<std::time::Instant>,
    /// The single black pixel opaque windows' backdrops show, when the compositor makes one
    /// (`backdrop`).
    black: Option<wl_buffer::WlBuffer>,
    /// The "not responding" prompt over toplevels (`hang`), when the compositor has
    /// subsurfaces.
    hang: Option<hang::Hang>,
    /// Toplevels' shell objects and their event queue (`toplevel`).
    toplevels: Arc<toplevel::Toplevels>,
    /// Ties to other processes' toplevels (`foreign`).
    foreign: foreign::Globals,
}

/// Work that needs the `Display` (the render thread, new windows): title bar actions, and
/// hiding a toplevel the user closed.
#[derive(Debug, Clone, Copy)]
enum Pending {
    /// Unmap the toplevel at once: the user closed it ([`Display::hide`]).
    Hide,
    /// Open (or close) the size menu of the toplevel.
    Menu,
    /// Close the size menu, this popup.
    CloseMenu,
    Action(caption::menu::Action),
}

struct Win {
    /// A toplevel's export and foreign parent (`foreign`). First field: dropped before the
    /// shell, so a modal child's `unset_modal` reaches the compositor before its toplevel
    /// goes.
    links: foreign::Links,
    shell: window::Shell,
    /// The window this one is a dialog or popup of.
    parent: Option<WindowId>,
    /// Kept alive for `preferred_scale` events.
    fractional_scale: Option<WpFractionalScaleV1>,
    size: WindowSize,
    /// The compositor has named this surface's scale; until then `size` uses a guess.
    scale_known: bool,
    configured: bool,
    activated: bool,
    /// Last toplevel state: maximized, and floating (neither maximized, fullscreen nor tiled).
    maximized: bool,
    /// The compositor can minimize this toplevel (`wm_capabilities`; Hyprland, cage can't).
    minimizable: bool,
    floating: bool,
    /// The output the surface entered last, if it is still on it.
    output: Option<wl_output::WlOutput>,
    /// A toplevel's visibility, and its SurfaceView surfaces (`visibility`).
    visibility: visibility::Visibility,
    subsurfaces: visibility::Subsurfaces,
    /// Keeps the screen awake while the surface is visible (`idle`).
    idle_inhibitor: Option<ZwpIdleInhibitorV1>,
    /// A popup's or dialog's surface insets around its content, px: left, top, right, bottom.
    insets: [u32; 4],
    /// A dialog's content size, px (its input region with insets), and whether it takes
    /// input.
    content: (u32, u32),
    input: bool,
    /// A dialog's position in its parent, px. A popup's: its parent's position in the surface
    /// it attaches to (non-zero for a popup of a dialog).
    pos: (i32, i32),
    /// Its frames start from opaque black ([`Display::set_opaque`]).
    opaque: bool,
    /// It has transparent holes a subsurface below shows through: no opaque region.
    holes: bool,
    /// A toplevel's size mode and defaults, and the lock they give its shown activity.
    policy: sizing::Policy,
    lock: sizing::Lock,
    /// The last configure (its `forced` and `chosen` resolved), whether the compositor takes
    /// answers, and whether the user sized the window where it holds every size (Hyprland).
    proposal: Option<sizing::Proposal>,
    negotiation: sizing::Negotiation,
    chosen: sizing::Chosen,
    /// Where the content sits while letterboxed or cropped; `size` is then the content's.
    letterbox: Option<letterbox::Letterbox>,
    /// What part of its content a toplevel shows, and is sized to ([`Display::set_crop`]).
    crop: Option<letterbox::Crop>,
    /// A ratio-locked toplevel that has shown no frame yet: its min and max size are its
    /// size, as a locked size's are, so tiling compositors (Hyprland, Sway) float it at its
    /// own ratio instead of tiling it to another shape, which would letterbox it. They decide
    /// as the window maps; the lock's own hints follow its first frame.
    mapping: bool,
    /// The shown activity's shape, and whether the user rotated the window.
    shape: Option<Shape>,
    rotated: bool,
    /// The size menu's Foldable preview, on with this posture (`fold`).
    fold: Option<fold::Posture>,
    /// A toplevel's own title bar (asked for; drawn while the compositor agrees).
    decor: Option<caption::Decor>,
    /// The window geometry last set (decorated toplevels).
    applied_geometry: Option<[u32; 4]>,
    /// A toplevel's black backdrop, shown while it is opaque.
    backdrop: Option<backdrop::Backdrop>,
    /// An overlay window (`overlay`): a toplevel sized by the framework.
    overlay: bool,
    /// An overlay the user is resizing from its edge (`overlay`).
    overlay_resize: Option<overlay::Resize>,
}

/// Smallest window side in dp.
const MIN_DP: u32 = settings::window::MIN_DP;

/// User data for protocol objects whose events carry nothing we use.
struct NoEvents;

/// User data for a window's `wp_fractional_scale_v1`.
struct ScaleOf(WindowId);

/// Starts the title bar's text setup, unless it is turned off, ahead of the first window, so
/// it overlaps VM startup. The GPU renderer is made after the first frame (`render`).
pub(crate) fn prewarm() {
    caption::prewarm();
}

/// GPU buffers reach the compositor as dmabufs (or through legacy `wl_drm`). Without either,
/// a GPU backend can only present through a software rasterizer, if at all.
fn takes_gpu_buffers(globals: &GlobalList) -> bool {
    globals.contents().with_list(|list| {
        list.iter()
            .any(|g| g.interface == "zwp_linux_dmabuf_v1" || g.interface == "wl_drm")
    })
}

fn io_err(e: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::other(e)
}

impl Display {
    /// Connects over `socket`, a connection droiduin-system made to the display of an app
    /// that started an activity here (this process had none), else to the display the
    /// environment names.
    pub fn connect(socket: Option<OwnedFd>) -> io::Result<Display> {
        let conn = match socket {
            Some(fd) => {
                Connection::from_socket(std::os::unix::net::UnixStream::from(fd)).map_err(io_err)?
            }
            None => {
                // libwayland would fall back to `wayland-0` (the desktop's socket in a
                // headless run that shares the user's runtime dir): no display named is none.
                let named = |var| std::env::var_os(var).is_some_and(|v| !v.is_empty());
                if !named("WAYLAND_DISPLAY") && !named("WAYLAND_SOCKET") {
                    return Err(io::Error::other("no WAYLAND_DISPLAY"));
                }
                Connection::connect_to_env().map_err(io_err)?
            }
        };
        let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(io_err)?;
        let qh = queue.handle();
        let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, NoEvents).ok();
        let fractional = viewporter.clone().and_then(|v| {
            let m: WpFractionalScaleManagerV1 = globals.bind(&qh, 1..=1, NoEvents).ok()?;
            Some((m, v))
        });
        let mut scaling = Scaling::of_user();
        if scaling.render > 1.0 && viewporter.is_none() {
            eprintln!(
                "W/droiduin: the compositor has no wp_viewporter: apps draw at the window's \
                 resolution, not {}x",
                scaling.render
            );
            scaling.render = 1.0;
        }
        let gpu_buffers = takes_gpu_buffers(&globals);
        let data_devices = DataDeviceManagerState::bind(&globals, &qh).ok();
        let wake = Arc::new(reader::eventfd()?);
        let toplevels = Arc::new(toplevel::Toplevels::new(&conn, wake.clone()));
        let mut state = State {
            registry: RegistryState::new(&globals),
            seat: SeatState::new(&globals, &qh),
            output: OutputState::new(&globals, &qh),
            compositor: CompositorState::bind(&globals, &qh).map_err(io_err)?,
            xdg: toplevels.bind_shell(&globals).map_err(io_err)?,
            shm: Shm::bind(&globals, &qh).map_err(io_err)?,
            fractional,
            viewporter,
            subcompositor: globals.bind(&qh, 1..=1, NoEvents).ok(),
            alpha_modifier: globals.bind(&qh, 1..=1, NoEvents).ok(),
            idle_inhibit: globals.bind(&qh, 1..=1, NoEvents).ok(),
            idle_inhibit_missing_logged: false,
            factor: scaling.factor,
            render: scaling.render,
            windows: Vec::new(),
            events: VecDeque::with_capacity(64),
            keyboard: None,
            pointer: None,
            cursor: cursor::Cursor::Icon(CursorIcon::Default),
            custom_cursor: None,
            touch: None,
            key_focus: None,
            modifiers: Modifiers::default(),
            touches: Vec::with_capacity(10),
            input_serial: 0,
            clipboard: clipboard::Clipboard::new(data_devices, &conn),
            text_input: text_input::TextInput::new(globals.bind(&qh, 1..=1, ()).ok()),
            activation: ActivationState::bind(&globals, &qh).ok(),
            startup_token: std::env::var("XDG_ACTIVATION_TOKEN")
                .ok()
                .filter(|t| !t.is_empty()),
            moved: Vec::new(),
            pointer_buttons: 0,
            pointer_out: false,
            chrome_grab: false,
            chrome_cursor: None,
            capture: capture::Capture::bind(&globals, &qh),
            redecorate: Vec::new(),
            pending: Vec::new(),
            menu: None,
            menu_closed: None,
            black: backdrop::black_pixel(&globals, &qh),
            hang: None,
            toplevels,
            foreign: foreign::Globals::bind(&globals, &qh),
        };
        // Outputs' sizes and scales, known before the first window opens (`create_window`).
        queue.roundtrip(&mut state).map_err(io_err)?;
        let renderer = Renderer::spawn(&conn, state.shm.wl_shm(), &qh, gpu_buffers);
        let reader = reader::Reader::spawn(conn.clone(), wake.clone())?;
        state.hang = hang::Hang::new(
            &conn,
            &globals,
            state.compositor.wl_compositor().clone(),
            state.subcompositor.clone(),
            state.viewporter.clone(),
            reader.stall(),
            renderer.hider(),
            state.toplevels.clone(),
        );
        Ok(Display {
            renderer,
            reader,
            recorder: PictureRecorder::new(),
            recording: None,
            conn,
            queue,
            state,
            wake,
        })
    }

    /// Opens a toplevel sized by `policy`: its app's locked size, else `remembered` (dp, when
    /// the defaults remember sizes) or the default preset. `maximized`: it was maximized when
    /// `remembered`. With `dialog` (its first activity is a dialog) it opens cropped to all
    /// of its content ([`Self::set_crop`]): of fixed size from the first commit, so
    /// compositors that size windows themselves (cage, tiling ones) treat it as a dialog until
    /// the framework crops it to the dialog or shows it whole. It becomes drawable after its
    /// first [`Event::Configure`].
    pub fn create_window(
        &mut self,
        title: &str,
        app_id: &str,
        policy: Policy,
        remembered: Option<(u32, u32)>,
        maximized: bool,
        dialog: bool,
    ) -> io::Result<WindowId> {
        let factor = self.state.factor;
        let lock = sizing::resolve(policy, None);
        let size_dp = sizing::initial_dp(lock, policy.defaults, remembered);
        let maximized = maximized
            && !dialog
            && policy.defaults.remember
            && remembered.is_some()
            && !matches!(lock, sizing::Lock::Size(..));
        let mut logical = (
            dp_to_logical(size_dp.0, factor),
            dp_to_logical(size_dp.1, factor),
        );
        // Opens inside the smallest output: the compositor picks the one it opens on.
        let screen = (self.state.output.outputs())
            .filter_map(|o| self.state.output.info(&o)?.logical_size)
            .min_by_key(|&(w, h)| (h, w));
        if let Some((w, h)) = screen
            && !matches!(lock, sizing::Lock::Size(..))
        {
            let output = (w.max(0) as u32, h.max(0) as u32);
            logical = sizing::fit_output(logical, output, dp_to_logical(MIN_DP, factor));
        }
        let caption = caption::choice(policy.defaults.title_bar);
        let own_bar = caption.is_some();
        // Until the compositor answers, assume the bar it was asked for.
        let bar = if own_bar { caption::BAR } else { 0 };
        let mapping = !dialog && !maximized && matches!(lock, sizing::Lock::Ratio(_));
        let hints = if dialog || mapping {
            (logical, logical)
        } else {
            sizing::Logical::of(lock, |dp| dp_to_logical(dp, factor))
                .hints(dp_to_logical(MIN_DP, factor))
        };
        let min = hints.0;
        let qh = self.queue.handle();
        let (surface, fractional_scale, viewport) = self.state.new_surface(&qh);
        let decoration = if own_bar {
            DecorationMode::Client
        } else {
            DecorationMode::Server
        };
        let window = self
            .state
            .toplevels
            .create(&self.state.xdg, surface, Some(decoration))?;
        window.set_title(title);
        window.set_app_id(app_id);
        set_hints(&window, hints, bar);
        if maximized {
            window.set_maximized();
        }
        let backdrop = backdrop::Backdrop::new(&self.state, window.wl_surface(), &qh);
        window.commit();
        let shell = window::Shell::Toplevel(window);
        let id = self.add(
            shell,
            None,
            fractional_scale,
            viewport,
            logical,
            SCALE_DENOM,
        );
        if let Some(w) = self.state.win_mut(id) {
            w.policy = policy;
            w.lock = lock;
            w.mapping = mapping;
            w.backdrop = backdrop;
            let all = [0, 0, logical.0, logical.1];
            w.crop = dialog.then_some(letterbox::Crop {
                shown: all,
                card: all,
            });
            if let Some(forced) = caption {
                let mut decor = caption::Decor::new(title, forced);
                decor.set_label(caption::menu::bar_label(policy.mode, false));
                decor.fixed = dialog;
                w.decor = Some(decor);
            }
        }
        if let (Some(h), Some(w)) = (&self.state.hang, self.state.win(id)) {
            h.add(id, w.shell.wl_surface(), title, app_id);
        }
        if crate::run::verbose() {
            eprintln!(
                "I/droiduin: window {id}: toplevel app_id={app_id} title=\"{title}\" size={}x{} \
                 min={}x{} logical{}{}",
                logical.0,
                logical.1,
                min.0,
                min.1,
                if maximized { " maximized" } else { "" },
                if dialog { " dialog" } else { "" }
            );
        }
        if crate::run::verbose() {
            eprintln!(
                "I/droiduin: window {id}: size mode {}{}, lock {lock:?}",
                policy.mode.key(),
                if policy.own { "" } else { " (default)" }
            );
        }
        Ok(id)
    }

    /// Locks toplevel `id` to the shape its app's mode gives an activity of `shape` (the
    /// activity being shown, or its new requested orientation). A floating window takes the
    /// new shape at once; a forced one letterboxes. Returns the window's new size when it
    /// changed: as an [`Event::Configure`] too if `notify`, else only returned.
    pub fn set_shape(&mut self, id: WindowId, shape: Shape, notify: bool) -> Option<WindowSize> {
        let w = self.state.win_mut(id)?;
        w.shape = Some(shape);
        if sizing::fixes_orientation(Some(shape)) && w.rotated {
            w.rotated = false;
            let mode = w.policy.mode;
            if let Some(d) = w.decor.as_mut().filter(|_| w.fold.is_none()) {
                d.set_label(caption::menu::bar_label(mode, false));
            }
            self.state.redecorate(id);
        }
        let why = format!("{shape:?}");
        self.relock(id, notify, None, &why)
    }

    /// Shows only `rect` of toplevel `id`'s content (px: x, y, width, height), in a window of
    /// that size the user can't resize, centered where the compositor forces a larger one: a
    /// dialog that is its task's root, while its content, the display the app sees, keeps
    /// its size. `card` (px, in `rect`) is the dialog itself: the window's geometry, or under
    /// Droiduin's title bar all the window shows. `None` shows the whole content again, sized
    /// and locked as before. The content's size doesn't change either way, so the app hears
    /// of nothing.
    pub fn set_crop(&mut self, id: WindowId, rect: Option<([i32; 4], [i32; 4])>) {
        let s = &mut self.state;
        let factor = s.factor;
        let min = dp_to_logical(MIN_DP, factor);
        let Some(w) = s.win_mut(id) else {
            return;
        };
        if !matches!(w.shell, window::Shell::Toplevel(_)) || w.overlay {
            return;
        }
        let size = w.size;
        let scale = u64::from(size.scale_120.max(1));
        // Logical, covering the px rect.
        let logical = |[x, y, rw, rh]: [i32; 4]| {
            let lo = |v: i32| (v.max(0) as u64 * u64::from(SCALE_DENOM) / scale) as u32;
            let hi = |v: i32| (v.max(0) as u64 * u64::from(SCALE_DENOM)).div_ceil(scale) as u32;
            let (l, t) = (lo(x), lo(y));
            let (r, b) = (hi(x + rw.max(1)), hi(y + rh.max(1)));
            [l, t, r.saturating_sub(l).max(1), b.saturating_sub(t).max(1)]
        };
        let crop = rect.map(|(shown, card)| {
            let shown = logical(shown);
            let mut card = logical(card);
            // Inside the shown rect.
            card[0] = card[0].clamp(shown[0], shown[0] + shown[2] - 1);
            card[1] = card[1].clamp(shown[1], shown[1] + shown[3] - 1);
            card[2] = card[2].min(shown[0] + shown[2] - card[0]);
            card[3] = card[3].min(shown[1] + shown[3] - card[1]);
            letterbox::Crop { shown, card }
        });
        if crop == w.crop {
            return;
        }
        w.crop = crop;
        if let Some(d) = &mut w.decor {
            d.fixed = crop.is_some();
        }
        if crate::run::verbose() {
            match crop {
                Some(letterbox::Crop {
                    shown: [x, y, cw, ch],
                    card: [kx, ky, kw, kh],
                }) => eprintln!(
                    "I/droiduin: window {id}: crop {cw}x{ch} at {x},{y}, card {kw}x{kh} at \
                     {kx},{ky} logical"
                ),
                None => eprintln!("I/droiduin: window {id}: crop off"),
            }
        }
        let current = (size.width_logical, size.height_logical);
        let p = w.proposal.unwrap_or(sizing::Proposal {
            size: None,
            forced: false,
            resizing: false,
            chosen: false,
        });
        let lock = sizing::Logical::of(w.lock, |dp| dp_to_logical(dp, factor));
        let fit = match s.crop_rect(id) {
            Some(rect) => sizing::crop(p, current, rect),
            None if p.forced => sizing::fit(lock, p, current, min),
            None => sizing::Fit::Window(lock.relock(current, min).unwrap_or(current)),
        };
        s.apply_hints(id);
        s.redecorate(id);
        s.answer(id, fit);
        if fit.content() != current {
            s.resize_to(id, fit.content(), size.host_scale_120, true);
        }
        self.flush_chrome();
    }

    /// Makes `own` toplevel `id`'s size mode (`None`: the default mode), now and as the
    /// app's stored mode (as the Hub's app page sets it). The window takes its new lock at
    /// once, and the app restarts at it ([`Event::Restart`]) unless nothing changed.
    pub fn set_size_mode(&mut self, id: WindowId, own: Option<settings::SizeMode>) {
        let default = crate::live_settings::with(|s| s.permissions.window_defaults.mode);
        let Some(w) = self.state.win_mut(id) else {
            return;
        };
        let mode = own.unwrap_or(default.unwrap_or(w.policy.defaults.mode));
        if w.policy.mode != mode || w.policy.own != own.is_some() || w.fold.is_some() {
            self.state.events.push_back(Event::Restart { window: id });
        }
        let Some(w) = self.state.win_mut(id) else {
            return;
        };
        // A mode chosen ends the Foldable preview.
        let folded = w.fold.take().is_some();
        if folded {
            self.state.events.push_back(Event::Fold {
                window: id,
                posture: fold::Posture::code(None),
            });
        }
        let Some(w) = self.state.win_mut(id) else {
            return;
        };
        w.policy.mode = mode;
        w.policy.own = own.is_some();
        w.rotated = false;
        if let Some(d) = &mut w.decor {
            d.set_label(caption::menu::bar_label(mode, false));
        }
        self.state.redecorate(id);
        if crate::run::verbose() {
            eprintln!(
                "I/droiduin: window {id}: size mode {}{}",
                mode.key(),
                if own.is_some() { "" } else { " (default)" }
            );
        }
        self.relock(id, true, None, "size menu");
        if let Err(e) = crate::live_settings::set_window_mode(own) {
            eprintln!("E/droiduin: storing the size mode: {e}");
        }
        self.flush_chrome();
    }

    /// Turns toplevel `id` a quarter (the size menu's Rotate): a locked shape turns, a free
    /// floating window swaps its width and height. The app sees a configuration change.
    pub fn rotate(&mut self, id: WindowId) {
        if !self.state.can_rotate(id) {
            return;
        }
        let Some(w) = self.state.win_mut(id) else {
            return;
        };
        let swap = (w.size.height_logical, w.size.width_logical);
        if w.lock == sizing::Lock::Free {
            self.relock(id, true, Some(swap), "rotate");
        } else {
            w.rotated = !w.rotated;
            let (mode, rotated) = (w.policy.mode, w.rotated);
            if let Some(d) = w.decor.as_mut().filter(|_| w.fold.is_none()) {
                d.set_label(caption::menu::bar_label(mode, rotated));
            }
            self.state.redecorate(id);
            self.relock(id, true, None, "rotate");
        }
        self.flush_chrome();
    }

    /// Applies toplevel `id`'s lock (its mode, shown activity and rotation) after one of them
    /// changed; `swap`: a free floating window takes this size instead. Returns the window's
    /// new content size when it changed: as an [`Event::Configure`] too if `notify`.
    fn relock(
        &mut self,
        id: WindowId,
        notify: bool,
        swap: Option<(u32, u32)>,
        why: &str,
    ) -> Option<WindowSize> {
        let s = &mut self.state;
        let factor = s.factor;
        let min = dp_to_logical(MIN_DP, factor);
        let bar = s.decor(id).map_or(0, caption::Decor::bar);
        let w = s.win_mut(id)?;
        let window::Shell::Toplevel(window) = &w.shell else {
            return None;
        };
        let mut lock = sizing::resolve(fold::policy(w.policy, w.fold), w.shape);
        if w.rotated && !sizing::fixes_orientation(w.shape) {
            lock = lock.turned();
        }
        if lock == w.lock && swap.is_none() {
            return None;
        }
        w.lock = lock;
        if crate::run::verbose() {
            eprintln!("I/droiduin: window {id}: lock {lock:?} ({why})");
        }
        if w.crop.is_some() {
            // The window is the dialog's size; the lock applies once it shows it all.
            return None;
        }
        let logical = sizing::Logical::of(lock, |dp| dp_to_logical(dp, factor));
        if !w.mapping {
            set_hints(window, logical.hints(min), bar);
        }
        if !w.configured {
            return None;
        }
        let size = w.size;
        let current = (size.width_logical, size.height_logical);
        let fit = match (w.proposal, swap) {
            (Some(p), _) if p.forced => sizing::fit(logical, p, current, min),
            (_, Some(swapped)) => sizing::Fit::Window(swapped),
            _ => sizing::Fit::Window(logical.relock(current, min).unwrap_or(current)),
        };
        s.answer(id, fit);
        let content = fit.content();
        if content == current {
            self.flush_chrome();
            return None;
        }
        s.resize_to(id, content, size.host_scale_120, notify);
        s.win(id).map(|w| w.size)
    }

    /// Sets an Activity toplevel's title; dialogs and popups have none.
    pub fn set_title(&mut self, id: WindowId, title: &str) -> io::Result<()> {
        let Some(w) = self.state.win_mut(id) else {
            return Err(io::Error::other("no such window"));
        };
        let window::Shell::Toplevel(window) = &w.shell else {
            return Err(io::Error::other("not a toplevel"));
        };
        window.set_title(title);
        if crate::run::verbose() {
            eprintln!("I/droiduin: window {id}: title \"{title}\"");
        }
        if let Some(d) = &mut w.decor {
            d.title = title.to_owned();
            self.state.redecorate(id);
            self.flush_chrome();
        }
        Ok(())
    }

    /// Asks the compositor to minimize Activity toplevel `id` (`xdg_toplevel.set_minimized`),
    /// as the title bar's Minimize button does. A compositor that can't minimize (no such
    /// `wm_capabilities`) would leave it on screen, so the window closes as its Close does:
    /// a task sent to the back leaves the screen on Android, and there is no launcher behind a
    /// desktop window to come back from (as Back on an app's last screen).
    pub fn minimize(&mut self, id: WindowId) -> io::Result<()> {
        let Some(w) = self.state.win(id) else {
            return Err(io::Error::other("no such window"));
        };
        let window::Shell::Toplevel(window) = &w.shell else {
            return Err(io::Error::other("not a toplevel"));
        };
        if !w.minimizable {
            if crate::run::verbose() {
                eprintln!("I/droiduin: window {id}: no minimize here: closing it");
            }
            self.state.close_requested(id);
            return Ok(());
        }
        window.set_minimized();
        if crate::run::verbose() {
            eprintln!("I/droiduin: window {id}: minimize requested");
        }
        Ok(())
    }

    /// Registers a new window with the state and the render thread.
    fn add(
        &mut self,
        shell: window::Shell,
        parent: Option<WindowId>,
        fractional_scale: Option<WpFractionalScaleV1>,
        viewport: Option<WpViewport>,
        logical: (u32, u32),
        host_scale_120: u32,
    ) -> WindowId {
        let s = &mut self.state;
        let id = s.windows.len() as WindowId;
        self.renderer.add_window(Target {
            surface: shell.wl_surface().clone(),
            viewport,
        });
        s.windows.push(Some(Win {
            shell,
            parent,
            fractional_scale,
            size: WindowSize::new(logical.0, logical.1, host_scale_120, s.scaling()),
            scale_known: false,
            configured: false,
            activated: false,
            maximized: false,
            minimizable: true,
            floating: false,
            output: None,
            visibility: Default::default(),
            subsurfaces: Vec::new(),
            idle_inhibitor: None,
            insets: [0; 4],
            content: (0, 0),
            input: true,
            pos: (0, 0),
            opaque: false,
            holes: false,
            policy: sizing::Policy::default(),
            lock: sizing::Lock::Free,
            proposal: None,
            negotiation: sizing::Negotiation::default(),
            chosen: sizing::Chosen::default(),
            letterbox: None,
            crop: None,
            mapping: false,
            shape: None,
            rotated: false,
            fold: None,
            decor: None,
            applied_geometry: None,
            backdrop: None,
            overlay: false,
            overlay_resize: None,
            links: foreign::Links::default(),
        }));
        id
    }

    /// An eventfd that turns readable when another thread read the socket, possibly queueing
    /// events for this one: watch it, drain it with [`Self::drain_wake`], then
    /// [`Self::dispatch_pending`].
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.wake.as_fd()
    }

    /// Clears a [`Self::wake_fd`] signal.
    pub fn drain_wake(&self) {
        let mut buf = [0u8; 8];
        // SAFETY: an 8-byte read from our non-blocking eventfd into a local buffer.
        unsafe { libc::read(self.wake.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    }

    /// The connection, for clients of the same `wl_display` (the app's EGL).
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Sends queued requests. Call before the epoll wait.
    pub fn flush(&self) -> io::Result<()> {
        match self.conn.flush() {
            // ponytail: socket full; the next flush retries. Poll for EPOLLOUT if this shows up.
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            r => r.map_err(io_err),
        }
    }

    pub fn next_event(&mut self) -> Option<Event> {
        loop {
            let e = self.state.events.pop_front()?;
            // The size menu is the display's own: the framework never hears of it.
            if !e.window().is_some_and(|w| self.state.is_menu(w)) {
                return Some(e);
            }
        }
    }

    pub fn size(&self, window: WindowId) -> Option<WindowSize> {
        self.state.win(window).map(|w| w.size)
    }

    /// The density a new window opens at, before the compositor names its scale: what a
    /// window-less process (a service's overlay) lays out at.
    pub fn initial_density(&self) -> f32 {
        WindowSize::new(1, 1, self.state.scale_guess(), self.state.scaling()).density
    }

    /// A recording canvas for the window's next frame at its current pixel size. `None` until
    /// the first configure.
    pub fn begin_frame(&mut self, window: WindowId) -> io::Result<Option<&Canvas>> {
        let Some(w) = self.state.win(window) else {
            return Ok(None);
        };
        if !w.configured {
            return Ok(None);
        }
        let s = w.size;
        self.recording = Some((window, s));
        let bounds = Rect::from_iwh(s.width_px as i32, s.height_px as i32);
        Ok(Some(self.recorder.begin_recording(bounds, false)))
    }

    /// Hands a frame recorded elsewhere (the framework's display list) to the render thread,
    /// like [`Self::present`]. Fails, dropping `picture`, before the window's first configure.
    pub fn submit_picture(
        &mut self,
        window: WindowId,
        picture: Picture,
        damage: &[[i32; 4]],
    ) -> io::Result<()> {
        match self.state.win(window) {
            Some(w) if w.configured => {
                let (size, bars) = self.state.frame_target(window).expect("window exists");
                self.renderer.submit(window, picture, size, bars, damage)
            }
            _ => Err(io::Error::other("window not configured")),
        }
    }

    /// Runs the handlers for events other threads read, queueing [`Event`]s. Call when
    /// [`Self::wake_fd`] is readable and before sleeping. Fails once the connection is gone,
    /// after handling what was read before.
    pub fn dispatch_pending(&mut self) -> io::Result<()> {
        let lost = self.reader.caught_up();
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(io_err)?;
        for event in self.state.toplevels.take().map_err(io_err)? {
            self.state.toplevel_event(event);
        }
        self.state.settle_visibility();
        self.flush_chrome();
        lost.map_or(Ok(()), |e| Err(io_err(e)))
    }

    /// The app has started (its `Application` and first activity created): from now on a
    /// stall counts as not responding after `reader::ANR_AFTER`, not the startup grace, and
    /// only the main thread answers the compositor's pings (`toplevel`).
    pub fn startup_done(&self) {
        self.reader.startup_done();
    }

    /// Logs render-thread frame timings since the last call (stderr).
    pub fn log_render_stats(&self) {
        let s = self.renderer.take_stats();
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1e3;
        if crate::run::verbose() {
            eprintln!(
                "I/droiduin: render thread: {} frames, replay+present avg {:.3} ms, max {:.3} ms, \
                 first frame {:.1} ms after connect",
                s.frames,
                ms(s.total) / s.frames.max(1) as f64,
                ms(s.max),
                s.first_frame.map_or(f64::NAN, ms)
            );
        }
    }

    /// A handle for reading the selection from any thread.
    pub fn selection(&self) -> Selection {
        self.state.clipboard.selection()
    }

    /// Makes `text` (and `html`) the selection, as of the latest input press. Fails without
    /// a seat or `wl_data_device_manager`.
    pub fn set_selection(&mut self, text: String, html: Option<String>) -> io::Result<()> {
        let qh = self.queue.handle();
        let s = &mut self.state;
        s.clipboard.set(&qh, s.input_serial, text, html)
    }

    /// Withdraws the selection if this process owns it.
    pub fn clear_selection(&mut self) {
        let s = &mut self.state;
        s.clipboard.clear(s.input_serial);
    }

    /// Makes window `id` opaque, or translucent again (the default): an opaque window's frames
    /// start from opaque black instead of transparent and it gets a black backdrop, so alpha
    /// left in its pixels never shows the desktop; unless it has `holes` (transparent ones a
    /// subsurface below shows through) its whole surface is its opaque region, so the
    /// compositor skips what is behind it. Takes effect with the next frame.
    pub fn set_opaque(&mut self, id: WindowId, opaque: bool, holes: bool) -> io::Result<()> {
        let w = self
            .state
            .win_mut(id)
            .ok_or_else(|| io::Error::other("no such window"))?;
        if (w.opaque, w.holes) == (opaque, holes) {
            return Ok(());
        }
        if w.opaque != opaque {
            self.renderer.set_opaque(id, opaque);
        }
        (w.opaque, w.holes) = (opaque, holes);
        self.state.apply_opaque_region(id);
        if crate::run::verbose() {
            eprintln!(
                "I/droiduin: window {id}: {}{}",
                if opaque { "opaque" } else { "translucent" },
                if holes { " with holes" } else { "" }
            );
        }
        Ok(())
    }

    /// Shows toplevel `id`'s starting window until the app's first frame, as Android does
    /// while an activity starts: its content area filled with `argb` (opaque), and `picture`
    /// (a splash icon, or a window background drawable at the content's size) centered on it.
    /// Before the first configure, it shows with the window's first buffer.
    pub fn set_starting(&mut self, id: WindowId, argb: u32, picture: Option<Picture>) {
        self.renderer.set_starting(id, argb | 0xff00_0000, picture);
        if let Some(w) = self.state.win(id)
            && w.configured
            && let Some((size, layout)) = self.state.frame_target(id)
        {
            self.renderer.redraw(id, size, layout);
        }
    }

    /// Unmaps toplevel `id`, which the user closed, while its app tears down: the render
    /// thread attaches no buffer (and draws nothing to it again). The window object stays
    /// until the app destroys it; should the app not answer the close, the "not responding"
    /// prompt comes up in a window of its own (`hang`).
    fn hide(&mut self, id: WindowId) {
        // Its size menu, a popup of it, goes with it.
        if let Some(popup) = self
            .state
            .menu
            .as_ref()
            .filter(|m| m.parent == id)
            .map(|m| m.popup)
        {
            self.close_menu(popup);
        }
        if let Some(h) = &self.state.hang {
            h.hide(id);
        }
        self.renderer.hide(id);
    }

    /// Hands the frame from [`Self::begin_frame`] to the render thread with `damage` (px rects
    /// `[x, y, w, h]`, empty = everything). The render thread presents it and requests the next
    /// [`Event::Frame`]. Never blocks: an unstarted earlier frame is replaced.
    pub fn present(&mut self, window: WindowId, damage: &[[i32; 4]]) -> io::Result<()> {
        let Some((id, size)) = self.recording.take() else {
            return Err(io::Error::other("present without begin_frame"));
        };
        let picture = self.recorder.finish_recording_as_picture(None);
        if id != window {
            return Err(io::Error::other("present for a different window"));
        }
        let picture = picture.ok_or_else(|| io::Error::other("empty recording"))?;
        let (size, bars) = self.state.frame_target(window).unwrap_or((size, None));
        self.renderer.submit(window, picture, size, bars, damage)
    }
}

impl State {
    fn win(&self, id: WindowId) -> Option<&Win> {
        self.windows.get(id as usize)?.as_ref()
    }

    fn win_mut(&mut self, id: WindowId) -> Option<&mut Win> {
        self.windows.get_mut(id as usize)?.as_mut()
    }

    fn window_of(&self, surface: &WlSurface) -> Option<WindowId> {
        self.windows
            .iter()
            .position(|w| w.as_ref().is_some_and(|w| w.shell.wl_surface() == surface))
            .map(|i| i as WindowId)
    }

    fn scaling(&self) -> Scaling {
        Scaling {
            factor: self.factor,
            render: self.render,
        }
    }

    /// The compositor scale to assume for a new window until the compositor names its own.
    fn scale_guess(&self) -> u32 {
        let output = &self.output;
        initial_scale_120(
            output
                .outputs()
                .filter_map(|o| output.info(&o))
                .map(|i| i.scale_factor),
        )
    }

    /// A surface with its fractional-scale and viewport objects (when the compositor has
    /// them). Without fractional scales, a viewport only where a render scale needs one.
    fn new_surface(
        &self,
        qh: &QueueHandle<State>,
    ) -> (WlSurface, Option<WpFractionalScaleV1>, Option<WpViewport>) {
        let id = self.windows.len() as WindowId;
        let surface = self.compositor.create_surface(qh);
        match &self.fractional {
            Some((manager, viewporter)) => {
                let scale = manager.get_fractional_scale(&surface, qh, ScaleOf(id));
                let viewport = viewporter.get_viewport(&surface, qh, NoEvents);
                (surface, Some(scale), Some(viewport))
            }
            None => {
                let viewport = self
                    .viewporter
                    .as_ref()
                    .filter(|_| self.render > 1.0)
                    .map(|v| v.get_viewport(&surface, qh, NoEvents));
                (surface, None, viewport)
            }
        }
    }

    /// Applies a scale the compositor named for the window's surface, and to its dialogs,
    /// which follow their parent.
    fn set_scale(&mut self, id: WindowId, scale_120: u32) {
        let Some(w) = self.win_mut(id) else {
            return;
        };
        w.scale_known = true;
        let s = w.size;
        if s.host_scale_120 == scale_120 {
            return;
        }
        if w.overlay {
            self.rescale_overlay(id, scale_120);
            return;
        }
        self.resize(id, (s.width_logical, s.height_logical), scale_120);
        for child in 0..self.windows.len() as WindowId {
            if self.win(child).is_some_and(|c| {
                c.parent == Some(id) && matches!(c.shell, window::Shell::Dialog { .. })
            }) {
                self.set_scale(child, scale_120);
            }
        }
    }

    /// Sets window `id`'s opaque region (its content area while it is opaque without holes,
    /// and its title bar) and shows its black backdrop under the content area while it is
    /// opaque, holes or not (`backdrop`).
    /// Pending state: it lands with the render thread's next commit.
    fn apply_opaque_region(&mut self, id: WindowId) {
        let Some(w) = self.win(id) else {
            return;
        };
        let surface = w.shell.wl_surface();
        let s = w.size;
        let area = w
            .letterbox
            .map_or((s.width_logical, s.height_logical), |l| l.outer);
        let ((x, y), insets) = self.frame_origin(id);
        let opaque_area = w.opaque && !w.holes;
        let backdrop = w
            .opaque
            .then_some([x as i32, y as i32, area.0 as i32, area.1 as i32]);
        let bar = self.decor(id).map_or(0, caption::Decor::bar) as i32;
        match Region::new(&self.compositor) {
            Ok(region) if opaque_area || bar > 0 => {
                let (x, y) = (x as i32, y as i32);
                if opaque_area {
                    region.add(x, y, area.0 as i32, area.1 as i32);
                }
                // The bar, less its rounded corners while floating.
                let r = if insets == [0; 4] {
                    0
                } else {
                    caption::paint::RADIUS.ceil() as i32
                };
                region.add(x, y - bar + r, area.0 as i32, bar - r);
                region.add(x + r, y - bar, area.0 as i32 - 2 * r, r);
                surface.set_opaque_region(Some(region.wl_region()));
            }
            _ => surface.set_opaque_region(None),
        }
        if let Some(b) = self.win_mut(id).and_then(|w| w.backdrop.as_mut()) {
            b.show(backdrop);
        }
    }

    /// Recomputes the window's size after a configure or scale change; `host_scale_120` is
    /// the compositor's scale.
    fn resize(&mut self, id: WindowId, logical: (u32, u32), host_scale_120: u32) {
        self.resize_to(id, logical, host_scale_120, true);
    }

    /// As [`Self::resize`]; the framework hears of it only if `notify`.
    fn resize_to(&mut self, id: WindowId, logical: (u32, u32), host_scale_120: u32, notify: bool) {
        let scaling = self.scaling();
        let Some(w) = self.win_mut(id) else {
            return;
        };
        let size = WindowSize::new(logical.0, logical.1, host_scale_120, scaling);
        let resized = (size.width_logical, size.height_logical)
            != (w.size.width_logical, w.size.height_logical);
        // Letterboxed windows set theirs in `answer`. With holes, only the backdrop changes.
        let region_changed = w.opaque && w.letterbox.is_none() && resized;
        // A window that set its geometry keeps it right, decorated or no longer.
        let framed = w.decor.as_ref().is_some_and(|d| d.drawn) || w.applied_geometry.is_some();
        w.size = size;
        if w.configured && notify {
            let event = Event::Configure {
                window: id,
                size: w.size,
                activated: w.activated,
                maximized: w.maximized,
                floating: w.floating,
            };
            self.events.push_back(event);
        }
        if framed {
            self.apply_frame(id);
            if resized {
                self.redecorate(id);
            }
        } else if region_changed {
            self.apply_opaque_region(id);
        }
        self.place_prompt(id);
    }

    /// Tells the "not responding" prompt (`hang`) where toplevel `id`'s window geometry is.
    fn place_prompt(&self, id: WindowId) {
        let (Some(hang), Some(w)) = (&self.hang, self.win(id)) else {
            return;
        };
        if let (window::Shell::Toplevel(_), Some(g)) = (&w.shell, self.geometry(id)) {
            hang.update(
                id,
                w.size.scale_120,
                g.map(|v| v as i32),
                self.close_button(id),
            );
        }
    }

    /// The user asked to close toplevel `id` (its title bar, the compositor): it disappears
    /// now, while the app tears down ([`Display::hide`]).
    fn close_requested(&mut self, id: WindowId) {
        self.events.push_back(Event::Close { window: id });
        if let Some(h) = &self.hang {
            h.close_requested(id);
        }
        self.pending.push((id, Pending::Hide));
    }

    /// Whether the size menu's Rotate can turn toplevel `id`: the shown activity doesn't fix
    /// its orientation, and the window has a lock to turn or floats.
    fn can_rotate(&self, id: WindowId) -> bool {
        self.win(id).is_some_and(|w| {
            !sizing::fixes_orientation(w.shape)
                && (w.lock != sizing::Lock::Free || !w.proposal.is_some_and(|p| p.forced))
        })
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        factor: i32,
    ) {
        if self.fractional.is_some() {
            return;
        }
        if let Some(id) = self.window_of(surface) {
            self.set_scale(id, factor.max(1) as u32 * SCALE_DENOM);
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, time: u32) {
        if let Some(window) = self.window_of(surface) {
            if let Some(w) = self.win_mut(window) {
                w.negotiation.frame();
                if std::mem::take(&mut w.mapping) {
                    self.apply_hints(window);
                }
            }
            self.activate_at_startup(window);
            self.events.push_back(Event::Frame {
                window,
                time_ms: time,
            });
        }
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if let Some(id) = self.window_of(surface)
            && let Some(w) = self.win_mut(id)
        {
            w.output = Some(output.clone());
            w.visibility.touch();
            self.events.push_back(Event::Outputs);
        }
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if let Some(id) = self.window_of(surface)
            && let Some(w) = self.win_mut(id)
            && w.output.as_ref() == Some(output)
        {
            w.output = None;
        }
        if let Some(id) = self.window_of(surface) {
            self.touch_visibility(id);
        }
    }
}

impl State {
    /// What a toplevel reported (`toplevel`): a close, or a configure, acked here as it is
    /// applied.
    fn toplevel_event(&mut self, event: toplevel::ToplevelEvent) {
        match event {
            toplevel::ToplevelEvent::Close(surface) => {
                if let Some(id) = self.window_of(&surface) {
                    self.close_requested(id);
                }
            }
            toplevel::ToplevelEvent::Configure {
                surface,
                serial,
                configure,
            } => {
                let Some(id) = self.window_of(&surface) else {
                    return;
                };
                if let Some(Win {
                    shell: window::Shell::Toplevel(t),
                    ..
                }) = self.win(id)
                {
                    t.ack(serial);
                }
                self.configure(id, configure);
            }
        }
    }

    fn configure(&mut self, id: WindowId, configure: WindowConfigure) {
        let Some(w) = self.win_mut(id) else {
            return;
        };
        w.minimizable = configure.capabilities.contains(
            smithay_client_toolkit::reexports::csd_frame::WindowManagerCapabilities::MINIMIZE,
        );
        w.visibility.suspended = configure
            .state
            .contains(smithay_client_toolkit::reexports::csd_frame::WindowState::SUSPENDED);
        w.visibility.touch();
        let (scale_known, overlay) = (w.scale_known, w.overlay);
        let guess = (!scale_known).then(|| self.scale_guess());
        if overlay {
            self.configure_overlay(id, &configure, guess);
            return;
        }
        let factor = self.factor;
        let Some(w) = self.win_mut(id) else {
            return;
        };
        let s = w.size;
        let current = (s.width_logical, s.height_logical);
        let client_mode = configure.decoration_mode == DecorationMode::Client;
        self.configure_decor(id, client_mode, configure.state, configure.capabilities);
        // Sizes here are the content area's: the bar takes its height from the window's.
        let bar = self.decor(id).map_or(0, caption::Decor::bar);
        let Some(w) = self.win_mut(id) else {
            return;
        };
        let size = match configure.new_size {
            (None, None) => None,
            (width, height) => Some((
                width.map_or(current.0, |v| v.get()),
                height
                    .map_or(current.1 + bar, |v| v.get())
                    .saturating_sub(bar)
                    .max(1),
            )),
        };
        // Any tiled edge holds the size (`is_tiled` needs all four).
        let held = configure.is_maximized()
            || configure.is_fullscreen()
            || configure.is_tiled_left()
            || configure.is_tiled_right()
            || configure.is_tiled_top()
            || configure.is_tiled_bottom();
        let resizing = configure.is_resizing();
        let insists = !held && w.negotiation.forced(size, resizing);
        let chosen = w.chosen.configure(
            size,
            resizing,
            configure.is_tiled(),
            configure.is_fullscreen(),
        );
        let proposal = sizing::Proposal {
            size,
            forced: held || insists,
            resizing,
            chosen,
        };
        if chosen && !w.proposal.is_some_and(|p| p.chosen) && crate::run::verbose() {
            eprintln!("I/droiduin: window {id}: sized by the user; the content takes it");
        }
        if insists && w.proposal.is_some_and(|p| !p.forced) && crate::run::verbose() {
            eprintln!("I/droiduin: window {id}: the compositor keeps its size; letterboxing");
        }
        w.proposal = Some(proposal);
        let lock = sizing::Logical::of(w.lock, |dp| dp_to_logical(dp, factor));
        let fit = match self.crop_rect(id) {
            Some(rect) => sizing::crop(proposal, current, rect),
            None => sizing::fit(lock, proposal, current, dp_to_logical(MIN_DP, factor)),
        };
        let Some(w) = self.win_mut(id) else {
            return;
        };
        if !w.configured {
            let mode = match (configure.decoration_mode, &w.decor) {
                (DecorationMode::Server, _) => "server",
                (DecorationMode::Client, Some(_)) => "client",
                (DecorationMode::Client, None) => "client (none drawn)",
            };
            if crate::run::verbose() {
                eprintln!("I/droiduin: window {id}: decorations {mode}");
            }
        }
        let bar_was_assumed = !w.configured;
        w.configured = true;
        w.activated = configure.is_activated();
        w.maximized = configure.is_maximized();
        // A size the user chose is worth remembering, held or not.
        w.floating = !proposal.forced || proposal.chosen;
        self.answer(id, fit);
        self.resize(id, fit.content(), guess.unwrap_or(s.host_scale_120));
        if bar_was_assumed {
            // A starting window (or the bar) shows now, before the app's first frame.
            self.moved.push(id);
        }
        if bar_was_assumed || self.win(id).is_some_and(|w| w.crop.is_some()) {
            // The hints assumed the bar that was asked for; a cropped window's size also
            // follows whether the bar is drawn (`crop_rect`).
            self.apply_hints(id);
        }
    }

    /// Sets toplevel `id`'s min and max size: its crop's size, which the user can't change,
    /// else its lock's.
    fn apply_hints(&self, id: WindowId) {
        let bar = self.decor(id).map_or(0, caption::Decor::bar);
        let crop = self.crop_rect(id);
        let Some(w) = self.win(id) else {
            return;
        };
        let window::Shell::Toplevel(window) = &w.shell else {
            return;
        };
        let size = (w.size.width_logical, w.size.height_logical);
        let hints = match crop {
            Some([_, _, cw, ch]) => ((cw, ch), (cw, ch)),
            None if w.mapping => (size, size),
            None => sizing::Logical::of(w.lock, |dp| dp_to_logical(dp, self.factor))
                .hints(dp_to_logical(MIN_DP, self.factor)),
        };
        set_hints(window, hints, bar);
    }
}

impl Dispatch2<WpFractionalScaleV1, State> for ScaleOf {
    fn event(
        &self,
        state: &mut State,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.set_scale(self.0, scale);
        }
    }
}

impl<I: Proxy> Dispatch2<I, State> for NoEvents {
    fn event(&self, _: &mut State, _: &I, _: I::Event, _: &Connection, _: &QueueHandle<State>) {}
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(State);
delegate_dispatch2!(State);

/// Sets a toplevel's min and max size (content sizes, logical; a max of 0 is none), with
/// `bar` (its title bar's height) added to the heights.
fn set_hints(window: &toplevel::Toplevel, (min, max): ((u32, u32), (u32, u32)), bar: u32) {
    window.set_min_size(Some((min.0, min.1 + bar)));
    window.set_max_size((max != (0, 0)).then_some((max.0, max.1 + bar)));
}
