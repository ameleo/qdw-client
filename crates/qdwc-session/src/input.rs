// SPDX-License-Identifier: GPL-3.0-only

//! Keyboard and mouse of the session window, sent to the server's `input` data channel as
//! `qdw.v1` events (modelled on RDP's): keys by scancode, so the guest applies its own layout,
//! the pointer in guest pixels, lock keys synchronised on focus, everything released when the
//! focus goes.
//!
//! The scancode quirks below were found in the Qt client against QEMU: Windows reports a few
//! keys with flags that do not match the PC scancode set.
//!
//! In full screen, as mstsc does by default, a low-level keyboard hook also sends the guest the
//! keys Windows keeps for itself: the Windows keys, Print Screen, Alt+Tab, Alt+Esc and Ctrl+Esc.
//! In a window, Print Screen goes to the guest when it comes up. Ctrl+Alt+End sends
//! Ctrl+Alt+Del, which no application can take from Windows.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use qdw_protocol::v1::{
    Button, InputEvent, Key, LockKeys, PointerButton, PointerMotion, PointerMove, Wheel,
    input_event,
};
use qdwc_core::signalling::InputSender;
use windows::Win32::Foundation::LRESULT;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, ReleaseCapture, SetCapture,
    VK_APPS, VK_CAPITAL, VK_CONTROL, VK_END, VK_ESCAPE, VK_LCONTROL, VK_LWIN, VK_MENU, VK_NUMLOCK,
    VK_PAUSE, VK_RWIN, VK_SCROLL, VK_SNAPSHOT, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetMessageTime, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_UP, MSG, PM_NOREMOVE, PeekMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// Where events go; set once the session is connected.
static SENDER: Mutex<Option<InputSender>> = Mutex::new(None);
/// Keys the guest believes down: (scancode, extended, extended1).
static KEYS: Mutex<Option<HashSet<(u32, bool, bool)>>> = Mutex::new(None);
/// Mouse buttons the guest believes down.
static BUTTONS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// The session window, for the keyboard hook, and whether it is in full screen.
static SESSION: AtomicIsize = AtomicIsize::new(0);
static FULLSCREEN: AtomicBool = AtomicBool::new(false);
/// Ctrl+Alt+End went to the guest as Ctrl+Alt+Del: its release must release Del too, even if
/// Ctrl or Alt came up first.
static END_AS_DELETE: AtomicBool = AtomicBool::new(false);
/// The keyboard hook, while installed (an HHOOK as an integer).
static HOOK: AtomicIsize = AtomicIsize::new(0);
/// AltGr's phantom left Ctrls that the hook saw going to the session window, not handled yet.
static PHANTOMS: Mutex<Phantoms> = Mutex::new(Phantoms::new());

/// The scancode the low-level hook reports for the left Ctrl that Windows adds in front of
/// AltGr: 0x1D with bit 0x200, which a real Ctrl never has. The window's messages lose that
/// bit, so the hook tells them apart.
const PHANTOM_CTRL: u32 = 0x21d;

/// AltGr's phantom Ctrls seen by the hook, by message time and direction, until their window
/// message comes. The hook runs before Windows queues the key, so each is recorded before its
/// message can be handled; those that went to another window are dropped as older ones.
struct Phantoms(VecDeque<(u32, bool)>);

impl Phantoms {
    /// More than enough for the keys queued while the window thread is busy.
    const KEPT: usize = 16;

    const fn new() -> Self {
        Self(VecDeque::new())
    }

    fn record(&mut self, time: u32, down: bool) {
        if self.0.len() == Self::KEPT {
            self.0.pop_front();
        }
        self.0.push_back((time, down));
    }

    /// Whether the left Ctrl message of `time` going `down` is a phantom the hook saw; it and
    /// the older ones are forgotten.
    fn take(&mut self, time: u32, down: bool) -> bool {
        match self.0.iter().position(|&p| p == (time, down)) {
            Some(i) => {
                self.0.drain(..=i);
                true
            }
            None => false,
        }
    }
}

/// Installs the keyboard hook for `hwnd`'s session: it tells AltGr's phantom Ctrl apart, and
/// takes the Windows keys only while the session is in full screen and in front. On the thread
/// of the window's message loop, which the hook needs.
pub fn install_hook(hwnd: HWND) {
    SESSION.store(hwnd.0 as isize, Ordering::Relaxed);
    // SAFETY: a low-level hook with a procedure that lives for the process; removed by
    // `remove_hook` once the message loop is over.
    let hooked = unsafe {
        GetModuleHandleW(None).and_then(|module| {
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), Some(module.into()), 0)
        })
    };
    match hooked {
        Ok(hook) => HOOK.store(hook.0 as isize, Ordering::Relaxed),
        Err(e) => log::warn!("no keyboard hook, the Windows keys stay on the client: {e}"),
    }
}

