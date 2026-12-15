//! `droiduin.display.Bridge` natives: the Wayland [`Display`] on the main Looper thread.
//!
//! `nConnect` opens the display and registers its fd in the Looper's epoll
//! ([`EventLoop::add_fd`](super::message_queue::EventLoop::add_fd)), plus a before-wait hook
//! that dispatches events another thread (the GPU WSI) already read and flushes requests, so
//! nothing is left queued when the Looper sleeps. Events become static upcalls into
//! `droiduin.display.Bridge` with primitive arguments only, made from inside
//! `nativePollOnce`; key codes are mapped evdev to Android here ([`android_keycode`]).
//! Frames arrive as `Box<Picture>` handles from `DisplayList.recordPicture` (`nSubmit`).
//! Sub-windows (dialogs, popups) are opened, moved and destroyed through `nCreateDialog`,
//! `nCreatePopup`, `nReposition`, `nPlaceDialog` and `nDestroy`; their events use the same upcalls,
//! plus `onPosition` for where the compositor placed a popup, and `onSelection` when another
//! client set the clipboard. Toplevels take the app's package and get its desktop file id as
//! `app_id`, and are sized by the app's size mode and the window defaults (from the
//! permissions file, `crate::live_settings`); `nSetShape` locks a toplevel to the shape of
//! the activity it shows, and `nSetCrop` shows only part of a toplevel's content in a window of
//! that size (a dialog that is its task's root). `nSetTitle` retitles them, `nActivate` asks for focus, `nMinimize` minimizes them, and `nOutput` reads the
//! modes of the output a window is on (`onOutputs` when outputs change). `nIdleInhibit` keeps
//! the screen awake while a window is visible; `nSetOpaque` marks a window opaque. `nSetTextInput` names the editor an input
//! method serves (`zwp_text_input_v3`), whose edits come back through `onTextInput`.
//! Droiduin's title bar sends its Back button as `onBack`, its size menu's App info as
//! `onAppInfo`, its Foldable preview's hinge posture as `onFold`, and a size chosen in its
//! size menu as `onRestart` (the app restarts at it); `nSetCaptionColor` paints the bar in
//! the app's status bar color (and re-reads the night mode), and `nBackKeys` says which shortcuts work as Back (the Hub's switches).
//! `nStartupDone` ends the startup grace (`Display::startup_done`). `nTouchInput` says whether the app's primary mouse button is a finger (its Touch input switch).
//! `nSetPointerCapture` asks for pointer capture, granted or lost through
//! `onPointerCapture`. `nKeyboardLayouts` reads the keyboard's layouts and the active one (any thread);
//! `onKeyboardLayout` says they changed.

