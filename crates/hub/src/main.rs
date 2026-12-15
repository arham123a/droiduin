//! droiduin-hub: a native window (GPUI + gpui-component) to manage installed Droiduin apps and
//! the prefix's Android global settings. Pages: Apps (`apps`, with each app's permissions),
//! Monitor (`monitor`: what the apps use now, sampled while it shows), Privacy (`privacy`:
//! runtime permission defaults, the custom location, apps per permission), Networking
//! (`networking`: the network apps see, each app's network access, IP block rules, DNS,
//! proxies, the activity log), Links (`links`: schemes several apps open, and the desktop's
//! default for each), Appearance and Developer (`preferences`), Windows (`windows`: the size
//! app windows open at), Speech (`tts`: text-to-speech engines and voices), Google Play
//! services (`play_services`: microG's accounts and settings; in the sidebar only while microG
//! is installed), Developer, Components (`components`: the parts downloaded separately: the
//! WebView engine, Natural voices and microG), Diagnostics (`diagnostics`: what `droiduin
//! doctor` finds, checked each time the page opens), About (`about`). The theme follows the
//! effective night mode, font scale and accent color (`theme`). Speech's "Get Natural voices"
//! opens Components at Natural voices, and installing or removing them updates Speech.
//! Where the compositor leaves the window's decorations to it (GNOME), the hub draws its own
//! title bar (`title_bar`).
//!
//! `droiduin-hub --install APK` opens the hub and installs `APK` as if it had been picked
//! with "Install APK…" (for "open with" and headless tests, where the portal file chooser
//! is unavailable). `--page apps|app:<package>|monitor|privacy|passwords|networking|links|preferences|windows|speech|developer|components|components:<entry>|diagnostics|play-services|about`
//! opens that page (`app:<package>`: the app's own page under Apps; `components:<entry>`:
//! Components scrolled to that entry, `webview`, `natural` or `microg`; `play-services`:
//! Components at microG's entry while microG isn't installed); apps' Android settings intents
//! (`Settings.ACTION_*`, the text-to-speech settings, and `ACTION_INSTALL_TTS_DATA` at
//! `components:natural`) arrive this way. `--install` without an APK (the desktop entry's
//! `--install %f` launched from the menu) opens the hub.
//!
//! A page opened from another (an app's page under Apps, with its "← Apps" button) goes back
//! on Esc (unless what has the focus uses Esc itself: an open menu or dialog closes, a text
//! field clears) and on the mouse's back button. There is no forward history, so the forward
//! button does nothing.
//!
//! `droiduin-hub --version` prints the version `droiduin --version` does.
//!
//! One hub per prefix (`prefix::instance`, `hub.sock` in the prefix): a later `droiduin-hub`
//! hands its arguments to the running one, which installs and switches page as if it had been
//! started with them, raises its window, and exits.

mod about;
mod ago;
mod app_list;
mod apps;
mod brand;
mod components;
mod device;
mod diagnostics;
mod documents;
mod fps;
mod http;
mod install_prompt;
mod language;
mod links;
mod map_link;
mod monitor;
mod native_code;
mod networking;
mod open_by_default;
mod packages;
mod passwords;
mod paths;
mod pickers;
mod pinned_shortcuts;
mod play_services;
mod preferences;
mod prefs;
mod privacy;
mod protection;
mod running;
mod sandbox;
mod store_move;
mod theme;
mod title_bar;
mod toc;
mod tts;
mod ui;
mod window_presets;
mod windows;

use std::{ffi::OsString, path::PathBuf, sync::Arc};

use gpui::{
    App, AppContext as _, Application, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, KeyBinding, MouseButton, NavigationDirection, ParentElement as _, Pixels, Render,
    SharedString, Styled as _, Task, Window, WindowOptions, div, prelude::FluentBuilder as _, px,
    size,
};
use gpui_component::{
    ActiveTheme as _, Icon, IconName, Root, Theme, ThemeMode, h_flex,
    sidebar::{Sidebar, SidebarCollapsible, SidebarMenu, SidebarMenuItem},
    v_flex,
};

