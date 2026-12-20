// src-tauri/src/persistence/provider_store.rs
//
// providers CRUD for shared.db (unencrypted) -- items.id=427/428
// (PROVIDER_REGISTRY_AND_TIER_MODEL_SPEC.md Part 2), generalizing
// tier3_providers (items.id=202) into a flag-based table spanning every
// tier. shared_013.sql carries tier3_providers' 4 real seeded rows across
// and drops the old table -- this module is fully repointed at the new
// shape, not a parallel path. See shared_013.sql's own providers header
// for full column-by-column rationale; not re-derived here.
//
// CORE DESIGN RULE (Part 1): no tier column exists here and none should be
// added back. Eligibility/routing reads a decided flag column instead
// (is_local, is_anonymous, retains_data, trains_on_data_by_default,
// qr_internal_eligible, risk_rating, privacy_guardian_default_level).
// Tier labels are a display-layer-only concern computed from provider_type
// by callers that need one (e.g. commands::cloud_chat_pane::lane_str) -- never
// read back into this module or into any decision logic.
//
// One documented exception to "never branch on provider_type": the Step 1
// recommendation engine (items.id=607) selects hosted candidates by
// qr_recommended = 1 AND provider_type = 'cloud_inference_api' -- the
// per-type recommendation-slot design recorded in shared_016.sql's header
// (items.id=465), where qr_recommended is only meaningful jointly with
// provider_type. Local candidates are selected by is_local = 1.
//
// Backs TIER3_ACCESS_MODEL.md's selector screen (State 3, decisions.id=681)
// -- list_active_providers() is that screen's primary read path.
//
// QUERY STYLE: runtime sqlx::query() only -- no query!() macros, matching
// every other store in this module (persona_store.rs, focus_settings_store.rs).
// shared.db is unencrypted -- no PRAGMA key required.
//
// CONNECTION MODEL: pooled (items.id=483), matching persona_store.rs --
// callers pass a &sqlx::SqlitePool in; every fn here does pool.acquire().
//
// WRITE ACCESS: this module provides full CRUD (create/update/deactivate),
// but per decisions.id=710(b) the curated list is release-bundled, not
// user-editable at runtime -- no IPC command surface exposes these writes
// to the frontend. Writes are for release-time seeding (a future seed
// script/migration) and any future Chat-PM-directed catalog maintenance,
// not end-user action. Flagged here so a future reader doesn't assume a
// missing write-path IPC command is an oversight.
//
// EXCEPTION (items.id=436, shared_024.sql): set_local_model_installed/
// set_local_model_uninstalled/set_local_model_disabled ARE reachable from
// IPC (commands::model_install) -- a narrow, deliberate carve-out. They
// touch only installed/qr_disabled_by_user/local_model_digest/installed_at
// on provider_type='local_model' rows; every other column on those rows
// (hardware_requirement, risk_rating, local_model_tag, etc.) stays
// curator-owned and still has no write path, same as every other row.

use sqlx::Row;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum ProviderStoreError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Provider '{0}' already exists")]
    AlreadyExists(String),
    #[error("Provider '{0}' not found")]
    NotFound(String),
    #[error("Validation error: {0}")]
    Validation(String),
}

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

/// mode: 'local' added for items.id=427 -- 'api' remains reserved per
/// shared_001.sql's original tier3_providers header (see shared_013.sql for
/// the carry-forward note); no Api-specific fields exist yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderMode {
    EmbeddedWeb,
    Api,
    Local,
}

impl ProviderMode {
    fn as_str(self) -> &'static str {
        match self {
            ProviderMode::EmbeddedWeb => "embedded_web",
            ProviderMode::Api => "api",
            ProviderMode::Local => "local",
        }
    }

    fn from_str(s: &str) -> Result<Self, ProviderStoreError> {
        match s {
            "embedded_web" => Ok(ProviderMode::EmbeddedWeb),
            "api" => Ok(ProviderMode::Api),
            "local" => Ok(ProviderMode::Local),
            other => Err(ProviderStoreError::Validation(format!(
                "mode must be 'embedded_web', 'api', or 'local', got '{other}' -- schema \
                 CHECK should have rejected this at write time."
            ))),
        }
    }
}

/// activation_status: 'active' | 'deprecated' only -- deliberately no
/// richer state machine, per shared_001.sql's original tier3_providers
/// header (decisions.id=710(b): release-bundled, not runtime-activated).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActivationStatus {
    Active,
    Deprecated,
}

impl ActivationStatus {
    fn as_str(self) -> &'static str {
        match self {
            ActivationStatus::Active => "active",
            ActivationStatus::Deprecated => "deprecated",
        }
    }

    fn from_str(s: &str) -> Result<Self, ProviderStoreError> {
        match s {
            "active" => Ok(ActivationStatus::Active),
            "deprecated" => Ok(ActivationStatus::Deprecated),
            other => Err(ProviderStoreError::Validation(format!(
                "activation_status must be 'active' or 'deprecated', got '{other}' \
                 -- schema CHECK should have rejected this at write time."
            ))),
        }
    }
}

/// privacy_guardian_default_level: deliberately parallel to ReviewTier's
/// own three values (conductor/privacy/types.rs), same reasoning
/// risk_rating already established (shared_012.sql).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum PrivacyGuardianDefaultLevel {
    Low,
    Medium,
    High,
}

impl PrivacyGuardianDefaultLevel {
    fn as_str(self) -> &'static str {
        match self {
            PrivacyGuardianDefaultLevel::Low => "low",
            PrivacyGuardianDefaultLevel::Medium => "medium",
            PrivacyGuardianDefaultLevel::High => "high",
        }
    }

    fn from_str(s: &str) -> Result<Self, ProviderStoreError> {
        match s {
            "low" => Ok(PrivacyGuardianDefaultLevel::Low),
            "medium" => Ok(PrivacyGuardianDefaultLevel::Medium),
            "high" => Ok(PrivacyGuardianDefaultLevel::High),
            other => Err(ProviderStoreError::Validation(format!(
                "privacy_guardian_default_level must be 'low', 'medium', or 'high', got '{other}' \
                 -- schema CHECK should have rejected this at write time."
            ))),
        }
    }
}

/// items.id=465 (shared_016.sql): whether a provider's privacy posture is
/// backed by contractual language (DPA/Services Agreement) or is merely
/// descriptive policy prose with no contractual commitment. Human-curated
/// only, same as privacy_guardian_default_level -- never derived from
/// documentation_gate's freeform research text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyCommitmentBasis {
    Contractual,
    PolicyOnly,
}

impl PrivacyCommitmentBasis {
    fn as_str(self) -> &'static str {
        match self {
            PrivacyCommitmentBasis::Contractual => "contractual",
            PrivacyCommitmentBasis::PolicyOnly => "policy_only",
        }
    }

    fn from_str(s: &str) -> Result<Self, ProviderStoreError> {
        match s {
            "contractual" => Ok(PrivacyCommitmentBasis::Contractual),
            "policy_only" => Ok(PrivacyCommitmentBasis::PolicyOnly),
            other => Err(ProviderStoreError::Validation(format!(
                "privacy_commitment_basis must be 'contractual' or 'policy_only', got '{other}' \
                 -- schema CHECK should have rejected this at write time."
            ))),
        }
    }
}

/// items.id=708 (shared_026.sql): whether a provider row's curated
/// attributes have been verified against primary sources. Human-curated
/// only, same as privacy_commitment_basis. DEFAULT 'unverified' at the
/// schema level -- unverified providers get the strongest warning
/// (decisions.id=875, Part 8d).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Verified,
    Unverified,
    Stale,
}

impl VerificationStatus {
    fn from_str(s: &str) -> Result<Self, ProviderStoreError> {
        match s {
            "verified" => Ok(VerificationStatus::Verified),
            "unverified" => Ok(VerificationStatus::Unverified),
            "stale" => Ok(VerificationStatus::Stale),
            other => Err(ProviderStoreError::Validation(format!(
                "verification_status must be 'verified', 'unverified', or 'stale', got \
                 '{other}' -- schema CHECK should have rejected this at write time."
            ))),
        }
    }
}

/// items.id=708 (shared_026.sql): lifecycle of a provider_models row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelStatus {
    Active,
    Deprecated,
    Retired,
}

impl ModelStatus {
    fn from_str(s: &str) -> Result<Self, ProviderStoreError> {
        match s {
            "active" => Ok(ModelStatus::Active),
            "deprecated" => Ok(ModelStatus::Deprecated),
            "retired" => Ok(ModelStatus::Retired),
            other => Err(ProviderStoreError::Validation(format!(
                "provider_models.status must be 'active', 'deprecated', or 'retired', got \
                 '{other}' -- schema CHECK should have rejected this at write time."
            ))),
        }
    }
}

