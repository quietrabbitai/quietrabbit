// src-tauri/src/hardware_probe/apple_parse.rs
//
// items.id=609 S3: the macOS GPU reading from what Metal reported (macos.rs).
// Platform-neutral and pure, so the rules are fixture-tested on Linux CI.
// Built on handoff 12 task 80 and handoff 18 task 115 as Chat-PM ruled them
// (2026-12-19):
//   - Apple Silicon (unified memory, an arm64 CPU, Metal family Apple7 or
//     newer) is vendor Apple, integrated, and its vram_mb is Metal's
//     recommendedMaxWorkingSetSize, the memory the GPU can use with good
//     performance. There is no engine branch: recommendation.rs's GPU path
//     takes it as it is (the 2026-10-06 requirement on items.id=609).
//   - Its architecture is "appleN" for the highest family N it supports, and
//     support_table.rs reads apple7 and newer as Usable on the docs' evidence.
//   - A zero budget gives no vram_mb, Unknown, and MetalNoBudget.
//   - An Intel Mac (the CPU is not arm64) gives Intel or AMD rows that are
//     Unknown, with no vram_mb (decision D3: Unknown, not Unusable; both mean
//     CPU to the engine).
// NOT verified on Apple hardware (items.id=701): the budget against installed
// RAM, the family read, and that the pinned Ollama puts layers on the GPU.

use super::support_table;
use super::{GpuInfo, GpuReadingGap, GpuVendor, OllamaUsability};

/// The oldest Metal family read as Apple Silicon (M1 is Apple7).
pub const APPLE_SILICON_MIN_FAMILY: u32 = 7;
/// The newest family macos.rs asks about.
pub const APPLE_MAX_FAMILY: u32 = 10;

/// One Metal device as macos.rs read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetalFacts {
    pub name: String,
    pub has_unified_memory: bool,
    pub recommended_working_set_bytes: u64,
    pub is_low_power: bool,
    pub is_removable: bool,
    /// The highest AppleN family supported, N from 7 to 10. None for none.
    pub apple_family: Option<u32>,
    /// hw.optional.arm64: the machine's CPU, not this build's architecture
    /// (an x86_64 build under Rosetta still reads true).
    pub cpu_is_arm64: bool,
}

/// A Metal device to a GpuInfo, and the gap it leaves, if any.
pub fn to_gpu_info(f: &MetalFacts) -> (GpuInfo, Option<GpuReadingGap>) {
    let name = Some(f.name.trim().to_owned()).filter(|n| !n.is_empty());
    let apple_silicon = f.has_unified_memory
        && f.cpu_is_arm64
        && f.apple_family
            .is_some_and(|n| n >= APPLE_SILICON_MIN_FAMILY);
    if apple_silicon {
        let architecture = f.apple_family.map(|n| format!("apple{n}"));
        let vram_mb = Some(f.recommended_working_set_bytes)
            .filter(|b| *b > 0)
            .and_then(super::bytes_to_mb);
        let (usable, gap) = match vram_mb {
            Some(_) => (
                support_table::usability(GpuVendor::Apple, architecture.as_deref()),
                None,
            ),
            None => (OllamaUsability::Unknown, Some(GpuReadingGap::MetalNoBudget)),
        };
        return (
            GpuInfo {
                vendor: GpuVendor::Apple,
                name,
                architecture,
                is_integrated: true,
                vram_mb,
                usable_by_ollama: usable,
            },
            gap,
        );
    }
    // An Intel Mac, or an arm64 Mac whose GPU did not answer as Apple7 or
    // newer: an honest Unknown row, sized by nothing.
    let vendor = vendor_from_name(&f.name, f.cpu_is_arm64);
    let is_integrated = f.has_unified_memory || (f.is_low_power && !f.is_removable);
    (
        GpuInfo {
            vendor,
            name,
            architecture: None,
            is_integrated,
            vram_mb: None,
            usable_by_ollama: OllamaUsability::Unknown,
        },
        None,
    )
}

/// Metal gives no PCI ids, so the vendor is read from the device name.
fn vendor_from_name(name: &str, cpu_is_arm64: bool) -> GpuVendor {
    let lower = name.to_ascii_lowercase();
    if lower.contains("amd") || lower.contains("radeon") {
        GpuVendor::Amd
    } else if lower.contains("intel") {
        GpuVendor::Intel
    } else if lower.contains("nvidia") || lower.contains("geforce") {
        GpuVendor::Nvidia
    } else if cpu_is_arm64 || lower.starts_with("apple") {
        GpuVendor::Apple
    } else {
        GpuVendor::Other
    }
}

