//! SurfaceView and SurfaceControl surfaces: one `wl_subsurface` per Android `Surface`, placed in its window's
//! surface, that an app thread fills without going through the main thread or the render
//! thread: a software canvas replayed into `wl_shm` buffers ([`Subsurface::post`]), or the
//! app's own EGL through a `wl_egl_window` ([`Subsurface::egl_window`]). Its input region is
//! empty: on Android these surfaces take no input, so pointer and touch over one placed above
//! its window go to the window, at that position.
//!
//! Threads: the main thread creates, places and unmaps a subsurface through [`Display`]
//! (position and stacking are parent state, so they land with the window's next frame, which
//! also moves the transparent hole a below-parent surface shows through). Producers commit the
//! child surface from any thread; the subsurface is desynchronized, so their commits show
//! right away. Each subsurface has its own event queue for its buffer releases and frame
//! callbacks, dispatched by the producing thread under the subsurface's lock. Reading the
//! socket there may queue events for the main thread's queue without leaving the fd readable,
//! so every such read also signals the display's wake eventfd ([`Display::wake_fd`]), which
//! the main Looper watches.
//!
//! Pacing ([`Pacing`]): a stream producer (camera, decoder) never waits for the display: it
//! commits each frame at once, and a frame the compositor has not shown yet is simply replaced
//! by the next one, as a mailbox (Android's BufferQueue drops queued frames for them, it never
//! makes a camera or decoder wait). A drawing loop (lockCanvas, EGL swaps at swap interval
//! one) waits for the frame callback of its previous commit, the Wayland counterpart of
//! `dequeueBuffer` blocking, but at most [`FRAME_TIMEOUT`]: a covered or scrolled-out
//! surface (no frame callbacks) still ticks at about the display rate instead of stalling. In
//! a hidden window (`visibility`) the wait is [`HIDDEN_FRAME_TIMEOUT`] instead: nothing is
//! shown, so a drawing loop slows to about one frame a second rather than drawing at the
//! display rate in the background, until the window's Activity stops and the framework
//! destroys the surface, as Android does; the frame callback that comes once the window shows
//! again ends the wait at once. A destroyed surface is Android's abandoned one: frames posted
//! to it are dropped, its software buffers go at once, and EGL swaps on it fail.
//! Buffers are never written while the compositor holds them (`wl_buffer.release`); a stream
//! frame with no free buffer is dropped.
//!
//! Sizes: producers draw at the buffer size (the view's size in px, or
//! `SurfaceHolder.setFixedSize`); `wp_viewport` maps the buffer to the view's size in logical
//! units, else the integer buffer scale is used. A decoder's pictures are committed at their
//! own size where there is a viewport ([`Subsurface::post_pixels`]), so the compositor scales
//! them. Headless subsurfaces have no protocol objects:
//! software frames go to a heap buffer and EGL uses a pbuffer, each swap read back into it;
//! their placement is kept ([`Subsurface::placement`]) so a window snapshot can composite
//! them.
//!
//! A decoder's GPU pictures are attached as they are ([`Subsurface::post_dmabuf`],
//! `dmabuf.rs`) where the compositor takes them, with no copy and no conversion here.
//!
//! A SurfaceTexture's surface ([`Subsurface::texture`]) is headless too, with a consumer: the
//! TextureView drawing it. Its frames count up ([`Subsurface::frames`]), EGL swaps read the
//! pbuffer back into the heap buffer ([`Subsurface::store_frame`]), and the consumer copies
//! the latest frame out ([`Subsurface::read_frame`]).
//!
//! Clipping: Wayland does not clip a subsurface to its parent; the window grows to the
//! subsurface's bounds instead. A placement carries the view's visible part in the window
//! ([`SubPlacement::clip`]), and the subsurface shows only that: placed at it, sized to it,
//! and with the matching part of the buffer as the `wp_viewport` source ([`Crop`]). The source
//! must lie inside the attached buffer (a protocol error otherwise), so it is set against the
//! size of the buffer actually committed: by producers right before their commits (under the
//! lock, which an EGL swap holds throughout), and by the main thread, which commits the child
//! itself so a static frame follows scrolling. A fully clipped surface loses its role
//! (unmapped) until it shows again. Vulkan presents buffers this code never sees, so those
//! surfaces are not cropped ([`Subsurface::set_foreign`]).
//!
//! SurfaceControl layers: a layer's surface is made with no role from any thread
//! ([`SurfaceFactory`]), so producers draw into it while the layer is offscreen; the first
//! placement in a window makes it a subsurface there (moving to another window remakes the
//! role). Their alpha goes through `wp_alpha_modifier_v1` where the compositor has it, and the
//! framework stacks a window's subsurfaces in its layer order around the window surface
//! ([`Display::restack_subsurfaces`]).
//!
//! Spec: wayland.xml (`wl_subcompositor`, `wl_subsurface`, `wl_shm`), viewporter.xml,
//! alpha-modifier-v1.xml, linux-dmabuf-v1.xml, color-representation-v1.xml.

use std::{
    ffi::c_void,
    io,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
    ptr::NonNull,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use skia_safe::{AlphaType, ColorType, Contains, IRect, ISize, ImageInfo, Picture, surfaces};

use crate::natives::graphics::surface_props;
use smithay_client_toolkit::{
    compositor::Region,
    reexports::protocols::wp::{
        alpha_modifier::v1::client::{
            wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1,
            wp_alpha_modifier_v1::WpAlphaModifierV1,
        },
        color_representation::v1::client::wp_color_representation_surface_v1::WpColorRepresentationSurfaceV1,
        linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
        viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::WaylandError,
    delegate_noop,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_region::WlRegion,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_subsurface::WlSubsurface,
        wl_surface::WlSurface,
    },
};
use wayland_egl::WlEglSurface;

use super::{
    Display, NoEvents, WindowId,
    dmabuf::{self, Hold, Posted},
    import::frames::Frame,
    metrics::{SCALE_DENOM, px_to_logical},
    reader,
    window::px_to_logical_signed,
};

/// Longest wait for the previous commit's frame callback, or for a buffer the compositor still
/// holds: one 60 Hz frame and some slack.
const FRAME_TIMEOUT: Duration = Duration::from_millis(20);
/// The same wait in a hidden window; also how often a TextureView's producer may swap while
/// every window of the app is hidden.
const HIDDEN_FRAME_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest wait for the compositor's answer to a new dmabuf buffer.
const CREATE_TIMEOUT: Duration = Duration::from_millis(500);
/// Every toplevel of the app is hidden (`visibility`): TextureView producers, whose surfaces
/// belong to no window here, slow down too.
static APP_HIDDEN: AtomicBool = AtomicBool::new(false);
/// The one shown, one committed but not yet taken, and one to draw into.
const BUFFERS: usize = 3;
/// No presentation time set for the next frame.
pub const NO_TIMESTAMP: i64 = i64::MIN;
/// [`Subsurface::window`] of a surface placed in no window yet.
const NO_WINDOW: u32 = u32::MAX;
/// The alpha multiplier of a fully opaque surface (`wp_alpha_modifier_surface_v1`).
const OPAQUE_ALPHA: u32 = u32::MAX;
/// A translucent layer was shown opaque for want of `wp_alpha_modifier_v1`; logged once.
static NO_ALPHA_LOGGED: AtomicBool = AtomicBool::new(false);

/// How a software producer's commits follow the display.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pacing {
    /// A stream (camera, decoder): never waits for the display; a newer frame replaces one
    /// not shown yet.
    Mailbox,
    /// A drawing loop (lockCanvas): waits for the previous frame's callback, at most
    /// [`FRAME_TIMEOUT`].
    Display,
}

