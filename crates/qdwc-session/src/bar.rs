// SPDX-License-Identifier: GPL-3.0-only

//! The connection bar, as in mstsc and Windows App: a small native window owned by the session
//! window, at the top centre of the screen, shown in full screen only. Left: pin and signal
//! bars (a click opens the connection quality dialog); centre: the host; right:
//! minimise, leave full screen, close. Unpinned, it hides itself and comes back when the pointer
//! touches the top of the screen.
//!
//! Drawn with GDI and the system icon font (Segoe Fluent Icons, or Segoe MDL2 Assets on
//! Windows 10), in the light or dark theme of the user's apps.

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use qdwc_core::quality::Sample;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUNDSMALL,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DT_CENTER, DT_END_ELLIPSIS,
    DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FW_NORMAL, FillRect,
    GetTextFaceW, HDC, HFONT, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DROPSHADOW, CreateWindowExW, DefWindowProcW, GetClientRect, GetCursorPos,
    GetForegroundWindow, HWND_TOP, IDC_ARROW, IsIconic, IsWindowVisible, LoadCursorW,
    MA_NOACTIVATE, PostMessageW, RegisterClassW, SW_HIDE, SW_MINIMIZE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SetWindowPos, ShowWindow, WM_CLOSE, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_POPUP,
};
use windows::core::{PCWSTR, w};

/// The pointer left the window (asked for with TrackMouseEvent); windows-rs files it under
/// the Controls feature, which nothing else here needs.
const WM_MOUSELEAVE: u32 = 0x02A3;

/// Bar size at 96 dpi.
const WIDTH: i32 = 620;
const HEIGHT: i32 = 36;
/// Button widths at 96 dpi: the left ones are square-ish, the right ones match the caption
/// buttons of Windows 11.
const LEFT_BUTTON: i32 = 44;
const RIGHT_BUTTON: i32 = 46;

/// Hide an unpinned bar this long after the pointer leaves it.
const HIDE_AFTER: Duration = Duration::from_millis(1500);
/// Show the bar this long when the session goes full screen, so the user sees it exists.
const INTRO: Duration = Duration::from_secs(4);

// Segoe Fluent Icons / Segoe MDL2 Assets code points.
const GLYPH_PIN: char = '\u{E718}';
const GLYPH_PINNED: char = '\u{E842}';
const GLYPH_SIGNAL_1: u32 = 0xE86C; // one bar; E86D to E86F: two to four
const GLYPH_DEVICES: char = '\u{E88E}';
const GLYPH_PRINTERS: char = '\u{E749}';
const GLYPH_SETTINGS: char = '\u{E713}';
const GLYPH_MINIMIZE: char = '\u{E921}';
const GLYPH_RESTORE: char = '\u{E923}';
const GLYPH_CLOSE: char = '\u{E8BB}';

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Pin,
    Signal,
    Devices,
    Printers,
    Settings,
    Minimize,
    Restore,
    Close,
}

// The left ones in this order, next to the signal.
const BUTTONS: [Button; 8] = [
    Button::Pin,
    Button::Signal,
    Button::Settings,
    Button::Printers,
    Button::Devices,
    Button::Minimize,
    Button::Restore,
    Button::Close,
];

struct State {
    hwnd: isize,
    owner: isize,
    host: String,
    pinned: bool,
    hover: Option<Button>,
    pressed: Option<Button>,
    tracking_leave: bool,
    quality: Sample,
    /// Last time the pointer was over the bar, or the bar was revealed.
    last_seen: Instant,
    /// Until when the bar stays shown regardless of the pointer.
    shown_until: Instant,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Asks the session window to leave full screen.
pub const WM_APP_LEAVE_FULLSCREEN: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 10;
/// Asks the session window to show the connection quality dialog.
pub const WM_APP_CONNECTION_INFO: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 11;
/// Asks the session window to show a devices menu, under the pointer: the USB devices', or
/// with 1 as its WPARAM the printers'.
pub const WM_APP_DEVICES: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 14;
/// Opens the settings (the window menu, or the bar's button).
pub const WM_APP_SETTINGS: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 15;

fn hwnd(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16)
}

struct Theme {
    background: COLORREF,
    text: COLORREF,
    dim: COLORREF,
    hover: COLORREF,
    pressed: COLORREF,
    close_hover: COLORREF,
}

