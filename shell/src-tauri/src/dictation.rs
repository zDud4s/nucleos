//! Where a dictation actually happens: the OS calls, and the order they go in.
//!
//! This module holds no rules. Every decision it acts on comes from `voice`, which is pure and
//! tested; what lives here is the part that cannot be tested without a desktop — a global hotkey, a
//! window handle, the keyboard state, the clipboard, and a synthesised keystroke.
//!
//! The microphone and the HTTP call are deliberately NOT here. `cpal` cannot currently be built
//! alongside Tauri (it compiles against `windows-core` 0.61 while `tauri` 2.11 requires 0.62, and its
//! `#[implement]` macros resolve to the wrong one), so capture happens in the webview. The samples
//! cross to this process as the raw body of one IPC call (`voice_capture::voice_submit`), which Tauri
//! carries as bytes and not as JSON, and `voice_capture` frames, posts and delivers them through the
//! functions here. `voice_paste` stays for a webview that did its own POST. The browser owns device
//! permission, and this process keeps everything that has to reach into another application.

use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::voice::{
    decide_paste, on_hotkey, should_restore_clipboard, wait_for_modifier_release, HotkeyAction,
    ModifierWait, PasteDecision, Phase, WindowId,
};

/// How long to wait for the hotkey's own modifiers to come up, as polls of `MODIFIER_POLL`.
/// Two seconds in total: long enough for someone still lifting their fingers, short enough that a
/// modifier stuck by a lost key event does not hold the text hostage.
const MODIFIER_POLLS: u32 = 100;
const MODIFIER_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// How long to let the target application read our clipboard before offering the old one back.
/// The receiving application reads the clipboard on its own schedule; restoring immediately would
/// hand it the previous value and paste the wrong text.
const CLIPBOARD_SETTLE: std::time::Duration = std::time::Duration::from_millis(120);

/// Emitted to the webview so it knows to open or close the microphone. The hotkey is registered in
/// this process; the device lives in the other one.
const START_EVENT: &str = "voice://start";
const STOP_EVENT: &str = "voice://stop";
/// Emitted by the third chord, and carrying nothing.
/// The asymmetry with the other two is the design: a dictation is a recording this process drives
/// (it holds a window handle and pastes into it), while a conversation is a mode that lives
/// entirely in the webview (`shell/src/lib/conversation.ts` says why). This process only
/// contributes a chord that works while the window is unfocused.
const CONVERSATION_EVENT: &str = "voice://conversation-toggle";

/// What the shell is doing right now, and which window it promised the text to.
#[derive(Default)]
pub struct Dictation {
    inner: Mutex<Inner>,
}

/// `recorded_into` is captured the moment the hotkey fires and never refreshed. That is the whole
/// point: it is the evidence `decide_paste` compares against later, and refreshing it would make the
/// comparison always succeed.
#[derive(Default)]
struct Inner {
    phase: Phase,
    recorded_into: Option<WindowId>,
    kind: Kind,
}

/// Which of the two hotkeys started this. Serialised into the event the webview reads, and from there
/// into the núcleo's `kind` query parameter, so the spellings have to match `core/src/voice.rs`'s
/// lowercase enum and the migration's CHECK constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Dictation,
    Memo,
}

/// What became of a transcript this process was asked to type.
#[derive(Debug, Clone, Serialize)]
pub struct Delivery {
    /// Whether the text was actually typed into the window that was in front.
    pub pasted: bool,
    /// Why it was not, when it was not. `None` when it was pasted.
    pub held: Option<&'static str>,
}

// -------------------------------------------------------------------------------------------------
// Which display server is in front of us, and what to say when it is one that cannot be typed into.
// -------------------------------------------------------------------------------------------------

/// Offered to the person when the desktop itself forbids the paste, and read verbatim by
/// On Wayland no client may synthesise input into another client's window, so the text goes to the
/// clipboard and the sentence says where it went.
#[cfg(target_os = "linux")]
const WAYLAND_HELD: &str = "this desktop runs Wayland, which lets no application type into another; the text is on the clipboard, paste it yourself";

/// Offered to the person when the desktop gives no application a system-wide key grab, and read
/// Sibling of `WAYLAND_HELD`: a Wayland compositor hands an ordinary client no global hotkey, so
/// the chords would "register" and never fire. Compiled in test builds on every host, so the
/// decision below is testable anywhere.
#[cfg(any(target_os = "linux", test))]
const NO_GLOBAL_HOTKEYS: &str =
    "this desktop runs Wayland, which gives no application global hotkeys; use the buttons below";

/// Which display server this session runs, as far as the environment is willing to say.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Session {
    Wayland,
    X11,
    Unknown,
}

