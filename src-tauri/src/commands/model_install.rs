// src-tauri/src/commands/model_install.rs
//
// Group 24 -- Local model install/management (items.id=436).
// Commands: list_local_models, install_local_model,
//   cancel_local_model_install, enable_local_model, disable_local_model,
//   delete_local_model.
//
// install_local_model kicks off a background pull (providers::
// ollama_install::run_install) and returns a task_id immediately; the
// frontend correlates that task_id against "task-progress" events
// (task_progress::TASK_PROGRESS_EVENT) rather than blocking the IPC call
// for the whole download.
//
// These are the ONLY IPC-reachable writes onto provider_store's local-
// model columns (installed/qr_disabled_by_user) -- see that module's
// header "EXCEPTION" note. Every other providers column stays release-
// bundled/curator-owned with no write path, unchanged by this file.

use serde::Serialize;
use specta::Type;
use tauri::Manager;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::persistence::provider_store::{self, Provider};
use crate::providers::ollama_client::{OllamaClient, PinCheck};
use crate::providers::ollama_install;

/// CancellationTokens for in-flight local-model pulls, keyed by task_id.
/// Managed as Tauri state (`Mutex<PullCancellationRegistry>`, main.rs).
/// Lock is only ever held for a brief insert/remove/lookup, never across
/// the pull itself.
#[derive(Default)]
pub struct PullCancellationRegistry {
    tokens: std::collections::HashMap<String, CancellationToken>,
    search_task: Option<String>,
    image_task: Option<String>,
    /// items.id=1105: the running download of each local model, by provider id.
    model_tasks: std::collections::HashMap<String, String>,
}

impl PullCancellationRegistry {
    fn insert(&mut self, task_id: String, token: CancellationToken) {
        self.tokens.insert(task_id, token);
    }

    fn remove(&mut self, task_id: &str) {
        self.tokens.remove(task_id);
    }

    /// The search model download that is running, if one is (items.id=1098).
    pub(crate) fn search_download(&self) -> Option<String> {
        self.search_task
            .clone()
            .filter(|id| self.tokens.contains_key(id))
    }

    /// The image reader download that is running, if one is (items.id=1090).
    fn image_download(&self) -> Option<String> {
        self.image_task
            .clone()
            .filter(|id| self.tokens.contains_key(id))
    }

    /// The download of this local model that is running, if one is.
    fn model_download(&self, provider_id: &str) -> Option<String> {
        self.model_tasks
            .get(provider_id)
            .filter(|id| self.tokens.contains_key(*id))
            .cloned()
    }

