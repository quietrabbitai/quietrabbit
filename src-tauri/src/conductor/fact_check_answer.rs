//! items.id=908: what an answer to a draft check does to the draft.
//!
//! Code swaps a value itself, so the rest of the draft stays word for word. A model
//! is used only to reword a sentence a value is taken out of, only that sentence is
//! sent to it, and its answer is used only if it passes `accept_rewrite`: otherwise
//! the sentence is deleted.
//!
//! This module is text in, text out: the stores are in fact_check_apply.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::conductor::fact_check::{self, FactKind};
use crate::conductor::fact_check_chat::{CheckItem, CheckRecord, ItemState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// What the draft says is right.
    Keep,
    /// What the user wrote is right.
    Yours,
    /// Take it out.
    Remove,
    /// The user gives the right value.
    Value,
}

/// One answer, about the item at `index` of the check's list.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, specta::Type)]
pub struct CheckAnswer {
    pub index: u32,
    pub choice: Choice,
    /// With `Value` only.
    pub value: Option<String>,
}

/// Never prints the value.
impl std::fmt::Debug for CheckAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckAnswer")
            .field("index", &self.index)
            .field("choice", &self.choice)
            .field("value", &self.value.as_ref().map(|v| v.len()))
            .finish()
    }
}

/// The longest value a user may give.
pub const VALUE_MAX_CHARS: usize = 200;

/// A value the user typed: one line, not blank, not over VALUE_MAX_CHARS.
pub fn clean_value(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()
        && value.chars().count() <= VALUE_MAX_CHARS
        && !value.chars().any(char::is_control))
    .then(|| value.to_owned())
}

/// Every place the draft states `said`, as the check itself finds it, so "$4" is
/// never found inside "$45".
pub fn places(draft: &str, said: &str) -> Vec<Range<usize>> {
    fact_check::check(draft, &[])
        .into_iter()
        .filter(|f| f.said == said)
        .flat_map(|f| f.spans)
        .collect()
}

/// `draft` with each of `spans` replaced by its text. Spans must not overlap.
fn replace_spans(draft: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|(r, _)| r.start);
    let mut out = String::with_capacity(draft.len());
    let mut at = 0;
    for (span, text) in edits {
        if span.start < at {
            continue;
        }
        out.push_str(&draft[at..span.start]);
        out.push_str(&text);
        at = span.end;
    }
    out.push_str(&draft[at..]);
    out
}

const ABBREVIATIONS: &[&str] = &[
    "mr", "mrs", "ms", "mx", "dr", "prof", "st", "rd", "ave", "no", "e.g", "i.e", "a.m", "p.m",
    "approx", "ltd", "co", "inc",
];

/// Whether the full stop at byte `at` ends a sentence.
fn ends_sentence(text: &str, at: usize) -> bool {
    let after = &text[at + 1..];
    if !(after.is_empty() || after.starts_with([' ', '\t', '\n', '\r'])) {
        return false;
    }
    if text.as_bytes()[at] != b'.' {
        return true;
    }
    let word = text[..at]
        .rsplit(|c: char| c.is_whitespace() || c == '(')
        .next()
        .unwrap_or("")
        .to_lowercase();
    let initial = word.chars().count() == 1 && word.chars().all(char::is_alphabetic);
    !initial && !ABBREVIATIONS.contains(&word.as_str())
}

/// The sentence, or line, around `span`, without the spaces before it.
pub fn sentence_around(text: &str, span: &Range<usize>) -> Range<usize> {
    let mut start = 0;
    let mut end = text.len();
    for (i, c) in text.char_indices() {
        let boundary = c == '\n' || (matches!(c, '.' | '!' | '?') && ends_sentence(text, i));
        if !boundary {
            continue;
        }
        if i < span.start {
            start = i + c.len_utf8();
        } else if i >= span.end.saturating_sub(1) {
            end = if c == '\n' { i } else { i + 1 };
            break;
        }
    }
    let lead = text[start..end].len() - text[start..end].trim_start().len();
    start + lead..end
}