use std::{
    cell::RefCell,
    ffi::c_void,
    os::fd::{AsRawFd, FromRawFd as _, OwnedFd},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use jni::{
    JNIEnv, JavaVM, NativeMethod,
    objects::{GlobalRef, JClass, JIntArray, JObject, JStaticMethodID, JString, JValue},
    signature::{Primitive, ReturnType},
    sys::{jboolean, jfloat, jint, jintArray, jlong, jobjectArray, jsize, jstring, jvalue},
};
use skia_safe::Picture;
use smithay_client_toolkit::seat::keyboard::Modifiers;

use super::{clipboard, message_queue::event_loop};
use crate::{
    desktop,
    display::{Display, Editor, Event, Placement, PointerKind, Policy, Shape, TouchKind},
    live_settings,
};

const BRIDGE: &str = "droiduin/display/Bridge";

thread_local! {
    /// The main thread's display connection, between `nConnect` and `nDisconnect`.
    static CONN: RefCell<Option<Conn>> = const { RefCell::new(None) };
}

struct Conn {
    display: Display,
    up: Upcalls,
    /// The Looper's `EventLoop` handle and the display's wake fd watch id in it.
    looper: jlong,
    watch: usize,
}

impl Conn {
    /// Stops the Looper from watching the display.
    fn unwatch(&self) {
        // SAFETY: `looper` is the live loop of this (its) thread: the Bridge disconnects
        // before the Looper quits and disposes of it.
        let lp = unsafe { event_loop(self.looper) };
        let _ = lp.remove_fd(self.watch);
        lp.set_before_wait(None);
    }
}

/// `Bridge`'s static callbacks, resolved once at connect.
#[derive(Clone)]
struct Upcalls {
    class: GlobalRef,
    configure: JStaticMethodID,
    position: JStaticMethodID,
    frame: JStaticMethodID,
    close: JStaticMethodID,
    focus: JStaticMethodID,
    pointer_capture: JStaticMethodID,
    visibility: JStaticMethodID,
    pointer: JStaticMethodID,
    scroll: JStaticMethodID,
    touch: JStaticMethodID,
    key: JStaticMethodID,
    repeat: JStaticMethodID,
    keyboard_layout: JStaticMethodID,
    selection: JStaticMethodID,
    outputs: JStaticMethodID,
    text_input: JStaticMethodID,
    back: JStaticMethodID,
    app_info: JStaticMethodID,
    fold: JStaticMethodID,
    restart: JStaticMethodID,
    main_stack: JStaticMethodID,
}

fn i(v: impl TryInto<i32>) -> jvalue {
    JValue::Int(v.try_into().unwrap_or(i32::MAX)).as_jni()
}

fn f(v: f32) -> jvalue {
    JValue::Float(v).as_jni()
}

fn j(v: u64) -> jvalue {
    JValue::Long(v.try_into().unwrap_or(i64::MAX)).as_jni()
}

fn z(v: bool) -> jvalue {
    JValue::Bool(v.into()).as_jni()
}

impl Upcalls {
    fn new(env: &mut JNIEnv, class: &JClass) -> jni::errors::Result<Upcalls> {
        let mut id = |name: &str, sig: &str| env.get_static_method_id(class, name, sig);
        Ok(Upcalls {
            configure: id("onConfigure", "(IIIFZZZ)V")?,
            position: id("onPosition", "(III)V")?,
            frame: id("onFrame", "(I)V")?,
            close: id("onClose", "(I)V")?,
            focus: id("onFocus", "(IZ)V")?,
            pointer_capture: id("onPointerCapture", "(IZ)V")?,
            visibility: id("onVisibility", "(IZ)V")?,
            pointer: id("onPointer", "(IIFFIIJ)V")?,
            scroll: id("onScroll", "(IFFFFIIZZIJ)V")?,
            touch: id("onTouch", "(IIIFFJ)V")?,
            key: id("onKey", "(IZIIIIJ)V")?,
            repeat: id("onRepeatInfo", "(II)V")?,
            keyboard_layout: id("onKeyboardLayout", "()V")?,
            selection: id("onSelection", "()V")?,
            outputs: id("onOutputs", "()V")?,
            back: id("onBack", "(I)V")?,
            app_info: id("onAppInfo", "(I)V")?,
            fold: id("onFold", "(II)V")?,
            restart: id("onRestart", "(I)V")?,
            main_stack: id("logMainStack", "()V")?,
            text_input: id(
                "onTextInput",
                "(ILjava/lang/String;IILjava/lang/String;II)V",
            )?,
            class: env.new_global_ref(class)?,
        })
    }

    /// Calls a void upcall; a Java exception stays pending for the caller to see.
    fn call(&self, env: &mut JNIEnv, method: JStaticMethodID, args: &[jvalue]) {
        let class: &JClass = self.class.as_obj().into();
        // SAFETY: `method` is a static method of `class`, and every call site passes the
        // argument types of the signature it was resolved with in `new`.
        let _ = unsafe {
            env.call_static_method_unchecked(
                class,
                method,
                ReturnType::Primitive(Primitive::Void),
                args,
            )
        };
    }

    fn deliver(&self, env: &mut JNIEnv, event: Event) {
        match event {
            Event::Configure {
                window,
                size,
                activated,
                maximized,
                floating,
            } => self.call(
                env,
                self.configure,
                &[
                    i(window),
                    i(size.width_px),
                    i(size.height_px),
                    f(size.density),
                    z(activated),
                    z(maximized),
                    z(floating),
                ],
            ),
            Event::Position { window, x, y } => {
                self.call(env, self.position, &[i(window), i(x), i(y)])
            }
            Event::Frame { window, .. } => self.call(env, self.frame, &[i(window)]),
            Event::Close { window } => self.call(env, self.close, &[i(window)]),
            Event::Focus { window, focused } => {
                self.call(env, self.focus, &[i(window), z(focused)])
            }
            Event::PointerCapture { window, captured } => {
                self.call(env, self.pointer_capture, &[i(window), z(captured)])
            }
            Event::Visibility { window, visible } => {
                self.call(env, self.visibility, &[i(window), z(visible)])
            }
            Event::Pointer {
                window,
                x,
                y,
                kind,
                modifiers,
                time_ms,
            } => {
                let meta = meta_state(&modifiers);
                let (kind, button) = match kind {
                    PointerKind::Enter => (0, 0),
                    PointerKind::Leave => (1, 0),
                    PointerKind::Motion => (2, 0),
                    PointerKind::Down { button } => (3, button),
                    PointerKind::Up { button } => (4, button),
                    PointerKind::Relative => (5, 0),
                    PointerKind::Axis {
                        dx,
                        dy,
                        steps_x,
                        steps_y,
                        finger,
                        stop,
                    } => {
                        return self.call(
                            env,
                            self.scroll,
                            &[
                                i(window),
                                f(x),
                                f(y),
                                f(dx),
                                f(dy),
                                i(steps_x),
                                i(steps_y),
                                z(finger),
                                z(stop),
                                i(meta),
                                j(time_ms),
                            ],
                        );
                    }
                };
                self.call(
                    env,
                    self.pointer,
                    &[
                        i(window),
                        i(kind),
                        f(x),
                        f(y),
                        i(button),
                        i(meta),
                        j(time_ms),
                    ],
                )
            }
            Event::Touch {
                window,
                id,
                x,
                y,
                kind,
                time_ms,
            } => {
                let kind = match kind {
                    TouchKind::Down => 0,
                    TouchKind::Motion => 1,
                    TouchKind::Up => 2,
                };
                self.call(
                    env,
                    self.touch,
                    &[i(window), i(kind), i(id), f(x), f(y), j(time_ms)],
                )
            }
            Event::TouchCancel { window } => {
                // `wl_touch.cancel` has no time: the framework takes its own.
                self.call(
                    env,
                    self.touch,
                    &[i(window), i(3), i(0), f(0.0), f(0.0), j(0)],
                )
            }
            Event::Key {
                window,
                pressed,
                code,
                utf8,
                modifiers,
                time_ms,
            } => {
                let meta = meta_state(&modifiers);
                self.call(
                    env,
                    self.key,
                    &[
                        i(window),
                        z(pressed),
                        i(android_keycode(code)),
                        i(code),
                        i(meta),
                        i(unicode(utf8.as_deref())),
                        j(time_ms),
                    ],
                )
            }
            Event::RepeatInfo { rate, delay_ms } => {
                self.call(env, self.repeat, &[i(rate), i(delay_ms)])
            }
            Event::TextInput {
                window,
                preedit,
                cursor,
                commit,
                delete_before,
                delete_after,
            } => {
                let string = |s: Option<String>| match s {
                    Some(s) => env.new_string(s).map(JObject::from),
                    None => Ok(JObject::null()),
                };
                let (Ok(preedit), Ok(commit)) = (string(preedit), string(commit)) else {
                    return; // OutOfMemoryError pending
                };
                let (begin, end) = cursor.unwrap_or((-1, -1));
                self.call(
                    env,
                    self.text_input,
                    &[
                        i(window),
                        JValue::Object(&preedit).as_jni(),
                        i(begin),
                        i(end),
                        JValue::Object(&commit).as_jni(),
                        i(delete_before),
                        i(delete_after),
                    ],
                );
            }
            Event::KeyboardLayout => self.call(env, self.keyboard_layout, &[]),
            Event::Selection => self.call(env, self.selection, &[]),
            Event::Back { window } => self.call(env, self.back, &[i(window)]),
            Event::AppInfo { window } => self.call(env, self.app_info, &[i(window)]),
            Event::Fold { window, posture } => self.call(env, self.fold, &[i(window), i(posture)]),
            Event::Restart { window } => self.call(env, self.restart, &[i(window)]),
            Event::Outputs => self.call(env, self.outputs, &[]),
            // Dialogs of other processes attach to the task window (`parent_window`).
            Event::Exported { handle, .. } => crate::parent_window::exported(handle),
        }
    }
}

// KeyEvent meta bits: the generic flag plus the left-side one (Wayland does not say which).
const META_SHIFT: i32 = 0x1 | 0x40;
const META_ALT: i32 = 0x2 | 0x10;
const META_CTRL: i32 = 0x1000 | 0x2000;
const META_META: i32 = 0x10000 | 0x20000;
const META_CAPS_LOCK: i32 = 0x100000;
const META_NUM_LOCK: i32 = 0x200000;

/// `KeyEvent` meta state bits of the keyboard's modifiers.
fn meta_state(m: &Modifiers) -> i32 {
    [
        (m.shift, META_SHIFT),
        (m.ctrl, META_CTRL),
        (m.alt, META_ALT),
        (m.logo, META_META),
        (m.caps_lock, META_CAPS_LOCK),
        (m.num_lock, META_NUM_LOCK),
    ]
    .iter()
    .filter(|(on, _)| *on)
    .fold(0, |acc, (_, bits)| acc | bits)
}

/// The typed character, or -1 when there is none (or it is a control character): the
/// framework then derives it from the key code.
fn unicode(utf8: Option<&str>) -> i32 {
    let mut chars = utf8.unwrap_or("").chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if !c.is_control() => c as i32,
        _ => -1,
    }
}

