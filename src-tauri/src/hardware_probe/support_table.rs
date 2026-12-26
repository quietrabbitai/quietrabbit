// src-tauri/src/hardware_probe/support_table.rs
//
// items.id=606: curated "can the pinned Ollama use this GPU" table, keyed by
// GPU ARCHITECTURE (gfx target / CUDA compute capability), never product name.
//
// OLLAMA_SUPPORT_TABLE_VERSION is the pinned version in scripts/ollama/pin.json
// (a test keeps them equal). A pin change means re-checking this table and
// Ollama's GPU docs page (https://docs.ollama.com/gpu, which carries no version
// number; last read 2026-11-29: its NVIDIA floor and Linux ROCm gfx list match
// the constants below, and it does not mention gfx1032).
//
// WHAT THE BUNDLE CAN ACTUALLY USE (items.id=984, decisions.id=977): QR ships
// the baseline only, with no CUDA and no ROCm libraries. On Linux and Windows a
// GPU is reached through Vulkan. The docs describe CUDA and ROCm support, so
// the NVIDIA floor and the AMD ROCm list below have NOT been verified on this
// baseline (NVIDIA on Vulkan: items.id=701; no GPU pack in R1, CUDA deferred to
// items.id=1008: decisions.id=988, whose point 5, the free VRAM figure Vulkan
// reports, is open). The one
// verdict with a test behind it on the pinned bundle is AMD_TESTED_VULKAN.
//
// Verdict policy (decisions.id=852, Jason's conditions on items.id=606):
//   - Usable   only with direct evidence of support.
//   - Unusable only with direct evidence of non-support.
//   - Unknown  for everything else. An engine treats Unusable AND Unknown as
//     CPU; Unknown is never an error.
// Apple (items.id=609, ruled 2026-12-19): Ollama 0.40.19's GPU docs
// (docs/gpu.mdx at the v0.40.19 tag, read 2026-12-26: "Ollama supports GPU
// acceleration on Apple devices via the Metal API") are the evidence for
// Apple Silicon, Metal family apple7 (M1) and newer. Docs evidence, NOT
// measured on the pinned bundle (items.id=701). Intel Macs carry no
// architecture, so they are Unknown (D3).
// Direct "Unusable" evidence today:
//   - NVIDIA compute capability below 5.0 (the docs' stated floor).
// AMD targets absent from both lists are Unknown, not Unusable: Vulkan may
// cover more AMD hardware, and absence from a list is not proof of failure.

use super::{GpuVendor, OllamaUsability};

/// Ollama version this table was written against: the pin in
/// scripts/ollama/pin.json.
pub const OLLAMA_SUPPORT_TABLE_VERSION: &str = "0.40.19";

/// AMD LLVM gfx targets the Ollama GPU docs list for ROCm on Linux
/// (https://docs.ollama.com/gpu, 2026-11-29). Only targets confirmed on that
/// page are listed; gfx900/gfx906 etc. are deliberately absent (not listed
/// there, so Unknown here). Not verified on the baseline bundle, which has no
/// ROCm.
const AMD_ROCM_LISTED: &[&str] = &[
    "gfx908", "gfx90a", "gfx942", "gfx950", "gfx1030", "gfx1100", "gfx1101", "gfx1102", "gfx1150",
    "gfx1151", "gfx1200", "gfx1201",
];

/// AMD targets seen working on the pinned bundle through VULKAN ONLY.
/// gfx1032: Radeon RX 6600 on Linux, Ollama 0.40.19, all layers on the GPU
/// (items.id=984). ROCm was NOT tested on this version; on an earlier Ollama
/// its ROCm path crashed on this card without HSA_OVERRIDE_GFX_VERSION
/// (items.id=583, 2026-11-13), so a ROCm pack must not inherit this verdict.
const AMD_TESTED_VULKAN: &[&str] = &["gfx1032"];

/// The oldest Metal family read as Apple Silicon (M1). Kept equal to
/// apple_parse::APPLE_SILICON_MIN_FAMILY by a test.
const APPLE_MIN_FAMILY: u32 = 7;

