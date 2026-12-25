//! Entries whose bytes no build of today writes, signed with the right key.

use myko_entry::{Delivery, Entry, Keypair, Placed, Signer as _, Unverified};

use crate::Outcome;

fn be(bytes: &[u8], at: usize) -> Outcome<(usize, usize)> {
    let len: [u8; 8] = bytes
        .get(at..at.saturating_add(8))
        .ok_or("short")?
        .try_into()?;
    let start = at.saturating_add(8);
    Ok((
        start,
        start.saturating_add(usize::try_from(u64::from_be_bytes(len))?),
    ))
}

fn field(out: &mut Vec<u8>, bytes: &[u8]) -> Outcome {
    out.extend_from_slice(&u64::try_from(bytes.len())?.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

/// What somebody does to the bytes of a content before they sign it.
pub type Rewrite = fn(&mut Vec<u8>);

/// The delivery of `entry` after an attacker who holds the writer's key
/// edits its header and its content, hashes the content again and signs the
/// header again.
pub fn tamper(
    entry: &Entry,
    key: &Keypair,
    header: impl FnOnce(&mut Vec<u8>),
    content: impl FnOnce(&mut Vec<u8>),
) -> Outcome<Vec<u8>> {
    let bytes = Delivery::Full(entry.clone()).encode();
    let (_, kind_end) = be(&bytes, 0)?;
    let header_at = kind_end.saturating_add(1);
    let (header_start, header_end) = be(&bytes, header_at)?;
    let (_, signature_end) = be(&bytes, header_end)?;
    let (salt_start, salt_end) = be(&bytes, signature_end)?;
    let (content_start, content_end) = be(&bytes, salt_end)?;
    let salt = bytes.get(salt_start..salt_end).ok_or("short")?;
    let mut new_content = bytes
        .get(content_start..content_end)
        .ok_or("short")?
        .to_vec();
    let hash = |content: &[u8]| {
        let mut hasher = blake3::Hasher::new();
        hasher
            .update(b"myko/content/1\n")
            .update(salt)
            .update(content);
        format!("blake3:{}", hasher.finalize().to_hex())
    };
    let old_hash = hash(&new_content);
    content(&mut new_content);
    let new_hash = hash(&new_content);
    let mut new_header = bytes.get(header_start..header_end).ok_or("short")?.to_vec();
    header(&mut new_header);
    let at = new_header
        .windows(old_hash.len())
        .position(|window| window == old_hash.as_bytes())
        .ok_or("the header does not hold the content hash")?;
    new_header.splice(at..at.saturating_add(old_hash.len()), new_hash.bytes());

    let mut out = bytes.get(..header_at).ok_or("short")?.to_vec();
    field(&mut out, &new_header)?;
    field(&mut out, key.sign(&new_header).to_string().as_bytes())?;
    field(&mut out, salt)?;
    field(&mut out, &new_content)?;
    Ok(out)
}

/// Makes content one of a form that a later build may read: its first id is of
/// an algorithm that this one does not know.
pub fn renew(content: &mut Vec<u8>) {
    replace(content, *b"blake4:");
}

/// Makes content garbage to every build: its first id names no algorithm.
pub fn garble(content: &mut Vec<u8>) {
    replace(content, *b"BLAKE3:");
}

fn replace(content: &mut Vec<u8>, with: [u8; 7]) {
    let at = content
        .windows(with.len())
        .position(|window| window == b"blake3:");
    if let Some(at) = at {
        content.splice(at..at.saturating_add(with.len()), with);
    }
}

/// `entry` with its content edited, hashed and signed again with `key`, as a
/// node of another build hands it over.
pub fn edited(entry: &Entry, key: &Keypair, content: Rewrite) -> Outcome<Entry> {
    let bytes = tamper(entry, key, |_| {}, content)?;
    let verified = Unverified::decode(&bytes)?
        .verify(&key.public())
        .map_err(|unsound| format!("{unsound:?}"))?;
    match verified.placed() {
        Placed::Durable(durable) => match durable.delivery() {
            Delivery::Full(entry) => Ok(entry.clone()),
            Delivery::Withheld(_) => Err("a whole entry".into()),
        },
        Placed::Transient(_) => Err("a durable entry".into()),
    }
}
