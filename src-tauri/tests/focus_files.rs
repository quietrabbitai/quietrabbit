//! items.id=674 (audit J14): the brief lint for the shipped Focus files.
//!
//! A Focus's `brief:` block is documentation: the loader parses and discards it
//! (conductor/lifecycle.rs, decisions.id=369, D6-343), so a constraint written
//! only there reaches no model. This test keeps the documentation honest: every
//! `brief.constraints` entry must appear, after normalising case, whitespace and
//! punctuation, in at least one step's `prompt_template` of the same file, or be
//! listed under `brief.inert_ok` with a non-empty reason. A file without a brief
//! block passes. The loader's discarding of the block is unchanged; that it
//! accepts the new `inert_ok` key is pinned by the focus-parse golden snapshots
//! (lifecycle.rs, every shipped file must still parse to the same definition).

use std::path::{Path, PathBuf};

fn focus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../app/core_artifacts/focuses")
}

/// Lower case, every character that is not a letter or a digit becomes a space,
/// runs of spaces become one, trimmed.
fn normalise(s: &str) -> String {
    let mapped: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_lowercase().next().unwrap_or(c)
            } else {
                ' '
            }
        })
        .collect();
    mapped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `needle` (normalised) is a whole-word run inside `hay` (normalised).
fn contains_words(hay: &str, needle: &str) -> bool {
    !needle.is_empty() && format!(" {hay} ").contains(&format!(" {needle} "))
}

fn core_piece() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("block_data/instruction_pieces.json");
    let data: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let core = data["pieces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "core")
        .expect("the core piece");
    core["text"].as_str().unwrap().to_owned()
}

/// The lint itself: every problem in one Focus file's text, empty when it passes.
fn lint(name: &str, text: &str) -> Vec<String> {
    let doc: serde_json::Value = match serde_saphyr::from_str(text) {
        Ok(v) => v,
        Err(e) => return vec![format!("{name}: not YAML: {e}")],
    };
    let Some(brief) = doc.get("brief").filter(|b| !b.is_null()) else {
        return Vec::new();
    };
    let mut problems = Vec::new();
    let mut prompts: Vec<String> = match doc.get("steps") {
        Some(serde_json::Value::Object(steps)) => steps
            .values()
            .filter_map(|s| s.get("prompt_template").and_then(|p| p.as_str()))
            .map(normalise)
            .collect(),
        Some(serde_json::Value::Array(steps)) => steps
            .iter()
            .filter_map(|s| s.get("prompt_template").and_then(|p| p.as_str()))
            .map(normalise)
            .collect(),
        _ => Vec::new(),
    };
    // items.id=1078: a template that names {instruction_pieces} is also sent the core
    // piece, always. The other pieces are conditional, so they carry no constraint.
    if text.contains("{instruction_pieces}") {
        prompts.push(normalise(&core_piece()));
    }
    let constraints: Vec<String> = match brief.get("constraints") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|c| match c.as_str() {
                Some(s) => s.to_owned(),
                None => {
                    problems.push(format!("{name}: a constraint that is not text: {c}"));
                    String::new()
                }
            })
            .collect(),
        Some(other) => {
            problems.push(format!("{name}: brief.constraints is not a list: {other}"));
            Vec::new()
        }
    };
    let mut inert: Vec<(String, String)> = Vec::new();
    match brief.get("inert_ok") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                let constraint = item.get("constraint").and_then(|c| c.as_str());
                let reason = item.get("reason").and_then(|r| r.as_str()).unwrap_or("");
                match constraint {
                    Some(c) => inert.push((normalise(c), reason.trim().to_owned())),
                    None => problems.push(format!("{name}: an inert_ok entry names no constraint")),
                }
            }
        }
        Some(other) => problems.push(format!("{name}: brief.inert_ok is not a list: {other}")),
    }
    for c in constraints.iter().filter(|c| !c.is_empty()) {
        let n = normalise(c);
        let carried = prompts.iter().any(|p| contains_words(p, &n));
        let listed = inert.iter().find(|(i, _)| *i == n);
        match (carried, listed) {
            (true, None) => {}
            (true, Some(_)) => problems.push(format!(
                "{name}: \"{c}\" is listed inert_ok but a step prompt carries it: remove it from inert_ok"
            )),
            (false, None) => problems.push(format!(
                "{name}: \"{c}\" is in no step prompt: say it in a prompt, use the prompt's \
                 words, or list it under brief.inert_ok with a reason"
            )),
            (false, Some((_, reason))) if reason.is_empty() => problems.push(format!(
                "{name}: the inert_ok entry for \"{c}\" has no reason"
            )),
            (false, Some(_)) => {}
        }
    }
    let names: Vec<String> = constraints.iter().map(|c| normalise(c)).collect();
    for (i, _) in &inert {
        if !names.contains(i) {
            problems.push(format!(
                "{name}: inert_ok names \"{i}\", which is not one of the constraints"
            ));
        }
    }
    problems
}

