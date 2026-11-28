//! The readable part of the payload: for a person who opens the file without the
//! app, who can copy one Persona's block (decisions.id=662 addendum 2). The app
//! NEVER reads it. No ids, dates, sources or sensitivity words.
//!
//! NEUTRALISED HERE ONLY (the machine section stays exact): every piece of text
//! goes on one line, so none can start a heading or a made-up Persona block;
//! `<`, `[` and the backslash are escaped, so a Markdown viewer finds no HTML,
//! link or image to follow (a shared fact could otherwise make it fetch an
//! address); and a name or label cannot open a Markdown block.

use std::collections::HashMap;

use super::payload::{Export, Fact, Section};
use crate::conductor::device_fields;
use crate::persistence::owned_entity_store::SUBJECT_ENTITY_TYPE;

/// EVERY FIXED WORD OF THE READABLE TEXT, in this one place. PLACEHOLDER
/// English: Chat-BRAND words it (items.id=977, decisions.id=973) before the
/// export ships. Changing it does not change the format.
mod wording {
    /// The first line.
    pub const TITLE: &str = "# Quiet Rabbit memory export";
    /// One per Persona, before its name.
    pub const PERSONA_HEADING: &str = "## ";
    /// One per section, before its name.
    pub const SECTION_HEADING: &str = "### ";
    /// The facts that belong to no section.
    pub const GENERAL: &str = "General";
    /// Between a parent section's name and a child's.
    pub const PARENT_SEPARATOR: &str = " / ";
}

/// The readable text, ending in a line feed.
pub(super) fn readable_text(export: &Export) -> String {
    let mut out = String::new();
    push_line(&mut out, &[wording::TITLE]);
    for persona in &export.personas {
        push_line(&mut out, &[]);
        push_line(
            &mut out,
            &[wording::PERSONA_HEADING, &start_of_block(&persona.name)],
        );
        if !persona.general.is_empty() {
            push_line(&mut out, &[]);
            push_line(&mut out, &[wording::SECTION_HEADING, wording::GENERAL]);
            push_facts(&mut out, &persona.general, false);
        }
        let names: HashMap<&str, &str> = persona
            .sections
            .iter()
            .map(|s| (s.id.as_str(), s.name.as_str()))
            .collect();
        for section in &persona.sections {
            push_line(&mut out, &[]);
            push_section_heading(&mut out, section, &names);
            push_facts(
                &mut out,
                &section.facts,
                section.entity_type == SUBJECT_ENTITY_TYPE,
            );
        }
    }
    out
}

fn push_line(out: &mut String, parts: &[&str]) {
    for part in parts {
        out.push_str(part);
    }
    out.push('\n');
}

fn push_section_heading(out: &mut String, section: &Section, names: &HashMap<&str, &str>) {
    let name = start_of_block(&section.name);
    match section.parent_id.as_deref().and_then(|id| names.get(id)) {
        Some(parent) => push_line(
            out,
            &[
                wording::SECTION_HEADING,
                &start_of_block(parent),
                wording::PARENT_SEPARATOR,
                &inline(&section.name),
            ],
        ),
        None => push_line(out, &[wording::SECTION_HEADING, &name]),
    }
}

fn push_facts(out: &mut String, facts: &[Fact], device: bool) {
    for fact in facts {
        let label = start_of_block(&shown_label(&fact.label, device));
        push_line(out, &["- ", &label, ": ", &inline(&fact.value)]);
    }
}

/// A device field's label from the catalogue; otherwise the stored name with
/// spaces for underscores and a first capital, as My Facts shows it.
fn shown_label(label: &str, device: bool) -> String {
    if device {
        let known = device_fields::registry().ok().and_then(|c| c.field(label));
        if let Some(field) = known {
            return field.label.clone();
        }
    }
    let spaced = label.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => spaced,
    }
}

/// Line breaks, control characters and the characters that change the direction
/// of text.
fn is_layout_character(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{2028}'
                | '\u{2029}'
                | '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if is_layout_character(c) { ' ' } else { c })
        .collect()
}

/// The backslash first among them: left alone, one in the text would undo the
/// escape that follows it.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '<' | '[') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Text in the middle of a line.
fn inline(text: &str) -> String {
    escape(&one_line(text))
}

/// Text that starts a heading or a list item: no leading space (which can make a
/// code block) and no leading character that opens a block.
fn start_of_block(text: &str) -> String {
    let flat = one_line(text);
    let trimmed = flat.trim_start();
    let opens_a_block = trimmed.starts_with(['#', '>', '-', '+', '*', '`', '~', '_', '=', '|']);
    let escaped = escape(trimmed);
    if opens_a_block {
        format!("\\{escaped}")
    } else {
        escaped
    }
}
