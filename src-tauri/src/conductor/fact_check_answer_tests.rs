use super::*;
use crate::conductor::fact_check_chat::{examine, CheckRecord, Given};

fn record(draft: &str, user: &str) -> CheckRecord {
    let given = Given {
        user: vec![user],
        other: Vec::new(),
    };
    examine("o1", draft, &given, &[]).expect("something to ask")
}

fn answer(index: u32, choice: Choice, value: Option<&str>) -> CheckAnswer {
    CheckAnswer {
        index,
        choice,
        value: value.map(str::to_owned),
    }
}

/// The draft after answers, every removed sentence deleted.
fn applied(draft: &str, user: &str, answers: &[CheckAnswer]) -> String {
    plan(draft, &record(draft, user), answers).apply(draft, &[])
}

#[test]
fn a_swapped_value_leaves_every_other_byte() {
    let draft =
        "Dear Sir,\n\nThe drill broke on 13 March.  It cost $45,\n  and on 13 March it smoked.\n";
    let user = "My drill broke on 3 March. It cost $45.";
    assert_eq!(
        applied(draft, user, &[answer(0, Choice::Yours, None)]),
        draft.replace("13 March", "3 March")
    );
    let changed = plan(
        draft,
        &record(draft, user),
        &[answer(0, Choice::Yours, None)],
    )
    .changed;
    assert_eq!(changed, ["13 March → 3 March"]);
}

#[test]
fn a_value_is_never_swapped_inside_a_longer_one() {
    let draft = "I paid $4 first. Later I paid $45 and $400.";
    let user = "I paid $45 and $400.";
    let new = applied(draft, user, &[answer(0, Choice::Value, Some("$5"))]);
    assert_eq!(new, "I paid $5 first. Later I paid $45 and $400.");
}

#[test]
fn two_values_swap_at_once_without_touching_each_other() {
    let draft = "Pay $10 by 4 May. Pay $20 by 5 May.";
    let r = record(draft, "Ask them to pay.");
    let answers: Vec<CheckAnswer> = r
        .items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let to = match item.said.as_str() {
                "$10" => "$20",
                "$20" => "$10",
                "4 May" => "5 May",
                _ => "4 May",
            };
            answer(i as u32, Choice::Value, Some(to))
        })
        .collect();
    assert_eq!(answers.len(), 4);
    assert_eq!(
        plan(draft, &r, &answers).apply(draft, &[]),
        "Pay $20 by 5 May. Pay $10 by 4 May."
    );
}

#[test]
fn keep_changes_nothing_and_settles_the_item() {
    let draft = "I paid $45.";
    let mut r = record(draft, "Ask for a refund.");
    let p = plan(draft, &r, &[answer(0, Choice::Keep, None)]);
    assert_eq!(p.apply(draft, &[]), draft);
    assert!(p.changed.is_empty());
    p.settle(&mut r.items);
    assert_eq!(r.items[0].state, ItemState::Kept);
}

#[test]
fn an_answer_that_cannot_be_carried_out_is_left_out() {
    let draft = "I paid $45.";
    let r = record(draft, "Ask for a refund.");
    for bad in [
        answer(1, Choice::Remove, None),
        answer(0, Choice::Yours, None),
        answer(0, Choice::Value, None),
        answer(0, Choice::Value, Some("  ")),
        answer(0, Choice::Value, Some("$5\nand more")),
    ] {
        let p = plan(draft, &r, &[bad]);
        assert_eq!((p.answered(), p.apply(draft, &[])), (0, draft.to_owned()));
    }
    // A second answer about one item does not count.
    let p = plan(
        draft,
        &r,
        &[
            answer(0, Choice::Value, Some("$5")),
            answer(0, Choice::Remove, None),
        ],
    );
    assert_eq!(p.apply(draft, &[]), "I paid $5.");
    let mut settled = r.clone();
    settled.items[0].state = ItemState::Kept;
    assert_eq!(
        plan(draft, &settled, &[answer(0, Choice::Remove, None)]).answered(),
        0
    );
}

