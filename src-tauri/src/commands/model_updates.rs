// src-tauri/src/commands/model_updates.rs
//
// items.id=1085 U6 (plan chat_session_handoffs.id=1003, item B; Jason's
// rulings of 2026-12-24): the summary of what changed for the models the user
// uses, and the answer to it. GATE-CRITICAL: an Update or an Accept records a
// consent.
//
//   list_model_updates     every summary of every provider the account uses a
//                          model at (spend::model_updates). Reads only.
//   respond_model_update   one answer:
//     keep    (a new version) the old model stays, for good, while the vendor
//             offers it; not asked again for that version. Refused when the
//             vendor ended the old model.
//     update  (a new version) agree to the new model's terms as shown, and
//             move every stored selection and the followed model from the old
//             model to it. Its baseline becomes those terms.
//     accept  (an own change) agree to the model's changed terms as shown.
//   "Review everything" and "not now" are the screen's: review ends in one of
//   the above or in the ordinary consent screen, and not now stores nothing.
//
// RULES ENFORCED HERE, not only on the screen:
//   - The terms are the ones the screen showed (attributes_hash must equal the
//     new document's hash now), else attributes_changed and nothing is written.
//     This holds for keep too, so a stale keep cannot hide a newer version.
//   - Update and accept carry an agreement over: with no live consent at the
//     provider they are refused (the first agreement is the consent screen's).
//   - Update and accept agree to a MODEL's terms only. When the provider's own
//     terms are worse or other than the newest agreement's (consent_terms rules
//     3 and 4), they are refused with spend_block.reconsent_required and
//     nothing is written: the consent row holds the provider's terms, and this
//     summary never shows them (task 229).
//   - Worse privacy needs its own tick (privacy_ticked), else
//     privacy_tick_required and nothing is written (Jason, 2026-12-24).
//   - Limits are never raised and spending limits, unattended budgets, price
//     overrides and the provider preference are not touched.
//   - "No spending limit" carries over only when the old model could already
//     cost money; otherwise a new model that can cost money needs a cap, as at
//     any first consent (spend_block.cap_required).
//   - Nothing is sent on worse terms or at a higher price before the answer:
//     that is consent_terms rule 6, which this file does not loosen.
//
// NOT HERE (left for the rest of items.id=1085): moving the open API chats of
// the provider with a line in the chat (U7, decisions.id=888 amendment), the
// screen and its settings entry, and the provider-wide change (handoff 28).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use specta::Type;
use sqlx::SqliteConnection;
use tauri::State;

use crate::auth::registry::KeyRegistry;
use crate::commands::provider_spend::{internal, load_catalog, session, Catalog};
use crate::persistence::model_update_store as updates_store;
use crate::persistence::provider_spend_store::{self as store, LimitMetric, LimitPeriod};
use crate::spend::codes::Code;
use crate::spend::consent_terms::{provider_worse, Agreement, ConsentDocument, ModelTerms};
use crate::spend::model_updates::{updates_for, ModelUpdate, ProviderInputs, UpdateKind};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct ModelChangeView {
    /// privacy_training, privacy_retention, privacy_retention_days,
    /// privacy_request_options, price_input, price_output, price_tiers,
    /// context_window or output_limit.
    pub kind: String,
    pub worse: bool,
    /// Plain values: true or false, a whole number (days, tokens, micro-USD per
    /// million tokens), unstated or none.
    pub old: String,
    pub new: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct ModelUpdateView {
    pub provider_id: String,
    /// new_version or own_change.
    pub kind: String,
    pub from_model: String,
    pub to_model: String,
    /// Worst first.
    pub changes: Vec<ModelChangeView>,
    /// Update or Accept needs privacy_ticked.
    pub privacy_worse: bool,
    pub price_higher: bool,
    pub from_retires_at: Option<String>,
    /// Runs that need the old model wait for the answer.
    pub blocked: bool,
    /// What respond_model_update must be given back with update or accept.
    pub attributes_hash: String,
    /// The answers this summary takes: keep and update for a new version
    /// (keep only while the vendor offers the old model), accept for an own
    /// change.
    pub answers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Type)]
