// Tests of the high-risk details check (items.id=972). The pass marks are in
// .claude/rules/high-risk-details.md and were committed before the code. Every
// value here is invented or a published test number.

use super::*;

/// A small seeded generator, so a failure repeats.
struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
    fn digits(&mut self, n: usize) -> String {
        (0..n)
            .map(|_| char::from(b'0' + self.next(10) as u8))
            .collect()
    }
    fn pick<'a>(&mut self, list: &[&'a str]) -> &'a str {
        list[self.next(list.len() as u64) as usize]
    }
}

const CARDS: [&str; 15] = [
    "4111111111111111",
    "4012888888881881",
    "4222222222222",
    "5555555555554444",
    "5105105105105100",
    "2223003122003222",
    "378282246310005",
    "371449635398431",
    "6011111111111117",
    "6011000990139424",
    "30569309025904",
    "38520000023237",
    "3530111333300000",
    "3566002020360505",
    "6200000000000005",
];

const IBANS: [&str; 10] = [
    "GB82WEST12345698765432",
    "DE89370400440532013000",
    "FR1420041010050500013M02606",
    "NL91ABNA0417164300",
    "ES9121000418450200051332",
    "IT60X0542811101000000123456",
    "BE68539007547034",
    "CH9300762011623852957",
    "AT611904300234573201",
    "SE4550000000058398257466",
];

fn grouped(value: &str, sizes: &[usize], sep: &str) -> String {
    let mut parts = Vec::new();
    let mut rest = value;
    let mut i = 0;
    while !rest.is_empty() {
        let n = sizes[i.min(sizes.len() - 1)].min(rest.len());
        parts.push(&rest[..n]);
        rest = &rest[n..];
        i += 1;
    }
    parts.join(sep)
}

fn card_forms() -> Vec<String> {
    let mut out = Vec::new();
    for c in CARDS {
        let sizes: &[usize] = match c.len() {
            15 => &[4, 6, 5],
            14 => &[4, 6, 4],
            _ => &[4],
        };
        out.push(c.to_owned());
        out.push(grouped(c, sizes, " "));
        out.push(grouped(c, sizes, "-"));
        out.push(grouped(c, sizes, "\n"));
    }
    out
}

fn phrase(rng: &mut Rng, bytes: usize) -> String {
    let entropy: Vec<u8> = (0..bytes).map(|_| rng.next(256) as u8).collect();
    bip39::Mnemonic::from_entropy(&entropy).unwrap().to_string()
}

/// Positive sentences for one kind: at least 20.
fn positives(kind: Kind, rng: &mut Rng) -> Vec<String> {
    let mut out = Vec::new();
    match kind {
        Kind::CardNumber => {
            for (i, c) in card_forms().into_iter().enumerate() {
                out.push(match i % 4 {
                    0 => format!("Please charge {c} for the balance."),
                    1 => format!("My card is {c}, expiry 12/29."),
                    2 => format!("The payment went to the card {c}."),
                    _ => format!("Card:\n{c}\nThank you."),
                });
            }
        }
        Kind::Iban => {
            for i in IBANS {
                out.push(format!("Please pay into {i} by Friday."));
                out.push(format!("IBAN {}.", grouped(i, &[4], " ")));
                out.push(format!("Transfer to:\n{}\nthanks.", grouped(i, &[4], "-")));
            }
        }
        Kind::BankAccount => {
            for _ in 0..6 {
                let n = rng.digits(8);
                out.push(format!("My bank account number is {n}."));
                out.push(format!("Bank account: {n}"));
                out.push(format!("Account number: {n}\nSort code: 00-11-22"));
                out.push(format!(
                    "Please quote {n}, which is my bank account, on the form."
                ));
            }
        }
        Kind::Passport => {
            for _ in 0..6 {
                let n = rng.digits(9);
                out.push(format!("My passport number is {n}."));
                out.push(format!("Passport no. X{}", rng.digits(7)));
                out.push(format!("Passport:\n{n}"));
                out.push(format!("I enclose a copy; {n} is my passport number."));
            }
        }
        Kind::DriversLicence => {
            for _ in 0..5 {
                out.push(format!("My driver's licence number is D{}.", rng.digits(7)));
                out.push(format!("Driving licence: MORGA {} SM9IJ", rng.digits(6)));
                out.push(format!("Drivers license #{}", rng.digits(9)));
                out.push(format!(
                    "Driver\u{2019}s license: {}-{}",
                    rng.digits(4),
                    rng.digits(5)
                ));
                out.push(format!("DL number {}", rng.digits(8)));
            }
        }
        Kind::NationalId => {
            for _ in 0..5 {
                out.push(format!("National ID: {}", rng.digits(10)));
                out.push(format!("My identity card number is C{}.", rng.digits(8)));
                out.push(format!("ID card no. {}", rng.digits(9)));
                out.push(format!(
                    "The national identity card {} was checked.",
                    rng.digits(12)
                ));
            }
        }
        Kind::NationalIdentityNumber => {
            for _ in 0..7 {
                let a = 100 + rng.next(500);
                let ssn = format!("{a}-{:02}-{:04}", 1 + rng.next(99), 1 + rng.next(9999));
                out.push(format!("For the tax form I give {ssn} below."));
                out.push(format!("Social security number: {}", rng.digits(9)));
                out.push(format!(
                    "National Insurance AB {} {} {} C applies.",
                    rng.digits(2),
                    rng.digits(2),
                    rng.digits(2)
                ));
            }
        }
        Kind::VisaNumber => {
            for _ in 0..7 {
                out.push(format!("Visa number: {}", rng.digits(8)));
                out.push(format!("My visa no. is V{}.", rng.digits(7)));
                out.push(format!(
                    "The visa grant number {} is attached.",
                    rng.digits(13)
                ));
            }
        }
        Kind::Password => {
            for i in 0..5 {
                out.push(format!("The password is Tulip{}x!", rng.digits(3)));
                out.push(format!("Password: sunflower{i}"));
                out.push(format!(
                    "Wi-Fi password for the cabin is Lake{}.",
                    rng.digits(2)
                ));
                out.push(format!("passcode = q{}", rng.digits(5)));
                out.push(format!("Password:\n  Marmalade{}", rng.digits(2)));
            }
        }
        Kind::Pin => {
            for _ in 0..5 {
                let p = rng.digits(4);
                out.push(format!("The PIN is {p}."));
                out.push(format!("PIN: {p}"));
                out.push(format!("Your PIN {p} opens the box."));
                out.push(format!("pin number = {}", rng.digits(6)));
                out.push(format!("PIN code: {p}"));
            }
        }
        Kind::ApiKey => {
            for _ in 0..4 {
                let tail = format!("a1B2{}c3D4e5F6g7H8{}", rng.digits(8), rng.digits(20));
                out.push(format!("Use sk-{} for the script.", &tail[..30]));
                out.push(format!("token ghp_{} expires soon", &tail[..36]));
                out.push(format!("AKIA{}ABCDEFGH", rng.digits(8)));
                out.push(format!("API key: {}", &tail[..24]));
                out.push(format!("-----BEGIN RSA {}-----\nMIIB{tail}", "PRIVATE KEY"));
                out.push(format!("client secret = {}", &tail[4..28]));
            }
        }
        Kind::RecoveryPhrase => {
            for _ in 0..7 {
                out.push(format!("Keep this: {}.", phrase(rng, 16)));
                let numbered: Vec<String> = phrase(rng, 32)
                    .split(' ')
                    .enumerate()
                    .map(|(i, w)| format!("{}. {w}", i + 1))
                    .collect();
                out.push(format!(
                    "My words:\n{}\nDo not lose them.",
                    numbered.join("\n")
                ));
                // Not checksum-valid on purpose is allowed beside a label.
                out.push(format!("Recovery phrase: {}", ["abandon"; 12].join(" ")));
            }
        }
        Kind::SecurityCode => {
            for _ in 0..5 {
                out.push(format!("The CVV is {}.", rng.digits(3)));
                out.push(format!("CVC: {}", rng.digits(3)));
                out.push(format!("Card security code {}", rng.digits(4)));
                out.push(format!("For card verification use {}.", rng.digits(3)));
                out.push(format!("cvv2 = {}", rng.digits(3)));
            }
        }
    }
    out
}

