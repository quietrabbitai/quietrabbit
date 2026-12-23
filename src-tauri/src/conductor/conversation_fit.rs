// items.id=906: the user's own messages a draft step reads after its brief: no speaker
// labels and no assistant turns, cut so that the prompt and the reply budget fit the
// chosen model's window (one byte counted as one token, as for Library sources). Pure.
//
// The messages are extra to the brief, so fitting them never fails a step:
//   1. the oldest messages go first;
//   2. the newest is the last to go: it is cut at its end to the room left, and left out
//      only when there is no room at all.

use crate::conductor::library_sources::TEMPLATE_MARGIN_TOKENS;

/// Between two messages in a prompt.
const BETWEEN: &str = "\n\n";

/// The messages as one prompt block. The renderer trims the whole prompt and the block
/// ends it, so it is trimmed here too.
pub fn joined(messages: &[String]) -> String {
    messages.join(BETWEEN).trim().to_owned()
}

/// The user's messages read back from a user-turns-only fold (`User: ...` lines,
/// commands::messages), for a run that was not handed them: a resumed run, whose row
/// stores only that text. LIMIT: a line of a message that itself begins `User: ` is
/// read as the start of a message and loses that prefix. No text is otherwise lost.
/// Text with no label at all is one message.
pub fn from_fold(fold: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in fold.split_inclusive('\n') {
        match (line.strip_prefix("User: "), out.last_mut()) {
            (Some(start), _) => out.push(start.to_owned()),
            (None, Some(last)) => last.push_str(line),
            (None, None) => out.push(line.to_owned()),
        }
    }
    for m in &mut out {
        if m.ends_with('\n') {
            m.pop();
        }
    }
    out
}

/// `messages` as one block of at most `room` bytes.
fn cut(messages: &[String], room: usize) -> String {
    let mut first = 0;
    while first + 1 < messages.len() && joined(&messages[first..]).len() > room {
        first += 1;
    }
    let mut out = joined(&messages[first..]);
    let mut end = room.min(out.len());
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    out
}

/// `prompt` with the messages in it cut so that the prompt and `reply_tokens` fit
/// `window`. Unchanged when it already fits or does not hold them.
pub fn fitting(prompt: String, messages: &[String], window: u32, reply_tokens: u64) -> String {
    let block = joined(messages);
    if block.is_empty() {
        return prompt;
    }
    let reply = usize::try_from(reply_tokens).unwrap_or(usize::MAX);
    let limit = (window as usize)
        .saturating_sub(reply)
        .saturating_sub(TEMPLATE_MARGIN_TOKENS);
    // The last occurrence: the block is the template's last, and an earlier value may
    // repeat it.
    let Some(at) = prompt.rfind(&block) else {
        return prompt;
    };
    if prompt.len() <= limit {
        return prompt;
    }
    let room = limit.saturating_sub(prompt.len() - block.len());
    let mut out = prompt;
    out.replace_range(at..at + block.len(), &cut(messages, room));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(m: &[&str]) -> Vec<String> {
        m.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn a_fold_is_read_back_without_labels() {
        assert_eq!(
            from_fold("User: a note\nabout Friday\nUser: it was Saturday\n"),
            owned(&["a note\nabout Friday", "it was Saturday"])
        );
        assert_eq!(from_fold("plain text"), owned(&["plain text"]));
        assert_eq!(from_fold(""), Vec::<String>::new());
        // The stated limit: an inner line that begins with the label starts a message.
        assert_eq!(
            from_fold("User: he wrote\nUser: hello\n"),
            owned(&["he wrote", "hello"])
        );
    }

    #[test]
    fn the_oldest_goes_first_and_the_newest_last() {
        let m = owned(&["a note to Ana", "Ana", "it was Saturday"]);
        assert_eq!(cut(&m, 100), "a note to Ana\n\nAna\n\nit was Saturday");
        assert_eq!(cut(&m, 25), "Ana\n\nit was Saturday");
        assert_eq!(cut(&m, 19), "it was Saturday");
        assert_eq!(cut(&m, 6), "it was");
        assert_eq!(cut(&m, 0), "");
    }

    #[test]
    fn a_fitted_prompt_never_passes_the_window() {
        let long: Vec<String> = (0..400).map(|i| format!("fact number {i} é")).collect();
        for (window, reply) in [(4096u32, 900u64), (8192, 1000), (8192, 2000)] {
            let prompt = format!("Instructions.\nThe messages:\n{}", joined(&long));
            let out = fitting(prompt, &long, window, reply);
            assert!(out.len() + reply as usize + TEMPLATE_MARGIN_TOKENS <= window as usize);
            assert!(out.contains("fact number 399"), "{window}");
            assert!(out.starts_with("Instructions."));
        }
        let short = "p\nx".to_owned();
        assert_eq!(fitting(short.clone(), &owned(&["x"]), 4096, 900), short);
    }
}
