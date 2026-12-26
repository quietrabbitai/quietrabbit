// src-tauri/src/conductor/types.rs
//
// Context track types for the Conductor execution engine.
// Expanded from stubs — full port of conductor/context.py.
//
// Three tracks hold state during a focus run:
//   PersonalTrack    — personal fields from personal.db (sealed after INITIALIZE)
//   TaskTrack        — accumulates step outputs during execution
//   SharedStateTrack — content approved for cross-tier use via PG_GATE_3
//
// PersonalContextManifest — checkpoint metadata (field names + hashes only,
//   never field values). Used by the resume staleness check (items.id=681,
//   conductor/resume_staleness.rs), which compares field_hashes only.
//
// INVARIANT: PersonalTrack is NEVER serialized to snapshots.
//   Re-fetched fresh from personal.db on every resume.
//   Only field names + content hashes + source versions go into manifest.
//   This does NOT mean a snapshot holds no personal values: it holds step outputs
//   and disclosure buffers, which carry the values approved for each step (raw at
//   abstraction tier 1, abstracted from tier 2 up), encrypted at rest in the
//   persona's outputs.db (decisions.id=865). Snapshots of parked runs are removed
//   by the retention sweep (items.id=681, conductor/run_retention.rs).

use std::collections::HashMap;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

// ---------------------------------------------------------------------------
// TrackError
// ---------------------------------------------------------------------------

/// Errors produced by PersonalTrack mutation after seal.
/// Python oracle: RuntimeError("PersonalTrack is sealed …")
#[derive(Debug, Error)]
pub enum TrackError {
    #[error("PersonalTrack is sealed — cannot modify after INITIALIZE")]
    SealedTrack,
}

// ---------------------------------------------------------------------------
// PersonalDBDecryptionError
// ---------------------------------------------------------------------------

/// SQLCipher key rejected or personal.db is corrupt.
/// Raised by personal_store::load_personal_track() when the database
/// cannot be opened with the provided key.
#[derive(Debug, Error)]
#[error("{plain_language}")]
pub struct PersonalDBDecryptionError {
    pub plain_language: String,
}

// ---------------------------------------------------------------------------
// PersonalField
// ---------------------------------------------------------------------------

/// A single personal field loaded from personal.db for this run.
/// field_value is the decrypted value — held in memory only,
/// never written to snapshots or logs.
///
/// #[serde(skip)] on field_value: this struct may be serialized for IPC
/// responses (abstracted view), but the raw value must never be included.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonalField {
    pub field_name: String,
    #[serde(skip)]
    pub field_value: String, // decrypted — never serialized
    pub sensitivity: String,
    pub sensitivity_severity: i32,
    pub source_id: String,
    pub abstraction_tier2: String,
    pub abstraction_tier3: String,
}

impl PersonalField {
    /// SHA-256 of "field_name:field_value".
    /// Delimiter is colon — matches Python oracle: f"{name}:{value}".encode("utf-8")
    /// Used by PersonalContextManifest to detect value changes between snapshots
    /// without storing the value itself.
    pub fn compute_content_hash(&self) -> String {
        let payload = format!("{}:{}", self.field_name, self.field_value);
        let mut hasher = Sha256::new();
        hasher.update(payload.as_bytes());
        format!("{:x}", hasher.finalize())
    }
}

// ---------------------------------------------------------------------------
// EntityFact
// ---------------------------------------------------------------------------

/// A single entity_facts row loaded from personal.db for this run.
/// Cross-Persona Data Provenance (decisions.id=546, items.id=27).
///
/// field_value is the decrypted value — held in memory only,
/// never written to snapshots or logs. Mirrors PersonalField's
/// #[serde(skip)] treatment.
///
/// source_persona_id / cross_persona_export / origin_persona_id are
/// immutable at the DB layer (trg_entity_facts_provenance_immutable,
/// personal_001.sql) — this struct is a read-only snapshot of that state,
/// not a mutation surface. The decisions.id=424 context-assembly
/// enforcement check (same-Persona facts include normally,
/// cross_persona_export=true facts require per-session confirmation via
/// decisions.id=639's pre-Focus-start IPC flow, mismatched
/// source_persona_id/cross_persona_export=false is a hard block) is
/// implemented in lifecycle.rs::apply_entity_fact_provenance_check().
/// This struct only carries the data that check reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityFact {
    /// entity_facts.id (TEXT PRIMARY KEY, personal_001.sql). Stable identifier
    /// used by the pre-Focus-start cross-Persona confirmation IPC flow
    /// (decisions.id=639, items.id=27) to reference a specific fact in the
    /// user's confirm/decline answer.
    pub id: String,
    pub entity_id: Option<String>,
    pub field_name: String,
    #[serde(skip)]
    pub field_value: String, // decrypted — never serialized
    pub sensitivity: String,
    pub sensitivity_severity: i32,
    pub source_persona_id: String,
    pub cross_persona_export: bool,
    pub origin_persona_id: Option<String>,
    /// personal_019 (items.id=973): 1 this computer only, 0 the user said it is
    /// ordinary, None never asked. Read through high_risk::held.
    #[serde(default)]
    pub restricted: Option<i64>,
}

impl EntityFact {
    /// SHA-256 of "entity_id:field_name:field_value" (entity_id empty string
    /// when None). Mirrors PersonalField::compute_content_hash — colon
    /// delimiter, same manifest-hash purpose. entity_id included because
    /// (entity_id, field_name) — not field_name alone — is the fact's
    /// identity per the partial-unique-index design in personal_001.sql.
    pub fn compute_content_hash(&self) -> String {
        let entity_part = self.entity_id.as_deref().unwrap_or("");
        let payload = format!("{}:{}:{}", entity_part, self.field_name, self.field_value);
        let mut hasher = Sha256::new();
        hasher.update(payload.as_bytes());
        format!("{:x}", hasher.finalize())
    }
}

/// A cross-Persona entity_facts row that `apply_entity_fact_provenance_check`
/// omitted from context this run (lifecycle.rs) — either the user declined it
/// via decisions.id=639's pre-Focus-start IPC flow, or it was never presented
/// (created between that pre-run query and this INITIALIZE-phase read, the
/// race decisions.id=639's extended notes name and accept). Carried on
/// RunStatusPayload (decisions.id=815, items.id=27) so the frontend has a live
/// signal beyond the disclosure_log row this same omission already writes.
/// No field_value, matching EntityFact/PendingCrossPersonaFact's
/// no-raw-values convention.
#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct OmittedCrossPersonaFact {
    pub field_name: String,
    pub sensitivity: String,
    pub origin_persona_id: Option<String>,
}

// ---------------------------------------------------------------------------
// GroupFact
// ---------------------------------------------------------------------------

