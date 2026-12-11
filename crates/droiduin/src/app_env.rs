//! The environment of an app process: what Android's init gives every process
//! (`run::ANDROID_ENVIRONMENT`, Android's `PATH`), and of the launcher's environment only
//! what Droiduin's runtime and the host libraries in the process need: the display and bus
//! addresses (the sandbox's proxies), the runtime dir, locale and time zone, GPU driver
//! choices, and Droiduin's own `DROIDUIN_*` settings. `HOME`, `USER`, `LOGNAME`, `MAIL`,
//! `PWD`, `JAVA_HOME`, the launcher's `PATH` and the rest are dropped, as Android's app
//! processes know nothing of the user's account. The XDG data and config dir lists lose
//! their entries that name the user's home or the prefix (flatpak's exports, KDE's
//! defaults); the kept variables the runtime needs (the runtime dir, the display and bus
//! addresses) keep their values, which name only `/run/user/<uid>` on a desktop.
//!
//! The host libraries' XDG base dirs are set instead ([`Dirs`]): in a sandboxed run the
//! desktop's settings files and fonts the app reads are bound under a neutral home in the
//! view (`crate::sandbox`), the cache is the app's own (`/data/app/<pkg>/host-cache`) and
//! `DROIDUIN_ROOT` is not set: the process knows its prefix from `prefix::set_process_root`.
//! Without the sandbox (no user namespaces, or Full access) they are the host's dirs, and
//! `DROIDUIN_ROOT` names the prefix, which the process and the programs it starts need.
//! `TMPDIR` is the app's cache dir, as Android's `ActivityThread` sets it (`crate::run`).
//!
//! The host's implicit Vulkan layers stay out of the app's processes ([`VULKAN_LAYERS`]):
//! the loader loads every one installed into each process that makes an instance, as
//! overlays, frame generators and capture hooks (MangoHud, lsfg-vk, OBS, Steam's) install
//! themselves, and those read the user's config, write logs or draw over the app, which no
//! Android app has. Kept are the ones the host's GPU choice depends on: Mesa's device
//! select layer, which orders the devices so the default GPU (the boot GPU, or `DRI_PRIME`'s
//! and `MESA_VK_DEVICE_SELECT`'s choice) comes first on a multi-GPU machine, and NVIDIA's
//! Optimus layer, which does that for PRIME render offload (it acts only under
//! `__NV_PRIME_RENDER_OFFLOAD`). Layers the user names in the loader's own filter variables
//! (`VK_LOADER_LAYERS_*`) are theirs to load, as are explicit layers (`VK_INSTANCE_LAYERS`).
//!
//! The kernel keeps the environment the process started with apart from the one libc
//! reads: `/proc/self/environ` would still show the launcher's, so its bytes are cleared
//! ([`forget_initial`]). Its command line (`/proc/self/cmdline`, the launcher's arguments:
//! the prefix, the paths of files opened with the app) becomes the process name, as
//! Android's zygote names an app's processes ([`set_command_line`]).

use std::{
    env,
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
};

/// Android's `PATH` (`init.environ.rc`), then the host's program dirs, which the programs
/// an app starts (a shell) are found in.
const PATH: &str = "/product/bin:/apex/com.android.runtime/bin:/apex/com.android.art/bin:\
/system_ext/bin:/system/bin:/system/xbin:/odm/bin:/vendor/bin:/vendor/xbin:/usr/local/bin:\
/usr/bin:/bin";

/// Variables kept from the launcher's environment.
const KEPT: [&str; 23] = [
    "DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_ACTIVATION_TOKEN",
    "DESKTOP_STARTUP_ID",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "XDG_DATA_DIRS",
    "XDG_CONFIG_DIRS",
    "DBUS_SESSION_BUS_ADDRESS",
    "DBUS_SYSTEM_BUS_ADDRESS",
    "AT_SPI_BUS_ADDRESS",
    "LANG",
    "LANGUAGE",
    "TZ",
    "PIPEWIRE_RUNTIME_DIR",
    "PIPEWIRE_REMOTE",
    "PULSE_SERVER",
    "XCURSOR_THEME",
    "XCURSOR_SIZE",
    "LD_LIBRARY_PATH",
    "LD_PRELOAD",
    "RUST_BACKTRACE",
    "RUST_LOG",
];

