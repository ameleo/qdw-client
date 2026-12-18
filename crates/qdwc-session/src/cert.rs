// SPDX-License-Identifier: GPL-3.0-only

//! The server's certificate is not trusted by the system: ask the user, as mstsc does, and
//! remember the answer. Native task dialog, Windows' own certificate viewer, and accepted
//! certificates pinned per server in the user's registry.

use crate::language::trw;
use qdwc_core::{tr, trf};
use std::ffi::c_void;
use std::sync::Mutex;

use qdwc_core::tls::{Fingerprint, UntrustedCertificate, fingerprint_text};
use windows::Win32::Foundation::{FILETIME, HWND, LPARAM, S_FALSE, S_OK, SYSTEMTIME, WPARAM};
use windows::Win32::Security::Cryptography::UI::CryptUIDlgViewContext;
use windows::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_NAME_ISSUER_FLAG, CERT_NAME_SIMPLE_DISPLAY_TYPE,
    CertCreateCertificateContext, CertFreeCertificateContext, CertGetNameStringW,
    PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::System::Time::FileTimeToSystemTime;
use windows::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOG_NOTIFICATIONS, TASKDIALOGCONFIG, TD_WARNING_ICON,
    TDCBF_NO_BUTTON, TDCBF_YES_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_EXPAND_FOOTER_AREA,
    TDN_BUTTON_CLICKED, TDN_CREATED, TaskDialogIndirect,
};
use windows::Win32::UI::WindowsAndMessaging::{IDNO, IDYES};
use windows::core::{BOOL, HRESULT, HSTRING, PCWSTR, w};

const KEY: PCWSTR = w!("Software\\Ameleo\\qdwc\\Certificates");
const VIEW_BUTTON: i32 = 100;
/// `CERT_STORE_CERTIFICATE_CONTEXT`: the context type CryptUIDlgViewContext shows.
const CERTIFICATE_CONTEXT: u32 = 1;

/// The certificate pinned for `server` ("host:port"), if the user chose not to be asked again.
pub fn pinned(server: &str) -> Option<Fingerprint> {
    let mut buffer = [0u16; 128];
    let mut size = (buffer.len() * 2) as u32;
    let name = HSTRING::from(server);
    // SAFETY: the buffer is `size` bytes long.
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            KEY,
            &name,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if read.is_err() {
        return None;
    }
    let text = String::from_utf16_lossy(&buffer[..(size as usize / 2).saturating_sub(1)]);
    let bytes: Vec<u8> = text
        .split(':')
        .filter_map(|h| u8::from_str_radix(h, 16).ok())
        .collect();
    bytes.try_into().ok()
}

fn remember(server: &str, fingerprint: &Fingerprint) {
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
        let text: Vec<u16> = fingerprint_text(fingerprint)
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let bytes = std::slice::from_raw_parts(text.as_ptr().cast::<u8>(), text.len() * 2);
        let _ = RegSetValueExW(key, &HSTRING::from(server), None, REG_SZ, Some(bytes));
        let _ = RegCloseKey(key);
    }
}

/// A certificate decoded by Windows, freed on drop.
struct Certificate(*mut CERT_CONTEXT);

impl Certificate {
    fn new(der: &[u8]) -> Option<Self> {
        // SAFETY: Windows copies the encoding into the context it returns.
        let context =
            unsafe { CertCreateCertificateContext(X509_ASN_ENCODING | PKCS_7_ASN_ENCODING, der) };
        (!context.is_null()).then_some(Self(context))
    }

    fn name(&self, issuer: bool) -> String {
        let flags = if issuer { CERT_NAME_ISSUER_FLAG } else { 0 };
        let mut buffer = [0u16; 256];
        // SAFETY: a valid context and a buffer of the given length.
        let n = unsafe {
            CertGetNameStringW(
                self.0,
                CERT_NAME_SIMPLE_DISPLAY_TYPE,
                flags,
                None,
                Some(&mut buffer),
            )
        };
        String::from_utf16_lossy(&buffer[..(n as usize).saturating_sub(1)])
    }

    /// Validity dates: day/month/year in French, year-month-day in English, where the other
    /// orders depend on the country.
    fn validity(&self) -> (String, String) {
        let date = |ft: FILETIME| {
            let mut st = SYSTEMTIME::default();
            // SAFETY: plain conversion between two structures.
            if unsafe { FileTimeToSystemTime(&ft, &mut st) }.is_ok() {
                let (day, month, year) = (st.wDay, st.wMonth, st.wYear);
                trf!("{day:02}/{month:02}/{year}", "{year}-{month:02}-{day:02}")
            } else {
                "?".into()
            }
        };
        // SAFETY: the context and its certificate info live as long as `self`.
        let info = unsafe { &*(*self.0).pCertInfo };
        (date(info.NotBefore), date(info.NotAfter))
    }
}

impl Drop for Certificate {
    fn drop(&mut self) {
        // SAFETY: the context created in `new`.
        let _ = unsafe { CertFreeCertificateContext(Some(self.0)) };
    }
}

