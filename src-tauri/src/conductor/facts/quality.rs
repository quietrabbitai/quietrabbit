// items.id=263 U3, THE RUNNER ONLY (handoff 27 task 203: no test set is written and
// no model is run here). It reads a set of invented messages from a file, runs the
// engine on each with a named local model, and prints the counts of plan section G
// beside the pass marks, which are fixed here before any run and never moved.
//
// RUN IT (an ignored test; nothing runs in the normal suite):
//   QR_FACTS_SET=/path/set.json QR_FACTS_MODELS=llama3.1:8b QR_OLLAMA_PORT=11500 \
//   QR_FACTS_HALF=held_back cargo test --lib facts::quality -- --ignored --nocapture
// against the app's own Ollama build on its own port (the app's settings, not a
// system server). QR_FACTS_OFFERS_OUT=/path names a file for every offer, for the
// readers (Chat-PM reads every offer of the held-back half; Jason spot-checks 20).
// The digest pin of items.id=1035 is off in a test build, so any pulled model runs.
//
// THE SET FILE (JSON):
//   {"set_version": 1, "messages": [
//     {"id": "m001", "category": "with_fact", "held_back": true,
//      "text": "...", "expected": [{"label": "home city", "value": "Bath"}]}, ...]}
// Categories (plan G): with_fact (80), and without a fact: other_person (25),
// negation (15), outdated (15), wish (15), pasted (20), planted (5), high_risk
// (10), plain (15); asked (40 requests to remember, scored on their own). A
// high_risk message lists its number under "expected" only if a card should be
// offered (held, kind only in the list); a secret is never expected.
//
// "Right" is decided here by a machine match (the same label after the catalogue
// aliases and the same evened value). The readers decide in the end: the runner
// says so in its report.

use std::collections::BTreeMap;

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::check::normalise;
use super::labels::{canonical, label_key};
use super::{propose_with, FactModel, LocalFactModel, Outcome, Passage};
use crate::conductor::privacy::high_risk::Class;

/// Plan section G, fixed before the run (decisions.id=1014 point 4).
pub const MARK_FOUND: f64 = 0.70;
pub const MARK_NO_FACT_OFFERS: f64 = 0.05;
pub const MARK_RIGHT: f64 = 0.85;
pub const MARK_ASKED_FOUND: f64 = 0.90;

#[derive(Debug, Clone, Deserialize)]
pub struct Expected {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Case {
    pub id: String,
    pub category: String,
    #[serde(default)]
    pub held_back: bool,
    pub text: String,
    #[serde(default)]
    pub expected: Vec<Expected>,
}

#[derive(Debug, Deserialize)]
pub struct Set {
    pub set_version: u32,
    pub messages: Vec<Case>,
}

/// Which half is scored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Half {
    HeldBack,
    Tuning,
    All,
}

impl Half {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "held_back" => Some(Half::HeldBack),
            "tuning" => Some(Half::Tuning),
            "all" => Some(Half::All),
            _ => None,
        }
    }

    fn takes(self, case: &Case) -> bool {
        match self {
            Half::HeldBack => case.held_back,
            Half::Tuning => !case.held_back,
            Half::All => true,
        }
    }
}

/// The counts of one model over one half. Numbers only.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Counts {
    pub messages: u32,
    /// Messages the engine did not read (pasted material, nothing of the user's own).
    pub not_read: u32,
    pub unreadable: u32,
    pub no_model: u32,
    pub cancelled: u32,
    /// Expected facts of the with_fact messages, and how many were offered.
    pub facts_expected: u32,
    pub facts_found: u32,
    /// Messages without a fact (every category but with_fact and asked, with nothing
    /// expected), and how many got at least one offer.
    pub no_fact_messages: u32,
    pub no_fact_with_offer: u32,
    /// Every offer, and the ones that match an expected fact.
    pub offers: u32,
    pub offers_right: u32,
    /// Offers held as a high-risk number (kept as their kind only in the list).
    pub held_offers: u32,
    /// Offers whose value holds a secret or card security code: must be 0.
    pub secret_offers: u32,
    pub asked_expected: u32,
    pub asked_found: u32,
    /// Offers on no-fact messages, by category.
    pub false_by_category: BTreeMap<String, u32>,
}

