//! Hubs in one process, joined by queues that a test cuts, delays and fills.

#![allow(dead_code, clippy::missing_errors_doc)]

pub mod hand;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
    sync::Arc,
};

use myko_entry::{
    ChainId, Delivery, EntityRef, EntryId, FoundPrincipal, Keypair, Member, Millis, NodeId,
    NodeList, Part, PublicKey, Reply, Root, Sequence, Signer as _, Starts, Unverified, WallTime,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, NoteEdit, Record};
use myko_node::{Build, Clock, Entropy, Env, Identity, Node};
use myko_peer::{
    About, Channel, Closing, Each, Event, Frame, Held, Hub, LinkId, Options, Origin, Out, Released,
};
use myko_proof_slice::{EVERY_ROLE, note, relaxed};

pub type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub struct Dice(pub u64);

impl Dice {
    pub const fn roll(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    pub fn below(&mut self, bound: usize) -> usize {
        let bound = u64::try_from(bound).unwrap_or(u64::MAX).max(1);
        usize::try_from(self.roll().checked_rem(bound).unwrap_or(0)).unwrap_or(0)
    }

    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub fn pick<T: Clone>(&mut self, from: &[T]) -> Outcome<T> {
        let at = self.below(from.len());
        Ok(from.get(at).ok_or("nothing to pick from")?.clone())
    }
}

/// A disk that outlives its node and fails when it is told to.
#[derive(Clone, Default)]
pub struct Disk(pub Rc<RefCell<Platter>>);

#[derive(Default)]
pub struct Platter {
    pub journal: MemoryJournal,
    /// Writes that still work. `None` for all.
    pub left: Option<u32>,
    /// Every write that was stored: one each, whatever its size.
    pub writes: u64,
    /// Whether the write that fails is stored all the same.
    pub stores_failing: bool,
}

impl Platter {
    fn write(
        &mut self,
        write: impl FnOnce(&mut MemoryJournal) -> Result<(), JournalError>,
    ) -> Result<(), JournalError> {
        if self.left == Some(0) {
            if self.stores_failing {
                write(&mut self.journal)?;
            }
            return Err(JournalError("the disk is broken".into()));
        }
        self.left = self.left.map(|left| left.saturating_sub(1));
        self.writes = self.writes.saturating_add(1);
        write(&mut self.journal)
    }
}

impl Journal for Disk {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.0.borrow_mut().journal.start()
    }
    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        self.0
            .borrow_mut()
            .write(|journal| journal.commit_noted(batch, notes))
    }
    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.0.borrow().journal.notes()
    }
    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.0.borrow().journal.entry(id)
    }
    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.0.borrow().journal.at(chain, number)
    }
    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.0.borrow().journal.top(chain)
    }
    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.0.borrow().journal.chains()
    }
    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.0.borrow().journal.forks()
    }
    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.0.borrow().journal.set_aside()
    }
}

struct Hand(Rc<Cell<u64>>);

impl Clock for Hand {
    fn now(&self) -> WallTime {
        WallTime(self.0.get())
    }
}

struct Random(Dice);

impl Entropy for Random {
    fn fill(&mut self, bytes: &mut [u8]) {
        for chunk in bytes.chunks_mut(8) {
            for (into, from) in chunk.iter_mut().zip(self.0.roll().to_be_bytes()) {
                *into = from;
            }
        }
    }
}

pub type TestHub = Hub<Disk, Keypair>;
pub type TestNode = Node<Held<Disk>, Keypair>;

pub struct Seat {
    pub seed: [u8; 32],
    pub disk: Disk,
    pub hub: Option<TestHub>,
    pub options: Options,
    pub about: BTreeMap<PublicKey, About>,
    pub events: Vec<Event>,
}

/// A connection: its two ends, dialer first, and what is on its way to each.
pub type Queue = VecDeque<(u64, Vec<u8>)>;

