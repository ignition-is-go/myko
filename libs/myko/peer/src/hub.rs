//! One node and all of its connections.

mod link;
mod open;
mod walks;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use myko_entry::{PublicKey, Root, Signer, WallTime};
use myko_journal::{Journal, JournalError};
use myko_node::{Build, Env, Identity, Node, Taken};

use crate::{
    frame::{Binding, End, Frame, Front, Outcome, Terms},
    held::Held,
    options::Options,
};
use link::{Awaited, Link, Pending, Stage};

/// The names of what two nodes ask and tell each other. A node says which it
/// knows. An ask of any other is answered with [`Outcome::UnknownKind`], and
/// a message of any other is passed over.
pub mod kind {
    /// A walk: [`myko_entry::Ask`], answered with [`myko_entry::Reply`].
    pub const WALK: &str = "myko/walk/1";
    /// Which roots changed at the sender. Answered when it is taken in.
    pub const NEWS: &str = "myko/news/1";
    /// Kept for the votes of a strict commit. Not built.
    pub const VOTE: &str = "myko/vote/1";
    /// Kept for sessions. Not built.
    pub const SESSION: &str = "myko/session/1";
    /// Kept for values that are never stored. Not built.
    pub const LIVE: &str = "myko/live/1";
}

/// One connection, as the driver counts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LinkId(pub u64);

/// Why a connection is closed. Its text is what the other end is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Closing {
    /// It proved no key, another key than the one dialed, or a key that is
    /// not let in. It is not told which.
    #[error("refused")]
    Refused,
    #[error("busy")]
    Busy,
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
    #[error("no answer in time")]
    Silent,
    /// This node's journal failed.
    #[error("this node stopped because its journal failed")]
    Stopped,
    #[error("leaving")]
    Leaving,
}

/// What the driver is to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    Send(LinkId, Vec<u8>),
    /// Close the connection, and give the text of this to the other end.
    /// Nothing sent on it before needs to arrive.
    Close(LinkId, Closing),
}

/// What the program may want to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The peer proved this key.
    Opened { link: LinkId, peer: PublicKey },
    /// A connection is gone. `peer` is `None` when it proved no key, and
    /// `why` is `None` when the other end or the network closed it.
    Closed {
        link: LinkId,
        peer: Option<PublicKey>,
        why: Option<Closing>,
    },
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

/// Answers one kind of ask, or hears one kind of message, whose answer is
/// dropped. What it writes to the node is stored before its answer leaves.
pub type Handler<J, S> =
    Box<dyn FnMut(&mut Node<Held<J>, S>, &PublicKey, &[u8]) -> Result<Vec<u8>, JournalError>>;

