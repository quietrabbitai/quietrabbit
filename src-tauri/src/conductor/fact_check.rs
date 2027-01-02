// src-tauri/src/conductor/fact_check.rs
//
// items.id=908: compares the facts a finished draft states with the facts the user
// gave, one typed fact at a time, in code. No model, no I/O, no logging: draft and
// message text never leave the function that asked.
//
// A FACT is a date, weekday, month, time, amount with its currency, a count with
// what it counts, a phone number, a street address or postcode, an order or serial
// code, a plain number, or a name (a run of capitalised words). The same fact
// written another way matches ("3 March" / "March 3rd", "noon" / "12 pm",
// "three weeks" / "21 days"); a changed one does not.
//
// NOT SURE MEANS SILENT. A numeric date that reads two ways (3/4) matches either
// reading, a single capitalised word opening a sentence is not read as a name, and
// a bare number matches any fact holding that number. Events, emphasis, tone,
// inference and synonyms are never looked at.
//
// CANNOT SEE (Jason's ruling: counted like events, never blocking): two of the
// user's own values swapped, a right value said about the wrong thing, the wrong
// side of a letter, a changed name alone at the start of a sentence.
//
// draft_check.rs is a different measure and is left as it is: its output is pinned
// for the calibration harness.

use std::collections::{BTreeSet, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};

use crate::conductor::draft_check::COMMON_CAPS;

/// What kind of fact a span of text states. Stored in the check message
/// (messages.check_data), so the names are part of that shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactKind {
    Date,
    Weekday,
    Month,
    Time,
    Amount,
    Count,
    Phone,
    Address,
    Code,
    Number,
    Name,
    /// items.id=1105: a word for a day or time the user never named.
    When,
    /// items.id=1105: a sentence promising something the user did not.
    Promise,
}

/// (day, month, year when the text gave one)
type Day = (u32, u32, Option<u32>);

#[derive(Debug, Clone, PartialEq)]
enum Value {
    /// Every reading of the text: one, or two for an ambiguous numeric date.
    Date(Vec<Day>),
    Weekday(u32),
    Month(u32),
    /// Minutes after midnight, every reading.
    Time(Vec<u32>),
    /// Hundredths, currency.
    Amount(i64, &'static str),
    /// Hundredths, the thing counted.
    Count(i64, &'static str),
    /// Phone digits, address, postcode or code, normalised.
    Text(String),
    Number(i64),
    /// The words of a name, lower case.
    Name(Vec<String>),
}

#[derive(Debug, Clone)]
struct Fact {
    kind: FactKind,
    value: Value,
    span: Range<usize>,
}

/// One fact of the draft that nothing the user gave supports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub kind: FactKind,
    /// The draft's own words.
    pub said: String,
    /// Every place in the draft that states it, as byte ranges, in order.
    pub spans: Vec<Range<usize>>,
    /// The user's value it replaced, set only when exactly one of the user's facts
    /// of that kind is not in the draft. None means "you didn't give me that".
    pub yours: Option<String>,
}

const MONTHS: [&str; 12] = [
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
];
const WEEKDAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];
const ONES: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];
const TENS: [&str; 8] = [
    "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

/// Capitalised words that are never a name, beside draft_check's COMMON_CAPS.
const NOT_NAMES: &[&str] = &[
    "i",
    "sir",
    "sirs",
    "madam",
    "customer",
    "customers",
    "service",
    "services",
    "returns",
    "return",
    "order",
    "reference",
    "dear",
    "love",
    "me",
    "my",
    "your",
    "our",
    "we",
    "it",
    "as",
    "is",
    "if",
    "so",
    "but",
    "also",
    "neighbour",
    "neighbor",
    "landlord",
    "tenant",
    "headteacher",
    "teacher",
    "complaint",
    "claim",
    "request",
    "warranty",
    "refund",
    "replacement",
    "application",
    "invitation",
    "note",
    "letter",
    "email",
    "yes",
    "no",
    "not",
    "this",
    "that",
    "there",
    "here",
    "all",
];

/// What a greeting calls someone who has no name ("Dear Person Reading This").
const GREETED: &[&str] = &[
    "neighbours",
    "neighbors",
    "person reading",
    "person reading this",
];
const GREETINGS: &[&str] = &["dear ", "hi ", "hello ", "to "];

/// Words that do not name a street ("2 days on the way").
const NOT_STREET: &[&str] = &[
    "a", "an", "the", "of", "on", "in", "to", "by", "my", "for", "and", "or", "at", "is", "it",
];

const MO: &str = r"(?:jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|june?|july?|aug(?:ust)?|sep(?:t(?:ember)?)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?)\b";

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("fact_check pattern")
}

