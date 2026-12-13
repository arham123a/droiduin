//! The Appearance and Developer pages: controls bound to the settings store through
//! [`Prefs`]. Each control writes its key at once; "follow host" switches show what the
//! desktop currently says. Developer holds Background caching too (`settings::background`),
//! as Android's developer options hold its background process limit, and Experimental, with
//! the ARM translation switch (`Store::arm_translation`), which links to the Components page
//! while its component is missing.

use gpui::{
    AppContext as _, Context, Entity, EventEmitter, Hsla, IntoElement, ParentElement as _, Render,
    Rgba, Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px, rgb,
};
use gpui_component::{
    ActiveTheme as _, Sizable as _,
    button::Button,
    color_picker::{ColorPicker, ColorPickerEvent, ColorPickerState},
    h_flex,
    slider::SliderState,
    switch::Switch,
    v_flex,
};
use settings::{BackgroundCaching, Effective, NightMode, Pref, Renderer, Store, background};

use crate::{
    apps::ShowComponent,
    prefs::{Prefs, slider},
    ui::{self, Card, Page, Row},
};

/// Fallback accent for the picker when neither the store nor the host has one.
const DEFAULT_ACCENT: u32 = 0x4285f4;

fn hsla(rgb24: u32) -> Hsla {
    rgb(rgb24).into()
}

fn rgb24(color: Hsla) -> u32 {
    let c = Rgba::from(color);
    let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u32;
    byte(c.r) << 16 | byte(c.g) << 8 | byte(c.b)
}

/// The night mode choices, in order: value, id, label.
const NIGHT_OPTIONS: [(Pref<NightMode>, &str, &str); 3] = [
    (Pref::FollowHost, "night-follow", "Match desktop"),
    (Pref::Set(NightMode::Light), "night-light", "Light"),
    (Pref::Set(NightMode::Dark), "night-dark", "Dark"),
];

/// A "Match desktop" switch.
fn follow_switch(id: &'static str, label: &'static str, on: bool) -> Switch {
    Switch::new(id)
        .label("Match desktop")
        .accessibility_label(format!("{label}: match desktop"))
        .checked(on)
}

/// How a page shows a desktop setting the host doesn't report.
const NOT_DETECTED: &str = "not detected";

pub struct AppearancePage {
    prefs: Entity<Prefs>,
    accent: Entity<ColorPickerState>,
    font_scale: Entity<SliderState>,
    _subscriptions: Vec<Subscription>,
}

impl AppearancePage {
    pub fn new(prefs: Entity<Prefs>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let p = prefs.read(cx);
        let seed = p.effective().accent.unwrap_or(DEFAULT_ACCENT);
        let scale = p.effective().font_scale;
        let accent = cx.new(|cx| ColorPickerState::new(window, cx).default_value(hsla(seed)));
        let (font_scale, font_sub) = slider(
            &prefs,
            (0.85, 2.0, 0.05),
            scale,
            |s, v| s.set_font_scale(Pref::Set(v)),
            cx,
        );
        let prefs2 = prefs.clone();
        let accent_sub = cx.subscribe(&accent, move |_, _, e: &ColorPickerEvent, cx| {
            if let ColorPickerEvent::Change(Some(color)) = e {
                let v = rgb24(*color);
                prefs2.update(cx, |p, cx| p.edit(cx, |s| s.set_accent(Pref::Set(v))));
            }
        });
        AppearancePage {
            _subscriptions: vec![
                cx.observe(&prefs, |_, _, cx| cx.notify()),
                font_sub,
                accent_sub,
            ],
            prefs,
            accent,
            font_scale,
        }
    }

    fn edit(&self, cx: &mut Context<Self>, f: impl FnOnce(&mut Store)) {
        self.prefs.update(cx, |p, cx| p.edit(cx, f));
    }
}

