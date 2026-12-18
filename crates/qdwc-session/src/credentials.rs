// SPDX-License-Identifier: GPL-3.0-only

//! The server's user and password, as mstsc asks for them: Windows' own credentials window,
//! with "Remember me", the remembered ones kept in the Credential Manager (a generic
//! credential per server, the password encrypted for the Windows user by the system).

use qdwc_core::trf;
use std::ffi::c_void;

use qdwc_core::signalling::{Account, Login};
use windows::Win32::Foundation::HWND;
use windows::Win32::Security::Credentials::{
    CRED_FLAGS, CRED_PACK_GENERIC_CREDENTIALS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    CREDENTIALW, CREDUI_INFOW, CREDUIWIN_CHECKBOX, CREDUIWIN_GENERIC, CredDeleteW, CredFree,
    CredPackAuthenticationBufferW, CredReadW, CredUIPromptForWindowsCredentialsW,
    CredUnPackAuthenticationBufferW, CredWriteW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR};

/// The Credential Manager's name for the account of `server` (host:port).
fn target(server: &str) -> HSTRING {
    HSTRING::from(format!("qdwc/{server}"))
}

/// The Credential Manager's name for the broker refresh token of `origin` (https://host[:port]).
fn token_target(origin: &str) -> HSTRING {
    HSTRING::from(format!("qdwc-broker/{origin}"))
}

/// The broker's refresh token remembered for `origin`, if any.
pub fn remembered_token(origin: &str) -> Option<String> {
    read(&token_target(origin))
        .map(|a| a.password)
        .filter(|t| !t.is_empty())
}

/// Remembers the broker's refresh token for `origin`, in place of the one before: the broker
/// takes each one once.
pub fn remember_token(origin: &str, token: &str) {
    write(
        &token_target(origin),
        origin,
        &Account {
            user: String::new(),
            password: token.to_string(),
        },
    );
}

/// Forgets the broker's refresh token for `origin`: the broker no longer takes it.
pub fn forget_token(origin: &str) {
    // SAFETY: a plain call; nothing remembered is not an error worth telling.
    let _ = unsafe { CredDeleteW(&token_target(origin), CRED_TYPE_GENERIC, None) };
}

/// The account remembered for `server`, if any.
pub fn remembered(server: &str) -> Option<Account> {
    read(&target(server))
}

/// The account in the generic credential `target`, if any.
fn read(target: &HSTRING) -> Option<Account> {
    let mut credential: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: CredReadW fills `credential` on success, freed with CredFree once read; its
    // blob, when not null, is CredentialBlobSize bytes inside the same allocation.
    unsafe {
        CredReadW(target, CRED_TYPE_GENERIC, None, &mut credential).ok()?;
        let read = &*credential;
        // A credential written with an empty user name comes back with none at all (null).
        let user = if read.UserName.is_null() {
            String::new()
        } else {
            read.UserName.to_string().unwrap_or_default()
        };
        // An empty password is remembered with no blob at all: CredentialBlob is then null,
        // which a slice may not be even when empty. Read as bytes, the blob needs no alignment.
        let password = if read.CredentialBlob.is_null() || read.CredentialBlobSize == 0 {
            String::new()
        } else {
            password_of(std::slice::from_raw_parts(
                read.CredentialBlob,
                read.CredentialBlobSize as usize,
            ))
        };
        CredFree(credential as *const c_void);
        Some(Account { user, password })
    }
}

/// The password in a remembered blob: UTF-16, little-endian, as `remember` writes it.
fn password_of(blob: &[u8]) -> String {
    let (units, _) = blob.as_chunks::<2>();
    let units: Vec<u16> = units.iter().map(|&unit| u16::from_le_bytes(unit)).collect();
    String::from_utf16_lossy(&units)
}

/// Remembers `account` for `server`, in place of the one before.
fn remember(server: &str, account: &Account) {
    write(&target(server), server, account);
}

/// Writes `account` to the generic credential `target`, for `server` (named in the log).
fn write(target: &HSTRING, server: &str, account: &Account) {
    let user = HSTRING::from(account.user.as_str());
    let blob: Vec<u16> = account.password.encode_utf16().collect();
    let credential = CREDENTIALW {
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_ptr() as *mut u16),
        CredentialBlobSize: (blob.len() * 2) as u32,
        CredentialBlob: blob.as_ptr() as *mut u8,
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: PWSTR(user.as_ptr() as *mut u16),
        ..Default::default()
    };
    // SAFETY: the strings and the blob outlive the call, which copies them.
    if let Err(e) = unsafe { CredWriteW(&credential, 0) } {
        log::warn!("cannot remember the account of {server}: {e}");
    }
}

/// Forgets the account remembered for `server`: the server refused it.
pub fn forget(server: &str) {
    // SAFETY: a plain call; nothing remembered is not an error worth telling.
    let _ = unsafe { CredDeleteW(&target(server), CRED_TYPE_GENERIC, None) };
}

