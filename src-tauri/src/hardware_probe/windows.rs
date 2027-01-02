// src-tauri/src/hardware_probe/windows.rs
//
// items.id=608 S2: the Windows GPU backend. Walks DXGI's adapters
// (CreateDXGIFactory1, EnumAdapters1 until DXGI_ERROR_NOT_FOUND, GetDesc1) and
// asks NVML (nvml.dll from System32 only, nvml.rs) when an NVIDIA adapter is
// present. All the rules are in dxgi_parse.rs, fixture-tested on Linux. No
// CLI tools, no network, no WMI.
//
// COMPILE-CHECKED ONLY: this file has been type-checked for the Windows MSVC
// targets (task 168 evidence), never run. Real readings are items.id=701's.

use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
};

use super::dxgi_parse::{self, DxgiAdapter};
use super::nvml;
use super::{AdapterHint, BackendReading, GpuBackend};

pub struct WindowsBackend;

/// Every adapter DXGI lists, or None when any DXGI call fails.
fn walk_dxgi() -> Option<Vec<DxgiAdapter>> {
    // SAFETY: documented DXGI entry points called with valid arguments; the
    // COM objects are released when the windows crate's wrappers drop. DXGI
    // needs no COM apartment for this.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut out = Vec::new();
        for index in 0u32.. {
            let adapter = match factory.EnumAdapters1(index) {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => return None,
            };
            let desc = adapter.GetDesc1().ok()?;
            out.push(DxgiAdapter {
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                description: dxgi_parse::description_from_utf16(&desc.Description),
                dedicated_video_bytes: desc.DedicatedVideoMemory as u64,
                shared_system_bytes: desc.SharedSystemMemory as u64,
                is_software: desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0,
            });
        }
        Some(out)
    }
}

impl GpuBackend for WindowsBackend {
    fn probe(&self, hints: &[AdapterHint]) -> BackendReading {
        let walk = walk_dxgi();
        if let Some(adapters) = &walk {
            for a in adapters {
                log::debug!(
                    "hardware_probe: DXGI adapter {:04x}:{:04x} dedicated {} shared {} software {}",
                    a.vendor_id,
                    a.device_id,
                    a.dedicated_video_bytes,
                    a.shared_system_bytes,
                    a.is_software
                );
            }
        }
        dxgi_parse::windows_reading(walk, hints, || nvml::query(nvml::NVML_LIB_WINDOWS))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// items.id=701, on the Windows PC by hand (D6): the walk works and the
    /// reading is not Failed when wgpu saw a hardware adapter.
    #[test]
    #[ignore = "real Windows hardware, run by hand for items.id=701"]
    fn the_walk_reads_this_computer() {
        let walk = walk_dxgi().expect("DXGI answers");
        let hints = wgpu_hints();
        let r = WindowsBackend.probe(&hints);
        assert!(
            !walk.is_empty(),
            "DXGI lists at least the Basic Render Driver"
        );
        for g in &r.gpus {
            assert!(g.name.is_some() || g.vendor != super::super::GpuVendor::Other);
        }
        if !hints.is_empty() {
            assert!(!r.gpus.is_empty(), "a hardware adapter was seen: {r:?}");
        }
    }

    fn wgpu_hints() -> Vec<AdapterHint> {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(super::super::enumerate_adapters())
    }
}