fn number_words() -> String {
    let mut words: Vec<String> = Vec::new();
    for t in TENS {
        for one in &ONES[1..10] {
            words.push(format!("{t}-{one}"));
        }
        words.push((*t).to_owned());
    }
    // Longest first, so "seventeen" is not read as "seven".
    let mut ones: Vec<&str> = ONES[2..].to_vec();
    ones.sort_by_key(|w| std::cmp::Reverse(w.len()));
    words.extend(ones.into_iter().map(str::to_owned));
    words.join("|")
}

fn word_number(w: &str) -> Option<i64> {
    let w = w.to_ascii_lowercase();
    if let Some(i) = ONES.iter().position(|o| *o == w) {
        return Some(i as i64);
    }
    let (tens, one) = w.split_once('-').unwrap_or((&w, ""));
    let t = TENS.iter().position(|x| *x == tens)? as i64 * 10 + 20;
    let o = ONES.iter().position(|x| *x == one).unwrap_or(0) as i64;
    Some(t + o)
}

fn month_number(w: &str) -> u32 {
    let head: String = w.chars().take(3).collect::<String>().to_ascii_lowercase();
    MONTHS
        .iter()
        .position(|m| m.starts_with(&head))
        .map_or(0, |i| i as u32 + 1)
}

/// "2,100.50" -> 210050
fn hundredths(s: &str) -> Option<i64> {
    let s = s.replace(',', "");
    let (whole, frac) = s.split_once('.').unwrap_or((&s, ""));
    let whole: i64 = whole.parse().ok()?;
    let frac = format!("{frac:0<2}");
    let frac: i64 = frac.get(..2)?.parse().ok()?;
    whole.checked_mul(100)?.checked_add(frac)
}

fn currency(w: &str) -> &'static str {
    match w.to_ascii_lowercase().as_str() {
        "£" | "pound" | "pounds" | "gbp" => "GBP",
        "€" | "euro" | "euros" | "eur" => "EUR",
        _ => "USD",
    }
}

fn unit(w: &str) -> &'static str {
    const UNITS: &[(&str, &str)] = &[
        ("second", "second"),
        ("minute", "minute"),
        ("hour", "hour"),
        ("day", "day"),
        ("night", "night"),
        ("week", "week"),
        ("month", "month"),
        ("year", "year"),
        ("time", "time"),
        ("shift", "shift"),
        ("child", "child"),
        ("children", "child"),
        ("kid", "child"),
        ("person", "person"),
        ("people", "person"),
        ("adult", "adult"),
        ("employee", "employee"),
        ("item", "item"),
        ("copy", "copy"),
        ("copies", "copy"),
        ("mile", "mile"),
        ("kilometre", "kilometre"),
        ("kilometer", "kilometre"),
        ("km", "kilometre"),
        ("metre", "metre"),
        ("meter", "metre"),
        ("cm", "cm"),
    ];
    let w = w.to_ascii_lowercase();
    let single = w.strip_suffix('s').unwrap_or(&w);
    UNITS
        .iter()
        .find(|(from, _)| *from == w || *from == single)
        .map_or("", |(_, to)| *to)
}

fn year_of(c: &Captures, i: usize) -> Option<u32> {
    c.get(i).and_then(|m| m.as_str().parse().ok())
}

fn int(c: &Captures, i: usize) -> Option<u32> {
    c.get(i).and_then(|m| m.as_str().parse().ok())
}

