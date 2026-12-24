// SPDX-License-Identifier: GPL-3.0-only

//! The session window's size, place and full screen, kept from one session to the next for
//! each server, as mstsc keeps them in its connection: the guest takes the window's size, so
//! it comes back as it was. A size kept on a screen since gone, or larger than the screen, is
//! brought back within it.

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromRect,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowPlacement, SW_HIDE, SetWindowPlacement, WINDOWPLACEMENT,
};
use windows::core::{HSTRING, PCWSTR, w};

const KEY: PCWSTR = w!("Software\\Ameleo\\qdwc\\Windows");

/// A window as kept: its place and size when not full screen, in workspace coordinates (those
/// of WINDOWPLACEMENT), and whether it was full screen.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Kept {
    rect: RECT,
    fullscreen: bool,
}

impl Kept {
    fn text(&self) -> String {
        let r = self.rect;
        format!(
            "{},{},{},{},{}",
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            u8::from(self.fullscreen)
        )
    }

    fn parse(text: &str) -> Option<Self> {
        let v: Vec<i32> = text
            .split(',')
            .map(|n| n.trim().parse().ok())
            .collect::<Option<_>>()?;
        let [x, y, w, h, fullscreen] = v[..] else {
            return None;
        };
        (w > 0 && h > 0).then_some(Self {
            rect: RECT {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            },
            fullscreen: fullscreen != 0,
        })
    }
}

