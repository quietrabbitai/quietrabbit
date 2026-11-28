//! What is inside a Moving Day file (items.id=966 unit 2; decisions.id=971,
//! 972, 973): readable text for a person, then the machine section, which is the
//! only part the app reads and is authoritative.
//!
//! LAYOUT: UTF-8, LF line ends. The readable text, then [`MARKER_LINE`], then
//! ONE line of JSON, then a final LF. [`decode`] reads only the last two lines.
//! It never searches the text and never parses the readable part, so nothing in
//! a value or an edited sentence can forge or replace the data.
//!
//! VERSION: the JSON's top-level `format_version`, which is inside the
//! encryption, GOVERNS (the container's preamble is an unauthenticated copy). It
//! is read first, on its own: a higher number is "newer" whatever else the line
//! holds. FROZEN for every later version: the two-line framing, the marker, and
//! a top-level integer `format_version`. Version 1 is strict: an unknown or
//! repeated field is damage, so any change to the format raises the number.
//!
//! THE RULES. Writer and reader run the same checks ([`check`]), so the app
//! cannot write a file it cannot read. No rule is tighter than what the store
//! guarantees, because the export must carry whatever the app holds:
//! - Free text (names, entity types, labels, values, sources, `valid_from`) is
//!   any string, with no length limit of its own and no banned character.
//!   Control and direction characters stay exact here. WHOEVER SHOWS A FILE'S
//!   TEXT MUST NEUTRALISE THEM (import, items.id=974 and 975).
//! - Section and fact ids are any string, as in the store: persona share and
//!   persona sync copy the sender's ids without a check. NEVER use one as a path
//!   or print one.
//! - Persona ids (the block's, and `copied_from`) and the export id are 1 to 128
//!   of `A-Z a-z 0-9 _ -`: every writer of a Persona id here makes a UUID.
//!
//! Pure: no database, no file, no command. What goes into an [`Export`] is the
//! caller's business (items.id=971).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::marker::PhantomData;

use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use zeroize::Zeroizing;

use super::container::{self, OpenError, SealError};
use super::render;
use crate::persistence::entity_store::valid_owner_focus;
use crate::persistence::owned_entity_store::SUBJECT_ENTITY_TYPE;

/// The version this build writes and reads.
pub const FORMAT_VERSION: u64 = 1;

/// The line before the machine section. Frozen. Not wording.
pub const MARKER_LINE: &str = "<!-- quiet-rabbit-memory:data -->";

const MAX_ID_CHARS: usize = 128;

// Far above real use. They bound the work a file can ask for.
const MAX_PERSONAS: usize = 1_000;
const MAX_SECTIONS: usize = 20_000;
const MAX_FACTS: usize = 100_000;

// ---------------------------------------------------------------------------
// The model, which is also the machine section's shape
// ---------------------------------------------------------------------------
//
// Debug is written by hand for every type that holds content: it prints counts,
// so no name, label, value or id can reach a log by way of {:?}.

/// A whole file.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Export {
    pub format_version: u64,
    pub export_id: String,
    /// RFC 3339.
    pub created_at: String,
    #[serde(deserialize_with = "objects")]
    pub personas: Vec<PersonaBlock>,
}

/// One Persona's block.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaBlock {
    pub id: String,
    pub name: String,
    /// None when the file does not say: the user then chooses, and there is no
    /// silent default (decisions.id=662 addendum 4). Any other word reads as
    /// None.
    #[serde(
        rename = "type",
        default,
        deserialize_with = "persona_type_word",
        skip_serializing_if = "Option::is_none"
    )]
    pub persona_type: Option<PersonaType>,
    /// The facts that belong to no section.
    #[serde(deserialize_with = "objects")]
    pub general: Vec<Fact>,
    #[serde(deserialize_with = "objects")]
    pub sections: Vec<Section>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonaType {
    Standard,
    Protected,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub id: String,
    pub entity_type: String,
    pub name: String,
    /// A section of the same Persona block, or none. The key is required.
    #[serde(deserialize_with = "present")]
    pub parent_id: Option<String>,
    /// The Focus that owns the entity (J4): a device is never an ordinary
    /// section. The key is required.
    #[serde(deserialize_with = "present")]
    pub owner_focus: Option<String>,
    #[serde(deserialize_with = "objects")]
    pub facts: Vec<Fact>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fact {
    pub id: String,
    pub label: String,
    pub value: String,
    pub valid_from: String,
    /// Present and null: only active facts are exported (J5).
    pub valid_until: StillActive,
    pub source: String,
    /// A hint. None when absent or not one of the four, which import turns into
    /// Personal (J8). No sensitivity rule is applied here.
    #[serde(
        default,
        deserialize_with = "sensitivity_word",
        skip_serializing_if = "Option::is_none"
    )]
    pub sensitivity: Option<Sensitivity>,
    /// Set when the fact was copied from another Persona (J3). The key is
    /// required. Import may only ever be stricter because of it.
    #[serde(deserialize_with = "present_object")]
    pub copied_from: Option<CopiedFrom>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Sensitivity {
    General,
    Personal,
    Medical,
    Financial,
}

