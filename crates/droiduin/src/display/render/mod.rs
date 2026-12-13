//! Render thread: replays recorded frames (Skia `Picture`s) onto each window's GPU surface and
//! presents them, so the main thread (the future Looper) only records.
//!
//! Handoff is one slot per window under a mutex: the main thread overwrites the slot (latest
//! frame wins, it never waits) and the render thread takes it. The render thread also requests
//! the window's next `wl_surface.frame` and applies viewport/buffer scale right before its
//! commit, so surface state always matches the buffer it ships with.
//!
//! Every frame starts from a clear: opaque black for an opaque window ([`Renderer::set_opaque`],
//! an Activity window, as SurfaceFlinger shows black where an opaque app window drew nothing),
//! else transparent (popups with rounded or shadowed edges, translucent Activities).
//! A letterboxed or decorated window ([`Layout`]) has its frame drawn, clipped, at the
//! content's place: letterbox bars are filled with their color around it, and window chrome
//! (Droiduin's title bar and shadow, or its size menu: a [`Look`], set with
//! [`Renderer::set_look`]) is rasterized once per change into images of the surface's parts
//! around the content, which every frame blits. When only the bars or the chrome change,
//! [`Renderer::redraw`] shows the last frame again.
//!
//! Until a window's first frame, a redraw shows its starting window instead
//! ([`Renderer::set_starting`]): a fill color with a picture centered on the content, recorded
//! again at each size, so the window is never empty or see-through while the app starts.
//!
//! A closed toplevel is hidden at once ([`Renderer::hide`]): the render thread, which makes
//! all of the surface's commits, attaches no buffer, which unmaps it (and every subsurface on
//! it), and presents nothing to it again. The window object stays until the app destroys it.
//! The not-responding watchdog hides a window this way too ([`Hider`]), when the main thread
//! does not take the close.
//!
//! Destroyed windows come back as `Retired` protocol objects: the render thread frees the
//! window's backend state (swapchain, EGL surface, shm buffers) first, then drops them, so a
//! surface never goes away under its swapchain. A destroyed window is hidden for good from
//! the moment it is removed: nothing draws it again, neither a redraw still pending nor the
//! GPU backend's takeover, which would make a new swapchain on its destroyed `wl_surface`
//! (a NULL proxy that crashes the driver's WSI).
//!
//! The GPU backends' Skia resource cache follows HWUI's policy ([`cache`]): a budget from the
//! largest window, resources unused for seconds freed while frames keep coming, and everything
//! unlocked freed once rendering has been idle for [`cache::PURGE_AFTER`] (the app stopped
//! drawing, or its windows were hidden or minimized, which stops their frame callbacks).
//! Their compiled shaders outlive the process ([`shaders`]): a file per backend in the app's
//! cache dir, read when the backend is made and written when rendering goes idle or quits.
//!
//! Backends, chosen once on the render thread (`DROIDUIN_RENDERER=vulkan|gl|raster`, else the
//! `droiduin.renderer` setting; default auto = Vulkan, then GL, then raster): [`vulkan`]
//! (Ganesh on `VK_KHR_wayland_surface`), [`gl`] (Ganesh on GLES 3 over EGL/`wl_egl_window`),
//! [`raster`] (`wl_shm`). Auto skips
//! straight to raster when the compositor takes no GPU buffers (no `zwp_linux_dmabuf_v1` or
//! `wl_drm`, e.g. a pixman-rendered headless compositor): there, loading the GPU drivers costs
//! hundreds of ms only to fail at present or land on a software rasterizer. A backend that
//! fails to draw, including when it cannot present to a window's surface, hands over to the
//! next one in the order; raster is always last.
//!
//! A GPU backend is made only once the app's first frame is on screen, on a thread of its own
//! (`droiduin-gpu-init`), and raster presents until then: the starting window and the first
//! frames. Loading the driver takes 100-200 ms (NVIDIA), longer than most apps take to their
//! first frame, and slows the VM's startup when the two overlap: the driver's libraries load
//! under the dynamic loader's lock, which the VM takes for every JDK native it links. Once
//! made, the render thread takes the GPU backend over and draws what the windows show again
//! with it. First frame on screen (headless GPU cage, release, NVIDIA, min of interleaved
//! launches): raster first, calc 231 -> 99 ms (the app's frame was ready at ~110 ms, Vulkan at
//! ~210); the driver loaded after the first frame instead of beside the VM's startup, calc
//! 100 -> 83 ms and Markor 173 -> 154 (the VM's creation 45 -> 27 ms). The GPU backend takes
//! over 120-170 ms after the first frame.

mod cache;
mod gl;
mod raster;
mod shaders;
mod vulkan;

pub(super) use raster::reserve;

