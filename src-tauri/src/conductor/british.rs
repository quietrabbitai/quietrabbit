// src-tauri/src/conductor/british.rs
//
// items.id=1105: the writing model spells the American way. A user who writes
// British English, or whose computer is set to it, gets a draft converted by
// code, so the tested wording stays as it is. A closed word list: nothing is
// guessed. Capitalised words (names) and words the user typed stay.

use std::collections::HashSet;

/// American, British.
const WORDS: &[(&str, &str)] = &[
    ("apologize", "apologise"),
    ("apologized", "apologised"),
    ("apologizes", "apologises"),
    ("apologizing", "apologising"),
    ("behavior", "behaviour"),
    ("behaviors", "behaviours"),
    ("canceled", "cancelled"),
    ("canceling", "cancelling"),
    ("center", "centre"),
    ("centered", "centred"),
    ("centers", "centres"),
    ("color", "colour"),
    ("colored", "coloured"),
    ("colorful", "colourful"),
    ("colors", "colours"),
    ("favor", "favour"),
    ("favorite", "favourite"),
    ("favorites", "favourites"),
    ("flavor", "flavour"),
    ("flavors", "flavours"),
    ("harbor", "harbour"),
    ("honor", "honour"),
    ("honored", "honoured"),
    ("humor", "humour"),
    ("labor", "labour"),
    ("mom", "mum"),
    ("neighbor", "neighbour"),
    ("neighborhood", "neighbourhood"),
    ("neighboring", "neighbouring"),
    ("neighborly", "neighbourly"),
    ("neighbors", "neighbours"),
    ("odor", "odour"),
    ("odors", "odours"),
    ("organize", "organise"),
    ("organized", "organised"),
    ("organizes", "organises"),
    ("organizing", "organising"),
    ("realize", "realise"),
    ("realized", "realised"),
    ("realizes", "realises"),
    ("realizing", "realising"),
    ("recognize", "recognise"),
    ("recognized", "recognised"),
    ("recognizes", "recognises"),
    ("recognizing", "recognising"),
    ("theater", "theatre"),
    ("theaters", "theatres"),
    ("traveled", "travelled"),
    ("traveler", "traveller"),
    ("traveling", "travelling"),
];

/// British forms that Americans also write, so they show nothing.
const SHARED: &[&str] = &["cancelled", "cancelling"];

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphabetic())
        .filter(|w| !w.is_empty())
}

/// Whether the locale name is one that spells the British way.
fn british_locale(locale: &str) -> bool {
    ["en_GB", "en_IE", "en_AU", "en_NZ", "en_IN"]
        .iter()
        .any(|p| locale.starts_with(p))
}

/// The computer's text locale, by the usual precedence of its variables.
fn system_locale() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .unwrap_or_default()
}

/// `draft` in British spelling when the user's messages or the computer ask for
/// it, otherwise unchanged.
pub fn for_user(draft: &str, typed: &[String]) -> String {
    convert(draft, typed, &system_locale())
}

fn convert(draft: &str, typed: &[String], locale: &str) -> String {
    let theirs: HashSet<String> = typed
        .iter()
        .flat_map(|t| words(t))
        .map(str::to_lowercase)
        .collect();
    let wrote_british = WORDS
        .iter()
        .any(|(_, b)| !SHARED.contains(b) && theirs.contains(*b));
    if !wrote_british && !british_locale(locale) {
        return draft.to_owned();
    }
    let mut out = String::with_capacity(draft.len() + 8);
    let mut rest = draft;
    while let Some(start) = rest.find(char::is_alphabetic) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest
            .find(|c: char| !c.is_alphabetic())
            .unwrap_or(rest.len());
        let word = &rest[..end];
        // Only a word in small letters is converted: a capital may be a name.
        let british = WORDS
            .iter()
            .find(|(a, _)| *a == word && !theirs.contains(*a));
        out.push_str(british.map_or(word, |(_, b)| *b));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::convert;

    fn typed(t: &str) -> Vec<String> {
        vec![t.to_owned()]
    }

    #[test]
    fn converts_when_the_user_writes_british_or_the_computer_is_set_to_it() {
        let draft = "My neighbor's color chart, near Color Street.\nThe odor stays.";
        let want = "My neighbour's colour chart, near Color Street.\nThe odour stays.";
        assert_eq!(convert(draft, &typed("about my neighbour"), ""), want);
        assert_eq!(convert(draft, &typed("about the man"), "en_GB.UTF-8"), want);
        assert_eq!(
            convert(draft, &typed("about the man"), "en_US.UTF-8"),
            draft
        );
        // "cancelled" is written on both sides of the sea.
        assert_eq!(convert(draft, &typed("I cancelled it"), ""), draft);
    }

    #[test]
    fn a_word_the_user_typed_stays() {
        assert_eq!(
            convert("the color theater", &typed("the color one"), "en_GB"),
            "the color theatre"
        );
    }
}