/// An Android `Surface` backed by a subsurface (or, headless, by nothing). Shared by the main
/// thread and the producing thread.
pub struct Subsurface {
    wl: Option<Wl>,
    /// Buffer size producers draw at, px: `width << 32 | height`.
    size: AtomicU64,
    /// Unmapped by the main thread: producers draw nothing more.
    dead: AtomicBool,
    /// Its window is hidden: frame waits use [`HIDDEN_FRAME_TIMEOUT`].
    hidden: AtomicBool,
    /// Last stacking applied: 0 none, 1 above the parent, 2 below.
    z: AtomicU8,
    /// The window whose surface its role is a subsurface of, [`NO_WINDOW`] before the first
    /// placement of a detached surface ([`SurfaceFactory`]).
    window: AtomicU32,
    /// A producer commits buffers this code does not see (Vulkan): never cropped.
    foreign: AtomicBool,
    /// Last opacity placed ([`SubPlacement::opaque`]): EGL window surfaces present without
    /// alpha and shm buffers are XRGB when set.
    opaque: AtomicBool,
    /// A SurfaceTexture's surface: EGL frames are read back into the heap buffer.
    texture: bool,
    /// Headless EGL swaps wait out a display frame; off for a consumer that takes every
    /// frame (a MediaCodec input Surface).
    paced: AtomicBool,
    /// Frames stored so far (texture surfaces).
    frames: AtomicU64,
    /// A view draws a texture surface's frames with the window renderer
    /// ([`Subsurface::set_drawn`]).
    drawn: AtomicBool,
    /// An app's GLES latches a texture surface's frames ([`Subsurface::set_latched`]).
    latched: AtomicBool,
    /// The next frame's presentation time, ns (`eglPresentationTimeANDROID`), or
    /// [`NO_TIMESTAMP`].
    timestamp: AtomicI64,
    /// Headless: where the view put it, until unmapped.
    placed: Mutex<Option<SubPlacement>>,
    io: Mutex<Io>,
}

struct Wl {
    conn: Connection,
    surface: WlSurface,
    /// Main thread only; destroyed when the surface is unmapped.
    role: Mutex<Option<WlSubsurface>>,
    viewport: Option<WpViewport>,
    /// The compositor's per-surface alpha (`wp_alpha_modifier_v1`), when it has one.
    alpha: Option<WpAlphaModifierSurfaceV1>,
    shm: WlShm,
    qh: QueueHandle<Events>,
    wake: Arc<OwnedFd>,
}

/// Producer state, under the subsurface's lock.
struct Io {
    /// Some iff the subsurface has protocol objects.
    queue: Option<EventQueue<Events>>,
    events: Events,
    pixels: Option<Pixels>,
    egl: Option<WlEglSurface>,
    crop: Crop,
    /// The alpha multiplier last sent ([`OPAQUE_ALPHA`] until one is).
    alpha: u32,
    /// A texture surface's latest frame while it is a decoder's picture on the GPU
    /// ([`Subsurface::post_frame`]), and whether `pixels` holds a copy of it.
    gpu: Option<(Arc<Frame>, bool)>,
}

/// The part of the buffer a clipped surface shows: set by the main thread, sent as the
/// `wp_viewport` source against each committed buffer's size.
#[derive(Default)]
struct Crop {
    /// The visible part of the view relative to its rect (x, y, width, height px), and the
    /// rect's size; `None` shows the whole buffer.
    part: Option<([i32; 4], (i32, i32))>,
    /// Size of the buffer last committed; `None` before the first commit.
    buffer: Option<(i32, i32)>,
    /// The source last sent, wl_fixed units (1/256); `None` unset.
    sent: Option<[i32; 4]>,
}

impl Crop {
    /// The source rect for a buffer of `size`, in wl_fixed units, inside the buffer.
    fn source(&self, size: (i32, i32)) -> Option<[i32; 4]> {
        let ([x, y, w, h], (rw, rh)) = self.part?;
        // An empty buffer (a surface not sized yet) has no source to cut: show it whole.
        if size.0 <= 0 || size.1 <= 0 {
            return None;
        }
        // In whole wl_fixed steps, at least one, kept inside the buffer: rounding never puts it
        // past the buffer's edge (a protocol error).
        let axis = |v: i32, len: i32, full: i32, buffer: i32| {
            let fixed = |v: i32| (v as i64 * buffer as i64 * 256 / full.max(1) as i64) as i32;
            let len = fixed(len).clamp(1, buffer * 256);
            (fixed(v).clamp(0, buffer * 256 - len), len)
        };
        let (sx, sw) = axis(x, w, rw, size.0);
        let (sy, sh) = axis(y, h, rh, size.1);
        Some([sx, sy, sw, sh])
    }

    /// Sends the source for a buffer of `size` about to be (or already) committed, if it
    /// changed.
    fn apply(&mut self, viewport: Option<&WpViewport>, size: (i32, i32)) {
        let Some(v) = viewport else {
            return;
        };
        let want = self.source(size);
        if want != self.sent {
            let [x, y, w, h] = want.map_or([-1.0; 4], |s| s.map(|v| v as f64 / 256.0));
            v.set_source(x, y, w, h);
            self.sent = want;
        }
    }
}

/// What the subsurface's event queue reports.
#[derive(Default)]
struct Events {
    /// A commit's frame callback has not fired yet.
    frame_pending: bool,
    /// The compositor holds the shm buffer.
    busy: [bool; BUFFERS],
    /// The buffers of GPU pictures ([`Subsurface::post_dmabuf`]).
    dma: dmabuf::Buffers,
}

/// Software frame storage.
enum Pixels {
    Shm(Box<ShmBuffers>),
    /// Headless: one buffer that keeps the last frame.
    Heap {
        data: Vec<u8>,
        size: (i32, i32),
    },
}

struct ShmBuffers {
    pool: WlShmPool,
    buffers: [WlBuffer; BUFFERS],
    map: NonNull<u8>,
    len: usize,
    size: (i32, i32),
    /// XRGB (opaque surface) rather than ARGB.
    opaque: bool,
    /// The buffer of the last commit.
    front: Option<usize>,
}

// SAFETY: `map` is a private shared mapping only touched under the subsurface's lock.
unsafe impl Send for ShmBuffers {}

impl Drop for ShmBuffers {
    fn drop(&mut self) {
        for b in &self.buffers {
            b.destroy();
        }
        self.pool.destroy();
        // SAFETY: `map` is the live mapping of `len` bytes made in `ShmBuffers::new`.
        unsafe { libc::munmap(self.map.as_ptr().cast(), self.len) };
    }
}

