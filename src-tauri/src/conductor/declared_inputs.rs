// src-tauri/src/conductor/declared_inputs.rs
//
// items.id=879 (decisions.id=937 points 1 and 5, decisions.id=938): the LOAD
// lint for declared inputs. Every EXTERNAL step (routing_tier not LocalOnly)
// lists the variables and tokens its prompt template may name, in its
// `declared_inputs` field (the .focus YAML step and the database customization
// JSON use the same name). The default is NONE, so an external template that
// names anything undeclared fails LOAD.
//
// This is a LOADER LINT ONLY. It changes nothing a prompt renders; Gate 1, 2
// and 3 are unchanged. (items.id=886 adds a per-step token filter in
// taint::StoreTokens, which is about store content reaching an UNNAMED step, not
// about this declaration.) A step's declaration is data that later items read
// (items.id=882 persona_context, 883 history, 884 outbound review).
//
// What a template name is allowed to be, for an external step:
//   * a name in the step's own `declared_inputs`, or
//   * a name in the step's own `field_requirements` (Gate 1's declaration, so it
//     is implicitly declared and is never required twice).
// Anything else is rejected, with a message of its own for each failure:
//   1. a turn-bound or session-bound name that is not declared (see
//      bound_names(), the compiled table in bound_spec.rs; a variable derived
//      from a bound name by the taint closure, taint.rs, counts as one);
//   2. any other undeclared name (this also wins over "nothing produces this
//      name", which is otherwise only a silent strip at render time).
// And a DECLARED name must itself be real, or LOAD fails (3): the output_var of
// an EARLIER row (a block row's output variable counts, so a step after a block
// step cannot name the block's verdict variable unless it declares it), one of
// the five system tokens, a name in the step's own field_requirements (the only
// disclosure fields a step receives: the disclosure buffer is keyed by the
// step), or a registered bound name.
//
// Two more LOAD rules from items.id=886 (decisions.id=939):
//   * a row's output_var must not be a bound name (the seed and the output
//     would share one token);
//   * while STORE_NAMES_EXTERNAL_ALLOWED is false, an external step may not name
//     or declare a store-backed name (a bound name or a tainted variable), and
//     may not be tainted at all. items.id=884 flipped it to true: an external step
//     may now name a store-backed name it DECLARES, and the outbound review
//     (conductor::step_review) is what stands between that text and the provider.
//   * ONE EXCEPTION THE FLAG NEVER RELAXES, narrowed by items.id=924: the two DEVICE
//     names may not reach a cb-15 hand-off STARTER (DEVICE_NAMES_NEVER_IN_STARTER),
//     nor may a variable derived from one. An external MODEL step may name and
//     declare them (items.id=884's closed list is gone): it receives their external
//     rendering and its carry scan raises every ask value. See that constant.
//
// A LOCAL step needs no declaration. If a local step has one anyway its names
// are still checked by (3), so a typo cannot hide until a step's tier is
// raised.
//
// Names are taken from executor::find_tokens, the same extractor the renderer
// strips with, so the lint sees exactly the names the renderer would resolve.

use std::collections::HashSet;

use crate::conductor::executor::{find_tokens, is_token_name};
use crate::conductor::taint::{taint_closure, taint_closure_of, tainting_name, Taint};
use crate::conductor::tokens::{is_system_token, ActionDefinition};

/// Turn-bound and session-bound variable names: the names a pass reads from the
/// session and case stores at pass start (items.id=886, decisions.id=939
/// section 2). They come from the compiled spec table in
/// conductor::bound_spec, which also gives each its source, validator and
/// literal domain. An external step may name one only if it declares it, and
/// while STORE_NAMES_EXTERNAL_ALLOWED is false it may not name or declare one
/// at all.
pub fn bound_names() -> &'static [&'static str] {
    crate::conductor::bound_spec::NAMES
}

/// Whether an external step may name or declare a store-backed name (a bound name,
/// a variable a tainted step produced). It was the INTERIM PRIVACY INVARIANT of
/// decisions.id=939 section 5 (items.id=886): store content never left the device
/// in a prompt until the outbound review of a rendered external prompt existed.
/// Items.id=884 built that review (conductor::step_review: one send path, fail
/// closed, the user's answers applied server side) and flipped this to true, the
/// only line that changed here. It lets an external step NAME store-backed names
/// (lint_with); it does not allow hosted model blocks (EXTERNAL_MODEL_BLOCKS_ALLOWED,
/// items.id=913 behind the run plan), and it does not relax
/// DEVICE_NAMES_NEVER_IN_STARTER below.
pub const STORE_NAMES_EXTERNAL_ALLOWED: bool = true;

/// The store-backed names a cb-15 hand-off STARTER may not name or declare, whatever
/// STORE_NAMES_EXTERNAL_ALLOWED says: the two derived DEVICE names (bound_spec:
/// SUBJECT_CONTEXT, DEVICE_LIBRARY_BRIEF), a pin test holds it equal to them.
///
/// HISTORY. items.id=884 and 891 refused both names in EVERY external step: the local
/// text renders every catalogued fact, and the outbound review detects and asks, it
/// does not enforce the catalogue. items.id=924 built what that refusal waited for: a
/// per-field disclosure (never, ask, pass) in the catalogue, an external rendering of
/// both names (never dropped, decisions.id=513 applied at the Boundary:
/// DeviceSeed::external_subject_context), and the carry scan that raises every ask
/// value in a hosted step's review with its allowed answers. So an external MODEL step
/// may now name and declare them like any store-backed name (declared, tainting, the
/// items.id=922 personal floor).
///
/// WHY A STARTER STAYS REFUSED. A starter makes no model call: it is rendered from
/// its declared inputs with no external rendering, no carry scan and no outbound
/// review, only the copy-time review, whose Privacy Filter misses serials, device
/// names and bare addresses (the items.id=924 probe). Opening the names to a starter
/// is its own design. The refusal covers a starter that names or declares one, a
/// variable derived from one, and a starter that follows one by {previous_output}.
pub const DEVICE_NAMES_NEVER_IN_STARTER: &[&str] = &[
    crate::conductor::bound_spec::SUBJECT_CONTEXT,
    crate::conductor::bound_spec::DEVICE_LIBRARY_BRIEF,
];

/// items.id=906: the names that are RAW LIBRARY TEXT. No external step and no hand-off
/// starter may name or declare one, or a variable derived from one, whatever
/// STORE_NAMES_EXTERNAL_ALLOWED says.
pub const RAW_SOURCE_NAMES_NEVER_EXTERNAL: &[&str] =
    &[crate::conductor::bound_spec::LIBRARY_SOURCES_TEXT];

/// The system token that renders empty at an external destination (items.id=882).
/// An external step may not name or declare it. A local step still may.
const PERSONA_CONTEXT: &str = "persona_context";

/// Why a Focus failed the declared-inputs lint. Each variant is its own
/// failure with its own message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeclaredInputsError {
    /// An external template names a turn-bound or session-bound variable it
    /// does not declare.
    BoundNameUndeclared { action_id: String, name: String },
    /// An external template names something it does not declare.
    Undeclared { action_id: String, name: String },
    /// A declared name is not an earlier row's output variable, a system
    /// token, a field of the step, or a registered bound name.
    UnknownDeclared { action_id: String, name: String },
    /// A template names the output variable of its own row or of a later row only
    /// (items.id=574 piece b): it renders empty on a first pass and, after a re-entry,
    /// as an earlier attempt's output. `producer` is the first row that records it.
    ForwardReference {
        action_id: String,
        name: String,
        producer: String,
    },
    /// A row's output variable is not token-shaped, [a-z_][a-z0-9_]* (items.id=922).
    /// The renderer resolves any brace-free span, but find_tokens (read by the
    /// declared-inputs rule and both taint closures) sees only that shape.
    OutputVarNotTokenShaped { action_id: String, name: String },
    /// A row's output variable has the name of a bound name (items.id=886): the
    /// seed and the output would fight over one token.
    OutputVarShadowsBoundName { action_id: String, name: String },
    /// An external step names or declares a store-backed name while
    /// STORE_NAMES_EXTERNAL_ALLOWED is false (items.id=886, items.id=884).
    StoreNameInExternalStep { action_id: String, name: String },
    /// A cb-15 starter names or declares a DEVICE name, or a variable derived from one
    /// (DEVICE_NAMES_NEVER_IN_STARTER). Whatever STORE_NAMES_EXTERNAL_ALLOWED says.
    DeviceNameInStarter { action_id: String, name: String },
    /// items.id=906: an external step or a hand-off starter names or declares raw
    /// Library text, or a variable derived from it (RAW_SOURCE_NAMES_NEVER_EXTERNAL).
    RawSourceInExternalStep { action_id: String, name: String },
    /// An external step names or declares {persona_context} (items.id=882,
    /// decisions.id=937 point 2). It renders EMPTY at an external destination, so a
    /// template that names it, or a declaration of it, is refused rather than left as
    /// a silent no-op. Declared or not.
    PersonaContextInExternalStep { action_id: String },
    /// An external step names or declares a variable derived from a LOCAL step that named
    /// {persona_context}, or reads {previous_output} after such a step (items.id=922,
    /// decisions.id=952 requirement). The external render of the token is empty, but the
    /// local render carries the slice, and a local step's output can repeat it.
    PersonaContextCarriedToExternalStep { action_id: String, name: String },
    /// An external step's field_requirements names a field that cannot work
    /// (items.id=931, decisions.id=953 ruling 5): not a name in the personal fact
    /// catalogue, not named as a {token} in the template, or equal to an output
    /// variable, a bound name or a system token (a render would be ambiguous).
    FieldRequirementInvalid {
        action_id: String,
        name: String,
        reason: FieldRequirementProblem,
    },
}

