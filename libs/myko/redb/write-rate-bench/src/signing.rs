//! A signed, hash-chained entry, in the simplest form that carries what a
//! signed log needs: a format version, algorithm names, the writer's key, a
//! counter per chain, the hash of the previous entry, and a salted hash of the
//! content. The signature covers the header, so a header can be checked
//! without its content.
//!
//! Layout of an entry:
//!
//! ```text
//! header (107 bytes)  format u8 | signature algorithm u8 | hash algorithm u8
//!                     | writer key [32] | sequence u64 LE | previous [32]
//!                     | content hash [32]
//! signature [64]      Ed25519 over the header (absent in a grouped chain)
//! salt [16]
//! content
//! ```
//!
//! The content hash is BLAKE3 of salt then content. An entry's own hash is
//! BLAKE3 of header then signature, and the next entry names it as previous.

use ed25519_dalek::{Signature, Signer as _, SigningKey, Verifier as _, VerifyingKey};

pub const FORMAT: u8 = 1;
pub const ED25519: u8 = 1;
pub const BLAKE3: u8 = 1;
pub const HEADER: usize = 3 + 32 + 8 + 32 + 32;
pub const SIGNATURE: usize = 64;
pub const SALT: usize = 16;

pub type Hash = [u8; 32];

/// One writer's chain: its key, the next counter and the last entry's hash.
pub struct Chain {
    key: SigningKey,
    salt_key: Hash,
    pub sequence: u64,
    pub previous: Hash,
}

impl Chain {
    pub fn new(seed: u64) -> Self {
        let secret = *blake3::hash(&seed.to_le_bytes()).as_bytes();
        Self {
            key: SigningKey::from_bytes(&secret),
            salt_key: *blake3::hash(&secret).as_bytes(),
            sequence: 0,
            previous: [0; 32],
        }
    }

    pub fn verifying_key(&self) -> VerifyingKey {
        self.key.verifying_key()
    }

    fn header(&mut self, content: &[u8], out: &mut Vec<u8>) {
        self.sequence += 1;
        // A keyed hash of the counter stands in for random salt. It is as
        // costly as drawing 16 random bytes and keeps runs repeatable.
        let salt = blake3::keyed_hash(&self.salt_key, &self.sequence.to_le_bytes());
        let salt = &salt.as_bytes()[..SALT];
        let mut hasher = blake3::Hasher::new();
        hasher.update(salt);
        hasher.update(content);
        out.extend_from_slice(&[FORMAT, ED25519, BLAKE3]);
        out.extend_from_slice(self.key.verifying_key().as_bytes());
        out.extend_from_slice(&self.sequence.to_le_bytes());
        out.extend_from_slice(&self.previous);
        out.extend_from_slice(hasher.finalize().as_bytes());
        debug_assert_eq!(out.len(), HEADER);
        // Salt and content are appended by the caller after the signature.
        out.extend_from_slice(salt);
    }

    /// Hashes, signs and links `content` as the next entry of this chain.
    pub fn sign(&mut self, content: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + SIGNATURE + SALT + content.len());
        self.header(content, &mut out);
        let salt: [u8; SALT] = out[HEADER..].try_into().expect("salt");
        out.truncate(HEADER);
        let signature = self.key.sign(&out[..HEADER]).to_bytes();
        out.extend_from_slice(&signature);
        self.previous = *blake3::hash(&out).as_bytes();
        out.extend_from_slice(&salt);
        out.extend_from_slice(content);
        out
    }

    /// Hashes and links `content` with no signature, for a chain whose commits
    /// are signed as a whole by [`Chain::sign_head`].
    pub fn link(&mut self, content: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + SALT + content.len());
        self.header(content, &mut out);
        self.previous = *blake3::hash(&out[..HEADER]).as_bytes();
        out.extend_from_slice(content);
        out
    }

    /// Signs the hash of the newest entry, which covers the chain up to it.
    pub fn sign_head(&self) -> [u8; SIGNATURE] {
        self.key.sign(&self.previous).to_bytes()
    }
}

/// What a receiver checks in one signed entry, apart from the signature.
pub struct Parsed<'a> {
    pub key: VerifyingKey,
    pub sequence: u64,
    pub previous: Hash,
    pub header: &'a [u8],
    pub signature: Signature,
    pub hash: Hash,
}

pub type CheckError = &'static str;

/// Parses an entry and checks its algorithms and content hash. Leaves the
/// signature and the link to the previous entry to the caller.
pub fn parse(entry: &[u8], signed: bool) -> Result<Parsed<'_>, CheckError> {
    let signature_len = if signed { SIGNATURE } else { 0 };
    let body = HEADER + signature_len;
    if entry.len() < body + SALT {
        return Err("entry is too short");
    }
    let header = &entry[..HEADER];
    if header[..3] != [FORMAT, ED25519, BLAKE3] {
        return Err("unknown format or algorithm");
    }
    let key = VerifyingKey::from_bytes(header[3..35].try_into().expect("key"))
        .map_err(|_| "bad writer key")?;
    let sequence = u64::from_le_bytes(header[35..43].try_into().expect("sequence"));
    let previous: Hash = header[43..75].try_into().expect("previous");
    let mut hasher = blake3::Hasher::new();
    hasher.update(&entry[body..]);
    if hasher.finalize().as_bytes() != &header[75..107] {
        return Err("content does not match its hash");
    }
    let signature = if signed {
        Signature::from_bytes(entry[HEADER..body].try_into().expect("signature"))
    } else {
        Signature::from_bytes(&[0; SIGNATURE])
    };
    Ok(Parsed {
        key,
        sequence,
        previous,
        header,
        signature,
        hash: *blake3::hash(&entry[..body]).as_bytes(),
    })
}

/// The ends of a run of one chain, so runs checked apart can be stitched.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Span {
    pub first_sequence: u64,
    pub first_previous: Hash,
    pub last_sequence: u64,
    pub last_hash: Hash,
}

/// Checks a run of consecutive entries of one chain written by `key`: every
/// content hash, every link, every signature, one at a time or as one batch.
pub fn check_run(entries: &[&[u8]], key: &VerifyingKey, batch: bool) -> Result<Span, CheckError> {
    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        let entry = parse(entry, true)?;
        if entry.key != *key {
            return Err("entry is from another writer");
        }
        if let Some(before) = parsed.last() {
            let before: &Parsed = before;
            if entry.sequence != before.sequence + 1 || entry.previous != before.hash {
                return Err("entry does not continue its chain");
            }
        }
        if !batch {
            key.verify(entry.header, &entry.signature)
                .map_err(|_| "bad signature")?;
        }
        parsed.push(entry);
    }
    if batch {
        let messages: Vec<&[u8]> = parsed.iter().map(|entry| entry.header).collect();
        let signatures: Vec<Signature> = parsed.iter().map(|entry| entry.signature).collect();
        let keys = vec![*key; parsed.len()];
        ed25519_dalek::verify_batch(&messages, &signatures, &keys)
            .map_err(|_| "bad signature in batch")?;
    }
    let (first, last) = (parsed.first().ok_or("empty run")?, parsed.last().expect("one"));
    Ok(Span {
        first_sequence: first.sequence,
        first_previous: first.previous,
        last_sequence: last.sequence,
        last_hash: last.hash,
    })
}

/// Joins spans of one chain in order, checking every seam.
pub fn stitch(spans: &[Span]) -> Result<(), CheckError> {
    let mut expected = (1, [0; 32]);
    for span in spans {
        if (span.first_sequence, span.first_previous) != expected {
            return Err("runs do not join");
        }
        expected = (span.last_sequence + 1, span.last_hash);
    }
    Ok(())
}
