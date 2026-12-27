// src-tauri/src/spend/consent_check.rs
//
// items.id=731: the one place that reads what consent_covers judges. The spend
// gate, the model resolver, the disclosure and the model selection command all
// ask `judge`, so they cannot disagree. GATE-CRITICAL.

use chrono::{DateTime, Utc};
use sqlx::SqliteConnection;

use crate::persistence::provider_spend_store::{self as store, SpendStoreError};
use crate::persistence::provider_store::ProviderModel;
use crate::spend::consent_terms::{
    consent_covers, AskReason, CatalogRows, ConsentDocument, ModelTerms, Verdict,
};

/// The verdict for `model` as the catalog shows it now, and the document it was
/// judged by. Reads only.
pub async fn judge(
    conn: &mut SqliteConnection,
    rows: CatalogRows<'_>,
    model: &ProviderModel,
) -> Result<(Verdict, ConsentDocument), SpendStoreError> {
    let provider_id = rows.provider.id.as_str();
    let document = rows.document(model);
    let agreements = store::live_agreements_conn(conn, provider_id).await?;
    let stored = store::get_baseline_conn(conn, provider_id, &model.model_id).await?;
    let verdict = match stored.as_deref().map(serde_json::from_str::<ModelTerms>) {
        // A baseline that cannot be read is not the same as no baseline.
        Some(Err(_)) if !agreements.is_empty() => Verdict::Ask(AskReason::NoDocument),
        parsed => {
            let baseline = parsed.and_then(Result::ok);
            consent_covers(&agreements, baseline.as_ref(), &document)
        }
    };
    Ok((verdict, document))
}

/// Remember what a covered model looked like at its first use or choice, so a
/// later change is compared with it. Never moves an existing baseline.
pub async fn note_covered_model(
    conn: &mut SqliteConnection,
    document: &ConsentDocument,
    provider_id: &str,
    now: DateTime<Utc>,
) -> Result<(), SpendStoreError> {
    let terms = serde_json::to_string(&document.model).unwrap_or_default();
    store::add_baseline_conn(conn, provider_id, &document.model.model_id, &terms, now).await
}

/// Test builds only: consent to the provider's default model, as a screen would.
#[cfg(test)]
pub(crate) async fn consent_to_default(
    conn: &mut SqliteConnection,
    rows: CatalogRows<'_>,
    no_cap: bool,
) {
    let model = rows
        .models
        .iter()
        .find(|m| m.is_default)
        .or_else(|| rows.models.first())
        .expect("a model to consent to");
    let text = rows.document(model).text();
    store::insert_consent_conn(
        conn,
        &rows.provider.id,
        &model.model_id,
        &text,
        no_cap,
        Utc::now(),
    )
    .await
    .expect("record consent");
}