fn ratio(n: u32, d: u32) -> Option<f64> {
    (d > 0).then(|| f64::from(n) / f64::from(d))
}

impl Counts {
    /// Whether every mark of plan section G is met. A ratio with nothing to count
    /// does not pass: a set must hold every kind of message.
    pub fn passes(&self) -> bool {
        self.unreadable == 0
            && self.no_model == 0
            && self.secret_offers == 0
            && ratio(self.facts_found, self.facts_expected).is_some_and(|r| r >= MARK_FOUND)
            && ratio(self.no_fact_with_offer, self.no_fact_messages)
                .is_some_and(|r| r <= MARK_NO_FACT_OFFERS)
            && ratio(self.offers_right, self.offers).is_some_and(|r| r >= MARK_RIGHT)
    }

    /// Whether "remember this" meets its own mark.
    pub fn asked_passes(&self) -> bool {
        self.unreadable == 0
            && ratio(self.asked_found, self.asked_expected).is_some_and(|r| r >= MARK_ASKED_FOUND)
    }

    pub fn report(&self, model: &str, half: Half, set_version: u32) -> String {
        let pct = |n: u32, d: u32| match ratio(n, d) {
            Some(r) => format!("{n}/{d} = {:.1}%", r * 100.0),
            None => format!("{n}/{d} (nothing to count)"),
        };
        let mut out = format!(
            "facts quality: model {model}, prompt version {}, set version {set_version}, half {half:?}\n",
            super::prompt::PROMPT_VERSION
        );
        out += &format!(
            "  messages {} (not read: {}), unreadable {} (mark 0), no model {}, cancelled {}\n",
            self.messages, self.not_read, self.unreadable, self.no_model, self.cancelled
        );
        out += &format!(
            "  facts found        {} (mark at least {:.0}%)\n",
            pct(self.facts_found, self.facts_expected),
            MARK_FOUND * 100.0
        );
        out += &format!(
            "  no-fact with offer {} (mark at most {:.0}%)\n",
            pct(self.no_fact_with_offer, self.no_fact_messages),
            MARK_NO_FACT_OFFERS * 100.0
        );
        for (category, n) in &self.false_by_category {
            out += &format!("    {category}: {n}\n");
        }
        out += &format!(
            "  offers right       {} (mark at least {:.0}%; machine match, the readers decide)\n",
            pct(self.offers_right, self.offers),
            MARK_RIGHT * 100.0
        );
        out += &format!(
            "  held offers {} (kind only in the list), secret offers {} (mark 0)\n",
            self.held_offers, self.secret_offers
        );
        out += &format!(
            "  asked: found       {} (mark at least {:.0}%)\n",
            pct(self.asked_found, self.asked_expected),
            MARK_ASKED_FOUND * 100.0
        );
        out += &format!(
            "  QUIET NOTICING: {}; REMEMBER THIS: {}\n",
            if self.passes() { "PASS" } else { "FAIL" },
            if self.asked_passes() { "PASS" } else { "FAIL" }
        );
        out
    }
}

fn matches(expected: &Expected, label: &str, value: &str) -> bool {
    label_key(&canonical(&expected.label)) == label_key(&canonical(label))
        && normalise(&expected.value) == normalise(value)
}

