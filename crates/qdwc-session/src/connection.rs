// SPDX-License-Identifier: GPL-3.0-only

//! The connection quality dialog, opened from the signal of the connection bar or the window
//! menu: a native task dialog, as in mstsc, with the quality in one sentence and the details
//! (network, video, decoding, security) behind "Show details". Ctrl+C copies it all, as in
//! mstsc: unlike a message box, a task dialog does not do it by itself.

use crate::language::trw;
use qdwc_core::locale::decimal;
use qdwc_core::{tr, trf};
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

/// The sound in one line: what libwebrtc's buffer holds, and what it had to make up for.
fn audio_text(d: &Diagnostics) -> String {
    let Some(a) = &d.audio else {
        return tr!("pas de son reçu", "no sound received").into();
    };
    let percent = decimal(format!("{:.1}", a.concealed_percent));
    trf!(
        "tampon {:.0} ms, reconstitué {percent} % ({} fois)",
        "buffer {:.0} ms, concealed {percent}% ({} times)",
        a.buffer_ms,
        a.concealment_events
    )
}

/// One line per guest screen: its size, frame rate, and pictures lost, then its estimated
/// latency. With one screen, the first one's figures; with several, each one's (a screen the
/// window does not show still comes, at its own rate).
fn screens_text(d: &Diagnostics) -> String {
    // No freeze count: libwebrtc counts one at each long gap between frames, and a server that
    // sends a frame only when the screen changes makes such gaps on any desktop at rest.
    let line = |label: String, w: u32, h: u32, fps: f64, kbps: Option<f64>, dropped: u32| {
        let kbps = kbps.map_or("?".into(), rate);
        trf!(
            "{label} : {w} × {h}, {fps:.0} images/s, {kbps}, perdues : {dropped}",
            "{label}: {w} × {h}, {fps:.0} frames/s, {kbps}, lost: {dropped}"
        )
    };
    if d.screens.len() < 2 {
        let mut text = line(
            "Image".into(),
            d.width,
            d.height,
            d.fps,
            Some(d.sample.kbps),
            d.frames_dropped,
        );
        if let Some(latency) = latency_text(d, d.screens.first(), true) {
            text.push_str(&trf!(
                "\nLatence estimée : {latency}",
                "\nEstimated latency: {latency}"
            ));
        }
        return text;
    }
    d.screens
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mut text = line(
                trf!("Écran {}", "Screen {}", v.screen.unwrap_or(i) + 1),
                v.width,
                v.height,
                v.fps,
                v.kbps,
                v.frames_dropped,
            );
            if let Some(latency) = latency_text(d, Some(v), i == 0) {
                text.push_str(&trf!(
                    "\n    latence estimée : {latency}",
                    "\n    estimated latency: {latency}"
                ));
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
        (tr!("serveur", "server"), server.map(|(mean, _)| ms(mean))),
        (tr!("réseau", "network"), network),
        (tr!("tampon", "buffer"), buffer),
    ];
    if parts.iter().all(|(_, p)| p.is_none()) {
        return None;
    }
    let total: f64 = parts.iter().filter_map(|(_, p)| *p).sum();
    let at_least = if parts.iter().any(|(_, p)| p.is_none()) {
        tr!("au moins ", "at least ")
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
        trf!(
            ", pire image au serveur {:.0} ms",
            ", worst frame on the server {:.0} ms",
            ms(max)
        )
    });
    Some(format!("{at_least}{total:.0} ms ({detail} ms{worst})"))
}

/// The one-sentence verdict, as mstsc words it.
fn verdict(d: &Diagnostics) -> String {
    if d.sample.bars == 0 {
        return tr!(
            "Aucune image n'est reçue du bureau distant pour le moment.",
            "No picture is coming from the remote desktop at the moment."
        )
        .into();
    }
    let quality = match d.sample.bars {
        4 => tr!("excellente", "excellent"),
        3 => tr!("bonne", "good"),
        2 => tr!("moyenne", "fair"),
        _ => tr!("faible", "poor"),
    };
    let udp = d.protocol.eq_ignore_ascii_case("udp");
    let path = match (d.path, udp) {
        (Path::Relayed, _) => tr!(
            "les images passent par un serveur relais",
            "the pictures go through a relay server"
        ),
        (_, false) => tr!(
            "les images arrivent en TCP, plus sensible aux pertes que l'UDP",
            "the pictures come over TCP, which suffers more from losses than UDP"
        ),
        (Path::Local, true) => tr!(
            "les images arrivent en UDP, directement sur le réseau local",
            "the pictures come over UDP, directly on the local network"
        ),
        _ => tr!(
            "les images arrivent en UDP, directement par Internet",
            "the pictures come over UDP, directly through the Internet"
        ),
    };
    trf!(
        "La qualité de votre connexion est {quality} et {path}.",
        "The quality of your connection is {quality} and {path}."
    )
}

