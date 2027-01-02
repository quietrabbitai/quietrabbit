// src-tauri/src/commands/launch.rs
//
// items.id=897 stage 4 (decisions.id=942 point 8, decisions.id=948 point 4): the
// LAUNCH COMMANDS, for the generic Focus screen (items.id=902). Five commands, no
// screen:
//
//   get_focus_launch_config(focus_id)
//       SHIPPED DATA ONLY, read only: the Focus's display name, description and
//       one-line description (conductor::focus_display, the one reader), and its
//       launch questions with their options and defaults. The mode list is the
//       options of the question of kind `mode`. A mode's PROFILE (what it narrows)
//       is never returned: the screen shows labels, and the plan screen
//       (items.id=901) is where resources are shown. A Focus with no question
//       returns an empty list.
//   get_launch_state(persona_id, context_key, focus_id)
//       what this chat has answered and what applies now: per question the stored
//       answer, the effective value (the answer, or the default) and whether it is
//       the default, plus the per-run change and whether the chat is one-time. READ
//       ONLY, so it works in a latched chat too (the latch refuses writes only).
//   submit_launch_answers(persona_id, context_key, focus_id, answers, run_change)
//       validates every answer against the shipped data (ids only, no free text, no
//       unasked question, run_change parsed as a settings patch whose steps exist)
//       and writes them in one transaction through the typed launch-answer store.
//       run_change replaces the stored change WHOLE: null removes it (items.id=902
//       G3-4, design D3 A; the screen always sends the full current change).
//       Returns the new state.
//   get_focus_tool_panels(focus_id)
//       items.id=902 rider 2 (PLAN_902 D7 A): SHIPPED DATA ONLY, read only: the panel
//       ids the Focus tools slot hosts for the Focus, in order
//       (focus_display::read_tool_panels, known ids only). Needs no Focus definition,
//       so it answers for a Focus that has panels but no shipped definition yet
//       (Tech Support). A Focus with none returns an empty list.
//   get_document_settings(persona_id, context_key, focus_id)
//       items.id=902 step 2: READ ONLY. Every visible setting with its named steps
//       in scale order (ids only: the labels are the frontend's, Chat-BRAND's), and
//       for this chat the document type the run would use with its usual settings
//       (layer 1, the shipped default, and layer 2, the saved adjustments, empty
//       until items.id=905) and the chosen ones (plus the stored per-run change),
//       and which settings the change moves. Computed by run_settings::resolve, the
//       run-start step's own rules, so the screen shows what a run would use. No
//       number (temperature, word count) is returned.
//
// WHAT THIS NEVER DOES: approve a hosted or metered step (decisions.id=942 Q3: that
// always takes one explicit plan approval), widen a ceiling, or switch a gate off.
// An answer only chooses among options the Focus shipped, and a mode only narrows
// (conductor::run_settings). A source scan pins that this module never names the
// spend gate, a provider or a plan.
//
// THE ONE-TIME LATCH (decisions.id=939 section 4, decisions.id=948 point 3): obeyed
// with no exemption. A submit in a latched chat is refused WHOLE with its own code,
// `one_time_chat`, and the run uses the Focus defaults (answers stored before the
// latch still apply). The state carries `one_time_chat` and `defaults_apply` so the
// screen can say so; the wording is Chat-BRAND's (items.id=506), placeholder keys
// only. A latch that cannot be read fails the submit closed (`launch_unavailable`).
//
// The same shape as the consent, device and hand-off commands: writer_gate::command
// first (a key rotation waits for it), the user and key from the unlocked session
// (session_user_and_key: no user_id argument to spoof), the Persona id must be a
// canonical UUID that belongs to that user, and the work is in a *_for_session body
// with no Tauri state, tested directly. The context key is the chat's, validated; the
// server uses it only for this chat's rows.
//
// ERROR CODES (ERROR_CODES, each with a placeholder key launch.error.<code> in the
// frontend's en.json, a test requires it): persona_not_found, invalid_focus_id,
// invalid_context_key, no_launch_config, unknown_question, question_not_asked,
// invalid_answer, invalid_run_change, one_time_chat, launch_unavailable. The last is
// any store failure or a stored value that fails its validator, and carries no
// detail. No code or log line holds an answer.

use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::State;

use crate::auth::registry::KeyRegistry;
use crate::commands::persona::session_user_and_key;
use crate::conductor::bound_spec;
use crate::conductor::focus_display::{self, FocusDisplayError};
use crate::conductor::launch_config::{self, LaunchConfig, QuestionKind};
use crate::conductor::lifecycle::LifecycleError;
use crate::conductor::model_block::document_type::{registry, Latitude, Settings};
use crate::persistence::launch_answer_store::{self, PutError};
use crate::persistence::{output_store, session_store};

