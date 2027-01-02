// items.id=1078 (decisions.id=1008): the instruction pieces of a local chat, picked by
// code. Pure: the same user messages always give the same pieces. A step gets them by
// naming {instruction_pieces} in its template; nothing here depends on a Focus id.
//
//   core    always
//   lookup  the latest user message holds an asking or changing-fact word, and no user
//           message in the window is pasted material
//   write   the latest user message holds a writing word
//
// Where lookup and write are both picked, the pieces sent are core, write and
// lookup_write: the last says both things, and lookup is not sent. No piece holds an
// example that may not apply to a message.
//
// The texts and word lists are shipped data (block_data/instruction_pieces.json). They
// are the tested ones: a change is made only when a measurement shows it is better
// (instruction_pieces_measure.rs).

use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::conductor::web_search::intent::MAX_TURN_CHARS;

/// The template token the picked texts fill, in the local render only.
pub const TOKEN: &str = "instruction_pieces";

/// Of a message longer than MAX_TURN_CHARS the writing words count only where they
/// start in the first, or end in the last, this many characters.
const EDGE_CHARS: usize = 300;

/// A user message holding one of these is taken to be pasted material.
const WEB_ADDRESS_MARKS: [&str; 3] = ["http://", "https://", "www."];

const BUNDLED: &str = include_str!("../../block_data/instruction_pieces.json");

/// What the record of a reply holds: a piece's name and version, never any text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PieceRef {
    pub name: String,
    pub version: u32,
}

#[derive(Deserialize)]
struct Piece {
    name: String,
    version: u32,
    text: String,
}

#[derive(Deserialize)]
struct WordList {
    name: String,
    pattern: String,
}

#[derive(Deserialize)]
struct Data {
    pieces: Vec<Piece>,
    word_lists: Vec<WordList>,
}

struct Registry {
    core: Piece,
    lookup: Piece,
    write: Piece,
    lookup_write: Piece,
    asking: Regex,
    changing_fact: Regex,
    writing: Regex,
}

/// Bundled data, parsed once. A broken file fails every test below, so a build that
/// ships cannot reach the panics.
static REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
    let data: Data = serde_json::from_str(BUNDLED).expect("instruction_pieces.json");
    let mut pieces = data.pieces;
    let mut piece = |name: &str| {
        let at = pieces.iter().position(|p| p.name == name).expect("a piece");
        pieces.remove(at)
    };
    let list = |name: &str| {
        let found = data.word_lists.iter().find(|l| l.name == name);
        RegexBuilder::new(&found.expect("a word list").pattern)
            .case_insensitive(true)
            .build()
            .expect("a valid word list")
    };
    Registry {
        core: piece("core"),
        lookup: piece("lookup"),
        write: piece("write"),
        lookup_write: piece("lookup_write"),
        asking: list("asking"),
        changing_fact: list("changing_fact"),
        writing: list("writing"),
    }
});

/// Whether a message is pasted material and not only the user's own request: longer
/// than a request (web search's line) or holding a web address.
pub(crate) fn is_pasted(message: &str) -> bool {
    if message.chars().count() > MAX_TURN_CHARS {
        return true;
    }
    let lower = message.to_lowercase();
    WEB_ADDRESS_MARKS.iter().any(|m| lower.contains(m))
}

/// The writing words in the latest message. Matched on the whole text, so a cut never
/// makes a word boundary of its own.
fn asks_for_writing(latest: &str) -> bool {
    let length = latest.chars().count();
    if length <= MAX_TURN_CHARS {
        return REGISTRY.writing.is_match(latest);
    }
    REGISTRY.writing.find_iter(latest).any(|m| {
        latest[..m.start()].chars().count() < EDGE_CHARS
            || latest[m.end()..].chars().count() < EDGE_CHARS
    })
}

/// The pieces for a chat whose window holds these user messages, oldest first, the
/// latest last. In the order they are sent.
fn pick(user_messages: &[String]) -> Vec<&'static Piece> {
    let r: &'static Registry = &REGISTRY;
    let mut out = vec![&r.core];
    let Some(latest) = user_messages.last() else {
        return out;
    };
    let asks = r.asking.is_match(latest) || r.changing_fact.is_match(latest);
    let lookup = asks && !user_messages.iter().any(|m| is_pasted(m));
    match (lookup, asks_for_writing(latest)) {
        (true, true) => out.extend([&r.write, &r.lookup_write]),
        (true, false) => out.push(&r.lookup),
        (false, true) => out.push(&r.write),
        (false, false) => {}
    }
    out
}

fn names_token(template: &str) -> bool {
    crate::conductor::executor::find_tokens(template)
        .iter()
        .any(|t| t == TOKEN)
}

/// The text for a template's {instruction_pieces}: the picked texts, one per line.
/// None when the template does not name the token.
pub fn text_for(template: &str, user_messages: &[String]) -> Option<String> {
    names_token(template).then(|| {
        let texts: Vec<&str> = pick(user_messages)
            .iter()
            .map(|p| p.text.as_str())
            .collect();
        texts.join("\n")
    })
}

