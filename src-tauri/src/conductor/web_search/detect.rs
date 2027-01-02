//! items.id=939: from a finished reply to a card. Runs in its own task after the
//! reply is saved, so it delays no reply, and is dropped when the user sends
//! another message, closes the chat or the session ends (approval::WebSearchStore).
//!
//! Nothing here logs the search or a message.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use zeroize::Zeroizing;

use super::approval::{Card, Notice, Owner, Pending, WebSearchStore};
use super::check::{check, CheckError, Classifier, PrivacyFilterClassifier};
use super::intent;
use crate::conductor::tokens::ExternalAccess;
use crate::providers::types::{GenerateOptions, GenerateRequest};

/// The Focus whose chat has web search: the QR chat.
pub const FOCUS_ID: &str = crate::persistence::persona_store::PLAIN_CHAT_FOCUS_ID;

/// The Tauri event that says a chat's card changed. It carries no text.
pub const CARD_EVENT: &str = "web-search-card";

const INTENT_TIMEOUT: Duration = Duration::from_secs(30);

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The local model call.
pub trait IntentModel: Send + Sync {
    /// The model's answer, or None on any failure.
    fn ask<'a>(&'a self, model_id: &'a str, prompt: String) -> BoxFuture<'a, Option<String>>;
}

/// What the store says about this user and Persona.
pub trait Sources: Send + Sync {
    /// The QR chat's external ceiling. None when it cannot be read.
    fn ceiling(&self) -> BoxFuture<'_, Option<ExternalAccess>>;
    /// The user's saved values. None when they cannot be read.
    fn saved_values(&self) -> BoxFuture<'_, Option<Vec<String>>>;
}

/// Whether the ceiling lets a search be offered. Unreadable counts as local only
/// (decisions.id=1007 addendum (c)).
pub fn search_allowed(ceiling: Option<ExternalAccess>) -> bool {
    matches!(ceiling, Some(c) if c != ExternalAccess::LocalOnly)
}

/// The line in place of a search that the ceiling does not allow, or None when it
/// does. A ceiling that cannot be read stops the search too, and says so: nobody
/// knows then whether searches are off (items.id=580 with 400).
pub fn held_back(ceiling: Option<ExternalAccess>) -> Option<Notice> {
    match ceiling {
        _ if search_allowed(ceiling) => None,
        None => Some(Notice::SettingUnreadable),
        Some(_) => Some(Notice::LocalOnly),
    }
}

/// The two values FOCUS_ID's setting can take, strictest first: searches are not
/// offered, or they are. The Focus's own model always runs on this computer, so this
/// is all its stored value decides (items.id=580 with 400). Held to search_allowed by
/// a test.
pub const OFFER_VALUES: [ExternalAccess; 2] =
    [ExternalAccess::LocalOnly, ExternalAccess::AnonymousRequired];

/// The check of one drafted or edited search, as the card it becomes.
pub async fn card_for(
    query: &str,
    edited: bool,
    sources: &dyn Sources,
    classifier: &dyn Classifier,
) -> Card {
    let Some(saved) = sources.saved_values().await else {
        return Card::Notice(Notice::CheckFailed);
    };
    match check(query, &saved, classifier).await {
        Ok(checked) => Card::offer(checked, edited),
        Err(CheckError::NotReady) => Card::Notice(Notice::CheckNotReady),
        Err(CheckError::Failed) => Card::Notice(Notice::CheckFailed),
    }
}

/// The card for a finished reply, or None for no card. `reply_model` is what
/// wrote the reply (model id, provider id).
pub async fn propose(
    user_turns: &[String],
    reply_model: (Option<&str>, Option<&str>),
    model: &dyn IntentModel,
    sources: &dyn Sources,
    classifier: &dyn Classifier,
) -> Option<Card> {
    let model_id = intent::detection_model(reply_model.0, reply_model.1)?;
    let prompt = intent::build_prompt(user_turns)?;
    let query = intent::parse(&model.ask(model_id, prompt).await?)?;
    if let Some(notice) = held_back(sources.ceiling().await) {
        return Some(Card::Notice(notice));
    }
    Some(card_for(&query, false, sources, classifier).await)
}