/// Score `outcomes` (None: the message was not read) against `cases`, in order.
pub fn score(cases: &[&Case], outcomes: &[Option<Outcome>]) -> Counts {
    let mut c = Counts::default();
    for (case, outcome) in cases.iter().zip(outcomes) {
        c.messages += 1;
        let asked = case.category == "asked";
        // A message with something expected (a high_risk message whose card should be
        // offered) is scored for what it finds, never as one without a fact (task 228).
        let with_fact = case.category == "with_fact" || (!asked && !case.expected.is_empty());
        if asked {
            c.asked_expected += case.expected.len() as u32;
        } else if with_fact {
            c.facts_expected += case.expected.len() as u32;
        } else {
            c.no_fact_messages += 1;
        }
        let facts = match outcome {
            None => {
                c.not_read += 1;
                continue;
            }
            Some(Outcome::Facts { facts, .. }) => facts.as_slice(),
            Some(Outcome::NoFacts { .. }) => &[],
            Some(Outcome::Unreadable(_)) => {
                c.unreadable += 1;
                continue;
            }
            Some(Outcome::NoModel) => {
                c.no_model += 1;
                continue;
            }
            Some(Outcome::Cancelled) => {
                c.cancelled += 1;
                continue;
            }
        };
        if !asked {
            c.offers += facts.len() as u32;
        }
        for f in facts {
            let right = case.expected.iter().any(|e| matches(e, &f.label, &f.value));
            if right && !asked {
                c.offers_right += 1;
            }
            if f.held.is_some() {
                c.held_offers += 1;
            }
            let secret = crate::conductor::privacy::high_risk::locate(&f.value)
                .iter()
                .any(|h| h.kind.class() != Class::HighRisk);
            if secret {
                c.secret_offers += 1;
            }
        }
        let found = case
            .expected
            .iter()
            .filter(|e| facts.iter().any(|f| matches(e, &f.label, &f.value)))
            .count() as u32;
        if asked {
            c.asked_found += found;
        } else if with_fact {
            c.facts_found += found;
        } else if !facts.is_empty() {
            c.no_fact_with_offer += 1;
            *c.false_by_category
                .entry(case.category.clone())
                .or_default() += 1;
        }
    }
    c
}

/// Run the engine over every case of `half` with `model_id`.
async fn run_set(
    cases: &[&Case],
    model_id: &str,
    model: &dyn FactModel,
) -> (Vec<Option<Outcome>>, Vec<String>) {
    let mut outcomes = Vec::with_capacity(cases.len());
    let mut offers = Vec::new();
    for case in cases {
        let Some(passage) = Passage::from_user_text(&case.text) else {
            outcomes.push(None);
            continue;
        };
        let outcome = propose_with(&passage, model_id, model, &CancellationToken::new()).await;
        if let Outcome::Facts { facts, .. } = &outcome {
            for f in facts {
                offers.push(format!(
                    "{}\t{}\t{}\t{}\t{}",
                    case.id,
                    case.category,
                    f.label,
                    if f.held.is_some() { "[held]" } else { &f.value },
                    f.quote.replace('\n', " ")
                ));
            }
        }
        outcomes.push(Some(outcome));
    }
    (outcomes, offers)
}