/// Why a field_requirements name was refused (no value is ever involved).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldRequirementProblem {
    NotInCatalogue,
    CatalogueUnreadable,
    NotNamedInTemplate,
    CollidesWithOutputVar,
    CollidesWithBoundName,
    CollidesWithSystemToken,
}

impl FieldRequirementProblem {
    fn text(self) -> &'static str {
        match self {
            Self::NotInCatalogue => "it is not a name in the personal fact catalogue",
            Self::CatalogueUnreadable => "the personal fact catalogue cannot be read",
            Self::NotNamedInTemplate => "the template does not name it as a {token}",
            Self::CollidesWithOutputVar => "it is also a row's output variable",
            Self::CollidesWithBoundName => "it is also a registered bound name",
            Self::CollidesWithSystemToken => "it is also a system token",
        }
    }
}

impl std::fmt::Display for DeclaredInputsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BoundNameUndeclared { action_id, name } => write!(
                f,
                "step '{action_id}': external step names the turn-bound or session-bound \
                 variable '{{{name}}}' without declaring it in declared_inputs"
            ),
            Self::Undeclared { action_id, name } => write!(
                f,
                "step '{action_id}': external step names '{{{name}}}' but does not declare it \
                 in declared_inputs (an external step receives declared inputs only, and its \
                 field_requirements names)"
            ),
            Self::UnknownDeclared { action_id, name } => write!(
                f,
                "step '{action_id}': declared_inputs names '{name}', which is not an earlier \
                 step's output variable, a system token, a field in this step's \
                 field_requirements, or a registered bound variable"
            ),
            Self::ForwardReference {
                action_id,
                name,
                producer,
            } => write!(
                f,
                "step '{action_id}': its prompt names '{{{name}}}', which only step \
                 '{producer}' produces, and that step does not run before this one; a step \
                 can name only the output of an earlier step"
            ),
            Self::OutputVarNotTokenShaped { action_id, name } => write!(
                f,
                "step '{action_id}': output_var '{name}' must be lower-case letters, digits \
                 and underscores and start with a letter or underscore: the renderer reads a \
                 prompt's {{names}} in that shape only, so any other name could reach a step \
                 that no input or taint rule can see (items.id=922)"
            ),
            Self::OutputVarShadowsBoundName { action_id, name } => write!(
                f,
                "step '{action_id}': output_var '{name}' is the name of a session or case \
                 variable a pass reads from the store, so it cannot also be a step's output"
            ),
            Self::StoreNameInExternalStep { action_id, name } => write!(
                f,
                "step '{action_id}': an external step cannot name or declare '{name}', which \
                 carries session or case content, until the outbound review of external \
                 prompts exists (items.id=884)"
            ),
            Self::RawSourceInExternalStep { action_id, name } => write!(
                f,
                "step '{action_id}': an external step or a hand-off starter cannot name or \
                 declare '{name}', which carries the text of the user's own documents"
            ),
            Self::DeviceNameInStarter { action_id, name } => write!(
                f,
                "step '{action_id}': a hand-off starter cannot name or declare '{name}', which \
                 carries a device's catalogued facts (serial number, access location and \
                 warranty contact included). A starter has no outbound review and no device \
                 scan, only the copy-time review (items.id=924, items.id=891, decisions.id=507)"
            ),
            Self::FieldRequirementInvalid {
                action_id,
                name,
                reason,
            } => write!(
                f,
                "step '{action_id}': field_requirements names '{name}' in an external step, \
                 but {} (items.id=931)",
                reason.text()
            ),
            Self::PersonaContextCarriedToExternalStep { action_id, name } => write!(
                f,
                "step '{action_id}': an external step cannot take '{name}', which carries the \
                 output of a local step that names '{{{PERSONA_CONTEXT}}}': that output can \
                 repeat the user's memory, and nothing re-checks it on the way out. Move the \
                 persona-aware step's result out of the path to this step, or personalise this \
                 step through its field_requirements (items.id=922, decisions.id=952)"
            ),
            Self::PersonaContextInExternalStep { action_id } => write!(
                f,
                "step '{action_id}': an external step cannot name or declare \
                 '{{{PERSONA_CONTEXT}}}': it always renders empty at an external destination. \
                 Personalise an external step through its field_requirements, which Gate 1 \
                 sees (decisions.id=937 point 2, items.id=882)"
            ),
        }
    }
}

/// Lint a Focus's steps against the registered bound names (bound_names()).
/// `row_vars[i]` is the variable row `i` records when it runs: the output_var
/// of an ordinary step, a block handler's output variable for a block row, or
/// None. The caller builds it (lifecycle::row_output_vars) because a block
/// row's variable comes from the handler registry.
pub fn lint(steps: &[ActionDefinition], row_vars: &[Option<String>]) -> Result<(), String> {
    lint_with_bound(steps, row_vars, bound_names())
}

/// lint() with an explicit bound-name registry, so tests can register a name
/// that is not in the real table. STORE_NAMES_EXTERNAL_ALLOWED applies.
pub fn lint_with_bound(
    steps: &[ActionDefinition],
    row_vars: &[Option<String>],
    bound: &[&str],
) -> Result<(), String> {
    lint_with(steps, row_vars, bound, STORE_NAMES_EXTERNAL_ALLOWED)
}

/// The lint with every input explicit. `store_names_external_allowed` is the
/// interim privacy invariant (STORE_NAMES_EXTERNAL_ALLOWED), a parameter so a
/// test can run both settings without flipping the constant.
pub(crate) fn lint_with(
    steps: &[ActionDefinition],
    row_vars: &[Option<String>],
    bound: &[&str],
    store_names_external_allowed: bool,
) -> Result<(), String> {
    debug_assert_eq!(steps.len(), row_vars.len());
    // Taint closure (items.id=886): a variable derived from a bound name counts
    // as a bound name for rule (1) below, so an external step cannot name it
    // undeclared any more than it can name the bound name itself.
    let taint = taint_closure(steps, row_vars, bound);
    let device_taint = taint_closure_of(steps, row_vars, DEVICE_NAMES_NEVER_IN_STARTER, false);
    let raw_taint = taint_closure_of(steps, row_vars, RAW_SOURCE_NAMES_NEVER_EXTERNAL, false);
    // items.id=922: the closure of {persona_context}, a system token the store closure
    // leaves untainted. Used only by lint_persona_carry; it changes no extraction.
    let persona_taint = taint_closure_of(steps, row_vars, &[PERSONA_CONTEXT], false);
    let mut bound_like: HashSet<&str> = bound.iter().copied().collect();
    bound_like.extend(taint.vars.iter().map(String::as_str));

    // items.id=574 piece (b): the first row that records each variable, for the
    // forward-reference rule below.
    let mut producer_of: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for (step, var) in steps.iter().zip(row_vars.iter()) {
        if let Some(v) = var.as_deref().filter(|v| !v.is_empty()) {
            producer_of.entry(v).or_insert(step.action_id.as_str());
        }
    }

    let mut earlier: HashSet<&str> = HashSet::new();
    for (step, var) in steps.iter().zip(row_vars.iter()) {
        let var = var.as_deref().filter(|v| !v.is_empty());
        // A row's output variable is shaped like a template token (items.id=922). Checked
        // on row_vars, which holds every variable a row records: an ordinary output_var,
        // a block handler's, a render row's and a store writer's published variable.
        if let Some(v) = var.filter(|v| !is_token_name(v)) {
            return Err(DeclaredInputsError::OutputVarNotTokenShaped {
                action_id: step.action_id.clone(),
                name: v.to_owned(),
            }
            .to_string());
        }
        // A row's output variable must not be a bound name (items.id=886).
        if let Some(v) = var.filter(|v| bound.contains(v)) {
            return Err(DeclaredInputsError::OutputVarShadowsBoundName {
                action_id: step.action_id.clone(),
                name: v.to_owned(),
            }
            .to_string());
        }
        // A pure or model block row has no template and no declaration; it only
        // produces. A render block row (items.id=387) has both, and is external.
        if step.reads_template() {
            // The device names never reach a hand-off starter, whatever the flag says,
            // and this is checked FIRST so the refusal is always the explicit one.
            lint_device_names(step, &device_taint).map_err(|e| e.to_string())?;
            lint_raw_sources(step, &raw_taint).map_err(|e| e.to_string())?;
            // {persona_context} is refused in an external step, declared or not, and
            // before the undeclared-name rule so the refusal is the explicit one
            // (items.id=882).
            lint_persona_context(step).map_err(|e| e.to_string())?;
            lint_persona_carry(step, &persona_taint).map_err(|e| e.to_string())?;
            lint_step(step, &earlier, bound, &bound_like).map_err(|e| e.to_string())?;
            lint_field_requirements(step, row_vars, bound).map_err(|e| e.to_string())?;
            lint_forward_reference(step, &earlier, &producer_of).map_err(|e| e.to_string())?;
            if !store_names_external_allowed {
                lint_store_names(step, &taint, bound, &bound_like).map_err(|e| e.to_string())?;
            }
        } else {
            // items.id=903 (decisions.id=963 ruling 3): a pure block row may declare the
            // stored values its handler reads (cb-06's draft check). Each must be real,
            // by rule (3), exactly as a template step's declaration.
            lint_declared_known(step, &earlier, bound).map_err(|e| e.to_string())?;
        }
        if let Some(v) = var {
            earlier.insert(v);
        }
    }
    Ok(())
}

