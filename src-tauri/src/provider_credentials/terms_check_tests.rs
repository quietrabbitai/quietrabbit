// src-tauri/src/provider_credentials/terms_check_tests.rs
//
// items.id=1085 step W1: the two calls that send the stored key to a provider
// outside the spend gate, the key check on save and the model-list refresh,
// compare the provider's terms with the user's newest live agreement first. A
// worse or different term refuses before anything reaches the provider; a
// better one does not. Neutral fixtures, a real encrypted store, loopback HTTP
// only: no provider is ever called.

use std::time::Duration;

use chrono::Utc;
use serde_json::json;

use super::tests::{
    loopback_provider, models, now_utc, save, session_for, stored, typed, with_store, OK_LIST,
    SECRET,
};
use crate::commands::provider_models::{refresh_impl, RefreshResultDto};
use crate::commands::provider_spend::Catalog;
use crate::persistence::integration_keys_store::{IntegrationKey, QR_HOSTED_KEY_TYPE};
use crate::persistence::provider_spend_store as spend_store;
use crate::persistence::provider_store::Provider;
use crate::providers::hosted_call::CallContext;
use crate::providers::loopback_test_server::{Canned, LoopbackServer};
use crate::spend::consent_check::{consent_to_default, provider_terms_verdict};
use crate::spend::consent_terms::{Agreement, AskReason, CatalogRows};

const REFUSED: &str = "spend_block.reconsent_required";

/// How long a test waits to be sure that no request arrived.
const QUIET: Duration = Duration::from_millis(300);

fn rows<'a>(
    p: &'a Provider,
    m: &'a [crate::persistence::provider_store::ProviderModel],
) -> CatalogRows<'a> {
    CatalogRows {
        provider: p,
        models: m,
        pricing_texts: &[],
    }
}

async fn agree_to(conn: &mut sqlx::SqliteConnection, p: &Provider) {
    let m = models();
    consent_to_default(conn, rows(p, &m), false).await;
}

async fn nothing_arrived(server: &LoopbackServer) -> bool {
    !server.wait_for_request(QUIET).await && server.connections() == 0
}

/// The changes Jason listed on 2026-12-24 11:56 that a provider row can carry,
/// each worse or different than the agreed row (the address has its own test).
fn changed_terms(agreed: &Provider) -> Vec<(&'static str, Provider)> {
    let mut out = Vec::new();
    let mut p = agreed.clone();
    p.extra_headers = Some(json!({"X-Added": "1"}));
    out.push(("extra_headers", p));
    let mut p = agreed.clone();
    p.auth_scheme = Some("x-api-key".to_owned());
    out.push(("auth_scheme", p));
    let mut p = agreed.clone();
    p.required_request_options = Some(json!({"store": true}));
    out.push(("required_request_options", p));
    let mut p = agreed.clone();
    p.trains_on_data_by_default = true;
    out.push(("trains_on_data_by_default", p));
    let mut p = agreed.clone();
    p.retains_data = true;
    p.retention_days = Some(30);
    out.push(("retains_data", p));
    let mut p = agreed.clone();
    p.jurisdiction = Some("Otherland".to_owned());
    out.push(("jurisdiction", p));
    let mut p = agreed.clone();
    p.risk_rating = 3;
    out.push(("risk_rating", p));
    let mut p = agreed.clone();
    p.login_required = true;
    out.push(("login_required", p));
    out
}

// ---------------------------------------------------------------------------
// The pure comparison
// ---------------------------------------------------------------------------

#[test]
fn the_verdict_compares_the_newest_agreement_only_and_fails_closed() {
    let p = loopback_provider(None, &[]);
    let m = models();
    let text = rows(&p, &m).document(&m[0]).text();
    let agreed = Agreement {
        attributes_hash: crate::spend::consent_terms::hash_text(&text),
        document: Some(text.clone()),
    };
    assert_eq!(
        provider_terms_verdict(&[], &p),
        None,
        "no agreement: nothing to compare"
    );
    assert_eq!(
        provider_terms_verdict(std::slice::from_ref(&agreed), &p),
        None
    );

    let mut moved = p.clone();
    moved.base_url_template = Some("https://elsewhere.example.test/v1".to_owned());
    assert_eq!(
        provider_terms_verdict(std::slice::from_ref(&agreed), &moved),
        Some(AskReason::ProviderTerms)
    );

    // A document that is not the one its hash was taken of cannot be compared.
    let forged = Agreement {
        attributes_hash: agreed.attributes_hash.clone(),
        document: Some(text.replace("fixture-host-a", "fixture-host-b")),
    };
    assert_eq!(
        provider_terms_verdict(&[forged, agreed.clone()], &p),
        Some(AskReason::NoDocument),
        "the newest agreement decides, as in consent_covers"
    );
    let missing = Agreement {
        attributes_hash: agreed.attributes_hash.clone(),
        document: None,
    };
    assert_eq!(
        provider_terms_verdict(&[missing], &p),
        Some(AskReason::NoDocument)
    );
}