pub struct RespondModelUpdateRequest {
    pub provider_id: String,
    pub from_model: String,
    pub to_model: String,
    /// keep, update or accept.
    pub answer: String,
    /// The summary's attributes_hash (update and accept).
    pub attributes_hash: Option<String>,
    /// The user ticked the worse privacy line.
    #[serde(default)]
    pub privacy_ticked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct ModelUpdateAnswer {
    /// kept, updated or accepted.
    pub outcome: String,
    /// Stored selections moved to the new model (update).
    pub selections_moved: u32,
}

fn view(u: &ModelUpdate, hash: String) -> ModelUpdateView {
    let answers = match u.kind {
        UpdateKind::NewVersion if u.blocked => vec!["update".to_owned()],
        UpdateKind::NewVersion => vec!["update".to_owned(), "keep".to_owned()],
        UpdateKind::OwnChange => vec!["accept".to_owned()],
    };
    ModelUpdateView {
        provider_id: u.provider_id.clone(),
        kind: u.kind.as_str().to_owned(),
        from_model: u.from_model.clone(),
        to_model: u.to_model.clone(),
        changes: u
            .changes
            .iter()
            .map(|c| ModelChangeView {
                kind: c.kind.as_str().to_owned(),
                worse: c.worse,
                old: c.old.clone(),
                new: c.new.clone(),
            })
            .collect(),
        privacy_worse: u.privacy_worse,
        price_higher: u.price_higher,
        from_retires_at: u.from_retires_at.clone(),
        blocked: u.blocked,
        attributes_hash: hash,
        answers,
    }
}

async fn replaces_of(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
) -> Result<BTreeMap<String, String>, String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT model_id, replaces FROM provider_models
         WHERE provider_id = ? AND replaces IS NOT NULL",
    )
    .bind(provider_id)
    .fetch_all(pool)
    .await
    .map_err(|e| internal("replaces lookup", e))?;
    Ok(rows.into_iter().collect())
}

/// The summaries of one provider, each with the hash of its new terms.
pub(crate) async fn provider_updates(
    conn: &mut SqliteConnection,
    user_id: &str,
    cat: &Catalog,
    replaces: &BTreeMap<String, String>,
) -> Result<Vec<(ModelUpdate, String)>, String> {
    let pid = cat.provider.id.as_str();
    let used = updates_store::used_models_conn(conn, user_id, pid)
        .await
        .map_err(|e| internal("used models", e))?;
    let mut baselines: BTreeMap<String, ModelTerms> = updates_store::baselines_conn(conn, pid)
        .await
        .map_err(|e| internal("baselines", e))?
        .into_iter()
        // A baseline that cannot be read gives no summary; the gate asks for it.
        .filter_map(|(m, text)| serde_json::from_str(&text).ok().map(|t| (m, t)))
        .collect();
    // Task 229: with no baseline the gate judges a model against its own newest
    // agreed terms (consent_terms rule 6), so the summary does too, never
    // against its row as it is now. Newest first: the first one stays.
    let agreed: Vec<ConsentDocument> = store::live_agreements_conn(conn, pid)
        .await
        .map_err(|e| internal("agreements", e))?
        .iter()
        .filter_map(|a| ConsentDocument::read(a.document.as_deref(), &a.attributes_hash))
        .collect();
    for d in &agreed {
        baselines
            .entry(d.model.model_id.clone())
            .or_insert_with(|| d.model.clone());
    }
    let choices = updates_store::choices_conn(conn, pid)
        .await
        .map_err(|e| internal("choices", e))?;
    let found = updates_for(&ProviderInputs {
        rows: cat.rows(),
        replaces,
        used: &used,
        baselines: &baselines,
        choices: &choices,
    });
    Ok(found
        .into_iter()
        .filter_map(|mut u| {
            let to = cat.models.iter().find(|m| m.model_id == u.to_model)?;
            // A used model never agreed to nor used has no terms of its own to
            // compare with: as for any new model (rule 7), the new version's
            // privacy must be no worse than some agreed model's, else it needs
            // the tick.
            if u.kind == UpdateKind::NewVersion && !baselines.contains_key(&u.from_model) {
                let new = cat.rows().model_terms(to);
                if agreed.iter().all(|d| new.privacy_worse_than(&d.model)) {
                    u.privacy_worse = true;
                }
            }
            let hash = cat.rows().document(to).hash();
            Some((u, hash))
        })
        .collect())
}