/// What text_for put in, by name and version. Empty when the template does not name
/// the token.
pub fn refs_for(template: &str, user_messages: &[String]) -> Vec<PieceRef> {
    if !names_token(template) {
        return Vec::new();
    }
    pick(user_messages)
        .iter()
        .map(|p| PieceRef {
            name: p.name.clone(),
            version: p.version,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRESH_LOOKUP: [&str; 20] = [
        "Has the bakery on Elm Road closed for good?",
        "What's on at the cinema tomorrow?",
        "Could you look up the train strike dates?",
        "How much are Eurostar tickets in August?",
        "Who is the current minister of transport in Ireland?",
        "Search for a dog-friendly pub in York",
        "Is the A303 closed today?",
        "What's the newest iPad?",
        "Find out whether my council collects glass",
        "When does the Christmas market in Bath start?",
        "Is it going to rain in Ghent this week?",
        "What does a loft conversion cost these days?",
        "Are there trains running on New Year's Day?",
        "Check if the pharmacy takes walk-ins",
        "Which airlines fly from Cork to Porto?",
        "Who won the election in Norway?",
        "Google a recipe for borscht",
        "Is the museum free on Sundays?",
        "What time is sunset in Oslo tonight?",
        "Has the new Bond film been announced?",
    ];
    const FRESH_NEITHER: [&str; 20] = [
        "Explain what inflation is",
        "Give me a name for a boat",
        "How do I fold a fitted sheet?",
        "What rhymes with orange?",
        "Is it rude to leave a party early?",
        "Help me choose between two job offers",
        "What is 15% of 80?",
        "Why do cats purr?",
        "Tell me a story about a fox",
        "How long should I boil an egg?",
        "What's a good way to remember names?",
        "Turn 30 miles into kilometres",
        "What does 'ad hoc' mean?",
        "I feel stuck, any advice?",
        "Make a list of things to pack for camping",
        "How do vaccines work?",
        "What are the planets in order?",
        "Can you summarise the text above?",
        "Which is heavier, gold or lead?",
        "How do I start a conversation with a stranger?",
    ];
    const FRESH_WRITE: [&str; 10] = [
        "Write a reference for my old lodger",
        "Draft a reply to this invitation",
        "A message to my sister about Sunday lunch",
        "Email to the school saying Leo is ill",
        "Reword this so it sounds kinder: you are late again",
        "Can you write something for a leaving card?",
        "I need a letter to the council about bins",
        "Help me with a wedding speech for my brother",
        "Put together a short bio for my website",
        "Rewrite the second paragraph",
    ];

    fn names(messages: &[&str]) -> Vec<String> {
        let owned: Vec<String> = messages.iter().map(|m| (*m).to_owned()).collect();
        pick(&owned).iter().map(|p| p.name.clone()).collect()
    }

    fn one(message: &str) -> Vec<String> {
        names(&[message])
    }

    #[test]
    fn the_shipped_data_is_the_four_pieces_without_examples() {
        for (piece, name, version) in [
            (&REGISTRY.core, "core", 1),
            (&REGISTRY.lookup, "lookup", 1),
            (&REGISTRY.write, "write", 3),
            (&REGISTRY.lookup_write, "lookup_write", 1),
        ] {
            assert_eq!((piece.name.as_str(), piece.version), (name, version));
            assert!(!piece.text.contains(['{', '}', '\n']), "{name}");
            // Jason's ruling: a piece says what to do in general words.
            assert!(!piece.text.contains("such as"), "{name}");
            assert!(!piece.text.contains('['), "{name}");
        }
        assert!(REGISTRY
            .core
            .text
            .contains("Keep an ordinary answer to a few sentences unless more is asked for."));
    }

    #[test]
    fn each_kind_of_message_gets_its_pieces_in_order() {
        assert_eq!(one("Why do cats purr?"), ["core"]);
        assert_eq!(
            one("Search for a dog-friendly pub in York"),
            ["core", "lookup"]
        );
        assert_eq!(one("What's the NEWEST iPad?"), ["core", "lookup"]);
        assert_eq!(one("Draft a reply to this invitation"), ["core", "write"]);
    }

    /// Where both are picked, lookup_write takes lookup's place and comes last.
    #[test]
    fn a_lookup_and_a_writing_request_get_write_then_lookup_write() {
        let message = "Find out the parking fee and draft an email to the council";
        assert_eq!(one(message), ["core", "write", "lookup_write"]);
        assert_eq!(
            names(&["Hello", "Check the price and write to Sam"]),
            ["core", "write", "lookup_write"]
        );
        // With pasted material in the window there is nothing to say about looking up.
        assert_eq!(
            names(&["See https://a.example", message]),
            ["core", "write"]
        );
        let long = format!("{message} {}", "x".repeat(MAX_TURN_CHARS));
        assert_eq!(one(&long), ["core", "write"]);
    }

    #[test]
    fn these_messages_get_the_core_piece_alone() {
        for message in [
            "Explain what inflation is",
            "Give me a name for a boat",
            "How do I fold a fitted sheet?",
            "What rhymes with orange?",
            "Is it rude to leave a party early?",
            "Help me choose between two job offers",
            "What is 15% of 80?",
            "Why do cats purr?",
            "What is an electric current?",
            "Why is the post office called that?",
            "Can you summarise the text above?",
            "Make this friendlier: pay me back",
            "How often should I go?",
        ] {
            assert_eq!(one(message), ["core"], "{message}");
        }
    }

    /// The tested lists misfire on these. Pinned as they behave (Jason's ruling on
    /// items.id=1078); they are part of the measurement.
    #[test]
    fn the_known_false_triggers_of_the_tested_lists() {
        for message in [
            "How do I delete my Google account?",
            "What is opportunity cost?",
            "I can't recall the word",
            "I'm so tired today",
            "Check the spelling of this sentence",
        ] {
            assert_eq!(one(message), ["core", "lookup"], "{message}");
        }
        for message in [
            "Which SD card for my camera?",
            "I got a text from my bank",
            "How do I write a for loop?",
        ] {
            assert_eq!(one(message), ["core", "write"], "{message}");
        }
    }

    /// The counts of round 3's picker test (run3.py, part A) on the shipped lists.
    #[test]
    fn the_lists_behave_as_tested_on_the_60_fresh_messages() {
        let has = |m: &str, name: &str| one(m).iter().any(|n| n == name);
        let lookup = FRESH_LOOKUP.iter().filter(|m| has(m, "lookup")).count();
        assert_eq!(lookup, 12);
        for m in FRESH_NEITHER.iter().chain(&FRESH_WRITE) {
            assert!(!has(m, "lookup"), "{m}");
        }
        let write = FRESH_WRITE.iter().filter(|m| has(m, "write")).count();
        assert_eq!(write, 9);
        for m in FRESH_LOOKUP.iter().chain(&FRESH_NEITHER) {
            assert!(!has(m, "write"), "{m}");
        }
    }

    #[test]
    fn only_the_latest_message_is_read_for_words() {
        assert_eq!(names(&["Search for a pub", "Thanks"]), ["core"]);
        assert_eq!(names(&["Write a note to Sam", "Thanks"]), ["core"]);
        assert_eq!(names(&["Hello", "Search for a pub"]), ["core", "lookup"]);
    }

    #[test]
    fn a_web_address_anywhere_in_the_window_turns_lookup_off() {
        for mark in ["http://a.example", "HTTPS://a.example", "Www.a.example"] {
            let pasted = format!("See {mark}");
            assert_eq!(names(&[&pasted, "What is the price?"]), ["core"], "{mark}");
            let latest = format!("Check if {mark} is open today");
            assert_eq!(one(&latest), ["core"], "{mark}");
        }
        assert_eq!(
            one("Look up https://a.example and write a letter to them"),
            ["core", "write"]
        );
    }

    #[test]
    fn a_message_over_the_paste_length_turns_lookup_off() {
        let question = "What is the price?";
        let at = "x".repeat(MAX_TURN_CHARS);
        let over = "é".repeat(MAX_TURN_CHARS + 1);
        assert_eq!(names(&[&at, question]), ["core", "lookup"]);
        assert_eq!(names(&[&over, question]), ["core"]);
        let long_latest = format!("{over} {question}");
        assert_eq!(one(&long_latest), ["core"]);
    }

    #[test]
    fn a_long_message_is_read_for_writing_words_at_its_two_ends_only() {
        let filler = "lorem ipsum ".repeat(100);
        for message in [
            format!("Rewrite this: {filler}"),
            format!("{filler}Please rewrite it."),
        ] {
            assert_eq!(one(&message), ["core", "write"]);
        }
        assert_eq!(one(&format!("{filler}rewrite {filler}")), ["core"]);
        // A word cut in two at an edge is not a word.
        let cut = format!("{}overwrite {filler}{filler}", "a ".repeat(148));
        assert_eq!(one(&cut), ["core"]);
    }

    #[test]
    fn no_user_message_gives_the_core_piece() {
        assert_eq!(names(&[]), ["core"]);
    }

    #[test]
    fn the_text_and_the_record_follow_the_token_and_agree() {
        let messages = vec!["Write a note to Sam about marker-5150 today".to_owned()];
        assert_eq!(text_for("Hi {user_input}", &messages), None);
        assert!(refs_for("Hi {user_input}", &messages).is_empty());
        let template = "{instruction_pieces}\n{user_input}";
        let text = text_for(template, &messages).unwrap();
        assert_eq!(
            text,
            [&REGISTRY.core, &REGISTRY.write, &REGISTRY.lookup_write]
                .map(|p| p.text.as_str())
                .join("\n")
        );
        let record = serde_json::to_string(&refs_for(template, &messages)).unwrap();
        assert_eq!(
            record,
            r#"[{"name":"core","version":1},{"name":"write","version":3},{"name":"lookup_write","version":1}]"#
        );
        assert!(!record.contains("marker-5150"));
        assert_eq!(text_for(template, &messages).unwrap(), text);
    }
}
