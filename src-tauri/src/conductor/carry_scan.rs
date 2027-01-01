// src-tauri/src/conductor/carry_scan.rs
//
// items.id=933 (M2, ruled by Chat-PM 2026-11-20): the carry scan of a hosted step.
//
// Since items.id=933 a LOCAL step receives its declared personal fields raw (abstraction
// tier 1). Its output can then carry a value into a later HOSTED step through an output
// variable or {previous_output}, where the user's tier-2 policy (omit by default) would
// otherwise never let that value go. Gate 3 at the local step (severity 2) approves it,
// and the outbound review sees only what the Privacy Filter detects (it has no label for
// an employer, an industry or a job title). This scan closes that path for the bridged
// personal facts (items.id=931): it is PURE (no I/O) and the executor calls it once per
// hosted attempt, after the render and before the outbound review.
//
// RULES:
// - TRIGGER: gate2::scan_matches (Gate 2's match rule: case-insensitive substring, at
//   least 4 characters) over each CARRIED value the template names (an output variable,
//   {previous_output}), never {user_input} and never the step's own projected fields.
//   Only bridged fields (personal_fact_bridge::is_bridged_source) count, and a field this step
//   released RAW (g1.fields_shared: an approved value equal to the raw value; a
//   summarize label is not in it) is skipped.
// - ACTION, by the field's policy at the step's tier (tier 2 when the step's abstraction
//   tier is 1): not_permitted -> every occurrence is REMOVED before the review ("[removed]")
//   and never shown, so no answer can release it; anything else -> every occurrence becomes
//   a span raised by source (gate3::SourceSpan), with the field's abstraction at that tier
//   as its suggestion when it differs from the raw value (a summarize label). The review
//   merges the spans before its partition, so a remembered answer applies.
// - OVERLAPS (items.id=1089): every value is found in the original prompt before
//   anything is removed. A group with a removed value goes whole, and a partial
//   overlap is one joined span.
// - EVERY OCCURRENCE in the final prompt is covered, the user's own typed text included:
//   leaving one in place would send the value anyway.
// - LIMITS (stated plainly): a text match misses a paraphrase ("the Leeds area" is caught,
//   "West Yorkshire" is not); a value under 4 characters is not scanned and so not caught;
//   a substring inside a longer word is caught; case folding is per character. Text
//   is compared in NFC (COND2-9), so another Unicode form of the same value is caught,
//   and a value is never found inside one composed character ("Cafe" in "Caf\u{e9}").
// - Group facts and persona_context are out of scope.
//
// DEVICE VALUES (items.id=924, the same mechanism widened, not a second one). A pass
// that seeds a device name keeps a DeviceSeed (device_seeding.rs). classify_devices
// raises every value of it whose disclosure is not pass:
// - TRIGGER: ANY occurrence in the final prompt (the derived name itself, a carried
//   variable, {previous_output}, the user's own text), case-insensitive, at least 4
//   characters, of the stored value, its brace-cleaned form, or (items.id=952
//   follow-up J1) the cut a subject_context line (200 bytes) or a brief line (60 bytes)
//   makes of a longer value (device_value_forms). Device text has no Gate 1 projection
//   and no raw-release record, so nothing is skipped.
// - PRIVATE (items.id=952 follow-up J1, J1 ENFORCE): every value of a device at the
//   Private level is never (device_seeding::effective), its general facts included, so
//   all of them are removed here, the user's own words included. A text match: a
//   general value made of common words ("Windows 11", "Wi-Fi 6E", "Lenovo") is removed
//   from any hosted prompt of a pass that seeds that device.
// - ACTION by its disclosure: never -> removed before the review, logged by field name,
//   never shown; ask -> a span of category qr_device_field ("Device detail", placeholder
//   wording) with the field's suggestion, its fact key device_fact:<hash of entity, field,
//   value> (so a remembered answer applies to the same value only), and the answers it
//   allows: every answer, except a field with the access-credential flag, whose
//   remembered release is not applied (NO_STANDING_RELEASE: a release in this run still
//   counts). No shipped field has the flag since decisions.id=956 (the serial is an
//   ordinary ask field: a remembered release applies); the branch stays for any
//   flagged field.
// - LIMITS, beside the ones above: a value seeded in an EARLIER pass that a session
//   variable or artifact carries into this pass is not scanned unless this pass seeds
//   the device again; a value reformatted (a serial with spaces or dashes added, a
//   zero-padded address) is missed; a part of a value a model quoted that is not one of
//   the cut forms (a sentence out of known_issues) is missed; a device name made of
//   common words over-asks. A
//   serial the user types in a format the Privacy Filter misses (a Lenovo "S/N
//   PF2ABC3D") is caught only when that device is seeded in the pass.

use crate::api_chat::redact::REMOVED_PLACEHOLDER;
use crate::conductor::device_fields::Disclosure;
use crate::conductor::device_seeding::{device_fact_key, DeviceSeed};
use crate::conductor::personal_fact_bridge::is_bridged_source;
use crate::conductor::privacy::abstraction::{apply_abstraction, AbstractionLevel};
use crate::conductor::privacy::allowed_answers::AllowedAnswers;
use crate::conductor::privacy::canonical_text;
use crate::conductor::privacy::gate2::scan_matches;
use crate::conductor::privacy::gate3::{
    joined_key, SourceMember, SourceSpan, CARRIED_FIELD_CATEGORY, DEVICE_FIELD_CATEGORY,
};
use crate::conductor::privacy::invisible::is_invisible;
use crate::conductor::privacy::privacy_filter::PfEntityDecoded;
use crate::conductor::privacy::types::{AbstractionPolicy, PersonalTrack as GateTrack};

/// Gate 2's minimum match length (gate2::MIN_MATCH_LENGTH, private there; a test pins
/// that scan_matches ignores a 3-character value and matches a 4-character one).
pub const MIN_VALUE_CHARS: usize = 4;

