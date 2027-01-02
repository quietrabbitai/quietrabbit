// items.id=1087 (decisions.id=1012): the copy review asks about every saved fact
// that is kept on this computer and stands in the copied text. Pure: the rows come
// from personal_store::list_fact_marks, the spans go to gate3 as source spans.
// Asked every time: gate3 files nothing for HELD_FACT_CATEGORY.
//
// Matching is carry_scan::occurrences (NFC and case). Missed until the folding of
// Duet parts P1 and P2: invisible characters, another space or dash than stored,
// full-width letters, part of a value, a value under 4 characters.

use indexmap::IndexMap;

use crate::conductor::carry_scan::{self, clusters};
use crate::conductor::privacy::allowed_answers::AllowedAnswers;
use crate::conductor::privacy::gate3::{
    high_risk_words, SourceMember, SourceSpan, HELD_FACT_CATEGORY,
};
use crate::conductor::privacy::high_risk::{self, Held};
use crate::conductor::privacy::privacy_filter::PfEntityDecoded;

/// The general wording for a detail held by the user's mark alone. CHAT-BRAND REVIEW.
pub const HELD_SUGGESTION: &str = "[private detail]";

/// One entity_facts row, ended rows included. Debug is not derived: it holds values.
pub struct FactMarkRow {
    pub id: String,
    pub entity_id: Option<String>,
    pub field_name: String,
    pub value: String,
    pub restricted: Option<i64>,
    pub active: bool,
    pub created_at: String,
}

/// The held (fact id, value, hold) of each (entity, field, value): judged by its
/// active row, else its newest one; among equals, held wins. So an old marked row
/// does not undo a release, and an earlier or removed value is still judged.
fn held_values(rows: &[FactMarkRow]) -> Vec<(&str, &str, Held)> {
    type Key<'a> = (Option<&'a str>, &'a str, &'a str);
    /// The best rank seen (active, or how new), and the hold at that rank.
    type Judged<'a> = ((bool, &'a str), Option<(&'a str, Held)>);
    let mut judged: IndexMap<Key, Judged> = IndexMap::new();
    for r in rows {
        let key = (
            r.entity_id.as_deref(),
            r.field_name.as_str(),
            r.value.as_str(),
        );
        let rank = (r.active, if r.active { "" } else { &r.created_at });
        let held =
            high_risk::held(&r.field_name, &r.value, r.restricted).map(|h| (r.id.as_str(), h));
        match judged.get_mut(&key) {
            None => {
                judged.insert(key, (rank, held));
            }
            Some(best) if rank > best.0 => *best = (rank, held),
            Some(best) if rank == best.0 => best.1 = best.1.or(held),
            Some(_) => {}
        }
    }
    judged
        .into_iter()
        .filter_map(|((_, _, value), (_, held))| held.map(|(id, h)| (id, value, h)))
        .collect()
}

