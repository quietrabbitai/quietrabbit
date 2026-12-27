use super::*;

fn from(model: Option<&str>, messages: &[&str]) -> Option<String> {
    let messages: Vec<String> = messages.iter().map(|m| (*m).to_owned()).collect();
    recipient(model, &messages)
}

#[test]
fn an_employer_the_request_names_is_found() {
    for (request, name) in [
        (
            "Cover letter for a delivery driver job with Swiftway. I know the area.",
            "Swiftway",
        ),
        (
            "Application to volunteer at the Fairfield food bank.",
            "Fairfield food bank",
        ),
        (
            "Cover letter for the receptionist post at Oakwell Dental.",
            "Oakwell Dental",
        ),
        (
            "I'm applying to Brindle & Sons for an apprentice position.",
            "Brindle & Sons",
        ),
        (
            "Cover letter to the manager of Rosewood Bakery.",
            "Rosewood Bakery",
        ),
        (
            "Cover letter asking Audiopoint for a job in their repair shop.",
            "Audiopoint",
        ),
        (
            "I'd like to work for Pennine Outdoor as a sales assistant.",
            "Pennine Outdoor",
        ),
        (
            "Application for the library job advertised by Calder Council.",
            "Calder Council",
        ),
        (
            "Meadowfield Vets are looking for a kennel assistant.",
            "Meadowfield Vets",
        ),
        (
            "I want to volunteer with Riverside Youth Club on Fridays.",
            "Riverside Youth Club",
        ),
        (
            "Cover letter for a barista job. The cafe is called The Copper Kettle.",
            "Copper Kettle",
        ),
        (
            "Can you write a covering letter for Thornbury Butchers?",
            "Thornbury Butchers",
        ),
        (
            "Cover letter for the Saturday job in Hartley's Hardware.",
            "Hartley's Hardware",
        ),
        (
            "My current employer is Morton Foods but I want a role at Denby Dairies.",
            "Denby Dairies",
        ),
        (
            "I used to work at Tesco. Cover letter for a job at Hollis Garden Centre.",
            "Hollis Garden Centre",
        ),
        ("A job at Norvik and I have studied engineering.", "Norvik"),
    ] {
        assert_eq!(from(None, &[request]).as_deref(), Some(name), "{request}");
    }
}

#[test]
fn a_name_that_is_not_the_employer_is_never_taken() {
    for request in [
        "Cover letter for a delivery driver job. I know the area well.",
        "I worked at Halden Insurance for five years.",
        "I studied horticulture at Myerscough College.",
        "My name is Sam Okafor and I want a shop job.",
        "I used to wash up at The Blue Anchor and before that at Greggs.",
        "My current job is at Fairfield Library and I want to volunteer at a food bank.",
        "My old boss at Carlton Couriers, Mr Iqbal, will give a reference.",
        "I volunteer at Shelter and want a paid job.",
        "I am a student at Hallam University and need bar work in Sheffield.",
        "Cover letter for a Customer Service Advisor position. I have good English and Polish.",
        "Cover letter for a job as a driver for a supermarket.",
        "Application to Assistant Manager.",
        "I want a job with Swiftway or a job with Norvik.",
        "Cover letter for work at Christmas.",
        "Cover letter for Sam Okafor.",
        "Cover letter for a driving job in Preston.",
    ] {
        assert_eq!(from(None, &[request]), None, "{request}");
    }
}

#[test]
fn a_models_recipient_needs_the_users_words_behind_it() {
    let past = "Cover letter for a cleaning job. I worked at Sparkle Ltd for a year.";
    let own = "My name is Sam Okafor. Cover letter for a shop job.";
    let town = "Cover letter for a bus driver vacancy in Preston.";
    let none = "Cover letter for a shop job. I speak Polish.";
    for (model, request) in [
        ("Sparkle Ltd", past),
        ("Sam Okafor", own),
        ("Preston", town),
        ("Polish", none),
        ("Swiftway", none),
        ("hiring manager", none),
        ("the employer", none),
    ] {
        assert_eq!(from(Some(model), &[request]), None, "{model}: {request}");
    }
    // The answer to the question, however short.
    for answer in [
        "Swiftway",
        "swiftway please",
        "It is for Swiftway.",
        "Send it to Swiftway",
    ] {
        assert_eq!(
            from(
                Some("Swiftway"),
                &["Cover letter for a driving job.", answer]
            )
            .as_deref(),
            Some("Swiftway"),
            "{answer}"
        );
    }
    // A town in a short later message is where the user lives.
    let town_later = ["Cover letter for a shop job.", "I live in Leeds"];
    assert_eq!(from(Some("Leeds"), &town_later), None);
    // The model's fuller form of the place found is kept; another name is not.
    let bakery = "Cover letter to the manager of Rosewood Bakery. I like Tesco.";
    assert_eq!(
        from(Some("manager of Rosewood Bakery"), &[bakery]).as_deref(),
        Some("manager of Rosewood Bakery")
    );
    assert_eq!(
        from(Some("Tesco"), &[bakery]).as_deref(),
        Some("Rosewood Bakery")
    );
}