/// The app's sources.
pub struct DbSources {
    pub pool: sqlx::SqlitePool,
    pub user_id: String,
    pub persona_id: String,
    pub key_hex: Zeroizing<String>,
}

impl Sources for DbSources {
    fn ceiling(&self) -> BoxFuture<'_, Option<ExternalAccess>> {
        Box::pin(async move {
            crate::persistence::focus_settings_store::get_focus_settings(
                &self.pool,
                &self.persona_id,
                FOCUS_ID,
            )
            .await
            .ok()
            .flatten()
            .map(|settings| settings.max_permitted_tier)
        })
    }

    fn saved_values(&self) -> BoxFuture<'_, Option<Vec<String>>> {
        Box::pin(async move {
            crate::persistence::personal_store::list_active_fact_values(
                &self.user_id,
                &self.persona_id,
                &self.key_hex,
            )
            .await
            .ok()
        })
    }
}

/// The local model, asked as the reply was: the same model and context size, so
/// Ollama does not reload it.
pub struct LocalModel {
    pub pool: sqlx::SqlitePool,
}

impl IntentModel for LocalModel {
    fn ask<'a>(&'a self, model_id: &'a str, prompt: String) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let num_ctx =
                crate::conductor::executor::get_context_window(&self.pool, None, model_id).await;
            let request = GenerateRequest {
                provider_id: None,
                model_id: model_id.to_owned(),
                prompt,
                images: None,
                task_type: "creative_writing".to_owned(),
                stream: None,
                options: Some(GenerateOptions {
                    temperature: 0.0,
                    top_p: 0.9,
                    num_ctx,
                    num_predict: intent::NUM_PREDICT,
                }),
            };
            let client = crate::providers::ollama_client::OllamaClient::new();
            let answer = tokio::time::timeout(INTENT_TIMEOUT, client.generate(&request)).await;
            Some(answer.ok()?.ok()?.content)
        })
    }
}

/// What send_message hands over for the detection after its reply.
pub struct DetectionRequest {
    /// The store's epoch when the message arrived.
    pub epoch: u64,
    pub owner: Owner,
    pub user_turns: Vec<String>,
    pub key_hex: Zeroizing<String>,
    pub pool: sqlx::SqlitePool,
}

