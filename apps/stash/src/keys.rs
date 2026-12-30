//! Recognizes API keys and tokens, and masks them for display. A key never goes into the saved history:
//! it lives in memory for an hour and is never shared with an extension.

/// Prefixes that mark a token whatever follows. The mask keeps the prefix so the user can tell keys apart.
const PREFIXES: &[&str] = &[
    "github_pat_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "glpat-",
    "sk-ant-",
    "sk-proj-",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "pk_live_",
    "sk-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xapp-",
    "AKIA",
    "ASIA",
    "AIza",
    "ya29.",
    "hf_",
    "npm_",
    "pypi-",
    "dop_v1_",
    "tskey-",
    "shpat_",
    "SG.",
];

// Stash's conservative token heuristics: short suffixes/parts and ordinary identifiers stay text.
const MIN_PREFIX_SUFFIX: usize = 16;
const RANDOM_TOKEN_LENGTH: std::ops::RangeInclusive<usize> = 24..=200;
const MIN_RANDOM_ENTROPY: f64 = 4.2;
const MIN_JWT_PART_LENGTH: usize = 8;
const ASCII_CHARACTER_COUNT: usize = 128;

// A Canvas LMS access token is `<shard id>~<random>`, e.g. `8683~` then 64 letters and digits (Canvas'
// `AccessToken`, `TOKEN_SIZE = 64`). `~` isn't a token character, so it has its own rule. The shard id isn't
// secret; the mask keeps it, like a prefix.
const CANVAS_SEPARATOR: char = '~';
const CANVAS_SHARD_DIGITS: std::ops::RangeInclusive<usize> = 1..=20;
const MIN_CANVAS_SECRET: usize = 40;

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '=' | '+' | '/')
}

fn prefix_of(text: &str) -> Option<&'static str> {
    PREFIXES.iter().copied().find(|p| text.starts_with(p) && text.len() >= p.len() + MIN_PREFIX_SUFFIX)
}

/// Bits of entropy per character.
fn entropy(text: &str) -> f64 {
    let mut counts = [0u32; ASCII_CHARACTER_COUNT];
    let mut n = 0.0;
    for b in text.bytes().filter(u8::is_ascii) {
        counts[b as usize] += 1;
        n += 1.0;
    }
    counts.iter().filter(|c| **c > 0).map(|&c| f64::from(c) / n).map(|p| -p * p.log2()).sum()
}

/// Whether `text` ends in a file extension: a dot, then 2 to 5 letters and digits in one case (`.pdf`, `.JPG`, `.mp4`).
fn has_extension(text: &str) -> bool {
    text.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty()
            && (2..=5).contains(&extension.len())
            && extension.bytes().all(|b| b.is_ascii_alphanumeric())
            && extension.bytes().any(|b| b.is_ascii_alphabetic())
            && !(extension.bytes().any(|b| b.is_ascii_uppercase()) && extension.bytes().any(|b| b.is_ascii_lowercase()))
    })
}

/// Whether most of `text` is words, as in a file name without its extension (`ENGR34_Homework7_AlexRivera`): at least
/// three quarters of its letters and digits sit in runs of four or more letters with a vowel. A run is capitals, or
/// small letters with at most one capital before them. Of 60,000 random tokens per length, 0.07% at 24 characters and
/// 0.01% at 32 pass, so nearly every real key still reads as random.
fn reads_as_words(text: &str) -> bool {
    const MIN_WORD: usize = 4;
    let is_word = |run: &str| {
        run.len() >= MIN_WORD && run.bytes().any(|b| matches!(b.to_ascii_lowercase(), b'a' | b'e' | b'i' | b'o' | b'u' | b'y'))
    };
    let mut in_words = 0;
    for run in text.split(|c: char| !c.is_ascii_alphabetic()) {
        let bytes = run.as_bytes();
        let mut start = 0;
        for i in 1..=bytes.len() {
            // A run ends where a capital follows a small letter, and where a small letter follows two capitals.
            let ends = i == bytes.len()
                || (bytes[i].is_ascii_uppercase() && bytes[i - 1].is_ascii_lowercase())
                || (bytes[i].is_ascii_lowercase() && bytes[i - 1].is_ascii_uppercase() && i - 1 > start);
            if ends {
                if is_word(&run[start..i]) {
                    in_words += i - start;
                }
                start = i;
            }
        }
    }
    in_words * 4 >= text.bytes().filter(u8::is_ascii_alphanumeric).count() * 3
}

