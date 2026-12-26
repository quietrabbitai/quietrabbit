// src-tauri/src/providers/local_model_reconcile.rs
//
// items.id=598: when QR's own sidecar comes up, make `providers.installed` on
// every local_model row agree with what the sidecar actually lists in
// `/api/tags`, in both directions:
//
// - listed with its pinned digest (items.id=1035) and marked not installed:
//   marked installed. This covers a crash after a pull finished but before
//   the flag was set, and a model put in QR's own model directory some other
//   way (it counts, as the item recommends, but only with the pinned digest,
//   the same test every inference call makes);
// - not listed, or listed under a digest that is not the pinned one, and
//   marked installed: marked not installed. This covers a model removed
//   outside QR, which nothing else ever corrected.
//
// What it never does: touch `qr_disabled_by_user` (the user's "keep the files,
// stop using it" choice), delete or pull anything, or change anything when the
// sidecar is not trusted or its list cannot be read. The writes go through the
// two install-state setters the install and delete paths already use, under
// `ollama_install::MODEL_STATE_LOCK`, so an install or delete in flight cannot
// interleave with the read and the writes. Each change is logged.

use crate::persistence::provider_store::{self, LocalModelInstallRow};
use crate::providers::curated_models;
use crate::providers::ollama_client::{is_cloud_model_tag, OllamaClient, TagEntry};
use crate::providers::ollama_install::MODEL_STATE_LOCK;

/// Why a row is to be marked not installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotInstalledBecause {
    /// The sidecar does not list the tag.
    NotListed,
    /// The sidecar lists it, but not with QR's pinned digest (or QR has no pin
    /// for it, or it has no digest): inference would refuse it.
    DigestNotPinned,
    /// The tag names a remote (cloud) model, which is never a local install.
    CloudTag,
}

/// One change the sidecar's list calls for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flip {
    Installed {
        id: String,
        tag: String,
    },
    NotInstalled {
        id: String,
        tag: String,
        because: NotInstalledBecause,
    },
}

/// What one reconciliation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// The sidecar was not trusted or its list could not be read: nothing changed.
    SidecarUnreadable,
    /// The local_model rows could not be read: nothing changed.
    StoreUnreadable,
    /// The changes made, and how many of the planned ones failed to write.
    Applied { changed: Vec<Flip>, failed: usize },
}

/// Whether the sidecar's list shows `tag` as a model QR may use.
///
/// The compiled pins only, not providers::pin_set (items.id=1061): the rows
/// flagged here are in shared.db, which every account reads, and an account's
/// added models are never rows there.
fn listed_state(tag: &str, tags: &[TagEntry]) -> Result<(), NotInstalledBecause> {
    if is_cloud_model_tag(tag) {
        return Err(NotInstalledBecause::CloudTag);
    }
    let entry = tags
        .iter()
        .find(|t| t.name == tag)
        .ok_or(NotInstalledBecause::NotListed)?;
    match entry.digest.as_deref() {
        Some(d) if curated_models::digest_matches_pin(tag, d) => Ok(()),
        _ => Err(NotInstalledBecause::DigestNotPinned),
    }
}

/// The changes that make each row's `installed` agree with `tags`. Pure. A
/// row with no tag is left alone; a listed model with no row is ignored.
pub fn plan(rows: &[LocalModelInstallRow], tags: &[TagEntry]) -> Vec<Flip> {
    rows.iter()
        .filter_map(|row| {
            let tag = row.local_model_tag.as_deref()?;
            match (listed_state(tag, tags), row.installed) {
                (Ok(()), false) => Some(Flip::Installed {
                    id: row.id.clone(),
                    tag: tag.to_owned(),
                }),
                (Err(because), true) => Some(Flip::NotInstalled {
                    id: row.id.clone(),
                    tag: tag.to_owned(),
                    because,
                }),
                _ => None,
            }
        })
        .collect()
}