use std::{
    ffi::c_void,
    io,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use skia_safe::{Canvas, Color, ConditionallySend, Picture, Sendable, gpu::DirectContext};
use smithay_client_toolkit::{
    compositor::FrameCallbackData, reexports::protocols::wp::viewporter::client::wp_viewport,
    shm::Shm,
};
use wayland_client::{
    Connection, QueueHandle,
    protocol::{wl_shm::WlShm, wl_surface::WlSurface},
};

use crate::{ffmpeg::hwdec, natives::graphics::hardware};

use super::{
    State, WindowId, WindowSize,
    caption::paint::{self, Look},
    import::{Importer, frames},
    metrics::SCALE_DENOM,
    window::Retired,
};

/// How long the render thread waits before retrying a frame that found no free buffer.
const RETRY: Duration = Duration::from_millis(4);

/// One way to put pixels on a window. Three implementations, picked at runtime.
trait Backend {
    /// A canvas over the next buffer of `window` at `width × height` px, cleared to `clear`,
    /// resizing the swapchain if needed. `None`: no buffer is free right now; the frame is
    /// retried shortly.
    fn canvas(
        &mut self,
        window: usize,
        surface: &WlSurface,
        width: i32,
        height: i32,
        clear: Color,
    ) -> io::Result<Option<&Canvas>>;

    /// Finishes the frame from [`Backend::canvas`] and commits it with `damage` (buffer px
    /// `[x, y, w, h]`, empty = everything). `false`: the swapchain went out of date and nothing
    /// was shown; call `canvas` again.
    fn present(
        &mut self,
        window: usize,
        surface: &WlSurface,
        damage: &[[i32; 4]],
    ) -> io::Result<bool>;

    /// Frees the window's state; its surface is about to be destroyed.
    fn remove(&mut self, window: usize);

    /// The Skia GPU context, for the backends that have one.
    fn gpu(&mut self) -> Option<&mut DirectContext> {
        None
    }

    /// The Skia GPU context with what imports decoder pictures into it (`display::import`),
    /// for the backends whose GPU can.
    fn importer(&mut self) -> Option<(&mut DirectContext, Importer<'_>)> {
        None
    }

    /// Readies a backend made on another thread for this one, which draws with it from now.
    fn adopt(&mut self) {}

    /// Writes the shaders compiled since the last call to the backend's shader cache
    /// ([`shaders`]). Rendering is idle or quitting.
    fn save_shaders(&mut self) {}
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Vulkan,
    Gl,
    Raster,
}

/// Backends to try, in order, for a `DROIDUIN_RENDERER` value, given whether the compositor
/// takes GPU buffers. Raster always comes last.
fn order(choice: Option<&str>, gpu_buffers: bool) -> Result<&'static [Kind], ()> {
    match choice {
        None | Some("" | "auto") if gpu_buffers => Ok(&[Kind::Vulkan, Kind::Gl, Kind::Raster]),
        None | Some("" | "auto") => Ok(&[Kind::Raster]),
        Some("vulkan") => Ok(&[Kind::Vulkan, Kind::Raster]),
        Some("gl") => Ok(&[Kind::Gl, Kind::Raster]),
        Some("raster") => Ok(&[Kind::Raster]),
        Some(_) => Err(()),
    }
}

/// Surface objects a window's frames are presented on.
#[derive(Clone)]
pub(super) struct Target {
    pub(super) surface: WlSurface,
    pub(super) viewport: Option<wp_viewport::WpViewport>,
}

/// Render-thread timings, read and reset by the caller.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Stats {
    pub(super) frames: u32,
    pub(super) total: Duration,
    pub(super) max: Duration,
    /// From `Display::connect` to the end of the first present.
    pub(super) first_frame: Option<Duration>,
}

/// Where a frame goes in a buffer it doesn't simply fill. Px rects `[x, y, w, h]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    /// The content's rect.
    pub content: [i32; 4],
    /// Letterbox bars: the area around the content they fill, and their color (ARGB); for a
    /// cropped window, the part of the content shown, and transparent.
    pub bars: Option<([i32; 4], u32)>,
    /// The window has chrome (its [`Look`]): the buffer starts transparent and the chrome is
    /// drawn over the frame.
    pub decorated: bool,
}

struct Slot {
    target: Target,
    frame: Option<Sendable<Picture>>,
    /// Draw the last frame again (the bars moved, or the chrome changed).
    redraw: bool,
    size: Option<WindowSize>,
    layout: Option<Layout>,
    /// The window's chrome, and a count of its changes (the render thread re-records it when
    /// the count moves, so frames don't copy it).
    look: Option<Look>,
    look_gen: u64,
    /// Reused both ways: swapped with the render thread's buffer on take.
    damage: Vec<[i32; 4]>,
    /// Frames start from opaque black instead of transparent.
    opaque: bool,
    /// A new starting window, for the render thread to take: color (ARGB) and picture.
    starting: Option<(u32, Option<Sendable<Picture>>)>,
    /// Hidden for good ([`Renderer::hide`]): no frames.
    hidden: bool,
    /// Destroyed ([`Renderer::remove`], hidden too): its surface goes with its retired
    /// objects, so the render thread never touches it again.
    gone: bool,
}

#[derive(Default)]
struct Queue {
    windows: Vec<Slot>,
    /// Destroyed windows, in destruction order (children before parents).
    retired: Vec<(WindowId, Retired)>,
    quit: bool,
    stats: Stats,
    /// The GPU backend the init thread made, for the render thread to take over.
    gpu: Option<Made>,
    /// HARDWARE bitmaps wait for uploads or read-backs (`graphics::hardware::serve`).
    textures: bool,
}

/// A GPU backend made on the init thread (see [`Ctx::init_gpu`]), and the index in the
/// backend order of the one to try after it.
struct Made(Box<dyn Backend>, usize);

