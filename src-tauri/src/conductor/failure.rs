// src-tauri/src/conductor/failure.rs
//
// Failure taxonomy and handler for the Conductor execution engine.
// Ported from conductor/failure.py.
//
// ConductorError: typed enum covering all F1-F10 + F_SYSTEM error variants.
//   FailureHandler::handle() matches on &ConductorError — no dyn Error
//   downcasting. DEC-002's error.is::<T>() pattern does not work on
//   dyn Error and is entirely replaced here.
//
// FailureResult: the structured outcome returned to StepExecutor/FocusRun.
//   action and severity are typed enums, serialized to snake_case strings
//   for IPC/JSON — frontend sees identical values to Python oracle.
//
// FailureHandler: stateless. Caller (StepExecutor) tracks retry_count.
//   handle() is synchronous — no async work occurs here.
//
// Updated as part of Phase A codebase rename (D6-224, D6-225):
//   path_id -> focus_id on FailureResult and handle() signature.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::conductor::tokens::ExternalAccess;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Maximum retries before escalating to offer_tier2 or await_user.
/// Python oracle: MAX_RETRIES = 3
pub const MAX_RETRIES: u32 = 3;

/// `FailureResult.metadata` key carrying a provider's Retry-After, in seconds
/// (items.id=710). Present only on a Retry result for a rate limit.
pub const RETRY_AFTER_METADATA_KEY: &str = "retry_after_secs";

// ---------------------------------------------------------------------------
// ConductorError — full error taxonomy
// ---------------------------------------------------------------------------

/// All error variants the Conductor can encounter during a focus run.
/// FailureHandler::handle() matches on this enum — exhaustive, no downcasting.
///
/// Each variant carries a plain_language String — the human-readable message
/// for the UI. Constructed by the raising site (providers, gates, stores).
///
/// Python oracle: providers/errors.py exception hierarchy.
#[derive(Debug, Error)]
pub enum ConductorError {
    // F1 — Local model errors
    #[error("{plain_language}")]
    OllamaUnavailable { plain_language: String },
    #[error("{plain_language}")]
    OllamaTimeout { plain_language: String },
    #[error("{plain_language}")]
    OllamaGeneration { plain_language: String },
    #[error("{plain_language}")]
    OllamaInvalidRequest { plain_language: String },
    /// items.id=1105: the server's own words said the model could not load
    /// (providers::ollama_client reads them and drops them). Handled as a
    /// generation failure; a step with its own model words it differently
    /// (FailureHandler::handle_own_model).
    #[error("{plain_language}")]
    OllamaLoadFailed { plain_language: String },
    /// items.id=587: the sidecar is trusted/reachable, but the requested
    /// model itself isn't pulled yet (Ollama's own HTTP 404 "model ...
    /// not found" on /api/generate and /api/chat) -- distinct from
    /// OllamaUnavailable (sidecar down/untrusted/timeout, items.id=586).
    /// Retrying can never succeed without the user installing the model
    /// first, so this is handled like OllamaInvalidRequest below, not
    /// OllamaGeneration's retry branch.
    #[error("{plain_language}")]
    OllamaModelMissing { plain_language: String },

    // F2 — Quality
    #[error("{plain_language}")]
    QualityBelowFloor { plain_language: String },

    // F3 — Context window
    #[error("{plain_language}")]
    ContextWindowExceeded { plain_language: String },

    // F4 — Privacy gate hard block
    #[error("{plain_language}")]
    PrivacyGateBlocked { plain_language: String },
    #[error("{plain_language}")]
    ContentPromotionBlocked { plain_language: String },

    // F5 — Security checker
    // (F6, inbound contamination, is retired: Gate 2 flags and never holds, items.id=735)
    #[error("{plain_language}")]
    SecurityCheckerFlag { plain_language: String },

    // F7 — personal.db unavailable
    #[error("{plain_language}")]
    PersonalDbNotFound { plain_language: String },
    #[error("{plain_language}")]
    PersonalDbDecryption { plain_language: String },

    // F8 — Snapshot write failure
    #[error("{plain_language}")]
    SnapshotWrite { plain_language: String },

    // F9 — Loop detection
    #[error("{plain_language}")]
    LoopDetected { plain_language: String },

    // F10 — Tier 2/3 provider errors
    #[error("{plain_language}")]
    MissingApiKey { plain_language: String },
    #[error("{plain_language}")]
    InvalidApiKey { plain_language: String },
    /// `retry_after_secs`: the provider's `Retry-After` in delta-seconds form,
    /// when it sent one (items.id=710). The executor's retry loop waits for it.
    #[error("{plain_language}")]
    ProviderRateLimit {
        plain_language: String,
        retry_after_secs: Option<u64>,
    },
    #[error("{plain_language}")]
    ProviderTimeout { plain_language: String },
    #[error("{plain_language}")]
    ProviderUnavailable { plain_language: String },
    #[error("{plain_language}")]
    Provider { plain_language: String }, // generic provider error

    // F4 subtype — voice profile contamination detected at Tier 2+
    // Secondary containment: primary prevention is write-time validation.
    #[error("{plain_language}")]
    VoiceProfileContamination { plain_language: String },

    // F10 subtype — no Tier 1.5 (qr_hosted) provider configured (install interview not completed)
    #[error("{plain_language}")]
    MissingQrHostedConfig { plain_language: String },

    // F10 subtype — the spend gate stopped a hosted call before any network
    // traffic, or parked an unattended run (items.id=710). `plain_language` is
    // the stable code string, NOT user-facing prose: the copy renders in the
    // frontend from the code and `params` (decisions.id=875, spec Part 8d).
    // `params` is a JSON object holding `code` and the block's parameters.
    #[error("{plain_language}")]
    SpendBlock {
        plain_language: String,
        params: serde_json::Value,
    },

    // F10 subtype — the user's hosted provider is set up, but this Focus's
    // external-access ceiling does not permit it (items.id=692)
    #[error("{plain_language}")]
    ProviderExcludedByCeiling { plain_language: String },

    // F_SYSTEM — fatal: integrity, audit, misconfiguration
    #[error("{plain_language}")]
    TaxonomyIntegrity { plain_language: String },
    #[error("{plain_language}")]
    DatabaseMigration { plain_language: String },
    #[error("{plain_language}")]
    DisclosureLogWrite { plain_language: String },
    #[error("{plain_language}")]
    UnknownProvider { plain_language: String },

    // F_SYSTEM — Step 3 ceiling violation: external_access_override exceeds
    // the Focus's external_access ceiling (items.id=439, formerly
    // routing_tier > space_max_permitted_tier)
    #[error("{plain_language}")]
    TierBoundaryViolation { plain_language: String },