impl Render for AppearancePage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.prefs.read(cx);
        let (store, host, eff) = (p.store(), p.host(), p.effective().clone());
        let night = store.night_mode();
        let accent_follow = store.accent() == Pref::FollowHost;
        let font_follow = store.font_scale() == Pref::FollowHost;
        let host_night = match host.night_mode {
            Some(NightMode::Dark) => "dark",
            Some(NightMode::Light) => "light",
            None => NOT_DETECTED,
        };
        let palette = match eff.palette() {
            Some(palette) => v_flex()
                .w_full()
                .border_1()
                .border_color(cx.theme().border)
                .rounded(cx.theme().radius)
                .overflow_hidden()
                .children(palette.colors.iter().map(|tones| {
                    h_flex().w_full().children(
                        tones
                            .iter()
                            .map(|&argb| div().h(px(16.)).flex_1().bg(hsla(argb & 0xff_ffff))),
                    )
                }))
                .into_any_element(),
            None => ui::muted("No accent color: apps use their own default colors.", cx)
                .into_any_element(),
        };
        let this = cx.entity();
        let theme = ui::segmented(
            "night",
            NIGHT_OPTIONS.map(|(_, id, l)| (id, l)),
            NIGHT_OPTIONS.iter().position(|(v, ..)| *v == night),
            move |i, _, cx| {
                let v = NIGHT_OPTIONS[i].0;
                this.update(cx, |this, cx| this.edit(cx, |s| s.set_night_mode(v)));
            },
        );

        Page::new("appearance-page", "Appearance")
            .description("How apps look. Each setting can follow your desktop's.")
            .child(
                Card::new()
                    .child(
                        Row::new("Theme")
                            .description(format!(
                                "Light or dark look for apps. Your desktop: {host_night}."
                            ))
                            .control(theme),
                    )
                    .child(
                        Row::new("Accent color")
                            .description(format!(
                                "Apps that use dynamic colors (Material You) build their colors \
                                 from it. Your desktop: {}.",
                                host.accent
                                    .map_or(NOT_DETECTED.into(), |a| format!("#{a:06x}"))
                            ))
                            .control(
                                h_flex()
                                    .gap_4()
                                    .when(!accent_follow, |d| {
                                        d.child(ColorPicker::new(&self.accent).small())
                                    })
                                    .child(
                                        follow_switch(
                                            "accent-follow",
                                            "Accent color",
                                            accent_follow,
                                        )
                                        .on_click(
                                            cx.listener(|this, on: &bool, _, cx| {
                                                let v = if *on {
                                                    Pref::FollowHost
                                                } else {
                                                    Pref::Set(rgb24(
                                                        this.accent
                                                            .read(cx)
                                                            .value()
                                                            .unwrap_or(hsla(DEFAULT_ACCENT)),
                                                    ))
                                                };
                                                this.edit(cx, |s| s.set_accent(v));
                                            }),
                                        ),
                                    ),
                            )
                            .below(palette),
                    )
                    .child(
                        Row::new("Font size")
                            .description(format!(
                                "Size of text in apps. Your desktop: {}.",
                                host.font_scale
                                    .map_or(NOT_DETECTED.into(), |s| format!("{s:.2}×"))
                            ))
                            .control(
                                h_flex()
                                    .gap_4()
                                    .child(match font_follow {
                                        true => {
                                            div().text_sm().child(format!("{:.2}×", eff.font_scale))
                                        }
                                        false => ui::slider(
                                            &self.font_scale,
                                            "Font size",
                                            |v| format!("{v:.2}×"),
                                            cx,
                                        ),
                                    })
                                    .child(
                                        follow_switch("font-follow", "Font size", font_follow)
                                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                                let v = if *on {
                                                    Pref::FollowHost
                                                } else {
                                                    Pref::Set(
                                                        this.font_scale.read(cx).value().start(),
                                                    )
                                                };
                                                this.edit(cx, |s| s.set_font_scale(v));
                                            })),
                                    ),
                            ),
                    ),
            )
            .child(
                ui::section("Droiduin Hub", "How this window looks.", cx)
                    .child(
                        Card::new().child(
                            Row::new("Use accent color")
                                .description(
                                    "This window takes the accent color above: its controls, \
                                     and a tint of it everywhere else. Off: black and gray.",
                                )
                                .control(
                                    Switch::new("hub-accent")
                                        .accessibility_label("Use accent color")
                                        .checked(crate::theme::uses_accent(store))
                                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                                            let on = *on;
                                            eprintln!("hub: use accent color = {on}");
                                            this.edit(cx, |s| crate::theme::set_uses_accent(s, on));
                                        })),
                                ),
                        ),
                    )
                    .child(
                        Card::new().child(
                            Row::new("Show FPS")
                                .description(
                                    "Shows how many frames a second the running game's frame \
                                     log reports, while the game runs and this window is open. \
                                     Needs Full logs for the game app (the Troubleshooting \
                                     section on the Developer page, or the app's Advanced \
                                     section): without them the log has no frame lines and \
                                     nothing shows.",
                                )
                                .control(
                                    Switch::new("show-fps")
                                        .accessibility_label("Show FPS")
                                        .checked(store.show_fps())
                                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                                            let on = *on;
                                            eprintln!("hub: show fps = {on}");
                                            this.edit(cx, |s| s.set_show_fps(on));
                                        })),
                                ),
                        ),
                    ),
            )
    }
}

