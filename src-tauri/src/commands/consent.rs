// src-tauri/src/commands/consent.rs
//
// Group 2 — Consent and privacy gates.
// Commands: submit_consent_decision, submit_floor_consent_decision,
//           submit_element_consent_decision, submit_extract_confirm.
//
// submit_consent_decision: records a Gate 3 cross-tier promotion decision.
//   The frontend receives a consent_request push event, presents the UI,
//   then calls this command with the user's decision.
//   decision: "approved" | "declined"
//   Writes to consent_decisions table via write_consent_decision() (D6-352).
//
// submit_floor_consent_decision: records a floor abstraction clamping decision.
//   The frontend receives a floor_consent_request push event, presents the UI,
//   then calls this command with the user's decision and tier.
//   decision: "proceed" | "cancel"
//   If save_preference is true, writes floor_consent_preference to
//   personas.extra_metadata in shared.db (D5-152 scoped consent record).
//   Writes to consent_decisions table via write_floor_consent_decision() (D6-352).
//
// submit_element_consent_decision: records per-element Privacy Guardian decisions
//   (D6-362). The frontend serializes Vec<ElementDecision> to JSON and passes it
//   as decisions_json -- the IPC boundary carries a plain String, keeping the
//   command layer free of Conductor type imports.
//   Writes to consent_decisions table via write_element_consent_decisions()
//   (D6-362, items.id=37) -- one row per element, decision_type='element_consent'.
//
// submit_extract_confirm: processes user decisions for extracted personal field
//   candidates (item 20). Validates, writes confirmed fields to personal.db,
//   marks candidates decided, then sets status='complete'.
//
// submit_friction_gate_decision (items.id=92): processes the user's proceed/
//   cancel decision after commands::persona::update_focus_settings returned
//   a FrictionGateDetail-shaped Err. Unlike the run-scoped consent commands
//   above, this decision has no FocusRun to anchor to -- it is recorded in
//   shared.db's focus_settings_friction_decisions (shared_002.sql), a
//   sibling table to focus_settings, not outputs.db's consent_decisions.
//   See shared_002.sql's header for why that table was rejected for this
//   purpose. On decision="proceed", this command both records the decision
//   AND applies the originally-requested settings change (mirrors
//   submit_extract_confirm's record-plus-follow-through shape) -- the
//   frontend never calls update_focus_settings a second time itself.
//
// get_pending_cross_persona_confirmations: pre-Focus-start query for the
//   Cross-Persona Data Provenance confirmation flow (decisions.id=546,
//   decisions.id=639, items.id=27). Called by the frontend BEFORE
//   FocusRun::new() -- entirely outside FocusRun/Conductor, per decisions.id=639's
//   explicit rejection of new pause/resume machinery inside the engine for what
//   is fundamentally a pre-run gate. Returns the persona's pending
//   cross_persona_export=true facts (IPC-safe projection -- field_value is
//   never included, mirrors commands/personal.rs's no-raw-values convention).
//   The frontend shows a confirmation UI, then passes the user's confirmed
//   fact IDs to submit_focus_run's confirmed_cross_persona_fact_ids field.
//   This decision is per-session and NOT persisted to any table (decisions.id=546:
//   "per-session, non-persisted") -- there is no submit_ command here writing
//   a decision record, unlike the other consent commands in this file.
//
// All commands are fire-and-respond: no direct signalling into the background
// task. What a resumed run reads (items.id=923, F2 and F3): the element_consent
// rows, through gate3's prior-decision partition (by run and fact key) and the
// outbound review (by span id). The run-level decision_type 'gate3' row that
// submit_consent_decision writes is NOT read by lifecycle or the executor.
// (get_pending_cross_persona_confirmations is a plain read query -- no
// consent_decisions write, since the decision it informs is carried as data
// into submit_focus_run's request rather than persisted.)

use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::State;

use crate::api_chat::review::ReviewRegistry;
use crate::auth::registry::{key_hex, KeyRegistry};
use crate::commands::persona::PrivacyPreference;
use crate::conductor::extract;
use crate::conductor::privacy::types::{ExtractConfirmDecision, Gate3ReviewResult};
use crate::conductor::privacy::PrivacyGateway;
use crate::persistence::disclosure_log_store::SqliteDisclosureLogger;
use crate::persistence::focus_settings_store;
use crate::persistence::output_store;
use crate::persistence::output_store::{get_focus_run_status, set_focus_run_status};
use crate::persistence::personal_store;
use crate::providers::utils::now;

// ---------------------------------------------------------------------------
// Request / response structs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Type)]
pub struct SubmitConsentDecisionRequest {
    pub run_id: String,
    /// items.id=638: never read from the webview; the command fills it from
    /// the session before anything else.
    #[serde(skip)]
    pub user_id: String,
    pub persona_id: String,
    /// "approved" | "declined"
    pub decision: String,
}

#[derive(Debug, Deserialize, Type)]
pub struct SubmitFloorConsentDecisionRequest {
    pub run_id: String,
    /// items.id=638: never read from the webview; the command fills it from
    /// the session before anything else.
    #[serde(skip)]
    pub user_id: String,
    pub persona_id: String,
    pub abstraction_tier: i32,
    /// "proceed" | "cancel"
    pub decision: String,
    /// If true, saves as standing floor consent preference (D5-152).
    pub save_preference: bool,
}

#[derive(Debug, Deserialize, Type)]
pub struct SubmitElementConsentDecisionRequest {
    pub run_id: String,
    /// items.id=638: never read from the webview; the command fills it from
    /// the session before anything else.
    #[serde(skip)]
    pub user_id: String,
    pub persona_id: String,
    /// JSON-serialized Vec<ElementDecision> produced by the frontend.
    /// Expected shape per element:
    ///   { "span_id": string, "decision": "generalize"|"keep_private"|"release_original",
    ///     "suggestion_text": string|null, "user_modified_text": string|null }
    /// The command layer does not deserialize this -- it is passed through to
    /// write_element_consent_decisions() as-is (D6-362 IPC boundary rule).
    pub decisions_json: String,
}

#[derive(Debug, Deserialize, Type)]
pub struct SubmitExtractConfirmRequest {
    pub run_id: String,
    /// items.id=638: never read from the webview; the command fills it from
    /// the session before anything else.
    #[serde(skip)]
    pub user_id: String,
    pub persona_id: String,
    /// JSON-serialized Vec<ExtractConfirmDecision>.
    /// Shape per element:
    ///   { "candidate_id": i64, "confirmed": bool,
    ///     "extracted_value": string, "confirmed_value": string|null }
    /// confirmed_value must be non-null when confirmed==true.
    pub decisions_json: String,
}

#[derive(Debug, Deserialize, Type)]
pub struct GetPendingCrossPersonaConfirmationsRequest {
    /// items.id=638: never read from the webview; the command fills it from
    /// the session before anything else.
    #[serde(skip)]
    pub user_id: String,
    pub persona_id: String,
}

/// items.id=501 slice 2 (decisions.id=846 addendum Q5 follow-up): the copy
/// review's fixed gate parameters -- see request_chat_copy_gate3_review's
/// doc comment for the reasoning. Named so a test can pin them.
pub(crate) const COPY_REVIEW_TARGET_TIER: u8 = 1;
pub(crate) const COPY_REVIEW_DESTINATION_RISK: u8 = 3;

/// items.id=416 (decisions.id=766): a native copy gesture on ChatPane's
/// message transcript -- content_text is the concatenated text of whatever
/// the user selected (one message or a span across several), supplied
/// directly by the frontend rather than looked up by message_id, since a
/// cross-message selection has no single message row to read from.
#[derive(Debug, Deserialize, Type)]
pub struct RequestChatCopyGate3ReviewRequest {
    /// items.id=638: never read from the webview; the command fills it from
    /// the session before anything else.
    #[serde(skip)]
    pub user_id: String,
    pub persona_id: String,
    pub content_text: String,
}

/// items.id=92 -- the user's proceed/cancel answer to a FrictionGateDetail
/// the frontend received from a blocked update_focus_settings call.
///
/// original_request carries the FULL originally-attempted settings change
/// (not just the two gate-relevant fields) so that on decision="proceed"
/// this command can apply the whole update in one call -- a real settings
/// screen may bundle a gate-tripping field change together with
/// non-gate-tripping ones (e.g. privacy_tier loosening alongside a
/// context_flow change), and both must land together, not in two separate
/// writes the frontend has to sequence itself.
#[derive(Debug, Deserialize, Type)]
pub struct SubmitFrictionGateDecisionRequest {
    /// "proceed" | "cancel"
    pub decision: String,
    /// items.id=638: the nonce from the FrictionGateDetail this answers.
    pub nonce: String,
    pub original_request: crate::commands::persona::UpdateFocusSettingsRequest,
}

