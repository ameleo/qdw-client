// SPDX-License-Identifier: GPL-3.0-only

//! Windows session host, one process per session: the session windows (one per guest screen, a
//! D3D11 swap chain each, hardware decoding), the local input capture, the connection bar and
//! dialogs, and this machine's devices for the guest.
//!
//! `qdwc-session https://host:8090/vm/<uuid>/`, or a `qdwc://` link; without arguments, the
//! default settings.

// A release opens no console window from a link or the Start menu; see `main` for its log.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ask;
mod bar;
mod cameras;
mod centre;
mod cert;
mod clipboard;
mod clipboard_files;
mod connecting;
mod connection;
mod credentials;
mod cursor;
mod decoder;
mod devices_menu;
mod grab;
mod input;
mod language;
mod link;
mod microphone;
mod printers;
mod remembered;
mod renderer;
mod screens;
mod settings;
mod usb;
mod window_state;

use qdwc_core::t;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use libwebrtc::video_frame::EncodedVideoCodec;

use anyhow::{Context, Result};
use futures::StreamExt;
use libwebrtc::video_stream::native::{NativeVideoStream, NativeVideoStreamOptions};
use log::{error, info, warn};
use qdw_protocol::v1::Button;
use qdwc_core::signalling::Login;
use windows::Win32::Foundation::POINT;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::INFINITE;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CANCEL, VK_CONTROL, VK_MENU};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, GetSystemMenu, MF_SEPARATOR, MF_STRING, WM_CLOSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, IDC_ARROW,
    IsIconic, LoadCursorW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT, RegisterClassW, SWP_NOMOVE,
    SWP_NOZORDER, SetWindowPos, SetWindowTextW, TranslateMessage, WINDOW_EX_STYLE, WM_APP,
    WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WM_QUIT, WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    WS_VISIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE, DBT_DEVTYP_DEVICEINTERFACE,
    DEV_BROADCAST_DEVICEINTERFACE_W, DEVICE_NOTIFY_WINDOW_HANDLE, RegisterDeviceNotificationW,
    WM_DEVICECHANGE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, HWND_NOTOPMOST, HWND_TOPMOST, MA_NOACTIVATE, SWP_NOACTIVATE,
    SetForegroundWindow, WM_ACTIVATEAPP, WM_DISPLAYCHANGE, WM_MOUSEACTIVATE, WM_MOVE,
    WS_EX_NOACTIVATE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetWindowPlacement, HWND_TOP, KillTimer, SC_MAXIMIZE, SWP_FRAMECHANGED,
    SWP_NOOWNERZORDER, SetTimer, SetWindowLongPtrW, SetWindowPlacement, USER_TIMER_MINIMUM,
    WINDOWPLACEMENT, WM_KEYDOWN, WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_TIMER, WS_POPUP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, HTCLIENT, WM_CHAR, WM_DEADCHAR, WM_INPUT, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETFOCUS, WM_SYSCHAR, WM_SYSDEADCHAR,
    WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WindowFromPoint,
};
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW};
use windows::Win32::UI::WindowsAndMessaging::{
    WM_CLIPBOARDUPDATE, WM_RENDERALLFORMATS, WM_RENDERFORMAT,
};
use windows::core::{HSTRING, w};

/// A new picture is in [`PICTURE`].
const WM_APP_PICTURE: u32 = WM_APP + 1;
/// The guest's reads of our clipboard or files served at once; the others wait their turn.
const CLIPBOARD_READS: usize = 8;
/// The session ended; the reason is in [`STATUS`].
const WM_APP_ENDED: u32 = WM_APP + 2;
/// A new guest pointer shape: remake the cursor.
const WM_APP_POINTER: u32 = WM_APP + 3;
/// The guest pointer shows or hides: apply it.
const WM_APP_POINTER_SHOWN: u32 = WM_APP + 7;
/// The connection is lost: the video goes until the session is back.
const WM_APP_LOST: u32 = WM_APP + 8;
/// The guest takes the pointer by relative moves, or no more (see [`POINTER_RELATIVE`]).
const WM_APP_POINTER_MODE: u32 = WM_APP + 9;
/// The guest moved its pointer, while it takes relative moves.
const WM_APP_POINTER_POSITION: u32 = WM_APP + 12;
/// The server named the VM (in [`VM_NAME`]): title the window with it.
const WM_APP_VM_NAME: u32 = WM_APP + 13;
/// The VM's name, as the server's offer gave it.
static VM_NAME: Mutex<String> = Mutex::new(String::new());
/// Whether the guest takes the pointer by relative moves, as the server last said.
static POINTER_RELATIVE: AtomicBool = AtomicBool::new(false);
/// The server's certificate is not trusted: ask the user (see [`CERTIFICATE_QUESTION`]).
const WM_APP_CERTIFICATE: u32 = WM_APP + 4;
/// The guest copied (types in [`GUEST_GRAB`]) or emptied its clipboard: update ours.
const WM_APP_CLIPBOARD_GRAB: u32 = WM_APP + 5;
const WM_APP_CLIPBOARD_RELEASE: u32 = WM_APP + 6;

/// The types of the guest's latest copy, for the window's thread.
static GUEST_GRAB: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// The certificate question the session thread waits on, answered on the window's thread.
static CERTIFICATE_QUESTION: Mutex<
    Option<(
        qdwc_core::tls::UntrustedCertificate,
        tokio::sync::oneshot::Sender<bool>,
    )>,
> = Mutex::new(None);

/// "host:port" of a WebSocket URL: what a pinned certificate is remembered for.
/// The signalling URL of `address`: a signalling URL as it is, or a VM's page
/// (`https://host:port/vm/<uuid>/`, as a browser shows it) made into its signalling URL.
fn signalling_url(address: &str) -> String {
    let (scheme, rest) = address.split_once("://").unwrap_or(("wss", address));
    let scheme = match scheme {
        "https" => "wss",
        "http" => "ws",
        other => other,
    };
    let rest = rest.trim_end_matches('/');
    // A VM's page on the server, or a desktop's on a connection broker.
    let page = ["/vm/", "/portal/desktop/"]
        .iter()
        .any(|p| rest.rsplit_once(p).is_some_and(|(_, vm)| !vm.contains('/')));
    let rest = if page {
        format!("{rest}/signal")
    } else {
        rest.to_string()
    };
    format!("{scheme}://{rest}")
}

/// The desktop `url` opens, for what is kept of its window: the server, and the VM on it when
/// the server serves several (`/vm/<uuid>/signal`).
fn desktop_of(url: &str) -> String {
    let server = server_of(url);
    if let Some(desktop) = qdwc_core::broker::Desktop::of(url) {
        return format!("{server}/portal/desktop/{}", desktop.vm);
    }
    match url.split_once("/vm/") {
        Some((_, vm)) => format!("{server}/vm/{}", vm.split('/').next().unwrap_or(vm)),
        None => server,
    }
}

fn server_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or(rest);
    let has_port = authority
        .rsplit_once(':')
        .is_some_and(|(h, _)| !h.ends_with('[') && !authority.ends_with(']'));
    if has_port {
        authority.to_string()
    } else if url.starts_with("wss://") {
        format!("{authority}:443")
    } else {
        format!("{authority}:80")
    }
}

thread_local! {
    /// Each screen window's Direct3D renderer, by window, made on first use and again when its
    /// device is lost.
    static RENDERERS: std::cell::RefCell<std::collections::HashMap<isize, renderer::Renderer>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}
/// In full screen, each monitor shows a guest screen (mstsc's "use all my monitors");
/// `--single-monitor` keeps the session on the monitor of its window.
static ALL_MONITORS: AtomicBool = AtomicBool::new(true);
/// `--single-monitor`: one monitor whatever the settings say.
static SINGLE_MONITOR: AtomicBool = AtomicBool::new(false);
/// The cameras redirected to the guest, if any.
static CAMERAS: std::sync::OnceLock<Arc<dyn qdwc_core::cameras::CameraSystem>> =
    std::sync::OnceLock::new();
/// The USB devices redirected to the guest: chosen in the devices menu, now or always, or by `--usb`.
static USB: std::sync::OnceLock<Arc<usb::WindowsUsb>> = std::sync::OnceLock::new();
/// The network's printers, sent to the guest as chosen in the devices menu, now or always.
static PRINTERS: std::sync::OnceLock<Arc<printers::WindowsPrinters>> = std::sync::OnceLock::new();
/// The connecting window, until the first picture or the failure.
static CONNECTING: Mutex<Option<Arc<connecting::Connecting>>> = Mutex::new(None);
/// The window goes full screen when it shows: it was when the last session closed.
static PENDING_FULLSCREEN: AtomicBool = AtomicBool::new(false);

/// How many times a lost session is connected again before giving up.
const RECONNECT_ATTEMPTS: u32 = 5;
/// The wait before each attempt: the network may come back meanwhile.
const RECONNECT_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
/// How long the peer connection may stay disconnected (a Wi-Fi blip) before it counts as lost.
const DISCONNECTED_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
/// The user closed the window: the session closes, and is not connected again.
static QUITTING: AtomicBool = AtomicBool::new(false);
static QUIT: tokio::sync::Notify = tokio::sync::Notify::const_new();
/// How long closing the session may take when the user closes the window.
const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
/// How long a lost peer connection waits for the server's word on why the session ended.
const ENDING_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
/// How long a peer connection the server closed waits for the reason it ended the session.
const CLOSED_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// The reconnection attempt under way, from 1; 0 when none.
static RECONNECTING: AtomicU32 = AtomicU32::new(0);
/// Why the server ended the session, for the user, once it has.
static ENDED: Mutex<Option<String>> = Mutex::new(None);
/// Why the session could not be opened or kept, for the user, once it is over.
static FAILURE: Mutex<Option<connecting::Failure>> = Mutex::new(None);
/// The server's user and password, once known: remembered, or given by the user when the
/// server asked. Kept for the reconnections.
static ACCOUNT: Mutex<Option<qdwc_core::signalling::Account>> = Mutex::new(None);
/// The session window showed: its place and size are the user's, worth keeping.
static DISPLAYED: AtomicBool = AtomicBool::new(false);
/// The session under way showed a picture: it was connected.
static SHOWN: AtomicBool = AtomicBool::new(false);

/// The step of the connection under way, for the connecting window.
fn step(text: &str) {
    let attempt = RECONNECTING.load(Ordering::Relaxed);
    let text = if attempt == 0 {
        text.to_string()
    } else {
        t!(
            "session.attempt",
            attempt,
            attempts = RECONNECT_ATTEMPTS,
            text
        )
    };
    if let Some(connecting) = CONNECTING.lock().unwrap().as_ref() {
        connecting.step(&text);
    }
}

