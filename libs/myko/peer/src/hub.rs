//! One node and all of its connections.

mod link;
mod meter;
mod open;
mod pace;
mod places;
mod removals;
mod walks;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use myko_entry::{Ask, Part, PublicKey, Reply, Root, Signer, WallTime};
use myko_journal::{Journal, JournalError, Record};
use myko_node::{Build, Env, Fault, Hands, Identity, Node, Onward, Serving, Slice, Taken};

use crate::{
    channel::Channel,
    frame::{Binding, End, Frame, Front, OVERHEAD, Outcome, Proved, Start, Terms},
    held::{Held, Stored},
    options::{Limit, Options},
    turns::Class,
};
use link::{Awaited, Link, Partial, Pending, Replies, Run, Sent, Stage, Turn};
use meter::Meters;
use places::Places;

/// The names of what two nodes ask and tell each other. A node says which it
/// knows. An ask of any other is answered with [`Outcome::UnknownKind`], and
/// a message of any other is passed over.
pub mod kind {
    /// A walk: [`myko_entry::Ask`], answered with [`myko_entry::Reply`].
    pub const WALK: &str = "myko/walk/1";
    /// A walk of which the asker takes what follows without asking for each.
    ///
    /// For as long as there is more, the source answers what the asker would
    /// ask next, as [`myko_node::Onward::digest`] names it. It counts as a walk
    /// for every limit, and each reply as an ask.
    pub const RUN: &str = "myko/walk-run/1";
    /// Which roots changed at the sender. Answered when it is taken in.
    pub const NEWS: &str = "myko/news/1";
    /// An entry that removes something: a [`myko_entry::Delivery`]. It wants
    /// no answer. A walk brings it too, so one that is lost only comes later.
    pub const REMOVAL: &str = "myko/removal/1";
    /// Kept for the votes of a strict commit. Not built.
    pub const VOTE: &str = "myko/vote/1";
    /// Kept for sessions. Not built.
    pub const SESSION: &str = "myko/session/1";
    /// Kept for values that are never stored. Not built.
    pub const LIVE: &str = "myko/live/1";
}

/// What stands for every kind that this node does not know, so that a peer
/// gets no more places by making up more of them.
const UNKNOWN: &str = "";

/// One connection, as the driver counts them, upwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LinkId(pub u64);

/// What names the other end of a connection before it proved a node's key.
///
/// Such as the key of an endpoint. The driver must have proved it. Whoever
/// can take on the origin of another can cut off its connections that are
/// not proved yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Origin(pub [u8; 32]);

/// Why a connection is closed.
///
/// [`Event::Closed`] has the cause. The other end is told the text of what
/// is in [`Out::Close`]. That is [`Closing::Refused`] for whoever proved no
/// key, whatever the cause was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, thiserror::Error)]
pub enum Closing {
    /// It proved no key, another key than the one dialed, or a key that is
    /// not let in.
    #[error("refused")]
    Refused,
    /// Too many others proved nothing yet or may read nothing here.
    #[error("busy")]
    Busy,
    /// The same endpoint opened another connection before it proved a key on
    /// this one.
    #[error("came again")]
    Again,
    /// What let the peer read here was removed or ended, all of it, or some
    /// while an answer that may hold of it was on its way. It is told
    /// [`Closing::Refused`].
    #[error("withdrawn")]
    Withdrawn,
    /// The two nodes dialed each other, and the other connection stays.
    #[error("connected twice")]
    Twice,
    /// The peer came back on a new connection.
    #[error("replaced")]
    Replaced,
    #[error("a frame was too long")]
    TooLong,
    #[error("a frame could not be read")]
    Garbage,
    #[error("more asks at once than were allowed")]
    TooMany,
    /// An ask came no nearer to its answer, or the proof did not come.
    #[error("no answer in time")]
    Silent,
    /// It began to send a long answer to nothing that it was asked.
    #[error("an answer that nobody asked for")]
    Unasked,
    /// This node's journal failed. It may hold what the peer lacks, and says
    /// nothing more until it is opened again.
    #[error("this node stopped because its journal failed")]
    Stopped,
    #[error("leaving")]
    Leaving,
}

/// What the driver is to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    Send(LinkId, Channel, Vec<u8>),
    /// From now on read frames of up to this many bytes. The peer is told of
    /// it by a frame that comes after this.
    Longest(LinkId, usize),
    /// From now on give what comes on the other channels too. Before this
    /// only [`Channel::First`] may be read. What the peer takes is said
    /// there, and an ask that overtook it could not be answered.
    Ready(LinkId),
    /// Close the connection, and give the text of this to the other end.
    /// Nothing sent on it before needs to arrive.
    Close(LinkId, Closing),
}

/// What the program may want to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The peer proved this key.
    Opened { link: LinkId, peer: PublicKey },
    /// A connection is gone. `peer` is `None` when it proved no key,
    /// `dialed` is the key that was dialed, if this node did, and `why` is
    /// `None` when the other end or the network closed it.
    Closed {
        link: LinkId,
        peer: Option<PublicKey>,
        dialed: Option<PublicKey>,
        why: Option<Closing>,
    },
    /// So many connections that others opened are gone, for this cause, and
    /// proved no key. A hub gives an [`Event::Closed`] for each. A driver
    /// that keeps events for slow readers may gather them to this, so that
    /// strangers do not push out the others.
    TurnedAway { why: Option<Closing>, count: u64 },
    /// What the node holds under the root changed.
    Changed(Root),
    /// A walk brought these.
    Took {
        peer: PublicKey,
        root: Root,
        taken: Vec<Taken>,
    },
    /// A walk of the root from this peer cannot go on. The ask or the reply
    /// has this many bytes, and the peer or this node takes no more than
    /// `limit`.
    Stuck {
        peer: PublicKey,
        root: Root,
        bytes: u64,
        limit: u64,
    },
    /// The peer did not answer the asks of a walk as a node does. It is not
    /// asked about the root again on this connection.
    AtFault {
        peer: PublicKey,
        root: Root,
        fault: Fault,
    },
    /// A walk of the root from this peer ended without all that the peer has,
    /// since `setting` is too small for it. That is no fault of the peer. It is
    /// walked again when the setting changes, when there is more room for what
    /// this peer gives, and at the next refresh. Told once for each number.
    TooSmall {
        peer: PublicKey,
        root: Root,
        setting: Setting,
        /// What to set it to next, as [`myko_node::End`] has it.
        needs: u64,
    },
    /// A walk of the root from this peer used up the replies that may bring
    /// nothing, as [`myko_node::End::Slow`] has it. The peer has little room for
    /// a reply, or does not answer as it should, and this node cannot tell which.
    /// While each walk gets further than the last one, the next one follows at
    /// once. Otherwise it waits for [`Hub::set_walk_limits`], for news or for
    /// the refresh. Told once for each place that the walks came to.
    Slow {
        peer: PublicKey,
        root: Root,
        /// How many numbers that a receipt names it got through in such replies.
        passed: u64,
        /// How many it did not get through.
        left: u64,
        /// Whether the next walk begins further on than this one did.
        is_noted: bool,
        /// The [`Options::walk_idle`] that gets one walk to the end: that of this
        /// one and `left` together. Whoever wrote the receipt chose the number,
        /// so it can be more than any walk should be let take.
        needs: u64,
    },
    /// The answer to [`Hub::ask`]. `None` when the connection closed first.
    Answered {
        peer: PublicKey,
        ask: u64,
        outcome: Option<Outcome>,
    },
    /// The journal failed. The node does nothing more until it is opened
    /// again.
    Stopped(JournalError),
}

