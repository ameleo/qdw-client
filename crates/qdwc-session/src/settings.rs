// SPDX-License-Identifier: GPL-3.0-only

//! What the client redirects to the guest, as Windows App's redirection settings: the user's
//! defaults, under `HKCU\Software\Ameleo\qdwc\Settings`, and each server's own, under a subkey
//! named after it (`host:port`, a broker's for its desktops). A server's settings are its
//! defaults until the user changes them for it.
//!
//! A change applies at once to the session under way: devices turned off leave the guest,
//! those turned on come (see `apply_settings` in main); all the monitors from the next switch
//! to full screen.

use qdwc_core::{tr, trf};
use std::sync::Mutex;

use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, WPARAM};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, RRF_RT_REG_DWORD,
    RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DLGTEMPLATE, DialogBoxIndirectParamW, EndDialog, GWLP_USERDATA, GetWindowLongPtrW, IDCANCEL,
    IDOK, SendDlgItemMessageW, SetWindowLongPtrW, SetWindowTextW, WM_COMMAND, WM_INITDIALOG,
};
use windows::core::HSTRING;

use crate::ask::{
    BUTTON, DS_CENTER, DS_MODALFRAME, DS_SETFONT, STATIC, Template, WS_CAPTION, WS_POPUP,
    WS_SYSMENU, WS_TABSTOP,
};

const KEY: &str = "Software\\Ameleo\\qdwc\\Settings";

/// What the clipboard carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clipboard {
    Off,
    /// Text and pictures.
    Text,
    /// Text, pictures and files.
    Files,
}

/// When the keys Windows acts on first (the Windows key, Alt+Tab…) go to the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsKeys {
    FullScreen,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub cameras: bool,
    /// The guest's sound played on this computer.
    pub speakers: bool,
    /// This computer's microphone recorded when the guest records.
    pub microphone: bool,
    pub clipboard: Clipboard,
    pub windows_keys: WindowsKeys,
    /// All of this computer's screens in full screen, rather than the window's.
    pub all_monitors: bool,
    pub printers: bool,
    pub usb: bool,
}

/// Nothing redirected until the user turns it on: whatever leaves this computer for the guest,
/// or comes from it, is the user's choice.
impl Default for Settings {
    fn default() -> Self {
        Self {
            cameras: false,
            speakers: false,
            microphone: false,
            clipboard: Clipboard::Off,
            windows_keys: WindowsKeys::FullScreen,
            all_monitors: true,
            printers: false,
            usb: false,
        }
    }
}

/// The settings as numbers, by their registry value names.
const NAMES: [&str; 8] = [
    "Cameras",
    "Speakers",
    "Microphone",
    "Clipboard",
    "WindowsKeys",
    "AllMonitors",
    "Printers",
    "Usb",
];

impl Settings {
    fn values(&self) -> [u32; 8] {
        [
            u32::from(self.cameras),
            u32::from(self.speakers),
            u32::from(self.microphone),
            self.clipboard as u32,
            self.windows_keys as u32,
            u32::from(self.all_monitors),
            u32::from(self.printers),
            u32::from(self.usb),
        ]
    }

    /// These settings, each of `values` that is there in place of its own.
    fn with(mut self, values: [Option<u32>; 8]) -> Self {
        let [
            cameras,
            speakers,
            microphone,
            clipboard,
            keys,
            monitors,
            printers,
            usb,
        ] = values;
        let flag = |value: Option<u32>, default: bool| value.map_or(default, |v| v != 0);
        self.cameras = flag(cameras, self.cameras);
        self.speakers = flag(speakers, self.speakers);
        self.microphone = flag(microphone, self.microphone);
        self.clipboard = match clipboard {
            Some(0) => Clipboard::Off,
            Some(1) => Clipboard::Text,
            Some(2) => Clipboard::Files,
            _ => self.clipboard,
        };
        self.windows_keys = match keys {
            Some(0) => WindowsKeys::FullScreen,
            Some(1) => WindowsKeys::Always,
            Some(2) => WindowsKeys::Never,
            _ => self.windows_keys,
        };
        self.all_monitors = flag(monitors, self.all_monitors);
        self.printers = flag(printers, self.printers);
        self.usb = flag(usb, self.usb);
        self
    }

    /// Whether the clipboard carries `mime` (see [`qdwc_core::clipboard::mime`]).
    pub fn carries(&self, mime: &str) -> bool {
        match self.clipboard {
            Clipboard::Off => false,
            Clipboard::Text => mime != qdwc_core::clipboard::mime::FILES,
            Clipboard::Files => true,
        }
    }
}