struct Patterns {
    day_month: Regex,
    month_day: Regex,
    iso: Regex,
    round_the_clock: Regex,
    slash: Regex,
    clock: Regex,
    clock24: Regex,
    named_time: Regex,
    phone: Regex,
    money_sign: Regex,
    money_word: Regex,
    address: Regex,
    postcode: Regex,
    token: Regex,
    count: Regex,
    digits: Regex,
    words: Regex,
    weekday: Regex,
    month: Regex,
    placeholder: Regex,
    list_marker: Regex,
    capitals: Regex,
    frequency: Regex,
    occasions: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| {
    let year = r"(?:,?\s+((?:19|20)\d\d))?";
    let words = number_words();
    let units = "second|minute|hour|day|night|week|month|year|time|shift|children|child|kid|people|person|adult|employee|item|copies|copy|mile|kilometre|kilometer|km|metre|meter|cm";
    Patterns {
        day_month: re(&format!(
            r"(?i)\b(\d{{1,2}})(?:st|nd|rd|th)?(?:\s+of)?\s+({MO}){year}"
        )),
        month_day: re(&format!(
            r"(?i)\b({MO})\s+(\d{{1,2}})(?:st|nd|rd|th)?\b{year}"
        )),
        iso: re(r"\b((?:19|20)\d\d)-(\d\d)-(\d\d)\b"),
        round_the_clock: re(r"\b24/7\b"),
        slash: re(r"\b(\d{1,2})/(\d{1,2})(?:/(\d{2,4}))?\b"),
        clock: re(r"(?i)\b(\d{1,2})(?:[:.](\d\d))?\s*([ap])\.?m\b\.?"),
        clock24: re(r"\b([01]?\d|2[0-3]):([0-5]\d)\b"),
        named_time: re(r"(?i)\b(noon|midday|midnight)\b"),
        phone: re(r"\+?\d[\d ()-]{8,}\d"),
        money_sign: re(r"([£€$])\s?(\d(?:[\d,]*\d)?(?:\.\d+)?)"),
        money_word: re(
            r"(?i)\b(\d(?:[\d,]*\d)?(?:\.\d+)?)\s?(pounds?|euros?|dollars?|gbp|eur|usd)\b",
        ),
        address: re(
            r"(?i)\b\d+[a-z]?[ \t]+((?:[\p{L}'’]+[ \t]+){1,2}?)(street|st|road|rd|avenue|ave|lane|drive|close|way|court|place|crescent)\b",
        ),
        postcode: re(r"(?i)\b[a-z]{1,2}\d[a-z\d]?[ \t]?\d[a-z]{2}\b"),
        token: re(r"\b[A-Za-z0-9]+(?:-[A-Za-z0-9]+)*\b"),
        count: re(&format!(
            r"(?i)\b(\d(?:[\d,]*\d)?(?:\.\d+)?|{words}|one|an?)[\s-]+(?:(?:more|late|full|whole|small|new|young)\s+)?({units})s?\b"
        )),
        digits: re(r"\b(\d(?:[\d,]*\d)?(?:\.\d+)?)(?:st|nd|rd|th)?\b"),
        words: re(&format!(r"(?i)\b({words})\b")),
        weekday: re(r"(?i)\b(monday|tuesday|wednesday|thursday|friday|saturday|sunday)s?\b"),
        month: re(
            r"\b(January|February|March|April|June|July|August|September|October|November|December)\b",
        ),
        placeholder: re(r"\[[^\]\n]*\]|\{[^}\n]*\}|<[^>\n]*>"),
        list_marker: re(r"(?m)^[ \t]*\d{1,2}[.)][ \t]"),
        capitals: re(r"\b\p{Lu}[\p{L}'’\-]*(?:[ \t]+(?:(?:of|and|the)[ \t]+)?\p{Lu}[\p{L}'’\-]*)*"),
        frequency: re(r"(?i)\b(once|twice|thrice)\b"),
        // What follows a number that says how often something happened.
        occasions: re(
            r"(?i)^[\s-]+(?:(?:separate|different)\s+(?:occasions?|instances?|times|days?|nights?|weeks?)|occasions?|instances?)\b",
        ),
    }
});

/// Takes each span once: the patterns run most specific first.
struct Scan<'t> {
    text: &'t str,
    used: Vec<bool>,
    out: Vec<Fact>,
}

impl Scan<'_> {
    fn free(&self, r: &Range<usize>) -> bool {
        !self.used[r.clone()].iter().any(|&u| u)
    }

    fn mask(&mut self, r: Range<usize>) {
        self.used[r].iter_mut().for_each(|u| *u = true);
    }

    fn take(&mut self, re: &Regex, f: impl Fn(&str, &Captures) -> Option<(FactKind, Value)>) {
        let text = self.text;
        for c in re.captures_iter(text) {
            let Some(m) = c.get(0) else { continue };
            if !self.free(&m.range()) {
                continue;
            }
            if let Some((kind, value)) = f(text, &c) {
                self.mask(m.range());
                self.out.push(Fact {
                    kind,
                    value,
                    span: m.range(),
                });
            }
        }
    }

    fn skip(&mut self, re: &Regex) {
        for m in re.find_iter(self.text) {
            self.mask(m.range());
        }
    }
}

fn date(day: u32, month: u32, year: Option<u32>) -> Option<Day> {
    ((1..=31).contains(&day) && (1..=12).contains(&month)).then_some((day, month, year))
}

fn one_date(d: Option<Day>) -> Option<(FactKind, Value)> {
    d.map(|d| (FactKind::Date, Value::Date(vec![d])))
}