pub(crate) async fn list_impl(
    pool: &sqlx::SqlitePool,
    conn: &mut SqliteConnection,
    user_id: &str,
) -> Result<Vec<ModelUpdateView>, String> {
    let providers = updates_store::providers_in_use_conn(conn, user_id)
        .await
        .map_err(|e| internal("providers in use", e))?;
    let mut out = Vec::new();
    for pid in providers {
        // A provider that has gone from the catalog has nothing to summarise
        // here; the gate stops its models.
        let Ok(cat) = load_catalog(pool, &pid).await else {
            continue;
        };
        let replaces = replaces_of(pool, &pid).await?;
        for (u, hash) in provider_updates(conn, user_id, &cat, &replaces).await? {
            out.push(view(&u, hash));
        }
    }
    Ok(out)
}

#[tauri::command]
#[specta::specta]
pub async fn list_model_updates(
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<ModelUpdateView>, String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex_str) = session(&key_registry).await?;
    let mut conn = store::open(&user_id, &key_hex_str)
        .await
        .map_err(|e| internal("open spend store", e))?;
    list_impl(&pool, &mut conn, &user_id).await
}

async fn has_cost_cap(conn: &mut SqliteConnection, provider_id: &str) -> Result<bool, String> {
    let limits = store::applicable_limits_conn(conn, provider_id, None, None)
        .await
        .map_err(|e| internal("limit lookup", e))?;
    Ok(limits.iter().any(|l| {
        l.spec.metric == LimitMetric::CostUsd
            && matches!(
                l.spec.period,
                LimitPeriod::Day | LimitPeriod::Week | LimitPeriod::Month
            )
    }))
}

/// Whether `document`'s provider side is what the newest live agreement holds,
/// as consent_terms rules 3 and 4 judge it (better counts as unchanged). An
/// agreement that cannot be read is not unchanged.
fn provider_terms_unchanged(agreed: &[Agreement], document: &ConsentDocument) -> bool {
    let Some(latest) = agreed
        .first()
        .and_then(|a| ConsentDocument::read(a.document.as_deref(), &a.attributes_hash))
    else {
        return false;
    };
    // Compared as read back from text, as consent_covers does.
    let Ok(now) = serde_json::from_str::<ConsentDocument>(&document.text()) else {
        return false;
    };
    !provider_worse(&now.provider, &latest.provider)
        && !(latest.has_live_models && !now.has_live_models)
}