/// The theme of the user's apps (Settings > Personalisation > Colours).
fn theme() -> Theme {
    let mut light = 1u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the value buffer is a u32 and `size` says so.
    let _ = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut light as *mut u32 as *mut c_void),
            Some(&mut size),
        )
    };
    if light == 0 {
        Theme {
            background: rgb(32, 32, 32),
            text: rgb(255, 255, 255),
            dim: rgb(96, 96, 96),
            hover: rgb(45, 45, 45),
            pressed: rgb(56, 56, 56),
            close_hover: rgb(196, 43, 28),
        }
    } else {
        Theme {
            background: rgb(243, 243, 243),
            text: rgb(26, 26, 26),
            dim: rgb(190, 190, 190),
            hover: rgb(229, 229, 229),
            pressed: rgb(218, 218, 218),
            close_hover: rgb(196, 43, 28),
        }
    }
}

/// Creates the bar, hidden, owned by the session window `owner`.
pub fn create(owner: HWND, host: &str) -> windows::core::Result<()> {
    // SAFETY: plain Win32 window creation; the class and procedure live for the process.
    let bar = unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            style: CS_DROPSHADOW,
            lpfnWndProc: Some(bar_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("qdwc-session-bar"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let bar = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("qdwc-session-bar"),
            w!("Connection bar"),
            WS_POPUP,
            0,
            0,
            WIDTH,
            HEIGHT,
            Some(owner),
            None,
            Some(instance.into()),
            None,
        )?;
        let corners: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUNDSMALL;
        // Windows 11 rounds the corners like its own flyouts; Windows 10 ignores the attribute.
        let _ = DwmSetWindowAttribute(
            bar,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corners as *const _ as *const c_void,
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        bar
    };
    let now = Instant::now();
    *STATE.lock().unwrap() = Some(State {
        hwnd: bar.0 as isize,
        owner: owner.0 as isize,
        host: host.to_string(),
        pinned: false,
        hover: None,
        pressed: None,
        tracking_leave: false,
        quality: Sample::default(),
        last_seen: now,
        shown_until: now,
    });
    Ok(())
}

fn scale(bar: HWND) -> f64 {
    // SAFETY: querying our own window.
    f64::from(unsafe { GetDpiForWindow(bar) }.max(96)) / 96.0
}

fn px(value: i32, scale: f64) -> i32 {
    (f64::from(value) * scale).round() as i32
}

/// Places the bar at the top centre of `monitor` and shows it.
fn reveal(state: &mut State, monitor: RECT, for_at_least: Duration) {
    let bar = hwnd(state.hwnd);
    let s = scale(bar);
    let (w, h) = (px(WIDTH, s), px(HEIGHT, s));
    let x = monitor.left + (monitor.right - monitor.left - w) / 2;
    // SAFETY: positioning and showing our own window.
    unsafe {
        let _ = SetWindowPos(
            bar,
            // Not topmost: owned by the session window, the bar stays above it, and only above
            // it, going behind other applications with it as mstsc's does.
            Some(HWND_TOP),
            x,
            monitor.top,
            w,
            h,
            SWP_NOACTIVATE,
        );
        let _ = ShowWindow(bar, SW_SHOWNOACTIVATE);
    }
    let now = Instant::now();
    state.last_seen = now;
    state.shown_until = state.shown_until.max(now + for_at_least);
    log::debug!("bar shown at {x},{} ({w}x{h})", monitor.top);
}

/// The session window went full screen on `monitor`: show the bar for a while.
pub fn enter_fullscreen(monitor: RECT) {
    if let Some(state) = STATE.lock().unwrap().as_mut() {
        reveal(state, monitor, INTRO);
    }
}

/// The session window left full screen: the title bar takes over.
pub fn leave_fullscreen() {
    if let Some(state) = STATE.lock().unwrap().as_ref() {
        // SAFETY: hiding our own window.
        let _ = unsafe { ShowWindow(hwnd(state.hwnd), SW_HIDE) };
    }
}

/// Called periodically in full screen: reveals the bar when the pointer touches the top edge of
/// `monitor`, hides an unpinned bar the pointer has left.
pub fn tick(monitor: RECT) {
    let mut guard = STATE.lock().unwrap();
    let Some(state) = guard.as_mut() else { return };
    let bar = hwnd(state.hwnd);
    let owner = hwnd(state.owner);
    // The bar belongs to the session on screen: none while the session window is minimised or
    // another application is in front.
    // SAFETY: plain window queries.
    let session_in_front = unsafe {
        let front = GetForegroundWindow();
        !IsIconic(owner).as_bool() && (front == owner || front == bar)
    };
    if !session_in_front {
        // SAFETY: a plain query.
        if unsafe { IsWindowVisible(bar) }.as_bool() {
            log::debug!("bar hidden: the session is not in front");
        }
        // SAFETY: hiding our own window.
        let _ = unsafe { ShowWindow(bar, SW_HIDE) };
        return;
    }
    let mut cursor = POINT::default();
    // SAFETY: valid out-pointer; querying our own window.
    let (visible, cursor_ok) = unsafe {
        (
            IsWindowVisible(bar).as_bool(),
            GetCursorPos(&mut cursor).is_ok(),
        )
    };
    if !cursor_ok {
        return;
    }
    let on_monitor = cursor.x >= monitor.left && cursor.x < monitor.right;
    let at_top = on_monitor && cursor.y <= monitor.top + 1;
    if !visible {
        if at_top || state.pinned {
            reveal(state, monitor, Duration::ZERO);
        }
        return;
    }
    let now = Instant::now();
    if state.hover.is_some() || at_top {
        state.last_seen = now;
    }
    if !state.pinned
        && state.pressed.is_none()
        && now >= state.shown_until
        && now.duration_since(state.last_seen) >= HIDE_AFTER
    {
        // SAFETY: hiding our own window.
        let _ = unsafe { ShowWindow(bar, SW_HIDE) };
    }
}

/// The VM's name, which the server gave: shown in place of the host.
pub fn set_name(name: &str) {
    let mut guard = STATE.lock().unwrap();
    let Some(state) = guard.as_mut() else { return };
    if state.host != name {
        state.host = name.to_string();
        // SAFETY: invalidating a window is allowed from any thread.
        let _ = unsafe { InvalidateRect(Some(hwnd(state.hwnd)), None, false) };
    }
}

/// New connection figures: redraw the signal.
/// Draws the bar again: its buttons follow the settings.
pub fn redraw() {
    let guard = STATE.lock().unwrap();
    if let Some(state) = guard.as_ref() {
        // SAFETY: invalidating a window is allowed from any thread.
        let _ = unsafe { InvalidateRect(Some(hwnd(state.hwnd)), None, false) };
    }
}

pub fn set_quality(sample: Sample) {
    let mut guard = STATE.lock().unwrap();
    let Some(state) = guard.as_mut() else { return };
    if state.quality != sample {
        state.quality = sample;
        // SAFETY: invalidating a window is allowed from any thread.
        let _ = unsafe { InvalidateRect(Some(hwnd(state.hwnd)), None, false) };
    }
}

/// Whether the bar shows `button`: the USB devices' and the printers' only while the settings
/// redirect them.
fn shown(button: Button) -> bool {
    let settings = crate::settings::current();
    match button {
        Button::Devices => settings.usb,
        Button::Printers => settings.printers,
        _ => true,
    }
}

/// Rectangle of each button in client coordinates; empty for a button not shown.
fn button_rect(button: Button, client: RECT, s: f64) -> RECT {
    let (l, r) = (px(LEFT_BUTTON, s), px(RIGHT_BUTTON, s));
    // The left ones side by side, those not shown left out.
    let left_of = |button: Button| {
        let before = BUTTONS
            .iter()
            .take_while(|&&b| b != button)
            .filter(|&&b| shown(b))
            .count() as i32;
        if shown(button) {
            (before * l, (before + 1) * l)
        } else {
            (before * l, before * l)
        }
    };
    let (left, right) = match button {
        Button::Pin | Button::Signal | Button::Devices | Button::Printers | Button::Settings => {
            left_of(button)
        }
        Button::Minimize => (client.right - 3 * r, client.right - 2 * r),
        Button::Restore => (client.right - 2 * r, client.right - r),
        Button::Close => (client.right - r, client.right),
    };
    RECT {
        left,
        top: 0,
        right,
        bottom: client.bottom,
    }
}

fn hit(bar: HWND, x: i32, y: i32) -> Option<Button> {
    let mut client = RECT::default();
    // SAFETY: valid out-pointer, our own window.
    let _ = unsafe { GetClientRect(bar, &mut client) };
    let s = scale(bar);
    BUTTONS.into_iter().find(|&b| {
        let r = button_rect(b, client, s);
        x >= r.left && x < r.right && y >= r.top && y < r.bottom
    })
}

fn font(face: PCWSTR, points: i32, dpi_scale: f64) -> HFONT {
    // Points to pixels at this DPI; negative: character height, not cell height.
    let height = -((f64::from(points) * 96.0 / 72.0) * dpi_scale).round() as i32;
    // SAFETY: plain font creation; the caller deletes it.
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            face,
        )
    }
}

