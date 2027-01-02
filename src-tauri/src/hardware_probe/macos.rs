// src-tauri/src/hardware_probe/macos.rs
//
// items.id=609 S3: the macOS GPU backend. Lists Metal's devices
// (MTLCopyAllDevices, which does not switch the Mac's active GPU) and reads
// name, hasUnifiedMemory, recommendedMaxWorkingSetSize, isLowPower,
// isRemovable and the highest supportsFamily(AppleN) for N = 10 down to 7.
// The CPU is read with sysctl hw.optional.arm64. All the rules are in
// apple_parse.rs, fixture-tested on Linux. No CLI tools (no system_profiler),
// no network.
//
// COMPILE-CHECKED ONLY: this file has been type-checked for the Apple targets
// (task 168 evidence), never run. Every Metal property used here exists from
// macOS 10.15; the app's floor is 14.0. Real readings are items.id=701's.

use objc2::rc::autoreleasepool;
use objc2_metal::{MTLCopyAllDevices, MTLDevice, MTLGPUFamily};

use super::apple_parse::{self, MetalFacts, APPLE_MAX_FAMILY, APPLE_SILICON_MIN_FAMILY};
use super::{AdapterHint, BackendReading, GpuBackend};

pub struct MacBackend;

const APPLE_FAMILIES: [(u32, MTLGPUFamily); 4] = [
    (10, MTLGPUFamily::Apple10),
    (9, MTLGPUFamily::Apple9),
    (8, MTLGPUFamily::Apple8),
    (7, MTLGPUFamily::Apple7),
];

/// hw.optional.arm64: 1 on Apple Silicon (also under Rosetta), absent or 0
/// on an Intel Mac. Any failure reads as not arm64.
fn cpu_is_arm64() -> bool {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: a NUL-terminated name, an out-pointer to a c_int and its size.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.optional.arm64".as_ptr(),
            (&mut value as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    rc == 0 && value == 1
}

fn read_metal() -> Vec<MetalFacts> {
    let arm64 = cpu_is_arm64();
    autoreleasepool(|_| {
        MTLCopyAllDevices()
            .iter()
            .map(|device| MetalFacts {
                name: device.name().to_string(),
                has_unified_memory: device.hasUnifiedMemory(),
                recommended_working_set_bytes: device.recommendedMaxWorkingSetSize(),
                is_low_power: device.isLowPower(),
                is_removable: device.isRemovable(),
                apple_family: APPLE_FAMILIES
                    .iter()
                    .find(|(_, family)| device.supportsFamily(*family))
                    .map(|(n, _)| *n),
                cpu_is_arm64: arm64,
            })
            .collect()
    })
}

impl GpuBackend for MacBackend {
    fn probe(&self, _hints: &[AdapterHint]) -> BackendReading {
        const _: () = assert!(APPLE_MAX_FAMILY == 10 && APPLE_SILICON_MIN_FAMILY == 7);
        apple_parse::macos_reading(&read_metal())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// items.id=701, on the Mac by hand (D6): Metal lists a device and the
    /// reading has a row for it.
    #[test]
    #[ignore = "real Mac hardware, run by hand for items.id=701"]
    fn metal_reads_this_mac() {
        let facts = read_metal();
        assert!(!facts.is_empty(), "Metal lists a device");
        let r = MacBackend.probe(&[]);
        assert_eq!(r.gpus.len(), facts.len());
        if cpu_is_arm64() {
            assert!(facts.iter().any(|f| f.apple_family.is_some()), "{facts:?}");
        }
    }
}
