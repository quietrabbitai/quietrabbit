// src-tauri/src/conductor/model_resolver_input.rs
//
// items.id=896 stage 3: the GATHERER that feeds the pure resolver
// (conductor::model_resolver). It reads what the resolver may choose from and
// maps it into the resolver's plain inputs. It decides nothing: which model is
// chosen is the resolver's answer, and every rule about readiness below only marks
// a candidate Ready or not.
//
// LOCAL candidates are the providers rows of type local_model that are curated for
// Focus use (focus_eligible) and whose tag is exactly one of the curated tags
// (providers::curated_models, the trust boundary for what QR may run). A row that
// is not installed or that the user turned off is still returned, marked
// NotInstalled or DisabledByUser, so the resolver knows it exists and passes over it.
//
// HOSTED candidates are the cloud_inference_api providers the run's ceiling permits
// (focus_provider_criteria_store::providers_permitted_by_ceiling: the hard
// anonymity filter), each with its models. Cloud Chat panes (split_screen_web and
// external_service) are user-driven and never candidates (decisions.id=680). A
// hosted model is Ready only with ALL of:
//   * a stored API key for its provider (the same lookup the call itself makes);
//   * a current consent whose attributes hash equals the provider's present hash
//     (a stale or revoked consent is NotConsented);
//   * a readable price, the user's override first (resolve_price). A model of unknown
//     price is PriceUnknown and never chosen automatically (decisions.id=942
//     addendum 2 d, decisions.id=941 point 4);
//   * a status that is not retired.
// The spend gate still decides, at call time, whether the call may go out (caps,
// limits, the unattended budget). The gatherer does not repeat that: a model it
// marks Ready can still be stopped there, and the run then parks with the spend
// gate's own code, as for any hosted step.
//
// COST TIER. A known price of exactly zero is Free. Otherwise a provider is
// PlanIncluded when the user's ACCOUNT-WIDE plan_key there is in its plan_inclusion
// (providers::plan_inclusion, the one rule the recommender uses too, items.id=926), and
// Metered when it is not. PlanIncluded changes the resolver's ordering and the label
// only: its estimate is the same list-price worst case as Metered, because a plan is a
// dollar allowance whose remainder nothing reads, and the plan ceiling, the spend gate,
// caps and the ledger all count list price (items.id=710). It is never "already paid
// for". The plan keys are read from the same encrypted spend store as the consents; a
// failed read gives no plan keys, so a provider fails to Metered, never to
// PlanIncluded. No shipped provider lists a plan yet and no command sets a plan_key.
//
// DOCUMENT PROFILE. The run's selected document type is read from the pass's seeds
// under DOCUMENT_TYPE_NAME and mapped to its shipped profile
// (model_resolver::profile_for_document_type). It is the ONLY source of the
// profile: the block's own configuration is never read for it (items.id=896
// ruling). Absent means no profile, and the resolver then reads only the
// task-type-wide cell, which for the shipped data means not measured.
//
// FAIL CLOSED. A read that fails is logged (a count, never a value) and the
// candidate or table it would have supplied is simply missing, so the resolver
// sees fewer candidates, never an invented one.

use std::collections::HashMap;

use sqlx::SqlitePool;

use crate::conductor::executor::get_context_window;
use crate::conductor::model_capability::{CapabilityRow, CapabilitySubject};
use crate::conductor::model_resolver::{Candidate, CostTier, Readiness};
use crate::conductor::provider_selection::HOSTED_PROVIDER_TYPE;
use crate::conductor::tokens::ExternalAccess;
use crate::persistence::focus_provider_criteria_store::providers_permitted_by_ceiling;
use crate::persistence::integration_keys_store::{self, QR_HOSTED_KEY_TYPE};
use crate::persistence::model_capability_store::list_capabilities;
use crate::persistence::provider_spend_store as spend_store;
use crate::persistence::provider_store::{self, ModelStatus, ProviderModel};
use crate::persistence::user_provider_preference_store::list_preferences_for_user;
use crate::providers::curated_models::is_curated_local_model_tag;
use crate::providers::plan_inclusion::{account_plan_keys, plan_includes};
use crate::spend::consent_check;
use crate::spend::consent_terms::{CatalogRows, Verdict};
use crate::spend::estimate::worst_case;
use crate::spend::price::{resolve_price, PriceQuote};

/// The bound name that holds the run's selected document type id. items.id=897
/// registered it in bound_spec (DOCUMENT_TYPE, Source::Launch, a test pins the two
/// equal): a launch question on the document_type slot sets it, or a question that
/// is not asked fixes it (a preset), and the question's default is always one of its
/// options, so a Focus that uses model blocks always has a value (LOAD refuses one
/// that has no such question). The resolver reads it ONLY from the pass's seeds.
pub const DOCUMENT_TYPE_NAME: &str = "document_type";

