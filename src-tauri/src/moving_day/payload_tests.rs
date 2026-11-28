use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::*;

/// Test-only password.
const PW: &str = "correct horse battery staple";

const FIXED_FILE: &[u8] = include_bytes!("../../tests/fixtures/moving_day/export_v1.bin");
const FIXED_DATA: &str = include_str!("../../tests/fixtures/moving_day/export_v1_data.json");

fn fact(id: &str, label: &str, value: &str) -> Fact {
    Fact {
        id: id.to_owned(),
        label: label.to_owned(),
        value: value.to_owned(),
        valid_from: "2026-01-02T03:04:05+00:00".to_owned(),
        valid_until: StillActive,
        source: "user_confirmed".to_owned(),
        sensitivity: Some(Sensitivity::Personal),
        copied_from: None,
    }
}

fn section(id: &str, entity_type: &str, name: &str, facts: Vec<Fact>) -> Section {
    Section {
        id: id.to_owned(),
        entity_type: entity_type.to_owned(),
        name: name.to_owned(),
        parent_id: None,
        owner_focus: None,
        facts,
    }
}

fn persona(id: &str, name: &str) -> PersonaBlock {
    PersonaBlock {
        id: id.to_owned(),
        name: name.to_owned(),
        persona_type: Some(PersonaType::Standard),
        general: Vec::new(),
        sections: Vec::new(),
    }
}

fn export_of(personas: Vec<PersonaBlock>) -> Export {
    Export {
        format_version: FORMAT_VERSION,
        export_id: "export-0001".to_owned(),
        created_at: "2026-11-28T10:00:00+00:00".to_owned(),
        personas,
    }
}

/// Invented data with every field of the format in use. The fixed file holds
/// exactly this: changing it means making a new fixed file, which is only right
/// when the format changes.
fn sample() -> Export {
    let mut health = persona("persona-health", "Health");
    health.persona_type = Some(PersonaType::Protected);
    let mut allergy = fact("fact-1", "known_allergy", "Penicillin");
    allergy.sensitivity = Some(Sensitivity::Medical);
    let mut income = fact("fact-2", "annual_income", "50,000");
    income.sensitivity = Some(Sensitivity::Financial);
    income.copied_from = Some(CopiedFrom {
        persona_id: Some("persona-work".to_owned()),
    });
    let mut city = fact("fact-3", "location_city", "Z\u{fc}rich");
    city.sensitivity = Some(Sensitivity::General);
    city.copied_from = Some(CopiedFrom { persona_id: None });
    health.general = vec![allergy, income, city];

    let family = section("sec-family", "person", "Family", Vec::new());
    let mut child = section(
        "sec-maya",
        "person",
        "Maya",
        vec![fact("fact-4", "school_name", "Hill School\nSecond line")],
    );
    child.parent_id = Some("sec-family".to_owned());
    let mut device = section(
        "sec-router",
        "focus_subject",
        "Home router",
        vec![
            fact("fact-5", "subject_class", "network:router"),
            fact("fact-6", "serial_number", "SN-12345"),
        ],
    );
    device.owner_focus = Some("tech-support".to_owned());
    health.sections = vec![family, child, device];

    let mut silent = persona("persona-work", "Work");
    silent.persona_type = None;
    // The same ids as in the other Persona: a sync copy can do this.
    let mut title = fact("fact-1", "job_title", "Engineer");
    title.sensitivity = None;
    silent.general = vec![title];
    silent.sections = vec![section("sec-family", "project", "Atlas", Vec::new())];

    export_of(vec![health, silent])
}

fn payload_with_line(data: &str) -> Vec<u8> {
    format!("anything\n{MARKER_LINE}\n{data}\n").into_bytes()
}

fn sample_json() -> Value {
    serde_json::to_value(sample()).expect("json")
}

fn decode_value(value: &Value) -> Result<Export, DecodeError> {
    decode(&payload_with_line(&value.to_string()))
}

/// Text that tries every way out of its place.
fn awkward() -> Vec<String> {
    vec![
        "line one\nline two\r\nline three".to_owned(),
        "nul\u{0}tab\tbell\u{7}".to_owned(),
        format!("\n{MARKER_LINE}\n{{\"format_version\":2}}\n"),
        "{\"id\":\"x\",\"value\":null}".to_owned(),
        "quote \" backslash \\ slash /".to_owned(),
        "separators \u{2028}\u{2029}\u{85}".to_owned(),
        "direction \u{202e}reversed\u{2066}\u{200f}".to_owned(),
        "emoji \u{1f407} and \u{6771}\u{4eac}".to_owned(),
        String::new(),
        "x".repeat(300_000),
    ]
}

// ---------------------------------------------------------------------------
// Round trip and layout
// ---------------------------------------------------------------------------

#[test]
fn every_field_comes_back_as_it_went_in() {
    let export = sample();
    let payload = encode(&export).expect("encode");
    assert!(decode(&payload).expect("decode") == export);
}

