// src-tauri/src/commands/chat_destinations_tests.rs
//
// items.id=742: every reason code, through the pure decision and through the
// real listing against a scratch data root (shared.db, the encrypted key and
// spend stores). No network.

use chrono::Utc;

use super::*;
use crate::persistence::persona_store;
use crate::persistence::provider_spend_store::{LimitSpec, NewReservation, ScopeKind};
use crate::test_support::ENV_MUTEX;

// -- pure ---------------------------------------------------------------------------

fn ok_facts() -> ApiFacts {
    ApiFacts {
        has_key: true,
        model: ApiModel::Runnable("m".into()),
        ceiling_permits: true,
        privacy_filter: true,
        limit_reached: false,
    }
}

#[test]
fn an_api_destination_with_everything_in_place_is_available() {
    assert_eq!(api_reason(&ok_facts()), None);
}

#[test]
fn each_api_reason_on_its_own() {
    let cases = [
        (
            ApiFacts {
                has_key: false,
                ..ok_facts()
            },
            DestinationReason::NoKey,
        ),
        (
            ApiFacts {
                model: ApiModel::Retired("m".into()),
                ..ok_facts()
            },
            DestinationReason::RetiredModel,
        ),
        (
            ApiFacts {
                model: ApiModel::Unavailable(None),
                ..ok_facts()
            },
            DestinationReason::ModelUnavailable,
        ),
        (
            ApiFacts {
                ceiling_permits: false,
                ..ok_facts()
            },
            DestinationReason::PersonaCeiling,
        ),
        (
            ApiFacts {
                privacy_filter: false,
                ..ok_facts()
            },
            DestinationReason::PrivacyFilterMissing,
        ),
        (
            ApiFacts {
                limit_reached: true,
                ..ok_facts()
            },
            DestinationReason::LimitReached,
        ),
    ];
    for (facts, want) in cases {
        assert_eq!(api_reason(&facts), Some(want), "{facts:?}");
    }
}

#[test]
fn one_reason_wins_in_the_stated_order() {
    let everything_wrong = ApiFacts {
        has_key: false,
        model: ApiModel::Retired("m".into()),
        ceiling_permits: false,
        privacy_filter: false,
        limit_reached: true,
    };
    assert_eq!(
        api_reason(&everything_wrong),
        Some(DestinationReason::NoKey)
    );
    let keyed = ApiFacts {
        has_key: true,
        ..everything_wrong.clone()
    };
    assert_eq!(api_reason(&keyed), Some(DestinationReason::RetiredModel));
    let runnable = ApiFacts {
        model: ApiModel::Runnable("m".into()),
        ..keyed
    };
    assert_eq!(
        api_reason(&runnable),
        Some(DestinationReason::PersonaCeiling)
    );
    let permitted = ApiFacts {
        ceiling_permits: true,
        ..runnable
    };
    assert_eq!(
        api_reason(&permitted),
        Some(DestinationReason::PrivacyFilterMissing)
    );
    let filtered = ApiFacts {
        privacy_filter: true,
        ..permitted
    };
    assert_eq!(api_reason(&filtered), Some(DestinationReason::LimitReached));
}

#[test]
fn every_reason_has_its_availability_and_fix() {
    use DestinationFix as F;
    use DestinationReason as R;
    let table = [
        (R::NotInstalled, Availability::Hidden, Some(F::InstallModel)),
        (
            R::DisabledByUser,
            Availability::Hidden,
            Some(F::EnableModel),
        ),
        (R::NoKey, Availability::Hidden, Some(F::AddKey)),
        (R::RetiredModel, Availability::Blocked, Some(F::ChooseModel)),
        (
            R::ModelUnavailable,
            Availability::Blocked,
            Some(F::ChooseModel),
        ),
        (
            R::PersonaCeiling,
            Availability::Blocked,
            Some(F::RaiseCeiling),
        ),
        (R::PrivacyFilterMissing, Availability::Blocked, None),
        (R::LimitReached, Availability::Blocked, Some(F::RaiseLimit)),
    ];
    for (reason, availability, fix) in table {
        assert_eq!(hidden_or_blocked(reason), availability, "{reason:?}");
        assert_eq!(fix_for(reason), fix, "{reason:?}");
    }
}

