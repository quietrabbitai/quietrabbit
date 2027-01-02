// items.id=263 U1: what code keeps of a model's answer. Nothing the model wrote is
// trusted:
//   * a fact not about the user, or not true now, is dropped;
//   * the quote must stand in the passage and the value in the quote (case,
//     spaces and apostrophes evened), so nothing made up can be offered. This does
//     NOT stop a fact about someone else written in the user's words, or text the
//     user typed out for someone else (plan, measured);
//   * the fixed-pattern check of decisions.id=1012 runs on the label and value and
//     on the quote: a password, PIN, key, recovery phrase or card security code is
//     never offered and only its kind is kept, so the user can be told; a card,
//     passport, bank account or ID number is offered as held, to be asked about
//     before it is saved (U2) and kept in the waiting list as its kind only (U4);
//   * the level comes from the label words (extract.rs classify_sensitivity:
//     Personal unless the words say medical or financial), and the user can
//     change it on the card;
//   * the label is mapped to a catalogued name where one fits (labels.rs).
// Pure.

use crate::conductor::privacy::high_risk::{locate, Class, Kind};
use crate::persistence::held_fact_store::{judge, Typed};

use super::labels::{self, MAX_LABEL_CHARS};
use super::prompt::{About, RawFact, When};

/// The longest value kept, in characters.
pub const MAX_VALUE_CHARS: usize = 300;

/// A fact the user may be offered. Holds the user's words: never logged.
#[derive(Clone, PartialEq, Eq)]
pub struct ProposedFact {
    /// The words of the passage that state it. Kept in memory for the card only;
    /// the waiting list never stores it.
    pub quote: String,
    pub label: String,
    pub value: String,
    /// general, personal, medical or financial (save_personal_field's words).
    pub sensitivity: &'static str,
    /// A card, passport, bank account or ID number: asked about before it is saved.
    pub held: Option<Kind>,
}

impl std::fmt::Debug for ProposedFact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProposedFact")
            .field("sensitivity", &self.sensitivity)
            .field("held", &self.held)
            .finish_non_exhaustive()
    }
}

/// What code kept of one answer, and how much it dropped (numbers only).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Screened {
    pub facts: Vec<ProposedFact>,
    /// Kinds found and never offered (secrets, card security codes), each once.
    pub not_saved: Vec<Kind>,
    /// Facts not about the user, or not true now.
    pub not_about_now: u32,
    /// Facts whose quote or value is not in the user's words, or that are empty
    /// or too long.
    pub ungrounded: u32,
}