#[test]
fn awkward_text_comes_back_exactly_from_every_free_text_field() {
    for text in awkward() {
        let mut p = persona("p1", &text);
        let mut f = fact(&text, &text, &text);
        f.valid_from = text.clone();
        f.source = text.clone();
        p.general = vec![f];
        // Section and fact ids are any text too, as in the store.
        let mut parent = section(&format!("a{text}"), &text, &text, Vec::new());
        let mut child = section(&format!("b{text}"), "person", &text, Vec::new());
        child.parent_id = Some(parent.id.clone());
        parent.facts = vec![fact(&format!("c{text}"), &text, &text)];
        p.sections = vec![parent, child];
        let export = export_of(vec![p]);
        let payload = encode(&export).expect("encode");
        assert!(
            decode(&payload).expect("decode") == export,
            "{} bytes",
            text.len()
        );
    }
}

#[test]
fn the_payload_ends_in_the_marker_and_one_line_of_data() {
    let payload = encode(&sample()).expect("encode");
    let text = std::str::from_utf8(&payload).expect("utf-8");
    assert!(text.ends_with('\n') && !text.contains('\r'));
    let lines: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
    assert_eq!(lines[lines.len() - 2], MARKER_LINE);
    let data: Value = serde_json::from_str(lines[lines.len() - 1]).expect("one line of JSON");
    assert_eq!(data["format_version"], 1);
    assert_eq!(
        data["personas"][0]["general"][0]["valid_until"],
        Value::Null
    );
    assert!(data["personas"][0]["general"][0]
        .as_object()
        .expect("object")
        .contains_key("valid_until"));
}

#[test]
fn only_the_last_two_lines_are_read() {
    let export = sample();
    let payload = encode(&export).expect("encode");
    let text = std::str::from_utf8(&payload).expect("utf-8");
    let data = machine_line(&payload).expect("data").to_owned();
    // A forged section earlier in the text, and edited or removed prose.
    let forged = sample_json().to_string().replace("Penicillin", "Forged");
    for prose in [
        String::new(),
        format!("{MARKER_LINE}\n{forged}\n"),
        format!("{MARKER_LINE}\n{MARKER_LINE}\n"),
        text.replace("Penicillin", "Edited"),
        "not Markdown at all {{{\n".to_owned(),
    ] {
        let changed = format!("{prose}\n{MARKER_LINE}\n{data}\n");
        assert!(decode(changed.as_bytes()).expect("decode") == export);
    }
    // The marker may be the first line.
    let bare = format!("{MARKER_LINE}\n{data}\n");
    assert!(decode(bare.as_bytes()).is_ok());
}

#[test]
fn broken_framing_is_damage() {
    let data = sample_json().to_string();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("data only", format!("{data}\n").into_bytes()),
        ("no marker", format!("text\n{data}\n").into_bytes()),
        (
            "marker moved up",
            format!("{MARKER_LINE}\ntext\n{data}\n").into_bytes(),
        ),
        (
            "marker after",
            format!("{data}\n{MARKER_LINE}\n").into_bytes(),
        ),
        (
            "text after the data",
            format!("{MARKER_LINE}\n{data}\nmore\n").into_bytes(),
        ),
        (
            "blank line after the data",
            format!("{MARKER_LINE}\n{data}\n\n").into_bytes(),
        ),
        (
            "no final line feed",
            format!("{MARKER_LINE}\n{data}").into_bytes(),
        ),
        ("CRLF", format!("{MARKER_LINE}\r\n{data}\r\n").into_bytes()),
        (
            "marker with a space",
            format!("{MARKER_LINE} \n{data}\n").into_bytes(),
        ),
        (
            "two values on the line",
            format!("{MARKER_LINE}\n{data}{data}\n").into_bytes(),
        ),
        ("invalid UTF-8", {
            let mut bytes = b"\xff\n".to_vec();
            bytes.extend(payload_with_line(&data));
            bytes
        }),
    ];
    for (what, payload) in cases {
        assert_eq!(decode(&payload), Err(DecodeError::Damaged), "{what}");
    }
}

// ---------------------------------------------------------------------------
// Version
// ---------------------------------------------------------------------------

#[test]
fn a_higher_version_is_newer_whatever_else_the_line_holds() {
    for data in [
        r#"{"format_version":2}"#,
        r#"{"format_version":2,"shape":{"new":[1,[2,{"deeper":null}]]}}"#,
        r#"{"personas":"not a list","format_version":999999999999}"#,
    ] {
        let payload = payload_with_line(data);
        assert_eq!(decode(&payload), Err(DecodeError::NewerVersion), "{data}");
        assert_eq!(
            from_payload(&payload).map(|_| ()),
            Err(OpenError::NewerVersion)
        );
    }
}

