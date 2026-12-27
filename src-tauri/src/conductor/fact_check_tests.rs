// items.id=908: the table of same and changed pairs (user's words, draft's words),
// British and American dates included. SAME also covers the pairs that are unclear
// and therefore silent.

use super::*;

const SAME: bool = false;
const CHANGED: bool = true;

const PAIRS: &[(&str, &str, bool)] = &[
    ("3 March", "3rd March", SAME),
    ("3 March", "March 3", SAME),
    ("3 March", "the 3rd of March", SAME),
    ("10 March", "March 10th", SAME),
    ("3 March", "13 March", CHANGED),
    ("3 March", "3 May", CHANGED),
    ("March 3", "13 March", CHANGED),
    ("3 March 2026", "3 March", SAME),
    ("3 March", "3 March 2023", CHANGED),
    ("14/06", "14 June", SAME),
    ("06/14", "14 June", SAME),
    ("2026-06-14", "14 June 2026", SAME),
    ("14/06/2026", "14 June 2025", CHANGED),
    ("3/4", "3 April", SAME),
    ("3/4", "4 March", SAME),
    ("3/4", "5 April", CHANGED),
    ("03/04/2026", "3 April 2026", SAME),
    ("noon", "12 pm", SAME),
    ("12:00", "noon", SAME),
    ("1pm", "13:00", SAME),
    ("1 p.m.", "1pm", SAME),
    ("noon", "1pm", CHANGED),
    ("6pm", "6am", CHANGED),
    ("at 18:30", "6.30pm", SAME),
    ("6:30", "6.30pm", SAME),
    ("6:30pm", "6:15pm", CHANGED),
    ("midnight", "12 am", SAME),
    ("11pm", "after 11 pm", SAME),
    ("9am", "10am", CHANGED),
    ("£59", "59 pounds", SAME),
    ("£59", "£59.00", SAME),
    ("62.50", "£62.50", SAME),
    ("2,100", "£2100", SAME),
    ("£59", "£95", CHANGED),
    ("£59", "$59", CHANGED),
    ("150 euros", "€150", SAME),
    ("150 euros", "150 pounds", CHANGED),
    ("£900", "£9,000", CHANGED),
    ("400 pounds", "£400", SAME),
    ("£35", "£53", CHANGED),
    ("two late shifts", "2 late shifts", SAME),
    ("two late shifts", "three late shifts", CHANGED),
    ("three weeks", "3 weeks", SAME),
    ("three weeks", "three days", CHANGED),
    ("a week", "one week", SAME),
    ("two weeks", "14 days", SAME),
    ("eight months", "8 months", SAME),
    ("eight months", "eighteen months", CHANGED),
    ("10 children", "ten children", SAME),
    ("10 children", "12 children", CHANGED),
    ("3 March", "13 employees", CHANGED),
    ("7 years", "seven years", SAME),
    ("two years", "three years", CHANGED),
    ("after 11", "11pm", SAME),
    ("after 11", "10pm", CHANGED),
    ("07700 900412", "07700900412", SAME),
    ("07700 900412", "+44 7700 900412", SAME),
    ("07700 900412", "07700 900421", CHANGED),
    ("42 Cobden Street", "42 Cobden St", SAME),
    ("42 Cobden Street", "24 Cobden Street", CHANGED),
    ("42 Cobden Street", "42 Cobden Road", CHANGED),
    ("SW1A 1AA", "SW1A1AA", SAME),
    ("order TM-4471", "TM-4471", SAME),
    ("order TM-4471", "TM-4417", CHANGED),
    ("serial 8X4471", "8X4471", SAME),
    ("serial 8X4471", "8X4417", CHANGED),
    ("number 42", "No. 42", SAME),
    ("number 42", "number 24", CHANGED),
    ("Monday", "Tuesday", CHANGED),
    ("on Saturday", "Saturday", SAME),
    ("in October", "November", CHANGED),
    ("3 October", "in October", SAME),
    ("Priya covered", "Dear Priya,", SAME),
    ("Priya covered", "Dear Prya Shah,", CHANGED),
    ("a note to Sam", "Dear Sam, I hope you meet Tom.", CHANGED),
    ("Toolmart", "Toolmart's policy", SAME),
    ("SkyWays emailed", "Dear Sky Ways,", SAME),
    ("for Northgate Logistics", "to Northgate Logistics.", SAME),
    ("I want my money back", "[Your Address]\n[Date]", SAME),
    ("no hot water", "1. Heat the water.\n2. Wait.", SAME),
    ("any time", "We are open 24/7.", SAME),
    ("error E15", "error E16", CHANGED),
    ("error E15", "Error E15", SAME),
    ("see you", "Have a nice day.", SAME),
    ("broke after a week", "after a month", CHANGED),
    ("she turns 7", "her 7th birthday", SAME),
    ("a 7th party", "seven children", SAME),
    ("two kids", "2 children", SAME),
];

