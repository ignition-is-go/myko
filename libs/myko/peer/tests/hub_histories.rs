//! Random histories of hubs whose walks run through one another.
//!
//! Three nodes of the owner, a node that acts for it, one with a grant and
//! two of a person with a grant write, state, remove and change what they
//! want, while frames are delivered in any order between connections.
//! Connections are cut, nodes are killed, disks fail with the write stored
//! or not, and news is lost, doubled and moved ahead of other frames.
//!
//! After each step no frame names an entry that its sender had not stored,
//! and no node calls an answer complete while it holds a header that hides
//! a change of it. At the end everything is connected again and delivered.
//! Then the owner's nodes hold the same, and every node is complete in what
//! it wants and may read, with no help from the clock.
//!
//! `MYKO_HISTORIES`, `MYKO_HISTORY_THREADS` and `MYKO_HISTORY_FROM` set how
//! many run, on how many threads and from which number.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{Dice, Net, Outcome, options};
use myko_entry::{
    Access, ActsFor, Authority, ChainId, Change, Content, Delivery, Edit, Entry, EntryId,
    FieldEdit, FieldEdits, FoundPrincipal, Grant, Holder, Millis, NodeId, NodeList, Opened, Part,
    Payload, PrincipalId, Removal, Removed, Root, Scope, Seen, Statement, Subject, WallTime,
};
use myko_journal::Journal as _;
use myko_node::{Draft, Verdict, WriteError};
use myko_peer::{About, Channel, LinkId, Options};
use myko_proof_slice::note;

const NOTES: [&str; 6] = ["x", "x/a", "x/a/b", "y", "y/a", "z"];
const SERVERS: [usize; 3] = [0, 1, 2];
const PHONE: usize = 3;
const GUEST: usize = 4;
const PERSONS: [usize; 2] = [5, 6];
const PARTIAL: [usize; 4] = [PHONE, GUEST, 5, 6];