fn clock(hour: u32, minute: u32, half: Option<bool>) -> Option<(FactKind, Value)> {
    if hour > 23 || minute > 59 {
        return None;
    }
    let hours = match half {
        Some(false) => vec![hour % 12],
        Some(true) => vec![hour % 12 + 12],
        None if hour > 12 || hour == 0 => vec![hour],
        None => vec![hour % 12, hour % 12 + 12],
    };
    Some((
        FactKind::Time,
        Value::Time(hours.into_iter().map(|h| h * 60 + minute).collect()),
    ))
}

/// The typed facts of a text, each span used once. Names are read separately
/// (names), from what these leave.
fn scan(text: &str) -> Scan<'_> {
    let p = &*PATTERNS;
    let mut s = Scan {
        text,
        used: vec![false; text.len()],
        out: Vec::new(),
    };
    s.skip(&p.placeholder);
    s.skip(&p.list_marker);
    s.skip(&p.round_the_clock);
    s.take(&p.day_month, |_, c| {
        one_date(date(int(c, 1)?, month_number(&c[2]), year_of(c, 3)))
    });
    s.take(&p.month_day, |t, c| {
        // "May 10:30" states a time, not the tenth of May.
        let after = &t[c.get(2)?.end()..];
        let mut next = after.chars();
        if matches!(next.next(), Some(':' | '.')) && next.next().is_some_and(|c| c.is_ascii_digit())
        {
            return None;
        }
        one_date(date(int(c, 2)?, month_number(&c[1]), year_of(c, 3)))
    });
    s.take(&p.iso, |_, c| {
        one_date(date(int(c, 3)?, int(c, 2)?, int(c, 1)))
    });
    s.take(&p.slash, |_, c| {
        let (a, b) = (int(c, 1)?, int(c, 2)?);
        let year = year_of(c, 3).map(|y| if y < 100 { y + 2000 } else { y });
        let readings: Vec<Day> = [date(a, b, year), date(b, a, year)]
            .into_iter()
            .flatten()
            .collect();
        (!readings.is_empty()).then_some((FactKind::Date, Value::Date(readings)))
    });
    s.take(&p.clock, |_, c| {
        let pm = c[3].eq_ignore_ascii_case("p");
        clock(int(c, 1)?, int(c, 2).unwrap_or(0), Some(pm))
    });
    s.take(&p.clock24, |_, c| clock(int(c, 1)?, int(c, 2)?, None));
    s.take(&p.named_time, |_, c| {
        let hour = if c[1].eq_ignore_ascii_case("midnight") {
            0
        } else {
            12
        };
        Some((FactKind::Time, Value::Time(vec![hour * 60])))
    });
    s.take(&p.phone, |_, c| {
        let digits: String = c[0].chars().filter(char::is_ascii_digit).collect();
        // The last ten digits: "+44 7700 ..." and "07700 ..." are one number.
        (digits.len() >= 10).then(|| {
            (
                FactKind::Phone,
                Value::Text(digits[digits.len() - 10..].to_owned()),
            )
        })
    });
    s.take(&p.money_sign, |_, c| {
        Some((
            FactKind::Amount,
            Value::Amount(hundredths(&c[2])?, currency(&c[1])),
        ))
    });
    s.take(&p.money_word, |_, c| {
        Some((
            FactKind::Amount,
            Value::Amount(hundredths(&c[1])?, currency(&c[2])),
        ))
    });
    s.take(&p.address, |_, c| {
        let street = c[1].to_lowercase();
        if street.split_whitespace().any(|w| NOT_STREET.contains(&w)) {
            return None;
        }
        let kind = match c[2].to_lowercase().as_str() {
            "st" => "street".to_owned(),
            "rd" => "road".to_owned(),
            "ave" => "avenue".to_owned(),
            other => other.to_owned(),
        };
        let number: String = c[0].split_whitespace().next()?.to_lowercase();
        let words: Vec<&str> = street.split_whitespace().collect();
        Some((
            FactKind::Address,
            Value::Text(format!("{number} {} {kind}", words.join(" "))),
        ))
    });
    s.take(&p.postcode, |_, c| {
        Some((
            FactKind::Address,
            Value::Text(c[0].to_lowercase().replace([' ', '\t'], "")),
        ))
    });
    s.take(&p.count, |_, c| {
        let thing = unit(&c[2]);
        let n = c[1].to_ascii_lowercase();
        let value = if n == "a" || n == "an" {
            // "a week" is a length of time; "a day", "a time" are mostly talk.
            matches!(thing, "week" | "month").then_some(100)?
        } else if let Some(w) = word_number(&n) {
            w * 100
        } else {
            hundredths(&n)?
        };
        Some((FactKind::Count, Value::Count(value, thing)))
    });
    s.take(&p.token, |_, c| {
        let t = &c[0];
        let digit = t.bytes().any(|b| b.is_ascii_digit());
        let letter = t.bytes().any(|b| b.is_ascii_alphabetic());
        let low = t.to_ascii_lowercase();
        let ordinal = ["st", "nd", "rd", "th"].iter().any(|e| {
            low.strip_suffix(e)
                .is_some_and(|n| n.parse::<u64>().is_ok())
        });
        let long =
            t.len() >= 4 || (t.len() == 3 && t.starts_with(|c: char| c.is_ascii_uppercase()));
        (digit && letter && long && !ordinal).then_some((FactKind::Code, Value::Text(low)))
    });
    s.take(&p.digits, |_, c| {
        Some((FactKind::Number, Value::Number(hundredths(&c[1])?)))
    });
    s.take(&p.words, |_, c| {
        Some((FactKind::Number, Value::Number(word_number(&c[1])? * 100)))
    });
    s.take(&p.weekday, |_, c| {
        let day = c[1].to_ascii_lowercase();
        let i = WEEKDAYS.iter().position(|d| *d == day)? as u32;
        Some((FactKind::Weekday, Value::Weekday(i)))
    });
    s.take(&p.month, |_, c| {
        Some((FactKind::Month, Value::Month(month_number(&c[1]))))
    });
    s
}