#[test]
fn the_codes_on_the_wire_are_snake_case() {
    let d = ChatDestination {
        kind: DestinationKind::Api,
        provider_id: "p".into(),
        model_id: None,
        display_name: "P".into(),
        availability: Availability::Blocked,
        reason: Some(DestinationReason::PrivacyFilterMissing),
        fix: None,
    };
    let v = serde_json::to_value(&d).unwrap();
    assert_eq!(v["kind"], "api");
    assert_eq!(v["availability"], "blocked");
    assert_eq!(v["reason"], "privacy_filter_missing");
    assert!(v["fix"].is_null());
    assert_eq!(
        serde_json::to_value(DestinationFix::RaiseCeiling).unwrap(),
        "raise_ceiling"
    );
}

// -- against real stores ------------------------------------------------------------

const USER: &str = "dest-user";
const PERSONA: &str = "dest-persona";
const KEY: &str = "0707070707070707070707070707070707070707070707070707070707070707";

struct Rig {
    pool: sqlx::SqlitePool,
    provider: String,
    model: String,
    /// Where the rig put shared.db, read right after QR_DATA_ROOT was set.
    db_path: std::path::PathBuf,
    /// The inode and mtime of shared.db's directory, read right after the
    /// rig's setup queries ran, so the WAL files they made are in it (see `dir_stamp`).
    instance_stamp_at_start: String,
    _dir: tempfile::TempDir,
}

async fn with_rig<F, Fut>(f: F)
where
    F: FnOnce(Rig) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let _lock = ENV_MUTEX.lock().await;
    let saved = std::env::var("QR_DATA_ROOT").ok();
    let dir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("QR_DATA_ROOT", dir.path());
    let db_path = crate::providers::utils::db_path_shared();
    crate::persistence::migrations::migrate_shared_db()
        .await
        .expect("migrate shared.db");
    let pool =
        sqlx::SqlitePool::connect_with(crate::providers::utils::connect_options_unencrypted(
            &crate::providers::utils::db_path_shared(),
        ))
        .await
        .expect("pool");
    sqlx::query(
        "INSERT INTO users (id, display_name, role, is_primary, auth_enabled, created_at) \
         VALUES (?, 'Fixture', 'user', 1, 1, '2026-01-01T00:00:00Z')",
    )
    .bind(USER)
    .execute(&pool)
    .await
    .expect("user");
    persona_store::create_persona_anchor_for_test(&pool, PERSONA, USER)
        .await
        .expect("persona");
    let (provider, model): (String, String) = sqlx::query_as(
        "SELECT m.provider_id, m.model_id FROM provider_models m \
         JOIN providers p ON p.id = m.provider_id \
         WHERE m.is_default = 1 AND p.provider_type = 'cloud_inference_api' \
           AND p.api_dialect IS NOT NULL \
         ORDER BY m.provider_id LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .expect("a seeded hosted provider with a default model");
    // After the setup queries: the WAL files they made are already in the directory.
    let instance_stamp_at_start = dir_stamp(db_path.parent().expect("shared.db has a parent"));
    f(Rig {
        pool,
        provider,
        model,
        db_path,
        instance_stamp_at_start,
        _dir: dir,
    })
    .await;
    match saved {
        Some(v) => std::env::set_var("QR_DATA_ROOT", v),
        None => std::env::remove_var("QR_DATA_ROOT"),
    }
}

/// A directory's inode and mtime as one string, or why they cannot be read. The
/// rig takes it at start and again in the failure block: a different inode means
/// the directory was removed and made again, a different mtime means something
/// created or removed an entry in it.
fn dir_stamp(p: &std::path::Path) -> String {
    match std::fs::metadata(p) {
        Ok(m) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| format!("{}.{:09}", d.as_secs(), d.subsec_nanos()))
                .unwrap_or_else(|| "unreadable".into());
            #[cfg(unix)]
            let ino = std::os::unix::fs::MetadataExt::ino(&m).to_string();
            #[cfg(not(unix))]
            let ino = "n/a".to_string();
            format!("inode={ino} mtime={mtime}")
        }
        Err(e) => format!("unreadable: {e}"),
    }
}

