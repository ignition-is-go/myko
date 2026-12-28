//! What an operator can set. Nothing here is a constant of the protocol.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::PublicKey;
use myko_node::Limits;

use crate::{channel::Channel, hub::kind};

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
///
/// 0 in either of them is no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    pub count: u32,
    pub every_ms: u64,
}

impl Limit {
    pub const NONE: Self = Self {
        count: 0,
        every_ms: 0,
    };
}

/// How the time of the thread that owns the node is shared, when more than
/// one class of connections wants it. A class with nothing to do gives its
/// share to the others.
///
/// 4 and 1 give one class four times the time of the other. A share of 0 is
/// without limit: that class goes before every other for as long as it has
/// something to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shares {
    /// Peers that are named or may read something, and the endpoints they
    /// are known to come from.
    pub named: u32,
    /// Connections from anywhere else that proved no key yet.
    pub proving: u32,
    /// Peers that proved a key, are not named and may read nothing.
    pub guests: u32,
}

impl Default for Shares {
    fn default() -> Self {
        Self {
            named: 8,
            proving: 4,
            guests: 1,
        }
    }
}

/// Limits and times. A time is in milliseconds and a size in bytes. 0 is no
/// limit in every one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub admit: Admit,
    /// Whether a named peer is let in when the statements let it read nothing
    /// any more. It is given nothing of any root, and it is not asked about a
    /// root that it may read no more. A program that tells its peers what
    /// they may read sets this, so that it can tell a peer that this is
    /// nothing now.
    pub lets_withdrawn_in: bool,
    /// The longest first frame, from a peer that has proved nothing.
    pub hello_bytes: usize,
    /// How long a peer has to prove its key.
    pub hello_ms: u64,
    /// The longest frame from a peer that is named here or may read a root.
    pub frame_bytes: usize,
    /// The longest frame from any other peer that proved a key, and the
    /// longest message.
    pub guest_bytes: usize,
    /// The longest ask, answer or message from a peer that is named here or
    /// may read a root. One that is longer than a frame comes in parts, one
    /// after another on each channel, and what is held or announced of those
    /// on all channels together is no more than this.
    pub whole_bytes: usize,
    /// How many bytes for one peer and channel the driver has at a time,
    /// besides the frame it writes. The rest waits here, where the kinds take
    /// turns. A message that is longer than this goes in parts, so that a
    /// short one of another kind can go in between.
    pub ahead_bytes: usize,
    /// The longest answer of a walk that goes on [`Channel::Walk`]. A longer
    /// one goes on [`Channel::Bulk`], so that it holds up no short one.
    pub short_bytes: usize,
    /// The channel of a kind that is not to have the one it has by itself.
    /// Both ends should have the same here. A message is taken on whichever
    /// channel it comes.
    pub channels: BTreeMap<String, Channel>,
    /// The bytes of entries in one reply, whether this node gives it or asks
    /// for it. The smaller of what the two nodes say holds. A single entry
    /// that is longer goes alone. A source that goes on by itself holds one
    /// reply past `ahead_bytes`, and the peer holds what its window takes.
    pub reply_bytes: usize,
    /// The longest reply of a run, for a peer whose disk is slow. Each reply is
    /// stored for itself, and a disk takes about as long for a long one as for
    /// a short one. So this node wishes for replies that are longer the longer
    /// its disk takes: one more `reply_bytes` for each `slow_ms`. A source gives
    /// one only when the line has room for two, see `run_wait_ms`. When it has
    /// none for two of `reply_bytes`, it gives half of that.
    pub run_bytes: usize,
    pub slow_ms: u64,
    /// How much longer the line may take there and back with the replies of
    /// runs on it than with one of them. A source that sees it take longer has
    /// less on its way, so that a slow line has no long queue in which all else
    /// would wait. Of a driver that does not say it with [`crate::Hub::line`],
    /// it is the time until the peer took a reply.
    pub run_wait_ms: u64,
    /// How many asks of each kind one peer may have open here, and this node
    /// there. The kinds take no places from each other.
    pub asks: usize,
    /// How many bytes of messages that want no answer may wait for one peer
    /// on one channel.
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
    /// nothing here. One more takes the place of the one that was of no use
    /// for longest, unless all are being answered.
    pub guests: usize,
    /// How many of these may come from one endpoint.
    pub guests_each: usize,
    /// How much of an ask of a walk is worked on in one turn of its connection,
    /// counted in things that are looked at: a part, an id or an entry that it
    /// names, or an entry that it is answered with. A kibibyte that is hashed or
    /// copied is one too. All else gets its turn before the ask goes on, so this
    /// says for how long an ask keeps the node from anything else, however long
    /// it is. A thousand take half a millisecond to a whole one.
    ///
    /// The bytes of a reply are put together in one go when it is done. One to an
    /// ask that names a million parts is 32 MB and takes a tenth of a second.
    pub serve_work: usize,
    /// How long an ask may come no nearer to its answer. Then the peer is cut
    /// off, whatever else comes of it. It comes nearer with each byte of its
    /// answer, with each byte of an answer to an ask that left before it, and
    /// when the peer got more of what went before it or of itself.
    pub answer_ms: u64,
    /// How many replies of one walk may bring nothing that this node believes,
    /// as [`myko_node::Limits::idle`]. Past it the walk ends. When that was the
    /// peer's fault, it is not asked about the root again on the same connection.
    pub walk_idle: u64,
    /// The bytes kept of one peer and root that this node does not believe
    /// yet, as [`myko_node::Limits::unproved`].
    pub walk_unproved: usize,
    /// About the bytes of memory that it takes to read one reply of a walk,
    /// besides those of the reply, as [`myko_node::Limits::reading`]. It should
    /// be several times `run_bytes`, so that what a node gives is read at once.
    pub walk_reading: usize,
    /// How often a node walks every root again though no news came. News is
    /// not lost while a connection lives, so this is a second line.
    pub refresh_ms: u64,
    /// At each tick, for how many pairs of a peer and a root it is looked up
    /// whether a right began or ended by the clock. The guests have as many
    /// besides. What a peer asks is judged when it asks, whatever this says.
    pub rights: usize,
    /// How often it is noted that a peer is still connected.
    pub seen_ms: u64,
    /// How long this node waits at the least before it asks a peer again for
    /// what it was refused or told to ask later, whatever the peer said. It
    /// doubles each time in a row. 0 leaves the wait to the peer.
    pub again_first_ms: u64,
    /// The longest such wait.
    pub again_most_ms: u64,
    /// The longest wait that a peer can bring about by what it says.
    pub later_ms: u64,
    /// After this many walks of a root in a row that brought nothing, the
    /// same waits come between the walks of it from that peer.
    pub lull_after: u32,
    pub shares: Shares,
}

