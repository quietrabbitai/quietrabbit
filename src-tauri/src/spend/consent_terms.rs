// src-tauri/src/spend/consent_terms.rs
//
// What the user agreed to, and whether that still covers a model (items.id=731,
// Jason 2026-12-24; decisions.id=872, 875, 993 tenet 1). GATE-CRITICAL: the spend
// gate, the model resolver and the disclosure all decide consent here and
// nowhere else.
//
// Consent is judged for the MODEL BEING USED. What is compared is read from the
// provider and model ROWS, so it does not matter how a row was changed (signed
// catalog, release migration, an edit of shared.db).
//
// THE DOCUMENT stored with a consent row: the provider's terms and one model's.
// Its SHA-256 is the row's attributes_hash, the value the screen quotes back.
//
// THE RULE (consent_covers), first match wins:
//   1. no live consent row                                        ask
//   2. document missing, not its hash, or unreadable              ask
//   3. a provider term worse or different                         ask
//   4. the provider had live models at consent and has none now   ask
//   5. the model had a row when agreed and has none now           ask
//   6. the model was agreed, chosen or used before: a privacy term
//      worse or different, or any price higher                    ask
//   7. otherwise a new model: its terms must be the same as or
//      better than some model the user agreed to here, and it may
//      cost money only if one of those could                      else ask
//
// Every column of `providers` and `provider_models` is listed in
// PROVIDER_COLUMNS and MODEL_COLUMNS with how a change is handled; a test fails
// when a column is not listed.
//
// NO PROVIDER OR MODEL IS NAMED HERE.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub use crate::persistence::provider_spend_store::Agreement;

use crate::persistence::provider_store::{
    ModelStatus, PrivacyCommitmentBasis, PrivacyGuardianDefaultLevel, Provider, ProviderMode,
    ProviderModel, VerificationStatus,
};
use crate::spend::disclosure::effective_attributes;
use crate::spend::price::{parse_pricing, Price, PriceTier};

/// Prefix of the document. Bump it to force re-consent for everyone.
///
/// v3 (items.id=731): one model instead of the provider's whole list, its price,
/// and the four routing fields a hosted call is built from (R42-2).
pub const DOCUMENT_VERSION: &str = "qr-provider-attrs-v3";

/// Token-limit keys. A change of the output limit changes cost exposure, which
/// the caps govern, not privacy.
const LIMIT_KEYS: [&str; 2] = ["max_completion_tokens", "max_tokens"];

/// Keys of `credential_acquisition` that only say where the user gets a key
/// (the catalog may change the page, on the same host) or which pasted text to
/// offer. Neither decides where a call or a key is sent.
const CREDENTIAL_PAGE_KEYS: [&str; 2] = ["keys_page_url", "key_pattern"];

// ---------------------------------------------------------------------------
// Every column, and how a change to it is handled
// ---------------------------------------------------------------------------

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handling {
    /// Worse or different asks before anything is sent; better does not.
    Asks,
    /// Never asks. Kept in the document, so a later screen can say it changed
    /// (items.id=1085).
    Told,
    /// Plays no part.
    Ignored,
}