/// The registry key of `server`'s settings, the user's defaults for none.
fn key_of(server: Option<&str>) -> String {
    match server {
        // A key name takes no backslash.
        Some(server) => format!("{KEY}\\{}", server.replace('\\', "_")),
        None => KEY.to_string(),
    }
}

fn read(key: &str) -> [Option<u32>; 8] {
    NAMES.map(|name| {
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: the buffer is a u32 and `size` says so.
        let read = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                &HSTRING::from(name),
                RRF_RT_REG_DWORD,
                None,
                Some((&mut value as *mut u32).cast()),
                Some(&mut size),
            )
        };
        (read == ERROR_SUCCESS).then_some(value)
    })
}

/// The user's defaults, or `server`'s settings.
pub fn load(server: Option<&str>) -> Settings {
    let defaults = Settings::default().with(read(KEY));
    match server {
        Some(_) => defaults.with(read(&key_of(server))),
        None => defaults,
    }
}

/// Keeps `settings` as the user's defaults, or as `server`'s.
pub fn save(server: Option<&str>, settings: &Settings) {
    let mut key = HKEY::default();
    // SAFETY: valid out-pointer; the key is closed below.
    let created = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key_of(server)),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    if created.is_err() {
        log::warn!("settings not kept: {created:?}");
        return;
    }
    for (name, value) in NAMES.iter().zip(settings.values()) {
        // SAFETY: an open key; the data is a DWORD.
        let _ = unsafe {
            RegSetValueExW(
                key,
                &HSTRING::from(*name),
                None,
                REG_DWORD,
                Some(&value.to_le_bytes()),
            )
        };
    }
    // SAFETY: opened above.
    let _ = unsafe { RegCloseKey(key) };
}

/// The settings of the session under way.
static CURRENT: Mutex<Option<Settings>> = Mutex::new(None);

/// The settings of the session under way, the defaults before it starts.
pub fn current() -> Settings {
    CURRENT.lock().unwrap().unwrap_or_default()
}

pub fn set_current(settings: Settings) {
    *CURRENT.lock().unwrap() = Some(settings);
}

// Controls.
const ID_CAMERAS: u16 = 100;
const ID_SPEAKERS: u16 = 101;
const ID_MICROPHONE: u16 = 102;
const ID_CLIPBOARD: u16 = 103;
const ID_KEYS: u16 = 104;
const ID_MONITORS: u16 = 105;
const ID_PRINTERS: u16 = 106;
const ID_USB: u16 = 107;
const ID_DEFAULTS: u16 = 108;

// Styles and messages, as the dialog template and the controls take them.
const BS_AUTOCHECKBOX: u32 = 0x3;
const BS_GROUPBOX: u32 = 0x7;
const CBS_DROPDOWNLIST: u32 = 0x3;
const WS_VSCROLL: u32 = 0x0020_0000;
const COMBOBOX: u16 = 0x0085;
const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const CB_ADDSTRING: u32 = 0x0143;
const CB_GETCURSEL: u32 = 0x0147;
const CB_RESETCONTENT: u32 = 0x014B;
const CB_SETCURSEL: u32 = 0x014E;

struct State {
    title: HSTRING,
    settings: Settings,
}