impl ShmBuffers {
    fn new(
        shm: &WlShm,
        qh: &QueueHandle<Events>,
        size: (i32, i32),
        opaque: bool,
    ) -> io::Result<ShmBuffers> {
        let format = if opaque {
            wl_shm::Format::Xrgb8888
        } else {
            wl_shm::Format::Argb8888
        };
        let stride = size.0 as usize * 4;
        let one = stride * size.1 as usize;
        let len = one * BUFFERS;
        // SAFETY: plain syscalls on a fd we own; the mapping is checked before use.
        let (fd, map) = unsafe {
            let raw = libc::memfd_create(c"droiduin-surface".as_ptr(), libc::MFD_CLOEXEC);
            if raw < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(raw);
            if libc::ftruncate(raw, len as libc::off_t) < 0 {
                return Err(io::Error::last_os_error());
            }
            let map = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                raw,
                0,
            );
            if map == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            (fd, NonNull::new_unchecked(map.cast::<u8>()))
        };
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buffers = std::array::from_fn(|i| {
            pool.create_buffer(
                (i * one) as i32,
                size.0,
                size.1,
                stride as i32,
                format,
                qh,
                i,
            )
        });
        Ok(ShmBuffers {
            pool,
            buffers,
            map,
            len,
            size,
            opaque,
            front: None,
        })
    }

    fn pixels(&mut self, i: usize) -> &mut [u8] {
        let one = self.len / BUFFERS;
        // SAFETY: buffer `i` is bytes `[i * one, (i + 1) * one)` of the live mapping, and
        // `&mut self` makes this the only reference.
        unsafe { std::slice::from_raw_parts_mut(self.map.as_ptr().add(i * one), one) }
    }
}

impl Subsurface {
    /// Whether `surface` is this subsurface's Wayland surface (input diagnostics).
    pub(super) fn is(&self, surface: &WlSurface) -> bool {
        self.wl.as_ref().is_some_and(|wl| wl.surface == *surface)
    }

    /// A surface with nothing on screen: software frames go to memory and EGL uses pbuffers.
    pub fn headless(width: u32, height: u32) -> Arc<Subsurface> {
        Self::offscreen(width, height, false)
    }

    /// A SurfaceTexture's surface: headless, its frames read by a consumer.
    pub fn texture(width: u32, height: u32) -> Arc<Subsurface> {
        Self::offscreen(width, height, true)
    }

    fn offscreen(width: u32, height: u32, texture: bool) -> Arc<Subsurface> {
        let s = Subsurface {
            wl: None,
            size: AtomicU64::new(0),
            dead: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
            z: AtomicU8::new(0),
            window: AtomicU32::new(NO_WINDOW),
            foreign: AtomicBool::new(false),
            opaque: AtomicBool::new(false),
            texture,
            paced: AtomicBool::new(true),
            frames: AtomicU64::new(0),
            drawn: AtomicBool::new(false),
            latched: AtomicBool::new(false),
            timestamp: AtomicI64::new(NO_TIMESTAMP),
            placed: Mutex::new(None),
            io: Mutex::new(Io {
                queue: None,
                events: Events::default(),
                pixels: None,
                egl: None,
                crop: Crop::default(),
                alpha: OPAQUE_ALPHA,
                gpu: None,
            }),
        };
        s.set_size(width, height);
        Arc::new(s)
    }

    /// A producer outside this code (Vulkan) commits to the surface: it is never cropped.
    pub fn set_foreign(&self) {
        self.foreign.store(true, Ordering::Release);
    }

    pub fn is_headless(&self) -> bool {
        self.wl.is_none()
    }

    pub fn is_texture(&self) -> bool {
        self.texture
    }

    /// The surface was last placed opaque ([`SubPlacement::opaque`]).
    pub fn is_opaque(&self) -> bool {
        self.opaque.load(Ordering::Acquire)
    }

