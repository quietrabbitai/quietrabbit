// src-tauri/src/conductor/document_preview.rs
//
// items.id=905 series C (task 202, decision D5 as ruled): the LOCAL PREVIEW of a
// document type's settings. When a setting moves, the panel can ask for a short
// draft of a FIXED SAMPLE brief (block_data/document_type_samples.json, invented
// data, one per shipped type) written with those settings.
//
// WHAT IT READS: the sample, the document type (shipped, or the Persona's custom
// type: its base and the fields it keeps) and the settings the panel sends. NEVER
// the Persona's facts, chats, documents or anything else of theirs: the prompt is
// the draft block's own template (model_block::draft, expanded exactly as a run
// expands it) filled from the sample alone. A source test pins that this file names
// no personal, outputs or messages store.
//
// WHERE IT RUNS: on this computer only. The model is the one the resolver picks for
// the draft row's need under a local_only ceiling with hosted candidates switched
// off (model_resolver_input::gather with hosted_allowed false), and the call goes
// through PreviewModel, whose one implementation is the bundled Ollama client. A
// hosted client is never named here (pinned).
//
// WITH A WRITING MODEL (items.id=1105, task 230): on a computer that runs the
// writing model the preview is written as a run would write it, in the profile's
// wording (render's `registry`) on the profile's model, and without the model it
// is refused in the run's words; the command decides this (decisions.id=1017: one
// writing model per computer).
//
// NOTHING IS STORED: no run, no output, no step row, no log line with text.
//
// ONE AT A TIME (decision D202-4, built on recommendation: per app, since a command
// does not know its window): a newer preview cancels the older one, which answers
// preview_cancelled.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;

type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
use tokio_util::sync::CancellationToken;

use crate::conductor::model_block::document_type::{DocumentType, Registry, SenderField, Settings};
use crate::conductor::model_block::ExpandInput;
use crate::conductor::tokens::{ActionDefinition, ExternalAccess};

/// One sample brief: invented data, fixed at build time.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub brief: String,
    /// By sender field (name, address, email, phone, date).
    pub sender: BTreeMap<String, String>,
    /// By context field (job_title, employer, ...).
    pub context: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct SampleFile {
    #[serde(rename = "_comment")]
    _comment: String,
    samples: BTreeMap<String, Sample>,
}

const SAMPLES_JSON: &str = include_str!("../../block_data/document_type_samples.json");

/// The shipped samples, by shipped document type id.
pub fn samples() -> Result<&'static BTreeMap<String, Sample>, String> {
    static SAMPLES: OnceLock<Result<BTreeMap<String, Sample>, String>> = OnceLock::new();
    SAMPLES
        .get_or_init(|| {
            serde_json::from_str::<SampleFile>(SAMPLES_JSON)
                .map(|f| f.samples)
                .map_err(|e| format!("document_type_samples.json: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// What is previewed: a shipped type, or a custom type as its base with the fields
/// it keeps (by D3 nothing else of a custom type differs from its base).
pub struct PreviewType<'a> {
    pub base: &'a DocumentType,
    pub context_fields: &'a [String],
    pub sender: &'a [SenderField],
}

impl<'a> PreviewType<'a> {
    pub fn of(t: &'a DocumentType, base: &'a DocumentType) -> Self {
        Self {
            base,
            context_fields: &t.context_fields,
            sender: &t.sender,
        }
    }
}

fn sender_key(f: SenderField) -> &'static str {
    match f {
        SenderField::Name => "name",
        SenderField::Address => "address",
        SenderField::Email => "email",
        SenderField::Phone => "phone",
        SenderField::Date => "date",
    }
}

/// The draft step for the sample, with its prompt filled: the draft block's row for
/// the type, expanded exactly as a run expands it (ExpandInput with the settings
/// and the type), local only. `registry`: the wording of the pass (None: the
/// shipped document types), as a run's re-expansion takes it. Pure.
pub fn render(
    t: &PreviewType<'_>,
    settings: &Settings,
    registry: Option<&Registry>,
) -> Result<ActionDefinition, String> {
    let base = t.base;
    let sample = samples()?
        .get(&base.id)
        .ok_or_else(|| format!("no preview sample for '{}'", base.id))?;
    let sender_var = (!base.sender.is_empty()).then_some("sender_details");
    let context_var = (!base.context_fields.is_empty()).then_some("writer_context");
    let mut declared = vec!["content_brief"];
    declared.extend(sender_var);
    declared.extend(context_var);
    let row = serde_json::json!({
        "common": {
            "display_name": "Preview",
            "output_var": "preview",
            "need": { "task_type": "creative_writing", "difficulty": "medium", "output_size": "medium" },
            "declared_inputs": declared,
            "range": {
                "quality_floor": { "min": "basic", "max": "high" },
                "highest_tier": "local_only",
                "destinations": ["local"]
            },
            "class_preference": null
        },
        "spec": {
            "document_type": base.id,
            "brief_var": "content_brief",
            "sender_var": sender_var,
            "context_var": context_var
        }
    });
    let parsed = crate::conductor::model_block::draft::parse(&row, false)?;
    let mut step = crate::conductor::model_block::draft::expand(
        &parsed,
        &ExpandInput {
            action_id: "preview",
            focus_ceiling: ExternalAccess::LocalOnly,
            settings: Some(settings),
            external_allowed: false,
            document_type: Some(&base.id),
            envelope_override: None,
            // items.id=1105 (task 230): the wording of the pass.
            registry,
        },
    )?;
    // Only the fields the previewed type receives, in the base's order.
    let sender: Vec<String> = base
        .sender
        .iter()
        .filter(|f| t.sender.contains(f))
        .filter_map(|f| sample.sender.get(sender_key(*f)))
        .cloned()
        .collect();
    let context: Vec<String> = base
        .context_fields
        .iter()
        .filter(|f| t.context_fields.contains(f))
        .filter_map(|f| sample.context.get(f).map(|v| format!("{f}: {v}")))
        .collect();
    let mut prompt = step
        .prompt_template
        .replace("{content_brief}", &sample.brief);
    prompt = prompt.replace("{sender_details}", &sender.join("\n"));
    prompt = prompt.replace("{writer_context}", &context.join("\n"));
    if !crate::conductor::executor::find_tokens(&prompt).is_empty() {
        return Err("the preview prompt still names a token".to_owned());
    }
    step.prompt_template = prompt;
    Ok(step)
}

/// Why a preview gave no draft. Each is a command code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewError {
    /// No local model on this computer can write it.
    NoLocalModel,
    /// A newer preview started.
    Cancelled,
    /// The model call failed.
    Failed(String),
}

/// The model the preview asks. Its one production implementation is the bundled
/// Ollama client (OllamaPreview).
pub trait PreviewModel: Send + Sync {
    fn write<'a>(
        &'a self,
        model_id: &'a str,
        step: &'a ActionDefinition,
    ) -> BoxFuture<'a, Result<String, String>>;
}