/// Android `KeyEvent.KEYCODE_*` for a Linux evdev key code (`input-event-codes.h`), 0
/// (`KEYCODE_UNKNOWN`) when unmapped. Escape is `KEYCODE_ESCAPE`; the framework falls back to
/// Back when the app does not handle it, as Android's key character map does.
fn android_keycode(evdev: u32) -> i32 {
    // Letter rows in evdev order: Q..P (16..25), A..L (30..38), Z..M (44..50).
    const QWERTY: [i32; 10] = [45, 51, 33, 46, 48, 53, 49, 37, 43, 44];
    const ASDF: [i32; 9] = [29, 47, 32, 34, 35, 36, 38, 39, 40];
    const ZXCV: [i32; 7] = [54, 52, 31, 50, 30, 42, 41];
    match evdev {
        1 => 111,                   // ESC -> ESCAPE
        2..=10 => evdev as i32 + 6, // 1..9 -> KEYCODE_1..9 (8..16)
        11 => 7,                    // 0
        12 => 69,                   // MINUS
        13 => 70,                   // EQUAL -> EQUALS
        14 => 67,                   // BACKSPACE -> DEL
        15 => 61,                   // TAB
        16..=25 => QWERTY[evdev as usize - 16],
        26 => 71,  // LEFTBRACE
        27 => 72,  // RIGHTBRACE
        28 => 66,  // ENTER
        29 => 113, // LEFTCTRL
        30..=38 => ASDF[evdev as usize - 30],
        39 => 74, // SEMICOLON
        40 => 75, // APOSTROPHE
        41 => 68, // GRAVE
        42 => 59, // LEFTSHIFT
        43 => 73, // BACKSLASH
        44..=50 => ZXCV[evdev as usize - 44],
        51 => 55,                     // COMMA
        52 => 56,                     // DOT -> PERIOD
        53 => 76,                     // SLASH
        54 => 60,                     // RIGHTSHIFT
        55 => 155,                    // KPASTERISK -> NUMPAD_MULTIPLY
        56 => 57,                     // LEFTALT
        57 => 62,                     // SPACE
        58 => 115,                    // CAPSLOCK
        59..=68 => evdev as i32 + 72, // F1..F10 -> 131..140
        69 => 143,                    // NUMLOCK
        70 => 116,                    // SCROLLLOCK
        71..=73 => evdev as i32 + 80, // KP7..KP9 -> NUMPAD_7..9 (151..153)
        74 => 156,                    // KPMINUS -> NUMPAD_SUBTRACT
        75..=77 => evdev as i32 + 73, // KP4..KP6 -> 148..150
        78 => 157,                    // KPPLUS -> NUMPAD_ADD
        79..=81 => evdev as i32 + 66, // KP1..KP3 -> 145..147
        82 => 144,                    // KP0
        83 => 158,                    // KPDOT
        87 => 141,                    // F11
        88 => 142,                    // F12
        96 => 160,                    // KPENTER
        97 => 114,                    // RIGHTCTRL
        98 => 154,                    // KPSLASH -> NUMPAD_DIVIDE
        99 => 120,                    // SYSRQ
        100 => 58,                    // RIGHTALT
        102 => 122,                   // HOME -> MOVE_HOME
        103 => 19,                    // UP -> DPAD_UP
        104 => 92,                    // PAGEUP
        105 => 21,                    // LEFT
        106 => 22,                    // RIGHT
        107 => 123,                   // END -> MOVE_END
        108 => 20,                    // DOWN
        109 => 93,                    // PAGEDOWN
        110 => 124,                   // INSERT
        111 => 112,                   // DELETE -> FORWARD_DEL
        113 => 164,                   // MUTE -> VOLUME_MUTE
        114 => 25,                    // VOLUMEDOWN
        115 => 24,                    // VOLUMEUP
        117 => 161,                   // KPEQUAL -> NUMPAD_EQUALS
        119 => 121,                   // PAUSE -> BREAK
        125 => 117,                   // LEFTMETA
        126 => 118,                   // RIGHTMETA
        127 => 82,                    // COMPOSE -> MENU
        _ => 0,
    }
}

/// Dispatches display events (read by the display's reader thread), makes their upcalls,
/// then flushes. Borrows the connection only between upcalls, which may call back into it.
fn pump(env: &mut JNIEnv) {
    let Some((up, result)) = CONN.with_borrow_mut(|c| {
        let c = c.as_mut()?;
        c.display.tick_fps();
        let result = c.display.dispatch_pending();
        Some((c.up.clone(), result))
    }) else {
        return;
    };
    while let Some(event) = CONN.with_borrow_mut(|c| c.as_mut()?.display.next_event()) {
        up.deliver(env, event);
        if env.exception_check().unwrap_or(true) {
            return;
        }
    }
    if let Err(e) = result {
        eprintln!("E/droiduin: Wayland connection lost: {e}");
        if let Some(c) = CONN.take() {
            c.unwatch();
            clipboard::attach(None);
        }
        // Window -1: every window is gone.
        up.call(env, up.close, &[i(-1)]);
        return;
    }
    CONN.with_borrow(|c| {
        if let Some(c) = c
            && let Err(e) = c.display.flush()
        {
            eprintln!("E/droiduin: Wayland flush failed: {e}");
        }
    });
}