    // F_SYSTEM — startup: platform keychain backend is insecure (plaintext store)
    #[error("{plain_language}")]
    InsecureKeychain { plain_language: String },

    // F_SYSTEM — migration boundary: feature not yet implemented in this phase.
    // Scope: migration scaffold only. Must not be used as a generic fallback.
    // Wire real implementation before this variant's call sites ship.
    #[error("{plain_language}")]
    NotImplemented { plain_language: String },
}

impl ConductorError {
    /// The human-readable message for this error.
    /// Always present — every variant carries plain_language.
    pub fn plain_language(&self) -> &str {
        match self {
            Self::OllamaUnavailable { plain_language }
            | Self::OllamaTimeout { plain_language }
            | Self::OllamaGeneration { plain_language }
            | Self::OllamaLoadFailed { plain_language }
            | Self::OllamaInvalidRequest { plain_language }
            | Self::OllamaModelMissing { plain_language }
            | Self::QualityBelowFloor { plain_language }
            | Self::ContextWindowExceeded { plain_language }
            | Self::PrivacyGateBlocked { plain_language }
            | Self::ContentPromotionBlocked { plain_language }
            | Self::SecurityCheckerFlag { plain_language }
            | Self::PersonalDbNotFound { plain_language }
            | Self::PersonalDbDecryption { plain_language }
            | Self::SnapshotWrite { plain_language }
            | Self::LoopDetected { plain_language }
            | Self::MissingApiKey { plain_language }
            | Self::InvalidApiKey { plain_language }
            | Self::ProviderRateLimit { plain_language, .. }
            | Self::ProviderTimeout { plain_language }
            | Self::ProviderUnavailable { plain_language }
            | Self::Provider { plain_language }
            | Self::TaxonomyIntegrity { plain_language }
            | Self::DatabaseMigration { plain_language }
            | Self::DisclosureLogWrite { plain_language }
            | Self::UnknownProvider { plain_language }
            | Self::VoiceProfileContamination { plain_language }
            | Self::MissingQrHostedConfig { plain_language }
            | Self::SpendBlock { plain_language, .. }
            | Self::ProviderExcludedByCeiling { plain_language }
            | Self::TierBoundaryViolation { plain_language }
            | Self::InsecureKeychain { plain_language }
            | Self::NotImplemented { plain_language } => plain_language.as_str(),
        }
    }
}

// ---------------------------------------------------------------------------
// FailureAction
// ---------------------------------------------------------------------------

/// What the Conductor should do after a failure.
/// Python oracle: action Literal on FailureResult.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureAction {
    Retry,
    OfferTier2,
    OfferCompact,
    AwaitUser,
    Stop,
    Degrade,
    AwaitFloorConsent,
    /// Privacy Guardian gate3 has fired and emitted consent_request event.
    /// Run is paused awaiting per-element user decisions from the frontend.
    /// Distinct from AwaitFloorConsent — resolved via submit_element_consent_decision.
    AwaitConsent,
}

// ---------------------------------------------------------------------------
// FailureSeverity
// ---------------------------------------------------------------------------

/// How urgently the failure should be surfaced to the user.
/// Python oracle: severity Literal on FailureResult.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureSeverity {
    Info,
    Suggest,
    Require,
    Stop,
    Pause,
}

// ---------------------------------------------------------------------------
// FailureResult
// ---------------------------------------------------------------------------

/// The structured outcome of a failure handler decision.
/// Returned to StepExecutor / FocusRun lifecycle.
/// Python oracle: FailureResult dataclass in conductor/failure.py.
///
/// metadata: structured payload for floor consent, Gate3 review, etc.
///   HashMap (not IndexMap) — metadata is unordered key/value pairs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailureResult {
    pub action: FailureAction,
    pub failure_mode: Option<String>, // F1-F10, F_SYSTEM, F_UNEXPECTED, or None
    pub plain_language: String,
    pub is_recoverable: bool,
    pub severity: FailureSeverity,
    pub action_id: Option<String>,
    pub focus_id: Option<String>,
    pub metadata: Option<HashMap<String, serde_json::Value>>,
}

// ---------------------------------------------------------------------------
// FailureHandler
// ---------------------------------------------------------------------------

/// Maps ConductorError variants to FailureResult decisions.
/// Stateless — caller (StepExecutor) tracks retry_count per step.
/// Python oracle: FailureHandler class in conductor/failure.py.
pub struct FailureHandler {
    /// items.id=439 (Part 6e): the Focus-level external_access ceiling
    /// permitted for this focus run's persona — controls whether
    /// offer_tier2 or local-only fallback is used. Retyped from the former
    /// space_max_permitted_tier: u8 (Python oracle name); the enum makes an
    /// invalid value unrepresentable, so the debug_assert! this constructor
    /// used to carry is gone — same reasoning already applied to StepType
    /// elsewhere in this codebase.
    pub external_access: ExternalAccess,
    /// items.id=692: false when provider selection would refuse any
    /// escalation this run could be offered (the user's hosted provider is
    /// excluded by the ceiling's anonymity rule), so the three
    /// offer-to-escalate sites must not offer one. True for a user with no
    /// provider set up at all -- an accepted offer re-runs the step and
    /// reaches the MissingQrHostedConfig setup guidance, which is the point.
    pub escalation_available: bool,
}

impl FailureHandler {
    pub fn new(external_access: ExternalAccess) -> Self {
        Self::with_escalation(external_access, true)
    }

    pub fn with_escalation(external_access: ExternalAccess, escalation_available: bool) -> Self {
        Self {
            external_access,
            escalation_available,
        }
    }

    /// Whether an offer-to-escalate may be made: the Focus ceiling permits
    /// external execution AND selection would not refuse it.
    fn offers_escalation(&self) -> bool {
        self.external_access != ExternalAccess::LocalOnly && self.escalation_available
    }

