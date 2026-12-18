// SPDX-License-Identifier: GPL-3.0-only

//! Where the dialogs go, as mstsc's: over the session window once it shows (they belong to
//! it, modal to it), in the middle of its screen before (the login, the connecting window,
//! the certificate question).

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, S_OK, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::UI::Controls::{TASKDIALOG_NOTIFICATIONS, TDN_CREATED};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GW_OWNER, GetWindow, GetWindowRect, HWND_TOP, IsIconic,
    IsWindowVisible, SWP_NOSIZE, SetWindowPos, WINDOW_EX_STYLE, WS_POPUP,
};
use windows::core::{HRESULT, w};

/// The work area of the screen `of` is on, the main screen's without it.
fn work_area(of: Option<HWND>) -> RECT {
    // SAFETY: plain queries with valid pointers.
    unsafe {
        let monitor = match of.filter(|w| !w.is_invalid()) {
            Some(window) => MonitorFromWindow(window, MONITOR_DEFAULTTOPRIMARY),
            None => MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
        };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(monitor, &mut info);
        info.rcWork
    }
}

/// Whether the session window `of` is there to see: shown, not minimised.
pub fn shown(of: HWND) -> bool {
    // SAFETY: plain queries; a stale handle answers false.
    !of.is_invalid() && unsafe { IsWindowVisible(of).as_bool() && !IsIconic(of).as_bool() }
}

/// Puts `window` in the middle of the session window `of` when it shows, in the middle of
/// its screen otherwise (the main screen's without it).
pub fn place(window: HWND, of: Option<HWND>) {
    let mut work = work_area(of);
    if let Some(of) = of.filter(|&o| shown(o)) {
        // SAFETY: a plain query of a top-level window.
        let _ = unsafe { GetWindowRect(of, &mut work) };
    }
    let mut ours = RECT::default();
    // SAFETY: plain queries and moves of top-level windows of this process.
    unsafe {
        if GetWindowRect(window, &mut ours).is_ok() {
            let (w, h) = (ours.right - ours.left, ours.bottom - ours.top);
            let x = work.left + (work.right - work.left - w) / 2;
            let y = work.top + (work.bottom - work.top - h) / 2;
            let _ = SetWindowPos(window, Some(HWND_TOP), x, y, 0, 0, SWP_NOSIZE);
        }
    }
}

/// A task dialog's callback that puts it in the middle of the screen of the window in its
/// callback data (an `HWND` as `isize`), or of its owner when none: the main screen's without
/// either.
pub unsafe extern "system" fn task_dialog(
    window: HWND,
    notification: u32,
    _wparam: WPARAM,
    _lparam: LPARAM,
    data: isize,
) -> HRESULT {
    let notification = TASKDIALOG_NOTIFICATIONS(notification as i32);
    if notification == TDN_CREATED {
        let of = if data != 0 {
            Some(HWND(data as *mut _))
        } else {
            // SAFETY: the dialog's own owner, if any.
            unsafe { GetWindow(window, GW_OWNER) }.ok()
        };
        place(window, of);
    }
    S_OK
}

/// [`place`] over the owner of `window`, a task dialog at `TDN_CREATED`.
pub fn over_owner(window: HWND) {
    // SAFETY: the dialog's own owner, if any.
    place(window, unsafe { GetWindow(window, GW_OWNER) }.ok());
}

/// An invisible window over the whole screen `of` is on: the parent of a dialog that centres
/// itself over its parent and cannot be moved (Windows' credentials window), so that it lands
/// in the middle of the screen.
pub struct Anchor(HWND);

impl Anchor {
    pub fn new(of: HWND) -> Option<Self> {
        let work = work_area(Some(of));
        // SAFETY: a plain popup of the system's STATIC class, never shown, destroyed on drop.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                None,
                WS_POPUP,
                work.left,
                work.top,
                work.right - work.left,
                work.bottom - work.top,
                Some(of),
                None,
                None,
                None,
            )
        }
        .ok()
        .map(Self)
    }

    pub fn window(&self) -> HWND {
        self.0
    }
}

impl Drop for Anchor {
    fn drop(&mut self) {
        // SAFETY: the window this anchor created, on the thread that created it.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}