/// The options that a walk can end for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    /// [`Options::walk_unproved`].
    WalkUnproved,
    /// [`Options::walk_reading`].
    WalkReading,
}

/// The journal failed, now or before.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the node stopped: {0}")]
pub struct Stopped(pub JournalError);

/// What to do and what happened, after everything it speaks of is stored.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Released {
    pub out: Vec<Out>,
    pub events: Vec<Event>,
}

/// Which roots this node asks a peer about, besides those the peer may read
/// by the statements this node holds.
///
/// An ask names the root and the newest entry of each of its chains, so a
/// peer that is asked learns those.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum About {
    /// Every root this node copies.
    Everything,
    Roots(BTreeSet<Root>),
}

impl About {
    fn covers(&self, root: &Root) -> bool {
        match self {
            Self::Everything => true,
            Self::Roots(roots) => roots.contains(root),
        }
    }
}

/// The frame of an answer, and whether that is the one given. When the peer
/// takes none so long it is told of the size.
fn answer_for(link: &Link, ask: u64, outcome: Outcome) -> (Vec<u8>, bool) {
    let size = match &outcome {
        Outcome::Body(body) | Outcome::Run { reply: body, .. } => body.len(),
        _ => 0,
    };
    let frame = Frame::Answer { id: ask, outcome }.encode();
    if size > 0 && frame.len() > link.whole_bytes() {
        let outcome = Outcome::TooLong(u64::try_from(size).unwrap_or(u64::MAX));
        (Frame::Answer { id: ask, outcome }.encode(), false)
    } else {
        (frame, true)
    }
}

/// Answers one kind of ask, or hears one kind of message, whose answer is
/// dropped. What it writes to the node is stored before its answer leaves.
pub type Handler<J, S> =
    Box<dyn FnMut(&mut Node<Held<J>, S>, &PublicKey, &[u8]) -> Result<Vec<u8>, JournalError>>;

/// What the hub knows of a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub key: PublicKey,
    /// The open connection, if there is one.
    pub link: Option<LinkId>,
    /// Whether it was named with [`Hub::name`].
    pub named: bool,
    /// Where it last proved its key from, when it is named. A program that
    /// keeps this gives it to [`Hub::expect`] at the next start.
    pub origin: Option<Origin>,
    /// When it was last connected, by the node's clock.
    pub last_seen: Option<WallTime>,
    /// The frames and bytes of this connection, both ways.
    pub sent: (u64, u64),
    pub received: (u64, u64),
    /// The roots it did not answer for as a node does. A root is in here until
    /// a later walk of it from this peer comes to its end.
    pub faults: BTreeMap<Root, Fault>,
}

/// A node and its connections.
///
/// Every call but [`Hub::release`] only gathers. `release` stores what the
/// calls before it wrote, in one flush, and only then gives out the frames
/// that rest on it. There is no other way for a frame to leave.
pub struct Hub<J: Journal, S: Signer> {
    node: Node<Held<J>, S>,
    journal: Held<J>,
    options: Options,
    run: [u8; 16],
    now: u64,
    disk: pace::Disk,
    named: BTreeMap<PublicKey, About>,
    places: Places,
    links: BTreeMap<LinkId, Link>,
    /// The one open connection with each peer.
    open: BTreeMap<PublicKey, LinkId>,
    /// The last connection that is gone, of each named peer.
    lost: BTreeMap<PublicKey, Binding>,
    faults: BTreeMap<PublicKey, BTreeMap<Root, Fault>>,
    handlers: BTreeMap<String, Handler<J, S>>,
    meters: Meters,
    /// Roots of which something was stored without an entry.
    noted: BTreeSet<Root>,
    /// How far this node is with a root. Made again when the root changes.
    fronts: BTreeMap<Root, Front>,
    /// Whether this node lacks nothing of a part. Made again likewise.
    sures: BTreeMap<Root, BTreeMap<Part, bool>>,
    /// Counts the times what this node wants may have changed.
    wants: u64,
    /// The last pair of which the rights were looked up at a tick, of guests
    /// and of the others.
    looked: [Option<(PublicKey, Root)>; 2],
    saw: BTreeSet<PublicKey>,
    seen_at: u64,
    /// The connections that the driver has something to do for.
    loud: BTreeSet<LinkId>,
    closings: Vec<Out>,
    events: Vec<Event>,
    stopped: Option<JournalError>,
}

impl<J: Journal, S: Signer> fmt::Debug for Hub<J, S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Hub")
            .field("key", &self.node.key())
            .field("links", &self.links.len())
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

impl<J: Journal, S: Signer> Hub<J, S> {
    /// Opens a node on its journal. `run` is 16 random bytes, drawn at each
    /// start.
    ///
    /// # Errors
    ///
    /// As [`Node::open`].
    pub fn open(
        identity: Identity<S>,
        journal: J,
        build: Build,
        env: Env,
        options: Options,
        run: [u8; 16],
    ) -> Result<Self, JournalError> {
        let options = options.without_zeros();
        let (held, journal) = Held::pair(journal);
        let node = Node::open(identity, held, build, env)?;
        journal.take_stored();
        Ok(Self {
            node,
            journal,
            meters: Meters::new(&options.limits),
            options,
            run,
            now: 0,
            disk: pace::Disk::default(),
            named: BTreeMap::new(),
            places: Places::default(),
            links: BTreeMap::new(),
            open: BTreeMap::new(),
            lost: BTreeMap::new(),
            faults: BTreeMap::new(),
            handlers: BTreeMap::new(),
            noted: BTreeSet::new(),
            fronts: BTreeMap::new(),
            sures: BTreeMap::new(),
            wants: 0,
            looked: [None; 2],
            saw: BTreeSet::new(),
            seen_at: 0,
            loud: BTreeSet::new(),
            closings: Vec::new(),
            events: Vec::new(),
            stopped: None,
        })
    }

    #[must_use]
    pub const fn node(&self) -> &Node<Held<J>, S> {
        &self.node
    }

    /// The node, for the thread that owns the hub. What is written through
    /// this is noted at the next [`Hub::own`] or [`Hub::release`], so peers
    /// hear of it then. A removal is not sent ahead of the walks, and a change
    /// of what the node wants begins no walk. Use [`Hub::own`] for those.
    pub const fn node_mut(&mut self) -> &mut Node<Held<J>, S> {
        &mut self.node
    }

    /// Runs work of the thread that owns the hub on the node, and notes what
    /// it stored, so that peers hear of it at the next release. Unlike
    /// [`Hub::local`] it runs whatever became of the journal, and the caller
    /// reads the failure from the node. It is for an owner whose journal makes
    /// what it takes durable later, in one commit that the owner orders before
    /// the release.
    pub fn own<T>(&mut self, work: impl FnOnce(&mut Node<Held<J>, S>) -> T) -> T {
        self.work(work)
    }