/// One ordinary number with the words people write around it. None is high-risk.
fn ordinary(rng: &mut Rng) -> String {
    let d = |rng: &mut Rng, n| rng.digits(n);
    match rng.next(22) {
        0 => format!("Phone me on 0{} {}.", d(rng, 4), d(rng, 6)),
        1 => format!("Or +44 {} {} {}.", d(rng, 4), d(rng, 3), d(rng, 3)),
        2 => format!("We met on {}/0{}/2031.", 10 + rng.next(18), 1 + rng.next(9)),
        3 => format!(
            "The deadline is 2031-0{}-1{}.",
            1 + rng.next(9),
            rng.next(9)
        ),
        4 => format!("Order number: {}", d(rng, 16)),
        5 => format!("Your tracking number is 4{}.", d(rng, 15)),
        6 => format!("Invoice no. 5{} is attached.", d(rng, 15)),
        7 => format!("Serial number {}", d(rng, 16)),
        8 => format!("IMEI: 35{}", d(rng, 13)),
        9 => format!(
            "ISBN 978-{}-{}-{}-{}",
            d(rng, 1),
            d(rng, 5),
            d(rng, 3),
            d(rng, 1)
        ),
        10 => format!("Send it to 12 Elm Road, {} {}.", d(rng, 5), "Springfield"),
        11 => format!(
            "The total came to £{},{}.{}.",
            d(rng, 1),
            d(rng, 3),
            d(rng, 2)
        ),
        12 => format!("Your customer account number is {}.", d(rng, 8)),
        13 => format!("Reference {} in any reply.", d(rng, 10)),
        14 => format!("The door security code is {}.", d(rng, 4)),
        15 => "Reset your password at the front desk, the password is not required.".to_owned(),
        16 => format!("The software licence key is {}-{}.", d(rng, 5), d(rng, 5)),
        17 => format!("My student ID is {}.", d(rng, 8)),
        18 => format!("Pin code {}, near the market.", d(rng, 6)),
        19 => "Please bring your passport. We open at 9 and close at 17 on weekdays.".to_owned(),
        20 => format!("We pay by Visa, and the meter reads {}.", d(rng, 6)),
        _ => format!("Pin the notice to board {} by the lift.", d(rng, 1)),
    }
}

const PROSE: [&str; 8] = [
    "Dear Sam, thank you for your letter of last week.",
    "I am writing about the repair we discussed.",
    "The garden has done well and the children are fine.",
    "Please let me know what you think when you can.",
    "Our meeting was moved to the small room upstairs.",
    "I have looked at the figures and they seem right.",
    "We hope to see you in the spring.",
    "Yours sincerely, Alex",
];

fn letter(rng: &mut Rng, planted: Option<&str>) -> String {
    let mut out = String::new();
    for i in 0..8 {
        out.push_str(rng.pick(&PROSE));
        out.push(if rng.next(3) == 0 { '\n' } else { ' ' });
        out.push_str(&ordinary(rng));
        out.push_str("\n\n");
        if let (4, Some(p)) = (i, planted) {
            out.push_str(p);
            out.push_str("\n\n");
        }
    }
    out
}

#[test]
fn the_kinds_file_parses_and_names_every_kind() {
    let words = parse_words(BUNDLED).unwrap();
    for kind in Kind::ALL {
        assert!(words.file.kinds.contains_key(kind.id()), "{}", kind.id());
    }
    assert!(parse_words("{}").is_err());
}

#[test]
fn every_planted_detail_is_found_in_an_ordinary_letter() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut missed = Vec::new();
    for kind in Kind::ALL {
        let list = positives(kind, &mut rng);
        assert!(list.len() >= 20, "{}: {}", kind.id(), list.len());
        for sentence in list {
            let text = letter(&mut rng, Some(&sentence));
            if check_document(&text).count(kind) == 0 {
                missed.push(format!("{}: {sentence:?}", kind.id()));
            }
        }
    }
    assert!(
        missed.is_empty(),
        "{} missed:\n{}",
        missed.len(),
        missed.join("\n")
    );
}

#[test]
fn ordinary_letters_raise_nothing() {
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let mut hits = Vec::new();
    for _ in 0..1000 {
        let text = letter(&mut rng, None);
        let found = check_document(&text);
        if !found.is_empty() {
            hits.push(format!("{found:?}\n{text}"));
        }
    }
    assert!(
        hits.is_empty(),
        "{} letters flagged, first:\n{}",
        hits.len(),
        hits[0]
    );
}

#[test]
fn every_positive_fact_is_found() {
    let mut rng = Rng(77);
    for kind in Kind::ALL {
        let label = match kind {
            Kind::CardNumber => "card_number",
            Kind::BankAccount => "bank account number",
            Kind::Iban => "savings",
            Kind::Passport => "Passport number",
            Kind::DriversLicence => "driving_licence",
            Kind::NationalId => "national ID",
            Kind::NationalIdentityNumber => "social security number",
            Kind::VisaNumber => "visa number",
            Kind::Password => "email password",
            Kind::Pin => "bank PIN",
            Kind::ApiKey => "api_key",
            Kind::RecoveryPhrase => "recovery phrase",
            Kind::SecurityCode => "CVV",
        };
        for i in 0..24 {
            let value = match kind {
                Kind::CardNumber => card_forms()[i * 2].clone(),
                Kind::Iban => grouped(IBANS[i % 10], &[4], if i < 10 { " " } else { "" }),
                Kind::Password => format!("horse {} staple", rng.digits(i % 3)),
                Kind::Pin => rng.digits(4 + i % 3),
                Kind::ApiKey => format!("zz{}", rng.digits(14)),
                Kind::RecoveryPhrase => phrase(&mut rng, 16 + 16 * (i % 2)),
                Kind::SecurityCode => rng.digits(3 + i % 2),
                _ => format!("{}{}", ["", "X", "AB "][i % 3], rng.digits(8)),
            };
            assert!(
                check_fact(label, &value).count(kind) > 0,
                "{label:?} {value:?}"
            );
        }
    }
    // Shapes are found whatever the label says.
    for card in card_forms() {
        assert!(
            check_fact("note", &card).count(Kind::CardNumber) > 0,
            "{card:?}"
        );
    }
}

