// Tests of spend::model_updates (items.id=1085 U6). Pure: hand-built rows.

use std::collections::BTreeMap;

use super::*;
use crate::persistence::provider_store::{ModelStatus, Provider};
use crate::spend::fixtures::{model, provider};

const PAID: &str = r#"{"input_per_mtok":0.5,"output_per_mtok":1.5}"#;
const DEARER: &str = r#"{"input_per_mtok":0.5,"output_per_mtok":3.0}"#;
const CHEAPER: &str = r#"{"input_per_mtok":0.25,"output_per_mtok":1.5}"#;

struct Cat {
    provider: Provider,
    models: Vec<ProviderModel>,
    prices: Vec<(String, Option<String>)>,
    replaces: BTreeMap<String, String>,
}

impl Cat {
    fn new() -> Self {
        let mut c = Cat {
            provider: provider(),
            models: Vec::new(),
            prices: Vec::new(),
            replaces: BTreeMap::new(),
        };
        c.add("old", PAID, None);
        c
    }

    fn add(&mut self, id: &str, price: &str, replaces: Option<&str>) -> &mut ProviderModel {
        self.models.push(model(id));
        self.prices.push((id.to_owned(), Some(price.to_owned())));
        if let Some(r) = replaces {
            self.replaces.insert(id.to_owned(), r.to_owned());
        }
        self.models.last_mut().unwrap()
    }

    fn row(&mut self, id: &str) -> &mut ProviderModel {
        self.models.iter_mut().find(|m| m.model_id == id).unwrap()
    }

    fn rows(&self) -> CatalogRows<'_> {
        CatalogRows {
            provider: &self.provider,
            models: &self.models,
            pricing_texts: &self.prices,
        }
    }

    fn terms(&self, id: &str) -> ModelTerms {
        let m = self.models.iter().find(|m| m.model_id == id).unwrap();
        self.rows().model_terms(m)
    }

    fn updates(
        &self,
        baselines: &BTreeMap<String, ModelTerms>,
        choices: &BTreeMap<String, StoredChoice>,
    ) -> Vec<ModelUpdate> {
        updates_for(&ProviderInputs {
            rows: self.rows(),
            replaces: &self.replaces,
            used: &["old".to_owned()],
            baselines,
            choices,
        })
    }
}

fn none<T>() -> BTreeMap<String, T> {
    BTreeMap::new()
}

#[test]
fn nothing_changed_gives_no_summary() {
    let c = Cat::new();
    let base = BTreeMap::from([("old".to_owned(), c.terms("old"))]);
    assert!(c.updates(&base, &none()).is_empty());
}

#[test]
fn a_newer_version_gives_one_summary_worst_first_and_blocks_nothing() {
    let mut c = Cat::new();
    let new = c.add("new", DEARER, Some("old"));
    new.retains_data_override = Some(true);
    new.retention_days_override = Some(90);
    new.context_window_tokens = 4096;
    let base = BTreeMap::from([("old".to_owned(), c.terms("old"))]);
    let got = c.updates(&base, &none());
    assert_eq!(got.len(), 1, "{got:?}");
    let u = &got[0];
    assert_eq!(u.kind, UpdateKind::NewVersion);
    assert_eq!((u.from_model.as_str(), u.to_model.as_str()), ("old", "new"));
    assert!(!u.blocked, "a new version alone blocks nothing");
    assert!(u.price_higher);
    // Whether privacy is worse depends on the fixture provider's own retention;
    // the line order is what is pinned: every worse line comes before every
    // other one.
    let first_better = u
        .changes
        .iter()
        .position(|c| !c.worse)
        .unwrap_or(u.changes.len());
    assert!(u.changes[..first_better].iter().all(|c| c.worse));
    assert!(u.changes[first_better..].iter().all(|c| !c.worse));
    assert!(u
        .changes
        .iter()
        .any(|ch| ch.kind == ChangeKind::PriceOutput && ch.worse));
    assert!(u
        .changes
        .iter()
        .any(|ch| ch.kind == ChangeKind::ContextWindow && ch.worse));
}

#[test]
fn a_chain_gives_one_summary_to_the_newest_live_version() {
    let mut c = Cat::new();
    c.add("mid", PAID, Some("old")).status = ModelStatus::Retired;
    c.add("newest", CHEAPER, Some("mid"));
    // Jason's D3 (b): a retired mid step is not offered, but the walk goes
    // through it to the newest live version.
    let got = c.updates(&none(), &none());
    assert_eq!(got.len(), 1, "the walk goes through a retired mid step");
    assert_eq!(got[0].to_model, "newest");
    c.row("mid").status = ModelStatus::Active;
    let got = c.updates(&none(), &none());
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].to_model, "newest");
    assert!(!got[0].price_higher);
    assert!(got[0]
        .changes
        .iter()
        .any(|ch| ch.kind == ChangeKind::PriceInput && !ch.worse));
}

#[test]
fn a_keep_is_not_asked_again_for_that_version_but_a_later_one_asks_once() {
    let mut c = Cat::new();
    c.add("new", PAID, Some("old"));
    let kept = BTreeMap::from([(
        "old".to_owned(),
        StoredChoice {
            answer: "keep".to_owned(),
            to_model: "new".to_owned(),
        },
    )]);
    assert!(c.updates(&none(), &kept).is_empty());
    c.add("newer", PAID, Some("new"));
    let got = c.updates(&none(), &kept);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].to_model, "newer");
}