/// The certificate shown by the "View certificate" button.
static SHOWN: Mutex<Option<Vec<u8>>> = Mutex::new(None);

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
    }
    if notification == TDN_BUTTON_CLICKED && wparam.0 as i32 == VIEW_BUTTON {
        let der = SHOWN.lock().unwrap().clone();
        if let Some(certificate) = der.as_deref().and_then(Certificate::new) {
            // SAFETY: Windows' own certificate viewer, modal to the task dialog.
            unsafe {
                let _ = CryptUIDlgViewContext(
                    CERTIFICATE_CONTEXT,
                    certificate.0 as *const c_void,
                    Some(dialog),
                    trw!("Certificat du serveur", "Server certificate"),
                    0,
                    std::ptr::null(),
                );
            }
        }
        // Viewing is not an answer: keep the dialog open.
        return S_FALSE;
    }
    S_OK
}

/// Why the system refused the certificate, in words.
fn reason_text(reason: &str) -> String {
    if reason.contains("UnknownIssuer") {
        tr!(
            "Le certificat n'a pas été émis par une autorité de certification approuvée \
         (certificat autosigné ou autorité inconnue de ce poste).",
            "The certificate was not issued by a trusted certification authority (a self-signed \
         certificate, or an authority this computer does not know)."
        )
        .into()
    } else if reason.contains("Expired") {
        tr!("Le certificat a expiré.", "The certificate has expired.").into()
    } else if reason.contains("NotValidForName") {
        tr!(
            "Le nom du certificat ne correspond pas au nom de l'ordinateur distant.",
            "The name on the certificate does not match the name of the remote computer."
        )
        .into()
    } else {
        trf!(
            "Le certificat a été refusé : {reason}.",
            "The certificate was refused: {reason}."
        )
    }
}

/// Asks whether to connect despite `untrusted`. If the user accepts and ticks "don't ask
/// again", the certificate is pinned for `server` ("host:port"). Returns whether to connect.
pub fn ask(owner: HWND, host: &str, server: &str, untrusted: &UntrustedCertificate) -> bool {
    let certificate = Certificate::new(&untrusted.der);
    let (subject, issuer, (from, until)) = match &certificate {
        Some(c) => (c.name(false), c.name(true), c.validity()),
        None => ("?".into(), "?".into(), ("?".into(), "?".into())),
    };
    drop(certificate);
    *SHOWN.lock().unwrap() = Some(untrusted.der.clone());

    let title = HSTRING::from(trf!("Connexion à {host}", "Connection to {host}"));
    let content = HSTRING::from(trf!(
        "L'ordinateur distant n'a pas pu être authentifié en raison de problèmes avec son \
         certificat de sécurité. Il peut être dangereux de continuer.\n\n\
         Nom du certificat : {subject}\n\
         Erreur : {}",
        "The remote computer could not be authenticated due to problems with its security \
         certificate. It may be unsafe to proceed.\n\n\
         Name on the certificate: {subject}\n\
         Error: {}",
        reason_text(&untrusted.reason)
    ));
    let details = HSTRING::from(trf!(
        "Émis par : {issuer}\n\
         Valide du {from} au {until}\n\
         Empreinte SHA-256 :\n{}",
        "Issued by: {issuer}\n\
         Valid from {from} to {until}\n\
         SHA-256 fingerprint:\n\
         {}",
        fingerprint_text(&untrusted.fingerprint)
    ));
    let view = HSTRING::from(tr!("Afficher le certificat", "View certificate"));
    let buttons = [TASKDIALOG_BUTTON {
        nButtonID: VIEW_BUTTON,
        pszButtonText: PCWSTR(view.as_ptr()),
    }];
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: owner,
        dwFlags: TDF_EXPAND_FOOTER_AREA | TDF_ALLOW_DIALOG_CANCELLATION,
        dwCommonButtons: TDCBF_YES_BUTTON | TDCBF_NO_BUTTON,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        pszMainInstruction: trw!(
            "L'identité de l'ordinateur distant ne peut pas être vérifiée. Voulez-vous vous connecter quand même ?",
            "The identity of the remote computer cannot be verified. Do you want to connect anyway?"
        ),
        pszContent: PCWSTR(content.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: IDNO.0,
        pszVerificationText: trw!(
            "Ne plus me demander pour les connexions à cet ordinateur",
            "Don't ask me again for connections to this computer"
        ),
        pszExpandedInformation: PCWSTR(details.as_ptr()),
        pszCollapsedControlText: trw!("Voir les détails", "Show details"),
        pszExpandedControlText: trw!("Masquer les détails", "Hide details"),
        pfCallback: Some(callback),
        Anonymous1: windows::Win32::UI::Controls::TASKDIALOGCONFIG_0 {
            pszMainIcon: TD_WARNING_ICON,
        },
        ..Default::default()
    };
    let (mut pressed, mut remember_it) = (0, BOOL(0));
    // SAFETY: every string and the button array outlive the modal call.
    let shown =
        unsafe { TaskDialogIndirect(&config, Some(&mut pressed), None, Some(&mut remember_it)) };
    let accepted = shown.is_ok() && pressed == IDYES.0;
    if accepted && remember_it.as_bool() {
        remember(server, &untrusted.fingerprint);
    }
    accepted
}
