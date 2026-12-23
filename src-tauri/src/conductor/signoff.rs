// items.id=906: a line of a draft that is only a speaker label ("User", "[User's Name]")
// becomes "[Your name]": a small model signs a draft that way, and the user has a name to
// fill in either way. Pure.
//
// A label is a whole line, spaces around it allowed, any letter case, that is either the
// word User or Assistant, or one bracketed form that begins with one of them. A word in a
// longer line or in a heading is left alone, and so is a line the user typed themselves.

pub const REPLACEMENT: &str = "[Your name]";

/// The blocks whose reply is a draft or a rewrite of one (cb-12, cb-13, cb-14).
const DRAFT_BLOCKS: [&str; 3] = ["cb-12", "cb-13", "cb-14"];

pub fn writes_a_draft(block_stable_id: &str) -> bool {
    DRAFT_BLOCKS.contains(&block_stable_id)
}

fn is_label(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    match line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
        Some(inner) => {
            let inner = inner.trim_start();
            !inner.contains(['[', ']'])
                && (inner.starts_with("user") || inner.starts_with("assistant"))
        }
        None => line == "user" || line == "assistant",
    }
}

/// `draft` with each label line replaced, every other byte kept. `typed` is the user's
/// own messages: a line that is one of their lines is theirs and stays.
pub fn replace_label_lines(draft: &str, typed: &[String]) -> String {
    let typed_by_user = |line: &str| {
        typed
            .iter()
            .flat_map(|m| m.lines())
            .any(|l| l.trim().eq_ignore_ascii_case(line))
    };
    draft
        .split('\n')
        .map(|line| {
            let word = line.trim();
            if is_label(word) && !typed_by_user(word) {
                line.replacen(word, REPLACEMENT, 1)
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_that_is_only_a_label_is_replaced() {
        for label in [
            "User",
            "user",
            "Assistant",
            "[User]",
            "[USER]",
            "[User's Name]",
            "[User Name]",
            "[Assistant]",
        ] {
            assert_eq!(
                replace_label_lines(&format!("Sincerely,\n{label}"), &[]),
                "Sincerely,\n[Your name]",
                "{label}"
            );
        }
        // Spaces around it, a carriage return and every other line are kept.
        assert_eq!(
            replace_label_lines("Dear Sam,\r\n  [User]  \r\n\nUser\n", &[]),
            "Dear Sam,\r\n  [Your name]  \r\n\n[Your name]\n"
        );
    }

    #[test]
    fn the_word_in_a_longer_line_or_a_heading_is_left() {
        for line in [
            "User guide",
            "Dear User,",
            "Dear [User],",
            "User: a note",
            "User:",
            "Sincerely, User",
            "## User",
            "## [User]",
            "Users",
            "[Your Name]",
            "[Name of user]",
            "[User] and [Date]",
            "**[User]**",
            "",
        ] {
            assert_eq!(replace_label_lines(line, &[]), line);
        }
    }

    #[test]
    fn a_line_the_user_typed_is_theirs() {
        let typed = vec!["Sign it like this:\n  user \nthanks".to_owned()];
        assert_eq!(
            replace_label_lines("Thanks,\nUser", &typed),
            "Thanks,\nUser"
        );
        // Another label is not that line.
        assert_eq!(
            replace_label_lines("[User]", &typed),
            "[Your name]".to_owned()
        );
        // The word inside one of their longer lines is not a line they typed.
        let inside = vec!["I am the user of the account".to_owned()];
        assert_eq!(replace_label_lines("User", &inside), "[Your name]");
    }
}