/// Parse an optional JSON TEXT column. A malformed value is logged and
/// dropped, matching how hardware_requirement and performance_profile are
/// read (the schema's json_valid CHECK makes this unreachable for rows
/// written after shared_026.sql).
fn parse_optional_json(
    raw: Option<String>,
    owner: &str,
    column: &str,
) -> Option<serde_json::Value> {
    raw.and_then(|raw| {
        serde_json::from_str(&raw)
            .map_err(|e| {
                log::warn!("{owner} {column} failed to parse as JSON, dropping: {e}");
            })
            .ok()
    })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Provider {
    pub id: String,
    pub display_name: String,
    /// Open vocabulary, no CHECK -- mechanical integration shape
    /// ('local_model' | 'cloud_inference_api' | 'split_screen_web' |
    /// 'external_service'), not a classification. Never branched on for
    /// eligibility -- only display grouping (see commands::cloud_chat_pane).
    pub provider_type: String,
    pub mode: ProviderMode,
    pub launch_url: Option<String>,
    pub activation_status: ActivationStatus,
    /// Stored as JSON TEXT in DB. Default is empty object {}. Holds
    /// decisions.id=710(a)'s documentation-gate fields (ToS/retention
    /// citation, jurisdiction, contradictory-report notes) -- also this
    /// provider's selector-card retention-posture display source, per
    /// shared_001.sql's original CARD DISPLAY note.
    pub documentation_gate: serde_json::Value,
    /// Consumer-facing plain-language privacy summary (JSON) -- this
    /// provider's own "what this means for you" explainer content, distinct
    /// from documentation_gate's compliance/audit-trail research framing.
    /// NULL until curated.
    pub user_privacy_summary: Option<serde_json::Value>,
    pub last_reviewed_at: Option<String>,
    pub review_trigger_note: Option<String>,
    pub created_at: String,
    /// Runs on the user's own hardware. Decided at curation time, never
    /// derived from provider_type.
    pub is_local: bool,
    /// No login, no persistent identity.
    pub is_anonymous: bool,
    /// Reviewed yes/no -- not a formula over documentation_gate's
    /// retention-summary prose.
    pub retains_data: bool,
    /// The specific, high-stakes fact behind the OpenAI/Gemini
    /// documentation_gate caveats.
    pub trains_on_data_by_default: bool,
    pub login_required: bool,
    /// Part 3b's floor mechanism. Defaults false -- a provider must be
    /// explicitly marked eligible for QR-internal operations (Privacy
    /// Guardian's own evaluation, document ingestion/extraction).
    pub qr_internal_eligible: bool,
    pub privacy_guardian_default_level: Option<PrivacyGuardianDefaultLevel>,
    /// items.id=406 (decisions.id=753): live per-provider destination risk
    /// rating driving Privacy Guardian routing -- 1=Low, 2=Medium, 3=High.
    /// Deliberately its own column, not folded into documentation_gate's
    /// freeform display JSON -- see shared_012.sql's header for why.
    pub risk_rating: u8,
    /// qr_local/qr_hosted rows only. Min RAM/VRAM class, expected tokens/sec on a
    /// reference hardware class -- objectively measurable, so JSON is an
    /// acceptable escape hatch here unlike the flag columns above.
    pub hardware_requirement: Option<serde_json::Value>,
    /// items.id=465 (shared_016.sql): whether QR itself recommends this
    /// provider, interpreted jointly with provider_type -- one
    /// recommendation slot per provider_type (cloud_inference_api /
    /// split_screen_web / external_service), NOT a cross-slot rankable
    /// field. DEFAULT false -- same unmarked-is-excluded convention as
    /// qr_internal_eligible.
    pub qr_recommended: bool,
    /// items.id=465 (shared_016.sql): human-curated only, NULL until
    /// assessed -- never derived from documentation_gate's freeform prose.
    pub privacy_commitment_basis: Option<PrivacyCommitmentBasis>,
    /// items.id=465 (shared_016.sql): throughput/latency class (JSON,
    /// nullable), decoupled from hardware_requirement -- any provider row
    /// can carry a performance_profile regardless of install footprint.
    pub performance_profile: Option<serde_json::Value>,
    /// items.id=347/486-adjacent (shared_018.sql): QR's own curation
    /// judgment -- 'preferred' (recommended, shown by default) vs.
    /// 'supported' (vetted and usable, but hidden from the Cloud Chat
    /// selector unless a user specifically requests it -- that reveal
    /// mechanism is deferred to a future onboarding/settings design
    /// session, not built yet). Open vocabulary, no CHECK, same precedent
    /// as provider_type. DEFAULT 'supported' at the schema level.
    pub preference_tier: String,
    /// items.id=436 (shared_024.sql): true once this local model's weights
    /// have actually been pulled. Distinct from the catalog entry existing
    /// at all -- a curated model can be listed here with `installed: false`.
    /// Mutated only by set_local_model_installed/set_local_model_uninstalled
    /// (the install and delete paths, and the startup reconciliation of
    /// items.id=598 in providers::local_model_reconcile).
    pub installed: bool,
    /// items.id=436 (shared_024.sql): "keep the files, stop QR routing to
    /// this model" -- distinct from deletion, which removes the weights
    /// and flips `installed` back to false instead. Mutated only by
    /// set_local_model_disabled.
    pub qr_disabled_by_user: bool,
    /// items.id=436 (shared_024.sql): local_model rows only -- the literal
    /// string Ollama's API expects (e.g. "llama3.2:3b"). Curator-set at
    /// creation, like hardware_requirement; never mutated by the install
    /// mechanism.
    pub local_model_tag: Option<String>,
    /// items.id=436 (shared_024.sql): Ollama's digest for the currently
    /// installed weights. None until a successful install; cleared on
    /// uninstall. Bug-report/support tracing, not read by any routing logic.
    pub local_model_digest: Option<String>,
    /// items.id=436 (shared_024.sql): RFC3339 UTC timestamp of the last
    /// successful install. None until installed; cleared on uninstall.
    pub installed_at: Option<String>,
    /// items.id=436 (shared_024.sql): sibling flag to qr_internal_eligible
    /// -- this model may be used to fulfill Focus execution. Curator-set,
    /// same unmarked-is-excluded convention.
    pub focus_eligible: bool,
    /// items.id=436 (shared_024.sql): sibling flag to qr_internal_eligible
    /// -- this model appears as a selectable option in the Cloud Chat
    /// provider picker. Curator-set, same unmarked-is-excluded convention.
    pub cloud_chat_visible: bool,
    /// items.id=607 (shared_025.sql, decisions.id=854): curated preference
    /// order for the Step 1 recommendation engine -- lower = more preferred,
    /// None = no stated order. Compared only between candidates of the same
    /// kind, never across kinds. Curator-owned: seeded by migration, not
    /// part of NewProvider (create_provider leaves it NULL).
    pub qr_recommendation_rank: Option<u32>,
    /// items.id=708 (shared_026.sql, decisions.id=875, Part 8c): wire format
    /// of a hosted provider's API, named by protocol (open vocabulary,
    /// validated by the client in items.id=709). All fields from here down
    /// are curator-owned and seeded by migration, like qr_recommendation_rank:
    /// not part of NewProvider.
    pub api_dialect: Option<String>,
    /// Base URL, possibly with {user_variable} placeholders.
    pub base_url_template: Option<String>,
    pub auth_scheme: Option<String>,
    pub extra_headers: Option<serde_json::Value>,
    /// Path of the provider's live model list, relative to the base URL.
    pub models_path: Option<String>,
    pub user_variables: Option<serde_json::Value>,
    /// Free-tier availability and limits, with as-of date and source link.
    pub free_tier: Option<serde_json::Value>,
    /// JSON list of the plans that include API use.
    pub plan_inclusion: Option<serde_json::Value>,
    /// None = the retention period is unstated.
    pub retention_days: Option<u32>,
    pub jurisdiction: Option<String>,
    pub verification_status: VerificationStatus,
    pub credential_acquisition: Option<serde_json::Value>,
    pub spend_limit_url: Option<String>,
    pub logo_key: Option<String>,
    /// items.id=711 (shared_029.sql): a JSON object merged OVER every model
    /// row's request_options on each call (a conflicting model row makes the
    /// call Misconfigured). Holds options that must ride on every request to
    /// the provider, such as a data-collection restriction, so a model with
    /// no curated row gets them too.
    pub required_request_options: Option<serde_json::Value>,
}

/// Input to create_provider(). A plain struct rather than 15+ positional
/// arguments -- the prior 7-argument signature already carried
/// #[allow(clippy::too_many_arguments)]; adding Part 2's 8 new decided-flag
/// columns on top of that would make positional bool/string arguments a
/// real transposition hazard, not just a style concern.
pub struct NewProvider<'a> {
    pub id: &'a str,
    pub display_name: &'a str,
    pub provider_type: &'a str,
    pub mode: ProviderMode,
    pub launch_url: Option<&'a str>,
    pub login_required: bool,
    pub is_local: bool,
    pub is_anonymous: bool,
    pub retains_data: bool,
    pub trains_on_data_by_default: bool,
    pub qr_internal_eligible: bool,
    /// items.id=603 (decisions.id=851): required, not Option -- no
    /// rail-visible provider may lack a level (there is no "unrated"
    /// state), and create_provider is the only Rust insert path.
    pub privacy_guardian_default_level: PrivacyGuardianDefaultLevel,
    pub risk_rating: u8,
    pub hardware_requirement: Option<serde_json::Value>,
    pub documentation_gate: &'a serde_json::Value,
    /// items.id=465: defaults false/None at every existing call site
    /// (release-time seeding still curates these via a migration's own
    /// UPDATE, not through create_provider -- same precedent shared_014.sql
    /// already set for qr_internal_eligible).
    pub qr_recommended: bool,
    pub privacy_commitment_basis: Option<PrivacyCommitmentBasis>,
    pub performance_profile: Option<serde_json::Value>,
    /// items.id=436: local_model rows only. See Provider::local_model_tag.
    pub local_model_tag: Option<&'a str>,
    /// items.id=436: see Provider::focus_eligible.
    pub focus_eligible: bool,
    /// items.id=436: see Provider::cloud_chat_visible.
    pub cloud_chat_visible: bool,
}

// ---------------------------------------------------------------------------
// DB opener (shared.db — unencrypted)
// ---------------------------------------------------------------------------

const SELECT_COLUMNS: &str = "id, display_name, provider_type, mode, launch_url,
                activation_status, documentation_gate, last_reviewed_at,
                review_trigger_note, created_at, is_local, is_anonymous,
                retains_data, trains_on_data_by_default, login_required,
                qr_internal_eligible, privacy_guardian_default_level,
                risk_rating, hardware_requirement, user_privacy_summary,
                qr_recommended, privacy_commitment_basis, performance_profile,
                preference_tier, installed, qr_disabled_by_user,
                local_model_tag, local_model_digest, installed_at,
                focus_eligible, cloud_chat_visible, qr_recommendation_rank,
                api_dialect, base_url_template, auth_scheme, extra_headers,
                models_path, user_variables, free_tier, plan_inclusion,
                retention_days, jurisdiction, verification_status,
                credential_acquisition, spend_limit_url, logo_key,
                required_request_options";

// ---------------------------------------------------------------------------
// Row extraction
// ---------------------------------------------------------------------------