/// Reads the session out of the three variables that carry it, in the only order that is safe.
/// A Wayland claim beats a `DISPLAY`: XWayland exports `DISPLAY` too, so "a DISPLAY means X11"
/// would synthesise keystrokes a compositor never delivers. An empty string is absent (a badly
/// unset variable), and a session type naming X11 with no display behind it is `Unknown`.
#[cfg(any(target_os = "linux", test))]
fn session_from(
    wayland_display: Option<&str>,
    xdg_session_type: Option<&str>,
    display: Option<&str>,
) -> Session {
    fn present(value: Option<&str>) -> Option<&str> {
        value.filter(|value| !value.is_empty())
    }

    if present(wayland_display).is_some() || present(xdg_session_type) == Some("wayland") {
        Session::Wayland
    } else if present(display).is_some() {
        Session::X11
    } else {
        Session::Unknown
    }
}

/// Whether this session has global hotkeys to give, and the sentence to show when it has not.
/// `None` means "no reason to refuse", not "no desktop": X11 delivers the grabs, and an
/// unidentifiable session is an incomplete environment, so refusing there would take working chords
/// away. Only Wayland accepts the registration and then delivers nothing. Pure and compiled in test
/// builds everywhere.
#[cfg(any(target_os = "linux", test))]
fn hotkeys_unavailable_for(session: Session) -> Option<&'static str> {
    match session {
        Session::Wayland => Some(NO_GLOBAL_HOTKEYS),
        Session::X11 | Session::Unknown => None,
    }
}

// -------------------------------------------------------------------------------------------------
// The Windows shim. Three calls, no decisions.
// -------------------------------------------------------------------------------------------------

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
        VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    /// `V`. The Win32 headers define no `VK_V` — the letter keys are their ASCII codes — so the
    /// literal is the canonical spelling rather than a magic number.
    const VK_V: VIRTUAL_KEY = 0x56;

    /// The window in front, or `None` when there isn't one we can name.
    ///
    /// A null handle is a real answer, not an error: it is what a locked screen or another desktop
    /// returns. `voice::decide_paste` treats `None` as "do not type", which is why this reports it
    /// rather than substituting a zero.
    pub fn foreground_window() -> Option<isize> {
        let handle = unsafe { GetForegroundWindow() };
        if handle.is_null() {
            None
        } else {
            Some(handle as isize)
        }
    }

    /// Whether any key a hotkey chord can use is still physically down.
    ///
    /// Both Win keys are included even though no default chord uses one, because the hotkey is
    /// configurable and a chord we did not anticipate must not be able to leak into the paste.
    pub fn modifiers_down() -> bool {
        const CHORD: [VIRTUAL_KEY; 5] = [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN];
        CHORD.iter().any(|key| {
            // The HIGH bit means "down right now". The low bit means "was pressed since the last
            // call", a different question that would report true for a chord already released.
            (unsafe { GetAsyncKeyState(i32::from(*key)) } as u16 & 0x8000) != 0
        })
    }

    /// Sends Ctrl+V as four events in one call.
    ///
    /// One `SendInput` rather than four: the call is atomic with respect to other threads' input, so
    /// nothing can interleave a keystroke between our Ctrl-down and our V.
    pub fn send_paste() -> bool {
        fn key(vk: VIRTUAL_KEY, up: bool) -> INPUT {
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: 0,
                        dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }
        }
        let events = [
            key(VK_CONTROL, false),
            key(VK_V, false),
            key(VK_V, true),
            key(VK_CONTROL, true),
        ];
        let sent = unsafe {
            SendInput(
                events.len() as u32,
                events.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        sent as usize == events.len()
    }

    /// Nothing about Windows forbids one process typing into another's window, so there is never a
    /// reason to hold the text. A function rather than a constant so that every platform answers
    /// the same question, and so `deliver` needs no `cfg` of its own.
    pub fn paste_unsupported() -> Option<&'static str> {
        None
    }
}

