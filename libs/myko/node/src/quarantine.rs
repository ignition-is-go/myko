//! How much a node keeps of entries that nothing accepted has a use for yet.
//!
//! An entry waits in quarantine until something accepted names its signer and
//! the entry before it is held. Any key can sign one, so the owner of a node
//! says how much of them it keeps. An entry there is no room for is not kept
//! at all: the node is as if it had never been sent, so nothing it answers
//! of any other entry changes, and the entry is judged as new when it is sent
//! again.
//!
//! What is kept is never given up for something newer. So nobody can push an
//! entry out, and anybody with enough keys can fill what strangers share.

use std::collections::BTreeMap;

use myko_entry::{EntryId, PublicKey};

/// An amount of entries. Bytes are counted as the entries are sent, and a
/// node uses more memory than that for each. So both are bounded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Room {
    pub entries: u64,
    pub bytes: u64,
}

impl Room {
    const fn one(bytes: u64) -> Self {
        Self { entries: 1, bytes }
    }

    const fn is_empty(self) -> bool {
        self.entries == 0
    }

    const fn plus(self, other: Self) -> Self {
        Self {
            entries: self.entries.saturating_add(other.entries),
            bytes: self.bytes.saturating_add(other.bytes),
        }
    }

    const fn less(self, other: Self) -> Self {
        Self {
            entries: self.entries.saturating_sub(other.entries),
            bytes: self.bytes.saturating_sub(other.bytes),
        }
    }

    const fn fits(self, within: Self) -> bool {
        self.entries <= within.entries && self.bytes <= within.bytes
    }
}

/// The limits the owner of a node sets on what waits there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuarantineLimit {
    /// The share of one signing key, under all roots together. It holds for
    /// a signer that is named as well, whose entries wait while the entry
    /// before them is missing.
    pub each: Room,
    /// What all signers share that nothing accepted names under the root
    /// they wrote to.
    pub strangers: Room,
}

/// What one signing key has in quarantine, and what was not kept of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SignerUse {
    pub waiting: Room,
    /// Counted for each time an entry was sent, since the node opened.
    pub refused: Room,
}

/// What waits in a node's quarantine, and what it had no room for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Quarantine {
    limit: Option<QuarantineLimit>,
    waiting: BTreeMap<EntryId, Waiting>,
    strangers: Room,
    signers: BTreeMap<PublicKey, SignerUse>,
    /// How many of `signers` have nothing waiting.
    idle: u64,
    unlisted: Room,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Waiting {
    key: PublicKey,
    /// Whether it counts toward what strangers share.
    stranger: bool,
    bytes: u64,
}

impl Quarantine {
    pub(crate) fn new(limit: Option<QuarantineLimit>) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// The limit this node was opened with. `None` keeps everything.
    #[must_use]
    pub const fn limit(&self) -> Option<QuarantineLimit> {
        self.limit
    }

    /// What strangers have waiting, of what they share.
    #[must_use]
    pub const fn strangers(&self) -> Room {
        self.strangers
    }

    /// Each signing key that has something waiting, and those of which
    /// something was not kept. No more of the latter are listed than
    /// strangers may have entries, since a stranger can make keys without
    /// end. The rest are in [`Quarantine::unlisted`].
    #[must_use]
    pub const fn signers(&self) -> &BTreeMap<PublicKey, SignerUse> {
        &self.signers
    }

    /// What was not kept of signers that are not listed.
    #[must_use]
    pub const fn unlisted(&self) -> Room {
        self.unlisted
    }

    /// Everything that was not kept since the node opened, counted for each
    /// time it was sent.
    #[must_use]
    pub fn refused(&self) -> Room {
        self.signers
            .values()
            .fold(self.unlisted, |sum, signer| sum.plus(signer.refused))
    }

    /// Whether there is room for an entry of `key`, or for its content when
    /// its header waits already.
    pub(crate) fn has_room(
        &self,
        id: &EntryId,
        key: &PublicKey,
        stranger: bool,
        bytes: u64,
    ) -> bool {
        let Some(limit) = self.limit else {
            return true;
        };
        let held = self.waiting.get(id);
        let was = held.map_or_else(Room::default, |held| Room::one(held.bytes));
        let own = self
            .signers
            .get(key)
            .map_or_else(Room::default, |signer| signer.waiting);
        let shared = if held.is_some_and(|held| held.stranger) {
            self.strangers.less(was)
        } else {
            self.strangers
        };
        let new = Room::one(bytes);
        own.less(was).plus(new).fits(limit.each)
            && (!stranger || shared.plus(new).fits(limit.strangers))
    }

    /// Counts an entry that is kept and waits.
    pub(crate) fn enter(&mut self, id: EntryId, key: PublicKey, stranger: bool, bytes: u64) {
        self.leave(&id);
        self.waiting.insert(
            id,
            Waiting {
                key,
                stranger,
                bytes,
            },
        );
        if stranger {
            self.strangers = self.strangers.plus(Room::one(bytes));
        }
        let known = self.signers.contains_key(&key);
        let signer = self.signers.entry(key).or_default();
        if known && signer.waiting.is_empty() {
            self.idle = self.idle.saturating_sub(1);
        }
        signer.waiting = signer.waiting.plus(Room::one(bytes));
    }

    /// Counts an entry no longer, when it is in its chain or is replaced.
    pub(crate) fn leave(&mut self, id: &EntryId) {
        let Some(left) = self.waiting.remove(id) else {
            return;
        };
        let room = Room::one(left.bytes);
        if left.stranger {
            self.strangers = self.strangers.less(room);
        }
        let Some(signer) = self.signers.get_mut(&left.key) else {
            return;
        };
        signer.waiting = signer.waiting.less(room);
        if signer.waiting.is_empty() {
            let refused = signer.refused;
            self.signers.remove(&left.key);
            self.note(left.key, refused);
        }
    }

    /// Notes an entry of `key` that is not kept.
    pub(crate) fn refuse(&mut self, key: PublicKey, bytes: u64) {
        self.note(key, Room::one(bytes));
    }

    fn note(&mut self, key: PublicKey, refused: Room) {
        if refused.is_empty() {
            return;
        }
        if let Some(signer) = self.signers.get_mut(&key) {
            signer.refused = signer.refused.plus(refused);
        } else if self
            .limit
            .is_none_or(|limit| self.idle < limit.strangers.entries)
        {
            self.idle = self.idle.saturating_add(1);
            self.signers.insert(
                key,
                SignerUse {
                    waiting: Room::default(),
                    refused,
                },
            );
        } else {
            self.unlisted = self.unlisted.plus(refused);
        }
    }
}