/// The bundled Ollama, on this computer.
pub struct OllamaPreview {
    pub pool: sqlx::SqlitePool,
}

impl PreviewModel for OllamaPreview {
    fn write<'a>(
        &'a self,
        model_id: &'a str,
        step: &'a ActionDefinition,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let num = |k: &str| step.options_override.get(k).and_then(|v| v.as_f64());
            let num_ctx =
                crate::conductor::executor::get_context_window(&self.pool, None, model_id).await;
            let request = crate::providers::types::GenerateRequest {
                provider_id: None,
                model_id: model_id.to_owned(),
                prompt: step.prompt_template.clone(),
                images: None,
                task_type: step.task_type.clone(),
                stream: None,
                options: Some(crate::providers::types::GenerateOptions {
                    temperature: num("temperature").unwrap_or(0.4),
                    top_p: num("top_p").unwrap_or(0.9),
                    num_ctx,
                    num_predict: num("num_predict").map_or(1024, |n| n as u32),
                }),
            };
            crate::providers::ollama_client::OllamaClient::new()
                .generate(&request)
                .await
                .map(|r| r.content)
                .map_err(|e| e.to_string())
        })
    }
}

/// The local model the resolver picks for the preview's draft row: local_only, no
/// hosted candidate, the base's document profile.
pub async fn pick_local_model(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    key_hex: &str,
    step: &ActionDefinition,
    profile: &str,
) -> Result<String, PreviewError> {
    use crate::conductor::model_capability::CapabilitySubject;
    use crate::conductor::model_resolver::{resolve, Resolution, ResolveInput};
    let requirement = step
        .requirement
        .as_ref()
        .ok_or(PreviewError::NoLocalModel)?;
    let gathered = crate::conductor::model_resolver_input::gather(
        &crate::conductor::model_resolver_input::GatherInput {
            pool,
            user_id,
            key_hex,
            ceiling: ExternalAccess::LocalOnly,
            local_allowed: true,
            hosted_allowed: false,
            est_input_tokens: 0,
            est_output_tokens: Some(0),
        },
    )
    .await;
    match resolve(&ResolveInput {
        requirement,
        profile: Some(profile),
        ceiling: ExternalAccess::LocalOnly,
        min_context_tokens: 0,
        candidates: &gathered.candidates,
        capabilities: &gathered.capabilities,
    }) {
        Resolution::Selected { chosen, .. } if chosen.model.subject == CapabilitySubject::Local => {
            Ok(chosen.model.model_id)
        }
        _ => Err(PreviewError::NoLocalModel),
    }
}

/// The preview under way, if any, by generation: a newer one cancels it.
fn current() -> &'static Mutex<(u64, Option<CancellationToken>)> {
    static CURRENT: OnceLock<Mutex<(u64, Option<CancellationToken>)>> = OnceLock::new();
    CURRENT.get_or_init(|| Mutex::new((0, None)))
}

/// Write the preview with `model`, cancelling any preview under way. Stores nothing.
pub async fn write_preview(
    model: &dyn PreviewModel,
    model_id: &str,
    step: &ActionDefinition,
) -> Result<String, PreviewError> {
    let mine = CancellationToken::new();
    let generation = {
        let mut slot = current().lock().unwrap();
        slot.0 += 1;
        if let Some(older) = slot.1.replace(mine.clone()) {
            older.cancel();
        }
        slot.0
    };
    let out = tokio::select! {
        _ = mine.cancelled() => Err(PreviewError::Cancelled),
        r = model.write(model_id, step) => r.map_err(PreviewError::Failed),
    };
    let mut slot = current().lock().unwrap();
    if slot.0 == generation {
        slot.1 = None;
    }
    out
}

#[cfg(test)]
#[path = "document_preview_tests.rs"]
mod tests;