/// The words of a text, lower case, possessives cut: what a name may be made of.
fn words_of(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .replace('’', "'")
        .replace("'s", "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

fn filler(word: &str) -> bool {
    let low = word.to_lowercase();
    COMMON_CAPS.contains(&low.as_str())
        || NOT_NAMES.contains(&low.as_str())
        || MONTHS.contains(&low.as_str())
        || WEEKDAYS.contains(&low.as_str())
        || low.starts_with("i'")
        || low.starts_with("i’")
}

/// Capitalised runs of the draft holding a word the user never wrote. A single word
/// opening a sentence is skipped, and so is a Subject line.
fn names(draft: &str, s: &Scan<'_>, known: &HashSet<String>) -> Vec<Fact> {
    let mut out = Vec::new();
    let mut start = 0;
    for line in draft.split_inclusive('\n') {
        let at = start;
        start += line.len();
        let head = line.trim_start().to_lowercase();
        if head.starts_with("subject:") || head.starts_with("re:") {
            continue;
        }
        for m in PATTERNS.capitals.find_iter(line) {
            let whole = at + m.start()..at + m.end();
            if !s.free(&whole) {
                continue;
            }
            // (byte offset in the line, word)
            let mut words: Vec<(usize, &str)> = Vec::new();
            let mut offset = m.start();
            for w in m.as_str().split([' ', '\t']) {
                if !w.is_empty() {
                    words.push((offset, w));
                }
                offset += w.len() + 1;
            }
            let trim = |w: &str| filler(w) || matches!(w, "of" | "and" | "the");
            while words.first().is_some_and(|(_, w)| trim(w)) {
                words.remove(0);
            }
            while words.last().is_some_and(|(_, w)| trim(w)) {
                words.pop();
            }
            let (Some(first), Some(last)) = (words.first(), words.last()) else {
                continue;
            };
            let parts: Vec<String> = words
                .iter()
                .filter(|(_, w)| !filler(w) && !matches!(*w, "of" | "and" | "the"))
                .flat_map(|(_, w)| {
                    let mut set: Vec<String> = words_of(w).into_iter().collect();
                    set.sort();
                    set
                })
                .collect();
            // "Sky Ways" for the user's "SkyWays" is the same name.
            let joined: String = words.iter().map(|(_, w)| w.to_lowercase()).collect();
            let unknown = parts.iter().any(|w| w.len() > 1 && !known.contains(w));
            if !unknown || known.contains(&joined) {
                continue;
            }
            // Judged at the word itself: in "Dear Prya" the name opens nothing.
            let before = line[..first.0].trim_end();
            let opens = before.is_empty() || before.ends_with(['.', '!', '?', ':', '"', '“']);
            if opens && words.len() == 1 && line.trim() != first.1 {
                continue;
            }
            let greeting = head.trim_end();
            let called = words
                .iter()
                .map(|(_, w)| w.to_lowercase())
                .collect::<Vec<_>>()
                .join(" ");
            if GREETINGS.iter().any(|g| greeting.starts_with(g)) && GREETED.contains(&&*called) {
                continue;
            }
            let span = at + first.0..at + last.0 + last.1.len();
            let mut end = span.end;
            for possessive in ["'s", "’s"] {
                if draft[span.start..end].ends_with(possessive) {
                    end -= possessive.len();
                }
            }
            out.push(Fact {
                kind: FactKind::Name,
                value: Value::Name(parts),
                span: span.start..end,
            });
        }
    }
    out
}

/// Whether the user's fact `have` supports the draft's fact `said`.
fn supports(said: &Value, have: &Value) -> bool {
    match (said, have) {
        (Value::Date(a), Value::Date(b)) => a.iter().any(|x| {
            b.iter()
                .any(|y| x.0 == y.0 && x.1 == y.1 && (x.2.is_none() || x.2 == y.2))
        }),
        (Value::Weekday(a), Value::Weekday(b)) => a == b,
        (Value::Month(a), Value::Month(b)) => a == b,
        (Value::Month(a), Value::Date(b)) => b.iter().any(|d| d.1 == *a),
        (Value::Time(a), Value::Time(b)) => a.iter().any(|x| b.contains(x)),
        // "after 11" supports "11pm".
        (Value::Time(a), Value::Number(n)) => a
            .iter()
            .any(|m| m % 60 == 0 && i64::from(m / 60 % 12) * 100 == n % 1200),
        (Value::Amount(a, c), Value::Amount(b, d)) => a == b && c == d,
        (Value::Amount(a, _), Value::Number(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => a == b,
        (Value::Number(a), Value::Amount(b, _) | Value::Count(b, _)) => a == b,
        (Value::Number(a), Value::Date(b)) => b
            .iter()
            .any(|d| i64::from(d.0) * 100 == *a || d.2.is_some_and(|y| i64::from(y) * 100 == *a)),
        (Value::Count(a, u), Value::Count(b, v)) => {
            let days = |n: i64, unit: &str| match unit {
                "day" => Some(n),
                "week" => Some(n.saturating_mul(7)),
                _ => None,
            };
            (a == b && u == v) || days(*a, u).is_some_and(|x| days(*b, v) == Some(x))
        }
        (Value::Count(a, _), Value::Number(b)) => a == b,
        (Value::Text(a), Value::Text(b)) => a == b || a.contains(b) || b.contains(a),
        _ => false,
    }
}

/// How often, for each "once", "twice" or "thrice" of a text, in hundredths.
fn frequencies(text: &str) -> impl Iterator<Item = i64> + '_ {
    PATTERNS
        .frequency
        .find_iter(text)
        .map(|m| match m.as_str().to_ascii_lowercase().as_str() {
            "once" => 100,
            "twice" => 200,
            _ => 300,
        })
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut last = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let cost = usize::from(x != *y);
            let next = (last + cost).min(row[j] + 1).min(row[j + 1] + 1);
            last = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// The user's facts, their names included, each with the words that state it.
fn user_facts<'a>(texts: &[&'a str]) -> Vec<(Fact, &'a str)> {
    let mut out = Vec::new();
    let nothing = HashSet::new();
    for text in texts {
        let s = scan(text);
        let names = names(text, &s, &nothing);
        for f in s.out.into_iter().chain(names) {
            let said = &text[f.span.clone()];
            out.push((f, said));
        }
    }
    out
}

/// The one of the user's facts the draft's unsupported one replaced: exactly one of
/// the same kind that the draft states nowhere. A name must also be a near spelling.
fn replaced<'a>(said: &Fact, have: &[(Fact, &'a str)], stated: &[Fact]) -> Option<&'a str> {
    let mut found: BTreeSet<&str> = BTreeSet::new();
    for (f, words) in have {
        if f.kind != said.kind {
            continue;
        }
        let close = match (&said.value, &f.value) {
            (Value::Count(_, u), Value::Count(_, v)) => u == v,
            (Value::Name(a), Value::Name(b)) => a.iter().any(|x| {
                b.iter()
                    .any(|y| x != y && x.len() > 2 && distance(x, y) <= 2)
            }),
            _ => true,
        };
        let used = match &f.value {
            Value::Name(_) => false,
            v => stated.iter().any(|d| supports(&d.value, v)),
        };
        if close && !used {
            found.insert(words);
        }
    }
    (found.len() == 1).then(|| found.first().copied()).flatten()
}

