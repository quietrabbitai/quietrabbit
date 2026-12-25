// A second fixture set for the high-risk details check (items.id=972), in ordinary
// prose. Written after the rules, and run once before any rule was changed for it.
// FIRST RUN, on commit 1097019: 0 of 100 plain letters flagged; 6 of 65 planted details missed.
// AFTER three clear gaps were fixed (a card after "order with", a password with no
// connector, dates written 20310312 or 12 05 2031): 0 flagged, 2 missed.
// The author knew the rules, so it is not a blind set. Every value is invented or a
// published test number.

use super::*;

/// Letters that hold no high-risk detail.
const PLAIN: [&str; 100] = [
    // Visa applications
    "Dear Sir or Madam, I am applying to extend my stay. I arrived on 4 March 2031 and my course ends on 30 June 2032. Please find my enrolment letter enclosed.",
    "I enclose two photographs and the fee of £1,048.00. My appointment is on 12/05/2031 at 10:45 at your office in Harbour Street.",
    "Thank you for your reply about my visa. You asked for bank statements covering the last 6 months; they will follow by post next week.",
    "My application reference is GWF0571 2288 4410. I have not heard anything since 2 February and would be grateful for an update.",
    "I have lived at 14 Alder Close, Norwich NR2 4QT since 2027. Before that I lived at 3 Mill Lane, York YO1 7HH.",
    "The visa centre told me that processing takes 15 working days. It has now been 31. Please call me on 07700 900482.",
    "I will be travelling with my two children, aged 6 and 9. Their school has agreed to the absence from 1 to 19 April.",
    "Please note that my surname changed after my marriage on 21 August 2029. I attach the certificate.",
    "You can reach our solicitor on +44 20 7946 0318 between 9 and 17 on weekdays. Our file number is 2031/4471/B.",
    "I understand the health surcharge is £776 per year and that I must pay it before I submit the form.",
    "My employer will confirm my salary of £38,500 in a separate letter signed by the finance director.",
    "Your passport and visa office has moved. The new address is Unit 7, 220 Station Road, open from 8:30.",
    "I booked flight BA 2491 for 17 July 2031 and can change it if the decision is delayed.",
    "The embassy website lists form VAF1A. I filled in all 24 pages and signed page 23 and page 24.",
    "Please keep the original degree certificate, number 48813, until you have finished checking it.",
    // Card disputes
    "I am writing about a charge of £249.99 on 3 January that I do not recognise. I have not shopped there.",
    "The transaction appeared twice on my statement dated 28/02/2031, once for 54.20 and once for 54.20 again.",
    "I cancelled the subscription on 5 May and kept the confirmation, reference CNL-448120-77. You still charged me.",
    "My card ending 4821 was used in a town I have never visited. I have blocked it in the app.",
    "The merchant promised a refund within 10 working days. Twenty days have passed and nothing has arrived.",
    "I would like to dispute the payment to Bluebird Travel for 1,320.00 made on 14 June 2031.",
    "Your fraud team rang me on Tuesday at 4 pm. The case number they gave me was 99120457.",
    "I attach the receipt, number 000184223, which shows that I paid cash and should not have been charged.",
    "The hotel kept my deposit of 150 euros although the room, number 312, was left in good order.",
    "Please send the replacement to my home address. I moved in October 2030 and told the branch then.",
    "The order number on the merchant's email is 114-8820193-4471025 and the amount is different from the charge.",
    "I did not receive the chargeback form you mentioned. Could you send it again to sam.reed@example.com?",
    "The direct debit of 32.50 should have stopped after the 12 month term ended on 1 September.",
    "Our club treasurer, Pat, will confirm that the 75 pounds was a membership fee paid in error.",
    "I have been a customer since 2019 and this is the first time I have had to question a payment.",
    // Bank forms and account letters
    "Please update my address on your records. My customer number is 30884127 and my new postcode is BS8 3NN.",
    "I would like to order a new chequebook and paying-in book to be sent to the branch in Castle Street.",
    "The form asks for two forms of identification. I will bring a utility bill dated within 3 months and a tenancy agreement.",
    "Our charity's annual income was £84,310 and its spending £79,902 in the year to 31 March 2031.",
    "I wish to close the savings account I opened for my daughter in 2024 and move the balance to her new one.",
    "Your leaflet says the rate is 4.15% AER on balances over £5,000. Does it apply to existing customers?",
    "The branch opens 9:30 to 3:30, Monday to Friday. I can come on the 8th or the 9th.",
    "Please stop the standing order of £600 to the landlord after the payment on 1 December.",
    "I have been told the transfer takes 3 to 5 working days. It was sent on Monday the 6th.",
    "My mortgage illustration, dated 11 November, quotes 25 years at 1,142.37 a month.",
    // Landlord letters
    "Dear Mr Hale, the boiler has failed again. It is a model 30i, fitted in 2022, and the fault code is F28.",
    "The rent of £1,150 is paid on the 1st of each month. I have never been late in 4 years.",
    "Please return my deposit of 1,326.92, which is held by the scheme under certificate 70412298.",
    "The meter readings on moving out were: gas 04821, electricity 55120 and 31877.",
    "The key safe by the door was changed on 2 March. I will tell you the new number by phone.",
    "I give one month's notice from 15 April 2031. My last day in the flat will be 14 May.",
    "The damp in the back bedroom has spread about 40 cm since the photographs of 9 January.",
    "An electrician, registration 61-2284, can attend on Friday between 8 and 12.",
    "The council tax band is D and the reference on the bill is 70023318845.",
    "You can reach me at the flat, 2/17 Quarry Road, or on 0131 496 0277 after six.",
    "The washing machine, serial number FD 9921 4471 0038, is still under warranty until 2033.",
    "I paid the plumber £95 on your behalf and enclose invoice 2031-0448.",
    "Parking space 12 has been taken by a van, registration KM31 PLO, three times this week.",
    "The inspection you booked for 10:00 on the 22nd clashes with my shift; could we say 16:00?",
    "Thank you for agreeing to repaint. The colour we had before was number 2163 from the trade range.",
    // Medical letters
    "Re: Jordan Ames, date of birth 04/11/1986, patient number 4471092. Thank you for referring this patient.",
    "Your NHS number is 943 476 5919. Please quote it when you book your blood test.",
    "Blood pressure was 128/82 and pulse 71. Weight 74.5 kg, height 1.79 m.",
    "Please take 500 mg twice a day for 7 days. If symptoms persist, ring the surgery on 01632 960118.",
    "Your appointment with the physiotherapist is on 3 June at 14:20 in room 6, second floor.",
    "Hospital number RJ1 2201948. The scan of 18 February shows no change since 2029.",
    "HbA1c 41 mmol/mol, cholesterol 4.8, both within the expected range for your age.",
    "The waiting time for this clinic is currently 18 to 22 weeks from the date of referral.",
    "I saw Robin in clinic today. Sleep has improved and the dose of 20 mg can stay as it is.",
    "Vaccination record: batch FA4471, given on 12 October, next due in 2041.",
    "Please bring a list of your medicines and your appointment card. Parking costs £3.20 an hour.",
    "The insurer asked for your policy number, 88201-4471, before they will authorise treatment.",
    "Sample reference 31-004812-7 was received by the laboratory at 08:15 on 5 May.",
    "You were discharged on 2031-04-19 with advice to rest for 2 weeks and avoid lifting over 5 kg.",
    "Our practice code is P81044 and our fax number is 01632 960999.",
    // Order complaints
    "Order 204-5518820-9931 arrived on 9 May with a cracked lid. I would like a replacement.",
    "The tracking number 1Z 999 AA1 01 2345 6784 says delivered, but nothing was left at number 31.",
    "I ordered 2 chairs, item code 44-1190, and received 1 table. The invoice total was 189.98.",
    "Your courier's reference is 7789 0012 4455 9921. The parcel has been at the depot since Sunday.",
    "The ISBN on the book I ordered was 978-0-306-40615-7; the one in the box is a different edition.",
    "The kettle, serial 5530018842, stopped working after 11 days. The receipt is enclosed.",
    "I was promised a callback within 48 hours. It has been 9 days. My number is (020) 7946 0991.",
    "The phone's IMEI is 356938035643809 and it arrived with a scratched screen.",
    "Please refund 63.00 to the original payment method and confirm in writing by the 30th.",
    "The sofa measures 210 by 92 cm, not the 190 by 92 stated on your page 14.",
    "I have the delivery note signed at 17:42 by someone called Lee. Nobody by that name lives here.",
    "The voucher code SPRING31 was refused at the checkout although it runs until June.",
    "Your email of 3/3 says the part, 88-42-1107, is out of stock until week 27.",
    "I paid for next day delivery, 8.95, and it took 6 days. Please refund the difference.",
    "Barcode 5012345678900 is on the box, which contained only the instructions.",
    // Everyday
    "Dear Gran, thank you for the £20. I spent it on paints and saved the rest.",
    "The match is on Saturday at 3. Bring 5 pounds for the minibus and your boots.",
    "Minutes of 14 January: 11 present, 3 apologies. The fete raised 1,204.60.",
    "We measured the wall at 3.45 m. You will need about 12 litres for two coats.",
    "Happy 40th! The table is booked for 8 pm on the 19th under the name Morgan.",
    "The password for the school portal will be sent separately. Do not reply to this message.",
    "Please remember to change your PIN at the first opportunity and never share it with anyone.",
    "The recovery went well and she was walking by the 3rd day, which the nurse said is early.",
    "I planted 60 bulbs, 24 of them tulips, and labelled the rows 1 to 6.",
    "Bus 41 now leaves at 07:52 and 08:22; the 08:07 has been withdrawn from 1 August.",
    "The allotment fee is 45 a year, due by 1 April; plot 17 is mine and plot 18 is Asha's.",
    "Our flight lands at 23:05 at terminal 2. If it is late, ring Dev on 07700 900113.",
    "The choir needs 32 copies of page 6 and page 7 before the concert on the 12th.",
    "Gas engineer's visit: between 7 and 1 on 9 September, job sheet 5520-118.",
    "We counted 1,204 signatures, 310 more than last year, and sent them on 2 October 2031.",
];

