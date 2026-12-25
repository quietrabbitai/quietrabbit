//! Search of past chats (items.id=1098, decisions.id=1014 point 2): the pure
//! parts shared by word search and search by meaning. The rules are in
//! .claude/rules/chat-search.md.
//!
//! Nothing here logs. A query, a message and an excerpt are the user's text.

pub mod indexer;
pub mod meaning;
#[cfg(test)]
mod quality;
pub mod words;

/// The most characters of a query that are searched for.
pub const MAX_QUERY_CHARS: usize = 500;

/// Characters an excerpt holds, and how many of them stand before the match.
const EXCERPT_CHARS: usize = 180;
pub const EXCERPT_LEAD: usize = 50;

/// A short plain-text piece of `content`: around character `at`, on one line.
pub fn excerpt_at(content: &str, at: usize) -> String {
    let chars: Vec<char> = content.chars().collect();
    let start = at
        .saturating_sub(EXCERPT_LEAD)
        .min(chars.len().saturating_sub(EXCERPT_CHARS));
    let end = (start + EXCERPT_CHARS).min(chars.len());
    let body: String = chars[start..end].iter().collect();
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&body);
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_message_is_its_own_excerpt_on_one_line() {
        assert_eq!(excerpt_at("one\n\ntwo   three", 0), "one two three");
    }

    #[test]
    fn a_long_message_is_cut_around_the_place_asked_for() {
        let text = format!("{}needle {}", "a ".repeat(300), "b ".repeat(300));
        let cut = excerpt_at(&text, 600);
        assert!(cut.starts_with('…') && cut.ends_with('…'), "{cut}");
        assert!(cut.contains("needle"), "{cut}");
        assert!(cut.chars().count() <= EXCERPT_CHARS + 2);
    }

    #[test]
    fn a_place_past_the_end_shows_the_end() {
        let text = format!("{}last words", "é ".repeat(300));
        assert!(excerpt_at(&text, 10_000).ends_with("last words"));
    }
}
