// Engine tests (items.id=630 stage C). Every test builds a real account in a
// tempdir: shared.db with a wrapper, and real encrypted databases and blobs
// under the account directory. Crashes are simulated with FaultPoint, which
// leaves state exactly as a dead process would.

use std::sync::Mutex;

use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection};

use super::*;
use crate::auth::epoch_guard;
use crate::auth::registry::{key_hex, GroupKeyRegistry, UnlockedKey};
use crate::auth::subkeys::encode_hex;
use crate::persistence::{migrations, personal_store};
use crate::provider_credentials::session::ConnectSessions;
use crate::test_support::ENV_MUTEX;

const USER: &str = "rot-user";
const PASSWORD: &[u8] = b"correct horse";
const NEW_PASSWORD: &[u8] = b"battery staple";
const PERSONA: &str = "persona-a";
const SMALL_KDF: KdfParams = KdfParams {
    memory_kib: 1024,
    iterations: 1,
    parallelism: 1,
};

/// A file the fixture created and what it holds, for before/after checks.
#[derive(Clone)]
struct Expected {
    rel_path: String,
    /// For a database, the marker row text. For a blob, its plaintext.
    content: Vec<u8>,
}

struct Fixture {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    _tempdir: tempfile::TempDir,
    saved_root: Option<String>,
    pool: sqlx::SqlitePool,
    user_dir: PathBuf,
    dek: SecretBytes,
    recovery_entropy: SecretBytes,
    expected: Vec<Expected>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        epoch_guard::clear_resident_for(USER);
        match &self.saved_root {
            Some(v) => std::env::set_var("QR_DATA_ROOT", v),
            None => std::env::remove_var("QR_DATA_ROOT"),
        }
    }
}

async fn populate_registry(registry: &KeyRegistry, user: &str, dek: [u8; 32], epoch: u64) {
    let (sharing_private, _) = sharing_keypair::derive_sharing_keypair(&dek, user, epoch);
    registry
        .replace(UnlockedKey {
            user_id: user.to_owned(),
            data_key: dek,
            key_epoch: epoch,
            sharing_private_key: sharing_private.to_bytes(),
            unlocked_at: crate::providers::utils::now(),
        })
        .await;
}

async fn mark_db(path: &Path, key: &str, text: &str) {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .pragma("key", format!("\"x'{key}'\""))
        .pragma("cipher_compatibility", "4")
        .connect()
        .await
        .unwrap();
    sqlx::query("CREATE TABLE IF NOT EXISTS qr_marker (v TEXT)")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("INSERT INTO qr_marker (v) VALUES (?)")
        .bind(text)
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
}

async fn read_marker(path: &Path, key: &str) -> Option<String> {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .pragma("key", format!("\"x'{key}'\""))
        .pragma("cipher_compatibility", "4")
        .connect()
        .await
        .ok()?;
    let v = sqlx::query_scalar("SELECT v FROM qr_marker LIMIT 1")
        .fetch_one(&mut conn)
        .await
        .ok();
    let _ = conn.close().await;
    v
}

impl Fixture {
    async fn new() -> Fixture {
        let lock = ENV_MUTEX.lock().await;
        clear_last_progress();
        let saved_root = std::env::var("QR_DATA_ROOT").ok();
        let tempdir = tempfile::tempdir().unwrap();
        std::env::set_var("QR_DATA_ROOT", tempdir.path());
        migrations::migrate_shared_db().await.unwrap();
        let pool =
            sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
                &crate::providers::utils::db_path_shared(),
            ))
            .await
            .unwrap();

        // The account: real wrapper at epoch 1 under PASSWORD.
        let salt = kdf::generate_salt().unwrap();
        let pk = kdf::derive_password_key(PASSWORD, &salt, 1024, 1, 1).unwrap();
        let material = data_key::create_account_key_material(USER, &pk).unwrap();
        let (_, sharing_pub) = sharing_keypair::derive_sharing_keypair(&material.dek, USER, 1);
        user_store::create_user_with_wrapper(
            &pool,
            USER,
            "Rotator",
            "admin",
            true,
            &salt,
            1024,
            1,
            1,
            sharing_pub.as_bytes(),
            &material.wrapper,
        )
        .await
        .unwrap();
        epoch_guard::set_resident(USER, 1);

        let user_dir = tempdir.path().join("users").join(USER);
        let mut fx = Fixture {
            _lock: lock,
            _tempdir: tempdir,
            saved_root,
            pool,
            user_dir,
            dek: material.dek.clone(),
            recovery_entropy: material.recovery_entropy.clone(),
            expected: Vec::new(),
        };
        fx.populate().await;
        fx
    }

    /// Real databases of every kind and some blobs, all under the epoch-1 DEK.
    async fn populate(&mut self) {
        let hex = key_hex(&self.dek);
        migrations::migrate_keys_db(USER, &hex).await.unwrap();
        migrations::migrate_tier3_cookies_db(USER, &hex)
            .await
            .unwrap();
        migrations::migrate_personal_db(USER, PERSONA, &hex)
            .await
            .unwrap();
        migrations::migrate_outputs_db(USER, PERSONA, &hex)
            .await
            .unwrap();
        migrations::migrate_messages_db(USER, PERSONA, &hex)
            .await
            .unwrap();
        migrations::migrate_domain_context_db(USER, PERSONA, "focus-1", &hex)
            .await
            .unwrap();
        migrations::migrate_plan_state_db(USER, PERSONA, "focus-1", "topic-1", &hex)
            .await
            .unwrap();
        migrations::migrate_view_cache_db(USER, "share-1", &hex)
            .await
            .unwrap();

        let inv = io::inventory(&self.user_dir).await.unwrap();
        for item in &inv.items {
            if let ItemTarget::Db(t) = &item.target {
                let key = io::db_key_for(t, &self.dek, USER, 1).unwrap();
                let text = format!("marker:{}", item.rel_path);
                mark_db(&item.abs_path, &key, &text).await;
                self.expected.push(Expected {
                    rel_path: item.rel_path.clone(),
                    content: text.into_bytes(),
                });
            }
        }

        for (output, version, text) in [
            ("out-1", 1, "first document"),
            ("out-1", 2, "second version, retained"),
            ("out-2", 1, "another document"),
        ] {
            let path = ingest_blob::ingest_blob_path(USER, PERSONA, output, version).unwrap();
            ingest_blob::write_encrypted_blob(
                &path,
                &self.dek,
                USER,
                PERSONA,
                output,
                version,
                &std::sync::Arc::new(text.as_bytes().to_vec()),
            )
            .await
            .unwrap();
            self.expected.push(Expected {
                rel_path: format!("personas/{PERSONA}/ingested_documents/{output}/v{version}.enc"),
                content: text.as_bytes().to_vec(),
            });
        }
        // A stale .tmp from an earlier interrupted write: old-key ciphertext.
        let stale = ingest_blob::stale_tmp_path(
            &ingest_blob::ingest_blob_path(USER, PERSONA, "out-1", 1).unwrap(),
        );
        std::fs::write(stale, b"stale old ciphertext").unwrap();
    }

    fn env(&self) -> RotationEnv<'_> {
        let mut env = RotationEnv::new(&self.pool, USER, self.user_dir.clone());
        env.kdf = SMALL_KDF;
        env
    }

    async fn rotate(&self, request: RotationRequest) -> Result<RotationOutcome, RotationError> {
        run_rotation(&self.env(), &self.dek, 1, request).await
    }

    async fn rotate_with_fault(
        &self,
        fault: FaultPoint,
        request: RotationRequest,
    ) -> Result<RotationOutcome, RotationError> {
        let mut env = self.env();
        env.faults = vec![fault];
        run_rotation(&env, &self.dek, 1, request).await
    }

    /// The public key of this account's recovery phrase: what a restore
    /// derives from the typed words.
    fn recovery_public_key(&self) -> [u8; 32] {
        *data_key::derive_recovery_keypair(&self.recovery_entropy, USER)
            .1
            .as_bytes()
    }

    fn change_password() -> RotationRequest {
        RotationRequest::PasswordChange {
            new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
        }
    }

    async fn wrapper(&self) -> user_store::WrapperState {
        user_store::get_key_wrapper_state(&self.pool, USER)
            .await
            .unwrap()
            .unwrap()
    }

    /// The DEK a login with `password` would get from the LIVE wrapper.
    async fn unlock_live(&self, password: &[u8]) -> Result<SecretBytes, DataKeyError> {
        let state = self.wrapper().await;
        let (salt, m, i, p) = user_store::get_salt_params(&self.pool, USER)
            .await
            .unwrap()
            .unwrap();
        let pk = kdf::derive_password_key(password, &salt, m, i, p).unwrap();
        data_key::unwrap_dek(
            &pk,
            &state.wrapper.password_wrap,
            USER,
            state.wrapper.key_epoch,
            state.wrapper.format_version,
        )
    }

    /// Every recorded file opens under `dek` at `epoch` with its content.
    async fn assert_all_under(&self, dek: &[u8; 32], epoch: u64) {
        for e in &self.expected {
            let abs = self.user_dir.join(&e.rel_path);
            match io::target_for_rel_path(&e.rel_path).unwrap() {
                ItemTarget::Db(t) => {
                    let key = io::db_key_for(&t, dek, USER, epoch).unwrap();
                    assert_eq!(
                        read_marker(&abs, &key).await.as_deref().map(str::as_bytes),
                        Some(e.content.as_slice()),
                        "{} must open under epoch {epoch} with its content",
                        e.rel_path
                    );
                    io::verify_db_key(&abs, &key).await.unwrap();
                }
                ItemTarget::Blob(b) => {
                    assert!(
                        ingest_blob::blob_opens_under(
                            &abs,
                            USER,
                            &b.persona_id,
                            &b.output_id,
                            b.version,
                            dek,
                            epoch
                        )
                        .await
                        .unwrap(),
                        "{} must open under epoch {epoch}",
                        e.rel_path
                    );
                }
            }
        }
    }

    /// No recorded file opens under `dek` at `epoch`.
    async fn assert_none_under(&self, dek: &[u8; 32], epoch: u64) {
        for e in &self.expected {
            let abs = self.user_dir.join(&e.rel_path);
            match io::target_for_rel_path(&e.rel_path).unwrap() {
                ItemTarget::Db(t) => {
                    let key = io::db_key_for(&t, dek, USER, epoch).unwrap();
                    assert!(
                        !io::db_opens_under(&abs, &key).await,
                        "{} must NOT open under epoch {epoch}",
                        e.rel_path
                    );
                }
                ItemTarget::Blob(b) => {
                    assert!(
                        !ingest_blob::blob_opens_under(
                            &abs,
                            USER,
                            &b.persona_id,
                            &b.output_id,
                            b.version,
                            dek,
                            epoch
                        )
                        .await
                        .unwrap(),
                        "{} must NOT open under epoch {epoch}",
                        e.rel_path
                    );
                }
            }
        }
    }

    async fn assert_no_leftovers(&self) {
        let inv = io::inventory(&self.user_dir).await.unwrap();
        assert!(inv.sidecars.is_empty(), "sidecars: {:?}", inv.sidecars);
        assert!(inv.stale_tmp.is_empty(), "stale tmp: {:?}", inv.stale_tmp);
    }

    /// After a refusal nothing was cleaned up either: only the .tmp the
    /// fixture planted may remain.
    async fn assert_no_leftovers_except_the_planted_tmp(&self) {
        let inv = io::inventory(&self.user_dir).await.unwrap();
        assert!(inv.sidecars.is_empty(), "sidecars: {:?}", inv.sidecars);
        assert_eq!(inv.stale_tmp.len(), 1, "the planted .tmp is still there");
    }

    /// Resume the pending rotation the way an unlock with the NEW password
    /// would.
    /// The pending rotation's new data key, as an unlock with the NEW password
    /// finds it.
    async fn pending_new_dek(&self) -> Zeroizing<[u8; 32]> {
        let pending = user_store::get_pending_rotation(&self.pool, USER)
            .await
            .unwrap()
            .expect("a rotation must be pending");
        let pk = kdf::derive_password_key(
            NEW_PASSWORD,
            pending.salt.as_ref().unwrap(),
            pending.kdf_memory_kib.unwrap(),
            pending.kdf_iterations.unwrap(),
            pending.kdf_parallelism.unwrap(),
        )
        .unwrap();
        new_dek_from_staged_password(&pending, USER, &pk).unwrap()
    }

    async fn resume_with_new_password(&self) -> Result<ResumeOutcome, RotationError> {
        let pending = user_store::get_pending_rotation(&self.pool, USER)
            .await
            .unwrap()
            .expect("a rotation must be pending");
        let pk = kdf::derive_password_key(
            NEW_PASSWORD,
            pending.salt.as_ref().unwrap(),
            pending.kdf_memory_kib.unwrap(),
            pending.kdf_iterations.unwrap(),
            pending.kdf_parallelism.unwrap(),
        )
        .unwrap();
        let new_dek = new_dek_from_staged_password(&pending, USER, &pk)?;
        resume_rotation(&self.env(), &pending, new_dek, Credential::Password(&pk)).await
    }
}

/// The whole account after a completed rotation to epoch 2 under NEW_PASSWORD.
async fn assert_completed(fx: &Fixture, new_dek: &[u8; 32]) {
    let state = fx.wrapper().await;
    assert_eq!(state.wrapper.key_epoch, 2);
    assert_eq!(state.pending_rotation, None);
    assert!(user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .is_none());
    let live = fx.unlock_live(NEW_PASSWORD).await.unwrap();
    assert_eq!(*live, *new_dek);
    assert!(
        fx.unlock_live(PASSWORD).await.is_err(),
        "the old password must open nothing current"
    );
    fx.assert_all_under(new_dek, 2).await;
    fx.assert_none_under(&fx.dek, 1).await;
    fx.assert_no_leftovers().await;
    assert!(!epoch_guard::is_rotating());
}

// ---------------------------------------------------------------------------
// The three rotations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn password_change_rekeys_everything_and_the_old_password_opens_nothing() {
    let fx = Fixture::new().await;
    assert!(fx.expected.len() >= 11, "fixture covers every kind of file");
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();

    assert_eq!((outcome.from_epoch, outcome.to_epoch), (1, 2));
    assert_eq!(outcome.kind, RotationKind::PasswordChange);
    assert_ne!(*outcome.new_dek, *fx.dek, "a NEW random data key");
    assert_completed(&fx, &outcome.new_dek).await;

    // The committed rotation keeps no secrets.
    let done = user_store::get_rotation(&fx.pool, &outcome.rotation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.state, RotationState::Committed);
    assert!(done.old_dek_under_new.is_none() && done.password_wrap.is_none());
    assert!(done.recovery_seal.is_none() && done.salt.is_none());

    // The sharing keypair moved to the new epoch and was published.
    let (_, expected_public) = sharing_keypair::derive_sharing_keypair(&outcome.new_dek, USER, 2);
    assert_eq!(
        sharing_keypair::get_public_key(&fx.pool, USER)
            .await
            .unwrap(),
        Some(*expected_public.as_bytes())
    );
    assert_eq!(outcome.new_sharing_public_key, *expected_public.as_bytes());
    assert_ne!(
        outcome.old_sharing_public_key,
        Some(outcome.new_sharing_public_key)
    );
    let (epoch,): (i64,) =
        sqlx::query_as("SELECT key_epoch FROM user_sharing_keys WHERE user_id = ?")
            .bind(USER)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(epoch, 2);

    // The ordinary stores open the rotated account once the new epoch is
    // registered, and the old DEK no longer opens them.
    epoch_guard::set_resident(USER, 2);
    let new_hex = key_hex(&outcome.new_dek);
    assert!(personal_store::open_personal_db(USER, PERSONA, &new_hex)
        .await
        .is_ok());
    assert!(
        personal_store::open_personal_db(USER, PERSONA, &key_hex(&fx.dek))
            .await
            .is_err()
    );
    let blob = ingest_blob::ingest_blob_path(USER, PERSONA, "out-1", 2).unwrap();
    assert_eq!(
        ingest_blob::read_encrypted_blob(&blob, &outcome.new_dek, USER, PERSONA, "out-1", 2)
            .await
            .unwrap(),
        b"second version, retained"
    );
}

#[tokio::test]
async fn the_recovery_phrase_survives_a_password_change() {
    let fx = Fixture::new().await;
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();

    // The OLD phrase still unseals the NEW epoch's seal.
    let state = fx.wrapper().await;
    let (secret, public) = data_key::derive_recovery_keypair(&fx.recovery_entropy, USER);
    assert_eq!(public.as_bytes(), &state.wrapper.recovery_public_key);
    let unsealed = data_key::unseal_dek_with_recovery_key(
        &secret,
        &state.wrapper.recovery_seal,
        USER,
        state.wrapper.key_epoch,
        state.wrapper.format_version,
    )
    .unwrap();
    assert_eq!(*unsealed, *outcome.new_dek);
}