#[test]
fn an_ended_old_model_blocks_until_answered_and_shows_its_end_date() {
    let mut c = Cat::new();
    c.row("old").retires_at = Some("2027-03-01".to_owned());
    c.add("new", PAID, Some("old"));
    let got = c.updates(&none(), &none());
    assert_eq!(got[0].from_retires_at.as_deref(), Some("2027-03-01"));
    assert!(!got[0].blocked, "an announced end alone blocks nothing");
    c.row("old").status = ModelStatus::Retired;
    let got = c.updates(&none(), &none());
    assert!(got[0].blocked);
}

#[test]
fn the_old_side_is_the_baseline_not_the_previous_catalog() {
    // The user agreed at 0.5 / 1.5; the old model itself crept to 3.0, then the
    // new one also costs 3.0. Against the agreement it is a rise.
    let mut c = Cat::new();
    let agreed = c.terms("old");
    c.prices[0].1 = Some(DEARER.to_owned());
    c.add("new", DEARER, Some("old"));
    let base = BTreeMap::from([("old".to_owned(), agreed)]);
    let got = c.updates(&base, &none());
    let version = got
        .iter()
        .find(|u| u.kind == UpdateKind::NewVersion)
        .unwrap();
    assert!(version.price_higher);
    // And the creep on the model in use is its own summary, blocked.
    let own = got
        .iter()
        .find(|u| u.kind == UpdateKind::OwnChange)
        .unwrap();
    assert!(own.blocked && own.price_higher && own.to_model == "old");
}

#[test]
fn an_own_change_is_only_worse_privacy_or_a_higher_price() {
    let mut c = Cat::new();
    let base = BTreeMap::from([("old".to_owned(), c.terms("old"))]);
    // Cheaper: told nowhere as a summary (nothing to answer).
    c.prices[0].1 = Some(CHEAPER.to_owned());
    assert!(c.updates(&base, &none()).is_empty());
    // Training on the data: worse privacy.
    c.prices[0].1 = Some(PAID.to_owned());
    c.row("old").trains_on_data_override = Some(true);
    let got = c.updates(&base, &none());
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].kind, UpdateKind::OwnChange);
    assert!(got[0].privacy_worse);
    assert_eq!(got[0].changes[0].kind, ChangeKind::Training);
    assert!(got[0].changes[0].worse);
}

#[test]
fn compare_marks_each_direction() {
    let c = Cat::new();
    let base = c.terms("old");
    let mut worse = base.clone();
    worse.trains = true;
    worse.retains = true;
    worse.retention_days = None;
    let lines = compare(&base, &worse, None);
    assert!(lines.iter().all(|l| l.worse), "{lines:?}");
    let back = compare(&worse, &base, None);
    assert!(back.iter().all(|l| !l.worse), "{back:?}");
    // Unstated retention is the longest.
    let mut kept_30 = base.clone();
    kept_30.retains = true;
    kept_30.retention_days = Some(30);
    let mut kept_unstated = kept_30.clone();
    kept_unstated.retention_days = None;
    let l = compare(&kept_30, &kept_unstated, None);
    assert!(l
        .iter()
        .any(|x| x.kind == ChangeKind::RetentionDays && x.worse && x.new == "unstated"));
    // Different request options are never better.
    let mut opts = base.clone();
    opts.options = serde_json::json!({"store": true});
    assert!(compare(&base, &opts, None)[0].worse);
    assert!(compare(&opts, &base, None)[0].worse);
}

#[test]
fn a_loop_in_replaces_ends_the_walk() {
    let mut c = Cat::new();
    c.add("b", PAID, Some("old"));
    c.replaces.insert("old".to_owned(), "b".to_owned());
    // old <- b and b <- old: the walk stops instead of spinning.
    let next = successor(&c.models, &c.replaces, "old");
    assert!(next.is_some());
}

/// Task 229: a keep is for the old model while the vendor offers it. Once the
/// vendor ends it, the runs that need it stop, so the newer version is offered
/// again (update only), whatever was kept.
#[test]
fn a_keep_of_an_ended_model_is_asked_again() {
    let mut c = Cat::new();
    c.add("new", PAID, Some("old"));
    let kept = BTreeMap::from([(
        "old".to_owned(),
        StoredChoice {
            answer: "keep".to_owned(),
            to_model: "new".to_owned(),
        },
    )]);
    assert!(c.updates(&none(), &kept).is_empty());
    c.row("old").status = ModelStatus::Retired;
    let got = c.updates(&none(), &kept);
    assert_eq!(got.len(), 1, "a stopped model needs a summary to answer");
    assert_eq!(got[0].to_model, "new");
    assert!(got[0].blocked);
}

/// Jason's D3 (b): a chain whose successors are all retired offers nothing; a
/// retired model is never the version to move to.
#[test]
fn a_chain_of_retired_successors_offers_nothing() {
    let mut c = Cat::new();
    c.add("mid", PAID, Some("old")).status = ModelStatus::Retired;
    c.add("newest", CHEAPER, Some("mid")).status = ModelStatus::Retired;
    assert!(c.updates(&none(), &none()).is_empty());
}