    /// Frames posted or stored so far.
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Acquire)
    }

    /// Its window was hidden or shown again: frame waits are long while hidden.
    pub(super) fn set_hidden(&self, hidden: bool) {
        self.hidden.store(hidden, Ordering::Release);
    }

    /// Every toplevel of the app is hidden, or not any more.
    pub(super) fn set_app_hidden(hidden: bool) {
        APP_HIDDEN.store(hidden, Ordering::Release);
    }

    /// The time between frames of a producer paced to `visible` while its frames show:
    /// [`HIDDEN_FRAME_TIMEOUT`] while nothing shows them.
    pub fn frame_interval(&self, visible: Duration) -> Duration {
        if self.is_hidden() {
            HIDDEN_FRAME_TIMEOUT
        } else {
            visible
        }
    }

    /// Whether nothing shows this surface's frames: its window is hidden, or for a
    /// TextureView's surface, every window of the app.
    fn is_hidden(&self) -> bool {
        self.hidden.load(Ordering::Acquire) || (self.texture && APP_HIDDEN.load(Ordering::Acquire))
    }

    /// Whether headless EGL swaps are paced to the display rate.
    pub fn is_paced(&self) -> bool {
        self.paced.load(Ordering::Acquire)
    }

    pub fn set_paced(&self, paced: bool) {
        self.paced.store(paced, Ordering::Release);
    }

    /// Sets the presentation time (ns) of the next frame.
    pub fn set_timestamp(&self, ns: i64) {
        self.timestamp.store(ns, Ordering::Release);
    }

    /// Takes the presentation time set for the frame just produced, [`NO_TIMESTAMP`] if none.
    pub fn take_timestamp(&self) -> i64 {
        self.timestamp.swap(NO_TIMESTAMP, Ordering::AcqRel)
    }

    /// Stores a `width` x `height` frame into the heap buffer: `fill` writes it as BGRA
    /// premultiplied rows, top first, and returns whether it did. Headless surfaces only.
    pub fn store_frame(&self, width: i32, height: i32, fill: impl FnOnce(&mut [u8]) -> bool) {
        if self.wl.is_some() || width <= 0 || height <= 0 {
            return;
        }
        let mut io = self.lock();
        let data = heap(&mut io.pixels, (width, height));
        if fill(data) {
            io.gpu = None;
            self.frames.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Makes `frame`, a decoder's picture its consumer's GPU API has imported, the latest
    /// frame: held until the next one, drawn as it is by a view or sampled as it is by an
    /// app's GLES ([`Subsurface::gpu_frame`]) and converted only for a consumer that reads
    /// pixels ([`Subsurface::read_frame`]).
    /// Headless surfaces only (false otherwise).
    pub fn post_frame(&self, frame: Arc<Frame>) -> bool {
        if self.wl.is_some() {
            return false;
        }
        // The frame it replaces goes outside the lock.
        let old = self.lock().gpu.replace((frame, false));
        self.frames.fetch_add(1, Ordering::AcqRel);
        drop(old);
        true
    }

    /// The latest frame when it is a decoder's picture on the GPU, and the frame count.
    pub fn gpu_frame(&self) -> Option<(Arc<Frame>, u64)> {
        let io = self.lock();
        let (frame, _) = io.gpu.as_ref()?;
        Some((frame.clone(), self.frames()))
    }

    /// Drops the latest frame (`SurfaceTexture.releaseTexImage`): a picture on the GPU goes
    /// back to its decoder, and readers see nothing until the next frame.
    pub fn release_frame(&self) {
        let mut io = self.lock();
        let old = io.gpu.take();
        if self.wl.is_none() {
            io.pixels = None;
        }
        drop(io);
        drop(old);
    }

    /// The size of the last frame of a headless surface; `None` before the first.
    pub fn frame_size(&self) -> Option<(i32, i32)> {
        let io = self.lock();
        match (&io.gpu, &io.pixels) {
            (Some((frame, _)), _) => {
                let (w, h) = frame.size();
                Some((w as i32, h as i32))
            }
            (None, Some(Pixels::Heap { size, .. })) => Some(*size),
            _ => None,
        }
    }

    /// Runs `f` on the last frame of a headless surface (BGRA premultiplied rows, its size)
    /// and the frame count; `None` before the first frame. A picture on the GPU is copied
    /// into system memory for it, once.
    pub fn read_frame<R>(&self, f: impl FnOnce(&[u8], (i32, i32), u64) -> R) -> Option<R> {
        let mut io = self.lock();
        let io = &mut *io;
        if let Some((frame, copied)) = &mut io.gpu
            && !*copied
        {
            let (w, h) = frame.size();
            let data = heap(&mut io.pixels, (w as i32, h as i32));
            if !frame.read(data) {
                // Unreadable: black rather than whatever the buffer held.
                for px in data.as_chunks_mut::<4>().0 {
                    *px = [0, 0, 0, 0xff];
                }
            }
            *copied = true;
        }
        match &io.pixels {
            Some(Pixels::Heap { data, size }) => Some(f(data, *size, self.frames())),
            _ => None,
        }
    }

    /// Whether a view draws this texture surface's frames with the window renderer, which
    /// then takes a decoder's pictures as they are.
    pub fn is_drawn(&self) -> bool {
        self.drawn.load(Ordering::Acquire)
    }

    pub fn set_drawn(&self, drawn: bool) {
        self.drawn.store(drawn, Ordering::Release);
    }

    /// Whether an app's GLES latches this texture surface's frames into a texture of its
    /// own (a SurfaceTexture attached to a GL context), which then samples a decoder's
    /// pictures as they are where the app's EGL display imports them.
    pub fn is_latched(&self) -> bool {
        self.latched.load(Ordering::Acquire)
    }

    pub fn set_latched(&self, latched: bool) {
        self.latched.store(latched, Ordering::Release);
    }

    /// Buffer size producers draw at, px.
    pub fn size(&self) -> (u32, u32) {
        let v = self.size.load(Ordering::Acquire);
        ((v >> 32) as u32, v as u32)
    }

    /// Sets the buffer size (headless surfaces: their only geometry).
    pub fn set_size(&self, width: u32, height: u32) {
        let v = (width.max(1) as u64) << 32 | height.max(1) as u64;
        self.size.store(v, Ordering::Release);
    }

    /// Places a headless surface: its buffer size, and where a snapshot draws it.
    pub fn place_headless(&self, place: &SubPlacement) {
        self.set_size(place.buffer.0, place.buffer.1);
        *self.placed.lock().unwrap_or_else(|e| e.into_inner()) = Some(*place);
    }

    /// Unmaps a headless surface for good: producers draw nothing more, and it has no
    /// placement.
    pub fn unmap_headless(&self) {
        self.dead.store(true, Ordering::Release);
        *self.placed.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.free_buffers();
    }

    /// Whether the surface was destroyed (unmapped for good, Android's abandoned surface):
    /// producers draw nothing more, and EGL swaps on it fail.
    pub fn is_destroyed(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    /// Drops a destroyed surface's software buffers now, rather than when its last producer
    /// lets go (a decoder or camera still outputting to it). Skipped while a producer holds
    /// the lock (a frame wait of up to [`HIDDEN_FRAME_TIMEOUT`]); they go with the surface
    /// then. An EGL window stays: the app's EGL surface may still use it.
    fn free_buffers(&self) {
        if let Ok(mut io) = self.io.try_lock() {
            io.pixels = None;
            io.events.dma.leave();
        }
    }

    /// Where a headless surface is placed; `None` before placing and after unmapping.
    pub fn placement(&self) -> Option<SubPlacement> {
        *self.placed.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock(&self) -> MutexGuard<'_, Io> {
        self.io.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replays `picture` into the next buffer and commits it, paced to the display. With
    /// `dirty`, only that rect (px) is drawn and damaged, and the rest keeps the last frame.
    /// `Ok(false)`: the surface is gone or no buffer came free; the frame is dropped.
    pub fn post(&self, picture: &Picture, dirty: Option<IRect>) -> io::Result<bool> {
        self.post_with(Pacing::Display, None, dirty, |pixels, size, dirty| {
            draw(pixels, size, picture, dirty)
        })
    }

    /// Writes the next frame's pixels (BGRA premultiplied rows, top first; `fill` gets the
    /// rows and their size) and commits it, as [`Subsurface::post`] does with a picture, but
    /// as a stream ([`Pacing::Mailbox`]: camera and decoder frames). The rows are of the
    /// buffer size, or with `own` (a decoder's picture size) of that size where the
    /// compositor scales buffers to the view (`wp_viewport`): Android's codecs size a
    /// Surface's buffers to the video and SurfaceFlinger scales them, filtered.
    pub fn post_pixels(
        &self,
        own: Option<(i32, i32)>,
        fill: impl FnOnce(&mut [u8], (i32, i32)),
    ) -> io::Result<bool> {
        self.post_with(Pacing::Mailbox, own, None, |pixels, size, _| {
            fill(pixels, size)
        })
    }

    fn post_with(
        &self,
        pacing: Pacing,
        own: Option<(i32, i32)>,
        dirty: Option<IRect>,
        paint: impl FnOnce(&mut [u8], (i32, i32), Option<IRect>),
    ) -> io::Result<bool> {
        if self.dead.load(Ordering::Acquire) {
            return Ok(false);
        }
        let (w, h) = self.size();
        let mut size = (w as i32, h as i32);
        let mut io = self.lock();
        let io = &mut *io;
        let Some(wl) = &self.wl else {
            paint(heap(&mut io.pixels, size), size, dirty);
            self.frames.fetch_add(1, Ordering::AcqRel);
            return Ok(true);
        };
        if let Some(own) = own.filter(|o| o.0 > 0 && o.1 > 0 && wl.viewport.is_some()) {
            size = own;
        }
        let queue = io.queue.as_mut().expect("wl subsurface has a queue");
        io.events.dma.leave();
        match pacing {
            Pacing::Display => wait(
                wl,
                queue,
                &mut io.events,
                self.frame_interval(FRAME_TIMEOUT),
                |e| !e.frame_pending,
            )?,
            // Only takes in the releases that have arrived.
            Pacing::Mailbox => wait(wl, queue, &mut io.events, Duration::ZERO, |_| false)?,
        }
        let opaque = self.is_opaque();
        let fresh =
            !matches!(&io.pixels, Some(Pixels::Shm(b)) if b.size == size && b.opaque == opaque);
        if fresh {
            io.pixels = None; // frees the old buffers before allocating new ones
            io.events.busy = [false; BUFFERS];
            io.pixels = Some(Pixels::Shm(Box::new(ShmBuffers::new(
                &wl.shm, &wl.qh, size, opaque,
            )?)));
        }
        let Some(Pixels::Shm(bufs)) = &mut io.pixels else {
            unreachable!("shm pixels were just made");
        };
        let free = |e: &Events| e.busy.iter().position(|b| !b);
        if free(&io.events).is_none() {
            wait(
                wl,
                queue,
                &mut io.events,
                self.frame_interval(FRAME_TIMEOUT),
                |e| free(e).is_some(),
            )?;
        }
        let Some(i) = free(&io.events) else {
            return Ok(false);
        };
        let full = IRect::from_wh(size.0, size.1);
        let dirty = dirty.filter(|d| !d.contains(full));
        if let (Some(_), Some(front)) = (dirty, bufs.front)
            && front != i
        {
            let one = bufs.len / BUFFERS;
            // SAFETY: two disjoint `one`-byte buffers of the live mapping.
            unsafe {
                let base = bufs.map.as_ptr();
                std::ptr::copy_nonoverlapping(base.add(front * one), base.add(i * one), one);
            }
        }
        paint(bufs.pixels(i), size, dirty);
        io.crop.apply(wl.viewport.as_ref(), size);
        io.crop.buffer = Some(size);
        let s = &wl.surface;
        s.attach(Some(&bufs.buffers[i]), 0, 0);
        match dirty {
            Some(d) => s.damage_buffer(d.left, d.top, d.width(), d.height()),
            None => s.damage_buffer(0, 0, size.0, size.1),
        }
        if pacing == Pacing::Display {
            s.frame(&wl.qh, ());
            io.events.frame_pending = true;
        }
        s.commit();
        // A buffer handed to the compositor: this is where a guest's frame is presented when the
        // window is a subsurface of ours, so it is counted like the renderer's own present
        // (see swapcount).
        crate::swapcount::tick();
        io.events.busy[i] = true;
        bufs.front = Some(i);
        flush(&wl.conn);
        Ok(true)
    }

    /// What a dmabuf picture of MediaFormat `standard` and `range` needs of this surface and
    /// its compositor, or why it can't be shown as it is.
    fn dmabuf_target(
        &self,
        standard: i32,
        range: i32,
    ) -> Result<(&Wl, &'static dmabuf::Globals, dmabuf::Tag), &'static str> {
        if self.texture {
            return Err("the Surface's consumer reads pixels");
        }
        let Some(wl) = &self.wl else {
            return Err("the surface is not on a compositor");
        };
        // The picture has its own size: without a viewport the surface would take it.
        if wl.viewport.is_none() {
            return Err("the compositor has no wp_viewporter");
        }
        let Some(globals) = dmabuf::globals(&wl.conn, &wl.wake) else {
            return Err("the compositor has no zwp_linux_dmabuf_v1");
        };
        let Some(tag) = globals.tag(standard, range) else {
            return Err("the compositor can't be told this colour matrix");
        };
        Ok((wl, globals, tag))
    }

    /// Whether a decoder's pictures of DRM `format`, MediaFormat `standard` and `range` can be
    /// shown here as dmabufs ([`post_dmabuf`](Self::post_dmabuf)), as far as that is known
    /// before one exists (its modifier is the driver's choice); else why not.
    pub fn takes_dmabuf(&self, format: u32, standard: i32, range: i32) -> Result<(), &'static str> {
        let (_, globals, _) = self.dmabuf_target(standard, range)?;
        if !globals.takes_format(format) {
            return Err("the compositor takes no buffer of this format");
        }
        if self.lock().events.dma.refused {
            return Err("the compositor refused such a buffer");
        }
        Ok(())
    }

    /// Shows a GPU picture as it is, as a stream ([`Pacing::Mailbox`]): its dmabufs become a
    /// `wl_buffer` the compositor converts and scales to the view. `hold` owns the picture's
    /// memory and is released once the compositor lets go of the buffer. A surface or
    /// compositor that can't show it gives the hold back with the reason, and the caller
    /// posts converted pixels instead ([`Subsurface::post_pixels`]).
    pub fn post_dmabuf(&self, picture: &dmabuf::Picture, hold: Hold) -> Posted {
        if self.dead.load(Ordering::Acquire) {
            return Posted::Dropped;
        }
        let (wl, globals, tag) = match self.dmabuf_target(picture.standard, picture.range) {
            Ok(target) => target,
            Err(why) => return Posted::Unsupported(hold, why),
        };
        if !globals.takes(picture.format, picture.modifier) {
            return Posted::Unsupported(hold, "the compositor takes no buffer of this layout");
        }
        let Some(key) = dmabuf::Key::of(picture) else {
            return Posted::Unsupported(hold, "not a two-plane picture");
        };
        let mut io = self.lock();
        let io = &mut *io;
        if io.events.dma.refused {
            return Posted::Unsupported(hold, "the compositor refused such a buffer");
        }
        let queue = io.queue.as_mut().expect("wl subsurface has a queue");
        // Takes in the releases that have arrived.
        if wait(wl, queue, &mut io.events, Duration::ZERO, |_| false).is_err() {
            return Posted::Dropped;
        }
        let found = match io.events.dma.find(&key) {
            Some(i) => Some(i),
            None => {
                let params = globals.params(&wl.qh);
                dmabuf::request(&params, picture);
                io.events.dma.making = dmabuf::Making::Waiting;
                let waited = wait(wl, queue, &mut io.events, CREATE_TIMEOUT, |e| {
                    !e.dma.is_waiting()
                });
                params.destroy();
                match std::mem::take(&mut io.events.dma.making) {
                    dmabuf::Making::Made(buffer) if waited.is_ok() => {
                        io.events.dma.keep(key, buffer)
                    }
                    dmabuf::Making::Made(buffer) => {
                        buffer.destroy();
                        None
                    }
                    _ => None,
                }
            }
        };
        let Some(i) = found else {
            io.events.dma.refused = true;
            return Posted::Unsupported(hold, "the compositor refused such a buffer");
        };
        io.events.dma.set_color(globals, &wl.surface, &wl.qh, tag);
        io.crop.apply(wl.viewport.as_ref(), picture.size);
        io.crop.buffer = Some(picture.size);
        let s = &wl.surface;
        s.attach(Some(io.events.dma.buffer(i)), 0, 0);
        s.damage_buffer(0, 0, picture.size.0, picture.size.1);
        s.commit();
        io.events.dma.posted(i, hold);
        // The software buffers of an earlier frame are not needed beside it.
        if io.pixels.is_some() {
            io.pixels = None;
            io.events.busy = [false; BUFFERS];
        }
        self.frames.fetch_add(1, Ordering::AcqRel);
        flush(&wl.conn);
        Posted::Shown
    }

    /// The `wl_egl_window` of this surface at the current buffer size: made on first use,
    /// resized for a new EGL surface on it (GLSurfaceView makes one per size). `None` when
    /// headless (EGL uses a pbuffer then) or unmapped.
    pub fn egl_window(&self) -> io::Result<Option<*mut c_void>> {
        let Some(wl) = &self.wl else {
            return Ok(None);
        };
        if self.dead.load(Ordering::Acquire) {
            return Ok(None);
        }
        let (w, h) = self.size();
        let (w, h) = (w as i32, h as i32);
        let mut io = self.lock();
        io.events.dma.leave();
        match &io.egl {
            Some(win) if win.get_size() != (w, h) => win.resize(w, h, 0, 0),
            Some(_) => {}
            None => {
                let win = WlEglSurface::new(wl.surface.id(), w, h).map_err(io::Error::other)?;
                io.egl = Some(win);
            }
        }
        Ok(io.egl.as_ref().map(|w| w.ptr().cast_mut()))
    }

    /// Runs an EGL swap (`swap`) of this surface: resizes the `wl_egl_window` to the buffer
    /// size, and with `paced` waits for the previous swap's frame callback (at most
    /// [`FRAME_TIMEOUT`]) and requests the next one (it lands with the swap's commit). Holds the
    /// lock throughout, so the crop sent for the frame's size is the one its commit applies.
    pub fn swap<R>(&self, paced: bool, swap: impl FnOnce() -> R) -> R {
        let Some(wl) = &self.wl else {
            return swap();
        };
        let (w, h) = self.size();
        let mut io = self.lock();
        let io = &mut *io;
        if !io.events.dma.is_empty() {
            io.events.dma.leave();
        }
        // The frame being swapped was drawn at the window's size before this resize.
        let frame = io.egl.as_ref().map(|win| {
            let frame = win.get_size();
            if frame != (w as i32, h as i32) {
                win.resize(w as i32, h as i32, 0, 0);
            }
            frame
        });
        if paced && !self.dead.load(Ordering::Acquire) {
            let queue = io.queue.as_mut().expect("wl subsurface has a queue");
            if let Err(e) = wait(
                wl,
                queue,
                &mut io.events,
                self.frame_interval(FRAME_TIMEOUT),
                |e| !e.frame_pending,
            ) {
                eprintln!("W/droiduin: surface frame wait: {e}");
            }
            wl.surface.frame(&wl.qh, ());
            io.events.frame_pending = true;
        }
        if let Some(frame) = frame {
            io.crop.apply(wl.viewport.as_ref(), frame);
            io.crop.buffer = Some(frame);
        }
        let r = swap();
        // The swap may have read the socket (a driver waiting on its own queue).
        reader::signal(&*wl.wake);
        r
    }

    /// Places this subsurface of window `parent` right above or below `sibling` (a surface
    /// of the same parent, or the parent's own); its surface, or `None` when it has no role
    /// there.
    fn restack(&self, parent: WindowId, sibling: &WlSurface, above: bool) -> Option<WlSurface> {
        let wl = self.wl.as_ref()?;
        if self.window.load(Ordering::Acquire) != parent || self.dead.load(Ordering::Acquire) {
            return None;
        }
        let role = wl.role.lock().unwrap_or_else(|e| e.into_inner());
        let role = role.as_ref()?;
        if above {
            role.place_above(sibling);
        } else {
            role.place_below(sibling);
        }
        self.z.store(if above { 1 } else { 2 }, Ordering::Release);
        Some(wl.surface.clone())
    }

    /// Center pixel of the last software frame (ARGB), for headless self-tests.
    pub fn probe_center(&self) -> Option<u32> {
        let mut io = self.lock();
        let (data, (w, h)) = match io.pixels.as_mut()? {
            Pixels::Heap { data, size } => (&data[..], *size),
            Pixels::Shm(b) => {
                let (i, size) = (b.front?, b.size);
                (&b.pixels(i)[..], size)
            }
        };
        let at = ((h / 2) as usize * w as usize + (w / 2) as usize) * 4;
        let px = data.get(at..at + 4)?;
        Some(u32::from_le_bytes([px[0], px[1], px[2], px[3]]))
    }
}

impl Drop for Subsurface {
    fn drop(&mut self) {
        let io = self.io.get_mut().unwrap_or_else(|e| e.into_inner());
        // The EGL window and buffers go before the surface they belong to.
        io.egl = None;
        io.pixels = None;
        io.events.dma.leave();
        if let Some(wl) = &self.wl {
            if let Some(role) = wl.role.lock().unwrap_or_else(|e| e.into_inner()).take() {
                role.destroy();
            }
            if let Some(v) = &wl.viewport {
                v.destroy();
            }
            if let Some(a) = &wl.alpha {
                a.destroy();
            }
            wl.surface.destroy();
            flush(&wl.conn);
        }
    }
}

/// The heap buffer of a headless surface at `size`, made (cleared) when the size changes.
fn heap(pixels: &mut Option<Pixels>, size: (i32, i32)) -> &mut [u8] {
    let fresh = !matches!(pixels, Some(Pixels::Heap { size: s, .. }) if *s == size);
    if fresh {
        *pixels = Some(Pixels::Heap {
            data: vec![0; size.0 as usize * size.1 as usize * 4],
            size,
        });
    }
    match pixels {
        Some(Pixels::Heap { data, .. }) => data,
        _ => unreachable!("heap pixels were just made"),
    }
}

/// Replays `picture` into BGRA premultiplied `pixels` of `size`, clipped to `dirty`.
fn draw(pixels: &mut [u8], size: (i32, i32), picture: &Picture, dirty: Option<IRect>) {
    let info = ImageInfo::new(
        ISize::new(size.0, size.1),
        ColorType::BGRA8888,
        AlphaType::Premul,
        None,
    );
    let row_bytes = size.0 as usize * 4;
    let Some(mut surface) = surfaces::wrap_pixels(&info, pixels, row_bytes, Some(&surface_props()))
    else {
        return;
    };
    let canvas = surface.canvas();
    if let Some(d) = dirty {
        canvas.clip_irect(d, None);
    }
    canvas.draw_picture(picture, None, None);
}

/// Dispatches the subsurface's queue until `done` holds or `timeout` passes, reading the
/// socket as needed (and signalling the main thread after each read). A zero `timeout` reads
/// only what has already arrived.
fn wait(
    wl: &Wl,
    queue: &mut EventQueue<Events>,
    events: &mut Events,
    timeout: Duration,
    done: impl Fn(&Events) -> bool,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        queue.dispatch_pending(events).map_err(io::Error::other)?;
        if done(events) {
            return Ok(());
        }
        flush(&wl.conn);
        let Some(guard) = queue.prepare_read() else {
            continue; // events arrived meanwhile: dispatch them first
        };
        let left = deadline.saturating_duration_since(Instant::now());
        let mut p = libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = if left.is_zero() {
            0
        } else {
            left.as_millis().max(1) as i32
        };
        // SAFETY: one valid pollfd over the connection's open socket.
        let n = unsafe { libc::poll(&mut p, 1, ms) };
        if n <= 0 {
            if left.is_zero() {
                return Ok(());
            }
            continue; // timeout (checked next time) or EINTR; dropping the guard cancels the read
        }
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(io::Error::other(e)),
        }
        reader::signal(&*wl.wake);
    }
}

fn flush(conn: &Connection) {
    // A full socket (WouldBlock) is flushed by the main thread's next flush.
    let _ = conn.flush();
}

impl Dispatch<WlBuffer, usize> for Events {
    fn event(
        state: &mut Events,
        _: &WlBuffer,
        event: wl_buffer::Event,
        i: &usize,
        _: &Connection,
        _: &QueueHandle<Events>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.busy[*i] = false;
        }
    }
}

