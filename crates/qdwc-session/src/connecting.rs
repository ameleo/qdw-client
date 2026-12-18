// SPDX-License-Identifier: GPL-3.0-only

//! The window shown while a session connects, as mstsc's: the server's name, the step under
//! way, a green bar running, and Cancel, until the guest's first picture, when the session
//! window shows instead. A connection that fails ends with its reason shown.
//!
//! It has its own thread. A first connection has no owner (the session window is hidden
//! meanwhile, and the certificate question may need it) and goes in the middle of the screen.
//! A reconnection belongs to the session window, still there: modal to it, over it.

use qdwc_core::{tr, trf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{HWND, LPARAM, S_FALSE, S_OK, WPARAM};
use windows::Win32::UI::Controls::{
    TASKDIALOG_NOTIFICATIONS, TASKDIALOGCONFIG, TD_ERROR_ICON, TD_INFORMATION_ICON,
    TDCBF_CANCEL_BUTTON, TDCBF_CLOSE_BUTTON, TDE_CONTENT, TDF_CALLBACK_TIMER,
    TDF_SHOW_MARQUEE_PROGRESS_BAR, TDM_CLICK_BUTTON, TDM_SET_PROGRESS_BAR_MARQUEE,
    TDM_UPDATE_ELEMENT_TEXT, TDN_BUTTON_CLICKED, TDN_CREATED, TDN_TIMER, TaskDialogIndirect,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IDCANCEL, PostMessageW, SendMessageW, SetForegroundWindow, WM_CLOSE,
};
use windows::core::{HRESULT, HSTRING, PCWSTR};

/// A connection under way, shared between the session and its window.
pub struct Connecting {
    host: String,
    /// A lost session connecting again: the window says so, as mstsc's.
    again: bool,
    /// The session window, hidden until connected: centred over, closed on Cancel.
    session: isize,
    step: Mutex<String>,
    connected: AtomicBool,
    error: Mutex<Option<Failure>>,
}

/// Why a connection failed, for the user: what happened (`main`, the dialog's heading), what to
/// do (`message`), and the technical detail, folded under "Show details".
#[derive(Debug, Clone)]
pub struct Failure {
    pub main: String,
    pub message: String,
    pub details: String,
}

impl Connecting {
    /// Shows the window for a connection to `host`, for the hidden `session` window.
    pub fn start(host: &str, session: HWND) -> Arc<Self> {
        Self::open(host, session, false)
    }

    /// Shows the window for a lost session connecting again to `host`, over the `session`
    /// window, which stays.
    pub fn again(host: &str, session: HWND) -> Arc<Self> {
        Self::open(host, session, true)
    }

    fn open(host: &str, session: HWND, again: bool) -> Arc<Self> {
        let connecting = Arc::new(Self {
            host: host.to_string(),
            again,
            session: session.0 as isize,
            step: Mutex::new(tr!("Lancement de la connexion…", "Starting the connection…").into()),
            connected: AtomicBool::new(false),
            error: Mutex::new(None),
        });
        let shown = connecting.clone();
        let _ = std::thread::Builder::new()
            .name("connecting".into())
            .spawn(move || {
                let cancelled = show(&shown);
                let session = HWND(shown.session as *mut _);
                let error = shown.error.lock().unwrap().take();
                if let Some(error) = &error {
                    show_error(&shown.host, error, session);
                }
                if cancelled || error.is_some() {
                    // Nothing more to see: the client closes, as mstsc does.
                    // SAFETY: posting to our own window from any thread.
                    let _ = unsafe { PostMessageW(Some(session), WM_CLOSE, WPARAM(0), LPARAM(0)) };
                }
            });
        connecting
    }

    /// The step under way, shown under the server's name.
    pub fn step(&self, step: &str) {
        *self.step.lock().unwrap() = step.to_string();
    }

    /// The first picture came: the window closes, the session shows.
    pub fn connected(&self) {
        self.connected.store(true, Ordering::Relaxed);
    }

    /// The connection failed before any picture: the window shows why, then the client closes.
    pub fn failed(&self, failure: Failure) {
        *self.error.lock().unwrap() = Some(failure);
        self.connected.store(true, Ordering::Relaxed);
    }
}

struct Shown {
    connecting: Arc<Connecting>,
    text: Option<HSTRING>,
    cancelled: bool,
}

unsafe extern "system" fn callback(
    window: HWND,
    notification: u32,
    wparam: WPARAM,
    _lparam: LPARAM,
    data: isize,
) -> HRESULT {
    let notification = TASKDIALOG_NOTIFICATIONS(notification as i32);
    // SAFETY: `data` is the `Shown` that `show` keeps alive while the window exists.
    let shown = unsafe { &mut *(data as *mut Shown) };
    let connecting = shown.connecting.clone();
    // SAFETY: messages to the window on its own thread; texts kept in `shown`.
    unsafe {
        if notification == TDN_CREATED {
            place(window, HWND(connecting.session as *mut _));
            SendMessageW(
                window,
                TDM_SET_PROGRESS_BAR_MARQUEE.0 as u32,
                Some(WPARAM(1)),
                None,
            );
            return S_OK;
        }
        if notification == TDN_BUTTON_CLICKED && wparam.0 as i32 == IDCANCEL.0 {
            if !connecting.connected.load(Ordering::Relaxed) {
                shown.cancelled = true;
            }
            return S_OK;
        }
        if notification != TDN_TIMER {
            return S_OK;
        }
        if connecting.connected.load(Ordering::Relaxed) {
            SendMessageW(
                window,
                TDM_CLICK_BUTTON.0 as u32,
                Some(WPARAM(IDCANCEL.0 as usize)),
                None,
            );
            return S_OK;
        }
        let text = HSTRING::from(connecting.step.lock().unwrap().as_str());
        SendMessageW(
            window,
            TDM_UPDATE_ELEMENT_TEXT.0 as u32,
            Some(WPARAM(TDE_CONTENT.0 as usize)),
            Some(LPARAM(text.as_ptr() as isize)),
        );
        shown.text = Some(text);
    }
    S_FALSE
}

/// Puts `window` in the middle of the screen of `session` and brings it to the front.
fn place(window: HWND, session: HWND) {
    crate::centre::place(window, Some(session));
    // SAFETY: our own window.
    let _ = unsafe { SetForegroundWindow(window) };
}

/// Shows the window until connected, failed or cancelled; whether the user cancelled.
fn show(connecting: &Arc<Connecting>) -> bool {
    let title = HSTRING::from(trf!("Connexion à {}", "Connection to {}", connecting.host));
    let main = HSTRING::from(if connecting.again {
        trf!("Reconnexion à {}…", "Reconnecting to {}…", connecting.host)
    } else {
        trf!("Connexion à {}…", "Connecting to {}…", connecting.host)
    });
    let content = HSTRING::from(connecting.step.lock().unwrap().as_str());
    let mut shown = Shown {
        connecting: connecting.clone(),
        text: None,
        cancelled: false,
    };
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: if connecting.again {
            HWND(connecting.session as *mut _)
        } else {
            HWND::default()
        },
        dwFlags: TDF_SHOW_MARQUEE_PROGRESS_BAR | TDF_CALLBACK_TIMER,
        dwCommonButtons: TDCBF_CANCEL_BUTTON,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        pszMainInstruction: PCWSTR(main.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        pfCallback: Some(callback),
        lpCallbackData: &mut shown as *mut Shown as isize,
        ..Default::default()
    };
    // SAFETY: the strings and `shown` outlive the window, which closes before this returns.
    let _ = unsafe { TaskDialogIndirect(&config, None, None, None) };
    shown.cancelled
}

/// The server ended the session: `notice` says why over the `session` window, as mstsc's
/// disconnection message, then the client closes.
pub fn ended(host: &str, notice: &str, session: HWND) {
    let (host, notice, session) = (host.to_string(), notice.to_string(), session.0 as isize);
    let _ = std::thread::Builder::new()
        .name("ended".into())
        .spawn(move || {
            let session = HWND(session as *mut _);
            let title = HSTRING::from(trf!("Connexion à {host}", "Connection to {host}"));
            let main = HSTRING::from(tr!(
                "Session à distance déconnectée",
                "Remote session disconnected"
            ));
            let content = HSTRING::from(notice.as_str());
            let mut config = TASKDIALOGCONFIG {
                cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
                hwndParent: session,
                dwCommonButtons: TDCBF_CLOSE_BUTTON,
                pszWindowTitle: PCWSTR(title.as_ptr()),
                pszMainInstruction: PCWSTR(main.as_ptr()),
                pszContent: PCWSTR(content.as_ptr()),
                pfCallback: Some(crate::centre::task_dialog),
                ..Default::default()
            };
            config.Anonymous1.pszMainIcon = TD_INFORMATION_ICON;
            // SAFETY: the strings outlive the modal call; posting to our own window.
            unsafe {
                let _ = TaskDialogIndirect(&config, None, None, None);
                let _ = PostMessageW(Some(session), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        });
}

/// The session failed with no connecting window left to say it (the server refused a session
/// that was connected): `failure` says why over the `session` window, then the client closes.
pub fn failed(host: &str, failure: Failure, session: HWND) {
    let (host, session) = (host.to_string(), session.0 as isize);
    let _ = std::thread::Builder::new()
        .name("failed".into())
        .spawn(move || {
            let session = HWND(session as *mut _);
            show_error(&host, &failure, session);
            // SAFETY: posting to our own window from any thread.
            let _ = unsafe { PostMessageW(Some(session), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        });
}

/// Tells why the connection failed, in the middle of the screen of the `session` window.
fn show_error(host: &str, failure: &Failure, session: HWND) {
    let title = HSTRING::from(trf!("Connexion à {host}", "Connection to {host}"));
    let main = HSTRING::from(failure.main.as_str());
    let content = HSTRING::from(failure.message.as_str());
    let details = HSTRING::from(failure.details.as_str());
    let (show, hide) = (
        HSTRING::from(tr!("Afficher les détails", "Show details")),
        HSTRING::from(tr!("Masquer les détails", "Hide details")),
    );
    let mut config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        dwCommonButtons: TDCBF_CLOSE_BUTTON,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        pszMainInstruction: PCWSTR(main.as_ptr()),
        pszContent: PCWSTR(content.as_ptr()),
        pszExpandedInformation: PCWSTR(details.as_ptr()),
        pszCollapsedControlText: PCWSTR(show.as_ptr()),
        pszExpandedControlText: PCWSTR(hide.as_ptr()),
        pfCallback: Some(crate::centre::task_dialog),
        lpCallbackData: session.0 as isize,
        ..Default::default()
    };
    config.Anonymous1.pszMainIcon = TD_ERROR_ICON;
    // SAFETY: the strings outlive the modal call.
    let _ = unsafe { TaskDialogIndirect(&config, None, None, None) };
}
