// src-tauri/src/conductor/writing_profile.rs
//
// items.id=1105 (decisions.id=1017): on a computer that can run it, Writing
// Assistant drafts with a larger model and the wording that was tested with it.
// The two are decided together, once per pass, and are never mixed: today's
// wording stays with today's models.
//
// Which model, and what computer it needs, is data
// (block_data/writing_profiles.json). Every download screen reads it from here.

use std::sync::OnceLock;

use serde::Deserialize;

use crate::conductor::model_block::document_type::{self, Registry};
use crate::hardware_probe::{HardwareProfile, OllamaUsability};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WritingProfile {
    pub id: String,
    /// The only Focus the profile serves.
    pub focus_id: String,
    pub provider_id: String,
    pub model_tag: String,
    pub model_name: String,
    pub licence: String,
    pub download_bytes: u64,
    /// Dedicated graphics memory, decimal megabytes.
    pub min_vram_mb: u32,
    /// Main memory, decimal megabytes.
    pub min_ram_mb: u32,
    /// The context window the model is run with.
    pub num_ctx: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profiles {
    profiles: Vec<WritingProfile>,
}

const PROFILES: &str = include_str!("../../block_data/writing_profiles.json");
/// The tested wording, byte for byte (round 2 of items.id=1105).
const CARD8_TYPES: &str = include_str!("../../block_data/document_types_card8.json");

/// The bundled profiles. An unreadable file is a build defect (a test reads the
/// same file) and reads as no profile at all.
pub fn profiles() -> &'static [WritingProfile] {
    static ALL: OnceLock<Vec<WritingProfile>> = OnceLock::new();
    ALL.get_or_init(|| {
        serde_json::from_str::<Profiles>(PROFILES)
            .map(|p| p.profiles)
            .unwrap_or_default()
    })
}

/// The wording of a pass: the profile's own, or the shipped document types.
pub fn registry_for(profile: Option<&WritingProfile>) -> Result<&'static Registry, String> {
    static CARD8: OnceLock<Result<Registry, String>> = OnceLock::new();
    match profile {
        None => document_type::registry(),
        Some(p) if p.id == "card8" => CARD8
            .get_or_init(|| {
                let reg: Registry = serde_json::from_str(CARD8_TYPES)
                    .map_err(|e| format!("block_data/document_types_card8.json: {e}"))?;
                reg.validate()
                    .map_err(|e| format!("block_data/document_types_card8.json: {e}"))?;
                Ok(reg)
            })
            .as_ref()
            .map_err(Clone::clone),
        Some(p) => Err(format!("writing profile '{}' has no wording", p.id)),
    }
}

/// The context window of a profile's model.
pub fn context_for(model_tag: &str) -> Option<u32> {
    profiles()
        .iter()
        .find(|p| p.model_tag == model_tag)
        .map(|p| p.num_ctx)
}

/// Whether this computer can run the profile's model: a graphics card of its
/// own that Ollama can use, with enough memory, and enough main memory.
pub fn computer_qualifies(profile: &WritingProfile, hardware: &HardwareProfile) -> bool {
    hardware.ram_mb >= profile.min_ram_mb
        && hardware.primary_gpu.as_ref().is_some_and(|g| {
            g.usable_by_ollama == OllamaUsability::Usable
                && !g.is_integrated
                && g.vram_mb.is_some_and(|v| v >= profile.min_vram_mb)
        })
}

/// The probe's future boxed behind `Send`: held inline in a run's future, the
/// graphics library's types overflow the compiler's auto-trait check.
#[cfg(not(test))]
fn hardware(
    pool: &sqlx::SqlitePool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = HardwareProfile> + Send + '_>> {
    Box::pin(crate::hardware_probe::get_or_detect(pool))
}

/// Tests see only the stored profile, never this machine's graphics card: with
/// none stored the computer does not qualify.
#[cfg(test)]
async fn hardware(pool: &sqlx::SqlitePool) -> HardwareProfile {
    sqlx::query_scalar::<_, String>(
        "SELECT value FROM instance_config WHERE key = 'hardware_profile_json'",
    )
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .and_then(|v| serde_json::from_str(&v).ok())
    .unwrap_or_else(|| tests::computer(0, 0))
}

/// What the user's screen is told when the writing model is not there. A code:
/// the screen holds the words.
pub const NEEDED_CODE: &str = "writing_model_needed";

/// What the user reads when the writing model cannot start. No other model is
/// used in its place.
pub const COULD_NOT_START: &str = "The writing model could not start, probably because other \
     programs are using the memory. Close other programs and try again.";

/// What to tell the user when a step on a writing model failed because the
/// model could not load, else None. The next try runs the same model.
pub fn start_failure(step_model: Option<&str>, error: &str) -> Option<&'static str> {
    (step_model.is_some() && could_not_load(error)).then_some(COULD_NOT_START)
}

/// Whether an error text is the local model failing to load.
pub fn could_not_load(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    [
        "requires more system memory",
        "unable to load model",
        "failed to load model",
        "out of memory",
        "llama runner process has terminated",
    ]
    .iter()
    .any(|s| e.contains(s))
}

/// How a pass of a Focus is written (decisions.id=1017: one writing model per
/// computer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassModel {
    /// The Focus has no profile, or the computer cannot run it: today's wording
    /// and models.
    Today,
    /// The profile's model and wording.
    Profile(&'static WritingProfile),
    /// The computer can run it and the model is not downloaded or is turned
    /// off: the Focus does not draft.
    Missing,
}

pub async fn for_pass(pool: &sqlx::SqlitePool, focus_id: &str) -> PassModel {
    let Some(profile) = profiles().iter().find(|p| p.focus_id == focus_id) else {
        return PassModel::Today;
    };
    let hardware = hardware(pool).await;
    if !computer_qualifies(profile, &hardware) {
        return PassModel::Today;
    }
    // A row that cannot be read is not a reason to draft with another model.
    let ready = crate::persistence::provider_store::list_providers_by_type(pool, "local_model")
        .await
        .map_err(|e| log::warn!("writing profile: local model rows unreadable: {e}"))
        .is_ok_and(|rows| {
            rows.iter().any(|p| {
                p.local_model_tag.as_deref() == Some(profile.model_tag.as_str())
                    && p.installed
                    && !p.qr_disabled_by_user
            })
        });
    if ready {
        PassModel::Profile(profile)
    } else {
        PassModel::Missing
    }
}

#[cfg(test)]
#[path = "writing_profile_tests.rs"]
pub(crate) mod tests;
