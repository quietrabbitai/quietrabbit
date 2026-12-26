// items.id=1091 (audit L-3): passwords and recovery words are not printed by
// `{:?}` and are not left unwiped by their names being missed.
//
// Two checks. The types that hold typed secrets are formatted with made-up
// values, which must not appear. And the crate's source is read: an argument or
// field with a secret's name must have a wiping type (or be borrowed), and the
// type that holds it must not derive Debug. EXCEPTIONS lists what cannot, each
// with its reason.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use quietrabbit_lib::commands::key_rotation::{NewRecoveryPhrase, WordAnswer};

// The lists stay above the tests: auth::writer_gate's scan reads a test file
// as text, and a command named below a test reads to it as a call.

/// `<file> <Type.field or function(argument)>` that may keep a plain owned
/// type. An entry never excuses a derived Debug.
const EXCEPTIONS: &[(&str, &str)] = &[
    (
        "commands/key_rotation.rs NewRecoveryPhrase.mnemonic",
        "goes to the window, and the generated bindings need a String; the type \
         wipes it on drop, after it is serialized",
    ),
    (
        "commands/key_rotation.rs WordAnswer.word",
        "arrives from the window, deserialized as a String; the type wipes it on drop",
    ),
    (
        "commands/key_rotation.rs change_password(old_password)",
        "a command argument: Tauri hands over a String, wrapped at the head",
    ),
    (
        "commands/key_rotation.rs change_password(new_password)",
        "a command argument, wrapped at the head",
    ),
    (
        "commands/key_rotation.rs begin_new_recovery_phrase(password)",
        "a command argument, wrapped at the head",
    ),
    (
        "commands/key_rotation.rs confirm_new_recovery_phrase(password)",
        "a command argument, wrapped at the head",
    ),
    (
        "commands/key_rotation.rs restore_with_recovery_phrase(phrase)",
        "a command argument, wrapped at the head",
    ),
    (
        "commands/key_rotation.rs restore_with_recovery_phrase(new_password)",
        "a command argument, wrapped at the head",
    ),
    (
        "commands/key_rotation.rs cancel_interrupted_rotation_with_password(new_password)",
        "a command argument, wrapped at the head",
    ),
    (
        "commands/key_rotation.rs cancel_interrupted_rotation_with_phrase(phrase)",
        "a command argument, wrapped at the head",
    ),
    (
        "commands/auth.rs create_account(password)",
        "a command argument, wrapped at the head",
    ),
    (
        "commands/auth.rs create_account(password_confirmation)",
        "a command argument, wrapped at the head",
    ),
    (
        "commands/auth.rs login(password)",
        "a command argument, wrapped at the head",
    ),
    (
        "commands/document_export.rs export_document(password)",
        "a command argument, wrapped at the head",
    ),
    (
        "auth/data_key.rs KeyWrapper.password_wrap",
        "ciphertext: the data key encrypted under the password key",
    ),
    (
        "auth/user_store.rs StagedRotation.password_wrap",
        "ciphertext, as above",
    ),
    (
        "auth/registry.rs KeyRegistry.pending_new_phrase",
        "a locked slot; NewPhraseSlot keeps its entropy in Zeroizing",
    ),
    (
        "auth/registry.rs KeyRegistry.export_password",
        "ExportPasswordSlot, which keeps the password in Zeroizing",
    ),
    (
        "auth/user_store.rs PendingRotation.password_wrap",
        "ciphertext, as above",
    ),
];

/// Command arguments, which must also be wrapped in the body's first lines.
const COMMAND_MARK: &str = "a command argument";

/// Where the short names (`phrase`, `word`, `words`) mean recovery words.
/// Elsewhere they are ordinary text.
const SECRET_DIRS: &[&str] = &["auth/", "commands/", "moving_day/"];

#[test]
fn a_new_recovery_phrase_does_not_print_its_words() {
    let phrase = NewRecoveryPhrase {
        mnemonic: "zebra quartz walnut".to_owned(),
        confirm_positions: vec![3, 7, 11],
    };
    for text in [format!("{phrase:?}"), format!("{phrase:#?}")] {
        for word in ["zebra", "quartz", "walnut"] {
            assert!(!text.contains(word), "a recovery word was printed");
        }
        assert!(text.contains("mnemonic"), "the field name is kept: {text}");
        assert!(text.contains("confirm_positions"));
        // Never the length either.
        assert!(!text.contains("19"), "{text}");
    }
}

#[test]
fn a_word_answer_does_not_print_the_word() {
    let answer = WordAnswer {
        position: 4,
        word: "pelican".to_owned(),
    };
    for text in [format!("{answer:?}"), format!("{:?}", vec![answer.clone()])] {
        assert!(!text.contains("pelican"), "a recovery word was printed");
        assert!(text.contains("word"), "the field name is kept: {text}");
        assert!(text.contains("position: 4"), "{text}");
        assert!(!text.contains('7'), "{text}");
    }
}

