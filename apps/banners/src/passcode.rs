//! Finds the one-time code in a notification's text, for the card's "Copy 482913" button (`docs/design.md`, Copy
//! button). Pure text in, the code to copy out; the code itself must never reach a log or a file.
//!
//! A number counts only next to wording that says what it is, because most numbers in notifications are prices,
//! dates, order numbers, and phone numbers. The text is cut into words, each wording ("verification code", "OTP",
//! "your code") is given a reach, and the nearest number in reach wins. English only.

/// The shortest and longest codes, in characters, without a prefix or separator.
const CODE_LENGTH: std::ops::RangeInclusive<usize> = 4..=8;
/// Lengths of each half of a code written in two ("123-456", "1234 5678").
const HALF_LENGTHS: [usize; 2] = [3, 4];
/// Words between a wording and its code in one sentence: "verification code for your Acme account ending in 4321 is".
const SENTENCE_REACH: usize = 10;
/// Words between a wording and a code in a later or earlier sentence, which must be a sentence of its own.
const NEARBY_REACH: usize = 12;
/// Added to the distance of a code outside the wording's sentence, so one inside always wins.
const OTHER_SENTENCE_PENALTY: usize = 100;
/// Words a qualifier may sit before its noun ("verification and login code") or after "to" or "for".
const QUALIFIER_REACH: usize = 3;
const PURPOSE_REACH: usize = 6;

/// Nouns that mean a one-time code whatever is around them.
const PASSCODES: &[&str] = &["passcode", "passcodes", "otp", "otps"];
/// Nouns that mean one only with a qualifier or a direct link ("your code is 4821").
const CODE_NOUNS: &[&str] = &["code", "codes", "pin"];
/// Passwords count only when qualified ("one-time password"): a Wi-Fi password isn't a one-time code.
const PASSWORDS: &[&str] = &["password", "passwords"];
/// Qualifiers before a noun, hyphens and spaces removed ("one-time", "sign in", "two-factor").
const QUALIFIERS: &[&str] = &[
    "onetime",
    "verification",
    "verify",
    "security",
    "login",
    "signin",
    "authentication",
    "authenticator",
    "authorization",
    "auth",
    "2fa",
    "mfa",
    "twofactor",
    "2factor",
    "twostep",
    "2step",
    "temporary",
];
/// Qualifiers also used for bookings and accounts, so they don't vouch for a code with letters in it.
const LOOSE_QUALIFIERS: &[&str] = &["confirmation", "access", "activation"];
/// What a code is for, after "to" or "for": "use code 482913 to sign in".
const PURPOSES: &[&str] = &[
    "verify",
    "verification",
    "login",
    "signin",
    "authenticate",
    "authentication",
    "confirm",
];
/// A code noun right after one of these is another kind of code.
const OTHER_CODES: &[&str] = &[
    "promo",
    "promotional",
    "promotion",
    "coupon",
    "discount",
    "voucher",
    "offer",
    "gift",
    "referral",
    "invite",
    "reward",
    "zip",
    "postal",
    "post",
    "area",
    "country",
    "dialing",
    "sort",
    "order",
    "tracking",
    "booking",
    "reservation",
    "reference",
    "product",
    "item",
    "error",
    "status",
    "exit",
    "source",
    "qr",
    "bar",
    "gate",
    "door",
    "dress",
    "building",
    "course",
    "class",
];
/// Text about a sale: only a fully qualified wording still counts ("use code 2026 at checkout" doesn't).
const COMMERCE: &[&str] = &[
    "promo",
    "promotional",
    "coupon",
    "discount",
    "voucher",
    "checkout",
    "sale",
    "cashback",
    "redeem",
];
/// A number right after one of these (skipping `LINKS`) is something else: a label, a time, a place, or an amount.
const OTHER_NUMBERS: &[&str] = &[
    "order",
    "tracking",
    "invoice",
    "ticket",
    "case",
    "ref",
    "reference",
    "number",
    "numbers",
    "no",
    "num",
    "account",
    "acct",
    "card",
    "zip",
    "room",
    "suite",
    "unit",
    "apt",
    "box",
    "flight",
    "ext",
    "extension",
    "digits",
    "ending",
    "ends",
    "last",
    "in",
    "at",
    "by",
    "on",
    "until",
    "till",
    "before",
    "since",
    "from",
    "to",
    "of",
    "for",
    "over",
    "under",
    "call",
    "text",
    "dial",
    "usd",
    "eur",
    "gbp",
    "inr",
    "rs",
];
/// A number right before one of these is an amount.
const UNITS: &[&str] = &[
    "minute",
    "minutes",
    "min",
    "mins",
    "second",
    "seconds",
    "sec",
    "secs",
    "hour",
    "hours",
    "hrs",
    "day",
    "days",
    "week",
    "weeks",
    "month",
    "months",
    "year",
    "years",
    "am",
    "pm",
    "usd",
    "eur",
    "gbp",
    "inr",
    "dollars",
    "euros",
    "pounds",
    "percent",
    "points",
    "pts",
    "miles",
    "steps",
    "people",
    "items",
    "lines",
    "followers",
    "views",
    "likes",
];
/// A number a few words before one of these is a street address: "1432 East Mendocino Ave".
const STREETS: &[&str] = &[
    "street",
    "st",
    "ave",
    "avenue",
    "road",
    "rd",
    "blvd",
    "boulevard",
    "drive",
    "dr",
    "lane",
];
const STREET_REACH: usize = 3;
/// Words between a noun and its code that keep them linked: "code is now 4821".
const LINKS: &[&str] = &["is", "are", "now"];
const ENTER_VERBS: &[&str] = &["use", "enter", "type", "input"];
/// What may follow a code that opens a sentence of its own: "482913 expires in 10 minutes".
const CODE_VERBS: &[&str] = &["is", "expires", "valid", "will"];
/// Four digits in this range read as a year unless directly linked ("your code is 2026").
const YEARS: std::ops::RangeInclusive<u32> = 1900..=2099;