    /// The install guard (items.id=1105, a rider of items.id=580): one download
    /// of a model at a time. Err is the task already running.
    fn begin_model(
        &mut self,
        provider_id: &str,
        token: CancellationToken,
    ) -> Result<String, String> {
        if let Some(running) = self.model_download(provider_id) {
            return Err(running);
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.insert(id.clone(), token);
        self.model_tasks.insert(provider_id.to_owned(), id.clone());
        Ok(id)
    }

    fn cancel(&mut self, task_id: &str) -> bool {
        match self.tokens.remove(task_id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }
}

/// IPC-facing view of a local-model `providers` row.
///
/// `hardware_requirement` is a JSON *string*, not `serde_json::Value` --
/// that type is self-referential and specta's TypeScript exporter recurses
/// through it without terminating (same constraint documented on
/// `commands::cloud_chat_pane::CloudChatProviderSummary::performance_profile`
/// and `commands::mod::PlaceholderPayload`). The frontend `JSON.parse()`s
/// this field if it needs the structured shape.
#[derive(Debug, Clone, Serialize, Type)]
pub struct LocalModelSummary {
    pub id: String,
    pub display_name: String,
    pub local_model_tag: Option<String>,
    pub installed: bool,
    pub qr_disabled_by_user: bool,
    pub focus_eligible: bool,
    pub cloud_chat_visible: bool,
    pub hardware_requirement: Option<String>,
}

impl From<Provider> for LocalModelSummary {
    fn from(p: Provider) -> Self {
        Self {
            id: p.id,
            display_name: p.display_name,
            local_model_tag: p.local_model_tag,
            installed: p.installed,
            qr_disabled_by_user: p.qr_disabled_by_user,
            focus_eligible: p.focus_eligible,
            cloud_chat_visible: p.cloud_chat_visible,
            hardware_requirement: p.hardware_requirement.map(|v| v.to_string()),
        }
    }
}

/// Looks up a `providers` row and validates it's actually a local model --
/// every command below shares this check so a cloud/API id can never reach
/// ollama_install or the install-state store functions (which have their
/// own `provider_type = 'local_model'` defensive scoping, but failing
/// early here gives a clearer error message than a silent 0-rows-affected
/// NotFound would).
async fn require_local_model(pool: &sqlx::SqlitePool, id: &str) -> Result<Provider, String> {
    let provider = provider_store::get_provider(pool, id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no such provider: {id}"))?;
    if provider.provider_type != "local_model" {
        return Err(format!("provider '{id}' is not a local_model"));
    }
    Ok(provider)
}

#[tauri::command]
#[specta::specta]
pub async fn list_local_models(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<Vec<LocalModelSummary>, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    let providers = provider_store::list_providers_by_type(&pool, "local_model")
        .await
        .map_err(|e| e.to_string())?;
    Ok(providers.into_iter().map(LocalModelSummary::from).collect())
}

/// Refuses a `local_model_tag` that is not exactly one of the curated tags
/// (items.id=856, decisions.id=840) before a background task is created, so a
/// tampered `providers` row (shared.db is unencrypted) is reported to the
/// caller at once instead of leaving the progress feed on "starting".
/// `OllamaClient::pull_model` makes the same check and is the authoritative
/// one; this is an earlier second layer using the same predicate.
fn ensure_curated_tag(provider_id: &str, tag: &str) -> Result<(), String> {
    if crate::providers::curated_models::is_curated_local_model_tag(tag) {
        return Ok(());
    }
    log::warn!(
        "commands::model_install: provider '{provider_id}' has local_model_tag '{tag}', which is \
         not in the curated local model set; refusing to install (items.id=856)"
    );
    Err(format!(
        "'{provider_id}' is not in Quiet Rabbit's curated model list and cannot be installed"
    ))
}

/// Starts a background pull and returns a `task_id` immediately -- the
/// frontend listens for `"task-progress"` events carrying that `task_id`
/// rather than waiting on this call. Errors returned here are only the
/// up-front validation failures (unknown id, not a local model, already
/// installed, missing local_model_tag); failures during the pull itself
/// surface as a `"failed"` progress event, not as this command's result.
///
/// The spawned task re-fetches `SqlitePool`/`OllamaClient`/the
/// cancellation registry from the cloned `AppHandle` rather than trying to
/// move the borrowed `tauri::State<'_, _>` parameters into a `'static`
/// task -- same pattern main.rs's own spawned background tasks
/// (`ollama_detection`, the group-folder-sync sweep) already use.
#[tauri::command]
#[specta::specta]
pub async fn install_local_model(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    registry: tauri::State<'_, Mutex<PullCancellationRegistry>>,
    app: tauri::AppHandle,
    id: String,
) -> Result<String, String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    let provider = require_local_model(&pool, &id).await?;
    if provider.installed {
        return Err(format!("'{id}' is already installed"));
    }
    let local_model_tag = provider
        .local_model_tag
        .ok_or_else(|| format!("provider '{id}' has no local_model_tag"))?;
    ensure_curated_tag(&id, &local_model_tag)?;

    let cancel_token = CancellationToken::new();
    // items.id=1105: a second request joins the download already running.
    let task_id = match registry.lock().await.begin_model(&id, cancel_token.clone()) {
        Ok(task_id) => task_id,
        Err(running) => return Ok(running),
    };

    let app_for_task = app.clone();
    let task_id_spawned = task_id.clone();

    tauri::async_runtime::spawn(async move {
        let pool_state = app_for_task.state::<sqlx::SqlitePool>();
        let client_state = app_for_task.state::<OllamaClient>();

        let result = ollama_install::run_install(
            &pool_state,
            &app_for_task,
            &client_state,
            &task_id_spawned,
            &id,
            &local_model_tag,
            cancel_token,
        )
        .await;

        if let Err(e) = result {
            log::warn!("commands::model_install: install '{id}' failed: {e}");
        }

        let registry_state = app_for_task.state::<Mutex<PullCancellationRegistry>>();
        registry_state.lock().await.remove(&task_id_spawned);
    });

    Ok(task_id)
}

#[tauri::command]
#[specta::specta]
pub async fn cancel_local_model_install(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    registry: tauri::State<'_, Mutex<PullCancellationRegistry>>,
    task_id: String,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    registry.lock().await.cancel(&task_id);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn enable_local_model(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    id: String,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    require_local_model(&pool, &id).await?;
    provider_store::set_local_model_disabled(&pool, &id, false)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn disable_local_model(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    id: String,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    require_local_model(&pool, &id).await?;
    provider_store::set_local_model_disabled(&pool, &id, true)
        .await
        .map_err(|e| e.to_string())
}

/// Deletes the model's on-disk weights and marks it uninstalled. QR's model
/// directory is QR-private (decisions.id=840), so no other application's
/// storage is affected. Confirming a delete with the user is still a
/// frontend concern, but nothing here requires a shared-storage warning.
#[tauri::command]
#[specta::specta]
pub async fn delete_local_model(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    client: tauri::State<'_, OllamaClient>,
    id: String,
) -> Result<(), String> {
    // items.id=638: the session guard, before anything else.
    crate::auth::session::require_session(&key_registry).await?;
    let provider = require_local_model(&pool, &id).await?;
    let local_model_tag = provider
        .local_model_tag
        .ok_or_else(|| format!("provider '{id}' has no local_model_tag"))?;

    ollama_install::run_delete(&pool, &client, &id, &local_model_tag)
        .await
        .map_err(|e| e.to_string())
}

/// items.id=1098: starts the download of the search model, or returns the one
/// already running. Progress comes on "task-progress" as for a local model,
/// and `cancel_local_model_install` stops it. Nothing else starts it.
#[tauri::command]
#[specta::specta]
pub async fn download_chat_search_model(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    registry: tauri::State<'_, Mutex<PullCancellationRegistry>>,
    app: tauri::AppHandle,
) -> Result<String, String> {
    crate::auth::session::require_session(&key_registry).await?;
    let cancel_token = CancellationToken::new();
    let task_id = {
        let mut running = registry.lock().await;
        if let Some(id) = running.search_download() {
            return Ok(id);
        }
        let id = uuid::Uuid::new_v4().to_string();
        running.insert(id.clone(), cancel_token.clone());
        running.search_task = Some(id.clone());
        id
    };

    let task_id_spawned = task_id.clone();
    tauri::async_runtime::spawn(async move {
        let client = app.state::<OllamaClient>();
        if let Err(e) =
            ollama_install::run_search_model_install(&app, &client, &task_id_spawned, cancel_token)
                .await
        {
            log::warn!("commands::model_install: the search model download failed: {e}");
        }
        app.state::<Mutex<PullCancellationRegistry>>()
            .lock()
            .await
            .remove(&task_id_spawned);
    });

    Ok(task_id)
}

/// items.id=1098: removes the search model from this computer, and with it
/// the signed-in account's vectors. Another account's are removed by the
/// indexer when that account is next unlocked.
#[tauri::command]
#[specta::specta]
pub async fn remove_chat_search_model(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    client: tauri::State<'_, OllamaClient>,
) -> Result<(), String> {
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    let key_hex = key_registry
        .with_key(|k| crate::auth::registry::key_hex(&k.data_key))
        .await
        .ok_or_else(|| "not logged in".to_owned())?;
    {
        let _state_guard = ollama_install::MODEL_STATE_LOCK.lock().await;
        client
            .delete_model(crate::providers::curated_models::SEARCH_MODEL_TAG)
            .await
            .map_err(|e| e.to_string())?;
    }
    // The model is gone. A database that cannot be cleared now is cleared by
    // the indexer, so it does not fail the removal.
    if crate::chat_search::indexer::remove_all_vectors(&pool, &user_id, &key_hex)
        .await
        .is_err()
    {
        log::warn!("commands::model_install: some search vectors could not be removed yet");
    }
    Ok(())
}

/// items.id=1090: where the image reader stands.
#[derive(Debug, Clone, Serialize, Type, PartialEq, Eq)]
pub struct ImageReaderStatus {
    /// "installed" | "downloading" | "not_installed" | "unavailable" (the
    /// local AI did not answer, or its copy is not the pinned one).
    pub state: String,
    /// The running download, for progress and cancel.
    pub task_id: Option<String>,
}

#[tauri::command]
#[specta::specta]
pub async fn image_reader_model_status(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    registry: tauri::State<'_, Mutex<PullCancellationRegistry>>,
    client: tauri::State<'_, OllamaClient>,
) -> Result<ImageReaderStatus, String> {
    crate::auth::session::require_session(&key_registry).await?;
    let task_id = registry.lock().await.image_download();
    let state = if task_id.is_some() {
        "downloading"
    } else {
        match crate::providers::ollama_client::trusted_base_url() {
            None => "unavailable",
            Some(base) => match client
                .check_pinned_digest(&base, crate::providers::curated_models::OCR_MODEL_TAG)
                .await
            {
                PinCheck::Matches => "installed",
                PinCheck::NotInstalled => "not_installed",
                _ => "unavailable",
            },
        }
    };
    Ok(ImageReaderStatus {
        state: state.to_owned(),
        task_id,
    })
}

/// items.id=1090: starts the download of the image reader, or returns the one
/// already running. Progress comes on "task-progress" and
/// `cancel_local_model_install` stops it. It has no providers row, so it is
/// never offered or routed to as a chat model.
#[tauri::command]
#[specta::specta]
pub async fn download_image_reader_model(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    registry: tauri::State<'_, Mutex<PullCancellationRegistry>>,
    app: tauri::AppHandle,
) -> Result<String, String> {
    crate::auth::session::require_session(&key_registry).await?;
    let cancel_token = CancellationToken::new();
    let task_id = {
        let mut running = registry.lock().await;
        if let Some(id) = running.image_download() {
            return Ok(id);
        }
        let id = uuid::Uuid::new_v4().to_string();
        running.insert(id.clone(), cancel_token.clone());
        running.image_task = Some(id.clone());
        id
    };

    let task_id_spawned = task_id.clone();
    tauri::async_runtime::spawn(async move {
        let client = app.state::<OllamaClient>();
        if let Err(e) =
            ollama_install::run_image_reader_install(&app, &client, &task_id_spawned, cancel_token)
                .await
        {
            log::warn!("commands::model_install: the image reader download failed: {e}");
        }
        app.state::<Mutex<PullCancellationRegistry>>()
            .lock()
            .await
            .remove(&task_id_spawned);
    });

    Ok(task_id)
}

/// items.id=1105: where an optional model that a screen offers stands. Every
/// download screen reads this, so they agree (items.id=580).
#[derive(Debug, Clone, Serialize, Type, PartialEq, Eq)]
pub struct OptionalModelStatus {
    /// The Focus that uses the model.
    pub focus_id: String,
    pub provider_id: String,
    pub model_name: String,
    pub licence: String,
    /// Decimal bytes, small enough for a screen's numbers.
    pub download_megabytes: u32,
    /// "installed" | "downloading" | "not_installed" | "turned_off"
    pub state: String,
    pub task_id: Option<String>,
    /// This computer can run it.
    pub suits_computer: bool,
    /// None when the free space could not be read.
    pub enough_space: Option<bool>,
    /// The signed-in account said "Not now" to the chat card.
    pub card_hidden: bool,
}

/// Room left over after a download.
const SPARE_BYTES: u64 = 1_000_000_000;

fn card_hidden_key(user_id: &str, provider_id: &str) -> String {
    format!("model_card_hidden:{user_id}:{provider_id}")
}

/// The optional models and where each stands. A screen about one Focus picks
/// its own out of the list.
#[tauri::command]
#[specta::specta]
pub async fn list_optional_models(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    registry: tauri::State<'_, Mutex<PullCancellationRegistry>>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
) -> Result<Vec<OptionalModelStatus>, String> {
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    let hardware = crate::hardware_probe::get_or_detect(&pool).await;
    let free = tokio::task::spawn_blocking(|| {
        crate::auth::key_rotation_io::available_space(&crate::providers::utils::get_data_root())
    })
    .await
    .ok()
    .flatten();
    let mut out = Vec::new();
    for profile in crate::conductor::writing_profile::profiles() {
        let row = require_local_model(&pool, &profile.provider_id).await?;
        let task_id = registry.lock().await.model_download(&profile.provider_id);
        let state = if task_id.is_some() {
            "downloading"
        } else if !row.installed {
            "not_installed"
        } else if row.qr_disabled_by_user {
            "turned_off"
        } else {
            "installed"
        };
        let hidden: Option<String> =
            sqlx::query_scalar("SELECT value FROM instance_config WHERE key = ?")
                .bind(card_hidden_key(&user_id, &profile.provider_id))
                .fetch_optional(pool.inner())
                .await
                .map_err(|e| e.to_string())?;
        out.push(OptionalModelStatus {
            focus_id: profile.focus_id.clone(),
            provider_id: profile.provider_id.clone(),
            model_name: profile.model_name.clone(),
            licence: profile.licence.clone(),
            download_megabytes: u32::try_from(profile.download_bytes / 1_000_000)
                .unwrap_or(u32::MAX),
            state: state.to_owned(),
            task_id,
            suits_computer: crate::conductor::writing_profile::computer_qualifies(
                profile, &hardware,
            ),
            enough_space: free.map(|f| f >= profile.download_bytes + SPARE_BYTES),
            card_hidden: hidden.is_some(),
        });
    }
    Ok(out)
}

/// "Not now" on the chat card. It hides the card only: a downloads screen
/// still lists the model.
#[tauri::command]
#[specta::specta]
pub async fn hide_optional_model_card(
    key_registry: tauri::State<'_, crate::auth::registry::KeyRegistry>,
    pool: tauri::State<'_, sqlx::SqlitePool>,
    provider_id: String,
) -> Result<(), String> {
    let user_id = crate::auth::session::require_session(&key_registry)
        .await?
        .user_id()
        .to_owned();
    let _lease = crate::auth::writer_gate::command(&key_registry).await?;
    require_local_model(&pool, &provider_id).await?;
    sqlx::query("INSERT OR REPLACE INTO instance_config (key, value) VALUES (?, '1')")
        .bind(card_hidden_key(&user_id, &provider_id))
        .execute(pool.inner())
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// items.id=1105: a model is downloaded once at a time, and again after.
    #[test]
    fn a_second_download_of_a_model_joins_the_first() {
        let mut r = PullCancellationRegistry::default();
        let first = r.begin_model("a", CancellationToken::new()).unwrap();
        assert_eq!(
            r.begin_model("a", CancellationToken::new()),
            Err(first.clone())
        );
        assert!(r.begin_model("b", CancellationToken::new()).is_ok());
        r.remove(&first);
        assert_eq!(r.model_download("a"), None);
        assert!(r.begin_model("a", CancellationToken::new()).is_ok());
    }

    #[test]
    fn seeded_curated_tags_pass_the_early_check() {
        for tag in ["llama3.2:3b", "llama3.1:8b", "qwen2.5:7b"] {
            assert_eq!(ensure_curated_tag(&format!("ollama:{tag}"), tag), Ok(()));
        }
    }

    /// items.id=1090: the image reader is downloaded on its own. A providers
    /// row naming it is still refused, so it is never offered as a chat model.
    #[test]
    fn a_row_naming_the_image_reader_is_not_installed() {
        let tag = crate::providers::curated_models::OCR_MODEL_TAG;
        assert!(!crate::providers::curated_models::is_curated_local_model_tag(tag));
        assert!(ensure_curated_tag("ollama:fixture", tag).is_err());
    }

    #[test]
    fn host_prefixed_and_uncurated_tags_fail_the_early_check() {
        for tag in [
            "evil.example/llama3.2:3b",
            "registry.ollama.ai/library/llama3.2:3b",
            "hf.co/someone/model:latest",
            "llama3.3:70b",
            "llama3.2:3b ",
            "",
        ] {
            let err = ensure_curated_tag("ollama:fixture", tag)
                .expect_err("an uncurated tag must be refused");
            assert!(err.contains("curated"), "{tag:?}: {err}");
        }
    }
}