fn path_text(d: &Diagnostics) -> String {
    let protocol = if d.protocol.is_empty() {
        "-".to_string()
    } else {
        d.protocol.to_uppercase()
    };
    let path = match d.path {
        Path::Unknown => tr!("chemin non établi", "path not established"),
        Path::Local => tr!("direct, réseau local", "direct, local network"),
        Path::Direct => tr!("direct, par Internet", "direct, through the Internet"),
        Path::Relayed => tr!(
            "par un serveur relais (TURN)",
            "through a relay server (TURN)"
        ),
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
            "0" => tr!("profil 0 (4:2:0)", "profile 0 (4:2:0)"),
            "1" => tr!("profil 1 (4:4:4)", "profile 1 (4:4:4)"),
            "2" => tr!("profil 2 (4:2:0, 10 bits)", "profile 2 (4:2:0, 10-bit)"),
            "3" => tr!("profil 3 (4:4:4, 10 bits)", "profile 3 (4:4:4, 10-bit)"),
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
            "2" => tr!("Main 10 (4:2:0, 10 bits)", "Main 10 (4:2:0, 10-bit)"),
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
        "Passthrough" => tr!("décodé par le GPU", "decoded by the GPU").into(),
        name => trf!(
            "décodé par le processeur ({name})",
            "decoded by the processor ({name})"
        ),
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
    let rtt = q
        .rtt_ms
        .map_or(tr!("non mesuré", "not measured").into(), |r| {
            if r < 1.0 {
                "< 1 ms".into()
            } else {
                format!("{r:.0} ms")
            }
        });
    let available = d.available_kbps.map_or(String::new(), |kbps| {
        trf!(" sur {} disponibles", " of {} available", rate(kbps))
    });
    let encrypted = if url.starts_with("wss://") {
        tr!("chiffré (TLS, DTLS-SRTP)", "encrypted (TLS, DTLS-SRTP)")
    } else {
        tr!(
            "signalisation NON chiffrée, média chiffré (DTLS-SRTP)",
            "signalling NOT encrypted, media encrypted (DTLS-SRTP)"
        )
    };
    let video_buffer = d.video_buffer_ms.map_or(String::new(), |ms| {
        trf!(", tampon {ms:.0} ms", ", buffer {ms:.0} ms")
    });
    trf!(
        "Horodatage (UTC) : {now}\n\
         Client : qdwc-session {version} (x64), {os}\n\
         Serveur : {host} ({url})\n\
         \n\
         [Réseau]\n\
         Transport : {path}, {encrypted}\n\
         Aller-retour : {rtt}, pertes : {loss} %, gigue : {jitter:.0} ms\n\
         Débit reçu : {received}{available}\n\
         Débit émis : {sent}{outgoing}\n\
         \n\
         [Vidéo]\n\
         Codec : {codec}, {decoder}{video_buffer}\n\
         {screens}\n\
         Images clés demandées : {plis}, retransmissions demandées : {nacks}\n\
         \n\
         [Son]\n\
         {audio}\n\
         \n\
         Appuyez sur Ctrl+C pour copier.",
        "Timestamp (UTC): {now}\n\
         Client: qdwc-session {version} (x64), {os}\n\
         Server: {host} ({url})\n\n\
         [Network]\n\
         Transport: {path}, {encrypted}\n\
         Round trip: {rtt}, losses: {loss}%, jitter: {jitter:.0} ms\n\
         Received: {received}{available}\n\
         Sent: {sent}{outgoing}\n\n\
         [Video]\n\
         Codec: {codec}, {decoder}{video_buffer}\n\
         {screens}\n\
         Keyframes requested: {plis}, retransmissions requested: {nacks}\n\n\
         [Sound]\n\
         {audio}\n\n\
         Press Ctrl+C to copy.",
        now = utc_now(),
        version = qdwc_core::VERSION,
        os = windows_version(),
        path = path_text(d),
        loss = decimal(format!("{:.1}", q.loss_percent)),
        jitter = d.jitter_ms,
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
                trf!(" sur {} disponibles", " of {} available", rate(kbps))
            }),
        codec = codec_text(d),
        decoder = decoder_text(d),
        screens = screens_text(d),
        plis = d.plis,
        nacks = d.nacks,
        audio = audio_text(d),
    )
    .replace(
        tr!(" : -\n", ": -\n"),
        tr!(" : non disponible\n", ": not available\n"),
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

    let title = HSTRING::from(trf!("Connexion à {host}", "Connection to {host}"));
    let content = HSTRING::from(content);
    let expanded = HSTRING::from(expanded);
    let copy = HSTRING::from(tr!("Copier les détails", "Copy details"));
    let disconnect = HSTRING::from(tr!("Déconnecter", "Disconnect"));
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
        pszCollapsedControlText: trw!("Voir les détails", "Show details"),
        pszExpandedControlText: trw!("Masquer les détails", "Hide details"),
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
