// src-tauri/src/conductor/resume_pin.rs
//
// items.id=888 stage 5 (decisions.id=939 sections 6 and 7): what a checkpoint pins of
// the chat's STORES, and the check a resume makes against it.
//
// A pass seeds its store-backed bound names once, at pass start (conductor::seeding).
// A run that parks and resumes later reads them again, and the stored values may have
// changed meanwhile (another pass of the chat wrote a session variable, replaced an
// artifact, the user changed a launch answer). The run's completed steps were computed
// from the OLD values, so a resume on changed state is refused, the same way
// resume_staleness refuses a resume on a changed personal field.
//
// SEED VERSIONS. At every checkpoint (FocusRun::write_checkpoint_for) the snapshot's
// extra_metadata records, for each VERSIONED bound name the Focus's steps read (a session
// name other than the latch, a launch name, an artifact), the row's version in this chat
// and Focus, 0 for no row. VALUES ARE NEVER RECORDED: only names and integers. A store
// that cannot be read at checkpoint time records `seed_versions_unreadable: true`, and a
// resume of that snapshot is refused (fail closed). Derived names (case and delta texts,
// the device names) have no version and are not pinned.
//
// PUBLISHED IDS. The ids store writers published this pass (FocusRun.store_vars: an
// entity id, a case id, a delta id or a hand-off draft handle, opaque, never content) are
// recorded too, so a resumed run gets them back instead of failing at the next writer
// that names one. Each is RE-VERIFIED on resume against its own store, scoped to the
// running Focus (an active owned entity, a case or a delta this Focus recorded, a draft
// handle that resolves among its replies); one that cannot be verified refuses the
// resume (decisions ruling 9 of the items.id=888 plan, fail closed).
//
// THE DEVICE SEED (items.id=924). Derived names have no version, but the device values
// a pass seeded drive the carry scan of its hosted steps (carry_scan::classify_devices),
// so a checkpoint whose pass seeded any records `device_seed`: the DeviceSeed's
// fingerprint, a SHA-256 of every seeded (entity, field, value, disclosure) and the
// brief's device count, never a value. On resume the device names the steps read are
// seeded again and the fingerprint compared: a device edited, renamed, added, purged or
// re-disclosed between the park and the resume, or a read that fails, refuses the resume
// (ResumeStoreChanged). A pass that seeded no device writes no entry, and a snapshot
// without one (every row from before items.id=924) resumes as before. A pass whose own
// writer changes a seeded device fact before it parks cannot resume either (the pin is
// the pass's seed, not the store at checkpoint time: completed steps saw the seed).
//
// STATUS WORDS (G1-1). brief_put and artifact_append publish a status word (brief_state =
// stored, append_state = too_long, ...), not an id: there is no store to verify it
// against. They are recorded in their own `status` map, never verified, and restored on
// resume only when the row that publishes the variable is one of those two ops and the
// word is one that op publishes (anything else refuses the resume). Without them a
// resumed pass would take the other branch (brief_retry instead of brief_reply).
//
// PASS-START ABSENCE (G1-1). Guards and prompts read the seeds of PASS START. A resumed
// pass seeds again, and sees what its own writers stored before it parked (brief_put's
// content_brief), so a guard such as "content_brief absent" would flip. The checkpoint
// records the versioned names that were ABSENT at pass start (names only), and the
// resumed pass removes them from its seeds again. A name that was present at pass start
// and that the pass itself rewrote is not restored (its old value is never recorded);
// in the shipped Focuses only high mode's artifact_append can park after such a write.
// A snapshot without the entry (every row from before G1-1) resumes as before.
//
// A snapshot with no extra_metadata (the default '{}', every row from before this item)
// has nothing pinned and is not checked. Metadata that does not parse is refused.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sqlx::SqliteConnection;

use crate::conductor::bound_spec::{self as spec, Source, WRITE_MODE};
use crate::conductor::store_op::Op;
use crate::conductor::tokens::ActionDefinition;

/// A pin that cannot be read, parsed or checked. Carries nothing: the caller fails
/// closed whatever the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinError;

pub const SEED_VERSIONS_KEY: &str = "seed_versions";
pub const SEED_VERSIONS_UNREADABLE_KEY: &str = "seed_versions_unreadable";
pub const PUBLISHED_KEY: &str = "published";
pub const DEVICE_SEED_KEY: &str = "device_seed";
pub const STATUS_KEY: &str = "status";
pub const PASS_START_ABSENT_KEY: &str = "pass_start_absent";