async fn apply(pool: &sqlx::SqlitePool, flips: Vec<Flip>) -> ReconcileOutcome {
    let mut changed = Vec::new();
    let mut failed = 0;
    for flip in flips {
        let result = match &flip {
            Flip::Installed { id, tag } => {
                provider_store::set_local_model_installed(
                    pool,
                    id,
                    curated_models::pinned_digest(tag),
                )
                .await
            }
            Flip::NotInstalled { id, .. } => {
                provider_store::set_local_model_uninstalled(pool, id).await
            }
        };
        match (&flip, result) {
            (Flip::Installed { id, tag }, Ok(())) => log::info!(
                "local_model_reconcile: '{id}' ({tag}) marked installed: the sidecar lists it \
                 with its pinned digest (items.id=598)"
            ),
            (Flip::NotInstalled { id, tag, because }, Ok(())) => log::info!(
                "local_model_reconcile: '{id}' ({tag}) marked not installed: {} (items.id=598)",
                match because {
                    NotInstalledBecause::NotListed => "the sidecar does not list it",
                    NotInstalledBecause::DigestNotPinned =>
                        "the sidecar lists it without its pinned digest",
                    NotInstalledBecause::CloudTag => "its tag names a remote model",
                }
            ),
            (_, Err(e)) => {
                log::warn!("local_model_reconcile: could not apply {flip:?}: {e} (items.id=598)");
                failed += 1;
                continue;
            }
        }
        changed.push(flip);
    }
    ReconcileOutcome::Applied { changed, failed }
}

