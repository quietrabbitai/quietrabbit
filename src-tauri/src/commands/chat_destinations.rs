// src-tauri/src/commands/chat_destinations.rs
//
// items.id=742: one backend call that lists, for a Persona, every chat
// destination the Other chats region and the Send to menu can show: the
// Cloud Chat web providers, the hosted API providers (each with the model a
// new API conversation would use), and the local models. Each comes back with
// its availability (available, hidden because it is not set up, or blocked)
// and, unless it is available, one reason code and, where one exists, one fix
// code. Both surfaces read this, so they cannot disagree.
//
// Codes only, never prose: the wording is the frontend's (items.id=744, 746,
// 748), and the wording for a missing Privacy Filter is undecided, so that
// reason carries no fix code.
//
// Where each answer comes from (each is the rule the real path already uses,
// read here without writing anything):
//   - Web: the rail rule of commands::cloud_chat_pane (the two Cloud Chat
//     provider shapes, 'preferred' tier). Cloud Chat panes are not gated by a
//     Focus ceiling (decisions.id=680), and no web opt-in is stored by the
//     backend today, so every rail provider is available.
//   - API: an active hosted provider. No saved user-global key: hidden
//     (no_key). Then the first that applies, in this order: the model a new
//     conversation would use is retired or cannot run (model_selection), the
//     Persona's api-chat ceiling does not permit the provider (the send's own
//     check, commands::api_chat::prepare_send, without creating the settings
//     row: a Persona with no row is local_only, the row's default), the
//     Privacy Filter is not available (the send's step 4), a cost, token or
//     request limit for the provider, the Persona, the api-chat Focus or
//     everything is already used up (spend::gate's limit scoping; per-run
//     limits are left out, because a new conversation is a new run).
//   - Local: a local_model row the curators mark cloud_chat_visible. Not
//     installed: hidden (not_installed). Installed but switched off by the
//     user: hidden (disabled_by_user). Installed but no longer an active
//     catalog row: blocked (retired_model). Otherwise available.
//
// Order of the list: Local, then Web, then API, each by display name, the
// rail's grouping (Local, then Cloud).

use chrono::{DateTime, TimeZone, Utc};
use serde::Serialize;
use specta::Type;
use sqlx::SqliteConnection;
use tauri::State;

use crate::api_chat::API_CHAT_FOCUS_ID;
use crate::auth::registry::{key_hex, KeyRegistry};
use crate::conductor::model_selection::{resolve_hosted_model, ModelError};
use crate::conductor::tokens::ExternalAccess;
use crate::persistence::focus_provider_criteria_store::providers_permitted_by_ceiling;
use crate::persistence::focus_settings_store;
use crate::persistence::integration_keys_store::{self, QR_HOSTED_KEY_TYPE};
use crate::persistence::provider_spend_store::{
    self as spend_store, LimitMetric, LimitPeriod, SpendStoreError, UsageTotals,
};
use crate::persistence::provider_store::{self, ActivationStatus, Provider};

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DestinationKind {
    /// A Cloud Chat provider's own web page in a native pane.
    Web,
    /// A hosted API provider and model, answered in a QR-rendered transcript.
    Api,
    /// A model on QR's own sidecar.
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Available,
    /// Not set up: the rail does not list it.
    Hidden,
    Blocked,
}

/// Why a destination is hidden or blocked. One per destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DestinationReason {
    /// Hidden: a local model that is not installed.
    NotInstalled,
    /// Hidden: an installed local model the user switched off.
    DisabledByUser,
    /// Hidden: a hosted provider with no saved key.
    NoKey,
    /// Blocked: the model is marked retired (or, for a local model, its
    /// catalog row is no longer active).
    RetiredModel,
    /// Blocked: no model the provider can run (none selected and no default,
    /// an unknown model, an uncurated model with no output limit, or the
    /// selection could not be read).
    ModelUnavailable,
    /// Blocked: the Persona's ceiling for API Chat does not permit this provider.
    PersonaCeiling,
    /// Blocked: the Privacy Filter is not available. No fix code: the wording
    /// and the remedy are undecided.
    PrivacyFilterMissing,
    /// Blocked: a spend limit that governs this provider is used up.
    LimitReached,
}

/// What the user can do about a reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DestinationFix {
    InstallModel,
    EnableModel,
    AddKey,
    ChooseModel,
    RaiseCeiling,
    RaiseLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct ChatDestination {
    pub kind: DestinationKind,
    pub provider_id: String,
    /// The model for an API destination (the one a new conversation would
    /// bind), when one was found. None for Web and Local (the provider row is
    /// the model).
    pub model_id: Option<String>,
    pub display_name: String,
    pub availability: Availability,
    /// None exactly when `availability` is `available`.
    pub reason: Option<DestinationReason>,
    /// None when available, and for a reason with no fix.
    pub fix: Option<DestinationFix>,
}

// ---------------------------------------------------------------------------
// Pure decisions
// ---------------------------------------------------------------------------