/// A real create of a file in `dir`, the open SQLite's own create would make:
/// what it did, as the io error's kind and OS error number. The probe is
/// removed again.
fn probe_create(dir: &std::path::Path) -> String {
    let probe = dir.join(format!(".rig-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            "created and removed".into()
        }
        Err(e) => format!(
            "failed: kind={:?} os_error={:?} ({e})",
            e.kind(),
            e.raw_os_error()
        ),
    }
}

/// This process's threads as `name x count`, and the total, from /proc.
fn thread_summary() -> String {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return "unavailable".into();
    };
    let mut tally: std::collections::BTreeMap<String, usize> = Default::default();
    let mut total = 0;
    for t in tasks.flatten() {
        total += 1;
        let name = std::fs::read_to_string(t.path().join("comm"))
            .map(|n| n.trim().to_string())
            .unwrap_or_else(|_| "?".into());
        *tally.entry(name).or_default() += 1;
    }
    let list: Vec<String> = tally.iter().map(|(n, c)| format!("{n} x{c}")).collect();
    format!("{total} threads: {}", list.join(", "))
}

/// The "Max open files" line of /proc/self/limits: soft and hard.
fn open_file_limit() -> String {
    std::fs::read_to_string("/proc/self/limits")
        .ok()
        .and_then(|l| {
            l.lines()
                .find(|l| l.starts_with("Max open files"))
                .map(|l| l.split_whitespace().skip(3).collect::<Vec<_>>().join(" "))
        })
        .map(|l| format!("soft/hard {l}"))
        .unwrap_or_else(|| "unavailable".into())
}

/// Free bytes on the filesystem that holds the first of `paths` that exists,
/// named with that path.
fn free_space(paths: &[&std::path::Path]) -> String {
    for p in paths {
        if let Some(b) = crate::auth::key_rotation_io::available_space(p) {
            return format!("{b} bytes free on the filesystem of {p:?}");
        }
    }
    "unavailable".into()
}

impl Rig {
    /// items.id=742 (flake hunt): what a failed query leaves to look at. The
    /// rider test failed in CI with SQLITE_CANTOPEN (code 14, no detail) on a
    /// connection the pool opened late. This prints the state that tells a
    /// missing directory from a changed QR_DATA_ROOT from a descriptor limit:
    /// the rig's own tempdir beside the env var and the path the process now
    /// resolves, whether shared.db and its parent exist, the directory
    /// listings, the pool's size and idle count, and the open-descriptor
    /// count. Read-only; it changes nothing.
    fn context(&self, err: &dyn std::fmt::Debug) -> String {
        fn ls(p: &std::path::Path) -> String {
            match std::fs::read_dir(p) {
                Ok(d) => {
                    let mut names: Vec<String> = d
                        .map(|e| match e {
                            Ok(e) => e.file_name().to_string_lossy().into_owned(),
                            Err(e) => format!("<{e}>"),
                        })
                        .collect();
                    names.sort();
                    format!("{names:?}")
                }
                Err(e) => format!("unreadable: {e}"),
            }
        }
        let rig_dir = self._dir.path();
        let parent = self.db_path.parent().unwrap_or(rig_dir);
        let fds = std::fs::read_dir("/proc/self/fd")
            .map(|d| d.count().to_string())
            .unwrap_or_else(|e| format!("unavailable: {e}"));
        let env_root = std::env::var("QR_DATA_ROOT");
        let resolved_now = crate::providers::utils::db_path_shared();
        let stamp_now = dir_stamp(parent);
        let probe = probe_create(parent);
        let space = free_space(&[parent, rig_dir, std::env::temp_dir().as_path()]);
        format!(
            "rig diagnostic: {err:?}\n  rig tempdir: {rig_dir:?} exists={} ls={}\n  \
             QR_DATA_ROOT now: {env_root:?} (same as rig tempdir: {})\n  \
             db path at rig start: {:?} exists={}\n  \
             db path resolved now: {resolved_now:?} (same as at start: {})\n  \
             parent {parent:?} exists={} ls={}\n  \
             probe create in parent: {probe}\n  \
             parent inode/mtime at rig start: {}\n  \
             parent inode/mtime now:          {stamp_now} (unchanged: {})\n  \
             pool size={} idle={} open descriptors={fds} limit={}\n  \
             {}\n  \
             {space}\n  \
             thread={:?}",
            rig_dir.exists(),
            ls(rig_dir),
            env_root.as_deref().map(std::path::Path::new) == Ok(rig_dir),
            self.db_path,
            self.db_path.exists(),
            resolved_now == self.db_path,
            parent.exists(),
            ls(parent),
            self.instance_stamp_at_start,
            stamp_now == self.instance_stamp_at_start,
            self.pool.size(),
            self.pool.num_idle(),
            open_file_limit(),
            thread_summary(),
            std::thread::current().name(),
        )
    }

