//! droiduin: run Android apps natively on Linux/Wayland.

/// `eprintln!` that writes each line with one `write` call. The std macro writes each piece of
/// its format separately, so a line from another thread or from the JVM (all share fd 2 and
/// the app log) could land in the middle of it.
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let mut line = format!($($arg)*);
        line.push('\n');
        let _ = std::io::stderr().lock().write_all(line.as_bytes());
    }};
}

mod a11y;
mod accounts;
mod apk_set;
mod app_env;
mod app_links;
mod app_locales;
mod app_log;
mod app_scope;
mod arm64_bridge;
mod audio;
mod broker;
mod bundle;
mod bus_thread;
mod camera;
mod cds;
mod components;
mod consent;
mod swapcount;
mod crash;
mod credential_selector;
mod dbus_proxy;
mod desktop;
mod device;
mod display;
mod doctor;
mod exec;
mod ffmpeg;
mod file_chooser;
mod geoclue;
mod heap_trim;
mod icons;
mod inspect;
mod install;
mod jvm;
mod launch;
mod links;
mod live_settings;
mod logcat;
mod manifest;
mod microg;
mod mpris;
mod native_libs;
mod natives;
mod ndk;
mod open_uri;
mod parent_window;
mod pinned_shortcuts;
mod pipewire_loop;
mod playback;
mod preinstalled;
mod print;
mod private_stores;
mod proc_view;
mod provider_db;
mod redact;
mod run;
mod sandbox;
mod setup;
mod shortcuts;
mod signers;
mod stop;
mod supervisor;
mod translate;
mod visibility;
mod webview;

use std::{env, error::Error, process::exit};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// This executable's path, for running it again. When it was replaced on disk while this
/// process runs (`install.sh`, or a rebuild, while an app is open), Linux names the old file
/// `<path> (deleted)`; the new file at `<path>` is the one to run.
fn self_exe() -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    if let Some(path) = exe.to_str().and_then(|s| s.strip_suffix(" (deleted)"))
        && std::path::Path::new(path).is_file()
    {
        return Ok(path.into());
    }
    Ok(exe)
}

const USAGE: &str = "usage:
  droiduin --version | -V
  droiduin accounts [list | remove <type> <name>]
  droiduin calendar|contacts|call-log <package>
  droiduin calendar|contacts|call-log move [--framework <dir>] <package> private|shared
  droiduin clear-data <package>
  droiduin component build arm64-bridge
  droiduin demo-window
  droiduin doctor [--fix] [--json]
  droiduin exec [--vm <libjvm.so>] [-J<vm-option>]... <main-class> [args...]
  droiduin install [--as-unsigned] [--replace-signers] [--allow-missing-native] [--framework <dir>]
      [--vm <libjvm.so>] [-J<vm-option>]...
      <app.apk> [<split.apk>...] | <bundle>
  droiduin list
  droiduin microg device-check [on | off]
  droiduin pinned-shortcuts <package> [remove <id>]
  droiduin run [--log] [--verbose] [--background [--process <name>]] [--framework <dir>] [--vm <libjvm.so>]
      [-J<vm-option>]... <package|app.apk>
      [--action <A>] [--data <uri|path>] [--type <mime>] [--component <class>]
      [--extra|--ei|--el|--ez <key>=<value>]... [--view <uri|path>] [--shortcut <id>]
  droiduin setup [--framework <dir>]
  droiduin stop <package>
  droiduin translate [--classpath <framework.jar>] <input.apk|.jar|.dex> <output.jar>
  droiduin uninstall [--keep-data] <package>

run starts the app with that intent (an action without a dot is android.intent.action.<A>;
--view is --action VIEW --data; --ei/--el/--ez are int/long/boolean extras), or hands it to
the app's running process; with no intent, a running app's window is raised. --log writes
the app's output to log/<package>.log in the prefix instead (earlier runs': .log.1 and .log.2).
--verbose adds Droiduin's own diagnostic lines to the output, for reporting problems (also on
when the hub's Full logs is). --background starts the app with no window for another
app's components (droiduin-system does this); it ends once nothing runs in it. --process
(internal, for droiduin-system) names the app process (an android:process of its manifest)
that start is for, in place of the main one.

accounts lists the accounts apps added (type, a tab, name; one per line), or removes one,
through droiduin-system's account manager (secrets included).

calendar prints how many calendars and events of an app are in the shared calendar store
(Calendar Storage, which every app allowed its calendar sees; the line shared <calendars>
<events>) and in its private one, the store it has when allowed its calendar privately
(private <calendars> <events>). contacts does the same for its contacts and groups (in
Contacts Storage), call-log for calls (the shared call log belongs to no app: all of it
counts). Changing the app's answer switches which store it sees; move moves its data into
the other one, stopping the app first.

component build arm64-bridge builds ARM translation's component on this computer (a few
minutes; it downloads pinned sources the first time) and installs it, as the hub's Components
page does. It first checks for the programs the build needs (clang, LLVM's tools, make,
Python 3, zstd, git, curl, patch) and names the packages that have the missing ones.

