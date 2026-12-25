//! What the decisions of an owner's voters cost, and what a reader pays for
//! their proof. A measurement, run by hand with `--ignored --nocapture` on a
//! release build.
//!
//! All nodes run in one thread and every message is encoded and read again, so
//! a time is the work of all voters together, with no network in it.

#![allow(
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

use std::{
    collections::VecDeque,
    path::PathBuf,
    time::{Duration, Instant},
};

use myko_entry::{
    Delivery, Entry, FoundPrincipal, Keypair, Member, Message, Motion, NodeId, NodeList,
    PrincipalId, RecordVersion, Root, WallTime,
};
use myko_journal::{Journal, MemoryJournal};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Clock, Entropy, Env, Identity, Node, Outcome as Learned, Step, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, note, relaxed};

struct Counting(u64);

impl Clock for Counting {
    fn now(&self) -> WallTime {
        WallTime(0)
    }
}

impl Entropy for Counting {
    fn fill(&mut self, bytes: &mut [u8]) {
        for part in bytes.chunks_mut(8) {
            self.0 += 1;
            let next = self.0.to_le_bytes();
            part.copy_from_slice(&next[..part.len()]);
        }
    }
}

struct Voters<J> {
    nodes: Vec<Node<J, Keypair>>,
    members: Vec<Member>,
    owner: PrincipalId,
    root: Root,
    /// The entries that every reader needs first.
    before: Vec<Entry>,
}

fn open<J: Journal>(seed: u8, journal: J) -> Outcome<Node<J, Keypair>> {
    let env = || Counting(u64::from(seed) << 32);
    Ok(Node::open(
        Identity::first(Keypair::from_seed(&[seed; 32])),
        journal,
        Build::opaque(),
        Env {
            clock: Box::new(env()),
            entropy: Box::new(env()),
        },
    )?)
}

impl<J: Journal> Voters<J> {
    /// `count` nodes, of which the first `voters` vote.
    fn new(voters: usize, journals: Vec<J>) -> Outcome<Self> {
        let mut nodes = Vec::new();
        let mut members = Vec::new();
        for (seed, journal) in (1_u8..).zip(journals) {
            let node = open(seed, journal)?;
            members.push(Member {
                node: node.id(),
                key: node.key(),
                roles: EVERY_ROLE,
                admission: node.admission(),
            });
            nodes.push(node);
        }
        let (owner, first) = nodes[0].found_principal(FoundPrincipal {
            nodes: NodeList::new(members[..voters].to_vec())?,
        })?;
        let (thing, second) = nodes[0].found_thing(owner, note())?;
        let before = vec![first, second];
        for node in nodes.iter_mut().skip(1) {
            for entry in &before {
                node.receive(&Delivery::Full(entry.clone()).encode())?;
            }
        }
        Ok(Self {
            nodes,
            members,
            owner,
            root: Root::Thing(thing),
            before,
        })
    }

    /// Carries every message until none is left. Answers the entries that the
    /// first node wrote.
    fn carry(&mut self, step: Step) -> Outcome<Vec<Entry>> {
        let first = self.nodes[0].id();
        let mut wire: VecDeque<(NodeId, NodeId, Message)> = VecDeque::new();
        let mut entries = Vec::new();
        let mut at = 0;
        let mut step = step;
        loop {
            let from = self.nodes[at].id();
            wire.extend(step.send.into_iter().map(|(to, what)| (from, to, what)));
            if from == first {
                for outcome in step.outcomes {
                    match outcome {
                        Learned::Decided { entries: some, .. } => entries.extend(some),
                        other => return Err(format!("not decided: {other:?}").into()),
                    }
                }
            }
            let Some((from, to, message)) = wire.pop_front() else {
                return Ok(entries);
            };
            let to = self.nodes.iter().position(|node| node.id() == to);
            at = to.ok_or("a stranger")?;
            let message = Message::decode(&message.encode())?;
            step = self.nodes[at].answer(from, message)?;
        }
    }

    fn change(&mut self, entity: &str, version: u64) -> Outcome<Step> {
        let draft = relaxed(entity, "title", &version.to_be_bytes())?;
        Ok(self.nodes[0].decide(self.root, Motion::from(&draft), RecordVersion(version))?)
    }

    fn hand_out(&mut self, entries: &[Entry]) -> Outcome {
        for node in self.nodes.iter_mut().skip(1) {
            for entry in entries {
                node.receive(&Delivery::Full(entry.clone()).encode())?;
            }
        }
        Ok(())
    }
}