fn fix_for(reason: DestinationReason) -> Option<DestinationFix> {
    match reason {
        DestinationReason::NotInstalled => Some(DestinationFix::InstallModel),
        DestinationReason::DisabledByUser => Some(DestinationFix::EnableModel),
        DestinationReason::NoKey => Some(DestinationFix::AddKey),
        DestinationReason::RetiredModel | DestinationReason::ModelUnavailable => {
            Some(DestinationFix::ChooseModel)
        }
        DestinationReason::PersonaCeiling => Some(DestinationFix::RaiseCeiling),
        DestinationReason::LimitReached => Some(DestinationFix::RaiseLimit),
        DestinationReason::PrivacyFilterMissing => None,
    }
}

fn hidden_or_blocked(reason: DestinationReason) -> Availability {
    match reason {
        DestinationReason::NotInstalled
        | DestinationReason::DisabledByUser
        | DestinationReason::NoKey => Availability::Hidden,
        _ => Availability::Blocked,
    }
}

fn destination(
    kind: DestinationKind,
    p: &Provider,
    model_id: Option<String>,
    reason: Option<DestinationReason>,
) -> ChatDestination {
    ChatDestination {
        kind,
        provider_id: p.id.clone(),
        model_id,
        display_name: p.display_name.clone(),
        availability: reason.map_or(Availability::Available, hidden_or_blocked),
        reason,
        fix: reason.and_then(fix_for),
    }
}

/// The Cloud Chat rail rule (cloud_chat_pane::is_rail_visible), repeated here
/// so the two cannot drift: a test below compares them on the seeded catalog.
fn is_web(p: &Provider) -> bool {
    matches!(
        p.provider_type.as_str(),
        "split_screen_web" | "external_service"
    ) && p.preference_tier == "preferred"
        && p.activation_status == ActivationStatus::Active
}

fn is_hosted(p: &Provider) -> bool {
    p.provider_type == "cloud_inference_api"
        && p.api_dialect.is_some()
        && p.activation_status == ActivationStatus::Active
}

fn local_reason(p: &Provider) -> Option<DestinationReason> {
    if !p.installed {
        Some(DestinationReason::NotInstalled)
    } else if p.qr_disabled_by_user {
        Some(DestinationReason::DisabledByUser)
    } else if p.activation_status != ActivationStatus::Active {
        Some(DestinationReason::RetiredModel)
    } else {
        None
    }
}

/// What the model resolution said about the model a new conversation uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApiModel {
    Runnable(String),
    Retired(String),
    Unavailable(Option<String>),
}

impl ApiModel {
    fn from_resolution(r: Result<String, ModelError>) -> Self {
        match r {
            Ok(id) => ApiModel::Runnable(id),
            Err(ModelError::Retired { model_id }) => ApiModel::Retired(model_id),
            Err(ModelError::Unavailable { model_id })
            | Err(ModelError::OutputLimitRequired { model_id }) => {
                ApiModel::Unavailable(Some(model_id))
            }
            Err(ModelError::NoModel) | Err(ModelError::Store) => ApiModel::Unavailable(None),
        }
    }

    fn model_id(&self) -> Option<String> {
        match self {
            ApiModel::Runnable(m) | ApiModel::Retired(m) => Some(m.clone()),
            ApiModel::Unavailable(m) => m.clone(),
        }
    }
}

/// Everything an API destination's answer depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApiFacts {
    pub has_key: bool,
    pub model: ApiModel,
    pub ceiling_permits: bool,
    pub privacy_filter: bool,
    pub limit_reached: bool,
}

/// The one reason for an API destination, in the order the module header
/// gives, or None when it is available.
pub(crate) fn api_reason(f: &ApiFacts) -> Option<DestinationReason> {
    if !f.has_key {
        return Some(DestinationReason::NoKey);
    }
    match f.model {
        ApiModel::Retired(_) => return Some(DestinationReason::RetiredModel),
        ApiModel::Unavailable(_) => return Some(DestinationReason::ModelUnavailable),
        ApiModel::Runnable(_) => {}
    }
    if !f.ceiling_permits {
        return Some(DestinationReason::PersonaCeiling);
    }
    if !f.privacy_filter {
        return Some(DestinationReason::PrivacyFilterMissing);
    }
    if f.limit_reached {
        return Some(DestinationReason::LimitReached);
    }
    None
}

fn spent_for(metric: LimitMetric, t: &UsageTotals) -> i64 {
    match metric {
        LimitMetric::CostUsd => t.cost_micros,
        LimitMetric::TokensIn => t.tokens_in,
        LimitMetric::TokensOut => t.tokens_out,
        LimitMetric::Requests => t.requests,
    }
}