/// An animation scale on the Developer page: its title, its effective value, and how a
/// slider writes it to the store.
struct Scale {
    title: &'static str,
    value: fn(&Effective) -> f32,
    write: fn(&mut Store, f32),
}

const SCALES: [Scale; 3] = [
    Scale {
        title: "Window animation scale",
        value: |e| e.window_animation_scale,
        write: |s, v| s.set_window_animation_scale(Pref::Set(v)),
    },
    Scale {
        title: "Transition animation scale",
        value: |e| e.transition_animation_scale,
        write: |s, v| s.set_transition_animation_scale(Pref::Set(v)),
    },
    Scale {
        title: "Animator duration scale",
        value: |e| e.animator_duration_scale,
        write: |s, v| s.set_animator_duration_scale(Pref::Set(v)),
    },
];

pub struct DeveloperPage {
    prefs: Entity<Prefs>,
    /// The ARM translation component.
    arm: prefix::components::Component,
    /// One slider per entry of `SCALES`.
    scales: [Entity<SliderState>; 3],
    /// Background caching's number of processes and minutes.
    cached_processes: Entity<SliderState>,
    cache_minutes: Entity<SliderState>,
    _subscriptions: Vec<Subscription>,
}

/// Edits the background caching settings in `store` with `f`.
fn edit_caching(store: &mut Store, f: impl FnOnce(&mut BackgroundCaching)) {
    let mut c = store.background_caching();
    f(&mut c);
    store.set_background_caching(c);
}

/// A slider's range over `range`, by 1.
fn whole_range(range: &std::ops::RangeInclusive<u32>) -> (f32, f32, f32) {
    (*range.start() as f32, *range.end() as f32, 1.0)
}

/// Background caching's trade-off, in plain words.
const CACHING_PROS: &str = "Pro: apps that work in the background, such as sync, reminders \
    and widgets, start again instantly, and a calendar reminder doesn't come twice after \
    Calendar Storage started cold.";
const CACHING_CONS: &str = "Con: each cached app keeps a whole Java runtime in memory, \
    about 230 MB or more, up to the number of apps set below at once. All are closed \
    automatically when free memory falls below 2 GiB. Apps whose window you closed are never \
    kept.";

impl EventEmitter<ShowComponent> for DeveloperPage {}

impl DeveloperPage {
    pub fn new(
        prefix: &prefix::Prefix,
        prefs: Entity<Prefs>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let eff = prefs.read(cx).effective().clone();
        let mut subs = vec![cx.observe(&prefs, |_, _, cx| cx.notify())];
        let scales = SCALES.each_ref().map(|scale| {
            let value = (scale.value)(&eff);
            let (state, sub) = slider(&prefs, (0.0, 10.0, 0.5), value, scale.write, cx);
            subs.push(sub);
            state
        });
        let caching = prefs.read(cx).store().background_caching();
        let (cached_processes, sub) = slider(
            &prefs,
            whole_range(&background::PROCESSES_RANGE),
            caching.processes as f32,
            |s, v| edit_caching(s, |c| c.processes = v.round() as u32),
            cx,
        );
        subs.push(sub);
        let (cache_minutes, sub) = slider(
            &prefs,
            whole_range(&background::MINUTES_RANGE),
            caching.minutes as f32,
            |s, v| edit_caching(s, |c| c.minutes = v.round() as u32),
            cx,
        );
        subs.push(sub);
        DeveloperPage {
            prefs,
            arm: prefix.arm64_bridge(),
            scales,
            cached_processes,
            cache_minutes,
            _subscriptions: subs,
        }
    }