/// The plain message of a run stopped because the chat's saved state changed.
pub const SAVED_STATE_CHANGED: &str = "saved chat state changed while waiting";

/// The versioned bound names these steps read: session names other than the latch,
/// launch names and artifacts. Derived names have no version.
pub fn versioned_names(steps: &[ActionDefinition]) -> Vec<&'static str> {
    crate::conductor::seeding::required_names(steps)
        .into_iter()
        .filter(|n| *n != WRITE_MODE)
        .filter(|n| {
            spec::spec(n).is_some_and(|s| {
                matches!(
                    s.source,
                    Source::Session | Source::Launch | Source::Artifact
                )
            })
        })
        .collect()
}

/// The current version of each name in this chat and Focus, 0 for no row. A run with no
/// chat has nothing stored: an empty map. Any read error, and a name that is not a
/// versioned bound name, is an Err (the caller fails closed).
pub async fn read_versions(
    conn: &mut SqliteConnection,
    context_key: Option<&str>,
    focus_id: &str,
    names: &[&str],
) -> Result<BTreeMap<String, i64>, PinError> {
    let mut out = BTreeMap::new();
    let Some(key) = context_key else {
        return Ok(out);
    };
    for name in names {
        if !is_versioned_name(name) {
            return Err(PinError);
        }
        let s = spec::spec(name).ok_or(PinError)?;
        let version = match s.source {
            Source::Session | Source::Launch if *name != WRITE_MODE => {
                crate::persistence::session_store::get_session_variable(conn, key, focus_id, name)
                    .await
                    .map_err(|_| PinError)?
                    .map_or(0, |v| v.version)
            }
            Source::Artifact => {
                let kind = crate::persistence::pass_artifact_store::ArtifactKind::parse(name)
                    .ok_or(PinError)?;
                crate::persistence::pass_artifact_store::get_artifact(conn, key, focus_id, kind)
                    .await
                    .map_err(|_| PinError)?
                    .map_or(0, |a| a.version)
            }
            _ => return Err(PinError),
        };
        out.insert((*name).to_owned(), version);
    }
    Ok(out)
}

/// G2-3: whether read_versions can read `name` at all (a versioned bound name). A
/// pinned name that is not one is a change; a read of one that fails is not.
pub fn is_versioned_name(name: &str) -> bool {
    name != WRITE_MODE
        && spec::spec(name).is_some_and(|s| match s.source {
            Source::Session | Source::Launch => true,
            Source::Artifact => {
                crate::persistence::pass_artifact_store::ArtifactKind::parse(name).is_some()
            }
            _ => false,
        })
}

/// What a snapshot pinned.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pinned {
    pub versions: Option<BTreeMap<String, i64>>,
    pub unreadable: bool,
    pub published: BTreeMap<String, String>,
    /// items.id=924: the pass's DeviceSeed fingerprint, when it seeded any device.
    pub device_seed: Option<String>,
    /// G1-1: the status words store writers published this pass (not verified).
    pub statuses: BTreeMap<String, String>,
    /// G1-1: the versioned names absent at pass start; None for a snapshot without it.
    pub pass_start_absent: Option<BTreeSet<String>>,
}

/// The snapshot's extra_metadata JSON for these versions, published ids and device-seed
/// fingerprint. `versions` is None when the steps read no versioned name, Some(Err) when
/// the store could not be read; `device_seed` is None when the pass seeded no device.
pub fn checkpoint_metadata(
    versions: Option<Result<BTreeMap<String, i64>, PinError>>,
    published: &HashMap<String, String>,
    device_seed: Option<String>,
) -> String {
    let mut obj = serde_json::Map::new();
    if let Some(fp) = device_seed {
        obj.insert(DEVICE_SEED_KEY.to_owned(), serde_json::Value::String(fp));
    }
    match versions {
        None => {}
        Some(Ok(v)) => {
            obj.insert(
                SEED_VERSIONS_KEY.to_owned(),
                serde_json::to_value(v).unwrap_or_default(),
            );
        }
        Some(Err(PinError)) => {
            obj.insert(
                SEED_VERSIONS_UNREADABLE_KEY.to_owned(),
                serde_json::Value::Bool(true),
            );
        }
    }
    if !published.is_empty() {
        let sorted: BTreeMap<&String, &String> = published.iter().collect();
        obj.insert(
            PUBLISHED_KEY.to_owned(),
            serde_json::to_value(sorted).unwrap_or_default(),
        );
    }
    serde_json::Value::Object(obj).to_string()
}

