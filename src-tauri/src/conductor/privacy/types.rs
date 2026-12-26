// src-tauri/src/conductor/privacy/types.rs

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::conductor::tokens::ExternalAccess;

// -- AbstractionPolicy --------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum AbstractionPolicy {
    Pass,
    Omit,
    Summarize,
    RangeOnly,
    NotPermitted,
    /// Invariant-violation variant: carries the raw unrecognised policy string.
    /// Used for golden-vector defensive tests and future deserialisation of
    /// corrupted DB rows. apply_abstraction() treats this as Omit (fail-closed).
    /// Never constructed in production code paths.
    Unknown(String),
}

impl AbstractionPolicy {
    #[allow(clippy::should_implement_trait)] // Returns Self not Result; cannot impl std::str::FromStr.
    pub fn from_str(s: &str) -> Self {
        match s {
            "pass" => Self::Pass,
            "omit" => Self::Omit,
            "summarize" => Self::Summarize,
            "range_only" => Self::RangeOnly,
            "not_permitted" => Self::NotPermitted,
            other => Self::Unknown(other.to_string()),
        }
    }
}

// -- Sensitivity --------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sensitivity {
    General,
    Personal,
    Medical,
    Financial,
}

impl Sensitivity {
    pub fn severity(&self) -> u8 {
        match self {
            Sensitivity::General => 1,
            Sensitivity::Personal => 2,
            Sensitivity::Medical => 3,
            Sensitivity::Financial => 4,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Sensitivity::General => "general",
            Sensitivity::Personal => "personal",
            Sensitivity::Medical => "medical",
            Sensitivity::Financial => "financial",
        }
    }
}

/// String -> Sensitivity -> severity mapping. Mirrors executor.rs's
/// to_gate_track() fail-safe: unrecognised/"general" values map to General.
/// Relocated from commands/library.rs (items.id=416) so lifecycle.rs's
/// creation-time output_scan call can share it instead of duplicating the
/// same match arm.
pub(crate) fn sensitivity_severity(sensitivity: &str) -> u8 {
    match sensitivity {
        "personal" => Sensitivity::Personal,
        "medical" => Sensitivity::Medical,
        "financial" => Sensitivity::Financial,
        _ => Sensitivity::General,
    }
    .severity()
}

// -- PersonalField ------------------------------------------------------------
// Mirrors Python's PersonalField dataclass.
// field_value is decrypted plaintext -- never logged, never serialised.

#[derive(Debug, Clone)]
pub struct PersonalField {
    pub field_name: String,
    pub field_value: String,
    pub sensitivity: Sensitivity,
    pub sensitivity_severity: u8,
    pub source_id: String,
    pub abstraction_tier2: AbstractionPolicy,
    pub abstraction_tier3: AbstractionPolicy,
}

// -- PersonalTrack ------------------------------------------------------------
// Mirrors Python's PersonalTrack. Sealed after INITIALIZE phase.
// IndexMap preserves insertion order -- required for approved_fields
// ordering parity with Python (dict preserves insertion order, 3.7+).

#[derive(Debug, Default)]
pub struct PersonalTrack {
    fields: IndexMap<String, PersonalField>,
    sealed: bool,
}

impl PersonalTrack {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_field(&mut self, field: PersonalField) -> Result<(), &'static str> {
        if self.sealed {
            return Err("PersonalTrack is sealed -- cannot modify after INITIALIZE");
        }
        self.fields.insert(field.field_name.clone(), field);
        Ok(())
    }

    pub fn seal(&mut self) {
        self.sealed = true;
    }

    pub fn is_sealed(&self) -> bool {
        self.sealed
    }

    pub fn fields(&self) -> &IndexMap<String, PersonalField> {
        &self.fields
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }
}

// -- Gate result types --------------------------------------------------------

#[derive(Debug)]
pub struct Gate1Result {
    pub approved_fields: IndexMap<String, String>,
    pub withheld_fields: Vec<String>,
    pub fields_shared: Vec<String>,
    pub floor_clamped_fields: Vec<String>,
    pub disclosure_log_id: String,
}

#[derive(Debug)]
pub struct Gate2Result {
    pub flagged: bool,
    pub matched_field_names: Vec<String>,
    /// items.id=735: highest `sensitivity_severity` among the matched fields,
    /// 0 when nothing matched. Severity only, never a value.
    pub matched_max_severity: u8,
}

