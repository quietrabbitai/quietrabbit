// src-tauri/src/providers/library_model_name.rs
//
// The one parser for the name of a model a user adds from Ollama's official
// library (items.id=1061, decisions.id=1001 point 1).
//
// Accepted: name[:tag], with an optional "library/" prefix that is stripped.
// A missing tag is "latest". Everything else is refused: a host, any other
// namespace, a path, a URL, the @sha256 form, a cloud tag, whitespace, upper
// case and non-ASCII letters. Nothing is trimmed or case folded.
//
// ONE PARSER, APPLIED AT EVERY USE. A `LibraryModelName` can only be made here,
// so code that takes one cannot be handed a name that was not checked. A name
// read back from storage is parsed again.
//
// THE CURATED OCR MODEL is the one namespaced model QR runs. It is reached
// through its compiled constant (curated_models::OCR_MODEL_TAG), never through
// this parser, which refuses it like any other namespace.
//
// LOGGING. A refusal logs its kind and the input's length, never the input:
// it is whatever the user typed or pasted, which can be a URL with a password
// in it or a key put in the wrong box.

use std::fmt;

use thiserror::Error;

use crate::providers::ollama_client::is_cloud_model_tag;

/// The longest name accepted, as written out with its tag. What is typed may be
/// longer by the "library/" prefix only.
const MAX_NAME_BYTES: usize = 128;

const OFFICIAL_PREFIX: &str = "library/";

const DEFAULT_TAG: &str = "latest";

/// Why a name was refused. Holds no part of the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum NameRefusal {
    #[error("the name is empty")]
    Empty,
    #[error("the name is too long")]
    TooLong,
    #[error("the name holds a space or a control character")]
    Whitespace,
    #[error("a web address is not a model name")]
    Url,
    #[error("a file path is not a model name")]
    Path,
    #[error("the digest form is not accepted")]
    Digest,
    #[error("a server address is not accepted")]
    Host,
    #[error("only Ollama's official library is accepted")]
    Namespace,
    #[error("upper case is not accepted")]
    UpperCase,
    #[error("only plain English letters, digits and . _ - are accepted")]
    NonAscii,
    #[error("that model runs on a remote service")]
    Cloud,
    #[error("more than one ':'")]
    ExtraColon,
    #[error("the name or the tag is empty")]
    EmptyPart,
    #[error("the name or the tag holds a character that is not accepted")]
    BadCharacter,
}

/// A checked official library model name, always `name:tag`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LibraryModelName(String);

impl LibraryModelName {
    /// Parse what a user typed, or a stored name. A refusal is logged.
    pub fn parse(input: &str) -> Result<Self, NameRefusal> {
        check(input).map(Self).inspect_err(|refusal| {
            log::warn!(
                "library_model_name: refused a model name of {} bytes: {refusal} \
                 (items.id=1061, decisions.id=1001)",
                input.len()
            );
        })
    }

    /// `name:tag`, the form Ollama lists and the store keeps.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LibraryModelName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The rules, in the order that gives each refused input its plainest kind.
fn check(input: &str) -> Result<String, NameRefusal> {
    if input.is_empty() {
        return Err(NameRefusal::Empty);
    }
    if input.len() > MAX_NAME_BYTES + OFFICIAL_PREFIX.len() {
        return Err(NameRefusal::TooLong);
    }
    if input.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(NameRefusal::Whitespace);
    }
    if input.contains("://") {
        return Err(NameRefusal::Url);
    }
    if input.starts_with(['/', '.', '~']) || input.contains('\\') {
        return Err(NameRefusal::Path);
    }
    if input.contains('@') {
        return Err(NameRefusal::Digest);
    }
    // Ollama reads a first path segment with a dot or a port as a registry host.
    if let Some((first, _)) = input.split_once('/') {
        if first.contains(['.', ':']) {
            return Err(NameRefusal::Host);
        }
    }
    if !input.is_ascii() {
        return Err(NameRefusal::NonAscii);
    }
    if input.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(NameRefusal::UpperCase);
    }
    let rest = input.strip_prefix(OFFICIAL_PREFIX).unwrap_or(input);
    if rest.contains('/') {
        return Err(NameRefusal::Namespace);
    }
    if is_cloud_model_tag(rest) {
        return Err(NameRefusal::Cloud);
    }
    let (name, tag) = rest.split_once(':').unwrap_or((rest, DEFAULT_TAG));
    if tag.contains(':') {
        return Err(NameRefusal::ExtraColon);
    }
    for part in [name, tag] {
        check_part(part)?;
    }
    let full = format!("{name}:{tag}");
    if full.len() > MAX_NAME_BYTES {
        return Err(NameRefusal::TooLong);
    }
    Ok(full)
}