/// The session's control channel, for the window to pause the video while minimised.
static CONTROL: Mutex<Option<qdwc_core::signalling::ControlSender>> = Mutex::new(None);
/// Why the session ended, for the title bar.
static STATUS: Mutex<String> = Mutex::new(String::new());
/// In full screen: the windowed placement to return to and the monitor covered.
static FULLSCREEN: Mutex<Option<(WINDOWPLACEMENT, RECT)>> = Mutex::new(None);
/// The monitor the window was on when last moved (an HMONITOR as an integer).
static MONITOR: AtomicIsize = AtomicIsize::new(0);
/// The signalling URL, for the connection dialog.
static URL: Mutex<String> = Mutex::new(String::new());
/// Window menu item that opens the connection dialog (below 0xF000, a multiple of 16).
const IDM_CONNECTION: usize = 0x0110;
/// Window menu item that opens the USB devices' menu.
const IDM_DEVICES: usize = 0x0120;
/// Window menu item that opens the printers' menu.
const IDM_PRINTERS: usize = 0x0140;
/// Window menu item that opens the settings.
const IDM_SETTINGS: usize = 0x0130;
/// Timer that drives the connection bar in full screen.
const BAR_TIMER: usize = 1;
/// Retries a frame that waited for the screen while a modal loop (a move or resize, a menu, a
/// dialog) runs instead of ours, which waits for the screen (see `run_messages`): timers go on
/// in every loop.
const LATE_TIMER: usize = 3;

fn main() -> std::process::ExitCode {
    // Started from a terminal, a release writes its log there; a debug build has its own console.
    #[cfg(not(debug_assertions))]
    let console = {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        // SAFETY: a plain call; it fails when the parent has no console.
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_ok()
    };
    #[cfg(debug_assertions)]
    let console = true;
    let Err(e) = run() else {
        return std::process::ExitCode::SUCCESS;
    };
    eprintln!("Error: {e:?}");
    if !console {
        // SAFETY: plain strings that outlive the call; no owner window.
        unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(format!("{e:#}")),
                w!("qdwc"),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
    }
    std::process::ExitCode::FAILURE
}

fn run() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    info!("qdwc-session {}", qdwc_core::VERSION);
    language::follow_windows();
    // The server's address.
    let mut url = None;
    let mut usb_rules: Option<String> = None;
    // The cameras go: announced only, each opens when a guest application uses it.
    let mut cameras = true;
    let mut all: Vec<String> = std::env::args().skip(1).collect();
    // A link from the broker's portal (`qdwc://connect?…`) is the whole command line, as the
    // registered scheme gives it: it names a desktop, and never comes with an option.
    if let Some(link) = all.iter().find(|a| qdwc_core::link::is_link(a)) {
        anyhow::ensure!(all.len() == 1, "a qdwc: link comes alone, without options");
        let link = qdwc_core::link::Link::parse(link)?;
        if !link::allowed(&link) {
            info!("the user did not let the link connect to {}", link.origin);
            return Ok(());
        }
        info!("link to the desktop {} on {}", link.vm, link.origin);
        url = Some(link.signalling_url());
    }
    // Another language than Windows', to try the interface in it.
    if all.first().is_some_and(|a| a == "--language") {
        anyhow::ensure!(
            qdwc_core::locale::choose(all.get(1).map_or(&[], std::slice::from_ref)),
            "--language needs one of: {}",
            qdwc_core::locale::languages().join(", ")
        );
        all.drain(..2);
    }
    match all.first().map(String::as_str) {
        Some("--register") => {
            link::register()?;
            info!(
                "qdwc: links now open with {}",
                std::env::current_exe()?.display()
            );
            return Ok(());
        }
        Some("--unregister") => {
            link::unregister()?;
            info!("qdwc: links no longer open with this client");
            return Ok(());
        }
        // No server: the settings, as the user wants them by default (there is no other
        // window to set them in: the portal opens the sessions).
        None => {
            settings::show(None, None);
            return Ok(());
        }
        _ => {}
    }
    // A link's options are the client's own: the command line has none to add.
    let options = if url.is_some() { Vec::new() } else { all };
    let mut args = options.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--no-cameras" {
            cameras = false;
        } else if arg == "--usb" {
            // FreeRDP's rules: `id:VID:PID[#VID:PID…]`, `auto`…
            usb_rules = Some(
                args.next()
                    .context("--usb needs devices, as id:1050:0407")?,
            );
        } else if arg == "--single-monitor" {
            SINGLE_MONITOR.store(true, Ordering::Relaxed);
        } else {
            url = Some(arg);
        }
    }
    let url = signalling_url(&url.context(
        "usage: qdwc-session [--language <code>] [--no-cameras] [--usb id:VID:PID[#VID:PID]...] [--single-monitor] wss://host:port/vm/<uuid>/signal (or the VM's page, https://host:port/vm/<uuid>/, or a desktop's page on a broker, https://broker/portal/desktop/<uuid>/); qdwc-session qdwc://connect?broker=<origin>&vm=<uuid> (or server=<origin>); qdwc-session --register | --unregister",
    )?);
    // The user's settings for this server; the command line's options on top.
    let _ = USB.set(Arc::new(usb::WindowsUsb::new(usb_rules.as_deref())?));
    let _ = PRINTERS.set(Arc::new(printers::WindowsPrinters::new()));
    let chosen = settings::load(Some(&server_of(&url)));
    info!("settings for {}: {chosen:?}", server_of(&url));
    apply_settings(chosen);

    // One guest pixel per screen pixel: the manifest (build.rs) makes the process per-monitor
    // DPI aware, otherwise Windows would scale the window up and blur the text.

    let hwnd = create_window(&url)?;
    screens::attach(0, hwnd.0 as isize);
    if cameras {
        let _ = CAMERAS.set(Arc::new(cameras::SharedCameras::default()));
    }
    // As it was last time with this server, within the screen; hidden until connected, the
    // login then the connecting window showing meanwhile, as mstsc does.
    let fullscreen = window_state::restore(hwnd, &desktop_of(&url));
    PENDING_FULLSCREEN.store(fullscreen, std::sync::atomic::Ordering::Relaxed);
    bar::create(hwnd, &bar::host_of(&url))?;
    *URL.lock().unwrap() = url.clone();
    clipboard::listen(hwnd);
    clipboard_files::start();
    input::install_hook(hwnd);
    // The connection details from the window menu too: in a window there is no bar.
    // SAFETY: our own window's system menu.
    unsafe {
        let menu = GetSystemMenu(hwnd, false);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            IDM_CONNECTION,
            &HSTRING::from(t!("window.quality")),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            IDM_DEVICES,
            &HSTRING::from(t!("window.usb")),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            IDM_PRINTERS,
            &HSTRING::from(t!("window.printers")),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            IDM_SETTINGS,
            &HSTRING::from(t!("window.settings")),
        );
    }
    // SAFETY: a timer on our own window, delivered to its message loop.
    unsafe { SetTimer(Some(hwnd), BAR_TIMER, 100, None) };
    // HWND is a pointer, not Send: the session thread gets it as an integer and only posts
    // messages with it, which any thread may do.
    let raw = hwnd.0 as isize;
    let (done_tx, done) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(r) => r,
            Err(e) => {
                // Before any connecting window: the failure is said over the hidden window.
                *FAILURE.lock().unwrap() = Some(not_established(format!("no async runtime: {e}")));
                return ended(raw, format!("no async runtime: {e}"));
            }
        };
        let reason = sessions(&runtime, &url, raw);
        let _ = done_tx.send(());
        if !QUITTING.load(Ordering::Relaxed) {
            ended(raw, reason);
        }
    });

    run_messages();
    input::remove_hook();
    // The window closed:the session closes cleanly, so the server takes it as an end and not
    // as a loss, within a moment.
    QUITTING.store(true, Ordering::Relaxed);
    QUIT.notify_one();
    let _ = done.recv_timeout(CLOSE_WAIT + std::time::Duration::from_millis(500));
    Ok(())
}

