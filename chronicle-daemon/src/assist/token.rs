//! Assistant tokens, their SHA-256 hashes, and assistant names, in types whose
//! `Debug` hides their text.

use std::fmt;

/// SHA-256 of a token.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TokenHash(pub [u8; 32]);

impl fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenHash(…)")
    }
}

unsafe extern "C" {
    /// CommonCrypto's one-shot SHA-256, in libSystem.
    fn CC_SHA256(data: *const std::ffi::c_void, len: u32, md: *mut u8) -> *mut u8;
}

/// SHA-256 of a token as a hello presents it. A hello line is at most 256
/// bytes, so the length fits CommonCrypto's 32-bit count.
pub fn hash_presented(presented: &str) -> TokenHash {
    let bytes = presented.as_bytes();
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    let mut digest = [0u8; 32];
    // SAFETY: `bytes` is valid for `len` bytes, which is at most its length,
    // and `digest` holds the 32 bytes CC_SHA256 writes.
    unsafe { CC_SHA256(bytes.as_ptr().cast(), len, digest.as_mut_ptr()) };
    TokenHash(digest)
}

/// The prefix that lets a secret scanner spot a leaked token.
const TOKEN_PREFIX: &str = "chra_";
/// The most characters a name may have after trimming.
const NAME_MAX_CHARS: usize = 64;

/// Unicode 16.0's format characters (general category Cf), 170 code points,
/// as inclusive ranges.
const FORMAT_CHARS: &[(u32, u32)] = &[
    (0x00AD, 0x00AD),
    (0x0600, 0x0605),
    (0x061C, 0x061C),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x180E, 0x180E),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x2064),
    (0x2066, 0x206F),
    (0xFEFF, 0xFEFF),
    (0xFFF9, 0xFFFB),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x13430, 0x1343F),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F),
];

/// An assistant's token: `chra_` and 43 base64url characters that encode 32
/// random bytes. Its `Debug` and `Display` show only the prefix.
pub struct Token(String);

impl Token {
    /// A new token from 32 bytes of the OS's random source.
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("OS CSPRNG");
        let mut text = String::with_capacity(TOKEN_PREFIX.len() + 43);
        text.push_str(TOKEN_PREFIX);
        base64::Engine::encode_string(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            bytes,
            &mut text,
        );
        Self(text)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// SHA-256 of the whole token, as the list stores it.
    pub fn hash(&self) -> TokenHash {
        hash_presented(&self.0)
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("chra_…")
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("chra_…")
    }
}

/// Why a name was refused. The message never holds the name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    #[error("the name is empty")]
    Empty,
    #[error("the name is over 64 characters")]
    TooLong,
    #[error("the name holds a control or format character, or a line or paragraph separator")]
    RefusedCharacter,
}

/// A trimmed name of 1 to 64 characters, with no control or format character
/// and no line or paragraph separator. Its `Debug` hides the text.
#[derive(Clone, PartialEq, Eq)]
pub struct Name(String);

