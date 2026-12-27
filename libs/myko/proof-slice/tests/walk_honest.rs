//! Random histories of walks from a source that answers as a node does, in
//! rooms from one byte on, with few chains that are long and with many that
//! are short. The source is itself catching up, or it lost its newest entries,
//! or it learns more while it is asked. Some chains are of signers that
//! nothing names, that may only read, or whose right was removed.
//!
//! No source is ever at fault, also when no reply may bring nothing. When the
//! room or the replies are too few, the end says so and names more, and walks
//! with that come to the end. An asker that
//! then walks the owner's node lacks nothing that one with an empty disk does
//! not lack.
//!
//! `MYKO_HISTORIES`, `MYKO_HISTORY_THREADS` and `MYKO_HISTORY_FROM` are as in
//! the histories of standing, and `MYKO_WALK_WAY` as in those of walks.

#![allow(clippy::panic_in_result_fn, clippy::arithmetic_side_effects)]

mod writers;

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ActsBy, ChainHead, ChainId, Content, EntryId, Keypair, Link, ListVersion, Opens, Part, Place,
    Receipt, Removal, Removed, Scope, Sequence, Signer as _, Statement, Subject, WallTime,
};
use myko_node::{End, Limits, Verdict};
use myko_proof_slice::{Outcome, Who, World, head_of, note, relaxed};
use writers::{Writer, guest};

const DEFAULT_HISTORIES: u64 = 300;
struct Dice(u64);

impl Dice {
    const fn roll(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        let bound = u64::try_from(bound).unwrap_or(u64::MAX).max(1);
        usize::try_from(self.roll().checked_rem(bound).unwrap_or(0)).unwrap_or(0)
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> Outcome<T> {
        Ok(from
            .get(self.below(from.len()))
            .ok_or("nothing to pick from")?
            .clone())
    }
}

#[derive(Debug, Default)]
struct Tally {
    histories: u64,
    replies: u64,
    /// Those of them that nobody asked for.
    went_on: u64,
    most: u64,
    ends: BTreeMap<&'static str, u64>,
    /// The most walks that it took until the room was enough.
    grown: u64,
    /// The walks from the owner's node that were broken off since an earlier one
    /// was cut with an entry still owed.
    owed: u64,
}

impl Tally {
    fn add(&mut self, other: Self) {
        self.histories += other.histories;
        self.replies += other.replies;
        self.went_on += other.went_on;
        self.most = self.most.max(other.most);
        self.grown = self.grown.max(other.grown);
        self.owed += other.owed;
        for (end, count) in other.ends {
            *self.ends.entry(end).or_default() += count;
        }
    }
}

struct Case {
    w: World,
    dice: Dice,
    owner: Who,
    source: Who,
    asker: Who,
    writers: Vec<Writer>,
    /// The writers and the strangers that were made so far.
    made: u16,
    strangers: u8,
}

/// `count` changes that `key` signs and that nothing allows. They were handed
/// to `at` and to the others, since no node hands on what nothing names.
fn stray_chain(
    w: &mut World,
    at: Who,
    others: &[Who],
    key: &Keypair,
    count: usize,
) -> Outcome<ChainHead> {
    let mut last: Option<ChainHead> = None;
    for _ in 0..count {
        let place = match last {
            None => Place::First {
                key: key.public(),
                opens: Opens::Under(w.project),
            },
            Some(last) => Place::Next(Link::after(&last).ok_or("the chain is full")?),
        };
        let draft = relaxed("a", "title", b"mine")?;
        let mut change = w.mesh.change(at, w.owner, draft)?;
        change.by = ActsBy::Statement(EntryId::LEAST);
        let content = Content::Change(Box::new(change));
        let entry = w.mesh.forge_with_key(key, at, place, &content)?;
        for who in std::iter::once(&at).chain(others) {
            w.mesh.deliver(*who, &entry)?;
        }
        last = Some(head_of(&entry)?);
    }
    last.ok_or_else(|| "an empty chain".into())
}

impl Case {
    fn new(seed: u64) -> Outcome<Self> {
        let mut dice = Dice(seed);
        let (mut w, [owner, spare]) = World::pair()?;
        w.mesh.unaudited = true;
        let root = w.project;
        let mut case = Self {
            source: spare,
            asker: spare,
            owner,
            w,
            writers: Vec::new(),
            made: 0,
            strangers: 0,
            dice: Dice(dice.roll()),
        };
        // One of the two is the owner's second node. A guest does not see that
        // another guest may read, so it would refuse.
        if dice.chance(50) {
            case.asker = guest(&mut case.w, owner, "asker")?;
        } else {
            case.source = guest(&mut case.w, owner, "source")?;
        }
        // What a grant to read the whole root lets one ask for.
        let every = Part::Of(Scope::Root);
        let one = Part::subject(&note(), &Subject::Entity("a".into()));
        for who in [case.source, case.asker] {
            let part = if who == spare && who == case.asker {
                // A guest is not believed about what it says of a header. So one
                // with little room gets such an asker through a run and to
                // nothing new.
                dice.pick(&[Part::All, one.clone()])?
            } else if who == spare {
                Part::All
            } else if who == case.source {
                every.clone()
            } else {
                dice.pick(&[every.clone(), every.clone(), one.clone()])?
            };
            case.w.mesh.node_mut(who)?.want(root, [part])?;
        }
        // The source knows that the asker may read, so it answers.
        case.learn_all(case.source)?;
        Ok(case)
    }

