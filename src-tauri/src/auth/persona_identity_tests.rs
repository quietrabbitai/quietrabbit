use super::*;
use crate::auth::kdf;
use crate::auth::sharing_keypair as sk;
use crate::test_support::ENV_MUTEX;

struct Env {
    root: tempfile::TempDir,
    _lock: tokio::sync::MutexGuard<'static, ()>,
    saved_root: Option<String>,
    pool: sqlx::SqlitePool,
}

impl Drop for Env {
    fn drop(&mut self) {
        match &self.saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

async fn setup() -> Env {
    let lock = ENV_MUTEX.lock().await;
    let saved_root = std::env::var("QR_DATA_ROOT").ok();
    let root = tempfile::tempdir().unwrap();
    std::env::set_var("QR_DATA_ROOT", root.path());
    crate::persistence::migrations::migrate_shared_db()
        .await
        .unwrap();
    let pool =
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
            &crate::providers::utils::db_path_shared(),
        ))
        .await
        .unwrap();
    Env {
        root,
        _lock: lock,
        saved_root,
        pool,
    }
}

struct Account {
    id: String,
    key: String,
    sharing: [u8; 32],
}

async fn account(env: &Env, name: &str, fill: u8) -> Account {
    let id = uuid::Uuid::new_v4().to_string();
    let master = [fill; kdf::MASTER_KEY_LEN];
    let (_, public) = sk::derive_sharing_keypair(&master, &id, 1);
    crate::auth::user_store::create_user(
        &env.pool,
        &id,
        name,
        "user",
        false,
        b"test-salt",
        1024,
        1,
        1,
        public.as_bytes(),
    )
    .await
    .unwrap();
    Account {
        id,
        key: identity_store::hex_encode(&master),
        sharing: *public.as_bytes(),
    }
}

async fn sign_in(env: &Env, a: &Account) -> Identity {
    publish(&env.pool, &a.id, &a.key, &a.sharing, 1)
        .await
        .unwrap()
}

async fn state(env: &Env, me: &Account, peer: &Account) -> ContactState {
    contact_state(&env.pool, &me.id, &me.key, &peer.id)
        .await
        .unwrap()
}

async fn enter(
    env: &Env,
    me: &Account,
    peer: &Account,
    code: &str,
) -> Result<ContactState, IdentityError> {
    enter_code(&env.pool, &me.id, &me.key, &peer.id, code).await
}

#[test]
fn a_code_is_read_however_it_is_typed() {
    let code = code_of(&[7u8; 32]);
    assert_eq!(code.len(), 39);
    for typed in [
        code.clone(),
        code.to_uppercase(),
        code.replace(' ', ""),
        format!("  {}\n", code.replace(' ', "-")),
    ] {
        assert_eq!(parse_code(&typed).as_deref(), Some(code.as_str()));
    }
    for typed in [
        "",
        "abcd",
        &code[..38],
        &format!("{code}0"),
        &"g".repeat(32),
    ] {
        assert_eq!(parse_code(typed), None, "{typed}");
    }
}

#[tokio::test]
async fn the_identity_is_random_kept_and_one_per_account() {
    let env = setup().await;
    let a = account(&env, "Alice", 1).await;
    let b = account(&env, "Bob", 2).await;
    let first = sign_in(&env, &a).await;
    assert!(!first.replaced_previous);
    assert_eq!(sign_in(&env, &a).await.public_key(), first.public_key());
    assert_ne!(sign_in(&env, &b).await.public_key(), first.public_key());
}

#[tokio::test]
async fn nothing_is_trusted_before_a_code_and_a_code_may_come_first() {
    let env = setup().await;
    let a = account(&env, "Alice", 1).await;
    let b = account(&env, "Bob", 2).await;
    assert_eq!(state(&env, &a, &b).await, ContactState::Unchecked);

    // Bob makes their identity; Alice has the code before the key is shown.
    let bob = ensure_identity(&env.pool, &b.id, &b.key).await.unwrap();
    assert_eq!(
        enter(&env, &a, &b, &bob.code()).await.unwrap(),
        ContactState::Waiting
    );
    sign_in(&env, &b).await;
    assert_eq!(
        state(&env, &a, &b).await,
        ContactState::Trusted {
            identity: bob.public_key(),
            sharing_key: b.sharing
        }
    );
}