use crate::{
    about::AboutPage,
    apps::{AppsPage, ShowComponent, ShowNetworkActivity},
    brand::Logo,
    components::{self as component_page, ComponentsPage},
    diagnostics::DiagnosticsPage,
    links::LinksPage,
    monitor::{MonitorPage, OpenApp},
    networking::NetworkingPage,
    passwords::PasswordsPage,
    play_services::PlayServicesPage,
    preferences::{AppearancePage, DeveloperPage},
    prefs::Prefs,
    privacy::PrivacyPage,
    tts::{GetNaturalVoices, SpeechPage},
    windows::WindowsPage,
};

include!(concat!(env!("OUT_DIR"), "/version.rs"));

gpui::actions!(
    hub,
    [
        /// Back to the page the current one was opened from (Esc).
        GoBack
    ]
);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Page {
    Apps,
    Monitor,
    Privacy,
    Passwords,
    Networking,
    Links,
    Appearance,
    Windows,
    Speech,
    Developer,
    Components,
    Diagnostics,
    PlayServices,
    About,
}

impl Page {
    /// The sidebar's order.
    const ALL: [Page; 14] = [
        Page::Apps,
        Page::Monitor,
        Page::Privacy,
        Page::Passwords,
        Page::Networking,
        Page::Links,
        Page::Appearance,
        Page::Windows,
        Page::Speech,
        Page::PlayServices,
        Page::Developer,
        Page::Components,
        Page::Diagnostics,
        Page::About,
    ];

    fn title(self) -> &'static str {
        match self {
            Page::Apps => "Apps",
            Page::Monitor => "Monitor",
            Page::Privacy => "Privacy",
            Page::Passwords => "Passwords & passkeys",
            Page::Networking => "Networking",
            Page::Links => "Links",
            Page::Appearance => "Appearance",
            Page::Windows => "Windows",
            Page::Speech => "Speech",
            Page::Developer => "Developer",
            Page::Components => "Components",
            Page::Diagnostics => "Diagnostics",
            Page::PlayServices => "Google Play services",
            Page::About => "About",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Page::Apps => IconName::LayoutDashboard,
            Page::Monitor => IconName::Cpu,
            Page::Privacy => IconName::EyeOff,
            Page::Passwords => return gpui_kit_assets::IconName::KeyRound.into(),
            Page::Networking => return gpui_kit_assets::IconName::Wifi.into(),
            Page::Links => IconName::ExternalLink,
            Page::Appearance => IconName::Palette,
            Page::Windows => IconName::WindowRestore,
            Page::Speech => return gpui_kit_assets::IconName::Speech.into(),
            Page::Developer => IconName::SquareTerminal,
            Page::Components => IconName::Globe,
            Page::Diagnostics => IconName::CircleCheck,
            Page::PlayServices => IconName::CircleUser,
            Page::About => IconName::Info,
        }
        .into()
    }
}

struct Hub {
    page: Page,
    /// Held by the window's content when nothing in it takes the keys, so Esc reaches the hub.
    focus: FocusHandle,
    apps: Entity<AppsPage>,
    monitor: Entity<MonitorPage>,
    privacy: Entity<PrivacyPage>,
    passwords: Entity<PasswordsPage>,
    networking: Entity<NetworkingPage>,
    links: Entity<LinksPage>,
    appearance: Entity<AppearancePage>,
    windows: Entity<WindowsPage>,
    speech: Entity<SpeechPage>,
    developer: Entity<DeveloperPage>,
    components: Entity<ComponentsPage>,
    diagnostics: Entity<DiagnosticsPage>,
    play_services: Entity<PlayServicesPage>,
    about: Entity<AboutPage>,
    /// The settings store, for the FPS readout's switch.
    prefs: Entity<Prefs>,
    /// The running game's presented rate, shown while the setting is on and a
    /// session presents (`fps.rs`), `None` otherwise.
    fps_text: Option<SharedString>,
    /// The readout's sampler, while the setting is on.
    fps_task: Option<Task<()>>,
    /// The frame-log reader, shared with the sampling task (`fps.rs`).
    fps: fps::Shared,
    /// Whether the last frame drew the Hub's own title bar (`title_bar`), to log changes.
    title_bar: bool,
    _subscriptions: Vec<gpui::Subscription>,
}

