// SPDX-License-Identifier: GPL-3.0-only

//! The guest's screens, each shown in a window: the session window shows the first; in full
//! screen with several monitors, as mstsc's "use all my monitors", each further monitor gets a
//! borderless window showing the next screen. Every screen shows its pictures as they come.
//!
//! The pointer goes from one screen to the next as from one monitor to the next: a mouse
//! message is placed by its position on the desktop, not by the window that got it (a drag
//! keeps the mouse captured by the window it started in).

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, PostMessageW};
use windows::core::BOOL;

use crate::renderer;

/// What a screen's window shows.
#[derive(Default)]
struct Screen {
    /// Its window, 0 when it has none (windowed: only the first screen shows).
    hwnd: isize,
    /// The latest picture: the decoding thread replaces it, the window uploads it.
    picture: Option<renderer::Frame>,
    /// The size of the last picture shown.
    fitted: (u32, u32),
}

/// The most guest screens a session shows: a screen number from the server beyond it is
/// ignored, before it sizes anything.
pub const MAX: usize = 16;

static SCREENS: Mutex<Vec<Screen>> = Mutex::new(Vec::new());
/// How many screens the guest sends: the video tracks of the offer.
static OFFERED: AtomicUsize = AtomicUsize::new(0);

fn with<T>(screen: usize, f: impl FnOnce(&mut Screen) -> T) -> T {
    let mut screens = SCREENS.lock().unwrap();
    if screens.len() <= screen {
        screens.resize_with(screen + 1, Screen::default);
    }
    f(&mut screens[screen])
}

/// The screens whose stream libwebrtc decodes in software, inside the pass-through decoder
/// (VP9 profile 1, AV1 High): libwebrtc still names that decoder "Passthrough".
static SOFTWARE: Mutex<Vec<bool>> = Mutex::new(Vec::new());

/// `screen`'s stream goes to libwebrtc's software decoder, or back to the hardware.
pub fn set_software(screen: usize, software: bool) {
    let mut screens = SOFTWARE.lock().unwrap();
    if screens.len() <= screen {
        screens.resize(screen + 1, false);
    }
    screens[screen] = software;
}

/// Whether `screen`'s stream is decoded in software.
pub fn software(screen: usize) -> bool {
    SOFTWARE
        .lock()
        .unwrap()
        .get(screen)
        .copied()
        .unwrap_or(false)
}

/// The guest sends screen `screen` (0 the first).
pub fn offered(screen: usize) {
    OFFERED.fetch_max(screen + 1, Ordering::Relaxed);
}

/// How many screens the guest sends.
pub fn count() -> usize {
    OFFERED.load(Ordering::Relaxed).max(1)
}

/// `hwnd` shows `screen` from now on (0: it has no window any more).
pub fn attach(screen: usize, hwnd: isize) {
    with(screen, |s| {
        s.hwnd = hwnd;
        if hwnd == 0 {
            s.picture = None;
        }
    });
}

/// The window showing `screen`, if any.
pub fn hwnd(screen: usize) -> Option<HWND> {
    let raw = with(screen, |s| s.hwnd);
    (raw != 0).then_some(HWND(raw as *mut _))
}

/// The screen `hwnd` shows, if it is one of the session's windows.
pub fn screen_of(hwnd: HWND) -> Option<usize> {
    let raw = hwnd.0 as isize;
    SCREENS
        .lock()
        .unwrap()
        .iter()
        .position(|s| s.hwnd != 0 && s.hwnd == raw)
}

/// The windows of the screens past the first, with their screen.
pub fn others() -> Vec<(usize, HWND)> {
    SCREENS
        .lock()
        .unwrap()
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, s)| s.hwnd != 0)
        .map(|(i, s)| (i, HWND(s.hwnd as *mut _)))
        .collect()
}

/// Hands a picture of `screen` to its window, which draws it at `message`; dropped when the
/// screen has no window.
pub fn deliver(screen: usize, picture: renderer::Frame, message: u32) {
    // One message for the pictures the window has not taken yet: the latest replaces them, and
    // a window slower than its pictures does not pile up messages, which its input waits behind.
    let hwnd = with(screen, |s| {
        if s.hwnd == 0 {
            return 0;
        }
        let waiting = s.picture.replace(picture).is_some();
        if waiting { 0 } else { s.hwnd }
    });
    if hwnd != 0 {
        // SAFETY: posting to a window handle is allowed from any thread; a stale handle only
        // makes the call fail.
        let _ = unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), message, WPARAM(0), LPARAM(0)) };
    }
}

/// The picture waiting for `screen`'s window, if any.
pub fn take_picture(screen: usize) -> Option<renderer::Frame> {
    with(screen, |s| s.picture.take())
}

/// The size of the last picture `screen` showed, (0, 0) before any.
pub fn fitted(screen: usize) -> (u32, u32) {
    with(screen, |s| s.fitted)
}