#[test]
fn a_version_that_is_not_a_positive_integer_is_damage() {
    for data in [
        r#"{}"#,
        r#"{"format_version":0}"#,
        r#"{"format_version":"2"}"#,
        r#"{"format_version":2.0}"#,
        r#"{"format_version":-1}"#,
        r#"{"format_version":null}"#,
        r#"{"format_version":184467440737095516160}"#,
        r#"{"format_version":2,"format_version":2}"#,
        r#"{"format_version":1,"format_version":2}"#,
        r#"[2]"#,
        r#"2"#,
        "",
    ] {
        let payload = payload_with_line(data);
        assert_eq!(decode(&payload), Err(DecodeError::Damaged), "{data}");
        assert_eq!(
            from_payload(&payload).map(|_| ()),
            Err(OpenError::PasswordOrDamaged)
        );
    }
}

#[test]
fn version_one_is_the_container_version_too() {
    assert_eq!(FORMAT_VERSION, 1);
    let file = write(&sample(), PW).expect("write");
    assert!(file.starts_with(format!("QRMEMORY {FORMAT_VERSION}\n").as_bytes()));
}

// ---------------------------------------------------------------------------
// Strictness
// ---------------------------------------------------------------------------

/// A JSON pointer to one object of each level, with its required keys.
const LEVELS: [(&str, &[&str]); 5] = [
    (
        "",
        &["format_version", "export_id", "created_at", "personas"],
    ),
    ("/personas/0", &["id", "name", "general", "sections"]),
    (
        "/personas/0/sections/1",
        &[
            "id",
            "entity_type",
            "name",
            "parent_id",
            "owner_focus",
            "facts",
        ],
    ),
    (
        "/personas/0/general/1",
        &[
            "id",
            "label",
            "value",
            "valid_from",
            "valid_until",
            "source",
            "copied_from",
        ],
    ),
    ("/personas/0/general/1/copied_from", &["persona_id"]),
];

#[test]
fn an_unknown_field_is_damage_at_every_level() {
    assert!(decode_value(&sample_json()).is_ok());
    for (pointer, _) in LEVELS {
        let mut value = sample_json();
        value
            .pointer_mut(pointer)
            .and_then(Value::as_object_mut)
            .expect("object")
            .insert("extra".to_owned(), json!(1));
        assert_eq!(decode_value(&value), Err(DecodeError::Damaged), "{pointer}");
    }
}

#[test]
fn each_required_field_must_be_there() {
    for (pointer, keys) in LEVELS {
        for key in keys {
            let mut value = sample_json();
            let removed = value
                .pointer_mut(pointer)
                .and_then(Value::as_object_mut)
                .expect("object")
                .remove(*key);
            assert!(removed.is_some(), "{pointer} {key}");
            assert_eq!(
                decode_value(&value),
                Err(DecodeError::Damaged),
                "{pointer} without {key}"
            );
        }
    }
}

#[test]
fn a_repeated_field_is_damage_at_every_level() {
    let data = serde_json::to_string(&sample()).expect("json");
    for (once, key) in [
        ("\"export_id\":", "export_id"),
        ("\"general\":", "general"),
        ("\"owner_focus\":", "owner_focus"),
        ("\"valid_until\":", "valid_until"),
        ("\"persona_id\":", "persona_id"),
        ("\"sensitivity\":", "sensitivity"),
        ("\"type\":", "type"),
    ] {
        let start = data.find(once).expect("key");
        let after = &data[start + once.len()..];
        // The key's own value, which is a string, a null or an array here.
        let end = after.find([',', '}']).expect("end");
        let value = if after.starts_with('[') {
            "[]"
        } else {
            &after[..end]
        };
        let repeated = format!("{}\"{key}\":{value},{}", &data[..start], &data[start..]);
        assert_eq!(
            decode(&payload_with_line(&repeated)),
            Err(DecodeError::Damaged),
            "{key}"
        );
    }
}

#[test]
fn an_array_cannot_stand_in_for_an_object() {
    // serde would read these by position, with no field named.
    let whole = json!([1, "e", "2026-11-28T10:00:00Z", []]);
    assert_eq!(decode_value(&whole), Err(DecodeError::Damaged));
    for (pointer, array) in [
        ("/personas/0", json!(["p", "n", "standard", [], []])),
        (
            "/personas/0/sections/0",
            json!(["s", "t", "n", null, null, []]),
        ),
        (
            "/personas/0/general/0",
            json!(["f", "l", "v", "d", null, "s", "general", null]),
        ),
        ("/personas/0/general/1/copied_from", json!([null])),
    ] {
        let mut value = sample_json();
        *value.pointer_mut(pointer).expect("pointer") = array;
        assert_eq!(decode_value(&value), Err(DecodeError::Damaged), "{pointer}");
    }
}

#[test]
fn valid_until_must_be_null() {
    for until in [
        json!("2026-12-31T00:00:00Z"),
        json!(""),
        json!(0),
        json!(false),
        json!({}),
    ] {
        let mut value = sample_json();
        value["personas"][0]["general"][0]["valid_until"] = until.clone();
        assert_eq!(decode_value(&value), Err(DecodeError::Damaged), "{until}");
    }
}

