// src-tauri/src/spend/consent_terms_tests.rs
//
// items.id=731: one test per line of consent_covers, and the column list.

use serde_json::json;

use super::*;
use crate::spend::fixtures::{model, provider};

const PAID: &str = r#"{"input_per_mtok":0.5,"output_per_mtok":1.5}"#;
const FREE: &str = r#"{"input_per_mtok":0,"output_per_mtok":0}"#;

/// A provider and its catalog rows, each with a price.
#[derive(Clone)]
struct Cat {
    provider: Provider,
    models: Vec<ProviderModel>,
    prices: Vec<(String, Option<String>)>,
}

impl Cat {
    fn new() -> Self {
        let mut cat = Cat {
            provider: provider(),
            models: Vec::new(),
            prices: Vec::new(),
        };
        cat.add("fixture-model-a", Some(PAID));
        cat
    }

    fn add(&mut self, id: &str, price: Option<&str>) -> &mut Self {
        self.models.push(model(id));
        self.prices.push((id.to_owned(), price.map(str::to_owned)));
        self
    }

    fn price(&mut self, id: &str, price: Option<&str>) {
        for (m, p) in &mut self.prices {
            if m == id {
                *p = price.map(str::to_owned);
            }
        }
    }

    fn rows(&self) -> CatalogRows<'_> {
        CatalogRows {
            provider: &self.provider,
            models: &self.models,
            pricing_texts: &self.prices,
        }
    }

    /// The document of the model `id`, taken from the list or, for one with no
    /// row, built as the live list builds it.
    fn doc(&self, id: &str) -> ConsentDocument {
        let row = self.models.iter().find(|m| m.model_id == id).cloned();
        self.rows().document(&row.unwrap_or_else(|| model(id)))
    }
}

fn agreement(doc: &ConsentDocument) -> Agreement {
    Agreement {
        attributes_hash: doc.hash(),
        document: Some(doc.text()),
    }
}

/// Consent to model a as `cat` shows it, then judge model a as `now` shows it,
/// with no baseline of its own.
fn after(cat: &Cat, change: impl FnOnce(&mut Cat)) -> Verdict {
    let agreed = agreement(&cat.doc("fixture-model-a"));
    let mut now = cat.clone();
    change(&mut now);
    consent_covers(&[agreed], None, &now.doc("fixture-model-a"))
}

fn asks(reason: AskReason) -> Verdict {
    Verdict::Ask(reason)
}

#[test]
fn nothing_changed_is_covered_and_no_row_is_none() {
    let cat = Cat::new();
    assert_eq!(after(&cat, |_| {}), Verdict::Covered);
    assert_eq!(
        consent_covers(&[], None, &cat.doc("fixture-model-a")),
        Verdict::None
    );
}

#[test]
fn a_row_with_no_document_a_changed_one_or_an_older_version_asks_once() {
    let cat = Cat::new();
    let doc = cat.doc("fixture-model-a");
    let no_document = Agreement {
        attributes_hash: doc.hash(),
        document: None,
    };
    let tampered = Agreement {
        attributes_hash: doc.hash(),
        document: Some(doc.text().replace("false", "true")),
    };
    let older = ConsentDocument {
        version: "qr-provider-attrs-v2".to_owned(),
        ..doc.clone()
    };
    let junk = Agreement {
        attributes_hash: hash_text("junk"),
        document: Some("junk".to_owned()),
    };
    for bad in [no_document, tampered, agreement(&older), junk] {
        assert_eq!(
            consent_covers(std::slice::from_ref(&bad), None, &doc),
            asks(AskReason::NoDocument)
        );
        // An older good row does not stand in for the latest one.
        assert_eq!(
            consent_covers(&[bad, agreement(&doc)], None, &doc),
            asks(AskReason::NoDocument)
        );
    }
}