/// A long random-looking single token: mixed case and digits, no spaces, not a path, a link, or a file name.
/// Git hashes and UUIDs are lowercase hex, so they stay out.
fn looks_random(text: &str) -> bool {
    let len = text.chars().count();
    if !RANDOM_TOKEN_LENGTH.contains(&len) || !text.chars().all(is_token_char) {
        return false;
    }
    if text.contains("//") || text.contains('\\') || text.starts_with('/') || text.starts_with("www.") {
        return false;
    }
    if has_extension(text) || reads_as_words(text) {
        return false;
    }
    let upper = text.chars().any(|c| c.is_ascii_uppercase());
    let lower = text.chars().any(|c| c.is_ascii_lowercase());
    let digit = text.chars().any(|c| c.is_ascii_digit());
    upper && lower && digit && entropy(text) > MIN_RANDOM_ENTROPY
}

/// A Canvas token's `<shard id>~` part, when the rest is a long random run of letters and digits. Paths
/// (`~/dev`, `C:\PROGRA~1`) and approximate numbers (`~100`, `10~20`) fail the digit or random-run checks.
fn canvas_prefix(text: &str) -> Option<&str> {
    let (shard, secret) = text.split_once(CANVAS_SEPARATOR)?;
    let shard_ok = CANVAS_SHARD_DIGITS.contains(&shard.len()) && shard.bytes().all(|b| b.is_ascii_digit());
    let secret_ok =
        secret.len() >= MIN_CANVAS_SECRET && secret.bytes().all(|b| b.is_ascii_alphanumeric()) && looks_random(secret);
    (shard_ok && secret_ok).then(|| &text[..=shard.len()])
}

/// Quote marks a copied value is often wrapped in (`.env` lines, JSON strings, shell arguments).
const QUOTES: [char; 3] = ['"', '\'', '`'];

/// The copied text without surrounding whitespace and one pair of matching quotes, so `"<token>"` is judged
/// and masked like `<token>`.
fn unquoted(text: &str) -> &str {
    let t = text.trim();
    QUOTES.iter().find_map(|&q| t.strip_prefix(q)?.strip_suffix(q)).map_or(t, str::trim)
}

