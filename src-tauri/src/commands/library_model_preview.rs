// src-tauri/src/commands/library_model_preview.rs
//
// What a user sees before adding a model from Ollama's library (items.id=1062
// B4, decisions.id=1001 as amended by decisions.id=1052): its size, whether it
// fits on the disk, how it would run here estimated from that size, and the
// address of its page, where its licence is. It downloads nothing and stores
// nothing.
//
// A CLICK, NEVER THE BACKGROUND. One call makes one request to Ollama's registry
// (providers/registry_manifest.rs), which shows it the model's name and the
// user's address, so the screen says that before the click (Jason's ruling D7).
// A refused name and a built-in model ask nothing.
//
// The screen holds all words. A refusal is one of the codes below.

use std::path::Path;

use serde::Serialize;
use specta::Type;
use tauri::State;

use crate::auth::registry::KeyRegistry;
use crate::commands::provider_credentials::open_with;
use crate::hardware_probe::HardwareProfile;
use crate::provider_credentials::opener::SystemOpener;
use crate::providers::curated_models;
use crate::providers::library_model_name::LibraryModelName;
use crate::providers::registry_manifest::{ManifestError, RegistryClient};
use crate::recommendation::{band_from_size, RunsWellBand};

/// Not a name of a model in Ollama's official library.
const NAME: &str = "library_model_name";
/// The app brings this model itself; it is not added.
const BUILT_IN: &str = "library_model_built_in";
/// The library has no such model or tag.
const NOT_FOUND: &str = "library_model_not_found";
/// The registry answered, but not with a model the app can read.
const UNREADABLE: &str = "library_model_unreadable";
/// The registry could not be reached, or did not answer in time.
const UNREACHABLE: &str = "library_registry_unreachable";

/// Kept free beside the download (decisions.id=1001 point 3).
const SPARE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
pub struct LibraryModelPreview {
    /// `name:tag`, as it would be added.
    pub name: String,
    /// Its page on ollama.com. open_library_model_page opens it.
    pub page_url: String,
    /// Decimal megabytes, small enough for a screen's numbers.
    pub download_megabytes: u32,
    /// Free where the models are kept. None when it could not be read.
    pub free_megabytes: Option<u32>,
    pub enough_space: Option<bool>,
    /// Estimated from the file size alone (decisions.id=1001 D3, provisional).
    /// "too_large" is a warning: the user decides.
    pub runs: RunsWellBand,
}

fn megabytes(bytes: u64) -> u32 {
    u32::try_from(bytes / 1_000_000).unwrap_or(u32::MAX)
}

/// More than the size, a tenth of it and SPARE_BYTES must be free.
fn enough_space(free: u64, size: u64) -> bool {
    free > size.saturating_add(size / 10).saturating_add(SPARE_BYTES)
}

fn page_url(name: &LibraryModelName) -> String {
    // The parser's alphabet ([A-Za-z0-9._-] and one ':') needs no escaping.
    format!("https://ollama.com/library/{}", name.as_str())
}

fn parse(name: &str) -> Result<LibraryModelName, String> {
    LibraryModelName::parse(name).map_err(|_| NAME.to_owned())
}

fn refusal(e: &ManifestError) -> &'static str {
    match e {
        ManifestError::NotFound => NOT_FOUND,
        ManifestError::Network(_) | ManifestError::Timeout | ManifestError::Status(_) => {
            UNREACHABLE
        }
        ManifestError::Redirected
        | ManifestError::TooLarge
        | ManifestError::NotJson
        | ManifestError::ManifestList
        | ManifestError::MediaType
        | ManifestError::SchemaVersion
        | ManifestError::Field(_)
        | ManifestError::Digest
        | ManifestError::SizeRange
        | ManifestError::SizeOverflow
        | ManifestError::NoModelLayer => UNREADABLE,
    }
}

/// The size of the model named, or why there is no preview. The only request.
async fn look_up(registry: &RegistryClient, name: &str) -> Result<(LibraryModelName, u64), String> {
    let name = parse(name)?;
    if curated_models::is_compiled_name(name.as_str()) {
        return Err(BUILT_IN.to_owned());
    }
    let manifest = registry.fetch_manifest(&name).await.map_err(|e| {
        log::warn!("library_model_preview: no preview: {e} (items.id=1062)");
        refusal(&e).to_owned()
    })?;
    Ok((name, manifest.size_bytes))
}

fn preview_of(
    name: &LibraryModelName,
    size: u64,
    hardware: &HardwareProfile,
    free: Option<u64>,
) -> LibraryModelPreview {
    LibraryModelPreview {
        name: name.as_str().to_owned(),
        page_url: page_url(name),
        download_megabytes: megabytes(size),
        free_megabytes: free.map(megabytes),
        enough_space: free.map(|f| enough_space(f, size)),
        runs: band_from_size(hardware, size),
    }
}

/// Free bytes where the sidecar keeps its models: that folder's own disk, or the
/// data folder's while there is no such folder yet.
fn free_for_models(data_root: &Path) -> Option<u64> {
    let models = data_root.join("ollama_models");
    let at = if models.exists() {
        models.as_path()
    } else {
        data_root
    };
    crate::auth::key_rotation_io::available_space(at)
}

/// The preview of the library model the user typed. Called by a click on Add
/// model and by nothing else (see the top of this file).
#[tauri::command]
#[specta::specta]
pub async fn preview_library_model(
    key_registry: State<'_, KeyRegistry>,
    pool: State<'_, sqlx::SqlitePool>,
    name: String,
) -> Result<LibraryModelPreview, String> {
    crate::auth::session::require_session(&key_registry).await?;
    let (name, size) = look_up(&RegistryClient::new(), &name).await?;
    let hardware = crate::hardware_probe::get_or_detect(&pool).await;
    let free =
        tokio::task::spawn_blocking(|| free_for_models(&crate::providers::utils::get_data_root()))
            .await
            .ok()
            .flatten();
    Ok(preview_of(&name, size, &hardware, free))
}

/// Opens the model's page on ollama.com in the default browser. The screen
/// gives a name, never an address.
#[tauri::command]
#[specta::specta]
pub async fn open_library_model_page(
    key_registry: State<'_, KeyRegistry>,
    name: String,
) -> Result<(), String> {
    crate::auth::session::require_session(&key_registry).await?;
    let url = page_url(&parse(&name)?);
    tokio::task::spawn_blocking(move || open_with(&SystemOpener, &url))
        .await
        .map_err(|_| "open_failed".to_owned())?
}

#[cfg(test)]
#[path = "library_model_preview_tests.rs"]
mod tests;