/// Every fact of `draft` that nothing in `allowed` supports, in the draft's order,
/// one finding per wording. `allowed` is everything the user gave: their messages,
/// their notes, chosen sources and values they confirmed. Never an earlier draft.
pub fn check(draft: &str, allowed: &[&str]) -> Vec<Finding> {
    let have = user_facts(allowed);
    let known: HashSet<String> = allowed.iter().flat_map(|t| words_of(t)).collect();
    let often: HashSet<i64> = allowed.iter().flat_map(|t| frequencies(t)).collect();
    let s = scan(draft);
    let found_names = names(draft, &s, &known);
    let mut said: Vec<Fact> = s.out.clone();
    said.extend(found_names);
    said.sort_by_key(|f| f.span.start);
    let mut out: Vec<Finding> = Vec::new();
    for f in &said {
        // The user's "twice" is the draft's "two times" or "two separate days",
        // and no other two.
        let how_often = match f.value {
            Value::Count(n, "time") => often.contains(&n),
            Value::Number(n) => {
                often.contains(&n) && PATTERNS.occasions.is_match(&draft[f.span.end..])
            }
            _ => false,
        };
        let supported = how_often
            || !matches!(f.value, Value::Name(_))
                && have.iter().any(|(h, _)| supports(&f.value, &h.value));
        if supported {
            continue;
        }
        let words = &draft[f.span.clone()];
        if let Some(seen) = out.iter_mut().find(|o| o.kind == f.kind && o.said == words) {
            seen.spans.push(f.span.clone());
            continue;
        }
        out.push(Finding {
            kind: f.kind,
            said: words.to_owned(),
            spans: vec![f.span.clone()],
            yours: replaced(f, &have, &s.out).map(str::to_owned),
        });
    }
    out
}

