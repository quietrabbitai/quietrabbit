use super::*;
use crate::auth::registry::UnlockedKey;
use crate::providers::curated_models::{OCR_MODEL_TAG, PINNED_MODEL_DIGESTS, SEARCH_MODEL_TAG};
use crate::test_support::ENV_MUTEX;

const USER_PIN: &str = "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f";

fn key_for(user_id: &str) -> UnlockedKey {
    UnlockedKey {
        user_id: user_id.to_owned(),
        data_key: [7; 32],
        key_epoch: 1,
        sharing_private_key: [8; 32],
        unlocked_at: "2026-12-26T00:00:00Z".to_owned(),
    }
}

fn account() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn pins(name: &str) -> Vec<(String, String)> {
    vec![(name.to_owned(), USER_PIN.to_owned())]
}

fn user_pin() -> Option<Pin> {
    Some(Pin::User(USER_PIN.to_owned()))
}

/// The holder filled for a new account signed in to `registry`.
async fn signed_in(registry: &KeyRegistry, name: &str) -> String {
    let user = account();
    registry.replace(key_for(&user)).await;
    let ticket = registry.open_user_pins(&user).await.unwrap();
    fill(ticket, pins(name));
    user
}

#[tokio::test]
async fn an_empty_holder_answers_with_the_compiled_pins_only() {
    let _lock = ENV_MUTEX.lock().await;
    for &(tag, digest) in PINNED_MODEL_DIGESTS {
        assert_eq!(pin_for(tag), Some(Pin::Compiled(digest)), "{tag}");
    }
    assert_eq!(pin_for("mistral:7b"), None);
    assert_eq!(pin_for("LLAMA3.2:3B"), None);
}

#[tokio::test]
async fn an_added_model_is_found_under_any_spelling() {
    let _lock = ENV_MUTEX.lock().await;
    let registry = KeyRegistry::default();
    signed_in(&registry, "mistral:7b-Q4").await;
    for tag in ["mistral:7b-Q4", "mistral:7b-q4", "Mistral:7B-Q4"] {
        assert_eq!(pin_for(tag), user_pin(), "{tag}");
    }
    assert_eq!(pin_for("mistral:7b"), None);
    registry.clear().await;
}

#[tokio::test]
async fn a_compiled_pin_wins_over_a_user_row_of_the_same_name() {
    let _lock = ENV_MUTEX.lock().await;
    let registry = KeyRegistry::default();
    let user = account();
    registry.replace(key_for(&user)).await;
    let ticket = registry.open_user_pins(&user).await.unwrap();
    let names = ["llama3.2:3b", SEARCH_MODEL_TAG, OCR_MODEL_TAG];
    fill(ticket, names.iter().flat_map(|n| pins(n)));
    for name in names {
        let compiled = curated_models::pinned_digest(name).unwrap();
        assert_eq!(pin_for(name), Some(Pin::Compiled(compiled)), "{name}");
        // Another spelling gets neither pin, so it does not run.
        assert_eq!(pin_for(&name.to_ascii_uppercase()), None, "{name}");
    }
    registry.clear().await;
}

#[tokio::test]
async fn nothing_is_left_after_the_key_leaves() {
    let _lock = ENV_MUTEX.lock().await;
    let registry = KeyRegistry::default();

    // A lock, a sign-out and a key change all clear.
    signed_in(&registry, "mistral:7b").await;
    registry.clear().await;
    assert_eq!(pin_for("mistral:7b"), None);

    // Another account takes the slot.
    signed_in(&registry, "mistral:7b").await;
    registry.replace(key_for(&account())).await;
    assert_eq!(pin_for("mistral:7b"), None);

    // The same account signs in again: what it held is read again.
    let user = signed_in(&registry, "mistral:7b").await;
    registry.replace(key_for(&user)).await;
    assert_eq!(pin_for("mistral:7b"), None);
    registry.clear().await;
}

#[tokio::test]
async fn a_fill_that_finishes_after_the_key_left_is_dropped() {
    let _lock = ENV_MUTEX.lock().await;
    let registry = KeyRegistry::default();
    let first = account();
    registry.replace(key_for(&first)).await;
    let late = registry.open_user_pins(&first).await.unwrap();
    registry.clear().await;
    fill(late, pins("mistral:7b"));
    assert_eq!(pin_for("mistral:7b"), None, "after a lock");

    // And after another account signed in and filled its own.
    registry.replace(key_for(&first)).await;
    let late = registry.open_user_pins(&first).await.unwrap();
    signed_in(&registry, "phi4:latest").await;
    fill(late, pins("mistral:7b"));
    assert_eq!(pin_for("mistral:7b"), None, "another account");
    assert_eq!(pin_for("phi4:latest"), user_pin());
    registry.clear().await;
}

#[tokio::test]
async fn the_holder_is_opened_only_for_the_account_whose_key_is_in_the_slot() {
    let _lock = ENV_MUTEX.lock().await;
    let registry = KeyRegistry::default();
    let other = account();
    assert!(registry.open_user_pins(&other).await.is_none(), "no key");
    signed_in(&registry, "mistral:7b").await;
    assert!(registry.open_user_pins(&other).await.is_none());
    assert_eq!(pin_for("mistral:7b"), user_pin(), "the holder is untouched");
    registry.clear().await;
}

#[test]
fn a_log_line_shows_only_a_name_the_app_ships() {
    for &(tag, _) in PINNED_MODEL_DIGESTS {
        assert_eq!(log_name(tag), tag);
    }
    assert_eq!(log_name("mistral:7b"), "a model that is not built in");
}
