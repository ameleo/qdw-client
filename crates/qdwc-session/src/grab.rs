// SPDX-License-Identifier: GPL-3.0-only

//! The pointer held for a guest that takes it by relative moves: no tablet nor guest agent,
//! only a mouse that moves by steps (the server says so, `PointerMode`).
//!
//! As VMware's and VirtualBox's windows, the client then holds the pointer once the user
//! clicks the video, and gives it back on Ctrl+Alt (the left Alt: AltGr, a phantom left Ctrl
//! with the right Alt, stays the guest's) or when the window loses the focus. While it holds
//! it:
//! - the mouse's own moves come from Raw Input (WM_INPUT), unaccelerated, the guest applying
//!   its own acceleration, and go to the guest scaled from screen pixels to guest pixels,
//!   gathered and sent at most every few milliseconds;
//! - the system cursor, with the guest's shape, is pinned (ClipCursor to one pixel) where the
//!   guest says its pointer is (`PointerUpdate.position`): drawn by the system, in hardware,
//!   where the guest's is, and never wandering off the window.

use qdwc_core::tr;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_LMENU, VK_MENU};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RID_INPUT, RIDEV_REMOVE, RIM_TYPEMOUSE,
    RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ClipCursor, GetCursorPos, GetSystemMetrics, GetWindowTextW, KillTimer, SM_CXSCREEN,
    SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SetTimer, SetWindowTextW,
};
use windows::core::HSTRING;

/// The timer that sends the gathered moves.
pub const MOTION_TIMER: usize = 2;
/// How often gathered moves go: a mouse polled at 1 kHz would send a message per
/// millisecond; this is under a frame at 120 Hz.
const MOTION_PERIOD_MS: u32 = 8;

/// Whether the guest takes the pointer by relative moves.
static RELATIVE: AtomicBool = AtomicBool::new(false);
/// Whether the client holds the pointer.
static HELD: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct Moves {
    /// Moves not sent yet, in guest pixels: the fractions wait for the next moves.
    dx: f64,
    dy: f64,
    /// The timer that sends them is running.
    timer: bool,
    /// The last position of a mouse that reports where it is rather than how far it went (a
    /// remote desktop's, a pen's), in desktop pixels.
    last: Option<(i32, i32)>,
}

static MOVES: Mutex<Moves> = Mutex::new(Moves {
    dx: 0.0,
    dy: 0.0,
    timer: false,
    last: None,
});

/// The window title without what this module adds to it.
static TITLE: Mutex<Option<String>> = Mutex::new(None);

pub fn relative() -> bool {
    RELATIVE.load(Ordering::Relaxed)
}

pub fn held() -> bool {
    HELD.load(Ordering::Relaxed)
}

/// The server says how the guest takes the pointer. On the session window's thread.
pub fn set_relative(hwnd: HWND, relative: bool) {
    if RELATIVE.swap(relative, Ordering::Relaxed) == relative {
        return;
    }
    crate::cursor::forget_position();
    if !relative {
        release(hwnd);
    }
    title(hwnd);
    crate::cursor::apply();
}

/// The user clicked the video while the guest takes relative moves: the client holds the
/// pointer. Whether it took it (the click then goes no further).
pub fn hold(hwnd: HWND) -> bool {
    if !relative() || HELD.load(Ordering::Relaxed) {
        return false;
    }
    let mouse = RAWINPUTDEVICE {
        // Generic desktop, mouse.
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: RAWINPUTDEVICE_FLAGS(0),
        hwndTarget: hwnd,
    };
    // SAFETY: one valid device description, its size given.
    if let Err(e) = unsafe { RegisterRawInputDevices(&[mouse], size_of::<RAWINPUTDEVICE>() as u32) }
    {
        log::warn!("the mouse's moves cannot be read, the pointer stays free: {e}");
        return false;
    }
    HELD.store(true, Ordering::Relaxed);
    *MOVES.lock().unwrap() = Moves::default();
    // Pinned where the guest's pointer is, or where the user clicked until the guest says.
    match crate::cursor::position() {
        Some((screen, pixel)) => pin(screen, pixel),
        None => {
            let mut at = POINT::default();
            // SAFETY: valid out-pointer.
            if unsafe { GetCursorPos(&mut at) }.is_ok() {
                clip(at);
            }
        }
    }
    log::info!("pointer held for the guest (Ctrl+Alt gives it back)");
    title(hwnd);
    crate::cursor::apply();
    true
}