/// The one-time code in a notification, as it should be pasted. The body is searched first: a message's title is
/// its sender, often a number itself. A title's wording can vouch for a body's code, never the other way around.
pub fn find(title: &str, body: &str) -> Option<String> {
    Text::new(body)
        .best(0)
        .or_else(|| Text::new(title).best(0))
        .or_else(|| {
            let body_words = Text::new(title).words.len();
            Text::new(&format!("{title}\n{body}")).best(body_words)
        })
}

struct Word<'a> {
    /// The word without the punctuation around it.
    core: &'a str,
    /// Lowercase, without hyphens and apostrophes, for the word lists.
    key: String,
    /// The character right before `core` and the ones after it, when the writer put no space between.
    lead: Option<char>,
    trail: &'a str,
    sentence: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Shape {
    Digits,
    /// Letters and digits: counted only right beside a fully qualified wording.
    Mixed,
}
struct Candidate {
    /// The words it spans, both ends included ("123 456" is two).
    first: usize,
    last: usize,
    code: String,
    shape: Shape,
}

#[derive(Clone, Copy, PartialEq)]
enum Reach {
    /// The code must be directly linked: "your code is 4821", "4821 is your Acme code".
    Linked,
    /// Anywhere near in the sentence, or a nearby sentence of its own.
    Near,
}
struct Wording {
    at: usize,
    reach: Reach,
    /// Says "one-time code" outright, so it survives sale wording and can vouch for a code with letters.
    explicit: bool,
}

struct Text<'a> {
    words: Vec<Word<'a>>,
}

fn is_hyphen(c: char) -> bool {
    matches!(c, '-' | '\u{2010}' | '\u{2011}')
}
fn any(list: &[&str], key: &str) -> bool {
    list.contains(&key)
}