// SAFETY: the init thread never touches the backend once it is in the queue; from then on
// only the render thread uses it. Vulkan handles may be used from any thread when externally
// synchronized, Skia's context is used by one thread at a time, and the GL backend's context
// is current on no thread until `Backend::adopt` makes it current on the render thread.
unsafe impl Send for Made {}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        // A panic on the other thread leaves plain data behind; keep going with it.
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Hides windows for the render thread ([`Renderer::hide`]), from any thread.
pub(super) struct Hider(Arc<Shared>);

impl Hider {
    /// [`Renderer::hide`]; a window that is hidden already stays so.
    pub(super) fn hide(&self, window: WindowId) {
        let mut q = self.0.lock();
        let Some(slot) = q.windows.get_mut(window as usize) else {
            return;
        };
        slot.hidden = true;
        slot.frame = None;
        slot.redraw = false;
        drop(q);
        self.0.wake.notify_one();
    }
}

/// Main-thread handle to the render thread. Dropping it stops and joins the thread.
pub(super) struct Renderer {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Renderer {
    pub(super) fn spawn(
        conn: &Connection,
        shm: &WlShm,
        qh: &QueueHandle<State>,
        gpu_buffers: bool,
    ) -> Renderer {
        let shared = Arc::new(Shared::default());
        let ctx = Ctx {
            gpu_buffers,
            shared: shared.clone(),
            conn: conn.clone(),
            shm: shm.clone(),
            qh: qh.clone(),
            started: Instant::now(),
        };
        let thread = std::thread::Builder::new()
            .name("droiduin-render".into())
            .spawn(move || ctx.run())
            .expect("spawn render thread");
        Renderer {
            shared,
            thread: Some(thread),
        }
    }

    pub(super) fn add_window(&self, target: Target) {
        self.shared.lock().windows.push(Slot {
            target,
            frame: None,
            redraw: false,
            size: None,
            layout: None,
            look: None,
            look_gen: 0,
            damage: Vec::with_capacity(8),
            opaque: false,
            starting: None,
            hidden: false,
            gone: false,
        });
    }

    /// Sets the window's starting window: `argb` (opaque) with `picture` centered on the
    /// content, shown by redraws until its first frame.
    pub(super) fn set_starting(&self, window: WindowId, argb: u32, picture: Option<Picture>) {
        // Nothing else holds a reference to a picture recorded for this.
        let picture = picture.and_then(|p| p.wrap_send().ok());
        self.shared.lock().windows[window as usize].starting = Some((argb, picture));
    }

    /// Whether the window's next frames start from opaque black (else transparent).
    pub(super) fn set_opaque(&self, window: WindowId, opaque: bool) {
        self.shared.lock().windows[window as usize].opaque = opaque;
    }

    /// Drops the window's pending frame, hides it for good and hands its protocol objects
    /// over for teardown.
    pub(super) fn remove(&self, window: WindowId, retired: Retired) {
        let mut q = self.shared.lock();
        let slot = &mut q.windows[window as usize];
        slot.frame = None;
        slot.redraw = false;
        slot.hidden = true;
        slot.gone = true;
        q.retired.push((window, retired));
        drop(q);
        self.shared.wake.notify_one();
    }

    /// Unmaps the window now (a closed toplevel) and draws nothing to it again.
    pub(super) fn hide(&self, window: WindowId) {
        self.hider().hide(window);
    }

    /// A handle that hides windows from another thread (`hang`'s watchdog).
    pub(super) fn hider(&self) -> Hider {
        Hider(self.shared.clone())
    }

    /// Sets the window's chrome; it shows with the next frame or [`Self::redraw`].
    pub(super) fn set_look(&self, window: WindowId, look: Option<Look>) {
        let mut q = self.shared.lock();
        let slot = &mut q.windows[window as usize];
        if slot.look != look {
            slot.look = look;
            slot.look_gen += 1;
        }
    }

    /// Draws the window's last frame again at `size` with `layout` (the letterbox moved or
    /// the chrome changed), unless a newer frame is waiting.
    pub(super) fn redraw(&self, window: WindowId, size: WindowSize, layout: Option<Layout>) {
        let mut q = self.shared.lock();
        let slot = &mut q.windows[window as usize];
        if slot.hidden {
            return;
        }
        slot.size = Some(size);
        slot.layout = layout;
        slot.damage.clear();
        if slot.frame.is_none() {
            slot.redraw = true;
        }
        drop(q);
        self.shared.wake.notify_one();
    }

