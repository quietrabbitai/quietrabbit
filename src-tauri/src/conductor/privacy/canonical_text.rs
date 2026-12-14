// src-tauri/src/conductor/privacy/canonical_text.rs
//
// COND2-9 (handoff 4 task 10): Gate 2 and the carry scan compare a stored value with
// prompt or reply text. The same visible text can arrive in two Unicode forms: "é" as
// one code point (NFC) or as "e" plus a combining acute (NFD), from a keyboard, an IME,
// a copy from a macOS file name or a model's output. Both comparisons now run on the
// NFC form of both sides, so canonically equivalent text matches.
//
// OFFSETS. The carry scan reports byte ranges of the ORIGINAL text (spans are shown to
// the user and removal edits the original prompt), so `nfc_with_sources` keeps, for
// every NFC character, the byte range of the original cluster it came from. A cluster
// is a starter and the non-starters after it; a boundary is placed only before a
// starter that does not compose with the character before it. The concatenated NFC
// of the clusters is checked against the NFC of the whole text, and on any difference
// (a composition that crosses a cluster) the caller falls back to the original text,
// which is the behaviour before this change.

use unicode_normalization::char::{canonical_combining_class, compose};
use unicode_normalization::UnicodeNormalization;

/// The NFC form of `text`.
pub fn nfc(text: &str) -> String {
    text.nfc().collect()
}

/// Every NFC character of `text` with the byte range (start, end) of the original
/// cluster it came from, or None when the clusters do not reproduce the NFC of the
/// whole text (see the header).
pub fn nfc_with_sources(text: &str) -> Option<Vec<(char, usize, usize)>> {
    let mut out: Vec<(char, usize, usize)> = Vec::with_capacity(text.len());
    let mut seg_start = 0usize;
    // The last NFC character of the cluster being built: a starter may compose with
    // it (Hangul LV and T), not only with the raw character before.
    let mut prev: Option<char> = None;
    let push_segment = |out: &mut Vec<(char, usize, usize)>, s: usize, e: usize| {
        for c in text[s..e].nfc() {
            out.push((c, s, e));
        }
    };
    for (i, c) in text.char_indices() {
        let boundary = match prev {
            None => false,
            Some(p) => canonical_combining_class(c) == 0 && compose(p, c).is_none(),
        };
        if boundary {
            push_segment(&mut out, seg_start, i);
            seg_start = i;
        }
        let end = i + c.len_utf8();
        prev = text[seg_start..end].nfc().last();
    }
    if seg_start < text.len() {
        push_segment(&mut out, seg_start, text.len());
    }
    let joined: String = out.iter().map(|(c, _, _)| *c).collect();
    (joined == nfc(text)).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_point_at_the_original_clusters() {
        let text = "ae\u{0301}b";
        let s = nfc_with_sources(text).unwrap();
        assert_eq!(s, [('a', 0, 1), ('\u{e9}', 1, 4), ('b', 4, 5)]);
        // Hangul jamo compose across starters: one cluster.
        let jamo = "\u{1100}\u{1161}\u{11a8}x";
        let s = nfc_with_sources(jamo).unwrap();
        assert_eq!(s[0], ('\u{ac01}', 0, 9));
        assert_eq!(s[1], ('x', 9, 10));
        assert!(nfc_with_sources("").unwrap().is_empty());
    }
}