/// The window thread's message loop, which also draws the pictures that waited for their
/// screen as soon as it takes them; until `WM_QUIT`.
fn run_messages() {
    /// What `MsgWaitForMultipleObjectsEx` takes, besides the messages.
    const MAXIMUM_WAIT_OBJECTS: usize = 64;
    let mut msg = MSG::default();
    loop {
        let late: Vec<(isize, HANDLE)> = RENDERERS.with_borrow(|renderers| {
            renderers
                .iter()
                .filter(|(_, r)| r.late)
                .filter_map(|(&key, r)| Some((key, r.waitable()?)))
                .take(MAXIMUM_WAIT_OBJECTS - 1)
                .collect()
        });
        let handles: Vec<HANDLE> = late.iter().map(|&(_, h)| h).collect();
        // SAFETY: the handles are the renderers' own, alive while the loop holds no message.
        let woken = unsafe {
            MsgWaitForMultipleObjectsEx(Some(&handles), INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if let Some(&(key, _)) = late.get(woken.0.wrapping_sub(WAIT_OBJECT_0.0) as usize) {
            // The screen takes the frame that waited: drawn now.
            RENDERERS.with_borrow_mut(|renderers| {
                renderers.get_mut(&key).map(renderer::Renderer::take_ready)
            });
            let hwnd = HWND(key as *mut _);
            if let Some(screen) = screens::screen_of(hwnd) {
                render(hwnd, screen, None);
            }
        }
        // SAFETY: a standard message pump on the thread that created the windows.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

/// Makes the session follow `chosen`, at once: the clipboard and the Windows keys read them
/// as they go, the rest is turned on or off here; all the monitors from the next switch to
/// full screen.
fn apply_settings(chosen: settings::Settings) {
    let before = CURRENT_APPLIED.lock().unwrap().replace(chosen);
    settings::set_current(chosen);
    ALL_MONITORS.store(
        chosen.all_monitors && !SINGLE_MONITOR.load(Ordering::Relaxed),
        Ordering::Relaxed,
    );
    qdwc_core::audio::set_speakers(chosen.speakers);
    if chosen.microphone {
        microphone::ask();
    }
    qdwc_core::audio::set_microphone(chosen.microphone);
    if let Some(usb) = USB.get() {
        usb.set_enabled(chosen.usb);
    }
    if let Some(printers) = PRINTERS.get() {
        printers.set_enabled(chosen.printers);
    }
    if before.is_some_and(|b| b.cameras != chosen.cameras) {
        qdwc_core::cameras::refresh();
    }
    bar::redraw();
}

/// The settings last applied, to tell what changed.
static CURRENT_APPLIED: Mutex<Option<settings::Settings>> = Mutex::new(None);

fn create_window(url: &str) -> Result<HWND> {
    // SAFETY: plain Win32 window creation; the class name and procedure live for the process.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: w!("qdwc-session"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            anyhow::bail!("cannot register the window class");
        }
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("qdwc-session"),
            &HSTRING::from(format!("qdwc-session - {url}")),
            // Shown once connected (see WM_APP_PICTURE).
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            720,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        watch_cameras(hwnd);
        Ok(hwnd)
    }
}

/// KSCATEGORY_VIDEO_CAMERA: the device interface of the cameras Media Foundation lists.
const VIDEO_CAMERAS: windows::core::GUID =
    windows::core::GUID::from_u128(0xe5323777_f976_4f5b_9b55_b94699c46e44);

/// Has the window told of cameras plugged in and out (WM_DEVICECHANGE), for the guest to have
/// them as they come and go.
fn watch_cameras(hwnd: HWND) {
    let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
        dbcc_size: std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
        dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
        dbcc_classguid: VIDEO_CAMERAS,
        ..Default::default()
    };
    // SAFETY: the filter lives through the call; the registration lasts as long as the window,
    // which the process ends with.
    if let Err(e) = unsafe {
        RegisterDeviceNotificationW(
            HANDLE(hwnd.0),
            std::ptr::from_ref(&filter).cast(),
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
    } {
        warn!("cameras plugged in or out will not be seen: {e}");
    }
}

fn post(raw: isize, message: u32) {
    // SAFETY: posting to a window handle is allowed from any thread; a stale handle only makes
    // the call fail.
    let _ = unsafe {
        PostMessageW(
            Some(HWND(raw as *mut c_void)),
            message,
            WPARAM(0),
            LPARAM(0),
        )
    };
}

/// The session could not be opened, for no reason the user can act on; `details` says why.
fn not_established(details: String) -> connecting::Failure {
    connecting::Failure {
        main: t!("session.not_established").to_string(),
        message: t!("session.try_again").to_string(),
        details,
    }
}

fn ended(raw: isize, reason: String) {
    info!("{reason}");
    *STATUS.lock().unwrap() = reason;
    post(raw, WM_APP_ENDED);
}

/// Runs the session, and connects it again when the connection is lost, as mstsc does: the
/// video goes and a dialog says the attempt under way, up to [`RECONNECT_ATTEMPTS`]. A session
/// that never connected, or that the server ended on purpose, is not tried again. Returns why
/// the session ended.
fn sessions(runtime: &tokio::runtime::Runtime, url: &str, hwnd: isize) -> String {
    let mut connected = false;
    let mut attempt = 0;
    let mut restarting = false;
    let (host, server) = (bar::host_of(url), server_of(url));
    // Through a broker, the user signs in to the broker, which tells the server who they are:
    // the server asks for no user or password. Over an unencrypted signalling, none is sent:
    // none is read or asked for.
    let brokered = qdwc_core::broker::Desktop::of(url).is_some();
    let protected = !brokered && qdwc_core::signalling::protects_account(url);
    if brokered {
        *ACCOUNT.lock().unwrap() = None;
    } else if protected {
        // The user and password first, as mstsc asks for them before it connects: those
        // remembered, or asked for now.
        let remembered = credentials::remembered(&server);
        if remembered.is_none() && !log_in(&host, &server, Login::Required, hwnd) {
            return "login cancelled by the user".to_string();
        }
        if remembered.is_some() {
            *ACCOUNT.lock().unwrap() = remembered;
        }
    } else {
        info!("unencrypted signalling: no user or password is sent");
        *ACCOUNT.lock().unwrap() = None;
    }
    *CONNECTING.lock().unwrap() = Some(connecting::Connecting::start(
        &host,
        HWND(hwnd as *mut c_void),
    ));
    loop {
        SHOWN.store(false, Ordering::Relaxed);
        let result = runtime.block_on(session(url, hwnd));
        if QUITTING.load(Ordering::Relaxed) {
            return "closed by the user".to_string();
        }
        let error = match result {
            // The session over with no word on why: an end all the same.
            Ok(()) => {
                *ENDED.lock().unwrap() =
                    Some(ended_notice(qdwc_core::signalling::Ending::Closed).to_string());
                return "session ended".to_string();
            }
            Err(e) => e,
        };
        if SHOWN.load(Ordering::Relaxed) {
            connected = true;
            attempt = 0;
        }
        // The server asks for a user and password that an unencrypted signalling would not
        // send: said so rather than asked for.
        let error = match error.downcast_ref::<Login>() {
            Some(_) if !protected => error.context(qdwc_core::signalling::Unencrypted),
            _ => error,
        };
        // The server refuses the user and password: the connecting window goes, they are
        // asked for again, as mstsc does, then the connecting window comes back and the
        // session connects again at once.
        if protected && let Some(&login) = error.downcast_ref::<Login>() {
            info!("{login}: asking for the user and password");
            if let Some(connecting) = CONNECTING.lock().unwrap().take() {
                connecting.connected();
            }
            if !log_in(&host, &server, login, hwnd) {
                RECONNECTING.store(0, Ordering::Relaxed);
                return "login cancelled by the user".to_string();
            }
            let window = HWND(hwnd as *mut c_void);
            *CONNECTING.lock().unwrap() = Some(if connected {
                connecting::Connecting::again(&host, window)
            } else {
                connecting::Connecting::start(&host, window)
            });
            continue;
        }
        // Ended by the server on purpose: said as mstsc says it, never tried again.
        if let Some(&ending) = error.downcast_ref::<qdwc_core::signalling::Ending>() {
            RECONNECTING.store(0, Ordering::Relaxed);
            *ENDED.lock().unwrap() = Some(ended_notice(ending).to_string());
            return format!("session ended: {ending}");
        }
        let refused = error
            .downcast_ref::<qdwc_core::signalling::Refused>()
            .is_some()
            || error
                .downcast_ref::<qdwc_core::signalling::Unencrypted>()
                .is_some();
        if !connected || refused || attempt == RECONNECT_ATTEMPTS {
            RECONNECTING.store(0, Ordering::Relaxed);
            *FAILURE.lock().unwrap() =
                Some(explain(&error, &bar::host_of(url), connected && !refused));
            return format!("session failed: {error:#}");
        }
        if attempt == 0 {
            warn!("connection lost: {error:#}");
            // What the reconnection waits for, said through all its attempts.
            restarting = error
                .downcast_ref::<qdwc_core::signalling::ServerStopping>()
                .is_some();
        } else {
            warn!("reconnection attempt {attempt} failed: {error:#}");
        }
        attempt += 1;
        info!("reconnecting, attempt {attempt} of {RECONNECT_ATTEMPTS}");
        RECONNECTING.store(attempt, Ordering::Relaxed);
        if attempt == 1 {
            post(hwnd, WM_APP_LOST);
            *CONNECTING.lock().unwrap() = Some(connecting::Connecting::again(
                &bar::host_of(url),
                HWND(hwnd as *mut c_void),
            ));
        }
        step(if restarting {
            t!("session.server_restarting")
        } else {
            t!("session.waiting_for_network")
        });
        std::thread::sleep(RECONNECT_DELAY);
    }
}

/// Asks for the server's user and password (`login` says why) and keeps them for the session.
/// Cancelled: the client closes, with nothing more to say, and `false`.
fn log_in(host: &str, server: &str, login: Login, hwnd: isize) -> bool {
    let previous = ACCOUNT.lock().unwrap().clone();
    match credentials::ask(
        host,
        server,
        login,
        previous.as_ref(),
        HWND(hwnd as *mut c_void),
    ) {
        Some(account) => {
            *ACCOUNT.lock().unwrap() = Some(account);
            true
        }
        None => {
            post(hwnd, WM_CLOSE);
            false
        }
    }
}

/// The user did not accept the server's certificate.
#[derive(Debug)]
struct CertificateRefused;

impl std::fmt::Display for CertificateRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server's certificate was not accepted")
    }
}

impl std::error::Error for CertificateRefused {}

/// Why the session could not be opened or kept, for the user, as mstsc says it: `lost` after
/// the reconnection attempts of a session that was connected. The error itself goes in the
/// details.
fn explain(error: &anyhow::Error, host: &str, lost: bool) -> connecting::Failure {
    use qdwc_core::signalling::{HttpRefused, Refused, Unencrypted, Unreachable};
    let failure = |main: String, message: &str| connecting::Failure {
        main,
        message: message.to_string(),
        details: format!("{error:#}"),
    };
    let cannot = t!("session.cannot_connect", host);
    if lost {
        return failure(
            t!("session.lost", host),
            &t!("session.not_restored", attempts = RECONNECT_ATTEMPTS),
        );
    }
    if error.downcast_ref::<CertificateRefused>().is_some() {
        return failure(
            t!("session.cancelled", host),
            t!("session.certificate_refused"),
        );
    }
    if let Some(refused) = error.downcast_ref::<HttpRefused>() {
        let message = match refused.status {
            404 => {
                t!("session.no_such_desktop")
            }
            503 => {
                t!("session.desktop_unavailable")
            }
            401 | 403 => {
                t!("session.not_allowed")
            }
            _ => {
                t!("session.connection_refused")
            }
        };
        return failure(cannot, message);
    }
    if error.downcast_ref::<Unencrypted>().is_some() {
        return failure(cannot, t!("session.not_encrypted"));
    }
    if error.downcast_ref::<Refused>().is_some() {
        return failure(cannot, t!("session.refused"));
    }
    if error.downcast_ref::<Unreachable>().is_some() {
        return failure(cannot, t!("session.unreachable"));
    }
    failure(cannot, t!("session.failed"))
}

/// Why the server ended the session, for the user, in mstsc's words.
fn ended_notice(ending: qdwc_core::signalling::Ending) -> &'static str {
    use qdwc_core::signalling::Ending;
    match ending {
        Ending::TakenOver => {
            t!("session.taken_over")
        }
        Ending::Revoked => t!("session.revoked"),
        Ending::Closed => t!("session.closed"),
    }
}

/// Resolves when the peer connection is lost: failed or closed, or disconnected for longer
/// than [`DISCONNECTED_GRACE`].
/// Whether the server closed it (`true`: a deliberate end, its reason may follow) rather than
/// the network losing it.
async fn connection_lost(
    mut state: tokio::sync::watch::Receiver<libwebrtc::prelude::PeerConnectionState>,
) -> bool {
    use libwebrtc::prelude::PeerConnectionState as State;
    loop {
        let now = match state
            .wait_for(|s| matches!(s, State::Disconnected | State::Failed | State::Closed))
            .await
        {
            Ok(now) => *now,
            Err(_) => return false,
        };
        if now != State::Disconnected {
            return now == State::Closed;
        }
        let back = tokio::time::timeout(
            DISCONNECTED_GRACE,
            state.wait_for(|s| *s == State::Connected),
        )
        .await;
        if !matches!(back, Ok(Ok(_))) {
            return false;
        }
        info!("peer connection back after a disconnection");
    }
}