// ---------------------------------------------------------------------------
// The key check on save
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_new_address_stops_the_key_check_before_the_key_leaves() {
    with_store(|mut conn| async move {
        let agreed_at = LoopbackServer::start(vec![Canned::json(200, OK_LIST)]);
        let moved_to = LoopbackServer::start(vec![Canned::json(200, OK_LIST)]);
        let agreed = loopback_provider(Some(&agreed_at), &[]);
        agree_to(&mut conn, &agreed).await;

        let moved = loopback_provider(Some(&moved_to), &[]);
        let sessions = super::session::ConnectSessions::default();
        let id = session_for(&sessions, &moved);
        for save_unverified in [false, true] {
            let err = save(
                &sessions,
                &mut conn,
                &moved,
                typed(&id, SECRET, &[], save_unverified),
            )
            .await
            .unwrap_err();
            assert_eq!(err, REFUSED, "save_unverified={save_unverified}");
        }
        assert!(
            nothing_arrived(&moved_to).await,
            "the key reached the new address"
        );
        assert!(nothing_arrived(&agreed_at).await);
        assert!(stored(&moved.id).await.is_none(), "nothing is stored");
    })
    .await;
}

#[tokio::test]
async fn every_listed_worse_term_stops_the_key_check() {
    with_store(|mut conn| async move {
        let server = LoopbackServer::start(vec![Canned::json(200, OK_LIST)]);
        let agreed = loopback_provider(Some(&server), &[]);
        agree_to(&mut conn, &agreed).await;
        for (term, changed) in changed_terms(&agreed) {
            let sessions = super::session::ConnectSessions::default();
            let id = session_for(&sessions, &changed);
            let got = save(
                &sessions,
                &mut conn,
                &changed,
                typed(&id, SECRET, &[], true),
            )
            .await;
            assert_eq!(got.err().as_deref(), Some(REFUSED), "{term}");
        }
        assert!(
            nothing_arrived(&server).await,
            "a changed row reached the provider"
        );
        assert!(stored(&agreed.id).await.is_none());
    })
    .await;
}

#[tokio::test]
async fn unchanged_or_better_terms_let_the_key_check_go_on() {
    with_store(|mut conn| async move {
        let server =
            LoopbackServer::start(vec![Canned::json(200, OK_LIST), Canned::json(200, OK_LIST)]);
        let mut agreed = loopback_provider(Some(&server), &[]);
        agreed.retains_data = true;
        agreed.retention_days = Some(30);
        agree_to(&mut conn, &agreed).await;

        let sessions = super::session::ConnectSessions::default();
        let id = session_for(&sessions, &agreed);
        let out = save(
            &sessions,
            &mut conn,
            &agreed,
            typed(&id, SECRET, &[], false),
        )
        .await
        .expect("same terms");
        assert!(out.verified);

        // Better: nothing is retained any more.
        let mut better = agreed.clone();
        better.retains_data = false;
        better.retention_days = None;
        let id = session_for(&sessions, &better);
        let out = save(
            &sessions,
            &mut conn,
            &better,
            typed(&id, SECRET, &[], false),
        )
        .await
        .expect("better terms are told, not asked");
        assert!(out.verified);
        assert_eq!(server.captured().len(), 2);
    })
    .await;
}

#[tokio::test]
async fn without_an_agreement_or_after_a_revoke_the_key_check_goes_on() {
    with_store(|mut conn| async move {
        let server =
            LoopbackServer::start(vec![Canned::json(200, OK_LIST), Canned::json(200, OK_LIST)]);
        let p = loopback_provider(Some(&server), &[]);
        let sessions = super::session::ConnectSessions::default();
        let id = session_for(&sessions, &p);
        save(&sessions, &mut conn, &p, typed(&id, SECRET, &[], false))
            .await
            .expect("a key is saved before any consent");

        // Agreed at another address, then revoked: no live agreement is left.
        let mut elsewhere = p.clone();
        elsewhere.base_url_template = Some("https://elsewhere.example.test/v1".to_owned());
        agree_to(&mut conn, &elsewhere).await;
        spend_store::revoke_consent_conn(&mut conn, &p.id, Utc::now())
            .await
            .unwrap();
        let id = session_for(&sessions, &p);
        save(&sessions, &mut conn, &p, typed(&id, SECRET, &[], false))
            .await
            .expect("a revoked agreement is no agreement");
        assert_eq!(server.captured().len(), 2);
    })
    .await;
}

