//! items.id=1030 L-29: the locked versions of crates with a fixed RustSec
//! advisory stay at or above the fixed release. cargo deny does not fail on
//! these (they are marked "unsound", which deny.toml reports but does not
//! block), so this keeps a `cargo update` or a merge from moving them back.

const FLOORS: &[(&str, &str, &str)] = &[
    ("anyhow", "1.0.103", "RUSTSEC-2026-0190"),
    ("event-listener", "5.4.2", "RUSTSEC-2026-0221"),
    ("rustix", "1.1.6", "RUSTSEC-2026-0486"),
];

fn parse(v: &str) -> Vec<u64> {
    v.split(['.', '+', '-'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

#[test]
fn crates_with_a_fixed_advisory_are_locked_at_the_fixed_release_or_later() {
    let lock = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock"))
        .expect("Cargo.lock is readable");
    for (name, floor, advisory) in FLOORS {
        let header = format!("[[package]]\nname = \"{name}\"\nversion = \"");
        let versions: Vec<&str> = lock
            .match_indices(&header)
            .map(|(i, _)| {
                let rest = &lock[i + header.len()..];
                &rest[..rest.find('"').unwrap()]
            })
            .collect();
        assert!(!versions.is_empty(), "{name} is not in Cargo.lock");
        for v in versions {
            assert!(
                parse(v) >= parse(floor),
                "{name} {v} is locked; {advisory} is fixed in {floor}"
            );
        }
    }
}
