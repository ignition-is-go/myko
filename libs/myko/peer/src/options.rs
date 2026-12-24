//! What an operator can set. Nothing here is a constant of the protocol.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::PublicKey;

/// Whom a node lets in when they dial it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Admit {
    /// Anyone that proves a key. What each may read is decided by the
    /// statements the node holds, and whoever may read nothing is told
    /// nothing of any root.
    #[default]
    Anyone,
    /// These keys, and the peers the node was told to connect to. Any other
    /// is not even told this node's key.
    Only(BTreeSet<PublicKey>),
}

/// How many asks and messages of one kind one peer may send.
///
/// `count` at once, and `count` in each `every_ms` from then on. An ask past that is
/// answered with [`crate::Outcome::Later`], and a message past it is dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    pub count: u32,
    /// 0 is no limit.
    pub every_ms: u64,
}

impl Limit {
    pub const NONE: Self = Self {
        count: 0,
        every_ms: 0,
    };
}

/// Limits and times. A time of 0 turns that limit off. A time is in
/// milliseconds and a size in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub admit: Admit,
    /// The longest first frame, from a peer that has proved nothing.
    pub hello_bytes: usize,
    /// How long a peer has to prove its key.
    pub hello_ms: u64,
    /// The longest frame from a peer that is named here or may read a root.
    pub frame_bytes: usize,
    /// The longest frame from any other peer that proved a key.
    pub guest_bytes: usize,
    /// The bytes of entries in one reply, whether this node gives it or asks
    /// for it. The smaller of what the two nodes say holds. A single entry
    /// that is longer goes alone.
    pub reply_bytes: usize,
    /// How many asks one peer may have open here, and this node there.
    pub asks: usize,
    /// How many bytes of messages that want no answer may wait for one peer.
    pub tell_bytes: usize,
    /// The limit of a kind for each peer. A kind that is not in here has the
    /// one it was given with [`crate::Hub::on`]. Walks and news have none
    /// until one is set here.
    pub limits: BTreeMap<String, Limit>,
    /// How many connections may be open that a stranger opened and that
    /// proved nothing yet. One more takes the place of the oldest. An
    /// endpoint of a peer that is named has a place of its own besides.
    pub strangers: usize,
    /// How many peers may be connected that are not named here and may read
    /// nothing here.
    pub guests: usize,
    /// How long a peer has to answer. One that does not is cut off.
    pub answer_ms: u64,
    /// How often a node walks every root again though no news came. News is
    /// not lost while a connection lives, so this is a second line.
    pub refresh_ms: u64,
    /// At each tick, for how many pairs of a peer and a root it is looked up
    /// whether a right began or ended by the clock. 0 is all of them. What a
    /// peer asks is judged when it asks, whatever this says.
    pub rights: usize,
    /// How often it is noted that a peer is still connected.
    pub seen_ms: u64,
    /// After this many walks in a row that brought nothing, news of the same
    /// root from the same peer waits.
    pub lull_after: u32,
    /// The longest such wait.
    pub lull_ms: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            admit: Admit::Anyone,
            hello_bytes: 1024,
            hello_ms: 10_000,
            frame_bytes: 8 * 1024 * 1024,
            guest_bytes: 64 * 1024,
            reply_bytes: 256 * 1024,
            asks: 8,
            tell_bytes: 1024 * 1024,
            limits: BTreeMap::new(),
            strangers: 1024,
            guests: 64,
            answer_ms: 30_000,
            refresh_ms: 60_000,
            rights: 1000,
            seen_ms: 60_000,
            lull_after: 8,
            lull_ms: 1000,
        }
    }
}