    /// More entries, in a few long chains or in many short ones.
    fn write(&mut self) -> Outcome {
        let (root, owner) = (self.w.project, self.owner);
        let (chains, long) = self.dice.pick(&[(1, 120), (3, 12), (25, 2), (0, 0)])?;
        for _ in 0..chains {
            let entries = 1 + self.dice.below(long);
            match self.dice.below(10) {
                0..=5 => {
                    if self.writers.is_empty() || self.dice.chance(60) {
                        let writer = Writer::new(&mut self.w, owner, self.made)?;
                        self.made += 1;
                        self.writers.push(writer);
                    }
                    let which = self.dice.below(self.writers.len());
                    let writer = self.writers.get_mut(which).ok_or("a writer")?;
                    for _ in 0..entries {
                        let id = self.dice.pick(&["a", "b"])?;
                        writer.write(&mut self.w, &[owner], id)?;
                    }
                }
                6 => {
                    // What it writes is nothing to an asker of one note, and a
                    // receipt names it.
                    let mut writer = Writer::new(&mut self.w, owner, self.made)?;
                    self.made += 1;
                    for _ in 0..entries {
                        writer.write(&mut self.w, &[owner], "b")?;
                    }
                    let receipt = self.w.mesh.receipt(owner, root)?;
                    if self.dice.chance(50) {
                        let chain = receipt.header().chain();
                        self.w.mesh.relay(owner, self.asker, &chain, None)?;
                    }
                }
                7 => {
                    self.strangers += 1;
                    let key = Keypair::from_seed(&[self.strangers; 32]);
                    let last = stray_chain(&mut self.w, owner, &[self.source], &key, entries)?;
                    if self.dice.chance(50) {
                        self.name_in_receipt(last)?;
                    }
                }
                _ => {
                    let id = self.dice.pick(&["a", "b"])?;
                    self.w.mesh.write(owner, root, id, "title", b"one")?;
                }
            }
        }
        Ok(())
    }

    /// A receipt of the owner names `head`, or a number that is far past it.
    fn name_in_receipt(&mut self, mut head: ChainHead) -> Outcome {
        if self.dice.chance(30) {
            head = ChainHead {
                number: Sequence::new(1 << 60).ok_or("a number")?,
                entry: EntryId::LEAST,
                ..head
            };
        }
        let signer = self.w.mesh.node(self.owner)?.id();
        let list = ListVersion::FIRST;
        let receipt = Receipt::new(self.w.owner, list, signer, vec![head], WallTime(1));
        let content = Content::Receipt(receipt.ok_or("one head")?);
        let root = self.w.project;
        let receipt = self.w.mesh.forge_content(self.owner, root, &content)?;
        self.w.mesh.deliver(self.owner, &receipt)?;
        // The asker can have the receipt and nothing of what it names.
        if self.dice.chance(50) {
            let chain = ChainId::of(&self.w.mesh.node(self.owner)?.key(), &root);
            self.w.mesh.relay(self.owner, self.asker, &chain, None)?;
        }
        Ok(())
    }

