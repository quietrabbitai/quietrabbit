// src-tauri/src/conductor/privacy/high_risk.rs
//
// items.id=972 U1 (decisions.id=1012, over 477, 490 and 1003): the one check for
// high-risk details. PURE: no I/O, no model, no log, and the same answer with or
// without the Privacy Filter. Fixed patterns; the words that name a kind are data
// (block_data/restricted_fact_kinds.json).
//
// TWO INPUTS. check_fact judges a saved fact (label and value). check_document
// reads free text with no label field. Both return Findings: which kinds, and how
// often; a Findings holds no value and no position, so nothing made of it can print
// one. locate (items.id=1087) returns where each one stands, for the reviews of
// outgoing text only: never stored, never logged, and its Debug shows the kind alone.
// Both read the same scan, so there is ONE set of rules.
//
// A CALLER ASKS BY ROUTE (Findings::treatment). The answer is taken over every kind
// found, through one exhaustive match, so no caller can forget a class.
//
// LINEAR TIME. The text is walked word by word; every rule looks a bounded number
// of words or bytes ahead or behind. A new rule must keep that bound.
//
// NOT CAUGHT: labels in other languages, reworded or reformatted details, a detail
// with no naming words where its kind needs them.

use std::sync::OnceLock;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::conductor::extract::classify_sensitivity;
use crate::conductor::privacy::invisible::Folded;
use crate::conductor::privacy::types::Sensitivity;

// ---------------------------------------------------------------------------
// Kinds, classes, routes
// ---------------------------------------------------------------------------

/// What can be found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    CardNumber,
    BankAccount,
    Iban,
    Passport,
    DriversLicence,
    NationalId,
    NationalIdentityNumber,
    VisaNumber,
    Password,
    Pin,
    ApiKey,
    RecoveryPhrase,
    SecurityCode,
}

impl Kind {
    pub const ALL: [Kind; 13] = [
        Kind::CardNumber,
        Kind::BankAccount,
        Kind::Iban,
        Kind::Passport,
        Kind::DriversLicence,
        Kind::NationalId,
        Kind::NationalIdentityNumber,
        Kind::VisaNumber,
        Kind::Password,
        Kind::Pin,
        Kind::ApiKey,
        Kind::RecoveryPhrase,
        Kind::SecurityCode,
    ];

    /// The stable name: the key in the kinds file.
    pub fn id(self) -> &'static str {
        match self {
            Kind::CardNumber => "card_number",
            Kind::BankAccount => "bank_account",
            Kind::Iban => "iban",
            Kind::Passport => "passport",
            Kind::DriversLicence => "drivers_licence",
            Kind::NationalId => "national_id",
            Kind::NationalIdentityNumber => "national_identity_number",
            Kind::VisaNumber => "visa_number",
            Kind::Password => "password",
            Kind::Pin => "pin",
            Kind::ApiKey => "api_key",
            Kind::RecoveryPhrase => "recovery_phrase",
            Kind::SecurityCode => "security_code",
        }
    }

    pub fn class(self) -> Class {
        match self {
            Kind::CardNumber
            | Kind::BankAccount
            | Kind::Iban
            | Kind::Passport
            | Kind::DriversLicence
            | Kind::NationalId
            | Kind::NationalIdentityNumber
            | Kind::VisaNumber => Class::HighRisk,
            Kind::Password | Kind::Pin | Kind::ApiKey | Kind::RecoveryPhrase => Class::Secret,
            Kind::SecurityCode => Class::SecurityCode,
        }
    }

    /// "It isn't one" (decisions.id=1012 point 4): everything but a recovery phrase.
    pub fn may_be_denied(self) -> bool {
        self != Kind::RecoveryPhrase
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// decisions.id=477 and 490.
    HighRisk,
    /// decisions.id=1003.
    Secret,
    /// The card security code.
    SecurityCode,
}

/// Where a detail is about to go (decisions.id=1012).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// An online AI or service.
    Online,
    /// Another person, or another Persona.
    ShareOrPersona,
    /// The user saves their own document as a file.
    DocumentExport,
    MovingDayFile,
    /// Quiet Rabbit is about to keep it.
    Saving,
}

/// What a route does with a detail. Ordered from the mildest to the strictest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Treatment {
    /// Saved with a label. A detail Quiet Rabbit found itself is asked about first
    /// (decisions.id=1012 point 3); that difference is the caller's.
    SaveLabelled,
    /// Named in the warning; the account password is asked, then exported exactly.
    AskPassword,
    /// Left out of the file unless the user ticks it and gives the password.
    LeftOutUnlessTicked,
    /// Never sent.
    HeldBack,
    /// Not kept at all, and the user is told.
    NotSaved,
    /// Never put in the file.
    NeverIncluded,
}

pub fn treatment(kind: Kind, route: Route) -> Treatment {
    match (route, kind.class()) {
        (Route::Online | Route::ShareOrPersona, _) => Treatment::HeldBack,
        (Route::DocumentExport, _) => Treatment::AskPassword,
        (Route::MovingDayFile, Class::HighRisk | Class::Secret) => Treatment::LeftOutUnlessTicked,
        (Route::MovingDayFile, Class::SecurityCode) => Treatment::NeverIncluded,
        (Route::Saving, Class::HighRisk) => Treatment::SaveLabelled,
        (Route::Saving, Class::Secret | Class::SecurityCode) => Treatment::NotSaved,
    }
}

/// How often each kind was found. Holds numbers only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Findings {
    counts: [u32; Kind::ALL.len()],
}

impl Findings {
    pub fn is_empty(&self) -> bool {
        self.counts.iter().all(|&c| c == 0)
    }

    pub fn count(&self, kind: Kind) -> u32 {
        self.counts[kind as usize]
    }

    /// The kinds found with how often, in Kind::ALL order.
    pub fn kinds(&self) -> impl Iterator<Item = (Kind, u32)> + '_ {
        Kind::ALL
            .into_iter()
            .map(|k| (k, self.count(k)))
            .filter(|&(_, n)| n > 0)
    }

    /// The strictest treatment any found kind gets on this route; None when
    /// nothing was found.
    pub fn treatment(&self, route: Route) -> Option<Treatment> {
        self.kinds().map(|(k, _)| treatment(k, route)).max()
    }

    fn add(&mut self, kind: Kind) {
        let c = &mut self.counts[kind as usize];
        *c = c.saturating_add(1);
    }
}

/// Where one detail stands in a text (byte offsets on character boundaries).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
}

impl std::fmt::Debug for Hit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hit")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// What a scan writes: the counts, and the positions when a caller asked for them.
struct Scan<'a> {
    found: &'a mut Findings,
    hits: Option<&'a mut Vec<Hit>>,
    /// Where each kind was last counted, so a value named and shaped counts once,
    /// with the index of its hit.
    counted: [(usize, usize); Kind::ALL.len()],
}

impl Scan<'_> {
    /// `at` is what the rules count by; `range` is read only when positions are
    /// wanted, and widens the hit when the same detail is counted again.
    fn count(&mut self, kind: Kind, at: usize, range: impl FnOnce() -> (usize, usize)) {
        let (last, hit) = self.counted[kind as usize];
        let again = last == at;
        if !again {
            self.found.add(kind);
        }
        let mut index = hit;
        if let Some(hits) = self.hits.as_deref_mut() {
            let (start, end) = range();
            match hits.get_mut(hit).filter(|_| again) {
                Some(h) => {
                    h.start = h.start.min(start);
                    h.end = h.end.max(end);
                }
                None => {
                    index = hits.len();
                    hits.push(Hit { kind, start, end });
                }
            }
        }
        self.counted[kind as usize] = (at, index);
    }
}

/// J8 (decisions.id=971): the sensitivity of an imported fact. The file's hint, else
/// Personal; the app's own result counts only on a medical or financial match, and
/// only raises.
pub fn import_sensitivity(hint: Option<&str>, label: &str) -> Sensitivity {
    let base = match hint {
        Some("general") => Sensitivity::General,
        Some("medical") => Sensitivity::Medical,
        Some("financial") => Sensitivity::Financial,
        _ => Sensitivity::Personal,
    };
    let own = match classify_sensitivity(label) {
        "medical" => Sensitivity::Medical,
        "financial" => Sensitivity::Financial,
        _ => return base,
    };
    if own.severity() > base.severity() {
        own
    } else {
        base
    }
}

