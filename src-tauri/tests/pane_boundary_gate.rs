// src-tauri/tests/pane_boundary_gate.rs
//
// items.id=941: the shared half of the Cloud Chat pane host must not name the
// Linux toolkit or GL. Those files are what a macOS or Windows host reuses, and
// until one is built nothing compiles them off Linux, so this scan holds the
// boundary. It checks code only: comments and string contents are ignored.

use std::fs;
use std::path::Path;

#[path = "common/lex.rs"]
mod lex;
use lex::{has_word, lex};

const SHARED: &[&str] = &[
    "key_input.rs",
    "mailbox.rs",
    "pane_command.rs",
    "pane_host.rs",
    "pane_scale.rs",
    "platform.rs",
    "render.rs",
    "session_hygiene.rs",
    "site_data.rs",
    "text_input.rs",
];

const FORBIDDEN: &[&str] = &[
    "gtk",
    "gdk",
    "glib",
    "gio",
    "webkit2gtk",
    "glow",
    "glow_for_wgpu_hal",
    "wgpu_hal",
    "libc",
    "gl_loader",
    "signal_removal",
];

fn violations(src: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (idx, code) in lex(src).code.iter().enumerate() {
        for word in FORBIDDEN {
            if has_word(code, word) {
                found.push(format!("{}: `{word}`", idx + 1));
            }
        }
    }
    found
}

#[test]
fn the_shared_pane_files_name_no_linux_toolkit() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cloud_chat_gpu_pane");
    let mut all = Vec::new();
    for file in SHARED {
        let src = fs::read_to_string(dir.join(file)).unwrap();
        all.extend(violations(&src).into_iter().map(|v| format!("{file}:{v}")));
    }
    assert!(
        all.is_empty(),
        "the platform boundary is crossed (items.id=941); put it in linux/ behind PaneSurface:\n{}",
        all.join("\n")
    );
}

#[test]
fn the_scan_sees_the_linux_host() {
    // A scan that matched nothing anywhere would pass for the wrong reason.
    let src = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cloud_chat_gpu_pane/linux/surface.rs"),
    )
    .unwrap();
    assert!(!violations(&src).is_empty());
}

#[test]
fn comments_strings_and_look_alikes_do_not_count() {
    let src = "// gtk::Menu\nfn f(gtk_scale_factor: i32) { log::info!(\"glib\"); }\n";
    assert!(violations(src).is_empty(), "{:?}", violations(src));
    assert_eq!(violations("use gtk::prelude::*;\n"), ["1: `gtk`"]);
}