    async fn list(&self, privacy_filter: bool) -> Vec<ChatDestination> {
        list_destinations_inner(
            &self.pool,
            USER,
            PERSONA,
            KEY,
            privacy_filter,
            &Utc,
            Utc::now(),
        )
        .await
        .unwrap_or_else(|e| panic!("{}", self.context(&e)))
    }

    async fn api(&self, privacy_filter: bool) -> ChatDestination {
        self.list(privacy_filter)
            .await
            .into_iter()
            .find(|d| d.kind == DestinationKind::Api && d.provider_id == self.provider)
            .expect("the rig's provider is listed")
    }

    async fn save_key(&self) {
        integration_keys_store::save_credential(
            USER,
            KEY,
            &integration_keys_store::NewCredential {
                provider: &self.provider,
                key_type: QR_HOSTED_KEY_TYPE,
                credential: "fixture-not-a-real-key",
                persona_id: None,
                auth_type: Some("api_key"),
                expires_at: None,
                last_verified_at: None,
                extra_metadata: None,
            },
        )
        .await
        .expect("save key");
    }

    async fn set_ceiling(&self, access: ExternalAccess) {
        focus_settings_store::ensure_focus_settings_default(
            &self.pool,
            PERSONA,
            API_CHAT_FOCUS_ID,
            ExternalAccess::LocalOnly,
        )
        .await
        .unwrap();
        focus_settings_store::update_focus_settings(
            &self.pool,
            PERSONA,
            API_CHAT_FOCUS_ID,
            None,
            None,
            None,
            Some(access),
            None,
            None,
        )
        .await
        .unwrap();
    }

    async fn ready(&self) {
        self.save_key().await;
        self.set_ceiling(ExternalAccess::Unrestricted).await;
    }