fn disks(name: &str, count: usize) -> Outcome<(PathBuf, Vec<RedbJournal>)> {
    let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("sequence-cost-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&folder)?;
    let journals = (0..count)
        .map(|at| RedbJournal::open(&folder.join(format!("{at}.redb")), Options::default()))
        .collect::<Result<_, _>>()?;
    Ok((folder, journals))
}

fn a_second(count: u64, taken: Duration) -> f64 {
    f64::from(u32::try_from(count).unwrap_or(u32::MAX)) / taken.as_secs_f64()
}

fn decisions<J: Journal>(what: &str, mut voters: Voters<J>, count: u64) -> Outcome {
    let entries = voters.change("one", 1)?;
    voters.carry(entries)?;
    let start = Instant::now();
    for version in 2..count + 2 {
        let step = voters.change("one", version)?;
        voters.carry(step)?;
    }
    let taken = start.elapsed();
    println!(
        "{what}, {} voters: {:.0} decisions a second",
        voters.nodes.len(),
        a_second(count, taken)
    );
    let start = Instant::now();
    let mut entries = 0;
    let rounds = 10;
    for version in 1..=rounds {
        let mut step = Step::default();
        for entity in 0..100 {
            let next = voters.change(&format!("many-{entity}"), version)?;
            step.send.extend(next.send);
            step.outcomes.extend(next.outcomes);
        }
        entries += voters.carry(step)?.len();
    }
    assert_eq!(entries, 1_000);
    println!(
        "{what}, {} voters, 100 changes asked for at once: {:.0} changes a second",
        voters.nodes.len(),
        a_second(1_000, start.elapsed())
    );
    Ok(())
}

#[test]
#[ignore = "a measurement"]
fn decisions_a_second() -> Outcome {
    for voters in [1, 3, 5] {
        let journals = (0..voters).map(|_| MemoryJournal::new()).collect();
        decisions("in memory", Voters::new(voters, journals)?, 2_000)?;
    }
    for voters in [1, 3, 5] {
        let (folder, journals) = disks(&format!("decisions-{voters}"), voters)?;
        decisions("on disk", Voters::new(voters, journals)?, 100)?;
        std::fs::remove_dir_all(folder)?;
    }
    Ok(())
}

/// The last node comes and goes as a voter.
fn list_changes<J: Journal>(what: &str, mut all: Voters<J>, voters: usize, count: u64) -> Outcome {
    let mut bytes = 0;
    let start = Instant::now();
    for change in 0..count {
        let members = &all.members[..voters + usize::from(change % 2 == 0)];
        let nodes = NodeList::new(members.to_vec())?;
        let step = all.nodes[0].change_list(all.owner, nodes)?;
        let entries = all.carry(step)?;
        assert!(!entries.is_empty(), "the list changed");
        bytes = entries.iter().map(size).sum();
        all.hand_out(&entries)?;
    }
    println!(
        "{what}, {voters} voters and one more, by turns: {:?} a change, the last one is {bytes} \
         bytes of entries",
        start.elapsed() / u32::try_from(count)?
    );
    Ok(())
}

#[test]
#[ignore = "a measurement"]
fn a_change_of_the_list() -> Outcome {
    for voters in [1, 2, 4] {
        let journals = (0..=voters).map(|_| MemoryJournal::new()).collect();
        list_changes("in memory", Voters::new(voters, journals)?, voters, 100)?;
        let (folder, journals) = disks(&format!("list-{voters}"), voters + 1)?;
        list_changes("on disk", Voters::new(voters, journals)?, voters, 20)?;
        std::fs::remove_dir_all(folder)?;
    }
    Ok(())
}

fn size(entry: &Entry) -> usize {
    Delivery::Full(entry.clone()).encode().len()
}

/// The time that a new reader takes for each of `entries`, and their size.
fn read(before: &[Entry], entries: &[Entry]) -> Outcome<(Duration, usize)> {
    let mut reader = open(99, MemoryJournal::new())?;
    for entry in before {
        reader.receive(&Delivery::Full(entry.clone()).encode())?;
    }
    let bytes: Vec<_> = entries
        .iter()
        .map(|entry| Delivery::Full(entry.clone()).encode())
        .collect();
    let start = Instant::now();
    for entry in &bytes {
        assert_eq!(reader.receive(entry)?, Verdict::Accepted);
    }
    let count = u32::try_from(bytes.len())?;
    let sizes: usize = bytes.iter().map(Vec::len).sum();
    Ok((start.elapsed() / count, sizes / bytes.len()))
}

#[test]
#[ignore = "a measurement"]
fn what_a_reader_pays_for_a_proof() -> Outcome {
    for voters in [1, 3, 5] {
        let journals = || (0..voters).map(|_| MemoryJournal::new()).collect();
        let mut all = Voters::new(voters, journals())?;
        let mut entries = Vec::new();
        for version in 1..=500 {
            let draft = relaxed("one", "title", &u64::to_be_bytes(version))?;
            entries.push(all.nodes[0].write(all.root, draft)?);
        }
        let (time, bytes) = read(&all.before, &entries)?;
        println!("{voters} voters, a write that nobody votes on: {bytes} bytes, {time:?}");

        let mut all = Voters::new(voters, journals())?;
        let mut entries = Vec::new();
        for version in 1..=500 {
            let step = all.change("one", version)?;
            entries.extend(all.carry(step)?);
        }
        let (time, bytes) = read(&all.before, &entries)?;
        println!("{voters} voters, a decision of one change: {bytes} bytes, {time:?}");

        if voters == 1 {
            continue;
        }
        let mut all = Voters::new(voters, journals())?;
        let mut step = Step::default();
        for entity in 0..1_000 {
            let next = all.change(&format!("many-{entity}"), 1)?;
            step.send.extend(next.send);
            step.outcomes.extend(next.outcomes);
        }
        let entries = all.carry(step)?;
        let (time, bytes) = read(&all.before, &entries)?;
        println!("{voters} voters, a decision of 1,000 changes: {bytes} bytes an entry, {time:?}");
    }
    Ok(())
}