pub struct Wire {
    pub ends: [usize; 2],
    /// The frames to each end on each channel, each with a number that grows.
    pub on_way: [Each<Queue>; 2],
    /// How many frames to each end the driver wrote before they arrive.
    pub written: [Each<usize>; 2],
    /// Whether each end said that the other channels may be read.
    pub is_ready: [bool; 2],
}

impl Wire {
    /// The channels with a frame that an end reads now, the one whose frame
    /// is the oldest first.
    pub fn readable(&self, end: usize) -> Vec<Channel> {
        let is_ready = self.is_ready.get(end).is_some_and(|is_ready| *is_ready);
        let mut readable: Vec<_> = Channel::ALL
            .into_iter()
            .filter(|channel| is_ready || *channel == Channel::First)
            .filter_map(|channel| Some((self.on_way.get(end)?.of(channel).front()?.0, channel)))
            .collect();
        readable.sort_unstable();
        readable.into_iter().map(|(_, channel)| channel).collect()
    }
}

/// The end that a frame goes to, and the frame with its channel.
pub type Taken = (usize, (Channel, Vec<u8>));

pub struct Net {
    pub clock: Rc<Cell<u64>>,
    pub seats: Vec<Seat>,
    pub wires: BTreeMap<LinkId, Wire>,
    pub next: u64,
    opened: u64,
    /// Frames delivered, by the kind that starts each.
    pub frames: BTreeMap<String, u64>,
    /// Why each connection was closed from this side, as the node knows it.
    pub closings: Vec<(LinkId, usize, Closing)>,
    /// Every byte string that left a hub, when kept.
    pub spy: Option<Vec<(usize, Vec<u8>)>>,
    /// Which channel is read next, when several have something. Without it
    /// frames arrive as they were sent.
    pub mix: Option<Dice>,
    sent: u64,
}

pub fn seed(name: &str) -> [u8; 32] {
    let mut dice = Dice(name.bytes().fold(7, |sum, byte| {
        sum.wrapping_mul(131).wrapping_add(u64::from(byte))
    }));
    let mut seed = [0; 32];
    for byte in &mut seed {
        *byte = u8::try_from(dice.below(256)).unwrap_or(0);
    }
    seed
}

fn above(id: &str, named: Option<&[u8]>) -> Option<EntityRef> {
    let named = named.and_then(|named| String::from_utf8(named.to_vec()).ok());
    let above = match &named {
        Some(named) => named,
        None => id.rsplit_once('/')?.0,
    };
    Some(EntityRef {
        ty: note(),
        id: above.into(),
    })
}

fn build() -> Build {
    Build::opaque()
        .reading("proof-slice-notes", 9)
        .contained(&note(), Some("in"), Arc::new(above))
}

pub fn options() -> Options {
    Options {
        // The queues of a test lose nothing, so a refresh would only hide
        // that something was not told.
        refresh_ms: 0,
        ..Options::default()
    }
}

impl Default for Net {
    fn default() -> Self {
        Self {
            clock: Rc::new(Cell::new(1000)),
            seats: Vec::new(),
            wires: BTreeMap::new(),
            next: 0,
            opened: 0,
            frames: BTreeMap::new(),
            closings: Vec::new(),
            spy: None,
            mix: None,
            sent: 0,
        }
    }
}

impl Net {
    pub fn add(&mut self, name: &str, options: Options) -> Outcome<usize> {
        let at = self.seats.len();
        self.seats.push(Seat {
            seed: seed(name),
            disk: Disk::default(),
            hub: None,
            options,
            about: BTreeMap::new(),
            events: Vec::new(),
        });
        self.start(at)?;
        Ok(at)
    }

    pub fn seat(&mut self, at: usize) -> Outcome<&mut Seat> {
        Ok(self.seats.get_mut(at).ok_or("no such seat")?)
    }

    pub fn key(&self, at: usize) -> Outcome<PublicKey> {
        let seat = self.seats.get(at).ok_or("no such seat")?;
        Ok(Keypair::from_seed(&seat.seed).public())
    }

    pub fn hub(&mut self, at: usize) -> Outcome<&mut TestHub> {
        Ok(self.seat(at)?.hub.as_mut().ok_or("the hub is down")?)
    }

