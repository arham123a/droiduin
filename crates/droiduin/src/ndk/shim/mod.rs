//! The bionic compatibility shim: the system libraries an NDK library may name in
//! `DT_NEEDED`, and what each of their symbols binds to.
//!
//! A lookup asks the translated functions first (libc: [`malloc`] when counting the app's
//! allocations, [`bionic`], [`auxv`], [`exit`], [`fortify`], [`stdio`], [`procfs`], [`signal`],
//! [`netdb`], [`passwd`], [`sem`], [`thread`], [`pattern`], [`dl`]; [`log`]; libandroid and friends:
//! [`android`], [`shared_memory`], [`hardware_buffer`], [`configuration`], [`bitmap`],
//! [`image_decoder`], [`window`], [`activity`], [`looper`], [`input`], [`choreographer`],
//! [`trace`], [`sensor`], [`font`], [`surface_control`]; libsync, [`sync`]; [`egl`] (with [`buffer_texture`]);
//! [`gles`];
//! [`vulkan`]; [`opensles`] (also libOpenMAXAL); [`aaudio`]; [`media`]; the unwinder, [`unwind`]; ICU's libraries
//! bind to the host's ICU only, [`icu`]), refuses the names
//! whose bionic ABI differs from glibc's and that have no translation yet
//! ([`UNSUPPORTED`]), then forwards to the host library with the same ABI (`dlsym` on its
//! own handle, never `RTLD_DEFAULT`, so nothing else in the process, such as libjvm or
//! Skia, answers). See the parent module for which ABIs match and why.
//!
//! The pieces over the framework (bitmaps, SurfaceView surfaces, the app's EGL display,
//! the main thread's message loop) reach the natives through [`Platform`], which
//! `natives/ndk.rs` installs at startup; the framework classes the native glue calls into
//! (`NativeActivity`, `droiduin.ndk.*`) get their natives from [`register`].

mod aaudio;
mod activity;
mod android;
mod auxv;
mod bionic;
mod bitmap;
mod buffer_texture;
mod choreographer;
mod configuration;
mod dl;
mod egl;
mod exit;
mod font;
mod fortify;
mod gles;
pub(crate) mod go;
mod hardware_buffer;
mod icu;
mod image_decoder;
mod input;
mod jvm_signals;
mod log;
mod looper;
mod malloc;
mod media;
mod microphone;
mod netdb;
mod opensles;
mod passwd;
mod pattern;
mod performance_hint;
mod procfs;
mod sem;
mod sensor;
mod shared_memory;
mod signal;
mod stdio;
mod surface_control;
mod surface_texture;
mod sync;
mod thermal;
mod thread;
mod trace;
mod unwind;
pub(crate) mod vulkan;
mod window;
mod workduration;
mod system_health;

use std::{
    ffi::CString,
    os::fd::RawFd,
    sync::{Arc, OnceLock},
};

use jni::JNIEnv;

pub(crate) use android::set_vm;
pub(crate) use egl::NATIVE_BUFFER_EXTENSIONS;
pub(crate) use exit::run_all as run_exit_handlers;
pub(crate) use font::FontFile;
pub(crate) use jvm_signals::{bridge_sigaction, claimed as jvm_claimed_signals};
pub(crate) use looper::{current_epoll_fd as looper_epoll_fd, dispatch_current as dispatch_looper};
pub(crate) use malloc::{live_bytes as malloc_live_bytes, track as track_malloc};
pub(crate) use unwind::register_frames;

use crate::display::Subsurface;

/// What the shim needs from the framework natives (private to `natives`), installed once
/// by `natives/ndk.rs`.
pub(crate) struct Platform {
    /// A new reference to the subsurface behind a `Surface.nativeHandle()`.
    pub subsurface: fn(i64) -> Option<Arc<Subsurface>>,
    /// The pixels (address, row bytes) of a `Bitmap.nativeHandle()`, marked as changed
    /// (its cached image is dropped).
    pub bitmap_pixels: fn(i64) -> Option<(*mut u8, usize)>,
    /// `natives/egl.rs`: the app's default display, config attributes, window surfaces on
    /// subsurfaces, swaps, swap interval, terminate and pending errors.
    pub egl_default_display: fn() -> usize,
    pub egl_config_attribs: fn(usize, &mut Vec<i32>),
    pub egl_window_surface: fn(usize, usize, Arc<Subsurface>, &[i32]) -> usize,
    pub egl_destroy_surface: fn(usize, usize) -> u32,
    pub egl_swap: fn(&mut JNIEnv, usize, usize) -> u32,
    /// Tells the SurfaceTexture consuming a subsurface (if one does) that a frame was
    /// posted to it, as Java posts and EGL swaps do.
    pub frame_posted: fn(&mut JNIEnv, &Arc<Subsurface>),
    pub egl_swap_interval: fn(usize, i32) -> u32,
    pub egl_terminate: fn(usize) -> u32,
    pub egl_error: fn() -> i32,
    /// Droiduin's `wl_display*`, 0 when headless (Vulkan surfaces).
    pub wl_display: fn() -> usize,
    /// Has the calling thread's `MessageQueue` run `f` whenever `fd` is readable; false if
    /// it cannot.
    pub watch_looper_fd: fn(&mut JNIEnv, RawFd, fn()) -> bool,
    /// `natives/graphics/text`: the system font set, and the font of it for the first run of
    /// a UTF-16 text in a family at a weight, italic or not, with comma-separated locales
    /// (with the run's length).
    pub system_fonts: fn() -> Vec<FontFile>,
    pub match_font: font::MatchFont,
    /// `natives/graphics/bitmap`: a codec for a copy of encoded image data, if it is an
    /// image `BitmapFactory` decodes.
    pub image_codec: fn(&[u8]) -> Option<skia_safe::Codec<'static>>,
}