// ---------------------------------------------------------------------------
// The words that name a kind (data)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KindWords {
    fact_labels: Vec<String>,
    text_labels: Vec<String>,
    #[serde(default)]
    text_labels_needing_bank_words: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WordsFile {
    version: u32,
    kinds: std::collections::HashMap<String, KindWords>,
    fact_label_vetoes: Vec<String>,
    id_label_vetoes: Vec<String>,
    number_shape_vetoes: Vec<String>,
    bank_words: Vec<String>,
}

struct TextLabel {
    text: String,
    kind: Kind,
    needs_bank_words: bool,
}

struct Words {
    file: WordsFile,
    /// Text labels by first byte, longest first, so "pin code" wins over "pin".
    by_first: Vec<Vec<TextLabel>>,
}

const BUNDLED: &str = include_str!("../../../block_data/restricted_fact_kinds.json");

fn parse_words(json: &str) -> Result<Words, String> {
    let file: WordsFile = serde_json::from_str(json).map_err(|e| e.to_string())?;
    if file.version != 1 {
        return Err("unknown version".to_owned());
    }
    if file.kinds.len() != Kind::ALL.len() {
        return Err("every kind has exactly one entry".to_owned());
    }
    let mut by_first: Vec<Vec<TextLabel>> = (0..256).map(|_| Vec::new()).collect();
    for kind in Kind::ALL {
        let words = file
            .kinds
            .get(kind.id())
            .ok_or_else(|| format!("no entry for {}", kind.id()))?;
        let plain = words.text_labels.iter().map(|l| (l, false));
        let bank = words
            .text_labels_needing_bank_words
            .iter()
            .map(|l| (l, true));
        for (label, needs_bank_words) in plain.chain(bank) {
            // A recovery label is looked for only beside a run of list words.
            if kind == Kind::RecoveryPhrase {
                continue;
            }
            let first = *label.as_bytes().first().ok_or("empty label")?;
            by_first[first as usize].push(TextLabel {
                text: label.clone(),
                kind,
                needs_bank_words,
            });
        }
    }
    for list in &mut by_first {
        list.sort_by_key(|l| std::cmp::Reverse(l.text.len()));
    }
    Ok(Words { file, by_first })
}

/// The bundled file. It is compiled in and a test parses it, so a failure here is a
/// build mistake: stopping is right, and answering "nothing found" would not be.
fn words() -> &'static Words {
    static WORDS: OnceLock<Words> = OnceLock::new();
    WORDS.get_or_init(|| parse_words(BUNDLED).expect("restricted_fact_kinds.json is valid"))
}

// ---------------------------------------------------------------------------
// Text walking
// ---------------------------------------------------------------------------

// The distances below are in places (see places): bytes, with a white space that
// ends no line taken as one.

/// How far after a naming word its value may start. Forty is a few words
/// ("number is:"), so a form line or a sentence clause, not the next sentence.
const NEAR_AFTER: usize = 40;
/// "account number" counts only with a bank word this near, either side.
const BANK_WORDS_NEAR: usize = 120;
/// A serial, order or tracking word this near before a number means it is one of those.
const VETO_NEAR: usize = 24;
/// A recovery, seed, mnemonic or phrase word this near before a run of list words.
const PHRASE_LABEL_NEAR: usize = 80;
/// ...or this far into the run.
const PHRASE_LABEL_IN_RUN: usize = 16;
/// The most bytes read for the value after a password, PIN or key name.
const VALUE_READ: usize = 200;

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

/// The next run of ASCII letters and digits at or after `from`.
fn next_word(text: &[u8], from: usize) -> Option<(usize, usize)> {
    let start = from
        + text[from.min(text.len())..]
            .iter()
            .position(|&b| is_word_byte(b))?;
    let len = text[start..].iter().position(|&b| !is_word_byte(b));
    Some((start, len.map_or(text.len(), |l| start + l)))
}

fn floor_boundary(text: &str, mut i: usize) -> usize {
    i = i.min(text.len());
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// What a character takes of a distance below: a white space that ends no line one
/// place whatever its size, anything else one per byte, so a wide space reaches no
/// shorter than a plain one and ASCII text is measured as before (items.id=1087 P1).
fn places(c: char) -> usize {
    if is_inline_space(c) {
        1
    } else {
        c.len_utf8()
    }
}

/// The offset `n` places before `at` (see places), on a character boundary.
fn back(text: &str, at: usize, n: usize) -> usize {
    let mut at = floor_boundary(text, at);
    let mut left = n;
    for c in text[..at].chars().rev() {
        if left == 0 {
            break;
        }
        left = left.saturating_sub(places(c));
        at -= c.len_utf8();
    }
    at
}

/// The offset `n` places after `at` (see places), on a character boundary.
fn ahead(text: &str, at: usize, n: usize) -> usize {
    let mut at = floor_boundary(text, at);
    let mut left = n;
    for c in text[at..].chars() {
        let cost = places(c);
        if cost > left {
            break;
        }
        left -= cost;
        at += c.len_utf8();
    }
    at
}

/// `lower[a..b]`, widened to nothing outside the text and cut on char boundaries.
fn window(lower: &str, a: usize, b: usize) -> &str {
    &lower[floor_boundary(lower, a)..floor_boundary(lower, b)]
}

/// `needle` in `hay` with no letter or digit against either end. A space in
/// `needle` stands for any run of white space that ends no line (items.id=1087 P1:
/// "sort code").
fn has_word(hay: &str, needle: &str) -> bool {
    let h = hay.as_bytes();
    let mut words = needle.split(' ');
    let first = words.next().unwrap_or("");
    let rest: Vec<&str> = words.collect();
    hay.match_indices(first).any(|(i, m)| {
        let mut end = i + m.len();
        for word in &rest {
            let tail = &hay[end..];
            let spaced = tail.trim_start_matches(is_inline_space);
            if spaced.len() == tail.len() || !spaced.starts_with(word) {
                return false;
            }
            end += tail.len() - spaced.len() + word.len();
        }
        (i == 0 || !is_word_byte(h[i - 1])) && (end == h.len() || !is_word_byte(h[end]))
    })
}

/// A character that ends a line: '\n' and the others Unicode breaks a line at (UAX
/// 14, BK and NL: vertical tab, form feed, NEL, line and paragraph separator).
/// '\r' is not one: it is the other half of "\r\n".
fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// White space that ends no line. It counts like a plain space (items.id=1087).
fn is_inline_space(c: char) -> bool {
    c.is_whitespace() && !is_line_break(c)
}

/// `text` without `word` at its end when white space that ends no line stands
/// before the word, and without that white space.
fn strip_last_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_suffix(word)?;
    let kept = rest.trim_end_matches(is_inline_space);
    (kept.len() < rest.len()).then_some(kept)
}

/// Whether two words belong to one written number: white space, a dash, at most one
/// line break, nothing else.
fn joins(gap: &str) -> bool {
    // The longest joining gap is six characters of up to three bytes.
    if gap.len() > 18 {
        return false;
    }
    let mut breaks = 0;
    let mut dashes = 0;
    let mut chars = 0;
    for c in gap.chars() {
        chars += 1;
        match c {
            c if is_line_break(c) => breaks += 1,
            c if c.is_whitespace() => {}
            '-' | '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' => dashes += 1,
            _ => return false,
        }
    }
    chars > 0 && chars <= 6 && breaks <= 1 && dashes <= 1
}

/// Whether the text between a naming word and its value (`lower[from..to]`) ends the
/// thought: a blank line, or a full stop, ! or ? followed by space. The full stop of
/// "no." is read with the word before it, which the naming word may hold.
fn breaks_thought(lower: &str, from: usize, to: usize) -> bool {
    let gap = &lower[from..to];
    let mut newlines = 0;
    // Characters, not bytes: white space of any sort follows a full stop
    // (items.id=1087 P1).
    for (i, c) in gap.char_indices() {
        match c {
            '\n' => newlines += 1,
            '.' | '!' | '?' => {
                let abbreviation = c == '.' && {
                    let before = window(lower, (from + i).saturating_sub(8), from + i);
                    ["no", "nr", "num"]
                        .iter()
                        .any(|a| before.ends_with(a) && has_word(before, a))
                };
                if !abbreviation && gap[i + 1..].starts_with(char::is_whitespace) {
                    return true;
                }
            }
            _ if !c.is_whitespace() => newlines = 0,
            _ => {}
        }
        if newlines > 1 {
            return true;
        }
    }
    false
}