/// Shows the settings of `server`, or the user's defaults, and keeps them if the user says
/// OK; returns them then.
pub fn show(owner: Option<HWND>, server: Option<&str>) -> Option<Settings> {
    let mut t = Template::default();
    t.u32(WS_POPUP | WS_CAPTION | WS_SYSMENU | DS_MODALFRAME | DS_CENTER | DS_SETFONT);
    t.u32(0);
    let at = t.0.len();
    // The count of controls, set once they are all there.
    t.0.push(0);
    t.0.extend([0, 0, 300, 258].map(|v: i16| v as u16));
    t.0.extend([0, 0]);
    t.text("");
    t.0.push(9);
    t.text("Segoe UI");
    let mut count = 0u16;
    let mut item = |t: &mut Template, style: u32, at: [i16; 4], id: u16, class: u16, text: &str| {
        t.item(style, at, id, class, text);
        count += 1;
    };
    let combo = WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST;
    let check = WS_TABSTOP | BS_AUTOCHECKBOX;
    item(
        &mut t,
        BS_GROUPBOX,
        [7, 5, 286, 62],
        0xFFFF,
        BUTTON,
        tr!("Audio et vidéo", "Audio and video"),
    );
    item(
        &mut t,
        check,
        [15, 18, 200, 10],
        ID_CAMERAS,
        BUTTON,
        tr!("Caméras", "Cameras"),
    );
    item(
        &mut t,
        check,
        [15, 33, 270, 10],
        ID_SPEAKERS,
        BUTTON,
        tr!(
            "Haut-parleurs : jouer le son sur cet ordinateur",
            "Speakers: play the sound on this computer"
        ),
    );
    item(
        &mut t,
        check,
        [15, 48, 270, 10],
        ID_MICROPHONE,
        BUTTON,
        tr!(
            "Micro : enregistrer depuis cet ordinateur",
            "Microphone: record from this computer"
        ),
    );
    item(
        &mut t,
        BS_GROUPBOX,
        [7, 74, 286, 48],
        0xFFFF,
        BUTTON,
        tr!("Souris et clavier", "Mouse and keyboard"),
    );
    item(
        &mut t,
        0,
        [15, 88, 110, 8],
        0xFFFF,
        STATIC,
        tr!("Presse-papiers", "Clipboard"),
    );
    item(
        &mut t,
        combo,
        [130, 86, 155, 60],
        ID_CLIPBOARD,
        COMBOBOX,
        "",
    );
    item(
        &mut t,
        0,
        [15, 105, 110, 8],
        0xFFFF,
        STATIC,
        tr!("Touches Windows, Alt+Tab", "Windows keys, Alt+Tab"),
    );
    item(&mut t, combo, [130, 103, 155, 60], ID_KEYS, COMBOBOX, "");
    item(
        &mut t,
        BS_GROUPBOX,
        [7, 127, 286, 28],
        0xFFFF,
        BUTTON,
        tr!("Affichage", "Display"),
    );
    item(
        &mut t,
        check,
        [15, 140, 270, 10],
        ID_MONITORS,
        BUTTON,
        tr!(
            "Utiliser tous mes écrans en plein écran",
            "Use all my monitors in full screen"
        ),
    );
    item(
        &mut t,
        BS_GROUPBOX,
        [7, 160, 286, 42],
        0xFFFF,
        BUTTON,
        tr!("Périphériques", "Devices"),
    );
    item(
        &mut t,
        check,
        [15, 173, 200, 10],
        ID_PRINTERS,
        BUTTON,
        tr!("Imprimantes", "Printers"),
    );
    item(
        &mut t,
        check,
        [15, 187, 200, 10],
        ID_USB,
        BUTTON,
        tr!("Périphériques USB", "USB devices"),
    );
    item(
        &mut t,
        0,
        [7, 208, 286, 18],
        0xFFFF,
        STATIC,
        tr!(
            "Les changements s'appliquent tout de suite, à la session en cours. Tous les \
         écrans : au prochain passage en plein écran.",
            "Changes apply right away, to the current session. All monitors: the next time it goes \
         full screen."
        ),
    );
    if server.is_some() {
        item(
            &mut t,
            WS_TABSTOP,
            [7, 237, 90, 14],
            ID_DEFAULTS,
            BUTTON,
            tr!("Valeurs par défaut", "Default values"),
        );
    }
    item(
        &mut t,
        WS_TABSTOP | crate::ask::BS_DEFPUSHBUTTON,
        [189, 237, 50, 14],
        IDOK.0 as u16,
        BUTTON,
        "OK",
    );
    item(
        &mut t,
        WS_TABSTOP,
        [243, 237, 50, 14],
        IDCANCEL.0 as u16,
        BUTTON,
        tr!("Annuler", "Cancel"),
    );
    t.0[at] = count;
    let template = t.build();
    let title = match server {
        Some(server) => trf!("Paramètres pour {server}", "Settings for {server}"),
        None => tr!("Paramètres de qdwc", "qdwc settings").to_string(),
    };
    let mut state = State {
        title: HSTRING::from(title),
        settings: load(server),
    };
    // SAFETY: a well-formed template; `state` outlives the modal dialog, its only user.
    let result = unsafe {
        DialogBoxIndirectParamW(
            None,
            template.as_ptr().cast::<DLGTEMPLATE>(),
            owner,
            Some(procedure),
            LPARAM(&mut state as *mut State as isize),
        )
    };
    if result != 1 {
        return None;
    }
    save(server, &state.settings);
    Some(state.settings)
}

/// Sends a message to a control of the dialog.
fn send(dialog: HWND, id: u16, message: u32, w: usize, l: isize) -> isize {
    // SAFETY: a control of our own dialog.
    unsafe { SendDlgItemMessageW(dialog, i32::from(id), message, WPARAM(w), LPARAM(l)) }.0
}

