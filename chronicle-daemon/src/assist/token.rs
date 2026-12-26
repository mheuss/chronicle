#![cfg_attr(not(test), expect(dead_code, reason = "no caller yet"))]
//! SHA-256 hashes of assistant tokens.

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
}