/// Removes the keyboard hook: the message loop is over, nothing would run the hook any more,
/// and every key of the desktop would wait for it until Windows gives up.
pub fn remove_hook() {
    let hook = HOOK.swap(0, Ordering::Relaxed);
    if hook != 0 {
        // SAFETY: the hook installed by `install_hook`, removed once, on its thread.
        let _ = unsafe { UnhookWindowsHookEx(HHOOK(hook as *mut _)) };
    }
}

pub fn set_fullscreen(fullscreen: bool) {
    FULLSCREEN.store(fullscreen, Ordering::Relaxed);
}

fn held(vk: u16) -> bool {
    // SAFETY: reading the asynchronous key state.
    let state = unsafe { GetAsyncKeyState(i32::from(vk)) };
    state < 0
}

/// Keys Windows acts on before any window sees them, which go to the guest instead.
fn captured(vk: u16) -> bool {
    match vk {
        v if v == VK_LWIN.0 || v == VK_RWIN.0 || v == VK_APPS.0 => true,
        // Windows keeps its press for the screenshot (the Snipping Tool on Windows 11).
        v if v == VK_SNAPSHOT.0 => true,
        // Alt+Tab, Alt+Esc.
        v if v == VK_TAB.0 || v == VK_ESCAPE.0 => {
            held(VK_MENU.0) || (v == VK_ESCAPE.0 && held(VK_CONTROL.0))
        }
        _ => false,
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to the event's KBDLLHOOKSTRUCT.
        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        // SAFETY: a plain query.
        let front = unsafe { GetForegroundWindow() };
        let ours = front.0 as isize == SESSION.load(Ordering::Relaxed);
        let down = event.flags.0 & LLKHF_UP.0 == 0;
        if ours && event.vkCode == u32::from(VK_LCONTROL.0) && event.scanCode == PHANTOM_CTRL {
            PHANTOMS.lock().unwrap().record(event.time, down);
        }
        let capturing = match crate::settings::current().windows_keys {
            crate::settings::WindowsKeys::FullScreen => FULLSCREEN.load(Ordering::Relaxed),
            crate::settings::WindowsKeys::Always => true,
            crate::settings::WindowsKeys::Never => false,
        };
        if ours && capturing && captured(event.vkCode as u16) {
            let extended = event.flags.0 & LLKHF_EXTENDED.0 != 0;
            forward(event.scanCode & 0xff, extended, false, down);
            // Swallowed: Windows does not see it, the guest does.
            return LRESULT(1);
        }
    }
    // SAFETY: passing the event on, as every hook must.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub fn set_sender(sender: InputSender) {
    *SENDER.lock().unwrap() = Some(sender);
}

fn send(events: Vec<InputEvent>) {
    if let Some(sender) = SENDER.lock().unwrap().as_ref() {
        sender.send(events);
    }
}

fn event(e: input_event::Event) -> InputEvent {
    InputEvent { event: Some(e) }
}

fn key_event(scancode: u32, extended: bool, extended1: bool, down: bool) -> InputEvent {
    event(input_event::Event::Key(Key {
        scancode,
        extended,
        extended1,
        down,
    }))
}

/// A key message of the session window. Returns whether it was handled (always, but for
/// messages that are not keys).
pub fn key(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
    let down = match message {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return false,
    };
    let vk = wparam.0 as u16;
    let mut scancode = ((lparam.0 >> 16) & 0xff) as u32;
    let mut extended = (lparam.0 >> 24) & 1 == 1;
    let mut extended1 = false;

    if vk == VK_CONTROL.0 && !extended && is_altgr_ctrl(hwnd, down) {
        // AltGr arrives as a left Ctrl and a right Alt. The guest's layout makes AltGr from the
        // right Alt alone; the extra Ctrl would turn AltGr+E into Ctrl+AltGr+E.
        return true;
    }
    let as_delete = vk == VK_END.0 && {
        let held = down_for_guest(scancode, extended, false);
        let (as_delete, remapped) = end_as_delete(
            down,
            held,
            ctrl_alt(),
            END_AS_DELETE.load(Ordering::Relaxed),
        );
        END_AS_DELETE.store(remapped, Ordering::Relaxed);
        as_delete
    };
    if as_delete {
        // Ctrl+Alt+End: Ctrl+Alt+Del for the guest, as in mstsc.
        (scancode, extended) = (0x53, true);
    } else if vk == VK_PAUSE.0 {
        // Pause is E1 1D 45 on the wire; the protocol carries it as 0x1D with extended1.
        (scancode, extended, extended1) = (0x1d, false, true);
    } else if vk == VK_NUMLOCK.0 {
        // Windows flags NumLock as extended, but its scancode is plain 0x45.
        extended = false;
    } else if scancode == 0x36 {
        // Right Shift is plain 0x36; Windows sometimes flags it extended.
        extended = false;
    }
    if scancode == 0 {
        // Injected keys may come without a scancode: derive it from the virtual key.
        // SAFETY: a pure lookup.
        let sc = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) };
        scancode = sc & 0xff;
        extended = sc >> 8 == 0xe0;
    }
    if scancode == 0 || scancode > 0x7f {
        return true;
    }
    if vk == VK_SNAPSHOT.0 && !down && !down_for_guest(scancode, extended, extended1) {
        // Windows keeps Print Screen's press for itself and lets only its release through:
        // the guest gets the whole key, or it would drop a release with no press.
        forward(scancode, extended, extended1, true);
    }
    forward(scancode, extended, extended1, down);
    true
}

