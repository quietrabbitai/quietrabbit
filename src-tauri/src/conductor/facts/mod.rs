// items.id=263 U1 (plan of chat_session_handoffs.id=1056, as approved 2026-12-26):
// the fact engine. It reads a passage of the user's own words (passage.rs), asks
// the chat's own local model for facts in a fixed answer shape (prompt.rs), and
// keeps only what code allows (check.rs). It proposes; it never saves. Saving is
// U2's one save path (persistence/fact_proposal.rs), after the user's tap.
//
// WHERE TEXT GOES. The prompt goes only to the bundled Ollama on this computer: the
// engine takes no provider, and its one model call is OllamaClient. A hosted or
// cloud chat still uses the local chat model, never its provider. Logs hold counts
// only; nothing here logs a passage, a quote, a label or a value.
//
// WHICH MODEL (Q5, Chat-PM: the chat's own local model from a tested list). Only a
// model on TESTED_MODELS runs, the pattern of web_search's CALIBRATED_MODELS, so a
// chat never loads a second model. THE LIST IS EMPTY until a model passes the
// quality test (U3, plan section G; quality.rs prints its counts): until then every
// request answers NoModel and the card opens with the user's sentence to edit.
// Nothing becomes visible to the user before that test passes.
//
// THE RESULT IS A TYPE, NOT A LIST: Facts, NoFacts, Unreadable, NoModel, Cancelled.
// An unreadable answer (not the fixed shape, cut at the output budget, a failed
// call) is never read as "no facts": the user who asked is told and can type it.

pub mod check;
pub mod labels;
pub mod passage;
pub mod prompt;
#[cfg(test)]
mod quality;

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::conductor::privacy::high_risk::Kind;
use crate::providers::types::{CompletionStatus, GenerateOptions, GenerateRequest};

pub use check::ProposedFact;
pub use passage::Passage;

/// Local models that passed the quality test of plan section G with
/// prompt::PROMPT_VERSION. Add a model only after it passes, with the run's counts
/// in its commit; a new prompt version empties the list.
pub const TESTED_MODELS: &[&str] = &[];

/// The longest one request may take; past it the answer is unreadable.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How the model call ended. Holds the answer text: never logged.
pub enum ModelAnswer {
    Text(String),
    /// Cut at the output budget: not a whole answer.
    Cut,
    Failed,
    Cancelled,
}

/// The one model call. The real one is LocalFactModel; tests use fakes.
pub trait FactModel: Send + Sync {
    fn answer<'a>(
        &'a self,
        model_id: &'a str,
        prompt: String,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, ModelAnswer>;
}

/// The bundled Ollama on this computer, with the chat's own context window, so the
/// loaded chat model serves the call as it is.
pub struct LocalFactModel {
    pub num_ctx: u32,
}

impl LocalFactModel {
    /// The context window the chat uses for `model_id`, so no reload is needed.
    pub async fn for_chat(pool: &sqlx::SqlitePool, model_id: &str) -> Self {
        Self {
            num_ctx: crate::conductor::executor::get_context_window(pool, None, model_id).await,
        }
    }
}

impl FactModel for LocalFactModel {
    fn answer<'a>(
        &'a self,
        model_id: &'a str,
        prompt: String,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, ModelAnswer> {
        Box::pin(async move {
            let request = GenerateRequest {
                provider_id: None,
                model_id: model_id.to_owned(),
                prompt,
                images: None,
                task_type: "extraction".to_owned(),
                stream: None,
                options: Some(GenerateOptions {
                    temperature: 0.0,
                    top_p: 0.9,
                    num_ctx: self.num_ctx,
                    num_predict: prompt::NUM_PREDICT,
                }),
            };
            let client = crate::providers::ollama_client::OllamaClient::new();
            let schema = prompt::schema();
            let call = client.generate_structured(&request, &schema, cancel);
            match tokio::time::timeout(CALL_TIMEOUT, call).await {
                _ if cancel.is_cancelled() => ModelAnswer::Cancelled,
                Ok(Ok(reply)) if reply.completion_status == CompletionStatus::Truncated => {
                    ModelAnswer::Cut
                }
                Ok(Ok(reply)) => ModelAnswer::Text(reply.content),
                Ok(Err(_)) | Err(_) => ModelAnswer::Failed,
            }
        })
    }
}