/// Case, spaces and apostrophes evened, for the grounding check.
pub fn normalise(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{02BC}' | '`' | '\u{00B4}' => '\'',
            '\u{201C}' | '\u{201D}' => '"',
            c => c,
        })
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `quote` stands in the passage and `value` in the quote, both evened and
/// as whole words: "Bath" does not stand in "Bathurst".
pub fn grounded(passage: &str, quote: &str, value: &str) -> bool {
    let (passage, quote, value) = (normalise(passage), normalise(quote), normalise(value));
    !quote.is_empty()
        && !value.is_empty()
        && has_words(&passage, &quote)
        && has_words(&quote, &value)
}

/// Whether `needle` stands in `hay` with no letter or digit glued to either end.
fn has_words(hay: &str, needle: &str) -> bool {
    let glued = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let starts = needle.chars().next().is_some_and(char::is_alphanumeric);
    let ends = needle
        .chars()
        .next_back()
        .is_some_and(char::is_alphanumeric);
    hay.match_indices(needle).any(|(at, _)| {
        let before = hay[..at].chars().next_back();
        let after = hay[at + needle.len()..].chars().next();
        !(starts && glued(before)) && !(ends && glued(after))
    })
}

/// Keep what code allows of `raw`, read from `passage`.
pub fn screen(passage: &str, raw: Vec<RawFact>) -> Screened {
    let mut out = Screened::default();
    let not_saved = |out: &mut Screened, kind: Kind| {
        if !out.not_saved.contains(&kind) {
            out.not_saved.push(kind);
        }
    };
    for fact in raw {
        // The fixed patterns first, whatever else is wrong with the fact: a secret
        // the model copied is never offered, and the user who asked is told.
        let in_quote = locate(&fact.quote)
            .into_iter()
            .map(|h| h.kind)
            .find(|k| k.class() != Class::HighRisk);
        let judged = judge(&fact.label, &fact.value, false);
        if let Typed::NotSaved(kind) = judged {
            not_saved(&mut out, kind);
            continue;
        }
        if let Some(kind) = in_quote {
            not_saved(&mut out, kind);
            continue;
        }
        // A label is a name, never a detail: one holding a number of the fixed
        // patterns is not offered. A value the label check let through (a vetoing
        // label word) is still held when the patterns find a number in it.
        if !locate(&fact.label).is_empty() {
            out.ungrounded += 1;
            continue;
        }
        let in_value = locate(&fact.value)
            .into_iter()
            .map(|h| h.kind)
            .find(|k| k.class() == Class::HighRisk);
        if fact.about != About::TheUser || fact.when != When::Now {
            out.not_about_now += 1;
            continue;
        }
        let label = fact.label.trim();
        let value = fact.value.trim();
        if label.is_empty()
            || label.chars().count() > MAX_LABEL_CHARS
            || value.chars().count() > MAX_VALUE_CHARS
            || !grounded(passage, &fact.quote, value)
        {
            out.ungrounded += 1;
            continue;
        }
        let label = labels::canonical(label);
        let held = match judged {
            Typed::Mark(kind) => Some(kind),
            _ => in_value,
        };
        let duplicate = out.facts.iter().any(|f| {
            labels::label_key(&f.label) == labels::label_key(&label)
                && normalise(&f.value) == normalise(value)
        });
        if duplicate {
            continue;
        }
        out.facts.push(ProposedFact {
            quote: fact.quote.trim().to_owned(),
            sensitivity: crate::conductor::extract::classify_sensitivity(&label),
            label,
            value: value.to_owned(),
            held,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(quote: &str, label: &str, value: &str) -> RawFact {
        RawFact {
            quote: quote.to_owned(),
            label: label.to_owned(),
            value: value.to_owned(),
            about: About::TheUser,
            when: When::Now,
        }
    }

    const SAID: &str = "Hi! I\u{2019}m Robin and I  work as a Nurse at St Mary\u{2019}s.";

    #[test]
    fn a_fact_in_the_users_words_is_kept_with_its_level_and_label() {
        let kept = screen(
            SAID,
            vec![raw("I work as a nurse at St Mary's", "Job title", "nurse")],
        );
        assert_eq!(kept.facts.len(), 1);
        let f = &kept.facts[0];
        assert_eq!(f.label, "job_title");
        assert_eq!(f.value, "nurse");
        assert_eq!(f.sensitivity, "personal");
        assert_eq!(f.held, None);
        let medical = screen(
            "I'm allergic to penicillin.",
            vec![raw("allergic to penicillin", "allergy", "penicillin")],
        );
        assert_eq!(medical.facts[0].sensitivity, "medical");
    }

    /// Nothing made up is offered: a value not in the quote, a quote not in the
    /// passage, an empty or over-long one.
    #[test]
    fn a_value_not_in_the_message_is_dropped() {
        let kept = screen(
            SAID,
            vec![
                raw("I work as a nurse", "job", "doctor"),
                raw("I work as a surgeon", "job", "surgeon"),
                raw("", "job", "nurse"),
                raw("I work as a nurse", "", "nurse"),
                raw(
                    "I work as a nurse",
                    &"x".repeat(MAX_LABEL_CHARS + 1),
                    "nurse",
                ),
            ],
        );
        assert!(kept.facts.is_empty());
        assert_eq!(kept.ungrounded, 5);
    }

    #[test]
    fn someone_elses_fact_and_a_past_or_wished_one_are_dropped() {
        let mut other = raw("I work as a Nurse", "job", "Nurse");
        other.about = About::SomeoneElse;
        let mut past = raw("I work as a Nurse", "job", "Nurse");
        past.when = When::Past;
        let mut wish = raw("I work as a Nurse", "job", "Nurse");
        wish.when = When::WishOrPlan;
        let kept = screen(SAID, vec![other, past, wish]);
        assert!(kept.facts.is_empty());
        assert_eq!(kept.not_about_now, 3);
    }

    /// A card security code, a password, a PIN or a recovery phrase is never in the
    /// output, only its kind; a card number is offered as held.
    #[test]
    fn a_secret_or_card_code_is_absent_from_the_output() {
        let said =
            "My card is 4111 1111 1111 1111, the CVV is 737 and my password is Rm4!vexed99. \
                    My bank PIN is 4417.";
        let kept = screen(
            said,
            vec![
                raw("the CVV is 737", "card security code", "737"),
                raw("my password is Rm4!vexed99", "password", "Rm4!vexed99"),
                raw("My bank PIN is 4417", "bank pin", "4417"),
                // The value looks harmless; the quote holds the password.
                raw("my password is Rm4!vexed99", "word", "my"),
                raw(
                    "My card is 4111 1111 1111 1111",
                    "card number",
                    "4111 1111 1111 1111",
                ),
            ],
        );
        assert_eq!(kept.facts.len(), 1);
        assert_eq!(kept.facts[0].held, Some(Kind::CardNumber));
        assert_eq!(
            kept.not_saved,
            vec![Kind::SecurityCode, Kind::Password, Kind::Pin]
        );
        let shown = format!("{kept:?}");
        for secret in ["737", "Rm4!vexed99", "4417", "4111"] {
            assert!(!shown.contains(secret), "{secret}");
            assert!(
                kept.facts
                    .iter()
                    .all(|f| f.held.is_some() || !f.value.contains(secret)),
                "{secret}"
            );
        }
    }

    /// A label holding a number of the fixed patterns is not offered; a value whose
    /// label word vetoed the label check is still held when it holds a card number.
    #[test]
    fn a_number_in_a_label_or_behind_a_veto_word_is_never_plain() {
        let said = "My old card 4111 1111 1111 1111 is cancelled.";
        let kept = screen(
            said,
            vec![
                raw(said, "card 4111 1111 1111 1111", "cancelled"),
                raw(said, "passport office note", "4111 1111 1111 1111"),
            ],
        );
        assert_eq!(kept.ungrounded, 1);
        assert_eq!(kept.facts.len(), 1);
        assert_eq!(kept.facts[0].held, Some(Kind::CardNumber));
    }

    /// A secret the label names, in words the patterns do not read in the quote
    /// ("door code"), is still never offered: the label check alone catches it.
    #[test]
    fn a_secret_named_only_by_its_label_is_never_offered() {
        let said = "The door code at work is 4417.";
        let kept = screen(
            said,
            vec![raw("door code at work is 4417", "office door pin", "4417")],
        );
        assert!(kept.facts.is_empty());
        assert_eq!(kept.not_saved, vec![Kind::Pin]);
    }

    #[test]
    fn the_same_fact_twice_is_offered_once() {
        let kept = screen(
            "I live in Bath. Yes, I live in bath.",
            vec![
                raw("I live in Bath", "city", "Bath"),
                raw("I live in bath", "home city", "bath"),
            ],
        );
        assert_eq!(kept.facts.len(), 1);
        assert_eq!(kept.facts[0].label, "location_city");
    }

    #[test]
    fn evening_covers_case_spaces_and_apostrophes() {
        assert!(grounded(SAID, "I'm Robin", "robin"));
        assert!(grounded(SAID, "st mary's", "MARY'S"));
        assert!(!grounded(SAID, "I'm Robin", "Rob in"));
    }

    /// A value must stand as whole words in its quote, and the quote in the
    /// message: part of a word is not the user's fact.
    #[test]
    fn a_value_inside_another_word_is_not_grounded() {
        let said = "I moved to Bathurst in May, and my son is called Samuel.";
        assert!(!grounded(said, "I moved to Bathurst", "Bath"));
        assert!(!grounded(said, "my son is called Sam", "Sam"));
        assert!(grounded(said, "I moved to Bathurst", "Bathurst"));
        assert!(grounded(said, "my son is called Samuel.", "Samuel"));
        assert!(grounded(
            "Call me at 07700 900123.",
            "at 07700 900123",
            "07700 900123"
        ));
        assert!(!grounded("Order 1234567", "Order 1234567", "123456"));
    }
}