/// One span for each place a held value stands in `content`; overlapping places are
/// one span. The span has no identity; its members carry the fact ids, so that a
/// keep-private saved for such a fact still counts.
pub fn held_spans(rows: &[FactMarkRow], content: &str) -> Vec<SourceSpan> {
    let mut found: Vec<(&str, Held)> = Vec::new();
    let mut ranges = Vec::new();
    for (id, value, held) in held_values(rows) {
        let value = value.trim();
        let mut here: Vec<(usize, usize)> = carry_scan::device_value_forms(value)
            .iter()
            .flat_map(|form| carry_scan::occurrences(content, form))
            .collect();
        here.sort_unstable();
        here.dedup();
        for range in here {
            found.push((id, held));
            ranges.push(range);
        }
    }
    clusters(&ranges)
        .into_iter()
        .map(|c| {
            let text = content.get(c.start..c.end).unwrap_or_default().to_owned();
            let words = |i: usize| match found[i].1.kind {
                Some(kind) => high_risk_words(kind).1,
                None => HELD_SUGGESTION,
            };
            let first = words(c.members[0]);
            let suggestion = if c.members.iter().all(|&i| words(i) == first) {
                first
            } else {
                HELD_SUGGESTION
            };
            SourceSpan {
                entity: PfEntityDecoded {
                    start_byte: c.start,
                    end_byte: c.end,
                    score: 1.0,
                    label: HELD_FACT_CATEGORY.to_owned(),
                    span_text: text,
                },
                suggestion: Some(suggestion.to_owned()),
                allowed: AllowedAnswers::ALL,
                fact_key: None,
                members: c
                    .members
                    .iter()
                    .map(|&i| SourceMember {
                        label: HELD_FACT_CATEGORY.to_owned(),
                        text: content
                            .get(ranges[i].0..ranges[i].1)
                            .unwrap_or_default()
                            .to_owned(),
                        fact_key: Some(format!("entity_facts:{}", found[i].0)),
                    })
                    .collect(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(value: &str, restricted: Option<i64>, active: bool, at: &str) -> FactMarkRow {
        FactMarkRow {
            id: format!("id-{at}-{active}"),
            entity_id: None,
            field_name: "note".to_owned(),
            value: value.to_owned(),
            restricted,
            active,
            created_at: at.to_owned(),
        }
    }

    const V: &str = "quiet harbour lane";

    fn texts(rows: &[FactMarkRow]) -> Vec<String> {
        held_spans(rows, &format!("Meet at {V} today"))
            .into_iter()
            .map(|s| s.entity.span_text)
            .collect()
    }

    #[test]
    fn a_marked_value_without_a_pattern_shape_is_found() {
        assert_eq!(texts(&[row(V, Some(1), true, "1")]), [V]);
        assert!(texts(&[row(V, Some(0), true, "1")]).is_empty());
        assert!(texts(&[row(V, None, true, "1")]).is_empty());
    }

    /// items.id=1087 P2: an invisible character inside the value hides nothing.
    #[test]
    fn a_held_value_among_invisible_characters_is_found() {
        for c in crate::conductor::privacy::invisible::SAMPLES {
            let content = format!("Meet at quiet{c} harbour la{c}ne today");
            let spans = held_spans(&[row(V, Some(1), true, "1")], &content);
            let got: Vec<String> = spans.into_iter().map(|s| s.entity.span_text).collect();
            assert_eq!(got, [format!("quiet{c} harbour la{c}ne")], "{content:?}");
        }
    }

    #[test]
    fn an_earlier_or_removed_value_is_still_found() {
        assert_eq!(texts(&[row(V, Some(1), false, "1")]), [V]);
    }

    #[test]
    fn an_old_marked_row_does_not_undo_a_release() {
        // The active row is judged, though the ended one is newer by its stamp.
        let rows = [row(V, Some(1), false, "9"), row(V, Some(0), true, "1")];
        assert!(texts(&rows).is_empty());
        // Ended rows only: the newest one.
        let rows = [row(V, Some(1), false, "1"), row(V, Some(0), false, "2")];
        assert!(texts(&rows).is_empty());
        let rows = [row(V, Some(0), false, "1"), row(V, Some(1), false, "2")];
        assert_eq!(texts(&rows), [V]);
    }

    #[test]
    fn on_a_tie_held_wins_in_either_order() {
        for rows in [
            [row(V, Some(1), false, "5"), row(V, Some(0), false, "5")],
            [row(V, Some(0), false, "5"), row(V, Some(1), false, "5")],
            [row(V, Some(0), true, "5"), row(V, Some(1), true, "6")],
        ] {
            assert_eq!(texts(&rows), [V]);
        }
    }

    #[test]
    fn another_entitys_release_releases_nothing_here() {
        let mut released = row(V, Some(0), true, "2");
        released.entity_id = Some("other".to_owned());
        assert_eq!(texts(&[row(V, Some(1), true, "1"), released]), [V]);
    }

    #[test]
    fn the_span_has_no_identity_and_names_its_fact() {
        let spans = held_spans(&[row(V, Some(1), true, "1")], V);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].fact_key, None);
        assert_eq!(spans[0].suggestion.as_deref(), Some(HELD_SUGGESTION));
        assert_eq!(
            spans[0].members[0].fact_key.as_deref(),
            Some("entity_facts:id-1-true")
        );
    }
}