#[cfg(test)]
pub const PROVIDER_COLUMNS: &[(&str, Handling)] = {
    use Handling::{Asks, Ignored, Told};
    &[
        ("id", Asks),
        ("trains_on_data_by_default", Asks),
        ("retains_data", Asks),
        ("retention_days", Asks),
        ("is_anonymous", Asks),
        ("login_required", Asks),
        ("jurisdiction", Asks),
        ("privacy_commitment_basis", Asks),
        ("verification_status", Asks),
        ("risk_rating", Asks),
        // Only its model_overrides, disclosures and jurisdiction entries.
        ("documentation_gate", Asks),
        ("base_url_template", Asks),
        ("extra_headers", Asks),
        ("required_request_options", Asks),
        ("api_dialect", Asks),
        ("auth_scheme", Asks),
        ("models_path", Asks),
        ("user_variables", Asks),
        // Except the keys page and the key pattern.
        ("credential_acquisition", Asks),
        ("is_local", Asks),
        ("provider_type", Asks),
        ("mode", Asks),
        ("privacy_guardian_default_level", Asks),
        ("qr_internal_eligible", Asks),
        ("display_name", Told),
        ("user_privacy_summary", Told),
        ("free_tier", Told),
        ("plan_inclusion", Told),
        ("activation_status", Told),
        // The next three belong to the Cloud Chat pane, which has no consent
        // record. None is read for an API send (commands/cloud_chat_pane.rs,
        // chat_destinations.rs and model_install.rs are the only readers).
        // The page the pane loads. An API send goes to base_url_template.
        ("launch_url", Ignored),
        // Hosts the pane may sign in on. No API send reads them.
        ("login_hosts", Ignored),
        // Whether a picker lists the row. It sends nothing.
        ("cloud_chat_visible", Ignored),
        ("last_reviewed_at", Ignored),
        ("review_trigger_note", Ignored),
        ("created_at", Ignored),
        ("hardware_requirement", Ignored),
        ("performance_profile", Ignored),
        ("preference_tier", Ignored),
        ("qr_recommended", Ignored),
        ("qr_recommendation_rank", Ignored),
        // The user's own switches and the state of a local install.
        ("installed", Ignored),
        ("qr_disabled_by_user", Ignored),
        ("local_model_tag", Ignored),
        ("local_model_digest", Ignored),
        ("installed_at", Ignored),
        ("focus_eligible", Ignored),
        // A link to the provider's own spend page, and a picture.
        ("spend_limit_url", Ignored),
        ("logo_key", Ignored),
    ]
};

#[cfg(test)]
pub const MODEL_COLUMNS: &[(&str, Handling)] = {
    use Handling::{Asks, Ignored, Told};
    &[
        ("id", Asks),
        ("provider_id", Asks),
        ("model_id", Asks),
        ("retains_data_override", Asks),
        ("trains_on_data_override", Asks),
        ("retention_days_override", Asks),
        // Any option but the output limit; the limit is told.
        ("request_options", Asks),
        // A higher price only.
        ("pricing", Asks),
        ("context_window_tokens", Told),
        // A retired model is stopped by its own check (spend_block.model_retired).
        ("status", Told),
        ("retires_at", Told),
        ("requires_paid", Told),
        ("is_default", Ignored),
        ("created_at", Ignored),
        ("token_factor", Ignored),
        ("output_overhead", Ignored),
        ("qr_recommended", Ignored),
        ("qr_recommendation_rank", Ignored),
        ("context_window_source", Ignored),
        ("context_window_as_of", Ignored),
        // items.id=1085 U5: which older model this one replaces. It only
        // offers a user of that model a summary; consent reads the rows.
        ("replaces", Ignored),
    ]
};

// ---------------------------------------------------------------------------
// The document
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierTerms {
    pub up_to: Option<u64>,
    pub over: Option<u64>,
    pub input: u64,
    pub output: u64,
}

/// The catalog's price, in micro-USD per million tokens. Never the user's own
/// override: that says what they pay, not what the provider asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceTerms {
    pub input: u64,
    pub output: u64,
    pub tiers: Vec<TierTerms>,
}

impl PriceTerms {
    fn of(price: &Price) -> Self {
        Self {
            input: price.input_micro_per_mtok,
            output: price.output_micro_per_mtok,
            tiers: price
                .tiers
                .iter()
                .map(|t| TierTerms {
                    up_to: t.up_to,
                    over: t.over,
                    input: t.input_micro_per_mtok,
                    output: t.output_micro_per_mtok,
                })
                .collect(),
        }
    }

    fn as_price(&self) -> Price {
        Price {
            input_micro_per_mtok: self.input,
            output_micro_per_mtok: self.output,
            tiers: self
                .tiers
                .iter()
                .map(|t| PriceTier {
                    up_to: t.up_to,
                    over: t.over,
                    input_micro_per_mtok: t.input,
                    output_micro_per_mtok: t.output,
                })
                .collect(),
            source: crate::spend::price::PriceSource::Curated,
            as_of: None,
        }
    }

    /// Whether any prompt size costs more here than at `agreed`, on input or
    /// output. A rate band starts at 0 or right after a tier's bound, in either
    /// price, so those sizes cover every band of both.
    pub fn higher_than(&self, agreed: &PriceTerms) -> bool {
        let (now, then) = (self.as_price(), agreed.as_price());
        let mut sizes = vec![0];
        for t in self.tiers.iter().chain(&agreed.tiers) {
            for bound in [t.up_to, t.over].into_iter().flatten() {
                sizes.push(bound.saturating_add(1));
            }
        }
        sizes.into_iter().any(|n| {
            let (a, b) = (now.rates_for(n), then.rates_for(n));
            a.0 > b.0 || a.1 > b.1
        })
    }
}