/// respond_model_update's work on rows already read: the provider's catalog
/// and its `replaces` links (shared.db), the account's open keys database.
pub(crate) async fn respond_impl(
    conn: &mut SqliteConnection,
    user_id: &str,
    cat: &Catalog,
    replaces: &BTreeMap<String, String>,
    req: &RespondModelUpdateRequest,
    now: DateTime<Utc>,
) -> Result<ModelUpdateAnswer, String> {
    let kind = match req.answer.as_str() {
        "keep" | "update" => UpdateKind::NewVersion,
        "accept" => UpdateKind::OwnChange,
        _ => return Err("unknown_answer".to_owned()),
    };
    if cat.provider.id != req.provider_id {
        return Err("unknown_provider".to_owned());
    }
    let pid = cat.provider.id.clone();

    store::begin_immediate(conn)
        .await
        .map_err(|e| internal("begin", e))?;
    let outcome: Result<ModelUpdateAnswer, String> = async {
        // Judged again inside the transaction, from the account's rows as they
        // are now and the catalog rows the command just read.
        let found = provider_updates(conn, user_id, cat, replaces).await?;
        let Some((update, hash)) = found.into_iter().find(|(u, _)| {
            u.kind == kind && u.from_model == req.from_model && u.to_model == req.to_model
        }) else {
            return Err("no_such_update".to_owned());
        };

        // A keep quotes the hash too: a keep on terms the screen did not show
        // would hide that newer version for good.
        if req.attributes_hash.as_deref() != Some(hash.as_str()) {
            return Err("attributes_changed".to_owned());
        }
        if req.answer == "keep" {
            if update.blocked {
                return Err("keep_not_offered".to_owned());
            }
            updates_store::put_choice_conn(
                conn,
                &pid,
                &update.from_model,
                &update.to_model,
                "keep",
                &hash,
                now,
            )
            .await
            .map_err(|e| internal("store keep", e))?;
            return Ok(ModelUpdateAnswer {
                outcome: "kept".to_owned(),
                selections_moved: 0,
            });
        }

        // An answer here carries an agreement over; it never stands in for the
        // first one, which goes through the disclosure and the consent screen.
        let agreed = store::live_agreements_conn(conn, &pid)
            .await
            .map_err(|e| internal("agreements", e))?;
        if agreed.is_empty() {
            return Err(Code::BlockConsentRequired.as_str().to_owned());
        }
        let to = cat
            .models
            .iter()
            .find(|m| m.model_id == update.to_model)
            .ok_or_else(|| "unknown_model".to_owned())?;
        let document = cat.rows().document(to);
        // Task 229: the row written below holds the provider's terms too, and
        // the gate reads them from the newest row. This summary shows only the
        // model's terms, so it never agrees to provider terms other than the
        // ones last agreed: that is the consent screen's (and the provider-wide
        // summary's) to ask.
        if !provider_terms_unchanged(&agreed, &document) {
            return Err(Code::BlockReconsentRequired.as_str().to_owned());
        }
        if update.privacy_worse && !req.privacy_ticked {
            return Err("privacy_tick_required".to_owned());
        }
        let old_could_cost = match cat.models.iter().find(|m| m.model_id == update.from_model) {
            Some(old) => cat.rows().model_terms(old).can_cost(),
            None => true,
        };
        let mut no_cap = false;
        if document.model.can_cost() && !has_cost_cap(conn, &pid).await? {
            let carried = old_could_cost
                && updates_store::latest_no_cap_conn(conn, &pid)
                    .await
                    .map_err(|e| internal("no cap lookup", e))?;
            if !carried {
                return Err(Code::BlockCapRequired.as_str().to_owned());
            }
            no_cap = true;
        }
        store::insert_consent_conn(conn, &pid, &to.model_id, &document.text(), no_cap, now)
            .await
            .map_err(|e| internal("record consent", e))?;
        let terms =
            serde_json::to_string(&document.model).map_err(|e| internal("model terms", e))?;
        store::set_baseline_conn(conn, &pid, &to.model_id, &terms, now)
            .await
            .map_err(|e| internal("record model terms", e))?;

        if kind == UpdateKind::OwnChange {
            return Ok(ModelUpdateAnswer {
                outcome: "accepted".to_owned(),
                selections_moved: 0,
            });
        }
        let moved = updates_store::move_selections_conn(
            conn,
            user_id,
            &pid,
            &update.from_model,
            &update.to_model,
        )
        .await
        .map_err(|e| internal("move selections", e))?;
        let followed = store::get_followed_model_conn(conn, &pid)
            .await
            .map_err(|e| internal("followed model", e))?;
        if followed.as_deref() == Some(update.from_model.as_str()) {
            store::set_followed_model_conn(conn, &pid, &update.to_model, now)
                .await
                .map_err(|e| internal("record followed model", e))?;
        }
        updates_store::put_choice_conn(
            conn,
            &pid,
            &update.from_model,
            &update.to_model,
            "update",
            &hash,
            now,
        )
        .await
        .map_err(|e| internal("store update", e))?;
        Ok(ModelUpdateAnswer {
            outcome: "updated".to_owned(),
            selections_moved: u32::try_from(moved).unwrap_or(u32::MAX),
        })
    }
    .await;

    match outcome {
        Ok(answer) => {
            store::commit(conn)
                .await
                .map_err(|e| internal("commit", e))?;
            Ok(answer)
        }
        Err(e) => {
            store::rollback(conn).await;
            Err(e)
        }
    }
}

#[tauri::command]
#[specta::specta]
pub async fn respond_model_update(
    request: RespondModelUpdateRequest,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<ModelUpdateAnswer, String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex_str) = session(&key_registry).await?;
    let mut conn = store::open(&user_id, &key_hex_str)
        .await
        .map_err(|e| internal("open spend store", e))?;
    let cat = load_catalog(&pool, &request.provider_id).await?;
    let replaces = replaces_of(&pool, &request.provider_id).await?;
    respond_impl(&mut conn, &user_id, &cat, &replaces, &request, Utc::now()).await
}

#[cfg(test)]
#[path = "model_updates_tests.rs"]
mod tests;