/// Binds the natives, if `droiduin.display.Bridge` is on the classpath.
pub(super) fn register(env: &mut JNIEnv) -> jni::errors::Result<()> {
    let class = match env.find_class(BRIDGE) {
        Ok(class) => class,
        Err(jni::errors::Error::JavaException) => return env.exception_clear(),
        Err(e) => return Err(e),
    };
    let native = |name: &str, sig: &str, fn_ptr: *mut c_void| NativeMethod {
        name: name.into(),
        sig: sig.into(),
        fn_ptr,
    };
    env.register_native_methods(
        class,
        &[
            native(
                "nConnect",
                "(Landroid/os/MessageQueue;I)Z",
                connect as *mut c_void,
            ),
            native("nDisconnect", "()V", disconnect as *mut c_void),
            native(
                "nCreateWindow",
                "(Ljava/lang/String;Ljava/lang/String;IIZZ)I",
                create_window as *mut c_void,
            ),
            native(
                "nSetForeignParent",
                "(ILjava/lang/String;Z)Z",
                set_foreign_parent as *mut c_void,
            ),
            native(
                "nParentHandle",
                "()Ljava/lang/String;",
                parent_handle as *mut c_void,
            ),
            native("nSetShape", "(IIFFZZ)[I", set_shape as *mut c_void),
            native("nSetCrop", "(IIIIIIIII)V", set_crop as *mut c_void),
            native(
                "nSetTitle",
                "(ILjava/lang/String;)V",
                set_title as *mut c_void,
            ),
            native("nActivate", "(I)V", activate as *mut c_void),
            native("nMinimize", "(I)V", minimize as *mut c_void),
            native("nStartupDone", "()V", startup_done as *mut c_void),
            native(
                "nActivateWith",
                "(ILjava/lang/String;)V",
                activate_with as *mut c_void,
            ),
            native("nOutput", "(I)[I", output as *mut c_void),
            native("nPoll", "(I)V", poll as *mut c_void),
            native("nSubmit", "(IJ)Z", submit as *mut c_void),
            native(
                "nCreateDialog",
                "(IIIIIIIII)I",
                create_dialog as *mut c_void,
            ),
            native(
                "nCreatePopup",
                "(IIIIIIIIIIIIIIII)I",
                create_popup as *mut c_void,
            ),
            native(
                "nCreateOverlay",
                "(Ljava/lang/String;Ljava/lang/String;IIZ)I",
                create_overlay as *mut c_void,
            ),
            native("nResizeOverlay", "(III)Z", resize_overlay as *mut c_void),
            native("nInitialDensity", "()F", initial_density as *mut c_void),
            native(
                "nSetOverlayInput",
                "(IZ)V",
                set_overlay_input as *mut c_void,
            ),
            native("nSetDialogInput", "(IZ)V", set_dialog_input as *mut c_void),
            native("nMoveOverlay", "(I)V", move_overlay as *mut c_void),
            native("nSetCursor", "(I)V", set_cursor as *mut c_void),
            native(
                "nSetPointerCapture",
                "(IZ)Z",
                set_pointer_capture as *mut c_void,
            ),
            native(
                "nSetCursorImage",
                "(I[IIIII)V",
                set_cursor_image as *mut c_void,
            ),
            native("nReposition", "(IIIIIIIIIII)Z", reposition as *mut c_void),
            native("nPlaceDialog", "(IIIII)Z", place_dialog as *mut c_void),
            native("nPlaceBelow", "(II)V", place_below as *mut c_void),
            native("nDestroy", "(I)V", destroy as *mut c_void),
            native("nIdleInhibit", "(IZ)V", idle_inhibit as *mut c_void),
            native("nSetOpaque", "(IZZ)V", set_opaque as *mut c_void),
            native("nSetStarting", "(IIJ)V", set_starting as *mut c_void),
            native(
                "nSetCaptionColor",
                "(II)V",
                set_caption_color as *mut c_void,
            ),
            native("nBackKeys", "()I", back_keys as *mut c_void),
            native("nTouchInput", "()Z", touch_input as *mut c_void),
            native(
                "nKeyboardLayouts",
                "()[Ljava/lang/String;",
                keyboard_layouts as *mut c_void,
            ),
            native(
                "nTextInputAvailable",
                "()Z",
                text_input_available as *mut c_void,
            ),
            native(
                "nSetTextInput",
                "(IIILjava/lang/String;IIIIII)V",
                set_text_input as *mut c_void,
            ),
        ],
    )
}

/// `nConnect(queue, socket)`: `socket` is a display connection droiduin-system passed with an
/// activity start (owned from here), or -1 for the display the environment names.
extern "system" fn connect(
    mut env: JNIEnv,
    class: JClass,
    queue: JObject,
    socket: jint,
) -> jboolean {
    // SAFETY: the framework hands over a descriptor it owns and no longer uses.
    let socket = (socket >= 0).then(|| unsafe { OwnedFd::from_raw_fd(socket) });
    if CONN.with_borrow(Option::is_some) {
        return 1;
    }
    let looper = match env.get_field(&queue, "mPtr", "J").and_then(|v| v.j()) {
        Ok(ptr) if ptr != 0 => ptr,
        _ => {
            let _ = env.exception_clear();
            eprintln!("E/droiduin: display: MessageQueue has no native loop");
            return 0;
        }
    };
    let up = match Upcalls::new(&mut env, &class) {
        Ok(up) => up,
        Err(_) => return 0, // NoSuchMethodError pending
    };
    let display = match Display::connect(socket) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("W/droiduin: no Wayland display ({e}); running headless");
            return 0;
        }
    };
    // SAFETY: the handle comes from the calling thread's own live MessageQueue.
    let lp = unsafe { event_loop(looper) };
    // The display's reader thread signals the wake fd when events are waiting.
    let wake = display.wake_fd().as_raw_fd();
    let watch = match lp.add_fd(
        wake,
        libc::EPOLLIN as u32,
        Box::new(|env, _| {
            CONN.with_borrow(|c| c.as_ref().map(|c| c.display.drain_wake()));
            pump(env)
        }),
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("E/droiduin: display: epoll registration failed: {e}");
            return 0;
        }
    };
    lp.set_before_wait(Some(Box::new(|env, _| pump(env))));
    super::egl::set_connection(display.connection().clone());
    super::surface::set_factory(Some(display.surface_factory()));
    clipboard::attach(Some(display.selection()));
    if let Ok(vm) = env.get_java_vm() {
        let _ = MAIN_STACK.set((vm, up.class.clone(), up.main_stack));
    }
    CONN.set(Some(Conn {
        display,
        up,
        looper,
        watch,
    }));
    1
}