fn shipped() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = std::fs::read_dir(focus_dir())
        .expect("the shipped Focus directory")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "focus"))
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(&p).unwrap(),
            )
        })
        .collect();
    out.sort();
    out
}

#[test]
fn every_shipped_brief_constraint_is_carried_by_a_prompt_or_listed_inert_ok() {
    let files = shipped();
    assert!(files.len() >= 5, "found only {} Focus files", files.len());
    let problems: Vec<String> = files.iter().flat_map(|(n, t)| lint(n, t)).collect();
    assert!(problems.is_empty(), "{problems:#?}");
}

/// The audit's gap (J14): research-and-buy said "do not fabricate" only in its
/// brief. With the sentence taken out of the prompts the lint fails.
#[test]
fn research_and_buy_without_its_fabricate_sentence_fails() {
    let text = std::fs::read_to_string(focus_dir().join("research-and-buy.focus")).unwrap();
    let sentence = "Do not fabricate";
    assert!(text.contains(sentence));
    // Keep the brief entry, remove the prompt sentences (they wrap onto two lines
    // in one prompt, so the whole sentence is removed line by line).
    let brief_end = text.find("\nsteps:").expect("a steps block");
    let (brief, steps) = text.split_at(brief_end);
    let steps = steps
        .replace(
            "      Do not fabricate product specifications or prices.\n",
            "",
        )
        .replace(
            " Do not fabricate\n      product specifications or prices.\n",
            "\n",
        );
    assert!(!steps.contains(sentence), "the prompts still carry it");
    let problems = lint(
        "research-and-buy.focus (edited)",
        &format!("{brief}{steps}"),
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("Do not fabricate product specifications")),
        "{problems:#?}"
    );
}

#[test]
fn an_inert_ok_entry_without_a_reason_fails() {
    let text = "\
id: x
brief:
  constraints:
    - Never mention the weather
  inert_ok:
    - constraint: Never mention the weather
      reason: \"\"
steps:
  a:
    prompt_template: Say hello.
";
    let problems = lint("fixture", text);
    assert!(
        problems.iter().any(|p| p.contains("has no reason")),
        "{problems:#?}"
    );
    let with_reason = text.replace("reason: \"\"", "reason: a scope note");
    assert!(lint("fixture", &with_reason).is_empty());
}

#[test]
fn a_file_without_a_brief_passes_and_an_uncovered_constraint_fails() {
    assert!(lint(
        "no-brief",
        "id: x\nsteps:\n  a:\n    prompt_template: Hi.\n"
    )
    .is_empty());
    let uncovered = "\
id: x
brief:
  constraints:
    - Keep it short
steps:
  a:
    prompt_template: Write a long essay.
";
    assert_eq!(lint("fixture", uncovered).len(), 1);
}

/// items.id=1078: the core piece counts for a template that names the token, and only
/// for one; a constraint it does not say still fails.
#[test]
fn the_core_piece_carries_constraints_of_a_template_that_names_the_pieces() {
    let text = "\
id: x
brief:
  constraints:
    - keep to what was asked
    - Never mention the weather
steps:
  a:
    prompt_template: \"{instruction_pieces} Reply.\"
";
    let problems = lint("fixture", text);
    assert_eq!(problems.len(), 1, "{problems:#?}");
    assert!(problems[0].contains("Never mention the weather"));
    assert_eq!(
        lint("fixture", &text.replace("{instruction_pieces} ", "")).len(),
        2
    );
}

