//! Search by meaning: how a message is cut into pieces, the prompts the model
//! is given, and how vectors are stored and compared. The piece rule and the
//! prompts are the ones measured for items.id=1098. Changing either, or the
//! model, needs a new [`PIECE_RULE`] or a new pin, which rebuilds the vectors.

use crate::providers::curated_models::{pinned_digest, SEARCH_MODEL_TAG};

/// A message up to this many characters is one piece.
pub const PIECE_CHARS: usize = 1200;
/// The most pieces of one message that are indexed (about 77,000 characters).
pub const MAX_PIECES: usize = 64;
/// The vector size of the model.
pub const DIMS: usize = 768;

const PIECE_RULE: &str = "pieces-1";

/// What a stored vector was made by.
pub fn mark() -> String {
    format!(
        "{SEARCH_MODEL_TAG}|{}|{PIECE_RULE}",
        pinned_digest(SEARCH_MODEL_TAG).unwrap_or_default()
    )
}

/// Sentences are gathered until the next would pass [`PIECE_CHARS`]. A
/// sentence longer than that is cut.
pub fn pieces(text: &str) -> Vec<String> {
    let chars = |s: &str| s.chars().count();
    if chars(text) <= PIECE_CHARS {
        return vec![text.to_owned()];
    }
    let mut out = Vec::new();
    let mut current = String::new();
    for sentence in text.split(". ") {
        let mut rest = sentence;
        while chars(rest) > PIECE_CHARS {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            let cut = rest
                .char_indices()
                .nth(PIECE_CHARS)
                .map_or(rest.len(), |(i, _)| i);
            out.push(rest[..cut].to_owned());
            rest = &rest[cut..];
            if out.len() >= MAX_PIECES {
                break;
            }
        }
        if !current.is_empty() && chars(&current) + chars(rest) > PIECE_CHARS {
            out.push(std::mem::take(&mut current));
        }
        current.push_str(rest);
        current.push_str(". ");
        if out.len() >= MAX_PIECES {
            break;
        }
    }
    out.push(current);
    out.truncate(MAX_PIECES);
    out
}

/// The character at which piece `piece` of `text` starts, near enough to cut
/// an excerpt there.
pub fn piece_start(text: &str, piece: usize) -> usize {
    pieces(text)
        .iter()
        .take(piece)
        .map(|p| p.chars().count())
        .sum()
}

pub fn document_prompt(piece: &str) -> String {
    format!("title: none | text: {piece}")
}

pub fn query_prompt(query: &str) -> String {
    format!("task: search result | query: {query}")
}

/// A vector at length 1, as little-endian bytes.
pub fn to_blob(vector: &[f32]) -> Vec<u8> {
    let length = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    let by = if length > 0.0 { 1.0 / length } else { 0.0 };
    vector.iter().flat_map(|x| (x * by).to_le_bytes()).collect()
}

/// The likeness of a stored vector to `query` (both at length 1), or `None`
/// for a row of another size.
pub fn likeness(blob: &[u8], query: &[f32]) -> Option<f32> {
    if blob.len() != query.len() * 4 {
        return None;
    }
    Some(
        blob.chunks_exact(4)
            .zip(query)
            .map(|(b, q)| f32::from_le_bytes([b[0], b[1], b[2], b[3]]) * q)
            .sum(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_message_is_one_piece_as_written() {
        assert_eq!(pieces("Hello. Bye."), ["Hello. Bye."]);
    }

    #[test]
    fn a_long_message_is_cut_between_sentences_and_keeps_every_word() {
        let text = (0..200)
            .map(|i| format!("Sentence number {i} is here"))
            .collect::<Vec<_>>()
            .join(". ");
        let cut = pieces(&text);
        assert!(cut.len() > 3);
        assert!(cut.iter().all(|p| p.chars().count() <= PIECE_CHARS + 2));
        assert_eq!(cut.concat(), format!("{text}. "));
    }

    #[test]
    fn text_without_sentence_ends_is_cut_and_the_count_is_capped() {
        let cut = pieces(&"é".repeat(PIECE_CHARS * 2 + 5));
        assert_eq!(cut.len(), 3);
        assert!(cut.iter().all(|p| p.chars().count() <= PIECE_CHARS + 2));
        assert_eq!(pieces(&"x".repeat(PIECE_CHARS * 200)).len(), MAX_PIECES);
    }

    #[test]
    fn a_piece_starts_where_the_ones_before_it_end() {
        let text = format!("{}. {}", "a".repeat(900), "b".repeat(900));
        assert_eq!(piece_start(&text, 0), 0);
        assert_eq!(piece_start(&text, 1), 902);
    }

    #[test]
    fn vectors_are_stored_at_length_one() {
        let blob = to_blob(&[3.0, 4.0]);
        assert!((likeness(&blob, &[0.6, 0.8]).unwrap() - 1.0).abs() < 1e-6);
        assert_eq!(likeness(&blob, &[1.0]), None);
        assert_eq!(to_blob(&[0.0]), 0f32.to_le_bytes());
    }
}