/// Prefixes of variables kept from the launcher's environment: Droiduin's own, Wayland's
/// (the display, `WAYLAND_DEBUG`), locale
/// categories, keyboard defaults and the GPU and video drivers' (Mesa, NVIDIA, the GL, EGL
/// and Vulkan loaders, VA-API, VDPAU, CUDA), which `gpu_driver` and the user may set. They
/// decide which encoders open, so the media codec cache's key
/// (`crate::ffmpeg::encoder_cache`) reads some, and must read them alike here and in the
/// host's probe.
const KEPT_PREFIXES: [&str; 20] = [
    "DROIDUIN_",
    "BERBERIS_",
    "WAYLAND_",
    "ANDROID_",
    "LC_",
    "XKB_",
    "MESA_",
    "GALLIUM_",
    "RADV_",
    "__GL",
    "__NV_",
    "__EGL_",
    "VK_",
    "LIBGL_",
    "EGL_",
    "GBM_",
    "DRI_",
    "LIBVA_",
    "VDPAU_",
    "CUDA_",
];

/// The Vulkan loader's layer filters (Vulkan-Loader `docs/LoaderLayerInterface.md`, "Layer
/// Filtering", loader 1.3.234 and later; older loaders ignore them): every implicit layer
/// disabled, but the GPU-choice ones allowed (see the module docs). Set only when the user
/// set none of them nor `VK_LOADER_LAYERS_ENABLE`.
const VULKAN_LAYERS: [(&str, &str); 2] = [
    ("VK_LOADER_LAYERS_DISABLE", "~implicit~"),
    (
        "VK_LOADER_LAYERS_ALLOW",
        "VK_LAYER_MESA_device_select,VK_LAYER_NV_optimus",
    ),
];

/// Droiduin's variables that name host paths of the launcher's: not the app's to see.
const DROPPED: [&str; 2] = ["DROIDUIN_ROOT", crate::install::FRAMEWORK_ENV];

/// Path lists that lose the entries that name the user's home, rather than all of them.
const PATH_LISTS: [&str; 2] = ["XDG_DATA_DIRS", "XDG_CONFIG_DIRS"];

/// The app process's own dirs (see the module docs).
pub(crate) struct Dirs {
    /// The prefix as the process sees it (`DROIDUIN_ROOT`), or `None` to leave it out.
    pub prefix: Option<PathBuf>,
    /// `XDG_CONFIG_HOME` and `XDG_DATA_HOME`.
    pub config: PathBuf,
    pub data: PathBuf,
    /// `XDG_CACHE_HOME`.
    pub cache: PathBuf,
    /// `TMPDIR`, or `None` to leave it out.
    pub tmp: Option<PathBuf>,
}

/// The neutral home the sandbox binds the desktop's settings and the user's fonts under.
pub(crate) const SANDBOX_HOME: &str = "/home/user";

impl Dirs {
    /// The host's XDG dirs (from `HOME` when unset), for a process without the sandbox.
    pub(crate) fn host(prefix: &Path, cache: PathBuf) -> Dirs {
        let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let xdg = |var: &str, rel: &str| {
            env::var_os(var)
                .filter(|v| !v.is_empty())
                .map_or_else(|| home.join(rel), PathBuf::from)
        };
        Dirs {
            prefix: Some(prefix.to_owned()),
            config: xdg("XDG_CONFIG_HOME", ".config"),
            data: xdg("XDG_DATA_HOME", ".local/share"),
            cache,
            tmp: None,
        }
    }

