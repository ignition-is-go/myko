//! One tagged hash function for the whole signed format.

use std::fmt;

use crate::bytes::{Malformed, hex, unhex};

/// A BLAKE3 hash, written as `blake3:` and 64 hexadecimal digits.
///
/// The text names the function, so a second one has a place to go.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest([u8; 32]);

const TAG: &str = "blake3:";

impl Digest {
    /// Hashes `bytes` under a domain, so a hash made for one purpose is never
    /// a valid hash for another.
    pub(crate) fn of(domain: &str, bytes: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(domain.as_bytes());
        hasher.update(b"\n");
        hasher.update(bytes);
        Self(*hasher.finalize().as_bytes())
    }

    pub(crate) fn parse(text: &str) -> Result<Self, Malformed> {
        text.strip_prefix(TAG)
            .and_then(unhex)
            .map(Self)
            .ok_or_else(|| Malformed::UnknownAlgorithm(text.to_owned()))
    }

    pub(crate) fn of_bytes(bytes: &[u8]) -> Result<Self, Malformed> {
        bytes
            .try_into()
            .map(Self)
            .map_err(|_| Malformed::Invalid("a hash is 32 bytes"))
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{TAG}{}", hex(&self.0))
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn the_domain_separates_equal_bytes() {
        assert_ne!(Digest::of("a/1", b"x"), Digest::of("b/1", b"x"));
        assert_eq!(Digest::of("a/1", b"x"), Digest::of("a/1", b"x"));
    }

    #[test]
    fn the_text_names_the_function_and_reads_back() {
        let digest = Digest::of("a/1", b"x");
        let text = digest.to_string();
        assert!(text.starts_with("blake3:"));
        assert_eq!(Digest::parse(&text), Ok(digest));
        assert!(Digest::parse(&text.replace("blake3", "sha256")).is_err());
    }
}