    async fn spend(&self, period: LimitPeriod, limit: i64, spent: i64) {
        let mut conn = spend_store::open(USER, KEY).await.unwrap();
        spend_store::upsert_limit_conn(
            &mut conn,
            &LimitSpec {
                metric: LimitMetric::CostUsd,
                period,
                scope_kind: ScopeKind::Provider,
                scope_id: Some(self.provider.clone()),
                limit_value: limit,
                warn_at_pct: 80,
                approves_unattended: false,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        spend_store::insert_reservation_conn(
            &mut conn,
            &NewReservation {
                provider_id: &self.provider,
                model_id: &self.model,
                persona_id: Some(PERSONA),
                focus_id: Some(API_CHAT_FOCUS_ID),
                run_id: Some("an-earlier-run"),
                tokens_in: 1,
                tokens_out: 1,
                cost_micros: spent,
                price_source: "curated",
            },
            Utc::now(),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn with_nothing_set_up_api_is_hidden_local_is_hidden_and_web_is_the_rail() {
    with_rig(|rig| async move {
        let list = rig.list(true).await;
        let apis: Vec<_> = list
            .iter()
            .filter(|d| d.kind == DestinationKind::Api)
            .collect();
        assert!(!apis.is_empty());
        for d in &apis {
            assert_eq!(
                (d.availability, d.reason, d.fix),
                (
                    Availability::Hidden,
                    Some(DestinationReason::NoKey),
                    Some(DestinationFix::AddKey)
                ),
                "{d:?}"
            );
        }
        let locals: Vec<_> = list
            .iter()
            .filter(|d| d.kind == DestinationKind::Local)
            .collect();
        assert_eq!(locals.len(), 3, "the three seeded local models");
        for d in &locals {
            assert_eq!(d.reason, Some(DestinationReason::NotInstalled), "{d:?}");
            assert_eq!(d.fix, Some(DestinationFix::InstallModel));
        }

        // Web is exactly the Cloud Chat rail, all available.
        let web: Vec<&str> = list
            .iter()
            .filter(|d| d.kind == DestinationKind::Web)
            .inspect(|d| assert_eq!(d.availability, Availability::Available))
            .map(|d| d.provider_id.as_str())
            .collect();
        let mut rail: Vec<String> = provider_store::list_active_providers(&rig.pool)
            .await
            .unwrap()
            .into_iter()
            .filter(crate::commands::cloud_chat_pane::is_rail_visible)
            .map(|p| p.id)
            .collect();
        rail.sort();
        let mut web_sorted: Vec<String> = web.iter().map(|s| (*s).to_owned()).collect();
        web_sorted.sort();
        assert!(!rail.is_empty());
        assert_eq!(web_sorted, rail);

        // Grouping: Local, then Web, then API.
        let kinds: Vec<DestinationKind> = list.iter().map(|d| d.kind).collect();
        let mut grouped = kinds.clone();
        grouped.sort_by_key(|k| match k {
            DestinationKind::Local => 0,
            DestinationKind::Web => 1,
            DestinationKind::Api => 2,
        });
        assert_eq!(kinds, grouped);
    })
    .await;
}

#[tokio::test]
async fn a_saved_key_at_the_default_ceiling_is_blocked_by_the_persona_ceiling() {
    with_rig(|rig| async move {
        rig.save_key().await;
        let d = rig.api(true).await;
        assert_eq!(d.availability, Availability::Blocked);
        assert_eq!(d.reason, Some(DestinationReason::PersonaCeiling));
        assert_eq!(d.fix, Some(DestinationFix::RaiseCeiling));
        assert_eq!(d.model_id.as_deref(), Some(rig.model.as_str()));
        // Read-only: no settings row was made for the Persona.
        assert!(
            focus_settings_store::get_focus_settings(&rig.pool, PERSONA, API_CHAT_FOCUS_ID)
                .await
                .unwrap()
                .is_none()
        );
    })
    .await;
}

#[tokio::test]
async fn an_anonymous_only_ceiling_blocks_a_provider_that_is_not_anonymous() {
    with_rig(|rig| async move {
        rig.save_key().await;
        rig.set_ceiling(ExternalAccess::AnonymousRequired).await;
        for (anonymous, want) in [(0, Some(DestinationReason::PersonaCeiling)), (1, None)] {
            sqlx::query("UPDATE providers SET is_anonymous = ? WHERE id = ?")
                .bind(anonymous)
                .bind(&rig.provider)
                .execute(&rig.pool)
                .await
                .unwrap();
            assert_eq!(rig.api(true).await.reason, want, "is_anonymous {anonymous}");
        }
    })
    .await;
}

#[tokio::test]
async fn a_raised_ceiling_with_no_privacy_filter_is_blocked_with_no_fix() {
    with_rig(|rig| async move {
        rig.ready().await;
        let d = rig.api(false).await;
        assert_eq!(d.availability, Availability::Blocked);
        assert_eq!(d.reason, Some(DestinationReason::PrivacyFilterMissing));
        assert_eq!(d.fix, None);

        let d = rig.api(true).await;
        assert_eq!(
            (d.availability, d.reason, d.fix),
            (Availability::Available, None, None)
        );
    })
    .await;
}

#[tokio::test]
async fn a_used_up_limit_blocks_and_a_per_run_limit_does_not() {
    with_rig(|rig| async move {
        rig.ready().await;
        // A used-up per-run limit belongs to another run: not reached here.
        rig.spend(LimitPeriod::Run, 5, 5).await;
        assert_eq!(rig.api(true).await.reason, None);
        // A day limit with room left (10 of 100 spent today): not reached.
        rig.spend(LimitPeriod::Day, 100, 5).await;
        assert_eq!(rig.api(true).await.reason, None);
    })
    .await;
}

#[tokio::test]
async fn a_day_limit_at_what_was_spent_is_reached() {
    with_rig(|rig| async move {
        rig.ready().await;
        rig.spend(LimitPeriod::Day, 7, 7).await;
        let d = rig.api(true).await;
        assert_eq!(d.availability, Availability::Blocked);
        assert_eq!(d.reason, Some(DestinationReason::LimitReached));
        assert_eq!(d.fix, Some(DestinationFix::RaiseLimit));
    })
    .await;
}

#[tokio::test]
async fn a_retired_model_is_blocked_with_choose_model() {
    with_rig(|rig| async move {
        rig.ready().await;
        sqlx::query(
            "UPDATE provider_models SET status = 'retired' WHERE provider_id = ? AND model_id = ?",
        )
        .bind(&rig.provider)
        .bind(&rig.model)
        .execute(&rig.pool)
        .await
        .unwrap();
        let d = rig.api(true).await;
        assert_eq!(d.availability, Availability::Blocked);
        assert_eq!(d.reason, Some(DestinationReason::RetiredModel));
        assert_eq!(d.fix, Some(DestinationFix::ChooseModel));
        assert_eq!(d.model_id.as_deref(), Some(rig.model.as_str()));
    })
    .await;
}

#[tokio::test]
async fn local_models_installed_disabled_and_retired() {
    with_rig(|rig| async move {
        provider_store::set_local_model_installed(&rig.pool, "ollama:llama3.1:8b", None)
            .await
            .unwrap();
        provider_store::set_local_model_installed(&rig.pool, "ollama:llama3.2:3b", None)
            .await
            .unwrap();
        provider_store::set_local_model_disabled(&rig.pool, "ollama:llama3.2:3b", true)
            .await
            .unwrap();
        provider_store::set_local_model_installed(&rig.pool, "ollama:qwen2.5:7b", None)
            .await
            .unwrap();
        sqlx::query("UPDATE providers SET activation_status = 'deprecated' WHERE id = ?")
            .bind("ollama:qwen2.5:7b")
            .execute(&rig.pool)
            .await
            .unwrap();
        let list = rig.list(true).await;
        let local = |id: &str| {
            list.iter()
                .find(|d| d.kind == DestinationKind::Local && d.provider_id == id)
                .cloned()
                .expect(id)
        };
        assert_eq!(
            local("ollama:llama3.1:8b").availability,
            Availability::Available
        );
        let off = local("ollama:llama3.2:3b");
        assert_eq!(
            (off.availability, off.reason, off.fix),
            (
                Availability::Hidden,
                Some(DestinationReason::DisabledByUser),
                Some(DestinationFix::EnableModel)
            )
        );
        let old = local("ollama:qwen2.5:7b");
        assert_eq!(
            (old.availability, old.reason, old.fix),
            (
                Availability::Blocked,
                Some(DestinationReason::RetiredModel),
                Some(DestinationFix::ChooseModel)
            )
        );
    })
    .await;
}

#[tokio::test]
async fn a_local_model_the_curators_keep_out_of_chat_is_not_a_destination() {
    with_rig(|rig| async move {
        sqlx::query("UPDATE providers SET cloud_chat_visible = 0 WHERE id = ?")
            .bind("ollama:qwen2.5:7b")
            .execute(&rig.pool)
            .await
            .unwrap();
        let list = rig.list(true).await;
        assert!(!list.iter().any(|d| d.provider_id == "ollama:qwen2.5:7b"));
    })
    .await;
}

/// The Web rule is the Cloud Chat rail rule plus Active, with no copy of it:
/// on every seeded provider, in both activation states, `is_web` equals
/// `is_rail_visible && Active`, so a change to the rail rule moves both.
#[tokio::test]
async fn the_web_rule_is_the_rail_rule_and_active() {
    with_rig(|rig| async move {
        let all = provider_store::list_active_providers(&rig.pool)
            .await
            .unwrap_or_else(|e| panic!("{}", rig.context(&e)));
        assert!(all
            .iter()
            .any(crate::commands::cloud_chat_pane::is_rail_visible));
        assert!(all
            .iter()
            .any(|p| !crate::commands::cloud_chat_pane::is_rail_visible(p)));
        for p in all {
            let rail = crate::commands::cloud_chat_pane::is_rail_visible(&p);
            let mut active = p.clone();
            active.activation_status = ActivationStatus::Active;
            assert_eq!(is_web(&active), rail, "{}", p.id);
            let mut retired = p;
            retired.activation_status = ActivationStatus::Deprecated;
            assert!(!is_web(&retired), "a deprecated provider is never Web");
        }
    })
    .await;
}
