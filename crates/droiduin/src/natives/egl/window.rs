//! Window surfaces on SurfaceView/TextureView surfaces: the table of live ones, our swap
//! pacing and interval, and the per-thread pending error `eglGetError` returns first. The
//! NDK shim's libEGL uses these too. See the parent module.
//!
//! A pbuffer can't change size, but an Android window surface follows its Surface's buffer
//! size from the next frame on (a TextureView that grows). So a pbuffer window surface made
//! through `EGL14` ([`follow_size`]) is replaced by a pbuffer of the new size after the swap
//! that finds the Surface resized; the app keeps its handle, which [`real`] and [`app`]
//! translate in the `EGL14` calls that take or return surfaces. The first pbuffer stays
//! alive (unused) until the app destroys the surface, so the driver can't hand its handle
//! out again.

use std::{
    cell::Cell,
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use jni::{JNIEnv, sys::jlong};

use super::{
    B, BAD_NATIVE_WINDOW, BAD_SURFACE, DRAW, Dpy, HEIGHT, Handle, NONE, NOT_INITIALIZED, READ,
    SUCCESS, WIDTH,
    display::{Kind, fns, kind_of},
    p,
    readback::{notify_frame, read_back},
};
use crate::display::Subsurface;

/// Pacing of headless window surfaces (pbuffers) at a swap interval above 0.
const HEADLESS_FRAME: Duration = Duration::from_micros(16_667);

/// The swap interval a window surface starts with: the app may change it with
/// `eglSwapInterval`, but this is what it gets before it asks. `DROIDUIN_SWAP_INTERVAL`
/// sets it (an experiment knob: 0 presents as fast as the app draws, which is the only
/// way to see whether a title is limited by its own work or by vsync pacing).
fn default_swap_interval() -> i32 {
    match std::env::var("DROIDUIN_SWAP_INTERVAL") {
        Ok(v) => v.trim().parse::<i32>().unwrap_or(1).max(0),
        Err(_) => 1,
    }
}

/// A window surface the app made on a SurfaceView's Surface.
struct Window {
    sub: Arc<Subsurface>,
    /// The app's swap interval (the driver's is 0).
    interval: i32,
    driver_interval_zeroed: bool,
    /// Backed by a pbuffer (headless).
    pbuffer: bool,
    /// A SurfaceTexture's surface: swaps read the frame back.
    texture: bool,
    last_swap: Option<Instant>,
    /// A pbuffer that follows the Surface's size ([`follow_size`]): its display and config.
    resize: Option<(usize, usize)>,
    /// The driver surface drawn now: the app's handle, or the pbuffer that replaced it.
    real: usize,
}

/// The driver surface behind the app's `surface` handle (itself unless it was replaced).
pub(super) fn real(surface: usize) -> usize {
    windows().get(&surface).map_or(surface, |w| w.real)
}

/// The app's handle for driver surface `real` (the inverse of [`real`]).
pub(super) fn app(real: usize) -> usize {
    windows()
        .iter()
        .find(|(_, w)| w.real == real)
        .map_or(real, |(&app, _)| app)
}

/// Makes pbuffer window surface `surface` (made on `dpy` with `config`) follow its Surface's
/// size from the next swap on. `EGL14` only: native code calls the driver's
/// `eglMakeCurrent` itself, with the handle it was given.
pub(super) fn follow_size(surface: usize, dpy: usize, config: usize) {
    if let Some(w) = windows().get_mut(&surface)
        && w.pbuffer
    {
        w.resize = Some((dpy, config));
    }
}

static WINDOWS: LazyLock<Mutex<HashMap<usize, Window>>> = LazyLock::new(Mutex::default);

fn windows() -> std::sync::MutexGuard<'static, HashMap<usize, Window>> {
    WINDOWS.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    /// An error found here, returned by the next `eglGetError` on this thread.
    pub(super) static PENDING: Cell<i32> = const { Cell::new(SUCCESS) };
}

pub(super) fn fail<T: Default>(error: i32) -> T {
    PENDING.set(error);
    T::default()
}