/// A single group_facts row loaded from one group.db for this run
/// (items.id=296, GROUP_DB_DESIGN_20260802.md Section 3).
///
/// Deliberately NOT EntityFact: reusing EntityFact would mean fabricating
/// values for fields that don't apply to group facts (a fake
/// source_persona_id, cross_persona_export always false) for data that was
/// never a personal fact, and — more concretely — EntityFact's map key
/// ("entity_id:field_name", entity_id empty for every singleton) would
/// collide with a real personal singleton fact sharing the same
/// field_name, silently overwriting one or the other depending on load
/// order. GroupFact gets its own IndexMap on PersonalTrack, keyed by
/// "group_id:field_name" instead — namespaced by group, so it cannot
/// collide with entity_facts' keyspace or with another group's facts.
///
/// field_value is the decrypted value — held in memory only, never written
/// to snapshots or logs. Mirrors EntityFact/PersonalField's #[serde(skip)]
/// treatment.
///
/// Deliberately narrower than the group_facts table itself: like
/// EntityFact (which does not carry entity_facts.abstraction_tier2/tier3/
/// extra_metadata either), this struct only carries what
/// load_group_facts_for_context actually selects today.
///
/// items.id=931 (decisions.id=953): group facts are NOT bridged to Gate 1 and
/// never reach PersonalTrack.fields (ruling 1 and 13), and the Gate 1 bridge
/// (conductor/personal_fact_bridge.rs) never reads abstraction_tier2/tier3 of
/// ANY facts table: those columns default to 'pass' and cannot tell a default
/// from a choice, so the disclosure policy lives in personal.db's
/// fact_disclosure_policy table instead (items.id=930). Adding the columns
/// here would invite a reader of them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupFact {
    /// group_facts.id (TEXT PRIMARY KEY, group_002.sql).
    pub id: String,
    /// Stamped from the caller's own group_id parameter at load time —
    /// group_facts has no group_id column (every table in one group.db is
    /// implicitly scoped to that group, matching group_001.sql's
    /// documents/document_permissions convention).
    pub group_id: String,
    pub field_name: String,
    #[serde(skip)]
    pub field_value: String, // decrypted — never serialized
    pub sensitivity: String,
    pub sensitivity_severity: i32,
}

impl GroupFact {
    /// SHA-256 of "group_id:field_name:field_value". Mirrors EntityFact::
    /// compute_content_hash's shape — group_id takes entity_id's structural
    /// role as the disambiguating prefix.
    pub fn compute_content_hash(&self) -> String {
        let payload = format!("{}:{}:{}", self.group_id, self.field_name, self.field_value);
        let mut hasher = Sha256::new();
        hasher.update(payload.as_bytes());
        format!("{:x}", hasher.finalize())
    }
}

// ---------------------------------------------------------------------------
// PersonalTrack
// ---------------------------------------------------------------------------

/// One voice_profiles row as the run holds it (items.id=1059).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceRow {
    pub precedence: i64,
    /// None speaks for every document type.
    pub document_type: Option<String>,
    pub attribute: String,
    pub value: String,
}

/// The profile for a run of `document_type` (decisions.id=942 Q18, items.id=1059
/// D2): precedence decides first, and at one precedence a row for this type beats
/// an untyped row. Rows for another type are never read, and with no type only the
/// untyped rows are.
pub fn resolve_voice_rows(
    rows: &[VoiceRow],
    document_type: Option<&str>,
) -> IndexMap<String, String> {
    let mut applicable: Vec<&VoiceRow> = rows
        .iter()
        .filter(|r| r.document_type.is_none() || r.document_type.as_deref() == document_type)
        .collect();
    // Stable, so rows that tie keep the order they were read in. Last one wins.
    applicable.sort_by_key(|r| (r.precedence, r.document_type.is_some()));
    applicable
        .into_iter()
        .map(|r| (r.attribute.clone(), r.value.clone()))
        .collect()
}

// NOT derived: Serialize, Deserialize — PersonalTrack is NEVER serialized.
// INVARIANT: Re-fetched fresh from personal.db on every resume.
// Only PersonalContextManifest (field names + hashes) goes into snapshots. The
// snapshot still holds step outputs and disclosure buffers with approved values.
/// Read-only view of personal fields for this focus run.
/// Populated at Phase 3 INITIALIZE, then sealed before execution begins.
/// NEVER serialized to snapshots. Re-fetched fresh on resume.
///
/// Build pattern:
///   let mut track = PersonalTrack::new();
///   track.add_field(f)?;          // during INITIALIZE
///   track.set_voice_profile(..)?; // during INITIALIZE
///   track.seal();                 // before Phase 4 EXECUTE
///   // track is now read-only
#[derive(Debug)]
pub struct PersonalTrack {
    fields: IndexMap<String, PersonalField>,
    /// entity_facts rows, keyed by "entity_id:field_name" (entity_id empty
    /// string when None) — mirrors the (entity_id, field_name) identity used
    /// by personal_001.sql's partial unique indexes. NOT merged into `fields`:
    /// EntityFact carries provenance columns PersonalField has no room for,
    /// and the decisions.id=424 enforcement check (not yet implemented) needs
    /// to read them distinctly. Populated at INITIALIZE, read-only after seal.
    entity_facts: IndexMap<String, EntityFact>,
    /// group_facts rows, keyed by "group_id:field_name" — see GroupFact's
    /// own doc comment for why this is a separate map from entity_facts
    /// rather than reusing its keyspace. Populated at INITIALIZE (items.id
    /// =296), read-only after seal.
    group_facts: IndexMap<String, GroupFact>,
    /// The untyped layer: what a run with no document type reads.
    voice_profile: IndexMap<String, String>,
    voice_rows: Vec<VoiceRow>,
    persona_context: IndexMap<String, String>,
    source_versions: IndexMap<String, String>,
    /// Cross-Persona entity_facts rows omitted this run by
    /// apply_entity_fact_provenance_check (decisions.id=815, items.id=27).
    /// Not keyed/deduped — one entry per omitted fact, in the order
    /// encountered. Read by FocusRun::emit_status_with_content to populate
    /// RunStatusPayload.provenance_omissions.
    omitted_cross_persona_facts: Vec<OmittedCrossPersonaFact>,
    sealed: bool,
}

impl PersonalTrack {
    pub fn new() -> Self {
        Self {
            fields: IndexMap::new(),
            entity_facts: IndexMap::new(),
            group_facts: IndexMap::new(),
            voice_profile: IndexMap::new(),
            voice_rows: Vec::new(),
            persona_context: IndexMap::new(),
            source_versions: IndexMap::new(),
            omitted_cross_persona_facts: Vec::new(),
            sealed: false,
        }
    }

    // -- Build methods (called during INITIALIZE, before seal) ---------------

    pub fn add_field(&mut self, f: PersonalField) -> Result<(), TrackError> {
        if self.sealed {
            return Err(TrackError::SealedTrack);
        }
        self.fields.insert(f.field_name.clone(), f);
        Ok(())
    }