// -------------------------------------------------------------------------------------------------
// The Linux shim. The X11 protocol spoken directly, and an honest refusal on Wayland.
// -------------------------------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod platform {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt as _, KeyButMask, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
    };
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::wrapper::ConnectionExt as _;

    use super::{session_from, Session, WAYLAND_HELD};

    /// `Control_L` and lowercase `v`, as keysyms. A keysym is what a key MEANS; XTest wants a
    /// keycode, which is where on this particular keyboard that meaning currently sits - so the
    /// mapping is read at paste time rather than hardcoded, or a Dvorak layout pastes whatever key
    /// happens to sit where QWERTY keeps its V.
    const CONTROL_L: u32 = 0xffe3;
    const LOWERCASE_V: u32 = 0x0076;

    /// The session, read from this process's own environment.
    fn session() -> Session {
        let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
        let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
        let display = std::env::var("DISPLAY").ok();
        session_from(
            wayland_display.as_deref(),
            xdg_session_type.as_deref(),
            display.as_deref(),
        )
    }

    /// The window the window manager says is active, or `None` when there is no answer to trust.
    /// `_NET_ACTIVE_WINDOW` (EWMH) is the window manager's answer; a WM without it has no such
    /// property, which is `None`, not an error. Non-X11 sessions are `None` too
    /// (`voice::decide_paste` treats `None` as "do not type").
    pub fn foreground_window() -> Option<isize> {
        if session() != Session::X11 {
            return None;
        }
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        // `only_if_exists`: asking for the atom must not create it. A zero back means no window
        // manager ever set the property, so there is nothing to read.
        let atom = conn
            .intern_atom(true, b"_NET_ACTIVE_WINDOW")
            .ok()?
            .reply()
            .ok()?
            .atom;
        if atom == x11rb::NONE {
            return None;
        }
        let reply = conn
            .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let window = reply.value32()?.next()?;
        if window == 0 {
            None
        } else {
            Some(window as isize)
        }
    }

    /// Whether any key a hotkey chord can use is still physically down.
    /// `true` on every failure: "cannot tell" is treated as "do not type" across this module.
    /// `MOD1` is Alt and `MOD4` is Super; X reports the modifier, not the key, so there is no
    /// left/right bit.
    pub fn modifiers_down() -> bool {
        let chord = KeyButMask::SHIFT | KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4;
        let Ok((conn, screen)) = x11rb::connect(None) else {
            return true;
        };
        let Some(root) = conn.setup().roots.get(screen).map(|screen| screen.root) else {
            return true;
        };
        let Ok(cookie) = conn.query_pointer(root) else {
            return true;
        };
        let Ok(reply) = cookie.reply() else {
            return true;
        };
        u16::from(reply.mask & chord) != 0
    }

    /// Sends Ctrl+V through the XTest extension.
    /// XTest rather than `send_event`, whose events are flagged synthetic and dropped by most
    /// toolkits. X has no atomic batch, so the four events go as four requests, then `flush` and
    /// `sync`; `sync` turns a refused request into an error.
    pub fn send_paste() -> bool {
        let Ok((conn, screen)) = x11rb::connect(None) else {
            return false;
        };
        let Some(root) = conn.setup().roots.get(screen).map(|screen| screen.root) else {
            return false;
        };
        let (Some(control), Some(v)) = (
            keycode_for(&conn, CONTROL_L),
            keycode_for(&conn, LOWERCASE_V),
        ) else {
            return false;
        };
        let events = [
            (KEY_PRESS_EVENT, control),
            (KEY_PRESS_EVENT, v),
            (KEY_RELEASE_EVENT, v),
            (KEY_RELEASE_EVENT, control),
        ];
        for (kind, keycode) in events {
            if conn
                .xtest_fake_input(kind, keycode, 0, root, 0, 0, 0)
                .is_err()
            {
                return false;
            }
        }
        conn.flush().is_ok() && conn.sync().is_ok()
    }

    /// Why the text cannot be typed on this desktop, when it cannot.
    /// Wayland only, and by design: a compositor delivers input to the focused client and nobody
    /// else. `None` elsewhere, an unidentified session included (`foreground_window` refuses that
    /// one itself).
    pub fn paste_unsupported() -> Option<&'static str> {
        if session() == Session::Wayland {
            Some(WAYLAND_HELD)
        } else {
            None
        }
    }

    /// Where this keyboard currently keeps a given keysym, or `None` when it keeps it nowhere.
    /// The server reports the whole table at once, `keysyms_per_keycode` entries per key from
    /// `min_keycode`; the first chunk holding the keysym, offset by `min_keycode`, is the keycode.
    fn keycode_for(conn: &impl Connection, keysym: u32) -> Option<u8> {
        let (min, max) = {
            let setup = conn.setup();
            (setup.min_keycode, setup.max_keycode)
        };
        let count = max.checked_sub(min)?.checked_add(1)?;
        let mapping = conn.get_keyboard_mapping(min, count).ok()?.reply().ok()?;
        let per_keycode = usize::from(mapping.keysyms_per_keycode);
        if per_keycode == 0 {
            return None;
        }
        let index = mapping
            .keysyms
            .chunks(per_keycode)
            .position(|keysyms| keysyms.contains(&keysym))?;
        u8::try_from(usize::from(min) + index).ok()
    }
}

// -------------------------------------------------------------------------------------------------
// The macOS shim. Quartz events, and an honest refusal until Accessibility has been granted.
// -------------------------------------------------------------------------------------------------

/// Offered to the person when macOS has not granted this application Accessibility access, and read
/// verbatim by `shell/src/pages/Voice.tsx`. Synthesising input into another application is a
/// permission macOS asks the person to grant, so until then the text goes to the clipboard and the
/// sentence says where to turn it on.
#[cfg(target_os = "macos")]
const ACCESSIBILITY_HELD: &str = "macOS has not given NucleOS Accessibility access, so it cannot type; the text is on the clipboard. Allow it in System Settings > Privacy & Security > Accessibility";

/// Whether the flags Quartz reports include any key a hotkey chord can use.
/// A function so the one macOS decision checkable without a Mac (the READING of documented bits) is
/// tested everywhere. The four are `CGEventFlags`' Shift 0x20000, Control 0x40000, Alternate
/// 0x80000 (Option) and Command 0x100000. Other bits (caps lock ON, numeric pad) are not held keys,
/// and counting them would refuse every paste.
#[cfg(any(target_os = "macos", test))]
fn flags_hold_a_modifier(flags: u64) -> bool {
    const SHIFT: u64 = 0x20000;
    const CONTROL: u64 = 0x40000;
    const OPTION: u64 = 0x80000;
    const COMMAND: u64 = 0x100000;
    flags & (SHIFT | CONTROL | OPTION | COMMAND) != 0
}

