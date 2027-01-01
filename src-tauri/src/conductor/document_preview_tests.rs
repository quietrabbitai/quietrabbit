// src-tauri/src/conductor/document_preview_tests.rs
//
// items.id=905 series C (task 202): the local preview.

use super::*;
use crate::conductor::model_block::document_type::registry;

fn shipped(id: &str) -> &'static DocumentType {
    registry().unwrap().document_type(id).unwrap()
}

/// Every shipped type has a sample, and its preview prompt renders with its own
/// default settings, with no token left and the sample's brief in it.
#[test]
fn every_shipped_type_has_a_sample_and_renders() {
    let reg = registry().unwrap();
    assert_eq!(samples().unwrap().len(), reg.types.len());
    for t in &reg.types {
        let step =
            render(&PreviewType::of(t, t), &t.settings, None).unwrap_or_else(|e| panic!("{e}"));
        let brief = &samples().unwrap()[&t.id].brief;
        assert!(step.prompt_template.contains(brief.as_str()), "{}", t.id);
        assert_eq!(step.routing_tier, ExternalAccess::LocalOnly, "{}", t.id);
    }
}

/// Task 230: every type also renders in the writing profile's wording, with that
/// wording's format note and the sample's brief.
#[test]
fn every_type_renders_in_the_writing_profiles_wording() {
    let card8 = crate::conductor::writing_profile::registry_for(
        crate::conductor::writing_profile::profiles().first(),
    )
    .unwrap();
    for t in &card8.types {
        let step = render(&PreviewType::of(t, t), &t.settings, Some(card8))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            step.prompt_template.contains(t.format_note.as_str()),
            "{}",
            t.id
        );
        assert!(step
            .prompt_template
            .contains(samples().unwrap()[&t.id].brief.as_str()));
    }
}

/// A moved setting changes the prompt, as it changes a run's draft.
#[test]
fn a_moved_setting_changes_the_prompt() {
    let t = shipped("cover_letter");
    let plain = render(&PreviewType::of(t, t), &t.settings, None).unwrap();
    let mut moved = t.settings.clone();
    moved.length = "short".to_owned();
    let short = render(&PreviewType::of(t, t), &moved, None).unwrap();
    assert_ne!(plain.prompt_template, short.prompt_template);
}

/// A custom type's preview has only the fields it keeps.
#[test]
fn a_custom_type_previews_only_the_fields_it_keeps() {
    let base = shipped("cover_letter");
    let keep_all = render(&PreviewType::of(base, base), &base.settings, None).unwrap();
    assert!(keep_all.prompt_template.contains("Corner Books"));
    assert!(keep_all.prompt_template.contains("12 Elm Row"));
    let mut mine = base.clone();
    mine.id = "c_000000000001".to_owned();
    mine.based_on = Some(base.id.clone());
    mine.context_fields = vec!["job_title".to_owned()];
    mine.sender = vec![SenderField::Name];
    let narrow = render(&PreviewType::of(&mine, base), &base.settings, None).unwrap();
    assert!(narrow.prompt_template.contains("Bookshop assistant"));
    assert!(
        !narrow.prompt_template.contains("Corner Books"),
        "employer left out"
    );
    assert!(
        !narrow.prompt_template.contains("12 Elm Row"),
        "address left out"
    );
    assert!(narrow.prompt_template.contains("Alex Morgan"));
}

struct Slow;

impl PreviewModel for Slow {
    fn write<'a>(
        &'a self,
        _model_id: &'a str,
        step: &'a ActionDefinition,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            Ok(format!("draft of {}", step.action_id))
        })
    }
}

/// One preview at a time: a newer one cancels the older, which says so.
#[tokio::test]
async fn a_newer_preview_cancels_the_older() {
    let t = shipped("personal_note");
    let step = render(&PreviewType::of(t, t), &t.settings, None).unwrap();
    let model = Slow;
    let first = write_preview(&model, "m", &step);
    let second = async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        write_preview(&model, "m", &step).await
    };
    let (a, b) = tokio::join!(first, second);
    assert_eq!(a, Err(PreviewError::Cancelled));
    assert_eq!(b, Ok("draft of preview".to_owned()));
    // And the next one runs.
    assert_eq!(
        write_preview(&model, "m", &step).await,
        Ok("draft of preview".to_owned())
    );
}

/// The preview reads nothing of the Persona and sends nothing hosted: this file
/// names no personal, outputs or messages store and no hosted client, and the
/// model is picked with hosted candidates off under a local_only ceiling.
#[test]
fn the_preview_reads_no_persona_data_and_stays_local() {
    let src = include_str!("document_preview.rs");
    let prod = src.split("#[cfg(test)]").next().unwrap();
    for banned in [
        "personal_store",
        "output_store",
        "message_store",
        "open_personal_db",
        "open_outputs_db",
        "hosted_client",
        "persona_context",
        "MemoryBroker",
    ] {
        assert!(!prod.contains(banned), "{banned}");
    }
    assert!(prod.contains("hosted_allowed: false"));
    assert_eq!(
        prod.matches("ceiling: ExternalAccess::LocalOnly").count(),
        3
    );
    assert_eq!(prod.matches("impl PreviewModel for").count(), 1);
}
