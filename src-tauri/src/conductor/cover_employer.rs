// src-tauri/src/conductor/cover_employer.rs
//
// items.id=908: who a cover letter is for, read from the user's own messages. The
// opening step's model leaves the recipient blank although the request names the
// employer, so the user was asked every time. Pure: text in, a name or nothing.
//
// NOT SURE MEANS ASK. A name is taken only from a wording that makes it the place
// applied to ("a job with X", "apply to X"), never from a sentence about the past,
// about study or about the user's present job, and two different names are none.

use std::sync::LazyLock;

use regex::Regex;

/// A capitalised run, with the plain word that may end it ("Fairfield food bank").
const NAME: &str = r"(?P<name>\p{Lu}[\p{L}\p{N}'’\-]*(?:(?:\s+(?:&|and|of)\s+|\s+)\p{Lu}[\p{L}\p{N}'’\-]*)*(?:\s+(?:food bank|charity shop|youth club|care home|garden centre|leisure centre|primary school|cafe|café|library|bakery|nursery|shop|hotel|centre|center|school|club|surgery|hospice)\b)?)";

/// Words a business's name ends in, lower case.
const BUSINESS: &[&str] = &[
    "academy",
    "bakery",
    "bank",
    "butchers",
    "cafe",
    "café",
    "center",
    "centre",
    "clinic",
    "club",
    "co",
    "company",
    "council",
    "dairies",
    "dental",
    "farm",
    "foods",
    "freight",
    "garage",
    "group",
    "hardware",
    "hospice",
    "hospital",
    "hotel",
    "inc",
    "library",
    "limited",
    "logistics",
    "ltd",
    "motors",
    "nursery",
    "plc",
    "restaurant",
    "school",
    "services",
    "shop",
    "store",
    "surgery",
    "trust",
    "vets",
];

/// Capitalised words that are a job, a time or a skill and never the employer.
const NOT_AN_EMPLOYER: &[&str] = &[
    "a",
    "an",
    "the",
    "i",
    "my",
    "advisor",
    "adviser",
    "assistant",
    "cleaner",
    "driver",
    "job",
    "manager",
    "position",
    "role",
    "team",
    "vacancy",
    "worker",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
    "christmas",
    "weekends",
    "nights",
    "children",
    "animals",
    "excel",
    "word",
    "python",
];

/// Words of a model's recipient that name nobody.
const NOBODY: &[&str] = &[
    "a",
    "an",
    "the",
    "at",
    "of",
    "for",
    "to",
    "dear",
    "sir",
    "madam",
    "hiring",
    "manager",
    "team",
    "recruitment",
    "recruiter",
    "employer",
    "company",
    "owner",
    "boss",
    "hr",
];

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("cover_employer pattern")
}

/// The wordings that make a name the place applied to.
static ANCHORS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i:\b(?:job|role|post|position|vacancy|apprenticeship|internship|traineeship|placement|opening|work|shift)s?\s+(?:advertised\s+)?(?:with|at|by)\s+(?:the\s+)?)",
        r"(?i:\b(?:apply|applying|application)\s+(?:to\s+volunteer\s+(?:at|with|for)|to)\s+(?:the\s+)?)",
        r"(?i:\bletter\s+(?:to|asking)\s+(?:the\s+)?(?:(?:hiring\s+)?(?:manager|owner|team)\s+(?:of|at)\s+(?:the\s+)?)?)",
        r"(?i:\bvolunteer(?:ing)?\s+(?:at|with|for)\s+(?:the\s+)?)",
        r"(?i:\b(?:want|like|love|hope|hoping)\s+to\s+(?:work\s+(?:for|at|with)|join)\s+(?:the\s+)?)",
        r"(?i:\b(?:cafe|café|company|shop|business|firm|place|restaurant|employer)\s+is\s+(?:called\s+)?(?:the\s+)?)",
        r"(?i:\b(?:cafe|café|company|shop|business|firm|place|restaurant)\s+called\s+(?:the\s+)?)",
    ]
    .iter()
    .map(|a| re(&format!("{a}{NAME}")))
    .collect()
});

/// "Meadowfield Vets are looking for".
static HIRING: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"{NAME}\s+(?i:(?:is|are)\s+(?:hiring|looking for|recruiting|advertising))\b"
    ))
});

/// Anchors that take a name only when it reads as a business ("a letter for X").
static BUSINESS_ANCHOR: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i:\b(?:letter\s+for|(?:job|role|work)\s+in)\s+(?:the\s+)?){NAME}"
    ))
});

/// What marks a clause as being about the past, study or the job held now.
static NOT_APPLIED_TO: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)\b(?:worked|working|was|were|used to|had|did|spent|sold|trained|studied|study|studying|student|went|left|attended|previous|previously|former|formerly|last|current|currently|past|before|until|since|ago)\b|\bmy\s+(?:\w+\s+)?(?:job|role|work|shifts?|boss|employer|manager)\b|\bi\s+(?:work|volunteer|am at|have a|have an|have been|am employed)\b|\bi[’']m\s+(?:at|employed)\b|\bi[’']ve\s+(?:been|got)\b",
    )
});