/// Which window a dictation will be compared against, from the PID that owns the frontmost one.
/// macOS gives no supported way to name another application's window, so the remembered window is
/// the owner PID: two windows of the SAME application compare equal. This is a deliberate loss of
/// precision, not an oversight; it errs toward letting a paste through into an app the person did
/// dictate into. `None` survives the mapping because `decide_paste` reads it as "do not type".
#[cfg(any(target_os = "macos", test))]
fn macos_front_window_id(pid: Option<i32>) -> Option<isize> {
    pid.map(|pid| pid as isize)
}

#[cfg(target_os = "macos")]
mod platform {
    use core_foundation::base::{CFGetTypeID, TCFType};
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::number::{CFNumber, CFNumberRef};
    use core_foundation::string::CFStringRef;
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, CGKeyCode};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowLayer, kCGWindowListExcludeDesktopElements,
        kCGWindowListOptionOnScreenOnly, kCGWindowOwnerPID,
    };

    use super::{flags_hold_a_modifier, macos_front_window_id, ACCESSIBILITY_HELD};

    /// `V`. `kVK_ANSI_V` from `<Carbon/HIToolbox/Events.h>`, which names a POSITION on an ANSI
    /// keyboard rather than a letter - a virtual keycode is the physical key - so this stays the
    /// paste key whatever layout is active, the way the Linux shim has to look its keycode up.
    const KEY_V: CGKeyCode = 9;

    /// `kCGEventSourceStateHIDSystemState`. The hardware's own state, which is what "is a key
    /// physically down" means; the combined session state would answer for synthesised events too.
    const HID_SYSTEM_STATE: i32 = 1;

    /// Not in `core-graphics` 0.25 - it wraps `CGEventSourceCreate` and the event constructors but
    /// not the flags query - so it is declared here, against the framework the rest of this module
    /// already links.
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        /// The modifier flags currently held for a given source state, as `CGEventFlags` bits.
        fn CGEventSourceFlagsState(state_id: i32) -> u64;
    }

    /// Whether this process has been granted Accessibility access.
    ///
    /// It lives in `ApplicationServices` rather than `CoreGraphics`, and in no wrapper crate this
    /// project already depends on. Deliberately the reading call and not
    /// `AXIsProcessTrustedWithOptions`, which is the one that can raise the system prompt: raising
    /// a prompt from inside a paste is not this function's business.
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        /// Declared returning `u8` and not `bool`: C's `Boolean` is `typedef unsigned char`, and
        /// a Rust `bool` holding anything but 0 or 1 is undefined behaviour rather than a wrong
        /// answer. Apple returns 0 or 1, so the byte is taken as a byte and compared at the call
        /// site.
        fn AXIsProcessTrusted() -> u8;
    }

    /// The application in front, named by the PID that owns its frontmost window, or `None` when
    /// there is no answer to trust.
    /// `kCGWindowListOptionOnScreenOnly` lists windows front to back, so the FIRST layer-0 entry is
    /// the frontmost ordinary window; the layer filter keeps the menu bar, Dock and floating panels
    /// out, and `kCGWindowListExcludeDesktopElements` drops the desktop. The list is public
    /// information, so it answers before Accessibility is granted (`paste_unsupported` refuses
    /// then).
    pub fn foreground_window() -> Option<isize> {
        let windows = copy_window_info(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID,
        )?;
        let owner = windows.iter().find_map(|window| {
            let window = *window;
            if window.is_null() {
                return None;
            }
            // Get rule: the array owns the dictionary, so this retains it for as long as the
            // borrow lasts and releases it at the end of the closure.
            let info = unsafe { CFDictionary::wrap_under_get_rule(window as CFDictionaryRef) };
            if number(&info, unsafe { kCGWindowLayer })? != 0 {
                return None;
            }
            i32::try_from(number(&info, unsafe { kCGWindowOwnerPID })?).ok()
        });
        macos_front_window_id(owner)
    }

    /// One integer-valued entry of a window description, or `None` when it is absent or is not a
    /// number.
    ///
    /// The type check is not defensive tidiness. These dictionaries are heterogeneous - strings,
    /// booleans and rectangles live beside the numbers - and handing a `CFStringRef` to
    /// `CFNumberGetValue` is undefined behaviour rather than a wrong answer.
    fn number(info: &CFDictionary, key: CFStringRef) -> Option<i64> {
        let value = *info.find(key as *const std::ffi::c_void)?;
        if value.is_null() || unsafe { CFGetTypeID(value) } != CFNumber::type_id() {
            return None;
        }
        unsafe { CFNumber::wrap_under_get_rule(value as CFNumberRef) }.to_i64()
    }

    /// Whether any key a hotkey chord can use is still physically down.
    /// The other shims treat "cannot tell" as "do not type", but `CGEventSourceFlagsState` has no
    /// error channel, so an unreadable state looks like nothing held. That is the API's shape, not
    /// a choice made here.
    pub fn modifiers_down() -> bool {
        flags_hold_a_modifier(unsafe { CGEventSourceFlagsState(HID_SYSTEM_STATE) })
    }

    /// Sends Cmd+V as two Quartz events, each carrying the Command flag.
    /// Two events, not the Windows shim's four: on macOS the modifier is a flag on the key event,
    /// set before posting. `CGEventTapLocation::HID` posts at the hardware tap, where a real
    /// keypress would enter. Posting reports nothing back, so the answer is whether both events
    /// could be created; a missing Accessibility grant is caught earlier by `paste_unsupported`.
    pub fn send_paste() -> bool {
        let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
            return false;
        };
        let (Ok(down), Ok(up)) = (
            CGEvent::new_keyboard_event(source.clone(), KEY_V, true),
            CGEvent::new_keyboard_event(source, KEY_V, false),
        ) else {
            return false;
        };
        for event in [down, up] {
            event.set_flags(CGEventFlags::CGEventFlagCommand);
            event.post(CGEventTapLocation::HID);
        }
        true
    }

    /// Why the text cannot be typed on this Mac, when it cannot.
    /// Accessibility is a permission the person grants in System Settings; until then a posted
    /// event is accepted and delivered nowhere, so this is asked before any event is created and
    /// `deliver()` puts the text on the clipboard instead.
    pub fn paste_unsupported() -> Option<&'static str> {
        if unsafe { AXIsProcessTrusted() } != 0 {
            None
        } else {
            Some(ACCESSIBILITY_HELD)
        }
    }
}

