//! items.id=1087 P2 (task 162 fix (1)): characters that show nothing. A value
//! hidden among them must not pass a check as a plain text, and what a search card
//! shows must be what is sent.
//!
//! INVISIBLE means Unicode's Default_Ignorable_Code_Point (DerivedCoreProperties):
//! a renderer with no glyph for one draws nothing. A test holds the list equal to
//! the regex crate's table of the same property. Two uses:
//! - `remove`: the text as it is sent (the web search), with the joiners U+200C and
//!   U+200D kept where they stand between two letters, since some scripts need them
//!   inside a word.
//! - `Folded`: the text the fixed patterns read (high_risk), with every invisible
//!   character gone and a map back to the original bytes, so a detail found in it is
//!   a range of the original that covers the invisible characters inside it.

use std::borrow::Cow;

/// Zero width non-joiner and joiner.
const JOINERS: [char; 2] = ['\u{200c}', '\u{200d}'];

/// Whether `c` is a Default_Ignorable_Code_Point (Unicode 16).
pub fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fff8}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// `text` without its invisible characters, but for a joiner that stands between
/// two letters of a word.
pub fn remove(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    // The last character kept, and whether a joiner waits to be kept after it.
    let mut last: Option<char> = None;
    while let Some(c) = chars.next() {
        if !is_invisible(c) {
            out.push(c);
            last = Some(c);
            continue;
        }
        if JOINERS.contains(&c)
            && last.is_some_and(char::is_alphabetic)
            && chars.peek().copied().is_some_and(char::is_alphabetic)
        {
            out.push(c);
        }
    }
    out
}

/// A text with every invisible character taken out, and where each of its bytes
/// stood in the original. Borrowed when there was none to take out. The map holds
/// one entry per run of invisible characters, not one per byte, so a large
/// document with a few of them costs little.
pub struct Folded<'a> {
    text: Cow<'a, str>,
    /// (folded offset, invisible bytes removed before it in all), one per run of
    /// invisible characters, in order. Empty when borrowed.
    shifts: Vec<(usize, usize)>,
}

impl<'a> Folded<'a> {
    pub fn new(original: &'a str) -> Folded<'a> {
        if !original.chars().any(is_invisible) {
            return Folded {
                text: Cow::Borrowed(original),
                shifts: Vec::new(),
            };
        }
        let mut text = String::with_capacity(original.len());
        let mut shifts: Vec<(usize, usize)> = Vec::new();
        let mut removed = 0;
        for c in original.chars() {
            if !is_invisible(c) {
                text.push(c);
                continue;
            }
            removed += c.len_utf8();
            match shifts.last_mut() {
                Some(last) if last.0 == text.len() => last.1 = removed,
                _ => shifts.push((text.len(), removed)),
            }
        }
        Folded {
            text: Cow::Owned(text),
            shifts,
        }
    }

    /// The text the patterns read.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Where folded byte `i` stood in the original: after every invisible character
    /// removed at or before it.
    fn original(&self, i: usize) -> usize {
        let runs = self.shifts.partition_point(|&(at, _)| at <= i);
        i + runs.checked_sub(1).map_or(0, |r| self.shifts[r].1)
    }

    /// The original range of the folded range `start..end` (character boundaries,
    /// `start < end`): from its first character to the end of its last, with every
    /// invisible character between them.
    pub fn range(&self, start: usize, end: usize) -> (usize, usize) {
        if self.shifts.is_empty() || start >= end {
            return (start, end);
        }
        // The byte before `end` is the last byte of a character copied whole.
        (self.original(start), self.original(end - 1) + 1)
    }
}

/// One character of each range of the list, the joiners and the characters task 162
/// named, for the tests of every check that reads through them.
#[cfg(test)]
pub(crate) const SAMPLES: [char; 27] = [
    '\u{ad}',
    '\u{34f}',
    '\u{61c}',
    '\u{115f}',
    '\u{17b4}',
    '\u{180b}',
    '\u{180e}',
    '\u{200b}',
    '\u{200c}',
    '\u{200d}',
    '\u{200e}',
    '\u{202a}',
    '\u{202e}',
    '\u{2060}',
    '\u{2064}',
    '\u{2066}',
    '\u{3164}',
    '\u{fe0f}',
    '\u{feff}',
    '\u{ffa0}',
    '\u{fff0}',
    '\u{1bca0}',
    '\u{1d173}',
    '\u{e0001}',
    '\u{e0041}',
    '\u{e007f}',
    '\u{e0100}',
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sample_is_invisible() {
        assert!(SAMPLES.iter().all(|&c| is_invisible(c)));
    }

    #[test]
    fn the_list_is_default_ignorable_code_point() {
        let property = regex::Regex::new(r"^\p{Default_Ignorable_Code_Point}$").unwrap();
        let mut differ = Vec::new();
        for c in (0..=0x10_FFFF).filter_map(char::from_u32) {
            if is_invisible(c) != property.is_match(c.encode_utf8(&mut [0; 4])) {
                differ.push(format!("U+{:04X}", u32::from(c)));
            }
        }
        assert!(differ.is_empty(), "{differ:?}");
        // No white space is invisible: white space is read as a space.
        assert!(!(0..=0x10_FFFF)
            .filter_map(char::from_u32)
            .any(|c| is_invisible(c) && c.is_whitespace()));
    }

    #[test]
    fn remove_keeps_a_joiner_only_inside_a_word() {
        assert_eq!(remove("a\u{200b}b\u{e0041}c\u{ad}d"), "abcd");
        assert_eq!(remove("a\u{200d}b a\u{200c}b"), "a\u{200d}b a\u{200c}b");
        for text in [
            "1\u{200d}2",
            "a\u{200d} b",
            "\u{200d}a",
            "a\u{200d}",
            "a \u{200c}b",
        ] {
            assert!(!remove(text).contains(JOINERS), "{text:?}");
        }
        // A run of invisible characters keeps no joiner: the letter after the
        // joiner is missing.
        assert_eq!(remove("a\u{200d}\u{200b}b"), "ab");
        assert_eq!(remove("plain text"), "plain text");
    }

    #[test]
    fn a_folded_range_covers_what_stood_inside_it() {
        let original = "x \u{200b}41\u{2060}11\u{e0020}y";
        let folded = Folded::new(original);
        assert_eq!(folded.text(), "x 4111y");
        let start = folded.text().find("4111").unwrap();
        let (s, e) = folded.range(start, start + 4);
        assert_eq!(&original[s..e], "41\u{2060}11");
        // The whole text, invisible characters at both ends included where a
        // range reaches them.
        let (s, e) = folded.range(0, folded.text().len());
        assert_eq!(&original[s..e], original);
        let plain = Folded::new("no change");
        assert_eq!(plain.range(3, 9), (3, 9));
    }

    #[test]
    fn the_map_holds_one_entry_per_run_not_per_byte() {
        let big = format!("\u{feff}{}\u{200b}\u{200b}x", "a".repeat(1 << 20));
        let folded = Folded::new(&big);
        assert_eq!(folded.shifts.len(), 2);
        let x = folded.text().len() - 1;
        assert_eq!(folded.range(x, x + 1), (big.len() - 1, big.len()));
        assert_eq!(folded.range(0, 1), (3, 4));
    }
}