/// Case, whitespace, line wrapping and punctuation do not matter; a fragment of a
/// word does not count as the word.
#[test]
fn the_comparison_ignores_case_spacing_and_punctuation_but_not_words() {
    let prompt = normalise("Be direct.  Do NOT add\n  unnecessary preamble!");
    assert!(contains_words(
        &prompt,
        &normalise("do not add unnecessary preamble")
    ));
    assert!(contains_words(&prompt, &normalise("Be direct")));
    assert!(!contains_words(&prompt, &normalise("not ad")));
    assert!(!contains_words(&prompt, ""));
    assert_eq!(normalise("market-rate — data"), "market rate data");
}

/// A stale inert_ok entry (a prompt now carries the constraint) or one naming no
/// constraint fails, so the list cannot hide drift.
#[test]
fn a_stale_or_unknown_inert_ok_entry_fails() {
    let text = "\
id: x
brief:
  constraints:
    - Say hello
  inert_ok:
    - constraint: Say hello
      reason: once was not in the prompt
    - constraint: Something else
      reason: not a constraint here
steps:
  a:
    prompt_template: Say hello.
";
    let problems = lint("fixture", text);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("remove it from inert_ok")),
        "{problems:#?}"
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("not one of the constraints")),
        "{problems:#?}"
    );
}

/// The scopes the loader accepts (conductor::tokens::FieldRequirement::from_str).
const FIELD_SCOPES: [&str; 3] = ["recommended", "optional", "not_needed"];

/// Every problem with one Focus file's field_requirements, empty when it passes.
/// items.id=674 rider G2-5: the loader drops an entry whose scope does not parse
/// (conductor/lifecycle.rs, the field_requirements filter_map on both load paths),
/// so a misspelt scope would silently change what a step asks for. This guards the
/// shipped files only; the loader itself is unchanged here.
fn scope_problems(name: &str, text: &str) -> Vec<String> {
    let doc: serde_json::Value = match serde_saphyr::from_str(text) {
        Ok(v) => v,
        Err(e) => return vec![format!("{name}: not YAML: {e}")],
    };
    let steps: Vec<(String, &serde_json::Value)> = match doc.get("steps") {
        Some(serde_json::Value::Object(steps)) => {
            steps.iter().map(|(k, v)| (k.clone(), v)).collect()
        }
        Some(serde_json::Value::Array(steps)) => steps
            .iter()
            .enumerate()
            .map(|(i, v)| (format!("#{i}"), v))
            .collect(),
        _ => Vec::new(),
    };
    let mut problems = Vec::new();
    for (step, value) in steps {
        let Some(list) = value.get("field_requirements") else {
            continue;
        };
        let Some(items) = list.as_array() else {
            problems.push(format!(
                "{name} step {step}: field_requirements is not a list"
            ));
            continue;
        };
        for item in items {
            let field = item.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let scope = item.get("scope").and_then(|s| s.as_str()).unwrap_or("");
            if field.is_empty() {
                problems.push(format!(
                    "{name} step {step}: a field requirement with no name"
                ));
            }
            if !FIELD_SCOPES.contains(&scope) {
                problems.push(format!(
                    "{name} step {step}: field '{field}' has scope '{scope}', which the loader \
                     drops without a word (must be recommended, optional or not_needed)"
                ));
            }
        }
    }
    problems
}

#[test]
fn every_shipped_field_requirement_scope_is_one_the_loader_keeps() {
    let problems: Vec<String> = shipped()
        .iter()
        .flat_map(|(n, t)| scope_problems(n, t))
        .collect();
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn a_misspelt_or_missing_scope_fails() {
    let text = "\
id: x
steps:
  a:
    prompt_template: Hi.
    field_requirements:
      - name: location_city
        scope: recomended
      - name: job_title
  b:
    prompt_template: Hi.
    field_requirements:
      - name: employer
        scope: not_needed
";
    let problems = scope_problems("fixture", text);
    assert_eq!(problems.len(), 2, "{problems:#?}");
    assert!(problems.iter().any(|p| p.contains("'recomended'")));
    assert!(problems.iter().any(|p| p.contains("'job_title'")));
}