    /// The sandbox's (see the module docs).
    pub(crate) fn sandboxed(cache: PathBuf) -> Dirs {
        let home = Path::new(SANDBOX_HOME);
        Dirs {
            prefix: None,
            config: home.join(".config"),
            data: home.join(".local/share"),
            cache,
            tmp: None,
        }
    }
}

/// What names the user's account in a value: their home (`HOME`, and the home their
/// account has, which a test's `HOME` may not be), the prefix (canonical and as given), and
/// their user name as a path component. Taken on the host, before the sandbox replaces
/// `/etc/passwd`.
pub(crate) struct Hidden {
    paths: Vec<OsString>,
    user: Option<OsString>,
}

impl Hidden {
    pub(crate) fn capture(prefix: &Path) -> Hidden {
        let account = account();
        let mut paths = Vec::new();
        let homes = env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
        let dir = account.as_ref().map(|(_, dir)| dir.clone());
        for path in homes.into_iter().chain(dir).chain([prefix.to_owned()]) {
            if path.as_os_str().len() <= 1 {
                continue;
            }
            if let Ok(canonical) = path.canonicalize() {
                paths.push(canonical.into_os_string());
            }
            paths.push(path.into_os_string());
        }
        Hidden {
            paths,
            user: account.map(|(name, _)| name),
        }
    }

    fn reveals(&self, value: &OsStr) -> bool {
        let value = value.as_bytes();
        let path_component = |name: &[u8]| {
            value
                .split(|&b| b == b'/' || b == b':')
                .skip(1)
                .any(|c| c == name)
        };
        self.paths.iter().any(|h| contains(value, h.as_bytes()))
            || self
                .user
                .as_ref()
                .is_some_and(|u| path_component(u.as_bytes()))
    }
}

/// This process's account's name and home, from the system's user database.
fn account() -> Option<(OsString, PathBuf)> {
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: getpwuid_r(3) into a zeroed struct and a buffer of the size given; the
    // strings it points at live in `buf`, read before it is dropped.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut out = std::ptr::null_mut();
        let r = libc::getpwuid_r(
            libc::getuid(),
            &mut pw,
            buf.as_mut_ptr(),
            buf.len(),
            &mut out,
        );
        if r != 0 || out.is_null() || pw.pw_name.is_null() || pw.pw_dir.is_null() {
            return None;
        }
        let name = OsStr::from_bytes(std::ffi::CStr::from_ptr(pw.pw_name).to_bytes());
        let dir = OsStr::from_bytes(std::ffi::CStr::from_ptr(pw.pw_dir).to_bytes());
        Some((name.to_owned(), PathBuf::from(dir)))
    }
}