#[test]
fn each_provider_term_asks_when_worse_and_not_when_better() {
    let mut cat = Cat::new();
    cat.provider.retains_data = true;
    cat.provider.retention_days = Some(30);
    cat.provider.trains_on_data_by_default = true;
    cat.provider.is_anonymous = false;
    cat.provider.login_required = true;
    cat.provider.risk_rating = 3;
    cat.provider.verification_status = VerificationStatus::Stale;
    cat.provider.privacy_commitment_basis = Some(PrivacyCommitmentBasis::PolicyOnly);
    cat.provider.qr_internal_eligible = true;

    type Change = fn(&mut Provider);
    let worse: [(&str, Change); 7] = [
        ("retention longer", |p| p.retention_days = Some(31)),
        ("retention unstated", |p| p.retention_days = None),
        ("risk up", |p| p.risk_rating = 4),
        ("unverified", |p| {
            p.verification_status = VerificationStatus::Unverified
        }),
        ("no commitment", |p| p.privacy_commitment_basis = None),
        ("jurisdiction", |p| {
            p.jurisdiction = Some("Elsewhere".into())
        }),
        ("disclosure", |p| {
            p.documentation_gate["disclosures"] = json!(["Another."])
        }),
    ];
    let better: [(&str, Change); 9] = [
        ("not for internal use", |p| p.qr_internal_eligible = false),
        ("no training", |p| p.trains_on_data_by_default = false),
        ("no retention", |p| {
            p.retains_data = false;
            p.retention_days = None
        }),
        ("shorter retention", |p| p.retention_days = Some(7)),
        ("anonymous", |p| p.is_anonymous = true),
        ("no sign-in", |p| p.login_required = false),
        ("risk down", |p| p.risk_rating = 2),
        ("verified", |p| {
            p.verification_status = VerificationStatus::Verified
        }),
        ("contract", |p| {
            p.privacy_commitment_basis = Some(PrivacyCommitmentBasis::Contractual)
        }),
    ];
    for (name, change) in worse {
        assert_eq!(
            after(&cat, |c| change(&mut c.provider)),
            asks(AskReason::ProviderTerms),
            "{name}"
        );
    }
    for (name, change) in better {
        assert_eq!(
            after(&cat, |c| change(&mut c.provider)),
            Verdict::Covered,
            "{name}"
        );
    }

    // The other direction of each two-valued term.
    let good = Cat::new();
    let worse: [(&str, Change); 5] = [
        ("trains", |p| p.trains_on_data_by_default = true),
        ("retains", |p| p.retains_data = true),
        ("not anonymous", |p| p.is_anonymous = false),
        ("sign-in", |p| p.login_required = true),
        ("internal use", |p| p.qr_internal_eligible = true),
    ];
    for (name, change) in worse {
        assert_eq!(
            after(&good, |c| change(&mut c.provider)),
            asks(AskReason::ProviderTerms),
            "{name}"
        );
    }
}

#[test]
fn where_and_how_a_request_goes_asks_on_any_change() {
    let mut cat = Cat::new();
    cat.provider.base_url_template = Some("https://api.fixture.invalid/v1".to_owned());
    cat.provider.credential_acquisition = Some(json!({
        "method": "paste",
        "keys_page_url": "https://fixture.invalid/keys",
    }));
    type Change = fn(&mut Provider);
    let changes: [(&str, Change); 14] = [
        ("host", |p| {
            p.base_url_template = Some("https://elsewhere.invalid/v1".into())
        }),
        ("headers", |p| p.extra_headers = Some(json!({"X-F": "1"}))),
        ("options", |p| {
            p.required_request_options = Some(json!({"provider": {}}))
        }),
        ("dialect", |p| p.api_dialect = Some("other".into())),
        ("auth scheme", |p| p.auth_scheme = Some("x_api_key".into())),
        ("models path", |p| p.models_path = Some("/elsewhere".into())),
        ("variables", |p| {
            p.user_variables = Some(json!([{"name": "a"}]))
        }),
        ("sign-in method", |p| {
            p.credential_acquisition = Some(json!({
                "method": "oauth_pkce",
                "exchange_url": "https://elsewhere.invalid/token",
            }))
        }),
        ("local", |p| p.is_local = true),
        ("type", |p| p.provider_type = "other".into()),
        ("mode", |p| p.mode = ProviderMode::EmbeddedWeb),
        ("guardian level", |p| {
            p.privacy_guardian_default_level = Some(PrivacyGuardianDefaultLevel::Low)
        }),
        ("model notes", |p| {
            p.documentation_gate["model_overrides"] = json!([])
        }),
        ("gate jurisdiction", |p| {
            p.documentation_gate["jurisdiction"] = json!("Elsewhere")
        }),
    ];
    for (name, change) in changes {
        assert_eq!(
            after(&cat, |c| change(&mut c.provider)),
            asks(AskReason::ProviderTerms),
            "{name}"
        );
    }
    // The page where the user gets a key decides nothing about a call.
    assert_eq!(
        after(&cat, |c| c.provider.credential_acquisition = Some(json!({
            "method": "paste",
            "keys_page_url": "https://fixture.invalid/new-keys",
            "key_pattern": "x",
        }))),
        Verdict::Covered
    );
}

