//! Word search: what the user typed, as an FTS5 query, and where to cut the
//! excerpt. Every term is quoted, so nothing typed is read as FTS5 syntax.

/// The most terms of one query.
const MAX_TERMS: usize = 32;

/// English words that would match nearly every message. Left out only of the
/// "any word" query, and only when something else is left.
const STOP_WORDS: &[&str] = &[
    "a", "about", "an", "and", "are", "at", "be", "can", "could", "for", "i", "in", "is", "it",
    "me", "my", "of", "on", "one", "or", "our", "that", "the", "thing", "this", "to", "was", "we",
    "what", "when", "where", "with", "would", "you",
];

/// The words of a query: runs of letters and digits, lower case.
pub fn terms(query: &str) -> Vec<String> {
    let capped: String = query.chars().take(super::MAX_QUERY_CHARS).collect();
    capped
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .take(MAX_TERMS)
        .map(str::to_lowercase)
        .collect()
}

/// Messages that hold every term. The last one may still be being typed, so
/// it also matches as the start of a word.
pub fn every_word(terms: &[String]) -> Option<String> {
    let (last, rest) = terms.split_last()?;
    let mut parts: Vec<String> = rest.iter().map(|t| format!("\"{t}\"")).collect();
    parts.push(format!("\"{last}\"*"));
    Some(parts.join(" "))
}

/// Messages that hold any term.
pub fn any_word(terms: &[String]) -> Option<String> {
    let telling: Vec<&String> = terms
        .iter()
        .filter(|t| !STOP_WORDS.contains(&t.as_str()))
        .collect();
    let used: Vec<&String> = if telling.is_empty() {
        terms.iter().collect()
    } else {
        telling
    };
    if used.is_empty() {
        return None;
    }
    Some(
        used.iter()
            .map(|t| format!("\"{t}\""))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

/// The character where the first term stands in `content`, or 0. The index
/// matches word stems, so a hit need not hold the term as typed.
pub fn first_match(content: &str, terms: &[String]) -> usize {
    let lower: Vec<char> = content
        .chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect();
    terms
        .iter()
        .filter_map(|t| {
            let t: Vec<char> = t.chars().collect();
            lower.windows(t.len()).position(|w| w == t.as_slice())
        })
        .min()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_syntax_typed_by_the_user_is_only_words() {
        let t = terms("\"NEAR(a b)\" OR col:x* -y ^z");
        assert_eq!(t, ["near", "a", "b", "or", "col", "x", "y", "z"]);
        assert_eq!(every_word(&t[..2]).unwrap(), "\"near\" \"a\"*");
    }

    #[test]
    fn the_any_word_query_drops_common_words_unless_nothing_is_left() {
        assert_eq!(
            any_word(&terms("the red stain")).unwrap(),
            "\"red\" OR \"stain\""
        );
        assert_eq!(
            any_word(&terms("what was it")).unwrap(),
            "\"what\" OR \"was\" OR \"it\""
        );
        assert_eq!(any_word(&terms("  ?! ")), None);
        assert_eq!(every_word(&terms("")), None);
    }

    #[test]
    fn a_query_is_capped() {
        assert_eq!(terms(&"word ".repeat(500)).len(), MAX_TERMS);
        assert_eq!(
            terms(&"x".repeat(900))[0].len(),
            super::super::MAX_QUERY_CHARS
        );
    }

    #[test]
    fn the_first_match_is_found_by_character_not_byte() {
        let t = terms("crème");
        assert_eq!(first_match("éé CRÈME brûlée", &t), 3);
        assert_eq!(first_match("nothing here", &t), 0);
    }
}