/// `rect` brought within `work` (a screen's work area): no larger, and inside it.
fn within(rect: RECT, work: RECT) -> RECT {
    let w = (rect.right - rect.left).min(work.right - work.left);
    let h = (rect.bottom - rect.top).min(work.bottom - work.top);
    let x = rect.left.clamp(work.left, work.right - w);
    let y = rect.top.clamp(work.top, work.bottom - h);
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

/// A screen: its work area and its whole area, in screen coordinates.
#[derive(Debug, Clone, Copy)]
struct Screen {
    work: RECT,
    whole: RECT,
}

impl Screen {
    /// How far its workspace coordinates are from screen coordinates: its task bar's size,
    /// when on its top or left.
    fn workspace_offset(&self) -> (i32, i32) {
        (
            self.work.left - self.whole.left,
            self.work.top - self.whole.top,
        )
    }
}

fn moved(rect: RECT, (dx, dy): (i32, i32)) -> RECT {
    RECT {
        left: rect.left + dx,
        top: rect.top + dy,
        right: rect.right + dx,
        bottom: rect.bottom + dy,
    }
}

/// The kept `rect` (workspace coordinates) brought within `screen`, in workspace coordinates
/// too: compared with the work area in screen coordinates, a window under a task bar on top
/// would be brought down by its height at each session.
fn placed(rect: RECT, screen: Screen) -> RECT {
    let (dx, dy) = screen.workspace_offset();
    moved(within(moved(rect, (dx, dy)), screen.work), (-dx, -dy))
}

/// The screen `rect` is on, or the main screen when it is on none.
fn work_area(rect: &RECT) -> Option<Screen> {
    // SAFETY: plain queries with valid pointers.
    unsafe {
        let mut monitor = MonitorFromRect(rect, MONITOR_DEFAULTTONULL);
        if monitor.is_invalid() {
            monitor = MonitorFromRect(rect, MONITOR_DEFAULTTOPRIMARY);
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info)
            .as_bool()
            .then_some(Screen {
                work: info.rcWork,
                whole: info.rcMonitor,
            })
    }
}

/// Puts the window of `server` back as it was kept, within the screen, leaving it hidden;
/// whether it was full screen, for the caller to enter it again. A server never seen puts it
/// in the middle of the main screen, as mstsc: the dialogs centred over it are, too.
pub fn restore(hwnd: HWND, server: &str) -> bool {
    let kept = read(server);
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: our own window, a valid placement.
    if unsafe { GetWindowPlacement(hwnd, &mut placement) }.is_err() {
        return kept.is_some_and(|k| k.fullscreen);
    }
    let rect = match &kept {
        // Workspace coordinates are off screen coordinates by a task bar at most: near enough
        // to pick the screen.
        Some(kept) => match work_area(&kept.rect) {
            Some(screen) => placed(kept.rect, screen),
            None => return kept.fullscreen,
        },
        None => {
            let Some(screen) = main_work_area() else {
                return false;
            };
            let (dx, dy) = screen.workspace_offset();
            moved(centred(placement.rcNormalPosition, screen.work), (-dx, -dy))
        }
    };
    // Placed, still hidden: it shows once connected.
    placement.showCmd = SW_HIDE.0 as u32;
    placement.rcNormalPosition = rect;
    // SAFETY: our own window, a valid placement.
    let _ = unsafe { SetWindowPlacement(hwnd, &placement) };
    kept.is_some_and(|k| k.fullscreen)
}

/// The work area of the main screen.
fn main_work_area() -> Option<Screen> {
    work_area(&RECT::default())
}

/// `rect`'s size, in the middle of `work`, within it.
fn centred(rect: RECT, work: RECT) -> RECT {
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    let left = work.left + (work.right - work.left - w) / 2;
    let top = work.top + (work.bottom - work.top - h) / 2;
    within(
        RECT {
            left,
            top,
            right: left + w,
            bottom: top + h,
        },
        work,
    )
}

/// Keeps the window of `server` as it is: `normal` is its place and size out of full screen
/// (the placement saved when it entered full screen, if it is).
pub fn save(hwnd: HWND, server: &str, normal: Option<WINDOWPLACEMENT>) {
    let fullscreen = normal.is_some();
    let placement = match normal {
        Some(p) => p,
        None => {
            let mut p = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            // SAFETY: our own window, a valid placement.
            if unsafe { GetWindowPlacement(hwnd, &mut p) }.is_err() {
                return;
            }
            p
        }
    };
    write(
        server,
        &Kept {
            rect: placement.rcNormalPosition,
            fullscreen,
        },
    );
}

fn read(server: &str) -> Option<Kept> {
    let mut buffer = [0u16; 64];
    let mut size = (buffer.len() * 2) as u32;
    // SAFETY: the buffer is `size` bytes long.
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            KEY,
            &HSTRING::from(server),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if read.is_err() {
        return None;
    }
    Kept::parse(&String::from_utf16_lossy(
        &buffer[..(size as usize / 2).saturating_sub(1)],
    ))
}

fn write(server: &str, kept: &Kept) {
    let mut key = HKEY::default();
    // SAFETY: a key under HKCU we own; closed before returning.
    unsafe {
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            KEY,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            None,
            &mut key,
            None,
        )
        .is_err()
        {
            return;
        }
        let text: Vec<u16> = kept.text().encode_utf16().chain(Some(0)).collect();
        let bytes = std::slice::from_raw_parts(text.as_ptr().cast::<u8>(), text.len() * 2);
        let _ = RegSetValueExW(key, &HSTRING::from(server), None, REG_SZ, Some(bytes));
        let _ = RegCloseKey(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_window_goes_in_the_middle() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 3440,
            bottom: 1400,
        };
        let rect = RECT {
            left: 104,
            top: 104,
            right: 1384,
            bottom: 824,
        };
        let c = centred(rect, work);
        assert_eq!((c.left, c.top, c.right, c.bottom), (1080, 340, 2360, 1060));
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        }
    }

    #[test]
    fn a_window_under_a_task_bar_on_top_stays_put() {
        // A 48-pixel task bar on top: workspace (0, 0) is the screen's (0, 48).
        let screen = Screen {
            work: rect(0, 48, 1920, 1032),
            whole: rect(0, 0, 1920, 1080),
        };
        let kept = rect(0, 0, 1280, 720);
        let p = placed(kept, screen);
        assert_eq!((p.left, p.top, p.right, p.bottom), (0, 0, 1280, 720));
        assert_eq!(placed(p, screen).top, 0);
        // Too tall: brought within the work area, its top under the bar.
        let p = placed(rect(0, 0, 1280, 1080), screen);
        assert_eq!((p.top, p.bottom), (0, 1032));
        // A task bar on the left of a screen on the right.
        let screen = Screen {
            work: rect(1980, 0, 1860, 1080),
            whole: rect(1920, 0, 1920, 1080),
        };
        let p = placed(rect(1920, 10, 800, 600), screen);
        assert_eq!((p.left, p.top), (1920, 10));
    }

    #[test]
    fn a_kept_window_reads_back() {
        let kept = Kept {
            rect: rect(-1700, 40, 1600, 900),
            fullscreen: true,
        };
        assert_eq!(Kept::parse(&kept.text()), Some(kept));
        assert_eq!(Kept::parse("1,2,0,4,0"), None);
        assert_eq!(Kept::parse("nonsense"), None);
    }

    #[test]
    fn a_window_stays_within_its_screen() {
        let work = rect(0, 0, 1920, 1040);
        // Fits: unchanged.
        assert_eq!(
            within(rect(100, 50, 1280, 720), work),
            rect(100, 50, 1280, 720)
        );
        // Larger than the screen: the screen's size, at its corner.
        assert_eq!(
            within(rect(-50, -20, 3440, 1400), work),
            rect(0, 0, 1920, 1040)
        );
        // Partly off the screen: moved back in.
        assert_eq!(
            within(rect(1500, 900, 800, 600), work),
            rect(1120, 440, 800, 600)
        );
    }
}