#[test]
fn ordinary_facts_raise_nothing() {
    let mut rng = Rng(4242);
    let mut hits = Vec::new();
    let mut checked = 0;
    for _ in 0..40 {
        let d = |rng: &mut Rng, n| rng.digits(n);
        let facts = [
            ("phone number", format!("0{}", d(&mut rng, 10))),
            (
                "mobile",
                format!(
                    "+1 {} {} {}",
                    d(&mut rng, 3),
                    d(&mut rng, 3),
                    d(&mut rng, 4)
                ),
            ),
            (
                "date of birth",
                format!("19{}-0{}-1{}", d(&mut rng, 2), 1 + rng.next(9), rng.next(9)),
            ),
            ("postcode", d(&mut rng, 5)),
            ("pin code", d(&mut rng, 6)),
            ("order number", d(&mut rng, 16)),
            ("tracking number", format!("1Z{}", d(&mut rng, 16))),
            ("serial_number", format!("4{}", d(&mut rng, 15))),
            ("IMEI", format!("35{}", d(&mut rng, 13))),
            ("isbn", format!("978{}", d(&mut rng, 10))),
            ("ip_range", format!("192.168.{}.0/24", d(&mut rng, 1))),
            (
                "MAC address",
                format!(
                    "00:1A:2B:{}:{}:{}",
                    d(&mut rng, 2),
                    d(&mut rng, 2),
                    d(&mut rng, 2)
                ),
            ),
            ("price", format!("£{}.{}", d(&mut rng, 4), d(&mut rng, 2))),
            (
                "software licence key",
                format!("{}-{}", d(&mut rng, 5), d(&mut rng, 5)),
            ),
            ("student ID", d(&mut rng, 8)),
            ("security code", d(&mut rng, 4)),
            (
                "passport expiry date",
                format!("2031-0{}-12", 1 + rng.next(9)),
            ),
            ("passport country", "Ireland".to_owned()),
            ("password manager", "Bitwarden".to_owned()),
            ("bank name", "Northern Mutual".to_owned()),
            ("visa type", "work".to_owned()),
            ("employer", "Acme Holdings".to_owned()),
            (
                "known_issues",
                format!(
                    "Fan noisy after update {}.{}",
                    d(&mut rng, 2),
                    d(&mut rng, 1)
                ),
            ),
            (
                "warranty_contact",
                format!("help@example.com, {}", d(&mut rng, 9)),
            ),
        ];
        for (label, value) in facts {
            checked += 1;
            let found = check_fact(label, &value);
            if !found.is_empty() {
                hits.push(format!("{label}: {value} -> {found:?}"));
            }
        }
    }
    assert!(checked >= 500);
    assert!(
        hits.is_empty(),
        "{} flagged:\n{}",
        hits.len(),
        hits.join("\n")
    );
}

#[test]
fn few_random_digit_strings_pass_for_a_card() {
    let mut rng = Rng(31337);
    let cards = (0..10_000)
        .filter(|_| {
            let n = 9 + rng.next(11) as usize;
            check_fact("note", &rng.digits(n)).count(Kind::CardNumber) > 0
        })
        .count();
    let sixteen = (0..10_000)
        .filter(|_| check_fact("note", &rng.digits(16)).count(Kind::CardNumber) > 0)
        .count();
    println!("random 9 to 19 digits: {cards}/10000; random 16 digits: {sixteen}/10000");
    assert!(cards <= 300, "{cards}");
}

#[test]
fn a_card_needs_luhn_brand_and_length() {
    let card = |v: &str| check_document(v).count(Kind::CardNumber);
    assert_eq!(card("4111111111111111"), 1);
    assert_eq!(card("4111111111111112"), 0, "Luhn");
    // Luhn-valid, no brand starts with 9.
    assert_eq!(card("9111111111111110"), 0, "brand");
    // Luhn-valid, begins like Visa, but Visa has no 15-digit number.
    assert_eq!(card("411111111111116"), 0, "length");
    assert_eq!(card("x4111111111111111"), 0, "part of a longer word");
    assert_eq!(card("+4111111111111111"), 0, "a phone number");
    assert_eq!(card("1.4111111111111111"), 0, "a decimal");
    assert_eq!(card("4111 1111\n\n1111 1111"), 0, "a blank line");
}

#[test]
fn a_named_value_must_be_close_to_its_name() {
    let near = "My passport number is 123456789.";
    let far = "My passport is in the drawer of the old desk in the hall, 123456789.";
    let next_sentence = "I found my passport. 123456789 people agree.";
    let next_paragraph = "Passport\n\n123456789";
    assert_eq!(check_document(near).count(Kind::Passport), 1);
    assert_eq!(check_document(far).count(Kind::Passport), 0);
    assert_eq!(check_document(next_sentence).count(Kind::Passport), 0);
    assert_eq!(check_document(next_paragraph).count(Kind::Passport), 0);
}

#[test]
fn a_bare_security_code_is_nothing() {
    for text in ["security code 4821", "The security code is 482."] {
        assert!(check_document(text).is_empty(), "{text}");
    }
    assert!(check_fact("security code", "4821").is_empty());
    assert_eq!(
        check_fact("card security code", "482").count(Kind::SecurityCode),
        1
    );
}

#[test]
fn an_account_number_needs_bank_words_in_a_document() {
    assert!(check_document("Account number: 12345678").is_empty());
    assert_eq!(
        check_document("Account number: 12345678, sort code 00-11-22").count(Kind::BankAccount),
        1
    );
}

#[test]
fn a_number_to_ring_and_a_year_are_not_identity_numbers() {
    for text in [
        "Passport office: 0300 222 0000.",
        "For passport queries call 03002220000.",
        "Social security office, phone 0300 200 3500.",
        "Password: see the email.",
    ] {
        assert!(check_document(text).is_empty(), "{text}");
    }
    assert!(check_fact("id card", "lost in 2031").is_empty());
    assert_eq!(
        check_document("sort code 00-11-22 account 12345678").count(Kind::BankAccount),
        1
    );
}

#[test]
fn gaps_the_second_set_showed() {
    let card = "I paid for the order with 6011 1111 1111 1117.";
    assert_eq!(check_document(card).count(Kind::CardNumber), 1);
    for named in [
        "Order number: 6011111111111117",
        "Your tracking number is 6011111111111117",
    ] {
        assert!(check_document(named).is_empty(), "{named}");
    }
    for password in [
        "password Rm4!vexed",
        "passcode 884120",
        "password to Harbour2031lamp so",
    ] {
        assert_eq!(
            check_document(password).count(Kind::Password),
            1,
            "{password}"
        );
    }
    for plain in [
        "a password 8-16 characters long",
        "reset your password within 24 hours",
    ] {
        assert!(check_document(plain).is_empty(), "{plain}");
    }
    for date in [
        "Your ID card will arrive by 20310312.",
        "Your passport was sent on 12 05 2031.",
    ] {
        assert!(check_document(date).is_empty(), "{date}");
    }
}

