// SPDX-License-Identifier: GPL-3.0-only

//! The guest pointer, shown as a real Windows cursor: the server sends its shape on the
//! `pointer` data channel (virtio-gpu keeps it out of the video), and the client makes an
//! HCURSOR of it. The system then draws it, in hardware, with no video latency.

use std::ffi::c_void;
use std::sync::Mutex;

use qdw_protocol::v1::{PointerShape, PointerUpdate, pointer_update};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HGDIOBJ,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyCursor, HCURSOR, ICONINFO, IDC_ARROW, LoadCursorW, SetCursor,
};

struct State {
    shape: Option<PointerShape>,
    /// Whether the guest shows its pointer on the screen the client's pointer is on.
    visible: bool,
    /// That screen: the one the client last sent the pointer to.
    screen: u32,
    /// What the guest last said of each screen, for the screen the client's pointer enters.
    seen: Vec<Option<bool>>,
    /// The cursor in use, made from `shape`.
    current: Option<isize>,
    /// The one before: still possibly on screen until the next WM_SETCURSOR, so it is only
    /// destroyed when replaced in turn.
    previous: Option<isize>,
    /// Where the guest last put its pointer, while it takes relative moves: the screen and
    /// the pixel of its hot spot.
    position: Option<(usize, (u32, u32))>,
    /// The last scale the cursor was made at: kept while the picture has no size to take one
    /// from (a window not shown yet, minimised, or between two sizes).
    scale: f64,
}

static STATE: Mutex<State> = Mutex::new(State {
    shape: None,
    visible: true,
    screen: 0,
    seen: Vec::new(),
    current: None,
    previous: None,
    position: None,
    scale: 1.0,
});

/// What a pointer update changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Nothing,
    /// A new shape: the window's thread makes it into a cursor with [`rebuild`].
    Shape,
    /// The pointer shows or hides: the window's thread applies it with [`apply`].
    Visibility,
    /// The guest moved its pointer (relative moves only): see [`position`].
    Position,
}

/// Records a pointer update from the server (any thread).
pub fn update(update: PointerUpdate) -> Change {
    let mut state = STATE.lock().unwrap();
    // The screen sizes the lists of screens: one the session cannot have is a server's error.
    if update.screen as usize >= crate::screens::MAX {
        log::warn!("pointer update for screen {}: ignored", update.screen);
        return Change::Nothing;
    }
    match update.update {
        Some(pointer_update::Update::Shape(shape)) => {
            state.shape = Some(shape);
            Change::Shape
        }
        // The guest hides its pointer on the screens it leaves: only the screen the client's
        // pointer is on matters, the client's cursor being over that screen's window alone.
        Some(pointer_update::Update::Visible(visible)) => {
            let screen = update.screen as usize;
            if state.seen.len() <= screen {
                state.seen.resize(screen + 1, None);
            }
            state.seen[screen] = Some(visible);
            let current = update.screen == state.screen;
            log::debug!(
                "guest pointer {} on screen {screen}{}",
                if visible { "shown" } else { "hidden" },
                if current { "" } else { " (not the client's)" }
            );
            if current && state.visible != visible {
                state.visible = visible;
                Change::Visibility
            } else {
                Change::Nothing
            }
        }
        Some(pointer_update::Update::Position(p)) => {
            state.position = Some((update.screen as usize, (p.x, p.y)));
            Change::Position
        }
        None => Change::Nothing,
    }
}

/// Where the guest last put its pointer, while it takes relative moves.
pub fn position() -> Option<(usize, (u32, u32))> {
    STATE.lock().unwrap().position
}

/// The guest takes the pointer by relative moves no more, or anew: its last position is
/// stale either way.
pub fn forget_position() {
    STATE.lock().unwrap().position = None;
}

/// The client's pointer is now over guest screen `screen`; whether it changed screen. A screen
/// just entered keeps the visibility of the one left until the guest says otherwise (it hid
/// its pointer there when it left), unless the guest already shows it there.
pub fn set_screen(screen: usize) -> bool {
    let mut state = STATE.lock().unwrap();
    if std::mem::replace(&mut state.screen, screen as u32) == screen as u32 {
        return false;
    }
    if state.seen.get(screen).copied().flatten() == Some(true) {
        state.visible = true;
    }
    true
}

/// The guest screen the client's pointer is over.
pub fn screen() -> usize {
    STATE.lock().unwrap().screen as usize
}

