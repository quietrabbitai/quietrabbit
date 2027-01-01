//! items.id=939: the private-detail check of a search before it is offered. Spans
//! come from the Privacy Filter, from an exact match of the user's saved values
//! and (items.id=1087) from the fixed high-risk patterns. Only those are caught: a
//! health topic with no name or number is not flagged, which is why the user
//! always sees the exact text.
//!
//! It fails closed in every build, debug included: with no filter, a failed or
//! timed-out call, or a span that does not fit the text, nothing is offered.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use crate::conductor::carry_scan::occurrences;
use crate::conductor::privacy::high_risk;
use crate::conductor::privacy::privacy_filter::{self, ChunkedOutcome, PfEntityDecoded};
use crate::conductor::privacy::PF_TIMEOUT_SECS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckError {
    /// The Privacy Filter is not available.
    NotReady,
    /// It failed, timed out or returned spans that cannot be used.
    Failed,
}

/// The classifier, injectable so tests drive every outcome.
pub trait Classifier: Send + Sync {
    fn classify<'a>(
        &'a self,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<PfEntityDecoded>, CheckError>> + Send + 'a>>;
}

/// The Privacy Filter. No debug-build fallback.
pub struct PrivacyFilterClassifier;

impl Classifier for PrivacyFilterClassifier {
    fn classify<'a>(
        &'a self,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<PfEntityDecoded>, CheckError>> + Send + 'a>> {
        Box::pin(async move {
            if !privacy_filter::is_available_off_executor().await {
                return Err(CheckError::NotReady);
            }
            let outcome = privacy_filter::classify_chunked(
                text,
                Duration::from_secs(PF_TIMEOUT_SECS),
                |chunk| privacy_filter::run_classify_blocking(chunk, 0.0),
            )
            .await;
            match outcome {
                ChunkedOutcome::Entities(found) => Ok(found),
                _ => Err(CheckError::Failed),
            }
        })
    }
}

/// A search after the check. Debug never prints either text.
#[derive(Clone, PartialEq, Eq)]
pub enum Checked {
    Plain(String),
    Sensitive {
        as_written: String,
        /// None when nothing usable is left once the private details are out.
        cleaned: Option<String>,
    },
}

impl std::fmt::Debug for Checked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Checked::Plain(_) => f.write_str("Checked::Plain"),
            Checked::Sensitive { cleaned, .. } => f
                .debug_struct("Checked::Sensitive")
                .field("has_cleaned", &cleaned.is_some())
                .finish_non_exhaustive(),
        }
    }
}

/// The word that stands for a saved value in a cleaned search.
const SAVED_VALUE_WORD: &str = "a personal detail";

/// The word that stands for a filter span; None removes it (account numbers,
/// secrets and any type not listed).
fn word_for(label: &str) -> Option<&'static str> {
    match label {
        "private_person" => Some("a person"),
        "private_address" => Some("an address"),
        "private_email" => Some("an email address"),
        "private_phone" => Some("a phone number"),
        "private_url" => Some("a web page"),
        "private_date" => Some("a date"),
        _ => None,
    }
}

struct Cut {
    start: usize,
    end: usize,
    word: Option<&'static str>,
}

/// Check `query` (already clean) against the filter's spans, the saved values and
/// the high-risk patterns.
pub async fn check(
    query: &str,
    saved_values: &[String],
    classifier: &dyn Classifier,
) -> Result<Checked, CheckError> {
    let mut cuts = Vec::new();
    for e in classifier.classify(query).await? {
        if e.start_byte > e.end_byte
            || !query.is_char_boundary(e.start_byte)
            || !query.is_char_boundary(e.end_byte)
        {
            return Err(CheckError::Failed);
        }
        if e.start_byte < e.end_byte {
            cuts.push(Cut {
                start: e.start_byte,
                end: e.end_byte,
                word: word_for(&e.label),
            });
        }
    }
    for value in saved_values {
        let value = super::address::normalize(value);
        for (start, end) in occurrences(query, &value) {
            cuts.push(Cut {
                start,
                end,
                word: Some(SAVED_VALUE_WORD),
            });
        }
    }
    // items.id=1087: after the classifier, so a missing or failed filter still
    // offers nothing. A search is a short line, so this stays on this thread.
    for hit in high_risk::locate_all(query) {
        cuts.push(Cut {
            start: hit.start,
            end: hit.end,
            word: None,
        });
    }
    if cuts.is_empty() {
        return Ok(Checked::Plain(query.to_owned()));
    }
    Ok(Checked::Sensitive {
        as_written: query.to_owned(),
        cleaned: cleaned(query, cuts),
    })
}