/// The user's dates, times, amounts, counts, numbers to quote and addresses that
/// the draft states nowhere, in the user's words. Plain numbers and names are left
/// out: too often said another way.
pub fn missing(draft: &str, given: &[&str]) -> Vec<String> {
    let stated = scan(draft).out;
    let often: HashSet<i64> = frequencies(draft).collect();
    let mut out: Vec<String> = Vec::new();
    for text in given {
        let mut facts = scan(text).out;
        facts.sort_by_key(|f| f.span.start);
        for f in facts {
            let wanted = matches!(
                f.kind,
                FactKind::Date
                    | FactKind::Time
                    | FactKind::Amount
                    | FactKind::Count
                    | FactKind::Phone
                    | FactKind::Address
                    | FactKind::Code
            );
            // Either way round: the draft's "14" supports the user's "14 days".
            let said_in_a_word = matches!(f.value, Value::Count(n, "time") if often.contains(&n));
            let there = said_in_a_word
                || stated
                    .iter()
                    .any(|d| supports(&d.value, &f.value) || supports(&f.value, &d.value));
            let words = text[f.span.clone()].to_owned();
            if wanted && !there && !out.contains(&words) {
                out.push(words);
            }
        }
    }
    out
}

/// items.id=1105: what a writing profile's draft is also read for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unspoken {
    /// Letters and notes: days and promises.
    Letter,
    /// Essays: days only.
    Essay,
}

impl Unspoken {
    /// None for a story, whose days and promises are its own.
    pub fn for_document_type(id: &str) -> Option<Self> {
        match id {
            "creative_story" => None,
            "essay_section" => Some(Self::Essay),
            _ => Some(Self::Letter),
        }
    }
}

const WHEN: &str = r"(?i)\b(?:today|yesterday|tonight|this morning|this afternoon|this evening|last night|recently)\b";

/// "I'll" or "I will" and a thing to be done for the reader.
const PROMISE: &str = r"(?i)\b(?:I['’]ll|I will|we['’]ll|we will)\b[^.!?\n]{0,20}?\b(?:catch up|call|phone|ring|be in touch|get in touch|visit|drop by|drop in|drop off|pop|send|bring|email|write)\b";

/// Any promise of the user's own.
const THEIR_PROMISE: &str = r"(?i)\b(?:I['’]ll|I will|we['’]ll|we will|I promise)\b";

/// The days and promises of `draft` that nothing the user wrote holds.
pub fn unspoken(draft: &str, given: &[&str], scope: Unspoken) -> Vec<Finding> {
    let held = |p: &str| {
        let p = re(p);
        given.iter().any(|t| p.is_match(t))
    };
    let mut out: Vec<Finding> = Vec::new();
    let mut add = |kind: FactKind, span: Range<usize>| {
        let said = draft[span.clone()].to_owned();
        match out.iter_mut().find(|f| f.said == said) {
            Some(f) => f.spans.push(span),
            None => out.push(Finding {
                kind,
                said,
                spans: vec![span],
                yours: None,
            }),
        }
    };
    if !held(WHEN) {
        for m in re(WHEN).find_iter(draft) {
            add(FactKind::When, m.range());
        }
    }
    if scope == Unspoken::Letter && !held(THEIR_PROMISE) {
        for m in re(PROMISE).find_iter(draft) {
            // The whole sentence is what has to go.
            let around = crate::conductor::fact_check_answer::sentence_around(draft, &m.range());
            add(FactKind::Promise, around);
        }
    }
    out
}