    /// Takes the options and the random bytes of a driver that this hub is
    /// handed to after it was opened. Call it before [`Hub::on`] and before
    /// any peer connects.
    pub fn renew(&mut self, options: Options, run: [u8; 16]) {
        let options = options.without_zeros();
        self.meters = Meters::new(&options.limits);
        self.options = options;
        self.run = run;
    }

    /// The options it was opened with, as [`Options::without_zeros`] gives
    /// them.
    #[must_use]
    pub const fn options(&self) -> &Options {
        &self.options
    }

    /// Sets what a walk may cost this node from now on, as
    /// [`Options::walk_idle`], [`Options::walk_unproved`] and
    /// [`Options::walk_reading`] have it. A walk that ended since one of them was
    /// too small, or since the peer was slow, begins again.
    pub fn set_walk_limits(&mut self, idle: u64, unproved: usize, reading: usize) {
        let options = Options {
            walk_idle: idle,
            walk_unproved: unproved,
            walk_reading: reading,
            ..self.options.clone()
        };
        self.options = options.without_zeros();
        for link in self.links.values_mut() {
            if let Stage::Open(open) = &mut link.stage {
                let is_short =
                    |course: &&mut link::Course| course.short.is_some() || course.slow.is_some();
                let courses = open.courses.values_mut().filter(is_short);
                courses.for_each(link::Course::has_room);
            }
        }
    }

    /// Has `hands` help the node, as [`Node::lend`].
    pub fn lend(&mut self, hands: Option<Box<dyn Hands>>) {
        self.node.lend(hands);
    }

    /// Why the node stopped, if it did.
    #[must_use]
    pub const fn stopped(&self) -> Option<&JournalError> {
        self.stopped.as_ref()
    }

    /// Names a peer: it is let in whatever [`Options::admit`] says, and is
    /// asked about these roots. Called again, it replaces the roots.
    ///
    /// A name does not outweigh the statements this node holds. A peer that
    /// they no longer let read a root is not asked about it, and one that
    /// they let read nothing any more is not let in, unless
    /// [`Options::lets_withdrawn_in`] is set.
    pub fn name(&mut self, peer: PublicKey, about: About) {
        self.named.insert(peer, about);
        if let Some(link) = self.open.get(&peer).copied() {
            if let Some(origin) = self.links.get(&link).and_then(|link| link.origin) {
                self.places.prove(peer, origin);
            }
            self.state_terms(link);
        }
        self.walk_all_of(&peer);
    }

    /// Says where a named peer will come from, so that it has a place of its
    /// own among the connections that proved nothing yet. A peer that proved
    /// its key once has one without this, until the next start.
    pub fn expect(&mut self, peer: PublicKey, origin: Origin) {
        if self.named.contains_key(&peer) {
            self.places.give(peer, origin);
        }
    }

    /// Whether the statements this node holds let a peer read something once
    /// and let it read nothing now. Such a peer is sent nothing, so a driver
    /// does not dial it.
    ///
    /// It is not withdrawn while it is named for a root that this node is
    /// still to learn the owner of. No statement of that root can speak for
    /// it before then.
    ///
    /// # Errors
    ///
    /// Returns an error if the node stopped. It knows of nobody then.
    pub fn is_withdrawn(&self, peer: &PublicKey) -> Result<bool, Stopped> {
        self.running()?;
        self.is_shut_out(peer).map_err(Stopped)
    }

