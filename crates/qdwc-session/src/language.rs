// SPDX-License-Identifier: GPL-3.0-only

//! The language of the interface: Windows' display language if it is French, else English (see
//! `qdwc_core::locale`).

use windows::Win32::Globalization::GetUserDefaultUILanguage;

/// Takes the language Windows shows its own interface in.
pub fn follow_windows() {
    // SAFETY: a plain call.
    let language = unsafe { GetUserDefaultUILanguage() };
    qdwc_core::locale::set_french(is_french(language));
}

/// Whether a Windows language identifier is French, of any country: the primary language is
/// its ten low bits.
fn is_french(language: u16) -> bool {
    const LANG_FRENCH: u16 = 0x0C;
    language & 0x3FF == LANG_FRENCH
}

/// `w!` in the user's language: the French text, then the English one.
macro_rules! trw {
    ($fr:literal, $en:literal $(,)?) => {
        if qdwc_core::locale::french() {
            windows::core::w!($fr)
        } else {
            windows::core::w!($en)
        }
    };
}
pub(crate) use trw;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn french_of_any_country_is_french() {
        assert!(is_french(0x040C)); // France
        assert!(is_french(0x0C0C)); // Canada
        assert!(!is_french(0x0409)); // English
        assert!(!is_french(0x0407)); // German
    }
}
