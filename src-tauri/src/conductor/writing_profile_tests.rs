// items.id=1105: the writing profile's data and its computer test.

use super::*;
use crate::hardware_probe::{GpuInfo, GpuVendor, HardwareProfile, RamClass};

fn profile() -> &'static WritingProfile {
    profiles()
        .first()
        .expect("block_data/writing_profiles.json reads")
}

pub(crate) fn computer(vram_mb: u32, ram_mb: u32) -> HardwareProfile {
    let gpu = GpuInfo {
        vendor: GpuVendor::Amd,
        name: None,
        architecture: None,
        is_integrated: false,
        vram_mb: Some(vram_mb),
        usable_by_ollama: OllamaUsability::Usable,
    };
    HardwareProfile {
        profile_version: crate::hardware_probe::PROFILE_VERSION,
        ram_mb,
        ram_class: RamClass::from_mb(ram_mb),
        cpu_cores: 8,
        primary_gpu: Some(gpu.clone()),
        gpus: vec![gpu],
        gpu_reading: crate::hardware_probe::GpuReading::Complete,
    }
}

/// The wording is the file that was tested, byte for byte.
#[test]
fn the_card8_wording_is_the_tested_file() {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(CARD8_TYPES.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "bffeddd213cc31755cf80d2f1faa634e8c1c31f8bed223c55d867ef60fee6ecf"
    );
}

/// Both wordings hold the same document types, and the settings that decide
/// whether the voice step runs are the same in both.
#[test]
fn the_two_wordings_differ_only_where_the_pass_can_follow() {
    let today = registry_for(None).unwrap();
    let card8 = registry_for(Some(profile())).unwrap();
    let ids = |r: &Registry| r.types.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(today), ids(card8));
    for (a, b) in today.types.iter().zip(&card8.types) {
        let (x, y) = (&a.settings, &b.settings);
        assert_eq!(
            (&x.tone, &x.formality, &x.directness, &x.pacing),
            (&y.tone, &y.formality, &y.directness, &y.pacing),
            "{}",
            a.id
        );
    }
}

#[test]
fn the_profile_names_a_model_that_is_curated_and_pinned() {
    use crate::providers::curated_models as curated;
    let p = profile();
    assert!(curated::is_curated_local_model_tag(&p.model_tag));
    assert!(curated::pinned_digest(&p.model_tag).is_some());
}

/// The profile's row in shared.db carries the profile's model name: the download
/// pulls the row's name, the run asks for the profile's.
#[tokio::test]
async fn the_profiles_row_names_the_profiles_model() {
    use sqlx::{sqlite::SqliteConnectOptions, ConnectOptions};
    let mut conn = SqliteConnectOptions::new()
        .filename(":memory:")
        .connect()
        .await
        .unwrap();
    crate::persistence::migrations::run_migrations(&mut conn, "shared", None)
        .await
        .unwrap();
    for p in profiles() {
        let tag: String = sqlx::query_scalar("SELECT local_model_tag FROM providers WHERE id = ?")
            .bind(&p.provider_id)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(tag, p.model_tag);
    }
}

#[test]
fn every_computer_condition_is_needed() {
    let p = profile();
    let good = computer(8589, 32000);
    assert!(computer_qualifies(p, &good));
    assert!(computer_qualifies(
        p,
        &computer(p.min_vram_mb, p.min_ram_mb)
    ));
    assert!(!computer_qualifies(p, &computer(p.min_vram_mb - 1, 32000)));
    assert!(!computer_qualifies(p, &computer(8589, p.min_ram_mb - 1)));
    let change = |f: &dyn Fn(&mut GpuInfo)| {
        let mut c = good.clone();
        f(c.primary_gpu.as_mut().unwrap());
        c
    };
    for bad in [
        change(&|g| g.is_integrated = true),
        change(&|g| g.vram_mb = None),
        change(&|g| g.usable_by_ollama = OllamaUsability::Unusable),
        change(&|g| g.usable_by_ollama = OllamaUsability::Unknown),
        HardwareProfile {
            primary_gpu: None,
            ..good.clone()
        },
    ] {
        assert!(!computer_qualifies(p, &bad), "{bad:?}");
    }
}
