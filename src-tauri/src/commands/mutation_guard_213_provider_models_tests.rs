// Handoff 28 task 213: a test that catches a mutation no existing test noticed
// (main 568ad49d). Included into commands::provider_models' selection tests
// (include!), for with_real. Every value is invented.

mod mutation_guard_213 {
    use super::*;
    use crate::spend::consent_terms::{AskReason, Verdict};

    /// K06 (spend/consent_check.rs judge): a model baseline that cannot be read
    /// asks again; it is never treated as no baseline, which would let the
    /// agreement cover the model unchecked.
    #[tokio::test]
    async fn k06_an_unreadable_model_baseline_asks_again() {
        with_real(|_pool, cat, mut conn| async move {
            crate::spend::consent_check::consent_to_default(&mut conn, cat.rows(), true).await;
            let rows = cat.rows();
            let model = rows
                .models
                .iter()
                .find(|m| m.is_default)
                .or_else(|| rows.models.first())
                .expect("a model");
            let (before, _) = crate::spend::consent_check::judge(&mut conn, cat.rows(), model)
                .await
                .unwrap();
            assert!(matches!(before, Verdict::Covered), "{before:?}");

            crate::persistence::provider_spend_store::set_baseline_conn(
                &mut conn,
                &cat.provider.id,
                &model.model_id,
                // Valid JSON (the table checks that) that is not a ModelTerms.
                "[\"not\", \"a baseline\"]",
                Utc::now(),
            )
            .await
            .unwrap();
            let (after, _) = crate::spend::consent_check::judge(&mut conn, cat.rows(), model)
                .await
                .unwrap();
            assert!(
                matches!(after, Verdict::Ask(AskReason::NoDocument)),
                "{after:?}"
            );
        })
        .await;
    }
}