fn row_to_provider(row: &sqlx::sqlite::SqliteRow) -> Result<Provider, ProviderStoreError> {
    let id: String = row.try_get("id").map_err(ProviderStoreError::Database)?;
    let mode_raw: String = row.try_get("mode").map_err(ProviderStoreError::Database)?;
    let login_required_raw: i64 = row
        .try_get("login_required")
        .map_err(ProviderStoreError::Database)?;
    let activation_status_raw: String = row
        .try_get("activation_status")
        .map_err(ProviderStoreError::Database)?;
    let doc_gate_raw: String = row
        .try_get("documentation_gate")
        .map_err(ProviderStoreError::Database)?;
    let is_local_raw: i64 = row
        .try_get("is_local")
        .map_err(ProviderStoreError::Database)?;
    let is_anonymous_raw: i64 = row
        .try_get("is_anonymous")
        .map_err(ProviderStoreError::Database)?;
    let retains_data_raw: i64 = row
        .try_get("retains_data")
        .map_err(ProviderStoreError::Database)?;
    let trains_raw: i64 = row
        .try_get("trains_on_data_by_default")
        .map_err(ProviderStoreError::Database)?;
    let qr_internal_raw: i64 = row
        .try_get("qr_internal_eligible")
        .map_err(ProviderStoreError::Database)?;
    let pg_level_raw: Option<String> = row
        .try_get("privacy_guardian_default_level")
        .map_err(ProviderStoreError::Database)?;
    let hardware_req_raw: Option<String> = row
        .try_get("hardware_requirement")
        .map_err(ProviderStoreError::Database)?;
    let user_privacy_summary_raw: Option<String> = row
        .try_get("user_privacy_summary")
        .map_err(ProviderStoreError::Database)?;
    let qr_recommended_raw: i64 = row
        .try_get("qr_recommended")
        .map_err(ProviderStoreError::Database)?;
    let privacy_commitment_basis_raw: Option<String> = row
        .try_get("privacy_commitment_basis")
        .map_err(ProviderStoreError::Database)?;
    let performance_profile_raw: Option<String> = row
        .try_get("performance_profile")
        .map_err(ProviderStoreError::Database)?;
    let preference_tier: String = row
        .try_get("preference_tier")
        .map_err(ProviderStoreError::Database)?;
    let installed_raw: i64 = row
        .try_get("installed")
        .map_err(ProviderStoreError::Database)?;
    let qr_disabled_by_user_raw: i64 = row
        .try_get("qr_disabled_by_user")
        .map_err(ProviderStoreError::Database)?;
    let local_model_tag: Option<String> = row
        .try_get("local_model_tag")
        .map_err(ProviderStoreError::Database)?;
    let local_model_digest: Option<String> = row
        .try_get("local_model_digest")
        .map_err(ProviderStoreError::Database)?;
    let installed_at: Option<String> = row
        .try_get("installed_at")
        .map_err(ProviderStoreError::Database)?;
    let focus_eligible_raw: i64 = row
        .try_get("focus_eligible")
        .map_err(ProviderStoreError::Database)?;
    let cloud_chat_visible_raw: i64 = row
        .try_get("cloud_chat_visible")
        .map_err(ProviderStoreError::Database)?;

    let documentation_gate: serde_json::Value =
        serde_json::from_str(&doc_gate_raw).unwrap_or_else(|e| {
            log::warn!(
                "provider '{id}' documentation_gate failed to parse as JSON, \
                 defaulting to empty object: {e}"
            );
            serde_json::Value::Object(serde_json::Map::new())
        });

    let hardware_requirement = hardware_req_raw.and_then(|raw| {
        serde_json::from_str(&raw)
            .map_err(|e| {
                log::warn!(
                    "provider '{id}' hardware_requirement failed to parse as JSON, \
                     dropping: {e}"
                );
            })
            .ok()
    });

    let privacy_guardian_default_level = pg_level_raw
        .as_deref()
        .map(PrivacyGuardianDefaultLevel::from_str)
        .transpose()?;

    let user_privacy_summary = user_privacy_summary_raw.and_then(|raw| {
        serde_json::from_str(&raw)
            .map_err(|e| {
                log::warn!(
                    "provider '{id}' user_privacy_summary failed to parse as JSON, \
                     dropping: {e}"
                );
            })
            .ok()
    });

    let privacy_commitment_basis = privacy_commitment_basis_raw
        .as_deref()
        .map(PrivacyCommitmentBasis::from_str)
        .transpose()?;

    let performance_profile = performance_profile_raw.and_then(|raw| {
        serde_json::from_str(&raw)
            .map_err(|e| {
                log::warn!(
                    "provider '{id}' performance_profile failed to parse as JSON, \
                     dropping: {e}"
                );
            })
            .ok()
    });

    let extra_headers = parse_optional_json(
        row.try_get("extra_headers")
            .map_err(ProviderStoreError::Database)?,
        &format!("provider '{id}'"),
        "extra_headers",
    );
    let user_variables = parse_optional_json(
        row.try_get("user_variables")
            .map_err(ProviderStoreError::Database)?,
        &format!("provider '{id}'"),
        "user_variables",
    );
    let free_tier = parse_optional_json(
        row.try_get("free_tier")
            .map_err(ProviderStoreError::Database)?,
        &format!("provider '{id}'"),
        "free_tier",
    );
    let plan_inclusion = parse_optional_json(
        row.try_get("plan_inclusion")
            .map_err(ProviderStoreError::Database)?,
        &format!("provider '{id}'"),
        "plan_inclusion",
    );
    let credential_acquisition = parse_optional_json(
        row.try_get("credential_acquisition")
            .map_err(ProviderStoreError::Database)?,
        &format!("provider '{id}'"),
        "credential_acquisition",
    );
    let required_request_options = parse_optional_json(
        row.try_get("required_request_options")
            .map_err(ProviderStoreError::Database)?,
        &format!("provider '{id}'"),
        "required_request_options",
    );
    let verification_status_raw: String = row
        .try_get("verification_status")
        .map_err(ProviderStoreError::Database)?;

    Ok(Provider {
        id,
        display_name: row
            .try_get("display_name")
            .map_err(ProviderStoreError::Database)?,
        provider_type: row
            .try_get("provider_type")
            .map_err(ProviderStoreError::Database)?,
        mode: ProviderMode::from_str(&mode_raw)?,
        launch_url: row
            .try_get("launch_url")
            .map_err(ProviderStoreError::Database)?,
        activation_status: ActivationStatus::from_str(&activation_status_raw)?,
        documentation_gate,
        user_privacy_summary,
        last_reviewed_at: row
            .try_get("last_reviewed_at")
            .map_err(ProviderStoreError::Database)?,
        review_trigger_note: row
            .try_get("review_trigger_note")
            .map_err(ProviderStoreError::Database)?,
        created_at: row
            .try_get("created_at")
            .map_err(ProviderStoreError::Database)?,
        is_local: is_local_raw != 0,
        is_anonymous: is_anonymous_raw != 0,
        retains_data: retains_data_raw != 0,
        trains_on_data_by_default: trains_raw != 0,
        login_required: login_required_raw != 0,
        qr_internal_eligible: qr_internal_raw != 0,
        privacy_guardian_default_level,
        risk_rating: {
            let raw: i64 = row
                .try_get("risk_rating")
                .map_err(ProviderStoreError::Database)?;
            raw as u8
        },
        hardware_requirement,
        qr_recommended: qr_recommended_raw != 0,
        privacy_commitment_basis,
        performance_profile,
        preference_tier,
        installed: installed_raw != 0,
        qr_disabled_by_user: qr_disabled_by_user_raw != 0,
        local_model_tag,
        local_model_digest,
        installed_at,
        focus_eligible: focus_eligible_raw != 0,
        cloud_chat_visible: cloud_chat_visible_raw != 0,
        qr_recommendation_rank: row
            .try_get::<Option<i64>, _>("qr_recommendation_rank")
            .map_err(ProviderStoreError::Database)?
            .and_then(|v| u32::try_from(v).ok()),
        api_dialect: row
            .try_get("api_dialect")
            .map_err(ProviderStoreError::Database)?,
        base_url_template: row
            .try_get("base_url_template")
            .map_err(ProviderStoreError::Database)?,
        auth_scheme: row
            .try_get("auth_scheme")
            .map_err(ProviderStoreError::Database)?,
        extra_headers,
        models_path: row
            .try_get("models_path")
            .map_err(ProviderStoreError::Database)?,
        user_variables,
        free_tier,
        plan_inclusion,
        retention_days: row
            .try_get::<Option<i64>, _>("retention_days")
            .map_err(ProviderStoreError::Database)?
            .and_then(|v| u32::try_from(v).ok()),
        jurisdiction: row
            .try_get("jurisdiction")
            .map_err(ProviderStoreError::Database)?,
        verification_status: VerificationStatus::from_str(&verification_status_raw)?,
        credential_acquisition,
        spend_limit_url: row
            .try_get("spend_limit_url")
            .map_err(ProviderStoreError::Database)?,
        logo_key: row
            .try_get("logo_key")
            .map_err(ProviderStoreError::Database)?,
        required_request_options,
    })
}

// ---------------------------------------------------------------------------
// Constraint error classifier
// ---------------------------------------------------------------------------

/// Mirrors persona_store.rs's classify_constraint_error: same numeric-code
/// and message-substring double-check rationale, for sqlx-version and
/// SQLite-build portability. Not re-derived here.
fn classify_constraint_error(provider_id: &str, e: sqlx::Error) -> ProviderStoreError {
    if let Some(db_err) = e.as_database_error() {
        let code = db_err.code().unwrap_or_default();
        let msg = db_err.message().to_lowercase();
        let is_unique = matches!(code.as_ref(), "19" | "1555" | "2067")
            || msg.contains("unique constraint failed");
        if is_unique {
            return ProviderStoreError::AlreadyExists(provider_id.to_owned());
        }
    }
    ProviderStoreError::Database(e)
}

// ---------------------------------------------------------------------------
// Read operations
// ---------------------------------------------------------------------------

/// Fetch a provider by ID. Returns None if not found. No activation_status
/// filter -- callers wanting only 'active' rows should use
/// list_active_providers() or filter explicitly; this is the raw lookup.
pub async fn get_provider(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
) -> Result<Option<Provider>, ProviderStoreError> {
    let mut conn = pool.acquire().await?;
    get_provider_conn(&mut conn, provider_id).await
}