#[test]
fn told_and_ignored_columns_never_ask() {
    let cat = Cat::new();
    assert_eq!(
        after(&cat, |c| {
            let p = &mut c.provider;
            p.display_name = "Another".into();
            p.user_privacy_summary = Some("x".into());
            p.launch_url = Some("https://elsewhere.invalid".into());
            p.last_reviewed_at = Some("t2".into());
            p.installed = true;
            p.qr_recommended = true;
            p.spend_limit_url = Some("https://elsewhere.invalid".into());
            let m = &mut c.models[0];
            m.context_window_tokens = 1;
            m.request_options = Some(json!({"max_completion_tokens": 9999}));
            m.requires_paid = true;
            m.is_default = false;
            m.retires_at = Some("2030-01-01".into());
        }),
        Verdict::Covered
    );
}

#[test]
fn a_privacy_term_of_the_model_asks_when_worse_and_not_when_better() {
    let mut cat = Cat::new();
    cat.models[0].retains_data_override = Some(true);
    cat.models[0].retention_days_override = Some(30);
    cat.models[0].trains_on_data_override = Some(true);
    type Change = fn(&mut ProviderModel);
    let better: [Change; 3] = [
        |m| m.retention_days_override = Some(7),
        |m| m.trains_on_data_override = Some(false),
        |m| {
            m.retains_data_override = Some(false);
            m.retention_days_override = None
        },
    ];
    for change in better {
        assert_eq!(after(&cat, |c| change(&mut c.models[0])), Verdict::Covered);
    }
    let worse: [Change; 3] = [
        |m| m.retention_days_override = Some(31),
        |m| m.retention_days_override = None,
        |m| m.request_options = Some(json!({"max_tokens": 1024, "provider": {"x": 1}})),
    ];
    for change in worse {
        assert_eq!(
            after(&cat, |c| change(&mut c.models[0])),
            asks(AskReason::ModelPrivacy)
        );
    }
    let good = Cat::new();
    assert_eq!(
        after(&good, |c| c.models[0].trains_on_data_override = Some(true)),
        asks(AskReason::ModelPrivacy)
    );
    assert_eq!(
        after(&good, |c| c.models[0].retains_data_override = Some(true)),
        asks(AskReason::ModelPrivacy)
    );
}