/// Whether the guest believes the key down.
fn down_for_guest(scancode: u32, extended: bool, extended1: bool) -> bool {
    KEYS.lock()
        .unwrap()
        .as_ref()
        .is_some_and(|keys| keys.contains(&(scancode, extended, extended1)))
}

/// Whether an End message goes to the guest as Del, and whether End is then down as Del:
/// decided when End goes down with Ctrl and Alt held, and kept for its repeats and its release,
/// whatever Ctrl and Alt do meanwhile, so the guest releases the key it got. `held` says the
/// guest has End itself down (a repeat of an End pressed alone).
fn end_as_delete(down: bool, held: bool, ctrl_alt: bool, remapped: bool) -> (bool, bool) {
    if !down {
        return (remapped, false);
    }
    let as_delete = remapped || (!held && ctrl_alt);
    (as_delete, as_delete)
}

fn ctrl_alt() -> bool {
    held(VK_CONTROL.0) && held(VK_MENU.0)
}

/// Sends a key to the guest and tracks which keys it believes down.
fn forward(scancode: u32, extended: bool, extended1: bool, down: bool) {
    {
        let mut keys = KEYS.lock().unwrap();
        let keys = keys.get_or_insert_with(HashSet::new);
        if down {
            keys.insert((scancode, extended, extended1));
        } else if !keys.remove(&(scancode, extended, extended1)) {
            // Not down for the guest: the release of AltGr's phantom Ctrl, or of a key
            // pressed before the window had the focus. Nothing to release.
            return;
        }
    }
    send(vec![key_event(scancode, extended, extended1, down)]);
}

/// Whether the left Ctrl being handled is the one Windows adds in front of AltGr: the hook saw
/// it as such, or else the next message is the right Alt of the same transition, with the same
/// timestamp. Only the hook is reliable: the right Alt may not be queued yet when the Ctrl is
/// handled.
fn is_altgr_ctrl(hwnd: HWND, down: bool) -> bool {
    // SAFETY: the time of the message being handled, on its thread.
    let time = unsafe { GetMessageTime() } as u32;
    if PHANTOMS.lock().unwrap().take(time, down) {
        return true;
    }
    let mut next = MSG::default();
    let (first, last) = if down {
        (WM_KEYDOWN, WM_SYSKEYDOWN)
    } else {
        (WM_KEYUP, WM_SYSKEYUP)
    };
    // SAFETY: peeking our own queue without removing anything.
    unsafe {
        if !PeekMessageW(&mut next, Some(hwnd), first, last, PM_NOREMOVE).as_bool() {
            return false;
        }
        let same_direction = matches!(
            (down, next.message),
            (true, WM_KEYDOWN | WM_SYSKEYDOWN) | (false, WM_KEYUP | WM_SYSKEYUP)
        );
        same_direction
            && next.wParam.0 as u16 == VK_MENU.0
            && (next.lParam.0 >> 24) & 1 == 1
            && next.time == time
    }
}

/// The window got the focus: bring the guest's lock keys in line with the client's.
pub fn focus_gained() {
    let toggled = |vk: u16| {
        // SAFETY: reading this thread's keyboard state.
        let state = unsafe { GetKeyState(i32::from(vk)) };
        state & 1 == 1
    };
    send(vec![event(input_event::Event::LockKeys(LockKeys {
        caps_lock: toggled(VK_CAPITAL.0),
        num_lock: toggled(VK_NUMLOCK.0),
        scroll_lock: toggled(VK_SCROLL.0),
    }))]);
}