/// Reads the sidecar's list and the local_model rows and makes them agree,
/// all under `MODEL_STATE_LOCK`. Called each time the sidecar comes up
/// (`ollama_sidecar::run_sidecar_with`, wired in main.rs). Never raises.
pub async fn reconcile_with_sidecar(
    pool: &sqlx::SqlitePool,
    client: &OllamaClient,
) -> ReconcileOutcome {
    let _state = MODEL_STATE_LOCK.lock().await;
    let Some(tags) = client.list_tags().await else {
        log::warn!(
            "local_model_reconcile: the sidecar's model list could not be read; the installed \
             flags are left as they are (items.id=598)"
        );
        return ReconcileOutcome::SidecarUnreadable;
    };
    let rows = match provider_store::list_local_model_install_state(pool).await {
        Ok(rows) => rows,
        Err(e) => {
            log::warn!(
                "local_model_reconcile: the local models could not be read: {e}; nothing \
                 changed (items.id=598)"
            );
            return ReconcileOutcome::StoreUnreadable;
        }
    };
    let flips = plan(&rows, &tags);
    if flips.is_empty() {
        log::info!(
            "local_model_reconcile: the installed flags already match the sidecar's {} \
             listed model(s) (items.id=598)",
            tags.len()
        );
    }
    apply(pool, flips).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::persistence::provider_store::get_provider;
    use crate::providers::loopback_test_server::{Canned, LoopbackServer};

    fn row(id: &str, tag: Option<&str>, installed: bool) -> LocalModelInstallRow {
        LocalModelInstallRow {
            id: id.to_owned(),
            local_model_tag: tag.map(str::to_owned),
            installed,
        }
    }

    fn entry(name: &str, digest: Option<&str>) -> TagEntry {
        TagEntry {
            name: name.to_owned(),
            digest: digest.map(str::to_owned),
        }
    }

    fn pin(tag: &str) -> &'static str {
        curated_models::pinned_digest(tag).expect("a pinned tag")
    }

    #[test]
    fn a_listed_pinned_model_marked_not_installed_is_marked_installed() {
        let rows = [row("ollama:llama3.1:8b", Some("llama3.1:8b"), false)];
        let tags = [entry("llama3.1:8b", Some(pin("llama3.1:8b")))];
        assert_eq!(
            plan(&rows, &tags),
            [Flip::Installed {
                id: "ollama:llama3.1:8b".into(),
                tag: "llama3.1:8b".into()
            }]
        );
        // Ollama's bare hex and a sha256: prefix are the same digest.
        let prefixed = [entry(
            "llama3.1:8b",
            Some(&format!("sha256:{}", pin("llama3.1:8b"))),
        )];
        assert_eq!(plan(&rows, &prefixed).len(), 1);
    }

    #[test]
    fn a_model_the_sidecar_does_not_list_is_marked_not_installed() {
        let rows = [row("ollama:llama3.2:3b", Some("llama3.2:3b"), true)];
        assert_eq!(
            plan(&rows, &[]),
            [Flip::NotInstalled {
                id: "ollama:llama3.2:3b".into(),
                tag: "llama3.2:3b".into(),
                because: NotInstalledBecause::NotListed
            }]
        );
        // A near name is not the model: matching is exact, like every call.
        let near = [entry("llama3.2:latest", Some(pin("llama3.2:3b")))];
        assert_eq!(plan(&rows, &near).len(), 1);
    }

    #[test]
    fn a_listed_model_without_its_pinned_digest_is_not_installed() {
        let rows = [row("ollama:qwen2.5:7b", Some("qwen2.5:7b"), true)];
        for digest in [Some("0000"), None, Some(pin("llama3.1:8b"))] {
            assert_eq!(
                plan(&rows, &[entry("qwen2.5:7b", digest)]),
                [Flip::NotInstalled {
                    id: "ollama:qwen2.5:7b".into(),
                    tag: "qwen2.5:7b".into(),
                    because: NotInstalledBecause::DigestNotPinned
                }],
                "{digest:?}"
            );
        }
        // And one marked not installed stays that way.
        let off = [row("ollama:qwen2.5:7b", Some("qwen2.5:7b"), false)];
        assert!(plan(&off, &[entry("qwen2.5:7b", Some("0000"))]).is_empty());
    }

    #[test]
    fn rows_that_already_agree_and_rows_without_a_tag_are_left_alone() {
        let rows = [
            row("a", Some("llama3.1:8b"), true),
            row("b", Some("llama3.2:3b"), false),
            row("c", None, true),
        ];
        let tags = [
            entry("llama3.1:8b", Some(pin("llama3.1:8b"))),
            entry("mistral:7b", Some("ffff")),
        ];
        assert!(plan(&rows, &tags).is_empty());
    }

    #[test]
    fn a_cloud_tag_is_never_installed() {
        let rows = [row("x", Some("gpt-oss:120b-cloud"), true)];
        let tags = [entry("gpt-oss:120b-cloud", Some("abcd"))];
        assert_eq!(
            plan(&rows, &tags),
            [Flip::NotInstalled {
                id: "x".into(),
                tag: "gpt-oss:120b-cloud".into(),
                because: NotInstalledBecause::CloudTag
            }]
        );
    }

    #[test]
    fn parse_tags_refuses_a_body_without_a_models_list() {
        use serde_json::json;
        assert_eq!(parse(json!({})), None);
        assert_eq!(parse(json!({"models": "x"})), None);
        assert_eq!(parse(json!({"models": []})), Some(vec![]));
        assert_eq!(
            parse(json!({"models": [{"model": "no-name"}, {"name": "a:1", "digest": "d"}]})),
            Some(vec![entry("a:1", Some("d"))])
        );
    }

    fn parse(v: serde_json::Value) -> Option<Vec<TagEntry>> {
        crate::providers::ollama_client::parse_tags(&v)
    }

    // -- against a real shared.db and a stand-in sidecar ------------------------------

    struct Root {
        _dir: tempfile::TempDir,
        saved: Option<String>,
    }

    impl Root {
        fn new() -> Self {
            let saved = std::env::var("QR_DATA_ROOT").ok();
            let dir = tempfile::tempdir().expect("tempdir");
            std::env::set_var("QR_DATA_ROOT", dir.path());
            Root { _dir: dir, saved }
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            crate::ollama_sidecar::force_trust_for_test(false);
            match self.saved.take() {
                Some(v) => std::env::set_var("QR_DATA_ROOT", v),
                None => std::env::remove_var("QR_DATA_ROOT"),
            }
        }
    }

    async fn shared_pool() -> sqlx::SqlitePool {
        crate::persistence::migrations::migrate_shared_db()
            .await
            .expect("shared.db migrates");
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
            &crate::providers::utils::db_path_shared(),
        ))
        .await
        .expect("shared.db opens")
    }

    async fn installed(pool: &sqlx::SqlitePool, id: &str) -> (bool, bool, Option<String>) {
        let p = get_provider(pool, id).await.unwrap().expect("seeded row");
        (p.installed, p.qr_disabled_by_user, p.local_model_digest)
    }

    fn listing(models: &[(&str, &str)]) -> Canned {
        let models: Vec<_> = models
            .iter()
            .map(|(n, d)| serde_json::json!({"name": n, "model": n, "digest": d}))
            .collect();
        Canned::json(200, &serde_json::json!({ "models": models }).to_string())
    }

    /// Both directions against the seeded catalog, the user's disable choice
    /// kept, and a second pass changes nothing.
    #[tokio::test]
    async fn the_sidecar_list_sets_the_flags_both_ways_and_keeps_the_users_choice() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = Root::new();
        let pool = shared_pool().await;
        // Present on disk, flag 0 (the crash after a pull).
        // Flag 1, removed outside QR, and disabled by the user.
        provider_store::set_local_model_installed(&pool, "ollama:llama3.2:3b", Some("old"))
            .await
            .unwrap();
        provider_store::set_local_model_disabled(&pool, "ollama:llama3.2:3b", true)
            .await
            .unwrap();
        // Flag 1, listed under a digest that is not the pin.
        provider_store::set_local_model_installed(&pool, "ollama:qwen2.5:7b", None)
            .await
            .unwrap();
        assert!(!installed(&pool, "ollama:llama3.1:8b").await.0);

        let body = listing(&[
            ("llama3.1:8b", pin("llama3.1:8b")),
            ("qwen2.5:7b", "0123"),
            ("someone-elses:model", "4567"),
        ]);
        let server = LoopbackServer::start(vec![body]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        crate::ollama_sidecar::force_trust_for_test(true);

        let first = reconcile_with_sidecar(&pool, &OllamaClient::new()).await;
        let ReconcileOutcome::Applied { changed, failed } = &first else {
            panic!("{first:?}");
        };
        assert_eq!(*failed, 0);
        assert_eq!(changed.len(), 3, "{changed:?}");

        assert_eq!(
            installed(&pool, "ollama:llama3.1:8b").await,
            (true, false, Some(pin("llama3.1:8b").to_owned()))
        );
        assert_eq!(
            installed(&pool, "ollama:llama3.2:3b").await,
            (false, true, None),
            "removed outside QR: not installed, and the user's disable is kept"
        );
        assert_eq!(
            installed(&pool, "ollama:qwen2.5:7b").await,
            (false, false, None)
        );

        let second = reconcile_with_sidecar(&pool, &OllamaClient::new()).await;
        assert_eq!(
            second,
            ReconcileOutcome::Applied {
                changed: vec![],
                failed: 0
            }
        );
        let paths: Vec<String> = server.captured().into_iter().map(|c| c.path).collect();
        assert_eq!(paths, ["/api/tags", "/api/tags"]);
    }

    /// An unreadable list, a malformed list and an untrusted sidecar change
    /// nothing; the untrusted sidecar is not even contacted.
    #[tokio::test]
    async fn nothing_changes_when_the_list_cannot_be_read() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = Root::new();
        let pool = shared_pool().await;
        provider_store::set_local_model_installed(&pool, "ollama:llama3.2:3b", Some("d"))
            .await
            .unwrap();
        let before = installed(&pool, "ollama:llama3.2:3b").await;

        for canned in [
            Canned::json(500, "{}"),
            Canned::json(200, "{\"error\":\"x\"}"),
            Canned::json(200, "not json"),
        ] {
            let server = LoopbackServer::start(vec![canned]);
            let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
            crate::ollama_sidecar::force_trust_for_test(true);
            let out = reconcile_with_sidecar(&pool, &OllamaClient::new()).await;
            assert_eq!(out, ReconcileOutcome::SidecarUnreadable);
            assert_eq!(installed(&pool, "ollama:llama3.2:3b").await, before);
        }

        let server = LoopbackServer::start(vec![listing(&[])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        crate::ollama_sidecar::force_trust_for_test(false);
        let out = reconcile_with_sidecar(&pool, &OllamaClient::new()).await;
        assert_eq!(out, ReconcileOutcome::SidecarUnreadable);
        assert_eq!(installed(&pool, "ollama:llama3.2:3b").await, before);
        assert!(
            server.captured().is_empty(),
            "an untrusted sidecar is not contacted"
        );
    }

    /// The list is read inside MODEL_STATE_LOCK: while an install or delete
    /// holds it, the reconciliation neither reads nor writes.
    #[tokio::test]
    async fn the_reconciliation_waits_for_an_install_or_delete_in_flight() {
        let _lock = crate::test_support::ENV_MUTEX.lock().await;
        let _root = Root::new();
        let pool = shared_pool().await;
        let server = LoopbackServer::start(vec![listing(&[("llama3.1:8b", pin("llama3.1:8b"))])]);
        let _port = crate::ollama_sidecar::ForcedPortGuard::set(server.port());
        crate::ollama_sidecar::force_trust_for_test(true);

        let held = MODEL_STATE_LOCK.lock().await;
        let task = {
            let pool = pool.clone();
            tokio::spawn(async move { reconcile_with_sidecar(&pool, &OllamaClient::new()).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!task.is_finished());
        assert!(
            server.captured().is_empty(),
            "no read while the lock is held"
        );
        assert!(!installed(&pool, "ollama:llama3.1:8b").await.0);
        drop(held);

        let out = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("finishes once the lock is free")
            .unwrap();
        assert!(matches!(out, ReconcileOutcome::Applied { ref changed, .. } if changed.len() == 1));
        assert!(installed(&pool, "ollama:llama3.1:8b").await.0);
    }
}