/// The number-shaped value that starts with the word at (start, end): words joined as
/// one number, each holding a digit. Returns (digits, letters and digits, end).
fn id_value(text: &str, start: usize, end: usize) -> (usize, usize, usize) {
    let t = text.as_bytes();
    let (mut s, mut e) = (start, end);
    let (mut digits, mut all) = (0, 0);
    let mut last = start;
    for _ in 0..8 {
        let word = &t[s..e];
        let d = word.iter().filter(|b| b.is_ascii_digit()).count();
        if d == 0 || all + word.len() > 30 {
            break;
        }
        digits += d;
        all += word.len();
        last = e;
        match next_word(t, e) {
            Some((ns, ne)) if joins(&text[e..ns]) => (s, e) = (ns, ne),
            _ => break,
        }
    }
    (digits, all, last)
}

/// 2031-03-12, 12 03 2031 or 20310312.
fn is_date(s: &str) -> bool {
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if s.len() == 8 && digits(s) {
        let part = |a: usize, b: usize| s[a..b].parse::<u32>().unwrap_or(0);
        let (year, month, day) = (part(0, 4), part(4, 6), part(6, 8));
        return (1900..=2099).contains(&year)
            && (1..=12).contains(&month)
            && (1..=31).contains(&day);
    }
    let parts: Vec<&str> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|p| !p.is_empty())
        .take(4)
        .collect();
    if parts.len() != 3 || !parts.iter().all(|p| digits(p)) {
        return false;
    }
    let [a, b, c] = [parts[0].len(), parts[1].len(), parts[2].len()];
    b <= 2 && ((a == 4 && c <= 2) || (a <= 2 && c == 4))
}

/// An identity or account number as a value beside its naming words.
fn is_id_value(text: &str, start: usize, end: usize) -> bool {
    let (digits, all, last) = id_value(text, start, end);
    if digits < 5 || !(5..=24).contains(&all) || is_date(&text[start..last]) {
        return false;
    }
    // An amount of money is not an identity number.
    let before = text[..start].trim_end();
    !["$", "£", "€"].iter().any(|c| before.ends_with(c))
}

/// What may stand between "order" or "serial" and the number it names.
const NAMING_FILLERS: [&str; 9] = [
    "number",
    "no",
    "num",
    "nr",
    "ref",
    "reference",
    "id",
    "code",
    "is",
];

/// Whether `veto` names the number that follows `before`: "order number: N" does,
/// "I paid for the order with N" does not.
fn names_the_number(before: &str, veto: &str) -> bool {
    before.rmatch_indices(veto).any(|(i, m)| {
        let starts = i == 0 || !is_word_byte(before.as_bytes()[i - 1]);
        starts
            && before[i + m.len()..]
                .split(|c: char| !c.is_alphabetic())
                .all(|w| w.is_empty() || w == "s" || NAMING_FILLERS.contains(&w))
    })
}

/// Words between a naming word and a number that make it one to ring.
const NUMBER_TO_RING: [&str; 9] = [
    "phone",
    "telephone",
    "tel",
    "call",
    "ring",
    "fax",
    "helpline",
    "office",
    "queries",
];

/// Where the value of an identity or account kind starts after its naming words.
fn id_value_after(text: &str, lower: &str, label_end: usize) -> Option<usize> {
    let mut at = label_end;
    let near = ahead(lower, label_end, NEAR_AFTER);
    while let Some((s, e)) = next_word(text.as_bytes(), at) {
        if s > near || breaks_thought(lower, label_end, s) {
            return None;
        }
        if is_id_value(text, s, e) {
            // "Passport office, phone 0300 ..." is a number to ring.
            let between = &lower[label_end..s];
            let rings = NUMBER_TO_RING.iter().any(|w| has_word(between, w));
            return (!rings).then_some(s);
        }
        // A number refused whole (a date) is not read again from its middle. A word
        // of letters before the digits ("MORGA 657054") is stepped over.
        at = e.max(id_value(text, s, e).2);
    }
    None
}

/// "X1234567 is my passport number", "X1234567 (passport)".
fn id_value_before(lower: &str, label_start: usize) -> Option<usize> {
    let from = back(lower, label_start, NEAR_AFTER);
    let mut before = lower[from..label_start].trim_end();
    if let Some(b) = before.strip_suffix('(') {
        before = b.trim_end();
    } else {
        for owner in ["my", "your", "the", "his", "her", "their"] {
            if let Some(b) = strip_last_word(before, owner) {
                before = b;
                break;
            }
        }
        before = strip_last_word(before, "is")?.trim_end();
        // "X1234567, which is my ..."
        before = strip_last_word(before, "which")
            .and_then(|b| b.strip_suffix(','))
            .unwrap_or(before);
    }
    let word_len = before
        .bytes()
        .rev()
        .take_while(|&b| is_word_byte(b) || b == b'-')
        .count();
    let tail = &before[before.len() - word_len..];
    let digits = tail.bytes().filter(u8::is_ascii_digit).count();
    if digits < 5 || tail.len() > 24 || is_date(tail) {
        return None;
    }
    // Its place in the text: the last occurrence before the label.
    lower[from..label_start].rfind(tail).map(|i| from + i)
}

/// Words that follow "password is" without being one.
const NOT_A_SECRET: [&str; 47] = [
    "required",
    "incorrect",
    "wrong",
    "correct",
    "case",
    "not",
    "now",
    "the",
    "a",
    "an",
    "your",
    "my",
    "changed",
    "expired",
    "ready",
    "protected",
    "set",
    "reset",
    "invalid",
    "too",
    "at",
    "in",
    "on",
    "here",
    "below",
    "above",
    "attached",
    "needed",
    "optional",
    "empty",
    "missing",
    "weak",
    "strong",
    "valid",
    "confirmed",
    "updated",
    "stored",
    "safe",
    "secure",
    "different",
    "same",
    "still",
    "never",
    "kept",
    "see",
    "sent",
    "important",
];

// Values of several words (items.id=1087). A passphrase has no fixed end, so it is
// cut by a bounded rule: the closing quote of a quoted value; else plain words on
// one line until punctuation, a number, a field name or an ordinary joining word,
// PHRASE_WORDS at most. Everything is read inside VALUE_READ bytes of the start.

/// The most words taken for one password or passphrase.
const PHRASE_WORDS: usize = 8;
/// The most digits in a PIN written in groups or in words.
const PIN_DIGITS: usize = 12;

/// Words that are taken to end a passphrase: they join or follow a sentence.
const ENDS_A_PHRASE: &str = " a about after again also am an and any anyway are as at \
    be because been before behind below above beside between btw but by can cannot \
    cheers could day did do does don each email every for from had has have he her \
    here his how however i if in inside into is it its just last let login may me \
    might month must my near new next no not now of ok okay old on onto or our over \
    please regards see she should since sincerely so still than thank thanks that \
    the their them then there these they this those though time to today tomorrow \
    tonight too under unless until user username was we week were what when where \
    which while who whom why will with work works would year yes yesterday yet you \
    your ";

fn ends_a_phrase(word: &str) -> bool {
    let word = word.to_ascii_lowercase();
    ENDS_A_PHRASE.split_ascii_whitespace().any(|w| w == word)
}

/// The closing mark for the quote that stands before a value.
fn closing_quote(open: char) -> Option<char> {
    match open {
        '"' | '\'' | '`' | '*' => Some(open),
        '\u{201c}' => Some('\u{201d}'),
        '\u{2018}' => Some('\u{2019}'),
        _ => None,
    }
}

/// Where the quoted value that starts at `at` ends: the closing quote on its line.
fn quoted_end(text: &str, at: usize) -> Option<usize> {
    let close = closing_quote(text.get(..at)?.chars().next_back()?)?;
    let tail = window(text, at, at + VALUE_READ);
    let line = &tail[..tail.find('\n').unwrap_or(tail.len())];
    line.match_indices(close)
        // An apostrophe inside a word closes nothing.
        .find(|&(i, m)| {
            !matches!(close, '\'' | '\u{2019}')
                || !line[i + m.len()..].starts_with(char::is_alphanumeric)
        })
        .map(|(i, _)| at + i)
        .filter(|&end| end > at)
}