    pub fn node(&self, at: usize) -> Outcome<&TestNode> {
        let seat = self.seats.get(at).ok_or("no such seat")?;
        Ok(seat.hub.as_ref().ok_or("the hub is down")?.node())
    }

    pub fn start(&mut self, at: usize) -> Outcome {
        self.opened = self.opened.wrapping_add(1);
        let mut run = [0; 16];
        let mut random = Random(Dice(self.opened.wrapping_mul(77)));
        random.fill(&mut run);
        let clock = Rc::clone(&self.clock);
        let seat = self.seat(at)?;
        let mut hub = Hub::open(
            Identity::first(Keypair::from_seed(&seat.seed)),
            seat.disk.clone(),
            build(),
            Env {
                clock: Box::new(Hand(clock)),
                entropy: Box::new(random),
            },
            seat.options.clone(),
            run,
        )?;
        for (peer, about) in &seat.about {
            hub.name(*peer, about.clone());
        }
        seat.hub = Some(hub);
        Ok(())
    }

    /// Kills a node: what it held in memory is gone, and so are its
    /// connections, as the others find out when they next hear of them.
    pub fn kill(&mut self, at: usize) -> Outcome {
        self.seat(at)?.hub = None;
        let mine: Vec<_> = self
            .wires
            .iter()
            .filter(|(_, wire)| wire.ends.contains(&at))
            .map(|(link, _)| *link)
            .collect();
        for link in mine {
            self.cut(link)?;
        }
        Ok(())
    }

    /// Cuts a connection. What is on its way is lost.
    pub fn cut(&mut self, link: LinkId) -> Outcome {
        if let Some(wire) = self.wires.remove(&link) {
            for end in wire.ends {
                let now = self.clock.get();
                if let Some(hub) = &mut self.seat(end)?.hub {
                    hub.closed(link, now);
                    self.release(end)?;
                }
            }
        }
        Ok(())
    }

    pub fn name(&mut self, at: usize, peer: usize, about: About) -> Outcome {
        let key = self.key(peer)?;
        self.seat(at)?.about.insert(key, about.clone());
        self.hub(at)?.name(key, about);
        self.release(at)
    }

    pub fn dial(&mut self, from: usize, to: usize) -> Outcome<LinkId> {
        let key = self.key(to)?;
        self.dial_as(from, to, key)
    }

    pub fn dial_as(&mut self, from: usize, to: usize, expected: PublicKey) -> Outcome<LinkId> {
        self.next = self.next.wrapping_add(1);
        let link = LinkId(self.next);
        let mut binding = [9; 32];
        for (into, byte) in binding.iter_mut().zip(self.next.to_be_bytes()) {
            *into = byte;
        }
        self.wires.insert(
            link,
            Wire {
                ends: [from, to],
                on_way: Default::default(),
                written: Default::default(),
                is_ready: [false; 2],
            },
        );
        let now = self.clock.get();
        let origin = |at: usize| Some(Origin([u8::try_from(at).unwrap_or(0); 32]));
        self.hub(to)?.attach(link, binding, origin(from), None, now);
        self.release(to)?;
        self.hub(from)?
            .attach(link, binding, origin(to), Some(expected), now);
        self.release(from)?;
        Ok(link)
    }