#[test]
fn details_are_counted_once_each() {
    let text = "SSN: 123-45-6789 and card number 4111 1111 1111 1111, then 5555555555554444.";
    let found = check_document(text);
    assert_eq!(found.count(Kind::NationalIdentityNumber), 1);
    assert_eq!(found.count(Kind::CardNumber), 2);
    assert_eq!(found.count(Kind::Passport), 0);
}

#[test]
fn a_phrase_needs_its_checksum_or_a_label() {
    let mut rng = Rng(5);
    // The app's own phrase comes from the same generator (auth::data_key).
    let own = phrase(&mut rng, 32);
    assert_eq!(check_document(&own).count(Kind::RecoveryPhrase), 1);
    assert_eq!(
        check_document(&own.to_uppercase()).count(Kind::RecoveryPhrase),
        1
    );
    let unchecked = ["abandon"; 24].join(" ");
    assert!(check_document(&unchecked).is_empty());
    assert_eq!(
        check_document(&format!("seed: {unchecked}")).count(Kind::RecoveryPhrase),
        1
    );
    assert!(check_document(&["abandon"; 11].join(" ")).is_empty());
}

#[test]
fn the_checksum_agrees_with_the_bip39_crate() {
    let mut rng = Rng(11);
    let words = bip39::Language::English.word_list();
    for size in [12, 15, 18, 21, 24] {
        let mut valid = 0;
        for _ in 0..600 {
            let ix: Vec<u16> = (0..size).map(|_| rng.next(2048) as u16).collect();
            let text: Vec<&str> = ix.iter().map(|&i| words[usize::from(i)]).collect();
            let theirs = bip39::Mnemonic::parse(text.join(" ")).is_ok();
            assert_eq!(bip39_checksum(&ix), theirs, "{size}");
            valid += usize::from(theirs);
        }
        if size == 12 {
            assert!(valid > 0, "the sample holds some valid phrases");
        }
    }
}

#[test]
fn every_route_answers_for_every_class() {
    use Route::*;
    use Treatment::*;
    for kind in Kind::ALL {
        let want: [Treatment; 5] = match kind.class() {
            Class::HighRisk => [
                HeldBack,
                HeldBack,
                AskPassword,
                LeftOutUnlessTicked,
                SaveLabelled,
            ],
            Class::Secret => [
                HeldBack,
                HeldBack,
                AskPassword,
                LeftOutUnlessTicked,
                NotSaved,
            ],
            Class::SecurityCode => [HeldBack, HeldBack, AskPassword, NeverIncluded, NotSaved],
        };
        let got = [
            Online,
            ShareOrPersona,
            DocumentExport,
            MovingDayFile,
            Saving,
        ]
        .map(|r| treatment(kind, r));
        assert_eq!(got, want, "{}", kind.id());
        assert_eq!(kind.may_be_denied(), kind != Kind::RecoveryPhrase);
        assert_eq!(Kind::ALL[kind as usize], kind);
    }
    let mixed = check_document("Card 4111111111111111. PIN: 4821.");
    assert_eq!(
        mixed.treatment(Saving),
        Some(NotSaved),
        "the strictest wins"
    );
    assert_eq!(mixed.treatment(Online), Some(HeldBack));
    assert_eq!(Findings::default().treatment(Online), None);
}

#[test]
fn the_result_shows_no_value() {
    let found = check_document("Card 4111111111111111, password: Zebra-4471-moon.");
    assert_eq!(found.count(Kind::Password), 1);
    let shown = format!("{found:?}");
    assert!(
        !shown.contains("4111") && !shown.contains("Zebra"),
        "{shown}"
    );
    let source = include_str!("high_risk.rs");
    for forbidden in ["log::", "println!", "eprintln!", "dbg!("] {
        assert!(!source.contains(forbidden), "{forbidden}");
    }
}

#[test]
fn j8_import_sensitivity() {
    use Sensitivity as S;
    for (hint, label, want) in [
        (None, "city", S::Personal),
        (Some("nonsense"), "city", S::Personal),
        (Some("general"), "city", S::General),
        (Some("general"), "health_condition", S::Medical),
        (None, "annual_income", S::Financial),
        (Some("financial"), "health_condition", S::Financial),
        (Some("medical"), "city", S::Medical),
    ] {
        assert_eq!(import_sensitivity(hint, label), want, "{hint:?} {label}");
    }
}

/// Texts built to make a rule look far: each must finish in time that grows with
/// the length. The bound is loose; a quadratic walk of 1 MB takes hours.
#[test]
fn a_megabyte_of_hostile_text_is_read_quickly() {
    const MB: usize = 1 << 20;
    let fill = |unit: &str| unit.repeat(MB / unit.len());
    let mut rng = Rng(9);
    let mut letters = String::new();
    while letters.len() < MB {
        letters.push_str(&letter(&mut rng, None));
    }
    let cases = [
        ("letters", letters),
        ("one word", fill("7")),
        ("one digit per word", fill("4 ")),
        ("card groups", fill("4111 ")),
        ("spaces", format!("pin{}1", fill(" "))),
        ("list words", fill("abandon ")),
        (
            "naming words",
            fill("passport pin password cvv account number "),
        ),
        ("apostrophes", fill("driver\u{2019}s ")),
        ("iban heads", fill("GB82 ")),
        ("names with no space", fill("password:")),
        ("pins with no space", fill("pin=")),
        ("keys with no space", fill("sk-")),
        ("one long value", format!("password: {}", fill("a"))),
        (
            "key blocks with no end",
            fill(concat!("-----BEGIN ", "PRIVATE KEY----- ")),
        ),
        ("key names in one word", fill("api_key=abcdefgh1234:")),
        ("values around", fill("12345.")),
        (
            "phrases",
            fill("password: ant bee cat dog eel fox gnu hen "),
        ),
        ("open quotes", fill("password: \"ab ")),
        ("pin groups", fill("pin: 48 21 ")),
        ("pin words", fill("pin is one two ")),
        ("card groups, wide spaces", fill("4111\u{3000}")),
        ("wide pin groups", fill("pin: 48\u{2009}21\u{3000}")),
        ("wide spaces", format!("pin{}1", fill("\u{3000}"))),
        ("password and a wide space", fill("password\u{a0}")),
    ];
    for (name, text) in cases {
        let start = std::time::Instant::now();
        let found = check_document(&text);
        let took = start.elapsed();
        println!("{name}: {} bytes in {took:?}, {found:?}", text.len());
        assert!(took.as_secs() < 30, "{name}: {took:?}");
        let start = std::time::Instant::now();
        let hits = locate(&text);
        let took = start.elapsed();
        println!("{name}: {} positions in {took:?}", hits.len());
        assert!(took.as_secs() < 30, "{name}: {took:?}");
    }
}