/// One model's terms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelTerms {
    pub model_id: String,
    /// It has a row in the catalog. A model from the user's own live list
    /// alone has none.
    pub curated: bool,
    pub retains: bool,
    pub trains: bool,
    /// None = unstated, or nothing is retained.
    pub retention_days: Option<u32>,
    /// The request options other than the output limit.
    pub options: Value,
    /// None = no readable catalog price.
    pub price: Option<PriceTerms>,
}

/// Longer retention, with unstated as the longest.
fn days_worse(now: Option<u32>, agreed: Option<u32>) -> bool {
    match (now, agreed) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(n), Some(a)) => n > a,
    }
}

impl ModelTerms {
    /// Whether a privacy term is worse than, or not comparable with, `agreed`.
    pub fn privacy_worse_than(&self, agreed: &ModelTerms) -> bool {
        (self.trains && !agreed.trains)
            || (self.retains
                && (!agreed.retains || days_worse(self.retention_days, agreed.retention_days)))
            || self.options != agreed.options
    }

    /// Whether the price rose. A price that was never known cannot rise; one
    /// that was known and is gone counts as higher.
    pub fn price_higher_than(&self, agreed: &ModelTerms) -> bool {
        match (&self.price, &agreed.price) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(now), Some(then)) => now.higher_than(then),
        }
    }

    pub fn can_cost(&self) -> bool {
        self.price.as_ref().is_none_or(|p| !p.as_price().is_free())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConsentDocument {
    pub version: String,
    /// The provider's asking terms (see PROVIDER_COLUMNS).
    pub provider: Value,
    /// Some non-retired catalog model existed.
    pub has_live_models: bool,
    pub model: ModelTerms,
    /// The Told fields. Never compared.
    pub info: Value,
}

impl ConsentDocument {
    /// The canonical text: serde_json's map is ordered by key.
    pub fn text(&self) -> String {
        serde_json::to_value(self)
            .map(|v| v.to_string())
            .unwrap_or_default()
    }

    pub fn hash(&self) -> String {
        hash_text(&self.text())
    }

    /// A stored text, only when it is the one `hash` was taken of and is of
    /// this version.
    pub fn read(text: Option<&str>, hash: &str) -> Option<Self> {
        let text = text?;
        if hash_text(text) != hash {
            return None;
        }
        serde_json::from_str::<Self>(text)
            .ok()
            .filter(|d| d.version == DOCUMENT_VERSION)
    }
}

pub fn hash_text(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn verification_str(v: VerificationStatus) -> &'static str {
    match v {
        VerificationStatus::Verified => "verified",
        VerificationStatus::Unverified => "unverified",
        VerificationStatus::Stale => "stale",
    }
}

fn without_keys(value: Option<&Value>, keys: &[&str]) -> Value {
    match value {
        Some(Value::Object(map)) => {
            let rest: Map<String, Value> = map
                .iter()
                .filter(|(k, _)| !keys.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if rest.is_empty() {
                Value::Null
            } else {
                Value::Object(rest)
            }
        }
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

pub(crate) fn provider_terms(p: &Provider) -> Value {
    let gate = |key: &str| p.documentation_gate.get(key).cloned().unwrap_or_default();
    json!({
        "id": p.id,
        "trains_on_data_by_default": p.trains_on_data_by_default,
        "retains_data": p.retains_data,
        "retention_days": p.retention_days,
        "is_anonymous": p.is_anonymous,
        "login_required": p.login_required,
        "jurisdiction": p.jurisdiction,
        "commitment_basis": p.privacy_commitment_basis.map(|b| match b {
            PrivacyCommitmentBasis::Contractual => "contractual",
            PrivacyCommitmentBasis::PolicyOnly => "policy_only",
        }),
        "verification_status": verification_str(p.verification_status),
        "risk_rating": p.risk_rating,
        "documentation_gate": {
            "model_overrides": gate("model_overrides"),
            "disclosures": gate("disclosures"),
            "jurisdiction": gate("jurisdiction"),
        },
        "routing": {
            "base_url_template": p.base_url_template,
            "extra_headers": p.extra_headers,
            "required_request_options": p.required_request_options,
            "api_dialect": p.api_dialect,
            "auth_scheme": p.auth_scheme,
            "models_path": p.models_path,
            "user_variables": p.user_variables,
            "credential_acquisition":
                without_keys(p.credential_acquisition.as_ref(), &CREDENTIAL_PAGE_KEYS),
        },
        "is_local": p.is_local,
        "provider_type": p.provider_type,
        "mode": match p.mode {
            ProviderMode::EmbeddedWeb => "embedded_web",
            ProviderMode::Api => "api",
            ProviderMode::Local => "local",
        },
        "guardian_level": p.privacy_guardian_default_level.map(|l| match l {
            PrivacyGuardianDefaultLevel::Low => "low",
            PrivacyGuardianDefaultLevel::Medium => "medium",
            PrivacyGuardianDefaultLevel::High => "high",
        }),
        "qr_internal_eligible": p.qr_internal_eligible,
    })
}

/// Whether a provider term is worse than, or not comparable with, what was
/// agreed. A term with a clear direction passes when it got better; every other
/// term must be equal. A term the agreed document does not hold counts as
/// different.
pub fn provider_worse(now: &Value, agreed: &Value) -> bool {
    let (Some(terms), Some(agreed)) = (now.as_object(), agreed.as_object()) else {
        return true;
    };
    if terms.len() != agreed.len() {
        return true;
    }
    terms.iter().any(|(key, a)| {
        let Some(b) = agreed.get(key) else {
            return true;
        };
        if a == b {
            return false;
        }
        match key.as_str() {
            "trains_on_data_by_default"
            | "retains_data"
            | "login_required"
            | "qr_internal_eligible" => a.as_bool() != Some(false),
            "is_anonymous" => a.as_bool() != Some(true),
            // The length means nothing once nothing is retained.
            "retention_days" if now.get("retains_data").and_then(Value::as_bool) == Some(false) => {
                false
            }
            "retention_days" => days_worse(
                a.as_u64().and_then(|n| u32::try_from(n).ok()),
                b.as_u64().and_then(|n| u32::try_from(n).ok()),
            ),
            "risk_rating" => !matches!((a.as_u64(), b.as_u64()), (Some(a), Some(b)) if a < b),
            "verification_status" => verification_rank(a) <= verification_rank(b),
            "commitment_basis" => basis_rank(a) <= basis_rank(b),
            _ => true,
        }
    })
}

fn verification_rank(v: &Value) -> u8 {
    match v.as_str() {
        Some("verified") => 2,
        Some("stale") => 1,
        _ => 0,
    }
}

/// Not assessed is the weakest.
fn basis_rank(v: &Value) -> u8 {
    match v.as_str() {
        Some("contractual") => 2,
        Some("policy_only") => 1,
        _ => 0,
    }
}

/// The catalog models of one provider, as the comparison needs them.
#[derive(Debug, Clone, Copy)]
pub struct CatalogRows<'a> {
    pub provider: &'a Provider,
    pub models: &'a [ProviderModel],
    /// Raw `pricing` text per model (exact price parsing needs the text).
    pub pricing_texts: &'a [(String, Option<String>)],
}

impl CatalogRows<'_> {
    fn has_live_models(&self) -> bool {
        self.models.iter().any(|m| m.status != ModelStatus::Retired)
    }

    /// `model`'s terms. It is curated when the catalog holds a row for it.
    pub fn model_terms(&self, model: &ProviderModel) -> ModelTerms {
        let effective = effective_attributes(self.provider, Some(model));
        let curated = self.models.iter().any(|m| m.model_id == model.model_id);
        let price = self
            .pricing_texts
            .iter()
            .find(|(id, _)| *id == model.model_id)
            .and_then(|(_, t)| t.as_deref())
            .and_then(|raw| parse_pricing(raw, None))
            .map(|p| PriceTerms::of(&p));
        ModelTerms {
            model_id: model.model_id.clone(),
            curated,
            retains: effective.retains_data,
            trains: effective.trains_on_data,
            retention_days: effective.retention_days.filter(|_| effective.retains_data),
            // A live model carries only the user's own output limit.
            options: without_keys(model.request_options.as_ref(), &LIMIT_KEYS),
            price,
        }
    }

    /// The document for one model, as a screen shows it and a consent stores it.
    pub fn document(&self, model: &ProviderModel) -> ConsentDocument {
        let p = self.provider;
        ConsentDocument {
            version: DOCUMENT_VERSION.to_owned(),
            provider: provider_terms(p),
            has_live_models: self.has_live_models(),
            model: self.model_terms(model),
            info: json!({
                "display_name": p.display_name,
                "user_privacy_summary": p.user_privacy_summary,
                "free_tier": p.free_tier,
                "plan_inclusion": p.plan_inclusion,
                "context_window_tokens": model.context_window_tokens,
                "output_limit": model.request_options.as_ref().and_then(|o| {
                    LIMIT_KEYS.iter().find_map(|k| o.get(*k).cloned())
                }),
                "retires_at": model.retires_at,
                "requires_paid": model.requires_paid,
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// The rule
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskReason {
    /// The stored agreement cannot be read (an older row has none).
    NoDocument,
    ProviderTerms,
    NoLiveModel,
    ModelRowGone,
    ModelPrivacy,
    /// A higher price for a model in use.
    PriceHigher,
    /// A new model with terms no agreed model had.
    NewModelTerms,
    /// A new model that can cost money after only free ones were agreed.
    NewModelCost,
}

impl AskReason {
    pub fn as_str(self) -> &'static str {
        match self {
            AskReason::NoDocument => "no_document",
            AskReason::ProviderTerms => "provider_terms",
            AskReason::NoLiveModel => "no_live_model",
            AskReason::ModelRowGone => "model_row_gone",
            AskReason::ModelPrivacy => "model_privacy",
            AskReason::PriceHigher => "price_higher",
            AskReason::NewModelTerms => "new_model_terms",
            AskReason::NewModelCost => "new_model_cost",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Covered,
    /// No live consent row.
    None,
    Ask(AskReason),
}

/// Decide whether the user's consent covers a model. Pure.
///
/// `agreements` are the provider's live (not revoked) consent rows, newest
/// first; `baseline` is what this model looked like when last agreed, chosen or
/// first used; `now` is the document of the model about to be used.
pub fn consent_covers(
    agreements: &[Agreement],
    baseline: Option<&ModelTerms>,
    now: &ConsentDocument,
) -> Verdict {
    let Some(latest) = agreements.first() else {
        return Verdict::None;
    };
    let read = |a: &Agreement| ConsentDocument::read(a.document.as_deref(), &a.attributes_hash);
    let Some(agreed) = read(latest) else {
        return Verdict::Ask(AskReason::NoDocument);
    };
    // Both sides are compared as read back from text.
    let Ok(now) = serde_json::from_str::<ConsentDocument>(&now.text()) else {
        return Verdict::Ask(AskReason::NoDocument);
    };

    if provider_worse(&now.provider, &agreed.provider) {
        return Verdict::Ask(AskReason::ProviderTerms);
    }
    if agreed.has_live_models && !now.has_live_models {
        return Verdict::Ask(AskReason::NoLiveModel);
    }

    let documents: Vec<ConsentDocument> = agreements.iter().filter_map(read).collect();
    let model_id = now.model.model_id.as_str();
    let own_agreed = documents
        .iter()
        .map(|d| &d.model)
        .find(|m| m.model_id == model_id);
    let had_row = baseline.is_some_and(|b| b.curated)
        || documents
            .iter()
            .any(|d| d.model.model_id == model_id && d.model.curated);
    if had_row && !now.model.curated {
        return Verdict::Ask(AskReason::ModelRowGone);
    }

    if let Some(seen) = baseline.or(own_agreed) {
        if now.model.privacy_worse_than(seen) {
            return Verdict::Ask(AskReason::ModelPrivacy);
        }
        if now.model.price_higher_than(seen) {
            return Verdict::Ask(AskReason::PriceHigher);
        }
        return Verdict::Covered;
    }

    if documents
        .iter()
        .all(|d| now.model.privacy_worse_than(&d.model))
    {
        return Verdict::Ask(AskReason::NewModelTerms);
    }
    if now.model.can_cost() && !documents.iter().any(|d| d.model.can_cost()) {
        return Verdict::Ask(AskReason::NewModelCost);
    }
    Verdict::Covered
}

#[cfg(test)]
#[path = "consent_terms_tests.rs"]
mod tests;