    /// Hands `picture` to the render thread, replacing a frame it has not started yet. `size`
    /// is the surface's; `layout` places the picture in it.
    pub(super) fn submit(
        &self,
        window: WindowId,
        picture: Picture,
        size: WindowSize,
        layout: Option<Layout>,
        damage: &[[i32; 4]],
    ) -> io::Result<()> {
        // The recorder keeps no reference, so this only fails if the caller kept one.
        let picture = picture
            .wrap_send()
            .map_err(|_| io::Error::other("frame picture is shared"))?;
        let mut q = self.shared.lock();
        let slot = &mut q.windows[window as usize];
        if slot.hidden {
            return Ok(());
        }
        slot.frame = Some(picture);
        slot.redraw = false;
        slot.size = Some(size);
        slot.layout = layout;
        slot.damage.clear();
        if let Some(l) = layout {
            let [x, y, ..] = l.content;
            slot.damage
                .extend(damage.iter().map(|&[dx, dy, w, h]| [dx + x, dy + y, w, h]));
        } else {
            slot.damage.extend_from_slice(damage);
        }
        drop(q);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Render-thread timings since the last call.
    pub(super) fn take_stats(&self) -> Stats {
        let mut q = self.shared.lock();
        let s = q.stats;
        q.stats = Stats {
            first_frame: s.first_frame,
            ..Stats::default()
        };
        s
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.shared.lock().quit = true;
        self.shared.wake.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Everything the render thread owns.
struct Ctx {
    /// The compositor takes dmabufs (or `wl_drm` buffers).
    gpu_buffers: bool,
    shared: Arc<Shared>,
    conn: Connection,
    shm: WlShm,
    qh: QueueHandle<State>,
    started: Instant,
}

/// Render-thread view of a window.
struct Win {
    target: Target,
    /// `(logical w, logical h, scale)` last applied to the surface.
    applied: (u32, u32, u32),
    /// The last frame drawn and its layout, for [`Renderer::redraw`] and to damage everything
    /// when the layout changes.
    last: Option<Picture>,
    layout: Option<Layout>,
    chrome: Chrome,
    /// The starting window (color, centered picture) until the first frame.
    starting: Option<(u32, Option<Picture>)>,
    /// Unmapped ([`Renderer::hide`]).
    hidden: bool,
}

/// A window's chrome on the render thread.
#[derive(Default)]
struct Chrome {
    /// The slot's change count it was taken at, and the look (none: no chrome).
    generation: u64,
    look: Option<Look>,
    /// The buffer size and layout the images were made for, and the images at their places.
    made_for: Option<((u32, u32), Option<Layout>)>,
    parts: Vec<((i32, i32), skia_safe::Image)>,
}

impl Chrome {
    /// The images for a frame of `size` and `layout`, made again when either changed.
    fn parts(
        &mut self,
        size: WindowSize,
        layout: Option<Layout>,
    ) -> &[((i32, i32), skia_safe::Image)] {
        let buffer = (size.width_px, size.height_px);
        if self.made_for != Some((buffer, layout)) {
            self.made_for = Some((buffer, layout));
            self.parts.clear();
            if let (Some(look), Some(l)) = (&self.look, layout) {
                let scale = size.scale_120 as f32 / SCALE_DENOM as f32;
                let area = l.bars.map_or(l.content, |b| b.0);
                let px = (buffer.0 as i32, buffer.1 as i32);
                self.parts = paint::rasterize(look, scale, px, area);
            }
        }
        &self.parts
    }
}

impl Ctx {
    fn run(self) {
        let kinds = self.kinds();
        // Index in `kinds` of the backend to try after the current one.
        let mut next = 0;
        // The GPU backend comes after the app's first frame.
        let mut gpu_pending = false;
        // What decoders may count on for their pictures until the GPU backend is made.
        frames::expect(match kinds[0] {
            Kind::Vulkan => Some(hwdec::Renderer::Vulkan),
            Kind::Gl => Some(hwdec::Renderer::Gl),
            Kind::Raster => None,
        });
        let mut backend = match kinds[0] {
            Kind::Raster => self.select(kinds, &mut next),
            _ => {
                // Raster until the GPU backend is made, after the first frame (`init_gpu`).
                gpu_pending = true;
                next = kinds.len();
                Box::new(raster::Raster::new(Shm::from(self.shm.clone())))
            }
        };
        // The raster backend the GPU one took over from, until the GPU one has drawn.
        let mut bridge: Option<Box<dyn Backend>> = None;
        let mut wins: Vec<Win> = Vec::new();
        let mut damage: Vec<[i32; 4]> = Vec::with_capacity(8);
        let mut retired = Vec::new();
        let mut trace = Trace::from_env();
        // A frame was drawn since the last purge.
        let mut drew = false;
        let mut cache = cache::GpuCache::new();
        loop {
            let (id, frame, size, layout, opaque, look) = {
                let mut q = self.shared.lock();
                loop {
                    for slot in &q.windows[wins.len()..] {
                        wins.push(Win {
                            target: slot.target.clone(),
                            applied: (0, 0, 0),
                            last: None,
                            layout: None,
                            chrome: Chrome::default(),
                            starting: None,
                            hidden: false,
                        });
                    }
                    // Before quitting: the display goes with the last window, often right after
                    // a close hid it, and its windows stay on screen until it is gone.
                    if let Some(i) =
                        (0..wins.len()).find(|&i| q.windows[i].hidden && !wins[i].hidden)
                    {
                        let gone = q.windows[i].gone;
                        drop(q);
                        let win = &mut wins[i];
                        win.hidden = true;
                        win.last = None;
                        // A destroyed window's surface is unmapped by its destruction.
                        if !gone {
                            win.target.surface.attach(None, 0, 0);
                            win.target.surface.commit();
                            let _ = self.conn.flush();
                        }
                        eprintln!("I/droiduin: window {i}: closed: hidden");
                        q = self.shared.lock();
                        continue;
                    }
                    if q.quit {
                        if let Some(t) = trace.take() {
                            t.write();
                        }
                        drop(q.gpu.take());
                        drop(q);
                        backend.save_shaders();
                        // Before the windows' last pictures and the backend go.
                        detach_textures(&mut *backend, true);
                        return;
                    }
                    if let Some(Made(mut gpu, after)) = q.gpu.take() {
                        drop(q);
                        gpu.adopt();
                        bridge = Some(std::mem::replace(&mut backend, gpu));
                        next = after;
                        self.attach_textures(&mut *backend);
                        q = self.shared.lock();
                        // What the windows show is drawn again with the GPU backend.
                        for (slot, win) in q.windows.iter_mut().zip(&wins) {
                            if !slot.hidden
                                && slot.frame.is_none()
                                && (win.last.is_some() || win.starting.is_some())
                            {
                                slot.redraw = true;
                            }
                        }
                        continue;
                    }
                    if q.textures {
                        q.textures = false;
                        drop(q);
                        if let Some(context) = backend.gpu() {
                            hardware::serve(context);
                        }
                        if let Some((context, importer)) = backend.importer() {
                            frames::serve(context, &importer);
                        }
                        q = self.shared.lock();
                        continue;
                    }
                    if !q.retired.is_empty() {
                        std::mem::swap(&mut retired, &mut q.retired);
                        drop(q);
                        for (id, objects) in retired.drain(..) {
                            backend.remove(id as usize);
                            cache.remove(id as usize);
                            drop(objects);
                        }
                        let _ = self.conn.flush();
                        q = self.shared.lock();
                        continue;
                    }
                    if let Some(i) = q
                        .windows
                        .iter()
                        .position(|s| !s.hidden && (s.frame.is_some() || s.redraw))
                    {
                        let slot = &mut q.windows[i];
                        std::mem::swap(&mut damage, &mut slot.damage);
                        slot.redraw = false;
                        let win = &mut wins[i];
                        if let Some((argb, picture)) = slot.starting.take() {
                            win.starting = Some((argb, picture.map(Sendable::into_inner)));
                        }
                        // The frame, and whether it is the starting window.
                        let frame = match slot.frame.take() {
                            Some(f) => {
                                win.starting = None;
                                Some((f.into_inner(), false))
                            }
                            None => win
                                .last
                                .clone()
                                .map(|p| (p, false))
                                .or_else(|| win.starting.as_ref().map(|_| (empty_picture(), true)))
                                // A window of chrome only (the size menu) has no frames.
                                .or_else(|| slot.look.as_ref().map(|_| (empty_picture(), false))),
                        };
                        // The chrome, when it changed since it was last taken.
                        let look = (slot.look_gen != wins[i].chrome.generation)
                            .then(|| (slot.look_gen, slot.look.clone()));
                        break (i, frame, slot.size, slot.layout, slot.opaque, look);
                    }
                    if !drew {
                        q = self.shared.wake.wait(q).unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    let (guard, waited) = self
                        .shared
                        .wake
                        .wait_timeout(q, cache::PURGE_AFTER)
                        .unwrap_or_else(|e| e.into_inner());
                    q = guard;
                    if waited.timed_out() {
                        drop(q);
                        drew = false;
                        cache::purge(&mut *backend);
                        backend.save_shaders();
                        q = self.shared.lock();
                    }
                }
            };
            let (Some((picture, starting)), Some(size)) = (frame, size) else {
                continue;
            };
            let start = Instant::now();
            let start_ns = trace.as_ref().map_or(0, |_| monotonic_ns());
            let win = &mut wins[id];
            let picture = match (&win.starting, starting) {
                (Some((argb, icon)), true) => {
                    let area = layout.map_or((size.width_px as i32, size.height_px as i32), |l| {
                        (l.content[2], l.content[3])
                    });
                    starting_picture(*argb, icon.as_ref(), area)
                }
                _ => picture,
            };
            if win.layout != layout {
                // The bars or chrome moved or came or went: everything changed.
                damage.clear();
                win.layout = layout;
            }
            if let Some((generation, look)) = look {
                win.chrome = Chrome {
                    generation,
                    look,
                    ..Chrome::default()
                };
                damage.clear();
            }
            let mut phases = Phases::default();
            let drawn = loop {
                let drawn = self.draw(
                    &mut *backend,
                    win,
                    id,
                    &picture,
                    size,
                    opaque,
                    &damage,
                    &mut phases,
                );
                match drawn {
                    Ok(drawn) => break drawn,
                    Err(e) if next == kinds.len() => {
                        eprintln!("E/droiduin: raster render failed: {e}");
                        break true;
                    }
                    Err(e) => {
                        eprintln!("W/droiduin: render failed ({e}); trying the next renderer");
                        detach_textures(&mut *backend, false);
                        backend = self.select(kinds, &mut next);
                        self.attach_textures(&mut *backend);
                    }
                }
            };
            if !drawn {
                // Every buffer is still held by the compositor. Put the frame back (unless a
                // newer one replaced it, which then also covers this one's damage) and retry
                // shortly: it may be the last frame of an animation, with nothing after it.
                // ponytail: polls every RETRY; a wl_buffer.release wakeup would need a hook
                // in the main thread's shm pool dispatch.
                let mut q = self.shared.lock();
                let slot = &mut q.windows[id];
                if slot.hidden {
                    // Hidden meanwhile: nothing to retry.
                } else if starting {
                    // Recorded again for the size of the retry.
                    if slot.frame.is_none() {
                        slot.redraw = true;
                    }
                } else if slot.frame.is_none() {
                    if let Ok(picture) = picture.wrap_send() {
                        slot.frame = Some(picture);
                        slot.size = Some(size);
                        slot.layout = layout;
                        std::mem::swap(&mut slot.damage, &mut damage);
                    }
                } else if !slot.damage.is_empty() {
                    // Empty damage means everything; keep it that way.
                    if damage.is_empty() {
                        slot.damage.clear();
                    } else {
                        slot.damage.extend_from_slice(&damage);
                    }
                }
                let _ = self.shared.wake.wait_timeout(q, RETRY);
                continue;
            }
            if gpu_pending && !starting {
                gpu_pending = false;
                self.init_gpu(kinds);
            }
            drew = true;
            // The windows' raster buffers go once the GPU backend has shown a frame.
            drop(bridge.take());
            cache.frame(&mut *backend, id, size.width_px, size.height_px);
            if starting {
                // Not a frame of the app: no stats, and redraws record it again.
                let _ = self.conn.flush();
                continue;
            }
            win.last = Some(picture);
            // The GPU WSIs flush their own commits; the shm path and bare commits need this.
            // The main thread may already be asleep in epoll. A full socket (WouldBlock) is
            // flushed by the main thread's next `Display::flush`.
            let _ = self.conn.flush();
            let took = start.elapsed();
            if let Some(t) = &mut trace {
                t.push(start_ns, took, &phases);
            }
            let mut q = self.shared.lock();
            let s = &mut q.stats;
            s.frames += 1;
            s.total += took;
            s.max = s.max.max(took);
            s.first_frame.get_or_insert_with(|| self.started.elapsed());
        }
    }

    /// Lets HARDWARE bitmaps go to `backend`'s GPU, if it has one: their uploads and
    /// read-backs wake this thread from now on, and the bitmaps waiting are uploaded now.
    fn attach_textures(&self, backend: &mut dyn Backend) {
        let wake = || {
            let shared = self.shared.clone();
            Box::new(move || {
                shared.lock().textures = true;
                shared.wake.notify_one();
            })
        };
        let Some(context) = backend.gpu() else {
            frames::expect(None);
            return;
        };
        hardware::attach(wake());
        hardware::serve(context);
        // Decoder pictures too, where the backend imports them.
        match backend.importer() {
            Some((context, importer)) => {
                frames::attach(importer.renderer(), wake());
                frames::serve(context, &importer);
            }
            None => frames::expect(None),
        }
    }

    /// Backends to try, from `DROIDUIN_RENDERER` (an override), else the
    /// `droiduin.renderer` setting.
    fn kinds(&self) -> &'static [Kind] {
        let env = std::env::var("DROIDUIN_RENDERER")
            .ok()
            .or_else(|| crate::live_settings::renderer().map(str::to_owned));
        let kinds = order(env.as_deref(), self.gpu_buffers).unwrap_or_else(|()| {
            eprintln!("W/droiduin: unknown DROIDUIN_RENDERER={env:?}; using auto");
            order(None, self.gpu_buffers).unwrap()
        });
        if !self.gpu_buffers && kinds == [Kind::Raster] && env.as_deref() != Some("raster") {
            eprintln!("I/droiduin: compositor takes no dmabufs; skipping GPU renderers");
        }
        kinds
    }

    /// Picks the first backend in `kinds[*next..]` that initializes, logs it and moves `next`
    /// past it.
    fn select(&self, kinds: &[Kind], next: &mut usize) -> Box<dyn Backend> {
        let display = self.conn.backend().display_ptr().cast();
        while let Some(&kind) = kinds.get(*next) {
            *next += 1;
            let start = Instant::now();
            let made = match kind {
                Kind::Raster => {
                    let raster = raster::Raster::new(Shm::from(self.shm.clone()));
                    Ok((Box::new(raster) as Box<dyn Backend>, "wl_shm".into()))
                }
                gpu => make_gpu(gpu, display),
            };
            if let Some(mut backend) = made_or_log(kind, start, made) {
                backend.adopt();
                return backend;
            }
        }
        unreachable!("raster always initializes")
    }

    /// Makes the first GPU backend of `kinds` that initializes on a thread of its own (the
    /// driver takes 100-200 ms to load) and hands it to the render thread through the queue.
    /// Started once the first frame is drawn (see the module docs).
    fn init_gpu(&self, kinds: &'static [Kind]) {
        let conn = self.conn.clone();
        let shared = self.shared.clone();
        let spawned = std::thread::Builder::new()
            .name("droiduin-gpu-init".into())
            .spawn(move || {
                // Test hook: a late takeover, for windows that come and go before it.
                if let Some(ms) = std::env::var("DROIDUIN_TEST_GPU_DELAY_MS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                {
                    std::thread::sleep(Duration::from_millis(ms));
                }
                let display = conn.backend().display_ptr().cast();
                for (i, &kind) in kinds.iter().enumerate() {
                    if kind == Kind::Raster {
                        break;
                    }
                    let start = Instant::now();
                    let Some(backend) = made_or_log(kind, start, make_gpu(kind, display)) else {
                        continue;
                    };
                    let mut q = shared.lock();
                    if !q.quit {
                        q.gpu = Some(Made(backend, i + 1));
                        drop(q);
                        shared.wake.notify_one();
                    }
                    // Else dropped here, while the connection is still open.
                    return;
                }
                eprintln!("I/droiduin: renderer Raster on wl_shm (no GPU renderer)");
            });
        if let Err(e) = spawned {
            eprintln!("W/droiduin: no GPU renderer: {e}");
        }
    }

    /// Draws and presents `picture` over an opaque black or transparent clear. `false`: no
    /// buffer was free, nothing was committed.
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &self,
        backend: &mut dyn Backend,
        win: &mut Win,
        id: usize,
        picture: &Picture,
        size: WindowSize,
        opaque: bool,
        damage: &[[i32; 4]],
        phases: &mut Phases,
    ) -> io::Result<bool> {
        let clear = if opaque {
            Color::BLACK
        } else {
            Color::TRANSPARENT
        };
        let layout = win.layout;
        win.chrome.parts(size, layout);
        // Moved out for the frame (`apply` borrows the window), and back after.
        let chrome = std::mem::take(&mut win.chrome.parts);
        let drawn = self.present_frame(
            backend, win, id, picture, size, clear, &chrome, damage, phases,
        );
        win.chrome.parts = chrome;
        drawn
    }

    /// The rest of [`Self::draw`]: the backend's canvas, the frame at its place with
    /// `chrome` over it, and the present.
    #[allow(clippy::too_many_arguments)]
    fn present_frame(
        &self,
        backend: &mut dyn Backend,
        win: &mut Win,
        id: usize,
        picture: &Picture,
        size: WindowSize,
        clear: Color,
        chrome: &[((i32, i32), skia_safe::Image)],
        damage: &[[i32; 4]],
        phases: &mut Phases,
    ) -> io::Result<bool> {
        let (w, h) = (size.width_px as i32, size.height_px as i32);
        let layout = win.layout;
        let rect = |[x, y, w, h]: [i32; 4]| {
            skia_safe::Rect::from_xywh(x as f32, y as f32, w as f32, h as f32)
        };
        // Second pass only after the swapchain went out of date at present.
        for _ in 0..2 {
            let first = match layout {
                Some(l) if l.decorated => Color::TRANSPARENT,
                Some(Layout {
                    bars: Some((_, color)),
                    ..
                }) => Color::new(color),
                _ => clear,
            };
            let t = Instant::now();
            let canvas = backend.canvas(id, &win.target.surface, w, h, first)?;
            phases.acquire += t.elapsed();
            let t = Instant::now();
            let drawn = match canvas {
                Some(canvas) => {
                    match layout {
                        None => {
                            canvas.draw_picture(picture, None, None);
                        }
                        Some(l) => {
                            if l.decorated
                                && let Some((area, color)) = l.bars
                            {
                                canvas.draw_rect(
                                    rect(area),
                                    &skia_safe::Paint::new(
                                        skia_safe::Color4f::from(Color::new(color)),
                                        None,
                                    ),
                                );
                            }
                            let [x, y, ..] = l.content;
                            canvas.save();
                            // A cropped window's content is larger than its area.
                            if let Some((area, _)) = l.bars {
                                canvas.clip_rect(rect(area), None, None);
                            }
                            canvas.clip_rect(rect(l.content), None, None);
                            canvas.clear(clear);
                            canvas.translate((x as f32, y as f32));
                            canvas.draw_picture(picture, None, None);
                            canvas.restore();
                            for ((x, y), image) in chrome {
                                canvas.draw_image(image, (*x as f32, *y as f32), None);
                            }
                        }
                    };
                    true
                }
                None => false,
            };
            phases.draw += t.elapsed();
            if !drawn {
                return Ok(false);
            }
            self.apply(win, size);
            let t = Instant::now();
            let presented = backend.present(id, &win.target.surface, damage)?;
            phases.present += t.elapsed();
            if presented {
                // The one place every backend's present passes: count the frame here so the
                // presented-rate counter (swapcount) does not depend on which backend drew it.
                crate::swapcount::tick();
                return Ok(true);
            }
        }
        Ok(true)
    }

    /// Requests the next frame callback and maps the buffer to the logical size. Pending state:
    /// it lands with the backend's commit.
    fn apply(&self, win: &mut Win, s: WindowSize) {
        let surface = &win.target.surface;
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        let wanted = (s.width_logical, s.height_logical, s.scale_120);
        if win.applied != wanted {
            match &win.target.viewport {
                Some(v) => v.set_destination(s.width_logical as i32, s.height_logical as i32),
                None => surface.set_buffer_scale((s.scale_120 / SCALE_DENOM) as i32),
            }
            win.applied = wanted;
        }
    }
}

/// Where a frame's render-thread time went: getting the buffer (a swapchain acquire), drawing
/// the frame's picture into it (Skia records GPU ops), and finishing it (flush, submit, present).
#[derive(Default)]
struct Phases {
    acquire: Duration,
    draw: Duration,
    present: Duration,
}

/// Per-frame render-thread timings for benchmarks, on when `DROIDUIN_FRAMESTATS` names an
/// output file: one `r <start ns> <duration ns> <acquire ns> <draw ns> <present ns>` line per
/// frame (CLOCK_MONOTONIC, the clock of the framework's own frame record; [`Phases`]), written
/// when the thread quits.
struct Trace {
    path: std::ffi::OsString,
    frames: Vec<[u64; 5]>,
}

impl Trace {
    const CAPACITY: usize = 1 << 15;

    fn from_env() -> Option<Trace> {
        let path = std::env::var_os("DROIDUIN_FRAMESTATS")?;
        Some(Trace {
            path,
            frames: Vec::with_capacity(Self::CAPACITY),
        })
    }

    fn push(&mut self, start_ns: u64, took: Duration, p: &Phases) {
        if self.frames.len() < Self::CAPACITY {
            let ns = |d: Duration| d.as_nanos() as u64;
            self.frames
                .push([start_ns, ns(took), ns(p.acquire), ns(p.draw), ns(p.present)]);
        }
    }

    fn write(self) {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(self.frames.len() * 32);
        for [start, took, acquire, draw, present] in &self.frames {
            let _ = writeln!(out, "r {start} {took} {acquire} {draw} {present}");
        }
        if let Err(e) = std::fs::write(&self.path, out) {
            eprintln!("W/droiduin: framestats: {e}");
        }
    }
}

/// Before `backend`'s GPU context goes: HARDWARE bitmaps get their pixels back and imported
/// decoder pictures are freed.
fn detach_textures(backend: &mut dyn Backend, quitting: bool) {
    if let Some(context) = backend.gpu() {
        hardware::detach(context);
    }
    if let Some((context, importer)) = backend.importer() {
        frames::detach(context, &importer, quitting);
    }
}

/// Makes GPU backend `kind` for `display` (`wl_display*`).
fn make_gpu(kind: Kind, display: *mut c_void) -> Result<(Box<dyn Backend>, String), String> {
    match kind {
        Kind::Vulkan => vulkan::Vulkan::new(display).map(|(b, d)| (Box::new(b) as _, d)),
        Kind::Gl => gl::Gl::new(display).map(|(b, d)| (Box::new(b) as _, d)),
        Kind::Raster => unreachable!("raster is no GPU backend"),
    }
}

/// The backend, logged with how long it took to make (since `start`), or `None` with the
/// error logged.
fn made_or_log(
    kind: Kind,
    start: Instant,
    made: Result<(Box<dyn Backend>, String), String>,
) -> Option<Box<dyn Backend>> {
    match made {
        Ok((backend, device)) => {
            eprintln!(
                "I/droiduin: renderer {kind:?} on {device} (init {:.1} ms)",
                start.elapsed().as_secs_f64() * 1e3
            );
            Some(backend)
        }
        Err(e) => {
            eprintln!("W/droiduin: renderer {kind:?} unavailable: {e}");
            None
        }
    }
}

/// An empty frame, for windows that only show chrome.
/// A starting window of `w`×`h` px: `argb` with `icon` (its cull rect) centered on it.
fn starting_picture(argb: u32, icon: Option<&Picture>, (w, h): (i32, i32)) -> Picture {
    let mut rec = skia_safe::PictureRecorder::new();
    let canvas = rec.begin_recording(skia_safe::Rect::from_iwh(w, h), false);
    canvas.clear(Color::new(argb));
    if let Some(icon) = icon {
        let c = icon.cull_rect();
        canvas.translate((
            ((w as f32 - c.width()) / 2.0 - c.left).round(),
            ((h as f32 - c.height()) / 2.0 - c.top).round(),
        ));
        canvas.draw_picture(icon, None, None);
    }
    rec.finish_recording_as_picture(None)
        .expect("a recording is a picture")
}

fn empty_picture() -> Picture {
    let mut rec = skia_safe::PictureRecorder::new();
    rec.begin_recording(skia_safe::Rect::from_wh(1.0, 1.0), false);
    rec.finish_recording_as_picture(None)
        .expect("an empty recording is a picture")
}

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid out pointer; CLOCK_MONOTONIC always exists on Linux.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_tries_vulkan_then_gl_then_raster() {
        let auto = [Kind::Vulkan, Kind::Gl, Kind::Raster];
        assert_eq!(order(None, true), Ok(&auto[..]));
        assert_eq!(order(Some(""), true), Ok(&auto[..]));
        assert_eq!(order(Some("auto"), true), Ok(&auto[..]));
    }

    #[test]
    fn auto_without_gpu_buffers_is_raster_only() {
        assert_eq!(order(None, false), Ok(&[Kind::Raster][..]));
        assert_eq!(order(Some("auto"), false), Ok(&[Kind::Raster][..]));
        // An explicit choice is still honored.
        assert_eq!(order(Some("gl"), false), Ok(&[Kind::Gl, Kind::Raster][..]));
    }

    #[test]
    fn forced_backend_keeps_raster_as_last_resort() {
        assert_eq!(
            order(Some("vulkan"), true),
            Ok(&[Kind::Vulkan, Kind::Raster][..])
        );
        assert_eq!(order(Some("gl"), true), Ok(&[Kind::Gl, Kind::Raster][..]));
        assert_eq!(order(Some("raster"), true), Ok(&[Kind::Raster][..]));
        assert_eq!(order(Some("metal"), true), Err(()));
    }
}