impl Dispatch<WlBuffer, dmabuf::Dma> for Events {
    fn event(
        state: &mut Events,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &dmabuf::Dma,
        _: &Connection,
        _: &QueueHandle<Events>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.dma.released(buffer);
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for Events {
    fn event(
        state: &mut Events,
        _: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Events>,
    ) {
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => state.dma.made(Some(buffer)),
            zwp_linux_buffer_params_v1::Event::Failed => state.dma.made(None),
            _ => {}
        }
    }

    wayland_client::event_created_child!(Events, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, dmabuf::Dma),
    ]);
}

impl Dispatch<WlCallback, ()> for Events {
    fn event(
        state: &mut Events,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Events>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_pending = false;
        }
    }
}

delegate_noop!(Events: ignore WlSurface);
delegate_noop!(Events: WlShmPool);
delegate_noop!(Events: WlRegion);
delegate_noop!(Events: WpViewport);
delegate_noop!(Events: WpAlphaModifierSurfaceV1);
delegate_noop!(Events: WpColorRepresentationSurfaceV1);

/// Where a subsurface goes in its window, px.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubPlacement {
    /// The view's rect in the window: x, y, width, height.
    pub rect: [i32; 4],
    /// Buffer size producers draw at.
    pub buffer: (u32, u32),
    /// Above the window (`setZOrderOnTop`), else below it, seen through a hole.
    pub above: bool,
    /// The SurfaceView's format has no alpha (Android's default): the compositor is told the
    /// surface is opaque and the alpha producers leave in its pixels is not shown.
    pub opaque: bool,
    /// The part of `rect` that shows (cut by the view's ancestors and the window): x, y,
    /// width, height; empty hides the surface.
    pub clip: [i32; 4],
    /// Opacity the compositor applies to the whole surface, 0..=1 (a SurfaceControl's
    /// alpha); shown opaque where the compositor has no `wp_alpha_modifier_v1`.
    pub alpha: f32,
}