impl Hub {
    /// What a command line asks for: install an APK, then show a page (and an app).
    fn apply(&mut self, args: Args, cx: &mut Context<Self>) {
        if let Some(apk) = &args.install {
            self.apps.update(cx, |p, cx| p.install_apk(apk, cx));
        }
        // An APK's install prompt shows under Apps.
        let Some((page, detail)) = args
            .page
            .or_else(|| args.install.is_some().then_some((Page::Apps, None)))
        else {
            return;
        };
        match (page, detail) {
            (Page::Apps, Some(package)) => {
                self.apps.update(cx, |p, cx| p.show_package(&package, cx))
            }
            (Page::Components, Some(entry)) => {
                self.components.update(cx, |p, cx| p.focus(&entry, cx))
            }
            _ => {}
        }
        self.show(page, cx);
    }

    /// Back from a page opened from another (an app's page: to the list); whether there was
    /// one to go back from. `how` (the key or button) is logged.
    fn go_back(&mut self, how: &str, cx: &mut Context<Self>) -> bool {
        let back = self.page == Page::Apps && self.apps.update(cx, |p, cx| p.show_list(cx));
        if back {
            eprintln!("hub: back ({how})");
        }
        back
    }

    /// `page`'s sections, listed under it in the sidebar, for a page that has them.
    fn toc<'a>(&self, page: Page, cx: &'a App) -> Option<&'a toc::Toc> {
        match page {
            Page::Privacy => Some(self.privacy.read(cx).toc()),
            Page::Networking => Some(self.networking.read(cx).toc()),
            Page::Windows => Some(self.windows.read(cx).toc()),
            Page::Components => Some(self.components.read(cx).toc()),
            _ => None,
        }
    }

    /// Whether `page` is offered: Google Play services only while microG is installed.
    fn offers(&self, page: Page, cx: &App) -> bool {
        page != Page::PlayServices || self.components.read(cx).microg_installed()
    }

    /// Switches to `page`; to Components at microG's entry instead of Google Play services
    /// while microG isn't installed.
    fn show(&mut self, mut page: Page, cx: &mut Context<Self>) {
        if !self.offers(page, cx) {
            page = Page::Components;
            self.components
                .update(cx, |p, cx| p.focus(component_page::microg::KEY, cx));
        }
        if page == Page::Speech {
            self.speech.update(cx, |p, cx| p.shown(cx));
        }
        if page == Page::PlayServices {
            self.play_services.update(cx, |p, cx| p.shown(cx));
        }
        if page == Page::Diagnostics {
            self.diagnostics.update(cx, |p, cx| p.shown(cx));
        }
        self.monitor
            .update(cx, |p, cx| p.set_shown(page == Page::Monitor, cx));
        self.apps
            .update(cx, |p, cx| p.set_shown(page == Page::Apps, cx));
        self.networking
            .update(cx, |p, cx| p.set_shown(page == Page::Networking, cx));
        if self.page != page {
            eprintln!("hub: page {}", page.title());
            self.page = page;
            cx.notify();
        }
    }

    /// Samples the running game's frame rate while the setting shows it: the
    /// game's frame log (`fps`) is read every second on the background
    /// executor, and the readout hides whenever the rate is not there. The
    /// game process is not touched; the lines are already written on its
    /// frame path.
    fn update_fps_sampling(&mut self, cx: &mut Context<Self>) {
        if !self.prefs.read(cx).store().show_fps() {
            if self.fps_task.take().is_some() {
                eprintln!("hub: fps counter paused");
            }
            self.fps_text = None;
            cx.notify();
            return;
        }
        if self.fps_task.is_some() {
            return;
        }
        eprintln!("hub: fps counter sampling");
        let counter = Arc::clone(&self.fps);
        self.fps_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let counter = counter.clone();
                let text = cx
                    .background_spawn(async move {
                        counter
                            .lock()
                            .unwrap()
                            .poll()
                            .map(|rate| SharedString::from(format!("{rate:.0} fps")))
                    })
                    .await;
                if this
                    .update(cx, |hub, cx| {
                        hub.fps_text = text;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(fps::INTERVAL).await;
            }
        }));
    }
}