/// Everywhere else the shim reports "cannot tell", which every decision already treats as "do not
/// type". The shell targets Windows, Linux and macOS; this exists so the crate builds and tests on
/// whatever else somebody compiles it on.
#[cfg(all(not(windows), not(target_os = "linux"), not(target_os = "macos")))]
mod platform {
    pub fn foreground_window() -> Option<isize> {
        None
    }
    pub fn modifiers_down() -> bool {
        true
    }
    pub fn send_paste() -> bool {
        false
    }
    pub fn paste_unsupported() -> Option<&'static str> {
        None
    }
}

fn clipboard_text() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok()
}

fn set_clipboard_text(text: &str) -> bool {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(text.to_string()))
        .is_ok()
}

// -------------------------------------------------------------------------------------------------
// Commands
// -------------------------------------------------------------------------------------------------

/// Called by the hotkey handler, and by the tab's own buttons so dictation works without a hotkey.
///
/// Returns what the caller should now be doing, so nothing outside this module has to know the state
/// machine.
#[tauri::command]
pub fn voice_hotkey(
    app: AppHandle,
    state: State<'_, Dictation>,
    memo: bool,
) -> Result<&'static str, String> {
    let mut inner = state.inner.lock().map_err(|_| poisoned())?;
    let (next, action) = on_hotkey(inner.phase);
    inner.phase = next;

    match action {
        HotkeyAction::StartRecording => {
            // Captured BEFORE the recording and never refreshed — this is the evidence
            // `decide_paste` will compare against when the transcript comes back.
            inner.recorded_into = platform::foreground_window();
            inner.kind = if memo { Kind::Memo } else { Kind::Dictation };
            let kind = inner.kind;
            drop(inner);
            crate::voice_capture::sync_tray(&app, next);
            app.emit(START_EVENT, kind).map_err(|e| e.to_string())?;
            Ok("recording")
        }
        HotkeyAction::StopAndTranscribe => {
            drop(inner);
            crate::voice_capture::sync_tray(&app, next);
            app.emit(STOP_EVENT, ()).map_err(|e| e.to_string())?;
            Ok("transcribing")
        }
        // A press while the núcleo is still working. Absorbed rather than queued: two dictations
        // typing into one window is the outcome being prevented, and a dropped press costs a press.
        HotkeyAction::Ignore => Ok("busy"),
    }
}