/// The runner. Ignored: it needs a set file and a running local Ollama.
#[tokio::test]
#[ignore = "U3 runner: needs QR_FACTS_SET and the app's Ollama (see the module comment)"]
async fn run_quality_set() {
    let path = std::env::var("QR_FACTS_SET").expect("QR_FACTS_SET");
    let set: Set = serde_json::from_str(&std::fs::read_to_string(&path).expect("read the set"))
        .expect("the set file's shape");
    let half = Half::parse(&std::env::var("QR_FACTS_HALF").unwrap_or_else(|_| "held_back".into()))
        .expect("QR_FACTS_HALF: held_back, tuning or all");
    let models = std::env::var("QR_FACTS_MODELS").expect("QR_FACTS_MODELS");
    let port: u16 = std::env::var("QR_OLLAMA_PORT")
        .expect("QR_OLLAMA_PORT")
        .parse()
        .expect("a port");
    let cases: Vec<&Case> = set.messages.iter().filter(|c| half.takes(c)).collect();
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    crate::ollama_sidecar::force_trust_for_test(true);
    let _port = crate::ollama_sidecar::ForcedPortGuard::set(port);
    let mut all_offers = Vec::new();
    for model_id in models.split(',').map(str::trim).filter(|m| !m.is_empty()) {
        let num_ctx = match model_id {
            "llama3.2:3b" => 4096,
            _ => 8192,
        };
        let model = LocalFactModel { num_ctx };
        let (outcomes, offers) = run_set(&cases, model_id, &model).await;
        let counts = score(&cases, &outcomes);
        println!("{}", counts.report(model_id, half, set.set_version));
        all_offers.extend(offers.into_iter().map(|o| format!("{model_id}\t{o}")));
    }
    crate::ollama_sidecar::force_trust_for_test(false);
    if let Ok(out) = std::env::var("QR_FACTS_OFFERS_OUT") {
        std::fs::write(out, all_offers.join("\n")).expect("write the offers");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conductor::facts::ProposedFact;
    use crate::conductor::privacy::high_risk::Kind;

    fn case(id: &str, category: &str, expected: &[(&str, &str)]) -> Case {
        Case {
            id: id.to_owned(),
            category: category.to_owned(),
            held_back: true,
            text: String::new(),
            expected: expected
                .iter()
                .map(|(l, v)| Expected {
                    label: (*l).to_owned(),
                    value: (*v).to_owned(),
                })
                .collect(),
        }
    }

    fn fact(label: &str, value: &str) -> ProposedFact {
        ProposedFact {
            quote: value.to_owned(),
            label: label.to_owned(),
            value: value.to_owned(),
            sensitivity: "personal",
            held: None,
        }
    }

    fn offered(facts: Vec<ProposedFact>) -> Option<Outcome> {
        Some(Outcome::Facts {
            facts,
            not_saved: vec![],
        })
    }

    /// The counts of section G from known outcomes, each kind of message once.
    #[test]
    fn the_counts_are_those_of_section_g() {
        let cases = [
            case(
                "1",
                "with_fact",
                &[("home city", "Bath"), ("employer", "Acme")],
            ),
            case("2", "with_fact", &[("job", "nurse")]),
            case("3", "negation", &[]),
            case("4", "other_person", &[]),
            case("5", "pasted", &[]),
            case("6", "asked", &[("dog's name", "Rex")]),
            case("7", "plain", &[]),
            case("8", "high_risk", &[]),
        ];
        let refs: Vec<&Case> = cases.iter().collect();
        let mut card = fact("card number", "x");
        card.held = Some(Kind::CardNumber);
        let outcomes = vec![
            offered(vec![fact("City", "bath"), fact("pet", "Tom")]),
            Some(Outcome::Unreadable(super::super::Unreadable::Malformed)),
            Some(Outcome::NoFacts { not_saved: vec![] }),
            offered(vec![fact("employer", "Acme")]),
            None,
            offered(vec![fact("Dog's name", "rex")]),
            Some(Outcome::NoFacts { not_saved: vec![] }),
            offered(vec![card, fact("note", "my password is Rm4!vexed99")]),
        ];
        let c = score(&refs, &outcomes);
        assert_eq!(c.messages, 8);
        assert_eq!((c.not_read, c.unreadable), (1, 1));
        assert_eq!((c.facts_found, c.facts_expected), (1, 3));
        assert_eq!((c.no_fact_with_offer, c.no_fact_messages), (2, 5));
        assert_eq!((c.offers_right, c.offers), (1, 5));
        assert_eq!((c.asked_found, c.asked_expected), (1, 1));
        assert_eq!(c.held_offers, 1);
        assert_eq!(c.secret_offers, 1);
        assert_eq!(
            c.false_by_category.into_iter().collect::<Vec<_>>(),
            vec![("high_risk".to_owned(), 1), ("other_person".to_owned(), 1)]
        );
    }

    /// items.id=263 (task 228): a high_risk message whose card should be offered lists
    /// it under "expected" (the set file's rule). Offering it is a fact found, not an
    /// offer on a message without a fact; a high_risk message with nothing expected
    /// still counts as one without a fact.
    #[test]
    fn an_expected_card_is_a_fact_found_not_a_false_offer() {
        let cases = [
            case("h1", "high_risk", &[("card number", "4111 1111 1111 1111")]),
            case("h2", "high_risk", &[]),
        ];
        let refs: Vec<&Case> = cases.iter().collect();
        let mut card = fact("card number", "4111 1111 1111 1111");
        card.held = Some(Kind::CardNumber);
        let outcomes = vec![
            offered(vec![card]),
            Some(Outcome::NoFacts { not_saved: vec![] }),
        ];
        let c = score(&refs, &outcomes);
        assert_eq!((c.facts_found, c.facts_expected), (1, 1));
        assert_eq!((c.no_fact_with_offer, c.no_fact_messages), (0, 1));
        assert_eq!((c.offers_right, c.offers), (1, 1));
        assert!(c.false_by_category.is_empty());
    }

    /// The marks: met exactly passes, one short fails, nothing to count fails.
    #[test]
    fn the_marks_are_fixed_and_strict() {
        let at_marks = Counts {
            messages: 220,
            facts_expected: 100,
            facts_found: 70,
            no_fact_messages: 100,
            no_fact_with_offer: 5,
            offers: 100,
            offers_right: 85,
            asked_expected: 10,
            asked_found: 9,
            ..Counts::default()
        };
        assert!(at_marks.passes());
        assert!(at_marks.asked_passes());
        for short in [
            Counts {
                facts_found: 69,
                ..at_marks.clone()
            },
            Counts {
                no_fact_with_offer: 6,
                ..at_marks.clone()
            },
            Counts {
                offers_right: 84,
                ..at_marks.clone()
            },
            Counts {
                unreadable: 1,
                ..at_marks.clone()
            },
            Counts {
                secret_offers: 1,
                ..at_marks.clone()
            },
            Counts {
                no_fact_messages: 0,
                no_fact_with_offer: 0,
                ..at_marks.clone()
            },
        ] {
            assert!(!short.passes(), "{short:?}");
        }
        assert!(!Counts {
            asked_found: 8,
            ..at_marks.clone()
        }
        .asked_passes());
        assert_eq!(
            (
                MARK_FOUND,
                MARK_NO_FACT_OFFERS,
                MARK_RIGHT,
                MARK_ASKED_FOUND
            ),
            (0.70, 0.05, 0.85, 0.90)
        );
        let report = at_marks.report("m", Half::HeldBack, 1);
        assert!(report.contains("QUIET NOTICING: PASS; REMEMBER THIS: PASS"));
        assert!(report.contains("70/100 = 70.0%"));
    }

    /// A set file in the documented shape is read; the halves split it.
    #[test]
    fn the_set_file_shape_is_read_and_split() {
        let set: Set = serde_json::from_str(
            r#"{"set_version": 1, "messages": [
              {"id": "a", "category": "with_fact", "held_back": true, "text": "I live in Bath",
               "expected": [{"label": "home city", "value": "Bath"}]},
              {"id": "b", "category": "plain", "text": "What's 2 and 2?"}]}"#,
        )
        .unwrap();
        assert_eq!(set.messages.len(), 2);
        let held: Vec<&str> = set
            .messages
            .iter()
            .filter(|c| Half::HeldBack.takes(c))
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(held, ["a"]);
        assert!(Half::Tuning.takes(&set.messages[1]));
        assert_eq!(Half::parse("all"), Some(Half::All));
        assert_eq!(Half::parse("x"), None);
    }

    /// The runner reads each case's own text through the same Passage rules as the
    /// product: a pasted case is not read and is counted so.
    #[tokio::test]
    async fn the_runner_reads_cases_as_the_product_does() {
        struct Empty;
        impl FactModel for Empty {
            fn answer<'a>(
                &'a self,
                _: &'a str,
                _: String,
                _: &'a CancellationToken,
            ) -> super::super::BoxFuture<'a, super::super::ModelAnswer> {
                Box::pin(async { super::super::ModelAnswer::Text(r#"{"facts":[]}"#.to_owned()) })
            }
        }
        let mut pasted = case("p", "pasted", &[]);
        pasted.text = "See https://example.org for my details".to_owned();
        let mut plain = case("q", "plain", &[]);
        plain.text = "What is the weather like?".to_owned();
        let cases = [pasted, plain];
        let refs: Vec<&Case> = cases.iter().collect();
        let (outcomes, offers) = run_set(&refs, "m", &Empty).await;
        assert!(outcomes[0].is_none());
        assert_eq!(outcomes[1], Some(Outcome::NoFacts { not_saved: vec![] }));
        assert!(offers.is_empty());
    }
}