/// providers.provider_type of a curated local model row.
const LOCAL_PROVIDER_TYPE: &str = "local_model";

pub struct GatherInput<'a> {
    pub pool: &'a SqlitePool,
    pub user_id: &'a str,
    pub key_hex: &'a str,
    /// The run's ceiling, for the hosted anonymity filter.
    pub ceiling: ExternalAccess,
    pub local_allowed: bool,
    pub hosted_allowed: bool,
    /// The input tokens the cost estimate prices.
    pub est_input_tokens: u32,
    /// The output tokens the cost estimate prices. Some: that many for every hosted
    /// model (the executor passes the step's own `num_predict`, else its 1024 default).
    /// None: each hosted model's OWN output limit from its catalog row, which is the
    /// limit a call is really sent with when the step sets none (the run plan,
    /// items.id=901); a metered model with no such limit has no estimate (u64::MAX)
    /// because the call would fail closed.
    pub est_output_tokens: Option<u32>,
}

/// What a requirement may reach under a step's effective access: the ceiling the
/// resolver works under and whether each destination is open. ONE function, used by
/// the executor's selection and by the run plan, so the two cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reach {
    pub ceiling: ExternalAccess,
    pub local_allowed: bool,
    pub hosted_allowed: bool,
}

pub fn reach(
    req: &crate::conductor::model_block::config::ModelRequirement,
    effective_access: ExternalAccess,
) -> Reach {
    use crate::conductor::model_block::config::Destination;
    let ceiling = effective_access.min(req.range.highest_tier);
    Reach {
        ceiling,
        local_allowed: req.range.destinations.contains(&Destination::Local),
        hosted_allowed: req.range.destinations.contains(&Destination::HostedApi)
            && ceiling >= ExternalAccess::AnonymousPreferred,
    }
}

/// The output token limit a hosted model's catalog row carries (the same keys the
/// hosted client reads from `request_options`), if any.
pub fn row_output_limit(model: &ProviderModel) -> Option<u64> {
    let options = model.request_options.as_ref()?.as_object()?;
    ["max_completion_tokens", "max_tokens"]
        .iter()
        .find_map(|k| options.get(*k).and_then(serde_json::Value::as_u64))
}

#[derive(Debug, Default)]
pub struct Gathered {
    pub candidates: Vec<Candidate>,
    pub capabilities: Vec<CapabilityRow>,
    /// The catalog row of each hosted candidate, by (provider id, model id), so a
    /// selection needs no second lookup.
    pub hosted_models: HashMap<(String, String), ProviderModel>,
}

pub async fn gather(input: &GatherInput<'_>) -> Gathered {
    let mut out = Gathered::default();

    match input.pool.acquire().await {
        Ok(mut conn) => match list_capabilities(&mut conn).await {
            Ok(t) => {
                if t.skipped > 0 {
                    log::warn!(
                        "model resolver: {} capability rows use a value this build does not know",
                        t.skipped
                    );
                }
                out.capabilities = t.rows;
            }
            Err(e) => log::warn!("model resolver: capability table unreadable: {e}"),
        },
        Err(e) => log::warn!("model resolver: shared database unavailable: {e}"),
    }

    if input.local_allowed {
        gather_local(input, &mut out).await;
    }
    if input.hosted_allowed {
        gather_hosted(input, &mut out).await;
    }
    out
}

async fn gather_local(input: &GatherInput<'_>, out: &mut Gathered) {
    let rows = match provider_store::list_providers_by_type(input.pool, LOCAL_PROVIDER_TYPE).await {
        Ok(r) => r,
        Err(e) => {
            log::warn!("model resolver: local model rows unreadable: {e}");
            return;
        }
    };
    for p in rows {
        let Some(tag) = p.local_model_tag.clone() else {
            continue;
        };
        if !p.is_local || !p.focus_eligible || !is_curated_local_model_tag(&tag) {
            continue;
        }
        let readiness = if !p.installed {
            Readiness::NotInstalled
        } else if p.qr_disabled_by_user {
            Readiness::DisabledByUser
        } else {
            Readiness::Ready
        };
        out.candidates.push(Candidate {
            subject: CapabilitySubject::Local,
            provider_id: String::new(),
            context_window_tokens: get_context_window(input.pool, None, &tag).await,
            model_id: tag,
            readiness,
            cost_tier: CostTier::Local,
            est_cost_micros: 0,
            provider_is_anonymous: true,
        });
    }
}

