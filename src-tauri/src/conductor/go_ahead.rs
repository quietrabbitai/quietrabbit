// src-tauri/src/conductor/go_ahead.rs
//
// items.id=906: whether the user's latest message says to go ahead with what has been
// given, so no further question is asked about the document. CODE decides, never the
// model: its `proceed` key is not read.
//
// THE RULE, deliberately narrow. The message is split into sentences on . ! ? ; : and
// line breaks. A question never counts. A sentence counts only when ALL of it is made
// of optional lead words, one go-ahead phrase and optional tail words, so a sentence
// that merely contains such a phrase ("Tell her to go ahead and book the train") does
// not. A go-ahead the rule misses costs one more question; one it wrongly finds skips
// a question the user would have answered, which is why it errs on the side of asking.
//
// Pure: it keeps and logs nothing.

use std::sync::OnceLock;

use regex::Regex;

const LEAD: &str = r"ok|okay|yes|yeah|sure|fine|please|just|so|then|no|that's all|that is all|that's it|that is it|that's everything|that is everything|nothing else|no more details|i have nothing else|i have nothing more|you can|you may|can you just|that's all i have|that is all i have|that's all i've got|that's everything i have|don't worry about (?:that|it|those)|never mind|nevermind|forget that|skip that|(?:leave (?:those|that|them|it) out|skip (?:those|that|them)) and";

const CORE: &str = r"go ahead|go for it|proceed|carry on|continue|write it up|write it|draft it|do it|just write|start writing|use what you have|use what i gave you|use what i've given you|use that|work with what you have|go with what you have|that's enough|use what you've got|use what you got|do a (?:general|generic|basic|simple) one|write a (?:general|generic|basic|simple) one|make it (?:general|generic)";

const TAIL: &str = r"now|then|please|anyway|thanks|thank you|and write it|and draft it|and write the (?:letter|email|note|story|essay|section|cover letter)|with what you have|with what you've got|with what i gave you|with what i've given you|with what i told you|with that|with this|as it is|as is|without (?:those|that|them)";

fn pattern() -> Option<&'static Regex> {
    static GO: OnceLock<Option<Regex>> = OnceLock::new();
    GO.get_or_init(|| Regex::new(&format!(r"\A(?:(?:{LEAD}) )*(?:{CORE})(?: (?:{TAIL}))*\z")).ok())
        .as_ref()
}

/// Whether some sentence of `message` is a go-ahead.
pub fn is_go_ahead(message: &str) -> bool {
    let Some(go) = pattern() else {
        return false;
    };
    let text = message.to_lowercase().replace('\u{2019}', "'");
    text.split_inclusive(['.', '!', '?', ';', ':', '\n'])
        .filter(|s| !s.ends_with('?'))
        .any(|sentence| {
            let words: String = sentence
                .trim_end_matches(['.', '!', ';', ':', '\n'])
                .chars()
                .map(|c| match c {
                    ',' | '-' | '\u{2013}' | '\u{2014}' | '"' | '\u{201c}' | '\u{201d}' => ' ',
                    other => other,
                })
                .collect();
            let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
            !words.is_empty() && go.is_match(&words)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_sentence_go_ahead_is_found() {
        for message in [
            "Go ahead.",
            "just write it please",
            "That's all I have, use what you've got.",
            "That\u{2019}s all I\u{2019}ve got, use what you\u{2019}ve got",
            "Ok, go ahead and write it",
            "I don't have the details to hand. Write it anyway.",
            "Don't worry about that, just do a general one",
            "Never mind, write a basic one.",
            "no more details, proceed",
            "Leave those out and carry on.",
            "Skip that and write it",
            "Just go ahead without those.",
        ] {
            assert!(is_go_ahead(message), "{message}");
        }
    }

    /// The look-alikes of the 2026-12-23 test set, and ones for the phrases added
    /// after it.
    #[test]
    fn a_look_alike_is_refused() {
        for message in [
            "They told me to go ahead and park there, then fined me anyway.",
            "Tell her to go ahead and book the train without me.",
            "Should I go ahead and post the speaker before they reply?",
            "I write it all down: I keep the prep sheets and order stock.",
            "It's for Devan. Don't write it too long, mention the team misses him.",
            "It's about why some projects do not proceed once funding stops.",
            "Don't worry about that, just do a general clean of the flat.",
            "Don't worry about that.",
            "Should I leave those out and carry on?",
            "Can you use what you've got?",
            "Can you just write it?",
            "Go ahead?",
            "That's all I have in savings.",
            "That's all I have, so I cannot pay the fee.",
            "Leave those out of the letter.",
            "Leave those out and carry on with the repairs, the landlord said.",
            "I told them never mind, carry on as before with the old rate.",
            "They do a general one every spring.",
            "",
            "?!",
        ] {
            assert!(!is_go_ahead(message), "{message}");
        }
    }
}
