//! Which notifications get a copy button, and what it copies. Every code, number, and sender here is made up.
use banners::passcode::find;

#[track_caller]
fn picks(body: &str, code: &str) {
    assert_eq!(find("226200", body).as_deref(), Some(code), "{body}");
}
#[track_caller]
fn ignores(body: &str) {
    assert_eq!(find("226200", body), None, "{body}");
}

#[test]
fn the_body_code_wins_over_a_senders_number_in_the_title() {
    picks("Your One-Time Passcode is 482913.", "482913");
    // A sender's number is never the code, whatever the body says.
    assert_eq!(
        find("226200", "Your verification code was sent by email."),
        None
    );
    assert_eq!(find("226200", "482913"), None);
}

#[test]
fn common_wordings() {
    for body in [
        "Your verification code is 482913",
        "Your Acme verification code is: 482913. Don't share it with anyone.",
        "482913 is your Acme verification code.",
        "482913 is your Acme code",
        "[Acme] 482913 is your login code, valid for 5 minutes.",
        "Your Acme code: 482913",
        "Your code is 482913",
        "code:482913",
        "Use 482913 to verify your account.",
        "Enter 482913 to sign in to Acme",
        "Use code 482913 to log in. It expires in 1440 minutes.",
        "Use 482913 as your one time password",
        "OTP is 482913 for a purchase of $1,500.00 on your card ending 4321",
        "482913 is the OTP for a transaction of INR 5000 at ACME. Valid till 2026-12-16 18:30.",
        "Your login code for the card ending in 4321 is 482913",
        "Security code 482913. Acme will never call you for it.",
        "Your 2-step sign-in code is \"482913\"",
        "Your two-factor authentication code is (482913)",
        "Your temporary password is 482913",
        "PASSCODE - 482913",
        "Your PIN is 482913",
        "Your confirmation code is *482913*",
    ] {
        picks(body, "482913");
    }
    picks("Your code is 0042", "0042");
    picks("Your verification code is 48291376", "48291376");
}

#[test]
fn a_code_on_a_line_or_in_a_sentence_of_its_own() {
    picks(
        "Here is your login code:\n482913\nIt expires in 10 minutes.",
        "482913",
    );
    picks(
        "Enter this verification code. 482913. Don't share it.",
        "482913",
    );
    picks("482913\nThis is your Acme verification code", "482913");
}

#[test]
fn a_titles_wording_vouches_for_the_body_and_a_title_can_hold_the_code() {
    let found = |title, body| find(title, body);
    assert_eq!(
        found("Your verification code", "482913").as_deref(),
        Some("482913")
    );
    assert_eq!(
        found("Acme login code", "482913 expires in 10 minutes").as_deref(),
        Some("482913")
    );
    assert_eq!(
        found("482913 is your Acme code", "Acme <no-reply@example.com>").as_deref(),
        Some("482913")
    );
    assert_eq!(found("Your verification code", "Order 48291 shipped"), None);
}

#[test]
fn split_and_prefixed_codes_copy_as_sites_take_them() {
    picks("Your Acme code: 482-913\nDon't share it", "482913");
    picks("Your verification code is 482 913.", "482913");
    picks("Your verification code is 4829 1376", "48291376");
    picks("G-482913 is your Google verification code.", "482913");
    picks("Your code is 482\u{2011}913", "482913");
}

#[test]
fn letters_need_explicit_wording_right_beside_them() {
    picks("Your verification code is R7K2P9", "R7K2P9");
    picks("R7K2P is your login code", "R7K2P");
    picks("The sign-in code for Acme is AB12-CD34", "AB12-CD34");
    ignores("Your code is SAVE20");
    ignores("Your verification code was requested on an iPhone15");
    ignores("Your reservation confirmation code is HX4T2Q");
    ignores("Your verification code is waiting in the app");
}

#[test]
fn the_nearest_number_wins() {
    picks(
        "Order 55120: your delivery verification code is 4829, total $2000",
        "4829",
    );
    picks(
        "Your zip code is 95401. Your login code is 482913.",
        "482913",
    );
    picks("2026 update: your code is 2031", "2031");
}

#[test]
fn prices_dates_and_years_are_not_codes() {
    for body in [
        "Your one-time payment of $1500 went through",
        "Security code needed for your $4821 purchase",
        "Passcode changed on 12/16/2026",
        "Your verification code expired on 2026-12-16",
        "Your verification code expired in 2026",
        "Login code requested at 1530",
        "Your passcode was changed 1440 minutes ago",
        "One-time passcode sent. 5000 points added.",
        "Verification code sent, 1,500.00 USD pending",
    ] {
        ignores(body);
    }
}

#[test]
fn phone_numbers_and_addresses_are_not_codes() {
    for body in [
        "Your verification code was sent to 5550142",
        "Your security code was sent to the number ending in 4321",
        "Your login code was sent to *4321",
        "For a new passcode call (707) 555-0142",
        "For a new passcode call +1 707 555 0142",
        "For a new passcode call 707-555-0142",
        "For a new passcode text HELP to 22620",
        "Your ZIP code is 95401",
        "Enter ZIP code 95401 to verify your address",
        "Passcode help desk: 1432 Mendocino Ave",
        "Your area code 7075 changed",
    ] {
        ignores(body);
    }
}

#[test]
fn orders_tracking_and_offers_are_not_codes() {
    for body in [
        "Order 482913 has shipped",
        "Your order number is 482913",
        "Your tracking number is 48291376",
        "Verification complete for order #482913",
        "Ticket 48291: login issue resolved",
        "Use promo code 20265 for 20% off",
        "Use code 4829 at checkout",
        "Use code 4829 to confirm your discount",
        "Your gift code is 48291376",
        "Error code: 5012",
        "Scan the QR code 4829",
    ] {
        ignores(body);
    }
}

#[test]
fn ordinary_text_with_numbers() {
    for body in [
        "",
        "482913",
        "Dinner at 1830?",
        "I ran 10000 steps today",
        "the code review 48291 is ready, sign in to see it",
        "my code is 1200 lines now",
        "Your password was changed. Reference 482913",
        "The Wi-Fi password is 48291376",
        "See https://example.com/verify?code=482913 for your login",
        "Class of 2026 group chat",
        "room 4829, bring the security badge",
    ] {
        ignores(body);
    }
}
