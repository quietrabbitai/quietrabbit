// items.id=263 U1: the engine, with a fake model.

use std::sync::Mutex;

use super::*;

/// Answers with a fixed text (or a fixed ending) and records what it was asked.
struct Fake {
    answer: fn() -> ModelAnswer,
    asked: Mutex<Vec<(String, String)>>,
}

impl Fake {
    fn new(answer: fn() -> ModelAnswer) -> Self {
        Self {
            answer,
            asked: Mutex::new(Vec::new()),
        }
    }
}

impl FactModel for Fake {
    fn answer<'a>(
        &'a self,
        model_id: &'a str,
        prompt: String,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, ModelAnswer> {
        self.asked
            .lock()
            .unwrap()
            .push((model_id.to_owned(), prompt));
        Box::pin(async move { (self.answer)() })
    }
}

fn text(s: &'static str) -> fn() -> ModelAnswer {
    // A fn pointer per answer: each test names its own.
    match s {
        "bath" => || {
            ModelAnswer::Text(
                r#"{"facts":[{"quote":"I live in Bath","label":"home city","value":"Bath","about":"the_user","when":"now"}]}"#
                    .to_owned(),
            )
        },
        "made_up" => || {
            ModelAnswer::Text(
                r#"{"facts":[{"quote":"I live in York","label":"home city","value":"York","about":"the_user","when":"now"}]}"#
                    .to_owned(),
            )
        },
        "empty" => || ModelAnswer::Text(r#"{"facts":[]}"#.to_owned()),
        "prose" => || ModelAnswer::Text("You live in Bath.".to_owned()),
        _ => unreachable!(),
    }
}

fn passage() -> Passage {
    Passage::from_user_text("Morning! I live in Bath and need a dentist.").unwrap()
}

async fn run(answer: fn() -> ModelAnswer) -> Outcome {
    propose_with(
        &passage(),
        "test-model",
        &Fake::new(answer),
        &CancellationToken::new(),
    )
    .await
}

#[tokio::test]
async fn a_fact_in_the_message_is_offered() {
    match run(text("bath")).await {
        Outcome::Facts { facts, not_saved } => {
            assert_eq!(facts.len(), 1);
            assert_eq!(facts[0].label, "location_city");
            assert_eq!(facts[0].value, "Bath");
            assert!(not_saved.is_empty());
        }
        other => panic!("{other:?}"),
    }
}

/// An unreadable answer is never "no facts": prose, a cut answer and a failed call
/// each say why; only a read, empty answer is NoFacts.
#[tokio::test]
async fn an_unreadable_answer_is_not_none() {
    assert_eq!(
        run(text("prose")).await,
        Outcome::Unreadable(Unreadable::Malformed)
    );
    assert_eq!(
        run(|| ModelAnswer::Cut).await,
        Outcome::Unreadable(Unreadable::Cut)
    );
    assert_eq!(
        run(|| ModelAnswer::Failed).await,
        Outcome::Unreadable(Unreadable::CallFailed)
    );
    assert_eq!(
        run(text("empty")).await,
        Outcome::NoFacts { not_saved: vec![] }
    );
}

#[tokio::test]
async fn a_value_not_in_the_message_is_not_offered() {
    assert_eq!(
        run(text("made_up")).await,
        Outcome::NoFacts { not_saved: vec![] }
    );
}

/// A cancelled request asks nothing, and a cancel during the call wins over its
/// answer.
#[tokio::test]
async fn a_cancelled_request_ends_as_cancelled() {
    let fake = Fake::new(text("bath"));
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        propose_with(&passage(), "m", &fake, &cancel).await,
        Outcome::Cancelled
    );
    assert!(fake.asked.lock().unwrap().is_empty());
    assert_eq!(run(|| ModelAnswer::Cancelled).await, Outcome::Cancelled);
}

/// The prompt holds the passage and nothing else of the chat: the user's words
/// with the quoted part cut out.
#[tokio::test]
async fn the_prompt_holds_the_users_own_words_only() {
    let fake = Fake::new(text("empty"));
    let said = Passage::from_user_text("I live in Bath.\n> Dana lives in York").unwrap();
    propose_with(&said, "m", &fake, &CancellationToken::new()).await;
    let asked = fake.asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].1.contains("I live in Bath."));
    assert!(!asked[0].1.contains("York"));
}