static CLAUSES: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)[.!?;\n]+|\s+(?:but|because)\s+|(?:,|\s+and)\s+(?:i\s)"));

/// The sentences and clauses of the messages. A clause cut before "I" gets it back.
fn clauses(messages: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for message in messages {
        let mut at = 0;
        let mut lead = "";
        for cut in CLAUSES.find_iter(message) {
            out.push(format!("{lead}{}", &message[at..cut.start()]));
            lead = if cut.as_str().to_lowercase().ends_with("i ") {
                "I "
            } else {
                ""
            };
            at = cut.end();
        }
        out.push(format!("{lead}{}", &message[at..]));
    }
    out.retain(|c| !c.trim().is_empty());
    out
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('’', "'")
        .split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '&')
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

fn business(name: &str) -> bool {
    words(name)
        .last()
        .is_some_and(|w| BUSINESS.contains(&w.as_str()))
}

/// The captured run, cut where the user goes on about themselves; None when it is a
/// job title or a time and not a name.
fn cleaned(name: &str) -> Option<String> {
    let kept: Vec<&str> = name
        .split_whitespace()
        .take_while(|w| !matches!(*w, "I" | "I'm" | "I’m" | "I've" | "I’ve" | "My" | "The"))
        .collect();
    let name = kept.join(" ");
    let plain = words(&name)
        .iter()
        .any(|w| NOT_AN_EMPLOYER.contains(&w.as_str()));
    (!name.is_empty() && !plain).then_some(name)
}

/// The one employer the messages name in so many words, or None when they name no
/// such place or two.
fn stated(messages: &[String]) -> Option<String> {
    let mut found: Vec<String> = Vec::new();
    for clause in clauses(messages) {
        if NOT_APPLIED_TO.is_match(&clause) {
            continue;
        }
        let anchored = ANCHORS
            .iter()
            .chain([&*HIRING])
            .flat_map(|a| a.captures_iter(&clause))
            .map(|c| (c, false));
        let as_business = BUSINESS_ANCHOR.captures_iter(&clause).map(|c| (c, true));
        for (capture, needs_business) in anchored.chain(as_business) {
            let Some(name) = cleaned(&capture["name"]) else {
                continue;
            };
            if needs_business && !business(&name) {
                continue;
            }
            found.push(name);
        }
    }
    // "Oakwell" and "Oakwell Dental" are one place.
    found.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let first = found.first()?.clone();
    let all = first.to_lowercase();
    found
        .iter()
        .all(|n| all.contains(&n.to_lowercase()))
        .then_some(first)
}

/// Whether the user's own words bear out a recipient the model wrote: each word that
/// names somebody is in a clause that is not about the past, and stands there as a
/// place applied to, as a business's name, or as a short answer after the request.
fn borne_out(recipient: &str, messages: &[String]) -> bool {
    let named: Vec<String> = words(recipient)
        .into_iter()
        .filter(|w| !NOBODY.contains(&w.as_str()))
        .collect();
    let Some(first) = named.first() else {
        return false;
    };
    // The request is the first message; a later one may be the answer to the question.
    let answers = clauses(messages.get(1..).unwrap_or_default());
    clauses(messages).iter().any(|clause| {
        let said = words(clause);
        if NOT_APPLIED_TO.is_match(clause) || !named.iter().all(|w| said.contains(w)) {
            return false;
        }
        let Some(at) = said.iter().position(|w| w == first) else {
            return false;
        };
        let before: Vec<&str> = said[..at]
            .iter()
            .rev()
            .map(String::as_str)
            .filter(|w| *w != "the")
            .take(2)
            .collect();
        // The user's own name, or a town.
        if matches!(
            before.as_slice(),
            ["is", "name"] | ["am", ..] | ["i'm", ..] | ["in", ..]
        ) {
            return false;
        }
        matches!(before.first(), Some(&("to" | "at" | "with" | "for" | "by")))
            || business(recipient)
            || said.len() <= named.len() + 3 && answers.contains(clause)
    })
}

/// Who a cover letter is for: the place the messages name in so many words, else the
/// model's recipient when those words bear it out, else nobody, and the user is asked.
pub fn recipient(model: Option<&str>, messages: &[String]) -> Option<String> {
    let model = model.filter(|m| borne_out(m, messages));
    match stated(messages) {
        // The model's fuller form of the same place ("manager of Rosewood Bakery").
        Some(name) => Some(match model {
            Some(m) if m.to_lowercase().contains(&name.to_lowercase()) => m.to_owned(),
            _ => name,
        }),
        None => model.map(str::to_owned),
    }
}

#[cfg(test)]
#[path = "cover_employer_tests.rs"]
mod tests;