/// `get_provider` on a caller-held connection, so a caller inside a
/// transaction reads its own uncommitted writes (items.id=713: the catalog
/// preview applies an update, reads the result and rolls it back).
pub(crate) async fn get_provider_conn(
    conn: &mut sqlx::SqliteConnection,
    provider_id: &str,
) -> Result<Option<Provider>, ProviderStoreError> {
    let sql = format!("SELECT {SELECT_COLUMNS} FROM providers WHERE id = ?");
    let row = sqlx::query(&sql)
        .bind(provider_id)
        .fetch_optional(&mut *conn)
        .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(row_to_provider(&r)?)),
    }
}

/// The declared login hosts of one provider row, as stored: raw JSON text
/// (items.id=873, decisions.id=934 addendum 2). The pane's navigation scope
/// (cloud_chat_gpu_pane/nav_hosts.rs) parses it and fails open on anything that is
/// not an array of plain host strings. Read apart from `Provider` so the many
/// `Provider` literals stay untouched and the signed catalog, which fingerprints
/// every other column, treats the column as release-only. None when the row does
/// not exist.
pub async fn get_login_hosts_conn(
    conn: &mut sqlx::SqliteConnection,
    provider_id: &str,
) -> Result<Option<String>, ProviderStoreError> {
    let row = sqlx::query("SELECT login_hosts FROM providers WHERE id = ?")
        .bind(provider_id)
        .fetch_optional(&mut *conn)
        .await?;
    match row {
        None => Ok(None),
        Some(r) => Ok(Some(r.try_get("login_hosts")?)),
    }
}

/// `get_login_hosts_conn` on a pooled connection.
pub async fn get_login_hosts(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
) -> Result<Option<String>, ProviderStoreError> {
    let mut conn = pool.acquire().await?;
    get_login_hosts_conn(&mut conn, provider_id).await
}

/// The selector screen's primary read path (TIER3_ACCESS_MODEL.md State 3):
/// all 'active' providers, ordered provider_type then display_name so a
/// caller can group the result for display without a second query. No
/// stability contract beyond "grouped and deterministic" -- provider_type
/// replaces the old tier-based ordering (items.id=427: no tier column).
pub async fn list_active_providers(
    pool: &sqlx::SqlitePool,
) -> Result<Vec<Provider>, ProviderStoreError> {
    let mut conn = pool.acquire().await?;

    let sql = format!(
        "SELECT {SELECT_COLUMNS}
         FROM providers
         WHERE activation_status = 'active'
         ORDER BY provider_type ASC, display_name ASC"
    );
    let rows = sqlx::query(&sql).fetch_all(&mut *conn).await?;

    let mut providers = Vec::new();
    for r in rows {
        providers.push(row_to_provider(&r)?);
    }
    Ok(providers)
}

/// items.id=430/432: active providers of a given `provider_type` --
/// the flag-based replacement for hardcoded provider-name arrays
/// (commands/system.rs's retired TIER2_PROVIDERS const, conductor/
/// lifecycle.rs's qr_hosted candidate set). `provider_type` is a decided,
/// open-vocabulary column (Part 2), not a tier label -- filtering on it is
/// exactly the flag-based eligibility this table exists to provide (core
/// rule 2), not a reintroduction of the old hardcoding problem.
pub async fn list_providers_by_type(
    pool: &sqlx::SqlitePool,
    provider_type: &str,
) -> Result<Vec<Provider>, ProviderStoreError> {
    let mut conn = pool.acquire().await?;

    let sql = format!(
        "SELECT {SELECT_COLUMNS}
         FROM providers
         WHERE activation_status = 'active' AND provider_type = ?
         ORDER BY display_name ASC"
    );
    let rows = sqlx::query(&sql)
        .bind(provider_type)
        .fetch_all(&mut *conn)
        .await?;

    let mut providers = Vec::new();
    for r in rows {
        providers.push(row_to_provider(&r)?);
    }
    Ok(providers)
}

/// All providers regardless of activation_status, for admin/maintenance
/// views (e.g. a future Chat-PM-facing catalog-review surface) -- NOT the
/// selector screen's path, which must use list_active_providers().
pub async fn list_all_providers(
    pool: &sqlx::SqlitePool,
) -> Result<Vec<Provider>, ProviderStoreError> {
    let mut conn = pool.acquire().await?;

    let sql = format!(
        "SELECT {SELECT_COLUMNS}
         FROM providers
         ORDER BY provider_type ASC, display_name ASC"
    );
    let rows = sqlx::query(&sql).fetch_all(&mut *conn).await?;

    let mut providers = Vec::new();
    for r in rows {
        providers.push(row_to_provider(&r)?);
    }
    Ok(providers)
}

// ---------------------------------------------------------------------------
// provider_models (items.id=465, shared_016.sql)
// ---------------------------------------------------------------------------

/// One catalog model entry for a provider. `id` is literally
/// "provider_id:model_id" -- the same opaque string
/// conductor/executor.rs's select_model()/get_context_window() already
/// pass around (e.g. "provider-id:model-id"), so callers never split
/// or reassemble it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProviderModel {
    pub id: String,
    pub provider_id: String,
    pub model_id: String,
    pub context_window_tokens: u32,
    pub is_default: bool,
    pub created_at: String,
    /// items.id=708 (shared_026.sql, decisions.id=875, Part 8c). JSON: input
    /// and output price per million tokens, cache prices, prompt-length
    /// tiers, as_of, source_url, source (provider_api, curated or user).
    pub pricing: Option<serde_json::Value>,
    pub request_options: Option<serde_json::Value>,
    /// Tokenizer difference versus the estimator's baseline, 1.0 = none.
    pub token_factor: f64,
    /// Multiplier on estimated output tokens (reasoning tokens), 1.0 = none.
    pub output_overhead: f64,
    pub status: ModelStatus,
    pub retires_at: Option<String>,
    pub requires_paid: bool,
    pub qr_recommended: bool,
    /// Rank within the provider, lower = more preferred.
    pub qr_recommendation_rank: Option<u32>,
    /// Per-model overrides of the provider's privacy attributes. None =
    /// inherit from the provider row.
    pub retains_data_override: Option<bool>,
    pub trains_on_data_override: Option<bool>,
    pub retention_days_override: Option<u32>,
    /// Provenance of context_window_tokens: provider_api, curated or user.
    pub context_window_source: Option<String>,
    pub context_window_as_of: Option<String>,
}

const MODEL_SELECT_COLUMNS: &str = "id, provider_id, model_id, context_window_tokens,
                is_default, created_at, pricing, request_options, token_factor,
                output_overhead, status, retires_at, requires_paid, qr_recommended,
                qr_recommendation_rank, retains_data_override, trains_on_data_override,
                retention_days_override, context_window_source, context_window_as_of";

fn row_to_provider_model(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<ProviderModel, ProviderStoreError> {
    let context_window_tokens: i64 = row
        .try_get("context_window_tokens")
        .map_err(ProviderStoreError::Database)?;
    let is_default: i64 = row
        .try_get("is_default")
        .map_err(ProviderStoreError::Database)?;

    let id: String = row.try_get("id").map_err(ProviderStoreError::Database)?;
    let owner = format!("provider model '{id}'");
    let status_raw: String = row
        .try_get("status")
        .map_err(ProviderStoreError::Database)?;
    let requires_paid: i64 = row
        .try_get("requires_paid")
        .map_err(ProviderStoreError::Database)?;
    let qr_recommended: i64 = row
        .try_get("qr_recommended")
        .map_err(ProviderStoreError::Database)?;
    let optional_u32 = |column: &str| -> Result<Option<u32>, ProviderStoreError> {
        Ok(row
            .try_get::<Option<i64>, _>(column)
            .map_err(ProviderStoreError::Database)?
            .and_then(|v| u32::try_from(v).ok()))
    };
    let optional_bool = |column: &str| -> Result<Option<bool>, ProviderStoreError> {
        Ok(row
            .try_get::<Option<i64>, _>(column)
            .map_err(ProviderStoreError::Database)?
            .map(|v| v != 0))
    };

    Ok(ProviderModel {
        pricing: parse_optional_json(
            row.try_get("pricing")
                .map_err(ProviderStoreError::Database)?,
            &owner,
            "pricing",
        ),
        request_options: parse_optional_json(
            row.try_get("request_options")
                .map_err(ProviderStoreError::Database)?,
            &owner,
            "request_options",
        ),
        token_factor: row
            .try_get("token_factor")
            .map_err(ProviderStoreError::Database)?,
        output_overhead: row
            .try_get("output_overhead")
            .map_err(ProviderStoreError::Database)?,
        status: ModelStatus::from_str(&status_raw)?,
        retires_at: row
            .try_get("retires_at")
            .map_err(ProviderStoreError::Database)?,
        requires_paid: requires_paid != 0,
        qr_recommended: qr_recommended != 0,
        qr_recommendation_rank: optional_u32("qr_recommendation_rank")?,
        retains_data_override: optional_bool("retains_data_override")?,
        trains_on_data_override: optional_bool("trains_on_data_override")?,
        retention_days_override: optional_u32("retention_days_override")?,
        context_window_source: row
            .try_get("context_window_source")
            .map_err(ProviderStoreError::Database)?,
        context_window_as_of: row
            .try_get("context_window_as_of")
            .map_err(ProviderStoreError::Database)?,
        id,
        provider_id: row
            .try_get("provider_id")
            .map_err(ProviderStoreError::Database)?,
        model_id: row
            .try_get("model_id")
            .map_err(ProviderStoreError::Database)?,
        context_window_tokens: context_window_tokens as u32,
        is_default: is_default != 0,
        created_at: row
            .try_get("created_at")
            .map_err(ProviderStoreError::Database)?,
    })
}

/// The model conductor/executor.rs's select_model() resolves for a Tier 1.5
/// (qr_hosted) provider -- replaces the retired hardcoded per-provider
/// literal-string dispatch. `None` when
/// `provider_id` has no default row in provider_models (an unknown provider,
/// or a known one not yet curated with a model) -- callers must treat that
/// as a real failure (ConductorError::UnknownProvider in executor.rs), not
/// silently fall back to any other provider.
pub async fn get_default_model(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
) -> Result<Option<ProviderModel>, ProviderStoreError> {
    let mut conn = pool.acquire().await?;

    let sql = format!(
        "SELECT {MODEL_SELECT_COLUMNS} FROM provider_models
         WHERE provider_id = ? AND is_default = 1"
    );
    let row = sqlx::query(&sql)
        .bind(provider_id)
        .fetch_optional(&mut *conn)
        .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(row_to_provider_model(&r)?)),
    }
}