    /// Background caching: the switch with its pros and cons, then how many apps and for how
    /// long. `overridden`: `Settings.Global "activity_manager_constants"` sets the
    /// limits, which take precedence.
    fn caching_section(
        &self,
        caching: BackgroundCaching,
        overridden: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let prefs = self.prefs.clone();
        let switch = Switch::new("background-caching")
            .checked(caching.on)
            .accessibility_label("Background caching")
            .on_click(move |on: &bool, _: &mut Window, cx: &mut gpui::App| {
                let on = *on;
                eprintln!("hub: background caching = {on}");
                prefs.update(cx, |p, cx| p.edit(cx, |s| edit_caching(s, |c| c.on = on)));
            });
        let card = Card::new()
            .child(
                Row::new("Background caching")
                    .description(
                        "Keeps apps that ran in the background ready for a while after they \
                         finish, instead of closing them. Off by default.",
                    )
                    .control(switch)
                    .below(
                        v_flex()
                            .gap_1()
                            .child(ui::muted(CACHING_PROS, cx))
                            .child(ui::muted(CACHING_CONS, cx))
                            .when(overridden, |d| {
                                d.child(ui::muted(
                                    "The activity_manager_constants global setting overrides \
                                     these limits.",
                                    cx,
                                ))
                            }),
                    ),
            )
            .child(Row::new("Apps kept at most").control(ui::slider(
                &self.cached_processes,
                "Apps kept at most",
                |v| format!("{v:.0}"),
                cx,
            )))
            .child(Row::new("Keep each for").control(ui::slider(
                &self.cache_minutes,
                "Keep each for",
                |v| format!("{v:.0} min"),
                cx,
            )));
        ui::section(
            "Background caching",
            "How long apps stay in memory after background work.",
            cx,
        )
        .child(card)
    }

    /// Experimental: the ARM translation switch, what it does, and its component's state,
    /// with a way to the Components page while that is missing.
    fn experimental_section(&self, on: bool, cx: &mut Context<Self>) -> gpui::Div {
        let prefs = self.prefs.clone();
        let switch = Switch::new("arm-translation")
            .checked(on)
            .accessibility_label("ARM translation")
            .on_click(move |on: &bool, _: &mut Window, cx: &mut gpui::App| {
                let on = *on;
                eprintln!("hub: ARM translation = {on}");
                prefs.update(cx, |p, cx| p.edit(cx, |s| s.set_arm_translation(on)));
            });
        let version = self.arm.current();
        let component = Row::new("ARM translation component")
            .description(match &version {
                Some(v) => format!("Installed ({v})."),
                None => "Not installed. ARM translation does nothing without it.".to_owned(),
            })
            .control(
                Button::new("arm-component")
                    .label(match version {
                        Some(_) => "Components",
                        None => "Install…",
                    })
                    .small()
                    .outline()
                    .accessibility_label("ARM translation component on the Components page")
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(ShowComponent(crate::components::arm::KEY))
                    })),
            );
        let card = Card::new()
            .child(
                Row::new("ARM translation")
                    .description(
                        "Runs apps, and parts of apps, that were built only for ARM phones \
                         through a translator. Off by default.",
                    )
                    .control(switch)
                    .below(ui::muted(
                        "Translated code is slower than apps built for PCs, and some apps \
                         won't work. Apps with a PC (x86_64) build still use that. Needs the \
                         ARM translation component.",
                        cx,
                    )),
            )
            // The component's entry is on the Components page only while the switch is on.
            .when(on, |c| c.child(component));
        ui::section(
            "Experimental",
            "Features that are not finished. They may break apps.",
            cx,
        )
        .child(card)
    }
}

/// The renderer choices, in order: value, id, label.
const RENDERERS: [(Renderer, &str, &str); 4] = [
    (Renderer::Auto, "renderer-auto", "Auto"),
    (Renderer::Vulkan, "renderer-vulkan", "Vulkan"),
    (Renderer::Gl, "renderer-gl", "OpenGL"),
    (Renderer::Raster, "renderer-raster", "Software"),
];

