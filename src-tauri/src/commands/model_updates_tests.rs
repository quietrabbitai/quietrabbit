// Tests of commands::model_updates (items.id=1085 U6). Neutral fixtures, a real
// encrypted keys database, no network. The catalog is built in memory, as in
// provider_spend_tests.

use chrono::TimeZone;
use serde_json::json;

use super::*;
use crate::persistence::user_provider_preference_store::{
    self as prefs, NewUserProviderPreference, UserPreference,
};
use crate::spend::fixtures::{model, provider};

const KEY: &str = "0404040404040404040404040404040404040404040404040404040404040404";
const USER: &str = "update-user";

const PAID: &str =
    r#"{"input_per_mtok":0.50,"output_per_mtok":1.50,"as_of":"2026-10-11","source":"curated"}"#;
const DEARER: &str =
    r#"{"input_per_mtok":0.50,"output_per_mtok":3.00,"as_of":"2026-10-11","source":"curated"}"#;

fn at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 27, 12, 0, 0).unwrap()
}

/// "old" (in use) and "new", which replaces it.
fn catalog(new_price: &str) -> (Catalog, BTreeMap<String, String>) {
    let mut old = model("old");
    old.request_options = Some(json!({"max_completion_tokens": 1000}));
    let mut new = model("new");
    new.is_default = false;
    new.request_options = Some(json!({"max_completion_tokens": 1000}));
    let cat = Catalog {
        provider: provider(),
        models: vec![old, new],
        pricing_texts: vec![
            ("old".to_owned(), Some(PAID.to_owned())),
            ("new".to_owned(), Some(new_price.to_owned())),
        ],
    };
    (cat, BTreeMap::from([("new".to_owned(), "old".to_owned())]))
}

async fn with_conn<F, Fut>(f: F)
where
    F: FnOnce(SqliteConnection) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", dir.path());
    let conn = store::open(USER, KEY).await.expect("open");
    f(conn).await;
    match saved {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
}

/// The user agreed to "old", selected it account-wide and at a Persona, and
/// has a cap.
async fn using_old(conn: &mut SqliteConnection, cat: &Catalog) {
    let pid = cat.provider.id.clone();
    for persona in [None, Some("persona-1")] {
        prefs::upsert_preference(
            conn,
            NewUserProviderPreference {
                user_id: USER,
                persona_id: persona,
                focus_id: None,
                provider_id: &pid,
                login_available: false,
                user_preference: UserPreference::Allowed,
                local_model_version: None,
                subscription_status: None,
                plan_key: None,
                model_id: Some("old"),
            },
        )
        .await
        .unwrap();
    }
    let old = &cat.models[0];
    let doc = cat.rows().document(old);
    store::insert_consent_conn(conn, &pid, "old", &doc.text(), false, at())
        .await
        .unwrap();
    store::set_baseline_conn(
        conn,
        &pid,
        "old",
        &serde_json::to_string(&doc.model).unwrap(),
        at(),
    )
    .await
    .unwrap();
    store::set_followed_model_conn(conn, &pid, "old", at())
        .await
        .unwrap();
    store::upsert_limit_conn(
        conn,
        &store::LimitSpec {
            metric: LimitMetric::CostUsd,
            period: LimitPeriod::Month,
            scope_kind: store::ScopeKind::All,
            scope_id: None,
            limit_value: 5_000_000,
            warn_at_pct: 80,
            approves_unattended: false,
        },
        at(),
    )
    .await
    .unwrap();
}

fn req(
    cat: &Catalog,
    answer: &str,
    hash: Option<String>,
    ticked: bool,
) -> RespondModelUpdateRequest {
    RespondModelUpdateRequest {
        provider_id: cat.provider.id.clone(),
        from_model: "old".to_owned(),
        to_model: if answer == "accept" { "old" } else { "new" }.to_owned(),
        answer: answer.to_owned(),
        attributes_hash: hash,
        privacy_ticked: ticked,
    }
}

async fn selections(conn: &mut SqliteConnection, pid: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT model_id FROM user_provider_preference WHERE provider_id = ? ORDER BY model_id",
    )
    .bind(pid)
    .fetch_all(&mut *conn)
    .await
    .unwrap()
}

