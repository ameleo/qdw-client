// SPDX-License-Identifier: GPL-3.0-only

//! A line of text asked of the user: a small modal dialog, its template built in memory (the
//! session has no resources), a prompt, an edit box, OK and Cancel.

use qdwc_core::tr;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DLGTEMPLATE, DialogBoxIndirectParamW, EndDialog, GWLP_USERDATA, GetDlgItemTextW,
    GetWindowLongPtrW, IDCANCEL, IDOK, SetDlgItemTextW, SetWindowLongPtrW, SetWindowTextW,
    WM_COMMAND, WM_INITDIALOG,
};
use windows::core::HSTRING;

const ID_EDIT: u16 = 100;
const ID_PROMPT: u16 = 101;

// Styles, as the dialog template takes them.
pub(crate) const WS_POPUP: u32 = 0x8000_0000;
pub(crate) const WS_CHILD: u32 = 0x4000_0000;
pub(crate) const WS_VISIBLE: u32 = 0x1000_0000;
pub(crate) const WS_CAPTION: u32 = 0x00C0_0000;
pub(crate) const WS_SYSMENU: u32 = 0x0008_0000;
pub(crate) const WS_TABSTOP: u32 = 0x0001_0000;
pub(crate) const WS_BORDER: u32 = 0x0080_0000;
pub(crate) const DS_SETFONT: u32 = 0x40;
pub(crate) const DS_MODALFRAME: u32 = 0x80;
pub(crate) const DS_CENTER: u32 = 0x800;
const ES_AUTOHSCROLL: u32 = 0x80;
pub(crate) const BS_DEFPUSHBUTTON: u32 = 0x1;
// Predefined window classes, by atom.
pub(crate) const BUTTON: u16 = 0x0080;
pub(crate) const EDIT: u16 = 0x0081;
pub(crate) const STATIC: u16 = 0x0082;

/// A dialog template, DWORD-aligned as Windows wants it.
#[derive(Default)]
pub(crate) struct Template(pub(crate) Vec<u16>);

impl Template {
    pub(crate) fn u32(&mut self, value: u32) {
        self.0.push(value as u16);
        self.0.push((value >> 16) as u16);
    }

    pub(crate) fn text(&mut self, text: &str) {
        self.0.extend(text.encode_utf16());
        self.0.push(0);
    }

    fn align(&mut self) {
        if !self.0.len().is_multiple_of(2) {
            self.0.push(0);
        }
    }

    /// A control: its style, place and size (in dialog units), id, class and text.
    pub(crate) fn item(&mut self, style: u32, at: [i16; 4], id: u16, class: u16, text: &str) {
        self.align();
        self.u32(WS_CHILD | WS_VISIBLE | style);
        self.u32(0);
        self.0.extend(at.map(|v| v as u16));
        self.0.push(id);
        self.0.extend([0xFFFF, class]);
        self.text(text);
        // No creation data.
        self.0.push(0);
    }

    /// The bytes, in a DWORD-aligned buffer.
    pub(crate) fn build(mut self) -> Vec<u32> {
        self.align();
        self.0
            .chunks(2)
            .map(|pair| u32::from(pair[0]) | (u32::from(pair[1]) << 16))
            .collect()
    }
}

struct State {
    title: HSTRING,
    prompt: HSTRING,
    text: String,
}

/// Asks the user for a line of text, `initial` at first; `None` when they cancel.
pub fn ask(owner: HWND, title: &str, prompt: &str, ok: &str, initial: &str) -> Option<String> {
    let mut template = Template::default();
    template.u32(WS_POPUP | WS_CAPTION | WS_SYSMENU | DS_MODALFRAME | DS_CENTER | DS_SETFONT);
    template.u32(0);
    // Its controls, then place and size.
    template.0.push(4);
    template.0.extend([0, 0, 250, 74].map(|v: i16| v as u16));
    // No menu, the default class; its title is set when it opens.
    template.0.extend([0, 0]);
    template.text("");
    template.0.push(9);
    template.text("Segoe UI");
    // The edit box first: the focus goes to the first control that takes it.
    template.item(
        WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL,
        [7, 30, 236, 14],
        ID_EDIT,
        EDIT,
        "",
    );
    template.item(0, [7, 7, 236, 20], ID_PROMPT, STATIC, "");
    template.item(
        WS_TABSTOP | BS_DEFPUSHBUTTON,
        [139, 53, 50, 14],
        IDOK.0 as u16,
        BUTTON,
        ok,
    );
    template.item(
        WS_TABSTOP,
        [193, 53, 50, 14],
        IDCANCEL.0 as u16,
        BUTTON,
        tr!("Annuler", "Cancel"),
    );
    let template = template.build();
    let mut state = State {
        title: HSTRING::from(title),
        prompt: HSTRING::from(prompt),
        text: initial.to_owned(),
    };
    // SAFETY: a well-formed template; `state` outlives the modal dialog, which is its only user.
    let result = unsafe {
        DialogBoxIndirectParamW(
            None,
            template.as_ptr().cast::<DLGTEMPLATE>(),
            Some(owner),
            Some(procedure),
            LPARAM(&mut state as *mut State as isize),
        )
    };
    (result == 1).then_some(state.text)
}

unsafe extern "system" fn procedure(dialog: HWND, message: u32, w: WPARAM, l: LPARAM) -> isize {
    // SAFETY: the state is the one `ask` gave, alive while the dialog is.
    unsafe {
        match message {
            WM_INITDIALOG => {
                SetWindowLongPtrW(dialog, GWLP_USERDATA, l.0);
                let state = &*(l.0 as *const State);
                let _ = SetWindowTextW(dialog, &state.title);
                let _ = SetDlgItemTextW(dialog, i32::from(ID_PROMPT), &state.prompt);
                let _ = SetDlgItemTextW(dialog, i32::from(ID_EDIT), &HSTRING::from(&state.text));
                1
            }
            WM_COMMAND => {
                let id = (w.0 & 0xFFFF) as i32;
                if id == IDOK.0 {
                    let state = GetWindowLongPtrW(dialog, GWLP_USERDATA) as *mut State;
                    let mut text = [0u16; 512];
                    let len = GetDlgItemTextW(dialog, i32::from(ID_EDIT), &mut text) as usize;
                    if let Some(state) = state.as_mut() {
                        state.text = String::from_utf16_lossy(&text[..len]);
                    }
                    let _ = EndDialog(dialog, 1);
                    1
                } else if id == IDCANCEL.0 {
                    let _ = EndDialog(dialog, 0);
                    1
                } else {
                    0
                }
            }
            _ => 0,
        }
    }
}
