// src-tauri/tests/pane_field_scan.rs
//
// items.id=1076: the limits on the app code inside a Cloud Chat page's process
// (cloud_chat_gpu_pane/page_field.rs), read off the source. What it does on
// real CEF is tests/cef_field_kind.rs.

use std::collections::BTreeSet;

/// Every call `page_field.rs` makes. ADDING ONE IS A PRIVACY DECISION: none may
/// read a value, text, markup, address, title, selection or bounds, reach
/// another node, run a script, change the page or add a listener
/// (.claude/rules/cloud-chat-pane-privacy.md).
const PAGE_CALLS: &[&str] = &[
    // The focused node: kind, form control type, editable, one attribute.
    "is_element",
    "form_control_element_type",
    "is_editable",
    "element_attribute",
    // The frame: its identity, and the way out.
    "identifier",
    "send_process_message",
    "process_message_create",
    // Its own.
    "PageField",
    "PageFieldHandler",
    "attribute",
    "forget",
    "frame_id",
    "handler",
    "is_ordinary",
    "is_secret",
    "remember",
    "word_for",
    // Memory, strings and the macro's plumbing.
    "Some",
    "any",
    "as_mut",
    "as_ref",
    "clone",
    "contains",
    "default",
    "derive",
    "entry",
    "eq_ignore_ascii_case",
    "from",
    "get",
    "insert",
    "into_inner",
    "is_empty",
    "is_some_and",
    "iter",
    "len",
    "lock",
    "map",
    "new",
    "or_default",
    "remove",
    "split_ascii_whitespace",
    "to_owned",
    "to_string",
    "unwrap_or_else",
];

fn read(path: &str) -> String {
    let path = format!("{}/{path}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The code above the file's test module, without comments.
fn code(path: &str) -> String {
    let source = read(path);
    let source = source.split("#[cfg(test)]\nmod ").next().unwrap();
    source
        .lines()
        .map(|l| l.split("//").next().unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Names that are called: `name(`, not where `name` is being defined.
fn calls(code: &str) -> BTreeSet<String> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut found = BTreeSet::new();
    for (at, _) in code.match_indices('(') {
        let before = &code[..at];
        let start = before.rfind(|c| !word(c)).map_or(0, |i| i + 1);
        let name = &before[start..];
        if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        if before[..start].trim_end().ends_with("fn") {
            continue;
        }
        found.insert(name.to_owned());
    }
    found
}

const PAGE: &str = "src/cloud_chat_gpu_pane/page_field.rs";

#[test]
fn the_page_process_code_makes_only_the_listed_calls() {
    let code = code(PAGE);
    let allowed: BTreeSet<String> = PAGE_CALLS.iter().map(|s| (*s).to_owned()).collect();
    // `fn on_...(` definitions aside, a new name here is a new call.
    let extra: Vec<_> = calls(&code).difference(&allowed).cloned().collect();
    assert!(extra.is_empty(), "calls not listed: {extra:?}");
    for path_call in [
        "ImplDomnode",
        "ImplFrame::",
        "ImplBrowser",
        "unsafe",
        "sys::",
    ] {
        assert!(!code.contains(path_call), "{path_call}");
    }
}

#[test]
fn only_three_attributes_are_read() {
    let code = code(PAGE);
    assert_eq!(code.matches("element_attribute(").count(), 1);
    let mut asked: Vec<_> = code
        .match_indices("attribute(node, ")
        .map(|(at, m)| code[at + m.len()..].split(')').next().unwrap().to_owned())
        .collect();
    asked.sort();
    assert_eq!(asked, ["\"autocomplete\"", "\"id\"", "\"name\""]);
    // The definition, and no other use of it.
    assert_eq!(
        code.matches("attribute(").count() - code.matches("element_attribute(").count(),
        4
    );
}

#[test]
fn only_a_message_name_leaves_the_page_process_and_only_the_name_is_read() {
    let page = code(PAGE);
    assert_eq!(page.matches("send_process_message(").count(), 1);
    assert_eq!(page.matches("process_message_create(").count(), 1);
    assert!(page.contains("process_message_create(Some(&CefString::from(word)))"));
    assert!(page.contains("let word = match node {"));
    for const_name in ["ORDINARY", "SENSITIVE", "LEFT"] {
        assert!(page.contains(&format!("pub const {const_name}: &str = \"qr.field.")));
    }
    let app = code("src/cloud_chat_gpu_pane/field_kind.rs");
    for reads_more in ["argument_list", "shared_memory"] {
        assert!(!page.contains(reads_more), "{reads_more}");
        assert!(!app.contains(reads_more), "{reads_more}");
    }
}

#[test]
fn neither_side_logs_anything() {
    for path in [PAGE, "src/cloud_chat_gpu_pane/field_kind.rs"] {
        let code = code(path);
        for out in ["log::", "print", "dbg!", "tracing"] {
            assert!(!code.contains(out), "{path}: {out}");
        }
    }
}

#[test]
fn the_helper_and_both_browsers_are_wired() {
    let helper = code("src/cef_helper.rs");
    assert!(helper.contains("#[path = \"cloud_chat_gpu_pane/page_field.rs\"]"));
    assert!(helper.contains("super::page_field::handler(&self.field)"));
    // One memory per process: CEF asks for the handler more than once.
    assert!(code("src/cloud_chat_gpu_pane/bootstrap.rs")
        .contains("page_field::handler(&self.app.page_field)"));

    // What was remembered of a frame's boxes is dropped with its page.
    let page: String = code(PAGE).split_whitespace().collect();
    let released = page
        .split("fnon_context_released(")
        .nth(1)
        .expect("the handler of a released page");
    assert!(released.contains(".forget(&frame_id(frame));"));

    let render = code("src/cloud_chat_gpu_pane/render.rs");
    let count = |what: &str| render.matches(what).count();
    // Pane and popup: the message, the new page, the ended process, the close.
    assert_eq!(count("self.field.on_message(frame, message)"), 2);
    assert_eq!(count("field.on_load_start("), 2);
    assert_eq!(count("fn on_render_process_terminated("), 1);
    assert_eq!(count("self.field.reset();"), 1);
    assert_eq!(
        count("RequestHandlerBuilder::build(nav, true, field.clone())"),
        1
    );
    assert_eq!(
        count("RequestHandlerBuilder::build(nav, false, field.clone())"),
        1
    );
    assert_eq!(count("field_kind::forget(key, false, generation);"), 1);
    assert_eq!(count("field_kind::forget(key, true, generation);"), 1);
    // A browser just made says it is not known.
    assert_eq!(count("surface.announce();"), 1);
    let flat: String = render.split_whitespace().collect();
    assert!(flat.contains("field_surface(&app_handle,&pane_key,false,render_handler.generation())"));
    assert!(flat.contains(
        "field_surface(&self.handler.app_handle,&self.handler.pane_key,true,generation,)"
    ));
}