/// items.id=501 slice 2: a span gate3 silently resolved from a prior or
/// standing decision (partition_by_prior_decision) -- so it is NOT in the
/// consent_request payload -- reported back with its offsets so a caller
/// that produces output text (the copy review) can apply the decision.
/// Without this, a copied text would carry the original of a span the user
/// had already kept private. Offsets are byte offsets into the reviewed
/// content, same as ConsentSpanItem's.
#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct AutoResolvedSpan {
    // u32, not usize: this type crosses IPC (Gate3ReviewResult) and specta
    // forbids exporting usize. An offset past u32::MAX saturates to u32::MAX,
    // which is out of range for any real text, so the frontend's offset
    // validation fails the copy rather than mis-applying it.
    pub start_byte: u32,
    pub end_byte: u32,
    /// "generalize" | "keep_private" | "release_original"
    pub decision: String,
    pub suggestion_text: Option<String>,
    pub user_modified_text: Option<String>,
    /// items.id=924: the answers this span allows (allowed_answers.rs). ALL for a
    /// span the Privacy Filter found; the partition has already applied the rule to
    /// `decision`.
    pub allowed: crate::conductor::privacy::allowed_answers::AllowedAnswers,
}

#[derive(Debug, Default)]
pub struct Gate3Result {
    pub approved: bool,
    pub blocked: bool,
    pub plain_language: Option<String>,
    /// Privacy Filter identified spans and emitted consent_request event.
    /// Execution is paused — waiting for per-element user decision.
    /// When true: approved=false, blocked=false.
    pub pending_consent: bool,
    /// Privacy Filter call exceeded the timeout window.
    /// gate_timeout event written to disclosure_log before returning.
    /// When true: approved=false, blocked=true.
    pub timeout: bool,
    /// items.id=321: set only by the tier-ceiling block (Check 1) so a
    /// caller can offer "raise max_permitted_tier to at least this" without
    /// parsing plain_language's bracketed button text. None on every other
    /// block/approve path.
    pub target_tier: Option<u8>,
    /// items.id=321: the space_max_permitted_tier that failed the ceiling
    /// check, paired with target_tier above. None outside that one path.
    /// items.id=448: retyped from u8 to ExternalAccess -- gate3.rs's Check 1
    /// already has focus_external_access: ExternalAccess in hand when it
    /// populates this field, so the field's own type now matches directly.
    pub space_max_permitted_tier: Option<ExternalAccess>,
    /// items.id=501 slice 2: spans silently resolved from a prior/standing
    /// decision. Populated on EVERY return path that went through
    /// partition_by_prior_decision (all-auto approved, all-auto blocked, and
    /// the partly-auto pending_consent path); empty otherwise.
    pub auto_resolved: Vec<AutoResolvedSpan>,
    /// items.id=716: the spans the consent_request event asked the user about
    /// (the same items the event payload carries), so a caller that has to
    /// apply the user's answers itself (the API Chat send, where the server is
    /// what sends) can find each span's offsets. Empty on every path except
    /// pending_consent. Not part of the IPC projection.
    pub review_spans: Vec<ConsentSpanItem>,
}

/// IPC-safe projection of Gate3Result — Gate3Result itself derives neither
/// Serialize nor specta::Type (it's an internal gate3.rs/executor.rs return
/// type). Field-for-field mirror; see Gate3Result's own doc comments for
/// what each bool means.
#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct Gate3ReviewResult {
    pub approved: bool,
    pub blocked: bool,
    pub pending_consent: bool,
    pub timeout: bool,
    pub plain_language: Option<String>,
    pub target_tier: Option<u8>,
    pub space_max_permitted_tier: Option<ExternalAccess>,
    /// See Gate3Result::auto_resolved. Only the copy review consumes it.
    pub auto_resolved: Vec<AutoResolvedSpan>,
}

impl From<Gate3Result> for Gate3ReviewResult {
    fn from(r: Gate3Result) -> Self {
        Self {
            approved: r.approved,
            blocked: r.blocked,
            pending_consent: r.pending_consent,
            timeout: r.timeout,
            plain_language: r.plain_language,
            target_tier: r.target_tier,
            space_max_permitted_tier: r.space_max_permitted_tier,
            auto_resolved: r.auto_resolved,
        }
    }
}

// -- Privacy Guardian Gate 3 IPC types ----------------------------------------
//
// These types cross the Tauri IPC boundary and must derive Serialize,
// Deserialize, and specta::Type as appropriate.
//
// ConsentRequestPayload / ConsentSpanItem / ReviewTier: emitted as the
// consent_request push event payload (Serialize + specta::Type).
//
// ElementDecision: received from the frontend per-element return command
// (Deserialize + specta::Type).