#[tokio::test]
async fn a_new_phrase_revokes_the_old_words_and_keeps_the_password() {
    let fx = Fixture::new().await;
    let new_entropy = data_key::generate_recovery_entropy().unwrap();
    let outcome = fx
        .rotate(RotationRequest::NewPhrase {
            password: Zeroizing::new(PASSWORD.to_vec()),
            recovery_entropy: new_entropy.clone(),
        })
        .await
        .unwrap();
    assert_eq!(outcome.kind, RotationKind::NewPhrase);

    // Same password, new key.
    let live = fx.unlock_live(PASSWORD).await.unwrap();
    assert_eq!(*live, *outcome.new_dek);
    fx.assert_all_under(&outcome.new_dek, 2).await;
    fx.assert_none_under(&fx.dek, 1).await;
    fx.assert_no_leftovers().await;

    let state = fx.wrapper().await;
    let w = &state.wrapper;
    // The old words derive a different public key than the stored one, and
    // cannot unseal the new seal.
    let (old_secret, old_public) = data_key::derive_recovery_keypair(&fx.recovery_entropy, USER);
    assert_ne!(old_public.as_bytes(), &w.recovery_public_key);
    assert!(data_key::unseal_dek_with_recovery_key(
        &old_secret,
        &w.recovery_seal,
        USER,
        w.key_epoch,
        w.format_version
    )
    .is_err());
    // The new words do.
    let (new_secret, new_public) = data_key::derive_recovery_keypair(&new_entropy, USER);
    assert_eq!(new_public.as_bytes(), &w.recovery_public_key);
    let unsealed = data_key::unseal_dek_with_recovery_key(
        &new_secret,
        &w.recovery_seal,
        USER,
        w.key_epoch,
        w.format_version,
    )
    .unwrap();
    assert_eq!(*unsealed, *outcome.new_dek);
}

#[tokio::test]
async fn restore_rotates_exactly_like_a_password_change() {
    let fx = Fixture::new().await;
    // The caller recovered the old DEK by unsealing with the typed words.
    let state = fx.wrapper().await;
    let (secret, _) = data_key::derive_recovery_keypair(&fx.recovery_entropy, USER);
    let recovered = data_key::unseal_dek_with_recovery_key(
        &secret,
        &state.wrapper.recovery_seal,
        USER,
        1,
        state.wrapper.format_version,
    )
    .unwrap();
    let outcome = run_rotation(
        &fx.env(),
        &recovered,
        1,
        RotationRequest::Restore {
            new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
            recovery_public_key: fx.recovery_public_key(),
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.kind, RotationKind::Restore);
    assert_completed(&fx, &outcome.new_dek).await;
}

// -- the sharing identity (items.id=1038, decisions.id=1015) ----------------

async fn identity_of(fx: &Fixture, dek: &[u8; 32]) -> [u8; 32] {
    crate::auth::persona_identity::ensure_identity(&fx.pool, USER, &key_hex(dek))
        .await
        .unwrap()
        .public_key()
}

async fn identity_survives(fx: &Fixture, before: [u8; 32], new_dek: &[u8; 32]) {
    assert_eq!(identity_of(fx, new_dek).await, before);
}

#[tokio::test]
async fn the_sharing_identity_survives_a_password_change() {
    let fx = Fixture::new().await;
    let before = identity_of(&fx, &fx.dek).await;
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    epoch_guard::set_resident(USER, 2);
    identity_survives(&fx, before, &outcome.new_dek).await;
}

#[tokio::test]
async fn the_sharing_identity_survives_a_new_recovery_phrase() {
    let fx = Fixture::new().await;
    let before = identity_of(&fx, &fx.dek).await;
    let outcome = fx
        .rotate(RotationRequest::NewPhrase {
            password: Zeroizing::new(PASSWORD.to_vec()),
            recovery_entropy: data_key::generate_recovery_entropy().unwrap(),
        })
        .await
        .unwrap();
    epoch_guard::set_resident(USER, 2);
    identity_survives(&fx, before, &outcome.new_dek).await;
}

#[tokio::test]
async fn the_sharing_identity_survives_a_restore_by_phrase() {
    let fx = Fixture::new().await;
    let before = identity_of(&fx, &fx.dek).await;
    let state = fx.wrapper().await;
    let (secret, _) = data_key::derive_recovery_keypair(&fx.recovery_entropy, USER);
    let recovered = data_key::unseal_dek_with_recovery_key(
        &secret,
        &state.wrapper.recovery_seal,
        USER,
        1,
        state.wrapper.format_version,
    )
    .unwrap();
    let outcome = run_rotation(
        &fx.env(),
        &recovered,
        1,
        RotationRequest::Restore {
            new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
            recovery_public_key: fx.recovery_public_key(),
        },
    )
    .await
    .unwrap();
    epoch_guard::set_resident(USER, 2);
    identity_survives(&fx, before, &outcome.new_dek).await;
}

#[tokio::test]
async fn a_forged_recovered_key_cannot_start_a_restore() {
    let fx = Fixture::new().await;
    // A forged seal yields some key that is not the account's.
    let forged = data_key::generate_dek().unwrap();
    let err = run_rotation(
        &fx.env(),
        &forged,
        1,
        RotationRequest::Restore {
            new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
            recovery_public_key: fx.recovery_public_key(),
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, RotationError::DatabaseUnreadable { .. }),
        "{err:?}"
    );
    // Nothing changed.
    assert_eq!(fx.wrapper().await.pending_rotation, None);
    fx.assert_all_under(&fx.dek, 1).await;
    assert!(!epoch_guard::is_rotating());
}

#[tokio::test]
async fn a_completed_rotation_ends_the_session_and_clears_the_registry() {
    // items.id=778: after a rotation nothing is resident. The registry's key,
    // the resident epoch and the pending slots are gone, and the gate is idle.
    let fx = Fixture::new().await;
    let registry = KeyRegistry::default();
    populate_registry(&registry, USER, *fx.dek, 1).await;
    registry
        .set_pending_new_phrase(crate::auth::registry::NewPhraseSlot {
            user_id: USER.to_owned(),
            entropy: data_key::generate_recovery_entropy().unwrap(),
            confirm_positions: vec![1, 2, 3],
            failed_confirmations: 0,
        })
        .await;
    let mut env = fx.env();
    env.registry = Some(&registry);
    run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap();

    assert!(!registry.is_occupied().await);
    assert!(registry.with_key(|k| k.key_epoch).await.is_none());
    assert!(registry.take_pending_new_phrase().await.is_none());
    assert_eq!(epoch_guard::resident_epoch(USER), None);
    assert!(crate::auth::writer_gate::is_idle(USER));
    assert!(!epoch_guard::is_rotating_for(USER), "the flag is released");
}

#[tokio::test]
async fn the_sharing_hook_runs_while_the_flag_is_held_and_before_the_registry_is_cleared() {
    let fx = Fixture::new().await;
    let registry = KeyRegistry::default();
    populate_registry(&registry, USER, *fx.dek, 1).await;
    *HOOK_OBSERVATION.lock().unwrap() = None;
    let mut env = fx.env();
    env.registry = Some(&registry);
    run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap();
    assert_eq!(
        *HOOK_OBSERVATION.lock().unwrap(),
        Some(HookObservation {
            rotating: true,
            registry_occupied: true
        }),
        "the hook sees the rotating flag and the (old) key still resident"
    );
    assert!(
        !registry.is_occupied().await,
        "and the clear comes after it"
    );
}

#[tokio::test]
async fn a_failure_after_promotion_ends_the_session() {
    // After promotion the data is on the new key: the resident (old) key is
    // stale, so the session ends (items.id=778 amendment).
    let fx = Fixture::new().await;
    let registry = KeyRegistry::default();
    populate_registry(&registry, USER, *fx.dek, 1).await;
    let mut env = fx.env();
    env.registry = Some(&registry);
    env.faults = vec![FaultPoint::FailAfterPromote];
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::NeedsResume { .. }), "{err:?}");
    assert!(!registry.is_occupied().await);
}

#[tokio::test]
async fn a_rollback_before_promotion_keeps_the_session() {
    let fx = Fixture::new().await;
    let registry = KeyRegistry::default();
    populate_registry(&registry, USER, *fx.dek, 1).await;
    let mut env = fx.env();
    env.registry = Some(&registry);
    env.faults = vec![FaultPoint::FailAfterItemCommitted(0)];
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::RolledBack { .. }), "{err:?}");
    assert!(registry.is_occupied().await, "a rollback changes nothing");
    assert_eq!(registry.with_key(|k| k.key_epoch).await, Some(1));
}

// ---------------------------------------------------------------------------
// A second session locks on the epoch change
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_second_session_locks_when_the_epoch_changes() {
    let fx = Fixture::new().await;
    // This process stands in for the OTHER session: it holds the old key.
    let other = KeyRegistry::default();
    populate_registry(&other, USER, *fx.dek, 1).await;

    // The rotation is done by "another process": no registry swap here.
    fx.rotate(Fixture::change_password()).await.unwrap();

    assert!(matches!(
        epoch_guard::ensure_current(USER).await,
        Err(epoch_guard::KeyEpochError::Changed {
            held: 1,
            current: Some(2)
        })
    ));
    // A store open refuses with the epoch error, not a confusing decrypt one.
    assert!(matches!(
        personal_store::open_personal_db(USER, PERSONA, &key_hex(&fx.dek)).await,
        Err(personal_store::PersonalStoreError::KeyEpoch(_))
    ));
    // And the periodic check locks the session.
    idle_timeout_check(&fx, &other).await;
    assert!(
        !other.is_occupied().await,
        "the stale session must be locked"
    );
}

async fn idle_timeout_check(fx: &Fixture, registry: &KeyRegistry) {
    crate::auth::idle_timeout::run_periodic_check(
        &fx.pool,
        registry,
        &GroupKeyRegistry::default(),
        &ConnectSessions::default(),
    )
    .await;
}

#[tokio::test]
async fn background_checks_stand_down_while_a_rotation_runs() {
    let fx = Fixture::new().await;
    // A session whose key would normally be locked (epoch mismatch).
    let session = KeyRegistry::default();
    populate_registry(&session, USER, *fx.dek, 1).await;
    fx.rotate(Fixture::change_password()).await.unwrap();

    let guard = epoch_guard::begin_rotation(USER).unwrap();
    idle_timeout_check(&fx, &session).await;
    assert!(
        session.is_occupied().await,
        "no lock decision is taken mid-rotation"
    );
    drop(guard);
    idle_timeout_check(&fx, &session).await;
    assert!(!session.is_occupied().await);
}

#[tokio::test]
async fn the_idle_check_stands_down_while_the_writer_gate_drains() {
    // items.id=778: a drain can wait minutes for a reply to finish; the
    // periodic check must not lock the session out from under it.
    let fx = Fixture::new().await;
    let session = KeyRegistry::default();
    populate_registry(&session, USER, *fx.dek, 1).await;
    fx.rotate(Fixture::change_password()).await.unwrap();

    let drain = crate::auth::writer_gate::begin_drain(USER).unwrap();
    idle_timeout_check(&fx, &session).await;
    assert!(
        session.is_occupied().await,
        "no lock decision is taken while the gate drains"
    );
    drop(drain);
    idle_timeout_check(&fx, &session).await;
    assert!(!session.is_occupied().await);
}

// ---------------------------------------------------------------------------
// Progress and the rotating flag
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<(ProgressEvent, bool)>>,
}

impl ProgressSink for Recorder {
    fn emit(&self, event: &ProgressEvent) {
        self.events
            .lock()
            .unwrap()
            .push((event.clone(), epoch_guard::is_rotating_for(USER)));
    }
}

#[tokio::test]
async fn progress_is_reported_in_order_in_bytes_with_no_paths_and_the_flag_held() {
    let fx = Fixture::new().await;
    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    let outcome = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap();

    let events = recorder.events.lock().unwrap();
    let phases: Vec<Phase> = events.iter().map(|(e, _)| e.phase).collect();
    assert_eq!(phases.first(), Some(&Phase::Preparing));
    assert_eq!(phases.last(), Some(&Phase::Complete));
    let rekeying = phases.iter().filter(|p| **p == Phase::Rekeying).count();
    assert_eq!(rekeying, fx.expected.len());
    let verifying = phases.iter().position(|p| *p == Phase::Verifying).unwrap();
    let finishing = phases.iter().position(|p| *p == Phase::Finishing).unwrap();
    assert!(verifying < finishing);
    assert!(phases[..verifying].iter().all(|p| *p != Phase::Complete));

    // Preparing comes before the account is inventoried, so it has no counts
    // (items.id=780); every later event counts bytes against the same total.
    assert_eq!((events[0].0.current, events[0].0.total), (None, None));
    let total = events[1].0.total.unwrap();
    assert!(total > 0);
    let mut last = 0;
    for (e, _) in events.iter().skip(1) {
        assert_eq!(e.total, Some(total));
        let current = e.current.unwrap();
        assert!(current >= last && current <= total);
        last = current;
    }
    for (e, rotating) in events.iter() {
        assert_eq!(e.rotation_id, outcome.rotation_id);
        assert!(*rotating, "every event is emitted with the flag held");
        if let Some(m) = &e.message {
            assert!(
                !m.contains(PERSONA) && !m.contains('/') && !m.contains(".db"),
                "labels carry no paths or ids: {m}"
            );
        }
    }
    assert_eq!(events.last().unwrap().0.current, Some(total));
}

#[tokio::test]
async fn a_fresh_fixture_starts_with_no_remembered_progress() {
    // items.id=824: a rotation on the default sink leaves its last event in a
    // process-wide static, so the next test to take ENV_MUTEX would read it
    // (get_rotation_status reports it as last_outcome). A new fixture clears it.
    {
        let fx = Fixture::new().await;
        fx.rotate(Fixture::change_password()).await.unwrap();
        assert_eq!(last_progress().map(|e| e.phase), Some(Phase::Complete));
    }
    let _fx = Fixture::new().await;
    assert!(last_progress().is_none());
}

#[tokio::test]
async fn preparing_is_reported_before_preflight_and_a_refusal_closes_it() {
    // items.id=780: the overlay must be up for the whole of preflight, so
    // Preparing is emitted before it. Proof: a refusal that preflight alone
    // produces (no room for the largest file) still leaves a Preparing event
    // ahead of it, and NotStarted closes the report with nothing staged.
    let fx = Fixture::new().await;
    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    env.free_space = |_| Some(10);
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(
        matches!(err, RotationError::InsufficientSpace { .. }),
        "{err:?}"
    );

    {
        let events = recorder.events.lock().unwrap();
        let phases: Vec<Phase> = events.iter().map(|(e, _)| e.phase).collect();
        assert_eq!(phases, vec![Phase::Preparing, Phase::NotStarted]);
        for (e, rotating) in events.iter() {
            assert_eq!((e.current, e.total), (None, None));
            assert!(*rotating, "both are emitted with the flag held");
            assert_eq!(e.rotation_id, events[0].0.rotation_id);
        }
    }
    assert!(
        user_store::get_key_wrapper_state(&fx.pool, USER)
            .await
            .unwrap()
            .unwrap()
            .pending_rotation
            .is_none(),
        "nothing was staged"
    );
    fx.assert_all_under(&fx.dek, 1).await;
}

#[test]
fn only_a_large_database_is_an_opaque_step() {
    let item = |is_blob: bool, bytes: u64| RotationItem {
        rel_path: "x".to_owned(),
        is_blob,
        state: RotationState::Pending,
        bytes,
        error: None,
    };
    assert!(is_opaque_step(&item(false, OPAQUE_STEP_MIN_BYTES)));
    assert!(!is_opaque_step(&item(false, OPAQUE_STEP_MIN_BYTES - 1)));
    assert!(!is_opaque_step(&item(true, OPAQUE_STEP_MIN_BYTES * 8)));
}

#[tokio::test]
async fn stores_and_a_second_rotation_are_refused_while_one_runs() {
    let fx = Fixture::new().await;
    let guard = epoch_guard::begin_rotation(USER).unwrap();
    assert!(matches!(
        personal_store::open_personal_db(USER, PERSONA, &key_hex(&fx.dek)).await,
        Err(personal_store::PersonalStoreError::KeyEpoch(
            epoch_guard::KeyEpochError::Rotating
        ))
    ));
    let err = fx.rotate(Fixture::change_password()).await.unwrap_err();
    assert!(matches!(err, RotationError::RotationInProgress), "{err:?}");
    drop(guard);
    fx.assert_all_under(&fx.dek, 1).await;
}

// ---------------------------------------------------------------------------
// Preflight: refusals leave the account untouched
// ---------------------------------------------------------------------------

async fn assert_untouched(fx: &Fixture) {
    assert_eq!(fx.wrapper().await.pending_rotation, None);
    assert_eq!(fx.wrapper().await.wrapper.key_epoch, 1);
    assert!(user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .is_none());
    fx.assert_all_under(&fx.dek, 1).await;
    assert!(!epoch_guard::is_rotating());
}

#[tokio::test]
async fn an_unrecognised_encrypted_file_stops_the_rotation_before_anything_changes() {
    let fx = Fixture::new().await;
    std::fs::write(fx.user_dir.join("personas/persona-a/mystery.db"), b"?").unwrap();
    let err = fx.rotate(Fixture::change_password()).await.unwrap_err();
    assert!(
        matches!(&err, RotationError::UnknownEncryptedFile(p) if p.ends_with("mystery.db")),
        "{err:?}"
    );
    assert_untouched(&fx).await;
}

#[tokio::test]
async fn a_quarantined_sidecar_left_behind_does_not_block_a_rotation() {
    // AUTH-5: a sidecar that settle_stale_sidecars moved aside and never
    // removed (a crash between its renames) must not stop later rotations.
    let fx = Fixture::new().await;
    let leftover = fx
        .user_dir
        .join(format!("personas/{PERSONA}/personal.db-wal.quarantined"));
    std::fs::write(&leftover, b"stale wal bytes").unwrap();
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
    // Left alone: it is not ours to re-key or delete.
    assert_eq!(std::fs::read(&leftover).unwrap(), b"stale wal bytes");
}