#[test]
fn a_persona_type_or_hint_the_format_does_not_know_reads_as_not_said() {
    for word in [Some(json!("personal")), Some(json!(null)), None] {
        let mut value = sample_json();
        let block = value["personas"][0].as_object_mut().expect("persona");
        match &word {
            Some(w) => block.insert("type".to_owned(), w.clone()),
            None => block.remove("type"),
        };
        let export = decode_value(&value).expect("decode");
        assert_eq!(export.personas[0].persona_type, None, "{word:?}");
    }
    for word in [Some(json!("secret")), Some(json!(null)), None] {
        let mut value = sample_json();
        let f = value["personas"][0]["general"][0]
            .as_object_mut()
            .expect("fact");
        match &word {
            Some(w) => f.insert("sensitivity".to_owned(), w.clone()),
            None => f.remove("sensitivity"),
        };
        let export = decode_value(&value).expect("decode");
        assert_eq!(export.personas[0].general[0].sensitivity, None, "{word:?}");
    }
    // A word it does not know is one thing; something that is no word is damage.
    for pointer in ["/personas/0/type", "/personas/0/general/0/sensitivity"] {
        let mut value = sample_json();
        *value.pointer_mut(pointer).expect("pointer") = json!(1);
        assert_eq!(decode_value(&value), Err(DecodeError::Damaged), "{pointer}");
    }
    // Nothing is written for "not said".
    let mut export = sample();
    export.personas[0].persona_type = None;
    export.personas[0].general[0].sensitivity = None;
    let data = serde_json::to_value(&export).expect("json");
    assert!(data["personas"][0].get("type").is_none());
    assert!(data["personas"][0]["general"][0]
        .get("sensitivity")
        .is_none());
}

// ---------------------------------------------------------------------------
// The rules, from the writer and the reader
// ---------------------------------------------------------------------------

/// The writer refuses `change` with `rule`, and the reader refuses the same data.
fn assert_rule(rule: Rule, what: &str, change: impl FnOnce(&mut Export)) {
    let mut export = sample();
    change(&mut export);
    match encode(&export) {
        Err(EncodeError::Invalid(v)) => assert_eq!(v.rule, rule, "{what}"),
        other => panic!("{what}: {other:?}"),
    }
    let data = serde_json::to_string(&export).expect("json");
    assert_eq!(
        decode(&payload_with_line(&data)),
        Err(DecodeError::Damaged),
        "{what}: reader"
    );
}

/// Both accept `change`.
fn assert_allowed(what: &str, change: impl FnOnce(&mut Export)) {
    let mut export = sample();
    change(&mut export);
    let payload = encode(&export).unwrap_or_else(|e| panic!("{what}: {e:?}"));
    assert!(decode(&payload).expect(what) == export, "{what}");
}

const BAD_IDS: [&str; 6] = ["", "../x", "a/b", "a b", "a.b", "\u{e9}"];

#[test]
fn persona_and_export_ids_are_narrow() {
    let longest = "a".repeat(MAX_ID_CHARS);
    let too_long = "a".repeat(MAX_ID_CHARS + 1);
    for bad in BAD_IDS.iter().copied().chain([too_long.as_str()]) {
        assert_rule(Rule::PersonaId, bad, |e| e.personas[0].id = bad.to_owned());
        assert_rule(Rule::ExportId, bad, |e| e.export_id = bad.to_owned());
        assert_rule(Rule::CopiedFromId, bad, |e| {
            e.personas[0].general[1].copied_from = Some(CopiedFrom {
                persona_id: Some(bad.to_owned()),
            });
        });
    }
    assert_allowed("longest ids", |e| {
        e.personas[0].id = longest.clone();
        e.export_id = longest.clone();
    });
    assert_allowed("a UUID", |e| {
        e.personas[0].id = "8268eb19-02e7-41db-897b-2d3f34d7ac88".to_owned();
    });
}

/// As in the store: persona share and sync copy the sender's ids unchecked.
#[test]
fn section_and_fact_ids_are_any_text() {
    let long = "i".repeat(5_000);
    for id in BAD_IDS.iter().copied().chain([long.as_str()]) {
        assert_allowed("section and fact id", |e| {
            e.personas[0].sections[2].id = id.to_owned();
            e.personas[0].sections[2].facts[0].id = id.to_owned();
        });
    }
}

#[test]
fn the_date_and_version_of_the_file_are_checked() {
    for bad in ["", "yesterday", "2026-11-28", "2026-13-01T00:00:00Z"] {
        assert_rule(Rule::CreatedAt, bad, |e| e.created_at = bad.to_owned());
    }
    let mut export = sample();
    export.format_version = 2;
    assert!(matches!(
        encode(&export),
        Err(EncodeError::Invalid(Violation {
            rule: Rule::FormatVersion,
            ..
        }))
    ));
    // A fact's own date is not parsed here.
    assert_allowed("free valid_from", |e| {
        e.personas[0].general[0].valid_from = "some time ago".to_owned();
    });
}