impl<'a> Text<'a> {
    fn new(text: &'a str) -> Self {
        let mut words = vec![];
        let mut sentence = 0;
        for line in text.lines() {
            for piece in line.split(|c: char| c.is_whitespace() || matches!(c, '—' | '–')) {
                for part in split_label(piece).into_iter().flatten() {
                    let core = part.trim_matches(|c: char| !c.is_alphanumeric());
                    if core.is_empty() {
                        continue;
                    }
                    // `core` is a slice of `part`, so its first match is at or before its own place; trimming
                    // only removes characters that can't start it.
                    let start = part.find(core).unwrap_or(0);
                    let trail = &part[start + core.len()..];
                    words.push(Word {
                        core,
                        key: core
                            .chars()
                            .filter(|c| !is_hyphen(*c) && !matches!(c, '\'' | '’'))
                            .flat_map(char::to_lowercase)
                            .collect(),
                        lead: part[..start].chars().next_back(),
                        trail,
                        sentence,
                    });
                    if trail.contains(['.', '!', '?']) {
                        sentence += 1;
                    }
                }
            }
            sentence += 1;
        }
        Self { words }
    }

    /// The nearest code to a wording, counting only codes from word `from` on.
    fn best(&self, from: usize) -> Option<String> {
        let wordings = self.wordings();
        let mut best: Option<(usize, String)> = None;
        for candidate in self.candidates().into_iter().filter(|c| c.first >= from) {
            let distance = wordings
                .iter()
                .filter_map(|wording| self.distance(wording, &candidate))
                .min();
            if let Some(distance) = distance
                && best.as_ref().is_none_or(|(nearest, _)| distance < *nearest)
            {
                best = Some((distance, candidate.code));
            }
        }
        best.map(|(_, code)| code)
    }

    fn key(&self, index: usize) -> &str {
        self.words.get(index).map_or("", |word| &word.key)
    }
    fn same_sentence(&self, a: usize, b: usize) -> bool {
        match (self.words.get(a), self.words.get(b)) {
            (Some(a), Some(b)) => a.sentence == b.sentence,
            _ => false,
        }
    }
    /// Whether the word at `index`, or it joined with the one before ("sign in", "one time"), is in `list`.
    fn phrase(&self, index: usize, list: &[&str]) -> bool {
        any(list, self.key(index))
            || (index > 0
                && self.same_sentence(index - 1, index)
                && any(list, &format!("{}{}", self.key(index - 1), self.key(index))))
    }
    /// Whether "to" or "for" and one of `PURPOSES` follow the word at `index` in its sentence.
    fn has_purpose(&self, index: usize) -> bool {
        (index + 1..=index + PURPOSE_REACH)
            .take_while(|&i| self.same_sentence(index, i))
            .any(|i| {
                matches!(self.key(i), "to" | "for")
                    && self.same_sentence(i, i + 1)
                    && (any(PURPOSES, self.key(i + 1)) || self.phrase(i + 2, PURPOSES))
            })
    }

    fn wordings(&self) -> Vec<Wording> {
        let commerce = self.words.iter().any(|word| any(COMMERCE, &word.key));
        let mut wordings = vec![];
        for (at, word) in self.words.iter().enumerate() {
            let key = word.key.as_str();
            if any(PASSCODES, key) {
                wordings.push(Wording {
                    at,
                    reach: Reach::Near,
                    explicit: true,
                });
                continue;
            }
            let is_code = any(CODE_NOUNS, key);
            if any(ENTER_VERBS, key) && self.has_purpose(at) {
                wordings.push(Wording {
                    at,
                    reach: Reach::Linked,
                    explicit: false,
                });
            }
            if !(is_code || any(PASSWORDS, key)) || self.is_other_code(at) {
                continue;
            }
            let qualified = |list| {
                (at.saturating_sub(QUALIFIER_REACH)..at)
                    .any(|i| self.same_sentence(i, at) && self.phrase(i, list))
            };
            let explicit = qualified(QUALIFIERS);
            let near = explicit || is_code && (qualified(LOOSE_QUALIFIERS) || self.has_purpose(at));
            if near || is_code {
                wordings.push(Wording {
                    at,
                    reach: if near { Reach::Near } else { Reach::Linked },
                    explicit,
                });
            }
        }
        wordings.retain(|wording| wording.explicit || !commerce);
        wordings
    }
    /// A code noun named as another kind of code: "promo code", "ZIP code".
    fn is_other_code(&self, noun: usize) -> bool {
        any(CODE_NOUNS, self.key(noun))
            && noun > 0
            && self.same_sentence(noun - 1, noun)
            && any(OTHER_CODES, self.key(noun - 1))
    }

