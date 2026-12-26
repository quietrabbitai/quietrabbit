//! items.id=908: a local draft that goes round in circles, found by its repeated
//! sentences and never by a model. The draft is written once more, warmer; if it
//! loops again it ends before the first repeat. The looped text is never shown.
//! No text is logged.

use std::collections::HashSet;
use std::future::Future;

use crate::providers::types::{CompletionStatus, GenerateRequest, GenerateResponse};

/// A sentence shorter than this is not counted: greetings, thanks, list items.
const MIN_WORDS: usize = 4;
/// A loop has at least this many repeats...
const MIN_REPEATS: usize = 3;
/// ...and at least one counted sentence in this many is one.
const REPEAT_SHARE: usize = 5;
/// The second attempt's temperature, at least. Measured on the prompts that
/// looped (llama3.2:3b, 144 drafts a setting): 6 loops as written, none here.
const RETRY_TEMPERATURE: f64 = 0.7;

/// The sentences of `text`, each with the byte it starts at.
fn sentences(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let next_is_space = chars.peek().is_none_or(|(_, n)| n.is_whitespace());
        if c == '\n' || (matches!(c, '.' | '!' | '?') && next_is_space) {
            out.push((start, &text[start..at + c.len_utf8()]));
            start = at + c.len_utf8();
        }
    }
    out.push((start, &text[start..]));
    out
}

/// A sentence as it is compared: its words, lowercased. None when too short.
fn key(sentence: &str) -> Option<String> {
    let words: Vec<String> = sentence
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    (words.len() >= MIN_WORDS).then(|| words.join(" "))
}

/// Where the first repeated sentence starts, when `text` loops.
pub fn first_repeat(text: &str) -> Option<usize> {
    let mut seen = HashSet::new();
    let (mut counted, mut repeats, mut first) = (0, 0, None);
    for (at, sentence) in sentences(text) {
        let Some(key) = key(sentence) else { continue };
        counted += 1;
        if !seen.insert(key) {
            repeats += 1;
            first.get_or_insert(at);
        }
    }
    first.filter(|_| repeats >= MIN_REPEATS && repeats * REPEAT_SHARE >= counted)
}

/// A greeting left standing at the end has nothing under it.
fn is_greeting(line: &str) -> bool {
    let line = line.trim();
    line.ends_with(',') && (line.starts_with("Dear ") || line.starts_with("Hi "))
}

/// The closing of a letter or note; other documents end at their last sentence.
pub fn ending_for(document_type: Option<&str>) -> Option<&'static str> {
    match document_type? {
        "cover_letter" | "rma_letter" | "complaint_email" => Some("Yours sincerely,\n[Your name]"),
        "personal_note" => Some("Best wishes,\n[Your name]"),
        _ => None,
    }
}

/// `text` up to `at`, with its ending.
fn trim(text: &str, at: usize, ending: Option<&str>) -> String {
    let mut kept = text[..at].trim_end();
    while let Some(line) = kept.lines().next_back().filter(|l| is_greeting(l)) {
        kept = kept[..kept.len() - line.len()].trim_end();
    }
    match ending {
        Some(ending) => format!("{kept}\n\n{ending}"),
        None => kept.to_owned(),
    }
}

/// `generate` for `request`, without loops. A reply that loops is asked for once
/// more; a second loop is cut before its first repeat and counts as whole. A
/// prompt that itself repeats like that (a revision of such a text) is left alone.
pub async fn without_loops<F, Fut, E>(
    request: &GenerateRequest,
    ending: Option<&str>,
    generate: F,
) -> Result<GenerateResponse, E>
where
    F: Fn(GenerateRequest) -> Fut,
    Fut: Future<Output = Result<GenerateResponse, E>>,
{
    let first = generate(request.clone()).await?;
    if first_repeat(&first.content).is_none() || first_repeat(&request.prompt).is_some() {
        return Ok(first);
    }
    log::warn!("loop guard: a draft repeated itself and is written once more");
    let mut again = request.clone();
    if let Some(options) = again.options.as_mut() {
        options.temperature = options.temperature.max(RETRY_TEMPERATURE);
    }
    // A second attempt that fails leaves the first to be cut.
    let mut reply = generate(again).await.unwrap_or(first);
    if let Some(at) = first_repeat(&reply.content) {
        log::warn!("loop guard: it repeated itself again and was cut");
        reply.content = trim(&reply.content, at, ending);
        reply.completion_status = CompletionStatus::default();
    }
    Ok(reply)
}

#[cfg(test)]
#[path = "loop_guard_tests.rs"]
mod tests;