#[test]
fn a_removed_sentence_goes_and_the_rest_stays() {
    let user = "Ask for a refund.";
    let remove = [answer(0, Choice::Remove, None)];
    for (draft, want) in [
        (
            "I would like a refund. I paid $45. Thank you.",
            "I would like a refund. Thank you.",
        ),
        ("I paid $45. Thank you.", "Thank you."),
        ("Thank you. I paid $45.", "Thank you."),
        (
            "Hello.\n\nI paid $45.\n\nThank you.",
            "Hello.\n\nThank you.",
        ),
        ("Hello.\nI paid $45.\nThank you.", "Hello.\nThank you."),
        (
            "Mr. Lee, no. 4 costs $45 at 9 a.m. today. Thank you.",
            "Thank you.",
        ),
    ] {
        let r = record(draft, user);
        let i = r.items.iter().position(|i| i.said == "$45").unwrap() as u32;
        assert_eq!(
            applied(draft, user, &[answer(i, remove[0].choice, None)]),
            want,
            "{draft}"
        );
    }
}

#[test]
fn a_reworded_sentence_takes_only_its_own_place_with_the_swaps_done() {
    let draft = "Hello.\nI paid $45 on 13 March.\nBye.";
    let user = "Ask for a refund. It was 3 March.";
    let r = record(draft, user);
    let money = r.items.iter().position(|i| i.said == "$45").unwrap() as u32;
    let date = r.items.iter().position(|i| i.said == "13 March").unwrap() as u32;
    let p = plan(
        draft,
        &r,
        &[
            answer(money, Choice::Remove, None),
            answer(date, Choice::Yours, None),
        ],
    );
    assert_eq!(p.sentence_to_reword(draft, 0), "I paid $45 on 3 March.");
    assert_eq!(
        p.apply(draft, &[Some("I paid on 3 March.".to_owned())]),
        "Hello.\nI paid on 3 March.\nBye."
    );
    assert_eq!(p.apply(draft, &[None]), "Hello.\nBye.");
}

#[test]
fn a_rewording_is_refused_unless_it_only_takes_the_value_out() {
    let sentence = "I paid $45 to Ana on 3 March.";
    assert!(accept_rewrite(sentence, "I paid Ana on 3 March.", &["$45"]));
    for bad in [
        "",
        "I paid $45 to Ana on 3 March.",
        "I paid Ana.",
        "I paid on 3 March.",
        "I paid Ana $40 on 3 March.",
        "I paid Ana on 3 March.\nThank you.",
        "I paid Ana on 3 March at 5pm.",
        "I paid Ana on 3 March and I really must say that this was not at all good.",
    ] {
        assert!(!accept_rewrite(sentence, bad, &["$45"]), "{bad:?}");
    }
}

#[test]
fn the_rewording_model_is_shown_the_one_sentence() {
    let prompt = rewrite_prompt("I paid $45.", &["$45".to_owned()]);
    assert!(prompt.contains("\"$45\"") && prompt.ends_with("Sentence: I paid $45."));
}

#[test]
fn typed_answers_are_read_strictly() {
    let one = record("The drill broke on 13 March.", "It broke on 3 March.");
    let read = |text: &str| {
        read_typed(text, &one).map(|a| {
            a.into_iter()
                .map(|a| (a.choice, a.value))
                .collect::<Vec<_>>()
        })
    };
    for (text, choice, value) in [
        ("3 March", Choice::Yours, None),
        ("It was 3 March.", Choice::Yours, None),
        ("13 March", Choice::Keep, None),
        ("Keep it", Choice::Keep, None),
        ("Yes, that is right.", Choice::Keep, None),
        ("remove it", Choice::Remove, None),
        ("No, it's 5 March", Choice::Value, Some("5 March")),
    ] {
        assert_eq!(
            read(text),
            Some(vec![(choice, value.map(str::to_owned))]),
            "{text}"
        );
    }
    for text in [
        "yes",
        "no",
        "make it shorter",
        "3 March and make it shorter",
        "5 March please add that",
        "$45",
        "Keep it short",
        "remove the second paragraph",
        "",
    ] {
        assert_eq!(read(text), None, "{text}");
    }
}