microg device-check turns microG's Google device check on or off, or prints which it is: on,
microG downloads and runs Google's device-checking code (DroidGuard, SafetyNet) and registers
this computer with Google as a device (check-in). microG makes the change itself (its setup
service, started through droiduin-system).

pinned-shortcuts lists the shortcuts of an app the user added to the app menu (id, label and
icon name, tab-separated; one per line), or removes one.

doctor checks the installation: the system (x86_64 Linux, a Wayland session, JDK 25 or
newer), the prefix and its framework, optional pieces (FFmpeg, FDK AAC, PipeWire, libpulse,
the sandbox, the desktop keyring), the hub, the components (and ARM translation turned on
without its component) and the installed apps. It changes nothing;
--fix also repairs what Droiduin can rebuild by itself (desktop entries, stale caches,
missing prefix folders, the broker's systemd units), then checks again. It never
deletes app data, installs or downloads anything, or stops apps. --json prints the result as
JSON. It exits with status 1 when something required is broken.

stop ends a running app and all its processes, even one that hangs (SIGTERM, then SIGKILL
after 2 s); the hub then shows it as stopped, not crashed.

install takes an APK, or a base APK and its split APKs (config splits such as
split_config.xxhdpi.apk, feature splits) in any order; splits alone are added to the installed
app of the same version code. A bundle (.apkm, .apks, .xapk: a zip of a base APK and its
splits) installs the base and the splits for this device: the native code split for its ABI
(refused when the bundle has others only), and every density, language and feature split;
an .xapk's OBB expansion files go to the app's OBB dir.

install refuses an app whose native code for this PC (x86_64) is incomplete: libraries the
app has for ARM (arm64-v8a, else armeabi-v7a) are missing for x86_64, or, given an x86_64
split and no ARM one, its code loads libraries by name that no APK has. Such an app needs ARM
translation (experimental: the Hub's Developer page turns it on, and its component is on the
Components page), which runs the app's arm64-v8a libraries: all of them for an app with ARM
code only, else only those x86_64 lacks. --allow-missing-native installs the app without (it
fails when it loads a missing library).

install checks signatures as Android does. An unsigned APK installs, but nothing proves who
made it, and any later unsigned build of the same package can replace it. An APK whose
signature doesn't verify (changed after it was signed) is refused; --as-unsigned installs it
without its signature, as unsigned: it can't claim its developer's identity, updates,
signature permissions or microG's trust. An update signed by someone other than the installed
app's developer is refused; --replace-signers installs it anyway and it keeps the app's data,
accounts and permissions, which a look-alike could steal (uninstalling first is the safe way).
Each of these flags is for this one install only, and never for an app's own installs.

The prefix is $DROIDUIN_ROOT (default ~/.droiduin); desktop entries and icons go to
$XDG_DATA_HOME (default ~/.local/share).

setup installs this binary to <prefix>/bin and the framework (framework.jar,
framework-res.apk, fonts/) to <prefix>/system/framework, which run and install use without
--framework. The framework comes from --framework <dir>, else ../framework beside this
binary (target/framework for a cargo build). A droiduin-hub beside this binary is installed
too, with a desktop entry, and the source tree's bridge/ (ARM translation's build) to
<prefix>/system/bridge.";

include!(concat!(env!("OUT_DIR"), "/version.rs"));

/// Reports panics as one error line, `E/droiduin: thread '<name>' panicked at <file:line:col>:
/// <message>`, then the message's further lines and the backtrace when `RUST_BACKTRACE`
/// asks for one, indented: so all of it goes to the app's log in every mode, as the lines
/// of one entry (`app_log`), and the hub names it as the crash's reason
/// (`prefix::last_exit::reason`). One `write`, as [`eprintln!`] does: std's own report
/// comes in pieces, which a line of another thread could split. Set before anything else,
/// so every process this one forks (the app's, the log writer) inherits it.
fn report_panics() {
    std::panic::set_hook(Box::new(|info| {
        use std::io::Write as _;
        let thread = std::thread::current();
        let message = info.payload_as_str().unwrap_or("Box<dyn Any>");
        let location = info.location().map(ToString::to_string);
        let backtrace = std::backtrace::Backtrace::capture();
        let backtrace = match backtrace.status() {
            std::backtrace::BacktraceStatus::Captured => Some(backtrace.to_string()),
            _ => None,
        };
        let text = panic_report(
            thread.name().unwrap_or("<unnamed>"),
            location.as_deref(),
            message,
            backtrace.as_deref(),
        );
        let _ = std::io::stderr().lock().write_all(text.as_bytes());
    }));
}