#[test]
fn a_device_is_never_an_ordinary_section() {
    assert_rule(Rule::UnownedDevice, "no owner", |e| {
        e.personas[0].sections[2].owner_focus = None;
    });
    assert_rule(Rule::OwnedWithParent, "owned child", |e| {
        e.personas[0].sections[2].parent_id = Some("sec-family".to_owned());
    });
    let long = "a".repeat(65);
    for bad in ["", "Tech-Support", "tech support", "../x", long.as_str()] {
        assert_rule(Rule::OwnerFocus, bad, |e| {
            e.personas[0].sections[2].owner_focus = Some(bad.to_owned());
        });
    }
    // Which owners import accepts is import's rule, not the format's.
    assert_allowed("another owner", |e| {
        e.personas[0].sections[2].owner_focus = Some("some-focus".to_owned());
    });
}

#[test]
fn ids_and_labels_are_unique_where_the_store_makes_them_unique() {
    assert_rule(Rule::DuplicatePersona, "persona id", |e| {
        e.personas[1].id = e.personas[0].id.clone();
    });
    assert_rule(Rule::DuplicateSection, "section id", |e| {
        e.personas[0].sections[1].id = "sec-router".to_owned();
    });
    assert_rule(Rule::DuplicateFact, "fact id, general and a section", |e| {
        e.personas[0].sections[1].facts[0].id = "fact-1".to_owned();
    });
    assert_rule(Rule::DuplicateLabel, "general label", |e| {
        e.personas[0].general[1].label = "known_allergy".to_owned();
    });
    assert_rule(Rule::DuplicateLabel, "section label", |e| {
        e.personas[0].sections[2].facts[1].label = "subject_class".to_owned();
    });
    assert_allowed("a label in two sections", |e| {
        e.personas[0].sections[1].facts[0].label = "known_allergy".to_owned();
    });
    assert_allowed("labels differing in case", |e| {
        e.personas[0].general[1].label = "Known_allergy".to_owned();
    });
}

#[test]
fn a_parent_is_in_the_same_persona_and_chains_end() {
    assert_rule(Rule::UnknownParent, "missing", |e| {
        e.personas[0].sections[1].parent_id = Some("nowhere".to_owned());
    });
    assert_rule(Rule::UnknownParent, "another Persona's section", |e| {
        e.personas[1].sections[0].parent_id = Some("sec-maya".to_owned());
    });
    assert_rule(Rule::ParentCycle, "its own parent", |e| {
        e.personas[0].sections[0].parent_id = Some("sec-family".to_owned());
    });
    assert_rule(Rule::ParentCycle, "two", |e| {
        e.personas[0].sections[0].parent_id = Some("sec-maya".to_owned());
    });
    assert_allowed("a child before its parent", |e| {
        e.personas[0].sections.swap(0, 1);
    });
    assert_eq!(first_in_a_cycle(&[Some(1), Some(2), None, Some(1)]), None);
    assert_eq!(first_in_a_cycle(&[None, Some(2), Some(1)]), Some(1));
}

#[test]
fn the_counts_are_bounded() {
    assert_rule(Rule::PersonaCount, "none", |e| e.personas.clear());
    let personas = |n: usize| {
        export_of(
            (0..n)
                .map(|i| persona(&format!("p{i}"), "n"))
                .collect::<Vec<_>>(),
        )
    };
    assert!(check(&personas(MAX_PERSONAS)).is_ok());
    assert_eq!(
        check(&personas(MAX_PERSONAS + 1)).map_err(|v| v.rule),
        Err(Rule::PersonaCount)
    );
    let mut export = personas(2);
    export.personas[0].sections = (0..MAX_SECTIONS)
        .map(|i| section(&i.to_string(), "t", "n", Vec::new()))
        .collect();
    assert!(check(&export).is_ok());
    // The limit is on the file, not on one Persona.
    export.personas[1]
        .sections
        .push(section("one-more", "t", "n", Vec::new()));
    assert_eq!(check(&export).map_err(|v| v.rule), Err(Rule::SectionCount));
    let mut export = personas(2);
    export.personas[0].general = (0..MAX_FACTS)
        .map(|i| fact(&i.to_string(), &i.to_string(), ""))
        .collect();
    assert!(check(&export).is_ok());
    export.personas[1].general = vec![fact("a", "a", "")];
    assert_eq!(check(&export).map_err(|v| v.rule), Err(Rule::FactCount));
}