async fn consents(conn: &mut SqliteConnection) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM provider_consent")
        .fetch_one(&mut *conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_summary_lists_a_newer_version_with_the_hash_to_quote() {
    with_conn(|mut conn| async move {
        let (cat, replaces) = catalog(DEARER);
        using_old(&mut conn, &cat).await;
        let got = provider_updates(&mut conn, USER, &cat, &replaces)
            .await
            .unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        let (u, hash) = &got[0];
        assert_eq!(u.kind, UpdateKind::NewVersion);
        assert!(u.price_higher);
        assert_eq!(hash, &cat.rows().document(&cat.models[1]).hash());
        let v = view(u, hash.clone());
        assert_eq!(v.answers, ["update", "keep"]);
        assert_eq!(v.kind, "new_version");
    })
    .await;
}

#[tokio::test]
async fn update_moves_every_selection_and_the_followed_model_and_records_the_agreement() {
    with_conn(|mut conn| async move {
        let (cat, replaces) = catalog(DEARER);
        using_old(&mut conn, &cat).await;
        let pid = cat.provider.id.clone();
        let hash = cat.rows().document(&cat.models[1]).hash();
        let before = consents(&mut conn).await;
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &replaces,
            &req(&cat, "update", Some(hash), false),
            at(),
        )
        .await
        .unwrap();
        assert_eq!(got.outcome, "updated");
        assert_eq!(got.selections_moved, 2);
        assert_eq!(selections(&mut conn, &pid).await, ["new", "new"]);
        assert_eq!(
            store::get_followed_model_conn(&mut conn, &pid)
                .await
                .unwrap()
                .as_deref(),
            Some("new")
        );
        assert_eq!(consents(&mut conn).await, before + 1);
        // The new model is now covered by what was agreed: no summary is left.
        assert!(provider_updates(&mut conn, USER, &cat, &replaces)
            .await
            .unwrap()
            .is_empty());
        // The agreement is for the new model's document, as consent judges it.
        let (verdict, _) =
            crate::spend::consent_check::judge(&mut conn, cat.rows(), &cat.models[1])
                .await
                .unwrap();
        assert_eq!(verdict, crate::spend::consent_terms::Verdict::Covered);
    })
    .await;
}

#[tokio::test]
async fn update_refuses_other_terms_than_shown_and_writes_nothing() {
    with_conn(|mut conn| async move {
        let (cat, replaces) = catalog(DEARER);
        using_old(&mut conn, &cat).await;
        let pid = cat.provider.id.clone();
        let before = consents(&mut conn).await;
        for hash in [None, Some("0".repeat(64))] {
            let got = respond_impl(
                &mut conn,
                USER,
                &cat,
                &replaces,
                &req(&cat, "update", hash, true),
                at(),
            )
            .await;
            assert_eq!(got.unwrap_err(), "attributes_changed");
        }
        assert_eq!(consents(&mut conn).await, before);
        assert_eq!(selections(&mut conn, &pid).await, ["old", "old"]);
    })
    .await;
}

#[tokio::test]
async fn worse_privacy_needs_its_own_tick_enforced_here() {
    with_conn(|mut conn| async move {
        let (mut cat, replaces) = catalog(PAID);
        cat.models[1].trains_on_data_override = Some(true);
        using_old(&mut conn, &cat).await;
        let pid = cat.provider.id.clone();
        let hash = cat.rows().document(&cat.models[1]).hash();
        let before = consents(&mut conn).await;
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &replaces,
            &req(&cat, "update", Some(hash.clone()), false),
            at(),
        )
        .await;
        assert_eq!(got.unwrap_err(), "privacy_tick_required");
        assert_eq!(consents(&mut conn).await, before, "nothing written");
        assert_eq!(selections(&mut conn, &pid).await, ["old", "old"]);
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &replaces,
            &req(&cat, "update", Some(hash), true),
            at(),
        )
        .await;
        assert_eq!(got.unwrap().outcome, "updated");
    })
    .await;
}

