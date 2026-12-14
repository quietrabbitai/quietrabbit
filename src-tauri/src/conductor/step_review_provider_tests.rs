// src-tauri/src/conductor/step_review_provider_tests.rs
//
// OUT-1 (handoff 2 task 5 finding; handoff 4 task 10 fix): an answer given in a
// step review is bound to the provider the review was raised for. When the resumed
// attempt goes to another provider, the answer is not applied: the old review is
// superseded and the step is reviewed again, so the user is asked again. The
// pending review the front end gets names its provider (provider_id), so the modal
// can name the recipient.
//
// Built from task 5's step_review_outbound_attack_tests.rs, whose first test pinned
// the gap and now states the fixed expectation.

use sqlx::SqliteConnection;

use crate::conductor::step_review::fake::{asked_span, FakeScanner};
use crate::conductor::step_review::{
    pending_view, review_prompt, Park, ReviewDecision, ReviewInput, ReviewReuse,
};
use crate::persistence::session_store::test_db::mem_outputs_conn;
use crate::persistence::step_review_store as store;

const RUN: &str = "run-out-1";
const ACTION: &str = "draft";
const PROMPT: &str = "Write to Ann Smith at 12 Oak Road about the invoice";

async fn conn() -> SqliteConnection {
    let mut c = mem_outputs_conn().await;
    sqlx::query("INSERT INTO focus_runs (id, focus_id, started_at) VALUES (?, 'f', 't')")
        .bind(RUN)
        .execute(&mut c)
        .await
        .unwrap();
    c
}

fn input(provider: &'static str) -> ReviewInput<'static> {
    ReviewInput {
        run_id: RUN,
        action_id: ACTION,
        prompt: PROMPT,
        provider_id: Some(provider),
        source_spans: &[],
    }
}

/// The user's answer, recorded the way submit_element_consent_decision does.
async fn release(c: &mut SqliteConnection, span_id: &str) {
    sqlx::query(
        "INSERT INTO consent_decisions
         (id, focus_run_id, decision_type, decision, span_id, suggestion_text,
          user_modified_text, created_at)
         VALUES (?, ?, 'element_consent', 'release_original', ?, '[person]', NULL, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(RUN)
    .bind(span_id)
    .bind(crate::providers::utils::now())
    .execute(&mut *c)
    .await
    .unwrap();
}

async fn park_for(
    c: &mut SqliteConnection,
    scanner: &FakeScanner,
    provider: &'static str,
) -> String {
    match review_prompt(c, scanner, &ReviewReuse::default(), &input(provider)).await {
        ReviewDecision::Park(Park::Pending { review_id }) => review_id,
        other => panic!("expected a pending review, got {other:?}"),
    }
}

fn scanner() -> FakeScanner {
    FakeScanner::pending(vec![
        asked_span("s-name", PROMPT, "Ann Smith"),
        asked_span("s-addr", PROMPT, "12 Oak Road"),
    ])
}

#[tokio::test]
async fn an_answer_given_for_provider_a_is_not_sent_to_provider_b() {
    let mut c = conn().await;
    let scanner = scanner();

    let review_a = park_for(&mut c, &scanner, "prov-a").await;
    release(&mut c, "s-name").await;
    release(&mut c, "s-addr").await;

    // The resumed attempt now goes to provider B.
    let decision = review_prompt(&mut c, &scanner, &ReviewReuse::default(), &input("prov-b")).await;

    // Nothing is sent: the step is reviewed again for B and waits for the user.
    let review_b = match decision {
        ReviewDecision::Park(Park::Pending { review_id }) => review_id,
        other => panic!("expected the user to be asked again, got {other:?}"),
    };
    assert_ne!(review_b, review_a);
    assert_eq!(
        scanner.calls(),
        2,
        "the step was reviewed again for provider B"
    );

    // The record keeps provider A on the old review, and the new one is for B.
    let rows = store::list_reviews(&mut c, RUN, ACTION).await.unwrap();
    let old = rows.iter().find(|r| r.review_id == review_a).unwrap();
    assert_eq!(old.provider_id.as_deref(), Some("prov-a"));
    assert_eq!(
        old.outcome,
        store::ReviewOutcome::Superseded,
        "the old review is closed, not sent"
    );
    let new = rows.iter().find(|r| r.review_id == review_b).unwrap();
    assert_eq!(new.provider_id.as_deref(), Some("prov-b"));

    // The front end learns which provider the question is about.
    let view = pending_view(&mut c, RUN).await.unwrap().unwrap();
    assert_eq!(view.review_id, review_b);
    assert_eq!(view.provider_id.as_deref(), Some("prov-b"));
}

/// Control: with the provider unchanged the answer is applied (the designed resume).
#[tokio::test]
async fn the_same_answer_for_the_same_provider_is_the_designed_resume() {
    let mut c = conn().await;
    let scanner = scanner();
    park_for(&mut c, &scanner, "prov-a").await;
    release(&mut c, "s-name").await;
    release(&mut c, "s-addr").await;
    let decision = review_prompt(&mut c, &scanner, &ReviewReuse::default(), &input("prov-a")).await;
    assert!(matches!(decision, ReviewDecision::Send(ref p) if p.as_str() == PROMPT));
    assert_eq!(scanner.calls(), 1);
}

/// A released review is reused inside one retry loop only for the same provider.
#[tokio::test]
async fn a_released_review_is_not_reused_for_another_provider() {
    let mut c = conn().await;
    let scanner = scanner();
    let reuse = ReviewReuse::default();
    match review_prompt(&mut c, &scanner, &reuse, &input("prov-a")).await {
        ReviewDecision::Park(Park::Pending { .. }) => {}
        other => panic!("expected a pending review, got {other:?}"),
    }
    release(&mut c, "s-name").await;
    release(&mut c, "s-addr").await;
    assert!(matches!(
        review_prompt(&mut c, &scanner, &reuse, &input("prov-a")).await,
        ReviewDecision::Send(_)
    ));
    // The same loop retried toward B: not reused, reviewed again.
    let decision = review_prompt(&mut c, &scanner, &reuse, &input("prov-b")).await;
    assert!(
        !matches!(decision, ReviewDecision::Send(_)),
        "a review released for A was reused for B: {decision:?}"
    );
}