/// `eglGetError`: an error found here first, else the driver's. For the NDK shim too.
pub(in crate::natives) fn take_error() -> i32 {
    let pending = PENDING.replace(SUCCESS);
    if pending != SUCCESS {
        return pending;
    }
    match fns() {
        // SAFETY: no preconditions.
        Some(f) => unsafe { (f.eglGetError)() },
        None => NOT_INITIALIZED,
    }
}

/// `eglCreateWindowSurface` on `sub` (attributes `EGL_NONE`-terminated). For the NDK shim
/// too.
/// `EGL_PRESENT_OPAQUE_EXT` (EGL_EXT_present_opaque).
const PRESENT_OPAQUE: i32 = 0x31DF;

/// `dpy` offers EGL_EXT_present_opaque.
fn present_opaque(f: &super::display::Fns, dpy: Dpy) -> bool {
    // SAFETY: an initialized display's extension string.
    let ext = unsafe { (f.eglQueryString)(dpy, super::EXTENSIONS) };
    // SAFETY: a NUL-terminated string owned by libEGL.
    !ext.is_null()
        && unsafe { std::ffi::CStr::from_ptr(ext) }
            .to_bytes()
            .split(|&b| b == b' ')
            .any(|e| e == b"EGL_EXT_present_opaque")
}

/// `attrs` (NONE-terminated) with `EGL_PRESENT_OPAQUE_EXT` true, unless the app set it.
fn with_present_opaque(attrs: &[i32]) -> Vec<i32> {
    let mut out = Vec::with_capacity(attrs.len() + 2);
    let mut set = false;
    for pair in attrs.chunks(2) {
        if pair[0] == NONE {
            break;
        }
        set |= pair[0] == PRESENT_OPAQUE;
        out.extend_from_slice(pair);
    }
    if !set {
        out.extend([PRESENT_OPAQUE, 1]);
    }
    out.push(NONE);
    out
}

pub(in crate::natives) fn window_surface(
    dpy: usize,
    config: usize,
    sub: Arc<Subsurface>,
    attrs: &[i32],
) -> usize {
    let Some(f) = fns() else {
        return fail(NOT_INITIALIZED);
    };
    let (dpy, config) = (dpy as Dpy, config as Handle);
    let wayland = matches!(kind_of(dpy), Some(Kind::Wayland { .. }));
    let native = if wayland {
        match sub.egl_window() {
            Ok(w) => w,
            Err(e) => {
                eprintln!("E/droiduin: wl_egl_window: {e}");
                return fail(BAD_NATIVE_WINDOW);
            }
        }
    } else {
        None
    };
    // An opaque SurfaceView (Android's default format) presents without the alpha the app
    // leaves in its pixels, as SurfaceFlinger shows it; the subsurface's opaque region covers
    // compositors that would still blend.
    let opaque;
    let attrs = if native.is_some() && sub.is_opaque() && present_opaque(f, dpy) {
        eprintln!("I/droiduin: EGL window surface presented opaque");
        opaque = with_present_opaque(attrs);
        &opaque[..]
    } else {
        attrs
    };
    let made = match native {
        // SAFETY: a live `wl_egl_window` of this display's connection, NONE-terminated list.
        Some(win) => unsafe { (f.eglCreateWindowSurface)(dpy, config, win, attrs.as_ptr()) },
        None => {
            let (w, h) = sub.size();
            let pb = [WIDTH, w as i32, HEIGHT, h as i32, NONE];
            // SAFETY: a NONE-terminated list.
            unsafe { (f.eglCreatePbufferSurface)(dpy, config, pb.as_ptr()) }
        }
    };
    if !made.is_null() {
        let texture = sub.is_texture();
        // Say the resolved interval once per surface, so a run can prove which pacing it got:
        // the environment is replaced in-process (app_env::apply) and /proc/environ is an
        // exec-time snapshot, so nothing outside the process can see this otherwise.
        let interval = default_swap_interval();
        eprintln!("I/droiduin: EGL surface swap interval {interval}");
        windows().insert(
            made as usize,
            Window {
                sub,
                interval,
                driver_interval_zeroed: false,
                pbuffer: native.is_none(),
                texture,
                last_swap: None,
                resize: None,
                real: made as usize,
            },
        );
    }
    made as usize
}