impl Render for DeveloperPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.prefs.read(cx);
        let eff = p.effective();
        let host_anim = p
            .host()
            .animation_scale
            .map_or(NOT_DETECTED.into(), |s| format!("{s:.1}×"));
        let renderer = eff.renderer;
        let full_logs_until = p.store().full_logs_until();
        let caching = p.store().background_caching();
        let arm_translation = p.store().arm_translation();
        let overridden = p
            .store()
            .get(settings::Namespace::Global, "activity_manager_constants")
            .is_some_and(|c| {
                c.contains("max_cached_processes") || c.contains("max_empty_time_millis")
            });
        let time_format = eff.time_format;
        let scales = SCALES.iter().zip(&self.scales).map(|(scale, state)| {
            Row::new(scale.title).control(ui::slider(
                state,
                scale.title,
                |v| format!("{v:.1}×"),
                cx,
            ))
        });
        let prefs = self.prefs.clone();
        let renderers = ui::segmented(
            "renderer",
            RENDERERS.map(|(_, id, l)| (id, l)),
            RENDERERS.iter().position(|(r, ..)| *r == renderer),
            move |i, _, cx| {
                let r = RENDERERS[i].0;
                prefs.update(cx, |p, cx| p.edit(cx, |s| s.set_renderer(r)));
            },
        );
        Page::new("developer-page", "Developer")
            .description("Settings for testing and debugging apps.")
            .child(
                ui::section(
                    "Animations",
                    format!("0 turns animations off. Your desktop: {host_anim}."),
                    cx,
                )
                .child(Card::new().children(scales)),
            )
            .child(
                ui::section("Rendering", "What draws apps.", cx).child(
                    Card::new().child(
                        Row::new("Renderer")
                            .description(
                                "Auto uses Vulkan when it can, then OpenGL, then software.",
                            )
                            .control(renderers),
                    ),
                ),
            )
            .child(self.caching_section(caching, overridden, cx))
            .child(
                ui::section(
                    "Troubleshooting",
                    "For reporting a problem with an app.",
                    cx,
                )
                .child(Card::new().child(ui::full_logs_row(
                    "full-logs",
                    ui::FullLogsFor::All,
                    full_logs_until,
                    time_format,
                    {
                        let prefs = self.prefs.clone();
                        move |until, cx| {
                            eprintln!("hub: full logs for all apps until {until:?}");
                            prefs.update(cx, |p, cx| p.edit(cx, |s| s.set_full_logs_until(until)));
                        }
                    },
                ))),
            )
            .child(self.experimental_section(arm_translation, cx))
    }
}

#[cfg(test)]
mod tests {
    use settings::Host;

    use super::*;

    #[test]
    fn each_scale_slider_writes_the_scale_it_shows() {
        for (i, scale) in SCALES.iter().enumerate() {
            let mut store = Store::default();
            (scale.write)(&mut store, 2.5);
            let eff = Effective::resolve(&store, &Host::default());
            for (j, other) in SCALES.iter().enumerate() {
                let want = if i == j { 2.5 } else { 1.0 };
                assert_eq!(
                    (other.value)(&eff),
                    want,
                    "{} wrote {}",
                    scale.title,
                    other.title
                );
            }
        }
    }

    #[test]
    fn night_options_cover_every_store_value_once() {
        for pref in [
            Pref::FollowHost,
            Pref::Set(NightMode::Light),
            Pref::Set(NightMode::Dark),
        ] {
            let mut store = Store::default();
            store.set_night_mode(pref);
            let hits = NIGHT_OPTIONS
                .iter()
                .filter(|(v, ..)| *v == store.night_mode());
            assert_eq!(hits.count(), 1, "{pref:?}");
        }
    }

    #[test]
    fn accent_round_trips_through_the_color_picker() {
        for rgb in [0x000000, 0xffffff, 0x4285f4, 0x123456, 0xfe0102] {
            assert_eq!(rgb24(hsla(rgb)), rgb, "#{rgb:06x}");
        }
    }
}