    /// The right of one writer is removed, with or without a last entry.
    fn remove(&mut self) -> Outcome {
        if self.writers.is_empty() {
            return Ok(());
        }
        let which = self.dice.below(self.writers.len());
        let writer = self.writers.swap_remove(which);
        let last = match &writer.last {
            Some(last) if self.dice.chance(60) => vec![head_of(last)?],
            _ => Vec::new(),
        };
        let removal = Removal::new(Removed::Statement(writer.grant), last).ok_or("one head")?;
        let node = self.w.mesh.node_mut(self.owner)?;
        node.state(self.w.project, Statement::Removal(removal))?;
        Ok(())
    }

    fn learn_all(&mut self, to: Who) -> Outcome {
        self.learn_some(to, 20_000, 2_000)
    }

    /// `to` takes some replies of the owner's node.
    fn learn(&mut self, to: Who) -> Outcome {
        let room = self.dice.pick(&[1, 900, 20_000])?;
        let replies = self.dice.pick(&[1, 3, 10, 400])?;
        self.learn_some(to, room, replies)
    }

    fn learn_some(&mut self, to: Who, room: usize, replies: usize) -> Outcome {
        let key = self.w.mesh.node(self.owner)?.key();
        let mut walk = self.w.mesh.node(to)?.walk(self.w.project, key)?;
        for _ in 0..replies {
            let mesh = &mut self.w.mesh;
            if mesh
                .step(&mut walk, self.owner, to, room, |_| ())?
                .is_none()
            {
                break;
            }
        }
        Ok(())
    }

    /// One walk from the source. Answers how it ended, or `None` when it was
    /// cut.
    fn walk(&mut self, limits: Limits, tally: &mut Tally) -> Outcome<Option<End>> {
        let key = self.w.mesh.node(self.source)?.key();
        let node = self.w.mesh.node(self.asker)?;
        let mut walk = node.walk_within(self.w.project, key, limits)?;
        let room = self.dice.pick(&[1, 90, 400, 6_000, 16_384])?;
        let cut = if self.dice.chance(20) {
            u64::try_from(self.dice.below(30))?
        } else {
            20_000
        };
        let mut replies = 0;
        while replies < cut {
            let mesh = &mut self.w.mesh;
            let step = mesh.step(&mut walk, self.source, self.asker, room, |_| ())?;
            if step.is_none() {
                break;
            }
            replies += 1;
            if self.dice.chance(2) {
                self.learn(self.source)?;
            }
        }
        if replies == 20_000 {
            return Err("no end".into());
        }
        tally.replies += replies;
        tally.most = tally.most.max(replies);
        let name = match walk.end() {
            None => "cut",
            Some(End::Through) => "through",
            Some(End::Refused) => "refused",
            Some(End::BrokenOff) => "broken off",
            Some(End::RoomTooSmall { .. }) => "room too small",
            Some(End::Slow { .. }) => "slow",
            Some(End::ReadingTooSmall { .. }) => "reading too small",
            Some(End::Fault(fault)) => {
                return Err(format!("{fault:?} after {replies} replies of {room}").into());
            }
        };
        *tally.ends.entry(name).or_default() += 1;
        Ok(walk.end())
    }

    fn run(&mut self, tally: &mut Tally) -> Outcome {
        tally.histories += 1;
        self.write()?;
        let mut old = self.w.mesh.snapshot(self.source)?;
        for _ in 0..self.dice.below(5) {
            match self.dice.below(6) {
                0 | 1 => self.write()?,
                2 => self.remove()?,
                3 => self.learn(self.asker)?,
                4 => {
                    old = self.w.mesh.snapshot(self.source)?;
                    self.learn(self.source)?;
                }
                _ => {
                    // The source lost its newest entries, and the asker may
                    // hold some of them.
                    let now = self.w.mesh.snapshot(self.source)?;
                    let lost = std::mem::replace(&mut old, now);
                    self.w.mesh.roll_back(self.source, lost)?;
                }
            }
        }
        if self.dice.chance(50) {
            self.learn_all(self.source)?;
        } else {
            self.learn(self.source)?;
        }
        let mut limits = Limits {
            idle: self.dice.pick(&[0, 1, 2, 3])?,
            unproved: self.dice.pick(&[0, 600, 6_000, 1 << 20])?,
            reading: self.dice.pick(&[1, 4_000, 60_000, 8 << 20])?,
        };
        let mut walks = 0;
        loop {
            walks += 1;
            if walks > 400 {
                return Err("the walks do not come to an end".into());
            }
            match self.walk(limits, tally)? {
                Some(End::RoomTooSmall { needs }) => {
                    if needs <= limits.unproved {
                        return Err(format!("{needs} bytes would do, and do not").into());
                    }
                    limits.unproved = needs;
                    tally.grown = tally.grown.max(walks);
                }
                // The source is known to be honest here, so more replies help.
                Some(End::Slow { left, .. }) => {
                    if left == 0 {
                        return Err("it was slow, and nothing was left to ask".into());
                    }
                    limits.idle = 2 * limits.idle + 1;
                    tally.grown = tally.grown.max(walks);
                }
                Some(End::ReadingTooSmall { needs }) => {
                    limits.reading = needs;
                    tally.grown = tally.grown.max(walks);
                }
                None | Some(End::BrokenOff) => {}
                Some(_) => break,
            }
        }
        self.compare(tally)
    }