/// Makes the cursor from the latest shape, scaled like the picture (`scale` screen pixels per
/// guest pixel). On the window's thread.
pub fn rebuild(scale: f64) {
    let mut state = STATE.lock().unwrap();
    // No picture on screen gives no scale (0): the cursor keeps the one it had, rather than
    // shrinking to nothing until the window next changes size.
    let scale = if scale.is_finite() && scale > 0.0 {
        state.scale = scale;
        scale
    } else {
        state.scale
    };
    let Some(made) = state.shape.as_ref().and_then(|s| make(s, scale)) else {
        return;
    };
    if let Some(s) = state.shape.as_ref() {
        log::debug!("guest cursor {}x{} at scale {scale:.2}", s.width, s.height);
    }
    if let Some(old) = state.previous.take() {
        // SAFETY: a cursor we made, no longer in use (two replacements ago).
        let _ = unsafe { DestroyCursor(HCURSOR(old as *mut c_void)) };
    }
    state.previous = state.current.replace(made.0 as isize);
}

/// Sets the cursor over the video: the guest's; none while the guest hides it; the arrow until
/// the first shape arrives, and while the guest takes relative moves but the client does not
/// hold the pointer (the guest's is elsewhere). For WM_SETCURSOR, on the window's thread.
pub fn apply() {
    let state = STATE.lock().unwrap();
    let elsewhere = crate::grab::relative() && !crate::grab::held();
    // SAFETY: setting a cursor we keep alive, a system cursor, or none.
    unsafe {
        if elsewhere {
            if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                SetCursor(Some(arrow));
            }
        } else if !state.visible {
            SetCursor(None);
        } else if let Some(cursor) = state.current {
            SetCursor(Some(HCURSOR(cursor as *mut c_void)));
        } else if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
            SetCursor(Some(arrow));
        }
    }
}

/// The largest side of a guest cursor taken: virtio-gpu's are 64 pixels, Windows' at most 256.
const MAX_SIDE: u32 = 512;

/// The size of `shape`, if it is one a cursor can be made of: not empty, not beyond
/// [`MAX_SIDE`], and with all its pixels.
fn size(shape: &PointerShape) -> Option<(usize, usize)> {
    let (w, h) = (shape.width, shape.height);
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
        return None;
    }
    let (w, h) = (w as usize, h as usize);
    (shape.rgba.len() >= w * h * 4).then_some((w, h))
}

/// The AND mask of a BGRA picture `width` pixels wide, as CreateBitmap takes it: one bit per
/// pixel, the leftmost the highest, in rows of whole 16-bit words. The transparent pixels are
/// set: they keep the screen's.
fn mask(bgra: &[u8], width: usize) -> Vec<u8> {
    let stride = width.div_ceil(16) * 2;
    let mut mask = vec![0; stride * (bgra.len() / 4 / width)];
    for (i, pixel) in bgra.as_chunks::<4>().0.iter().enumerate() {
        if pixel[3] == 0 {
            let (x, y) = (i % width, i / width);
            mask[y * stride + x / 8] |= 0x80 >> (x % 8);
        }
    }
    mask
}