/// Every error string this module returns.
pub const ERROR_CODES: [&str; 10] = [
    "persona_not_found",
    "invalid_focus_id",
    "invalid_context_key",
    "no_launch_config",
    "unknown_question",
    "question_not_asked",
    "invalid_answer",
    "invalid_run_change",
    "one_time_chat",
    "launch_unavailable",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum LaunchQuestionKindView {
    /// Its options are the Focus's modes.
    Mode,
    Choice,
}

/// One option of a question. Placeholder wording, Chat-BRAND's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct LaunchOptionView {
    pub id: String,
    pub label: String,
    pub hint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct LaunchQuestionView {
    pub id: String,
    pub kind: LaunchQuestionKindView,
    /// false: a preset that fixes the value. Show nothing to answer.
    pub asked: bool,
    pub prompt: String,
    pub default_option: String,
    pub options: Vec<LaunchOptionView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct FocusLaunchConfig {
    pub focus_id: String,
    pub display_name: String,
    pub description: String,
    /// The optional short line for a one-line row.
    pub ui_one_liner: Option<String>,
    pub questions: Vec<LaunchQuestionView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct LaunchQuestionState {
    pub question_id: String,
    /// The stored answer, if one is stored and the question is asked.
    pub answer: Option<String>,
    /// What applies now: the answer, or the question's default.
    pub effective: String,
    pub from_default: bool,
    /// An answer is stored but is no longer one of the question's options. A run
    /// would stop on it: ask the question again.
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct LaunchState {
    pub focus_id: String,
    pub questions: Vec<LaunchQuestionState>,
    /// The stored per-run change (a small JSON object of the visible settings).
    pub run_change: Option<String>,
    /// The chat is a one-time session: nothing is saved in it, so a submit is
    /// refused with `one_time_chat`.
    pub one_time_chat: bool,
    /// One-time chat and no answer was stored before it began: the Focus defaults
    /// apply. (Answers stored before the latch still apply.)
    pub defaults_apply: bool,
}

/// One answer in a submit: ids only, no free text.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Type)]
pub struct LaunchAnswerInput {
    pub question_id: String,
    pub value: String,
}

fn unavailable<E: std::fmt::Display>(what: &str, e: E) -> String {
    // The error is a store or validation message, never an answer.
    log::warn!("launch: {what}: {e}");
    "launch_unavailable".to_owned()
}

/// The Persona id must be a canonical UUID AND belong to the signed-in user; the
/// two failures answer alike (persona_not_found). The check is the shared one
/// (auth::session::check_persona, items.id=638); a failed lookup keeps this
/// module's own answer.
async fn require_persona(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    persona_id: &str,
) -> Result<(), String> {
    use crate::auth::session::{check_persona, PersonaCheck, PERSONA_NOT_FOUND};
    check_persona(pool, user_id, persona_id)
        .await
        .map_err(|err| match err {
            PersonaCheck::NotFound => PERSONA_NOT_FOUND.to_owned(),
            PersonaCheck::Lookup(e) => unavailable("persona lookup", e),
        })
}

/// A Focus slug: lowercase letters, digits, '-' and '_', 1 to 64 characters.
fn require_focus_id(focus_id: &str) -> Result<(), String> {
    let ok = !focus_id.is_empty()
        && focus_id.len() <= 64
        && focus_id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err("invalid_focus_id".to_owned())
    }
}

fn require_context_key(context_key: &str) -> Result<(), String> {
    session_store::validate_context_key(context_key).map_err(|_| "invalid_context_key".to_owned())
}

/// The Focus's validated launch config, through the one validating reader.
async fn read_config(
    pool: &sqlx::SqlitePool,
    focus_id: &str,
) -> Result<Option<LaunchConfig>, String> {
    let reg = registry().map_err(|e| unavailable("document types", e))?;
    launch_config::read_validated(pool, focus_id, reg)
        .await
        .map_err(|e| unavailable("launch config", e))
}

// ---------------------------------------------------------------------------
// get_document_settings
// ---------------------------------------------------------------------------

/// A visible setting of a document type. Ids, never labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DocumentSettingName {
    Directness,
    Formality,
    Pacing,
    Tone,
    Length,
    Latitude,
}

impl DocumentSettingName {
    pub const ALL: [DocumentSettingName; 6] = [
        Self::Directness,
        Self::Formality,
        Self::Pacing,
        Self::Tone,
        Self::Length,
        Self::Latitude,
    ];

    fn value(self, s: &Settings) -> &str {
        match self {
            Self::Directness => &s.directness,
            Self::Formality => &s.formality,
            Self::Pacing => &s.pacing,
            Self::Tone => &s.tone,
            Self::Length => &s.length,
            Self::Latitude => s.latitude.as_str(),
        }
    }
}

/// One setting and its named steps, in scale order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DocumentSettingScale {
    pub setting: DocumentSettingName,
    pub steps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct DocumentSettingsView {
    pub focus_id: String,
    /// Every visible setting, in DocumentSettingName::ALL order.
    pub scales: Vec<DocumentSettingScale>,
    /// The type a run of this chat would use; None when the Focus asks no
    /// document_type question (then usual and chosen are None too).
    pub document_type: Option<String>,
    /// The shipped default for that type with the saved adjustments over it.
    pub usual: Option<Settings>,
    /// The usual settings with this chat's per-run change over them.
    pub chosen: Option<Settings>,
    /// The settings where chosen differs from usual, in ALL order.
    pub changed: Vec<DocumentSettingName>,
}

#[tauri::command]
#[specta::specta]
pub async fn get_document_settings(
    persona_id: String,
    context_key: String,
    focus_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<DocumentSettingsView, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    get_document_settings_for_session(
        &pool,
        &user_id,
        &key_hex,
        &persona_id,
        &context_key,
        &focus_id,
    )
    .await
}

pub(crate) async fn get_document_settings_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    context_key: &str,
    focus_id: &str,
) -> Result<DocumentSettingsView, String> {
    use crate::conductor::run_settings::{
        persona_layers, resolve_with_custom, selected_document_type, ResolveError,
        SavedSettingsContext,
    };
    require_persona(pool, user_id, persona_id).await?;
    require_focus_id(focus_id)?;
    require_context_key(context_key)?;
    let reg = registry().map_err(|e| unavailable("document types", e))?;
    let config = read_config(pool, focus_id).await?;
    let mut conn = output_store::open_outputs_db_retrying(user_id, persona_id, key_hex)
        .await
        .map_err(|e| unavailable("open outputs.db", e))?;
    let stored = launch_answer_store::read_answers(&mut conn, context_key, focus_id)
        .await
        .map_err(|e| unavailable("read the stored answers", e))?;

    let voice = &reg.scales.voice;
    let ids = |steps: &[crate::conductor::model_block::document_type::ScaleStep]| {
        steps.iter().map(|s| s.id.clone()).collect::<Vec<_>>()
    };
    let scales = DocumentSettingName::ALL
        .iter()
        .map(|&setting| DocumentSettingScale {
            setting,
            steps: match setting {
                DocumentSettingName::Directness => ids(&voice.directness),
                DocumentSettingName::Formality => ids(&voice.formality),
                DocumentSettingName::Pacing => ids(&voice.pacing),
                DocumentSettingName::Tone => ids(&voice.tone),
                DocumentSettingName::Length => reg.scales.length.clone(),
                DocumentSettingName::Latitude => {
                    [Latitude::Strict, Latitude::Framed, Latitude::Free]
                        .iter()
                        .map(|l| l.as_str().to_owned())
                        .collect()
                }
            },
        })
        .collect();

    // items.id=905 (task 202): the chat's custom type, else the saved adjustment.
    let (saved, custom) = persona_layers(
        &SavedSettingsContext {
            user_id,
            persona_id,
            key_hex,
        },
        config.as_ref(),
        &stored,
    )
    .await
    .map_err(|e| unavailable("saved settings", e))?;
    let document_type = match &custom {
        Some(t) => Some(t.id.clone()),
        None => selected_document_type(config.as_ref(), &stored),
    };
    // A stale stored answer is the user's to fix (get_launch_state flags it), so it
    // has the submit's own code. Anything else is a store or data problem.
    let resolve_err = |e: ResolveError| match e {
        ResolveError::StaleAnswer { .. } => "invalid_answer".to_owned(),
        other => unavailable("resolve the settings", other),
    };
    // Task 230 F3: layer 1 as a run of the Focus on this computer has it (the
    // writing profile's wording on a computer that runs its model).
    let types = crate::conductor::run_settings::types_for_focus(pool, focus_id)
        .await
        .map_err(|e| unavailable("document types", e))?;
    let chosen = resolve_with_custom(
        config.as_ref(),
        &stored,
        saved.as_ref(),
        types,
        custom.as_ref(),
    )
    .map_err(resolve_err)?
    .resolution
    .settings;
    let mut without_change = stored.clone();
    without_change.remove(bound_spec::RUN_CHANGE);
    let usual = resolve_with_custom(
        config.as_ref(),
        &without_change,
        saved.as_ref(),
        types,
        custom.as_ref(),
    )
    .map_err(resolve_err)?
    .resolution
    .settings;
    let changed = match (&usual, &chosen) {
        (Some(u), Some(c)) => DocumentSettingName::ALL
            .iter()
            .copied()
            .filter(|n| n.value(u) != n.value(c))
            .collect(),
        _ => Vec::new(),
    };
    Ok(DocumentSettingsView {
        focus_id: focus_id.to_owned(),
        scales,
        document_type,
        usual,
        chosen,
        changed,
    })
}

// ---------------------------------------------------------------------------
// get_focus_tool_panels
// ---------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
pub async fn get_focus_tool_panels(
    focus_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<Vec<String>, String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    session_user_and_key(&key_registry).await?;
    get_focus_tool_panels_for_session(&pool, &focus_id).await
}

pub(crate) async fn get_focus_tool_panels_for_session(
    pool: &sqlx::SqlitePool,
    focus_id: &str,
) -> Result<Vec<String>, String> {
    require_focus_id(focus_id)?;
    focus_display::read_tool_panels(pool, focus_id)
        .await
        .map_err(|e| unavailable("focus tool panels", e))
}

// ---------------------------------------------------------------------------
// get_focus_launch_config
// ---------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
pub async fn get_focus_launch_config(
    focus_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<FocusLaunchConfig, String> {
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    session_user_and_key(&key_registry).await?;
    get_focus_launch_config_for_session(&pool, &focus_id).await
}

pub(crate) async fn get_focus_launch_config_for_session(
    pool: &sqlx::SqlitePool,
    focus_id: &str,
) -> Result<FocusLaunchConfig, String> {
    require_focus_id(focus_id)?;
    let display = focus_display::read(pool, focus_id)
        .await
        .map_err(|e| match e {
            FocusDisplayError::Load(LifecycleError::FocusNotFound(_)) => {
                "invalid_focus_id".to_owned()
            }
            other => unavailable("focus display", other),
        })?;
    let questions = match read_config(pool, focus_id).await? {
        None => Vec::new(),
        Some(c) => c
            .questions
            .iter()
            .map(|q| LaunchQuestionView {
                id: q.id.clone(),
                kind: match q.kind {
                    QuestionKind::Mode => LaunchQuestionKindView::Mode,
                    QuestionKind::Choice => LaunchQuestionKindView::Choice,
                },
                asked: q.asked,
                prompt: q.prompt.clone(),
                default_option: q.default_option.clone(),
                options: q
                    .options
                    .iter()
                    .map(|o| LaunchOptionView {
                        id: o.id.clone(),
                        label: o.label.clone(),
                        hint: o.hint.clone(),
                    })
                    .collect(),
            })
            .collect(),
    };
    Ok(FocusLaunchConfig {
        focus_id: display.focus_id,
        display_name: display.display_name,
        description: display.description,
        ui_one_liner: display.ui_one_liner,
        questions,
    })
}

// ---------------------------------------------------------------------------
// get_launch_state
// ---------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
pub async fn get_launch_state(
    persona_id: String,
    context_key: String,
    focus_id: String,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<LaunchState, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    get_launch_state_for_session(
        &pool,
        &user_id,
        &key_hex,
        &persona_id,
        &context_key,
        &focus_id,
    )
    .await
}

pub(crate) async fn get_launch_state_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    context_key: &str,
    focus_id: &str,
) -> Result<LaunchState, String> {
    require_persona(pool, user_id, persona_id).await?;
    require_focus_id(focus_id)?;
    require_context_key(context_key)?;
    let config = read_config(pool, focus_id).await?;
    let mut conn = output_store::open_outputs_db_retrying(user_id, persona_id, key_hex)
        .await
        .map_err(|e| unavailable("open outputs.db", e))?;
    let stored = launch_answer_store::read_answers(&mut conn, context_key, focus_id)
        .await
        .map_err(|e| unavailable("read the stored answers", e))?;
    let custom = chat_custom_type(user_id, persona_id, key_hex, config.as_ref(), &stored).await?;
    state_from(
        &mut conn,
        config.as_ref(),
        context_key,
        focus_id,
        custom.as_ref(),
    )
    .await
}

/// items.id=905 (task 202): the custom type a chat's stored answer names, if any.
async fn chat_custom_type(
    user_id: &str,
    persona_id: &str,
    key_hex: &str,
    config: Option<&LaunchConfig>,
    stored: &crate::conductor::run_settings::StoredAnswers,
) -> Result<Option<crate::conductor::model_block::document_type::DocumentType>, String> {
    crate::conductor::run_settings::stored_custom_type(
        &crate::conductor::run_settings::SavedSettingsContext {
            user_id,
            persona_id,
            key_hex,
        },
        config,
        stored,
    )
    .await
    .map_err(|e| unavailable("read the custom document type", e))
}

/// The mode a run of the chat would use. None when its answers do not resolve: a run
/// would stop on them, and the state shows which one is stale.
fn mode_used(
    config: &LaunchConfig,
    answers: &crate::conductor::run_settings::StoredAnswers,
    custom: Option<&crate::conductor::model_block::document_type::DocumentType>,
) -> Result<Option<String>, String> {
    let reg = registry().map_err(|e| unavailable("document types", e))?;
    let resolved = crate::conductor::run_settings::resolve_with_custom(
        Some(config),
        answers,
        None,
        reg,
        custom,
    );
    Ok(resolved.ok().and_then(|r| r.resolution.mode))
}

/// `custom`: the Persona's custom type the stored document_type answer names (task
/// 202); such an answer is valid, not stale, when its base is an option.
async fn state_from(
    conn: &mut sqlx::SqliteConnection,
    config: Option<&LaunchConfig>,
    context_key: &str,
    focus_id: &str,
    custom: Option<&crate::conductor::model_block::document_type::DocumentType>,
) -> Result<LaunchState, String> {
    // A latch that cannot be read is an error here too: the screen must not say
    // "saved" about a chat whose mode it does not know.
    let one_time_chat = matches!(
        session_store::write_mode(conn, context_key)
            .await
            .map_err(|e| unavailable("read the one-time latch", e))?,
        session_store::WriteMode::Suppressed
    );
    let stored = launch_answer_store::read_answers(conn, context_key, focus_id)
        .await
        .map_err(|e| unavailable("read the stored answers", e))?;

    let mut questions = Vec::new();
    for q in config.map(|c| c.questions.as_slice()).unwrap_or(&[]) {
        let answer = if q.asked {
            stored.get(q.slot.as_str()).cloned()
        } else {
            None
        };
        let ok = |v: &&str| q.option(v).is_some() || q.takes_custom(v, custom);
        let stale = answer.as_deref().is_some_and(|v| !ok(&v));
        let valid = answer.as_deref().filter(ok);
        questions.push(LaunchQuestionState {
            question_id: q.id.clone(),
            effective: valid.unwrap_or(&q.default_option).to_owned(),
            from_default: valid.is_none(),
            answer: answer.clone(),
            stale,
        });
    }
    if let Some(config) = config {
        let used = mode_used(config, &stored, custom)?;
        let mode = config.mode_question().map(|q| q.id.as_str());
        let shown = questions
            .iter_mut()
            .find(|q| Some(q.question_id.as_str()) == mode);
        if let (Some(used), Some(q)) = (used, shown) {
            if q.effective != used {
                q.effective = used;
                q.from_default = true;
            }
        }
    }
    // A stored per-run change that fails its validator is a store problem, never
    // shown.
    let run_change = match stored.get(bound_spec::RUN_CHANGE) {
        None => None,
        Some(v) => {
            let ok = bound_spec::spec(bound_spec::RUN_CHANGE).is_some_and(|s| (s.validate)(v));
            if !ok {
                return Err(unavailable("run_change", "invalid stored value"));
            }
            Some(v.clone())
        }
    };
    let defaults_apply = one_time_chat && stored.is_empty();
    Ok(LaunchState {
        focus_id: focus_id.to_owned(),
        questions,
        run_change,
        one_time_chat,
        defaults_apply,
    })
}

// ---------------------------------------------------------------------------
// submit_launch_answers
// ---------------------------------------------------------------------------

#[tauri::command]
#[specta::specta]
pub async fn submit_launch_answers(
    persona_id: String,
    context_key: String,
    focus_id: String,
    answers: Vec<LaunchAnswerInput>,
    run_change: Option<String>,
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
) -> Result<LaunchState, String> {
    // items.id=638: a canonical Persona id that the session's account belongs to.
    let persona_session = crate::auth::session::require_session(&key_registry).await?;
    crate::auth::session::require_persona_of(&pool, persona_session.user_id(), &persona_id).await?;
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let (user_id, key_hex) = session_user_and_key(&key_registry).await?;
    submit_launch_answers_for_session(
        &pool,
        &user_id,
        &key_hex,
        &persona_id,
        &context_key,
        &focus_id,
        &answers,
        run_change.as_deref(),
    )
    .await
}

// 8 arguments: the pool, the session's user and key, the three ids the command
// takes, and the answers. Bundling them would hide which come from the session.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn submit_launch_answers_for_session(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    persona_id: &str,
    context_key: &str,
    focus_id: &str,
    answers: &[LaunchAnswerInput],
    run_change: Option<&str>,
) -> Result<LaunchState, String> {
    require_persona(pool, user_id, persona_id).await?;
    require_focus_id(focus_id)?;
    require_context_key(context_key)?;
    let reg = registry().map_err(|e| unavailable("document types", e))?;
    let config = read_config(pool, focus_id)
        .await?
        .ok_or_else(|| "no_launch_config".to_owned())?;
    let pairs: Vec<(&str, &str)> = answers
        .iter()
        .map(|a| (a.question_id.as_str(), a.value.as_str()))
        .collect();
    // items.id=905 (task 202): a document_type answer may name one of the Persona's
    // custom types; it is read here, with the key, and must exist.
    let as_stored: crate::conductor::run_settings::StoredAnswers = pairs
        .iter()
        .filter_map(|(qid, v)| {
            config
                .question(qid)
                .map(|q| (q.slot.clone(), (*v).to_owned()))
        })
        .collect();
    let custom = chat_custom_type(user_id, persona_id, key_hex, Some(&config), &as_stored).await?;
    let validated = launch_config::validate_submission_with_custom(
        &config,
        &pairs,
        run_change,
        reg,
        custom.as_ref(),
    )
    .map_err(|e| e.code().to_owned())?;
    let mut conn = output_store::open_outputs_db_retrying(user_id, persona_id, key_hex)
        .await
        .map_err(|e| unavailable("open outputs.db", e))?;
    if let Some(mode) = as_stored.get(launch_config::SLOT_LAUNCH_MODE) {
        // Rider of 2026-12-25: a mode this chat's document type does not take is not
        // one of its options. (One stored before the type changed gives the default.)
        let mut all = launch_answer_store::read_answers(&mut conn, context_key, focus_id)
            .await
            .map_err(|e| unavailable("read the stored answers", e))?;
        all.extend(as_stored.clone());
        let custom = chat_custom_type(user_id, persona_id, key_hex, Some(&config), &all).await?;
        if mode_used(&config, &all, custom.as_ref())?.is_some_and(|used| used != *mode) {
            return Err("invalid_answer".to_owned());
        }
    }
    launch_answer_store::put_answers(&mut conn, context_key, focus_id, &validated)
        .await
        .map_err(|e| match e {
            PutError::OneTimeChat => "one_time_chat".to_owned(),
            PutError::LatchUnreadable(m) => unavailable("read the one-time latch", m),
            PutError::Store(m) => unavailable("save the answers", m),
        })?;
    let stored = launch_answer_store::read_answers(&mut conn, context_key, focus_id)
        .await
        .map_err(|e| unavailable("read the stored answers", e))?;
    let custom = chat_custom_type(user_id, persona_id, key_hex, Some(&config), &stored).await?;
    state_from(
        &mut conn,
        Some(&config),
        context_key,
        focus_id,
        custom.as_ref(),
    )
    .await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::persona_store;
    use crate::test_support::ENV_MUTEX;

    const CHAT: &str = "chat-launch";
    const FOCUS: &str = "launch-fixture";
    const MASTER_KEY: [u8; crate::auth::kdf::MASTER_KEY_LEN] =
        [0xABu8; crate::auth::kdf::MASTER_KEY_LEN];

    struct Env {
        _tempdir: tempfile::TempDir,
        _lock: tokio::sync::MutexGuard<'static, ()>,
        saved_root: Option<String>,
        pool: sqlx::SqlitePool,
        user: String,
        persona: String,
        key: String,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            match &self.saved_root {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    async fn add_user(pool: &sqlx::SqlitePool, name: &str) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        crate::auth::user_store::create_user(
            pool,
            &id,
            name,
            "user",
            false,
            &[0u8; crate::auth::kdf::SALT_LEN],
            crate::auth::kdf::DEFAULT_ARGON2_MEMORY_KIB,
            crate::auth::kdf::DEFAULT_ARGON2_ITERATIONS,
            crate::auth::kdf::DEFAULT_ARGON2_PARALLELISM,
            &[0u8; 32],
        )
        .await
        .expect("create_user");
        id
    }

    async fn env() -> Env {
        let lock = ENV_MUTEX.lock().await;
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().expect("tempdir");
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db");
        let pool =
            sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .expect("pool");
        let key = crate::auth::registry::key_hex_plain(&MASTER_KEY);
        let user = add_user(&pool, "Launch User").await;
        let persona = uuid::Uuid::new_v4().to_string();
        persona_store::create_persona(&pool, &persona, "P", "personal", &user, &key, None)
            .await
            .expect("create_persona");
        // A loadable Focus with one local step, a mode question (quick by default,
        // careful) and a choice on launch_answer_1, plus one preset (not asked).
        sqlx::query(
            "INSERT INTO focuses
                (focus_id, display_name, description, version, max_routing_tier,
                 output_type, suggest_in_focuses, multi_source_validation,
                 generic_title_template, status, created_at, updated_at)
             VALUES (?, 'Launch Fixture', 'A fixture Focus.', '1.0', 'local_only', 'general',
                     '[]', 0, 'Hidden item', 'shipped', datetime('now'), datetime('now'))",
        )
        .bind(FOCUS)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focus_block_compositions
                (id, focus_id, action_id, block_stable_id, sequence_index, created_at, updated_at)
             VALUES ('lf:a', ?, 'a', NULL, 0, datetime('now'), datetime('now'))",
        )
        .bind(FOCUS)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO focus_block_customization
                (id, composition_id, persona_id, customization, created_at, updated_at)
             VALUES ('lf:a:d', 'lf:a', NULL, ?, datetime('now'), datetime('now'))",
        )
        .bind(
            r#"{"routing_tier": 1, "task_type": "quick_response", "output_var": "o",
                "prompt_template": "Say hello."}"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        for sql in [
            "INSERT INTO focus_launch_questions
               (focus_id, question_id, slot, kind, sort_order, asked, default_option, prompt)
             VALUES ('launch-fixture', 'how', 'launch_mode', 'mode', 0, 1, 'quick', 'How?'),
                    ('launch-fixture', 'thorough', 'launch_answer_1', 'choice', 1, 1, 'simple', 'How thorough?'),
                    ('launch-fixture', 'kind', 'document_type', 'choice', 2, 0, 'rma_letter', 'Which kind?')",
            "INSERT INTO focus_launch_options
               (focus_id, question_id, option_id, sort_order, label, hint)
             VALUES ('launch-fixture', 'how', 'quick', 0, 'Quick', ''),
                    ('launch-fixture', 'how', 'careful', 1, 'Careful', 'Slower'),
                    ('launch-fixture', 'thorough', 'simple', 0, 'Simple', ''),
                    ('launch-fixture', 'thorough', 'polished', 1, 'Polished', ''),
                    ('launch-fixture', 'kind', 'rma_letter', 0, 'RMA letter', '')",
            "INSERT INTO focus_mode_profiles (focus_id, option_id, envelope)
             VALUES ('launch-fixture', 'quick', '{\"highest_tier\":\"local_only\"}'),
                    ('launch-fixture', 'careful', '{}')",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        Env {
            _tempdir: tempdir,
            _lock: lock,
            saved_root,
            pool,
            user,
            persona,
            key,
        }
    }

    fn a(q: &str, v: &str) -> LaunchAnswerInput {
        LaunchAnswerInput {
            question_id: q.to_owned(),
            value: v.to_owned(),
        }
    }

    async fn state(e: &Env, chat: &str) -> Result<LaunchState, String> {
        get_launch_state_for_session(&e.pool, &e.user, &e.key, &e.persona, chat, FOCUS).await
    }

    async fn submit(
        e: &Env,
        chat: &str,
        answers: &[LaunchAnswerInput],
        run_change: Option<&str>,
    ) -> Result<LaunchState, String> {
        submit_launch_answers_for_session(
            &e.pool, &e.user, &e.key, &e.persona, chat, FOCUS, answers, run_change,
        )
        .await
    }

    async fn latch(e: &Env, chat: &str) {
        let mut conn = output_store::open_outputs_db(&e.user, &e.persona, &e.key)
            .await
            .unwrap();
        session_store::latch_write_suppressed(&mut conn, chat, FOCUS, "run-1")
            .await
            .unwrap();
    }

    async fn settings(e: &Env, chat: &str, focus: &str) -> Result<DocumentSettingsView, String> {
        get_document_settings_for_session(&e.pool, &e.user, &e.key, &e.persona, chat, focus).await
    }

    const WA: &str = "writing-assistant";

    async fn submit_wa(
        e: &Env,
        chat: &str,
        answers: &[LaunchAnswerInput],
        run_change: Option<&str>,
    ) -> Result<LaunchState, String> {
        submit_launch_answers_for_session(
            &e.pool, &e.user, &e.key, &e.persona, chat, WA, answers, run_change,
        )
        .await
    }

    /// Rider of 2026-12-25 on items.id=902: section by section is no choice for a
    /// letter, an email or a note, and one stored before the type changed is not used.
    #[tokio::test]
    async fn section_by_section_is_not_taken_for_a_letter() {
        let e = env().await;
        let mode = |s: LaunchState| {
            let q = s.questions.into_iter().find(|q| q.question_id == "mode");
            q.map(|q| (q.effective, q.from_default)).unwrap()
        };
        for kind in [
            "rma_letter",
            "complaint_email",
            "personal_note",
            "cover_letter",
        ] {
            let chat = format!("chat-{kind}");
            let both = [a("kind", kind), a("mode", "high")];
            let refused = submit_wa(&e, &chat, &both, None).await;
            assert_eq!(refused, Err("invalid_answer".to_owned()), "{kind}");
            // Asked for alone, the stored type decides.
            submit_wa(&e, &chat, &[a("kind", kind)], None)
                .await
                .unwrap();
            let refused = submit_wa(&e, &chat, &[a("mode", "high")], None).await;
            assert_eq!(refused, Err("invalid_answer".to_owned()), "{kind}");
            submit_wa(&e, &chat, &[a("mode", "quick")], None)
                .await
                .unwrap();
        }
        // No type stored: the default is a note.
        let refused = submit_wa(&e, "chat-new", &[a("mode", "high")], None).await;
        assert_eq!(refused, Err("invalid_answer".to_owned()));
        // An essay takes it; the same chat changed to a letter goes back to the default.
        let essay = [a("kind", "essay_section"), a("mode", "high")];
        let s = submit_wa(&e, "chat-essay", &essay, None).await.unwrap();
        assert_eq!(mode(s), ("high".to_owned(), false));
        let letter = [a("kind", "cover_letter")];
        let s = submit_wa(&e, "chat-essay", &letter, None).await.unwrap();
        assert_eq!(mode(s), ("medium".to_owned(), true));
    }

    #[tokio::test]
    async fn get_document_settings_lists_steps_in_scale_order() {
        let e = env().await;
        let v = settings(&e, CHAT, WA).await.unwrap();
        let reg = registry().unwrap();
        let names: Vec<_> = v.scales.iter().map(|s| s.setting).collect();
        assert_eq!(names, DocumentSettingName::ALL);
        let steps = |n: DocumentSettingName| {
            v.scales
                .iter()
                .find(|s| s.setting == n)
                .unwrap()
                .steps
                .clone()
        };
        let file: Vec<String> = reg.scales.voice.tone.iter().map(|s| s.id.clone()).collect();
        assert_eq!(steps(DocumentSettingName::Tone), file);
        assert_eq!(
            steps(DocumentSettingName::Tone),
            ["warm", "neutral", "firm"]
        );
        assert_eq!(steps(DocumentSettingName::Length), reg.scales.length);
        assert_eq!(
            steps(DocumentSettingName::Latitude),
            ["strict", "framed", "free"]
        );
        // Ids only: no step is a number.
        for s in &v.scales {
            for step in &s.steps {
                assert!(step.parse::<f64>().is_err(), "{step}");
            }
        }
    }

    #[tokio::test]
    async fn get_document_settings_marks_usual_and_chosen() {
        let e = env().await;
        let reg = registry().unwrap();
        // A fresh chat: the Focus default type, no change.
        let v = settings(&e, CHAT, WA).await.unwrap();
        let ty = v
            .document_type
            .clone()
            .expect("writing assistant asks the type");
        let shipped = reg.document_type(&ty).unwrap().settings.clone();
        assert_eq!(v.usual.as_ref(), Some(&shipped));
        assert_eq!(v.chosen, v.usual);
        assert!(v.changed.is_empty());

        // The chat picks a type and changes the tone for this run.
        let state = get_launch_state_for_session(&e.pool, &e.user, &e.key, &e.persona, CHAT, WA)
            .await
            .unwrap();
        let config = read_config(&e.pool, WA).await.unwrap().unwrap();
        let q = config.question_for_slot("document_type").unwrap();
        assert!(state.questions.iter().any(|s| s.question_id == q.id));
        submit_wa(
            &e,
            CHAT,
            &[a(&q.id, "rma_letter")],
            Some(r#"{"tone":"warm"}"#),
        )
        .await
        .unwrap();
        let v = settings(&e, CHAT, WA).await.unwrap();
        assert_eq!(v.document_type.as_deref(), Some("rma_letter"));
        let rma = reg.document_type("rma_letter").unwrap().settings.clone();
        assert_eq!(v.usual.as_ref(), Some(&rma));
        assert_eq!(rma.tone, "neutral");
        assert_eq!(v.chosen.as_ref().unwrap().tone, "warm");
        assert_eq!(v.changed, [DocumentSettingName::Tone]);
        // Another chat is untouched.
        assert!(settings(&e, "other-chat", WA)
            .await
            .unwrap()
            .changed
            .is_empty());

        // A preset (unasked) type applies as the run would apply it.
        let v = settings(&e, CHAT, FOCUS).await.unwrap();
        assert_eq!(v.document_type.as_deref(), Some("rma_letter"));
        // A Focus with no launch config has no type and no settings.
        let v = settings(&e, CHAT, "no-launch-config").await.unwrap();
        assert!(v.document_type.is_none() && v.usual.is_none() && v.chosen.is_none());
        assert!(v.changed.is_empty());
        assert_eq!(v.scales.len(), 6);
    }

    /// items.id=905 series B part 2 (task 202): a chat can choose the Persona's custom
    /// type. The submit takes its id (and another Persona's, or a deleted one's, is
    /// refused), the launch state shows it as the answer, the settings screen shows its
    /// settings, a run LOADS it as its base with its settings, and once it is deleted
    /// the stored answer is stale and a run fails closed.
    #[tokio::test]
    async fn a_chat_can_choose_the_personas_custom_type() {
        use crate::conductor::model_block::document_type::Latitude;
        use crate::persistence::custom_document_type_store::{
            create_custom_type, delete_custom_type, NewCustomType,
        };
        let e = env().await;
        let reg = registry().unwrap();
        let base = reg.document_type("cover_letter").unwrap();
        let mut theirs = base.settings.clone();
        theirs.tone = "firm".to_owned();
        theirs.latitude = Latitude::Strict;
        let mine = create_custom_type(
            &e.user,
            &e.persona,
            &e.key,
            reg,
            &NewCustomType {
                base_id: "cover_letter",
                name: "Firm cover letter",
                settings: theirs.clone(),
                context_fields: Vec::new(),
                sender: Vec::new(),
            },
        )
        .await
        .unwrap();
        let config = read_config(&e.pool, WA).await.unwrap().unwrap();
        let q = config
            .question_for_slot("document_type")
            .unwrap()
            .id
            .clone();

        let state = submit_wa(&e, CHAT, &[a(&q, &mine.id)], None).await.unwrap();
        let shown = state.questions.iter().find(|s| s.question_id == q).unwrap();
        assert_eq!(shown.effective, mine.id);
        assert!(!shown.stale && !shown.from_default);
        let v = settings(&e, CHAT, WA).await.unwrap();
        assert_eq!(v.document_type.as_deref(), Some(mine.id.as_str()));
        assert_eq!(v.usual.as_ref(), Some(&theirs));

        // A run of the chat loads it as its base, with its settings.
        let mut run: crate::conductor::lifecycle::FocusRun =
            crate::conductor::lifecycle::FocusRun::new(
                e.user.clone(),
                e.persona.clone(),
                WA.to_owned(),
                e.pool.clone(),
                std::sync::Arc::new(crate::conductor::concurrency::ConductorScheduler::new()),
                "Write it.".to_owned(),
                false,
                Some(e.key.clone()),
                None,
                std::collections::HashSet::new(),
                None,
            );
        run.context_key = Some(CHAT.to_owned());
        run.load().await.unwrap();
        assert_eq!(run.launch.document_type.as_deref(), Some("cover_letter"));
        assert_eq!(run.launch.settings.as_ref(), Some(&theirs));
        assert_eq!(
            run.launch.custom.as_ref().map(|c| c.id.as_str()),
            Some(mine.id.as_str())
        );

        // An id that is not this Persona's custom type is refused.
        assert_eq!(
            submit_wa(&e, "other-chat", &[a(&q, "c_000000000000")], None)
                .await
                .unwrap_err(),
            "invalid_answer"
        );
        // Deleted: the stored answer is stale and a run fails closed.
        delete_custom_type(&e.user, &e.persona, &e.key, &mine.id)
            .await
            .unwrap();
        let state = get_launch_state_for_session(&e.pool, &e.user, &e.key, &e.persona, CHAT, WA)
            .await
            .unwrap();
        assert!(
            state
                .questions
                .iter()
                .find(|s| s.question_id == q)
                .unwrap()
                .stale
        );
        let mut run: crate::conductor::lifecycle::FocusRun =
            crate::conductor::lifecycle::FocusRun::new(
                e.user.clone(),
                e.persona.clone(),
                WA.to_owned(),
                e.pool.clone(),
                std::sync::Arc::new(crate::conductor::concurrency::ConductorScheduler::new()),
                "Write it.".to_owned(),
                false,
                Some(e.key.clone()),
                None,
                std::collections::HashSet::new(),
                None,
            );
        run.context_key = Some(CHAT.to_owned());
        assert!(
            run.load().await.is_err(),
            "a stale custom answer fails closed"
        );
    }

    // -----------------------------------------------------------------------
    // Task 230: items.id=905 meets items.id=1105 (the writing model).
    // -----------------------------------------------------------------------

    /// The stored hardware profile of a computer with `vram` MB of graphics memory
    /// and 32 GB of main memory; `installed`: whether the writing model is there.
    async fn computer(e: &Env, vram: u32, installed: bool) {
        let v = serde_json::to_string(&crate::conductor::writing_profile::tests::computer(
            vram, 32000,
        ))
        .unwrap();
        sqlx::query(
            "INSERT OR REPLACE INTO instance_config (key, value) \
             VALUES ('hardware_profile_json', ?)",
        )
        .bind(v)
        .execute(&e.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE providers SET installed = ? WHERE id = 'ollama:gemma4:12b'")
            .bind(installed)
            .execute(&e.pool)
            .await
            .unwrap();
    }

    fn card8() -> &'static crate::conductor::model_block::document_type::Registry {
        crate::conductor::writing_profile::registry_for(
            crate::conductor::writing_profile::profiles().first(),
        )
        .unwrap()
    }

    fn wa_run(e: &Env, chat: &str) -> crate::conductor::lifecycle::FocusRun {
        let mut run = crate::conductor::lifecycle::FocusRun::new(
            e.user.clone(),
            e.persona.clone(),
            WA.to_owned(),
            e.pool.clone(),
            std::sync::Arc::new(crate::conductor::concurrency::ConductorScheduler::new()),
            "Write it.".to_owned(),
            false,
            Some(e.key.clone()),
            None,
            std::collections::HashSet::new(),
            None,
        );
        run.context_key = Some(chat.to_owned());
        run
    }

    /// Task 230 (answers the brief's questions; passes on the joined head): on a
    /// computer that runs the writing model, a chat that chose a custom type LOADS
    /// as its base in the tested (card8) wording, every model row on the writing
    /// model, with the custom type's own settings; the fields it kept ride on the
    /// resolution and no row of the Writing Assistant reads a sender or context
    /// field at all, so there is nothing a custom type could widen. A chat of a
    /// shipped type gets the card8 default with the saved adjustment on top.
    /// Without the model (Missing) both refuse with writing_model_needed; on a
    /// smaller computer both are as before (today's wording, no writing model).
    #[tokio::test]
    async fn custom_types_and_saved_adjustments_on_each_kind_of_computer() {
        use crate::conductor::lifecycle::LifecycleError;
        use crate::conductor::model_block::document_type::{Latitude, SenderField};
        use crate::persistence::custom_document_type_store::{create_custom_type, NewCustomType};
        let e = env().await;
        let reg = registry().unwrap();
        let base = reg.document_type("cover_letter").unwrap();
        let mut theirs = base.settings.clone();
        theirs.tone = "firm".to_owned();
        let mine = create_custom_type(
            &e.user,
            &e.persona,
            &e.key,
            reg,
            &NewCustomType {
                base_id: "cover_letter",
                name: "Firm cover letter",
                settings: theirs.clone(),
                context_fields: vec!["job_title".to_owned()],
                sender: vec![SenderField::Name],
            },
        )
        .await
        .unwrap();
        let config = read_config(&e.pool, WA).await.unwrap().unwrap();
        let q = config
            .question_for_slot("document_type")
            .unwrap()
            .id
            .clone();
        submit_wa(&e, "chat-custom", &[a(&q, &mine.id)], None)
            .await
            .unwrap();
        submit_wa(&e, "chat-rma", &[a(&q, "rma_letter")], None)
            .await
            .unwrap();
        crate::commands::document_types::save_document_type_adjustment_for_session(
            &e.pool,
            &e.user,
            &e.key,
            &e.persona,
            "rma_letter",
            &crate::conductor::model_block::document_type::SettingsPatch {
                tone: Some("warm".to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let draft_prompt = |run: &crate::conductor::lifecycle::FocusRun| {
            run.focus_def
                .as_ref()
                .unwrap()
                .steps
                .iter()
                .find(|s| s.action_id == "draft")
                .unwrap()
                .prompt_template
                .clone()
        };
        let models = |run: &crate::conductor::lifecycle::FocusRun| {
            run.focus_def
                .as_ref()
                .unwrap()
                .steps
                .iter()
                .filter_map(|s| s.requirement.as_ref())
                .map(|r| r.local_model.clone())
                .collect::<Vec<_>>()
        };

        // A capable computer with the writing model.
        computer(&e, 8589, true).await;
        let mut run = wa_run(&e, "chat-custom");
        run.load().await.unwrap();
        assert_eq!(run.launch.document_type.as_deref(), Some("cover_letter"));
        assert_eq!(run.launch.settings.as_ref(), Some(&theirs));
        let kept = run.launch.custom.as_ref().unwrap();
        assert_eq!(kept.context_fields, vec!["job_title".to_owned()]);
        assert_eq!(kept.sender, vec![SenderField::Name]);
        let prompt = draft_prompt(&run);
        let tested = &card8().document_type("cover_letter").unwrap().format_note;
        assert!(prompt.contains(tested.as_str()), "the tested wording");
        assert!(!prompt.contains(base.format_note.as_str()));
        assert!(!models(&run).is_empty());
        assert!(models(&run)
            .iter()
            .all(|m| m.as_deref() == Some("gemma4:12b-it-q4_K_M")));
        for step in &run.focus_def.as_ref().unwrap().steps {
            assert!(!step.prompt_template.contains("{sender_details}"));
            assert!(!step.prompt_template.contains("{writer_context}"));
        }
        let mut run = wa_run(&e, "chat-rma");
        run.load().await.unwrap();
        let mut want = card8()
            .document_type("rma_letter")
            .unwrap()
            .settings
            .clone();
        assert_eq!(want.latitude, Latitude::Framed, "card8 differs from today");
        want.tone = "warm".to_owned();
        assert_eq!(run.launch.settings.as_ref(), Some(&want));

        // The same computer without it: no draft, in the base's words.
        computer(&e, 8589, false).await;
        for chat in ["chat-custom", "chat-rma"] {
            assert!(matches!(
                wa_run(&e, chat).load().await,
                Err(LifecycleError::WritingModelNeeded)
            ));
        }

        // A smaller computer: as before.
        computer(&e, 6000, true).await;
        let mut run = wa_run(&e, "chat-custom");
        run.load().await.unwrap();
        assert_eq!(run.launch.settings.as_ref(), Some(&theirs));
        assert!(draft_prompt(&run).contains(base.format_note.as_str()));
        assert!(models(&run).iter().all(Option::is_none));
        let mut run = wa_run(&e, "chat-rma");
        run.load().await.unwrap();
        let mut want = reg.document_type("rma_letter").unwrap().settings.clone();
        want.tone = "warm".to_owned();
        assert_eq!(run.launch.settings.as_ref(), Some(&want));
    }

    /// Task 230 F3: the settings screen shows the layer a run of the chat uses. On a
    /// computer that runs the writing model (downloaded or not) that is the card8
    /// default of the type, which differs from today's (rma_letter: framed, not
    /// strict); before, the screen showed today's default while the run drafted
    /// with the other. On a smaller computer it is today's, as before.
    #[tokio::test]
    async fn the_settings_screen_shows_the_default_a_run_on_this_computer_uses() {
        let e = env().await;
        let reg = registry().unwrap();
        let config = read_config(&e.pool, WA).await.unwrap().unwrap();
        let q = config
            .question_for_slot("document_type")
            .unwrap()
            .id
            .clone();
        submit_wa(&e, CHAT, &[a(&q, "rma_letter")], None)
            .await
            .unwrap();
        let card8_rma = card8()
            .document_type("rma_letter")
            .unwrap()
            .settings
            .clone();
        let today_rma = reg.document_type("rma_letter").unwrap().settings.clone();
        assert_ne!(card8_rma, today_rma);
        for (vram, installed, want) in [
            (8589, true, &card8_rma),
            (8589, false, &card8_rma),
            (6000, true, &today_rma),
        ] {
            computer(&e, vram, installed).await;
            let v = settings(&e, CHAT, WA).await.unwrap();
            assert_eq!(v.usual.as_ref(), Some(want), "{vram} {installed}");
            assert_eq!(v.chosen.as_ref(), Some(want), "{vram} {installed}");
        }
    }

    #[tokio::test]
    async fn get_document_settings_refuses_unknown_persona_and_a_malformed_focus() {
        let e = env().await;
        let other = uuid::Uuid::new_v4().to_string();
        assert_eq!(
            get_document_settings_for_session(&e.pool, &e.user, &e.key, &other, CHAT, WA)
                .await
                .unwrap_err(),
            "persona_not_found"
        );
        assert_eq!(
            settings(&e, CHAT, "Not A Focus").await.unwrap_err(),
            "invalid_focus_id"
        );
        assert_eq!(
            settings(&e, "", WA).await.unwrap_err(),
            "invalid_context_key"
        );
        // A stored type that is no longer an option: the submit's own code.
        let mut conn = output_store::open_outputs_db(&e.user, &e.persona, &e.key)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO session_variables
               (context_key, focus_id, name, value, version, written_by_run, created_at, updated_at)
             VALUES (?, ?, 'document_type', 'not_a_type', 1, 'r', 'now', 'now')",
        )
        .bind("stale-chat")
        .bind(WA)
        .execute(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            settings(&e, "stale-chat", WA).await.unwrap_err(),
            "invalid_answer"
        );
        // Every code is a documented one.
        for code in [
            "persona_not_found",
            "invalid_focus_id",
            "invalid_context_key",
            "invalid_answer",
        ] {
            assert!(ERROR_CODES.contains(&code), "{code}");
        }
    }

    #[tokio::test]
    async fn the_tool_panels_are_shipped_data_and_need_no_focus_definition() {
        let e = env().await;
        // Tech Support has a panel row and no shipped definition yet.
        assert_eq!(
            get_focus_tool_panels_for_session(&e.pool, "tech-support")
                .await
                .unwrap(),
            vec!["collection_consent".to_owned()]
        );
        assert!(get_focus_tool_panels_for_session(&e.pool, FOCUS)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            get_focus_tool_panels_for_session(&e.pool, "Not A Focus").await,
            Err("invalid_focus_id".to_owned())
        );
        sqlx::query("DROP TABLE focus_tool_panels")
            .execute(&e.pool)
            .await
            .unwrap();
        assert_eq!(
            get_focus_tool_panels_for_session(&e.pool, "tech-support").await,
            Err("launch_unavailable".to_owned())
        );
    }

    #[tokio::test]
    async fn the_config_is_shipped_data_with_the_display_fields_and_no_mode_profile() {
        let e = env().await;
        let c = get_focus_launch_config_for_session(&e.pool, FOCUS)
            .await
            .unwrap();
        assert_eq!(c.display_name, "Launch Fixture");
        assert_eq!(c.description, "A fixture Focus.");
        assert_eq!(c.ui_one_liner, None);
        assert_eq!(c.questions.len(), 3);
        let how = &c.questions[0];
        assert_eq!(how.kind, LaunchQuestionKindView::Mode);
        assert_eq!(how.default_option, "quick");
        assert_eq!(
            how.options
                .iter()
                .map(|o| o.id.as_str())
                .collect::<Vec<_>>(),
            ["quick", "careful"]
        );
        assert!(!c.questions[2].asked, "the preset is not asked");
        // The serialised config carries no envelope, tier or destination.
        let json = serde_json::to_string(&serde_json::json!({
            "q": c.questions.iter().map(|q| format!("{q:?}")).collect::<Vec<_>>()
        }))
        .unwrap();
        for banned in ["highest_tier", "destinations", "envelope", "local_only"] {
            assert!(!json.contains(banned), "{banned}");
        }
        // A shipped Focus with no question: its display data and an empty list.
        let ra = get_focus_launch_config_for_session(&e.pool, "role-assessment")
            .await
            .unwrap();
        assert!(ra.ui_one_liner.is_some());
        assert!(ra.questions.is_empty());
        // items.id=903: the Writing Assistant ships its two questions, and no profile.
        let wa = get_focus_launch_config_for_session(&e.pool, "writing-assistant")
            .await
            .unwrap();
        assert_eq!(wa.display_name, "Writing Assistant");
        let ids: Vec<&str> = wa.questions.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(ids, ["mode", "kind"]);
        assert_eq!(wa.questions[0].kind, LaunchQuestionKindView::Mode);
        assert_eq!(wa.questions[0].default_option, "medium");
        assert_eq!(wa.questions[1].default_option, "personal_note");
        // An unknown or malformed Focus id.
        assert_eq!(
            get_focus_launch_config_for_session(&e.pool, "no-such-focus")
                .await
                .unwrap_err(),
            "invalid_focus_id"
        );
        assert_eq!(
            get_focus_launch_config_for_session(&e.pool, "Bad Id")
                .await
                .unwrap_err(),
            "invalid_focus_id"
        );
    }

    #[tokio::test]
    async fn a_fresh_chat_shows_every_default_and_a_submit_stores_and_returns_the_state() {
        let e = env().await;
        let s = state(&e, CHAT).await.unwrap();
        assert_eq!(s.questions.len(), 3);
        for q in &s.questions {
            assert!(q.from_default && q.answer.is_none() && !q.stale, "{q:?}");
        }
        assert_eq!(s.questions[0].effective, "quick");
        assert!(!s.one_time_chat && !s.defaults_apply && s.run_change.is_none());

        let s = submit(
            &e,
            CHAT,
            &[a("how", "careful"), a("thorough", "polished")],
            Some(r#"{"tone":"firm"}"#),
        )
        .await
        .unwrap();
        assert_eq!(s.questions[0].answer.as_deref(), Some("careful"));
        assert_eq!(s.questions[0].effective, "careful");
        assert!(!s.questions[0].from_default);
        assert_eq!(s.questions[1].effective, "polished");
        assert_eq!(s.run_change.as_deref(), Some(r#"{"tone":"firm"}"#));
        // A read returns the same, and another chat is untouched.
        assert_eq!(state(&e, CHAT).await.unwrap(), s);
        assert!(state(&e, "other-chat").await.unwrap().questions[0].from_default);
    }

    #[tokio::test]
    async fn a_submit_with_no_run_change_clears_the_stored_one() {
        let e = env().await;
        let s = submit(&e, CHAT, &[a("how", "careful")], Some(r#"{"tone":"firm"}"#))
            .await
            .unwrap();
        assert_eq!(s.run_change.as_deref(), Some(r#"{"tone":"firm"}"#));
        let s = submit(&e, CHAT, &[], None).await.unwrap();
        assert!(s.run_change.is_none());
        assert_eq!(s.questions[0].effective, "careful", "the answer stays");
        assert_eq!(state(&e, CHAT).await.unwrap(), s);
    }

    #[tokio::test]
    async fn a_latched_chat_refuses_the_submit_with_its_own_code_and_still_reads() {
        let e = env().await;
        // An answer stored before the latch stays and still applies.
        submit(&e, CHAT, &[a("how", "careful")], None)
            .await
            .unwrap();
        latch(&e, CHAT).await;
        let s = state(&e, CHAT).await.unwrap();
        assert!(s.one_time_chat);
        assert!(!s.defaults_apply, "a pre-latch answer applies");
        assert_eq!(s.questions[0].effective, "careful");
        assert_eq!(
            submit(&e, CHAT, &[a("how", "quick")], None)
                .await
                .unwrap_err(),
            "one_time_chat"
        );
        assert_eq!(
            state(&e, CHAT).await.unwrap().questions[0].effective,
            "careful"
        );
        // A latched chat that never answered: defaults apply, and a submit is refused.
        latch(&e, "fresh-latched").await;
        let s = state(&e, "fresh-latched").await.unwrap();
        assert!(s.one_time_chat && s.defaults_apply);
        assert_eq!(s.questions[0].effective, "quick");
        assert_eq!(
            submit(&e, "fresh-latched", &[a("how", "careful")], None)
                .await
                .unwrap_err(),
            "one_time_chat"
        );
    }

    #[tokio::test]
    async fn every_refusal_has_its_own_documented_code() {
        let e = env().await;
        let other_user = add_user(&e.pool, "Someone Else").await;
        let mut results: Vec<Result<LaunchState, String>> = Vec::new();
        // persona: not a UUID, a non-canonical UUID, a UUID the user is not in.
        for p in [
            "not-a-uuid".to_owned(),
            e.persona.to_uppercase(),
            uuid::Uuid::new_v4().to_string(),
        ] {
            results.push(
                submit_launch_answers_for_session(
                    &e.pool,
                    &e.user,
                    &e.key,
                    &p,
                    CHAT,
                    FOCUS,
                    &[],
                    None,
                )
                .await,
            );
        }
        results.push(
            submit_launch_answers_for_session(
                &e.pool,
                &other_user,
                &e.key,
                &e.persona,
                CHAT,
                FOCUS,
                &[],
                None,
            )
            .await,
        );
        for bad in ["", "Bad Id", &"a".repeat(65)] {
            results.push(
                submit_launch_answers_for_session(
                    &e.pool,
                    &e.user,
                    &e.key,
                    &e.persona,
                    CHAT,
                    bad,
                    &[],
                    None,
                )
                .await,
            );
        }
        for bad in ["", &"c".repeat(129)] {
            results.push(
                submit_launch_answers_for_session(
                    &e.pool,
                    &e.user,
                    &e.key,
                    &e.persona,
                    bad,
                    FOCUS,
                    &[],
                    None,
                )
                .await,
            );
        }
        // A Focus with no launch config.
        results.push(
            submit_launch_answers_for_session(
                &e.pool,
                &e.user,
                &e.key,
                &e.persona,
                CHAT,
                "role-assessment",
                &[],
                None,
            )
            .await,
        );
        results.push(submit(&e, CHAT, &[a("nope", "quick")], None).await);
        results.push(submit(&e, CHAT, &[a("kind", "rma_letter")], None).await);
        results.push(submit(&e, CHAT, &[a("how", "slow")], None).await);
        results.push(submit(&e, CHAT, &[a("how", "quick"), a("how", "careful")], None).await);
        results.push(submit(&e, CHAT, &[], Some(r#"{"highest_tier":"unrestricted"}"#)).await);
        results.push(submit(&e, CHAT, &[], Some(r#"{"tone":"sparkly"}"#)).await);
        let expect = [
            "persona_not_found",
            "persona_not_found",
            "persona_not_found",
            "persona_not_found",
            "invalid_focus_id",
            "invalid_focus_id",
            "invalid_focus_id",
            "invalid_context_key",
            "invalid_context_key",
            "no_launch_config",
            "unknown_question",
            "question_not_asked",
            "invalid_answer",
            "invalid_answer",
            "invalid_run_change",
            "invalid_run_change",
        ];
        assert_eq!(results.len(), expect.len());
        for (r, want) in results.iter().zip(expect) {
            let err = r.as_ref().unwrap_err();
            assert_eq!(err, want);
            assert!(ERROR_CODES.contains(&err.as_str()));
        }
        // Nothing was written by any refused submit.
        assert!(state(&e, CHAT).await.unwrap().questions[0].from_default);
        // The read has the same input checks.
        assert_eq!(
            get_launch_state_for_session(&e.pool, &e.user, &e.key, "nope", CHAT, FOCUS)
                .await
                .unwrap_err(),
            "persona_not_found"
        );
    }

    #[tokio::test]
    async fn a_stale_stored_answer_is_flagged_and_a_bad_stored_run_change_is_unavailable() {
        let e = env().await;
        let mut conn = output_store::open_outputs_db(&e.user, &e.persona, &e.key)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO session_variables
               (context_key, focus_id, name, value, version, written_by_run, created_at, updated_at)
             VALUES (?, ?, 'launch_mode', 'gone', 1, 'r', 'now', 'now')",
        )
        .bind(CHAT)
        .bind(FOCUS)
        .execute(&mut conn)
        .await
        .unwrap();
        let s = state(&e, CHAT).await.unwrap();
        assert!(s.questions[0].stale && s.questions[0].from_default);
        assert_eq!(s.questions[0].effective, "quick");
        // Submitting a valid answer replaces it.
        let s = submit(&e, CHAT, &[a("how", "careful")], None)
            .await
            .unwrap();
        assert!(!s.questions[0].stale);
        sqlx::query(
            "INSERT INTO session_variables
               (context_key, focus_id, name, value, version, written_by_run, created_at, updated_at)
             VALUES (?, ?, 'run_change', 'not json', 1, 'r', 'now', 'now')",
        )
        .bind(CHAT)
        .bind(FOCUS)
        .execute(&mut conn)
        .await
        .unwrap();
        assert_eq!(state(&e, CHAT).await.unwrap_err(), "launch_unavailable");
    }

    /// Every error code has a placeholder key in the frontend's en.json (Chat-BRAND
    /// owns the wording), and no key without a code.
    #[test]
    fn every_error_code_has_a_placeholder_key_in_en_json() {
        let json: serde_json::Value =
            serde_json::from_str(include_str!("../../../frontend/src/i18n/en.json")).unwrap();
        for code in ERROR_CODES {
            let text = json["launch"]["error"][code]
                .as_str()
                .unwrap_or_else(|| panic!("en.json has no launch.error.{code}"));
            assert!(!text.trim().is_empty(), "{code}");
        }
        let keys: Vec<&String> = json["launch"]["error"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(keys.len(), ERROR_CODES.len(), "{keys:?}");
    }

    /// The module takes no ceiling, tier or destination, and approves nothing: its
    /// production code names no spend gate, provider, plan or approval (decisions.id=
    /// 942 Q3), and opens the outputs database only with the retry.
    #[test]
    fn this_module_approves_nothing_and_never_names_a_spend_or_provider_path() {
        let src = include_str!("launch.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        for banned in [
            "spend::",
            "provider_selection",
            "providers::",
            "PlanRequired",
            "approve",
            "consent_decision",
            "ExternalAccess",
            "max_permitted_tier",
        ] {
            // The header comment states what this module never does: scan code only.
            let code: String = body
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!code.contains(banned), "launch.rs names '{banned}'");
        }
        assert!(!body.contains("output_store::open_outputs_db("));
        assert!(body.contains("output_store::open_outputs_db_retrying("));
    }
}