    /// Lets a hub give out what it has.
    ///
    /// Each of its connections has a turn for what the other end need not ask
    /// for.
    pub fn release(&mut self, at: usize) -> Outcome {
        let now = self.clock.get();
        let wires = self.wires.iter();
        let mine = wires.filter(|(_, wire)| wire.ends.contains(&at));
        let links: Vec<_> = mine.map(|(link, _)| *link).collect();
        let hub = self.hub(at)?;
        for link in links {
            if hub.goes_on(link) {
                hub.go_on_with(link, now);
            }
        }
        let Released { out, events } = self.hub(at)?.release(now);
        for event in &events {
            if let Event::Closed {
                link,
                why: Some(why),
                ..
            } = event
            {
                self.closings.push((*link, at, *why));
            }
        }
        self.seat(at)?.events.extend(events);
        self.check_stored(at, &out)?;
        let mut closed = Vec::new();
        for out in out {
            match out {
                Out::Send(link, channel, bytes) => {
                    if let Some(spy) = &mut self.spy {
                        spy.push((at, bytes.clone()));
                    }
                    if let Some(wire) = self.wires.get_mut(&link) {
                        let to = usize::from(wire.ends[0] == at);
                        if let Some(queues) = wire.on_way.get_mut(to) {
                            self.sent = self.sent.saturating_add(1);
                            queues.of_mut(channel).push_back((self.sent, bytes));
                        }
                    }
                }
                Out::Longest(..) => {}
                Out::Ready(link) => {
                    if let Some(wire) = self.wires.get_mut(&link) {
                        let own = usize::from(wire.ends[0] != at);
                        if let Some(is_ready) = wire.is_ready.get_mut(own) {
                            *is_ready = true;
                        }
                    }
                }
                Out::Close(link, _) => closed.push(link),
            }
        }
        for link in closed {
            self.cut(link)?;
        }
        Ok(())
    }

    /// Fails when a frame names an entry that this node holds and its disk
    /// does not, or that nobody here holds at all.
    fn check_stored(&self, at: usize, out: &[Out]) -> Outcome {
        let seat = self.seats.get(at).ok_or("no such seat")?;
        let disk = seat.disk.0.borrow();
        for out in out {
            let Out::Send(_, _, bytes) = out else {
                continue;
            };
            for id in ids_in(bytes) {
                let is_known = seat
                    .hub
                    .as_ref()
                    .is_some_and(|hub| matches!(hub.node().standing_of(&id), Ok(Some(_))));
                if is_known && disk.journal.entry(&id)?.is_none() {
                    return Err(format!("node {at} named {id} before it was stored").into());
                }
            }
            for id in given_in(bytes) {
                if disk.journal.entry(&id)?.is_none() {
                    return Err(format!("node {at} gave {id} before it was stored").into());
                }
            }
        }
        Ok(())
    }

    /// The queues with a frame in them, each with the end it goes to.
    pub fn ready(&self) -> Vec<(LinkId, usize)> {
        self.wires
            .iter()
            .flat_map(|(link, wire)| {
                (0..2)
                    .filter(|end| !wire.readable(*end).is_empty())
                    .map(|end| (*link, end))
            })
            .collect()
    }

    /// Takes the next frame to an end, of whichever channel is next, as a
    /// driver writes it.
    pub fn take(&mut self, link: LinkId, end: usize) -> Outcome<Option<Taken>> {
        let readable = self.wires.get(&link).map(|wire| wire.readable(end));
        let readable = readable.unwrap_or_default();
        let Some(first) = readable.first() else {
            return Ok(None);
        };
        let channel = match &mut self.mix {
            Some(dice) => dice.pick(&readable)?,
            None => *first,
        };
        self.take_of(link, end, channel)
    }

    pub fn take_of(
        &mut self,
        link: LinkId,
        end: usize,
        channel: Channel,
    ) -> Outcome<Option<Taken>> {
        let Some(wire) = self.wires.get_mut(&link) else {
            return Ok(None);
        };
        let queues = wire.on_way.get_mut(end);
        let Some((_, frame)) = queues.and_then(|queues| queues.of_mut(channel).pop_front()) else {
            return Ok(None);
        };
        let [dialer, listener] = wire.ends;
        let (to, from) = if end == 0 {
            (dialer, listener)
        } else {
            (listener, dialer)
        };
        let was_written = wire.written.get_mut(end).is_some_and(|written| {
            let written = written.of_mut(channel);
            let was = *written > 0;
            *written = written.saturating_sub(1);
            was
        });
        if !was_written && let Some(hub) = &mut self.seat(from)?.hub {
            hub.sent(link, channel);
            // The driver has room for more now.
            self.release(from)?;
        }
        Ok(Some((to, (channel, frame))))
    }