static PLATFORM: OnceLock<Platform> = OnceLock::new();

pub(crate) fn set_platform(p: Platform) {
    let _ = PLATFORM.set(p);
}

fn platform() -> Option<&'static Platform> {
    PLATFORM.get()
}

/// Points native logging at its own copy of stderr ([`log::init`]), reads the auxiliary
/// vector ([`auxv::init`]) and keeps a pthread key for Go runtimes ([`go::reserve_key`]).
pub(crate) fn init() {
    log::init();
    auxv::init();
    go::reserve_key();
}

/// Binds the natives of framework class `name` (`Class.getName` form) that the native glue
/// calls into, as it initializes (`droiduin.Native.bind`); false if `name` is none of them.
pub(crate) fn bind(env: &mut JNIEnv, name: &str) -> jni::errors::Result<bool> {
    match name {
        "android.app.NativeActivity" => activity::register(env)?,
        "android.hardware.HardwareBuffer" => hardware_buffer::register(env)?,
        "droiduin.ndk.NativeContentView" => input::register(env)?,
        "droiduin.ndk.NativeCodecCallback" => media::register(env)?,
        "droiduin.ndk.NativeFrames" => choreographer::register(env)?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// A bionic system library, and the host library that implements its ABI, if any.
pub(crate) struct SystemLib {
    pub name: &'static str,
    host: Option<&'static str>,
    handle: OnceLock<usize>,
}

const fn sys(name: &'static str, host: Option<&'static str>) -> SystemLib {
    SystemLib {
        name,
        host,
        handle: OnceLock::new(),
    }
}

/// The NDK's stable system libraries that apps link against and we provide.
static SYSTEM_LIBS: [SystemLib; 22] = [
    sys("libc.so", Some("libc.so.6")),
    sys("libm.so", Some("libm.so.6")),
    // glibc 2.34+ has dlopen and friends in libc; ours come from the translated table.
    sys("libdl.so", Some("libc.so.6")),
    sys("liblog.so", None),
    sys("libandroid.so", None),
    sys("libjnigraphics.so", None),
    sys("libnativewindow.so", None),
    sys("libz.so", Some("libz.so.1")),
    // Bionic's minimal libstdc++ (operator new/delete, __cxa_guard_*): Itanium C++ ABI,
    // the same in the host's.
    sys("libstdc++.so", Some("libstdc++.so.6")),
    // EGL and GLES go to the host's (glvnd or the driver's); GLES calls follow the context
    // EGL made current.
    sys("libEGL.so", Some("libEGL.so.1")),
    sys("libGLESv1_CM.so", Some("libGLESv1_CM.so.1")),
    sys("libGLESv2.so", Some("libGLESv2.so.2")),
    sys("libGLESv3.so", Some("libGLESv2.so.2")),
    sys("libOpenSLES.so", None),
    // OpenMAX AL shares OpenSL ES's engine, as in Android's implementation.
    sys("libOpenMAXAL.so", None),
    sys("libaaudio.so", None),
    sys("libmediandk.so", None),
    sys("libsync.so", None),
    // The host's Vulkan loader; the Android WSI is translated to Wayland's.
    sys("libvulkan.so", Some("libvulkan.so.1")),
    // The platform's ICU and the NDK's libicu.so: the host's ICU, renamed ([`icu`]).
    sys(icu::NAMES[0], None),
    sys(icu::NAMES[1], None),
    sys(icu::NAMES[2], None),
];

/// The system library named `name` (a file name such as `libc.so`), unless the host lacks
/// what it stands for (ICU).
pub(crate) fn system_lib(name: &str) -> Option<&'static SystemLib> {
    SYSTEM_LIBS
        .iter()
        .find(|l| l.name == name)
        .filter(|l| !icu::NAMES.contains(&l.name) || icu::available())
}

/// The system library `handle` points at, if it is one (for `dlsym`).
fn system_lib_at(handle: usize) -> Option<&'static SystemLib> {
    SYSTEM_LIBS
        .iter()
        .find(|l| std::ptr::from_ref(*l) as usize == handle)
}