/// Replaces this process's environment with the app's (see the module docs), dropping
/// what `hidden` finds revealing. Single-threaded callers only.
pub(crate) fn apply(dirs: &Dirs, hidden: &Hidden) {
    let reveals = |value: &OsStr| hidden.reveals(value);
    let mut kept: Vec<(OsString, OsString)> = Vec::new();
    for (name, value) in env::vars_os() {
        let Some(n) = name.to_str() else { continue };
        let wanted = KEPT.contains(&n) || KEPT_PREFIXES.iter().any(|p| n.starts_with(p));
        if !wanted || DROPPED.contains(&n) {
            continue;
        }
        if PATH_LISTS.contains(&n) {
            let list: Vec<PathBuf> = env::split_paths(&value)
                .filter(|p| !reveals(p.as_os_str()))
                .collect();
            if let Ok(joined) = env::join_paths(list)
                && !joined.is_empty()
            {
                kept.push((name, joined));
            }
        } else {
            kept.push((name, value));
        }
    }
    let users_filter = |n: &OsString| {
        n.to_str()
            .is_some_and(|n| n.starts_with("VK_LOADER_LAYERS_"))
    };
    if !kept.iter().any(|(n, _)| users_filter(n)) {
        kept.extend(VULKAN_LAYERS.iter().map(|&(n, v)| (n.into(), v.into())));
    }
    kept.push(("PATH".into(), PATH.into()));
    kept.push(("XDG_CONFIG_HOME".into(), dirs.config.clone().into()));
    kept.push(("XDG_DATA_HOME".into(), dirs.data.clone().into()));
    kept.push(("XDG_CACHE_HOME".into(), dirs.cache.clone().into()));
    if let Some(prefix) = &dirs.prefix {
        kept.push(("DROIDUIN_ROOT".into(), prefix.clone().into()));
    }
    if let Some(tmp) = &dirs.tmp {
        kept.push(("TMPDIR".into(), tmp.clone().into()));
    }
    // SAFETY: single-threaded (the caller's contract): nothing else reads the environment.
    unsafe {
        for (name, _) in env::vars_os() {
            env::remove_var(name);
        }
        // Each value is copied anew, off the bytes `forget_initial` clears.
        for (name, value) in kept {
            env::set_var(name, value);
        }
    }
    forget_initial();
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Shows `name` (the Android process name: the package, or `<package>:<name>`) as this
/// process's command line, over its arguments' bytes (`arg_start`..`arg_end`, fields 48 and
/// 49 of `/proc/self/stat`), the rest zeroed. Truncated to fit. Only once nothing reads the
/// arguments any more (`main` copied them at start).
pub(crate) fn set_command_line(name: &str) {
    let Some((start, end)) = stat_range(48) else {
        return;
    };
    let len = name.len().min(end - start - 1);
    // SAFETY: the kernel's range of this process's argument strings, on its stack
    // (writable); nothing reads them any more (see above). The last byte stays NUL, so the
    // kernel shows no more than this range.
    unsafe {
        std::ptr::write_bytes(start as *mut u8, 0, end - start);
        std::ptr::copy_nonoverlapping(name.as_ptr(), start as *mut u8, len);
    }
}

/// The range of field `n` and `n + 1` of `/proc/self/stat` (start and end addresses).
fn stat_range(n: usize) -> Option<(usize, usize)> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // After the command name, which may hold spaces, field 3 on.
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<usize> = rest
        .split_whitespace()
        .map(|f| f.parse().unwrap_or(0))
        .collect();
    let (&start, &end) = (fields.get(n - 3)?, fields.get(n + 1 - 3)?);
    (start != 0 && end > start).then_some((start, end))
}

/// Clears the bytes of the environment the process started with (`env_start`..`env_end`,
/// fields 50 and 51 of `/proc/self/stat`), which `/proc/self/environ` shows. Only after
/// [`apply`] has set every variable anew: no pointer of libc's environment leads there.
fn forget_initial() {
    let Some((start, end)) = stat_range(50) else {
        return;
    };
    // SAFETY: the kernel's range of this process's initial environment strings, on its
    // stack (writable); nothing points into it any more (see above).
    unsafe { std::ptr::write_bytes(start as *mut u8, 0, end - start) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_names_count_as_path_components_only() {
        let hidden = Hidden {
            paths: vec!["/home/u".into()],
            user: Some("al".into()),
        };
        assert!(hidden.reveals(OsStr::new("/home/u/.local/share:/usr/share")));
        assert!(hidden.reveals(OsStr::new("/var/home/al/x")));
        assert!(hidden.reveals(OsStr::new("/usr/share:/srv/al")));
        assert!(!hidden.reveals(OsStr::new("/usr/share/alsa")));
        assert!(!hidden.reveals(OsStr::new("al")));
    }

    #[test]
    fn finds_paths_inside_values() {
        assert!(contains(b"/home/u/.droiduin/bin:/usr/bin", b"/home/u"));
        assert!(!contains(b"/usr/bin", b"/home/u"));
        assert!(!contains(b"anything", b""));
    }
}