/// A cursor from an RGBA shape (straight alpha), scaled by nearest neighbour.
fn make(shape: &PointerShape, scale: f64) -> Option<HCURSOR> {
    let (w, h) = size(shape)?;
    let scale = scale.clamp(0.25, 8.0);
    let (sw, sh) = (
        ((w as f64 * scale).round() as usize).max(1),
        ((h as f64 * scale).round() as usize).max(1),
    );
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: sw as i32,
            biHeight: -(sh as i32), // top-down rows
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: the DIB section is sw * sh 32-bit pixels, written within bounds below; both
    // bitmaps are deleted once the cursor, which copies them, exists.
    unsafe {
        let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(color.0));
            return None;
        }
        let out = std::slice::from_raw_parts_mut(bits as *mut u8, sw * sh * 4);
        for y in 0..sh {
            let src_y = (y * h / sh).min(h - 1);
            for x in 0..sw {
                let src_x = (x * w / sw).min(w - 1);
                let s = (src_y * w + src_x) * 4;
                let d = (y * sw + x) * 4;
                // RGBA in, BGRA out (the DIB's byte order). A transparent pixel is black: where
                // Windows goes by the mask, it inverts the screen by any other colour.
                let [r, g, b, a] = [0, 1, 2, 3].map(|i| shape.rgba[s + i]);
                let pixel = if a == 0 { [0; 4] } else { [b, g, r, a] };
                out[d..d + 4].copy_from_slice(&pixel);
            }
        }
        // Windows takes transparency from the colour bitmap's alpha, unless that is 0 all over:
        // it then goes by the mask. Some guest drivers hide their pointer with such a shape.
        let mask = mask(out, sw);
        let mask = CreateBitmap(sw as i32, sh as i32, 1, 1, Some(mask.as_ptr().cast()));
        let icon = ICONINFO {
            fIcon: false.into(),
            xHotspot: ((f64::from(shape.hot_x) * scale).round() as u32).min(sw as u32 - 1),
            yHotspot: ((f64::from(shape.hot_y) * scale).round() as u32).min(sh as u32 - 1),
            hbmMask: mask,
            hbmColor: color,
        };
        let made = CreateIconIndirect(&icon);
        let _ = DeleteObject(HGDIOBJ(color.0));
        let _ = DeleteObject(HGDIOBJ(mask.0));
        made.ok().map(|i| HCURSOR(i.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_beyond_the_session_s_is_ignored() {
        let change = update(PointerUpdate {
            screen: u32::MAX,
            update: Some(pointer_update::Update::Visible(false)),
        });
        assert_eq!(change, Change::Nothing);
        assert!(STATE.lock().unwrap().seen.len() <= crate::screens::MAX);
        let change = update(PointerUpdate {
            screen: crate::screens::MAX as u32,
            update: Some(pointer_update::Update::Position(
                qdw_protocol::v1::PointerPosition { x: 1, y: 2 },
            )),
        });
        assert_eq!(change, Change::Nothing);
    }

    #[test]
    fn the_mask_keeps_the_screen_under_transparent_pixels() {
        // Rows of 9 pixels take a 16-bit word each. A transparent shape masks every pixel.
        let transparent = [0; 9 * 2 * 4];
        assert_eq!(mask(&transparent, 9), [0xff, 0x80, 0xff, 0x80]);
        let mut shape = transparent;
        shape[3] = 0xff; // (0, 0), opaque
        shape[(9 + 8) * 4 + 3] = 1; // (8, 1), barely visible
        assert_eq!(mask(&shape, 9), [0x7f, 0x80, 0xff, 0x00]);
        // A row of 17 pixels takes two words.
        assert_eq!(mask(&[0; 17 * 4], 17), [0xff, 0xff, 0x80, 0x00]);
    }

    /// The shape some guest drivers hide their pointer with: Windows draws nothing of it.
    #[test]
    fn a_transparent_shape_draws_nothing() {
        use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteDC, SelectObject};
        use windows::Win32::UI::WindowsAndMessaging::{DI_NORMAL, DrawIconEx, HICON};

        const SIDE: usize = 64;
        let shape = PointerShape {
            width: SIDE as u32,
            height: SIDE as u32,
            // Transparent white: the colour must not show either.
            rgba: [255, 255, 255, 0].repeat(SIDE * SIDE),
            ..Default::default()
        };
        let cursor = make(&shape, 1.0).expect("cursor");
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SIDE as i32,
                biHeight: -(SIDE as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        // SAFETY: the DIB section is SIDE * SIDE 32-bit pixels, read and written within them, and
        // freed after its last use.
        unsafe {
            let dc = CreateCompatibleDC(None);
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(dc, HGDIOBJ(bitmap.0));
            let screen = std::slice::from_raw_parts_mut(bits as *mut u32, SIDE * SIDE);
            screen.fill(0x0012_3456);
            DrawIconEx(dc, 0, 0, HICON(cursor.0), 0, 0, 0, None, DI_NORMAL).unwrap();
            assert!(screen.iter().all(|p| p & 0x00ff_ffff == 0x0012_3456));
            SelectObject(dc, old);
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let _ = DeleteDC(dc);
            let _ = DestroyCursor(cursor);
        }
    }

    #[test]
    fn a_shape_too_large_or_short_of_pixels_makes_no_cursor() {
        let shape = |width, height, len| PointerShape {
            width,
            height,
            rgba: vec![0; len],
            ..Default::default()
        };
        assert_eq!(size(&shape(32, 16, 32 * 16 * 4)), Some((32, 16)));
        assert_eq!(size(&shape(32, 16, 32 * 16 * 4 - 1)), None);
        assert_eq!(size(&shape(0, 16, 0)), None);
        assert_eq!(size(&shape(0x8000_0000, 0x8000_0000, 0)), None);
        assert_eq!(size(&shape(MAX_SIDE + 1, 1, 4 * 513)), None);
    }
}