/// One value a source flags in this prompt: a bridged field an earlier step's output
/// carried, or a device value the pass seeded (items.id=924). Debug never prints the
/// value.
#[derive(Clone, PartialEq, Eq)]
pub struct CarryHit {
    pub field_name: String,
    pub value: String,
    pub suggestion: Option<String>,
    /// The span's category (CARRIED_FIELD_CATEGORY or DEVICE_FIELD_CATEGORY).
    pub category: &'static str,
    /// The answers the span allows (items.id=924).
    pub allowed: AllowedAnswers,
    /// The span's fact key when the source gives one (a device value); else gate3
    /// resolves it as for any span.
    pub fact_key: Option<String>,
}

impl std::fmt::Debug for CarryHit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CarryHit")
            .field("field_name", &self.field_name)
            .field("category", &self.category)
            .field("has_suggestion", &self.suggestion.is_some())
            .field("allowed", &self.allowed)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CarryHits {
    /// Raised as spans in the outbound review.
    pub ask: Vec<CarryHit>,
    /// not_permitted at the step's tier: removed before the review, never shown.
    pub remove: Vec<CarryHit>,
}

impl CarryHits {
    pub fn is_empty(&self) -> bool {
        self.ask.is_empty() && self.remove.is_empty()
    }

    /// Both sources' hits together (items.id=924).
    pub fn extend(&mut self, other: CarryHits) {
        self.ask.extend(other.ask);
        self.remove.extend(other.remove);
    }
}