/// The window lost the focus: release every key and button the guest believes down, or one
/// would stay stuck (the key up goes to another window).
pub fn focus_lost() {
    let mut events: Vec<InputEvent> = KEYS
        .lock()
        .unwrap()
        .take()
        .unwrap_or_default()
        .into_iter()
        .map(|(sc, ext, ext1)| key_event(sc, ext, ext1, false))
        .collect();
    let buttons = std::mem::take(&mut *BUTTONS.lock().unwrap());
    events.extend(buttons.into_iter().map(|b| button_event(b, false)));
    if !events.is_empty() {
        // SAFETY: releasing our own capture, if any.
        let _ = unsafe { ReleaseCapture() };
        send(events);
    }
}

fn move_event(screen: usize, (x, y): (u32, u32)) -> InputEvent {
    event(input_event::Event::PointerMove(PointerMove {
        screen: screen as u32,
        x,
        y,
    }))
}

fn button_event(button: i32, down: bool) -> InputEvent {
    event(input_event::Event::PointerButton(PointerButton {
        button,
        down,
    }))
}

/// The pointer moved to `guest`, a pixel of guest screen `screen`.
pub fn pointer_moved(screen: usize, guest: (u32, u32)) {
    send(vec![move_event(screen, guest)]);
}

/// The pointer moved by `(dx, dy)` guest pixels, while the guest takes relative moves.
pub fn pointer_motion(dx: i32, dy: i32) {
    send(vec![event(input_event::Event::PointerMotion(
        PointerMotion { dx, dy },
    ))]);
}

/// Releases every mouse button the guest believes down: the client lets the pointer go, and
/// the button ups would no longer reach the guest.
pub fn release_buttons() {
    let buttons = std::mem::take(&mut *BUTTONS.lock().unwrap());
    if !buttons.is_empty() {
        // SAFETY: releasing our own capture, if any.
        let _ = unsafe { ReleaseCapture() };
        send(
            buttons
                .into_iter()
                .map(|b| button_event(b, false))
                .collect(),
        );
    }
}

/// A mouse button went down or up with the pointer at `at`: a guest screen and its pixel.
pub fn pointer_button(hwnd: HWND, button: Button, down: bool, at: Option<(usize, (u32, u32))>) {
    let b = button as i32;
    log::trace!(
        "button {button:?} {} at {at:?}",
        if down { "down" } else { "up" }
    );
    let mut events = Vec::with_capacity(2);
    if let Some((screen, guest)) = at {
        events.push(move_event(screen, guest));
    }
    {
        let mut buttons = BUTTONS.lock().unwrap();
        if down {
            if !buttons.contains(&b) {
                buttons.push(b);
            }
            // Keep the pointer while a button is down, even outside the window (a drag).
            // SAFETY: capturing for our own window.
            unsafe { SetCapture(hwnd) };
        } else {
            buttons.retain(|&x| x != b);
            if buttons.is_empty() {
                // SAFETY: releasing our own capture.
                let _ = unsafe { ReleaseCapture() };
            }
        }
    }
    events.push(button_event(b, down));
    send(events);
}

/// Wheel rotation in 1/120 of a notch, positive `dy` up and positive `dx` right, as Windows
/// reports it.
pub fn wheel(dx: i32, dy: i32) {
    send(vec![event(input_event::Event::Wheel(Wheel { dx, dy }))]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phantom_ctrl_is_recognised_once_by_its_time_and_direction() {
        let mut phantoms = Phantoms::new();
        phantoms.record(100, true);
        assert!(!phantoms.take(101, true));
        assert!(!phantoms.take(100, false));
        assert!(phantoms.take(100, true));
        assert!(!phantoms.take(100, true));
        phantoms.record(100, true);
        phantoms.record(100, false);
        assert!(phantoms.take(100, true));
        assert!(phantoms.take(100, false));
    }

    #[test]
    fn end_is_released_as_the_key_it_was_pressed_as() {
        // Ctrl+Alt+End: Del down, repeated, then up even once Ctrl and Alt are up.
        assert_eq!(end_as_delete(true, false, true, false), (true, true));
        assert_eq!(end_as_delete(true, false, false, true), (true, true));
        assert_eq!(end_as_delete(false, false, false, true), (true, false));
        // End alone, then Ctrl and Alt: End repeats and comes up as End.
        assert_eq!(end_as_delete(true, false, false, false), (false, false));
        assert_eq!(end_as_delete(true, true, true, false), (false, false));
        assert_eq!(end_as_delete(false, true, true, false), (false, false));
    }

    #[test]
    fn phantoms_that_went_elsewhere_are_forgotten() {
        let mut phantoms = Phantoms::new();
        // Seen by the hook while another window took the keys, then ours.
        phantoms.record(10, true);
        phantoms.record(20, true);
        assert!(phantoms.take(20, true));
        assert!(!phantoms.take(10, true));
        for t in 0..100 {
            phantoms.record(t, true);
        }
        assert_eq!(phantoms.0.len(), Phantoms::KEPT);
        assert!(phantoms.take(99, true));
    }
}