    /// Add an entity_facts row. Key is "entity_id:field_name" (empty string
    /// for singleton facts where entity_id is None) — matches the
    /// (entity_id, field_name) uniqueness the DB schema enforces.
    pub fn add_entity_fact(&mut self, f: EntityFact) -> Result<(), TrackError> {
        if self.sealed {
            return Err(TrackError::SealedTrack);
        }
        let key = format!("{}:{}", f.entity_id.as_deref().unwrap_or(""), f.field_name);
        self.entity_facts.insert(key, f);
        Ok(())
    }

    /// Add a group_facts row. Key is "group_id:field_name" — see GroupFact's
    /// own doc comment for why this is namespaced by group rather than
    /// sharing entity_facts' keyspace.
    pub fn add_group_fact(&mut self, f: GroupFact) -> Result<(), TrackError> {
        if self.sealed {
            return Err(TrackError::SealedTrack);
        }
        let key = format!("{}:{}", f.group_id, f.field_name);
        self.group_facts.insert(key, f);
        Ok(())
    }

    /// Set an untyped profile: the same values for every document type.
    pub fn set_voice_profile(
        &mut self,
        profile: IndexMap<String, String>,
    ) -> Result<(), TrackError> {
        let rows = profile
            .into_iter()
            .map(|(attribute, value)| VoiceRow {
                precedence: 0,
                document_type: None,
                attribute,
                value,
            })
            .collect();
        self.set_voice_rows(rows)
    }

    /// Set every voice row of the Persona. The document type is chosen per step
    /// (voice_profile_for), because it is not known when the track is built.
    pub fn set_voice_rows(&mut self, rows: Vec<VoiceRow>) -> Result<(), TrackError> {
        if self.sealed {
            return Err(TrackError::SealedTrack);
        }
        self.voice_profile = resolve_voice_rows(&rows, None);
        self.voice_rows = rows;
        Ok(())
    }

    pub fn set_persona_context(
        &mut self,
        context: IndexMap<String, String>,
    ) -> Result<(), TrackError> {
        if self.sealed {
            return Err(TrackError::SealedTrack);
        }
        self.persona_context = context;
        Ok(())
    }

    pub fn set_source_versions(
        &mut self,
        versions: IndexMap<String, String>,
    ) -> Result<(), TrackError> {
        if self.sealed {
            return Err(TrackError::SealedTrack);
        }
        self.source_versions = versions;
        Ok(())
    }

    /// Record a cross-Persona fact omitted by apply_entity_fact_provenance_check
    /// (decisions.id=815, items.id=27). Same sealed-guard convention as
    /// add_entity_fact/add_group_fact — this only ever runs during INITIALIZE,
    /// before seal().
    pub fn add_omitted_cross_persona_fact(
        &mut self,
        f: OmittedCrossPersonaFact,
    ) -> Result<(), TrackError> {
        if self.sealed {
            return Err(TrackError::SealedTrack);
        }
        self.omitted_cross_persona_facts.push(f);
        Ok(())
    }

    pub fn seal(&mut self) {
        self.sealed = true;
    }

    // -- Read methods (safe to call at any time) -----------------------------

    pub fn fields(&self) -> &IndexMap<String, PersonalField> {
        &self.fields
    }

    /// entity_facts rows, keyed by "entity_id:field_name". Read-only.
    /// decisions.id=424 enforcement (not yet implemented) will iterate this
    /// during context assembly.
    pub fn entity_facts(&self) -> &IndexMap<String, EntityFact> {
        &self.entity_facts
    }

    /// group_facts rows, keyed by "group_id:field_name". Read-only.
    pub fn group_facts(&self) -> &IndexMap<String, GroupFact> {
        &self.group_facts
    }

    pub fn voice_profile(&self) -> &IndexMap<String, String> {
        &self.voice_profile
    }

    pub fn voice_profile_for(&self, document_type: Option<&str>) -> IndexMap<String, String> {
        resolve_voice_rows(&self.voice_rows, document_type)
    }

    pub fn persona_context(&self) -> &IndexMap<String, String> {
        &self.persona_context
    }

    pub fn source_versions(&self) -> &IndexMap<String, String> {
        &self.source_versions
    }

    pub fn is_sealed(&self) -> bool {
        self.sealed
    }

    /// Cross-Persona facts omitted this run. Read-only.
    pub fn omitted_cross_persona_facts(&self) -> &[OmittedCrossPersonaFact] {
        &self.omitted_cross_persona_facts
    }

    /// Returns a clone of the field — prevents downstream mutation of stored
    /// value. Python oracle: copy.deepcopy(f).
    pub fn get_field(&self, field_name: &str) -> Option<PersonalField> {
        self.fields.get(field_name).cloned()
    }

    /// Returns clones of all fields for a given source.
    /// Python oracle: fields_for_source() returns deepcopy list.
    pub fn fields_for_source(&self, source_id: &str) -> Vec<PersonalField> {
        self.fields
            .values()
            .filter(|f| f.source_id == source_id)
            .cloned()
            .collect()
    }

    /// Highest sensitivity_severity across all loaded fields, or 0 if empty.
    pub fn max_sensitivity_severity(&self) -> i32 {
        self.fields
            .values()
            .map(|f| f.sensitivity_severity)
            .max()
            .unwrap_or(0)
    }
}

impl Default for PersonalTrack {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// PersonalContextManifest
// ---------------------------------------------------------------------------

/// Checkpoint metadata — what was active in PersonalTrack at snapshot time.
/// Stored in focus_run_snapshots.personal_context_manifest (JSON).
/// Used during resume to detect changes in personal.db since last checkpoint.
///
/// Contains field names, SHA-256 content hashes, and source versions.
/// NEVER contains field values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonalContextManifest {
    pub field_names: Vec<String>, // sorted — deterministic comparison
    pub field_hashes: HashMap<String, String>, // field_name → sha256(name:value)
    pub source_versions: HashMap<String, String>, // source_id → version string
    pub snapshot_taken_at: String,
}

impl PersonalContextManifest {
    /// Build a manifest from the current PersonalTrack.
    /// Python oracle: from_personal_track() classmethod.
    pub fn from_personal_track(track: &PersonalTrack, snapshot_taken_at: String) -> Self {
        let mut field_names: Vec<String> = track.fields().keys().cloned().collect();
        field_names.sort();

        let field_hashes: HashMap<String, String> = track
            .fields()
            .iter()
            .map(|(name, f)| (name.clone(), f.compute_content_hash()))
            .collect();

        let source_versions: HashMap<String, String> = track
            .source_versions()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        Self {
            field_names,
            field_hashes,
            source_versions,
            snapshot_taken_at,
        }
    }