/// One of the name and the tag: starts with a letter or a digit, then letters,
/// digits, '.', '_' and '-'.
fn check_part(part: &str) -> Result<(), NameRefusal> {
    let mut bytes = part.bytes();
    let Some(first) = bytes.next() else {
        return Err(NameRefusal::EmptyPart);
    };
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !plain(first) || !bytes.all(|b| plain(b) || matches!(b, b'.' | b'_' | b'-')) {
        return Err(NameRefusal::BadCharacter);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::curated_models::{CURATED_LOCAL_MODEL_TAGS, OCR_MODEL_TAG};

    #[test]
    fn accepted_names_are_written_out_with_their_tag() {
        for (input, written) in [
            ("llama3.2:3b", "llama3.2:3b"),
            ("llama3.2", "llama3.2:latest"),
            ("library/llama3.2", "llama3.2:latest"),
            (
                "library/qwen2.5:7b-instruct-q4_0",
                "qwen2.5:7b-instruct-q4_0",
            ),
            ("nomic-embed-text:v1.5", "nomic-embed-text:v1.5"),
            ("all-minilm", "all-minilm:latest"),
            ("library", "library:latest"),
            ("cloud", "cloud:latest"),
            ("x-cloud", "x-cloud:latest"),
        ] {
            let name = LibraryModelName::parse(input).unwrap();
            assert_eq!(name.as_str(), written, "{input:?}");
        }
        for tag in CURATED_LOCAL_MODEL_TAGS {
            assert_eq!(LibraryModelName::parse(tag).unwrap().as_str(), *tag);
        }
    }

    #[test]
    fn each_rule_refuses_with_its_own_kind() {
        use NameRefusal::*;
        for (input, kind) in [
            ("", Empty),
            (" llama3.2", Whitespace),
            ("llama3.2 ", Whitespace),
            ("llama3.2:3b\n", Whitespace),
            ("llama\t3.2", Whitespace),
            ("llama3.2\0", Whitespace),
            ("llama\u{a0}3.2", Whitespace),
            ("https://ollama.com/library/llama3.2", Url),
            ("http://evil.example/llama3.2:3b", Url),
            ("/etc/passwd", Path),
            ("./model", Path),
            ("../llama3.2", Path),
            ("~/model.gguf", Path),
            ("c:\\models\\x", Path),
            ("llama3.2@sha256:00", Digest),
            ("llama3.2:3b@sha256:00", Digest),
            ("user@evil.example/llama3.2", Digest),
            ("registry.ollama.ai/library/llama3.2", Host),
            ("hf.co/someone/model:latest", Host),
            ("localhost:5000/llama3.2", Host),
            ("127.0.0.1:11434/llama3.2", Host),
            ("someone/model", Namespace),
            ("localhost/llama3.2", Namespace),
            ("library/someone/model", Namespace),
            ("library/library/llama3.2", Namespace),
            (OCR_MODEL_TAG, Namespace),
            ("Llama3.2", UpperCase),
            ("llama3.2:3B", UpperCase),
            ("qwen2.5:7b-instruct-q4_K_M", UpperCase),
            ("Library/llama3.2", UpperCase),
            ("ll\u{430}ma3.2", NonAscii),
            ("llama3.2:\u{fb01}", NonAscii),
            ("gpt-oss:cloud", Cloud),
            ("gpt-oss:20b-cloud", Cloud),
            ("library/gpt-oss:cloud", Cloud),
            ("llama3.2:3b:x", ExtraColon),
            ("library/", EmptyPart),
            (":3b", EmptyPart),
            ("llama3.2:", EmptyPart),
            (":", EmptyPart),
            ("llama%2f3", BadCharacter),
            ("llama3.2?x=1", BadCharacter),
            ("llama3.2#a", BadCharacter),
            ("-llama", BadCharacter),
            ("llama:.3b", BadCharacter),
            ("a,b", BadCharacter),
        ] {
            assert_eq!(LibraryModelName::parse(input), Err(kind), "{input:?}");
        }
    }

    #[test]
    fn the_length_limit_counts_the_written_form() {
        let fits = "a".repeat(MAX_NAME_BYTES - ":latest".len());
        for input in [fits.clone(), format!("library/{fits}")] {
            let name = LibraryModelName::parse(&input).unwrap();
            assert_eq!(name.as_str().len(), MAX_NAME_BYTES);
            assert_eq!(LibraryModelName::parse(name.as_str()), Ok(name));
        }
        for input in [
            format!("{fits}a"),
            "a".repeat(MAX_NAME_BYTES + 1),
            format!("{}:b", "a".repeat(MAX_NAME_BYTES - 1)),
            format!("library/{}", "a".repeat(MAX_NAME_BYTES + 1)),
            "/".repeat(10_000),
        ] {
            assert_eq!(
                LibraryModelName::parse(&input),
                Err(NameRefusal::TooLong),
                "{} bytes",
                input.len()
            );
        }
    }

    /// A refusal carries its kind and nothing the user typed.
    #[test]
    fn a_refusal_holds_no_part_of_the_input() {
        let refusal = LibraryModelName::parse("https://me:CANARY@evil.example/x").unwrap_err();
        assert!(!format!("{refusal} {refusal:?}").contains("CANARY"));
    }

    /// Strings built from pieces that matter to the rules, from a fixed seed
    /// (no property-test crate is a dependency).
    #[test]
    fn whatever_is_accepted_is_a_plain_official_name() {
        const PIECES: &[&str] = &[
            "a", "b", "z", "0", "7", "A", "\u{e9}", " ", "\n", "/", "\\", ":", ".", "..", "@", "-",
            "_", "%", "~", "://", "library/", "cloud", "-cloud", "latest",
        ];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % below as u64) as usize
        };
        let (mut accepted, mut refused) = (0_u32, 0_u32);
        for _ in 0..200_000 {
            let input: String = (0..next(8)).map(|_| PIECES[next(PIECES.len())]).collect();
            let Ok(name) = check(&input) else {
                refused += 1;
                continue;
            };
            accepted += 1;
            let (model, tag) = name.split_once(':').expect("a written name has a tag");
            for part in [model, tag] {
                assert!(
                    part.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit()),
                    "{input:?} -> {name:?}"
                );
                assert!(
                    part.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b"._-".contains(&b)),
                    "{input:?} -> {name:?}"
                );
            }
            assert!(!is_cloud_model_tag(&name), "{input:?} -> {name:?}");
            let typed = input.strip_prefix(OFFICIAL_PREFIX).unwrap_or(&input);
            assert!(name.starts_with(typed), "{input:?} -> {name:?}");
            assert_eq!(check(&name), Ok(name.clone()), "{input:?}");
        }
        assert!(
            accepted > 1_000 && refused > 1_000,
            "{accepted} {refused}: the generator must reach both sides"
        );
    }
}
