use sqlx::sqlite::SqliteConnectOptions;
use sqlx::ConnectOptions;

use super::*;

fn figures(eval_count: u64, eval_ms: u64, load_ms: u64) -> OllamaFigures {
    OllamaFigures {
        eval_count: Some(eval_count),
        eval_duration_ns: Some(eval_ms * 1_000_000),
        prompt_eval_count: Some(100),
        prompt_eval_duration_ns: Some(200_000_000),
        load_duration_ns: Some(load_ms * 1_000_000),
    }
}

fn sample(tokens_per_s: u64) -> SpeedSample {
    // 100 tokens at the given rate.
    SpeedSample {
        eval_count: 100,
        eval_us: 100_000_000 / tokens_per_s,
        prompt_eval_count: 100,
        prompt_eval_us: 200_000,
        load_us: 3_000,
    }
}

#[test]
fn the_done_line_gives_all_five_figures() {
    let line = serde_json::json!({"done": true, "eval_count": 40, "eval_duration": 2_000_000_000u64,
        "prompt_eval_count": 12, "prompt_eval_duration": 30_000_000u64,
        "load_duration": 1_500_000_000u64});
    let f = OllamaFigures::from_done_line(&line);
    assert_eq!(
        f,
        OllamaFigures {
            eval_count: Some(40),
            eval_duration_ns: Some(2_000_000_000),
            prompt_eval_count: Some(12),
            prompt_eval_duration_ns: Some(30_000_000),
            load_duration_ns: Some(1_500_000_000),
        }
    );
    let s = f.sample().unwrap();
    assert_eq!(<[u64; 5]>::from(s), [40, 2_000_000, 12, 30_000, 1_500_000]);
}

#[test]
fn a_call_with_too_few_tokens_or_no_reply_time_gives_no_sample() {
    assert!(figures(MIN_TIMED_TOKENS - 1, 100, 0).sample().is_none());
    assert!(figures(MIN_TIMED_TOKENS, 100, 0).sample().is_some());
    assert!(figures(50, 0, 0).sample().is_none());
    assert!(OllamaFigures {
        eval_count: Some(50),
        ..Default::default()
    }
    .sample()
    .is_none());
    assert!(OllamaFigures::default().sample().is_none());
}

#[test]
fn the_window_keeps_the_newest_twenty() {
    let mut samples = Vec::new();
    for rate in 1..=25 {
        samples = push(samples, sample(rate * 10));
    }
    assert_eq!(samples.len(), WINDOW);
    assert_eq!(samples[0], sample(60), "the five oldest are gone");
    assert_eq!(samples[WINDOW - 1], sample(250));
}

#[test]
fn encode_and_decode_round_trip_and_stay_under_the_column_cap() {
    let worst = SpeedSample {
        eval_count: MAX_FIGURE,
        eval_us: MAX_FIGURE,
        prompt_eval_count: MAX_FIGURE,
        prompt_eval_us: MAX_FIGURE,
        load_us: MAX_FIGURE,
    };
    let full = vec![worst; WINDOW];
    let text = encode(&full);
    assert!(text.len() <= 4096, "{} characters", text.len());
    assert_eq!(decode(&text), full);
    // Over-large figures from Ollama are capped before they are stored.
    let huge = OllamaFigures {
        eval_count: Some(u64::MAX),
        eval_duration_ns: Some(u64::MAX),
        prompt_eval_count: Some(u64::MAX),
        prompt_eval_duration_ns: Some(u64::MAX),
        load_duration_ns: Some(u64::MAX),
    };
    assert_eq!(huge.sample(), Some(worst));
}

#[test]
fn an_unreadable_or_other_version_value_is_no_samples() {
    for text in [
        "",
        "[1]",
        "{\"v\":2,\"s\":[]}",
        "{\"v\":1,\"s\":[[1,2,3]]}",
        "nonsense",
    ] {
        assert!(decode(text).is_empty(), "{text}");
    }
    // A stored value longer than the window (written by hand) is cut to it.
    let long = format!(
        "{{\"v\":1,\"s\":[{}]}}",
        vec!["[100,1000000,0,0,0]"; 30].join(",")
    );
    assert_eq!(decode(&long).len(), WINDOW);
}

#[test]
fn the_speed_is_the_median_and_the_range_the_quartiles() {
    assert_eq!(summarize(&[]), None);
    let one = summarize(&[sample(20)]).unwrap();
    assert_eq!(one.samples, 1);
    assert!((one.reply_median - 20.0).abs() < 1e-3);
    assert_eq!(one.reply_low, one.reply_high);

    // 10, 20, 30, 40, 1000: one outlier does not move the median.
    let rates = [10, 20, 30, 40, 1000];
    let samples: Vec<_> = rates.iter().map(|r| sample(*r)).collect();
    let s = summarize(&samples).unwrap();
    assert!((s.reply_median - 30.0).abs() < 1e-3, "{s:?}");
    assert!((s.reply_low - 20.0).abs() < 1e-3, "{s:?}");
    assert!((s.reply_high - 40.0).abs() < 1e-3, "{s:?}");

    // An even count takes the mean of the two middle values.
    let even: Vec<_> = [10, 20, 30, 40].iter().map(|r| sample(*r)).collect();
    assert!((summarize(&even).unwrap().reply_median - 25.0).abs() < 1e-3);

    // The prompt rate: 100 tokens in 200 ms.
    assert!((s.prompt_median.unwrap() - 500.0).abs() < 1e-3);
}

