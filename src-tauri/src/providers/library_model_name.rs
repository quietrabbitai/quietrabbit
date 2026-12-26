// src-tauri/src/providers/library_model_name.rs
//
// The one parser for the name of a model a user adds from Ollama's official
// library (items.id=1061, decisions.id=1001 point 1).
//
// Accepted: name[:tag], with an optional "library/" prefix that is stripped.
// A missing tag is "latest". Everything else is refused: a host, any other
// namespace, a path, a URL, the @sha256 form, a cloud tag, whitespace,
// non-ASCII letters, and upper case anywhere but in the tag. Nothing is trimmed.
//
// CASE. The tag may hold capitals: the library lists tags such as
// llama3.1:8b-instruct-q4_K_M. Ollama (0.40.19, the bundled version) treats
// names that differ only in case as one model, so two LibraryModelNames that
// differ only in case are equal, order as one and hash as one, and the store's
// keys compare the same way. The spelling is kept as given, with one exception:
// a curated tag typed in another case becomes the curated tag, whose compiled
// pin is looked up by exact spelling.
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

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

use thiserror::Error;

use crate::providers::curated_models::CURATED_LOCAL_MODEL_TAGS;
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
    #[error("upper case is accepted in the tag only")]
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

/// A checked official library model name, always `name:tag`. Equality, order
/// and hash ignore case (the text is ASCII), as Ollama and the store do.
#[derive(Debug, Clone)]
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

    /// `name:tag` in the spelling it was made from: as typed for a parsed
    /// input, as first stored for a name the store returns. A curated tag is
    /// always in its compiled spelling. Ollama lists the spelling of the first
    /// pull, which on a shared install may be another user's, so compare with a
    /// listing ignoring case.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn folded(&self) -> impl Iterator<Item = u8> + '_ {
        self.0.bytes().map(|b| b.to_ascii_lowercase())
    }
}

impl PartialEq for LibraryModelName {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(&other.0)
    }
}

impl Eq for LibraryModelName {}

impl Ord for LibraryModelName {
    fn cmp(&self, other: &Self) -> Ordering {
        self.folded().cmp(other.folded())
    }
}

impl PartialOrd for LibraryModelName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Hash for LibraryModelName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for b in self.folded() {
            state.write_u8(b);
        }
        state.write_u8(0xff);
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
    // Everything before the first ':' is the name part.
    let head = input.split(':').next().unwrap_or(input);
    if head.bytes().any(|b| b.is_ascii_uppercase()) {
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
    check_part(name, |b| b.is_ascii_lowercase() || b.is_ascii_digit())?;
    check_part(tag, |b| b.is_ascii_alphanumeric())?;
    let full = format!("{name}:{tag}");
    if full.len() > MAX_NAME_BYTES {
        return Err(NameRefusal::TooLong);
    }
    let curated = CURATED_LOCAL_MODEL_TAGS
        .iter()
        .find(|c| c.eq_ignore_ascii_case(&full));
    Ok(curated.map_or(full, |c| (*c).to_owned()))
}

/// One of the name and the tag: starts with a letter or a digit, then letters,
/// digits, '.', '_' and '-'. `plain` says which letters and digits.
fn check_part(part: &str, plain: fn(u8) -> bool) -> Result<(), NameRefusal> {
    let mut bytes = part.bytes();
    let Some(first) = bytes.next() else {
        return Err(NameRefusal::EmptyPart);
    };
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
            ("llama3.1:8b-instruct-q4_K_M", "llama3.1:8b-instruct-q4_K_M"),
            ("library/mistral:7B", "mistral:7B"),
            ("m:Latest", "m:Latest"),
            ("m:Q4", "m:Q4"),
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
            ("LLAMA3.2:3B", UpperCase),
            ("Qwen2.5:7b-instruct-q4_K_M", UpperCase),
            ("library/Mistral:7b", UpperCase),
            ("Library/llama3.2", UpperCase),
            ("ll\u{430}ma3.2", NonAscii),
            ("llama3.2:\u{fb01}", NonAscii),
            ("gpt-oss:cloud", Cloud),
            ("gpt-oss:20b-cloud", Cloud),
            ("library/gpt-oss:cloud", Cloud),
            ("gpt-oss:Cloud", Cloud),
            ("gpt-oss:20b-CLOUD", Cloud),
            ("x:cLoUd", Cloud),
            (":Cloud", Cloud),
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

    /// Ollama sees one model, so a `LibraryModelName` does too.
    #[test]
    fn names_that_differ_only_in_case_are_one_name() {
        use std::collections::{BTreeSet, HashSet};
        let upper = LibraryModelName::parse("m:8b-Q4_K_M").unwrap();
        let lower = LibraryModelName::parse("m:8b-q4_k_m").unwrap();
        assert_eq!(upper, lower);
        assert_eq!(upper.cmp(&lower), Ordering::Equal);
        assert_ne!(upper.as_str(), lower.as_str(), "each keeps its spelling");
        let both = [upper.clone(), lower];
        assert_eq!(both.iter().collect::<HashSet<_>>().len(), 1);
        assert_eq!(both.iter().collect::<BTreeSet<_>>().len(), 1);
        // Order folds too: "B" sorts before "a" as bytes.
        let b = LibraryModelName::parse("m:B").unwrap();
        let a = LibraryModelName::parse("m:a").unwrap();
        assert!(a < b);
        assert_ne!(upper, a);
    }

    /// A curated tag in another case is the curated model, not a second one.
    #[test]
    fn a_curated_tag_in_another_case_becomes_the_curated_tag() {
        for tag in CURATED_LOCAL_MODEL_TAGS {
            let (model, version) = tag.split_once(':').unwrap();
            let typed = format!("{model}:{}", version.to_ascii_uppercase());
            assert_ne!(typed, *tag);
            for input in [typed.clone(), format!("library/{typed}")] {
                let name = LibraryModelName::parse(&input).unwrap();
                assert_eq!(name.as_str(), *tag, "{input}");
            }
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
            "a", "b", "z", "0", "7", "A", "Q", "\u{e9}", " ", "\n", "/", "\\", ":", ".", "..", "@",
            "-", "_", "%", "~", "://", "library/", "cloud", "-cloud", "latest",
        ];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % below as u64) as usize
        };
        let (mut accepted, mut refused, mut capitals) = (0_u32, 0_u32, 0_u32);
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
                    part.starts_with(|c: char| c.is_ascii_alphanumeric()),
                    "{input:?} -> {name:?}"
                );
                assert!(
                    part.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                    "{input:?} -> {name:?}"
                );
            }
            assert!(
                !model.bytes().any(|b| b.is_ascii_uppercase()),
                "{input:?} -> {name:?}"
            );
            capitals += u32::from(tag.bytes().any(|b| b.is_ascii_uppercase()));
            assert!(!is_cloud_model_tag(&name), "{input:?} -> {name:?}");
            let typed = input.strip_prefix(OFFICIAL_PREFIX).unwrap_or(&input);
            assert!(name.starts_with(typed), "{input:?} -> {name:?}");
            assert_eq!(check(&name), Ok(name.clone()), "{input:?}");
        }
        assert!(
            accepted > 1_000 && refused > 1_000 && capitals > 100,
            "{accepted} {refused} {capitals}: the generator must reach all three"
        );
    }
}
