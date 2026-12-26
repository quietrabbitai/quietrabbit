// src-tauri/src/conductor/lifecycle.rs
//
// FocusRun — Conductor execution engine's seven-phase lifecycle.
// FocusDefinition — parsed .focus YAML file representation.
// RunResult — structured outcome from a completed or interrupted run.
// demote_interrupted_runs() — standalone async fn for startup recovery.
//
// Phase 1 LOAD:       parse .focus file via serde-saphyr; validate steps
// Phase 2 AUTHORIZE:  focus_settings tier check; create focus_run record (initializing)
// Phase 3 INITIALIZE: build + seal PersonalTrack; assemble TaskTrack + SharedStateTrack;
//                     construct PrivacyGateway; assemble persona context (async);
//                     promote focus_run to running
// Phase 4 EXECUTE:    step loop — cloud_frontier steps are terminal boundaries;
//                     current_step: usize is an explicit field (not an implicit counter)
// Phase 5 OUTPUT:     save output to outputs.db; purge snapshots; write run_history
// Phase 6 FEEDBACK:   out of scope for this module (async paste-back)
// Phase 7 CLEANUP:    drop tracks; enforce snapshot retention; update final status
//
// Architectural mandates (D6-347):
//   - FocusRun is a single Tokio actor owning all three tracks (D6-342)
//   - execute_full() is sequential 7-phase method, NOT a message-driven state machine
//   - current_step: usize is an explicit field for resume correctness (not implicit counter)
//   - emit() at each step boundary via AppHandle for run_status_update push events (D6-345)
//   - Cancellation/consent pause points via explicit checks within the step loop
//
// Track ownership (D6-342):
//   FocusRun owns PersonalTrack, TaskTrack, SharedStateTrack as Option<T> fields.
//   execute_step() borrows distinct fields simultaneously — the borrow checker allows
//   this via split field borrows within a single &mut self call. No Arc<Mutex<>> needed.
//
// Rust deviation from Python oracle — StepContext:
//   Python StepContext holds all tracks and the privacy_gateway by reference.
//   PersonalTrack does not implement Clone; FocusRun uses split field borrows instead.
//   StepContext holds step metadata only (step, tier values, run IDs, user input).
//   PersonalTrack, TaskTrack, SharedStateTrack, FailureHandler, PrivacyGateway, and
//   ConductorScheduler are passed as separate parameters to StepExecutor::execute().
//   See executor.rs for the full function signature.
//
// Privacy gateway:
//   FocusRun<L: DisclosureLogger = SqliteDisclosureLogger> is generic over
//   its disclosure logger (items.id=173, "Layer 8"). Production
//   construction (initialize(), Phase 3) wires SqliteDisclosureLogger,
//   which persists every disclosure-log entry to the disclosure_log table
//   in personal.db. Tests can instantiate FocusRun<TestLogger> or
//   FocusRun<NoopLogger> explicitly to inject the DisclosureLogger they
//   need. Default type param means every pre-existing FocusRun::new(...)
//   call site (commands/execution.rs, this file's own test helpers) keeps
//   compiling unchanged and now gets the concrete logger for free.
//
// serde-saphyr (items.id=733; was serde_yaml) replaces Python hand-parser:
//   FocusDefinition populated via intermediate RawFocusFile deserialization.
//   brief: block deserialized but discarded — never wired to runtime behavior (D6-343).
//
// Floor invariant violations: explicit Err() returns, NOT panic (D6-348).
//   Invariant checks live in executor.rs::execute_once(). Lifecycle computes and
//   passes tier values; executor enforces invariants.
//
// Commit note: lifecycle.rs and executor.rs are tightly coupled (lifecycle imports
//   StepContext + StepExecutor from executor). Both files are committed in a single
//   two-file commit. cargo build is verified after both are written.
//
// Rename chain (CLAUDE.md):
//   PathDefinition -> FocusDefinition | PathRun -> FocusRun
//   space_id -> life_id -> persona_id (D6-298)
//   life_context -> persona_context (D6-298/D6-323, token name and internal field — rename complete)
//   focus_runs, focus_run_snapshots (SQL table identifiers)

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Duration, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::ConnectOptions;
use sqlx::Row;
use sqlx::SqliteConnection;
use tauri::Manager;
use thiserror::Error;
use uuid::Uuid;

use crate::conductor::concurrency::ConductorScheduler;
use crate::conductor::executor::{is_user_stop, StepContext, StepExecutor};
use crate::conductor::failure::{
    ConductorError, FailureAction, FailureHandler, FailureResult, FailureSeverity,
};
use crate::conductor::guard;
use crate::conductor::memory_broker::MemoryBroker;
use crate::conductor::privacy::output_scan::{scan_output, ScanIntensity};
use crate::conductor::privacy::types::sensitivity_severity;
use crate::conductor::privacy::{logger::DisclosureLoggerForRun, PrivacyGateway};
use crate::conductor::reentry::{self, ReentryError, ReentryPlan};
use crate::conductor::routing_tier_yaml::RoutingTierYaml;
use crate::conductor::run_retention::{purge_after_for, CheckpointPark};
use crate::conductor::store_op;
use crate::conductor::store_writer::Collection;
use crate::conductor::tokens::{
    validate_step, ActionDefinition, ExternalAccess, FieldRequirement, StepType,
};
use crate::conductor::types::{
    PersonalContextManifest, PersonalTrack, PromotedContentEntry, SharedStateTrack, TaskStep,
    TaskTrack,
};
use crate::persistence::disclosure_log_store::SqliteDisclosureLogger;
use crate::persistence::focus_composition_store::CollectionPosture;
use crate::providers::utils::{connect_options_encrypted, db_path_outputs, now};

// ---------------------------------------------------------------------------
// LifecycleError
// ---------------------------------------------------------------------------

/// Covers all failure modes across the seven lifecycle phases.
///
/// TaxonomyIntegrity and DatabaseMigration are F_SYSTEM variants — caught in
/// execute_full() and converted to a structured FailureResult rather than
/// propagating as Err(). All other variants propagate to the caller.
/// Python oracle: multiple exception types raised by phase methods.
#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error(transparent)]
    Sqlcipher(#[from] crate::persistence::sqlcipher_guard::SqlcipherUnavailable),
    /// items.id=636: an id that can't be a folder name; nothing was created.
    #[error(transparent)]
    UnsafePath(#[from] crate::persistence::path_segment::UnsafePathSegment),
    /// The account's key epoch changed since this session unlocked
    /// (auth::epoch_guard, items.id=629).
    #[error("{0}")]
    KeyEpoch(#[from] crate::auth::epoch_guard::KeyEpochError),
    /// A database key could not be derived from the data key
    /// (auth::subkeys, items.id=630).
    #[error("{0}")]
    Subkey(#[from] crate::auth::subkeys::SubkeyError),
    // Phase 1 — LOAD
    #[error("Focus file not found: {0}.focus")]
    FocusNotFound(String),
    /// Plain-text parser message (no source snippet, so an authored prompt is
    /// never echoed back in an error).
    #[error("YAML parse error: {0}")]
    YamlParse(String),
    #[error("Focus validation failed: {0}")]
    ValidationFailed(String),

    // Phase 2 — AUTHORIZE
    #[error("Session expired — decryption key required")]
    NoKey,
    #[error("Tier ceiling violation: {0}")]
    TierViolation(String),
    #[error("Persona not found: {0}")]
    PersonaNotFound(String),
    #[error("Focus settings not found: {0}")]
    FocusSettingsNotFound(String),

    // Rehydrate (items.id=574 shared foundation / items.id=245)
    #[error("Focus run not found: {0}")]
    RunNotFound(String),

    // reenter_step() (items.id=574 follow-up)
    /// items.id=681: a resume found that a field a completed step used changed
    /// while the run waited (conductor::resume_staleness). rehydrate_focus_run
    /// writes nothing; the caller cancels the run (cancel_stale_resume).
    #[error("personal information changed while waiting")]
    ResumeStale(crate::conductor::resume_staleness::StaleReason),
    /// items.id=888 (F7): the guarded claim did not change the run (it is live, was
    /// resumed or re-entered by someone else, re-parked with a new checkpoint, or
    /// finished since this FocusRun was rehydrated). Nothing was written.
    #[error("the run is not waiting to be resumed")]
    ResumeRaced,
    /// items.id=888 stage 4: the run belongs to a one-time (latched) chat, or the chat's
    /// latch cannot be read. Such a run is not resumed: nothing of that chat is to persist
    /// or continue (decisions.id=509), and the failure direction is suppression.
    /// rehydrate_focus_run writes nothing; the caller cancels (cancel_stale_resume).
    #[error("a one-time chat cannot be resumed")]
    ResumeOneTimeChat,
    /// items.id=888 stage 5: the chat's saved state the run was pinned to changed while
    /// it waited (a seed version differs, a published id is gone, or the pin cannot be
    /// read). rehydrate_focus_run writes nothing; the caller cancels.
    #[error("saved chat state changed while waiting")]
    ResumeStoreChanged,
    /// G2-3: the chat's saved state could not be read to check the pin (a store is
    /// locked or a read failed). Says nothing about whether it changed: the run is NOT
    /// cancelled (cancel_stale_resume ignores it) and stays parked for another resume.
    #[error("the chat's saved state could not be read just now; the run is still waiting")]
    ResumeStoreUnreadable,
    #[error("Reentry: {0}")]
    Reentry(#[from] ReentryError),

    // F_SYSTEM — caught in execute_full() for FailureResult mapping
    #[error("Taxonomy integrity: {0}")]
    TaxonomyIntegrity(String),
    #[error("Database migration: {0}")]
    DatabaseMigration(String),

    // Cross-Persona Data Provenance (decisions.id=546, items.id=27).
    // Raised when an entity_facts row has source_persona_id != current
    // persona_id but cross_persona_export = false. Per decisions.id=546:
    // "flagged as a system integrity error, not a user-facing privacy
    // warning, since correct fact-model behavior should make this case
    // unreachable." Distinct from PrivacyGateBlocked (ConductorError) —
    // that variant is for normal Gate1-4 policy blocks; this is a fact-model
    // corruption signal, fires at Phase 3 INITIALIZE before any step runs.
    #[error("Provenance integrity violation: {0}")]
    ProvenanceIntegrityViolation(String),

    // Infrastructure
    #[error("Database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("Personal store: {0}")]
    PersonalStore(String),
    #[error("Output store: {0}")]
    OutputStore(String),
    #[error("Privacy scan: {0}")]
    PrivacyScan(String),
    #[error("Persona store: {0}")]
    PersonaStore(String),
    #[error("Focus settings store: {0}")]
    FocusSettingsStore(String),
    #[error("Topic store: {0}")]
    TopicStore(String),
    /// items.id=886: the pass could not read the session or case store it needs,
    /// so it did not run (fail closed, decisions.id=939 section 2). The message
    /// names the variable, never its value.
    #[error("Session store: {0}")]
    StoreSeed(#[from] crate::conductor::seeding::SeedError),
    /// items.id=897: a launch answer is stale or unreadable, or the launch config
    /// cannot be applied. The run does not start: nothing is guessed and no default
    /// replaces a stored answer.
    #[error("Launch answers: {0}")]
    LaunchAnswers(String),
    /// items.id=1105 (decisions.id=1017): this computer's writing model is not
    /// downloaded or is turned off, so the Focus does not draft. Said before any
    /// model is called and before a plan is built.
    #[error("{}", crate::conductor::writing_profile::NEEDED_CODE)]
    WritingModelNeeded,
    /// items.id=897 (decisions.id=948 point 5): a RESUMED run of a Focus that asks a
    /// launch question whose row has no chat. The run has no context_key (a row from before outputs_019, or a run
    /// with no chat), so it cannot read the chat's answers, and the Focus defaults
    /// could be looser than what the user chose (a mode only narrows). A rehydrated
    /// run of a chat carries context_key (items.id=888 stage 4) and reads them.
    #[error("Launch answers are not available when resuming Focus '{0}': start the run again")]
    LaunchAnswersUnavailableOnResume(String),
    /// items.id=901: the run plan of a Focus with a model block could not be worked
    /// out (the guard paths could not be analysed, no path is reachable, or the
    /// launch configuration could not be read). The run does not start: fail
    /// closed, and no hosted step runs. The code is the whole message, never detail.
    #[error("plan_unavailable")]
    PlanUnavailable,
    /// items.id=887: a store writer row failed, so the pass stops and nothing
    /// after it runs (fail closed). A one-time chat's refusal is not this: it
    /// is an Ok outcome that writes nothing.
    #[error("Session store write: {0}")]
    StoreWrite(#[from] crate::conductor::store_writer::StoreWriteError),
    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IO: {0}")]
    Io(#[from] std::io::Error),
}

// ---------------------------------------------------------------------------
// Internal serde-saphyr deserialization structs (private)
// ---------------------------------------------------------------------------
// These map 1:1 to the .focus YAML file structure. parse_focus_definition()
// converts raw -> domain types. brief: block is parsed but discarded (D6-343).

#[derive(Deserialize)]
struct RawFocusFile {
    id: Option<String>,
    display_name: Option<String>,
    description: Option<String>,
    version: Option<serde_json::Value>, // YAML may parse 1.0 as a Number; stringify
    max_routing_tier: Option<RoutingTierYaml>,
    output_types: Option<Vec<String>>, // conductor-brief (preferred)
    output_type: Option<String>,       // legacy single value — fallback only
    guides: Option<Vec<String>>,       // focus-level; first entry = step default
    suggest_in_focuses: Option<Vec<String>>,
    multi_source_validation: Option<bool>,
    // items.id=920: "per_field" (default) or "focus_level". See
    // persistence::focus_composition_store::CollectionPosture.
    collection_posture: Option<String>,
    steps: Option<IndexMap<String, RawStep>>, // IndexMap preserves YAML dict order
    // D6-343: accepted in any shape for forward compat, not wired in Release 1.
    // IgnoredAny reads and drops it, so a brief can never fail a Focus load.
    #[allow(dead_code)]
    brief: Option<serde::de::IgnoredAny>,
    // decisions.id=513 (D6-471), items.id=175. No .focus file in this repo
    // declares this section yet — Option so every existing file keeps
    // parsing unchanged. Only generic_title_template is built now; type
    // policy (status/age/always-visible conditions) is a separate, larger
    // piece of decisions.id=513 scoped out until the first Focus that
    // declares one is built (see conductor/visibility.rs module header).
    display_config: Option<RawDisplayConfig>,
}

#[derive(Deserialize)]
struct RawDisplayConfig {
    // decisions.id=513: "Focus declares generic title template in .focus
    // file display_config section... Template must handle full range of
    // object states — not just the open-ticket case." Substitution syntax
    // and consuming call sites (get_active_board and other Ambient
    // surfaces) are a separate, later wiring task — this struct only
    // carries the declared string through parsing.
    generic_title_template: Option<String>,
    // decisions.id=712: Active Board high-priority section trigger.
    // Declared once per Focus type at build time, not per-instance.
    // No .focus file in this repo declares this yet (Travel/Habit are
    // not built — see items.id=236 correction) -- Option so every
    // existing file keeps parsing unchanged.
    high_priority_trigger: Option<RawHighPriorityTrigger>,
}

#[derive(Deserialize)]
struct RawHighPriorityTrigger {
    // Key into a Topic's extra_metadata JSON where the anchor RFC3339
    // timestamp lives for this Focus type.
    anchor_field: String,
    // Signed time offset relative to the anchor, e.g. "-4h", "+0", "-1d".
    offset: String,
}

#[derive(Deserialize)]
struct RawStep {
    display_name: Option<String>,
    guide_id: Option<String>, // overrides focus-level default if present
    task_type: Option<String>,
    routing_tier: Option<RoutingTierYaml>,
    // items.id=528 Phase 2: authored directly by the step, decoupled from
    // routing_tier. Absent -> falls back to routing_tier == 3 (see
    // parse_focus_definition's own derivation) for back-compat with every
    // .focus file authored before this field existed.
    requires_user_handoff: Option<bool>,
    step_type: Option<String>,
    output_var: Option<String>,
    prompt_template: Option<String>,
    field_requirements: Option<Vec<RawFieldRequirement>>,
    options_override: Option<serde_json::Value>, // YAML map -> HashMap<String, json::Value>
    // items.id=879: same field name in the YAML step and the database
    // customization JSON. Absent = the step declares nothing (default none).
    declared_inputs: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct RawFieldRequirement {
    name: String,
    scope: String,
}

// ---------------------------------------------------------------------------
// parse_focus_definition
// ---------------------------------------------------------------------------

/// Parse a decisions.id=712 signed time-offset string, e.g. "-4h", "+0",
/// "-1d". Grammar: optional sign (default +), then either a bare `0`
/// (unit optional -- unambiguous, 0h == 0d) or `<int><unit>` where unit is
/// `h` (hours) or `d` (days). Anything else is a parse error.
fn parse_offset(raw: &str) -> Result<Duration, String> {
    let s = raw.trim();
    let (sign, rest): (i64, &str) = match s.as_bytes().first() {
        Some(b'+') => (1, &s[1..]),
        Some(b'-') => (-1, &s[1..]),
        _ => (1, s),
    };
    if rest == "0" {
        return Ok(Duration::zero());
    }
    if rest.is_empty() {
        return Err(format!("invalid offset: {raw:?}"));
    }
    let unit_pos = rest.len() - 1;
    let (digits, unit) = rest.split_at(unit_pos);
    let n: i64 = digits
        .parse()
        .map_err(|_| format!("invalid offset: {raw:?}"))?;
    let signed_n = sign * n;
    match unit {
        "h" => Ok(Duration::hours(signed_n)),
        "d" => Ok(Duration::days(signed_n)),
        _ => Err(format!("invalid offset unit in {raw:?} (expected h or d)")),
    }
}

/// Converts a .focus YAML file's raw routing_tier/max_routing_tier (the number
/// 1, 2 or 3, or since items.id=762 a ceiling name such as
/// anonymous_preferred; conductor/routing_tier_yaml.rs) to ExternalAccess. An
/// out-of-range value is a LOAD error (items.id=894 B0), not a panic: the same
/// value also arrives through a shared.db customization row, which is
/// unencrypted data, and takes the same parser there (PLAN_762 D2 (a)).
fn external_access_from_routing_tier_yaml(raw: &RoutingTierYaml) -> Result<ExternalAccess, String> {
    raw.to_access()
}

/// Whether a plain local chat reply may be shown as it is written
/// (items.id=1080): one plain generate step that stays on the device, whose text
/// nothing rewrites, holds back or adds to before it is the reply. Decided by
/// the shape of the run, never by which Focus it is. A crisis-flagged turn is
/// shown whole, with its resources (Jason's ruling).
fn local_reply_may_stream(
    step_count: usize,
    step: &ActionDefinition,
    bound: bool,
    access: ExternalAccess,
    crisis: bool,
) -> bool {
    step_count == 1
        && step.step_type == StepType::Generate
        && step.block_stable_id.is_none()
        && step.requirement.is_none()
        && step.store_op.is_none()
        && !step.requires_user_handoff
        && !bound
        && access == ExternalAccess::LocalOnly
        && !crisis
}

/// Bridges an ExternalAccess value down to the numeric execution_tier axis
/// (StepContext.execution_tier: u8 and its downstream consumers --
/// executor.rs, gate1.rs/gate2.rs, abstraction.rs, MemoryBroker::
/// assemble_context(), scan_output()). items.id=529 deliberately left that
/// axis's own >1/>=2/==1/==2 magnitude checks as raw-integer comparisons
/// (items.id=528 Job 2 #2 territory, sequenced after this item) -- this is
/// NOT a legacy-storage round-trip (that concept is retired entirely; see
/// ExternalAccess's own doc comment), just the numeric side of a still-
/// numeric axis that this item's Axis-1 ceiling calc must keep feeding.
///
/// AnonymousPreferred -> 3, matching Unrestricted (items.id=537, decisions.id=820):
/// fail closed. AnonymousPreferred's actual provider eligibility (any
/// provider, anonymous or full-account) matches Unrestricted's exactly
/// (tokens.rs's ExternalAccess doc comment) -- this axis abstracts and
/// gates on reach, not on which provider a run happens to prefer, so a run
/// that may reach a full-account provider must be treated at the same
/// tier as one that always does. This DOES change behavior at the three
/// call sites that distinguish 2 from 3 (items.id=537 consumer audit):
/// privacy/abstraction.rs AbstractionLevel::from_tier (AnonymousPreferred
/// now abstracts at Level3, not Level2), the memory-store tier-eligibility
/// tables (domain_context_store.rs, plan_state_store.rs), and gate3's
/// cross-tier promotion check in executor.rs (next_tier > execution_tier
/// now fires AnonymousRequired -> AnonymousPreferred, and no longer fires
/// AnonymousPreferred -> Unrestricted, since reach is equal and nothing
/// widens). See items.id=537's description for the full audit.
pub(crate) fn execution_tier_ordinal(access: ExternalAccess) -> u8 {
    match access {
        ExternalAccess::LocalOnly => 1,
        ExternalAccess::AnonymousRequired => 2,
        ExternalAccess::AnonymousPreferred => 3,
        ExternalAccess::Unrestricted => 3,
    }
}

/// Already-source-normalized per-step fields, shared between the YAML path
/// (parse_focus_definition(), below) and the DB-composition path
/// (load_focus_definition_from_db(), items.id=496). field_requirements and
/// options_override arrive pre-converted (Vec<{name,scope}> -> HashMap,
/// source Value -> HashMap<String, serde_json::Value>) because that
/// conversion is genuinely source-format-specific (a parsed YAML value vs
/// plain JSON); everything build_action_definition() does with these fields
/// is not.
struct NormalizedRawStep {
    display_name: Option<String>,
    guide_id: Option<String>,
    task_type: Option<String>,
    routing_tier: Option<RoutingTierYaml>,
    requires_user_handoff: Option<bool>,
    step_type: Option<String>,
    output_var: Option<String>,
    prompt_template: Option<String>,
    field_requirements: HashMap<String, FieldRequirement>,
    options_override: HashMap<String, serde_json::Value>,
    /// items.id=879: names an external step's template may use, beyond its own
    /// field_requirements (conductor::declared_inputs). None = declares nothing.
    declared_inputs: Option<Vec<String>>,
}

/// Shared ActionDefinition derivation (items.id=496): the routing_tier ->
/// requires_user_handoff / external_access_override / revisitable math
/// (items.id=439/528/574) is identical regardless of whether a step came
/// from a .focus YAML file or a focus_block_compositions/
/// focus_block_customization row pair -- this is the literal code both
/// paths run, not a re-implementation, which is what "produce the
/// equivalent of today's fixed ActionDefinition sequence" concretely means.
/// block_stable_id/block_customization/schedule_trigger are always None
/// here -- the DB path sets them itself afterward; a YAML-authored step
/// never has them (see load_focus_definition_from_db()).
fn build_action_definition(
    action_id: String,
    default_guide_id: &str,
    raw: NormalizedRawStep,
) -> Result<ActionDefinition, String> {
    // items.id=898: an absent step_type keeps the default, a PRESENT one must
    // parse. It used to become Generate silently when it did not.
    let step_type = match raw.step_type.as_deref() {
        None => StepType::default(),
        Some(s) => s
            .parse::<StepType>()
            .map_err(|e| format!("step '{action_id}': {e}"))?,
    };
    // items.id=898: same rule for task_type. Absent is "general"; a present value
    // must be one of the measured task types or "general".
    let task_type = match raw.task_type {
        None => crate::conductor::model_block::config::GENERAL_TASK_TYPE.to_owned(),
        Some(t) => {
            if !crate::conductor::model_block::config::is_valid_task_type(&t) {
                return Err(format!(
                    "step '{action_id}': unknown task_type '{t}'. Must be one of: {}",
                    crate::conductor::model_block::config::valid_task_types().join(" | ")
                ));
            }
            t
        }
    };

    // items.id=439 (Part 6c/6d), corrected by items.id=528 Phase 2:
    // requires_user_handoff and external_access_override are independently
    // derived, not coupled through each other -- see parse_focus_definition's
    // historical comment (git blame) for the full reasoning; unchanged by
    // this extraction.
    let raw_routing_tier = raw.routing_tier.unwrap_or(RoutingTierYaml::Number(1));
    // items.id=762: "== 3" is now "3 or unrestricted"; the same for every number.
    let requires_user_handoff = raw
        .requires_user_handoff
        .unwrap_or(raw_routing_tier.is_unrestricted());
    let routing_tier = external_access_from_routing_tier_yaml(&raw_routing_tier)
        .map_err(|e| format!("step '{action_id}': {e}"))?;
    let external_access_override = if routing_tier == ExternalAccess::Unrestricted {
        None
    } else {
        Some(routing_tier)
    };
    let revisitable = step_type.default_revisitable();

    Ok(ActionDefinition {
        display_name: raw.display_name.unwrap_or_else(|| action_id.clone()),
        guide_id: raw.guide_id.unwrap_or_else(|| default_guide_id.to_owned()),
        task_type,
        routing_tier,
        step_type,
        output_var: raw.output_var,
        prompt_template: raw.prompt_template.unwrap_or_default(),
        field_requirements: raw.field_requirements,
        options_override: raw.options_override,
        external_access_override,
        requires_user_handoff,
        revisitable,
        block_stable_id: None,
        block_customization: None,
        schedule_trigger: None,
        guard: None,
        declared_inputs: raw.declared_inputs.unwrap_or_default(),
        store_op: None,
        and_guards: Vec::new(),
        requirement: None,
        action_id,
    })
}

/// items.id=894 B0: the statuses at which focus_runs.user_input is cleared, because
/// the run can no longer resume. Every writer of one of these statuses uses this
/// list (write_focus_run_record, output_store::set_focus_run_status and
/// cancel_run via output_store::USER_INPUT_CLEARED_STATUSES).
pub(crate) fn user_input_is_cleared_at(status: &str) -> bool {
    crate::persistence::output_store::USER_INPUT_CLEARED_STATUSES.contains(&status)
}

/// Convert RawFocusFile -> FocusDefinition.
/// Replaces Python's hand-written _parse_focus_definition() with serde-saphyr.
/// Applies the same shims: guide_id inheritance, output_types->output_type,
/// field_requirements list -> HashMap.
fn parse_focus_definition(raw: RawFocusFile) -> Result<FocusDefinition, LifecycleError> {
    let focus_id = raw.id.unwrap_or_default();

    // Focus-level guides list: first entry is the step default (COMPATIBILITY shim).
    // conductor-brief declares guides at focus level; ActionDefinition still requires
    // a guide_id per step. When multi-guide Focuses exist, per-step guide_id required.
    let default_guide_id = raw
        .guides
        .as_ref()
        .and_then(|v| v.first())
        .cloned()
        .unwrap_or_default();

    // output_types (plural, conductor-brief preferred) -> single output_type.
    // Falls back to legacy output_type key, then "general".
    let output_type = raw
        .output_types
        .as_ref()
        .and_then(|v| v.first())
        .cloned()
        .or(raw.output_type)
        .unwrap_or_else(|| "general".to_owned());

    // Version: YAML may parse "1.0" as float Number. str(value) in Python.
    let version = match raw.version {
        Some(serde_json::Value::String(s)) => s,
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(_) | None => "1.0".to_owned(),
    };

    let suggest_in_focuses = raw.suggest_in_focuses.unwrap_or_default();

    // decisions.id=513: generic_title_template, defaulting to a platform-
    // wide generic string when the Focus declares no display_config section
    // at all (every existing .focus file in this repo, as of items.id=175 —
    // this default keeps them all parsing unchanged).
    //
    // decisions.id=712: high_priority_trigger, parsed alongside it since
    // both live under the same display_config section. A malformed offset
    // string fails the whole Focus load, matching step-validation behavior.
    let (generic_title_template, high_priority_trigger) = match raw.display_config {
        Some(dc) => {
            let title = dc
                .generic_title_template
                .unwrap_or_else(|| "Hidden item".to_owned());
            let trigger = match dc.high_priority_trigger {
                Some(t) => {
                    let offset = parse_offset(&t.offset).map_err(|e| {
                        LifecycleError::ValidationFailed(format!(
                            "display_config.high_priority_trigger.offset: {e}"
                        ))
                    })?;
                    Some(HighPriorityTrigger {
                        anchor_field: t.anchor_field,
                        offset,
                    })
                }
                None => None,
            };
            (title, trigger)
        }
        None => ("Hidden item".to_owned(), None),
    };

    let mut steps: Vec<ActionDefinition> = Vec::new();
    if let Some(raw_steps) = raw.steps {
        for (action_id_key, raw_step) in raw_steps {
            // field_requirements: list of {name, scope} -> HashMap<String, FieldRequirement>
            let field_requirements = raw_step
                .field_requirements
                .unwrap_or_default()
                .into_iter()
                .filter_map(|fr| {
                    fr.scope
                        .parse::<FieldRequirement>()
                        .ok()
                        .map(|req| (fr.name, req))
                })
                .collect::<HashMap<_, _>>();

            // options_override: YAML map -> HashMap<String, serde_json::Value>.
            // The field is read straight into a serde_json::Value.
            let options_override = raw_step
                .options_override
                .and_then(|jv| {
                    if let serde_json::Value::Object(map) = jv {
                        Some(map.into_iter().collect::<HashMap<_, _>>())
                    } else {
                        None
                    }
                })
                .unwrap_or_default();

            // items.id=439 (Part 6c/6d), corrected by items.id=528 Phase 2:
            // requires_user_handoff authored directly via the step's own
            // .focus YAML field (added this pass) when present; falls back
            // to raw_routing_tier == 3 when absent -- byte-identical for
            // every .focus file authored before this field existed (none of
            // the 4 shipped Focuses use routing_tier: 3). See
            // build_action_definition() for the rest of the derivation
            // (items.id=496 extracted it for reuse by the DB-composition
            // path) -- external_access_override deliberately NOT gated on
            // requires_user_handoff (the two conditions used to always
            // coincide; see git blame for the full historical reasoning).
            steps.push(
                build_action_definition(
                    action_id_key.clone(),
                    &default_guide_id,
                    NormalizedRawStep {
                        display_name: raw_step.display_name,
                        guide_id: raw_step.guide_id,
                        task_type: raw_step.task_type,
                        routing_tier: raw_step.routing_tier,
                        requires_user_handoff: raw_step.requires_user_handoff,
                        step_type: raw_step.step_type,
                        output_var: raw_step.output_var,
                        prompt_template: raw_step.prompt_template,
                        field_requirements,
                        options_override,
                        declared_inputs: raw_step.declared_inputs,
                    },
                )
                .map_err(|e| {
                    LifecycleError::ValidationFailed(format!("Focus '{focus_id}': {e}"))
                })?,
            );
        }
    }

    let max_routing_tier = external_access_from_routing_tier_yaml(
        &raw.max_routing_tier.unwrap_or(RoutingTierYaml::Number(1)),
    )
    .map_err(|e| {
        LifecycleError::ValidationFailed(format!("Focus '{focus_id}': max_routing_tier: {e}"))
    })?;

    let collection_posture = match raw.collection_posture.as_deref() {
        None => CollectionPosture::default(),
        Some(s) => CollectionPosture::parse(s).ok_or_else(|| {
            LifecycleError::ValidationFailed(format!(
                "Focus '{focus_id}': collection_posture must be per_field or focus_level"
            ))
        })?,
    };

    Ok(FocusDefinition {
        display_name: raw.display_name.unwrap_or_else(|| focus_id.clone()),
        description: raw.description.unwrap_or_default(),
        // items.id=439 (Part 6, Jason's three-way-fold resolution): the
        // Focus-author structural ceiling, folded into FocusRun's
        // _focus_external_access alongside focus_settings.max_permitted_tier
        // -- see authorize() below. items.id=529: this field used to be a
        // raw u8 with a separate max_external_access: ExternalAccess field
        // derived from it at parse time (a typed shadow, needed only
        // because this field itself had to stay numeric for the
        // execution_tier calc); now that the field is ExternalAccess
        // natively, that shadow field was a pure duplicate and was removed.
        max_routing_tier,
        multi_source_validation: raw.multi_source_validation.unwrap_or(false),
        focus_id,
        version,
        steps,
        output_type,
        suggest_in_focuses,
        generic_title_template,
        high_priority_trigger,
        collection_posture,
        model_origins: Vec::new(),
    })
}

/// The keys of an ordinary step's customization JSON (RawStepFromDb's fields). The loader
/// ignores any other key (RawStepFromDb has no deny_unknown_fields), so the focus_dev
/// shape check reports one instead (items.id=898). A test pins this list to the struct.
pub(crate) const ORDINARY_STEP_KEYS: &[&str] = &[
    "display_name",
    "guide_id",
    "task_type",
    "routing_tier",
    "requires_user_handoff",
    "step_type",
    "output_var",
    "prompt_template",
    "field_requirements",
    "options_override",
    "declared_inputs",
];

/// items.id=496: DB-composition path's per-step JSON shape -- mirrors
/// RawStep field-for-field except options_override, which is JSON-native
/// here (no YAML value conversion needed -- the source is already
/// JSON, unlike a .focus file). Deserialized from
/// focus_block_customization.customization when a composition row's
/// block_stable_id is NULL (see load_focus_definition_from_db(), below).
#[derive(Deserialize, Default)]
struct RawStepFromDb {
    display_name: Option<String>,
    guide_id: Option<String>,
    task_type: Option<String>,
    routing_tier: Option<RoutingTierYaml>,
    requires_user_handoff: Option<bool>,
    step_type: Option<String>,
    output_var: Option<String>,
    prompt_template: Option<String>,
    field_requirements: Option<Vec<RawFieldRequirement>>,
    options_override: Option<serde_json::Value>,
    // items.id=879: see RawStep::declared_inputs.
    declared_inputs: Option<Vec<String>>,
}

/// items.id=496: the DB-composition path. Returns Ok(None) when no
/// `focuses` row exists for `focus_id` in shared.db -- the signal
/// load_focus_definition() (below) uses to fall back to the .focus YAML
/// file, not an error. Every YAML-authored Focus has no such row
/// (decisions.id=595 explicitly defers migrating the shipped 5 -- see
/// shared_021.sql's own header comment), so this is a pure no-op for all of
/// them today.
///
/// A composition row with block_stable_id NULL runs its customization JSON
/// through the exact same build_action_definition() helper
/// parse_focus_definition() uses for a YAML step -- this IS what "produce
/// the equivalent of today's fixed ActionDefinition sequence" means: literal
/// code reuse, not a re-implementation (items.id=496 judgment calls 2/5).
/// A composition row with block_stable_id Some(id) must pass three LOAD-time
/// checks, each with its own error (items.id=129):
///   1. mirror membership: `id` is in shared.db's building_blocks mirror as
///      an inline_composable block (items.id=496 judgment call 7);
///   2. handler existence: conductor::block_dispatch::block_handler(id) is
///      Some -- a cataloged block with no compiled-in handler fails here, not
///      mid-run;
///   3. customization: the row's JSON parses into the handler's typed,
///      deny_unknown_fields struct (BlockHandler::validate).
///
/// The validated JSON is then carried on the step for execute_step(), which
/// dispatches through the same block_handler() registry.
pub(crate) async fn load_focus_definition_from_db(
    pool: &sqlx::SqlitePool,
    focus_id: &str,
) -> Result<Option<FocusDefinition>, LifecycleError> {
    use crate::persistence::focus_composition_store as store;

    let Some(focus_row) = store::get_focus(pool, focus_id)
        .await
        .map_err(LifecycleError::Database)?
    else {
        return Ok(None);
    };

    let max_routing_tier = focus_row
        .max_routing_tier
        .parse::<ExternalAccess>()
        .map_err(LifecycleError::ValidationFailed)?;

    let high_priority_trigger = parse_optional_trigger(
        focus_id,
        None,
        focus_row.high_priority_trigger_anchor_field,
        focus_row.high_priority_trigger_offset,
    )?;

    let composition_rows = store::list_compositions(pool, focus_id)
        .await
        .map_err(LifecycleError::Database)?;

    // No `guides` column on `focuses` (items.id=496 scope: a composition
    // row's customization JSON is expected to name guide_id explicitly --
    // there is no per-step YAML shorthand to preserve here). Falls back to
    // the empty default RawFocusFile.guides == None already uses.
    let default_guide_id = "";

    let mut steps = Vec::with_capacity(composition_rows.len());
    let mut model_origins: Vec<crate::conductor::model_block::ModelOrigin> = Vec::new();
    for row in composition_rows {
        let schedule_trigger = parse_optional_trigger(
            focus_id,
            Some(&row.action_id),
            row.schedule_trigger_anchor_field,
            row.schedule_trigger_offset,
        )?;

        // items.id=878: an unparseable guard, an unknown operator or a
        // malformed value each fail LOAD here with their own message. Whether
        // the guard's variable exists is checked below, over the whole row list.
        let guard = guard::Guard::from_columns(
            row.guard_var.as_deref(),
            row.guard_op.as_deref(),
            row.guard_value.as_deref(),
        )
        .map_err(|e| {
            LifecycleError::ValidationFailed(format!(
                "Focus '{focus_id}' step '{}': {e}",
                row.action_id
            ))
        })?;

        // items.id=889: the AND-guard clause list (shared_042.sql). Each clause
        // is parsed with the same operators as the single guard, the total over
        // both is capped, and a malformed list fails LOAD with its own message.
        let and_guards = guard::parse_clauses(row.guard_clauses.as_deref())
            .and_then(|clauses| {
                guard::check_clause_total(guard.as_ref(), &clauses)?;
                Ok(clauses)
            })
            .map_err(|e| {
                LifecycleError::ValidationFailed(format!(
                    "Focus '{focus_id}' step '{}': {e}",
                    row.action_id
                ))
            })?;

        // items.id=887: the typed store-writer columns. A malformed one fails
        // LOAD here with its own message, as a malformed guard does.
        let store_writer = store_op::StoreOp::from_columns(
            row.store_op.as_deref(),
            row.store_target.as_deref(),
            row.store_args.as_deref(),
        )
        .map_err(|e| {
            LifecycleError::ValidationFailed(format!(
                "Focus '{focus_id}' step '{}': {e}",
                row.action_id
            ))
        })?;

        // A writer is neither a model step nor a cataloged block: it is built
        // here, guard and all, and the rest of the loop is for the other two.
        if let Some(op) = store_writer {
            let mut step = store_writer_step(
                focus_id,
                &row.action_id,
                row.block_stable_id.is_some(),
                schedule_trigger.is_some(),
                &row.customization,
                default_guide_id,
                op,
            )?;
            step.guard = guard;
            step.and_guards = and_guards;
            steps.push(step);
            continue;
        }

        let mut step = match &row.block_stable_id {
            None => {
                let raw_step: RawStepFromDb =
                    serde_json::from_str(&row.customization).map_err(|e| {
                        LifecycleError::ValidationFailed(format!(
                            "Focus '{focus_id}' step '{}': customization JSON: {e}",
                            row.action_id
                        ))
                    })?;
                let field_requirements = raw_step
                    .field_requirements
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|fr| {
                        fr.scope
                            .parse::<FieldRequirement>()
                            .ok()
                            .map(|req| (fr.name, req))
                    })
                    .collect::<HashMap<_, _>>();
                let options_override = raw_step
                    .options_override
                    .and_then(|v| {
                        if let serde_json::Value::Object(map) = v {
                            Some(map.into_iter().collect::<HashMap<_, _>>())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_default();
                build_action_definition(
                    row.action_id.clone(),
                    default_guide_id,
                    NormalizedRawStep {
                        display_name: raw_step.display_name,
                        guide_id: raw_step.guide_id,
                        task_type: raw_step.task_type,
                        routing_tier: raw_step.routing_tier,
                        requires_user_handoff: raw_step.requires_user_handoff,
                        step_type: raw_step.step_type,
                        output_var: raw_step.output_var,
                        prompt_template: raw_step.prompt_template,
                        field_requirements,
                        options_override,
                        declared_inputs: raw_step.declared_inputs,
                    },
                )
                .map_err(|e| LifecycleError::ValidationFailed(format!("Focus '{focus_id}': {e}")))?
            }
            Some(stable_id) => {
                // Check 1: mirror membership.
                if !store::is_inline_composable_block(pool, stable_id)
                    .await
                    .map_err(LifecycleError::Database)?
                {
                    return Err(LifecycleError::ValidationFailed(format!(
                        "Focus '{focus_id}' step '{}': block_stable_id '{stable_id}' is not in \
                         the building_blocks mirror as an inline_composable block",
                        row.action_id
                    )));
                }
                // Check 2: registration, distinct from membership (items.id=894:
                // one lookup for every kind of block).
                use crate::conductor::block_dispatch::{registered_block, RegisteredBlock};
                let Some(registered) = registered_block(stable_id) else {
                    return Err(LifecycleError::ValidationFailed(format!(
                        "Focus '{focus_id}' step '{}': block '{stable_id}' is cataloged but has \
                         no compiled-in handler",
                        row.action_id
                    )));
                };
                let block_customization: serde_json::Value =
                    serde_json::from_str(&row.customization).map_err(|e| {
                        LifecycleError::ValidationFailed(format!(
                            "Focus '{focus_id}' step '{}': customization JSON: {e}",
                            row.action_id
                        ))
                    })?;
                match registered {
                    RegisteredBlock::Pure(handler) => {
                        // Check 3: the handler's typed customization struct.
                        (handler.validate)(&block_customization).map_err(|e| {
                            LifecycleError::ValidationFailed(format!(
                                "Focus '{focus_id}' step '{}': block '{stable_id}' customization: {e}",
                                row.action_id
                            ))
                        })?;
                        // LLM-generate-shaped fields are unused for a real block
                        // (items.id=496 judgment call 5) -- execute_step()'s
                        // dispatch on block_stable_id short-circuits before any of
                        // them are read. routing_tier is LocalOnly with no
                        // external_access_override: a block step is never external.
                        ActionDefinition {
                            action_id: row.action_id.clone(),
                            display_name: row.action_id.clone(),
                            guide_id: default_guide_id.to_owned(),
                            task_type: "general".to_owned(),
                            routing_tier: ExternalAccess::LocalOnly,
                            step_type: StepType::default(),
                            output_var: None,
                            prompt_template: String::new(),
                            field_requirements: HashMap::new(),
                            options_override: HashMap::new(),
                            external_access_override: None,
                            requires_user_handoff: false,
                            revisitable: false,
                            block_stable_id: Some(stable_id.clone()),
                            // items.id=903 (decisions.id=963 ruling 3): the stored
                            // values the handler may read, declared so the
                            // declared-inputs lint checks them and seeding reads them.
                            declared_inputs: (handler.declared_inputs)(&block_customization),
                            block_customization: Some(block_customization),
                            schedule_trigger: None,
                            guard: None,
                            store_op: None,
                            and_guards: Vec::new(),
                            requirement: None,
                        }
                    }
                    RegisteredBlock::Model(spec) => {
                        // items.id=894: a MODEL block is parsed (typed, no unknown
                        // key, closed vocabularies, the EXTERNAL_MODEL_BLOCKS_ALLOWED
                        // range rule) and EXPANDED into an ordinary step, which then
                        // goes through every lint below like any other row. The step
                        // is clamped to this Focus's own ceiling.
                        let fail = |e: String| {
                            LifecycleError::ValidationFailed(format!(
                                "Focus '{focus_id}' step '{}': block '{stable_id}': {e}",
                                row.action_id
                            ))
                        };
                        let parsed = (spec.parse)(
                            &block_customization,
                            crate::conductor::model_block::EXTERNAL_MODEL_BLOCKS_ALLOWED,
                        )
                        .map_err(fail)?;
                        let expanded = (spec.expand)(
                            &parsed,
                            &crate::conductor::model_block::ExpandInput {
                                action_id: &row.action_id,
                                focus_ceiling: max_routing_tier,
                                settings: None,
                                external_allowed:
                                    crate::conductor::model_block::EXTERNAL_MODEL_BLOCKS_ALLOWED,
                                document_type: None,
                                envelope_override: None,
                                registry: None,
                            },
                        )
                        .map_err(fail)?;
                        // items.id=897: kept so a run start can re-expand the row.
                        model_origins.push(crate::conductor::model_block::ModelOrigin {
                            action_id: row.action_id.clone(),
                            stable_id: stable_id.clone(),
                            parsed,
                        });
                        expanded
                    }
                    RegisteredBlock::Render(spec) => {
                        // items.id=387: a RENDER block (cb-15) is parsed (typed, no
                        // unknown key, declared inputs only, no refused system token)
                        // and becomes one LocalOnly block row that carries its own
                        // template and declared inputs, so the declared-inputs lint
                        // (which treats it as external), the taint closure and the
                        // seed requirements read exactly what the renderer will use.
                        let cfg = (spec.parse)(&block_customization).map_err(|e| {
                            LifecycleError::ValidationFailed(format!(
                                "Focus '{focus_id}' step '{}': block '{stable_id}': {e}",
                                row.action_id
                            ))
                        })?;
                        crate::conductor::handoff_render::expand(
                            &cfg,
                            &row.action_id,
                            block_customization.clone(),
                            default_guide_id,
                        )
                    }
                }
            }
        };
        step.schedule_trigger = schedule_trigger;
        // items.id=903 (constraint 1, decisions.id=963 ruling 1): a model block's
        // expansion carries its own required-input clauses (empty for every other
        // row). They are MERGED ahead of the row's clauses, never overwritten, and
        // the merged set is capped like a row's own list.
        let block_clauses = std::mem::take(&mut step.and_guards);
        step.and_guards = crate::conductor::model_block::merge_block_clauses(
            &block_clauses,
            guard.as_ref(),
            and_guards,
        )
        .map_err(|e| {
            LifecycleError::ValidationFailed(format!(
                "Focus '{focus_id}' step '{}': with the block's own required-input guard: {e}",
                step.action_id
            ))
        })?;
        step.guard = guard;
        steps.push(step);
    }

    // Guard and placement analysis (items.id=878 over items.id=129). Guard
    // variables must come from an earlier row, and every PATH through the
    // guards must hold: no unreachable row, no empty path, a router has a
    // fallback row, and the block-placement rule against the next EXECUTED row.
    //
    // Block placement (items.id=129): a block step's recorded content is its
    // verdict, and last_output() feeds both OUTPUT and the handoff-pause draft,
    // so a block must be followed by an ordinary local step: never last, never
    // directly before an external or handoff step. An unguarded Focus has one
    // path, which is every row in order, so this is the Stage 1 rule unchanged.
    //
    // items.id=879: the declared-inputs lint runs first, so an undeclared name
    // in an external step is reported as that and not as a placement failure.
    //
    // items.id=887: the store writers' own cross-row checks run first, so an
    // argument that names a later row's variable or a derived name is reported
    // as that (conductor::store_op).
    store_op::check_composition(
        &steps,
        &row_output_vars(&steps),
        focus_row.collection_posture,
    )
    .map_err(|e| LifecycleError::ValidationFailed(format!("Focus '{focus_id}' {e}")))?;
    lint_declared_inputs(focus_id, &steps)?;
    lint_launch_config(pool, focus_id, &steps, &model_origins, max_routing_tier).await?;
    analyze_guarded_composition(focus_id, &steps)?;

    Ok(Some(FocusDefinition {
        focus_id: focus_id.to_owned(),
        display_name: focus_row.display_name,
        description: focus_row.description,
        version: focus_row.version,
        max_routing_tier,
        steps,
        output_type: focus_row.output_type,
        suggest_in_focuses: focus_row.suggest_in_focuses,
        multi_source_validation: focus_row.multi_source_validation,
        generic_title_template: focus_row.generic_title_template,
        high_priority_trigger,
        collection_posture: focus_row.collection_posture,
        model_origins,
    }))
}

/// items.id=897 (decisions.id=948 point 2): the Focus's launch config is read from
/// shared.db and VALIDATED (launch_config::read_validated is the only way to read
/// it), then every step's use of the launch names is linted against it
/// (launch_config::lint). A Focus with no question has no config, and then no step
/// may name a slot or carry a model-block requirement.
async fn lint_launch_config(
    pool: &sqlx::SqlitePool,
    focus_id: &str,
    steps: &[ActionDefinition],
    origins: &[crate::conductor::model_block::ModelOrigin],
    ceiling: ExternalAccess,
) -> Result<(), LifecycleError> {
    let fail = |m: String| LifecycleError::ValidationFailed(m);
    let registry = crate::conductor::model_block::document_type::registry()
        .map_err(|e| fail(format!("Focus '{focus_id}': {e}")))?;
    let config = crate::conductor::launch_config::read_validated(pool, focus_id, registry)
        .await
        .map_err(|e| fail(format!("Focus '{focus_id}': {e}")))?;
    crate::conductor::launch_config::lint(focus_id, config.as_ref(), steps).map_err(fail)?;
    // items.id=897: every model row against every document type option and every mode
    // profile, so a combination that cannot be applied refuses the Focus here.
    crate::conductor::run_settings::trial_expand(config.as_ref(), origins, ceiling).map_err(fail)
}

/// items.id=878: LOAD analysis of a composition's guards. Returns the number of
/// paths (1 for an unguarded Focus). See conductor::guard for the rules.
fn analyze_guarded_composition(
    focus_id: &str,
    steps: &[ActionDefinition],
) -> Result<usize, LifecycleError> {
    guarded_composition_paths(focus_id, steps).map(|p| p.len())
}

/// items.id=889: analyze_guarded_composition() returning the enumerated paths
/// themselves (rows run and modelled guard variables), for the acceptance
/// report of the six-intent draft.
fn guarded_composition_paths(
    focus_id: &str,
    steps: &[ActionDefinition],
) -> Result<Vec<guard::Path>, LifecycleError> {
    composition_paths(steps)
        .map_err(|e| LifecycleError::ValidationFailed(format!("Focus '{focus_id}' {e}")))
}

/// items.id=906: true when a store writer parses this step's reply (brief_put reads the
/// opening step's JSON): the reply is internal and is not sent to the live view.
fn output_is_parsed_only(steps: &[ActionDefinition], step: &ActionDefinition) -> bool {
    step.output_var.as_deref().is_some_and(|out| {
        steps.iter().any(|s| {
            s.store_op
                .as_ref()
                .is_some_and(|o| o.op == store_op::Op::BriefPut && o.arg_vars().any(|v| v == out))
        })
    })
}

/// guarded_composition_paths() with the analysis error left typed, so the run plan
/// (items.id=901, conductor::run_plan) can tell a path-cap failure from the others and
/// fail closed with its own code. The same enumeration LOAD runs, over the same row
/// shapes: the plan re-runs it and filters the result, it never changes it.
pub(crate) fn composition_paths(
    steps: &[ActionDefinition],
) -> Result<Vec<guard::Path>, guard::CompositionError> {
    let row_vars = row_output_vars(steps);
    let shapes: Vec<guard::RowShape> = steps
        .iter()
        .zip(row_vars.iter())
        .map(|(s, row_var)| guard::RowShape {
            action_id: &s.action_id,
            guards: s.guards(),
            output_var: row_var.as_deref(),
            // items.id=387: the block-placement rule is about a PURE block's advisory
            // verdict. A render block's output is real content (the starter), so it
            // may be last and may precede any row.
            is_block: s.block_stable_id.is_some() && !s.is_render_block(),
            local_and_no_handoff: s.routing_tier == ExternalAccess::LocalOnly
                && !s.requires_user_handoff,
            transparent: s.store_op.is_some(),
            reads: s
                .store_op
                .as_ref()
                .map(|o| o.arg_vars().collect())
                .unwrap_or_default(),
            case_write: s.store_op.as_ref().is_some_and(|o| o.op.writes_case()),
            state_var: s.store_op.as_ref().and_then(|o| o.state_var()),
        })
        .collect();
    guard::analyze_composition_paths(&shapes)
}

/// The variable each row records when it runs, in row order: an ordinary
/// step's non-empty output_var, or a block handler's declared output variable
/// (ActionDefinition.output_var is None for a block row). Shared by the guard
/// analysis (items.id=878) and the declared-inputs lint (items.id=879).
pub(crate) fn row_output_vars(steps: &[ActionDefinition]) -> Vec<Option<String>> {
    steps
        .iter()
        .map(|s| match s.block_stable_id.as_deref() {
            // items.id=387: a render block row records its configured variable.
            Some(_) if s.is_render_block() => s.output_var.clone().filter(|v| !v.is_empty()),
            Some(id) => {
                let handler = crate::conductor::block_dispatch::block_handler(id)?;
                (handler.output_var)(s.block_customization.as_ref()?)
            }
            // items.id=887: a store writer records nothing on the track, but it
            // may publish an id under a pass variable (case_open, delta_record).
            None => match &s.store_op {
                Some(op) => op.published_var().map(str::to_owned),
                None => s.output_var.clone().filter(|v| !v.is_empty()),
            },
        })
        .collect()
}

/// items.id=887: the ActionDefinition of a store-writer row. It is not a model
/// step and not a cataloged block: LocalOnly, no handoff, no template, no output
/// variable of its own. The loader refuses a writer that also cites a block, has
/// a schedule trigger or carries customization, each with its own message.
fn store_writer_step(
    focus_id: &str,
    action_id: &str,
    cites_block: bool,
    has_schedule_trigger: bool,
    customization: &str,
    default_guide_id: &str,
    op: store_op::StoreOp,
) -> Result<ActionDefinition, LifecycleError> {
    let fail = |why: &str| {
        Err(LifecycleError::ValidationFailed(format!(
            "Focus '{focus_id}' step '{action_id}': a store writer {why}"
        )))
    };
    if cites_block {
        return fail("cannot also cite a building block");
    }
    if has_schedule_trigger {
        return fail("cannot carry a schedule trigger");
    }
    let empty = serde_json::from_str::<serde_json::Value>(customization)
        .ok()
        .and_then(|v| v.as_object().map(|o| o.is_empty()))
        .unwrap_or(false);
    if !empty {
        return fail("takes no customization (its arguments are store_args)");
    }
    Ok(ActionDefinition {
        action_id: action_id.to_owned(),
        display_name: action_id.to_owned(),
        guide_id: default_guide_id.to_owned(),
        task_type: "general".to_owned(),
        routing_tier: ExternalAccess::LocalOnly,
        step_type: StepType::default(),
        output_var: None,
        prompt_template: String::new(),
        field_requirements: HashMap::new(),
        options_override: HashMap::new(),
        external_access_override: None,
        requires_user_handoff: false,
        revisitable: false,
        block_stable_id: None,
        block_customization: None,
        schedule_trigger: None,
        guard: None,
        and_guards: Vec::new(),
        requirement: None,
        declared_inputs: Vec::new(),
        store_op: Some(op),
    })
}

/// items.id=879: the declared-inputs lint (conductor::declared_inputs) over a
/// loaded step list, shared by both loaders.
fn lint_declared_inputs(focus_id: &str, steps: &[ActionDefinition]) -> Result<(), LifecycleError> {
    crate::conductor::declared_inputs::lint(steps, &row_output_vars(steps))
        .map_err(|e| LifecycleError::ValidationFailed(format!("Focus '{focus_id}' {e}")))
}

/// Shared anchor_field+offset -> HighPriorityTrigger parse, used by both
/// focuses.high_priority_trigger_* (Focus-level, decisions.id=712) and
/// focus_block_compositions.schedule_trigger_* (per-step, items.id=496 Q2)
/// -- same two-column-or-neither shape, same parse_offset() underneath.
/// `action_id` is None for the Focus-level call, Some for the per-step call;
/// only used to make a validation error message locate the right row.
fn parse_optional_trigger(
    focus_id: &str,
    action_id: Option<&str>,
    anchor_field: Option<String>,
    offset: Option<String>,
) -> Result<Option<HighPriorityTrigger>, LifecycleError> {
    let Some(anchor_field) = anchor_field else {
        return Ok(None);
    };
    let location = match action_id {
        Some(s) => format!("Focus '{focus_id}' step '{s}'"),
        None => format!("Focus '{focus_id}'"),
    };
    let offset_raw = offset.ok_or_else(|| {
        LifecycleError::ValidationFailed(format!(
            "{location}: a schedule/high-priority trigger's anchor_field is set without an offset"
        ))
    })?;
    let offset = parse_offset(&offset_raw).map_err(|e| {
        LifecycleError::ValidationFailed(format!("{location}: trigger offset: {e}"))
    })?;
    Ok(Some(HighPriorityTrigger {
        anchor_field,
        offset,
    }))
}

/// The (action_id, content) pairs the Phase 5 extraction pass reads
/// (extract_candidates). A block step's content is the block's own advisory
/// verdict, not conversation, so it is left out (items.id=129).
///
/// items.id=886 (decisions.id=939 section 3): a TAINTED step is left out too,
/// one whose prompt named a bound name (session or case content) or, through
/// the closure in conductor::taint, a variable derived from one. Case symptoms,
/// device configuration and the like must not come back out of the generic
/// extraction as "facts about the user".
pub(crate) fn extraction_step_outputs(
    task_track: &TaskTrack,
    focus_def: &FocusDefinition,
) -> Vec<(String, String)> {
    let tainted = crate::conductor::taint::taint_closure(
        &focus_def.steps,
        &row_output_vars(&focus_def.steps),
        crate::conductor::declared_inputs::bound_names(),
    )
    .actions;
    task_track
        .steps()
        .iter()
        .filter(|s| {
            !focus_def
                .steps
                .iter()
                .any(|d| d.action_id == s.action_id && d.block_stable_id.is_some())
        })
        .filter(|s| !tainted.contains(&s.action_id))
        .map(|s| (s.action_id.clone(), s.content.clone()))
        .collect()
}

/// Parse the text of a `.focus` file into a FocusDefinition. The one place
/// YAML text enters the loader (load_focus_definition and the golden tests
/// both go through it).
fn parse_focus_text(text: &str) -> Result<FocusDefinition, LifecycleError> {
    if text.len() > MAX_FOCUS_FILE_BYTES {
        return Err(LifecycleError::ValidationFailed(format!(
            "Focus file is too large (over {MAX_FOCUS_FILE_BYTES} bytes)"
        )));
    }
    let raw: RawFocusFile = serde_saphyr::from_str_with_options(text, focus_yaml_options())
        .map_err(|e| LifecycleError::YamlParse(e.to_string()))?;
    parse_focus_definition(raw)
}

/// Largest .focus file the loader will parse, in bytes. The shipped files are
/// about 6 KiB at most. serde-saphyr's budget does not cap an in-memory
/// string's size (only reader input), so the cap is applied here first.
const MAX_FOCUS_FILE_BYTES: usize = 256 * 1024;

/// Parser options for .focus files (items.id=733, RUSTSEC-2024-0449).
///
/// A .focus file is trusted data that ships with the app, but a Focus can also
/// be user-composed, so the parser runs under explicit limits and any breach
/// is an Err, never a panic or an unbounded allocation:
///   max_depth 16 and flow_nesting_limit 16 (shipped files nest about 5 deep),
///   max_events 50_000 and max_nodes 20_000 (a 256 KiB file cannot reach
///   either by accident), max_total_scalar_bytes 256 KiB, max_documents 1,
///   at most 64 aliases and 64 anchors (the shipped files use none),
///   max_total_comment_bytes 256 KiB.
/// Behaviour matches the serde_yaml 0.9 parser this replaces: a duplicate key
/// is an error, `<<` is an ordinary key (no merge expansion), and only
/// `true` and `false` are booleans, so a word such as `yes` stays a string.
/// Parse errors carry no source snippet, so an authored prompt is never
/// echoed back in an error message.
fn focus_yaml_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        budget: serde_saphyr::budget! {
            max_depth: 16,
            flow_nesting_limit: 16,
            max_events: 50_000,
            max_nodes: 20_000,
            max_total_scalar_bytes: 256 * 1024,
            max_total_comment_bytes: 256 * 1024,
            max_documents: 1,
            max_aliases: 64,
            max_anchors: 64,
        },
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::Error,
        merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
        strict_booleans: true,
        with_snippet: false,
    }
}

/// Parse and validate a Focus definition by focus_id — tries shared.db's
/// composition tables first (items.id=496), falling back to the .focus
/// YAML file when no `focuses` row exists (every Focus shipped before this
/// item, unconditionally). No FocusRun construction required for either
/// path. Extracted from FocusRun::load() (items.id=236) so callers that
/// only need a FocusDefinition (e.g. commands::active_board::
/// get_active_board) aren't forced to construct a full FocusRun (11
/// constructor args) just to read display_config.
pub async fn load_focus_definition(
    pool: &sqlx::SqlitePool,
    focus_id: &str,
) -> Result<FocusDefinition, LifecycleError> {
    if let Some(mut focus_def) = load_focus_definition_from_db(pool, focus_id).await? {
        // items.id=129: a shipped Focus also exists as a bundled .focus file.
        // The loader takes the STRICTER of the DB row's max_routing_tier and
        // the bundled file's, so a wrong seed row (or a tampered shared.db,
        // which is unencrypted) can narrow a shipped Focus's ceiling but can
        // never widen it. Only the bundled and dev-source roots count: the
        // community directory is not a shipped source. A Focus with no
        // bundled file (a composition-authored one) is not cross-checked. A
        // bundled file that cannot be read or parsed fails the load rather
        // than silently skipping the check.
        if let Some(path) = find_shipped_focus_file(focus_id) {
            let text = tokio::fs::read_to_string(&path).await?;
            let shipped = parse_focus_text(&text)?;
            focus_def.max_routing_tier =
                ExternalAccess::min(focus_def.max_routing_tier, shipped.max_routing_tier);
        }
        // items.id=878: and the bundled tier manifest (conductor::tier_manifest),
        // which also covers a database-only shipped Focus that has no .focus
        // file to compare against. A focus_id with no manifest entry is held to
        // the most restrictive tier. Strictest of the three wins.
        focus_def.max_routing_tier = crate::conductor::tier_manifest::apply_manifest(
            &focus_def.focus_id,
            focus_def.max_routing_tier,
        );
        for step in &focus_def.steps {
            let errors = validate_step(step);
            if !errors.is_empty() {
                return Err(LifecycleError::ValidationFailed(format!(
                    "Focus '{}' failed validation:\n{}",
                    focus_def.focus_id,
                    errors
                        .iter()
                        .map(|e| format!("  - {e}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                )));
            }
        }
        return Ok(focus_def);
    }

    let focus_file = find_focus_file(focus_id)?;
    let text = tokio::fs::read_to_string(&focus_file).await?;
    let focus_def = parse_focus_text(&text)?;
    // items.id=879: declared-inputs lint on the YAML path (the DB path runs its
    // own inside load_focus_definition_from_db).
    lint_declared_inputs(&focus_def.focus_id, &focus_def.steps)?;
    // items.id=897: the launch-name lint runs on both paths (a YAML template may
    // name a launch slot too).
    lint_launch_config(
        pool,
        &focus_def.focus_id,
        &focus_def.steps,
        &[],
        focus_def.max_routing_tier,
    )
    .await?;
    // items.id=887: store writers are database-only, so a YAML step is never one
    // and this passes trivially. It runs on both paths so that a YAML field that
    // ever populated store_op could not skip the checks.
    store_op::check_composition(
        &focus_def.steps,
        &row_output_vars(&focus_def.steps),
        focus_def.collection_posture,
    )
    .map_err(|e| LifecycleError::ValidationFailed(format!("Focus '{}' {e}", focus_def.focus_id)))?;

    let mut all_errors: Vec<String> = Vec::new();
    for step in &focus_def.steps {
        all_errors.extend(validate_step(step));
    }
    if !all_errors.is_empty() {
        return Err(LifecycleError::ValidationFailed(format!(
            "Focus '{}' failed validation:\n{}",
            focus_def.focus_id,
            all_errors
                .iter()
                .map(|e| format!("  - {e}"))
                .collect::<Vec<_>>()
                .join("\n")
        )));
    }

    Ok(focus_def)
}

/// Directory the bundled core Focus files were installed into. Set once from
/// main.rs's setup() via set_focus_dir(), from the Tauri resource dir
/// (bundle.resources maps app/core_artifacts/focuses/*.focus there, items.id=617).
/// Unset in tests and before setup(), in which case the bundled root is skipped.
static FOCUS_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Records the bundled Focus directory. Second and later calls are ignored
/// (OnceLock) with a warning, mirroring privacy_filter::set_backend_dir.
pub fn set_focus_dir(dir: PathBuf) {
    if FOCUS_DIR.set(dir.clone()).is_err() {
        log::warn!(
            "lifecycle: set_focus_dir({dir:?}) ignored -- already set to {:?}",
            FOCUS_DIR.get()
        );
    }
}

/// DEV-ONLY (items.id=617 removed the release use): the source-tree Focus
/// directory, resolved from CARGO_MANIFEST_DIR baked in at compile time. It
/// names a path on the build machine, so a release build never consults it.
/// It is CARGO_MANIFEST_DIR-relative, not CWD-relative, because `cargo tauri
/// dev` always runs the app with CWD=src-tauri (items.id=316).
#[cfg(debug_assertions)]
fn dev_focus_dir() -> Option<PathBuf> {
    Some(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("app")
            .join("core_artifacts")
            .join("focuses"),
    )
}

#[cfg(not(debug_assertions))]
fn dev_focus_dir() -> Option<PathBuf> {
    None
}

/// The bundled (or, in debug builds, dev source tree) `{focus_id}.focus`, if
/// one exists. Unlike find_focus_file_in this ignores the community directory.
fn find_shipped_focus_file(focus_id: &str) -> Option<PathBuf> {
    let filename = format!("{focus_id}.focus");
    let dev = dev_focus_dir();
    let found = [FOCUS_DIR.get().map(PathBuf::as_path), dev.as_deref()]
        .into_iter()
        .flatten()
        .map(|root| root.join(&filename))
        .find(|candidate| candidate.exists());
    found
}

fn find_focus_file(focus_id: &str) -> Result<PathBuf, LifecycleError> {
    let data_root = crate::providers::utils::get_data_root();
    find_focus_file_in(
        focus_id,
        FOCUS_DIR.get().map(PathBuf::as_path),
        &data_root,
        dev_focus_dir().as_deref(),
    )
}

/// Search order: the bundled resource dir, then data_root/community_artifacts/
/// focuses, then (debug builds only) the source tree. The first root that holds
/// `{focus_id}.focus` wins and is logged at info.
fn find_focus_file_in(
    focus_id: &str,
    bundled_dir: Option<&std::path::Path>,
    data_root: &std::path::Path,
    dev_dir: Option<&std::path::Path>,
) -> Result<PathBuf, LifecycleError> {
    let filename = format!("{focus_id}.focus");
    let community_dir = data_root.join("community_artifacts").join("focuses");

    let roots = [
        ("bundled", bundled_dir),
        ("community", Some(community_dir.as_path())),
        ("dev source tree", dev_dir),
    ];
    for (label, root) in roots {
        let Some(root) = root else { continue };
        let candidate = root.join(&filename);
        if candidate.exists() {
            log::info!("lifecycle: loaded Focus '{focus_id}' from {label} root {root:?}");
            return Ok(candidate);
        }
    }
    Err(LifecycleError::FocusNotFound(focus_id.to_owned()))
}

// ---------------------------------------------------------------------------
// FocusDefinition
// ---------------------------------------------------------------------------

/// Internal representation of a parsed .focus YAML file.
/// Populated during Phase 1 LOAD. Immutable thereafter.
/// Python oracle: FocusDefinition frozen dataclass in conductor/lifecycle.py.
///
/// brief: block intentionally absent — deserialized during parsing but never
/// stored or wired to runtime behavior (D6-343).
#[derive(Debug, Clone)]
pub struct FocusDefinition {
    pub focus_id: String,
    pub display_name: String,
    pub description: String,
    pub version: String,
    /// items.id=439 (Part 6, Jason's three-way-fold resolution): the
    /// Focus-author structural ceiling. See FocusRun's
    /// _focus_external_access field for how it combines with
    /// focus_settings.max_permitted_tier. items.id=529: retyped from a raw
    /// u8 to ExternalAccess directly (removing the separate
    /// max_external_access shadow field this used to require).
    pub max_routing_tier: ExternalAccess,
    pub steps: Vec<ActionDefinition>,
    /// items.id=897: the parsed rows of this Focus's model blocks, so a run start can
    /// re-expand them with the run's launch answers (conductor::run_settings). Empty
    /// for a Focus with no model block and for a YAML Focus.
    pub model_origins: Vec<crate::conductor::model_block::ModelOrigin>,
    pub output_type: String,
    pub suggest_in_focuses: Vec<String>,
    pub multi_source_validation: bool,
    /// decisions.id=513 (D6-471), items.id=175. Declared in the .focus
    /// file's display_config section; defaults to a platform-wide generic
    /// string when the Focus declares none. Not yet consumed by any caller
    /// -- get_active_board and other Ambient-surface renderers wiring this
    /// in is a separate, later task (this field only carries the value
    /// through parsing).
    pub generic_title_template: String,
    /// decisions.id=712. Active Board high-priority section trigger,
    /// declared once per Focus type in display_config. None when the type
    /// declares no anchor date (most types — see IA_SPEC 2a's collapse-
    /// when-empty behavior). No .focus file in this repo declares one yet;
    /// consumed by commands::active_board::get_active_board.
    pub high_priority_trigger: Option<HighPriorityTrigger>,
    /// items.id=920 (decisions.id=944): whether the Focus needs the one setup
    /// consent before its store writers may write. Declared by the Focus (the
    /// `focuses` row, or the .focus key `collection_posture`), default
    /// PerField, never "not required". FocusLevel Focuses are gated in
    /// execute_store_writer.
    pub collection_posture: CollectionPosture,
}

/// decisions.id=712: a Focus type's Active Board high-priority section
/// trigger — a signed time offset relative to that type's own anchor date
/// field (identified by anchor_field, a key into a Topic's extra_metadata).
#[derive(Debug, Clone, PartialEq)]
pub struct HighPriorityTrigger {
    pub anchor_field: String,
    pub offset: Duration,
}

impl HighPriorityTrigger {
    /// One-sided window: true from anchor+offset onward, no upper bound.
    /// Exit happens via the topic's own lifecycle transition (e.g. marked
    /// complete), not via the clock — see items.id=236 plan judgment call 4.
    pub fn is_active(&self, anchor: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        now >= anchor + self.offset
    }
}

// ---------------------------------------------------------------------------
// RunResult
// ---------------------------------------------------------------------------

/// Structured outcome of a focus run or phase call.
/// Python oracle: RunResult dataclass in conductor/lifecycle.py.
#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub focus_run_id: String,
    pub status: String,
    pub output_id: Option<String>,
    pub output_content: Option<String>,
    pub failure: Option<FailureResult>,
    /// R1 crisis-handling floor (decisions.id=607, items.id=265, items.id=297):
    /// Some(crisis::resource_block()) iff crisis_floor_triggered was set on
    /// this run, at every construction site reachable from EXECUTE (cloud_frontier
    /// boundary, handle_step_failure(), output()). Phase 1/2 (LOAD/AUTHORIZE)
    /// failure paths deliberately do not populate this — see crisis.rs module
    /// doc for the scope boundary.
    pub crisis_resource_block: Option<String>,
}

// ---------------------------------------------------------------------------
// RunStatusPayload
// ---------------------------------------------------------------------------

/// Push event payload for the "run-status-update" Tauri event.
/// Emitted at step boundaries and phase transitions via AppHandle::emit().
/// Python oracle: N/A — Rust-only IPC push event (no Python equivalent).
/// IPC surface: HANDOFF_IPC_SURFACE.md push event — confirm event name on
/// IPC wire-up in Layer 8.
#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct RunStatusPayload {
    pub focus_run_id: String,
    pub status: String,
    pub current_step: usize,
    pub total_steps: usize,
    /// Step display name for frontend progress rendering, e.g. "Running: Generate outline".
    /// None during phase transitions (initialize, output, cleanup, error handlers)
    /// where no specific step is active. Some(&step.display_name) at each step boundary.
    /// IPC surface: HANDOFF_IPC_SURFACE.md push event — align with frontend on field name.
    pub step_display_name: Option<String>,
    /// The just-completed step's real generated content (TaskStep.content),
    /// for ChatPane.tsx's staged/incremental reveal (items.id=245-ish).
    /// Some(...) only on the step-COMPLETION emission inside the EXECUTE
    /// loop (execute() below, right after execute_step() succeeds) — every
    /// other emit_status call site, including the step-START announcement
    /// that fires at the top of the same loop iteration, passes None here.
    pub step_content: Option<String>,
    /// R1 crisis-handling floor (items.id=297): mirrors RunResult's field of
    /// the same name, carried over the live "run-status-update" push event so
    /// the frontend can show the block the moment a run pauses/fails, without
    /// waiting on the awaited IPC call that never actually carries RunResult
    /// back to the UI on any current call path (see lifecycle.rs's
    /// handle_step_failure() and the cloud_frontier boundary in execute()). Some(...)
    /// only on the same emit call as a "failed"/"awaiting_user" transition
    /// for a crisis-flagged run; None otherwise.
    pub crisis_resource_block: Option<String>,
    /// Cross-Persona entity_facts omitted from this run's context
    /// (decisions.id=815, items.id=27) — declined, or caught by the
    /// documented pre-run-query/INITIALIZE-read race decisions.id=639
    /// accepts. Same "travels over the live push event" rationale as
    /// crisis_resource_block above: RunResult never reaches the frontend on
    /// any current call path (submit_focus_run spawns-and-forgets it;
    /// send_message awaits it internally but returns Vec<MessageInfo>, not
    /// RunResult). Empty when nothing was omitted. Populated from
    /// self.personal_track — see emit_status_with_content.
    pub provenance_omissions: Vec<crate::conductor::types::OmittedCrossPersonaFact>,
    /// items.id=735 (decisions.id=883): Gate 2 found a withheld personal value
    /// in the just-completed step's reply. A plain, non-blocking notice; the
    /// reply is intact and the run continues. Some(true) only on the
    /// step-COMPLETION emission of a flagged step, None on every other emit.
    /// Read from the step's TaskStep, so it travels with the content it
    /// concerns.
    pub personal_flagged: Option<bool>,
    /// items.id=735: the flagged reply's disclosure-log entry could not be
    /// written. Some(true) only alongside personal_flagged, None otherwise.
    pub audit_unavailable: Option<bool>,
    /// items.id=904: why the run parked, as a registered code (spend::codes::Code::as_str,
    /// one of the run_park families) and nothing else: no parameter, no text. Some only on
    /// the "awaiting_user" emit that follows a park in handle_step_failure (the same park
    /// get_run_park reads back); None on every other emit. The screen maps it to a stop
    /// notice. commands/consent.rs's raw emit leaves it absent (D6 A).
    pub park_code: Option<String>,
    /// items.id=902 rider (decisions.id=965, design D4 C plus A): how many guarded rows
    /// this pass has passed over so far (their guard was false). DIAGNOSTICS ONLY: the
    /// screen never shows a step total, and total_steps still counts every row of the
    /// definition. A skipped row emits nothing, so the count shows on the next emit.
    /// It counts this process's pass: a resume starts again at 0.
    pub skipped_steps: usize,
}

// ---------------------------------------------------------------------------
// Module-local DB helpers (private)
// ---------------------------------------------------------------------------

/// Open outputs.db with SQLCipher key for focus_run and snapshot table access.
/// Python oracle: open_outputs_db(user_id, persona_id, key_hex) context manager.
async fn open_outputs_db(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<SqliteConnection, LifecycleError> {
    crate::auth::epoch_guard::ensure_current(user_id).await?;
    let path = db_path_outputs(user_id, persona_id)?;

    if !path.exists() {
        crate::persistence::migrations::migrate_outputs_db(user_id, persona_id, key_hex)
            .await
            .map_err(|e| LifecycleError::DatabaseMigration(e.to_string()))?;
    }

    let db_key = crate::auth::subkeys::db_key_hex(
        user_id,
        key_hex,
        crate::auth::subkeys::DbPurpose::Outputs,
        persona_id,
    )?;
    let conn = connect_options_encrypted(&path, &db_key)?
        .create_if_missing(false)
        .pragma("busy_timeout", "5000")
        .connect()
        .await?;
    Ok(conn)
}

// ---------------------------------------------------------------------------
// FocusRun
// ---------------------------------------------------------------------------

/// Orchestrates a single focus run through all seven lifecycle phases.
///
/// Owns PersonalTrack, TaskTrack, and SharedStateTrack (D6-342 actor model).
/// Single Tokio task — no cross-task sharing, no Arc<Mutex<>> for track ownership.
///
/// current_step: usize — explicit step index, not an implicit counter (D6-347).
///   Persisted to checkpoint; makes mid-run resume correct by construction.
///
/// app_handle: None in tests; Some in production.
///   When Some: emits run_status_update push events at step boundaries (D6-345).
///   When None: emit is a silent no-op; step progress is logged via log::debug.
///
/// privacy_gateway: PrivacyGateway<L> — L defaults to SqliteDisclosureLogger.
///   Production gets the concrete, disclosure_log-table-backed logger by
///   default (items.id=173). Tests inject FocusRun<TestLogger> or
///   FocusRun<NoopLogger> explicitly. See the module doc comment's
///   "Privacy gateway" section for the full rationale.
/// items.id=888 (F7): what rehydrate_focus_run read and the resume rests on: the run's
/// status and the id of its latest snapshot (None when it had none).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResumeBasis {
    pub(crate) status: String,
    pub(crate) snapshot_id: Option<String>,
}

pub struct FocusRun<L: DisclosureLoggerForRun = SqliteDisclosureLogger> {
    // Constructor parameters
    pub user_id: String,
    pub persona_id: String,
    pub focus_id: String,
    /// shared.db pool (items.id=483) -- every shared.db read this struct's
    /// methods make (focus_settings/personas tier ceiling, provider/
    /// preference lookups, artifact_versions) goes through this, replacing
    /// what used to be per-call open_instance_db() connections.
    pub pool: sqlx::SqlitePool,
    pub scheduler: Arc<ConductorScheduler>,
    pub user_input: String,
    /// items.id=883 (decisions.id=937 point 3): the text every EXTERNAL render (an
    /// external step and the cb-15 hand-off starter) inserts for {user_input}: the
    /// user's own turns only. `user_input` is the full blended window, model turns
    /// included, and only a local render reads it. new() defaults this to `user_input`
    /// (a run with no history: submit_focus_run's typed text); send_message and
    /// send_api_chat_message set it. A rehydrated run takes it from the stored copy
    /// (items.id=883 stage 3), never from `user_input`.
    pub external_input: String,
    pub is_fast_lane: bool,
    pub key_hex: Option<String>,
    pub topic_id: Option<String>,

    // Cross-Persona Data Provenance: entity_facts.id values the user confirmed
    // via the pre-Focus-start IPC flow (decisions.id=546, decisions.id=639,
    // items.id=27). Populated by the frontend calling
    // get_pending_cross_persona_confirmations() BEFORE constructing this
    // FocusRun, then passed straight through here -- never mutated once the
    // run starts, matching decisions.id=546's "per-session, non-persisted"
    // confirmation. Any cross_persona_export=true fact whose id is not in
    // this set is treated as declined (omitted, not hard-blocked -- Jason,
    // items.id=27 session 2026-07-25).
    pub confirmed_cross_persona_fact_ids: std::collections::HashSet<String>,

    // Tauri AppHandle for push events — None in tests, Some in production (D6-345)
    pub app_handle: Option<tauri::AppHandle<tauri::Wry>>,

    /// Test-only recorder of every run-status-update payload this run would
    /// emit (items.id=129): there is no AppHandle in tests, so this is how a
    /// test observes which step boundaries emit.
    #[cfg(test)]
    pub(crate) emitted_for_test: std::sync::Mutex<Vec<RunStatusPayload>>,

    // State populated during lifecycle phases (all Option — None until populated)
    pub focus_run_id: Option<String>,
    pub focus_def: Option<FocusDefinition>,
    pub personal_track: Option<PersonalTrack>,
    pub task_track: Option<TaskTrack>,
    pub shared_state: Option<SharedStateTrack>,
    pub failure_handler: Option<FailureHandler>,
    pub privacy_gateway: Option<PrivacyGateway<L>>,

    // Tier configuration (set at AUTHORIZE, used throughout EXECUTE)
    /// items.id=529: retyped from u8 to ExternalAccess directly (focus_settings
    /// storage is string-native now; see get_focus_tier_ceiling()). Still
    /// bridged to a raw u8 for the numeric execution_tier axis's own
    /// downstream consumers (MemoryBroker::assemble_context(), scan_output())
    /// via execution_tier_ordinal() -- that separate axis is out of this
    /// item's scope (items.id=528 territory).
    _focus_max_permitted_tier: ExternalAccess,
    _focus_privacy_tier: u8,
    /// items.id=439: the Focus-level external_access ceiling, excluding any
    /// step's own override -- min(_focus_max_permitted_tier,
    /// focus_def.max_routing_tier). Set at AUTHORIZE (Jason's
    /// three-way-fold resolution; see plan doc), used by authorize()'s
    /// per-step tighten-only check, build_failure_handler(), and threaded into
    /// every StepContext as focus_external_access.
    _focus_external_access: ExternalAccess,

    // Run execution state
    _output_id: Option<String>,

    /// Explicit step index (D6-347). Not an implicit counter.
    /// Updated at the start of each step iteration for correct resume behavior.
    pub current_step: usize,

    /// items.id=902 rider: guarded rows passed over in this pass (diagnostics only,
    /// carried as RunStatusPayload.skipped_steps).
    skipped_steps: usize,

    /// True when a F8 (SnapshotWrite) failure has suspended checkpointing.
    _checkpointing_suspended: bool,

    /// Rendered MemoryBroker context string for this session.
    /// Assembled at Phase 3 INITIALIZE. Cleared at Phase 7 CLEANUP.
    _persona_context_rendered: String,

    /// R1 crisis-handling floor (decisions.id=607, items.id=265). Set by the
    /// caller (commands::execution::load_and_authorize_run) right after
    /// construction, from a local/deterministic check (conductor::crisis::detect)
    /// on the actual fresh user turn -- never client-supplied over IPC, never
    /// computed from the blended conversation-history window. Defaults false;
    /// not part of the constructor argument list so existing call sites
    /// (including the six test helpers in this file) are unaffected.
    /// Consumed once, at Phase 5 OUTPUT (see output()); never persisted.
    pub(crate) crisis_floor_triggered: bool,

    /// Whether a user is present for this run (items.id=710, review ruling 1).
    /// Defaults to `Unattended` in `new` and in `rehydrate_focus_run`: a run
    /// whose attendance is not stated parks instead of spending beyond an
    /// approved per-run budget (no-autonomous-action tenet, spec Part 8e).
    /// The IPC commands that a user triggers (commands::execution) set
    /// `Attended` after construction, like `crisis_floor_triggered`. The
    /// scheduled sweep leaves the default: it has no user in the loop. A
    /// future second unattended path inherits the safe default with no code
    /// change; a real attended flag is its own follow-up.
    pub(crate) attendance: crate::spend::gate::RunAttendance,
    /// items.id=715 (decisions.id=874, 883): set by the owner of an API Chat
    /// run so its hosted steps stream their reply (display-only deltas, a
    /// cancel token, Gate 2 flags instead of holding). `None` - the default,
    /// and what every other run keeps - sends `stream: false` exactly as
    /// before. A rehydrated or swept run has none. Local steps ignore it.
    pub chat_stream: Option<crate::chat_stream::ChatStream>,
    /// items.id=716: the provider and model an API Chat run is bound to.
    /// `None` (the default, and what every other run keeps) resolves the
    /// provider from the user's preference exactly as before. Must be set
    /// BEFORE `authorize()`, which builds the failure handler from provider
    /// resolution. A rehydrated run re-derives it from its conversation's
    /// binding.
    pub chat_binding: Option<crate::api_chat::BoundDestination>,
    /// items.id=886 (decisions.id=939 section 2): the chat this run belongs to,
    /// the key of its session variables and one-time write latch. Set by the
    /// SERVER, as a parameter of load_and_authorize_run, never from the frontend
    /// request DTO. None for a run that belongs to no chat (submit_focus_run, a swept
    /// run, or a rehydrated row from before outputs_019): a session name then reads as absent, and
    /// write_mode, which cannot be read without a chat, fails the pass closed.
    /// rehydrate_focus_run restores it from the run row (items.id=888 stage 4).
    pub context_key: Option<String>,
    /// items.id=387: the raw text of the turn this pass is answering, for the
    /// hand-off return writer (handoff_ingest) ALONE. Set by the sender of a chat
    /// turn (commands::messages) through set_current_turn, never by the frontend
    /// DTO. NEVER persisted: not in focus_runs, not in a checkpoint or snapshot, not
    /// in a log; rehydrate_focus_run leaves it None, so a resumed run has none and
    /// handoff_ingest fails closed. Debug redacts it and only conductor::
    /// handoff_writer can read it (the compiler and a source scan hold that).
    current_turn: Option<crate::conductor::handoff_writer::CurrentTurn>,
    /// items.id=906: the user's messages of the window, as the sender of the turn read
    /// them from the stored chat. Never persisted. None on a run that was not handed
    /// them (a resumed run): user_messages() reads the stored user turns back.
    user_messages: Option<Vec<String>>,
    /// items.id=886: the seeds read at the start of the current pass and the
    /// names a step sees only when its own template names them. Empty until
    /// execute() seeds it.
    pub(crate) store_tokens: crate::conductor::taint::StoreTokens,
    /// items.id=887: ids that store writers published during this pass
    /// (case_open and delta_record, under the row's store_target), for later
    /// writers' arguments and guards. Pass-local: never a TaskTrack step, never
    /// checkpointed, never in a prompt or in extraction.
    pub(crate) store_vars: HashMap<String, String>,
    /// items.id=897: what this run resolved from its launch answers (conductor::
    /// run_settings), computed once by load() and seeded by every pass. In memory
    /// only: never persisted, so a retry and a resumed run resolve again.
    pub(crate) launch: crate::conductor::run_settings::LaunchResolution,
    /// items.id=903 unit B: the chat's document privacy flag for this Focus, read by
    /// resolve_tier_config (document_session_store) and stamped on the run's saved
    /// output. In memory only; each run start reads it again.
    pub(crate) document_flag:
        Option<crate::persistence::document_session_store::DocumentPrivacyFlag>,
    /// items.id=906: the highest sensitivity of any Library source ever chosen for
    /// this chat's document (0: none). Set by document_ceiling.
    pub(crate) source_floor: u8,
    /// items.id=897: set by rehydrate_focus_run before load(), because a resumed run
    /// with no context_key (a row with no chat) cannot read the chat's launch answers.
    pub(crate) rehydrated: bool,
    /// items.id=888 (F7): the status and latest snapshot id rehydrate_focus_run read,
    /// which the guarded claim (claim_resume, reenter_step) compares. None for a run
    /// that was not rehydrated: such a run cannot be claimed.
    pub(crate) resume_basis: Option<ResumeBasis>,
    /// items.id=888 (F7): set only by a successful claim_resume, consumed by
    /// resume_claimed_run. In memory only.
    resume_claimed: bool,
    /// COND1-2: the action_id of a step this run ran and recorded, then parked on for
    /// the user's answers to Gate 3 (executor Step 13). Set when that park is written
    /// (and marked in its snapshot, PROMOTION_REVIEW_PENDING_KEY) and by
    /// rehydrate_focus_run from that marker; taken by execute(), which reviews the
    /// recorded output again before it runs the next step.
    pub(crate) promotion_review_pending: Option<String>,
    /// items.id=576: positions on the task track of steps that were recorded
    /// but did not finish: their step or its Gate 3 review failed. Their text
    /// is never saved by keep_paid_replies_after_sign_out.
    rejected_steps: std::collections::HashSet<usize>,
    /// items.id=1028 R1: set by rehydrate_focus_run when the run resumes AT a
    /// parked step. execute() checkpoints as soon as a step completes, so that
    /// the parking snapshot stops being the latest one.
    checkpoint_resumed_step: bool,
    /// G1-1: the versioned bound names that were absent when this pass started
    /// (conductor::resume_pin, "PASS-START ABSENCE"). Set by the first
    /// seed_store_tokens of a pass, or by check_resume_pin from the snapshot of a
    /// resumed one; every later seeding of the pass removes them from its seeds, so
    /// guards and prompts see the chat as it was at pass start.
    pub(crate) pass_start_absent: Option<std::collections::BTreeSet<String>>,
    /// items.id=778 (decisions.id=896): this run's writer lease. Taken by the
    /// caller that starts or resumes the run, BEFORE the run can touch a
    /// database, and held until the run is dropped, which for a spawned run is
    /// after `finalize_chat_reply`: a key rotation waits for it, or stops the
    /// run at the user's choice. `None` only for runs built by tests. Set only
    /// through `attach_lease` (a source-scan test in auth/writer_gate.rs
    /// enforces it), which also binds the lease to this run's id.
    pub(crate) lease: Option<crate::auth::writer_gate::WriterLease>,
    /// items.id=901: the memory-only home of the run plan (conductor::plan_memory), set by
    /// the SERVER (commands::execution::load_and_authorize_run). None for a rehydrated or
    /// swept run, which therefore can read no approval: every approval check then fails
    /// closed to "ask again".
    pub(crate) plan_memory: Option<crate::conductor::plan_memory::PlanMemory>,
    /// items.id=901: the opaque token of a run with no chat, naming the offer the user
    /// approved. Taken (and consumed) by plan_gate(). Never logged.
    pub(crate) plan_token: Option<String>,
    /// items.id=901: the approval this run is allowed to act under, set by plan_gate() only
    /// when a stored approval was read AND verified against the plan the run recomputed.
    /// None means no approval: only a resolver pick of a local model may run. In memory
    /// only, never checkpointed, serialized or logged (a source scan pins its readers).
    pub(crate) plan: Option<Arc<crate::conductor::plan_approval::Approval>>,
}

/// items.id=901 stage 4: the plan gate of a run start (see plan_gate.rs).
#[path = "plan_gate.rs"]
mod plan_gate;
pub(crate) use plan_gate::{focus_has_model_block, PlanGate, PlanOfferError};

impl<L: DisclosureLoggerForRun> FocusRun<L> {
    #[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346.
    pub fn new(
        user_id: String,
        persona_id: String,
        focus_id: String,
        pool: sqlx::SqlitePool,
        scheduler: Arc<ConductorScheduler>,
        user_input: String,
        is_fast_lane: bool,
        key_hex: Option<String>,
        topic_id: Option<String>,
        confirmed_cross_persona_fact_ids: std::collections::HashSet<String>,
        app_handle: Option<tauri::AppHandle<tauri::Wry>>,
    ) -> Self {
        Self {
            user_id,
            persona_id,
            focus_id,
            pool,
            scheduler,
            external_input: user_input.clone(),
            user_input,
            is_fast_lane,
            key_hex,
            topic_id,
            confirmed_cross_persona_fact_ids,
            app_handle,
            #[cfg(test)]
            emitted_for_test: std::sync::Mutex::new(Vec::new()),
            focus_run_id: None,
            focus_def: None,
            personal_track: None,
            task_track: None,
            shared_state: None,
            failure_handler: None,
            privacy_gateway: None,
            _focus_max_permitted_tier: ExternalAccess::LocalOnly,
            _focus_privacy_tier: 1,
            _focus_external_access: ExternalAccess::LocalOnly,
            _output_id: None,
            current_step: 0,
            skipped_steps: 0,
            _checkpointing_suspended: false,
            _persona_context_rendered: String::new(),
            crisis_floor_triggered: false,
            attendance: crate::spend::gate::RunAttendance::Unattended,
            chat_stream: None,
            chat_binding: None,
            context_key: None,
            current_turn: None,
            user_messages: None,
            store_tokens: crate::conductor::taint::StoreTokens::default(),
            store_vars: HashMap::new(),
            launch: crate::conductor::run_settings::LaunchResolution::default(),
            document_flag: None,
            source_floor: 0,
            rehydrated: false,
            resume_basis: None,
            resume_claimed: false,
            promotion_review_pending: None,
            rejected_steps: std::collections::HashSet::new(),
            checkpoint_resumed_step: false,
            pass_start_absent: None,
            lease: None,
            plan_memory: None,
            plan_token: None,
            plan: None,
        }
    }

    /// items.id=901: the approval the Gate 3 look-ahead may use, or None. Only a run that
    /// started through the plan gate holds one (`plan` is set there and nowhere else), so a
    /// rehydrated or swept run has none; a bound API Chat run never resolves and is excluded
    /// here too. Any doubt is None, and None is today's look-ahead (over-prompt, never
    /// under-prompt).
    ///
    /// items.id=888 stage 4: a rehydrated run of a chat now holds an approval only after
    /// rehydrate_focus_run's own plan_gate verified it, exactly as a fresh run does, so
    /// `rehydrated` no longer excludes it here.
    fn look_ahead_plan(&self) -> Option<&crate::conductor::plan_approval::Approval> {
        if self.chat_binding.is_some() {
            return None;
        }
        self.plan.as_deref()
    }

    /// items.id=906: hand the run the user's messages of the window, as the sender of
    /// the turn read them from the stored chat. Called by commands::messages::
    /// send_message. Never persisted.
    pub fn set_user_messages(&mut self, messages: Vec<String>) {
        self.user_messages = Some(messages);
    }

    /// items.id=906: the user's own messages, without speaker labels and without any
    /// model turn.
    fn user_messages(&self) -> Vec<String> {
        match &self.user_messages {
            Some(m) => m.clone(),
            None => crate::conductor::conversation_fit::from_fold(&self.external_input),
        }
    }

    /// items.id=1078 (instruction_pieces_measure.rs): the loaded steps run as this
    /// task type, which is how the measurement reaches a second local model through
    /// the app's own selection.
    #[cfg(test)]
    pub(crate) fn test_set_task_type(&mut self, task_type: &str) {
        for step in &mut self.focus_def.as_mut().expect("loaded").steps {
            step.task_type = task_type.to_owned();
        }
    }

    /// execute_full() up to the saved output, telling whether the reply was cut at
    /// its output limit: execute_full() releases the task track that knows it.
    #[cfg(test)]
    pub(crate) async fn test_execute_to_output(
        &mut self,
    ) -> Result<(RunResult, bool), LifecycleError> {
        self.initialize().await?;
        if let Some(early) = self.execute().await? {
            return Ok((early, false));
        }
        let cut = self
            .task_track
            .as_ref()
            .and_then(|t| t.steps().last())
            .is_some_and(|s| s.truncated);
        Ok((self.output().await?, cut))
    }

    /// items.id=387: hand the run the raw text of the chat turn it answers. Called
    /// by commands::messages::send_message with the turn as typed or pasted. See
    /// the field's doc: it is used by handoff_ingest alone and never persisted.
    pub fn set_current_turn(&mut self, text: String) {
        self.current_turn = Some(crate::conductor::handoff_writer::CurrentTurn::new(text));
    }

    // =========================================================================
    // Emit helper
    // =========================================================================

    /// Emit a run_status_update push event. Non-fatal — errors are logged only.
    /// D6-345: fired at step boundaries and all phase transitions.
    ///
    /// step_display_name: Some(&step.display_name) at step boundaries;
    ///   None during phase transitions where no specific step is active.
    fn emit_status(&self, status: &str, step_display_name: Option<&str>) {
        self.emit_status_with_content(status, step_display_name, None, None);
    }

    /// step_content: the just-completed step's real generated content
    /// (TaskStep.content, via task_track.last_output()). Passed by the
    /// step-completion call site in execute(), and by the cloud_frontier boundary
    /// pause (items.id=317 -- the last completed step's output is the draft
    /// awaiting Gate3 review); every other caller (including plain
    /// emit_status above) passes None.
    ///
    /// crisis_resource_block: R1 crisis-handling floor (items.id=297). Some(...)
    /// only on the same "failed"/"awaiting_user" emit that accompanies a
    /// crisis-flagged run's cloud_frontier pause or handle_step_failure() exit — see
    /// RunStatusPayload's own field doc for why this travels over the push
    /// event rather than relying solely on RunResult.
    fn emit_status_with_content(
        &self,
        status: &str,
        step_display_name: Option<&str>,
        step_content: Option<&str>,
        crisis_resource_block: Option<&str>,
    ) {
        self.emit_status_payload(
            status,
            step_display_name,
            step_content,
            crisis_resource_block,
            None,
            None,
        );
    }

    /// items.id=904: the "awaiting_user" emit that follows a park, carrying the park's
    /// registered code. The ONLY caller that passes a park code (a source scan pins it).
    fn emit_parked(
        &self,
        crisis_resource_block: Option<&str>,
        park_code: Option<crate::spend::codes::Code>,
    ) {
        self.emit_status_payload(
            "awaiting_user",
            None,
            None,
            crisis_resource_block,
            None,
            park_code,
        );
    }

    /// The step-completion emit: like emit_status_with_content, plus the
    /// Gate 2 flags of the step just recorded (items.id=735), read from the
    /// TaskTrack so they travel with the content.
    fn emit_step_complete(&self, step_display_name: &str, step_content: Option<&str>) {
        self.emit_status_payload(
            "running",
            Some(step_display_name),
            step_content,
            None,
            self.last_step_reply_flags(),
            None,
        );
    }

    /// Some(audit_unavailable) iff the step most recently recorded in the
    /// TaskTrack was flagged by Gate 2 (items.id=735); None otherwise.
    fn last_step_reply_flags(&self) -> Option<bool> {
        self.task_track
            .as_ref()
            .and_then(|tt| tt.steps().last())
            .filter(|s| s.personal_flagged)
            .map(|s| s.audit_unavailable)
    }

    /// `reply_flags`: Some(audit_unavailable) iff the step just completed was
    /// flagged by Gate 2; None on every other emit.
    fn emit_status_payload(
        &self,
        status: &str,
        step_display_name: Option<&str>,
        step_content: Option<&str>,
        crisis_resource_block: Option<&str>,
        reply_flags: Option<bool>,
        park_code: Option<crate::spend::codes::Code>,
    ) {
        #[cfg(test)]
        self.emitted_for_test
            .lock()
            .unwrap()
            .push(self.build_status_payload(
                status,
                step_display_name,
                step_content,
                crisis_resource_block,
                reply_flags,
                park_code,
            ));
        let Some(handle) = &self.app_handle else {
            return; // no handle in tests — silent no-op
        };
        let payload = self.build_status_payload(
            status,
            step_display_name,
            step_content,
            crisis_resource_block,
            reply_flags,
            park_code,
        );
        use tauri::Emitter;
        if let Err(e) = handle.emit("run-status-update", &payload) {
            log::warn!("lifecycle: emit run-status-update failed: {e}");
        }
    }

    /// Build the run-status-update payload. Separate from the emit so a test
    /// can check it without an AppHandle.
    fn build_status_payload(
        &self,
        status: &str,
        step_display_name: Option<&str>,
        step_content: Option<&str>,
        crisis_resource_block: Option<&str>,
        reply_flags: Option<bool>,
        park_code: Option<crate::spend::codes::Code>,
    ) -> RunStatusPayload {
        let total = self.focus_def.as_ref().map(|d| d.steps.len()).unwrap_or(0);
        let provenance_omissions = self
            .personal_track
            .as_ref()
            .map(|t| t.omitted_cross_persona_facts().to_vec())
            .unwrap_or_default();
        RunStatusPayload {
            focus_run_id: self.focus_run_id.clone().unwrap_or_default(),
            status: status.to_owned(),
            current_step: self.current_step,
            total_steps: total,
            step_display_name: step_display_name.map(|s| s.to_owned()),
            step_content: step_content.map(|s| s.to_owned()),
            crisis_resource_block: crisis_resource_block.map(|s| s.to_owned()),
            provenance_omissions,
            personal_flagged: reply_flags.map(|_| true),
            audit_unavailable: reply_flags.filter(|unavailable| *unavailable),
            park_code: park_code.map(|c| c.as_str().to_owned()),
            skipped_steps: self.skipped_steps,
        }
    }

    // =========================================================================
    // Phase 1 — LOAD
    // =========================================================================

    /// Parse the Focus definition and validate all steps. Populates
    /// self.focus_def. items.id=496: now tries shared.db's composition
    /// tables via self.pool before falling back to the .focus YAML file --
    /// see load_focus_definition()'s own doc comment. Every Focus shipped
    /// before this item has no shared.db `focuses` row, so this remains a
    /// pure file read for all of them.
    /// Python oracle: FocusRun.load()
    pub async fn load(&mut self) -> Result<(), LifecycleError> {
        self.focus_def = Some(load_focus_definition(&self.pool, &self.focus_id).await?);
        // items.id=897: resolve the launch answers and re-expand the model blocks
        // BEFORE authorize(), so the tier check sees the expanded steps.
        self.apply_launch_settings().await
    }

    /// items.id=897 (decisions.id=942 point 8, decisions.id=948): the RUN-START step.
    /// Reads the Focus's launch config, resolves the chat's launch answers (or the
    /// defaults), re-expands every model block with the selected document type, the
    /// three settings layers and the mode profile (always through tighten(), inside
    /// the block's finish()), and keeps the resolution for seeding.
    ///
    /// FAILS CLOSED: a stale or unreadable stored answer, a config that does not
    /// validate or an expansion that cannot be applied ends the load; a RESUMED run
    /// of a Focus with an asked question ends it too (a rehydrated run with no
    /// context_key, a row from before outputs_019 or with no chat, cannot read the
    /// answers, and the defaults could be looser than what the user chose). A run with no chat (submit_focus_run) uses the
    /// defaults, like any session name read with no chat. A one-time chat keeps its
    /// pre-latch answers (reads are not latch-gated) and otherwise uses the defaults.
    async fn apply_launch_settings(&mut self) -> Result<(), LifecycleError> {
        use crate::conductor::run_settings::{
            reexpand, resolve, saved_settings_patch, LaunchResolution, SavedSettingsContext,
        };
        use crate::conductor::writing_profile::PassModel;
        let fail = |m: String| LifecycleError::LaunchAnswers(m);
        // items.id=1105: the wording and the model of this pass, decided together.
        let profile =
            match crate::conductor::writing_profile::for_pass(&self.pool, &self.focus_id).await {
                PassModel::Today => None,
                PassModel::Profile(p) => Some(p),
                PassModel::Missing => return Err(LifecycleError::WritingModelNeeded),
            };
        let registry = crate::conductor::model_block::document_type::registry()
            .map_err(LifecycleError::LaunchAnswers)?;
        let config =
            crate::conductor::launch_config::read_validated(&self.pool, &self.focus_id, registry)
                .await
                .map_err(|e| fail(e.to_string()))?;
        let uses_run_change = {
            let def = self.focus_def.as_ref().expect("load() just set focus_def");
            crate::conductor::seeding::required_names(&def.steps)
                .contains(&crate::conductor::bound_spec::RUN_CHANGE)
        };
        let has_origins = !self
            .focus_def
            .as_ref()
            .expect("load() just set focus_def")
            .model_origins
            .is_empty();
        if config.is_none() && !uses_run_change && !has_origins {
            self.launch = LaunchResolution::default();
            return Ok(());
        }
        // items.id=888 stage 4: only a resumed run with NO chat (a row from before
        // outputs_019, or a run that never had one) cannot read the answers.
        if self.rehydrated
            && self.context_key.is_none()
            && config
                .as_ref()
                .is_some_and(|c| c.questions.iter().any(|q| q.asked))
        {
            return Err(LifecycleError::LaunchAnswersUnavailableOnResume(
                self.focus_id.clone(),
            ));
        }
        // The chat's stored answers. No chat means none: the defaults apply.
        let stored = match self.context_key.as_deref() {
            Some(key) => crate::persistence::launch_answer_store::read_answers_for_run(
                &self.user_id,
                &self.persona_id,
                self.key_hex.as_deref().unwrap_or(""),
                key,
                &self.focus_id,
            )
            .await
            .map_err(|e| fail(e.to_string()))?,
            None => Default::default(),
        };
        // Layer 2, the read seam (nothing stores saved adjustments until items.id=905).
        let selected_type =
            crate::conductor::run_settings::selected_document_type(config.as_ref(), &stored);
        let saved = match &selected_type {
            Some(t) => saved_settings_patch(
                &SavedSettingsContext {
                    user_id: &self.user_id,
                    persona_id: &self.persona_id,
                    key_hex: self.key_hex.as_deref().unwrap_or(""),
                },
                t,
            )
            .await
            .map_err(LifecycleError::LaunchAnswers)?,
            None => None,
        };
        let types = crate::conductor::writing_profile::registry_for(profile).map_err(fail)?;
        let resolved = resolve(config.as_ref(), &stored, saved.as_ref(), types)
            .map_err(|e| fail(e.to_string()))?;
        let def = self.focus_def.as_mut().expect("load() just set focus_def");
        reexpand(def, &resolved, profile).map_err(|e| fail(e.to_string()))?;
        self.launch = resolved.resolution;
        Ok(())
    }

    // =========================================================================
    // Phase 2 — AUTHORIZE
    // =========================================================================

    /// Verify tier permissions and key; create focus_run record at status=initializing.
    /// Python oracle: FocusRun.authorize()
    ///
    /// items.id=901: exactly authorize_checks() then open_record() (a test pins both the
    /// order and that nothing else is here). The two halves are separate so the run plan
    /// can be computed BETWEEN them: after the authorization checks and BEFORE the
    /// focus_runs row is written, because a PlanRequired result after the write would
    /// leave an `initializing` row that demote_interrupted_runs() turns into a resumable
    /// paused run.
    pub async fn authorize(&mut self) -> Result<(), LifecycleError> {
        self.authorize_checks().await?;
        self.open_record().await
    }

    /// The checks half of AUTHORIZE: the key, the tier ceiling and the failure handler.
    /// Writes nothing.
    pub(crate) async fn authorize_checks(&mut self) -> Result<(), LifecycleError> {
        let _ = self
            .focus_def
            .as_ref()
            .expect("authorize() requires load() to have succeeded first");

        // Key presence check — PersonalDBDecryptionError equivalent.
        let key_hex = self.key_hex.as_deref().unwrap_or("");
        if key_hex.is_empty() {
            return Err(LifecycleError::NoKey);
        }

        self.resolve_tier_config().await?;
        self.failure_handler = Some(self.build_failure_handler().await);
        Ok(())
    }

    /// The record half of AUTHORIZE: mint the run id and write the focus_runs row at
    /// status=initializing.
    pub(crate) async fn open_record(&mut self) -> Result<(), LifecycleError> {
        self.focus_run_id = Some(Uuid::new_v4().to_string());
        self.write_focus_run_record("initializing").await?;
        Ok(())
    }

    /// FailureHandler for this run (items.id=692). Escalation offers are
    /// suppressed only when provider selection would refuse them: the user's
    /// hosted provider is excluded by the Focus-level ceiling. A user with no
    /// provider set up (NotConfigured) still gets the offer -- accepting it
    /// re-runs the step, which reaches the F10 setup guidance. Requires
    /// resolve_tier_config() to have run (reads _focus_external_access).
    async fn build_failure_handler(&self) -> FailureHandler {
        use crate::conductor::provider_selection::{
            resolve_external_provider, ExternalProviderResolution,
        };
        let escalation_available = self._focus_external_access == ExternalAccess::LocalOnly
            || !matches!(
                match &self.chat_binding {
                    // items.id=716: a bound run asks about its own provider.
                    Some(bound) => {
                        crate::conductor::provider_selection::resolve_bound_provider(
                            &self.pool,
                            &bound.provider_id,
                            self._focus_external_access,
                        )
                        .await
                    }
                    None => {
                        resolve_external_provider(
                            &self.pool,
                            &self.user_id,
                            self.key_hex.as_deref().unwrap_or(""),
                            &self.persona_id,
                            &self.focus_id,
                            self._focus_external_access,
                        )
                        .await
                    }
                },
                ExternalProviderResolution::ExcludedByCeiling { .. }
            );
        FailureHandler::with_escalation(self._focus_external_access, escalation_available)
    }

    /// Compute and store the Focus-level tier ceiling
    /// (_focus_max_permitted_tier/_focus_privacy_tier/_focus_external_access),
    /// validating that no step's external_access_override exceeds it.
    ///
    /// Shared by authorize() (Phase 2, a brand-new run) and
    /// rehydrate_focus_run() (items.id=574, reconstructing a resumed run) —
    /// same computation, same violation check, two different entry points
    /// into an in-memory FocusRun. Requires focus_def to already be set
    /// (load() must have run first).
    async fn resolve_tier_config(&mut self) -> Result<(), LifecycleError> {
        let (max_permitted, privacy_tier) = self.get_focus_tier_ceiling().await?;
        // items.id=903 unit B: the chat's document privacy flag only TIGHTENS the
        // user's ceiling (medical, financial, legal: local_only). focus_settings is
        // never edited.
        let max_permitted = self.document_ceiling(max_permitted).await?;
        self._focus_max_permitted_tier = max_permitted;
        self._focus_privacy_tier = privacy_tier;

        let focus_def = self
            .focus_def
            .as_ref()
            .expect("resolve_tier_config() requires focus_def");

        // items.id=439 (Part 6, Jason's three-way-fold resolution): the
        // Focus-level ceiling excluding any step's own override -- folds the
        // user preference (focus_settings.max_permitted_tier) together with
        // the Focus-author structural ceiling (focus_def.max_routing_tier)
        // without collapsing either into a single legacy number.
        self._focus_external_access = max_permitted.min(focus_def.max_routing_tier);

        for step in &focus_def.steps {
            if let Some(override_) = step.external_access_override {
                if override_ > self._focus_external_access {
                    return Err(LifecycleError::TierViolation(format!(
                        "Step '{}' requires external access '{}' but focus ceiling is '{}'.",
                        step.action_id,
                        override_.as_str(),
                        self._focus_external_access.as_str()
                    )));
                }
            }
        }

        Ok(())
    }

    /// items.id=903 units B and D (decisions.id=942 Q14 Paths B and C): the permitted
    /// tier for the chat's document, from the user's ceiling, when this run is a pass of
    /// a document: a run of a chat whose Focus selected a document type. Reads document_sessions in the persona's
    /// outputs.db; a read that fails ends the run start (fail closed, never the
    /// unflagged ceiling). Sets document_flag for the output stamp. A run with no chat
    /// or no document type reads nothing.
    async fn document_ceiling(
        &mut self,
        user_max: ExternalAccess,
    ) -> Result<ExternalAccess, LifecycleError> {
        use crate::persistence::document_session_store;
        self.document_flag = None;
        self.source_floor = 0;
        let (Some(context_key), Some(document_type)) =
            (self.context_key.clone(), self.launch.document_type.clone())
        else {
            return Ok(user_max);
        };
        let mut conn = crate::persistence::output_store::open_outputs_db_retrying(
            &self.user_id,
            &self.persona_id,
            self.key_hex.as_deref().unwrap_or(""),
        )
        .await
        .map_err(|e| LifecycleError::OutputStore(format!("document session: {e}")))?;
        let session = document_session_store::get(&mut conn, &context_key, &self.focus_id)
            .await
            .map_err(|e| LifecycleError::OutputStore(format!("document session: {e}")))?;
        self.document_flag = session.as_ref().and_then(|s| s.document_privacy_flag);
        // items.id=906: medical or financial sources keep the document local, as a
        // flag does; only the one-document raise lifts it. A record that cannot be
        // read ends the run start.
        self.source_floor =
            crate::conductor::library_sources::load(&mut conn, &context_key, &self.focus_id)
                .await
                .map_err(|e| LifecycleError::OutputStore(format!("document sources: {e}")))?
                .map_or(0, |r| r.severity);
        let user_max = if self.source_floor >= 3 {
            user_max.min(ExternalAccess::LocalOnly)
        } else {
            user_max
        };
        // items.id=903 unit D: the flag tightens; a one-document raise of THIS document
        // type lifts (decisions.id=942 Q14 Path B). The Focus ceiling clamps after.
        Ok(document_session_store::effective_ceiling(
            session.as_ref(),
            &document_type,
            user_max,
        ))
    }

    /// Read (max_permitted_tier, privacy_tier) from focus_settings.
    /// Asserts focus_settings row exists — missing row is a hard error (D6-303).
    /// Python oracle: FocusRun._get_focus_tier_ceiling()
    async fn get_focus_tier_ceiling(&self) -> Result<(ExternalAccess, u8), LifecycleError> {
        use crate::persistence::focus_settings_store::get_focus_settings;
        use crate::persistence::persona_store::is_user_in_persona;

        // Membership only: the Persona's name is in the encrypted registry
        // and AUTHORIZE has no use for it (items.id=661).
        if !is_user_in_persona(&self.pool, &self.user_id, &self.persona_id)
            .await
            .map_err(|e| LifecycleError::PersonaStore(e.to_string()))?
        {
            return Err(LifecycleError::PersonaNotFound(format!(
                "Persona '{}' not found for user '{}'.",
                self.persona_id, self.user_id
            )));
        }

        let settings = get_focus_settings(&self.pool, &self.persona_id, &self.focus_id)
            .await
            .map_err(|e| LifecycleError::FocusSettingsStore(e.to_string()))?
            .ok_or_else(|| {
                LifecycleError::FocusSettingsNotFound(format!(
                    "Focus settings not found for persona='{}' focus='{}'. \
                     Configure this Focus before running.",
                    self.persona_id, self.focus_id
                ))
            })?;

        // items.id=448 retyped FocusSettings.max_permitted_tier from i32 to
        // ExternalAccess. items.id=529: storage itself is string-native now
        // (shared_020.sql), so this returns the enum directly -- no more
        // legacy round-trip, and AnonymousPreferred is a real, storable
        // value here for the first time. The numeric execution_tier
        // ceiling calc in this file (execute_step()'s Axis-1) is a
        // deliberately separate axis, bridged via ExternalAccess::min() +
        // execution_tier_ordinal(), out of this item's scope to unify
        // further (items.id=528 territory).
        // items.id=920: logged for diagnosis only. The writer gate never uses
        // this AUTHORIZE-time value: it re-reads the state before every op.
        log::debug!(
            "lifecycle: focus '{}' collection_consent at authorize: {} (v{})",
            self.focus_id,
            settings.collection_consent.as_str(),
            settings.collection_consent_version
        );
        Ok((settings.max_permitted_tier, settings.privacy_tier as u8))
    }

    /// items.id=920 (decisions.id=944): whether this run's Focus may SAVE to the
    /// stores right now. A Focus that is not focus_level never consults the gate.
    /// A focus_level Focus is Granted only if focus_settings.collection_consent =
    /// granted AND collection_consent_version equals the current text version,
    /// read FRESH from the shared pool at the moment of the call (never the
    /// AUTHORIZE snapshot). An unreadable state, a missing row or a missing
    /// definition counts as NotGranted: the failure direction is not writing.
    async fn current_collection(&self) -> Collection {
        use crate::persistence::focus_settings_store::get_collection_consent;
        let posture = self
            .focus_def
            .as_ref()
            .map(|d| d.collection_posture)
            .unwrap_or(CollectionPosture::FocusLevel);
        if posture == CollectionPosture::PerField {
            return Collection::Granted;
        }
        match get_collection_consent(&self.pool, &self.persona_id, &self.focus_id).await {
            Ok(Some(state)) if state.is_current_grant() => Collection::Granted,
            Ok(_) => Collection::NotGranted,
            Err(e) => {
                log::warn!(
                    "lifecycle: collection consent for focus '{}' could not be read, treating \
                     it as not granted: {e}",
                    self.focus_id
                );
                Collection::NotGranted
            }
        }
    }

    /// Write or update the focus_run record in outputs.db.
    /// INSERT on first call (status=initializing); UPDATE on subsequent calls.
    /// Python oracle: FocusRun._write_focus_run_record()
    async fn write_focus_run_record(&self, status: &str) -> Result<(), LifecycleError> {
        self.write_run_row(status, None).await.map(|_| ())
    }

    /// The one writer of the run's focus_runs row, and, in the same function on the same
    /// connection, of its park (items.id=901 stage 7): every status write either stores the
    /// park it is given or removes any earlier one, so run_parks has a row for a run exactly
    /// when the last status written for it carried one (the run moved on, resumed, ended or
    /// was re-entered: the park is gone). Returns false when a park was given and could not be
    /// stored (the caller then holds it in memory); a row that cannot be written is the Err.
    async fn write_run_row(
        &self,
        status: &str,
        park: Option<&crate::conductor::run_park::ParkRecord>,
    ) -> Result<bool, LifecycleError> {
        let focus_run_id = self
            .focus_run_id
            .as_deref()
            .expect("write_focus_run_record() requires focus_run_id to be set");
        let key_hex = self
            .key_hex
            .as_deref()
            .expect("write_focus_run_record() requires key_hex");

        let mut conn = open_outputs_db(&self.user_id, &self.persona_id, key_hex).await?;

        let existing: bool = sqlx::query("SELECT id FROM focus_runs WHERE id = ?")
            .bind(focus_run_id)
            .fetch_optional(&mut conn)
            .await?
            .is_some();

        // items.id=894 B0: the run's input is kept only while the run can still
        // resume. It is the blended chat window (up to HISTORY_WINDOW lines of
        // User and Assistant turns), so it is cleared in this one chokepoint when
        // the status becomes terminal, and it is not kept at all for a one-time
        // (latched) chat, where nothing is to persist (decisions.id=509). An
        // unreadable latch counts as latched: the failure direction is not
        // writing. A run that belongs to no chat has no latch to honour.
        //
        // items.id=920: nor is it kept for a focus_level Focus without the
        // current collection consent (the chat window is exactly what that
        // consent covers). The state is read fresh here, and an unreadable state
        // counts as not granted, for the same reason.
        let keep_input = !user_input_is_cleared_at(status)
            && !self.chat_is_latched(&mut conn).await
            && self.current_collection().await == Collection::Granted;

        if existing {
            if keep_input {
                sqlx::query("UPDATE focus_runs SET status = ? WHERE id = ?")
                    .bind(status)
                    .bind(focus_run_id)
                    .execute(&mut conn)
                    .await?;
            } else {
                // items.id=883: external_input follows user_input at every clear.
                sqlx::query(
                    "UPDATE focus_runs SET status = ?, user_input = NULL, external_input = NULL
                     WHERE id = ?",
                )
                .bind(status)
                .bind(focus_run_id)
                .execute(&mut conn)
                .await?;
            }
        } else {
            // items.id=888 stage 4: the chat the run belongs to (outputs_019), so a resumed
            // run reads its latch, launch answers and plan approval. Written for every run
            // that has a chat; it is the chat id, not user content, and is never cleared.
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane,
                  topic_id, user_input, external_input, started_at, notes, context_key)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(focus_run_id)
            .bind(&self.focus_id)
            .bind(status)
            .bind(if self.is_fast_lane { 1i32 } else { 0i32 })
            .bind(self.topic_id.as_deref())
            .bind(keep_input.then_some(self.user_input.as_str()))
            .bind(keep_input.then_some(self.external_input.as_str()))
            .bind(now())
            .bind("{}")
            .bind(self.context_key.as_deref())
            .execute(&mut conn)
            .await?;
        }

        Ok(self.settle_park(&mut conn, focus_run_id, park).await)
    }

    /// Store the park of the row just written, or remove an earlier one. Best effort by
    /// design: it can never turn a written row into an error or change the failure it
    /// describes, and it logs no parameter (items.id=901 stage 7).
    async fn settle_park(
        &self,
        conn: &mut SqliteConnection,
        run_id: &str,
        park: Option<&crate::conductor::run_park::ParkRecord>,
    ) -> bool {
        use crate::persistence::run_park_store::{clear_park, put_park, ParkWrite};
        let stored = match park {
            Some(p) => put_park(
                conn,
                &ParkWrite {
                    run_id,
                    action_id: &p.action_id,
                    code: p.code.as_str(),
                    params_json: &p.params_json,
                },
            )
            .await
            .map_err(|_| log::warn!("lifecycle: the run's park reason was not stored"))
            .is_ok(),
            None => {
                if clear_park(conn, run_id).await.is_err() {
                    log::warn!("lifecycle: the run's earlier park reason was not cleared");
                }
                true
            }
        };
        if stored {
            if let Some(memory) = &self.plan_memory {
                memory.remove_run_park(&self.user_id, &self.persona_id, run_id);
            }
        }
        stored
    }

    /// Hold the park of a run in memory only: used when the run's row or its persisted
    /// park could not be written. Never persisted; get_run_park reads it from here.
    fn hold_park_in_memory(&self, park: &crate::conductor::run_park::ParkRecord) {
        if let (Some(memory), Some(run_id)) = (&self.plan_memory, self.focus_run_id.as_deref()) {
            memory.put_run_park(&self.user_id, &self.persona_id, run_id, park.clone());
        }
    }

    /// items.id=894 B0: whether this run's chat carries the one-time write latch
    /// (session_store::write_mode on the persona's outputs.db). Fails closed: a
    /// context key that cannot be validated or a latch that cannot be read counts
    /// as latched. No context key means the run belongs to no chat: not latched.
    async fn chat_is_latched(&self, conn: &mut SqliteConnection) -> bool {
        let Some(key) = self.context_key.as_deref() else {
            return false;
        };
        !matches!(
            crate::persistence::session_store::write_mode(conn, key).await,
            Ok(crate::persistence::session_store::WriteMode::Open)
        )
    }

    /// Bounded wrapper around write_focus_run_record() for the failure/
    /// terminal-status call sites. A stalled DB write (lock contention or raw
    /// disk I/O latency, e.g. under concurrent backup I/O) must never hang the
    /// run indefinitely -- 10s is chosen to sit above the 5s busy_timeout so a
    /// legitimate lock wait can still complete normally. A transient failure is
    /// retried; a failure that remains is NOT silent (items.id=778): the run's
    /// final status would otherwise stay `running`, so it is reported to the
    /// user (`data-write-failed`, kind `run`) as well as logged.
    async fn write_focus_run_record_logged(&self, status: &str) {
        self.write_focus_run_record_parked(status, None).await;
    }

    /// write_focus_run_record_logged() that also carries a park (items.id=901 stage 7).
    /// Returns true when the row was written and, if a park was given, the park was stored
    /// with it. A false is never an error to the caller: the failure it describes stands.
    async fn write_focus_run_record_parked(
        &self,
        status: &str,
        park: Option<&crate::conductor::run_park::ParkRecord>,
    ) -> bool {
        let saved = crate::write_failure::retry_transient(|| async {
            match tokio::time::timeout(
                std::time::Duration::from_secs(10),
                self.write_run_row(status, park),
            )
            .await
            {
                Ok(Ok(stored)) => Ok(stored),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("timed out after 10s".to_owned()),
            }
        })
        .await;
        match saved {
            Ok(stored) => stored,
            Err(e) => {
                crate::write_failure::report(
                    self.app_handle.as_ref(),
                    crate::write_failure::Lost::Run,
                    &format!("lifecycle: write_focus_run_record({status}) failed: {e}"),
                );
                false
            }
        }
    }

    // =========================================================================
    // Phase 3 — INITIALIZE
    // =========================================================================

    /// Build tracks; construct PrivacyGateway; assemble persona context; promote to running.
    /// Python oracle: FocusRun.initialize()
    pub async fn initialize(&mut self) -> Result<(), LifecycleError> {
        let mut personal_track = self.build_personal_track().await?;
        personal_track.seal();
        self.personal_track = Some(personal_track);
        self.task_track = Some(TaskTrack::new());
        self.shared_state = Some(SharedStateTrack::new());
        self.privacy_gateway = Some(PrivacyGateway::new(L::for_run(
            &self.user_id,
            &self.persona_id,
            self.key_hex.as_deref().unwrap_or(""),
        )));
        self._persona_context_rendered = self.assemble_persona_context().await;
        self.write_focus_run_record("running").await?;
        self.emit_status("running", None);
        Ok(())
    }

    /// Call MemoryBroker to assemble context slice; render to string; clear slice.
    /// Returns empty string on failure — non-fatal for unnamed/Quiet Rabbit Chat sessions.
    /// Python oracle: FocusRun._assemble_persona_context()
    ///
    /// items.id=922: assembled ONLY when some step of the Focus names {persona_context}.
    /// The slice has exactly one consumer, the local render (an external render inserts
    /// an empty string, items.id=882), so a Focus whose templates never name it has no use
    /// for it, and not reading the persona's memory stores is the least that can reach a
    /// run. Both call sites (the run start and rehydrate_focus_run) come through here.
    /// The tier it is assembled at is unchanged (the Focus ceiling: strict, and a wider
    /// tier-1 slice was ruled out on items.id=922's plan).
    async fn assemble_persona_context(&self) -> String {
        if !self
            .focus_def
            .as_ref()
            .is_some_and(|d| steps_name_persona_context(&d.steps))
        {
            return String::new();
        }
        let key_hex = match self.key_hex.as_deref() {
            Some(k) if !k.is_empty() => k,
            _ => return String::new(),
        };

        let model_context_window = std::env::var("QR_DEFAULT_CONTEXT_WINDOW")
            .ok()
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or(8192);

        let broker = MemoryBroker::new();
        let mut slice = broker
            .assemble_context(
                &self.user_id,
                &self.persona_id,
                &self.focus_id,
                self.topic_id.as_deref(),
                key_hex,
                execution_tier_ordinal(self._focus_max_permitted_tier) as i32,
                model_context_window,
                None, // tier_a_ceiling — use QR_TIER_A_TOKEN_CEILING env default
                None, // reserve_margin — use QR_MEMORY_RESERVE_MARGIN env default
            )
            .await;

        let rendered = slice.render();
        slice.clear();
        rendered
    }

    /// items.id=931: fill `track.fields` from the qualifying entity facts. See the call
    /// site in build_personal_track. Reads nothing when no fact qualifies, so a persona
    /// with no personal facts opens no extra connection.
    async fn bridge_personal_facts(
        &self,
        track: &mut PersonalTrack,
        key_hex: &str,
    ) -> Result<(), LifecycleError> {
        use crate::conductor::personal_fact_bridge::bridge_fields;
        use crate::conductor::personal_fact_fields::registry;
        use crate::persistence::fact_policy_store::UserPolicies;

        let catalogue = registry().map_err(|_| ());
        let policies = if track.entity_facts().values().any(|f| f.entity_id.is_none()) {
            let mut conn = crate::persistence::personal_store::open_personal_db(
                &self.user_id,
                &self.persona_id,
                key_hex,
            )
            .await
            .map_err(|e| LifecycleError::PersonalStore(e.to_string()))?;
            UserPolicies::load(&mut conn).await
        } else {
            return Ok(());
        };
        let built = bridge_fields(
            track.entity_facts().values(),
            &self.persona_id,
            catalogue,
            &policies,
        );
        for field in built {
            track
                .add_field(field)
                .map_err(|e| LifecycleError::PersonalStore(e.to_string()))?;
        }
        Ok(())
    }

    /// Load PersonalTrack from personal.db and attach guide/operator versions.
    /// Returns an UNSEALED track — initialize() seals it immediately after.
    /// Python oracle: FocusRun._build_personal_track()
    async fn build_personal_track(&self) -> Result<PersonalTrack, LifecycleError> {
        use crate::persistence::personal_store::{
            load_entity_facts_for_context, load_personal_track,
        };

        let key_hex = self.key_hex.as_deref().unwrap_or("");
        let mut track = load_personal_track(&self.user_id, &self.persona_id, key_hex)
            .await
            .map_err(|e| LifecycleError::PersonalStore(e.to_string()))?;

        // Cross-Persona Data Provenance read path (decisions.id=546, items.id=27).
        // Loads entity_facts rows and runs the decisions.id=424 enforcement
        // check on each (apply_entity_fact_provenance_check) — same-Persona
        // facts include, cross-Persona facts include only if their id is in
        // self.confirmed_cross_persona_fact_ids (decisions.id=639's
        // pre-Focus-start IPC confirmation, resolved before this FocusRun
        // was even constructed), mismatched provenance hard-blocks.
        let entity_facts = load_entity_facts_for_context(&self.user_id, &self.persona_id, key_hex)
            .await
            .map_err(|e| LifecycleError::PersonalStore(e.to_string()))?;
        for fact in entity_facts {
            self.apply_entity_fact_provenance_check(&mut track, fact)
                .await?;
        }

        // items.id=931 (decisions.id=953 ruling 4): the Gate 1 bridge. Facts that
        // PASSED the provenance check above (they are in track.entity_facts) and are
        // catalogued singletons become PersonalTrack.fields, each carrying the
        // policy resolved NOW against the user's fact_disclosure_policy table. This
        // is the only production writer of PersonalTrack.fields (a scan test pins it).
        // The policy table is read once here (the snapshot) and again by the executor
        // before each external step. A table that cannot be read is omit for all.
        self.bridge_personal_facts(&mut track, key_hex).await?;

        self.load_group_facts_into_track(&mut track, key_hex)
            .await?;

        let focus_def = self
            .focus_def
            .as_ref()
            .expect("build_personal_track() requires focus_def");

        let mut guide_ids: Vec<String> =
            focus_def.steps.iter().map(|s| s.guide_id.clone()).collect();
        guide_ids.sort();
        guide_ids.dedup();

        let mut versions = self.load_guide_versions(&guide_ids).await;
        versions.extend(self.load_operator_versions().await);

        track
            .set_source_versions(versions)
            .map_err(|e| LifecycleError::PersonalStore(e.to_string()))?;

        Ok(track)
    }

    /// items.id=296 (GROUP_DB_DESIGN_20260802.md Section 3.3): load this
    /// run's group facts into `track`, for every group_id this persona is
    /// opted into (personal.db's group_fact_sources, personal_006.sql) AND
    /// currently holds a *resident* key for in auth::registry::
    /// GroupKeyRegistry. Both conditions gate independently — the opt-in
    /// alone is not sufficient (a group whose key isn't resident this
    /// session is silently skipped, not an error: "no key, no access, full
    /// stop" per Section 3.3 point 4). No provenance branching the way
    /// apply_entity_fact_provenance_check needs — group facts have no
    /// cross-persona-export concept; the resident-key check (cryptographic)
    /// combined with the opt-in (this function's own two conditions) IS the
    /// complete gate, no second stacked check.
    ///
    /// GroupKeyRegistry access via self.app_handle rather than a new
    /// FocusRun field/constructor parameter: main.rs's own periodic
    /// folder-sync pull loop already resolves GroupKeyRegistry the same way
    /// (`pull_handle.state::<GroupKeyRegistry>()` off a cloned AppHandle) —
    /// reusing that avoids touching FocusRun::new()'s signature (and its 4
    /// test call sites + 2 real command call sites) for a value already
    /// reachable through a field FocusRun already carries. app_handle is
    /// `None` in every existing test (matching this file's own doc comment
    /// on that field), so this step is correctly a no-op there — same
    /// graceful-degradation shape push-event emission already has when
    /// app_handle is absent.
    async fn load_group_facts_into_track(
        &self,
        track: &mut PersonalTrack,
        key_hex: &str,
    ) -> Result<(), LifecycleError> {
        use crate::auth::registry::GroupKeyRegistry;
        use crate::persistence::{group_fact_sources_store, group_fact_store};

        let Some(app_handle) = self.app_handle.as_ref() else {
            return Ok(());
        };
        let group_key_registry = app_handle.state::<GroupKeyRegistry>();

        let opted_in_group_ids = group_fact_sources_store::list_group_fact_sources(
            &self.user_id,
            &self.persona_id,
            key_hex,
        )
        .await
        .map_err(|e| LifecycleError::PersonalStore(e.to_string()))?;

        for group_id in opted_in_group_ids {
            let Some(group_key_hex) = group_key_registry
                .key_hex_for(&self.persona_id, &group_id)
                .await
            else {
                // Not resident this session — skip, not an error.
                continue;
            };

            let facts = group_fact_store::load_group_facts_for_context(
                &self.persona_id,
                &group_id,
                &group_key_hex,
            )
            .await
            .map_err(|e| LifecycleError::PersonalStore(e.to_string()))?;

            for fact in facts {
                track
                    .add_group_fact(fact)
                    .map_err(|e| LifecycleError::PersonalStore(e.to_string()))?;
            }
        }

        Ok(())
    }

    /// Apply the decisions.id=424 provenance check to a single entity_facts
    /// row before it enters PersonalTrack. decisions.id=546 exact spec:
    ///
    ///   - same-Persona facts (source_persona_id == this run's persona_id)
    ///     that carry no export mark include normally.
    ///   - cross_persona_export=true facts, whichever Persona they sit in, require an explicit per-session
    ///     confirmation before entering assembled context, no persisted
    ///     consent.
    ///   - any fact with mismatched source_persona_id and
    ///     cross_persona_export=false is a hard block, flagged as a system
    ///     integrity error ("correct fact-model behavior should make this
    ///     case unreachable") — not a user-facing privacy warning.
    ///
    /// Cross-Persona confirmation (decisions.id=639, items.id=27): the
    /// confirmation itself happens BEFORE this function ever runs, via a
    /// pre-Focus-start IPC flow entirely outside FocusRun (frontend calls
    /// commands::consent::get_pending_cross_persona_confirmations(), shows
    /// a confirmation UI, then passes the approved fact_ids into
    /// SubmitFocusRunRequest.confirmed_cross_persona_fact_ids, which becomes
    /// self.confirmed_cross_persona_fact_ids). This function only consults
    /// that already-decided set — it does not pause, prompt, or wait.
    ///   - fact.id present in confirmed_cross_persona_fact_ids: user
    ///     approved this specific export this session — include.
    ///   - fact.id absent: either the user declined it, or it was never
    ///     presented (e.g. created between the pre-run query and this
    ///     read — decisions.id=639's documented, accepted race window).
    ///     Either way: OMIT from context, do NOT hard-block the run (Jason,
    ///     items.id=27 session 2026-07-25 — declining one fact should not
    ///     prevent the Focus from running on its other, permitted facts).
    async fn apply_entity_fact_provenance_check(
        &self,
        track: &mut PersonalTrack,
        fact: crate::conductor::types::EntityFact,
    ) -> Result<(), LifecycleError> {
        // items.id=1089: the export mark is read FIRST. An exported copy lives in
        // this Persona (source_persona_id is where the row is, personal_001.sql),
        // so a same-Persona shortcut ahead of it let the copy in unconfirmed.
        if fact.cross_persona_export {
            if self.confirmed_cross_persona_fact_ids.contains(&fact.id) {
                // User confirmed this export via the pre-Focus-start IPC
                // flow (decisions.id=639) — include.
                track
                    .add_entity_fact(fact)
                    .map_err(|e| LifecycleError::PersonalStore(e.to_string()))?;
                return Ok(());
            }
            // Not in the confirmed set — declined (or not yet presented).
            // Omit from context; do not block the run over one fact.
            //
            // items.id=27 (Jason, 2026-07-25): the omission must be
            // discoverable from the run itself, not only from a log file.
            // Recorded as a disclosure-log entry — the same home gate3 uses
            // for withheld content, and the record R1's privacy audit view
            // (decisions.id=620) is expected to read. gate3's
            // write-before-surface ordering is followed: audit entry first,
            // then the operator-facing warn.
            //
            // RESOLVED (items.id=173, "Layer 8"): this entry was previously
            // discarded because production was wired PrivacyGateway<NoopLogger>,
            // and previously untestable because FocusRun was typed concrete
            // rather than generic over L: DisclosureLogger. Both are now
            // fixed — FocusRun<L: DisclosureLoggerForRun = SqliteDisclosureLogger>
            // persists this entry to the disclosure_log table by default in
            // production, and FocusRun<TestLogger> can inject a TestLogger
            // to assert the entry shape directly. See the module doc
            // comment's "Privacy gateway" section.
            //
            // Recorded on `track` too (decisions.id=815, items.id=27): the
            // frontend's pre-Focus-start query only sees facts pending as of
            // that read, so an omission here still happens on a real race
            // (a fact flips to cross_persona_export=true between that query
            // and this INITIALIZE-phase read) or a plain decline. Read back
            // by FocusRun::emit_status_with_content and carried on
            // RunStatusPayload.provenance_omissions — no separate emit()
            // call site needed here, since every terminal status emission
            // already reads the track fresh.
            if let Err(e) = track.add_omitted_cross_persona_fact(
                crate::conductor::types::OmittedCrossPersonaFact {
                    field_name: fact.field_name.clone(),
                    sensitivity: fact.sensitivity.clone(),
                    origin_persona_id: fact.origin_persona_id.clone(),
                },
            ) {
                log::warn!("lifecycle: failed to record omitted cross-Persona fact on track: {e}");
            }

            if let Some(gateway) = self.privacy_gateway.as_ref() {
                use crate::conductor::privacy::logger::DisclosureLogEntry;
                let entry = DisclosureLogEntry {
                    action_id: "initialize".to_string(),
                    focus_run_id: self.focus_run_id.clone().unwrap_or_default(),
                    // Local context assembly — no external call.
                    execution_tier: 1,
                    abstraction_tier: None,
                    provider: None,
                    fields_shared: vec![],
                    fields_abstracted: IndexMap::new(),
                    // Identifier only, never field_value. entity_id is
                    // Option; empty-string-when-None matches
                    // EntityFact::compute_content_hash()'s existing
                    // convention for the same "entity_id:field_name" key.
                    fields_withheld: vec![format!(
                        "{}:{}",
                        fact.entity_id.as_deref().unwrap_or(""),
                        fact.field_name
                    )],
                    override_declined: false,
                    event_type: "provenance_cross_persona_omitted".to_string(),
                    category: None,
                    fact_key: None,
                };
                // Non-fatal at execution_tier 1, matching the gates' own
                // fatality split. The fact is omitted either way; a failed
                // audit write must not become a second failure on top of it.
                if let Err(e) = gateway.logger.write(entry).await {
                    log::warn!(
                        "lifecycle: disclosure-log write failed for omitted \
                         cross-Persona entity_facts row (id='{}'): {e} — \
                         fact still omitted from context.",
                        fact.id,
                    );
                }
            }

            log::warn!(
                "lifecycle: entity_facts row (id='{}', field='{}', \
                 origin_persona_id={:?}) omitted from context — not present \
                 in confirmed_cross_persona_fact_ids (decisions.id=639).",
                fact.id,
                fact.field_name,
                fact.origin_persona_id,
            );
            return Ok(());
        }

        if fact.source_persona_id == self.persona_id {
            // This Persona's own fact: include normally.
            track
                .add_entity_fact(fact)
                .map_err(|e| LifecycleError::PersonalStore(e.to_string()))?;
            return Ok(());
        }

        // source_persona_id != persona_id AND cross_persona_export = false.
        // Per decisions.id=546: "should be unreachable" if the fact model
        // is correct. Hard block, flagged as a system integrity error.
        Err(LifecycleError::ProvenanceIntegrityViolation(format!(
            "entity_facts row (field='{}', source_persona_id='{}') does not \
             belong to this run's persona ('{}') and cross_persona_export is \
             false — decisions.id=546 integrity violation. This case should \
             be unreachable under correct fact-model behavior.",
            fact.field_name, fact.source_persona_id, self.persona_id,
        )))
    }

    /// Load artifact versions for guide IDs declared in this focus's steps.
    /// Non-fatal: returns empty IndexMap on DB error.
    /// Python oracle: FocusRun._load_guide_versions()
    async fn load_guide_versions(&self, guide_ids: &[String]) -> IndexMap<String, String> {
        if guide_ids.is_empty() {
            return IndexMap::new();
        }
        let Ok(mut conn) = self.pool.acquire().await else {
            return IndexMap::new();
        };
        let placeholders = guide_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let query_str = format!(
            "SELECT artifact_id, version FROM artifact_versions \
             WHERE artifact_type = 'guide' AND artifact_id IN ({placeholders}) AND revoked = 0"
        );
        let mut q = sqlx::query(&query_str);
        for id in guide_ids {
            q = q.bind(id);
        }
        match q.fetch_all(&mut *conn).await {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|r| {
                    let id: String = r.try_get("artifact_id").ok()?;
                    let ver: String = r.try_get("version").ok()?;
                    Some((id, ver))
                })
                .collect(),
            Err(e) => {
                log::warn!("lifecycle: load_guide_versions failed: {e}");
                IndexMap::new()
            }
        }
    }

    /// Load artifact versions for all active system operators.
    /// Non-fatal: returns empty IndexMap on DB error.
    /// Python oracle: FocusRun._load_operator_versions()
    async fn load_operator_versions(&self) -> IndexMap<String, String> {
        let Ok(mut conn) = self.pool.acquire().await else {
            return IndexMap::new();
        };
        match sqlx::query(
            "SELECT artifact_id, version FROM artifact_versions \
             WHERE artifact_type = 'operator' AND revoked = 0",
        )
        .fetch_all(&mut *conn)
        .await
        {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|r| {
                    let id: String = r.try_get("artifact_id").ok()?;
                    let ver: String = r.try_get("version").ok()?;
                    Some((id, ver))
                })
                .collect(),
            Err(e) => {
                log::warn!("lifecycle: load_operator_versions failed: {e}");
                IndexMap::new()
            }
        }
    }

    // =========================================================================
    // Phase 4 — EXECUTE
    // =========================================================================

    /// items.id=886: seed this pass's store tokens (see conductor::seeding).
    /// Called once at the start of every execute(), so a resumed or re-entered
    /// pass reads the stores again. A Focus that uses no bound name does no I/O.
    /// A failure is a LifecycleError and no step runs.
    async fn seed_store_tokens(&mut self) -> Result<(), LifecycleError> {
        let tokens = {
            let def = self
                .focus_def
                .as_ref()
                .expect("execute() asserted focus_def");
            let row_vars = row_output_vars(&def.steps);
            crate::conductor::seeding::seed_pass(
                &self.user_id,
                &self.persona_id,
                self.key_hex.as_deref().unwrap_or(""),
                self.context_key.as_deref(),
                &self.focus_id,
                &def.steps,
                &row_vars,
                &self.launch,
                &self.pool,
            )
            .await?
        };
        self.store_tokens = tokens;
        // G1-1: a resumed pass sees the names that were absent at its start as absent
        // again, though its own writers stored them before it parked.
        match &self.pass_start_absent {
            Some(absent) => {
                for name in absent {
                    self.store_tokens.seeds.remove(name);
                }
            }
            None => {
                let def = self
                    .focus_def
                    .as_ref()
                    .expect("execute() asserted focus_def");
                let absent = crate::conductor::resume_pin::versioned_names(&def.steps)
                    .into_iter()
                    .filter(|n| !self.store_tokens.seeds.contains_key(*n))
                    .map(str::to_owned)
                    .collect();
                self.pass_start_absent = Some(absent);
            }
        }
        Ok(())
    }

    /// Run the step loop. Returns Some(RunResult) on early exit (cloud_frontier boundary
    /// or step failure), None when all steps complete normally -> proceed to output().
    /// Python oracle: FocusRun.execute()
    pub async fn execute(&mut self) -> Result<Option<RunResult>, LifecycleError> {
        // Programmer-error guards (not privacy invariants — see D6-348).
        assert!(
            self.personal_track
                .as_ref()
                .map(|t| t.is_sealed())
                .unwrap_or(false),
            "execute() requires a sealed PersonalTrack"
        );
        assert!(self.task_track.is_some(), "execute() requires task_track");
        assert!(
            self.shared_state.is_some(),
            "execute() requires shared_state"
        );
        assert!(self.focus_def.is_some(), "execute() requires focus_def");
        assert!(
            self.focus_run_id.is_some(),
            "execute() requires focus_run_id"
        );
        assert!(
            self.failure_handler.is_some(),
            "execute() requires failure_handler"
        );
        assert!(
            self.privacy_gateway.is_some(),
            "execute() requires privacy_gateway"
        );

        // items.id=886: pass start. Read the bound names this Focus uses from the
        // session and case stores (none: no database is opened). A read that
        // fails fails the pass here, before any step runs.
        self.seed_store_tokens().await?;

        let checkpoint_every = std::env::var("QR_CHECKPOINT_EVERY_N_STEPS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(3);

        // COND1-2 (a): a run that parked on a recorded step's Gate 3 review resumes
        // AFTER that step (rehydrate_focus_run). Its recorded output is reviewed again
        // first, with the user's answers now stored; the step is not run again.
        if let Some(action_id) = self.promotion_review_pending.take() {
            let review = self.review_recorded_step(&action_id).await?;
            if review.is_none() {
                self.accept_recorded_step(&action_id);
            }
            if let Some(failure) = review {
                self.reject_recorded_step(&action_id);
                if self.failure_ends_run(&failure) {
                    return Ok(Some(self.stopped().await));
                }
                if failure.action == FailureAction::Degrade {
                    self._checkpointing_suspended = true;
                } else {
                    let result = self.handle_step_failure(failure).await?;
                    return Ok(Some(result));
                }
            }
        }

        let start = self.current_step;
        let step_count = self.focus_def.as_ref().unwrap().steps.len();
        let mut checkpoint_counter: usize = 0;

        for offset in 0..step_count.saturating_sub(start) {
            let i = start + offset;
            self.current_step = i;

            // items.id=778: the user chose 'Stop and save' for a key rotation.
            if self.stop_requested() {
                return Ok(Some(self.stopped().await));
            }

            // Clone step to release focus_def borrow before &mut self calls below.
            let step = self.focus_def.as_ref().unwrap().steps[i].clone();

            // items.id=878 (decisions.id=938, G1): a row whose guard is false is
            // SKIPPED, evaluated now over the live track variables. This sits
            // before everything else in the iteration on purpose, so a skipped
            // step emits no status or completion event, writes no ledger row,
            // gate or checkpoint, advances no checkpoint counter and records
            // nothing on the track. Its ordinal is simply passed over. A resume
            // after a checkpointed step re-evaluates the guard on the rebuilt
            // track (rehydrate_focus_run restores every recorded output), so it
            // lands on the same path. YAML-authored steps never carry a guard.
            let clauses = step.guards();
            if !clauses.is_empty() {
                let mut vars = guard::track_vars(self.task_track.as_ref().unwrap());
                // items.id=886: a bound name is a variable from row 0. LOAD
                // rejects an output_var with a bound name, so nothing is
                // overwritten here. An absent session name has no entry.
                vars.extend(self.store_tokens.seeds.clone());
                // items.id=887: and the ids store writers published this pass.
                vars.extend(self.store_vars.clone());
                // items.id=889: every clause must hold (AND). The first one
                // that does not is the one logged.
                if let Some(g) = guard::first_false(&clauses, &vars) {
                    log::debug!(
                        "lifecycle: step '{}' skipped, guard on '{}' is false",
                        step.action_id,
                        g.var
                    );
                    self.skipped_steps += 1;
                    continue;
                }
            }

            // items.id=887: a store writer. Reached only when its guard is true
            // (a skipped row never gets here, so it writes nothing). It makes no
            // model call and emits, ledgers, checkpoints and records NOTHING, like
            // a skipped row, and a failure stops the pass here (fail closed).
            if let Some(op) = &step.store_op {
                self.execute_store_writer(&step, op).await?;
                continue;
            }

            // items.id=908: with no voice profile and no voice setting of the user's
            // own, the voice step hands the draft on as it is, with no model call.
            if self.pass_voice_step_on(&step) {
                self.skipped_steps += 1;
                continue;
            }

            // items.id=129: a block step is internal bookkeeping, not
            // something the user is waiting on. It emits neither a start nor a
            // completion event: its verdict is advisory text and must not
            // reach the chat's live view (ChatPane replaces its live content
            // with every step_content). The step is still recorded on the
            // TaskTrack so later steps can read it by output_var.
            let is_block = step.block_stable_id.is_some();
            if !is_block {
                self.emit_status("running", Some(&step.display_name));
            }

            // items.id=574 piece (c), pulled in by items.id=496: the
            // schedule_trigger gate just below needs a ledger row to set
            // scheduled_for on, and today only reenter_step() writes to
            // focus_run_steps -- this is the ordinary-forward-path insert
            // that piece was still missing. Non-fatal, same tolerance the
            // periodic/Tier-3 checkpoint writes elsewhere in this loop
            // already have -- a ledger-write failure shouldn't abort an
            // otherwise-successful step.
            if let Err(e) = self.ensure_focus_run_step_row(&step.action_id, i).await {
                log::warn!("lifecycle: focus_run_steps ledger write failed: {e}");
            }

            // items.id=496 (Q2): a composition-authored step's one-shot
            // schedule_trigger gates execution eligibility, checked before
            // requires_user_handoff. YAML-authored steps never have one
            // (tokens.rs::ActionDefinition's own doc comment), so this is a
            // no-op for every Focus shipped before this item. A
            // schedule_trigger step on a run with no topic_id is a real
            // authoring error (same Topic-anchor requirement
            // HighPriorityTrigger already has) -- fails loudly here rather
            // than parking forever, since resolve_trigger_anchor() alone
            // has no way to ever resolve an anchor that structurally
            // cannot exist.
            if let Some(trigger) = &step.schedule_trigger {
                if self.topic_id.is_none() {
                    return Err(LifecycleError::ValidationFailed(format!(
                        "step '{}' declares a schedule_trigger but this run has no topic_id",
                        step.action_id
                    )));
                }
                let anchor = self.resolve_trigger_anchor(trigger).await?;
                let now_ts = Utc::now();
                let is_active = anchor.is_some_and(|a| trigger.is_active(a, now_ts));
                if !is_active {
                    // anchor.map(...) when the Topic's anchor field isn't
                    // set yet: scheduled_for = now(), so the sweep re-checks
                    // every tick until the anchor appears, then correctly
                    // transitions to active once trigger.is_active() sees
                    // it -- a self-correcting retry, not a stuck state.
                    let scheduled_for = anchor.map(|a| a + trigger.offset).unwrap_or(now_ts);
                    if let Err(e) = self
                        .mark_focus_run_step_scheduled(&step.action_id, scheduled_for)
                        .await
                    {
                        log::warn!("lifecycle: schedule_trigger ledger write failed: {e}");
                    }
                    if !self._checkpointing_suspended {
                        if let Err(e) = self
                            .write_checkpoint_for(
                                &step.action_id,
                                CheckpointPark::AwaitingSchedule(scheduled_for),
                                Utc::now(),
                            )
                            .await
                        {
                            log::warn!("lifecycle: schedule checkpoint write failed: {e}");
                        }
                    }
                    self.write_focus_run_record_logged("awaiting_schedule")
                        .await;
                    self.emit_status("awaiting_schedule", Some(&step.display_name));
                    return Ok(Some(RunResult {
                        focus_run_id: self.focus_run_id.clone().unwrap_or_default(),
                        status: "awaiting_schedule".to_owned(),
                        output_id: None,
                        output_content: None,
                        failure: None,
                        crisis_resource_block: None,
                    }));
                }
            }

            // Handoff-pause boundary (items.id=439, Part 6d — fully decoupled
            // from external_access, formerly step.routing_tier == 3):
            // checkpoint (if not suspended), set status, return early.
            if step.requires_user_handoff {
                if !self._checkpointing_suspended {
                    if let Err(e) = self
                        .write_checkpoint_for(
                            &step.action_id,
                            CheckpointPark::AwaitingUser,
                            Utc::now(),
                        )
                        .await
                    {
                        log::warn!("lifecycle: Tier 3 checkpoint write failed: {e}");
                    }
                }
                self.write_focus_run_record_logged("awaiting_user").await;
                // R1 crisis-handling floor (items.id=297): cloud_frontier is a pause
                // before OUTPUT, so without this the crisis-flagged run's
                // resource block would never surface -- see crisis.rs module
                // doc for the scope boundary this closes.
                let crisis_resource_block = if self.crisis_floor_triggered {
                    Some(crate::conductor::crisis::resource_block())
                } else {
                    None
                };
                // items.id=317: the draft awaiting Gate3 review is whatever
                // the last completed step produced -- OUTPUT is never
                // reached from this pause, so without capturing it here it's
                // lost and the assistant message's content stays empty
                // forever (send_message's backfill only pulls from
                // output_store, which this run never writes to).
                let draft_content = self
                    .task_track
                    .as_ref()
                    .and_then(|tt| tt.last_output())
                    .map(|s| s.to_owned());
                self.emit_status_with_content(
                    "awaiting_user",
                    Some(&step.display_name),
                    draft_content.as_deref(),
                    crisis_resource_block.as_deref(),
                );
                return Ok(Some(RunResult {
                    focus_run_id: self.focus_run_id.clone().unwrap_or_default(),
                    status: "awaiting_user".to_owned(),
                    output_id: None,
                    output_content: draft_content,
                    failure: None,
                    crisis_resource_block,
                }));
            }

            let recorded_before = self.recorded_steps();
            let step_failure = self.execute_step(&step, i).await?;
            self.reject_unfinished_steps(recorded_before, step_failure.is_some());

            // items.id=778: a step that failed because it was stopped is not a
            // failure to park or retry; the run is cancelled. items.id=816: a
            // user's Cancel and an API Chat Stop during a retry wait end here
            // too.
            if step_failure
                .as_ref()
                .is_some_and(|f| self.failure_ends_run(f))
            {
                return Ok(Some(self.stopped().await));
            }

            if let Some(failure) = step_failure {
                if failure.action == FailureAction::Degrade {
                    // F8: suspend checkpointing and continue with next step.
                    self._checkpointing_suspended = true;
                    continue;
                }
                let result = self.handle_step_failure(failure).await?;
                return Ok(Some(result));
            }

            // Step completed successfully -- emit its real content for
            // ChatPane.tsx's staged/incremental reveal (items.id=245-ish),
            // distinct from the step-START announcement above (which fires
            // before content exists). last_output() is the step just pushed
            // by execute_step() above.
            if !is_block {
                // items.id=906: a reply a store writer parses (the brief's JSON) is
                // not for the screen. The step's name is still sent.
                let step_content = self
                    .task_track
                    .as_ref()
                    .and_then(|tt| tt.last_output())
                    .filter(|_| {
                        !self
                            .focus_def
                            .as_ref()
                            .is_some_and(|d| output_is_parsed_only(&d.steps, &step))
                    })
                    .map(|s| s.to_owned());
                self.emit_step_complete(&step.display_name, step_content.as_deref());
            }

            checkpoint_counter += 1;
            // items.id=1028 R1: the step a run was parked at is saved at once. An
            // interruption would otherwise resume at it and run it a second time.
            let resumed_step_done = std::mem::take(&mut self.checkpoint_resumed_step);
            if (resumed_step_done || checkpoint_counter >= checkpoint_every)
                && !self._checkpointing_suspended
            {
                if let Err(e) = self.write_checkpoint(&step.action_id).await {
                    log::warn!("lifecycle: periodic checkpoint write failed: {e}");
                    // items.id=1047 (R29-F2): the parking snapshot is still the
                    // latest one, so the next completed step tries again.
                    self.checkpoint_resumed_step = resumed_step_done;
                }
                checkpoint_counter = 0;
            }
        }

        Ok(None) // All steps completed — proceed to Phase 5 OUTPUT
    }

    /// Give this run its writer lease and bind the lease to the run's id, so a
    /// user's cancel can find the run (items.id=816, `cancel_run`). The id must
    /// already be set (by `authorize` or `rehydrate_focus_run`, which every
    /// caller has run): without it nothing could be bound, so this fails and
    /// attaches nothing, and the lease is released as it drops, rather than
    /// leave a run that Cancel cannot reach.
    pub(crate) fn attach_lease(
        &mut self,
        lease: crate::auth::writer_gate::WriterLease,
    ) -> Result<(), LifecycleError> {
        let Some(run_id) = self.focus_run_id.as_deref() else {
            return Err(LifecycleError::ValidationFailed(
                "a run's id must be set before its writer lease is attached".to_owned(),
            ));
        };
        lease.bind_run(run_id);
        // items.id=891: and to its Persona and Focus, so the purge of a Focus's
        // data can find and stop it.
        lease.bind_focus(&self.persona_id, &self.focus_id);
        self.lease = Some(lease);
        Ok(())
    }

    /// Whether the user chose to stop this run for a key rotation
    /// (items.id=778) or cancelled it (items.id=816): its lease's stop token
    /// has been tripped.
    pub(crate) fn stop_requested(&self) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|l| l.stop_token().is_cancelled())
    }

    /// Whether a failed step ends this run as cancelled (items.id=778, 816):
    /// the lease's stop token is tripped, or the step itself reports a user
    /// Stop (an API Chat Stop during a retry wait trips only the stream's
    /// child token, so the lease token is not tripped). `USER_STOP` is built
    /// only by `stopped_failure` in executor.rs.
    fn failure_ends_run(&self, failure: &FailureResult) -> bool {
        self.stop_requested() || is_user_stop(failure)
    }

    /// End a stopped run (items.id=778, 816; handoff 4 task 14): every stop
    /// path in execute() returns this.
    async fn stopped(&mut self) -> RunResult {
        self.keep_paid_replies_after_sign_out().await;
        self.stopped_result()
    }

    /// Whether an explicit sign-out stopped this run's paid calls (handoff 4
    /// task 14): its lease's paid-call token is tripped while its own stop
    /// token is not. A user's Cancel or a rotation's stop trips the stop token,
    /// and with it the paid-call token, which is its child.
    fn signed_out(&self) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|l| l.paid_stop_token().is_cancelled() && !l.stop_token().is_cancelled())
    }

    fn recorded_steps(&self) -> usize {
        self.task_track.as_ref().map_or(0, |t| t.steps().len())
    }

    /// Mark what one execute_step call recorded and did not finish: everything
    /// if it failed (Step 13 fails after Step 12 recorded the text), and every
    /// copy but the last if a retry recorded the step again.
    fn reject_unfinished_steps(&mut self, recorded_before: usize, failed: bool) {
        let now = self.recorded_steps();
        let end = if failed { now } else { now.saturating_sub(1) };
        self.rejected_steps.extend(recorded_before..end);
    }

    /// Mark the recorded step whose Gate 3 review did not pass on resume.
    fn reject_recorded_step(&mut self, action_id: &str) {
        let position = self.recorded_position(action_id);
        self.rejected_steps.extend(position);
    }

    /// The recorded step passed its review on resume: it finished. The attempt
    /// that parked it was marked, and the snapshot carried the mark here. An
    /// earlier copy a retry recorded stays marked.
    fn accept_recorded_step(&mut self, action_id: &str) {
        if let Some(position) = self.recorded_position(action_id) {
            self.rejected_steps.remove(&position);
        }
    }

    /// Where the step's last recorded copy is on the task track.
    fn recorded_position(&self, action_id: &str) -> Option<usize> {
        self.task_track
            .as_ref()
            .and_then(|t| t.steps().iter().rposition(|s| s.action_id == action_id))
    }

    /// The replies of the steps that used a hosted model and finished, in the
    /// order they ran, separated by a blank line.
    fn paid_replies(&self) -> String {
        let Some(track) = self.task_track.as_ref() else {
            return String::new();
        };
        track
            .steps()
            .iter()
            .enumerate()
            .filter(|(i, s)| {
                s.routing_tier_used >= 2
                    && !s.content.trim().is_empty()
                    && !self.rejected_steps.contains(i)
            })
            .map(|(_, s)| s.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// items.id=576 option A (Jason): a run stopped by a sign-out keeps the
    /// replies already received from its earlier paid steps. Every finished
    /// hosted step's text goes on the chat's reply row, in order, marked
    /// `cancelled`; a local step's text is not saved. Text a stopped stream
    /// already left on the row stays, after them (decisions.id=883). The crisis
    /// resources go with it, as they go with any finished reply. A run with no
    /// chat reply row keeps nothing; a failed write is reported like any lost
    /// reply.
    async fn keep_paid_replies_after_sign_out(&self) {
        if !self.signed_out() {
            return;
        }
        let mut content = self.paid_replies();
        if content.is_empty() {
            return;
        }
        let (Some(run_id), Some(key_hex)) = (self.focus_run_id.as_deref(), self.key_hex.as_deref())
        else {
            return;
        };
        // A read that fails leaves nothing to append; the write below then
        // fails the same way and is reported.
        if let Ok(Some(reply)) =
            crate::persistence::message_store::find_assistant_message_by_focus_run_id(
                &self.user_id,
                &self.persona_id,
                key_hex,
                run_id,
            )
            .await
        {
            if !reply.is_error && !reply.content.is_empty() {
                content.push_str("\n\n");
                content.push_str(&reply.content);
            }
        }
        if self.crisis_floor_triggered {
            content.push_str("\n\n");
            content.push_str(&crate::conductor::crisis::resource_block());
        }
        let kept = crate::write_failure::retry_transient(|| async {
            crate::persistence::message_store::set_reply_outcome(
                &self.user_id,
                &self.persona_id,
                key_hex,
                run_id,
                crate::persistence::message_store::ReplyStatus::Cancelled,
                Some(&content),
            )
            .await
            .map_err(|e| e.to_string())
        })
        .await;
        match kept {
            Ok(false) => {} // not a chat send: there is no reply row to keep it on
            Ok(true) => log::info!(
                "lifecycle: run {run_id} stopped by a sign-out; the reply from its earlier \
                 steps is kept, marked incomplete"
            ),
            Err(e) => crate::write_failure::report(
                self.app_handle.as_ref(),
                crate::write_failure::Lost::Reply,
                &format!(
                    "lifecycle: could not keep the reply of run {run_id} after a sign-out: {e}"
                ),
            ),
        }
    }

    /// The result of a run stopped for a key rotation: `cancelled`, with no
    /// failure to show. `execute_and_finish` hands this status to `cleanup`,
    /// which writes `cancelled` to focus_runs and purges the snapshots. A
    /// streamed reply's partial text was already kept by the executor.
    fn stopped_result(&self) -> RunResult {
        self.emit_status("cancelled", None);
        RunResult {
            focus_run_id: self.focus_run_id.clone().unwrap_or_default(),
            status: "cancelled".to_owned(),
            output_id: None,
            output_content: None,
            failure: None,
            crisis_resource_block: None,
        }
    }

    /// items.id=887: run one store-writer row (decisions.id=939 section 4). The
    /// handler (conductor::store_writer) calls only the typed, latch-gated store
    /// functions with the running focus_id and context_key. Arguments are read
    /// from the pass's variables: the track's outputs, the ids earlier writers
    /// published, and the seeded session names. A failure of any kind is an Err
    /// and ends the pass; a one-time chat's refusal is Ok and writes nothing.
    async fn execute_store_writer(
        &mut self,
        step: &ActionDefinition,
        op: &store_op::StoreOp,
    ) -> Result<(), LifecycleError> {
        use crate::conductor::store_writer::{
            run_store_op, Collection, Entities, Outcome, StoreWriteError, WriterContext,
        };

        // items.id=920: a FRESH read, immediately before THIS op, mirroring how
        // the store re-reads the latch inside every write. Not the AUTHORIZE
        // snapshot: a withdrawal between two ops refuses the second. It comes
        // FIRST, before the outputs.db is opened: a refusal opens no store.
        let collection = self.current_collection().await;
        if collection != Collection::Granted && op.op.requires_collection_consent() {
            log::debug!(
                "lifecycle: store writer '{}' ({}) -> {:?}",
                step.action_id,
                op.op.as_str(),
                Outcome::RefusedNoConsent
            );
            return Ok(());
        }

        // G1-2: a pass whose reply was cut at the output limit does not replace
        // the working draft. The cut reply is still recorded (and marked) on the
        // track; only the store write is skipped, so the last whole draft stays.
        if let Some(track) = self.task_track.as_ref() {
            if !cut_reply_keeps_the_draft(op, track) {
                log::warn!(
                    "lifecycle: store writer '{}' ({}) skipped: a reply in this pass was cut at the output limit",
                    step.action_id,
                    op.op.as_str()
                );
                return Ok(());
            }
        }

        let run_id = self.focus_run_id.clone().unwrap_or_default();
        let mut vars = guard::track_vars(self.task_track.as_ref().ok_or_else(|| {
            LifecycleError::ValidationFailed(format!(
                "step '{}': store writer run without a task track",
                step.action_id
            ))
        })?);
        vars.extend(self.store_vars.clone());
        vars.extend(self.store_tokens.seeds.clone());

        let mut conn = crate::persistence::output_store::open_outputs_db(
            &self.user_id,
            &self.persona_id,
            self.key_hex.as_deref().unwrap_or(""),
        )
        .await
        .map_err(|e| StoreWriteError::Open(e.to_string()))?;
        // items.id=891: the persona's personal.db is opened only for an operation
        // that writes an entity or names an entity id. Its connection travels as
        // Entities::Verified, so every entity id the row names is checked against
        // it before the write (conductor::entity_writer).
        let mut personal = if op.op.is_entity_op() || op.op.takes_entity_ids() {
            Some(
                crate::persistence::personal_store::open_personal_db(
                    &self.user_id,
                    &self.persona_id,
                    self.key_hex.as_deref().unwrap_or(""),
                )
                .await
                .map_err(|e| StoreWriteError::Open(e.to_string()))?,
            )
        } else {
            None
        };
        let entities = match personal.as_mut() {
            Some(conn) => Entities::Verified(conn),
            None => Entities::NotNeeded,
        };
        let user_messages = self.user_messages();
        let ctx = WriterContext {
            context_key: self.context_key.as_deref(),
            persona_id: &self.persona_id,
            focus_id: &self.focus_id,
            run_id: &run_id,
            action_id: &step.action_id,
            // Re-checked inside run_store_op, which is the contract the writer
            // tests pin.
            collection,
            // items.id=387: for handoff_ingest alone (see handoff_writer.rs).
            user_id: &self.user_id,
            data_key: self
                .key_hex
                .as_deref()
                .map(crate::conductor::handoff_writer::SecretHex::new),
            turn_text: self.current_turn.as_ref().map(|t| t.lend()),
            document_type: self.launch.document_type.as_deref(),
            go_ahead: self.current_turn.as_ref().is_some_and(|t| t.is_go_ahead()),
            user_messages: &user_messages,
        };
        let done = run_store_op(&mut conn, entities, &ctx, op, &vars).await?;
        log::debug!(
            "lifecycle: store writer '{}' ({}) -> {:?}",
            step.action_id,
            op.op.as_str(),
            done.outcome
        );
        if let Some((var, id)) = done.published {
            self.store_vars.insert(var, id);
        }
        // items.id=908: in quick mode the notes are written and drafted from in one
        // pass, so what was just stored is seeded now and not only at the next pass.
        // Every other mode shows the notes and waits.
        if let Some(text) = done.stored_brief {
            if self.launch.mode.as_deref() == Some("quick") {
                self.store_tokens.seeds.insert(
                    crate::persistence::pass_artifact_store::ArtifactKind::ContentBrief
                        .as_str()
                        .to_owned(),
                    text,
                );
            }
        }
        // items.id=906: brief_show's text is the pass's reply. No model wrote it.
        if let Some(text) = done.reply {
            if let Some(track) = self.task_track.as_mut() {
                track.add_step(TaskStep {
                    action_id: step.action_id.clone(),
                    output_var: None,
                    content: text.clone(),
                    sensitivity_severity: 1,
                    routing_tier_used: 1,
                    personal_flagged: false,
                    audit_unavailable: false,
                    truncated: false,
                    producer: None,
                });
                self.emit_step_complete(&step.display_name, Some(&text));
            }
        }
        Ok(())
    }

    /// items.id=387 (S3): run a RENDER block row, the outbound half of a manual
    /// hand-off. It renders the row's template from its DECLARED INPUTS ONLY (the
    /// pass's variables, filtered by the row's own declaration), records the starter
    /// on the TaskTrack as the pass's output, and then marks the hand-off pending
    /// (conductor::handoff_render::mark_pending: the typed session store, latch-
    /// gated, not consent-gated). No model, no provider, no gate: the copy-time
    /// review is the gate when the user copies the starter (decisions.id=846).
    /// An empty starter or a failed marker fails the pass closed, and the starter is
    /// recorded only after the marker is set, so a failed pass shows no starter.
    async fn execute_handoff_render(
        &mut self,
        step: &ActionDefinition,
    ) -> Result<Option<FailureResult>, LifecycleError> {
        let mut values = guard::track_vars(self.task_track.as_ref().ok_or_else(|| {
            LifecycleError::ValidationFailed(format!(
                "step '{}': render row run without a task track",
                step.action_id
            ))
        })?);
        // Declared bound names (seeded at pass start) and the turn window, only when
        // the row declares them: render_starter takes declared names alone.
        values.extend(self.store_tokens.seeds.clone());
        // items.id=883: the starter is external, so it gets the user's own turns only.
        values.insert("user_input".to_owned(), self.external_input.clone());

        let starter =
            crate::conductor::handoff_render::render_starter(step, &values, &self.focus_id)
                .map_err(|e| LifecycleError::ValidationFailed(e.to_string()))?;

        // Mark the hand-off pending (a chat is required: a run with no chat has no
        // session to remember it in, and renders the starter alone).
        if let Some(key) = self.context_key.clone() {
            let run_id = self.focus_run_id.clone().unwrap_or_default();
            let mut conn = crate::persistence::output_store::open_outputs_db(
                &self.user_id,
                &self.persona_id,
                self.key_hex.as_deref().unwrap_or(""),
            )
            .await
            .map_err(|e| crate::conductor::store_writer::StoreWriteError::Open(e.to_string()))?;
            let marked = crate::conductor::handoff_render::mark_pending(
                &mut conn,
                &key,
                &self.focus_id,
                &run_id,
                &step.action_id,
            )
            .await
            .map_err(crate::conductor::store_writer::StoreWriteError::from)?;
            log::debug!(
                "lifecycle: hand-off render '{}' -> {:?}",
                step.action_id,
                marked
            );
        }

        let output_var = step.output_var.clone().filter(|v| !v.is_empty());
        // The starter carries its declared inputs' content out of the device when the
        // user copies it, so its record is at least as sensitive as the steps that
        // produced them (highest severity, any personal flag).
        // items.id=884's rider: a declared input that is store-backed (a bound name, a
        // variable derived from one, or user_input in a Focus that ingests a pasted
        // reply) counts as personal (handoff_render::inherit_from_inputs, rule 2).
        let store_backed = self
            .focus_def
            .as_ref()
            .map(|def| {
                crate::conductor::handoff_render::store_backed_inputs(
                    &def.steps,
                    &row_output_vars(&def.steps),
                )
            })
            .unwrap_or_default();
        let track = self.task_track.as_mut().expect("checked above");
        let inherited =
            crate::conductor::handoff_render::inherit_from_inputs(step, track, &store_backed);
        track.add_step(TaskStep {
            action_id: step.action_id.clone(),
            output_var,
            content: starter,
            sensitivity_severity: inherited.sensitivity_severity,
            // Local, no provider: the render itself calls nothing.
            routing_tier_used: 1,
            personal_flagged: inherited.personal_flagged,
            audit_unavailable: inherited.audit_unavailable,
            truncated: false,
            producer: None,
        });
        Ok(None)
    }

    /// items.id=908 (Jason's ruling): the voice step runs when the Persona has a
    /// voice profile for this document type, or the user changed tone, formality,
    /// directness or pacing from the type's default. Otherwise, for a cb-13 apply
    /// row, the input is recorded under the row's output name and no model is asked.
    /// Returns true when the row was handled that way.
    fn pass_voice_step_on(&mut self, step: &ActionDefinition) -> bool {
        use crate::conductor::model_block::voice::VoiceMode;
        use crate::conductor::model_block::BlockSpec;

        let input_var = self.focus_def.as_ref().and_then(|def| {
            def.model_origins
                .iter()
                .find(|o| o.action_id == step.action_id)
                .and_then(|o| match &o.parsed.spec {
                    BlockSpec::Voice(v) if v.mode == VoiceMode::Apply => v.input_var.clone(),
                    _ => None,
                })
        });
        let (Some(input_var), Some(output_var)) = (input_var, step.output_var.clone()) else {
            return false;
        };
        let document_type = self.launch.document_type.clone();
        let has_profile = self
            .personal_track
            .as_ref()
            .is_some_and(|t| !t.voice_profile_for(document_type.as_deref()).is_empty());
        if has_profile || self.voice_settings_changed() {
            return false;
        }
        let Some(track) = self.task_track.as_mut() else {
            return false;
        };
        let Some(input) = track
            .steps()
            .iter()
            .rev()
            .find(|s| s.output_var.as_deref() == Some(input_var.as_str()))
        else {
            return false;
        };
        let mut passed = input.clone();
        passed.action_id = step.action_id.clone();
        passed.output_var = Some(output_var);
        track.add_step(passed);
        true
    }

    /// Whether the run's tone, formality, directness or pacing is not its document
    /// type's default (a saved adjustment or a change for this run).
    fn voice_settings_changed(&self) -> bool {
        let (Some(run), Some(id)) = (&self.launch.settings, &self.launch.document_type) else {
            return false;
        };
        let Ok(registry) = crate::conductor::model_block::document_type::registry() else {
            return false;
        };
        registry
            .types
            .iter()
            .find(|t| &t.id == id)
            .is_some_and(|t| {
                let d = &t.settings;
                (&d.tone, &d.formality, &d.directness, &d.pacing)
                    != (&run.tone, &run.formality, &run.directness, &run.pacing)
            })
    }

    /// items.id=129: run a composition-authored block step. Pure over the
    /// TaskTrack: no provider call, no PersonalTrack, no tier computation
    /// (a block step is LocalOnly by construction, see
    /// load_focus_definition_from_db()). The handler's output is recorded with
    /// TaskTrack::add_step, the only writer, so later steps can read it by
    /// output_var.
    ///
    /// A missing handler or customization here means a FocusDefinition was
    /// built without going through the loader (LOAD checks both). That is
    /// reported as a ValidationFailed error rather than assumed away.
    fn execute_block_step(
        &mut self,
        step: &ActionDefinition,
        block_id: &str,
    ) -> Result<Option<FailureResult>, LifecycleError> {
        let handler =
            crate::conductor::block_dispatch::block_handler(block_id).ok_or_else(|| {
                LifecycleError::ValidationFailed(format!(
                    "step '{}': block '{block_id}' has no compiled-in handler (the loader checks \
                     this at LOAD, so this FocusDefinition did not come from it)",
                    step.action_id
                ))
            })?;
        let customization = step.block_customization.as_ref().ok_or_else(|| {
            LifecycleError::ValidationFailed(format!(
                "step '{}': block '{block_id}' has no customization payload",
                step.action_id
            ))
        })?;
        // items.id=903 (decisions.id=963 ruling 3): the handler sees the seeds of the
        // names its row DECLARES and nothing else, read-only.
        let mut seeds = declared_seeds(step, &self.store_tokens.seeds);
        // items.id=906: a row that declares user_input (draft_check's sources: a number
        // the user corrected is not unsupported) reads the same text the draft does, the
        // user's messages alone. A model turn is never support.
        if step.declared_inputs.iter().any(|n| n == "user_input") {
            seeds.insert(
                "user_input".to_owned(),
                crate::conductor::conversation_fit::joined(&self.user_messages()),
            );
        }
        let task_track = self.task_track.as_mut().ok_or_else(|| {
            LifecycleError::ValidationFailed(format!(
                "step '{}': block step run without a task track",
                step.action_id
            ))
        })?;

        let inputs = crate::conductor::block_dispatch::BlockInputs {
            track: task_track,
            seeds: &seeds,
        };
        let out = (handler.run)(customization, &inputs).map_err(|e| {
            LifecycleError::ValidationFailed(format!(
                "step '{}': block '{block_id}': {e}",
                step.action_id
            ))
        })?;

        task_track.add_step(TaskStep {
            action_id: step.action_id.clone(),
            output_var: Some(out.output_var),
            content: out.content,
            // 1 = general: a block step never raises the run's sensitivity
            // ceiling (add_step keeps the max).
            sensitivity_severity: 1,
            // Local, no provider.
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        Ok(None)
    }

    /// Compute tier values (ADR-012 Amendment 3); construct StepContext;
    /// read floor_consent_preference; delegate to StepExecutor.
    ///
    /// Rust deviation from Python oracle:
    ///   StepContext holds step metadata only. PersonalTrack, TaskTrack,
    ///   SharedStateTrack, FailureHandler, PrivacyGateway, and ConductorScheduler
    ///   are borrowed from distinct FocusRun fields and passed separately to
    ///   StepExecutor::execute(). This satisfies D6-342 (no Arc<Mutex<>>) while
    ///   working within Rust's borrow checker constraints.
    ///
    /// Python oracle: FocusRun._execute_step()
    async fn execute_step(
        &mut self,
        step: &ActionDefinition,
        step_index: usize,
    ) -> Result<Option<FailureResult>, LifecycleError> {
        // items.id=496 (judgment calls 5/6), items.id=129: block_stable_id
        // dispatch. None is the unchanged path every YAML-authored step (and
        // a NULL-block composition row) takes. Some(id) runs the compiled-in
        // handler from conductor::block_dispatch::block_handler() -- the same
        // registry load_focus_definition_from_db() checks at LOAD -- and
        // records the result on the TaskTrack. A block step makes no provider
        // call and never reaches StepExecutor.
        // items.id=387: a RENDER block (cb-15) is dispatched before anything else
        // too: it makes no model call, so it never reaches the tier computation
        // below, the executor, a gate, the spend gate or a provider.
        if step.is_render_block() {
            return self.execute_handoff_render(step).await;
        }
        if let Some(block_id) = &step.block_stable_id {
            return self.execute_block_step(step, block_id);
        }

        let ctx = self.step_context(step, step_index).await;
        let scheduler = Arc::clone(&self.scheduler);

        // Borrow distinct fields of self simultaneously — Rust borrow checker allows
        // split field borrows within a single &mut self context.
        let personal_track = self.personal_track.as_ref().unwrap();
        let task_track = self.task_track.as_mut().unwrap();
        let shared_state = self.shared_state.as_mut().unwrap();
        let failure_handler = self.failure_handler.as_ref().unwrap();
        let privacy_gateway = self.privacy_gateway.as_ref().unwrap();

        Ok(StepExecutor::new()
            .execute(
                ctx,
                personal_track,
                task_track,
                shared_state,
                failure_handler,
                privacy_gateway,
                &scheduler,
                self.app_handle.as_ref(),
                &self.pool,
            )
            .await)
    }

    /// The StepContext of `step` (at `step_index`) for this run: its two tier axes,
    /// the provider resolution, the floor consent preference and the run's identity.
    /// Split out of execute_step unchanged so a resume that reviews a recorded step
    /// (COND1-2, review_recorded_step) builds the same context that step ran with.
    async fn step_context(&self, step: &ActionDefinition, step_index: usize) -> StepContext {
        // Axis 1: execution_tier — min(focus_max_permitted, focus_max_routing, step.routing_tier).
        // items.id=529: computed via ExternalAccess::min() (correct regardless
        // of any numbering) rather than raw u8::min() (which depended on the
        // legacy numbers' ordering matching ExternalAccess's real ordering —
        // a dependency that would have made AnonymousPreferred unsafe to
        // store numerically; see shared_020.sql's header comment). Bridged
        // back to u8 via execution_tier_ordinal() for this axis's own
        // downstream consumers, left untouched (items.id=528 territory).
        let execution_tier = {
            let fd = self.focus_def.as_ref().unwrap();
            execution_tier_ordinal(ExternalAccess::min(
                ExternalAccess::min(self._focus_max_permitted_tier, fd.max_routing_tier),
                step.routing_tier,
            ))
        };

        // Axis 2 input: this step's actual effective access, folding in its own
        // override — distinct from focus_external_access (Focus-level-only,
        // items.id=439), which the abstraction floor cannot correctly key off
        // alone (PROVIDER_REGISTRY_AND_TIER_MODEL_SPEC.md Part 7a).
        let effective_access = step
            .external_access_override
            .map(|o| o.min(self._focus_external_access))
            .unwrap_or(self._focus_external_access);

        // Axis 2: abstraction_tier with floor clamping (ADR-012 Amendment 3)
        let raw_abstraction = self._focus_privacy_tier.min(execution_tier);
        let abstraction_tier = if effective_access != ExternalAccess::LocalOnly {
            raw_abstraction.max(2) // floor clamp: abstraction_tier >= 2 when external access is live (items.id=444, Part 7)
        } else {
            raw_abstraction
        };

        log::debug!(
            "lifecycle: step={} execution_tier={} effective_access={} abstraction_tier={} \
             raw_abstraction={} focus_privacy_tier={}",
            step.action_id,
            execution_tier,
            effective_access.as_str(),
            abstraction_tier,
            raw_abstraction,
            self._focus_privacy_tier,
        );

        // Gate3 look-ahead: next step's execution_tier (see next_execution_tier_under()).
        let next_execution_tier: Option<u8> = {
            let fd = self.focus_def.as_ref().unwrap();
            next_execution_tier_under(
                &fd.steps,
                step_index,
                ExternalAccess::min(self._focus_max_permitted_tier, fd.max_routing_tier),
                self.look_ahead_plan(),
            )
        };

        // Clone values needed in the async block / StepContext before any &mut borrows.
        // Avoids holding references to self fields across the async block boundary.
        let persona_id = self.persona_id.clone();
        let focus_id = self.focus_id.clone();
        let focus_run_id = self.focus_run_id.clone().unwrap_or_default();
        let user_input = self.user_input.clone();
        let external_input = self.external_input.clone();
        let user_messages = self.user_messages();
        let persona_context = self._persona_context_rendered.clone();
        let focus_external_access = self._focus_external_access;
        let user_id = self.user_id.clone();

        // Floor consent preference (D5-152). Read from the Persona's encrypted
        // personal.db (items.id=661). Non-fatal -- the consent gate fires
        // normally if the read fails, or if the run has no key any more.
        let floor_consent_preference: Option<String> = async {
            let key_hex = self.key_hex.as_deref()?;
            let consent = crate::persistence::personal_store::read_floor_consent_preference(
                &user_id,
                &persona_id,
                key_hex,
            )
            .await
            .ok()??;
            match consent.mode.as_str() {
                "modified" => {
                    let stored_tier = consent.abstraction_tier? as u8;
                    (stored_tier <= abstraction_tier).then(|| "modified".to_owned())
                }
                "local" => Some("local".to_owned()),
                _ => None,
            }
        }
        .await;

        // Hosted-provider resolution (items.id=251/432, ceiling-aware since
        // items.id=692). Only relevant when the step's effective_access
        // permits external execution -- a LocalOnly step never dispatches to
        // a hosted provider. The candidate set is
        // providers.provider_type='cloud_inference_api' (items.id=430),
        // narrowed by the step's ceiling (anonymous_required keeps only
        // is_anonymous providers; anonymous_preferred ranks them first), then
        // resolved via user_provider_preference_store's Focus -> Persona ->
        // account precedence (items.id=428). An explicit user preference wins
        // among permitted providers. Three outcomes, see
        // provider_selection::resolve_external_provider: a selected provider;
        // none set up (or ambiguous, or a DB read failure) -> StepExecutor
        // raises the F10 MissingQrHostedConfig failure rather than guessing;
        // or the user's provider is excluded by the ceiling -> StepExecutor
        // raises ProviderExcludedByCeiling, naming the setting to change.
        // Gated on effective_access (the step's own typed capability ceiling,
        // computed above) rather than the execution_tier numeric bridge --
        // see StepContext::effective_access's own doc comment for why this
        // file keeps computing both.
        let (qr_hosted_provider_preference, qr_hosted_ceiling_excluded): (
            Option<String>,
            Option<String>,
        ) = if effective_access != ExternalAccess::LocalOnly {
            use crate::conductor::provider_selection::{
                resolve_external_provider, ExternalProviderResolution,
            };
            let resolution = match &self.chat_binding {
                // items.id=716: a bound conversation resolves its own
                // provider; the user's preference is not consulted. The
                // ceiling still applies.
                Some(bound) => {
                    crate::conductor::provider_selection::resolve_bound_provider(
                        &self.pool,
                        &bound.provider_id,
                        effective_access,
                    )
                    .await
                }
                None => {
                    resolve_external_provider(
                        &self.pool,
                        &user_id,
                        self.key_hex.as_deref().unwrap_or(""),
                        &persona_id,
                        &focus_id,
                        effective_access,
                    )
                    .await
                }
            };
            match resolution {
                ExternalProviderResolution::Selected(id) => (Some(id), None),
                ExternalProviderResolution::NotConfigured => (None, None),
                ExternalProviderResolution::ExcludedByCeiling { provider_name } => {
                    (None, Some(provider_name))
                }
            }
        } else {
            (None, None)
        };

        StepContext {
            step: step.clone(),
            focus_id,
            focus_run_id,
            user_input,
            external_input,
            user_messages,
            persona_context,
            focus_external_access,
            effective_access,
            execution_tier,
            abstraction_tier,
            raw_abstraction,
            floor_consent_preference,
            qr_hosted_provider_preference,
            qr_hosted_ceiling_excluded,
            next_execution_tier,
            retry_count: 0,
            focus_name: self
                .focus_def
                .as_ref()
                .map(|d| d.display_name.clone())
                .unwrap_or_default(),
            user_id: self.user_id.clone(),
            persona_id: self.persona_id.clone(),
            key_hex: self.key_hex.clone().unwrap_or_default(),
            attendance: self.attendance,
            // items.id=1080: a local reply's stream is dropped here for a step
            // that may not show its words as they arrive.
            stream: self.chat_stream.clone().filter(|s| {
                !s.is_local_reply()
                    || local_reply_may_stream(
                        self.focus_def.as_ref().map_or(0, |d| d.steps.len()),
                        step,
                        self.chat_binding.is_some(),
                        effective_access,
                        self.crisis_floor_triggered,
                    )
            }),
            stop: self.lease.as_ref().map(|l| l.stop_token().clone()),
            paid_stop: self.lease.as_ref().map(|l| l.paid_stop_token().clone()),
            bound: self.chat_binding.clone(),
            store_tokens: self.store_tokens.clone(),
            plan: self.plan.clone(),
        }
    }

    /// COND1-2: Step 13 (Gate 3) again over the recorded output of `action_id`, a step
    /// this run ran and recorded before it parked for the user's answers. The step is
    /// not run again. A step that is not in the Focus or not on the track fails the
    /// resume (fail closed).
    async fn review_recorded_step(
        &mut self,
        action_id: &str,
    ) -> Result<Option<FailureResult>, LifecycleError> {
        let missing = || {
            LifecycleError::ValidationFailed(format!(
                "the step '{action_id}' awaiting its promotion review is not recorded in this run"
            ))
        };
        let steps = &self.focus_def.as_ref().unwrap().steps;
        let index = steps
            .iter()
            .position(|s| s.action_id == action_id)
            .ok_or_else(missing)?;
        let step = steps[index].clone();
        let recorded = self
            .task_track
            .as_ref()
            .unwrap()
            .steps()
            .iter()
            .rev()
            .find(|s| s.action_id == action_id)
            .cloned()
            .ok_or_else(missing)?;
        let ctx = self.step_context(&step, index).await;
        let shared_state = self.shared_state.as_mut().unwrap();
        let failure_handler = self.failure_handler.as_ref().unwrap();
        let privacy_gateway = self.privacy_gateway.as_ref().unwrap();
        Ok(StepExecutor::new()
            .review_recorded_step(
                ctx,
                &recorded,
                shared_state,
                failure_handler,
                privacy_gateway,
                self.app_handle.as_ref(),
            )
            .await)
    }

    /// Update run status based on failure action; build RunResult.
    /// Python oracle: FocusRun._handle_step_failure()
    async fn handle_step_failure(
        &mut self,
        failure: FailureResult,
    ) -> Result<RunResult, LifecycleError> {
        // R1 crisis-handling floor (items.id=297): every exit this function
        // can take (Stop/failed, and AwaitUser/OfferTier2/
        // OfferCompact/AwaitFloorConsent/AwaitConsent -- cloud_frontier, consent
        // gates, and Gate3-hold all funnel through here) is a pause/failure
        // before OUTPUT, so without this the crisis-flagged run's resource
        // block would never surface -- see crisis.rs module doc.
        let crisis_resource_block = if self.crisis_floor_triggered {
            Some(crate::conductor::crisis::resource_block())
        } else {
            None
        };

        if failure.action == FailureAction::Stop && !failure.is_recoverable {
            self.write_focus_run_record_logged("failed").await;
            self.emit_status_with_content("failed", None, None, crisis_resource_block.as_deref());
        } else if matches!(
            failure.action,
            FailureAction::AwaitUser
                | FailureAction::OfferTier2
                | FailureAction::OfferCompact
                | FailureAction::AwaitFloorConsent
                | FailureAction::AwaitConsent
        ) {
            // Checkpoint the paused step before parking (items.id=245): unlike
            // execute()'s Tier 3 requires_user_handoff branch, which already
            // checkpoints itself before pausing, this generic consent-gate
            // pause path previously had no checkpoint at all. rehydrate_focus_run()'s
            // status=='awaiting_user' branch resumes AT the last-checkpointed
            // step, so without this write a resume would land on a stale
            // periodic checkpoint (or step 0, if none exists yet) instead of
            // the step that actually paused. failure.action_id is always Some()
            // on this path: every real call site threads Some(&ctx.step.action_id)
            // into failure_handler.handle() (see executor.rs/failure.rs).
            //
            // COND1-2 (a): Gate 3's consent park (executor Step 13) comes AFTER Step 12
            // recorded the step, so it is the last step on the track. That park is
            // marked: the resume goes on after the step and reviews its recorded output
            // again instead of running it a second time. Every other pause comes
            // before its step ran.
            let recorded_step_review = (failure.action == FailureAction::AwaitConsent)
                .then(|| failure.action_id.clone())
                .flatten()
                .filter(|a| {
                    self.task_track
                        .as_ref()
                        .and_then(|t| t.steps().last())
                        .is_some_and(|s| &s.action_id == a)
                });
            self.promotion_review_pending = recorded_step_review;
            let review = self.promotion_review_pending.is_some();
            let mut saved = false;
            if let (false, Some(action_id)) =
                (self._checkpointing_suspended, failure.action_id.clone())
            {
                let write = || {
                    self.write_checkpoint_for(&action_id, CheckpointPark::AwaitingUser, Utc::now())
                };
                // COND1-2 (b): only this write says the recorded step is not
                // to run again, so a review park retries it.
                let written = if review {
                    crate::write_failure::retry_transient(write).await
                } else {
                    write().await
                };
                match written {
                    Ok(_) => saved = true,
                    Err(e) => {
                        log::warn!("lifecycle: consent-gate pause checkpoint write failed: {e}")
                    }
                }
            }
            // COND1-2 (b): fail closed. A resume without this snapshot would run
            // (and could bill) the recorded step again with no one choosing it.
            if review && !saved {
                return Ok(self
                    .end_unsaved_review(failure, crisis_resource_block)
                    .await);
            }
            // items.id=901 stage 7: the park reason is written with the row, in the same
            // function (write_run_row). If the row or the park cannot be stored it is held
            // in the run-scoped memory-only home instead. Neither outcome touches `failure`.
            let park = crate::conductor::run_park::from_failure(&failure);
            let stored = self
                .write_focus_run_record_parked("awaiting_user", park.as_ref())
                .await;
            if let (false, Some(p)) = (stored, park.as_ref()) {
                self.hold_park_in_memory(p);
            }
            // items.id=904: the event carries the park's code, so the screen can say why.
            self.emit_parked(
                crisis_resource_block.as_deref(),
                park.as_ref().map(|p| p.code),
            );
        }

        let status = self.get_current_status().await;
        Ok(RunResult {
            focus_run_id: self.focus_run_id.clone().unwrap_or_default(),
            status,
            output_id: None,
            output_content: None,
            failure: Some(failure),
            crisis_resource_block,
        })
    }

    /// COND1-2 (b): a consent park on a recorded step whose snapshot could not
    /// be written ends the run as failed, with no resumable state.
    async fn end_unsaved_review(
        &mut self,
        failure: FailureResult,
        crisis_resource_block: Option<String>,
    ) -> RunResult {
        self.promotion_review_pending = None;
        self.purge_snapshots().await;
        self.write_focus_run_record_logged("failed").await;
        self.emit_status_with_content("failed", None, None, crisis_resource_block.as_deref());
        RunResult {
            focus_run_id: self.focus_run_id.clone().unwrap_or_default(),
            status: "failed".to_owned(),
            output_id: None,
            output_content: None,
            failure: Some(FailureResult {
                action: FailureAction::Stop,
                failure_mode: None,
                plain_language: REVIEW_NOT_SAVED_MESSAGE.to_owned(),
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: failure.action_id,
                focus_id: failure.focus_id,
                metadata: None,
            }),
            crisis_resource_block,
        }
    }

    /// Read current status from focus_runs table. Returns "unknown" on error.
    /// Python oracle: FocusRun._get_current_status()
    async fn get_current_status(&self) -> String {
        let focus_run_id = self.focus_run_id.as_deref().unwrap_or("");
        let key_hex = self.key_hex.as_deref().unwrap_or("");
        if key_hex.is_empty() {
            return "unknown".to_owned();
        }
        let Ok(mut conn) = open_outputs_db(&self.user_id, &self.persona_id, key_hex).await else {
            return "unknown".to_owned();
        };
        sqlx::query("SELECT status FROM focus_runs WHERE id = ?")
            .bind(focus_run_id)
            .fetch_optional(&mut conn)
            .await
            .ok()
            .flatten()
            .and_then(|r| r.try_get::<String, _>("status").ok())
            .unwrap_or_else(|| "unknown".to_owned())
    }

    /// Write a checkpoint snapshot to focus_run_snapshots.
    /// PersonalTrack is never serialized — only the manifest (field names + hashes).
    /// SHA-256 of (task_json + shared_json + manifest_json) forms the integrity hash.
    /// Python oracle: FocusRun._write_checkpoint()
    async fn write_checkpoint(&self, action_id: &str) -> Result<(), LifecycleError> {
        self.write_checkpoint_for(action_id, CheckpointPark::Running, Utc::now())
            .await
            .map(|_| ())
    }

    /// items.id=681: the checkpoint writer. `park` says whether the run is parking
    /// (and where), which decides the row's purge_after (conductor/run_retention.rs);
    /// `at` is the clock, injected by tests. A periodic checkpoint of a running
    /// run passes Running and stores no purge_after. Every site that parks a run
    /// calls this with its park kind (a scan test pins the four sites).
    async fn write_checkpoint_for(
        &self,
        action_id: &str,
        park: CheckpointPark,
        at: DateTime<Utc>,
    ) -> Result<String, LifecycleError> {
        let personal_track = self.personal_track.as_ref().unwrap();
        let task_track = self.task_track.as_ref().unwrap();
        let shared_state = self.shared_state.as_ref().unwrap();
        let focus_run_id = self.focus_run_id.as_deref().unwrap();
        let key_hex = self.key_hex.as_deref().unwrap();

        // Task track JSON — matches Python oracle dict structure
        let task_data = serde_json::json!({
            "steps": task_track.steps().iter().map(|s| serde_json::json!({
                "action_id": s.action_id,
                "output_var": s.output_var,
                "content": s.content,
                "sensitivity_severity": s.sensitivity_severity,
                "routing_tier_used": s.routing_tier_used,
                "personal_flagged": s.personal_flagged,
                "audit_unavailable": s.audit_unavailable,
                "truncated": s.truncated,
            })).collect::<Vec<_>>(),
            "sensitivity_ceiling": task_track.sensitivity_ceiling(),
        });

        // Shared state JSON — matches Python oracle dict structure
        let shared_data = serde_json::json!({
            "step_disclosure_buffers": shared_state.buffers(),
            "promotions": shared_state.promotions().iter().map(|p| serde_json::json!({
                "action_id": p.action_id,
                "content_key": p.content_key,
                "content": p.content,
            })).collect::<Vec<_>>(),
        });

        // Personal context manifest (field names + hashes only — never raw values)
        let manifest = PersonalContextManifest::from_personal_track(personal_track, now());
        let manifest_data = serde_json::json!({
            "field_names": manifest.field_names,
            "field_hashes": manifest.field_hashes,
            "source_versions": manifest.source_versions,
            "snapshot_taken_at": manifest.snapshot_taken_at,
        });

        let task_json = serde_json::to_string(&task_data)?;
        let shared_json = serde_json::to_string(&shared_data)?;
        let manifest_json = serde_json::to_string(&manifest_data)?;

        // SHA-256 integrity hash — matches Python oracle: hashlib.sha256(...)
        let combined = format!("{task_json}{shared_json}{manifest_json}");
        let mut hasher = Sha256::new();
        hasher.update(combined.as_bytes());
        let checkpoint_hash = format!("{:x}", hasher.finalize());

        let mut conn = open_outputs_db(&self.user_id, &self.persona_id, key_hex).await?;

        // items.id=888 stage 5: the pin of the chat's stores (conductor::resume_pin): the
        // version of each versioned seed the steps read and the ids published this pass.
        // Names, integers and opaque ids only, never a stored value. A store that cannot
        // be read is recorded as unreadable, and a resume of this snapshot is refused.
        let extra_metadata = {
            let names = self
                .focus_def
                .as_ref()
                .map(|d| crate::conductor::resume_pin::versioned_names(&d.steps))
                .unwrap_or_default();
            let versions = if names.is_empty() || self.context_key.is_none() {
                None
            } else {
                Some(
                    crate::conductor::resume_pin::read_versions(
                        &mut conn,
                        self.context_key.as_deref(),
                        &self.focus_id,
                        &names,
                    )
                    .await,
                )
            };
            // G1-1: ids are pinned and verified; status words are recorded apart.
            let (ids, statuses) = match self.focus_def.as_ref() {
                Some(d) => {
                    crate::conductor::resume_pin::split_published(&d.steps, &self.store_vars)
                }
                None => (self.store_vars.clone(), Default::default()),
            };
            // items.id=924: the fingerprint of the device values this pass seeded (a
            // hash only; none when it seeded no device).
            let pinned = crate::conductor::resume_pin::checkpoint_metadata(
                versions,
                &ids,
                self.store_tokens.device_seed.fingerprint(),
            );
            crate::conductor::resume_pin::with_pass_state(
                &pinned,
                &statuses,
                self.pass_start_absent.as_ref(),
            )
        };

        // A parking snapshot is the one with a purge_after (COND1-1 keys resume on it).
        let purge_after = purge_after_for(park, at);

        // COND1-2 (a): a park on a recorded step's Gate 3 review is marked, so a
        // resume goes on AFTER that step and reviews its recorded output again.
        let extra_metadata = match &self.promotion_review_pending {
            Some(action) if purge_after.is_some() => {
                with_promotion_review_marker(&extra_metadata, action)
            }
            _ => extra_metadata,
        };
        // Handoff 9 task 3: the recorded steps that did not finish go with every
        // snapshot, so a resumed run still never saves their text
        // (keep_paid_replies_after_sign_out).
        let extra_metadata = with_rejected_steps(&extra_metadata, &self.rejected_steps);

        // items.id=888 (F7): the id is returned so reenter_step can carry it as its
        // new resume basis.
        let snapshot_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO focus_run_snapshots
             (id, focus_run_id, action_id, phase, task_track_json,
              shared_state_json, personal_context_manifest,
              checkpoint_hash, purge_after, created_at, extra_metadata)
             VALUES (?, ?, ?, 4, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&snapshot_id)
        .bind(focus_run_id)
        .bind(action_id)
        .bind(&task_json)
        .bind(&shared_json)
        .bind(&manifest_json)
        .bind(&checkpoint_hash)
        .bind(&purge_after)
        .bind(at.to_rfc3339())
        .bind(&extra_metadata)
        .execute(&mut conn)
        .await?;

        Ok(snapshot_id)
    }

    /// items.id=574 piece (c), pulled in as a prerequisite by items.id=496's
    /// schedule_trigger gate (execute(), below): the ordinary forward
    /// execute() loop had no insert path into focus_run_steps at all before
    /// this -- only reenter_step() wrote to this table. Ensures a 'pending'
    /// live row exists for (focus_run_id, action_id) at attempt 1; no-op if a
    /// live row already exists (idx_focus_run_steps_live) -- e.g. a
    /// rehydrated/resumed run re-entering a step it already has a row for.
    /// Does not attempt items.id=574's other remaining pieces (input_vars
    /// wiring, piece (b)) -- out of scope here.
    async fn ensure_focus_run_step_row(
        &self,
        action_id: &str,
        sequence_index: usize,
    ) -> Result<(), LifecycleError> {
        let focus_run_id = self.focus_run_id.as_deref().unwrap();
        let key_hex = self.key_hex.as_deref().ok_or(LifecycleError::NoKey)?;
        let mut conn = open_outputs_db(&self.user_id, &self.persona_id, key_hex).await?;
        let timestamp = now();

        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM focus_run_steps
             WHERE focus_run_id = ? AND action_id = ? AND status != 'discarded'
             LIMIT 1",
        )
        .bind(focus_run_id)
        .bind(action_id)
        .fetch_optional(&mut conn)
        .await?;
        if exists.is_some() {
            return Ok(());
        }

        sqlx::query(
            "INSERT INTO focus_run_steps
             (id, focus_run_id, action_id, attempt, sequence_index, status, created_at, updated_at)
             VALUES (?, ?, ?, 1, ?, 'pending', ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(focus_run_id)
        .bind(action_id)
        .bind(sequence_index as i64)
        .bind(&timestamp)
        .bind(&timestamp)
        .execute(&mut conn)
        .await?;

        Ok(())
    }

    /// items.id=496: sets the live focus_run_steps row's scheduled_for for
    /// a step whose schedule_trigger has not yet fired --
    /// conductor::scheduled_sweep queries this column to know when to nudge
    /// resume_run. Assumes ensure_focus_run_step_row() already ran for this
    /// step this call (execute()'s loop always calls it first).
    async fn mark_focus_run_step_scheduled(
        &self,
        action_id: &str,
        scheduled_for: DateTime<Utc>,
    ) -> Result<(), LifecycleError> {
        let focus_run_id = self.focus_run_id.as_deref().unwrap();
        let key_hex = self.key_hex.as_deref().ok_or(LifecycleError::NoKey)?;
        let mut conn = open_outputs_db(&self.user_id, &self.persona_id, key_hex).await?;

        sqlx::query(
            "UPDATE focus_run_steps SET scheduled_for = ?, updated_at = ?
             WHERE focus_run_id = ? AND action_id = ? AND status != 'discarded'",
        )
        .bind(scheduled_for.to_rfc3339())
        .bind(now())
        .bind(focus_run_id)
        .bind(action_id)
        .execute(&mut conn)
        .await?;

        Ok(())
    }

    /// items.id=496 (Q2): resolves a schedule_trigger's anchor timestamp
    /// from this run's Topic (self.topic_id) -- same extra_metadata
    /// [anchor_field] lookup commands::active_board::topic_is_high_priority
    /// already makes for the Focus-level HighPriorityTrigger, reused here
    /// for the per-step schedule_trigger. Callers must check
    /// self.topic_id.is_some() themselves first (execute()'s gate treats a
    /// schedule_trigger step on a topic-less run as a hard LOAD-shaped
    /// error, not a silent forever-wait) -- this fn only handles the
    /// "topic exists but the anchor field isn't set on it yet" case,
    /// failing closed (None, not Err) since that's a legitimate transient
    /// state a later Topic update can resolve.
    async fn resolve_trigger_anchor(
        &self,
        trigger: &HighPriorityTrigger,
    ) -> Result<Option<DateTime<Utc>>, LifecycleError> {
        let Some(topic_id) = self.topic_id.as_deref() else {
            return Ok(None);
        };
        let Some(key_hex) = self.key_hex.as_deref() else {
            return Ok(None);
        };
        let topic = crate::persistence::topic_store::get_topic(
            &self.user_id,
            &self.persona_id,
            key_hex,
            topic_id,
        )
        .await
        .map_err(|e| LifecycleError::TopicStore(e.to_string()))?;
        let Some(topic) = topic else {
            return Ok(None);
        };
        let anchor_str = topic
            .extra_metadata
            .get(&trigger.anchor_field)
            .and_then(|v| v.as_str());
        let Some(anchor_str) = anchor_str else {
            return Ok(None);
        };
        Ok(DateTime::parse_from_rfc3339(anchor_str)
            .ok()
            .map(|dt| dt.with_timezone(&Utc)))
    }

    // =========================================================================
    // Phase 5 — OUTPUT
    // =========================================================================

    /// Save final output; purge snapshots; write run_history; set awaiting_feedback.
    /// Python oracle: FocusRun.output()
    pub async fn output(&mut self) -> Result<RunResult, LifecycleError> {
        use crate::persistence::output_store::{save_output_with_metadata, OutputCreationMetadata};

        let mut final_content = self
            .task_track
            .as_ref()
            .unwrap()
            .last_output()
            .unwrap_or("")
            .to_owned();

        // R1 crisis-handling floor (decisions.id=607, items.id=265): append
        // (never replace) the model's real response with the static local
        // resource block. This is the run's success-path content-finalization
        // point, reached identically regardless of Persona/Focus/tier -- see
        // crisis.rs module doc for the full reasoning. cloud_frontier pauses and step
        // failures don't reach here at all (they return early from execute());
        // items.id=297 covers those via the cloud_frontier boundary and
        // handle_step_failure() instead, each with its own identical check.
        let crisis_resource_block = if self.crisis_floor_triggered {
            Some(crate::conductor::crisis::resource_block())
        } else {
            None
        };
        if let Some(block) = &crisis_resource_block {
            final_content.push_str("\n\n");
            final_content.push_str(block);
        }

        let output_type = self.focus_def.as_ref().unwrap().output_type.clone();
        let focus_run_id = self.focus_run_id.clone().unwrap_or_default();
        let key_hex = self.key_hex.clone().unwrap_or_default();
        let sensitivity = self.output_sensitivity().to_owned();
        let output_id = Uuid::new_v4().to_string();

        // items.id=416 (decisions.id=767): Privacy Guardian classification
        // established once, at creation, rather than deferred to whenever a
        // later action (e.g. a Library copy) first triggers it -- outputs
        // are immutable after this point (output_store.rs's own header:
        // the only later mutation is delete-time content-zeroing), so a
        // scan computed here can never go stale. execution_tier is the HIGHEST tier
        // any completed step of the run used (items.id=922: highest_tier_used over the
        // TaskTrack's routing_tier_used, 1 when no step ran), not the run's ceiling:
        // the tier is only the disclosure row's execution_tier (scan_output blocks on
        // the Privacy Filter result and, without it, on severity), and a local pick
        // under an external ceiling is tier 1.
        let scan_result = scan_output(
            &self.privacy_gateway.as_ref().unwrap().logger,
            "output-creation",
            &focus_run_id,
            &final_content,
            self.task_track.as_ref().map(highest_tier_used).unwrap_or(1),
            sensitivity_severity(&sensitivity),
            ScanIntensity::Full,
        )
        .await
        .map_err(|e| LifecycleError::PrivacyScan(e.to_string()))?;

        // items.id=592: the output names the model and task type of the step whose
        // content it is (the last step on the track, as final_content above). A last
        // step that called no model (a block or a hand-off render) names none.
        let producer = self
            .task_track
            .as_ref()
            .and_then(|t| t.steps().last())
            .and_then(|s| s.producer.clone());
        let metadata = OutputCreationMetadata {
            producing_model_id: producer.as_ref().map(|p| p.model_id.clone()),
            producing_provider_id: producer.as_ref().and_then(|p| p.provider_id.clone()),
            producing_task_type: producer.as_ref().map(|p| p.task_type.clone()),
            timing: producer.as_ref().and_then(|p| p.timing),
            instruction_pieces: producer.map(|p| p.instruction_pieces).unwrap_or_default(),
        };
        save_output_with_metadata(
            &self.user_id,
            &self.persona_id,
            &key_hex,
            &focus_run_id,
            &output_type,
            &final_content,
            &sensitivity,
            Some(&output_id),
            Some(&scan_result),
            &metadata,
        )
        .await
        .map_err(|e| LifecycleError::OutputStore(e.to_string()))?;

        // items.id=903 unit B: the chat's document flag goes onto the saved document.
        // Best effort: the output stands, and the flag stays on the chat's session.
        if let (Some(flag), Some(context_key)) = (self.document_flag, self.context_key.as_deref()) {
            let stamped = async {
                let mut conn = crate::persistence::output_store::open_outputs_db_retrying(
                    &self.user_id,
                    &self.persona_id,
                    &key_hex,
                )
                .await
                .map_err(|e| e.to_string())?;
                crate::persistence::document_session_store::stamp_output_flag(
                    &mut conn,
                    &output_id,
                    context_key,
                    &self.focus_id,
                    flag,
                )
                .await
                .map_err(|e| e.to_string())
            }
            .await;
            if let Err(e) = stamped {
                log::warn!("lifecycle: the document flag was not stamped on the output: {e}");
            }
        }

        self.mark_the_draft().await;
        self.check_the_draft(&output_id).await;

        self._output_id = Some(output_id.clone());
        self.purge_snapshots().await;
        self.write_run_history(&output_id, &output_type).await;
        self.write_focus_run_record("awaiting_feedback").await?;
        self.emit_status("awaiting_feedback", None);

        Ok(RunResult {
            focus_run_id,
            status: "awaiting_feedback".to_owned(),
            output_id: Some(output_id),
            output_content: Some(final_content),
            failure: None,
            crisis_resource_block,
        })
    }

    /// Whether the reply of this pass is a Writing Assistant draft, cut off or
    /// not: the last step on the track is one of the voice rows, which close
    /// every drafting path, handed on unchanged or not.
    fn drafted(&self) -> Option<&crate::conductor::types::TaskStep> {
        if self.focus_id != "writing-assistant" || self.crisis_floor_triggered {
            return None;
        }
        let step = self.task_track.as_ref()?.steps().last()?;
        step.action_id.ends_with("_voice").then_some(step)
    }

    /// items.id=1105: the check-this line stands under every draft. Best effort:
    /// the draft stands either way.
    async fn mark_the_draft(&self) {
        let (Some(_), Some(key_hex), Some(run_id)) = (
            self.drafted(),
            self.key_hex.as_deref(),
            self.focus_run_id.as_deref(),
        ) else {
            return;
        };
        let marked = async {
            let mut conn = crate::persistence::message_store::open_messages_db(
                &self.user_id,
                &self.persona_id,
                key_hex,
            )
            .await?;
            crate::persistence::message_store::mark_reply_as_draft(&mut conn, run_id).await
        }
        .await;
        if let Err(e) = marked {
            log::warn!("lifecycle: the reply was not marked as a draft: {e}");
        }
    }

    /// The reply of this pass, when it is a Writing Assistant draft that was
    /// written whole: the last step on the track is one of the voice rows, which
    /// close every drafting path, handed on unchanged or not.
    fn written_draft(&self) -> Option<&str> {
        let step = self.drafted()?;
        (!step.truncated).then_some(step.content.as_str())
    }

    /// items.id=1105: what a draft of a writing profile's pass is also read for.
    /// None on every other pass, and for a story.
    fn unspoken_scope(&self) -> Option<crate::conductor::fact_check::Unspoken> {
        let profiled = self.focus_def.as_ref().is_some_and(|d| {
            d.steps
                .iter()
                .filter_map(|s| s.requirement.as_ref())
                .any(|r| r.local_model.is_some())
        });
        let document_type = self.launch.document_type.as_deref()?;
        profiled
            .then(|| crate::conductor::fact_check::Unspoken::for_document_type(document_type))
            .flatten()
    }

    /// items.id=908: compare the saved draft with what the user wrote and say in
    /// the chat what does not match (conductor::fact_check_chat). Best effort: the
    /// draft stands either way, and nothing of it is logged.
    async fn check_the_draft(&self, output_id: &str) {
        let (Some(draft), Some(context_key), Some(key_hex)) = (
            self.written_draft(),
            self.context_key.as_deref(),
            self.key_hex.as_deref(),
        ) else {
            return;
        };
        let checked = async {
            let mut conn = crate::persistence::output_store::open_outputs_db_retrying(
                &self.user_id,
                &self.persona_id,
                key_hex,
            )
            .await
            .map_err(|e| e.to_string())?;
            // In quick mode the notes are never shown, so they are not the user's.
            let notes = if self.launch.mode.as_deref() == Some("quick") {
                None
            } else {
                crate::persistence::pass_artifact_store::get_artifact(
                    &mut conn,
                    context_key,
                    &self.focus_id,
                    crate::persistence::pass_artifact_store::ArtifactKind::ContentBrief,
                )
                .await
                .map_err(|e| e.to_string())?
            };
            let library = crate::conductor::library_sources::read_for_pass(
                &mut conn,
                &self.pool,
                &self.user_id,
                &self.persona_id,
                key_hex,
                context_key,
                &self.focus_id,
            )
            .await?;
            crate::conductor::fact_check_chat::post(
                &crate::conductor::fact_check_chat::ChatRef {
                    user_id: &self.user_id,
                    persona_id: &self.persona_id,
                    key_hex,
                    context_key,
                },
                output_id,
                draft,
                notes.as_ref().map(|n| n.content.as_str()),
                &library.texts().collect::<Vec<_>>(),
                self.unspoken_scope(),
            )
            .await
            .map_err(|e| e.to_string())
        }
        .await;
        if let Err(e) = checked {
            log::warn!("lifecycle: the draft was not checked against the chat: {e}");
        }
    }

    /// Map sensitivity_ceiling integer to canonical string.
    /// Python oracle: FocusRun._output_sensitivity()
    fn output_sensitivity(&self) -> &'static str {
        let ceiling = self
            .task_track
            .as_ref()
            .map(|tt| tt.sensitivity_ceiling())
            .unwrap_or(1);
        // items.id=906: never below the level of any source chosen for this chat.
        let ceiling = ceiling
            .max(self.source_floor.into())
            .max(self.store_tokens.library.severity().into());
        match ceiling {
            1 => "general",
            2 => "personal",
            3 => "medical",
            4 => "financial",
            _ => "general",
        }
    }

    /// Delete all snapshots for this run. Non-fatal.
    /// Python oracle: FocusRun._purge_snapshots()
    async fn purge_snapshots(&self) {
        let Some(focus_run_id) = &self.focus_run_id else {
            return;
        };
        let key_hex = self.key_hex.as_deref().unwrap_or("");
        if key_hex.is_empty() {
            return;
        }
        let Ok(mut conn) = open_outputs_db(&self.user_id, &self.persona_id, key_hex).await else {
            return;
        };
        let _ = sqlx::query("DELETE FROM focus_run_snapshots WHERE focus_run_id = ?")
            .bind(focus_run_id)
            .execute(&mut conn)
            .await;
    }

    /// Write run_history discovery entry after output is saved. Non-fatal.
    /// Python oracle: FocusRun._write_run_history()
    async fn write_run_history(&self, output_id: &str, output_type: &str) {
        use crate::persistence::topic_store::create_run_history_entry;
        let key_hex = self.key_hex.as_deref().unwrap_or("");
        let focus_run_id = self.focus_run_id.as_deref().unwrap_or("");
        if let Err(e) = create_run_history_entry(
            &self.user_id,
            &self.persona_id,
            key_hex,
            focus_run_id,
            &self.focus_id,
            self.topic_id.as_deref(),
            Some(output_id),
            Some(output_type),
        )
        .await
        {
            log::warn!(
                "lifecycle: run_history write failed (non-fatal) — \
                 focus={} focus_run_id={} error={e}",
                self.focus_id,
                focus_run_id,
            );
        }
    }

    // =========================================================================
    // Phase 7 — CLEANUP
    // =========================================================================

    /// Drop tracks; purge snapshots (if terminal); update final run status.
    /// Python oracle: FocusRun.cleanup()
    pub async fn cleanup(&mut self, final_status: &str) {
        self.personal_track = None;
        self.task_track = None;
        self.shared_state = None;
        self.privacy_gateway = None;
        self._persona_context_rendered.clear();

        if matches!(final_status, "complete" | "cancelled" | "failed") {
            self.purge_snapshots().await;
        }
        self.write_focus_run_record_logged(final_status).await;
        self.emit_status(final_status, None);
    }

    /// items.id=888 (F5, F6): the one way an Err ends a run. Same as
    /// cleanup("failed"): the tracks are dropped, the run's snapshots are purged
    /// BEFORE the status is written, the row becomes `failed` (write_run_row clears
    /// user_input and external_input at a terminal status) and the status is
    /// emitted. Before this, execute_full's two error arms wrote `failed` without
    /// purging, so a periodic checkpoint (step outputs and disclosure buffers)
    /// outlived the run, and nothing sweeps a failed run. Every step is
    /// best-effort, as in cleanup(): a purge that fails leaves the error the
    /// caller already has.
    async fn fail_run(&mut self) {
        self.personal_track = None;
        self.task_track = None;
        self.shared_state = None;
        self.privacy_gateway = None;
        self._persona_context_rendered.clear();
        if self.focus_run_id.is_some() {
            self.purge_snapshots().await;
            self.write_focus_run_record_logged("failed").await;
        }
        self.emit_status("failed", None);
    }

    // =========================================================================
    // Convenience: execute_full
    // =========================================================================

    /// Run all seven phases sequentially. Returns RunResult on any outcome.
    ///
    /// F_SYSTEM errors (TaxonomyIntegrity, DatabaseMigration) are caught here
    /// and returned as structured FailureResult inside Ok(RunResult{status:"failed"}).
    /// All other errors propagate as Err(LifecycleError).
    ///
    /// Python oracle: FocusRun.execute_full()
    pub async fn execute_full(&mut self) -> Result<RunResult, LifecycleError> {
        match self.execute_full_inner().await {
            Ok(result) => Ok(result),
            Err(e) => {
                // F_SYSTEM: TaxonomyIntegrity or DatabaseMigration -> FailureResult
                let maybe_conductor = match &e {
                    LifecycleError::TaxonomyIntegrity(msg) => {
                        Some(ConductorError::TaxonomyIntegrity {
                            plain_language: msg.clone(),
                        })
                    }
                    LifecycleError::DatabaseMigration(msg) => {
                        Some(ConductorError::DatabaseMigration {
                            plain_language: msg.clone(),
                        })
                    }
                    _ => None,
                };

                if let Some(conductor_err) = maybe_conductor {
                    let failure = if let Some(fh) = &self.failure_handler {
                        fh.handle(&conductor_err, None, Some(&self.focus_id), 0)
                    } else {
                        FailureResult {
                            action: FailureAction::Stop,
                            failure_mode: Some("F_SYSTEM".to_owned()),
                            plain_language: conductor_err.plain_language().to_owned(),
                            is_recoverable: false,
                            severity: FailureSeverity::Stop,
                            action_id: None,
                            focus_id: Some(self.focus_id.clone()),
                            metadata: None,
                        }
                    };
                    self.fail_run().await;
                    return Ok(RunResult {
                        focus_run_id: self.focus_run_id.clone().unwrap_or_default(),
                        status: "failed".to_owned(),
                        output_id: None,
                        output_content: None,
                        failure: Some(failure),
                        // F_SYSTEM (TaxonomyIntegrity/DatabaseMigration) is a
                        // system/data-integrity failure, not a Phase 4 step
                        // outcome -- out of scope for items.id=297's crisis
                        // floor coverage, same as Phase 1/2 LOAD/AUTHORIZE.
                        crisis_resource_block: None,
                    });
                }

                // Other errors: fail the run and propagate.
                self.fail_run().await;
                Err(e)
            }
        }
    }

    /// Precondition: LOAD and AUTHORIZE have already run (`self.focus_run_id`
    /// is Some). Both real callers (submit_focus_run, messages::send_message)
    /// go through `load_and_authorize_run()` synchronously before obtaining a
    /// `FocusRun` to call `execute_full()` on, specifically so the resulting
    /// run_id is available immediately (see that function's own doc comment).
    /// This method used to re-run load()+authorize() unconditionally, which
    /// silently regenerated focus_run_id with a fresh UUID -- every caller's
    /// already-returned run_id then pointed at a focus_runs row nothing ever
    /// wrote output under. In send_message this meant get_output_for_run()
    /// always missed (wrong run_id), the assistant placeholder was never
    /// backfilled, and the chat UI's "Generating..." spinner never resolved
    /// even though the run completed and produced real output under the
    /// second, orphaned run_id (items.id=314, root-caused via live repro
    /// 2026-08-23 -- confirmed by log trace showing two distinct focus_run_id
    /// values for one send_message call, plus the resulting "finished but
    /// produced no output to backfill" warning).
    async fn execute_full_inner(&mut self) -> Result<RunResult, LifecycleError> {
        assert!(
            self.focus_run_id.is_some(),
            "execute_full() requires load()+authorize() to have already run"
        );
        self.initialize().await?;
        self.execute_and_finish().await
    }

    /// Phase 4 EXECUTE onward: run remaining steps from `self.current_step`,
    /// then Phase 5 OUTPUT, the extraction pass, and cleanup.
    ///
    /// Split out of execute_full_inner() (items.id=245) so resume_execution()
    /// (below) can share this tail without re-running initialize() --
    /// initialize() unconditionally resets task_track/shared_state to empty
    /// and current_step is never touched by it, so calling it again on a
    /// rehydrated run would silently discard the state rehydrate_focus_run()
    /// just restored. execute_full_inner() still calls initialize() first,
    /// same as before this split; only the post-initialize tail moved.
    async fn execute_and_finish(&mut self) -> Result<RunResult, LifecycleError> {
        if let Some(early_result) = self.execute().await? {
            let status = early_result.status.clone();
            self.cleanup(&status).await;
            return Ok(early_result);
        }

        // Capture step outputs while task_track is still live.
        // cleanup() later releases task_track, so extraction input
        // must be captured before output() completes.
        let step_outputs: Vec<(String, String)> = match (&self.task_track, &self.focus_def) {
            (Some(tt), Some(fd)) => extraction_step_outputs(tt, fd),
            _ => Vec::new(),
        };

        // Phase 5 OUTPUT -- runs unconditionally before the extract pass.
        // output() saves content, writes run_history, and sets status='awaiting_feedback'.
        // If candidates found below, cleanup("awaiting_extract_confirm") overwrites that.
        // If no candidates, cleanup("complete") overwrites to 'complete'.
        // Either way, output content is correctly saved before parking or completion.
        let output_result = self.output().await?;

        // items.id=888 (F8): the extraction pass is OFF until items.id=38 builds the
        // screen that confirms its candidates (EXTRACT_CONFIRM_SCREEN_BUILT). Nothing of
        // the pass runs: no personal.db read, no model call, no candidate, no park.
        if !crate::conductor::extract::EXTRACT_CONFIRM_SCREEN_BUILT {
            self.cleanup("complete").await;
            return Ok(output_result);
        }

        // items.id=914 (decisions.id=940 ruling 4, decisions.id=944 point 2): a focus_level
        // Focus skips the generic extraction pass; its close-ticket pass is its only
        // batch-confirm trigger. Posture only (never the consent row), a missing definition
        // counts as focus_level, and nothing of the pass has run: no personal.db read, no
        // model call, no candidate, no park. This holds when the constant above flips.
        if !crate::conductor::extract::extraction_pass_applies(
            crate::conductor::extract::EXTRACT_CONFIRM_SCREEN_BUILT,
            self.focus_def.as_ref().map(|d| d.collection_posture),
        ) {
            self.cleanup("complete").await;
            return Ok(output_result);
        }

        // Build excluded fields: focus field_requirements + existing personal.db field names.
        // Field names only -- values never leave the PersonalTrack boundary.
        // Deduplicated via HashSet to avoid redundant model prompt context.
        let excluded_fields: Vec<String> = {
            use crate::persistence::personal_store::list_personal_fields;
            use std::collections::HashSet;

            let key_hex = self.key_hex.as_deref().ok_or(LifecycleError::NoKey)?;

            let focus_fields: Vec<String> = self
                .focus_def
                .as_ref()
                .map(|fd| {
                    fd.steps
                        .iter()
                        .flat_map(|s| s.field_requirements.keys().cloned())
                        .collect()
                })
                .unwrap_or_default();

            let existing: Vec<String> =
                list_personal_fields(&self.user_id, &self.persona_id, key_hex, None, None)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|f| f.field_name)
                    .collect();

            focus_fields
                .into_iter()
                .chain(existing)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };

        let ollama = crate::providers::ollama_client::OllamaClient::new();
        let candidates = crate::conductor::extract::extract_candidates(
            &step_outputs,
            &excluded_fields,
            &ollama,
            crate::conductor::extract::SOURCE_CONDUCTOR_BATCH,
        )
        .await;

        if !candidates.is_empty() {
            // Invariant: focus_run_id must be set by AUTHORIZE before we reach here.
            let focus_run_id = self.focus_run_id.clone().ok_or_else(|| {
                LifecycleError::ValidationFailed(
                    "focus_run_id missing during extraction pass".to_owned(),
                )
            })?;
            let key_hex = self.key_hex.clone().ok_or(LifecycleError::NoKey)?;

            // Persist candidates to outputs.db.
            // INVARIANT: persist_candidates() returns ids in the same order as
            // the input candidates slice. zip() below relies on this ordering.
            // If persist_candidates() is ever refactored to batch or reorder,
            // update it to return Vec<(i64, ExtractCandidate)> instead.
            let persisted_ids = crate::conductor::extract::persist_candidates(
                &self.user_id,
                &self.persona_id,
                &key_hex,
                &focus_run_id,
                &candidates,
            )
            .await
            .map_err(LifecycleError::Database)?;

            // Build IPC payload and emit push event.
            use crate::conductor::privacy::types::ExtractedCandidate as IpcCandidate;
            let ipc_candidates: Vec<IpcCandidate> = candidates
                .iter()
                .zip(persisted_ids.iter())
                .map(|(c, &id)| IpcCandidate {
                    candidate_id: id,
                    field_name: c.field_name.clone(),
                    extracted_value: c.extracted_value.clone(),
                    sensitivity: c.sensitivity.clone(),
                    reason: c.reason.clone(),
                    confidence: c.confidence,
                    warn_flag: c.warn_flag,
                    source: Some(c.source.clone()),
                })
                .collect();

            if let Some(handle) = &self.app_handle {
                use tauri::Emitter;
                let payload = serde_json::json!({
                    "run_id": focus_run_id,
                    "focus_id": self.focus_id,
                    "candidates": serde_json::to_value(&ipc_candidates)
                        .unwrap_or(serde_json::json!([])),
                });
                if let Err(e) = handle.emit("extract_confirm_request", &payload) {
                    log::warn!("lifecycle: emit extract_confirm_request failed: {e}");
                }
            }

            // Park the run -- frontend must call submit_extract_confirm to resume.
            // cleanup("awaiting_extract_confirm") overwrites 'awaiting_feedback' to
            // 'awaiting_extract_confirm', releases tracks, and preserves snapshots
            // (not in the purge set). Output content and run_history already saved.
            // submit_extract_confirm will set status='complete' when decisions are written.
            self.cleanup("awaiting_extract_confirm").await;

            return Ok(RunResult {
                focus_run_id,
                status: "awaiting_extract_confirm".to_owned(),
                output_id: output_result.output_id,
                output_content: output_result.output_content,
                failure: None,
                // Forward, don't recompute -- output() (above) already ran
                // and already decided this; output_content already has the
                // block appended, this just carries the structured signal
                // through too.
                crisis_resource_block: output_result.crisis_resource_block,
            });
        }

        // No candidates -- output already saved. cleanup("complete") overwrites
        // 'awaiting_feedback' to 'complete' and purges snapshots.
        self.cleanup("complete").await;
        Ok(output_result)
    }

    /// Resume a rehydrated FocusRun: promote it to 'running' and continue
    /// execution from `self.current_step` onward (items.id=245).
    ///
    /// rehydrate_focus_run() (below) deliberately never writes to focus_runs
    /// (see its own doc comment: "its status is the caller's to change, not
    /// this function's") -- this is that write. Mirrors initialize()'s own
    /// write_focus_run_record("running") + emit_status("running", None)
    /// tail, since a rehydrated run skips initialize() entirely (see
    /// execute_and_finish()'s doc comment for why: initialize() would wipe
    /// the just-restored task_track/shared_state).
    ///
    /// Callers must have already produced `self` via rehydrate_focus_run()
    /// -- this method assumes personal_track/task_track/shared_state/
    /// focus_def/focus_run_id/failure_handler/privacy_gateway are all
    /// populated (the same preconditions execute() itself asserts).
    ///
    /// items.id=888 (F7): first the guarded claim (claim_resume), OUTSIDE any error
    /// arm: a loser gets LifecycleError::ResumeRaced and has written nothing (no
    /// status, no snapshot purge, no event). Only a winner continues
    /// (resume_claimed_run), and from then on an Err fails the run (F6).
    pub async fn resume_execution(&mut self) -> Result<RunResult, LifecycleError> {
        self.claim_resume().await?;
        self.resume_claimed_run().await
    }

    /// items.id=888 (F7): claim this rehydrated run for a resume with ONE guarded
    /// UPDATE (output_store::claim_run): status becomes `running` only if it is still
    /// the status rehydrate read, that status is one of RESUMABLE_STATUSES, and the
    /// run's latest snapshot is still the one rehydrate used. Two resumes of one run
    /// (a double click, the step review and Try again together, the sweep and a user)
    /// therefore run it once. A run that was not rehydrated has no basis and is
    /// refused. On a refusal NOTHING is written. `resume_run` calls this before it
    /// spawns, so the second caller gets its error at once.
    pub async fn claim_resume(&mut self) -> Result<(), LifecycleError> {
        let Some(basis) = self.resume_basis.clone() else {
            return Err(LifecycleError::ResumeRaced);
        };
        let run_id = self
            .focus_run_id
            .clone()
            .ok_or_else(|| LifecycleError::RunNotFound(String::new()))?;
        let key_hex = self.key_hex.as_deref().ok_or(LifecycleError::NoKey)?;
        let mut conn = open_outputs_db(&self.user_id, &self.persona_id, key_hex).await?;
        let claimed = crate::persistence::output_store::claim_run(
            &mut conn,
            &run_id,
            "running",
            &basis.status,
            crate::conductor::run_retention::RESUMABLE_STATUSES,
            basis.snapshot_id.as_deref(),
        )
        .await
        .map_err(|e| LifecycleError::OutputStore(e.to_string()))?;
        if !claimed {
            return Err(LifecycleError::ResumeRaced);
        }
        self.resume_claimed = true;
        Ok(())
    }

    /// items.id=888 (F6, F7): continue a run this FocusRun has CLAIMED (claim_resume).
    /// Refuses, writing nothing, if it has not. The status write that follows the
    /// claim applies write_run_row's input and park rules as before; from here on an
    /// Err fails the run through fail_run, so the row never stays `running`.
    pub async fn resume_claimed_run(&mut self) -> Result<RunResult, LifecycleError> {
        if !std::mem::take(&mut self.resume_claimed) {
            return Err(LifecycleError::ResumeRaced);
        }
        if let Err(e) = self.write_focus_run_record("running").await {
            self.fail_run().await;
            return Err(e);
        }
        self.emit_status("running", None);
        match self.execute_and_finish().await {
            Ok(result) => Ok(result),
            Err(e) => {
                self.fail_run().await;
                Err(e)
            }
        }
    }

    /// items.id=888 stage 5: check a snapshot's pin (conductor::resume_pin) against the
    /// chat's stores as they are now, and give the run back its published ids. Writes
    /// nothing. Refuses (ResumeStoreChanged) when: the metadata does not parse; the store
    /// was unreadable at checkpoint time; a pinned seed's version differs now (or there is
    /// no chat to read it from, or the name is not a versioned name); a published id does
    /// not verify. G2-3: a store that cannot be opened or read now is not a change: that is
    /// ResumeStoreUnreadable, which leaves the run parked. The ids are restored only after
    /// every check passed.
    pub(crate) async fn check_resume_pin(
        &mut self,
        extra: Option<&str>,
    ) -> Result<(), LifecycleError> {
        use crate::conductor::resume_pin;
        let changed = || LifecycleError::ResumeStoreChanged;
        let unreadable = || LifecycleError::ResumeStoreUnreadable;
        let pinned = resume_pin::parse(extra).map_err(|_| changed())?;
        if pinned.unreadable {
            return Err(changed());
        }
        // G1-1: status words are not verified against a store, only checked to be a
        // word the publishing row can publish; the absent names must be names the
        // steps read. Either refuses the resume otherwise.
        if !pinned.statuses.is_empty() || pinned.pass_start_absent.is_some() {
            let steps = &self
                .focus_def
                .as_ref()
                .expect("check_resume_pin() requires load()")
                .steps;
            if !pinned
                .statuses
                .iter()
                .all(|(var, word)| resume_pin::status_word_ok(steps, var, word))
            {
                return Err(changed());
            }
            let names = resume_pin::versioned_names(steps);
            if !pinned
                .pass_start_absent
                .iter()
                .flatten()
                .all(|n| names.contains(&n.as_str()))
            {
                return Err(changed());
            }
        }
        let needs_versions = pinned.versions.as_ref().is_some_and(|v| !v.is_empty());
        if !needs_versions && pinned.published.is_empty() && pinned.device_seed.is_none() {
            self.restore_pass_state(pinned.statuses, pinned.pass_start_absent);
            return Ok(());
        }
        let key_hex = self.key_hex.as_deref().ok_or(LifecycleError::NoKey)?;
        let mut conn = open_outputs_db(&self.user_id, &self.persona_id, key_hex).await?;
        // items.id=924: the device values the pass seeded must be what a pass seeds now.
        if let Some(pinned_seed) = pinned.device_seed.as_deref() {
            let steps = &self
                .focus_def
                .as_ref()
                .expect("check_resume_pin() requires load()")
                .steps;
            let mut personal = crate::persistence::personal_store::open_personal_db(
                &self.user_id,
                &self.persona_id,
                key_hex,
            )
            .await
            .map_err(|_| unreadable())?;
            let now = resume_pin::current_device_seed(
                &mut conn,
                &mut personal,
                self.context_key.as_deref(),
                &self.focus_id,
                steps,
            )
            .await
            .map_err(|_| unreadable())?;
            if now.as_deref() != Some(pinned_seed) {
                return Err(changed());
            }
        }
        if let Some(pinned_versions) = pinned.versions.as_ref().filter(|v| !v.is_empty()) {
            let chat = self.context_key.as_deref().ok_or_else(changed)?;
            let names: Vec<&str> = pinned_versions.keys().map(String::as_str).collect();
            if !names.iter().all(|n| resume_pin::is_versioned_name(n)) {
                return Err(changed());
            }
            let now = resume_pin::read_versions(&mut conn, Some(chat), &self.focus_id, &names)
                .await
                .map_err(|_| unreadable())?;
            if &now != pinned_versions {
                return Err(changed());
            }
        }
        if !pinned.published.is_empty() {
            let steps = &self
                .focus_def
                .as_ref()
                .expect("check_resume_pin() requires load()")
                .steps;
            let mut personal = if resume_pin::needs_personal(steps, &pinned.published) {
                Some(
                    crate::persistence::personal_store::open_personal_db(
                        &self.user_id,
                        &self.persona_id,
                        key_hex,
                    )
                    .await
                    .map_err(|_| unreadable())?,
                )
            } else {
                None
            };
            if !resume_pin::verify_published(
                &mut conn,
                personal.as_mut(),
                &self.focus_id,
                steps,
                &pinned.published,
            )
            .await
            .map_err(|_| unreadable())?
            {
                return Err(changed());
            }
            self.store_vars = pinned.published.into_iter().collect();
        }
        self.restore_pass_state(pinned.statuses, pinned.pass_start_absent);
        Ok(())
    }

    /// G1-1: give a resumed run its status words and its pass-start absence back, once
    /// every check of check_resume_pin passed.
    fn restore_pass_state(
        &mut self,
        statuses: std::collections::BTreeMap<String, String>,
        pass_start_absent: Option<std::collections::BTreeSet<String>>,
    ) {
        self.store_vars.extend(statuses);
        if pass_start_absent.is_some() {
            self.pass_start_absent = pass_start_absent;
        }
    }

    /// Test only: take the resume basis from the run's row and latest snapshot, as
    /// rehydrate_focus_run does, for a FocusRun a test built by hand.
    #[cfg(test)]
    pub(crate) async fn adopt_resume_basis_for_test(&mut self) {
        let mut conn = open_outputs_db(
            &self.user_id,
            &self.persona_id,
            self.key_hex.as_deref().unwrap(),
        )
        .await
        .unwrap();
        let run_id = self.focus_run_id.clone().unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM focus_runs WHERE id = ?")
            .bind(&run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let snapshot_id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM focus_run_snapshots WHERE focus_run_id = ?
             ORDER BY created_at DESC, rowid DESC LIMIT 1",
        )
        .bind(&run_id)
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        self.resume_basis = Some(ResumeBasis {
            status,
            snapshot_id,
        });
    }

    /// Named re-entry with delta scope (items.id=574 follow-up, cb-07):
    /// jump back to `target_action_id` with new information, discard the now-
    /// stale downstream steps, and leave the run positioned to resume
    /// forward from there on the next call to execute()/resume_execution().
    ///
    /// Deliberately does NOT call execute() itself -- exactly like
    /// rehydrate_focus_run(), this only rewinds and persists state. A
    /// separate, already-built "fresh execution call" (resume_run's
    /// rehydrate_focus_run() + resume_execution() path) is what actually
    /// continues forward -- the existing execute() loop already starts
    /// from self.current_step unconditionally (crash-resume requires
    /// exactly that), so nothing about it needs to change for reentry.
    ///
    /// Callers must have already produced `self` via rehydrate_focus_run(),
    /// same precondition resume_execution() has.
    ///
    /// focus_step_order is the caller's resolved step list (this run's own
    /// focus_def.steps, in order) -- see reentry::plan_reentry()'s own doc
    /// comment for why this can't be derived from task_track alone.
    pub async fn reenter_step(
        &mut self,
        focus_step_order: &[String],
        target_action_id: &str,
    ) -> Result<ReentryPlan, LifecycleError> {
        let plan = reentry::plan_reentry(
            self.task_track.as_ref().unwrap(),
            focus_step_order,
            target_action_id,
        )?;

        // items.id=888 (F7): the guarded claim, before anything is changed in memory
        // or written. The run moves to awaiting_user (the status this function ends
        // in anyway) only if it is still the status rehydrate read, one of
        // REENTERABLE_STATUSES (never a live run), with the same latest snapshot. A
        // refusal writes nothing: no step row, no checkpoint, no status.
        //
        // items.id=1056: the claim, the discards, the MAX(attempt)+1 read, the insert
        // and the trim of old discarded attempts are ONE BEGIN IMMEDIATE transaction on
        // one connection. The write lock is taken before anything is read, so no other
        // writer (a resume of the same run included) can come between the claim and the
        // rows; a refused claim or a failure in any step rolls all of it back, and the
        // in-memory track is changed only after the commit. The record write and the
        // checkpoint below open their own connections, so they run after the commit.
        let basis = self
            .resume_basis
            .clone()
            .ok_or(LifecycleError::ResumeRaced)?;
        let focus_run_id = self.focus_run_id.clone().unwrap();
        let key_hex = self.key_hex.as_deref().ok_or(LifecycleError::NoKey)?;
        let mut conn = open_outputs_db(&self.user_id, &self.persona_id, key_hex).await?;
        let timestamp = now();
        crate::persistence::session_store::begin_write(&mut conn).await?;
        let written: Result<(), LifecycleError> = async {
            let claimed = crate::persistence::output_store::claim_run(
                &mut conn,
                &focus_run_id,
                "awaiting_user",
                &basis.status,
                crate::conductor::run_retention::REENTERABLE_STATUSES,
                basis.snapshot_id.as_deref(),
            )
            .await
            .map_err(|e| LifecycleError::OutputStore(e.to_string()))?;
            if !claimed {
                return Err(LifecycleError::ResumeRaced);
            }

            for action_id in &plan.discarded_action_ids {
                // No-op (0 rows) is expected and fine when this step never got a
                // focus_run_steps row: forward execution writes one per step
                // through ensure_focus_run_step_row (items.id=496), but that
                // write is non-fatal, so a step can lack a row.
                sqlx::query(
                    "UPDATE focus_run_steps SET status = 'discarded', updated_at = ?
                     WHERE focus_run_id = ? AND action_id = ? AND status != 'discarded'",
                )
                .bind(&timestamp)
                .bind(&focus_run_id)
                .bind(action_id)
                .execute(&mut conn)
                .await?;
            }

            // HARD INVARIANT (Jason, items.id=574): focus_run_steps has no
            // superseded_by pointer column -- the schema relies entirely on
            // `attempt` being a monotonic integer per (focus_run_id, action_id),
            // so the successor to any row is always MAX(attempt)+1 for that same
            // key. Nothing in the schema enforces this -- it MUST be computed
            // here, never a caller-supplied or independently-derived value, or
            // the "no pointer column needed" simplification silently breaks.
            // The trim below never removes a step's highest attempt (it keeps the
            // newest discarded ones and never touches a live row), so MAX stays.
            let next_attempt: i64 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(attempt), 0) + 1 FROM focus_run_steps
                 WHERE focus_run_id = ? AND action_id = ?",
            )
            .bind(&focus_run_id)
            .bind(target_action_id)
            .fetch_one(&mut conn)
            .await?;

            sqlx::query(
                "INSERT INTO focus_run_steps
                 (id, focus_run_id, action_id, attempt, sequence_index, status, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, 'pending', ?, ?)",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&focus_run_id)
            .bind(target_action_id)
            .bind(next_attempt)
            .bind(plan.resume_from_index as i64)
            .bind(&timestamp)
            .bind(&timestamp)
            .execute(&mut conn)
            .await?;

            // items.id=1056: keep the newest DISCARDED_STEP_ATTEMPTS_KEPT discarded
            // attempts of each step discarded here and delete the older ones
            // (outputs_009.sql RETENTION).
            let mut trimmed = std::collections::HashSet::new();
            for action_id in &plan.discarded_action_ids {
                if trimmed.insert(action_id.as_str()) {
                    crate::persistence::output_store::trim_discarded_step_attempts(
                        &mut conn,
                        &focus_run_id,
                        action_id,
                    )
                    .await?;
                }
            }
            Ok(())
        }
        .await;
        crate::persistence::session_store::finish_write(&mut conn, written).await?;
        drop(conn);

        self.task_track = Some(reentry::rebuild_preserved_track(
            self.task_track.as_ref().unwrap(),
            &plan,
        ));
        // The preserved steps are the track's prefix. A discarded step's
        // position goes to the step that runs there next, so its mark goes too.
        let preserved = self.recorded_steps();
        self.rejected_steps.retain(|&i| i < preserved);

        self.current_step = plan.resume_from_index;

        // Required, not cosmetic: rehydrate_focus_run()'s own resume-index
        // derivation only resumes AT the checkpointed step when status ==
        // "awaiting_user" -- every other status resumes AFTER it (i + 1).
        // We are about to checkpoint at target_action_id and need a future
        // rehydrate (e.g. after a crash before the next execute() call) to
        // land exactly there, not one step later.
        self.write_focus_run_record("awaiting_user").await?;
        let snapshot_id = self
            .write_checkpoint_for(target_action_id, CheckpointPark::AwaitingUser, Utc::now())
            .await?;
        // items.id=888 (F7): this FocusRun wrote the row's state itself, so it now rests
        // on that state: awaiting_user and the checkpoint just written.
        self.resume_basis = Some(ResumeBasis {
            status: "awaiting_user".to_owned(),
            snapshot_id: Some(snapshot_id),
        });

        Ok(plan)
    }
}

// ---------------------------------------------------------------------------
// demote_interrupted_runs
// ---------------------------------------------------------------------------

/// Update stale in-progress focus_runs to 'paused' status.
/// Called at startup to recover from sessions interrupted by crash or restart.
/// Returns `Some(rows updated)`, or `None` when the demote was deferred
/// because the user has a chat reply or Focus run alive (items.id=794).
///
/// items.id=794 (decisions.id=902): since items.id=781 a reply or Focus run
/// can outlive its session and finish saving under its own writer lease, so a
/// `running` row older than the threshold may belong to a run that is alive in
/// this process. A fresh process after a crash has no leases, so a run left
/// behind by a crash is still demoted. The lease is keyed by user and kind, not
/// by run or persona, so any live visible lease for the user defers the whole
/// persona; the next login with no visible work demotes it (idempotent). There
/// is no recheck in between. The check sits right before the UPDATE, after the
/// database is open, to keep the window short in which a run resumed in the
/// meantime could still be demoted (residual, accepted: the run overwrites the
/// status when it ends).
///
/// items.id=1080: a run that started before this process did is taken whatever
/// its age, so a quit and an immediate relaunch does not leave a reply "being
/// written"; a run this process started keeps the threshold. Both times are
/// wall clock. A clock set back between an earlier process and this one can make
/// its run look like ours, which then waits for the threshold as before; a
/// clock set back after this process started can make our run look earlier,
/// which the lease check still protects while it is alive. A second app
/// instance on the same data (only where the single-instance guard does not
/// hold) sees none of the first one's leases: its sign-in marks the runs the
/// first has live as `paused` until that process writes their status again.
/// Python oracle: demote_interrupted_runs() standalone function.
pub async fn demote_interrupted_runs(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<Option<u64>, LifecycleError> {
    let process_started_at = crate::providers::utils::process_started_at();
    demote_interrupted_runs_since(user_id, persona_id, key_hex, process_started_at).await
}

async fn demote_interrupted_runs_since(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    process_started_at: Option<&str>,
) -> Result<Option<u64>, LifecycleError> {
    let threshold_minutes: i64 = std::env::var("QR_INTERRUPT_THRESHOLD_MINUTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);

    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;

    // items.id=587 fix (2026-10-03): started_at is written by
    // providers::utils::now() as an RFC3339 string with a 'T' date/time
    // separator and a '+00:00' offset suffix (chrono's to_rfc3339()).
    // datetime('now', ...) instead produces SQLite's own space-separated,
    // offset-less format. Comparing those two TEXT values with `<` is a
    // plain byte-wise comparison -- 'T' (0x54) sorts after a space
    // (0x20), so started_at always read as lexicographically "later" than
    // the datetime() cutoff, regardless of the real elapsed time. This
    // made the WHERE clause match zero rows, always, at any threshold --
    // confirmed live (2026-10-03): a run left at status='running' by a
    // killed process was still read back as 'running' after 6+ real
    // minutes and two logins, one of them with
    // QR_INTERRUPT_THRESHOLD_MINUTES=0. unixepoch() normalizes both sides
    // to integer seconds regardless of which ISO8601-family format they
    // started in, sidestepping the format mismatch entirely.
    //
    // items.id=794: only chat replies and Focus runs count (`visible()`); the
    // login's own Command lease and the recovery's own Sweep lease do not.
    let live_visible = crate::auth::writer_gate::counts(user_id).visible();
    if live_visible > 0 {
        log::info!(
            "demote_interrupted_runs: deferring for user={user_id} persona={persona_id}: \
             {live_visible} reply/Focus run lease(s) live"
        );
        return Ok(None);
    }
    let result = sqlx::query(
        "UPDATE focus_runs SET status = 'paused'
         WHERE status IN ('running', 'initializing')
         AND (unixepoch(started_at) < unixepoch('now', ? || ' minutes')
              OR julianday(started_at) < julianday(?))",
    )
    .bind(format!("-{threshold_minutes}"))
    .bind(process_started_at)
    .execute(&mut conn)
    .await?;

    Ok(Some(result.rows_affected()))
}

/// The chats of the runs the app was stopped in. demote_interrupted_runs is the
/// only writer of `paused` (items.id=1079).
pub(crate) async fn cut_off_chat_keys(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
) -> Result<Vec<String>, LifecycleError> {
    let mut conn = open_outputs_db(user_id, persona_id, key_hex).await?;
    let keys = sqlx::query_scalar(
        "SELECT DISTINCT context_key FROM focus_runs
         WHERE status = 'paused' AND context_key IS NOT NULL",
    )
    .fetch_all(&mut conn)
    .await?;
    Ok(keys)
}

// ---------------------------------------------------------------------------
// rehydrate_focus_run
// ---------------------------------------------------------------------------

/// Reconstruct a live, execute()-ready FocusRun from persisted state: the
/// focus_runs row (focus_id, status, is_fast_lane, topic_id,
/// user_input) plus the latest focus_run_snapshots row for this run
/// (task_track_json/shared_state_json), plus a FRESH PersonalTrack fetch.
///
/// PersonalTrack is never deserialized from a snapshot — re-fetched fresh
/// here exactly as initialize() does for a brand-new run. That invariant
/// (see this file's module doc comment and write_checkpoint()'s own doc
/// comment) is unchanged by this function.
///
/// Shared foundation for items.id=245 (resume_run's not_implemented arms)
/// and this item's own follow-up dispatch (reenter_step(), built since).
/// This function only rebuilds the FocusRun object in memory — it never
/// writes to focus_runs (the row already exists; its status is the
/// caller's to change, not this function's) and never calls execute().
///
/// current_step derivation: the checkpointed action_id is looked up in
/// focus_def.steps to find its index. The two call sites that write a
/// checkpoint (write_checkpoint(), this file) leave that step in different
/// states:
///   - the Tier 3 handoff-pause checkpoint (execute()'s requires_user_handoff
///     branch) and the schedule_trigger gate's checkpoint (items.id=496,
///     same branch shape) are both written for the step BEFORE it runs,
///     then the run is parked at status='awaiting_user' or
///     'awaiting_schedule' respectively — resume must re-enter at that same
///     index in either case.
///   - the periodic mid-run checkpoint (execute()'s checkpoint_every branch)
///     is written AFTER a step completes — resume must continue at the next
///     index. A crash between checkpoints leaves status='running'/
///     'initializing', which demote_interrupted_runs() (above) sweeps to
///     'paused' at next startup before anything ever calls this function.
///
/// So: status=='awaiting_user'/'awaiting_schedule' resumes AT the
/// checkpointed step; any other status resumes AFTER it. No snapshot row at
/// all means the run was interrupted before its first checkpoint — current_step stays 0, exactly
/// like a fresh run. A action_id that no longer matches any step in the
/// current focus_def (the .focus file changed underneath the run) also
/// falls back to 0 rather than erroring — the same "re-read fresh" posture
/// this item's design already takes for composition changes.
///
/// key_hex/pool/scheduler/app_handle/confirmed_cross_persona_fact_ids are
/// caller-supplied, not persisted — same reasoning FocusRun's own field
/// doc comments already give for why each of those lives only in memory.
#[allow(clippy::too_many_arguments)] // Explicit architecture boundary; see D6-342/D6-346 (matches FocusRun::new()).
pub async fn rehydrate_focus_run<L: DisclosureLoggerForRun>(
    user_id: String,
    persona_id: String,
    focus_run_id: String,
    pool: sqlx::SqlitePool,
    scheduler: Arc<ConductorScheduler>,
    key_hex: Option<String>,
    confirmed_cross_persona_fact_ids: std::collections::HashSet<String>,
    app_handle: Option<tauri::AppHandle<tauri::Wry>>,
) -> Result<FocusRun<L>, LifecycleError> {
    let key = match key_hex.as_deref() {
        Some(k) if !k.is_empty() => k,
        _ => return Err(LifecycleError::NoKey),
    };

    let mut conn = open_outputs_db(&user_id, &persona_id, key).await?;

    let run_row = sqlx::query(
        "SELECT focus_id, status, is_fast_lane, topic_id, user_input,
                external_input, context_key
         FROM focus_runs WHERE id = ?",
    )
    .bind(&focus_run_id)
    .fetch_optional(&mut conn)
    .await?
    .ok_or_else(|| LifecycleError::RunNotFound(focus_run_id.clone()))?;

    let focus_id: String = run_row.try_get("focus_id")?;
    let status: String = run_row.try_get("status")?;
    let is_fast_lane: bool = run_row.try_get::<i64, _>("is_fast_lane")? != 0;
    let topic_id: Option<String> = run_row.try_get("topic_id")?;
    let user_input: String = run_row
        .try_get::<Option<String>, _>("user_input")?
        .unwrap_or_default();
    // items.id=883: the user-turns-only copy the run stored. NEVER derived from
    // `user_input` (the full window holds model turns): a NULL (a row from before
    // outputs_018, or one written without a copy) is empty, so an external step renders
    // {user_input} empty on a resumed run while a local step still sees the window.
    let external_input: String = run_row
        .try_get::<Option<String>, _>("external_input")?
        .unwrap_or_default();
    // items.id=888 stage 4: the chat the run belongs to (outputs_019). NULL for a run with
    // no chat and for a row from before outputs_019: such a run resumes as before.
    let context_key: Option<String> = run_row
        .try_get::<Option<String>, _>("context_key")?
        .filter(|k| !k.is_empty());

    // items.id=888 stage 4: a run of a one-time (latched) chat is not resumed, and neither
    // is one whose latch cannot be read (suppression is the failure direction). Checked
    // before anything else is built; nothing is written here, the caller cancels.
    if let Some(chat) = context_key.as_deref() {
        match crate::persistence::session_store::write_mode(&mut conn, chat).await {
            Ok(crate::persistence::session_store::WriteMode::Open) => {}
            Ok(_) | Err(_) => return Err(LifecycleError::ResumeOneTimeChat),
        }
    }

    // items.id=888 (F7): the same order as the claim's subquery (output_store::claim_run),
    // so the id read here is the id the claim compares.
    let snapshot_row = sqlx::query(
        "SELECT id, action_id, task_track_json, shared_state_json, personal_context_manifest,
                extra_metadata, purge_after
         FROM focus_run_snapshots
         WHERE focus_run_id = ?
         ORDER BY created_at DESC, rowid DESC
         LIMIT 1",
    )
    .bind(&focus_run_id)
    .fetch_optional(&mut conn)
    .await?;

    drop(conn);

    let mut run = FocusRun::<L>::new(
        user_id,
        persona_id,
        focus_id,
        pool,
        scheduler,
        user_input,
        is_fast_lane,
        Some(key.to_owned()),
        topic_id,
        confirmed_cross_persona_fact_ids,
        app_handle,
    );
    run.focus_run_id = Some(focus_run_id);
    // items.id=883: new() defaulted this to the full window. Replace it with the stored
    // user-turns-only copy (empty when there is none), never the window.
    run.external_input = external_input;
    // items.id=888 stage 4: before load(), which reads the chat's launch answers.
    run.context_key = context_key;

    // items.id=716: a resumed API Chat run goes back to the destination its
    // conversation was bound to, never to whatever the user's preference
    // happens to resolve to now. With no readable binding it does not run.
    if run.focus_id == crate::api_chat::API_CHAT_FOCUS_ID {
        let run_id = run.focus_run_id.clone().unwrap_or_default();
        let bound =
            crate::api_chat::destination_for_run(&run.user_id, &run.persona_id, key, &run_id)
                .await
                .map_err(|code| LifecycleError::ValidationFailed(code.as_str().to_owned()))?;
        run.chat_binding = Some(bound);
    }

    // items.id=897: a resumed run with no chat cannot read the chat's launch answers.
    run.rehydrated = true;
    run.load().await?;
    run.resolve_tier_config().await?;
    run.failure_handler = Some(run.build_failure_handler().await);

    // items.id=888 stage 4: the run's plan approval, read and verified exactly as at the
    // run start (plan_gate: build the plan, read the chat's approval from the memory home
    // then the persisted row, verify it against the plan). The memory home is the app's
    // when there is an app handle, else an empty one (the persisted row only). A plan
    // that needs an approval the run does not hold leaves `plan` empty, so a hosted pick
    // stops with plan.exceeded no_approval, as before; a plan that cannot be built is
    // logged and leaves it empty too. Nothing here can widen a gate.
    if run.context_key.is_some() {
        use tauri::Manager;
        run.plan_memory = Some(
            run.app_handle
                .as_ref()
                .and_then(|h| {
                    h.try_state::<crate::conductor::plan_memory::PlanMemory>()
                        .map(|s| s.inner().clone())
                })
                .unwrap_or_default(),
        );
        if let Err(e) = run.plan_gate().await {
            log::info!("rehydrate_focus_run: no plan approval for the resumed run: {e}");
        }
    }

    let mut personal_track = run.build_personal_track().await?;
    personal_track.seal();
    run.personal_track = Some(personal_track);
    run.privacy_gateway = Some(PrivacyGateway::new(L::for_run(
        &run.user_id,
        &run.persona_id,
        key,
    )));
    run._persona_context_rendered = run.assemble_persona_context().await;

    let snapshot_id: Option<String> = match &snapshot_row {
        Some(row) => Some(row.try_get("id")?),
        None => None,
    };
    let (task_track, shared_state, current_step) = match snapshot_row {
        Some(row) => {
            let action_id: String = row.try_get("action_id")?;
            let task_json: String = row.try_get("task_track_json")?;
            let shared_json: String = row.try_get("shared_state_json")?;

            let task_track = deserialize_task_track(&task_json)?;
            let shared_state = deserialize_shared_state_track(&shared_json)?;

            // COND1-1: the snapshot's own kind, not the run's status, says whether it
            // was written AT a step before it ran (a parking checkpoint, which always
            // stores a purge_after) or AFTER a completed step (a periodic one, which
            // never does). A parked run that was resumed and then interrupted is demoted
            // to 'paused' with its parking snapshot still the latest, and a park whose
            // checkpoint write failed leaves a periodic snapshot under an awaiting status.
            let parked: bool = row.try_get::<Option<String>, _>("purge_after")?.is_some();
            // COND1-2 (a): except a park on a recorded step's Gate 3 review, written
            // after the step ran: the resume goes on after it and reviews its output.
            let extra: Option<String> = row.try_get("extra_metadata")?;
            let review_pending = parked
                && promotion_review_marker(extra.as_deref()).as_deref() == Some(action_id.as_str());
            let resume_at_step = parked && !review_pending;

            // items.id=681: staleness check, before the run is resumed. Writes nothing;
            // the caller cancels. The step re-run at resume (a parking snapshot resumes
            // AT the checkpointed step) is excluded.
            let manifest: Option<String> = row.try_get("personal_context_manifest")?;
            let rerun = resume_at_step.then_some(action_id.as_str());
            if let crate::conductor::resume_staleness::Staleness::Stale(reason) =
                crate::conductor::resume_staleness::check(
                    manifest.as_deref(),
                    run.personal_track.as_ref().expect("track set above"),
                    &task_track,
                    &shared_state,
                    rerun,
                )
            {
                match reason {
                    crate::conductor::resume_staleness::StaleReason::ManifestUnreadable => {
                        log::warn!(
                            "rehydrate_focus_run: the snapshot's manifest is unreadable, \
                             treating the run as stale"
                        );
                    }
                    crate::conductor::resume_staleness::StaleReason::FieldsChanged { count } => {
                        log::info!(
                            "rehydrate_focus_run: {count} field(s) used by completed steps \
                             changed while the run waited"
                        );
                    }
                }
                return Err(LifecycleError::ResumeStale(reason));
            }

            // items.id=888 stage 5: the pin of the chat's stores (seed versions and
            // published ids). Writes nothing; the caller cancels on ResumeStoreChanged.
            run.check_resume_pin(extra.as_deref()).await?;

            let resume_at = resume_index(
                &run.focus_def.as_ref().unwrap().steps,
                &action_id,
                resume_at_step,
            );
            run.promotion_review_pending = review_pending.then(|| action_id.clone());
            // Handoff 9 task 3: the steps the run had rejected before it stopped.
            run.rejected_steps = rejected_steps_marker(extra.as_deref());
            // items.id=1047 (R29-F1): every resume from a parking snapshot,
            // AT the parked step or after a recorded one (a consent park),
            // checkpoints at the next completed step, so that the parking
            // snapshot stops being the latest one.
            run.checkpoint_resumed_step = parked;
            (task_track, shared_state, resume_at)
        }
        None => (TaskTrack::new(), SharedStateTrack::new(), 0),
    };

    run.task_track = Some(task_track);
    run.shared_state = Some(shared_state);
    run.current_step = current_step;
    run.resume_basis = Some(ResumeBasis {
        status,
        snapshot_id,
    });

    Ok(run)
}

/// items.id=922: whether any step's own prompt template names {persona_context}: the only
/// way the assembled slice is ever read (the local render). A block row has no template
/// of its own (a model block was expanded into an ordinary step at LOAD), a render block
/// row has one but is external and may not name it.
pub(crate) fn steps_name_persona_context(steps: &[ActionDefinition]) -> bool {
    steps.iter().any(|s| {
        s.reads_template()
            && crate::conductor::executor::find_tokens(&s.prompt_template)
                .iter()
                .any(|t| t == "persona_context")
    })
}

/// items.id=922: the highest execution tier any completed step of the run actually used
/// (`routing_tier_used`: 1 local, 2 external, 3 frontier), clamped to 1..=3, and 1 when no
/// step has completed. What the output-creation scan logs as its execution_tier.
pub(crate) fn highest_tier_used(track: &TaskTrack) -> u8 {
    track
        .steps()
        .iter()
        .map(|s| s.routing_tier_used.clamp(1, 3) as u8)
        .max()
        .unwrap_or(1)
}

/// Gate3 look-ahead: the execution tier of the step after `step_index`, under
/// `ceiling` (the Focus-level cap).
///
/// items.id=878: a guarded row may be skipped, and which row runs next can
/// depend on the current step's own output, so this takes the HIGHEST tier among
/// every row that could run next: the following rows up to and including the
/// first unguarded one. For a Focus with no guards that is exactly the single
/// following row, as before. Never lower than the real next step, so Gate3 can
/// fire when it need not but cannot be missed.
///
/// items.id=901 (the run plan): `plan` is the approval the run acts under, or None. With
/// it, a following MODEL-BLOCK step (one that carries a requirement) the approval gives no
/// PAID pin counts as tier 1: the executor stops a hosted pick on such a step
/// (executor::check_plan_envelope, plan.exceeded), so it cannot go out, and Gate 3 need not
/// fire for it. A step WITH an approved paid pin keeps its real tier, and so does every other
/// step. With no plan (a plan-less run, a rehydrated run, a bound API Chat run: see
/// FocusRun::look_ahead_plan) this is exactly the look-ahead of every earlier build, which
/// over-prompts and never under-prompts. A test (executor.rs) pins the two facts together.
pub(crate) fn next_execution_tier_under(
    steps: &[ActionDefinition],
    step_index: usize,
    ceiling: ExternalAccess,
    plan: Option<&crate::conductor::plan_approval::Approval>,
) -> Option<u8> {
    let upcoming = steps.get(step_index + 1..).unwrap_or_default();
    let mut candidates = Vec::new();
    for next in upcoming {
        // items.id=887: a store writer makes no call and sends nothing, so it
        // is neither a candidate nor a row that ends the scan.
        if next.store_op.is_some() {
            continue;
        }
        candidates.push(next);
        if !next.is_guarded() {
            break;
        }
    }
    candidates
        .iter()
        .map(|next| match plan {
            Some(approval)
                if next.requirement.is_some() && !approval.has_paid_pin(&next.action_id) =>
            {
                execution_tier_ordinal(ExternalAccess::LocalOnly)
            }
            _ => execution_tier_ordinal(ExternalAccess::min(ceiling, next.routing_tier)),
        })
        .max()
}

/// The look-ahead without a plan: what every build before items.id=901 computed, kept for the
/// tests that pin it.
#[cfg(test)]
fn next_execution_tier(
    steps: &[ActionDefinition],
    step_index: usize,
    ceiling: ExternalAccess,
) -> Option<u8> {
    next_execution_tier_under(steps, step_index, ceiling, None)
}

/// COND1-2 (a): the extra_metadata key that marks a parking snapshot written after
/// its step ran and was recorded (Gate 3's consent park, executor Step 13). Its value
/// is that step's action_id. resume_pin::parse ignores keys it does not know.
const PROMOTION_REVIEW_PENDING_KEY: &str = "promotion_review_pending";

/// COND1-2 (b): what a run says when that snapshot could not be written.
const REVIEW_NOT_SAVED_MESSAGE: &str = "Quiet Rabbit couldn't save this result, so it has ended \
     this run. Starting again runs the step again, and an external service may bill it again. \
     Please try again.";

/// `extra` (a checkpoint's extra_metadata object) with the marker added.
fn with_promotion_review_marker(extra: &str, action_id: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(extra) {
        Ok(serde_json::Value::Object(mut obj)) => {
            obj.insert(
                PROMOTION_REVIEW_PENDING_KEY.to_owned(),
                serde_json::Value::String(action_id.to_owned()),
            );
            serde_json::Value::Object(obj).to_string()
        }
        // Not an object: left as it is (resume_pin refuses it anyway).
        _ => extra.to_owned(),
    }
}

/// The marker's action_id in a snapshot's extra_metadata, if any.
fn promotion_review_marker(extra: Option<&str>) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(extra?.trim()).ok()?;
    value
        .get(PROMOTION_REVIEW_PENDING_KEY)?
        .as_str()
        .map(str::to_owned)
}

/// Handoff 9 task 3: the extra_metadata key that lists, by position on the task
/// track, the recorded steps that did not finish (FocusRun::rejected_steps). Their
/// text is never saved by keep_paid_replies_after_sign_out, and a resumed run reads
/// the list back. resume_pin::parse ignores keys it does not know.
const REJECTED_STEPS_KEY: &str = "rejected_steps";

/// `extra` (a checkpoint's extra_metadata object) with the rejected positions added,
/// in order. An empty set adds nothing.
fn with_rejected_steps(extra: &str, rejected: &std::collections::HashSet<usize>) -> String {
    if rejected.is_empty() {
        return extra.to_owned();
    }
    match serde_json::from_str::<serde_json::Value>(extra) {
        Ok(serde_json::Value::Object(mut obj)) => {
            let mut positions: Vec<usize> = rejected.iter().copied().collect();
            positions.sort_unstable();
            obj.insert(REJECTED_STEPS_KEY.to_owned(), serde_json::json!(positions));
            serde_json::Value::Object(obj).to_string()
        }
        // Not an object: left as it is (resume_pin refuses it anyway).
        _ => extra.to_owned(),
    }
}

/// The rejected positions in a snapshot's extra_metadata; none when the key is
/// absent. An entry that is not a position is skipped.
fn rejected_steps_marker(extra: Option<&str>) -> std::collections::HashSet<usize> {
    let Some(value) = extra.and_then(|e| serde_json::from_str::<serde_json::Value>(e.trim()).ok())
    else {
        return Default::default();
    };
    value
        .get(REJECTED_STEPS_KEY)
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(serde_json::Value::as_u64)
                .filter_map(|n| usize::try_from(n).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Where a rehydrated run resumes: the index of the step after the
/// checkpointed one, or AT it for a parking snapshot (`parked`: written before
/// that step ran, marked by its purge_after). COND1-1: keyed on the snapshot's
/// kind, never on the run's status, which can change after the snapshot.
///
/// items.id=496: awaiting_schedule's checkpoint is written for the step BEFORE
/// it runs, same as awaiting_user's handoff-pause checkpoint (see execute()'s
/// schedule_trigger gate) -- resume must re-enter at that same index, not the
/// next one, or the step whose trigger just fired would be skipped entirely.
///
/// items.id=878: unchanged by guards. A checkpoint is only ever written for a
/// step that ran (a skipped step writes none), and the rows between it and the
/// next executed one are simply reached again, where their guards are evaluated
/// over the restored track and give the same answer as before the interruption.
/// Extracted from rehydrate_focus_run() unchanged so a test can drive the rule.
fn resume_index(steps: &[ActionDefinition], action_id: &str, parked: bool) -> usize {
    match steps.iter().position(|s| s.action_id == action_id) {
        Some(i) if parked => i,
        Some(i) => i + 1,
        None => 0,
    }
}

/// G1-2: may this store write go ahead, given the replies recorded so far in the
/// pass? A write that replaces or extends the working draft (artifact_put with
/// target working_draft, or artifact_append) is refused when any reply on the
/// track was cut at the output limit (TaskStep::truncated): the revision and the
/// voice pass that follows it both derive from the cut text, so the draft would
/// lose its end. Every other write goes ahead. The rule is deliberately pass-wide:
/// the track does not record which step each value was derived from.
pub(crate) fn cut_reply_keeps_the_draft(op: &store_op::StoreOp, track: &TaskTrack) -> bool {
    let writes_the_draft = match op.op {
        store_op::Op::ArtifactPut => op.target.as_deref() == Some("working_draft"),
        store_op::Op::ArtifactAppend => true,
        _ => false,
    };
    !(writes_the_draft && track.steps().iter().any(|s| s.truncated))
}

/// Rebuild a TaskTrack from write_checkpoint()'s stored JSON shape
/// (`{"steps": [...], "sensitivity_ceiling": N}`) by replaying add_step()
/// for each stored step in order — add_step() is TaskTrack's only writer,
/// so this reproduces output_vars and sensitivity_ceiling identically to
/// the original run rather than trying to poke private fields directly.
fn deserialize_task_track(json: &str) -> Result<TaskTrack, LifecycleError> {
    #[derive(Deserialize)]
    struct StoredTaskData {
        steps: Vec<TaskStep>,
    }
    let stored: StoredTaskData = serde_json::from_str(json)?;
    let mut track = TaskTrack::new();
    for step in stored.steps {
        track.add_step(step);
    }
    Ok(track)
}

/// Rebuild a SharedStateTrack from write_checkpoint()'s stored JSON shape
/// (`{"step_disclosure_buffers": {...}, "promotions": [...]}`), replaying
/// write_disclosure_buffer()/promote_content() — same reasoning as
/// deserialize_task_track() above. Promotions are replayed in their
/// stored (append) order so get_promoted()'s "most recent wins" search
/// still resolves the same way it did in the original run.
fn deserialize_shared_state_track(json: &str) -> Result<SharedStateTrack, LifecycleError> {
    #[derive(Deserialize)]
    struct StoredSharedData {
        step_disclosure_buffers: HashMap<String, HashMap<String, String>>,
        promotions: Vec<PromotedContentEntry>,
    }
    let stored: StoredSharedData = serde_json::from_str(json)?;
    let mut track = SharedStateTrack::new();
    for (action_id, fields) in stored.step_disclosure_buffers {
        track.write_disclosure_buffer(action_id, fields);
    }
    for p in stored.promotions {
        track.promote_content(p.action_id, p.content_key, p.content);
    }
    Ok(track)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// items.id=903 (decisions.id=963 ruling 3): the seeds a pure block handler may read:
/// exactly the names its row declares, copied (the handler cannot write back).
pub(crate) fn declared_seeds(
    step: &ActionDefinition,
    seeds: &HashMap<String, String>,
) -> HashMap<String, String> {
    seeds
        .iter()
        .filter(|(k, _)| step.declared_inputs.contains(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// items.id=903 unit A: the model block's own required-input guard, its merge with the
/// row's guards, the run-start re-expansion and cb-06's declared reads, on the DB loader.
#[cfg(test)]
#[path = "block_guard_load_tests.rs"]
mod block_guard_load_tests;

/// items.id=901 stage 7: tests of the run's park reason against a real outputs.db.
#[cfg(test)]
#[path = "run_park_lifecycle_tests.rs"]
mod park_lifecycle_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// A lazy, never-connected shared.db pool (items.id=483) for FocusRun
    /// test fixtures that never exercise a DB-touching method
    /// (get_focus_tier_ceiling/authorize, or execute()'s tier>=1 model
    /// selection) -- every fixture below stops well short of those paths
    /// (pure in-memory methods, or execute() on a pre-sealed cloud_frontier run,
    /// which is a terminal boundary that returns before StepExecutor is
    /// ever reached). connect_lazy_with never opens a real connection until
    /// something is actually acquired against it, so this is safe to
    /// construct freely without a tempdir/QR_DATA_ROOT.
    fn dummy_pool() -> sqlx::SqlitePool {
        // idle_timeout/max_lifetime/min_connections are disabled here: sqlx's
        // default PoolOptions spawn a background reaper task unconditionally
        // on pool creation (even for a lazy pool), which requires a Tokio
        // runtime to be current. Several of this module's fixtures
        // (output_sensitivity_* below) are plain #[test] functions with no
        // Tokio runtime -- without disabling these options, constructing the
        // pool itself panics with "this functionality requires a Tokio
        // context" before any query is ever run.
        sqlx::sqlite::SqlitePoolOptions::new()
            .idle_timeout(None)
            .max_lifetime(None)
            .min_connections(0)
            .connect_lazy_with(sqlx::sqlite::SqliteConnectOptions::new().filename(":memory:"))
    }

    // -------------------------------------------------------------------------
    // parse_focus_definition
    // -------------------------------------------------------------------------

    fn minimal_raw() -> RawFocusFile {
        RawFocusFile {
            id: Some("quiet-rabbit-chat".to_owned()),
            display_name: Some("Quiet Rabbit Chat".to_owned()),
            description: Some("Fast single-step query".to_owned()),
            version: Some(serde_json::Value::String("1.0".to_owned())),
            max_routing_tier: Some(RoutingTierYaml::from(1)),
            output_types: Some(vec!["chat".to_owned()]),
            output_type: None,
            guides: Some(vec!["quick-ask-guide".to_owned()]),
            suggest_in_focuses: None,
            multi_source_validation: None,
            collection_posture: None,
            steps: None,
            brief: None,
            display_config: None,
        }
    }

    #[test]
    fn parse_minimal_focus() {
        let def = parse_focus_definition(minimal_raw()).unwrap();
        assert_eq!(def.focus_id, "quiet-rabbit-chat");
        assert_eq!(def.display_name, "Quiet Rabbit Chat");
        assert_eq!(def.output_type, "chat");
        assert_eq!(def.version, "1.0");
        assert_eq!(def.max_routing_tier, ExternalAccess::LocalOnly);
        assert!(def.steps.is_empty());
        assert!(!def.multi_source_validation);
        assert!(def.suggest_in_focuses.is_empty());
        assert_eq!(
            def.generic_title_template, "Hidden item",
            "no display_config declared -- platform default applies"
        );
    }

    #[test]
    fn parse_generic_title_template_from_display_config() {
        let mut r = minimal_raw();
        r.display_config = Some(RawDisplayConfig {
            generic_title_template: Some("A {entity_type} record".to_owned()),
            high_priority_trigger: None,
        });
        assert_eq!(
            parse_focus_definition(r).unwrap().generic_title_template,
            "A {entity_type} record"
        );
    }

    #[test]
    fn parse_generic_title_template_defaults_when_display_config_present_but_empty() {
        // decisions.id=513: template "must handle full range of object
        // states" -- an explicitly present but empty display_config section
        // must still fall back to the platform default, not an empty string.
        let mut r = minimal_raw();
        r.display_config = Some(RawDisplayConfig {
            generic_title_template: None,
            high_priority_trigger: None,
        });
        assert_eq!(
            parse_focus_definition(r).unwrap().generic_title_template,
            "Hidden item"
        );
    }

    // -------------------------------------------------------------------------
    // parse_offset / high_priority_trigger (decisions.id=712, items.id=236)
    // -------------------------------------------------------------------------

    #[test]
    fn parse_offset_valid_values() {
        assert_eq!(parse_offset("-4h").unwrap(), Duration::hours(-4));
        assert_eq!(parse_offset("+0").unwrap(), Duration::zero());
        assert_eq!(parse_offset("0").unwrap(), Duration::zero());
        assert_eq!(parse_offset("-0").unwrap(), Duration::zero());
        assert_eq!(parse_offset("-1d").unwrap(), Duration::days(-1));
        assert_eq!(parse_offset("+2h").unwrap(), Duration::hours(2));
        assert_eq!(parse_offset("3d").unwrap(), Duration::days(3));
    }

    #[test]
    fn parse_offset_rejects_malformed_values() {
        for bad in ["-4", "h4", "+1w", "", "+", "-", "4hh", "d"] {
            assert!(
                parse_offset(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn parse_high_priority_trigger_from_display_config() {
        // Synthetic fixture modeled after Travel's departure-time anchor
        // (decisions.id=712) — no travel.focus file exists in this repo
        // (items.id=236 scope correction).
        let mut r = minimal_raw();
        r.display_config = Some(RawDisplayConfig {
            generic_title_template: None,
            high_priority_trigger: Some(RawHighPriorityTrigger {
                anchor_field: "departure_time".to_owned(),
                offset: "-4h".to_owned(),
            }),
        });
        let trigger = parse_focus_definition(r)
            .unwrap()
            .high_priority_trigger
            .unwrap();
        assert_eq!(trigger.anchor_field, "departure_time");
        assert_eq!(trigger.offset, Duration::hours(-4));
    }

    #[test]
    fn parse_high_priority_trigger_zero_offset_accepts_no_unit() {
        // Synthetic fixture modeled after Habit's due-date anchor
        // (decisions.id=712) — no habit.focus file exists in this repo
        // (items.id=236 scope correction).
        let mut r = minimal_raw();
        r.display_config = Some(RawDisplayConfig {
            generic_title_template: None,
            high_priority_trigger: Some(RawHighPriorityTrigger {
                anchor_field: "due_date".to_owned(),
                offset: "+0".to_owned(),
            }),
        });
        let trigger = parse_focus_definition(r)
            .unwrap()
            .high_priority_trigger
            .unwrap();
        assert_eq!(trigger.anchor_field, "due_date");
        assert_eq!(trigger.offset, Duration::zero());
    }

    #[test]
    fn parse_high_priority_trigger_rejects_malformed_offset() {
        let mut r = minimal_raw();
        r.display_config = Some(RawDisplayConfig {
            generic_title_template: None,
            high_priority_trigger: Some(RawHighPriorityTrigger {
                anchor_field: "due_date".to_owned(),
                offset: "not-an-offset".to_owned(),
            }),
        });
        let err = parse_focus_definition(r).unwrap_err();
        assert!(matches!(err, LifecycleError::ValidationFailed(_)));
    }

    #[test]
    fn parse_focus_definition_with_no_display_config_has_no_trigger() {
        // Regression guard: none of today's four real .focus files declare
        // display_config.high_priority_trigger — they must keep parsing to
        // high_priority_trigger: None.
        assert!(parse_focus_definition(minimal_raw())
            .unwrap()
            .high_priority_trigger
            .is_none());
    }

    #[test]
    fn high_priority_trigger_is_active_boundary_is_inclusive() {
        let trigger = HighPriorityTrigger {
            anchor_field: "departure_time".to_owned(),
            offset: Duration::hours(-4),
        };
        let anchor = "2026-08-10T12:00:00Z".parse::<DateTime<Utc>>().unwrap();

        // Exactly at the threshold (anchor + offset) -- inclusive.
        assert!(trigger.is_active(anchor, anchor + Duration::hours(-4)));
        // One second before the threshold -- not yet active.
        assert!(!trigger.is_active(anchor, anchor + Duration::hours(-4) - Duration::seconds(1)));
        // Exactly at the anchor -- active (window is open-ended forward).
        assert!(trigger.is_active(anchor, anchor));
        // Long past the anchor -- still active, no upper bound
        // (items.id=236 plan judgment call 4: exit is via lifecycle
        // transition, not the clock).
        assert!(trigger.is_active(anchor, anchor + Duration::days(30)));
    }

    #[test]
    fn parse_output_type_fallback_chain() {
        let mut r = minimal_raw();
        r.output_types = Some(vec!["research_report".to_owned()]);
        r.output_type = Some("ignored".to_owned());
        assert_eq!(
            parse_focus_definition(r).unwrap().output_type,
            "research_report"
        );

        let mut r2 = minimal_raw();
        r2.output_types = None;
        r2.output_type = Some("essay".to_owned());
        assert_eq!(parse_focus_definition(r2).unwrap().output_type, "essay");

        let mut r3 = minimal_raw();
        r3.output_types = None;
        r3.output_type = None;
        assert_eq!(parse_focus_definition(r3).unwrap().output_type, "general");
    }

    #[test]
    fn parse_step_inherits_focus_level_guide() {
        let mut steps_map = IndexMap::new();
        steps_map.insert(
            "step_a".to_owned(),
            RawStep {
                display_name: Some("Step A".to_owned()),
                guide_id: None,
                task_type: Some("general".to_owned()),
                routing_tier: Some(RoutingTierYaml::from(1)),
                requires_user_handoff: None,
                step_type: None,
                output_var: Some("result".to_owned()),
                prompt_template: Some("Hello {user_input}".to_owned()),
                field_requirements: None,
                options_override: None,
                declared_inputs: None,
            },
        );
        let mut raw = minimal_raw();
        raw.guides = Some(vec!["custom-guide".to_owned()]);
        raw.steps = Some(steps_map);

        let def = parse_focus_definition(raw).unwrap();
        assert_eq!(def.steps.len(), 1);
        assert_eq!(def.steps[0].guide_id, "custom-guide");
        assert_eq!(def.steps[0].action_id, "step_a");
        assert_eq!(def.steps[0].output_var.as_deref(), Some("result"));
    }

    #[test]
    fn parse_derives_revisitable_from_step_type() {
        // Exercises the real production derivation (parse_focus_definition(),
        // not just tokens.rs's StepType::default_revisitable() unit tests)
        // for all 3 step_types in one fixture.
        let mut steps_map = IndexMap::new();
        for (id, raw_type) in [
            ("s_generate", "generate"),
            ("s_voice", "voice_transform"),
            ("s_post", "post_process"),
        ] {
            steps_map.insert(
                id.to_owned(),
                RawStep {
                    display_name: None,
                    guide_id: None,
                    task_type: None,
                    routing_tier: None,
                    requires_user_handoff: None,
                    step_type: Some(raw_type.to_owned()),
                    output_var: None,
                    prompt_template: None,
                    field_requirements: None,
                    options_override: None,
                    declared_inputs: None,
                },
            );
        }
        let mut raw = minimal_raw();
        raw.steps = Some(steps_map);
        let def = parse_focus_definition(raw).unwrap();

        let revisitable = |id: &str| {
            def.steps
                .iter()
                .find(|s| s.action_id == id)
                .unwrap()
                .revisitable
        };
        assert!(revisitable("s_generate"));
        assert!(revisitable("s_voice"));
        assert!(!revisitable("s_post"));
    }

    #[test]
    fn parse_no_guides_leaves_the_guide_id_empty() {
        let mut steps_map = IndexMap::new();
        steps_map.insert(
            "step_x".to_owned(),
            RawStep {
                display_name: None,
                guide_id: None,
                task_type: None,
                routing_tier: None,
                requires_user_handoff: None,
                step_type: None,
                output_var: None,
                prompt_template: None,
                field_requirements: None,
                options_override: None,
                declared_inputs: None,
            },
        );
        let mut raw = minimal_raw();
        raw.guides = None;
        raw.steps = Some(steps_map);

        let def = parse_focus_definition(raw).unwrap();
        assert_eq!(def.steps[0].guide_id, "");
    }

    // -- requires_user_handoff / external_access_override decoupling
    //    (items.id=528 Phase 2) --------------------------------------------
    //
    // Before this fix, external_access_override was derived from
    // requires_user_handoff (itself always == routing_tier==3), so the two
    // could never actually diverge. These tests exercise the real
    // parse_focus_definition() derivation -- not just tokens.rs's test
    // mirror -- for the case that coupling would have gotten wrong: a step
    // whose routing_tier is NOT Unrestricted but which still declares
    // requires_user_handoff: true via its own .focus YAML field.

    fn single_step_raw(routing_tier: Option<u8>, requires_user_handoff: Option<bool>) -> RawStep {
        RawStep {
            display_name: Some("Step A".to_owned()),
            guide_id: None,
            task_type: Some("general".to_owned()),
            routing_tier: routing_tier.map(RoutingTierYaml::from),
            requires_user_handoff,
            step_type: None,
            output_var: Some("result".to_owned()),
            prompt_template: Some("Hello {user_input}".to_owned()),
            field_requirements: None,
            options_override: None,
            declared_inputs: None,
        }
    }

    fn parse_single_step_focus(
        routing_tier: Option<u8>,
        requires_user_handoff: Option<bool>,
    ) -> ActionDefinition {
        let mut steps_map = IndexMap::new();
        steps_map.insert(
            "step_a".to_owned(),
            single_step_raw(routing_tier, requires_user_handoff),
        );
        let mut raw = minimal_raw();
        raw.max_routing_tier = Some(RoutingTierYaml::from(3)); // permissive ceiling -- these tests exercise the step's own derivation, not the authorize()-time ceiling check
        raw.steps = Some(steps_map);
        parse_focus_definition(raw).unwrap().steps.remove(0)
    }

    #[test]
    fn requires_user_handoff_absent_falls_back_to_routing_tier_3() {
        // Back-compat: a .focus file authored before this field existed
        // (every shipped Focus today) must behave identically.
        let step = parse_single_step_focus(Some(3), None);
        assert!(step.requires_user_handoff);
        assert_eq!(step.external_access_override, None);
    }

    #[test]
    fn requires_user_handoff_true_at_anonymous_required_keeps_override() {
        let step = parse_single_step_focus(Some(2), Some(true));
        assert!(step.requires_user_handoff);
        assert_eq!(
            step.external_access_override,
            Some(ExternalAccess::AnonymousRequired)
        );
    }

    #[test]
    fn requires_user_handoff_true_at_local_only_keeps_override() {
        let step = parse_single_step_focus(Some(1), Some(true));
        assert!(step.requires_user_handoff);
        assert_eq!(
            step.external_access_override,
            Some(ExternalAccess::LocalOnly)
        );
    }

    // items.id=898: a present step_type must parse and a present task_type must be
    // a known one, on the YAML path. Absent keeps the defaults.
    fn parse_with(
        step_type: Option<&str>,
        task_type: Option<&str>,
    ) -> Result<ActionDefinition, String> {
        let mut r = single_step_raw(Some(1), None);
        r.step_type = step_type.map(str::to_owned);
        r.task_type = task_type.map(str::to_owned);
        let mut steps_map = IndexMap::new();
        steps_map.insert("step_a".to_owned(), r);
        let mut raw = minimal_raw();
        raw.steps = Some(steps_map);
        match parse_focus_definition(raw) {
            Ok(mut d) => Ok(d.steps.remove(0)),
            Err(LifecycleError::ValidationFailed(m)) => Err(m),
            Err(e) => panic!("unexpected error {e:?}"),
        }
    }

    #[test]
    fn an_unparsable_step_type_is_a_load_error_and_an_absent_one_keeps_the_default() {
        for bad in ["generat", "Generate", "", " generate", "summarize"] {
            let m = parse_with(Some(bad), Some("general")).unwrap_err();
            assert!(
                m.contains("step_a") && m.contains("unknown step_type"),
                "{bad:?}: {m}"
            );
        }
        assert_eq!(
            parse_with(None, Some("general")).unwrap().step_type,
            StepType::Generate
        );
        assert_eq!(
            parse_with(Some("post_process"), None).unwrap().step_type,
            StepType::PostProcess
        );
    }

    #[test]
    fn an_unknown_task_type_is_a_load_error_and_every_known_one_loads() {
        for bad in [
            "generic",
            "",
            "General",
            " general",
            "ocr",
            "extraction",
            "code ",
        ] {
            let m = parse_with(None, Some(bad)).unwrap_err();
            assert!(
                m.contains("step_a") && m.contains("unknown task_type"),
                "{bad:?}: {m}"
            );
            assert!(
                m.contains("general"),
                "the message lists the valid values: {m}"
            );
        }
        let mut valid: Vec<&str> = crate::conductor::model_block::config::ModelTaskType::ALL
            .iter()
            .map(|t| t.as_str())
            .collect();
        valid.push("general");
        for t in valid {
            assert_eq!(parse_with(None, Some(t)).unwrap().task_type, t);
        }
        assert_eq!(parse_with(None, None).unwrap().task_type, "general");
    }

    // items.id=894 B0: an out-of-range tier is a LOAD error, never a panic.
    #[test]
    fn out_of_range_routing_tier_is_a_load_error_not_a_panic() {
        for bad in [0u8, 4, 7, 255] {
            let mut steps_map = IndexMap::new();
            steps_map.insert("step_a".to_owned(), single_step_raw(Some(bad), None));
            let mut raw = minimal_raw();
            raw.max_routing_tier = Some(RoutingTierYaml::from(3));
            raw.steps = Some(steps_map);
            match parse_focus_definition(raw) {
                Err(LifecycleError::ValidationFailed(m)) => {
                    assert!(m.contains("step_a"), "{m}");
                    assert!(m.contains(&format!("routing_tier value {bad}")), "{m}");
                }
                other => panic!("tier {bad}: expected ValidationFailed, got {other:?}"),
            }
        }
        let mut raw = minimal_raw();
        raw.max_routing_tier = Some(RoutingTierYaml::from(9));
        match parse_focus_definition(raw) {
            Err(LifecycleError::ValidationFailed(m)) => {
                assert!(m.contains("max_routing_tier"), "{m}")
            }
            other => panic!("expected ValidationFailed, got {other:?}"),
        }
    }

    // -- YAML parser parity (items.id=733) ----------------------------------
    //
    // The snapshots in tests/golden/focus_parse/ were generated with serde_yaml
    // BEFORE the parser was replaced (RUSTSEC-2024-0449). Every shipped .focus
    // file and every fixture under tests/golden/focus_parse/fixtures/ must
    // still produce the same FocusDefinition, byte for byte, or the same Err.
    // Regenerate (only on a deliberate behaviour change):
    //   cargo test regenerate_focus_parse_snapshots -- --ignored

    fn focus_parse_golden_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/focus_parse")
    }

    /// (golden file name, .focus text) for every shipped focus file and every
    /// fixture, in a stable order.
    fn focus_parse_inputs() -> Vec<(String, String)> {
        let shipped =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../app/core_artifacts/focuses");
        let fixtures = focus_parse_golden_dir().join("fixtures");
        let mut out = Vec::new();
        for (prefix, dir) in [("shipped", shipped), ("fixture", fixtures)] {
            let mut names: Vec<_> = std::fs::read_dir(&dir)
                .unwrap_or_else(|e| panic!("read {dir:?}: {e}"))
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .filter(|n| n.ends_with(".focus"))
                .collect();
            names.sort();
            for n in names {
                let text = std::fs::read_to_string(dir.join(&n)).unwrap();
                out.push((format!("{prefix}__{n}.txt"), text));
            }
        }
        out
    }

    /// A deterministic rendering of everything parsing produced. HashMaps are
    /// sorted; every other field goes through Debug.
    fn render_focus_snapshot(r: &Result<FocusDefinition, LifecycleError>) -> String {
        use std::collections::BTreeMap;
        let def = match r {
            // The error TEXT belongs to the parser and is not compared.
            Err(_) => return "ERR\n".to_owned(),
            Ok(def) => def,
        };
        let mut out = String::from("OK\n");
        let mut shell = def.clone();
        shell.steps.clear();
        out += &format!("{shell:#?}\n");
        for step in &def.steps {
            let mut s = step.clone();
            let fr: BTreeMap<_, _> = s.field_requirements.drain().collect();
            let oo: BTreeMap<_, _> = s.options_override.drain().collect();
            out += &format!(
                "--- step\n{s:#?}\nfield_requirements: {fr:?}\noptions_override: {}\n",
                serde_json::to_string(&oo).unwrap()
            );
        }
        out
    }

    // -- hostile input (items.id=733) ----------------------------------------
    //
    // Every case must come back as Err, never a panic, a hang or a stack
    // overflow. Each runs on a thread with a 1 MiB stack, half of a Tokio
    // worker's default 2 MiB, so a parser that recursed per nesting level of a
    // 100_000-deep input would overflow it. (Measured: a debug build needs more
    // than 256 KiB even for a legal 16-deep file, and about 512 KiB is enough
    // for every case here, so 1 MiB leaves headroom without hiding recursion.)

    fn parse_on_small_stack(text: String) -> Result<FocusDefinition, LifecycleError> {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || parse_focus_text(&text))
            .unwrap()
            .join()
            .expect("the parser must not panic or overflow its stack")
    }

    fn assert_rejected(label: &str, text: String) {
        let started = std::time::Instant::now();
        let r = parse_on_small_stack(text);
        assert!(r.is_err(), "{label}: expected Err");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{label}: rejection must be fast"
        );
        // The message is plain text: one line of prose, no source echo.
        let msg = r.err().unwrap().to_string();
        assert!(
            !msg.contains('\u{1b}'),
            "{label}: no terminal escapes in {msg:?}"
        );
    }

    #[test]
    fn deeply_nested_block_input_is_rejected() {
        let mut text = String::from("id: deep\nsteps:\n  s:\n    options_override:\n");
        for i in 0..2000 {
            text.push_str(&" ".repeat(6 + i * 2));
            text.push_str(&format!("k{i}:\n"));
        }
        text.push_str(&" ".repeat(6 + 2000 * 2));
        text.push_str("leaf: 1\n");
        assert_rejected("deep block", text);
    }

    #[test]
    fn deeply_nested_flow_input_is_rejected() {
        assert_rejected(
            "deep flow seq",
            format!(
                "id: x\nsteps: {}{}\n",
                "[".repeat(100_000),
                "]".repeat(100_000)
            ),
        );
        assert_rejected(
            "deep flow map",
            format!(
                "id: x\nsteps: {}1{}\n",
                "{a: ".repeat(50_000),
                "}".repeat(50_000)
            ),
        );
        // Unbalanced and deep.
        assert_rejected(
            "deep unbalanced",
            format!("id: x\nsteps: {}\n", "[".repeat(100_000)),
        );
    }

    #[test]
    fn nesting_just_over_the_limit_is_rejected_and_just_under_is_accepted() {
        let nest = |depth: usize| {
            let mut text = String::from("id: edge\nsteps:\n  s:\n    options_override:\n");
            for i in 0..depth {
                text.push_str(&" ".repeat(6 + i * 2));
                text.push_str(&format!("k{i}:\n"));
            }
            text.push_str(&" ".repeat(6 + depth * 2));
            text.push_str("leaf: 1\n");
            text
        };
        // steps -> s -> options_override are 3 levels; 8 more is still far
        // under the limit of 16.
        assert!(parse_on_small_stack(nest(8)).is_ok());
        assert!(parse_on_small_stack(nest(40)).is_err());
    }

    #[test]
    fn over_large_input_is_rejected() {
        // Over the file-size cap: refused before any parsing.
        let big = format!(
            "id: big\ndescription: {}\n",
            "a".repeat(MAX_FOCUS_FILE_BYTES)
        );
        assert_rejected("over the byte cap", big);
        // Under the cap but over the node budget: 70k one-character items.
        let many = format!(
            "id: many\nsuggest_in_focuses:\n{}",
            "  - a\n".repeat(40_000)
        );
        assert!(many.len() < MAX_FOCUS_FILE_BYTES);
        assert_rejected("over the node budget", many);
        // Many keys.
        let keys: String = (0..30_000).map(|i| format!("k{i}: 1\n")).collect();
        assert_rejected("many keys", format!("id: keys\n{keys}"));
        // One very long simple key.
        assert_rejected("long key", format!("id: x\n{}: 1\n", "k".repeat(100_000)));
    }

    #[test]
    fn alias_bombs_and_anchor_floods_are_rejected() {
        // "Billion laughs": each level aliases the previous one many times.
        let mut bomb = String::from("id: bomb\nl0: &l0 [a, a, a, a, a, a, a, a, a]\n");
        for i in 1..9 {
            let prev = format!("*l{}", i - 1);
            let row = vec![prev; 9].join(", ");
            bomb.push_str(&format!("l{i}: &l{i} [{row}]\n"));
        }
        assert_rejected("alias bomb", bomb);
        // More aliases than the limit, even if each is cheap.
        let mut flood = String::from("id: flood\nbase: &b x\nlist:\n");
        flood.push_str(&"  - *b\n".repeat(500));
        assert_rejected("alias flood", flood);
        // More anchors than the limit.
        let anchors: String = (0..500).map(|i| format!("a{i}: &x{i} v\n")).collect();
        assert_rejected("anchor flood", format!("id: anchors\n{anchors}"));
    }

    #[test]
    fn malformed_and_ambiguous_documents_are_rejected() {
        for (label, text) in [
            ("unclosed flow", "id: x\nsteps: [a, b\n"),
            ("unclosed quote", "id: \"never closed\nsteps: {}\n"),
            ("bad indentation", "id: x\nsteps:\n  a: 1\n b: 2\n"),
            ("tab indentation", "id: x\nsteps:\n\ta: 1\n"),
            ("two documents", "id: a\n---\nid: b\n"),
            ("duplicate keys", "id: a\nid: b\n"),
            ("wrong type", "id: x\nmax_routing_tier: [1]\n"),
            ("number too big for u8", "id: x\nmax_routing_tier: 4000\n"),
            ("steps is a scalar", "id: x\nsteps: nope\n"),
            ("undefined alias", "id: x\nguides: *nothing\n"),
            ("control character", "id: x\u{0}y\n"),
            ("only a bare dash", "- \n- \n"),
            ("scalar document", "just text\n"),
            ("tag bomb", "id: !!python/object/apply:os.system [x]\n"),
        ] {
            assert_rejected(label, text.to_owned());
        }
    }

    #[test]
    fn a_rejected_file_never_echoes_its_text() {
        let secret = "SECRET-PROMPT-TEXT-0123456789";
        let r = parse_focus_text(&format!(
            "id: x\nsteps:\n  s:\n    prompt_template: {secret}\n    routing_tier: [oops\n"
        ));
        let msg = r.expect_err("malformed").to_string();
        assert!(!msg.contains(secret), "{msg}");
    }

    /// items.id=1079: the shipped plain chat has the id the code names, and reads
    /// no facts: no {persona_context}, no personal field.
    #[test]
    fn the_shipped_plain_chat_reads_no_facts() {
        let def = parse_focus_text(include_str!(
            "../../../app/core_artifacts/focuses/quiet-rabbit-chat.focus"
        ))
        .unwrap();
        assert_eq!(
            def.focus_id,
            crate::persistence::persona_store::PLAIN_CHAT_FOCUS_ID
        );
        assert_eq!(def.steps.len(), 1);
        assert!(!def.steps[0].prompt_template.contains("{persona_context}"));
        assert!(def.steps[0].field_requirements.is_empty());
    }

    #[test]
    fn focus_files_parse_to_the_golden_snapshots() {
        let inputs = focus_parse_inputs();
        assert!(inputs.len() >= 20, "shipped files and fixtures are present");
        for (name, text) in inputs {
            let got = render_focus_snapshot(&parse_focus_text(&text));
            let want = std::fs::read_to_string(focus_parse_golden_dir().join(&name))
                .unwrap_or_else(|e| panic!("missing golden {name}: {e}"));
            assert_eq!(got, want, "parsed result changed for {name}");
        }
    }

    #[test]
    #[ignore]
    fn regenerate_focus_parse_snapshots() {
        for (name, text) in focus_parse_inputs() {
            let got = render_focus_snapshot(&parse_focus_text(&text));
            std::fs::write(focus_parse_golden_dir().join(&name), got).unwrap();
        }
    }

    #[test]
    fn shipped_focus_files_parse_unchanged_after_requires_user_handoff_field_added() {
        // items.id=528 Phase 2: confirms the new Option<bool> RawStep field
        // is genuinely optional to the YAML parser (missing key -> None) against
        // REAL production YAML, not just hand-constructed RawStep literals --
        // and that every shipped step's derivation is unaffected by this
        // change (none use routing_tier: 3, so requires_user_handoff must be
        // false and external_access_override must be Some(..) for all of
        // them, exactly as before this item).
        for filename in [
            "quiet-rabbit-chat.focus",
            "writing-assistant.focus",
            "research-and-buy.focus",
            "role-assessment.focus",
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../app/core_artifacts/focuses")
                .join(filename);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {path:?}: {e}"));
            let def = parse_focus_text(&text)
                .unwrap_or_else(|e| panic!("failed to build FocusDefinition for {filename}: {e}"));
            assert!(
                !def.steps.is_empty(),
                "{filename}: expected at least one step"
            );
            for step in &def.steps {
                assert!(
                    !step.requires_user_handoff,
                    "{filename}: step '{}' unexpectedly requires_user_handoff -- \
                     no shipped Focus uses routing_tier: 3",
                    step.action_id
                );
                assert!(
                    step.external_access_override.is_some(),
                    "{filename}: step '{}' has no external_access_override -- \
                     every step here uses routing_tier 1 or 2, never Unrestricted",
                    step.action_id
                );
            }
        }
    }

    #[test]
    fn requires_user_handoff_explicit_false_overrides_legacy_fallback_at_unrestricted() {
        // The YAML field, when present, is authoritative -- it is not just
        // a fallback default. external_access_override stays None regardless
        // (Unrestricted never claims its own capability), but
        // requires_user_handoff itself must reflect the explicit false, not
        // the legacy routing_tier==3 rule.
        let step = parse_single_step_focus(Some(3), Some(false));
        assert!(!step.requires_user_handoff);
        assert_eq!(step.external_access_override, None);
    }

    #[test]
    fn parse_version_defaults_to_1_0() {
        let mut raw = minimal_raw();
        raw.version = None;
        assert_eq!(parse_focus_definition(raw).unwrap().version, "1.0");
    }

    // -------------------------------------------------------------------------
    // output_sensitivity
    // -------------------------------------------------------------------------

    fn run_for_sensitivity(ceiling: i32) -> FocusRun {
        let scheduler = Arc::new(ConductorScheduler::new());
        let mut run = FocusRun::new(
            "u".to_owned(),
            "p".to_owned(),
            "f".to_owned(),
            dummy_pool(),
            scheduler,
            "".to_owned(),
            false,
            None,
            None,
            std::collections::HashSet::new(),
            None,
        );
        let mut tt = TaskTrack::new();
        tt.add_step(TaskStep {
            action_id: "s".to_owned(),
            output_var: None,
            content: "x".to_owned(),
            sensitivity_severity: ceiling,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        run.task_track = Some(tt);
        run
    }

    #[test]
    fn output_sensitivity_general() {
        assert_eq!(run_for_sensitivity(1).output_sensitivity(), "general");
    }
    #[test]
    fn output_sensitivity_personal() {
        assert_eq!(run_for_sensitivity(2).output_sensitivity(), "personal");
    }
    #[test]
    fn output_sensitivity_medical() {
        assert_eq!(run_for_sensitivity(3).output_sensitivity(), "medical");
    }
    #[test]
    fn output_sensitivity_financial() {
        assert_eq!(run_for_sensitivity(4).output_sensitivity(), "financial");
    }
    #[test]
    fn output_sensitivity_out_of_range_defaults_general() {
        assert_eq!(run_for_sensitivity(99).output_sensitivity(), "general");
    }
    #[test]
    fn output_sensitivity_no_track_defaults_general() {
        let scheduler = Arc::new(ConductorScheduler::new());
        let run: FocusRun = FocusRun::new(
            "u".to_owned(),
            "p".to_owned(),
            "f".to_owned(),
            dummy_pool(),
            scheduler,
            "".to_owned(),
            false,
            None,
            None,
            std::collections::HashSet::new(),
            None,
        );
        assert_eq!(run.output_sensitivity(), "general");
    }

    /// items.id=710: a run whose attendance nobody states is unattended, so
    /// the spend gate parks it rather than letting it spend beyond an
    /// approved per-run budget. Only the IPC commands a user triggers say
    /// otherwise (commands::execution).
    #[test]
    fn a_new_run_is_unattended_until_a_caller_says_otherwise() {
        let scheduler = Arc::new(ConductorScheduler::new());
        let mut run: FocusRun = FocusRun::new(
            "u".to_owned(),
            "p".to_owned(),
            "f".to_owned(),
            dummy_pool(),
            scheduler,
            "".to_owned(),
            false,
            None,
            None,
            std::collections::HashSet::new(),
            None,
        );
        assert_eq!(
            run.attendance,
            crate::spend::gate::RunAttendance::Unattended
        );
        run.attendance = crate::spend::gate::RunAttendance::Attended;
        assert_eq!(run.attendance, crate::spend::gate::RunAttendance::Attended);
    }

    /// items.id=715: no run streams unless its owner sets the seam, so every
    /// existing caller keeps whole-body calls.
    #[test]
    fn a_new_run_does_not_stream() {
        let scheduler = Arc::new(ConductorScheduler::new());
        let run: FocusRun = FocusRun::new(
            "u".to_owned(),
            "p".to_owned(),
            "f".to_owned(),
            dummy_pool(),
            scheduler,
            "".to_owned(),
            false,
            None,
            None,
            std::collections::HashSet::new(),
            None,
        );
        assert!(run.chat_stream.is_none());
    }

    // -------------------------------------------------------------------------
    // Tier computation (pure logic, no DB)
    // -------------------------------------------------------------------------

    #[test]
    fn floor_clamp_at_tier2() {
        let execution_tier: u8 = 2;
        let focus_privacy_tier: u8 = 1;
        let raw = focus_privacy_tier.min(execution_tier);
        let abstraction = if execution_tier > 1 { raw.max(2) } else { raw };
        assert_eq!(raw, 1);
        assert_eq!(abstraction, 2);
    }

    #[test]
    fn no_floor_clamp_at_tier1() {
        let execution_tier: u8 = 1;
        let focus_privacy_tier: u8 = 1;
        let raw = focus_privacy_tier.min(execution_tier);
        let abstraction = if execution_tier > 1 { raw.max(2) } else { raw };
        assert_eq!(raw, 1);
        assert_eq!(abstraction, 1);
    }

    #[test]
    fn floor_clamp_does_not_raise_already_high_tier() {
        let execution_tier: u8 = 2;
        let focus_privacy_tier: u8 = 2;
        let raw = focus_privacy_tier.min(execution_tier);
        let abstraction = if execution_tier > 1 { raw.max(2) } else { raw };
        assert_eq!(raw, 2);
        assert_eq!(abstraction, 2);
    }

    // items.id=444 (Part 7): floor-clamp trigger re-keyed from
    // execution_tier > 1 to effective_access != LocalOnly, where
    // effective_access folds a step's own external_access_override against
    // the Focus-level focus_external_access ceiling.

    #[test]
    fn effective_access_smoke_test_voice_steps_not_floor_clamped() {
        // writing-assistant.focus: voice_analysis/voice_transform declare
        // routing_tier: 1 -> external_access_override: Some(LocalOnly).
        // Focus max_routing_tier: 2 -> AnonymousRequired.
        // Regardless of the user's focus_settings.max_permitted_tier
        // (AnonymousRequired or Unrestricted), these two steps must NOT have
        // their abstraction floor clamped -- confirms items.id=444's fix on
        // the exact shipping Focus that motivated it (spec Part 7d).
        for focus_max_permitted_tier in [
            ExternalAccess::AnonymousRequired,
            ExternalAccess::Unrestricted,
        ] {
            let focus_external_access =
                focus_max_permitted_tier.min(ExternalAccess::AnonymousRequired);
            let step_override = Some(ExternalAccess::LocalOnly);
            let effective_access = step_override
                .map(|o| o.min(focus_external_access))
                .unwrap_or(focus_external_access);
            assert_eq!(effective_access, ExternalAccess::LocalOnly);

            let focus_privacy_tier: u8 = 1;
            let raw_abstraction = focus_privacy_tier.min(1u8); // execution_tier == 1 (step.routing_tier folds it down)
            let abstraction_tier = if effective_access != ExternalAccess::LocalOnly {
                raw_abstraction.max(2)
            } else {
                raw_abstraction
            };
            assert_eq!(
                abstraction_tier, raw_abstraction,
                "voice step must not be floor-clamped at focus_max_permitted_tier={focus_max_permitted_tier:?}"
            );
        }
    }

    #[test]
    fn effective_access_none_override_inherits_focus_level() {
        // A step with no override (e.g. a handoff step) makes no capability
        // claim of its own -- it inherits focus_external_access unchanged,
        // and the ordinary floor clamp still applies.
        let focus_external_access = ExternalAccess::AnonymousRequired;
        let step_override: Option<ExternalAccess> = None;
        let effective_access = step_override
            .map(|o| o.min(focus_external_access))
            .unwrap_or(focus_external_access);
        assert_eq!(effective_access, focus_external_access);

        let focus_privacy_tier: u8 = 1;
        let raw_abstraction = focus_privacy_tier.min(2u8);
        let abstraction_tier = if effective_access != ExternalAccess::LocalOnly {
            raw_abstraction.max(2)
        } else {
            raw_abstraction
        };
        assert_eq!(abstraction_tier, 2);
    }

    // -------------------------------------------------------------------------
    // execution_tier_ordinal (items.id=537: AnonymousPreferred -> 3, fail closed)
    // -------------------------------------------------------------------------

    #[test]
    fn execution_tier_ordinal_anonymous_preferred_matches_unrestricted() {
        // AnonymousPreferred's provider reach equals Unrestricted's, so both
        // must abstract at the same level -- AbstractionLevel::from_tier only
        // distinguishes tier==2 (Level2) from tier>2 (Level3).
        let anonymous_preferred = execution_tier_ordinal(ExternalAccess::AnonymousPreferred);
        let unrestricted = execution_tier_ordinal(ExternalAccess::Unrestricted);
        assert_eq!(anonymous_preferred, unrestricted);
        assert_eq!(anonymous_preferred, 3);
        assert_eq!(
            crate::conductor::privacy::abstraction::AbstractionLevel::from_tier(
                anonymous_preferred
            ),
            crate::conductor::privacy::abstraction::AbstractionLevel::from_tier(unrestricted),
        );
    }

    #[test]
    fn execution_tier_ordinal_pins_against_external_access_order() {
        // Declaration order is ExternalAccess's derive(Ord) order (tokens.rs).
        // execution_tier_ordinal must be non-decreasing across that order,
        // and must NOT collapse AnonymousRequired into AnonymousPreferred/
        // Unrestricted -- only AnonymousPreferred and Unrestricted may tie.
        let ordered = [
            ExternalAccess::LocalOnly,
            ExternalAccess::AnonymousRequired,
            ExternalAccess::AnonymousPreferred,
            ExternalAccess::Unrestricted,
        ];
        let ordinals: Vec<u8> = ordered
            .iter()
            .copied()
            .map(execution_tier_ordinal)
            .collect();
        assert_eq!(ordinals, vec![1, 2, 3, 3]);
        for pair in ordinals.windows(2) {
            assert!(
                pair[0] <= pair[1],
                "ordinal must be non-decreasing: {ordinals:?}"
            );
        }
    }

    #[test]
    fn gate3_promotion_now_fires_anonymous_required_to_anonymous_preferred() {
        // executor.rs's gate3 look-ahead: `next_tier > execution_tier`.
        // Before items.id=537, AnonymousPreferred ordinal was 2, same as
        // AnonymousRequired, so this transition did not cross-tier-promote.
        let execution_tier = execution_tier_ordinal(ExternalAccess::AnonymousRequired);
        let next_tier = execution_tier_ordinal(ExternalAccess::AnonymousPreferred);
        assert!(
            next_tier > execution_tier,
            "AnonymousRequired -> AnonymousPreferred must now trigger gate3 promotion"
        );
    }

    #[test]
    fn gate3_promotion_no_longer_fires_anonymous_preferred_to_unrestricted() {
        // Reach is equal for these two -- nothing widens, so no promotion.
        // Before items.id=537 this pair DID cross-tier-promote (2 -> 3).
        let execution_tier = execution_tier_ordinal(ExternalAccess::AnonymousPreferred);
        let next_tier = execution_tier_ordinal(ExternalAccess::Unrestricted);
        assert!(
            !(next_tier > execution_tier),
            "AnonymousPreferred -> Unrestricted must no longer trigger gate3 promotion"
        );
    }

    // -------------------------------------------------------------------------
    // apply_entity_fact_provenance_check (decisions.id=546, decisions.id=424,
    // items.id=27)
    // -------------------------------------------------------------------------

    fn run_with_persona(persona_id: &str) -> FocusRun {
        run_with_persona_and_confirmed(persona_id, std::collections::HashSet::new())
    }

    fn run_with_persona_and_confirmed(
        persona_id: &str,
        confirmed_cross_persona_fact_ids: std::collections::HashSet<String>,
    ) -> FocusRun {
        let scheduler = Arc::new(ConductorScheduler::new());
        FocusRun::new(
            "u".to_owned(),
            persona_id.to_owned(),
            "f".to_owned(),
            dummy_pool(),
            scheduler,
            "".to_owned(),
            false,
            None,
            None,
            confirmed_cross_persona_fact_ids,
            None,
        )
    }

    fn make_fact(
        id: &str,
        source_persona_id: &str,
        cross_persona_export: bool,
        origin_persona_id: Option<&str>,
    ) -> crate::conductor::types::EntityFact {
        crate::conductor::types::EntityFact {
            id: id.to_owned(),
            entity_id: None,
            field_name: "gpa".to_owned(),
            field_value: "3.8".to_owned(),
            sensitivity: "personal".to_owned(),
            sensitivity_severity: 2,
            source_persona_id: source_persona_id.to_owned(),
            cross_persona_export,
            origin_persona_id: origin_persona_id.map(|s| s.to_owned()),
            restricted: None,
        }
    }

    #[tokio::test]
    async fn provenance_same_persona_includes_normally() {
        let run = run_with_persona("persona-student");
        let mut track = PersonalTrack::new();
        let fact = make_fact("fact-1", "persona-student", false, None);

        let result = run
            .apply_entity_fact_provenance_check(&mut track, fact)
            .await;

        assert!(result.is_ok());
        assert_eq!(track.entity_facts().len(), 1);
    }

    #[tokio::test]
    async fn provenance_mismatched_persona_no_export_is_hard_block() {
        let run = run_with_persona("persona-work");
        let mut track = PersonalTrack::new();
        // source_persona_id != run persona, cross_persona_export = false —
        // the "should be unreachable" integrity-violation case.
        let fact = make_fact("fact-1", "persona-student", false, None);

        let result = run
            .apply_entity_fact_provenance_check(&mut track, fact)
            .await;

        assert!(result.is_err());
        assert_eq!(track.entity_facts().len(), 0);
        match result.unwrap_err() {
            LifecycleError::ProvenanceIntegrityViolation(msg) => {
                assert!(msg.contains("integrity violation"));
            }
            other => panic!("expected ProvenanceIntegrityViolation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn provenance_cross_persona_export_confirmed_includes() {
        // decisions.id=639: fact.id present in confirmed_cross_persona_fact_ids
        // (the pre-Focus-start IPC confirmation result) — include.
        let mut confirmed = std::collections::HashSet::new();
        confirmed.insert("fact-1".to_owned());
        let run = run_with_persona_and_confirmed("persona-work", confirmed);
        let mut track = PersonalTrack::new();
        let fact = make_fact("fact-1", "persona-student", true, Some("persona-student"));

        let result = run
            .apply_entity_fact_provenance_check(&mut track, fact)
            .await;

        assert!(result.is_ok());
        assert_eq!(track.entity_facts().len(), 1);
        // decisions.id=815: a confirmed/included fact is not an omission —
        // must not show up in the RunStatusPayload.provenance_omissions
        // source either.
        assert_eq!(track.omitted_cross_persona_facts().len(), 0);
    }

    #[tokio::test]
    async fn provenance_cross_persona_export_declined_omits_not_blocks() {
        // decisions.id=639 + Jason (items.id=27 session 2026-07-25): fact.id
        // NOT in confirmed_cross_persona_fact_ids — declined (or never
        // presented). Must OMIT from context, not hard-block the run.
        let run = run_with_persona("persona-work"); // empty confirmed set
        let mut track = PersonalTrack::new();
        let fact = make_fact("fact-1", "persona-student", true, Some("persona-student"));

        let result = run
            .apply_entity_fact_provenance_check(&mut track, fact)
            .await;

        assert!(
            result.is_ok(),
            "declined cross-Persona fact must not error the run"
        );
        assert_eq!(
            track.entity_facts().len(),
            0,
            "declined fact must be omitted, not included"
        );
        // decisions.id=815, items.id=27: the omission must also be recorded
        // on the track, for RunStatusPayload.provenance_omissions to surface
        // it as a live signal (previously only a disclosure_log row).
        let omitted = track.omitted_cross_persona_facts();
        assert_eq!(omitted.len(), 1);
        assert_eq!(omitted[0].field_name, "gpa");
        assert_eq!(omitted[0].sensitivity, "personal");
        assert_eq!(
            omitted[0].origin_persona_id.as_deref(),
            Some("persona-student")
        );
    }

    // items.id=1089: the shape a real exported copy has. It lives in this Persona
    // (source = this Persona) and carries the export mark (personal_001.sql).
    #[tokio::test]
    async fn provenance_exported_copy_in_this_persona_unconfirmed_is_omitted() {
        let run = run_with_persona("persona-work");
        let mut track = PersonalTrack::new();
        let fact = make_fact("fact-1", "persona-work", true, Some("persona-student"));

        run.apply_entity_fact_provenance_check(&mut track, fact)
            .await
            .expect("an omission is not an error");

        assert_eq!(track.entity_facts().len(), 0);
        assert_eq!(track.omitted_cross_persona_facts().len(), 1);
    }

    #[tokio::test]
    async fn provenance_exported_copy_in_this_persona_confirmed_includes() {
        let confirmed = std::collections::HashSet::from(["fact-1".to_owned()]);
        let run = run_with_persona_and_confirmed("persona-work", confirmed);
        let mut track = PersonalTrack::new();
        let fact = make_fact("fact-1", "persona-work", true, Some("persona-student"));

        run.apply_entity_fact_provenance_check(&mut track, fact)
            .await
            .expect("confirmed");

        assert_eq!(track.entity_facts().len(), 1);
        assert_eq!(track.omitted_cross_persona_facts().len(), 0);
    }

    #[tokio::test]
    async fn provenance_cross_persona_export_confirmed_id_only_matches_exact_fact() {
        // A confirmed id for a DIFFERENT fact must not accidentally confirm
        // this one — confirmation is per-fact-id, not persona-wide.
        let mut confirmed = std::collections::HashSet::new();
        confirmed.insert("some-other-fact".to_owned());
        let run = run_with_persona_and_confirmed("persona-work", confirmed);
        let mut track = PersonalTrack::new();
        let fact = make_fact("fact-1", "persona-student", true, Some("persona-student"));

        let result = run
            .apply_entity_fact_provenance_check(&mut track, fact)
            .await;

        assert!(result.is_ok());
        assert_eq!(track.entity_facts().len(), 0);
    }

    #[tokio::test]
    async fn provenance_check_does_not_affect_personal_fields() {
        // The provenance check operates on entity_facts only — must never
        // touch track.fields() (the separate personal_fields store).
        let run = run_with_persona("persona-student");
        let mut track = PersonalTrack::new();
        let fact = make_fact("fact-1", "persona-student", false, None);

        run.apply_entity_fact_provenance_check(&mut track, fact)
            .await
            .unwrap();

        assert_eq!(track.fields().len(), 0);
        assert_eq!(track.entity_facts().len(), 1);
    }

    // -------------------------------------------------------------------------
    // load_group_facts_into_track (items.id=296)
    //
    // KNOWN TEST BOUNDARY: FocusRun.app_handle is concretely typed
    // Option<tauri::AppHandle<tauri::Wry>> (not generic over the runtime),
    // and tauri::test::mock_app() only ever produces an
    // AppHandle<tauri::test::MockRuntime> -- there is no way to construct a
    // real AppHandle<Wry> in a unit test, which is exactly why every other
    // FocusRun test helper in this file (run_with_persona and friends)
    // passes app_handle: None. That is a pre-existing limitation of this
    // test infrastructure, not something introduced here. What IS tested
    // directly here is the graceful no-op when app_handle is None (the
    // state every unit test — including every other test in this file —
    // actually runs FocusRun in). The opted-in/resident-key gating logic
    // itself is covered at the layer below: persistence::
    // group_fact_sources_store's own tests (opt-in CRUD),
    // persistence::group_fact_store's own tests (group.db read), and
    // auth::registry::GroupKeyRegistry's own tests (key_hex_for
    // resident/absent behavior) — load_group_facts_into_track is a thin
    // composition of exactly those three already-tested primitives.
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn load_group_facts_into_track_is_a_noop_without_an_app_handle() {
        let run = run_with_persona("persona-a"); // app_handle: None
        let mut track = PersonalTrack::new();

        let result = run.load_group_facts_into_track(&mut track, "").await;

        assert!(result.is_ok(), "must not error when app_handle is absent");
        assert_eq!(
            track.group_facts().len(),
            0,
            "no group facts can be loaded without an AppHandle to resolve GroupKeyRegistry from"
        );
    }

    // -------------------------------------------------------------------------
    // Disclosure-log write path (items.id=173, "Layer 8") — previously
    // untestable per the KNOWN LIMITATIONS note this genericization removed.
    // FocusRun<TestLogger> injects a TestLogger so the entry shape written
    // by the cross-Persona omission path (above) can be asserted directly,
    // rather than only the omit BEHAVIOUR (track.entity_facts().len()).
    // -------------------------------------------------------------------------

    fn run_with_persona_and_test_logger(
        persona_id: &str,
    ) -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
        let scheduler = Arc::new(ConductorScheduler::new());
        let mut run: FocusRun<crate::conductor::privacy::logger::TestLogger> = FocusRun::new(
            "u".to_owned(),
            persona_id.to_owned(),
            "f".to_owned(),
            dummy_pool(),
            scheduler,
            "".to_owned(),
            false,
            None,
            None,
            std::collections::HashSet::new(),
            None,
        );
        // apply_entity_fact_provenance_check only writes when
        // self.privacy_gateway is Some (see its `if let Some(gateway)`
        // guard) — these fixtures never call initialize() (Phase 3), so the
        // gateway must be constructed directly here, matching initialize()'s
        // own L::for_run(...) call for parity with production wiring.
        use crate::conductor::privacy::logger::DisclosureLoggerForRun;
        use crate::conductor::privacy::PrivacyGateway;
        run.privacy_gateway = Some(PrivacyGateway::new(
            crate::conductor::privacy::logger::TestLogger::for_run("u", persona_id, ""),
        ));
        run
    }

    #[tokio::test]
    async fn provenance_declined_cross_persona_fact_writes_disclosure_log_entry() {
        let run = run_with_persona_and_test_logger("persona-work");
        let mut track = PersonalTrack::new();
        let fact = make_fact("fact-1", "persona-student", true, Some("persona-student"));

        run.apply_entity_fact_provenance_check(&mut track, fact)
            .await
            .unwrap();

        let logger = &run.privacy_gateway.as_ref().unwrap().logger;
        assert_eq!(
            logger.entry_count(),
            1,
            "the decline must produce exactly one disclosure-log entry"
        );
        let entry = &logger.entries()[0];
        assert_eq!(entry.action_id, "initialize");
        // Key format is "entity_id:field_name" (compute_content_hash's own
        // convention, per the surrounding source comment) — NOT the fact's
        // own id. make_fact() gives this fact entity_id=None and
        // field_name="gpa", so the withheld key is ":gpa".
        assert_eq!(
            entry.fields_withheld,
            vec![":gpa".to_owned()],
            "withheld entry must be keyed entity_id:field_name"
        );
    }

    #[tokio::test]
    async fn provenance_confirmed_cross_persona_fact_writes_no_disclosure_log_entry() {
        // The confirmed (included) path does not go through the omission
        // branch at all — only a decline produces a disclosure-log entry
        // here. Confirms the write path is decline-specific, not fired on
        // every provenance check.
        let mut confirmed = std::collections::HashSet::new();
        confirmed.insert("fact-1".to_owned());
        let scheduler = Arc::new(ConductorScheduler::new());
        let mut run: FocusRun<crate::conductor::privacy::logger::TestLogger> = FocusRun::new(
            "u".to_owned(),
            "persona-work".to_owned(),
            "f".to_owned(),
            dummy_pool(),
            scheduler,
            "".to_owned(),
            false,
            None,
            None,
            confirmed,
            None,
        );
        use crate::conductor::privacy::logger::DisclosureLoggerForRun;
        use crate::conductor::privacy::PrivacyGateway;
        run.privacy_gateway = Some(PrivacyGateway::new(
            crate::conductor::privacy::logger::TestLogger::for_run("u", "persona-work", ""),
        ));
        let mut track = PersonalTrack::new();
        let fact = make_fact("fact-1", "persona-student", true, Some("persona-student"));

        run.apply_entity_fact_provenance_check(&mut track, fact)
            .await
            .unwrap();

        let logger = &run.privacy_gateway.as_ref().unwrap().logger;
        assert_eq!(
            logger.entry_count(),
            0,
            "a confirmed (included) fact must not write a disclosure-log entry"
        );
    }

    // -------------------------------------------------------------------------
    // R1 crisis-handling floor -- cloud_frontier boundary and handle_step_failure()
    // (items.id=297). Both are Phase 4 EXECUTE exits that leave a run
    // without ever reaching output() (the pre-existing, already-tested-by-
    // hand crisis-append point), so RunResult.crisis_resource_block must be
    // populated here identically to how output() populates it.
    // -------------------------------------------------------------------------

    const CRISIS_TEST_KEY_HEX: &str =
        "1122334455667788112233445566778811223344556677881122334455667788";

    /// Run a future with QR_DATA_ROOT pointed at a scratch tempdir, matching
    /// document_fork_store.rs's established per-test sandboxing pattern --
    /// write_checkpoint()/write_focus_run_record() do real (non-fatal-on-
    /// error, but real) DB I/O even in these tests, and must never touch a
    /// real user data directory.
    async fn with_temp_data_root<F: std::future::Future>(f: F) -> F::Output {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let result = f.await;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
        result
    }

    /// A FocusDefinition with a single cloud_frontier step -- enough for execute()'s
    /// loop to hit the cloud_frontier boundary on its very first iteration, before
    /// execute_step() (and everything it would otherwise require) ever runs.
    fn single_tier3_step_focus_def() -> FocusDefinition {
        let mut steps_map = IndexMap::new();
        steps_map.insert(
            "step_a".to_owned(),
            RawStep {
                display_name: Some("Step A".to_owned()),
                guide_id: None,
                task_type: Some("general".to_owned()),
                routing_tier: Some(RoutingTierYaml::from(3)),
                requires_user_handoff: None,
                step_type: None,
                output_var: Some("result".to_owned()),
                prompt_template: Some("Hello {user_input}".to_owned()),
                field_requirements: None,
                options_override: None,
                declared_inputs: None,
            },
        );
        let mut raw = minimal_raw();
        raw.max_routing_tier = Some(RoutingTierYaml::from(3));
        raw.steps = Some(steps_map);
        parse_focus_definition(raw).unwrap()
    }

    /// A FocusRun with every field execute()'s own assert!()s require
    /// populated (sealed PersonalTrack, task_track, shared_state, focus_def,
    /// focus_run_id, failure_handler, privacy_gateway) -- everything pure/
    /// in-memory except the DB writes execute() itself triggers, which is
    /// what with_temp_data_root() above is for. app_handle stays None (as
    /// in every other test in this file), so emit_status_with_content() is a
    /// silent no-op here -- these tests assert on the returned RunResult,
    /// not on the push event.
    fn tier3_ready_run(
        crisis_floor_triggered: bool,
    ) -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
        use crate::conductor::privacy::logger::DisclosureLoggerForRun;

        let scheduler = Arc::new(ConductorScheduler::new());
        let mut run: FocusRun<crate::conductor::privacy::logger::TestLogger> = FocusRun::new(
            "u".to_owned(),
            "p".to_owned(),
            "f".to_owned(),
            dummy_pool(),
            scheduler,
            "".to_owned(),
            false,
            Some(CRISIS_TEST_KEY_HEX.to_owned()),
            None,
            std::collections::HashSet::new(),
            None,
        );
        run.focus_run_id = Some(uuid::Uuid::new_v4().to_string());
        run.focus_def = Some(single_tier3_step_focus_def());
        let mut personal_track = PersonalTrack::new();
        personal_track.seal();
        run.personal_track = Some(personal_track);
        run.task_track = Some(TaskTrack::new());
        run.shared_state = Some(SharedStateTrack::new());
        run.failure_handler = Some(FailureHandler::new(ExternalAccess::LocalOnly));
        run.privacy_gateway = Some(PrivacyGateway::new(
            crate::conductor::privacy::logger::TestLogger::for_run("u", "p", ""),
        ));
        run.crisis_floor_triggered = crisis_floor_triggered;
        run
    }

    #[test]
    fn a_step_naming_persona_context_is_found_and_nothing_else_is() {
        let named = [local_step("a", "ctx {persona_context}", None)];
        assert!(steps_name_persona_context(&named));
        let mixed = [
            local_step("a", "plain", None),
            local_step("b", "{user_input} {persona_context}", None),
        ];
        assert!(steps_name_persona_context(&mixed));
        for none in [
            "plain",
            "{persona_context_x}",
            "{{persona_context}",
            "persona_context",
            "{Persona_Context}",
            "",
        ] {
            let steps = [local_step("a", none, None)];
            // A malformed span is not a token: only a real {persona_context} counts.
            assert_eq!(
                steps_name_persona_context(&steps),
                none == "{{persona_context}",
                "{none}"
            );
        }
        assert!(!steps_name_persona_context(&[]));
        // A writer row has no template.
        let w = writer_step("w", "session_clear", None, serde_json::Value::Null, None);
        assert!(!steps_name_persona_context(&[w]));
    }

    /// items.id=922: the persona's memory is assembled only for a Focus that names the
    /// token. With a standing summary in the persona's domain context, a run whose steps
    /// name {persona_context} gets it, and one whose steps do not gets nothing (the
    /// summary is never read). Both call sites go through assemble_persona_context.
    #[tokio::test]
    async fn persona_context_is_assembled_only_when_a_step_names_it() {
        with_temp_data_root(async {
            const MARKER: &str = "ZQ-STANDING-SUMMARY-MARKER";
            let run_with = |steps: Vec<ActionDefinition>| {
                let mut run = tier3_ready_run(false);
                let mut def = single_tier3_step_focus_def();
                def.steps = steps;
                run.focus_def = Some(def);
                run
            };
            let named = run_with(vec![local_step("a", "ctx {persona_context}", None)]);
            crate::persistence::domain_context_store::ensure_domain_context_db(
                &named.user_id,
                &named.persona_id,
                &named.focus_id,
                CRISIS_TEST_KEY_HEX,
            )
            .await
            .unwrap();
            crate::persistence::domain_context_store::test_set_standing_summary(
                &named.user_id,
                &named.persona_id,
                &named.focus_id,
                CRISIS_TEST_KEY_HEX,
                MARKER,
            )
            .await
            .unwrap();

            // Not vacuous: the named run really reads the summary.
            let slice = named.assemble_persona_context().await;
            assert!(slice.contains(MARKER), "named run got: {slice:?}");
            // A Focus that never names the token gets nothing.
            let unnamed = run_with(vec![
                local_step("a", "plain {user_input}", None),
                local_step("b", "{persona_context_extra}", None),
            ]);
            assert_eq!(unnamed.assemble_persona_context().await, "");
            // No definition at all: nothing.
            let mut bare = run_with(vec![]);
            bare.focus_def = None;
            assert_eq!(bare.assemble_persona_context().await, "");

            // The two call sites are the only callers, and the broker is reached only
            // through the guarded function, whose first act is the guard.
            let src = include_str!("lifecycle.rs");
            let prod = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
            assert_eq!(prod.matches("self.assemble_persona_context()").count(), 1);
            assert_eq!(prod.matches("run.assemble_persona_context()").count(), 1);
            assert_eq!(prod.matches("MemoryBroker::new()").count(), 1);
            let body = prod
                .split("async fn assemble_persona_context(&self)")
                .nth(1)
                .unwrap();
            assert!(
                body.find("steps_name_persona_context").unwrap()
                    < body.find("MemoryBroker::new()").unwrap()
            );
        })
        .await;
    }

    fn tiered(id: &str, tier: i32) -> TaskStep {
        let mut s = recorded(id, Some(id), "out");
        s.routing_tier_used = tier;
        s
    }

    /// items.id=922: highest_tier_used is the highest tier a completed step used, 1 for an
    /// empty track, and clamped to 1..=3 (a value out of range cannot leave the scale).
    #[test]
    fn the_highest_tier_used_is_the_max_over_completed_steps() {
        let mut t = TaskTrack::new();
        assert_eq!(highest_tier_used(&t), 1);
        t.add_step(tiered("a", 1));
        assert_eq!(highest_tier_used(&t), 1);
        t.add_step(tiered("b", 2));
        t.add_step(tiered("c", 1));
        assert_eq!(
            highest_tier_used(&t),
            2,
            "a later local step does not lower it"
        );
        t.add_step(tiered("d", 3));
        assert_eq!(highest_tier_used(&t), 3);
        let mut odd = TaskTrack::new();
        odd.add_step(tiered("x", 0));
        assert_eq!(highest_tier_used(&odd), 1);
        odd.add_step(tiered("y", 9));
        assert_eq!(highest_tier_used(&odd), 3);
    }

    /// items.id=908: a saved Writing Assistant draft is checked against the user's
    /// words, and only such a draft: not a reply of another Focus or step, a cut
    /// draft, or one that carries the crisis block. In quick mode the notes are
    /// never shown, so a value that is only in them is still asked about.
    #[tokio::test]
    async fn only_a_whole_writing_assistant_draft_is_checked() {
        use crate::persistence::message_store;
        with_temp_data_root(async {
            let cases = [
                (
                    "writing-assistant",
                    "draft_voice",
                    false,
                    false,
                    None,
                    false,
                ),
                (
                    "writing-assistant",
                    "draft_voice",
                    false,
                    false,
                    Some("quick"),
                    true,
                ),
                (
                    "writing-assistant",
                    "brief_reply",
                    false,
                    false,
                    Some("quick"),
                    false,
                ),
                (
                    "writing-assistant",
                    "draft_voice",
                    true,
                    false,
                    Some("quick"),
                    false,
                ),
                (
                    "writing-assistant",
                    "draft_voice",
                    false,
                    true,
                    Some("quick"),
                    false,
                ),
                ("f", "draft_voice", false, false, Some("quick"), false),
            ];
            for (i, (focus, action, truncated, crisis, mode, asked)) in
                cases.into_iter().enumerate()
            {
                let mut run = tier3_ready_run(crisis);
                let chat = format!("chat-908-{i}");
                run.focus_id = focus.to_owned();
                run.context_key = Some(chat.clone());
                run.launch.mode = mode.map(str::to_owned);
                let mut step = tiered(action, 1);
                step.content = "I paid $45.".to_owned();
                step.truncated = truncated;
                run.task_track.as_mut().unwrap().add_step(step);
                crate::persistence::output_store::test_seed_focus_run(
                    &run.user_id,
                    &run.persona_id,
                    CRISIS_TEST_KEY_HEX,
                    run.focus_run_id.as_deref().unwrap(),
                    "f",
                )
                .await
                .unwrap_or_default();
                let mut conn = crate::persistence::output_store::open_outputs_db(
                    &run.user_id,
                    &run.persona_id,
                    CRISIS_TEST_KEY_HEX,
                )
                .await
                .unwrap();
                crate::persistence::pass_artifact_store::put_artifact(
                    &mut conn,
                    &crate::persistence::pass_artifact_store::ArtifactWrite {
                        context_key: &chat,
                        focus_id: focus,
                        kind: crate::persistence::pass_artifact_store::ArtifactKind::ContentBrief,
                        content: "- Paid $45",
                        written_by_run: "r0",
                        expected_version: None,
                    },
                )
                .await
                .unwrap();
                message_store::save_message(
                    &run.user_id,
                    &run.persona_id,
                    CRISIS_TEST_KEY_HEX,
                    &chat,
                    "user",
                    "Ask them for a repair.",
                    None,
                )
                .await
                .unwrap();
                run.output().await.unwrap();
                let rows = message_store::list_messages(
                    &run.user_id,
                    &run.persona_id,
                    CRISIS_TEST_KEY_HEX,
                    &chat,
                )
                .await
                .unwrap();
                let checks = rows
                    .iter()
                    .filter_map(crate::conductor::fact_check_chat::record_of)
                    .count();
                assert_eq!(checks, usize::from(asked), "case {i}");
            }
        })
        .await;
    }

    /// items.id=922: the output-creation scan logs the tier the run's steps used, not the
    /// Focus ceiling. A run whose ceiling is external but whose steps all went local logs
    /// tier 1; one with an external step logs 2. What the scan blocks is unchanged (a
    /// separate characterization below pins that it does not read the tier).
    #[tokio::test]
    async fn the_output_scan_logs_the_highest_tier_used_not_the_ceiling() {
        with_temp_data_root(async {
            for (steps, expected) in [
                (vec![tiered("a", 1), tiered("b", 1)], 1u8),
                (vec![tiered("a", 1), tiered("b", 2), tiered("c", 1)], 2u8),
            ] {
                let mut run = tier3_ready_run(false);
                run._focus_max_permitted_tier = ExternalAccess::AnonymousRequired;
                for s in steps {
                    run.task_track.as_mut().unwrap().add_step(s);
                }
                crate::persistence::output_store::test_seed_focus_run(
                    &run.user_id,
                    &run.persona_id,
                    CRISIS_TEST_KEY_HEX,
                    run.focus_run_id.as_deref().unwrap(),
                    "f",
                )
                .await
                .expect("test_seed_focus_run must succeed");
                run.output().await.unwrap();
                let writes = run
                    .privacy_gateway
                    .as_ref()
                    .unwrap()
                    .logger
                    .writes
                    .lock()
                    .unwrap()
                    .clone();
                let scan: Vec<_> = writes
                    .iter()
                    .filter(|w| w.action_id == "output-creation")
                    .collect();
                assert_eq!(scan.len(), 1, "{writes:?}");
                assert_eq!(scan[0].execution_tier, expected);
            }
        })
        .await;
    }

    /// items.id=498: a finished chat reply is listed in the Library (it is copied
    /// and exported from there). A chat turn runs execute_full, whose output phase
    /// saves the reply as an ordinary output the Library's default listing returns.
    #[tokio::test]
    async fn a_finished_chat_reply_is_listed_in_the_library() {
        assert!(
            include_str!("../commands/messages.rs").contains("run.execute_full()"),
            "a chat turn runs execute_full"
        );
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            run.task_track.as_mut().unwrap().add_step(recorded(
                "a",
                Some("a"),
                "the reply to the chat turn",
            ));
            let run_id = run.focus_run_id.clone().unwrap();
            crate::persistence::output_store::test_seed_focus_run(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                &run_id,
                "quiet-rabbit-chat",
            )
            .await
            .expect("test_seed_focus_run must succeed");
            run.output().await.unwrap();
            let listed = crate::persistence::output_store::list_outputs(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                None,
                None,
                None,
                // The Library's default source filter.
                Some("qr_generated"),
            )
            .await
            .unwrap();
            assert_eq!(listed.len(), 1, "one reply, one Library entry");
            assert_eq!(
                listed[0].content.as_deref(),
                Some("the reply to the chat turn")
            );
        })
        .await;
    }

    /// items.id=592: the saved output names the model and task type of the step whose
    /// content it is (the last step), not of an earlier step; a last step that called
    /// no model writes no keys (the column's `{}`).
    #[tokio::test]
    async fn the_saved_output_names_the_producer_of_its_last_step() {
        fn produced(id: &str, model: &str, task: &str) -> TaskStep {
            let mut s = recorded(id, Some(id), "out");
            s.producer = Some(crate::conductor::types::StepProducer {
                model_id: model.to_owned(),
                task_type: task.to_owned(),
                provider_id: None,
                instruction_pieces: Vec::new(),
                timing: None,
            });
            s
        }
        // items.id=1078: the record of the pieces, by name and version.
        fn with_pieces(mut s: TaskStep) -> TaskStep {
            if let Some(p) = s.producer.as_mut() {
                p.instruction_pieces = ["core", "write"]
                    .map(|name| crate::conductor::instruction_pieces::PieceRef {
                        name: name.to_owned(),
                        version: 1,
                    })
                    .to_vec();
            }
            s
        }
        // items.id=593: a hosted producer also names its provider.
        fn hosted(id: &str, model: &str, task: &str, provider: &str) -> TaskStep {
            let mut s = produced(id, model, task);
            if let Some(p) = s.producer.as_mut() {
                p.provider_id = Some(provider.to_owned());
            }
            s
        }
        with_temp_data_root(async {
            for (steps, expected) in [
                (
                    vec![
                        produced("a", "model-one", "generate"),
                        produced("b", "model-two", "summarize"),
                    ],
                    serde_json::json!({
                        "producing_model_id": "model-two",
                        "producing_task_type": "summarize",
                    }),
                ),
                (
                    vec![with_pieces(produced("a", "model-one", "generate"))],
                    serde_json::json!({
                        "producing_model_id": "model-one",
                        "producing_task_type": "generate",
                        "instruction_pieces": [
                            {"name": "core", "version": 1},
                            {"name": "write", "version": 1},
                        ],
                    }),
                ),
                (
                    vec![produced("a", "model-one", "generate"), tiered("block", 1)],
                    serde_json::json!({}),
                ),
                (
                    vec![hosted("a", "model-one", "generate", "provider-a")],
                    serde_json::json!({
                        "producing_model_id": "model-one",
                        "producing_provider_id": "provider-a",
                        "producing_task_type": "generate",
                    }),
                ),
            ] {
                let mut run = tier3_ready_run(false);
                for s in steps {
                    run.task_track.as_mut().unwrap().add_step(s);
                }
                let run_id = run.focus_run_id.clone().unwrap();
                crate::persistence::output_store::test_seed_focus_run(
                    &run.user_id,
                    &run.persona_id,
                    CRISIS_TEST_KEY_HEX,
                    &run_id,
                    "f",
                )
                .await
                .expect("test_seed_focus_run must succeed");
                run.output().await.unwrap();
                let mut conn = crate::persistence::output_store::open_outputs_db(
                    &run.user_id,
                    &run.persona_id,
                    CRISIS_TEST_KEY_HEX,
                )
                .await
                .unwrap();
                let meta: String =
                    sqlx::query_scalar("SELECT extra_metadata FROM outputs WHERE focus_run_id = ?")
                        .bind(&run_id)
                        .fetch_one(&mut conn)
                        .await
                        .unwrap();
                let got: serde_json::Value = serde_json::from_str(&meta).unwrap();
                assert_eq!(got, expected);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn tier3_boundary_sets_crisis_resource_block_when_triggered() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(true);
            let result = run
                .execute()
                .await
                .unwrap()
                .expect("a Tier 3 first step must return Some(RunResult), not fall through");
            assert_eq!(result.status, "awaiting_user");
            let block = result
                .crisis_resource_block
                .expect("crisis-flagged Tier 3 pause must carry the resource block");
            assert!(
                block.contains("988"),
                "must be the real crisis resource text, not a placeholder: {block}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn tier3_boundary_omits_crisis_resource_block_when_not_triggered() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            let result = run
                .execute()
                .await
                .unwrap()
                .expect("a Tier 3 first step must return Some(RunResult), not fall through");
            assert_eq!(result.status, "awaiting_user");
            assert!(
                result.crisis_resource_block.is_none(),
                "a non-crisis-flagged run must not get the resource block"
            );
        })
        .await;
    }

    /// items.id=317: the cloud_frontier pause must carry the prior step's real
    /// output as RunResult.output_content -- this is the only place the
    /// draft awaiting Gate3 review (retired per-reply review, items.id=501 slice 3)
    /// ever gets captured, since execute() returns before reaching output()
    /// on this path and output_store is never written to for this run.
    #[tokio::test]
    async fn tier3_boundary_carries_prior_step_output_as_draft_content() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            run.task_track.as_mut().unwrap().add_step(TaskStep {
                action_id: "step_prior".to_owned(),
                output_var: None,
                content: "the draft awaiting gate3 review".to_owned(),
                sensitivity_severity: 1,
                routing_tier_used: 1,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            });
            let result = run
                .execute()
                .await
                .unwrap()
                .expect("a Tier 3 first step must return Some(RunResult), not fall through");
            assert_eq!(result.status, "awaiting_user");
            assert_eq!(
                result.output_content.as_deref(),
                Some("the draft awaiting gate3 review"),
                "output_content must be the prior step's real content, not None"
            );
        })
        .await;
    }

    /// Symmetric to the above: with no prior step (single_tier3_step_focus_def's
    /// cloud_frontier step is the very first step), task_track.last_output() is
    /// legitimately None -- output_content must stay None too, not panic or
    /// substitute a placeholder.
    #[tokio::test]
    async fn tier3_boundary_omits_draft_content_when_no_prior_step_ran() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            let result = run
                .execute()
                .await
                .unwrap()
                .expect("a Tier 3 first step must return Some(RunResult), not fall through");
            assert_eq!(result.status, "awaiting_user");
            assert!(
                result.output_content.is_none(),
                "no prior step ran, so there is no draft to carry"
            );
        })
        .await;
    }

    /// Minimal FocusRun for handle_step_failure() directly -- unlike the
    /// cloud_frontier boundary, handle_step_failure() takes its FailureResult as a
    /// plain parameter rather than deriving it from self.failure_handler /
    /// self.privacy_gateway / a real step, so it needs none of those: just
    /// focus_run_id + key_hex (write_focus_run_record() panics without
    /// either) and the crisis flag under test.
    ///
    /// personal_track/task_track/shared_state ARE required, though (items.id=245):
    /// the awaiting_user branch now calls write_checkpoint(), which unwrap()s
    /// all three -- unlike execute()'s own callers of write_checkpoint(),
    /// which get there only after execute()'s top-level assert!()s already
    /// guarantee these are Some, a test that calls handle_step_failure()
    /// directly bypasses that guarantee and must supply it here instead.
    fn failure_ready_run(crisis_floor_triggered: bool) -> FocusRun {
        let scheduler = Arc::new(ConductorScheduler::new());
        let mut run: FocusRun = FocusRun::new(
            "u".to_owned(),
            "p".to_owned(),
            "f".to_owned(),
            dummy_pool(),
            scheduler,
            "".to_owned(),
            false,
            Some(CRISIS_TEST_KEY_HEX.to_owned()),
            None,
            std::collections::HashSet::new(),
            None,
        );
        run.focus_run_id = Some(uuid::Uuid::new_v4().to_string());
        run.crisis_floor_triggered = crisis_floor_triggered;
        let mut personal_track = PersonalTrack::new();
        personal_track.seal();
        run.personal_track = Some(personal_track);
        run.task_track = Some(TaskTrack::new());
        run.shared_state = Some(SharedStateTrack::new());
        run
    }

    fn stop_failure() -> FailureResult {
        FailureResult {
            action: FailureAction::Stop,
            failure_mode: Some("F1".to_owned()),
            plain_language: "Something went wrong.".to_owned(),
            is_recoverable: false,
            severity: FailureSeverity::Stop,
            action_id: Some("step_a".to_owned()),
            focus_id: Some("f".to_owned()),
            metadata: None,
        }
    }

    fn await_user_failure() -> FailureResult {
        FailureResult {
            action: FailureAction::AwaitFloorConsent,
            failure_mode: Some("F6".to_owned()),
            plain_language: "Needs your input to continue.".to_owned(),
            is_recoverable: true,
            severity: FailureSeverity::Pause,
            action_id: Some("step_a".to_owned()),
            focus_id: Some("f".to_owned()),
            metadata: None,
        }
    }

    #[tokio::test]
    async fn handle_step_failure_stop_branch_sets_crisis_resource_block_when_triggered() {
        with_temp_data_root(async {
            let mut run = failure_ready_run(true);
            let result = run.handle_step_failure(stop_failure()).await.unwrap();
            assert_eq!(result.status, "failed");
            let block = result
                .crisis_resource_block
                .expect("crisis-flagged Stop failure must carry the resource block");
            assert!(block.contains("988"));
        })
        .await;
    }

    #[tokio::test]
    async fn handle_step_failure_await_user_branch_sets_crisis_resource_block_when_triggered() {
        with_temp_data_root(async {
            let mut run = failure_ready_run(true);
            let result = run.handle_step_failure(await_user_failure()).await.unwrap();
            // Round-trips through write_focus_run_record()'s INSERT and
            // get_current_status()'s own SELECT against the same tempdir
            // outputs.db -- confirms this test's fixture is exercising the
            // real DB path, not silently short-circuiting on an error.
            assert_eq!(result.status, "awaiting_user");
            let block = result
                .crisis_resource_block
                .expect("crisis-flagged AwaitFloorConsent pause must carry the resource block");
            assert!(block.contains("988"));
        })
        .await;
    }

    #[tokio::test]
    async fn handle_step_failure_omits_crisis_resource_block_when_not_triggered() {
        with_temp_data_root(async {
            let mut run = failure_ready_run(false);
            let stop_result = run.handle_step_failure(stop_failure()).await.unwrap();
            assert!(stop_result.crisis_resource_block.is_none());

            let mut run2 = failure_ready_run(false);
            let await_result = run2
                .handle_step_failure(await_user_failure())
                .await
                .unwrap();
            assert!(
                await_result.crisis_resource_block.is_none(),
                "neither branch should populate the block for a non-crisis-flagged run"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn handle_step_failure_await_user_branch_checkpoints_the_paused_step() {
        // items.id=245: without this checkpoint, rehydrate_focus_run()'s
        // status=='awaiting_user' branch (which resumes AT the last-checkpointed
        // step) would resume at a stale earlier checkpoint -- or find none at
        // all -- instead of the step that actually paused.
        with_temp_data_root(async {
            let mut run = failure_ready_run(false);
            let focus_run_id = run.focus_run_id.clone().unwrap();

            // Seed the focus_runs row write_checkpoint()'s FK
            // (focus_run_snapshots.focus_run_id REFERENCES focus_runs(id),
            // enforced -- connect_options_encrypted sets foreign_keys(true))
            // requires. In production this row always exists already (AUTHORIZE
            // writes it before EXECUTE ever starts); failure_ready_run() skips
            // AUTHORIZE, so this test must seed it directly instead.
            crate::persistence::output_store::test_seed_focus_run(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                &focus_run_id,
                "f",
            )
            .await
            .expect("test_seed_focus_run must succeed");

            run.handle_step_failure(await_user_failure()).await.unwrap();

            let mut conn = open_outputs_db(&run.user_id, &run.persona_id, CRISIS_TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
            let row =
                sqlx::query("SELECT action_id FROM focus_run_snapshots WHERE focus_run_id = ?")
                    .bind(&focus_run_id)
                    .fetch_optional(&mut conn)
                    .await
                    .expect("snapshot query must succeed");
            let row = row.expect(
                "handle_step_failure's awaiting_user branch must write a checkpoint \
                 for the paused step",
            );
            let action_id: String = row.try_get("action_id").unwrap();
            assert_eq!(
                action_id, "step_a",
                "checkpoint must be keyed to the step that actually paused \
                 (await_user_failure()'s FailureResult.action_id), not some other step"
            );
        })
        .await;
    }

    // -- items.id=1080: which runs may show their words as they arrive --------

    #[test]
    fn only_one_plain_local_generate_step_may_stream() {
        let def = parse_focus_text(include_str!(
            "../../../app/core_artifacts/focuses/quiet-rabbit-chat.focus"
        ))
        .unwrap();
        let step = def.steps[0].clone();
        let local = ExternalAccess::LocalOnly;
        let may = |count, step: &ActionDefinition, bound, access, crisis| {
            local_reply_may_stream(count, step, bound, access, crisis)
        };
        assert_eq!(def.steps.len(), 1);
        assert!(may(1, &step, false, local, false), "the shipped chat step");
        assert!(!may(2, &step, false, local, false), "more steps");
        assert!(!may(1, &step, true, local, false), "bound chat");
        assert!(!may(
            1,
            &step,
            false,
            ExternalAccess::AnonymousRequired,
            false
        ));
        assert!(!may(1, &step, false, local, true), "crisis-flagged");
        let changed = |f: fn(&mut ActionDefinition)| {
            let mut s = step.clone();
            f(&mut s);
            may(1, &s, false, local, false)
        };
        assert!(!changed(|s| s.step_type = StepType::PostProcess));
        assert!(!changed(|s| s.block_stable_id = Some("cb-06".to_owned())));
        assert!(!changed(|s| s.requires_user_handoff = true));
    }

    #[tokio::test]
    async fn the_step_context_keeps_a_local_reply_stream_only_where_it_may_stream() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let user_id = "resume-user";
        let persona_id = "resume-persona";
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        let registry = crate::chat_stream::ChatStreamRegistry::default();
        for (focus, crisis, want) in [
            ("quiet-rabbit-chat", false, true),
            ("quiet-rabbit-chat", true, false),
            ("writing-assistant", false, false),
        ] {
            let mut run: FocusRun = FocusRun::new(
                user_id.to_owned(),
                persona_id.to_owned(),
                focus.to_owned(),
                pool.clone(),
                Arc::new(ConductorScheduler::new()),
                "hello".to_owned(),
                false,
                Some(RESUME_TEST_KEY_HEX.to_owned()),
                None,
                std::collections::HashSet::new(),
                None,
            );
            run.crisis_floor_triggered = crisis;
            run.load().await.expect("load");
            run.chat_stream = Some(registry.register_local_reply(
                user_id,
                "r1",
                &tokio_util::sync::CancellationToken::new(),
                std::time::Instant::now(),
            ));
            let step = run.focus_def.as_ref().unwrap().steps[0].clone();
            let ctx = run.step_context(&step, 0).await;
            assert_eq!(ctx.stream.is_some(), want, "{focus} crisis={crisis}");
        }
        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    // -------------------------------------------------------------------------
    // rehydrate_focus_run / resume_execution (items.id=245, building on the
    // items.id=574 Part 1 foundation: focus_runs.user_input + rehydrate_focus_run()).
    // -------------------------------------------------------------------------

    const RESUME_TEST_KEY_HEX: &str =
        "3344556677889900334455667788990033445566778899003344556677889900";

    /// Real shared.db, migrated, with a persona for "quiet-rabbit-chat" --
    /// rehydrate_focus_run()'s resolve_tier_config() call requires both the
    /// persona and a focus_settings row to exist (same precondition
    /// authorize() has always had). No explicit focus_settings insert here:
    /// create_persona() below already seeds one for "quiet-rabbit-chat" (one of
    /// persona_store::SEEDED_FOCUS_IDS) for every persona it creates.
    /// Mirrors commands::persona's own setup() (persona.rs:519-569).
    /// items.id=903: the four-row shape the Writing Assistant had before its rebuild
    /// (an analysis, a draft, a cb-06 check, a voice step), all local, as its own
    /// composition-authored Focus, so the re-entry test keeps its subject.
    async fn seed_reentry_fixture(pool: &sqlx::SqlitePool) {
        sqlx::query(
            "INSERT INTO focuses
                (focus_id, display_name, description, version, max_routing_tier,
                 output_type, suggest_in_focuses, multi_source_validation,
                 generic_title_template, status, created_at, updated_at)
             VALUES ('reentry-fixture', 'Re-entry Fixture', '', '1.0', 'local_only',
                     'general', '[]', 0, 'Hidden item', 'shipped', 't', 't')",
        )
        .execute(pool)
        .await
        .unwrap();
        let plain = |out: &str, template: &str, step_type: &str| {
            serde_json::json!({"routing_tier": 1, "task_type": "quick_response",
                "step_type": step_type, "output_var": out, "prompt_template": template})
            .to_string()
        };
        let rows = [
            ("voice_analysis", None, plain("voice_analysis_output", "Analyse {user_input}", "generate")),
            ("draft_writing", None, plain("draft_output", "Draft from {voice_analysis_output}", "generate")),
            (
                "quality_check",
                Some("cb-06"),
                serde_json::json!({"input_var": "draft_output", "output_var": "draft_quality_verdict",
                    "criteria": [{"name": "draft_not_empty", "kind": "non_empty"}],
                    "on_fail": "advisory"})
                .to_string(),
            ),
            ("voice_transform", None, plain("final_output", "Refine {draft_output}", "voice_transform")),
        ];
        for (seq, (id, block, custom)) in rows.iter().enumerate() {
            let comp = format!("reentry-fixture:{id}");
            sqlx::query(
                "INSERT INTO focus_block_compositions
                    (id, focus_id, action_id, block_stable_id, sequence_index, created_at, updated_at)
                 VALUES (?, 'reentry-fixture', ?, ?, ?, 't', 't')",
            )
            .bind(&comp)
            .bind(id)
            .bind(block)
            .bind(seq as i64)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO focus_block_customization
                    (id, composition_id, persona_id, customization, created_at, updated_at)
                 VALUES (?, ?, NULL, ?, 't', 't')",
            )
            .bind(format!("{comp}:default"))
            .bind(&comp)
            .bind(custom)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn setup_shared_and_persona_for_resume_test(
        user_id: &str,
        persona_id: &str,
    ) -> sqlx::SqlitePool {
        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migration must succeed in test setup");

        let pool =
            sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .expect("shared.db pool must connect");

        crate::auth::user_store::create_user(
            &pool,
            user_id,
            "Resume Test User",
            "user",
            false,
            &[0u8; crate::auth::kdf::SALT_LEN],
            crate::auth::kdf::DEFAULT_ARGON2_MEMORY_KIB,
            crate::auth::kdf::DEFAULT_ARGON2_ITERATIONS,
            crate::auth::kdf::DEFAULT_ARGON2_PARALLELISM,
            &[0u8; 32],
        )
        .await
        .expect("create_user must succeed in test setup");

        crate::persistence::persona_store::create_persona_anchor_for_test(
            &pool, persona_id, user_id,
        )
        .await
        .expect("create_persona must succeed in test setup");

        pool
    }

    // -------------------------------------------------------------------------
    // items.id=931 stage 3: the bridge against a REAL encrypted personal.db, through
    // rehydrate_focus_run (which calls build_personal_track, and so the provenance
    // check and bridge_personal_facts, exactly as a fresh run does).
    // T2 (provenance), the explicit pass, T9 (resume honours a tightened policy), the
    // unreadable table and the value that fails the validator.
    // -------------------------------------------------------------------------

    const BRIDGE_USER: &str = "bridge-user";
    const BRIDGE_PERSONA: &str = "bridge-persona";

    async fn bridge_fact_row(
        name: &str,
        value: &str,
        entity: Option<&str>,
        source_persona: &str,
        cross: bool,
    ) -> String {
        crate::persistence::personal_store::create_entity_fact_with_provenance(
            BRIDGE_USER,
            BRIDGE_PERSONA,
            RESUME_TEST_KEY_HEX,
            entity,
            name,
            value,
            "personal",
            "interview",
            source_persona,
            cross,
            cross.then_some(source_persona),
            None,
        )
        .await
        .expect("the fact is written")
    }

    async fn bridge_policy(name: &str, word: &str) {
        let mut conn = crate::persistence::personal_store::open_personal_db(
            BRIDGE_USER,
            BRIDGE_PERSONA,
            RESUME_TEST_KEY_HEX,
        )
        .await
        .unwrap();
        crate::persistence::fact_policy_store::set_fact_policy(
            &mut conn,
            name,
            crate::conductor::personal_fact_fields::Tier::Two,
            word,
            "user",
        )
        .await
        .unwrap();
    }

    /// A paused plain-chat run row, rehydrated (twice is fine: the row is not consumed).
    async fn bridge_rehydrate(
        pool: &sqlx::SqlitePool,
        run_id: &str,
        confirmed: std::collections::HashSet<String>,
    ) -> FocusRun {
        rehydrate_focus_run(
            BRIDGE_USER.to_owned(),
            BRIDGE_PERSONA.to_owned(),
            run_id.to_owned(),
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            confirmed,
            None,
        )
        .await
        .expect("rehydrate_focus_run must succeed")
    }

    async fn bridge_setup() -> (sqlx::SqlitePool, String) {
        let pool = setup_shared_and_persona_for_resume_test(BRIDGE_USER, BRIDGE_PERSONA).await;
        let run_id = uuid::Uuid::new_v4().to_string();
        let mut conn = open_outputs_db(BRIDGE_USER, BRIDGE_PERSONA, RESUME_TEST_KEY_HEX)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO focus_runs
             (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
             VALUES (?, 'quiet-rabbit-chat', 'paused', 0, 1, NULL, 'input', ?)",
        )
        .bind(&run_id)
        .bind(now())
        .execute(&mut conn)
        .await
        .unwrap();
        (pool, run_id)
    }

    fn bridged(run: &FocusRun, name: &str) -> Option<crate::conductor::types::PersonalField> {
        run.personal_track
            .as_ref()
            .unwrap()
            .fields()
            .get(name)
            .cloned()
    }

    // -------------------------------------------------------------------------
    // items.id=681 stage 3: the resume staleness check, end to end against a real
    // personal.db and a real checkpoint written by write_checkpoint_for.
    // -------------------------------------------------------------------------

    async fn delete_bridge_fact(name: &str) {
        let mut conn = crate::persistence::personal_store::open_personal_db(
            BRIDGE_USER,
            BRIDGE_PERSONA,
            RESUME_TEST_KEY_HEX,
        )
        .await
        .unwrap();
        sqlx::query("DELETE FROM entity_facts WHERE field_name = ?")
            .bind(name)
            .execute(&mut conn)
            .await
            .unwrap();
    }

    /// Rehydrate the bridge run once (a fresh track holding the current facts),
    /// give it a completed step `draft` whose buffer approved `buffer_fields`, and
    /// write a real checkpoint from it. The manifest is the real one.
    async fn stale_check_checkpoint(pool: &sqlx::SqlitePool, run_id: &str, buffer_fields: &[&str]) {
        use crate::conductor::run_retention::CheckpointPark;
        let mut run = bridge_rehydrate(pool, run_id, std::collections::HashSet::new()).await;
        let mut tt = TaskTrack::new();
        // The completed step is `earlier`; the checkpoint is AT `draft` (the step an
        // awaiting_user or awaiting_schedule resume re-runs, excluded from "used").
        tt.add_step(TaskStep {
            action_id: "earlier".to_owned(),
            output_var: None,
            content: "written under the old value".to_owned(),
            sensitivity_severity: 2,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        run.task_track = Some(tt);
        let mut ss = SharedStateTrack::new();
        ss.write_disclosure_buffer(
            "earlier",
            buffer_fields
                .iter()
                .map(|n| ((*n).to_owned(), "approved".to_owned()))
                .collect(),
        );
        run.shared_state = Some(ss);
        run.write_checkpoint_for("draft", CheckpointPark::AwaitingUser, Utc::now())
            .await
            .unwrap();
    }

    async fn stale_rehydrate(
        pool: &sqlx::SqlitePool,
        run_id: &str,
    ) -> Result<FocusRun, LifecycleError> {
        rehydrate_focus_run(
            BRIDGE_USER.to_owned(),
            BRIDGE_PERSONA.to_owned(),
            run_id.to_owned(),
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
    }

    async fn run_row(run_id: &str) -> (String, Option<String>, i64) {
        let mut conn = open_outputs_db(BRIDGE_USER, BRIDGE_PERSONA, RESUME_TEST_KEY_HEX)
            .await
            .unwrap();
        let r = sqlx::query(
            "SELECT status, user_input,
                    (SELECT COUNT(*) FROM focus_run_snapshots WHERE focus_run_id = ?) AS n
             FROM focus_runs WHERE id = ?",
        )
        .bind(run_id)
        .bind(run_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        (r.get("status"), r.get("user_input"), r.get("n"))
    }

    /// items.id=922 stage 3: a RESUMED run (a real rehydrate_focus_run) scores an external
    /// step exactly as a fresh run does. The floor reads the pass's StoreTokens, and every
    /// pass, fresh or resumed, seeds them in execute() from the Focus's own steps, so
    /// nothing about the floor is restored or lost with the snapshot.
    #[tokio::test]
    async fn a_resumed_run_scores_an_external_step_like_a_fresh_one() {
        with_temp_data_root(async {
            let mut e = local_step("e", "use {tv} {user_input}", None);
            e.routing_tier = ExternalAccess::AnonymousRequired;
            e.declared_inputs = vec!["tv".to_owned(), "user_input".to_owned()];
            let steps = vec![
                writer_step(
                    "ingest",
                    "handoff_ingest",
                    Some("draft_ref"),
                    serde_json::Value::Null,
                    Some(("handoff_pending", "present", None)),
                ),
                local_step("t", "{case_context}", Some("tv")),
                local_step("clean", "plain", Some("clean_out")),
                e,
            ];
            let declared = steps[3].declared_inputs.clone();

            // A fresh run.
            let mut fresh = writer_run(steps.clone(), None, &[]);
            fresh.seed_store_tokens().await.unwrap();

            // A resumed run: a real rehydrate, then the pass's own seeding.
            let (pool, run_id) = bridge_setup().await;
            let mut resumed = bridge_rehydrate(&pool, &run_id, Default::default()).await;
            resumed.focus_def.as_mut().unwrap().steps = steps.clone();
            resumed.seed_store_tokens().await.unwrap();

            for name in [
                "tv",
                "user_input",
                "case_context",
                "handoff_pending",
                "clean_out",
                "unrelated",
            ] {
                assert_eq!(
                    fresh.store_tokens.is_store_backed(name),
                    resumed.store_tokens.is_store_backed(name),
                    "{name}"
                );
            }
            assert!(resumed.store_tokens.user_input_backed);
            assert!(resumed.store_tokens.is_store_backed("tv"));
            assert!(!resumed.store_tokens.is_store_backed("clean_out"));

            let score = |tokens: &crate::conductor::taint::StoreTokens, hosted: bool| {
                let mut step = recorded("e", None, "out");
                crate::conductor::executor::apply_store_backed_floor(
                    &mut step, &declared, tokens, hosted,
                );
                (step.sensitivity_severity, step.personal_flagged)
            };
            assert_eq!(score(&fresh.store_tokens, true), (2, true));
            assert_eq!(
                score(&resumed.store_tokens, true),
                score(&fresh.store_tokens, true)
            );
            assert_eq!(score(&resumed.store_tokens, false), (1, false));

            // Both paths reach execute(), which is where the pass is seeded.
            let src = include_str!("lifecycle.rs");
            let prod = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
            assert_eq!(prod.matches("self.seed_store_tokens().await?").count(), 1);
            let execute = prod
                .split("pub async fn execute(&mut self)")
                .nth(1)
                .and_then(|r| r.split("\n    pub async fn ").next())
                .unwrap();
            assert!(execute.contains("self.seed_store_tokens().await?"));
            let and_finish = prod
                .split("async fn execute_and_finish(")
                .nth(1)
                .and_then(|r| r.split("\n    pub async fn ").next())
                .unwrap();
            assert!(
                and_finish.contains("self.execute()"),
                "resume reaches execute()"
            );
            assert_eq!(
                prod.matches("store_tokens: self.store_tokens.clone()")
                    .count(),
                1,
                "the one StepContext carries the pass's tokens"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_resume_with_an_unchanged_manifest_behaves_as_today() {
        with_temp_data_root(async {
            let (pool, run_id) = bridge_setup().await;
            bridge_fact_row("job_title", "Cook", None, BRIDGE_PERSONA, false).await;
            stale_check_checkpoint(&pool, &run_id, &["job_title"]).await;
            let run = stale_rehydrate(&pool, &run_id).await.expect("resumes");
            assert_eq!(run.task_track.as_ref().unwrap().steps().len(), 1);
            assert_eq!(
                run_row(&run_id).await.0,
                "paused",
                "rehydrate wrote nothing"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_resume_after_a_used_fact_changed_or_was_deleted_is_stale_and_writes_nothing() {
        use crate::conductor::resume_staleness::StaleReason;
        with_temp_data_root(async {
            let (pool, run_id) = bridge_setup().await;
            bridge_fact_row("job_title", "Cook", None, BRIDGE_PERSONA, false).await;
            bridge_fact_row("employer", "Acme", None, BRIDGE_PERSONA, false).await;
            stale_check_checkpoint(&pool, &run_id, &["job_title"]).await;

            // employer changes: no completed step used it, so the run resumes.
            delete_bridge_fact("employer").await;
            bridge_fact_row("employer", "Globex", None, BRIDGE_PERSONA, false).await;
            assert!(stale_rehydrate(&pool, &run_id).await.is_ok());

            // job_title changes: a completed step used it.
            delete_bridge_fact("job_title").await;
            bridge_fact_row("job_title", "Chef", None, BRIDGE_PERSONA, false).await;
            match stale_rehydrate(&pool, &run_id).await {
                Err(LifecycleError::ResumeStale(StaleReason::FieldsChanged { count: 1 })) => {}
                other => panic!("expected ResumeStale, got {:?}", other.map(|_| ())),
            }
            // rehydrate_focus_run changed nothing.
            assert_eq!(
                run_row(&run_id).await,
                ("paused".into(), Some("input".into()), 1)
            );

            // And the same when the fact is deleted outright.
            delete_bridge_fact("job_title").await;
            assert!(matches!(
                stale_rehydrate(&pool, &run_id).await,
                Err(LifecycleError::ResumeStale(_))
            ));
        })
        .await;
    }

    /// An approved field the step does not declare still counts (the plain-chat
    /// `draft` step declares no field_requirements at all).
    #[tokio::test]
    async fn an_approved_but_undeclared_field_makes_the_resume_stale() {
        with_temp_data_root(async {
            let (pool, run_id) = bridge_setup().await;
            bridge_fact_row("industry", "Food", None, BRIDGE_PERSONA, false).await;
            stale_check_checkpoint(&pool, &run_id, &["industry"]).await;
            delete_bridge_fact("industry").await;
            bridge_fact_row("industry", "Retail", None, BRIDGE_PERSONA, false).await;
            assert!(matches!(
                stale_rehydrate(&pool, &run_id).await,
                Err(LifecycleError::ResumeStale(_))
            ));
        })
        .await;
    }

    /// The shared helper cancels only a run that is still parked.
    #[tokio::test]
    async fn the_stale_helper_cancels_a_parked_run_and_leaves_a_running_one_alone() {
        use crate::conductor::resume_staleness::{
            cancel_stale_resume, StaleReason, PERSONAL_CHANGED_WHILE_WAITING,
        };
        with_temp_data_root(async {
            let (pool, run_id) = bridge_setup().await;
            bridge_fact_row("job_title", "Cook", None, BRIDGE_PERSONA, false).await;
            stale_check_checkpoint(&pool, &run_id, &["job_title"]).await;
            let stale = LifecycleError::ResumeStale(StaleReason::FieldsChanged { count: 1 });

            // Not a stale error: nothing happens.
            let other = LifecycleError::NoKey;
            assert!(
                !cancel_stale_resume(
                    &other,
                    BRIDGE_USER,
                    BRIDGE_PERSONA,
                    RESUME_TEST_KEY_HEX,
                    &run_id,
                    None
                )
                .await
            );
            assert_eq!(run_row(&run_id).await.0, "paused");

            // The run resumed meanwhile: left alone.
            let mut conn = open_outputs_db(BRIDGE_USER, BRIDGE_PERSONA, RESUME_TEST_KEY_HEX)
                .await
                .unwrap();
            sqlx::query("UPDATE focus_runs SET status = 'running' WHERE id = ?")
                .bind(&run_id)
                .execute(&mut conn)
                .await
                .unwrap();
            assert!(
                !cancel_stale_resume(
                    &stale,
                    BRIDGE_USER,
                    BRIDGE_PERSONA,
                    RESUME_TEST_KEY_HEX,
                    &run_id,
                    None
                )
                .await
            );
            assert_eq!(
                run_row(&run_id).await,
                ("running".into(), Some("input".into()), 1)
            );

            // Parked again: cancelled with the plain message, nothing left behind.
            sqlx::query("UPDATE focus_runs SET status = 'awaiting_user' WHERE id = ?")
                .bind(&run_id)
                .execute(&mut conn)
                .await
                .unwrap();
            assert!(
                cancel_stale_resume(
                    &stale,
                    BRIDGE_USER,
                    BRIDGE_PERSONA,
                    RESUME_TEST_KEY_HEX,
                    &run_id,
                    None
                )
                .await
            );
            assert_eq!(run_row(&run_id).await, ("cancelled".into(), None, 0));
            let notes: String = sqlx::query_scalar("SELECT notes FROM focus_runs WHERE id = ?")
                .bind(&run_id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert!(notes.contains(PERSONAL_CHANGED_WHILE_WAITING));
        })
        .await;
    }

    /// The scheduled sweep must cancel a stale run too (it would otherwise retry it
    /// every tick), through the same helper.
    #[tokio::test]
    async fn the_scheduled_sweep_cancels_a_stale_run() {
        with_temp_data_root(async {
            let (pool, run_id) = bridge_setup().await;
            bridge_fact_row("job_title", "Cook", None, BRIDGE_PERSONA, false).await;
            stale_check_checkpoint(&pool, &run_id, &["job_title"]).await;
            delete_bridge_fact("job_title").await;
            // A parked-on-a-schedule run whose time has come.
            let mut conn = open_outputs_db(BRIDGE_USER, BRIDGE_PERSONA, RESUME_TEST_KEY_HEX)
                .await
                .unwrap();
            sqlx::query("UPDATE focus_runs SET status = 'awaiting_schedule' WHERE id = ?")
                .bind(&run_id)
                .execute(&mut conn)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO focus_run_steps
                 (id, focus_run_id, action_id, attempt, sequence_index, status, scheduled_for,
                  created_at, updated_at)
                 VALUES ('s1', ?, 'draft', 1, 0, 'pending', '2020-01-01T00:00:00+00:00', ?, ?)",
            )
            .bind(&run_id)
            .bind(now())
            .bind(now())
            .execute(&mut conn)
            .await
            .unwrap();
            drop(conn);

            let mut data_key = [0u8; crate::auth::kdf::MASTER_KEY_LEN];
            for (i, b) in data_key.iter_mut().enumerate() {
                *b = u8::from_str_radix(&RESUME_TEST_KEY_HEX[i * 2..i * 2 + 2], 16).unwrap();
            }
            let registry = crate::auth::registry::KeyRegistry::default();
            registry
                .replace(crate::auth::registry::UnlockedKey {
                    user_id: BRIDGE_USER.to_owned(),
                    data_key,
                    key_epoch: 1,
                    sharing_private_key: [0u8; 32],
                    unlocked_at: now(),
                })
                .await;
            crate::conductor::scheduled_sweep::run_periodic_sweep(
                &pool,
                &registry,
                &Arc::new(ConductorScheduler::new()),
                None,
            )
            .await;
            assert_eq!(run_row(&run_id).await, ("cancelled".into(), None, 0));
        })
        .await;
    }

    /// The three resume paths call the one helper (and nothing else cancels a stale run).
    #[test]
    fn every_resume_path_calls_the_one_stale_helper() {
        let exec = include_str!("../commands/execution.rs");
        assert_eq!(exec.matches("cancel_stale_resume(").count(), 2);
        let sweep = include_str!("scheduled_sweep.rs");
        assert_eq!(sweep.matches("cancel_stale_resume(").count(), 1);
        let code = include_str!("lifecycle.rs")
            .split("#[cfg(test)]\nmod tests {")
            .next()
            .unwrap();
        assert!(
            !code.contains("cancel_parked_run("),
            "rehydrate_focus_run writes nothing"
        );
        assert_eq!(code.matches("resume_staleness::check(").count(), 1);
    }

    /// T2: only same-Persona (or confirmed cross-Persona, as not_permitted), catalogued,
    /// singleton facts reach PersonalTrack.fields.
    #[tokio::test]
    async fn t2_only_catalogued_singleton_facts_that_passed_provenance_are_bridged() {
        use crate::conductor::personal_fact_bridge::BRIDGE_SOURCE_ID;
        with_temp_data_root(async {
            let (pool, run_id) = bridge_setup().await;
            let entity = crate::persistence::entity_store::create_entity(
                BRIDGE_USER,
                BRIDGE_PERSONA,
                RESUME_TEST_KEY_HEX,
                "person",
                "Contact",
                &[],
                None,
                None,
            )
            .await
            .unwrap();
            bridge_fact_row("job_title", "Staff Engineer", None, BRIDGE_PERSONA, false).await;
            let confirmed_id =
                bridge_fact_row("employer", "Acme Robotics", None, "other-persona", true).await;
            // Cross-Persona and NOT confirmed: the provenance check omits it.
            bridge_fact_row("industry", "Logistics", None, "other-persona", true).await;
            // Entity-scoped and uncatalogued: not bridged.
            bridge_fact_row(
                "location_city",
                "Portland",
                Some(entity.as_str()),
                BRIDGE_PERSONA,
                false,
            )
            .await;
            bridge_fact_row("gpa", "3.8", None, BRIDGE_PERSONA, false).await;
            bridge_policy("job_title", "pass").await;
            bridge_policy("employer", "pass").await;

            let mut confirmed = std::collections::HashSet::new();
            confirmed.insert(confirmed_id);
            let run = bridge_rehydrate(&pool, &run_id, confirmed).await;
            let fields = run.personal_track.as_ref().unwrap().fields();
            let mut names: Vec<_> = fields.keys().cloned().collect();
            names.sort();
            assert_eq!(names, ["employer", "job_title"]);
            assert!(fields.values().all(|f| f.source_id == BRIDGE_SOURCE_ID));
            let job = bridged(&run, "job_title").unwrap();
            assert_eq!(
                (
                    job.abstraction_tier2.as_str(),
                    job.abstraction_tier3.as_str()
                ),
                ("pass", "omit")
            );
            // A confirmed cross-Persona fact is in the track but closed to external steps
            // even though the user holds a pass row for its name.
            let emp = bridged(&run, "employer").unwrap();
            assert_eq!(emp.abstraction_tier2, "not_permitted");
            assert_eq!(emp.abstraction_tier3, "not_permitted");
        })
        .await;
    }

    /// The default is omit at both tiers, an explicit pass is pass at tier 2 only, and
    /// the stored sensitivity is the catalogue's (personal).
    #[tokio::test]
    async fn an_explicit_pass_is_pass_and_everything_else_defaults_to_omit() {
        with_temp_data_root(async {
            let (pool, run_id) = bridge_setup().await;
            bridge_fact_row("job_title", "Staff Engineer", None, BRIDGE_PERSONA, false).await;
            bridge_fact_row("industry", "Logistics", None, BRIDGE_PERSONA, false).await;
            bridge_policy("job_title", "pass").await;
            let run = bridge_rehydrate(&pool, &run_id, Default::default()).await;
            let job = bridged(&run, "job_title").unwrap();
            assert_eq!(job.abstraction_tier2, "pass");
            assert_eq!(job.abstraction_tier3, "omit");
            assert_eq!(job.sensitivity, "personal");
            let ind = bridged(&run, "industry").unwrap();
            assert_eq!(ind.abstraction_tier2, "omit");
            assert_eq!(ind.abstraction_tier3, "omit");
        })
        .await;
    }

    /// T9: a resumed run builds its track again, so a policy tightened while the run was
    /// parked is honoured; an explicit pass survives a NEW value of the same field.
    #[tokio::test]
    async fn t9_a_resumed_run_honours_a_tightened_policy_and_a_pass_survives_a_new_value() {
        with_temp_data_root(async {
            let (pool, run_id) = bridge_setup().await;
            bridge_fact_row("job_title", "Staff Engineer", None, BRIDGE_PERSONA, false).await;
            bridge_policy("job_title", "pass").await;
            let first = bridge_rehydrate(&pool, &run_id, Default::default()).await;
            assert_eq!(
                bridged(&first, "job_title").unwrap().abstraction_tier2,
                "pass"
            );

            // A new value (the old row is superseded): the pass still applies.
            bridge_fact_row(
                "job_title",
                "Principal Engineer",
                None,
                BRIDGE_PERSONA,
                false,
            )
            .await;
            let second = bridge_rehydrate(&pool, &run_id, Default::default()).await;
            let job = bridged(&second, "job_title").unwrap();
            assert_eq!(job.field_value, "Principal Engineer");
            assert_eq!(job.abstraction_tier2, "pass");

            // The user tightens the policy while the run is parked.
            bridge_policy("job_title", "omit").await;
            let third = bridge_rehydrate(&pool, &run_id, Default::default()).await;
            assert_eq!(
                bridged(&third, "job_title").unwrap().abstraction_tier2,
                "omit"
            );
        })
        .await;
    }

    /// items.id=960 (handoff 696 point e): a run parked with a completed step that used
    /// the field, then resumed after the user LOOSENED the choice, builds its track
    /// again and carries the new words. A policy is not in the checkpoint manifest, so
    /// the resume is not stale. The executor's re-read before a hosted step takes the
    /// stricter of this snapshot and the table, which are then equal.
    #[tokio::test]
    async fn a_parked_run_resumed_after_a_loosening_takes_the_new_choice() {
        with_temp_data_root(async {
            let (pool, run_id) = bridge_setup().await;
            bridge_fact_row("job_title", "Staff Engineer", None, BRIDGE_PERSONA, false).await;
            bridge_policy("job_title", "omit").await;
            // Parks at `draft` after `earlier` used job_title under Keep back.
            stale_check_checkpoint(&pool, &run_id, &["job_title"]).await;
            {
                let mut conn = crate::persistence::personal_store::open_personal_db(
                    BRIDGE_USER,
                    BRIDGE_PERSONA,
                    RESUME_TEST_KEY_HEX,
                )
                .await
                .unwrap();
                for (tier, word) in [
                    (crate::conductor::personal_fact_fields::Tier::Two, "pass"),
                    (
                        crate::conductor::personal_fact_fields::Tier::Three,
                        "summarize",
                    ),
                ] {
                    crate::persistence::fact_policy_store::set_fact_policy(
                        &mut conn,
                        "job_title",
                        tier,
                        word,
                        "user",
                    )
                    .await
                    .unwrap();
                }
            }
            let resumed = bridge_rehydrate(&pool, &run_id, Default::default()).await;
            let job = bridged(&resumed, "job_title").unwrap();
            assert_eq!(
                (
                    job.abstraction_tier2.as_str(),
                    job.abstraction_tier3.as_str()
                ),
                ("pass", "summarize")
            );
        })
        .await;
    }

    /// A policy table that cannot be read gives omit for every bridged field (the run is
    /// not failed), and a value that fails the field validator keeps its CLEANED text in
    /// PersonalTrack.fields (Gate 2, the voice scan and sensitivity still read it, which
    /// can only widen protection) but is not_permitted at both tiers, so Gate 1 never
    /// releases it.
    #[tokio::test]
    async fn an_unreadable_policy_table_is_omit_and_an_invalid_value_is_kept_but_closed() {
        with_temp_data_root(async {
            let (pool, run_id) = bridge_setup().await;
            bridge_fact_row("job_title", "Staff Engineer", None, BRIDGE_PERSONA, false).await;
            let long = format!("{{x}}{}", "y".repeat(500));
            bridge_fact_row("employer", &long, None, BRIDGE_PERSONA, false).await;
            bridge_policy("job_title", "pass").await;
            {
                let mut conn = crate::persistence::personal_store::open_personal_db(
                    BRIDGE_USER,
                    BRIDGE_PERSONA,
                    RESUME_TEST_KEY_HEX,
                )
                .await
                .unwrap();
                sqlx::query("DROP TABLE fact_disclosure_policy")
                    .execute(&mut conn)
                    .await
                    .unwrap();
            }
            let run = bridge_rehydrate(&pool, &run_id, Default::default()).await;
            let job = bridged(&run, "job_title").unwrap();
            assert_eq!(job.abstraction_tier2, "omit");
            assert_eq!(job.abstraction_tier3, "omit");
            let emp = bridged(&run, "employer").unwrap();
            assert_eq!(emp.abstraction_tier2, "not_permitted");
            assert_eq!(emp.abstraction_tier3, "not_permitted");
            assert!(
                emp.field_value.starts_with("(x)yyy"),
                "cleaned, not blanked"
            );
            assert!(!emp.field_value.contains(['{', '}']));
        })
        .await;
    }

    // -------------------------------------------------------------------------
    // items.id=735 (decisions.id=883): Gate 2 flags on the TaskStep travel to
    // the step-completion status and through checkpoint and resume.
    // -------------------------------------------------------------------------

    /// G1-2: a pass with a cut reply does not replace or extend the working draft, and
    /// the mark survives a checkpoint (a snapshot without it reads as not cut).
    #[test]
    fn a_cut_reply_keeps_the_draft_and_its_mark_survives_a_checkpoint() {
        let op = |kind: store_op::Op, target: Option<&str>| store_op::StoreOp {
            op: kind,
            target: target.map(str::to_owned),
            args: vec![(store_op::Slot::Value, "final_text".to_owned())],
        };
        let mut step = flagged_step(1, false);
        let mut track = TaskTrack::new();
        track.add_step(step.clone());
        let put = op(store_op::Op::ArtifactPut, Some("working_draft"));
        let report = op(store_op::Op::ArtifactPut, Some("validation_report"));
        let append = op(store_op::Op::ArtifactAppend, Some("working_draft"));
        assert!(cut_reply_keeps_the_draft(&put, &track));
        step.truncated = true;
        track.add_step(step);
        assert!(!cut_reply_keeps_the_draft(&put, &track));
        assert!(!cut_reply_keeps_the_draft(&append, &track));
        assert!(
            cut_reply_keeps_the_draft(&report, &track),
            "other writes go ahead"
        );

        let back = deserialize_task_track(
            r#"{"steps":[{"action_id":"a","output_var":"x","content":"c","sensitivity_severity":1,
             "routing_tier_used":1,"personal_flagged":false,"audit_unavailable":false,"truncated":true},
             {"action_id":"b","output_var":"y","content":"c","sensitivity_severity":1,
             "routing_tier_used":1,"personal_flagged":false,"audit_unavailable":false}]}"#,
        )
        .unwrap();
        assert!(back.steps()[0].truncated && !back.steps()[1].truncated);
    }

    fn flagged_step(severity: i32, audit_unavailable: bool) -> TaskStep {
        TaskStep {
            action_id: "draft".to_owned(),
            output_var: Some("draft_output".to_owned()),
            content: "Reply that echoed a withheld value".to_owned(),
            sensitivity_severity: severity,
            routing_tier_used: 2,
            personal_flagged: true,
            audit_unavailable,
            truncated: false,
            producer: None,
        }
    }

    #[test]
    fn an_old_checkpoint_without_the_gate_2_fields_deserializes_with_both_false() {
        let json = r#"{"steps":[{"action_id":"s1","output_var":"o","content":"c",
            "sensitivity_severity":3,"routing_tier_used":2}],"sensitivity_ceiling":3}"#;
        let track = deserialize_task_track(json).unwrap();
        let step = &track.steps()[0];
        assert!(!step.personal_flagged && !step.audit_unavailable);
        assert_eq!(track.sensitivity_ceiling(), 3);
    }

    #[test]
    fn replaying_flagged_steps_restores_the_flags_and_the_raised_ceiling() {
        let json = r#"{"steps":[
            {"action_id":"s1","output_var":"a","content":"c1","sensitivity_severity":1,
             "routing_tier_used":2,"personal_flagged":false,"audit_unavailable":false},
            {"action_id":"s2","output_var":"b","content":"c2","sensitivity_severity":4,
             "routing_tier_used":2,"personal_flagged":true,"audit_unavailable":true}
          ],"sensitivity_ceiling":4}"#;
        let track = deserialize_task_track(json).unwrap();
        assert!(!track.steps()[0].personal_flagged);
        assert!(track.steps()[1].personal_flagged && track.steps()[1].audit_unavailable);
        assert_eq!(track.sensitivity_ceiling(), 4);
    }

    #[test]
    fn the_step_completion_status_carries_the_flags_only_for_a_flagged_step() {
        let mut run = failure_ready_run(false);
        // A clean step: both absent.
        run.task_track.as_mut().unwrap().add_step(TaskStep {
            personal_flagged: false,
            ..flagged_step(1, false)
        });
        let flags = run.last_step_reply_flags();
        assert_eq!(flags, None);
        let p = run.build_status_payload("running", Some("Draft"), Some("c"), None, flags, None);
        assert_eq!((p.personal_flagged, p.audit_unavailable), (None, None));

        // A flagged step with the audit entry written.
        run.task_track
            .as_mut()
            .unwrap()
            .add_step(flagged_step(3, false));
        let flags = run.last_step_reply_flags();
        assert_eq!(flags, Some(false));
        let p = run.build_status_payload("running", Some("Draft"), Some("c"), None, flags, None);
        assert_eq!(
            (p.personal_flagged, p.audit_unavailable),
            (Some(true), None)
        );

        // A flagged step whose audit entry could not be written.
        run.task_track
            .as_mut()
            .unwrap()
            .add_step(flagged_step(3, true));
        let flags = run.last_step_reply_flags();
        let p = run.build_status_payload("running", Some("Draft"), Some("c"), None, flags, None);
        assert_eq!(
            (p.personal_flagged, p.audit_unavailable),
            (Some(true), Some(true))
        );
        assert_eq!(p.step_content.as_deref(), Some("c"));
    }

    #[test]
    fn failed_and_awaiting_user_statuses_never_carry_the_flags() {
        let mut run = failure_ready_run(false);
        run.task_track
            .as_mut()
            .unwrap()
            .add_step(flagged_step(4, true));
        // emit_status_with_content (the failed / awaiting_user / draft path)
        // passes no flags whatever the last step recorded.
        for status in ["failed", "awaiting_user", "awaiting_feedback"] {
            let p = run.build_status_payload(status, None, None, None, None, None);
            assert_eq!((p.personal_flagged, p.audit_unavailable), (None, None));
        }
    }

    #[tokio::test]
    async fn resume_replays_the_gate_2_flags_and_the_raised_ceiling() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "flag-resume-user";
        let persona_id = "flag-resume-persona";
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        let focus_run_id = uuid::Uuid::new_v4().to_string();
        {
            let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
                 VALUES (?, 'quiet-rabbit-chat', 'paused', 0, 1, NULL, ?, ?)",
            )
            .bind(&focus_run_id)
            .bind("input")
            .bind(now())
            .execute(&mut conn)
            .await
            .unwrap();
        }
        {
            let scheduler = Arc::new(ConductorScheduler::new());
            let mut seed_run: FocusRun = FocusRun::new(
                user_id.to_owned(),
                persona_id.to_owned(),
                "quiet-rabbit-chat".to_owned(),
                pool.clone(),
                scheduler,
                "input".to_owned(),
                false,
                Some(RESUME_TEST_KEY_HEX.to_owned()),
                None,
                std::collections::HashSet::new(),
                None,
            );
            seed_run.focus_run_id = Some(focus_run_id.clone());
            let mut personal_track = PersonalTrack::new();
            personal_track.seal();
            seed_run.personal_track = Some(personal_track);
            let mut task_track = TaskTrack::new();
            task_track.add_step(flagged_step(4, true));
            seed_run.task_track = Some(task_track);
            seed_run.shared_state = Some(SharedStateTrack::new());
            seed_run.write_checkpoint("draft").await.unwrap();
        }

        let run: FocusRun = rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            focus_run_id.clone(),
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("rehydrate_focus_run must succeed");

        let track = run.task_track.as_ref().unwrap();
        let step = &track.steps()[0];
        assert!(step.personal_flagged && step.audit_unavailable);
        assert_eq!(step.sensitivity_severity, 4);
        assert_eq!(track.sensitivity_ceiling(), 4);
        assert_eq!(run.last_step_reply_flags(), Some(true));

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    // -------------------------------------------------------------------------
    // items.id=716: a rehydrated api-chat run goes back to its bound destination
    // -------------------------------------------------------------------------

    /// Seeds a paused api-chat run (focus_runs row in outputs.db) and returns
    /// its id. The Persona's api-chat settings row is made at the given ceiling.
    async fn seed_paused_api_chat_run(
        pool: &sqlx::SqlitePool,
        user_id: &str,
        persona_id: &str,
    ) -> String {
        crate::persistence::focus_settings_store::ensure_focus_settings_default(
            pool,
            persona_id,
            crate::api_chat::API_CHAT_FOCUS_ID,
            ExternalAccess::Unrestricted,
        )
        .await
        .expect("api-chat settings row");
        let run_id = uuid::Uuid::new_v4().to_string();
        let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
            .await
            .expect("open_outputs_db");
        sqlx::query(
            "INSERT INTO focus_runs
             (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
             VALUES (?, 'api-chat', 'awaiting_user', 0, 0, NULL, 'User: hi', ?)",
        )
        .bind(&run_id)
        .bind(now())
        .execute(&mut conn)
        .await
        .expect("seed focus_runs");
        run_id
    }

    async fn rehydrate_api_chat(
        pool: &sqlx::SqlitePool,
        user_id: &str,
        persona_id: &str,
        run_id: &str,
    ) -> Result<FocusRun, LifecycleError> {
        rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            run_id.to_owned(),
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn a_rehydrated_api_chat_run_re_derives_its_binding_through_the_reply_message() {
        use crate::persistence::chat_binding_store::{create_binding, ChatKind};
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let (user_id, persona_id) = ("bind-user", "bind-persona");
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        let key = RESUME_TEST_KEY_HEX;

        // 1. A run whose conversation is bound: the destination comes back,
        // and it is the BINDING, not a preference (none exists here).
        let run_id = seed_paused_api_chat_run(&pool, user_id, persona_id).await;
        create_binding(
            user_id,
            persona_id,
            key,
            "chat-bound",
            ChatKind::Api,
            "prov-bound",
            "model-bound",
        )
        .await
        .unwrap();
        crate::persistence::message_store::save_message(
            user_id,
            persona_id,
            key,
            "chat-bound",
            "assistant",
            "",
            Some(&run_id),
        )
        .await
        .unwrap();
        let run = rehydrate_api_chat(&pool, user_id, persona_id, &run_id)
            .await
            .expect("a bound run rehydrates");
        assert_eq!(
            run.chat_binding,
            Some(crate::api_chat::BoundDestination {
                provider_id: "prov-bound".to_owned(),
                model_id: "model-bound".to_owned(),
            })
        );
        assert!(
            run.chat_stream.is_none(),
            "a resumed run has no stream, as documented"
        );

        // 2. The reply message exists but its conversation has no binding.
        let run_id = seed_paused_api_chat_run(&pool, user_id, persona_id).await;
        crate::persistence::message_store::save_message(
            user_id,
            persona_id,
            key,
            "chat-unbound",
            "assistant",
            "",
            Some(&run_id),
        )
        .await
        .unwrap();
        let err = rehydrate_api_chat(&pool, user_id, persona_id, &run_id)
            .await
            .err()
            .expect("no binding means the run does not continue");
        assert!(
            err.to_string().contains("api_chat.binding_missing"),
            "{err}"
        );

        // 3. The conversation is bound, but as a QR chat: not an API destination.
        let run_id = seed_paused_api_chat_run(&pool, user_id, persona_id).await;
        create_binding(
            user_id,
            persona_id,
            key,
            "chat-qr-kind",
            ChatKind::Qr,
            "prov-bound",
            "model-bound",
        )
        .await
        .unwrap();
        crate::persistence::message_store::save_message(
            user_id,
            persona_id,
            key,
            "chat-qr-kind",
            "assistant",
            "",
            Some(&run_id),
        )
        .await
        .unwrap();
        let err = rehydrate_api_chat(&pool, user_id, persona_id, &run_id)
            .await
            .err()
            .expect("a QR-kind binding is not an API destination");
        assert!(
            err.to_string().contains("api_chat.binding_missing"),
            "{err}"
        );

        // 4. The run has no reply message at all.
        let run_id = seed_paused_api_chat_run(&pool, user_id, persona_id).await;
        let err = rehydrate_api_chat(&pool, user_id, persona_id, &run_id)
            .await
            .err()
            .expect("no reply message means no binding to find");
        assert!(
            err.to_string().contains("api_chat.binding_missing"),
            "{err}"
        );

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    /// items.id=681 stage 1: build a FocusRun with a sealed track, a step and an
    /// empty shared state, bound to a seeded focus_runs row, so write_checkpoint_for
    /// can run for real. Caller holds ENV_MUTEX and has set QR_DATA_ROOT.
    async fn run_ready_to_checkpoint(user_id: &str, persona_id: &str) -> (FocusRun, String) {
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        let focus_run_id = uuid::Uuid::new_v4().to_string();
        let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
            .await
            .expect("open_outputs_db must succeed");
        sqlx::query(
            "INSERT INTO focus_runs
             (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
             VALUES (?, 'quiet-rabbit-chat', 'awaiting_user', 0, 1, NULL, 'x', ?)",
        )
        .bind(&focus_run_id)
        .bind(now())
        .execute(&mut conn)
        .await
        .expect("seed focus_runs insert must succeed");
        let mut run: FocusRun = FocusRun::new(
            user_id.to_owned(),
            persona_id.to_owned(),
            "quiet-rabbit-chat".to_owned(),
            pool,
            Arc::new(ConductorScheduler::new()),
            "x".to_owned(),
            false,
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            None,
            std::collections::HashSet::new(),
            None,
        );
        run.focus_run_id = Some(focus_run_id.clone());
        let mut personal_track = PersonalTrack::new();
        personal_track.seal();
        run.personal_track = Some(personal_track);
        run.task_track = Some(TaskTrack::new());
        run.shared_state = Some(SharedStateTrack::new());
        (run, focus_run_id)
    }

    async fn purge_afters(user_id: &str, persona_id: &str, run_id: &str) -> Vec<Option<String>> {
        let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
            .await
            .unwrap();
        sqlx::query_scalar(
            "SELECT purge_after FROM focus_run_snapshots WHERE focus_run_id = ? ORDER BY created_at",
        )
        .bind(run_id)
        .fetch_all(&mut conn)
        .await
        .unwrap()
    }

    /// items.id=681: purge_after is written for each parked state, none for a
    /// periodic checkpoint, and each new awaiting_user checkpoint carries a later one.
    #[tokio::test]
    async fn checkpoints_write_purge_after_for_each_parked_state() {
        use crate::conductor::run_retention::CheckpointPark;
        use chrono::TimeZone;
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let (user_id, persona_id) = ("ret-user", "ret-persona");
        let (run, run_id) = run_ready_to_checkpoint(user_id, persona_id).await;

        let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 8, 0, 0).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 11, 5, 8, 0, 0).unwrap();
        let sched = Utc.with_ymd_and_hms(2027, 2, 1, 9, 0, 0).unwrap();
        run.write_checkpoint_for("a", CheckpointPark::Running, t0 - Duration::days(1))
            .await
            .unwrap();
        run.write_checkpoint_for("a", CheckpointPark::AwaitingUser, t0)
            .await
            .unwrap();
        run.write_checkpoint_for("a", CheckpointPark::AwaitingUser, t1)
            .await
            .unwrap();
        run.write_checkpoint_for(
            "a",
            CheckpointPark::AwaitingSchedule(sched),
            t1 + Duration::days(1),
        )
        .await
        .unwrap();

        let got = purge_afters(user_id, persona_id, &run_id).await;
        assert_eq!(
            got,
            vec![
                None,
                Some("2026-12-01T08:00:00Z".to_owned()),
                Some("2026-12-05T08:00:00Z".to_owned()),
                Some("2027-03-03T09:00:00Z".to_owned()),
            ]
        );
        // The unparameterised writer is the periodic one.
        run.write_checkpoint("a").await.unwrap();
        let got = purge_afters(user_id, persona_id, &run_id).await;
        assert_eq!(got.len(), 5);
        assert!(got.iter().filter(|p| p.is_none()).count() == 2);

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    /// items.id=681: every site that parks a run passes its park kind; the only
    /// production caller of the plain write_checkpoint is the periodic one.
    #[test]
    fn every_parking_site_writes_its_park_kind() {
        let src = include_str!("lifecycle.rs");
        let code = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let live: String = code
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(live.matches("CheckpointPark::AwaitingUser,").count(), 3);
        assert_eq!(
            live.matches("CheckpointPark::AwaitingSchedule(scheduled_for)")
                .count(),
            1
        );
        assert_eq!(
            live.matches("self.write_checkpoint(").count(),
            1,
            "only the periodic checkpoint uses the plain writer"
        );
        assert_eq!(live.matches("CheckpointPark::Running").count(), 1);
    }

    /// End-to-end (minus the model call) proof that a paused plain-chat run
    /// survives a rehydrate: real shared.db + real quiet-rabbit-chat.focus (the
    /// shipped artifact, one step: "draft") + a real checkpoint written via
    /// write_checkpoint() itself (production code, not hand-crafted JSON) +
    /// a hand-seeded focus_runs row standing in for AUTHORIZE (which never
    /// ran in this test, same as failure_ready_run()'s reasoning above).
    #[tokio::test]
    async fn rehydrate_focus_run_restores_a_paused_runs_checkpoint_and_user_input() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "resume-user";
        let persona_id = "resume-persona";
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        let focus_run_id = uuid::Uuid::new_v4().to_string();

        // Seed the focus_runs row first -- stands in for AUTHORIZE, which
        // never ran in this test (same reasoning as failure_ready_run()
        // above). Must come before the checkpoint write below:
        // focus_run_snapshots.focus_run_id REFERENCES focus_runs(id), enforced
        // (connect_options_encrypted sets foreign_keys(true)).
        {
            let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
                 VALUES (?, 'quiet-rabbit-chat', 'paused', 0, 1, NULL, ?, ?)",
            )
            .bind(&focus_run_id)
            .bind("Test user input for resume")
            .bind(now())
            .execute(&mut conn)
            .await
            .expect("seed focus_runs insert must succeed");
        }

        // Seed a real checkpoint via write_checkpoint() itself.
        {
            let scheduler = Arc::new(ConductorScheduler::new());
            let mut seed_run: FocusRun = FocusRun::new(
                user_id.to_owned(),
                persona_id.to_owned(),
                "quiet-rabbit-chat".to_owned(),
                pool.clone(),
                scheduler,
                "Test user input for resume".to_owned(),
                false,
                Some(RESUME_TEST_KEY_HEX.to_owned()),
                None,
                std::collections::HashSet::new(),
                None,
            );
            seed_run.focus_run_id = Some(focus_run_id.clone());
            let mut personal_track = PersonalTrack::new();
            personal_track.seal();
            seed_run.personal_track = Some(personal_track);
            let mut task_track = TaskTrack::new();
            task_track.add_step(TaskStep {
                action_id: "draft".to_owned(),
                output_var: Some("draft_output".to_owned()),
                content: "Original draft output".to_owned(),
                sensitivity_severity: 1,
                routing_tier_used: 1,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            });
            seed_run.task_track = Some(task_track);
            seed_run.shared_state = Some(SharedStateTrack::new());
            seed_run
                .write_checkpoint("draft")
                .await
                .expect("write_checkpoint must succeed");
        }

        let scheduler = Arc::new(ConductorScheduler::new());
        let run: FocusRun = rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            focus_run_id.clone(),
            pool.clone(),
            scheduler,
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("rehydrate_focus_run must succeed");

        assert_eq!(run.focus_id, "quiet-rabbit-chat");
        assert!(
            run.chat_binding.is_none(),
            "only an api-chat run re-derives a binding"
        );
        assert_eq!(
            run.user_input, "Test user input for resume",
            "user_input must round-trip from focus_runs.user_input (outputs_010.sql)"
        );
        assert_eq!(
            run.current_step, 1,
            "status='paused' resumes AFTER the checkpointed step -- 'draft' is \
             quiet-rabbit-chat.focus's only step, at index 0, so 1 means execute() will \
             correctly find no remaining steps rather than re-running 'draft'"
        );
        assert_eq!(
            run.task_track.as_ref().unwrap().last_output(),
            Some("Original draft output"),
            "task_track must be rebuilt from the checkpoint's stored JSON, not left empty"
        );
        assert!(
            run.personal_track.as_ref().unwrap().is_sealed(),
            "rehydrate_focus_run must seal the freshly-fetched PersonalTrack, same as initialize()"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// Handoff 9 task 3: the recorded steps a run rejected go with its snapshot and
    /// come back on resume, so a sign-out after the resume still never saves their
    /// text. Seeded like the test above: a paused plain-chat run whose "draft" step was
    /// recorded twice by a retry, the first copy rejected.
    #[tokio::test]
    async fn h9_3_a_resumed_run_keeps_its_rejected_steps() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "h9-3-user";
        let persona_id = "h9-3-persona";
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        let focus_run_id = uuid::Uuid::new_v4().to_string();
        {
            let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
                 VALUES (?, 'quiet-rabbit-chat', 'paused', 0, 1, NULL, 'input', ?)",
            )
            .bind(&focus_run_id)
            .bind(now())
            .execute(&mut conn)
            .await
            .expect("seed focus_runs insert must succeed");
        }
        let paid_step = |content: &str| TaskStep {
            action_id: "draft".to_owned(),
            output_var: Some("draft_output".to_owned()),
            content: content.to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 2,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        };
        {
            let mut seed_run: FocusRun = FocusRun::new(
                user_id.to_owned(),
                persona_id.to_owned(),
                "quiet-rabbit-chat".to_owned(),
                pool.clone(),
                Arc::new(ConductorScheduler::new()),
                "input".to_owned(),
                false,
                Some(RESUME_TEST_KEY_HEX.to_owned()),
                None,
                std::collections::HashSet::new(),
                None,
            );
            seed_run.focus_run_id = Some(focus_run_id.clone());
            let mut personal_track = PersonalTrack::new();
            personal_track.seal();
            seed_run.personal_track = Some(personal_track);
            let mut task_track = TaskTrack::new();
            task_track.add_step(paid_step("Failed attempt."));
            task_track.add_step(paid_step("The finished reply."));
            seed_run.task_track = Some(task_track);
            seed_run.shared_state = Some(SharedStateTrack::new());
            seed_run.reject_unfinished_steps(0, false);
            assert_eq!(seed_run.paid_replies(), "The finished reply.");
            seed_run
                .write_checkpoint("draft")
                .await
                .expect("write_checkpoint must succeed");
        }

        let run: FocusRun = rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            focus_run_id.clone(),
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("rehydrate_focus_run must succeed");

        assert_eq!(
            run.rejected_steps,
            std::collections::HashSet::from([0]),
            "the rejected step comes back with the snapshot"
        );
        assert_eq!(
            run.paid_replies(),
            "The finished reply.",
            "what a sign-out would save after the resume"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// Handoff 9 task 3: the marker round-trips, leaves the other keys and an empty
    /// set alone, and reads nothing from a snapshot without it.
    #[test]
    fn h9_3_rejected_steps_marker_round_trips() {
        let extra = r#"{"versions":{}}"#;
        assert_eq!(with_rejected_steps(extra, &Default::default()), extra);
        let marked = with_rejected_steps(extra, &std::collections::HashSet::from([3, 0]));
        let value: serde_json::Value = serde_json::from_str(&marked).unwrap();
        assert_eq!(value["rejected_steps"], serde_json::json!([0, 3]));
        assert_eq!(value["versions"], serde_json::json!({}));
        assert_eq!(
            rejected_steps_marker(Some(&marked)),
            std::collections::HashSet::from([0, 3])
        );
        assert!(rejected_steps_marker(Some(extra)).is_empty());
        assert!(rejected_steps_marker(None).is_empty());
        assert!(rejected_steps_marker(Some(r#"{"rejected_steps":["x",-1,2]}"#)) == [2].into());
        assert_eq!(with_rejected_steps("[]", &[1].into()), "[]");
    }

    /// COND1-1: seed a plain-chat run (one step, "draft", at index 0) with `status` and
    /// one checkpoint of `park`'s kind, then rehydrate it. The track holds "draft"'s
    /// output for a periodic checkpoint (written AFTER the step ran) and nothing for a
    /// parking one (written AT the step before it runs).
    async fn rehydrate_after_checkpoint(status: &str, park: CheckpointPark) -> FocusRun {
        let user_id = "cond1-1-user";
        let persona_id = "cond1-1-persona";
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        let focus_run_id = uuid::Uuid::new_v4().to_string();
        {
            let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
                 VALUES (?, 'quiet-rabbit-chat', ?, 0, 1, NULL, 'input', ?)",
            )
            .bind(&focus_run_id)
            .bind(status)
            .bind(now())
            .execute(&mut conn)
            .await
            .expect("seed focus_runs insert must succeed");
        }
        {
            let mut seed_run: FocusRun = FocusRun::new(
                user_id.to_owned(),
                persona_id.to_owned(),
                "quiet-rabbit-chat".to_owned(),
                pool.clone(),
                Arc::new(ConductorScheduler::new()),
                "input".to_owned(),
                false,
                Some(RESUME_TEST_KEY_HEX.to_owned()),
                None,
                std::collections::HashSet::new(),
                None,
            );
            seed_run.focus_run_id = Some(focus_run_id.clone());
            let mut personal_track = PersonalTrack::new();
            personal_track.seal();
            seed_run.personal_track = Some(personal_track);
            let mut task_track = TaskTrack::new();
            if matches!(park, CheckpointPark::Running) {
                task_track.add_step(TaskStep {
                    action_id: "draft".to_owned(),
                    output_var: Some("draft_output".to_owned()),
                    content: "Original draft output".to_owned(),
                    sensitivity_severity: 1,
                    routing_tier_used: 1,
                    personal_flagged: false,
                    audit_unavailable: false,
                    truncated: false,
                    producer: None,
                });
            }
            seed_run.task_track = Some(task_track);
            seed_run.shared_state = Some(SharedStateTrack::new());
            seed_run
                .write_checkpoint_for("draft", park, Utc::now())
                .await
                .expect("the checkpoint write must succeed");
        }
        rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            focus_run_id,
            pool,
            Arc::new(ConductorScheduler::new()),
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("rehydrate_focus_run must succeed")
    }

    /// COND1-1: a run parked AT "draft" that was resumed and then interrupted before its
    /// next checkpoint is demoted to 'paused' at the next login. Its latest snapshot is
    /// still the parking one, written before "draft" ran, so the next resume must start
    /// AT "draft" again, not after it (which would skip the step and save no answer).
    #[tokio::test]
    async fn a_parked_run_interrupted_after_its_resume_resumes_at_the_parked_step() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let run = rehydrate_after_checkpoint("paused", CheckpointPark::AwaitingUser).await;
        assert_eq!(
            run.current_step, 0,
            "a parking snapshot is written before its step runs: resume AT it"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// items.id=1028 R1: a resumed parked step is checkpointed as soon as it
    /// completes, not at the next periodic one. Without that the latest snapshot
    /// stays the parking one, and an app closed during the following step runs
    /// the parked step (an external call, perhaps) a second time.
    #[tokio::test]
    async fn a_resumed_parked_step_is_checkpointed_as_soon_as_it_completes() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let saved_every = std::env::var("QR_CHECKPOINT_EVERY_N_STEPS").ok();
        std::env::remove_var("QR_CHECKPOINT_EVERY_N_STEPS");
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let mut run =
            rehydrate_after_checkpoint("awaiting_user", CheckpointPark::AwaitingUser).await;
        assert_eq!(run.current_step, 0);

        // The parked step completes and the app is closed before anything else
        // finishes: a definition that ends at that step.
        let mut def = single_tier3_step_focus_def();
        def.steps = vec![hand_built_cb06_step()];
        let parked_step = def.steps[0].action_id.clone();
        run.focus_def = Some(def);
        run.task_track
            .as_mut()
            .unwrap()
            .add_step(draft_step("the assessed draft"));
        run.execute().await.expect("execute must not error");

        let mut conn = open_outputs_db(&run.user_id, &run.persona_id, RESUME_TEST_KEY_HEX)
            .await
            .unwrap();
        let latest = sqlx::query(
            "SELECT action_id, purge_after FROM focus_run_snapshots
             WHERE focus_run_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1",
        )
        .bind(run.focus_run_id.as_deref().unwrap())
        .fetch_one(&mut conn)
        .await
        .unwrap();
        let action_id: String = latest.try_get("action_id").unwrap();
        let parked: Option<String> = latest.try_get("purge_after").unwrap();

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
        if let Some(v) = saved_every {
            std::env::set_var("QR_CHECKPOINT_EVERY_N_STEPS", v);
        }

        assert_eq!(action_id, parked_step, "the next resume goes on after it");
        assert_eq!(parked, None, "a snapshot of a running run");
    }

    /// items.id=1047 R29-F2: when the at-once checkpoint of a resumed parked
    /// step cannot be written, the request is kept, so the step after it tries
    /// again instead of leaving the parking snapshot the latest until the next
    /// periodic one.
    #[tokio::test]
    async fn a_failed_checkpoint_of_a_resumed_parked_step_is_tried_again() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let saved_every = std::env::var("QR_CHECKPOINT_EVERY_N_STEPS").ok();
        std::env::remove_var("QR_CHECKPOINT_EVERY_N_STEPS");
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let mut run =
            rehydrate_after_checkpoint("awaiting_user", CheckpointPark::AwaitingUser).await;
        assert!(run.checkpoint_resumed_step, "resumed AT the parked step");
        {
            let mut conn = open_outputs_db(&run.user_id, &run.persona_id, RESUME_TEST_KEY_HEX)
                .await
                .unwrap();
            sqlx::query(
                "CREATE TRIGGER block_snapshots BEFORE INSERT ON focus_run_snapshots
                 BEGIN SELECT RAISE(FAIL, 'blocked'); END",
            )
            .execute(&mut conn)
            .await
            .expect("trigger");
        }
        let mut def = single_tier3_step_focus_def();
        def.steps = vec![hand_built_cb06_step()];
        run.focus_def = Some(def);
        run.task_track
            .as_mut()
            .unwrap()
            .add_step(draft_step("the assessed draft"));
        run.execute().await.expect("execute must not error");
        let kept = run.checkpoint_resumed_step;

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
        if let Some(v) = saved_every {
            std::env::set_var("QR_CHECKPOINT_EVERY_N_STEPS", v);
        }

        assert!(kept, "the failed at-once checkpoint is asked for again");
    }

    /// COND1-1 (and the consequence of COND1-2 part b): a run whose status says
    /// awaiting_user but whose latest snapshot is a periodic one (written AFTER "draft"
    /// completed, the parking write having failed) must resume AFTER "draft", not run
    /// the completed step a second time.
    #[tokio::test]
    async fn a_park_over_a_periodic_snapshot_does_not_rerun_the_completed_step() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let run = rehydrate_after_checkpoint("awaiting_user", CheckpointPark::Running).await;
        assert_eq!(
            run.current_step, 1,
            "a periodic snapshot is written after its step completed: resume AFTER it"
        );
        assert_eq!(run.task_track.as_ref().unwrap().steps().len(), 1);

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// COND1-2: the result executor Step 13 returns when Gate 3 asks the user about a
    /// step's output (executor.rs, Step13::AwaitConsent). Step 12 has already
    /// recorded the step on the track when it is returned.
    fn promotion_consent_park(action_id: &str, focus_id: &str) -> FailureResult {
        FailureResult {
            action: FailureAction::AwaitConsent,
            failure_mode: None,
            plain_language: "Quiet Rabbit identified personal information in this content. \
                             Please review before it leaves your device."
                .to_owned(),
            is_recoverable: true,
            severity: FailureSeverity::Pause,
            action_id: Some(action_id.to_owned()),
            focus_id: Some(focus_id.to_owned()),
            metadata: None,
        }
    }

    /// COND1-2 (b): the consent park's snapshot cannot be written. The status
    /// alone would resume the run and execute the recorded step again, so it
    /// ends as failed with nothing to resume. Both ways to have no snapshot: the
    /// write fails, or checkpointing is suspended.
    #[tokio::test]
    async fn a_consent_park_that_cannot_be_saved_ends_the_run_as_failed() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "cond1-2b-user";
        let persona_id = "cond1-2b-persona";
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
            .await
            .expect("open_outputs_db must succeed");
        sqlx::query(
            "CREATE TRIGGER block_snapshots BEFORE INSERT ON focus_run_snapshots
             BEGIN SELECT RAISE(FAIL, 'blocked'); END",
        )
        .execute(&mut conn)
        .await
        .expect("trigger");

        for suspended in [false, true] {
            let focus_run_id = uuid::Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
                 VALUES (?, 'quiet-rabbit-chat', 'running', 0, 1, NULL, 'input', ?)",
            )
            .bind(&focus_run_id)
            .bind(now())
            .execute(&mut conn)
            .await
            .expect("seed focus_runs insert must succeed");
            let mut run: FocusRun = FocusRun::new(
                user_id.to_owned(),
                persona_id.to_owned(),
                "quiet-rabbit-chat".to_owned(),
                pool.clone(),
                Arc::new(ConductorScheduler::new()),
                "input".to_owned(),
                false,
                Some(RESUME_TEST_KEY_HEX.to_owned()),
                None,
                std::collections::HashSet::new(),
                None,
            );
            run.focus_run_id = Some(focus_run_id.clone());
            run._checkpointing_suspended = suspended;
            let mut personal_track = PersonalTrack::new();
            personal_track.seal();
            run.personal_track = Some(personal_track);
            let mut task_track = TaskTrack::new();
            task_track.add_step(TaskStep {
                action_id: "draft".to_owned(),
                output_var: Some("draft_output".to_owned()),
                content: "Original draft output".to_owned(),
                sensitivity_severity: 1,
                routing_tier_used: 1,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            });
            run.task_track = Some(task_track);
            run.shared_state = Some(SharedStateTrack::new());

            let ended = run
                .handle_step_failure(promotion_consent_park("draft", "quiet-rabbit-chat"))
                .await
                .expect("the failure is reported, not an error");

            assert_eq!(ended.status, "failed", "suspended={suspended}");
            assert_eq!(
                ended.failure.map(|f| f.plain_language).as_deref(),
                Some(REVIEW_NOT_SAVED_MESSAGE)
            );
            let status: String = sqlx::query_scalar("SELECT status FROM focus_runs WHERE id = ?")
                .bind(&focus_run_id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(status, "failed", "suspended={suspended}");
        }

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// COND1-2 (a): a Gate 3 consent park after "draft" ran and was recorded must not
    /// make the resume run "draft" again (a second model call, possibly billed, and a
    /// second copy on the track). The resume goes on AFTER it, with "draft"'s recorded
    /// output as the answer. No model is reachable in this test, so a re-run of
    /// "draft" could not produce that output.
    #[tokio::test]
    async fn a_consent_park_on_a_recorded_step_resumes_after_it_without_running_it_again() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "cond1-2-user";
        let persona_id = "cond1-2-persona";
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        let focus_run_id = uuid::Uuid::new_v4().to_string();
        {
            let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
                 VALUES (?, 'quiet-rabbit-chat', 'running', 0, 1, NULL, 'input', ?)",
            )
            .bind(&focus_run_id)
            .bind(now())
            .execute(&mut conn)
            .await
            .expect("seed focus_runs insert must succeed");
        }
        {
            let mut parked_run: FocusRun = FocusRun::new(
                user_id.to_owned(),
                persona_id.to_owned(),
                "quiet-rabbit-chat".to_owned(),
                pool.clone(),
                Arc::new(ConductorScheduler::new()),
                "input".to_owned(),
                false,
                Some(RESUME_TEST_KEY_HEX.to_owned()),
                None,
                std::collections::HashSet::new(),
                None,
            );
            parked_run.focus_run_id = Some(focus_run_id.clone());
            let mut personal_track = PersonalTrack::new();
            personal_track.seal();
            parked_run.personal_track = Some(personal_track);
            let mut task_track = TaskTrack::new();
            task_track.add_step(TaskStep {
                action_id: "draft".to_owned(),
                output_var: Some("draft_output".to_owned()),
                content: "Original draft output".to_owned(),
                sensitivity_severity: 1,
                routing_tier_used: 1,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            });
            parked_run.task_track = Some(task_track);
            parked_run.shared_state = Some(SharedStateTrack::new());
            // As execute() does for a step whose attempt returned a failure.
            parked_run.reject_unfinished_steps(0, true);
            let parked = parked_run
                .handle_step_failure(promotion_consent_park("draft", "quiet-rabbit-chat"))
                .await
                .expect("the park must succeed");
            assert_eq!(parked.status, "awaiting_user");
        }

        let mut run: FocusRun = rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            focus_run_id.clone(),
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("rehydrate_focus_run must succeed");
        assert_eq!(
            run.current_step, 1,
            "the consent park came after \"draft\" ran: resume AFTER it"
        );
        assert_eq!(run.task_track.as_ref().unwrap().steps().len(), 1);
        // items.id=1047 R29-F1: the first step that completes after the review
        // is checkpointed at once, so the parking snapshot stops being the latest.
        assert!(run.checkpoint_resumed_step);
        assert_eq!(run.rejected_steps, std::collections::HashSet::from([0]));

        let result = run
            .resume_execution()
            .await
            .expect("the resume must succeed without a model");
        assert_eq!(result.status, "awaiting_feedback");
        assert_eq!(
            result.output_content.as_deref(),
            Some("Original draft output")
        );
        assert!(
            run.rejected_steps.is_empty(),
            "a step that passed its review finished: a later sign-out keeps its reply"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// items.id=587 regression test: demote_interrupted_runs()'s WHERE
    /// clause used to compare started_at (RFC3339, 'T'-separated, a
    /// "+00:00" offset -- see providers::utils::now()) against
    /// datetime('now', ...)'s own space-separated, offset-less output using
    /// a plain TEXT `<`. 'T' (0x54) sorts after a space (0x20), so
    /// started_at always read as lexicographically later than the cutoff,
    /// and the UPDATE matched zero rows, always, regardless of real elapsed
    /// time -- confirmed live (2026-10-03): a run left at status='running'
    /// by a killed process was still 'running' after 6+ real minutes and
    /// two logins. The one existing coverage for this function
    /// (auth.rs's login_demotes_a_stale_running_focus_run_to_paused) seeded
    /// started_at as '2020-01-01T00:00:00Z' -- six years stale, so the YEAR
    /// digits alone decided the lexicographic comparison and masked the
    /// 'T'-vs-space bug entirely. This test seeds a same-day, just-stale
    /// timestamp (now() - 10 minutes, the same RFC3339 shape real code
    /// produces) specifically to catch that class of masking, plus a
    /// just-started row that must survive -- guards against a fix that
    /// over-corrects into "always demote everything".
    #[tokio::test]
    async fn demote_interrupted_runs_demotes_a_same_day_stale_running_run() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "demote-test-user";
        let persona_id = "demote-test-persona";
        setup_shared_and_persona_for_resume_test(user_id, persona_id).await;

        let stale_run_id = uuid::Uuid::new_v4().to_string();
        let fresh_run_id = uuid::Uuid::new_v4().to_string();
        {
            let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
            let stale_started_at = (Utc::now() - Duration::minutes(10)).to_rfc3339();
            sqlx::query(
                "INSERT INTO focus_runs (id, focus_id, status, started_at)
                 VALUES (?, 'quiet-rabbit-chat', 'running', ?)",
            )
            .bind(&stale_run_id)
            .bind(&stale_started_at)
            .execute(&mut conn)
            .await
            .expect("seeding the stale focus_runs row must succeed");

            sqlx::query(
                "INSERT INTO focus_runs (id, focus_id, status, started_at)
                 VALUES (?, 'quiet-rabbit-chat', 'running', ?)",
            )
            .bind(&fresh_run_id)
            .bind(now())
            .execute(&mut conn)
            .await
            .expect("seeding the fresh focus_runs row must succeed");
        }

        let demoted = demote_interrupted_runs(user_id, persona_id, RESUME_TEST_KEY_HEX)
            .await
            .expect("demote_interrupted_runs must succeed");
        assert_eq!(
            demoted,
            Some(1),
            "exactly the stale run must be demoted, not the fresh one"
        );

        let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
            .await
            .expect("open_outputs_db must succeed for the post-demote read");
        let stale_status: String = sqlx::query_scalar("SELECT status FROM focus_runs WHERE id = ?")
            .bind(&stale_run_id)
            .fetch_one(&mut conn)
            .await
            .expect("stale row must still exist");
        assert_eq!(stale_status, "paused");

        let fresh_status: String = sqlx::query_scalar("SELECT status FROM focus_runs WHERE id = ?")
            .bind(&fresh_run_id)
            .fetch_one(&mut conn)
            .await
            .expect("fresh row must still exist");
        assert_eq!(
            fresh_status, "running",
            "a just-started run must not be demoted"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// items.id=1080: seconds after a relaunch, what the earlier process left
    /// live is demoted and what this one started is not; a live lease defers
    /// both. Without a recorded start only the age threshold applies.
    #[tokio::test]
    async fn demote_interrupted_runs_takes_an_earlier_process_run_whatever_its_age() {
        use crate::auth::writer_gate::{acquire, Kind};

        with_temp_data_root(async {
            let user_id = "demote-start-user";
            let persona_id = "demote-start-persona";
            setup_shared_and_persona_for_resume_test(user_id, persona_id).await;

            let ago = |seconds| (Utc::now() - Duration::seconds(seconds)).to_rfc3339();
            let started = ago(3);
            let rows = [
                ("before-running", "running", ago(5)),
                ("before-initializing", "initializing", ago(4)),
                ("ours", "running", ago(1)),
            ];
            let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
            for (id, status, started_at) in &rows {
                sqlx::query(
                    "INSERT INTO focus_runs (id, focus_id, status, started_at)
                     VALUES (?, 'quiet-rabbit-chat', ?, ?)",
                )
                .bind(id)
                .bind(status)
                .bind(started_at)
                .execute(&mut conn)
                .await
                .expect("seeding a focus_runs row must succeed");
            }
            let demote = |since: Option<String>| async move {
                demote_interrupted_runs_since(
                    user_id,
                    persona_id,
                    RESUME_TEST_KEY_HEX,
                    since.as_deref(),
                )
                .await
                .expect("the demote must succeed")
            };

            assert_eq!(demote(None).await, Some(0));
            let reply = acquire(user_id, Kind::Reply).unwrap();
            assert_eq!(demote(Some(started.clone())).await, None);
            drop(reply);
            assert_eq!(demote(Some(started)).await, Some(2));

            let left: Vec<String> =
                sqlx::query_scalar("SELECT id FROM focus_runs WHERE status != 'paused'")
                    .fetch_all(&mut conn)
                    .await
                    .expect("the rows must still be readable");
            assert_eq!(left, ["ours"]);
        })
        .await;
    }

    /// The test above passes its own start; this pins the one the sign-in uses.
    #[test]
    fn demote_interrupted_runs_passes_the_recorded_process_start() {
        let source = include_str!("lifecycle.rs");
        let start = source
            .find("pub async fn demote_interrupted_runs(")
            .expect("the function");
        let body = &source[start..];
        let body = &body[..body.find("\n}").expect("its end")];
        assert!(body.contains("utils::process_started_at();"));
        assert!(body.contains("key_hex, process_started_at).await"));
    }

    /// items.id=794: a stale `running` row is left alone while the user has a
    /// reply or Focus run alive (a lease in the writer gate), and demoted once
    /// there is none. No lease at all is the fresh-process-after-a-crash case.
    /// Own user ids: the writer gate is a process-wide static.
    #[tokio::test]
    async fn demote_interrupted_runs_defers_while_a_reply_or_focus_run_is_alive() {
        use crate::auth::writer_gate::{acquire, Kind};

        with_temp_data_root(async {
            let user_id = "demote-lease-user";
            let other_user_id = "demote-lease-other-user";
            let persona_id = "demote-lease-persona";
            setup_shared_and_persona_for_resume_test(user_id, persona_id).await;

            let run_id = uuid::Uuid::new_v4().to_string();
            {
                let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                    .await
                    .expect("open_outputs_db must succeed");
                sqlx::query(
                    "INSERT INTO focus_runs (id, focus_id, status, started_at)
                     VALUES (?, 'quiet-rabbit-chat', 'running', ?)",
                )
                .bind(&run_id)
                .bind((Utc::now() - Duration::minutes(10)).to_rfc3339())
                .execute(&mut conn)
                .await
                .expect("seeding the stale focus_runs row must succeed");
            }
            let status = || async {
                let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                    .await
                    .expect("open_outputs_db must succeed for the read");
                sqlx::query_scalar::<_, String>("SELECT status FROM focus_runs WHERE id = ?")
                    .bind(&run_id)
                    .fetch_one(&mut conn)
                    .await
                    .expect("the row must still exist")
            };
            let demote = || async {
                demote_interrupted_runs(user_id, persona_id, RESUME_TEST_KEY_HEX)
                    .await
                    .expect("demote_interrupted_runs must succeed")
            };

            // A live reply, then a live Focus run: deferred, row untouched.
            let reply = acquire(user_id, Kind::Reply).unwrap();
            assert_eq!(demote().await, None);
            assert_eq!(status().await, "running");
            drop(reply);
            let focus_run = acquire(user_id, Kind::FocusRun).unwrap();
            assert_eq!(demote().await, None);
            assert_eq!(status().await, "running");
            drop(focus_run);

            // Another user's visible work does not block this user.
            let others = acquire(other_user_id, Kind::Reply).unwrap();
            // Short work of this user's own (the login's Command lease, the
            // recovery's Sweep lease, an ingest) is not visible work.
            let short = [
                acquire(user_id, Kind::Command).unwrap(),
                acquire(user_id, Kind::Sweep).unwrap(),
                acquire(user_id, Kind::Ingest).unwrap(),
            ];
            assert_eq!(demote().await, Some(1));
            assert_eq!(status().await, "paused");
            drop((others, short));

            // The same row, running again: with the lease gone (and in a fresh
            // process there never was one), the next call demotes it.
            {
                let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                    .await
                    .expect("open_outputs_db must succeed");
                sqlx::query("UPDATE focus_runs SET status = 'running' WHERE id = ?")
                    .bind(&run_id)
                    .execute(&mut conn)
                    .await
                    .unwrap();
            }
            let reply = acquire(user_id, Kind::Reply).unwrap();
            assert_eq!(demote().await, None);
            assert_eq!(status().await, "running");
            drop(reply);
            assert_eq!(demote().await, Some(1));
            assert_eq!(status().await, "paused");
        })
        .await;
    }

    /// resume_execution() itself: promotes to 'running', then drives a run
    /// with zero remaining steps straight through Phase 5 OUTPUT to
    /// 'complete' -- without calling initialize() (which would be the bug:
    /// initialize() unconditionally resets task_track/shared_state and would
    /// be silently "fine" here only because this fixture's task_track is
    /// already empty; the real guarantee is structural -- execute_and_finish()
    /// contains no call to initialize() at all, see its own doc comment).
    /// task_track is deliberately empty (not seeded with a completed step)
    /// so the Phase 5 extraction pass's step_outputs.is_empty() short-circuit
    /// (extract.rs) is guaranteed to fire -- this test must never depend on
    /// a reachable Ollama instance.
    #[tokio::test]
    async fn resume_execution_completes_a_run_with_no_steps_remaining() {
        with_temp_data_root(async {
            let scheduler = Arc::new(ConductorScheduler::new());
            let mut run: FocusRun<crate::conductor::privacy::logger::TestLogger> = FocusRun::new(
                "u".to_owned(),
                "p".to_owned(),
                "f".to_owned(),
                dummy_pool(),
                scheduler,
                "".to_owned(),
                false,
                Some(CRISIS_TEST_KEY_HEX.to_owned()),
                None,
                std::collections::HashSet::new(),
                None,
            );
            run.focus_run_id = Some(uuid::Uuid::new_v4().to_string());
            run.focus_def = Some(parse_focus_definition(minimal_raw()).unwrap());
            let mut personal_track = PersonalTrack::new();
            personal_track.seal();
            run.personal_track = Some(personal_track);
            run.task_track = Some(TaskTrack::new());
            run.shared_state = Some(SharedStateTrack::new());
            run.failure_handler = Some(FailureHandler::new(ExternalAccess::LocalOnly));
            run.privacy_gateway = Some(PrivacyGateway::new(
                crate::conductor::privacy::logger::TestLogger::for_run("u", "p", ""),
            ));
            run.current_step = 0;

            let focus_run_id = run.focus_run_id.clone().unwrap();
            // items.id=888 (F7): a resume claims a parked row, so the run has one.
            {
                let mut conn = open_outputs_db("u", "p", CRISIS_TEST_KEY_HEX)
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO focus_runs (id, focus_id, status, started_at)
                     VALUES (?, 'f', 'paused', ?)",
                )
                .bind(&focus_run_id)
                .bind(now())
                .execute(&mut conn)
                .await
                .unwrap();
            }
            run.adopt_resume_basis_for_test().await;
            let result = run
                .resume_execution()
                .await
                .expect("resume_execution must succeed");

            // output()'s own RunResult.status is always "awaiting_feedback"
            // (pre-existing behavior, unchanged by this item -- see
            // execute_and_finish()'s final `Ok(output_result)`, which returns
            // output()'s result as-is even though cleanup("complete") below
            // it has already overwritten focus_runs.status to 'complete').
            // The real, current status lives in the DB, checked below.
            assert_eq!(result.status, "awaiting_feedback");

            // Confirm resume_execution() actually persisted 'running' then
            // 'complete' against the real tempdir outputs.db, not just
            // returned an in-memory RunResult.
            let mut conn = open_outputs_db("u", "p", CRISIS_TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
            let row = sqlx::query("SELECT status FROM focus_runs WHERE id = ?")
                .bind(&focus_run_id)
                .fetch_one(&mut conn)
                .await
                .expect("focus_runs row must exist after resume_execution");
            let status: String = row.try_get("status").unwrap();
            assert_eq!(status, "complete");
        })
        .await;
    }

    /// items.id=778: a run whose lease was told to stop ends `cancelled` at the
    /// next step boundary without running another step, and writes
    /// `cancelled` to focus_runs. No step executes, so this needs no model.
    #[tokio::test]
    async fn a_run_stopped_for_a_key_rotation_ends_cancelled_without_running_a_step() {
        with_temp_data_root(async {
            let scheduler = Arc::new(ConductorScheduler::new());
            let mut run: FocusRun<crate::conductor::privacy::logger::TestLogger> = FocusRun::new(
                "u-stop".to_owned(),
                "p".to_owned(),
                "f".to_owned(),
                dummy_pool(),
                scheduler,
                "".to_owned(),
                false,
                Some(CRISIS_TEST_KEY_HEX.to_owned()),
                None,
                std::collections::HashSet::new(),
                None,
            );
            run.focus_run_id = Some(uuid::Uuid::new_v4().to_string());
            let mut def = parse_focus_definition(minimal_raw()).unwrap();
            def.steps.push(crate::conductor::tokens::ActionDefinition {
                action_id: "s1".to_owned(),
                display_name: "Step 1".to_owned(),
                guide_id: "g".to_owned(),
                task_type: "general".to_owned(),
                routing_tier: ExternalAccess::LocalOnly,
                step_type: Default::default(),
                output_var: None,
                prompt_template: "never rendered".to_owned(),
                field_requirements: std::collections::HashMap::new(),
                options_override: std::collections::HashMap::new(),
                external_access_override: None,
                requires_user_handoff: false,
                revisitable: true,
                block_stable_id: None,
                block_customization: None,
                schedule_trigger: None,
                guard: None,
                declared_inputs: Vec::new(),
                store_op: None,
                and_guards: Vec::new(),
                requirement: None,
            });
            run.focus_def = Some(def);
            let mut personal_track = PersonalTrack::new();
            personal_track.seal();
            run.personal_track = Some(personal_track);
            run.task_track = Some(TaskTrack::new());
            run.shared_state = Some(SharedStateTrack::new());
            run.failure_handler = Some(FailureHandler::new(ExternalAccess::LocalOnly));
            run.privacy_gateway = Some(PrivacyGateway::new(
                crate::conductor::privacy::logger::TestLogger::for_run("u-stop", "p", ""),
            ));

            // Not stopped: no stop is requested without a lease.
            assert!(!run.stop_requested());
            let lease = crate::auth::writer_gate::acquire(
                "u-stop",
                crate::auth::writer_gate::Kind::FocusRun,
            )
            .unwrap();
            let stop = lease.stop_token().clone();
            run.attach_lease(lease).unwrap();
            assert!(!run.stop_requested());
            stop.cancel();
            assert!(run.stop_requested());

            let early = run
                .execute()
                .await
                .expect("execute must succeed")
                .expect("a stopped run returns early");
            assert_eq!(early.status, "cancelled");
            assert!(early.failure.is_none());
            assert!(run.task_track.as_ref().unwrap().steps().is_empty());
        })
        .await;
    }

    /// A run with one local step and the minimal tracks `execute()` asserts on,
    /// as in the test above, for the items.id=816 cancel tests. No step can run
    /// without a model, so these only exercise the stop checks.
    fn one_step_run(user: &str) -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
        let scheduler = Arc::new(ConductorScheduler::new());
        let mut run: FocusRun<crate::conductor::privacy::logger::TestLogger> = FocusRun::new(
            user.to_owned(),
            "p".to_owned(),
            "f".to_owned(),
            dummy_pool(),
            scheduler,
            "".to_owned(),
            false,
            Some(CRISIS_TEST_KEY_HEX.to_owned()),
            None,
            std::collections::HashSet::new(),
            None,
        );
        run.focus_run_id = Some(uuid::Uuid::new_v4().to_string());
        let mut def = parse_focus_definition(minimal_raw()).unwrap();
        def.steps.push(crate::conductor::tokens::ActionDefinition {
            action_id: "s1".to_owned(),
            display_name: "Step 1".to_owned(),
            guide_id: "g".to_owned(),
            task_type: "general".to_owned(),
            routing_tier: ExternalAccess::LocalOnly,
            step_type: Default::default(),
            output_var: None,
            prompt_template: "never rendered".to_owned(),
            field_requirements: std::collections::HashMap::new(),
            options_override: std::collections::HashMap::new(),
            external_access_override: None,
            requires_user_handoff: false,
            revisitable: true,
            block_stable_id: None,
            block_customization: None,
            schedule_trigger: None,
            guard: None,
            declared_inputs: Vec::new(),
            store_op: None,
            and_guards: Vec::new(),
            requirement: None,
        });
        run.focus_def = Some(def);
        let mut personal_track = PersonalTrack::new();
        personal_track.seal();
        run.personal_track = Some(personal_track);
        run.task_track = Some(TaskTrack::new());
        run.shared_state = Some(SharedStateTrack::new());
        run.failure_handler = Some(FailureHandler::new(ExternalAccess::LocalOnly));
        run.privacy_gateway = Some(PrivacyGateway::new(
            crate::conductor::privacy::logger::TestLogger::for_run(user, "p", ""),
        ));
        run
    }

    mod sign_out_keep_tests {
        // src-tauri/src/conductor/sign_out_keep_tests.rs
        //
        // Handoff 5 task 21 (a), items.id=576 option A (Jason): when an explicit
        // sign-out stops a multi-step run, the replies already received from earlier
        // paid steps are saved, marked incomplete. Before this, handoff 4's sign-out
        // patch (0010) cancelled the run and dropped them.
        //
        // These drive the stop path itself (`stopped`), which every stop in execute()
        // returns through. No step runs, so no model is needed.

        use super::super::*;
        use super::{one_step_run, with_temp_data_root, CRISIS_TEST_KEY_HEX};
        use crate::persistence::message_store::{self, ReplyStatus};

        const CHAT: &str = "chat-576";

        /// A run with one completed step on its track, and a chat reply row waiting
        /// for it, as a chat send leaves it.
        async fn run_with_a_finished_step(
            user: &str,
            tier_used: i32,
            content: &str,
        ) -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
            let mut run = one_step_run(user);
            let run_id = run.focus_run_id.clone().unwrap();
            crate::persistence::migrations::migrate_messages_db(user, "p", CRISIS_TEST_KEY_HEX)
                .await
                .unwrap();
            message_store::save_message(user, "p", CRISIS_TEST_KEY_HEX, CHAT, "user", "hi", None)
                .await
                .unwrap();
            message_store::save_message(
                user,
                "p",
                CRISIS_TEST_KEY_HEX,
                CHAT,
                "assistant",
                "",
                Some(&run_id),
            )
            .await
            .unwrap();
            run.task_track.as_mut().unwrap().add_step(TaskStep {
                action_id: "s0".to_owned(),
                output_var: Some("draft".to_owned()),
                content: content.to_owned(),
                sensitivity_severity: 1,
                routing_tier_used: tier_used,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            });
            run.attach_lease(
                crate::auth::writer_gate::acquire(user, crate::auth::writer_gate::Kind::FocusRun)
                    .unwrap(),
            )
            .unwrap();
            run
        }

        async fn reply_of(
            user: &str,
            run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
        ) -> message_store::MessageRecord {
            message_store::find_assistant_message_by_focus_run_id(
                user,
                "p",
                CRISIS_TEST_KEY_HEX,
                run.focus_run_id.as_deref().unwrap(),
            )
            .await
            .unwrap()
            .expect("the reply row")
        }

        #[tokio::test]
        async fn t576_a_sign_out_keeps_the_reply_of_an_earlier_paid_step_marked_incomplete() {
            with_temp_data_root(async {
                let user = "u-576-paid";
                let mut run = run_with_a_finished_step(user, 2, "The paid draft.").await;
                assert_eq!(crate::auth::writer_gate::stop_paid_calls(user), 1);

                let result = run.stopped().await;
                assert_eq!(result.status, "cancelled");

                let reply = reply_of(user, &run).await;
                assert_eq!(reply.content, "The paid draft.", "the paid reply is saved");
                assert_eq!(
                    reply.reply_status,
                    ReplyStatus::Cancelled,
                    "marked incomplete"
                );
                assert!(!reply.is_error);

                // The chat reply's finalize step leaves the kept text alone.
                let run_id = run.focus_run_id.clone().unwrap();
                crate::commands::messages::finalize_chat_reply(
                    user,
                    "p",
                    CRISIS_TEST_KEY_HEX,
                    &run_id,
                    &Ok(result),
                    None,
                )
                .await;
                let reply = reply_of(user, &run).await;
                assert_eq!(reply.content, "The paid draft.");
                assert_eq!(reply.reply_status, ReplyStatus::Cancelled);
            })
            .await;
        }

        #[tokio::test]
        async fn t576_the_crisis_resources_stay_with_a_kept_reply() {
            with_temp_data_root(async {
                let user = "u-576-crisis";
                let mut run = run_with_a_finished_step(user, 3, "The paid draft.").await;
                run.crisis_floor_triggered = true;
                crate::auth::writer_gate::stop_paid_calls(user);
                run.stopped().await;
                let reply = reply_of(user, &run).await;
                assert!(reply.content.starts_with("The paid draft.\n\n"));
                assert!(reply
                    .content
                    .ends_with(&crate::conductor::crisis::resource_block()));
            })
            .await;
        }

        /// Only a sign-out keeps them: a user's Cancel or a rotation's stop is
        /// unchanged (nothing is written over the empty reply row here).
        #[tokio::test]
        async fn t576_a_cancel_or_rotation_stop_keeps_nothing_new() {
            with_temp_data_root(async {
                let user = "u-576-cancel";
                let mut run = run_with_a_finished_step(user, 2, "The paid draft.").await;
                run.lease.as_ref().unwrap().stop_token().cancel();
                assert_eq!(run.stopped().await.status, "cancelled");
                assert_eq!(reply_of(user, &run).await.content, "");
            })
            .await;
        }

        fn step(id: &str, tier_used: i32, content: &str) -> TaskStep {
            TaskStep {
                action_id: id.to_owned(),
                output_var: Some(id.to_owned()),
                content: content.to_owned(),
                sensitivity_severity: 1,
                routing_tier_used: tier_used,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            }
        }

        /// Every finished paid reply is kept, in order; a local step between
        /// them is not.
        #[tokio::test]
        async fn t576_every_paid_reply_is_kept_in_order_without_local_text() {
            with_temp_data_root(async {
                let user = "u-576-two";
                let mut run = run_with_a_finished_step(user, 2, "First paid reply.").await;
                let track = run.task_track.as_mut().unwrap();
                track.add_step(step("s1", 1, "A local check."));
                track.add_step(step("s2", 2, "Second paid reply."));
                crate::auth::writer_gate::stop_paid_calls(user);
                run.stopped().await;
                assert_eq!(
                    reply_of(user, &run).await.content,
                    "First paid reply.\n\nSecond paid reply."
                );
            })
            .await;
        }

        /// A step recorded and then failed (Gate 3 runs after the text is
        /// recorded), or recorded again by a retry, is not saved.
        #[tokio::test]
        async fn t576_a_step_that_failed_or_awaits_its_review_is_never_saved() {
            with_temp_data_root(async {
                let user = "u-576-unfinished";
                let mut run = run_with_a_finished_step(user, 2, "Finished reply.").await;
                let before = run.recorded_steps();
                let track = run.task_track.as_mut().unwrap();
                track.add_step(step("s1", 2, "Superseded by a retry."));
                track.add_step(step("s1", 2, "Retried reply."));
                run.reject_unfinished_steps(before, false);

                let before = run.recorded_steps();
                run.task_track
                    .as_mut()
                    .unwrap()
                    .add_step(step("s2", 2, "Failed step."));
                run.reject_unfinished_steps(before, true);

                // The resume path: the recorded step's review did not pass.
                run.task_track
                    .as_mut()
                    .unwrap()
                    .add_step(step("s3", 2, "Awaiting review."));
                run.reject_recorded_step("s3");

                crate::auth::writer_gate::stop_paid_calls(user);
                run.stopped().await;
                assert_eq!(
                    reply_of(user, &run).await.content,
                    "Finished reply.\n\nRetried reply."
                );
            })
            .await;
        }

        /// What a stopped stream already showed stays, after the earlier replies.
        #[tokio::test]
        async fn t576_text_already_shown_stays_after_the_earlier_replies() {
            with_temp_data_root(async {
                let user = "u-576-shown";
                let mut run = run_with_a_finished_step(user, 2, "The paid draft.").await;
                message_store::set_reply_outcome(
                    user,
                    "p",
                    CRISIS_TEST_KEY_HEX,
                    run.focus_run_id.as_deref().unwrap(),
                    ReplyStatus::Cancelled,
                    Some("Half a sec"),
                )
                .await
                .unwrap();
                crate::auth::writer_gate::stop_paid_calls(user);
                run.stopped().await;
                assert_eq!(
                    reply_of(user, &run).await.content,
                    "The paid draft.\n\nHalf a sec"
                );
            })
            .await;
        }

        /// A run whose earlier steps were all local spent nothing: the rule is about
        /// paid replies, so nothing is kept (as before).
        #[tokio::test]
        async fn t576_with_no_earlier_paid_step_nothing_is_kept() {
            with_temp_data_root(async {
                let user = "u-576-local";
                let mut run = run_with_a_finished_step(user, 1, "A local draft.").await;
                crate::auth::writer_gate::stop_paid_calls(user);
                assert_eq!(run.stopped().await.status, "cancelled");
                assert_eq!(reply_of(user, &run).await.content, "");
            })
            .await;
        }
    }

    /// items.id=816: a user's cancel, by run id, stops a run the way a rotation's
    /// stop does: it ends `cancelled` with no failure and runs no step.
    #[tokio::test]
    async fn a_run_cancelled_by_its_id_ends_cancelled_without_running_a_step() {
        with_temp_data_root(async {
            let mut run = one_step_run("u-cancel-run");
            let run_id = run.focus_run_id.clone().unwrap();
            run.attach_lease(
                crate::auth::writer_gate::acquire(
                    "u-cancel-run",
                    crate::auth::writer_gate::Kind::FocusRun,
                )
                .unwrap(),
            )
            .unwrap();
            assert!(!run.stop_requested());

            assert_eq!(
                crate::auth::writer_gate::request_stop_for_run("u-cancel-run", &run_id),
                1
            );
            assert!(run.stop_requested());
            let early = run
                .execute()
                .await
                .expect("execute must succeed")
                .expect("a cancelled run returns early");
            assert_eq!(early.status, "cancelled");
            assert!(early.failure.is_none());
            assert!(run.task_track.as_ref().unwrap().steps().is_empty());
        })
        .await;
    }

    /// Another user's cancel, or a cancel naming another run, leaves the run
    /// going.
    #[tokio::test]
    async fn a_cancel_for_another_user_or_run_does_not_stop_the_run() {
        with_temp_data_root(async {
            let mut run = one_step_run("u-cancel-other");
            let run_id = run.focus_run_id.clone().unwrap();
            run.attach_lease(
                crate::auth::writer_gate::acquire(
                    "u-cancel-other",
                    crate::auth::writer_gate::Kind::Reply,
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(
                crate::auth::writer_gate::request_stop_for_run("someone-else", &run_id),
                0
            );
            assert_eq!(
                crate::auth::writer_gate::request_stop_for_run("u-cancel-other", "another-run"),
                0
            );
            assert!(!run.stop_requested());
        })
        .await;
    }

    /// The lease is released, and the cancel finds nothing, once the run is
    /// dropped (a crashed or finished run leaves no entry).
    #[tokio::test]
    async fn a_dropped_run_leaves_nothing_to_cancel() {
        with_temp_data_root(async {
            let mut run = one_step_run("u-cancel-drop");
            let run_id = run.focus_run_id.clone().unwrap();
            run.attach_lease(
                crate::auth::writer_gate::acquire(
                    "u-cancel-drop",
                    crate::auth::writer_gate::Kind::FocusRun,
                )
                .unwrap(),
            )
            .unwrap();
            drop(run);
            assert_eq!(
                crate::auth::writer_gate::request_stop_for_run("u-cancel-drop", &run_id),
                0
            );
            assert!(crate::auth::writer_gate::is_idle("u-cancel-drop"));
        })
        .await;
    }

    /// items.id=891: an attached run lease is bound to the run's Persona and Focus,
    /// so the purge of a Focus's data finds and stops it, and the binding ends with
    /// the run.
    #[tokio::test]
    async fn an_attached_run_is_found_and_stopped_by_its_focus() {
        with_temp_data_root(async {
            let user = "u-focus-stop";
            let mut run = one_step_run(user);
            run.attach_lease(
                crate::auth::writer_gate::acquire(user, crate::auth::writer_gate::Kind::FocusRun)
                    .unwrap(),
            )
            .unwrap();
            let (persona, focus) = (run.persona_id.clone(), run.focus_id.clone());
            assert_eq!(
                crate::auth::writer_gate::live_runs_for_focus(user, &persona, &focus),
                1
            );
            assert_eq!(
                crate::auth::writer_gate::live_runs_for_focus(user, &persona, "another-focus"),
                0
            );
            assert!(!run.stop_requested());
            assert_eq!(
                crate::auth::writer_gate::request_stop_for_focus(user, &persona, &focus),
                1
            );
            assert!(run.stop_requested(), "the run notices the Focus-keyed stop");
            drop(run);
            assert_eq!(
                crate::auth::writer_gate::live_runs_for_focus(user, &persona, &focus),
                0
            );
            assert!(crate::auth::writer_gate::is_idle(user));
        })
        .await;
    }

    /// A lease is never attached without a run id to bind it to: it fails, the
    /// run holds no lease, and the lease is released.
    #[tokio::test]
    async fn attach_lease_without_a_run_id_fails_and_attaches_nothing() {
        with_temp_data_root(async {
            let mut run = one_step_run("u-cancel-noid");
            run.focus_run_id = None;
            let lease = crate::auth::writer_gate::acquire(
                "u-cancel-noid",
                crate::auth::writer_gate::Kind::FocusRun,
            )
            .unwrap();
            let err = run.attach_lease(lease).unwrap_err();
            assert!(matches!(err, LifecycleError::ValidationFailed(_)));
            assert!(run.lease.is_none());
            assert!(crate::auth::writer_gate::is_idle("u-cancel-noid"));
        })
        .await;
    }

    /// An API Chat Stop during a retry wait reaches the lifecycle as a USER_STOP
    /// failure with the lease token untripped: that ends the run; an ordinary
    /// failure does not (items.id=816).
    #[tokio::test]
    async fn a_user_stop_failure_ends_the_run_and_an_ordinary_failure_does_not() {
        with_temp_data_root(async {
            let run = one_step_run("u-cancel-failure");
            let user_stop = FailureResult {
                action: FailureAction::Stop,
                failure_mode: Some(crate::conductor::executor::USER_STOP_MODE.to_owned()),
                plain_language: "This was stopped.".to_owned(),
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: Some("s1".to_owned()),
                focus_id: Some("f".to_owned()),
                metadata: None,
            };
            assert!(run.failure_ends_run(&user_stop));
            let ordinary = FailureResult {
                action: FailureAction::AwaitUser,
                failure_mode: Some("F10".to_owned()),
                is_recoverable: true,
                ..user_stop.clone()
            };
            assert!(!run.failure_ends_run(&ordinary));
            // A Stop failure of another mode (a real failure) does not end it either.
            let failed = FailureResult {
                failure_mode: Some("F4".to_owned()),
                ..user_stop
            };
            assert!(!run.failure_ends_run(&failed));
        })
        .await;
    }

    // -------------------------------------------------------------------------
    // reenter_step() (items.id=574 follow-up, cb-07)
    // -------------------------------------------------------------------------

    /// End-to-end: a real writing-assistant run (3 real steps --
    /// voice_analysis/generate, draft_writing/generate, voice_transform/
    /// voice_transform -- all revisitable=true) that already completed all
    /// three steps, reentered at the middle step. Proves the plan is
    /// applied for real: task_track rebuilt to only the preserved step,
    /// current_step rewound, focus_runs.status flipped to 'awaiting_user'
    /// (required for a future rehydrate to resume AT, not after, the
    /// checkpointed step), a checkpoint written, and focus_run_steps rows
    /// written for the first time ever against this run (this table has no
    /// other writer anywhere in the codebase yet).
    #[tokio::test]
    async fn reenter_step_middle_step_rewinds_track_and_persists_state() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "reentry-user";
        let persona_id = "reentry-persona";
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        seed_reentry_fixture(&pool).await;
        crate::persistence::focus_settings_store::create_focus_settings(
            &pool,
            persona_id,
            "reentry-fixture",
            "bidirectional",
            "shared",
            2,
            ExternalAccess::LocalOnly,
            "open",
            None,
        )
        .await
        .expect("focus_settings row");
        let focus_run_id = uuid::Uuid::new_v4().to_string();

        {
            let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                .await
                .expect("open_outputs_db must succeed");
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
                 VALUES (?, 'reentry-fixture', 'awaiting_feedback', 0, 0, NULL, ?, ?)",
            )
            .bind(&focus_run_id)
            .bind("Test user input for reentry")
            .bind(now())
            .execute(&mut conn)
            .await
            .expect("seed focus_runs insert must succeed");
        }

        // Seed a real checkpoint (all 3 steps complete) via write_checkpoint()
        // itself, same pattern as the rehydrate test above.
        {
            let scheduler = Arc::new(ConductorScheduler::new());
            let mut seed_run: FocusRun = FocusRun::new(
                user_id.to_owned(),
                persona_id.to_owned(),
                "reentry-fixture".to_owned(),
                pool.clone(),
                scheduler,
                "Test user input for reentry".to_owned(),
                false,
                Some(RESUME_TEST_KEY_HEX.to_owned()),
                None,
                std::collections::HashSet::new(),
                None,
            );
            seed_run.focus_run_id = Some(focus_run_id.clone());
            let mut personal_track = PersonalTrack::new();
            personal_track.seal();
            seed_run.personal_track = Some(personal_track);
            let mut task_track = TaskTrack::new();
            task_track.add_step(TaskStep {
                action_id: "voice_analysis".to_owned(),
                output_var: Some("voice_analysis_output".to_owned()),
                content: "Analysis".to_owned(),
                sensitivity_severity: 1,
                routing_tier_used: 1,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            });
            task_track.add_step(TaskStep {
                action_id: "draft_writing".to_owned(),
                output_var: Some("draft_output".to_owned()),
                content: "Original draft".to_owned(),
                sensitivity_severity: 1,
                routing_tier_used: 2,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            });
            task_track.add_step(TaskStep {
                action_id: "quality_check".to_owned(),
                output_var: Some("draft_quality_verdict".to_owned()),
                content: "Quality check (advisory): passed.".to_owned(),
                sensitivity_severity: 1,
                routing_tier_used: 1,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            });
            task_track.add_step(TaskStep {
                action_id: "voice_transform".to_owned(),
                output_var: Some("final_output".to_owned()),
                content: "Original final".to_owned(),
                sensitivity_severity: 1,
                routing_tier_used: 1,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            });
            seed_run.task_track = Some(task_track);
            // One rejected position before the re-entry target, one after it.
            seed_run.rejected_steps = std::collections::HashSet::from([0, 2]);
            seed_run.shared_state = Some(SharedStateTrack::new());
            seed_run
                .write_checkpoint("voice_transform")
                .await
                .expect("write_checkpoint must succeed");
        }

        let scheduler = Arc::new(ConductorScheduler::new());
        let mut run: FocusRun = rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            focus_run_id.clone(),
            pool.clone(),
            scheduler,
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("rehydrate_focus_run must succeed");

        let focus_step_order: Vec<String> = run
            .focus_def
            .as_ref()
            .unwrap()
            .steps
            .iter()
            .map(|s| s.action_id.clone())
            .collect();
        assert_eq!(
            focus_step_order,
            vec![
                "voice_analysis".to_owned(),
                "draft_writing".to_owned(),
                "quality_check".to_owned(),
                "voice_transform".to_owned()
            ],
            "the fixture loads from the DB path with its cb-06 step (the pre-903 Writing Assistant shape)"
        );

        let plan = run
            .reenter_step(&focus_step_order, "draft_writing")
            .await
            .expect("reenter_step must succeed");

        assert_eq!(plan.resume_from_index, 1);
        assert_eq!(
            run.rejected_steps,
            std::collections::HashSet::from([0]),
            "a discarded step's position is free for the step that runs there next"
        );
        assert_eq!(plan.preserved_action_ids, vec!["voice_analysis".to_owned()]);
        assert_eq!(
            plan.discarded_action_ids,
            vec![
                "draft_writing".to_owned(),
                "quality_check".to_owned(),
                "voice_transform".to_owned()
            ]
        );
        // The block's verdict variable goes stale with the steps it described.
        assert!(
            plan.stale_output_vars
                .contains(&"draft_quality_verdict".to_owned()),
            "{:?}",
            plan.stale_output_vars
        );

        assert_eq!(run.current_step, 1);
        assert_eq!(
            run.task_track.as_ref().unwrap().steps().len(),
            1,
            "rebuilt task_track must keep only the preserved (pre-target) step"
        );
        assert_eq!(
            run.task_track.as_ref().unwrap().last_output(),
            Some("Analysis")
        );

        let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
            .await
            .expect("open_outputs_db must succeed");

        let status: String = sqlx::query_scalar("SELECT status FROM focus_runs WHERE id = ?")
            .bind(&focus_run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            status, "awaiting_user",
            "must be set so a future rehydrate resumes AT the checkpointed \
             step (target_action_id), not one index past it"
        );

        // First-ever write to focus_run_steps for this run: only
        // draft_writing gets a fresh row (it's the reentry target); the
        // other discarded step (voice_transform) never had a live row to
        // begin with, so its UPDATE was a no-op -- correct, not a bug.
        let rows: Vec<(String, i64, String)> = sqlx::query_as(
            "SELECT action_id, attempt, status FROM focus_run_steps
             WHERE focus_run_id = ? ORDER BY action_id",
        )
        .bind(&focus_run_id)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![("draft_writing".to_owned(), 1, "pending".to_owned())]
        );
        drop(conn);

        // Simulate forward execution having continued past the rewind and
        // completed draft_writing and voice_transform again -- out of scope
        // for reenter_step() itself (that's execute()'s own forward loop,
        // exercised separately; ticket point 3 confirms it needs no change).
        run.task_track.as_mut().unwrap().add_step(TaskStep {
            action_id: "draft_writing".to_owned(),
            output_var: Some("draft_output".to_owned()),
            content: "Second draft".to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 2,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        run.task_track.as_mut().unwrap().add_step(TaskStep {
            action_id: "quality_check".to_owned(),
            output_var: Some("draft_quality_verdict".to_owned()),
            content: "Quality check (advisory): passed.".to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        run.task_track.as_mut().unwrap().add_step(TaskStep {
            action_id: "voice_transform".to_owned(),
            output_var: Some("final_output".to_owned()),
            content: "Second final".to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });

        // Reenter draft_writing again -- the HARD INVARIANT under test:
        // attempt must be MAX(attempt)+1 for (focus_run_id, action_id) =
        // (this run, draft_writing), i.e. 2 (the first call's row is still
        // attempt=1/'pending'), never reset to 1 and never independently
        // derived from anything else.
        let plan2 = run
            .reenter_step(&focus_step_order, "draft_writing")
            .await
            .expect("second reenter_step of the same step must succeed");
        assert_eq!(plan2.resume_from_index, 1);
        assert_eq!(
            plan2.preserved_action_ids,
            vec!["voice_analysis".to_owned()]
        );

        let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
            .await
            .expect("open_outputs_db must succeed");
        let rows: Vec<(String, i64, String)> = sqlx::query_as(
            "SELECT action_id, attempt, status FROM focus_run_steps
             WHERE focus_run_id = ? ORDER BY action_id, attempt",
        )
        .bind(&focus_run_id)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                ("draft_writing".to_owned(), 1, "discarded".to_owned()),
                ("draft_writing".to_owned(), 2, "pending".to_owned()),
            ]
        );
        drop(conn);

        // task_track was rebuilt back down to just [voice_analysis] again --
        // reentering it now (the track's only/most recent step) must hit
        // NothingToDiscard, same as plan_reentry's own unit test coverage.
        let plan3 = run.reenter_step(&focus_step_order, "voice_analysis").await;
        assert!(
            matches!(
                plan3,
                Err(LifecycleError::Reentry(ReentryError::NothingToDiscard(_)))
            ),
            "voice_analysis is now the track's only (most recent) step -- \
             nothing after it to discard"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -- items.id=496: DB-composition Focus + schedule_trigger gate --------
    //
    // End-to-end (minus the model call for the "already active" half, which
    // needs a real Ollama instance -- see the #[ignore]d test below)
    // verification that a Focus authored entirely as shared.db rows
    // (shared_021.sql: focuses/focus_block_compositions/
    // focus_block_customization), not a .focus YAML file, loads correctly
    // via load_focus_definition_from_db() and that execute()'s
    // schedule_trigger gate parks the run at 'awaiting_schedule' with a
    // real focus_run_steps.scheduled_for -- exactly the mechanism
    // conductor::scheduled_sweep queries.

    /// Seeds one composition-authored Focus ("sched-focus", one step,
    /// block_stable_id NULL) with a schedule_trigger anchored on a real
    /// Topic's extra_metadata field, plus the focus_settings row AUTHORIZE-
    /// equivalent code (get_focus_tier_ceiling(), called from
    /// resolve_tier_config()) hard-requires. Returns (pool, topic_id).
    async fn seed_db_composed_focus_with_schedule_trigger(
        user_id: &str,
        persona_id: &str,
        key_hex_str: &str,
    ) -> (sqlx::SqlitePool, String) {
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        seed_reentry_fixture(&pool).await;

        crate::persistence::focus_settings_store::create_focus_settings(
            &pool,
            persona_id,
            "sched-focus",
            "isolated",
            "persona_hidden",
            1,
            ExternalAccess::LocalOnly,
            "protected",
            None,
        )
        .await
        .expect("create_focus_settings must succeed in test setup");

        let mut conn = pool.acquire().await.unwrap();
        sqlx::query(
            "INSERT INTO focuses
                (focus_id, display_name, description, version, max_routing_tier,
                 output_type, suggest_in_focuses, multi_source_validation,
                 generic_title_template, status, created_at, updated_at)
             VALUES ('sched-focus', 'Scheduled Test Focus', '', '1.0', 'local_only',
                     'general', '[]', 0, 'Hidden item', 'shipped',
                     datetime('now'), datetime('now'))",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focus_block_compositions
                (id, focus_id, action_id, block_stable_id, sequence_index,
                 schedule_trigger_anchor_field, schedule_trigger_offset,
                 created_at, updated_at)
             VALUES ('comp-sched-1', 'sched-focus', 'step_a', NULL, 0,
                     'ship_date', '+0', datetime('now'), datetime('now'))",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focus_block_customization
                (id, composition_id, persona_id, customization, created_at, updated_at)
             VALUES ('cust-sched-1', 'comp-sched-1', NULL, ?, datetime('now'), datetime('now'))",
        )
        .bind(
            serde_json::json!({
                "task_type": "quick_response",
                "routing_tier": 1,
                "prompt_template": "Say hello back to {user_input}",
                "output_var": "result"
            })
            .to_string(),
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        drop(conn);

        let topic = crate::persistence::topic_store::create_topic(
            user_id,
            persona_id,
            key_hex_str,
            "sched-focus",
            None,
            None,
        )
        .await
        .expect("create_topic must succeed in test setup");

        (pool, topic.id)
    }

    /// Direct raw-SQL update of a Topic's extra_metadata -- no
    /// topic_store setter exists for this single field, and adding one
    /// only for this test's sake would be scope creep past items.id=496.
    async fn set_topic_anchor(
        user_id: &str,
        persona_id: &str,
        key_hex_str: &str,
        topic_id: &str,
        anchor_field: &str,
        anchor: DateTime<Utc>,
    ) {
        let mut conn = open_outputs_db(user_id, persona_id, key_hex_str)
            .await
            .unwrap();
        sqlx::query("UPDATE topics SET extra_metadata = ? WHERE id = ?")
            .bind(serde_json::json!({ anchor_field: anchor.to_rfc3339() }).to_string())
            .bind(topic_id)
            .execute(&mut conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn db_composed_focus_schedule_trigger_not_yet_active_parks_awaiting_schedule() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "sched-user";
        let persona_id = "sched-persona";
        let key_hex_str = RESUME_TEST_KEY_HEX;
        let (pool, topic_id) =
            seed_db_composed_focus_with_schedule_trigger(user_id, persona_id, key_hex_str).await;

        // Anchor 2 hours in the future, offset '+0' -- trigger.is_active()
        // is false, so the very first execute() iteration must park, never
        // reaching execute_step() (no model call, matching this test's own
        // "no ignore needed" scope).
        set_topic_anchor(
            user_id,
            persona_id,
            key_hex_str,
            &topic_id,
            "ship_date",
            Utc::now() + Duration::hours(2),
        )
        .await;

        let focus_run_id = uuid::Uuid::new_v4().to_string();
        {
            let mut conn = open_outputs_db(user_id, persona_id, key_hex_str)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
                 VALUES (?, 'sched-focus', 'paused', 0, 0, ?, 'hello', ?)",
            )
            .bind(&focus_run_id)
            .bind(&topic_id)
            .bind(now())
            .execute(&mut conn)
            .await
            .unwrap();
        }

        let scheduler = Arc::new(ConductorScheduler::new());
        let mut run: FocusRun = rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            focus_run_id.clone(),
            pool.clone(),
            scheduler,
            Some(key_hex_str.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("rehydrate_focus_run must load the DB-composed Focus and succeed");

        // Proves load_focus_definition_from_db() actually ran (not a
        // fallback to a .focus YAML file, which has no file named
        // 'sched-focus') and that schedule_trigger parsed correctly.
        let step = &run.focus_def.as_ref().unwrap().steps[0];
        assert_eq!(step.action_id, "step_a");
        assert_eq!(step.block_stable_id, None);
        assert_eq!(
            step.schedule_trigger.as_ref().unwrap().anchor_field,
            "ship_date"
        );

        let result = run
            .resume_execution()
            .await
            .expect("resume_execution must succeed even when parking");
        assert_eq!(result.status, "awaiting_schedule");

        // The ledger row (items.id=574 piece (c)) exists with scheduled_for
        // set -- exactly what conductor::scheduled_sweep's query needs.
        let mut conn = open_outputs_db(user_id, persona_id, key_hex_str)
            .await
            .unwrap();
        let scheduled_for: Option<String> = sqlx::query_scalar(
            "SELECT scheduled_for FROM focus_run_steps
             WHERE focus_run_id = ? AND action_id = 'step_a' AND status != 'discarded'",
        )
        .bind(&focus_run_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert!(
            scheduled_for.is_some(),
            "the gate must set scheduled_for before parking"
        );
        drop(conn);

        // The sweep's own read side must NOT surface this run yet -- the
        // anchor is still 2 hours out.
        let due = crate::persistence::output_store::list_due_scheduled_focus_runs(
            user_id,
            persona_id,
            key_hex_str,
            &now(),
        )
        .await
        .unwrap();
        assert!(
            !due.contains(&focus_run_id),
            "must not be due while the anchor is still in the future"
        );

        // Simulate wall-clock time passing: the gate wrote scheduled_for as
        // a snapshot (anchor+offset) at park time -- the sweep's query
        // reads that persisted column, not a live re-evaluation of the
        // Topic's anchor, so simulating "later" means advancing
        // scheduled_for directly, exactly what a real clock tick would do
        // to the comparison `scheduled_for <= now()` without anyone having
        // touched the Topic at all. A fresh rehydrate must then resume AT
        // the same step index (0) -- not skip past it -- confirming the
        // resume-index fix (rehydrate_focus_run's status=='awaiting_schedule'
        // arm) actually holds against a real checkpoint written by the real
        // gate above, not a hand-constructed one.
        {
            let mut conn = open_outputs_db(user_id, persona_id, key_hex_str)
                .await
                .unwrap();
            sqlx::query(
                "UPDATE focus_run_steps SET scheduled_for = ?
                 WHERE focus_run_id = ? AND action_id = 'step_a'",
            )
            .bind((Utc::now() - Duration::hours(2)).to_rfc3339())
            .bind(&focus_run_id)
            .execute(&mut conn)
            .await
            .unwrap();
        }

        let due_after = crate::persistence::output_store::list_due_scheduled_focus_runs(
            user_id,
            persona_id,
            key_hex_str,
            &now(),
        )
        .await
        .unwrap();
        assert!(
            due_after.contains(&focus_run_id),
            "must be due once the anchor has passed"
        );

        let scheduler2 = Arc::new(ConductorScheduler::new());
        let run2: FocusRun = rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            focus_run_id.clone(),
            pool.clone(),
            scheduler2,
            Some(key_hex_str.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("second rehydrate must succeed");
        assert_eq!(
            run2.current_step, 0,
            "awaiting_schedule must resume AT the checkpointed step, not past it -- \
             see rehydrate_focus_run()'s resume-index derivation"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// Full completion proof, requiring a real Ollama instance at
    /// OllamaClient's default address (127.0.0.1:21434, QR's own sidecar
    /// port) to actually answer the "quick_response" model call once the gate lets
    /// step_a through. #[ignore]d for the same reason providers::
    /// ocr_eval's live eval tests are: plain `cargo test` (the CI gate)
    /// must not depend on an external service. Run manually with
    /// `cargo test -- --ignored db_composed_focus_schedule_trigger_active_completes_run`.
    #[tokio::test]
    #[ignore]
    async fn db_composed_focus_schedule_trigger_active_completes_run() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let user_id = "sched-user-2";
        let persona_id = "sched-persona-2";
        let key_hex_str = RESUME_TEST_KEY_HEX;
        let (pool, topic_id) =
            seed_db_composed_focus_with_schedule_trigger(user_id, persona_id, key_hex_str).await;

        // Anchor already in the past -- trigger.is_active() is true on the
        // very first execute() iteration, so this run never parks at all.
        set_topic_anchor(
            user_id,
            persona_id,
            key_hex_str,
            &topic_id,
            "ship_date",
            Utc::now() - Duration::hours(2),
        )
        .await;

        let focus_run_id = uuid::Uuid::new_v4().to_string();
        {
            let mut conn = open_outputs_db(user_id, persona_id, key_hex_str)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
                 VALUES (?, 'sched-focus', 'paused', 0, 0, ?, 'the scheduler', ?)",
            )
            .bind(&focus_run_id)
            .bind(&topic_id)
            .bind(now())
            .execute(&mut conn)
            .await
            .unwrap();
        }

        let scheduler = Arc::new(ConductorScheduler::new());
        let mut run: FocusRun = rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            focus_run_id.clone(),
            pool.clone(),
            scheduler,
            Some(key_hex_str.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("rehydrate_focus_run must succeed");

        let result = run
            .resume_execution()
            .await
            .expect("resume_execution must complete the run against a real local model");
        // Phase 5 OUTPUT lands at 'awaiting_feedback' (Phase 6 FEEDBACK is
        // a separate, later paste-back step, out of scope here) -- the
        // point of this assertion is that it got there at all, through
        // ordinary execute_step()/StepExecutor, not stuck at
        // 'awaiting_schedule' or any other pause.
        assert_eq!(
            result.status, "awaiting_feedback",
            "an already-active schedule_trigger step must run and finish normally, \
             exactly like any plain step -- proves the gate is not a bypass of \
             ordinary execute_step()/StepExecutor"
        );
        assert!(
            result.output_content.is_some(),
            "the real model call must have produced content"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -- items.id=129: block handler registry, LOAD validation, dispatch ----

    /// A migrated shared.db pool for the block LOAD tests. Caller holds the
    /// data-root guard (with_temp_data_root).
    async fn block_load_pool() -> sqlx::SqlitePool {
        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migration must succeed in test setup");
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
            &crate::providers::utils::db_path_shared(),
        ))
        .await
        .expect("shared.db pool must connect")
    }

    /// One composition-authored Focus with a single block step citing
    /// `block_id`, customization `customization` (raw text, so a test can
    /// store invalid JSON). Foreign keys are switched off on the seeding
    /// connection only, so a row citing an id absent from the mirror can be
    /// stored and the loader's own check is what rejects it.
    async fn seed_block_focus(
        pool: &sqlx::SqlitePool,
        focus_id: &str,
        block_id: &str,
        customization: &str,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO focuses
                (focus_id, display_name, description, version, max_routing_tier,
                 output_type, suggest_in_focuses, multi_source_validation,
                 generic_title_template, status, created_at, updated_at)
             VALUES (?, 'Block Test Focus', '', '1.0', 'local_only',
                     'general', '[]', 0, 'Hidden item', 'shipped',
                     datetime('now'), datetime('now'))",
        )
        .bind(focus_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        let comp_id = format!("comp-{focus_id}");
        sqlx::query(
            "INSERT INTO focus_block_compositions
                (id, focus_id, action_id, block_stable_id, sequence_index,
                 created_at, updated_at)
             VALUES (?, ?, 'quality_check', ?, 0, datetime('now'), datetime('now'))",
        )
        .bind(&comp_id)
        .bind(focus_id)
        .bind(block_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focus_block_customization
                (id, composition_id, persona_id, customization, created_at, updated_at)
             VALUES (?, ?, NULL, ?, datetime('now'), datetime('now'))",
        )
        .bind(format!("cust-{focus_id}"))
        .bind(&comp_id)
        .bind(customization)
        .execute(&mut *conn)
        .await
        .unwrap();
        drop(conn);
        // A block step may not be last, so every seeded Focus gets an
        // ordinary local step after it.
        seed_plain_step(
            pool,
            focus_id,
            "after_block",
            1,
            serde_json::json!({"routing_tier": 1, "prompt_template": "Refine {draft_output}"}),
        )
        .await;
    }

    /// An ordinary (block_stable_id NULL) composition step at `seq`.
    async fn seed_plain_step(
        pool: &sqlx::SqlitePool,
        focus_id: &str,
        action_id: &str,
        seq: i64,
        customization: serde_json::Value,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let comp_id = format!("comp-{focus_id}-{action_id}");
        sqlx::query(
            "INSERT INTO focus_block_compositions
                (id, focus_id, action_id, block_stable_id, sequence_index,
                 created_at, updated_at)
             VALUES (?, ?, ?, NULL, ?, datetime('now'), datetime('now'))",
        )
        .bind(&comp_id)
        .bind(focus_id)
        .bind(action_id)
        .bind(seq)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focus_block_customization
                (id, composition_id, persona_id, customization, created_at, updated_at)
             VALUES (?, ?, NULL, ?, datetime('now'), datetime('now'))",
        )
        .bind(format!("cust-{focus_id}-{action_id}"))
        .bind(&comp_id)
        .bind(customization.to_string())
        .execute(&mut *conn)
        .await
        .unwrap();
    }

    fn good_cb06_json() -> String {
        serde_json::json!({
            "input_var": "draft_output",
            "output_var": "quality_verdict",
            "criteria": [
                {"name": "has_content", "kind": "non_empty"},
                {"name": "long_enough", "kind": "min_length", "min_length": 10}
            ],
            "on_fail": "advisory"
        })
        .to_string()
    }

    fn load_err_text(r: Result<Option<FocusDefinition>, LifecycleError>) -> String {
        match r {
            Err(LifecycleError::ValidationFailed(m)) => m,
            other => panic!("expected a LOAD ValidationFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn block_load_unknown_block_fails_on_mirror_membership() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            seed_block_focus(&pool, "unk", "not-a-block", "{}").await;
            let m = load_err_text(load_focus_definition_from_db(&pool, "unk").await);
            assert!(m.contains("'not-a-block'"), "{m}");
            assert!(m.contains("building_blocks mirror"), "{m}");
            assert!(!m.contains("no compiled-in handler"), "{m}");

            // A mirror row that is not inline_composable fails the same check.
            sqlx::query(
                "INSERT INTO building_blocks
                    (stable_id, display_name, invocation_mode, created_at, updated_at)
                 VALUES ('test-gw', 'gateway', 'standing_gateway',
                         datetime('now'), datetime('now'))",
            )
            .execute(&pool)
            .await
            .unwrap();
            seed_block_focus(&pool, "gw", "test-gw", "{}").await;
            let m = load_err_text(load_focus_definition_from_db(&pool, "gw").await);
            assert!(m.contains("building_blocks mirror"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn block_load_cataloged_block_without_handler_fails_at_load() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            // cb-02 and cb-10 are in the mirror as inline_composable and have
            // no handler: valid catalog data, not runnable.
            for id in ["cb-02", "cb-10", "cb-01"] {
                let focus = format!("nohandler-{id}");
                seed_block_focus(&pool, &focus, id, "{}").await;
                let m = load_err_text(load_focus_definition_from_db(&pool, &focus).await);
                assert!(m.contains(&format!("'{id}'")), "{m}");
                assert!(m.contains("no compiled-in handler"), "{m}");
                assert!(
                    !m.contains("building_blocks mirror"),
                    "membership and handler errors must be distinct: {m}"
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn block_load_bad_cb06_customization_fails_at_load() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            let mut with_extra: serde_json::Value =
                serde_json::from_str(&good_cb06_json()).unwrap();
            with_extra["surprise"] = serde_json::json!(true);
            let mut retry: serde_json::Value = serde_json::from_str(&good_cb06_json()).unwrap();
            retry["on_fail"] = serde_json::json!("retry");
            let cases = [
                ("unknown-key", with_extra.to_string()),
                ("on-fail-retry", retry.to_string()),
                ("not-json", "{not json".to_owned()),
                ("empty-object", "{}".to_owned()),
            ];
            for (name, json) in cases {
                let focus = format!("bad-{name}");
                seed_block_focus(&pool, &focus, "cb-06", &json).await;
                let m = load_err_text(load_focus_definition_from_db(&pool, &focus).await);
                assert!(m.contains("customization"), "{name}: {m}");
                assert!(m.contains("quality_check"), "{name}: {m}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn block_load_good_cb06_loads_as_local_only_block_step() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            seed_block_focus(&pool, "good", "cb-06", &good_cb06_json()).await;
            let def = load_focus_definition_from_db(&pool, "good")
                .await
                .unwrap()
                .expect("focus row exists");
            let step = &def.steps[0];
            assert_eq!(step.block_stable_id.as_deref(), Some("cb-06"));
            assert!(step.block_customization.is_some());
            assert_eq!(step.routing_tier, ExternalAccess::LocalOnly);
            assert_eq!(step.external_access_override, None);
            assert!(!step.requires_user_handoff);
        })
        .await;
    }

    #[tokio::test]
    async fn block_load_placement_rules() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;

            // Last step: rejected.
            seed_block_focus(&pool, "last", "cb-06", &good_cb06_json()).await;
            sqlx::query("DELETE FROM focus_block_compositions WHERE id = 'comp-last-after_block'")
                .execute(&pool)
                .await
                .unwrap();
            let m = load_err_text(load_focus_definition_from_db(&pool, "last").await);
            assert!(m.contains("final step"), "{m}");

            // Directly before an external (Tier 2) step: rejected.
            seed_block_focus(&pool, "ext", "cb-06", &good_cb06_json()).await;
            sqlx::query("DELETE FROM focus_block_compositions WHERE id = 'comp-ext-after_block'")
                .execute(&pool)
                .await
                .unwrap();
            seed_plain_step(
                &pool,
                "ext",
                "tier2_step",
                1,
                serde_json::json!({"routing_tier": 2, "prompt_template": "x"}),
            )
            .await;
            let m = load_err_text(load_focus_definition_from_db(&pool, "ext").await);
            assert!(m.contains("external or handoff"), "{m}");

            // Directly before a handoff step: rejected.
            seed_block_focus(&pool, "hand", "cb-06", &good_cb06_json()).await;
            sqlx::query("DELETE FROM focus_block_compositions WHERE id = 'comp-hand-after_block'")
                .execute(&pool)
                .await
                .unwrap();
            seed_plain_step(
                &pool,
                "hand",
                "handoff_step",
                1,
                serde_json::json!({"routing_tier": 1, "requires_user_handoff": true,
                                   "prompt_template": "x"}),
            )
            .await;
            let m = load_err_text(load_focus_definition_from_db(&pool, "hand").await);
            assert!(m.contains("external or handoff"), "{m}");

            // After an external step and before a local one (the Writing
            // Assistant shape): accepted.
            seed_block_focus(&pool, "ok", "cb-06", &good_cb06_json()).await;
            seed_plain_step(
                &pool,
                "ok",
                "tier2_step",
                -1,
                serde_json::json!({"routing_tier": 2, "prompt_template": "x"}),
            )
            .await;
            let def = load_focus_definition_from_db(&pool, "ok")
                .await
                .unwrap()
                .unwrap();
            let ids: Vec<&str> = def.steps.iter().map(|s| s.action_id.as_str()).collect();
            assert_eq!(ids, ["tier2_step", "quality_check", "after_block"]);
        })
        .await;
    }

    #[tokio::test]
    async fn block_step_dispatch_records_verdict_on_the_track() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            seed_block_focus(&pool, "disp", "cb-06", &good_cb06_json()).await;
            let def = load_focus_definition_from_db(&pool, "disp")
                .await
                .unwrap()
                .unwrap();
            let step = def.steps[0].clone();

            let mut run = tier3_ready_run(false);
            run.focus_def = Some(def);
            let tt = run.task_track.as_mut().unwrap();
            tt.add_step(TaskStep {
                action_id: "draft_writing".to_owned(),
                output_var: Some("draft_output".to_owned()),
                content: "short".to_owned(),
                sensitivity_severity: 2,
                routing_tier_used: 2,
                personal_flagged: false,
                audit_unavailable: false,
                truncated: false,
                producer: None,
            });

            let failure = run.execute_step(&step, 0).await.expect("block step runs");
            assert!(
                failure.is_none(),
                "an advisory block never reports a failure"
            );

            let tt = run.task_track.as_ref().unwrap();
            assert_eq!(tt.steps().len(), 2);
            // The assessed output is untouched.
            assert_eq!(tt.get_output("draft_output"), Some("short"));
            let verdict = tt.get_output("quality_verdict").expect("verdict recorded");
            assert!(verdict.contains("not passed"), "{verdict}");
            assert!(verdict.contains("long_enough"), "{verdict}");
            assert!(!verdict.contains("short"), "no draft text: {verdict}");
            // The block step does not raise the sensitivity ceiling.
            assert_eq!(tt.sensitivity_ceiling(), 2);
            let recorded = tt.steps().last().unwrap();
            assert_eq!(recorded.action_id, "quality_check");
            assert_eq!(recorded.routing_tier_used, 1);
        })
        .await;
    }

    /// A block ActionDefinition built by hand (the loader's own output shape).
    fn hand_built_cb06_step() -> ActionDefinition {
        let mut step = single_tier3_step_focus_def().steps[0].clone();
        step.action_id = "quality_check".to_owned();
        step.display_name = "quality_check".to_owned();
        step.routing_tier = ExternalAccess::LocalOnly;
        step.external_access_override = None;
        step.requires_user_handoff = false;
        step.block_stable_id = Some("cb-06".to_owned());
        step.block_customization = Some(serde_json::from_str(&good_cb06_json()).unwrap());
        step
    }

    fn draft_step(content: &str) -> TaskStep {
        TaskStep {
            action_id: "draft_writing".to_owned(),
            output_var: Some("draft_output".to_owned()),
            content: content.to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 2,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        }
    }

    #[tokio::test]
    async fn block_step_emits_no_start_or_complete_event() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            let mut def = single_tier3_step_focus_def();
            def.steps = vec![hand_built_cb06_step()];
            run.focus_def = Some(def);
            run.task_track
                .as_mut()
                .unwrap()
                .add_step(draft_step("the assessed draft"));

            let r = run.execute().await.expect("execute must not error");
            assert!(r.is_none(), "all steps done, nothing parked: {r:?}");

            // The step ran and is on the track for later steps ...
            let tt = run.task_track.as_ref().unwrap();
            assert!(tt.get_output("quality_verdict").is_some());
            // ... but nothing was emitted for it.
            let emitted = run.emitted_for_test.lock().unwrap();
            assert!(
                emitted.is_empty(),
                "a block step must emit no start or complete event, got {emitted:?}"
            );
        })
        .await;
    }

    /// items.id=906: the draft check's {user_input} source in a run is the user's
    /// messages alone. A number only the assistant said is not support.
    #[tokio::test]
    async fn a_block_row_reads_the_users_messages_and_no_assistant_turn() {
        with_temp_data_root(async {
            let mut counts = Vec::new();
            for said_by_user in ["we met", "14 people came"] {
                let mut run = tier3_ready_run(false);
                run.user_input = format!("User: {said_by_user}\nAssistant: 14 people came\n");
                run.set_user_messages(vec![said_by_user.to_owned()]);
                let mut step = hand_built_cb06_step();
                step.declared_inputs = vec!["user_input".to_owned()];
                let mut config: serde_json::Value =
                    serde_json::from_str(&good_cb06_json()).unwrap();
                config["criteria"] = serde_json::json!([]);
                config["draft_check"] = serde_json::json!({
                    "document_type": "essay_section", "emit": "report", "attempt": 1,
                    "sources": [{"var": "user_input", "weight": 0.0}]
                });
                step.block_customization = Some(config);
                let mut def = single_tier3_step_focus_def();
                def.steps = vec![step];
                run.focus_def = Some(def);
                run.task_track
                    .as_mut()
                    .unwrap()
                    .add_step(draft_step("There were 14 people."));
                assert!(run.execute().await.unwrap().is_none());
                let report = run
                    .task_track
                    .as_ref()
                    .unwrap()
                    .get_output("quality_verdict");
                counts.push(report.unwrap().contains("unsupported"));
            }
            assert_eq!(counts, [true, false]);
        })
        .await;
    }

    /// items.id=906: a run that was not handed the messages (a resumed one) reads them
    /// back from the stored user turns.
    #[test]
    fn a_resumed_run_reads_the_messages_from_the_stored_user_turns() {
        let mut run = tier3_ready_run(false);
        run.external_input = "User: a note\nUser: to Ana\n".to_owned();
        assert_eq!(run.user_messages(), ["a note", "to Ana"]);
        run.set_user_messages(vec!["User: kept".to_owned()]);
        assert_eq!(run.user_messages(), ["User: kept"]);
    }

    /// items.id=906: the reply brief_put parses is not sent to the live view; the
    /// step's name is. The same row with nothing parsing it sends its reply.
    #[tokio::test]
    async fn a_reply_a_store_writer_parses_is_not_sent_to_the_live_view() {
        use crate::providers::loopback_test_server::{Canned, LoopbackServer};
        with_temp_data_root(async {
            let reply = r#"{"response":"{\"task\":\"a note\"}","done":true,"model":"stub"}"#;
            let server = LoopbackServer::start(vec![Canned::json(200, reply); 2]);
            let port: u16 = server.base().rsplit(':').next().unwrap().parse().unwrap();
            crate::ollama_sidecar::force_trust_for_test(true);
            let _port = crate::ollama_sidecar::ForcedPortGuard::set(port);
            let mut sent = Vec::new();
            for parsed in [true, false] {
                let mut steps = vec![local_step("read", "Read it.", Some("brief_json"))];
                if parsed {
                    steps.push(writer_step(
                        "keep",
                        "brief_put",
                        Some("brief_state"),
                        serde_json::json!({"value": "brief_json"}),
                        None,
                    ));
                }
                let mut run = writer_run(steps, Some("chat-live"), &[]);
                // The writer itself may refuse this bare run; the event is sent first.
                let _ = run.execute().await;
                let done = run
                    .emitted_for_test
                    .lock()
                    .unwrap()
                    .iter()
                    .rfind(|p| p.step_display_name.as_deref() == Some("read"))
                    .map(|p| p.step_content.clone());
                sent.push(done.expect("the step is announced"));
            }
            crate::ollama_sidecar::force_trust_for_test(false);
            assert_eq!(sent, [None, Some(r#"{"task":"a note"}"#.to_owned())]);
        })
        .await;
    }

    /// Control for the test above: the recorder does see an ordinary step's
    /// boundary event, so an empty record for a block step is meaningful.
    #[tokio::test]
    async fn ordinary_step_boundary_is_recorded_by_the_same_recorder() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            let r = run.execute().await.unwrap();
            assert_eq!(r.unwrap().status, "awaiting_user");
            let emitted = run.emitted_for_test.lock().unwrap();
            assert!(
                emitted
                    .iter()
                    .any(|p| p.status == "running"
                        && p.step_display_name.as_deref() == Some("Step A")),
                "an ordinary step announces its start: {emitted:?}"
            );
        })
        .await;
    }

    #[test]
    fn block_steps_are_absent_from_the_extraction_input() {
        let mut def = single_tier3_step_focus_def();
        let mut plain_a = def.steps[0].clone();
        plain_a.action_id = "draft_writing".to_owned();
        let mut plain_b = def.steps[0].clone();
        plain_b.action_id = "voice_transform".to_owned();
        def.steps = vec![plain_a, hand_built_cb06_step(), plain_b];

        let mut tt = TaskTrack::new();
        tt.add_step(draft_step("the draft"));
        tt.add_step(TaskStep {
            action_id: "quality_check".to_owned(),
            output_var: Some("quality_verdict".to_owned()),
            content: "Quality check (advisory): passed.".to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        tt.add_step(TaskStep {
            action_id: "voice_transform".to_owned(),
            output_var: Some("final_output".to_owned()),
            content: "the refined draft".to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });

        let out = extraction_step_outputs(&tt, &def);
        assert_eq!(
            out,
            vec![
                ("draft_writing".to_owned(), "the draft".to_owned()),
                ("voice_transform".to_owned(), "the refined draft".to_owned()),
            ]
        );
        // With no block step in the Focus, nothing is filtered.
        let mut plain_def = single_tier3_step_focus_def();
        plain_def.steps[0].action_id = "quality_check".to_owned();
        assert_eq!(extraction_step_outputs(&tt, &plain_def).len(), 3);
    }

    #[tokio::test]
    async fn block_step_with_no_handler_is_a_validation_error_not_a_panic() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            let mut step = single_tier3_step_focus_def().steps[0].clone();
            step.block_stable_id = Some("cb-02".to_owned());
            step.block_customization = Some(serde_json::json!({}));
            let err = run.execute_step(&step, 0).await.unwrap_err();
            assert!(
                matches!(&err, LifecycleError::ValidationFailed(m) if m.contains("no compiled-in handler")),
                "{err:?}"
            );
        })
        .await;
    }

    // -- items.id=129: Writing Assistant on the DB composition path ---------

    const WRITING_ASSISTANT_FOCUS: &str =
        include_str!("../../../app/core_artifacts/focuses/writing-assistant.focus");

    /// items.id=903: the Writing Assistant's enumerated guard paths (constraint 5).
    const WRITING_ASSISTANT_PATHS: usize = 180;

    /// The seeded writing-assistant row, loaded through the DB path only (no
    /// bundled-file cross-check).
    async fn seeded_wa(pool: &sqlx::SqlitePool) -> FocusDefinition {
        load_focus_definition_from_db(pool, "writing-assistant")
            .await
            .expect("seeded writing-assistant must load")
            .expect("shared_038 seeds a writing-assistant row")
    }

    /// items.id=908: the voice step runs for a voice profile or a voice setting the
    /// user changed; otherwise the draft is handed on unchanged with no model call.
    #[tokio::test]
    async fn the_voice_step_runs_only_for_a_profile_or_a_changed_setting() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            let def = seeded_wa(&pool).await;
            let voice = def
                .steps
                .iter()
                .find(|s| s.action_id == "draft_voice")
                .unwrap()
                .clone();
            let draft = def
                .steps
                .iter()
                .find(|s| s.action_id == "draft")
                .unwrap()
                .clone();
            let registry = crate::conductor::model_block::document_type::registry().unwrap();
            let shipped = registry
                .document_type("rma_letter")
                .unwrap()
                .settings
                .clone();
            let run_with = |tone: Option<&str>, profile: &[(&str, Option<&str>)]| {
                let mut run = run_with_persona("p");
                run.focus_def = Some(def.clone());
                let mut settings = shipped.clone();
                if let Some(t) = tone {
                    settings.tone = t.to_owned();
                }
                run.launch.settings = Some(settings);
                run.launch.document_type = Some("rma_letter".to_owned());
                let mut personal = PersonalTrack::new();
                personal
                    .set_voice_rows(
                        profile
                            .iter()
                            .map(|(value, document_type)| crate::conductor::types::VoiceRow {
                                precedence: 0,
                                document_type: document_type.map(str::to_owned),
                                attribute: "tone".to_owned(),
                                value: (*value).to_owned(),
                            })
                            .collect(),
                    )
                    .unwrap();
                run.personal_track = Some(personal);
                let mut track = TaskTrack::new();
                track.add_step(TaskStep {
                    action_id: "draft".to_owned(),
                    output_var: Some("draft_text".to_owned()),
                    content: "Dear Ana".to_owned(),
                    sensitivity_severity: 3,
                    routing_tier_used: 1,
                    personal_flagged: true,
                    audit_unavailable: false,
                    truncated: true,
                    producer: None,
                });
                run.task_track = Some(track);
                run
            };

            let mut plain = run_with(None, &[]);
            assert!(plain.pass_voice_step_on(&voice));
            let track = plain.task_track.as_ref().unwrap();
            assert_eq!(track.get_output("final_text"), Some("Dear Ana"));
            // What the draft carried, the handed-on copy carries.
            let last = track.steps().last().unwrap();
            assert_eq!(last.action_id, "draft_voice");
            assert_eq!(last.sensitivity_severity, 3);
            assert!(last.personal_flagged && last.truncated);

            // A row for another document type is not this run's profile.
            assert!(run_with(None, &[("dry", Some("essay_section"))]).pass_voice_step_on(&voice));
            for mut voiced in [
                run_with(None, &[("dry", None)]),
                run_with(None, &[("dry", Some("rma_letter"))]),
                run_with(Some("warm"), &[]),
            ] {
                assert!(!voiced.pass_voice_step_on(&voice));
                assert_eq!(voiced.task_track.unwrap().get_output("final_text"), None);
            }
            assert!(!run_with(None, &[]).pass_voice_step_on(&draft));
        })
        .await;
    }

    /// items.id=903: the .focus file is display metadata and a local fallback. The DB
    /// row keeps the file's display fields and ceiling (the drift and the stricter-tier
    /// cross-check rely on both), and the file's one step is local.
    #[tokio::test]
    async fn writing_assistant_db_focus_keeps_the_files_display_fields_and_ceiling() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            let db = seeded_wa(&pool).await;
            let yaml = parse_focus_text(WRITING_ASSISTANT_FOCUS).expect("file parses");
            assert_eq!(db.focus_id, yaml.focus_id);
            assert_eq!(db.display_name, yaml.display_name);
            assert_eq!(db.description, yaml.description);
            assert_eq!(db.version, yaml.version);
            assert_eq!(db.max_routing_tier, yaml.max_routing_tier);
            assert_eq!(db.max_routing_tier, ExternalAccess::AnonymousRequired);
            assert_eq!(db.output_type, yaml.output_type);
            assert_eq!(yaml.steps.len(), 1);
            assert_eq!(yaml.steps[0].routing_tier, ExternalAccess::LocalOnly);
            assert!(
                yaml.steps[0].external_access_override.is_none()
                    || yaml.steps[0].external_access_override == Some(ExternalAccess::LocalOnly)
            );
        })
        .await;
    }

    /// items.id=903 constraints 5 to 7: every Writing Assistant step is local, no step
    /// names {persona_context}, every recorded variable is token-shaped, the only rows
    /// that read {user_input} are the local brief, draft, quick-draft and revise rows, no
    /// launch name reaches any template, and the old external draft step is gone.
    #[tokio::test]
    async fn writing_assistant_is_local_and_reads_the_request_only_where_planned() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            let db = seeded_wa(&pool).await;
            assert!(db
                .steps
                .iter()
                .all(|s| s.routing_tier == ExternalAccess::LocalOnly && !s.requires_user_handoff));
            let mut reads_request: Vec<&str> = db
                .steps
                .iter()
                .filter(|s| {
                    crate::conductor::executor::find_tokens(&s.prompt_template)
                        .iter()
                        .any(|t| t == "user_input")
                })
                .map(|s| s.action_id.as_str())
                .collect();
            reads_request.sort_unstable();
            assert_eq!(
                reads_request,
                [
                    "brief",
                    "draft",
                    "high_revise",
                    "once_draft",
                    "quick_draft",
                    "revise",
                    "section_draft"
                ]
            );
            for s in &db.steps {
                let names = crate::conductor::executor::find_tokens(&s.prompt_template);
                assert!(
                    !names.iter().any(|t| t == "persona_context"),
                    "{}",
                    s.action_id
                );
                for launch in crate::conductor::bound_spec::LAUNCH_NAMES {
                    assert!(
                        !names.iter().any(|t| t == launch),
                        "{}: {launch}",
                        s.action_id
                    );
                }
            }
            assert!(row_output_vars(&db.steps)
                .iter()
                .flatten()
                .all(|v| crate::conductor::executor::is_token_name(v)));
            assert!(db.steps.iter().all(|s| s.action_id != "draft_writing"));
        })
        .await;
    }

    /// RUNTIME CROSS-CHECK: load_focus_definition takes the stricter of the DB
    /// row's tier and the bundled file's, for a shipped focus_id.
    #[tokio::test]
    async fn loader_takes_the_stricter_of_db_and_bundled_tier_for_a_shipped_focus() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;

            // Seeded row agrees with the file.
            let def = load_focus_definition(&pool, "writing-assistant").await.unwrap();
            assert_eq!(def.max_routing_tier, ExternalAccess::AnonymousRequired);
            assert_eq!(def.steps.len(), 26);

            // A widened DB row cannot widen the Focus.
            sqlx::query("UPDATE focuses SET max_routing_tier = 'unrestricted' WHERE focus_id = 'writing-assistant'")
                .execute(&pool)
                .await
                .unwrap();
            let def = load_focus_definition(&pool, "writing-assistant").await.unwrap();
            assert_eq!(def.max_routing_tier, ExternalAccess::AnonymousRequired);

            // A stricter DB row narrows it.
            sqlx::query("UPDATE focuses SET max_routing_tier = 'local_only' WHERE focus_id = 'writing-assistant'")
                .execute(&pool)
                .await
                .unwrap();
            let def = load_focus_definition(&pool, "writing-assistant").await.unwrap();
            assert_eq!(def.max_routing_tier, ExternalAccess::LocalOnly);

            // A composition-authored Focus with no bundled file has no .focus
            // reference, but items.id=878's manifest holds it to the most
            // restrictive tier because it has no manifest entry either.
            seed_block_focus(&pool, "no-bundled-file", "cb-06", &good_cb06_json()).await;
            sqlx::query("UPDATE focuses SET max_routing_tier = 'unrestricted' WHERE focus_id = 'no-bundled-file'")
                .execute(&pool)
                .await
                .unwrap();
            let def = load_focus_definition(&pool, "no-bundled-file").await.unwrap();
            assert_eq!(def.max_routing_tier, ExternalAccess::LocalOnly);
        })
        .await;
    }
    // -- items.id=878: guards on composition rows (G1) ----------------------

    /// One composition row for seed_guarded_focus(): (action_id, block id,
    /// guard (var, op, value), customization JSON).
    struct GRow {
        id: String,
        block: Option<&'static str>,
        guard: Option<(&'static str, &'static str, Option<&'static str>)>,
        custom: String,
    }

    /// An ordinary local step recording `out`.
    fn gplain(
        id: &str,
        out: Option<&str>,
        guard: Option<(&'static str, &'static str, Option<&'static str>)>,
    ) -> GRow {
        let mut c = serde_json::json!({"routing_tier": 1, "prompt_template": "x"});
        if let Some(o) = out {
            c["output_var"] = serde_json::json!(o);
        }
        GRow {
            id: id.to_owned(),
            block: None,
            guard,
            custom: c.to_string(),
        }
    }

    /// An ordinary EXTERNAL (tier 2) step.
    fn gext(id: &str) -> GRow {
        GRow {
            id: id.to_owned(),
            block: None,
            guard: None,
            custom: serde_json::json!({"routing_tier": 2, "prompt_template": "x"}).to_string(),
        }
    }

    /// A cb-06 block step recording `out`.
    fn gblock(
        id: &str,
        out: &str,
        guard: Option<(&'static str, &'static str, Option<&'static str>)>,
    ) -> GRow {
        GRow {
            id: id.to_owned(),
            block: Some("cb-06"),
            guard,
            custom: serde_json::json!({
                "input_var": "draft_output",
                "output_var": out,
                "criteria": [{"name": "has_content", "kind": "non_empty"}],
                "on_fail": "advisory"
            })
            .to_string(),
        }
    }

    /// Seeds a Focus whose rows (in order) carry their guard columns.
    async fn seed_guarded_focus(pool: &sqlx::SqlitePool, focus_id: &str, rows: Vec<GRow>) {
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query(
            "INSERT INTO focuses
                (focus_id, display_name, description, version, max_routing_tier,
                 output_type, suggest_in_focuses, multi_source_validation,
                 generic_title_template, status, created_at, updated_at)
             VALUES (?, 'Guard Test Focus', '', '1.0', 'local_only',
                     'general', '[]', 0, 'Hidden item', 'shipped',
                     datetime('now'), datetime('now'))",
        )
        .bind(focus_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        for (seq, row) in rows.iter().enumerate() {
            let comp_id = format!("comp-{focus_id}-{}", row.id);
            let (gv, go, gval) = match row.guard {
                Some((v, o, val)) => (Some(v), Some(o), val),
                None => (None, None, None),
            };
            sqlx::query(
                "INSERT INTO focus_block_compositions
                    (id, focus_id, action_id, block_stable_id, sequence_index,
                     guard_var, guard_op, guard_value, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, datetime('now'), datetime('now'))",
            )
            .bind(&comp_id)
            .bind(focus_id)
            .bind(&row.id)
            .bind(row.block)
            .bind(seq as i64)
            .bind(gv)
            .bind(go)
            .bind(gval)
            .execute(&mut *conn)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO focus_block_customization
                    (id, composition_id, persona_id, customization, created_at, updated_at)
                 VALUES (?, ?, NULL, ?, datetime('now'), datetime('now'))",
            )
            .bind(format!("cust-{comp_id}"))
            .bind(&comp_id)
            .bind(&row.custom)
            .execute(&mut *conn)
            .await
            .unwrap();
        }
    }

    async fn guarded_load_err(focus_id: &str, rows: Vec<GRow>) -> String {
        let pool = block_load_pool().await;
        seed_guarded_focus(&pool, focus_id, rows).await;
        load_err_text(load_focus_definition_from_db(&pool, focus_id).await)
    }

    #[tokio::test]
    async fn guard_load_unknown_variable_fails_with_its_own_message() {
        with_temp_data_root(async {
            let m = guarded_load_err(
                "g-unk",
                vec![
                    gplain("a", Some("x"), None),
                    gplain("b", None, Some(("nope", "present", None))),
                ],
            )
            .await;
            assert!(m.contains("step 'b'"), "{m}");
            assert!(m.contains("'nope'"), "{m}");
            assert!(m.contains("unknown variable"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn guard_load_variable_from_a_later_row_is_unknown() {
        with_temp_data_root(async {
            let m = guarded_load_err(
                "g-later",
                vec![
                    gplain("b", None, Some(("x", "present", None))),
                    gplain("a", Some("x"), None),
                ],
            )
            .await;
            assert!(m.contains("unknown variable"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn guard_load_bad_columns_each_have_their_own_message() {
        with_temp_data_root(async {
            let m = guarded_load_err(
                "g-op",
                vec![
                    gplain("a", Some("x"), None),
                    gplain("b", None, Some(("x", "matches", Some("v")))),
                ],
            )
            .await;
            assert!(m.contains("unknown guard operator 'matches'"), "{m}");

            let m = guarded_load_err(
                "g-half",
                vec![
                    gplain("a", Some("x"), None),
                    gplain("b", None, Some(("x", "", None))),
                ],
            )
            .await;
            // An empty-string op is an unknown operator, not NULL.
            assert!(m.contains("unknown guard operator"), "{m}");

            let m = guarded_load_err(
                "g-val",
                vec![
                    gplain("a", Some("x"), None),
                    gplain("b", None, Some(("x", "eq", None))),
                ],
            )
            .await;
            assert!(m.contains("needs a guard_value"), "{m}");

            let m = guarded_load_err(
                "g-in",
                vec![
                    gplain("a", Some("x"), None),
                    gplain("b", None, Some(("x", "in", Some("not json")))),
                ],
            )
            .await;
            assert!(m.contains("not a JSON array"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn guard_load_half_set_guard_columns_fail() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            seed_guarded_focus(&pool, "g-half2", vec![gplain("a", Some("x"), None)]).await;
            sqlx::query(
                "UPDATE focus_block_compositions SET guard_var = 'x' WHERE focus_id = 'g-half2'",
            )
            .execute(&pool)
            .await
            .unwrap();
            let m = load_err_text(load_focus_definition_from_db(&pool, "g-half2").await);
            assert!(m.contains("half set"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn guard_load_unreachable_row_fails() {
        with_temp_data_root(async {
            let m = guarded_load_err(
                "g-unreach",
                vec![
                    gplain("a", Some("x"), None),
                    gplain("never", None, Some(("x", "absent", None))),
                    gplain("end", None, None),
                ],
            )
            .await;
            assert!(m.contains("'never' is unreachable"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn guard_load_empty_path_fails() {
        with_temp_data_root(async {
            // A focuses row with no composition rows runs nothing.
            let pool = block_load_pool().await;
            seed_guarded_focus(&pool, "g-empty", vec![]).await;
            let m = load_err_text(load_focus_definition_from_db(&pool, "g-empty").await);
            assert!(m.contains("runs no step"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn guard_load_path_cap_overflow_fails_with_a_clear_message() {
        with_temp_data_root(async {
            let names = ["v0", "v1", "v2", "v3", "v4", "v5", "v6", "v7", "v8"];
            let mut rows: Vec<GRow> = names
                .iter()
                .map(|&n| gplain(&format!("set_{n}"), Some(n), None))
                .collect();
            for n in names {
                rows.push(gplain(&format!("eq_{n}"), None, Some((n, "eq", Some("x")))));
                rows.push(gplain(&format!("ne_{n}"), None, Some((n, "ne", Some("x")))));
            }
            let m = guarded_load_err("g-cap", rows).await;
            assert!(m.contains("more than 256 execution paths"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn guard_load_block_placement_is_checked_per_path() {
        with_temp_data_root(async {
            // On the path where intent is OTHER the guarded local row after the
            // block is skipped, so the next executed row is the external one.
            let m = guarded_load_err(
                "g-place",
                vec![
                    gplain("route", Some("intent"), None),
                    gplain("fb", None, Some(("intent", "present", None))),
                    gblock("blk", "verdict", None),
                    gplain("loc", None, Some(("intent", "eq", Some("a")))),
                    gext("ext"),
                ],
            )
            .await;
            assert!(m.contains("external or handoff step ('ext')"), "{m}");
            assert!(m.contains("intent=OTHER"), "{m}");

            // The same Focus is fine when every path follows the block with a
            // local row.
            let pool = block_load_pool().await;
            seed_guarded_focus(
                &pool,
                "g-place-ok",
                vec![
                    gplain("route", Some("intent"), None),
                    gblock("blk", "verdict", None),
                    gplain("loc", None, Some(("intent", "eq", Some("a")))),
                    gplain("fb", None, Some(("intent", "ne", Some("a")))),
                ],
            )
            .await;
            let def = load_focus_definition_from_db(&pool, "g-place-ok")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(def.steps.len(), 4);
        })
        .await;
    }

    #[tokio::test]
    async fn guard_load_router_without_a_fallback_row_fails() {
        with_temp_data_root(async {
            let m = guarded_load_err(
                "g-nofb",
                vec![
                    gplain("route", Some("intent"), None),
                    gplain("billing", None, Some(("intent", "eq", Some("billing")))),
                    gplain(
                        "tech",
                        None,
                        Some(("intent", "in", Some(r#"["tech","hw"]"#))),
                    ),
                    gplain("end", None, None),
                ],
            )
            .await;
            assert!(
                m.contains("router variable 'intent' has no fallback row"),
                "{m}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn guard_load_good_router_populates_the_guards_on_the_steps() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            seed_guarded_focus(
                &pool,
                "g-ok",
                vec![
                    gplain("route", Some("intent"), None),
                    gplain("billing", None, Some(("intent", "eq", Some("billing")))),
                    gplain("fallback", None, Some(("intent", "ne", Some("billing")))),
                ],
            )
            .await;
            let def = load_focus_definition_from_db(&pool, "g-ok")
                .await
                .unwrap()
                .unwrap();
            assert!(def.steps[0].guard.is_none());
            assert_eq!(
                def.steps[1].guard,
                Some(guard::Guard {
                    var: "intent".to_owned(),
                    condition: guard::Condition::Eq("billing".to_owned()),
                })
            );
            assert_eq!(
                def.steps[2].guard.as_ref().map(|g| &g.condition),
                Some(&guard::Condition::Ne("billing".to_owned()))
            );
            assert_eq!(analyze_guarded_composition("g-ok", &def.steps).unwrap(), 2);
        })
        .await;
    }

    /// A guard on a cb-06 block row reads that block's declared output variable
    /// as an earlier row's output.
    #[tokio::test]
    async fn guard_load_reads_a_blocks_declared_output_var() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            seed_guarded_focus(
                &pool,
                "g-blockvar",
                vec![
                    gblock("blk", "verdict", None),
                    gplain("after", None, Some(("verdict", "present", None))),
                ],
            )
            .await;
            let def = load_focus_definition_from_db(&pool, "g-blockvar")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(def.steps.len(), 2);
        })
        .await;
    }

    /// items.id=903 constraint 5: launch_mode is the Writing Assistant's only guarded
    /// launch slot (document_type changes expansion, never a guard), and its path count
    /// is pinned well inside the MAX_PATHS cap.
    #[tokio::test]
    async fn writing_assistant_guards_one_launch_slot_and_pins_its_path_count() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            let db = seeded_wa(&pool).await;
            let guarded: std::collections::BTreeSet<&str> = db
                .steps
                .iter()
                .flat_map(|s| s.guards())
                .map(|g| g.var.as_str())
                .filter(|v| crate::conductor::bound_spec::LAUNCH_NAMES.contains(v))
                .collect();
            assert_eq!(guarded.into_iter().collect::<Vec<_>>(), ["launch_mode"]);
            let paths = analyze_guarded_composition("writing-assistant", &db.steps).unwrap();
            assert_eq!(paths, WRITING_ASSISTANT_PATHS);
            // items.id=906: the brief's status words took this past half the cap (78 to
            // 216). A row that adds a guard value should watch the {paths} below.
            assert!(paths <= guard::MAX_PATHS, "{paths}");
        })
        .await;
    }

    // -- items.id=878: tier manifest through the loader ---------------------

    #[tokio::test]
    async fn manifest_a_db_row_cannot_widen_a_shipped_focus_without_a_focus_file() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            // writing-assistant: the manifest and the .focus file agree, and a
            // widened row is held to them. (The .focus file is only found when
            // the dev source dir resolves, so also prove it by the manifest
            // alone through apply_manifest in tier_manifest's own tests.)
            sqlx::query("UPDATE focuses SET max_routing_tier = 'unrestricted' WHERE focus_id = 'writing-assistant'")
                .execute(&pool)
                .await
                .unwrap();
            let def = load_focus_definition(&pool, "writing-assistant").await.unwrap();
            assert_eq!(def.max_routing_tier, ExternalAccess::AnonymousRequired);
        })
        .await;
    }

    #[tokio::test]
    async fn manifest_missing_entry_loads_at_the_most_restrictive_tier() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            seed_guarded_focus(&pool, "g-noentry", vec![gplain("a", None, None)]).await;
            sqlx::query(
                "UPDATE focuses SET max_routing_tier = 'unrestricted' WHERE focus_id = 'g-noentry'",
            )
            .execute(&pool)
            .await
            .unwrap();
            assert_eq!(
                crate::conductor::tier_manifest::manifest_tier("g-noentry"),
                None
            );
            let def = load_focus_definition(&pool, "g-noentry").await.unwrap();
            assert_eq!(def.max_routing_tier, ExternalAccess::LocalOnly);
        })
        .await;
    }

    #[tokio::test]
    async fn manifest_a_stricter_row_narrows_a_shipped_focus() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            sqlx::query("UPDATE focuses SET max_routing_tier = 'local_only' WHERE focus_id = 'writing-assistant'")
                .execute(&pool)
                .await
                .unwrap();
            let def = load_focus_definition(&pool, "writing-assistant").await.unwrap();
            assert_eq!(def.max_routing_tier, ExternalAccess::LocalOnly);
        })
        .await;
    }

    /// DRIFT: every bundled .focus file has a manifest entry equal to the tier
    /// its YAML gives, and every entry has a bundled file (today all shipped
    /// Focuses are YAML Focuses: relax the second half for a database-only one).
    #[test]
    fn manifest_matches_every_bundled_focus_file() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("app")
            .join("core_artifacts")
            .join("focuses");
        let mut seen = 0;
        for entry in std::fs::read_dir(&dir).expect("bundled focus dir") {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("focus") {
                continue;
            }
            let focus_id = path.file_stem().unwrap().to_str().unwrap().to_owned();
            let parsed = parse_focus_text(&std::fs::read_to_string(&path).unwrap())
                .unwrap_or_else(|e| panic!("{focus_id}: {e}"));
            assert_eq!(
                crate::conductor::tier_manifest::manifest_tier(&focus_id),
                Some(parsed.max_routing_tier),
                "tier manifest entry for '{focus_id}' is missing or differs from its .focus file"
            );
            seen += 1;
        }
        assert!(seen >= 6, "expected the bundled .focus files, saw {seen}");
        for (id, _) in crate::conductor::tier_manifest::SHIPPED_FOCUS_TIERS {
            assert!(
                dir.join(format!("{id}.focus")).exists(),
                "manifest entry '{id}' has no bundled .focus file"
            );
        }
    }

    /// items.id=762 C1: a .focus file can write a tier by name, anonymous_preferred
    /// included, on the Focus and on a step; a number keeps its meaning beside it.
    #[test]
    fn a_focus_file_can_write_routing_tiers_by_name() {
        let def = parse_focus_text(
            "id: named-tiers\nmax_routing_tier: anonymous_preferred\nsteps:\n  first:\n    \
             routing_tier: anonymous_preferred\n    prompt_template: \"x\"\n  second:\n    \
             routing_tier: 2\n    prompt_template: \"y\"\n",
        )
        .unwrap();
        assert_eq!(def.max_routing_tier, ExternalAccess::AnonymousPreferred);
        assert_eq!(
            def.steps[0].routing_tier,
            ExternalAccess::AnonymousPreferred
        );
        assert!(!def.steps[0].requires_user_handoff);
        assert_eq!(
            def.steps[0].external_access_override,
            Some(ExternalAccess::AnonymousPreferred)
        );
        assert_eq!(def.steps[1].routing_tier, ExternalAccess::AnonymousRequired);

        let def = parse_focus_text(
            "id: named-wide\nmax_routing_tier: unrestricted\nsteps:\n  only:\n    \
             routing_tier: unrestricted\n    prompt_template: \"x\"\n",
        )
        .unwrap();
        assert_eq!(def.max_routing_tier, ExternalAccess::Unrestricted);
        assert!(
            def.steps[0].requires_user_handoff,
            "unrestricted keeps the hand-off default of 3"
        );
        assert_eq!(def.steps[0].external_access_override, None);

        for bad in ["Anonymous_Preferred", "4", "\"\"", "[2]", "true"] {
            let r = parse_focus_text(&format!("id: x\nmax_routing_tier: {bad}\n"));
            assert!(r.is_err(), "{bad} must not load");
        }
    }

    /// items.id=762 D2 (a): a composition step's customization JSON takes the same
    /// parser, names included.
    #[test]
    fn a_composition_step_takes_routing_tier_names_too() {
        let step: RawStepFromDb =
            serde_json::from_str(r#"{"routing_tier": "anonymous_preferred"}"#).unwrap();
        assert_eq!(
            step.routing_tier.unwrap().to_access(),
            Ok(ExternalAccess::AnonymousPreferred)
        );
        let step: RawStepFromDb = serde_json::from_str(r#"{"routing_tier": 3}"#).unwrap();
        assert_eq!(
            step.routing_tier.unwrap().to_access(),
            Ok(ExternalAccess::Unrestricted)
        );
        assert!(serde_json::from_str::<RawStepFromDb>(r#"{"routing_tier": 2.0}"#).is_err());
    }

    /// Gate3's look-ahead takes the highest tier a guarded next row could have.
    #[test]
    fn gate3_look_ahead_covers_every_row_that_could_run_next() {
        let step = |tier: ExternalAccess, guarded: bool| {
            let mut s = single_tier3_step_focus_def().steps[0].clone();
            s.routing_tier = tier;
            s.guard = guarded.then(|| {
                guard::Guard::from_columns(Some("v"), Some("present"), None)
                    .unwrap()
                    .unwrap()
            });
            s
        };
        let c = ExternalAccess::Unrestricted;
        // No guards: just the following row, as before.
        let plain = [
            step(ExternalAccess::LocalOnly, false),
            step(ExternalAccess::LocalOnly, false),
            step(ExternalAccess::Unrestricted, false),
        ];
        assert_eq!(next_execution_tier(&plain, 0, c), Some(1));
        assert_eq!(next_execution_tier(&plain, 1, c), Some(3));
        assert_eq!(next_execution_tier(&plain, 2, c), None);
        // A guarded local row next, an unguarded external one after it: either
        // may run next, so the look-ahead sees the external one.
        let guarded = [
            step(ExternalAccess::LocalOnly, false),
            step(ExternalAccess::LocalOnly, true),
            step(ExternalAccess::Unrestricted, false),
            step(ExternalAccess::Unrestricted, false),
        ];
        assert_eq!(next_execution_tier(&guarded, 0, c), Some(3));
        // The scan stops at the first unguarded row.
        let stops = [
            step(ExternalAccess::LocalOnly, false),
            step(ExternalAccess::LocalOnly, false),
            step(ExternalAccess::Unrestricted, false),
        ];
        assert_eq!(next_execution_tier(&stops, 0, c), Some(1));
        // The ceiling still caps it.
        assert_eq!(
            next_execution_tier(&guarded, 0, ExternalAccess::LocalOnly),
            Some(1)
        );
    }

    // -- items.id=878: execute() skips a guarded row ------------------------

    /// A hand-built Focus (bypassing LOAD, like the block tests above) of
    /// model-free work: three cb-06 blocks that run and two ordinary steps whose
    /// guards are false, so a skipped step that WOULD have needed a model must
    /// leave no trace. The draft is on the track already.
    ///
    ///   0 check_a      block, unguarded                 -> quality_verdict
    ///   1 skip_plain   ordinary, guard verdict absent   -> skipped
    ///   2 check_b      block, guard verdict present     -> second_verdict
    ///   3 skip_plain2  ordinary, guard second absent    -> skipped
    ///   4 check_c      block, guard second present      -> third_verdict
    fn guarded_hand_built_def() -> FocusDefinition {
        let block = |id: &str, out: &str, guard: Option<guard::Guard>| {
            let mut s = hand_built_cb06_step();
            s.action_id = id.to_owned();
            s.display_name = id.to_owned();
            let mut cfg: serde_json::Value = serde_json::from_str(&good_cb06_json()).unwrap();
            cfg["output_var"] = serde_json::json!(out);
            s.block_customization = Some(cfg);
            s.guard = guard;
            s
        };
        let plain = |id: &str, guard: guard::Guard| {
            let mut s = single_tier3_step_focus_def().steps[0].clone();
            s.action_id = id.to_owned();
            s.display_name = id.to_owned();
            s.routing_tier = ExternalAccess::LocalOnly;
            s.external_access_override = None;
            s.requires_user_handoff = false;
            s.guard = Some(guard);
            s
        };
        let g = |var: &str, op: &str| {
            guard::Guard::from_columns(Some(var), Some(op), None)
                .unwrap()
                .unwrap()
        };
        let mut def = single_tier3_step_focus_def();
        def.steps = vec![
            block("check_a", "quality_verdict", None),
            plain("skip_plain", g("quality_verdict", "absent")),
            block(
                "check_b",
                "second_verdict",
                Some(g("quality_verdict", "present")),
            ),
            plain("skip_plain2", g("second_verdict", "absent")),
            block(
                "check_c",
                "third_verdict",
                Some(g("second_verdict", "present")),
            ),
        ];
        def
    }

    fn ran_ids(run: &FocusRun<crate::conductor::privacy::logger::TestLogger>) -> Vec<String> {
        run.task_track
            .as_ref()
            .unwrap()
            .steps()
            .iter()
            .map(|s| s.action_id.clone())
            .collect()
    }

    #[tokio::test]
    async fn a_skipped_step_emits_nothing_records_nothing_and_leaves_no_ledger_row() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            run.focus_def = Some(guarded_hand_built_def());
            run.task_track
                .as_mut()
                .unwrap()
                .add_step(draft_step("the assessed draft"));
            // The ledger row's FK needs the focus_runs row AUTHORIZE writes.
            crate::persistence::output_store::test_seed_focus_run(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                run.focus_run_id.as_deref().unwrap(),
                "f",
            )
            .await
            .unwrap();

            let r = run.execute().await.expect("execute must not error");
            assert!(r.is_none(), "every row done or skipped: {r:?}");

            // Only the unskipped rows ran, in order, after the seeded draft.
            assert_eq!(
                ran_ids(&run),
                ["draft_writing", "check_a", "check_b", "check_c"]
            );
            // The skipped ordinary steps would have announced themselves.
            assert!(
                run.emitted_for_test.lock().unwrap().is_empty(),
                "a skipped step emits no event: {:?}",
                run.emitted_for_test.lock().unwrap()
            );
            // The track holds no value for a skipped step.
            let tt = run.task_track.as_ref().unwrap();
            assert!(tt.steps().iter().all(|s| !s.action_id.starts_with("skip_")));

            // No focus_run_steps ledger row for a skipped step; one per ran step.
            let focus_run_id = run.focus_run_id.clone().unwrap();
            let mut conn = open_outputs_db(&run.user_id, &run.persona_id, CRISIS_TEST_KEY_HEX)
                .await
                .unwrap();
            let rows: Vec<(String,)> = sqlx::query_as(
                "SELECT action_id FROM focus_run_steps WHERE focus_run_id = ? ORDER BY sequence_index",
            )
            .bind(&focus_run_id)
            .fetch_all(&mut conn)
            .await
            .unwrap();
            let ledger: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
            assert_eq!(ledger, ["check_a", "check_b", "check_c"]);
        })
        .await;
    }

    /// items.id=902 rider (design D4 A, diagnostics only): the status payload
    /// counts the guarded rows this pass passed over. The skipped rows emit
    /// nothing themselves, so the count shows on the next emit; total_steps keeps
    /// meaning every row of the definition (the screen never shows "Step N of M").
    #[tokio::test]
    async fn status_payload_counts_skipped_guarded_steps() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            run.focus_def = Some(guarded_hand_built_def());
            let rows = run.focus_def.as_ref().unwrap().steps.len();
            run.task_track
                .as_mut()
                .unwrap()
                .add_step(draft_step("the assessed draft"));
            crate::persistence::output_store::test_seed_focus_run(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                run.focus_run_id.as_deref().unwrap(),
                "f",
            )
            .await
            .unwrap();

            // Before the pass nothing was skipped.
            let before = run.build_status_payload("running", None, None, None, None, None);
            assert_eq!(before.skipped_steps, 0);

            let r = run.execute().await.expect("execute must not error");
            assert!(r.is_none(), "every row done or skipped: {r:?}");
            let ran = ran_ids(&run).len() - 1; // the seeded draft did not run here
            let skipped = run
                .focus_def
                .as_ref()
                .unwrap()
                .steps
                .iter()
                .filter(|s| s.action_id.starts_with("skip_"))
                .count();
            assert!(skipped >= 2, "the fixture skips at least two rows");

            let after = run.build_status_payload("complete", None, None, None, None, None);
            assert_eq!(after.skipped_steps, skipped);
            assert_eq!(after.total_steps, rows, "total_steps is unchanged");
            assert!(ran + skipped <= rows);
        })
        .await;
    }

    /// A guard on a variable nothing sets is false: the row is skipped, and so is
    /// every row that reads what it would have recorded.
    #[tokio::test]
    async fn a_guard_on_a_variable_nothing_sets_skips_the_row_and_its_dependents() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            let mut def = guarded_hand_built_def();
            def.steps[2].guard = Some(
                guard::Guard::from_columns(Some("never_set"), Some("present"), None)
                    .unwrap()
                    .unwrap(),
            );
            run.focus_def = Some(def);
            run.task_track
                .as_mut()
                .unwrap()
                .add_step(draft_step("the assessed draft"));
            run.execute().await.unwrap();
            assert_eq!(ran_ids(&run), ["draft_writing", "check_a"]);
        })
        .await;
    }

    /// Checkpoints are written only for steps that ran. A crash after any of
    /// them resumes on the same path: the guards between the checkpoint and the
    /// next executed step are evaluated over the restored track and agree with
    /// the uninterrupted run.
    #[tokio::test]
    async fn resume_after_a_checkpoint_stays_on_the_same_path_as_the_uninterrupted_run() {
        with_temp_data_root(async {
            let saved = std::env::var("QR_CHECKPOINT_EVERY_N_STEPS").ok();
            std::env::set_var("QR_CHECKPOINT_EVERY_N_STEPS", "1");

            let full = guarded_hand_built_def();

            // The uninterrupted run, as the reference.
            let mut reference = tier3_ready_run(false);
            reference.focus_def = Some(full.clone());
            reference
                .task_track
                .as_mut()
                .unwrap()
                .add_step(draft_step("the assessed draft"));
            reference.execute().await.unwrap();
            let expected = ran_ids(&reference);
            assert_eq!(expected, ["draft_writing", "check_a", "check_b", "check_c"]);

            // Interrupt after each executed row k (a crash right after its
            // checkpoint), including the ones directly before a skipped row.
            for crash_after in 0..full.steps.len() {
                let mut first = tier3_ready_run(false);
                let mut truncated = full.clone();
                truncated.steps.truncate(crash_after + 1);
                first.focus_def = Some(truncated);
                first
                    .task_track
                    .as_mut()
                    .unwrap()
                    .add_step(draft_step("the assessed draft"));
                let focus_run_id = first.focus_run_id.clone().unwrap();
                crate::persistence::output_store::test_seed_focus_run(
                    &first.user_id,
                    &first.persona_id,
                    CRISIS_TEST_KEY_HEX,
                    &focus_run_id,
                    "f",
                )
                .await
                .unwrap();
                first.execute().await.unwrap();

                let mut conn =
                    open_outputs_db(&first.user_id, &first.persona_id, CRISIS_TEST_KEY_HEX)
                        .await
                        .unwrap();
                let snap = sqlx::query(
                    "SELECT action_id, task_track_json FROM focus_run_snapshots
                     WHERE focus_run_id = ? ORDER BY created_at DESC, rowid DESC LIMIT 1",
                )
                .bind(&focus_run_id)
                .fetch_optional(&mut conn)
                .await
                .unwrap();
                drop(conn);

                // The resumed run, exactly as rehydrate_focus_run() builds it.
                let mut resumed = tier3_ready_run(false);
                resumed.focus_def = Some(full.clone());
                match snap {
                    Some(row) => {
                        let action_id: String = row.try_get("action_id").unwrap();
                        let json: String = row.try_get("task_track_json").unwrap();
                        // A checkpoint is never keyed to a skipped step.
                        assert!(!action_id.starts_with("skip_"), "{action_id}");
                        resumed.task_track = Some(deserialize_task_track(&json).unwrap());
                        resumed.current_step = resume_index(&full.steps, &action_id, false);
                    }
                    None => {
                        // Nothing checkpointed yet (the crash came before any
                        // executed row): a fresh start.
                        resumed
                            .task_track
                            .as_mut()
                            .unwrap()
                            .add_step(draft_step("the assessed draft"));
                    }
                }
                resumed.execute().await.unwrap();
                assert_eq!(
                    ran_ids(&resumed),
                    expected,
                    "crash after row {crash_after} resumed on a different path"
                );
            }

            match saved {
                Some(v) => std::env::set_var("QR_CHECKPOINT_EVERY_N_STEPS", v),
                None => std::env::remove_var("QR_CHECKPOINT_EVERY_N_STEPS"),
            }
        })
        .await;
    }

    /// Re-entering at an earlier step rebuilds the track without the later
    /// outputs, so a later row's guard is evaluated over the REBUILT track and
    /// the rows after the re-entry point run again under it.
    #[tokio::test]
    async fn reentry_re_evaluates_guards_on_the_rebuilt_track() {
        with_temp_data_root(async {
            let full = guarded_hand_built_def();
            let order: Vec<String> = full.steps.iter().map(|s| s.action_id.clone()).collect();

            let mut run = tier3_ready_run(false);
            run.focus_def = Some(full.clone());
            run.task_track
                .as_mut()
                .unwrap()
                .add_step(draft_step("the assessed draft"));
            let focus_run_id = run.focus_run_id.clone().unwrap();
            crate::persistence::output_store::test_seed_focus_run(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                &focus_run_id,
                "f",
            )
            .await
            .unwrap();
            run.execute().await.unwrap();
            let original = ran_ids(&run);
            assert_eq!(original, ["draft_writing", "check_a", "check_b", "check_c"]);
            // items.id=888 (F7): re-entry claims a run that is not live, as the
            // command's rehydrate sees it (here: parked after its output).
            {
                let mut conn = outputs(&run).await;
                sqlx::query("UPDATE focus_runs SET status = 'awaiting_feedback' WHERE id = ?")
                    .bind(&focus_run_id)
                    .execute(&mut conn)
                    .await
                    .unwrap();
            }
            run.adopt_resume_basis_for_test().await;

            // check_c's guard (second_verdict present) holds on the finished
            // track, skip_plain2's (second_verdict absent) does not.
            let finished = guard::track_vars(run.task_track.as_ref().unwrap());
            assert!(full.steps[4].guard.as_ref().unwrap().evaluate(&finished));
            assert!(!full.steps[3].guard.as_ref().unwrap().evaluate(&finished));

            run.reenter_step(&order, "check_b")
                .await
                .expect("re-entry at check_b");
            assert_eq!(run.current_step, 2);
            assert_eq!(ran_ids(&run), ["draft_writing", "check_a"]);

            // On the rebuilt track the answers flip.
            let rebuilt = guard::track_vars(run.task_track.as_ref().unwrap());
            assert!(!full.steps[4].guard.as_ref().unwrap().evaluate(&rebuilt));
            assert!(full.steps[3].guard.as_ref().unwrap().evaluate(&rebuilt));

            // Running forward from the re-entry point re-evaluates them live and
            // lands on the same path again.
            run.execute().await.unwrap();
            assert_eq!(ran_ids(&run), original);
        })
        .await;
    }

    // -- items.id=886: bound names, seeding, taint, interim invariant --------

    /// An ordinary LOCAL step with `template`, recording `out`.
    fn local_step(id: &str, template: &str, out: Option<&str>) -> ActionDefinition {
        let mut s = single_tier3_step_focus_def().steps[0].clone();
        s.action_id = id.to_owned();
        s.display_name = id.to_owned();
        s.routing_tier = ExternalAccess::LocalOnly;
        s.external_access_override = None;
        s.requires_user_handoff = false;
        s.prompt_template = template.to_owned();
        s.output_var = out.map(str::to_owned);
        s
    }

    fn recorded(id: &str, out: Option<&str>, content: &str) -> TaskStep {
        TaskStep {
            action_id: id.to_owned(),
            output_var: out.map(str::to_owned),
            content: content.to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        }
    }

    /// Direct taint: a step whose template names a bound name is dropped from
    /// the extraction input, and so is nothing else.
    #[test]
    fn extraction_drops_a_step_that_names_a_bound_name() {
        let mut def = single_tier3_step_focus_def();
        def.steps = vec![
            local_step("clean", "{user_input}", Some("c")),
            local_step("direct", "{case_context}", Some("d")),
        ];
        let mut tt = TaskTrack::new();
        tt.add_step(recorded("clean", Some("c"), "clean content"));
        tt.add_step(recorded("direct", Some("d"), "CASE CONTENT"));
        assert_eq!(
            extraction_step_outputs(&tt, &def),
            vec![("clean".to_owned(), "clean content".to_owned())]
        );
    }

    /// Transitive taint: a step naming a tainted variable is dropped, through
    /// any number of hops, whatever the row order, and so is a step that names
    /// {previous_output} after a tainted row.
    #[test]
    fn extraction_drops_steps_that_name_a_tainted_variable_transitively() {
        let mut def = single_tier3_step_focus_def();
        def.steps = vec![
            local_step("hop3", "polish {v2}", Some("v3")),
            local_step("root", "{locked_intent}", Some("v1")),
            local_step("hop2", "summarise {v1}", Some("v2")),
            local_step("carry", "{previous_output}", Some("v4")),
            local_step("clean", "{user_input}", Some("c")),
        ];
        let mut tt = TaskTrack::new();
        for (id, out) in [
            ("root", "v1"),
            ("hop2", "v2"),
            ("hop3", "v3"),
            ("carry", "v4"),
            ("clean", "c"),
        ] {
            tt.add_step(recorded(id, Some(out), &format!("{id} content")));
        }
        assert_eq!(
            extraction_step_outputs(&tt, &def),
            vec![("clean".to_owned(), "clean content".to_owned())]
        );
    }

    /// items.id=387: in a Focus with a handoff_ingest row, a step that names
    /// {user_input} (the window that carries the pasted reply) is left out of
    /// extraction, and so is a step that names its output. The same steps in a
    /// Focus without the return row are read as before.
    #[test]
    fn extraction_drops_user_input_steps_only_in_a_focus_with_a_hand_off_return() {
        let ingest = writer_step(
            "ingest",
            "handoff_ingest",
            Some("draft_ref"),
            serde_json::Value::Null,
            Some(("handoff_pending", "present", None)),
        );
        let mut def = single_tier3_step_focus_def();
        def.steps = vec![
            ingest,
            local_step("chat", "answer {user_input}", Some("a")),
            local_step("polish", "polish {a}", Some("b")),
            local_step("plain", "no names", Some("c")),
        ];
        let mut tt = TaskTrack::new();
        for (id, out) in [("chat", "a"), ("polish", "b"), ("plain", "c")] {
            tt.add_step(recorded(id, Some(out), &format!("{id} content")));
        }
        assert_eq!(
            extraction_step_outputs(&tt, &def),
            vec![("plain".to_owned(), "plain content".to_owned())]
        );
        def.steps.remove(0);
        assert_eq!(extraction_step_outputs(&tt, &def).len(), 3);
    }

    #[test]
    fn extraction_is_unchanged_when_no_step_names_a_bound_name() {
        let mut def = single_tier3_step_focus_def();
        def.steps = vec![
            local_step("a", "{user_input} {persona_context}", Some("v1")),
            local_step("b", "{v1} {previous_output}", Some("v2")),
        ];
        let mut tt = TaskTrack::new();
        tt.add_step(recorded("a", Some("v1"), "one"));
        tt.add_step(recorded("b", Some("v2"), "two"));
        assert_eq!(extraction_step_outputs(&tt, &def).len(), 2);
    }

    /// A Focus with a guard on a bound name and two exclusive block rows.
    fn write_mode_def() -> FocusDefinition {
        let block = |id: &str, mode: &str| {
            let mut s = hand_built_cb06_step();
            s.action_id = id.to_owned();
            s.display_name = id.to_owned();
            s.guard =
                guard::Guard::from_columns(Some("write_mode"), Some("eq"), Some(mode)).unwrap();
            s
        };
        let mut def = single_tier3_step_focus_def();
        def.steps = vec![
            block("open_check", "open"),
            block("held_check", "suppressed"),
        ];
        def
    }

    /// No chat means write_mode cannot be read: the pass fails closed and no
    /// step runs. It does not fall back to open.
    #[tokio::test]
    async fn execute_fails_closed_when_write_mode_cannot_be_read() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            run.focus_def = Some(write_mode_def());
            run.context_key = None;
            run.task_track
                .as_mut()
                .unwrap()
                .add_step(draft_step("the assessed draft"));
            let err = run.execute().await.unwrap_err();
            assert!(
                matches!(
                    &err,
                    LifecycleError::StoreSeed(crate::conductor::seeding::SeedError::NoContextKey(
                        "write_mode"
                    ))
                ),
                "{err:?}"
            );
            assert_eq!(ran_ids(&run), ["draft_writing"], "no step ran");
        })
        .await;
    }

    /// The seed reaches the guard: the open row runs while the chat is open, the
    /// suppressed row once the one-time latch is set, read at pass start from
    /// the real encrypted outputs.db.
    #[tokio::test]
    async fn execute_seeds_write_mode_from_the_store_and_the_guard_follows_it() {
        with_temp_data_root(async {
            let make_run = || {
                let mut run = tier3_ready_run(false);
                run.focus_def = Some(write_mode_def());
                run.context_key = Some("chat-wm".to_owned());
                run.task_track
                    .as_mut()
                    .unwrap()
                    .add_step(draft_step("the assessed draft"));
                run
            };

            let mut run = make_run();
            run.execute().await.unwrap();
            assert_eq!(ran_ids(&run), ["draft_writing", "open_check"]);
            assert_eq!(
                run.store_tokens.seeds.get("write_mode").map(String::as_str),
                Some("open")
            );

            let mut conn = open_outputs_db(&run.user_id, &run.persona_id, CRISIS_TEST_KEY_HEX)
                .await
                .unwrap();
            crate::persistence::session_store::latch_write_suppressed(
                &mut conn, "chat-wm", "f", "run-x",
            )
            .await
            .unwrap();
            drop(conn);

            let mut latched = make_run();
            latched.execute().await.unwrap();
            assert_eq!(ran_ids(&latched), ["draft_writing", "held_check"]);
            assert_eq!(
                latched
                    .store_tokens
                    .seeds
                    .get("write_mode")
                    .map(String::as_str),
                Some("suppressed")
            );

            // Another chat is still open: the latch is per chat.
            let mut other = make_run();
            other.context_key = Some("chat-other".to_owned());
            other.execute().await.unwrap();
            assert_eq!(ran_ids(&other), ["draft_writing", "open_check"]);
        })
        .await;
    }

    /// A Focus that names no bound name never touches the store: no chat is
    /// needed and no database is opened (the data root stays empty).
    #[tokio::test]
    async fn a_focus_with_no_bound_name_reads_nothing() {
        with_temp_data_root(async {
            let mut run = tier3_ready_run(false);
            run.key_hex = None; // would fail an open, so none may be attempted
            run.context_key = None;
            run.focus_def = Some({
                let mut d = single_tier3_step_focus_def();
                d.steps = vec![hand_built_cb06_step()];
                d
            });
            run.task_track
                .as_mut()
                .unwrap()
                .add_step(draft_step("the assessed draft"));
            run.execute().await.unwrap();
            assert!(run.store_tokens.seeds.is_empty());
        })
        .await;
    }

    // LOAD (database path): the interim invariant, collisions, guards.

    #[tokio::test]
    async fn store_names_db_an_external_step_may_declare_a_store_name_and_a_device_name() {
        with_temp_data_root(async {
            // A declared store name loads (items.id=884 flipped the flag).
            declared_load(
                "sn-declared",
                vec![dstep(
                    "e",
                    2,
                    "{case_context}",
                    &["case_context"],
                    &[],
                    None,
                )],
            )
            .await
            .unwrap();

            // Undeclared: the declared-inputs rule speaks.
            let m = declared_load(
                "sn-undeclared",
                vec![dstep("e", 2, "{delta_context}", &[], &[], None)],
            )
            .await
            .unwrap_err();
            assert!(m.contains("session-bound"), "{m}");

            // Transitive through a local step that read a plain store name: loads.
            declared_load(
                "sn-transitive",
                vec![
                    dstep("a", 1, "{locked_intent}", &[], &[], Some("echo1")),
                    dstep("b", 1, "{echo1}", &[], &[], Some("echo2")),
                    dstep("e", 2, "{echo2}", &["echo2"], &[], None),
                ],
            )
            .await
            .unwrap();

            // items.id=924: a DEVICE name, declared, loads in an external model step, for
            // each (it receives the external rendering and the carry scan); undeclared,
            // the declaration rule refuses it.
            for name in ["subject_context", "device_library_brief"] {
                declared_load(
                    &format!("sn-device-{name}"),
                    vec![dstep("e", 2, &format!("{{{name}}}"), &[name], &[], None)],
                )
                .await
                .unwrap();
                let m = declared_load(
                    &format!("sn-device-undeclared-{name}"),
                    vec![dstep("e", 2, &format!("{{{name}}}"), &[], &[], None)],
                )
                .await
                .unwrap_err();
                assert!(m.contains("step 'e'") && m.contains(name), "{m}");
                assert!(!m.contains("device's catalogued facts"), "{m}");
            }

            // Transitive through a local step that read a device name: loads.
            declared_load(
                "sn-device-transitive",
                vec![
                    dstep("a", 1, "{subject_context}", &[], &[], Some("echo1")),
                    dstep("b", 1, "{echo1}", &[], &[], Some("echo2")),
                    dstep("e", 2, "{echo2}", &["echo2"], &[], None),
                ],
            )
            .await
            .unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn store_names_db_local_steps_and_clean_external_steps_still_load() {
        with_temp_data_root(async {
            declared_load(
                "sn-local",
                vec![
                    dstep(
                        "a",
                        1,
                        "{case_context} {delta_context} {write_mode}",
                        &["case_context"],
                        &[],
                        Some("echo1"),
                    ),
                    dstep("e", 2, "{user_input}", &["user_input"], &[], None),
                ],
            )
            .await
            .unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn store_names_db_an_output_var_cannot_be_a_bound_name() {
        with_temp_data_root(async {
            let m = declared_load(
                "sn-collide",
                vec![dstep("a", 1, "x", &[], &[], Some("case_context"))],
            )
            .await
            .unwrap_err();
            assert!(
                m.contains("step 'a'") && m.contains("output_var 'case_context'"),
                "{m}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn store_names_db_a_guard_on_a_bound_name_loads_and_is_path_checked() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            seed_guarded_focus(
                &pool,
                "sn-guard",
                vec![
                    gplain("a", None, None),
                    gplain("b", None, Some(("write_mode", "eq", Some("open")))),
                    gplain("c", None, Some(("write_mode", "eq", Some("suppressed")))),
                ],
            )
            .await;
            let def = load_focus_definition_from_db(&pool, "sn-guard")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                analyze_guarded_composition("sn-guard", &def.steps).unwrap(),
                2
            );

            // A literal outside write_mode's closed domain leaves its row
            // unreachable, which LOAD refuses.
            seed_guarded_focus(
                &pool,
                "sn-guard-typo",
                vec![
                    gplain("a", None, None),
                    gplain("b", None, Some(("write_mode", "eq", Some("supressed")))),
                ],
            )
            .await;
            let m = load_err_text(load_focus_definition_from_db(&pool, "sn-guard-typo").await);
            assert!(m.contains("unreachable") && m.contains("'b'"), "{m}");
        })
        .await;
    }

    /// The YAML loader runs the same lint. Items.id=884 flipped the store-name flag, so
    /// a declared store name loads in an external step; since items.id=924 so does a
    /// declared variable derived from a DEVICE name.
    #[test]
    fn store_names_yaml_an_external_step_may_take_a_device_derived_variable() {
        let text = |name: &str| {
            format!(
                r#"
id: sn-yaml
max_routing_tier: 2
steps:
  first:
    routing_tier: 1
    output_var: v
    prompt_template: "{{{name}}}"
  second:
    routing_tier: 2
    prompt_template: "use {{v}}"
    declared_inputs:
      - v
"#
            )
        };
        // A store name that is not a device name: the declared variable loads.
        let def = parse_focus_text(&text("case_context")).unwrap();
        lint_declared_inputs(&def.focus_id, &def.steps).unwrap();
        // A device name: loads, for each of the two (items.id=924).
        for name in ["subject_context", "device_library_brief"] {
            let def = parse_focus_text(&text(name)).unwrap();
            lint_declared_inputs(&def.focus_id, &def.steps).unwrap();
        }
    }

    // -- items.id=879: declared-inputs LOAD lint -----------------------------

    /// An ordinary step at `tier` with a template, a declaration and field names.
    fn dstep(
        id: &str,
        tier: u8,
        template: &str,
        declared: &[&str],
        fields: &[&str],
        out: Option<&str>,
    ) -> GRow {
        let mut c = serde_json::json!({
            "routing_tier": tier,
            "prompt_template": template,
            "declared_inputs": declared,
            "field_requirements": fields
                .iter()
                .map(|f| serde_json::json!({"name": f, "scope": "optional"}))
                .collect::<Vec<_>>(),
        });
        if let Some(o) = out {
            c["output_var"] = serde_json::json!(o);
        }
        GRow {
            id: id.to_owned(),
            block: None,
            guard: None,
            custom: c.to_string(),
        }
    }

    async fn declared_load(focus_id: &str, rows: Vec<GRow>) -> Result<(), String> {
        let pool = block_load_pool().await;
        seed_guarded_focus(&pool, focus_id, rows).await;
        match load_focus_definition_from_db(&pool, focus_id).await {
            Ok(_) => Ok(()),
            Err(LifecycleError::ValidationFailed(m)) => Err(m),
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }

    #[tokio::test]
    async fn declared_inputs_db_undeclared_variable_in_an_external_template_fails_load() {
        with_temp_data_root(async {
            let m = declared_load(
                "di-undeclared",
                vec![
                    dstep("a", 1, "x", &[], &[], Some("v")),
                    dstep("e", 2, "use {v}", &[], &[], None),
                ],
            )
            .await
            .unwrap_err();
            assert!(m.contains("Focus 'di-undeclared'"), "{m}");
            assert!(m.contains("step 'e'") && m.contains("{v}"), "{m}");
            assert!(m.contains("does not declare"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn declared_inputs_db_a_declared_name_loads() {
        with_temp_data_root(async {
            declared_load(
                "di-declared",
                vec![
                    dstep("a", 1, "x", &[], &[], Some("v")),
                    dstep(
                        "e",
                        2,
                        "use {v} {user_input}",
                        &["v", "user_input"],
                        &[],
                        None,
                    ),
                ],
            )
            .await
            .unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn declared_inputs_db_a_field_requirements_name_is_implicitly_declared() {
        with_temp_data_root(async {
            declared_load(
                "di-field",
                vec![dstep("e", 2, "{job_title}", &[], &["job_title"], None)],
            )
            .await
            .unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn declared_inputs_db_a_local_step_needs_no_declaration() {
        with_temp_data_root(async {
            declared_load(
                "di-local",
                vec![
                    dstep("a", 1, "x", &[], &[], Some("v")),
                    dstep("l", 1, "{v} {persona_context} {user_input}", &[], &[], None),
                ],
            )
            .await
            .unwrap();
        })
        .await;
    }

    /// items.id=882: {persona_context} in an external step fails LOAD on the database
    /// path, declared or not, with the explicit error (not "does not declare"). A local
    /// step naming it still loads.
    #[tokio::test]
    async fn persona_context_db_an_external_step_naming_it_fails_load() {
        with_temp_data_root(async {
            for (id, declared) in [
                ("pc-undeclared", &[][..]),
                ("pc-declared", &["persona_context"][..]),
            ] {
                let m = declared_load(
                    id,
                    vec![dstep("e", 2, "ctx {persona_context}", declared, &[], None)],
                )
                .await
                .unwrap_err();
                assert!(m.contains(&format!("Focus '{id}'")), "{m}");
                assert!(
                    m.contains(
                        "step 'e': an external step cannot name or declare '{persona_context}'"
                    ),
                    "{m}"
                );
                assert!(!m.contains("does not declare"), "{m}");
            }
            // A declaration alone (template does not name it) is refused too.
            let m = declared_load(
                "pc-declared-only",
                vec![dstep("e", 2, "none", &["persona_context"], &[], None)],
            )
            .await
            .unwrap_err();
            assert!(
                m.contains("cannot name or declare '{persona_context}'"),
                "{m}"
            );
            // A local step may still name it.
            declared_load(
                "pc-local",
                vec![dstep("l", 1, "ctx {persona_context}", &[], &[], None)],
            )
            .await
            .unwrap();
        })
        .await;
    }

    /// items.id=922 persona carry, database path: a local step naming {persona_context}
    /// whose variable an external step declares fails LOAD; a local-only reader loads.
    #[tokio::test]
    async fn persona_carry_db_a_persona_variable_in_an_external_step_fails_load() {
        with_temp_data_root(async {
            let m = declared_load(
                "pcarry-bad",
                vec![
                    dstep("p", 1, "ctx {persona_context}", &[], &[], Some("v")),
                    dstep("e", 2, "use {v}", &["v"], &[], None),
                ],
            )
            .await
            .unwrap_err();
            assert!(m.contains("Focus 'pcarry-bad'"), "{m}");
            assert!(
                m.contains("step 'e': an external step cannot take 'v'"),
                "{m}"
            );
            declared_load(
                "pcarry-ok",
                vec![
                    dstep("p", 1, "ctx {persona_context}", &[], &[], Some("v")),
                    dstep("l", 1, "use {v}", &[], &[], None),
                ],
            )
            .await
            .unwrap();
        })
        .await;
    }

    /// items.id=922 persona carry, YAML path.
    #[test]
    fn persona_carry_yaml_a_persona_variable_in_an_external_step_fails_load() {
        let text = |second_tier: u8| {
            format!(
                r#"
id: pcarry-yaml
max_routing_tier: 2
steps:
  first:
    routing_tier: 1
    output_var: v
    prompt_template: "ctx {{persona_context}}"
  second:
    routing_tier: {second_tier}
    prompt_template: "use {{v}}"
    declared_inputs:
      - v
"#
            )
        };
        let def = parse_focus_text(&text(2)).unwrap();
        let LifecycleError::ValidationFailed(m) =
            lint_declared_inputs("pcarry-yaml", &def.steps).unwrap_err()
        else {
            panic!("expected ValidationFailed");
        };
        assert!(
            m.contains("step 'second': an external step cannot take 'v'"),
            "{m}"
        );
        let def = parse_focus_text(&text(1)).unwrap();
        lint_declared_inputs("pcarry-yaml", &def.steps).unwrap();
    }

    /// items.id=922 on the database path: a variable the renderer resolves but find_tokens
    /// cannot see is refused at LOAD, and a snake_case one loads.
    #[tokio::test]
    async fn token_shape_db_an_uppercase_output_variable_fails_load() {
        with_temp_data_root(async {
            let m = declared_load(
                "ts-upper",
                vec![
                    dstep("a", 1, "x", &[], &[], Some("Draft")),
                    dstep("e", 2, "use {Draft}", &[], &[], None),
                ],
            )
            .await
            .unwrap_err();
            assert!(m.contains("Focus 'ts-upper'"), "{m}");
            assert!(m.contains("step 'a': output_var 'Draft' must be"), "{m}");
            declared_load(
                "ts-lower",
                vec![
                    dstep("a", 1, "x", &[], &[], Some("draft")),
                    dstep("e", 2, "use {draft}", &["draft"], &[], None),
                ],
            )
            .await
            .unwrap();
        })
        .await;
    }

    /// items.id=922 on the YAML path.
    #[test]
    fn token_shape_yaml_an_uppercase_output_variable_fails_load() {
        let text = |var: &str| {
            format!(
                r#"
id: ts-yaml
max_routing_tier: 2
steps:
  first:
    routing_tier: 1
    output_var: {var}
    prompt_template: "x"
  second:
    routing_tier: 2
    prompt_template: "use {{{var}}}"
    declared_inputs:
      - {var}
"#
            )
        };
        let def = parse_focus_text(&text("Draft")).unwrap();
        let LifecycleError::ValidationFailed(m) =
            lint_declared_inputs("ts-yaml", &def.steps).unwrap_err()
        else {
            panic!("expected ValidationFailed");
        };
        assert!(
            m.contains("step 'first': output_var 'Draft' must be"),
            "{m}"
        );
        let def = parse_focus_text(&text("draft")).unwrap();
        lint_declared_inputs("ts-yaml", &def.steps).unwrap();
    }

    #[tokio::test]
    async fn declared_inputs_db_a_declared_name_nothing_produces_fails_load() {
        with_temp_data_root(async {
            let m = declared_load("di-ghost", vec![dstep("e", 2, "x", &["ghost"], &[], None)])
                .await
                .unwrap_err();
            assert!(m.contains("declared_inputs names 'ghost'"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn declared_inputs_db_a_step_after_a_block_cannot_name_the_block_variable_undeclared() {
        with_temp_data_root(async {
            let rows = |declared: &[&str]| {
                vec![
                    dstep("draft", 1, "x", &[], &[], Some("draft_output")),
                    gblock("qc", "draft_quality_verdict", None),
                    dstep(
                        "tail",
                        1,
                        "Refine {draft_output}",
                        &[],
                        &[],
                        Some("tail_out"),
                    ),
                    dstep("e", 2, "{draft_quality_verdict}", declared, &[], None),
                ]
            };
            let m = declared_load("di-block-undeclared", rows(&[]))
                .await
                .unwrap_err();
            assert!(
                m.contains("{draft_quality_verdict}") && m.contains("does not declare"),
                "{m}"
            );
            declared_load("di-block-declared", rows(&["draft_quality_verdict"]))
                .await
                .unwrap();
        })
        .await;
    }

    /// The lint runs before the block-placement analysis: an external step
    /// directly after a block fails as an undeclared name, not as placement.
    #[tokio::test]
    async fn declared_inputs_db_lint_message_wins_over_placement() {
        with_temp_data_root(async {
            let m = declared_load(
                "di-order",
                vec![
                    dstep("draft", 1, "x", &[], &[], Some("draft_output")),
                    gblock("qc", "draft_quality_verdict", None),
                    dstep("e", 2, "{draft_quality_verdict}", &[], &[], None),
                ],
            )
            .await
            .unwrap_err();
            assert!(m.contains("does not declare"), "{m}");
        })
        .await;
    }

    // Shipped Focuses ---------------------------------------------------------

    const SHIPPED_FOCUS_IDS: [&str; 6] = [
        "quiet-rabbit-chat",
        "writing-assistant",
        "research-and-buy",
        "role-assessment",
        "api-chat",
        "qr-admin",
    ];

    fn shipped_focus_text(id: &str) -> String {
        std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../app/core_artifacts/focuses")
                .join(format!("{id}.focus")),
        )
        .unwrap()
    }

    /// (step, external) pairs: the steps each shipped Focus reaches externally.
    /// Pinned so that declaring inputs makes nothing newly external or reachable.
    fn shipped_external_steps(id: &str) -> &'static [&'static str] {
        match id {
            "research-and-buy" => &["research", "recommendation"],
            "role-assessment" => &["fit_analysis", "salary_research", "disposition"],
            "api-chat" => &["reply"],
            _ => &[],
        }
    }

    #[tokio::test]
    async fn declared_inputs_every_shipped_focus_loads_with_its_declarations() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            // load_focus_definition: writing-assistant takes the DB path (its
            // shared_038/040 seed rows), the other five take the YAML path.
            for id in SHIPPED_FOCUS_IDS {
                let def = load_focus_definition(&pool, id)
                    .await
                    .unwrap_or_else(|e| panic!("{id} must load: {e}"));
                let ext: Vec<&str> = def
                    .steps
                    .iter()
                    .filter(|s| s.routing_tier != ExternalAccess::LocalOnly)
                    .map(|s| s.action_id.as_str())
                    .collect();
                assert_eq!(ext, shipped_external_steps(id), "{id}: external steps");
            }
            // writing-assistant's YAML file also passes the YAML-path lint
            // (its DB row shadows it in load_focus_definition above).
            let yaml = parse_focus_text(&shipped_focus_text("writing-assistant")).unwrap();
            lint_declared_inputs(&yaml.focus_id, &yaml.steps).unwrap();
        })
        .await;
    }

    /// Nothing is papered over: for every shipped external step the declaration
    /// plus its field_requirements names equals the names find_tokens finds in
    /// its template (nothing missing, nothing over-declared).
    #[tokio::test]
    async fn declared_inputs_match_exactly_what_each_shipped_template_uses() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            let mut defs: Vec<(String, FocusDefinition)> = SHIPPED_FOCUS_IDS
                .iter()
                .map(|id| {
                    (
                        (*id).to_owned(),
                        parse_focus_text(&shipped_focus_text(id)).unwrap(),
                    )
                })
                .collect();
            // And the seeded database row for writing-assistant.
            defs.push(("writing-assistant(db)".to_owned(), seeded_wa(&pool).await));
            for (id, def) in &defs {
                for s in def
                    .steps
                    .iter()
                    .filter(|s| s.block_stable_id.is_none())
                    .filter(|s| s.routing_tier != ExternalAccess::LocalOnly)
                {
                    let used: std::collections::BTreeSet<String> =
                        crate::conductor::executor::find_tokens(&s.prompt_template)
                            .into_iter()
                            .collect();
                    let declared: std::collections::BTreeSet<String> =
                        s.declared_inputs.iter().cloned().collect();
                    let fields: std::collections::BTreeSet<String> =
                        s.field_requirements.keys().cloned().collect();
                    let covered: std::collections::BTreeSet<String> =
                        declared.union(&fields).cloned().collect();
                    assert_eq!(used, covered, "{id}/{}", s.action_id);
                    // No name is declared that is also a field (no double entry).
                    assert!(declared.is_disjoint(&fields), "{id}/{}", s.action_id);
                }
            }
        })
        .await;
    }

    /// Each shipped external declaration is load-bearing: removing it fails the
    /// lint on that step.
    #[test]
    fn declared_inputs_removing_a_shipped_declaration_fails_the_lint() {
        for id in SHIPPED_FOCUS_IDS {
            let def = parse_focus_text(&shipped_focus_text(id)).unwrap();
            for (i, s) in def.steps.iter().enumerate() {
                if s.declared_inputs.is_empty() {
                    continue;
                }
                let mut steps = def.steps.clone();
                steps[i].declared_inputs.clear();
                let err = lint_declared_inputs(id, &steps).unwrap_err();
                let LifecycleError::ValidationFailed(m) = err else {
                    panic!("expected ValidationFailed");
                };
                assert!(m.contains(&format!("step '{}'", s.action_id)), "{id}: {m}");
            }
        }
    }

    #[test]
    fn declared_inputs_yaml_parses_the_field_and_the_lint_runs_on_that_path() {
        let text = r#"
id: di-yaml
max_routing_tier: 2
steps:
  first:
    routing_tier: 1
    output_var: v
    prompt_template: "x"
  second:
    routing_tier: 2
    prompt_template: "use {v}"
    declared_inputs:
      - v
"#;
        let def = parse_focus_text(text).unwrap();
        assert_eq!(def.steps[0].declared_inputs, Vec::<String>::new());
        assert_eq!(def.steps[1].declared_inputs, ["v"]);
        lint_declared_inputs("di-yaml", &def.steps).unwrap();

        let undeclared = text.replace("    declared_inputs:\n      - v\n", "");
        let def = parse_focus_text(&undeclared).unwrap();
        let LifecycleError::ValidationFailed(m) =
            lint_declared_inputs("di-yaml", &def.steps).unwrap_err()
        else {
            panic!("expected ValidationFailed");
        };
        assert!(m.contains("step 'second'") && m.contains("{v}") && m.contains("does not declare"));
    }

    /// items.id=882 on the YAML path: the same refusal, and a local step is untouched.
    #[test]
    fn persona_context_yaml_an_external_step_naming_it_fails_load() {
        let text = |tier: u8, declared: &str| {
            format!(
                r#"
id: pc-yaml
max_routing_tier: 2
steps:
  only:
    routing_tier: {tier}
    prompt_template: "ctx {{persona_context}}"
{declared}"#
            )
        };
        for declared in ["", "    declared_inputs:\n      - persona_context\n"] {
            let def = parse_focus_text(&text(2, declared)).unwrap();
            let LifecycleError::ValidationFailed(m) =
                lint_declared_inputs("pc-yaml", &def.steps).unwrap_err()
            else {
                panic!("expected ValidationFailed");
            };
            assert!(
                m.contains(
                    "step 'only': an external step cannot name or declare '{persona_context}'"
                ),
                "{m}"
            );
            assert!(!m.contains("does not declare"), "{m}");
        }
        // A local step naming it loads.
        let def = parse_focus_text(&text(1, "")).unwrap();
        lint_declared_inputs("pc-yaml", &def.steps).unwrap();
    }

    /// items.id=903: shared_048 replaces the Writing Assistant's rows, so the stale
    /// shared_038 draft_writing row (and the external step it carried) is gone from a
    /// migrated database, and what is seeded loads.
    #[tokio::test]
    async fn declared_inputs_the_old_writing_assistant_seed_rows_are_gone() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            let old: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM focus_block_customization \
                 WHERE id LIKE 'writing-assistant:%' \
                   AND (id LIKE '%draft_writing%' OR id LIKE '%voice_analysis%')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(old, 0);
            assert!(load_focus_definition_from_db(&pool, "writing-assistant")
                .await
                .unwrap()
                .is_some());
        })
        .await;
    }

    // -- items.id=887: store writers on composition rows --------------------

    /// One composition row for seed_store_focus().
    struct SRow {
        id: &'static str,
        op: Option<&'static str>,
        target: Option<&'static str>,
        args: Option<&'static str>,
        guard: Option<(&'static str, &'static str, Option<&'static str>)>,
        block: Option<&'static str>,
        custom: String,
        trigger: bool,
        /// items.id=889: the raw guard_clauses column (a JSON array), or None.
        clauses: Option<String>,
    }

    /// An ordinary local step recording `out`.
    fn smodel(id: &'static str, out: &str) -> SRow {
        SRow {
            id,
            op: None,
            target: None,
            args: None,
            guard: None,
            block: None,
            custom: serde_json::json!({
                "routing_tier": 1, "prompt_template": "x", "output_var": out
            })
            .to_string(),
            trigger: false,
            clauses: None,
        }
    }

    /// A store writer row: empty customization, as LOAD requires.
    fn swriter(
        id: &'static str,
        op: &'static str,
        target: Option<&'static str>,
        args: Option<&'static str>,
    ) -> SRow {
        SRow {
            id,
            op: Some(op),
            target,
            args,
            guard: None,
            block: None,
            custom: "{}".to_owned(),
            trigger: false,
            clauses: None,
        }
    }

    impl SRow {
        /// items.id=889: the guard_clauses column, raw text (so a test can store
        /// anything).
        fn with_clauses(mut self, raw: &str) -> Self {
            self.clauses = Some(raw.to_owned());
            self
        }

        fn guarded(
            mut self,
            var: &'static str,
            op: &'static str,
            value: Option<&'static str>,
        ) -> Self {
            self.guard = Some((var, op, value));
            self
        }
    }

    async fn seed_store_focus(pool: &sqlx::SqlitePool, focus_id: &str, rows: Vec<SRow>) {
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO focuses
                (focus_id, display_name, description, version, max_routing_tier,
                 output_type, suggest_in_focuses, multi_source_validation,
                 generic_title_template, status, collection_posture,
                 created_at, updated_at)
             VALUES (?, 'Store Writer Test Focus', '', '1.0', 'local_only',
                     'general', '[]', 0, 'Hidden item', 'shipped', 'focus_level',
                     datetime('now'), datetime('now'))",
        )
        .bind(focus_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        for (seq, row) in rows.iter().enumerate() {
            let comp_id = format!("comp-{focus_id}-{}", row.id);
            let (gv, go, gval) = match row.guard {
                Some((v, o, val)) => (Some(v), Some(o), val),
                None => (None, None, None),
            };
            let (anchor, offset) = if row.trigger {
                (Some("topic_date"), Some("+1d"))
            } else {
                (None, None)
            };
            sqlx::query(
                "INSERT INTO focus_block_compositions
                    (id, focus_id, action_id, block_stable_id, sequence_index,
                     schedule_trigger_anchor_field, schedule_trigger_offset,
                     guard_var, guard_op, guard_value, guard_clauses,
                     store_op, store_target, store_args, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, datetime('now'), datetime('now'))",
            )
            .bind(&comp_id)
            .bind(focus_id)
            .bind(row.id)
            .bind(row.block)
            .bind(seq as i64)
            .bind(anchor)
            .bind(offset)
            .bind(gv)
            .bind(go)
            .bind(gval)
            .bind(row.clauses.as_deref())
            .bind(row.op)
            .bind(row.target)
            .bind(row.args)
            .execute(&mut *conn)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO focus_block_customization
                    (id, composition_id, persona_id, customization, created_at, updated_at)
                 VALUES (?, ?, NULL, ?, datetime('now'), datetime('now'))",
            )
            .bind(format!("cust-{comp_id}"))
            .bind(&comp_id)
            .bind(&row.custom)
            .execute(&mut *conn)
            .await
            .unwrap();
        }
    }

    async fn store_load(focus_id: &str, rows: Vec<SRow>) -> Result<FocusDefinition, String> {
        let pool = block_load_pool().await;
        seed_store_focus(&pool, focus_id, rows).await;
        match load_focus_definition_from_db(&pool, focus_id).await {
            Ok(Some(def)) => Ok(def),
            Ok(None) => panic!("no focuses row"),
            Err(LifecycleError::ValidationFailed(m)) => Err(m),
            Err(other) => panic!("expected a LOAD ValidationFailed, got {other:?}"),
        }
    }

    const PUT_INTENT: &str = r#"{"value": "intent_out"}"#;

    #[tokio::test]
    async fn store_load_good_writer_rows_populate_the_typed_row_and_the_step_shape() {
        with_temp_data_root(async {
            let def = store_load(
                "sw-ok",
                vec![
                    smodel("route", "intent_out"),
                    swriter(
                        "lock",
                        "session_put",
                        Some("locked_intent"),
                        Some(PUT_INTENT),
                    ),
                ],
            )
            .await
            .unwrap();
            assert!(def.steps[0].store_op.is_none());
            let w = &def.steps[1];
            let op = w.store_op.as_ref().expect("a typed store row");
            assert_eq!(op.op, store_op::Op::SessionPut);
            assert_eq!(op.target.as_deref(), Some("locked_intent"));
            assert_eq!(op.arg(store_op::Slot::Value), Some("intent_out"));
            // Not a model step, not a block: LocalOnly, no template, no output.
            assert_eq!(w.routing_tier, ExternalAccess::LocalOnly);
            assert!(w.block_stable_id.is_none() && w.output_var.is_none());
            assert!(w.prompt_template.is_empty() && !w.requires_user_handoff);
            assert_eq!(analyze_guarded_composition("sw-ok", &def.steps).unwrap(), 1);
        })
        .await;
    }

    /// A whole case flow: ids published by one writer feed a later writer and a
    /// guard, every operation of the closed set loads.
    #[tokio::test]
    async fn store_load_a_full_case_flow_loads() {
        with_temp_data_root(async {
            let def = store_load(
                "sw-flow",
                vec![
                    smodel("lab", "label_out"),
                    // items.id=891: the two devices are entities this Focus owns,
                    // published by entity_find_or_create rows.
                    swriter(
                        "ent",
                        "entity_find_or_create",
                        Some("ent_out"),
                        Some(r#"{"label":"label_out"}"#),
                    ),
                    smodel("sym", "sym_out"),
                    smodel("strat", "strat_out"),
                    smodel("outc", "outc_out"),
                    swriter(
                        "ents",
                        "entity_find_or_create",
                        Some("ents_out"),
                        Some(r#"{"label":"label_out"}"#),
                    ),
                    smodel("field", "field_out"),
                    smodel("value", "value_out"),
                    swriter(
                        "fact",
                        "entity_fact_put",
                        None,
                        Some(r#"{"entity":"ent_out","field":"field_out","value":"value_out"}"#),
                    ),
                    smodel("desc", "desc_out"),
                    smodel("hand", "hand_out"),
                    swriter("hold", "latch", None, None).guarded(
                        "write_mode",
                        "eq",
                        Some("suppressed"),
                    ),
                    swriter(
                        "open",
                        "case_open",
                        Some("new_case"),
                        Some(r#"{"entity":"ent_out","label":"label_out","symptoms":"sym_out"}"#),
                    )
                    .guarded("write_mode", "eq", Some("open")),
                    swriter(
                        "remember",
                        "session_put",
                        Some("active_case_id"),
                        Some(r#"{"value":"new_case"}"#),
                    )
                    .guarded("new_case", "present", None),
                    swriter(
                        "log",
                        "strategy_append",
                        None,
                        Some(r#"{"case":"new_case","strategy":"strat_out","outcome":"outc_out"}"#),
                    )
                    .guarded("new_case", "present", None),
                    swriter(
                        "advance",
                        "case_update",
                        None,
                        Some(r#"{"case":"active_case_id","outcome":"outc_out"}"#),
                    )
                    .guarded("active_case_id", "present", None),
                    swriter(
                        "delta",
                        "delta_record",
                        Some("new_delta"),
                        Some(
                            r#"{"entities":"ents_out","description":"desc_out","case":"new_case"}"#,
                        ),
                    )
                    .guarded("new_case", "present", None),
                    swriter(
                        "confirm",
                        "delta_confirm",
                        None,
                        Some(r#"{"handle":"hand_out"}"#),
                    )
                    .guarded("new_delta", "present", None),
                    swriter(
                        "event",
                        "delta_changed",
                        None,
                        Some(r#"{"delta":"new_delta","entity":"ent_out"}"#),
                    )
                    .guarded("new_delta", "present", None),
                    smodel("answer", "answer_out"),
                ],
            )
            .await;
            let def = def.unwrap_or_else(|m| panic!("a full case flow must load: {m}"));
            let ops: Vec<&str> = def
                .steps
                .iter()
                .filter_map(|s| s.store_op.as_ref().map(|o| o.op.as_str()))
                .collect();
            assert_eq!(
                ops,
                [
                    "entity_find_or_create",
                    "entity_find_or_create",
                    "entity_fact_put",
                    "latch",
                    "case_open",
                    "session_put",
                    "strategy_append",
                    "case_update",
                    "delta_record",
                    "delta_confirm",
                    "delta_changed"
                ]
            );
        })
        .await;
    }

    /// items.id=891 at the loader: an entity slot names the id an earlier
    /// entity_find_or_create row published, and the entity writers are for a
    /// focus_level Focus only.
    #[tokio::test]
    async fn store_load_refuses_a_model_named_entity_and_a_per_field_entity_writer() {
        with_temp_data_root(async {
            // A model output as an entity id.
            let m = store_load(
                "ent-model",
                vec![
                    smodel("e", "ent_out"),
                    smodel("l", "label_out"),
                    swriter(
                        "open",
                        "case_open",
                        Some("new_case"),
                        Some(r#"{"entity":"ent_out","label":"label_out"}"#),
                    ),
                    smodel("z", "zz"),
                ],
            )
            .await
            .unwrap_err();
            assert!(
                m.contains("a model never names an entity id") && m.contains("'ent_out'"),
                "{m}"
            );

            // The same rows with the device made by entity_find_or_create load.
            let rows = || {
                vec![
                    smodel("l", "label_out"),
                    swriter(
                        "ent",
                        "entity_find_or_create",
                        Some("ent_out"),
                        Some(r#"{"label":"label_out"}"#),
                    ),
                    swriter(
                        "open",
                        "case_open",
                        Some("new_case"),
                        Some(r#"{"entity":"ent_out","label":"label_out"}"#),
                    ),
                    smodel("z", "zz"),
                ]
            };
            let ok = store_load("ent-ok", rows()).await;
            assert!(ok.is_ok(), "{:?}", ok.err());

            // A per_field Focus may not carry an entity writer at all.
            let pool = block_load_pool().await;
            seed_store_focus(&pool, "ent-per-field", rows()).await;
            sqlx::query("UPDATE focuses SET collection_posture = 'per_field' WHERE focus_id = ?")
                .bind("ent-per-field")
                .execute(&pool)
                .await
                .unwrap();
            let m = match load_focus_definition_from_db(&pool, "ent-per-field").await {
                Err(LifecycleError::ValidationFailed(m)) => m,
                other => panic!("expected a LOAD refusal, got {other:?}"),
            };
            assert!(
                m.contains("focus_level") && m.contains("entity_find_or_create"),
                "{m}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn store_load_rejections_each_have_their_own_message() {
        with_temp_data_root(async {
            let put = |target: &'static str| {
                vec![
                    smodel("route", "intent_out"),
                    swriter("w", "session_put", Some(target), Some(PUT_INTENT)),
                ]
            };
            let with_arg = |op: &'static str, target: Option<&'static str>, args: &'static str| {
                vec![
                    smodel("a", "v"),
                    swriter("w", op, target, Some(args)),
                    smodel("z", "zz"),
                ]
            };
            let cases: Vec<(&str, Vec<SRow>, &str)> = vec![
                (
                    "unknown op",
                    vec![smodel("a", "v"), swriter("w", "drop_table", None, None)],
                    "unknown store_op 'drop_table'",
                ),
                (
                    "target without op",
                    vec![
                        smodel("a", "v"),
                        SRow {
                            target: Some("locked_intent"),
                            ..swriter("w", "latch", None, None)
                        }
                        .no_op(),
                    ],
                    "without store_op",
                ),
                (
                    "latch through session_put",
                    put("write_mode"),
                    "can only be set by the latch operation",
                ),
                ("derived target", put("case_context"), "derived, read-only"),
                (
                    "unknown target",
                    put("anything_else"),
                    "not a registered session variable",
                ),
                (
                    "latch with args",
                    vec![smodel("a", "v"), swriter("w", "latch", None, Some("{}"))],
                    "takes no store_args",
                ),
                (
                    "unknown slot",
                    with_arg(
                        "session_put",
                        Some("locked_intent"),
                        r#"{"value":"v","bogus":"v"}"#,
                    ),
                    "has no slot 'bogus'",
                ),
                (
                    "missing slot",
                    with_arg("case_open", None, r#"{"entity":"v"}"#),
                    "needs slot 'label'",
                ),
                (
                    "argument from a later row",
                    vec![
                        swriter("w", "session_put", Some("locked_intent"), Some(PUT_INTENT)),
                        smodel("route", "intent_out"),
                    ],
                    "cannot sit before the data it needs",
                ),
                (
                    "argument nobody produces",
                    with_arg("session_put", Some("locked_intent"), r#"{"value":"ghost"}"#),
                    "no earlier step produces",
                ),
                (
                    "derived argument",
                    with_arg(
                        "session_put",
                        Some("locked_intent"),
                        r#"{"value":"case_context"}"#,
                    ),
                    "derived name",
                ),
                (
                    "system token argument",
                    with_arg(
                        "session_put",
                        Some("locked_intent"),
                        r#"{"value":"user_input"}"#,
                    ),
                    "never a store argument",
                ),
                (
                    "write_mode argument",
                    with_arg(
                        "session_put",
                        Some("locked_intent"),
                        r#"{"value":"write_mode"}"#,
                    ),
                    "only the latch operation touches the one-time latch",
                ),
                (
                    "published name collides",
                    with_arg(
                        "case_open",
                        Some("active_case_id"),
                        r#"{"entity":"v","label":"v"}"#,
                    ),
                    "collides",
                ),
                (
                    "optional session argument unguarded",
                    with_arg(
                        "case_update",
                        None,
                        r#"{"case":"active_case_id","outcome":"v"}"#,
                    ),
                    "needs a guard on 'active_case_id'",
                ),
                (
                    "writer cites a block",
                    vec![
                        smodel("a", "v"),
                        SRow {
                            block: Some("cb-06"),
                            ..swriter("w", "latch", None, None)
                        },
                    ],
                    "cannot also cite a building block",
                ),
                (
                    "writer with a schedule trigger",
                    vec![
                        smodel("a", "v"),
                        SRow {
                            trigger: true,
                            ..swriter("w", "latch", None, None)
                        },
                    ],
                    "cannot carry a schedule trigger",
                ),
                (
                    "writer with customization",
                    vec![
                        smodel("a", "v"),
                        SRow {
                            custom: r#"{"prompt_template":"x"}"#.to_owned(),
                            ..swriter("w", "latch", None, None)
                        },
                    ],
                    "takes no customization",
                ),
                (
                    "a path of writers alone",
                    vec![swriter("w", "latch", None, None)],
                    "runs no step",
                ),
                (
                    "guard on an unknown variable still checked",
                    vec![
                        smodel("a", "v"),
                        swriter("w", "latch", None, None).guarded("ghost", "present", None),
                    ],
                    "unknown variable",
                ),
            ];
            for (i, (label, rows, want)) in cases.into_iter().enumerate() {
                let m = store_load(&format!("sw-rej-{i}"), rows).await.unwrap_err();
                assert!(m.contains(want), "{label}: expected '{want}' in: {m}");
                assert!(m.contains(&format!("Focus 'sw-rej-{i}'")), "{label}: {m}");
            }
        })
        .await;
    }

    impl SRow {
        /// A row with store_target set and store_op NULL (half set).
        fn no_op(mut self) -> Self {
            self.op = None;
            self
        }
    }

    /// A writer's arguments may be tainted (the strategy log is a summary written
    /// by a step whose prompt held case_context). The writer is not tainted
    /// itself: its template is empty and it records nothing, so extraction and
    /// the external-step rules see exactly what they saw before.
    #[tokio::test]
    async fn store_load_a_tainted_argument_is_allowed_and_the_writer_is_not_tainted() {
        with_temp_data_root(async {
            let mut summarise = smodel("summarise", "summary");
            summarise.custom = serde_json::json!({
                "routing_tier": 1,
                "prompt_template": "Summarise: {case_context}",
                "output_var": "summary"
            })
            .to_string();
            let def = store_load(
                "sw-taint",
                vec![
                    summarise,
                    swriter(
                        "keep",
                        "session_put",
                        Some("locked_intent"),
                        Some(r#"{"value":"summary"}"#),
                    ),
                    smodel("answer", "answer_out"),
                ],
            )
            .await
            .unwrap_or_else(|m| panic!("a tainted argument must load: {m}"));
            let taint = crate::conductor::taint::taint_closure(
                &def.steps,
                &row_output_vars(&def.steps),
                crate::conductor::declared_inputs::bound_names(),
            );
            assert!(taint.actions.contains("summarise"));
            assert!(!taint.actions.contains("keep"), "the writer is not tainted");
            assert!(taint.vars.contains("summary"));
        })
        .await;
    }

    /// items.id=387: the hand-off return row through the real loader. Guarded on
    /// handoff_pending being present it loads; unguarded or guarded on anything
    /// else it is refused, and the two names stay out of session_put.
    #[tokio::test]
    async fn store_load_handoff_ingest_needs_its_guard_and_the_names_stay_reserved() {
        with_temp_data_root(async {
            let ingest = || swriter("ing", "handoff_ingest", Some("draft_ref"), None);
            let def = store_load(
                "ho-ok",
                vec![
                    smodel("a", "v"),
                    ingest().guarded("handoff_pending", "present", None),
                ],
            )
            .await
            .unwrap_or_else(|m| panic!("a guarded hand-off return must load: {m}"));
            assert!(def.steps.iter().any(|s| s
                .store_op
                .as_ref()
                .is_some_and(|o| o.op.as_str() == "handoff_ingest")));

            let cases = vec![
                (
                    "unguarded",
                    vec![smodel("a", "v"), ingest()],
                    "needs a guard on 'handoff_pending'",
                ),
                (
                    "guarded on absent",
                    vec![
                        smodel("a", "v"),
                        ingest().guarded("handoff_pending", "absent", None),
                    ],
                    "needs a guard on 'handoff_pending'",
                ),
                (
                    "guarded on the other name",
                    vec![
                        smodel("a", "v"),
                        ingest().guarded("handoff_received", "present", None),
                    ],
                    "needs a guard on 'handoff_pending'",
                ),
                (
                    "session_put to a hand-off name",
                    vec![
                        smodel("a", "v"),
                        swriter(
                            "put",
                            "session_put",
                            Some("handoff_pending"),
                            Some(r#"{"value":"v"}"#),
                        ),
                    ],
                    "hand-off name",
                ),
                (
                    "a hand-off name as an argument",
                    vec![
                        smodel("a", "v"),
                        swriter(
                            "put",
                            "session_put",
                            Some("locked_intent"),
                            Some(r#"{"value":"handoff_received"}"#),
                        )
                        .guarded("handoff_received", "present", None),
                    ],
                    "hand-off name",
                ),
                (
                    "an output variable named like a hand-off name",
                    vec![smodel("a", "handoff_pending")],
                    "output_var 'handoff_pending'",
                ),
            ];
            for (i, (label, rows, want)) in cases.into_iter().enumerate() {
                let m = store_load(&format!("ho-rej-{i}"), rows).await.unwrap_err();
                assert!(m.contains(want), "{label}: expected '{want}' in: {m}");
            }
        })
        .await;
    }

    // -- items.id=387 (S3): the render block cb-15 -------------------------------------

    /// A render block row citing cb-15 with this configuration.
    fn srender(id: &'static str, custom: serde_json::Value) -> SRow {
        SRow {
            id,
            op: None,
            target: None,
            args: None,
            guard: None,
            block: Some("cb-15"),
            custom: custom.to_string(),
            trigger: false,
            clauses: None,
        }
    }

    fn starter_cfg(template: &str, declared: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "display_name": "Hand-off starter",
            "output_var": "starter_text",
            "template": template,
            "declared_inputs": declared,
        })
    }

    const FIXTURE_STARTER: &str = "Please write a short reply to a customer who asks for a refund.";
    const FIXTURE_ACK: &str = "Thanks, your reply was received and saved.";

    /// THE FIXTURE FOCUS of the hand-off (items.id=387): the outbound row, the return
    /// rows and nothing else, all in one Focus because the two session names are keyed
    /// by (chat, Focus). Static text only (items.id=884 flipped
    /// STORE_NAMES_EXTERNAL_ALLOWED, so a starter may now declare a store-backed name
    /// and {user_input}; this fixture does not need to).
    ///   offer  a render row, guarded on no hand-off pending: the starter
    ///   ack    a render row, guarded on a hand-off pending: the reply of the return
    ///          pass. It sits BEFORE the return row because the ingest row records
    ///          nothing on the track, and a real Focus follows it with model steps (B7c).
    ///          It marks the hand-off pending again, and the return row clears it.
    ///   take   handoff_ingest, guarded on a hand-off pending
    fn fixture_rows() -> Vec<SRow> {
        vec![
            srender("offer", starter_cfg(FIXTURE_STARTER, &[])).guarded(
                "handoff_pending",
                "absent",
                None,
            ),
            SRow {
                custom: serde_json::json!({
                    "display_name": "Return acknowledgement",
                    "output_var": "ack_text",
                    "template": FIXTURE_ACK,
                    "declared_inputs": [],
                })
                .to_string(),
                ..srender("ack", serde_json::Value::Null)
            }
            .guarded("handoff_pending", "present", None),
            swriter("take", "handoff_ingest", Some("draft_ref"), None).guarded(
                "handoff_pending",
                "present",
                None,
            ),
        ]
    }

    #[tokio::test]
    async fn store_load_a_render_row_loads_as_a_local_block_row_with_its_template() {
        with_temp_data_root(async {
            let def = store_load(
                "rb-ok",
                vec![
                    smodel("supply", "topic"),
                    srender("offer", starter_cfg("Help me with {topic}.", &["topic"])),
                ],
            )
            .await
            .unwrap_or_else(|m| panic!("a render row after its producer must load: {m}"));
            let step = def.steps.iter().find(|s| s.action_id == "offer").unwrap();
            assert!(step.is_render_block() && step.is_external_for_lint());
            assert_eq!(step.routing_tier, ExternalAccess::LocalOnly);
            assert_eq!(step.block_stable_id.as_deref(), Some("cb-15"));
            assert_eq!(step.prompt_template, "Help me with {topic}.");
            assert_eq!(step.declared_inputs, ["topic"]);
            assert_eq!(step.output_var.as_deref(), Some("starter_text"));
            assert!(step.field_requirements.is_empty());
            // A render row is the pass's reply: it may be the last row.
            assert_eq!(
                row_output_vars(&def.steps),
                [Some("topic".to_owned()), Some("starter_text".to_owned())]
            );
            // And the next row may be anything: it is not a pure block's verdict.
            let def = store_load(
                "rb-mid",
                vec![
                    srender("offer", starter_cfg("Fixed text.", &[])),
                    smodel("after", "after_out"),
                ],
            )
            .await
            .unwrap_or_else(|m| panic!("{m}"));
            assert_eq!(def.steps.len(), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn store_load_the_fixture_focus_loads_with_two_paths() {
        with_temp_data_root(async {
            let def = store_load("ho-fixture-load", fixture_rows())
                .await
                .unwrap_or_else(|m| panic!("the fixture Focus must load: {m}"));
            assert_eq!(def.steps.len(), 3);
            assert_eq!(
                analyze_guarded_composition("ho-fixture-load", &def.steps).unwrap(),
                2,
                "one path to offer, one to ack and take"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn store_load_a_render_row_is_linted_as_an_external_step() {
        with_temp_data_root(async {
            let cases: Vec<(&str, Vec<SRow>, &str)> = vec![
                (
                    "a name the template does not declare",
                    vec![
                        smodel("supply", "topic"),
                        srender("offer", starter_cfg("Help with {topic}.", &[])),
                    ],
                    "not in declared_inputs",
                ),
                (
                    "persona_context",
                    vec![srender(
                        "offer",
                        starter_cfg("Hi {persona_context}", &["persona_context"]),
                    )],
                    "never an input",
                ),
                (
                    "previous_output declared but unused",
                    vec![srender("offer", starter_cfg("Hi.", &["previous_output"]))],
                    "never an input",
                ),
                (
                    "a declared name no earlier row produces",
                    vec![srender("offer", starter_cfg("Hi {ghost}", &["ghost"]))],
                    "ghost",
                ),
                (
                    "a device name (never external, whatever the flag says)",
                    vec![srender(
                        "offer",
                        starter_cfg("Device: {subject_context}", &["subject_context"]),
                    )],
                    "cannot name or declare 'subject_context'",
                ),
                (
                    "a variable a step that read a device name produced",
                    vec![
                        {
                            let mut m = smodel("tainted", "tainted_v");
                            m.custom = serde_json::json!({
                                "routing_tier": 1,
                                "prompt_template": "Context: {subject_context}",
                                "output_var": "tainted_v"
                            })
                            .to_string();
                            m
                        },
                        srender("offer", starter_cfg("Hi {tainted_v}", &["tainted_v"])),
                    ],
                    "cannot name or declare 'tainted_v'",
                ),
                (
                    "an unknown key in the customization",
                    vec![srender("offer", {
                        let mut c = starter_cfg("Hi.", &[]);
                        c["tier"] = serde_json::json!(3);
                        c
                    })],
                    "unknown field",
                ),
                (
                    "a bound name as the output variable",
                    vec![srender("offer", {
                        let mut c = starter_cfg("Hi.", &[]);
                        c["output_var"] = serde_json::json!("content_brief");
                        c
                    })],
                    "output_var",
                ),
            ];
            for (i, (label, rows, want)) in cases.into_iter().enumerate() {
                let m = store_load(&format!("rb-rej-{i}"), rows).await.unwrap_err();
                assert!(m.contains(want), "{label}: expected '{want}' in: {m}");
                assert!(m.contains("offer"), "{label}: names the row: {m}");
            }
        })
        .await;
    }

    /// The S2 consequence, after items.id=884's flip: {user_input} is declarable by a
    /// starter in a Focus with no return row, and now also in a Focus that has one (the
    /// paste-bearing window is the user's own text, and the outbound review and the
    /// copy-time review are the gates). A store-backed declared input counts as
    /// personal on the starter's record (handoff_render::inherit_from_inputs, rule 2).
    #[tokio::test]
    async fn store_load_user_input_in_a_starter_loads_with_and_without_the_return_row() {
        with_temp_data_root(async {
            let starter = || srender("offer", starter_cfg("Q: {user_input}", &["user_input"]));
            store_load("rb-ui-plain", vec![starter()])
                .await
                .unwrap_or_else(|m| panic!("without a return row it loads: {m}"));
            store_load(
                "rb-ui-ret",
                vec![
                    starter().guarded("handoff_pending", "absent", None),
                    swriter("take", "handoff_ingest", Some("draft_ref"), None).guarded(
                        "handoff_pending",
                        "present",
                        None,
                    ),
                    smodel("after", "after_out"),
                ],
            )
            .await
            .unwrap_or_else(|m| panic!("with a return row it loads too: {m}"));
            // And a starter may declare a store-backed bound name (content_brief).
            store_load(
                "rb-brief",
                vec![srender(
                    "offer",
                    starter_cfg("Brief: {content_brief}", &["content_brief"]),
                )],
            )
            .await
            .unwrap_or_else(|m| panic!("a declared bound name loads: {m}"));
            // The hand-off marker is a bound name too, and loads the same way.
            store_load(
                "rb-handoff-name",
                vec![srender(
                    "offer",
                    starter_cfg("Id {handoff_pending}", &["handoff_pending"]),
                )],
            )
            .await
            .unwrap_or_else(|m| panic!("a declared hand-off name loads: {m}"));
        })
        .await;
    }

    // -- execute(): a render row over a real encrypted outputs.db -----------------------

    fn render_step(id: &str, template: &str, declared: &[&str]) -> ActionDefinition {
        let cfg = starter_cfg(template, declared);
        let parsed = crate::conductor::handoff_render::parse(&cfg).unwrap();
        crate::conductor::handoff_render::expand(&parsed, id, cfg, "g")
    }

    async fn pending_of(
        run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
        chat: &str,
    ) -> Option<String> {
        let mut conn = outputs(run).await;
        crate::persistence::session_store::get_session_variable(
            &mut conn,
            chat,
            "f",
            "handoff_pending",
        )
        .await
        .unwrap()
        .map(|v| v.value)
    }

    #[tokio::test]
    async fn execute_renders_declared_inputs_only_records_the_starter_and_marks_pending() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![render_step("offer", "Help me with {topic}.", &["topic"])],
                Some("chat-hr"),
                &[
                    ("topic", "a refund"),
                    // In the pass, not declared by the row: never used.
                    ("other", "UNDECLARED-VALUE"),
                ],
            );
            assert!(run.execute().await.unwrap().is_none());

            let track = run.task_track.as_ref().unwrap();
            let last = track.steps().last().unwrap();
            assert_eq!(last.action_id, "offer");
            assert_eq!(last.output_var.as_deref(), Some("starter_text"));
            assert_eq!(last.content, "Help me with a refund.");
            assert_eq!(track.last_output(), Some("Help me with a refund."));
            // The pending id is this run's and this row's.
            assert_eq!(
                pending_of(&run, "chat-hr").await,
                Some(crate::conductor::handoff_render::handoff_id(
                    &run.focus_run_id.clone().unwrap(),
                    "offer"
                ))
            );
            // A block row emits nothing live: the starter arrives as the reply.
            assert!(run.emitted_for_test.lock().unwrap().is_empty());
            // And it is never read by extraction.
            let def = run.focus_def.clone().unwrap();
            assert!(extraction_step_outputs(track, &def)
                .iter()
                .all(|(id, _)| id != "offer"));
        })
        .await;
    }

    /// items.id=883: the starter is an external text, so it carries the user's own turns
    /// only. The run's full window (a model turn with a known fact) never reaches it.
    #[tokio::test]
    async fn the_starter_carries_the_users_turns_and_never_a_model_turn() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![render_step("offer", "Q: {user_input}", &["user_input"])],
                Some("chat-883"),
                &[],
            );
            run.user_input =
                "User: my printer is an HP\nAssistant: Since you work at KNOWN-QUOKKA, retry\n"
                    .to_owned();
            run.external_input = "User: my printer is an HP\n".to_owned();
            assert!(run.execute().await.unwrap().is_none());
            let starter = run.task_track.as_ref().unwrap().last_output().unwrap();
            assert_eq!(starter, "Q: User: my printer is an HP");
            assert!(!starter.contains("KNOWN-QUOKKA") && !starter.contains("Assistant:"));
        })
        .await;
    }

    /// new() defaults the external text to the run's own input (a run with no history),
    /// so a caller that passes no window changes nothing.
    #[tokio::test]
    async fn a_new_run_defaults_its_external_input_to_its_user_input() {
        with_temp_data_root(async {
            let run = writer_run(vec![render_step("offer", "Fixed.", &[])], None, &[]);
            assert_eq!(run.external_input, run.user_input);
        })
        .await;
    }

    /// items.id=387 S4: the starter's record inherits the highest sensitivity and any
    /// personal flag of the steps that produced its DECLARED inputs, and nothing from
    /// a sensitive variable it does not declare.
    #[tokio::test]
    async fn the_starter_record_inherits_its_inputs_sensitivity_and_personal_flag() {
        with_temp_data_root(async {
            let producer = |id: &str, var: &str, sev: i32, flagged: bool| TaskStep {
                action_id: id.to_owned(),
                output_var: Some(var.to_owned()),
                content: format!("{id} content"),
                sensitivity_severity: sev,
                routing_tier_used: 1,
                personal_flagged: flagged,
                audit_unavailable: flagged,
                truncated: false,
                producer: None,
            };
            let record_of = |run: &FocusRun<crate::conductor::privacy::logger::TestLogger>| {
                run.task_track
                    .as_ref()
                    .unwrap()
                    .steps()
                    .iter()
                    .find(|s| s.action_id == "offer")
                    .cloned()
                    .expect("the starter was recorded")
            };

            // Declared input from a flagged, sensitivity-3 step.
            let mut run = writer_run(
                vec![render_step("offer", "About {topic}.", &["topic"])],
                Some("chat-hs"),
                &[],
            );
            {
                let t = run.task_track.as_mut().unwrap();
                t.add_step(producer("p1", "topic", 3, true));
                t.add_step(producer("p2", "unrelated", 4, true));
            }
            assert!(run.execute().await.unwrap().is_none());
            let rec = record_of(&run);
            assert_eq!(
                rec.sensitivity_severity, 3,
                "the declared input's, not the unrelated 4"
            );
            assert!(rec.personal_flagged && rec.audit_unavailable);
            assert_eq!(rec.routing_tier_used, 1);

            // Declared input from a plain step: the starter stays general and unflagged
            // even though another, undeclared variable in the pass is sensitive.
            let mut run = writer_run(
                vec![render_step("offer", "About {topic}.", &["topic"])],
                Some("chat-hs2"),
                &[],
            );
            {
                let t = run.task_track.as_mut().unwrap();
                t.add_step(producer("p1", "topic", 1, false));
                t.add_step(producer("p2", "unrelated", 4, true));
            }
            assert!(run.execute().await.unwrap().is_none());
            let rec = record_of(&run);
            assert_eq!(rec.sensitivity_severity, 1);
            assert!(!rec.personal_flagged && !rec.audit_unavailable);
        })
        .await;
    }

    /// THE RIDER (items.id=884's flip, 2026-11-15): a render row's DECLARED input that
    /// is store-backed counts as personal on the starter's record, though no step
    /// produced it. A bound name seeded from the artifact store (content_brief) here;
    /// an ordinary declared variable beside it adds nothing.
    #[tokio::test]
    async fn a_declared_store_backed_input_makes_the_starter_record_personal() {
        use crate::persistence::pass_artifact_store::{put_artifact, ArtifactKind, ArtifactWrite};
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![render_step(
                    "offer",
                    "Brief: {content_brief}",
                    &["content_brief"],
                )],
                Some("chat-rider"),
                &[],
            );
            {
                let mut conn = outputs(&run).await;
                put_artifact(
                    &mut conn,
                    &ArtifactWrite {
                        context_key: "chat-rider",
                        focus_id: "f",
                        kind: ArtifactKind::ContentBrief,
                        content: "THE BRIEF",
                        written_by_run: "r0",
                        expected_version: None,
                    },
                )
                .await
                .unwrap();
            }
            assert!(run.execute().await.unwrap().is_none());
            let rec = run
                .task_track
                .as_ref()
                .unwrap()
                .steps()
                .iter()
                .find(|s| s.action_id == "offer")
                .cloned()
                .expect("the starter was recorded");
            assert_eq!(rec.content, "Brief: THE BRIEF");
            assert_eq!(
                rec.sensitivity_severity, 2,
                "personal, from the store-backed input"
            );
            assert!(rec.personal_flagged, "flagged personal");
            assert!(
                !rec.audit_unavailable,
                "a store read has no audit entry to lose"
            );
            assert_eq!(rec.routing_tier_used, 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_latched_chat_gets_the_starter_and_no_pending_marker() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![render_step("offer", "Fixed starter.", &[])],
                Some("chat-hl"),
                &[],
            );
            let mut conn = outputs(&run).await;
            crate::persistence::session_store::latch_write_suppressed(
                &mut conn, "chat-hl", "f", "r0",
            )
            .await
            .unwrap();
            assert!(run.execute().await.unwrap().is_none());
            assert_eq!(
                run.task_track.as_ref().unwrap().last_output(),
                Some("Fixed starter.")
            );
            assert_eq!(pending_of(&run, "chat-hl").await, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_run_with_no_chat_renders_the_starter_and_records_nothing() {
        with_temp_data_root(async {
            let mut run = writer_run(vec![render_step("offer", "Fixed starter.", &[])], None, &[]);
            assert!(run.execute().await.unwrap().is_none());
            assert_eq!(
                run.task_track.as_ref().unwrap().last_output(),
                Some("Fixed starter.")
            );
        })
        .await;
    }

    #[tokio::test]
    async fn an_empty_starter_fails_the_pass_and_marks_nothing() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![render_step("offer", "{topic}", &["topic"])],
                Some("chat-he"),
                &[],
            );
            assert!(run.execute().await.is_err());
            assert!(run.task_track.as_ref().unwrap().steps().is_empty());
            assert_eq!(pending_of(&run, "chat-he").await, None);
        })
        .await;
    }

    #[tokio::test]
    async fn a_value_with_braces_cannot_pull_in_an_undeclared_value() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![render_step("offer", "Topic: {topic}", &["topic"])],
                Some("chat-hb"),
                &[("topic", "see {secret_var}"), ("secret_var", "HIDDEN")],
            );
            assert!(run.execute().await.unwrap().is_none());
            let out = run.task_track.as_ref().unwrap().last_output().unwrap();
            assert_eq!(out, "Topic: see (secret_var)");
            assert!(!out.contains("HIDDEN"));
        })
        .await;
    }

    // -- the full two-pass test on the fixture Focus --------------------------------------

    /// OUTBOUND, COPY-REVIEW TEXT, PASTE, INGEST, through the real loader and execute().
    /// The copy review itself needs an AppHandle and is not unit-testable (consent.rs
    /// says so); what is pinned is its INPUT: the starter is the pass's last output,
    /// exactly the template, which is the text "Copy last response" hands to it.
    #[tokio::test]
    async fn the_fixture_focus_runs_outbound_then_paste_then_ingest() {
        with_temp_data_root(async {
            const CHAT: &str = "chat-fx";
            const PASTE: &str =
                "  {raw} Dear customer,\n\nYour refund is approved. \u{2014} thanks\n";
            let mut def = store_load("ho-fixture-run", fixture_rows())
                .await
                .unwrap_or_else(|m| panic!("{m}"));
            // The test pool seeds every Focus focus_level; a hand-off Focus like the
            // Writing Assistant is per_field, which the consent gate never consults.
            def.collection_posture = CollectionPosture::PerField;

            let new_run = |def: &FocusDefinition| {
                let mut run = tier3_ready_run(false);
                run.focus_def = Some(def.clone());
                run.context_key = Some(CHAT.to_owned());
                run
            };

            // PASS 1, outbound: no hand-off pending, so `offer` runs and `ack`/`take` do not.
            let mut run1 = new_run(&def);
            assert!(run1.execute().await.unwrap().is_none());
            assert_eq!(ran_ids(&run1), ["offer"]);
            let starter = run1.task_track.as_ref().unwrap().last_output().unwrap();
            assert_eq!(starter, FIXTURE_STARTER, "the text the copy review sees");
            let pending = pending_of(&run1, CHAT)
                .await
                .expect("a hand-off is pending");
            assert_eq!(
                pending,
                crate::conductor::handoff_render::handoff_id(
                    &run1.focus_run_id.clone().unwrap(),
                    "offer"
                )
            );
            assert!(extraction_step_outputs(run1.task_track.as_ref().unwrap(), &def).is_empty());

            // PASS 2, return: the paste is the next turn. `ack` is the reply, `take`
            // ingests the paste and clears the hand-off.
            let mut run2 = new_run(&def);
            run2.set_current_turn(PASTE.to_owned());
            assert!(run2.execute().await.unwrap().is_none());
            assert_eq!(ran_ids(&run2), ["ack"]);
            assert_eq!(
                run2.task_track.as_ref().unwrap().last_output(),
                Some(FIXTURE_ACK)
            );
            assert_eq!(
                pending_of(&run2, CHAT).await,
                None,
                "the hand-off is settled"
            );
            let handle = run2.store_vars.get("draft_ref").cloned().expect("a handle");
            let mut conn = outputs(&run2).await;
            let received = crate::persistence::session_store::get_session_variable(
                &mut conn,
                CHAT,
                "f",
                "handoff_received",
            )
            .await
            .unwrap()
            .expect("received is set")
            .value;
            assert_eq!(received, handle);
            // Read by handle: the exact paste, as an untrusted draft.
            let draft = crate::persistence::handoff_draft_store::read_draft_by_handle(
                &mut conn, "f", &handle,
            )
            .await
            .unwrap();
            assert_eq!(draft.as_str(), PASTE);
            // The paste is not in the reply, the track or any recorded output.
            for step in run2.task_track.as_ref().unwrap().steps() {
                assert!(!step.content.contains("Dear customer"));
            }

            // PASS 3: nothing is pending now, so the next turn starts a new hand-off.
            let mut run3 = new_run(&def);
            assert!(run3.execute().await.unwrap().is_none());
            assert_eq!(ran_ids(&run3), ["offer"]);
            assert!(pending_of(&run3, CHAT).await.is_some());
            // The earlier reply is still received until a newer one replaces it.
            let still = crate::persistence::session_store::get_session_variable(
                &mut conn,
                CHAT,
                "f",
                "handoff_received",
            )
            .await
            .unwrap()
            .unwrap()
            .value;
            assert_eq!(still, handle);
        })
        .await;
    }

    /// A return pass with no turn (a resumed or swept run) fails closed at `take` and
    /// leaves the hand-off pending, so the reply can still be pasted.
    #[tokio::test]
    async fn a_return_pass_without_a_turn_fails_and_keeps_the_hand_off_pending() {
        with_temp_data_root(async {
            const CHAT: &str = "chat-fy";
            let mut def = store_load("ho-fixture-noturn", fixture_rows())
                .await
                .unwrap_or_else(|m| panic!("{m}"));
            def.collection_posture = CollectionPosture::PerField;
            let mut run1 = tier3_ready_run(false);
            run1.focus_def = Some(def.clone());
            run1.context_key = Some(CHAT.to_owned());
            assert!(run1.execute().await.unwrap().is_none());
            let before = pending_of(&run1, CHAT).await.unwrap();

            let mut run2 = tier3_ready_run(false);
            run2.focus_def = Some(def);
            run2.context_key = Some(CHAT.to_owned());
            assert!(run2.execute().await.is_err(), "no turn: take fails closed");
            // `ack` ran first and re-marked pending under this run's id; `take` did not
            // clear it, so a hand-off is still waiting.
            let after = pending_of(&run2, CHAT).await.unwrap();
            assert_ne!(before, after);
            let mut conn = outputs(&run2).await;
            assert!(
                crate::persistence::handoff_draft_store::list_draft_ids(&mut conn, "f")
                    .await
                    .unwrap()
                    .is_empty()
            );
        })
        .await;
    }

    // -- the render row never reaches a model --------------------------------------------

    /// THE PINS of items.id=387 S3: the render dispatch comes before the tier
    /// computation in execute_step, the render function's body names no executor,
    /// provider, gate or spend path, and no file but executor.rs calls
    /// hosted_step_call or execute_once.
    #[test]
    fn the_render_row_never_calls_hosted_step_call_or_execute_once() {
        let src = include_str!("lifecycle.rs");
        let production = src.split("#[cfg(test)]\nmod ").next().unwrap();

        // 1. Dispatch order inside execute_step.
        let step_fn = production
            .find("async fn execute_step(")
            .expect("execute_step");
        let body = &production[step_fn..];
        let render_at = body
            .find("step.is_render_block()")
            .expect("render dispatch");
        let tier_at = body.find("let execution_tier").expect("tier computation");
        let block_at = body
            .find("execute_block_step(step, block_id)")
            .expect("block dispatch");
        assert!(render_at < tier_at && render_at < block_at);

        // 2. The render function's own body.
        let start = production
            .find("async fn execute_handoff_render(")
            .expect("execute_handoff_render");
        let rest = &production[start..];
        let end = rest.find("\n    }\n").expect("end of fn");
        let fn_body: String = rest[..end]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for banned in [
            "execute_once",
            "hosted_step_call",
            "StepExecutor",
            "self.execute_step",
            "execute_full",
            "OllamaClient",
            "HostedRequest",
            "gate3",
            "spend",
            "privacy_gateway",
            "Gate1",
            "step_review",
            "render_prompt",
        ] {
            assert!(
                !fn_body.contains(banned),
                "execute_handoff_render names {banned}"
            );
        }

        // 3. Only executor.rs (production code) calls the two send paths.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        walk(&root, &mut files);
        for path in files {
            let rel = crate::test_support::slashed(path.strip_prefix(&root).unwrap());
            if rel == "conductor/executor.rs" {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let prod = text.split("#[cfg(test)]\nmod ").next().unwrap();
            for line in prod.lines().filter(|l| !l.trim_start().starts_with("//")) {
                if line.contains("hosted_step_call(") {
                    panic!("{rel} calls hosted_step_call: {line}");
                }
                if line.contains("execute_once(") && (rel.contains("handoff")) {
                    panic!("{rel} calls execute_once: {line}");
                }
            }
        }
    }

    /// The path-sensitive half of "a write row cannot sit before the data it
    /// needs": the row that produces the argument is guarded away on some path
    /// that still runs the writer.
    #[tokio::test]
    async fn store_load_a_producer_that_does_not_run_before_the_writer_on_a_path_fails() {
        with_temp_data_root(async {
            let m = store_load(
                "sw-path",
                vec![
                    smodel("route", "r"),
                    smodel("produce", "v").guarded("r", "eq", Some("x")),
                    swriter(
                        "w",
                        "session_put",
                        Some("locked_intent"),
                        Some(r#"{"value":"v"}"#),
                    )
                    .guarded("r", "present", None),
                ],
            )
            .await
            .unwrap_err();
            assert!(
                m.contains("'w'")
                    && m.contains("reads 'v'")
                    && m.contains("does not run before it"),
                "{m}"
            );

            // Guarding the writer the same way as its producer loads.
            let ok = store_load(
                "sw-path-ok",
                vec![
                    smodel("route", "r"),
                    smodel("produce", "v").guarded("r", "eq", Some("x")),
                    swriter(
                        "w",
                        "session_put",
                        Some("locked_intent"),
                        Some(r#"{"value":"v"}"#),
                    )
                    .guarded("r", "eq", Some("x")),
                    smodel("fallback", "fb").guarded("r", "ne", Some("x")),
                ],
            )
            .await;
            assert!(ok.is_ok(), "{ok:?}");
        })
        .await;
    }

    /// A writer between a block and the next ordinary step is transparent to the
    /// block-placement rule: the block still needs an ordinary local step after.
    #[tokio::test]
    async fn store_load_writers_are_transparent_to_block_placement() {
        with_temp_data_root(async {
            let block = |id: &'static str| SRow {
                id,
                op: None,
                target: None,
                args: None,
                guard: None,
                block: Some("cb-06"),
                custom: serde_json::json!({
                    "input_var": "draft_output",
                    "output_var": "verdict",
                    "criteria": [{"name": "has_content", "kind": "non_empty"}],
                    "on_fail": "advisory"
                })
                .to_string(),
                trigger: false,
                clauses: None,
            };
            // block, writer, END: the block's verdict would become the output.
            let m = store_load(
                "sw-blk-last",
                vec![
                    smodel("draft_writing", "draft_output"),
                    block("check"),
                    swriter("w", "latch", None, None),
                ],
            )
            .await
            .unwrap_err();
            assert!(m.contains("cannot be the final step"), "{m}");
            // block, writer, ordinary step: fine.
            assert!(store_load(
                "sw-blk-ok",
                vec![
                    smodel("draft_writing", "draft_output"),
                    block("check"),
                    swriter("w", "latch", None, None),
                    smodel("tail", "tail_out"),
                ],
            )
            .await
            .is_ok());
        })
        .await;
    }

    /// Store writers are database-only (decisions.id=938): a .focus file cannot
    /// express one, and a store_op key in a YAML step has no effect.
    #[test]
    fn a_yaml_step_cannot_be_a_store_writer() {
        let def = parse_focus_text(
            "id: yaml-focus\nsteps:\n  a:\n    store_op: latch\n    store_target: locked_intent\n    prompt_template: hi\n",
        )
        .unwrap();
        assert_eq!(def.steps.len(), 1);
        assert!(def.steps[0].store_op.is_none());
        assert_eq!(def.steps[0].prompt_template, "hi");
    }

    /// items.id=901: with the approval a run acts under, a following model-block step that has
    /// no PAID pin counts as tier 1 (the executor stops a hosted pick on it), one with a paid pin
    /// keeps its real tier, and every other step is unchanged. With no approval it is the
    /// look-ahead of every earlier build.
    #[test]
    fn gate3_look_ahead_under_a_plan_counts_only_a_step_the_executor_keeps_local() {
        use crate::conductor::plan_approval::Approval;
        use crate::conductor::run_plan::tests::{hosted_req, planned, step as plain_step};
        use crate::conductor::run_plan::{OfferStrategy, Pin};

        let approval = |pins: Vec<Pin>| Approval {
            digest: "d".repeat(64),
            ceiling_micros: 1_000,
            pins,
        };
        let pin = |action: &str, strategy: OfferStrategy| Pin {
            action_id: action.to_owned(),
            strategy,
            provider_id: if strategy == OfferStrategy::PaidApi {
                "host-a".to_owned()
            } else {
                String::new()
            },
            model_id: "m".to_owned(),
        };
        let ceiling = ExternalAccess::AnonymousPreferred;
        let hosted_tier = execution_tier_ordinal(ExternalAccess::AnonymousPreferred);
        let steps = vec![
            plain_step("now"),
            planned("a", hosted_req()),
            planned("b", hosted_req()),
        ];

        // No plan: the real tier of the model step, as before.
        assert_eq!(
            next_execution_tier_under(&steps, 0, ceiling, None),
            Some(hosted_tier)
        );
        assert_eq!(
            next_execution_tier_under(&steps, 0, ceiling, None),
            next_execution_tier(&steps, 0, ceiling)
        );
        // A zero-pin approval, or a pin of an unmeasured LOCAL model: it stays on the device.
        for pins in [vec![], vec![pin("a", OfferStrategy::LocalUnmeasured)]] {
            let a = approval(pins);
            assert_eq!(
                next_execution_tier_under(&steps, 0, ceiling, Some(&a)),
                Some(1)
            );
        }
        // A PAID pin for that step keeps its real tier; a paid pin for another step does not.
        let paid_a = approval(vec![pin("a", OfferStrategy::PaidApi)]);
        assert_eq!(
            next_execution_tier_under(&steps, 0, ceiling, Some(&paid_a)),
            Some(hosted_tier)
        );
        assert_eq!(
            next_execution_tier_under(&steps, 1, ceiling, Some(&paid_a)),
            Some(1),
            "step b has no paid pin"
        );

        // Steps that are not model-block steps are untouched by the plan.
        let mut external = plain_step("ext");
        external.routing_tier = ExternalAccess::AnonymousPreferred;
        let mixed = vec![plain_step("now"), external];
        assert_eq!(
            next_execution_tier_under(&mixed, 0, ceiling, Some(&approval(vec![]))),
            Some(hosted_tier)
        );
        // A guarded unpinned model step followed by an unguarded external one: either may run
        // next, so the external one's tier still governs.
        let mut guarded_model = planned("g", hosted_req());
        guarded_model.guard = guard::Guard::from_columns(Some("v"), Some("present"), None).unwrap();
        let mut ext = plain_step("ext");
        ext.routing_tier = ExternalAccess::AnonymousPreferred;
        let both = vec![plain_step("now"), guarded_model, ext];
        assert_eq!(
            next_execution_tier_under(&both, 0, ceiling, Some(&approval(vec![]))),
            Some(hosted_tier)
        );
    }

    /// Anything that is not a run started through the plan gate falls back to today's
    /// look-ahead: no approval, a rehydrated run and a bound API Chat run all give None.
    #[test]
    fn the_look_ahead_uses_no_plan_for_a_bound_run_and_a_verified_one_when_rehydrated() {
        use crate::conductor::plan_approval::Approval;
        let mut run: FocusRun = FocusRun::new(
            "u".to_owned(),
            "p".to_owned(),
            "f".to_owned(),
            dummy_pool(),
            Arc::new(ConductorScheduler::new()),
            String::new(),
            false,
            None,
            None,
            std::collections::HashSet::new(),
            None,
        );
        assert!(run.look_ahead_plan().is_none(), "no approval");
        run.plan = Some(Arc::new(Approval {
            digest: "d".repeat(64),
            ceiling_micros: 0,
            pins: vec![],
        }));
        assert!(run.look_ahead_plan().is_some(), "started through the gate");
        // items.id=888 stage 4: a rehydrated run of a chat now gets its approval from its own
        // plan_gate (rehydrate_focus_run), verified exactly as at a run start, so the
        // look-ahead uses it as it does for a fresh run. (Before, a rehydrated run never held
        // one and this was None.) A rehydrated run with no verified approval holds none.
        run.rehydrated = true;
        assert!(
            run.look_ahead_plan().is_some(),
            "a rehydrated run with a verified approval"
        );
        run.plan = None;
        assert!(
            run.look_ahead_plan().is_none(),
            "a rehydrated run without one"
        );
        run.plan = Some(Arc::new(Approval {
            digest: "d".repeat(64),
            ceiling_micros: 0,
            pins: vec![],
        }));
        run.rehydrated = false;
        run.chat_binding = Some(crate::api_chat::BoundDestination {
            provider_id: "host".to_owned(),
            model_id: "m".to_owned(),
        });
        assert!(run.look_ahead_plan().is_none(), "a bound API Chat run");
        // The look-ahead's call site reads it and nothing else of the plan.
        let src = include_str!("lifecycle.rs");
        let code = src.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
        assert_eq!(code.matches("self.look_ahead_plan()").count(), 1);
    }

    /// Gate3's look-ahead sees through a writer: it makes no call and ends no scan.
    #[test]
    fn the_look_ahead_skips_store_writers() {
        let model = |tier: ExternalAccess| {
            let mut s = hand_built_cb06_step();
            s.block_stable_id = None;
            s.block_customization = None;
            s.routing_tier = tier;
            s
        };
        let writer = || {
            store_writer_step(
                "f",
                "w",
                false,
                false,
                "{}",
                "g",
                store_op::StoreOp::from_columns(Some("latch"), None, None)
                    .unwrap()
                    .unwrap(),
            )
            .unwrap()
        };
        let steps = [
            model(ExternalAccess::LocalOnly),
            writer(),
            model(ExternalAccess::AnonymousRequired),
        ];
        let ceiling = ExternalAccess::AnonymousRequired;
        // Without the skip the unguarded writer (LocalOnly) would end the scan
        // and hide the external step behind it.
        assert_eq!(
            next_execution_tier(&steps, 0, ceiling),
            Some(execution_tier_ordinal(ExternalAccess::AnonymousRequired))
        );
    }

    // -- items.id=889: AND-guards, handles, the new operations, the lint ------

    fn clause_json(var: &str, op: &str, value: Option<serde_json::Value>) -> serde_json::Value {
        let mut o = serde_json::Map::new();
        o.insert("var".into(), var.into());
        o.insert("op".into(), op.into());
        if let Some(v) = value {
            o.insert("value".into(), v);
        }
        serde_json::Value::Object(o)
    }

    /// Two model rows then a row with a single guard AND a clause list.
    fn and_rows(extra: Vec<SRow>) -> Vec<SRow> {
        let mut rows = vec![smodel("route", "intent"), smodel("step", "stage")];
        rows.extend(extra);
        rows
    }

    #[tokio::test]
    async fn and_guard_load_accepts_a_single_guard_plus_a_clause_list_and_keeps_both() {
        with_temp_data_root(async {
            let clauses = serde_json::json!([
                clause_json("stage", "in", Some(serde_json::json!(["one", "two"]))),
                clause_json("write_mode", "eq", Some("open".into())),
            ])
            .to_string();
            let def = store_load(
                "and-ok",
                and_rows(vec![
                    smodel("both", "out")
                        .guarded("intent", "eq", Some("a"))
                        .with_clauses(&clauses),
                    // The legacy single guard alone is unchanged.
                    smodel("legacy", "out2").guarded("intent", "ne", Some("a")),
                    // A clause list alone, no single guard.
                    smodel("list_only", "out3").with_clauses(
                        &serde_json::json!([clause_json("intent", "present", None)]).to_string(),
                    ),
                    // `stage` is a router (the in clause), so it needs a row
                    // that still runs when it matches none of its literals.
                    smodel("stage_fb", "out4").guarded("stage", "ne", Some("one")),
                ]),
            )
            .await;
            let def = def.unwrap_or_else(|m| panic!("AND-guards must load: {m}"));
            let both = &def.steps[2];
            assert!(both.guard.is_some());
            assert_eq!(both.and_guards.len(), 2);
            assert_eq!(both.guards().len(), 3);
            assert!(def.steps[3].and_guards.is_empty() && def.steps[3].guard.is_some());
            assert!(def.steps[4].guard.is_none() && def.steps[4].and_guards.len() == 1);
            // Every other row has no clause list.
            assert!(def.steps[..2].iter().all(|s| !s.is_guarded()));
        })
        .await;
    }

    #[tokio::test]
    async fn and_guard_load_rejections_each_have_their_own_message() {
        with_temp_data_root(async {
            let cases: Vec<(&str, String, &str)> = vec![
                (
                    "not-json",
                    "not json".to_owned(),
                    "not a JSON array of clause objects",
                ),
                (
                    "not-array",
                    r#"{"var":"intent"}"#.to_owned(),
                    "not a JSON array of clause objects",
                ),
                ("empty", "[]".to_owned(), "empty array"),
                (
                    "unknown-key",
                    r#"[{"var":"intent","op":"present","extra":1}]"#.to_owned(),
                    "unknown field",
                ),
                ("no-op", r#"[{"var":"intent"}]"#.to_owned(), "missing field"),
                (
                    "not-object",
                    r#"["intent"]"#.to_owned(),
                    "not a JSON array of clause objects",
                ),
                (
                    "bad-operator",
                    r#"[{"var":"intent","op":"matches","value":"x"}]"#.to_owned(),
                    "unknown guard operator 'matches'",
                ),
                (
                    "eq-array",
                    r#"[{"var":"intent","op":"eq","value":["a"]}]"#.to_owned(),
                    "one JSON string",
                ),
                (
                    "in-string",
                    r#"[{"var":"intent","op":"in","value":"a"}]"#.to_owned(),
                    "JSON array of strings",
                ),
                (
                    "eq-no-value",
                    r#"[{"var":"intent","op":"eq"}]"#.to_owned(),
                    "needs a guard_value",
                ),
                (
                    "present-with-value",
                    r#"[{"var":"intent","op":"present","value":"x"}]"#.to_owned(),
                    "takes no guard_value",
                ),
                (
                    "in-empty",
                    r#"[{"var":"intent","op":"in","value":[]}]"#.to_owned(),
                    "the array is empty",
                ),
                (
                    "duplicate",
                    r#"[{"var":"intent","op":"present"},{"var":"intent","op":"present"}]"#
                        .to_owned(),
                    "duplicates an earlier clause",
                ),
                (
                    "empty-var",
                    r#"[{"var":" ","op":"present"}]"#.to_owned(),
                    "variable name is empty",
                ),
            ];
            for (label, raw, expect) in cases {
                let m = store_load(
                    &format!("and-bad-{label}"),
                    and_rows(vec![smodel("bad", "out").with_clauses(&raw)]),
                )
                .await
                .unwrap_err();
                assert!(m.contains("step 'bad'"), "{label}: {m}");
                assert!(
                    m.contains("guard_clauses[") || m.contains("guard_clauses"),
                    "{label}: {m}"
                );
                assert!(m.contains(expect), "{label}: expected '{expect}' in: {m}");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn and_guard_load_caps_the_whole_clause_set_single_guard_included() {
        with_temp_data_root(async {
            let four = serde_json::json!([
                clause_json("intent", "present", None),
                clause_json("stage", "present", None),
                clause_json("third", "present", None),
                clause_json("stage", "ne", Some("y".into())),
                clause_json("stage", "ne", Some("z".into())),
            ])
            .to_string();
            // Five clauses in the list alone is exactly the cap.
            let def = store_load(
                "and-cap-ok",
                and_rows(vec![
                    smodel("third_step", "third"),
                    smodel("five_list", "out").with_clauses(&four),
                ]),
            )
            .await;
            assert!(def.is_ok(), "{:?}", def.err());
            // One single guard plus five in the list is six.
            let m = store_load(
                "and-cap-over",
                and_rows(vec![
                    smodel("third_step", "third"),
                    smodel("five", "out")
                        .guarded("intent", "eq", Some("a"))
                        .with_clauses(&four),
                ]),
            )
            .await
            .unwrap_err();
            assert!(m.contains("at most 5 guard clauses in total"), "{m}");
            assert!(m.contains("this one has 6"), "{m}");
            // The single guard repeated in the list is a duplicate.
            let dup =
                serde_json::json!([clause_json("intent", "eq", Some("a".into()))]).to_string();
            let m = store_load(
                "and-cap-dup",
                and_rows(vec![smodel("dup", "out")
                    .guarded("intent", "eq", Some("a"))
                    .with_clauses(&dup)]),
            )
            .await
            .unwrap_err();
            assert!(m.contains("duplicates an earlier clause"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn and_guard_load_checks_every_clause_variable_and_the_clause_sets_paths() {
        with_temp_data_root(async {
            // An unknown variable in the SECOND clause.
            let unk = serde_json::json!([
                clause_json("intent", "present", None),
                clause_json("nope", "present", None),
            ])
            .to_string();
            let m = store_load(
                "and-unk",
                and_rows(vec![smodel("u", "o").with_clauses(&unk)]),
            )
            .await
            .unwrap_err();
            assert!(
                m.contains("step 'u'") && m.contains("'nope'") && m.contains("unknown variable"),
                "{m}"
            );

            // Two different eq literals on one variable never hold together.
            let contra =
                serde_json::json!([clause_json("intent", "eq", Some("b".into()))]).to_string();
            let m = store_load(
                "and-contra",
                and_rows(vec![
                    smodel("a", "o").guarded("intent", "eq", Some("a")),
                    smodel("never", "o2")
                        .guarded("intent", "eq", Some("a"))
                        .with_clauses(&contra),
                    smodel("fb", "o3").guarded("intent", "ne", Some("a")),
                    smodel("fb2", "o4").guarded("intent", "present", None),
                ]),
            )
            .await
            .unwrap_err();
            assert!(m.contains("step 'never' is unreachable"), "{m}");

            // The router fallback rule over clause sets: a row with an ne clause
            // AND another clause still counts, because on OTHER it runs only when
            // both hold. Here the second clause never blocks it.
            let ne_and = serde_json::json!([clause_json("stage", "present", None)]).to_string();
            let def = store_load(
                "and-fallback",
                and_rows(vec![
                    smodel("a", "o").guarded("intent", "eq", Some("a")),
                    smodel("fb", "o2")
                        .guarded("intent", "ne", Some("a"))
                        .with_clauses(&ne_and),
                ]),
            )
            .await;
            assert!(def.is_ok(), "{:?}", def.err());
            // Without any row that can run on OTHER the router has no fallback.
            let m = store_load(
                "and-nofallback",
                and_rows(vec![
                    smodel("a", "o").guarded("intent", "eq", Some("a")),
                    smodel("b", "o2")
                        .guarded("intent", "eq", Some("b"))
                        .with_clauses(&ne_and),
                    smodel("end", "o3"),
                ]),
            )
            .await
            .unwrap_err();
            assert!(
                m.contains("router variable 'intent' has no fallback row"),
                "{m}"
            );
        })
        .await;
    }

    /// The optional session-bound argument rule (items.id=887) no longer needs
    /// the argument to be the row's ONLY guard.
    #[tokio::test]
    async fn an_optional_session_argument_may_be_covered_by_any_clause_of_the_row() {
        with_temp_data_root(async {
            let args = Some(r#"{"case":"active_case_id","outcome":"intent"}"#);
            let covered =
                serde_json::json!([clause_json("active_case_id", "present", None)]).to_string();
            // The single guard is another variable, the clause list covers it.
            let def = store_load(
                "and-opt-ok",
                vec![
                    smodel("route", "intent"),
                    swriter("up", "case_update", None, args)
                        .guarded("intent", "eq", Some("close"))
                        .with_clauses(&covered),
                    smodel("fb", "o").guarded("intent", "ne", Some("close")),
                ],
            )
            .await;
            assert!(def.is_ok(), "{:?}", def.err());
            // Not covered by any clause: refused, as before.
            let other = serde_json::json!([clause_json("intent", "present", None)]).to_string();
            let m = store_load(
                "and-opt-bad",
                vec![
                    smodel("route", "intent"),
                    swriter("up", "case_update", None, args)
                        .guarded("intent", "eq", Some("close"))
                        .with_clauses(&other),
                    smodel("fb", "o").guarded("intent", "ne", Some("close")),
                ],
            )
            .await
            .unwrap_err();
            assert!(
                m.contains("can be absent") && m.contains("active_case_id"),
                "{m}"
            );
            // An `absent` clause on the argument does not cover it.
            let absent =
                serde_json::json!([clause_json("active_case_id", "absent", None)]).to_string();
            let m = store_load(
                "and-opt-absent",
                vec![
                    smodel("route", "intent"),
                    swriter("up", "case_update", None, args)
                        .guarded("intent", "eq", Some("close"))
                        .with_clauses(&absent),
                    smodel("fb", "o").guarded("intent", "ne", Some("close")),
                ],
            )
            .await
            .unwrap_err();
            assert!(m.contains("can be absent"), "{m}");
            // The legacy shape, the argument as the single guard, still loads.
            let def = store_load(
                "and-opt-legacy",
                vec![
                    smodel("route", "intent"),
                    swriter("up", "case_update", None, args).guarded(
                        "active_case_id",
                        "present",
                        None,
                    ),
                ],
            )
            .await;
            assert!(def.is_ok(), "{:?}", def.err());
        })
        .await;
    }

    #[tokio::test]
    async fn a_handle_slot_takes_model_output_never_a_bound_name_or_a_published_id() {
        with_temp_data_root(async {
            // Model output: fine, for both handle operations.
            let def = store_load(
                "hnd-ok",
                vec![
                    smodel("pick", "ticket_handle"),
                    swriter(
                        "sel",
                        "case_select",
                        None,
                        Some(r#"{"handle":"ticket_handle"}"#),
                    ),
                    smodel("pick2", "delta_handle"),
                    swriter(
                        "conf",
                        "delta_confirm",
                        None,
                        Some(r#"{"handle":"delta_handle"}"#),
                    ),
                ],
            )
            .await;
            assert!(def.is_ok(), "{:?}", def.err());
            // A seeded name is an internal id or an intent, not a handle.
            for name in ["active_case_id", "locked_intent"] {
                let args = format!(r#"{{"handle":"{name}"}}"#);
                let args: &'static str = Box::leak(args.into_boxed_str());
                let m = store_load(
                    &format!("hnd-bound-{name}"),
                    vec![
                        smodel("route", "intent"),
                        swriter("sel", "case_select", None, Some(args))
                            .guarded(name, "present", None),
                        smodel("fb", "o").guarded("intent", "present", None),
                    ],
                )
                .await
                .unwrap_err();
                assert!(m.contains("a bound name") && m.contains("handle"), "{m}");
            }
            // The id a case_open published is an internal id.
            let m = store_load(
                "hnd-published",
                vec![
                    smodel("lab", "label_out"),
                    swriter(
                        "ent",
                        "entity_find_or_create",
                        Some("ent_out"),
                        Some(r#"{"label":"label_out"}"#),
                    ),
                    swriter(
                        "open",
                        "case_open",
                        Some("new_case"),
                        Some(r#"{"entity":"ent_out","label":"label_out"}"#),
                    ),
                    swriter("sel", "case_select", None, Some(r#"{"handle":"new_case"}"#)),
                    smodel("tail", "t"),
                ],
            )
            .await
            .unwrap_err();
            assert!(m.contains("an id published by a store writer"), "{m}");
        })
        .await;
    }

    // -- the close-ticket lint ----------------------------------------------

    /// Rows for the lint tests: a closure router, a strategy log and a closing
    /// update, in the order given.
    fn close_rows(order: &[&'static str], pin: Option<&'static str>) -> Vec<SRow> {
        let ac = |r: SRow| r.guarded("active_case_id", "present", None);
        let mut rows = vec![smodel("route", "closure"), smodel("note", "note")];
        if order.contains(&"link") {
            // items.id=891: the affected device is an owned entity, published by
            // an entity_find_or_create row.
            rows.push(swriter(
                "aff",
                "entity_find_or_create",
                Some("aff_ent"),
                Some(r#"{"label":"note"}"#),
            ));
        }
        for id in order {
            let row = match *id {
                "log" => ac(swriter(
                    "log",
                    "strategy_append",
                    None,
                    Some(r#"{"case":"active_case_id","strategy":"note","outcome":"note"}"#),
                )),
                "close" => ac(swriter(
                    "close",
                    "case_update",
                    None,
                    Some(r#"{"case":"active_case_id","state":"closure"}"#),
                )),
                "link" => ac(swriter(
                    "link",
                    "case_link",
                    None,
                    Some(r#"{"case":"active_case_id","entity":"aff_ent"}"#),
                )),
                other => panic!("{other}"),
            };
            let row = match (*id, pin) {
                ("close", Some(literals)) => row.with_clauses(
                    &serde_json::json!([clause_json(
                        "closure",
                        "in",
                        Some(serde_json::from_str(literals).unwrap())
                    )])
                    .to_string(),
                ),
                _ => row,
            };
            rows.push(row);
        }
        // A reply and an ne fallback for the router (closure is a step output, so present would not count).
        rows.push(smodel("reply", "reply").guarded("closure", "ne", Some("open")));
        rows
    }

    #[tokio::test]
    async fn the_closing_case_update_must_be_the_last_case_write_on_its_path() {
        with_temp_data_root(async {
            let terminal = Some(r#"["resolved","replaced","closed"]"#);
            // Log first, close last: loads.
            let ok = store_load("cl-ok", close_rows(&["log", "close"], terminal)).await;
            assert!(ok.is_ok(), "{:?}", ok.err());
            // Close first, then a strategy append to the closed case: refused.
            let m = store_load("cl-bad", close_rows(&["close", "log"], terminal))
                .await
                .unwrap_err();
            assert!(
                m.contains(
                    "step 'close' may close the ticket but step 'log' writes the case after it"
                ),
                "{m}"
            );
            assert!(m.contains("closure='resolved'"), "the path is named: {m}");
            // An entity link after the close is a case write too.
            let m = store_load("cl-link", close_rows(&["close", "link"], terminal))
                .await
                .unwrap_err();
            assert!(m.contains("step 'link' writes the case after it"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_state_pinned_to_non_terminal_literals_may_be_followed_by_case_writes() {
        with_temp_data_root(async {
            let open_states = Some(r#"["open","in-progress","escalated","awaiting-external"]"#);
            let ok = store_load("cl-pin-open", close_rows(&["close", "log"], open_states)).await;
            assert!(ok.is_ok(), "{:?}", ok.err());
            // Pinned, but one literal is terminal: that path closes.
            let mixed = Some(r#"["in-progress","closed"]"#);
            let m = store_load("cl-pin-mixed", close_rows(&["close", "log"], mixed))
                .await
                .unwrap_err();
            assert!(m.contains("closure='closed'"), "{m}");
        })
        .await;
    }

    #[tokio::test]
    async fn an_unpinned_state_is_treated_as_possibly_closing() {
        with_temp_data_root(async {
            // No clause names the state: the cautious side.
            let m = store_load("cl-unpinned", close_rows(&["close", "log"], None))
                .await
                .unwrap_err();
            assert!(m.contains("may close the ticket"), "{m}");
            // The same rows in the safe order load.
            let ok = store_load("cl-unpinned-ok", close_rows(&["log", "close"], None)).await;
            assert!(ok.is_ok(), "{:?}", ok.err());
        })
        .await;
    }

    /// A case_update that sets no state cannot close, so a later write is fine.
    #[tokio::test]
    async fn a_case_update_that_sets_no_state_is_never_a_closing_write() {
        with_temp_data_root(async {
            let ok = store_load(
                "cl-nostate",
                vec![
                    smodel("route", "intent"),
                    smodel("note", "note"),
                    swriter(
                        "outcome",
                        "case_update",
                        None,
                        Some(r#"{"case":"active_case_id","outcome":"note"}"#),
                    )
                    .guarded("active_case_id", "present", None),
                    swriter(
                        "log",
                        "strategy_append",
                        None,
                        Some(r#"{"case":"active_case_id","strategy":"note","outcome":"note"}"#),
                    )
                    .guarded("active_case_id", "present", None),
                    smodel("reply", "reply"),
                ],
            )
            .await;
            assert!(ok.is_ok(), "{:?}", ok.err());
        })
        .await;
    }

    // -- ACCEPTANCE: the six-intent Tech Support draft ------------------------

    fn draft_srows(variant: crate::conductor::tech_support_draft::Variant) -> Vec<SRow> {
        use crate::conductor::tech_support_draft::{rows, Clause, Kind};
        fn json(rest: &[Clause]) -> Option<String> {
            if rest.is_empty() {
                return None;
            }
            Some(
                serde_json::Value::Array(
                    rest.iter()
                        .map(|(var, op, value)| {
                            let v = value.map(|v| {
                                if *op == "in" {
                                    serde_json::from_str(v).expect("an in list is JSON")
                                } else {
                                    serde_json::Value::String(v.to_owned())
                                }
                            });
                            clause_json(var, op, v)
                        })
                        .collect(),
                )
                .to_string(),
            )
        }
        rows(variant)
            .into_iter()
            .map(|r| {
                let mut row = match &r.kind {
                    Kind::Model { template, out } => {
                        let mut s = smodel(r.id, out);
                        s.custom = serde_json::json!({
                            "routing_tier": 1, "prompt_template": template, "output_var": out
                        })
                        .to_string();
                        s
                    }
                    Kind::Writer { op, target, args } => swriter(r.id, op, *target, *args),
                };
                if let Some((v, o, val)) = r.clauses.first().copied() {
                    row.guard = Some((v, o, val));
                }
                if r.clauses.len() > 1 {
                    row.clauses = json(&r.clauses[1..]);
                }
                row
            })
            .collect()
    }

    /// What the report says about one loaded draft.
    struct DraftReport {
        rows: usize,
        paths: usize,
        calls_min: usize,
        calls_max: usize,
        wasted_total: usize,
        wasted_max: usize,
        wasted_paths: usize,
        by_intent: Vec<(String, usize, usize, usize)>,
    }

    fn report_draft(def: &FocusDefinition) -> (DraftReport, Vec<guard::Path>) {
        let paths = guarded_composition_paths("draft", &def.steps).expect("the draft analyses");
        let is_model = |i: usize| def.steps[i].store_op.is_none();
        let mut calls_min = usize::MAX;
        let mut calls_max = 0;
        let (mut wasted_total, mut wasted_max, mut wasted_paths) = (0, 0, 0);
        let mut by_intent: std::collections::BTreeMap<String, (usize, usize, usize)> =
            Default::default();
        for p in &paths {
            let models: Vec<usize> = p.rows.iter().copied().filter(|&i| is_model(i)).collect();
            calls_min = calls_min.min(models.len());
            calls_max = calls_max.max(models.len());
            // A call is WASTED when it is not the reply (the last model row) and
            // nothing that runs after it on the path reads its variable: not a
            // clause, not a writer argument, not a template token.
            let last = models.last().copied();
            let mut wasted = 0;
            for (pos, &i) in p.rows.iter().enumerate() {
                if !is_model(i) || Some(i) == last {
                    continue;
                }
                let Some(var) = def.steps[i].output_var.as_deref() else {
                    continue;
                };
                let read = p.rows[pos + 1..].iter().any(|&j| {
                    let t = &def.steps[j];
                    t.guards().iter().any(|g| g.var == var)
                        || t.store_op
                            .as_ref()
                            .is_some_and(|o| o.arg_vars().any(|a| a == var))
                        || crate::conductor::executor::find_tokens(&t.prompt_template)
                            .iter()
                            .any(|tok| tok == var)
                });
                if !read {
                    wasted += 1;
                }
            }
            wasted_total += wasted;
            wasted_max = wasted_max.max(wasted);
            wasted_paths += usize::from(wasted > 0);
            let intent = p
                .values
                .iter()
                .find(|(v, _)| v == "intent")
                .and_then(|(_, v)| v.clone())
                .unwrap_or_else(|| "(unset)".to_owned());
            let e = by_intent
                .entry(intent.replace('\u{0}', "OTHER"))
                .or_insert((0, usize::MAX, 0));
            e.0 += 1;
            e.1 = e.1.min(models.len());
            e.2 = e.2.max(models.len());
        }
        (
            DraftReport {
                rows: def.steps.len(),
                paths: paths.len(),
                calls_min,
                calls_max,
                wasted_total,
                wasted_max,
                wasted_paths,
                by_intent: by_intent
                    .into_iter()
                    .map(|(k, (n, lo, hi))| (k, n, lo, hi))
                    .collect(),
            },
            paths,
        )
    }

    fn ran(def: &FocusDefinition, p: &guard::Path) -> Vec<String> {
        p.rows
            .iter()
            .map(|&i| def.steps[i].action_id.clone())
            .collect()
    }

    fn value<'a>(p: &'a guard::Path, var: &str) -> Option<&'a str> {
        p.values
            .iter()
            .find(|(v, _)| v == var)
            .and_then(|(_, v)| v.as_deref())
    }

    #[tokio::test]
    async fn the_six_intent_tech_support_draft_loads_and_enumerates_under_the_cap() {
        use crate::conductor::tech_support_draft::Variant;
        with_temp_data_root(async {
            let lean = store_load("draft-lean", draft_srows(Variant::Lean))
                .await
                .unwrap_or_else(|m| panic!("the six-intent draft must load: {m}"));
            let (r, paths) = report_draft(&lean);
            let naive = store_load("draft-naive", draft_srows(Variant::Naive))
                .await
                .unwrap_or_else(|m| panic!("the naive variant must load: {m}"));
            let (n, _) = report_draft(&naive);

            println!("== items.id=889 acceptance: six-intent Tech Support draft (test fixture) ==");
            for (label, rep) in [("lean", &r), ("naive", &n)] {
                println!(
                    "{label}: rows={} paths={} (cap {}) local calls per path {}..{} \
                     wasted local calls: total={} max/path={} paths-with-waste={}",
                    rep.rows,
                    rep.paths,
                    guard::MAX_PATHS,
                    rep.calls_min,
                    rep.calls_max,
                    rep.wasted_total,
                    rep.wasted_max,
                    rep.wasted_paths
                );
            }
            println!("lean, by classified intent: (intent, paths, min calls, max calls)");
            for (intent, count, lo, hi) in &r.by_intent {
                println!("  {intent:<18} paths={count:<3} calls={lo}..{hi}");
            }

            // Under the cap, with room.
            assert!(r.paths <= guard::MAX_PATHS, "paths {}", r.paths);
            assert!(r.rows >= 30, "a real six-intent shape: {} rows", r.rows);
            // The disambiguation pass is cheap and the new-issue pass is the
            // costly one, about six calls (decisions.id=940 ruling 7).
            assert_eq!(r.calls_min, 2);
            assert_eq!(r.calls_max, 6);
            // Lean wastes no local call anywhere, Naive does: the metric bites.
            assert_eq!(r.wasted_total, 0, "lean wastes nothing");
            assert!(n.wasted_total > 0, "naive: {}", n.wasted_total);
            assert!(n.wasted_paths > 0);

            // -- every intent is a path of its own, with its own reply --------
            let reply_for = [
                ("new_issue", "nc_reply"),
                ("continue_ticket", "resume_reply"),
                ("check_in_update", "ci_reply"),
                ("close_ticket", "close_reply"),
                ("device_library", "dl_reply"),
                ("one_time_session", "ot_reply"),
            ];
            for (intent, reply) in reply_for {
                assert!(
                    paths.iter().any(|p| value(p, "intent") == Some(intent)
                        && ran(&lean, p).contains(&reply.to_owned())),
                    "{intent} reaches {reply}"
                );
            }

            // -- decisions.id=515: Cases A, B and C ----------------------------
            let unsure = |state: &str| -> Vec<&guard::Path> {
                paths
                    .iter()
                    .filter(|p| {
                        value(p, "intent") == Some("unsure")
                            && value(p, "open_ticket_state") == Some(state)
                    })
                    .collect()
            };
            // Case A: ONE open ticket, intent unclear: surface it before anything
            // else. One extra local call, no case work, no new-issue extraction.
            let a = unsure("one");
            assert!(!a.is_empty());
            for p in &a {
                let ids = ran(&lean, p);
                assert!(ids.contains(&"ask_one_ticket".to_owned()), "{ids:?}");
                assert!(!ids.contains(&"ask_which_ticket".to_owned()));
                assert!(
                    !ids.iter().any(|i| i.starts_with("nc_") || i == "open_case"),
                    "{ids:?}"
                );
            }
            // Case B: MANY open tickets: the capped list.
            let b = unsure("many");
            assert!(!b.is_empty());
            for p in &b {
                let ids = ran(&lean, p);
                assert!(ids.contains(&"ask_which_ticket".to_owned()), "{ids:?}");
                assert!(!ids.contains(&"ask_one_ticket".to_owned()));
                assert!(
                    !ids.iter().any(|i| i.starts_with("nc_") || i == "open_case"),
                    "{ids:?}"
                );
            }
            // Case C: NO open ticket, intent unclear: straight into the new-issue
            // flow, no question. A saving chat opens the case.
            let c = unsure("none");
            assert!(!c.is_empty());
            for p in &c {
                let ids = ran(&lean, p);
                assert!(ids.contains(&"nc_reply".to_owned()), "{ids:?}");
                assert!(!ids.contains(&"ask_one_ticket".to_owned()));
                assert!(!ids.contains(&"ask_which_ticket".to_owned()));
                assert_eq!(
                    ids.contains(&"open_case".to_owned()),
                    value(p, "write_mode") == Some("open"),
                    "{ids:?}"
                );
            }
            // A new issue while tickets are open surfaces them first.
            assert!(paths.iter().any(|p| {
                value(p, "intent") == Some("new_issue")
                    && value(p, "open_ticket_state") == Some("one")
                    && ran(&lean, p).contains(&"confirm_new".to_owned())
            }));

            // -- the one-time session never saves ------------------------------
            for p in paths
                .iter()
                .filter(|p| value(p, "intent") == Some("one_time_session"))
            {
                let ids = ran(&lean, p);
                assert!(
                    ids.contains(&"one_time".to_owned()) && ids.contains(&"ot_reply".to_owned())
                );
                assert!(!ids.contains(&"lock_intent".to_owned()));
            }
            // A latched or saving chat decides every other writer: no path with
            // write_mode suppressed runs a case or delta writer except the latch.
            let non_latch_writers = |ids: &[String]| {
                ids.iter().any(|i| {
                    [
                        "open_case",
                        "select_new",
                        "link_affected",
                        "select_ticket",
                        "ci_changed",
                        "ci_confirm",
                        "close_log",
                        "close_write",
                        "close_clear",
                        "lock_intent",
                    ]
                    .contains(&i.as_str())
                })
            };
            for p in paths
                .iter()
                .filter(|p| value(p, "write_mode") == Some("suppressed"))
            {
                let ids = ran(&lean, p);
                assert!(!non_latch_writers(&ids), "{ids:?}");
            }
            // The close path ends its case writes with the closing update.
            for p in paths
                .iter()
                .filter(|p| ran(&lean, p).contains(&"close_write".to_owned()))
            {
                let ids = ran(&lean, p);
                let pos = |n: &str| ids.iter().position(|i| i == n).unwrap();
                assert!(pos("close_log") < pos("close_write"), "{ids:?}");
            }
            // The reply is the last model row on every path.
            for p in &paths {
                let last_model = p
                    .rows
                    .iter()
                    .rev()
                    .copied()
                    .find(|&i| lean.steps[i].store_op.is_none())
                    .unwrap();
                assert_eq!(
                    lean.steps[last_model].output_var.as_deref(),
                    Some("reply"),
                    "{:?}",
                    ran(&lean, p)
                );
            }
        })
        .await;
    }

    /// The draft is a fixture: nothing seeds it and no shipped Focus is wired to
    /// it. The shipped database carries no Tech Support composition.
    #[tokio::test]
    async fn no_tech_support_focus_is_seeded_by_the_draft() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM focus_block_compositions WHERE focus_id LIKE 'tech%'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(n, 0);
            // items.id=903: the Writing Assistant is the only shipped Focus whose rows
            // carry a clause list.
            let rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM focus_block_compositions \
                 WHERE guard_clauses IS NOT NULL AND focus_id <> 'writing-assistant'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(rows, 0, "no other shipped row carries a clause list");
        })
        .await;
    }

    // -- execute(): store writers over real encrypted outputs.db -------------

    fn writer_step(
        id: &str,
        op: &str,
        target: Option<&str>,
        args: serde_json::Value,
        guard: Option<(&str, &str, Option<&str>)>,
    ) -> ActionDefinition {
        let args = if args.is_null() {
            None
        } else {
            Some(args.to_string())
        };
        let parsed = store_op::StoreOp::from_columns(Some(op), target, args.as_deref())
            .expect("row parses")
            .expect("a writer");
        let mut s = store_writer_step("f", id, false, false, "{}", "g", parsed).unwrap();
        s.guard = guard
            .and_then(|(v, o, val)| guard::Guard::from_columns(Some(v), Some(o), val).unwrap());
        s
    }

    fn writer_run(
        steps: Vec<ActionDefinition>,
        chat: Option<&str>,
        recorded_vars: &[(&str, &str)],
    ) -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
        let mut run = tier3_ready_run(false);
        let mut def = single_tier3_step_focus_def();
        def.steps = steps;
        run.focus_def = Some(def);
        run.context_key = chat.map(str::to_owned);
        for (i, (var, value)) in recorded_vars.iter().enumerate() {
            run.task_track.as_mut().unwrap().add_step(recorded(
                &format!("seed{i}"),
                Some(var),
                value,
            ));
        }
        run
    }

    async fn outputs(
        run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
    ) -> sqlx::SqliteConnection {
        open_outputs_db(&run.user_id, &run.persona_id, CRISIS_TEST_KEY_HEX)
            .await
            .unwrap()
    }

    /// items.id=906: the level of any source ever chosen is a floor. Medical or
    /// financial keeps the document local, only the one-document raise of this type
    /// lifts it, and every output is saved at least that high, though the sources
    /// themselves are gone.
    #[tokio::test]
    async fn the_source_level_is_a_floor_on_the_ceiling_and_on_the_saved_output() {
        with_temp_data_root(async {
            for (severity, floored, saved) in [
                (1u8, false, "general"),
                (2, false, "personal"),
                (3, true, "medical"),
                (4, true, "financial"),
            ] {
                let chat = format!("chat-floor-{severity}");
                let mut run = writer_run(Vec::new(), Some(&chat), &[]);
                run.focus_id = "f".to_owned();
                run.launch.document_type = Some("cover_letter".to_owned());
                let mut conn = outputs(&run).await;
                // "gone" names no document: a source deleted since it was chosen.
                crate::conductor::library_sources::store(
                    &mut conn,
                    &chat,
                    "f",
                    vec!["gone".to_owned()],
                    severity,
                )
                .await
                .unwrap();
                let asked = ExternalAccess::AnonymousRequired;
                let got = run.document_ceiling(asked).await.unwrap();
                let expected = if floored {
                    ExternalAccess::LocalOnly
                } else {
                    asked
                };
                assert_eq!(got, expected, "{severity}");
                assert_eq!(run.output_sensitivity(), saved, "{severity}");
                sqlx::query(
                    "INSERT INTO document_sessions
                        (context_key, focus_id, document_type, raised_ceiling,
                         consent_audit_id, version, created_at, updated_at)
                     VALUES (?, 'f', 'cover_letter', ?, 'a', 1, 't', 't')",
                )
                .bind(&chat)
                .bind(asked.as_str())
                .execute(&mut conn)
                .await
                .unwrap();
                assert_eq!(run.document_ceiling(asked).await.unwrap(), asked, "raised");
                assert_eq!(run.output_sensitivity(), saved, "a raise lowers no level");
            }
        })
        .await;
    }

    /// items.id=387: a handoff_ingest row run through execute() with the turn the
    /// sender handed the run. It stores the paste, clears handoff_pending and sets
    /// handoff_received, and the turn then appears nowhere the run persists: not in
    /// a checkpoint's task or shared-state JSON, not in the run row, not in a
    /// session variable. (The stored draft itself is the one place it lives.)
    #[tokio::test]
    async fn execute_runs_handoff_ingest_and_the_turn_reaches_no_checkpoint_or_run_row() {
        with_temp_data_root(async {
            const MARKER: &str = "ZEBRA-MARKER-7f3a pasted reply text";
            let mut run = writer_run(
                vec![writer_step(
                    "ingest",
                    "handoff_ingest",
                    Some("draft_ref"),
                    serde_json::Value::Null,
                    Some(("handoff_pending", "present", None)),
                )],
                Some("chat-ho"),
                &[],
            );
            let run_id = run.focus_run_id.clone().unwrap();
            crate::persistence::output_store::test_seed_focus_run(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                &run_id,
                "f",
            )
            .await
            .unwrap();
            let mut conn = outputs(&run).await;
            crate::persistence::session_store::put_session_variable(
                &mut conn,
                &crate::persistence::session_store::SessionWrite {
                    context_key: "chat-ho",
                    focus_id: "f",
                    name: "handoff_pending",
                    value: "h_0123456789ab",
                    written_by_run: "out-run",
                    expected_version: None,
                },
            )
            .await
            .unwrap();

            run.set_current_turn(MARKER.to_owned());
            assert!(!format!("{:?}", run.current_turn).contains(MARKER));
            assert!(run.execute().await.unwrap().is_none());

            let handle = run.store_vars.get("draft_ref").cloned().expect("published");
            let get = |name: &'static str| {
                let c = open_outputs_db(&run.user_id, &run.persona_id, CRISIS_TEST_KEY_HEX);
                async move {
                    let mut c = c.await.unwrap();
                    crate::persistence::session_store::get_session_variable(
                        &mut c, "chat-ho", "f", name,
                    )
                    .await
                    .unwrap()
                    .map(|v| v.value)
                }
            };
            assert_eq!(get("handoff_pending").await, None);
            assert_eq!(
                get("handoff_received").await.as_deref(),
                Some(handle.as_str())
            );
            let text = crate::persistence::handoff_draft_store::read_draft_by_handle(
                &mut conn, "f", &handle,
            )
            .await
            .unwrap();
            assert_eq!(text.as_str(), MARKER);
            // The writer recorded nothing on the track.
            assert!(ran_ids(&run).is_empty());

            // Everything a run persists, dumped: the marker is in none of it.
            run.write_checkpoint("ingest").await.unwrap();
            run.write_focus_run_record_logged("awaiting_user").await;
            let mut dump = String::new();
            for row in
                sqlx::query("SELECT task_track_json, shared_state_json FROM focus_run_snapshots")
                    .fetch_all(&mut conn)
                    .await
                    .unwrap()
            {
                dump.push_str(&row.try_get::<String, _>("task_track_json").unwrap());
                dump.push_str(&row.try_get::<String, _>("shared_state_json").unwrap());
            }
            assert!(!dump.is_empty(), "a checkpoint was written");
            for row in sqlx::query("SELECT user_input FROM focus_runs")
                .fetch_all(&mut conn)
                .await
                .unwrap()
            {
                dump.push_str(
                    &row.try_get::<Option<String>, _>("user_input")
                        .unwrap()
                        .unwrap_or_default(),
                );
            }
            for row in sqlx::query("SELECT value FROM session_variables")
                .fetch_all(&mut conn)
                .await
                .unwrap()
            {
                dump.push_str(&row.try_get::<String, _>("value").unwrap());
            }
            assert!(
                !dump.contains(MARKER),
                "the turn leaked into persisted state"
            );
        })
        .await;
    }

    /// items.id=387: a run that was never handed a turn (a resumed run, a swept
    /// run, API Chat) fails the pass closed and stores nothing.
    #[tokio::test]
    async fn handoff_ingest_without_a_turn_fails_the_pass_and_stores_nothing() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![writer_step(
                    "ingest",
                    "handoff_ingest",
                    Some("draft_ref"),
                    serde_json::Value::Null,
                    Some(("handoff_pending", "present", None)),
                )],
                Some("chat-ho"),
                &[],
            );
            let mut conn = outputs(&run).await;
            crate::persistence::session_store::put_session_variable(
                &mut conn,
                &crate::persistence::session_store::SessionWrite {
                    context_key: "chat-ho",
                    focus_id: "f",
                    name: "handoff_pending",
                    value: "h_0123456789ab",
                    written_by_run: "out-run",
                    expected_version: None,
                },
            )
            .await
            .unwrap();
            assert!(run.execute().await.is_err(), "the pass fails closed");
            assert!(
                crate::persistence::handoff_draft_store::list_draft_ids(&mut conn, "f")
                    .await
                    .unwrap()
                    .is_empty()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn execute_runs_a_store_writer_and_it_records_emits_and_ledgers_nothing() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![writer_step(
                    "lock",
                    "session_put",
                    Some("locked_intent"),
                    serde_json::json!({"value": "intent_out"}),
                    None,
                )],
                Some("chat-sw"),
                &[("intent_out", "billing")],
            );
            assert!(run.execute().await.unwrap().is_none());
            let mut conn = outputs(&run).await;
            let row = crate::persistence::session_store::get_session_variable(
                &mut conn,
                "chat-sw",
                "f",
                "locked_intent",
            )
            .await
            .unwrap()
            .expect("the writer wrote through the typed store");
            assert_eq!(row.value, "billing");
            assert_eq!(row.written_by_run, run.focus_run_id.clone().unwrap());
            // Only the seeded value is on the track: the writer recorded nothing.
            assert_eq!(ran_ids(&run), ["seed0"]);
            assert!(run.emitted_for_test.lock().unwrap().is_empty());
            let ledger: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM focus_run_steps")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(ledger, 0, "no ledger row for a writer");
        })
        .await;
    }

    /// Guards still apply to a writer: a row whose guard is false writes nothing.
    #[tokio::test]
    async fn a_store_writer_whose_guard_is_false_writes_nothing() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![
                    writer_step(
                        "lock",
                        "session_put",
                        Some("locked_intent"),
                        serde_json::json!({"value": "intent_out"}),
                        Some(("intent_out", "eq", Some("network"))),
                    ),
                    writer_step(
                        "open",
                        "case_open",
                        Some("nc"),
                        serde_json::json!({"entity": "intent_out", "label": "intent_out"}),
                        Some(("intent_out", "absent", None)),
                    ),
                    writer_step(
                        "hold",
                        "latch",
                        None,
                        serde_json::Value::Null,
                        Some(("never", "present", None)),
                    ),
                ],
                Some("chat-sg"),
                &[("intent_out", "billing")],
            );
            assert!(run.execute().await.unwrap().is_none());
            let mut conn = outputs(&run).await;
            for table in [
                "session_variables",
                "case_records",
                "case_entities",
                "case_strategies",
                "config_deltas",
            ] {
                let n: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(n, 0, "{table}");
            }
            assert_eq!(
                crate::persistence::session_store::write_mode(&mut conn, "chat-sg")
                    .await
                    .unwrap(),
                crate::persistence::session_store::WriteMode::Open
            );
            assert!(
                run.store_vars.is_empty(),
                "a skipped open published nothing"
            );
        })
        .await;
    }

    /// items.id=889: a row runs only when EVERY clause holds, the single guard
    /// and each one of guard_clauses, evaluated at run time over the live track.
    #[tokio::test]
    async fn an_and_guarded_row_runs_only_when_every_clause_holds() {
        with_temp_data_root(async {
            let mk = |id: &str,
                      op: &str,
                      target: Option<&str>,
                      args: serde_json::Value,
                      single: (&str, &str, Option<&str>),
                      clauses: &[(&str, &str, Option<&str>)]| {
                let mut s = writer_step(id, op, target, args, Some(single));
                s.and_guards = clauses
                    .iter()
                    .map(|(v, o, val)| {
                        guard::Guard::from_columns(Some(v), Some(o), *val)
                            .unwrap()
                            .unwrap()
                    })
                    .collect();
                s
            };
            let mut run = writer_run(
                vec![
                    // Both hold: writes.
                    mk(
                        "lock",
                        "session_put",
                        Some("locked_intent"),
                        serde_json::json!({"value": "intent_out"}),
                        ("intent_out", "eq", Some("billing")),
                        &[("stage", "eq", Some("go"))],
                    ),
                    // The single guard holds, a LIST clause does not.
                    mk(
                        "open",
                        "case_open",
                        Some("nc"),
                        serde_json::json!({"entity": "intent_out", "label": "intent_out"}),
                        ("intent_out", "eq", Some("billing")),
                        &[("stage", "eq", Some("stop"))],
                    ),
                    // The single guard does not hold, the list does.
                    mk(
                        "hold",
                        "latch",
                        None,
                        serde_json::Value::Null,
                        ("intent_out", "eq", Some("network")),
                        &[("stage", "eq", Some("go"))],
                    ),
                    // The second of three clauses does not hold.
                    mk(
                        "open2",
                        "case_open",
                        Some("nc2"),
                        serde_json::json!({"entity": "intent_out", "label": "intent_out"}),
                        ("intent_out", "present", None),
                        &[
                            ("stage", "in", Some(r#"["x","y"]"#)),
                            ("intent_out", "ne", Some("z")),
                        ],
                    ),
                ],
                Some("chat-and"),
                &[("intent_out", "billing"), ("stage", "go")],
            );
            assert!(run.execute().await.unwrap().is_none());
            let mut conn = outputs(&run).await;
            let rows = crate::persistence::session_store::list_session_variables(
                &mut conn, "chat-and", "f",
            )
            .await
            .unwrap();
            assert_eq!(
                rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
                ["locked_intent"],
                "only the row whose every clause held wrote"
            );
            let cases: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM case_records")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(cases, 0);
            assert!(
                run.store_vars.is_empty(),
                "a skipped open published nothing"
            );
            assert_eq!(
                crate::persistence::session_store::write_mode(&mut conn, "chat-and")
                    .await
                    .unwrap(),
                crate::persistence::session_store::WriteMode::Open,
                "the latch row's second clause was on a false single guard"
            );
        })
        .await;
    }

    /// A bound name used ONLY in a clause of the list is still seeded at pass
    /// start (seeding reads exactly the names the row set mentions).
    #[tokio::test]
    async fn a_bound_name_named_only_in_a_clause_list_is_seeded() {
        with_temp_data_root(async {
            let mut step = writer_step(
                "lock",
                "session_put",
                Some("locked_intent"),
                serde_json::json!({"value": "intent_out"}),
                None,
            );
            step.and_guards =
                vec![
                    guard::Guard::from_columns(Some("write_mode"), Some("eq"), Some("open"))
                        .unwrap()
                        .unwrap(),
                ];
            let mut run = writer_run(
                vec![step],
                Some("chat-seed-and"),
                &[("intent_out", "billing")],
            );
            assert!(run.execute().await.unwrap().is_none());
            let mut conn = outputs(&run).await;
            let row = crate::persistence::session_store::get_session_variable(
                &mut conn,
                "chat-seed-and",
                "f",
                "locked_intent",
            )
            .await
            .unwrap();
            assert!(
                row.is_some(),
                "write_mode was seeded for the clause, so it held"
            );
        })
        .await;
    }

    /// case_select through execute(): a handle a model produced resolves
    /// store-side, a made-up one fails the pass closed and writes nothing.
    #[tokio::test]
    async fn execute_selects_a_ticket_by_handle_and_a_wrong_handle_fails_the_pass() {
        with_temp_data_root(async {
            let select = || {
                writer_step(
                    "sel",
                    "case_select",
                    None,
                    serde_json::json!({"handle": "ticket_handle"}),
                    None,
                )
            };
            // A case this Focus opened, in the run's own persona database.
            let mut run = writer_run(
                vec![select()],
                Some("chat-hnd"),
                &[("ticket_handle", "T-00000000")],
            );
            let mut conn = outputs(&run).await;
            crate::persistence::case_store::open_case(
                &mut conn,
                &crate::persistence::case_store::NewCase {
                    case_id: "run-0:open",
                    focus_id: "f",
                    context_key: "chat-hnd",
                    primary_entity_id: "ent-router",
                    subject_label: "Router",
                    symptoms: "",
                    opened_by_run: "run-0",
                },
            )
            .await
            .unwrap();
            drop(conn);

            // A made-up handle: the pass fails closed, nothing is selected.
            let err = run.execute().await.unwrap_err();
            assert!(matches!(err, LifecycleError::StoreWrite(_)), "{err:?}");
            assert!(!err.to_string().contains("T-00000000"), "{err}");
            let mut conn = outputs(&run).await;
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_variables")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(n, 0);
            drop(conn);

            // The real handle selects the case.
            let handle = crate::persistence::handles::case_handle("f", "run-0:open");
            let mut run2 = writer_run(
                vec![select()],
                Some("chat-hnd"),
                &[("ticket_handle", handle.as_str())],
            );
            run2.user_id = run.user_id.clone();
            run2.persona_id = run.persona_id.clone();
            assert!(run2.execute().await.unwrap().is_none());
            let mut conn = outputs(&run2).await;
            let row = crate::persistence::session_store::get_session_variable(
                &mut conn,
                "chat-hnd",
                "f",
                "active_case_id",
            )
            .await
            .unwrap()
            .expect("selected");
            assert_eq!(row.value, "run-0:open");
        })
        .await;
    }

    #[tokio::test]
    async fn a_latched_chat_pass_goes_on_and_a_writer_writes_nothing() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![
                    writer_step(
                        "lock",
                        "session_put",
                        Some("locked_intent"),
                        serde_json::json!({"value": "intent_out"}),
                        None,
                    ),
                    hand_built_cb06_step_after_draft(),
                ],
                Some("chat-sl"),
                &[("intent_out", "billing"), ("draft_output", "a draft")],
            );
            let mut conn = outputs(&run).await;
            crate::persistence::session_store::latch_write_suppressed(
                &mut conn, "chat-sl", "f", "run-x",
            )
            .await
            .unwrap();
            drop(conn);

            assert!(
                run.execute().await.unwrap().is_none(),
                "the pass is not failed"
            );
            assert!(
                ran_ids(&run).contains(&"quality_check".to_owned()),
                "the row after the refused writer still ran: {:?}",
                ran_ids(&run)
            );
            let mut conn = outputs(&run).await;
            assert!(crate::persistence::session_store::get_session_variable(
                &mut conn,
                "chat-sl",
                "f",
                "locked_intent",
            )
            .await
            .unwrap()
            .is_none());
        })
        .await;
    }

    fn hand_built_cb06_step_after_draft() -> ActionDefinition {
        hand_built_cb06_step()
    }

    /// The latch row in a pass closes every later writer of the SAME pass, even
    /// though write_mode was seeded open at pass start.
    #[tokio::test]
    async fn a_latch_row_closes_the_writers_after_it_in_the_same_pass() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![
                    writer_step("hold", "latch", None, serde_json::Value::Null, None),
                    writer_step(
                        "lock",
                        "session_put",
                        Some("locked_intent"),
                        serde_json::json!({"value": "intent_out"}),
                        None,
                    ),
                ],
                Some("chat-slr"),
                &[("intent_out", "billing")],
            );
            assert!(run.execute().await.unwrap().is_none());
            let mut conn = outputs(&run).await;
            assert_eq!(
                crate::persistence::session_store::write_mode(&mut conn, "chat-slr")
                    .await
                    .unwrap(),
                crate::persistence::session_store::WriteMode::Suppressed
            );
            assert!(crate::persistence::session_store::get_session_variable(
                &mut conn,
                "chat-slr",
                "f",
                "locked_intent",
            )
            .await
            .unwrap()
            .is_none());
        })
        .await;
    }

    /// A failing writer ends the pass: the error comes back, and no later row of
    /// the pass runs or writes.
    #[tokio::test]
    async fn a_failing_writer_fails_the_pass_closed_and_later_rows_do_not_run() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![
                    // "Not Valid!" is not an intent identifier.
                    writer_step(
                        "bad",
                        "session_put",
                        Some("locked_intent"),
                        serde_json::json!({"value": "intent_out"}),
                        None,
                    ),
                    writer_step(
                        "after",
                        "session_put",
                        Some("active_case_id"),
                        serde_json::json!({"value": "case_out"}),
                        None,
                    ),
                ],
                Some("chat-sf"),
                &[("intent_out", "Not Valid!"), ("case_out", "case-1")],
            );
            let err = run.execute().await.unwrap_err();
            assert!(matches!(err, LifecycleError::StoreWrite(_)), "{err:?}");
            assert!(
                !err.to_string().contains("Not Valid"),
                "no value in the error: {err}"
            );
            let mut conn = outputs(&run).await;
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_variables")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(n, 0, "the row after the failure never ran");
        })
        .await;
    }

    /// items.id=888 (F5, F6): a run row at `status` holding a chat window, with one
    /// earlier checkpoint (the periodic kind, as a run that failed later would have).
    async fn seed_run_with_snapshot(
        run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
        status: &str,
    ) {
        let run_id = run.focus_run_id.clone().unwrap();
        let mut conn = outputs(run).await;
        sqlx::query(
            "INSERT INTO focus_runs (id, focus_id, status, started_at, user_input, external_input)
             VALUES (?, 'f', ?, ?, 'User: the window', 'User: the window')",
        )
        .bind(&run_id)
        .bind(status)
        .bind(crate::providers::utils::now())
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focus_run_snapshots
             (id, focus_run_id, action_id, phase, task_track_json, checkpoint_hash, created_at)
             VALUES (?, ?, 'earlier', 4, '{\"steps\":\"step outputs\"}', 'h', ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&run_id)
        .bind(crate::providers::utils::now())
        .execute(&mut conn)
        .await
        .unwrap();
    }

    /// (status, user_input, external_input, snapshot count) of the run.
    async fn failed_state(
        run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
    ) -> (String, Option<String>, Option<String>, i64) {
        let run_id = run.focus_run_id.clone().unwrap();
        let mut conn = outputs(run).await;
        let (status, input, external): (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT status, user_input, external_input FROM focus_runs WHERE id = ?",
        )
        .bind(&run_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        let snaps: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM focus_run_snapshots WHERE focus_run_id = ?")
                .bind(&run_id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        (status, input, external, snaps)
    }

    fn failing_writer_run() -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
        // No chat: the session_put fails closed (NoContextKey), an Err from execute().
        writer_run(
            vec![writer_step(
                "lock",
                "session_put",
                Some("locked_intent"),
                serde_json::json!({"value": "intent_out"}),
                None,
            )],
            None,
            &[("intent_out", "billing")],
        )
    }

    /// items.id=888 (F5): a run that ends through execute_full's error arm is
    /// `failed` and keeps no snapshot and no chat window.
    #[tokio::test]
    async fn a_run_failing_through_execute_full_keeps_no_snapshot() {
        with_temp_data_root(async {
            let mut run = failing_writer_run();
            seed_run_with_snapshot(&run, "running").await;
            let err = run.execute_full().await.unwrap_err();
            assert!(matches!(err, LifecycleError::StoreWrite(_)), "{err:?}");
            assert_eq!(
                failed_state(&run).await,
                ("failed".to_owned(), None, None, 0)
            );
        })
        .await;
    }

    /// items.id=888 (F6, and F5 on the resume path): a resumed run whose execution
    /// errors is `failed`, not left `running`, and keeps no snapshot.
    #[tokio::test]
    async fn a_resumed_run_that_errors_is_failed_and_keeps_no_snapshot() {
        with_temp_data_root(async {
            let mut run = failing_writer_run();
            seed_run_with_snapshot(&run, "awaiting_user").await;
            run.adopt_resume_basis_for_test().await;
            let err = run.resume_execution().await.unwrap_err();
            assert!(matches!(err, LifecycleError::StoreWrite(_)), "{err:?}");
            assert_eq!(
                failed_state(&run).await,
                ("failed".to_owned(), None, None, 0)
            );
            assert!(run.task_track.is_none() && run.personal_track.is_none());
        })
        .await;
    }

    /// items.id=888 (F5, F6): every exit of execute_full and resume_execution that
    /// writes `failed` goes through fail_run, and fail_run purges the snapshots
    /// before it writes the status.
    #[test]
    fn every_error_exit_of_a_run_goes_through_fail_run() {
        let source = include_str!("lifecycle.rs");
        let production = source.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let body = |start: &str| -> String {
            let from = production.find(start).unwrap_or_else(|| panic!("{start}"));
            let rest = &production[from + start.len()..];
            let end = rest.find("\n    }\n").unwrap();
            rest[..end].to_owned()
        };
        let fail = body("async fn fail_run(&mut self)");
        let purge = fail
            .find("self.purge_snapshots().await")
            .expect("fail_run purges");
        let write = fail
            .find("self.write_focus_run_record_logged(\"failed\").await")
            .expect("fail_run writes failed");
        assert!(purge < write, "purge before the status write");
        for f in [
            "pub async fn execute_full(&mut self)",
            "pub async fn resume_claimed_run(&mut self)",
        ] {
            let b = body(f);
            assert!(
                !b.contains("record_logged(\"failed\")") && !b.contains("record(\"failed\")"),
                "{f} writes no `failed` itself"
            );
            assert!(b.contains("self.fail_run("), "{f} fails through fail_run");
        }
        assert_eq!(
            body("pub async fn execute_full(&mut self)")
                .matches("self.fail_run(")
                .count(),
            2,
            "both error arms of execute_full"
        );
        // items.id=888 (F7): the claim sits OUTSIDE every error arm. resume_execution
        // propagates a lost claim with `?` before anything that could fail the run,
        // and claim_resume itself writes no status and purges nothing.
        let resume = body("pub async fn resume_execution(&mut self)");
        let claim_at = resume
            .find("self.claim_resume().await?;")
            .expect("the claim, propagated");
        let go_at = resume
            .find("self.resume_claimed_run().await")
            .expect("then the claimed run");
        assert!(claim_at < go_at);
        assert!(!resume.contains("fail_run"), "{resume}");
        let claim = body("pub async fn claim_resume(&mut self)");
        for forbidden in [
            "fail_run",
            "purge_snapshots",
            "write_focus_run_record",
            "write_run_row",
            "emit_status",
        ] {
            assert!(!claim.contains(forbidden), "claim_resume: {forbidden}");
        }
    }

    // -- items.id=888 stage 2 (F7): the guarded resume claim ----------------------

    /// Everything a resume or its loser could touch, for a before/after compare:
    /// status, both inputs, the snapshot ids, the park row and the review rows.
    #[derive(Debug, PartialEq)]
    struct RunState {
        status: String,
        user_input: Option<String>,
        external_input: Option<String>,
        snapshots: Vec<String>,
        park: Option<String>,
        reviews: Vec<(String, String)>,
    }

    async fn run_state(run: &FocusRun<crate::conductor::privacy::logger::TestLogger>) -> RunState {
        let run_id = run.focus_run_id.clone().unwrap();
        let mut conn = outputs(run).await;
        let (status, user_input, external_input): (String, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT status, user_input, external_input FROM focus_runs WHERE id = ?",
            )
            .bind(&run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let snapshots: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM focus_run_snapshots WHERE focus_run_id = ? ORDER BY rowid",
        )
        .bind(&run_id)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let park: Option<String> =
            sqlx::query_scalar("SELECT code FROM run_parks WHERE run_id = ?")
                .bind(&run_id)
                .fetch_optional(&mut conn)
                .await
                .unwrap();
        let reviews: Vec<(String, String)> = sqlx::query_as(
            "SELECT review_id, outcome FROM step_reviews WHERE focus_run_id = ? ORDER BY review_id",
        )
        .bind(&run_id)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        RunState {
            status,
            user_input,
            external_input,
            snapshots,
            park,
            reviews,
        }
    }

    /// A second FocusRun for the same run row, as a second resume_run would rehydrate.
    fn same_run_again(
        first: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
    ) -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
        let mut again = failing_writer_run();
        again.focus_run_id = first.focus_run_id.clone();
        again
    }

    /// A parked run with a park reason and a pending step review, as a run parked on an
    /// outbound review looks after an app restart (the step review's needs_resume).
    async fn seed_review_park(run: &FocusRun<crate::conductor::privacy::logger::TestLogger>) {
        let run_id = run.focus_run_id.clone().unwrap();
        let mut conn = outputs(run).await;
        sqlx::query(
            "INSERT INTO run_parks (run_id, action_id, code, created_at)
             VALUES (?, 'lock', 'step_review.pending', ?)",
        )
        .bind(&run_id)
        .bind(now())
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO step_reviews
             (review_id, focus_run_id, action_id, prompt_sha, prompt_len, outcome,
              created_at, updated_at)
             VALUES ('rev-1', ?, 'lock', ?, 10, 'pending', ?, ?)",
        )
        .bind(&run_id)
        .bind("a".repeat(64))
        .bind(now())
        .bind(now())
        .execute(&mut conn)
        .await
        .unwrap();
    }

    /// items.id=888 (F7): the loser of a resume race returns ResumeRaced and has
    /// written NOTHING: the winner's run (status, both inputs, snapshot, park and
    /// review) is exactly as the winner's claim left it, and the loser did not fail
    /// the run (its own tracks are untouched, so fail_run never ran).
    #[tokio::test]
    async fn a_lost_resume_writes_nothing_and_the_winners_run_is_unchanged() {
        with_temp_data_root(async {
            let mut winner = failing_writer_run();
            seed_run_with_snapshot(&winner, "awaiting_user").await;
            seed_review_park(&winner).await;
            winner.adopt_resume_basis_for_test().await;
            let mut loser = same_run_again(&winner);
            loser.adopt_resume_basis_for_test().await;

            winner.claim_resume().await.expect("the first claim wins");
            let after_win = run_state(&winner).await;
            assert_eq!(after_win.status, "running");
            assert_eq!(after_win.user_input.as_deref(), Some("User: the window"));
            assert_eq!(
                after_win.external_input.as_deref(),
                Some("User: the window")
            );
            assert_eq!(after_win.snapshots.len(), 1);
            assert_eq!(after_win.park.as_deref(), Some("step_review.pending"));
            assert_eq!(
                after_win.reviews,
                [("rev-1".to_owned(), "pending".to_owned())]
            );

            let err = loser.resume_execution().await.unwrap_err();
            assert!(matches!(err, LifecycleError::ResumeRaced), "{err:?}");
            assert_eq!(
                run_state(&winner).await,
                after_win,
                "the loser changed nothing"
            );
            assert!(
                loser.task_track.is_some() && loser.personal_track.is_some(),
                "the loser was not failed"
            );
        })
        .await;
    }

    /// items.id=888 (F7): two claims racing on one parked run: exactly one wins.
    #[tokio::test]
    async fn two_concurrent_claims_of_one_parked_run_have_exactly_one_winner() {
        with_temp_data_root(async {
            let mut a = failing_writer_run();
            seed_run_with_snapshot(&a, "awaiting_user").await;
            a.adopt_resume_basis_for_test().await;
            let mut b = same_run_again(&a);
            b.adopt_resume_basis_for_test().await;
            let (ra, rb) = tokio::join!(a.claim_resume(), b.claim_resume());
            let wins = [ra.is_ok(), rb.is_ok()].iter().filter(|w| **w).count();
            assert_eq!(wins, 1, "{ra:?} {rb:?}");
            for r in [ra, rb] {
                if let Err(e) = r {
                    assert!(matches!(e, LifecycleError::ResumeRaced), "{e:?}");
                }
            }
            assert_eq!(run_state(&a).await.status, "running");
        })
        .await;
    }

    /// items.id=888 (F7): a run that re-parked with a NEW checkpoint after it was
    /// rehydrated is not resumed from the old one, even though its status is the same.
    #[tokio::test]
    async fn a_claim_is_refused_when_the_run_re_parked_with_a_new_checkpoint() {
        with_temp_data_root(async {
            let mut run = failing_writer_run();
            seed_run_with_snapshot(&run, "awaiting_user").await;
            run.adopt_resume_basis_for_test().await;
            // Someone else resumed it, and it parked again at awaiting_user.
            let mut conn = outputs(&run).await;
            sqlx::query(
                "INSERT INTO focus_run_snapshots
                 (id, focus_run_id, action_id, phase, checkpoint_hash, created_at)
                 VALUES ('newer', ?, 'lock', 4, 'h2', ?)",
            )
            .bind(run.focus_run_id.as_deref().unwrap())
            .bind(now())
            .execute(&mut conn)
            .await
            .unwrap();
            drop(conn);
            let before = run_state(&run).await;
            let err = run.resume_execution().await.unwrap_err();
            assert!(matches!(err, LifecycleError::ResumeRaced), "{err:?}");
            assert_eq!(run_state(&run).await, before);
        })
        .await;
    }

    /// items.id=888 (F7): a run whose status moved between two resumable statuses
    /// after it was rehydrated (resumed meanwhile, then crash-demoted to paused, with
    /// no new checkpoint) is refused: rehydrate chose its resume index from the old
    /// status (AT the checkpoint for awaiting_user, AFTER it for paused).
    #[tokio::test]
    async fn a_claim_is_refused_when_the_status_changed_since_rehydrate() {
        with_temp_data_root(async {
            let mut run = failing_writer_run();
            seed_run_with_snapshot(&run, "awaiting_user").await;
            run.adopt_resume_basis_for_test().await;
            let mut conn = outputs(&run).await;
            sqlx::query("UPDATE focus_runs SET status = 'paused' WHERE id = ?")
                .bind(run.focus_run_id.as_deref().unwrap())
                .execute(&mut conn)
                .await
                .unwrap();
            drop(conn);
            let before = run_state(&run).await;
            let err = run.claim_resume().await.unwrap_err();
            assert!(matches!(err, LifecycleError::ResumeRaced), "{err:?}");
            assert_eq!(run_state(&run).await, before);
        })
        .await;
    }

    /// items.id=888 (F7): only awaiting_user, awaiting_schedule and paused can be
    /// claimed for a resume. A live run (running, initializing), a finished one and the
    /// two post-output statuses are refused with nothing written, even when the basis
    /// matches exactly.
    #[tokio::test]
    async fn a_claim_is_refused_for_every_status_that_is_not_resumable() {
        with_temp_data_root(async {
            for status in [
                "running",
                "initializing",
                "complete",
                "cancelled",
                "failed",
                "awaiting_feedback",
                "awaiting_extract_confirm",
            ] {
                let mut run = failing_writer_run();
                seed_run_with_snapshot(&run, status).await;
                run.adopt_resume_basis_for_test().await;
                let before = run_state(&run).await;
                let err = run.claim_resume().await.unwrap_err();
                assert!(
                    matches!(err, LifecycleError::ResumeRaced),
                    "{status}: {err:?}"
                );
                assert_eq!(run_state(&run).await, before, "{status}");
            }
            for status in crate::conductor::run_retention::RESUMABLE_STATUSES {
                let mut run = failing_writer_run();
                seed_run_with_snapshot(&run, status).await;
                run.adopt_resume_basis_for_test().await;
                run.claim_resume()
                    .await
                    .unwrap_or_else(|e| panic!("{status}: {e:?}"));
            }
        })
        .await;
    }

    /// items.id=888 (F7): a FocusRun that was not rehydrated has no basis and cannot be
    /// claimed, and an unclaimed run cannot be continued; neither writes anything.
    #[tokio::test]
    async fn a_run_without_a_basis_or_a_claim_is_refused_and_writes_nothing() {
        with_temp_data_root(async {
            let mut run = failing_writer_run();
            seed_run_with_snapshot(&run, "awaiting_user").await;
            let before = run_state(&run).await;
            assert!(matches!(
                run.claim_resume().await,
                Err(LifecycleError::ResumeRaced)
            ));
            assert!(matches!(
                run.resume_claimed_run().await,
                Err(LifecycleError::ResumeRaced)
            ));
            assert_eq!(run_state(&run).await, before);
        })
        .await;
    }

    /// items.id=888 (F7), the step review's auto-resume chain. After a restart a run
    /// parked on an outbound review reads needs_resume; the host answers with
    /// resume_run, at most MAX_AUTO_RESUMES (2) times in a row (stepReview.ts). The
    /// first resume claims the run; a repeat that reaches the backend while the first
    /// is still running loses and leaves the run and its review as they were, so the
    /// host's `resume_failed` path is taken and the review is asked once, by the run
    /// that won. A later resume, after the winner parked again on the review with a new
    /// checkpoint, is claimed normally.
    #[tokio::test]
    async fn the_step_review_auto_resume_chain_runs_the_run_once() {
        with_temp_data_root(async {
            let mut first = failing_writer_run();
            seed_run_with_snapshot(&first, "awaiting_user").await;
            seed_review_park(&first).await;
            first.adopt_resume_basis_for_test().await;
            first
                .claim_resume()
                .await
                .expect("the first auto-resume claims the run");
            let claimed = run_state(&first).await;

            let mut repeat = same_run_again(&first);
            repeat.adopt_resume_basis_for_test().await; // reads `running` now
            let err = repeat.resume_execution().await.unwrap_err();
            assert!(matches!(err, LifecycleError::ResumeRaced), "{err:?}");
            assert_eq!(run_state(&first).await, claimed);

            // The winner parks again on the review (a new checkpoint at awaiting_user),
            // and the next resume (the user's answers) is claimed.
            let mut conn = outputs(&first).await;
            sqlx::query("UPDATE focus_runs SET status = 'awaiting_user' WHERE id = ?")
                .bind(first.focus_run_id.as_deref().unwrap())
                .execute(&mut conn)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO focus_run_snapshots
                 (id, focus_run_id, action_id, phase, checkpoint_hash, created_at)
                 VALUES ('reparked', ?, 'lock', 4, 'h3', ?)",
            )
            .bind(first.focus_run_id.as_deref().unwrap())
            .bind(now())
            .execute(&mut conn)
            .await
            .unwrap();
            drop(conn);
            let mut answers = same_run_again(&first);
            answers.adopt_resume_basis_for_test().await;
            answers
                .claim_resume()
                .await
                .expect("the answers' resume is claimed");
        })
        .await;
    }

    /// items.id=888 (F7): re-entry claims the run too. A run that a resume claimed
    /// after this FocusRun was rehydrated is refused, with nothing written: no step
    /// row, no checkpoint, no status, and the in-memory track untouched.
    #[tokio::test]
    async fn reenter_step_refuses_a_run_claimed_since_rehydrate_and_writes_nothing() {
        with_temp_data_root(async {
            let full = guarded_hand_built_def();
            let order: Vec<String> = full.steps.iter().map(|s| s.action_id.clone()).collect();
            let mut run = tier3_ready_run(false);
            run.focus_def = Some(full.clone());
            run.task_track
                .as_mut()
                .unwrap()
                .add_step(draft_step("the assessed draft"));
            let focus_run_id = run.focus_run_id.clone().unwrap();
            crate::persistence::output_store::test_seed_focus_run(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                &focus_run_id,
                "f",
            )
            .await
            .unwrap();
            run.execute().await.unwrap();
            let mut conn = outputs(&run).await;
            sqlx::query("UPDATE focus_runs SET status = 'awaiting_feedback' WHERE id = ?")
                .bind(&focus_run_id)
                .execute(&mut conn)
                .await
                .unwrap();
            drop(conn);
            run.adopt_resume_basis_for_test().await;
            // A resume claims it meanwhile.
            let mut conn = outputs(&run).await;
            sqlx::query("UPDATE focus_runs SET status = 'running' WHERE id = ?")
                .bind(&focus_run_id)
                .execute(&mut conn)
                .await
                .unwrap();
            drop(conn);
            let ran = ran_ids(&run);
            let snaps_before = run_state(&run).await.snapshots;
            let (user_id, persona_id) = (run.user_id.clone(), run.persona_id.clone());
            let step_rows = || async {
                let mut conn = open_outputs_db(&user_id, &persona_id, CRISIS_TEST_KEY_HEX)
                    .await
                    .unwrap();
                sqlx::query_as::<_, (String, i64, String)>(
                    "SELECT action_id, attempt, status FROM focus_run_steps
                     WHERE focus_run_id = ? ORDER BY action_id, attempt",
                )
                .bind(&focus_run_id)
                .fetch_all(&mut conn)
                .await
                .unwrap()
            };
            let steps_before = step_rows().await;
            let err = run.reenter_step(&order, "check_b").await.unwrap_err();
            assert!(matches!(err, LifecycleError::ResumeRaced), "{err:?}");
            let after = run_state(&run).await;
            assert_eq!(after.status, "running");
            assert_eq!(after.snapshots, snaps_before);
            assert_eq!(
                step_rows().await,
                steps_before,
                "no step row changed or added"
            );
            assert_eq!(ran_ids(&run), ran, "the track is untouched");
        })
        .await;
    }

    /// items.id=1056: a run that ran check_a, check_b and check_c (each with its
    /// forward ledger row, attempt 1), parked at awaiting_feedback with its resume
    /// basis taken, as rehydrate leaves it. Returns the run and the step order.
    async fn reentry_ready_run_1056() -> (
        FocusRun<crate::conductor::privacy::logger::TestLogger>,
        Vec<String>,
    ) {
        let full = guarded_hand_built_def();
        let order: Vec<String> = full.steps.iter().map(|s| s.action_id.clone()).collect();
        let mut run = tier3_ready_run(false);
        run.focus_def = Some(full.clone());
        run.task_track
            .as_mut()
            .unwrap()
            .add_step(draft_step("the assessed draft"));
        let focus_run_id = run.focus_run_id.clone().unwrap();
        crate::persistence::output_store::test_seed_focus_run(
            &run.user_id,
            &run.persona_id,
            CRISIS_TEST_KEY_HEX,
            &focus_run_id,
            "f",
        )
        .await
        .unwrap();
        run.execute().await.unwrap();
        let mut conn = outputs(&run).await;
        sqlx::query("UPDATE focus_runs SET status = 'awaiting_feedback' WHERE id = ?")
            .bind(&focus_run_id)
            .execute(&mut conn)
            .await
            .unwrap();
        drop(conn);
        run.adopt_resume_basis_for_test().await;
        (run, order)
    }

    /// items.id=1056: every focus_run_steps row of the run as (action_id, attempt,
    /// status), ordered.
    async fn step_rows_1056(
        run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
    ) -> Vec<(String, i64, String)> {
        let mut conn = outputs(run).await;
        sqlx::query_as(
            "SELECT action_id, attempt, status FROM focus_run_steps
             WHERE focus_run_id = ? ORDER BY action_id, attempt",
        )
        .bind(run.focus_run_id.as_deref().unwrap())
        .fetch_all(&mut conn)
        .await
        .unwrap()
    }

    /// items.id=1056: give `action_id` discarded attempts 1..=discarded and move its
    /// live row (if any) to attempt discarded + 1, as earlier re-entries would have.
    async fn seed_discarded_1056(
        run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
        action_id: &str,
        discarded: i64,
    ) {
        let run_id = run.focus_run_id.clone().unwrap();
        let mut conn = outputs(run).await;
        sqlx::query(
            "UPDATE focus_run_steps SET attempt = ? WHERE focus_run_id = ? AND action_id = ?
             AND status != 'discarded'",
        )
        .bind(discarded + 1)
        .bind(&run_id)
        .bind(action_id)
        .execute(&mut conn)
        .await
        .unwrap();
        for attempt in 1..=discarded {
            sqlx::query(
                "INSERT INTO focus_run_steps
                 (id, focus_run_id, action_id, attempt, sequence_index, status, created_at, updated_at)
                 VALUES (?, ?, ?, ?, 0, 'discarded', ?, ?)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&run_id)
            .bind(action_id)
            .bind(attempt)
            .bind(now())
            .bind(now())
            .execute(&mut conn)
            .await
            .unwrap();
        }
    }

    fn expected_rows_1056(
        action_id: &str,
        discarded: std::ops::RangeInclusive<i64>,
        live: Option<i64>,
    ) -> Vec<(String, i64, String)> {
        let mut rows: Vec<(String, i64, String)> = discarded
            .map(|a| (action_id.to_owned(), a, "discarded".to_owned()))
            .collect();
        if let Some(a) = live {
            rows.push((action_id.to_owned(), a, "pending".to_owned()));
        }
        rows
    }

    fn rows_of_1056(rows: &[(String, i64, String)], action_id: &str) -> Vec<(String, i64, String)> {
        rows.iter().filter(|r| r.0 == action_id).cloned().collect()
    }

    /// items.id=1056: reenter_step keeps the newest ten discarded attempts of EACH
    /// step it discards (the target and the steps after it) and deletes the older
    /// ones; a step it does not discard keeps all of its rows; the live row is never
    /// deleted; and attempt numbers keep counting up after a trim, also for a step
    /// that has no live row left.
    #[tokio::test]
    async fn reenter_step_keeps_the_newest_ten_discarded_attempts_of_each_discarded_step() {
        with_temp_data_root(async {
            let (mut run, order) = reentry_ready_run_1056().await;
            let before = step_rows_1056(&run).await;
            for id in ["check_a", "check_b", "check_c"] {
                assert_eq!(
                    rows_of_1056(&before, id),
                    vec![(id.to_owned(), 1, "pending".to_owned())],
                    "fixture: one forward row per ran step"
                );
            }
            seed_discarded_1056(&run, "check_a", 12).await;
            seed_discarded_1056(&run, "check_b", 14).await;
            seed_discarded_1056(&run, "check_c", 12).await;

            run.reenter_step(&order, "check_b").await.unwrap();
            let rows = step_rows_1056(&run).await;
            assert_eq!(
                rows_of_1056(&rows, "check_a"),
                expected_rows_1056("check_a", 1..=12, Some(13)),
                "a preserved step is not trimmed"
            );
            assert_eq!(
                rows_of_1056(&rows, "check_b"),
                expected_rows_1056("check_b", 6..=15, Some(16)),
                "the target keeps its newest ten discarded attempts and its new live row"
            );
            assert_eq!(
                rows_of_1056(&rows, "check_c"),
                expected_rows_1056("check_c", 4..=13, None),
                "a later discarded step keeps its newest ten too"
            );

            // A second re-entry: the numbers go on from the highest, never reused.
            for id in ["check_b", "check_c"] {
                let mut step = draft_step("again");
                step.action_id = id.to_owned();
                run.task_track.as_mut().unwrap().add_step(step);
            }
            // check_b loses its live row (a forward ledger write can fail): the next
            // attempt still comes after the highest discarded one.
            let mut conn = outputs(&run).await;
            sqlx::query(
                "DELETE FROM focus_run_steps WHERE focus_run_id = ? AND action_id = 'check_b'
                 AND status != 'discarded'",
            )
            .bind(run.focus_run_id.as_deref().unwrap())
            .execute(&mut conn)
            .await
            .unwrap();
            drop(conn);
            run.reenter_step(&order, "check_b").await.unwrap();
            let rows = step_rows_1056(&run).await;
            assert_eq!(
                rows_of_1056(&rows, "check_b"),
                expected_rows_1056("check_b", 6..=15, Some(16)),
                "no live row to discard: nothing trimmed, attempt 16 is the next number"
            );
            for id in ["check_b", "check_c"] {
                let mut step = draft_step("third");
                step.action_id = id.to_owned();
                run.task_track.as_mut().unwrap().add_step(step);
            }
            run.reenter_step(&order, "check_b").await.unwrap();
            let rows = step_rows_1056(&run).await;
            assert_eq!(
                rows_of_1056(&rows, "check_b"),
                expected_rows_1056("check_b", 7..=16, Some(17)),
                "attempt 17 after the trim, never an attempt number again"
            );
            assert_eq!(
                rows_of_1056(&rows, "check_c"),
                expected_rows_1056("check_c", 4..=13, None)
            );
        })
        .await;
    }

    /// items.id=1056: a failure in any write of reenter_step (the discards, the
    /// insert, the trim) rolls back the claim and every row: the run keeps its
    /// status and snapshots, no step row changes, and the in-memory track, marks and
    /// position are untouched, so the same re-entry succeeds once the fault is gone.
    #[tokio::test]
    async fn a_failure_in_any_write_of_reenter_step_leaves_no_half_state() {
        let faults = [
            ("UPDATE", "BEFORE UPDATE ON focus_run_steps"),
            (
                "INSERT",
                "BEFORE INSERT ON focus_run_steps WHEN NEW.status = 'pending'",
            ),
            ("DELETE", "BEFORE DELETE ON focus_run_steps"),
        ];
        for (name, when) in faults {
            with_temp_data_root(async {
                let (mut run, order) = reentry_ready_run_1056().await;
                // More than ten discarded attempts, so the trim has rows to delete.
                seed_discarded_1056(&run, "check_b", 12).await;
                let mut conn = outputs(&run).await;
                sqlx::query(&format!(
                    "CREATE TRIGGER fault_1056 {when} BEGIN SELECT RAISE(ABORT, 'fault'); END"
                ))
                .execute(&mut conn)
                .await
                .unwrap();
                drop(conn);
                let state_before = run_state(&run).await;
                let rows_before = step_rows_1056(&run).await;
                let ran = ran_ids(&run);
                let marks = run.rejected_steps.clone();
                let step = run.current_step;

                let err = run.reenter_step(&order, "check_b").await;
                assert!(err.is_err(), "{name}: the fault must fail the re-entry");
                assert_eq!(run_state(&run).await, state_before, "{name}: run unchanged");
                assert_eq!(run_state(&run).await.status, "awaiting_feedback");
                assert_eq!(
                    step_rows_1056(&run).await,
                    rows_before,
                    "{name}: no row changed"
                );
                assert_eq!(ran_ids(&run), ran, "{name}: the track is untouched");
                assert_eq!(run.rejected_steps, marks, "{name}: marks untouched");
                assert_eq!(run.current_step, step, "{name}: position untouched");

                let mut conn = outputs(&run).await;
                sqlx::query("DROP TRIGGER fault_1056")
                    .execute(&mut conn)
                    .await
                    .unwrap();
                drop(conn);
                run.reenter_step(&order, "check_b")
                    .await
                    .unwrap_or_else(|e| panic!("{name}: the retry must succeed: {e:?}"));
                assert_eq!(
                    rows_of_1056(&step_rows_1056(&run).await, "check_b"),
                    expected_rows_1056("check_b", 4..=13, Some(14)),
                    "{name}: the retry discards, inserts and trims once"
                );
            })
            .await;
        }
    }

    /// items.id=1056: the trim is an indexed scan of idx_focus_run_steps_retention,
    /// both the DELETE and its top-N subquery, with no table scan and no sort.
    #[tokio::test]
    async fn the_discarded_attempt_trim_reads_idx_focus_run_steps_retention() {
        with_temp_data_root(async {
            let (run, _order) = reentry_ready_run_1056().await;
            let mut conn = outputs(&run).await;
            let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!(
                "EXPLAIN QUERY PLAN {}",
                crate::persistence::output_store::TRIM_DISCARDED_STEP_ATTEMPTS_SQL
            ))
            .bind("r")
            .bind("a")
            .bind("r")
            .bind("a")
            .bind(9_i64)
            .fetch_all(&mut conn)
            .await
            .unwrap();
            let details: Vec<&str> = plan.iter().map(|r| r.3.as_str()).collect();
            eprintln!("items.id=1056 trim query plan: {details:?}");
            let searches: Vec<&&str> = details
                .iter()
                .filter(|d| d.contains("focus_run_steps"))
                .collect();
            assert_eq!(
                searches.len(),
                2,
                "the DELETE and its subquery: {details:?}"
            );
            for d in &searches {
                assert!(
                    d.starts_with("SEARCH") && d.contains("idx_focus_run_steps_retention"),
                    "{details:?}"
                );
            }
            assert!(
                !details.iter().any(|d| d.contains("TEMP B-TREE")),
                "no sort: {details:?}"
            );
        })
        .await;
    }

    /// items.id=888 (F7): the callers. resume_run refuses `running` and `initializing`,
    /// claims BEFORE it spawns and spawns only the claimed continuation; reenter_step
    /// refuses the two live statuses; the scheduled sweep skips a lost claim before it
    /// would finalize the chat reply. Nothing else resumes a rehydrated run.
    #[test]
    fn the_resume_callers_claim_first_and_refuse_a_live_run() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
        let exec = read("commands/execution.rs");
        let exec = exec.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let resume = &exec[exec.find("pub async fn resume_run(").unwrap()..];
        let resume = &resume[..resume.find("\n}\n").unwrap()];
        assert!(resume.contains("\"running\" | \"initializing\" => return Err(live_run_refusal("));
        let claim = resume
            .find("run.claim_resume().await")
            .expect("claim in resume_run");
        // items.id=651: the continuation is spawned supervised.
        let spawn = resume.find("spawn_supervised_run(").expect("spawn");
        assert!(claim < spawn, "the claim is before the spawn");
        assert!(resume[spawn..].contains("run.resume_claimed_run().await"));
        assert!(!resume.contains("run.resume_execution()"));
        let reenter = &exec[exec.find("pub async fn reenter_step(").unwrap()..];
        let reenter = &reenter[..reenter.find("\n}\n").unwrap()];
        assert!(reenter.contains("\"running\" | \"initializing\" => return Err(live_run_refusal("));
        assert!(reenter.contains("LifecycleError::ResumeRaced => RUN_NOT_RESUMABLE"));

        let sweep = read("conductor/scheduled_sweep.rs");
        let raced = sweep
            .find("LifecycleError::ResumeRaced")
            .expect("sweep handles a lost claim");
        let fin = sweep.find("finalize_chat_reply(").expect("finalize");
        assert!(
            raced < fin,
            "a lost claim is skipped before finalize_chat_reply"
        );

        // Outside lifecycle.rs, only these resume a run, and they go through the claim.
        let mut files = Vec::new();
        fn walk(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        walk(&root, &mut files);
        let mut callers = Vec::new();
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap();
            let prod = text.split("#[cfg(test)]\nmod tests {").next().unwrap();
            if f.ends_with("conductor/lifecycle.rs") {
                continue;
            }
            if prod.contains(".resume_execution()") || prod.contains(".resume_claimed_run()") {
                callers.push(crate::test_support::slashed(f.strip_prefix(&root).unwrap()));
            }
        }
        callers.sort();
        assert_eq!(
            callers,
            ["commands/execution.rs", "conductor/scheduled_sweep.rs"]
        );
    }

    // -- items.id=888 stage 5: the seed version pin and the published ids ---------

    const PIN_CHAT: &str = "chat-pin";

    /// A run of chat PIN_CHAT whose template reads {locked_intent} and whose two writer
    /// rows publish an entity and a case.
    fn pin_run() -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
        let mut reads = single_tier3_step_focus_def().steps[0].clone();
        reads.action_id = "reads".to_owned();
        reads.routing_tier = ExternalAccess::LocalOnly;
        reads.external_access_override = None;
        reads.requires_user_handoff = false;
        reads.prompt_template = "Intent: {locked_intent}".to_owned();
        writer_run(
            vec![
                reads,
                writer_step(
                    "ent",
                    "entity_find_or_create",
                    Some("ent_out"),
                    serde_json::json!({"label": "label_out"}),
                    None,
                ),
                writer_step(
                    "open",
                    "case_open",
                    Some("new_case"),
                    serde_json::json!({"entity": "ent_out", "label": "label_out"}),
                    None,
                ),
            ],
            Some(PIN_CHAT),
            &[],
        )
    }

    async fn put_intent(run: &FocusRun<crate::conductor::privacy::logger::TestLogger>, v: &str) {
        let mut conn = outputs(run).await;
        let current = crate::persistence::session_store::get_session_variable(
            &mut conn,
            PIN_CHAT,
            &run.focus_id,
            "locked_intent",
        )
        .await
        .unwrap();
        crate::persistence::session_store::put_session_variable(
            &mut conn,
            &crate::persistence::session_store::SessionWrite {
                context_key: PIN_CHAT,
                focus_id: &run.focus_id,
                name: "locked_intent",
                value: v,
                written_by_run: "run-x",
                expected_version: current.map(|c| c.version),
            },
        )
        .await
        .unwrap();
    }

    async fn add_case(run: &FocusRun<crate::conductor::privacy::logger::TestLogger>, id: &str) {
        let mut conn = outputs(run).await;
        sqlx::query(
            "INSERT INTO case_records (case_id, opened_by_run, opened_at, updated_at, focus_id)
             VALUES (?, 'run-x', 't', 't', ?)",
        )
        .bind(id)
        .bind(&run.focus_id)
        .execute(&mut conn)
        .await
        .unwrap();
    }

    /// A checkpoint of `run` and its extra_metadata text.
    async fn pinned_checkpoint(
        run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
    ) -> String {
        crate::persistence::output_store::test_seed_focus_run(
            &run.user_id,
            &run.persona_id,
            CRISIS_TEST_KEY_HEX,
            run.focus_run_id.as_deref().unwrap(),
            &run.focus_id,
        )
        .await
        .unwrap();
        let id = run
            .write_checkpoint_for("reads", CheckpointPark::AwaitingUser, Utc::now())
            .await
            .unwrap();
        let mut conn = outputs(run).await;
        sqlx::query_scalar("SELECT extra_metadata FROM focus_run_snapshots WHERE id = ?")
            .bind(&id)
            .fetch_one(&mut conn)
            .await
            .unwrap()
    }

    /// items.id=888 stage 5: a checkpoint pins the version of every versioned seed the
    /// steps read, and the ids published this pass; never a stored value.
    #[tokio::test]
    async fn a_checkpoint_pins_seed_versions_and_published_ids_never_values() {
        with_temp_data_root(async {
            let mut run = pin_run();
            put_intent(&run, "billing").await;
            run.store_vars
                .insert("new_case".to_owned(), "case-1".to_owned());
            let extra = pinned_checkpoint(&run).await;
            assert!(!extra.contains("billing"), "{extra}");
            let pinned = crate::conductor::resume_pin::parse(Some(&extra)).unwrap();
            assert_eq!(
                pinned.versions,
                Some([("locked_intent".to_owned(), 1)].into())
            );
            assert_eq!(pinned.published["new_case"], "case-1");
            assert!(!pinned.unreadable);
        })
        .await;
    }

    /// items.id=888 stage 5: a resume on the same stored state passes and gets its
    /// published ids back; a seed rewritten while the run waited, or a published id that
    /// is gone, refuses it (ResumeStoreChanged) and restores nothing.
    #[tokio::test]
    async fn a_resume_is_refused_when_a_pinned_seed_or_a_published_id_changed() {
        with_temp_data_root(async {
            let mut run = pin_run();
            put_intent(&run, "billing").await;
            add_case(&run, "case-1").await;
            run.store_vars
                .insert("new_case".to_owned(), "case-1".to_owned());
            let extra = pinned_checkpoint(&run).await;

            let mut same = pin_run();
            same.check_resume_pin(Some(&extra))
                .await
                .expect("unchanged");
            assert_eq!(
                same.store_vars.get("new_case").map(String::as_str),
                Some("case-1")
            );

            let mut conn = outputs(&run).await;
            sqlx::query("DELETE FROM case_records WHERE case_id = 'case-1'")
                .execute(&mut conn)
                .await
                .unwrap();
            drop(conn);
            let mut gone = pin_run();
            let err = gone.check_resume_pin(Some(&extra)).await.unwrap_err();
            assert!(matches!(err, LifecycleError::ResumeStoreChanged), "{err:?}");
            assert!(gone.store_vars.is_empty());

            add_case(&run, "case-1").await;
            put_intent(&run, "refund").await;
            let mut changed = pin_run();
            let err = changed.check_resume_pin(Some(&extra)).await.unwrap_err();
            assert!(matches!(err, LifecycleError::ResumeStoreChanged), "{err:?}");
            assert!(changed.store_vars.is_empty());
        })
        .await;
    }

    // -- G1-1: a run parked after brief_put resumes -------------------------------

    /// The Writing Assistant's first pass in miniature: `brief_store` stores the brief
    /// (content_brief) and publishes the status word brief_state = stored, then the
    /// reply runs only when the brief was stored AND no brief existed at pass start,
    /// and the retry when it was not stored. The two replies are markers here (a
    /// session name and an artifact) so the test needs no model.
    fn brief_pass_steps() -> Vec<ActionDefinition> {
        let absent = guard::Guard::from_columns(Some("content_brief"), Some("absent"), None)
            .unwrap()
            .unwrap();
        let mut reply = writer_step(
            "reply",
            "session_put",
            Some("locked_intent"),
            serde_json::json!({"value": "reply_out"}),
            Some(("brief_state", "eq", Some("stored"))),
        );
        reply.and_guards = vec![absent.clone()];
        let mut retry = writer_step(
            "retry",
            "artifact_put",
            Some("voice_guidance"),
            serde_json::json!({"value": "retry_out"}),
            Some(("brief_state", "ne", Some("stored"))),
        );
        retry.and_guards = vec![absent];
        vec![
            writer_step(
                "brief_store",
                "brief_put",
                Some("brief_state"),
                serde_json::json!({"value": "brief_json"}),
                Some(("content_brief", "absent", None)),
            ),
            reply,
            retry,
        ]
    }

    const G1_CHAT: &str = "chat-g1";
    const G1_BRIEF: &str = r#"{"task": "Thank Ana for hosting", "recipient": "Ana", "points": ["Thanks for the dinner on Friday"]}"#;

    fn brief_pass_run() -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
        writer_run(
            brief_pass_steps(),
            Some(G1_CHAT),
            &[
                ("brief_json", G1_BRIEF),
                ("reply_out", "replied"),
                ("retry_out", "asked again"),
            ],
        )
    }

    /// G1-1: the first pass runs `brief_store` and parks at the reply (its model call
    /// failed and the user is asked to try again). The parking snapshot's metadata.
    async fn parked_after_brief_put() -> String {
        let mut run = brief_pass_run();
        run.seed_store_tokens().await.unwrap();
        let step = run.focus_def.as_ref().unwrap().steps[0].clone();
        let op = step.store_op.clone().unwrap();
        run.execute_store_writer(&step, &op).await.unwrap();
        assert_eq!(
            run.store_vars.get("brief_state").map(String::as_str),
            Some("stored")
        );
        crate::persistence::output_store::test_seed_focus_run(
            &run.user_id,
            &run.persona_id,
            CRISIS_TEST_KEY_HEX,
            run.focus_run_id.as_deref().unwrap(),
            &run.focus_id,
        )
        .await
        .unwrap();
        let id = run
            .write_checkpoint_for("reply", CheckpointPark::AwaitingUser, Utc::now())
            .await
            .unwrap();
        let mut conn = outputs(&run).await;
        sqlx::query_scalar("SELECT extra_metadata FROM focus_run_snapshots WHERE id = ?")
            .bind(&id)
            .fetch_one(&mut conn)
            .await
            .unwrap()
    }

    /// G1-1: a status word a store writer published (brief_state = stored) is not an
    /// id and has no store to verify against. It must not refuse the resume as "saved
    /// chat state changed", and the resumed run gets it back.
    #[tokio::test]
    async fn a_run_parked_after_brief_put_passes_the_resume_check() {
        with_temp_data_root(async {
            let extra = parked_after_brief_put().await;
            let mut resumed = brief_pass_run();
            resumed
                .check_resume_pin(Some(&extra))
                .await
                .expect("a status word does not refuse the resume");
            assert_eq!(
                resumed.store_vars.get("brief_state").map(String::as_str),
                Some("stored")
            );

            // Not verified, but not anything either: a word brief_put never publishes,
            // or one under a variable no status row publishes, refuses the resume.
            for bad in [
                extra.replace("\"stored\"", "\"anything\""),
                extra.replace("\"brief_state\"", "\"locked_intent\""),
            ] {
                assert_ne!(bad, extra);
                let mut refused = brief_pass_run();
                let err = refused.check_resume_pin(Some(&bad)).await.unwrap_err();
                assert!(matches!(err, LifecycleError::ResumeStoreChanged), "{err:?}");
                assert!(refused.store_vars.is_empty());
            }
        })
        .await;
    }

    /// G1-1: the resumed pass takes the path the parked pass was on. The reply runs
    /// (the brief was stored this pass) and the retry does not, although the brief the
    /// pass itself stored is now in the store: guards see the chat as it was at pass
    /// start.
    #[tokio::test]
    async fn a_run_parked_after_brief_put_resumes_on_the_reply() {
        with_temp_data_root(async {
            let extra = parked_after_brief_put().await;
            let mut resumed = brief_pass_run();
            resumed.check_resume_pin(Some(&extra)).await.unwrap();
            resumed.current_step = 1;
            assert!(resumed.execute().await.unwrap().is_none());
            let mut conn = outputs(&resumed).await;
            let intent = crate::persistence::session_store::get_session_variable(
                &mut conn,
                G1_CHAT,
                "f",
                "locked_intent",
            )
            .await
            .unwrap()
            .map(|v| v.value);
            assert_eq!(intent.as_deref(), Some("replied"), "the reply ran");
            let retry = crate::persistence::pass_artifact_store::get_artifact(
                &mut conn,
                G1_CHAT,
                "f",
                crate::persistence::pass_artifact_store::ArtifactKind::VoiceGuidance,
            )
            .await
            .unwrap();
            assert!(retry.is_none(), "the retry did not run");
        })
        .await;
    }

    // -- items.id=924: the device-seed pin ---------------------------------------

    /// A run of chat PIN_CHAT whose one step reads {device_library_brief}.
    fn device_pin_run() -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
        let mut reads = single_tier3_step_focus_def().steps[0].clone();
        reads.action_id = "reads".to_owned();
        reads.routing_tier = ExternalAccess::LocalOnly;
        reads.external_access_override = None;
        reads.requires_user_handoff = false;
        reads.prompt_template = "Devices: {device_library_brief}".to_owned();
        writer_run(vec![reads], Some(PIN_CHAT), &[])
    }

    async fn personal(
        run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
    ) -> sqlx::SqliteConnection {
        crate::persistence::personal_store::open_personal_db(
            &run.user_id,
            &run.persona_id,
            CRISIS_TEST_KEY_HEX,
        )
        .await
        .unwrap()
    }

    async fn add_device(
        run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
        name: &str,
        serial: &str,
    ) -> String {
        let mut conn = personal(run).await;
        let id = crate::persistence::owned_entity_store::create_subject(
            &mut conn,
            &run.focus_id,
            &run.persona_id,
            name,
            None,
            &format!("k:{name}"),
        )
        .await
        .unwrap();
        crate::persistence::owned_entity_store::put_owned_fact(
            &mut conn,
            &run.focus_id,
            &run.persona_id,
            &id,
            "serial_number",
            serial,
        )
        .await
        .unwrap();
        id
    }

    /// Seed a pass of `run` as execute() does, checkpoint it, and return the metadata.
    async fn device_checkpoint(
        run: &mut FocusRun<crate::conductor::privacy::logger::TestLogger>,
    ) -> String {
        run.seed_store_tokens().await.unwrap();
        pinned_checkpoint(run).await
    }

    /// items.id=924: a checkpoint whose pass seeded a device pins its fingerprint (a
    /// hash, never a value). A resume on the same devices passes; a serial edited, a
    /// device renamed, or a device added while the run waited refuses it
    /// (ResumeStoreChanged).
    #[tokio::test]
    async fn a_resume_is_refused_when_a_seeded_device_changed_while_parked() {
        with_temp_data_root(async {
            let mut run = device_pin_run();
            let laptop = add_device(&run, "Study laptop", "PF2ABC3D").await;
            let extra = device_checkpoint(&mut run).await;
            assert!(
                !extra.contains("PF2ABC3D") && !extra.contains("Study"),
                "{extra}"
            );
            let pinned = crate::conductor::resume_pin::parse(Some(&extra)).unwrap();
            assert_eq!(
                pinned.device_seed,
                run.store_tokens.device_seed.fingerprint(),
                "the pass's own seed"
            );
            assert!(pinned.device_seed.is_some());

            // Unchanged: resumes.
            device_pin_run()
                .check_resume_pin(Some(&extra))
                .await
                .expect("unchanged devices resume");

            // Edited: refused.
            let mut conn = personal(&run).await;
            crate::persistence::owned_entity_store::put_owned_fact(
                &mut conn,
                &run.focus_id,
                &run.persona_id,
                &laptop,
                "serial_number",
                "PF2ZZZ9Z",
            )
            .await
            .unwrap();
            let err = device_pin_run()
                .check_resume_pin(Some(&extra))
                .await
                .unwrap_err();
            assert!(matches!(err, LifecycleError::ResumeStoreChanged), "{err:?}");

            // Renamed (the serial put back): refused.
            crate::persistence::owned_entity_store::put_owned_fact(
                &mut conn,
                &run.focus_id,
                &run.persona_id,
                &laptop,
                "serial_number",
                "PF2ABC3D",
            )
            .await
            .unwrap();
            device_pin_run()
                .check_resume_pin(Some(&extra))
                .await
                .expect("the serial put back resumes");
            crate::persistence::owned_entity_store::rename_owned(
                &mut conn,
                &run.focus_id,
                &laptop,
                "Old laptop",
            )
            .await
            .unwrap();
            drop(conn);
            let err = device_pin_run()
                .check_resume_pin(Some(&extra))
                .await
                .unwrap_err();
            assert!(matches!(err, LifecycleError::ResumeStoreChanged), "{err:?}");
        })
        .await;
        with_temp_data_root(async {
            let mut run = device_pin_run();
            add_device(&run, "Study laptop", "PF2ABC3D").await;
            let extra = device_checkpoint(&mut run).await;
            add_device(&run, "Router", "4XF1234567890").await;
            let err = device_pin_run()
                .check_resume_pin(Some(&extra))
                .await
                .unwrap_err();
            assert!(
                matches!(err, LifecycleError::ResumeStoreChanged),
                "added: {err:?}"
            );
        })
        .await;
    }

    /// G2-3: a store that cannot be read for the moment (another connection holds its
    /// write lock) is not a change. The resume fails without the "saved chat state
    /// changed" refusal, so the run is not cancelled, and the same resume passes once
    /// the lock is gone.
    #[tokio::test]
    async fn a_locked_store_does_not_refuse_a_resume_as_changed() {
        with_temp_data_root(async {
            let mut run = device_pin_run();
            add_device(&run, "Study laptop", "PF2ABC3D").await;
            let extra = device_checkpoint(&mut run).await;
            assert!(crate::conductor::resume_pin::parse(Some(&extra))
                .unwrap()
                .device_seed
                .is_some());

            let mut writer = personal(&run).await;
            sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut writer)
                .await
                .unwrap();
            // Efficiency 1 Fix A: an open of a file this process already migrated takes
            // no lock and would pass; forget it so the open meets the lock, as the first
            // open of personal.db after a restart does.
            crate::persistence::migrations::forget_migrated_for_test(
                &crate::persistence::migrations::get_data_root()
                    .join("users")
                    .join(&run.user_id)
                    .join("personas")
                    .join(&run.persona_id)
                    .join("personal.db"),
            );
            let err = device_pin_run()
                .check_resume_pin(Some(&extra))
                .await
                .unwrap_err();
            assert!(
                !matches!(err, LifecycleError::ResumeStoreChanged),
                "a lock is not a change: {err:?}"
            );
            sqlx::query("ROLLBACK").execute(&mut writer).await.unwrap();
            drop(writer);

            device_pin_run()
                .check_resume_pin(Some(&extra))
                .await
                .expect("the same resume passes once the lock is gone");
        })
        .await;
    }

    /// items.id=924: a pass that seeded no device (its Focus has none, or no step names a
    /// device name) writes no device_seed entry and resumes unchanged; so does a snapshot
    /// from before items.id=924, which has none.
    #[tokio::test]
    async fn a_pass_that_seeded_no_device_pins_none_and_resumes_unchanged() {
        with_temp_data_root(async {
            let mut run = device_pin_run();
            let extra = device_checkpoint(&mut run).await;
            assert!(!extra.contains("device_seed"), "{extra}");
            assert_eq!(
                crate::conductor::resume_pin::parse(Some(&extra))
                    .unwrap()
                    .device_seed,
                None
            );
            // A device added after that checkpoint does not refuse it: nothing was pinned.
            add_device(&run, "Study laptop", "PF2ABC3D").await;
            device_pin_run()
                .check_resume_pin(Some(&extra))
                .await
                .expect("no entry, no device check");

            let mut plain = pin_run();
            put_intent(&plain, "billing").await;
            let extra = device_checkpoint(&mut plain).await;
            assert!(!extra.contains("device_seed"), "{extra}");
            pin_run()
                .check_resume_pin(Some(&extra))
                .await
                .expect("a Focus with no device name");
        })
        .await;
    }

    /// items.id=888 stage 5: fail closed on everything the check cannot read: a store
    /// unreadable at checkpoint time, metadata that does not parse, a pin with no chat
    /// to read it from. Nothing pinned ('{}', every older snapshot) passes.
    #[tokio::test]
    async fn the_resume_pin_fails_closed_on_what_it_cannot_read() {
        with_temp_data_root(async {
            let mut run = pin_run();
            for bad in [r#"{"seed_versions_unreadable": true}"#, "not json"] {
                let err = run.check_resume_pin(Some(bad)).await.unwrap_err();
                assert!(matches!(err, LifecycleError::ResumeStoreChanged), "{bad}");
            }
            run.check_resume_pin(Some("{}"))
                .await
                .expect("nothing pinned");
            run.check_resume_pin(None).await.expect("nothing pinned");
            let mut no_chat = pin_run();
            no_chat.context_key = None;
            let err = no_chat
                .check_resume_pin(Some(r#"{"seed_versions": {"locked_intent": 1}}"#))
                .await
                .unwrap_err();
            assert!(matches!(err, LifecycleError::ResumeStoreChanged));
        })
        .await;
    }

    /// items.id=888 stage 5 (Chat-PM's condition): a published hand-off draft handle (the
    /// handoff_ingest row's draft_ref) is verified on resume like every other published id.
    /// A handle that resolves among THIS Focus's replies passes and comes back; one whose
    /// reply is gone, or one minted for another Focus's reply, refuses the resume with
    /// ResumeStoreChanged and restores nothing.
    #[tokio::test]
    async fn a_published_draft_handle_is_verified_on_resume() {
        with_temp_data_root(async {
            let ingest_run = || {
                writer_run(
                    vec![writer_step(
                        "ingest",
                        "handoff_ingest",
                        Some("draft_ref"),
                        serde_json::Value::Null,
                        Some(("handoff_pending", "present", None)),
                    )],
                    Some(PIN_CHAT),
                    &[],
                )
            };
            let probe = ingest_run();
            let (u, p) = (probe.user_id.clone(), probe.persona_id.clone());
            let ours = crate::persistence::handoff_draft_store::store_draft(
                &u,
                &p,
                CRISIS_TEST_KEY_HEX,
                &probe.focus_id,
                "the pasted reply",
            )
            .await
            .unwrap();
            let theirs = crate::persistence::handoff_draft_store::store_draft(
                &u,
                &p,
                CRISIS_TEST_KEY_HEX,
                "another-focus",
                "another Focus's reply",
            )
            .await
            .unwrap();
            let pin = |handle: &str| format!(r#"{{"published": {{"draft_ref": "{handle}"}}}}"#);
            let ours_handle = crate::persistence::handles::draft_handle(&probe.focus_id, &ours);

            let mut good = ingest_run();
            good.check_resume_pin(Some(&pin(&ours_handle)))
                .await
                .expect("this Focus's reply verifies");
            assert_eq!(
                good.store_vars.get("draft_ref").map(String::as_str),
                Some(ours_handle.as_str())
            );

            let gone = crate::persistence::handles::draft_handle(
                &probe.focus_id,
                &uuid::Uuid::new_v4().to_string(),
            );
            let foreign = crate::persistence::handles::draft_handle("another-focus", &theirs);
            for (label, handle) in [
                ("a reply that is gone", gone),
                ("another Focus's reply", foreign),
            ] {
                let mut run = ingest_run();
                let err = run.check_resume_pin(Some(&pin(&handle))).await.unwrap_err();
                assert!(
                    matches!(err, LifecycleError::ResumeStoreChanged),
                    "{label}: {err:?}"
                );
                assert!(run.store_vars.is_empty(), "{label}");
            }
        })
        .await;
    }

    /// items.id=888 stage 5: the shared cancel helper stops a run refused on its pin with
    /// the plain message.
    #[tokio::test]
    async fn a_run_refused_on_its_pin_is_cancelled_with_a_plain_message() {
        with_resume_root("pin-user-1", "pin-persona-1", |_pool| async move {
            let (u, p) = ("pin-user-1", "pin-persona-1");
            let run_id = seed_paused_chat_run(u, p, Some("chat-pin")).await;
            assert!(
                crate::conductor::resume_staleness::cancel_stale_resume(
                    &LifecycleError::ResumeStoreChanged,
                    u,
                    p,
                    RESUME_TEST_KEY_HEX,
                    &run_id,
                    None,
                )
                .await
            );
            let mut conn = open_outputs_db(u, p, RESUME_TEST_KEY_HEX).await.unwrap();
            let reason: Option<String> = sqlx::query_scalar(
                "SELECT json_extract(notes, '$.cancel_reason') FROM focus_runs WHERE id = ?",
            )
            .bind(&run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap();
            assert_eq!(
                reason.as_deref(),
                Some(crate::conductor::resume_pin::SAVED_STATE_CHANGED)
            );
        })
        .await;
    }

    /// items.id=888 stage 5: the wiring. Every checkpoint writes the pin; rehydrate reads
    /// the snapshot's extra_metadata and checks it after the personal-field staleness
    /// check and before it restores the track.
    #[test]
    fn checkpoints_write_the_pin_and_rehydrate_checks_it() {
        let source = include_str!("lifecycle.rs");
        let production = source.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let ck = production
            .split("async fn write_checkpoint_for(")
            .nth(1)
            .unwrap();
        let ck = &ck[..ck.find("\n    }\n").unwrap()];
        assert!(ck.contains("resume_pin::checkpoint_metadata("));
        assert!(ck.contains("extra_metadata"));
        let start = production.find("pub async fn rehydrate_focus_run").unwrap();
        let body = &production[start..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("extra_metadata"));
        let stale = body
            .find("return Err(LifecycleError::ResumeStale(reason));")
            .unwrap();
        let pin = body.find("run.check_resume_pin(").expect("pin check");
        let restore = body.find("run.task_track = Some(task_track);").unwrap();
        assert!(stale < pin && pin < restore);
    }

    /// items.id=888 stage 5: re-entry with writer rows. A writer row records nothing on
    /// the track, so it is not a re-entry target (step_not_found, nothing written); a
    /// re-entry BEFORE a writer row runs that writer again on the way forward, and its
    /// write goes through the store as a new version. (A writer that writes the same text
    /// for the same run is an idempotent replay, so the test changes the stored text first:
    /// the writer puts its own text back, which only a re-run can do.)
    #[tokio::test]
    async fn reentry_with_writer_rows() {
        with_temp_data_root(async {
            let base = guarded_hand_built_def();
            let mut def = base.clone();
            def.steps = vec![
                base.steps[0].clone(), // check_a: quality_verdict
                writer_step(
                    "keep",
                    "artifact_put",
                    Some("content_brief"),
                    serde_json::json!({"value": "quality_verdict"}),
                    None,
                ),
                base.steps[2].clone(), // check_b (guard: quality_verdict present)
            ];
            let order: Vec<String> = def.steps.iter().map(|s| s.action_id.clone()).collect();
            let mut run = tier3_ready_run(false);
            run.focus_def = Some(def);
            run.context_key = Some("chat-reenter".to_owned());
            run.task_track
                .as_mut()
                .unwrap()
                .add_step(draft_step("the assessed draft"));
            let focus_run_id = run.focus_run_id.clone().unwrap();
            crate::persistence::output_store::test_seed_focus_run(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                &focus_run_id,
                &run.focus_id,
            )
            .await
            .unwrap();
            run.execute().await.unwrap();
            assert_eq!(ran_ids(&run), ["draft_writing", "check_a", "check_b"]);
            let version = |run: &FocusRun<crate::conductor::privacy::logger::TestLogger>| {
                let (u, p, f) = (
                    run.user_id.clone(),
                    run.persona_id.clone(),
                    run.focus_id.clone(),
                );
                async move {
                    let mut conn = open_outputs_db(&u, &p, CRISIS_TEST_KEY_HEX).await.unwrap();
                    crate::persistence::pass_artifact_store::get_artifact(
                        &mut conn,
                        "chat-reenter",
                        &f,
                        crate::persistence::pass_artifact_store::ArtifactKind::ContentBrief,
                    )
                    .await
                    .unwrap()
                    .map(|a| a.version)
                }
            };
            assert_eq!(version(&run).await, Some(1));
            let mut conn = outputs(&run).await;
            sqlx::query(
                "UPDATE pass_artifacts SET content = 'changed meanwhile', version = 2
                 WHERE context_key = 'chat-reenter'",
            )
            .execute(&mut conn)
            .await
            .unwrap();
            sqlx::query("UPDATE focus_runs SET status = 'awaiting_feedback' WHERE id = ?")
                .bind(&focus_run_id)
                .execute(&mut conn)
                .await
                .unwrap();
            drop(conn);
            run.adopt_resume_basis_for_test().await;

            // The writer row is not a target: refused before the claim, nothing written.
            let err = run.reenter_step(&order, "keep").await.unwrap_err();
            assert!(
                matches!(err, LifecycleError::Reentry(ReentryError::StepNotFound(_))),
                "{err:?}"
            );
            assert_eq!(run_state(&run).await.status, "awaiting_feedback");

            // Re-entry at check_a: the writer runs again on the way forward.
            run.reenter_step(&order, "check_a")
                .await
                .expect("re-entry at check_a");
            assert_eq!(run.current_step, 0);
            run.execute().await.unwrap();
            assert_eq!(ran_ids(&run), ["draft_writing", "check_a", "check_b"]);
            assert_eq!(version(&run).await, Some(3), "the writer ran again");
            let mut conn = outputs(&run).await;
            let text: String = sqlx::query_scalar(
                "SELECT content FROM pass_artifacts WHERE context_key = 'chat-reenter'",
            )
            .fetch_one(&mut conn)
            .await
            .unwrap();
            assert_ne!(text, "changed meanwhile");
        })
        .await;
    }

    /// A run that belongs to no chat cannot write: it fails closed.
    #[tokio::test]
    async fn a_run_with_no_chat_fails_closed_at_a_store_writer() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![writer_step(
                    "lock",
                    "session_put",
                    Some("locked_intent"),
                    serde_json::json!({"value": "intent_out"}),
                    None,
                )],
                None,
                &[("intent_out", "billing")],
            );
            let err = run.execute().await.unwrap_err();
            assert!(
                matches!(
                    err,
                    LifecycleError::StoreWrite(
                        crate::conductor::store_writer::StoreWriteError::NoContextKey
                    )
                ),
                "{err:?}"
            );
        })
        .await;
    }

    /// An id one writer publishes is an argument and a guard variable for a later
    /// writer in the same pass, and the case carries the running Focus.
    #[tokio::test]
    async fn a_published_id_reaches_a_later_writer_and_guard_in_the_same_pass() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![
                    // items.id=891: the device is an entity this Focus owns, made by
                    // an entity_find_or_create row whose published id the case names.
                    writer_step(
                        "ent",
                        "entity_find_or_create",
                        Some("ent_out"),
                        serde_json::json!({"label": "label_out"}),
                        None,
                    ),
                    writer_step(
                        "open",
                        "case_open",
                        Some("new_case"),
                        serde_json::json!({"entity": "ent_out", "label": "label_out"}),
                        None,
                    ),
                    writer_step(
                        "log",
                        "strategy_append",
                        None,
                        serde_json::json!({"case": "new_case", "strategy": "s_out", "outcome": "o_out"}),
                        Some(("new_case", "present", None)),
                    ),
                ],
                Some("chat-sp"),
                &[
                    ("label_out", "Router"),
                    ("s_out", "restart it"),
                    ("o_out", "no change"),
                ],
            );
            assert!(run.execute().await.unwrap().is_none());
            let run_id = run.focus_run_id.clone().unwrap();
            let case_id = format!("{run_id}:open");
            assert_eq!(run.store_vars.get("new_case"), Some(&case_id));
            let mut conn = outputs(&run).await;
            let case = crate::persistence::case_store::get_case(&mut conn, &case_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(case.focus_id, "f");
            // The case's primary subject is the entity the first row published.
            let entity_id = run.store_vars.get("ent_out").expect("entity id").clone();
            assert_eq!(case.primary_entity_id.as_deref(), Some(entity_id.as_str()));
            let mut personal = crate::persistence::personal_store::open_personal_db(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
            )
            .await
            .unwrap();
            let owner: Option<String> =
                sqlx::query_scalar("SELECT owner_focus FROM entities WHERE id = ?")
                    .bind(&entity_id)
                    .fetch_one(&mut personal)
                    .await
                    .unwrap();
            assert_eq!(owner.as_deref(), Some("f"), "the device is owned by the running Focus");
            let strategies =
                crate::persistence::case_store::list_case_strategies(&mut conn, &case_id)
                    .await
                    .unwrap();
            assert_eq!(strategies.len(), 1);
            assert_eq!(strategies[0].rung_at, Some(1));
            // The published id is not on the track, so it cannot reach {previous_output}.
            assert!(!ran_ids(&run)
                .iter()
                .any(|a| a == "ent" || a == "open" || a == "log"));
        })
        .await;
    }

    /// items.id=895: an artifact_put row stores a step's output under an artifact
    /// name, and a LATER pass reads it as a bound name: a guard on the name is
    /// false in the pass that has not seen it yet (absent), true in the next, and
    /// the stored text never reaches the track, the ledger or the emitted events.
    #[tokio::test]
    async fn an_artifact_written_in_one_pass_is_a_bound_name_in_the_next() {
        with_temp_data_root(async {
            let put = |id: &str| {
                writer_step(
                    id,
                    "artifact_put",
                    Some("content_brief"),
                    serde_json::json!({"value": "brief_out"}),
                    None,
                )
            };
            // A row that only runs once the brief exists (the seed is read at pass
            // start, so it is absent for the pass that writes it).
            let marker = writer_step(
                "mark",
                "session_put",
                Some("locked_intent"),
                serde_json::json!({"value": "intent_out"}),
                Some(("content_brief", "present", None)),
            );
            let mut first = writer_run(
                vec![marker.clone(), put("store")],
                Some("chat-art"),
                &[("brief_out", "ZX9-BRIEF-TEXT"), ("intent_out", "drafting")],
            );
            assert!(first.execute().await.unwrap().is_none());
            let mut conn = outputs(&first).await;
            let art = crate::persistence::pass_artifact_store::get_artifact(
                &mut conn,
                "chat-art",
                "f",
                crate::persistence::pass_artifact_store::ArtifactKind::ContentBrief,
            )
            .await
            .unwrap()
            .expect("artifact_put wrote through the typed store");
            assert_eq!(art.content, "ZX9-BRIEF-TEXT");
            assert_eq!(art.written_by_run, first.focus_run_id.clone().unwrap());
            assert!(
                crate::persistence::session_store::get_session_variable(
                    &mut conn,
                    "chat-art",
                    "f",
                    "locked_intent"
                )
                .await
                .unwrap()
                .is_none(),
                "the guard on an absent artifact was false in the writing pass"
            );
            // The writer recorded nothing: only the two seeded values are on the track.
            assert_eq!(ran_ids(&first), ["seed0", "seed1"]);
            assert!(first.emitted_for_test.lock().unwrap().is_empty());
            let ledger: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM focus_run_steps")
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(ledger, 0);

            // The next pass of the same chat sees the artifact as a bound name.
            let mut second = writer_run(
                vec![marker],
                Some("chat-art"),
                &[("intent_out", "drafting")],
            );
            assert!(second.execute().await.unwrap().is_none());
            let intent = crate::persistence::session_store::get_session_variable(
                &mut conn,
                "chat-art",
                "f",
                "locked_intent",
            )
            .await
            .unwrap()
            .expect("the guard on the artifact was true in the next pass");
            assert_eq!(intent.value, "drafting");
            assert_eq!(
                second
                    .store_tokens
                    .seeds
                    .get("content_brief")
                    .map(String::as_str),
                Some("ZX9-BRIEF-TEXT")
            );
            // Another chat never sees it.
            let mut other = writer_run(
                vec![writer_step(
                    "mark",
                    "session_put",
                    Some("locked_intent"),
                    serde_json::json!({"value": "intent_out"}),
                    Some(("content_brief", "present", None)),
                )],
                Some("chat-other"),
                &[("intent_out", "drafting")],
            );
            assert!(other.execute().await.unwrap().is_none());
            assert!(other.store_tokens.seeds.is_empty());
        })
        .await;
    }

    /// A session-bound name is seeded because a writer names it as an argument
    /// (seeding.required_names), and reaches the writer.
    #[tokio::test]
    async fn a_seeded_session_name_reaches_a_writer_as_an_argument() {
        with_temp_data_root(async {
            let mut run = writer_run(
                vec![writer_step(
                    "advance",
                    "case_update",
                    None,
                    serde_json::json!({"case": "active_case_id", "outcome": "o_out"}),
                    Some(("active_case_id", "present", None)),
                )],
                Some("chat-ss"),
                &[("o_out", "restarted the router")],
            );
            // Plant the case and the active_case_id through the typed store.
            let run_id = run.focus_run_id.clone().unwrap();
            let mut conn = outputs(&run).await;
            crate::persistence::case_store::open_case(
                &mut conn,
                &crate::persistence::case_store::NewCase {
                    case_id: "case-seeded",
                    focus_id: "f",
                    context_key: "chat-ss",
                    primary_entity_id: "ent-router",
                    subject_label: "Router",
                    symptoms: "",
                    opened_by_run: &run_id,
                },
            )
            .await
            .unwrap();
            crate::persistence::session_store::put_session_variable(
                &mut conn,
                &crate::persistence::session_store::SessionWrite {
                    context_key: "chat-ss",
                    focus_id: "f",
                    name: "active_case_id",
                    value: "case-seeded",
                    written_by_run: &run_id,
                    expected_version: None,
                },
            )
            .await
            .unwrap();
            drop(conn);

            assert!(run.execute().await.unwrap().is_none());
            let mut conn = outputs(&run).await;
            let case = crate::persistence::case_store::get_case(&mut conn, "case-seeded")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(case.outcome.as_deref(), Some("restarted the router"));
        })
        .await;
    }

    // -------------------------------------------------------------------------
    // items.id=920: the collection-consent gate over real shared.db and
    // encrypted outputs.db files (decisions.id=944). The writers themselves are
    // covered in store_op_tests.rs.
    // -------------------------------------------------------------------------

    /// A real shared.db pool holding the Persona anchor and a focus_settings row
    /// for ("p", "f"), the ids tier3_ready_run uses. Call inside
    /// with_temp_data_root.
    async fn consent_pool() -> sqlx::SqlitePool {
        use crate::persistence::focus_settings_store as fs;
        let pool = block_load_pool().await;
        crate::test_support::insert_persona_anchor(&pool, "p").await;
        fs::create_focus_settings(
            &pool,
            "p",
            "f",
            "bidirectional",
            "shared",
            2,
            ExternalAccess::LocalOnly,
            "open",
            None,
        )
        .await
        .unwrap();
        pool
    }

    async fn set_consent(
        pool: &sqlx::SqlitePool,
        c: crate::persistence::focus_settings_store::CollectionConsent,
        version: i64,
    ) {
        crate::persistence::focus_settings_store::set_collection_consent(
            pool, "p", "f", c, version,
        )
        .await
        .unwrap();
    }

    fn put_step(id: &str, value_var: &str) -> ActionDefinition {
        writer_step(
            id,
            "session_put",
            Some("locked_intent"),
            serde_json::json!({"value": value_var}),
            None,
        )
    }

    async fn locked_intent(
        run: &FocusRun<crate::conductor::privacy::logger::TestLogger>,
    ) -> Option<String> {
        let mut conn = outputs(run).await;
        crate::persistence::session_store::get_session_variable(
            &mut conn,
            "chat-consent",
            "f",
            "locked_intent",
        )
        .await
        .unwrap()
        .map(|v| v.value)
    }

    /// A focus_level run on a real pool.
    fn focus_level_writer_run(
        pool: &sqlx::SqlitePool,
        steps: Vec<ActionDefinition>,
    ) -> FocusRun<crate::conductor::privacy::logger::TestLogger> {
        let mut run = writer_run(
            steps,
            Some("chat-consent"),
            &[("v1", "billing"), ("v2", "network")],
        );
        run.pool = pool.clone();
        run.focus_def.as_mut().unwrap().collection_posture = CollectionPosture::FocusLevel;
        run
    }

    /// The state is read FRESH before EACH op: the same pass, the same run, and a
    /// flip between two writer ops. A grant lets the first write, a withdrawal
    /// before the second refuses it, and a re-grant lets a third through.
    #[tokio::test]
    async fn the_gate_re_reads_consent_before_each_writer_op() {
        use crate::persistence::focus_settings_store::{
            current_text_version as cv, CollectionConsent,
        };
        with_temp_data_root(async {
            let pool = consent_pool().await;
            set_consent(&pool, CollectionConsent::Granted, cv()).await;
            let mut run = focus_level_writer_run(&pool, vec![]);
            let first = put_step("one", "v1");
            let second = put_step("two", "v2");
            let third = put_step("three", "v1");
            let op_of = |s: &ActionDefinition| s.store_op.clone().unwrap();

            run.execute_store_writer(&first, &op_of(&first))
                .await
                .unwrap();
            assert_eq!(locked_intent(&run).await.as_deref(), Some("billing"));

            // Withdrawn between the two ops of the same pass.
            set_consent(&pool, CollectionConsent::Withdrawn, cv()).await;
            run.execute_store_writer(&second, &op_of(&second))
                .await
                .unwrap();
            assert_eq!(
                locked_intent(&run).await.as_deref(),
                Some("billing"),
                "the second op was refused: nothing changed"
            );

            // Granted again, but for an older text: still not a grant.
            set_consent(&pool, CollectionConsent::Granted, cv() + 1).await;
            run.execute_store_writer(&second, &op_of(&second))
                .await
                .unwrap();
            assert_eq!(locked_intent(&run).await.as_deref(), Some("billing"));

            set_consent(&pool, CollectionConsent::Granted, cv()).await;
            run.execute_store_writer(&second, &op_of(&second))
                .await
                .unwrap();
            assert_eq!(locked_intent(&run).await.as_deref(), Some("network"));
            let _ = third;
        })
        .await;
    }

    /// Through execute(): a focus_level Focus without consent finishes its pass,
    /// saves nothing and publishes nothing (declining is not a block), and the
    /// same Focus with the current consent writes.
    #[tokio::test]
    async fn execute_saves_nothing_for_a_focus_level_focus_without_consent() {
        use crate::persistence::focus_settings_store::{
            current_text_version as cv, CollectionConsent,
        };
        with_temp_data_root(async {
            let pool = consent_pool().await;
            let steps = || {
                vec![
                    put_step("lock", "v1"),
                    writer_step(
                        "ent",
                        "entity_find_or_create",
                        Some("ent_out"),
                        serde_json::json!({"label": "v1"}),
                        None,
                    ),
                    writer_step(
                        "open",
                        "case_open",
                        Some("nc"),
                        serde_json::json!({"entity": "ent_out", "label": "v1"}),
                        None,
                    ),
                ]
            };
            let entities_of = |run: &FocusRun<crate::conductor::privacy::logger::TestLogger>| {
                let (u, p) = (run.user_id.clone(), run.persona_id.clone());
                async move {
                    let mut conn = crate::persistence::personal_store::open_personal_db(
                        &u,
                        &p,
                        CRISIS_TEST_KEY_HEX,
                    )
                    .await
                    .unwrap();
                    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM entities")
                        .fetch_one(&mut conn)
                        .await
                        .unwrap()
                }
            };
            // not_asked, declined, withdrawn, and a grant of another text version.
            for (state, version) in [
                (CollectionConsent::NotAsked, 0),
                (CollectionConsent::Declined, cv()),
                (CollectionConsent::Withdrawn, 0),
                (CollectionConsent::Granted, cv() + 1),
            ] {
                set_consent(&pool, state, version).await;
                let mut run = focus_level_writer_run(&pool, steps());
                assert!(
                    run.execute().await.unwrap().is_none(),
                    "{state:?}: the pass completes"
                );
                assert_eq!(locked_intent(&run).await, None, "{state:?}");
                let mut conn = outputs(&run).await;
                let cases: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM case_records")
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
                assert_eq!(cases, 0, "{state:?}");
                assert_eq!(
                    entities_of(&run).await,
                    0,
                    "{state:?}: no device was made either"
                );
                assert!(
                    run.store_vars.is_empty(),
                    "{state:?}: nothing was published"
                );
            }

            set_consent(&pool, CollectionConsent::Granted, cv()).await;
            let mut run = focus_level_writer_run(&pool, steps());
            assert!(run.execute().await.unwrap().is_none());
            assert_eq!(locked_intent(&run).await.as_deref(), Some("billing"));
            assert_eq!(
                run.store_vars.len(),
                2,
                "the entity id and the case id were published"
            );
            assert_eq!(entities_of(&run).await, 1);
        })
        .await;
    }

    /// A refusal opens no store: with no key the outputs.db cannot be opened at
    /// all, yet a gated op without consent is a clean refusal, while an op that
    /// is not gated (the latch) still reaches the open and fails there.
    #[tokio::test]
    async fn a_consent_refusal_opens_no_store() {
        with_temp_data_root(async {
            let pool = consent_pool().await;
            let mut run = focus_level_writer_run(&pool, vec![]);
            run.key_hex = None;
            let step = put_step("one", "v1");
            run.execute_store_writer(&step, step.store_op.as_ref().unwrap())
                .await
                .expect("refused before any open");
            let latch = writer_step("hold", "latch", None, serde_json::Value::Null, None);
            assert!(
                run.execute_store_writer(&latch, latch.store_op.as_ref().unwrap())
                    .await
                    .is_err(),
                "the ungated latch does open the store, and fails on the empty key"
            );
        })
        .await;
    }

    /// A Focus that is not focus_level never consults the gate: it writes with a
    /// not_asked state, with no focus_settings row at all, and on a pool that has
    /// no tables.
    #[tokio::test]
    async fn a_per_field_focus_is_never_gated() {
        with_temp_data_root(async {
            // not_asked row.
            let pool = consent_pool().await;
            let mut run = focus_level_writer_run(&pool, vec![put_step("lock", "v1")]);
            run.focus_def.as_mut().unwrap().collection_posture = CollectionPosture::PerField;
            assert!(run.execute().await.unwrap().is_none());
            assert_eq!(locked_intent(&run).await.as_deref(), Some("billing"));

            // No settings row, a pool with no tables: the gate is not consulted.
            let mut run = writer_run(
                vec![put_step("lock", "v1")],
                Some("chat-consent"),
                &[("v1", "network")],
            );
            assert_eq!(
                run.focus_def.as_ref().unwrap().collection_posture,
                CollectionPosture::PerField,
                "the default posture"
            );
            assert!(run.execute().await.unwrap().is_none());
            assert_eq!(locked_intent(&run).await.as_deref(), Some("network"));
        })
        .await;
    }

    /// An unreadable consent state (no row, a pool that cannot answer) counts as
    /// not granted for a focus_level Focus: the failure direction is not writing.
    #[tokio::test]
    async fn an_unreadable_consent_state_counts_as_not_granted() {
        use crate::persistence::focus_settings_store::{
            current_text_version as cv, CollectionConsent,
        };
        with_temp_data_root(async {
            let pool = consent_pool().await;
            set_consent(&pool, CollectionConsent::Granted, cv()).await;
            // A Focus id with no focus_settings row.
            let mut run = focus_level_writer_run(&pool, vec![]);
            run.focus_id = "no-such-focus".to_owned();
            assert_eq!(run.current_collection().await, Collection::NotGranted);
            // A pool with no tables.
            let mut run = focus_level_writer_run(&dummy_pool(), vec![]);
            assert_eq!(run.current_collection().await, Collection::NotGranted);
            // A run whose definition is missing.
            run.focus_def = None;
            assert_eq!(run.current_collection().await, Collection::NotGranted);
            // And the granted case reads as granted.
            let run = focus_level_writer_run(&pool, vec![]);
            assert_eq!(run.current_collection().await, Collection::Granted);
        })
        .await;
    }

    /// The chat window is not persisted for a focus_level Focus without the current
    /// consent (at insert, and cleared at the next status write if consent was
    /// withdrawn meanwhile), and an unreadable state fails to not writing. A
    /// granted focus_level Focus and a per_field Focus keep it as before.
    #[tokio::test]
    async fn user_input_is_not_kept_for_a_focus_level_focus_without_consent() {
        use crate::persistence::focus_settings_store::{
            current_text_version as cv, CollectionConsent,
        };
        with_temp_data_root(async {
            let pool = consent_pool().await;
            let focus_level_run = |pool: &sqlx::SqlitePool| {
                let mut run = run_with_input();
                run.pool = pool.clone();
                run.focus_def.as_mut().unwrap().collection_posture = CollectionPosture::FocusLevel;
                run
            };

            // Not asked: not stored at insert, nor at a later status.
            let run = focus_level_run(&pool);
            run.write_focus_run_record("initializing").await.unwrap();
            assert_eq!(stored_user_input(&run).await, None);
            run.write_focus_run_record("awaiting_user").await.unwrap();
            assert_eq!(stored_user_input(&run).await, None);

            // Granted: kept while the run can resume.
            set_consent(&pool, CollectionConsent::Granted, cv()).await;
            let run = focus_level_run(&pool);
            run.write_focus_run_record("initializing").await.unwrap();
            assert_eq!(stored_user_input(&run).await.as_deref(), Some(WINDOW));
            // Withdrawn meanwhile: cleared at the next status write.
            set_consent(&pool, CollectionConsent::Withdrawn, cv()).await;
            run.write_focus_run_record("awaiting_user").await.unwrap();
            assert_eq!(stored_user_input(&run).await, None);

            // A grant of an older text does not keep it.
            set_consent(&pool, CollectionConsent::Granted, cv() + 1).await;
            let run = focus_level_run(&pool);
            run.write_focus_run_record("awaiting_user").await.unwrap();
            assert_eq!(stored_user_input(&run).await, None);

            // Unreadable state: a pool with no tables fails to not writing.
            let run = focus_level_run(&dummy_pool());
            run.write_focus_run_record("awaiting_user").await.unwrap();
            assert_eq!(stored_user_input(&run).await, None);

            // A per_field Focus keeps it whatever the consent row says.
            set_consent(&pool, CollectionConsent::Declined, cv()).await;
            let mut run = focus_level_run(&pool);
            run.focus_def.as_mut().unwrap().collection_posture = CollectionPosture::PerField;
            run.write_focus_run_record("awaiting_user").await.unwrap();
            assert_eq!(stored_user_input(&run).await.as_deref(), Some(WINDOW));
        })
        .await;
    }

    /// The loader carries the posture: a `focuses` row's column, and the YAML key,
    /// default per_field and never "not required".
    #[tokio::test]
    async fn the_loader_carries_collection_posture_and_defaults_to_per_field() {
        with_temp_data_root(async {
            let pool = block_load_pool().await;
            seed_block_focus(&pool, "posture-default", "cb-06", &good_cb06_json()).await;
            seed_plain_step(
                &pool,
                "posture-default",
                "tier2_step",
                -1,
                serde_json::json!({"routing_tier": 2, "prompt_template": "x"}),
            )
            .await;
            // A row that does not name it is per_field.
            let def = load_focus_definition_from_db(&pool, "posture-default")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(def.collection_posture, CollectionPosture::PerField);

            sqlx::query("UPDATE focuses SET collection_posture = 'focus_level' WHERE focus_id = ?")
                .bind("posture-default")
                .execute(&pool)
                .await
                .unwrap();
            let def = load_focus_definition_from_db(&pool, "posture-default")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(def.collection_posture, CollectionPosture::FocusLevel);
        })
        .await;

        // YAML.
        let parse = |extra: &str| parse_focus_text(&format!("id: x\n{extra}"));
        assert_eq!(
            parse("").unwrap().collection_posture,
            CollectionPosture::PerField
        );
        assert_eq!(
            parse("collection_posture: focus_level\n")
                .unwrap()
                .collection_posture,
            CollectionPosture::FocusLevel
        );
        assert_eq!(
            parse("collection_posture: per_field\n")
                .unwrap()
                .collection_posture,
            CollectionPosture::PerField
        );
        assert!(parse("collection_posture: not_required\n").is_err());
    }

    // -------------------------------------------------------------------------
    // items.id=894 B0: focus_runs.user_input is written with the row and cleared
    // when the run can no longer resume.
    // -------------------------------------------------------------------------

    const WINDOW: &str = "User: hi\nAssistant: hello there\nUser: write me a letter\n";

    /// The user-turns-only copy run_with_input() gives its run (items.id=883).
    const EXTERNAL: &str = "User: hi\nUser: write me a letter\n";

    /// focus_runs.user_input of the run. items.id=883: this ALSO asserts that
    /// focus_runs.external_input is in exactly the same state (EXTERNAL where the window
    /// is kept, NULL where it is cleared), so every clear site and every keep rule the
    /// tests below drive is checked for both columns.
    async fn stored_user_input(run: &FocusRun) -> Option<String> {
        let (user_input, external): (Option<String>, Option<String>) = stored_pair(run).await;
        assert_eq!(
            external.is_some(),
            user_input.is_some(),
            "external_input must be kept and cleared exactly as user_input is: \
             user_input={user_input:?} external_input={external:?}"
        );
        if let Some(e) = &external {
            assert_eq!(
                e, EXTERNAL,
                "the stored copy is the run's own, not the window"
            );
        }
        user_input
    }

    async fn stored_pair(run: &FocusRun) -> (Option<String>, Option<String>) {
        let mut conn = open_outputs_db(&run.user_id, &run.persona_id, CRISIS_TEST_KEY_HEX)
            .await
            .expect("open_outputs_db");
        sqlx::query_as("SELECT user_input, external_input FROM focus_runs WHERE id = ?")
            .bind(run.focus_run_id.as_deref().unwrap())
            .fetch_one(&mut conn)
            .await
            .expect("the focus_runs row exists")
    }

    fn run_with_input() -> FocusRun {
        let mut run = failure_ready_run(false);
        // A loaded run always has its definition (items.id=920: the collection
        // gate reads the posture from it, and a missing one counts as gated).
        run.focus_def = Some(single_tier3_step_focus_def());
        run.user_input = WINDOW.to_owned();
        run.external_input = EXTERNAL.to_owned();
        run
    }

    #[tokio::test]
    async fn user_input_is_written_at_insert_and_kept_while_the_run_can_still_resume() {
        with_temp_data_root(async {
            let run = run_with_input();
            run.write_focus_run_record("initializing").await.unwrap();
            assert_eq!(stored_user_input(&run).await.as_deref(), Some(WINDOW));
            // Every non-terminal status keeps it, awaiting_user above all.
            // items.id=888 (F8): except awaiting_extract_confirm, removed from this list
            // on purpose. Nothing reads the input of a run parked there (resume_run's
            // branch for it only replays confirmed candidates, it never rehydrates, and
            // reenter_step refuses it), and the confirm screen does not exist
            // (items.id=38), so a copy kept there was only retained chat text. It is
            // pinned NOT kept in the test below.
            for status in [
                "running",
                "awaiting_user",
                "awaiting_schedule",
                "paused",
                "awaiting_feedback",
            ] {
                run.write_focus_run_record(status).await.unwrap();
                assert_eq!(
                    stored_user_input(&run).await.as_deref(),
                    Some(WINDOW),
                    "status {status} must keep user_input"
                );
            }
        })
        .await;
    }

    #[tokio::test]
    async fn user_input_is_null_after_each_terminal_status_through_the_lifecycle_writer() {
        with_temp_data_root(async {
            for terminal in ["complete", "cancelled", "failed"] {
                let run = run_with_input();
                run.write_focus_run_record("running").await.unwrap();
                run.write_focus_run_record("awaiting_user").await.unwrap();
                assert_eq!(stored_user_input(&run).await.as_deref(), Some(WINDOW));
                run.write_focus_run_record(terminal).await.unwrap();
                assert_eq!(
                    stored_user_input(&run).await,
                    None,
                    "{terminal} must clear user_input"
                );
            }
            // A run inserted directly at a terminal status never stores it.
            let run = run_with_input();
            run.write_focus_run_record("failed").await.unwrap();
            assert_eq!(stored_user_input(&run).await, None);
        })
        .await;
    }

    /// items.id=888 (F8): a run parked at awaiting_extract_confirm keeps neither input,
    /// through the lifecycle writer (cleanup's park) or set_focus_run_status. It cannot
    /// resume, so the copy has no reader.
    #[tokio::test]
    async fn no_input_is_kept_at_awaiting_extract_confirm() {
        with_temp_data_root(async {
            let run = run_with_input();
            run.write_focus_run_record("awaiting_feedback")
                .await
                .unwrap();
            assert_eq!(stored_user_input(&run).await.as_deref(), Some(WINDOW));
            run.write_focus_run_record("awaiting_extract_confirm")
                .await
                .unwrap();
            assert_eq!(stored_pair(&run).await, (None, None), "lifecycle writer");

            let run = run_with_input();
            run.write_focus_run_record("awaiting_feedback")
                .await
                .unwrap();
            crate::persistence::output_store::set_focus_run_status(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                run.focus_run_id.as_deref().unwrap(),
                "awaiting_extract_confirm",
            )
            .await
            .unwrap();
            assert_eq!(
                stored_pair(&run).await,
                (None, None),
                "set_focus_run_status"
            );
        })
        .await;
    }

    /// items.id=888 (F8): the extraction pass is OFF until items.id=38 builds the screen
    /// that confirms its candidates. Nothing in the frontend answers the confirm, so a
    /// run that found a candidate parked for good with its candidates. items.id=38 flips
    /// this constant, and this test with it.
    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn the_extraction_pass_is_off_until_the_confirm_screen_exists() {
        assert!(!crate::conductor::extract::EXTRACT_CONFIRM_SCREEN_BUILT);
    }

    /// items.id=888 (F8): while the constant is false execute_and_finish skips the WHOLE
    /// pass: the check comes after output() and before anything the pass does (the
    /// personal.db read of existing field names, the model call, the candidate write,
    /// the park), and the skip completes the run.
    #[test]
    fn execute_and_finish_checks_the_flag_before_any_part_of_the_pass() {
        let source = include_str!("lifecycle.rs");
        let production = source.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let start = production
            .find("async fn execute_and_finish(&mut self)")
            .unwrap();
        let body = &production[start..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let output = body.find("self.output().await?").expect("output()");
        let flag = body
            .find("if !crate::conductor::extract::EXTRACT_CONFIRM_SCREEN_BUILT {")
            .expect("the flag check");
        assert!(output < flag, "the reply is saved first");
        for part in [
            "list_personal_fields",
            "extract_candidates(",
            "persist_candidates(",
            "extract_confirm_request",
            "self.cleanup(\"awaiting_extract_confirm\")",
        ] {
            let at = body.find(part).unwrap_or_else(|| panic!("{part}"));
            assert!(flag < at, "{part} comes after the flag check");
        }
        let skip = &body[flag..];
        let skip = &skip[..skip.find("\n        }\n").unwrap()];
        assert!(skip.contains("self.cleanup(\"complete\").await;"), "{skip}");
        assert!(skip.contains("return Ok(output_result);"), "{skip}");
    }

    /// items.id=914: the posture skip is a SECOND block after the constant's block,
    /// before every part of the pass, and it is posture-only (no consent read).
    #[test]
    fn execute_and_finish_skips_a_focus_level_focus_before_any_part_of_the_pass() {
        let source = include_str!("lifecycle.rs");
        let production = source.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let start = production
            .find("async fn execute_and_finish(&mut self)")
            .unwrap();
        let body = &production[start..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let flag = body
            .find("if !crate::conductor::extract::EXTRACT_CONFIRM_SCREEN_BUILT {")
            .expect("the flag check");
        let posture = body
            .find("if !crate::conductor::extract::extraction_pass_applies(")
            .expect("the posture check");
        assert!(flag < posture, "the constant's block stays first");
        assert!(body.contains("self.focus_def.as_ref().map(|d| d.collection_posture)"));
        for part in [
            "list_personal_fields",
            "extract_candidates(",
            "persist_candidates(",
            "extract_confirm_request",
            "self.cleanup(\"awaiting_extract_confirm\")",
        ] {
            let at = body.find(part).unwrap_or_else(|| panic!("{part}"));
            assert!(posture < at, "{part} comes after the posture check");
        }
        let skip = &body[posture..];
        let skip = &skip[..skip.find("\n        }\n").unwrap()];
        assert!(skip.contains("self.cleanup(\"complete\").await;"), "{skip}");
        assert!(skip.contains("return Ok(output_result);"), "{skip}");
        // Posture only: the decision never consults the consent state.
        let decision = &body[posture..posture + skip.len()];
        assert!(!decision.contains("consent"), "{decision}");
    }

    #[tokio::test]
    async fn the_other_writers_of_a_terminal_status_clear_user_input_too() {
        with_temp_data_root(async {
            // output_store::set_focus_run_status (submit_extract_confirm sets complete).
            for terminal in ["complete", "cancelled", "failed"] {
                let run = run_with_input();
                run.write_focus_run_record("awaiting_user").await.unwrap();
                crate::persistence::output_store::set_focus_run_status(
                    &run.user_id,
                    &run.persona_id,
                    CRISIS_TEST_KEY_HEX,
                    run.focus_run_id.as_deref().unwrap(),
                    terminal,
                )
                .await
                .unwrap();
                assert_eq!(
                    stored_user_input(&run).await,
                    None,
                    "set_focus_run_status {terminal}"
                );
            }
            // A non-terminal status through the same writer keeps it. (items.id=888:
            // awaiting_feedback, not awaiting_extract_confirm as before: that status no
            // longer keeps the input, see no_input_is_kept_at_awaiting_extract_confirm.)
            let run = run_with_input();
            run.write_focus_run_record("awaiting_user").await.unwrap();
            crate::persistence::output_store::set_focus_run_status(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                run.focus_run_id.as_deref().unwrap(),
                "awaiting_feedback",
            )
            .await
            .unwrap();
            assert_eq!(stored_user_input(&run).await.as_deref(), Some(WINDOW));

            // cancel_focus_run, for a parked run.
            let run = run_with_input();
            run.write_focus_run_record("awaiting_user").await.unwrap();
            crate::persistence::output_store::cancel_focus_run(
                &run.user_id,
                &run.persona_id,
                CRISIS_TEST_KEY_HEX,
                run.focus_run_id.as_deref().unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(stored_user_input(&run).await, None, "cancel_focus_run");
        })
        .await;
    }

    async fn latch(run: &FocusRun, chat: &str) {
        let mut conn = open_outputs_db(&run.user_id, &run.persona_id, CRISIS_TEST_KEY_HEX)
            .await
            .unwrap();
        crate::persistence::session_store::latch_write_suppressed(
            &mut conn,
            chat,
            "tech-support",
            run.focus_run_id.as_deref().unwrap(),
        )
        .await
        .expect("latch must set");
    }

    /// decisions.id=509: a one-time (latched) chat persists nothing, so the run row
    /// does not keep the chat window either.
    #[tokio::test]
    async fn a_latched_chat_never_stores_user_input_and_a_mid_run_latch_clears_it() {
        with_temp_data_root(async {
            // Latched before the run starts: the insert stores NULL.
            let mut run = run_with_input();
            run.context_key = Some("chat-latched".to_owned());
            latch(&run, "chat-latched").await;
            run.write_focus_run_record("initializing").await.unwrap();
            assert_eq!(stored_user_input(&run).await, None);
            run.write_focus_run_record("awaiting_user").await.unwrap();
            assert_eq!(stored_user_input(&run).await, None);

            // Latched DURING the run (the turn that declares the one-time session):
            // stored at insert, cleared at the next status write.
            let mut run = run_with_input();
            run.context_key = Some("chat-mid".to_owned());
            run.write_focus_run_record("initializing").await.unwrap();
            assert_eq!(stored_user_input(&run).await.as_deref(), Some(WINDOW));
            latch(&run, "chat-mid").await;
            run.write_focus_run_record("awaiting_user").await.unwrap();
            assert_eq!(stored_user_input(&run).await, None);

            // An open chat keeps it; a run with no chat has no latch to honour.
            let mut run = run_with_input();
            run.context_key = Some("chat-open".to_owned());
            run.write_focus_run_record("awaiting_user").await.unwrap();
            assert_eq!(stored_user_input(&run).await.as_deref(), Some(WINDOW));
            let run = run_with_input();
            assert!(run.context_key.is_none());
            run.write_focus_run_record("awaiting_user").await.unwrap();
            assert_eq!(stored_user_input(&run).await.as_deref(), Some(WINDOW));

            // A latch that cannot be read counts as latched: an invalid context key
            // fails closed, so nothing is stored.
            let mut run = run_with_input();
            run.context_key = Some(String::new());
            run.write_focus_run_record("awaiting_user").await.unwrap();
            assert_eq!(stored_user_input(&run).await, None);
        })
        .await;
    }

    /// items.id=883: the two columns hold different text. The stored external copy is
    /// the user's turns only and is never the window.
    #[tokio::test]
    async fn external_input_is_stored_beside_user_input_and_is_never_the_window() {
        with_temp_data_root(async {
            let run = run_with_input();
            run.write_focus_run_record("awaiting_user").await.unwrap();
            let (ui, ext) = stored_pair(&run).await;
            assert_eq!(ui.as_deref(), Some(WINDOW));
            assert_eq!(ext.as_deref(), Some(EXTERNAL));
            assert!(!ext.unwrap().contains("Assistant:"));
        })
        .await;
    }

    /// items.id=883: a run that was started with no history (the default) stores its
    /// own typed text in both columns.
    #[tokio::test]
    async fn a_run_with_no_history_stores_the_same_text_in_both_columns() {
        with_temp_data_root(async {
            let mut run = failure_ready_run(false);
            run.focus_def = Some(single_tier3_step_focus_def());
            run.user_input = "write me a letter".to_owned();
            run.external_input = run.user_input.clone();
            run.write_focus_run_record("awaiting_user").await.unwrap();
            let (ui, ext) = stored_pair(&run).await;
            assert_eq!(
                (ui.as_deref(), ext.as_deref()),
                (Some("write me a letter"), Some("write me a letter"))
            );
        })
        .await;
    }

    /// items.id=883: resume. A run written by the real writer and read back by
    /// rehydrate_focus_run (the one function resume_run and the scheduled sweep both
    /// call) keeps the full window for local steps and gets its OWN stored
    /// user-turns-only copy for external ones, never one derived from the window.
    #[tokio::test]
    async fn a_resumed_run_gets_its_stored_external_input_and_not_the_window() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let (user_id, persona_id) = ("resume-user-883", "resume-persona-883");
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;

        let mut run: FocusRun = FocusRun::new(
            user_id.to_owned(),
            persona_id.to_owned(),
            "quiet-rabbit-chat".to_owned(),
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            WINDOW.to_owned(),
            false,
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            None,
            std::collections::HashSet::new(),
            None,
        );
        run.external_input = EXTERNAL.to_owned();
        run.focus_def = Some(single_tier3_step_focus_def());
        let run_id = uuid::Uuid::new_v4().to_string();
        run.focus_run_id = Some(run_id.clone());
        run.write_focus_run_record("awaiting_user").await.unwrap();

        let resumed: FocusRun = rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            run_id,
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("rehydrate");
        assert_eq!(
            resumed.user_input, WINDOW,
            "a local step still sees the window"
        );
        assert_eq!(resumed.external_input, EXTERNAL);
        assert!(!resumed.external_input.contains("Assistant:"));

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    /// items.id=883, fail closed: a stored row with NO external copy (NULL: a row from
    /// before outputs_018, or one written without it) resumes with an EMPTY external
    /// input while user_input keeps the stored window for local steps. It is never
    /// derived from the window.
    #[tokio::test]
    async fn a_resumed_run_with_a_null_external_input_gets_empty_never_the_window() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let (user_id, persona_id) = ("resume-user-883n", "resume-persona-883n");
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        let run_id = uuid::Uuid::new_v4().to_string();
        {
            let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
                .await
                .expect("open");
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input,
                  external_input, started_at)
                 VALUES (?, 'quiet-rabbit-chat', 'paused', 0, 1, NULL, ?, NULL, ?)",
            )
            .bind(&run_id)
            .bind(WINDOW)
            .bind(now())
            .execute(&mut conn)
            .await
            .expect("seed");
        }
        let resumed: FocusRun = rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            run_id,
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
        .expect("rehydrate");
        assert_eq!(resumed.user_input, WINDOW);
        assert_eq!(
            resumed.external_input, "",
            "NULL is empty, never the window"
        );

        if let Some(v) = saved_root {
            std::env::set_var("QR_DATA_ROOT", v);
        } else {
            std::env::remove_var("QR_DATA_ROOT");
        }
    }

    // -- items.id=888 stage 4: context_key on rehydrate, the latched-resume stop ----

    /// Run a body against a fresh data root and a seeded persona for resume tests.
    async fn with_resume_root<F, Fut>(user_id: &str, persona_id: &str, body: F)
    where
        F: FnOnce(sqlx::SqlitePool) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        body(pool).await;
        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }

    /// A paused plain-chat run of `chat` (or of no chat), holding its window.
    async fn seed_paused_chat_run(user_id: &str, persona_id: &str, chat: Option<&str>) -> String {
        let run_id = uuid::Uuid::new_v4().to_string();
        let mut conn = open_outputs_db(user_id, persona_id, RESUME_TEST_KEY_HEX)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO focus_runs
             (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input,
              external_input, started_at, context_key)
             VALUES (?, 'quiet-rabbit-chat', 'paused', 0, 1, NULL, ?, ?, ?, ?)",
        )
        .bind(&run_id)
        .bind(WINDOW)
        .bind(EXTERNAL)
        .bind(now())
        .bind(chat)
        .execute(&mut conn)
        .await
        .unwrap();
        run_id
    }

    async fn rehydrate_for_test(
        pool: &sqlx::SqlitePool,
        user_id: &str,
        persona_id: &str,
        run_id: &str,
    ) -> Result<FocusRun, LifecycleError> {
        rehydrate_focus_run(
            user_id.to_owned(),
            persona_id.to_owned(),
            run_id.to_owned(),
            pool.clone(),
            Arc::new(ConductorScheduler::new()),
            Some(RESUME_TEST_KEY_HEX.to_owned()),
            std::collections::HashSet::new(),
            None,
        )
        .await
    }

    /// items.id=888 stage 4: the run row records its chat at the INSERT (a run with no
    /// chat records NULL), and a resumed run carries it.
    #[tokio::test]
    async fn a_chat_run_records_its_chat_and_a_resumed_run_carries_it() {
        with_temp_data_root(async {
            let mut run = run_with_input();
            run.context_key = Some("chat-888".to_owned());
            run.write_focus_run_record("initializing").await.unwrap();
            run.write_focus_run_record("awaiting_user").await.unwrap();
            let none = run_with_input();
            none.write_focus_run_record("initializing").await.unwrap();
            let mut conn = open_outputs_db(&run.user_id, &run.persona_id, CRISIS_TEST_KEY_HEX)
                .await
                .unwrap();
            for (r, want) in [(&run, Some("chat-888")), (&none, None)] {
                let got: Option<String> =
                    sqlx::query_scalar("SELECT context_key FROM focus_runs WHERE id = ?")
                        .bind(r.focus_run_id.as_deref().unwrap())
                        .fetch_one(&mut conn)
                        .await
                        .unwrap();
                assert_eq!(got.as_deref(), want);
            }
        })
        .await;
        with_resume_root("ck-user-1", "ck-persona-1", |pool| async move {
            let run_id = seed_paused_chat_run("ck-user-1", "ck-persona-1", Some("chat-open")).await;
            let resumed = rehydrate_for_test(&pool, "ck-user-1", "ck-persona-1", &run_id)
                .await
                .expect("an open chat resumes");
            assert_eq!(resumed.context_key.as_deref(), Some("chat-open"));
            let legacy = seed_paused_chat_run("ck-user-1", "ck-persona-1", None).await;
            let resumed = rehydrate_for_test(&pool, "ck-user-1", "ck-persona-1", &legacy)
                .await
                .expect("a run with no chat resumes as before");
            assert!(resumed.context_key.is_none());
        })
        .await;
    }

    /// items.id=888 stage 4: a parked run of a one-time (latched) chat is not resumed.
    /// rehydrate_focus_run returns ResumeOneTimeChat and writes nothing; the shared helper
    /// then cancels it through the guarded cancel with the plain message, and the run keeps
    /// no input and no snapshot.
    #[tokio::test]
    async fn a_resumed_run_of_a_latched_chat_stops_with_a_plain_message() {
        with_resume_root("ck-user-2", "ck-persona-2", |pool| async move {
            let (u, p) = ("ck-user-2", "ck-persona-2");
            let run_id = seed_paused_chat_run(u, p, Some("chat-once")).await;
            let mut conn = open_outputs_db(u, p, RESUME_TEST_KEY_HEX).await.unwrap();
            crate::persistence::session_store::latch_write_suppressed(
                &mut conn,
                "chat-once",
                "quiet-rabbit-chat",
                "run-earlier",
            )
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO focus_run_snapshots
                 (id, focus_run_id, action_id, phase, checkpoint_hash, created_at)
                 VALUES ('snap', ?, 'a', 4, 'h', ?)",
            )
            .bind(&run_id)
            .bind(now())
            .execute(&mut conn)
            .await
            .unwrap();
            let err = match rehydrate_for_test(&pool, u, p, &run_id).await {
                Err(e) => e,
                Ok(_) => panic!("a latched chat's run must not rehydrate"),
            };
            assert!(matches!(err, LifecycleError::ResumeOneTimeChat), "{err:?}");
            let status: String = sqlx::query_scalar("SELECT status FROM focus_runs WHERE id = ?")
                .bind(&run_id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
            assert_eq!(status, "paused", "rehydrate writes nothing");

            assert!(
                crate::conductor::resume_staleness::cancel_stale_resume(
                    &err,
                    u,
                    p,
                    RESUME_TEST_KEY_HEX,
                    &run_id,
                    None,
                )
                .await
            );
            let (status, input, external, reason): (
                String,
                Option<String>,
                Option<String>,
                Option<String>,
            ) = sqlx::query_as(
                "SELECT status, user_input, external_input,
                        json_extract(notes, '$.cancel_reason') FROM focus_runs WHERE id = ?",
            )
            .bind(&run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap();
            assert_eq!(status, "cancelled");
            assert_eq!((input, external), (None, None));
            assert_eq!(
                reason.as_deref(),
                Some(crate::conductor::resume_staleness::ONE_TIME_CHAT_NOT_RESUMED)
            );
            let snaps: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM focus_run_snapshots WHERE focus_run_id = ?",
            )
            .bind(&run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap();
            assert_eq!(snaps, 0);
        })
        .await;
    }

    /// items.id=888 stage 4: a latch that cannot be read counts as latched (suppression is
    /// the failure direction): the run is not resumed.
    #[tokio::test]
    async fn a_resumed_run_whose_latch_cannot_be_read_is_not_resumed() {
        with_resume_root("ck-user-3", "ck-persona-3", |pool| async move {
            let (u, p) = ("ck-user-3", "ck-persona-3");
            let run_id = seed_paused_chat_run(u, p, Some("chat-x")).await;
            let mut conn = open_outputs_db(u, p, RESUME_TEST_KEY_HEX).await.unwrap();
            sqlx::query("DROP TABLE session_variables")
                .execute(&mut conn)
                .await
                .unwrap();
            let err = match rehydrate_for_test(&pool, u, p, &run_id).await {
                Err(e) => e,
                Ok(_) => panic!("an unreadable latch must not resume"),
            };
            assert!(matches!(err, LifecycleError::ResumeOneTimeChat), "{err:?}");
        })
        .await;
    }

    /// items.id=888 stage 4: the shape of the rehydrate path. The latch is checked before
    /// load(); the chat is set before load() (which reads the launch answers); the plan
    /// gate runs only for a run with a chat, after the ceiling is resolved; and the
    /// look-ahead no longer excludes a rehydrated run.
    #[test]
    fn rehydrate_checks_the_latch_first_and_reads_the_approval_after_the_ceiling() {
        let source = include_str!("lifecycle.rs");
        let production = source.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let start = production.find("pub async fn rehydrate_focus_run").unwrap();
        let body = &production[start..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let latch = body
            .find("session_store::write_mode(&mut conn, chat)")
            .expect("latch read");
        let set_key = body
            .find("run.context_key = context_key;")
            .expect("key set");
        let load = body.find("run.load().await?;").expect("load");
        let ceiling = body
            .find("run.resolve_tier_config().await?;")
            .expect("ceiling");
        let gate = body.find("run.plan_gate().await").expect("plan gate");
        assert!(latch < load && set_key < load && ceiling < gate, "order");
        assert!(body.contains("Ok(_) | Err(_) => return Err(LifecycleError::ResumeOneTimeChat)"));
        assert!(body[..gate].contains("if run.context_key.is_some() {"));
        let look = production
            .split("fn look_ahead_plan(&self)")
            .nth(1)
            .unwrap();
        let look = &look[..look.find("\n    }\n").unwrap()];
        assert!(!look.contains("rehydrated"), "{look}");
    }

    /// Scan: rehydrate_focus_run never assigns external_input from user_input, the
    /// resume paths all go through it, and the only assignments of the field in
    /// lifecycle.rs production code are new() (the no-history default) and the stored copy.
    #[test]
    fn resume_never_derives_external_input_from_the_window() {
        let src = include_str!("lifecycle.rs");
        let code = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let live: String = code
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let start = live
            .find("pub async fn rehydrate_focus_run")
            .or_else(|| live.find("async fn rehydrate_focus_run"))
            .expect("rehydrate_focus_run");
        let body = &live[start..];
        assert!(body.contains("run.external_input = external_input;"));
        assert!(!body.contains("external_input = user_input"), "{body}");
        assert!(!body.contains("external_input: user_input"), "{body}");
        // Exactly two places set the field from something: new()'s default and the
        // stored copy here.
        assert_eq!(
            live.matches("external_input: user_input.clone()").count(),
            1
        );
        assert_eq!(
            live.matches("run.external_input = external_input;").count(),
            1
        );
    }

    // -- items.id=894 B0 hand-check: does resuming a requires_user_handoff step
    // re-park? Found by reading, pinned here by running it. -------------------

    /// CHARACTERIZATION TEST of today's behaviour, not a statement of intent. A run
    /// parked on a requires_user_handoff step resumes AT that step
    /// (resume_index, status awaiting_user) and execute() checks
    /// requires_user_handoff BEFORE execute_step() with no bypass, so a resumed run
    /// parks again every time. items.id=387 (B5) does NOT change this: the manual
    /// hand-off runs on chat passes and parks nothing, so it never reaches this path
    /// (and a rehydrated run of a chat restores context_key but no turn). This test stays
    /// as it is.
    #[tokio::test]
    async fn characterization_resuming_a_requires_user_handoff_step_parks_it_again() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        let (user_id, persona_id, key) = ("handoff-user", "handoff-persona", RESUME_TEST_KEY_HEX);
        let pool = setup_shared_and_persona_for_resume_test(user_id, persona_id).await;
        crate::persistence::focus_settings_store::create_focus_settings(
            &pool,
            persona_id,
            "handoff-focus",
            "isolated",
            "persona_hidden",
            1,
            ExternalAccess::LocalOnly,
            "protected",
            None,
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focuses
                (focus_id, display_name, description, version, max_routing_tier,
                 output_type, suggest_in_focuses, multi_source_validation,
                 generic_title_template, status, created_at, updated_at)
             VALUES ('handoff-focus', 'Handoff', '', '1.0', 'local_only', 'general', '[]', 0,
                     'Hidden item', 'shipped', datetime('now'), datetime('now'))",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focus_block_compositions
                (id, focus_id, action_id, block_stable_id, sequence_index, created_at, updated_at)
             VALUES ('handoff:step_a', 'handoff-focus', 'step_a', NULL, 0,
                     datetime('now'), datetime('now'))",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focus_block_customization
                (id, composition_id, persona_id, customization, created_at, updated_at)
             VALUES ('handoff:step_a:default', 'handoff:step_a', NULL, ?, datetime('now'), datetime('now'))",
        )
        .bind(
            serde_json::json!({"routing_tier": 1, "requires_user_handoff": true,
                               "task_type": "quick_response", "output_var": "result",
                               "prompt_template": "Say hello to {user_input}"})
            .to_string(),
        )
        .execute(&pool)
        .await
        .unwrap();

        let focus_run_id = uuid::Uuid::new_v4().to_string();
        {
            let mut conn = open_outputs_db(user_id, persona_id, key).await.unwrap();
            sqlx::query(
                "INSERT INTO focus_runs
                 (id, focus_id, status, is_fast_lane, is_quick_ask, topic_id, user_input, started_at)
                 VALUES (?, 'handoff-focus', 'paused', 0, 0, NULL, 'hello', ?)",
            )
            .bind(&focus_run_id)
            .bind(now())
            .execute(&mut conn)
            .await
            .unwrap();
        }

        let rehydrate = || async {
            rehydrate_focus_run::<SqliteDisclosureLogger>(
                user_id.to_owned(),
                persona_id.to_owned(),
                focus_run_id.clone(),
                pool.clone(),
                Arc::new(ConductorScheduler::new()),
                Some(key.to_owned()),
                std::collections::HashSet::new(),
                None,
            )
            .await
            .expect("rehydrate_focus_run")
        };

        // First pass: the run reaches the handoff step and parks.
        let mut run = rehydrate().await;
        assert!(run.focus_def.as_ref().unwrap().steps[0].requires_user_handoff);
        let first = run.resume_execution().await.unwrap();
        assert_eq!(first.status, "awaiting_user");

        // The user resumes. The run comes back AT the same step (not after it) ...
        let mut run = rehydrate().await;
        assert_eq!(
            run.current_step, 0,
            "status awaiting_user resumes AT the parked step"
        );
        // ... and parks again, with no way past it.
        let second = run.resume_execution().await.unwrap();
        assert_eq!(
            second.status, "awaiting_user",
            "a resumed handoff step re-parks"
        );
        let mut run = rehydrate().await;
        assert_eq!(run.current_step, 0);
        assert_eq!(
            run.resume_execution().await.unwrap().status,
            "awaiting_user"
        );

        // The row keeps its input while it is parked (B0).
        let mut conn = open_outputs_db(user_id, persona_id, key).await.unwrap();
        let kept: Option<String> =
            sqlx::query_scalar("SELECT user_input FROM focus_runs WHERE id = ?")
                .bind(&focus_run_id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert_eq!(kept.as_deref(), Some("hello"));

        match saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

// ---------------------------------------------------------------------------
// items.id=716: the shipped api-chat Focus
// ---------------------------------------------------------------------------

#[cfg(test)]
mod api_chat_focus_tests {
    use super::*;

    const API_CHAT_FOCUS: &str = include_str!("../../../app/core_artifacts/focuses/api-chat.focus");

    fn parsed() -> FocusDefinition {
        parse_focus_text(API_CHAT_FOCUS).expect("api-chat.focus must parse")
    }

    #[test]
    fn it_is_one_external_step_with_no_handoff_and_no_override() {
        let def = parsed();
        assert_eq!(def.focus_id, crate::api_chat::API_CHAT_FOCUS_ID);
        assert_eq!(def.max_routing_tier, ExternalAccess::Unrestricted);
        assert_eq!(def.steps.len(), 1);
        let step = &def.steps[0];
        assert_eq!(step.routing_tier, ExternalAccess::Unrestricted);
        assert!(
            !step.requires_user_handoff,
            "routing_tier 3 alone would imply a handoff"
        );
        assert_eq!(
            step.external_access_override, None,
            "an unrestricted step carries no override"
        );
        assert!(
            step.field_requirements.is_empty(),
            "no personal field reaches the provider"
        );
        assert_eq!(def.output_type, "api_chat");
    }

    #[test]
    fn the_prompt_carries_only_the_conversation() {
        let step = &parsed().steps[0];
        assert!(step.prompt_template.contains("{user_input}"));
        for token in ["{persona_context}", "{voice_profile}", "{previous_output}"] {
            assert!(
                !step.prompt_template.contains(token),
                "{token} must not ride on an API Chat prompt"
            );
        }
        // No output limit here: the model row's limit governs the hosted call
        // (the spend gate's worst case depends on it).
        assert!(!step.options_override.contains_key("num_predict"));
    }

    #[test]
    fn it_declares_its_own_guide_and_never_uses_the_retired_default() {
        let def = parsed();
        assert!(def.steps.iter().all(|s| s.guide_id == "api-chat-guide"));
        assert!(
            !API_CHAT_FOCUS.to_lowercase().contains("quick"),
            "Quiet Rabbit Chat is a retired concept (decisions.id=804)"
        );
    }
}

// ---------------------------------------------------------------------------
// items.id=617: Focus file search roots
// ---------------------------------------------------------------------------

#[cfg(test)]
mod focus_search_tests {
    use super::*;

    fn plain_chat_text() -> String {
        std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../app/core_artifacts/focuses/quiet-rabbit-chat.focus"),
        )
        .expect("quiet-rabbit-chat.focus is tracked in the repo")
    }

    #[test]
    fn bundled_dir_resolves_plain_chat() {
        let bundled = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(
            bundled.path().join("quiet-rabbit-chat.focus"),
            plain_chat_text(),
        )
        .unwrap();

        let found =
            find_focus_file_in("quiet-rabbit-chat", Some(bundled.path()), data.path(), None)
                .unwrap();
        assert_eq!(found, bundled.path().join("quiet-rabbit-chat.focus"));
        let def = parse_focus_text(&std::fs::read_to_string(found).unwrap()).unwrap();
        assert_eq!(def.focus_id, "quiet-rabbit-chat");
    }

    #[test]
    fn bundled_dir_wins_over_community_and_dev() {
        let bundled = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let dev = tempfile::tempdir().unwrap();
        let community = data.path().join("community_artifacts/focuses");
        std::fs::create_dir_all(&community).unwrap();
        for dir in [bundled.path(), community.as_path(), dev.path()] {
            std::fs::write(dir.join("quiet-rabbit-chat.focus"), "x").unwrap();
        }

        let found = find_focus_file_in(
            "quiet-rabbit-chat",
            Some(bundled.path()),
            data.path(),
            Some(dev.path()),
        )
        .unwrap();
        assert_eq!(found, bundled.path().join("quiet-rabbit-chat.focus"));

        std::fs::remove_file(bundled.path().join("quiet-rabbit-chat.focus")).unwrap();
        let found = find_focus_file_in(
            "quiet-rabbit-chat",
            Some(bundled.path()),
            data.path(),
            Some(dev.path()),
        )
        .unwrap();
        assert_eq!(found, community.join("quiet-rabbit-chat.focus"));

        std::fs::remove_file(community.join("quiet-rabbit-chat.focus")).unwrap();
        let found = find_focus_file_in(
            "quiet-rabbit-chat",
            Some(bundled.path()),
            data.path(),
            Some(dev.path()),
        )
        .unwrap();
        assert_eq!(found, dev.path().join("quiet-rabbit-chat.focus"));
    }

    #[test]
    fn missing_everywhere_is_focus_not_found() {
        let data = tempfile::tempdir().unwrap();
        let err = find_focus_file_in("quiet-rabbit-chat", None, data.path(), None).unwrap_err();
        assert!(matches!(err, LifecycleError::FocusNotFound(id) if id == "quiet-rabbit-chat"));
    }

    /// Debug builds keep the source-tree fallback that `cargo tauri dev` needs.
    #[cfg(debug_assertions)]
    #[test]
    fn debug_build_consults_the_source_tree() {
        let dev = dev_focus_dir().expect("debug builds have a dev dir");
        assert!(dev.join("quiet-rabbit-chat.focus").exists());
    }

    /// A release build must never consult the build machine's path: with no
    /// bundled dir and an empty data root, plain-chat is not found even though
    /// the file exists in this checkout.
    #[cfg(not(debug_assertions))]
    #[tokio::test]
    async fn release_build_never_consults_the_build_machine_path() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let data = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", data.path());

        assert!(dev_focus_dir().is_none());
        assert!(FOCUS_DIR.get().is_none(), "no test sets the global");
        assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../app/core_artifacts/focuses/quiet-rabbit-chat.focus")
            .exists());
        let err = find_focus_file("quiet-rabbit-chat").unwrap_err();
        assert!(matches!(err, LifecycleError::FocusNotFound(_)));

        std::env::remove_var("QR_DATA_ROOT");
    }

    // -----------------------------------------------------------------------
    // items.id=932: no shipped template relies on re-expansion
    // -----------------------------------------------------------------------

    /// The pre-932 algorithm (reference only): replace per token on the running result
    /// in the given order, then strip every leftover valid token from the whole result.
    fn pre_932_render(template: &str, order: &[(String, String)]) -> String {
        let mut result = template.to_owned();
        for (token, value) in order {
            result = result.replace(&format!("{{{token}}}"), value);
        }
        for token in crate::conductor::executor::find_tokens(&result) {
            result = result.replace(&format!("{{{token}}}"), "");
        }
        result.trim().to_owned()
    }

    /// Every shipped template (the six .focus files and every Focus seeded in
    /// shared.db, Writing Assistant's included) renders IDENTICALLY under the
    /// single pass and under the old algorithm (both key orders) when the values are
    /// brace-free, so none depends on a value being re-expanded. With an EMPTY map
    /// every template token is stripped (fixed_tokens_of_step's input). The covered
    /// templates are printed (cargo test -- --nocapture) and pinned by count.
    #[tokio::test]
    async fn no_shipped_template_relies_on_re_expansion() {
        use crate::conductor::executor::{find_tokens, fixed_tokens_of_step, render_template};

        let mut defs: Vec<(String, FocusDefinition)> = Vec::new();
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../app/core_artifacts/focuses");
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".focus"))
            .collect();
        names.sort();
        for n in &names {
            let text = std::fs::read_to_string(dir.join(n)).unwrap();
            let def = parse_focus_text(&text).unwrap_or_else(|e| panic!("{n}: {e}"));
            defs.push((format!("file:{n}"), def));
        }
        assert_eq!(names.len(), 6, "{names:?}");

        {
            let _lock = crate::test_support::ENV_MUTEX.lock().await;
            let saved_root = std::env::var("QR_DATA_ROOT").ok();
            let tempdir = tempfile::tempdir().unwrap();
            std::env::set_var("QR_DATA_ROOT", tempdir.path());
            crate::persistence::migrations::migrate_shared_db()
                .await
                .expect("shared.db migration");
            let pool = sqlx::SqlitePool::connect_with(
                crate::providers::utils::connect_options_unencrypted(
                    &crate::providers::utils::db_path_shared(),
                ),
            )
            .await
            .unwrap();
            let ids: Vec<(String,)> =
                sqlx::query_as("SELECT focus_id FROM focuses ORDER BY focus_id")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            for (id,) in ids {
                if let Some(def) = load_focus_definition_from_db(&pool, &id)
                    .await
                    .unwrap_or_else(|e| panic!("db:{id}: {e}"))
                {
                    defs.push((format!("db:{id}"), def));
                }
            }
            pool.close().await;
            match saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
        assert!(
            defs.iter().any(|(l, _)| l == "db:writing-assistant"),
            "the seeded Writing Assistant is covered"
        );

        let mut covered: Vec<String> = Vec::new();
        for (label, def) in &defs {
            for step in &def.steps {
                let template = &step.prompt_template;
                let tokens = find_tokens(template);
                // Canary values (brace-free), plus keys the template does not name.
                let mut pairs: Vec<(String, String)> = tokens
                    .iter()
                    .map(|t| (t.clone(), format!("V_{t}_END")))
                    .collect();
                pairs.push(("decoy_one".to_owned(), "DECOY1".to_owned()));
                pairs.push(("decoy_two".to_owned(), "DECOY2".to_owned()));
                pairs.sort();
                let map: HashMap<String, String> = pairs.iter().cloned().collect();
                let new = render_template(template, &map, &step.action_id, label);
                let fwd = pre_932_render(template, &pairs);
                pairs.reverse();
                let rev = pre_932_render(template, &pairs);
                assert_eq!(new, fwd, "{label} {}: sorted order", step.action_id);
                assert_eq!(new, rev, "{label} {}: reverse order", step.action_id);
                for t in &tokens {
                    assert!(new.contains(&format!("V_{t}_END")), "{label} {t}");
                }
                assert!(find_tokens(&new).is_empty(), "{label} {}", step.action_id);
                // The empty map strips every template token.
                let empty = HashMap::new();
                let stripped = render_template(template, &empty, &step.action_id, label);
                assert!(
                    find_tokens(&stripped).is_empty(),
                    "{label} {}",
                    step.action_id
                );
                assert_eq!(
                    stripped,
                    pre_932_render(template, &[]),
                    "{label} {}",
                    step.action_id
                );
                assert_eq!(
                    fixed_tokens_of_step(step, label),
                    crate::providers::ollama_client::estimate_token_count(
                        &stripped,
                        &step.task_type
                    ),
                    "{label} {}",
                    step.action_id
                );
                covered.push(format!("{label}/{} [{}]", step.action_id, tokens.join(",")));
            }
        }
        println!(
            "items.id=932 covered {} templates:\n{}",
            covered.len(),
            covered.join("\n")
        );
        assert!(covered.len() >= 12, "{}", covered.len());
    }
}