impl Render for Hub {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // microG was removed (from the command line) while its page was showing.
        if !self.offers(self.page, cx) {
            self.page = Page::Components;
        }
        let pages = Page::ALL.into_iter().filter(|page| self.offers(*page, cx));
        let menu = SidebarMenu::new().children(
            pages
                .map(|page| {
                    let item = SidebarMenuItem::new(page.title())
                        .icon(page.icon())
                        .active(self.page == page)
                        .on_click(cx.listener(move |hub, _, window, cx| {
                            if hub.page == page {
                                // Apps again, from an app's page: back to the list; a page
                                // with sections: back to its top.
                                if page == Page::Apps {
                                    hub.apps.update(cx, |p, cx| _ = p.show_list(cx));
                                }
                                if let Some(toc) = hub.toc(page, cx) {
                                    toc.jump(0, window);
                                }
                            } else {
                                hub.show(page, cx);
                            }
                            draw_now(window, cx);
                        }));
                    // The page's sections under it while it shows: one level only.
                    match self.toc(page, cx).filter(|_| self.page == page) {
                        Some(toc) => {
                            let current = toc.current();
                            item.default_open(true)
                                .children(toc.titles().iter().enumerate().map(|(i, title)| {
                                    SidebarMenuItem::new(*title).active(i == current).on_click(
                                        cx.listener(move |hub, _, window, cx| {
                                            if let Some(toc) = hub.toc(page, cx) {
                                                toc.jump(i, window);
                                            }
                                        }),
                                    )
                                }))
                        }
                        None => item,
                    }
                })
                .collect::<Vec<_>>(),
        );
        // A narrow window keeps the sidebar to its icons, leaving the page room.
        let narrow = window.viewport_size().width < NARROW;
        let title_bar = title_bar::shown(window);
        if title_bar != self.title_bar {
            self.title_bar = title_bar;
            eprintln!(
                "hub: own title bar {}",
                if title_bar { "shown" } else { "hidden" }
            );
        }
        let logo = match narrow {
            true => brand::logo(Logo::Mascot, size(px(16.), px(16.)), window, cx),
            false => brand::logo(Logo::Horizontal, size(px(139.), px(20.)), window, cx),
        };
        // The readout shows on every page while it has something to show: the
        // rate is there only while a session presents.
        let fps_text = self
            .fps_text
            .clone()
            .filter(|_| self.prefs.read(cx).store().show_fps());
        let content = match self.page {
            Page::Apps => self.apps.clone().into_any_element(),
            Page::Monitor => self.monitor.clone().into_any_element(),
            Page::Privacy => self.privacy.clone().into_any_element(),
            Page::Passwords => self.passwords.clone().into_any_element(),
            Page::Networking => self.networking.clone().into_any_element(),
            Page::Links => self.links.clone().into_any_element(),
            Page::Appearance => self.appearance.clone().into_any_element(),
            Page::Windows => self.windows.clone().into_any_element(),
            Page::Speech => self.speech.clone().into_any_element(),
            Page::Developer => self.developer.clone().into_any_element(),
            Page::Components => self.components.clone().into_any_element(),
            Page::Diagnostics => self.diagnostics.clone().into_any_element(),
            Page::PlayServices => self.play_services.clone().into_any_element(),
            Page::About => self.about.clone().into_any_element(),
        };
        v_flex()
            .id("hub")
            .track_focus(&self.focus)
            .key_context("Hub")
            .on_action(cx.listener(
                |hub, _: &GoBack, window, cx| match hub.go_back("escape", cx) {
                    true => draw_now(window, cx),
                    false => cx.propagate(),
                },
            ))
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|hub, _, window, cx| {
                    if hub.go_back("mouse", cx) {
                        cx.stop_propagation();
                        draw_now(window, cx);
                    }
                }),
            )
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .when(title_bar, |hub| hub.child(title_bar::title_bar(cx)))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        Sidebar::new("nav")
                            .collapsible(SidebarCollapsible::Icon)
                            .collapsed(narrow)
                            .header(div().p_2().child(logo))
                            .child(menu),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .children(fps_text.map(|text| {
                                h_flex()
                                    .justify_end()
                                    .px_2()
                                    .py_1()
                                    .border_b_1()
                                    .border_color(cx.theme().border)
                                    .text_color(cx.theme().muted_foreground)
                                    .text_xs()
                                    .child(text)
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .child(content),
                            ),
                    ),
            )
    }
}

