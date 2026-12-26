// src-tauri/src/hardware_probe/dxgi_parse.rs
//
// items.id=608 S2: the Windows GPU reading from what the DXGI adapter walk
// returned (windows.rs). Platform-neutral and pure, so the rules are
// fixture-tested on Linux CI. Built on handoff 12 task 79 and handoff 18 task
// 115 as Chat-PM ruled them (2026-12-19):
//   - Software adapters are dropped: DXGI's software flag, or Microsoft's PCI
//     vendor id (the Basic Render Driver, WARP).
//   - is_integrated comes from the wgpu hint with the same (vendor, device)
//     ids. An adapter with no matching hint counts as dedicated.
//   - Dedicated VRAM is DXGI's DedicatedVideoMemory for a dedicated card. An
//     integrated GPU reports None (decision D2: its "dedicated" figure is a
//     BIOS carve-out, and it shares system RAM).
//   - AMD and Intel get no architecture on Windows, so they are Unknown
//     (ruled: no Windows evidence for the AMD Vulkan verdict).
//   - NVIDIA rows are replaced wholesale by NVML rows when NVML answers.
//     Otherwise each DXGI NVIDIA row keeps its VRAM, is Unknown, and the
//     reading gets NvmlUnavailable.
//   - A failed walk gives no rows and DxgiFailed; the wgpu fallback in mod.rs
//     still reports presence.
// NOT verified on Windows hardware (items.id=701): what DXGI reports for a
// real card, and whether the hint ids match DXGI's on a hybrid laptop.

use super::nvml;
use super::support_table;
use super::{AdapterHint, BackendReading, GpuInfo, GpuReadingGap, GpuVendor};

/// PCI vendor id DXGI gives the Microsoft Basic Render Driver (WARP).
pub const PCI_VENDOR_MICROSOFT: u32 = 0x1414;
const PCI_VENDOR_NVIDIA: u32 = 0x10de;

/// One adapter as DXGI_ADAPTER_DESC1 describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DxgiAdapter {
    pub vendor_id: u32,
    pub device_id: u32,
    pub description: String,
    pub dedicated_video_bytes: u64,
    /// Logged for items.id=701's comparison; the reading does not use it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub shared_system_bytes: u64,
    /// DXGI_ADAPTER_FLAG_SOFTWARE.
    pub is_software: bool,
}

impl DxgiAdapter {
    fn is_hardware(&self) -> bool {
        !self.is_software && self.vendor_id != PCI_VENDOR_MICROSOFT
    }

    fn is_integrated(&self, hints: &[AdapterHint]) -> bool {
        hints
            .iter()
            .find(|h| h.vendor_id == self.vendor_id && h.device_id == self.device_id)
            .is_some_and(|h| h.is_integrated)
    }

    fn to_gpu_info(&self, hints: &[AdapterHint]) -> GpuInfo {
        let vendor = GpuVendor::from_pci(self.vendor_id);
        let is_integrated = self.is_integrated(hints);
        let vram_mb = if is_integrated || self.dedicated_video_bytes == 0 {
            None
        } else {
            super::bytes_to_mb(self.dedicated_video_bytes)
        };
        let name = Some(self.description.trim().to_owned()).filter(|n| !n.is_empty());
        GpuInfo {
            vendor,
            name,
            architecture: None,
            is_integrated,
            vram_mb,
            usable_by_ollama: support_table::usability(vendor, None),
        }
    }
}

/// UTF-16 DXGI description up to its first NUL (DXGI pads with zeros).
pub fn description_from_utf16(raw: &[u16]) -> String {
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    String::from_utf16_lossy(&raw[..end])
}

