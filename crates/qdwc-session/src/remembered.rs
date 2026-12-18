// SPDX-License-Identifier: GPL-3.0-only

//! What the user chose to redirect always, under `HKCU\Software\Ameleo\qdwc\<kind>`: one string
//! value per choice, its name what tells the device or printer, its data a name for people.

use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegEnumValueW, RegOpenKeyExW, RegSetValueExW,
};
use windows::core::{HSTRING, PWSTR};

fn key_of(kind: &str) -> HSTRING {
    HSTRING::from(format!("Software\\Ameleo\\qdwc\\{kind}"))
}

/// The choices of `kind`: each value's name and data.
pub fn list(kind: &str) -> Vec<(String, String)> {
    let mut key = HKEY::default();
    // SAFETY: valid out-pointer; the key is closed below.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, &key_of(kind), None, KEY_READ, &mut key) }.is_err()
    {
        return Vec::new();
    }
    let mut values = Vec::new();
    for index in 0.. {
        let mut name = [0u16; 256];
        let mut name_len = name.len() as u32;
        let mut data = [0u8; 512];
        let mut data_len = data.len() as u32;
        // SAFETY: the buffers are as long as their lengths say.
        let read = unsafe {
            RegEnumValueW(
                key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if read.is_err() {
            break;
        }
        let text: Vec<u16> = data[..data_len as usize]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .take_while(|&c| c != 0)
            .collect();
        values.push((
            String::from_utf16_lossy(&name[..name_len as usize]),
            String::from_utf16_lossy(&text),
        ));
    }
    // SAFETY: opened above.
    let _ = unsafe { RegCloseKey(key) };
    values
}

/// Remembers the choice `name` of `kind`, with `data`, or forgets it.
pub fn set(kind: &str, name: &str, data: &str, on: bool) {
    let mut key = HKEY::default();
    // SAFETY: valid out-pointer; the key is closed below.
    let created = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &key_of(kind),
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
        log::warn!("{kind}: the choice is not remembered: {created:?}");
        return;
    }
    let value = HSTRING::from(name);
    // SAFETY: an open key; the data is NUL-terminated UTF-16.
    unsafe {
        if on {
            let data: Vec<u8> = data
                .encode_utf16()
                .chain(Some(0))
                .flat_map(u16::to_le_bytes)
                .collect();
            let _ = RegSetValueExW(key, &value, None, REG_SZ, Some(&data));
        } else {
            let _ = RegDeleteValueW(key, &value);
        }
        let _ = RegCloseKey(key);
    }
}
