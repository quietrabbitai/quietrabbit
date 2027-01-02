// src-tauri/src/conductor/routing_tier_yaml_tests.rs
//
// items.id=762 C1: every form a routing tier can be written in, through both
// parsers that read one (serde_saphyr for a .focus file, serde_json for a
// composition step's customization).

use serde::Deserialize;

use super::*;

#[derive(Deserialize)]
struct One {
    t: RoutingTierYaml,
}

fn yaml(value: &str) -> Result<RoutingTierYaml, String> {
    let one: One = serde_saphyr::from_str(&format!("t: {value}\n")).map_err(|e| e.to_string())?;
    Ok(one.t)
}

fn json(value: &str) -> Result<RoutingTierYaml, String> {
    let one: One =
        serde_json::from_str(&format!("{{\"t\": {value}}}")).map_err(|e| e.to_string())?;
    Ok(one.t)
}

fn access(r: Result<RoutingTierYaml, String>) -> Result<ExternalAccess, String> {
    r?.to_access()
}

#[test]
fn the_numbers_keep_their_meaning_in_both_parsers() {
    for (text, want) in [
        ("1", ExternalAccess::LocalOnly),
        ("2", ExternalAccess::AnonymousRequired),
        ("3", ExternalAccess::Unrestricted),
    ] {
        assert_eq!(access(yaml(text)), Ok(want), "yaml {text}");
        assert_eq!(access(json(text)), Ok(want), "json {text}");
    }
}

#[test]
fn every_ceiling_name_reads_as_from_str_reads_it() {
    for want in [
        ExternalAccess::LocalOnly,
        ExternalAccess::AnonymousRequired,
        ExternalAccess::AnonymousPreferred,
        ExternalAccess::Unrestricted,
    ] {
        let name = want.as_str();
        assert_eq!(access(yaml(name)), Ok(want), "yaml {name}");
        assert_eq!(
            access(json(&format!("\"{name}\""))),
            Ok(want),
            "json {name}"
        );
        assert_eq!(ExternalAccess::from_str(name), Ok(want));
    }
}

#[test]
fn anything_else_is_an_error_never_local_only() {
    for text in [
        "0",
        "4",
        "255",
        "256",
        "-1",
        "2.5",
        "true",
        "yes",
        "Unrestricted",
        "LOCAL_ONLY",
        "\"\"",
        "\" local_only\"",
        "[1]",
        "{a: 1}",
        "anonymous",
        "\"2\"",
    ] {
        let got = access(yaml(text));
        assert!(got.is_err(), "yaml {text} gave {got:?}");
    }
    for text in [
        "0",
        "4",
        "-1",
        "2.5",
        "true",
        "\"Unrestricted\"",
        "\"\"",
        "[1]",
        "{}",
        "null",
    ] {
        let got = access(json(text));
        assert!(got.is_err(), "json {text} gave {got:?}");
    }
}

#[test]
fn the_error_names_the_value_and_the_names_allowed() {
    let e = access(yaml("4")).unwrap_err();
    assert!(
        e.contains("routing_tier value 4 is not 1, 2 or 3 or a ceiling name"),
        "{e}"
    );
    assert!(e.contains("anonymous_preferred"), "{e}");
    let e = access(yaml("wide_open")).unwrap_err();
    assert!(e.contains("wide_open"), "{e}");
}

#[test]
fn the_hand_off_default_is_the_same_for_3_and_unrestricted_and_false_otherwise() {
    assert!(yaml("3").unwrap().is_unrestricted());
    assert!(yaml("unrestricted").unwrap().is_unrestricted());
    for text in [
        "1",
        "2",
        "local_only",
        "anonymous_required",
        "anonymous_preferred",
        "4",
        "nope",
    ] {
        assert!(!yaml(text).unwrap().is_unrestricted(), "{text}");
    }
}