    fn is_shut_out(&self, peer: &PublicKey) -> Result<bool, JournalError> {
        if self.options.lets_withdrawn_in && self.named.contains_key(peer) {
            return Ok(false);
        }
        if !self.is_out(peer)? {
            return Ok(false);
        }
        for root in self.node.roots()? {
            if self.is_named_for(&root, peer)
                && self.is_wanted(&root)?
                && !self.is_owner_known(&root)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Takes the name back and closes the connection.
    pub fn forget(&mut self, peer: &PublicKey) {
        self.named.remove(peer);
        self.places.forget(peer);
        self.lost.remove(peer);
        self.faults.remove(peer);
        if let Some(link) = self.open.get(peer) {
            self.close(*link, Closing::Leaving);
        }
    }

    /// Answers asks and hears messages of one more kind, from each peer as
    /// many as `limit` says, unless [`Options::limits`] says otherwise. Peers
    /// are told when they connect, so call it before the first one does.
    pub fn on(&mut self, kind: &str, limit: Limit, handler: Handler<J, S>) {
        self.meters.set(kind, limit);
        self.handlers.insert(kind.to_owned(), handler);
    }

    /// Runs `work` on the node. Each write in it is stored before the node
    /// answers, as without a hub, and peers hear of it at the next release.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal failed, in it or before. What `work`
    /// gave is dropped then.
    pub fn local<T>(
        &mut self,
        work: impl FnOnce(&mut Node<Held<J>, S>) -> T,
    ) -> Result<T, Stopped> {
        self.running()?;
        self.store()?;
        let given = self.work(work);
        self.look_for_failure();
        self.running()?;
        Ok(given)
    }

    /// Runs work of the program's own on the node, and notes what it stored.
    fn work<T>(&mut self, work: impl FnOnce(&mut Node<Held<J>, S>) -> T) -> T {
        let before = self.journal.take_stored();
        let given = work(&mut self.node);
        let after = self.journal.take_stored();
        let removals = self.removals_in(&after.records);
        let removals = self.or_stop(removals).unwrap_or_default();
        // NOTE(ts): a walk that is under way took what was wanted before, so
        // its next reply would be read against the wrong wants.
        if !after.wants.is_empty() {
            self.wants = self.wants.wrapping_add(1);
            self.walk_everything();
        }
        self.heed(before);
        self.heed(after);
        self.pass_on(&removals);
        given
    }

    /// Runs the program's own handler of a kind. `None` when it has none.
    fn handle(
        &mut self,
        kind: &str,
        peer: &PublicKey,
        body: &[u8],
    ) -> Option<Result<Vec<u8>, JournalError>> {
        let mut handler = self.handlers.remove(kind)?;
        let given = self.work(|node| handler(node, peer, body));
        self.handlers.insert(kind.to_owned(), handler);
        Some(given)
    }

    /// The peers with an open connection.
    pub fn connected(&self) -> impl Iterator<Item = PublicKey> {
        self.open.keys().copied()
    }

    /// Every peer that is named, connected or was seen.
    ///
    /// # Errors
    ///
    /// Returns an error if the node stopped.
    pub fn peers(&self) -> Result<Vec<Peer>, Stopped> {
        self.running()?;
        let seen = self.node.last_seen().map_err(Stopped)?;
        let keys: BTreeSet<_> = self
            .named
            .keys()
            .chain(self.open.keys())
            .chain(seen.keys())
            .chain(self.faults.keys())
            .copied()
            .collect();
        let peers = keys
            .into_iter()
            .map(|key| {
                let link = self.open.get(&key).copied();
                let counts = link.and_then(|link| self.links.get(&link));
                Peer {
                    key,
                    link,
                    named: self.named.contains_key(&key),
                    origin: self.places.proved(&key),
                    last_seen: seen.get(&key).copied(),
                    sent: counts.map_or((0, 0), |link| link.sent),
                    received: counts.map_or((0, 0), |link| link.received),
                    faults: self.faults.get(&key).cloned().unwrap_or_default(),
                }
            })
            .collect();
        Ok(peers)
    }

    /// Of how many roots this node keeps something for its walks from a peer.
    /// `None` when the peer is not connected.
    #[must_use]
    pub fn walks_of(&self, peer: &PublicKey) -> Option<usize> {
        let link = self.links.get(self.open.get(peer)?)?;
        match &link.stage {
            Stage::Open(open) => Some(open.courses.len()),
            Stage::Listening | Stage::Dialed(_) => None,
        }
    }

    fn running(&self) -> Result<(), Stopped> {
        self.stopped
            .clone()
            .map_or(Ok(()), |error| Err(Stopped(error)))
    }

    fn store(&mut self) -> Result<(), Stopped> {
        let stored = self.journal.flush();
        if let Err(error) = stored {
            self.stop(error.clone());
            return Err(Stopped(error));
        }
        Ok(())
    }

    /// Notes what was stored.
    fn heed(&mut self, stored: Stored) {
        self.noted.extend(stored.wants);
        self.noted.extend(stored.knows);
        self.noted.extend(stored.doubts);
        let mut roots: BTreeMap<Root, Vec<Record>> = BTreeMap::new();
        for record in stored.records {
            match self.or_stop(self.node.root_of(&record.header().chain())) {
                Some(Some(root)) => roots.entry(root).or_default().push(record),
                Some(None) => {}
                None => return,
            }
        }
        for (root, records) in roots {
            self.changed(root, &records);
        }
    }

    /// Ends everything. What was to be sent may rest on what was not stored,
    /// so none of it leaves. Closing a connection drops what waits for it.
    fn stop(&mut self, error: JournalError) {
        if self.stopped.is_some() {
            return;
        }
        let links: Vec<_> = self.links.keys().copied().collect();
        for link in links {
            self.close(link, Closing::Stopped);
        }
        self.events
            .retain(|event| matches!(event, Event::Closed { .. } | Event::Answered { .. }));
        self.events.push(Event::Stopped(error.clone()));
        self.stopped = Some(error);
    }

    /// Stops when the journal failed. The node holds nothing then, and must
    /// not look to a peer like one that has nothing for it.
    fn look_for_failure(&mut self) {
        let failed = self.journal.failed();
        if let Some(error) = failed.or_else(|| self.node.failure().cloned()) {
            self.stop(error);
        }
    }

    /// What the node answered, or `None` after stopping everything.
    fn or_stop<T>(&mut self, answer: Result<T, JournalError>) -> Option<T> {
        answer
            .map_err(|error| self.stop(self.journal.failed().unwrap_or(error)))
            .ok()
    }

    /// Closes every connection, for a program that is about to end.
    pub fn leave(&mut self) {
        let links: Vec<_> = self.links.keys().copied().collect();
        for link in links {
            self.close(link, Closing::Leaving);
        }
    }

    /// Stops the node and hands back its journal. `None` when the node's
    /// handle on it is still in use.
    #[must_use]
    pub fn into_journal(self) -> Option<J> {
        let Self { node, journal, .. } = self;
        journal.flush().ok();
        drop(node.close());
        journal.into_inner()
    }

    /// How far this node is with a root, as it last worked that out to tell
    /// a peer. `None` when something changed since, or nobody was told.
    ///
    /// # Errors
    ///
    /// Returns an error if the node stopped. It is nowhere then.
    pub fn known_front(&self, root: &Root) -> Result<Option<Front>, Stopped> {
        self.running()?;
        Ok(self.fronts.get(root).copied())
    }

    /// Counts the writes that wait for the next flush, and never back. A
    /// driver that shares its time out can see by it whose work brought the
    /// flush about.
    #[must_use]
    pub fn writes(&self) -> u64 {
        self.journal.held()
    }

    /// Stores what was written. [`Hub::release`] does so as well. This is for
    /// a driver that wants to know how long the disk took.
    pub fn flush(&mut self) {
        if self.stopped.is_none() {
            self.note_seen();
            // NOTE(ts): a failure stops everything, and `release` says so.
            self.store().ok();
        }
    }

    /// How long the last [`Hub::flush`] took. The driver has the clock. See
    /// [`Options::slow_ms`].
    pub fn stored(&mut self, millis: u64) {
        self.disk.took(millis);
    }

    /// Stores what was written, and gives out what may leave now.
    pub fn release(&mut self, now: u64) -> Released {
        self.now = now;
        self.flush();
        if self.stopped.is_none() {
            let stored = self.journal.take_stored();
            self.heed(stored);
            self.pump();
        }
        // NOTE(ts): asking reads the node and may read the journal.
        self.look_for_failure();
        let mut out = Vec::new();
        for id in std::mem::take(&mut self.loud) {
            if let Some(link) = self.links.get_mut(&id) {
                out.append(&mut link.take_out());
            }
        }
        out.append(&mut self.closings);
        Released {
            out,
            events: std::mem::take(&mut self.events),
        }
    }

    fn note_seen(&mut self) {
        let saw = std::mem::take(&mut self.saw);
        if saw.is_empty() {
            return;
        }
        self.journal.hold();
        // NOTE(ts): a failure shows at the flush that follows.
        self.node.saw(saw).ok();
    }

    /// Lets time pass: ends what waited too long, judges what the clock
    /// decides and walks again what was not walked for long. A driver calls
    /// it several times a second.
    pub fn tick(&mut self, now: u64) {
        self.now = now;
        if self.stopped.is_some() {
            return;
        }
        let late = |since: u64, limit: u64| now.saturating_sub(since) >= limit;
        let (mut silent, mut hearing) = (Vec::new(), Vec::new());
        for (id, link) in &self.links {
            match &link.stage {
                Stage::Open(_) => {
                    if link.is_late(now, self.options.answer_ms) {
                        silent.push(*id);
                    } else if link.is_unsaid(now) {
                        hearing.push(*id);
                    }
                }
                Stage::Listening | Stage::Dialed(_) => {
                    if late(link.since, self.options.hello_ms) {
                        silent.push(*id);
                    }
                }
            }
        }
        for link in silent {
            self.close(link, Closing::Silent);
        }
        for link in hearing {
            self.say_what_came(link);
        }
        if late(self.seen_at, self.options.seen_ms) {
            self.seen_at = now;
            let open: Vec<_> = self.open.iter().map(|(key, link)| (*key, *link)).collect();
            for (key, link) in open {
                self.see(key, link);
            }
        }
        self.journal.hold();
        let expired = self.node.expire();
        self.or_stop(expired);
        self.look_again();
        self.meters.tidy(now);
        self.refresh(now);
    }

    /// Notes that a peer is here, when it is one that matters. Anyone can
    /// make a key, and a note of each would grow without end.
    fn see(&mut self, key: PublicKey, link: LinkId) {
        if self.is_trusted(link) {
            self.saw.insert(key);
        }
    }

    /// Asks a peer something of a kind of the program's own. The answer is
    /// an [`Event::Answered`] with the number this returns. `None` when the
    /// peer is not connected, does not know the kind, takes no message of
    /// this length or has as many asks of the kind open as it allows.
    pub fn ask(&mut self, peer: &PublicKey, kind: &str, body: Vec<u8>) -> Option<u64> {
        let link = *self.open.get(peer)?;
        self.put_ask(link, kind, body, Awaited::Program)
    }

    /// Tells a peer something that wants no answer. Answers whether it was
    /// taken: not when the peer is not connected, does not know the kind or
    /// has too much waiting already. What is taken is lost when the
    /// connection is cut.
    pub fn tell(&mut self, peer: &PublicKey, kind: &str, body: Vec<u8>) -> bool {
        let link = self.open.get(peer).and_then(|id| self.links.get_mut(id));
        let Some(link) = link.filter(|link| link.knows(kind)) else {
            return false;
        };
        let size = body.len().saturating_add(kind.len());
        let frame = Frame::Tell {
            kind: kind.to_owned(),
            body,
        }
        .encode();
        let channel = self.options.channel(kind);
        let told = link.told(channel).saturating_add(size);
        if told > self.options.tell_bytes || frame.len() > link.whole_bytes() {
            return false;
        }
        link.put(channel, kind, frame, Sent::Told(size));
        true
    }

    fn say_what_came(&mut self, id: LinkId) {
        if let Some(link) = self.links.get_mut(&id) {
            link.say_what_came(id);
            self.loud.insert(id);
        }
    }

    /// Sends a frame of the connection itself, which waits for no turn.
    fn hand(&mut self, id: LinkId, frame: &Frame) {
        if let Some(link) = self.links.get_mut(&id) {
            link.hand(id, frame);
            self.loud.insert(id);
        }
    }

    fn put_ask(&mut self, id: LinkId, kind: &str, body: Vec<u8>, what: Awaited) -> Option<u64> {
        self.put_ask_as(id, (kind, kind), body, what)
    }

    /// Asks something under a `name` that takes the places of a `kind`.
    fn put_ask_as(
        &mut self,
        id: LinkId,
        (kind, name): (&str, &str),
        body: Vec<u8>,
        what: Awaited,
    ) -> Option<u64> {
        let most = self.options.asks;
        let link = self.links.get_mut(&id)?;
        // NOTE(ts): the frame needs a number, and one that does not go takes
        // none.
        let size = body.len().saturating_add(name.len());
        if !link.knows(name)
            || size.saturating_add(OVERHEAD) > link.whole_bytes()
            || link.room(kind, most) == 0
        {
            return None;
        }
        let Stage::Open(open) = &mut link.stage else {
            return None;
        };
        let channel = self.options.channel(kind);
        let ask = open.note_ask(kind, channel, what, self.now);
        let frame = Frame::Ask {
            id: ask,
            kind: name.to_owned(),
            body,
        };
        link.put(channel, kind, frame.encode(), Sent::Ask(ask));
        Some(ask)
    }

    /// Whether a peer is named here or may read something here.
    fn is_trusted(&self, link: LinkId) -> bool {
        self.links.get(&link).is_some_and(|link| match &link.stage {
            Stage::Open(open) => !open.reads.is_empty() || self.named.contains_key(&open.key),
            Stage::Listening | Stage::Dialed(_) => false,
        })
    }

    /// Whose turn it is to wait for whom, for a connection that is attached.
    #[must_use]
    pub fn class(&self, id: LinkId) -> Class {
        let Some(link) = self.links.get(&id) else {
            return Class::Proving;
        };
        match &link.stage {
            Stage::Open(_) if self.is_trusted(id) => Class::Named,
            Stage::Open(_) => Class::Guest,
            Stage::Dialed(_) => Class::Named,
            Stage::Listening => self.class_of(link.origin),
        }
    }

    /// The same for one that somebody opened to this node from there and that
    /// is not attached yet.
    #[must_use]
    pub fn class_of(&self, origin: Option<Origin>) -> Class {
        if origin.is_some_and(|origin| self.places.has(origin)) {
            Class::Named
        } else {
            Class::Proving
        }
    }

    /// Whether [`Hub::name`] was called for a peer.
    #[must_use]
    pub fn is_named(&self, peer: &PublicKey) -> bool {
        self.named.contains_key(peer)
    }

    /// The longest frame to read from a connection now. A driver asks again
    /// after each frame.
    #[must_use]
    pub fn longest(&self, id: LinkId) -> usize {
        match self.links.get(&id).map(|link| &link.stage) {
            Some(Stage::Open(_)) if self.is_trusted(id) => self.options.frame_bytes,
            Some(Stage::Open(_)) => self.options.guest_bytes,
            _ => self.options.hello_bytes,
        }
    }

    /// The longest message in parts that is taken from a connection.
    fn longest_whole(&self, id: LinkId) -> usize {
        let frame = self.longest(id);
        if self.is_trusted(id) {
            self.options.whole_bytes.max(frame)
        } else {
            frame
        }
    }

    fn terms(&self, id: LinkId) -> Terms {
        let size = |size: usize| u64::try_from(size).unwrap_or(u64::MAX);
        Terms {
            frame_bytes: size(self.longest(id)),
            whole_bytes: size(self.longest_whole(id)),
            reply_bytes: size(self.options.reply_bytes),
            asks: size(self.options.asks),
            answer_ms: self.options.answer_ms,
            kinds: [kind::WALK, kind::RUN, kind::NEWS, kind::REMOVAL]
                .into_iter()
                .map(str::to_owned)
                .chain(self.handlers.keys().cloned())
                .collect(),
        }
    }

    /// Tells a peer what this node takes, when that is new to it.
    fn state_terms(&mut self, id: LinkId) {
        let terms = self.terms(id);
        let longest = self.longest(id);
        if let Some(link) = self.links.get_mut(&id)
            && let Stage::Open(open) = &mut link.stage
            && open.ours.as_ref() != Some(&terms)
        {
            open.ours = Some(terms.clone());
            link.tell_driver(Out::Longest(id, longest));
            self.hand(id, &Frame::Terms(terms));
        }
    }

    /// Ends a connection from this side. Whoever proved no key is told no
    /// cause, and neither is a peer that is not to be sent anything.
    fn close(&mut self, id: LinkId, why: Closing) {
        let is_open = matches!(
            self.links.get(&id).map(|link| &link.stage),
            Some(Stage::Open(_))
        );
        let told = if is_open && why != Closing::Withdrawn {
            why
        } else {
            Closing::Refused
        };
        self.end(id, why, told);
    }

    /// What waits for the connection is dropped with it.
    fn end(&mut self, id: LinkId, why: Closing, told: Closing) {
        if self.links.contains_key(&id) {
            self.closings.push(Out::Close(id, told));
            self.gone(id, Some(why));
        }
    }

    /// The driver found that a connection is gone.
    pub fn closed(&mut self, id: LinkId, now: u64) {
        self.now = now;
        self.gone(id, None);
    }

    /// The driver could not read a frame, for the reason given.
    pub fn broke(&mut self, id: LinkId, why: Closing, now: u64) {
        self.now = now;
        self.close(id, why);
    }

    /// The driver took the oldest frame of a channel that was not yet taken,
    /// and is about to write it. It says so before the first byte leaves, so
    /// an answer is counted as given before the peer can ask again.
    pub fn sent(&mut self, id: LinkId, channel: Channel) {
        if let Some(link) = self.links.get_mut(&id) {
            link.taken(channel);
        }
    }

    /// The driver has `bytes` bytes of a frame that is not whole yet. It says
    /// so now and then while a long one arrives, since that may be an answer.
    /// A peer that proved no key gets no more time by it.
    pub fn moved(&mut self, id: LinkId, channel: Channel, bytes: usize, now: u64) {
        if let Some(link) = self.links.get_mut(&id)
            && matches!(link.stage, Stage::Open(_))
        {
            link.came(channel, bytes, false, now);
        }
    }

    /// A whole frame of a channel waits for its turn at the driver. It may be
    /// the answer or the proof, and then what is late is this node, and not
    /// the peer.
    pub fn waits(&mut self, id: LinkId, channel: Channel, now: u64) {
        if let Some(link) = self.links.get_mut(&id) {
            link.is_here(channel, now);
            link.since = now;
        }
    }

    fn gone(&mut self, id: LinkId, why: Option<Closing>) {
        let trusted = self.is_trusted(id);
        let Some(link) = self.links.remove(&id) else {
            return;
        };
        self.places.leave(id, link.origin);
        let mut dialed = None;
        let peer = match link.stage {
            Stage::Open(open) => {
                // NOTE(ts): an untrusted one can come back with a new key.
                if !trusted {
                    self.meters.forget(&open.key);
                }
                if self.open.get(&open.key) == Some(&id) {
                    self.open.remove(&open.key);
                }
                if self.named.contains_key(&open.key) {
                    self.lost.insert(open.key, link.binding);
                }
                if trusted && self.stopped.is_none() {
                    self.saw.insert(open.key);
                }
                for (ask, pending) in open.pending {
                    if matches!(pending.what, Awaited::Program) {
                        self.events.push(Event::Answered {
                            peer: open.key,
                            ask,
                            outcome: None,
                        });
                    }
                }
                Some(open.key)
            }
            Stage::Dialed(peer) => {
                dialed = Some(peer);
                None
            }
            Stage::Listening => None,
        };
        self.events.push(Event::Closed {
            link: id,
            peer,
            dialed,
            why,
        });
    }

    /// Takes one frame that arrived on a channel. The first of a connection
    /// comes on [`Channel::First`], and none on another before
    /// [`Out::Ready`].
    pub fn received(&mut self, id: LinkId, channel: Channel, bytes: &[u8], now: u64) {
        self.now = now;
        if self.stopped.is_some() || !self.links.contains_key(&id) {
            return;
        }
        if bytes.len() > self.longest(id) {
            return self.close(id, Closing::TooLong);
        }
        let Some(link) = self.links.get_mut(&id) else {
            return;
        };
        let frame = Frame::decode(bytes);
        let peer = match &link.stage {
            Stage::Open(open) if channel != Channel::First && open.terms.is_none() => {
                return self.close(id, Closing::Garbage);
            }
            Stage::Open(open) => open.key,
            Stage::Listening | Stage::Dialed(_) if channel != Channel::First => {
                return self.close(id, Closing::Refused);
            }
            Stage::Listening | Stage::Dialed(_) => {
                let (end, binding) = (link.end, link.binding);
                // NOTE(ts): who it says it is comes first, since that costs
                // less to look up than a proof does to check.
                let proof = matches!(&frame, Ok(Frame::Hello(hello)) if self.expects(id, hello))
                    .then(|| Proved::read(bytes, end.other(), &binding))
                    .flatten();
                return match proof {
                    Some(proof) => self.proved(id, proof, now),
                    None => self.close(id, Closing::Refused),
                };
            }
        };
        link.count(bytes.len());
        if let Ok(Frame::Hearing(came)) = frame {
            // NOTE(ts): it is no longer here, and counts for no channel.
            link.is_heard(&came, now);
            return link.is_gone(channel);
        }
        link.came(channel, bytes.len(), true, now);
        self.journal.hold();
        match frame {
            Ok(Frame::Hello(_) | Frame::Terms(_)) if channel != Channel::First => {
                self.close(id, Closing::Garbage);
            }
            Ok(Frame::Part { left, bytes }) => {
                self.take_part((id, channel), &peer, left, bytes);
            }
            Ok(frame) => self.take_frame((id, channel), &peer, frame),
            Err(_) => self.close(id, Closing::Garbage),
        }
    }

    /// Adds a part to those before it, and takes the message when it is
    /// whole.
    fn take_part(
        &mut self,
        (id, channel): (LinkId, Channel),
        peer: &PublicKey,
        left: u64,
        bytes: Vec<u8>,
    ) {
        let (most, now) = (self.longest_whole(id), self.now);
        let Some(open) = self.opened(id) else {
            return;
        };
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let mut partial = match open.partial.of_mut(channel).take() {
            Some(partial) if partial.left != size.saturating_add(left) => {
                return self.close(id, Closing::Garbage);
            }
            Some(partial) => partial,
            None => Partial {
                bytes: Vec::new(),
                left: 0,
                start: Start::Unread,
            },
        };
        partial.left = size.saturating_add(left);
        let held = partial.size().saturating_add(open.held_besides(channel));
        if usize::try_from(held).map_or(most < usize::MAX, |held| held > most) {
            return self.close(id, Closing::TooLong);
        }
        // NOTE(ts): there is an end to a message, since each part has a byte
        // at the least.
        if bytes.is_empty() {
            return self.close(id, Closing::Garbage);
        }
        // NOTE(ts): a list that grows by itself can have room for twice what it
        // holds, and no more is to come than was said.
        let more = u64::try_from(partial.bytes.len()).unwrap_or(u64::MAX);
        let more = usize::try_from(more.max(size).min(partial.left)).unwrap_or(usize::MAX);
        if partial.bytes.capacity() < partial.bytes.len().saturating_add(bytes.len()) {
            partial.bytes.reserve_exact(more);
        }
        partial.bytes.extend(bytes);
        partial.left = left;
        if partial.start == Start::Unread {
            partial.start = Start::of(&partial.bytes);
            // NOTE(ts): the last answer is a short one, and may come always.
            if let Start::Answer(ask) = partial.start
                && partial.size() > u64::try_from(OVERHEAD).unwrap_or(u64::MAX)
                && open.is_past_enough(ask, most)
            {
                return self.close(id, Closing::Unasked);
            }
        }
        if let Start::Answer(ask) = partial.start {
            if !open.pending.contains_key(&ask) {
                return self.close(id, Closing::Unasked);
            }
            open.is_answered(ask, now);
        }
        if left > 0 {
            *open.partial.of_mut(channel) = Some(partial);
            return;
        }
        let whole = partial.bytes;
        if let Some(link) = self.links.get_mut(&id)
            && link.is_whole(whole.len(), most)
        {
            self.say_what_came(id);
        }
        match Frame::decode_whole(whole) {
            Ok(frame @ (Frame::Ask { .. } | Frame::Answer { .. } | Frame::Tell { .. })) => {
                self.take_frame((id, channel), peer, frame);
            }
            _ => self.close(id, Closing::Garbage),
        }
    }

    fn take_frame(&mut self, (id, came): (LinkId, Channel), peer: &PublicKey, frame: Frame) {
        match frame {
            Frame::Hello(_) | Frame::Part { .. } => self.close(id, Closing::Garbage),
            Frame::Terms(mut terms) => {
                // NOTE(ts): it is looked up in for each thing that is sent.
                terms.kinds.sort_unstable();
                terms.kinds.dedup();
                terms.kinds.shrink_to_fit();
                if let Some(open) = self.opened(id)
                    && open.terms.replace(terms).is_none()
                    && let Some(link) = self.links.get_mut(&id)
                {
                    link.tell_driver(Out::Ready(id));
                    self.loud.insert(id);
                }
            }
            Frame::Ask {
                id: ask,
                kind,
                body,
            } => self.answer((id, came), peer, ask, &kind, body),
            Frame::Answer { id: ask, outcome } => self.answered(id, peer, ask, outcome),
            Frame::Tell { kind, body } => {
                if self.meters.pass(&kind, peer, self.now).is_err() {
                    return;
                }
                if kind == kind::REMOVAL {
                    self.take_removal(id, &body);
                } else {
                    // NOTE(ts): a failure of the journal shows at the flush.
                    self.handle(&kind, peer, &body);
                }
            }
            Frame::Enough(ask) => self.end_run(id, ask),
            Frame::Took { ask, space } => {
                let (now, most) = (self.now, self.options.run_wait_ms);
                let (reply, run_bytes) = (self.options.reply_bytes, self.options.run_bytes);
                let longest = self.links.get(&id).map_or(0, Link::reply_most);
                if let Some(open) = self.opened(id) {
                    open.pace.took(ask, now, most);
                    if let Some(run) = open.runs.get_mut(&ask) {
                        let space = usize::try_from(space).unwrap_or(usize::MAX);
                        let own = open.pace.length(space, reply, most);
                        run.to.space = own.min(run_bytes.max(reply)).min(longest);
                    }
                }
            }
            Frame::Hearing(_) | Frame::Unknown(_) => {}
        }
    }

    fn answer(
        &mut self,
        (id, came): (LinkId, Channel),
        peer: &PublicKey,
        ask: u64,
        kind: &str,
        body: Vec<u8>,
    ) {
        let (kind, is_run) = match kind {
            kind::RUN => (kind::WALK, true),
            kind => (kind, false),
        };
        let is_known = matches!(kind, kind::WALK | kind::NEWS) || self.handlers.contains_key(kind);
        let place = if is_known { kind } else { UNKNOWN };
        let Some(link) = self.links.get(&id) else {
            return;
        };
        // NOTE(ts): a peer that keeps to what it was told has at most this
        // many answers of a kind on their way, and one more ask means it does
        // not.
        if link.answers(place) >= self.options.asks {
            return self.close(id, Closing::TooMany);
        }
        // NOTE(ts): the number says what is enough, so no two of them have one.
        if kind == kind::WALK
            && let Stage::Open(open) = &link.stage
            && open.runs.contains_key(&ask)
        {
            return self.close(id, Closing::Garbage);
        }
        let space = self.options.reply_bytes.min(link.reply_bytes());
        if let Err(wait) = self.meters.pass(kind, peer, self.now) {
            return self.put_answer(id, (kind, place), ask, Outcome::Later(wait));
        }
        let given = match kind {
            kind::WALK => match Ask::root_of(&body) {
                Ok(root) => {
                    let to = Replies {
                        root,
                        is_run,
                        channel: self.options.channel(kind),
                        is_first: true,
                        came,
                        space,
                    };
                    let turn = Turn::Reply(Serving::new(body, space));
                    return self.work_on(id, peer, ask, Run { turn, to });
                }
                Err(_) => Ok(Some(Reply::Nothing.encode())),
            },
            kind::NEWS => {
                self.hear(id, &body);
                Ok(Some(Vec::new()))
            }
            kind => self.handle(kind, peer, &body).transpose(),
        };
        let outcome = match given {
            // NOTE(ts): the journal failed, and the flush will say so.
            Err(_) => return,
            Ok(None) => Outcome::UnknownKind,
            Ok(Some(body)) => Outcome::Body(body),
        };
        let now = self.now;
        if matches!(outcome, Outcome::Body(_))
            && let Some(open) = self.opened(id)
        {
            open.served = now;
        }
        self.put_answer(id, (kind, place), ask, outcome);
    }

    fn put_answer(&mut self, id: LinkId, (kind, place): (&str, &str), ask: u64, outcome: Outcome) {
        let Some(link) = self.links.get_mut(&id) else {
            return;
        };
        let frame = answer_for(link, ask, outcome).0;
        let channel = self.options.channel_of_answer(kind, frame.len());
        link.put(channel, place, frame, Sent::Answer(ask));
    }

    /// Goes on with an ask of a walk for one slice. It is noted for its next turn
    /// while the reply is not whole, or when more follows on it.
    fn work_on(&mut self, id: LinkId, peer: &PublicKey, ask: u64, run: Run) {
        let Run { turn, to } = run;
        let serving = match turn {
            Turn::Reply(serving) => serving,
            Turn::Next(on) => Serving::next(on, to.space),
        };
        if serving.is_new() {
            // NOTE(ts): what this node becomes sure of while it works on the
            // reply may be missing in it, so that is news to the peer.
            self.answered_walk(id, to.root);
        }
        let work = self.options.serve_work;
        let served = self.node.serve_some(peer, serving, work);
        match self.or_stop(served) {
            Some(Slice::More(serving)) => {
                if let Some(open) = self.opened(id) {
                    let turn = Turn::Reply(serving);
                    open.runs.insert(ask, Run { turn, to });
                }
            }
            Some(Slice::Done(reply, next)) => self.give_reply((id, ask), to, reply, next),
            None => {}
        }
    }

    /// Gives a reply of a walk, on the channel of those before it.
    fn give_reply(
        &mut self,
        (id, ask): (LinkId, u64),
        to: Replies,
        reply: Vec<u8>,
        next: Option<Box<Onward>>,
    ) {
        let now = self.now;
        if let Some(open) = self.opened(id) {
            open.served = now;
        }
        let next = next.filter(|_| to.is_run);
        let outcome = match &next {
            Some(next) => Outcome::Run {
                next: next.digest(),
                reply,
            },
            None => Outcome::Body(reply),
        };
        let Some(link) = self.links.get_mut(&id) else {
            return;
        };
        let (frame, is_given) = answer_for(link, ask, outcome);
        let own = self.options.channel_of_answer(kind::WALK, frame.len());
        let channel = if to.is_first { own } else { to.channel };
        // NOTE(ts): a long one would hold up the short ones there, and on a
        // channel of its own it could overtake those before it.
        if own == Channel::Bulk && channel != Channel::Bulk {
            return self.put_last(id, ask, channel, Outcome::Over);
        }
        let next = next.filter(|_| is_given);
        let what = if next.is_some() {
            Sent::Reply(ask)
        } else {
            Sent::Answer(ask)
        };
        let (bytes, most) = (frame.len(), self.options.run_wait_ms);
        let whole = link.whole_bytes();
        link.put(channel, kind::WALK, frame, what);
        if let Some(next) = next
            && let Some(open) = self.opened(id)
        {
            let to = Replies {
                channel,
                is_first: false,
                ..to
            };
            let turn = Turn::Next(next);
            open.runs.insert(ask, Run { turn, to });
            open.pace.gives(ask, bytes, now, most, whole);
        }
    }

    /// Whether the next frame of a channel may be handed over now. While the
    /// asks that are worked on hold much, it waits at the driver, see
    /// [`Hub::waits`]. A frame on [`Channel::First`] waits only for an ask that
    /// came there. So of one peer no more is worked on than two of its longest
    /// asks. A run that waits to go on holds its ask besides, and the limit of
    /// [`kind::WALK`] says how many there are.
    #[must_use]
    pub fn takes(&self, id: LinkId, channel: Channel) -> bool {
        let stage = self.links.get(&id).map(|link| &link.stage);
        match stage {
            Some(Stage::Open(open)) => open.takes(channel, self.options.frame_bytes),
            _ => true,
        }
    }

    /// How long the line of a connection takes there and back now, with what
    /// waits in its queues. A driver that knows says it before it hands over
    /// what arrived. See [`Options::run_wait_ms`].
    pub fn line(&mut self, id: LinkId, millis: u64) {
        if let Some(open) = self.opened(id) {
            open.pace.takes(millis);
        }
    }

    /// Whether an ask of a walk waits for a turn of this connection: it is not
    /// answered yet, or the peer takes more without asking and the driver has
    /// room for it. A driver asks this after each [`Hub::sent`] and each turn,
    /// and gives it a turn as it does to a frame that arrived.
    #[must_use]
    pub fn goes_on(&self, id: LinkId) -> bool {
        let link = self.links.get(&id);
        let (ahead, most) = (self.options.ahead_bytes, self.options.run_wait_ms);
        link.is_some_and(|link| link.next_run(ahead, most).is_some())
    }

    /// Works on one of the asks of a peer, in turn, for as much as
    /// [`Options::serve_work`] says.
    pub fn go_on_with(&mut self, id: LinkId, now: u64) {
        self.now = now;
        let (ahead, most) = (self.options.ahead_bytes, self.options.run_wait_ms);
        let link = self.links.get(&id);
        let Some(ask) = link.and_then(|link| link.next_run(ahead, most)) else {
            return;
        };
        let Some(open) = self.opened(id) else {
            return;
        };
        let peer = open.key;
        open.ran = Some(ask);
        let Some(run) = open.runs.remove(&ask) else {
            return;
        };
        self.journal.hold();
        if matches!(run.turn, Turn::Next(_))
            && let Err(wait) = self.meters.pass(kind::WALK, &peer, now)
        {
            return self.put_last(id, ask, run.to.channel, Outcome::Later(wait));
        }
        self.work_on(id, &peer, ask, run);
    }

    /// The peer wants no more of a run, and says no more what it took of it. A
    /// reply of which some parts went is finished, and nothing goes after it.
    fn end_run(&mut self, id: LinkId, ask: u64) {
        let run = self.opened(id).and_then(|open| {
            open.pace.ends(ask);
            open.runs
                .extract_if(ask..=ask, |_, run| run.to.is_run)
                .next()
        });
        if let Some(link) = self.links.get_mut(&id) {
            let outcome = Outcome::Over;
            link.drop_replies(ask, &Frame::Answer { id: ask, outcome });
        }
        if let Some((_, run)) = run {
            self.put_last(id, ask, run.to.channel, Outcome::Over);
        }
    }

    fn put_last(&mut self, id: LinkId, ask: u64, channel: Channel, outcome: Outcome) {
        if let Some(link) = self.links.get_mut(&id) {
            let frame = Frame::Answer { id: ask, outcome }.encode();
            link.put(channel, kind::WALK, frame, Sent::Answer(ask));
        }
    }

    fn answered(&mut self, id: LinkId, peer: &PublicKey, ask: u64, outcome: Outcome) {
        let (now, most) = (self.now, self.longest_whole(id));
        let Some(open) = self.opened(id) else {
            return;
        };
        open.is_answered(ask, now);
        if let Outcome::Run { reply, next } = outcome {
            if open.is_past_enough(ask, most) {
                return self.close(id, Closing::Unasked);
            }
            // NOTE(ts): one that is empty counts too, or no end would come of them.
            // It is no more than the source counts, which is the whole frame.
            open.count_reply(ask, reply.len().saturating_add(next.len()));
            return self.take_run(id, peer, ask, (reply, next));
        }
        // NOTE(ts): an answer that came twice, or to nothing.
        let Some(Pending { what, is_run, .. }) = open.take_ask(ask) else {
            return;
        };
        match what {
            Awaited::Nothing => {}
            Awaited::News(roots) => self.take_news_answer(id, roots, &outcome),
            Awaited::Walk(root) => match outcome {
                // NOTE(ts): one that brought something ends without a wait. One
                // that did not is as good as a refusal.
                Outcome::Over if is_run => self.ask_again(id, &root),
                Outcome::Over => {
                    self.take_walk(id, peer, root, Outcome::Later(0), None);
                }
                outcome => {
                    self.take_walk(id, peer, root, outcome, None);
                }
            },
            Awaited::Program => self.events.push(Event::Answered {
                peer: *peer,
                ask,
                outcome: Some(outcome),
            }),
        }
    }

    /// Takes a reply of a run. When this node cannot go on with what follows,
    /// it says so and asks for itself.
    fn take_run(
        &mut self,
        id: LinkId,
        peer: &PublicKey,
        ask: u64,
        (reply, next): (Vec<u8>, [u8; 32]),
    ) {
        let pending = self.opened(id).and_then(|open| open.pending.get_mut(&ask));
        let root = match pending {
            Some(Pending {
                what: Awaited::Walk(root),
                is_run,
                ..
            }) => {
                *is_run = true;
                *root
            }
            Some(Pending {
                what: Awaited::Nothing,
                ..
            })
            | None => return,
            Some(_) => return self.close(id, Closing::Garbage),
        };
        // NOTE(ts): only of one that gets the walk on. A source could send
        // others without end and read nothing of this.
        if self.take_walk(id, peer, root, Outcome::Body(reply), Some(next)) {
            self.disk.runs();
            let Options {
                reply_bytes,
                slow_ms,
                run_bytes,
                ..
            } = self.options;
            let wish = self.disk.wish(reply_bytes, slow_ms, run_bytes);
            let space = u64::try_from(wish).unwrap_or(u64::MAX);
            return self.hand(id, &Frame::Took { ask, space });
        }
        let pending = self.opened(id).and_then(|open| open.pending.get_mut(&ask));
        if let Some(pending) = pending {
            pending.what = Awaited::Nothing;
            if pending.since_enough.is_none() {
                pending.since_enough = Some(0);
                self.hand(id, &Frame::Enough(ask));
            }
        }
    }

    /// Takes on a new connection. `binding` names it to both of its ends and
    /// to nobody else. `origin` says where the other end is, if the driver
    /// can prove that. `dialed` is the key that must be at the other end,
    /// when this node dialed it.
    pub fn attach(
        &mut self,
        id: LinkId,
        binding: Binding,
        origin: Option<Origin>,
        dialed: Option<PublicKey>,
        now: u64,
    ) {
        self.now = now;
        let stage = dialed.map_or(Stage::Listening, Stage::Dialed);
        let end = if dialed.is_some() {
            End::Dialer
        } else {
            End::Listener
        };
        self.links
            .insert(id, Link::new(stage, binding, end, origin, self.now));
        if self.stopped.is_some() {
            self.close(id, Closing::Stopped);
        } else if let Some(peer) = dialed {
            match self.or_stop(self.is_shut_out(&peer)) {
                Some(true) => self.close(id, Closing::Withdrawn),
                Some(false) => self.greet(id, end, Some(&peer)),
                None => {}
            }
        } else {
            self.seat(id, origin);
        }
    }
}