#[tokio::test]
async fn a_wrong_code_is_refused_and_leaves_an_earlier_check() {
    let env = setup().await;
    let a = account(&env, "Alice", 1).await;
    let b = account(&env, "Bob", 2).await;
    let bob = sign_in(&env, &b).await;
    let wrong = code_of(&[9u8; 32]);
    let refused = enter(&env, &a, &b, &wrong).await.unwrap_err();
    assert!(refused
        .to_string()
        .starts_with("That code doesn't match Bob's key."));
    assert_eq!(state(&env, &a, &b).await, ContactState::Unchecked);
    assert!(matches!(
        enter(&env, &a, &b, "1234").await,
        Err(IdentityError::IncompleteCode)
    ));
    assert!(matches!(
        enter(&env, &a, &a, &wrong).await,
        Err(IdentityError::OwnCode)
    ));

    enter(&env, &a, &b, &bob.code()).await.unwrap();
    enter(&env, &a, &b, &wrong).await.unwrap_err();
    assert!(matches!(
        state(&env, &a, &b).await,
        ContactState::Trusted { .. }
    ));
}

#[tokio::test]
async fn a_code_typed_first_that_the_key_does_not_match_is_a_mismatch() {
    let env = setup().await;
    let a = account(&env, "Alice", 1).await;
    let b = account(&env, "Bob", 2).await;
    enter(&env, &a, &b, &code_of(&[9u8; 32])).await.unwrap();
    sign_in(&env, &b).await;
    assert_eq!(state(&env, &a, &b).await, ContactState::Mismatch);
}

#[tokio::test]
async fn a_swapped_identity_or_sharing_key_in_shared_db_is_seen() {
    let env = setup().await;
    let a = account(&env, "Alice", 1).await;
    let b = account(&env, "Bob", 2).await;
    let bob = sign_in(&env, &b).await;
    enter(&env, &a, &b, &bob.code()).await.unwrap();
    let good = identity_store::published(&env.pool, &b.id)
        .await
        .unwrap()
        .unwrap();

    // Another sharing key beside Bob's identity.
    let mut edited = good.clone();
    edited.sharing = [5u8; 32];
    identity_store::put_published(&env.pool, &b.id, &edited)
        .await
        .unwrap();
    assert_eq!(state(&env, &a, &b).await, ContactState::KeyNotSigned);

    // A whole new identity, correctly signing its own key.
    let mallory = account(&env, "Mallory", 3).await;
    sign_in(&env, &mallory).await;
    let theirs = identity_store::published(&env.pool, &mallory.id)
        .await
        .unwrap()
        .unwrap();
    identity_store::put_published(&env.pool, &b.id, &theirs)
        .await
        .unwrap();
    assert_eq!(state(&env, &a, &b).await, ContactState::Changed);

    identity_store::put_published(&env.pool, &b.id, &good)
        .await
        .unwrap();
    assert!(matches!(
        state(&env, &a, &b).await,
        ContactState::Trusted { .. }
    ));
}

/// A new sharing key (a password change) needs no new check, and the old one
/// cannot be put back.
#[tokio::test]
async fn a_new_sharing_key_is_taken_and_an_older_one_is_not() {
    let env = setup().await;
    let a = account(&env, "Alice", 1).await;
    let b = account(&env, "Bob", 2).await;
    let bob = sign_in(&env, &b).await;
    enter(&env, &a, &b, &bob.code()).await.unwrap();
    let old = identity_store::published(&env.pool, &b.id)
        .await
        .unwrap()
        .unwrap();
    publish(&env.pool, &b.id, &b.key, &[8u8; 32], 2)
        .await
        .unwrap();
    assert_eq!(
        state(&env, &a, &b).await,
        ContactState::Trusted {
            identity: bob.public_key(),
            sharing_key: [8u8; 32]
        }
    );
    identity_store::put_published(&env.pool, &b.id, &old)
        .await
        .unwrap();
    assert_eq!(state(&env, &a, &b).await, ContactState::KeyNotSigned);
}

/// integration_keys.db set aside as damaged: a new identity, no check left on
/// either side, and both are told.
#[tokio::test]
async fn a_set_aside_keys_database_makes_a_new_identity_that_both_sides_see() {
    let env = setup().await;
    let a = account(&env, "Alice", 1).await;
    let b = account(&env, "Bob", 2).await;
    let alice = sign_in(&env, &a).await;
    let bob = sign_in(&env, &b).await;
    enter(&env, &a, &b, &bob.code()).await.unwrap();
    enter(&env, &b, &a, &alice.code()).await.unwrap();

    let dir = env.root.path().join("users").join(&b.id);
    std::fs::rename(
        dir.join("integration_keys.db"),
        dir.join("integration_keys.db.damaged-e1"),
    )
    .unwrap();

    let new_bob = sign_in(&env, &b).await;
    assert_ne!(new_bob.public_key(), bob.public_key());
    assert!(new_bob.replaced_previous, "Bob is told");
    assert_eq!(state(&env, &b, &a).await, ContactState::Unchecked);
    assert_eq!(state(&env, &a, &b).await, ContactState::Changed);
    enter(&env, &a, &b, &new_bob.code()).await.unwrap();
    assert!(matches!(
        state(&env, &a, &b).await,
        ContactState::Trusted { .. }
    ));
}