/// Records the size of `screen`'s picture; whether it changed.
pub fn fit(screen: usize, size: (u32, u32)) -> bool {
    with(screen, |s| std::mem::replace(&mut s.fitted, size) != size)
}

/// A monitor of the client: its handle and its place on the desktop, in pixels.
#[derive(Clone, Copy)]
pub struct Monitor {
    pub handle: HMONITOR,
    pub rect: RECT,
}

// SAFETY: a monitor handle is an identifier, valid from any thread.
unsafe impl Send for Monitor {}

/// The client's monitors: the primary first (it is at 0, 0), then the others from left to
/// right and top to bottom.
pub fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn each(handle: HMONITOR, _: HDC, _: *mut RECT, found: LPARAM) -> BOOL {
        // SAFETY: `found` is the Vec passed below, alive for the enumeration.
        let found = unsafe { &mut *(found.0 as *mut Vec<(bool, Monitor)>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: valid out-pointer.
        if unsafe { GetMonitorInfoW(handle, &mut info) }.as_bool() {
            // MONITORINFOF_PRIMARY
            let primary = info.dwFlags & 1 != 0;
            found.push((
                primary,
                Monitor {
                    handle,
                    rect: info.rcMonitor,
                },
            ));
        }
        true.into()
    }
    let mut found: Vec<(bool, Monitor)> = Vec::new();
    // SAFETY: the callback only touches `found`, which outlives the call.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(each),
            LPARAM(&mut found as *mut Vec<(bool, Monitor)> as isize),
        )
    };
    found.sort_by_key(|(primary, m)| (!primary, m.rect.left, m.rect.top));
    found.into_iter().map(|(_, m)| m).collect()
}

/// Where a `pw` x `ph` picture goes in a `cw` x `ch` client area, centred (x, y, width,
/// height): at its own size when it fits, else the largest rectangle with its aspect ratio.
///
/// Never magnified: a guest smaller than its window is the firmware or Windows starting,
/// before the agent gives it the window's size, and shows sharp with its pointer at its own
/// size, in black bands, in a window as in full screen.
pub fn letterbox(cw: i32, ch: i32, pw: i32, ph: i32) -> (i32, i32, i32, i32) {
    let (pw, ph) = (pw.max(1), ph.max(1));
    if pw <= cw && ph <= ch {
        return ((cw - pw) / 2, (ch - ph) / 2, pw, ph);
    }
    let (dw, dh) = if i64::from(cw) * i64::from(ph) <= i64::from(ch) * i64::from(pw) {
        (cw, (i64::from(cw) * i64::from(ph) / i64::from(pw)) as i32)
    } else {
        ((i64::from(ch) * i64::from(pw) / i64::from(ph)) as i32, ch)
    };
    ((cw - dw) / 2, (ch - dh) / 2, dw, dh)
}

/// `screen`'s window's client area on the desktop, and the size of its picture.
fn placed(screen: usize) -> Option<(RECT, (i32, i32))> {
    let hwnd = hwnd(screen)?;
    let (pw, ph) = fitted(screen);
    if pw == 0 || ph == 0 {
        return None;
    }
    let mut client = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: valid out-pointers, our own window.
    unsafe {
        GetClientRect(hwnd, &mut client).ok()?;
        ClientToScreen(hwnd, &mut origin).ok().ok()?;
    }
    Some((
        RECT {
            left: origin.x,
            top: origin.y,
            right: origin.x + client.right,
            bottom: origin.y + client.bottom,
        },
        (pw as i32, ph as i32),
    ))
}

/// The guest pixel of `screen` under the desktop point `at`, clamped to its picture: a pointer
/// over the black bands still moves the guest pointer along the edge.
fn guest_pixel(rect: RECT, (pw, ph): (i32, i32), at: POINT) -> Option<(u32, u32)> {
    let (ox, oy, dw, dh) = letterbox(rect.right - rect.left, rect.bottom - rect.top, pw, ph);
    if dw <= 0 || dh <= 0 {
        return None;
    }
    let (x, y) = (at.x - rect.left - ox, at.y - rect.top - oy);
    let gx = (i64::from(x) * i64::from(pw) / i64::from(dw)).clamp(0, i64::from(pw) - 1);
    let gy = (i64::from(y) * i64::from(ph) / i64::from(dh)).clamp(0, i64::from(ph) - 1);
    Some((gx as u32, gy as u32))
}

/// The screen and guest pixel under the desktop point `at`: the screen whose window is there,
/// else `from`'s (the window that got the message), clamped to its edge.
pub fn locate(at: POINT, from: usize) -> Option<(usize, (u32, u32))> {
    let count = SCREENS.lock().unwrap().len();
    for screen in 0..count {
        if let Some((rect, size)) = placed(screen)
            && at.x >= rect.left
            && at.x < rect.right
            && at.y >= rect.top
            && at.y < rect.bottom
        {
            return guest_pixel(rect, size, at).map(|p| (screen, p));
        }
    }
    let (rect, size) = placed(from)?;
    guest_pixel(rect, size, at).map(|p| (from, p))
}