#[tokio::test]
async fn operating_system_litter_does_not_block_a_rotation() {
    // AUTH-8: thumbnail caches and AppleDouble files beside the account's
    // own files must not stop a rotation, and are left untouched.
    let fx = Fixture::new().await;
    let litter = [
        "Thumbs.db".to_owned(),
        format!("personas/{PERSONA}/._personal.db"),
        format!("personas/{PERSONA}/Thumbs.db"),
        format!("personas/{PERSONA}/ingested_documents/out-1/._v1.enc"),
        format!("personas/{PERSONA}/ingested_documents/out-1/.DS_Store"),
    ];
    for rel in &litter {
        std::fs::write(fx.user_dir.join(rel), b"litter").unwrap();
    }
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
    for rel in &litter {
        assert_eq!(std::fs::read(fx.user_dir.join(rel)).unwrap(), b"litter");
    }
}

#[tokio::test]
async fn a_rotation_that_requires_a_closed_gate_waits_for_the_writers() {
    use crate::auth::writer_gate::{self, Kind};
    let fx = Fixture::new().await;
    let mut env = fx.env();
    env.require_closed_gate = true;

    // The caller forgot to drain: refused, nothing changed.
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::GateNotClosed), "{err:?}");
    assert_untouched(&fx).await;

    // Drained and closed, but a writer still holds a lease: refused with the
    // count, nothing changed.
    let lease = writer_gate::acquire(USER, Kind::Command).unwrap();
    let drain = writer_gate::begin_drain(USER).unwrap();
    assert!(drain
        .close(std::time::Duration::from_millis(20))
        .await
        .is_err());
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::ActiveRuns(1)), "{err:?}");
    assert_untouched(&fx).await;

    // Writer done, gate closed and empty: the rotation runs.
    drop(lease);
    drain
        .close(std::time::Duration::from_millis(20))
        .await
        .unwrap();
    run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap();
    drop(drain);
    assert!(writer_gate::is_idle(USER));
}

#[tokio::test]
async fn too_little_disk_space_blocks_the_rotation() {
    let fx = Fixture::new().await;
    let mut env = fx.env();
    env.free_space = |_| Some(10);
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(
        matches!(err, RotationError::InsufficientSpace { .. }),
        "{err:?}"
    );
    assert_untouched(&fx).await;

    env.free_space = |_| None;
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::FreeSpaceUnknown), "{err:?}");
    assert_untouched(&fx).await;
}

#[tokio::test]
async fn a_stale_epoch_is_refused() {
    let fx = Fixture::new().await;
    let err = run_rotation(&fx.env(), &fx.dek, 5, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::EpochChanged), "{err:?}");
    assert_untouched(&fx).await;
}

#[tokio::test]
async fn a_restore_needs_the_database_that_proves_the_key() {
    let fx = Fixture::new().await;
    for e in &fx.expected {
        if e.rel_path.ends_with(".db") {
            std::fs::remove_file(fx.user_dir.join(&e.rel_path)).unwrap();
        }
    }
    let err = run_rotation(
        &fx.env(),
        &fx.dek,
        1,
        RotationRequest::Restore {
            new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
            recovery_public_key: fx.recovery_public_key(),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, RotationError::NoProofDatabase), "{err:?}");
}

#[tokio::test]
async fn a_database_held_by_something_else_stops_the_rotation_untouched() {
    let fx = Fixture::new().await;
    // Another connection takes personal.db's exclusive lock and keeps it.
    let personal_rel = "personas/persona-a/personal.db";
    let target = match io::target_for_rel_path(personal_rel).unwrap() {
        ItemTarget::Db(t) => t,
        _ => unreachable!(),
    };
    let key = io::db_key_for(&target, &fx.dek, USER, 1).unwrap();
    let mut holder = SqliteConnectOptions::new()
        .filename(fx.user_dir.join(personal_rel))
        .create_if_missing(false)
        .pragma("key", format!("\"x'{}'\"", key.as_str()))
        .pragma("cipher_compatibility", "4")
        .pragma("locking_mode", "EXCLUSIVE")
        .connect()
        .await
        .unwrap();
    sqlx::query("BEGIN EXCLUSIVE")
        .execute(&mut holder)
        .await
        .unwrap();

    let err = fx.rotate(Fixture::change_password()).await.unwrap_err();
    assert!(
        matches!(&err, RotationError::Busy { rel_path } if rel_path == personal_rel),
        "{err:?}"
    );
    holder.close().await.unwrap();
    // Nothing was staged, moved or deleted.
    assert_untouched(&fx).await;
    fx.assert_no_leftovers_except_the_planted_tmp().await;
    // Once the other use ends, the same rotation goes through.
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
}

// ---------------------------------------------------------------------------
// Bounded retry of transient failures (items.id=778, decisions.id=896 point 7)
// ---------------------------------------------------------------------------

fn no_wait() -> [std::time::Duration; REKEY_ATTEMPTS - 1] {
    [std::time::Duration::ZERO; REKEY_ATTEMPTS - 1]
}

#[test]
fn only_a_busy_file_or_a_stuck_sidecar_is_transient() {
    assert!(RotationError::Busy {
        rel_path: "x".into()
    }
    .is_transient(false));
    assert!(RotationError::LeftoverSidecar {
        rel_path: "x".into()
    }
    .is_transient(false));
    assert!(
        RotationError::Io(std::io::Error::from(std::io::ErrorKind::WouldBlock)).is_transient(false)
    );
    assert!(
        !RotationError::Io(std::io::Error::from(std::io::ErrorKind::NotFound)).is_transient(false)
    );
    for hard in [
        RotationError::EpochChanged,
        RotationError::Item {
            rel_path: "x".into(),
            detail: "y".into(),
        },
        RotationError::DatabaseUnreadable {
            rel_path: "x".into(),
            detail: "y".into(),
        },
        RotationError::ActiveRuns(1),
    ] {
        assert!(!hard.is_transient(false), "{hard:?}");
    }
}

#[tokio::test]
async fn a_transient_failure_is_retried_and_the_rotation_completes() {
    let fx = Fixture::new().await;
    let mut env = fx.env();
    env.retry_backoff = no_wait();
    // Item 1 is busy on its first four attempts and fine on the fifth.
    env.transient_failures = Some((1, std::sync::atomic::AtomicUsize::new(REKEY_ATTEMPTS - 1)));
    let outcome = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
}

#[tokio::test]
async fn a_failure_that_outlasts_the_retries_rolls_back_and_changes_nothing() {
    let fx = Fixture::new().await;
    let mut env = fx.env();
    env.retry_backoff = no_wait();
    // Busy on every attempt: five tries, then the ordinary rollback.
    env.transient_failures = Some((1, std::sync::atomic::AtomicUsize::new(REKEY_ATTEMPTS)));
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::RolledBack { .. }), "{err:?}");
    // The failed attempt used exactly the budget, no more.
    let (_, left) = env.transient_failures.as_ref().unwrap();
    assert_eq!(left.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_rolled_back(&fx).await;
}

// -- items.id=798 (review AUTH-7): a file another program has open ----------

/// Windows' access denied, sharing violation and lock violation.
const WINDOWS_IN_USE: [i32; 3] = [5, 32, 33];

fn os_error(code: i32) -> std::io::Error {
    std::io::Error::from_raw_os_error(code)
}

#[test]
fn a_file_in_use_is_transient_on_windows_only() {
    for code in WINDOWS_IN_USE {
        assert!(
            RotationError::Io(os_error(code)).is_transient(true),
            "{code}"
        );
        assert!(
            !RotationError::Io(os_error(code)).is_transient(false),
            "{code}"
        );
    }
    // 2 is "not found" on both, 112 is Windows' "disk full".
    for code in [2, 112] {
        assert!(
            !RotationError::Io(os_error(code)).is_transient(true),
            "{code}"
        );
    }
}

#[test]
fn an_io_error_from_a_database_step_keeps_its_kind() {
    let err = file_err("personal.db", io::RekeyError::Io(os_error(32)));
    assert!(
        matches!(&err, RotationError::Io(e) if e.raw_os_error() == Some(32)),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_sharing_violation_that_passes_is_retried_and_the_rotation_completes() {
    let fx = Fixture::new().await;
    let mut env = fx.env();
    env.retry_backoff = no_wait();
    env.windows_errors = true;
    env.transient_os_error = Some(32);
    env.transient_failures = Some((1, std::sync::atomic::AtomicUsize::new(REKEY_ATTEMPTS - 1)));
    let outcome = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
}

#[tokio::test]
async fn a_sharing_violation_that_stays_is_given_up_and_the_data_is_as_it_was() {
    let fx = Fixture::new().await;
    let mut env = fx.env();
    env.retry_backoff = no_wait();
    env.windows_errors = true;
    env.transient_os_error = Some(32);
    // Every one of the item's tries fails. A further try would succeed, so a
    // loop that did not stop would complete the rotation.
    env.transient_failures = Some((1, std::sync::atomic::AtomicUsize::new(REKEY_ATTEMPTS)));
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::RolledBack { .. }), "{err:?}");
    assert_rolled_back(&fx).await;
}

#[tokio::test]
async fn the_same_error_is_not_retried_where_it_means_something_else() {
    let fx = Fixture::new().await;
    let mut env = fx.env();
    env.retry_backoff = no_wait();
    env.windows_errors = false;
    env.transient_os_error = Some(32);
    // One failure: a retry would get past it and complete the rotation.
    env.transient_failures = Some((1, std::sync::atomic::AtomicUsize::new(1)));
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::RolledBack { .. }), "{err:?}");
    assert_rolled_back(&fx).await;
}

/// The undo can hit the same lock. The rotation then stays pending, every file
/// opens under one of the two keys, and the next unlock finishes the undo.
#[tokio::test]
async fn a_lock_that_also_stops_the_undo_loses_nothing_and_resume_finishes_it() {
    let fx = Fixture::new().await;
    let mut env = fx.env();
    env.retry_backoff = no_wait();
    env.windows_errors = true;
    env.transient_os_error = Some(32);
    env.transient_failures = Some((1, std::sync::atomic::AtomicUsize::new(2 * REKEY_ATTEMPTS)));
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::NeedsResume { .. }), "{err:?}");
    let live = fx.unlock_live(PASSWORD).await.unwrap();
    assert_eq!(*live, *fx.dek, "the old password still works");
    let resumed = fx.resume_with_new_password().await.unwrap();
    assert!(matches!(resumed, ResumeOutcome::RolledBack));
    assert_rolled_back(&fx).await;
}

/// A real filesystem failure while a blob is rewritten: its directory cannot
/// be written, so no new file can be put there.
#[cfg(unix)]
#[tokio::test]
async fn a_blob_that_cannot_be_rewritten_is_left_readable_and_all_else_is_undone() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new().await;
    let blob = fx
        .expected
        .iter()
        .find(|e| {
            matches!(
                io::target_for_rel_path(&e.rel_path),
                Some(ItemTarget::Blob(_))
            )
        })
        .expect("the fixture has a blob");
    let dir = fx
        .user_dir
        .join(&blob.rel_path)
        .parent()
        .unwrap()
        .to_path_buf();
    let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).unwrap();
    // The planted .tmp files would be removed first; clear them while we can.
    for tmp in io::inventory(&fx.user_dir).await.unwrap().stale_tmp {
        std::fs::remove_file(tmp).unwrap();
    }
    mode(0o500);
    // Root ignores the mode, and then there is no failure to see.
    if std::fs::File::create(dir.join("probe")).is_ok() {
        mode(0o700);
        return;
    }
    let result = fx.rotate(Fixture::change_password()).await;
    mode(0o700);
    let err = result.unwrap_err();
    assert!(
        matches!(&err, RotationError::RolledBack { cause } if cause.starts_with("I/O error")),
        "{err:?}"
    );
    assert_rolled_back(&fx).await;
}

#[tokio::test]
async fn a_file_operation_outside_an_item_has_the_same_bounded_retry() {
    let fx = Fixture::new().await;
    let mut env = fx.env();
    env.retry_backoff = no_wait();
    env.windows_errors = true;
    for (failures, wanted_calls, ok) in [
        (REKEY_ATTEMPTS - 1, REKEY_ATTEMPTS, true),
        (REKEY_ATTEMPTS + 3, REKEY_ATTEMPTS, false),
    ] {
        let mut calls = 0;
        let result = retry_io(&env, || {
            calls += 1;
            if calls <= failures {
                Err(os_error(5))
            } else {
                Ok(())
            }
        })
        .await;
        assert_eq!((calls, result.is_ok()), (wanted_calls, ok), "{failures}");
    }
}

#[tokio::test]
async fn a_retry_stops_when_the_rotation_is_no_longer_ours() {
    // Between attempts the engine re-checks the wrapper; a changed epoch ends
    // the retries with the epoch error, not another attempt.
    let fx = Fixture::new().await;
    let mut env = fx.env();
    env.retry_backoff = no_wait();
    env.transient_failures = Some((1, std::sync::atomic::AtomicUsize::new(REKEY_ATTEMPTS)));
    // Another process changes the account's epoch right after staging.
    sqlx::query("UPDATE user_key_wrappers SET key_epoch = key_epoch + 1 WHERE user_id = ?")
        .bind(USER)
        .execute(&fx.pool)
        .await
        .unwrap();
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::EpochChanged), "{err:?}");
}

#[tokio::test]
async fn a_file_that_appears_during_the_rotation_fails_into_the_rollback_path() {
    let fx = Fixture::new().await;
    let intruder = fx.user_dir.join(format!(
        "personas/{PERSONA}/ingested_documents/out-3/v1.enc"
    ));
    // Planted while the last item is being re-keyed, so the post-items
    // inventory sees it.
    struct Plant {
        path: PathBuf,
        done: std::sync::atomic::AtomicBool,
    }
    impl ProgressSink for Plant {
        fn emit(&self, event: &ProgressEvent) {
            if event.phase == Phase::Rekeying
                && event.message.as_deref() == Some("Documents")
                && !self.done.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                std::fs::create_dir_all(self.path.parent().unwrap()).unwrap();
                std::fs::write(&self.path, b"written by something else").unwrap();
            }
        }
    }
    let sink = Plant {
        path: intruder.clone(),
        done: std::sync::atomic::AtomicBool::new(false),
    };
    let mut env = fx.env();
    env.progress = &sink;
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, RotationError::RolledBack { cause } if cause.contains("appeared")),
        "{err:?}"
    );

    // Rolled back: the live wraps and every staged file are as before, and the
    // intruder was neither touched nor counted.
    assert_eq!(fx.wrapper().await.pending_rotation, None);
    assert_eq!(fx.wrapper().await.wrapper.key_epoch, 1);
    fx.assert_all_under(&fx.dek, 1).await;
    assert_eq!(
        std::fs::read(&intruder).unwrap(),
        b"written by something else"
    );
}

// ---------------------------------------------------------------------------
// Interrupted rotation leaves a usable account at EACH point (crash table)
// ---------------------------------------------------------------------------