/// IPC-safe projection of an entity_facts row pending cross-Persona
/// confirmation (decisions.id=546, decisions.id=639, items.id=27).
/// field_value is intentionally absent -- mirrors PersonalFieldInfo's
/// no-raw-values convention in commands/personal.rs.
#[derive(Debug, Serialize, Type)]
pub struct PendingCrossPersonaFact {
    /// entity_facts.id -- pass this back in
    /// SubmitFocusRunRequest.confirmed_cross_persona_fact_ids for any fact
    /// the user approves.
    pub fact_id: String,
    pub entity_id: Option<String>,
    pub field_name: String,
    pub sensitivity: String,
    /// The Persona instance this fact originated in (decisions.id=546).
    /// Always Some for a row with cross_persona_export=true -- the DB CHECK
    /// constraint on entity_facts (personal_001.sql) guarantees this.
    pub origin_persona_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
pub async fn submit_consent_decision(
    mut request: SubmitConsentDecisionRequest,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    output_store::write_consent_decision(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
        &request.decision,
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn submit_floor_consent_decision(
    mut request: SubmitFloorConsentDecisionRequest,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    // Write the decision record to consent_decisions in outputs.db.
    output_store::write_floor_consent_decision(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
        request.abstraction_tier,
        &request.decision,
        request.save_preference,
    )
    .await
    .map_err(|e| e.to_string())?;

    // If user chose to save, write the standing preference to the Persona's
    // encrypted personal.db (D5-152; items.id=661 moved it out of shared.db).
    // Scoped to abstraction_tier -- not a blanket consent.
    if request.save_preference && request.decision == "proceed" {
        personal_store::write_floor_consent_preference(
            &request.user_id,
            &request.persona_id,
            &key_hex_str,
            request.abstraction_tier,
        )
        .await
        .map_err(|e| e.to_string())?;
    }

    Ok(())
}

/// items.id=952 (rider G3-6): what recording the review's answers reports back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ConsentRecorded {
    /// How many "remember this" answers could not be saved for next time. The
    /// answers were used for this request; 0 when everything was remembered.
    pub remember_failed: u32,
}

#[tauri::command]
#[specta::specta]
pub async fn submit_element_consent_decision(
    mut request: SubmitElementConsentDecisionRequest,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<ConsentRecorded, String> {
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let remember_failed = output_store::write_element_consent_decisions(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
        &request.decisions_json,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(ConsentRecorded { remember_failed })
}

/// items.id=92 -- process the user's proceed/cancel answer to a friction-gate
/// block returned by commands::persona::update_focus_settings.
///
/// On "cancel": records the decision only. No settings change is applied --
/// the Focus keeps its prior settings exactly as they were.
///
/// On "proceed": records the decision, THEN applies original_request via
/// focus_settings_store::update_focus_settings directly (NOT by calling
/// commands::persona::update_focus_settings again, which would immediately
/// re-trip the same gate check this command exists to get past). Both
/// writes happen in this one call -- the frontend does not make a second
/// settings-update request itself.
///
/// Re-validates original_request's tier bounds before applying, mirroring
/// update_focus_settings's own guard -- this command is a second entry
/// point into the same mutation and must not skip a check the first entry
/// point enforces, even though the friction-gate values themselves were
/// already validated once when update_focus_settings first computed them.
#[tauri::command]
#[specta::specta]
pub async fn submit_friction_gate_decision(
    request: SubmitFrictionGateDecisionRequest,
    pool: State<'_, sqlx::SqlitePool>,
    key_registry: State<'_, KeyRegistry>,
) -> Result<Option<crate::commands::persona::FocusInfo>, String> {
    // items.id=1047 (D3): both answers write (an audit row; "proceed" also the
    // settings), so the decision needs a signed-in account and a writer lease,
    // like update_focus_settings, the first entry point of the same change.
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    if !matches!(request.decision.as_str(), "proceed" | "cancel") {
        return Err(format!(
            "decision must be 'proceed' or 'cancel', got '{}'",
            request.decision
        ));
    }

    let orig = &request.original_request;

    // items.id=638: the decision answers one refused change of a Persona the
    // session's account belongs to, once: the nonce update_focus_settings
    // issued with it (commands/friction_nonce.rs). Checked before anything
    // is read or written.
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    crate::auth::session::require_persona_of(&pool, &user_id, &orig.persona_id).await?;
    if !crate::commands::friction_nonce::take(&user_id, orig, &request.nonce) {
        return Err(crate::commands::friction_nonce::NONCE_REFUSED.to_owned());
    }

    // Re-read current settings for the audit record's existing_* columns and
    // to recompute which dimension(s) actually trip the gate -- do not trust
    // a frontend-supplied FrictionGateDetail, since settings could have
    // changed between the original blocked call and this decision.
    let existing =
        focus_settings_store::get_focus_settings(&pool, &orig.persona_id, &orig.focus_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "not_found".to_string())?;

    let privacy_would_loosen = orig
        .privacy_tier
        .map(|t| t.as_i32() > existing.privacy_tier)
        .unwrap_or(false);
    let moves_to_protected = orig
        .focus_profile
        .as_deref()
        .map(|p| p == "protected" && existing.focus_profile != "protected")
        .unwrap_or(false);
    let max_permitted_tier_would_loosen = orig
        .max_permitted_tier
        .map(|t| t > existing.max_permitted_tier)
        .unwrap_or(false);

    focus_settings_store::record_friction_gate_decision(
        &pool,
        &orig.persona_id,
        &orig.focus_id,
        &request.decision,
        if privacy_would_loosen {
            orig.privacy_tier.map(PrivacyPreference::as_i32)
        } else {
            None
        },
        if moves_to_protected {
            orig.focus_profile.as_deref()
        } else {
            None
        },
        if max_permitted_tier_would_loosen {
            orig.max_permitted_tier
        } else {
            None
        },
        existing.privacy_tier,
        &existing.focus_profile,
        Some(existing.max_permitted_tier),
    )
    .await
    .map_err(|e| e.to_string())?;

    if request.decision == "cancel" {
        return Ok(None);
    }

    // decision == "proceed": apply the originally-requested change.
    // No manual bounds check needed for either tier field -- items.id=448
    // retyped max_permitted_tier to ExternalAccess and items.id=533 retyped
    // privacy_tier to PrivacyPreference, so an out-of-range value is
    // unrepresentable by construction for both (same reasoning already
    // applied to FailureHandler::new(), conductor/failure.rs).

    let s = focus_settings_store::update_focus_settings(
        &pool,
        &orig.persona_id,
        &orig.focus_id,
        orig.context_flow.as_deref(),
        orig.library_visibility.as_deref(),
        orig.privacy_tier.map(PrivacyPreference::as_i32),
        orig.max_permitted_tier,
        orig.focus_profile.as_deref(),
        None, // voice_override: not exposed in IPC surface v1
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok(Some(crate::commands::persona::FocusInfo {
        focus_id: s.focus_id,
        focus_profile: s.focus_profile,
        context_flow: s.context_flow,
        library_visibility: s.library_visibility,
        privacy_tier: PrivacyPreference::try_from(s.privacy_tier)?,
        max_permitted_tier: s.max_permitted_tier,
        updated_at: s.updated_at,
        // last_used: not exposed here -- SubmitFrictionGateDecisionRequest
        // has no user_id/key_hex (items.id=237 scoped last_used to
        // list_focuses/get_focus_settings/update_focus_settings only).
        last_used: None,
    }))
}

/// Process user decisions for extract-and-confirm candidates (item 20).
///
/// Validation: confirmed==true with confirmed_value==None rejects entire call
/// before any DB mutation (IPC contract violation).
///
/// Processing set: pending candidates + confirmed-but-unpersisted (crash-recovery
/// targets). Both are included so retries can complete interrupted work.
///
/// Write sequence per confirmed pending candidate:
///   1. get_candidate_fields()    -> read field_name + sensitivity from outputs.db
///   2. persist_confirmed_field() -> COMMIT personal.db (idempotent upsert)
///   3. mark_candidate_decided()  -> COMMIT outputs.db (sets confirmed_at)
///   4. set_persisted_at()        -> COMMIT outputs.db
///
/// Ordering rationale: personal.db write first so that on retry, if step 3/4
/// failed, we re-attempt an idempotent upsert rather than leaving candidate
/// marked decided with no persisted field.
///
/// After all decisions: verify no confirmed-but-unpersisted rows remain,
/// then set focus_runs.status='complete' and emit run_status_update.
#[tauri::command]
#[specta::specta]
pub async fn submit_extract_confirm(
    app_handle: tauri::AppHandle,
    mut request: SubmitExtractConfirmRequest,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    use tauri::Emitter;

    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    // Verify run is in the expected state.
    let status = get_focus_run_status(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
    )
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| "not_found".to_string())?;

    if status != "awaiting_extract_confirm" {
        return Err(format!(
            "run {} is not awaiting_extract_confirm (status: {})",
            request.run_id, status
        ));
    }

    // Deserialize decisions.
    let decisions: Vec<ExtractConfirmDecision> = serde_json::from_str(&request.decisions_json)
        .map_err(|e| format!("decisions_json parse error: {e}"))?;

    // Validation pass: reject entire call before any DB mutation.
    for d in &decisions {
        if d.confirmed && d.confirmed_value.is_none() {
            return Err(format!(
                "candidate {} has confirmed=true but confirmed_value is None \
                 -- call rejected (IPC contract violation)",
                d.candidate_id
            ));
        }
    }

    // Build processing set: pending candidates + confirmed-but-unpersisted
    // (crash-recovery targets). Both need work; idempotency handles safe retry.
    let pending_candidates = extract::load_pending_candidates(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
    )
    .await
    .map_err(|e| e.to_string())?;

    let unrecovered_before = extract::load_unrecovered_rows(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
    )
    .await
    .map_err(|e| e.to_string())?;

    let mut needs_work_ids: std::collections::HashSet<i64> =
        pending_candidates.iter().map(|c| c.id).collect();
    // Also include confirmed-but-unpersisted so retries can complete them.
    for (candidate_id, _, _, _) in &unrecovered_before {
        needs_work_ids.insert(*candidate_id);
    }

    // Write sequence for each decision.
    for d in &decisions {
        if !needs_work_ids.contains(&d.candidate_id) {
            log::debug!(
                "submit_extract_confirm: candidate {} already complete, skipping",
                d.candidate_id
            );
            continue;
        }

        if d.confirmed {
            // Step 1: read field_name + sensitivity from DB (never trust frontend).
            let fields = extract::get_candidate_fields(
                &request.user_id,
                &request.persona_id,
                &key_hex_str,
                d.candidate_id,
            )
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("candidate {} not found during confirmation", d.candidate_id))?;

            // Step 2: write to personal.db first (idempotent upsert).
            // Ordered before mark_decided so retry after step 3/4 failure
            // re-attempts an idempotent upsert, not a ghost decided state.
            extract::persist_confirmed_field(
                &request.user_id,
                &request.persona_id,
                &key_hex_str,
                &fields.field_name,
                d.confirmed_value.as_deref().ok_or_else(|| {
                    format!(
                        "candidate {} confirmed_value is None after validation \
                         -- invariant violated",
                        d.candidate_id
                    )
                })?,
                &fields.sensitivity,
            )
            .await
            .map_err(|e| e.to_string())?;

            // Step 3: mark decided in outputs.db.
            extract::mark_candidate_decided(
                &request.user_id,
                &request.persona_id,
                &key_hex_str,
                d.candidate_id,
                true,
                d.confirmed_value.as_deref(),
            )
            .await
            .map_err(|e| e.to_string())?;

            // Step 4: mark persisted in outputs.db.
            extract::set_persisted_at(
                &request.user_id,
                &request.persona_id,
                &key_hex_str,
                d.candidate_id,
            )
            .await
            .map_err(|e| e.to_string())?;
        } else {
            // Declined: mark decided only, no personal.db write.
            extract::mark_candidate_decided(
                &request.user_id,
                &request.persona_id,
                &key_hex_str,
                d.candidate_id,
                false,
                None,
            )
            .await
            .map_err(|e| e.to_string())?;
        }
    }

    // Post-loop guard: verify no confirmed-but-unpersisted rows remain.
    // If any exist, a step 3/4 failure occurred. Return Err so frontend can
    // retry -- status stays awaiting_extract_confirm.
    let unrecovered_after = extract::load_unrecovered_rows(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
    )
    .await
    .map_err(|e| e.to_string())?;

    if !unrecovered_after.is_empty() {
        return Err(format!(
            "submit_extract_confirm: {} candidate(s) confirmed but not persisted \
             -- retry required",
            unrecovered_after.len()
        ));
    }

    // All decisions written and verified. Set run status to complete.
    set_focus_run_status(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
        "complete",
    )
    .await
    .map_err(|e| e.to_string())?;

    // Emit run_status_update so frontend knows the run is done.
    let payload = serde_json::json!({
        "focus_run_id": request.run_id,
        "status": "complete",
        "current_step": 0,
        "total_steps": 0,
        "step_display_name": serde_json::Value::Null,
    });
    if let Err(e) = app_handle.emit("run-status-update", &payload) {
        log::warn!("submit_extract_confirm: emit run-status-update failed: {e}");
    }

    Ok(())
}

/// Pre-Focus-start query: which cross_persona_export=true entity_facts rows
/// exist for this persona and require per-session confirmation before a
/// Focus run may include them (decisions.id=546, decisions.id=639, items.id=27).
///
/// Called by the frontend BEFORE FocusRun::new() is constructed. Read-only --
/// this command does not write a decision anywhere. The frontend shows a
/// confirmation UI for the returned facts, then passes the fact_ids the user
/// approved into SubmitFocusRunRequest.confirmed_cross_persona_fact_ids.
/// Facts not included there are treated as declined by
/// apply_entity_fact_provenance_check() -- omitted from context, not a
/// hard block (Jason, this session: declining one fact should not block
/// the whole run).
#[tauri::command]
#[specta::specta]
pub async fn get_pending_cross_persona_confirmations(
    mut request: GetPendingCrossPersonaConfirmationsRequest,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<Vec<PendingCrossPersonaFact>, String> {
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let facts = personal_store::list_pending_cross_persona_exports(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok(facts
        .into_iter()
        .map(|f| PendingCrossPersonaFact {
            fact_id: f.id,
            entity_id: f.entity_id,
            field_name: f.field_name,
            sensitivity: f.sensitivity,
            origin_persona_id: f.origin_persona_id,
        })
        .collect())
}

/// The key of the ceiling a chat copy is reviewed under: Cloud Chat's own, not
/// a Focus (items.id=1079). The ceiling never blocks a copy (see below), but a
/// Persona without the row is refused.
const CLOUD_FRONTIER_DRAFT_FOCUS_ID: &str =
    crate::persistence::persona_store::CLOUD_CHAT_SETTINGS_ID;

/// items.id=416 (decisions.id=766): extends Gate3 review to every native
/// copy path on ChatPane's transcript (Ctrl+C / right-click-copy), not just
/// the dedicated "Copy starter" button -- previously an already-`approved`
/// message got zero re-protection against a plain manual copy, and a
/// `withheld` message (durable, permanently persisted) rendered identically
/// to `approved` with no protection at all. See ChatPane.tsx's own copy
/// (`copy` event) handler for the click-initiated-only trigger this
/// responds to -- never fired outside a user's own copy gesture on QR's own
/// rendered content, never a poll, per the same locked
/// no-passive-clipboard-monitoring rule handleCopyStarter documents.
///
/// There is no single message row to read from -- a selection may span multiple messages (items.id=416's
/// cross-message-selection resolution: treated as ONE new composition, one
/// combined review, not fragmented per-message sub-reviews) -- so
/// content_text is supplied directly by the frontend (the concatenated
/// selection) rather than looked up by id, and content_key/focus_run_id are
/// synthesized labels for the disclosure_log audit row, not references to
/// any persisted row (confirmed in gate3.rs: neither is used for a DB
/// lookup, only pushed into the audit entry's fields_shared/fields_withheld).
///
/// Parameter sourcing (items.id=501 slice 2, decisions.id=846 addendum Q5
/// follow-up -- supersedes the earlier pane-derived destination rating):
/// the copy review assumes a NON-PRIVATE destination, always.
///   - target_tier = COPY_REVIEW_TARGET_TIER (1): the ceiling axis. 1 is
///     LocalOnly's legacy value, so gate3's Check 1 (the persona's
///     external-access ceiling) never fires for a copy. The ceiling governs
///     QR's own routing; a copy is a manual paste QR makes no external call
///     for (decisions.id=680), so a LocalOnly persona must still be able to
///     copy its own chat.
///   - destination_risk_rating = COPY_REVIEW_DESTINATION_RISK (Some(3)):
///     flagged spans are scored as if headed somewhere High-risk. It no
///     longer depends on which provider panes happen to be open (None with
///     none open used to mean a milder score); the clipboard's real
///     destination is unknowable to QR, so the strict assumption holds
///     everywhere. There is no provider-selection re-check and no
///     clipboard provenance in this design.
///   - content_sensitivity_severity=1, execution_tier=1: fixed placeholders
///     (no PersonalTrack at this call site), not claims about the content.
///   - severity_authoritative=false (items.id=458): the placeholder severity
///     plus destination 3 must not force the High-tier gate on ZERO PF
///     spans -- an empty, uninformative interrupt on an otherwise silent
///     copy. Only content PF actually flags reaches the modal.
///   - focus_external_access: a real per-Persona focus_settings lookup
///     (missing row is a hard Err, mirroring AUTHORIZE).
///
/// A flagged copy returns pending_consent=true; gate3 emits consent_request
/// with focus_run_id = the synthetic key below. The frontend shows the
/// Privacy Guardian modal at that moment and, on confirm, records the
/// decisions via submit_chat_copy_consent_decision (keyed to this same
/// synthetic key) and completes the copy itself from the stored result --
/// it does NOT re-run this command (a re-run mints a new key, so the
/// decisions would not be found and the user would be asked again).
///
/// A copy-triggered review is a fresh, ephemeral check with no message row of
/// its own to update.
#[tauri::command]
#[specta::specta]
pub async fn request_chat_copy_gate3_review(
    app_handle: tauri::AppHandle,
    mut request: RequestChatCopyGate3ReviewRequest,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Gate3ReviewResult, String> {
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    let settings = focus_settings_store::get_focus_settings(
        &pool,
        &request.persona_id,
        CLOUD_FRONTIER_DRAFT_FOCUS_ID,
    )
    .await
    .map_err(|e| e.to_string())?
    .ok_or_else(|| {
        format!(
            "no focus_settings row for persona='{}' focus='{}'",
            request.persona_id, CLOUD_FRONTIER_DRAFT_FOCUS_ID
        )
    })?;

    let gateway = PrivacyGateway::new(SqliteDisclosureLogger::new(
        &request.user_id,
        &request.persona_id,
        crate::auth::registry::unwiped_copy(&key_hex_str),
    ));

    // Unique per call (uuid, not just the timestamp): the key anchors one
    // copy's consent rows, and two copies in the same second must not share
    // a run (decisions would carry across copies like a standing preference).
    let synthetic_key = format!(
        "{}{}-{}-{}",
        output_store::COPY_REVIEW_RUN_ID_PREFIX,
        request.persona_id,
        now(),
        uuid::Uuid::new_v4()
    );

    // items.id=1089: the Persona's saved details are asked about wherever they
    // occur, whether or not the filter finds them. Unreadable facts refuse the copy.
    let mut saved = saved_detail_spans(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.content_text,
    )
    .await?;
    // items.id=1087: and every saved fact kept on this computer.
    saved.extend(
        held_fact_spans(
            &request.user_id,
            &request.persona_id,
            &key_hex_str,
            &request.content_text,
        )
        .await?,
    );

    let result = gateway
        .gate3(
            "chat-copy",
            &synthetic_key,
            "Quiet Rabbit Chat",
            &synthetic_key,
            &request.content_text,
            1, // content_sensitivity_severity
            // target_tier -- still u8 (items.id=439: gate3()'s target_tier
            // stays legacy-typed). See the doc comment above.
            COPY_REVIEW_TARGET_TIER,
            settings.max_permitted_tier,
            1, // execution_tier
            Some(&app_handle),
            Some(COPY_REVIEW_DESTINATION_RISK),
            // items.id=458: no PersonalTrack here, content_sensitivity_severity
            // above is a placeholder -- destination_risk alone must not force
            // the High-tier gate on zero PF spans (see doc comment above).
            false,
            &request.user_id,
            &request.persona_id,
            &key_hex_str,
            // items.id=498 (decisions.id=1011): the copy goes through with the
            // kept-private details removed; the screen says so, and copies
            // nothing when nothing else is left.
            crate::conductor::privacy::gate3::KeptPrivate::RemovesSpans,
            &saved,
            // No provider: the copy goes to the user's own clipboard and a Cloud Chat
            // pane, so there is no provider to name (items.id=958).
            None,
        )
        .await
        .map_err(|e| e.to_string())?;

    Ok(result.into())
}

/// items.id=501 slice 2: records the user's Privacy Guardian decisions for a
/// FLAGGED COPY (see request_chat_copy_gate3_review's doc comment). Unlike
/// submit_element_consent_decision, `run_id` is the copy review's synthetic
/// key (no real FocusRun exists for it), so this first creates a stub
/// focus_runs row for it -- consent_decisions.focus_run_id is an FK -- via
/// output_store::write_chat_copy_consent_decisions, which also rejects any
/// run_id that is not a copy-review key. No messages row is involved.
#[tauri::command]
#[specta::specta]
pub async fn submit_chat_copy_consent_decision(
    mut request: SubmitElementConsentDecisionRequest,
    key_registry: State<'_, KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    review_registry: State<'_, ReviewRegistry>,
) -> Result<ConsentRecorded, String> {
    // items.id=638: the account comes from the session, never from the webview.
    request.user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    // items.id=638: a canonical Persona id that the session's account belongs to.
    crate::auth::session::require_persona_of(&pool, &request.user_id, &request.persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex_str = key_registry
        .with_key(|k| key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;

    // items.id=1089: an API Chat review names its provider here, never the webview.
    let asked_of =
        review_registry.provider_of(&request.run_id, &request.user_id, &request.persona_id);
    let remember_failed = output_store::write_chat_copy_consent_decisions(
        &request.user_id,
        &request.persona_id,
        &key_hex_str,
        &request.run_id,
        &request.decisions_json,
        asked_of.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(ConsentRecorded { remember_failed })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// items.id=1089: records that reviewed text is about to go to the clipboard. The
/// frontend writes the clipboard only after this succeeds.
#[tauri::command]
#[specta::specta]
pub async fn record_clipboard_copy(
    persona_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<(), String> {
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
    crate::persistence::disclosure_log_store::write_one(
        &user_id,
        &persona_id,
        &key_hex_str,
        crate::conductor::clipboard_copy::entry(),
    )
    .await
    .map(|_| ())
    .map_err(|_| "copy_not_recorded".to_owned())
}

/// items.id=1089: the spans for the saved details that occur in `content`.
async fn saved_detail_spans(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    content: &str,
) -> Result<Vec<crate::conductor::privacy::gate3::SourceSpan>, String> {
    let facts = personal_store::load_entity_facts_for_context(user_id, persona_id, key_hex)
        .await
        .map_err(|e| e.to_string())?;
    let hits = crate::conductor::carry_scan::saved_detail_hits(&facts)?;
    Ok(crate::conductor::carry_scan::apply(content, &hits).1)
}

/// items.id=1087: the spans for this Persona's held facts that stand in `content`,
/// device facts and earlier and removed values included. Off the async threads.
async fn held_fact_spans(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    content: &str,
) -> Result<Vec<crate::conductor::privacy::gate3::SourceSpan>, String> {
    let rows = personal_store::list_fact_marks(user_id, persona_id, key_hex)
        .await
        .map_err(|e| e.to_string())?;
    let content = content.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::conductor::privacy::held_copy::held_spans(&rows, &content)
    })
    .await
    .map_err(|e| format!("held facts check did not finish: {e}"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
//
// request_chat_copy_gate3_review is NOT unit-tested at the command-function
// level here -- it takes `app_handle: tauri::AppHandle`, which (like every
// other AppHandle-taking command in this codebase -- submit_extract_confirm
// in this same file, commands::execution::load_and_authorize_run,
// commands::messages::send_message) has no fake/mock construction path in a
// plain #[tokio::test], and there is zero existing precedent anywhere in
// this codebase for unit-testing one. Its guard clause (missing
// focus_settings row) is a straightforward re-read of
// focus_settings_store::get_focus_settings, already covered by its own
// module's tests; gate3() itself has its own extensive test suite
// (conductor/privacy/gate3.rs), and the fixed copy-review parameters are
// pinned by the COPY_REVIEW_* tests below.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conductor::tokens::ExternalAccess;
    use crate::persistence::focus_settings_store;
    use crate::test_support::{mock_app_with_registry, ENV_MUTEX};
    use tauri::Manager;

    const USER_ID: &str = "user-consent-test";
    const PERSONA_ID: &str = "2d4f6b8d-0f2b-4d6f-b8d0-2f4b6d8f0b2d";
    const MASTER_KEY: [u8; crate::auth::kdf::MASTER_KEY_LEN] =
        [0x12u8; crate::auth::kdf::MASTER_KEY_LEN];

    fn key_hex_str() -> String {
        crate::auth::registry::key_hex_plain(&MASTER_KEY)
    }

    struct TestEnv {
        _tempdir: tempfile::TempDir,
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved_root: Option<String>,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            match &self.saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    async fn setup() -> TestEnv {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();

        let tempdir = tempfile::tempdir().expect("failed to create tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());

        crate::persistence::migrations::migrate_messages_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .expect("messages.db migration must succeed in test setup");

        TestEnv {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
        }
    }

    /// The copy review reads Cloud Chat's own ceiling row, and a new Persona is
    /// given one. A rename of the key alone would refuse every copy.
    #[test]
    fn the_copy_review_reads_a_seeded_key_of_its_own() {
        use crate::persistence::persona_store::{PLAIN_CHAT_FOCUS_ID, SEEDED_FOCUS_IDS};
        assert_eq!(CLOUD_FRONTIER_DRAFT_FOCUS_ID, "cloud-chat");
        assert!(SEEDED_FOCUS_IDS.contains(&CLOUD_FRONTIER_DRAFT_FOCUS_ID));
        assert!(SEEDED_FOCUS_IDS.contains(&PLAIN_CHAT_FOCUS_ID));
    }

    /// Guards the focus_settings lookup shape request_chat_copy_gate3_review
    /// depends on (get_focus_settings(persona_id, "cloud-chat")) without
    /// needing an AppHandle -- confirms a real row round-trips the
    /// max_permitted_tier value the command reads as space_max_permitted_tier.
    #[tokio::test]
    async fn cloud_chat_settings_round_trip_max_permitted_tier() {
        let _env = setup().await;
        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migration must succeed in test setup");
        let pool =
            sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .expect("shared.db pool must connect");
        // focus_settings.persona_id has a FOREIGN KEY into personas(id) --
        // create_persona's own FK requires a real users row first, mirroring
        // commands/library.rs's setup() precedent exactly.
        crate::auth::user_store::create_user(
            &pool,
            USER_ID,
            "Consent Test User",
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
            &pool, PERSONA_ID, USER_ID,
        )
        .await
        .expect("create_persona must succeed in test setup");

        // create_persona already seeds a "cloud-chat" focus_settings row
        // (persona_store::SEEDED_FOCUS_IDS) -- update it rather than
        // create_focus_settings, which would collide with that seeded PK.
        focus_settings_store::update_focus_settings(
            &pool,
            PERSONA_ID,
            CLOUD_FRONTIER_DRAFT_FOCUS_ID,
            None,
            None,
            Some(1),
            Some(ExternalAccess::Unrestricted),
            Some("open"),
            None,
        )
        .await
        .expect("update_focus_settings must succeed");

        let settings = focus_settings_store::get_focus_settings(
            &pool,
            PERSONA_ID,
            CLOUD_FRONTIER_DRAFT_FOCUS_ID,
        )
        .await
        .expect("get_focus_settings must succeed")
        .expect("row must exist");
        assert_eq!(settings.max_permitted_tier, ExternalAccess::Unrestricted);
    }

    /// items.id=321: submit_friction_gate_decision must accept and apply a
    /// decision whose only gate-tripping dimension is max_permitted_tier --
    /// before this item, record_friction_gate_decision's "at least one
    /// requested_*" validation only knew about privacy_tier/focus_profile
    /// and would have rejected this call outright.
    #[tokio::test]
    async fn submit_friction_gate_decision_max_permitted_tier_only_proceeds() {
        let _env = setup().await;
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
            USER_ID,
            "Consent Test User",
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
            &pool, PERSONA_ID, USER_ID,
        )
        .await
        .expect("create_persona must succeed in test setup");
        // create_persona already seeds a "cloud-chat" focus_settings row
        // (persona_store::SEEDED_FOCUS_IDS) with exactly these defaults
        // (bidirectional/shared/privacy_tier=2/AnonymousRequired/open) --
        // no separate create_focus_settings call needed here.

        let original_request = crate::commands::persona::UpdateFocusSettingsRequest {
            persona_id: PERSONA_ID.to_owned(),
            focus_id: CLOUD_FRONTIER_DRAFT_FOCUS_ID.to_owned(),
            context_flow: None,
            library_visibility: None,
            privacy_tier: None,
            max_permitted_tier: Some(ExternalAccess::Unrestricted),
            focus_profile: None,
        };

        let app = logged_in_app(pool.clone()).await;
        let pool_state = app.state::<sqlx::SqlitePool>();
        let applied = submit_friction_gate_decision(
            decision_request("proceed".to_owned(), original_request),
            pool_state,
            app.state(),
        )
        .await
        .expect("submit_friction_gate_decision must succeed for a max_permitted_tier-only trip")
        .expect("decision='proceed' must return Some(FocusInfo)");

        assert_eq!(applied.max_permitted_tier, ExternalAccess::Unrestricted);

        let settings = focus_settings_store::get_focus_settings(
            &pool,
            PERSONA_ID,
            CLOUD_FRONTIER_DRAFT_FOCUS_ID,
        )
        .await
        .expect("get_focus_settings must succeed")
        .expect("row must exist");
        assert_eq!(
            settings.max_permitted_tier,
            ExternalAccess::Unrestricted,
            "the applied change must persist, not just be echoed back"
        );
    }

    /// items.id=920: the friction gate applies a settings change and records a
    /// decision, and it cannot move the collection-consent columns: a granted
    /// state stays granted at the same version, and a state that was never given
    /// is not made a grant by a "proceed".
    #[tokio::test]
    async fn submit_friction_gate_decision_cannot_move_the_collection_consent_columns() {
        let _env = setup().await;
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
            USER_ID,
            "Consent Test User",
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
            &pool, PERSONA_ID, USER_ID,
        )
        .await
        .expect("create_persona must succeed in test setup");

        let app = logged_in_app(pool.clone()).await;
        for (start, version) in [
            (focus_settings_store::CollectionConsent::Granted, 1),
            (focus_settings_store::CollectionConsent::NotAsked, 0),
        ] {
            focus_settings_store::set_collection_consent(
                &pool,
                PERSONA_ID,
                CLOUD_FRONTIER_DRAFT_FOCUS_ID,
                start,
                version,
            )
            .await
            .expect("test setup sets the starting state");
            // Back to the seeded ceiling, so each round is a real loosening.
            focus_settings_store::update_focus_settings(
                &pool,
                PERSONA_ID,
                CLOUD_FRONTIER_DRAFT_FOCUS_ID,
                None,
                None,
                None,
                Some(ExternalAccess::AnonymousRequired),
                None,
                None,
            )
            .await
            .expect("test setup resets the ceiling");
            let original_request = crate::commands::persona::UpdateFocusSettingsRequest {
                persona_id: PERSONA_ID.to_owned(),
                focus_id: CLOUD_FRONTIER_DRAFT_FOCUS_ID.to_owned(),
                context_flow: None,
                library_visibility: None,
                privacy_tier: None,
                max_permitted_tier: Some(ExternalAccess::Unrestricted),
                focus_profile: None,
            };
            let pool_state = app.state::<sqlx::SqlitePool>();
            submit_friction_gate_decision(
                decision_request("proceed".to_owned(), original_request),
                pool_state,
                app.state(),
            )
            .await
            .expect("the decision applies")
            .expect("proceed returns the applied settings");

            let state = focus_settings_store::get_collection_consent(
                &pool,
                PERSONA_ID,
                CLOUD_FRONTIER_DRAFT_FOCUS_ID,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(state.consent, start);
            assert_eq!(state.version, version);
        }
    }

    // items.id=501 slice 2: the copy review assumes a non-private
    // destination. The command itself takes an AppHandle (no mock path, see
    // the note above this module), so the parameters are pinned as
    // constants and the gate3 behavior they select is tested directly.
    #[test]
    fn copy_review_assumes_non_private_destination_with_unrestricting_ceiling_axis() {
        assert_eq!(
            COPY_REVIEW_TARGET_TIER, 1,
            "ceiling axis: LocalOnly-equivalent, never trips Check 1"
        );
        assert_eq!(
            COPY_REVIEW_DESTINATION_RISK, 3,
            "flagged spans are scored High"
        );
    }

    #[tokio::test]
    async fn copy_review_params_do_not_block_a_local_only_persona() {
        use crate::conductor::privacy::gate3::gate3;
        use crate::conductor::privacy::logger::TestLogger;

        let logger = TestLogger::new();
        let result = gate3(
            &logger,
            "chat-copy",
            "clipboard-copy-chat-p-1",
            "Quiet Rabbit Chat",
            "clipboard-copy-chat-p-1",
            "an ordinary sentence",
            1,
            COPY_REVIEW_TARGET_TIER,
            ExternalAccess::LocalOnly,
            1,
            None,
            Some(COPY_REVIEW_DESTINATION_RISK),
            false,
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            crate::conductor::privacy::gate3::KeptPrivate::StopsContent,
            &[],
            None,
        )
        .await
        .expect("gate3 must not error");

        assert!(
            !result.blocked,
            "a LocalOnly persona's copy must not be blocked"
        );
        assert!(result.approved);
        assert!(
            logger
                .entries()
                .iter()
                .all(|e| e.event_type != "gate3_tier_ceiling_block"),
            "the external-access ceiling must not trip on a copy"
        );

        // Control: the same call with the cloud-frontier target (3) IS what
        // the ceiling blocks -- proves the assertion above is about the
        // target_tier axis and not a vacuous pass.
        let control = gate3(
            &TestLogger::new(),
            "draft",
            "run-1",
            "Quiet Rabbit Chat",
            "msg-1",
            "an ordinary sentence",
            1,
            3,
            ExternalAccess::LocalOnly,
            1,
            None,
            Some(3),
            false,
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            crate::conductor::privacy::gate3::KeptPrivate::StopsContent,
            &[],
            None,
        )
        .await
        .expect("gate3 must not error");
        assert!(
            control.blocked,
            "target_tier=3 against a LocalOnly ceiling must still block"
        );
    }

    // =======================================================================
    // items.id=669: command-level tests for every consent-answer command.
    //
    // The KeyRegistry-only commands are called directly with the mock app
    // (test_support::mock_app_with_registry). submit_extract_confirm and
    // request_chat_copy_gate3_review take a `tauri::AppHandle` (the Wry
    // runtime), which a MockRuntime app cannot supply, so for those the layer
    // each command calls is tested instead (see NOTES-669.md for what that
    // leaves uncovered).
    // =======================================================================

    use crate::conductor::extract::{ExtractCandidate, SOURCE_CONDUCTOR_BATCH};
    use crate::persistence::output_store::open_outputs_db;
    use sqlx::Row;

    const RUN_ID: &str = "run-669";

    /// shared.db migrated and a pool on it. Most consent commands never touch
    /// shared.db; the mock app still needs a managed pool.
    async fn shared_pool() -> sqlx::SqlitePool {
        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migration must succeed in test setup");
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
            &crate::providers::utils::db_path_shared(),
        ))
        .await
        .expect("shared.db pool must connect")
    }

    /// shared.db with the test user and Persona (and so the seeded "quiet-rabbit-chat"
    /// focus_settings row), as the friction-gate tests above set it up.
    async fn shared_pool_with_persona() -> sqlx::SqlitePool {
        let pool = shared_pool().await;
        crate::auth::user_store::create_user(
            &pool,
            USER_ID,
            "Consent Test User",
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
            &pool, PERSONA_ID, USER_ID,
        )
        .await
        .expect("create_persona must succeed in test setup");
        pool
    }

    /// A friction-gate decision carrying the nonce update_focus_settings
    /// would have issued for `original_request` (items.id=638).
    fn decision_request(
        decision: impl Into<String>,
        original_request: crate::commands::persona::UpdateFocusSettingsRequest,
    ) -> SubmitFrictionGateDecisionRequest {
        let nonce = crate::commands::friction_nonce::issue(USER_ID, &original_request);
        SubmitFrictionGateDecisionRequest {
            decision: decision.into(),
            nonce,
            original_request,
        }
    }

    /// A mock app whose KeyRegistry holds the test user's key (logged in).
    async fn logged_in_app(pool: sqlx::SqlitePool) -> tauri::App<tauri::test::MockRuntime> {
        // items.id=638: the commands check that the session's account belongs
        // to the Persona.
        crate::test_support::grant_persona(&pool, USER_ID, PERSONA_ID).await;
        let app = mock_app_with_registry(pool);
        crate::test_support::populate_registry(&app.state::<KeyRegistry>(), USER_ID, MASTER_KEY)
            .await;
        app
    }

    /// A focus_runs row in the test Persona's outputs.db.
    async fn seed_run(run_id: &str, status: &str) {
        let mut conn = open_outputs_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .expect("outputs.db opens");
        sqlx::query(
            "INSERT INTO focus_runs (id, focus_id, status, started_at, user_input)
             VALUES (?, 'quiet-rabbit-chat', ?, ?, 'window text')",
        )
        .bind(run_id)
        .bind(status)
        .bind(crate::providers::utils::now())
        .execute(&mut conn)
        .await
        .expect("seed focus_runs row");
    }

    /// (decision_type, decision, abstraction_tier, save_preference, span_id)
    type ConsentRow = (String, String, Option<i64>, Option<i64>, Option<String>);

    /// Every consent_decisions row of `run_id`, oldest first.
    async fn consent_rows(run_id: &str) -> Vec<ConsentRow> {
        let mut conn = open_outputs_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .expect("outputs.db opens");
        sqlx::query_as(
            "SELECT decision_type, decision, abstraction_tier, save_preference, span_id
             FROM consent_decisions WHERE focus_run_id = ? ORDER BY created_at, rowid",
        )
        .bind(run_id)
        .fetch_all(&mut conn)
        .await
        .expect("read consent_decisions")
    }

    async fn total_consent_rows() -> i64 {
        let mut conn = open_outputs_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .expect("outputs.db opens");
        sqlx::query_scalar("SELECT COUNT(*) FROM consent_decisions")
            .fetch_one(&mut conn)
            .await
            .expect("count consent_decisions")
    }

    fn gate3_request(run_id: &str, decision: &str) -> SubmitConsentDecisionRequest {
        SubmitConsentDecisionRequest {
            run_id: run_id.to_owned(),
            user_id: USER_ID.to_owned(),
            persona_id: PERSONA_ID.to_owned(),
            decision: decision.to_owned(),
        }
    }

    fn floor_request(
        run_id: &str,
        tier: i32,
        decision: &str,
        save: bool,
    ) -> SubmitFloorConsentDecisionRequest {
        SubmitFloorConsentDecisionRequest {
            run_id: run_id.to_owned(),
            user_id: USER_ID.to_owned(),
            persona_id: PERSONA_ID.to_owned(),
            abstraction_tier: tier,
            decision: decision.to_owned(),
            save_preference: save,
        }
    }

    fn element_request(run_id: &str, decisions_json: &str) -> SubmitElementConsentDecisionRequest {
        SubmitElementConsentDecisionRequest {
            run_id: run_id.to_owned(),
            user_id: USER_ID.to_owned(),
            persona_id: PERSONA_ID.to_owned(),
            decisions_json: decisions_json.to_owned(),
        }
    }

    fn element_json(span_id: &str, decision: &str, fact_key: Option<&str>, save: bool) -> String {
        serde_json::json!({
            "span_id": span_id,
            "decision": decision,
            "suggestion_text": "a person",
            "user_modified_text": null,
            "category": "private_person",
            "fact_key": fact_key,
            "remember": if save { "this" } else { "no" },
        })
        .to_string()
    }

    async fn floor_preference() -> Option<personal_store::FloorConsentPreference> {
        personal_store::read_floor_consent_preference(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .expect("read floor preference")
    }

    // ----- submit_consent_decision ------------------------------------------

    /// Positive: an approval records exactly one run-level 'gate3' row for the
    /// run, with the gate3 shape (no tier, no save flag, no span).
    #[tokio::test]
    async fn submit_consent_decision_records_one_gate3_row() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;

        submit_consent_decision(gate3_request(RUN_ID, "approved"), app.state(), app.state())
            .await
            .expect("an approval is recorded");

        assert_eq!(
            consent_rows(RUN_ID).await,
            vec![("gate3".into(), "approved".into(), None, None, None)]
        );
    }

    /// Decline path: a 'declined' answer is recorded and releases nothing.
    /// What a resumed run or a review reads is element_consent rows only; a
    /// declined gate3 row settles no span and no fact, so every span is asked
    /// again (the fail-closed direction).
    #[tokio::test]
    async fn submit_consent_decision_declined_settles_no_span() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;

        submit_consent_decision(gate3_request(RUN_ID, "declined"), app.state(), app.state())
            .await
            .expect("a decline is recorded");

        assert_eq!(
            consent_rows(RUN_ID).await,
            vec![("gate3".into(), "declined".into(), None, None, None)]
        );
        let k = key_hex_str();
        assert!(
            output_store::list_element_decisions_for_run(USER_ID, PERSONA_ID, &k, RUN_ID)
                .await
                .unwrap()
                .is_empty(),
            "no span is answered by a run-level decline"
        );
        assert!(output_store::find_consent_decision_for_fact(
            USER_ID, PERSONA_ID, &k, RUN_ID, "any-fact"
        )
        .await
        .unwrap()
        .is_none());
    }

    /// Negative: with nobody logged in the writer gate refuses first, with
    /// its own GateError::NotLoggedIn, which reads "not logged in" (the same
    /// text as the command's own key check). Nothing is written.
    #[tokio::test]
    async fn submit_consent_decision_not_logged_in_writes_nothing() {
        let _env = setup().await;
        let app = mock_app_with_registry(shared_pool().await);
        seed_run(RUN_ID, "awaiting_user").await;

        let err =
            submit_consent_decision(gate3_request(RUN_ID, "approved"), app.state(), app.state())
                .await
                .expect_err("no key, no write");
        assert_eq!(err, "not logged in");
        assert_eq!(total_consent_rows().await, 0);
    }

    /// Negative: an unknown run (focus_run_id is a FOREIGN KEY) and a value
    /// outside approved/declined (the table CHECK) are refused, and nothing is
    /// written.
    #[tokio::test]
    async fn submit_consent_decision_rejects_unknown_run_and_unknown_decision() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;

        submit_consent_decision(
            gate3_request("no-such-run", "approved"),
            app.state(),
            app.state(),
        )
        .await
        .expect_err("unknown run");
        for bad in ["proceed", "APPROVED", ""] {
            submit_consent_decision(gate3_request(RUN_ID, bad), app.state(), app.state())
                .await
                .expect_err("unknown decision");
        }
        assert_eq!(total_consent_rows().await, 0);
    }

    /// Already answered: the table is append-only by design (outputs_001.sql),
    /// so a second answer adds a second row; the command does not look at the
    /// run's status (a finished run takes an answer too).
    #[tokio::test]
    async fn submit_consent_decision_is_append_only_and_ignores_run_status() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "complete").await;

        submit_consent_decision(gate3_request(RUN_ID, "approved"), app.state(), app.state())
            .await
            .unwrap();
        submit_consent_decision(gate3_request(RUN_ID, "declined"), app.state(), app.state())
            .await
            .unwrap();
        let decisions: Vec<String> = consent_rows(RUN_ID)
            .await
            .into_iter()
            .map(|r| r.1)
            .collect();
        assert_eq!(decisions, ["approved", "declined"]);
    }

    /// DEFECT (items.id=669 rider 2): PINS TODAY'S WRONG BEHAVIOUR. The
    /// run-level decision_type='gate3' row that submit_consent_decision writes
    /// has no reader: every production query of consent_decisions filters on
    /// decision_type = 'element_consent', and nothing selects 'gate3'. So the
    /// user's approve/decline answer changes nothing. The fix (read the row,
    /// or stop writing it and retire the command) must invert or remove this
    /// test.
    #[test]
    fn defect_the_gate3_consent_row_has_no_reader() {
        fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let name = crate::test_support::slashed(&path);
                    if name.ends_with("tests.rs") {
                        continue;
                    }
                    let text = std::fs::read_to_string(&path).unwrap();
                    let prod = text
                        .split("#[cfg(test)]\nmod tests {")
                        .next()
                        .unwrap()
                        .to_owned();
                    out.push((name, prod));
                }
            }
        }
        let mut files = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );

        let mut readers = 0;
        for (name, prod) in &files {
            for (at, _) in prod.match_indices("FROM consent_decisions") {
                let window: String = prod[at..].chars().take(300).collect();
                readers += 1;
                assert!(
                    window.contains("decision_type = 'element_consent'"),
                    "{name}: a consent_decisions read that is not element_consent-only: {window}"
                );
            }
            assert!(
                !prod.contains("decision_type = 'gate3'")
                    && !prod.contains("decision_type IN ('gate3'"),
                "{name} reads the gate3 row: the defect is fixed, invert this test"
            );
        }
        assert!(
            readers >= 3,
            "the scan must find the known element_consent readers, found {readers}"
        );
    }

    // ----- submit_floor_consent_decision ------------------------------------

    /// Positive: "proceed" with save_preference records the floor row and
    /// saves the standing preference in personal.db, scoped to the tier. A
    /// second answer replaces the preference and appends a row.
    #[tokio::test]
    async fn submit_floor_consent_decision_proceed_with_save_records_and_saves_the_tier() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;

        submit_floor_consent_decision(
            floor_request(RUN_ID, 2, "proceed", true),
            app.state(),
            app.state(),
        )
        .await
        .expect("floor proceed is recorded");

        assert_eq!(
            consent_rows(RUN_ID).await,
            vec![("floor".into(), "proceed".into(), Some(2), Some(1), None)]
        );
        let pref = floor_preference().await.expect("the preference is saved");
        assert_eq!(pref.mode, "modified");
        assert_eq!(pref.abstraction_tier, Some(2));
        assert_eq!(pref.consent_version, "1");

        submit_floor_consent_decision(
            floor_request(RUN_ID, 3, "proceed", true),
            app.state(),
            app.state(),
        )
        .await
        .unwrap();
        assert_eq!(consent_rows(RUN_ID).await.len(), 2);
        assert_eq!(floor_preference().await.unwrap().abstraction_tier, Some(3));
    }

    /// Decline path: "cancel" records the row (with the save flag the user
    /// ticked, as audit) but never saves a standing consent.
    #[tokio::test]
    async fn submit_floor_consent_decision_cancel_never_saves_a_preference() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;

        submit_floor_consent_decision(
            floor_request(RUN_ID, 2, "cancel", true),
            app.state(),
            app.state(),
        )
        .await
        .expect("floor cancel is recorded");

        assert_eq!(
            consent_rows(RUN_ID).await,
            vec![("floor".into(), "cancel".into(), Some(2), Some(1), None)]
        );
        assert_eq!(floor_preference().await, None, "a cancel saves no consent");
    }

