// SPDX-License-Identifier: GPL-3.0-only

//! The connection quality dialog, opened from the signal of the connection bar or the window
//! menu: a native task dialog, as in mstsc, with the quality in one sentence and the details
//! (network, video, decoding, security) behind "Show details". Ctrl+C copies it all, as in
//! mstsc: unlike a message box, a task dialog does not do it by itself.

use qdwc_core::locale::decimal;
use qdwc_core::t;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use qdwc_core::diagnostics::{Diagnostics, Path, ScreenVideo};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, S_FALSE, S_OK, WPARAM};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOG_NOTIFICATIONS, TASKDIALOGCONFIG, TD_INFORMATION_ICON,
    TD_WARNING_ICON, TDCBF_OK_BUTTON, TDE_CONTENT, TDE_EXPANDED_INFORMATION,
    TDF_ALLOW_DIALOG_CANCELLATION, TDF_CALLBACK_TIMER, TDF_EXPAND_FOOTER_AREA,
    TDM_UPDATE_ELEMENT_TEXT, TDN_BUTTON_CLICKED, TDN_CREATED, TDN_DESTROYED, TDN_TIMER,
    TaskDialogIndirect,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, HC_ACTION, HHOOK, SendMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
    WH_KEYBOARD,
};
use windows::core::{HRESULT, HSTRING, PCWSTR, w};

const COPY_BUTTON: i32 = 100;
const DISCONNECT_BUTTON: i32 = 101;

/// The latest diagnostics, refreshed every second by the session.
static LATEST: Mutex<Option<Diagnostics>> = Mutex::new(None);

pub fn store(diagnostics: Diagnostics) {
    *LATEST.lock().unwrap() = Some(diagnostics);
}

/// The sound in two lines: what libwebrtc's buffer holds and what it had to make up for, then
/// how it kept time (stretching or squeezing the sound) and how the client's queue before the
/// sound card fared.
fn audio_text(d: &Diagnostics) -> String {
    let Some(a) = &d.audio else {
        return t!("quality.no_sound").into();
    };
    let percent = decimal(format!("{:.1}", a.concealed_percent));
    let sound = t!(
        "quality.sound",
        buffer = format!("{:.0}", a.buffer_ms),
        percent,
        times = a.concealment_events
    );
    let timing = t!(
        "quality.sound_timing",
        slowed = format!("{:.0}", a.slowed_ms),
        sped = format!("{:.0}", a.sped_up_ms),
        underruns = a.underruns,
        catch_ups = a.catch_ups,
        dropped = a.dropped_ms
    );
    format!("{sound}\n{timing}")
}

/// The DTLS and SRTP ciphers the connection agreed on, "-" before they are known.
fn ciphers_text(d: &Diagnostics) -> String {
    if d.dtls_cipher.is_empty() && d.srtp_cipher.is_empty() {
        return "-".into();
    }
    let or_dash = |s: &str| {
        if s.is_empty() {
            "-".to_string()
        } else {
            s.to_string()
        }
    };
    t!(
        "quality.ciphers",
        dtls = or_dash(&d.dtls_cipher),
        srtp = or_dash(&d.srtp_cipher)
    )
}