// ---------------------------------------------------------------------------
// The model-list refresh
// ---------------------------------------------------------------------------

fn catalog(p: &Provider) -> Catalog {
    let mut m = models();
    m[0].is_default = true;
    Catalog {
        provider: p.clone(),
        models: m,
        pricing_texts: vec![("fixture-model-a".to_owned(), None)],
    }
}

fn stored_key(p: &Provider) -> IntegrationKey {
    IntegrationKey {
        id: "k".to_owned(),
        provider: p.id.clone(),
        key_type: QR_HOSTED_KEY_TYPE.to_owned(),
        integration_id: "i".to_owned(),
        credential_label: "label".to_owned(),
        credential: SECRET.to_owned(),
        persona_id: None,
        auth_type: Some("api_key".to_owned()),
        expires_at: None,
        is_active: true,
        created_at: "t".to_owned(),
        last_verified_at: None,
        extra_metadata: json!({}),
    }
}

async fn refresh(
    conn: &mut sqlx::SqliteConnection,
    p: &Provider,
) -> Result<RefreshResultDto, String> {
    refresh_impl(
        &super::tests::client(),
        conn,
        &catalog(p),
        Some(stored_key(p)),
        CallContext::build_for_loopback,
        now_utc(),
    )
    .await
}

#[tokio::test]
async fn a_new_address_stops_the_refresh_before_the_stored_key_leaves() {
    with_store(|mut conn| async move {
        let agreed_at = LoopbackServer::start(vec![Canned::json(200, OK_LIST)]);
        let moved_to = LoopbackServer::start(vec![Canned::json(200, OK_LIST)]);
        let agreed = loopback_provider(Some(&agreed_at), &[]);
        agree_to(&mut conn, &agreed).await;

        let moved = loopback_provider(Some(&moved_to), &[]);
        let err = refresh(&mut conn, &moved).await.unwrap_err();
        assert_eq!(err, REFUSED);
        assert!(
            nothing_arrived(&moved_to).await,
            "the stored key reached the new address"
        );
        assert!(nothing_arrived(&agreed_at).await);
    })
    .await;
}

#[tokio::test]
async fn every_listed_worse_term_stops_the_refresh() {
    with_store(|mut conn| async move {
        let server = LoopbackServer::start(vec![Canned::json(200, OK_LIST)]);
        let agreed = loopback_provider(Some(&server), &[]);
        agree_to(&mut conn, &agreed).await;
        for (term, changed) in changed_terms(&agreed) {
            let got = refresh(&mut conn, &changed).await;
            assert_eq!(got.err().as_deref(), Some(REFUSED), "{term}");
        }
        assert!(nothing_arrived(&server).await);
    })
    .await;
}

#[tokio::test]
async fn unchanged_or_better_terms_let_the_refresh_go_on() {
    with_store(|mut conn| async move {
        let server = LoopbackServer::start(vec![
            Canned::json(200, OK_LIST),
            Canned::json(200, OK_LIST),
            Canned::json(200, OK_LIST),
        ]);
        let mut agreed = loopback_provider(Some(&server), &[]);
        agreed.risk_rating = 2;
        agree_to(&mut conn, &agreed).await;
        refresh(&mut conn, &agreed).await.expect("same terms");
        let mut better = agreed.clone();
        better.risk_rating = 1;
        refresh(&mut conn, &better)
            .await
            .expect("a lower risk is better");
        assert_eq!(server.captured().len(), 2);
        let auth = server.captured()[1]
            .header("authorization")
            .map(str::to_owned);
        assert_eq!(auth.as_deref(), Some(format!("Bearer {SECRET}").as_str()));
    })
    .await;
}

/// D3 option (b) (Jason 2027-01-01 21:21): the refresh sends the stored key,
/// so with no live agreement, none yet or revoked, it refuses before the key is
/// used; the key check on save does not (see the test above).
#[tokio::test]
async fn without_an_agreement_or_after_a_revoke_the_refresh_sends_nothing() {
    with_store(|mut conn| async move {
        let server = LoopbackServer::start(vec![Canned::json(200, OK_LIST)]);
        let p = loopback_provider(Some(&server), &[]);
        let err = refresh(&mut conn, &p).await.unwrap_err();
        assert_eq!(err, "refresh_needs_agreement", "no agreement yet");

        agree_to(&mut conn, &p).await;
        spend_store::revoke_consent_conn(&mut conn, &p.id, Utc::now())
            .await
            .unwrap();
        let err = refresh(&mut conn, &p).await.unwrap_err();
        assert_eq!(
            err, "refresh_needs_agreement",
            "a revoked agreement is no agreement"
        );
        assert!(
            nothing_arrived(&server).await,
            "the stored key reached the server"
        );
    })
    .await;
}