/// items.id=574 piece (b), non-adjacent output wiring: any step, local or external,
/// may name in its template the output variable of ANY earlier row, adjacent or not,
/// and may not name one that only its own row or a later row records. Checked after
/// the declaration rules, so an external step keeps its own messages; this is the
/// rule a LOCAL step had none of (a name nothing earlier produces was a silent strip
/// at render time on a first pass, and a stale value after a re-entry). A name no
/// row records at all is not this rule's (it may be a system token, a field, a bound
/// name or a seed).
fn lint_forward_reference(
    step: &ActionDefinition,
    earlier: &HashSet<&str>,
    producer_of: &std::collections::HashMap<&str, &str>,
) -> Result<(), DeclaredInputsError> {
    for name in find_tokens(&step.prompt_template) {
        // A system token is the system's value whatever a row records, so it is
        // left to the existing rules (no rule refuses a system token as an
        // output_var today; that is named in the RETURN, not changed here).
        if earlier.contains(name.as_str()) || is_system_token(&name) {
            continue;
        }
        if let Some(producer) = producer_of.get(name.as_str()) {
            return Err(DeclaredInputsError::ForwardReference {
                action_id: step.action_id.clone(),
                name,
                producer: (*producer).to_owned(),
            });
        }
    }
    Ok(())
}

/// (3) every declared name must be real, external or not: an earlier row's variable,
/// a system token, the step's own field_requirements name or a bound name.
fn lint_declared_known(
    step: &ActionDefinition,
    earlier: &HashSet<&str>,
    bound: &[&str],
) -> Result<(), DeclaredInputsError> {
    for name in &step.declared_inputs {
        let known = earlier.contains(name.as_str())
            || is_system_token(name)
            || step.field_requirements.contains_key(name)
            || bound.contains(&name.as_str());
        if !known {
            return Err(DeclaredInputsError::UnknownDeclared {
                action_id: step.action_id.clone(),
                name: name.clone(),
            });
        }
    }
    Ok(())
}

/// items.id=882: an external step (is_external_for_lint: routing_tier above LocalOnly,
/// which is also what a model block expands to, or a render block) may not name
/// {persona_context} in its template or list it in declared_inputs. The runtime
/// renders it empty on that path whatever this lint says (executor.rs,
/// render_prompt_with_disclosure); the lint is the authoring guard. A LOCAL step is
/// not checked: its render inserts the slice.
fn lint_persona_context(step: &ActionDefinition) -> Result<(), DeclaredInputsError> {
    if !step.is_external_for_lint() {
        return Ok(());
    }
    let declared = step.declared_inputs.iter().any(|d| d == PERSONA_CONTEXT);
    let named = find_tokens(&step.prompt_template)
        .iter()
        .any(|n| n == PERSONA_CONTEXT);
    if declared || named {
        return Err(DeclaredInputsError::PersonaContextInExternalStep {
            action_id: step.action_id.clone(),
        });
    }
    Ok(())
}

/// items.id=922 (decisions.id=952 requirement): an external step may not name or declare
/// a variable derived from a local step that named {persona_context}, nor be a step that
/// reads {previous_output} after such a row. REFUSED, not tainted: persona_context is a
/// system token, not a bound name, and the render of it is empty at an external
/// destination, so the only way persona text reaches one is through a local step's
/// output. The closure is taint_closure_of over [persona_context], so it follows
/// variables transitively and keeps the {previous_output} over-approximation (it can
/// refuse a Focus that is in fact clean, never admit one that carries). A local step that
/// reads such a variable is fine. No runtime backstop exists for this carry.
fn lint_persona_carry(
    step: &ActionDefinition,
    persona_taint: &Taint,
) -> Result<(), DeclaredInputsError> {
    if !step.is_external_for_lint() {
        return Ok(());
    }
    let derived = |n: &str| persona_taint.vars.contains(n);
    let offending = step
        .declared_inputs
        .iter()
        .find(|d| derived(d))
        .cloned()
        .or_else(|| {
            find_tokens(&step.prompt_template)
                .into_iter()
                .find(|n| derived(n))
        })
        .or_else(|| {
            persona_taint
                .actions
                .contains(&step.action_id)
                .then(|| tainting_name(step, persona_taint, &[PERSONA_CONTEXT]))
                .flatten()
        });
    match offending {
        Some(name) => Err(DeclaredInputsError::PersonaContextCarriedToExternalStep {
            action_id: step.action_id.clone(),
            name,
        }),
        None => Ok(()),
    }
}

/// DEVICE_NAMES_NEVER_IN_STARTER: a cb-15 starter may not name or declare a device
/// name, nor a variable derived from one, nor follow one by {previous_output}.
/// Independent of STORE_NAMES_EXTERNAL_ALLOWED. Any other step passes (items.id=924).
fn lint_device_names(
    step: &ActionDefinition,
    device_taint: &Taint,
) -> Result<(), DeclaredInputsError> {
    if !step.is_render_block() {
        return Ok(());
    }
    let is_device = |n: &str| DEVICE_NAMES_NEVER_IN_STARTER.contains(&n);
    let derived = |n: &str| device_taint.vars.contains(n);
    let offending = step
        .declared_inputs
        .iter()
        .find(|d| is_device(d) || derived(d))
        .cloned()
        .or_else(|| {
            find_tokens(&step.prompt_template)
                .into_iter()
                .find(|n| is_device(n) || derived(n))
        })
        // A step that is tainted by a device name without naming one (it names
        // {previous_output} after a tainted row) still carries device content.
        .or_else(|| {
            device_taint
                .actions
                .contains(&step.action_id)
                .then(|| tainting_name(step, device_taint, DEVICE_NAMES_NEVER_IN_STARTER))
                .flatten()
        });
    match offending {
        Some(name) => Err(DeclaredInputsError::DeviceNameInStarter {
            action_id: step.action_id.clone(),
            name,
        }),
        None => Ok(()),
    }
}

/// items.id=906: raw Library text stays in LOCAL steps (the flag does not relax it).
fn lint_raw_sources(step: &ActionDefinition, raw: &Taint) -> Result<(), DeclaredInputsError> {
    if !step.is_external_for_lint() {
        return Ok(());
    }
    let is_raw = |n: &str| RAW_SOURCE_NAMES_NEVER_EXTERNAL.contains(&n) || raw.vars.contains(n);
    let offending = step
        .declared_inputs
        .iter()
        .find(|d| is_raw(d))
        .cloned()
        .or_else(|| {
            find_tokens(&step.prompt_template)
                .into_iter()
                .find(|n| is_raw(n))
        })
        .or_else(|| {
            raw.actions
                .contains(&step.action_id)
                .then(|| tainting_name(step, raw, RAW_SOURCE_NAMES_NEVER_EXTERNAL))
                .flatten()
        });
    match offending {
        Some(name) => Err(DeclaredInputsError::RawSourceInExternalStep {
            action_id: step.action_id.clone(),
            name,
        }),
        None => Ok(()),
    }
}

/// The store-name rule of the interim invariant: while
/// STORE_NAMES_EXTERNAL_ALLOWED is false, an external step has no store-backed name.
fn lint_store_names(
    step: &ActionDefinition,
    taint: &Taint,
    bound: &[&str],
    bound_like: &HashSet<&str>,
) -> Result<(), DeclaredInputsError> {
    if !step.is_external_for_lint() {
        return Ok(());
    }
    let offending = step
        .declared_inputs
        .iter()
        .find(|d| bound_like.contains(d.as_str()))
        .cloned()
        .or_else(|| {
            find_tokens(&step.prompt_template)
                .into_iter()
                .find(|n| bound_like.contains(n.as_str()))
        })
        // A step that is tainted without naming a store name (it names
        // {previous_output} after a tainted row) still carries store content.
        .or_else(|| {
            taint
                .actions
                .contains(&step.action_id)
                .then(|| tainting_name(step, taint, bound))
                .flatten()
        });
    match offending {
        Some(name) => Err(DeclaredInputsError::StoreNameInExternalStep {
            action_id: step.action_id.clone(),
            name,
        }),
        None => Ok(()),
    }
}

/// items.id=931 (decisions.id=953 ruling 5): every field_requirements name of an
/// external step must be a personal fact catalogue name, must be named as a {token} in
/// the template, and must equal no row's output variable, no bound name and no system
/// token. A name outside the catalogue never has a value at run time (not_permitted), so
/// refusing it here turns a silent empty render into an authoring error. A LOCAL step is
/// not checked: its fields come from the ordinary render.
fn lint_field_requirements(
    step: &ActionDefinition,
    row_vars: &[Option<String>],
    bound: &[&str],
) -> Result<(), DeclaredInputsError> {
    if !step.is_external_for_lint() || step.field_requirements.is_empty() {
        return Ok(());
    }
    let catalogue = crate::conductor::personal_fact_fields::registry();
    let tokens = find_tokens(&step.prompt_template);
    let mut names: Vec<&String> = step.field_requirements.keys().collect();
    names.sort();
    for name in names {
        let problem = if is_system_token(name) {
            Some(FieldRequirementProblem::CollidesWithSystemToken)
        } else if bound.contains(&name.as_str()) {
            Some(FieldRequirementProblem::CollidesWithBoundName)
        } else if row_vars.iter().flatten().any(|v| v == name) {
            Some(FieldRequirementProblem::CollidesWithOutputVar)
        } else {
            match &catalogue {
                Err(_) => Some(FieldRequirementProblem::CatalogueUnreadable),
                Ok(c) if c.field(name).is_none() => Some(FieldRequirementProblem::NotInCatalogue),
                Ok(_) if !tokens.iter().any(|t| t == name) => {
                    Some(FieldRequirementProblem::NotNamedInTemplate)
                }
                Ok(_) => None,
            }
        };
        if let Some(reason) = problem {
            return Err(DeclaredInputsError::FieldRequirementInvalid {
                action_id: step.action_id.clone(),
                name: name.clone(),
                reason,
            });
        }
    }
    Ok(())
}