/// What a session leaves running ends with it: its tasks stop, the window forgets its control
/// channel.
struct SessionTasks(Vec<tokio::task::AbortHandle>);

impl Drop for SessionTasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
        *CONTROL.lock().unwrap() = None;
    }
}

/// The broker's tokens, once signed in: kept for the reconnections.
static BROKER_TOKENS: Mutex<Option<qdwc_core::broker::Tokens>> = Mutex::new(None);

/// A ticket to the signalling of `desktop` from its broker, signing in first if need be: with
/// the access token, renewed with the refresh token when it expires or is refused, and in the
/// browser when there is none or the broker no longer takes it.
async fn broker_ticket(
    desktop: &qdwc_core::broker::Desktop,
    pinned: &[qdwc_core::tls::Fingerprint],
) -> Result<String> {
    use qdwc_core::broker::{Broker, Unauthorized};
    let broker = Broker::new(&desktop.origin, pinned)?;
    let mut refused = false;
    loop {
        let access = broker_access(&broker, &desktop.origin).await?;
        match broker.ticket(&access, &desktop.vm).await {
            // Revoked or expired early: renewed once, then signed in again.
            Err(e) if e.is::<Unauthorized>() && !refused => {
                refused = true;
                if let Some(tokens) = BROKER_TOKENS.lock().unwrap().as_mut() {
                    tokens.renew_at = std::time::Instant::now();
                }
            }
            other => return other,
        }
    }
}

/// An access token to `origin`'s broker: the one kept while it lasts, then one renewed with
/// the refresh token (kept or remembered), then one from signing in in the browser.
async fn broker_access(broker: &qdwc_core::broker::Broker, origin: &str) -> Result<String> {
    use qdwc_core::broker::SignInAgain;
    let kept = BROKER_TOKENS.lock().unwrap().clone();
    if let Some(tokens) = &kept
        && tokens.fresh()
    {
        return Ok(tokens.access.clone());
    }
    let refresh = kept
        .map(|t| t.refresh)
        .or_else(|| credentials::remembered_token(origin));
    let tokens = match refresh {
        Some(refresh) => match broker.refresh(&refresh).await {
            Ok(tokens) => Some(tokens),
            Err(e) if e.is::<SignInAgain>() => {
                info!("the broker no longer takes the refresh token: signing in again");
                credentials::forget_token(origin);
                None
            }
            Err(e) => return Err(e),
        },
        None => None,
    };
    let tokens = match tokens {
        Some(tokens) => tokens,
        None => {
            step(t!("session.sign_in_browser"));
            broker.sign_in(open_in_browser).await?
        }
    };
    credentials::remember_token(origin, &tokens.refresh);
    let access = tokens.access.clone();
    *BROKER_TOKENS.lock().unwrap() = Some(tokens);
    step(t!("session.connecting"));
    Ok(access)
}

/// Opens `url` in the user's default browser.
fn open_in_browser(url: &str) -> Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    // SAFETY: plain strings that outlive the call.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(url),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute's result is above 32 on success.
    if result.0 as isize <= 32 {
        anyhow::bail!("cannot open the browser ({})", result.0 as isize);
    }
    Ok(())
}

async fn session(url: &str, hwnd: isize) -> Result<()> {
    // Codecs a hardware decoder takes reach us encoded; libwebrtc decodes the others.
    let hardware = tokio::task::spawn_blocking(decoder::hardware_codecs)
        .await
        .unwrap_or_default();
    // A certificate the user accepted before, then any accepted now.
    let server = server_of(url);
    let mut pinned: Vec<qdwc_core::tls::Fingerprint> = cert::pinned(&server).into_iter().collect();
    step(t!("session.connecting"));
    let mut session = loop {
        // Each follows the settings while the session lasts (see `apply_settings`).
        let redirected = qdwc_core::signalling::Redirected {
            cameras: CAMERAS.get().cloned(),
            usb: USB
                .get()
                .map(|usb| usb.clone() as Arc<dyn qdwc_core::usb::UsbSystem>),
            printers: PRINTERS
                .get()
                .map(|printers| printers.clone() as Arc<dyn qdwc_core::ipp::IppSystem>),
        };
        let account = ACCOUNT.lock().unwrap().clone();
        let connected = async {
            // Through a broker, each connection takes a ticket of its own: one opens the
            // signalling once.
            let target = match qdwc_core::broker::Desktop::of(url) {
                Some(desktop) => desktop.with_ticket(&broker_ticket(&desktop, &pinned).await?),
                None => url.to_string(),
            };
            qdwc_core::signalling::connect_with(
                &target,
                &hardware.codecs,
                &hardware.full_chroma,
                &pinned,
                account,
                redirected.clone(),
            )
            .await
        };
        match connected.await {
            Ok(session) => {
                step(t!("session.establishing"));
                break session;
            }
            Err(e) => {
                let Some(untrusted) = e.downcast_ref::<qdwc_core::tls::UntrustedCertificate>()
                else {
                    return Err(e);
                };
                let (answer, accepted) = tokio::sync::oneshot::channel();
                *CERTIFICATE_QUESTION.lock().unwrap() = Some((untrusted.clone(), answer));
                post(hwnd, WM_APP_CERTIFICATE);
                if !accepted.await.unwrap_or(false) {
                    return Err(CertificateRefused.into());
                }
                pinned.push(untrusted.fingerprint);
            }
        }
    };
    input::set_sender(session.input.clone());
    *CONTROL.lock().unwrap() = Some(session.control.clone());
    // The guest takes the window's size from the start.
    ask_layout(HWND(hwnd as *mut _), &session.control);
    clipboard::set_sender(session.clipboard_sender.clone());
    // Connection figures for the bar's signal, once a second.
    let pc = session.peer_connection().clone();
    let control = session.control.clone();
    let mut tasks = SessionTasks(Vec::new());
    let lost = connection_lost(session.connection.clone());
    tokio::pin!(lost);
    let screen_mids = session.screen_mids();
    let stats = tokio::spawn(async move {
        let mut meter = qdwc_core::quality::Meter::default();
        let mut buffers = qdwc_core::diagnostics::RecentBuffers::default();
        // The hardware decoder's latest time for each screen: a still screen decodes nothing for
        // a while, and keeps the time it had.
        let mut decoded: Vec<Option<(std::time::Duration, std::time::Duration)>> = Vec::new();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        let mut ticks: u64 = 0;
        loop {
            tick.tick().await;
            if let Ok(report) = pc.get_stats().await {
                let sample = meter.sample(&report);
                bar::set_quality(sample);
                let mids = screen_mids.lock().unwrap().clone();
                let mut diagnostics = qdwc_core::diagnostics::read(&report, sample, &mids);
                buffers.apply(&report, &mut diagnostics, &mids);
                // The server measures the bandwidth (its congestion control): its estimate
                // first, libwebrtc's own (a server using REMB) otherwise.
                if let Some(kbps) = control.bandwidth_kbps() {
                    diagnostics.available_kbps = Some(f64::from(kbps));
                }
                if let Some(audio) = diagnostics.audio.as_mut() {
                    (audio.underruns, audio.catch_ups, audio.dropped_ms) =
                        qdwc_core::audio::queue_events();
                }
                // libwebrtc knows the size of the pictures it decodes, not of those the
                // hardware decoder does: the size the window shows.
                // Decoded in software inside the pass-through decoder, which libwebrtc
                // still names "Passthrough": its own decoder for the codec.
                if diagnostics.decoder == "Passthrough" && screens::software(0) {
                    let codec = diagnostics.codec.to_ascii_uppercase();
                    diagnostics.decoder = if codec.ends_with("VP9") {
                        "libvpx".into()
                    } else if codec.ends_with("AV1") {
                        "dav1d".into()
                    } else {
                        "libwebrtc".into()
                    };
                }
                if diagnostics.width == 0 || diagnostics.height == 0 {
                    (diagnostics.width, diagnostics.height) = screens::fitted(0);
                }
                // The cameras sent, every five seconds, for the log only.
                if ticks.is_multiple_of(5) {
                    // The cameras' tracks the guest has not opened stay out.
                    let streaming = diagnostics
                        .cameras
                        .iter()
                        .filter(|c| c.captured_fps > 0.0 || c.frames_encoded > 0);
                    for c in streaming {
                        log::debug!(
                            "camera on {}: {}x{}, {:.1} fps captured, {:.1} sent, \
                             {} frames encoded, {} sent, {} keyframes ({} asked), \
                             target {:.0} kbit/s{}, {}",
                            c.mid,
                            c.width,
                            c.height,
                            c.captured_fps,
                            c.fps,
                            c.frames_encoded,
                            c.frames_sent,
                            c.keyframes,
                            c.keyframes_asked,
                            c.target_kbps,
                            if c.limited_by.is_empty() {
                                String::new()
                            } else {
                                format!(", limited by {}", c.limited_by)
                            },
                            c.encoder
                        );
                    }
                }
                ticks += 1;
                let encode = control.encode_latency();
                let taken = decoder::take_decode_times();
                // The hardware decoders' times, for the log only: what libwebrtc's statistics
                // cannot see of a pass-through stream.
                for (screen, time) in taken.iter().enumerate() {
                    if let Some((mean, max)) = time {
                        log::debug!(
                            "screen {screen}: decoding {mean:.1?} on average, {max:.1?} at most"
                        );
                    }
                }
                if decoded.len() < taken.len() {
                    decoded.resize(taken.len(), None);
                }
                for (kept, new) in decoded.iter_mut().zip(taken) {
                    if new.is_some() {
                        *kept = new;
                    }
                }
                // Only the screens the client shows: in a window, the first one alone; a screen
                // the guest has beyond them still comes, but tells nothing of what the user sees.
                diagnostics.screens.retain(|v| {
                    v.screen
                        .is_some_and(|s| s == 0 || screens::hwnd(s).is_some())
                });
                for video in &mut diagnostics.screens {
                    let Some(screen) = video.screen else { continue };
                    if video.width == 0 || video.height == 0 {
                        (video.width, video.height) = screens::fitted(screen);
                    }
                    video.encode = encode.get(&screen).copied();
                    // The hardware decoder's time, if it decoded this screen; libwebrtc's own
                    // (software) decoder's otherwise.
                    if let Some(hardware) = decoded.get(screen).copied().flatten() {
                        video.decode = Some(hardware);
                    }
                }
                connection::store(diagnostics);
            }
        }
    });
    tasks.0.push(stats.abort_handle());
    // The guest's sound, playing while the session lasts.
    let mut _sound = None;
    // A new connection starts absolute, until the server says otherwise.
    let mut pointer_mode = session.control.pointer_relative();
    POINTER_RELATIVE.store(false, Ordering::Relaxed);
    post(hwnd, WM_APP_POINTER_MODE);
    let mut offer = session.offer.clone();
    // The guest's reads of our clipboard and files at once: each may hold a whole image, or a
    // piece of a file, until it is sent.
    let clipboard_reads = Arc::new(tokio::sync::Semaphore::new(CLIPBOARD_READS));
    loop {
        tokio::select! {
            Ok(()) = offer.changed() => {
                let name = offer
                    .borrow_and_update()
                    .as_ref()
                    .map(|o| o.vm_name.clone())
                    .unwrap_or_default();
                if !name.is_empty() && *VM_NAME.lock().unwrap() != name {
                    *VM_NAME.lock().unwrap() = name;
                    post(hwnd, WM_APP_VM_NAME);
                }
            }
            Ok(()) = pointer_mode.changed() => {
                let relative = *pointer_mode.borrow_and_update();
                POINTER_RELATIVE.store(relative, Ordering::Relaxed);
                post(hwnd, WM_APP_POINTER_MODE);
            }
            () = QUIT.notified() => {
                session.close(CLOSE_WAIT).await;
                return Ok(());
            }
            closed = &mut lost => {
                // The server ends a session (taken over, the server stopping) with a message, and
                // closes the peer connection, which may come first: the message, if it comes,
                // says why.
                let ended = tokio::time::timeout(
                    if closed { CLOSED_WAIT } else { ENDING_WAIT },
                    &mut session.signalling,
                )
                .await;
                if !closed {
                    return match ended {
                        Ok(ended) => ended.context("signalling task")?,
                        Err(_) => anyhow::bail!("connection lost"),
                    };
                }
                // Closed cleanly by the server: the session is over, on purpose. Its reason if
                // it gave one; never connected again, unless the server says it failed.
                return match ended {
                    Ok(Ok(Err(e)))
                        if e.is::<qdwc_core::signalling::Ending>()
                            || e.is::<qdwc_core::signalling::ServerStopping>()
                            || e.is::<qdwc_core::signalling::ServerFailed>() =>
                    {
                        Err(e)
                    }
                    _ => {
                        info!("peer connection closed by the server: the session is over");
                        Err(qdwc_core::signalling::Ending::Closed.into())
                    }
                };
            }
            Some(track) = session.audio.recv() => {
                match qdwc_core::audio::play(track) {
                    Ok(player) => {
                        info!("guest sound playing");
                        _sound = Some(player);
                    }
                    Err(e) => warn!("guest sound not played: {e:#}"),
                }
            }
            track = session.tracks.recv() => {
                let Some((screen, track)) = track else { return Ok(()) };
                screens::offered(screen);
                // Access units are kept, every one: a unit dropped breaks the pictures that
                // refer to it until the next keyframe. Decoded pictures replace each other.
                let options = NativeVideoStreamOptions {
                    queue_size_frames: Some(if hardware.codecs.is_empty() { 1 } else { 0 }),
                };
                tokio::spawn(show(NativeVideoStream::with_options(track, options), screen));
            }
            Some(event) = session.clipboard.recv() => match event {
                qdwc_core::clipboard::Event::Grab(mimes) => {
                    *GUEST_GRAB.lock().unwrap() = Some(mimes);
                    post(hwnd, WM_APP_CLIPBOARD_GRAB);
                }
                qdwc_core::clipboard::Event::Release => post(hwnd, WM_APP_CLIPBOARD_RELEASE),
                qdwc_core::clipboard::Event::Request { id, mimes } => {
                    // The guest pastes: read the client clipboard off the window's thread,
                    // which may itself be waiting on a paste.
                    let sender = session.clipboard_sender.clone();
                    let reads = clipboard_reads.clone();
                    tokio::spawn(async move {
                        let Ok(_read) = reads.acquire_owned().await else { return };
                        let local = tokio::task::spawn_blocking(move || clipboard::read_local(&mimes))
                            .await
                            .ok()
                            .flatten();
                        let (mime, data) = local.unwrap_or_default();
                        sender.data(id, &mime, &data).await;
                    });
                }
                qdwc_core::clipboard::Event::Data { id, mime, data } => {
                    clipboard::answer(id, mime, data);
                }
                qdwc_core::clipboard::Event::Lock(id) => clipboard::lock(id),
                qdwc_core::clipboard::Event::Unlock(id) => clipboard::unlock(id),
                qdwc_core::clipboard::Event::FileRequest { id, index, ask, locked } => {
                    // The guest pastes our files: read from disk off the window's thread.
                    let sender = session.clipboard_sender.clone();
                    let asked = std::time::Instant::now();
                    let reads = clipboard_reads.clone();
                    tokio::spawn(async move {
                        let Ok(_read) = reads.acquire_owned().await else { return };
                        let answer = tokio::task::spawn_blocking(move || {
                            clipboard::read_file(index, ask, locked)
                        })
                        .await
                        .ok()
                        .flatten();
                        let read = asked.elapsed();
                        let bytes = answer.as_ref().map_or(0, |a| a.data.len());
                        sender.file_answer(id, answer).await;
                        // Where a slow paste on the guest spends its time: reading here,
                        // queueing the answer, or between requests (the guest's round trip).
                        log::debug!(
                            "file {index} {ask:?}: {bytes} B read in {read:?}, queued after {:?}",
                            asked.elapsed()
                        );
                    });
                }
                // Pieces of the guest's files, for a paste on the client.
                qdwc_core::clipboard::Event::FileData { id, answer } => {
                    clipboard_files::answer(id, answer);
                }
            },
            Some(update) = session.pointer.recv() => {
                match cursor::update(update) {
                    cursor::Change::Shape => post(hwnd, WM_APP_POINTER),
                    cursor::Change::Visibility => post(hwnd, WM_APP_POINTER_SHOWN),
                    cursor::Change::Position => post(hwnd, WM_APP_POINTER_POSITION),
                    cursor::Change::Nothing => {}
                }
            }
            ended = &mut session.signalling => return ended.context("signalling task")?,
        }
    }
}