async fn crash_then_resume_forward(fault: FaultPoint) {
    let fx = Fixture::new().await;
    let err = fx
        .rotate_with_fault(fault, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(
        matches!(err, RotationError::SimulatedCrash),
        "{fault:?}: {err:?}"
    );
    assert!(
        !epoch_guard::is_rotating(),
        "a dead process holds no flag: {fault:?}"
    );
    let state = fx.wrapper().await;
    assert!(state.pending_rotation.is_some(), "{fault:?}: still pending");

    // The old password alone cannot resume: it reaches only the old wrap (or,
    // after promotion, nothing).
    let pending = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .unwrap();
    if pending.state != RotationState::Verifying {
        let live_old = fx.unlock_live(PASSWORD).await.unwrap();
        assert_eq!(
            *live_old, *fx.dek,
            "the old password still opens the old wrap"
        );
        let pk_old = kdf::derive_password_key(
            PASSWORD,
            pending.salt.as_ref().unwrap(),
            pending.kdf_memory_kib.unwrap(),
            pending.kdf_iterations.unwrap(),
            pending.kdf_parallelism.unwrap(),
        )
        .unwrap();
        assert!(new_dek_from_staged_password(&pending, USER, &pk_old).is_err());
    }

    let resumed = fx.resume_with_new_password().await.unwrap();
    let ResumeOutcome::Completed(outcome) = resumed else {
        panic!("{fault:?}: expected the rotation to complete");
    };
    assert_completed(&fx, &outcome.new_dek).await;
}

// ---------------------------------------------------------------------------
// The kill matrix with a concurrent writer (items.id=778, decisions.id=896
// point 9): a reply is writing while the user asks for a rotation, the
// rotation waits for it (finished or stopped), then dies at each fault point
// and resumes forward. What the writer saved must survive under the new key.
// ---------------------------------------------------------------------------

async fn read_markers(path: &Path, key: &str) -> Vec<String> {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .pragma("key", format!("\"x'{key}'\""))
        .pragma("cipher_compatibility", "4")
        .connect()
        .await
        .unwrap();
    let rows = sqlx::query_scalar("SELECT v FROM qr_marker")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    rows
}

/// Which way the concurrent writer ends.
#[derive(Clone, Copy, Debug)]
enum WriterEnds {
    /// 'Finish first': it finishes on its own.
    Finishes,
    /// 'Stop and save': it is told to stop, saves what it has, then ends.
    IsStopped,
}

async fn crash_with_a_concurrent_writer_then_resume(fault: FaultPoint, ends: WriterEnds) {
    use crate::auth::writer_gate::{self, Choice, DrainPolicy, Kind};

    let fx = Fixture::new().await;
    let inv = io::inventory(&fx.user_dir).await.unwrap();
    let personal = inv
        .items
        .iter()
        .find(|i| i.rel_path.ends_with("personal.db"))
        .unwrap();
    let ItemTarget::Db(target) = &personal.target else {
        panic!("personal.db is a database")
    };
    let old_key = io::db_key_for(target, &fx.dek, USER, 1).unwrap();

    let reply = writer_gate::acquire(USER, Kind::Reply).unwrap();
    let stop = reply.stop_token().clone();
    let choice = match ends {
        WriterEnds::Finishes => Choice::FinishFirst,
        WriterEnds::IsStopped => Choice::StopAndSave,
    };
    let writer = async {
        // The drain has begun: no new reply may start, this one is still ours.
        while writer_gate::phase(USER) != writer_gate::Phase::Draining {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(writer_gate::acquire(USER, Kind::Reply).is_err());
        if matches!(ends, WriterEnds::IsStopped) {
            stop.cancelled().await;
        }
        // Written under the OLD key, before the rotation may start.
        mark_db(&personal.abs_path, &old_key, "writer:what the reply saved").await;
        drop(reply);
    };
    let (guard, ()) = tokio::join!(
        async {
            writer_gate::drain_for_rotation(USER, choice, DrainPolicy::default())
                .await
                .unwrap()
        },
        writer
    );

    // The rotation starts only now, with the gate closed and empty, and dies.
    let mut env = fx.env();
    env.require_closed_gate = true;
    env.faults = vec![fault];
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(
        matches!(err, RotationError::SimulatedCrash),
        "{fault:?}/{ends:?}: {err:?}"
    );
    drop(env);
    drop(guard);

    // The next unlock resumes forward and completes.
    let resumed = fx.resume_with_new_password().await.unwrap();
    let ResumeOutcome::Completed(outcome) = resumed else {
        panic!("{fault:?}/{ends:?}: expected the rotation to complete");
    };
    assert_completed(&fx, &outcome.new_dek).await;
    let new_key = io::db_key_for(target, &outcome.new_dek, USER, 2).unwrap();
    let markers = read_markers(&personal.abs_path, &new_key).await;
    assert!(
        markers.iter().any(|m| m == "writer:what the reply saved"),
        "{fault:?}/{ends:?}: the writer's data is lost: {markers:?}"
    );
    assert!(writer_gate::is_idle(USER));
}

#[tokio::test]
async fn the_kill_matrix_with_a_concurrent_writer() {
    // One fixture per case; run in sequence (each holds the process lock).
    for ends in [WriterEnds::Finishes, WriterEnds::IsStopped] {
        for fault in [
            FaultPoint::AfterStage,
            FaultPoint::AfterItemRekeyBeforeRow(0),
            FaultPoint::AfterItemCommitted(0),
            FaultPoint::AfterAllItems,
            FaultPoint::AfterPromote,
        ] {
            // (A crash after the rotation finished leaves a normal account:
            // crash_after_the_rotation_finished_leaves_a_normal_account.)
            crash_with_a_concurrent_writer_then_resume(fault, ends).await;
        }
    }
}

#[tokio::test]
async fn crash_after_staging_resumes_forward() {
    crash_then_resume_forward(FaultPoint::AfterStage).await;
}

#[tokio::test]
async fn crash_after_a_rekey_before_its_row_resumes_forward() {
    // First item, a middle one, and the last (a blob).
    crash_then_resume_forward(FaultPoint::AfterItemRekeyBeforeRow(0)).await;
    crash_then_resume_forward(FaultPoint::AfterItemRekeyBeforeRow(5)).await;
    crash_then_resume_forward(FaultPoint::AfterItemRekeyBeforeRow(10)).await;
}

#[tokio::test]
async fn crash_between_items_resumes_forward() {
    crash_then_resume_forward(FaultPoint::AfterItemCommitted(0)).await;
    crash_then_resume_forward(FaultPoint::AfterItemCommitted(7)).await;
}

#[tokio::test]
async fn crash_with_every_item_done_but_not_promoted_resumes_forward() {
    crash_then_resume_forward(FaultPoint::AfterAllItems).await;
}

#[tokio::test]
async fn crash_after_promotion_step_one_is_verified_by_the_next_unlock() {
    let fx = Fixture::new().await;
    let err = fx
        .rotate_with_fault(FaultPoint::AfterPromote, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::SimulatedCrash));
    let pending = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.state, RotationState::Verifying);
    // Promotion already made the new wraps live: the old password is dead.
    assert!(fx.unlock_live(PASSWORD).await.is_err());
    assert!(fx.unlock_live(NEW_PASSWORD).await.is_ok());

    let ResumeOutcome::Completed(outcome) = fx.resume_with_new_password().await.unwrap() else {
        panic!("expected completion");
    };
    assert_completed(&fx, &outcome.new_dek).await;
}

#[tokio::test]
async fn crash_after_the_rotation_finished_leaves_a_normal_account() {
    let fx = Fixture::new().await;
    let err = fx
        .rotate_with_fault(
            FaultPoint::AfterFinishBeforeInstall,
            Fixture::change_password(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::SimulatedCrash));
    // Nothing pending: the committed state stands and the new password logs in.
    assert_eq!(fx.wrapper().await.pending_rotation, None);
    let dek = fx.unlock_live(NEW_PASSWORD).await.unwrap();
    assert_completed(&fx, &dek).await;
}

#[tokio::test]
async fn a_stale_tmp_planted_mid_blob_is_removed_on_resume() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(
        FaultPoint::AfterItemCommitted(8),
        Fixture::change_password(),
    )
    .await
    .unwrap_err();
    // The crash left junk beside a blob that is still to be rewritten.
    let blob = ingest_blob::ingest_blob_path(USER, PERSONA, "out-2", 1).unwrap();
    std::fs::write(ingest_blob::stale_tmp_path(&blob), b"partial write").unwrap();

    let ResumeOutcome::Completed(outcome) = fx.resume_with_new_password().await.unwrap() else {
        panic!("expected completion");
    };
    assert_completed(&fx, &outcome.new_dek).await;
}

#[tokio::test]
async fn the_recovery_phrase_can_resume_too() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(
        FaultPoint::AfterItemCommitted(3),
        Fixture::change_password(),
    )
    .await
    .unwrap_err();
    let pending = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .unwrap();

    // Wrong words are refused, the right ones resume.
    let wrong = data_key::generate_recovery_entropy().unwrap();
    assert!(matches!(
        new_dek_from_staged_phrase(&pending, USER, &wrong),
        Err(RotationError::WrongPhrase)
    ));
    let new_dek = new_dek_from_staged_phrase(&pending, USER, &fx.recovery_entropy).unwrap();
    let resumed = resume_rotation(
        &fx.env(),
        &pending,
        new_dek,
        Credential::Phrase(&fx.recovery_entropy),
    )
    .await
    .unwrap();
    let ResumeOutcome::Completed(outcome) = resumed else {
        panic!("expected completion");
    };
    assert_completed(&fx, &outcome.new_dek).await;
}

// ---------------------------------------------------------------------------
// Failure with the process alive: automatic rollback
// ---------------------------------------------------------------------------

async fn assert_rolled_back(fx: &Fixture) {
    let state = fx.wrapper().await;
    assert_eq!(state.pending_rotation, None);
    assert_eq!(state.wrapper.key_epoch, 1, "the live wraps never changed");
    assert!(user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .is_none());
    let live = fx.unlock_live(PASSWORD).await.unwrap();
    assert_eq!(*live, *fx.dek, "the old password still works");
    fx.assert_all_under(&fx.dek, 1).await;
    fx.assert_no_leftovers().await;
    assert!(!epoch_guard::is_rotating());
}

#[tokio::test]
async fn a_failure_mid_rotation_rolls_everything_back() {
    let fx = Fixture::new().await;
    let err = fx
        .rotate_with_fault(
            FaultPoint::FailAfterItemCommitted(6),
            Fixture::change_password(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::RolledBack { .. }), "{err:?}");
    assert_rolled_back(&fx).await;

    let row = sqlx::query_as::<_, (String,)>(
        "SELECT state FROM user_key_rotations ORDER BY started_at DESC LIMIT 1",
    )
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(row.0, "rolled_back");
    // The account can rotate again afterwards.
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
}

#[tokio::test]
async fn a_promotion_error_rolls_back_because_nothing_was_promoted() {
    let fx = Fixture::new().await;
    // Promotion step 1 updates user_salts; make that fail for real, after
    // every file has been re-keyed.
    sqlx::query(
        "CREATE TRIGGER block_promote BEFORE UPDATE ON user_salts
         BEGIN SELECT RAISE(ABORT, 'blocked by the test'); END",
    )
    .execute(&fx.pool)
    .await
    .unwrap();
    let err = fx.rotate(Fixture::change_password()).await.unwrap_err();
    assert!(matches!(err, RotationError::RolledBack { .. }), "{err:?}");
    assert_rolled_back(&fx).await;

    // Unblocked, the same account rotates cleanly.
    sqlx::query("DROP TRIGGER block_promote")
        .execute(&fx.pool)
        .await
        .unwrap();
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
}

#[tokio::test]
async fn a_failure_after_promotion_is_not_rolled_back_and_resumes() {
    let fx = Fixture::new().await;
    let err = fx
        .rotate_with_fault(FaultPoint::FailAfterPromote, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::NeedsResume { .. }), "{err:?}");
    let pending = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.state, RotationState::Verifying);
    assert!(!epoch_guard::is_rotating());

    let ResumeOutcome::Completed(outcome) = fx.resume_with_new_password().await.unwrap() else {
        panic!("expected completion");
    };
    assert_completed(&fx, &outcome.new_dek).await;
}

#[tokio::test]
async fn a_crash_during_rollback_is_finished_in_the_rollback_direction() {
    let fx = Fixture::new().await;
    // A real failure after item 6 starts the automatic rollback, and the
    // process dies while undoing the third file of it.
    let mut env = fx.env();
    env.faults = vec![
        FaultPoint::FailAfterItemCommitted(6),
        FaultPoint::RollbackAfterItem(8),
    ];
    let err = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::SimulatedCrash), "{err:?}");
    assert!(!epoch_guard::is_rotating());

    let pending = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.direction, RotationDirection::Rollback);

    // The next unlock continues in the recorded direction.
    let resumed = fx.resume_with_new_password().await.unwrap();
    assert!(matches!(resumed, ResumeOutcome::RolledBack));
    assert_rolled_back(&fx).await;
}

#[tokio::test]
async fn cancelling_an_interrupted_rotation_rolls_it_back() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(
        FaultPoint::AfterItemCommitted(4),
        Fixture::change_password(),
    )
    .await
    .unwrap_err();
    let pending = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .unwrap();
    let pk = kdf::derive_password_key(
        NEW_PASSWORD,
        pending.salt.as_ref().unwrap(),
        pending.kdf_memory_kib.unwrap(),
        pending.kdf_iterations.unwrap(),
        pending.kdf_parallelism.unwrap(),
    )
    .unwrap();
    let new_dek = new_dek_from_staged_password(&pending, USER, &pk).unwrap();
    let out = cancel_rotation(&fx.env(), &pending, new_dek).await.unwrap();
    assert!(matches!(out, ResumeOutcome::RolledBack));
    assert_rolled_back(&fx).await;
}

#[tokio::test]
async fn a_promoted_rotation_cannot_be_cancelled() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterPromote, Fixture::change_password())
        .await
        .unwrap_err();
    let pending = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .unwrap();
    let pk = kdf::derive_password_key(
        NEW_PASSWORD,
        pending.salt.as_ref().unwrap(),
        pending.kdf_memory_kib.unwrap(),
        pending.kdf_iterations.unwrap(),
        pending.kdf_parallelism.unwrap(),
    )
    .unwrap();
    let new_dek = new_dek_from_staged_password(&pending, USER, &pk).unwrap();
    assert!(matches!(
        cancel_rotation(&fx.env(), &pending, new_dek).await,
        Err(RotationError::AlreadyPromoted)
    ));
}

#[tokio::test]
async fn unlock_staged_reaches_the_new_key_with_the_new_password_or_the_phrase() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await
        .unwrap_err();
    let pending = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .unwrap();

    // Wrong password, wrong phrase and the OLD password are all just wrong.
    for wrong in [&b"not it"[..], PASSWORD] {
        assert!(matches!(
            unlock_staged(&pending, USER, StagedCredential::Password(wrong)).await,
            Err(StagedUnlockError::WrongCredential)
        ));
    }
    let stranger = data_key::generate_recovery_entropy().unwrap();
    assert!(matches!(
        unlock_staged(&pending, USER, StagedCredential::Phrase(&stranger)).await,
        Err(StagedUnlockError::WrongCredential)
    ));

    // Staged cost parameters gone: a password cannot even be tried.
    let mut no_kdf = pending.clone();
    no_kdf.kdf_memory_kib = None;
    assert!(matches!(
        unlock_staged(&no_kdf, USER, StagedCredential::Password(NEW_PASSWORD)).await,
        Err(StagedUnlockError::Unusable)
    ));
    // Staged wrap gone: not a wrong credential either.
    let mut no_wrap = pending.clone();
    no_wrap.password_wrap = None;
    assert!(matches!(
        unlock_staged(&no_wrap, USER, StagedCredential::Password(NEW_PASSWORD)).await,
        Err(StagedUnlockError::Failed(RotationError::CannotResume(_)))
    ));

    // Both right credentials reach the same new key, and each supplies the
    // read-back credential its own resume needs.
    let by_password = unlock_staged(&pending, USER, StagedCredential::Password(NEW_PASSWORD))
        .await
        .unwrap();
    let by_phrase = unlock_staged(
        &pending,
        USER,
        StagedCredential::Phrase(&fx.recovery_entropy),
    )
    .await
    .unwrap();
    assert_eq!(*by_password.new_dek, *by_phrase.new_dek);
    assert!(matches!(by_password.credential(), Credential::Password(_)));
    assert!(matches!(by_phrase.credential(), Credential::Phrase(_)));

    let resumed = resume_rotation(
        &fx.env(),
        &pending,
        by_phrase.new_dek.clone(),
        by_phrase.credential(),
    )
    .await
    .unwrap();
    let ResumeOutcome::Completed(outcome) = resumed else {
        panic!("expected the rotation to complete");
    };
    assert_completed(&fx, &outcome.new_dek).await;
}

#[tokio::test]
async fn the_wrong_new_key_cannot_drive_a_resume() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await
        .unwrap_err();
    let pending = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .unwrap();
    let stranger = data_key::generate_dek().unwrap();
    let pk = [7u8; 32];
    let err = resume_rotation(&fx.env(), &pending, stranger, Credential::Password(&pk))
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::CannotResume(_)), "{err:?}");
    assert!(!epoch_guard::is_rotating());
}

// ---------------------------------------------------------------------------
// Resume and cancel report from the start (items.id=790)
// ---------------------------------------------------------------------------

/// The pending rotation, the new key the NEW password reaches, and the
/// read-back key, the way an unlock with the new password would produce them.
async fn pending_with_new_key(fx: &Fixture) -> (PendingRotation, SecretBytes, [u8; 32]) {
    let pending = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .expect("a rotation must be pending");
    let pk = kdf::derive_password_key(
        NEW_PASSWORD,
        pending.salt.as_ref().unwrap(),
        pending.kdf_memory_kib.unwrap(),
        pending.kdf_iterations.unwrap(),
        pending.kdf_parallelism.unwrap(),
    )
    .unwrap();
    let new_dek = new_dek_from_staged_password(&pending, USER, &pk).unwrap();
    (pending, new_dek, pk)
}

fn recorded_phases(recorder: &Recorder) -> Vec<Phase> {
    recorder
        .events
        .lock()
        .unwrap()
        .iter()
        .map(|(e, _)| e.phase)
        .collect()
}

/// Every event carries the pending rotation's id and is emitted with the flag
/// held (so a status read agrees a rotation is running).
fn assert_events_belong_to(recorder: &Recorder, pending: &PendingRotation) {
    for (e, rotating) in recorder.events.lock().unwrap().iter() {
        assert_eq!(e.rotation_id, pending.rotation_id);
        assert!(*rotating, "every event is emitted with the flag held");
    }
}

#[tokio::test]
async fn resume_reports_before_it_loads_the_run_and_without_counts() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await
        .unwrap_err();
    let (pending, new_dek, pk) = pending_with_new_key(&fx).await;

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    let resumed = resume_rotation(&env, &pending, new_dek, Credential::Password(&pk))
        .await
        .unwrap();
    assert!(matches!(resumed, ResumeOutcome::Completed(_)));

    let events = recorder.events.lock().unwrap();
    // First: no inventory yet, so no counts. Second: the items are loaded, so
    // the report now counts bytes against the total.
    assert_eq!(events[0].0.phase, Phase::Resuming);
    assert_eq!((events[0].0.current, events[0].0.total), (None, None));
    assert_eq!(events[1].0.phase, Phase::Resuming);
    assert_eq!(events[1].0.current, Some(0));
    assert!(events[1].0.total.unwrap() > 0);
    assert_eq!(events.last().unwrap().0.phase, Phase::Complete);
    drop(events);
    assert_events_belong_to(&recorder, &pending);
}