/// The desktop point showing guest pixel `(x, y)` in a window at `rect` whose picture is
/// `pw` x `ph`: the inverse of [`guest_pixel`], the middle of the pixel when it is magnified.
fn desktop_point(rect: RECT, (pw, ph): (i32, i32), (x, y): (u32, u32)) -> Option<POINT> {
    let (ox, oy, dw, dh) = letterbox(rect.right - rect.left, rect.bottom - rect.top, pw, ph);
    if dw <= 0 || dh <= 0 || pw <= 0 || ph <= 0 {
        return None;
    }
    let (x, y) = (
        i64::from(x).min(i64::from(pw) - 1),
        i64::from(y).min(i64::from(ph) - 1),
    );
    let px = (2 * x + 1) * i64::from(dw) / (2 * i64::from(pw));
    let py = (2 * y + 1) * i64::from(dh) / (2 * i64::from(ph));
    Some(POINT {
        x: rect.left + ox + px as i32,
        y: rect.top + oy + py as i32,
    })
}

/// Where guest pixel `pixel` of `screen` is on the desktop, if that screen shows.
pub fn on_desktop(screen: usize, pixel: (u32, u32)) -> Option<POINT> {
    let (rect, size) = placed(screen)?;
    desktop_point(rect, size, pixel)
}

/// Screen pixels per guest pixel on `screen`'s window, for the cursor.
pub fn scale(screen: usize) -> f64 {
    placed(screen).map_or(1.0, |(rect, (pw, ph))| {
        let (_, _, dw, _) = letterbox(rect.right - rect.left, rect.bottom - rect.top, pw, ph);
        f64::from(dw) / f64::from(pw)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_point_maps_to_its_screens_pixel() {
        let rect = RECT {
            left: 1920,
            top: 0,
            right: 1920 + 2560,
            bottom: 1440,
        };
        assert_eq!(
            guest_pixel(rect, (2560, 1440), POINT { x: 1920, y: 0 }),
            Some((0, 0))
        );
        assert_eq!(
            guest_pixel(rect, (2560, 1440), POINT { x: 4479, y: 1439 }),
            Some((2559, 1439))
        );
        // Beyond the window, along its edge.
        assert_eq!(
            guest_pixel(rect, (2560, 1440), POINT { x: 5000, y: 700 }),
            Some((2559, 700))
        );
    }

    #[test]
    fn a_guest_pixel_maps_back_to_the_desktop() {
        // A 1280x720 picture in a larger window: at its own size, in the middle.
        let rect = RECT {
            left: 100,
            top: 50,
            right: 100 + 2560,
            bottom: 50 + 1600,
        };
        let size = (1280, 720);
        // Bands of (2560 - 1280) / 2 = 640 on the sides, (1600 - 720) / 2 = 440 above.
        assert_eq!(
            desktop_point(rect, size, (0, 0)),
            Some(POINT { x: 740, y: 490 })
        );
        // A 2560x1440 picture in a 1280x800 window: halved, letterboxed vertically.
        let small = RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 800,
        };
        // At its own size the way back is exact. Halved, a screen pixel covers two guest
        // pixels: back within one of them.
        for (rect, size, slack) in [(rect, size, 0), (small, (2560, 1440), 1)] {
            for pixel in [(0, 0), (640, 360), (size.0 as u32 - 1, size.1 as u32 - 1)] {
                let at = desktop_point(rect, size, pixel).unwrap();
                let (x, y) = guest_pixel(rect, size, at).unwrap();
                assert!(
                    x.abs_diff(pixel.0) <= slack && y.abs_diff(pixel.1) <= slack,
                    "{pixel:?} came back as {:?}",
                    (x, y)
                );
            }
        }
        // Past the picture: its last pixel.
        assert_eq!(
            desktop_point(rect, size, (5000, 5000)),
            desktop_point(rect, size, (1279, 719))
        );
    }

    #[test]
    fn a_picture_is_made_smaller_never_larger() {
        // A 1024x768 firmware screen in a 1920x1080 window: at its own size, centred.
        assert_eq!(letterbox(1920, 1080, 1024, 768), (448, 156, 1024, 768));
        // The window's own size: as it is.
        assert_eq!(letterbox(1264, 681, 1264, 681), (0, 0, 1264, 681));
        // Larger than the window: made smaller, its aspect ratio kept.
        assert_eq!(letterbox(1280, 720, 2560, 1440), (0, 0, 1280, 720));
        // One side larger: made smaller too.
        assert_eq!(letterbox(1264, 681, 1280, 800), (87, 0, 1089, 681));
    }
}