/// Hands each picture of `stream` to the window of guest screen `screen`: access units through
/// the hardware decoder, software-decoded planes straight to the GPU.
async fn show(mut stream: NativeVideoStream, screen: usize) {
    let mut unsupported_logged = false;
    let mut first = true;
    let mut hardware: Option<(EncodedVideoCodec, decoder::Decoder)> = None;
    // Set when the stream cannot be decoded in hardware: libwebrtc decodes it in software.
    let unsupported = Arc::new(AtomicBool::new(false));
    let mut software = false;
    // A new stream starts in hardware, whatever the session before did.
    screens::set_software(screen, false);
    let mut keyframe_asked = false;
    while let Some(frame) = stream.next().await {
        let buffer = &frame.buffer;
        let (width, height) = (buffer.width(), buffer.height());
        if first {
            info!(
                "screen {screen}: first picture: {:?} {width}x{height}",
                buffer.buffer_type()
            );
            first = false;
        }
        if let Some(native) = buffer.as_native()
            && let Some(unit) = native.encoded()
        {
            // Still encoded once software decoding was asked: a new decoder instance of
            // libwebrtc (another payload type), or its software decoder failed to start. Each
            // keyframe is judged again, which asks that instance for software decoding anew
            // or goes back to the hardware for a profile it decodes.
            if software && !unit.keyframe {
                continue;
            }
            // A profile the system decoders lack (4:4:4: VP9 profile 1, AV1 High), or no
            // decoder at all: libwebrtc decodes from the next keyframe, and pictures come
            // decoded. HEVC is offered in its Main profile only, which the system decodes:
            // libwebrtc has no HEVC decoder to fall back on.
            let profile = match unit.codec {
                EncodedVideoCodec::VP9 if unit.keyframe => {
                    qdwc_core::bitstream::vp9_profile(unit.data)
                }
                EncodedVideoCodec::AV1 if unit.keyframe => {
                    qdwc_core::bitstream::av1_seq_profile(unit.data)
                }
                _ => None,
            };
            if profile.is_some_and(|p| p != 0) || unsupported.load(Ordering::Relaxed) {
                info!("{:?} profile {profile:?}: decoded in software", unit.codec);
                native.decode_in_software();
                hardware = None;
                software = true;
                screens::set_software(screen, true);
                continue;
            }
            if software {
                info!(
                    "{:?} profile {profile:?}: decoded in hardware again",
                    unit.codec
                );
                software = false;
                screens::set_software(screen, false);
            }
            // A decoder that falls behind would make the picture later and later: what it
            // has waiting is dropped, and the stream starts again from a keyframe.
            if !unit.keyframe
                && let Some((_, decoder)) =
                    hardware.as_ref().filter(|(_, d)| !d.failed() && d.behind())
            {
                warn!("screen {screen}: the decoder falls behind, waiting for a keyframe");
                decoder.skip_to_keyframe();
            }
            if unit.keyframe {
                keyframe_asked = false;
            } else if hardware.as_ref().is_some_and(|(_, d)| d.failed()) {
                if !keyframe_asked {
                    // The next delta is refused, which makes libwebrtc ask for a keyframe.
                    native.request_keyframe();
                    keyframe_asked = true;
                }
                continue;
            }
            // A decoder on a lost device decodes nothing: one on the new device takes over at
            // the keyframe.
            if unit.keyframe && hardware.as_ref().is_some_and(|(_, d)| d.lost()) {
                hardware = None;
            }
            if hardware.as_ref().map(|(c, _)| *c) != Some(unit.codec) {
                let device = match renderer::shared_device() {
                    Ok((device, _)) => device,
                    Err(e) => {
                        error!("no device to decode on: {e:#}");
                        continue;
                    }
                };
                let unsupported = unsupported.clone();
                // libwebrtc has no HEVC decoder to fall back on.
                let fallback = unit.codec != EncodedVideoCodec::H265;
                let decoder = decoder::Decoder::start(
                    unit.codec,
                    screen,
                    device,
                    move |decoded| {
                        screens::deliver(screen, renderer::Frame::Decoded(decoded), WM_APP_PICTURE);
                    },
                    move || {
                        if fallback {
                            unsupported.store(true, Ordering::Relaxed);
                        }
                    },
                );
                hardware = Some((unit.codec, decoder));
            }
            if let Some((_, decoder)) = &hardware {
                decoder.decode(unit.data, unit.keyframe);
            }
            continue;
        }
        let planes = |data: (&[u8], &[u8], &[u8]), strides: (u32, u32, u32), chroma: (u32, u32)| {
            let (y, u, v) = data;
            let (sy, su, sv) = strides;
            // Each plane must hold its rows at its pitch.
            let fits = |plane: &[u8], pitch: u32, w: u32, h: u32| {
                pitch >= w && plane.len() >= (pitch as usize) * (h as usize - 1) + w as usize
            };
            (fits(y, sy, width, height)
                && fits(u, su, chroma.0, chroma.1)
                && fits(v, sv, chroma.0, chroma.1))
            .then(|| renderer::Picture {
                width,
                height,
                chroma_width: chroma.0,
                chroma_height: chroma.1,
                planes: [(y.to_vec(), sy), (u.to_vec(), su), (v.to_vec(), sv)],
            })
        };
        let picture = if let Some(b) = buffer.as_i420() {
            planes(b.data(), b.strides(), (b.chroma_width(), b.chroma_height()))
        } else if let Some(b) = buffer.as_i444() {
            planes(b.data(), b.strides(), (width, height))
        } else {
            None
        };
        let Some(picture) = picture else {
            if !unsupported_logged {
                error!("cannot draw a {:?} picture", buffer.buffer_type());
                unsupported_logged = true;
            }
            continue;
        };
        screens::deliver(screen, renderer::Frame::Planes(picture), WM_APP_PICTURE);
    }
    info!("screen {screen}: video stream ended");
}