/// Review tier assigned by gate3 based on confidence scores, sensitivity, and
/// destination risk. Determines the visual weight of the consent modal
/// section a span is grouped into.
/// Serialises as "low" | "medium" | "high".
///
/// items.id=406 (decisions.id=754): renamed from Easy/Medium/High to
/// Low/Medium/High -- Jason approved this as the full terminology (not just
/// a display-string swap) so code doesn't say "easy" while the UI says "Low
/// risk". Now assigned per-span (see gate3.rs::assign_review_tier_for_span),
/// not once for a whole batch of spans.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum ReviewTier {
    /// High-confidence structural PII (score >= 0.90). Minimal friction.
    Low,
    /// Moderate confidence or contextual content (score >= 0.70).
    Medium,
    /// Low confidence, Medical-mapped category, or high destination risk.
    /// Err toward High when uncertain (D6-362).
    High,
}

/// A single identified span within the consent_request payload.
/// One item per entity returned by the Privacy Filter.
#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct ConsentSpanItem {
    /// Unique ID within this gate invocation. Used to correlate ElementDecision
    /// responses from the frontend back to the original span.
    pub span_id: String,
    /// Raw category label from the Privacy Filter (e.g. "private_person").
    pub category: String,
    /// Human-readable label for display (e.g. "Person name").
    /// Derived from the QR taxonomy mapping in gate3.rs.
    pub user_label: String,
    /// The original text identified by the Privacy Filter.
    pub original_text: String,
    /// Pre-populated generalization suggestion (e.g. "[person]").
    /// None if no rule matches — frontend renders an editable placeholder.
    pub suggestion: Option<String>,
    /// Byte offset of the span start in the original content text (inclusive).
    /// Slicing must use byte indexing: &text[start_byte..end_byte].
    pub start_byte: usize,
    /// Byte offset of the span end in the original content text (exclusive).
    pub end_byte: usize,
    /// Confidence score from the Privacy Filter in [0.0, 1.0].
    pub score: f32,
    /// items.id=406 (decisions.id=754): this span's own review tier --
    /// independently assigned per span (fact profile x destination risk),
    /// not shared across the whole payload. The frontend groups spans into
    /// three sections (Low/Medium/High) keyed on this field.
    pub review_tier: ReviewTier,
    /// items.id=406 (decisions.id=756/757): the stable fact identity gate3
    /// resolved for this span (Layer 1 content-hash, Layer 2 within-
    /// conversation coreference, or Layer 3 entity_facts match) -- `None`
    /// when none of the three deterministic layers resolved it. Echoed back
    /// unchanged by the frontend in the matching ElementDecision so the
    /// user's decision can be persisted and reapplied later (conversation-
    /// scoped by default, Persona-scoped only if the user explicitly opts
    /// in) -- this round-trip is what makes silent reapplication possible;
    /// gate3 never re-derives it from the frontend's own say-so.
    pub fact_key: Option<String>,
    /// items.id=924: the answers this span allows (allowed_answers.rs). ALL for a
    /// span the Privacy Filter found; less only for a span raised by source. Display
    /// information for the frontend: the server applies the rule whatever it sends.
    pub allowed: crate::conductor::privacy::allowed_answers::AllowedAnswers,
    /// items.id=1087: spans of this review with the same value are one question,
    /// answered once. Good for this review only, and never remembered.
    pub same_as: Option<String>,
}

/// Full payload for the consent_request push event emitted by gate3.
/// Received by the frontend to populate the Privacy Guardian modal.
#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct ConsentRequestPayload {
    /// ID of the paused FocusRun — used by the frontend to route the
    /// per-element return command back to the correct run.
    pub focus_run_id: String,
    /// Display name of the Focus being executed (shown in the modal header).
    pub focus_name: String,
    /// items.id=406: NOT used for per-row layout anymore -- each span now
    /// carries its own `review_tier` (see ConsentSpanItem), and the frontend
    /// groups rows into sections by that field. This top-level field is kept
    /// only for the documented empty-spans-forced-High edge case (gate3.rs:
    /// severity/destination-risk forces High with zero PF detections) --
    /// there's no span to carry a tier in that case, so the frontend falls
    /// back to this field to know which section chrome to show.
    pub review_tier: ReviewTier,
    /// Identified spans. May be empty — see gate3.rs zero-span handling.
    pub spans: Vec<ConsentSpanItem>,
}