    /// Compare this manifest to the current PersonalTrack.
    /// Returns true only if field names, content hashes, AND source versions
    /// all match. Python oracle: matches() method.
    pub fn matches(&self, current: &PersonalTrack) -> bool {
        let mut current_names: Vec<String> = current.fields().keys().cloned().collect();
        current_names.sort();
        if current_names != self.field_names {
            return false;
        }

        let current_versions: HashMap<String, String> = current
            .source_versions()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if current_versions != self.source_versions {
            return false;
        }

        for (name, f) in current.fields().iter() {
            if self.field_hashes.get(name).map(|s| s.as_str())
                != Some(f.compute_content_hash().as_str())
            {
                return false;
            }
        }

        true
    }
}

// ---------------------------------------------------------------------------
// TaskStep
// ---------------------------------------------------------------------------

/// A single completed step's output, held in TaskTrack.
/// Immutable after creation. Python oracle: frozen=True dataclass.
///
/// output_var is Option<String> — Python oracle allows None (steps that
/// produce no named output variable). DEC-001 incorrectly used bare String.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStep {
    pub action_id: String,
    pub output_var: Option<String>,
    pub content: String,
    pub sensitivity_severity: i32,
    pub routing_tier_used: i32,
    /// items.id=735 (decisions.id=883): Gate 2 found a withheld personal value
    /// in this step's reply. The reply is intact and the run continued;
    /// sensitivity_severity above already carries the raise. Serialized into
    /// checkpoints; `default` keeps older checkpoints loadable.
    #[serde(default)]
    pub personal_flagged: bool,
    /// items.id=735: the flagged reply's disclosure-log entry could not be
    /// written. Only meaningful with personal_flagged.
    #[serde(default)]
    pub audit_unavailable: bool,
    /// G1-2 (NET-9): the provider stopped this reply at its output limit, so the
    /// text is cut off. A pass with a cut reply never stores it over the working
    /// draft (lifecycle::cut_reply_keeps_the_draft). Serialized into checkpoints;
    /// `default` keeps older checkpoints loadable.
    #[serde(default)]
    pub truncated: bool,
    /// items.id=592: the model and task type that produced this step's reply, set by
    /// the executor for a model step; None for a step that called no model (a block,
    /// a hand-off render) and for a step recorded before this field existed. The
    /// run's saved output carries the producer of the step whose content it is
    /// (lifecycle output()). Serialized into checkpoints, so a resumed run keeps it;
    /// `default` keeps older checkpoints loadable.
    #[serde(default)]
    pub producer: Option<StepProducer>,
}

/// Numbers about one streamed local reply (items.id=1080), in milliseconds but
/// for the token count. No text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyTiming {
    /// From the user's message arriving to the first words leaving for the
    /// screen.
    pub first_words_ms: Option<u64>,
    /// From the model request to its first piece.
    pub model_first_words_ms: Option<u64>,
    pub load_ms: Option<u64>,
    pub output_tokens: Option<u32>,
    pub generation_ms: Option<u64>,
}

/// items.id=592: who produced a step's reply. Internal: never crosses IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepProducer {
    /// The model the executor called (SelectedModel::model_id).
    pub model_id: String,
    /// The step's declared task type (ActionDefinition::task_type).
    pub task_type: String,
    /// items.id=593 (task125 F4): the hosted provider the model was called at
    /// (SelectedModel::provider_id). None for a local model. A hosted model id
    /// can be the same at two providers, so a score is grouped by both. A step
    /// recorded before this field loads with None.
    #[serde(default)]
    pub provider_id: Option<String>,
    /// items.id=1078 (decisions.id=1008 point 2): the instruction pieces the local
    /// render sent, by name and version, never text. Empty for a step whose template
    /// names none and for a hosted step.
    #[serde(default)]
    pub instruction_pieces: Vec<crate::conductor::instruction_pieces::PieceRef>,
    /// How long a streamed local reply took (items.id=1080).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<ReplyTiming>,
}

// ---------------------------------------------------------------------------
// TaskTrack
// ---------------------------------------------------------------------------

/// Accumulates step outputs during focus execution.
///
/// add_step() is the ONLY writer for steps, output_vars, and sensitivity_ceiling.
/// Fields are private to enforce this invariant — use read accessors.
///
/// sensitivity_ceiling: highest severity seen — escalates monotonically, never drops.
/// Initialized to 1 ("general") matching Python oracle (TaskTrack dataclass default).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskTrack {
    steps: Vec<TaskStep>,
    sensitivity_ceiling: i32,
    output_vars: HashMap<String, String>,
}

impl TaskTrack {
    pub fn new() -> Self {
        Self {
            steps: Vec::new(),
            sensitivity_ceiling: 1,
            output_vars: HashMap::new(),
        }
    }

    /// Add a completed step, update output cache and sensitivity ceiling.
    /// The ONLY writer for steps and output_vars.
    /// Python oracle: add_step()
    pub fn add_step(&mut self, step: TaskStep) {
        if let Some(ref var) = step.output_var {
            if !var.is_empty() {
                self.output_vars.insert(var.clone(), step.content.clone());
            }
        }
        if step.sensitivity_severity > self.sensitivity_ceiling {
            self.sensitivity_ceiling = step.sensitivity_severity;
        }
        self.steps.push(step);
    }

    // -- Read accessors ------------------------------------------------------

    pub fn steps(&self) -> &[TaskStep] {
        &self.steps
    }

    pub fn sensitivity_ceiling(&self) -> i32 {
        self.sensitivity_ceiling
    }

    /// O(1) lookup of a previous step's output by variable name.
    pub fn get_output(&self, output_var: &str) -> Option<&str> {
        self.output_vars.get(output_var).map(|s| s.as_str())
    }

    /// The most recent step's content, or None.
    pub fn last_output(&self) -> Option<&str> {
        self.steps.last().map(|s| s.content.as_str())
    }
}

impl Default for TaskTrack {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// PromotedContentEntry
// ---------------------------------------------------------------------------

/// A single cross-tier content promotion approved by PG_GATE_3.
/// Immutable record — provides audit trail for all promotions. An AUDIT record
/// only (items.id=923, F3): it holds the step's output as the model wrote it,
/// nothing in production reads it back, and the next step does not receive it.
/// Python oracle: frozen=True dataclass.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromotedContentEntry {
    pub action_id: String,
    pub content_key: String,
    pub content: String,
}

// ---------------------------------------------------------------------------
// SharedStateTrack
// ---------------------------------------------------------------------------