/// The `valid_until` of an active fact: `null`, and nothing else.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StillActive;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopiedFrom {
    /// The Persona it came from, when known. The key is required.
    #[serde(deserialize_with = "present")]
    pub persona_id: Option<String>,
}

impl CopiedFrom {
    /// The J3 rule, over one entity_facts row held by the Persona
    /// `holding_persona`: marked when the row is a cross-Persona export, or its
    /// source Persona is missing or is another one. The origin is named when the
    /// row has one, else the differing source. A copy made by persona share or
    /// sync is written with the recipient's own id, so it is not marked.
    pub fn of(
        holding_persona: &str,
        source_persona_id: Option<&str>,
        cross_persona_export: bool,
        origin_persona_id: Option<&str>,
    ) -> Option<CopiedFrom> {
        if !cross_persona_export && source_persona_id == Some(holding_persona) {
            return None;
        }
        let persona_id = origin_persona_id
            .or(source_persona_id.filter(|&s| s != holding_persona))
            .map(str::to_owned);
        Some(CopiedFrom { persona_id })
    }
}

impl fmt::Debug for Export {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Export({} personas)", self.personas.len())
    }
}

impl fmt::Debug for PersonaBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PersonaBlock({} general facts, {} sections)",
            self.general.len(),
            self.sections.len()
        )
    }
}

impl fmt::Debug for Section {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Section({} facts)", self.facts.len())
    }
}

impl fmt::Debug for Fact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Fact(..)")
    }
}

impl fmt::Debug for CopiedFrom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CopiedFrom(..)")
    }
}

// ---------------------------------------------------------------------------
// Reading helpers
// ---------------------------------------------------------------------------

/// A value that must be written as a JSON object. serde would also read a
/// struct from an array of its fields in order, which names no field and so
/// escapes the strict rules.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }
        d.deserialize_map(ObjectVisitor(PhantomData))
    }
}

/// An array of objects.
fn objects<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Vec<T>, D::Error> {
    struct Objects<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Objects<T> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an array of objects")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(Object(item)) = seq.next_element::<Object<T>>()? {
                out.push(item);
            }
            Ok(out)
        }
    }
    d.deserialize_seq(Objects(PhantomData))
}

/// A key that must be there, holding a value or null. (Naming a function here is
/// what makes serde refuse a missing key.)
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

fn present_object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Ok(Option::<Object<T>>::deserialize(d)?.map(|Object(v)| v))
}

fn persona_type_word<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PersonaType>, D::Error> {
    Ok(match Option::<String>::deserialize(d)?.as_deref() {
        Some("standard") => Some(PersonaType::Standard),
        Some("protected") => Some(PersonaType::Protected),
        _ => None,
    })
}

fn sensitivity_word<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Sensitivity>, D::Error> {
    Ok(match Option::<String>::deserialize(d)?.as_deref() {
        Some("general") => Some(Sensitivity::General),
        Some("personal") => Some(Sensitivity::Personal),
        Some("medical") => Some(Sensitivity::Medical),
        Some("financial") => Some(Sensitivity::Financial),
        _ => None,
    })
}

impl Serialize for StillActive {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_unit()
    }
}

impl<'de> Deserialize<'de> for StillActive {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        <()>::deserialize(d).map(|()| StillActive)
    }
}

// ---------------------------------------------------------------------------
// The rules
// ---------------------------------------------------------------------------

/// Which rule an [`Export`] breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    FormatVersion,
    ExportId,
    CreatedAt,
    PersonaCount,
    SectionCount,
    FactCount,
    PersonaId,
    DuplicatePersona,
    CopiedFromId,
    DuplicateSection,
    DuplicateFact,
    DuplicateLabel,
    OwnerFocus,
    UnownedDevice,
    OwnedWithParent,
    UnknownParent,
    ParentCycle,
}

/// A broken rule, with the ids that say where: the Persona, then the section,
/// then the fact, as far as they apply. Never a name, label or value. The ids
/// are for the caller to find the item; section and fact ids can be any text
/// (see the module note), so neither Debug nor Display prints them.
#[derive(Clone, PartialEq, Eq, Error)]
#[error("the export breaks the rule {rule:?}")]
pub struct Violation {
    pub rule: Rule,
    pub ids: Vec<String>,
}