fn fill(dialog: HWND, settings: &Settings) {
    let combo = |id, choices: &[&str], chosen: usize| {
        send(dialog, id, CB_RESETCONTENT, 0, 0);
        for choice in choices {
            let text = HSTRING::from(*choice);
            send(dialog, id, CB_ADDSTRING, 0, text.as_ptr() as isize);
        }
        send(dialog, id, CB_SETCURSEL, chosen, 0);
    };
    let check = |id, on: bool| {
        send(dialog, id, BM_SETCHECK, usize::from(on), 0);
    };
    check(ID_CAMERAS, settings.cameras);
    check(ID_SPEAKERS, settings.speakers);
    check(ID_MICROPHONE, settings.microphone);
    let clipboard = [
        tr!("Désactivé", "Off"),
        tr!("Texte et images", "Text and images"),
        tr!("Texte, images et fichiers", "Text, images and files"),
    ];
    combo(ID_CLIPBOARD, &clipboard, settings.clipboard as usize);
    let keys = [
        tr!("Uniquement en mode plein écran", "Only in full screen"),
        tr!("Toujours", "Always"),
        tr!("Jamais", "Never"),
    ];
    combo(ID_KEYS, &keys, settings.windows_keys as usize);
    check(ID_MONITORS, settings.all_monitors);
    check(ID_PRINTERS, settings.printers);
    check(ID_USB, settings.usb);
}

fn chosen(dialog: HWND) -> Settings {
    let checked = |id| send(dialog, id, BM_GETCHECK, 0, 0) == 1;
    let index = |id| send(dialog, id, CB_GETCURSEL, 0, 0).max(0) as u32;
    Settings {
        cameras: checked(ID_CAMERAS),
        speakers: checked(ID_SPEAKERS),
        microphone: checked(ID_MICROPHONE),
        all_monitors: checked(ID_MONITORS),
        printers: checked(ID_PRINTERS),
        usb: checked(ID_USB),
        ..Settings::default()
    }
    .with([
        None,
        None,
        None,
        Some(index(ID_CLIPBOARD)),
        Some(index(ID_KEYS)),
        None,
        None,
        None,
    ])
}

unsafe extern "system" fn procedure(dialog: HWND, message: u32, w: WPARAM, l: LPARAM) -> isize {
    // SAFETY: the state is the one `show` gave, alive while the dialog is.
    unsafe {
        match message {
            WM_INITDIALOG => {
                SetWindowLongPtrW(dialog, GWLP_USERDATA, l.0);
                let state = &*(l.0 as *const State);
                let _ = SetWindowTextW(dialog, &state.title);
                fill(dialog, &state.settings);
                1
            }
            WM_COMMAND => {
                let id = (w.0 & 0xFFFF) as i32;
                let state = GetWindowLongPtrW(dialog, GWLP_USERDATA) as *mut State;
                if id == IDOK.0 {
                    if let Some(state) = state.as_mut() {
                        state.settings = chosen(dialog);
                    }
                    let _ = EndDialog(dialog, 1);
                    1
                } else if id == IDCANCEL.0 {
                    let _ = EndDialog(dialog, 0);
                    1
                } else if id == i32::from(ID_DEFAULTS) {
                    fill(dialog, &load(None));
                    1
                } else {
                    0
                }
            }
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_s_settings_are_the_defaults_it_does_not_change() {
        let defaults = Settings {
            cameras: false,
            usb: false,
            ..Settings::default()
        };
        let server = defaults.with([None, None, None, Some(1), None, None, Some(0), None]);
        assert!(!server.cameras);
        assert_eq!(server.clipboard, Clipboard::Text);
        assert!(!server.printers);
        assert!(!server.usb);
        // What is kept reads back the same.
        let values = server.values().map(Some);
        assert_eq!(Settings::default().with(values), server);
        // A value it does not know leaves the setting as it was.
        assert_eq!(
            Settings::default()
                .with([None, None, None, Some(9), Some(9), None, None, None])
                .clipboard,
            Clipboard::Off
        );
    }

    #[test]
    fn the_clipboard_carries_what_it_is_set_to() {
        use qdwc_core::clipboard::mime;
        let with = |clipboard| Settings {
            clipboard,
            ..Settings::default()
        };
        assert!(!with(Clipboard::Off).carries(mime::TEXT));
        assert!(with(Clipboard::Text).carries(mime::TEXT));
        assert!(with(Clipboard::Text).carries(mime::PNG));
        assert!(!with(Clipboard::Text).carries(mime::FILES));
        assert!(with(Clipboard::Files).carries(mime::FILES));
    }
}