/// The macOS reading. An empty device list gives MetalNoDevice.
pub fn macos_reading(devices: &[MetalFacts]) -> super::BackendReading {
    if devices.is_empty() {
        return super::BackendReading {
            gpus: Vec::new(),
            gaps: vec![GpuReadingGap::MetalNoDevice],
        };
    }
    let mut gpus = Vec::with_capacity(devices.len());
    let mut gaps = Vec::new();
    for d in devices {
        let (gpu, gap) = to_gpu_info(d);
        gpus.push(gpu);
        gaps.extend(gap);
    }
    super::BackendReading { gpus, gaps }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m_series(budget: u64, family: Option<u32>) -> MetalFacts {
        MetalFacts {
            name: "Apple M2 Pro".into(),
            has_unified_memory: true,
            recommended_working_set_bytes: budget,
            is_low_power: false,
            is_removable: false,
            apple_family: family,
            cpu_is_arm64: true,
        }
    }

    #[test]
    fn apple_silicon_takes_its_working_set_budget_and_is_usable() {
        let (g, gap) = to_gpu_info(&m_series(21_474_836_480, Some(8)));
        assert_eq!(gap, None);
        assert_eq!(g.vendor, GpuVendor::Apple);
        assert!(g.is_integrated);
        assert_eq!(g.vram_mb, Some(21_474));
        assert_eq!(g.architecture.as_deref(), Some("apple8"));
        assert_eq!(g.usable_by_ollama, OllamaUsability::Usable);
        assert_eq!(g.name.as_deref(), Some("Apple M2 Pro"));
    }

    #[test]
    fn each_family_from_7_to_10_is_usable() {
        for n in APPLE_SILICON_MIN_FAMILY..=APPLE_MAX_FAMILY {
            let (g, _) = to_gpu_info(&m_series(8_000_000_000, Some(n)));
            assert_eq!(g.architecture, Some(format!("apple{n}")));
            assert_eq!(g.usable_by_ollama, OllamaUsability::Usable, "apple{n}");
        }
    }

    #[test]
    fn a_zero_budget_gives_no_vram_unknown_and_metal_no_budget() {
        let (g, gap) = to_gpu_info(&m_series(0, Some(7)));
        assert_eq!(g.vram_mb, None);
        assert_eq!(g.usable_by_ollama, OllamaUsability::Unknown);
        assert_eq!(gap, Some(GpuReadingGap::MetalNoBudget));
        let r = macos_reading(&[m_series(0, Some(7))]);
        assert_eq!(r.gaps, vec![GpuReadingGap::MetalNoBudget]);
        assert_eq!(r.gpus.len(), 1);
    }

    #[test]
    fn a_budget_past_u32_megabytes_gives_no_vram_and_a_gap() {
        let (g, gap) = to_gpu_info(&m_series(u64::MAX, Some(9)));
        assert_eq!(g.vram_mb, None);
        assert_eq!(gap, Some(GpuReadingGap::MetalNoBudget));
    }

    #[test]
    fn an_intel_mac_gives_unknown_rows_with_no_vram() {
        let intel = MetalFacts {
            name: "Intel(R) UHD Graphics 630".into(),
            has_unified_memory: true,
            recommended_working_set_bytes: 1_610_612_736,
            is_low_power: true,
            is_removable: false,
            apple_family: None,
            cpu_is_arm64: false,
        };
        let amd = MetalFacts {
            name: "AMD Radeon Pro 5500M".into(),
            has_unified_memory: false,
            recommended_working_set_bytes: 8_573_157_376,
            is_low_power: false,
            is_removable: false,
            apple_family: None,
            cpu_is_arm64: false,
        };
        let r = macos_reading(&[intel, amd]);
        assert!(r.gaps.is_empty());
        assert_eq!(r.gpus[0].vendor, GpuVendor::Intel);
        assert!(r.gpus[0].is_integrated);
        assert_eq!(r.gpus[1].vendor, GpuVendor::Amd);
        assert!(!r.gpus[1].is_integrated);
        for g in &r.gpus {
            assert_eq!(g.vram_mb, None, "an AMD card's memory is left unset (D3)");
            assert_eq!(g.usable_by_ollama, OllamaUsability::Unknown);
            assert_eq!(g.architecture, None);
        }
    }

    #[test]
    fn unified_memory_without_an_arm64_cpu_is_unknown() {
        let mut f = m_series(8_000_000_000, Some(7));
        f.cpu_is_arm64 = false;
        let (g, gap) = to_gpu_info(&f);
        assert_eq!(g.usable_by_ollama, OllamaUsability::Unknown);
        assert_eq!(g.vram_mb, None);
        assert_eq!(gap, None);
    }

    #[test]
    fn an_arm64_mac_below_apple7_is_unknown() {
        for family in [None, Some(6)] {
            let (g, gap) = to_gpu_info(&m_series(8_000_000_000, family));
            assert_eq!(g.vendor, GpuVendor::Apple);
            assert_eq!(g.usable_by_ollama, OllamaUsability::Unknown);
            assert_eq!(g.vram_mb, None);
            assert_eq!(gap, None);
        }
    }

    #[test]
    fn no_device_gives_no_rows_and_metal_no_device() {
        let r = macos_reading(&[]);
        assert!(r.gpus.is_empty());
        assert_eq!(r.gaps, vec![GpuReadingGap::MetalNoDevice]);
    }

    #[test]
    fn the_engine_takes_the_gpu_path_for_an_apple_silicon_row() {
        let (g, _) = to_gpu_info(&m_series(21_474_836_480, Some(8)));
        assert_eq!(
            crate::hardware_probe::select_primary(std::slice::from_ref(&g)),
            Some(g)
        );
    }
}