/// One line per guest screen: its size, frame rate, pictures lost and pauses, then its
/// estimated latency. With one screen, the first one's figures; with several, each one's (a screen the
/// window does not show still comes, at its own rate).
fn screens_text(d: &Diagnostics) -> String {
    // Pauses are told as such: libwebrtc counts one at each long gap between frames, which a
    // desktop at rest makes too, the server sending a frame only when the screen changes.
    let line =
        |label: String, w: u32, h: u32, fps: f64, kbps: Option<f64>, dropped: u32, pauses: u32| {
            let kbps = kbps.map_or("?".into(), rate);
            t!(
                "quality.screen_line",
                label,
                width = w,
                height = h,
                fps = format!("{fps:.0}"),
                rate = kbps,
                dropped,
                pauses
            )
        };
    if d.screens.len() < 2 {
        let mut text = line(
            t!("quality.picture").into(),
            d.width,
            d.height,
            d.fps,
            Some(d.sample.kbps),
            d.frames_dropped,
            d.freezes,
        );
        if let Some(latency) = latency_text(d, d.screens.first(), true) {
            text.push('\n');
            text.push_str(&t!("quality.latency", latency));
        }
        return text;
    }
    d.screens
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mut text = line(
                t!("quality.screen", number = v.screen.unwrap_or(i) + 1),
                v.width,
                v.height,
                v.fps,
                v.kbps,
                v.frames_dropped,
                v.freezes,
            );
            if let Some(latency) = latency_text(d, Some(v), i == 0) {
                text.push_str("\n    ");
                text.push_str(&t!("quality.screen_latency", latency));
            }
            text
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A screen's latency from the guest drawing a frame to the client having it to decode, as the
/// sum of what is measured: the server (its encoding, as it says), the network (half the round
/// trip) and the jitter buffer (`first`: the first screen's, over the last interval). A part
/// not measured shows as "?", the total then being a lower bound. `None` when nothing is
/// measured. Decoding (in the debug log) and the display are not counted.
fn latency_text(d: &Diagnostics, v: Option<&ScreenVideo>, first: bool) -> Option<String> {
    let ms = |t: std::time::Duration| t.as_secs_f64() * 1000.0;
    let server = v.and_then(|v| v.encode);
    let network = d.sample.rtt_ms.map(|r| r / 2.0);
    let buffer = if first {
        d.video_buffer_ms
    } else {
        v.and_then(|v| v.buffer_ms)
    };
    let parts = [
        (t!("quality.server"), server.map(|(mean, _)| ms(mean))),
        (t!("quality.network"), network),
        (t!("quality.buffer"), buffer),
    ];
    if parts.iter().all(|(_, p)| p.is_none()) {
        return None;
    }
    let total: f64 = parts.iter().filter_map(|(_, p)| *p).sum();
    let at_least = if parts.iter().any(|(_, p)| p.is_none()) {
        t!("quality.at_least")
    } else {
        ""
    };
    let detail = parts
        .iter()
        .map(|(name, p)| match p {
            Some(p) => format!("{name} {p:.0}"),
            None => format!("{name} ?"),
        })
        .collect::<Vec<_>>()
        .join(" + ");
    let worst = server.map_or(String::new(), |(_, max)| {
        t!("quality.worst_frame", ms = format!("{:.0}", ms(max)))
    });
    Some(format!("{at_least}{total:.0} ms ({detail} ms{worst})"))
}

/// The one-sentence verdict, as mstsc words it.
fn verdict(d: &Diagnostics) -> String {
    if d.sample.bars == 0 {
        return t!("quality.no_picture").into();
    }
    let quality = match d.sample.bars {
        4 => t!("quality.excellent"),
        3 => t!("quality.good"),
        2 => t!("quality.fair"),
        _ => t!("quality.poor"),
    };
    let udp = d.protocol.eq_ignore_ascii_case("udp");
    let path = match (d.path, udp) {
        (Path::Relayed, _) => t!("quality.over_relay"),
        (_, false) => t!("quality.over_tcp"),
        (Path::Local, true) => t!("quality.over_udp_local"),
        _ => t!("quality.over_udp_internet"),
    };
    t!("quality.verdict", quality, path)
}

fn path_text(d: &Diagnostics) -> String {
    let protocol = if d.protocol.is_empty() {
        "-".to_string()
    } else {
        d.protocol.to_uppercase()
    };
    let path = match d.path {
        Path::Unknown => t!("quality.path_unknown"),
        Path::Local => t!("quality.path_local"),
        Path::Direct => t!("quality.path_direct"),
        Path::Relayed => t!("quality.path_relayed"),
    };
    format!("{protocol} ({path})")
}

/// Codec and profile in words: "VP9, profile 1 (4:4:4)".
fn codec_text(d: &Diagnostics) -> String {
    let name = d.codec.strip_prefix("video/").unwrap_or(&d.codec);
    if name.is_empty() {
        return "-".into();
    }
    let param = |key: &str| {
        d.codec_parameters
            .split(';')
            .filter_map(|kv| kv.trim().split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.to_string())
    };
    let profile = match name.to_ascii_uppercase().as_str() {
        "VP9" => match param("profile-id").as_deref().unwrap_or("0") {
            "0" => t!("quality.vp9_profile_0"),
            "1" => t!("quality.vp9_profile_1"),
            "2" => t!("quality.vp9_profile_2"),
            "3" => t!("quality.vp9_profile_3"),
            _ => "",
        },
        "AV1" => match param("profile").as_deref().unwrap_or("0") {
            "0" => "Main (4:2:0)",
            "1" => "High (4:4:4)",
            "2" => "Professional",
            _ => "",
        },
        "H265" => match param("profile-id").as_deref().unwrap_or("1") {
            "1" => "Main (4:2:0)",
            "2" => t!("quality.hevc_main_10"),
            "4" => "Range Extensions (4:4:4)",
            _ => "",
        },
        _ => "",
    };
    if profile.is_empty() {
        name.to_string()
    } else {
        format!("{name}, {profile}")
    }
}

fn decoder_text(d: &Diagnostics) -> String {
    match d.decoder.as_str() {
        "" => "-".into(),
        "Passthrough" => t!("quality.decoded_by_gpu").into(),
        name => t!("quality.decoded_by_processor", name),
    }
}

fn rate(kbps: f64) -> String {
    if kbps >= 1000.0 {
        decimal(format!("{:.1} Mbit/s", kbps / 1000.0))
    } else {
        format!("{kbps:.0} kbit/s")
    }
}

/// UTC date and time, ISO 8601, without a date library: days since 1970 to a civil date.
fn utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's days_from_civil, inverted.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn registry_string(name: PCWSTR) -> Option<String> {
    let mut buffer = [0u16; 128];
    let mut size = (buffer.len() * 2) as u32;
    // SAFETY: the buffer is `size` bytes long.
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"),
            name,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if result.is_err() {
        return None;
    }
    let len = (size as usize / 2).saturating_sub(1).min(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// "Microsoft Windows 11 Pro 25H2 (build 26200)". The registry still says "Windows 10" on
/// Windows 11; the build number tells them apart.
fn windows_version() -> String {
    let build = registry_string(w!("CurrentBuild")).unwrap_or_default();
    let mut product = registry_string(w!("ProductName")).unwrap_or_else(|| "Windows".into());
    if build.parse::<u32>().unwrap_or(0) >= 22_000 {
        product = product.replace("Windows 10", "Windows 11");
    }
    let display = registry_string(w!("DisplayVersion")).unwrap_or_default();
    format!("Microsoft {product} {display} (build {build})")
}

fn details(d: &Diagnostics, host: &str, url: &str) -> String {
    let q = &d.sample;
    let rtt = q.rtt_ms.map_or(t!("quality.not_measured").into(), |r| {
        if r < 1.0 {
            "< 1 ms".into()
        } else {
            format!("{r:.0} ms")
        }
    });
    let available = d.available_kbps.map_or(String::new(), |kbps| {
        t!("quality.available", rate = rate(kbps))
    });
    let encrypted = if url.starts_with("wss://") {
        t!("quality.encrypted")
    } else {
        t!("quality.signalling_not_encrypted")
    };
    let video_buffer = d.video_buffer_ms.map_or(String::new(), |ms| {
        t!("quality.video_buffer", ms = format!("{ms:.0}"))
    });
    t!(
        "quality.details",
        now = utc_now(),
        version = qdwc_core::VERSION,
        os = windows_version(),
        path = path_text(d),
        loss = decimal(format!("{:.1}", q.loss_percent)),
        jitter = format!("{:.0}", d.jitter_ms),
        // All the transport, as the server's estimate counts it; the video is the screens'.
        received = q.total_kbps.map_or("?".into(), rate),
        // The cameras, the input, the clipboard; what this client's own congestion control
        // lets it send, only while a camera sends: with no media to measure, its estimate is
        // its ceiling, hundreds of Mbit/s.
        sent = q.sent_kbps.map_or("?".into(), rate),
        outgoing = d
            .outgoing_kbps
            .filter(|_| d.cameras.iter().any(|c| c.fps > 0.0))
            .map_or(String::new(), |kbps| {
                t!("quality.available", rate = rate(kbps))
            }),
        codec = codec_text(d),
        decoder = decoder_text(d),
        screens = screens_text(d),
        plis = d.plis,
        nacks = d.nacks,
        audio = audio_text(d),
        host,
        url,
        encrypted,
        ciphers = ciphers_text(d),
        rtt,
        available,
        video_buffer,
    )
}

/// Text the "Copy details" button puts on the clipboard: the dialog as a whole.
static COPY_TEXT: Mutex<String> = Mutex::new(String::new());

fn copy_to_clipboard(owner: HWND, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    // SAFETY: the clipboard is opened and closed here; the global memory is sized for the text
    // and handed to the clipboard, which then owns it.
    unsafe {
        if OpenClipboard(Some(owner)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let target = GlobalLock(memory) as *mut u16;
            if !target.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
                let _ = GlobalUnlock(memory);
                let _ = SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(memory.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

/// While the dialog is open: its window, for the clipboard, and the keyboard hook that catches
/// Ctrl+C. Keys go to the focused button, not to the dialog, hence a hook, limited to this
/// thread and to the dialog's lifetime.
static DIALOG: Mutex<Option<(isize, isize)>> = Mutex::new(None);

/// The server's name and address, for the details refreshed while the dialog is open.
static TARGET: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));
/// The texts the dialog shows now: kept alive while it shows them.
static SHOWN: Mutex<Option<(HSTRING, HSTRING)>> = Mutex::new(None);

/// Puts the latest figures in the open dialog, as the session measures them every second. The
/// texts change in place, without laying the dialog out again: it keeps its size.
fn refresh(dialog: HWND) {
    let d = LATEST.lock().unwrap().clone().unwrap_or_default();
    let (host, url) = TARGET.lock().unwrap().clone();
    let content = verdict(&d);
    let expanded = details(&d, &host, &url);
    *COPY_TEXT.lock().unwrap() = format!("{content}\n\n{expanded}");
    let texts = (HSTRING::from(content), HSTRING::from(expanded));
    // SAFETY: messages to the dialog on its own thread; the strings are kept alive below.
    unsafe {
        SendMessageW(
            dialog,
            TDM_UPDATE_ELEMENT_TEXT.0 as u32,
            Some(WPARAM(TDE_CONTENT.0 as usize)),
            Some(LPARAM(texts.0.as_ptr() as isize)),
        );
        SendMessageW(
            dialog,
            TDM_UPDATE_ELEMENT_TEXT.0 as u32,
            Some(WPARAM(TDE_EXPANDED_INFORMATION.0 as usize)),
            Some(LPARAM(texts.1.as_ptr() as isize)),
        );
    }
    *SHOWN.lock().unwrap() = Some(texts);
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // A key going down (bit 31 of lparam clear), the C key, with Ctrl held.
    let pressed = (lparam.0 >> 31) & 1 == 0;
    // SAFETY: reading this thread's keyboard state.
    let ctrl = unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0;
    if code == HC_ACTION as i32 && pressed && ctrl && wparam.0 == usize::from(b'C') {
        let dialog = DIALOG.lock().unwrap().map(|(d, _)| d);
        if let Some(dialog) = dialog {
            copy_to_clipboard(HWND(dialog as *mut _), &COPY_TEXT.lock().unwrap());
            return LRESULT(1);
        }
    }
    // SAFETY: passing the event on, as every hook must.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn callback(
    dialog: HWND,
    notification: u32,
    wparam: WPARAM,
    _lparam: LPARAM,
    _data: isize,
) -> HRESULT {
    let notification = TASKDIALOG_NOTIFICATIONS(notification as i32);
    if notification == TDN_CREATED {
        crate::centre::over_owner(dialog);
        // SAFETY: a keyboard hook on this thread only, removed with the dialog.
        let hook = unsafe {
            SetWindowsHookExW(WH_KEYBOARD, Some(keyboard_hook), None, GetCurrentThreadId())
        };
        if let Ok(hook) = hook {
            *DIALOG.lock().unwrap() = Some((dialog.0 as isize, hook.0 as isize));
        }
    } else if notification == TDN_DESTROYED {
        if let Some((_, hook)) = DIALOG.lock().unwrap().take() {
            // SAFETY: the hook installed at TDN_CREATED.
            let _ = unsafe { UnhookWindowsHookEx(HHOOK(hook as *mut _)) };
        }
    } else if notification == TDN_TIMER && wparam.0 >= 1000 {
        refresh(dialog);
        // Counts the next second from now.
        return S_FALSE;
    } else if notification == TDN_BUTTON_CLICKED && wparam.0 as i32 == COPY_BUTTON {
        copy_to_clipboard(dialog, &COPY_TEXT.lock().unwrap());
        // Keep the dialog open: copying is not an answer.
        return S_FALSE;
    }
    S_OK
}

/// Shows the dialog over `owner`. Returns true when the user chose to disconnect.
pub fn show(owner: HWND, host: &str, url: &str) -> bool {
    let d = LATEST.lock().unwrap().clone().unwrap_or_default();
    *TARGET.lock().unwrap() = (host.to_string(), url.to_string());
    let content = verdict(&d);
    let expanded = details(&d, host, url);
    *COPY_TEXT.lock().unwrap() = format!("{content}\n\n{expanded}");

    let title = HSTRING::from(t!("common.connection_to", host));
    let content = HSTRING::from(content);
    let expanded = HSTRING::from(expanded);
    let copy = HSTRING::from(t!("quality.copy"));
    let disconnect = HSTRING::from(t!("quality.disconnect"));
    let show = HSTRING::from(t!("common.show_details"));
    let hide = HSTRING::from(t!("common.hide_details"));
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: COPY_BUTTON,
            pszButtonText: PCWSTR(copy.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: DISCONNECT_BUTTON,
            pszButtonText: PCWSTR(disconnect.as_ptr()),
        },
    ];
    let mut config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: owner,
        dwFlags: TDF_EXPAND_FOOTER_AREA
            | TDF_ALLOW_DIALOG_CANCELLATION
            // A timer to refresh the figures while it is open.
            | TDF_CALLBACK_TIMER,
        dwCommonButtons: TDCBF_OK_BUTTON,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        pszExpandedInformation: PCWSTR(expanded.as_ptr()),
        pszCollapsedControlText: PCWSTR(show.as_ptr()),
        pszExpandedControlText: PCWSTR(hide.as_ptr()),
        pfCallback: Some(callback),
        ..Default::default()
    };
    config.Anonymous1.pszMainIcon = if d.sample.bars <= 1 {
        TD_WARNING_ICON
    } else {
        TD_INFORMATION_ICON
    };
    let mut pressed = 0;
    // SAFETY: every string and the button array outlive the call; the dialog is modal to
    // `owner` and returns when closed.
    let shown = unsafe { TaskDialogIndirect(&config, Some(&mut pressed), None, None) };
    SHOWN.lock().unwrap().take();
    shown.is_ok() && pressed == DISCONNECT_BUTTON
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_latency_adds_up_what_is_measured() {
        let mut d = Diagnostics {
            video_buffer_ms: Some(11.0),
            ..Diagnostics::default()
        };
        d.sample.rtt_ms = Some(4.0);
        let screen = ScreenVideo {
            screen: Some(0),
            encode: Some((Duration::from_millis(9), Duration::from_millis(21))),
            decode: Some((Duration::from_millis(6), Duration::from_millis(8))),
            ..ScreenVideo::default()
        };
        assert_eq!(
            latency_text(&d, Some(&screen), true).as_deref(),
            Some("22 ms (server 9 + network 2 + buffer 11 ms, worst frame on the server 21 ms)")
        );
        // A server that says nothing: a lower bound.
        let silent = ScreenVideo {
            encode: None,
            ..screen.clone()
        };
        assert_eq!(
            latency_text(&d, Some(&silent), true).as_deref(),
            Some("at least 13 ms (server ? + network 2 + buffer 11 ms)")
        );
        // Nothing measured: no line.
        assert_eq!(latency_text(&Diagnostics::default(), None, true), None);
    }
}