/// `eglDestroySurface`, dropping a window surface's subsurface. For the NDK shim too.
pub(in crate::natives) fn destroy_window(dpy: usize, surface: usize) -> B {
    let Some(f) = fns() else {
        return fail(NOT_INITIALIZED);
    };
    // SAFETY: the driver validates the handles.
    let ok = unsafe { (f.eglDestroySurface)(dpy as Dpy, surface as Handle) };
    if ok != 0 {
        // The subsurface reference goes after the EGL surface, so its wl_egl_window outlives it.
        let gone = windows().remove(&surface);
        if let Some(w) = &gone
            && w.real != surface
        {
            // SAFETY: our replacement pbuffer, no longer reachable by the app.
            unsafe { (f.eglDestroySurface)(dpy as Dpy, w.real as Handle) };
        }
        drop(gone);
    }
    ok
}

/// `eglSwapInterval`: ours for window surfaces, the driver's otherwise. For the NDK shim too.
pub(in crate::natives) fn set_swap_interval(dpy: usize, interval: i32) -> B {
    let Some(f) = fns() else {
        return fail(NOT_INITIALIZED);
    };
    // SAFETY: plain EGL call.
    let current = unsafe { (f.eglGetCurrentSurface)(DRAW) };
    if let Some(w) = windows().get_mut(&(current as usize)) {
        w.interval = interval.max(0);
        return 1;
    }
    // SAFETY: plain EGL call.
    unsafe { (f.eglSwapInterval)(dpy as Dpy, interval) }
}

/// Sets the presentation time (ns) of the next frame swapped on a window surface; other
/// surfaces have no consumer that takes it.
pub(super) fn set_presentation_time(surface: usize, ns: i64) {
    if let Some(w) = windows().get(&surface) {
        w.sub.set_timestamp(ns);
    }
}

/// What a swap of a window surface needs, copied out of the table so the lock isn't held
/// across the frame wait.
struct SwapPlan {
    sub: Arc<Subsurface>,
    interval: i32,
    zero_driver: bool,
    pbuffer: bool,
    texture: bool,
    last_swap: Option<Instant>,
    resize: Option<(usize, usize)>,
    real: usize,
}