// ---------------------------------------------------------------------------
// The source scan
// ---------------------------------------------------------------------------

fn secret_name(name: &str, file: &str, command: bool) -> bool {
    let name = name.to_lowercase();
    let strong = [
        "password",
        "passphrase",
        "mnemonic",
        "recovery_phrase",
        "recovery_words",
    ];
    if strong.iter().any(|s| name.contains(s)) {
        return true;
    }
    let weak = command || SECRET_DIRS.iter().any(|d| file.starts_with(d));
    weak && name
        .split('_')
        .any(|part| matches!(part, "phrase" | "phrases" | "word" | "words" | "pw"))
}

/// A type that needs no wrapper: borrowed, wiping, or unable to hold text.
fn safe_type(ty: &syn::Type) -> bool {
    let text = quote::quote!(#ty).to_string().replace(' ', "");
    let inner = text
        .strip_prefix("Option<")
        .and_then(|t| t.strip_suffix('>'))
        .unwrap_or(&text);
    inner.starts_with('&')
        || ["Zeroizing<", "SecretBytes", "SecretString"]
            .iter()
            .any(|w| text.contains(w))
        || matches!(inner, "bool" | "u8" | "u32" | "u64" | "usize")
}

fn has_attr(attrs: &[syn::Attribute], wanted: &str) -> bool {
    attrs
        .iter()
        .any(|a| a.path().segments.last().is_some_and(|s| s.ident == wanted))
}

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        let text = quote::quote!(#a).to_string().replace(' ', "");
        text == "#[cfg(test)]" || text == "#[test]"
    })
}

fn derives_debug(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        let text = quote::quote!(#a).to_string();
        text.contains("derive")
            && text
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w == "Debug")
    })
}

struct Scan<'a> {
    file: &'a str,
    /// Plain owned types: the key, and whether it is a command argument.
    plain: Vec<(String, bool)>,
    /// Types that derive Debug and hold a secret's name.
    printed: Vec<String>,
}

impl Scan<'_> {
    fn items(&mut self, items: &[syn::Item]) {
        for item in items {
            match item {
                syn::Item::Mod(m) if !test_only(&m.attrs) => {
                    if let Some((_, inner)) = &m.content {
                        self.items(inner);
                    }
                }
                syn::Item::Fn(f) if !test_only(&f.attrs) => {
                    self.signature(&f.sig, has_attr(&f.attrs, "command"));
                }
                syn::Item::Impl(i) if !test_only(&i.attrs) => {
                    for part in &i.items {
                        if let syn::ImplItem::Fn(f) = part {
                            if !test_only(&f.attrs) {
                                self.signature(&f.sig, has_attr(&f.attrs, "command"));
                            }
                        }
                    }
                }
                syn::Item::Struct(s) if !test_only(&s.attrs) => {
                    let name = s.ident.to_string();
                    let found = self.fields(&name, &name, &s.fields);
                    self.debug(&name, found, &s.attrs);
                }
                syn::Item::Enum(e) if !test_only(&e.attrs) => {
                    let name = e.ident.to_string();
                    let mut found = false;
                    for v in &e.variants {
                        let variant = v.ident.to_string();
                        let shown = format!("{name}::{variant}");
                        found |= self.fields(&shown, &snake(&variant), &v.fields);
                    }
                    self.debug(&name, found, &e.attrs);
                }
                _ => {}
            }
        }
    }

    fn debug(&mut self, name: &str, found: bool, attrs: &[syn::Attribute]) {
        if found && derives_debug(attrs) {
            self.printed.push(format!("{} {name}", self.file));
        }
    }

    /// True when a field has a secret's name. A tuple field has none, so it is
    /// judged by the name of its struct or variant.
    fn fields(&mut self, shown: &str, holder: &str, fields: &syn::Fields) -> bool {
        let mut found = false;
        for (at, field) in fields.iter().enumerate() {
            let name = match &field.ident {
                Some(ident) => ident.to_string(),
                None => snake(holder),
            };
            let ty = &field.ty;
            let text = quote::quote!(#ty).to_string();
            if !secret_name(&name, self.file, false) || text == "bool" {
                continue;
            }
            found = true;
            if !safe_type(ty) {
                let label = field
                    .ident
                    .as_ref()
                    .map_or_else(|| at.to_string(), ToString::to_string);
                self.plain
                    .push((format!("{} {shown}.{label}", self.file), false));
            }
        }
        found
    }

    fn signature(&mut self, sig: &syn::Signature, command: bool) {
        for input in &sig.inputs {
            let syn::FnArg::Typed(arg) = input else {
                continue;
            };
            let syn::Pat::Ident(ident) = arg.pat.as_ref() else {
                continue;
            };
            let name = ident.ident.to_string();
            if secret_name(&name, self.file, command) && !safe_type(&arg.ty) {
                self.plain
                    .push((format!("{} {}({name})", self.file, sig.ident), command));
            }
        }
    }
}