/// Look up a catalog model by its real `provider_id`/`model_id` columns --
/// used by conductor/executor.rs's get_context_window() at Tier 1.5 (qr_hosted) instead of
/// reconstructing the composite `id` PK from those same two fields
/// (decisions.id=813: an id's internal structure is never treated as data,
/// in either direction -- parsing it apart or rebuilding it to use as a key).
pub async fn get_model_by_provider_and_model_id(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
    model_id: &str,
) -> Result<Option<ProviderModel>, ProviderStoreError> {
    let mut conn = pool.acquire().await?;

    let sql = format!(
        "SELECT {MODEL_SELECT_COLUMNS} FROM provider_models
         WHERE provider_id = ? AND model_id = ?"
    );
    let row = sqlx::query(&sql)
        .bind(provider_id)
        .bind(model_id)
        .fetch_optional(&mut *conn)
        .await?;

    match row {
        None => Ok(None),
        Some(r) => Ok(Some(row_to_provider_model(&r)?)),
    }
}

/// Every catalog model of one provider, in a stable order (model_id). Used by
/// the consent attributes hash (items.id=710), which must cover every model's
/// privacy overrides, not only the selected one.
pub async fn list_models_for_provider(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
) -> Result<Vec<ProviderModel>, ProviderStoreError> {
    let mut conn = pool.acquire().await?;
    list_models_for_provider_conn(&mut conn, provider_id).await
}

/// Connection-bound form of `list_models_for_provider` (see `get_provider_conn`).
pub(crate) async fn list_models_for_provider_conn(
    conn: &mut sqlx::SqliteConnection,
    provider_id: &str,
) -> Result<Vec<ProviderModel>, ProviderStoreError> {
    let sql = format!(
        "SELECT {MODEL_SELECT_COLUMNS} FROM provider_models
         WHERE provider_id = ? ORDER BY model_id"
    );
    let rows = sqlx::query(&sql)
        .bind(provider_id)
        .fetch_all(&mut *conn)
        .await?;
    rows.iter().map(row_to_provider_model).collect()
}

/// The RAW `pricing` JSON text of every model of one provider, as
/// `(model_id, pricing_text)` in model_id order. `ProviderModel.pricing` is
/// already parsed into a serde_json value, which has turned each price into
/// a float; the spend code needs the original decimal text to read prices
/// exactly (spend::price), so it reads the column itself.
pub async fn list_model_pricing_text(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
) -> Result<Vec<(String, Option<String>)>, ProviderStoreError> {
    let mut conn = pool.acquire().await?;
    list_model_pricing_text_conn(&mut conn, provider_id).await
}

/// Connection-bound form of `list_model_pricing_text` (see `get_provider_conn`).
pub(crate) async fn list_model_pricing_text_conn(
    conn: &mut sqlx::SqliteConnection,
    provider_id: &str,
) -> Result<Vec<(String, Option<String>)>, ProviderStoreError> {
    let rows = sqlx::query(
        "SELECT model_id, pricing FROM provider_models
         WHERE provider_id = ? ORDER BY model_id",
    )
    .bind(provider_id)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|r| {
            Ok((
                r.try_get::<String, _>("model_id")
                    .map_err(ProviderStoreError::Database)?,
                r.try_get::<Option<String>, _>("pricing")
                    .map_err(ProviderStoreError::Database)?,
            ))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Write operations
// ---------------------------------------------------------------------------

/// Create a new provider catalog row. Release-time/catalog-maintenance use
/// only (see module header WRITE ACCESS note) -- not exposed via IPC.
/// Returns Err(AlreadyExists) if provider_id already exists.
pub async fn create_provider(
    pool: &sqlx::SqlitePool,
    new: NewProvider<'_>,
) -> Result<Provider, ProviderStoreError> {
    if new.mode == ProviderMode::EmbeddedWeb && new.launch_url.is_none() {
        return Err(ProviderStoreError::Validation(
            "launch_url is required when mode='embedded_web' -- the pane has \
             nothing to point CEF at otherwise."
                .to_owned(),
        ));
    }

    let created_at = crate::providers::utils::now();
    let doc_gate_str = serde_json::to_string(new.documentation_gate).map_err(|e| {
        ProviderStoreError::Validation(format!("documentation_gate not valid JSON: {e}"))
    })?;
    let hardware_req_str = new
        .hardware_requirement
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| {
            ProviderStoreError::Validation(format!("hardware_requirement not valid JSON: {e}"))
        })?;
    let performance_profile_str = new
        .performance_profile
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| {
            ProviderStoreError::Validation(format!("performance_profile not valid JSON: {e}"))
        })?;
    let mut conn = pool.acquire().await?;

    sqlx::query(
        "INSERT INTO providers
         (id, display_name, provider_type, mode, launch_url, login_required,
          activation_status, documentation_gate, last_reviewed_at,
          review_trigger_note, created_at, is_local, is_anonymous,
          retains_data, trains_on_data_by_default, qr_internal_eligible,
          privacy_guardian_default_level, risk_rating, hardware_requirement,
          qr_recommended, privacy_commitment_basis, performance_profile,
          local_model_tag, focus_eligible, cloud_chat_visible)
         VALUES (?, ?, ?, ?, ?, ?, 'active', ?, NULL, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new.id)
    .bind(new.display_name)
    .bind(new.provider_type)
    .bind(new.mode.as_str())
    .bind(new.launch_url)
    .bind(new.login_required as i64)
    .bind(&doc_gate_str)
    .bind(&created_at)
    .bind(new.is_local as i64)
    .bind(new.is_anonymous as i64)
    .bind(new.retains_data as i64)
    .bind(new.trains_on_data_by_default as i64)
    .bind(new.qr_internal_eligible as i64)
    .bind(new.privacy_guardian_default_level.as_str())
    .bind(new.risk_rating as i64)
    .bind(&hardware_req_str)
    .bind(new.qr_recommended as i64)
    .bind(new.privacy_commitment_basis.map(|b| b.as_str()))
    .bind(&performance_profile_str)
    .bind(new.local_model_tag)
    .bind(new.focus_eligible as i64)
    .bind(new.cloud_chat_visible as i64)
    .execute(&mut *conn)
    .await
    .map_err(|e| classify_constraint_error(new.id, e))?;

    Ok(Provider {
        id: new.id.to_owned(),
        display_name: new.display_name.to_owned(),
        provider_type: new.provider_type.to_owned(),
        mode: new.mode,
        launch_url: new.launch_url.map(|s| s.to_owned()),
        activation_status: ActivationStatus::Active,
        documentation_gate: new.documentation_gate.clone(),
        user_privacy_summary: None,
        last_reviewed_at: None,
        review_trigger_note: None,
        created_at,
        is_local: new.is_local,
        is_anonymous: new.is_anonymous,
        retains_data: new.retains_data,
        trains_on_data_by_default: new.trains_on_data_by_default,
        login_required: new.login_required,
        qr_internal_eligible: new.qr_internal_eligible,
        privacy_guardian_default_level: Some(new.privacy_guardian_default_level),
        risk_rating: new.risk_rating,
        hardware_requirement: new.hardware_requirement,
        qr_recommended: new.qr_recommended,
        privacy_commitment_basis: new.privacy_commitment_basis,
        performance_profile: new.performance_profile,
        // Not part of NewProvider -- the INSERT above doesn't set this
        // column, so it takes the schema's own DEFAULT 'supported'
        // (shared_018.sql), mirrored here to keep this in-memory value
        // consistent with what's actually in the DB.
        preference_tier: "supported".to_owned(),
        local_model_tag: new.local_model_tag.map(|s| s.to_owned()),
        focus_eligible: new.focus_eligible,
        cloud_chat_visible: new.cloud_chat_visible,
        // items.id=436: install-mechanism-owned state, not part of
        // NewProvider -- always starts at the schema's own DEFAULT 0/NULL,
        // mirrored here for the same reason preference_tier is above. Only
        // set_local_model_installed/set_local_model_disabled ever change
        // these after creation.
        installed: false,
        qr_disabled_by_user: false,
        local_model_digest: None,
        installed_at: None,
        qr_recommendation_rank: None,
        // items.id=708: curator-owned (shared_026.sql), not part of
        // NewProvider -- the INSERT above leaves them at the schema's own
        // NULL / DEFAULT 'unverified', mirrored here.
        api_dialect: None,
        base_url_template: None,
        auth_scheme: None,
        extra_headers: None,
        models_path: None,
        user_variables: None,
        free_tier: None,
        plan_inclusion: None,
        retention_days: None,
        jurisdiction: None,
        verification_status: VerificationStatus::Unverified,
        credential_acquisition: None,
        spend_limit_url: None,
        logo_key: None,
        required_request_options: None,
    })
}

/// Set activation_status. The only status transition this table's own
/// lifecycle needs (decisions.id=710(b): release-bundled, no richer state
/// machine) -- 'deprecated' rows stay in the table for audit/history
/// rather than being deleted.
pub async fn set_activation_status(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
    status: ActivationStatus,
) -> Result<(), ProviderStoreError> {
    let mut conn = pool.acquire().await?;

    let result = sqlx::query("UPDATE providers SET activation_status = ? WHERE id = ?")
        .bind(status.as_str())
        .bind(provider_id)
        .execute(&mut *conn)
        .await?;

    if result.rows_affected() == 0 {
        return Err(ProviderStoreError::NotFound(provider_id.to_owned()));
    }
    Ok(())
}

/// Record a review per decisions.id=710(c)'s event-triggered (not
/// calendar-fixed) monitoring cadence -- called when a real signal fires
/// (a ToS/retention-policy change, a credible contradictory report), not
/// on any schedule this module or its caller maintains. Updates
/// last_reviewed_at and review_trigger_note together, since a review
/// without a recorded trigger reason would defeat the audit-trail purpose
/// review_trigger_note exists for (mirrors focus_settings_store.rs's
/// record_friction_gate_decision validation shape: at least one
/// meaningful field required, not silently accepted empty).
pub async fn record_review(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
    trigger_note: &str,
) -> Result<(), ProviderStoreError> {
    if trigger_note.trim().is_empty() {
        return Err(ProviderStoreError::Validation(
            "review_trigger_note must be non-empty -- a review record with no \
             stated trigger reason defeats the audit trail this field exists for."
                .to_owned(),
        ));
    }

    let reviewed_at = crate::providers::utils::now();
    let mut conn = pool.acquire().await?;

    let result = sqlx::query(
        "UPDATE providers
         SET last_reviewed_at = ?, review_trigger_note = ?
         WHERE id = ?",
    )
    .bind(&reviewed_at)
    .bind(trigger_note)
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(ProviderStoreError::NotFound(provider_id.to_owned()));
    }
    Ok(())
}

