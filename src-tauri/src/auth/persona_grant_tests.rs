use super::*;
use crate::auth::kdf;
use crate::auth::persona_identity::check_each_other_for_test;
use crate::auth::persona_sharing::{accept_persona_share, send_persona_share};
use crate::persistence::persona_store;
use crate::persona_view_sync::engine::accept_persona_view_share;
use crate::test_support::ENV_MUTEX;

struct Env {
    _root: tempfile::TempDir,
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

struct Account {
    id: String,
    key: String,
    secret: StaticSecret,
    persona: String,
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
        _root: root,
        _lock: lock,
        saved_root,
        pool,
    }
}

async fn account(env: &Env, name: &str, fill: u8) -> Account {
    let id = uuid::Uuid::new_v4().to_string();
    let master = [fill; kdf::MASTER_KEY_LEN];
    let (secret, public) = sharing_keypair::derive_sharing_keypair(&master, &id, 1);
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
    let key = hex_encode(&master);
    let persona = uuid::Uuid::new_v4().to_string();
    persona_store::create_persona(&env.pool, &persona, "P", "personal", &id, &key, None)
        .await
        .unwrap();
    Account {
        id,
        key,
        secret,
        persona,
    }
}

async fn check(env: &Env, a: &Account, b: &Account) {
    check_each_other_for_test(&env.pool, &a.id, &a.key, &b.id, &b.key).await;
}

async fn send(env: &Env, from: &Account, to: &Account, share_type: ShareType) -> String {
    send_persona_share(
        &env.pool,
        &from.id,
        &from.persona,
        &from.key,
        &to.id,
        share_type,
    )
    .await
    .unwrap()
}

/// Accepts by the path of `share_type`; the refusal as it is shown.
async fn accept(env: &Env, me: &Account, share: &str, share_type: ShareType) -> Result<(), String> {
    match share_type {
        ShareType::Synced => accept_persona_share(&env.pool, share, &me.id, &me.key, &me.secret)
            .await
            .map(drop)
            .map_err(|e| e.to_string()),
        ShareType::ViewOnly => {
            accept_persona_view_share(&env.pool, share, &me.id, &me.key, &me.secret)
                .await
                .map_err(|e| e.to_string())
        }
    }
}

async fn status(env: &Env, share: &str) -> String {
    sqlx::query_scalar("SELECT status FROM pending_persona_shares WHERE id = ?")
        .bind(share)
        .fetch_one(&env.pool)
        .await
        .unwrap()
}

async fn set_column(env: &Env, share: &str, column: &str, value: &str) {
    sqlx::query(&format!(
        "UPDATE pending_persona_shares SET {column} = ? WHERE id = ?"
    ))
    .bind(value)
    .bind(share)
    .execute(&env.pool)
    .await
    .unwrap();
}

const TYPES: [ShareType; 2] = [ShareType::Synced, ShareType::ViewOnly];
const NOT_SIGNED: &str = "This share wasn't signed by Alice, so it wasn't accepted.";

#[tokio::test]
async fn a_grant_is_held_until_the_senders_code_is_entered() {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    for (n, share_type) in TYPES.into_iter().enumerate() {
        let bob = account(&env, &format!("Bob{n}"), 10 + n as u8).await;
        check(&env, &alice, &bob).await;
        let share = send(&env, &alice, &bob, share_type).await;
        // Bob forgets the check.
        let mut keys = identity_store::open(&bob.id, &bob.key).await.unwrap();
        sqlx::query("DELETE FROM identity_contacts")
            .execute(&mut keys)
            .await
            .unwrap();
        drop(keys);

        assert_eq!(
            accept(&env, &bob, &share, share_type).await.unwrap_err(),
            "Waiting for Alice's code. You can accept this share after you enter it."
        );
        assert_eq!(status(&env, &share).await, "pending");

        check(&env, &alice, &bob).await;
        accept(&env, &bob, &share, share_type).await.unwrap();
        assert_eq!(status(&env, &share).await, "accepted");
        let mut keys = identity_store::open(&bob.id, &bob.key).await.unwrap();
        let record = identity_store::share_conn(&mut keys, &share)
            .await
            .unwrap()
            .unwrap();
        assert!(!record.owner);
        assert_eq!(record.peer_user_id, alice.id);
        assert_eq!(record.share_type, share_type.as_str());
        assert_eq!(record.persona_id.is_some(), share_type == ShareType::Synced);
    }
}