    fn candidates(&self) -> Vec<Candidate> {
        let mut found = vec![];
        let mut index = 0;
        while index < self.words.len() {
            // Digit groups with only spaces between them are one number: a code in two halves, or a phone number.
            let first = index;
            while self.continues_number(index) {
                index += 1;
            }
            let last = index;
            index += 1;
            let shaped = if first == last {
                shape(&self.words[first])
            } else {
                self.spaced_halves(first, last)
            };
            let Some((code, shape)) = shaped else {
                continue;
            };
            let candidate = Candidate {
                first,
                last,
                code,
                shape,
            };
            if !self.is_other_number(&candidate) {
                found.push(candidate);
            }
        }
        found
    }
    fn continues_number(&self, index: usize) -> bool {
        let numeric = |word: &Word| word.core.starts_with(|c: char| c.is_ascii_digit());
        match (self.words.get(index), self.words.get(index + 1)) {
            (Some(word), Some(next)) => {
                word.sentence == next.sentence
                    && numeric(word)
                    && numeric(next)
                    && matches!(word.trail, "" | ")")
                    && next.lead.is_none()
                    && word.core.chars().all(|c| c.is_ascii_digit())
            }
            _ => false,
        }
    }
    fn spaced_halves(&self, first: usize, last: usize) -> Option<(String, Shape)> {
        let (a, b) = (&self.words[first], &self.words[last]);
        (last == first + 1
            && clean_edges(a.lead, b.trail)
            && a.trail.is_empty()
            && HALF_LENGTHS.contains(&a.core.len())
            && a.core.len() == b.core.len()
            && b.core.chars().all(|c| c.is_ascii_digit()))
        .then(|| (format!("{}{}", a.core, b.core), Shape::Digits))
    }
    /// Labels, amounts, and times around a number that say it isn't a code.
    fn is_other_number(&self, candidate: &Candidate) -> bool {
        let next = candidate.last + 1;
        let before = |index: usize, list| {
            self.same_sentence(candidate.last, index) && any(list, self.key(index))
        };
        if before(next, UNITS) || (next..next + STREET_REACH).any(|i| before(i, STREETS)) {
            return true;
        }
        self.word_before(candidate)
            .is_some_and(|i| any(OTHER_NUMBERS, self.key(i)) || self.is_other_code(i))
    }
    /// The word before a code in its sentence, skipping `LINKS`.
    fn word_before(&self, candidate: &Candidate) -> Option<usize> {
        (0..candidate.first)
            .rev()
            .take_while(|&i| self.same_sentence(i, candidate.first))
            .find(|&i| !any(LINKS, self.key(i)))
    }