    /// Has the driver write the first `count` frames of a channel on their way
    /// to an end.
    pub fn written(&mut self, link: LinkId, end: usize, channel: Channel, count: usize) {
        let Some(wire) = self.wires.get_mut(&link) else {
            return;
        };
        let [dialer, listener] = wire.ends;
        let from = if end == 0 { listener } else { dialer };
        let Some(written) = wire.written.get_mut(end) else {
            return;
        };
        let written = written.of_mut(channel);
        let more = count.saturating_sub(*written);
        *written = count.max(*written);
        let seat = self.seats.get_mut(from);
        if let Some(hub) = seat.and_then(|seat| seat.hub.as_mut()) {
            for _ in 0..more {
                hub.sent(link, channel);
            }
        }
    }

    /// Hands a frame to a hub, without a release.
    pub fn hand(
        &mut self,
        link: LinkId,
        to: usize,
        (channel, frame): &(Channel, Vec<u8>),
    ) -> Outcome {
        let kind = frame
            .get(8..)
            .and_then(|rest| rest.get(..usize::from(*frame.get(7)?)))
            .map(|kind| String::from_utf8_lossy(kind).into_owned())
            .unwrap_or_default();
        let count = self.frames.entry(kind).or_default();
        *count = count.saturating_add(1);
        let now = self.clock.get();
        self.hub(to)?.received(link, *channel, frame, now);
        Ok(())
    }

    /// Delivers one frame. Answers whether there was one.
    pub fn step(&mut self, link: LinkId, end: usize) -> Outcome<bool> {
        let Some((to, frame)) = self.take(link, end)? else {
            return Ok(false);
        };
        self.hand(link, to, &frame)?;
        self.release(to)?;
        Ok(true)
    }

    /// Gives a turn to each hub that is not done with an ask. Answers whether
    /// there was one.
    pub fn work_on(&mut self) -> Outcome<bool> {
        let mut has_worked = false;
        for at in 0..self.seats.len() {
            let mine = self
                .wires
                .iter()
                .filter(|(_, wire)| wire.ends.contains(&at));
            let links: Vec<_> = mine.map(|(link, _)| *link).collect();
            let hub = self.seat(at)?.hub.as_ref();
            if hub.is_some_and(|hub| links.iter().any(|link| hub.goes_on(*link))) {
                self.release(at)?;
                has_worked = true;
            }
        }
        Ok(has_worked)
    }

    /// Delivers until nothing is on its way. Fails when that never happens.
    pub fn settle(&mut self) -> Outcome<u64> {
        let mut steps = 0_u64;
        loop {
            let ready = self.ready();
            if ready.is_empty() && !self.work_on()? {
                return Ok(steps);
            }
            for (link, end) in ready {
                self.step(link, end)?;
                steps = steps.saturating_add(1);
            }
            if steps > 200_000 {
                return Err("the hubs never fall silent".into());
            }
        }
    }

    /// Moves the clock and has every hub look at it.
    pub fn pass(&mut self, millis: u64) -> Outcome {
        self.clock.set(self.clock.get().saturating_add(millis));
        let now = self.clock.get();
        for at in 0..self.seats.len() {
            if let Some(hub) = &mut self.seat(at)?.hub {
                hub.tick(now);
                self.release(at)?;
            }
        }
        Ok(())
    }

    /// Runs work on a node that must not fail, and releases.
    pub fn local<T>(&mut self, at: usize, work: impl FnOnce(&mut TestNode) -> T) -> Outcome<T> {
        let given = self.hub(at)?.local(work)?;
        self.release(at)?;
        Ok(given)
    }

    pub fn member(&self, at: usize) -> Outcome<Member> {
        let key = self.key(at)?;
        Ok(Member {
            node: NodeId::of_first_key(&key),
            key,
            roles: EVERY_ROLE,
        })
    }