/// The monitors the session covers in full screen, the guest's first screen on the first: all
/// of them (as many as the guest has screens), the primary first, or the window's alone.
fn monitors_for(hwnd: HWND) -> Vec<screens::Monitor> {
    let all = screens::monitors();
    let n = screens::count().min(all.len());
    if ALL_MONITORS.load(Ordering::Relaxed) && n > 1 {
        return all[..n].to_vec();
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: plain queries with a valid out-pointer.
    unsafe {
        let handle = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(handle, &mut info).as_bool() {
            return Vec::new();
        }
        vec![screens::Monitor {
            handle,
            rect: info.rcMonitor,
        }]
    }
}

/// The monitors covered in full screen; empty in a window.
static COVERED: Mutex<Vec<screens::Monitor>> = Mutex::new(Vec::new());

/// Covers the monitors with the session, as mstsc does: the window covers the first, and each
/// further one gets a window showing the next guest screen. Shows the connection bar.
fn enter_fullscreen(hwnd: HWND) {
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    {
        let mut fullscreen = FULLSCREEN.lock().unwrap();
        if fullscreen.is_some() {
            return;
        }
        // SAFETY: valid out-pointer, our own window.
        if unsafe { GetWindowPlacement(hwnd, &mut placement) }.is_err() {
            return;
        }
        let covered = monitors_for(hwnd);
        let Some(first) = covered.first() else {
            return;
        };
        *fullscreen = Some((placement, first.rect));
        *COVERED.lock().unwrap() = covered;
    }
    let covered = COVERED.lock().unwrap().clone();
    let m = covered[0].rect;
    // SAFETY: restyling and moving our own window.
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            m.left,
            m.top,
            m.right - m.left,
            m.bottom - m.top,
            SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
        );
    }
    for (screen, monitor) in covered.iter().enumerate().skip(1) {
        match screen_window(hwnd, monitor.rect) {
            Ok(other) => screens::attach(screen, other.0 as isize),
            Err(e) => warn!("screen {screen}: no window: {e:#}"),
        }
    }
    if covered.len() > 1 {
        info!("full screen on {} monitors", covered.len());
        keep_screens_on_top(true);
    }
    input::set_fullscreen(true);
    bar::enter_fullscreen(m);
    if let Some(control) = CONTROL.lock().unwrap().as_ref() {
        ask_layout(hwnd, control);
    }
}

/// Back to the window the session had before full screen: the other screens' windows go.
fn leave_fullscreen(hwnd: HWND) {
    let Some((placement, _)) = FULLSCREEN.lock().unwrap().take() else {
        return;
    };
    COVERED.lock().unwrap().clear();
    // A button held on a screen window that goes would never be released in the guest.
    input::release_buttons();
    for (screen, other) in screens::others() {
        screens::attach(screen, 0);
        // SAFETY: destroying a window of ours, on its thread.
        let _ = unsafe { DestroyWindow(other) };
    }
    bar::leave_fullscreen();
    input::set_fullscreen(false);
    // SAFETY: restyling and placing our own window.
    unsafe {
        SetWindowLongPtrW(
            hwnd,
            GWL_STYLE,
            (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize,
        );
        let _ = SetWindowPlacement(hwnd, &placement);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE
                | SWP_NOZORDER
                | SWP_NOOWNERZORDER
                | SWP_FRAMECHANGED
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE,
        );
    }
}

fn toggle_fullscreen(hwnd: HWND) {
    if FULLSCREEN.lock().unwrap().is_some() {
        leave_fullscreen(hwnd);
    } else {
        enter_fullscreen(hwnd);
    }
}

/// A borderless window covering `rect`, showing a further guest screen. Owned by the session
/// window, it is never activated: a click on it brings the session window forward, which keeps
/// the keyboard (see WM_MOUSEACTIVATE in `screen_proc`).
fn screen_window(owner: HWND, rect: RECT) -> Result<HWND> {
    static REGISTERED: std::sync::Once = std::sync::Once::new();
    // SAFETY: plain Win32 window creation; the class name and procedure live for the process.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        REGISTERED.call_once(|| {
            let class = WNDCLASSW {
                lpfnWndProc: Some(screen_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: w!("qdwc-screen"),
                ..Default::default()
            };
            RegisterClassW(&class);
        });
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE,
            w!("qdwc-screen"),
            w!("qdwc-session"),
            WS_POPUP | WS_VISIBLE,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            Some(owner),
            None,
            Some(instance.into()),
            None,
        )?;
        Ok(hwnd)
    }
}

/// While the session is in front, the other screens' windows stay above everything, the
/// taskbars of their monitors included, as the session window does on its own; behind the
/// other applications otherwise.
fn keep_screens_on_top(on_top: bool) {
    let after = if on_top { HWND_TOPMOST } else { HWND_NOTOPMOST };
    for (_, other) in screens::others() {
        // SAFETY: placing a window of ours.
        let _ = unsafe {
            SetWindowPos(
                other,
                Some(after),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
    }
}

/// Asks the guest's screens: in full screen on several monitors, one per monitor where it is;
/// otherwise one at the size of the window's client area, in screen pixels, so the video
/// shows unscaled. Each with its physical size (for the guest's DPI). The server waits for the
/// size to settle while the window is dragged.
fn ask_layout(hwnd: HWND, control: &qdwc_core::signalling::ControlSender) {
    let covered = COVERED.lock().unwrap().clone();
    if covered.len() > 1 {
        let (ox, oy) = (covered[0].rect.left, covered[0].rect.top);
        let monitors = covered
            .iter()
            .map(|m| {
                let r = m.rect;
                let (w, h) = (r.right - r.left, r.bottom - r.top);
                let (width_mm, height_mm) = physical_size(m.handle, w, h);
                qdw_protocol::v1::Monitor {
                    x: r.left - ox,
                    y: r.top - oy,
                    width: w as u32,
                    height: h as u32,
                    width_mm,
                    height_mm,
                }
            })
            .collect();
        control.monitors(monitors);
        return;
    }
    let mut client = RECT::default();
    // SAFETY: valid out-pointer, our own window.
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
        return;
    }
    let (w, h) = (client.right - client.left, client.bottom - client.top);
    if w <= 0 || h <= 0 {
        return;
    }
    // SAFETY: a plain query on our own window.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let (w_mm, h_mm) = physical_size(monitor, w, h);
    control.layout(w as u32, h as u32, w_mm, h_mm);
}

/// The physical size, in millimetres, of `w` x `h` pixels of `monitor`; 0 when the monitor
/// does not say.
fn physical_size(monitor: windows::Win32::Graphics::Gdi::HMONITOR, w: i32, h: i32) -> (u32, u32) {
    use windows::Win32::Graphics::Gdi::{
        CreateDCW, DeleteDC, GetDeviceCaps, HORZRES, HORZSIZE, MONITORINFOEXW, VERTRES, VERTSIZE,
    };
    // SAFETY: plain queries on the monitor; the DC is deleted after use.
    unsafe {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() {
            return (0, 0);
        }
        let dc = CreateDCW(
            windows::core::PCWSTR(info.szDevice.as_ptr()),
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            None,
        );
        if dc.is_invalid() {
            return (0, 0);
        }
        let (mm_w, mm_h) = (
            GetDeviceCaps(Some(dc), HORZSIZE),
            GetDeviceCaps(Some(dc), VERTSIZE),
        );
        let (px_w, px_h) = (
            GetDeviceCaps(Some(dc), HORZRES),
            GetDeviceCaps(Some(dc), VERTRES),
        );
        let _ = DeleteDC(dc);
        if mm_w <= 0 || mm_h <= 0 || px_w <= 0 || px_h <= 0 {
            return (0, 0);
        }
        (
            (i64::from(w) * i64::from(mm_w) / i64::from(px_w)) as u32,
            (i64::from(h) * i64::from(mm_h) / i64::from(px_h)) as u32,
        )
    }
}

/// Client coordinates of a mouse message.
fn mouse_point(lparam: LPARAM) -> (i32, i32) {
    (
        i32::from((lparam.0 & 0xffff) as u16 as i16),
        i32::from(((lparam.0 >> 16) & 0xffff) as u16 as i16),
    )
}

/// The guest screen and pixel under a mouse message of `hwnd`'s: placed on the desktop, so a
/// drag that leaves the window for another screen's follows it there.
fn mouse_at(hwnd: HWND, lparam: LPARAM) -> Option<(usize, (u32, u32))> {
    let (x, y) = mouse_point(lparam);
    let mut at = POINT { x, y };
    // SAFETY: valid in-out pointer, our own window.
    unsafe { ClientToScreen(hwnd, &mut at) }.ok().ok()?;
    let located = screens::locate(at, screens::screen_of(hwnd).unwrap_or(0));
    log::trace!("mouse at {},{}: {located:?}", at.x, at.y);
    let at = located?;
    // Over another screen: the cursor takes its scale and the guest's visibility there.
    if cursor::set_screen(at.0) {
        cursor::rebuild(screens::scale(at.0));
        cursor::apply();
    }
    Some(at)
}

/// The mouse messages of every screen window.
fn mouse(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let relative = grab::relative();
    match message {
        // Relative: the moves come from Raw Input (see `grab`).
        WM_MOUSEMOVE if relative => LRESULT(0),
        WM_MOUSEMOVE => {
            if let Some((screen, guest)) = mouse_at(hwnd, lparam) {
                input::pointer_moved(screen, guest);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = i32::from(((wparam.0 >> 16) & 0xffff) as u16 as i16);
            if message == WM_MOUSEWHEEL {
                input::wheel(0, delta);
            } else {
                input::wheel(delta, 0);
            }
            LRESULT(0)
        }
        _ => {
            let (button, down) = match message {
                WM_LBUTTONDOWN => (Button::Left, true),
                WM_LBUTTONUP => (Button::Left, false),
                WM_MBUTTONDOWN => (Button::Middle, true),
                WM_MBUTTONUP => (Button::Middle, false),
                WM_RBUTTONDOWN => (Button::Right, true),
                WM_RBUTTONUP => (Button::Right, false),
                // XBUTTON1 is back, XBUTTON2 forward.
                _ => (
                    if (wparam.0 >> 16) & 0xffff == 2 {
                        Button::Forward
                    } else {
                        Button::Back
                    },
                    message == WM_XBUTTONDOWN,
                ),
            };
            if relative {
                relative_button(hwnd, button, down);
            } else {
                input::pointer_button(hwnd, button, down, mouse_at(hwnd, lparam));
            }
            // X buttons want TRUE back.
            LRESULT(isize::from(matches!(
                message,
                WM_XBUTTONDOWN | WM_XBUTTONUP
            )))
        }
    }
}

/// The button of the click that took the pointer: its release goes no further either.
static TAKING_CLICK: Mutex<Option<Button>> = Mutex::new(None);

/// A mouse button while the guest takes relative moves: the first click takes the pointer and
/// goes no further; then the buttons go as they are, where the guest's pointer is.
fn relative_button(hwnd: HWND, button: Button, down: bool) {
    if !down {
        let mut taking = TAKING_CLICK.lock().unwrap();
        if *taking == Some(button) {
            *taking = None;
            return;
        }
    }
    if !grab::held() {
        if down {
            // The session window has the keyboard and the Raw Input, whichever screen's
            // window was clicked.
            let session = screens::hwnd(0).unwrap_or(hwnd);
            if grab::hold(session) {
                *TAKING_CLICK.lock().unwrap() = Some(button);
            }
        }
        return;
    }
    input::pointer_button(hwnd, button, down, None);
}

/// Uploads `picture` if any, then draws `screen`'s latest one letterboxed in `hwnd` and
/// presents it if the screen takes a frame now, or once it does (see `run_messages`): the
/// window never waits for the screen, and a newer picture replaces one not drawn yet. A lost
/// device is replaced at the next picture (see `shared_device`).
fn render(hwnd: HWND, screen: usize, picture: Option<&renderer::Frame>) {
    let mut client = RECT::default();
    // SAFETY: valid out-pointer, our own window.
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
        return;
    }
    let (cw, ch) = (client.right - client.left, client.bottom - client.top);
    if cw <= 0 || ch <= 0 {
        return;
    }
    let (pw, ph) = screens::fitted(screen);
    let at = screens::letterbox(cw, ch, pw as i32, ph as i32);
    RENDERERS.with_borrow_mut(|renderers| {
        let key = hwnd.0 as isize;
        let r = match renderers.entry(key) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => match renderer::Renderer::new(hwnd) {
                Ok(r) => e.insert(r),
                Err(e) => {
                    error!("no renderer: {e:#}");
                    return;
                }
            },
        };
        let started = std::time::Instant::now();
        let drawn = picture.map_or(Ok(()), |p| r.upload(p)).and_then(|()| {
            if r.ready() {
                r.draw((cw, ch), at)
            } else {
                r.late = true;
                // SAFETY: a timer on our own window, on its thread.
                unsafe { SetTimer(Some(hwnd), LATE_TIMER, USER_TIMER_MINIMUM, None) };
                Ok(())
            }
        });
        match drawn {
            Ok(()) => log::trace!("drawn in {:?}", started.elapsed()),
            Err(e) => {
                warn!("drawing failed, renderer made again: {e:#}");
                renderers.remove(&key);
            }
        }
    });
}