#[test]
fn typed_answers_to_several_details_name_which() {
    let two = record(
        "The drill broke on 13 March. I paid $54.",
        "It broke on 3 March. I paid $45.",
    );
    let said = |a: Vec<CheckAnswer>| {
        a.into_iter()
            .map(|a| (two.items[a.index as usize].said.clone(), a.choice))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        said(read_typed("3 March; $54", &two).unwrap()),
        [
            ("13 March".to_owned(), Choice::Yours),
            ("$54".to_owned(), Choice::Keep)
        ]
    );
    assert_eq!(read_typed("keep them", &two).unwrap().len(), 2);
    // Which one is meant cannot be told.
    assert_eq!(read_typed("keep it", &two), None);
    assert_eq!(read_typed("remove it", &two), None);
    assert_eq!(read_typed("5 March", &two), None);
    assert_eq!(read_typed("3 March; 3 March", &two), None);
}

/// items.id=908: a value is taken out whole. Seen in the app: "Remove it" on
/// "15 April" left "by the 15th".
#[test]
fn a_rewording_that_keeps_part_of_the_removed_value_is_refused() {
    for (sentence, said, bad, good) in [
        (
            "Please reply by 15 April.",
            "15 April",
            vec![
                "Please reply by the 15th.",
                "Please reply by the fifteenth.",
                "Please reply in April.",
                "Please reply by mid-Apr.",
            ],
            "Please reply soon.",
        ),
        (
            "Please reply by 2 May.",
            "2 May",
            vec!["Please reply in May.", "Please reply by the second."],
            "Please reply soon.",
        ),
        (
            "Please call at 3 pm.",
            "3 pm",
            vec![
                "Please call at 3.",
                "Please call at three o'clock.",
                "Please call at 15.",
            ],
            "Please call.",
        ),
        (
            "Please refund the £45.",
            "£45",
            vec!["Please refund the 45.", "Please refund the forty-five."],
            "Please refund me.",
        ),
        (
            "I spoke to Mr Quennell about it.",
            "Mr Quennell",
            vec!["I spoke to Quennell about it."],
            "I spoke to someone about it.",
        ),
        (
            "I live at 14 Alder Road today.",
            "14 Alder Road",
            vec!["I live on Alder Road today.", "I live at number 14 today."],
            "I live on that road today.",
        ),
        (
            "It is order LX-2093 from you.",
            "LX-2093",
            vec!["It is order 2093 from you."],
            "It is an order from you.",
        ),
        (
            "Wait for a week.",
            "a week",
            vec!["Wait for a week or so."],
            "Wait.",
        ),
        (
            "Please reply by 15/05.",
            "15/05",
            vec!["Please reply in May."],
            "Please reply soon.",
        ),
        (
            "Call at 15:00 about the 3 shifts.",
            "15:00",
            vec!["Call at 3 about the 3 shifts."],
            "Call about the 3 shifts.",
        ),
    ] {
        for bad in bad {
            assert!(!accept_rewrite(sentence, bad, &[said]), "{bad:?}");
        }
        assert!(accept_rewrite(sentence, good, &[said]), "{good:?}");
    }
}

/// items.id=908: what the user gave elsewhere in the sentence stays, and stays
/// sayable.
#[test]
fn a_value_stated_elsewhere_in_the_sentence_is_no_reason_to_refuse() {
    let sentence = "I wrote on 8 April and expect a reply by 15 April.";
    let said = ["15 April"];
    assert!(accept_rewrite(
        sentence,
        "I wrote on 8 April and expect a reply.",
        &said
    ));
    for bad in [
        "I wrote and expect a reply.",
        "I wrote on 8 April and expect a reply by the 15th.",
        "I wrote on 8 April and expect a reply in April.",
    ] {
        assert!(!accept_rewrite(sentence, bad, &said), "{bad:?}");
    }
    // Two values taken out of one sentence are judged together.
    let both = "I paid Ana $45 on 3 March.";
    assert!(accept_rewrite(both, "I paid Ana.", &["$45", "3 March"]));
}