    /// A "proceed" without save is one-time: the row is written with
    /// save_preference 0 and no preference is saved (so, as step-privacy.md
    /// behaviour 1 records, a resumed step asks again).
    #[tokio::test]
    async fn submit_floor_consent_decision_proceed_without_save_saves_nothing() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;

        submit_floor_consent_decision(
            floor_request(RUN_ID, 1, "proceed", false),
            app.state(),
            app.state(),
        )
        .await
        .unwrap();
        assert_eq!(
            consent_rows(RUN_ID).await,
            vec![("floor".into(), "proceed".into(), Some(1), Some(0), None)]
        );
        assert_eq!(floor_preference().await, None);
    }

    /// Negative: a tier outside 1..=3, an unknown decision and an unknown run
    /// are refused by the decision row's write, which comes first, so no
    /// standing preference is saved either.
    #[tokio::test]
    async fn submit_floor_consent_decision_rejects_bad_input_before_saving() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;

        for req in [
            floor_request(RUN_ID, 0, "proceed", true),
            floor_request(RUN_ID, 4, "proceed", true),
            floor_request(RUN_ID, 2, "approved", true),
            floor_request("no-such-run", 2, "proceed", true),
        ] {
            submit_floor_consent_decision(req, app.state(), app.state())
                .await
                .expect_err("refused");
        }
        assert_eq!(total_consent_rows().await, 0);
        assert_eq!(floor_preference().await, None);
    }

    #[tokio::test]
    async fn submit_floor_consent_decision_not_logged_in_writes_nothing() {
        let _env = setup().await;
        let app = mock_app_with_registry(shared_pool().await);
        seed_run(RUN_ID, "awaiting_user").await;

        let err = submit_floor_consent_decision(
            floor_request(RUN_ID, 2, "proceed", true),
            app.state(),
            app.state(),
        )
        .await
        .expect_err("no key, no write");
        assert_eq!(err, "not logged in");
        assert_eq!(total_consent_rows().await, 0);
        assert_eq!(floor_preference().await, None);
    }

    // ----- submit_element_consent_decision ----------------------------------

    /// Positive: one element_consent row per span, read back by the reader
    /// gate3 and the outbound review use. No remember, no standing
    /// preference.
    #[tokio::test]
    async fn submit_element_consent_decision_records_one_row_per_span() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;
        let json = format!(
            "[{},{}]",
            element_json("s1", "generalize", Some("fact-a"), false),
            element_json("s2", "keep_private", Some("fact-b"), false)
        );

        submit_element_consent_decision(element_request(RUN_ID, &json), app.state(), app.state())
            .await
            .expect("decisions are recorded");

        let rows = consent_rows(RUN_ID).await;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.0 == "element_consent"));
        let mut read = output_store::list_element_decisions_for_run(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            RUN_ID,
        )
        .await
        .unwrap();
        read.sort_by(|a, b| a.span_id.cmp(&b.span_id));
        let got: Vec<(&str, &str)> = read
            .iter()
            .map(|d| (d.span_id.as_str(), d.decision.as_str()))
            .collect();
        assert_eq!(got, [("s1", "generalize"), ("s2", "keep_private")]);
        for fact in ["fact-a", "fact-b"] {
            assert!(
                personal_store::find_standing_preference(USER_ID, PERSONA_ID, &key_hex_str(), fact)
                    .await
                    .unwrap()
                    .is_none(),
                "no standing preference without a remember choice"
            );
        }
    }

    /// Decline path: keep_private is recorded as keep_private (never as a
    /// release), and with "remember this" and a fact key it becomes a
    /// keep_private standing preference. A remember request with no fact key
    /// writes no preference.
    #[tokio::test]
    async fn submit_element_consent_decision_keep_private_is_remembered_as_keep_private() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;
        let json = format!(
            "[{},{}]",
            element_json("s1", "keep_private", Some("fact-a"), true),
            element_json("s2", "release_original", None, true)
        );

        submit_element_consent_decision(element_request(RUN_ID, &json), app.state(), app.state())
            .await
            .unwrap();

        let pref =
            personal_store::find_standing_preference(USER_ID, PERSONA_ID, &key_hex_str(), "fact-a")
                .await
                .unwrap()
                .expect("remembered");
        assert_eq!(pref.decision, "keep_private");
        let mut conn = personal_store::open_personal_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pf_remembered_answers")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(n, 1, "the span with no fact key is not remembered");
    }

    /// items.id=952 T15 (rider G3-6): a "remember this" that cannot be saved is
    /// reported to the caller, not only logged; the answer itself is still recorded.
    #[tokio::test]
    async fn a_failed_remember_is_reported_not_only_logged() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;
        // personal.db (where a standing preference is saved) is unreadable;
        // outputs.db (where the decisions go) is fine.
        let personal = crate::providers::utils::db_path_personal(USER_ID, PERSONA_ID).unwrap();
        std::fs::create_dir_all(personal.parent().unwrap()).unwrap();
        std::fs::write(&personal, b"not a database").unwrap();
        let json = format!(
            "[{},{},{}]",
            element_json("s1", "keep_private", Some("fact-a"), true),
            element_json("s2", "generalize", Some("fact-b"), true),
            element_json("s3", "generalize", Some("fact-c"), false)
        );

        let recorded = submit_element_consent_decision(
            element_request(RUN_ID, &json),
            app.state(),
            app.state(),
        )
        .await
        .expect("the answers are recorded");

        assert_eq!(recorded, ConsentRecorded { remember_failed: 2 });
        assert_eq!(
            consent_rows(RUN_ID).await.len(),
            3,
            "every answer is recorded"
        );
    }

    /// Everything remembered: the report says none failed.
    #[tokio::test]
    async fn a_remember_that_works_reports_nothing_failed() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;
        let json = format!(
            "[{}]",
            element_json("s1", "keep_private", Some("fact-a"), true)
        );
        let recorded = submit_element_consent_decision(
            element_request(RUN_ID, &json),
            app.state(),
            app.state(),
        )
        .await
        .unwrap();
        assert_eq!(recorded.remember_failed, 0);
    }

    /// items.id=1089: "all" covers every online service and not copies. A copy
    /// review saves for copies whatever it is sent.
    #[tokio::test]
    async fn the_remember_choice_sets_who_a_release_is_for() {
        use crate::persistence::personal_store::Destination;
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        let api_key = format!(
            "{}{}-x",
            output_store::API_SEND_REVIEW_RUN_ID_PREFIX,
            PERSONA_ID
        );
        let registry = app.state::<ReviewRegistry>();
        registry.hold(
            &api_key,
            crate::api_chat::review::HeldReview::new(
                USER_ID,
                PERSONA_ID,
                "chat-1",
                "text",
                vec![],
                vec![],
            ),
        );
        registry.set_provider(&api_key, "prov-api");
        for (key, review, choice) in [
            ("narrow", api_key.clone(), "this"),
            ("wide", api_key.clone(), "all"),
            ("copy", copy_review_key(), "all"),
        ] {
            let json = format!(
                "[{}]",
                element_json("s1", "release_original", Some(key), true)
                    .replace("\"this\"", &format!("\"{choice}\""))
            );
            submit_chat_copy_consent_decision(
                element_request(&review, &json),
                app.state(),
                app.state(),
                app.state(),
            )
            .await
            .unwrap();
        }
        for (key, to, want) in [
            ("narrow", Destination::Provider("other"), false),
            ("narrow", Destination::Copy, false),
            ("wide", Destination::Provider("other"), true),
            ("wide", Destination::Copy, false),
            ("copy", Destination::Copy, true),
            ("copy", Destination::Provider("other"), false),
        ] {
            let found = personal_store::find_remembered_answer(
                USER_ID,
                PERSONA_ID,
                &key_hex_str(),
                key,
                to,
            )
            .await
            .unwrap();
            assert_eq!(found.is_some(), want, "{key} {to:?}");
        }
    }

    /// items.id=1089: a span joined from overlapping details is never remembered.
    #[tokio::test]
    async fn a_joined_span_is_never_remembered() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;
        let json = format!(
            "[{}]",
            element_json("s1", "keep_private", Some("joined:abc"), true)
        );
        submit_element_consent_decision(element_request(RUN_ID, &json), app.state(), app.state())
            .await
            .unwrap();
        let saved = personal_store::find_standing_preference(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            "joined:abc",
        )
        .await
        .unwrap();
        assert!(saved.is_none());
    }

    /// items.id=1089: a release is saved only for a provider this side has on
    /// record. A review with none saves nothing and says so.
    #[tokio::test]
    async fn a_remembered_release_needs_a_provider_on_record() {
        use crate::persistence::personal_store::Destination;
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;
        let api_key = format!(
            "{}{}-x",
            output_store::API_SEND_REVIEW_RUN_ID_PREFIX,
            PERSONA_ID
        );
        let registry = app.state::<ReviewRegistry>();
        registry.hold(
            &api_key,
            crate::api_chat::review::HeldReview::new(
                USER_ID,
                PERSONA_ID,
                "chat-1",
                "text",
                vec![],
                vec![],
            ),
        );
        registry.set_provider(&api_key, "prov-api");

        let json = |key: &str| {
            format!(
                "[{}]",
                element_json("s1", "release_original", Some(key), true)
            )
        };
        let none = submit_element_consent_decision(
            element_request(RUN_ID, &json("fact-none")),
            app.state(),
            app.state(),
        )
        .await
        .unwrap();
        assert_eq!(none.remember_failed, 1);
        let api = submit_chat_copy_consent_decision(
            element_request(&api_key, &json("fact-api")),
            app.state(),
            app.state(),
            app.state(),
        )
        .await
        .unwrap();
        assert_eq!(api.remember_failed, 0);

        for (key, to, want) in [
            ("fact-none", Destination::Unnamed, false),
            ("fact-api", Destination::Provider("prov-api"), true),
            ("fact-api", Destination::Provider("other"), false),
        ] {
            let found = personal_store::find_remembered_answer(
                USER_ID,
                PERSONA_ID,
                &key_hex_str(),
                key,
                to,
            )
            .await
            .unwrap();
            assert_eq!(found.is_some(), want, "{key} {to:?}");
        }
    }

    /// items.id=1089: one row per copy, holding no content, listed by What QR
    /// shared although its tier is 1. A copy that cannot be recorded is an error.
    #[tokio::test]
    async fn every_copy_is_recorded_and_an_unrecorded_one_fails() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        for _ in 0..2 {
            record_clipboard_copy(PERSONA_ID.to_owned(), app.state(), app.state())
                .await
                .unwrap();
        }
        let mut conn = personal_store::open_personal_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        let rows: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT routing_tier, fields_shared, fields_withheld,
                    json_extract(extra_metadata, '$.event_type')
               FROM disclosure_log",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        for r in &rows {
            assert_eq!((r.0, r.3.as_str()), (1, "clipboard_copy"));
            assert!(r.1.len() <= 2 && r.2.len() <= 2, "no field names: {r:?}");
        }
        sqlx::query(
            "CREATE TRIGGER no_log BEFORE INSERT ON disclosure_log
             BEGIN SELECT RAISE(ABORT, 'no'); END",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let err = record_clipboard_copy(PERSONA_ID.to_owned(), app.state(), app.state())
            .await
            .unwrap_err();
        assert_eq!(err, "copy_not_recorded");
    }

    /// items.id=1089: the copy review is given the saved details of this Persona.
    #[tokio::test]
    async fn the_copy_review_reads_the_saved_details_from_the_store() {
        let _env = setup().await;
        let mut conn = personal_store::open_personal_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO entity_facts
                 (id, field_name, field_value, sensitivity, source_persona_id,
                  created_at)
             VALUES ('city', 'location_city', 'Leeds', 'personal', ?, 't')",
        )
        .bind(PERSONA_ID)
        .execute(&mut conn)
        .await
        .unwrap();
        let spans = saved_detail_spans(USER_ID, PERSONA_ID, &key_hex_str(), "Bikes in Leeds")
            .await
            .unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].entity.span_text, "Leeds");
        assert!(saved_detail_spans(USER_ID, PERSONA_ID, "", "Leeds")
            .await
            .is_err());
    }

    /// items.id=1087: device, ended and released rows as the store holds them; the
    /// other Persona's file is not opened.
    #[tokio::test]
    async fn the_copy_review_reads_the_held_facts_of_this_persona_only() {
        const OTHER: &str = "3e5a7c9e-1a3c-4e7a-9c1e-3a5c7e9a1c3e";
        let _env = setup().await;
        let insert = "INSERT INTO entity_facts
             (id, entity_id, field_name, field_value, sensitivity, source_persona_id,
              created_at, valid_until, restricted)
             VALUES (?, ?, 'note', ?, 'personal', 'p', ?, ?, ?)";
        let mut other = personal_store::open_personal_db(USER_ID, OTHER, &key_hex_str())
            .await
            .unwrap();
        sqlx::query(insert)
            .bind("o")
            .bind(None::<&str>)
            .bind("other persona words")
            .bind("t")
            .bind(None::<&str>)
            .bind(1)
            .execute(&mut other)
            .await
            .unwrap();
        let mut conn = personal_store::open_personal_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO entities (id, entity_type, display_name, owner_focus, created_at)
             VALUES ('dev', 'device', 'Router', 'tech-support', 't')",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        for (id, entity, value, end, mark) in [
            ("d", Some("dev"), "device words", None, 1),
            ("e", None, "earlier words", Some("u"), 1),
            ("r", None, "released words", Some("u"), 1),
            ("r2", None, "released words", None, 0),
        ] {
            sqlx::query(insert)
                .bind(id)
                .bind(entity)
                .bind(value)
                .bind("t")
                .bind(end)
                .bind(mark)
                .execute(&mut conn)
                .await
                .unwrap();
        }
        let text = "device words, earlier words, released words, other persona words";
        let spans = held_fact_spans(USER_ID, PERSONA_ID, &key_hex_str(), text)
            .await
            .unwrap();
        let found: Vec<&str> = spans.iter().map(|s| s.entity.span_text.as_str()).collect();
        assert_eq!(found, ["device words", "earlier words"]);
        assert!(held_fact_spans(USER_ID, PERSONA_ID, "", text)
            .await
            .is_err());
        // The command hands them to gate3 (it takes an AppHandle, so: the source).
        let command = include_str!("consent.rs")
            .split("pub async fn request_chat_copy_gate3_review")
            .nth(1)
            .and_then(|s| {
                s.split("pub async fn submit_chat_copy_consent_decision")
                    .next()
            })
            .unwrap();
        let command: String = command.split_whitespace().collect();
        assert!(command.contains("saved.extend(held_fact_spans("));
        assert!(command.contains("&saved,"));
    }

    /// Already answered: a later answer for the same span wins in the reader.
    #[tokio::test]
    async fn submit_element_consent_decision_later_answer_wins() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;

        for decision in ["release_original", "keep_private"] {
            let json = format!("[{}]", element_json("s1", decision, None, false));
            submit_element_consent_decision(
                element_request(RUN_ID, &json),
                app.state(),
                app.state(),
            )
            .await
            .unwrap();
        }
        let read = output_store::list_element_decisions_for_run(
            USER_ID,
            PERSONA_ID,
            &key_hex_str(),
            RUN_ID,
        )
        .await
        .unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].decision, "keep_private");
    }

    /// Negative: an empty list, unparseable JSON, an unknown decision kind and
    /// an unknown run are refused and leave no row.
    #[tokio::test]
    async fn submit_element_consent_decision_rejects_bad_input_and_writes_nothing() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;
        let ok = element_json("s1", "generalize", None, false);

        for (run, json) in [
            (RUN_ID, "[]".to_owned()),
            (RUN_ID, "not json".to_owned()),
            (
                RUN_ID,
                format!("[{ok},{}]", element_json("s2", "release", None, false)),
            ),
            ("no-such-run", format!("[{ok}]")),
        ] {
            submit_element_consent_decision(element_request(run, &json), app.state(), app.state())
                .await
                .expect_err("refused");
        }
        assert_eq!(total_consent_rows().await, 0);
    }

    #[tokio::test]
    async fn submit_element_consent_decision_not_logged_in_writes_nothing() {
        let _env = setup().await;
        let app = mock_app_with_registry(shared_pool().await);
        seed_run(RUN_ID, "awaiting_user").await;
        let json = format!("[{}]", element_json("s1", "release_original", None, false));

        let err = submit_element_consent_decision(
            element_request(RUN_ID, &json),
            app.state(),
            app.state(),
        )
        .await
        .expect_err("no key, no write");
        assert_eq!(err, "not logged in");
        assert_eq!(total_consent_rows().await, 0);
    }

    // ----- submit_chat_copy_consent_decision --------------------------------

    /// A key built the way request_chat_copy_gate3_review builds one.
    fn copy_review_key() -> String {
        format!(
            "{}{}-{}-{}",
            output_store::COPY_REVIEW_RUN_ID_PREFIX,
            PERSONA_ID,
            crate::providers::utils::now(),
            uuid::Uuid::new_v4()
        )
    }

    /// Positive: a copy review's key gets its stub run (focus 'chat-copy',
    /// status 'complete') and the decisions are recorded under it.
    #[tokio::test]
    async fn submit_chat_copy_consent_decision_records_under_a_stub_run() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        let key = copy_review_key();
        let json = format!("[{}]", element_json("s1", "keep_private", None, false));

        submit_chat_copy_consent_decision(
            element_request(&key, &json),
            app.state(),
            app.state(),
            app.state(),
        )
        .await
        .expect("copy decisions are recorded");

        let mut conn = open_outputs_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        let (focus_id, status): (String, String) =
            sqlx::query_as("SELECT focus_id, status FROM focus_runs WHERE id = ?")
                .bind(&key)
                .fetch_one(&mut conn)
                .await
                .expect("the stub run exists");
        assert_eq!(focus_id, output_store::COPY_REVIEW_FOCUS_ID);
        assert_eq!(status, "complete");
        let rows = consent_rows(&key).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].0.as_str(), rows[0].1.as_str()),
            ("element_consent", "keep_private")
        );
    }

    /// Negative: a run id that is not a review key is refused, even for a run
    /// that exists, so the command cannot write answers into a real Focus run.
    #[tokio::test]
    async fn submit_chat_copy_consent_decision_refuses_a_real_run_id() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_run(RUN_ID, "awaiting_user").await;
        let json = format!("[{}]", element_json("s1", "release_original", None, false));

        let err = submit_chat_copy_consent_decision(
            element_request(RUN_ID, &json),
            app.state(),
            app.state(),
            app.state(),
        )
        .await
        .expect_err("not a review key");
        assert!(err.contains("run_id must start with"), "{err}");
        assert_eq!(total_consent_rows().await, 0);
    }

    /// The command also takes an API Chat send's review key (the API Chat
    /// review records its answers through it, commands/shared_log.rs
    /// is_review_run). Its own doc comment says it rejects any run_id that is
    /// not a COPY-review key; this pins what it really accepts.
    #[tokio::test]
    async fn submit_chat_copy_consent_decision_also_accepts_an_api_chat_send_key() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        let key = format!(
            "{}{}-x",
            output_store::API_SEND_REVIEW_RUN_ID_PREFIX,
            PERSONA_ID
        );
        let json = format!("[{}]", element_json("s1", "generalize", None, false));

        submit_chat_copy_consent_decision(
            element_request(&key, &json),
            app.state(),
            app.state(),
            app.state(),
        )
        .await
        .expect("an API Chat review key is accepted");
        assert_eq!(consent_rows(&key).await.len(), 1);
    }

    #[tokio::test]
    async fn submit_chat_copy_consent_decision_not_logged_in_writes_nothing() {
        let _env = setup().await;
        let app = mock_app_with_registry(shared_pool().await);
        let key = copy_review_key();
        let json = format!("[{}]", element_json("s1", "release_original", None, false));

        let err = submit_chat_copy_consent_decision(
            element_request(&key, &json),
            app.state(),
            app.state(),
            app.state(),
        )
        .await
        .expect_err("no key, no write");
        assert_eq!(err, "not logged in");
        assert_eq!(total_consent_rows().await, 0);
    }

    // ----- get_pending_cross_persona_confirmations ---------------------------

    async fn seed_fact(field: &str, value: &str, export: bool) {
        let mut conn = personal_store::open_personal_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        personal_store::create_entity_fact_with_provenance_conn(
            &mut conn,
            None,
            field,
            value,
            "personal",
            "test",
            if export { "persona-origin" } else { PERSONA_ID },
            export,
            export.then_some("persona-origin"),
            None,
        )
        .await
        .expect("seed fact");
    }

    fn pending_request() -> GetPendingCrossPersonaConfirmationsRequest {
        GetPendingCrossPersonaConfirmationsRequest {
            user_id: USER_ID.to_owned(),
            persona_id: PERSONA_ID.to_owned(),
        }
    }

    /// Positive: only facts flagged for cross-Persona export are listed, with
    /// their origin, and the IPC projection never carries the value. Nothing
    /// is written (the confirmation is per-session, decisions.id=546).
    #[tokio::test]
    async fn get_pending_cross_persona_confirmations_lists_flagged_facts_without_values() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_fact("employer", "SECRET-EMPLOYER", true).await;
        seed_fact("home_city", "SECRET-CITY", false).await;

        let listed =
            get_pending_cross_persona_confirmations(pending_request(), app.state(), app.state())
                .await
                .expect("listed");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].field_name, "employer");
        assert_eq!(
            listed[0].origin_persona_id.as_deref(),
            Some("persona-origin")
        );
        let wire = serde_json::to_string(&listed).unwrap();
        assert!(!wire.contains("SECRET"), "no value crosses IPC: {wire}");
        assert!(!wire.contains("field_value"), "{wire}");
    }

    /// Negative: no flagged fact, empty list (the run then has nothing to ask).
    #[tokio::test]
    async fn get_pending_cross_persona_confirmations_with_none_flagged_is_empty() {
        let _env = setup().await;
        let app = logged_in_app(shared_pool().await).await;
        seed_fact("home_city", "x", false).await;

        let listed =
            get_pending_cross_persona_confirmations(pending_request(), app.state(), app.state())
                .await
                .unwrap();
        assert!(listed.is_empty());
    }

    #[tokio::test]
    async fn get_pending_cross_persona_confirmations_not_logged_in_is_refused() {
        let _env = setup().await;
        let app = mock_app_with_registry(shared_pool().await);

        let err =
            get_pending_cross_persona_confirmations(pending_request(), app.state(), app.state())
                .await
                .expect_err("no key, no read");
        assert_eq!(err, "not logged in");
    }

    // ----- submit_friction_gate_decision -------------------------------------

    fn loosen_ceiling_request() -> crate::commands::persona::UpdateFocusSettingsRequest {
        crate::commands::persona::UpdateFocusSettingsRequest {
            persona_id: PERSONA_ID.to_owned(),
            focus_id: CLOUD_FRONTIER_DRAFT_FOCUS_ID.to_owned(),
            context_flow: None,
            library_visibility: None,
            privacy_tier: None,
            max_permitted_tier: Some(ExternalAccess::Unrestricted),
            focus_profile: None,
        }
    }

    async fn friction_rows(pool: &sqlx::SqlitePool) -> Vec<(String, Option<String>)> {
        sqlx::query_as(
            "SELECT decision, requested_max_permitted_tier
             FROM focus_settings_friction_decisions ORDER BY created_at, rowid",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn cloud_chat_ceiling(pool: &sqlx::SqlitePool) -> ExternalAccess {
        focus_settings_store::get_focus_settings(pool, PERSONA_ID, CLOUD_FRONTIER_DRAFT_FOCUS_ID)
            .await
            .unwrap()
            .unwrap()
            .max_permitted_tier
    }

    /// Decline path: "cancel" records the answer and applies nothing.
    #[tokio::test]
    async fn submit_friction_gate_decision_cancel_records_and_changes_nothing() {
        let _env = setup().await;
        let pool = shared_pool_with_persona().await;
        let app = logged_in_app(pool.clone()).await;
        let before = cloud_chat_ceiling(&pool).await;
        assert_ne!(before, ExternalAccess::Unrestricted);

        let applied = submit_friction_gate_decision(
            decision_request("cancel".to_owned(), loosen_ceiling_request()),
            app.state(),
            app.state(),
        )
        .await
        .expect("cancel is recorded");

        assert!(applied.is_none(), "cancel returns no settings");
        assert_eq!(cloud_chat_ceiling(&pool).await, before, "nothing applied");
        assert_eq!(
            friction_rows(&pool).await,
            vec![("cancel".to_owned(), Some("unrestricted".to_owned()))]
        );
    }

    /// Negative: an answer other than proceed/cancel, an unknown Focus and a
    /// request that loosens nothing are refused; nothing is recorded or applied.
    #[tokio::test]
    async fn submit_friction_gate_decision_rejects_bad_answers_and_writes_nothing() {
        let _env = setup().await;
        let pool = shared_pool_with_persona().await;
        let app = logged_in_app(pool.clone()).await;
        let before = cloud_chat_ceiling(&pool).await;

        let err = submit_friction_gate_decision(
            decision_request("approved".to_owned(), loosen_ceiling_request()),
            app.state(),
            app.state(),
        )
        .await
        .expect_err("unknown answer");
        assert!(err.starts_with("decision must be"), "{err}");

        let mut unknown_focus = loosen_ceiling_request();
        unknown_focus.focus_id = "no-such-focus".to_owned();
        let err = submit_friction_gate_decision(
            decision_request("proceed".to_owned(), unknown_focus),
            app.state(),
            app.state(),
        )
        .await
        .expect_err("unknown Focus");
        assert_eq!(err, "not_found");

        // Same ceiling as now: nothing loosens, so there is no gate to answer.
        let mut no_change = loosen_ceiling_request();
        no_change.max_permitted_tier = Some(before);
        submit_friction_gate_decision(
            decision_request("proceed".to_owned(), no_change),
            app.state(),
            app.state(),
        )
        .await
        .expect_err("nothing tripped the gate");

        assert!(friction_rows(&pool).await.is_empty());
        assert_eq!(cloud_chat_ceiling(&pool).await, before);
    }

    /// items.id=1047 (D3): with nobody logged in, the decision is refused
    /// with the same "not logged in" that update_focus_settings (the first
    /// entry point) gives, whether it is "proceed" or "cancel" (both write
    /// an audit row). Nothing is recorded and the ceiling is unchanged.
    #[tokio::test]
    async fn submit_friction_gate_decision_refuses_when_nobody_is_logged_in() {
        let _env = setup().await;
        let pool = shared_pool_with_persona().await;
        let app = mock_app_with_registry(pool.clone());
        assert!(
            app.state::<KeyRegistry>().user_id().await.is_none(),
            "nobody is logged in"
        );
        let before = cloud_chat_ceiling(&pool).await;

        for decision in ["proceed", "cancel"] {
            let err = submit_friction_gate_decision(
                decision_request(decision.to_owned(), loosen_ceiling_request()),
                app.state(),
                app.state(),
            )
            .await
            .expect_err("a decision needs a signed-in account");
            assert_eq!(err, "not logged in", "{decision}");
        }

        assert_eq!(cloud_chat_ceiling(&pool).await, before, "nothing applied");
        assert!(friction_rows(&pool).await.is_empty(), "nothing recorded");
    }

    /// items.id=638: a decision must carry the nonce update_focus_settings
    /// issued for this account, Persona, Focus and change, and only once. A
    /// missing, reused, other-Persona, other-account or other-change nonce is
    /// refused before anything is read or written, for "proceed" and "cancel".
    #[tokio::test]
    async fn submit_friction_gate_decision_needs_its_own_unused_nonce() {
        const OTHER_PERSONA: &str = "7a3c5e7f-9b1d-4f3a-8c5e-7a9b1c3d5e7f";
        let _env = setup().await;
        let pool = shared_pool_with_persona().await;
        let app = logged_in_app(pool.clone()).await;
        crate::test_support::grant_persona(&pool, USER_ID, OTHER_PERSONA).await;
        let before = cloud_chat_ceiling(&pool).await;
        let refused = crate::commands::friction_nonce::NONCE_REFUSED;

        let submit = |decision: &str, nonce: String| SubmitFrictionGateDecisionRequest {
            decision: decision.to_owned(),
            nonce,
            original_request: loosen_ceiling_request(),
        };

        for decision in ["proceed", "cancel"] {
            // Missing: none was issued, and an empty one is presented.
            let err = submit_friction_gate_decision(
                submit(decision, String::new()),
                app.state(),
                app.state(),
            )
            .await
            .expect_err("missing nonce");
            assert_eq!(err, refused, "missing, {decision}");

            // Issued for another Persona of the same account.
            let mut elsewhere = loosen_ceiling_request();
            elsewhere.persona_id = OTHER_PERSONA.to_owned();
            let nonce = crate::commands::friction_nonce::issue(USER_ID, &elsewhere);
            let err =
                submit_friction_gate_decision(submit(decision, nonce), app.state(), app.state())
                    .await
                    .expect_err("other Persona's nonce");
            assert_eq!(err, refused, "other Persona, {decision}");

            // Issued to another account for this very change.
            let nonce =
                crate::commands::friction_nonce::issue("someone-else", &loosen_ceiling_request());
            let err =
                submit_friction_gate_decision(submit(decision, nonce), app.state(), app.state())
                    .await
                    .expect_err("other account's nonce");
            assert_eq!(err, refused, "other account, {decision}");

            // Issued for a different change on the same Focus.
            let mut other_change = loosen_ceiling_request();
            other_change.max_permitted_tier = Some(ExternalAccess::AnonymousRequired);
            let nonce = crate::commands::friction_nonce::issue(USER_ID, &other_change);
            let err =
                submit_friction_gate_decision(submit(decision, nonce), app.state(), app.state())
                    .await
                    .expect_err("other change's nonce");
            assert_eq!(err, refused, "other change, {decision}");
        }
        assert!(friction_rows(&pool).await.is_empty(), "nothing recorded");
        assert_eq!(cloud_chat_ceiling(&pool).await, before, "nothing applied");

        // Reused: the first answer is taken, the same nonce a second time is not.
        let nonce = crate::commands::friction_nonce::issue(USER_ID, &loosen_ceiling_request());
        submit_friction_gate_decision(submit("cancel", nonce.clone()), app.state(), app.state())
            .await
            .expect("first use is recorded");
        let err = submit_friction_gate_decision(submit("proceed", nonce), app.state(), app.state())
            .await
            .expect_err("reused nonce");
        assert_eq!(err, refused);
        assert_eq!(
            friction_rows(&pool).await,
            vec![("cancel".to_owned(), Some("unrestricted".to_owned()))],
            "only the first answer was recorded"
        );
        assert_eq!(cloud_chat_ceiling(&pool).await, before, "nothing applied");
    }

    // ----- submit_extract_confirm: the layer it calls ------------------------
    //
    // The command cannot be called here (AppHandle<Wry>). These tests drive
    // the conductor/extract.rs helpers it calls, in its order, and assert what
    // each branch persists.

    async fn seed_extract_run(run_id: &str, fields: &[(&str, &str, &str)]) -> Vec<i64> {
        seed_run(run_id, "awaiting_extract_confirm").await;
        let candidates: Vec<ExtractCandidate> = fields
            .iter()
            .map(|(field, value, sensitivity)| ExtractCandidate {
                field_name: (*field).to_owned(),
                extracted_value: (*value).to_owned(),
                sensitivity: (*sensitivity).to_owned(),
                reason: Some("said in chat".to_owned()),
                confidence: 0.9,
                warn_flag: false,
                source: SOURCE_CONDUCTOR_BATCH.to_owned(),
            })
            .collect();
        extract::persist_candidates(USER_ID, PERSONA_ID, &key_hex_str(), run_id, &candidates)
            .await
            .expect("persist candidates")
    }

    /// The live singleton fact for `field`, if any: (value, source).
    async fn memory(field: &str) -> Option<(String, String)> {
        let mut conn = personal_store::open_personal_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        sqlx::query(
            "SELECT field_value, source FROM entity_facts
             WHERE entity_id IS NULL AND field_name = ? AND valid_until IS NULL",
        )
        .bind(field)
        .fetch_optional(&mut conn)
        .await
        .unwrap()
        .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
    }

    /// (status, extracted_value, confirmed_value, persisted_at IS NOT NULL)
    async fn candidate(id: i64) -> (String, String, Option<String>, bool) {
        let mut conn = open_outputs_db(USER_ID, PERSONA_ID, &key_hex_str())
            .await
            .unwrap();
        sqlx::query_as(
            "SELECT status, extracted_value, confirmed_value, persisted_at IS NOT NULL
             FROM extract_confirm_candidates WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&mut conn)
        .await
        .unwrap()
    }

    /// Confirmed branch: field name and sensitivity come from the DB, the
    /// user's (edited) value is written to personal.db, and the candidate ends
    /// confirmed and persisted. The other candidate is untouched.
    #[tokio::test]
    async fn extract_confirm_layer_confirmed_candidate_writes_memory() {
        let _env = setup().await;
        let k = key_hex_str();
        let ids = seed_extract_run(
            RUN_ID,
            &[
                ("employer", "Acme", "personal"),
                ("home_city", "Leeds", "personal"),
            ],
        )
        .await;

        let fields = extract::get_candidate_fields(USER_ID, PERSONA_ID, &k, ids[0])
            .await
            .unwrap()
            .expect("candidate exists");
        assert_eq!(
            (fields.field_name.as_str(), fields.sensitivity.as_str()),
            ("employer", "personal")
        );
        extract::persist_confirmed_field(
            USER_ID,
            PERSONA_ID,
            &k,
            &fields.field_name,
            "Acme Ltd",
            &fields.sensitivity,
        )
        .await
        .unwrap();
        extract::mark_candidate_decided(USER_ID, PERSONA_ID, &k, ids[0], true, Some("Acme Ltd"))
            .await
            .unwrap();
        extract::set_persisted_at(USER_ID, PERSONA_ID, &k, ids[0])
            .await
            .unwrap();

        assert_eq!(
            memory("employer").await,
            Some(("Acme Ltd".into(), "extract_confirm".into()))
        );
        assert_eq!(
            candidate(ids[0]).await,
            (
                "confirmed".into(),
                "Acme".into(),
                Some("Acme Ltd".into()),
                true
            )
        );
        assert!(
            extract::load_unrecovered_rows(USER_ID, PERSONA_ID, &k, RUN_ID)
                .await
                .unwrap()
                .is_empty()
        );
        let pending: Vec<i64> = extract::load_pending_candidates(USER_ID, PERSONA_ID, &k, RUN_ID)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(pending, [ids[1]]);
        assert_eq!(memory("home_city").await, None);
    }

    /// Decline path: a declined candidate is marked declined and writes no
    /// memory; it is neither pending nor a recovery target afterwards.
    #[tokio::test]
    async fn extract_confirm_layer_declined_candidate_writes_no_memory() {
        let _env = setup().await;
        let k = key_hex_str();
        let ids = seed_extract_run(RUN_ID, &[("health_condition", "asthma", "medical")]).await;

        extract::mark_candidate_decided(USER_ID, PERSONA_ID, &k, ids[0], false, None)
            .await
            .unwrap();

        assert_eq!(
            memory("health_condition").await,
            None,
            "a decline stores nothing"
        );
        assert_eq!(candidate(ids[0]).await.0, "declined");
        assert_eq!(
            extract::count_pending(USER_ID, PERSONA_ID, &k, RUN_ID)
                .await
                .unwrap(),
            0
        );
        assert!(
            extract::load_unrecovered_rows(USER_ID, PERSONA_ID, &k, RUN_ID)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Recovery branch: a candidate marked confirmed whose personal.db write
    /// never finished is a recovery target (with the stored sensitivity and
    /// confirmed value) until set_persisted_at; replaying the write is
    /// idempotent.
    #[tokio::test]
    async fn extract_confirm_layer_confirmed_but_unpersisted_is_recovered() {
        let _env = setup().await;
        let k = key_hex_str();
        let ids = seed_extract_run(RUN_ID, &[("annual_income", "50k", "financial")]).await;

        extract::mark_candidate_decided(USER_ID, PERSONA_ID, &k, ids[0], true, Some("55k"))
            .await
            .unwrap();
        let unrecovered = extract::load_unrecovered_rows(USER_ID, PERSONA_ID, &k, RUN_ID)
            .await
            .unwrap();
        assert_eq!(
            unrecovered,
            vec![(
                ids[0],
                "annual_income".into(),
                "55k".into(),
                "financial".into()
            )]
        );
        assert_eq!(memory("annual_income").await, None);

        for _ in 0..2 {
            extract::persist_confirmed_field(
                USER_ID,
                PERSONA_ID,
                &k,
                "annual_income",
                "55k",
                "financial",
            )
            .await
            .unwrap();
        }
        extract::set_persisted_at(USER_ID, PERSONA_ID, &k, ids[0])
            .await
            .unwrap();
        assert_eq!(
            memory("annual_income").await.map(|m| m.0),
            Some("55k".into())
        );
        assert!(
            extract::load_unrecovered_rows(USER_ID, PERSONA_ID, &k, RUN_ID)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Skip branch: an id that is not a candidate has no fields, and another
    /// run's candidate is not in this run's processing set (pending or
    /// unrecovered), so the command skips it without writing.
    #[tokio::test]
    async fn extract_confirm_layer_unknown_or_foreign_candidate_is_outside_the_run() {
        let _env = setup().await;
        let k = key_hex_str();
        let mine = seed_extract_run(RUN_ID, &[("employer", "Acme", "personal")]).await;
        let other = seed_extract_run("run-other", &[("employer", "Other", "personal")]).await;

        assert!(
            extract::get_candidate_fields(USER_ID, PERSONA_ID, &k, 999_999)
                .await
                .unwrap()
                .is_none()
        );
        let set: Vec<i64> = extract::load_pending_candidates(USER_ID, PERSONA_ID, &k, RUN_ID)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(set, mine);
        assert!(!set.contains(&other[0]));
    }

    /// The IPC shape the command parses: confirmed_value may be null in JSON,
    /// which is what the command's validation pass rejects for confirmed=true.
    #[test]
    fn extract_confirm_decision_parses_the_documented_shape() {
        let parsed: Vec<ExtractConfirmDecision> = serde_json::from_str(
            r#"[{"candidate_id":1,"confirmed":true,"extracted_value":"a","confirmed_value":null},
                {"candidate_id":2,"confirmed":false,"extracted_value":"b","confirmed_value":null}]"#,
        )
        .unwrap();
        assert!(parsed[0].confirmed && parsed[0].confirmed_value.is_none());
        assert!(!parsed[1].confirmed);
    }

    /// The body of submit_extract_confirm, from this file's source.
    fn submit_extract_confirm_source() -> &'static str {
        let src = include_str!("consent.rs");
        let start = src
            .find("pub async fn submit_extract_confirm(")
            .expect("the command exists");
        let len = src[start..].find("\n}\n").expect("the command ends");
        &src[start..start + len]
    }

    /// DEFECT (items.id=669 rider 1): PINS TODAY'S WRONG BEHAVIOUR.
    /// submit_extract_confirm loops over the decisions the REQUEST names, not
    /// over the run's pending candidates, and after the loop checks only for
    /// confirmed-but-unpersisted rows before setting status='complete'. A
    /// candidate the request leaves out (or a request with "[]") stays
    /// 'pending' with its extracted value. The fix (refuse to complete while
    /// any candidate is pending, or decline/delete the rest) must invert this
    /// test.
    #[test]
    fn defect_submit_extract_confirm_completes_without_checking_for_undecided_candidates() {
        let body = submit_extract_confirm_source();
        assert!(
            body.contains("for d in &decisions {"),
            "loops over the request"
        );
        let after_loop = &body[body
            .find("let unrecovered_after")
            .expect("the post-loop guard")..];
        let complete = after_loop
            .find("\"complete\"")
            .expect("the command sets complete");
        let guard = &after_loop[..complete];
        assert!(
            !guard.contains("load_pending_candidates") && !guard.contains("count_pending"),
            "a pending check before 'complete' exists: the defect is fixed, invert this test"
        );
    }

    /// DEFECT (rider 1, consequence): PINS TODAY'S WRONG BEHAVIOUR. A run that
    /// is set 'complete' (as submit_extract_confirm does) with one candidate
    /// undecided keeps that candidate 'pending' with its extracted value, and
    /// the post-output sweep never removes it, however old, because
    /// 'complete' is outside POST_OUTPUT_STATUSES. A declined candidate's
    /// extracted value is kept the same way. The fix must invert this test.
    #[tokio::test]
    async fn defect_an_undecided_extract_candidate_outlives_the_completed_run() {
        let _env = setup().await;
        let k = key_hex_str();
        let ids = seed_extract_run(
            RUN_ID,
            &[
                ("employer", "Acme", "personal"),
                ("health_condition", "asthma", "medical"),
            ],
        )
        .await;

        // The request decided only the first candidate (declined).
        extract::mark_candidate_decided(USER_ID, PERSONA_ID, &k, ids[0], false, None)
            .await
            .unwrap();
        output_store::set_focus_run_status(USER_ID, PERSONA_ID, &k, RUN_ID, "complete")
            .await
            .unwrap();

        let far_future = chrono::Utc::now() + chrono::Duration::days(3650);
        let swept = output_store::sweep_post_output_runs(USER_ID, PERSONA_ID, &k, far_future)
            .await
            .unwrap();
        assert!(swept.settled.is_empty());

        assert_eq!(
            output_store::get_focus_run_status(USER_ID, PERSONA_ID, &k, RUN_ID)
                .await
                .unwrap()
                .as_deref(),
            Some("complete")
        );
        let left = extract::load_pending_candidates(USER_ID, PERSONA_ID, &k, RUN_ID)
            .await
            .unwrap();
        assert_eq!(
            left.len(),
            1,
            "today: the undecided candidate is still pending"
        );
        assert_eq!(left[0].id, ids[1]);
        assert_eq!(left[0].extracted_value, "asthma");
        assert_eq!(
            candidate(ids[0]).await.1,
            "Acme",
            "today: the declined candidate keeps its extracted value too"
        );
    }

    /// DEFECT (rider 1, documentation): PINS TODAY'S DISAGREEMENT. The command
    /// writes personal.db FIRST and marks the candidate decided second; the
    /// header of conductor/extract.rs ("Cross-database write sequence") says
    /// the opposite (mark_candidate_decided is step 1, persist_confirmed_field
    /// step 2). Whichever order is right, the fix must make the two agree and
    /// invert this test.
    #[test]
    fn defect_extract_confirm_write_order_disagrees_with_the_extract_rs_header() {
        let body = submit_extract_confirm_source();
        let persist = body.find("extract::persist_confirmed_field(").unwrap();
        let mark = body.find("extract::mark_candidate_decided(").unwrap();
        assert!(persist < mark, "the command writes personal.db first");

        let header = include_str!("../conductor/extract.rs");
        let header = &header[..header.find("\nuse ").unwrap()];
        let step1 = header
            .find("1. mark_candidate_decided()")
            .expect("header step 1");
        let step2 = header
            .find("2. persist_confirmed_field()")
            .expect("header step 2");
        assert!(step1 < step2, "the header marks decided first");
    }
}