/// Whether a model's rewording of `sentence` without the values of `said` may be
/// used: it is one line, not much longer, holds no part of a removed value (the day
/// without its month, the hour of a time, one word of a name), states nothing the
/// rest of the sentence did not, and keeps every other fact and name of it.
pub fn accept_rewrite<S: AsRef<str>>(sentence: &str, rewrite: &str, said: &[S]) -> bool {
    if rewrite.trim().is_empty()
        || rewrite.contains('\n')
        || rewrite.chars().count() > sentence.chars().count() + 20
    {
        return false;
    }
    // Everything below is judged against the sentence with the values cut out, so a
    // removed value supports nothing.
    let without = cut_out(sentence, said);
    let count = |all: &[String], part: &String| all.iter().filter(|t| *t == part).count();
    let (now, rest) = (fact_check::tokens(rewrite), fact_check::tokens(&without));
    let residue = said
        .iter()
        .flat_map(|s| fact_check::parts(s.as_ref()))
        .any(|p| count(&now, &p) > count(&rest, &p));
    if residue
        || !fact_check::check(rewrite, &[&without]).is_empty()
        || !fact_check::missing(rewrite, &[&without]).is_empty()
    {
        return false;
    }
    let lower = rewrite.to_lowercase();
    fact_check::check(&without, &[])
        .iter()
        .filter(|f| f.kind == FactKind::Name)
        .all(|f| lower.contains(&f.said.to_lowercase()))
}

/// `sentence` with every place of every value of `said` replaced by an empty
/// placeholder, which the check reads as nothing.
fn cut_out<S: AsRef<str>>(sentence: &str, said: &[S]) -> String {
    let mut cuts: Vec<(Range<usize>, String)> = Vec::new();
    for said in said.iter().map(AsRef::as_ref) {
        let mut found = places(sentence, said);
        if found.is_empty() {
            // A name opening the sentence is not one the check reads on its own.
            found = sentence
                .match_indices(said)
                .map(|(i, m)| i..i + m.len())
                .collect();
        }
        cuts.extend(found.into_iter().map(|r| (r, "[]".to_owned())));
    }
    replace_spans(sentence, cuts)
}

/// A sentence a value has to come out of.
#[derive(Clone, PartialEq, Eq)]
pub struct Removal {
    pub range: Range<usize>,
    pub sentence: String,
    /// The values to take out of it.
    pub said: Vec<String>,
}

/// What the answers ask of one draft, before any sentence is reworded.
#[derive(Default)]
pub struct Plan {
    /// Values to swap: where, and what stands there instead.
    swaps: Vec<(Range<usize>, String)>,
    pub removals: Vec<Removal>,
    /// "13 March → 3 March", "removed $45".
    pub changed: Vec<String>,
    /// The new state of each answered item, with the value that went in.
    states: Vec<(usize, ItemState, Option<String>)>,
}

/// Reads the answers against the draft. An answer about an item that is not open,
/// one that cannot be carried out, and a second answer about one item are left
/// out.
pub fn plan(draft: &str, record: &CheckRecord, answers: &[CheckAnswer]) -> Plan {
    let mut plan = Plan::default();
    for answer in answers {
        let index = answer.index as usize;
        let Some(item) = record.items.get(index) else {
            continue;
        };
        if item.state != ItemState::Open || plan.states.iter().any(|(i, ..)| *i == index) {
            continue;
        }
        let new = match answer.choice {
            Choice::Keep => {
                plan.states.push((index, ItemState::Kept, None));
                continue;
            }
            Choice::Yours => item.yours.clone(),
            Choice::Value => answer.value.as_deref().and_then(clean_value),
            Choice::Remove => None,
        };
        if new.is_none() && answer.choice != Choice::Remove {
            continue;
        }
        // items.id=1105: a day word and a promise are not facts the check reads,
        // so they are found as written.
        let found = if matches!(item.kind, FactKind::When | FactKind::Promise) {
            draft
                .match_indices(&item.said)
                .map(|(i, m)| i..i + m.len())
                .collect()
        } else {
            places(draft, &item.said)
        };
        if found.is_empty() {
            continue;
        }
        match &new {
            Some(new) => {
                plan.swaps
                    .extend(found.into_iter().map(|r| (r, new.clone())));
                plan.changed.push(format!("{} → {new}", item.said));
            }
            None => {
                for span in found {
                    add_removal(&mut plan.removals, draft, &span, &item.said);
                }
                plan.changed.push(format!("removed {}", item.said));
            }
        }
        plan.states.push((index, ItemState::Changed, new));
    }
    plan
}