/// `Bridge.logMainStack` and the VM to call it in, from the first `nConnect`.
static MAIN_STACK: OnceLock<(JavaVM, GlobalRef, JStaticMethodID)> = OnceLock::new();
/// A [`log_main_stack`] thread runs.
static LOGGING_STACK: AtomicBool = AtomicBool::new(false);

/// Logs the main thread's stack (`Bridge.logMainStack`) while it does not respond, as
/// Android's ANR traces keep it. The call runs on a thread of its own, so the caller (the
/// Wayland reader, the not-responding prompt's watchdog) never waits on the VM; one at a time,
/// and nothing before the display connected.
pub(crate) fn log_main_stack() {
    let Some((vm, class, method)) = MAIN_STACK.get() else {
        return;
    };
    if LOGGING_STACK.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = thread::Builder::new()
        .name("main-stack".into())
        .spawn(move || {
            if let Ok(mut env) = vm.attach_current_thread() {
                let class: &JClass = class.as_obj().into();
                // SAFETY: `method` is `static void logMainStack()` of `class`.
                let r = unsafe {
                    env.call_static_method_unchecked(
                        class,
                        *method,
                        ReturnType::Primitive(Primitive::Void),
                        &[],
                    )
                };
                if r.is_err() {
                    let _ = env.exception_describe();
                    let _ = env.exception_clear();
                }
            }
            LOGGING_STACK.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        LOGGING_STACK.store(false, Ordering::Release);
    }
}

extern "system" fn disconnect(_: JNIEnv, _: JClass) {
    if let Some(c) = CONN.take() {
        c.unwatch();
        clipboard::attach(None);
        super::surface::set_factory(None);
        c.display.log_render_stats();
        // Dropping the display queues its windows' destroy requests; send them now. The
        // socket may outlive it (the process stays for other apps' components, and other
        // threads hold the connection), and the windows would stay on screen until it exits.
        let conn = c.display.connection().clone();
        drop(c);
        let _ = conn.flush();
    }
}

/// A toplevel for `package` (its `app_id` is the package's desktop file id), sized by the
/// package's size mode and the window defaults: `width_dp` x `height_dp` is its remembered
/// size (0 x 0: none), `maximized` whether it was maximized then; `dialog`: its first activity
/// is a dialog, which it opens cropped to (`Display::create_window`).
#[allow(clippy::too_many_arguments)] // JNI: one parameter per Java argument
extern "system" fn create_window(
    mut env: JNIEnv,
    _: JClass,
    title: JString,
    package: JString,
    width_dp: jint,
    height_dp: jint,
    maximized: jboolean,
    dialog: jboolean,
) -> jint {
    let (Ok(title), Ok(package)) = (env.get_string(&title), env.get_string(&package)) else {
        return -1;
    };
    let (title, package) = (String::from(title), String::from(package));
    let app_id = desktop::app_id(&package);
    let policy = live_settings::with(|s| Policy {
        mode: s.permissions.window(&package),
        own: s.permissions.own_window(&package).is_some(),
        defaults: s.permissions.window_defaults,
    })
    .unwrap_or_default();
    let remembered = (width_dp > 0 && height_dp > 0).then_some((width_dp as u32, height_dp as u32));
    with_display(|d| {
        let id = d.create_window(
            &title,
            &app_id,
            policy,
            remembered,
            maximized != 0,
            dialog != 0,
        )?;
        d.export(id);
        Ok(id as jint)
    })
    .unwrap_or(-1)
}

/// `nSetForeignParent(id, handle, modal)`: makes toplevel `id` a child (a modal one with
/// `modal`) of the toplevel another app's process exported as `handle`, or of none (null).
/// Whether the compositor ties windows of different processes.
extern "system" fn set_foreign_parent(
    mut env: JNIEnv,
    _: JClass,
    id: jint,
    handle: JString,
    modal: jboolean,
) -> jboolean {
    let handle = (!handle.is_null())
        .then(|| env.get_string(&handle).ok().map(String::from))
        .flatten();
    with_display(|d| Ok(d.set_foreign_parent(id as u32, handle.as_deref(), modal != 0)))
        .unwrap_or(false)
        .into()
}

/// `nParentHandle()`: the xdg-foreign handle of this process's task window, null before it
/// is exported or without the compositor's support (`crate::parent_window`).
extern "system" fn parent_handle(env: JNIEnv, _: JClass) -> jstring {
    crate::parent_window::get()
        .and_then(|h| env.new_string(h).ok())
        .map_or(std::ptr::null_mut(), JString::into_raw)
}

/// Locks toplevel `id` to the shape its app's size mode gives an activity with these
/// `ActivityInfo` values. Returns the new `[width, height]` px when the size changed, else
/// null; `notify`: the change also comes as `onConfigure`.
#[allow(clippy::too_many_arguments)] // JNI: one parameter per Java argument
extern "system" fn set_shape(
    env: JNIEnv,
    _: JClass,
    id: jint,
    orientation: jint,
    min_aspect: f32,
    max_aspect: f32,
    resizeable: jboolean,
    notify: jboolean,
) -> jintArray {
    let shape = Shape {
        orientation,
        min_aspect,
        max_aspect,
        resizeable: resizeable != 0,
    };
    let Some(size) =
        CONN.with_borrow_mut(|c| c.as_mut()?.display.set_shape(id as u32, shape, notify != 0))
    else {
        return std::ptr::null_mut();
    };
    let values = [size.width_px as jint, size.height_px as jint];
    let Ok(array) = env.new_int_array(2) else {
        return std::ptr::null_mut();
    };
    if env.set_int_array_region(&array, 0, &values).is_err() {
        return std::ptr::null_mut();
    }
    array.into_raw()
}

/// Shows only `x`, `y`, `width` x `height` px of toplevel `id`'s content, in a window of that
/// size, the dialog's card at `card_*` in it; a width or height of 0 shows all of it again.
#[allow(clippy::too_many_arguments)] // JNI: one parameter per Java argument
extern "system" fn set_crop(
    _: JNIEnv,
    _: JClass,
    id: jint,
    x: jint,
    y: jint,
    width: jint,
    height: jint,
    card_x: jint,
    card_y: jint,
    card_width: jint,
    card_height: jint,
) {
    let rect = (width > 0 && height > 0).then_some((
        [x, y, width, height],
        [card_x, card_y, card_width, card_height],
    ));
    CONN.with_borrow_mut(|c| {
        if let Some(c) = c.as_mut() {
            c.display.set_crop(id as u32, rect);
        }
    });
}

extern "system" fn set_title(mut env: JNIEnv, _: JClass, id: jint, title: JString) {
    let Ok(title) = env.get_string(&title) else {
        return;
    };
    let title = String::from(title);
    with_display(|d| d.set_title(id as u32, &title));
}

extern "system" fn activate(_: JNIEnv, _: JClass, id: jint) {
    with_display(|d| {
        d.activate(id as u32);
        Ok(())
    });
}

extern "system" fn minimize(_: JNIEnv, _: JClass, id: jint) {
    with_display(|d| d.minimize(id as u32));
}

extern "system" fn startup_done(_: JNIEnv, _: JClass) {
    with_display(|d| {
        d.startup_done();
        Ok(())
    });
}

extern "system" fn activate_with(mut env: JNIEnv, _: JClass, id: jint, token: JString) {
    let Ok(token) = env.get_string(&token) else {
        return;
    };
    let token = String::from(token);
    with_display(|d| {
        d.activate_with(id as u32, token);
        Ok(())
    });
}

/// The modes of the output window `id` is on: `[current index, then width, height, refresh
/// in mHz per mode]`, or null when there is none.
extern "system" fn output(env: JNIEnv, _: JClass, id: jint) -> jintArray {
    let Some((modes, current)) = CONN.with_borrow(|c| c.as_ref()?.display.output_modes(id as u32))
    else {
        return std::ptr::null_mut();
    };
    let mut values = Vec::with_capacity(1 + modes.len() * 3);
    values.push(current as jint);
    for m in &modes {
        values.extend([m.width, m.height, m.refresh_mhz]);
    }
    let Ok(array) = env.new_int_array(values.len() as i32) else {
        return std::ptr::null_mut();
    };
    if env.set_int_array_region(&array, 0, &values).is_err() {
        return std::ptr::null_mut();
    }
    array.into_raw()
}

/// A dialog of window `parent` whose content is at `x`, `y` px in it, `width` x `height` px,
/// with surface insets `il`, `it`, `ir`, `ib` px around it.
extern "system" fn create_dialog(
    _: JNIEnv,
    _: JClass,
    parent: jint,
    x: jint,
    y: jint,
    width: jint,
    height: jint,
    il: jint,
    it: jint,
    ir: jint,
    ib: jint,
) -> jint {
    let size = (width.max(1) as u32, height.max(1) as u32);
    let insets = [il, it, ir, ib].map(|v| v.max(0) as u32);
    with_display(|d| {
        d.create_dialog(parent as u32, (x, y), size, insets)
            .map(|id| id as jint)
    })
    .unwrap_or(-1)
}

/// A [`Placement`] from the `nCreatePopup` / `nReposition` arguments.
#[allow(clippy::too_many_arguments)]
fn placement(
    ax: jint,
    ay: jint,
    aw: jint,
    ah: jint,
    anchor: jint,
    gravity: jint,
    ox: jint,
    oy: jint,
    width: jint,
    height: jint,
) -> Placement {
    Placement {
        anchor_rect: [ax, ay, aw, ah],
        anchor: anchor as u32,
        gravity: gravity as u32,
        offset: (ox, oy),
        size: (width.max(1) as u32, height.max(1) as u32),
    }
}

/// `flags`: bit 0 grab, bit 1 no input. Surface insets (px) around the content:
/// `il, it, ir, ib`.
#[allow(clippy::too_many_arguments)] // JNI: one parameter per Java argument
extern "system" fn create_popup(
    _: JNIEnv,
    _: JClass,
    parent: jint,
    ax: jint,
    ay: jint,
    aw: jint,
    ah: jint,
    anchor: jint,
    gravity: jint,
    ox: jint,
    oy: jint,
    width: jint,
    height: jint,
    flags: jint,
    il: jint,
    it: jint,
    ir: jint,
    ib: jint,
) -> jint {
    let place = placement(ax, ay, aw, ah, anchor, gravity, ox, oy, width, height);
    let insets = [il, it, ir, ib].map(|v| v.max(0) as u32);
    with_display(|d| {
        d.create_popup(
            parent as u32,
            &place,
            flags & 1 != 0,
            flags & 2 == 0,
            insets,
        )
        .map(|id| id as jint)
    })
    .unwrap_or(-1)
}

/// An overlay window of `package` (its `app_id` is the package's desktop file id) with
/// `width` x `height` px of content; `input`: false gives it an empty input region.
extern "system" fn create_overlay(
    mut env: JNIEnv,
    _: JClass,
    title: JString,
    package: JString,
    width: jint,
    height: jint,
    input: jboolean,
) -> jint {
    let (Ok(title), Ok(package)) = (env.get_string(&title), env.get_string(&package)) else {
        return -1;
    };
    let (title, package) = (String::from(title), String::from(package));
    let app_id = desktop::app_id(&package);
    let size = (width.max(1) as u32, height.max(1) as u32);
    with_display(|d| {
        d.create_overlay(&title, &app_id, size, input != 0)
            .map(|id| id as jint)
    })
    .unwrap_or(-1)
}

extern "system" fn resize_overlay(
    _: JNIEnv,
    _: JClass,
    id: jint,
    width: jint,
    height: jint,
) -> jboolean {
    let size = (width.max(1) as u32, height.max(1) as u32);
    with_display(|d| d.resize_overlay(id as u32, size))
        .is_some()
        .into()
}

extern "system" fn set_overlay_input(_: JNIEnv, _: JClass, id: jint, input: jboolean) {
    with_display(|d| d.set_overlay_input(id as u32, input != 0));
}

/// Gives dialog `id` input over its whole surface, or none.
extern "system" fn set_dialog_input(_: JNIEnv, _: JClass, id: jint, input: jboolean) {
    with_display(|d| d.set_dialog_input(id as u32, input != 0));
}

/// Starts the compositor's interactive move of overlay `id` for the latest press.
extern "system" fn move_overlay(_: JNIEnv, _: JClass, id: jint) {
    with_display(|d| d.move_overlay(id as u32));
}

/// Asks for pointer capture for window `id` (`on`) or releases it; false: refused.
extern "system" fn set_pointer_capture(_: JNIEnv, _: JClass, id: jint, on: jboolean) -> jboolean {
    with_display(|d| Ok(d.set_pointer_capture(id as u32, on != 0)))
        .unwrap_or(false)
        .into()
}

/// Shows `PointerIcon` type `t` as the pointer's cursor.
extern "system" fn set_cursor(_: JNIEnv, _: JClass, t: jint) {
    with_display(|d| {
        d.set_cursor_type(t);
        Ok(())
    });
}

/// Shows a bitmap cursor: `width` x `height` ARGB colors in window `id`'s px, hot spot
/// `hot_x`, `hot_y`.
#[allow(clippy::too_many_arguments)] // JNI: one parameter per Java argument
extern "system" fn set_cursor_image(
    env: JNIEnv,
    _: JClass,
    id: jint,
    argb: JIntArray,
    width: jint,
    height: jint,
    hot_x: jint,
    hot_y: jint,
) {
    let len = env.get_array_length(&argb).unwrap_or(0).max(0) as usize;
    let mut pixels = vec![0; len];
    if env.get_int_array_region(&argb, 0, &mut pixels).is_err() {
        return;
    }
    with_display(|d| {
        d.set_cursor_image(
            id as u32,
            &pixels,
            width.max(0) as u32,
            height.max(0) as u32,
            (hot_x.max(0) as u32, hot_y.max(0) as u32),
        )
    });
}

#[allow(clippy::too_many_arguments)] // JNI: one parameter per Java argument
extern "system" fn reposition(
    _: JNIEnv,
    _: JClass,
    id: jint,
    ax: jint,
    ay: jint,
    aw: jint,
    ah: jint,
    anchor: jint,
    gravity: jint,
    ox: jint,
    oy: jint,
    width: jint,
    height: jint,
) -> jboolean {
    let place = placement(ax, ay, aw, ah, anchor, gravity, ox, oy, width, height);
    with_display(|d| d.reposition_popup(id as u32, &place))
        .is_some()
        .into()
}

extern "system" fn place_dialog(
    _: JNIEnv,
    _: JClass,
    id: jint,
    x: jint,
    y: jint,
    width: jint,
    height: jint,
) -> jboolean {
    let size = (width.max(1) as u32, height.max(1) as u32);
    with_display(|d| d.place_dialog(id as u32, (x, y), size))
        .is_some()
        .into()
}

/// Stacks subsurface window `id` directly below its sibling `sibling`.
extern "system" fn place_below(_: JNIEnv, _: JClass, id: jint, sibling: jint) {
    with_display(|d| d.place_below(id as u32, sibling as u32));
}

extern "system" fn destroy(_: JNIEnv, _: JClass, id: jint) {
    with_display(|d| {
        d.destroy_window(id as u32);
        Ok(())
    });
}

/// Keeps the screen awake (`on`) while window `id` is visible, or stops doing so.
extern "system" fn idle_inhibit(_: JNIEnv, _: JClass, id: jint, on: jboolean) {
    with_display(|d| d.set_idle_inhibit(id as u32, on != 0));
}

extern "system" fn set_opaque(_: JNIEnv, _: JClass, id: jint, opaque: jboolean, holes: jboolean) {
    with_display(|d| d.set_opaque(id as u32, opaque != 0, holes != 0));
}

/// Shows toplevel `id`'s starting window until its first frame: `argb` with the picture
/// handle `picture` (0: none; ownership passes here) centered over it.
extern "system" fn set_starting(_: JNIEnv, _: JClass, id: jint, argb: jint, picture: jlong) {
    // SAFETY: a nonzero handle is a `Box<Picture>` from `nRecordPicture` whose ownership the
    // caller hands over; it is never used again on the Java side.
    let picture = (picture != 0).then(|| *unsafe { Box::from_raw(picture as *mut Picture) });
    with_display(|d| {
        d.set_starting(id as u32, argb as u32, picture);
        Ok(())
    });
}

/// Paints toplevel `id`'s title bar in `argb` (0 or translucent: the neutral bar).
extern "system" fn set_caption_color(_: JNIEnv, _: JClass, id: jint, argb: jint) {
    with_display(|d| {
        d.set_caption_color(id as u32, argb as u32);
        Ok(())
    });
}

/// The shortcuts that work as Back, as bits: 1 Escape, 2 the mouse's back button, 4 Alt+Left,
/// 8 a touchpad swipe right.
extern "system" fn back_keys(_: JNIEnv, _: JClass) -> jint {
    let keys = live_settings::with(|s| s.permissions.window_defaults.back).unwrap_or_default();
    [keys.escape, keys.mouse, keys.alt_left, keys.swipe]
        .iter()
        .enumerate()
        .fold(0, |bits, (i, on)| if *on { bits | 1 << i } else { bits })
}

/// Whether the app's primary mouse button is a finger on the touchscreen (its Touch input
/// switch in the Hub).
extern "system" fn touch_input(_: JNIEnv, _: JClass) -> jboolean {
    live_settings::package()
        .and_then(|p| live_settings::with(|s| s.permissions.touch_input(p)))
        .unwrap_or(false)
        .into()
}

/// The keyboard's layouts (`display::keyboard_layouts`): the active one's index, then five
/// strings per layout (name, description, ISO 639 language, ISO 3166 country, `ascii` when
/// it types ASCII letters, else empty); null on a JNI failure. Any thread.
extern "system" fn keyboard_layouts(mut env: JNIEnv, _: JClass) -> jobjectArray {
    let (layouts, active) = crate::display::keyboard_layouts();
    let result = (|| {
        let array = env.new_object_array(
            (1 + 5 * layouts.len()) as jsize,
            "java/lang/String",
            JObject::null(),
        )?;
        let mut at = 0;
        let mut put = |env: &mut JNIEnv, v: &str| {
            let s = env.new_string(v)?;
            env.set_object_array_element(&array, at, s)?;
            at += 1;
            Ok::<_, jni::errors::Error>(())
        };
        put(&mut env, &active.to_string())?;
        for l in &layouts {
            let ascii = if l.ascii { "ascii" } else { "" };
            for v in [&l.name, &l.description, &l.language, &l.country, ascii] {
                put(&mut env, v)?;
            }
        }
        Ok::<_, jni::errors::Error>(array.into_raw())
    })();
    result.unwrap_or(std::ptr::null_mut())
}

/// Whether the compositor offers input methods (`zwp_text_input_v3`).
extern "system" fn text_input_available(_: JNIEnv, _: JClass) -> jboolean {
    CONN.with_borrow(|c| c.as_ref().is_some_and(|c| c.display.text_input_available()))
        .into()
}

/// The editor an input method serves: window `id` (-1: none), its `inputType` and
/// `imeOptions`, the text around its selection (null: unchanged) with the selection in it
/// (UTF-16 offsets), and the cursor rectangle in window px (`w` < 0: unchanged).
#[allow(clippy::too_many_arguments)] // JNI: one parameter per Java argument
extern "system" fn set_text_input(
    mut env: JNIEnv,
    _: JClass,
    id: jint,
    input_type: jint,
    ime_options: jint,
    text: JString,
    sel_start: jint,
    sel_end: jint,
    x: jint,
    y: jint,
    w: jint,
    h: jint,
) {
    let editor = if id < 0 {
        None
    } else {
        let text = if text.is_null() {
            None
        } else {
            let Ok(s) = env.get_string(&text) else {
                return;
            };
            let offset = |v: jint| v.max(0) as u32;
            // Wayland's cursor is where the selection ends, its anchor where it starts.
            Some((String::from(s), offset(sel_end), offset(sel_start)))
        };
        Some(Editor {
            window: id as u32,
            input_type,
            ime_options,
            text,
            cursor: (w >= 0).then_some([x, y, w, h]),
        })
    };
    CONN.with_borrow_mut(|c| {
        if let Some(c) = c {
            c.display.set_text_input(editor);
        }
    });
}

/// `nInitialDensity()`: the density a new window opens at ([`Display::initial_density`]);
/// 0 without a display.
extern "system" fn initial_density(_: JNIEnv, _: JClass) -> jfloat {
    with_display(|d| Ok(d.initial_density())).unwrap_or(0.0)
}

/// Runs `f` on the calling (main) thread's display; `None` (logged) when there is none or
/// `f` fails.
pub(super) fn with_display<T>(f: impl FnOnce(&mut Display) -> std::io::Result<T>) -> Option<T> {
    CONN.with_borrow_mut(|c| {
        let c = c.as_mut()?;
        f(&mut c.display)
            .inspect_err(|e| eprintln!("E/droiduin: display: {e}"))
            .ok()
    })
}

/// Waits up to `timeout_ms` for display events and delivers them (startup, before the
/// Looper runs).
extern "system" fn poll(mut env: JNIEnv, _: JClass, timeout_ms: jint) {
    let fd = CONN.with_borrow(|c| {
        let c = c.as_ref()?;
        let _ = c.display.flush();
        Some(c.display.wake_fd().as_raw_fd())
    });
    let Some(fd) = fd else {
        return;
    };
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd; the fd stays open while the connection is held.
    unsafe { libc::poll(&mut p, 1, timeout_ms) };
    CONN.with_borrow(|c| c.as_ref().map(|c| c.display.drain_wake()));
    pump(&mut env);
}

/// Presents a `Box<Picture>` handle from `DisplayList.recordPicture`, taking ownership.
extern "system" fn submit(_: JNIEnv, _: JClass, window: jint, picture: jlong) -> jboolean {
    if picture == 0 {
        return 0;
    }
    // SAFETY: the handle is a `Box<Picture>` from `nRecordPicture` whose ownership the
    // caller hands over; it is never used again on the Java side.
    let picture = *unsafe { Box::from_raw(picture as *mut Picture) };
    CONN.with_borrow_mut(|c| {
        let c = c.as_mut()?;
        c.display
            .submit_picture(window as u32, picture, &[])
            .inspect_err(|e| eprintln!("E/droiduin: submit frame: {e}"))
            .ok()
    })
    .is_some()
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keycodes() {
        // Letters (A, M, Q, Z), digits, navigation and function keys.
        assert_eq!(android_keycode(30), 29);
        assert_eq!(android_keycode(50), 41);
        assert_eq!(android_keycode(16), 45);
        assert_eq!(android_keycode(44), 54);
        assert_eq!(android_keycode(2), 8);
        assert_eq!(android_keycode(10), 16);
        assert_eq!(android_keycode(11), 7);
        assert_eq!(android_keycode(1), 111); // Escape -> KEYCODE_ESCAPE (Back is a framework fallback)
        assert_eq!(android_keycode(28), 66);
        assert_eq!(android_keycode(103), 19);
        assert_eq!(android_keycode(59), 131);
        assert_eq!(android_keycode(88), 142);
        assert_eq!(android_keycode(71), 151);
        assert_eq!(android_keycode(75), 148);
        assert_eq!(android_keycode(79), 145);
        assert_eq!(android_keycode(500), 0);
    }

    #[test]
    fn unicode_is_one_printable_char() {
        assert_eq!(unicode(Some("a")), 'a' as i32);
        assert_eq!(unicode(Some("é")), 'é' as i32);
        assert_eq!(unicode(Some("\r")), -1);
        assert_eq!(unicode(Some("ab")), -1);
        assert_eq!(unicode(None), -1);
    }
}