/// Asks the user for the user and password of `host` (`server` its host:port), as mstsc does,
/// over the `session` window: `login` says why, `previous` fills the user in. `None` when the
/// user cancels.
pub fn ask(
    host: &str,
    server: &str,
    login: Login,
    previous: Option<&Account>,
    session: HWND,
) -> Option<Account> {
    let caption = HSTRING::from(trf!("Connexion à {host}", "Connection to {host}"));
    let message = HSTRING::from(match login {
        Login::Required => trf!(
            "Entrez vos informations d'identification pour {host}.",
            "Enter your credentials for {host}."
        ),
        Login::Wrong => trf!(
            "Le nom d'utilisateur ou le mot de passe est incorrect. Entrez à nouveau vos informations d'identification pour {host}.",
            "The user name or password is incorrect. Enter your credentials for {host} again."
        ),
    });
    // Windows' credentials window centres itself over its parent: the session window once it
    // shows (asked again while reconnecting), modal to it. Before, an invisible one over the
    // whole screen of the session puts it in the middle, as mstsc's.
    let anchor = if crate::centre::shown(session) {
        None
    } else {
        crate::centre::Anchor::new(session)
    };
    let info = CREDUI_INFOW {
        cbSize: size_of::<CREDUI_INFOW>() as u32,
        hwndParent: anchor.as_ref().map_or(session, |a| a.window()),
        pszMessageText: PCWSTR(message.as_ptr()),
        pszCaptionText: PCWSTR(caption.as_ptr()),
        ..Default::default()
    };
    // The user given before, filled in: only the password to type again.
    let filled = previous.map(|p| pack(&p.user)).unwrap_or_default();
    let mut package = 0u32;
    let mut out: *mut c_void = std::ptr::null_mut();
    let mut out_size = 0u32;
    let mut save = BOOL(previous.is_some_and(|_| remembered(server).is_some()) as i32);
    // SAFETY: the strings and `filled` outlive the modal call; `out` is ours to free.
    let status = unsafe {
        CredUIPromptForWindowsCredentialsW(
            Some(&info),
            0,
            &mut package,
            (!filled.is_empty()).then_some(filled.as_ptr() as *const c_void),
            filled.len() as u32,
            &mut out,
            &mut out_size,
            Some(&mut save),
            CREDUIWIN_GENERIC | CREDUIWIN_CHECKBOX,
        )
    };
    if status != 0 {
        // ERROR_CANCELLED, or the window could not show.
        if status != windows::Win32::Foundation::ERROR_CANCELLED.0 {
            log::warn!("the credentials window failed: {status}");
        }
        return None;
    }
    let account = unpack(out, out_size);
    // SAFETY: the buffer the call gave, wiped (it holds the password) then freed.
    unsafe {
        std::ptr::write_bytes(out as *mut u8, 0, out_size as usize);
        CoTaskMemFree(Some(out));
    }
    let account = account?;
    if save.as_bool() {
        remember(server, &account);
    } else {
        forget(server);
    }
    Some(account)
}

/// A credentials buffer with `user` and no password, to fill the window in.
fn pack(user: &str) -> Vec<u8> {
    let user = HSTRING::from(user);
    let mut size = 0u32;
    // SAFETY: the first call sizes the buffer, the second fills it.
    unsafe {
        let _ = CredPackAuthenticationBufferW(
            CRED_PACK_GENERIC_CREDENTIALS,
            &user,
            windows::core::w!(""),
            None,
            &mut size,
        );
        let mut buffer = vec![0u8; size as usize];
        match CredPackAuthenticationBufferW(
            CRED_PACK_GENERIC_CREDENTIALS,
            &user,
            windows::core::w!(""),
            Some(buffer.as_mut_ptr()),
            &mut size,
        ) {
            Ok(()) => buffer,
            Err(_) => Vec::new(),
        }
    }
}

/// The user and password in the buffer the credentials window gave.
fn unpack(buffer: *const c_void, size: u32) -> Option<Account> {
    let mut user = vec![0u16; 514];
    let mut password = vec![0u16; 514];
    let (mut user_len, mut password_len) = (user.len() as u32, password.len() as u32);
    // SAFETY: the buffers and their lengths match; the call writes within them.
    let unpacked = unsafe {
        CredUnPackAuthenticationBufferW(
            CRED_PACK_GENERIC_CREDENTIALS,
            buffer,
            size,
            Some(PWSTR(user.as_mut_ptr())),
            &mut user_len,
            None,
            None,
            Some(PWSTR(password.as_mut_ptr())),
            &mut password_len,
        )
    };
    let text = |chars: &[u16], len: u32| {
        let chars = &chars[..(len as usize).min(chars.len())];
        let end = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
        String::from_utf16_lossy(&chars[..end])
    };
    let account = match unpacked {
        Ok(()) => Some(Account {
            user: text(&user, user_len),
            password: text(&password, password_len),
        }),
        Err(e) => {
            log::warn!("unreadable credentials: {e}");
            None
        }
    };
    password.fill(0);
    account
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remembered_password_is_read_back() {
        let blob: Vec<u8> = "mot de passe é€"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(password_of(&blob), "mot de passe é€");
        assert_eq!(password_of(&[]), "");
        // An odd byte cannot be a UTF-16 unit: left out.
        assert_eq!(password_of(&[b'a', 0, b'b']), "a");
    }

    /// A refresh token is kept without a user name, which the Credential Manager gives back
    /// as none at all: read, replaced and forgotten all the same.
    #[test]
    fn a_broker_token_is_remembered_replaced_and_forgotten() {
        let origin = format!("https://qdwc-test-{}.invalid", std::process::id());
        assert_eq!(remembered_token(&origin), None);
        remember_token(&origin, "first-token");
        assert_eq!(remembered_token(&origin).as_deref(), Some("first-token"));
        remember_token(&origin, "second-token");
        assert_eq!(remembered_token(&origin).as_deref(), Some("second-token"));
        forget_token(&origin);
        assert_eq!(remembered_token(&origin), None);
    }
}