#[tokio::test]
async fn resume_refused_by_load_run_closes_the_report_and_changes_nothing() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await
        .unwrap_err();
    let (pending, _, pk) = pending_with_new_key(&fx).await;
    let stranger = data_key::generate_dek().unwrap();

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    let err = resume_rotation(&env, &pending, stranger, Credential::Password(&pk))
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::CannotResume(_)), "{err:?}");

    assert_eq!(
        recorded_phases(&recorder),
        vec![Phase::Resuming, Phase::NotStarted]
    );
    for (e, _) in recorder.events.lock().unwrap().iter() {
        assert_eq!((e.current, e.total), (None, None));
    }
    assert_events_belong_to(&recorder, &pending);
    assert!(!epoch_guard::is_rotating());
    assert!(
        user_store::get_pending_rotation(&fx.pool, USER)
            .await
            .unwrap()
            .is_some(),
        "the refusal left the rotation pending and resumable"
    );
}

#[tokio::test]
async fn cancel_reports_rolling_back_before_it_loads_the_run() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(
        FaultPoint::AfterItemCommitted(4),
        Fixture::change_password(),
    )
    .await
    .unwrap_err();
    let (pending, new_dek, _) = pending_with_new_key(&fx).await;

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    let out = cancel_rotation(&env, &pending, new_dek).await.unwrap();
    assert!(matches!(out, ResumeOutcome::RolledBack));

    let phases = recorded_phases(&recorder);
    assert_eq!(phases.first(), Some(&Phase::RollingBack));
    assert_eq!(phases.last(), Some(&Phase::RolledBack));
    assert!(phases[..phases.len() - 1]
        .iter()
        .all(|p| *p == Phase::RollingBack));
    {
        let events = recorder.events.lock().unwrap();
        assert_eq!((events[0].0.current, events[0].0.total), (None, None));
    }
    assert!(phases.len() > 2, "the items are reported after the first");
    assert_events_belong_to(&recorder, &pending);
    assert_rolled_back(&fx).await;
}

#[tokio::test]
async fn cancel_refused_by_load_run_closes_the_report_and_changes_nothing() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await
        .unwrap_err();
    let (pending, _, _) = pending_with_new_key(&fx).await;
    let stranger = data_key::generate_dek().unwrap();

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    let err = cancel_rotation(&env, &pending, stranger).await.unwrap_err();
    assert!(matches!(err, RotationError::CannotResume(_)), "{err:?}");

    assert_eq!(
        recorded_phases(&recorder),
        vec![Phase::RollingBack, Phase::NotStarted]
    );
    assert_events_belong_to(&recorder, &pending);
    assert!(!epoch_guard::is_rotating());
    assert!(user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn resume_and_cancel_refused_before_the_first_report_emit_nothing() {
    use crate::auth::writer_gate::{self, Kind};

    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await
        .unwrap_err();
    let (pending, new_dek, pk) = pending_with_new_key(&fx).await;
    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;

    // A live writer lease: refused with the count, after the flag, before any
    // report (instant, so nothing needs closing).
    {
        let _lease = writer_gate::acquire(USER, Kind::Command).unwrap();
        let err = resume_rotation(&env, &pending, new_dek.clone(), Credential::Password(&pk))
            .await
            .unwrap_err();
        assert!(matches!(err, RotationError::ActiveRuns(1)), "{err:?}");
        let err = cancel_rotation(&env, &pending, new_dek.clone())
            .await
            .unwrap_err();
        assert!(matches!(err, RotationError::ActiveRuns(1)), "{err:?}");
    }

    // Another rotation holds the flag: this one must not report at all, or its
    // NotStarted would close the OTHER rotation's overlay.
    {
        let _other = epoch_guard::begin_rotation("someone-else").unwrap();
        let err = resume_rotation(&env, &pending, new_dek.clone(), Credential::Password(&pk))
            .await
            .unwrap_err();
        assert!(matches!(err, RotationError::RotationInProgress), "{err:?}");
        let err = cancel_rotation(&env, &pending, new_dek.clone())
            .await
            .unwrap_err();
        assert!(matches!(err, RotationError::RotationInProgress), "{err:?}");
    }
    assert!(recorded_phases(&recorder).is_empty());
}

#[tokio::test]
async fn cancelling_a_promoted_rotation_emits_nothing() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterPromote, Fixture::change_password())
        .await
        .unwrap_err();
    let (pending, new_dek, _) = pending_with_new_key(&fx).await;

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    assert!(matches!(
        cancel_rotation(&env, &pending, new_dek).await,
        Err(RotationError::AlreadyPromoted)
    ));
    assert!(recorded_phases(&recorder).is_empty());
}

#[tokio::test]
async fn a_promoted_resume_that_fails_its_read_back_closes_silently_and_stays_resumable() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterPromote, Fixture::change_password())
        .await
        .unwrap_err();
    let (pending, new_dek, _) = pending_with_new_key(&fx).await;
    assert_eq!(pending.state, RotationState::Verifying);

    // A credential that does not open the live wrapper: the read-back fails.
    let wrong_pk = [7u8; 32];
    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    resume_rotation(&env, &pending, new_dek, Credential::Password(&wrong_pk))
        .await
        .unwrap_err();

    let phases = recorded_phases(&recorder);
    assert_eq!(
        phases,
        vec![
            Phase::Resuming,
            Phase::Resuming,
            Phase::Finishing,
            Phase::NotStarted
        ]
    );
    assert!(
        !phases.contains(&Phase::Failed),
        "no outcome is announced (decisions.id=904)"
    );
    assert_events_belong_to(&recorder, &pending);
    assert!(!epoch_guard::is_rotating());
    let after = user_store::get_pending_rotation(&fx.pool, USER)
        .await
        .unwrap()
        .expect("still pending");
    assert_eq!(
        after.state,
        RotationState::Verifying,
        "not marked failed: cancel must keep refusing a promoted rotation"
    );
}

#[tokio::test]
async fn a_crash_after_the_first_resume_report_closes_nothing() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await
        .unwrap_err();
    let (pending, new_dek, pk) = pending_with_new_key(&fx).await;

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    env.faults = vec![FaultPoint::AfterItemCommitted(2)];
    let err = resume_rotation(&env, &pending, new_dek, Credential::Password(&pk))
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::SimulatedCrash), "{err:?}");

    let phases = recorded_phases(&recorder);
    assert_eq!(phases.first(), Some(&Phase::Resuming));
    assert!(
        !phases.contains(&Phase::NotStarted) && !phases.contains(&Phase::Failed),
        "a process death reports nothing: {phases:?}"
    );
}

/// The counted `Resuming` report (the second one) of a resume, with the events
/// that followed it.
fn counted_resuming(recorder: &Recorder) -> (ProgressEvent, Vec<ProgressEvent>) {
    let events: Vec<ProgressEvent> = recorder
        .events
        .lock()
        .unwrap()
        .iter()
        .map(|(e, _)| e.clone())
        .collect();
    assert_eq!(events[0].phase, Phase::Resuming);
    assert_eq!(events[0].current, None, "the first report has no counts");
    assert_eq!(events[1].phase, Phase::Resuming);
    (events[1].clone(), events[2..].to_vec())
}

#[tokio::test]
async fn a_partly_done_resume_reports_the_committed_bytes_not_zero() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(
        FaultPoint::AfterItemCommitted(4),
        Fixture::change_password(),
    )
    .await
    .unwrap_err();
    let (pending, new_dek, pk) = pending_with_new_key(&fx).await;
    let items = user_store::list_rotation_items(&fx.pool, &pending.rotation_id)
        .await
        .unwrap();
    let committed: u64 = items
        .iter()
        .filter(|i| i.state == RotationState::Committed)
        .map(|i| i.bytes)
        .sum();
    let total: u64 = items.iter().map(|i| i.bytes).sum();
    assert!(committed > 0 && committed < total, "setup: a partial run");

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    resume_rotation(&env, &pending, new_dek, Credential::Password(&pk))
        .await
        .unwrap();

    let (resuming, after) = counted_resuming(&recorder);
    assert_eq!(resuming.current, Some(committed));
    assert_eq!(resuming.total, Some(total));
    // Continuous with the first item the resume re-keys: no step back or jump.
    let first_rekeying = after
        .iter()
        .find(|e| e.phase == Phase::Rekeying)
        .expect("the resume re-keys the remaining items");
    assert_eq!(first_rekeying.current, Some(committed));
    assert_eq!(
        recorder.events.lock().unwrap().last().unwrap().0.phase,
        Phase::Complete
    );
}

#[tokio::test]
async fn a_promoted_resume_reports_everything_done() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterPromote, Fixture::change_password())
        .await
        .unwrap_err();
    let (pending, new_dek, pk) = pending_with_new_key(&fx).await;
    assert_eq!(pending.state, RotationState::Verifying);

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    resume_rotation(&env, &pending, new_dek, Credential::Password(&pk))
        .await
        .unwrap();

    let (resuming, after) = counted_resuming(&recorder);
    let total = resuming.total.expect("counted");
    assert!(total > 0);
    assert_eq!(resuming.current, Some(total));
    let finishing = after.iter().find(|e| e.phase == Phase::Finishing).unwrap();
    assert_eq!(finishing.current, resuming.current);
}

/// An automatic rollback that dies after undoing item 8 (and every later one):
/// the pending rotation is left in the rollback direction, with those items in
/// state `RolledBack`.
async fn crash_a_rollback_part_way(fx: &Fixture) {
    let mut env = fx.env();
    env.faults = vec![
        FaultPoint::FailAfterItemCommitted(6),
        FaultPoint::RollbackAfterItem(8),
    ];
    run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .unwrap_err();
}

/// The `RollingBack` events that followed the counted `Resuming` report, as
/// their byte counts.
fn rolling_back_counts(after: &[ProgressEvent]) -> Vec<u64> {
    after
        .iter()
        .filter(|e| e.phase == Phase::RollingBack)
        .map(|e| e.current.expect("counted"))
        .collect()
}

#[tokio::test]
async fn a_resumed_rollback_starts_at_the_rolled_back_bytes_and_reaches_the_total() {
    let fx = Fixture::new().await;
    crash_a_rollback_part_way(&fx).await;
    let (pending, new_dek, pk) = pending_with_new_key(&fx).await;
    assert_eq!(pending.direction, RotationDirection::Rollback);
    let items = user_store::list_rotation_items(&fx.pool, &pending.rotation_id)
        .await
        .unwrap();
    let rolled_back: u64 = items
        .iter()
        .filter(|i| i.state == RotationState::RolledBack)
        .map(|i| i.bytes)
        .sum();
    let total: u64 = items.iter().map(|i| i.bytes).sum();
    let left = items
        .iter()
        .filter(|i| i.state != RotationState::RolledBack)
        .count();
    assert!(
        rolled_back > 0 && rolled_back < total,
        "setup: a partial rollback"
    );

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    let out = resume_rotation(&env, &pending, new_dek, Credential::Password(&pk))
        .await
        .unwrap();
    assert!(matches!(out, ResumeOutcome::RolledBack));

    let (resuming, after) = counted_resuming(&recorder);
    assert_eq!(resuming.current, Some(rolled_back));
    assert_eq!(resuming.total, Some(total));
    let counts = rolling_back_counts(&after);
    assert_eq!(
        counts.len(),
        left,
        "only the items not yet undone are walked"
    );
    assert_eq!(
        counts.first(),
        resuming.current.as_ref(),
        "continuous with the report before it"
    );
    assert!(counts.windows(2).all(|w| w[0] <= w[1]), "{counts:?}");
    // The walk goes newest first, so the last item it reports is the lowest
    // one not yet undone; undoing it fills the bar.
    let last_bytes = items
        .iter()
        .find(|i| i.state != RotationState::RolledBack)
        .unwrap()
        .bytes;
    assert_eq!(counts.last().unwrap() + last_bytes, total);
    assert_eq!(
        recorder.events.lock().unwrap().last().unwrap().0.phase,
        Phase::RolledBack
    );
    assert_rolled_back(&fx).await;
}

#[tokio::test]
async fn a_resumed_rollback_with_nothing_rolled_back_starts_at_zero() {
    let fx = Fixture::new().await;
    crash_a_rollback_part_way(&fx).await;
    let (pending, new_dek, pk) = pending_with_new_key(&fx).await;
    // The rollback direction is recorded but no item is marked undone yet. The
    // files that were undone stay on the old key, which the walk tolerates.
    let items = user_store::list_rotation_items(&fx.pool, &pending.rotation_id)
        .await
        .unwrap();
    for item in &items {
        user_store::set_rotation_item_state(
            &fx.pool,
            &pending.rotation_id,
            &item.rel_path,
            RotationState::Committed,
            None,
        )
        .await
        .unwrap();
    }
    let total: u64 = items.iter().map(|i| i.bytes).sum();

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    let out = resume_rotation(&env, &pending, new_dek, Credential::Password(&pk))
        .await
        .unwrap();
    assert!(matches!(out, ResumeOutcome::RolledBack));

    let (resuming, after) = counted_resuming(&recorder);
    assert_eq!(resuming.current, Some(0));
    let counts = rolling_back_counts(&after);
    assert_eq!(counts.len(), items.len(), "every item is walked");
    assert_eq!(counts.first(), Some(&0));
    assert_eq!(counts.last().unwrap() + items[0].bytes, total);
    assert_rolled_back(&fx).await;
}

#[tokio::test]
async fn a_resumed_rollback_walks_a_failed_item_though_others_are_rolled_back() {
    let fx = Fixture::new().await;
    crash_a_rollback_part_way(&fx).await;
    let (pending, new_dek, pk) = pending_with_new_key(&fx).await;
    let items = user_store::list_rotation_items(&fx.pool, &pending.rotation_id)
        .await
        .unwrap();
    let rolled_back = items
        .iter()
        .filter(|i| i.state == RotationState::RolledBack)
        .count();
    let failed = items
        .iter()
        .rev()
        .find(|i| i.state == RotationState::RolledBack)
        .expect("setup: some items are rolled back");
    user_store::set_rotation_item_state(
        &fx.pool,
        &pending.rotation_id,
        &failed.rel_path,
        RotationState::Failed,
        Some("boom"),
    )
    .await
    .unwrap();

    let recorder = Recorder::default();
    let mut env = fx.env();
    env.progress = &recorder;
    let out = resume_rotation(&env, &pending, new_dek, Credential::Password(&pk))
        .await
        .unwrap();
    assert!(matches!(out, ResumeOutcome::RolledBack));

    let (resuming, after) = counted_resuming(&recorder);
    let counts = rolling_back_counts(&after);
    assert_eq!(
        counts.len(),
        items.len() - (rolled_back - 1),
        "the failed item is walked with the ones never undone"
    );
    let skipped: u64 = items
        .iter()
        .filter(|i| i.state == RotationState::RolledBack && i.rel_path != failed.rel_path)
        .map(|i| i.bytes)
        .sum();
    assert_eq!(resuming.current, Some(skipped));
    assert_rolled_back(&fx).await;
}

// ---------------------------------------------------------------------------
// Retained blob versions and stale files
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retained_prior_versions_and_stale_tmp_files_are_handled() {
    let fx = Fixture::new().await;
    let v1 = ingest_blob::ingest_blob_path(USER, PERSONA, "out-1", 1).unwrap();
    assert!(
        ingest_blob::stale_tmp_path(&v1).exists(),
        "setup plants a .tmp"
    );
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    assert!(!ingest_blob::stale_tmp_path(&v1).exists(), ".tmp deleted");
    // v1 AND the retained v2 both open under the new key only.
    for version in [1, 2] {
        let path = ingest_blob::ingest_blob_path(USER, PERSONA, "out-1", version).unwrap();
        assert!(ingest_blob::blob_opens_under(
            &path,
            USER,
            PERSONA,
            "out-1",
            version,
            &outcome.new_dek,
            2
        )
        .await
        .unwrap());
        assert!(
            !ingest_blob::blob_opens_under(&path, USER, PERSONA, "out-1", version, &fx.dek, 1)
                .await
                .unwrap()
        );
    }
}

#[tokio::test]
async fn a_stale_wal_beside_a_database_does_not_survive_the_rotation() {
    let fx = Fixture::new().await;
    // A leftover -wal from an earlier life of personal.db.
    let personal = fx.user_dir.join("personas/persona-a/personal.db");
    let mut wal = personal.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    std::fs::write(&wal, b"not a real wal").unwrap();

    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
    assert!(!wal.exists());
}

// ---------------------------------------------------------------------------
// Production epoch handling is exercised by the integration test
// tests/subkeys_resident_epoch.rs
// ---------------------------------------------------------------------------

#[test]
fn encode_hex_is_what_the_stores_use() {
    // Guards the assumption the fixture relies on when it keys files by hand.
    assert_eq!(encode_hex(&[0xab, 0x01]).as_str(), "ab01");
}

// ---------------------------------------------------------------------------
// items.id=966: the Moving Day records (keys_007.sql) go through a rotation.
// They are tables inside integration_keys.db, which the inventory lists as one
// file, so nothing in the engine changed: these show that they are carried.
// This fixture never signs in, so no background task takes a writer lease.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// AUTH-2: an orphan `vN.enc.tmp` (no blob beside it) left by an interrupted
// import must not block a rotation or a resume.
// ---------------------------------------------------------------------------