impl fmt::Debug for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Violation({:?}, {} ids)", self.rule, self.ids.len())
    }
}

fn broken(rule: Rule, ids: &[&str]) -> Violation {
    Violation {
        rule,
        ids: ids.iter().map(|&s| s.to_owned()).collect(),
    }
}

/// The rule for a Persona id and an export id: 1 to 128 of `A-Z a-z 0-9 _ -`.
/// Shared with the stores of keys_007.sql.
pub(crate) fn narrow_id(id: &str) -> bool {
    (1..=MAX_ID_CHARS).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Every rule, for writer and reader alike. The work grows linearly with the
/// size of the export.
pub fn check(export: &Export) -> Result<(), Violation> {
    if export.format_version != FORMAT_VERSION {
        return Err(broken(Rule::FormatVersion, &[]));
    }
    if !narrow_id(&export.export_id) {
        return Err(broken(Rule::ExportId, &[]));
    }
    if chrono::DateTime::parse_from_rfc3339(&export.created_at).is_err() {
        return Err(broken(Rule::CreatedAt, &[]));
    }
    if !(1..=MAX_PERSONAS).contains(&export.personas.len()) {
        return Err(broken(Rule::PersonaCount, &[]));
    }
    let sections: usize = export.personas.iter().map(|p| p.sections.len()).sum();
    if sections > MAX_SECTIONS {
        return Err(broken(Rule::SectionCount, &[]));
    }
    let facts: usize = export
        .personas
        .iter()
        .map(|p| p.general.len() + p.sections.iter().map(|s| s.facts.len()).sum::<usize>())
        .sum();
    if facts > MAX_FACTS {
        return Err(broken(Rule::FactCount, &[]));
    }
    let mut personas = HashSet::new();
    for persona in &export.personas {
        if !narrow_id(&persona.id) {
            return Err(broken(Rule::PersonaId, &[&persona.id]));
        }
        if !personas.insert(persona.id.as_str()) {
            return Err(broken(Rule::DuplicatePersona, &[&persona.id]));
        }
        check_persona(persona)?;
    }
    Ok(())
}

/// Section ids and fact ids are unique within ONE Persona: a sync copy can hold
/// the same ids in another.
fn check_persona(persona: &PersonaBlock) -> Result<(), Violation> {
    let p = persona.id.as_str();
    let mut section_at: HashMap<&str, usize> = HashMap::new();
    for (i, section) in persona.sections.iter().enumerate() {
        let s = section.id.as_str();
        if section_at.insert(s, i).is_some() {
            return Err(broken(Rule::DuplicateSection, &[p, s]));
        }
        match &section.owner_focus {
            Some(owner) if !valid_owner_focus(owner) => {
                return Err(broken(Rule::OwnerFocus, &[p, s]));
            }
            Some(_) if section.parent_id.is_some() => {
                return Err(broken(Rule::OwnedWithParent, &[p, s]));
            }
            None if section.entity_type == SUBJECT_ENTITY_TYPE => {
                return Err(broken(Rule::UnownedDevice, &[p, s]));
            }
            _ => {}
        }
    }

    let mut parents = Vec::with_capacity(persona.sections.len());
    for section in &persona.sections {
        parents.push(match &section.parent_id {
            None => None,
            Some(parent) => Some(
                *section_at
                    .get(parent.as_str())
                    .ok_or_else(|| broken(Rule::UnknownParent, &[p, &section.id]))?,
            ),
        });
    }
    if let Some(i) = first_in_a_cycle(&parents) {
        return Err(broken(Rule::ParentCycle, &[p, &persona.sections[i].id]));
    }

    let mut fact_ids = HashSet::new();
    let groups = std::iter::once((None, &persona.general)).chain(
        persona
            .sections
            .iter()
            .map(|s| (Some(s.id.as_str()), &s.facts)),
    );
    for (section, facts) in groups {
        // The store keeps one active fact for a label in a section.
        let mut labels = HashSet::new();
        for fact in facts {
            let mut at = vec![p];
            at.extend(section);
            at.push(&fact.id);
            if !fact_ids.insert(fact.id.as_str()) {
                return Err(broken(Rule::DuplicateFact, &at));
            }
            if !labels.insert(fact.label.as_str()) {
                return Err(broken(Rule::DuplicateLabel, &at));
            }
            if let Some(CopiedFrom {
                persona_id: Some(id),
            }) = &fact.copied_from
            {
                if !narrow_id(id) {
                    return Err(broken(Rule::CopiedFromId, &at));
                }
            }
        }
    }
    Ok(())
}

/// Where a chain of parents returns to itself, if one does. Each node is walked
/// once, with no recursion, however long the chains.
fn first_in_a_cycle(parents: &[Option<usize>]) -> Option<usize> {
    #[derive(Clone, Copy, PartialEq)]
    enum Seen {
        No,
        OnThisWalk,
        Done,
    }
    let mut seen = vec![Seen::No; parents.len()];
    let mut walk = Vec::new();
    for start in 0..parents.len() {
        let mut next = Some(start);
        while let Some(i) = next {
            match seen[i] {
                Seen::Done => break,
                Seen::OnThisWalk => return Some(i),
                Seen::No => {
                    seen[i] = Seen::OnThisWalk;
                    walk.push(i);
                    next = parents[i];
                }
            }
        }
        for i in walk.drain(..) {
            seen[i] = Seen::Done;
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Encode and decode
// ---------------------------------------------------------------------------

/// Why no payload was made.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EncodeError {
    #[error("there is too much to put in one file")]
    TooLarge,
    #[error(transparent)]
    Invalid(#[from] Violation),
    #[error("the export could not be written out")]
    Failed,
}

/// Why a payload was not read. Neither variant carries anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum DecodeError {
    #[error("the file was made by a newer version")]
    NewerVersion,
    #[error("the file is damaged")]
    Damaged,
}

/// Why no file was made.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WriteError {
    #[error(transparent)]
    Encode(#[from] EncodeError),
    #[error(transparent)]
    Seal(#[from] SealError),
}

/// The payload of `export`: readable text, marker, machine line.
pub fn encode(export: &Export) -> Result<Zeroizing<Vec<u8>>, EncodeError> {
    check(export)?;
    let data = Zeroizing::new(serde_json::to_string(export).map_err(|_| EncodeError::Failed)?);
    if data.len() > container::MAX_PLAINTEXT_BYTES {
        return Err(EncodeError::TooLarge);
    }
    let text = Zeroizing::new(render::readable_text(export));
    let parts = [&text, "\n", MARKER_LINE, "\n", &data, "\n"];
    let len = parts.iter().map(|p| p.len()).sum();
    if len > container::MAX_PLAINTEXT_BYTES {
        return Err(EncodeError::TooLarge);
    }
    let mut payload = Zeroizing::new(Vec::with_capacity(len));
    for part in parts {
        payload.extend_from_slice(part.as_bytes());
    }
    Ok(payload)
}

/// Read a payload. Only its last two lines are looked at.
pub fn decode(payload: &[u8]) -> Result<Export, DecodeError> {
    /// The one thing every version has.
    #[derive(Deserialize)]
    struct Version {
        format_version: u64,
    }

    if payload.len() > container::MAX_PLAINTEXT_BYTES {
        return Err(DecodeError::Damaged);
    }
    let data = machine_line(payload).ok_or(DecodeError::Damaged)?;
    let Object(version) =
        serde_json::from_str::<Object<Version>>(data).map_err(|_| DecodeError::Damaged)?;
    if version.format_version > FORMAT_VERSION {
        return Err(DecodeError::NewerVersion);
    }
    let Object(export) =
        serde_json::from_str::<Object<Export>>(data).map_err(|_| DecodeError::Damaged)?;
    check(&export).map_err(|_| DecodeError::Damaged)?;
    Ok(export)
}

/// The last line, when the line before it is the marker and the payload ends in a
/// line feed.
fn machine_line(payload: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(payload).ok()?;
    let (before, data) = text.strip_suffix('\n')?.rsplit_once('\n')?;
    let marker = before.rsplit('\n').next()?;
    (marker == MARKER_LINE).then_some(data)
}

/// A complete file. Costly (see [`container::seal`]): use the blocking pool.
pub fn write(export: &Export, password: &str) -> Result<Vec<u8>, WriteError> {
    let payload = encode(export)?;
    Ok(container::seal(&payload, password)?)
}

/// Open and read a complete file, with the four states of the password screen: a
/// payload that is damaged reads as the one "password or damaged" answer.
/// Costly (see [`container::open`]): use the blocking pool.
pub fn read(file: &[u8], password: &str) -> Result<Export, OpenError> {
    from_payload(&container::open(file, password)?)
}

fn from_payload(payload: &[u8]) -> Result<Export, OpenError> {
    decode(payload).map_err(|e| match e {
        DecodeError::NewerVersion => OpenError::NewerVersion,
        DecodeError::Damaged => OpenError::PasswordOrDamaged,
    })
}

#[cfg(test)]
#[path = "payload_tests.rs"]
mod tests;