#[derive(Debug, Default, Clone)]
struct Tally(BTreeMap<&'static str, u64>);

impl Tally {
    fn add(&mut self, what: &'static str, count: u64) {
        let sum = self.0.entry(what).or_default();
        *sum = sum.saturating_add(count);
    }
}

struct History {
    net: Net,
    dice: Dice,
    owner: Root,
    project: Root,
    person: PrincipalId,
    made: BTreeMap<EntryId, Entry>,
    trace: Vec<String>,
    /// A frame that comes twice is one ask more than the peer sent, so a
    /// history that doubles them has no fault to find in the count.
    doubles: bool,
}

fn content_of(entry: &Entry) -> Option<Content> {
    match entry.open().ok()? {
        Opened::Content(content) => Some(content),
        Opened::UnknownKind { .. } => None,
    }
}

fn entity(id: &str) -> Subject {
    Subject::Entity(id.into())
}

fn part_has(part: &Part, change: &Change) -> bool {
    match part {
        Part::All => true,
        Part::Of(scope) => scope.covers(&change.ty, &change.subject),
        _ => false,
    }
}

impl History {
    fn new(seed: u64) -> Outcome<Self> {
        let mut net = Net::default();
        let mut dice = Dice(seed);
        for name in ["a", "b", "c", "phone", "guest", "person", "tablet"] {
            let options = Options {
                reply_bytes: dice.pick(&[1, 600, 2000, 20_000, 262_144])?,
                asks: dice.pick(&[1, 2, 8])?,
                // Small enough at times that most messages go in parts.
                frame_bytes: dice.pick(&[2000, 8 << 20])?,
                ahead_bytes: dice.pick(&[400, 3000, 262_144])?,
                // So small at times that all else comes between two slices.
                serve_work: dice.pick(&[1, 20, 300, 0])?,
                ..options()
            };
            net.add(name, options)?;
        }
        // In half of them no channel waits for another.
        if dice.chance(50) {
            net.mix = Some(Dice(seed.wrapping_add(1)));
        }
        let (owner, project) = net.found(&SERVERS)?;
        let Root::Principal(principal) = owner else {
            return Err("an owner is a principal".into());
        };
        let list = PERSONS
            .iter()
            .map(|at| net.member(*at))
            .collect::<Outcome<Vec<_>>>()?;
        let (person, _) = net.local(PERSONS[0], |node| {
            node.found_principal(FoundPrincipal {
                nodes: NodeList::new(list)?,
                recovery: Vec::new(),
                undo_window: Millis(0),
            })
            .map_err(Box::<dyn std::error::Error>::from)
        })??;
        let phone = NodeId::of_first_key(&net.key(PHONE)?);
        net.local(0, |node| {
            node.state(
                project,
                Statement::ActsFor(ActsFor {
                    node: phone,
                    principal,
                    not_before: None,
                    not_after: None,
                }),
            )
        })??;
        // Everyone knows who the person is.
        for at in SERVERS {
            net.local(at, |node| node.want(Root::Principal(person), [Part::All]))??;
        }
        let mut history = Self {
            net,
            dice,
            owner,
            project,
            person,
            made: BTreeMap::new(),
            trace: Vec::new(),
            doubles: seed.is_multiple_of(2),
        };
        for at in PARTIAL {
            history.rescope(at)?;
        }
        for (one, other) in Self::pairs() {
            for (at, peer) in [(one, other), (other, one)] {
                history.net.name(at, peer, About::Everything)?;
            }
        }
        for (one, other) in Self::pairs() {
            history.net.dial(one, other)?;
        }
        Ok(history)
    }

    /// Who connects to whom: the servers to each other, and every other node
    /// to each server.
    fn pairs() -> Vec<(usize, usize)> {
        let mut pairs = vec![(0, 1), (1, 2), (2, 0)];
        for at in PARTIAL {
            pairs.extend(SERVERS.map(|server| (at, server)));
        }
        pairs.push((5, 6));
        pairs
    }

    fn part(&mut self) -> Outcome<Part> {
        let id = self.dice.pick(&NOTES)?;
        Ok(match self.dice.below(8) {
            0 | 1 => Part::All,
            2 => Part::Of(Scope::Root),
            3 => Part::Of(Scope::Type(note())),
            4 | 5 => Part::Under(myko_entry::EntityRef {
                ty: note(),
                id: self.dice.pick(&["x", "x/a", "y"])?.into(),
            }),
            _ => Part::Of(Scope::Subject {
                ty: note(),
                subject: entity(id),
            }),
        })
    }

    fn rescope(&mut self, at: usize) -> Outcome {
        let mut parts = vec![self.part()?];
        if self.dice.chance(40) {
            parts.push(self.part()?);
        }
        self.trace.push(format!("{at} wants {parts:?}"));
        let project = self.project;
        self.stoppable(at, |node| {
            node.want(project, parts)?;
            Ok(())
        })?;
        Ok(())
    }

    /// Runs work that a failing disk may stop. A node that stopped is
    /// started again on what its disk holds.
    fn stoppable<T>(
        &mut self,
        at: usize,
        work: impl FnOnce(&mut common::TestNode) -> Result<T, WriteError>,
    ) -> Outcome<Option<T>> {
        let given = self.net.hub(at)?.local(work);
        self.net.release(at)?;
        self.revive(at)?;
        match given {
            Err(_) | Ok(Err(WriteError::NotAccepted(_) | WriteError::Level(_))) => Ok(None),
            Ok(Ok(given)) => Ok(Some(given)),
            Ok(Err(other)) => Err(other.into()),
        }
    }

    fn revive(&mut self, at: usize) -> Outcome {
        let is_down = self.net.hub(at).map_or(true, |hub| hub.stopped().is_some());
        if is_down {
            self.trace.push(format!("{at} starts again"));
            self.net.kill(at)?;
            self.net.seat(at)?.disk.0.borrow_mut().left = None;
            self.net.start(at)?;
        }
        Ok(())
    }

    fn draft(&mut self) -> Outcome<Draft> {
        let id = self.dice.pick(&NOTES)?;
        let set = |field: &str, value: Option<&[u8]>| {
            FieldEdits::new(vec![FieldEdit {
                field: field.into(),
                value: value.map(Payload::new),
                seen: Seen::default(),
            }])
            .map(Edit::Fields)
            .ok_or("an edit names a field")
        };
        let edit = match self.dice.below(10) {
            0 => Edit::Remove(Seen::default()),
            1 | 2 => set(
                "in",
                Some(self.dice.pick(&["x", "y", "x/a", "z"])?.as_bytes()),
            )?,
            _ => set("title", Some(self.dice.below(1000).to_string().as_bytes()))?,
        };
        Ok(Draft {
            ty: note(),
            subject: entity(id),
            edit,
            authority: Authority::Relaxed,
        })
    }

    fn write(&mut self, at: usize, tally: &mut Tally) -> Outcome {
        let draft = self.draft()?;
        let project = self.project;
        let person = self.person;
        let key = self.net.key(at)?;
        let base = self
            .made
            .values()
            .filter(|entry| match content_of(entry) {
                Some(Content::Statement(statement)) => match *statement {
                    Statement::Grant(grant) => {
                        grant.holder == Holder::Node(NodeId::of_first_key(&key))
                    }
                    _ => false,
                },
                _ => false,
            })
            .map(|entry| entry.header().id())
            .next_back();
        let made = self.stoppable(at, |node| match at {
            GUEST => match base {
                Some(base) => node.write_under(project, base, draft),
                None => node.write(project, draft),
            },
            5 | 6 => node.write_for(project, person, draft),
            _ => node.write_seen(project, draft),
        })?;
        if let Some(entry) = made {
            self.trace
                .push(format!("{at} wrote {}", entry.header().id()));
            self.made.insert(entry.header().id(), entry);
            tally.add("writes", 1);
        }
        Ok(())
    }

    fn state(&mut self, tally: &mut Tally) -> Outcome {
        let by = self.dice.pick(&SERVERS)?;
        let project = self.project;
        let now = self.net.clock.get();
        let ends = self.dice.pick(&[None, None, None, Some(2000)])?;
        let grants: Vec<_> = self
            .made
            .values()
            .filter(|entry| {
                matches!(content_of(entry), Some(Content::Statement(statement))
                    if matches!(*statement, Statement::Grant(_)))
            })
            .map(|entry| entry.header().id())
            .collect();
        let statement = if self.dice.chance(25) && !grants.is_empty() {
            let gone = self.dice.pick(&grants)?;
            Statement::Removal(
                Removal::new(Removed::Statement(gone), Vec::new())
                    .ok_or("a removal names each chain once")?,
            )
        } else {
            let holder = if self.dice.chance(50) {
                Holder::Principal(self.person)
            } else {
                Holder::Node(NodeId::of_first_key(&self.net.key(GUEST)?))
            };
            let id = self.dice.pick(&NOTES)?;
            Statement::Grant(Grant {
                holder,
                access: self
                    .dice
                    .pick(&[Access::Write, Access::Write, Access::Read])?,
                scope: match self.dice.below(4) {
                    0 => Scope::Root,
                    1 => Scope::Type(note()),
                    _ => Scope::Subject {
                        ty: note(),
                        subject: entity(id),
                    },
                },
                not_before: None,
                not_after: ends.map(|after: u64| WallTime(now.saturating_add(after))),
            })
        };
        let made = self.stoppable(by, |node| node.state(project, statement))?;
        if let Some(entry) = made {
            self.trace.push(format!(
                "{by} stated {}: {:?}",
                entry.header().id(),
                content_of(&entry)
            ));
            self.made.insert(entry.header().id(), entry);
            tally.add("statements", 1);
        }
        Ok(())
    }

    fn deliver(&mut self, most: usize, tally: &mut Tally) -> Outcome {
        for _ in 0..most {
            let ready = self.net.ready();
            if ready.is_empty() {
                return Ok(());
            }
            let (link, end) = self.dice.pick(&ready)?;
            self.disturb(link, end, tally);
            // Sometimes several frames are taken in before one flush.
            let together = self.dice.pick(&[1, 1, 3])?;
            let mut to = None;
            for _ in 0..together {
                if let Some((at, frame)) = self.net.take(link, end)? {
                    self.net.hand(link, at, &frame)?;
                    to = Some(at);
                }
            }
            if let Some(at) = to {
                self.net.release(at)?;
                self.revive(at)?;
                self.check_claims(at, tally)?;
                tally.add("releases", 1);
            }
        }
        Ok(())
    }

    /// Loses, doubles or moves a piece of news.
    fn disturb(&mut self, link: LinkId, end: usize, tally: &mut Tally) {
        const NEWS: &[u8] = b"myko/news/1";
        if !self.dice.chance(15) {
            return;
        }
        let how = self.dice.below(3);
        let Some(way) = self
            .net
            .wires
            .get_mut(&link)
            .and_then(|wire| wire.on_way.get_mut(end))
            .map(|ways| ways.of_mut(Channel::Walk))
        else {
            return;
        };
        let Some(at) = way
            .iter()
            .position(|(_, frame)| frame.windows(NEWS.len()).any(|window| window == NEWS))
        else {
            return;
        };
        let Some((number, news)) = way.get(at).cloned() else {
            return;
        };
        // The first frames are the proof and the terms, which name the kind.
        if !matches!(
            myko_peer::Frame::decode(&news),
            Ok(myko_peer::Frame::Ask { .. })
        ) {
            return;
        }
        // It is lost or moved on its way, so the driver has written it and all
        // before it.
        let written = way.len();
        self.net.written(link, end, Channel::Walk, written);
        let Some(wire) = self.net.wires.get_mut(&link) else {
            return;
        };
        let (Some(way), Some(written)) = (wire.on_way.get_mut(end), wire.written.get_mut(end))
        else {
            return;
        };
        let (way, written) = (way.of_mut(Channel::Walk), written.of_mut(Channel::Walk));
        let news = (number, news);
        match how {
            0 => {
                way.remove(at);
                *written = written.saturating_sub(1);
                self.trace.push("news is lost".into());
                tally.add("news lost", 1);
            }
            1 if self.doubles => {
                way.push_back(news);
                *written = written.saturating_add(1);
                tally.add("news doubled", 1);
            }
            _ => {
                way.remove(at);
                way.push_back(news);
                tally.add("news moved", 1);
            }
        }
    }

    /// A node that is sure of an answer holds no header that hides a change
    /// of it, but for those of signers whose right is gone. It names their
    /// chains, and what they hide would change nothing.
    fn check_claims(&self, at: usize, tally: &mut Tally) -> Outcome {
        let node = self.net.node(at)?;
        let hub = self.net.seats.get(at).and_then(|seat| seat.hub.as_ref());
        for root in [self.project, self.owner] {
            let Some(front) = hub.and_then(|hub| hub.known_front(&root).ok()?) else {
                continue;
            };
            if front.hash != node.newest_digest(&root)? {
                return Err(format!("{at} tells of {root} as it was before").into());
            }
        }
        for part in node.wants(&self.project)? {
            if matches!(part, Part::Under(_)) || !node.gaps(&self.project, part)?.is_empty() {
                continue;
            }
            let stored = self.net.stored(at)?;
            let hidden: Vec<_> = stored
                .iter()
                .filter(|(_, is_whole)| !is_whole)
                .filter_map(|(id, _)| self.made.get(id))
                .filter(|entry| {
                    matches!(content_of(entry), Some(Content::Change(change))
                        if part_has(part, &change))
                })
                .collect();
            if !hidden.is_empty() {
                self.check_left_out(at, part, &hidden, tally)?;
            }
        }
        Ok(())
    }

    /// Gives a copy of the node what these headers hide, and fails when any of
    /// it counts there or the answer is another one.
    fn check_left_out(
        &self,
        at: usize,
        part: &Part,
        hidden: &[&Entry],
        tally: &mut Tally,
    ) -> Outcome {
        let project = self.project;
        let mut whole = self.net.copy_of(at)?;
        for entry in hidden {
            whole.receive(&Delivery::Full((*entry).clone()).encode())?;
        }
        let answer = self.net.node(at)?.list(project, part)?;
        for entry in hidden {
            let id = entry.header().id();
            let verdict = whole.verdict_of(&id)?;
            let is_named = answer.left_out.contains(&entry.header().chain());
            if !is_named || !matches!(verdict, Some(Verdict::NotInForce(_))) {
                return Err(format!(
                    "{at} is sure of {part:?} and lacks {id}, which is {verdict:?} there"
                )
                .into());
            }
        }
        if whole.list(project, part)?.value != answer.value {
            return Err(format!("{at} is sure of {part:?} and lists something else").into());
        }
        for id in NOTES {
            for field in ["title", "in"] {
                let subject = entity(id);
                let shown = self.net.node(at)?.shown(project, &note(), &subject, field);
                if whole.shown(project, &note(), &subject, field).value != shown.value {
                    return Err(format!("{at} is sure of {part:?} and shows another {id}").into());
                }
            }
        }
        tally.add("sure without what a lost right wrote", 1);
        Ok(())
    }

    fn act(&mut self, tally: &mut Tally) -> Outcome {
        let at = self.dice.below(self.net.seats.len());
        match self.dice.below(100) {
            0..=24 => self.write(at, tally)?,
            25..=31 => self.state(tally)?,
            32..=36 => {
                let at = self.dice.pick(&PARTIAL)?;
                self.rescope(at)?;
                tally.add("changed scopes", 1);
            }
            37..=41 => {
                let links: Vec<_> = self.net.wires.keys().copied().collect();
                if !links.is_empty() {
                    let link = self.dice.pick(&links)?;
                    self.net.cut(link)?;
                    self.trace.push(format!("{link:?} is cut"));
                    tally.add("cuts", 1);
                }
            }
            42..=44 => {
                self.trace.push(format!("{at} is killed"));
                self.net.kill(at)?;
                self.net.start(at)?;
                tally.add("kills", 1);
            }
            45..=47 => {
                let left = u32::try_from(self.dice.below(4))?;
                let stores = self.dice.chance(50);
                let mut disk = self.net.seat(at)?.disk.0.borrow_mut();
                disk.left = Some(left);
                disk.stores_failing = stores;
                drop(disk);
                self.trace.push(format!("{at} fails after {left} writes"));
                tally.add("failing disks", 1);
            }
            48..=55 => {
                self.dial_missing(1)?;
            }
            56..=59 => {
                self.net.pass(500)?;
                for at in 0..self.net.seats.len() {
                    self.revive(at)?;
                }
            }
            60..=62 => {
                let by = self.dice.pick(&SERVERS)?;
                let project = self.project;
                let made = self.stoppable(by, |node| node.sign_receipt(project))?;
                if let Some(entry) = made {
                    self.made.insert(entry.header().id(), entry);
                }
            }
            _ => {
                let most = self.dice.pick(&[1, 5, 20, 100])?;
                self.deliver(most, tally)?;
            }
        }
        for at in 0..self.net.seats.len() {
            self.check_claims(at, tally)?;
        }
        Ok(())
    }

    /// Dials pairs that are not connected, now and then from both sides.
    fn dial_missing(&mut self, sides: usize) -> Outcome<usize> {
        let mut dialed = 0_usize;
        for (one, other) in Self::pairs() {
            let is_joined = self
                .net
                .wires
                .values()
                .any(|wire| wire.ends == [one, other] || wire.ends == [other, one]);
            if !is_joined {
                let (from, to) = if self.dice.chance(50) {
                    (one, other)
                } else {
                    (other, one)
                };
                self.net.dial(from, to)?;
                if sides > 0 && self.dice.chance(30) {
                    self.net.dial(to, from)?;
                }
                dialed = dialed.saturating_add(1);
            }
        }
        Ok(dialed)
    }

    fn is_shut_out(&mut self, at: usize, peer: usize) -> Outcome<bool> {
        let key = self.net.key(peer)?;
        Ok(self.net.hub(at)?.is_withdrawn(&key)?)
    }

    fn finish(&mut self, tally: &mut Tally) -> Outcome {
        for at in 0..self.net.seats.len() {
            self.net.seat(at)?.disk.0.borrow_mut().left = None;
            self.revive(at)?;
        }
        // A peer that did not answer the news it never got is cut off.
        for _ in 0..4 {
            self.dial_missing(0)?;
            self.net.settle()?;
            self.net.pass(30_000)?;
        }
        self.dial_missing(0)?;
        self.net.settle()?;
        let mut joined = 0_usize;
        for (one, other) in Self::pairs() {
            if self.is_shut_out(one, other)? || self.is_shut_out(other, one)? {
                tally.add("pairs that a removal keeps apart", 1);
            } else {
                joined = joined.saturating_add(1);
            }
        }
        if self.net.wires.len() != joined {
            let left = self.net.wires.len();
            return Err(format!("{left} connections are left of {joined}").into());
        }
        let whole = self.net.stored(0)?;
        for at in SERVERS {
            if self.net.stored(at)? != whole {
                return Err(format!("server {at} holds something else than server 0").into());
            }
            for root in [self.project, self.owner] {
                let gaps = self.net.node(at)?.gaps(&root, &Part::All)?;
                if !gaps.is_empty() {
                    return Err(format!("server {at} is not sure of {root}: {gaps:?}").into());
                }
            }
        }
        let made: Vec<_> = self.made.keys().copied().collect();
        for id in made {
            // A node that may read nothing any more is not asked for what it
            // wrote before it heard of that.
            let chain = self.made.get(&id).map(|entry| entry.header().chain());
            let mut is_cut_off = false;
            for at in PARTIAL {
                let key = self.net.key(at)?;
                is_cut_off |= chain == Some(ChainId::of(&key, &self.project))
                    && self.net.node(0)?.readable(&self.project, &key)?.is_empty();
            }
            if !whole.contains(&(id, true)) && is_cut_off {
                tally.add("writes that a removal cut off", 1);
            } else if !whole.contains(&(id, true)) {
                let answered = self.net.node(0)?.standing_of(&id)?;
                self.explain(id)?;
                return Err(format!("{id} was written and is on no server: {answered:?}").into());
            }
        }
        for at in 0..self.net.seats.len() {
            let key = self.net.key(at)?;
            if self.net.node(0)?.is_frozen(&key)? {
                return Err(format!("{at} signed one number twice").into());
            }
        }
        for at in PARTIAL {
            self.compare(at, tally)?;
        }
        Ok(())
    }

    /// Says who holds an entry that the servers lack, and whether a walk of
    /// its own, with no hub, brings it to one.
    fn explain(&mut self, id: EntryId) -> Outcome {
        for at in 0..self.net.seats.len() {
            let holds = self.net.stored(at)?.contains(&(id, true));
            let standing = self.net.node(at)?.standing_of(&id)?;
            let ours = self.net.key(0)?;
            let reads = self.net.node(at)?.readable(&self.project, &ours)?;
            self.trace.push(format!(
                "{at} holds {id}: {holds}, {standing:?}, lets server 0 read {reads:?}"
            ));
            if !holds || at == 0 {
                continue;
            }
            let (project, key) = (self.project, self.net.key(at)?);
            let mut walk = self.net.node(0)?.walk(project, key)?;
            for _ in 0..200 {
                let Some(ask) = self.net.node(0)?.ask(&mut walk, 4096)? else {
                    break;
                };
                let reply = self
                    .net
                    .hub(at)?
                    .local(|node| node.serve(&ours, &ask, 4096))??;
                let taken = self
                    .net
                    .hub(0)?
                    .local(|node| node.take_reply(&mut walk, &reply))??;
                self.trace.push(format!(
                    "asked {:?}\n  answered {:?}\n  took {taken:?}",
                    myko_entry::Ask::decode(&ask),
                    myko_entry::Reply::decode(&reply)
                ));
            }
        }
        Ok(())
    }

    fn compare(&self, at: usize, tally: &mut Tally) -> Outcome {
        let project = self.project;
        let server = self.net.node(0)?;
        let node = self.net.node(at)?;
        let rights = server.readable(&project, &self.net.key(at)?)?;
        for part in node.wants(&project)? {
            let is_let = match part {
                Part::Under(_) => {
                    rights.contains(&Part::All) || rights.contains(&Part::Of(Scope::Root))
                }
                part => rights.iter().any(|right| part.is_within(right)),
            };
            if !is_let {
                tally.add("parts that may not be read", 1);
                continue;
            }
            let gaps = node.gaps(&project, part)?;
            if !gaps.is_empty() {
                return Err(format!("{at} is not sure of {part:?}: {gaps:?}").into());
            }
            let mut mine = node.list(project, part)?.value;
            let mut theirs = server.list(project, part)?.value;
            mine.sort();
            theirs.sort();
            if mine != theirs {
                return Err(format!("{at} lists {mine:?} in {part:?} and not {theirs:?}").into());
            }
            for (ty, subject) in mine {
                for field in ["title", "in"] {
                    let one = node.shown(project, &ty, &subject, field).value;
                    let other = server.shown(project, &ty, &subject, field).value;
                    if one != other {
                        return Err(format!(
                            "{at} shows {one:?} and not {other:?} for {subject:?} {field}"
                        )
                        .into());
                    }
                }
            }
            tally.add("parts compared", 1);
        }
        let disk = self.net.seats.get(at).ok_or("no such seat")?;
        let disk = disk.disk.0.borrow();
        for record in disk.journal.records() {
            if let Delivery::Full(entry) = record.delivery()
                && !self.made.contains_key(&entry.header().id())
                && disk.journal.entry(&entry.header().id())?.is_none()
            {
                return Err("an entry nobody made".into());
            }
        }
        Ok(())
    }
}

fn run(number: u64, tally: &mut Tally) -> Outcome {
    let mut history = History::new(number.wrapping_mul(6151).wrapping_add(number / 4))?;
    let size = [10, 25, 60, 120]
        .get(usize::try_from(number % 4)?)
        .copied()
        .unwrap_or(25);
    let mut outcome = Ok(());
    for _ in 0..size {
        outcome = history.act(tally);
        if outcome.is_err() {
            break;
        }
    }
    let outcome = outcome.and_then(|()| history.finish(tally));
    tally.add("histories", 1);
    let twice = history
        .net
        .closings
        .iter()
        .filter(|(_, _, why)| *why == myko_peer::Closing::Twice)
        .count();
    tally.add("double connections", u64::try_from(twice)?);
    let bad: BTreeSet<_> = history
        .net
        .closings
        .iter()
        .filter(|(_, _, why)| {
            use myko_peer::Closing::{Garbage, Refused, TooLong, TooMany};
            matches!(why, Garbage | Refused | TooLong) || *why == TooMany && !history.doubles
        })
        .map(|(_, at, why)| format!("{at} closed: {why}"))
        .collect();
    let outcome = outcome.and_then(|()| {
        if bad.is_empty() {
            Ok(())
        } else {
            Err(format!("honest nodes found fault: {bad:?}").into())
        }
    });
    outcome.map_err(|failure| {
        format!(
            "history {number}, size {size}\n  {}\n{failure}",
            history.trace.join("\n  ")
        )
        .into()
    })
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn hubs_agree_whatever_happens_between_them() -> Outcome {
    let histories = setting("MYKO_HISTORIES", 60);
    let threads = setting("MYKO_HISTORY_THREADS", 2).max(1);
    let first = setting("MYKO_HISTORY_FROM", 0);
    let workers: Vec<_> = (0..threads)
        .map(|thread| {
            std::thread::spawn(move || {
                let mut tally = Tally::default();
                let mut failures = Vec::new();
                for number in (0..histories).filter(|number| number % threads == thread) {
                    if let Err(failure) = run(first.saturating_add(number), &mut tally) {
                        failures.push(failure.to_string());
                    }
                }
                (tally, failures)
            })
        })
        .collect();
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for worker in workers {
        let (counted, failed) = worker.join().map_err(|_| "a worker stopped")?;
        for (what, count) in counted.0 {
            tally.add(what, count);
        }
        failures.extend(failed);
    }
    println!("{:?}, failures {}", tally.0, failures.len());
    let mut kinds: BTreeMap<String, (usize, &str)> = BTreeMap::new();
    for failure in &failures {
        let last = failure.lines().last().unwrap_or_default();
        println!("{}: {last}", failure.lines().next().unwrap_or_default());
        let kind = last.chars().filter(|one| !one.is_ascii_hexdigit()).take(60);
        let such = failure.lines().next().unwrap_or_default();
        let (count, _) = kinds.entry(kind.collect()).or_insert((0, such));
        *count = count.saturating_add(1);
    }
    for (kind, (count, such)) in kinds {
        println!("  {count} of {kind}, such as {such}");
    }
    if let Some(shortest) = failures.iter().min_by_key(|failure| failure.len()) {
        println!("{shortest}");
        return Err(format!("{} histories fail", failures.len()).into());
    }
    Ok(())
}

/// Histories that failed once, or that fail when a rule for walks is taken
/// out that few others need.
#[test]
fn histories_that_found_faults() -> Outcome {
    for number in [2102, 7309, 8195, 23090, 431_687, 446_431, 18_002_586] {
        run(number, &mut Tally::default())?;
    }
    Ok(())
}