const ORDINALS: [&str; 20] = [
    "",
    "first",
    "second",
    "third",
    "fourth",
    "fifth",
    "sixth",
    "seventh",
    "eighth",
    "ninth",
    "tenth",
    "eleventh",
    "twelfth",
    "thirteenth",
    "fourteenth",
    "fifteenth",
    "sixteenth",
    "seventeenth",
    "eighteenth",
    "nineteenth",
];

/// The pieces of a text for comparing one piece of a value at a time: words lower
/// case, letters and digits apart, numbers in digits however they were written,
/// months and weekdays as one token each.
pub(crate) fn tokens(text: &str) -> Vec<String> {
    let mut raw: Vec<String> = Vec::new();
    let mut word = String::new();
    let chars: Vec<char> = text.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let digit = c.is_ascii_digit();
        // "1,200" is one number.
        if c == ','
            && word.ends_with(|c: char| c.is_ascii_digit())
            && chars.get(i + 1).is_some_and(char::is_ascii_digit)
        {
            continue;
        }
        let same = word
            .chars()
            .last()
            .is_some_and(|l| l.is_ascii_digit() == digit);
        if (!c.is_alphanumeric() || !same) && !word.is_empty() {
            raw.push(std::mem::take(&mut word));
        }
        if c.is_alphanumeric() {
            word.push(c);
        }
    }
    raw.push(word);

    let mut out: Vec<String> = Vec::new();
    for w in raw.iter().filter(|w| !w.is_empty()) {
        let low = w.to_lowercase();
        let spelled =
            ONES.iter()
                .position(|o| *o == low)
                .or_else(|| ORDINALS.iter().position(|o| *o == low))
                .or_else(|| {
                    TENS.iter().position(|t| *t == low).map(|i| i * 10 + 20).or(
                        match low.as_str() {
                            "twentieth" => Some(20),
                            "thirtieth" => Some(30),
                            _ => None,
                        },
                    )
                });
        let token = if let Some(n) = spelled {
            n.to_string()
        } else if low.bytes().all(|b| b.is_ascii_digit()) {
            match low.trim_start_matches('0') {
                "" => "0".to_owned(),
                n => n.to_owned(),
            }
        } else if let Some(i) = WEEKDAYS
            .iter()
            .position(|d| low.trim_end_matches('s') == *d)
        {
            format!("day:{i}")
        // "you may" is not the month.
        } else if w == "May"
            || MONTHS
                .iter()
                .any(|m| low != "may" && (low == *m || low == m[..3] || low == "sept"))
        {
            format!("month:{}", month_number(&low))
        } else if low == "noon" || low == "midday" || low == "midnight" {
            "12".to_owned()
        } else {
            low
        };
        out.push(token);
    }
    out
}

/// The pieces of a value that say something of it on their own: none of them may
/// be left when the value is taken out.
pub(crate) fn parts(said: &str) -> Vec<String> {
    const PLAIN: &[&str] = &[
        "0", "st", "nd", "rd", "th", "am", "pm", "a", "p", "m", "o", "clock", "an", "the", "of",
        "and", "at", "on", "in", "to", "mr", "mrs", "ms", "mx", "dr", "prof", "pound", "pounds",
        "euro", "euros", "dollar", "dollars", "gbp", "eur", "usd", "street", "road", "avenue",
        "ave", "lane", "drive", "close", "way", "court", "place", "crescent",
    ];
    let mut out: Vec<String> = tokens(said)
        .into_iter()
        .filter(|t| !PLAIN.contains(&t.as_str()) && unit(t).is_empty() && !filler(t))
        .collect();
    // What the words do not spell: the month of 15/04, the 3 of 15:00.
    for fact in scan(said).out {
        match fact.value {
            Value::Date(days) => {
                for (day, month, _) in days {
                    out.push(day.to_string());
                    out.push(format!("month:{month}"));
                }
            }
            Value::Time(readings) => {
                for minutes in readings {
                    let hour = minutes / 60;
                    out.push(hour.to_string());
                    out.push(((hour + 11) % 12 + 1).to_string());
                }
            }
            _ => {}
        }
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
#[path = "fact_check_tests.rs"]
mod tests;