const WALK: Limits = Limits {
    idle: 1_024,
    unproved: 8 * 1024 * 1024,
    reading: 8 * 1024 * 1024,
};

impl Default for Options {
    fn default() -> Self {
        Self {
            admit: Admit::Anyone,
            lets_withdrawn_in: false,
            hello_bytes: 1024,
            hello_ms: 10_000,
            frame_bytes: 8 * 1024 * 1024,
            guest_bytes: 64 * 1024,
            // One is taken and stored in each round, and what must not wait
            // waits for that. The replies do not wait for each other, so short
            // ones cost little. The driver has room for some.
            reply_bytes: 120 * 1024,
            run_bytes: 480 * 1024,
            slow_ms: 20,
            run_wait_ms: 10,
            whole_bytes: 64 * 1024 * 1024,
            ahead_bytes: 256 * 1024,
            short_bytes: 16 * 1024,
            channels: BTreeMap::new(),
            asks: 8,
            tell_bytes: 1024 * 1024,
            limits: BTreeMap::new(),
            strangers: 1024,
            guests: 64,
            guests_each: 4,
            serve_work: 2048,
            answer_ms: 30_000,
            walk_idle: WALK.idle,
            walk_unproved: WALK.unproved,
            walk_reading: WALK.reading,
            refresh_ms: 60_000,
            rights: 1000,
            seen_ms: 60_000,
            again_first_ms: 10,
            again_most_ms: 1000,
            later_ms: 60_000,
            lull_after: 8,
            shares: Shares::default(),
        }
    }
}

impl Options {
    /// The same, with the largest number in place of every 0 that stands for
    /// no limit. So nothing past this needs to know what a 0 means.
    #[must_use]
    pub fn without_zeros(mut self) -> Self {
        for size in [
            &mut self.hello_bytes,
            &mut self.frame_bytes,
            &mut self.guest_bytes,
            &mut self.whole_bytes,
            &mut self.ahead_bytes,
            &mut self.short_bytes,
            &mut self.reply_bytes,
            &mut self.run_bytes,
            &mut self.asks,
            &mut self.serve_work,
            &mut self.tell_bytes,
            &mut self.strangers,
            &mut self.guests,
            &mut self.guests_each,
            &mut self.rights,
            &mut self.walk_unproved,
            &mut self.walk_reading,
        ] {
            if *size == 0 {
                *size = usize::MAX;
            }
        }
        for count in [
            &mut self.hello_ms,
            &mut self.answer_ms,
            &mut self.slow_ms,
            &mut self.run_wait_ms,
            &mut self.refresh_ms,
            &mut self.seen_ms,
            &mut self.again_most_ms,
            &mut self.later_ms,
            &mut self.walk_idle,
        ] {
            if *count == 0 {
                *count = u64::MAX;
            }
        }
        if self.lull_after == 0 {
            self.lull_after = u32::MAX;
        }
        self
    }

    /// The channel that messages of a kind take.
    #[must_use]
    pub fn channel(&self, of: &str) -> Channel {
        let own = || match of {
            kind::VOTE | kind::SESSION | kind::REMOVAL => Channel::First,
            kind::WALK | kind::NEWS => Channel::Walk,
            _ => Channel::Live,
        };
        self.channels.get(of).copied().unwrap_or_else(own)
    }

    /// The same for an answer of so many bytes.
    pub(crate) fn channel_of_answer(&self, of: &str, bytes: usize) -> Channel {
        if of == kind::WALK && bytes > self.short_bytes {
            Channel::Bulk
        } else {
            self.channel(of)
        }
    }

    pub(crate) const fn walk(&self) -> Limits {
        Limits {
            idle: self.walk_idle,
            unproved: self.walk_unproved,
            reading: self.walk_reading,
        }
    }

    pub(crate) const fn patience(&self) -> Patience {
        Patience {
            first: self.again_first_ms,
            most: self.again_most_ms,
            later: self.later_ms,
            free: self.lull_after,
        }
    }
}

/// How long to wait before a peer is asked the same again.
#[derive(Clone, Copy)]
pub struct Patience {
    first: u64,
    most: u64,
    later: u64,
    /// How many walks in a row may bring nothing without a wait.
    pub free: u32,
}

impl Patience {
    /// The wait after it was in vain `times` times in a row, when the peer
    /// said to wait `said`.
    pub fn wait(self, times: u32, said: u64) -> u64 {
        let own = 1_u64
            .checked_shl(times.saturating_sub(1))
            .unwrap_or(u64::MAX)
            .saturating_mul(self.first)
            .min(self.most);
        own.max(said.min(self.later))
    }
}