/// (kind, a sentence or two of prose that holds one detail of that kind)
const PLANTED: [(Kind, &str); 65] = [
    (Kind::CardNumber, "The charge I dispute was made with my card, 4111 1111 1111 1111, on 3 January."),
    (Kind::CardNumber, "You can take the outstanding rent from the Mastercard 5555-5555-5555-4444 as agreed."),
    (Kind::CardNumber, "For the visa fee please debit 378282246310005 before Friday."),
    (Kind::CardNumber, "I paid for the order with 6011 1111 1111 1117 and have not had the money back."),
    (Kind::CardNumber, "Here are the details you asked for over the phone: 4012888888881881, valid to 09/33."),
    (Kind::BankAccount, "Please pay the deposit back into my bank account, 41227809, at the Castle Street branch."),
    (Kind::BankAccount, "My salary goes to account number 70415528, sort code 20-00-00, at Northern Mutual Bank."),
    (Kind::BankAccount, "For the refund, the sort code is 30-91-12 and the account is 55810274."),
    (Kind::BankAccount, "Bank: Harbour Savings. Name: R. Lowe. Account no: 0093 1185 27."),
    (Kind::BankAccount, "I bank with the Co-op and my account there is 65544120 should you need it."),
    (Kind::Iban, "From abroad you can send it to GB82 WEST 1234 5698 7654 32."),
    (Kind::Iban, "Our landlord in Berlin asks for rent to DE89370400440532013000 each month."),
    (Kind::Iban, "The consulate fee goes to FR14 2004 1010 0505 0001 3M02 606 with my name as reference."),
    (Kind::Iban, "Please refund to NL91ABNA0417164300, which is the account I paid from."),
    (Kind::Iban, "IBAN (Spain): ES91 2100 0418 4502 0005 1332."),
    (Kind::Passport, "I hold a British passport, number 533401287, issued in Peterborough."),
    (Kind::Passport, "My daughter's passport is number K4471920 and it runs out next year."),
    (Kind::Passport, "Passport details for the booking: LN8842017, surname Okafor."),
    (Kind::Passport, "The number printed in my passport is 120 884 532, if the airline needs it."),
    (Kind::Passport, "Please record the new passport, no. PA7719305, on my file."),
    (Kind::DriversLicence, "My driving licence number is SMITH 710238 JA9KL, as shown on the card."),
    (Kind::DriversLicence, "The other driver gave me licence number D4471-20938-11 at the scene."),
    (Kind::DriversLicence, "For the hire car you will need my driver's licence: 99012478."),
    (Kind::DriversLicence, "Driving licence no: OKAFO 802114 T99XY (full, clean)."),
    (Kind::DriversLicence, "I attach a copy of my drivers license, F255-9215-0094, for the application."),
    (Kind::NationalId, "My national ID card number is 880214-5523 and it was issued in Malmo."),
    (Kind::NationalId, "The clinic asked for my identity card, which is number X4471882K."),
    (Kind::NationalId, "ID card: 2 8410 55102 334. Please copy it onto the form."),
    (Kind::NationalId, "You will find my national identity card number, 784-1986-4471920-1, on the second line."),
    (Kind::NationalId, "As proof I give the number of my id card, AB99120457."),
    (Kind::NationalIdentityNumber, "My National Insurance number is QQ 12 34 56 C, please check the contributions."),
    (Kind::NationalIdentityNumber, "For the tax refund they need my SSN, 536-22-8914."),
    (Kind::NationalIdentityNumber, "Our new tenant's social security number is 212 44 9083."),
    (Kind::NationalIdentityNumber, "NI: JK654321B (this is for the payroll office)."),
    (Kind::NationalIdentityNumber, "The benefits office has my social insurance number as 046 454 286."),
    (Kind::VisaNumber, "My current visa number is 00718842 and it expires in June."),
    (Kind::VisaNumber, "The sticker in my old passport shows visa no. 448120775."),
    (Kind::VisaNumber, "Please quote visa grant number 0058 1274 4471 9 in your reply."),
    (Kind::VisaNumber, "Visa number (from the vignette): AA4471920."),
    (Kind::VisaNumber, "I was granted entry under visa 66120458 last autumn."),
    (Kind::Password, "The wifi in the flat is called Quarry17 and the password is bluebell-Kettle9."),
    (Kind::Password, "To see the scan results log in as jordan.ames, password Rm4!vexed."),
    (Kind::Password, "I changed the online banking password to Harbour2031lamp so you can pay the bills."),
    (Kind::Password, "Login: s.reed / Password: tangerine44"),
    (Kind::Password, "Her tablet unlocks with the passcode 884120, in case the nurse needs it."),
    (Kind::Pin, "The PIN for the card is 7391; please destroy this note afterwards."),
    (Kind::Pin, "Use PIN 4406 at the cash machine outside the surgery."),
    (Kind::Pin, "My pin number is 2580 and Dad knows it too."),
    (Kind::Pin, "The alarm panel wants a PIN, which is 9137."),
    (Kind::Pin, "I have written the card's PIN (5521) on the back of the envelope."),
    (Kind::ApiKey, "The shop's developer sent this key: sk_live_51Hx9ExampleOnly00aa11bb22."),
    (Kind::ApiKey, concat!("Put gh", "p_Example0000000000000000000000000001 into the deploy settings.")),
    (Kind::ApiKey, "Your API key is Zq81-LmN4-77aa-PQ09-ssT2, keep it private."),
    (Kind::ApiKey, concat!("The old AWS id AK", "IAIOSFODNN7EXAMPLE is still in the script.")),
    (Kind::ApiKey, "access token: 9f8e7d6c5b4a39281706"),
    (Kind::RecoveryPhrase, "If I am in hospital, the wallet words are legal winner thank year wave sausage worth useful legal winner thank yellow."),
    (Kind::RecoveryPhrase, "Recovery phrase for the backup: letter advice cage absurd amount doctor acoustic avoid letter advice cage above"),
    (Kind::RecoveryPhrase, "Here it is, one per line:\nzoo\nzoo\nzoo\nzoo\nzoo\nzoo\nzoo\nzoo\nzoo\nzoo\nzoo\nwrong\nKeep it dry."),
    (Kind::RecoveryPhrase, "1) ozone 2) drill 3) grab 4) fiber 5) curtain 6) grace 7) pudding 8) thank 9) cruise 10) elder 11) eight 12) picnic"),
    (Kind::RecoveryPhrase, "My seed is scheme spot photo card baby mountain device kick cradle pact join borrow, written for Sam."),
    (Kind::SecurityCode, "The three digits on the back, the CVV, are 812."),
    (Kind::SecurityCode, "Expiry 04/33, CVC 229."),
    (Kind::SecurityCode, "They asked for the card security code and I told them 4417."),
    (Kind::SecurityCode, "cvv: 093"),
    (Kind::SecurityCode, "For card verification the number is 551."),
];