/// What makes subsurfaces from any thread: a SurfaceControl's surface exists before it is
/// placed in a window (producers draw into it offscreen), so it is made without the main
/// thread's display state and gets its role when first placed.
#[derive(Clone)]
pub struct SurfaceFactory {
    conn: Connection,
    compositor: WlCompositor,
    viewporter: Option<WpViewporter>,
    alpha: Option<WpAlphaModifierV1>,
    shm: WlShm,
    wake: Arc<OwnedFd>,
}

impl SurfaceFactory {
    /// A surface with no role (nothing shows) sized `width` x `height` px, until
    /// [`Display::place_subsurface`] makes it a subsurface of a window.
    pub fn create(&self, width: u32, height: u32) -> Arc<Subsurface> {
        let queue = self.conn.new_event_queue::<Events>();
        let qh = queue.handle();
        let surface = self.compositor.create_surface(&qh, ());
        // No input: as Android's SurfaceView and SurfaceControl surfaces, which have no input
        // channel, the pointer and touch over it go to its window (a wl_surface's default
        // input region is all of it, and input on a surface that is no window is dropped).
        let region = self.compositor.create_region(&qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        let viewport = self
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&surface, &qh, ()));
        let alpha = self
            .alpha
            .as_ref()
            .map(|a| a.get_surface(&surface, &qh, ()));
        let sub = Arc::new(Subsurface {
            wl: Some(Wl {
                conn: self.conn.clone(),
                surface,
                role: Mutex::new(None),
                viewport,
                alpha,
                shm: self.shm.clone(),
                qh,
                wake: self.wake.clone(),
            }),
            size: AtomicU64::new(1 << 32 | 1),
            dead: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
            z: AtomicU8::new(0),
            window: AtomicU32::new(NO_WINDOW),
            foreign: AtomicBool::new(false),
            opaque: AtomicBool::new(false),
            texture: false,
            paced: AtomicBool::new(true),
            frames: AtomicU64::new(0),
            drawn: AtomicBool::new(false),
            latched: AtomicBool::new(false),
            timestamp: AtomicI64::new(NO_TIMESTAMP),
            placed: Mutex::new(None),
            io: Mutex::new(Io {
                queue: Some(queue),
                events: Events::default(),
                pixels: None,
                egl: None,
                crop: Crop::default(),
                alpha: OPAQUE_ALPHA,
                gpu: None,
            }),
        });
        sub.set_size(width, height);
        flush(&self.conn);
        sub
    }
}

