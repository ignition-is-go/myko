//! When each peer was last connected.

use std::collections::BTreeMap;

use myko_entry::{PublicKey, Root, Signer, WallTime};
use myko_journal::{Journal, JournalError, Note};

use super::{Node, walk::keep};

/// What starts the key of such a note. Every note of a walk starts with a
/// root, and those of a voter with a zero. No root reads like this.
const SEEN: &[u8] = b"seen\0";

type Seen = BTreeMap<PublicKey, WallTime>;

/// Takes what this file noted out of the notes of a journal, and leaves the
/// others.
pub(super) fn take_from(notes: &mut Vec<Note>) -> Result<Seen, JournalError> {
    let damaged = || JournalError("the note of a peer is damaged".into());
    let mut seen = Seen::new();
    for note in notes.extract_if(.., |note| note.name.starts_with(SEEN)) {
        let peer = note.name.strip_prefix(SEEN).ok_or_else(damaged)?;
        let peer = std::str::from_utf8(peer).map_err(|_| damaged())?;
        let peer = PublicKey::parse(peer).map_err(|_| damaged())?;
        let at = <[u8; 8]>::try_from(note.value).map_err(|_| damaged())?;
        seen.insert(peer, WallTime(u64::from_be_bytes(at)));
    }
    Ok(seen)
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Notes that these peers are connected now. The connection must have
    /// proved their keys.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails.
    pub fn saw(&mut self, peers: impl IntoIterator<Item = PublicKey>) -> Result<(), JournalError> {
        let now = self.env.clock.now();
        let peers: Seen = peers.into_iter().map(|peer| (peer, now)).collect();
        if peers.is_empty() {
            return Ok(());
        }
        let notes = peers
            .iter()
            .map(|(peer, at)| {
                let mut key = SEEN.to_vec();
                key.extend(peer.to_string().into_bytes());
                keep(key, at.0.to_be_bytes().to_vec())
            })
            .collect();
        self.note(notes, |node| node.seen.extend(peers))
    }

    /// Whether the node with `key` may read nothing under `root` any more: a
    /// statement that let it was removed or is past its end, and no other
    /// does. One that nothing ever named was not withdrawn.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn is_withdrawn(&self, root: &Root, key: &PublicKey) -> Result<bool, JournalError> {
        Ok(self.readable(root, key)?.is_empty() && self.engine.lapsed_for(root, key))
    }

    /// When each peer was last connected, by this node's clock. What a peer
    /// last wrote is in [`Node::holders`].
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn last_seen(&self) -> Result<&BTreeMap<PublicKey, WallTime>, JournalError> {
        self.running()?;
        Ok(&self.seen)
    }
}