/// Holds content approved for cross-tier use via PG_GATE_3.
///
/// step_disclosure_buffers: written by PG_GATE_1, read by Step 8 for EVERY step (both
///   renders, items.id=933; before it only the external render read it).
///   Contains the values approved for the step: the raw approved values at
///   abstraction tier 1, abstracted from tier 2 up. Held in the run's snapshot and
///   encrypted at rest in the persona's outputs.db (decisions.id=865). The names in
///   a completed step's buffer are what the resume staleness check treats as used
///   (items.id=681).
///
/// promotions: append-only. PG_GATE_3 approved content entries, an audit record
///   carried in the checkpoint (items.id=923, F3: no production reader; a Gate 3
///   approval or span decision does not change what the next step receives).
///   Fields are private to enforce append-only and replacement semantics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedStateTrack {
    step_disclosure_buffers: HashMap<String, HashMap<String, String>>,
    promotions: Vec<PromotedContentEntry>,
}

impl SharedStateTrack {
    pub fn new() -> Self {
        Self {
            step_disclosure_buffers: HashMap::new(),
            promotions: Vec::new(),
        }
    }

    /// Write abstracted field values for a step.
    /// Called by PG_GATE_1 with the values approved for the step (raw at tier 1,
    /// abstracted from tier 2 up, never a value Gate 1 withheld).
    /// REPLACEMENT semantics — overwrites any prior entry for this action_id.
    /// Python oracle: write_disclosure_buffer()
    pub fn write_disclosure_buffer(
        &mut self,
        action_id: impl Into<String>,
        approved_fields: HashMap<String, String>,
    ) {
        self.step_disclosure_buffers
            .insert(action_id.into(), approved_fields);
    }