/// What the hub knows of a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    pub key: PublicKey,
    /// The open connection, if there is one.
    pub link: Option<LinkId>,
    /// Whether it was named with [`Hub::name`].
    pub named: bool,
    /// When it was last connected, by the node's clock.
    pub last_seen: Option<WallTime>,
    /// The frames and bytes of this connection, both ways.
    pub sent: (u64, u64),
    pub received: (u64, u64),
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
    named: BTreeMap<PublicKey, About>,
    links: BTreeMap<LinkId, Link>,
    /// The one open connection with each peer.
    open: BTreeMap<PublicKey, LinkId>,
    /// The last connection that is gone, of each named peer.
    lost: BTreeMap<PublicKey, Binding>,
    handlers: BTreeMap<String, Handler<J, S>>,
    /// Roots of which something was stored without an entry.
    noted: BTreeSet<Root>,
    /// How far this node is with a root. Made again when the root changes.
    fronts: BTreeMap<Root, Front>,
    /// Counts the times each root got an entry.
    changes: BTreeMap<Root, u64>,
    /// Counts the times what this node wants may have changed.
    wants: u64,
    saw: BTreeSet<PublicKey>,
    seen_at: u64,
    out: Vec<Out>,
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
        let (held, journal) = Held::pair(journal);
        let node = Node::open(identity, held, build, env)?;
        journal.take_stored();
        Ok(Self {
            node,
            journal,
            options,
            run,
            now: 0,
            named: BTreeMap::new(),
            links: BTreeMap::new(),
            open: BTreeMap::new(),
            lost: BTreeMap::new(),
            handlers: BTreeMap::new(),
            noted: BTreeSet::new(),
            fronts: BTreeMap::new(),
            changes: BTreeMap::new(),
            wants: 0,
            saw: BTreeSet::new(),
            seen_at: 0,
            out: Vec::new(),
            events: Vec::new(),
            stopped: None,
        })
    }

    #[must_use]
    pub const fn node(&self) -> &Node<Held<J>, S> {
        &self.node
    }

    #[must_use]
    pub const fn options(&self) -> &Options {
        &self.options
    }

    /// Why the node stopped, if it did.
    #[must_use]
    pub const fn stopped(&self) -> Option<&JournalError> {
        self.stopped.as_ref()
    }

    /// Names a peer: it is let in whatever [`Options::admit`] says, and is
    /// asked about these roots.
    pub fn name(&mut self, peer: PublicKey, about: About) {
        self.named.insert(peer, about);
        self.walk_all_of(&peer);
    }

    /// Takes the name back and closes the connection.
    pub fn forget(&mut self, peer: &PublicKey) {
        self.named.remove(peer);
        self.lost.remove(peer);
        if let Some(link) = self.open.get(peer) {
            self.close(*link, Closing::Leaving);
        }
    }

    /// Answers asks and hears messages of one more kind. Peers are told when
    /// they connect, so call it before the first one does.
    pub fn on(&mut self, kind: &str, handler: Handler<J, S>) {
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
        if let Some(error) = self.journal.failed() {
            self.stop(error.clone());
            return Err(Stopped(error));
        }
        Ok(given)
    }

    /// Runs work of the program's own on the node, and notes what it stored.
    fn work<T>(&mut self, work: impl FnOnce(&mut Node<Held<J>, S>) -> T) -> T {
        let before = self.journal.take_stored();
        let given = work(&mut self.node);
        let after = self.journal.take_stored();
        // NOTE(ts): a walk that is under way took what was wanted before, so
        // its next reply would be read against the wrong wants.
        if after.notes {
            self.wants = self.wants.wrapping_add(1);
            self.noted.extend(self.node.roots());
            self.walk_everything();
        }
        self.heed(&before.chains);
        self.heed(&after.chains);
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
    #[must_use]
    pub fn peers(&self) -> Vec<Peer> {
        let seen = self.node.last_seen();
        let keys: BTreeSet<_> = self
            .named
            .keys()
            .chain(self.open.keys())
            .chain(seen.keys())
            .copied()
            .collect();
        keys.into_iter()
            .map(|key| {
                let link = self.open.get(&key).copied();
                let counts = link.and_then(|link| self.links.get(&link));
                Peer {
                    key,
                    link,
                    named: self.named.contains_key(&key),
                    last_seen: seen.get(&key).copied(),
                    sent: counts.map_or((0, 0), |link| link.sent),
                    received: counts.map_or((0, 0), |link| link.received),
                }
            })
            .collect()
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

    /// Notes that something of these chains was stored.
    fn heed(&mut self, chains: &BTreeSet<myko_entry::ChainId>) {
        let roots: BTreeSet<Root> = chains
            .iter()
            .filter_map(|chain| self.node.root_of(chain))
            .collect();
        for root in roots {
            self.changed(root, true);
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

    /// Stores what was written, and gives out what may leave now.
    pub fn release(&mut self, now: u64) -> Released {
        self.now = now;
        if self.stopped.is_none() {
            self.note_seen();
            if self.store().is_ok() {
                let stored = self.journal.take_stored();
                self.heed(&stored.chains);
                self.pump();
            }
        }
        // NOTE(ts): asking reads the node and may read the journal.
        if self.stopped.is_none()
            && let Some(error) = self.journal.failed()
        {
            self.stop(error);
        }
        Released {
            out: std::mem::take(&mut self.out),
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
        let late = |since: u64, limit: u64| limit > 0 && now.saturating_sub(since) >= limit;
        let mut silent = Vec::new();
        for (id, link) in &self.links {
            match &link.stage {
                Stage::Open(open) => {
                    let first = open.pending.values().map(|pending| pending.at).min();
                    if first.is_some_and(|at| late(at, self.options.answer_ms)) {
                        silent.push(*id);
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
        if late(self.seen_at, self.options.seen_ms) {
            self.seen_at = now;
            let open: Vec<_> = self.open.iter().map(|(key, link)| (*key, *link)).collect();
            for (key, link) in open {
                self.see(key, link);
            }
        }
        self.journal.hold();
        self.node.expire().ok();
        if self.options.refresh_ms > 0 {
            self.refresh(now);
        }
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
    /// peer is not connected, does not know the kind, takes no frame of this
    /// length or has as many asks open as it allows.
    pub fn ask(&mut self, peer: &PublicKey, kind: &str, body: Vec<u8>) -> Option<u64> {
        let link = *self.open.get(peer)?;
        self.put_ask(link, kind, body, Awaited::Program)
    }

    /// Tells a peer something that wants no answer. Answers whether it was
    /// taken: not when the peer is not connected, does not know the kind or
    /// has too much waiting already. What is taken is lost when the
    /// connection is cut.
    pub fn tell(&mut self, peer: &PublicKey, kind: &str, body: Vec<u8>) -> bool {
        let Some(id) = self.open.get(peer).copied() else {
            return false;
        };
        let most = self.options.tell_bytes;
        let Some(link) = self.links.get_mut(&id) else {
            return false;
        };
        let size = body.len().saturating_add(kind.len());
        let told = link.told.saturating_add(size);
        if !link.knows(kind) || told > most || !link.takes(size) {
            return false;
        }
        let frame = Frame::Tell {
            kind: kind.to_owned(),
            body,
        };
        self.send(id, &frame, size);
        true
    }

    fn send(&mut self, id: LinkId, frame: &Frame, told: usize) {
        let Some(link) = self.links.get_mut(&id) else {
            return;
        };
        let bytes = frame.encode();
        link.put(matches!(frame, Frame::Answer { .. }), told, bytes.len());
        self.out.push(Out::Send(id, bytes));
    }

    fn put_ask(&mut self, id: LinkId, kind: &str, body: Vec<u8>, what: Awaited) -> Option<u64> {
        let most = self.options.asks;
        let link = self.links.get_mut(&id)?;
        if !link.knows(kind) || !link.takes(body.len()) || link.room(most) == 0 {
            return None;
        }
        let Stage::Open(open) = &mut link.stage else {
            return None;
        };
        let ask = open.next;
        open.next = open.next.wrapping_add(1);
        open.pending.insert(ask, Pending { what, at: self.now });
        let frame = Frame::Ask {
            id: ask,
            kind: kind.to_owned(),
            body,
        };
        self.send(id, &frame, 0);
        Some(ask)
    }

    /// Whether a peer is named here or may read something here.
    fn is_trusted(&self, link: LinkId) -> bool {
        self.links.get(&link).is_some_and(|link| match &link.stage {
            Stage::Open(open) => !open.reads.is_empty() || self.named.contains_key(&open.key),
            Stage::Listening | Stage::Dialed(_) => false,
        })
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

    fn terms(&self, id: LinkId) -> Terms {
        let size = |size: usize| u64::try_from(size).unwrap_or(u64::MAX);
        Terms {
            frame_bytes: size(self.longest(id)),
            reply_bytes: size(self.options.reply_bytes),
            asks: size(self.options.asks),
            kinds: [kind::WALK, kind::NEWS]
                .into_iter()
                .map(str::to_owned)
                .chain(self.handlers.keys().cloned())
                .collect(),
        }
    }

    /// Tells a peer what this node takes, when that is new to it.
    fn state_terms(&mut self, id: LinkId) {
        let terms = self.terms(id);
        if let Some(Link {
            stage: Stage::Open(open),
            ..
        }) = self.links.get_mut(&id)
            && open.ours.as_ref() != Some(&terms)
        {
            open.ours = Some(terms.clone());
            self.send(id, &Frame::Terms(terms), 0);
        }
    }

    /// Ends a connection from this side.
    fn close(&mut self, id: LinkId, why: Closing) {
        self.out
            .retain(|out| !matches!(out, Out::Send(link, _) if *link == id));
        if self.links.contains_key(&id) {
            self.out.push(Out::Close(id, why));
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

    /// The driver took the oldest frame of a connection that was not yet
    /// taken, and is about to write it. It says so before the first byte
    /// leaves, so an answer is counted as given before the peer can ask
    /// again.
    pub fn sent(&mut self, id: LinkId) {
        if let Some(link) = self.links.get_mut(&id) {
            link.taken();
        }
    }

    fn gone(&mut self, id: LinkId, why: Option<Closing>) {
        let trusted = self.is_trusted(id);
        let Some(link) = self.links.remove(&id) else {
            return;
        };
        let peer = match link.stage {
            Stage::Open(open) => {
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
            Stage::Listening | Stage::Dialed(_) => None,
        };
        self.events.push(Event::Closed {
            link: id,
            peer,
            why,
        });
    }

    /// Takes one frame that arrived.
    pub fn received(&mut self, id: LinkId, bytes: &[u8], now: u64) {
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
        link.count(bytes.len());
        let frame = Frame::decode(bytes);
        self.journal.hold();
        let peer = match &link.stage {
            Stage::Open(open) => open.key,
            Stage::Listening | Stage::Dialed(_) => {
                return match frame {
                    Ok(Frame::Hello(hello)) => self.meet(id, &hello),
                    _ => self.close(id, Closing::Refused),
                };
            }
        };
        match frame {
            Err(_) | Ok(Frame::Hello(_)) => self.close(id, Closing::Garbage),
            Ok(Frame::Terms(terms)) => {
                if let Stage::Open(open) = &mut link.stage {
                    open.terms = Some(terms);
                }
            }
            Ok(Frame::Ask {
                id: ask,
                kind,
                body,
            }) => self.answer(id, &peer, ask, &kind, &body),
            Ok(Frame::Answer { id: ask, outcome }) => self.answered(id, &peer, ask, outcome),
            Ok(Frame::Tell { kind, body }) => {
                // NOTE(ts): a failure of the journal shows at the flush.
                self.handle(&kind, &peer, &body);
            }
            Ok(Frame::Unknown(_)) => {}
        }
    }

    fn answer(&mut self, id: LinkId, peer: &PublicKey, ask: u64, kind: &str, body: &[u8]) {
        let most = self.options.asks;
        let Some(link) = self.links.get(&id) else {
            return;
        };
        // NOTE(ts): a peer that keeps to what it was told has at most this
        // many answers on their way, and one more ask means it does not.
        if link.answers() >= most {
            return self.close(id, Closing::TooMany);
        }
        let theirs = link.frame_bytes();
        let given = match kind {
            kind::WALK => {
                let space = self.options.reply_bytes.min(link.reply_bytes());
                self.node.serve(peer, body, space).map(Some)
            }
            kind::NEWS => {
                self.hear(id, body);
                Ok(Some(Vec::new()))
            }
            kind => self.handle(kind, peer, body).transpose(),
        };
        let outcome = match given {
            // NOTE(ts): the journal failed, and the flush will say so.
            Err(_) => return,
            Ok(None) => Outcome::UnknownKind,
            Ok(Some(body)) if link::fits(body.len(), theirs) => Outcome::Body(body),
            Ok(Some(body)) => Outcome::TooLong(u64::try_from(body.len()).unwrap_or(u64::MAX)),
        };
        self.send(id, &Frame::Answer { id: ask, outcome }, 0);
    }

    fn answered(&mut self, id: LinkId, peer: &PublicKey, ask: u64, outcome: Outcome) {
        let Some(Link {
            stage: Stage::Open(open),
            ..
        }) = self.links.get_mut(&id)
        else {
            return;
        };
        // NOTE(ts): an answer that came twice, or to nothing.
        let Some(pending) = open.pending.remove(&ask) else {
            return;
        };
        match pending.what {
            Awaited::News => {}
            Awaited::Walk(root) => self.take_walk(id, peer, root, outcome),
            Awaited::Program => self.events.push(Event::Answered {
                peer: *peer,
                ask,
                outcome: Some(outcome),
            }),
        }
    }

    /// Takes on a new connection. `binding` names it to both of its ends and
    /// to nobody else. `dialed` is the key that must be at the other end,
    /// when this node dialed it.
    pub fn attach(&mut self, id: LinkId, binding: Binding, dialed: Option<PublicKey>, now: u64) {
        self.now = now;
        let stage = dialed.map_or(Stage::Listening, Stage::Dialed);
        let end = if dialed.is_some() {
            End::Dialer
        } else {
            End::Listener
        };
        let strangers = self
            .links
            .values()
            .filter(|link| matches!(link.stage, Stage::Listening))
            .count();
        self.links
            .insert(id, Link::new(stage, binding, end, self.now));
        if self.stopped.is_some() {
            self.close(id, Closing::Stopped);
        } else if let Some(peer) = dialed {
            self.greet(id, end, Some(&peer));
        } else if strangers >= self.options.strangers {
            self.close(id, Closing::Busy);
        }
    }
}