#[test]
fn only_a_real_load_counts_as_the_load_time() {
    let warm = figures(100, 1000, 3).sample().unwrap();
    let cold_a = figures(100, 1000, 2_000).sample().unwrap();
    let cold_b = figures(100, 1000, 4_000).sample().unwrap();
    assert_eq!(summarize(&[warm, warm]).unwrap().load_ms, None);
    assert_eq!(
        summarize(&[warm, cold_a, warm, cold_b]).unwrap().load_ms,
        Some(3_000)
    );
    let edge = figures(100, 1000, COLD_LOAD_MS).sample().unwrap();
    assert_eq!(summarize(&[edge]).unwrap().load_ms, Some(COLD_LOAD_MS));
    let below = figures(100, 1000, COLD_LOAD_MS - 1).sample().unwrap();
    assert_eq!(summarize(&[below]).unwrap().load_ms, None);
}

async fn keys_conn() -> sqlx::SqliteConnection {
    let mut conn = SqliteConnectOptions::new()
        .filename(":memory:")
        .connect()
        .await
        .unwrap();
    crate::persistence::migrations::run_migrations(&mut conn, "keys", None)
        .await
        .unwrap();
    conn
}

#[tokio::test]
async fn samples_add_up_per_model_in_the_keys_database() {
    let mut conn = keys_conn().await;
    let a = LibraryModelName::parse("llama3.2:3b").unwrap();
    let b = LibraryModelName::parse("qwen2.5:7b").unwrap();
    for rate in [10, 20, 30] {
        add_sample_conn(&mut conn, &a, sample(rate)).await.unwrap();
    }
    add_sample_conn(&mut conn, &b, sample(50)).await.unwrap();
    let all = read_all_conn(&mut conn).await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].0, "llama3.2:3b");
    assert_eq!(all[0].1.samples, 3);
    assert!((all[0].1.reply_median - 20.0).abs() < 1e-3);
    assert_eq!(all[1].1.samples, 1);
    for _ in 0..30 {
        add_sample_conn(&mut conn, &a, sample(40)).await.unwrap();
    }
    let all = read_all_conn(&mut conn).await;
    assert_eq!(all[0].1.samples, WINDOW, "the window never grows past 20");
}

#[tokio::test]
async fn a_damaged_stored_value_starts_the_window_again() {
    let mut conn = keys_conn().await;
    let a = LibraryModelName::parse("llama3.2:3b").unwrap();
    user_local_model_store::speed_put_conn(&mut conn, &a, "not json", chrono::Utc::now())
        .await
        .unwrap();
    assert!(read_all_conn(&mut conn).await.is_empty());
    add_sample_conn(&mut conn, &a, sample(10)).await.unwrap();
    let all = read_all_conn(&mut conn).await;
    assert_eq!(all[0].1.samples, 1);
}

#[tokio::test]
async fn record_with_no_session_or_no_sample_writes_nothing() {
    // No key: returns before any database is opened (a user id that has no
    // data directory would otherwise fail and log).
    record("no-such-user", "", "llama3.2:3b", &figures(100, 1000, 0)).await;
    // No sample: the same.
    record(
        "no-such-user",
        "00",
        "llama3.2:3b",
        &OllamaFigures::default(),
    )
    .await;
}

/// The module computes and stores numbers: no log line may print a model name
/// as given (pin_set::log_name decides).
#[test]
fn no_log_line_prints_a_model_name_as_given() {
    let src = include_str!("model_speed.rs");
    let prod = &src[..src.find("#[cfg(test)]").unwrap()];
    for (i, line) in prod.lines().enumerate() {
        if line.contains("log::") {
            let call: String = prod.lines().skip(i).take(4).collect();
            assert!(
                !call.contains("model)") || call.contains("log_name(model)"),
                "line {}: {call}",
                i + 1
            );
        }
    }
}

/// Task 229: samples speak only for the weights they were measured on. When a
/// model's pin is not the one its samples were taken under (an app update pins
/// new weights under the same tag, or a compiled pin now covers a name the user
/// had added), it has no speed until its own window starts again.
#[tokio::test]
async fn samples_of_other_weights_never_speak_for_the_model() {
    let mut conn = keys_conn().await;
    let a = LibraryModelName::parse("gemma4:12b-it-q4_K_M").unwrap();
    let other = "ab".repeat(32);
    for stored in [
        format!(r#"{{"v":1,"p":"{other}","s":[[100,5000000,100,200000,3000]]}}"#),
        // Taken under no pin at all.
        r#"{"v":1,"s":[[100,5000000,100,200000,3000]]}"#.to_owned(),
    ] {
        user_local_model_store::speed_put_conn(&mut conn, &a, &stored, chrono::Utc::now())
            .await
            .unwrap();
        assert!(
            read_all_conn(&mut conn).await.is_empty(),
            "other weights gave a speed: {stored}"
        );
        add_sample_conn(&mut conn, &a, sample(10)).await.unwrap();
        let all = read_all_conn(&mut conn).await;
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].1.samples, 1, "the window starts again");
        assert!((all[0].1.reply_median - 10.0).abs() < 1e-3);
    }
}