/// Why an answer could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unreadable {
    /// Not the fixed shape.
    Malformed,
    /// Cut at the output budget.
    Cut,
    /// The call failed or took too long.
    CallFailed,
}

/// What one request comes to. Holds the user's words: never logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// At least one fact to offer. `not_saved` names the kinds that were found and
    /// are never offered (a password, a card security code), so the user who asked
    /// can be told.
    Facts {
        facts: Vec<ProposedFact>,
        not_saved: Vec<Kind>,
    },
    /// The answer was read and nothing is offered.
    NoFacts {
        not_saved: Vec<Kind>,
    },
    Unreadable(Unreadable),
    /// No tested model: the chat's model is not on TESTED_MODELS, or there is none.
    NoModel,
    Cancelled,
}

/// The model the engine may run for a chat whose LOCAL model is `local_chat_model`
/// (for a hosted or cloud chat, the Persona's local chat model, never the
/// provider's): a model on TESTED_MODELS that is not an Ollama cloud tag and not the
/// writing model of a writing profile (items.id=1105).
pub fn facts_model(local_chat_model: Option<&str>) -> Option<&'static str> {
    pick(TESTED_MODELS, local_chat_model)
}

fn pick(tested: &[&'static str], local_chat_model: Option<&str>) -> Option<&'static str> {
    let model = local_chat_model?;
    if crate::providers::ollama_client::is_cloud_model_tag(model) {
        return None;
    }
    // items.id=1105's writing model serves the Writing Assistant's drafts only: never a
    // fact request, even in a chat that runs it (task 228).
    if crate::conductor::writing_profile::profiles()
        .iter()
        .any(|p| p.model_tag == model)
    {
        return None;
    }
    tested.iter().find(|m| **m == model).copied()
}

/// Propose facts from `passage`, with the chat's local model if it is tested.
pub async fn propose(
    passage: &Passage,
    local_chat_model: Option<&str>,
    model: &dyn FactModel,
    cancel: &CancellationToken,
) -> Outcome {
    match facts_model(local_chat_model) {
        Some(model_id) => propose_with(passage, model_id, model, cancel).await,
        None => Outcome::NoModel,
    }
}

/// The same with a named model, tested or not: the quality runner's way in, so a
/// model can be measured before it is listed. Not for the product.
pub(crate) async fn propose_with(
    passage: &Passage,
    model_id: &str,
    model: &dyn FactModel,
    cancel: &CancellationToken,
) -> Outcome {
    if cancel.is_cancelled() {
        return Outcome::Cancelled;
    }
    let answer = model
        .answer(model_id, prompt::build(passage.text()), cancel)
        .await;
    if cancel.is_cancelled() {
        return Outcome::Cancelled;
    }
    let text = match answer {
        ModelAnswer::Text(text) => text,
        ModelAnswer::Cut => return unreadable(Unreadable::Cut),
        ModelAnswer::Failed => return unreadable(Unreadable::CallFailed),
        ModelAnswer::Cancelled => return Outcome::Cancelled,
    };
    let Some(raw) = prompt::parse(&text) else {
        return unreadable(Unreadable::Malformed);
    };
    let read = raw.len();
    let kept = check::screen(passage.text(), raw);
    log::info!(
        "facts: {read} in the answer, {} offered, {} not about the user now, {} not in the user's words, {} kinds not saved",
        kept.facts.len(),
        kept.not_about_now,
        kept.ungrounded,
        kept.not_saved.len()
    );
    if kept.facts.is_empty() {
        Outcome::NoFacts {
            not_saved: kept.not_saved,
        }
    } else {
        Outcome::Facts {
            facts: kept.facts,
            not_saved: kept.not_saved,
        }
    }
}

fn unreadable(why: Unreadable) -> Outcome {
    log::info!("facts: the answer could not be read ({why:?})");
    Outcome::Unreadable(why)
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod engine_tests;