/// Update documentation_gate content (e.g. after a review updates the
/// citation/jurisdiction fields). Does NOT touch last_reviewed_at/
/// review_trigger_note -- callers doing both should call record_review()
/// separately, keeping "what changed" and "why it was reviewed" as two
/// explicit calls rather than one that could silently update content
/// without a recorded trigger.
pub async fn update_documentation_gate(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
    documentation_gate: &serde_json::Value,
) -> Result<(), ProviderStoreError> {
    let doc_gate_str = serde_json::to_string(documentation_gate).map_err(|e| {
        ProviderStoreError::Validation(format!("documentation_gate not valid JSON: {e}"))
    })?;
    let mut conn = pool.acquire().await?;

    let result = sqlx::query("UPDATE providers SET documentation_gate = ? WHERE id = ?")
        .bind(&doc_gate_str)
        .bind(provider_id)
        .execute(&mut *conn)
        .await?;

    if result.rows_affected() == 0 {
        return Err(ProviderStoreError::NotFound(provider_id.to_owned()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Local model install state (items.id=436) -- see this module's header
// "EXCEPTION" note. Every function here is scoped with
// `AND provider_type = 'local_model'` as a defensive check, on top of the
// caller-side validation the IPC layer (commands::model_install) already
// does -- these must never be reachable against a cloud/API row even if
// called with a wrong id.
// ---------------------------------------------------------------------------

/// Marks a local model installed after a successful pull. `digest` is
/// Ollama's reported digest for the pulled weights (bug-report/support
/// tracing only, not read by any routing logic) -- pass `None` if the
/// pull response didn't carry one.
pub async fn set_local_model_installed(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
    digest: Option<&str>,
) -> Result<(), ProviderStoreError> {
    let installed_at = crate::providers::utils::now();
    let mut conn = pool.acquire().await?;

    let result = sqlx::query(
        "UPDATE providers
         SET installed = 1, local_model_digest = ?, installed_at = ?
         WHERE id = ? AND provider_type = 'local_model'",
    )
    .bind(digest)
    .bind(&installed_at)
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(ProviderStoreError::NotFound(provider_id.to_owned()));
    }
    Ok(())
}

/// items.id=598: what the startup reconciliation needs of one local_model
/// row: its id, its Ollama tag and whether it is marked installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalModelInstallRow {
    pub id: String,
    pub local_model_tag: Option<String>,
    pub installed: bool,
}

/// items.id=598: every provider_type='local_model' row, whatever its
/// activation_status (the flag is about the disk, not the catalog), ordered
/// by id. Read-only.
pub async fn list_local_model_install_state(
    pool: &sqlx::SqlitePool,
) -> Result<Vec<LocalModelInstallRow>, ProviderStoreError> {
    let mut conn = pool.acquire().await?;
    let rows = sqlx::query(
        "SELECT id, local_model_tag, installed FROM providers
         WHERE provider_type = 'local_model' ORDER BY id",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let installed: i64 = r.try_get("installed")?;
        out.push(LocalModelInstallRow {
            id: r.try_get("id")?,
            local_model_tag: r.try_get("local_model_tag")?,
            installed: installed != 0,
        });
    }
    Ok(out)
}

/// Reverses set_local_model_installed after a successful delete. Clears
/// local_model_digest/installed_at rather than leaving stale values behind
/// from a previous install.
pub async fn set_local_model_uninstalled(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
) -> Result<(), ProviderStoreError> {
    let mut conn = pool.acquire().await?;

    let result = sqlx::query(
        "UPDATE providers
         SET installed = 0, local_model_digest = NULL, installed_at = NULL
         WHERE id = ? AND provider_type = 'local_model'",
    )
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(ProviderStoreError::NotFound(provider_id.to_owned()));
    }
    Ok(())
}

/// "Keep the files, stop QR routing to this model" -- distinct from
/// set_local_model_uninstalled, which the delete path uses instead. Does
/// not touch `installed`: a disabled model can still be `installed: true`.
pub async fn set_local_model_disabled(
    pool: &sqlx::SqlitePool,
    provider_id: &str,
    disabled: bool,
) -> Result<(), ProviderStoreError> {
    let mut conn = pool.acquire().await?;

    let result = sqlx::query(
        "UPDATE providers
         SET qr_disabled_by_user = ?
         WHERE id = ? AND provider_type = 'local_model'",
    )
    .bind(disabled as i64)
    .bind(provider_id)
    .execute(&mut *conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(ProviderStoreError::NotFound(provider_id.to_owned()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqliteConnectOptions;
    use sqlx::{ConnectOptions, SqliteConnection};

    /// Mirrors migrations.rs's own make_test_conn (private to that module's
    /// test mod, so not reusable directly) -- same in-memory, unencrypted
    /// connection shape.
    async fn make_test_conn() -> SqliteConnection {
        SqliteConnectOptions::new()
            .filename(":memory:")
            .connect()
            .await
            .expect("in-memory connection failed")
    }

    /// items.id=427: asserts shared_013.sql's migration of tier3_providers'
    /// 4 real rows into providers actually preserves the live-consumer-
    /// critical values (risk_rating, login_required) and the new
    /// provider_type derivation -- not just eyeballed against the SQL.
    #[tokio::test]
    async fn migrated_providers_preserve_risk_rating_and_login_required() {
        let mut conn = make_test_conn().await;
        crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
            .await
            .expect("run shared migrations");

        let duckai = get_provider_via_conn(&mut conn, "duckai").await;
        assert_eq!(duckai.risk_rating, 1);
        assert!(!duckai.login_required);
        assert_eq!(duckai.provider_type, "split_screen_web");
        assert!(duckai.is_anonymous);
        assert!(!duckai.retains_data);
        assert!(!duckai.trains_on_data_by_default);

        for id in ["claude", "chatgpt", "gemini"] {
            let p = get_provider_via_conn(&mut conn, id).await;
            assert_eq!(p.risk_rating, 3, "{id} must keep its High risk rating");
            assert!(p.login_required, "{id} must keep login_required=1");
            assert_eq!(p.provider_type, "external_service");
            assert!(!p.is_anonymous);
            assert!(
                p.retains_data,
                "{id} retains data per its documentation_gate"
            );
            assert!(
                p.trains_on_data_by_default,
                "{id} trains on data by default per its documentation_gate"
            );
        }
    }

    #[tokio::test]
    async fn tier3_providers_table_no_longer_exists_after_migration() {
        let mut conn = make_test_conn().await;
        crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
            .await
            .expect("run shared migrations");

        let exists: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type='table' AND name='tier3_providers'",
        )
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        assert!(
            exists.is_none(),
            "tier3_providers must be dropped once generalized into providers"
        );
    }

    fn new_provider_fixture<'a>(
        id: &'a str,
        level: PrivacyGuardianDefaultLevel,
        gate: &'a serde_json::Value,
    ) -> NewProvider<'a> {
        NewProvider {
            id,
            display_name: "Fixture",
            provider_type: "external_service",
            mode: ProviderMode::EmbeddedWeb,
            launch_url: Some("https://example.test/"),
            login_required: true,
            is_local: false,
            is_anonymous: false,
            retains_data: true,
            trains_on_data_by_default: false,
            qr_internal_eligible: false,
            privacy_guardian_default_level: level,
            risk_rating: 2,
            hardware_requirement: None,
            documentation_gate: gate,
            qr_recommended: false,
            privacy_commitment_basis: None,
            performance_profile: None,
            local_model_tag: None,
            focus_eligible: false,
            cloud_chat_visible: false,
        }
    }

    /// items.id=603: NewProvider's level is non-Option, so "reject a missing
    /// level" is enforced by the type -- this checks every level the type
    /// admits is stored and read back, and the column is never NULL.
    #[tokio::test]
    async fn create_provider_persists_every_level_never_null() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory pool");
        {
            let mut conn = pool.acquire().await.unwrap();
            crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
                .await
                .expect("run shared migrations");
        }
        let gate = serde_json::json!({});
        for (id, level, want) in [
            ("fx-low", PrivacyGuardianDefaultLevel::Low, "low"),
            ("fx-medium", PrivacyGuardianDefaultLevel::Medium, "medium"),
            ("fx-high", PrivacyGuardianDefaultLevel::High, "high"),
        ] {
            let created = create_provider(&pool, new_provider_fixture(id, level, &gate))
                .await
                .expect("create_provider");
            assert_eq!(created.privacy_guardian_default_level, Some(level));
            let stored: Option<String> = sqlx::query_scalar(
                "SELECT privacy_guardian_default_level FROM providers WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(stored.as_deref(), Some(want));
        }
    }

    /// items.id=603 invariant: every row the Cloud Chat rail can show
    /// (active, a rail provider_type, preference_tier='preferred' -- the
    /// filter in commands/cloud_chat_pane.rs) carries a level in the fully
    /// migrated catalog. Rows reach the rail through migration SQL, which
    /// Rust types cannot guard, so this is where the rule is enforced.
    #[tokio::test]
    async fn every_rail_visible_provider_has_a_level() {
        let mut conn = make_test_conn().await;
        crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
            .await
            .expect("run shared migrations");
        let missing: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM providers
             WHERE activation_status = 'active'
               AND provider_type IN ('split_screen_web', 'external_service')
               AND preference_tier = 'preferred'
               AND privacy_guardian_default_level IS NULL",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(
            missing.is_empty(),
            "rail-visible rows without a level: {missing:?}"
        );
    }

    /// items.id=873 (decisions.id=934 addendum 2): shared_037.sql adds login_hosts,
    /// seeds Gemini only from Google's published host documentation, leaves every
    /// other row empty (unrestricted), and the two columns shared_035.sql added are
    /// gone again (shared_036.sql).
    #[tokio::test]
    async fn login_hosts_column_and_gemini_only_seed() {
        use crate::cloud_chat_gpu_pane::nav_hosts::{
            classify, normalize_host, HostSet, NavDecision,
        };

        let mut conn = make_test_conn().await;
        crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
            .await
            .expect("run shared migrations");

        let gone: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pragma_table_info('providers') \
             WHERE name IN ('navigate_hosts', 'page_traffic_hosts')",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(gone, 0, "shared_036 dropped the earlier host columns");

        // Only Gemini declares hosts.
        for id in ["duckai", "claude", "chatgpt"] {
            let raw = get_login_hosts_conn(&mut conn, id)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{id} row must exist"));
            assert_eq!(raw, "[]", "{id} declares no login hosts");
        }
        assert!(get_login_hosts_conn(&mut conn, "no-such-row")
            .await
            .unwrap()
            .is_none());

        let raw = get_login_hosts_conn(&mut conn, "gemini")
            .await
            .unwrap()
            .expect("gemini row");
        let hosts: Vec<String> = serde_json::from_str(&raw).expect("a JSON array of strings");

        // The three documented hosts and the 24 documented country forms, nothing else.
        for h in [
            "gemini.google.com",
            "accounts.google.com",
            "accounts.youtube.com",
        ] {
            assert!(hosts.iter().any(|x| x == h), "{h} must be declared");
        }
        let country: Vec<&String> = hosts
            .iter()
            .filter(|h| h.starts_with("accounts.google.co."))
            .collect();
        assert_eq!(country.len(), 24, "the 24 .google.co.<cc> entries");
        assert_eq!(hosts.len(), 27);
        for jp_like in [
            "accounts.google.co.jp",
            "accounts.google.co.uk",
            "accounts.google.co.za",
        ] {
            assert!(hosts.iter().any(|x| x == jp_like), "{jp_like}");
        }
        for h in &hosts {
            assert_eq!(
                normalize_host(h).as_deref(),
                Some(h.as_str()),
                "{h} must be a canonical plain host"
            );
        }
        // Hosts the documentation does not list as sign-in hosts are not declared.
        for h in [
            "myaccount.google.com",
            "www.google.com",
            "accounts.google.de",
            "accounts.google.com.au",
        ] {
            assert!(!hosts.iter().any(|x| x == h), "{h} must not be declared");
        }

        // End to end with the row's own launch_url: the sign-in hosts load, the account
        // hub and the apps-menu hosts bounce home.
        let p = get_provider_via_conn(&mut conn, "gemini").await;
        let set = HostSet::from_row("gemini", p.launch_url.as_deref().unwrap(), &raw);
        assert!(set.is_restricted());
        for url in [
            "https://gemini.google.com/app",
            "https://accounts.google.com/v3/signin/identifier",
            "https://accounts.youtube.com/accounts/SetSID",
            "https://accounts.google.co.jp/ServiceLogin",
        ] {
            assert_eq!(classify(&set, url), NavDecision::Allow, "{url}");
        }
        for url in [
            "https://myaccount.google.com/",
            "https://www.google.com/search?q=x",
            "https://maps.google.com/",
            "https://drive.google.com/",
            "https://accounts.google.de/ServiceLogin",
        ] {
            assert!(
                matches!(classify(&set, url), NavDecision::Bounce { .. }),
                "{url}"
            );
        }

        // A non-JSON value is refused by the CHECK.
        let bad = sqlx::query("UPDATE providers SET login_hosts = 'not json' WHERE id = 'duckai'")
            .execute(&mut conn)
            .await;
        assert!(bad.is_err(), "login_hosts must pass json_valid");

        // The telemetry placeholder sentence from shared_035.sql is kept.
        for id in ["duckai", "claude", "chatgpt", "gemini"] {
            let p = get_provider_via_conn(&mut conn, id).await;
            let summary = p.user_privacy_summary.expect("summary row");
            let text = summary["summary"].as_str().expect("summary text");
            assert!(
                text.ends_with("The provider page may also send telemetry to its own hosts."),
                "{id}: telemetry placeholder kept"
            );
        }
    }

    async fn get_provider_via_conn(conn: &mut SqliteConnection, id: &str) -> Provider {
        let sql = format!("SELECT {SELECT_COLUMNS} FROM providers WHERE id = ?");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_one(&mut *conn)
            .await
            .unwrap_or_else(|e| panic!("provider '{id}' must exist after migration: {e}"));
        row_to_provider(&row).unwrap_or_else(|e| panic!("provider '{id}' row shape: {e}"))
    }

    /// items.id=708: every shared_026.sql column round-trips through
    /// row_to_provider / row_to_provider_model with a non-default value, using
    /// neutral fixture ids (decisions.id=872).
    #[tokio::test]
    async fn shared_026_columns_round_trip() {
        let mut conn = make_test_conn().await;
        crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
            .await
            .expect("run shared migrations");

        sqlx::query(
            "INSERT INTO providers (id, display_name, provider_type, mode, created_at,
                 login_required, api_dialect, base_url_template, auth_scheme,
                 extra_headers, models_path, user_variables, free_tier, plan_inclusion,
                 retention_days, jurisdiction, verification_status,
                 credential_acquisition, spend_limit_url, logo_key)
             VALUES ('fixture-host', 'Fixture Host', 'cloud_inference_api', 'api', 'now',
                 1, 'fixture_dialect', 'https://example.test/{account}/v1', 'fixture_auth',
                 '{\"x-fixture\":\"1\"}', '/fixture-models', '[\"account\"]',
                 '{\"available\":true}', '[\"fixture-plan\"]', 30, 'Fixtureland',
                 'stale', '{\"method\":\"guided_paste\"}', 'https://example.test/limits',
                 'fixture-logo')",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        let p = get_provider_via_conn(&mut conn, "fixture-host").await;
        assert_eq!(p.api_dialect.as_deref(), Some("fixture_dialect"));
        assert_eq!(
            p.base_url_template.as_deref(),
            Some("https://example.test/{account}/v1")
        );
        assert_eq!(p.auth_scheme.as_deref(), Some("fixture_auth"));
        assert_eq!(p.extra_headers.unwrap()["x-fixture"], "1");
        assert_eq!(p.models_path.as_deref(), Some("/fixture-models"));
        assert_eq!(p.user_variables.unwrap()[0], "account");
        assert_eq!(p.free_tier.unwrap()["available"], true);
        assert_eq!(p.plan_inclusion.unwrap()[0], "fixture-plan");
        assert_eq!(p.retention_days, Some(30));
        assert_eq!(p.jurisdiction.as_deref(), Some("Fixtureland"));
        assert_eq!(p.verification_status, VerificationStatus::Stale);
        assert_eq!(p.credential_acquisition.unwrap()["method"], "guided_paste");
        assert_eq!(
            p.spend_limit_url.as_deref(),
            Some("https://example.test/limits")
        );
        assert_eq!(p.logo_key.as_deref(), Some("fixture-logo"));

        sqlx::query(
            "INSERT INTO provider_models (id, provider_id, model_id, context_window_tokens,
                 is_default, created_at, pricing, request_options, token_factor,
                 output_overhead, status, retires_at, requires_paid, qr_recommended,
                 qr_recommendation_rank, retains_data_override, trains_on_data_override,
                 retention_days_override, context_window_source, context_window_as_of)
             VALUES ('fixture-host:m', 'fixture-host', 'm', 1000, 1, 'now',
                 '{\"input_per_mtok\":1.5}', '{\"fixture\":true}', 1.25, 1.5,
                 'deprecated', '2027-01-01', 1, 1, 3, 1, 0, 7, 'user', '2026-10-11')",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        let sql = format!(
            "SELECT {MODEL_SELECT_COLUMNS} FROM provider_models WHERE id = 'fixture-host:m'"
        );
        let row = sqlx::query(&sql).fetch_one(&mut conn).await.unwrap();
        let m = row_to_provider_model(&row).unwrap();
        assert_eq!(m.pricing.unwrap()["input_per_mtok"], 1.5);
        assert_eq!(m.request_options.unwrap()["fixture"], true);
        assert_eq!(m.token_factor, 1.25);
        assert_eq!(m.output_overhead, 1.5);
        assert_eq!(m.status, ModelStatus::Deprecated);
        assert_eq!(m.retires_at.as_deref(), Some("2027-01-01"));
        assert!(m.requires_paid);
        assert!(m.qr_recommended);
        assert_eq!(m.qr_recommendation_rank, Some(3));
        assert_eq!(m.retains_data_override, Some(true));
        assert_eq!(m.trains_on_data_override, Some(false));
        assert_eq!(m.retention_days_override, Some(7));
        assert_eq!(m.context_window_source.as_deref(), Some("user"));
        assert_eq!(m.context_window_as_of.as_deref(), Some("2026-10-11"));
    }

    /// Exercises the real public API (list_active_providers) against a real on-disk shared.db under
    /// a tempdir-backed QR_DATA_ROOT -- not just the migration SQL directly
    /// (the two tests above). This is the live Privacy Guardian consumer's
    /// actual call path. Pattern matches migrations.rs's own
    /// QR_DATA_ROOT-mutating tests (ENV_MUTEX serialization, save/restore).
    #[tokio::test]
    async fn list_active_providers_via_public_api() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let result = crate::persistence::migrations::migrate_shared_db().await;

        let outcome = async {
            let pool = sqlx::SqlitePool::connect_with(
                crate::providers::utils::connect_options_unencrypted(
                    &crate::providers::utils::db_path_shared(),
                ),
            )
            .await?;
            let providers = list_active_providers(&pool).await?;
            let ids: Vec<&str> = providers.iter().map(|p| p.id.as_str()).collect();
            assert!(ids.contains(&"duckai"));
            assert!(ids.contains(&"claude"));
            assert!(ids.contains(&"chatgpt"));
            assert!(ids.contains(&"gemini"));

            Ok::<(), ProviderStoreError>(())
        }
        .await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        result.expect("migrate_shared_db must succeed");
        outcome.expect("public API assertions must pass");
    }

    /// items.id=430/432, items.id=724: the seeded hosted rows (every row with
    /// an api_dialect, curated by shared_014/026/028) are
    /// provider_type='cloud_inference_api'. Field-based: names no provider
    /// (decisions.id=872). Checks the mechanically-known facts and that the
    /// curated posture columns agree with each other -- the risk rating, the
    /// guardian default level and the recommended flag (only a clean posture
    /// may be recommended, decisions.id=872 point 4).
    #[tokio::test]
    async fn hosted_rows_seeded_as_cloud_inference_api() {
        let mut conn = make_test_conn().await;
        crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
            .await
            .expect("run shared migrations");

        let ids: Vec<(String,)> =
            sqlx::query_as("SELECT id FROM providers WHERE api_dialect IS NOT NULL ORDER BY id")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(!ids.is_empty(), "seeded hosted rows must exist");

        for (id,) in ids {
            let p = get_provider_via_conn(&mut conn, &id).await;
            assert_eq!(p.provider_type, "cloud_inference_api", "{id}");
            assert_eq!(p.mode, ProviderMode::Api, "{id}");
            assert!(!p.is_local, "{id} is not local");
            assert!(p.login_required, "{id} requires login");
            assert!(!p.is_anonymous, "{id} is not anonymous");
            assert!(!p.qr_internal_eligible, "{id}");

            let expected_level = match p.risk_rating {
                1 => PrivacyGuardianDefaultLevel::Low,
                2 => PrivacyGuardianDefaultLevel::Medium,
                3 => PrivacyGuardianDefaultLevel::High,
                other => panic!("{id}: risk_rating {other} out of range"),
            };
            assert_eq!(
                p.privacy_guardian_default_level,
                Some(expected_level),
                "{id}: guardian default level must mirror risk_rating"
            );
            if p.qr_recommended {
                assert!(
                    !p.trains_on_data_by_default,
                    "{id}: a recommended row must not train by default"
                );
                assert_eq!(p.risk_rating, 1, "{id}: a recommended row must be clean");
            }
        }
    }

    /// items.id=607: shared_025.sql seeds the recommendation inputs -- ranks
    /// 1/2/3 and min_vram_gb on the local models (min_ram_class preserved).
    /// Hosted rows carry their own ranks (items.id=724, decisions.id=878), so
    /// every recommended hosted row has a distinct non-null rank, selected by
    /// field not id.
    #[tokio::test]
    async fn recommendation_rank_and_vram_seeded() {
        let mut conn = make_test_conn().await;
        crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
            .await
            .expect("run shared migrations");

        for (id, rank, vram_gb, ram) in [
            ("ollama:llama3.1:8b", 1, 6, "medium"),
            ("ollama:qwen2.5:7b", 2, 6, "medium"),
            ("ollama:llama3.2:3b", 3, 3, "low"),
        ] {
            let p = get_provider_via_conn(&mut conn, id).await;
            assert_eq!(p.qr_recommendation_rank, Some(rank), "{id}");
            let req = p.hardware_requirement.expect("hardware_requirement");
            assert_eq!(req["min_vram_gb"], vram_gb, "{id}");
            assert_eq!(req["min_ram_class"], ram, "{id}");
            assert!(req.get("rank").is_none(), "{id}: rank lives in the column");
        }

        let hosted: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT id, qr_recommendation_rank FROM providers
             WHERE qr_recommended = 1 AND provider_type = 'cloud_inference_api'",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert!(!hosted.is_empty());
        let mut hosted_ranks: Vec<i64> = hosted
            .iter()
            .map(|(id, r)| r.unwrap_or_else(|| panic!("{id}: recommended hosted rows are ranked")))
            .collect();
        hosted_ranks.sort_unstable();
        hosted_ranks.dedup();
        assert_eq!(
            hosted_ranks.len(),
            hosted.len(),
            "hosted ranks are distinct"
        );

        // items.id=708 (decisions.id=878): a hosted row may carry a rank
        // without the provider-level recommended flag (a WARN-posture
        // provider keeps its place in the order), so only non-local,
        // non-hosted rows must stay unranked.
        let ranked_others: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM providers WHERE qr_recommendation_rank IS NOT NULL
             AND NOT (is_local = 1 OR provider_type = 'cloud_inference_api')",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(ranked_others.0, 0);
    }

    /// items.id=436: shared_024.sql seeds RELEASE_1_MODELS as one
    /// providers row per model, uninstalled by default -- the catalog
    /// entry existing is distinct from the model being downloaded.
    #[tokio::test]
    async fn ollama_release1_models_seeded_as_local_model_uninstalled() {
        let mut conn = make_test_conn().await;
        crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
            .await
            .expect("run shared migrations");

        for (id, tag) in [
            ("ollama:llama3.2:3b", "llama3.2:3b"),
            ("ollama:llama3.1:8b", "llama3.1:8b"),
            ("ollama:qwen2.5:7b", "qwen2.5:7b"),
        ] {
            let p = get_provider_via_conn(&mut conn, id).await;
            assert_eq!(p.provider_type, "local_model");
            assert_eq!(p.mode, ProviderMode::Local);
            assert!(p.is_local, "{id} runs on the user's own hardware");
            assert!(p.is_anonymous, "{id} has no login, no persistent identity");
            assert!(!p.login_required);
            assert!(
                p.qr_internal_eligible,
                "{id} must be eligible for internal QR use (extraction/evaluation)"
            );
            assert_eq!(p.risk_rating, 1, "{id} is the most private option (Tier 1)");
            assert_eq!(
                p.local_model_tag.as_deref(),
                Some(tag),
                "{id}: local_model_tag must be the literal Ollama API tag"
            );
            assert!(p.focus_eligible, "{id} must be available for Focuses");
            assert!(p.cloud_chat_visible, "{id} must be visible in Cloud Chat");
            assert!(
                !p.installed,
                "{id}: catalog entry existing must not imply already downloaded"
            );
            assert!(!p.qr_disabled_by_user);
            assert!(p.local_model_digest.is_none());
            assert!(p.installed_at.is_none());
            assert!(
                p.hardware_requirement.is_some(),
                "{id} needs a hardware_requirement estimate"
            );
        }
    }

    /// items.id=436: set_local_model_installed/set_local_model_uninstalled/
    /// set_local_model_disabled are the only write path onto these columns
    /// -- must actually flip installed/qr_disabled_by_user/digest/installed_at
    /// and must refuse a non-local_model id (defensive scoping check).
    /// Uses a real on-disk tempdir-backed shared.db (these functions take a
    /// &SqlitePool, not a raw connection) -- same pattern as
    /// list_providers_by_type_returns_only_matching_active_providers below.
    #[tokio::test]
    async fn local_model_install_state_transitions() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let result = crate::persistence::migrations::migrate_shared_db().await;

        let outcome = async {
            let pool = sqlx::SqlitePool::connect_with(
                crate::providers::utils::connect_options_unencrypted(
                    &crate::providers::utils::db_path_shared(),
                ),
            )
            .await?;

            set_local_model_installed(&pool, "ollama:llama3.2:3b", Some("sha256:abc123")).await?;
            let p = get_provider(&pool, "ollama:llama3.2:3b")
                .await?
                .expect("row exists");
            assert!(p.installed);
            assert_eq!(p.local_model_digest.as_deref(), Some("sha256:abc123"));
            assert!(p.installed_at.is_some());

            set_local_model_disabled(&pool, "ollama:llama3.2:3b", true).await?;
            let p = get_provider(&pool, "ollama:llama3.2:3b")
                .await?
                .expect("row exists");
            assert!(p.qr_disabled_by_user);
            assert!(p.installed, "disabling must not touch installed");

            set_local_model_uninstalled(&pool, "ollama:llama3.2:3b").await?;
            let p = get_provider(&pool, "ollama:llama3.2:3b")
                .await?
                .expect("row exists");
            assert!(!p.installed);
            assert!(p.local_model_digest.is_none());
            assert!(p.installed_at.is_none());

            let hosted_id = list_providers_by_type(&pool, "cloud_inference_api")
                .await?
                .into_iter()
                .next()
                .expect("a seeded hosted row exists")
                .id;
            let err = set_local_model_installed(&pool, &hosted_id, Some("sha256:nope"))
                .await
                .expect_err("must refuse a non-local_model id");
            assert!(matches!(err, ProviderStoreError::NotFound(_)));

            Ok::<(), ProviderStoreError>(())
        }
        .await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        result.expect("migrate_shared_db must succeed");
        outcome.expect("local model install-state assertions must pass");
    }

    /// items.id=430/432: list_providers_by_type is the flag-based
    /// replacement for a hardcoded provider-id array -- must return exactly
    /// the seeded qr_hosted set and nothing else (the Cloud Chat rows are a
    /// different provider_type). Field-based: names no provider.
    #[tokio::test]
    async fn list_providers_by_type_returns_only_matching_active_providers() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let result = crate::persistence::migrations::migrate_shared_db().await;

        let outcome = async {
            let pool = sqlx::SqlitePool::connect_with(
                crate::providers::utils::connect_options_unencrypted(
                    &crate::providers::utils::db_path_shared(),
                ),
            )
            .await?;
            let cloud_api = list_providers_by_type(&pool, "cloud_inference_api").await?;
            let ids: Vec<&str> = cloud_api.iter().map(|p| p.id.as_str()).collect();
            let expected: (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM providers
                 WHERE provider_type = 'cloud_inference_api' AND activation_status = 'active'",
            )
            .fetch_one(&pool)
            .await?;
            assert!(!ids.is_empty(), "seeded hosted rows must exist");
            assert_eq!(ids.len() as i64, expected.0);
            assert!(cloud_api
                .iter()
                .all(|p| p.provider_type == "cloud_inference_api"));

            let external = list_providers_by_type(&pool, "external_service").await?;
            let external_ids: Vec<&str> = external.iter().map(|p| p.id.as_str()).collect();
            assert!(
                ids.iter().all(|id| !external_ids.contains(id)),
                "no hosted row is also an external_service row"
            );

            Ok::<(), ProviderStoreError>(())
        }
        .await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }

        result.expect("migrate_shared_db must succeed");
        outcome.expect("list_providers_by_type assertions must pass");
    }
}