    /// How far `candidate` is from `wording`, or `None` when the wording doesn't cover it.
    fn distance(&self, wording: &Wording, candidate: &Candidate) -> Option<usize> {
        let linked = self.linked(wording, candidate);
        let words = if candidate.first > wording.at {
            candidate.first - wording.at
        } else {
            wording.at - candidate.last
        };
        if linked {
            return Some(words);
        }
        let is_year = candidate
            .code
            .parse::<u32>()
            .is_ok_and(|n| candidate.code.len() == 4 && YEARS.contains(&n));
        if wording.reach == Reach::Linked || candidate.shape == Shape::Mixed || is_year {
            return None;
        }
        if self.same_sentence(wording.at, candidate.first) {
            return (words <= SENTENCE_REACH).then_some(words);
        }
        (words <= NEARBY_REACH && self.stands_alone(candidate))
            .then_some(words + OTHER_SENTENCE_PENALTY)
    }
    /// Directly joined: "code is 4821", "code: 4821", "4821 is your Acme code", and, for a qualified wording, "is"
    /// right before the code ("the login code for Acme is R7K2P").
    fn linked(&self, wording: &Wording, candidate: &Candidate) -> bool {
        // Letters need more than "code": "my code is abc123" is about something else.
        if candidate.shape == Shape::Mixed && !wording.explicit {
            return false;
        }
        let (first, last) = (candidate.first, candidate.last);
        if !self.same_sentence(wording.at, first) {
            return false;
        }
        if wording.at < first {
            return self.word_before(candidate) == Some(wording.at)
                || (wording.explicit && any(LINKS, self.key(first - 1)));
        }
        // An entering verb comes before its code, never after it.
        !any(ENTER_VERBS, self.key(wording.at))
            && matches!(self.key(last + 1), "is" | "as" | "your")
            && wording.at - last <= PURPOSE_REACH
    }
    /// Opens its sentence, and either ends it or goes on about itself ("482913 expires in 10 minutes").
    fn stands_alone(&self, candidate: &Candidate) -> bool {
        let opens =
            candidate.first == 0 || !self.same_sentence(candidate.first - 1, candidate.first);
        let next = candidate.last + 1;
        opens && (!self.same_sentence(candidate.last, next) || any(CODE_VERBS, self.key(next)))
    }
}

/// "code:482913" is a label and a value; "3:45" and "https://…" stay whole.
fn split_label(piece: &str) -> [Option<&str>; 2] {
    if let Some((label, value)) = piece.split_once([':', '：', '='])
        && !label.is_empty()
        && label.chars().all(|c| c.is_alphabetic() || is_hyphen(c))
        && !value.starts_with('/')
    {
        return [Some(label), Some(value)];
    }
    [Some(piece), None]
}

/// What may touch a code: quotes, brackets, and Markdown emphasis around it, but not "$", "#", "+", or "*4321".
fn clean_edges(lead: Option<char>, trail: &str) -> bool {
    let opens = match lead {
        None => true,
        Some(c @ ('*' | '_' | '`')) => trail.starts_with(c),
        Some(c) => "([{<\"'“‘«「【".contains(c),
    };
    opens && !trail.starts_with(['%', '$', '€', '£', '¥', '₹', '+', '/', '°'])
}

/// The code a single word holds: "482913", "482-913" and "G-482913" (which sites take without the hyphen or the
/// prefix), "R7K2P9", or "AB12-CD34".
fn shape(word: &Word) -> Option<(String, Shape)> {
    if !clean_edges(word.lead, word.trail) {
        return None;
    }
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    let mixed = |s: &str| {
        s.chars().all(|c| c.is_ascii_alphanumeric())
            && s.chars().any(|c| c.is_ascii_digit())
            && s.chars().any(|c| c.is_ascii_alphabetic())
    };
    if let Some((a, b)) = word.core.split_once(is_hyphen) {
        let halves = a.len() == b.len() && HALF_LENGTHS.contains(&a.len());
        if halves && digits(a) && digits(b) {
            return Some((format!("{a}{b}"), Shape::Digits));
        }
        let prefix = (1..=2).contains(&a.len()) && a.chars().all(|c| c.is_ascii_uppercase());
        if prefix && digits(b) && CODE_LENGTH.contains(&b.len()) {
            return Some((b.into(), Shape::Digits));
        }
        return (halves && mixed(&format!("{a}{b}"))).then(|| (word.core.into(), Shape::Mixed));
    }
    if !CODE_LENGTH.contains(&word.core.len()) {
        return None;
    }
    if digits(word.core) {
        Some((word.core.into(), Shape::Digits))
    } else {
        mixed(word.core).then(|| (word.core.into(), Shape::Mixed))
    }
}