#[tokio::test]
async fn keep_stays_on_the_old_model_and_is_not_asked_again() {
    with_conn(|mut conn| async move {
        let (cat, replaces) = catalog(DEARER);
        using_old(&mut conn, &cat).await;
        let pid = cat.provider.id.clone();
        let before = consents(&mut conn).await;
        let hash = cat.rows().document(&cat.models[1]).hash();
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &replaces,
            &req(&cat, "keep", Some(hash), false),
            at(),
        )
        .await
        .unwrap();
        assert_eq!(got.outcome, "kept");
        assert_eq!(
            consents(&mut conn).await,
            before,
            "a keep agrees to nothing"
        );
        assert_eq!(selections(&mut conn, &pid).await, ["old", "old"]);
        assert!(provider_updates(&mut conn, USER, &cat, &replaces)
            .await
            .unwrap()
            .is_empty());
    })
    .await;
}

#[tokio::test]
async fn keep_refuses_other_terms_than_shown_and_writes_nothing() {
    with_conn(|mut conn| async move {
        let (cat, replaces) = catalog(DEARER);
        using_old(&mut conn, &cat).await;
        for hash in [None, Some("0".repeat(64))] {
            let got = respond_impl(
                &mut conn,
                USER,
                &cat,
                &replaces,
                &req(&cat, "keep", hash, false),
                at(),
            )
            .await;
            assert_eq!(got.unwrap_err(), "attributes_changed");
        }
        let left = provider_updates(&mut conn, USER, &cat, &replaces)
            .await
            .unwrap();
        assert_eq!(
            left.len(),
            1,
            "a stale keep must not hide the newer version"
        );
    })
    .await;
}

#[tokio::test]
async fn keep_is_refused_when_the_vendor_ended_the_old_model() {
    with_conn(|mut conn| async move {
        let (mut cat, replaces) = catalog(PAID);
        using_old(&mut conn, &cat).await;
        cat.models[0].status = crate::persistence::provider_store::ModelStatus::Retired;
        let hash = cat.rows().document(&cat.models[1]).hash();
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &replaces,
            &req(&cat, "keep", Some(hash), false),
            at(),
        )
        .await;
        assert_eq!(got.unwrap_err(), "keep_not_offered");
    })
    .await;
}

#[tokio::test]
async fn an_own_price_rise_is_accepted_with_the_terms_shown() {
    with_conn(|mut conn| async move {
        let (mut cat, _) = catalog(PAID);
        using_old(&mut conn, &cat).await;
        cat.pricing_texts[0].1 = Some(DEARER.to_owned());
        let none = BTreeMap::new();
        let got = provider_updates(&mut conn, USER, &cat, &none)
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0.kind, UpdateKind::OwnChange);
        assert!(got[0].0.blocked);
        let hash = got[0].1.clone();
        // keep or update do not answer an own change.
        let wrong = respond_impl(
            &mut conn,
            USER,
            &cat,
            &none,
            &req(&cat, "update", Some(hash.clone()), false),
            at(),
        )
        .await;
        assert_eq!(wrong.unwrap_err(), "no_such_update");
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &none,
            &req(&cat, "accept", Some(hash), false),
            at(),
        )
        .await
        .unwrap();
        assert_eq!(got.outcome, "accepted");
        let (verdict, _) =
            crate::spend::consent_check::judge(&mut conn, cat.rows(), &cat.models[0])
                .await
                .unwrap();
        assert_eq!(verdict, crate::spend::consent_terms::Verdict::Covered);
    })
    .await;
}

#[tokio::test]
async fn a_new_model_that_costs_money_after_a_free_one_needs_a_cap() {
    with_conn(|mut conn| async move {
        let free =
            r#"{"input_per_mtok":0,"output_per_mtok":0,"as_of":"2026-10-11","source":"curated"}"#;
        let (mut cat, replaces) = catalog(DEARER);
        cat.pricing_texts[0].1 = Some(free.to_owned());
        using_old(&mut conn, &cat).await;
        sqlx::query("DELETE FROM provider_limits")
            .execute(&mut conn)
            .await
            .unwrap();
        let hash = cat.rows().document(&cat.models[1]).hash();
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &replaces,
            &req(&cat, "update", Some(hash), false),
            at(),
        )
        .await;
        assert_eq!(got.unwrap_err(), Code::BlockCapRequired.as_str());
    })
    .await;
}