/// `eglSwapBuffers` with our pacing and SurfaceTexture read back. For the NDK shim too.
pub(in crate::natives) fn swap(env: &mut JNIEnv, dpy: usize, surface: usize) -> B {
    let (dpy, surface) = (dpy as jlong, surface as jlong);
    let Some(f) = fns() else {
        return fail(NOT_INITIALIZED);
    };
    let plan = windows().get_mut(&(surface as usize)).map(|w| {
        let plan = SwapPlan {
            sub: w.sub.clone(),
            interval: w.interval,
            zero_driver: !w.driver_interval_zeroed && !w.pbuffer,
            pbuffer: w.pbuffer,
            texture: w.texture,
            last_swap: w.last_swap,
            resize: w.resize,
            real: w.real,
        };
        w.driver_interval_zeroed |= plan.zero_driver;
        w.last_swap = Some(Instant::now());
        plan
    });
    let Some(plan) = plan else {
        if surface == 0 {
            return fail(BAD_SURFACE);
        }
        // SAFETY: the driver validates the handles.
        return unsafe { (f.eglSwapBuffers)(p(dpy), p(surface)) };
    };
    if plan.sub.is_destroyed() {
        // Android's abandoned surface (the SurfaceView's surface was destroyed): the swap
        // fails, and is paced so a loop that ignores it doesn't spin.
        std::thread::sleep(plan.sub.frame_interval(HEADLESS_FRAME));
        return fail(BAD_SURFACE);
    }
    let app_surface = surface;
    let surface = plan.real as jlong;
    if plan.zero_driver {
        // SAFETY: plain EGL call; applies to the current draw surface, which a swap needs.
        unsafe { (f.eglSwapInterval)(p(dpy), 0) };
    }
    // Headless frames are kept too, for window snapshots.
    if plan.texture || plan.pbuffer {
        let (mut w, mut h) = (0, 0);
        // SAFETY: plain EGL queries of the app's live surface.
        unsafe {
            (f.eglQuerySurface)(p(dpy), p(surface), WIDTH, &mut w);
            (f.eglQuerySurface)(p(dpy), p(surface), HEIGHT, &mut h);
        }
        plan.sub
            .store_frame(w, h, |buf| read_back(buf, w as usize, h as usize));
        if plan.texture {
            notify_frame(env, &plan.sub);
        }
    }
    let swap = || {
        // SAFETY: the driver validates the handles.
        unsafe { (f.eglSwapBuffers)(p(dpy), p(surface)) }
    };
    if !plan.pbuffer {
        return plan.sub.swap(plan.interval > 0, swap);
    }
    if plan.interval > 0
        && plan.sub.is_paced()
        && let Some(last) = plan.last_swap
    {
        // A hidden app's TextureView: about one frame a second.
        let frame = plan.sub.frame_interval(HEADLESS_FRAME);
        std::thread::sleep(frame.saturating_sub(last.elapsed()));
    }
    let ok = swap();
    if let Some((dpy, config)) = plan.resize {
        follow(
            f,
            (dpy as Dpy, config as Handle),
            app_surface as usize,
            plan.real,
            &plan.sub,
        );
    }
    ok
}

/// Replaces pbuffer `real` (of the app's `surface`) with one of `sub`'s size when they
/// differ, and makes it current in its place.
fn follow(
    f: &super::display::Fns,
    (dpy, config): (Dpy, Handle),
    surface: usize,
    real: usize,
    sub: &Subsurface,
) {
    let (w, h) = sub.size();
    let (mut cw, mut ch) = (0, 0);
    // SAFETY: plain EGL queries of a live surface.
    unsafe {
        (f.eglQuerySurface)(dpy, real as Handle, WIDTH, &mut cw);
        (f.eglQuerySurface)(dpy, real as Handle, HEIGHT, &mut ch);
    }
    if (cw, ch) == (w as i32, h as i32) {
        return;
    }
    let pb = [WIDTH, w as i32, HEIGHT, h as i32, NONE];
    // SAFETY: a NONE-terminated list; the config made the first pbuffer.
    let made = unsafe { (f.eglCreatePbufferSurface)(dpy, config, pb.as_ptr()) };
    if made.is_null() {
        return;
    }
    // SAFETY: plain EGL calls on the current thread's own bindings.
    unsafe {
        let ctx = (f.eglGetCurrentContext)();
        if (f.eglGetCurrentSurface)(DRAW) as usize == real {
            let read = (f.eglGetCurrentSurface)(READ);
            let read = if read as usize == real { made } else { read };
            (f.eglMakeCurrent)(dpy, made, read, ctx);
        }
        if real != surface {
            (f.eglDestroySurface)(dpy, real as Handle);
        }
    }
    if let Some(w) = windows().get_mut(&surface) {
        w.real = made as usize;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn present_opaque_joins_the_list_once() {
        const RENDER_BUFFER: i32 = 0x3086;
        assert_eq!(with_present_opaque(&[NONE]), [PRESENT_OPAQUE, 1, NONE]);
        // A value equal to EGL_NONE doesn't end the list; only a key does.
        assert_eq!(
            with_present_opaque(&[RENDER_BUFFER, NONE, NONE]),
            [RENDER_BUFFER, NONE, PRESENT_OPAQUE, 1, NONE]
        );
        assert_eq!(
            with_present_opaque(&[PRESENT_OPAQUE, 0, NONE]),
            [PRESENT_OPAQUE, 0, NONE]
        );
    }
}