/// Below this window width, the sidebar shows only its icons.
const NARROW: Pixels = px(800.);

/// Lays out the window again as soon as the current event is handled, instead of at the
/// next frame callback.
///
/// GPUI hit-tests mouse events against the last drawn frame, and `notify` only redraws on
/// the compositor's next frame callback. A click that arrives before then (e.g. right
/// after switching pages) would land on the old page's controls. The deferred draw runs
/// once the event dispatch has returned; the frame callback then only presents it.
fn draw_now(window: &Window, cx: &mut App) {
    window.defer(cx, |window, cx| window.draw(cx).clear(cx));
}

const USAGE: &str = "usage: droiduin-hub --version | [--install APK] \
    [--page apps|app:<package>|monitor|privacy|passwords|networking|links|preferences|windows|speech|developer|components|components:<entry>|diagnostics|play-services|about]";

/// What the command line asks for.
#[derive(Debug, Default, PartialEq)]
struct Args {
    /// The APK named by `--install`.
    install: Option<PathBuf>,
    /// The page named by `--page`, and for `app:<package>` the package, for
    /// `components:<entry>` the entry.
    page: Option<(Page, Option<String>)>,
}

fn parse_page(name: &str) -> Result<(Page, Option<String>), String> {
    Ok(match name {
        "apps" => (Page::Apps, None),
        "monitor" => (Page::Monitor, None),
        "privacy" => (Page::Privacy, None),
        "passwords" => (Page::Passwords, None),
        "networking" => (Page::Networking, None),
        "links" => (Page::Links, None),
        "preferences" | "appearance" => (Page::Appearance, None),
        "windows" => (Page::Windows, None),
        "speech" => (Page::Speech, None),
        "developer" => (Page::Developer, None),
        "components" => (Page::Components, None),
        "diagnostics" => (Page::Diagnostics, None),
        "play-services" => (Page::PlayServices, None),
        "about" => (Page::About, None),
        _ => match (name.strip_prefix("app:"), name.strip_prefix("components:")) {
            (Some(package), _) if !package.is_empty() => (Page::Apps, Some(package.to_owned())),
            (_, Some(entry)) if ComponentsPage::has(entry) => {
                (Page::Components, Some(entry.to_owned()))
            }
            _ => return Err(format!("unknown page {name}")),
        },
    })
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    let mut args = args.into_iter();
    let mut out = Args::default();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            // Without an APK: `--install %f` from the menu, with no file.
            Some("--install") if out.install.is_none() => {
                out.install = args.next().map(PathBuf::from);
            }
            Some("--page") if out.page.is_none() => match args.next() {
                Some(page) => out.page = Some(parse_page(&page.to_string_lossy())?),
                None => return Err("--page needs a page".into()),
            },
            _ => return Err(format!("unexpected argument {}", arg.display())),
        }
    }
    Ok(out)
}

/// `args` as a command line for the running hub: the APK path absolute (its working
/// directory differs).
fn message(args: &Args) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(apk) = &args.install {
        let apk = std::path::absolute(apk).unwrap_or_else(|_| apk.clone());
        out.extend(["--install".to_owned(), apk.display().to_string()]);
    }
    if let Some((page, package)) = &args.page {
        let name = match (page, package) {
            (Page::Components, Some(entry)) => format!("components:{entry}"),
            (_, Some(package)) => format!("app:{package}"),
            (Page::Apps, None) => "apps".into(),
            (Page::Monitor, None) => "monitor".into(),
            (Page::Privacy, None) => "privacy".into(),
            (Page::Passwords, None) => "passwords".into(),
            (Page::Networking, None) => "networking".into(),
            (Page::Links, None) => "links".into(),
            (Page::Appearance, None) => "preferences".into(),
            (Page::Windows, None) => "windows".into(),
            (Page::Speech, None) => "speech".into(),
            (Page::Developer, None) => "developer".into(),
            (Page::Components, None) => "components".into(),
            (Page::Diagnostics, None) => "diagnostics".into(),
            (Page::PlayServices, None) => "play-services".into(),
            (Page::About, None) => "about".into(),
        };
        out.extend(["--page".to_owned(), name]);
    }
    out
}