/// Whether a limit that governs an api-chat call to `provider_id` for
/// `persona_id` is already used up: spent at or above the limit, so any call
/// (which adds at least one request, or a positive amount) is refused by the
/// gate. The limits and their scoping are the gate's own
/// (`applicable_limits_conn`, `spend::gate::filter_for`); per-run limits are
/// skipped, because a new conversation is a new run with nothing spent.
pub(crate) async fn limit_reached_conn<Tz: TimeZone>(
    conn: &mut SqliteConnection,
    provider_id: &str,
    persona_id: &str,
    tz: &Tz,
    now: DateTime<Utc>,
) -> Result<bool, SpendStoreError> {
    let rows = spend_store::applicable_limits_conn(
        conn,
        provider_id,
        Some(persona_id),
        Some(API_CHAT_FOCUS_ID),
    )
    .await?;
    for row in rows {
        if row.spec.period == LimitPeriod::Run {
            continue;
        }
        let since =
            spend_store::period_start(row.spec.period, now, tz).map(spend_store::ledger_timestamp);
        let filter = crate::spend::gate::filter_for(&row, None, since.as_deref());
        let spent = spend_store::usage_totals_conn(conn, &filter).await?;
        if spent_for(row.spec.metric, &spent) >= row.spec.limit_value {
            return Ok(true);
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// The listing
// ---------------------------------------------------------------------------

/// The whole list for one Persona. Reads only; creates no settings row.
/// `privacy_filter` is whether the Privacy Filter is available now (passed in
/// so tests can set it). A store that cannot be read is an error for the
/// whole call, never a quiet "available".
pub(crate) async fn list_destinations_inner<Tz: TimeZone>(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    persona_id: &str,
    key_hex_str: &str,
    privacy_filter: bool,
    tz: &Tz,
    now: DateTime<Utc>,
) -> Result<Vec<ChatDestination>, String> {
    let mut all = provider_store::list_all_providers(pool)
        .await
        .map_err(|e| e.to_string())?;
    all.sort_by(|a, b| a.display_name.cmp(&b.display_name).then(a.id.cmp(&b.id)));

    let mut out = Vec::new();
    for p in all
        .iter()
        .filter(|p| p.provider_type == "local_model" && p.cloud_chat_visible)
    {
        out.push(destination(
            DestinationKind::Local,
            p,
            None,
            local_reason(p),
        ));
    }
    for p in all.iter().filter(|p| is_web(p)) {
        out.push(destination(DestinationKind::Web, p, None, None));
    }

    let hosted: Vec<&Provider> = all.iter().filter(|p| is_hosted(p)).collect();
    if hosted.is_empty() {
        return Ok(out);
    }
    let keyed =
        integration_keys_store::active_key_provider_ids(user_id, key_hex_str, QR_HOSTED_KEY_TYPE)
            .await
            .map_err(|e| e.to_string())?;
    // A Persona with no api-chat row is at the row's default (local_only):
    // read, never created, here.
    let ceiling = focus_settings_store::get_focus_settings(pool, persona_id, API_CHAT_FOCUS_ID)
        .await
        .map_err(|e| e.to_string())?
        .map_or(ExternalAccess::LocalOnly, |s| s.max_permitted_tier);

    for p in hosted {
        let has_key = keyed.contains(&p.id);
        let facts = if has_key {
            let model = ApiModel::from_resolution(
                resolve_hosted_model(
                    pool,
                    user_id,
                    key_hex_str,
                    Some(persona_id),
                    Some(API_CHAT_FOCUS_ID),
                    &p.id,
                )
                .await
                .map(|m| m.model.model_id),
            );
            let limit_reached = {
                let mut conn = spend_store::open(user_id, key_hex_str)
                    .await
                    .map_err(|e| e.to_string())?;
                limit_reached_conn(&mut conn, &p.id, persona_id, tz, now)
                    .await
                    .map_err(|e| e.to_string())?
            };
            ApiFacts {
                has_key,
                model,
                ceiling_permits: !providers_permitted_by_ceiling(vec![p.clone()], ceiling)
                    .is_empty(),
                privacy_filter,
                limit_reached,
            }
        } else {
            ApiFacts {
                has_key,
                model: ApiModel::Unavailable(None),
                ceiling_permits: false,
                privacy_filter,
                limit_reached: false,
            }
        };
        out.push(destination(
            DestinationKind::Api,
            p,
            facts.model.model_id(),
            api_reason(&facts),
        ));
    }
    Ok(out)
}

#[tauri::command]
#[specta::specta]
pub async fn list_chat_destinations(
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<ChatDestination>, String> {
    // items.id=638: the account comes from the session, never from the webview,
    // and the Persona must be one of its own.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    crate::auth::session::require_persona_of(&pool, &user_id, &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;
    let privacy_filter =
        crate::conductor::privacy::privacy_filter::is_available_off_executor().await;
    list_destinations_inner(
        &pool,
        &user_id,
        &persona_id,
        &key_hex_str,
        privacy_filter,
        &chrono::Local,
        Utc::now(),
    )
    .await
}

#[cfg(test)]
#[path = "chat_destinations_tests.rs"]
mod tests;