/// shared.db can be edited: what the signature covers cannot.
#[tokio::test]
async fn a_changed_row_fails_the_signature() {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    let bob = account(&env, "Bob", 2).await;
    check(&env, &alice, &bob).await;

    // A view-only grant turned into a copy, and a copy into view only.
    for share_type in TYPES {
        let other = match share_type {
            ShareType::Synced => ShareType::ViewOnly,
            ShareType::ViewOnly => ShareType::Synced,
        };
        let share = send(&env, &alice, &bob, share_type).await;
        set_column(&env, &share, "share_type", other.as_str()).await;
        assert_eq!(
            accept(&env, &bob, &share, other).await.unwrap_err(),
            NOT_SIGNED
        );

        // The same envelope under another share's id.
        let share = send(&env, &alice, &bob, share_type).await;
        let moved = uuid::Uuid::new_v4().to_string();
        set_column(&env, &share, "id", &moved).await;
        assert_eq!(
            accept(&env, &bob, &moved, share_type).await.unwrap_err(),
            NOT_SIGNED
        );
    }
}

/// Someone who can write shared.db knows Alice's public identity and Bob's
/// sharing key, and seals a grant that names Alice.
#[tokio::test]
async fn a_forged_grant_is_refused() {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    let bob = account(&env, "Bob", 2).await;
    let mallory = account(&env, "Mallory", 3).await;
    check(&env, &alice, &bob).await;
    let identity = |a: &Account| {
        let (pool, id, key) = (env.pool.clone(), a.id.clone(), a.key.clone());
        async move {
            persona_identity::ensure_identity(&pool, &id, &key)
                .await
                .unwrap()
        }
    };
    let alice_public = identity(&alice).await.public_key();
    let bob_public = identity(&bob).await.public_key();
    let mallory_identity = identity(&mallory).await;
    let bob_sharing = PublicKey::from(&bob.secret).to_bytes();

    for claimed in [alice_public, mallory_identity.public_key()] {
        let share = send(&env, &alice, &bob, ShareType::Synced).await;
        let content = "{}".to_owned();
        let signature = mallory_identity.sign(
            &Terms {
                share_id: &share,
                share_type: ShareType::Synced,
                sender_identity: &claimed,
                recipient_identity: &bob_public,
                recipient_sharing_key: &bob_sharing,
                share_key: &[9; 32],
                content: &content,
            }
            .bytes(),
        );
        let forged = SignedGrant {
            sender_identity: hex_encode(&claimed),
            recipient_identity: hex_encode(&bob_public),
            share_key: hex_encode(&[9; 32]),
            content,
            signature: hex_encode(&signature),
        };
        let envelope = sharing_keypair::encrypt_to_public_key(
            &bob_sharing,
            &serde_json::to_vec(&forged).unwrap(),
        )
        .unwrap();
        set_column(&env, &share, "encrypted_payload", &hex_encode(&envelope)).await;
        assert_eq!(
            accept(&env, &bob, &share, ShareType::Synced)
                .await
                .unwrap_err(),
            NOT_SIGNED
        );
        assert_eq!(status(&env, &share).await, "pending");
    }
}

#[tokio::test]
async fn an_unsigned_older_grant_and_a_changed_code_are_refused() {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    let bob = account(&env, "Bob", 2).await;
    let mallory = account(&env, "Mallory", 3).await;
    check(&env, &alice, &bob).await;
    check(&env, &mallory, &bob).await;

    for share_type in TYPES {
        let share = send(&env, &alice, &bob, share_type).await;
        set_column(&env, &share, "payload_schema_version", "1.1").await;
        assert_eq!(
            accept(&env, &bob, &share, share_type).await.unwrap_err(),
            "This share was made by an older version and can't be used. Ask Alice to share it \
             again."
        );
    }

    let share = send(&env, &alice, &bob, ShareType::Synced).await;
    let theirs = identity_store::published(&env.pool, &mallory.id)
        .await
        .unwrap()
        .unwrap();
    identity_store::put_published(&env.pool, &alice.id, &theirs)
        .await
        .unwrap();
    assert!(accept(&env, &bob, &share, ShareType::Synced)
        .await
        .unwrap_err()
        .starts_with("Alice's code has changed."));
    assert_eq!(status(&env, &share).await, "pending");
}

/// The recipient's keys database was set aside after the grant was made.
#[tokio::test]
async fn a_grant_for_an_earlier_identity_of_the_recipient_is_refused() {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    let bob = account(&env, "Bob", 2).await;
    check(&env, &alice, &bob).await;
    let share = send(&env, &alice, &bob, ShareType::Synced).await;
    let mut keys = identity_store::open(&bob.id, &bob.key).await.unwrap();
    for table in ["identity_key", "identity_contacts"] {
        sqlx::query(&format!("DELETE FROM {table}"))
            .execute(&mut keys)
            .await
            .unwrap();
    }
    drop(keys);
    check(&env, &alice, &bob).await;
    assert_eq!(
        accept(&env, &bob, &share, ShareType::Synced)
            .await
            .unwrap_err(),
        "This share was made for your earlier code. Ask Alice to share it again."
    );
}