#[test]
fn a_saved_fact_is_held_by_its_content_or_its_mark() {
    let card = "4111 1111 1111 1111";
    assert_eq!(
        held("card", card, None).unwrap().kind,
        Some(Kind::CardNumber)
    );
    assert_eq!(held("card", card, Some(0)), None);
    assert_eq!(held("colour", "green", None), None);
    assert_eq!(
        held("colour", "green", Some(1)),
        Some(Held {
            kind: None,
            releasable: true
        })
    );
    let phrase = "legal winner thank year wave sausage worth useful legal winner thank yellow";
    for mark in [None, Some(0), Some(1)] {
        let h = held("recovery phrase", phrase, mark).unwrap();
        assert_eq!(h.kind, Some(Kind::RecoveryPhrase));
        assert!(!h.releasable);
    }
}

// ---------------------------------------------------------------------------
// items.id=1087 part one: the positions, for the reviews of outgoing text
// ---------------------------------------------------------------------------

/// `text` with every hit taken out.
fn without_hits(text: &str) -> String {
    let mut ranges: Vec<(usize, usize)> = locate(text).iter().map(|h| (h.start, h.end)).collect();
    ranges.sort_unstable();
    let mut out = String::new();
    let mut at = 0;
    for (start, end) in ranges {
        if start >= at {
            out.push_str(&text[at..start]);
        }
        at = at.max(end);
    }
    out.push_str(&text[at..]);
    out
}

fn assert_same_verdict(text: &str) {
    let found = check_document(text);
    let hits = locate(text);
    for kind in Kind::ALL {
        let n = hits.iter().filter(|h| h.kind == kind).count() as u32;
        assert_eq!(n, found.count(kind), "{}: {text:?}", kind.id());
    }
    for h in &hits {
        assert!(
            h.start < h.end && text.get(h.start..h.end).is_some(),
            "{text:?}"
        );
    }
}

#[test]
fn positions_and_counts_agree_on_every_fixture() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for kind in Kind::ALL {
        for sentence in positives(kind, &mut rng) {
            assert_same_verdict(&sentence);
            let text = letter(&mut rng, Some(&sentence));
            assert_same_verdict(&text);
            assert!(
                locate(&text).iter().any(|h| h.kind == kind),
                "{}: {sentence:?}",
                kind.id()
            );
        }
    }
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    for _ in 0..1000 {
        let text = letter(&mut rng, None);
        assert!(locate(&text).is_empty(), "{text}");
    }
    let mut rng = Rng(5);
    for _ in 0..10_000 {
        let n = 9 + rng.next(11) as usize;
        assert_same_verdict(&format!("ref {}", rng.digits(n)));
    }
}

#[test]
fn taking_the_hits_out_takes_the_whole_detail() {
    let cases = [
        (
            "Please process payment for order #______ using test card number 4111 1111 1111 1111.",
            "Please process payment for order #______ using test card number .",
        ),
        (
            "My card number is 4111-1111-1111-1111, ok",
            "My card number is , ok",
        ),
        ("IBAN GB82 WEST 1234 5698 7654 32 please", "IBAN  please"),
        (
            "My passport number is 123456789.",
            "My passport number is .",
        ),
        ("1234 56789 is my passport number", " is my passport number"),
        (
            "My passport number is 12345.67890 now",
            "My passport number is  now",
        ),
        ("password: Rm4!vexed9! and more", "password:  and more"),
        ("The PIN is 4821 today", "The PIN is  today"),
        ("CVV 123 thanks", "CVV  thanks"),
        ("SSN 123-45-6789.", "SSN ."),
    ];
    for (text, want) in cases {
        assert_eq!(without_hits(text), want, "{text:?}");
    }

    let key = format!("sk-{}", "a1".repeat(160));
    assert_eq!(
        without_hits(&format!("api key: {key} end")),
        "api key:  end"
    );

    let block = concat!(
        "see -----BEGIN ",
        "RSA PRIVATE KEY-----\nMIIE0001\nabcd1234\n\
                 -----END RSA PRIVATE KEY-----\nbye"
    );
    assert_eq!(without_hits(block), "see \nbye");
    let unclosed = concat!("-----BEGIN ", "PRIVATE KEY-----\nMIIE0001\nabcd1234");
    assert_eq!(without_hits(unclosed), "");

    let mut rng = Rng(21);
    let words = phrase(&mut rng, 16);
    // "keep" and "this" are list words, so words that are not stand in front.
    assert_eq!(without_hits(&format!("Zq vv: {words}.")), "Zq vv: .");
}

#[test]
fn a_hit_shows_no_text_and_no_position() {
    let hits = locate("card 4111 1111 1111 1111");
    assert_eq!(format!("{hits:?}"), "[Hit { kind: CardNumber, .. }]");
}

// ---------------------------------------------------------------------------
// items.id=1087 round two (b): a password or PIN of several words is one value
// ---------------------------------------------------------------------------

/// (sentence, the sentence with the whole value taken out)
const SEVERAL_WORDS: [(&str, &str); 24] = [
    (
        "my password is correct horse battery staple",
        "my password is ",
    ),
    (
        "My passphrase is correct horse battery staple.",
        "My passphrase is .",
    ),
    ("Password: blue monkey river table", "Password: "),
    ("Password: Blue Monkey River", "Password: "),
    (
        "the passcode is purple elephant dancing",
        "the passcode is ",
    ),
    ("password is sunflower meadow 42", "password is "),
    ("pwd = maple syrup waffle", "pwd = "),
    (
        "The password is \"the quick brown fox\" ok",
        "The password is \"\" ok",
    ),
    ("password: 'open the pod bay doors'", "password: ''"),
    (
        "Password is \u{201c}to be or not to be\u{201d}.",
        "Password is \u{201c}\u{201d}.",
    ),
    ("password: `horse on the hill`", "password: ``"),
    (
        "My password is correct horse battery staple, thanks",
        "My password is , thanks",
    ),
    (
        "password is blue monkey river and the door is open",
        "password is  and the door is open",
    ),
    (
        "password is blue monkey river! Keep it safe.",
        "password is ! Keep it safe.",
    ),
    (
        "Password: blue monkey river\nUsername: sam",
        "Password: \nUsername: sam",
    ),
    (
        "Password: blue monkey river Username: sam",
        "Password:  Username: sam",
    ),
    (
        "password is sunflower Please change it",
        "password is  Please change it",
    ),
    // The stated maximum is eight words.
    (
        "password: ant bee cat dog eel fox gnu hen ibis jay",
        "password:  ibis jay",
    ),
    ("my PIN is 1234 5678 ok", "my PIN is  ok"),
    ("PIN: 48 21", "PIN: "),
    ("PIN: 4 8 2 1.", "PIN: ."),
    ("my pin is four eight two one", "my pin is "),
    (
        "The PIN is Four Eight Two One, thanks",
        "The PIN is , thanks",
    ),
    ("PIN code: 4821", "PIN code: "),
];

/// Ordinary sentences about passwords and PINs: nothing is found.
const ORDINARY_ABOUT_SECRETS: [&str; 26] = [
    "The password is on the back of the router.",
    "the password is in the top drawer of my desk",
    "Your password is not the same as your PIN.",
    "The password is case sensitive and must be long.",
    "The password is incorrect, please try again.",
    "The password was changed last tuesday morning.",
    "My password is still the same as before.",
    "The password is wrong every single time.",
    "The password is too short to be accepted.",
    "The passphrase is required for new staff members.",
    "A password is needed here before you can continue.",
    "The password was reset by the help desk yesterday.",
    "The password is safe with me.",
    "The password is strong enough for this site.",
    "Please never share your password with anyone at all.",
    "I forgot my password again and had to ring them.",
    "The PIN is on the back of the card.",
    "The PIN is four to six digits long.",
    "Your PIN is one of the things we never ask for.",
    "The PIN was sent in two parts.",
    "PIN code: 560 001",
    "Pin the notice to board 4 8 by the lift.",
    "The pin is 10-12 mm wide.",
    "Pin 2 3 and 4 to the wall.",
    "Passwords are stored in the cabinet upstairs.",
    "We will review password handling this quarter.",
];