/// `query` with every cut replaced. Overlapping cuts become one; if any part of it
/// is to be removed, all of it is. None when no word of three or more letters or
/// digits of the user's own text is left.
fn cleaned(query: &str, mut cuts: Vec<Cut>) -> Option<String> {
    cuts.sort_by_key(|c| (c.start, std::cmp::Reverse(c.end)));
    let mut merged: Vec<Cut> = Vec::with_capacity(cuts.len());
    for cut in cuts {
        match merged.last_mut() {
            Some(last) if cut.start < last.end => {
                last.end = last.end.max(cut.end);
                if cut.word.is_none() {
                    last.word = None;
                }
            }
            _ => merged.push(cut),
        }
    }
    let mut out = String::new();
    let mut kept = String::new();
    let mut at = 0;
    for cut in &merged {
        out.push_str(&query[at..cut.start]);
        kept.push_str(&query[at..cut.start]);
        kept.push(' ');
        if let Some(word) = cut.word {
            out.push(' ');
            out.push_str(word);
            out.push(' ');
        }
        at = cut.end;
    }
    out.push_str(&query[at..]);
    kept.push_str(&query[at..]);
    let usable = kept
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.chars().count() >= 3);
    if !usable {
        return None;
    }
    // items.id=1087: a removal can join two halves into a detail again.
    super::address::clean_query(&tidy(&out))
        .ok()
        .filter(|text| high_risk::locate_all(text).is_empty())
}