/// shared.db can be set back to pending: the grant is not taken twice.
#[tokio::test]
async fn an_accepted_grant_is_not_taken_again() {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    let bob = account(&env, "Bob", 2).await;
    check(&env, &alice, &bob).await;
    for share_type in TYPES {
        let share = send(&env, &alice, &bob, share_type).await;
        accept(&env, &bob, &share, share_type).await.unwrap();
        set_column(&env, &share, "status", "pending").await;
        assert_eq!(
            accept(&env, &bob, &share, share_type).await.unwrap_err(),
            "This share has already been accepted."
        );
    }
}

async fn run_sql(pool: &sqlx::SqlitePool, sql: &str) {
    sqlx::query(sql).execute(pool).await.unwrap();
}

const BREAK_ACCEPT: &str = "CREATE TRIGGER fail_accept BEFORE UPDATE OF status \
     ON pending_persona_shares BEGIN SELECT RAISE(ABORT, 'disk said no'); END";

/// A failure after the share was filed leaves it pending: it can be tried
/// again, and once it has worked it is not taken a second time.
#[tokio::test]
async fn a_synced_accept_that_failed_can_be_tried_again() {
    failed_accept_can_be_tried_again(ShareType::Synced).await;
}

#[tokio::test]
async fn a_view_only_accept_that_failed_can_be_tried_again() {
    failed_accept_can_be_tried_again(ShareType::ViewOnly).await;
}

async fn failed_accept_can_be_tried_again(share_type: ShareType) {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    let bob = account(&env, "Bob", 2).await;
    check(&env, &alice, &bob).await;
    let share = send(&env, &alice, &bob, share_type).await;

    run_sql(&env.pool, BREAK_ACCEPT).await;
    let failed = accept(&env, &bob, &share, share_type).await.unwrap_err();
    assert!(failed.contains("disk said no"), "{failed}");
    assert_eq!(status(&env, &share).await, "pending");
    run_sql(&env.pool, "DROP TRIGGER fail_accept").await;

    accept(&env, &bob, &share, share_type).await.unwrap();
    assert_eq!(status(&env, &share).await, "accepted");

    set_column(&env, &share, "status", "pending").await;
    assert_eq!(
        accept(&env, &bob, &share, share_type).await.unwrap_err(),
        "This share has already been accepted."
    );
}

async fn keys_sql(me: &Account, sql: &str) {
    let mut keys = identity_store::open(&me.id, &me.key).await.unwrap();
    sqlx::query(sql).execute(&mut keys).await.unwrap();
}

async fn record(me: &Account, share: &str) -> ShareRecord {
    let mut keys = identity_store::open(&me.id, &me.key).await.unwrap();
    identity_store::share_conn(&mut keys, share)
        .await
        .unwrap()
        .unwrap()
}

async fn personas_of(env: &Env, me: &Account) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM user_personas WHERE user_id = ?")
        .bind(&me.id)
        .fetch_one(&env.pool)
        .await
        .unwrap()
}

async fn contact(me: &Account, persona: &str) {
    crate::persistence::entity_store::create_entity(
        &me.id,
        persona,
        &me.key,
        "person",
        "Contact",
        &[],
        None,
        None,
    )
    .await
    .unwrap();
}

async fn entities(me: &Account, persona: &str) -> i64 {
    let mut conn = crate::persistence::personal_store::open_personal_db(&me.id, persona, &me.key)
        .await
        .unwrap();
    sqlx::query_scalar("SELECT COUNT(*) FROM entities")
        .fetch_one(&mut conn)
        .await
        .unwrap()
}

/// The write between the record and shared.db, the Persona's registry entry.
#[tokio::test]
async fn a_synced_accept_that_failed_at_the_registry_makes_one_persona() {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    let bob = account(&env, "Bob", 2).await;
    contact(&alice, &alice.persona).await;
    check(&env, &alice, &bob).await;
    let share = send(&env, &alice, &bob, ShareType::Synced).await;
    let before = personas_of(&env, &bob).await;

    keys_sql(
        &bob,
        "CREATE TRIGGER fail_registry BEFORE INSERT ON persona_registry \
         BEGIN SELECT RAISE(ABORT, 'disk said no'); END",
    )
    .await;
    accept(&env, &bob, &share, ShareType::Synced)
        .await
        .unwrap_err();
    let filed = record(&bob, &share).await;
    assert!(filed.accept_completed_at.is_none());
    assert_eq!(personas_of(&env, &bob).await, before);
    keys_sql(&bob, "DROP TRIGGER fail_registry").await;

    accept(&env, &bob, &share, ShareType::Synced).await.unwrap();
    let done = record(&bob, &share).await;
    assert!(done.accept_completed_at.is_some());
    assert_eq!(done.persona_id, filed.persona_id);
    assert_eq!(personas_of(&env, &bob).await, before + 1);
    assert_eq!(entities(&bob, &done.persona_id.unwrap()).await, 1);
}