/// The Windows reading. `walk` is None when the DXGI walk failed. NVML is
/// asked only when a hardware NVIDIA adapter is present.
pub fn windows_reading(
    walk: Option<Vec<DxgiAdapter>>,
    hints: &[AdapterHint],
    query_nvml: impl FnOnce() -> Vec<nvml::NvmlDevice>,
) -> BackendReading {
    let Some(adapters) = walk else {
        return BackendReading {
            gpus: Vec::new(),
            gaps: vec![GpuReadingGap::DxgiFailed],
        };
    };
    let hardware: Vec<&DxgiAdapter> = adapters.iter().filter(|a| a.is_hardware()).collect();
    let mut gaps = Vec::new();
    let mut gpus: Vec<GpuInfo> = hardware
        .iter()
        .filter(|a| a.vendor_id != PCI_VENDOR_NVIDIA)
        .map(|a| a.to_gpu_info(hints))
        .collect();
    let nvidia: Vec<&&DxgiAdapter> = hardware
        .iter()
        .filter(|a| a.vendor_id == PCI_VENDOR_NVIDIA)
        .collect();
    if !nvidia.is_empty() {
        let devices = query_nvml();
        if devices.is_empty() {
            gaps.push(GpuReadingGap::NvmlUnavailable);
            gpus.extend(nvidia.iter().map(|a| a.to_gpu_info(hints)));
        } else {
            gpus.extend(devices.iter().map(nvml::to_gpu_info));
        }
    }
    BackendReading { gpus, gaps }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware_probe::OllamaUsability;

    const GIB: u64 = 1_073_741_824;

    fn adapter(vendor_id: u32, device_id: u32, name: &str, dedicated: u64) -> DxgiAdapter {
        DxgiAdapter {
            vendor_id,
            device_id,
            description: name.to_owned(),
            dedicated_video_bytes: dedicated,
            shared_system_bytes: 8 * GIB,
            is_software: false,
        }
    }

    fn hint(vendor_id: u32, device_id: u32, integrated: bool) -> AdapterHint {
        AdapterHint {
            vendor_id,
            device_id,
            name: String::new(),
            is_integrated: integrated,
        }
    }

    fn warp() -> DxgiAdapter {
        DxgiAdapter {
            is_software: true,
            ..adapter(
                PCI_VENDOR_MICROSOFT,
                0x8c,
                "Microsoft Basic Render Driver",
                0,
            )
        }
    }

    fn rtx(total_bytes: u64) -> nvml::NvmlDevice {
        nvml::NvmlDevice {
            name: "NVIDIA RTX A2000 Laptop GPU".into(),
            total_bytes,
            cc_major: 8,
            cc_minor: 6,
        }
    }

    fn never_asked() -> Vec<nvml::NvmlDevice> {
        panic!("NVML must not be asked without an NVIDIA adapter")
    }

    #[test]
    fn software_adapters_are_dropped_by_flag_or_by_microsofts_vendor_id() {
        let flagged_other = DxgiAdapter {
            is_software: true,
            ..adapter(0x8086, 0x46a6, "flagged", 0)
        };
        let unflagged_warp = DxgiAdapter {
            is_software: false,
            ..warp()
        };
        let r = windows_reading(
            Some(vec![warp(), flagged_other, unflagged_warp]),
            &[],
            never_asked,
        );
        assert!(r.gpus.is_empty());
        assert!(r.gaps.is_empty());
    }

    #[test]
    fn a_hybrid_laptop_gives_two_rows_with_integrated_from_the_hint() {
        let intel = adapter(
            0x8086,
            0x46a6,
            "Intel(R) Iris(R) Xe Graphics",
            128 * 1_048_576,
        );
        let nv = adapter(0x10de, 0x25b8, "NVIDIA RTX A2000 Laptop GPU", 4 * GIB);
        let hints = [hint(0x8086, 0x46a6, true), hint(0x10de, 0x25b8, false)];
        let r = windows_reading(Some(vec![intel, nv, warp()]), &hints, || vec![rtx(4 * GIB)]);
        assert!(r.gaps.is_empty());
        assert_eq!(r.gpus.len(), 2);
        let i = &r.gpus[0];
        assert_eq!(i.vendor, GpuVendor::Intel);
        assert!(i.is_integrated);
        assert_eq!(
            i.vram_mb, None,
            "an integrated GPU's carve-out is not VRAM (D2)"
        );
        assert_eq!(i.usable_by_ollama, OllamaUsability::Unknown);
        let n = &r.gpus[1];
        assert_eq!(n.vendor, GpuVendor::Nvidia);
        assert_eq!(n.architecture.as_deref(), Some("sm_86"));
        assert_eq!(n.vram_mb, Some(4_294));
        assert_eq!(n.usable_by_ollama, OllamaUsability::Usable);
    }

    #[test]
    fn nvml_rows_replace_every_dxgi_nvidia_row() {
        let a = adapter(0x10de, 0x2204, "NVIDIA GeForce RTX 3090", 24 * GIB);
        let b = adapter(0x10de, 0x2204, "NVIDIA GeForce RTX 3090", 24 * GIB);
        let r = windows_reading(Some(vec![a, b]), &[], || vec![rtx(24 * GIB)]);
        assert!(r.gaps.is_empty());
        assert_eq!(
            r.gpus.len(),
            1,
            "two DXGI rows, one NVML answer: NVML's rows only"
        );
        assert_eq!(r.gpus[0].architecture.as_deref(), Some("sm_86"));
    }

    #[test]
    fn without_nvml_the_dxgi_nvidia_row_keeps_its_vram_and_is_unknown() {
        let nv = adapter(0x10de, 0x1c03, "NVIDIA GeForce GTX 1060 6GB", 6 * GIB);
        let r = windows_reading(Some(vec![nv]), &[hint(0x10de, 0x1c03, false)], Vec::new);
        assert_eq!(r.gaps, vec![GpuReadingGap::NvmlUnavailable]);
        assert_eq!(r.gpus.len(), 1);
        let g = &r.gpus[0];
        assert_eq!(g.vendor, GpuVendor::Nvidia);
        assert_eq!(g.vram_mb, Some(6_442));
        assert_eq!(g.architecture, None);
        assert_eq!(g.usable_by_ollama, OllamaUsability::Unknown);
        assert_eq!(g.name.as_deref(), Some("NVIDIA GeForce GTX 1060 6GB"));
    }

    #[test]
    fn an_amd_card_is_unknown_with_its_dedicated_vram() {
        let amd = adapter(0x1002, 0x73ff, "AMD Radeon RX 6600", 8 * GIB);
        let r = windows_reading(Some(vec![amd]), &[hint(0x1002, 0x73ff, false)], never_asked);
        assert!(r.gaps.is_empty());
        assert_eq!(r.gpus[0].vendor, GpuVendor::Amd);
        assert_eq!(r.gpus[0].vram_mb, Some(8_589));
        assert_eq!(r.gpus[0].architecture, None);
        assert_eq!(r.gpus[0].usable_by_ollama, OllamaUsability::Unknown);
    }

    #[test]
    fn an_adapter_with_no_matching_hint_counts_as_dedicated() {
        let amd = adapter(0x1002, 0x1638, "AMD Radeon(TM) Graphics", 512 * 1_048_576);
        let r = windows_reading(Some(vec![amd]), &[hint(0x1002, 0x73ff, true)], never_asked);
        assert!(!r.gpus[0].is_integrated);
        assert_eq!(r.gpus[0].vram_mb, Some(536));
    }

    #[test]
    fn a_failed_walk_gives_no_rows_and_dxgi_failed() {
        let r = windows_reading(None, &[hint(0x10de, 0x2204, false)], never_asked);
        assert!(r.gpus.is_empty());
        assert_eq!(r.gaps, vec![GpuReadingGap::DxgiFailed]);
    }

    #[test]
    fn vram_that_overflows_u32_megabytes_is_none_and_zero_is_none() {
        let huge = adapter(0x1002, 0x1, "huge", u64::MAX);
        let zero = adapter(0x8086, 0x2, "zero", 0);
        let r = windows_reading(Some(vec![huge, zero]), &[], never_asked);
        assert_eq!(r.gpus[0].vram_mb, None);
        assert_eq!(r.gpus[1].vram_mb, None);
        // The largest that fits: u32::MAX megabytes.
        let fits = adapter(0x1002, 0x3, "fits", u64::from(u32::MAX) * 1_000_000);
        let r = windows_reading(Some(vec![fits]), &[], never_asked);
        assert_eq!(r.gpus[0].vram_mb, Some(u32::MAX));
    }

    #[test]
    fn a_description_is_read_up_to_its_first_nul() {
        let mut raw = [0u16; 128];
        for (i, c) in "AMD Radeon RX 6600".encode_utf16().enumerate() {
            raw[i] = c;
        }
        raw[40] = u16::from(b'x');
        assert_eq!(description_from_utf16(&raw), "AMD Radeon RX 6600");
        assert_eq!(description_from_utf16(&[0xd800, 0x41]), "\u{fffd}A");
        let full: Vec<u16> = "abc".encode_utf16().collect();
        assert_eq!(description_from_utf16(&full), "abc");
    }

    #[test]
    fn the_reading_through_mod_rs_keeps_the_fallback_for_a_failed_walk() {
        // A failed walk with a wgpu hint: Failed, and the hint's presence row.
        let hints = [hint(0x10de, 0x2204, false)];
        let (gpus, reading) = crate::hardware_probe::assemble_gpus(
            &hints,
            windows_reading(None, &hints, never_asked),
        );
        assert_eq!(
            reading,
            crate::hardware_probe::GpuReading::Failed(vec![GpuReadingGap::DxgiFailed])
        );
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].usable_by_ollama, OllamaUsability::Unknown);
    }
}
