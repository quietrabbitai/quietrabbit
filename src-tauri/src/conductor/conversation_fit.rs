// items.id=906: the conversation a draft step reads after its brief, cut so that the
// prompt and the reply budget fit the chosen model's window (one byte counted as one
// token, as for Library sources). Pure.
//
// The conversation is extra to the brief, so fitting it never fails a step:
//   1. the assistant's turns go first (they are not facts);
//   2. then the user's turns, oldest first;
//   3. the newest user turn is the last to go: it is cut at its end to the room left,
//      and left out only when there is no room at all.

use crate::conductor::library_sources::TEMPLATE_MARGIN_TOKENS;

/// The turns of a folded conversation (commands/messages.rs fold_window): a turn starts
/// at a line beginning with `User: ` or `Assistant: ` and keeps its newlines. Text with
/// no label is one user turn.
fn turns(conversation: &str) -> Vec<&str> {
    let mut starts = vec![0];
    let mut at = 0;
    for line in conversation.split_inclusive('\n') {
        if at > 0 && (line.starts_with("User: ") || line.starts_with("Assistant: ")) {
            starts.push(at);
        }
        at += line.len();
    }
    starts.push(conversation.len());
    starts
        .windows(2)
        .map(|w| &conversation[w[0]..w[1]])
        .collect()
}

/// `conversation` in at most `room` bytes.
fn cut(conversation: &str, room: usize) -> String {
    if conversation.len() <= room {
        return conversation.to_owned();
    }
    let mut kept: Vec<&str> = turns(conversation)
        .into_iter()
        .filter(|t| !t.starts_with("Assistant: "))
        .collect();
    while kept.len() > 1 && kept.iter().map(|t| t.len()).sum::<usize>() > room {
        kept.remove(0);
    }
    let mut out = kept.concat();
    let mut end = room.min(out.len());
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    out
}

/// `prompt` with the conversation in it cut so that the prompt and `reply_tokens` fit
/// `window`. Unchanged when it already fits or does not hold `conversation`.
pub fn fitting(prompt: String, conversation: &str, window: u32, reply_tokens: u64) -> String {
    // The renderer trims the whole prompt, so the conversation's last newline is gone.
    let conversation = conversation.trim_end();
    if conversation.is_empty() {
        return prompt;
    }
    let reply = usize::try_from(reply_tokens).unwrap_or(usize::MAX);
    let limit = (window as usize)
        .saturating_sub(reply)
        .saturating_sub(TEMPLATE_MARGIN_TOKENS);
    // The last occurrence: the conversation is the template's last block, and an
    // earlier value may repeat it.
    let Some(at) = prompt.rfind(conversation) else {
        return prompt;
    };
    if prompt.len() <= limit {
        return prompt;
    }
    let room = limit.saturating_sub(prompt.len() - conversation.len());
    let mut out = prompt;
    out.replace_range(at..at + conversation.len(), &cut(conversation, room));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: &str = "User: a note to Ana\nabout Friday\nAssistant: Who is it for, and what?\n\
                        User: Ana\nAssistant: Here is the list.\nUser: it was Saturday\n";

    #[test]
    fn a_turn_keeps_its_own_lines() {
        assert_eq!(turns(CHAT).len(), 5);
        assert_eq!(turns(CHAT)[0], "User: a note to Ana\nabout Friday\n");
        assert_eq!(turns("plain text"), vec!["plain text"]);
    }

    #[test]
    fn the_assistant_goes_first_then_the_oldest_and_the_newest_last() {
        assert_eq!(cut(CHAT, CHAT.len()), CHAT);
        let no_assistant = cut(CHAT, CHAT.len() - 1);
        assert!(!no_assistant.contains("Assistant:"), "{no_assistant}");
        assert!(no_assistant.starts_with("User: a note"), "{no_assistant}");
        assert_eq!(cut(CHAT, 40), "User: Ana\nUser: it was Saturday\n");
        assert_eq!(cut(CHAT, 30), "User: it was Saturday\n");
        assert_eq!(cut(CHAT, 10), "User: it w");
        assert_eq!(cut(CHAT, 0), "");
    }

    #[test]
    fn a_fitted_prompt_never_passes_the_window() {
        let long: String = (0..400)
            .map(|i| format!("User: fact number {i} é\nAssistant: noted {i}\n"))
            .collect();
        for (window, reply) in [(4096u32, 900u64), (8192, 1000), (8192, 2000)] {
            let prompt = format!("Instructions.\nThe conversation:\n{}", long.trim_end());
            let out = fitting(prompt, &long, window, reply);
            assert!(out.len() + reply as usize + TEMPLATE_MARGIN_TOKENS <= window as usize);
            assert!(out.contains("fact number 399"), "{window}");
            assert!(out.starts_with("Instructions."));
        }
        let short = "p\nUser: x".to_owned();
        assert_eq!(fitting(short.clone(), "User: x\n", 4096, 900), short);
    }
}