/// A stop after shared.db and before the mark, then shared.db set back: the
/// accept goes through again and brings nothing back.
#[tokio::test]
async fn an_unmarked_accept_tried_again_imports_nothing() {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    let bob = account(&env, "Bob", 2).await;
    contact(&alice, &alice.persona).await;
    check(&env, &alice, &bob).await;
    let share = send(&env, &alice, &bob, ShareType::Synced).await;
    accept(&env, &bob, &share, ShareType::Synced).await.unwrap();
    let persona = record(&bob, &share).await.persona_id.unwrap();
    let personas = personas_of(&env, &bob).await;
    // What the recipient did with the copy since.
    let mut conn =
        crate::persistence::personal_store::open_personal_db(&bob.id, &persona, &bob.key)
            .await
            .unwrap();
    sqlx::query("DELETE FROM entities")
        .execute(&mut conn)
        .await
        .unwrap();
    drop(conn);

    keys_sql(
        &bob,
        "UPDATE persona_share_keys SET accept_completed_at = NULL",
    )
    .await;
    set_column(&env, &share, "status", "pending").await;
    // A retry that fails leaves the Persona's name where it was.
    run_sql(&env.pool, BREAK_ACCEPT).await;
    accept(&env, &bob, &share, ShareType::Synced)
        .await
        .unwrap_err();
    run_sql(&env.pool, "DROP TRIGGER fail_accept").await;
    let mut keys = crate::persistence::persona_registry_store::open(&bob.id, &bob.key)
        .await
        .unwrap();
    assert!(
        crate::persistence::persona_registry_store::get_conn(&mut keys, &persona)
            .await
            .unwrap()
            .is_some()
    );
    drop(keys);
    accept(&env, &bob, &share, ShareType::Synced).await.unwrap();

    assert_eq!(entities(&bob, &persona).await, 0);
    assert_eq!(personas_of(&env, &bob).await, personas);
    assert_eq!(status(&env, &share).await, "accepted");
}

#[tokio::test]
async fn an_unfinished_record_is_checked_before_it_is_taken_up() {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    let bob = account(&env, "Bob", 2).await;
    check(&env, &alice, &bob).await;
    for share_type in TYPES {
        for (change, refusal) in [
            // An update was applied, so it was accepted.
            ("last_sequence = 1", "This share has already been accepted."),
            ("share_key = zeroblob(32)", NOT_SIGNED),
            ("peer_user_id = 'someone'", NOT_SIGNED),
        ] {
            let share = send(&env, &alice, &bob, share_type).await;
            run_sql(&env.pool, BREAK_ACCEPT).await;
            accept(&env, &bob, &share, share_type).await.unwrap_err();
            run_sql(&env.pool, "DROP TRIGGER fail_accept").await;
            keys_sql(
                &bob,
                &format!("UPDATE persona_share_keys SET {change} WHERE share_id = '{share}'"),
            )
            .await;
            assert_eq!(
                accept(&env, &bob, &share, share_type).await.unwrap_err(),
                refusal,
                "{change}"
            );
            assert_eq!(status(&env, &share).await, "pending");
        }
    }
}

/// The sign-in pull of an accepted share marks one the accept did not.
#[tokio::test]
async fn the_pull_marks_an_accept_that_stopped_before_its_mark() {
    let env = setup().await;
    let alice = account(&env, "Alice", 1).await;
    let bob = account(&env, "Bob", 2).await;
    check(&env, &alice, &bob).await;
    for share_type in TYPES {
        let share = send(&env, &alice, &bob, share_type).await;
        accept(&env, &bob, &share, share_type).await.unwrap();
        keys_sql(
            &bob,
            "UPDATE persona_share_keys SET accept_completed_at = NULL",
        )
        .await;
        match share_type {
            ShareType::Synced => {
                crate::persona_sync::engine::pull_all_accepted_shares_on_login(
                    &env.pool, &bob.id, &bob.key,
                )
                .await
            }
            ShareType::ViewOnly => {
                crate::persona_view_sync::engine::pull_all_accepted_view_shares_on_login(
                    &env.pool, &bob.id, &bob.key,
                )
                .await
            }
        }
        assert!(record(&bob, &share).await.accept_completed_at.is_some());
    }
}