#[test]
fn a_value_of_several_words_is_taken_whole() {
    let mut rng = Rng(77);
    for (text, want) in SEVERAL_WORDS {
        assert_eq!(without_hits(text), want, "{text:?}");
        assert_same_verdict(text);
        let found = check_document(text);
        assert_eq!(
            found.count(Kind::Password) + found.count(Kind::Pin),
            1,
            "{text:?}"
        );
        let planted = letter(&mut rng, Some(text));
        assert!(!check_document(&planted).is_empty(), "{planted}");
    }
}

#[test]
fn ordinary_sentences_about_passwords_raise_nothing() {
    let mut rng = Rng(78);
    for sentence in ORDINARY_ABOUT_SECRETS {
        for text in [sentence.to_owned(), letter(&mut rng, Some(sentence))] {
            assert!(check_document(&text).is_empty(), "{text:?}");
        }
    }
}

#[test]
fn many_repeated_details_are_found_quickly() {
    const MB: usize = 1 << 20;
    let mut rng = Rng(91);
    let mut many = String::new();
    while many.len() < MB {
        many.push_str(&format!("password: Kj{} then ", rng.digits(9)));
    }
    let cases = [
        ("many values", many),
        ("one value", "PIN: 4821 and 4821 ".repeat(MB / 19)),
        ("near misses", format!("PIN: 1111 {}", "1".repeat(MB))),
    ];
    for (name, text) in cases {
        let start = std::time::Instant::now();
        let hits = locate_all(&text);
        let took = start.elapsed();
        println!("{name}: {} positions in {took:?}", hits.len());
        assert!(took.as_secs() < 30, "{name}: {took:?}");
    }
}

#[test]
fn a_place_the_scan_judged_gets_no_second_detail() {
    for text in [
        "My PIN is 4821 and the CVV is 4821.",
        "My PIN is 4111. Card 4111 1111 1111 1111.",
    ] {
        let hits = locate_all(text);
        assert_eq!(hits.len(), 2, "{text:?}: {hits:?}");
    }
}

// ---------------------------------------------------------------------------
// items.id=1087: a number written with unusual spaces
// ---------------------------------------------------------------------------