/// Gives the pointer back: Ctrl+Alt, the focus lost, the guest taking absolute positions.
pub fn release(hwnd: HWND) {
    if !HELD.swap(false, Ordering::Relaxed) {
        return;
    }
    let mouse = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    };
    // SAFETY: plain calls; removing a registration needs no window.
    unsafe {
        let _ = RegisterRawInputDevices(&[mouse], size_of::<RAWINPUTDEVICE>() as u32);
        let _ = ClipCursor(None);
        let _ = KillTimer(Some(hwnd), MOTION_TIMER);
    }
    *MOVES.lock().unwrap() = Moves::default();
    // Their ups would no longer reach the guest.
    crate::input::release_buttons();
    log::info!("pointer given back");
    title(hwnd);
    crate::cursor::apply();
}

/// A key went down while the client holds the pointer: Ctrl with the left Alt gives it back.
/// The keys still go to the guest.
pub fn key_down(hwnd: HWND, vk: u16) {
    if !held() || (vk != VK_CONTROL.0 && vk != VK_MENU.0) {
        return;
    }
    // SAFETY: reading this thread's keyboard state.
    let (ctrl, left_alt) = unsafe {
        (
            GetKeyState(i32::from(VK_CONTROL.0)) < 0,
            GetKeyState(i32::from(VK_LMENU.0)) < 0,
        )
    };
    if ctrl && left_alt {
        release(hwnd);
    }
}