#[tokio::test]
async fn an_unknown_answer_or_another_provider_is_refused() {
    with_conn(|mut conn| async move {
        let (cat, replaces) = catalog(DEARER);
        using_old(&mut conn, &cat).await;
        let mut r = req(&cat, "maybe", None, false);
        assert_eq!(
            respond_impl(&mut conn, USER, &cat, &replaces, &r, at())
                .await
                .unwrap_err(),
            "unknown_answer"
        );
        r.answer = "keep".to_owned();
        r.provider_id = "someone-else".to_owned();
        assert_eq!(
            respond_impl(&mut conn, USER, &cat, &replaces, &r, at())
                .await
                .unwrap_err(),
            "unknown_provider"
        );
    })
    .await;
}

#[tokio::test]
async fn update_never_stands_in_for_a_first_agreement() {
    with_conn(|mut conn| async move {
        let (cat, replaces) = catalog(DEARER);
        using_old(&mut conn, &cat).await;
        sqlx::query("DELETE FROM provider_consent")
            .execute(&mut conn)
            .await
            .unwrap();
        let hash = cat.rows().document(&cat.models[1]).hash();
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &replaces,
            &req(&cat, "update", Some(hash), false),
            at(),
        )
        .await;
        assert_eq!(got.unwrap_err(), Code::BlockConsentRequired.as_str());
        assert_eq!(consents(&mut conn).await, 0);
    })
    .await;
}

/// Task 229: an update or an accept carries the person's agreement over to a
/// model's terms, which its summary shows. It never agrees to the provider's
/// own terms (here: another jurisdiction), which no summary of this screen
/// shows: the consent row it would write holds them, and from then on every
/// model of the provider would be covered on terms the person never saw.
#[tokio::test]
async fn update_or_accept_never_agrees_to_worse_provider_terms() {
    with_conn(|mut conn| async move {
        let (mut cat, replaces) = catalog(DEARER);
        using_old(&mut conn, &cat).await;
        cat.provider.jurisdiction = Some("Elsewhere".to_owned());
        let (before, _) = crate::spend::consent_check::judge(&mut conn, cat.rows(), &cat.models[0])
            .await
            .unwrap();
        assert_eq!(
            before,
            crate::spend::consent_terms::Verdict::Ask(
                crate::spend::consent_terms::AskReason::ProviderTerms
            ),
            "the gate stops the provider before any answer"
        );
        let pid = cat.provider.id.clone();
        let count = consents(&mut conn).await;

        // A new version, quoted with the hash the summary gives.
        let listed = provider_updates(&mut conn, USER, &cat, &replaces)
            .await
            .unwrap();
        let (_, hash) = listed
            .iter()
            .find(|(u, _)| u.kind == UpdateKind::NewVersion)
            .expect("the newer version is still listed");
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &replaces,
            &req(&cat, "update", Some(hash.clone()), true),
            at(),
        )
        .await;
        assert_eq!(got.unwrap_err(), Code::BlockReconsentRequired.as_str());
        assert_eq!(consents(&mut conn).await, count, "nothing written");
        assert_eq!(selections(&mut conn, &pid).await, ["old", "old"]);

        // An own change of the model in use, the same.
        cat.pricing_texts[0].1 = Some(DEARER.to_owned());
        let none = BTreeMap::new();
        let own = provider_updates(&mut conn, USER, &cat, &none)
            .await
            .unwrap();
        let (_, hash) = own
            .iter()
            .find(|(u, _)| u.kind == UpdateKind::OwnChange)
            .expect("the own change is listed");
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &none,
            &req(&cat, "accept", Some(hash.clone()), true),
            at(),
        )
        .await;
        assert_eq!(got.unwrap_err(), Code::BlockReconsentRequired.as_str());
        assert_eq!(consents(&mut conn).await, count, "nothing written");
        let (after, _) = crate::spend::consent_check::judge(&mut conn, cat.rows(), &cat.models[0])
            .await
            .unwrap();
        assert_ne!(after, crate::spend::consent_terms::Verdict::Covered);
    })
    .await;
}

