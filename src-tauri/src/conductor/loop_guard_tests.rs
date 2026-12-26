use std::cell::RefCell;

use super::*;
use crate::providers::types::GenerateOptions;

const LOOP: &str = "Dear Femi,\n\nWe are away from the second. Please water the tomatoes while we are away.\n\nPlease water the tomatoes while we are away. We are away from the second. Please water the tomatoes while we are away.";

fn request(prompt: &str) -> GenerateRequest {
    GenerateRequest {
        provider_id: None,
        model_id: "m".to_owned(),
        prompt: prompt.to_owned(),
        images: None,
        task_type: "draft_writing".to_owned(),
        stream: Some(false),
        options: Some(GenerateOptions {
            temperature: 0.2,
            top_p: 0.9,
            num_ctx: 4096,
            num_predict: 100,
        }),
    }
}

fn reply(content: &str) -> GenerateResponse {
    GenerateResponse {
        content: content.to_owned(),
        model: "m".to_owned(),
        prompt_token_count: 1,
        output_token_count: 1,
        latency_ms: 1.0,
        completion_status: CompletionStatus::Truncated,
    }
}

/// Runs the guard over scripted replies: what came out and each temperature asked.
async fn run(prompt: &str, replies: &[Result<&str, ()>]) -> (GenerateResponse, Vec<f64>) {
    let asked = RefCell::new(Vec::new());
    let out = without_loops(&request(prompt), ending_for(Some("personal_note")), |r| {
        let n = asked.borrow().len();
        asked.borrow_mut().push(r.options.unwrap().temperature);
        let next = replies[n].map(reply);
        async move { next }
    })
    .await
    .unwrap();
    (out, asked.into_inner())
}

#[test]
fn a_loop_is_found_at_its_first_repeat() {
    let at = first_repeat(LOOP).unwrap();
    assert!(LOOP[at..].trim_start().starts_with("Please water"));
    assert!(LOOP[..at].contains("Please water"));
}

#[test]
fn a_letter_that_rightly_repeats_a_phrase_is_not_a_loop() {
    // Two repeats of one sentence, short sentences over and over, and a long
    // document that returns to three of its sentences.
    for text in [
        "The sole came away after two months. They cost a lot. The sole came away after two months. They cost a lot.",
        "Thank you. Thank you. Thank you. Thank you. Thank you.",
    ] {
        assert_eq!(first_repeat(text), None, "{text}");
    }
    let mut long: String = (0..20)
        .map(|i| format!("This is point number {i} here. "))
        .collect();
    for i in 0..3 {
        long.push_str(&format!("This is point number {i} here. "));
    }
    assert_eq!(first_repeat(&long), None);
}

#[tokio::test]
async fn a_whole_reply_is_left_alone() {
    let (out, asked) = run("p", &[Ok("One good sentence of words.")]).await;
    assert_eq!(out.content, "One good sentence of words.");
    assert_eq!(asked, [0.2]);
}

#[tokio::test]
async fn a_loop_is_written_once_more_warmer() {
    let (out, asked) = run("p", &[Ok(LOOP), Ok("A fresh and whole note.")]).await;
    assert_eq!(out.content, "A fresh and whole note.");
    assert_eq!(asked, [0.2, RETRY_TEMPERATURE]);
}

#[tokio::test]
async fn a_second_loop_is_cut_and_ended() {
    let (out, asked) = run("p", &[Ok(LOOP), Ok(LOOP)]).await;
    assert_eq!(
        out.content,
        "Dear Femi,\n\nWe are away from the second. Please water the tomatoes while we are away.\n\nBest wishes,\n[Your name]"
    );
    assert_eq!(out.completion_status, CompletionStatus::default());
    assert_ne!(out.completion_status, CompletionStatus::Truncated);
    assert_eq!(asked.len(), 2);
    assert_eq!(first_repeat(&out.content), None);
}

#[tokio::test]
async fn a_failed_second_attempt_cuts_the_first() {
    let (out, _) = run("p", &[Ok(LOOP), Err(())]).await;
    assert!(out.content.ends_with("Best wishes,\n[Your name]"));
    assert_eq!(first_repeat(&out.content), None);
}

#[tokio::test]
async fn a_text_that_already_repeats_is_not_touched() {
    let (out, asked) = run(LOOP, &[Ok(LOOP)]).await;
    assert_eq!(out.content, LOOP);
    assert_eq!(asked.len(), 1);
}

#[test]
fn a_greeting_is_not_left_without_its_letter() {
    let text = "A first whole sentence here.\n\nDear Femi,\n\n";
    assert_eq!(trim(text, text.len(), None), "A first whole sentence here.");
}