fn add_removal(removals: &mut Vec<Removal>, draft: &str, span: &Range<usize>, said: &str) {
    let range = sentence_around(draft, span);
    match removals.iter_mut().find(|r| r.range == range) {
        Some(r) => {
            if !r.said.iter().any(|s| s == said) {
                r.said.push(said.to_owned());
            }
        }
        None => removals.push(Removal {
            sentence: draft[range.clone()].to_owned(),
            range,
            said: vec![said.to_owned()],
        }),
    }
}

impl Plan {
    /// Marks the answered items.
    pub fn settle(&self, items: &mut [CheckItem]) {
        for (index, state, to) in &self.states {
            items[*index].state = *state;
            items[*index].to = to.clone();
        }
    }

    pub fn answered(&self) -> usize {
        self.states.len()
    }

    /// The new draft. `rewrites` holds, for each removal in order, a reworded
    /// sentence that passed `accept_rewrite`, or None to delete the sentence.
    pub fn apply(&self, draft: &str, rewrites: &[Option<String>]) -> String {
        let mut edits: Vec<(Range<usize>, String)> = Vec::new();
        for (i, removal) in self.removals.iter().enumerate() {
            match rewrites.get(i).and_then(|r| r.as_deref()) {
                // A rewording was made from the sentence with its swaps done.
                Some(text) => edits.push((removal.range.clone(), text.to_owned())),
                None => edits.push((widen(draft, &removal.range), String::new())),
            }
        }
        let taken: Vec<Range<usize>> = edits.iter().map(|(r, _)| r.clone()).collect();
        edits.extend(
            self.swaps
                .iter()
                .filter(|(s, _)| !taken.iter().any(|r| r.start < s.end && s.start < r.end))
                .cloned(),
        );
        replace_spans(draft, edits)
    }

    /// The sentence of removal `i` with the swaps that fall in it done: what a
    /// model is asked to reword.
    pub fn sentence_to_reword(&self, draft: &str, i: usize) -> String {
        let range = &self.removals[i].range;
        let inside = self
            .swaps
            .iter()
            .filter(|(r, _)| range.start <= r.start && r.end <= range.end)
            .map(|(r, t)| (r.start - range.start..r.end - range.start, t.clone()))
            .collect();
        replace_spans(&draft[range.clone()], inside)
    }
}

/// A deleted sentence takes the space after it, or the space before it at the end
/// of a line; a line that held nothing else goes whole.
fn widen(text: &str, range: &Range<usize>) -> Range<usize> {
    let mut start = range.start;
    let mut end = range.end;
    let spaces_after = text[end..].len() - text[end..].trim_start_matches([' ', '\t']).len();
    end += spaces_after;
    let at_line_end = end == text.len() || text[end..].starts_with('\n');
    if at_line_end {
        start = text[..start].trim_end_matches([' ', '\t']).len();
        let at_line_start = start == 0 || text[..start].ends_with('\n');
        if at_line_start {
            // One newline goes with the line, and a blank line is not doubled.
            if text[end..].starts_with('\n') {
                end += 1;
            }
            if text[..start].ends_with("\n\n") && text[end..].starts_with('\n') {
                end += 1;
            }
        }
    }
    start..end
}

/// What a model is told when it rewords a sentence.
pub fn rewrite_prompt(sentence: &str, said: &[String]) -> String {
    format!(
        "Rewrite the sentence below so that it no longer mentions {}. Change as little as \
         you can. Add nothing new. Reply with the rewritten sentence only.\n\nSentence: {sentence}",
        said.iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(" or ")
    )
}