/// Remove the space the padding put before punctuation ("a person 's").
fn tidy(text: &str) -> String {
    let mut out = super::address::normalize(text);
    for mark in [",", ".", "?", "!", ";", ":", "'s", "\u{2019}s"] {
        out = out.replace(&format!(" {mark}"), mark);
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Marks each given substring of the text with a label.
    pub(crate) struct Fake(pub Result<Vec<(&'static str, &'static str)>, CheckError>);

    impl Classifier for Fake {
        fn classify<'a>(
            &'a self,
            text: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<PfEntityDecoded>, CheckError>> + Send + 'a>>
        {
            Box::pin(async move {
                let spans = self.0.clone()?;
                Ok(spans
                    .iter()
                    .filter_map(|(needle, label)| {
                        let start = text.find(needle)?;
                        Some(PfEntityDecoded {
                            start_byte: start,
                            end_byte: start + needle.len(),
                            score: 0.99,
                            label: (*label).to_owned(),
                            span_text: (*needle).to_owned(),
                        })
                    })
                    .collect())
            })
        }
    }

    #[tokio::test]
    async fn nothing_found_is_plain() {
        let got = check("tax deadline 2027", &[], &Fake(Ok(vec![])))
            .await
            .unwrap();
        assert_eq!(got, Checked::Plain("tax deadline 2027".to_owned()));
    }

    #[tokio::test]
    async fn spans_and_saved_values_are_replaced_in_the_cleaned_text() {
        let query = "clinic near 14 Elm Street for Dana Reyes, asthma plan Zeta-9";
        let got = check(
            query,
            &["zeta-9".to_owned()],
            &Fake(Ok(vec![
                ("14 Elm Street", "private_address"),
                ("Dana Reyes", "private_person"),
            ])),
        )
        .await
        .unwrap();
        assert_eq!(
            got,
            Checked::Sensitive {
                as_written: query.to_owned(),
                cleaned: Some(
                    "clinic near an address for a person, asthma plan a personal detail".to_owned()
                ),
            }
        );
    }

    #[tokio::test]
    async fn a_saved_value_alone_makes_the_search_sensitive() {
        let got = check(
            "events in Quillford",
            &["Quillford".to_owned()],
            &Fake(Ok(vec![])),
        )
        .await
        .unwrap();
        assert!(matches!(got, Checked::Sensitive { .. }));
    }

    #[tokio::test]
    async fn accounts_secrets_and_unknown_types_are_removed() {
        let got = check(
            "bank fees 12345678 hunter2 XQ",
            &[],
            &Fake(Ok(vec![
                ("12345678", "account_number"),
                ("hunter2", "secret"),
                ("XQ", "something_new"),
            ])),
        )
        .await
        .unwrap();
        let Checked::Sensitive { cleaned, .. } = got else {
            panic!("sensitive");
        };
        assert_eq!(cleaned.as_deref(), Some("bank fees"));
    }

    #[tokio::test]
    async fn an_overlap_with_a_removed_type_removes_the_whole_range() {
        let got = check(
            "reset code for hunter2 login",
            &["for hunter2".to_owned()],
            &Fake(Ok(vec![("hunter2", "secret")])),
        )
        .await
        .unwrap();
        let Checked::Sensitive { cleaned, .. } = got else {
            panic!("sensitive");
        };
        assert_eq!(cleaned.as_deref(), Some("reset code login"));
    }

    #[tokio::test]
    async fn no_cleaned_text_when_nothing_of_the_users_is_left() {
        let got = check(
            "Dana Reyes",
            &[],
            &Fake(Ok(vec![("Dana Reyes", "private_person")])),
        )
        .await
        .unwrap();
        let Checked::Sensitive { cleaned, .. } = &got else {
            panic!("sensitive");
        };
        assert_eq!(cleaned.as_deref(), None);
    }

    #[tokio::test]
    async fn a_failed_or_missing_filter_offers_nothing() {
        for error in [CheckError::NotReady, CheckError::Failed] {
            assert_eq!(check("weather", &[], &Fake(Err(error))).await, Err(error));
        }
    }

    // items.id=1087: the fixed patterns, whatever the filter finds. Invented and
    // published test values only.
    #[tokio::test]
    async fn a_high_risk_detail_makes_the_search_sensitive_and_leaves_the_cleaned_text() {
        let cases = [
            (
                "why was card 4111 1111 1111 1111 declined",
                vec![],
                "why was card declined",
            ),
            (
                "renew passport number 123456789 online",
                vec![],
                "renew passport number online",
            ),
            // The filter's span covers part of it: all of it goes.
            (
                "why was card 4111 1111 1111 1111 declined",
                vec![("1111 1111", "account_number")],
                "why was card declined",
            ),
            (
                "why was card 4111 1111 1111 1111 declined",
                vec![("card 4111", "private_person")],
                "why was declined",
            ),
        ];
        for (query, spans, want) in cases {
            let got = check(query, &[], &Fake(Ok(spans.clone()))).await.unwrap();
            assert_eq!(
                got,
                Checked::Sensitive {
                    as_written: query.to_owned(),
                    cleaned: Some(want.to_owned()),
                },
                "{query} {spans:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_order_number_in_a_search_is_not_flagged() {
        let query = "track order number 4111 1111 1111 1111";
        let got = check(query, &[], &Fake(Ok(vec![]))).await.unwrap();
        assert_eq!(got, Checked::Plain(query.to_owned()));
    }

    #[tokio::test]
    async fn no_cleaned_text_that_would_still_hold_one() {
        // Taking the middle out joins the two ends into a card number again.
        let query = "4111 1111 zebra 1111 1111 help";
        let got = check(query, &[], &Fake(Ok(vec![("zebra", "secret")])))
            .await
            .unwrap();
        let Checked::Sensitive { cleaned, .. } = &got else {
            panic!("sensitive");
        };
        assert_eq!(cleaned.as_deref(), None);
    }

    // items.id=1087 P2 (task 162 fix (1)): the search as the card shows it has no
    // invisible character, and a detail hidden among them is caught.
    #[tokio::test]
    async fn a_detail_hidden_among_invisible_characters_is_caught_in_a_search() {
        use crate::conductor::privacy::invisible::{is_invisible, SAMPLES};
        for c in SAMPLES {
            let typed =
                format!("clinic for {c}Zeta-9{c} and card 4111{c} 1111 1{c}111 1111{c} declined");
            let query = super::super::address::clean_query(&typed).unwrap();
            assert!(!query.chars().any(is_invisible), "{query:?}");
            // A saved value with the character inside it matches too.
            let saved = [format!("ze{c}ta-9")];
            let got = check(&query, &saved, &Fake(Ok(vec![]))).await.unwrap();
            if ['\u{200c}', '\u{200d}'].contains(&c) {
                // A joiner between two letters is kept in the value, and a value
                // is matched as written (task 162 point (2)).
                continue;
            }
            assert_eq!(
                got,
                Checked::Sensitive {
                    as_written: query.clone(),
                    cleaned: Some("clinic for a personal detail and card declined".to_owned()),
                },
                "{typed:?}"
            );
        }
    }

    #[test]
    fn debug_never_prints_the_search() {
        let checked = Checked::Sensitive {
            as_written: "marker-a".to_owned(),
            cleaned: Some("marker-b".to_owned()),
        };
        let shown = format!("{checked:?} {:?}", Checked::Plain("marker-c".to_owned()));
        assert!(!shown.contains("marker"), "{shown}");
    }
}