impl DetectionRequest {
    /// Start detection for the reply of `run_id`, which has been saved. `notify`
    /// is called when a card is up.
    pub fn start<N>(self, store: &'static WebSearchStore, run_id: String, notify: N)
    where
        N: FnOnce(&Owner) + Send + 'static,
    {
        let epoch = self.epoch;
        store.spawn_detection(epoch, async move {
            let producer = crate::persistence::output_store::get_producer_for_run(
                &self.owner.user_id,
                &self.owner.persona_id,
                &self.key_hex,
                &run_id,
            )
            .await
            .unwrap_or_default();
            let Some((model_id, provider_id)) = producer else {
                return;
            };
            let sources = DbSources {
                pool: self.pool.clone(),
                user_id: self.owner.user_id.clone(),
                persona_id: self.owner.persona_id.clone(),
                key_hex: self.key_hex,
            };
            let model = LocalModel { pool: self.pool };
            let card = propose(
                &self.user_turns,
                (model_id.as_deref(), provider_id.as_deref()),
                &model,
                &sources,
                &PrivacyFilterClassifier,
            )
            .await;
            if let Some(card) = card {
                let owner = self.owner.clone();
                if store.publish(epoch, self.owner, Pending { run_id, card }) {
                    notify(&owner);
                }
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::conductor::web_search::check::tests::Fake;
    use crate::conductor::web_search::check::Checked;
    use std::sync::Mutex;

    pub(crate) struct Model {
        pub answer: Option<&'static str>,
        pub asked: Mutex<Vec<(String, String)>>,
    }

    impl Model {
        pub(crate) fn says(answer: &'static str) -> Self {
            Model {
                answer: Some(answer),
                asked: Mutex::new(Vec::new()),
            }
        }
    }

    impl IntentModel for Model {
        fn ask<'a>(&'a self, model_id: &'a str, prompt: String) -> BoxFuture<'a, Option<String>> {
            self.asked
                .lock()
                .unwrap()
                .push((model_id.to_owned(), prompt));
            Box::pin(async move { self.answer.map(str::to_owned) })
        }
    }

    pub(crate) struct Fixed {
        pub ceiling: Option<ExternalAccess>,
        pub saved: Option<Vec<String>>,
    }

    impl Sources for Fixed {
        fn ceiling(&self) -> BoxFuture<'_, Option<ExternalAccess>> {
            Box::pin(async move { self.ceiling })
        }
        fn saved_values(&self) -> BoxFuture<'_, Option<Vec<String>>> {
            Box::pin(async move { self.saved.clone() })
        }
    }

    fn open() -> Fixed {
        Fixed {
            ceiling: Some(ExternalAccess::AnonymousRequired),
            saved: Some(Vec::new()),
        }
    }

    const REPLY: (Option<&str>, Option<&str>) = (Some("llama3.1:8b"), None);

    async fn run(
        model: &Model,
        sources: &Fixed,
        reply: (Option<&str>, Option<&str>),
    ) -> Option<Card> {
        let turns = vec!["gold price today?".to_owned()];
        propose(&turns, reply, model, sources, &Fake(Ok(vec![]))).await
    }

    #[tokio::test]
    async fn a_search_answer_becomes_an_offer_on_the_replys_own_model() {
        let model = Model::says("SEARCH: gold price today");
        let card = run(&model, &open(), REPLY).await;
        assert!(matches!(
            card,
            Some(Card::Offer { checked: Checked::Plain(q), edited: false, .. }) if q == "gold price today"
        ));
        assert_eq!(model.asked.lock().unwrap()[0].0, "llama3.1:8b");
    }

    #[tokio::test]
    async fn an_uncalibrated_or_missing_reply_model_is_never_asked() {
        for reply in [
            (Some("llama3.2:3b"), None),
            (Some("llama3.1:8b"), Some("hosted")),
            (None, None),
        ] {
            let model = Model::says("SEARCH: x");
            assert_eq!(run(&model, &open(), reply).await, None);
            assert!(model.asked.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn none_nonsense_and_failure_show_nothing() {
        for answer in [Some("NONE"), Some("I think so"), None] {
            let model = Model {
                answer,
                asked: Mutex::new(Vec::new()),
            };
            assert_eq!(run(&model, &open(), REPLY).await, None);
        }
    }

    #[tokio::test]
    async fn local_only_and_an_unreadable_ceiling_each_say_their_own_line() {
        for (ceiling, notice) in [
            (Some(ExternalAccess::LocalOnly), Notice::LocalOnly),
            (None, Notice::SettingUnreadable),
        ] {
            let sources = Fixed { ceiling, ..open() };
            let card = run(&Model::says("SEARCH: x y"), &sources, REPLY).await;
            assert_eq!(card, Some(Card::Notice(notice)));
        }
    }

    #[tokio::test]
    async fn unreadable_saved_values_or_a_missing_filter_offer_nothing() {
        let sources = Fixed {
            saved: None,
            ..open()
        };
        let card = run(&Model::says("SEARCH: x y"), &sources, REPLY).await;
        assert_eq!(card, Some(Card::Notice(Notice::CheckFailed)));
        let turns = vec!["look it up".to_owned()];
        let card = propose(
            &turns,
            REPLY,
            &Model::says("SEARCH: x y"),
            &open(),
            &Fake(Err(CheckError::NotReady)),
        )
        .await;
        assert_eq!(card, Some(Card::Notice(Notice::CheckNotReady)));
    }
}