fn is_jwt(text: &str) -> bool {
    let mut parts = text.split('.');
    let (Some(header), Some(payload), Some(signature), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    header.starts_with("eyJ")
        && payload.starts_with("eyJ")
        && [header, payload, signature].iter().all(|part| part.len() >= MIN_JWT_PART_LENGTH)
}

/// True for text that should go in the key bucket.
pub fn is_key(text: &str) -> bool {
    let t = unquoted(text);
    if t.starts_with("-----BEGIN") && t.contains("PRIVATE KEY") {
        return true;
    }
    if t.contains(char::is_whitespace) {
        return false;
    }
    prefix_of(t).is_some_and(|_| t.chars().all(is_token_char)) || canvas_prefix(t).is_some() || is_jwt(t) || looks_random(t)
}

/// What a key row shows: its prefix, if it has a known one, then dots.
pub fn mask(text: &str) -> String {
    let t = unquoted(text);
    if t.starts_with("-----BEGIN") {
        return "Private key ••••".to_owned();
    }
    match prefix_of(t) {
        Some(p) => format!("{p}••••"),
        None if let Some(p) = canvas_prefix(t) => format!("{p}••••"),
        None if is_jwt(t) => "eyJ••••".to_owned(),
        None => "••••••••".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jwt_requires_exactly_three_sufficiently_long_parts() {
        assert!(is_jwt("eyJaaaaa.eyJbbbbb.cccccccc"));
        for text in
            ["eyJaaaaa.eyJbbbbb", "eyJaaaaa.eyJbbbbb.cccccccc.", "eyJaaaaa.eyJbbbbb.ccccccc", "eyJaaaaa.zzzbbbbb.cccccccc"]
        {
            assert!(!is_jwt(text), "{text}");
        }
    }

    #[test]
    fn known_tokens_are_keys_and_keep_their_prefix() {
        let gh = "ghp_a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8";
        assert!(is_key(gh));
        assert_eq!(mask(gh), "ghp_••••");
        assert!(is_key("sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789"));
        assert_eq!(mask("sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789"), "sk-ant-••••");
        assert!(is_key("AKIAIOSFODNN7EXAMPLE1234"));
    }

    #[test]
    fn ordinary_text_is_not_a_key() {
        assert!(!is_key("hello world"));
        assert!(!is_key("https://github.com/example/clipboard/pull/1"));
        assert!(!is_key("C:\\Users\\alex\\dev\\stash\\src\\main.rs"));
        // A git hash and a UUID are lowercase hex.
        assert!(!is_key("2c1c83c4b9e0d3f1a7e6b5c4d3e2f1a0b9c8d7e6"));
        assert!(!is_key("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!is_key("ghp_short"));
        assert!(!is_key("sk-this is a sentence that starts like a key"));
        assert!(!is_key("ThisIsAVeryLongCamelCaseIdentifierName"));
        for name in [
            "ENGR34_Homework7_AlexRivera.pdf",
            "ENGR34_Homework7_AlexRivera",
            "MATH2-HW5.1-Solutions-Alex",
            "Lab3_PHYS42_Fa26_AR_v2.docx",
            "src/App2/components/ThemeProvider.tsx",
            "IMG_20261221_Kq7xBz_HDR.JPG",
        ] {
            assert!(!is_key(name), "{name}");
        }
    }

    #[test]
    fn canvas_tokens_are_keys_and_keep_their_shard_id() {
        // Fake tokens in Canvas' shape: shard id, `~`, 64 letters and digits.
        let token = "8683~Qm7vTx2KbN9wLc4RzH6pYd3FgJ8sWe5AuK2nVb7XtM4qPr9CyL6hGd3ZwE8jTk2N";
        assert!(is_key(token));
        assert_eq!(mask(token), "8683~••••");
        // Copied from a browser with a line break before it.
        assert!(is_key(&format!("\r\n{token}")));
        let one = "1~aB3dE5fG7hJ9kL2mN4pQ6rS8tU0vW2xY4zA6bC8dE0fG2hJ4kL6mN8pQ0rS2tU4v";
        assert!(is_key(one));
        assert_eq!(mask(one), "1~••••");
    }

    #[test]
    fn text_with_a_tilde_is_not_a_canvas_token() {
        for text in [
            "~/dev/windowsill",
            "C:\\PROGRA~1\\Common~1",
            "~100",
            "10~20",
            "about 100~200 items",
            "8683~short",
            "8683~",
            // Lowercase and digits only, like a hash.
            "8683~2c1c83c4b9e0d3f1a7e6b5c4d3e2f1a0b9c8d7e6a1b2c3d4",
            // Not a digit shard id.
            "abc~Qm7vTx2KbN9wLc4RzH6pYd3FgJ8sWe5AuK2nVb7XtM4qPr9CyL6hGd3Zw",
            // Punctuation in the secret part.
            "8683~Qm7vTx2KbN9wLc4RzH6pYd3F/gJ8sWe5AuK2nVb7XtM4qPr9CyL6hGd3Zw",
            "8683~ThisIsAVeryLongCamelCaseIdentifierNameForTesting",
        ] {
            assert!(!is_key(text), "{text}");
        }
    }

    #[test]
    fn quoted_keys_are_keys() {
        // A value copied from a `.env` line or a JSON string keeps its quotes.
        for text in [
            "\"Zx9Qm2Lr7Tb4Wn8Kp3Hs6Vd1Fg5Jc0Ya\"",
            "'Zx9Qm2Lr7Tb4Wn8Kp3Hs6Vd1Fg5Jc0Ya'",
            "`Zx9Qm2Lr7Tb4Wn8Kp3Hs6Vd1Fg5Jc0Ya`",
            " \"Zx9-Qm2Lr7Tb4Wn8Kp3Hs6Vd1Fg5Jc0\"\r\n",
        ] {
            assert!(is_key(text), "{text}");
        }
        assert_eq!(mask("\"ghp_a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8\""), "ghp_••••");
        // Only one matching pair comes off, and quoted prose stays text.
        assert!(!is_key("\"Zx9Qm2Lr7Tb4Wn8Kp3Hs6Vd1Fg5Jc0Ya'"));
        assert!(!is_key("\"hello world\""));
        assert!(!is_key("\""));
    }

    #[test]
    fn random_tokens_and_private_keys_are_keys() {
        assert!(is_key("Zx9Qm2Lr7Tb4Wn8Kp3Hs6Vd1Fg5Jc0Ya"));
        assert!(is_key("-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----"));
        assert_eq!(mask("-----BEGIN RSA PRIVATE KEY-----\nabc"), "Private key ••••");
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        assert!(is_key(jwt));
        assert_eq!(mask(jwt), "eyJ••••");
    }
}