/// Classify the bridged fields whose values `carried` holds (see the header).
pub fn classify(
    carried: &[&str],
    gate_track: &GateTrack,
    fields_shared: &[String],
    abstraction_tier: u8,
) -> CarryHits {
    let mut names: Vec<String> = Vec::new();
    for text in carried {
        for (name, _) in scan_matches(text, gate_track, Some(fields_shared)) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names.sort();
    let level = AbstractionLevel::from_tier(abstraction_tier.clamp(2, 3));
    let mut hits = CarryHits::default();
    for name in names {
        let Some(field) = gate_track.fields().get(&name) else {
            continue;
        };
        if !is_bridged_source(&field.source_id) {
            continue;
        }
        let policy = match level {
            AbstractionLevel::Level3 => &field.abstraction_tier3,
            _ => &field.abstraction_tier2,
        };
        let suggestion =
            apply_abstraction(field, level).filter(|abstracted| abstracted != &field.field_value);
        let hit = CarryHit {
            field_name: name,
            value: field.field_value.clone(),
            suggestion,
            category: CARRIED_FIELD_CATEGORY,
            // A bridged field that is asked allows every answer (its not_permitted
            // values never reach the review: they are removed).
            allowed: AllowedAnswers::ALL,
            fact_key: None,
        };
        if *policy == AbstractionPolicy::NotPermitted {
            hits.remove.push(CarryHit {
                suggestion: None,
                ..hit
            });
        } else {
            hits.ask.push(hit);
        }
    }
    hits
}

/// items.id=1089: the Persona's saved city, job title, employer and industry, for
/// the copy review. Every occurrence is asked, with every answer: nothing is removed
/// without one. An unreadable catalogue is an Err, so the copy is refused.
pub fn saved_detail_hits(
    facts: &[crate::conductor::types::EntityFact],
) -> Result<CarryHits, String> {
    let catalogue = crate::conductor::personal_fact_fields::registry()?;
    let mut hits = CarryHits::default();
    for fact in facts.iter().filter(|f| f.entity_id.is_none()) {
        let Some(def) = catalogue.field(&fact.field_name) else {
            continue;
        };
        let stored = fact.field_value.trim().to_owned();
        let cleaned = crate::conductor::personal_fact_bridge::clean_braces(&stored);
        let mut values = vec![stored];
        if values[0] != cleaned {
            values.push(cleaned);
        }
        for value in values {
            hits.ask.push(CarryHit {
                field_name: fact.field_name.clone(),
                value,
                suggestion: Some(format!("[{}]", def.label.to_lowercase())),
                category: CARRIED_FIELD_CATEGORY,
                allowed: AllowedAnswers::ALL,
                fact_key: Some(format!("entity_facts:{}", fact.id)),
            });
        }
    }
    Ok(hits)
}

/// items.id=924 (D7): the bridged fields whose policy is ask, released raw to this step
/// (executor::to_gate_track_asks): every occurrence of each value in `prompt` is raised,
/// with every answer, wherever it came from (the projected field, a carried output, the
/// user's text). A value under MIN_VALUE_CHARS is never released as ask, so never here.
pub fn classify_asked(prompt: &str, gate_track: &GateTrack, asked: &[String]) -> CarryHits {
    let mut hits = CarryHits::default();
    for name in asked {
        let Some(field) = gate_track.fields().get(name) else {
            continue;
        };
        if !is_bridged_source(&field.source_id)
            || occurrences(prompt, &field.field_value).is_empty()
        {
            continue;
        }
        hits.ask.push(CarryHit {
            field_name: name.clone(),
            value: field.field_value.clone(),
            suggestion: None,
            category: CARRIED_FIELD_CATEGORY,
            allowed: AllowedAnswers::ALL,
            fact_key: None,
        });
    }
    hits
}

/// items.id=924, widened by the items.id=952 follow-up J1: every form in which a
/// rendering of the device seeds can show `value`. The stored value; its brace-cleaned
/// form (seeding::clean, what every rendering shows); and the cleaned value CUT as a
/// subject_context line cuts it (SUBJECT_VALUE_MAX_BYTES) and as a brief line cuts it
/// (BRIEF_VALUE_MAX_BYTES), each without the trailing space a cut can leave, so a
/// value longer than a line keeps (hardware_specs, known_issues, a long model) is found
/// where a local step's output carried that line. In that order, no form twice. Whole
/// lines a cap drops are dropped whole, never cut, so they add no form.
pub fn device_value_forms(value: &str) -> Vec<String> {
    use crate::conductor::device_seeding::{BRIEF_VALUE_MAX_BYTES, SUBJECT_VALUE_MAX_BYTES};
    let cleaned = crate::conductor::seeding::clean(value);
    let mut forms = vec![value.to_owned()];
    let mut add = |f: String| {
        if !f.is_empty() && !forms.contains(&f) {
            forms.push(f);
        }
    };
    add(cleaned.clone());
    for max in [SUBJECT_VALUE_MAX_BYTES, BRIEF_VALUE_MAX_BYTES] {
        if cleaned.len() > max {
            let mut end = max;
            while !cleaned.is_char_boundary(end) {
                end -= 1;
            }
            add(cleaned[..end].trim_end().to_owned());
        }
    }
    forms
}

/// items.id=924: the device values `seed` holds that occur anywhere in `prompt` and are
/// not pass (see the header). Every form a rendering can show (device_value_forms) is
/// looked for, each found form a hit with the stored value's fact key.
pub fn classify_devices(prompt: &str, seed: &DeviceSeed) -> CarryHits {
    let mut hits = CarryHits::default();
    for v in seed.values() {
        if v.disclosure == Disclosure::Pass {
            continue;
        }
        for form in device_value_forms(&v.value) {
            if occurrences(prompt, &form).is_empty() {
                continue;
            }
            let hit = CarryHit {
                field_name: v.field.clone(),
                value: form,
                suggestion: v.suggestion.clone(),
                category: DEVICE_FIELD_CATEGORY,
                allowed: if v.access_credential {
                    AllowedAnswers::NO_STANDING_RELEASE
                } else {
                    AllowedAnswers::ALL
                },
                fact_key: Some(device_fact_key(&v.entity_id, &v.field, &v.value)),
            };
            match v.disclosure {
                Disclosure::Never => hits.remove.push(CarryHit {
                    suggestion: None,
                    allowed: AllowedAnswers::NO_RELEASE,
                    ..hit
                }),
                _ => hits.ask.push(hit),
            }
        }
    }
    hits
}

/// Byte ranges of every non-overlapping, case-insensitive (per character) occurrence of
/// `needle` in `hay`, left to right. A needle under MIN_VALUE_CHARS has none.
///
/// COND2-9: both sides are compared in NFC, so a value stored in one Unicode form is
/// found in a prompt that holds the other; the ranges are byte ranges of the ORIGINAL
/// `hay` (canonical_text::nfc_with_sources). Where that mapping cannot be built, the
/// original text is compared as before.
///
/// items.id=1087 P2: an invisible character (privacy::invisible, a joiner included)
/// on either side is read as nothing; a range covers those inside it.
pub fn occurrences(hay: &str, needle: &str) -> Vec<(usize, usize)> {
    let n: Vec<char> = canonical_text::nfc(needle)
        .chars()
        .filter(|&c| !is_invisible(c))
        .collect();
    if n.len() < MIN_VALUE_CHARS {
        return Vec::new();
    }
    let mut idx: Vec<(char, usize, usize)> = match canonical_text::nfc_with_sources(hay) {
        Some(mapped) => mapped,
        None => {
            let raw: Vec<(usize, char)> = hay.char_indices().collect();
            raw.iter()
                .enumerate()
                .map(|(k, &(b, c))| (c, b, raw.get(k + 1).map_or(hay.len(), |x| x.0)))
                .collect()
        }
    };
    idx.retain(|&(c, _, _)| !is_invisible(c));
    let eq = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let mut out = Vec::new();
    let mut i = 0;
    while i + n.len() <= idx.len() {
        if (0..n.len()).all(|k| eq(idx[i + k].0, n[k])) {
            let start = idx[i].1;
            let end = idx[i + n.len() - 1].2;
            // Two matches can share one source cluster only when a cluster's NFC is
            // several characters; keep them apart (non-overlapping ranges).
            if out.last().is_none_or(|&(_, prev_end)| prev_end <= start) {
                out.push((start, end));
            }
            i += n.len();
        } else {
            i += 1;
        }
    }
    out
}

/// Ranges that overlap, taken together. `members` are indexes into the input.
#[derive(Debug, PartialEq, Eq)]
pub struct Cluster {
    pub start: usize,
    pub end: usize,
    pub members: Vec<usize>,
}

/// items.id=1089: `ranges` grouped by overlap (chains included), ordered by start.
/// Ranges that only touch are separate.
pub fn clusters(ranges: &[(usize, usize)]) -> Vec<Cluster> {
    let mut order: Vec<usize> = (0..ranges.len()).collect();
    order.sort_by_key(|&i| ranges[i]);
    let mut out: Vec<Cluster> = Vec::new();
    for i in order {
        let (start, end) = ranges[i];
        match out.last_mut() {
            Some(c) if start < c.end => {
                c.end = c.end.max(end);
                c.members.push(i);
            }
            _ => out.push(Cluster {
                start,
                end,
                members: vec![i],
            }),
        }
    }
    out
}

/// The prompt with every kept-back value replaced by "[removed]", and the spans
/// raised for the ask values, with offsets into it.
///
/// items.id=1089: every value is found in the ORIGINAL prompt before anything is
/// removed, and overlapping occurrences are taken together, so no part of any value
/// stays behind. A group holding a kept-back value is removed whole. A value that
/// covers its group keeps its identity; a partial overlap is one joined span with
/// no suggestion and nothing to remember.
pub fn apply(prompt: &str, hits: &CarryHits) -> (String, Vec<SourceSpan>) {
    // (hit, removed)
    let mut found: Vec<(&CarryHit, bool)> = Vec::new();
    let mut ranges = Vec::new();
    for (list, removed) in [(&hits.remove, true), (&hits.ask, false)] {
        for hit in list {
            for range in occurrences(prompt, &hit.value) {
                found.push((hit, removed));
                ranges.push(range);
            }
        }
    }
    let mut out = String::with_capacity(prompt.len());
    let mut spans = Vec::new();
    let mut copied = 0;
    for c in clusters(&ranges) {
        out.push_str(&prompt[copied..c.start]);
        copied = c.end;
        if c.members.iter().any(|&i| found[i].1) {
            out.push_str(REMOVED_PLACEHOLDER);
            continue;
        }
        let text = &prompt[c.start..c.end];
        // Longest value first, then the order the hits were given.
        let mut members = c.members.clone();
        members.sort_by_key(|&i| (std::cmp::Reverse(found[i].0.value.chars().count()), i));
        let first = found[members[0]].0;
        let covering = members
            .iter()
            .find(|&&i| ranges[i] == (c.start, c.end))
            .map(|&i| found[i].0);
        let device = members
            .iter()
            .map(|&i| found[i].0)
            .find(|h| h.category == DEVICE_FIELD_CATEGORY);
        let identity = covering.unwrap_or_else(|| device.unwrap_or(first));
        let allowed = members
            .iter()
            .fold(AllowedAnswers::ALL, |a, &i| a.meet(found[i].0.allowed));
        let start = out.len();
        out.push_str(text);
        spans.push(SourceSpan {
            entity: PfEntityDecoded {
                start_byte: start,
                end_byte: out.len(),
                score: 1.0,
                label: identity.category.to_owned(),
                span_text: text.to_owned(),
            },
            suggestion: covering.and_then(|h| h.suggestion.clone()),
            allowed,
            fact_key: match covering {
                Some(h) => h.fact_key.clone(),
                None => Some(joined_key(text)),
            },
            members: if members.len() == 1 {
                Vec::new()
            } else {
                members
                    .iter()
                    .map(|&i| SourceMember {
                        label: found[i].0.category.to_owned(),
                        text: prompt[ranges[i].0..ranges[i].1].to_owned(),
                        fact_key: found[i].0.fact_key.clone(),
                    })
                    .collect()
            },
        });
    }
    out.push_str(&prompt[copied..]);
    (out, spans)
}

#[cfg(test)]
pub fn remove_values(prompt: &str, remove: &[CarryHit]) -> String {
    let hits = CarryHits {
        ask: vec![],
        remove: remove.to_vec(),
    };
    apply(prompt, &hits).0
}

#[cfg(test)]
pub fn source_spans(prompt: &str, ask: &[CarryHit]) -> Vec<SourceSpan> {
    let hits = CarryHits {
        ask: ask.to_vec(),
        remove: vec![],
    };
    apply(prompt, &hits).1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conductor::personal_fact_bridge::BRIDGE_SOURCE_ID;
    use crate::conductor::privacy::types::{PersonalField, Sensitivity};

    fn field(name: &str, value: &str, tier2: AbstractionPolicy, source: &str) -> PersonalField {
        PersonalField {
            field_name: name.to_owned(),
            field_value: value.to_owned(),
            sensitivity: Sensitivity::Personal,
            sensitivity_severity: 2,
            source_id: source.to_owned(),
            abstraction_tier2: tier2,
            abstraction_tier3: AbstractionPolicy::Omit,
        }
    }

    fn track(fields: Vec<PersonalField>) -> GateTrack {
        let mut t = GateTrack::new();
        for f in fields {
            t.add_field(f).unwrap();
        }
        t
    }

    fn names(h: &[CarryHit]) -> Vec<&str> {
        h.iter().map(|x| x.field_name.as_str()).collect()
    }

    /// COND2-9 (handoff 4 task 10): the same text in another Unicode normal form is
    /// still the same value. A prompt that carries "Chloe" plus a combining diaeresis
    /// (NFD) holds the stored "Chloë" (NFC), and the reverse; the ranges are byte
    /// ranges of the ORIGINAL prompt, so removal and spans stay exact.
    #[test]
    fn a_value_in_another_normal_form_is_found_with_exact_offsets() {
        let nfc_value = "Chlo\u{00eb} Brand";
        let nfd_value = "Chloe\u{0308} Brand";
        let prompt = format!("Ask {nfd_value} today");
        let start = "Ask ".len();
        assert_eq!(
            occurrences(&prompt, nfc_value),
            [(start, start + nfd_value.len())]
        );
        let prompt = format!("Ask {nfc_value} today");
        assert_eq!(
            occurrences(&prompt, nfd_value),
            [(start, start + nfc_value.len())]
        );
        // Removal replaces exactly the original bytes.
        let hit = CarryHit {
            field_name: "name".to_owned(),
            value: nfc_value.to_owned(),
            suggestion: None,
            category: CARRIED_FIELD_CATEGORY,
            allowed: AllowedAnswers::ALL,
            fact_key: None,
        };
        let nfd_prompt = format!("Ask {nfd_value} today");
        assert_eq!(
            remove_values(&nfd_prompt, std::slice::from_ref(&hit)),
            format!("Ask {REMOVED_PLACEHOLDER} today")
        );
        let spans = source_spans(&nfd_prompt, std::slice::from_ref(&hit));
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].entity.span_text, nfd_value);
        // The carry trigger (Gate 2's rule) sees it too.
        let t = track(vec![field(
            "employer",
            nfc_value,
            AbstractionPolicy::NotPermitted,
            BRIDGE_SOURCE_ID,
        )]);
        let h = classify(&[nfd_prompt.as_str()], &t, &[], 2);
        assert_eq!(names(&h.remove), ["employer"]);
    }

    /// A value is not found inside a longer canonical character: "Cafe" is not in
    /// "Caf\u{e9}" (NFC) nor in "Cafe" plus a combining acute (NFD), as before.
    #[test]
    fn a_value_is_not_found_inside_a_composed_character() {
        assert!(occurrences("at Caf\u{e9} now", "Cafe").is_empty());
        assert!(occurrences("at Cafe\u{0301} now", "Cafe").is_empty());
        assert_eq!(occurrences("at Cafe now", "Cafe"), [(3, 7)]);
    }

    #[test]
    fn the_minimum_matches_gate_2() {
        let t = track(vec![
            field("industry", "Ops", AbstractionPolicy::Omit, BRIDGE_SOURCE_ID),
            field(
                "employer",
                "Acme",
                AbstractionPolicy::Omit,
                BRIDGE_SOURCE_ID,
            ),
        ]);
        let m = scan_matches("ops at acme", &t, None);
        assert_eq!(
            m.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(),
            ["employer"]
        );
        assert!(occurrences("ops", "Ops").is_empty());
        assert_eq!(occurrences("acme", "Acme"), [(0, 4)]);
    }

    /// The policy at the step's tier decides: omit and summarize are asked (summarize with
    /// its label as the suggestion), not_permitted is removed, a field this step released
    /// raw is skipped, a non-bridged field and a short value are not scanned, and a
    /// paraphrase is not caught.
    #[test]
    fn classify_by_policy_source_and_what_was_shared() {
        let t = track(vec![
            field(
                "location_city",
                "Leeds",
                AbstractionPolicy::Omit,
                BRIDGE_SOURCE_ID,
            ),
            field(
                "job_title",
                "Staff Engineer",
                AbstractionPolicy::Summarize,
                BRIDGE_SOURCE_ID,
            ),
            field(
                "employer",
                "Acme Corp",
                AbstractionPolicy::NotPermitted,
                BRIDGE_SOURCE_ID,
            ),
            field(
                "industry",
                "Banking",
                AbstractionPolicy::Pass,
                BRIDGE_SOURCE_ID,
            ),
            field(
                "nickname",
                "Jojo-the-Great",
                AbstractionPolicy::Omit,
                "some_other_source",
            ),
            field("country", "UK", AbstractionPolicy::Omit, BRIDGE_SOURCE_ID),
        ]);
        let carried = [
            "A staff engineer in LEEDS at Acme Corp, banking, Jojo-the-Great, UK",
            "also West Yorkshire",
        ];
        let shared = vec!["industry".to_owned()];
        let h = classify(&carried, &t, &shared, 2);
        assert_eq!(names(&h.ask), ["job_title", "location_city"]);
        assert_eq!(names(&h.remove), ["employer"]);
        let job = &h.ask[0];
        assert_eq!(job.value, "Staff Engineer");
        let label = job.suggestion.as_deref().expect("a summarize label");
        assert_ne!(label, "Staff Engineer");
        assert!(h.ask[1].suggestion.is_none(), "omit offers no suggestion");
        assert!(h.remove[0].suggestion.is_none());
        // Without `shared`, the pass field released raw elsewhere is asked too.
        let h = classify(&carried, &t, &[], 2);
        assert!(names(&h.ask).contains(&"industry"));
        // A tier-1 abstraction (a hosted step at the floor) reads the tier-2 policy.
        assert_eq!(
            classify(&carried, &t, &shared, 1),
            classify(&carried, &t, &shared, 2)
        );
        // Nothing carried, nothing found.
        assert!(classify(&[], &t, &[], 2).is_empty());
    }

    /// Every occurrence is found, the user's typed text included, case-insensitively,
    /// with byte offsets that survive non-ASCII text before the match.
    #[test]
    fn occurrences_are_every_match_with_byte_offsets() {
        let p = "User: I live in leeds.\nRequirements: ünïcode — Leeds bike, LEEDS";
        let o = occurrences(p, "Leeds");
        assert_eq!(o.len(), 3);
        for (s, e) in o {
            assert!(p[s..e].eq_ignore_ascii_case("leeds"));
        }
        assert_eq!(occurrences("Leedsleeds", "Leeds"), [(0, 5), (5, 10)]);
        assert!(occurrences("Leed", "Leeds").is_empty());
    }

    /// items.id=1087 P2: a value hidden among invisible characters is found, and a
    /// range covers those inside it.
    #[test]
    fn an_invisible_character_on_either_side_is_read_as_nothing() {
        for c in crate::conductor::privacy::invisible::SAMPLES {
            let hay = format!("code Rm4{c}vexed{c}9 ok");
            let o = occurrences(&hay, "rm4vexed9");
            assert_eq!(o.len(), 1, "{hay:?}");
            assert_eq!(&hay[o[0].0..o[0].1], format!("Rm4{c}vexed{c}9"));
            let needle = format!("Rm4{c}vexed9");
            assert_eq!(occurrences("code Rm4vexed9 ok", &needle), [(5, 14)]);
            // Fewer than four characters that show are no value.
            assert!(occurrences("abc", &format!("a{c}b{c}c{c}")).is_empty());
        }
    }

    /// A value inside another is covered by one span, so the spans always apply.
    #[test]
    fn overlapping_values_keep_the_longest_and_removal_replaces_every_occurrence() {
        let hit = |n: &str, v: &str| CarryHit {
            field_name: n.to_owned(),
            value: v.to_owned(),
            suggestion: None,
            category: CARRIED_FIELD_CATEGORY,
            allowed: AllowedAnswers::ALL,
            fact_key: None,
        };
        let ask = [hit("location_city", "Leeds"), hit("employer", "Leeds Bank")];
        let p = "At Leeds Bank in Leeds.";
        let spans = source_spans(p, &ask);
        let got: Vec<&str> = spans.iter().map(|s| s.entity.span_text.as_str()).collect();
        assert_eq!(got, ["Leeds Bank", "Leeds"]);
        assert!(spans
            .iter()
            .all(|s| s.entity.label == CARRIED_FIELD_CATEGORY));
        assert_eq!(remove_values(p, &ask), "At [removed] in [removed].");
        assert_eq!(remove_values(p, &[]), p);
    }

    fn ask_hit(n: &str, v: &str) -> CarryHit {
        CarryHit {
            field_name: n.to_owned(),
            value: v.to_owned(),
            suggestion: Some("[label]".to_owned()),
            category: CARRIED_FIELD_CATEGORY,
            allowed: AllowedAnswers::ALL,
            fact_key: None,
        }
    }

    // items.id=1089 (L-20): no part of an overlapping value stays behind.
    #[test]
    fn a_partial_overlap_is_one_span_covering_both_values() {
        let p = "I work at Kingston upon Hull Marine Ltd.";
        let hits = CarryHits {
            ask: vec![
                ask_hit("location_city", "Kingston upon Hull"),
                ask_hit("employer", "Hull Marine Ltd"),
            ],
            remove: vec![],
        };
        let (out, spans) = apply(p, &hits);
        assert_eq!(out, p);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].entity.span_text, "Kingston upon Hull Marine Ltd");
        assert_eq!(spans[0].suggestion, None);
        assert_eq!(spans[0].members.len(), 2);
        assert!(spans[0]
            .fact_key
            .as_deref()
            .is_some_and(|k| k.starts_with("joined:")));
    }

    #[test]
    fn a_value_overlapping_a_removed_one_is_removed_with_it() {
        let p = "I work at Kingston upon Hull Marine Ltd, near Kingston upon Hull.";
        let hits = CarryHits {
            ask: vec![ask_hit("location_city", "Kingston upon Hull")],
            remove: vec![ask_hit("employer", "Hull Marine Ltd")],
        };
        let (out, spans) = apply(p, &hits);
        assert_eq!(out, "I work at [removed], near Kingston upon Hull.");
        assert_eq!(spans.len(), 1);
        assert_eq!(
            &out[spans[0].entity.start_byte..spans[0].entity.end_byte],
            "Kingston upon Hull"
        );
    }

    #[test]
    fn a_value_that_covers_the_others_keeps_its_own_identity() {
        let hits = CarryHits {
            ask: vec![
                ask_hit("location_city", "Leeds"),
                ask_hit("employer", "Leeds Bank"),
            ],
            remove: vec![],
        };
        let (_, spans) = apply("At Leeds Bank.", &hits);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].entity.span_text, "Leeds Bank");
        assert_eq!(spans[0].suggestion.as_deref(), Some("[label]"));
        assert_eq!(spans[0].fact_key, None);
        assert_eq!(spans[0].members.len(), 2);
    }

    /// Debug never prints a value.
    #[test]
    fn debug_never_prints_the_value() {
        let h = CarryHit {
            field_name: "location_city".to_owned(),
            value: "SECRET-CITY".to_owned(),
            suggestion: Some("SECRET-LABEL".to_owned()),
            category: CARRIED_FIELD_CATEGORY,
            allowed: AllowedAnswers::ALL,
            fact_key: None,
        };
        let d = format!("{h:?}");
        assert!(!d.contains("SECRET"), "{d}");
        let s = source_spans("in SECRET-CITY", &[h]);
        let d = format!("{s:?}");
        assert!(!d.contains("SECRET"), "{d}");
    }

    // -- items.id=924: device values ---------------------------------------------

    use crate::conductor::device_seeding::{SeededValue, DEVICE_NAME_FIELD};

    fn dv(field: &str, value: &str, d: Disclosure, cred: bool, sugg: Option<&str>) -> SeededValue {
        SeededValue {
            entity_id: "ent-1".to_owned(),
            field: field.to_owned(),
            value: value.to_owned(),
            disclosure: d,
            access_credential: cred,
            suggestion: sugg.map(str::to_owned),
        }
    }

    fn rma_seed() -> DeviceSeed {
        DeviceSeed::for_test(
            vec![
                dv(
                    DEVICE_NAME_FIELD,
                    "Study laptop",
                    Disclosure::Ask,
                    false,
                    Some("[device]"),
                ),
                dv(
                    "serial_number",
                    "PF2ABC3D",
                    Disclosure::Ask,
                    false,
                    Some("[serial number]"),
                ),
                dv("make", "Lenovo", Disclosure::Pass, false, None),
                dv(
                    "warranty_contact",
                    "help@warranty.example",
                    Disclosure::Never,
                    false,
                    None,
                ),
                dv(
                    "retailer",
                    "Box",
                    Disclosure::Ask,
                    false,
                    Some("[retailer]"),
                ),
            ],
            None,
        )
    }

    /// An ask value is raised wherever it is (a derived text, a carried output, the
    /// user's own words), with its suggestion, its device key and its allowed answers:
    /// every answer for the name and the serial (decisions.id=956). A never
    /// value is removed and never raised; a pass value and a value under 4 characters
    /// are not looked at.
    #[test]
    fn device_values_are_raised_by_disclosure_wherever_they_occur() {
        let prompt = "RMA for my study LAPTOP? No: Study laptop, S/N PF2ABC3D (pf2abc3d typed), \
                      Lenovo, bought at Box, contact help@warranty.example";
        let hits = classify_devices(prompt, &rma_seed());
        let ask: Vec<(&str, &str)> = hits
            .ask
            .iter()
            .map(|h| (h.field_name.as_str(), h.value.as_str()))
            .collect();
        assert_eq!(
            ask,
            [
                (DEVICE_NAME_FIELD, "Study laptop"),
                ("serial_number", "PF2ABC3D")
            ]
        );
        assert_eq!(hits.remove.len(), 1);
        assert_eq!(hits.remove[0].field_name, "warranty_contact");
        assert_eq!(hits.remove[0].allowed, AllowedAnswers::NO_RELEASE);

        let cleaned = remove_values(prompt, &hits.remove);
        assert!(!cleaned.contains("help@warranty.example"));
        let spans = source_spans(&cleaned, &hits.ask);
        let got: Vec<(&str, Option<&str>, AllowedAnswers)> = spans
            .iter()
            .map(|s| {
                (
                    s.entity.span_text.as_str(),
                    s.suggestion.as_deref(),
                    s.allowed,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("study LAPTOP", Some("[device]"), AllowedAnswers::ALL),
                ("Study laptop", Some("[device]"), AllowedAnswers::ALL),
                ("PF2ABC3D", Some("[serial number]"), AllowedAnswers::ALL),
                ("pf2abc3d", Some("[serial number]"), AllowedAnswers::ALL),
            ]
        );
        for s in &spans {
            assert_eq!(s.entity.label, DEVICE_FIELD_CATEGORY);
            assert_eq!(
                &cleaned[s.entity.start_byte..s.entity.end_byte],
                s.entity.span_text
            );
        }
        assert_eq!(
            spans[2].fact_key,
            Some(device_fact_key("ent-1", "serial_number", "PF2ABC3D"))
        );
        assert_eq!(
            spans[2].fact_key, spans[3].fact_key,
            "one fact, both occurrences"
        );
        assert_eq!(
            spans[0].fact_key, spans[1].fact_key,
            "the name in either case"
        );
        // Nothing seeded, nothing raised.
        assert!(classify_devices(prompt, &DeviceSeed::default()).is_empty());
    }

    /// decisions.id=956: the serial is an ordinary ask field, so its span allows every
    /// answer, a remembered release included. A field the seed marks as an access
    /// credential (a fixture: no shipped field has the flag) is still a live release
    /// only, and its removal rule for a never value is unchanged.
    #[test]
    fn only_a_flagged_field_is_restricted_to_a_live_release() {
        let seed = DeviceSeed::for_test(
            vec![
                dv(
                    "serial_number",
                    "PF2ABC3D",
                    Disclosure::Ask,
                    false,
                    Some("[serial number]"),
                ),
                dv(
                    "fixture_credential",
                    "ZX-4471-Q",
                    Disclosure::Ask,
                    true,
                    Some("[fixture]"),
                ),
            ],
            None,
        );
        let hits = classify_devices("S/N PF2ABC3D and ref ZX-4471-Q", &seed);
        let got: Vec<(&str, AllowedAnswers)> = hits
            .ask
            .iter()
            .map(|h| (h.field_name.as_str(), h.allowed))
            .collect();
        assert_eq!(
            got,
            [
                ("serial_number", AllowedAnswers::ALL),
                ("fixture_credential", AllowedAnswers::NO_STANDING_RELEASE),
            ]
        );
    }

    /// The forms a rendering shows: a stored value with braces renders cleaned
    /// (parentheses), and both forms are looked for. A reformatted value is missed (a
    /// stated limit).
    #[test]
    fn a_device_value_is_found_stored_or_cleaned_and_missed_when_reformatted() {
        let seed = DeviceSeed::for_test(
            vec![dv(
                "serial_number",
                "AB{12}CD",
                Disclosure::Ask,
                false,
                Some("[serial number]"),
            )],
            None,
        );
        let a = classify_devices("Serial number: AB(12)CD", &seed);
        assert_eq!(a.ask.len(), 1);
        assert_eq!(a.ask[0].value, "AB(12)CD");
        let b = classify_devices("model said AB{12}CD", &seed);
        assert_eq!(b.ask[0].value, "AB{12}CD");
        assert_eq!(
            a.ask[0].fact_key, b.ask[0].fact_key,
            "keyed by the stored value"
        );
        assert!(
            classify_devices("AB 12 CD", &seed).is_empty(),
            "reformatted: missed"
        );
    }

    // -- items.id=952 follow-up J1 (ENFORCE): Private on the carry path -------------

    /// The first `max` bytes of `s` on a character boundary (the renderings' cut).
    fn prefix(s: &str, max: usize) -> &str {
        let mut end = max.min(s.len());
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        &s[..end]
    }

    /// J1-2: a LOCAL step received the full local subject_context and brief of a device
    /// the user set to Private, and a later HOSTED step carries that step's output. The
    /// carry scan removes every value of the device from the prompt, its general facts
    /// included, and raises none for review (the old code passed make, model, versions,
    /// specs, connection and known issues as at Sensitive). At Sensitive the general
    /// facts still go out, as before.
    #[test]
    fn at_private_the_carry_scan_removes_every_value_of_a_carried_local_rendering() {
        use crate::conductor::device_seeding::{entity_for_test, general_facts_for_test};
        let cat = crate::conductor::device_fields::registry().unwrap();
        let facts = general_facts_for_test();
        for (redact, hide) in [(true, true), (true, false)] {
            let entity = entity_for_test("ent-1", "Study laptop", redact, hide);
            let mut seed = DeviceSeed::default();
            let local = seed.add_for_test(cat, &entity, &facts, true);
            let brief = DeviceSeed::local_brief_for_test(cat, &entity, &facts);
            seed.add_for_test(cat, &entity, &facts, false);
            let prompt = format!(
                "Summary from the earlier step:\n{local}\n{brief}\nPlease draft the support email."
            );
            let hits = classify_devices(&prompt, &seed);
            let out = remove_values(&prompt, &hits.remove).to_lowercase();
            if hide {
                assert!(hits.ask.is_empty(), "nothing is asked at Private");
                assert!(!out.contains("study laptop"), "{out}");
                for f in &facts {
                    let v = crate::conductor::seeding::clean(&f.value).to_lowercase();
                    for form in [v.as_str(), prefix(&v, 60), prefix(&v, 40)] {
                        assert!(
                            !out.contains(form.trim_end()),
                            "{} left in the prompt: {form}",
                            f.field_name
                        );
                    }
                }
            } else {
                for kept in ["lenovo", "windows 11 pro 23h2", "wi-fi 6e"] {
                    assert!(out.contains(kept), "Sensitive keeps {kept}");
                }
                assert!(!out.contains("pf2abc3d"), "the serial stays out");
            }
        }
    }

    /// J1-3: the scan looks for every form a rendering makes of a value, not only the
    /// stored and the brace-cleaned one: the cut at SUBJECT_VALUE_MAX_BYTES a
    /// subject_context line makes and the cut at BRIEF_VALUE_MAX_BYTES a brief line
    /// makes, each without the trailing space a cut can leave. A cut form keeps the
    /// stored value's fact key. A value no longer than a cut has no extra form.
    #[test]
    fn the_cut_forms_a_rendering_makes_are_scanned_with_the_stored_values_key() {
        use crate::conductor::device_seeding::{BRIEF_VALUE_MAX_BYTES, SUBJECT_VALUE_MAX_BYTES};
        let issues = format!(
            "{}{}",
            "a".repeat(SUBJECT_VALUE_MAX_BYTES - 1),
            " tail ".repeat(30)
        );
        let model = format!("{} Deep Black Weave", "b".repeat(BRIEF_VALUE_MAX_BYTES - 1));
        let retailer = format!("{}{}", "Electronics Superstore ".repeat(3), "of Leeds");
        let seed = DeviceSeed::for_test(
            vec![
                dv("known_issues", &issues, Disclosure::Never, false, None),
                dv("model", &model, Disclosure::Never, false, None),
                dv(
                    "retailer",
                    &retailer,
                    Disclosure::Ask,
                    false,
                    Some("[retailer]"),
                ),
            ],
            None,
        );
        // Each value occurs only as a rendering cut it, the line then trimmed.
        let cut200 = prefix(&issues, SUBJECT_VALUE_MAX_BYTES).trim_end();
        let cut60 = prefix(&model, BRIEF_VALUE_MAX_BYTES).trim_end();
        let retail60 = prefix(&retailer, BRIEF_VALUE_MAX_BYTES).trim_end();
        assert!(!cut200.ends_with(' ') && cut200.len() < SUBJECT_VALUE_MAX_BYTES);
        let prompt = format!("Known issues: {cut200}\n| Model: {cut60}\nBought at {retail60}.");
        let hits = classify_devices(&prompt, &seed);
        let removed: Vec<(&str, &str)> = hits
            .remove
            .iter()
            .map(|h| (h.field_name.as_str(), h.value.as_str()))
            .collect();
        // The cut form found for each (a shorter cut of the same value may be found
        // too, inside it: the removal takes the longest).
        assert!(removed.contains(&("known_issues", cut200)), "{removed:?}");
        assert!(removed.contains(&("model", cut60)), "{removed:?}");
        assert!(removed
            .iter()
            .all(|(f, _)| *f == "known_issues" || *f == "model"));
        let out = remove_values(&prompt, &hits.remove);
        assert_eq!(
            out,
            format!("Known issues: [removed]\n| Model: [removed]\nBought at {retail60}.")
        );
        assert_eq!(
            hits.ask.len(),
            1,
            "the 60-byte cut only (the 200-byte one is the whole)"
        );
        assert_eq!(hits.ask[0].value, retail60);
        assert_eq!(
            hits.ask[0].fact_key,
            Some(device_fact_key("ent-1", "retailer", &retailer)),
            "a cut form keeps the stored value's key"
        );
        // A short value has its two forms only (no duplicate hits).
        let short = DeviceSeed::for_test(
            vec![dv(
                "serial_number",
                "PF2ABC3D",
                Disclosure::Ask,
                false,
                None,
            )],
            None,
        );
        assert_eq!(classify_devices("S/N PF2ABC3D", &short).ask.len(), 1);
    }

    #[test]
    fn a_copy_asks_about_saved_city_job_employer_and_industry_and_nothing_else() {
        let fact = |id: &str, entity: Option<&str>, name: &str, value: &str| {
            crate::conductor::types::EntityFact {
                id: id.to_owned(),
                entity_id: entity.map(str::to_owned),
                field_name: name.to_owned(),
                field_value: value.to_owned(),
                sensitivity: "personal".to_owned(),
                sensitivity_severity: 2,
                source_persona_id: "p".to_owned(),
                cross_persona_export: false,
                origin_persona_id: None,
                restricted: None,
            }
        };
        let facts = [
            fact("1", None, "location_city", "Leeds"),
            fact("2", None, "job_title", "Ferry pilot"),
            fact("3", None, "employer", "Acme {North}"),
            fact("4", None, "industry", "Shipping"),
            fact("5", None, "favourite_tea", "Assam"),
            fact("6", Some("router"), "location_city", "Hallway"),
            fact("7", None, "location_city", "Ely"),
        ];
        let hits = saved_detail_hits(&facts).expect("catalogue");
        assert!(
            hits.remove.is_empty(),
            "nothing is removed without an answer"
        );
        let text = "A ferry pilot in shipping at Acme (North), Leeds. Assam, Hallway, Ely.";
        let (kept, spans) = apply(text, &hits);
        assert_eq!(kept, text);
        let got: Vec<(&str, Option<&str>, Option<&str>)> = spans
            .iter()
            .map(|s| {
                (
                    s.entity.span_text.as_str(),
                    s.suggestion.as_deref(),
                    s.fact_key.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("ferry pilot", Some("[job title]"), Some("entity_facts:2")),
                ("shipping", Some("[industry]"), Some("entity_facts:4")),
                ("Acme (North)", Some("[employer]"), Some("entity_facts:3")),
                ("Leeds", Some("[city]"), Some("entity_facts:1")),
            ]
        );
    }
}