/// The connection is lost: every screen goes black, as mstsc greys its window, until the
/// session is back. The renderers go with their pictures; new ones draw black.
fn blank() {
    let mut windows: Vec<(usize, HWND)> = screens::hwnd(0).map(|h| (0, h)).into_iter().collect();
    windows.extend(screens::others());
    RENDERERS.with_borrow_mut(std::collections::HashMap::clear);
    for (screen, hwnd) in windows {
        screens::take_picture(screen);
        render(hwnd, screen, None);
    }
}

/// Draws the frame of `hwnd` that waited for the screen, if the screen takes it now; once none
/// waits, its timer stops.
fn draw_late(hwnd: HWND) {
    let late = RENDERERS
        .with_borrow(|renderers| renderers.get(&(hwnd.0 as isize)).is_some_and(|r| r.late));
    if late && let Some(screen) = screens::screen_of(hwnd) {
        render(hwnd, screen, None);
    }
    let late = RENDERERS
        .with_borrow(|renderers| renderers.get(&(hwnd.0 as isize)).is_some_and(|r| r.late));
    if !late {
        // SAFETY: our own window's timer.
        let _ = unsafe { KillTimer(Some(hwnd), LATE_TIMER) };
    }
}

/// Draws the picture waiting for `screen`, in `hwnd`.
fn picture(hwnd: HWND, screen: usize) {
    let Some(picture) = screens::take_picture(screen) else {
        return;
    };
    let picture = Some(picture);
    if let Some(size) = picture.as_ref().map(renderer::Frame::size)
        && screens::fit(screen, size)
    {
        // The window keeps its size: the guest follows it (see `ask_layout`), and a picture
        // of another size is letterboxed meanwhile.
        info!("screen {screen}: picture {}x{}", size.0, size.1);
        cursor::rebuild(screens::scale(cursor::screen()));
    }
    render(hwnd, screen, picture.as_ref());
}

