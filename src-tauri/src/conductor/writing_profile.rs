// src-tauri/src/conductor/writing_profile.rs
//
// items.id=1105 (decisions.id=1017): on a computer that can run it, Writing
// Assistant drafts with a larger model and the wording that was tested with it.
// The two are decided together, once per pass, and are never mixed: today's
// wording stays with today's models.
//
// Which model, and what computer it needs, is data
// (block_data/writing_profiles.json). Every download screen reads it from here.

use std::sync::atomic::{AtomicBool, Ordering};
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
fn hardware(
    pool: &sqlx::SqlitePool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = HardwareProfile> + Send + '_>> {
    Box::pin(crate::hardware_probe::get_or_detect(pool))
}

/// Set when the profile's model could not start, so that the next pass, which
/// is the user's "Try again", runs today's way. Read once.
static SKIP_NEXT: AtomicBool = AtomicBool::new(false);

/// What the user reads when the profile's model cannot start.
pub const COULD_NOT_START: &str = "The larger writing model could not start, probably because \
     other programs are using the memory. Try again and I'll write with the smaller model.";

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

pub fn skip_next_pass() {
    SKIP_NEXT.store(true, Ordering::SeqCst);
}

/// The profile of this pass, or None for today's behaviour: the Focus has none,
/// its model is not downloaded or is turned off, or the computer cannot run it.
pub async fn for_pass(pool: &sqlx::SqlitePool, focus_id: &str) -> Option<&'static WritingProfile> {
    let profile = profiles().iter().find(|p| p.focus_id == focus_id)?;
    if SKIP_NEXT.swap(false, Ordering::SeqCst) {
        return None;
    }
    let row = crate::persistence::provider_store::list_providers_by_type(pool, "local_model")
        .await
        .map_err(|e| log::warn!("writing profile: local model rows unreadable: {e}"))
        .ok()?
        .into_iter()
        .find(|p| p.local_model_tag.as_deref() == Some(profile.model_tag.as_str()))?;
    if !row.installed || row.qr_disabled_by_user {
        return None;
    }
    let hardware = hardware(pool).await;
    computer_qualifies(profile, &hardware).then_some(profile)
}

#[cfg(test)]
#[path = "writing_profile_tests.rs"]
pub(crate) mod tests;