fn snake(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_uppercase() && !out.is_empty() {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

fn scan<'a>(file: &'a str, source: &str) -> Scan<'a> {
    let parsed = syn::parse_file(source).unwrap_or_else(|e| panic!("{file}: {e}"));
    let mut scan = Scan {
        file,
        plain: Vec::new(),
        printed: Vec::new(),
    };
    scan.items(&parsed.items);
    scan
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "tests" {
                sources(&path, out);
            }
        } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
            out.push(path);
        }
    }
}

#[test]
fn every_secret_in_the_source_is_wiped_and_unprinted() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&root, &mut files);
    let mut plain = Vec::new();
    let mut printed = Vec::new();
    for path in files {
        let file = path
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let found = scan(&file, &std::fs::read_to_string(&path).unwrap());
        plain.extend(found.plain);
        printed.extend(found.printed);
    }

    assert!(
        printed.is_empty(),
        "these derive Debug and hold a secret; write a redacting impl: {printed:#?}"
    );

    let listed: BTreeSet<&str> = EXCEPTIONS.iter().map(|(key, _)| *key).collect();
    let unlisted: Vec<&str> = plain
        .iter()
        .map(|(key, _)| key.as_str())
        .filter(|key| !listed.contains(key))
        .collect();
    assert!(
        unlisted.is_empty(),
        "these hold a secret in a plain type; use Zeroizing: {unlisted:#?}"
    );
    let seen: BTreeSet<&str> = plain.iter().map(|(key, _)| key.as_str()).collect();
    let stale: Vec<&&str> = listed.iter().filter(|key| !seen.contains(*key)).collect();
    assert!(
        stale.is_empty(),
        "exceptions that match nothing: {stale:#?}"
    );

    // A command argument is excused because the command wraps it.
    for (key, reason) in EXCEPTIONS {
        if reason.starts_with(COMMAND_MARK) {
            assert_wrapped_at_head(&root, key);
        }
    }
}

/// `<file> <function>(<argument>)`: the function's body makes a `Zeroizing` of
/// the argument before it does anything that can return.
fn assert_wrapped_at_head(root: &Path, key: &str) {
    let (file, rest) = key.split_once(' ').unwrap();
    let (function, argument) = rest.trim_end_matches(')').split_once('(').unwrap();
    let parsed = syn::parse_file(&std::fs::read_to_string(root.join(file)).unwrap()).unwrap();
    let body = parsed
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Fn(f) if f.sig.ident == function => Some(&f.block),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{key}: no such function"));
    assert!(
        wrapped_at_head(body, argument),
        "{key} is not wrapped before the first thing that can return"
    );
}

fn wrapped_at_head(body: &syn::Block, argument: &str) -> bool {
    for statement in &body.stmts {
        let text = quote::quote!(#statement).to_string().replace(' ', "");
        if text.contains(&format!("Zeroizing::new({argument})"))
            || text.contains(&format!("{argument}.map(Zeroizing::new)"))
            || text.contains(&format!("{argument}.map(zeroize::Zeroizing::new)"))
        {
            return true;
        }
        if text.contains('?') || text.contains("return") || text.contains(".await") {
            return false;
        }
    }
    false
}

#[test]
fn the_scan_sees_what_it_should() {
    let found = scan(
        "commands/new.rs",
        r#"
        #[derive(Debug)]
        struct Ask { password: String }
        #[derive(Clone, serde::Serialize, Debug)]
        struct Held { phrase: Zeroizing<String> }
        enum How { Password(String), Phrase(&'static str) }
        struct Fine<'a> { password: &'a str, words: u32 }
        #[tauri::command]
        async fn unlock(recovery_words: Vec<String>, pw: Option<String>) {}
        fn helper(new_password: String, mnemonic: &str, key: Zeroizing<String>) {}
        impl Ask { fn set(&mut self, word: String) {} }
        #[cfg(test)]
        mod tests { fn t(password: String) {} }
        "#,
    );
    let plain: Vec<&str> = found.plain.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(
        plain,
        [
            "commands/new.rs Ask.password",
            "commands/new.rs How::Password.0",
            "commands/new.rs unlock(recovery_words)",
            "commands/new.rs unlock(pw)",
            "commands/new.rs helper(new_password)",
            "commands/new.rs set(word)",
        ]
    );
    assert_eq!(
        found.printed,
        ["commands/new.rs Ask", "commands/new.rs Held"]
    );
    // Outside the folders that handle them, `words` is ordinary text.
    assert!(scan("conductor/x.rs", "struct A { words: Vec<String> }")
        .plain
        .is_empty());

    let late: syn::Block =
        syn::parse_str("{ check().await?; let password = Zeroizing::new(password); }").unwrap();
    assert!(!wrapped_at_head(&late, "password"));
}