/// Serves later hubs' command lines on a thread, as [`Args`] on the returned channel.
fn serve(primary: prefix::instance::Primary) -> async_channel::Receiver<Args> {
    let (tx, rx) = async_channel::unbounded();
    std::thread::spawn(move || {
        loop {
            let request = match primary.accept() {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("hub: request dropped: {e}");
                    continue;
                }
            };
            let args = parse_args(request.message.iter().map(OsString::from));
            let reply = match args {
                Ok(args) => {
                    eprintln!("hub: started again: {:?}", request.message);
                    if tx.send_blocking(args).is_err() {
                        return;
                    }
                    "ok".to_owned()
                }
                Err(e) => format!("failed: {e}"),
            };
            _ = request.reply(&reply);
        }
    });
    rx
}

fn main() {
    let started = std::time::Instant::now();
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "--version" || a == "-V")
    {
        println!("droiduin-hub {VERSION}");
        return;
    }
    // Before GPUI's renderer (wgpu: Vulkan, and GL over EGL) loads any driver; the apps the
    // hub starts inherit it.
    // SAFETY: no other thread runs yet.
    if let Some(gpu) = unsafe { gpu_driver::select() } {
        eprintln!("hub: GPU drivers for {gpu}");
    }
    eprintln!("hub: version {VERSION}");
    let args = parse_args(std::env::args_os().skip(1)).unwrap_or_else(|e| {
        eprintln!("droiduin-hub: {e}\n{USAGE}");
        std::process::exit(2);
    });
    let prefix = prefix::Prefix::from_env().unwrap_or_else(|e| {
        eprintln!("hub: {e}");
        std::process::exit(1);
    });
    let later = match prefix::instance::claim(&prefix.root, "hub", &message(&args)) {
        Ok(prefix::instance::Instance::Primary(primary)) => serve(primary),
        Ok(prefix::instance::Instance::Forwarded(reply)) => {
            eprintln!("hub: already running: {reply}");
            return;
        }
        Err(e) => {
            eprintln!("hub: {e}");
            std::process::exit(1);
        }
    };
    let app =
        Application::with_platform(gpui_platform::current_platform(false)).with_assets(ui::Assets);
    // The first command line, applied once the window exists.
    let first_page = args.page.as_ref().map_or(Page::Apps, |p| p.0);
    let pending = std::cell::RefCell::new(args);
    app.run(move |cx: &mut App| {
        gpui_component::init(cx);
        cx.bind_keys([KeyBinding::new("escape", GoBack, Some("Hub"))]);
        let prefs = Prefs::new(cx, &prefix.root);
        Theme::change(ThemeMode::Light, None, cx);
        let base = theme::BaseFontSizes::of(cx);
        theme::apply(&prefs, base, cx);
        cx.observe(&prefs, move |prefs, cx| theme::apply(&prefs, base, cx))
            .detach();
        let options = WindowOptions {
            app_id: Some("droiduin-hub".into()),
            window_bounds: Some(gpui::WindowBounds::centered(
                // The sidebar (255) plus a full-width page column (760, four app tiles a
                // row) and its scrollbar.
                gpui::size(gpui::px(1040.), gpui::px(640.)),
                cx,
            )),
            window_min_size: Some(gpui::size(gpui::px(480.), gpui::px(360.))),
            ..Default::default()
        };
        cx.open_window(options, |window, cx| {
            window.set_window_title(title_bar::TITLE);
            let apps = cx.new(|cx| AppsPage::new(prefix.clone(), prefs.clone(), window, cx));
            let page = first_page;
            eprintln!("hub: page {}", page.title());
            let later = later.clone();
            let speech = cx.new(|cx| SpeechPage::new(&prefix, prefs.clone(), cx));
            let components = cx.new(|cx| ComponentsPage::new(&prefix, prefs.clone(), cx));
            let monitor = cx.new(|cx| MonitorPage::new(prefix.clone(), prefs.clone(), window, cx));
            let diagnostics = cx.new(|_| DiagnosticsPage::new());
            let developer = cx.new(|cx| DeveloperPage::new(&prefix, prefs.clone(), window, cx));
            let networking =
                cx.new(|cx| NetworkingPage::new(prefix.clone(), prefs.clone(), window, cx));
            let hub = cx.new(|cx| {
                cx.spawn_in(window, async move |hub: gpui::WeakEntity<Hub>, cx| {
                    while let Ok(args) = later.recv().await {
                        _ = hub.update_in(cx, |hub, window, cx| {
                            hub.apply(args, cx);
                            window.activate_window();
                        });
                    }
                })
                .detach();
                let fps_counter = fps::shared(prefix.log_dir());
                let mut hub = Hub {
                    page,
                    focus: cx.focus_handle(),
                    apps: apps.clone(),
                    monitor: monitor.clone(),
                    privacy: cx
                        .new(|cx| PrivacyPage::new(prefix.clone(), prefs.clone(), window, cx)),
                    passwords: cx.new(|_| PasswordsPage::new(prefix.clone())),
                    networking: networking.clone(),
                    links: cx.new(|cx| LinksPage::new(prefix.clone(), prefs.clone(), cx)),
                    appearance: cx.new(|cx| AppearancePage::new(prefs.clone(), window, cx)),
                    windows: cx
                        .new(|cx| WindowsPage::new(prefix.clone(), prefs.clone(), window, cx)),
                    speech: speech.clone(),
                    developer: developer.clone(),
                    components: components.clone(),
                    diagnostics: diagnostics.clone(),
                    play_services: cx.new(|cx| PlayServicesPage::new(window, cx)),
                    about: cx.new(|_| AboutPage::new(&prefix)),
                    prefs: prefs.clone(),
                    fps_text: None,
                    fps_task: None,
                    fps: fps_counter.clone(),
                    title_bar: false,
                    _subscriptions: vec![
                        cx.subscribe_in(&monitor, window, |hub, _, e: &OpenApp, window, cx| {
                            hub.apps.update(cx, |p, cx| p.show_package(&e.0, cx));
                            hub.show(Page::Apps, cx);
                            draw_now(window, cx);
                        }),
                        cx.subscribe_in(&networking, window, |hub, _, e: &OpenApp, window, cx| {
                            hub.apps.update(cx, |p, cx| p.show_package(&e.0, cx));
                            hub.show(Page::Apps, cx);
                            draw_now(window, cx);
                        }),
                        cx.subscribe_in(
                            &apps,
                            window,
                            |hub, _, e: &ShowNetworkActivity, window, cx| {
                                hub.networking.update(cx, |p, cx| p.show_activity(&e.0, cx));
                                hub.show(Page::Networking, cx);
                                draw_now(window, cx);
                            },
                        ),
                        cx.subscribe_in(&apps, window, |hub, _, e: &ShowComponent, window, cx| {
                            hub.components.update(cx, |p, cx| p.focus(e.0, cx));
                            hub.show(Page::Components, cx);
                            draw_now(window, cx);
                        }),
                        cx.subscribe_in(
                            &developer,
                            window,
                            |hub, _, e: &ShowComponent, window, cx| {
                                hub.components.update(cx, |p, cx| p.focus(e.0, cx));
                                hub.show(Page::Components, cx);
                                draw_now(window, cx);
                            },
                        ),
                        cx.subscribe_in(
                            &diagnostics,
                            window,
                            |hub, _, e: &ShowComponent, window, cx| {
                                hub.components.update(cx, |p, cx| p.focus(e.0, cx));
                                hub.show(Page::Components, cx);
                                draw_now(window, cx);
                            },
                        ),
                        cx.subscribe_in(
                            &speech,
                            window,
                            |hub, _, _: &GetNaturalVoices, window, cx| {
                                hub.components
                                    .update(cx, |p, cx| p.focus(component_page::natural::KEY, cx));
                                hub.show(Page::Components, cx);
                                draw_now(window, cx);
                            },
                        ),
                        cx.subscribe_in(
                            &components,
                            window,
                            |hub, _, e: &component_page::Event, window, cx| match e {
                                component_page::Event::NaturalVoicesChanged => {
                                    hub.speech.update(cx, |p, cx| p.natural_voices_changed(cx))
                                }
                                component_page::Event::ShowPlayServices => {
                                    hub.show(Page::PlayServices, cx);
                                    draw_now(window, cx);
                                }
                            },
                        ),
                        // The sidebar offers Google Play services while microG is installed.
                        cx.observe(&components, |_, _, cx| cx.notify()),
                    ],
                };
                hub.update_fps_sampling(cx);
                cx.observe(&prefs, |hub, _, cx| hub.update_fps_sampling(cx))
                    .detach();
                hub
            });
            let focus = hub.read(cx).focus.clone();
            window.focus(&focus, cx);
            let first = std::mem::take(&mut *pending.borrow_mut());
            hub.update(cx, |hub, cx| {
                hub.apply(first, cx);
                // Without a page asked for (no `show` yet): the Apps page.
                let on_apps = hub.page == Page::Apps;
                hub.apps.update(cx, |p, cx| p.set_shown(on_apps, cx));
            });
            window.on_next_frame(move |_, _| {
                eprintln!("hub: first frame after {:?}", started.elapsed());
            });
            cx.new(|cx| Root::new(hub, window, cx))
        })
        .expect("opening the window failed");
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn install_flag_names_one_apk() {
        assert_eq!(parse(&[]), Ok(Args::default()));
        assert_eq!(
            parse(&["--install", "a b.apk"]).map(|a| a.install),
            Ok(Some(PathBuf::from("a b.apk")))
        );
        assert_eq!(parse(&["--install"]), Ok(Args::default()));
        assert!(parse(&["--install", "a.apk", "--install", "b.apk"]).is_err());
        assert!(parse(&["a.apk"]).is_err());
    }

    #[test]
    fn page_flag_names_a_page_or_an_app() {
        let page = |args: &[&str]| parse(args).map(|a| a.page);
        assert_eq!(page(&["--page", "apps"]), Ok(Some((Page::Apps, None))));
        assert_eq!(
            page(&["--page", "preferences"]),
            Ok(Some((Page::Appearance, None)))
        );
        assert_eq!(page(&["--page", "about"]), Ok(Some((Page::About, None))));
        assert_eq!(page(&["--page", "speech"]), Ok(Some((Page::Speech, None))));
        assert_eq!(
            page(&["--page", "passwords"]),
            Ok(Some((Page::Passwords, None)))
        );
        assert_eq!(
            page(&["--page", "components"]),
            Ok(Some((Page::Components, None)))
        );
        assert_eq!(
            page(&["--page", "components:natural"]),
            Ok(Some((Page::Components, Some("natural".into()))))
        );
        assert_eq!(
            page(&["--page", "play-services"]),
            Ok(Some((Page::PlayServices, None)))
        );
        assert!(parse(&["--page", "components:nope"]).is_err());
        assert_eq!(
            page(&["--page", "app:com.example.calc"]),
            Ok(Some((Page::Apps, Some("com.example.calc".into()))))
        );
        assert!(parse(&["--page", "app:"]).is_err());
        assert!(parse(&["--page", "nope"]).is_err());
        assert!(parse(&["--page"]).is_err());
        let both = parse(&["--install", "a.apk", "--page", "developer"]).unwrap();
        assert_eq!(both.install, Some(PathBuf::from("a.apk")));
        assert_eq!(both.page, Some((Page::Developer, None)));
    }

    #[test]
    fn message_round_trips() {
        for args in [
            &["--install", "/a b.apk", "--page", "app:com.x"][..],
            &["--page", "developer"],
            &["--page", "monitor"],
            &["--page", "privacy"],
            &["--page", "networking"],
            &["--page", "links"],
            &["--page", "windows"],
            &["--page", "speech"],
            &["--page", "play-services"],
            &["--page", "components:natural"],
            &["--page", "diagnostics"],
            &[],
        ] {
            let parsed = parse(args).unwrap();
            let again = parse_args(message(&parsed).iter().map(OsString::from)).unwrap();
            assert_eq!(again, parsed);
        }
    }
}