#[test]
fn any_higher_rate_asks_and_an_equal_or_lower_price_does_not() {
    let mut cat = Cat::new();
    let tiered = r#"{"input_per_mtok":1,"output_per_mtok":4,
        "tiers":[{"prompt_tokens_over":200000,"input_per_mtok":2,"output_per_mtok":8}]}"#;
    cat.price("fixture-model-a", Some(tiered));
    let priced = |text: &str| {
        let text = text.to_owned();
        after(&cat, move |c| c.price("fixture-model-a", Some(&text)))
    };
    let higher = [
        (
            "input",
            tiered.replace(r#"put_per_mtok":1,"#, r#"put_per_mtok":1.000001,"#),
        ),
        ("output", tiered.replace(":4,", ":4.000001,")),
        (
            "tier input",
            tiered.replace(r#":2,"output"#, r#":2.000001,"output"#),
        ),
        ("tier output", tiered.replace(":8}", ":8.000001}")),
        // The dear rate starts sooner: some prompt sizes cost more.
        ("earlier tier", tiered.replace("200000", "100000")),
        ("unreadable", "{}".to_owned()),
    ];
    for (name, text) in higher {
        assert_ne!(text, tiered, "{name} changed nothing");
        assert_eq!(priced(&text), asks(AskReason::PriceHigher), "{name}");
    }
    for text in [
        tiered.to_owned(),
        tiered.replace(":4,", ":3,"),
        tiered.replace("200000", "300000"),
        r#"{"input_per_mtok":1,"output_per_mtok":4}"#.to_owned(),
        FREE.to_owned(),
    ] {
        assert_eq!(priced(&text), Verdict::Covered, "{text}");
    }
    assert_eq!(
        after(&cat, |c| c.price("fixture-model-a", None)),
        asks(AskReason::PriceHigher)
    );
    // A price that was never known cannot rise.
    let mut unpriced = Cat::new();
    unpriced.price("fixture-model-a", None);
    assert_eq!(
        after(&unpriced, |c| c.price("fixture-model-a", Some(PAID))),
        Verdict::Covered
    );
}

#[test]
fn a_price_that_drops_and_comes_back_is_covered_and_one_above_it_is_not() {
    let cat = Cat::new();
    let agreed = agreement(&cat.doc("fixture-model-a"));
    let baseline = cat.doc("fixture-model-a").model;
    let at = |text: &str| {
        let mut now = cat.clone();
        now.price("fixture-model-a", Some(text));
        consent_covers(
            std::slice::from_ref(&agreed),
            Some(&baseline),
            &now.doc("fixture-model-a"),
        )
    };
    assert_eq!(at(FREE), Verdict::Covered);
    assert_eq!(at(PAID), Verdict::Covered);
    assert_eq!(
        at(r#"{"input_per_mtok":0.6,"output_per_mtok":1.5}"#),
        asks(AskReason::PriceHigher)
    );
}

#[test]
fn the_baseline_and_not_the_consented_document_is_what_a_model_is_held_to() {
    // Agreed at one price, later agreed or first used while cheaper.
    let cat = Cat::new();
    let agreed = agreement(&cat.doc("fixture-model-a"));
    let mut cheap = cat.clone();
    cheap.price("fixture-model-a", Some(FREE));
    let baseline = cheap.doc("fixture-model-a").model;
    assert_eq!(
        consent_covers(&[agreed], Some(&baseline), &cat.doc("fixture-model-a")),
        asks(AskReason::PriceHigher)
    );
}

#[test]
fn a_model_that_lost_its_row_asks_and_a_live_only_model_is_covered() {
    let cat = Cat::new();
    assert_eq!(
        after(&cat, |c| {
            c.models.remove(0);
            c.add("fixture-model-z", Some(PAID));
        }),
        asks(AskReason::ModelRowGone)
    );
    // A baseline alone says it had a row too.
    let agreed = agreement(&cat.doc("fixture-model-a"));
    let mut two = cat.clone();
    two.add("fixture-model-b", Some(PAID));
    let baseline_b = two.doc("fixture-model-b").model;
    assert_eq!(
        consent_covers(
            std::slice::from_ref(&agreed),
            Some(&baseline_b),
            &cat.doc("fixture-model-b")
        ),
        asks(AskReason::ModelRowGone)
    );
    // Never had a row: the provider's terms cover it.
    assert_eq!(
        consent_covers(&[agreed], None, &cat.doc("fixture-model-live")),
        Verdict::Covered
    );
}

#[test]
fn a_provider_left_with_no_live_model_asks() {
    let cat = Cat::new();
    let agreed = agreement(&cat.doc("fixture-model-a"));
    let mut now = cat.clone();
    now.models[0].status = ModelStatus::Retired;
    assert_eq!(
        consent_covers(&[agreed], None, &now.doc("fixture-model-live")),
        asks(AskReason::NoLiveModel)
    );
}

#[test]
fn a_new_model_needs_terms_no_worse_than_one_agreed_and_cost_only_after_cost() {
    let mut cat = Cat::new();
    let added = |change: fn(&mut ProviderModel), price: &str| {
        let mut now = cat.clone();
        now.add("fixture-model-b", Some(price));
        change(&mut now.models[1]);
        consent_covers(
            &[agreement(&cat.doc("fixture-model-a"))],
            None,
            &now.doc("fixture-model-b"),
        )
    };
    assert_eq!(added(|_| {}, PAID), Verdict::Covered);
    // Dearer than the agreed model, and new: the price of a model not yet in
    // use is shown when it is first chosen (items.id=1085), and the caps bind.
    assert_eq!(
        added(|_| {}, r#"{"input_per_mtok":9,"output_per_mtok":99}"#),
        Verdict::Covered
    );
    assert_eq!(
        added(|m| m.trains_on_data_override = Some(true), PAID),
        asks(AskReason::NewModelTerms)
    );
    assert_eq!(
        added(
            |m| m.request_options = Some(json!({"provider": {"x": 1}})),
            PAID
        ),
        asks(AskReason::NewModelTerms)
    );

    // Only a free model agreed: a paid one asks, another free one does not.
    cat.price("fixture-model-a", Some(FREE));
    let added = |price: Option<&str>| {
        let mut now = cat.clone();
        now.add("fixture-model-b", price);
        consent_covers(
            &[agreement(&cat.doc("fixture-model-a"))],
            None,
            &now.doc("fixture-model-b"),
        )
    };
    assert_eq!(added(Some(FREE)), Verdict::Covered);
    assert_eq!(added(Some(PAID)), asks(AskReason::NewModelCost));
    assert_eq!(added(None), asks(AskReason::NewModelCost));
}

#[test]
fn any_live_consent_row_can_have_agreed_the_model() {
    let mut cat = Cat::new();
    cat.add("fixture-model-b", Some(PAID));
    cat.models[1].trains_on_data_override = Some(true);
    let a = agreement(&cat.doc("fixture-model-a"));
    let b = agreement(&cat.doc("fixture-model-b"));
    for rows in [[a.clone(), b.clone()], [b, a.clone()]] {
        assert_eq!(
            consent_covers(&rows, None, &cat.doc("fixture-model-b")),
            Verdict::Covered
        );
    }
    assert_eq!(
        consent_covers(&[a], None, &cat.doc("fixture-model-b")),
        asks(AskReason::NewModelTerms)
    );
}

#[test]
fn the_hash_is_of_the_stored_text_and_ignores_row_order() {
    let mut cat = Cat::new();
    cat.add("fixture-model-b", Some(PAID));
    let doc = cat.doc("fixture-model-a");
    assert_eq!(doc.hash(), hash_text(&doc.text()));
    assert_eq!(doc.hash().len(), 64);
    let mut swapped = cat.clone();
    swapped.models.reverse();
    assert_eq!(swapped.doc("fixture-model-a").hash(), doc.hash());
    // Another model's change leaves this model's document alone.
    let mut other = cat.clone();
    other.price("fixture-model-b", Some(FREE));
    other.models[1].retains_data_override = Some(true);
    assert_eq!(other.doc("fixture-model-a").hash(), doc.hash());
}

/// Every column of both tables is in a list, so a new one cannot be added
/// without saying whether it asks.
#[tokio::test]
async fn every_column_of_the_provider_and_model_tables_is_listed() {
    use sqlx::Connection;
    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .expect("open");
    crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
        .await
        .expect("migrate");
    for (table, listed) in [
        ("providers", PROVIDER_COLUMNS),
        ("provider_models", MODEL_COLUMNS),
    ] {
        let mut columns: Vec<String> =
            sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .fetch_all(&mut conn)
                .await
                .expect("columns");
        columns.sort();
        let mut names: Vec<String> = listed.iter().map(|(n, _)| (*n).to_owned()).collect();
        names.sort();
        assert_eq!(names, columns, "{table}");
    }
}

/// An Asks column really is read: changing it in the row changes the document.
#[test]
fn the_document_holds_every_asking_provider_column() {
    let text = Cat::new().doc("fixture-model-a").text();
    let keys = [
        ("privacy_commitment_basis", "commitment_basis"),
        ("privacy_guardian_default_level", "guardian_level"),
    ];
    for (column, handling) in PROVIDER_COLUMNS {
        if *handling != Handling::Asks {
            continue;
        }
        let key = keys
            .iter()
            .find(|(c, _)| c == column)
            .map_or(*column, |(_, k)| *k);
        assert!(text.contains(&format!("\"{key}\":")), "{column}");
    }
}

#[test]
fn an_equal_retention_or_a_newly_stated_one_is_covered() {
    let mut cat = Cat::new();
    cat.provider.retains_data = true;
    assert_eq!(
        after(&cat, |c| c.provider.retention_days = Some(30)),
        Verdict::Covered
    );
    assert_eq!(
        after(&cat, |c| c.models[0].retention_days_override = Some(30)),
        Verdict::Covered
    );
    cat.provider.retention_days = Some(30);
    assert_eq!(after(&cat, |_| {}), Verdict::Covered);
}

#[test]
fn a_provider_term_the_agreement_does_not_hold_counts_as_different() {
    let now = json!({"a": 1, "b": 2});
    assert!(!provider_worse(&now, &now));
    assert!(provider_worse(&now, &json!({"a": 1})));
    assert!(provider_worse(&json!({"a": 1}), &now));
    assert!(provider_worse(&now, &json!({"a": 1, "c": 2})));
    assert!(provider_worse(&now, &json!("not terms")));
}

#[test]
fn a_tier_with_an_upper_bound_is_compared_at_the_bound() {
    let mut cat = Cat::new();
    let tiered = r#"{"input_per_mtok":2,"output_per_mtok":8,
        "tiers":[{"prompt_tokens_up_to":1000,"input_per_mtok":1,"output_per_mtok":4}]}"#;
    cat.price("fixture-model-a", Some(tiered));
    for (text, verdict) in [
        // The cheap rate now ends one token sooner.
        (tiered.replace("1000", "999"), asks(AskReason::PriceHigher)),
        (tiered.replace("1000", "1001"), Verdict::Covered),
        (tiered.to_owned(), Verdict::Covered),
    ] {
        assert_eq!(
            after(&cat, |c| c.price("fixture-model-a", Some(&text))),
            verdict,
            "{text}"
        );
    }
    let over = r#"{"input_per_mtok":1,"output_per_mtok":4,
        "tiers":[{"prompt_tokens_over":1000,"input_per_mtok":2,"output_per_mtok":8}]}"#;
    cat.price("fixture-model-a", Some(over));
    assert_eq!(
        after(&cat, |c| c
            .price("fixture-model-a", Some(&over.replace("1000", "999")))),
        asks(AskReason::PriceHigher)
    );
}

#[test]
fn a_model_agreed_in_an_older_row_is_held_to_that_agreement() {
    let mut cat = Cat::new();
    cat.add("fixture-model-b", Some(PAID));
    let older = agreement(&cat.doc("fixture-model-a"));
    let latest = agreement(&cat.doc("fixture-model-b"));
    let rows = [latest, older];
    let mut dearer = cat.clone();
    dearer.price(
        "fixture-model-a",
        Some(r#"{"input_per_mtok":9,"output_per_mtok":9}"#),
    );
    assert_eq!(
        consent_covers(&rows, None, &dearer.doc("fixture-model-a")),
        asks(AskReason::PriceHigher)
    );
    let mut gone = cat.clone();
    gone.models.remove(0);
    assert_eq!(
        consent_covers(&rows, None, &gone.doc("fixture-model-a")),
        asks(AskReason::ModelRowGone)
    );
}

/// The reason is the first line of the rule that applies.
#[test]
fn the_first_line_that_applies_names_the_reason() {
    let cat = Cat::new();
    assert_eq!(
        after(&cat, |c| {
            c.provider.trains_on_data_by_default = true;
            c.models[0].status = ModelStatus::Retired;
        }),
        asks(AskReason::ProviderTerms)
    );
    assert_eq!(
        after(&cat, |c| {
            c.models[0].trains_on_data_override = Some(true);
            c.price("fixture-model-a", None);
        }),
        asks(AskReason::ModelPrivacy)
    );
}

/// A consented model keeps its row: a release migration or a catalog that
/// deletes one would make every user of it ask again (rule line 5).
#[test]
fn no_new_schema_file_deletes_a_model_row() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("schema");
    let mut deleting: Vec<String> = std::fs::read_dir(dir)
        .expect("schema directory")
        .map(|e| e.expect("entry").path())
        .filter(|path| {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            let words: Vec<String> = text
                .lines()
                .filter(|l| !l.trim_start().starts_with("--"))
                .flat_map(str::split_whitespace)
                .map(str::to_ascii_lowercase)
                .collect();
            words
                .windows(3)
                .any(|w| w[0] == "delete" && w[1] == "from" && w[2].starts_with("provider_models"))
        })
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    deleting.sort();
    // shared_026 replaced two seed rows before any user could consent to one.
    assert_eq!(deleting, ["shared_026.sql"]);
}

/// A cheap band only the agreed price had: the flat price now is dearer inside
/// it and the same everywhere else.
#[test]
fn a_cheap_band_that_is_gone_is_a_higher_price() {
    let mut cat = Cat::new();
    let banded = r#"{"input_per_mtok":5,"output_per_mtok":5,"tiers":[
        {"prompt_tokens_up_to":10,"input_per_mtok":5,"output_per_mtok":5},
        {"prompt_tokens_up_to":1000,"input_per_mtok":1,"output_per_mtok":1}]}"#;
    cat.price("fixture-model-a", Some(banded));
    assert_eq!(
        after(&cat, |c| c.price(
            "fixture-model-a",
            Some(r#"{"input_per_mtok":5,"output_per_mtok":5}"#)
        )),
        asks(AskReason::PriceHigher)
    );
}

#[test]
fn a_new_model_needs_to_match_only_one_of_the_agreed_models() {
    let mut cat = Cat::new();
    cat.add("fixture-model-b", Some(PAID));
    cat.models[1].trains_on_data_override = Some(true);
    let rows = [
        agreement(&cat.doc("fixture-model-a")),
        agreement(&cat.doc("fixture-model-b")),
    ];
    cat.add("fixture-model-c", Some(PAID));
    cat.models[2].trains_on_data_override = Some(true);
    assert_eq!(
        consent_covers(&rows, None, &cat.doc("fixture-model-c")),
        Verdict::Covered
    );
}
