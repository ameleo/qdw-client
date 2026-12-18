// SPDX-License-Identifier: GPL-3.0-only

//! The language of the interface: the first of the languages the user set in Windows that the
//! client has (see `qdwc_core::locale`).

use windows::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
use windows::core::PWSTR;

/// Takes the language Windows shows its own interface in, or the next the user prefers.
pub fn follow_windows() {
    qdwc_core::locale::choose(&preferred());
}

/// The user's display languages, the preferred one first: "fr-FR".
fn preferred() -> Vec<String> {
    let (mut count, mut size) = (0u32, 0u32);
    // SAFETY: without a buffer, the call says the size it needs.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, None, &mut size) }
        .is_err()
    {
        return Vec::new();
    }
    let mut names = vec![0u16; size as usize];
    let buffer = Some(PWSTR(names.as_mut_ptr()));
    // SAFETY: the buffer is `size` characters long.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buffer, &mut size) }
        .is_err()
    {
        return Vec::new();
    }
    // Each name ends with a zero, the list with another.
    names
        .split(|&c| c == 0)
        .filter(|name| !name.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_names_its_languages() {
        let names = preferred();
        assert!(!names.is_empty());
        assert!(names.iter().all(|n| n.is_ascii()), "{names:?}");
    }
}