    /// Map a ConductorError to a FailureResult.
    /// Python oracle: FailureHandler.handle()
    pub fn handle(
        &self,
        error: &ConductorError,
        action_id: Option<&str>,
        focus_id: Option<&str>,
        retry_count: u32,
    ) -> FailureResult {
        let msg = error.plain_language().to_owned();
        let sid = action_id.map(|s| s.to_owned());
        let fid = focus_id.map(|s| s.to_owned());

        match error {
            // F_SYSTEM — fatal: integrity failures, audit failures, misconfiguration
            ConductorError::TaxonomyIntegrity { .. }
            | ConductorError::DatabaseMigration { .. }
            | ConductorError::DisclosureLogWrite { .. }
            | ConductorError::UnknownProvider { .. } => FailureResult {
                action: FailureAction::Stop,
                failure_mode: Some("F_SYSTEM".to_owned()),
                plain_language: msg,
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F1 — Ollama unavailable: tier branch determines action
            ConductorError::OllamaUnavailable { .. } => self.handle_f1_unavailable(msg, sid, fid),

            // F1 — Timeout (NET-3): the local reply is streamed with no total
            // limit, so a timeout means the local AI made no progress for its
            // whole stall limit. Starting the generation again from scratch
            // would only wait as long again: never retried.
            ConductorError::OllamaTimeout { .. } => self.escalate_stall(msg, sid, fid),

            // F1 — Generation failure: retry up to MAX_RETRIES
            ConductorError::OllamaGeneration { .. } | ConductorError::OllamaLoadFailed { .. } => {
                if retry_count >= MAX_RETRIES {
                    return self.escalate_failed_retry("F1", sid, fid, false);
                }
                FailureResult {
                    action: FailureAction::Retry,
                    failure_mode: Some("F1".to_owned()),
                    plain_language: msg,
                    is_recoverable: true,
                    severity: FailureSeverity::Require,
                    action_id: sid,
                    focus_id: fid,
                    metadata: None,
                }
            }

            // F1 — Invalid request: non-recoverable
            // F1 — Model not installed (items.id=587): non-recoverable, same
            // shape as InvalidRequest -- no amount of retrying fixes a
            // model the user hasn't pulled.
            ConductorError::OllamaInvalidRequest { .. }
            | ConductorError::OllamaModelMissing { .. } => FailureResult {
                action: FailureAction::Stop,
                failure_mode: Some("F1".to_owned()),
                plain_language: msg,
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F2 — Quality below floor: tier + retry branch
            ConductorError::QualityBelowFloor { .. } => self.handle_f2(msg, sid, fid, retry_count),

            // F3 — Context window exceeded
            ConductorError::ContextWindowExceeded { .. } => FailureResult {
                action: FailureAction::OfferCompact,
                failure_mode: Some("F3".to_owned()),
                plain_language: msg,
                is_recoverable: true,
                severity: FailureSeverity::Require,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F4 — Privacy gate hard block
            ConductorError::PrivacyGateBlocked { .. }
            | ConductorError::ContentPromotionBlocked { .. } => FailureResult {
                action: FailureAction::AwaitUser,
                failure_mode: Some("F4".to_owned()),
                plain_language: msg,
                is_recoverable: true,
                severity: FailureSeverity::Stop,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F5 — Security checker
            // (F6, inbound contamination, is retired: Gate 2 flags and never holds, items.id=735) flag: non-recoverable
            ConductorError::SecurityCheckerFlag { .. } => FailureResult {
                action: FailureAction::Stop,
                failure_mode: Some("F5".to_owned()),
                plain_language: msg,
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F7 — personal.db unavailable: non-recoverable
            ConductorError::PersonalDbNotFound { .. }
            | ConductorError::PersonalDbDecryption { .. } => FailureResult {
                action: FailureAction::Stop,
                failure_mode: Some("F7".to_owned()),
                plain_language: msg,
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F8 — Snapshot write failure: degrade (continue without checkpointing)
            // Plain language is invariant — provider message is discarded (matches Python oracle).
            ConductorError::SnapshotWrite { .. } => FailureResult {
                action: FailureAction::Degrade,
                failure_mode: Some("F8".to_owned()),
                plain_language: concat!(
                    "Quiet Rabbit couldn't save your progress checkpoint. ",
                    "Your work will continue but can't be resumed if interrupted. ",
                    "You can continue, or stop and save your work yourself.",
                )
                .to_owned(),
                is_recoverable: true,
                severity: FailureSeverity::Suggest,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F9 — Loop detected: non-recoverable stop
            // Plain language is invariant — provider message is discarded (matches Python oracle).
            ConductorError::LoopDetected { .. } => FailureResult {
                action: FailureAction::Stop,
                failure_mode: Some("F9".to_owned()),
                plain_language: concat!(
                    "Quiet Rabbit detected a loop and stopped to protect ",
                    "your session. Your work is saved.",
                )
                .to_owned(),
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F10 — API key problems: surface to user
            ConductorError::MissingApiKey { .. } | ConductorError::InvalidApiKey { .. } => {
                FailureResult {
                    action: FailureAction::AwaitUser,
                    failure_mode: Some("F10".to_owned()),
                    plain_language: msg,
                    is_recoverable: true,
                    severity: FailureSeverity::Require,
                    action_id: sid,
                    focus_id: fid,
                    metadata: None,
                }
            }

            // F10 — Rate limit: retry with suggest severity. A Retry-After the
            // provider sent travels in the metadata; the executor's retry loop
            // waits for it (items.id=710).
            ConductorError::ProviderRateLimit {
                retry_after_secs, ..
            } => {
                if retry_count >= MAX_RETRIES {
                    return self.escalate_failed_retry("F10", sid, fid, true);
                }
                FailureResult {
                    action: FailureAction::Retry,
                    failure_mode: Some("F10".to_owned()),
                    plain_language: msg,
                    is_recoverable: true,
                    severity: FailureSeverity::Suggest,
                    action_id: sid,
                    focus_id: fid,
                    metadata: retry_after_secs.map(|secs| {
                        let mut m = HashMap::new();
                        m.insert(RETRY_AFTER_METADATA_KEY.to_owned(), serde_json::json!(secs));
                        m
                    }),
                }
            }

            // F10 — the spend gate stopped the call (items.id=710). Nothing was
            // sent. Requires the user: consent, a price, a cap, a budget
            // approval or a raised limit. The code and parameters travel in the
            // metadata; the run parks (checkpointed, resumable).
            ConductorError::SpendBlock { params, .. } => FailureResult {
                action: FailureAction::AwaitUser,
                failure_mode: Some("F10".to_owned()),
                plain_language: msg,
                is_recoverable: true,
                severity: FailureSeverity::Require,
                action_id: sid,
                focus_id: fid,
                metadata: params
                    .as_object()
                    .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            },

            // F10 — Timeout / unavailable: retry with require severity
            ConductorError::ProviderTimeout { .. } | ConductorError::ProviderUnavailable { .. } => {
                if retry_count >= MAX_RETRIES {
                    return self.escalate_failed_retry("F10", sid, fid, true);
                }
                FailureResult {
                    action: FailureAction::Retry,
                    failure_mode: Some("F10".to_owned()),
                    plain_language: msg,
                    is_recoverable: true,
                    severity: FailureSeverity::Require,
                    action_id: sid,
                    focus_id: fid,
                    metadata: None,
                }
            }

            // F10 — Generic provider error
            ConductorError::Provider { .. } => FailureResult {
                action: FailureAction::AwaitUser,
                failure_mode: Some("F10".to_owned()),
                plain_language: msg,
                is_recoverable: true,
                severity: FailureSeverity::Require,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F4 subtype — voice profile contamination (Tier 2+ only, non-recoverable)
            ConductorError::VoiceProfileContamination { .. } => FailureResult {
                action: FailureAction::Stop,
                failure_mode: Some("F4".to_owned()),
                plain_language: msg,
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F10 subtype — no Tier 1.5 (qr_hosted) provider configured
            ConductorError::MissingQrHostedConfig { .. } => FailureResult {
                action: FailureAction::AwaitUser,
                failure_mode: Some("F10".to_owned()),
                plain_language: msg,
                is_recoverable: true,
                severity: FailureSeverity::Require,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F10 subtype — hosted provider configured but excluded by this
            // Focus's ceiling (items.id=692). Recoverable: the user changes
            // the Focus setting, so same handling as a missing provider.
            ConductorError::ProviderExcludedByCeiling { .. } => FailureResult {
                action: FailureAction::AwaitUser,
                failure_mode: Some("F10".to_owned()),
                plain_language: msg,
                is_recoverable: true,
                severity: FailureSeverity::Require,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F_SYSTEM — tier boundary violation (Step 3)
            ConductorError::TierBoundaryViolation { .. } => FailureResult {
                action: FailureAction::Stop,
                failure_mode: Some("F_SYSTEM".to_owned()),
                plain_language: msg,
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F_SYSTEM — insecure keychain at startup
            ConductorError::InsecureKeychain { .. } => FailureResult {
                action: FailureAction::Stop,
                failure_mode: Some("F_SYSTEM".to_owned()),
                plain_language: msg,
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },

            // F_SYSTEM — migration boundary: not yet implemented
            ConductorError::NotImplemented { .. } => FailureResult {
                action: FailureAction::Stop,
                failure_mode: Some("F_SYSTEM".to_owned()),
                plain_language: msg,
                is_recoverable: false,
                severity: FailureSeverity::Stop,
                action_id: sid,
                focus_id: fid,
                metadata: None,
            },
        }
        // Match is exhaustive over ConductorError variants.
        // F_UNEXPECTED is produced via handle_unexpected() for non-ConductorError errors.
    }

    /// items.id=1105 (decisions.id=1017): the outcome of a failed step that
    /// runs on one local model and no other. No external service is offered
    /// or named, in the text or as an action. The retries are those of
    /// [`Self::handle`]; a model that still cannot load parks the run with
    /// what to do.
    pub fn handle_own_model(
        &self,
        error: &ConductorError,
        action_id: Option<&str>,
        focus_id: Option<&str>,
        retry_count: u32,
    ) -> FailureResult {
        let mut result = Self::with_escalation(self.external_access, false).handle(
            error,
            action_id,
            focus_id,
            retry_count,
        );
        match error {
            ConductorError::OllamaLoadFailed { .. } if result.action != FailureAction::Retry => {
                result.plain_language =
                    crate::conductor::writing_profile::COULD_NOT_START.to_owned();
            }
            ConductorError::OllamaUnavailable { .. } => {
                result.action = FailureAction::AwaitUser;
                result.is_recoverable = true;
                result.severity = FailureSeverity::Require;
                result.plain_language =
                    "The local AI isn't responding. Please try again.".to_owned();
            }
            ConductorError::ContextWindowExceeded { .. } => {
                result.plain_language = "This is too long to write on this computer. \
                     Shorten the document and try again."
                    .to_owned();
            }
            _ => {}
        }
        result
    }

    /// Produce an F_UNEXPECTED result for errors that cannot be classified
    /// as a known ConductorError variant. Called by StepExecutor for
    /// non-ConductorError panics / unknown errors.
    /// Python oracle: the final fallthrough in FailureHandler.handle()
    pub fn handle_unexpected(
        &self,
        action_id: Option<&str>,
        focus_id: Option<&str>,
    ) -> FailureResult {
        FailureResult {
            action: FailureAction::Stop,
            failure_mode: Some("F_UNEXPECTED".to_owned()),
            plain_language: concat!(
                "Something unexpected happened. Your work is saved. ",
                "Please try again.",
            )
            .to_owned(),
            is_recoverable: false,
            severity: FailureSeverity::Stop,
            action_id: action_id.map(|s| s.to_owned()),
            focus_id: focus_id.map(|s| s.to_owned()),
            metadata: None,
        }
    }

    // -- Private helpers -----------------------------------------------------

    fn handle_f1_unavailable(
        &self,
        msg: String,
        action_id: Option<String>,
        focus_id: Option<String>,
    ) -> FailureResult {
        if self.offers_escalation() {
            return FailureResult {
                action: FailureAction::OfferTier2,
                failure_mode: Some("F1".to_owned()),
                plain_language: msg,
                is_recoverable: true,
                severity: FailureSeverity::Require,
                action_id,
                focus_id,
                metadata: None,
            };
        }
        // items.id=695: the offer was suppressed although the ceiling permits
        // external execution -- the user's hosted provider is excluded by the
        // ceiling (items.id=692). "doesn't allow external services" would be
        // false here, so name the setting instead.
        let plain_language = if self.external_access != ExternalAccess::LocalOnly {
            concat!(
                "The local AI isn't responding, and the setting 'Where this Focus can send ",
                "things' doesn't allow the hosted provider you chose. Please try again.",
            )
        } else {
            concat!(
                "The local AI isn't responding, and this life doesn't ",
                "allow external services. Please try again.",
            )
        };
        FailureResult {
            action: FailureAction::Stop,
            failure_mode: Some("F1".to_owned()),
            plain_language: plain_language.to_owned(),
            is_recoverable: false,
            severity: FailureSeverity::Stop,
            action_id,
            focus_id,
            metadata: None,
        }
    }

    fn handle_f2(
        &self,
        _msg: String,
        action_id: Option<String>,
        focus_id: Option<String>,
        retry_count: u32,
    ) -> FailureResult {
        let exhausted = retry_count >= MAX_RETRIES;
        if self.offers_escalation() {
            return FailureResult {
                action: FailureAction::OfferTier2,
                failure_mode: Some("F2".to_owned()),
                plain_language: if exhausted {
                    concat!(
                        "The result quality fell below standard repeatedly. ",
                        "Try using an external service? ",
                        "You can also keep the result.",
                    )
                    .to_owned()
                } else {
                    concat!(
                        "The result wasn't quite right. ",
                        "Want to try with an external service? ",
                        "You can also keep this result or try again.",
                    )
                    .to_owned()
                },
                is_recoverable: true,
                severity: if exhausted {
                    FailureSeverity::Require
                } else {
                    FailureSeverity::Suggest
                },
                action_id,
                focus_id,
                metadata: None,
            };
        }
        FailureResult {
            action: if exhausted {
                FailureAction::AwaitUser
            } else {
                FailureAction::Retry
            },
            failure_mode: Some("F2".to_owned()),
            plain_language: if exhausted {
                concat!(
                    "The local model output quality fell below standard repeatedly. ",
                    "You can review the output or try again.",
                )
                .to_owned()
            } else {
                "The result wasn't quite right. Trying again. You can keep this result instead."
                    .to_owned()
            },
            is_recoverable: true,
            severity: if exhausted {
                FailureSeverity::Require
            } else {
                FailureSeverity::Suggest
            },
            action_id,
            focus_id,
            metadata: None,
        }
    }

    /// `hosted`: the call that kept failing was a hosted provider's (F10).
    /// items.id=831 (decisions.id=925): that provider is already external, so
    /// "Switch to an external service" is never offered for it, whatever the
    /// ceiling; the run parks for the user (Try again, or a different provider
    /// where the surface has one). The executor replaces this fallback text
    /// with the final-failure message (final_failure.rs) once it knows the
    /// provider. A local failure (F1) still offers the external service.
    /// A local stall (NET-3): offered the external tier where the step may
    /// use it, otherwise paused for the user with the error's own message.
    fn escalate_stall(
        &self,
        msg: String,
        action_id: Option<String>,
        focus_id: Option<String>,
    ) -> FailureResult {
        if self.offers_escalation() {
            return FailureResult {
                action: FailureAction::OfferTier2,
                failure_mode: Some("F1".to_owned()),
                plain_language: concat!(
                    "The local AI stopped responding. ",
                    "Please try again, or use an external service.",
                )
                .to_owned(),
                is_recoverable: true,
                severity: FailureSeverity::Require,
                action_id,
                focus_id,
                metadata: None,
            };
        }
        FailureResult {
            action: FailureAction::AwaitUser,
            failure_mode: Some("F1".to_owned()),
            plain_language: msg,
            is_recoverable: true,
            severity: FailureSeverity::Stop,
            action_id,
            focus_id,
            metadata: None,
        }
    }

    fn escalate_failed_retry(
        &self,
        mode: &str,
        action_id: Option<String>,
        focus_id: Option<String>,
        hosted: bool,
    ) -> FailureResult {
        if hosted {
            return FailureResult {
                action: FailureAction::AwaitUser,
                failure_mode: Some(mode.to_owned()),
                plain_language: "This step failed repeatedly and has been paused.".to_owned(),
                is_recoverable: true,
                severity: FailureSeverity::Stop,
                action_id,
                focus_id,
                metadata: None,
            };
        }
        if self.offers_escalation() {
            return FailureResult {
                action: FailureAction::OfferTier2,
                failure_mode: Some(mode.to_owned()),
                plain_language: concat!(
                    "This step has failed repeatedly. ",
                    "Please try again, or use an external service.",
                )
                .to_owned(),
                is_recoverable: true,
                severity: FailureSeverity::Require,
                action_id,
                focus_id,
                metadata: None,
            };
        }
        FailureResult {
            action: FailureAction::AwaitUser,
            failure_mode: Some(mode.to_owned()),
            plain_language: concat!(
                "This step failed repeatedly and has been paused. ",
                "Please try again.",
            )
            .to_owned(),
            is_recoverable: true,
            severity: FailureSeverity::Stop,
            action_id,
            focus_id,
            metadata: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn handler(tier: u8) -> FailureHandler {
        // items.id=529: ExternalAccess::from_legacy_tier() is retired
        // (storage is string-native now) -- this test helper keeps its own
        // small numeric-literal conversion, same shape as tokens.rs's
        // minimal_step() and lifecycle.rs's parse-time conversion.
        let access = match tier {
            1 => ExternalAccess::LocalOnly,
            2 => ExternalAccess::AnonymousRequired,
            3 => ExternalAccess::Unrestricted,
            other => panic!("handler(): tier must be 1, 2, or 3, got {other}"),
        };
        FailureHandler::new(access)
    }

    fn err(variant: ConductorError) -> ConductorError {
        variant
    }

    /// items.id=1105: whatever fails on a step's own model, at every attempt
    /// and under every ceiling, nothing external is offered or named.
    #[test]
    fn a_step_on_its_own_model_never_offers_or_names_an_external_service() {
        let plain_language = || "The local AI isn't responding. Or use an external service.";
        let errors = [
            ConductorError::OllamaUnavailable {
                plain_language: plain_language().to_owned(),
            },
            ConductorError::OllamaTimeout {
                plain_language: "The local AI stopped responding. Please try again.".to_owned(),
            },
            ConductorError::OllamaGeneration {
                plain_language: "x".to_owned(),
            },
            ConductorError::OllamaLoadFailed {
                plain_language: "x".to_owned(),
            },
            ConductorError::ContextWindowExceeded {
                plain_language: plain_language().to_owned(),
            },
            ConductorError::QualityBelowFloor {
                plain_language: "x".to_owned(),
            },
        ];
        for tier in [1, 2, 3] {
            for error in &errors {
                for attempt in 0..=MAX_RETRIES {
                    let r = handler(tier).handle_own_model(error, None, None, attempt);
                    let text = r.plain_language.to_lowercase();
                    assert_ne!(r.action, FailureAction::OfferTier2, "{error:?}");
                    for word in ["external", "hosted", "provider", "cloud"] {
                        assert!(!text.contains(word), "{error:?} {attempt}: {text}");
                    }
                }
            }
            let load = &errors[3];
            let first = handler(tier).handle_own_model(load, None, None, 0);
            assert_eq!(first.action, FailureAction::Retry);
            let last = handler(tier).handle_own_model(load, None, None, MAX_RETRIES);
            assert_eq!(last.action, FailureAction::AwaitUser);
            assert_eq!(
                last.plain_language,
                crate::conductor::writing_profile::COULD_NOT_START
            );
        }
    }

    // -- F_SYSTEM ------------------------------------------------------------

    #[test]
    fn f_system_taxonomy_integrity() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::TaxonomyIntegrity {
                plain_language: "bad".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Stop);
        assert_eq!(r.failure_mode.as_deref(), Some("F_SYSTEM"));
        assert!(!r.is_recoverable);
        assert_eq!(r.severity, FailureSeverity::Stop);
    }

    #[test]
    fn f_system_disclosure_log_write() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::DisclosureLogWrite {
                plain_language: "audit fail".to_owned(),
            }),
            Some("s1"),
            Some("f1"),
            0,
        );
        assert_eq!(r.failure_mode.as_deref(), Some("F_SYSTEM"));
        assert!(!r.is_recoverable);
        assert_eq!(r.action_id.as_deref(), Some("s1"));
        assert_eq!(r.focus_id.as_deref(), Some("f1"));
    }

    // -- F1 ------------------------------------------------------------------

    #[test]
    fn f1_unavailable_tier1_stops() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::OllamaUnavailable {
                plain_language: "down".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Stop);
        assert!(!r.is_recoverable);
        assert!(r.plain_language.contains("doesn't allow external services"));
    }

    #[test]
    fn f1_unavailable_tier2_offers_tier2() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::OllamaUnavailable {
                plain_language: "down".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::OfferTier2);
        assert_eq!(r.failure_mode.as_deref(), Some("F1"));
    }

    /// NET-3: a local timeout is now a stall (no progress for the whole
    /// limit), so starting the generation again from scratch would only wait
    /// as long again. It is not retried, at any count.
    #[test]
    fn f1_timeout_is_not_retried() {
        for tier in [1, 2] {
            let h = handler(tier);
            for count in [0, 2] {
                let r = h.handle(
                    &err(ConductorError::OllamaTimeout {
                        plain_language: "timeout".to_owned(),
                    }),
                    None,
                    None,
                    count,
                );
                assert_ne!(r.action, FailureAction::Retry, "tier {tier}, try {count}");
                assert_eq!(r.failure_mode.as_deref(), Some("F1"));
            }
        }
    }

    #[test]
    fn f1_timeout_escalates_at_max_tier1() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::OllamaTimeout {
                plain_language: "timeout".to_owned(),
            }),
            None,
            None,
            MAX_RETRIES,
        );
        assert_eq!(r.action, FailureAction::AwaitUser);
        assert_eq!(r.failure_mode.as_deref(), Some("F1"));
    }

    #[test]
    fn f1_timeout_escalates_at_max_tier2() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::OllamaTimeout {
                plain_language: "timeout".to_owned(),
            }),
            None,
            None,
            MAX_RETRIES,
        );
        assert_eq!(r.action, FailureAction::OfferTier2);
    }

    /// Nothing can answer a question about switching services (no control
    /// exists), so neither message asks one, and an external service is named
    /// only where the Focus may use one.
    #[test]
    fn local_failures_name_an_external_service_only_where_allowed() {
        let stall = ConductorError::OllamaTimeout {
            plain_language: "The local AI stopped responding. Please try again.".to_owned(),
        };
        let repeated = ConductorError::OllamaGeneration {
            plain_language: "x".to_owned(),
        };
        for (tier, external) in [(1, false), (2, true)] {
            let h = handler(tier);
            for r in [
                h.handle(&stall, None, None, 0),
                h.handle(&repeated, None, None, MAX_RETRIES),
            ] {
                assert!(!r.plain_language.contains('?'), "{}", r.plain_language);
                assert!(r.plain_language.contains("try again"));
                assert_eq!(
                    r.plain_language.contains("external service"),
                    external,
                    "tier {tier}: {}",
                    r.plain_language
                );
            }
        }
    }

    #[test]
    fn f1_invalid_request_stops() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::OllamaInvalidRequest {
                plain_language: "bad req".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Stop);
        assert!(!r.is_recoverable);
    }

    // -- F2 ------------------------------------------------------------------

    #[test]
    fn f2_first_attempt_tier1_retries() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::QualityBelowFloor {
                plain_language: "low".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Retry);
        assert_eq!(r.severity, FailureSeverity::Suggest);
    }

    #[test]
    fn f2_exhausted_tier1_awaits_user() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::QualityBelowFloor {
                plain_language: "low".to_owned(),
            }),
            None,
            None,
            MAX_RETRIES,
        );
        assert_eq!(r.action, FailureAction::AwaitUser);
        assert_eq!(r.severity, FailureSeverity::Require);
    }

    #[test]
    fn f2_first_attempt_tier2_offers_tier2() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::QualityBelowFloor {
                plain_language: "low".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::OfferTier2);
        assert_eq!(r.severity, FailureSeverity::Suggest);
    }

    #[test]
    fn f2_exhausted_tier2_offers_tier2_require() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::QualityBelowFloor {
                plain_language: "low".to_owned(),
            }),
            None,
            None,
            MAX_RETRIES,
        );
        assert_eq!(r.action, FailureAction::OfferTier2);
        assert_eq!(r.severity, FailureSeverity::Require);
    }

    // -- F3-F9 ---------------------------------------------------------------

    #[test]
    fn f3_context_window_offers_compact() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::ContextWindowExceeded {
                plain_language: "too long".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::OfferCompact);
        assert_eq!(r.failure_mode.as_deref(), Some("F3"));
    }

    #[test]
    fn f4_privacy_gate_blocked_awaits_user() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::PrivacyGateBlocked {
                plain_language: "blocked".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::AwaitUser);
        assert_eq!(r.severity, FailureSeverity::Stop);
    }

    #[test]
    fn f4_content_promotion_blocked_awaits_user() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::ContentPromotionBlocked {
                plain_language: "blocked".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::AwaitUser);
        assert_eq!(r.failure_mode.as_deref(), Some("F4"));
    }

    #[test]
    fn f5_security_flag_stops() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::SecurityCheckerFlag {
                plain_language: "flagged".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Stop);
        assert!(!r.is_recoverable);
    }

    #[test]
    fn f7_personal_db_not_found_stops() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::PersonalDbNotFound {
                plain_language: "missing".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Stop);
        assert!(!r.is_recoverable);
        assert_eq!(r.failure_mode.as_deref(), Some("F7"));
    }

    #[test]
    fn f8_snapshot_write_degrades() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::SnapshotWrite {
                plain_language: "disk full".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Degrade);
        assert_eq!(r.severity, FailureSeverity::Suggest);
        assert!(r.plain_language.contains("progress checkpoint"));
    }

    #[test]
    fn f9_loop_detected_stops() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::LoopDetected {
                plain_language: "loop".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Stop);
        assert!(!r.is_recoverable);
        assert!(r.plain_language.contains("detected a loop"));
    }

    // -- F10 -----------------------------------------------------------------

    #[test]
    fn f10_missing_api_key_awaits_user() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::MissingApiKey {
                plain_language: "no key".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::AwaitUser);
        assert_eq!(r.failure_mode.as_deref(), Some("F10"));
    }

    #[test]
    fn f10_rate_limit_retries_with_suggest() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::ProviderRateLimit {
                plain_language: "429".to_owned(),
                retry_after_secs: None,
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Retry);
        assert_eq!(r.severity, FailureSeverity::Suggest);
        assert!(r.metadata.is_none(), "no Retry-After means no metadata");
    }

    /// items.id=710: a provider's Retry-After reaches the retry loop as data.
    #[test]
    fn f10_rate_limit_carries_retry_after_in_metadata() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::ProviderRateLimit {
                plain_language: "429".to_owned(),
                retry_after_secs: Some(7),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Retry);
        let secs = r
            .metadata
            .as_ref()
            .and_then(|m| m.get(RETRY_AFTER_METADATA_KEY))
            .and_then(|v| v.as_u64());
        assert_eq!(secs, Some(7));
    }

    /// items.id=710: a spend-gate block parks the run for the user and
    /// carries its code and parameters as data, never as prose.
    #[test]
    fn f10_spend_block_parks_with_code_and_params() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::SpendBlock {
                plain_language: "spend_block.limit_reached".to_owned(),
                params: serde_json::json!({
                    "code": "spend_block.limit_reached",
                    "spent": 4_900_000,
                    "limit": 5_000_000
                }),
            }),
            Some("step-1"),
            Some("focus-1"),
            0,
        );
        assert_eq!(r.action, FailureAction::AwaitUser);
        assert_eq!(r.severity, FailureSeverity::Require);
        assert_eq!(r.failure_mode.as_deref(), Some("F10"));
        assert!(r.is_recoverable);
        let m = r.metadata.expect("metadata");
        assert_eq!(m["code"], "spend_block.limit_reached");
        assert_eq!(m["spent"], 4_900_000);
        assert_eq!(m["limit"], 5_000_000);
        // Never retried, whatever the retry count.
        let again = h.handle(
            &err(ConductorError::SpendBlock {
                plain_language: "spend_block.consent_required".to_owned(),
                params: serde_json::json!({"code": "spend_block.consent_required"}),
            }),
            None,
            None,
            MAX_RETRIES,
        );
        assert_eq!(again.action, FailureAction::AwaitUser);
    }

    #[test]
    fn f10_rate_limit_escalates_at_max() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::ProviderRateLimit {
                plain_language: "429".to_owned(),
                retry_after_secs: Some(1),
            }),
            None,
            None,
            MAX_RETRIES,
        );
        // items.id=831: the failed provider is already external, so the
        // exhausted result never offers "Switch to an external service".
        assert_eq!(r.action, FailureAction::AwaitUser);
        assert_eq!(r.failure_mode.as_deref(), Some("F10"));
        assert!(r.is_recoverable);
        assert!(!r.plain_language.contains('['), "{}", r.plain_language);
    }

    #[test]
    fn a_hosted_exhaustion_never_offers_an_external_service_at_any_ceiling() {
        for tier in [1, 2, 3] {
            let h = handler(tier);
            for e in [
                ConductorError::ProviderRateLimit {
                    plain_language: "429".to_owned(),
                    retry_after_secs: None,
                },
                ConductorError::ProviderTimeout {
                    plain_language: "t".to_owned(),
                },
                ConductorError::ProviderUnavailable {
                    plain_language: "u".to_owned(),
                },
            ] {
                let r = h.handle(&e, Some("s"), Some("f"), MAX_RETRIES);
                assert_eq!(r.action, FailureAction::AwaitUser, "tier {tier}");
                assert_eq!(r.action_id.as_deref(), Some("s"));
                assert_eq!(r.focus_id.as_deref(), Some("f"));
            }
        }
    }

    #[test]
    fn f10_provider_timeout_retries() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::ProviderTimeout {
                plain_language: "timeout".to_owned(),
            }),
            None,
            None,
            1,
        );
        assert_eq!(r.action, FailureAction::Retry);
        assert_eq!(r.severity, FailureSeverity::Require);
    }

    #[test]
    fn f10_generic_provider_awaits_user() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::Provider {
                plain_language: "oops".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::AwaitUser);
        assert_eq!(r.failure_mode.as_deref(), Some("F10"));
    }

    // -- handle_unexpected ---------------------------------------------------

    #[test]
    fn handle_unexpected_stops_non_recoverable() {
        let h = handler(1);
        let r = h.handle_unexpected(Some("s1"), Some("f1"));
        assert_eq!(r.action, FailureAction::Stop);
        assert_eq!(r.failure_mode.as_deref(), Some("F_UNEXPECTED"));
        assert!(!r.is_recoverable);
        assert!(r.plain_language.contains("unexpected happened"));
        assert_eq!(r.action_id.as_deref(), Some("s1"));
        assert_eq!(r.focus_id.as_deref(), Some("f1"));
    }

    // -- action_id / focus_id threading ----------------------------------------

    #[test]
    fn step_and_focus_id_threaded_through() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::LoopDetected {
                plain_language: "loop".to_owned(),
            }),
            Some("step-42"),
            Some("focus-7"),
            0,
        );
        assert_eq!(r.action_id.as_deref(), Some("step-42"));
        assert_eq!(r.focus_id.as_deref(), Some("focus-7"));
    }

    // -- New variants --------------------------------------------------------

    #[test]
    fn f4_voice_profile_contamination_stops() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::VoiceProfileContamination {
                plain_language: "pii detected in voice profile".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Stop);
        assert_eq!(r.failure_mode.as_deref(), Some("F4"));
        assert!(!r.is_recoverable);
        assert_eq!(r.severity, FailureSeverity::Stop);
    }

    #[test]
    fn f10_missing_qr_hosted_config_awaits_user() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::MissingQrHostedConfig {
                plain_language: "no external provider configured".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::AwaitUser);
        assert_eq!(r.failure_mode.as_deref(), Some("F10"));
        assert!(r.is_recoverable);
        assert_eq!(r.severity, FailureSeverity::Require);
    }

    #[test]
    fn f10_provider_excluded_by_ceiling_awaits_user() {
        let h = handler(2);
        let r = h.handle(
            &err(ConductorError::ProviderExcludedByCeiling {
                plain_language: "excluded".to_owned(),
            }),
            Some("s1"),
            Some("f1"),
            0,
        );
        assert_eq!(r.action, FailureAction::AwaitUser);
        assert_eq!(r.failure_mode.as_deref(), Some("F10"));
        assert!(r.is_recoverable);
        assert_eq!(r.severity, FailureSeverity::Require);
        assert_eq!(r.plain_language, "excluded");
    }

    // -- escalation_available (items.id=692) ---------------------------------
    //
    // The three offer-to-escalate sites must not offer an escalation that
    // provider selection will refuse (hosted provider excluded by the
    // ceiling), but must keep offering when nothing is refused -- including
    // for a user with no provider set up, whose accepted offer re-runs the
    // step and reaches the F10 setup guidance.

    fn handler_excluded(access: ExternalAccess) -> FailureHandler {
        FailureHandler::with_escalation(access, false)
    }

    fn f1_unavailable() -> ConductorError {
        ConductorError::OllamaUnavailable {
            plain_language: "down".to_owned(),
        }
    }

    /// An F1 error that is retried and so reaches the failed-retry
    /// escalation. (A timeout no longer is, NET-3.)
    fn f1_generation() -> ConductorError {
        ConductorError::OllamaGeneration {
            plain_language: "generation".to_owned(),
        }
    }

    fn f2_quality() -> ConductorError {
        ConductorError::QualityBelowFloor {
            plain_language: "low".to_owned(),
        }
    }

    #[test]
    fn excluded_by_ceiling_suppresses_offer_at_f1_unavailable() {
        let r = handler_excluded(ExternalAccess::AnonymousRequired).handle(
            &f1_unavailable(),
            None,
            None,
            0,
        );
        assert_ne!(r.action, FailureAction::OfferTier2);
        assert_eq!(r.action, FailureAction::Stop);
    }

    #[test]
    fn f1_unavailable_suppressed_by_ceiling_names_the_setting() {
        let r = handler_excluded(ExternalAccess::AnonymousRequired).handle(
            &f1_unavailable(),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Stop);
        assert!(!r.is_recoverable);
        assert_eq!(r.severity, FailureSeverity::Stop);
        assert_eq!(r.failure_mode.as_deref(), Some("F1"));
        assert_eq!(
            r.plain_language,
            "The local AI isn't responding, and the setting 'Where this Focus can send \
             things' doesn't allow the hosted provider you chose. Please try again."
        );
    }

    #[test]
    fn f1_unavailable_local_only_keeps_its_existing_text() {
        // Same text whether or not escalation_available is set: LocalOnly
        // never offers escalation.
        for available in [true, false] {
            let r = FailureHandler::with_escalation(ExternalAccess::LocalOnly, available).handle(
                &f1_unavailable(),
                None,
                None,
                0,
            );
            assert_eq!(r.action, FailureAction::Stop);
            assert!(!r.is_recoverable);
            assert_eq!(
                r.plain_language,
                "The local AI isn't responding, and this life doesn't \
                 allow external services. Please try again."
            );
        }
    }

    #[test]
    fn f1_unavailable_offer_path_is_unchanged() {
        let r = FailureHandler::with_escalation(ExternalAccess::AnonymousRequired, true).handle(
            &f1_unavailable(),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::OfferTier2);
        assert!(r.is_recoverable);
        assert_eq!(r.severity, FailureSeverity::Require);
        assert_eq!(r.plain_language, "down");
    }

    #[test]
    fn f2_and_failed_retry_fallthrough_texts_unchanged_when_suppressed() {
        // items.id=695: only F1 makes a false claim when the offer is
        // suppressed by the ceiling; these fall-through texts stay as-is.
        let h = handler_excluded(ExternalAccess::AnonymousRequired);

        let f2_first = h.handle(&f2_quality(), None, None, 0);
        assert_eq!(f2_first.action, FailureAction::Retry);
        assert_eq!(
            f2_first.plain_language,
            "The result wasn't quite right. Trying again. You can keep this result instead."
        );

        let f2_exhausted = h.handle(&f2_quality(), None, None, MAX_RETRIES);
        assert_eq!(f2_exhausted.action, FailureAction::AwaitUser);
        assert_eq!(
            f2_exhausted.plain_language,
            "The local model output quality fell below standard repeatedly. \
             You can review the output or try again."
        );

        let retry_exhausted = h.handle(&f1_generation(), None, None, MAX_RETRIES);
        assert_eq!(retry_exhausted.action, FailureAction::AwaitUser);
        assert_eq!(
            retry_exhausted.plain_language,
            "This step failed repeatedly and has been paused. Please try again."
        );
    }

    #[test]
    fn excluded_by_ceiling_suppresses_offer_at_f2() {
        let h = handler_excluded(ExternalAccess::AnonymousRequired);
        for retry_count in [0, MAX_RETRIES] {
            let r = h.handle(&f2_quality(), None, None, retry_count);
            assert_ne!(
                r.action,
                FailureAction::OfferTier2,
                "retry_count={retry_count}"
            );
        }
    }

    #[test]
    fn excluded_by_ceiling_suppresses_offer_at_failed_retry_escalation() {
        let r = handler_excluded(ExternalAccess::AnonymousRequired).handle(
            &f1_generation(),
            None,
            None,
            MAX_RETRIES,
        );
        assert_ne!(r.action, FailureAction::OfferTier2);
        assert_eq!(r.action, FailureAction::AwaitUser);
    }

    #[test]
    fn unrestricted_with_no_preference_still_offers_at_all_three_sites() {
        // escalation_available stays true when nothing is excluded -- an
        // unconfigured user is not refused anything, selection just has
        // nothing to pick yet.
        let h = FailureHandler::with_escalation(ExternalAccess::Unrestricted, true);
        assert_eq!(
            h.handle(&f1_unavailable(), None, None, 0).action,
            FailureAction::OfferTier2
        );
        assert_eq!(
            h.handle(&f2_quality(), None, None, 0).action,
            FailureAction::OfferTier2
        );
        assert_eq!(
            h.handle(&f1_generation(), None, None, MAX_RETRIES).action,
            FailureAction::OfferTier2
        );
    }

    #[test]
    fn local_only_never_offers_even_when_escalation_available() {
        let h = FailureHandler::with_escalation(ExternalAccess::LocalOnly, true);
        assert_ne!(
            h.handle(&f1_unavailable(), None, None, 0).action,
            FailureAction::OfferTier2
        );
    }

    #[test]
    fn f_system_tier_boundary_violation_stops() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::TierBoundaryViolation {
                plain_language: "step requires tier 2, life permits tier 1".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Stop);
        assert_eq!(r.failure_mode.as_deref(), Some("F_SYSTEM"));
        assert!(!r.is_recoverable);
    }

    #[test]
    fn f_system_insecure_keychain_stops() {
        let h = handler(1);
        let r = h.handle(
            &err(ConductorError::InsecureKeychain {
                plain_language: "platform keychain is plaintext".to_owned(),
            }),
            None,
            None,
            0,
        );
        assert_eq!(r.action, FailureAction::Stop);
        assert_eq!(r.failure_mode.as_deref(), Some("F_SYSTEM"));
        assert!(!r.is_recoverable);
    }
}