/// The icon font: Segoe Fluent Icons (Windows 11) or Segoe MDL2 Assets (Windows 10), which
/// share their code points.
fn icon_font(dc: HDC, points: i32, dpi_scale: f64) -> HFONT {
    let fluent = font(w!("Segoe Fluent Icons"), points, dpi_scale);
    let mut face = [0u16; 64];
    // SAFETY: `dc` is a valid memory DC; the old font is restored before returning.
    let actual = unsafe {
        let old = SelectObject(dc, fluent.into());
        let n = GetTextFaceW(dc, Some(&mut face));
        SelectObject(dc, old);
        String::from_utf16_lossy(&face[..n.max(1) as usize - 1])
    };
    if actual == "Segoe Fluent Icons" {
        fluent
    } else {
        // SAFETY: the font is ours and not selected anywhere.
        let _ = unsafe { DeleteObject(fluent.into()) };
        font(w!("Segoe MDL2 Assets"), points, dpi_scale)
    }
}

fn draw_text(dc: HDC, text: &str, rect: RECT, color: COLORREF) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut r = rect;
    // SAFETY: `dc` is valid; the text buffer and rectangle outlive the call.
    unsafe {
        SetTextColor(dc, color);
        DrawTextW(
            dc,
            &mut wide,
            &mut r,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }
}

