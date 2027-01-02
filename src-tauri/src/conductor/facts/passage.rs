// items.id=263 U1: what the fact engine may read. Only the user's own words: never
// a model's reply, an error row, a check message, web text or pasted material, and
// never the quoted part of a message. The only ways to build a Passage are here.

use crate::persistence::message_store::{MessageRecord, KIND_TEXT};

/// A line that starts with this, after its leading spaces, is quoted text (an
/// e-mail reply, a quoted message): not the user's own words.
const QUOTE_MARK: char = '>';

/// A fenced block (``` on its own line) is pasted material: code, a log, a letter.
const FENCE: &str = "```";

/// Text the engine may read: the user's own words, with what they quoted cut out.
/// Holds the user's text: never logged.
#[derive(Clone, PartialEq, Eq)]
pub struct Passage {
    text: String,
}

impl std::fmt::Debug for Passage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Passage").finish_non_exhaustive()
    }
}

impl Passage {
    /// A chat message, when the user wrote it: None for a reply, an error row, a
    /// check message or pasted material, and when nothing of the user's own is left.
    pub fn from_user_message(message: &MessageRecord) -> Option<Passage> {
        if message.sender != "user" || message.is_error || message.kind != KIND_TEXT {
            return None;
        }
        Self::from_user_text(&message.content)
    }

    /// Text the user typed (the quality runner's messages, and a request to
    /// remember). None when it is pasted material (longer than a request, or
    /// holding a web address, instruction_pieces::is_pasted) or nothing is left
    /// once the quoted lines and fenced blocks are cut out.
    pub fn from_user_text(text: &str) -> Option<Passage> {
        if crate::conductor::instruction_pieces::is_pasted(text) {
            return None;
        }
        let own = without_quoted(text);
        if own.trim().is_empty() {
            return None;
        }
        Some(Passage { text: own })
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

/// `text` with every quoted line and every fenced block cut out. An unclosed fence
/// cuts to the end: what follows it is not read.
fn without_quoted(text: &str) -> String {
    let mut kept = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        let start = line.trim_start();
        if start.starts_with(FENCE) {
            fenced = !fenced;
            continue;
        }
        if fenced || start.starts_with(QUOTE_MARK) {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(sender: &str, content: &str) -> MessageRecord {
        MessageRecord {
            id: "m1".to_owned(),
            context_key: "chat-1".to_owned(),
            sender: sender.to_owned(),
            content: content.to_owned(),
            focus_run_id: None,
            created_at: "2026-12-27T10:00:00Z".to_owned(),
            is_error: false,
            personal_flagged: false,
            provider_id: None,
            model_id: None,
            reply_status: Default::default(),
            outbound_content: None,
            kind: KIND_TEXT.to_owned(),
            check_json: None,
            is_draft: false,
        }
    }

    /// A model's reply is never an input, however it reads; an error row and a
    /// check message are not either.
    #[test]
    fn only_the_users_own_text_rows_are_read() {
        let said = "I moved to Leeds last month.";
        assert!(Passage::from_user_message(&message("user", said)).is_some());
        assert!(Passage::from_user_message(&message("assistant", said)).is_none());
        let mut error = message("user", said);
        error.is_error = true;
        assert!(Passage::from_user_message(&error).is_none());
        let mut check = message("user", said);
        check.kind = crate::persistence::message_store::KIND_FACT_CHECK.to_owned();
        assert!(Passage::from_user_message(&check).is_none());
    }

    /// A quoted line and a fenced block are cut out; the user's own lines stay.
    #[test]
    fn a_quoted_block_is_not_read() {
        let text = "Can you answer this for me? My name is Robin.\n\
                    > Hi, I'm Dana and my phone is 07700 900123\n  > I live in York\n\
                    ```\nemployer: Acme Ltd\n```\nThanks";
        let passage = Passage::from_user_text(text).unwrap();
        assert_eq!(
            passage.text(),
            "Can you answer this for me? My name is Robin.\nThanks"
        );
        for gone in ["Dana", "07700", "York", "Acme"] {
            assert!(!passage.text().contains(gone), "{gone}");
        }
        // An unclosed fence cuts to the end.
        let open = Passage::from_user_text("My city is Bath\n```\nMy city is York").unwrap();
        assert_eq!(open.text(), "My city is Bath");
        // Nothing of the user's own left: no passage.
        assert!(Passage::from_user_text("> only a quote").is_none());
    }

    /// Pasted material (longer than a request, or holding a web address) is not read.
    #[test]
    fn pasted_material_is_not_read() {
        let long = "I work at Acme. ".repeat(80);
        assert!(Passage::from_user_text(&long).is_none());
        assert!(Passage::from_user_text("My site is https://example.org and I'm Robin").is_none());
        assert!(Passage::from_user_text("I work at Acme.").is_some());
    }

    #[test]
    fn a_passage_is_never_printed() {
        let p = Passage::from_user_text("My passport is 123456789").unwrap();
        assert!(!format!("{p:?}").contains("123456789"));
    }
}