#[test]
fn a_payload_over_the_limit_is_not_made_or_read() {
    let mut export = sample();
    // Fits as data alone, not with the readable text beside it.
    export.personas[0].general[0].value = "v".repeat(container::MAX_PLAINTEXT_BYTES / 2 + 1);
    assert_eq!(encode(&export).map(|p| p.len()), Err(EncodeError::TooLarge));
    // The data alone is over.
    export.personas[0].general[0].value = "v".repeat(container::MAX_PLAINTEXT_BYTES);
    assert_eq!(encode(&export).map(|p| p.len()), Err(EncodeError::TooLarge));
    let data = sample_json().to_string();
    let mut payload = vec![b'\n'; container::MAX_PLAINTEXT_BYTES];
    payload.extend(payload_with_line(&data));
    assert_eq!(decode(&payload), Err(DecodeError::Damaged));
}

#[test]
fn copied_from_follows_the_row() {
    let of = |source: Option<&str>, cross: bool, origin: Option<&str>| {
        CopiedFrom::of("here", source, cross, origin)
            .map(|c| c.persona_id.unwrap_or_else(|| "(unnamed)".to_owned()))
    };
    // The Persona's own row.
    assert_eq!(of(Some("here"), false, None), None);
    // A cross-Persona export, with and without its origin.
    assert_eq!(of(Some("here"), true, Some("there")), Some("there".into()));
    assert_eq!(of(Some("here"), true, None), Some("(unnamed)".into()));
    assert_eq!(of(Some("other"), true, Some("there")), Some("there".into()));
    // Another source, or none, is marked whatever the flag says.
    assert_eq!(of(Some("other"), false, None), Some("other".into()));
    assert_eq!(of(None, false, None), Some("(unnamed)".into()));
}

// ---------------------------------------------------------------------------
// Readable text
// ---------------------------------------------------------------------------

fn readable(export: &Export) -> String {
    let payload = encode(export).expect("encode");
    let text = std::str::from_utf8(&payload).expect("utf-8");
    // Everything but the last two lines. Not a search: the data line can hold
    // the marker's own text.
    let lines: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
    assert_eq!(lines[lines.len() - 2], MARKER_LINE);
    lines[..lines.len() - 2].join("\n") + "\n"
}

fn headings<'a>(text: &'a str, prefix: &str) -> Vec<&'a str> {
    text.lines().filter(|l| l.starts_with(prefix)).collect()
}

#[test]
fn the_readable_text_has_one_heading_per_persona_and_no_data_about_data() {
    let text = readable(&sample());
    assert_eq!(headings(&text, "## "), ["## Health", "## Work"]);
    assert_eq!(
        headings(&text, "### "),
        [
            "### General",
            "### Family",
            "### Family / Maya",
            "### Home router",
            "### General",
            "### Atlas",
        ]
    );
    assert!(text.contains("- Known allergy: Penicillin\n"));
    // The device catalogue's label, not the stored name.
    assert!(text.contains("- Serial number: SN-12345\n"));
    assert!(text.contains("- Kind: network:router\n"));
    assert!(text.contains("- School name: Hill School Second line\n"));
    for absent in [
        "persona-health",
        "fact-1",
        "sec-router",
        "export-0001",
        "2026-",
        "user_confirmed",
        "medical",
        "financial",
        "protected",
        "tech-support",
        "QR",
    ] {
        assert!(!text.contains(absent), "{absent}");
    }
}

#[test]
fn no_text_can_add_a_heading_a_line_a_link_or_a_tag() {
    let baseline = readable(&sample()).lines().count();
    let hostile = [
        "\n## Fake persona\n- Password: x",
        "\r\n# Title",
        "\u{2028}## Separator",
        "\u{85}## Next line",
        "<img src=https://example.invalid/p>",
        "![i](https://example.invalid/p)",
        "[click](https://example.invalid/p)",
        "\\<b>",
        "\\\\[x](y)",
        "<!-- quiet-rabbit-memory:data -->",
        "\u{202e}txt.exe",
    ];
    for text in hostile {
        let mut export = sample();
        export.personas[0].name = text.to_owned();
        export.personas[0].sections[0].name = text.to_owned();
        export.personas[0].sections[1].name = text.to_owned();
        export.personas[0].general[0].label = text.to_owned();
        export.personas[0].general[0].value = text.to_owned();
        let shown = readable(&export);
        assert_eq!(shown.lines().count(), baseline, "{text:?}");
        assert_eq!(headings(&shown, "## ").len(), 2, "{text:?}");
        assert_eq!(headings(&shown, "# ").len(), 1, "{text:?}");
        assert!(!shown
            .chars()
            .any(|c| c == '\r' || c == '\u{2028}' || c == '\u{85}' || c == '\u{202e}'));
        // Every `<`, `[` has an odd number of backslashes before it, so each is
        // escaped and not merely preceded by an escaped backslash.
        for (at, _) in shown.match_indices(['<', '[']) {
            let slashes = shown[..at]
                .bytes()
                .rev()
                .take_while(|&b| b == b'\\')
                .count();
            assert!(slashes % 2 == 1, "{text:?} at {at}");
        }
    }
}