    /// An empty node walks the owner's node with hardly any room to read a reply.
    /// It comes to the end with one walk all the same, and holds what `clean`
    /// does.
    fn read_little(&mut self, clean: Who, wants: &[Part]) -> Outcome {
        let root = self.w.project;
        let key = self.w.mesh.node(self.owner)?.key();
        let space = self.dice.pick(&[1, 400, 6_000, 1 << 20])?;
        for reading in [1, 700, 1_500] {
            let slow = self.w.mesh.blank_twin(self.asker)?;
            self.w.mesh.node_mut(slow)?.want(root, wants.to_vec())?;
            let limits = Limits {
                reading,
                ..Limits::default()
            };
            let mut walk = self.w.mesh.node(slow)?.walk_within(root, key, limits)?;
            let mesh = &mut self.w.mesh;
            let mut replies = 0;
            while mesh
                .step(&mut walk, self.owner, slow, space, |_| ())?
                .is_some()
            {
                replies += 1;
                if replies > 20_000 {
                    return Err(format!("no end with {reading} to read").into());
                }
            }
            if walk.end() != Some(End::Through) {
                let end = walk.end();
                return Err(format!("{end:?} with {reading} to read, {space} a reply").into());
            }
            let (one, other) = (self.w.mesh.node(slow)?, self.w.mesh.node(clean)?);
            if one.missing(&root)? != other.missing(&root)? {
                return Err(format!("it lacks more with {reading} to read").into());
            }
            for record in other.journal().records() {
                let id = record.header().id();
                if one.verdict_of(&id)? != other.verdict_of(&id)? {
                    return Err(format!("{id} differs with {reading} to read").into());
                }
            }
        }
        Ok(())
    }

    /// The same from the other source, which can lack something itself. After a
    /// few walks the node holds what one with room to read holds.
    fn read_little_of_the_source(&mut self, wants: &[Part]) -> Outcome {
        let root = self.w.project;
        let key = self.w.mesh.node(self.source)?.key();
        let mut all = Vec::new();
        for reading in [8 << 20, 1, 700] {
            let slow = self.w.mesh.blank_twin(self.asker)?;
            self.w.mesh.node_mut(slow)?.want(root, wants.to_vec())?;
            let limits = Limits {
                reading,
                idle: 100_000,
                unproved: 1 << 30,
            };
            let mut came_to = Vec::new();
            while came_to.len() < 4 && !matches!(came_to.last(), Some(End::Through | End::Refused))
            {
                let mut walk = self.w.mesh.node(slow)?.walk_within(root, key, limits)?;
                let mesh = &mut self.w.mesh;
                while mesh
                    .step(&mut walk, self.source, slow, 6_000, |_| ())?
                    .is_some()
                {}
                came_to.push(walk.end().ok_or("an end")?);
            }
            let records = self.w.mesh.node(slow)?.journal().records();
            let ids: BTreeSet<_> = records.map(|record| record.header().id()).collect();
            all.push((came_to.last().copied(), ids));
            if all.last() != all.first() {
                return Err(format!("it holds something else with {reading}: {came_to:?}").into());
            }
        }
        Ok(())
    }