/// Bionic functions whose ABI differs from glibc's and that have no translation yet: they
/// fail to bind (naming the symbol) instead of corrupting memory at run time.
const UNSUPPORTED: &[&[u8]] = &[
    // posix_spawnattr_t / posix_spawn_file_actions_t are pointers on bionic, structs of 336
    // and 80 bytes on glibc.
    b"posix_spawn",
    b"posix_spawnp",
    b"posix_spawnattr_init",
    b"posix_spawnattr_destroy",
    b"posix_spawnattr_setflags",
    b"posix_spawnattr_setsigmask",
    b"posix_spawnattr_setsigdefault",
    b"posix_spawn_file_actions_init",
    b"posix_spawn_file_actions_destroy",
    b"posix_spawn_file_actions_addopen",
    b"posix_spawn_file_actions_addclose",
    b"posix_spawn_file_actions_adddup2",
];

/// What `name` binds to in system library `lib`.
pub(crate) fn lookup(lib: &SystemLib, name: &[u8]) -> Option<usize> {
    if icu::NAMES.contains(&lib.name) {
        return icu::lookup(name);
    }
    if let Some(a) = malloc::lookup(name)
        .or_else(|| bionic::lookup(name))
        .or_else(|| auxv::lookup(name))
        .or_else(|| exit::lookup(name))
        .or_else(|| fortify::lookup(name))
        .or_else(|| stdio::lookup(name))
        .or_else(|| procfs::lookup(name))
        .or_else(|| signal::lookup(name))
        .or_else(|| netdb::lookup(name))
        .or_else(|| passwd::lookup(name))
        .or_else(|| sem::lookup(name))
        .or_else(|| thread::lookup(name))
        .or_else(|| pattern::lookup(name))
        .or_else(|| dl::lookup(name))
        .or_else(|| unwind::lookup(name))
        .or_else(|| log::lookup(name))
        .or_else(|| android::lookup(name))
        .or_else(|| shared_memory::lookup(name))
        .or_else(|| hardware_buffer::lookup(name))
        .or_else(|| configuration::lookup(name))
        .or_else(|| bitmap::lookup(name))
        .or_else(|| image_decoder::lookup(name))
        .or_else(|| window::lookup(name))
        .or_else(|| activity::lookup(name))
        .or_else(|| looper::lookup(name))
        .or_else(|| input::lookup(name))
        .or_else(|| choreographer::lookup(name))
        .or_else(|| trace::lookup(name))
        .or_else(|| performance_hint::lookup(name))
        .or_else(|| thermal::lookup(name))
        .or_else(|| workduration::lookup(name))
        .or_else(|| system_health::lookup(name))
        .or_else(|| sensor::lookup(name))
        .or_else(|| font::lookup(name))
        .or_else(|| surface_control::lookup(name))
        .or_else(|| surface_texture::lookup(name))
        .or_else(|| sync::lookup(name))
        .or_else(|| egl::lookup(name))
        .or_else(|| gles::lookup(name))
        .or_else(|| vulkan::lookup(name))
        .or_else(|| opensles::lookup(name))
        .or_else(|| aaudio::lookup(name))
        .or_else(|| media::lookup(name))
    {
        return Some(a);
    }
    if UNSUPPORTED.contains(&name) {
        return None;
    }
    host_symbol(lib, name).or_else(|| egl::extension(lib, name))
}

/// `name` in `lib`'s host library.
fn host_symbol(lib: &SystemLib, name: &[u8]) -> Option<usize> {
    host_library_symbol(&lib.handle, lib.host?, name)
}

/// `name` in the host library `soname`, opened once into `handle`.
fn host_library_symbol(handle: &OnceLock<usize>, soname: &str, name: &[u8]) -> Option<usize> {
    let handle = *handle.get_or_init(|| {
        let host = CString::new(soname).unwrap_or_default();
        // SAFETY: dlopen of a host system library by soname; it stays loaded.
        unsafe { ::libc::dlopen(host.as_ptr(), ::libc::RTLD_NOW | ::libc::RTLD_LOCAL) as usize }
    });
    if handle == 0 {
        return None;
    }
    let name = CString::new(name).ok()?;
    // SAFETY: dlsym on a handle dlopen returned.
    let a = unsafe { ::libc::dlsym(handle as *mut _, name.as_ptr()) } as usize;
    (a != 0).then_some(a)
}

/// The glibc function `name` (for the translations that call a differently named one).
fn glibc(name: &str) -> usize {
    host_symbol(&SYSTEM_LIBS[0], name.as_bytes()).unwrap_or(0)
}