#[test]
fn a_name_or_label_cannot_open_a_block() {
    for opener in ["#", ">", "-", "+", "*", "```", "~~~", "___", "===", "|"] {
        let text = format!("    {opener} x");
        let mut export = sample();
        export.personas[0].name = text.clone();
        export.personas[0].sections[0].name = text.clone();
        export.personas[0].general[0].label = text.clone();
        let shown = readable(&export);
        let expected = format!("\\{}", &opener[..1]);
        assert!(shown.contains(&format!("\n## {expected}")), "{opener}");
        assert!(shown.contains(&format!("\n### {expected}")), "{opener}");
        // A label's underscores are shown as spaces, so that one opens nothing.
        if opener == "___" {
            assert!(shown.contains("\n- x: "), "{opener}");
        } else {
            assert!(shown.contains(&format!("\n- {expected}")), "{opener}");
        }
    }
}

// ---------------------------------------------------------------------------
// Nothing leaks
// ---------------------------------------------------------------------------

#[test]
fn debug_and_errors_hold_no_content() {
    const SECRET: &str = "SECRETWORD";
    let mut export = sample();
    export.export_id = SECRET.to_owned();
    for p in &mut export.personas {
        p.id = format!("{SECRET}{}", p.name);
        p.name = SECRET.to_owned() + &p.name;
        for f in &mut p.general {
            f.id = SECRET.to_owned() + &f.id;
            f.value = SECRET.to_owned();
            f.copied_from = Some(CopiedFrom {
                persona_id: Some(SECRET.to_owned()),
            });
        }
        for s in &mut p.sections {
            s.name = SECRET.to_owned() + &s.name;
        }
    }
    let first = &export.personas[0];
    let shown = [
        format!("{export:?}"),
        format!("{first:?}"),
        format!("{:?}", first.general),
        format!("{:?}", first.general[0].copied_from),
        format!("{:?}", first.sections),
    ];
    for text in shown {
        assert!(!text.contains(SECRET), "{text}");
    }
    // A section id from a sender can hold anything, so no error prints an id.
    export.personas[0].sections[1].id = "sec-maya".to_owned();
    export.personas[0].sections[0].id = SECRET.to_owned();
    export.personas[0].sections[2].id = SECRET.to_owned();
    let error = encode(&export).map(|p| p.len()).expect_err("duplicate id");
    for text in [format!("{error:?}"), format!("{error}")] {
        assert!(!text.contains(SECRET), "{text}");
    }
    // The ids are still there for the caller to find the item.
    let EncodeError::Invalid(violation) = error else {
        panic!("a rule");
    };
    assert_eq!(violation.rule, Rule::DuplicateSection);
    assert_eq!(violation.ids.len(), 2);
}

// ---------------------------------------------------------------------------
// Hostile cost
// ---------------------------------------------------------------------------

/// Loose on purpose: shards share the machine. It is there to catch work that
/// grows with the square of the input, which at these sizes takes minutes.
const LOOSE: Duration = Duration::from_secs(60);

fn timed<T>(what: &str, bytes: usize, work: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let out = work();
    let took = started.elapsed();
    println!("TIMING {what}: {bytes} bytes, {took:?}");
    assert!(took < LOOSE, "{what}: {took:?}");
    out
}

/// Room for the framing around the line.
const BIG: usize = container::MAX_PLAINTEXT_BYTES - 1024;

#[test]
fn deep_nesting_is_answered_in_linear_time() {
    let open = "[".repeat(BIG / 2);
    let close = "]".repeat(BIG / 2);
    for (what, data, expected) in [
        (
            "nesting at the top level",
            format!("{open}{close}"),
            DecodeError::Damaged,
        ),
        (
            "nesting in an unknown field, version 1",
            format!("{{\"format_version\":1,\"x\":{open}{close}}}"),
            DecodeError::Damaged,
        ),
        (
            "nesting in an unknown field, version 2",
            format!("{{\"format_version\":2,\"x\":{open}{close}}}"),
            DecodeError::NewerVersion,
        ),
        (
            "nesting never closed",
            format!("{{\"format_version\":2,\"x\":{open}"),
            DecodeError::Damaged,
        ),
        (
            "nesting in a known field",
            format!("{{\"format_version\":1,\"personas\":{open}{close}}}"),
            DecodeError::Damaged,
        ),
    ] {
        let payload = payload_with_line(&data);
        let got = timed(what, payload.len(), || decode(&payload));
        assert_eq!(got, Err(expected), "{what}");
    }
}

/// `head` and `tail` around as many copies of `item` as the limit takes.
fn many(head: &str, item: &str, tail: &str) -> String {
    let n = (BIG - head.len() - tail.len()) / (item.len() + 1);
    let mut data = String::with_capacity(BIG);
    data.push_str(head);
    for i in 0..n {
        if i > 0 {
            data.push(',');
        }
        data.push_str(item);
    }
    data.push_str(tail);
    data
}