/// Where a run of plain words that starts at `at` ends, with how many words it has
/// and whether a later one reads as prose ("-ing", "-ed", "-ly"). None when the
/// first word is not plain or has punctuation on it.
fn phrase_end(text: &str, at: usize) -> Option<(usize, usize, bool)> {
    let limit = floor_boundary(text, at + VALUE_READ);
    let word_at = |from: usize| {
        let tail = &text[from..limit];
        let raw = &tail[..tail.find(char::is_whitespace).unwrap_or(tail.len())];
        let word = raw.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '"', '\'', '*', '`']);
        (raw, word)
    };
    let (raw, first) = word_at(at);
    if first.is_empty() || raw != first || !first.chars().all(char::is_alphabetic) {
        return None;
    }
    // After a lower-case first word, a capital starts a new sentence.
    let lower_only = first.chars().all(char::is_lowercase);
    let (mut end, mut words, mut prose) = (at + first.len(), 1, false);
    while words < PHRASE_WORDS {
        // Up to three characters of white space that ends no line; a lone '\r'
        // ends the line too (items.id=1087 P1).
        let rest = &text[end..limit];
        let gap_text = &rest[..rest.len()
            - rest
                .trim_start_matches(|c| is_inline_space(c) && c != '\r')
                .len()];
        let gap = gap_text.len();
        if gap == 0 || gap_text.chars().count() > 3 {
            break;
        }
        let (raw, word) = word_at(end + gap);
        let number =
            !word.is_empty() && word.len() <= 4 && word.bytes().all(|b| b.is_ascii_digit());
        let plain = !word.is_empty()
            && word.chars().all(char::is_alphabetic)
            && !(lower_only && word.chars().any(char::is_uppercase))
            && !ends_a_phrase(word);
        // "Username:" names the next field.
        if !(plain || number) || raw[word.len()..].starts_with(':') {
            break;
        }
        prose |= ["ing", "ed", "ly"].iter().any(|s| word.ends_with(s));
        end += gap + word.len();
        words += 1;
        if number || raw != word {
            break;
        }
    }
    Some((end, words, prose))
}

/// Whether a value that begins with a word of NOT_A_SECRET is a passphrase all the
/// same ("correct horse battery staple"): four plain words or more, none of them
/// reading as prose.
fn opens_a_phrase(text: &str, at: usize, first: &str) -> bool {
    !ends_a_phrase(first)
        && !["ing", "ed", "ly"].iter().any(|s| first.ends_with(s))
        && phrase_end(text, at).is_some_and(|(_, words, prose)| words >= 4 && !prose)
}

/// The end of a password that starts at `at`.
fn password_end(text: &str, at: usize, ends: &mut Ends) -> usize {
    let one = ends.secret(text, at);
    if let Some(end) = quoted_end(text, at) {
        return end;
    }
    phrase_end(text, at).map_or(one, |(end, _, _)| end.max(one))
}

const DIGIT_WORDS: [&str; 11] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "oh",
];

/// `word` without the sentence's punctuation after it.
fn unmarked(word: &str) -> &str {
    word.trim_end_matches(['.', ',', ';', ')', '"', '\'', '*', '`', '!', '?'])
}

/// Where a PIN that starts at `at` ends: one group of digits, more groups of the
/// same size one space (of any sort but a tab) apart, or four or more digits written as words. `direct`
/// (no ':' or "is" before it) takes one group only.
fn pin_end(text: &str, at: usize, direct: bool) -> Option<usize> {
    let tail = window(text, at, at + VALUE_READ);
    // A tab is the next cell of a table.
    let cut = |c: char| is_line_break(c) || matches!(c, '\r' | '\t');
    let line = &tail[..tail.find(cut).unwrap_or(tail.len())];
    let token = line.split(char::is_whitespace).next()?;
    let is_word = |w: &str| DIGIT_WORDS.iter().any(|d| d.eq_ignore_ascii_case(w));
    let spelled = is_word(unmarked(token));
    let first = unmarked(token);
    if !spelled && !first.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let size = first.len();
    let mut digits = if spelled { 1 } else { size };
    let mut end = at + first.len();
    let mut more = unmarked(token) == token && !direct && (spelled || matches!(size, 1 | 2 | 4));
    while more {
        // `more` is set only when the word ends at the white space after it.
        let mut after = line[end - at..].chars();
        let Some(space) = after.next() else { break };
        let Some(next) = after.as_str().split(char::is_whitespace).next() else {
            break;
        };
        let word = unmarked(next);
        let same = if spelled {
            is_word(word)
        } else {
            word.len() == size && word.bytes().all(|b| b.is_ascii_digit())
        };
        let add = if spelled { 1 } else { size };
        if !same || digits + add > PIN_DIGITS {
            break;
        }
        digits += add;
        end += space.len_utf8() + word.len();
        more = word == next;
    }
    let single = !spelled && (4..=8).contains(&size) && digits == size;
    (single || (4..=PIN_DIGITS).contains(&digits) && (spelled || digits > size)).then_some(end)
}

/// What a secret's naming word is followed by.
#[derive(Clone, Copy, PartialEq)]
enum Secret {
    Password,
    Pin,
    Key,
}

/// "password Rm4!vexed", "passcode 884120", "password to Harbour2031lamp": with no
/// connector a value counts only if it holds a letter and a digit, or four digits.
fn password_straight_after(text: &str, lower: &str, label_end: usize) -> Option<usize> {
    let tail = window(lower, label_end, label_end + VALUE_READ);
    let mut rest = tail.trim_start_matches(is_inline_space);
    if let Some(after) = rest.strip_prefix("to") {
        let value = after.trim_start_matches(is_inline_space);
        if value.len() < after.len() {
            rest = value;
        }
    }
    let at = label_end + tail.len() - rest.len();
    // The value starts at `at` itself: a token on a later line is not it.
    let token = window(text, at, label_end + VALUE_READ)
        .split(char::is_whitespace)
        .next()?
        .trim_end_matches(['.', ',', ';', ')', '"', '\'', '!', '?']);
    let digits = token.bytes().filter(u8::is_ascii_digit).count();
    let letters = token.bytes().any(|b| b.is_ascii_alphabetic());
    let ok = (4..=128).contains(&token.len())
        && token.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !token.starts_with("http")
        && (digits >= 4 || (letters && digits > 0));
    ok.then_some(at)
}

/// The first connector in `rest` that joins a secret's name to its value, as (where
/// it starts, where it ends): ':' or '=', or "is", "was" or "are" with white space
/// that ends no line on both sides ("is" may also end its line). items.id=1087 P1.
fn connector_in(rest: &str) -> Option<(usize, usize)> {
    let marks = [":", "="]
        .iter()
        .filter_map(|m| rest.find(m).map(|i| (i, i + m.len())));
    let words = ["is", "was", "are"].iter().filter_map(|&w| {
        rest.match_indices(w).find_map(|(i, _)| {
            let space = rest[..i]
                .chars()
                .next_back()
                .filter(|&c| is_inline_space(c))?;
            let after = rest[i + w.len()..].chars().next();
            let ends = after.is_some_and(is_inline_space) || (w == "is" && after == Some('\n'));
            ends.then_some((i - space.len_utf8(), i + w.len()))
        })
    });
    marks.chain(words).min_by_key(|&(i, _)| i)
}

/// The value of a password, PIN or labelled key: after ':', '=', "is" or "was" on
/// the same line (the next line when the connector ends it). A PIN may also follow
/// its word directly. Returns where the value starts.
fn secret_value_after(text: &str, lower: &str, label_end: usize, what: Secret) -> Option<usize> {
    if what == Secret::Password {
        if let Some(at) = password_straight_after(text, lower, label_end) {
            return Some(at);
        }
    }
    let rest = &lower[label_end..ahead(lower, label_end, NEAR_AFTER)];
    let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
    let connector = connector_in(rest).filter(|&(i, _)| i <= line.len());
    let mut at = match connector {
        Some((i, c_end)) if !breaks_thought(lower, label_end, label_end + i) => label_end + c_end,
        _ if what == Secret::Pin => label_end,
        _ => return None,
    };
    let direct = connector.is_none();
    // Cut to a bounded piece first: the rest of the text must never be walked from
    // one naming word, or a long run of them takes quadratic time.
    let tail = window(text, at, at + VALUE_READ);
    let token = tail.split_whitespace().next().unwrap_or("");
    let token = token.trim_start_matches(['"', '\'', '(', '*', '`', '\u{201c}', '\u{2018}']);
    at += tail.find(token).unwrap_or(0);
    let token = token.trim_end_matches(['.', ',', ';', ')', '"', '\'', '*', '`', '!', '?']);
    let ok = match what {
        Secret::Pin => pin_end(text, at, direct).is_some() && (!direct || at - label_end <= 8),
        Secret::Password => {
            // A quoted passphrase counts whatever its first word is.
            let quoted =
                quoted_end(text, at).is_some_and(|end| text[at..end].contains(is_inline_space));
            quoted
                || (3..=128).contains(&token.len())
                    && token.chars().any(char::is_alphanumeric)
                    && !token.starts_with("http")
                    && !token.starts_with(['[', '<', '{'])
                    && (!NOT_A_SECRET.contains(&token.to_ascii_lowercase().as_str())
                        || opens_a_phrase(text, at, token))
        }
        Secret::Key => token.len() >= 12 && token.bytes().any(|b| b.is_ascii_digit()),
    };
    ok.then_some(at)
}