impl Display {
    /// Makes subsurfaces from any thread ([`SurfaceFactory`]).
    pub fn surface_factory(&self) -> SurfaceFactory {
        SurfaceFactory {
            conn: self.conn.clone(),
            compositor: self.state.compositor.wl_compositor().clone(),
            viewporter: self.state.viewporter.clone(),
            alpha: self.state.alpha_modifier.clone(),
            shm: self.state.shm.wl_shm().clone(),
            wake: self.wake.clone(),
        }
    }

    /// A desynchronized subsurface of window `parent`, unmapped until its first commit.
    pub fn create_subsurface(&mut self, parent: WindowId) -> io::Result<Arc<Subsurface>> {
        if self.state.subcompositor.is_none() {
            return Err(io::Error::other("compositor has no wl_subcompositor"));
        }
        if self.state.win(parent).is_none() {
            return Err(io::Error::other("subsurface parent is gone"));
        }
        let sub = self.surface_factory().create(1, 1);
        self.attach_role(&sub, parent);
        Ok(sub)
    }

    /// Gives `sub` a desynchronized subsurface role in window `parent` (on top of its
    /// siblings until restacked), dropping a role it had in another window.
    fn attach_role(&mut self, sub: &Arc<Subsurface>, parent: WindowId) {
        let (Some(wl), Some(win), Some(subcompositor)) =
            (&sub.wl, self.state.win(parent), &self.state.subcompositor)
        else {
            return;
        };
        let mut role = wl.role.lock().unwrap_or_else(|e| e.into_inner());
        let moved = sub.window.swap(parent, Ordering::AcqRel) != parent;
        if moved && let Some(r) = role.take() {
            r.destroy();
        }
        if role.is_some() {
            return;
        }
        let r = subcompositor.get_subsurface(
            &wl.surface,
            win.shell.wl_surface(),
            &self.queue.handle(),
            NoEvents,
        );
        r.set_desync();
        if let Some(h) = &self.state.hang {
            h.raise(parent, &wl.surface);
        }
        *role = Some(r);
        sub.z.store(0, Ordering::Release);
        drop(role);
        if moved {
            self.state.track_subsurface(parent, sub);
        }
    }

