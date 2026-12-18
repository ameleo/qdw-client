// SPDX-License-Identifier: GPL-3.0-only

//! The client's `qdwc://` links on Windows: the scheme registered for the user, so that the
//! broker's portal, or a server's page, opens a desktop in the client, and the user's word,
//! once per broker or server, that a link may connect to it (any web page can open a link).

use anyhow::{Context, Result};
use qdwc_core::link::{Link, SCHEME, Through};
use qdwc_core::{tr, trf};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_RT_REG_DWORD, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND, MB_YESNO, MessageBoxW,
};
use windows::core::{HSTRING, w};

/// The brokers the user let links connect to, one value per origin.
const BROKERS: &str = "Software\\Ameleo\\qdwc\\Brokers";

/// The servers the user let links connect to directly, one value per origin.
const SERVERS: &str = "Software\\Ameleo\\qdwc\\Servers";

/// Where the user's word for the link's broker or server is kept.
fn trust_key(link: &Link) -> &'static str {
    match link.through {
        Through::Broker => BROKERS,
        Through::Server => SERVERS,
    }
}

/// The scheme's key among the user's classes.
fn scheme_key() -> String {
    format!("Software\\Classes\\{SCHEME}")
}

/// Opens or creates `path` under HKCU; the caller closes it.
fn create(path: &str) -> Result<HKEY> {
    let mut key = HKEY::default();
    // SAFETY: a key under HKCU, returned to the caller to close.
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            None,
            &mut key,
            None,
        )
        .ok()
        .with_context(|| format!("cannot open HKCU\\{path}"))?;
    }
    Ok(key)
}

/// Sets the string `value` (the key's default when `name` is empty) of the key at `path`.
fn set_string(path: &str, name: &str, value: &str) -> Result<()> {
    let key = create(path)?;
    let text: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    // SAFETY: an open key, closed right after; the data is `text`, read as bytes.
    let result = unsafe {
        let bytes = std::slice::from_raw_parts(text.as_ptr().cast::<u8>(), text.len() * 2);
        let result = RegSetValueExW(key, &HSTRING::from(name), None, REG_SZ, Some(bytes));
        let _ = RegCloseKey(key);
        result
    };
    result
        .ok()
        .with_context(|| format!("cannot write HKCU\\{path}"))
}

/// Registers the `qdwc:` scheme for the user, to open with this executable.
pub fn register() -> Result<()> {
    let exe = std::env::current_exe().context("no path to this executable")?;
    let exe = exe.display().to_string();
    let root = scheme_key();
    set_string(&root, "", "URL:qdwc")?;
    set_string(&root, "URL Protocol", "")?;
    set_string(&format!("{root}\\DefaultIcon"), "", &format!("\"{exe}\",0"))?;
    set_string(
        &format!("{root}\\shell\\open\\command"),
        "",
        &format!("\"{exe}\" \"%1\""),
    )?;
    // SAFETY: a plain notification with no item.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    Ok(())
}

/// Removes the user's registration of the `qdwc:` scheme.
pub fn unregister() -> Result<()> {
    // SAFETY: a plain call on a key under HKCU.
    let result = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(scheme_key())) };
    if result != ERROR_SUCCESS && result != ERROR_FILE_NOT_FOUND {
        return result.ok().context("cannot remove the qdwc: scheme");
    }
    // SAFETY: a plain notification with no item.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    Ok(())
}

/// Whether the user let links connect to `origin`, a broker or server as `key` keeps them.
fn trusted(key: &str, origin: &str) -> bool {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the buffer is a u32 and `size` says so.
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(origin),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    read == ERROR_SUCCESS && value == 1
}

fn trust(key: &str, origin: &str) {
    let Ok(key) = create(key) else {
        return;
    };
    let one = 1u32.to_le_bytes();
    // SAFETY: an open key, closed right after.
    unsafe {
        let _ = RegSetValueExW(key, &HSTRING::from(origin), None, REG_DWORD, Some(&one));
        let _ = RegCloseKey(key);
    }
}

/// Whether the link may connect to its broker or server: one the user let links connect to
/// before, or does now. Asked before any connection, with No the default.
pub fn allowed(link: &Link) -> bool {
    let key = trust_key(link);
    if trusted(key, &link.origin) {
        return true;
    }
    let host = link
        .origin
        .split_once("://")
        .map_or(link.origin.as_str(), |(_, h)| h);
    let identify = match link.through {
        Through::Broker => tr!(
            "qui vous demandera peut-être de vous identifier",
            "which may ask you to sign in"
        ),
        Through::Server => tr!(
            "qui vous demandera votre nom d'utilisateur et votre mot de passe",
            "which will ask for your user name and password"
        ),
    };
    let text = trf!(
        "Un lien demande d'ouvrir un bureau à distance sur {host}.\n\n\
         Le client se connectera à {}, {identify}.\n\n\
         Ne continuez que si vous connaissez ce service. Faire confiance à {host} ?",
        "A link asks to open a remote desktop on {host}.\n\n\
         The client will connect to {}, {identify}.\n\n\
         Continue only if you know this service. Trust {host}?",
        link.origin
    );
    // SAFETY: plain strings that outlive the call; no owner window yet.
    let answer = unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            w!("qdwc"),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_SETFOREGROUND,
        )
    };
    let yes = answer == IDYES;
    if yes {
        trust(key, &link.origin);
    }
    yes
}