/// "apple8" -> 8. Digits only after the prefix.
fn parse_apple_family(arch: &str) -> Option<u32> {
    let digits = arch.strip_prefix("apple")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Minimum NVIDIA compute capability (major, minor) per the Ollama docs.
const NVIDIA_MIN_CC: (u32, u32) = (5, 0);

/// Parses an architecture string like "sm_86" into (major, minor). The minor
/// part is a single digit by CUDA convention.
pub fn parse_sm(arch: &str) -> Option<(u32, u32)> {
    let digits = arch.strip_prefix("sm_")?;
    if digits.len() < 2 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (maj, min) = digits.split_at(digits.len() - 1);
    Some((maj.parse().ok()?, min.parse().ok()?))
}

pub fn usability(vendor: GpuVendor, architecture: Option<&str>) -> OllamaUsability {
    let Some(arch) = architecture else {
        return OllamaUsability::Unknown;
    };
    match vendor {
        GpuVendor::Nvidia => match parse_sm(arch) {
            Some(cc) if cc >= NVIDIA_MIN_CC => OllamaUsability::Usable,
            Some(_) => OllamaUsability::Unusable,
            None => OllamaUsability::Unknown,
        },
        GpuVendor::Amd => {
            if AMD_ROCM_LISTED.contains(&arch) || AMD_TESTED_VULKAN.contains(&arch) {
                OllamaUsability::Usable
            } else {
                OllamaUsability::Unknown
            }
        }
        GpuVendor::Apple => match parse_apple_family(arch) {
            Some(n) if n >= APPLE_MIN_FAMILY => OllamaUsability::Usable,
            _ => OllamaUsability::Unknown,
        },
        // Intel (Vulkan) and others: no verified evidence encoded here yet.
        _ => OllamaUsability::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_compute_capability_floor() {
        assert_eq!(
            usability(GpuVendor::Nvidia, Some("sm_86")),
            OllamaUsability::Usable
        );
        assert_eq!(
            usability(GpuVendor::Nvidia, Some("sm_50")),
            OllamaUsability::Usable
        );
        assert_eq!(
            usability(GpuVendor::Nvidia, Some("sm_37")),
            OllamaUsability::Unusable
        );
        assert_eq!(
            usability(GpuVendor::Nvidia, Some("sm_100")),
            OllamaUsability::Usable
        );
        assert_eq!(
            usability(GpuVendor::Nvidia, Some("garbage")),
            OllamaUsability::Unknown
        );
    }

    #[test]
    fn amd_listed_tested_and_unlisted() {
        assert_eq!(
            usability(GpuVendor::Amd, Some("gfx1030")),
            OllamaUsability::Usable
        );
        assert_eq!(
            usability(GpuVendor::Amd, Some("gfx1032")),
            OllamaUsability::Usable
        );
        // Unlisted, no direct evidence: Unknown, not Unusable.
        assert_eq!(
            usability(GpuVendor::Amd, Some("gfx1036")),
            OllamaUsability::Unknown
        );
        assert_eq!(usability(GpuVendor::Amd, None), OllamaUsability::Unknown);
    }

    #[test]
    fn apple_silicon_from_apple7_is_usable_and_anything_else_unknown() {
        for arch in ["apple7", "apple8", "apple9", "apple10", "apple11"] {
            assert_eq!(
                usability(GpuVendor::Apple, Some(arch)),
                OllamaUsability::Usable,
                "{arch}"
            );
        }
        for arch in ["apple6", "apple", "apple7x", "applе7", "m1", "sm_86"] {
            assert_eq!(
                usability(GpuVendor::Apple, Some(arch)),
                OllamaUsability::Unknown,
                "{arch}"
            );
        }
        assert_eq!(usability(GpuVendor::Apple, None), OllamaUsability::Unknown);
        // An Apple-looking architecture on another vendor is not read.
        assert_eq!(
            usability(GpuVendor::Intel, Some("apple8")),
            OllamaUsability::Unknown
        );
        assert_eq!(
            APPLE_MIN_FAMILY,
            crate::hardware_probe::apple_parse::APPLE_SILICON_MIN_FAMILY
        );
    }

    #[test]
    fn other_vendors_are_unknown() {
        assert_eq!(
            usability(GpuVendor::Intel, Some("xe")),
            OllamaUsability::Unknown
        );
        assert_eq!(usability(GpuVendor::Other, None), OllamaUsability::Unknown);
    }

    #[test]
    fn the_table_version_is_the_pinned_ollama_version() {
        let pin: serde_json::Value =
            serde_json::from_str(include_str!("../../../scripts/ollama/pin.json")).unwrap();
        assert_eq!(pin["version"], OLLAMA_SUPPORT_TABLE_VERSION);
    }

    #[test]
    fn parse_sm_values() {
        assert_eq!(parse_sm("sm_86"), Some((8, 6)));
        assert_eq!(parse_sm("sm_100"), Some((10, 0)));
        assert_eq!(parse_sm("sm_5"), None);
        assert_eq!(parse_sm("gfx1030"), None);
    }
}