#[test]
fn the_table_of_same_and_changed_pairs() {
    assert!(PAIRS.len() >= 60);
    let wrong: Vec<String> = PAIRS
        .iter()
        .filter_map(|(user, draft, changed)| {
            let found = check(draft, &[user]);
            (found.is_empty() == *changed).then(|| format!("{user:?} / {draft:?}: {found:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn said(draft: &str, user: &str) -> Vec<(FactKind, String, Option<String>)> {
    check(draft, &[user])
        .into_iter()
        .map(|f| (f.kind, f.said, f.yours))
        .collect()
}

#[test]
fn a_changed_value_names_the_users_own_only_when_one_is_left() {
    assert_eq!(
        said("It was 13 March.", "I bought it on 3 March."),
        [(FactKind::Date, "13 March".into(), Some("3 March".into()))]
    );
    // Two of the user's dates are unused: which one it replaced is unknown.
    assert_eq!(
        said("It was 13 March.", "Bought 3 March, broke 10 March."),
        [(FactKind::Date, "13 March".into(), None)]
    );
    // The user's date is in the draft, so the second one is new.
    assert_eq!(
        said("Bought 3 March, sent 9 May.", "I bought it on 3 March."),
        [(FactKind::Date, "9 May".into(), None)]
    );
    assert_eq!(
        said("Dear Prya,", "A note to Priya."),
        [(FactKind::Name, "Prya".into(), Some("Priya".into()))]
    );
}

#[test]
fn a_finding_holds_every_place_it_is_stated() {
    let draft = "Sent to 123 Main Street. Café: 123 Main Street, on £59.";
    let found = check(draft, &["I paid £59."]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, FactKind::Address);
    assert_eq!(found[0].spans.len(), 2);
    for span in &found[0].spans {
        assert_eq!(&draft[span.clone()], "123 Main Street");
    }
}

#[test]
fn earlier_turns_and_every_allowed_text_count() {
    let allowed = ["I moved out on 2 May.", "The deposit was £900."];
    assert!(check("I moved out on 2 May and paid £900.", &allowed).is_empty());
}

#[test]
fn facts_the_user_gave_and_the_draft_left_out() {
    let given = ["Order TM-4471, bought 3 March for £59. My number is 07700 900412."];
    assert_eq!(
        missing("I bought it on 3 March.", &given),
        ["TM-4471", "£59", "07700 900412"]
    );
    assert!(missing("It has been 14 days.", &["It has been 2 weeks."]).is_empty());
    assert!(missing("Order TM-4471, 3 March, £59, +44 7700 900412.", &given).is_empty());
}

#[test]
fn hostile_text_is_read_without_panic() {
    for text in [
        "",
        "’s ’s",
        "99999999999999999999999999 pounds",
        "£99999999999999999999",
        "31/31/31",
        "Ünïcode Näme’s 1,2,3,4 weeks — 25:99",
        "[unclosed 3 March",
    ] {
        check(text, &[text]);
        missing(text, &[text]);
        check(text, &[]);
    }
}

/// A comma or full stop after a value is punctuation, never part of it: the words
/// are shown to the user and swapped in the draft.
#[test]
fn a_value_ends_before_the_punctuation_after_it() {
    let said: Vec<String> = check("Pay $45, then 3 days, then 12.", &["Nothing."])
        .into_iter()
        .map(|f| f.said)
        .collect();
    assert_eq!(said, ["$45", "3 days", "12"]);
    assert_eq!(missing("None.", &["I paid $1, $2."]), ["$1", "$2"]);
}

/// Seen in the measurement: a greeting is not a name the user failed to give.
#[test]
fn a_plural_greeting_is_not_a_name() {
    assert!(check("Dear Sirs,\n\nPlease repair it.", &["Please repair it."]).is_empty());
}

/// items.id=908: how often, said another way, is the same fact.
#[test]
fn once_twice_and_three_times_are_the_numbers_they_say() {
    for (draft, user) in [
        (
            "It did not come on two separate days.",
            "The bus did not come twice.",
        ),
        ("It failed on two separate occasions.", "It failed twice."),
        (
            "In two instances it did not arrive.",
            "It did not arrive twice.",
        ),
        ("It failed two times.", "It failed twice."),
        ("It failed on three occasions.", "It failed thrice."),
        ("It failed one time.", "It failed once."),
        ("It failed three times.", "It failed three."),
    ] {
        assert!(
            check(draft, &[user]).is_empty(),
            "{draft:?} {:?}",
            check(draft, &[user])
        );
    }
    // A number the user did not give stays one.
    for (draft, user) in [
        ("I have two dogs.", "I was charged twice."),
        ("I waited two weeks.", "I was charged twice."),
        ("It failed two times.", "It failed."),
        ("It failed on two occasions.", "It failed three times."),
        ("It failed three times.", "It failed twice."),
        ("I paid £2.", "I was charged twice."),
        ("I rang one time.", "Call me when you can."),
    ] {
        assert_eq!(check(draft, &[user]).len(), 1, "{draft:?}");
    }
}

#[test]
fn a_count_of_times_said_as_one_word_is_not_missing() {
    assert!(missing("It happened twice.", &["It happened two times."]).is_empty());
    assert_eq!(
        missing("It happened.", &["It happened two times."]),
        ["two times"]
    );
}

/// items.id=908: the words a letter greets a stranger with are not a name.
#[test]
fn a_greeting_word_is_not_a_name() {
    for draft in [
        "Dear Neighbours,",
        "Hi Neighbors,",
        "Dear Person Reading This,",
        "To the Person Reading,",
    ] {
        assert!(check(draft, &["Write a note."]).is_empty(), "{draft:?}");
    }
    // Outside a greeting the same words are read as before, and a name in one is
    // still a name.
    for draft in [
        "I watch Neighbours every day.",
        "Dear Quennell,",
        "Dear Person Quennell,",
        "I spoke to Person Reading.",
    ] {
        assert_eq!(check(draft, &["Write a note."]).len(), 1, "{draft:?}");
    }
}