fn orphan_tmp_path(fx: &Fixture) -> PathBuf {
    fx.user_dir.join(format!(
        "personas/{PERSONA}/ingested_documents/out-9/v1.enc.tmp"
    ))
}

fn plant_orphan_tmp(fx: &Fixture) -> PathBuf {
    let orphan = orphan_tmp_path(fx);
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, b"an import that died before its rename").unwrap();
    orphan
}

#[tokio::test]
async fn an_orphan_tmp_with_no_blob_does_not_block_a_rotation() {
    let fx = Fixture::new().await;
    let orphan = plant_orphan_tmp(&fx);
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
    assert!(!orphan.exists(), "the orphan .tmp was cleared");
}

#[tokio::test]
async fn an_orphan_tmp_with_no_blob_does_not_block_a_resume() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await
        .unwrap_err();
    let orphan = plant_orphan_tmp(&fx);
    let ResumeOutcome::Completed(outcome) = fx.resume_with_new_password().await.unwrap() else {
        panic!("expected completion");
    };
    assert_completed(&fx, &outcome.new_dek).await;
    assert!(!orphan.exists(), "the orphan .tmp was cleared");
}

#[tokio::test]
async fn an_orphan_tmp_with_no_blob_does_not_block_a_restore() {
    let fx = Fixture::new().await;
    let orphan = plant_orphan_tmp(&fx);
    let outcome = fx
        .rotate(RotationRequest::Restore {
            new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
            recovery_public_key: fx.recovery_public_key(),
        })
        .await
        .unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
    assert!(!orphan.exists(), "the orphan .tmp was cleared");
}

// ---------------------------------------------------------------------------
// AUTH-3: a blob that opens under neither key must not leave the account
// stuck half-rotated.
// ---------------------------------------------------------------------------

/// Every recorded file except `skip` opens under `dek` at `epoch`.
async fn assert_all_under_except(fx: &Fixture, dek: &[u8; 32], epoch: u64, skip: &str) {
    for e in fx.expected.iter().filter(|e| e.rel_path != skip) {
        let abs = fx.user_dir.join(&e.rel_path);
        match io::target_for_rel_path(&e.rel_path).unwrap() {
            ItemTarget::Db(t) => {
                let key = io::db_key_for(&t, dek, USER, epoch).unwrap();
                assert_eq!(
                    read_marker(&abs, &key).await.as_deref().map(str::as_bytes),
                    Some(e.content.as_slice()),
                    "{} must open under epoch {epoch}",
                    e.rel_path
                );
            }
            ItemTarget::Blob(b) => {
                assert!(
                    ingest_blob::blob_opens_under(
                        &abs,
                        USER,
                        &b.persona_id,
                        &b.output_id,
                        b.version,
                        dek,
                        epoch
                    )
                    .await
                    .unwrap(),
                    "{} must open under epoch {epoch}",
                    e.rel_path
                );
            }
        }
    }
}

/// The rotation is cleared, the live wraps never changed and the old password
/// opens every file except `skip`.
async fn assert_rolled_back_except(fx: &Fixture, skip: &str) {
    let state = fx.wrapper().await;
    assert_eq!(state.pending_rotation, None, "nothing is left pending");
    assert_eq!(state.wrapper.key_epoch, 1);
    let live = fx.unlock_live(PASSWORD).await.unwrap();
    assert_eq!(*live, *fx.dek, "the old password still works");
    assert_all_under_except(fx, &fx.dek, 1, skip).await;
    assert!(!epoch_guard::is_rotating());
}

fn blob_rel(output: &str, version: i32) -> String {
    format!("personas/{PERSONA}/ingested_documents/{output}/v{version}.enc")
}

const DAMAGED: &[u8] = b"not a blob under any key";

fn plant_damaged_blob(fx: &Fixture) -> PathBuf {
    let path = fx.user_dir.join(blob_rel("out-3", 1));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, DAMAGED).unwrap();
    path
}

/// The rotation completed around the damaged blob: everything else is on the new
/// key, the blob is byte-identical and its row says why.
async fn assert_completed_leaving(fx: &Fixture, outcome: &RotationOutcome, damaged: &Path) {
    assert_all_under_except(fx, &outcome.new_dek, outcome.to_epoch, "").await;
    assert_eq!(fx.wrapper().await.pending_rotation, None);
    assert_eq!(std::fs::read(damaged).unwrap(), DAMAGED, "left as it was");
    let row: (String, Option<String>) = sqlx::query_as(
        "SELECT state, error FROM user_key_rotation_items
         WHERE rotation_id = ? AND rel_path = ?",
    )
    .bind(&outcome.rotation_id)
    .bind(blob_rel("out-3", 1))
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(row.0, "committed");
    assert_eq!(row.1.as_deref(), Some(OPENS_UNDER_NEITHER));
}

#[tokio::test]
async fn a_restore_with_a_damaged_blob_succeeds_and_so_does_the_next_rotation() {
    let fx = Fixture::new().await;
    let damaged = plant_damaged_blob(&fx);
    let restored = fx
        .rotate(RotationRequest::Restore {
            new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
            recovery_public_key: fx.recovery_public_key(),
        })
        .await
        .unwrap();
    assert_completed_leaving(&fx, &restored, &damaged).await;

    // The next sign-in holds the new epoch.
    epoch_guard::set_resident(USER, restored.to_epoch);
    let later = run_rotation(
        &fx.env(),
        &restored.new_dek,
        restored.to_epoch,
        RotationRequest::NewPhrase {
            password: Zeroizing::new(NEW_PASSWORD.to_vec()),
            recovery_entropy: Zeroizing::new([9u8; 32]),
        },
    )
    .await
    .unwrap();
    assert_completed_leaving(&fx, &later, &damaged).await;
}

#[tokio::test]
async fn a_password_change_with_a_damaged_blob_succeeds() {
    let fx = Fixture::new().await;
    let damaged = plant_damaged_blob(&fx);
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    assert_completed_leaving(&fx, &outcome, &damaged).await;
}

#[tokio::test]
async fn a_resume_leaves_a_blob_damaged_since_the_rotation_was_staged() {
    let fx = Fixture::new().await;
    fx.rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await
        .unwrap_err();
    let damaged = plant_damaged_blob_at(&fx, "out-1", 2);
    let ResumeOutcome::Completed(outcome) = fx.resume_with_new_password().await.unwrap() else {
        panic!("expected completion");
    };
    assert_all_under_except(
        &fx,
        &outcome.new_dek,
        outcome.to_epoch,
        &blob_rel("out-1", 2),
    )
    .await;
    assert_eq!(std::fs::read(&damaged).unwrap(), DAMAGED);
}

/// Only "read it, and it does not open" is skipped: a blob that cannot be read
/// may be readable later, so the rotation is refused with nothing changed.
#[cfg(unix)]
#[tokio::test]
async fn a_blob_that_cannot_be_read_stops_the_rotation_before_anything_changes() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new().await;
    let path = fx.user_dir.join(blob_rel("out-1", 2));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = fx.rotate(Fixture::change_password()).await;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let err = result.unwrap_err();
    assert!(
        matches!(&err, RotationError::DatabaseUnreadable { rel_path, .. }
            if rel_path == &blob_rel("out-1", 2)),
        "{err:?}"
    );
    assert_untouched(&fx).await;
}

fn plant_damaged_blob_at(fx: &Fixture, output: &str, version: i32) -> PathBuf {
    let path = fx.user_dir.join(blob_rel(output, version));
    std::fs::write(&path, DAMAGED).unwrap();
    path
}

#[tokio::test]
async fn a_cancel_past_a_staged_blob_that_opens_under_neither_key_rolls_back() {
    // Blob index 8 committed, 9 and 10 not yet moved. Blob 9 then becomes
    // unreadable: the rollback must not stop at it.
    let fx = Fixture::new().await;
    fx.rotate_with_fault(
        FaultPoint::AfterItemCommitted(8),
        Fixture::change_password(),
    )
    .await
    .unwrap_err();
    let broken = blob_rel("out-1", 2);
    std::fs::write(fx.user_dir.join(&broken), b"damaged").unwrap();
    let (pending, new_dek, _) = pending_with_new_key(&fx).await;
    let out = cancel_rotation(&fx.env(), &pending, new_dek).await.unwrap();
    assert!(matches!(out, ResumeOutcome::RolledBack));
    assert_rolled_back_except(&fx, &broken).await;
    assert_eq!(
        std::fs::read(fx.user_dir.join(&broken)).unwrap(),
        b"damaged",
        "left as it was"
    );
}

#[tokio::test]
async fn a_cancel_past_a_committed_blob_that_opens_under_neither_key_rolls_back() {
    // Blobs 8 and 9 committed; blob 8 then becomes unreadable.
    let fx = Fixture::new().await;
    fx.rotate_with_fault(
        FaultPoint::AfterItemCommitted(9),
        Fixture::change_password(),
    )
    .await
    .unwrap_err();
    let broken = blob_rel("out-1", 1);
    std::fs::write(fx.user_dir.join(&broken), b"damaged").unwrap();
    let (pending, new_dek, _) = pending_with_new_key(&fx).await;
    let out = cancel_rotation(&fx.env(), &pending, new_dek).await.unwrap();
    assert!(matches!(out, ResumeOutcome::RolledBack));
    assert_rolled_back_except(&fx, &broken).await;
}

#[tokio::test]
async fn a_rollback_that_cannot_undo_one_file_still_undoes_the_rest() {
    // Every database committed; one of them is then missing. The rollback
    // must carry on to the others and report the failure at the end.
    let fx = Fixture::new().await;
    fx.rotate_with_fault(
        FaultPoint::AfterItemCommitted(9),
        Fixture::change_password(),
    )
    .await
    .unwrap_err();
    let missing = fx.expected[4].rel_path.clone();
    assert!(missing.ends_with(".db"), "{missing}");
    let aside = fx.user_dir.join("moved-aside");
    std::fs::rename(fx.user_dir.join(&missing), &aside).unwrap();
    let (pending, new_dek, _) = pending_with_new_key(&fx).await;
    let err = cancel_rotation(&fx.env(), &pending, new_dek)
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::NeedsResume { .. }), "{err:?}");
    // Everything else is back on the old key already.
    assert_all_under_except(&fx, &fx.dek, 1, &missing).await;
}

mod moving_day_records {
    use super::*;
    use crate::auth::key_rotation_io::DbTarget;
    use crate::auth::subkeys::{self, DbPurpose};
    use crate::persistence::export_event_store::{self, ExportEvent};
    use crate::persistence::persona_import_alias_store;
    use crate::persistence::persona_registry_store::{self, PersonaRegistryEntry};

    fn keys_target() -> DbTarget {
        DbTarget {
            purpose: DbPurpose::IntegrationKeys,
            scope: subkeys::ACCOUNT_SCOPE.to_owned(),
        }
    }

    async fn open_keys(fx: &Fixture, dek: &[u8; 32], epoch: u64) -> sqlx::SqliteConnection {
        let key = io::db_key_for(&keys_target(), dek, USER, epoch).unwrap();
        SqliteConnectOptions::new()
            .filename(fx.user_dir.join("integration_keys.db"))
            .create_if_missing(false)
            .pragma("key", format!("\"x'{}'\"", key.as_str()))
            .pragma("cipher_compatibility", "4")
            .connect()
            .await
            .unwrap()
    }

    /// Rows in all three tables, written by the stores under the first key.
    async fn seed(fx: &Fixture) -> Vec<ExportEvent> {
        let mut conn = open_keys(fx, &fx.dek, 1).await;
        persona_registry_store::insert_conn(
            &mut conn,
            &PersonaRegistryEntry {
                persona_id: "persona-local".to_owned(),
                display_name: "Imported".to_owned(),
                persona_type: "standard".to_owned(),
                color: None,
                created_at: "2026-11-28T10:00:00Z".to_owned(),
            },
        )
        .await
        .unwrap();
        persona_import_alias_store::set_conn(
            &mut conn,
            "persona-in-file",
            "persona-local",
            "2026-11-28T10:00:00Z",
        )
        .await
        .unwrap();
        for (id, at) in [
            ("export-old", "2026-11-20T10:00:00Z"),
            ("export-new", "2026-11-28T10:00:00.5Z"),
        ] {
            let export = crate::moving_day::payload::Export {
                format_version: crate::moving_day::payload::FORMAT_VERSION,
                export_id: id.to_owned(),
                created_at: at.to_owned(),
                personas: vec![crate::moving_day::payload::PersonaBlock {
                    id: "persona-local".to_owned(),
                    name: "Imported".to_owned(),
                    persona_type: None,
                    general: Vec::new(),
                    sections: Vec::new(),
                }],
            };
            export_event_store::record_conn(
                &mut conn,
                &export_event_store::NewExportEvent::from_export(&export, at),
            )
            .await
            .unwrap();
        }
        let events = export_event_store::list_conn(&mut conn).await.unwrap();
        assert_eq!(events.len(), 2);
        conn.close().await.unwrap();
        events
    }

    async fn assert_records(fx: &Fixture, dek: &[u8; 32], epoch: u64, events: &[ExportEvent]) {
        let mut conn = open_keys(fx, dek, epoch).await;
        assert_eq!(
            export_event_store::list_conn(&mut conn).await.unwrap(),
            events
        );
        assert_eq!(
            persona_import_alias_store::lookup_conn(&mut conn, "persona-in-file")
                .await
                .unwrap()
                .as_deref(),
            Some("persona-local")
        );
        conn.close().await.unwrap();
    }

    async fn opens(fx: &Fixture, dek: &[u8; 32], epoch: u64) -> bool {
        let key = io::db_key_for(&keys_target(), dek, USER, epoch).unwrap();
        io::db_opens_under(&fx.user_dir.join("integration_keys.db"), &key).await
    }

    #[tokio::test]
    async fn a_completed_rotation_carries_the_moving_day_records() {
        let fx = Fixture::new().await;
        let events = seed(&fx).await;
        let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
        assert_completed(&fx, &outcome.new_dek).await;
        assert_records(&fx, &outcome.new_dek, 2, &events).await;
        assert!(!opens(&fx, &fx.dek, 1).await, "not under the old key");
    }

    /// The file is the first one re-keyed, so a failure after item 0 rolls back a
    /// file that was already on the new key.
    #[tokio::test]
    async fn a_rolled_back_rotation_keeps_the_moving_day_records() {
        let fx = Fixture::new().await;
        let events = seed(&fx).await;
        let first = io::inventory(&fx.user_dir).await.unwrap().items[0].clone();
        assert_eq!(first.rel_path, "integration_keys.db");
        let err = fx
            .rotate_with_fault(
                FaultPoint::FailAfterItemCommitted(0),
                Fixture::change_password(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, RotationError::RolledBack { .. }), "{err:?}");
        assert_rolled_back(&fx).await;
        assert_records(&fx, &fx.dek, 1, &events).await;
    }

    #[tokio::test]
    async fn a_restore_from_the_recovery_phrase_carries_the_moving_day_records() {
        let fx = Fixture::new().await;
        let events = seed(&fx).await;
        let state = fx.wrapper().await;
        let (secret, _) = data_key::derive_recovery_keypair(&fx.recovery_entropy, USER);
        let recovered = data_key::unseal_dek_with_recovery_key(
            &secret,
            &state.wrapper.recovery_seal,
            USER,
            1,
            state.wrapper.format_version,
        )
        .unwrap();
        let outcome = run_rotation(
            &fx.env(),
            &recovered,
            1,
            RotationRequest::Restore {
                new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
                recovery_public_key: fx.recovery_public_key(),
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.kind, RotationKind::Restore);
        assert_completed(&fx, &outcome.new_dek).await;
        assert_records(&fx, &outcome.new_dek, 2, &events).await;
        assert!(!opens(&fx, &fx.dek, 1).await, "not under the old key");
    }
}

// ---------------------------------------------------------------------------
// Audit M-1: a password change seals the new data key only to a recovery key
// the account itself vouches for. shared.db is plaintext and writable by
// anything running as the user; before the fix a password change sealed the
// new DEK to whatever recovery_public_key_hex held.
// ---------------------------------------------------------------------------

/// Overwrites the live recovery public key in shared.db, as malware, a synced
/// copy or another person on the same login could.
async fn plant_recovery_key(fx: &Fixture, public: &[u8; 32]) {
    sqlx::query("UPDATE user_key_wrappers SET recovery_public_key_hex = ? WHERE user_id = ?")
        .bind(encode_hex(public).to_string())
        .bind(USER)
        .execute(&fx.pool)
        .await
        .unwrap();
}

/// What a planted key buys the attacker: can `secret` open the live seal?
async fn attacker_opens_live_seal(fx: &Fixture, secret: &StaticSecret) -> bool {
    let state = fx.wrapper().await;
    data_key::unseal_dek_with_recovery_key(
        secret,
        &state.wrapper.recovery_seal,
        USER,
        state.wrapper.key_epoch,
        state.wrapper.format_version,
    )
    .is_ok()
}

#[tokio::test]
async fn a_password_change_refuses_a_recovery_key_planted_in_shared_db() {
    let fx = Fixture::new().await;
    let attacker = StaticSecret::from([0x42u8; 32]);
    let attacker_public = x25519_dalek::PublicKey::from(&attacker);
    plant_recovery_key(&fx, attacker_public.as_bytes()).await;

    let result = fx.rotate(Fixture::change_password()).await;

    assert!(
        !attacker_opens_live_seal(&fx, &attacker).await,
        "the new data key was sealed to the attacker's recovery key"
    );
    assert!(
        result.is_err(),
        "the password change must refuse: {result:?}"
    );
    // Refused before anything changed: still epoch 1 under the old password.
    assert_eq!(fx.wrapper().await.wrapper.key_epoch, 1);
    assert_eq!(*fx.unlock_live(PASSWORD).await.unwrap(), *fx.dek);
    fx.assert_all_under(&fx.dek, 1).await;
}

#[tokio::test]
async fn a_password_change_refuses_an_all_zero_recovery_key() {
    let fx = Fixture::new().await;
    plant_recovery_key(&fx, &[0u8; 32]).await;

    let result = fx.rotate(Fixture::change_password()).await;

    // With an all-zero key the seal opens for ANY secret: no Argon2, no phrase.
    let anyone = StaticSecret::from([0x01u8; 32]);
    assert!(
        !attacker_opens_live_seal(&fx, &anyone).await,
        "the new data key was sealed so that anyone can open it"
    );
    assert!(
        result.is_err(),
        "the password change must refuse: {result:?}"
    );
    assert_eq!(fx.wrapper().await.wrapper.key_epoch, 1);
}

#[tokio::test]
async fn a_resume_refuses_a_recovery_key_planted_in_the_staged_rotation() {
    let fx = Fixture::new().await;
    let err = fx
        .rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::SimulatedCrash), "{err:?}");
    let attacker = StaticSecret::from([0x43u8; 32]);
    let attacker_public = x25519_dalek::PublicKey::from(&attacker);
    sqlx::query(
        "UPDATE user_key_rotations SET staged_recovery_public_key_hex = ? \
         WHERE user_id = ? AND finished_at IS NULL",
    )
    .bind(encode_hex(attacker_public.as_bytes()).to_string())
    .bind(USER)
    .execute(&fx.pool)
    .await
    .unwrap();

    let resumed = fx.resume_with_new_password().await;

    assert_ne!(
        &fx.wrapper().await.wrapper.recovery_public_key,
        attacker_public.as_bytes(),
        "the planted staged key became the account's recovery key"
    );
    assert!(
        resumed.is_err(),
        "the resume must refuse: {:?}",
        resumed.is_ok()
    );
}