/// The user's decision type for a single identified span.
/// Deserialises from "generalize" | "keep_private" | "release_original".
#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum ElementDecisionKind {
    /// Replace the identified span with the generalisation suggestion.
    Generalize,
    /// Remove the span from content entirely before sending.
    KeepPrivate,
    /// Send the original identified text as-is.
    ReleaseOriginal,
}

/// items.id=1089: what the user ticked. `This` is the narrower choice (this online
/// service, or copies on a copy review), `All` every online service. Keep private
/// counts everywhere whichever is sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum RememberChoice {
    #[default]
    No,
    This,
    All,
}

/// Per-element decision returned from the frontend after the user reviews
/// the Privacy Guardian modal. One ElementDecision per ConsentSpanItem.
#[derive(Debug, Deserialize, specta::Type)]
pub struct ElementDecision {
    /// Matches ConsentSpanItem.span_id for this decision.
    pub span_id: String,
    /// The user's choice for this span.
    pub decision: ElementDecisionKind,
    /// The suggestion text that was displayed to the user (original, unedited).
    /// Required per IPC flag: per-element return must include original suggestion.
    pub suggestion_text: Option<String>,
    /// The text the user actually entered, if they edited the suggestion.
    /// None if the user accepted the suggestion without modification.
    pub user_modified_text: Option<String>,
    /// items.id=406: echoed back unchanged from the matching
    /// ConsentSpanItem.category -- persisted alongside the decision so a
    /// LATER gate3 call has something to query against even for facts that
    /// never resolved a fact_key (category alone isn't a resolvable
    /// identity, but is retained for audit/debugging parity with
    /// disclosure_log's own category column).
    pub category: String,
    /// items.id=406: echoed back unchanged from the matching
    /// ConsentSpanItem.fact_key. `None` when gate3 couldn't resolve a
    /// stable identity for this span -- such a decision is still recorded
    /// (audit trail) but can never be found again by a future prior-
    /// decision query, so it will always re-ask next time.
    pub fact_key: Option<String>,
    /// items.id=406, items.id=1089: the "remember this decision" choice, off by
    /// default. Ignored when `fact_key` is None. Who a release is for is decided
    /// server-side from the review's own record, never sent by the webview.
    #[serde(default)]
    pub remember: RememberChoice,
}

// -- Extract-and-confirm IPC types --------------------------------------------
//
// These types cross the Tauri IPC boundary for the extract-and-confirm flow
// (item 20). Both derive specta::Type for TypeScript generation.
//
// ExtractedCandidate: emitted in the extract_confirm_request push event payload.
// ExtractConfirmDecision: received per candidate in submit_extract_confirm.

/// A single extraction candidate surfaced to the frontend for confirmation.
/// Emitted as part of the extract_confirm_request push event payload.
/// candidate_id is i64 (INTEGER PRIMARY KEY in extract_confirm_candidates).
#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct ExtractedCandidate {
    /// Row id in extract_confirm_candidates. i64 matches INTEGER PRIMARY KEY.
    pub candidate_id: i64,
    pub field_name: String,
    pub extracted_value: String,
    /// Sensitivity tier: "medical" | "financial" | "personal".
    pub sensitivity: String,
    /// One sentence explaining why this fact was extracted.
    pub reason: Option<String>,
    /// Confidence in [0.6, 1.0] -- values below 0.6 are suppressed pre-persist.
    pub confidence: f64,
    /// True when confidence is in the 0.6-0.8 warn band.
    /// Frontend should surface a lower-confidence indicator for these candidates.
    pub warn_flag: bool,
    /// Provenance (decisions.id=623): "conductor_batch" | "ingest_pathway_a" | "quick_close".
    /// None only for rows persisted before outputs_002.sql added this column.
    pub source: Option<String>,
}

/// The user's decision for a single extraction candidate.
/// Received from the frontend via submit_extract_confirm.
///
/// confirmed_value must be Some(String) when confirmed == true.
/// Violation of this invariant is treated as a command validation error:
/// submit_extract_confirm rejects the entire call before any DB mutation.
///
/// extracted_value is included for audit provenance -- preserved alongside
/// confirmed_value so the original extraction is never lost even when the
/// user edits before confirming.
#[derive(Debug, Clone, Deserialize, specta::Type)]
pub struct ExtractConfirmDecision {
    /// Matches ExtractedCandidate.candidate_id.
    pub candidate_id: i64,
    /// True if the user accepted this candidate for storage.
    pub confirmed: bool,
    /// The original extracted value (audit provenance -- always required).
    pub extracted_value: String,
    /// The value the user accepted, possibly edited. Must be Some when confirmed == true.
    pub confirmed_value: Option<String>,
}