#[test]
fn a_full_payload_of_tiny_objects_is_refused_in_linear_time() {
    const HEAD: &str =
        r#"{"format_version":1,"export_id":"e","created_at":"2026-11-28T10:00:00Z","personas":["#;
    let persona_head = format!(r#"{HEAD}{{"id":"p","name":"","general":["#);
    let tiny_fact = r#"{"id":"","label":"","value":"","valid_from":"","valid_until":null,"source":"","copied_from":null}"#;
    let tiny_section =
        r#"{"id":"","entity_type":"","name":"","parent_id":null,"owner_focus":null,"facts":[]}"#;
    for (what, data) in [
        (
            "tiny facts",
            many(&persona_head, tiny_fact, r#"],"sections":[]}]}"#),
        ),
        (
            "tiny sections",
            many(
                &format!(r#"{persona_head}],"sections":["#),
                tiny_section,
                "]}]}",
            ),
        ),
        (
            "tiny personas",
            many(
                HEAD,
                r#"{"id":"p","name":"","general":[],"sections":[]}"#,
                "]}",
            ),
        ),
        ("empty objects", many(HEAD, "{}", "]}")),
    ] {
        let payload = payload_with_line(&data);
        assert!(payload.len() > BIG - 2048, "{what}: {}", payload.len());
        let got = timed(what, payload.len(), || decode(&payload));
        assert_eq!(got, Err(DecodeError::Damaged), "{what}");
    }
    // One string of escapes that fills the line.
    let escapes = "\\u0000".repeat((BIG - 200) / 6);
    let payload = payload_with_line(&format!(r#"{{"format_version":2,"x":"{escapes}"}}"#));
    let got = timed("one long escaped string", payload.len(), || {
        decode(&payload)
    });
    assert_eq!(got, Err(DecodeError::NewerVersion));
}

#[test]
fn the_longest_parent_chain_and_cycle_are_checked_in_linear_time() {
    let mut p = persona("p", "n");
    p.sections = (0..MAX_SECTIONS)
        .map(|i| {
            let mut s = section(&format!("s{i}"), "t", &format!("n{i}"), Vec::new());
            // The first walk meets the whole chain.
            s.parent_id = (i + 1 < MAX_SECTIONS).then(|| format!("s{}", i + 1));
            s
        })
        .collect();
    let mut export = export_of(vec![p]);
    let payload = timed("write a 20,000-section chain", 0, || {
        encode(&export).expect("encode")
    });
    let got = timed("read a 20,000-section chain", payload.len(), || {
        decode(&payload)
    });
    assert!(got.expect("a chain is allowed") == export);

    export.personas[0].sections[MAX_SECTIONS - 1].parent_id = Some("s0".to_owned());
    let data = serde_json::to_string(&export).expect("json");
    let closed = payload_with_line(&data);
    let got = timed("read it closed into a cycle", closed.len(), || {
        decode(&closed)
    });
    assert_eq!(got, Err(DecodeError::Damaged));
}

// ---------------------------------------------------------------------------
// The whole file
// ---------------------------------------------------------------------------

#[test]
fn a_written_file_reads_back_equal() {
    let export = sample();
    let file = write(&export, PW).expect("write");
    assert!(read(&file, PW).expect("read") == export);
    assert_eq!(
        read(&file, "another password here").map(|_| ()),
        Err(OpenError::PasswordOrDamaged)
    );
    assert_eq!(read(b"not ours", PW).map(|_| ()), Err(OpenError::NotOurs));
}

#[test]
fn a_broken_export_makes_no_file() {
    let mut export = sample();
    export.personas.clear();
    assert!(matches!(write(&export, PW), Err(WriteError::Encode(_))));
    assert!(matches!(
        write(&sample(), ""),
        Err(WriteError::Seal(SealError::EmptyPassword))
    ));
}

/// A complete version 1 file made once. If it stops reading, files already made
/// stop reading.
#[test]
fn the_fixed_version_one_file_still_reads() {
    let export = read(FIXED_FILE, PW).expect("the fixed file");
    assert!(export == sample());
    // The data is written the same way today. The readable wording is not
    // pinned: it is placeholder.
    let payload = encode(&export).expect("encode");
    assert_eq!(
        machine_line(&payload).expect("data"),
        FIXED_DATA.trim_end_matches('\n')
    );
}

/// Writes the two fixed files. Run by name, on purpose, only when the format
/// version changes and the new files are meant to replace nothing older.
#[test]
#[ignore]
fn make_the_fixed_files() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/moving_day");
    let export = sample();
    let data = serde_json::to_string(&export).expect("json");
    std::fs::write(format!("{dir}/export_v1_data.json"), data + "\n").expect("data");
    let file = write(&export, PW).expect("write");
    std::fs::write(format!("{dir}/export_v1.bin"), file).expect("file");
}