fn fill(dc: HDC, rect: RECT, color: COLORREF) {
    // SAFETY: `dc` is valid; the brush is deleted right after use.
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

fn paint(bar: HWND) {
    let guard = STATE.lock().unwrap();
    let Some(state) = guard.as_ref() else { return };
    let theme = theme();
    let s = scale(bar);
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: BeginPaint/EndPaint pair on the bar's thread; every GDI object created here is
    // deselected and deleted before EndPaint. Drawing goes through a memory DC to avoid flicker.
    unsafe {
        let hdc = BeginPaint(bar, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(bar, &mut client);
        let dc = CreateCompatibleDC(Some(hdc));
        let bitmap = CreateCompatibleBitmap(hdc, client.right, client.bottom);
        let old_bitmap = SelectObject(dc, bitmap.into());
        SetBkMode(dc, TRANSPARENT);

        fill(dc, client, theme.background);
        for button in BUTTONS.into_iter().filter(|&b| shown(b)) {
            let r = button_rect(button, client, s);
            let pressed = state.pressed == Some(button) && state.hover == Some(button);
            if button == Button::Close && state.hover == Some(button) {
                fill(dc, r, theme.close_hover);
            } else if pressed {
                fill(dc, r, theme.pressed);
            } else if state.hover == Some(button) {
                fill(dc, r, theme.hover);
            }
        }

        let icons = icon_font(dc, 10, s);
        // The signal bars read better larger than the caption glyphs, as in mstsc.
        let signal_font = icon_font(dc, 14, s);
        let old_font = SelectObject(dc, icons.into());
        let glyph = |c: char| c.to_string();
        let color_for = |b: Button| {
            if b == Button::Close && state.hover == Some(b) {
                rgb(255, 255, 255)
            } else {
                theme.text
            }
        };
        draw_text(
            dc,
            &glyph(if state.pinned {
                GLYPH_PINNED
            } else {
                GLYPH_PIN
            }),
            button_rect(Button::Pin, client, s),
            color_for(Button::Pin),
        );
        // Signal: the four bars dimmed, then the lit ones over them.
        let signal = button_rect(Button::Signal, client, s);
        SelectObject(dc, signal_font.into());
        draw_text(
            dc,
            &glyph(char::from_u32(GLYPH_SIGNAL_1 + 3).unwrap_or(' ')),
            signal,
            theme.dim,
        );
        if state.quality.bars > 0 {
            let lit = GLYPH_SIGNAL_1 + u32::from(state.quality.bars.min(4)) - 1;
            draw_text(
                dc,
                &glyph(char::from_u32(lit).unwrap_or(' ')),
                signal,
                theme.text,
            );
        }
        SelectObject(dc, icons.into());
        for (button, g) in [
            (Button::Devices, GLYPH_DEVICES),
            (Button::Printers, GLYPH_PRINTERS),
            (Button::Settings, GLYPH_SETTINGS),
            (Button::Minimize, GLYPH_MINIMIZE),
            (Button::Restore, GLYPH_RESTORE),
            (Button::Close, GLYPH_CLOSE),
        ]
        .into_iter()
        .filter(|&(b, _)| shown(b))
        {
            draw_text(
                dc,
                &glyph(g),
                button_rect(button, client, s),
                color_for(button),
            );
        }

        let text_font = font(w!("Segoe UI Variable Text"), 9, s);
        SelectObject(dc, text_font.into());
        let label = state.host.clone();
        let middle = RECT {
            left: button_rect(Button::Devices, client, s)
                .right
                .max(button_rect(Button::Printers, client, s).right)
                .max(button_rect(Button::Settings, client, s).right),
            top: 0,
            right: button_rect(Button::Minimize, client, s).left,
            bottom: client.bottom,
        };
        draw_text(dc, &label, middle, theme.text);

        SelectObject(dc, old_font);
        let _ = DeleteObject(icons.into());
        let _ = DeleteObject(signal_font.into());
        let _ = DeleteObject(text_font.into());
        let _ = BitBlt(
            hdc,
            0,
            0,
            client.right,
            client.bottom,
            Some(dc),
            0,
            0,
            SRCCOPY,
        );
        SelectObject(dc, old_bitmap);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        let _ = EndPaint(bar, &ps);
    }
}

fn action(state: &mut State, button: Button) {
    let owner = hwnd(state.owner);
    // SAFETY: posting to / minimising the session window, which outlives the bar.
    unsafe {
        match button {
            Button::Pin => state.pinned = !state.pinned,
            Button::Signal => {
                let _ = PostMessageW(Some(owner), WM_APP_CONNECTION_INFO, WPARAM(0), LPARAM(0));
            }
            Button::Devices => {
                let _ = PostMessageW(Some(owner), WM_APP_DEVICES, WPARAM(0), LPARAM(0));
            }
            Button::Printers => {
                let _ = PostMessageW(Some(owner), WM_APP_DEVICES, WPARAM(1), LPARAM(0));
            }
            Button::Settings => {
                let _ = PostMessageW(Some(owner), WM_APP_SETTINGS, WPARAM(0), LPARAM(0));
            }
            Button::Minimize => {
                let _ = ShowWindow(owner, SW_MINIMIZE);
            }
            Button::Restore => {
                let _ = PostMessageW(Some(owner), WM_APP_LEAVE_FULLSCREEN, WPARAM(0), LPARAM(0));
            }
            Button::Close => {
                let _ = PostMessageW(Some(owner), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn mouse_position(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xffff) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
    (x, y)
}

extern "system" fn bar_proc(bar: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let redraw = || {
        // SAFETY: invalidating our own window.
        let _ = unsafe { InvalidateRect(Some(bar), None, false) };
    };
    match message {
        WM_PAINT => {
            paint(bar);
            LRESULT(0)
        }
        // Clicks on the bar must not take the keyboard away from the session.
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let (x, y) = mouse_position(lparam);
            let over = hit(bar, x, y);
            let mut guard = STATE.lock().unwrap();
            if let Some(state) = guard.as_mut() {
                state.last_seen = Instant::now();
                if !state.tracking_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: bar,
                        dwHoverTime: 0,
                    };
                    // SAFETY: valid structure for our own window.
                    state.tracking_leave = unsafe { TrackMouseEvent(&mut tme) }.is_ok();
                }
                if state.hover != over {
                    state.hover = over;
                    drop(guard);
                    redraw();
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if let Some(state) = STATE.lock().unwrap().as_mut() {
                state.tracking_leave = false;
                state.hover = None;
                state.last_seen = Instant::now();
            }
            redraw();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = mouse_position(lparam);
            if let Some(state) = STATE.lock().unwrap().as_mut() {
                state.pressed = hit(bar, x, y);
            }
            // SAFETY: capturing the mouse for our own window until the button is released.
            unsafe { SetCapture(bar) };
            redraw();
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // SAFETY: releasing our own capture.
            let _ = unsafe { ReleaseCapture() };
            let (x, y) = mouse_position(lparam);
            let released_on = hit(bar, x, y);
            // `take` clears the pressed button whether or not the click lands.
            if let Some(state) = STATE.lock().unwrap().as_mut()
                && let Some(button) = state.pressed.take()
                && released_on == Some(button)
            {
                action(state, button);
            }
            redraw();
            LRESULT(0)
        }
        // SAFETY: default handling of every other message.
        _ => unsafe { DefWindowProcW(bar, message, wparam, lparam) },
    }
}

/// The host part of a WebSocket URL, for the bar.
pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or(bracketed)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    host.to_string()
}

#[cfg(test)]
mod tests {
    use super::host_of;

    #[test]
    fn hosts() {
        assert_eq!(host_of("ws://host.example:8090/ws"), "host.example");
        assert_eq!(host_of("wss://example.org/ws"), "example.org");
        assert_eq!(host_of("ws://[2a01:e0a::1]:8090/ws"), "2a01:e0a::1");
    }
}