/// The window of a guest screen past the first: it draws its pictures and takes the mouse; the
/// keyboard stays with the session window.
extern "system" fn screen_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_APP_PICTURE => {
            if let Some(screen) = screens::screen_of(hwnd) {
                picture(hwnd, screen);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: a BeginPaint/EndPaint pair on the window's thread, to validate the area.
            unsafe {
                BeginPaint(hwnd, &mut ps);
                if let Some(screen) = screens::screen_of(hwnd) {
                    render(hwnd, screen, None);
                }
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == LATE_TIMER => {
            draw_late(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SETCURSOR if (lparam.0 & 0xffff) as u32 == HTCLIENT => {
            cursor::apply();
            LRESULT(1)
        }
        // Clicked: the session window comes forward, with the keyboard; this one stays as it is.
        WM_MOUSEACTIVATE => {
            if let Some(session) = screens::hwnd(0) {
                // SAFETY: bringing our own window forward, in answer to the user's click.
                let _ = unsafe { SetForegroundWindow(session) };
            }
            LRESULT(MA_NOACTIVATE as isize)
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP
        | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_MOUSEWHEEL
        | WM_MOUSEHWHEEL => mouse(hwnd, message, wparam, lparam),
        WM_DESTROY => {
            RENDERERS.with_borrow_mut(|renderers| renderers.remove(&(hwnd.0 as isize)));
            LRESULT(0)
        }
        // SAFETY: default handling of every other message.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_APP_PICTURE => {
            SHOWN.store(true, Ordering::Relaxed);
            // The first picture: connected, the session window shows.
            let connecting = CONNECTING.lock().unwrap().take();
            if let Some(connecting) = connecting {
                connecting.connected();
                // Back after a loss: the window is there already, as it was.
                let reconnected = RECONNECTING.swap(0, Ordering::Relaxed) != 0;
                if reconnected {
                    info!("session back");
                    picture(hwnd, 0);
                    return LRESULT(0);
                }
                DISPLAYED.store(true, Ordering::Relaxed);
                // SAFETY: showing our own window.
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
                    );
                    let _ = SetForegroundWindow(hwnd);
                }
                if PENDING_FULLSCREEN.swap(false, Ordering::Relaxed) {
                    enter_fullscreen(hwnd);
                }
            }
            picture(hwnd, 0);
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            clipboard::local_changed(hwnd);
            LRESULT(0)
        }
        WM_RENDERFORMAT => {
            clipboard::render(hwnd, wparam.0 as u32);
            LRESULT(0)
        }
        WM_RENDERALLFORMATS => {
            clipboard::render_all(hwnd);
            LRESULT(0)
        }
        // During a paste, applied once it is over.
        WM_APP_CLIPBOARD_GRAB if clipboard::deferred(message) => LRESULT(0),
        WM_APP_CLIPBOARD_RELEASE if clipboard::deferred(message) => LRESULT(0),
        WM_APP_CLIPBOARD_GRAB => {
            if let Some(mimes) = GUEST_GRAB.lock().unwrap().take() {
                clipboard::guest_grabbed(hwnd, mimes);
            }
            LRESULT(0)
        }
        WM_APP_CLIPBOARD_RELEASE => {
            clipboard::guest_released(hwnd);
            LRESULT(0)
        }
        WM_APP_CERTIFICATE => {
            if let Some((untrusted, answer)) = CERTIFICATE_QUESTION.lock().unwrap().take() {
                let url = URL.lock().unwrap().clone();
                let accepted = cert::ask(hwnd, &bar::host_of(&url), &server_of(&url), &untrusted);
                let _ = answer.send(accepted);
            }
            LRESULT(0)
        }
        WM_APP_LOST => {
            // The pointer goes back to the user while the session is away.
            grab::set_relative(hwnd, false);
            blank();
            LRESULT(0)
        }
        WM_APP_ENDED => {
            grab::set_relative(hwnd, false);
            let status = STATUS.lock().unwrap().clone();
            let ended = ENDED.lock().unwrap().take();
            // Ended before any picture, or while connecting again: the connecting window says
            // why, then the client closes.
            let connecting = CONNECTING.lock().unwrap().take();
            if let Some(connecting) = connecting {
                let failure = match ended {
                    Some(ended) => connecting::Failure {
                        main: t!("session.ended").to_string(),
                        message: ended,
                        details: status.clone(),
                    },
                    None => FAILURE
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap_or_else(|| not_established(status.clone())),
                };
                connecting.failed(failure);
            } else if let Some(ended) = ended {
                // Ended by the server: said, then the client closes, as mstsc does.
                connecting::ended(&bar::host_of(&URL.lock().unwrap()), &ended, hwnd);
            } else if let Some(failure) = FAILURE.lock().unwrap().take() {
                // Failed with no connecting window (the server refused a session that showed
                // pictures): said too, or the last picture would stay frozen with no word.
                connecting::failed(&bar::host_of(&URL.lock().unwrap()), failure, hwnd);
            }
            // SAFETY: our own window, a valid string.
            let _ =
                unsafe { SetWindowTextW(hwnd, &HSTRING::from(format!("qdwc-session - {status}"))) };
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: a BeginPaint/EndPaint pair on the window's thread, to validate the area.
            unsafe {
                BeginPaint(hwnd, &mut ps);
                render(hwnd, 0, None);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        // Direct3D draws the whole client area: erasing first would only flicker.
        WM_TIMER if wparam.0 == LATE_TIMER => {
            draw_late(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            // Minimised, nobody sees the video: the server stops sending it, the sound goes on.
            if let Some(control) = CONTROL.lock().unwrap().as_ref() {
                // SAFETY: a plain query on our own window.
                let minimised = unsafe { IsIconic(hwnd) }.as_bool();
                control.pause(minimised);
                if !minimised {
                    ask_layout(hwnd, control);
                }
            }
            // The cursor follows the scale of the picture, and the place of the guest's.
            cursor::rebuild(screens::scale(cursor::screen()));
            if let Some((screen, pixel)) = cursor::position() {
                grab::pin(screen, pixel);
            }
            render(hwnd, 0, None);
            LRESULT(0)
        }
        // Moved to another monitor: the window keeps its size in pixels, so no WM_SIZE comes,
        // but the guest's physical size (its DPI) is that monitor's now.
        WM_MOVE => {
            // SAFETY: plain queries on our own window.
            let (minimised, monitor) = unsafe {
                (
                    IsIconic(hwnd).as_bool(),
                    MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                )
            };
            let moved = MONITOR.swap(monitor.0 as isize, Ordering::Relaxed) != monitor.0 as isize;
            if moved
                && !minimised
                && FULLSCREEN.lock().unwrap().is_none()
                && let Some(control) = CONTROL.lock().unwrap().as_ref()
            {
                ask_layout(hwnd, control);
            }
            LRESULT(0)
        }
        // A camera plugged in or out (see `watch_cameras`): the guest's are made the same.
        WM_DEVICECHANGE => {
            if matches!(
                wparam.0 as u32,
                DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE
            ) && settings::current().cameras
            {
                info!("a camera was plugged in or out");
                qdwc_core::cameras::refresh();
            }
            LRESULT(1)
        }
        // Monitors added, removed or rearranged: full screen covers them as they are now.
        WM_DISPLAYCHANGE => {
            if FULLSCREEN.lock().unwrap().is_some() {
                info!("monitors changed: full screen again");
                leave_fullscreen(hwnd);
                enter_fullscreen(hwnd);
            }
            LRESULT(0)
        }
        WM_ACTIVATEAPP => {
            keep_screens_on_top(wparam.0 != 0);
            LRESULT(0)
        }
        WM_APP_POINTER_MODE => {
            grab::set_relative(hwnd, POINTER_RELATIVE.load(Ordering::Relaxed));
            LRESULT(0)
        }
        WM_APP_VM_NAME => {
            let name = VM_NAME.lock().unwrap().clone();
            grab::set_title(hwnd, &format!("{name} - qdwc-session"));
            bar::set_name(&name);
            LRESULT(0)
        }
        WM_APP_POINTER_POSITION => {
            if let Some((screen, pixel)) = cursor::position()
                && grab::held()
            {
                // The guest's pointer went to another screen: the cursor takes its scale.
                if cursor::set_screen(screen) {
                    cursor::rebuild(screens::scale(screen));
                    cursor::apply();
                }
                grab::pin(screen, pixel);
            }
            LRESULT(0)
        }
        WM_INPUT => {
            grab::raw_input(hwnd, lparam);
            // SAFETY: default handling, which frees the input's data.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_TIMER if wparam.0 == grab::MOTION_TIMER => {
            grab::send_moves(hwnd);
            LRESULT(0)
        }
        WM_APP_POINTER | WM_APP_POINTER_SHOWN => {
            if message == WM_APP_POINTER {
                cursor::rebuild(screens::scale(cursor::screen()));
            }
            // Show it now if the pointer is over the video, without waiting for it to move.
            let mut at = POINT::default();
            // SAFETY: valid out-pointer; a point lookup.
            if unsafe { GetCursorPos(&mut at) }.is_ok()
                && screens::screen_of(unsafe { WindowFromPoint(at) }).is_some()
            {
                cursor::apply();
            }
            LRESULT(0)
        }
        WM_SETCURSOR if (lparam.0 & 0xffff) as u32 == HTCLIENT => {
            cursor::apply();
            LRESULT(1)
        }
        // Maximise means full screen, as in mstsc.
        WM_SYSCOMMAND if (wparam.0 & 0xfff0) == SC_MAXIMIZE as usize => {
            enter_fullscreen(hwnd);
            LRESULT(0)
        }
        // Ctrl+Alt+Break toggles full screen, as in mstsc (Ctrl turns Break into VK_CANCEL).
        WM_KEYDOWN | WM_SYSKEYDOWN
            if wparam.0 == usize::from(VK_CANCEL.0)
                // SAFETY: reading the keyboard state of this thread.
                && unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0
                && unsafe { GetKeyState(i32::from(VK_MENU.0)) } < 0 =>
        {
            toggle_fullscreen(hwnd);
            LRESULT(0)
        }
        // Every other key goes to the guest, Alt and F10 included: nothing reaches
        // DefWindowProc, which would open the system menu.
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN) {
                grab::key_down(hwnd, wparam.0 as u16);
            }
            input::key(hwnd, message, wparam, lparam);
            LRESULT(0)
        }
        // Characters are the guest's business (it applies its own layout); DefWindowProc
        // would beep on Alt+letter.
        WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR => LRESULT(0),
        WM_SETFOCUS => {
            input::focus_gained();
            // A copy made elsewhere while the window had no focus.
            clipboard::local_changed(hwnd);
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            grab::release(hwnd);
            input::focus_lost();
            LRESULT(0)
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MBUTTONDOWN | WM_MBUTTONUP
        | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_MOUSEWHEEL
        | WM_MOUSEHWHEEL => mouse(hwnd, message, wparam, lparam),
        WM_SYSCOMMAND if (wparam.0 & 0xfff0) == IDM_CONNECTION => {
            // SAFETY: posting to our own window.
            let _ = unsafe {
                PostMessageW(
                    Some(hwnd),
                    bar::WM_APP_CONNECTION_INFO,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
            LRESULT(0)
        }
        WM_SYSCOMMAND if (wparam.0 & 0xfff0) == IDM_SETTINGS => {
            // SAFETY: posting to our own window.
            let _ = unsafe { PostMessageW(Some(hwnd), bar::WM_APP_SETTINGS, WPARAM(0), LPARAM(0)) };
            LRESULT(0)
        }
        bar::WM_APP_SETTINGS => {
            let server = server_of(&URL.lock().unwrap());
            if let Some(chosen) = settings::show(Some(hwnd), Some(&server)) {
                info!("settings for {server}: {chosen:?}");
                apply_settings(chosen);
            }
            LRESULT(0)
        }
        WM_SYSCOMMAND if (wparam.0 & 0xfff0) == IDM_PRINTERS => {
            // SAFETY: posting to our own window.
            let _ = unsafe { PostMessageW(Some(hwnd), bar::WM_APP_DEVICES, WPARAM(1), LPARAM(0)) };
            LRESULT(0)
        }
        WM_SYSCOMMAND if (wparam.0 & 0xfff0) == IDM_DEVICES => {
            // SAFETY: posting to our own window.
            let _ = unsafe { PostMessageW(Some(hwnd), bar::WM_APP_DEVICES, WPARAM(0), LPARAM(0)) };
            LRESULT(0)
        }
        bar::WM_APP_DEVICES => {
            if let (Some(usb), Some(printers)) = (USB.get(), PRINTERS.get()) {
                let map = CONTROL
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|c| c.device_map());
                let which = if wparam.0 == 1 {
                    devices_menu::Menu::Printers
                } else {
                    devices_menu::Menu::Usb
                };
                devices_menu::show(hwnd, which, usb, printers, map);
            }
            LRESULT(0)
        }
        bar::WM_APP_CONNECTION_INFO => {
            let url = URL.lock().unwrap().clone();
            if connection::show(hwnd, &bar::host_of(&url), &url) {
                // SAFETY: closing our own window ends the session.
                let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            }
            LRESULT(0)
        }
        bar::WM_APP_LEAVE_FULLSCREEN => {
            leave_fullscreen(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == BAR_TIMER => {
            let monitor = FULLSCREEN.lock().unwrap().as_ref().map(|(_, m)| *m);
            if let Some(monitor) = monitor {
                bar::tick(monitor);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // The cursor's clip outlives the window: given back first.
            grab::release(hwnd);
            // Kept for the next session with this server: out of full screen, the place and
            // size the window had before it. Never shown (a connection that failed, a login
            // cancelled), it has only the place the client gave it: nothing to keep.
            if DISPLAYED.load(Ordering::Relaxed) {
                let normal = FULLSCREEN.lock().unwrap().as_ref().map(|(p, _)| *p);
                window_state::save(hwnd, &desktop_of(&URL.lock().unwrap()), normal);
            }
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default handling of every other message.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vms_page_gives_its_signalling_url() {
        let signal = "wss://host:8090/vm/0b1c/signal";
        assert_eq!(signalling_url(signal), signal);
        assert_eq!(signalling_url("https://host:8090/vm/0b1c/"), signal);
        assert_eq!(signalling_url("https://host:8090/vm/0b1c"), signal);
        assert_eq!(signalling_url("host:8090/vm/0b1c/"), signal);
        assert_eq!(
            signalling_url("ws://127.0.0.1:8091/ws"),
            "ws://127.0.0.1:8091/ws"
        );
        let brokered = "wss://broker.example/portal/desktop/0b1c/signal";
        assert_eq!(
            signalling_url("https://broker.example/portal/desktop/0b1c/"),
            brokered
        );
        assert_eq!(signalling_url(brokered), brokered);
    }

    #[test]
    fn each_vm_keeps_its_own_window() {
        assert_eq!(
            desktop_of("wss://broker.example/portal/desktop/0b1c/signal"),
            "broker.example:443/portal/desktop/0b1c"
        );
        assert_eq!(
            desktop_of("wss://host:8090/vm/0b1c/signal"),
            "host:8090/vm/0b1c"
        );
        assert_eq!(desktop_of("wss://host/vm/0b1c/signal"), "host:443/vm/0b1c");
        assert_eq!(desktop_of("ws://127.0.0.1:8091/ws"), "127.0.0.1:8091");
    }
}