/// WM_INPUT: the mouse moved. Gathered in guest pixels, sent by [`MOTION_TIMER`].
pub fn raw_input(hwnd: HWND, lparam: LPARAM) {
    if !held() {
        return;
    }
    let mut input = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: `input` is a RAWINPUT, the largest a mouse event takes, its size given.
    let read = unsafe {
        GetRawInputData(
            HRAWINPUT(lparam.0 as *mut c_void),
            RID_INPUT,
            Some(&mut input as *mut RAWINPUT as *mut c_void),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX || read == 0 || input.header.dwType != RIM_TYPEMOUSE.0 {
        return;
    }
    // SAFETY: a mouse event, so the union holds a RAWMOUSE.
    let mouse = unsafe { input.data.mouse };
    let mut moves = MOVES.lock().unwrap();
    let (dx, dy) = if mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0 {
        // Where it is, from 0 to 65535 across the desktop or the main screen.
        let at = absolute(
            mouse.lLastX,
            mouse.lLastY,
            mouse.usFlags.0 & MOUSE_VIRTUAL_DESKTOP.0 != 0,
        );
        let moved = moves.last.map_or((0, 0), |l| (at.0 - l.0, at.1 - l.1));
        moves.last = Some(at);
        moved
    } else {
        (mouse.lLastX, mouse.lLastY)
    };
    if dx == 0 && dy == 0 {
        return;
    }
    let screen = crate::cursor::position().map_or_else(crate::cursor::screen, |(s, _)| s);
    let scale = crate::screens::scale(screen);
    let scale = if scale > 0.0 { scale } else { 1.0 };
    moves.dx += f64::from(dx) / scale;
    moves.dy += f64::from(dy) / scale;
    if !moves.timer {
        moves.timer = true;
        // SAFETY: a timer of our own window.
        unsafe { SetTimer(Some(hwnd), MOTION_TIMER, MOTION_PERIOD_MS, None) };
    }
}

/// A position in Raw Input's absolute units, on the desktop.
fn absolute(x: i32, y: i32, virtual_desktop: bool) -> (i32, i32) {
    // SAFETY: plain queries.
    let (left, top, width, height) = unsafe {
        if virtual_desktop {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        } else {
            (
                0,
                0,
                GetSystemMetrics(SM_CXSCREEN),
                GetSystemMetrics(SM_CYSCREEN),
            )
        }
    };
    (
        left + (i64::from(x) * i64::from(width) / 65535) as i32,
        top + (i64::from(y) * i64::from(height) / 65535) as i32,
    )
}

/// MOTION_TIMER: sends the whole pixels gathered; the fractions wait for the next moves.
pub fn send_moves(hwnd: HWND) {
    let (dx, dy) = {
        let mut moves = MOVES.lock().unwrap();
        let (dx, dy) = whole(moves.dx, moves.dy);
        moves.dx -= f64::from(dx);
        moves.dy -= f64::from(dy);
        moves.timer = false;
        (dx, dy)
    };
    // SAFETY: a timer of our own window.
    let _ = unsafe { KillTimer(Some(hwnd), MOTION_TIMER) };
    if held() && (dx != 0 || dy != 0) {
        crate::input::pointer_motion(dx, dy);
    }
}

/// The whole pixels of a move, towards zero, within what a message carries.
fn whole(dx: f64, dy: f64) -> (i32, i32) {
    let limit = f64::from(i32::MAX);
    (
        dx.trunc().clamp(-limit, limit) as i32,
        dy.trunc().clamp(-limit, limit) as i32,
    )
}

/// The guest put its pointer at `pixel` of `screen`: the system cursor goes there, while the
/// client holds the pointer.
pub fn pin(screen: usize, pixel: (u32, u32)) {
    if !held() {
        return;
    }
    if let Some(at) = crate::screens::on_desktop(screen, pixel) {
        clip(at);
    }
}

fn clip(at: POINT) {
    let one = RECT {
        left: at.x,
        top: at.y,
        right: at.x + 1,
        bottom: at.y + 1,
    };
    // SAFETY: a valid rectangle; the system copies it.
    let _ = unsafe { ClipCursor(Some(&one)) };
}

/// Titles the window `text`, keeping the hint on taking the pointer if it shows one.
pub fn set_title(hwnd: HWND, text: &str) {
    let mut base = TITLE.lock().unwrap();
    if base.is_some() {
        *base = Some(text.to_string());
        drop(base);
        title(hwnd);
    } else {
        // SAFETY: our own window, a valid string.
        let _ = unsafe { SetWindowTextW(hwnd, &HSTRING::from(text)) };
    }
}

/// Says in the window title how to take or give back the pointer.
fn title(hwnd: HWND) {
    let mut base = TITLE.lock().unwrap();
    let plain = base.get_or_insert_with(|| {
        let mut text = [0u16; 512];
        // SAFETY: our own window, a buffer of the given size.
        let n = unsafe { GetWindowTextW(hwnd, &mut text) };
        String::from_utf16_lossy(&text[..n.max(0) as usize])
    });
    let hint = match (relative(), held()) {
        (true, true) => tr!(
            " — Ctrl+Alt pour libérer la souris",
            " — Ctrl+Alt to release the mouse"
        ),
        // The guest takes relative moves but the client does not hold the pointer.
        (true, false) => tr!(
            " — Cliquez dans la fenêtre pour utiliser la souris",
            " — Click in the window to use the mouse"
        ),
        _ => "",
    };
    let text = format!("{plain}{hint}");
    if hint.is_empty() {
        *base = None;
    }
    // SAFETY: our own window, a valid string.
    let _ = unsafe { SetWindowTextW(hwnd, &HSTRING::from(text)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_go_by_whole_pixels() {
        assert_eq!(whole(2.7, -2.7), (2, -2));
        assert_eq!(whole(0.4, -0.9), (0, 0));
        assert_eq!(whole(1e12, -1e12), (i32::MAX, -i32::MAX));
    }
}