/// The live recovery key is vouched for by `dek` at the live epoch.
async fn assert_recovery_key_vouched_for(fx: &Fixture, dek: &[u8; 32]) {
    let w = fx.wrapper().await.wrapper;
    let mac = w
        .recovery_key_mac
        .expect("the live wrapper has a recovery key MAC");
    assert!(data_key::recovery_key_mac_verifies(
        dek,
        USER,
        w.key_epoch,
        w.format_version,
        &w.recovery_public_key,
        &mac,
    ));
}

/// Takes the MAC away, as on an account created before shared_051.
async fn forget_recovery_key_mac(fx: &Fixture) {
    sqlx::query("UPDATE user_key_wrappers SET recovery_key_mac_hex = NULL WHERE user_id = ?")
        .bind(USER)
        .execute(&fx.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_password_change_carries_a_vouched_recovery_key_to_the_new_epoch() {
    let fx = Fixture::new().await;
    assert_recovery_key_vouched_for(&fx, &fx.dek).await;
    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
    assert_recovery_key_vouched_for(&fx, &outcome.new_dek).await;
    // The same words still open the new seal.
    let (secret, _) = data_key::derive_recovery_keypair(&fx.recovery_entropy, USER);
    let w = fx.wrapper().await.wrapper;
    let unsealed = data_key::unseal_dek_with_recovery_key(
        &secret,
        &w.recovery_seal,
        USER,
        w.key_epoch,
        w.format_version,
    )
    .unwrap();
    assert_eq!(*unsealed, *outcome.new_dek);
}

#[tokio::test]
async fn an_account_without_a_recovery_key_mac_sets_a_new_phrase_before_a_password_change() {
    let fx = Fixture::new().await;
    forget_recovery_key_mac(&fx).await;

    let refused = fx.rotate(Fixture::change_password()).await.unwrap_err();
    assert!(
        matches!(refused, RotationError::RecoveryKeyUnverified(_)),
        "{refused:?}"
    );
    assert_eq!(fx.wrapper().await.wrapper.key_epoch, 1);
    assert_eq!(fx.wrapper().await.pending_rotation, None);
    fx.assert_all_under(&fx.dek, 1).await;

    // A new phrase does not depend on the stored key and writes a MAC.
    let new_phrase = fx
        .rotate(RotationRequest::NewPhrase {
            password: Zeroizing::new(PASSWORD.to_vec()),
            recovery_entropy: data_key::generate_recovery_entropy().unwrap(),
        })
        .await
        .unwrap();
    assert_recovery_key_vouched_for(&fx, &new_phrase.new_dek).await;
}

#[tokio::test]
async fn a_restore_of_an_account_without_a_recovery_key_mac_writes_one() {
    let fx = Fixture::new().await;
    forget_recovery_key_mac(&fx).await;
    let state = fx.wrapper().await;
    let (secret, _) = data_key::derive_recovery_keypair(&fx.recovery_entropy, USER);
    let recovered = data_key::unseal_dek_with_recovery_key(
        &secret,
        &state.wrapper.recovery_seal,
        USER,
        1,
        state.wrapper.format_version,
    )
    .unwrap();

    let outcome = run_rotation(
        &fx.env(),
        &recovered,
        1,
        RotationRequest::Restore {
            new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
            recovery_public_key: fx.recovery_public_key(),
        },
    )
    .await
    .unwrap();
    assert_completed(&fx, &outcome.new_dek).await;
    assert_recovery_key_vouched_for(&fx, &outcome.new_dek).await;
}

/// The data key a restore unseals with the typed words.
async fn unsealed_by_phrase(fx: &Fixture) -> data_key::SecretBytes {
    let state = fx.wrapper().await;
    let (secret, _) = data_key::derive_recovery_keypair(&fx.recovery_entropy, USER);
    data_key::unseal_dek_with_recovery_key(
        &secret,
        &state.wrapper.recovery_seal,
        USER,
        state.wrapper.key_epoch,
        state.wrapper.format_version,
    )
    .unwrap()
}

async fn restore(fx: &Fixture, old_dek: &[u8; 32]) -> Result<RotationOutcome, RotationError> {
    run_rotation(
        &fx.env(),
        old_dek,
        1,
        RotationRequest::Restore {
            new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
            recovery_public_key: fx.recovery_public_key(),
        },
    )
    .await
}

/// The typed phrase proves the stored key, so a wrong MAC does not keep the
/// owner of the words out, and the restore writes a fresh one.
#[tokio::test]
async fn a_restore_with_the_right_phrase_ignores_a_wrong_mac_and_writes_a_fresh_one() {
    let fx = Fixture::new().await;
    sqlx::query("UPDATE user_key_wrappers SET recovery_key_mac_hex = ? WHERE user_id = ?")
        .bind("ab".repeat(32))
        .bind(USER)
        .execute(&fx.pool)
        .await
        .unwrap();
    let recovered = unsealed_by_phrase(&fx).await;

    let outcome = restore(&fx, &recovered).await.unwrap();

    assert_completed(&fx, &outcome.new_dek).await;
    assert_recovery_key_vouched_for(&fx, &outcome.new_dek).await;
}

/// A public key planted after the old data key was recovered: nothing is
/// sealed to it and nothing changes.
#[tokio::test]
async fn a_restore_refuses_a_planted_recovery_public_key() {
    let fx = Fixture::new().await;
    let recovered = unsealed_by_phrase(&fx).await;
    let attacker = StaticSecret::from([0x44u8; 32]);
    plant_recovery_key(&fx, x25519_dalek::PublicKey::from(&attacker).as_bytes()).await;
    let seal_before = fx.wrapper().await.wrapper.recovery_seal;

    let refused = restore(&fx, &recovered).await.unwrap_err();

    assert!(
        matches!(refused, RotationError::RecoveryKeyUnverified(_)),
        "{refused:?}"
    );
    let state = fx.wrapper().await;
    assert_eq!(state.wrapper.key_epoch, 1);
    assert_eq!(state.wrapper.recovery_seal, seal_before);
    assert_eq!(state.pending_rotation, None);
    fx.assert_all_under(&fx.dek, 1).await;
}

/// A rotation promoted by a build without the recovery key MAC and interrupted
/// before it finished has no staged MAC and can no longer be cancelled. It
/// must still finish, or the account can never be opened again.
#[tokio::test]
async fn a_promoted_rotation_from_before_the_mac_still_finishes() {
    let fx = Fixture::new().await;
    let err = fx
        .rotate_with_fault(FaultPoint::AfterPromote, Fixture::change_password())
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::SimulatedCrash), "{err:?}");
    // What the old build left: no MAC, staged or live.
    sqlx::query("UPDATE user_key_rotations SET staged_recovery_key_mac_hex = NULL")
        .execute(&fx.pool)
        .await
        .unwrap();
    forget_recovery_key_mac(&fx).await;

    let resumed = fx.resume_with_new_password().await;

    assert!(
        matches!(resumed, Ok(ResumeOutcome::Completed(_))),
        "the promoted rotation did not finish: {:?}",
        resumed.err()
    );
    assert_eq!(fx.wrapper().await.pending_rotation, None);
    assert_eq!(fx.wrapper().await.wrapper.recovery_key_mac, None);
}

// ---------------------------------------------------------------------------
// items.id=1028: a damaged database never ends the account
// ---------------------------------------------------------------------------

const MESSAGES: &str = "personas/persona-a/messages.db";

/// Overwrite a few bytes inside one 4 KiB page, so that page no longer
/// authenticates. Page 2 and later leave the file openable.
fn damage_page(path: &Path, page: usize) {
    let mut bytes = std::fs::read(path).unwrap();
    let at = (page - 1) * 4096 + 200;
    assert!(bytes.len() > at + 16, "the database has no page {page}");
    for b in &mut bytes[at..at + 16] {
        *b ^= 0xff;
    }
    std::fs::write(path, bytes).unwrap();
}

/// Break a rule of the schema through SQLite itself: every page is written and
/// authenticates, and quick_check reports the row.
async fn break_structure(path: &Path, key: &str) {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .pragma("key", format!("\"x'{key}'\""))
        .pragma("cipher_compatibility", "4")
        .connect()
        .await
        .unwrap();
    for sql in [
        "CREATE TABLE qr_checked (v INTEGER CHECK (v > 0))",
        "PRAGMA ignore_check_constraints = ON",
        "INSERT INTO qr_checked (v) VALUES (-1)",
    ] {
        sqlx::query(sql).execute(&mut conn).await.unwrap();
    }
    conn.close().await.unwrap();
}

impl Fixture {
    fn db_key(&self, rel: &str, dek: &[u8; 32], epoch: u64) -> String {
        let Some(ItemTarget::Db(t)) = io::target_for_rel_path(rel) else {
            panic!("{rel} is not a database");
        };
        io::db_key_for(&t, dek, USER, epoch).unwrap().to_string()
    }

    fn restore_request(&self) -> RotationRequest {
        RotationRequest::Restore {
            new_password: Zeroizing::new(NEW_PASSWORD.to_vec()),
            recovery_public_key: self.recovery_public_key(),
        }
    }

    /// Stop expecting `rel` among the files that moved to the new key.
    fn forget(&mut self, rel: &str) {
        self.expected.retain(|e| e.rel_path != rel);
    }

    /// `rel` was renamed beside itself and not changed by a byte.
    fn assert_set_aside(&self, rel: &str, bytes: &[u8]) {
        assert!(
            !self.user_dir.join(rel).exists(),
            "{rel} must be moved away"
        );
        let aside = self.user_dir.join(format!("{rel}.damaged-e1"));
        assert_eq!(
            std::fs::read(aside).unwrap(),
            bytes,
            "{rel} must be kept unchanged"
        );
    }

