//! items.id=1098: the fixed set of made-up messages and searches, run through
//! the app's own indexer and search command on a real model. Ignored: it needs
//! an Ollama server holding the pinned search model, on a port that is not the
//! app's.
//!
//!   QR_SEARCH_OLLAMA_PORT=21498 QR_SEARCH_OLLAMA_PID=<pid> cargo test --lib chat_search::quality -- --ignored --nocapture
//!
//! It reads only tests/fixtures/chat_search_set.json and a scratch data root.

use std::collections::BTreeMap;
use std::time::Duration;

use sqlx::Connection;
use tauri::Manager;

use crate::auth::kdf::MASTER_KEY_LEN;
use crate::auth::registry::{key_hex, KeyRegistry};
use crate::chat_search::indexer::{Indexer, Tick, World};
use crate::commands::chat_search::{search_chat_meaning, MeaningState};
use crate::conductor::concurrency::ConductorScheduler;
use crate::persistence::{chat_store, message_store};
use crate::providers::ollama_client::OllamaClient;

const USER: &str = "quality-user";
const PERSONA: &str = "55555555-5555-4555-8555-555555555555";
const KEY: [u8; MASTER_KEY_LEN] = [0x5Au8; MASTER_KEY_LEN];

/// What the measurement found for the chosen model with pieces.
const FIRST_AT_LEAST: usize = 45;
const TOP_FIVE_AT_LEAST: usize = 55;
const LONG_AT_LEAST: usize = 9;

#[derive(serde::Deserialize)]
struct Set {
    /// (which message it answers, or "-", and its text)
    messages: Vec<(String, String)>,
    /// (kind, what is typed, the message meant)
    searches: Vec<(String, String, String)>,
}

#[tokio::test]
#[ignore = "needs a real search model at QR_SEARCH_OLLAMA_PORT"]
async fn the_fixed_set_through_the_apps_own_search() {
    let port: u16 = std::env::var("QR_SEARCH_OLLAMA_PORT")
        .expect("QR_SEARCH_OLLAMA_PORT")
        .parse()
        .expect("a port");
    assert!(
        port != 11434 && port != 21434,
        "not the app's or the system's port"
    );
    let set: Set =
        serde_json::from_str(include_str!("../../tests/fixtures/chat_search_set.json")).unwrap();

    let _lock = crate::test_support::ENV_MUTEX.lock().await;
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", dir.path());
    // The connection check passes only for the process named here.
    let server: u32 = std::env::var("QR_SEARCH_OLLAMA_PID")
        .expect("QR_SEARCH_OLLAMA_PID")
        .parse()
        .expect("a process id");
    crate::ollama_sidecar::force_sidecar_pid_for_test(server);
    let _port = crate::ollama_sidecar::ForcedPortGuard::set(port);

    let pool = crate::test_support::memory_pool_with_persona(USER, PERSONA).await;
    let app = crate::test_support::mock_app_with_registry(pool.clone());
    app.manage(OllamaClient::new());
    crate::test_support::populate_registry(&app.state::<KeyRegistry>(), USER, KEY).await;

    let key = key_hex(&KEY);
    chat_store::ensure_chat_and_bump_activity(USER, PERSONA, &key, "chat-1", None, None)
        .await
        .unwrap();
    let mut conn = message_store::open_messages_db(USER, PERSONA, &key)
        .await
        .unwrap();
    let mut id_of: BTreeMap<String, String> = BTreeMap::new();
    for (i, (answers, text)) in set.messages.iter().enumerate() {
        let id = format!("m{i:04}");
        if answers != "-" {
            id_of.insert(answers.clone(), id.clone());
        }
        sqlx::query(
            "INSERT INTO messages (id, context_key, sender, content, created_at)
             VALUES (?, 'chat-1', 'user', ?, '2026-12-01T00:00:00Z')",
        )
        .bind(id)
        .bind(text)
        .execute(&mut conn)
        .await
        .unwrap();
    }
    conn.close().await.unwrap();

    let started = std::time::Instant::now();
    let scheduler = ConductorScheduler::new();
    let keys = app.state::<KeyRegistry>();
    let world = World {
        pool: &pool,
        keys: &keys,
        scheduler: &scheduler,
        other_work: || false,
    };
    let mut indexer = Indexer::new(OllamaClient::new(), Duration::ZERO);
    loop {
        match indexer.step(&world).await {
            Tick::Indexed(_) => {}
            Tick::UpToDate => break,
            other => panic!("the indexer stopped: {other:?}"),
        }
    }
    println!(
        "indexed {} messages in {:.1} s",
        set.messages.len(),
        started.elapsed().as_secs_f32()
    );

    // (searches, first place, top five) per kind.
    let mut kinds: BTreeMap<&str, (usize, usize, usize)> = BTreeMap::new();
    for (kind, typed, meant) in &set.searches {
        let got = search_chat_meaning(
            PERSONA.to_owned(),
            typed.clone(),
            app.state(),
            app.state(),
            app.state(),
        )
        .await
        .unwrap();
        assert_eq!(got.state, MeaningState::Ok);
        assert_eq!(got.ready, got.total);
        let place = got.hits.iter().position(|h| h.message_id == id_of[meant]);
        let counts = kinds.entry(kind.as_str()).or_default();
        counts.0 += 1;
        counts.1 += usize::from(place == Some(0));
        counts.2 += usize::from(place.is_some_and(|p| p < 5));
        if place.is_none_or(|p| p >= 5) {
            println!("not in the top five: '{typed}' at {place:?}");
        }
    }
    crate::ollama_sidecar::force_trust_for_test(false);
    std::env::remove_var("QR_DATA_ROOT");

    let total = |f: fn(&(usize, usize, usize)) -> usize| kinds.values().map(f).sum::<usize>();
    let (searches, first, top) = (total(|c| c.0), total(|c| c.1), total(|c| c.2));
    let long: usize = kinds
        .iter()
        .filter(|(k, _)| k.contains("long"))
        .map(|(_, c)| c.2)
        .sum();
    for (kind, (n, f, t)) in &kinds {
        println!("{kind}: first {f}/{n}, top five {t}/{n}");
    }
    println!("all: first {first}/{searches}, top five {top}/{searches}, long {long}");
    assert!(first >= FIRST_AT_LEAST && top >= TOP_FIVE_AT_LEAST && long >= LONG_AT_LEAST);
}