    /// Moves, resizes, clips and restacks a subsurface of window `parent` (a surface made by
    /// [`SurfaceFactory`], or placed in another window before, gets its role there). Position
    /// and stacking apply with the window's next commit; size, crop and alpha at once when a
    /// frame is up (the child is committed here), else with the producer's first commit.
    pub fn place_subsurface(
        &mut self,
        sub: &Arc<Subsurface>,
        parent: WindowId,
        place: &SubPlacement,
    ) {
        sub.set_size(place.buffer.0, place.buffer.1);
        if sub.dead.load(Ordering::Acquire) || sub.wl.is_none() {
            return;
        }
        let crop = sub.wl.as_ref().is_some_and(|wl| wl.viewport.is_some())
            && !sub.foreign.load(Ordering::Acquire);
        let [cx, cy, cw, ch] = if crop { place.clip } else { place.rect };
        let shown = cw > 0 && ch > 0 && place.alpha > 0.0;
        let had_role = |sub: &Subsurface| {
            sub.wl
                .as_ref()
                .is_some_and(|wl| wl.role.lock().unwrap_or_else(|e| e.into_inner()).is_some())
        };
        if !shown {
            // Fully clipped or transparent: unmapped (a subsurface can't be sized to nothing).
            if let Some(wl) = &sub.wl
                && let Some(r) = wl.role.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                r.destroy();
                sub.z.store(0, Ordering::Release);
            }
            return;
        }
        let remapped = !had_role(sub) || sub.window.load(Ordering::Acquire) != parent;
        self.attach_role(sub, parent);
        let (Some(wl), Some(win)) = (&sub.wl, self.state.win(parent)) else {
            return;
        };
        let scale = win.size.scale_120;
        let [x, y, w, h] = place.rect;
        let mut io = sub.lock();
        let role = wl.role.lock().unwrap_or_else(|e| e.into_inner());
        let Some(role) = role.as_ref() else {
            return;
        };
        let parent_surface = win.shell.wl_surface();
        // The parent's content starts after its surface insets (a popup's or dialog's shadow).
        let (ox, oy) = self.state.content_offset_logical(parent);
        let (ix, iy) = (
            px_to_logical_signed(win.insets[0] as i32, scale),
            px_to_logical_signed(win.insets[1] as i32, scale),
        );
        role.set_position(
            ox + ix + px_to_logical_signed(cx, scale),
            oy + iy + px_to_logical_signed(cy, scale),
        );
        let z = if place.above { 1 } else { 2 };
        if sub.z.swap(z, Ordering::AcqRel) != z {
            if place.above {
                role.place_above(parent_surface);
            } else {
                role.place_below(parent_surface);
            }
        }
        let (lw, lh) = (
            px_to_logical(cw as u32, scale).max(1) as i32,
            px_to_logical(ch as u32, scale).max(1) as i32,
        );
        // The opaque region is surface-local (logical); compositors then draw the surface
        // without blending.
        sub.opaque.store(place.opaque, Ordering::Release);
        match Region::new(&self.state.compositor) {
            Ok(region) if place.opaque && place.alpha >= 1.0 => {
                region.add(0, 0, lw, lh);
                wl.surface.set_opaque_region(Some(region.wl_region()));
            }
            _ => wl.surface.set_opaque_region(None),
        }
        if wl.alpha.is_none() && place.alpha < 1.0 && !NO_ALPHA_LOGGED.swap(true, Ordering::AcqRel)
        {
            eprintln!(
                "I/droiduin: layer alpha shows opaque: the compositor has no wp_alpha_modifier_v1"
            );
        }
        let alpha = (place.alpha.clamp(0.0, 1.0) as f64 * OPAQUE_ALPHA as f64) as u32;
        let alpha_changed = wl.alpha.is_some() && io.alpha != alpha;
        if let Some(a) = &wl.alpha
            && alpha_changed
        {
            a.set_multiplier(alpha);
            io.alpha = alpha;
        }
        match &wl.viewport {
            Some(v) => {
                v.set_destination(lw, lh);
                io.crop.part = (crop && [cx, cy, cw, ch] != place.rect)
                    .then_some(([cx - x, cy - y, cw, ch], (w, h)));
                // Before any commit there is no buffer to be outside of; producers resend the
                // source for their own size.
                let size = io
                    .crop
                    .buffer
                    .unwrap_or((place.buffer.0 as i32, place.buffer.1 as i32));
                io.crop.apply(Some(v), size);
            }
            None => wl
                .surface
                .set_buffer_scale((scale / SCALE_DENOM).max(1) as i32),
        }
        // A frame is up: show the new geometry with it now, not at the producer's next frame
        // (a paused video, a GL view drawn on demand). Vulkan commits for itself.
        if crop && (io.crop.buffer.is_some() || remapped || alpha_changed) {
            wl.surface.commit();
            flush(&wl.conn);
        }
    }

    /// Stacks subsurfaces of window `parent` in the order given, bottom first; the window's
    /// own surface goes between `order[..window_at]` and `order[window_at..]`. Applies with
    /// the window's next commit. Surfaces with no role there (unmapped) are skipped.
    pub fn restack_subsurfaces(
        &mut self,
        parent: WindowId,
        order: &[Arc<Subsurface>],
        window_at: usize,
    ) {
        let Some(win) = self.state.win(parent) else {
            return;
        };
        let parent_surface = win.shell.wl_surface().clone();
        let (below, above) = order.split_at(window_at.min(order.len()));
        // Each goes right below the one above it, from the window down; then right above the
        // one below it, from the window up.
        let mut sibling = parent_surface.clone();
        for sub in below.iter().rev() {
            if let Some(next) = sub.restack(parent, &sibling, false) {
                sibling = next;
            }
        }
        let mut sibling = parent_surface;
        for sub in above {
            if let Some(next) = sub.restack(parent, &sibling, true) {
                sibling = next;
            }
        }
    }

    /// Unmaps a subsurface for good, dropping its software buffers. Its protocol objects go
    /// when the last handle drops (after any EGL surface on it).
    pub fn destroy_subsurface(&mut self, sub: &Subsurface) {
        sub.dead.store(true, Ordering::Release);
        if let Some(wl) = &sub.wl
            && let Some(role) = wl.role.lock().unwrap_or_else(|e| e.into_inner()).take()
        {
            role.destroy();
        }
        sub.free_buffers();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_of_an_empty_buffer_is_none() {
        let crop = Crop {
            part: Some(([0, 0, 10, 10], (20, 20))),
            buffer: None,
            sent: None,
        };
        assert_eq!(crop.source((0, 0)), None);
        assert_eq!(crop.source((20, 0)), None);
        assert!(crop.source((20, 20)).is_some());
    }

    fn crop(part: [i32; 4], rect: (i32, i32)) -> Crop {
        Crop {
            part: Some((part, rect)),
            ..Crop::default()
        }
    }

    #[test]
    fn source_scales_the_visible_part_into_the_buffer() {
        // Left third of a 600x300 view, buffer at the view's size and at half of it.
        let c = crop([0, 0, 200, 150], (600, 300));
        assert_eq!(c.source((600, 300)), Some([0, 0, 200 * 256, 150 * 256]));
        assert_eq!(c.source((300, 150)), Some([0, 0, 100 * 256, 75 * 256]));
        assert_eq!(Crop::default().source((600, 300)), None);
    }

    #[test]
    fn source_never_leaves_the_buffer() {
        // 1/3 of 100 px does not land on a wl_fixed step: floored, and the right edge clamped.
        let c = crop([1, 0, 2, 3], (3, 3));
        let [x, _, w, _] = c.source((100, 100)).unwrap();
        assert!(x + w <= 100 * 256);
        assert_eq!(x, 100 * 256 / 3);
        // A buffer smaller than the part's scale still yields an in-buffer rect.
        let c = crop([299, 0, 1, 1], (300, 300));
        let [x, _, w, _] = c.source((1, 1)).unwrap();
        assert!(x >= 0 && w > 0 && x + w <= 256);
    }
}