/// Lead words a typed value may follow.
const LEADS: &[&str] = &[
    "no, it should be ",
    "no, it was ",
    "no, it's ",
    "no, it is ",
    "no it's ",
    "no, ",
    "it should be ",
    "it's ",
    "it is ",
    "it was ",
    "the right one is ",
    "should be ",
    "use ",
    "change it to ",
];

fn bare(text: &str) -> String {
    text.trim()
        .trim_end_matches(['.', '!', ','])
        .trim()
        .replace('’', "'")
        .to_lowercase()
}

/// A typed message read as answers to an open check, or None when it is anything
/// else. It is read strictly: each line or `;` part must be a whole answer.
pub fn read_typed(text: &str, record: &CheckRecord) -> Option<Vec<CheckAnswer>> {
    let open: Vec<usize> = record
        .items
        .iter()
        .enumerate()
        .filter(|(_, i)| i.state == ItemState::Open)
        .map(|(i, _)| i)
        .collect();
    let answer = |index: usize, choice: Choice, value: Option<String>| CheckAnswer {
        index: index as u32,
        choice,
        value,
    };
    let all = |choice: Choice| Some(open.iter().map(|i| answer(*i, choice, None)).collect());
    let only = (open.len() == 1).then(|| open[0]);

    let whole = bare(text);
    match whole.as_str() {
        "keep them" | "keep all" | "keep them all" => return all(Choice::Keep),
        "remove them" | "remove all" | "remove them all" => return all(Choice::Remove),
        "keep it" | "yes, that is right" | "yes that is right" | "that's right"
        | "yes, that's right" | "that is right" => {
            return only.map(|i| vec![answer(i, Choice::Keep, None)])
        }
        "remove it" | "take it out" => return only.map(|i| vec![answer(i, Choice::Remove, None)]),
        _ => {}
    }

    let mut answers: Vec<CheckAnswer> = Vec::new();
    for part in text.split([';', '\n']).filter(|p| !p.trim().is_empty()) {
        let trimmed = part.trim().trim_end_matches(['.', '!', ',']).trim();
        let mut value = trimmed;
        for lead in LEADS {
            if let Some(head) = value.get(..lead.len()) {
                if head.replace('’', "'").eq_ignore_ascii_case(lead) {
                    value = value[lead.len()..].trim();
                    break;
                }
            }
        }
        let key = bare(value);
        let free = |i: &usize| !answers.iter().any(|a| a.index as usize == *i);
        // What the user wrote, or what the draft says, named back.
        let yours = open.iter().copied().filter(free).find(|i| {
            record.items[*i]
                .yours
                .as_deref()
                .is_some_and(|y| bare(y) == key)
        });
        let said = open
            .iter()
            .copied()
            .filter(free)
            .find(|i| bare(&record.items[*i].said) == key);
        if let Some(i) = yours {
            answers.push(answer(i, Choice::Yours, None));
        } else if let Some(i) = said {
            answers.push(answer(i, Choice::Keep, None));
        } else {
            // A new value: only when one thing is asked, and only a value of the
            // same kind with nothing else around it.
            let i = only.filter(|i| free(i))?;
            if !is_value_of(value, record.items[i].kind) {
                return None;
            }
            answers.push(answer(i, Choice::Value, Some(value.to_owned())));
        }
    }
    (!answers.is_empty()).then_some(answers)
}

/// Whether `text` is one value of `kind` and nothing more.
fn is_value_of(text: &str, kind: FactKind) -> bool {
    if kind == FactKind::Name {
        let words: Vec<&str> = text.split_whitespace().collect();
        return (1..=5).contains(&words.len())
            && words
                .iter()
                .all(|w| w.chars().next().is_some_and(char::is_uppercase));
    }
    // Set in a sentence, so the check reads it as it reads a draft.
    let framed = format!("about {text}");
    let found = fact_check::check(&framed, &[]);
    matches!(found.as_slice(), [one] if one.kind == kind && one.said.len() == text.len())
}

#[cfg(test)]
#[path = "fact_check_answer_tests.rs"]
mod tests;