/// The lines [`report_panics`] writes.
fn panic_report(
    thread: &str,
    location: Option<&str>,
    message: &str,
    backtrace: Option<&str>,
) -> String {
    let mut text = format!("E/droiduin: thread '{thread}' panicked");
    if let Some(location) = location {
        text.push_str(" at ");
        text.push_str(location);
    }
    let mut lines = message.lines();
    text.push_str(": ");
    text.push_str(lines.next().unwrap_or_default());
    text.push('\n');
    for line in lines.chain(backtrace.into_iter().flat_map(str::lines)) {
        text.push('\t');
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// Commands that use the prefix on the user's behalf: a system installation's binary sets the
/// prefix up first when it isn't yet (`setup::ensure_set_up`). Not the internal commands
/// setup itself runs, nor `doctor`, which reports it, nor `pinned-shortcuts`, which reads
/// only the app menu (the hub runs it while it draws).
const SETS_UP: &[&str] = &[
    "accounts",
    "call-log",
    "calendar",
    "clear-data",
    "component",
    "contacts",
    "install",
    "list",
    "microg",
    "run",
    "stop",
    "uninstall",
];

fn main() {
    report_panics();
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().is_some_and(|c| SETS_UP.contains(&c.as_str())) {
        setup::ensure_set_up();
    }
    let result = match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("droiduin {VERSION}");
            Ok(())
        }
        Some("accounts") => accounts::run(&args[1..]),
        Some(store) if private_stores::is_command(store) => private_stores::run(store, &args[1..]),
        // Internal: `run` starts it in the background.
        Some("aot-cache") => cds::create(&args[1..]),
        // Internal: `setup` and `run` start it in the background.
        Some("aot-base") => cds::base::create(&args[1..]),
        // Internal: the login unit `droiduin-boot.service` runs it.
        Some("boot-completed") => broker::boot_completed(&args[1..]),
        // Internal: `install` and `aot-cache` run helpers through it.
        Some("confine") => sandbox::confine::run(&args[1..]),
        Some("clear-data") => install::clear_data(&args[1..]),
        Some("component") => arm64_bridge::build::run(&args[1..]),
        Some("demo-window") => display::demo::run(&args[1..]),
        // Internal: the framework runs it when the app's shortcuts change.
        Some("desktop-entry") => install::desktop_entry(&args[1..]),
        Some("doctor") => doctor::run(&args[1..]),
        Some("exec") => exec::run(&args[1..]),
        // Internal: `install` runs it, confined.
        Some("export-icons") => icons::export(&args[1..]),
        Some("exec-native") => ndk::exec::run(&args[1..]),
        // Internal: the hub's install prompt.
        Some("inspect") => inspect::run(&args[1..]),
        Some("install") => install::install(&args[1..]),
        Some("list") => install::list(&args[1..]),
        Some("microg") => microg::run(&args[1..]),
        // Internal: the sandbox host runs it when an app's encoder cache is stale.
        Some("media-codecs") => ffmpeg::encoder_cache::run(&args[1..]),
        // Internal: the hub's "Open supported files".
        Some("open-files") => install::open_files(&args[1..]),
        Some("pinned-shortcuts") => pinned_shortcuts::run(&args[1..]),
        // Internal: run confined for images an app hands the host.
        Some("reencode-png") => icons::reencode_main(&args[1..]),
        Some("run") => run::run(&args[1..]),
        // Internal: `run` starts it for a sandboxed app.
        Some("sandbox-host") => sandbox::host_main(&args[1..]),
        Some("setup") => setup::run(&args[1..]),
        Some("stop") => stop::run(&args[1..]),
        // Internal: `consent` starts it for a permission prompt or the account chooser.
        Some("system-dialog") => display::system_dialog::run(&args[1..]),
        Some("translate") => translate::run(&args[1..]),
        // Internal: an app's VPN owner starts it (`sandbox::net::vpn`).
        Some("vpn-net") => sandbox::net::vpn::holder::main(&args[1..]),
        // Internal: `run` runs it before the sandbox when the app's translation is stale.
        Some("translate-app") => install::translate_app(&args[1..]),
        // Internal: `setup` runs it for microG's packages.
        Some("translate-installed") => install::translate_installed(&args[1..]),
        Some("uninstall") => install::uninstall(&args[1..]),
        // Internal: droiduin-system runs it when an app's App Link checks are due.
        Some("verify-links") => app_links::verify_due(&args[1..]),
        _ => Err(USAGE.into()),
    };
    if let Err(e) = result {
        eprintln!("droiduin: {e}");
        exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::panic_report;

    #[test]
    fn a_panic_is_one_error_line_and_its_continuations() {
        assert_eq!(
            panic_report("main", Some("src/run.rs:12:5"), "no uid", None),
            "E/droiduin: thread 'main' panicked at src/run.rs:12:5: no uid\n"
        );
        assert_eq!(
            panic_report(
                "<unnamed>",
                None,
                "two\nlines",
                Some("   0: f\n             at src/a.rs:1:2\n")
            ),
            "E/droiduin: thread '<unnamed>' panicked: two\n\tlines\n\t   0: f\n\t             at src/a.rs:1:2\n"
        );
    }
}
