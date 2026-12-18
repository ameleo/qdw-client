// SPDX-License-Identifier: GPL-3.0-only

//! Embeds the application manifest: Common Controls 6 (the task dialog of the connection details
//! and the visual style of the system dialogs exist only there) and per-monitor DPI awareness.

fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest::embed_manifest(embed_manifest::new_manifest("Ameleo.QdwcSession"))
            .expect("cannot embed the application manifest");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