/// Task 229: with no baseline for the model in use (a selection older than
/// items.id=731's baselines), the old side of a summary is what the person
/// agreed to for it, as the gate judges it, never its row as it is now. Here
/// the provider made both the old model and its new version train on what is
/// sent: against the agreement that is worse privacy, which needs its tick,
/// and the old model's own change is a summary of its own.
#[tokio::test]
async fn with_no_baseline_the_old_side_is_the_agreement_not_the_row() {
    with_conn(|mut conn| async move {
        let (mut cat, replaces) = catalog(PAID);
        using_old(&mut conn, &cat).await;
        sqlx::query("DELETE FROM model_baseline")
            .execute(&mut conn)
            .await
            .unwrap();
        cat.models[0].trains_on_data_override = Some(true);
        cat.models[1].trains_on_data_override = Some(true);
        let (gate, _) = crate::spend::consent_check::judge(&mut conn, cat.rows(), &cat.models[0])
            .await
            .unwrap();
        assert_eq!(
            gate,
            crate::spend::consent_terms::Verdict::Ask(
                crate::spend::consent_terms::AskReason::ModelPrivacy
            )
        );
        let listed = provider_updates(&mut conn, USER, &cat, &replaces)
            .await
            .unwrap();
        let (version, hash) = listed
            .iter()
            .find(|(u, _)| u.kind == UpdateKind::NewVersion)
            .expect("the newer version is listed");
        assert!(version.privacy_worse, "{version:?}");
        assert!(
            listed.iter().any(|(u, _)| u.kind == UpdateKind::OwnChange),
            "the stopped model has a summary to answer: {listed:?}"
        );
        let count = consents(&mut conn).await;
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &replaces,
            &req(&cat, "update", Some(hash.clone()), false),
            at(),
        )
        .await;
        assert_eq!(got.unwrap_err(), "privacy_tick_required");
        assert_eq!(consents(&mut conn).await, count, "nothing written");
    })
    .await;
}

/// Task 229: a used model never agreed to nor used has no terms of its own to
/// compare with. Its new version needs the privacy tick unless it is no worse
/// than some model the person agreed to, as any new model (rule 7).
#[tokio::test]
async fn with_no_terms_of_its_own_the_new_version_is_judged_as_a_new_model() {
    with_conn(|mut conn| async move {
        let (mut cat, replaces) = catalog(PAID);
        let mut other = model("other");
        other.is_default = false;
        cat.models.push(other);
        cat.pricing_texts
            .push(("other".to_owned(), Some(PAID.to_owned())));
        using_old(&mut conn, &cat).await;
        // The agreement is for "other"; "old" is only selected.
        sqlx::query("DELETE FROM provider_consent")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query("DELETE FROM model_baseline")
            .execute(&mut conn)
            .await
            .unwrap();
        let doc = cat.rows().document(&cat.models[2]);
        store::insert_consent_conn(
            &mut conn,
            &cat.provider.id,
            "other",
            &doc.text(),
            false,
            at(),
        )
        .await
        .unwrap();
        cat.models[0].trains_on_data_override = Some(true);
        cat.models[1].trains_on_data_override = Some(true);
        let listed = provider_updates(&mut conn, USER, &cat, &replaces)
            .await
            .unwrap();
        let (version, hash) = listed
            .iter()
            .find(|(u, _)| u.kind == UpdateKind::NewVersion)
            .expect("the newer version is listed");
        assert!(version.privacy_worse, "{version:?}");
        let got = respond_impl(
            &mut conn,
            USER,
            &cat,
            &replaces,
            &req(&cat, "update", Some(hash.clone()), false),
            at(),
        )
        .await;
        assert_eq!(got.unwrap_err(), "privacy_tick_required");
    })
    .await;
}