/// The three or four digits after a card security code's name.
fn security_code_after(text: &str, lower: &str, label_end: usize) -> Option<usize> {
    let mut at = label_end;
    let near = ahead(lower, label_end, NEAR_AFTER);
    while let Some((s, e)) = next_word(text.as_bytes(), at) {
        if s > near || breaks_thought(lower, label_end, s) {
            return None;
        }
        let w = &text.as_bytes()[s..e];
        if (3..=4).contains(&w.len()) && w.iter().all(u8::is_ascii_digit) {
            return Some(s);
        }
        at = e;
    }
    None
}

// ---------------------------------------------------------------------------
// Shapes
// ---------------------------------------------------------------------------

fn luhn(digits: &[u8]) -> bool {
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| {
            let d = u32::from(d) * if i % 2 == 1 { 2 } else { 1 };
            if d > 9 {
                d - 9
            } else {
                d
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

/// Whether a card brand issues numbers that begin this way at this length.
fn card_brand(d: &[u8]) -> bool {
    let len = d.len();
    let head = |n: usize| d.iter().take(n).fold(0u32, |a, &b| a * 10 + u32::from(b));
    let (two, three, four) = (head(2), head(3), head(4));
    match () {
        _ if d[0] == 4 => matches!(len, 13 | 16 | 19),
        _ if (51..=55).contains(&two) || (2221..=2720).contains(&four) => len == 16,
        _ if two == 34 || two == 37 => len == 15,
        _ if four == 6011 || two == 65 || (644..=649).contains(&three) => matches!(len, 16 | 19),
        _ if (3528..=3589).contains(&four) => (16..=19).contains(&len),
        _ if (300..=305).contains(&three) || matches!(two, 36 | 38 | 39) => len == 14,
        _ if two == 62 => (16..=19).contains(&len),
        _ if matches!(four, 5018 | 5020 | 5038 | 6304 | 6759) => (16..=19).contains(&len),
        _ => false,
    }
}

/// A card number written from the word at `start`: one group, or groups of four or
/// more digits with a shorter last one. Returns where the longest match ends.
fn card_at(text: &str, start: usize, end: usize) -> Option<usize> {
    let t = text.as_bytes();
    let mut digits = [0u8; 19];
    let mut n = 0;
    let (mut s, mut e) = (start, end);
    let mut found = None;
    loop {
        let word = &t[s..e];
        if n + word.len() > 19 || !word.iter().all(u8::is_ascii_digit) {
            break;
        }
        for &b in word {
            digits[n] = b - b'0';
            n += 1;
        }
        if n >= 13 && card_brand(&digits[..n]) && luhn(&digits[..n]) {
            found = Some(e);
        }
        if word.len() < 4 {
            break;
        }
        match next_word(t, e) {
            Some((ns, ne)) if joins(&text[e..ns]) => (s, e) = (ns, ne),
            _ => break,
        }
    }
    found
}

/// Whether the word at `start` is glued to something that makes it part of another
/// thing: a phone's '+', or the fraction of a decimal.
fn glued_before(text: &[u8], start: usize) -> bool {
    match start.checked_sub(1).map(|i| text[i]) {
        Some(b'+') => true,
        Some(b'.' | b',') => start >= 2 && text[start - 2].is_ascii_digit(),
        _ => false,
    }
}

fn iban_length(country: &str) -> Option<usize> {
    const LENGTHS: &str = "AD24 AE23 AL28 AT20 AZ28 BA20 BE16 BG22 BH22 BR29 BY28 CH21 CR22 CY28 \
         CZ24 DE22 DK18 DO28 EE20 EG29 ES24 FI18 FO18 FR27 GB22 GE22 GI23 GL18 GR27 GT28 HR21 \
         HU28 IE22 IL23 IQ23 IS26 IT27 JO30 KW30 KZ20 LB28 LC32 LI21 LT20 LU20 LV21 MC27 MD24 \
         ME22 MK19 MR27 MT31 MU30 NL18 NO15 PK24 PL28 PS29 PT25 QA29 RO24 RS22 SA24 SC31 SE24 \
         SI19 SK24 SM27 ST25 SV28 TL23 TN24 TR26 UA29 VA22 VG24 XK20";
    LENGTHS
        .split_ascii_whitespace()
        .find(|e| e[..2].eq_ignore_ascii_case(country))
        .and_then(|e| e[2..].parse().ok())
}

fn iban_checksum(iban: &[u8]) -> bool {
    let mut rem = 0u32;
    for &b in iban[4..].iter().chain(&iban[..4]) {
        let v = match b {
            b'0'..=b'9' => u32::from(b - b'0'),
            _ => u32::from(b.to_ascii_uppercase() - b'A') + 10,
        };
        rem = (rem * if v > 9 { 100 } else { 10 } + v) % 97;
    }
    rem == 1
}

/// An IBAN written from the word at `start`, grouped or not. Returns where it ends.
fn iban_at(text: &str, start: usize, end: usize) -> Option<usize> {
    let t = text.as_bytes();
    let head = &t[start..end];
    if head.len() < 4
        || !head[0].is_ascii_alphabetic()
        || !head[1].is_ascii_alphabetic()
        || !head[2].is_ascii_digit()
        || !head[3].is_ascii_digit()
    {
        return None;
    }
    let want = iban_length(&text[start..start + 2])?;
    let mut joined = Vec::with_capacity(want);
    let (mut s, mut e) = (start, end);
    loop {
        if joined.len() + (e - s) > want {
            return None;
        }
        joined.extend_from_slice(&t[s..e]);
        if joined.len() == want {
            return iban_checksum(&joined).then_some(e);
        }
        match next_word(t, e) {
            Some((ns, ne)) if joins(&text[e..ns]) => (s, e) = (ns, ne),
            _ => return None,
        }
    }
}

/// US social security number written 3-2-4. Returns where it ends.
fn us_ssn_at(text: &str, start: usize, end: usize) -> Option<usize> {
    let t = text.as_bytes();
    let group = |s: usize, e: usize, len: usize| {
        (e - s == len && t[s..e].iter().all(u8::is_ascii_digit)).then(|| &text[s..e])
    };
    let area = group(start, end, 3)?;
    let (s2, e2) = next_word(t, end)?;
    let (s3, e3) = next_word(t, e2)?;
    // The two separators are alike: a dash, a space of any sort or a line break.
    let separator = |gap: &str| {
        let mut chars = gap.chars();
        match (chars.next(), chars.next()) {
            (Some('-'), None) => Some('-'),
            (Some(c), None) if is_line_break(c) => Some('\n'),
            (Some(c), None) if c.is_whitespace() => Some(' '),
            _ => None,
        }
    };
    let first = separator(&text[end..s2])?;
    if separator(&text[e2..s3]) != Some(first) {
        return None;
    }
    let middle = group(s2, e2, 2)?;
    let serial = group(s3, e3, 4)?;
    let valid = area != "000" && area != "666" && !area.starts_with('9');
    (valid && middle != "00" && serial != "0000").then_some(e3)
}

/// UK National Insurance number: AB123456C or AB 12 34 56 C. Returns where it ends.
fn uk_ni_at(text: &str, start: usize, end: usize) -> Option<usize> {
    let t = text.as_bytes();
    let mut joined = [0u8; 9];
    let mut n = 0;
    let (mut s, mut e) = (start, end);
    loop {
        if n + (e - s) > 9 {
            return None;
        }
        joined[n..n + (e - s)].copy_from_slice(&t[s..e]);
        n += e - s;
        if n == 9 {
            break;
        }
        match next_word(t, e) {
            Some((ns, ne)) if joins(&text[e..ns]) => (s, e) = (ns, ne),
            _ => return None,
        }
    }
    let first = !b"DFIQUV".contains(&joined[0]);
    let second = !b"DFIOQUV".contains(&joined[1]);
    let prefix = &joined[..2];
    let ok = joined[0].is_ascii_uppercase()
        && joined[1].is_ascii_uppercase()
        && first
        && second
        && ![b"BG", b"GB", b"KN", b"NK", b"NT", b"TN", b"ZZ"]
            .iter()
            .any(|p| prefix == *p)
        && joined[2..8].iter().all(u8::is_ascii_digit)
        && matches!(joined[8], b'A'..=b'D');
    ok.then_some(e)
}

/// (prefix, fewest characters in all).
const KEY_PREFIXES: [(&str, usize); 17] = [
    ("sk-", 20),
    ("sk_live_", 20),
    ("rk_live_", 20),
    ("ghp_", 30),
    ("gho_", 30),
    ("ghs_", 30),
    ("ghu_", 30),
    ("ghr_", 30),
    ("github_pat_", 30),
    ("glpat-", 20),
    ("hf_", 30),
    ("xoxb-", 20),
    ("xoxp-", 20),
    ("xoxa-", 20),
    ("xoxs-", 20),
    ("AKIA", 20),
    ("AIza", 35),
];

/// Where the words after "-----BEGIN" start when the word at `start` is that
/// BEGIN: white space of any sort that ends no line follows it (items.id=1087 P1).
fn key_header_words(text: &str, start: usize) -> Option<usize> {
    let after = text[start..].strip_prefix("BEGIN")?;
    let words = after.trim_start_matches(is_inline_space);
    (words.len() < after.len() && text.as_bytes()[..start].ends_with(b"-----"))
        .then_some(text.len() - words.len())
}

/// An API key or a private key block starting at the word at `start`.
fn key_at(text: &str, start: usize) -> Option<usize> {
    let t = text.as_bytes();
    let part = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    if let Some(words) = key_header_words(text, start) {
        let line = window(text, words, start + 48);
        return has_word(line, "PRIVATE KEY").then_some(words);
    }
    if start > 0 && part(t[start - 1]) {
        return None;
    }
    let (prefix, min) = KEY_PREFIXES
        .iter()
        .find(|(p, _)| t[start..].starts_with(p.as_bytes()))?;
    let len = t[start..].iter().take_while(|&&b| part(b)).count();
    let digit = t[start + prefix.len()..start + len]
        .iter()
        .any(u8::is_ascii_digit);
    (len >= *min && digit).then_some(start + len)
}

// ---------------------------------------------------------------------------
// Recovery phrases (decisions.id=1003 D3)
// ---------------------------------------------------------------------------

/// Whether these word-list positions carry a correct BIP39 checksum.
fn bip39_checksum(indices: &[u16]) -> bool {
    let mut bits = [0u8; 33];
    for (i, &ix) in indices.iter().enumerate() {
        for b in 0..11 {
            if ix & (1 << (10 - b)) != 0 {
                let at = i * 11 + b;
                bits[at / 8] |= 0x80 >> (at % 8);
            }
        }
    }
    // 33 bits of phrase hold 32 of entropy and 1 of checksum.
    let check_bits = indices.len() / 3;
    let entropy = check_bits * 4;
    let hash = Sha256::digest(&bits[..entropy]);
    let mask = 0xffu8 << (8 - check_bits);
    hash[0] & mask == bits[entropy] & mask
}

/// The run of word-list words being read: its last 24 positions and its length.
#[derive(Default)]
struct PhraseRun {
    last: [u16; 24],
    len: usize,
    start: usize,
    end: usize,
    valid: bool,
}

impl PhraseRun {
    fn close_if(&mut self, ends: bool, lower: &str) -> Option<(usize, usize)> {
        if ends {
            self.close(lower)
        } else {
            None
        }
    }

    fn push(&mut self, index: u16, start: usize, end: usize) {
        if self.len == 0 {
            self.start = start;
        }
        self.last[self.len % 24] = index;
        self.len += 1;
        self.end = end;
        if self.valid {
            return;
        }
        let mut window = [0u16; 24];
        for size in [12, 15, 18, 21, 24] {
            if self.len < size {
                break;
            }
            for (k, w) in window[..size].iter_mut().enumerate() {
                *w = self.last[(self.len - size + k) % 24];
            }
            if bip39_checksum(&window[..size]) {
                self.valid = true;
                return;
            }
        }
    }

    /// Ends the run; where it stood when it was a phrase.
    fn close(&mut self, lower: &str) -> Option<(usize, usize)> {
        let found = self.len >= 12
            && (self.valid || {
                // "seed" and "phrase" are list words themselves, so the naming
                // words may be the first of the run.
                let before = &lower[back(lower, self.start, PHRASE_LABEL_NEAR)
                    ..ahead(lower, self.start, PHRASE_LABEL_IN_RUN)];
                words()
                    .file
                    .kinds
                    .get(Kind::RecoveryPhrase.id())
                    .is_some_and(|k| k.text_labels.iter().any(|l| has_word(before, l)))
            });
        let range = (self.start, self.end);
        *self = PhraseRun::default();
        found.then_some(range)
    }
}

/// Between two words of a written phrase: space, commas, and list numbering.
fn phrase_gap(gap: &str) -> bool {
    gap.len() <= 12
        && gap
            .chars()
            .all(|c| c.is_whitespace() || c.is_ascii_digit() || ",.;:)(-*•".contains(c))
}

fn list_index(word: &str) -> Option<u16> {
    if !(3..=8).contains(&word.len()) || !word.bytes().all(|b| b.is_ascii_lowercase()) {
        return None;
    }
    bip39::Language::English.find_word(word)
}

// ---------------------------------------------------------------------------
// Where a detail ends (items.id=1087)
//
// The rules above say where a value STARTS; taking it out of a text needs all of
// it. These only widen a range and decide nothing. LINEAR TIME holds here too: an
// end already walked to is remembered, never walked to again from inside it.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Ends {
    token: usize,
    key_block: usize,
}

impl Ends {
    /// The end of the run of characters with no space in it that holds `at`.
    fn token(&mut self, text: &str, at: usize) -> usize {
        if at >= self.token {
            self.token = text[at..]
                .find(char::is_whitespace)
                .map_or(text.len(), |i| at + i);
        }
        self.token
    }

    /// A password or key: its token, without the sentence's own punctuation.
    fn secret(&mut self, text: &str, at: usize) -> usize {
        let end = self.token(text, at);
        // A token longer than any sentence mark run is cut only at its last bytes.
        let tail = &text.as_bytes()[at..end];
        let marks = tail
            .iter()
            .rev()
            .take(4)
            .take_while(|b| b".,;)\"'`*".contains(b))
            .count();
        end - marks.min(tail.len().saturating_sub(1))
    }

    /// The end of the private key block whose "BEGIN " is at `at`: its END line,
    /// else the end of the text.
    fn key_block(&mut self, text: &str, at: usize) -> usize {
        if at >= self.key_block {
            self.key_block = text[at..].find("-----END").map_or(text.len(), |i| {
                let from = at + i;
                text[from..].find('\n').map_or(text.len(), |l| from + l)
            });
        }
        self.key_block
    }
}

/// The range of an identity or account value that starts at `start`: the words
/// joined as one number, and what a full stop or slash still joins to it
/// ("12345.67890").
fn id_range(text: &str, start: usize) -> (usize, usize) {
    let t = text.as_bytes();
    let Some((s, e)) = next_word(t, start) else {
        return (start, text.len());
    };
    let mut end = id_value(text, s, e).2.max(e);
    for _ in 0..8 {
        if !matches!(t.get(end), Some(b'.' | b'/')) {
            break;
        }
        match next_word(t, end + 1) {
            Some((ns, ne)) if ns == end + 1 && t[ns..ne].iter().any(u8::is_ascii_digit) => {
                end = ne;
            }
            _ => break,
        }
    }
    (start, end)
}

/// For a value found before its naming words: the digit words joined to it from
/// the left ("1234 56789 is my passport number").
fn joined_before(text: &str, mut start: usize) -> usize {
    let t = text.as_bytes();
    for _ in 0..8 {
        let mut e = start;
        while e > 0 && start - e < 18 && !is_word_byte(t[e - 1]) {
            e -= 1;
        }
        let mut s = e;
        while s > 0 && e - s < 30 && is_word_byte(t[s - 1]) {
            s -= 1;
        }
        if s == e
            || !text.is_char_boundary(e)
            || !joins(&text[e..start])
            || !t[s..e].iter().any(u8::is_ascii_digit)
        {
            break;
        }
        start = s;
    }
    start
}

// ---------------------------------------------------------------------------
// The scan
// ---------------------------------------------------------------------------

/// Read `text`. `number_shapes` is false for a fact whose label says its value is a
/// serial number or the like.
fn scan(text: &str, number_shapes: bool, found: &mut Findings, hits: Option<&mut Vec<Hit>>) {
    let words = words();
    // ASCII lowering keeps every byte where it was. label_end also takes a curly
    // apostrophe where a label has a straight one.
    let lower = text.to_ascii_lowercase();
    let t = text.as_bytes();
    let mut out = Scan {
        found,
        hits,
        counted: [(usize::MAX, usize::MAX); Kind::ALL.len()],
    };
    let mut ends = Ends::default();
    // Words before this are part of a detail already counted.
    let mut shaped_to = 0;
    let mut run = PhraseRun::default();
    let mut at = 0;
    let mut previous_end = 0;

    while let Some((s, e)) = next_word(t, at) {
        at = e;

        // Recovery phrase.
        let lowered = &lower[s..e];
        let index = list_index(lowered);
        let continues = run.len == 0 || phrase_gap(&text[previous_end..s]);
        let numbering = e - s <= 2 && t[s..e].iter().all(u8::is_ascii_digit);
        let ends_run = !continues || (index.is_none() && !numbering);
        if let Some(range) = run.close_if(ends_run, &lower) {
            out.count(Kind::RecoveryPhrase, previous_end, || range);
        }
        if let Some(ix) = index {
            run.push(ix, s, e);
        }
        previous_end = e;

        // Shapes.
        if s >= shaped_to {
            let veto = || {
                let before = &lower[back(&lower, s, VETO_NEAR)..s];
                !has_word(before, "card")
                    && words
                        .file
                        .number_shape_vetoes
                        .iter()
                        .any(|v| names_the_number(before, v))
            };
            let shape = if let Some(end) = key_at(text, s) {
                Some((Kind::ApiKey, end))
            } else if let Some(end) = iban_at(text, s, e) {
                Some((Kind::Iban, end))
            } else if !number_shapes || glued_before(t, s) {
                None
            } else if let Some(end) = card_at(text, s, e).filter(|_| !veto()) {
                Some((Kind::CardNumber, end))
            } else if let Some(end) = us_ssn_at(text, s, e).filter(|_| !veto()) {
                Some((Kind::NationalIdentityNumber, end))
            } else {
                uk_ni_at(text, s, e)
                    .filter(|_| !veto())
                    .map(|end| (Kind::NationalIdentityNumber, end))
            };
            if let Some((kind, end)) = shape {
                out.count(kind, s, || {
                    if kind == Kind::ApiKey && key_header_words(text, s).is_some() {
                        let dashes = t[..s].iter().rev().take_while(|&&b| b == b'-').take(5);
                        (s - dashes.count(), ends.key_block(text, s))
                    } else {
                        (s, end)
                    }
                });
                shaped_to = end;
            }
        }

        // Naming words.
        let starts_word = s == 0 || !is_word_byte(t[s - 1]);
        if !starts_word {
            continue;
        }
        for label in &words.by_first[lower.as_bytes()[s] as usize] {
            let Some(end) = label_end(&lower, s, &label.text) else {
                continue;
            };
            let value = match label.kind.class() {
                Class::SecurityCode => security_code_after(text, &lower, end),
                Class::Secret => {
                    let what = match label.kind {
                        Kind::Pin => Secret::Pin,
                        Kind::ApiKey => Secret::Key,
                        _ => Secret::Password,
                    };
                    // Six digits after "pin code" is a postcode.
                    secret_value_after(text, &lower, end, what).filter(|&v| {
                        label.text != "pin code"
                            || pin_end(text, v, false).map_or(0, |end| {
                                t[v..end].iter().filter(|b| b.is_ascii_digit()).count()
                            }) != 6
                    })
                }
                Class::HighRisk => id_value_after(text, &lower, end)
                    .or_else(|| id_value_before(&lower, s))
                    .filter(|_| {
                        !label.needs_bank_words || {
                            let near = &lower[back(&lower, s, BANK_WORDS_NEAR)
                                ..ahead(&lower, end, BANK_WORDS_NEAR)];
                            words.file.bank_words.iter().any(|w| has_word(near, w))
                        }
                    }),
            };
            if let Some(v) = value {
                out.count(label.kind, v, || match label.kind.class() {
                    Class::HighRisk if v < s => id_range(text, joined_before(text, v)),
                    Class::HighRisk => id_range(text, v),
                    Class::SecurityCode => (v, next_word(t, v).map_or(text.len(), |w| w.1)),
                    // A direct PIN is one group: pin_end reads no further there.
                    Class::Secret if label.kind == Kind::Pin => {
                        let direct = text[end..v].trim().is_empty();
                        (v, pin_end(text, v, direct).unwrap_or(v))
                    }
                    Class::Secret if label.kind == Kind::Password => {
                        (v, password_end(text, v, &mut ends))
                    }
                    Class::Secret => (v, ends.secret(text, v)),
                });
            }
            // The longest label that matches here is the one meant.
            break;
        }
    }
    if let Some(range) = run.close(&lower) {
        out.count(Kind::RecoveryPhrase, previous_end, || range);
    }
}

/// Where `label` ends if it is written at `at`: whole words, any run of white space
/// (line breaks included), '_' or '-' between them, a plural or possessive 's'
/// allowed.
fn label_end(lower: &str, at: usize, label: &str) -> Option<usize> {
    let t = lower.as_bytes();
    let mut i = at;
    for b in label.bytes() {
        match b {
            // Any white space, as many as eight characters (items.id=1087 P1).
            b' ' => {
                let spaces: usize = lower[i..]
                    .chars()
                    .take(8)
                    .take_while(|&c| c.is_whitespace() || c == '_' || c == '-')
                    .map(char::len_utf8)
                    .sum();
                if spaces == 0 {
                    return None;
                }
                i += spaces;
            }
            b'\'' if lower[floor_boundary(lower, i)..].starts_with('\u{2019}') => i += 3,
            _ if t.get(i) == Some(&b) => i += 1,
            _ => return None,
        }
    }
    if t.get(i) == Some(&b's') {
        i += 1;
    }
    t.get(i).is_none_or(|&c| !is_word_byte(c)).then_some(i)
}

// INVISIBLE CHARACTERS (items.id=1087 P2, decisions D2 (a)): every entry point
// reads the text without them (invisible::Folded), so a detail with one inside is
// found; each range is mapped back to the original and covers what stood inside.

/// What a whole document holds: the kinds and how often.
pub fn check_document(text: &str) -> Findings {
    let folded = Folded::new(text);
    let mut found = Findings::default();
    scan(folded.text(), true, &mut found, None);
    found
}

/// Where each detail check_document counts stands in `text`, one per count and in
/// no set order; hits of different kinds may overlap. Outgoing text takes
/// locate_all. Never store or log what this returns.
pub fn locate(text: &str) -> Vec<Hit> {
    let folded = Folded::new(text);
    unfold(&folded, locate_folded(folded.text()))
}

/// locate on a text with no invisible character.
fn locate_folded(text: &str) -> Vec<Hit> {
    let mut found = Findings::default();
    let mut hits = Vec::new();
    scan(text, true, &mut found, Some(&mut hits));
    hits
}

/// `hits` of the folded text, as ranges of the original.
fn unfold(folded: &Folded, mut hits: Vec<Hit>) -> Vec<Hit> {
    for h in &mut hits {
        (h.start, h.end) = folded.range(h.start, h.end);
    }
    hits
}

// ---------------------------------------------------------------------------
// Every place a detail stands (items.id=1087)
// ---------------------------------------------------------------------------

/// The fewest characters of a value that is looked for a second time. A card
/// security code of three digits is too often part of something else.
const REPEAT_MIN_CHARS: usize = 4;

/// Whether `kind`'s value is words, where case counts and only the white space may
/// differ. Every other value is digits and letters, however they are spaced.
fn is_secret_text(kind: Kind) -> bool {
    matches!(kind, Kind::Password | Kind::ApiKey | Kind::RecoveryPhrase)
}

/// What may stand inside one written number.
fn is_spacing(c: char) -> bool {
    c.is_whitespace() || matches!(c, '-' | '\u{2010}'..='\u{2013}' | '.' | '/')
}

/// A text with its spacing taken out (numbers) or evened (words), and where each of
/// its bytes came from.
#[derive(Default)]
struct Even {
    text: String,
    at: Vec<usize>,
}

impl Even {
    fn push(&mut self, c: char, from: usize) {
        self.text.push(c);
        self.at.extend(std::iter::repeat_n(from, c.len_utf8()));
    }

    fn numbers(text: &str) -> Even {
        let mut even = Even::default();
        // Spacing characters since the last one kept: more than two part numbers.
        let mut gap = 0;
        for (i, c) in text.char_indices() {
            if is_spacing(c) {
                gap += 1;
                continue;
            }
            if gap > 2 {
                even.push('\0', i);
            }
            gap = 0;
            even.push(c.to_ascii_uppercase(), i);
        }
        even
    }

    fn words(text: &str) -> Even {
        let mut even = Even::default();
        for (i, c) in text.char_indices() {
            if !c.is_whitespace() {
                even.push(c, i);
            } else if !even.text.ends_with(' ') {
                even.push(' ', i);
            }
        }
        even
    }
}

/// `value` as two places of one detail compare: `kind`'s spacing rule applied, with
/// no invisible character.
pub fn same_detail_key(kind: Kind, value: &str) -> String {
    let folded = Folded::new(value);
    let value = folded.text();
    if is_secret_text(kind) {
        Even::words(value).text
    } else {
        Even::numbers(value)
            .text
            .trim_matches(|c: char| !c.is_alphanumeric())
            .replace('\0', " ")
    }
}

/// locate, and every other place a detail it found stands, with or without its
/// naming words: an answer about a detail must cover all of it. For outgoing text
/// only; never store or log what this returns.
pub fn locate_all(text: &str) -> Vec<Hit> {
    let folded = Folded::new(text);
    unfold(&folded, locate_all_folded(folded.text()))
}

/// locate_all on a text with no invisible character.
fn locate_all_folded(text: &str) -> Vec<Hit> {
    let mut hits = locate_folded(text);
    hits.sort_by_key(|h| (h.start, h.end));
    // How far the hits up to each one reach, to see an overlap at once.
    let reach: Vec<(usize, usize)> = hits
        .iter()
        .scan(0, |far, h| {
            *far = h.end.max(*far);
            Some((h.start, *far))
        })
        .collect();
    let taken = |start: usize, end: usize| {
        let before = reach.partition_point(|&(s, _)| s < end);
        before > 0 && reach[before - 1].1 > start
    };
    let mut repeats = Vec::new();
    for words in [false, true] {
        let mut kinds = Vec::new();
        let mut values = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for h in hits.iter().filter(|h| is_secret_text(h.kind) == words) {
            let value = same_detail_key(h.kind, &text[h.start..h.end]);
            if value.chars().count() >= REPEAT_MIN_CHARS && seen.insert(value.clone()) {
                kinds.push(h.kind);
                values.push(value);
            }
        }
        if values.is_empty() {
            continue;
        }
        let even = if words {
            Even::words(text)
        } else {
            Even::numbers(text)
        };
        // It fails only past billions of bytes of patterns. No repeat is then
        // looked for, and the hits stand.
        let Ok(finder) = aho_corasick::AhoCorasick::builder()
            .match_kind(aho_corasick::MatchKind::LeftmostLongest)
            .build(&values)
        else {
            continue;
        };
        for m in finder.find_iter(&even.text) {
            let start = even.at[m.start()];
            let last = even.at[m.end() - 1];
            let end = last + text[last..].chars().next().map_or(0, char::len_utf8);
            // Part of a longer word or number is not the detail.
            let glued = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
            if !glued(text[..start].chars().next_back())
                && !glued(text[end..].chars().next())
                && !taken(start, end)
            {
                repeats.push(Hit {
                    kind: kinds[m.pattern().as_usize()],
                    start,
                    end,
                });
            }
        }
    }
    hits.extend(repeats);
    hits
}

/// What a saved fact holds: its value read as text, and what its label says it is.
pub fn check_fact(label: &str, value: &str) -> Findings {
    let words = words();
    let (label, value) = (Folded::new(label), Folded::new(value));
    let value = value.text();
    // Any white space is a space (items.id=1087 P1).
    let label: String = label
        .text()
        .to_lowercase()
        .replace('\u{2019}', "'")
        .chars()
        .map(|c| {
            if c.is_whitespace() || c == '_' || c == '-' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let number_shapes = has_word(&label, "card")
        || !words
            .file
            .number_shape_vetoes
            .iter()
            .any(|v| has_word(&label, v));
    let mut found = Findings::default();
    scan(value, number_shapes, &mut found, None);

    let value = value.trim();
    let listed = |list: &[String]| list.iter().any(|v| has_word(&label, v));
    let vetoed = listed(&words.file.fact_label_vetoes);
    // "passport office" holds no passport number; an "office door PIN" is a PIN.
    let id_vetoed = vetoed || listed(&words.file.id_label_vetoes);
    let digits = value.bytes().filter(u8::is_ascii_digit).count();
    let characters = value.chars().filter(|c| c.is_alphanumeric()).count();
    for kind in Kind::ALL {
        if found.count(kind) > 0 {
            continue;
        }
        let Some(named) = words.file.kinds.get(kind.id()) else {
            continue;
        };
        if !named.fact_labels.iter().any(|l| has_word(&label, l)) {
            continue;
        }
        let holds = match kind {
            // A security code is named outright: no veto applies.
            Kind::SecurityCode => (3..=4).contains(&value.len()) && digits == value.len(),
            _ if vetoed || characters == 0 => false,
            Kind::Password => !NOT_A_SECRET.contains(&value.to_lowercase().as_str()),
            // Six digits under "pin code" is a postcode.
            Kind::Pin => {
                (4..=8).contains(&value.len())
                    && digits == value.len()
                    && !(has_word(&label, "pin code") && digits == 6)
            }
            Kind::ApiKey => characters >= 8,
            Kind::RecoveryPhrase => {
                value
                    .to_lowercase()
                    .split(|c: char| !c.is_ascii_alphabetic())
                    .filter(|w| list_index(w).is_some())
                    .count()
                    >= 12
            }
            _ => !id_vetoed && digits >= 5 && characters <= 34,
        };
        if holds {
            found.add(kind);
        }
    }
    found
}

// ---------------------------------------------------------------------------
// The one test a reader makes (items.id=973, decisions.id=1012)
// ---------------------------------------------------------------------------

/// Why a saved fact stays on this computer. `kind` is None when only the mark
/// says so (a new value of a marked fact). Never holds the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    pub kind: Option<Kind>,
    /// Whether the user's word may make it an ordinary fact.
    pub releasable: bool,
}

/// Whether a saved fact is held back from online services, other people and other
/// Personas. `mark` is entity_facts.restricted. A recovery phrase is held whatever
/// the mark says.
pub fn held(label: &str, value: &str, mark: Option<i64>) -> Option<Held> {
    let found = check_fact(label, value);
    let fixed = found
        .kinds()
        .find(|(k, _)| !k.may_be_denied())
        .map(|(k, _)| k);
    if let Some(kind) = fixed {
        return Some(Held {
            kind: Some(kind),
            releasable: false,
        });
    }
    if mark == Some(0) {
        return None;
    }
    // A secret or a security code is named before the number shape beside it.
    let kind = found
        .kinds()
        .map(|(k, _)| k)
        .max_by_key(|k| k.class() != Class::HighRisk);
    (kind.is_some() || mark == Some(1)).then_some(Held {
        kind,
        releasable: true,
    })
}

#[cfg(test)]
#[path = "high_risk_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "high_risk_prose_tests.rs"]
mod prose_tests;