    fn compare(&mut self, tally: &mut Tally) -> Outcome {
        let root = self.w.project;
        let wants: Vec<_> = self
            .w
            .mesh
            .node(self.asker)?
            .wants(&root)?
            .cloned()
            .collect();
        let clean = self.w.mesh.blank_twin(self.asker)?;
        self.w.mesh.node_mut(clean)?.want(root, wants.clone())?;
        let key = self.w.mesh.node(self.owner)?.key();
        for who in [self.asker, clean] {
            // NOTE(ts): an earlier walk from the owner's node can have been cut in
            // its last pass, while an entry that had no place at first was
            // still to be given again. The place says that something was, and
            // not what. The next walk goes on behind the chain of that entry, so
            // it never asks for it. Then it cannot say that it is through, and
            // is broken off once, whether the entry came since or not. The one
            // after it begins at the start.
            let mut is_first = true;
            let mut left = 2;
            while left > 0 {
                let mut walk = self.w.mesh.node(who)?.walk(root, key)?;
                let mesh = &mut self.w.mesh;
                while mesh
                    .step(&mut walk, self.owner, who, 20_000, |_| ())?
                    .is_some()
                {}
                if is_first && walk.is_resumed() && walk.end() == Some(End::BrokenOff) {
                    is_first = false;
                    tally.owed += 1;
                    continue;
                }
                is_first = false;
                left -= 1;
                if walk.end() != Some(End::Through) {
                    return Err(format!("the owner's walk ended with {:?}", walk.end()).into());
                }
            }
        }
        let (one, other) = (self.w.mesh.node(self.asker)?, self.w.mesh.node(clean)?);
        let (here, there) = (one.missing(&root)?, other.missing(&root)?);
        if there.is_empty() && !here.is_empty() {
            return Err(format!("it lacks {here:?}").into());
        }
        for record in other.journal().records() {
            let id = record.header().id();
            let (here, there) = (one.verdict_of(&id)?, other.verdict_of(&id)?);
            if here != there && there == Some(Verdict::Accepted) {
                return Err(format!("{id} is {here:?} and not accepted").into());
            }
        }
        self.read_little(clean, &wants)?;
        self.read_little_of_the_source(&wants)
    }
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// The history in which the owner's walk was cut with an entry still owed, and
/// the next one was broken off.
#[test]
fn a_walk_that_was_cut_with_something_owed_is_broken_off_once() -> Outcome {
    let mut tally = Tally::default();
    seeded(7_008_619)?.run(&mut tally)?;
    assert_eq!(tally.owed, 1, "{tally:?}");
    Ok(())
}

/// The answer about one header holds more than there is room to read, and the
/// node has the first of it already. It comes to the rest all the same.
#[test]
fn a_long_answer_is_read_to_its_end_with_little_room() -> Outcome {
    let mut tally = Tally::default();
    seeded(7_018_466)?.run(&mut tally)?;
    assert!(tally.replies < 1000, "{} replies", tally.replies);
    Ok(())
}

fn seeded(number: u64) -> Outcome<Case> {
    Case::new(number.wrapping_mul(4_409).wrapping_add(5))
}

#[test]
fn a_source_that_answers_as_a_node_does_is_never_at_fault() -> Outcome {
    let histories = setting("MYKO_HISTORIES", DEFAULT_HISTORIES);
    let threads = setting("MYKO_HISTORY_THREADS", 2).max(1);
    let first = setting("MYKO_HISTORY_FROM", 0);
    let mut workers = Vec::new();
    for thread in 0..threads {
        workers.push(std::thread::spawn(move || {
            let mut tally = Tally::default();
            let mut failures = Vec::new();
            for number in (first..first + histories).filter(|number| number % threads == thread) {
                let ran = seeded(number).and_then(|mut case| {
                    let ran = case.run(&mut tally);
                    tally.went_on += case.w.mesh.went_on;
                    ran
                });
                if let Err(failure) = ran {
                    failures.push(format!("{number}: {failure}"));
                }
            }
            (tally, failures)
        }));
    }
    let mut all = Tally::default();
    let mut failures = Vec::new();
    for worker in workers {
        let (tally, failed) = worker.join().map_err(|_| "a worker stopped")?;
        all.add(tally);
        failures.extend(failed);
    }
    println!("{all:?}, failures {}", failures.len());
    for failure in failures.iter().take(12) {
        println!("  {failure}");
    }
    assert!(failures.is_empty(), "{} histories fail", failures.len());
    if first == 0 && histories >= DEFAULT_HISTORIES {
        for end in ["room too small", "slow", "reading too small"] {
            let times = all.ends.get(end).copied().unwrap_or_default();
            assert!(times > 0, "{end}: {:?}", all.ends);
        }
    }
    Ok(())
}
