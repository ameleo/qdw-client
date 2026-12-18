// SPDX-License-Identifier: GPL-3.0-only

//! Compiles the interface's texts in, from `locales/<language>.json` (see `src/locale.rs`).
//! The build fails when a language misses a text, has one too many, or does not use the same
//! variables as English.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

type Texts = BTreeMap<String, String>;

fn main() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../locales");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", directory.display());
    let mut files: Vec<PathBuf> = std::fs::read_dir(&directory)
        .expect("cannot list locales/")
        .map(|entry| entry.expect("cannot list locales/").path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    // English first: the language of those whose own is not there.
    files.sort_by_key(|path| (!path.ends_with("en.json"), path.clone()));
    let languages: Vec<(String, Texts)> = files.iter().map(|path| read(path)).collect();
    let (first, english) = languages.first().expect("no language in locales/");
    assert_eq!(first, "en", "locales/en.json is missing");
    for (code, texts) in &languages {
        check(code, texts, english);
    }

    let mut out = String::new();
    let codes: Vec<&String> = languages.iter().map(|(code, _)| code).collect();
    writeln!(out, "pub static LANGUAGES: &[&str] = &{codes:?};").unwrap();
    writeln!(out, "pub static KEYS: &[(&str, &[&str])] = &[").unwrap();
    for (key, text) in english {
        let variables: Vec<String> = variables(key, text).into_iter().collect();
        writeln!(out, "({key:?}, &{variables:?}),").unwrap();
    }
    writeln!(out, "];\nstatic TEXTS: &[&[&str]] = &[").unwrap();
    for (_, texts) in &languages {
        writeln!(out, "&{:?},", texts.values().collect::<Vec<_>>()).unwrap();
    }
    writeln!(out, "];").unwrap();
    let target = Path::new(&std::env::var_os("OUT_DIR").unwrap()).join("locales.rs");
    std::fs::write(target, out).expect("cannot write the texts");
}

/// A language's code, the file's name, and its texts by key.
fn read(path: &Path) -> (String, Texts) {
    println!("cargo:rerun-if-changed={}", path.display());
    let json = std::fs::read_to_string(path).expect("cannot read a language");
    let value: Value =
        serde_json::from_str(&json).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut texts = Texts::new();
    flatten("", &value, &mut texts);
    let code = path.file_stem().unwrap().to_string_lossy().into_owned();
    (code, texts)
}

/// Sections nest, "section.name" being the key; a text of several lines is a list of lines.
fn flatten(key: &str, value: &Value, texts: &mut Texts) {
    let text = match value {
        Value::Object(section) => {
            for (name, value) in section {
                let key = if key.is_empty() {
                    name.clone()
                } else {
                    format!("{key}.{name}")
                };
                flatten(&key, value, texts);
            }
            return;
        }
        Value::String(text) => text.clone(),
        Value::Array(lines) => lines
            .iter()
            .map(|line| line.as_str().unwrap_or_else(|| panic!("{key}: not a text")))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => panic!("{key}: not a text"),
    };
    assert!(!text.is_empty(), "{key}: empty");
    texts.insert(key.to_owned(), text);
}

fn check(code: &str, texts: &Texts, english: &Texts) {
    for (key, text) in english {
        let translated = texts
            .get(key)
            .unwrap_or_else(|| panic!("locales/{code}.json: {key} is missing"));
        assert_eq!(
            variables(key, translated),
            variables(key, text),
            "locales/{code}.json: {key} has not the variables of English"
        );
    }
    for key in texts.keys() {
        assert!(
            english.contains_key(key),
            "locales/{code}.json: {key} is not in English"
        );
    }
}

/// The `{names}` in a text.
fn variables(key: &str, text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut rest = text;
    while let Some((_, after)) = rest.split_once('{') {
        let (name, after) = after
            .split_once('}')
            .unwrap_or_else(|| panic!("{key}: a brace is not closed"));
        assert!(
            !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "{key}: {{{name}}} is not a variable"
        );
        found.insert(name.to_owned());
        rest = after;
    }
    found
}