#[test]
fn second_set_report() {
    let flagged: Vec<String> = PLAIN
        .iter()
        .filter_map(|text| {
            let found = check_document(text);
            let kinds: Vec<&str> = found.kinds().map(|(k, _)| k.id()).collect();
            (!found.is_empty()).then(|| format!("FALSE {kinds:?} {text}"))
        })
        .collect();
    let missed: Vec<String> = PLANTED
        .iter()
        .filter(|(kind, text)| check_document(text).count(*kind) == 0)
        .map(|(kind, text)| format!("MISS {} {text}", kind.id()))
        .collect();
    println!("plain flagged: {}/{}", flagged.len(), PLAIN.len());
    println!("planted missed: {}/{}", missed.len(), PLANTED.len());
    for line in flagged.iter().chain(&missed) {
        println!("{line}");
    }
    assert!(flagged.is_empty(), "{flagged:?}");
    // Left as misses on purpose: "licence number" alone also names software, trade
    // and TV licences, and a bare "visa" is also a payment card.
    let known = [Kind::DriversLicence, Kind::VisaNumber];
    let kinds: Vec<Kind> = PLANTED
        .iter()
        .filter(|(kind, text)| check_document(text).count(*kind) == 0)
        .map(|(kind, _)| *kind)
        .collect();
    assert_eq!(kinds, known, "{missed:?}");
}