/// Parse a snapshot's extra_metadata. None, '' and '{}' pin nothing. Anything that is
/// not an object of the expected shapes is an Err (the resume is refused).
pub fn parse(extra: Option<&str>) -> Result<Pinned, PinError> {
    let text = extra.map(str::trim).unwrap_or("");
    if text.is_empty() {
        return Ok(Pinned::default());
    }
    let value: serde_json::Value = serde_json::from_str(text).map_err(|_| PinError)?;
    let obj = value.as_object().ok_or(PinError)?;
    let mut pinned = Pinned::default();
    if let Some(v) = obj.get(SEED_VERSIONS_KEY) {
        let map = v.as_object().ok_or(PinError)?;
        let mut versions = BTreeMap::new();
        for (name, n) in map {
            versions.insert(name.clone(), n.as_i64().ok_or(PinError)?);
        }
        pinned.versions = Some(versions);
    }
    if let Some(v) = obj.get(SEED_VERSIONS_UNREADABLE_KEY) {
        pinned.unreadable = v.as_bool().ok_or(PinError)?;
    }
    if let Some(v) = obj.get(DEVICE_SEED_KEY) {
        pinned.device_seed = Some(v.as_str().ok_or(PinError)?.to_owned());
    }
    if let Some(v) = obj.get(PUBLISHED_KEY) {
        let map = v.as_object().ok_or(PinError)?;
        for (var, id) in map {
            pinned
                .published
                .insert(var.clone(), id.as_str().ok_or(PinError)?.to_owned());
        }
    }
    if let Some(v) = obj.get(STATUS_KEY) {
        let map = v.as_object().ok_or(PinError)?;
        for (var, word) in map {
            pinned
                .statuses
                .insert(var.clone(), word.as_str().ok_or(PinError)?.to_owned());
        }
    }
    if let Some(v) = obj.get(PASS_START_ABSENT_KEY) {
        let names = v.as_array().ok_or(PinError)?;
        let mut absent = BTreeSet::new();
        for name in names {
            absent.insert(name.as_str().ok_or(PinError)?.to_owned());
        }
        pinned.pass_start_absent = Some(absent);
    }
    Ok(pinned)
}

/// G1-1: whether `op` publishes a status word rather than an id.
pub fn is_status_op(op: Op) -> bool {
    matches!(op, Op::BriefPut | Op::ArtifactAppend)
}

/// G1-1: whether `word` is a status word the row that publishes `var` can publish.
pub fn status_word_ok(steps: &[ActionDefinition], var: &str, word: &str) -> bool {
    use crate::conductor::store_writer::{
        APPENDED, APPEND_NO_SECTION, APPEND_TOO_LONG, BRIEF_INVALID, BRIEF_NEED_BOTH,
        BRIEF_NEED_POINTS, BRIEF_NEED_PURPOSE, BRIEF_NEED_RECIPIENT, BRIEF_STORED,
    };
    match publishing_op(steps, var) {
        Some(Op::BriefPut) => [
            BRIEF_STORED,
            BRIEF_INVALID,
            BRIEF_NEED_PURPOSE,
            BRIEF_NEED_RECIPIENT,
            BRIEF_NEED_POINTS,
            BRIEF_NEED_BOTH,
        ]
        .contains(&word),
        Some(Op::ArtifactAppend) => [APPENDED, APPEND_TOO_LONG, APPEND_NO_SECTION].contains(&word),
        _ => false,
    }
}

/// G1-1: a pass's published variables split into ids (pinned and verified) and status
/// words (recorded, not verified).
pub fn split_published(
    steps: &[ActionDefinition],
    store_vars: &HashMap<String, String>,
) -> (HashMap<String, String>, BTreeMap<String, String>) {
    let mut ids = HashMap::new();
    let mut statuses = BTreeMap::new();
    for (var, value) in store_vars {
        if publishing_op(steps, var).is_some_and(is_status_op) {
            statuses.insert(var.clone(), value.clone());
        } else {
            ids.insert(var.clone(), value.clone());
        }
    }
    (ids, statuses)
}

/// G1-1: `metadata` (checkpoint_metadata's text) with the pass's status words and the
/// versioned names absent at its start added. Names and status words only.
pub fn with_pass_state(
    metadata: &str,
    statuses: &BTreeMap<String, String>,
    pass_start_absent: Option<&BTreeSet<String>>,
) -> String {
    let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_str(metadata) else {
        return metadata.to_owned();
    };
    if !statuses.is_empty() {
        obj.insert(
            STATUS_KEY.to_owned(),
            serde_json::to_value(statuses).unwrap_or_default(),
        );
    }
    if let Some(absent) = pass_start_absent {
        obj.insert(
            PASS_START_ABSENT_KEY.to_owned(),
            serde_json::to_value(absent).unwrap_or_default(),
        );
    }
    serde_json::Value::Object(obj).to_string()
}

