//! Keys and signatures. Each names its algorithm.

use std::fmt;

use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};

use crate::bytes::{Malformed, hex, unhex};

/// A public key. Its text is the algorithm tag, a colon and the key bytes in
/// lowercase hexadecimal.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PublicKey {
    Ed25519([u8; 32]),
}

/// A signature, tagged with the algorithm that made it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Signature {
    Ed25519([u8; 64]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the signature does not match the key and the bytes")]
pub struct BadSignature;

const ED25519: &str = "ed25519:";

impl PublicKey {
    /// # Errors
    ///
    /// Refuses an unknown algorithm tag, and key bytes that are not lowercase
    /// hexadecimal of the algorithm's length.
    pub fn parse(text: &str) -> Result<Self, Malformed> {
        text.strip_prefix(ED25519)
            .and_then(unhex)
            .map(Self::Ed25519)
            .ok_or_else(|| Malformed::UnknownAlgorithm(text.to_owned()))
    }

    /// # Errors
    ///
    /// Refuses a signature of another algorithm, a key that is not a valid or
    /// is a weak curve point, and a signature that does not match.
    pub fn verify(&self, message: &[u8], signature: &Signature) -> Result<(), BadSignature> {
        match (self, signature) {
            (Self::Ed25519(key), Signature::Ed25519(signature)) => {
                let key = VerifyingKey::from_bytes(key).map_err(|_| BadSignature)?;
                // NOTE(ts): a weak key verifies some signatures for any
                // message, so it can never stand for a writer.
                if key.is_weak() {
                    return Err(BadSignature);
                }
                key.verify_strict(message, &ed25519_dalek::Signature::from_bytes(signature))
                    .map_err(|_| BadSignature)
            }
        }
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ed25519(bytes) => write!(formatter, "{ED25519}{}", hex(bytes)),
        }
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl Signature {
    /// # Errors
    ///
    /// Refuses an unknown algorithm tag, and bytes that are not lowercase
    /// hexadecimal of the algorithm's length.
    pub fn parse(text: &str) -> Result<Self, Malformed> {
        text.strip_prefix(ED25519)
            .and_then(unhex)
            .map(Self::Ed25519)
            .ok_or_else(|| Malformed::UnknownAlgorithm(text.to_owned()))
    }
}

impl fmt::Display for Signature {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ed25519(bytes) => write!(formatter, "{ED25519}{}", hex(bytes)),
        }
    }
}

impl fmt::Debug for Signature {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

/// Something that signs with one key.
///
/// A key that signs outside the process, or only asynchronously, does not fit
/// this trait. Such a caller takes [`crate::Unsigned::signing_bytes`], signs
/// them its own way and hands the signature to [`crate::Unsigned::signed`],
/// which checks it.
pub trait Signer {
    fn public(&self) -> PublicKey;
    fn sign(&self, message: &[u8]) -> Signature;
}

/// An Ed25519 key held in memory.
pub struct Keypair(SigningKey);

impl Keypair {
    /// The caller supplies the secret bytes, so this crate links no source of
    /// randomness and builds the same for a browser.
    #[must_use]
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self(SigningKey::from_bytes(seed))
    }

    /// The secret bytes that this was made from. Whoever holds them signs as
    /// this key, so they go only to a transport that is to be reached under
    /// the same key.
    #[must_use]
    pub fn seed(&self) -> [u8; 32] {
        self.0.to_bytes()
    }
}

impl Signer for Keypair {
    fn public(&self) -> PublicKey {
        PublicKey::Ed25519(self.0.verifying_key().to_bytes())
    }

    fn sign(&self, message: &[u8]) -> Signature {
        Signature::Ed25519(self.0.sign(message).to_bytes())
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_matches_only_its_key_and_its_bytes() {
        let (signer, other) = (Keypair::from_seed(&[1; 32]), Keypair::from_seed(&[2; 32]));
        let signature = signer.sign(b"message");
        assert_eq!(signer.public().verify(b"message", &signature), Ok(()));
        assert_eq!(
            signer.public().verify(b"another", &signature),
            Err(BadSignature)
        );
        assert_eq!(
            other.public().verify(b"message", &signature),
            Err(BadSignature)
        );
    }

    #[test]
    fn a_weak_key_is_refused() {
        // NOTE(ts): the identity point as the key, R the identity and S zero.
        // [S]B - [k]A is the identity for every message, so a lenient check
        // accepts it.
        let mut identity = [0; 32];
        identity[0] = 1;
        let mut zero_signature = [0; 64];
        zero_signature[0] = 1;
        let weak = PublicKey::Ed25519(identity);
        let signature = Signature::Ed25519(zero_signature);
        for message in [b"message".as_slice(), b"another"] {
            assert_eq!(weak.verify(message, &signature), Err(BadSignature));
        }
    }

    #[test]
    fn key_text_is_72_characters_and_reads_back() -> Result<(), Malformed> {
        let key = Keypair::from_seed(&[1; 32]).public();
        let text = key.to_string();
        assert_eq!(text.len(), 72);
        assert_eq!(PublicKey::parse(&text)?, key);
        assert!(PublicKey::parse(&text.to_uppercase()).is_err());
        assert!(PublicKey::parse(&text.replace("ed25519", "p256")).is_err());
        Ok(())
    }
}