/// What phase the shell is in, so the tab can show it without keeping a second copy.
#[tauri::command]
pub fn voice_phase(state: State<'_, Dictation>) -> Result<&'static str, String> {
    let inner = state.inner.lock().map_err(|_| poisoned())?;
    Ok(match inner.phase {
        Phase::Idle => "idle",
        Phase::Recording => "recording",
        Phase::Transcribing => "transcribing",
    })
}

/// Whether a paste is legitimate in this phase: only while the transcript of a finished recording
/// is being delivered.
fn may_paste(phase: Phase) -> bool {
    phase == Phase::Transcribing
}

/// Types a transcript into the window the dictation started in, or explains why it did not.
///
/// The three refusals are `voice`'s, not this function's. What is here is only the order: check the
/// window, wait for the chord, borrow the clipboard, paste, and give the clipboard back only if it is
/// still ours to give.
#[tauri::command]
pub fn voice_paste(
    app: AppHandle,
    state: State<'_, Dictation>,
    text: String,
) -> Result<Delivery, String> {
    let delivery = finish_paste(&state, &text);
    crate::voice_capture::sync_tray(&app, Phase::Idle);
    delivery
}

/// The body of `voice_paste`, shared with `voice_submit`, which delivers what it transcribed itself.
pub(crate) fn finish_paste(state: &Dictation, text: &str) -> Result<Delivery, String> {
    let recorded_into = {
        let mut inner = state.inner.lock().map_err(|_| poisoned())?;
        // Only a dictation that has been recorded and is being transcribed has anything to paste.
        // Without this guard the command typed arbitrary text into the front window on demand.
        if !may_paste(inner.phase) {
            return Err("no dictation is waiting to be pasted".to_string());
        }
        // Released here rather than at the end: pasting takes up to two seconds of waiting for a
        // chord, and holding the phase across that would absorb every press made in the meantime.
        inner.phase = Phase::Idle;
        inner.recorded_into.take()
    };
    Ok(deliver(text, recorded_into))
}

/// Starts a submission: only a recording that has been stopped may be sent, and the kind it was
/// started as is the shell's to say, not the caller's.
pub(crate) fn begin_submit(state: &Dictation) -> Result<Kind, String> {
    let inner = state.inner.lock().map_err(|_| poisoned())?;
    if !may_paste(inner.phase) {
        return Err("no recording is waiting to be transcribed".to_string());
    }
    Ok(inner.kind)
}

/// Back to idle with nothing promised to any window.
pub(crate) fn abandon_now(state: &Dictation) {
    if let Ok(mut inner) = state.inner.lock() {
        inner.phase = Phase::Idle;
        inner.recorded_into = None;
    }
}

/// Puts the shell back to idle when the webview could not finish — a refused capture, an unreachable
/// daemon, a microphone the person declined.
/// Without this the phase stays `Transcribing`, which absorbs every later press.
#[tauri::command]
pub fn voice_abandon(app: AppHandle, state: State<'_, Dictation>) -> Result<(), String> {
    {
        let mut inner = state.inner.lock().map_err(|_| poisoned())?;
        inner.phase = Phase::Idle;
        inner.recorded_into = None;
    }
    crate::voice_capture::sync_tray(&app, Phase::Idle);
    Ok(())
}

/// Asked by the Voice tab BEFORE it registers anything: a desktop that gives no global hotkeys
/// gets the sentence instead of three chords nobody will ever hear.
/// Only Linux has a session to read; Windows and macOS give real grabs, so the answer there is
/// `None` by construction.
#[tauri::command]
pub fn voice_hotkeys_unavailable() -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    {
        let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
        let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
        let display = std::env::var("DISPLAY").ok();
        hotkeys_unavailable_for(session_from(
            wayland_display.as_deref(),
            xdg_session_type.as_deref(),
            display.as_deref(),
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Called by the Voice tab once it has read `GET /voice/config`, because that is the only place the
/// configured chords exist — `~/.nucleos/voice.yaml` is self-governing and the shell may not read it.
/// Re-registering replaces what was there, so editing the config and reloading the tab is enough.
#[tauri::command]
pub fn voice_register_hotkeys(
    app: AppHandle,
    dictation: String,
    memo: String,
    conversation: String,
    capture: String,
) -> Vec<String> {
    register_hotkeys(&app, &dictation, &memo, &conversation, &capture)
}

fn poisoned() -> String {
    "the shell's dictation state is poisoned".to_string()
}

fn deliver(text: &str, recorded_into: Option<WindowId>) -> Delivery {
    let held = |reason| Delivery {
        pasted: false,
        held: Some(reason),
    };

    // Asked first: on a desktop that lets no application type into another the clipboard IS the
    // delivery, and every question below is about a keystroke that will not be sent.
    if let Some(reason) = platform::paste_unsupported() {
        let _ = set_clipboard_text(text);
        return held(reason);
    }
    if decide_paste(recorded_into, platform::foreground_window()) != PasteDecision::Paste {
        return held("the window you dictated into is no longer in front");
    }
    if wait_for_modifier_release(
        platform::modifiers_down,
        || std::thread::sleep(MODIFIER_POLL),
        MODIFIER_POLLS,
    ) != ModifierWait::Released
    {
        return held("a modifier key is still held");
    }

    // Saved before ours goes in, so there is something to give back. `None` is fine: it means there
    // was nothing readable to restore, not that the paste cannot happen.
    let borrowed = clipboard_text();
    if !set_clipboard_text(text) {
        return held("the clipboard could not be written");
    }
    // Re-checked because waiting for the chord took real time, and this is the last moment before a
    // keystroke leaves this process.
    if decide_paste(recorded_into, platform::foreground_window()) != PasteDecision::Paste {
        restore(borrowed, text);
        return held("focus moved while waiting for the modifier keys");
    }
    let sent = platform::send_paste();
    restore(borrowed, text);
    if sent {
        Delivery {
            pasted: true,
            held: None,
        }
    } else {
        held("the keystroke could not be sent")
    }
}

/// Gives the clipboard back, but only when what is in it is still exactly what we put there.
fn restore(borrowed: Option<String>, ours: &str) {
    let Some(previous) = borrowed else { return };
    std::thread::sleep(CLIPBOARD_SETTLE);
    if should_restore_clipboard(ours, clipboard_text().as_deref()) {
        set_clipboard_text(&previous);
    }
}

/// Registers both chords, treating a refusal as information rather than as a failure to start.
///
/// A chord already taken by another application cannot be registered, and that is common — the shell
/// must still run, with the tab able to say which one did not take. Dictation stays reachable from the
/// tab's own buttons, so a collision costs convenience and not the feature.
fn register_hotkeys(
    app: &AppHandle,
    dictation: &str,
    memo: &str,
    conversation: &str,
    capture: &str,
) -> Vec<String> {
    use tauri_plugin_global_shortcut::GlobalShortcutExt;

    // Whatever was registered before is dropped first: without this, changing a chord in the config
    // leaves the old one live and the shell answers to both.
    let _ = app.global_shortcut().unregister_all();

    let mut refused = Vec::new();
    let mut failures = Vec::new();
    for (chord, chord_kind) in [
        (dictation, Chord::Dictation),
        (memo, Chord::Memo),
        (conversation, Chord::Conversation),
        (capture, Chord::Capture),
    ] {
        if chord.trim().is_empty() {
            continue;
        }
        let handle = app.clone();
        let registered = app
            .global_shortcut()
            .on_shortcut(chord, move |_, _, event| {
                // Pressed only. A chord reports both press and release, and acting on both would
                // start and immediately stop every recording — and would toggle the conversation
                // mode in and straight back out on every press.
                if event.state() != tauri_plugin_global_shortcut::ShortcutState::Pressed {
                    return;
                }
                let app = handle.clone();
                match chord_kind {
                    Chord::Conversation => {
                        if let Err(error) = app.emit(CONVERSATION_EVENT, ()) {
                            eprintln!("[voice] could not toggle conversation: {error}");
                        }
                    }
                    Chord::Capture => {
                        // The quick-capture window, and nothing else: the chord is global, so the
                        // main window must not come forward behind the box.
                        if let Err(error) = crate::quick_capture::open(&app) {
                            eprintln!("[voice] could not open the quick capture: {error}");
                        }
                    }
                    Chord::Dictation | Chord::Memo => {
                        let state = app.state::<Dictation>();
                        let is_memo = chord_kind == Chord::Memo;
                        if let Err(error) = voice_hotkey(app.clone(), state, is_memo) {
                            eprintln!("[voice] hotkey failed: {error}");
                        }
                    }
                }
            });
        if let Err(error) = registered {
            refused.push(chord.to_string());
            failures.push(crate::voice_capture::HotkeyFailure {
                role: chord_kind.role(),
                chord: chord.to_string(),
                reason: error.to_string(),
            });
        }
    }
    // Reported even when empty, so a banner from an earlier failed attempt clears.
    crate::voice_capture::report_failures(app, failures);
    refused
}

/// Which of the four chords fired.
/// A third enum rather than a third `Kind`: two chords start a recording this process owns, the
/// third toggles a mode it does not, and `Kind` serialises into the núcleo's `kind` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chord {
    Dictation,
    Memo,
    Conversation,
    Capture,
}

impl Chord {
    /// The name the webview sees in a registration failure.
    fn role(self) -> &'static str {
        match self {
            Self::Dictation => "dictation",
            Self::Memo => "memo",
            Self::Conversation => "conversation",
            Self::Capture => "capture",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kind_spellings_match_the_nucleos_enum() {
        // `core/src/voice.rs` declares `Kind` with `rename_all = "lowercase"` and migration 0036's
        // CHECK constraint accepts exactly these two. A mismatch is a runtime refusal and nothing at
        // compile time, because the value travels as a query string.
        assert_eq!(
            serde_json::to_string(&Kind::Dictation).unwrap(),
            "\"dictation\""
        );
        assert_eq!(serde_json::to_string(&Kind::Memo).unwrap(), "\"memo\"");
    }

    #[test]
    fn a_paste_is_refused_unless_a_recording_is_being_transcribed() {
        assert!(!may_paste(Phase::Idle));
        assert!(!may_paste(Phase::Recording));
        assert!(may_paste(Phase::Transcribing));
    }

    #[test]
    fn a_fresh_state_holds_no_window_so_nothing_can_be_pasted_into_by_default() {
        let inner = Inner::default();
        assert_eq!(inner.phase, Phase::Idle);
        assert_eq!(inner.recorded_into, None);
        // The pairing that matters: with no remembered window, delivery must refuse rather than type
        // into whatever happens to be in front.
        assert!(!deliver("some text", inner.recorded_into).pasted);
    }

    /// Off-Windows every shim answer has to be the one that refuses to type.
    #[cfg(all(not(windows), not(target_os = "linux"), not(target_os = "macos")))]
    #[test]
    fn the_non_windows_shim_never_types() {
        assert_eq!(platform::foreground_window(), None);
        assert!(platform::modifiers_down());
        assert!(!platform::send_paste());
    }

    /// A Wayland desktop is still Wayland when XWayland has handed us a `DISPLAY`.
    #[test]
    fn wayland_wins_over_an_xwayland_display() {
        // XWayland exports `DISPLAY` as well, so "a DISPLAY means X11" would misread Wayland as X11
        // and the paste would fail silently.
        assert_eq!(
            session_from(Some("wayland-0"), None, Some(":0")),
            Session::Wayland
        );
        // The other route to the same answer. A process started outside the compositor's own
        // environment can be missing `WAYLAND_DISPLAY` while the session type still says plainly
        // what the desktop is, and that claim is enough on its own.
        assert_eq!(
            session_from(None, Some("wayland"), Some(":0")),
            Session::Wayland
        );
    }

    /// X11 is what is left once nothing claims Wayland.
    #[test]
    fn x11_is_a_display_with_no_wayland() {
        // A plain X11 session: a display, and no claim of Wayland from either direction.
        assert_eq!(session_from(None, None, Some(":0")), Session::X11);
        // A session type naming something else is not a Wayland claim. Only the exact word counts,
        // because it is the one the desktop's own session files agree on.
        assert_eq!(session_from(None, Some("x11"), Some(":0")), Session::X11);
        assert_eq!(session_from(None, Some("tty"), Some(":1")), Session::X11);
        // An exported-but-empty `WAYLAND_DISPLAY` is a variable somebody cleared, not a compositor.
        // Reading it as present would refuse to type on a desktop that can be typed into.
        assert_eq!(session_from(Some(""), None, Some(":0")), Session::X11);
    }

    /// With nothing to type into, the answer has to be "cannot tell" rather than a guess.
    #[test]
    fn no_display_at_all_is_unknown() {
        // A headless run — ssh, a systemd service, a container — has no desktop at all. `Unknown` is
        // what lets the refusal say so, instead of picking X11 and dying at the XTest call.
        assert_eq!(session_from(None, None, None), Session::Unknown);
        // Empty is absent on all three, not present-and-blank.
        assert_eq!(session_from(Some(""), Some(""), Some("")), Session::Unknown);
        // And a session type with no display behind it names no server anything can reach.
        assert_eq!(session_from(None, Some("x11"), Some("")), Session::Unknown);
    }

    /// A Wayland session has no global hotkeys to give, and the page has to be told so.
    /// Pins the silent failure: no Wayland compositor gives a system-wide grab, so chords would
    /// register and never fire. `None` means no reason to refuse, so X11 and Unknown keep their
    /// hotkeys.
    #[test]
    fn no_global_hotkeys_on_a_wayland_session() {
        let wayland = hotkeys_unavailable_for(Session::Wayland);
        assert!(
            wayland.is_some_and(|sentence| !sentence.trim().is_empty()),
            "a Wayland session has to come back with a sentence to show, got {wayland:?}"
        );
        assert_eq!(
            hotkeys_unavailable_for(Session::X11),
            None,
            "X11 delivers global hotkeys, so there is nothing to refuse"
        );
        assert_eq!(
            hotkeys_unavailable_for(Session::Unknown),
            None,
            "a session nothing could identify is not a reason to take the hotkeys away"
        );
    }

    /// A modifier the person is still holding turns a synthesized Cmd+V into another chord.
    #[test]
    fn any_held_modifier_blocks_the_paste() {
        // With Shift held the synthesized chord arrives as Cmd+Shift+V, a different command; so a
        // held modifier HOLDS the paste and the text stays on the clipboard.
        assert!(!flags_hold_a_modifier(0));
        // The four `CGEventFlags` bits that count, each one alone: Shift, Control, Option, Command.
        assert!(flags_hold_a_modifier(0x20000));
        assert!(flags_hold_a_modifier(0x40000));
        assert!(flags_hold_a_modifier(0x80000));
        assert!(flags_hold_a_modifier(0x100000));
        // Two of them together are still "something is held".
        assert!(flags_hold_a_modifier(0x20000 | 0x100000));
        // A bit outside the mask is not a held key.
        assert!(!flags_hold_a_modifier(0x1));
    }

    /// A front window is named by the process that owns it, and that costs precision on purpose.
    #[test]
    fn a_front_window_is_named_by_its_owner_pid() {
        // See `macos_window_id`: two windows of the same app compare equal, on purpose.
        assert_eq!(macos_front_window_id(Some(4321)), Some(4321));
        // Nothing in front is nothing to remember, and the `None` has to survive the mapping:
        // turning it into an id would let delivery paste into whatever happens to be there.
        assert_eq!(macos_front_window_id(None), None);
    }

    /// The capture chord opens the quick-capture window and leaves the main window where it is.
    /// An effect on windows, so no app exists to assert it against; the arm is read instead.
    #[test]
    fn the_capture_chord_opens_the_quick_capture_window_and_not_the_main_one() {
        let source = include_str!("dictation.rs");
        let arm = source
            .split("Chord::Capture => {")
            .nth(1)
            .expect("the capture chord has an arm")
            .split("Chord::Dictation | Chord::Memo")
            .next()
            .expect("the arm ends");
        assert!(arm.contains("crate::quick_capture::open(&app)"), "{arm}");
        assert!(!arm.contains("\"main\""), "{arm}");
        assert!(!arm.contains("emit("), "{arm}");
    }
}
