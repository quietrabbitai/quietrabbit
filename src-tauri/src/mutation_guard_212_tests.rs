// Handoff 28 task 212: one test for each privacy-rule mutation that no existing
// test noticed (main 5995cc97). Each names the mutation it catches; the survey
// table is task212-results-table.txt. Every value is invented.

/// The production part of a source file: the text before its test module.
fn production(src: &str) -> &str {
    src.split("#[cfg(test)]\nmod tests").next().unwrap()
}

/// H19 (conductor/privacy/gate3.rs, the high-risk check of a review that builds
/// outgoing text): if the check does not finish, the review blocks. It cannot be
/// made to fail from a test (it fails only when the blocking task panics), so the
/// error arm is pinned in the source: it must return a block, never go on with
/// the spans it has.
#[test]
fn h19_an_unfinished_high_risk_check_blocks_the_review() {
    let src = production(include_str!("conductor/privacy/gate3.rs"));
    let calls: Vec<&str> = src
        .split("with_high_risk(content_text, source_spans)")
        .skip(1)
        .collect();
    assert_eq!(calls.len(), 1, "one call of the high-risk check in gate3");
    let arm = calls[0].split("raised.as_slice()").next().unwrap();
    assert!(
        arm.trim_start().starts_with(".await {"),
        "the call's result is matched: {arm}"
    );
    let err = arm.split("Err(").nth(1).expect("an Err arm");
    let err = err.trim_start_matches(|c: char| c != '{');
    assert!(
        err.trim_start_matches('{')
            .trim_start()
            .starts_with("return pf_error_block("),
        "the Err arm returns a block: {err}"
    );
    for open in ["unwrap_or", ".ok()", "unwrap()", "Err(_) => source_spans"] {
        assert!(!arm.contains(open), "no way past the error: {open}");
    }
}
