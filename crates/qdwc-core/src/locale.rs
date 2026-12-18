// SPDX-License-Identifier: GPL-3.0-only

//! The language of the texts shown to the user: French, or English for everyone else. The
//! session host sets it once, from the system's. Each text is written in both languages where
//! it is used, so that neither can be forgotten. Logs and errors stay in English.

use std::sync::atomic::{AtomicBool, Ordering};

static FRENCH: AtomicBool = AtomicBool::new(false);

/// Shows the texts in French, or in English.
pub fn set_french(french: bool) {
    FRENCH.store(french, Ordering::Relaxed);
}

/// Whether the texts are in French.
pub fn french() -> bool {
    FRENCH.load(Ordering::Relaxed)
}

/// A number written with a decimal point, as the language writes it: "0,5" in French.
pub fn decimal(number: String) -> String {
    if french() {
        number.replace('.', ",")
    } else {
        number
    }
}

/// A text in the user's language: `tr!("Annuler", "Cancel")`.
#[macro_export]
macro_rules! tr {
    ($fr:literal, $en:literal $(,)?) => {
        if $crate::locale::french() { $fr } else { $en }
    };
}

/// `format!` in the user's language: the French format, the English one, then the arguments,
/// which both use.
#[macro_export]
macro_rules! trf {
    ($fr:literal, $en:literal $(, $($args:tt)*)?) => {
        if $crate::locale::french() {
            format!($fr $(, $($args)*)?)
        } else {
            format!($en $(, $($args)*)?)
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_follow_the_language() {
        let host = "vm";
        assert_eq!(tr!("Annuler", "Cancel"), "Cancel");
        assert_eq!(decimal("0.5".into()), "0.5");
        set_french(true);
        assert_eq!(tr!("Annuler", "Cancel"), "Annuler");
        assert_eq!(
            trf!("{} sur {host}", "{} on {host}", 1 + 1),
            "2 sur vm".to_string()
        );
        assert_eq!(decimal("0.5".into()), "0,5");
        set_french(false);
        assert_eq!(trf!("{} sur {host}", "{} on {host}", 2), "2 on vm");
    }
}