/// The characters that end a line (UAX 14, BK and NL). '\r' goes with '\n'.
const LINE_BREAKS: [char; 6] = ['\n', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'];

/// Every other white space character there is.
fn inline_spaces() -> Vec<char> {
    let all: Vec<char> = (0..=0x10_FFFF)
        .filter_map(char::from_u32)
        .filter(|c| c.is_whitespace() && !LINE_BREAKS.contains(c))
        .collect();
    assert_eq!(all.len(), 19, "{all:?}");
    all
}

/// (kind, sentence with "_" between the groups of the value, what taking the value
/// out leaves)
const GROUPED: [(Kind, &str, &str); 14] = [
    (Kind::CardNumber, "card 4111_1111_1111_1111 ok", "card  ok"),
    (
        Kind::Iban,
        "IBAN GB82_WEST_1234_5698_7654_32 ok",
        "IBAN  ok",
    ),
    (
        Kind::NationalIdentityNumber,
        "my social security number is 123_45_6789 ok",
        "my social security number is  ok",
    ),
    // No naming words: the number's own shape is what finds it.
    (
        Kind::NationalIdentityNumber,
        "ref 123_45_6789 ok",
        "ref  ok",
    ),
    (
        Kind::NationalIdentityNumber,
        "ref AB_12_34_56_C ok",
        "ref  ok",
    ),
    (
        Kind::BankAccount,
        "My bank account number is 1234_5678_90 ok",
        "My bank account number is  ok",
    ),
    (
        Kind::BankAccount,
        "Bank routing and account number 021_000_021 ok",
        "Bank routing and account number  ok",
    ),
    (
        Kind::Passport,
        "My passport number is 123_456_789 ok",
        "My passport number is  ok",
    ),
    (
        Kind::Passport,
        "1234_56789 is my passport number",
        " is my passport number",
    ),
    (
        Kind::DriversLicence,
        "My driving licence number is 123_456_789 ok",
        "My driving licence number is  ok",
    ),
    (
        Kind::NationalId,
        "My national ID number is 123_456_789 ok",
        "My national ID number is  ok",
    ),
    (
        Kind::VisaNumber,
        "My visa number is 1234_5678_9012 ok",
        "My visa number is  ok",
    ),
    (Kind::Pin, "my PIN is 1234_5678 ok", "my PIN is  ok"),
    (Kind::Pin, "PIN: 4_8_2_1.", "PIN: ."),
];

/// `template` with its "_" filled from `seps` in turn.
fn spaced(template: &str, seps: &[char]) -> String {
    let mut parts = template.split('_');
    let mut out = parts.next().unwrap().to_owned();
    for (i, part) in parts.enumerate() {
        out.push(seps[i % seps.len()]);
        out.push_str(part);
    }
    out
}

/// What is wrong with what the scan makes of `text`, if anything.
fn wrong(kind: Kind, text: &str, want: &str) -> Option<String> {
    assert_same_verdict(text);
    let got = without_hits(text);
    let count = check_document(text).count(kind);
    (count != 1 || got != want).then(|| format!("{} {count}x {text:?} left {got:?}", kind.id()))
}

#[test]
fn every_space_counts_like_a_plain_one_between_groups() {
    let mut missed = Vec::new();
    for sp in inline_spaces() {
        for (kind, template, want) in GROUPED {
            // A tab or '\r' ends a PIN's line: the next cell of a table is not the PIN.
            if kind == Kind::Pin && matches!(sp, '\t' | '\r') {
                continue;
            }
            missed.extend(wrong(kind, &spaced(template, &[sp]), want));
        }
    }
    assert!(missed.is_empty(), "{}: {missed:#?}", missed.len());
}

#[test]
fn one_number_may_mix_two_kinds_of_space() {
    let mut missed = Vec::new();
    for seps in [['\u{2009}', ' '], [' ', '\u{3000}'], ['\u{a0}', '\u{2007}']] {
        for (kind, template, want) in GROUPED {
            missed.extend(wrong(kind, &spaced(template, &seps), want));
        }
    }
    assert!(missed.is_empty(), "{}: {missed:#?}", missed.len());
}

#[test]
fn spoken_pin_digits_may_stand_unusual_spaces_apart() {
    let text = "my pin is four\u{2009}eight\u{3000}two\u{a0}one, ok";
    assert_eq!(without_hits(text), "my pin is , ok");
}

#[test]
fn a_value_twice_with_different_spaces_is_one_detail_in_two_places() {
    let mut missed = Vec::new();
    for (kind, template, _) in GROUPED {
        let (one, two) = (spaced(template, &[' ']), spaced(template, &['\u{3000}']));
        // The second place has no naming words: the value alone.
        let value = |text: &str| {
            let h = locate(text)[0];
            text[h.start..h.end].to_owned()
        };
        let bare = value(&two);
        let text = format!("{one}, again {bare} end");
        let hits = locate_all(&text);
        let keys: Vec<String> = hits
            .iter()
            .map(|h| same_detail_key(h.kind, &text[h.start..h.end]))
            .collect();
        let both = hits.len() == 2
            && hits.iter().all(|h| h.kind == kind)
            && keys[0] == keys[1]
            && hits.iter().any(|h| text[h.start..h.end] == bare);
        if !both {
            missed.push(format!("{text:?}: {hits:?} {keys:?}"));
        }
    }
    assert!(missed.is_empty(), "{}: {missed:#?}", missed.len());
}

#[test]
fn a_line_break_of_any_sort_is_allowed_once() {
    let mut wrong_ones = Vec::new();
    for br in LINE_BREAKS {
        for (kind, template, want) in GROUPED {
            // A PIN stays on its line.
            if kind == Kind::Pin {
                let text = spaced(template, &[br]);
                if without_hits(&text).contains("5678") != template.contains("5678") {
                    wrong_ones.push(format!("pin over {text:?}"));
                }
                continue;
            }
            // One break, the rest plain spaces. A US number wants both alike.
            if !template.contains("123_45_") {
                let text = spaced(template, &[br, ' ', ' ', ' ', ' ']);
                wrong_ones.extend(wrong(kind, &text, want));
            }
        }
        let ssn = format!("ref 123{br}45{br}6789 ok");
        wrong_ones.extend(wrong(Kind::NationalIdentityNumber, &ssn, "ref  ok"));
        // The limit is per gap between two groups.
        for second in LINE_BREAKS {
            let card = format!("card 4111{br}{second}1111 1111 1111 ok");
            if !locate(&card).is_empty() {
                wrong_ones.push(format!("two breaks joined: {card:?}"));
            }
        }
        // A break and a space are not alike.
        let mixed = format!("ref 123{br}45 6789 ok");
        if !locate(&mixed).is_empty() {
            wrong_ones.push(format!("unlike separators: {mixed:?}"));
        }
    }
    assert!(
        wrong_ones.is_empty(),
        "{}: {wrong_ones:#?}",
        wrong_ones.len()
    );
}

#[test]
fn a_password_straight_after_its_word_is_taken_out_across_any_space() {
    for sp in inline_spaces() {
        let text = format!("password{sp}Rm4!vexed9 ok");
        assert_eq!(without_hits(&text), format!("password{sp} ok"), "{text:?}");
    }
    // On the next line it is not the value, and no empty place is reported.
    for br in LINE_BREAKS {
        let text = format!("password{br}Rm4!vexed9 ok");
        assert!(locate(&text).is_empty(), "{text:?}");
    }
}

#[test]
fn what_is_neither_white_space_nor_invisible_still_parts_a_number() {
    // items.id=1087 P2: an invisible character is read as nothing (see below).
    for c in ['_', 'x', '\u{b7}', '\u{2022}', '\u{2219}', '\u{30fb}'] {
        let text = format!("card 4111{c}1111{c}1111{c}1111");
        assert!(locate(&text).is_empty(), "{text:?}");
    }
}

// ---------------------------------------------------------------------------
// items.id=1087 P2: invisible characters are read as nothing
// ---------------------------------------------------------------------------

#[test]
fn an_invisible_character_anywhere_in_a_detail_is_read_as_nothing() {
    use crate::conductor::privacy::invisible::SAMPLES;
    let mut missed = Vec::new();
    for c in SAMPLES {
        for (kind, template, want) in GROUPED {
            // Before each separator, and inside the first group of the value.
            let mut text = spaced(&template.replace('_', &format!("{c}_")), &[' ']);
            let value_at = text.find(|ch: char| ch.is_ascii_digit()).unwrap();
            text.insert(value_at + 1, c);
            missed.extend(wrong(kind, &text, want));
        }
        // Between groups with nothing else, where the groups still make the number.
        let joined = format!("card 4111{c}1111{c}1111{c}1111 ok");
        missed.extend(wrong(Kind::CardNumber, &joined, "card  ok"));
        // Inside a naming word and inside a password.
        let named = format!("pass{c}word: Rm4{c}vexed9 ok");
        missed.extend(wrong(Kind::Password, &named, &format!("pass{c}word:  ok")));
        let phrase = format!("my social{c} security number is 123{c}456789 ok");
        missed.extend(wrong(
            Kind::NationalIdentityNumber,
            &phrase,
            &format!("my social{c} security number is  ok"),
        ));
    }
    assert!(missed.is_empty(), "{}: {missed:#?}", missed.len());
}

#[test]
fn a_value_twice_one_with_invisible_characters_is_one_detail() {
    use crate::conductor::privacy::invisible::SAMPLES;
    for c in SAMPLES {
        let text = format!("card 4111 1111 1111 1111, again 41{c}11 1111 1111 1111 end");
        let hits = locate_all(&text);
        let keys: Vec<String> = hits
            .iter()
            .map(|h| same_detail_key(h.kind, &text[h.start..h.end]))
            .collect();
        assert_eq!(hits.len(), 2, "{text:?}");
        assert_eq!(keys[0], keys[1], "{text:?}");
        assert!(hits.iter().any(|h| text[h.start..h.end].contains(c)));
    }
}

#[test]
fn a_saved_fact_with_invisible_characters_is_held() {
    use crate::conductor::privacy::invisible::SAMPLES;
    for c in SAMPLES {
        let card = format!("4111{c}1111{c}1111{c}1111");
        assert_eq!(
            held("colour", &card, None).unwrap().kind,
            Some(Kind::CardNumber),
            "{card:?}"
        );
        let label = format!("pass{c}word");
        assert_eq!(
            held(&label, "tulip", None).and_then(|h| h.kind),
            Some(Kind::Password),
            "{label:?}"
        );
    }
}

#[test]
fn invisible_characters_anywhere_cut_no_character() {
    use crate::conductor::privacy::invisible::SAMPLES;
    let mut rng = Rng(1088);
    let bits = [
        "4111", "1111", "123", "45", "6789", "GB82", "WEST", "PIN", "is", ":", "passport",
        "number", "password", " ", "-", ".", "\"", "\u{e9}", "\u{20ac}", "\u{3000}",
    ];
    for _ in 0..20_000 {
        let text: String = (0..2 + rng.next(30))
            .map(|_| {
                let c = SAMPLES[rng.next(SAMPLES.len() as u64) as usize];
                let bit = rng.pick(&bits);
                if rng.next(2) == 0 {
                    format!("{bit}{c}")
                } else {
                    format!("{c}{bit}")
                }
            })
            .collect();
        assert_same_verdict(&text);
        for h in locate_all(&text) {
            assert!(text.get(h.start..h.end).is_some(), "{text:?}");
        }
    }
}

#[test]
fn wide_spaces_anywhere_cut_no_character() {
    let mut all = inline_spaces();
    all.extend(LINE_BREAKS);
    for &c in &all {
        for n in [1, 2, 6, 7, 40] {
            let pad = c.to_string().repeat(n);
            for (_, template, _) in GROUPED {
                let inner = spaced(&template.replace('_', &format!("_{pad}")), &[c]);
                for text in [
                    format!("{pad}{inner}"),
                    format!("{inner}{pad}"),
                    inner.clone(),
                    format!("{pad}{}{pad}", inner.replace(' ', &pad)),
                ] {
                    assert_same_verdict(&text);
                    locate_all(&text);
                }
            }
        }
    }
    let mut rng = Rng(1087);
    let bits = [
        "4111", "1111", "123", "45", "6789", "GB82", "WEST", "PIN", "is", ":", "passport",
        "number", "password", "account", "bank", "four", "-", ".", "\"", "é", "€",
    ];
    for _ in 0..20_000 {
        let text: String = (0..2 + rng.next(30))
            .map(|_| {
                let c = all[rng.next(all.len() as u64) as usize];
                format!("{}{c}", rng.pick(&bits))
            })
            .collect();
        assert_same_verdict(&text);
        locate_all(&text);
    }
}

#[test]
fn a_saved_fact_with_unusual_spaces_is_held() {
    for sp in ['\u{2009}', '\u{3000}'] {
        let card = spaced("4111_1111_1111_1111", &[sp]);
        assert_eq!(
            held("colour", &card, None).unwrap().kind,
            Some(Kind::CardNumber),
            "{card:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// items.id=1087 P1: white space outside a number counts like a plain space
// ---------------------------------------------------------------------------

/// (kind, sentence with "_" where the space under test stands, what taking the
/// value out leaves, with the same "_")
const SPACED_WORDS: [(Kind, &str, &str); 16] = [
    // Rider 2026-12-26 18:38: a passphrase after an NBSP, taken whole.
    (
        Kind::Password,
        "password: sunflower_meadow_river",
        "password: ",
    ),
    (Kind::Password, "password_is_hunter2x ok", "password_is_ ok"),
    (
        Kind::Password,
        "the_password_was_Rm4vexed9 ok",
        "the_password_was_ ok",
    ),
    (
        Kind::Password,
        "password_to_Harbour2031lamp ok",
        "password_to_ ok",
    ),
    (
        Kind::Password,
        "The password is \"the_quick_brown_fox\" ok",
        "The password is \"\" ok",
    ),
    (
        Kind::Password,
        "My_passphrase_is_correct_horse_battery_staple.",
        "My_passphrase_is_.",
    ),
    (
        Kind::Password,
        "the_passcode_is_purple_elephant_dancing",
        "the_passcode_is_",
    ),
    (Kind::Pin, "my_PIN_is_4821 ok", "my_PIN_is_ ok"),
    (
        Kind::NationalIdentityNumber,
        "my_social_security_number_is_123456789 ok",
        "my_social_security_number_is_ ok",
    ),
    (
        Kind::DriversLicence,
        "driving_licence_number_123456789 ok",
        "driving_licence_number_ ok",
    ),
    (
        Kind::DriversLicence,
        "my_driver's_licence_is_D1234567 ok",
        "my_driver's_licence_is_ ok",
    ),
    (
        Kind::Passport,
        "12345678_is_my_passport_number",
        "_is_my_passport_number",
    ),
    (
        Kind::Passport,
        "12345678,_which_is_my_passport_number",
        ",_which_is_my_passport_number",
    ),
    (
        Kind::NationalId,
        "My_national_ID_number_is_123456789 ok",
        "My_national_ID_number_is_ ok",
    ),
    (
        Kind::BankAccount,
        "My_bank_account_number_is_1234567890 ok",
        "My_bank_account_number_is_ ok",
    ),
    (
        Kind::SecurityCode,
        "the_card_security_code_is_123 ok",
        "the_card_security_code_is_ ok",
    ),
];

#[test]
fn every_space_counts_like_a_plain_one_between_words() {
    let mut missed = Vec::new();
    for sp in inline_spaces() {
        for (kind, template, want) in SPACED_WORDS {
            // A tab or '\r' ends a PIN's line.
            if kind == Kind::Pin && matches!(sp, '\t' | '\r') {
                continue;
            }
            // A lone '\r' ends the line of a passphrase of plain words (below).
            let inside = template.matches('_').count() - want.matches('_').count();
            if sp == '\r' && inside > 0 && !template.contains('"') {
                continue;
            }
            let text = spaced(template, &[sp]);
            missed.extend(wrong(kind, &text, &spaced(want, &[sp])));
        }
    }
    assert!(missed.is_empty(), "{}: {missed:#?}", missed.len());
}

#[test]
fn ordinary_sentences_with_unusual_spaces_raise_nothing() {
    let mut raised = Vec::new();
    for sp in inline_spaces() {
        for sentence in ORDINARY_ABOUT_SECRETS {
            let text = sentence.replace(' ', &sp.to_string());
            if !check_document(&text).is_empty() {
                raised.push(text);
            }
        }
    }
    assert!(raised.is_empty(), "{}: {raised:#?}", raised.len());
}

#[test]
fn a_full_stop_and_an_unusual_space_end_the_thought() {
    for sp in inline_spaces() {
        // As with a plain space, the passport number of the next sentence is not
        // named by the word before the full stop.
        let plain = "I lost my passport. 12345678 was the ticket.";
        let text = plain.replace(' ', &sp.to_string());
        assert_eq!(
            check_document(&text).count(Kind::Passport),
            check_document(plain).count(Kind::Passport),
            "{text:?}"
        );
    }
}

#[test]
fn a_passphrase_stays_on_its_line_after_a_carriage_return() {
    let text = "password: sunflower\rmeadow river";
    assert_eq!(without_hits(text), "password: \rmeadow river");
}

#[test]
fn a_fact_label_with_unusual_spaces_names_its_kind() {
    for sp in inline_spaces() {
        let label = format!("social{sp}security");
        assert_eq!(
            held(&label, "123456789", None).and_then(|h| h.kind),
            Some(Kind::NationalIdentityNumber),
            "{label:?}"
        );
    }
}

#[test]
fn the_pass_marks_hold_with_unusual_spaces_between_words() {
    // The document pass marks, with every space of each letter another kind.
    for sp in ['\u{a0}', '\u{3000}', '\u{2009}'] {
        let swap = |text: &str| text.replace(' ', &sp.to_string());
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut missed = Vec::new();
        for kind in Kind::ALL {
            for sentence in positives(kind, &mut rng) {
                let text = swap(&letter(&mut rng, Some(&sentence)));
                if check_document(&text).count(kind) == 0 {
                    missed.push(format!("{}: {sentence:?}", kind.id()));
                }
            }
        }
        assert!(missed.is_empty(), "{sp:?} {}: {missed:#?}", missed.len());
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        for _ in 0..1000 {
            let text = swap(&letter(&mut rng, None));
            let found = check_document(&text);
            assert!(found.is_empty(), "{sp:?} {found:?}\n{text}");
        }
    }
}