fn lint_step(
    step: &ActionDefinition,
    earlier: &HashSet<&str>,
    bound: &[&str],
    bound_like: &HashSet<&str>,
) -> Result<(), DeclaredInputsError> {
    lint_declared_known(step, earlier, bound)?;

    if !step.is_external_for_lint() {
        return Ok(());
    }

    // (1) and (2): every name the template mentions is declared.
    for name in find_tokens(&step.prompt_template) {
        let declared = step.declared_inputs.iter().any(|d| d == &name)
            || step.field_requirements.contains_key(&name);
        if declared {
            continue;
        }
        return Err(if bound_like.contains(name.as_str()) {
            DeclaredInputsError::BoundNameUndeclared {
                action_id: step.action_id.clone(),
                name,
            }
        } else {
            DeclaredInputsError::Undeclared {
                action_id: step.action_id.clone(),
                name,
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conductor::tokens::{ExternalAccess, FieldRequirement, StepType};
    use std::collections::HashMap;

    fn step(
        id: &str,
        tier: ExternalAccess,
        template: &str,
        declared: &[&str],
        fields: &[&str],
    ) -> ActionDefinition {
        ActionDefinition {
            action_id: id.to_owned(),
            display_name: id.to_owned(),
            guide_id: "g".to_owned(),
            task_type: "general".to_owned(),
            routing_tier: tier,
            step_type: StepType::Generate,
            output_var: None,
            prompt_template: template.to_owned(),
            field_requirements: fields
                .iter()
                .map(|f| ((*f).to_owned(), FieldRequirement::Optional))
                .collect::<HashMap<_, _>>(),
            options_override: HashMap::new(),
            external_access_override: None,
            requires_user_handoff: false,
            revisitable: true,
            block_stable_id: None,
            block_customization: None,
            schedule_trigger: None,
            guard: None,
            declared_inputs: declared.iter().map(|d| (*d).to_owned()).collect(),
            store_op: None,
            and_guards: Vec::new(),
            requirement: None,
            writing_model: crate::conductor::tokens::WritingModel::NotAsked,
        }
    }

    /// Steps with `row_vars[i]` as the variable row i records.
    fn run(steps: &[(ActionDefinition, Option<&str>)], bound: &[&str]) -> Result<(), String> {
        let defs: Vec<ActionDefinition> = steps.iter().map(|(s, _)| s.clone()).collect();
        let vars: Vec<Option<String>> = steps.iter().map(|(_, v)| v.map(str::to_owned)).collect();
        lint_with_bound(&defs, &vars, bound)
    }

    const EXT: ExternalAccess = ExternalAccess::AnonymousRequired;
    const LOCAL: ExternalAccess = ExternalAccess::LocalOnly;

    /// run() with the store-name invariant CLOSED (STORE_NAMES_EXTERNAL_ALLOWED as it
    /// shipped before items.id=884 flipped it), to keep testing the mechanism the flag
    /// controls. A parameter here, never in production.
    fn run_closed(
        steps: &[(ActionDefinition, Option<&str>)],
        bound: &[&str],
    ) -> Result<(), String> {
        let defs: Vec<ActionDefinition> = steps.iter().map(|(s, _)| s.clone()).collect();
        let vars: Vec<Option<String>> = steps.iter().map(|(_, v)| v.map(str::to_owned)).collect();
        lint_with(&defs, &vars, bound, false)
    }

    /// run() with the interim external-step invariant switched off, to test the
    /// declared-inputs rules on their own.
    fn run_open(steps: &[(ActionDefinition, Option<&str>)], bound: &[&str]) -> Result<(), String> {
        let defs: Vec<ActionDefinition> = steps.iter().map(|(s, _)| s.clone()).collect();
        let vars: Vec<Option<String>> = steps.iter().map(|(_, v)| v.map(str::to_owned)).collect();
        lint_with(&defs, &vars, bound, true)
    }

    // -- items.id=574 piece (b): non-adjacent output wiring ---------------------------

    /// A local step may name the output of any EARLIER row, the adjacent one or one
    /// several rows back; the rows in between change nothing.
    #[test]
    fn a_local_step_may_name_an_earlier_non_adjacent_output() {
        let steps = [
            (
                step("gather", LOCAL, "{user_input}", &[], &[]),
                Some("notes"),
            ),
            (step("outline", LOCAL, "{notes}", &[], &[]), Some("outline")),
            (step("tone", LOCAL, "plain", &[], &[]), Some("tone")),
            (
                step("draft", LOCAL, "{notes} {outline} {tone}", &[], &[]),
                Some("draft"),
            ),
        ];
        assert_eq!(run(&steps, &[]), Ok(()));
    }

    /// A local step that names a later row's output, or its own, fails LOAD with
    /// the producing step named. Before items.id=574 (b) both loaded.
    #[test]
    fn a_local_step_naming_a_later_or_its_own_output_fails() {
        let later = [
            (step("outline", LOCAL, "{draft}", &[], &[]), Some("outline")),
            (step("draft", LOCAL, "{outline}", &[], &[]), Some("draft")),
        ];
        assert_eq!(
            run(&later, &[]),
            Err(DeclaredInputsError::ForwardReference {
                action_id: "outline".into(),
                name: "draft".into(),
                producer: "draft".into(),
            }
            .to_string())
        );
        let own = [(
            step("draft", LOCAL, "revise {draft}", &[], &[]),
            Some("draft"),
        )];
        assert_eq!(
            run(&own, &[]),
            Err(DeclaredInputsError::ForwardReference {
                action_id: "draft".into(),
                name: "draft".into(),
                producer: "draft".into(),
            }
            .to_string())
        );
    }

    /// The same name produced earlier AND later is fine: the earlier row is the one
    /// the template reads.
    #[test]
    fn a_name_an_earlier_row_also_records_is_not_a_forward_reference() {
        let steps = [
            (step("first", LOCAL, "x", &[], &[]), Some("draft")),
            (step("read", LOCAL, "{draft}", &[], &[]), Some("other")),
            (step("again", LOCAL, "y", &[], &[]), Some("draft")),
        ];
        assert_eq!(run(&steps, &[]), Ok(()));
    }

    /// When two later rows record the name, the message names the first of them,
    /// the one a reader would look for.
    #[test]
    fn the_message_names_the_first_later_producer() {
        let steps = [
            (step("intro", LOCAL, "{draft}", &[], &[]), Some("intro")),
            (step("first_draft", LOCAL, "x", &[], &[]), Some("draft")),
            (step("second_draft", LOCAL, "y", &[], &[]), Some("draft")),
        ];
        let err = run(&steps, &[]).unwrap_err();
        assert!(err.contains("only step 'first_draft' produces"), "{err}");
    }

    /// A name no row records is not this rule's: a system token, a field of the
    /// step or an unknown name in a local step loads as before.
    #[test]
    fn names_no_row_records_are_left_to_the_other_rules() {
        let steps = [(
            step(
                "only",
                LOCAL,
                "{user_input} {city} {nothing_makes_this}",
                &[],
                &["city"],
            ),
            Some("out"),
        )];
        assert_eq!(run(&steps, &[]), Ok(()));
    }

    /// A system token that a later row also happens to record is not a forward
    /// reference: the template reads the system's value.
    #[test]
    fn a_system_token_a_later_row_records_is_left_alone() {
        let steps = [
            (step("ask", LOCAL, "{user_input}", &[], &[]), Some("ask")),
            (step("later", LOCAL, "x", &[], &[]), Some("user_input")),
        ];
        assert_eq!(run(&steps, &[]), Ok(()));
    }

    /// A block row's variable counts as the row's output for the rule too, and a
    /// pure block row (no template) is never checked by it.
    #[test]
    fn a_later_block_rows_variable_is_a_forward_reference() {
        let mut block = step("check", LOCAL, "", &[], &[]);
        block.block_stable_id = Some("cb-06".to_owned());
        let steps = [
            (step("draft", LOCAL, "{verdict}", &[], &[]), Some("draft")),
            (block, Some("verdict")),
        ];
        let err = run(&steps, &[]).unwrap_err();
        assert!(err.contains("only step 'check' produces"), "{err}");
    }

    /// An external step keeps its own messages: undeclared is still Undeclared, and
    /// a declared later name is still UnknownDeclared.
    #[test]
    fn an_external_forward_reference_keeps_the_declaration_messages() {
        let undeclared = [
            (step("ask", EXT, "{draft}", &[], &[]), Some("ask")),
            (step("draft", LOCAL, "x", &[], &[]), Some("draft")),
        ];
        assert_eq!(
            run(&undeclared, &[]),
            Err(DeclaredInputsError::Undeclared {
                action_id: "ask".into(),
                name: "draft".into(),
            }
            .to_string())
        );
        let declared = [
            (step("ask", EXT, "{draft}", &["draft"], &[]), Some("ask")),
            (step("draft", LOCAL, "x", &[], &[]), Some("draft")),
        ];
        assert_eq!(
            run(&declared, &[]),
            Err(DeclaredInputsError::UnknownDeclared {
                action_id: "ask".into(),
                name: "draft".into(),
            }
            .to_string())
        );
    }

    #[test]
    fn the_registry_is_the_spec_tables_names() {
        assert_eq!(bound_names(), crate::conductor::bound_spec::NAMES);
        assert!(!bound_names().is_empty());
    }

    /// items.id=884: the flag was flipped, the one line that changed in
    /// declared_inputs.rs's rules. Pinned both ways: the constant is true, and the
    /// starter's device list (items.id=924 narrowed it to starters) does NOT depend on it. Changing either needs a
    /// decision (decisions.id=943 point 7 for the flag; this item's stage 3 ruling for
    /// the list).
    #[test]
    fn the_store_name_flag_ships_true_and_the_starter_device_list_does_not_depend_on_it() {
        const { assert!(STORE_NAMES_EXTERNAL_ALLOWED) };
        // The list is exactly the two device names, which are registered bound names.
        assert_eq!(
            DEVICE_NAMES_NEVER_IN_STARTER,
            [
                crate::conductor::bound_spec::SUBJECT_CONTEXT,
                crate::conductor::bound_spec::DEVICE_LIBRARY_BRIEF
            ]
        );
        assert_eq!(
            DEVICE_NAMES_NEVER_IN_STARTER,
            ["subject_context", "device_library_brief"]
        );
        for n in DEVICE_NAMES_NEVER_IN_STARTER {
            assert!(bound_names().contains(n), "{n} is a registered bound name");
        }
        // The refusal runs before, and apart from, the flag: lint_with_bound reads the
        // real constant (true), and the device check is not inside the branch it gates.
        let src = include_str!("declared_inputs.rs");
        let prod = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let lint = prod.split("pub(crate) fn lint_with(").nth(1).unwrap();
        let device_at = lint.find("lint_device_names(step, &device_taint)").unwrap();
        let flag_at = lint.find("if !store_names_external_allowed {").unwrap();
        assert!(
            device_at < flag_at,
            "the device refusal is checked before the flag's branch"
        );
        assert!(
            !lint[flag_at..]
                .split("lint_store_names(")
                .next()
                .unwrap()
                .contains("lint_device_names"),
            "the device refusal is not inside the flag's branch"
        );
    }

    /// items.id=922: a variable name that find_tokens cannot see is refused at LOAD. Before
    /// this, a local step `Draft` fed `{Draft}` into an external step that never declared
    /// it: the renderer resolved it, the declared-inputs rule did not see it.
    #[test]
    fn an_output_variable_that_is_not_token_shaped_is_refused() {
        for bad in ["Draft", "myVar", "1draft", "a-b", "a b", "Ünï", "a.b"] {
            let e = run(
                &[
                    (step("a", LOCAL, "x", &[], &[]), Some(bad)),
                    (step("e", EXT, "use {Draft}", &[], &[]), None),
                ],
                &[],
            )
            .unwrap_err();
            assert!(
                e.contains("step 'a'") && e.contains(&format!("output_var '{bad}'")),
                "{bad}: {e}"
            );
            assert!(
                e.contains("items.id=922") && !e.contains("does not declare"),
                "{e}"
            );
        }
        // The refusal does not depend on the row being external or on a later reader.
        assert!(run(&[(step("a", LOCAL, "x", &[], &[]), Some("Draft"))], &[]).is_err());
    }

    // -- items.id=922: persona_context carried to an external step ---------------------

    fn persona_step(id: &str) -> ActionDefinition {
        step(id, LOCAL, "ctx {persona_context}", &[], &[])
    }

    #[test]
    fn a_variable_derived_from_a_persona_step_is_refused_in_an_external_step() {
        let e = run(
            &[
                (persona_step("p"), Some("v")),
                (step("e", EXT, "use {v}", &["v"], &[]), None),
            ],
            &[],
        )
        .unwrap_err();
        assert!(
            e.contains("step 'e'") && e.contains("'v'") && e.contains("persona_context"),
            "{e}"
        );
        assert!(
            e.contains("items.id=922") && !e.contains("does not declare"),
            "{e}"
        );
        // Declared only (the template does not name it) is refused too.
        let e = run(
            &[
                (persona_step("p"), Some("v")),
                (step("e", EXT, "none", &["v"], &[]), None),
            ],
            &[],
        )
        .unwrap_err();
        assert!(e.contains("step 'e'") && e.contains("'v'"), "{e}");
    }

    #[test]
    fn the_persona_carry_is_followed_through_variables_and_previous_output() {
        // Transitive: p -> v1 -> (local b reads v1) -> v2 -> external.
        let e = run(
            &[
                (persona_step("p"), Some("v1")),
                (step("b", LOCAL, "rewrite {v1}", &[], &[]), Some("v2")),
                (step("e", EXT, "use {v2}", &["v2"], &[]), None),
            ],
            &[],
        )
        .unwrap_err();
        assert!(e.contains("step 'e'") && e.contains("'v2'"), "{e}");
        // {previous_output} after a persona row is the over-approximation.
        let e = run(
            &[
                (persona_step("p"), Some("v")),
                (
                    step("e", EXT, "use {previous_output}", &["previous_output"], &[]),
                    None,
                ),
            ],
            &[],
        )
        .unwrap_err();
        assert!(
            e.contains("step 'e'") && e.contains("persona_context"),
            "{e}"
        );
    }

    #[test]
    fn a_persona_step_that_feeds_only_local_steps_or_nothing_loads() {
        // The persona step's variable is read by a local step only; the external step
        // declares an unrelated, clean variable.
        run(
            &[
                (step("clean", LOCAL, "x", &[], &[]), Some("c")),
                (persona_step("p"), Some("v")),
                (step("l", LOCAL, "use {v}", &[], &[]), Some("w")),
                (step("e", EXT, "use {c}", &["c"], &[]), None),
            ],
            &[],
        )
        .unwrap();
        // A persona step with no variable at all, then an external step on a clean one.
        run(
            &[
                (step("clean", LOCAL, "x", &[], &[]), Some("c")),
                (persona_step("p"), None),
                (step("e", EXT, "use {c}", &["c"], &[]), None),
            ],
            &[],
        )
        .unwrap();
        // The local step that reads a persona variable is itself fine.
        run(
            &[
                (persona_step("p"), Some("v")),
                (step("l", LOCAL, "use {v}", &[], &[]), None),
            ],
            &[],
        )
        .unwrap();
    }

    #[test]
    fn an_external_step_naming_the_token_itself_keeps_the_items_882_refusal() {
        let e = run(
            &[
                (persona_step("p"), Some("v")),
                (step("e", EXT, "ctx {persona_context}", &[], &[]), None),
            ],
            &[],
        )
        .unwrap_err();
        assert!(
            e.contains("cannot name or declare '{persona_context}'") && !e.contains("items.id=922"),
            "{e}"
        );
    }

    #[test]
    fn a_token_shaped_output_variable_and_a_row_with_none_still_load() {
        for good in ["draft", "_draft", "d1", "draft_output_2", "_"] {
            run(
                &[
                    (step("a", LOCAL, "x", &[], &[]), Some(good)),
                    (
                        step("e", EXT, &format!("use {{{good}}}"), &[good], &[]),
                        None,
                    ),
                ],
                &[],
            )
            .unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        run(&[(step("a", LOCAL, "x", &[], &[]), None)], &[]).unwrap();
        // An empty recorded variable is no variable (as before).
        run(&[(step("a", LOCAL, "x", &[], &[]), Some(""))], &[]).unwrap();
    }

    #[test]
    fn an_undeclared_name_in_an_external_template_fails() {
        let e = run(
            &[
                (step("a", LOCAL, "x", &[], &[]), Some("v")),
                (step("e", EXT, "use {v}", &[], &[]), None),
            ],
            &[],
        )
        .unwrap_err();
        assert!(e.contains("step 'e'") && e.contains("{v}") && e.contains("does not declare"));
        assert!(!e.contains("bound"));
    }

    #[test]
    fn a_declared_name_loads_and_the_default_is_none() {
        let ok = run(
            &[
                (step("a", LOCAL, "x", &[], &[]), Some("v")),
                (step("e", EXT, "use {v}", &["v"], &[]), None),
            ],
            &[],
        );
        assert!(ok.is_ok());
        // An external template with no tokens needs no declaration.
        assert!(run(&[(step("e", EXT, "no tokens at all", &[], &[]), None)], &[]).is_ok());
        // An undeclared SYSTEM token is rejected like any other name.
        let e = run(&[(step("e", EXT, "{focus_context}", &[], &[]), None)], &[]).unwrap_err();
        assert!(e.contains("{focus_context}") && e.contains("does not declare"));
        // A declared system token loads.
        assert!(run(
            &[(step("e", EXT, "{user_input}", &["user_input"], &[]), None)],
            &[]
        )
        .is_ok());
    }

    #[test]
    fn a_field_requirements_name_is_implicitly_declared() {
        assert!(run(
            &[(step("e", EXT, "{job_title}", &[], &["job_title"]), None)],
            &[]
        )
        .is_ok());
        // ...and may be declared again without harm.
        assert!(run(
            &[(
                step("e", EXT, "{job_title}", &["job_title"], &["job_title"]),
                None
            )],
            &[]
        )
        .is_ok());
    }

    /// items.id=882: {persona_context} in an external step is refused, declared or not,
    /// with its own error, and that error wins over the undeclared-name rule.
    #[test]
    fn persona_context_in_an_external_step_is_refused_declared_or_not() {
        // Named and undeclared: the explicit refusal, not "does not declare".
        let e = run(
            &[(step("e", EXT, "ctx {persona_context}", &[], &[]), None)],
            &[],
        )
        .unwrap_err();
        assert_eq!(
            e,
            "step 'e': an external step cannot name or declare '{persona_context}': it always \
             renders empty at an external destination. Personalise an external step through its \
             field_requirements, which Gate 1 sees (decisions.id=937 point 2, items.id=882)"
        );
        assert!(!e.contains("does not declare"));
        // Named and declared: still refused.
        let e = run(
            &[(
                step("e", EXT, "ctx {persona_context}", &["persona_context"], &[]),
                None,
            )],
            &[],
        )
        .unwrap_err();
        assert!(
            e.contains("cannot name or declare '{persona_context}'"),
            "{e}"
        );
        // Declared only, template does not name it: refused too.
        let e = run(
            &[(step("e", EXT, "no tokens", &["persona_context"], &[]), None)],
            &[],
        )
        .unwrap_err();
        assert!(
            e.contains("cannot name or declare '{persona_context}'"),
            "{e}"
        );
        // Every external ceiling, and the flag in either position.
        for tier in [
            ExternalAccess::AnonymousRequired,
            ExternalAccess::AnonymousPreferred,
            ExternalAccess::Unrestricted,
        ] {
            let steps = [(step("e", tier, "{persona_context}", &[], &[]), None)];
            assert!(run(&steps, &[]).is_err(), "{tier:?}");
            assert!(run_closed(&steps, &[]).is_err(), "{tier:?} closed");
            assert!(run_open(&steps, &[]).is_err(), "{tier:?} open");
        }
        // A field_requirements entry of that name does not make it allowed.
        assert!(run(
            &[(
                step("e", EXT, "{persona_context}", &[], &["persona_context"],),
                None
            )],
            &[]
        )
        .is_err());
        // The first of several steps is the one named.
        let e = run(
            &[
                (step("ok", EXT, "no tokens", &[], &[]), None),
                (step("bad", EXT, "{persona_context}", &[], &[]), None),
            ],
            &[],
        )
        .unwrap_err();
        assert!(e.starts_with("step 'bad'"), "{e}");
    }

    /// A model-block expansion is an ordinary step with an external routing_tier and
    /// a requirement: the same rule covers it (it is is_external_for_lint).
    #[test]
    fn a_model_block_expansion_is_covered_through_is_external_for_lint() {
        let mut expanded = step("m", EXT, "Write. {persona_context}", &[], &[]);
        expanded.block_stable_id = None;
        {
            use crate::conductor::model_block::config::{
                Destination, Difficulty, ModelRange, ModelRequirement, ModelTaskType, OutputSize,
                QualityBar, QualityFloor, TaskNeed,
            };
            expanded.requirement = Some(ModelRequirement {
                block_stable_id: "fx".to_owned(),
                need: TaskNeed {
                    task_type: ModelTaskType::CreativeWriting,
                    difficulty: Difficulty::Low,
                    output_size: OutputSize::Short,
                },
                range: ModelRange {
                    quality_floor: QualityFloor {
                        min: QualityBar::Basic,
                        max: QualityBar::High,
                    },
                    highest_tier: EXT,
                    destinations: vec![Destination::HostedApi],
                },
                class_preference: None,
                rewrites: None,
                local_model: None,
            });
        }
        assert!(expanded.is_external_for_lint());
        let e = run(&[(expanded, None)], &[]).unwrap_err();
        assert!(
            e.contains("cannot name or declare '{persona_context}'"),
            "{e}"
        );
    }

    /// The refusal is placed before the undeclared-name rule in lint_with.
    #[test]
    fn the_persona_context_refusal_runs_before_the_declaration_rules() {
        let src = include_str!("declared_inputs.rs");
        let prod = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
        let lint = prod.split("pub(crate) fn lint_with(").nth(1).unwrap();
        let persona_at = lint.find("lint_persona_context(step)").unwrap();
        let step_at = lint.find("lint_step(step, &earlier").unwrap();
        let device_at = lint.find("lint_device_names(step, &device_taint)").unwrap();
        assert!(device_at < persona_at && persona_at < step_at);
    }

    #[test]
    fn a_local_step_needs_no_declaration() {
        assert!(run(
            &[
                (step("a", LOCAL, "x", &[], &[]), Some("v")),
                (
                    step("l", LOCAL, "{v} {persona_context} {anything}", &[], &[]),
                    None
                ),
            ],
            &[]
        )
        .is_ok());
    }

    #[test]
    fn a_declared_name_that_nothing_produces_fails() {
        let e = run(&[(step("e", EXT, "x", &["ghost"], &[]), None)], &[]).unwrap_err();
        assert!(e.contains("declared_inputs names 'ghost'"), "{e}");
        // A name produced only by a LATER step is not an earlier output.
        let e = run(
            &[
                (step("e", EXT, "x", &["later"], &[]), None),
                (step("b", LOCAL, "x", &[], &[]), Some("later")),
            ],
            &[],
        )
        .unwrap_err();
        assert!(e.contains("declared_inputs names 'later'"), "{e}");
        // A step's own output is not an earlier output either.
        let e = run(&[(step("e", EXT, "x", &["own"], &[]), Some("own"))], &[]).unwrap_err();
        assert!(e.contains("declared_inputs names 'own'"), "{e}");
        // A local step's declaration is still checked.
        let e = run(&[(step("l", LOCAL, "x", &["ghost"], &[]), None)], &[]).unwrap_err();
        assert!(e.contains("declared_inputs names 'ghost'"), "{e}");
    }

    #[test]
    fn an_undeclared_name_nothing_produces_reports_the_undeclared_message() {
        let e = run(
            &[(step("e", EXT, "{nobody_makes_this}", &[], &[]), None)],
            &[],
        )
        .unwrap_err();
        assert!(
            e.contains("does not declare") && e.contains("{nobody_makes_this}"),
            "{e}"
        );
    }

    #[test]
    fn a_bound_name_fails_unless_declared_and_has_its_own_message() {
        let steps =
            |declared: &[&str]| vec![(step("e", EXT, "turn: {turn_answer}", declared, &[]), None)];
        let e = run(&steps(&[]), &["turn_answer"]).unwrap_err();
        assert!(e.contains("turn-bound or session-bound"), "{e}");
        assert!(e.contains("{turn_answer}"), "{e}");
        // Declared: loads (with the interim invariant off). A bound name is a
        // valid thing to declare.
        assert!(run_open(&steps(&["turn_answer"]), &["turn_answer"]).is_ok());
        // Without the registry entry it is just an undeclared name.
        let e = run(&steps(&[]), &[]).unwrap_err();
        assert!(
            e.contains("does not declare") && !e.contains("session-bound"),
            "{e}"
        );
        // Declaring a name that is not registered and not produced fails.
        let e = run(&steps(&["turn_answer"]), &[]).unwrap_err();
        assert!(e.contains("declared_inputs names 'turn_answer'"), "{e}");
    }

    // -- items.id=886 -------------------------------------------------------

    #[test]
    fn an_output_var_that_is_a_bound_name_fails() {
        let e = run(
            &[(step("a", LOCAL, "x", &[], &[]), Some("case_context"))],
            bound_names(),
        )
        .unwrap_err();
        assert!(
            e.contains("step 'a'") && e.contains("output_var 'case_context'"),
            "{e}"
        );
        // A block row's output variable counts too.
        let mut block = step("qc", LOCAL, "", &[], &[]);
        block.block_stable_id = Some("cb-06".to_owned());
        let e = run(&[(block, Some("write_mode"))], bound_names()).unwrap_err();
        assert!(e.contains("output_var 'write_mode'"), "{e}");
        // Every registered name is refused, not just two.
        for n in bound_names() {
            assert!(
                run(&[(step("a", LOCAL, "x", &[], &[]), Some(n))], bound_names()).is_err(),
                "{n}"
            );
        }
        // Any other name is fine.
        assert!(run(
            &[(step("a", LOCAL, "x", &[], &[]), Some("case_summary"))],
            bound_names()
        )
        .is_ok());
    }

    /// A variable derived from a bound name counts as a bound name for the
    /// declared-inputs rule: naming it undeclared in an external step gets the
    /// bound-name message.
    #[test]
    fn a_tainted_variable_counts_as_a_bound_name_for_the_declared_inputs_rule() {
        let rows = |declared: &[&str]| {
            vec![
                (step("a", LOCAL, "{case_context}", &[], &[]), Some("echo1")),
                (step("e", EXT, "use {echo1}", declared, &[]), None),
            ]
        };
        let e = run_open(&rows(&[]), bound_names()).unwrap_err();
        assert!(
            e.contains("turn-bound or session-bound") && e.contains("{echo1}"),
            "{e}"
        );
        assert!(run_open(&rows(&["echo1"]), bound_names()).is_ok());
        // A variable no bound name reaches is an ordinary undeclared name.
        let clean = vec![
            (step("a", LOCAL, "{user_input}", &[], &[]), Some("plain")),
            (step("e", EXT, "use {plain}", &[], &[]), None),
        ];
        let e = run_open(&clean, bound_names()).unwrap_err();
        assert!(!e.contains("session-bound"), "{e}");
    }

    #[test]
    fn an_external_step_cannot_name_or_declare_a_store_name_while_the_invariant_is_closed() {
        let bound = bound_names();
        // Names it (declared, so the declared-inputs rule is satisfied).
        let e = run_closed(
            &[(
                step("e", EXT, "{case_context}", &["case_context"], &[]),
                None,
            )],
            bound,
        )
        .unwrap_err();
        assert!(
            e.contains("step 'e'") && e.contains("'case_context'") && e.contains("items.id=884"),
            "{e}"
        );
        // Declares it without naming it.
        let e = run_closed(
            &[(step("e", EXT, "no tokens", &["delta_context"], &[]), None)],
            bound,
        )
        .unwrap_err();
        assert!(
            e.contains("'delta_context'") && e.contains("items.id=884"),
            "{e}"
        );
        // Names a tainted variable.
        let rows = vec![
            (step("a", LOCAL, "{locked_intent}", &[], &[]), Some("echo1")),
            (step("e", EXT, "{echo1}", &["echo1"], &[]), None),
        ];
        let e = run_closed(&rows, bound).unwrap_err();
        assert!(e.contains("'echo1'") && e.contains("items.id=884"), "{e}");
        // Transitively: a second hop.
        let rows = vec![
            (step("a", LOCAL, "{locked_intent}", &[], &[]), Some("v1")),
            (step("b", LOCAL, "{v1}", &[], &[]), Some("v2")),
            (step("e", EXT, "{v2}", &["v2"], &[]), None),
        ];
        assert!(run_closed(&rows, bound).unwrap_err().contains("'v2'"));
        // Tainted through {previous_output} with no store name in its template.
        let rows = vec![
            (step("a", LOCAL, "{case_context}", &[], &[]), Some("v1")),
            (
                step("e", EXT, "{previous_output}", &["previous_output"], &[]),
                None,
            ),
        ];
        let e = run_closed(&rows, bound).unwrap_err();
        assert!(
            e.contains("'previous_output'") && e.contains("items.id=884"),
            "{e}"
        );
    }

    /// With the flag as it ships (true) the same declared store names load, and the
    /// declaration rule alone decides: undeclared is still refused.
    #[test]
    fn with_the_flag_true_a_declared_store_name_loads_and_an_undeclared_one_does_not() {
        let bound = bound_names();
        assert!(run(
            &[(
                step("e", EXT, "{case_context}", &["case_context"], &[]),
                None
            )],
            bound
        )
        .is_ok());
        assert!(run(
            &[(step("e", EXT, "no tokens", &["delta_context"], &[]), None)],
            bound
        )
        .is_ok());
        // A tainted variable, transitively, and through {previous_output}.
        let rows: Vec<(ActionDefinition, Option<&str>)> = vec![
            (step("a", LOCAL, "{locked_intent}", &[], &[]), Some("v1")),
            (step("b", LOCAL, "{v1}", &[], &[]), Some("v2")),
            (step("e", EXT, "{v2}", &["v2"], &[]), None),
        ];
        assert!(run(&rows, bound).is_ok());
        let rows: Vec<(ActionDefinition, Option<&str>)> = vec![
            (step("a", LOCAL, "{case_context}", &[], &[]), Some("v1")),
            (
                step("e", EXT, "{previous_output}", &["previous_output"], &[]),
                None,
            ),
        ];
        assert!(run(&rows, bound).is_ok());
        let e = run(&[(step("e", EXT, "{case_context}", &[], &[]), None)], bound).unwrap_err();
        assert!(
            e.contains("session-bound") && e.contains("without declaring"),
            "{e}"
        );
    }

    #[test]
    fn local_steps_and_untainted_external_steps_are_unaffected_by_the_invariant() {
        let bound = bound_names();
        // A LOCAL step may name and declare store names freely.
        assert!(run(
            &[(
                step(
                    "l",
                    LOCAL,
                    "{case_context} {write_mode}",
                    &["case_context"],
                    &[]
                ),
                None
            )],
            bound
        )
        .is_ok());
        // An external step that names nothing store-derived loads, even when
        // the Focus also has a tainted local step.
        let rows = vec![
            (step("a", LOCAL, "{case_context}", &[], &[]), Some("echo1")),
            (step("e", EXT, "{user_input}", &["user_input"], &[]), None),
        ];
        assert!(run(&rows, bound).is_ok());
    }

    #[test]
    fn the_flag_alone_decides_whether_a_declared_store_name_is_allowed() {
        let defs = vec![step("e", EXT, "{case_context}", &["case_context"], &[])];
        let vars: Vec<Option<String>> = vec![None];
        assert!(lint_with(&defs, &vars, bound_names(), false).is_err());
        assert!(lint_with(&defs, &vars, bound_names(), true).is_ok());
        // Undeclared is still refused when the invariant is off: the
        // declared-inputs rule is separate from the interim invariant.
        let undeclared = vec![step("e", EXT, "{case_context}", &[], &[])];
        let e = lint_with(&undeclared, &vars, bound_names(), true).unwrap_err();
        assert!(e.contains("session-bound"), "{e}");
    }

    #[test]
    fn a_step_after_a_block_cannot_name_the_blocks_variable_undeclared() {
        let mut block = step("qc", LOCAL, "", &[], &[]);
        block.block_stable_id = Some("cb-06".to_owned());
        let rows = |declared: &[&str]| {
            vec![
                (step("draft", LOCAL, "x", &[], &[]), Some("draft_output")),
                (block.clone(), Some("draft_quality_verdict")),
                (
                    step("e", EXT, "verdict: {draft_quality_verdict}", declared, &[]),
                    None,
                ),
            ]
        };
        let e = run(&rows(&[]), &[]).unwrap_err();
        assert!(
            e.contains("{draft_quality_verdict}") && e.contains("does not declare"),
            "{e}"
        );
        assert!(run(&rows(&["draft_quality_verdict"]), &[]).is_ok());
    }

    /// items.id=906: raw Library text never leaves in a prompt or a starter, whatever
    /// the store-name flag says, directly, through a derived variable or through
    /// {previous_output}. A local step reads it.
    #[test]
    fn raw_library_text_never_reaches_an_external_step_or_a_starter() {
        let bound = bound_names();
        let name = "library_sources_text";
        assert!(bound.contains(&name));
        let template = format!("{{{name}}}");
        let starter = |t: &str, decl: &[&str]| {
            let mut s = step("e", EXT, t, decl, &[]);
            s.block_stable_id = Some("cb-15".to_owned());
            s
        };
        assert!(run_open(&[(step("a", LOCAL, &template, &[], &[]), Some("v"))], bound).is_ok());
        let refused = |rows: &[(ActionDefinition, Option<&str>)]| {
            for e in [run(rows, bound), run_open(rows, bound)] {
                let e = e.unwrap_err();
                assert!(e.contains("text of the user's own documents"), "{e}");
            }
        };
        refused(&[(step("e", EXT, &template, &[name], &[]), None)]);
        refused(&[(step("e", EXT, "no tokens", &[name], &[]), None)]);
        refused(&[(starter(&template, &[name]), None)]);
        refused(&[
            (step("a", LOCAL, &template, &[], &[]), Some("v1")),
            (step("e", EXT, "{v1}", &["v1"], &[]), None),
        ]);
        refused(&[
            (step("a", LOCAL, &template, &[], &[]), Some("v1")),
            (
                step("e", EXT, "{previous_output}", &["previous_output"], &[]),
                None,
            ),
        ]);
    }

    /// items.id=924: the two DEVICE names. An external MODEL step may name and declare
    /// them as the flag ships (they are store-backed: declared, and the declaration rule
    /// still refuses one it names undeclared), a variable derived from one too, and a
    /// step that follows one by {previous_output}. A cb-15 STARTER is refused whatever
    /// the flag says, with its own explicit refusal (DeviceNameInStarter), for the name,
    /// a derived variable and {previous_output}.
    #[test]
    fn a_device_name_opens_to_an_external_model_step_and_stays_closed_to_a_starter() {
        let bound = bound_names();
        let starter = |template: &str, decl: &[&str]| {
            let mut s = step("e", EXT, template, decl, &[]);
            s.block_stable_id = Some("cb-15".to_owned());
            assert!(s.is_render_block());
            s
        };
        type Runner = fn(&[(ActionDefinition, Option<&str>)], &[&str]) -> Result<(), String>;
        let settings: [(&str, Runner); 3] =
            [("shipped", run), ("closed", run_closed), ("open", run_open)];
        for name in DEVICE_NAMES_NEVER_IN_STARTER {
            assert!(bound.contains(name), "{name} is a registered bound name");
            let template = format!("{{{name}}}");
            // An external model step, as the flag ships and open.
            for runner in [run as Runner, run_open] {
                assert!(runner(&[(step("e", EXT, &template, &[name], &[]), None)], bound).is_ok());
                let e = runner(&[(step("e", EXT, &template, &[], &[]), None)], bound).unwrap_err();
                assert!(
                    e.contains("does not declare") || e.contains("declared_inputs"),
                    "{e}"
                );
                assert!(!e.contains("hand-off starter"), "{e}");
                let chain = [
                    (step("a", LOCAL, &template, &[], &[]), Some("v1")),
                    (step("e", EXT, "{v1}", &["v1"], &[]), None),
                ];
                assert!(runner(&chain, bound).is_ok(), "derived: {name}");
                let via_previous = [
                    (step("a", LOCAL, &template, &[], &[]), Some("v1")),
                    (
                        step("e", EXT, "{previous_output}", &["previous_output"], &[]),
                        None,
                    ),
                ];
                assert!(
                    runner(&via_previous, bound).is_ok(),
                    "previous_output: {name}"
                );
            }
            // With the store-name invariant closed the store rule refuses it, as for any
            // store-backed name.
            assert!(run_closed(&[(step("e", EXT, &template, &[name], &[]), None)], bound).is_err());
            // A starter: refused whatever the flag says.
            for (setting, runner) in settings {
                let explicit = |e: &str| {
                    e.contains("step 'e'")
                        && e.contains("hand-off starter")
                        && e.contains("device's catalogued facts")
                        && e.contains("items.id=924")
                };
                let e = runner(&[(starter(&template, &[name]), None)], bound).unwrap_err();
                assert!(
                    explicit(&e) && e.contains(&format!("'{name}'")),
                    "{setting}: {e}"
                );
                let e = runner(&[(starter("no tokens", &[name]), None)], bound).unwrap_err();
                assert!(explicit(&e), "{setting}: {e}");
                let chain = [
                    (step("a", LOCAL, &template, &[], &[]), Some("v1")),
                    (starter("{v1}", &["v1"]), None),
                ];
                let e = runner(&chain, bound).unwrap_err();
                assert!(explicit(&e) && e.contains("'v1'"), "{setting}: {e}");
                // A LOCAL step may name it freely, and it is never a row's output.
                assert!(
                    runner(&[(step("a", LOCAL, &template, &[], &[]), Some("v"))], bound).is_ok()
                );
                let e =
                    runner(&[(step("a", LOCAL, "x", &[], &[]), Some(name))], bound).unwrap_err();
                assert!(
                    e.contains(&format!("output_var '{name}'")),
                    "{setting}: {e}"
                );
            }
        }
    }

    /// A pasted reply in the turn window is not device content: the device closure
    /// does not count user_input, so a Focus that ingests a reply can still name it in
    /// an external step (the flag is true).
    #[test]
    fn a_pasted_user_input_is_not_a_device_name() {
        let mut ingest = step("ing", LOCAL, "", &[], &[]);
        ingest.store_op = Some(crate::conductor::store_op::StoreOp {
            op: crate::conductor::store_op::Op::HandoffIngest,
            target: Some("reply".to_owned()),
            args: vec![],
        });
        let rows: [(ActionDefinition, Option<&str>); 2] = [
            (ingest, None),
            (step("e", EXT, "{user_input}", &["user_input"], &[]), None),
        ];
        let defs: Vec<ActionDefinition> = rows.iter().map(|(s, _)| s.clone()).collect();
        let vars: Vec<Option<String>> = vec![None, None];
        let taint = taint_closure_of(&defs, &vars, DEVICE_NAMES_NEVER_IN_STARTER, false);
        assert!(!taint.user_input && taint.actions.is_empty() && taint.vars.is_empty());
        assert!(lint_device_names(&defs[1], &taint).is_ok());
    }

    /// items.id=895 (pin test, handoff 632): the four per-pass artifact names are
    /// store-backed bound names. With the store-name invariant CLOSED (the setting
    /// this item flipped; run_closed) an external step may neither name nor declare
    /// one, and the name cannot be a row's output variable. With the flag as it ships
    /// (true) only the declaration rule decides (the next test).
    #[test]
    fn an_external_step_cannot_name_or_declare_an_artifact_name_while_the_invariant_is_closed() {
        let bound = bound_names();
        assert_eq!(
            crate::conductor::bound_spec::ARTIFACT_NAMES.len(),
            5,
            "the pin covers all five"
        );
        for name in crate::conductor::bound_spec::ARTIFACT_NAMES {
            assert!(bound.contains(&name), "{name} is a registered bound name");
            let template = format!("{{{name}}}");
            // Named and declared.
            let e =
                run_closed(&[(step("e", EXT, &template, &[name], &[]), None)], bound).unwrap_err();
            assert!(
                e.contains("step 'e'")
                    && e.contains(&format!("'{name}'"))
                    && e.contains("items.id=884"),
                "{e}"
            );
            // Declared without being named.
            let e = run_closed(&[(step("e", EXT, "no tokens", &[name], &[]), None)], bound)
                .unwrap_err();
            assert!(
                e.contains(&format!("'{name}'")) && e.contains("items.id=884"),
                "{e}"
            );
            // Named without being declared.
            assert!(run_closed(&[(step("e", EXT, &template, &[], &[]), None)], bound).is_err());
            // A LOCAL step may name it freely.
            assert!(
                run_closed(&[(step("a", LOCAL, &template, &[], &[]), Some("v"))], bound).is_ok()
            );
            // A step whose template is tainted by it is itself store-backed: an
            // external step that names the local step's output variable fails too.
            let chain = [
                (step("a", LOCAL, &template, &[], &[]), Some("v1")),
                (step("e", EXT, "{v1}", &["v1"], &[]), None),
            ];
            assert!(
                run_closed(&chain, bound).is_err(),
                "{name}: tainted variable in an external step"
            );
            // And the name cannot be a row's output variable.
            let e =
                run_closed(&[(step("a", LOCAL, "x", &[], &[]), Some(name))], bound).unwrap_err();
            assert!(e.contains(&format!("output_var '{name}'")), "{e}");
        }
    }

    /// With the invariant lifted (a parameter here, never in production) the
    /// declaration rule is what governs an artifact name in an external step.
    #[test]
    fn once_the_invariant_is_lifted_an_external_step_must_declare_an_artifact_name() {
        let bound = bound_names();
        for name in crate::conductor::bound_spec::ARTIFACT_NAMES {
            let template = format!("{{{name}}}");
            assert!(
                run_open(&[(step("e", EXT, &template, &[name], &[]), None)], bound).is_ok(),
                "{name}"
            );
            let e = run_open(&[(step("e", EXT, &template, &[], &[]), None)], bound).unwrap_err();
            assert!(
                e.contains(&format!("'{{{name}}}'")) && e.contains("declared_inputs"),
                "{e}"
            );
        }
    }

    /// items.id=897 (decisions.id=948 point 2): the launch names are ordinary
    /// store-backed bound names for an external step. As the flag ships (true) the
    /// declaration rule decides: an external step must declare one it names, and a
    /// row's output_var may never be one. None of them is a device name, and the
    /// closed device list is unchanged.
    #[test]
    fn an_external_step_must_declare_a_launch_name_it_names_and_none_is_a_device_name() {
        let bound = bound_names();
        for name in crate::conductor::bound_spec::LAUNCH_NAMES {
            assert!(bound.contains(&name), "{name} is a registered bound name");
            assert!(
                !DEVICE_NAMES_NEVER_IN_STARTER.contains(&name),
                "{name} must not be on the closed device list"
            );
            let template = format!("{{{name}}}");
            // Declared and named: allowed once the invariant is lifted, and as it ships.
            assert!(
                run_open(&[(step("e", EXT, &template, &[name], &[]), None)], bound).is_ok(),
                "{name}"
            );
            assert!(
                lint(&[(step("e", EXT, &template, &[name], &[]))], &[None]).is_ok(),
                "{name} declared, as shipped"
            );
            // Named without being declared: refused, naming the declaration rule.
            let e = run_open(&[(step("e", EXT, &template, &[], &[]), None)], bound).unwrap_err();
            assert!(
                e.contains(&format!("'{{{name}}}'")) && e.contains("declared_inputs"),
                "{e}"
            );
            // A LOCAL step may name it freely.
            assert!(run_open(&[(step("a", LOCAL, &template, &[], &[]), Some("v"))], bound).is_ok());
            // And the name cannot be a row's output variable.
            let e = run_open(&[(step("a", LOCAL, "x", &[], &[]), Some(name))], bound).unwrap_err();
            assert!(e.contains(&format!("output_var '{name}'")), "{e}");
        }
        // The closed device list is exactly the two device names (items.id=884) and
        // a launch name does not reach it by derivation: a variable a LOCAL step
        // derives from a launch name is not a device taint.
        assert_eq!(
            DEVICE_NAMES_NEVER_IN_STARTER,
            &["subject_context", "device_library_brief"]
        );
        let chain = [
            (step("a", LOCAL, "{document_type}", &[], &[]), Some("v1")),
            (step("e", EXT, "{v1}", &["v1"], &[]), None),
        ];
        if let Err(m) = run_open(&chain, bound) {
            assert!(
                !m.contains("device"),
                "a launch-derived variable is never refused as a device name: {m}"
            );
        }
    }

    // -- items.id=931: field_requirements of an external step ----------------------

    fn field_lint(
        template: &str,
        fields: &[&str],
        tier: ExternalAccess,
        prior_var: Option<&str>,
    ) -> Result<(), String> {
        let mut steps = Vec::new();
        if let Some(v) = prior_var {
            steps.push((step("p", LOCAL, "make", &[], &[]), Some(v)));
        }
        steps.push((step("s", tier, template, &[], fields), None));
        run_open(&steps, &[])
    }

    #[test]
    fn a_catalogue_field_named_in_the_template_passes() {
        assert!(field_lint("Role {job_title}", &["job_title"], EXT, None).is_ok());
    }

    #[test]
    fn a_name_outside_the_catalogue_is_refused() {
        let e = field_lint("Pay {income_range}", &["income_range"], EXT, None).unwrap_err();
        assert!(e.contains("income_range") && e.contains("catalogue"), "{e}");
    }

    #[test]
    fn a_declared_field_the_template_never_names_is_refused() {
        let e = field_lint("Hello", &["job_title"], EXT, None).unwrap_err();
        assert!(e.contains("does not name it"), "{e}");
    }

    #[test]
    fn a_field_equal_to_an_output_var_a_bound_name_or_a_system_token_is_refused() {
        // an output variable of ANY row
        let e = field_lint("Role {job_title}", &["job_title"], EXT, Some("job_title")).unwrap_err();
        assert!(e.contains("output variable"), "{e}");
        // a system token
        let e = field_lint("{user_input}", &["user_input"], EXT, None).unwrap_err();
        assert!(e.contains("system token"), "{e}");
        // a bound name
        let steps = vec![(
            step("s", EXT, "Role {job_title}", &[], &["job_title"]),
            None,
        )];
        let e = run_open(&steps, &["job_title"]).unwrap_err();
        assert!(
            e.contains("bound name") || e.contains("session or case"),
            "{e}"
        );
    }

    #[test]
    fn a_local_step_is_not_checked() {
        assert!(field_lint("Pay {income_range}", &["income_range"], LOCAL, None).is_ok());
    }
}