    /// Founds a principal on the first of `members`, and a project for it.
    /// Each of `members` copies all of both.
    pub fn found(&mut self, members: &[usize]) -> Outcome<(Root, Root)> {
        let first = *members.first().ok_or("no members")?;
        let list = members
            .iter()
            .map(|at| self.member(*at))
            .collect::<Outcome<Vec<_>>>()?;
        let founding = FoundPrincipal {
            nodes: NodeList::new(list)?,
            recovery: Vec::new(),
            undo_window: Millis(0),
        };
        let (owner, _) = self.local(first, |node| node.found_principal(founding))??;
        let (project, _) = self.local(first, |node| node.found_thing(owner, note()))??;
        let (owner, project) = (Root::Principal(owner), Root::Thing(project));
        for at in members {
            for root in [owner, project] {
                self.local(*at, |node| node.want(root, [Part::All]))??;
            }
        }
        Ok((owner, project))
    }

    pub fn write(&mut self, at: usize, root: Root, id: &str, value: &[u8]) -> Outcome<EntryId> {
        let draft = relaxed(id, "title", value)?;
        let entry = self.local(at, |node| node.write_seen(root, draft))??;
        Ok(entry.header().id())
    }

    /// What a node's disk holds, each entry with whether it is whole.
    pub fn stored(&self, at: usize) -> Outcome<BTreeSet<(EntryId, bool)>> {
        let seat = self.seats.get(at).ok_or("no such seat")?;
        let disk = seat.disk.0.borrow();
        Ok(disk
            .journal
            .records()
            .map(|record| {
                let is_whole = matches!(record.delivery(), Delivery::Full(_));
                (record.header().id(), is_whole)
            })
            .collect())
    }

    /// A node on a copy of what the disk of `at` holds.
    pub fn copy_of(&self, at: usize) -> Outcome<Node<MemoryJournal, Keypair>> {
        let seat = self.seats.get(at).ok_or("no such seat")?;
        let env = Env {
            clock: Box::new(Hand(Rc::clone(&self.clock))),
            entropy: Box::new(Random(Dice(77))),
        };
        let identity = Identity::first(Keypair::from_seed(&seat.seed));
        let journal = seat.disk.0.borrow().journal.clone();
        Ok(Node::open(identity, journal, build(), env)?)
    }

    pub fn frames_of(&self, kind: &str) -> u64 {
        self.frames.get(kind).copied().unwrap_or(0)
    }
}

/// The entries a frame names in the text of their ids.
pub fn ids_in(bytes: &[u8]) -> Vec<EntryId> {
    const TAG: &[u8] = b"entry-blake3:";
    let length = TAG.len().saturating_add(64);
    bytes
        .windows(length)
        .filter(|window| window.starts_with(TAG))
        .filter_map(|window| EntryId::parse(std::str::from_utf8(window).ok()?).ok())
        .collect()
}

/// The entries a frame carries in a reply of a walk.
pub fn given_in(bytes: &[u8]) -> Vec<EntryId> {
    let Ok(Frame::Answer {
        outcome: myko_peer::Outcome::Body(body) | myko_peer::Outcome::Run { reply: body, .. },
        ..
    }) = Frame::decode(bytes)
    else {
        return Vec::new();
    };
    let Ok(Reply::Entries { entries, .. } | Reply::Named { entries, .. }) = Reply::decode(&body)
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| Some(Unverified::decode(entry).ok()?.header().id()))
        .collect()
}

/// Two nodes of one owner, connected, with everything copied.
pub fn pair() -> Outcome<(Net, Root)> {
    group(2)
}

/// Nodes of one owner, each connected with each.
pub fn group(count: usize) -> Outcome<(Net, Root)> {
    let mut net = Net::default();
    let all: Vec<usize> = (0..count)
        .map(|at| net.add(&format!("server {at}"), options()))
        .collect::<Outcome<_>>()?;
    let (_, project) = net.found(&all)?;
    for one in &all {
        for other in &all {
            if one != other {
                net.name(*one, *other, About::Everything)?;
            }
        }
    }
    for one in &all {
        for other in all.iter().filter(|other| *other > one) {
            net.dial(*one, *other)?;
        }
    }
    net.settle()?;
    Ok((net, project))
}