    /// Read abstracted field values for a step.
    /// Returns empty map if no buffer exists for this step.
    /// NEVER falls back to PersonalTrack.
    /// Python oracle: read_disclosure_buffer()
    pub fn read_disclosure_buffer(&self, action_id: &str) -> HashMap<String, String> {
        self.step_disclosure_buffers
            .get(action_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Append a PG_GATE_3 approved promotion. Never overwrites existing entries.
    /// Python oracle: promote_content()
    pub fn promote_content(
        &mut self,
        action_id: impl Into<String>,
        content_key: impl Into<String>,
        content: impl Into<String>,
    ) {
        self.promotions.push(PromotedContentEntry {
            action_id: action_id.into(),
            content_key: content_key.into(),
            content: content.into(),
        });
    }

    /// Return the most recent promoted content for a given key, or None.
    /// Tests only today: no production code reads a promotion (items.id=923, F3).
    /// Python oracle: get_promoted()
    pub fn get_promoted(&self, content_key: &str) -> Option<&str> {
        self.promotions
            .iter()
            .rev()
            .find(|e| e.content_key == content_key)
            .map(|e| e.content.as_str())
    }

    // -- Read accessors ------------------------------------------------------

    pub fn promotions(&self) -> &[PromotedContentEntry] {
        &self.promotions
    }

    pub fn buffers(&self) -> &HashMap<String, HashMap<String, String>> {
        &self.step_disclosure_buffers
    }
}

impl Default for SharedStateTrack {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {

    /// items.id=592: the producer travels with a step through a checkpoint, and a
    /// checkpoint written before the field existed still loads (no producer).
    #[test]
    fn a_step_producer_survives_a_checkpoint_and_old_checkpoints_still_load() {
        let step = TaskStep {
            action_id: "s1".to_owned(),
            output_var: Some("draft".to_owned()),
            content: "text".to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: Some(StepProducer {
                model_id: "model-one".to_owned(),
                task_type: "generate".to_owned(),
                provider_id: Some("provider-a".to_owned()),
                instruction_pieces: vec![crate::conductor::instruction_pieces::PieceRef {
                    name: "core".to_owned(),
                    version: 1,
                }],
                timing: Some(ReplyTiming {
                    first_words_ms: Some(1),
                    ..ReplyTiming::default()
                }),
            }),
        };
        let json = serde_json::to_string(&step).unwrap();
        let back: TaskStep = serde_json::from_str(&json).unwrap();
        assert_eq!(back.producer, step.producer);
        let old = r#"{"action_id":"s1","output_var":null,"content":"t",
            "sensitivity_severity":1,"routing_tier_used":1}"#;
        let old: TaskStep = serde_json::from_str(old).unwrap();
        assert_eq!(old.producer, None);
        // items.id=593: a producer recorded before provider_id existed loads with none.
        let before = r#"{"action_id":"s1","output_var":null,"content":"t",
            "sensitivity_severity":1,"routing_tier_used":1,
            "producer":{"model_id":"m","task_type":"generate"}}"#;
        let before: TaskStep = serde_json::from_str(before).unwrap();
        let producer = before.producer.expect("the producer loads");
        assert_eq!(producer.model_id, "m");
        assert_eq!(producer.provider_id, None);
    }

    use super::*;

    fn make_field(name: &str, value: &str, severity: i32) -> PersonalField {
        PersonalField {
            field_name: name.to_owned(),
            field_value: value.to_owned(),
            sensitivity: "personal".to_owned(),
            sensitivity_severity: severity,
            source_id: "personal-specialist".to_owned(),
            abstraction_tier2: "pass".to_owned(),
            abstraction_tier3: "omit".to_owned(),
        }
    }

    // -- PersonalField -------------------------------------------------------

    #[test]
    fn compute_content_hash_deterministic() {
        let f = make_field("city", "Portland", 2);
        assert_eq!(f.compute_content_hash(), f.compute_content_hash());
    }

    #[test]
    fn compute_content_hash_changes_with_value() {
        let f1 = make_field("city", "Portland", 2);
        let f2 = make_field("city", "Seattle", 2);
        assert_ne!(f1.compute_content_hash(), f2.compute_content_hash());
    }

    // -- PersonalTrack -------------------------------------------------------

    #[test]
    fn personal_track_add_and_seal() {
        let mut track = PersonalTrack::new();
        track.add_field(make_field("city", "Portland", 2)).unwrap();
        assert!(!track.is_sealed());
        track.seal();
        assert!(track.is_sealed());
    }

    #[test]
    fn personal_track_sealed_rejects_add() {
        let mut track = PersonalTrack::new();
        track.seal();
        let err = track
            .add_field(make_field("city", "Portland", 2))
            .unwrap_err();
        assert!(err.to_string().contains("sealed"));
    }

    #[test]
    fn personal_track_sealed_rejects_set_voice_profile() {
        let mut track = PersonalTrack::new();
        track.seal();
        assert!(track.set_voice_profile(IndexMap::new()).is_err());
    }

    /// items.id=1059 D2.
    #[test]
    fn voice_rows_resolve_by_precedence_first_and_type_within_it() {
        let row = |precedence, document_type: Option<&str>, value: &str| VoiceRow {
            precedence,
            document_type: document_type.map(str::to_owned),
            attribute: "tone".to_owned(),
            value: value.to_owned(),
        };
        let tone =
            |rows: &[VoiceRow], t: Option<&str>| resolve_voice_rows(rows, t).get("tone").cloned();
        // Typed beats untyped at one precedence, whichever was read first.
        for rows in [
            [
                row(4, None, "plain"),
                row(4, Some("cover_letter"), "formal"),
            ],
            [
                row(4, Some("cover_letter"), "formal"),
                row(4, None, "plain"),
            ],
        ] {
            assert_eq!(tone(&rows, Some("cover_letter")).as_deref(), Some("formal"));
            assert_eq!(tone(&rows, Some("essay_section")).as_deref(), Some("plain"));
            assert_eq!(tone(&rows, None).as_deref(), Some("plain"));
        }
        // A higher precedence untyped row beats a lower typed one.
        let rows = [row(3, Some("cover_letter"), "global"), row(4, None, "mine")];
        assert_eq!(tone(&rows, Some("cover_letter")).as_deref(), Some("mine"));
        // Only typed rows: nothing without the type.
        let rows = [row(4, Some("cover_letter"), "formal")];
        assert_eq!(tone(&rows, None), None);
        assert_eq!(tone(&rows, Some("essay_section")), None);
    }

    #[test]
    fn personal_track_max_sensitivity() {
        let mut track = PersonalTrack::new();
        track.add_field(make_field("name", "Alice", 2)).unwrap();
        track.add_field(make_field("diagnosis", "X", 3)).unwrap();
        assert_eq!(track.max_sensitivity_severity(), 3);
    }

    #[test]
    fn personal_track_max_sensitivity_empty() {
        let track = PersonalTrack::new();
        assert_eq!(track.max_sensitivity_severity(), 0);
    }

    #[test]
    fn personal_track_get_field_returns_clone() {
        let mut track = PersonalTrack::new();
        track.add_field(make_field("city", "Portland", 2)).unwrap();
        let f = track.get_field("city").unwrap();
        assert_eq!(f.field_value, "Portland");
        let f2 = track.get_field("city").unwrap();
        assert_eq!(f.field_name, f2.field_name);
    }

    #[test]
    fn personal_track_fields_for_source() {
        let mut track = PersonalTrack::new();
        let mut f2 = make_field("age", "35", 2);
        f2.source_id = "other-source".to_owned();
        track.add_field(make_field("city", "Portland", 2)).unwrap();
        track.add_field(f2).unwrap();
        let results = track.fields_for_source("personal-specialist");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].field_name, "city");
    }

    // -- EntityFact ------------------------------------------------------------

    fn make_entity_fact(
        entity_id: Option<&str>,
        field_name: &str,
        value: &str,
        severity: i32,
        source_persona_id: &str,
    ) -> EntityFact {
        EntityFact {
            id: "test-fact-id".to_owned(),
            entity_id: entity_id.map(|s| s.to_owned()),
            field_name: field_name.to_owned(),
            field_value: value.to_owned(),
            sensitivity: "personal".to_owned(),
            sensitivity_severity: severity,
            source_persona_id: source_persona_id.to_owned(),
            cross_persona_export: false,
            origin_persona_id: None,
            restricted: None,
        }
    }

    fn make_group_fact(group_id: &str, field_name: &str, value: &str, severity: i32) -> GroupFact {
        GroupFact {
            id: "test-group-fact-id".to_owned(),
            group_id: group_id.to_owned(),
            field_name: field_name.to_owned(),
            field_value: value.to_owned(),
            sensitivity: "personal".to_owned(),
            sensitivity_severity: severity,
        }
    }

    #[test]
    fn entity_fact_compute_content_hash_deterministic() {
        let f = make_entity_fact(Some("ent-1"), "name", "Robert", 2, "persona-a");
        assert_eq!(f.compute_content_hash(), f.compute_content_hash());
    }

    #[test]
    fn entity_fact_compute_content_hash_changes_with_value() {
        let f1 = make_entity_fact(Some("ent-1"), "name", "Robert", 2, "persona-a");
        let f2 = make_entity_fact(Some("ent-1"), "name", "Bob", 2, "persona-a");
        assert_ne!(f1.compute_content_hash(), f2.compute_content_hash());
    }

    #[test]
    fn entity_fact_compute_content_hash_changes_with_entity_id() {
        // Same field_name+value under a different entity_id must hash
        // differently — (entity_id, field_name) is the fact's identity,
        // not field_name alone.
        let f1 = make_entity_fact(Some("ent-1"), "name", "Robert", 2, "persona-a");
        let f2 = make_entity_fact(Some("ent-2"), "name", "Robert", 2, "persona-a");
        assert_ne!(f1.compute_content_hash(), f2.compute_content_hash());
    }

    #[test]
    fn entity_fact_compute_content_hash_singleton_vs_entity_scoped() {
        // A singleton (entity_id=None) must not collide with an
        // entity-scoped fact of the same field_name+value.
        let singleton = make_entity_fact(None, "name", "Robert", 2, "persona-a");
        let scoped = make_entity_fact(Some("ent-1"), "name", "Robert", 2, "persona-a");
        assert_ne!(
            singleton.compute_content_hash(),
            scoped.compute_content_hash()
        );
    }

    // -- PersonalTrack.entity_facts ---------------------------------------------

    #[test]
    fn personal_track_add_entity_fact_and_seal() {
        let mut track = PersonalTrack::new();
        track
            .add_entity_fact(make_entity_fact(
                Some("ent-1"),
                "name",
                "Robert",
                2,
                "persona-a",
            ))
            .unwrap();
        assert!(!track.is_sealed());
        track.seal();
        assert!(track.is_sealed());
    }

    #[test]
    fn personal_track_sealed_rejects_add_entity_fact() {
        let mut track = PersonalTrack::new();
        track.seal();
        let err = track
            .add_entity_fact(make_entity_fact(
                Some("ent-1"),
                "name",
                "Robert",
                2,
                "persona-a",
            ))
            .unwrap_err();
        assert!(err.to_string().contains("sealed"));
    }

    #[test]
    fn personal_track_entity_facts_accessor_returns_added_fact() {
        let mut track = PersonalTrack::new();
        track
            .add_entity_fact(make_entity_fact(
                Some("ent-1"),
                "name",
                "Robert",
                2,
                "persona-a",
            ))
            .unwrap();
        assert_eq!(track.entity_facts().len(), 1);
        let key = "ent-1:name";
        let f = track.entity_facts().get(key).unwrap();
        assert_eq!(f.field_value, "Robert");
        assert_eq!(f.source_persona_id, "persona-a");
    }

    #[test]
    fn personal_track_entity_facts_singleton_key_has_empty_entity_prefix() {
        let mut track = PersonalTrack::new();
        track
            .add_entity_fact(make_entity_fact(
                None,
                "life_stage",
                "retired",
                1,
                "persona-a",
            ))
            .unwrap();
        assert!(track.entity_facts().contains_key(":life_stage"));
    }

    #[test]
    fn personal_track_entity_facts_distinct_entities_same_field_name_coexist() {
        // (entity_id, field_name) is the identity — two different entities
        // can share the same field_name without colliding.
        let mut track = PersonalTrack::new();
        track
            .add_entity_fact(make_entity_fact(
                Some("ent-1"),
                "name",
                "Robert",
                2,
                "persona-a",
            ))
            .unwrap();
        track
            .add_entity_fact(make_entity_fact(
                Some("ent-2"),
                "name",
                "Susan",
                2,
                "persona-a",
            ))
            .unwrap();
        assert_eq!(track.entity_facts().len(), 2);
    }

    #[test]
    fn personal_track_entity_facts_same_key_overwrites() {
        // Matches PersonalTrack.add_field's overwrite-on-same-key semantics
        // (IndexMap::insert) — a second insert for the same (entity_id,
        // field_name) replaces the prior entry rather than duplicating it.
        let mut track = PersonalTrack::new();
        track
            .add_entity_fact(make_entity_fact(
                Some("ent-1"),
                "name",
                "Robert",
                2,
                "persona-a",
            ))
            .unwrap();
        track
            .add_entity_fact(make_entity_fact(
                Some("ent-1"),
                "name",
                "Bob",
                2,
                "persona-a",
            ))
            .unwrap();
        assert_eq!(track.entity_facts().len(), 1);
        assert_eq!(
            track.entity_facts().get("ent-1:name").unwrap().field_value,
            "Bob"
        );
    }

    #[test]
    fn personal_track_entity_facts_independent_of_personal_fields() {
        // entity_facts and fields are separate stores — adding to one must
        // not populate or affect the other.
        let mut track = PersonalTrack::new();
        track.add_field(make_field("city", "Portland", 2)).unwrap();
        track
            .add_entity_fact(make_entity_fact(
                Some("ent-1"),
                "name",
                "Robert",
                2,
                "persona-a",
            ))
            .unwrap();
        assert_eq!(track.fields().len(), 1);
        assert_eq!(track.entity_facts().len(), 1);
        assert!(track.get_field("name").is_none());
    }

    #[test]
    fn personal_track_entity_facts_provenance_round_trip() {
        let mut track = PersonalTrack::new();
        let mut fact = make_entity_fact(
            Some("ent-1"),
            "diagnosis",
            "confidential",
            3,
            "persona-medical",
        );
        fact.cross_persona_export = true;
        fact.origin_persona_id = Some("persona-medical".to_owned());
        track.add_entity_fact(fact).unwrap();

        let stored = track.entity_facts().get("ent-1:diagnosis").unwrap();
        assert_eq!(stored.source_persona_id, "persona-medical");
        assert!(stored.cross_persona_export);
        assert_eq!(stored.origin_persona_id.as_deref(), Some("persona-medical"));
    }

    // -- PersonalTrack.group_facts -----------------------------------------

    #[test]
    fn personal_track_add_group_fact_and_seal() {
        let mut track = PersonalTrack::new();
        track
            .add_group_fact(make_group_fact("group-1", "business_name", "Acme", 1))
            .unwrap();
        assert!(!track.is_sealed());
        track.seal();
        assert!(track.is_sealed());
    }

    #[test]
    fn personal_track_sealed_rejects_add_group_fact() {
        let mut track = PersonalTrack::new();
        track.seal();
        let err = track
            .add_group_fact(make_group_fact("group-1", "business_name", "Acme", 1))
            .unwrap_err();
        assert!(err.to_string().contains("sealed"));
    }

    #[test]
    fn personal_track_group_facts_accessor_returns_added_fact() {
        let mut track = PersonalTrack::new();
        track
            .add_group_fact(make_group_fact("group-1", "business_name", "Acme", 1))
            .unwrap();
        assert_eq!(track.group_facts().len(), 1);
        let f = track.group_facts().get("group-1:business_name").unwrap();
        assert_eq!(f.field_value, "Acme");
        assert_eq!(f.group_id, "group-1");
    }

    #[test]
    fn personal_track_group_facts_distinct_groups_same_field_name_coexist() {
        // (group_id, field_name) is the identity — two different groups can
        // share the same field_name without colliding, same shape
        // entity_facts' (entity_id, field_name) identity already has.
        let mut track = PersonalTrack::new();
        track
            .add_group_fact(make_group_fact("group-1", "pricing_tier", "standard", 2))
            .unwrap();
        track
            .add_group_fact(make_group_fact("group-2", "pricing_tier", "premium", 2))
            .unwrap();
        assert_eq!(track.group_facts().len(), 2);
    }

    #[test]
    fn personal_track_group_facts_same_key_overwrites() {
        let mut track = PersonalTrack::new();
        track
            .add_group_fact(make_group_fact("group-1", "pricing_tier", "standard", 2))
            .unwrap();
        track
            .add_group_fact(make_group_fact("group-1", "pricing_tier", "premium", 2))
            .unwrap();
        assert_eq!(track.group_facts().len(), 1);
        assert_eq!(
            track
                .group_facts()
                .get("group-1:pricing_tier")
                .unwrap()
                .field_value,
            "premium"
        );
    }

    #[test]
    fn personal_track_group_facts_do_not_collide_with_entity_facts_empty_entity_id_key() {
        // The bug GroupFact's own doc comment exists to avoid: a singleton
        // entity_fact (entity_id = None) keys as ":field_name" in
        // entity_facts. A group_fact for the same field_name keys as
        // "group_id:field_name" in the SEPARATE group_facts map — even a
        // group_id that happened to be textually empty could never produce
        // the exact same key entity_facts uses, because the two live in
        // different IndexMaps entirely. This test pins that separation.
        let mut track = PersonalTrack::new();
        track
            .add_entity_fact(make_entity_fact(
                None,
                "business_name",
                "Personal Co",
                1,
                "persona-a",
            ))
            .unwrap();
        track
            .add_group_fact(make_group_fact("group-1", "business_name", "Group Co", 1))
            .unwrap();

        assert_eq!(track.entity_facts().len(), 1);
        assert_eq!(track.group_facts().len(), 1);
        assert_eq!(
            track
                .entity_facts()
                .get(":business_name")
                .unwrap()
                .field_value,
            "Personal Co"
        );
        assert_eq!(
            track
                .group_facts()
                .get("group-1:business_name")
                .unwrap()
                .field_value,
            "Group Co"
        );
    }

    #[test]
    fn personal_track_group_facts_content_hash_deterministic() {
        let f = make_group_fact("group-1", "business_name", "Acme", 1);
        assert_eq!(f.compute_content_hash(), f.compute_content_hash());
    }

    #[test]
    fn personal_track_group_facts_content_hash_differs_by_group() {
        let a = make_group_fact("group-1", "business_name", "Acme", 1);
        let b = make_group_fact("group-2", "business_name", "Acme", 1);
        assert_ne!(a.compute_content_hash(), b.compute_content_hash());
    }

    // -- PersonalContextManifest ---------------------------------------------

    #[test]
    fn manifest_matches_identical_track() {
        let mut track = PersonalTrack::new();
        track.add_field(make_field("city", "Portland", 2)).unwrap();
        let manifest =
            PersonalContextManifest::from_personal_track(&track, "2026-06-19T00:00:00Z".to_owned());
        assert!(manifest.matches(&track));
    }

    #[test]
    fn manifest_detects_value_change() {
        let mut track = PersonalTrack::new();
        track.add_field(make_field("city", "Portland", 2)).unwrap();
        let manifest =
            PersonalContextManifest::from_personal_track(&track, "2026-06-19T00:00:00Z".to_owned());
        let mut track2 = PersonalTrack::new();
        track2.add_field(make_field("city", "Seattle", 2)).unwrap();
        assert!(!manifest.matches(&track2));
    }

    #[test]
    fn manifest_detects_field_added() {
        let mut track = PersonalTrack::new();
        track.add_field(make_field("city", "Portland", 2)).unwrap();
        let manifest =
            PersonalContextManifest::from_personal_track(&track, "2026-06-19T00:00:00Z".to_owned());
        let mut track2 = PersonalTrack::new();
        track2.add_field(make_field("city", "Portland", 2)).unwrap();
        track2.add_field(make_field("age", "35", 2)).unwrap();
        assert!(!manifest.matches(&track2));
    }

    #[test]
    fn manifest_detects_source_versions_change() {
        let mut track = PersonalTrack::new();
        track.add_field(make_field("city", "Portland", 2)).unwrap();
        let mut versions = IndexMap::new();
        versions.insert("personal-specialist".to_owned(), "v1".to_owned());
        track.set_source_versions(versions).unwrap();
        let manifest =
            PersonalContextManifest::from_personal_track(&track, "2026-06-19T00:00:00Z".to_owned());
        let mut track2 = PersonalTrack::new();
        track2.add_field(make_field("city", "Portland", 2)).unwrap();
        let mut versions2 = IndexMap::new();
        versions2.insert("personal-specialist".to_owned(), "v2".to_owned());
        track2.set_source_versions(versions2).unwrap();
        assert!(!manifest.matches(&track2));
    }

    // -- TaskTrack -----------------------------------------------------------

    #[test]
    fn task_track_initial_ceiling() {
        let tt = TaskTrack::new();
        assert_eq!(tt.sensitivity_ceiling(), 1);
    }

    #[test]
    fn task_track_add_step_updates_ceiling() {
        let mut tt = TaskTrack::new();
        tt.add_step(TaskStep {
            action_id: "s1".to_owned(),
            output_var: Some("draft".to_owned()),
            content: "hello".to_owned(),
            sensitivity_severity: 3,
            routing_tier_used: 2,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        assert_eq!(tt.sensitivity_ceiling(), 3);
    }

    #[test]
    fn task_track_ceiling_monotonic() {
        let mut tt = TaskTrack::new();
        tt.add_step(TaskStep {
            action_id: "s1".to_owned(),
            output_var: None,
            content: "x".to_owned(),
            sensitivity_severity: 3,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        tt.add_step(TaskStep {
            action_id: "s2".to_owned(),
            output_var: None,
            content: "y".to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        assert_eq!(tt.sensitivity_ceiling(), 3);
    }

    #[test]
    fn task_track_get_output_and_last() {
        let mut tt = TaskTrack::new();
        tt.add_step(TaskStep {
            action_id: "s1".to_owned(),
            output_var: Some("draft".to_owned()),
            content: "hello world".to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        assert_eq!(tt.get_output("draft"), Some("hello world"));
        assert_eq!(tt.last_output(), Some("hello world"));
        assert_eq!(tt.get_output("nonexistent"), None);
    }

    #[test]
    fn task_track_no_output_var_skips_cache() {
        let mut tt = TaskTrack::new();
        tt.add_step(TaskStep {
            action_id: "s1".to_owned(),
            output_var: None,
            content: "internal".to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        assert_eq!(tt.steps().len(), 1);
        assert_eq!(tt.get_output("anything"), None);
    }

    #[test]
    fn task_track_empty_string_output_var_skips_cache() {
        // Some("") is treated as no output var — must not insert empty key
        let mut tt = TaskTrack::new();
        tt.add_step(TaskStep {
            action_id: "s1".to_owned(),
            output_var: Some(String::new()),
            content: "something".to_owned(),
            sensitivity_severity: 1,
            routing_tier_used: 1,
            personal_flagged: false,
            audit_unavailable: false,
            truncated: false,
            producer: None,
        });
        assert_eq!(tt.steps().len(), 1);
        assert_eq!(tt.get_output(""), None);
    }

    // -- SharedStateTrack ----------------------------------------------------

    #[test]
    fn disclosure_buffer_write_and_read() {
        let mut sst = SharedStateTrack::new();
        let mut fields = HashMap::new();
        fields.insert("city".to_owned(), "Pacific Northwest".to_owned());
        sst.write_disclosure_buffer("step-1", fields);
        let buf = sst.read_disclosure_buffer("step-1");
        assert_eq!(
            buf.get("city").map(|s| s.as_str()),
            Some("Pacific Northwest")
        );
    }

    #[test]
    fn disclosure_buffer_missing_returns_empty() {
        let sst = SharedStateTrack::new();
        assert!(sst.read_disclosure_buffer("nonexistent").is_empty());
    }

    #[test]
    fn disclosure_buffer_replacement_semantics() {
        let mut sst = SharedStateTrack::new();
        let mut f1 = HashMap::new();
        f1.insert("city".to_owned(), "Portland".to_owned());
        sst.write_disclosure_buffer("step-1", f1);
        let mut f2 = HashMap::new();
        f2.insert("city".to_owned(), "Seattle".to_owned());
        sst.write_disclosure_buffer("step-1", f2);
        assert_eq!(
            sst.read_disclosure_buffer("step-1")
                .get("city")
                .map(|s| s.as_str()),
            Some("Seattle"),
        );
    }

    #[test]
    fn promotions_append_only_and_get_latest() {
        let mut sst = SharedStateTrack::new();
        sst.promote_content("s1", "summary", "first version");
        sst.promote_content("s2", "summary", "second version");
        assert_eq!(sst.get_promoted("summary"), Some("second version"));
        assert_eq!(sst.promotions().len(), 2);
    }

    #[test]
    fn promotions_different_key_no_interference() {
        let mut sst = SharedStateTrack::new();
        sst.promote_content("s1", "summary", "the summary");
        sst.promote_content("s1", "outline", "the outline");
        assert_eq!(sst.get_promoted("summary"), Some("the summary"));
        assert_eq!(sst.get_promoted("outline"), Some("the outline"));
    }

    #[test]
    fn promotions_missing_key_returns_none() {
        let sst = SharedStateTrack::new();
        assert_eq!(sst.get_promoted("nonexistent"), None);
    }
}
