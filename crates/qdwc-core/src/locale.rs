// SPDX-License-Identifier: GPL-3.0-only

//! The texts shown to the user, in their language. They are in `locales/<language>.json` at
//! the root of the repository, compiled in by `build.rs`: a language is one more file there.
//! English is the one shown when the user's is not there. Logs and errors stay in English.
//!
//! [`t!`](crate::t) gives a text. A key that does not exist, or the wrong variables, does not
//! compile.

use std::fmt::Display;
use std::sync::atomic::{AtomicUsize, Ordering};

include!(concat!(env!("OUT_DIR"), "/locales.rs"));

/// The index of the language shown; English, the first, until one is chosen.
static LANGUAGE: AtomicUsize = AtomicUsize::new(0);

/// The languages there are, English first.
pub fn languages() -> &'static [&'static str] {
    LANGUAGES
}

/// The code of the language shown, "en".
pub fn current() -> &'static str {
    LANGUAGES[LANGUAGE.load(Ordering::Relaxed)]
}

/// Shows the first of the `wanted` languages ("fr-FR", "en"…) there is, of any country, or
/// English. Whether there was one.
pub fn choose<S: AsRef<str>>(wanted: &[S]) -> bool {
    let found = wanted.iter().find_map(|wanted| find(wanted.as_ref()));
    LANGUAGE.store(found.unwrap_or(0), Ordering::Relaxed);
    found.is_some()
}

fn find(wanted: &str) -> Option<usize> {
    let primary = |code: &str| code.split('-').next().unwrap_or("").to_ascii_lowercase();
    LANGUAGES
        .iter()
        .position(|code| code.eq_ignore_ascii_case(wanted))
        .or_else(|| {
            LANGUAGES
                .iter()
                .position(|code| primary(code) == primary(wanted))
        })
}

/// A number written with a decimal point, as the language writes it: "0,5" in French.
pub fn decimal(number: String) -> String {
    number.replace('.', crate::t!("common.decimal_separator"))
}

/// The index of the text `key`, which takes the `given` variables; does not compile otherwise.
/// For [`t!`](crate::t).
#[doc(hidden)]
pub const fn index(key: &str, given: &[&str]) -> usize {
    let mut i = 0;
    while i < KEYS.len() {
        let (name, variables) = KEYS[i];
        if same(name, key) {
            assert!(
                variables.len() == given.len(),
                "the text takes other variables"
            );
            let mut v = 0;
            while v < variables.len() {
                assert!(
                    contains(given, variables[v]),
                    "the text takes other variables"
                );
                v += 1;
            }
            return i;
        }
        i += 1;
    }
    panic!("no such text in locales/en.json")
}

const fn contains(names: &[&str], name: &str) -> bool {
    let mut i = 0;
    while i < names.len() {
        if same(names[i], name) {
            return true;
        }
        i += 1;
    }
    false
}

const fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// The text at `index`, in the language shown. For [`t!`](crate::t).
#[doc(hidden)]
pub fn text(index: usize) -> &'static str {
    TEXTS[LANGUAGE.load(Ordering::Relaxed)][index]
}

/// `text` with its `{variables}` replaced; the values are taken as they are, braces included.
/// For [`t!`](crate::t).
#[doc(hidden)]
pub fn fill(text: &str, values: &[(&str, &dyn Display)]) -> String {
    let mut filled = String::new();
    let mut rest = text;
    while let Some((before, (name, after))) = rest
        .split_once('{')
        .and_then(|(before, after)| Some((before, after.split_once('}')?)))
    {
        filled.push_str(before);
        if let Some((_, value)) = values.iter().find(|(n, _)| *n == name) {
            filled.push_str(&value.to_string());
        }
        rest = after;
    }
    filled.push_str(rest);
    filled
}

/// A text in the user's language: `t!("common.cancel")`, a `&'static str`; with variables, a
/// `String`: `t!("settings.title", server)`, `t!("session.attempt", attempt = n, text)`.
#[macro_export]
macro_rules! t {
    // A named constant: `cargo check` evaluates it, not an inline one.
    ($key:literal $(,)?) => {{
        const INDEX: usize = $crate::locale::index($key, &[]);
        $crate::locale::text(INDEX)
    }};
    ($key:literal, $($name:ident $(= $value:expr)?),+ $(,)?) => {{
        const INDEX: usize = $crate::locale::index($key, &[$(stringify!($name)),+]);
        $crate::locale::fill(
            $crate::locale::text(INDEX),
            &[$((stringify!($name), &$crate::t!(@value $name $(= $value)?))),+],
        )
    }};
    (@value $name:ident) => { $name };
    (@value $name:ident = $value:expr) => { $value };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_follow_the_language() {
        assert_eq!(languages()[0], "en");
        assert_eq!(t!("common.cancel"), "Cancel");
        assert!(choose(&["de-DE", "fr-CA", "en-US"]));
        assert_eq!(current(), "fr");
        assert_eq!(t!("common.cancel"), "Annuler");
        assert_eq!(decimal("0.5".into()), "0,5");
        // None there: English.
        assert!(!choose(&["xx"]));
        assert_eq!(current(), "en");
        assert_eq!(decimal("0.5".into()), "0.5");
        let host = "{host}";
        assert_eq!(t!("common.connection_to", host), "Connection to {host}");
    }

    /// A text no code shows any more is to be removed from every language.
    #[test]
    fn every_text_is_used() {
        fn sources(directory: &std::path::Path, all: &mut String) {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    sources(&path, all);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    all.push_str(&std::fs::read_to_string(path).unwrap());
                }
            }
        }
        let mut all = String::new();
        for name in ["qdwc-core", "qdwc-session"] {
            let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
            sources(&crates.join(name).join("src"), &mut all);
        }
        let used: std::collections::HashSet<&str> = all
            .split("t!(")
            .filter_map(|after| after.trim_start().strip_prefix('"')?.split('"').next())
            .collect();
        for (key, _) in KEYS {
            assert!(used.contains(key), "{key} is not used");
        }
    }
}