async fn gather_hosted(input: &GatherInput<'_>, out: &mut Gathered) {
    let all = match provider_store::list_providers_by_type(input.pool, HOSTED_PROVIDER_TYPE).await {
        Ok(r) => r,
        Err(e) => {
            log::warn!("model resolver: hosted provider rows unreadable: {e}");
            return;
        }
    };
    let permitted = providers_permitted_by_ceiling(all, input.ceiling);
    if permitted.is_empty() {
        return;
    }

    // One open of the user's encrypted spend store for every consent and price
    // override below. No unlocked session means nothing hosted is usable.
    let mut spend = if input.key_hex.is_empty() {
        None
    } else {
        match spend_store::open(input.user_id, input.key_hex).await {
            Ok(c) => Some(c),
            Err(e) => {
                log::warn!("model resolver: spend store unavailable: {e}");
                None
            }
        }
    };

    // The user's plan at each provider (account-wide rows only), read once on the same
    // connection. Any failure: no plan keys, so nothing is PlanIncluded.
    let plan_keys = match spend.as_mut() {
        Some(conn) => match list_preferences_for_user(conn, input.user_id).await {
            Ok(rows) => account_plan_keys(rows),
            Err(e) => {
                log::warn!("model resolver: plan keys unreadable: {e}");
                Default::default()
            }
        },
        None => Default::default(),
    };

    for provider in permitted {
        let plan_included =
            plan_includes(&provider, plan_keys.get(&provider.id).map(String::as_str));
        let models = match provider_store::list_models_for_provider(input.pool, &provider.id).await
        {
            Ok(m) => m,
            Err(e) => {
                log::warn!("model resolver: models of a provider unreadable: {e}");
                continue;
            }
        };
        let pricing_texts = provider_store::list_model_pricing_text(input.pool, &provider.id)
            .await
            .unwrap_or_default();

        // Provider-level readiness: a stored key and a current consent.
        let key_present = if input.key_hex.is_empty() {
            false
        } else {
            matches!(
                integration_keys_store::get_active_key(
                    input.user_id,
                    input.key_hex,
                    &provider.id,
                    QR_HOSTED_KEY_TYPE,
                    None,
                )
                .await,
                Ok(Some(_))
            )
        };
        let rows = CatalogRows {
            provider: &provider,
            models: &models,
            pricing_texts: &pricing_texts,
        };
        for model in &models {
            // The price: the user's override first, else the curated row.
            let row_text = pricing_texts
                .iter()
                .find(|(id, _)| *id == model.model_id)
                .and_then(|(_, t)| t.clone());
            let override_text = match spend.as_mut() {
                Some(conn) => {
                    spend_store::get_price_override_raw_conn(conn, &provider.id, &model.model_id)
                        .await
                        .unwrap_or(None)
                }
                None => None,
            };
            let quote = resolve_price(override_text.as_deref(), row_text.as_deref());
            // items.id=731: consent is judged per model, as the gate judges it.
            let consented = match spend.as_mut() {
                None => false,
                Some(conn) => match consent_check::judge(conn, rows, model).await {
                    Ok((verdict, _)) => verdict == Verdict::Covered,
                    Err(e) => {
                        log::warn!("model resolver: consent unreadable: {e}");
                        false
                    }
                },
            };

            let readiness = if model.status == ModelStatus::Retired {
                Readiness::Retired
            } else if !key_present {
                Readiness::NoKey
            } else if !consented {
                Readiness::NotConsented
            } else if quote == PriceQuote::Unknown {
                Readiness::PriceUnknown
            } else {
                Readiness::Ready
            };
            let out_tokens = input
                .est_output_tokens
                .or_else(|| row_output_limit(model).and_then(|v| u32::try_from(v).ok()));
            // A plan never lowers the estimate (see COST TIER above): only the tier word
            // differs between a plan-included and a metered model.
            let paid_tier = if plan_included {
                CostTier::PlanIncluded
            } else {
                CostTier::Metered
            };
            let (cost_tier, est_cost_micros) = match (&quote, out_tokens) {
                (PriceQuote::Known(price), _) if price.is_free() => (CostTier::Free, 0),
                (PriceQuote::Known(price), Some(out)) => {
                    let e = worst_case(price, u64::from(input.est_input_tokens), u64::from(out));
                    (
                        paid_tier,
                        u64::try_from(e.worst_case_micros).unwrap_or(u64::MAX),
                    )
                }
                // A priced model with no output limit anywhere has no estimate: the
                // call would fail closed, so it is not offered a figure it cannot honour.
                (PriceQuote::Known(_), None) => (paid_tier, u64::MAX),
                // Not Ready anyway: the tier only orders the options list.
                (PriceQuote::Unknown, _) => (paid_tier, u64::MAX),
            };
            out.candidates.push(Candidate {
                subject: CapabilitySubject::Hosted,
                provider_id: provider.id.clone(),
                model_id: model.model_id.clone(),
                readiness,
                context_window_tokens: model.context_window_tokens,
                cost_tier,
                est_cost_micros,
                provider_is_anonymous: provider.is_anonymous,
            });
            out.hosted_models
                .insert((provider.id.clone(), model.model_id.clone()), model.clone());
        }
    }
}