/// No model has passed the test, so the product answers NoModel for every chat and
/// asks nothing. A listed model would run; a cloud tag never would, listed or not.
#[tokio::test]
async fn only_a_tested_local_model_runs() {
    assert!(
        TESTED_MODELS.is_empty(),
        "add a model only with its U3 counts"
    );
    let fake = Fake::new(text("bath"));
    for chat_model in [Some("llama3.1:8b"), Some("llama3.2:3b"), None] {
        assert_eq!(
            propose(&passage(), chat_model, &fake, &CancellationToken::new()).await,
            Outcome::NoModel
        );
    }
    assert!(fake.asked.lock().unwrap().is_empty());
    let tested = ["llama3.1:8b", "gpt-oss:120b-cloud", "big:cloud"];
    assert_eq!(pick(&tested, Some("llama3.1:8b")), Some("llama3.1:8b"));
    assert_eq!(pick(&tested, Some("gpt-oss:120b-cloud")), None);
    assert_eq!(pick(&tested, Some("big:cloud")), None);
    assert_eq!(pick(&tested, Some("qwen2.5:7b")), None);
}

/// items.id=263 (task 228): the writing model of items.id=1105 (writing_profiles.json)
/// is never the engine's, even if a chat runs it and a later list names it: it serves
/// the Writing Assistant's drafts only, and a fact request must not load or hold it.
#[test]
fn the_writing_model_is_never_picked() {
    let profiles = crate::conductor::writing_profile::profiles();
    assert!(!profiles.is_empty(), "the bundled profiles are read");
    for p in profiles {
        let tag: &'static str = Box::leak(p.model_tag.clone().into_boxed_str());
        assert_eq!(pick(&[tag, "llama3.1:8b"], Some(tag)), None, "{tag}");
    }
    assert_eq!(
        pick(
            &["gemma4:12b-it-q4_K_M", "llama3.1:8b"],
            Some("llama3.1:8b")
        ),
        Some("llama3.1:8b")
    );
}

/// No hosted provider is reachable from the engine: its code names no provider
/// route and no other client than the bundled Ollama's.
#[test]
fn no_hosted_provider_is_reachable_from_the_engine() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/conductor/facts");
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.ends_with("_tests.rs") || name == "quality.rs" {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        let code: String = source
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .unwrap()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for banned in [
            "api_chat",
            "provider_registry",
            "providers::registry",
            "hosted",
            "reqwest",
            "HostedProvider",
            "cloud_chat",
            "provider_id: Some",
        ] {
            assert!(!code.contains(banned), "{name} names {banned}");
        }
        let clients = code.matches("OllamaClient::new()").count();
        assert_eq!(clients, usize::from(name == "mod.rs"), "{name}");
    }
}

/// A high-risk number is offered held, a secret never: the outcome names its kind.
#[tokio::test]
async fn a_secret_is_named_by_kind_and_never_offered() {
    let said =
        Passage::from_user_text("My password is Rm4!vexed99, my passport number is 123456789.")
            .unwrap();
    let fake = Fake::new(|| {
        ModelAnswer::Text(
            r#"{"facts":[
              {"quote":"My password is Rm4!vexed99","label":"password","value":"Rm4!vexed99","about":"the_user","when":"now"},
              {"quote":"my passport number is 123456789","label":"passport number","value":"123456789","about":"the_user","when":"now"}]}"#
                .to_owned(),
        )
    });
    match propose_with(&said, "m", &fake, &CancellationToken::new()).await {
        Outcome::Facts { facts, not_saved } => {
            assert_eq!(not_saved, vec![Kind::Password]);
            assert_eq!(facts.len(), 1);
            assert_eq!(facts[0].held, Some(Kind::Passport));
            assert!(facts.iter().all(|f| !f.value.contains("Rm4!")));
        }
        other => panic!("{other:?}"),
    }
}