impl Name {
    pub fn parse(raw: &str) -> Result<Self, NameError> {
        let name = raw.trim();
        if name.is_empty() {
            return Err(NameError::Empty);
        }
        if name.chars().count() > NAME_MAX_CHARS {
            return Err(NameError::TooLong);
        }
        if name.chars().any(is_refused) {
            return Err(NameError::RefusedCharacter);
        }
        Ok(Self(name.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Name(…)")
    }
}

/// Unicode categories Cc and Cf, and U+2028 and U+2029.
fn is_refused(c: char) -> bool {
    let cp = u32::from(c);
    c.is_control()
        || c == '\u{2028}'
        || c == '\u{2029}'
        || FORMAT_CHARS.iter().any(|&(lo, hi)| (lo..=hi).contains(&cp))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(hash: TokenHash) -> String {
        hash.0.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha256_matches_the_known_answers() {
        assert_eq!(
            hex(hash_presented("abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(hash_presented("")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn a_hash_hides_its_bytes_in_debug() {
        assert_eq!(
            format!("{:?}", hash_presented("chra_secret")),
            "TokenHash(…)"
        );
    }

    #[test]
    fn a_token_is_the_prefix_and_43_base64url_characters() {
        let token = Token::generate();
        let rest = token.as_str().strip_prefix("chra_").expect("the prefix");
        assert_eq!(rest.len(), 43);
        assert!(
            rest.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, rest)
            .unwrap();
        assert_eq!(bytes.len(), 32);
    }

    #[test]
    fn each_token_is_new() {
        assert_ne!(Token::generate().as_str(), Token::generate().as_str());
    }

    #[test]
    fn the_hash_covers_the_whole_token() {
        let token = Token::generate();
        assert!(token.hash() == hash_presented(token.as_str()));
        assert!(token.hash() != hash_presented(&token.as_str()["chra_".len()..]));
    }

    #[test]
    fn debug_and_display_never_show_a_token() {
        let token = Token::generate();
        let secret = &token.as_str()["chra_".len()..];
        assert_eq!(format!("{token:?}"), "chra_…");
        assert_eq!(format!("{token}"), "chra_…");
        assert_eq!(format!("{:?}", token.hash()), "TokenHash(…)");
        for shown in [format!("{token:?}"), format!("{token}")] {
            assert!(!shown.contains(secret), "{shown}");
        }
    }

    #[test]
    fn a_name_is_trimmed_and_holds_1_to_64_characters() {
        assert_eq!(Name::parse("  Claude  ").unwrap().as_str(), "Claude");
        assert_eq!(Name::parse("Claude\n").unwrap().as_str(), "Claude");
        assert_eq!(Name::parse("").unwrap_err(), NameError::Empty);
        assert_eq!(Name::parse(" \t ").unwrap_err(), NameError::Empty);
        assert!(
            Name::parse(&"é".repeat(64)).is_ok(),
            "64 characters, 128 bytes"
        );
        assert_eq!(
            Name::parse(&"a".repeat(65)).unwrap_err(),
            NameError::TooLong
        );
        assert!(Name::parse("クロード 2").is_ok());
    }

    #[test]
    fn control_characters_and_separators_are_refused() {
        for c in [
            '\u{0}', '\u{7}', '\t', '\u{1b}', '\u{7f}', '\u{85}', '\u{9f}', '\u{2028}', '\u{2029}',
        ] {
            assert_eq!(
                Name::parse(&format!("a{c}b")).unwrap_err(),
                NameError::RefusedCharacter,
                "U+{:04X}",
                u32::from(c)
            );
        }
    }

    #[test]
    fn every_format_character_is_refused() {
        let mut count = 0;
        for &(lo, hi) in FORMAT_CHARS {
            for cp in lo..=hi {
                let c = char::from_u32(cp).unwrap();
                assert_eq!(
                    Name::parse(&format!("a{c}b")).unwrap_err(),
                    NameError::RefusedCharacter,
                    "U+{cp:04X}"
                );
                count += 1;
            }
        }
        assert_eq!(count, 170, "Unicode 16.0 has 170 format characters");
    }

    #[test]
    fn characters_beside_the_format_ranges_are_accepted() {
        for c in ['\u{00AC}', '\u{00AE}', '\u{2010}', '\u{2030}', '\u{FEFC}'] {
            assert!(
                Name::parse(&format!("a{c}b")).is_ok(),
                "U+{:04X}",
                u32::from(c)
            );
        }
    }

    #[test]
    fn a_name_hides_its_text_in_debug() {
        let name = Name::parse("Secret Helper").unwrap();
        assert_eq!(format!("{name:?}"), "Name(…)");
    }

    #[test]
    fn name_errors_never_hold_the_name() {
        let long = "x".repeat(65);
        for (raw, shown) in [
            ("", "the name is empty"),
            (long.as_str(), "the name is over 64 characters"),
            (
                "bad\u{202E}name",
                "the name holds a control or format character, or a line or paragraph separator",
            ),
        ] {
            assert_eq!(Name::parse(raw).unwrap_err().to_string(), shown);
        }
    }
}