    /// The token of the damage list a change reported.
    async fn damage_token(&self) -> (String, Vec<String>) {
        match self.rotate(Self::change_password()).await {
            Err(RotationError::DataDamaged { token, rel_paths }) => (token, rel_paths),
            other => panic!("expected the damage list, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_restore_sets_a_damaged_database_aside_and_carries_the_rest() {
    let mut fx = Fixture::new().await;
    let path = fx.user_dir.join(MESSAGES);
    damage_page(&path, 2);
    let damaged = std::fs::read(&path).unwrap();
    fx.forget(MESSAGES);

    let request = fx.restore_request();
    let outcome = fx.rotate(request).await.expect("the restore completes");

    fx.assert_set_aside(MESSAGES, &damaged);
    fx.assert_all_under(&outcome.new_dek, 2).await;

    // The kept file is not one the next rotation trips over.
    epoch_guard::set_resident(USER, 2);
    let again = run_rotation(&fx.env(), &outcome.new_dek, 2, Fixture::change_password())
        .await
        .expect("a later rotation ignores the kept file");
    fx.assert_set_aside(MESSAGES, &damaged);
    fx.assert_all_under(&again.new_dek, 3).await;
}

#[tokio::test]
async fn a_change_lists_the_damage_first_and_changes_nothing() {
    let mut fx = Fixture::new().await;
    let path = fx.user_dir.join(MESSAGES);
    damage_page(&path, 2);
    let damaged = std::fs::read(&path).unwrap();

    let (token, rel_paths) = fx.damage_token().await;
    assert_eq!(rel_paths, [MESSAGES]);
    assert_eq!(std::fs::read(&path).unwrap(), damaged);
    assert!(fx.wrapper().await.pending_rotation.is_none());
    assert!(fx.unlock_live(PASSWORD).await.is_ok());

    let mut env = fx.env();
    env.accepted_damage = Some(token);
    let outcome = run_rotation(&env, &fx.dek, 1, Fixture::change_password())
        .await
        .expect("the accepted change completes");
    fx.forget(MESSAGES);
    fx.assert_set_aside(MESSAGES, &damaged);
    fx.assert_all_under(&outcome.new_dek, 2).await;
}

#[tokio::test]
async fn an_accepted_list_that_has_since_grown_is_asked_again() {
    let fx = Fixture::new().await;
    damage_page(&fx.user_dir.join(MESSAGES), 2);
    let (token, _) = fx.damage_token().await;
    damage_page(&fx.user_dir.join("personas/persona-a/outputs.db"), 2);

    let mut env = fx.env();
    env.accepted_damage = Some(token);
    match run_rotation(&env, &fx.dek, 1, Fixture::change_password()).await {
        Err(RotationError::DataDamaged { rel_paths, .. }) => {
            assert_eq!(rel_paths.len(), 2)
        }
        other => panic!("expected to be asked again, got {other:?}"),
    }
    assert!(fx.wrapper().await.pending_rotation.is_none());
}

#[tokio::test]
async fn a_database_whose_structure_check_fails_is_carried_over() {
    let mut fx = Fixture::new().await;
    let path = fx.user_dir.join(MESSAGES);
    break_structure(&path, &fx.db_key(MESSAGES, &fx.dek, 1)).await;
    assert!(
        io::verify_db_key(&path, &fx.db_key(MESSAGES, &fx.dek, 1))
            .await
            .is_err(),
        "the fixture must fail the structure check"
    );

    let outcome = fx
        .rotate(Fixture::change_password())
        .await
        .expect("no confirmation is needed");

    let key = fx.db_key(MESSAGES, &outcome.new_dek, 2);
    assert!(read_marker(&path, &key).await.is_some());
    fx.forget(MESSAGES);
    fx.assert_all_under(&outcome.new_dek, 2).await;
}

#[tokio::test]
async fn nothing_is_set_aside_when_no_database_opens() {
    let fx = Fixture::new().await;
    for e in &fx.expected {
        if e.rel_path.ends_with(".db") {
            damage_page(&fx.user_dir.join(&e.rel_path), 1);
        }
    }
    let request = fx.restore_request();
    assert!(matches!(
        fx.rotate(request).await,
        Err(RotationError::DatabaseUnreadable { .. })
    ));
    assert!(fx.wrapper().await.pending_rotation.is_none());
}

#[tokio::test]
async fn a_restore_no_longer_needs_the_keys_database_to_open() {
    let mut fx = Fixture::new().await;
    let path = fx.user_dir.join("integration_keys.db");
    damage_page(&path, 1);
    let damaged = std::fs::read(&path).unwrap();
    fx.forget("integration_keys.db");
    // items.id=1083: nothing of the folder settings can be read, so a received
    // view copy is set aside.
    let view = "persona_view_shares/share-1/view_cache.db";
    fx.forget(view);

    let request = fx.restore_request();
    let outcome = fx.rotate(request).await.expect("the restore completes");

    assert!(!fx.user_dir.join(view).exists());
    // items.id=1083: a new file takes its place at once, under the new key.
    let aside = fx.user_dir.join("integration_keys.db.damaged-e1");
    assert_eq!(std::fs::read(aside).unwrap(), damaged, "kept unchanged");
    let key = fx.db_key("integration_keys.db", &outcome.new_dek, 2);
    open_keyed(&path, &key).await.close().await.unwrap();
    fx.assert_all_under(&outcome.new_dek, 2).await;
}

/// items.id=1083: the rows of the damaged keys database that can still be read
/// are carried under the new key, and a resume after that keeps them.
#[tokio::test]
async fn a_restore_salvages_the_keys_database_once() {
    let mut fx = Fixture::new().await;
    let path = fx.user_dir.join("integration_keys.db");
    let old = fx.db_key("integration_keys.db", &fx.dek, 1);
    let mut conn = open_keyed(&path, &old).await;
    for sql in [
        "INSERT INTO persona_registry (persona_id, display_name, persona_type, created_at) \
         VALUES ('pe', 'Kept', 'standard', 'now')",
        "CREATE TABLE qr_checked (v INTEGER)",
        "INSERT INTO qr_checked (v) VALUES (1)",
    ] {
        sqlx::query(sql).execute(&mut conn).await.unwrap();
    }
    let page: i64 =
        sqlx::query_scalar("SELECT rootpage FROM sqlite_master WHERE name = 'qr_checked'")
            .fetch_one(&mut conn)
            .await
            .unwrap();
    conn.close().await.unwrap();
    damage_page(&path, page as usize);
    fx.forget("integration_keys.db");

    let request = fx.restore_request();
    let crashed = fx
        .rotate_with_fault(FaultPoint::AfterPromote, request)
        .await;
    assert!(matches!(crashed, Err(RotationError::SimulatedCrash)));
    // As if the run had stopped just after the replacement.
    let new_dek = fx.pending_new_dek().await;
    let new = fx.db_key("integration_keys.db", &new_dek, 2);
    crate::auth::keys_salvage::replace(&path, &old, &new, 1)
        .await
        .unwrap();

    fx.resume_with_new_password()
        .await
        .expect("resume finishes");
    let mut conn = open_keyed(&path, &new).await;
    let kept: String = sqlx::query_scalar("SELECT display_name FROM persona_registry")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    assert_eq!(kept, "Kept");
    assert!(!fx
        .user_dir
        .join("integration_keys.db.damaged-e1-2")
        .exists());
}

#[tokio::test]
async fn a_crash_between_promotion_and_the_rename_is_finished_by_resume() {
    let mut fx = Fixture::new().await;
    let path = fx.user_dir.join(MESSAGES);
    damage_page(&path, 2);
    let damaged = std::fs::read(&path).unwrap();
    fx.forget(MESSAGES);

    let request = fx.restore_request();
    let crashed = fx
        .rotate_with_fault(FaultPoint::AfterPromote, request)
        .await;
    assert!(matches!(crashed, Err(RotationError::SimulatedCrash)));
    assert!(path.exists(), "not renamed before the crash");

    fx.resume_with_new_password()
        .await
        .expect("resume finishes");
    fx.assert_set_aside(MESSAGES, &damaged);
}

#[tokio::test]
async fn damage_found_while_resuming_does_not_strand_the_change() {
    let mut fx = Fixture::new().await;
    let crashed = fx
        .rotate_with_fault(FaultPoint::AfterStage, Fixture::change_password())
        .await;
    assert!(matches!(crashed, Err(RotationError::SimulatedCrash)));
    let path = fx.user_dir.join(MESSAGES);
    damage_page(&path, 2);
    let damaged = std::fs::read(&path).unwrap();
    fx.forget(MESSAGES);

    fx.resume_with_new_password()
        .await
        .expect("resume finishes");
    fx.assert_set_aside(MESSAGES, &damaged);
}

async fn open_keyed(path: &Path, key: &str) -> sqlx::SqliteConnection {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .pragma("key", format!("\"x'{key}'\""))
        .pragma("cipher_compatibility", "4")
        .connect()
        .await
        .unwrap()
}

// items.id=1028: an empty personal.db must not reach a recipient as "the owner
// deleted everything". The owner-side share settings live in integration_keys.db
// and outlive it, so they go with it.
#[tokio::test]
async fn setting_aside_a_personas_facts_stops_sharing_from_it() {
    let mut fx = Fixture::new().await;
    let keys = fx.db_key("integration_keys.db", &fx.dek.clone(), 1);
    let mut conn = open_keyed(&fx.user_dir.join("integration_keys.db"), &keys).await;
    for (persona, share, role) in [
        (PERSONA, "out", "owner"),
        (PERSONA, "in", "recipient"),
        ("another-persona", "out2", "owner"),
    ] {
        sqlx::query(
            "INSERT INTO persona_share_sync_settings
             (persona_id, share_id, role, folder_path, updated_at)
             VALUES (?, ?, ?, '/tmp/shared', '2026-01-01T00:00:00Z')",
        )
        .bind(persona)
        .bind(share)
        .bind(role)
        .execute(&mut conn)
        .await
        .unwrap();
    }
    conn.close().await.unwrap();

    let rel = format!("personas/{PERSONA}/personal.db");
    damage_page(&fx.user_dir.join(&rel), 2);
    fx.forget(&rel);
    let request = fx.restore_request();
    let outcome = fx.rotate(request).await.expect("the restore completes");

    let keys = fx.db_key("integration_keys.db", &outcome.new_dek, 2);
    let mut conn = open_keyed(&fx.user_dir.join("integration_keys.db"), &keys).await;
    let left: Vec<String> =
        sqlx::query_scalar("SELECT share_id FROM persona_share_sync_settings ORDER BY share_id")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    conn.close().await.unwrap();
    assert_eq!(left, ["in", "out2"]);
}

/// A delete or rename that really fails with a Windows code cannot be made on
/// the test machines, so the two calls outside move_item are checked as text.
#[test]
fn the_cleanup_and_set_aside_steps_go_through_the_retry() {
    let engine = include_str!("../key_rotation.rs");
    for needle in [
        "retry_io(run.env, || io::remove_if_exists(tmp)).await?;",
        "retry_io(run.env, || io::set_aside(&abs, run.from_epoch)).await?",
    ] {
        assert!(
            engine.contains(needle),
            "the engine no longer has `{needle}`"
        );
    }
}

/// R29-3 (items.id=1047): a document that opens under neither key is left
/// behind in the same restore (noted OPENS_UNDER_NEITHER). The damaged-data
/// notice lists it with the damaged database, so its footer ("Everything else
/// was carried over") is true.
#[tokio::test]
async fn a_document_left_behind_is_in_the_damaged_data_notice() {
    let mut fx = Fixture::new().await;
    let blob = plant_damaged_blob(&fx);
    let rel = format!("personas/{PERSONA}/personal.db");
    damage_page(&fx.user_dir.join(&rel), 2);
    fx.forget(&rel);
    let request = fx.restore_request();
    fx.rotate(request).await.expect("the restore completes");

    let shown = super::notice_rel_paths(&fx.pool, USER).await.unwrap();
    assert_eq!(shown, [rel, blob_rel("out-3", 1)]);
    assert_eq!(
        std::fs::read(&blob).unwrap(),
        DAMAGED,
        "the document was not carried over"
    );
    super::dismiss_notice(&fx.pool, USER).await.unwrap();
    assert!(super::notice_rel_paths(&fx.pool, USER)
        .await
        .unwrap()
        .is_empty());
}

/// R29-F3 (items.id=1047): setting a Persona's facts aside clears the
/// recipient ('in') share row's last_synced_at, so the next pull takes the
/// sharer's envelope again (persona_sync's pull_if_newer pulls when it is
/// unset) and refills the emptied copy without the sharer changing anything.
/// The owner rows are still deleted.
#[tokio::test]
async fn a_set_aside_recipient_share_pulls_again() {
    let mut fx = Fixture::new().await;
    let keys = fx.db_key("integration_keys.db", &fx.dek.clone(), 1);
    let mut conn = open_keyed(&fx.user_dir.join("integration_keys.db"), &keys).await;
    sqlx::query(
        "INSERT INTO persona_share_sync_settings
         (persona_id, share_id, role, folder_path, last_synced_at, updated_at)
         VALUES (?, 'in', 'recipient', '/tmp/shared', '2026-06-01T00:00:00Z',
                 '2026-01-01T00:00:00Z'),
                (?, 'out', 'owner', '/tmp/shared', '2026-06-01T00:00:00Z',
                 '2026-01-01T00:00:00Z')",
    )
    .bind(PERSONA)
    .bind(PERSONA)
    .execute(&mut conn)
    .await
    .unwrap();
    conn.close().await.unwrap();

    let rel = format!("personas/{PERSONA}/personal.db");
    damage_page(&fx.user_dir.join(&rel), 2);
    fx.forget(&rel);
    let request = fx.restore_request();
    let outcome = fx.rotate(request).await.expect("the restore completes");

    let keys = fx.db_key("integration_keys.db", &outcome.new_dek, 2);
    let mut conn = open_keyed(&fx.user_dir.join("integration_keys.db"), &keys).await;
    let kept: Option<String> = sqlx::query_scalar(
        "SELECT last_synced_at FROM persona_share_sync_settings WHERE share_id = 'in'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    let owners: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM persona_share_sync_settings WHERE role = 'owner'")
            .fetch_one(&mut conn)
            .await
            .unwrap();
    conn.close().await.unwrap();
    assert_eq!(kept, None, "the recipient copy is pulled again");
    assert_eq!(owners, 0, "the owner rows are gone");
}

/// items.id=659 step 6: a password change rotates the data key, and the
/// account's group member keys change with it. The successor is signed by the
/// OLD key while the old data key is still in memory, and the admin's roster
/// moves to the new epoch and is re-signed with the new key.
#[tokio::test]
async fn a_password_change_signs_a_successor_for_every_group_of_the_account() {
    use crate::auth::group_signing;
    use crate::persistence::{group_key_store, group_member_store, group_store};
    let fx = Fixture::new().await;
    let group = "group-rot";
    let group_key = [0x77u8; 32];
    let group_key_hex = key_hex(&group_key);
    let old_hex = key_hex(&fx.dek);
    sqlx::query("INSERT OR IGNORE INTO personas (id, created_at) VALUES (?, 't')")
        .bind(PERSONA)
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_personas (user_id, persona_id, joined_at) VALUES (?, ?, 't')")
        .bind(USER)
        .bind(PERSONA)
        .execute(&fx.pool)
        .await
        .unwrap();
    group_key_store::save_group_key_at_generation(
        USER,
        PERSONA,
        &old_hex,
        group,
        &group_key_hex,
        "t",
        Some("G"),
        1,
    )
    .await
    .unwrap();
    let member = group_signing::new_member_id().unwrap();
    let old_key = group_signing::signing_key(&fx.dek, group, PERSONA, USER, 1).unwrap();
    let mut conn = group_store::open_group_db(PERSONA, group, &group_key_hex)
        .await
        .unwrap();
    group_member_store::seed_creator(&mut conn, group, PERSONA, &member, 1, &old_key, "t")
        .await
        .unwrap();
    drop(conn);

    let outcome = fx.rotate(Fixture::change_password()).await.unwrap();
    let new_dek = outcome.new_dek.clone();

    let mut conn = group_store::open_group_db(PERSONA, group, &group_key_hex)
        .await
        .unwrap();
    let new_key = group_signing::signing_key(&new_dek, group, PERSONA, USER, 2).unwrap();
    assert_eq!(
        group_member_store::pinned_key(&mut conn, &member, 2)
            .await
            .unwrap(),
        Some(new_key.verifying_key().to_bytes()),
        "the new key is pinned for the new epoch"
    );
    assert!(
        group_member_store::pinned_key(&mut conn, &member, 1)
            .await
            .unwrap()
            .is_some(),
        "the old one stays for what it signed"
    );
    let state = group_member_store::roster_state(&mut conn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((state.admin_epoch, state.generation), (2, 2));
    let roster = group_member_store::current_roster(&mut conn, group)
        .await
        .unwrap()
        .unwrap();
    group_signing::verify_roster(
        &roster,
        &state.signature,
        &new_key.verifying_key().to_bytes(),
    )
    .expect("signed by the new key");
    let successors = group_member_store::list_successors(&mut conn, group)
        .await
        .unwrap();
    assert_eq!(successors.len(), 1);
    group_signing::verify_successor(
        &successors[0].statement,
        &successors[0].signature,
        &old_key.verifying_key().to_bytes(),
    )
    .expect("signed by the old key");
}

/// The successor step reads each persona's personal.db and must never create
/// one: a database set aside (or missing) stays absent.
#[tokio::test]
async fn the_group_key_read_does_not_create_a_missing_database() {
    let fx = Fixture::new().await;
    let missing = fx
        .user_dir
        .join("personas")
        .join("nobody")
        .join("personal.db");
    std::fs::create_dir_all(missing.parent().unwrap()).unwrap();
    let r = io::read_group_keys(&missing, &key_hex(&fx.dek)).await;
    assert!(r.is_err());
    assert!(!missing.exists());
}

/// The group key strings come back wrapped, so the caller's copies are wiped,
/// and the read returns what personal.db holds.
#[tokio::test]
async fn the_group_keys_read_back_in_a_zeroizing_wrapper() {
    let fx = Fixture::new().await;
    sqlx::query("INSERT OR IGNORE INTO personas (id, created_at) VALUES (?, 't')")
        .bind(PERSONA)
        .execute(&fx.pool)
        .await
        .unwrap();
    crate::persistence::group_key_store::save_group_key_at_generation(
        USER,
        PERSONA,
        &key_hex(&fx.dek),
        "group-z",
        &key_hex(&[0x55u8; 32]),
        "t",
        Some("Z"),
        1,
    )
    .await
    .unwrap();
    let target = io::DbTarget {
        purpose: crate::auth::subkeys::DbPurpose::Personal,
        scope: PERSONA.to_owned(),
    };
    let db_key = io::db_key_for(&target, &fx.dek, USER, 1).unwrap();
    let path = fx
        .user_dir
        .join("personas")
        .join(PERSONA)
        .join("personal.db");
    let rows: Vec<(String, zeroize::Zeroizing<String>)> =
        io::read_group_keys(&path, &db_key).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "group-z");
    assert_eq!(rows[0].1.as_str(), key_hex(&[0x55u8; 32]).as_str());
}

// --- group successor statements (items.id=1070 M2) --------------------------

const GROUP: &str = "group-rot";
const GROUP_KEY_HEX: &str = "7777777777777777777777777777777777777777777777777777777777777777";

/// PERSONA is the creator and admin of one group: its shared.db row, its
/// personal.db group key and its group.db signed with the epoch-1 key.
async fn seed_owned_group(fx: &Fixture) {
    crate::persistence::persona_store::create_persona_anchor_for_test(&fx.pool, PERSONA, USER)
        .await
        .unwrap();
    crate::persistence::group_key_store::save_group_key_at_generation(
        USER,
        PERSONA,
        &key_hex(&fx.dek),
        GROUP,
        GROUP_KEY_HEX,
        &crate::providers::utils::now(),
        Some("Group"),
        1,
    )
    .await
    .unwrap();
    let key = crate::auth::group_signing::signing_key(&fx.dek, GROUP, PERSONA, USER, 1).unwrap();
    let mut conn = crate::persistence::group_store::open_group_db(PERSONA, GROUP, GROUP_KEY_HEX)
        .await
        .unwrap();
    crate::persistence::group_member_store::seed_creator(
        &mut conn,
        GROUP,
        PERSONA,
        &"a".repeat(32),
        1,
        &key,
        &crate::providers::utils::now(),
    )
    .await
    .unwrap();
    conn.close().await.unwrap();
}

/// (statements held, roster generation, roster admin epoch)
async fn group_state() -> (usize, u64, u64) {
    let mut conn = crate::persistence::group_store::open_group_db(PERSONA, GROUP, GROUP_KEY_HEX)
        .await
        .unwrap();
    let statements = crate::persistence::group_member_store::list_successors(&mut conn, GROUP)
        .await
        .unwrap()
        .len();
    let roster = crate::persistence::group_member_store::roster_state(&mut conn)
        .await
        .unwrap()
        .unwrap();
    conn.close().await.unwrap();
    (statements, roster.generation, roster.admin_epoch)
}

/// The window the review found: the old data key was cleared and the
/// statements were not yet made. They are made first now.
#[tokio::test]
async fn a_stop_after_the_rotation_finished_leaves_the_successor_made() {
    let fx = Fixture::new().await;
    seed_owned_group(&fx).await;
    let err = fx
        .rotate_with_fault(
            FaultPoint::AfterFinishBeforeInstall,
            Fixture::change_password(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::SimulatedCrash));
    assert_eq!(fx.wrapper().await.pending_rotation, None);
    assert_eq!(group_state().await, (1, 2, 2));
}

#[tokio::test]
async fn a_resume_of_a_promoted_rotation_makes_the_successor() {
    let fx = Fixture::new().await;
    seed_owned_group(&fx).await;
    fx.rotate_with_fault(FaultPoint::AfterPromote, Fixture::change_password())
        .await
        .unwrap_err();
    assert_eq!(group_state().await, (0, 1, 1));
    fx.resume_with_new_password().await.unwrap();
    assert_eq!(group_state().await, (1, 2, 2));
}

#[tokio::test]
async fn a_resume_after_the_successor_was_made_makes_no_second_one() {
    let fx = Fixture::new().await;
    seed_owned_group(&fx).await;
    let err = fx
        .rotate_with_fault(
            FaultPoint::AfterSuccessorsBeforeFinish,
            Fixture::change_password(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, RotationError::SimulatedCrash));
    assert!(fx.wrapper().await.pending_rotation.is_some());
    assert_eq!(group_state().await, (1, 2, 2));
    fx.resume_with_new_password().await.unwrap();
    assert_eq!(group_state().await, (1, 2, 2));
}

// handoff 28 task 213: a test that catches a mutation no other test noticed.
include!("mutation_guard_213_tests.rs");