/// items.id=924: the fingerprint of the device names these steps read, seeded now as a
/// pass would seed them. None when the steps read no device name or nothing is seeded;
/// Err on any read failure (the caller fails closed).
pub async fn current_device_seed(
    outputs: &mut SqliteConnection,
    personal: &mut SqliteConnection,
    context_key: Option<&str>,
    focus_id: &str,
    steps: &[ActionDefinition],
) -> Result<Option<String>, PinError> {
    let names: Vec<&'static str> = crate::conductor::seeding::required_names(steps)
        .into_iter()
        .filter(|n| crate::conductor::device_seeding::is_device_seed(n))
        .collect();
    if names.is_empty() {
        return Ok(None);
    }
    let (_, seed) = crate::conductor::device_seeding::read_device_seeds(
        outputs,
        personal,
        context_key,
        focus_id,
        &names,
    )
    .await
    .map_err(|_| PinError)?;
    Ok(seed.fingerprint())
}

/// Re-verify every published id against its own store, scoped to `focus_id`. The kind of
/// each id is the op of the row that publishes its variable. Ok(true) only if every id is
/// still there. Ok(false) when one is not: gone, another Focus's, malformed, a variable
/// no row publishes, an unknown kind, or an entity id with no personal.db connection.
/// G2-3: Err when a store could not be read (a database error), which says nothing
/// about whether the id is still there.
pub async fn verify_published(
    outputs: &mut SqliteConnection,
    personal: Option<&mut SqliteConnection>,
    focus_id: &str,
    steps: &[ActionDefinition],
    published: &BTreeMap<String, String>,
) -> Result<bool, PinError> {
    use crate::persistence::case_store::CaseStoreError;
    use crate::persistence::handles::HandleError;
    use crate::persistence::owned_entity_store::OwnedEntityError;
    let owned_read_failed = |e: &OwnedEntityError| {
        matches!(
            e,
            OwnedEntityError::Database(_)
                | OwnedEntityError::Store(_)
                | OwnedEntityError::Catalogue(_)
        )
    };
    let mut personal = personal;
    for (var, id) in published {
        let ok = match publishing_op(steps, var) {
            Some(Op::EntityFindOrCreate) => match personal.as_deref_mut() {
                Some(conn) => {
                    match crate::persistence::owned_entity_store::get_owned_active(
                        conn, focus_id, id,
                    )
                    .await
                    {
                        Ok(_) => true,
                        Err(e) if owned_read_failed(&e) => return Err(PinError),
                        Err(_) => false,
                    }
                }
                None => false,
            },
            Some(Op::CaseOpen) => match crate::persistence::case_store::get_case(outputs, id).await
            {
                Ok(found) => found.is_some_and(|c| c.focus_id == focus_id),
                Err(CaseStoreError::Database(_)) => return Err(PinError),
                Err(_) => false,
            },
            Some(Op::DeltaRecord) => sqlx::query_scalar::<_, i64>(
                "SELECT 1 FROM config_deltas WHERE delta_id = ? AND focus_id = ?",
            )
            .bind(id)
            .bind(focus_id)
            .fetch_optional(&mut *outputs)
            .await
            .map_err(|_| PinError)?
            .is_some(),
            Some(Op::HandoffIngest) => {
                match crate::persistence::handles::resolve_draft_handle(outputs, focus_id, id).await
                {
                    Ok(_) => true,
                    Err(
                        HandleError::Database(_) | HandleError::Store(CaseStoreError::Database(_)),
                    ) => return Err(PinError),
                    Err(HandleError::Owned(e)) if owned_read_failed(&e) => return Err(PinError),
                    Err(_) => false,
                }
            }
            _ => false,
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether any published variable is an entity id (the caller then opens personal.db).
pub fn needs_personal(steps: &[ActionDefinition], published: &BTreeMap<String, String>) -> bool {
    published
        .keys()
        .any(|v| publishing_op(steps, v) == Some(Op::EntityFindOrCreate))
}

/// The op of the row that publishes `var`, if any.
pub fn publishing_op(steps: &[ActionDefinition], var: &str) -> Option<Op> {
    steps
        .iter()
        .filter_map(|s| s.store_op.as_ref())
        .find(|op| op.published_var() == Some(var))
        .map(|op| op.op)
}

#[cfg(test)]
#[path = "resume_pin_tests.rs"]
mod tests;
