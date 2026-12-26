//! Random histories of one owner's sequence of decisions, on real nodes.
//!
//! Five nodes take turns as the voters of one owner. One to five of them are
//! on the list. They decide versions of two notes and the level of a package,
//! change the list, and remove the key of a writer whose chain forked. Rival
//! proposers ask at any time. A message is lost, repeated, or arrives after
//! many later ones. A node stops and starts again between any two steps. A
//! commit fails, with all of it on disk or none, and the node then says
//! nothing until it is opened again. An older copy of a disk is put back, with
//! a new admission as the tool writes it. Voters sign receipts all along.
//!
//! Every answer of every voter is compared with [`plain_sequence`], the model's
//! voter, which shares no code with the node. So is every proposal: each
//! voter's page says whether it may be proposed. After every step the journal
//! holds exactly what the page says. Every vote and every promise that a node
//! handed out is written down. No node says two things in one round. From the
//! votes alone the test counts what is decided. No place is decided two ways.
//!
//! The test counts the receipts itself. What a majority of one list receipted
//! is finished, and no removal of the key cuts it, whatever the list became.
//!
//! From wherever a history ends, a majority that is up finishes the open
//! place, decides one more version of each record, raises the level, brings
//! every node onto the list, and removes the key. Every node, and one that was
//! not there, then says the same.
//!
//! Nodes that vote on nothing listen all along: one that hears what is true,
//! one that is behind, one that hears only voters that were taken off, and one
//! that hears both. Voters that were taken off go on signing: versions, lists
//! of their own and removals of keys, above the end of their list and beside
//! it. A node believes a decision only when it is finished on the line that the
//! node holds. In the end every node that heard everything says the same of
//! every entry, or names the two lists that it holds.
//!
//! One history of ten runs on redb. A node that stops there finds what was
//! synced and nothing after it, as after a power cut.
//!
//! `MYKO_SEQUENCES` sets how many histories run, `MYKO_SEQUENCES_THREADS` on
//! how many threads, `MYKO_SEQUENCES_FROM` the number of the first, and
//! `MYKO_SEQUENCES_REDB` that one of this many runs on redb.

#![allow(
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::arithmetic_side_effects
)]

mod redb_disk;
mod sequence_readers;

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    Act, Admission, ChainHead, ChainId, Content, Control, Cut, Decision, DecisionId, Delivery,
    Entry, EntryId, Finished, Keeps, KeptVote, Leaf, ListRefused, Majors, Message, Motion, NodeId,
    NodeList, Opened, OwnRound, Place, PrincipalId, Promise, RecordVersion, Root, Round, TypeName,
    WallTime,
};
use myko_journal::{Failure, MemoryJournal, Shelf};
use myko_node::{
    Awaiting, DecisionRefused, Lapse, LevelReading, Outcome as Learned, ProposalRefused, Removing,
    Shown as Value, Step, Verdict, WriteError,
};
use myko_proof_slice::{
    Disk, EVERY_ROLE, Mesh, Outcome, Who, note,
    plain::Plain,
    plain_sequence::{Cast, Change, Decision as Page, List, Proposed, Says, Shown, Voter},
    relaxed,
};
use redb_disk::RedbDisk;
use sequence_readers::{Hears, Lie, RECEIPTS, Reader, Readers, Says as Untrue};

/// Histories in an ordinary test run. The evidence run sets many more.
const DEFAULT_HISTORIES: u64 = 300;
const LAMPS: &str = "proof-slice-lamps";
const NODES: usize = 5;
const NOTES: usize = 2;
const FIELD: &str = "holder";
/// Above every level a history asks for before its end.
const LAST_LEVEL: u32 = 5;

/// Random numbers that repeat for a seed.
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
        usize::try_from(self.roll() % bound).unwrap_or(0)
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

/// A decision's name on paper: enough of it to tell it from every other.
fn named(decision: DecisionId) -> String {
    let name = decision.to_string();
    name.chars().rev().take(12).collect()
}

/// What the histories did, so that a run shows that it reached each case.
#[derive(Debug, Default)]
struct Tally(BTreeMap<&'static str, u64>);

impl Tally {
    fn one(&mut self, what: &'static str) {
        *self.0.entry(what).or_default() += 1;
    }

    fn most(&mut self, what: &'static str, count: u64) {
        let most = self.0.entry(what).or_default();
        *most = count.max(*most);
    }

    fn add(&mut self, other: &Self) {
        for (what, count) in &other.0 {
            if what.starts_with("most") {
                self.most(what, *count);
            } else {
                *self.0.entry(what).or_default() += count;
            }
        }
    }
}

/// What a node asked for since it was opened.
#[derive(Default)]
struct Wishes {
    list: Option<List>,
    removes: bool,
    /// The lowest level that it asked for.
    level: Option<u32>,
    /// Every message that it sent as a proposer. It sends some again.
    sent: BTreeSet<Vec<u8>>,
}

/// The votes for one place: what each voter signed in each round of a list.
type Ballots = BTreeMap<(String, (u64, usize)), BTreeMap<usize, String>>;

/// One round of one voter under one list.
type Term = (usize, String, (u64, usize));

struct History<J> {
    dice: Dice,
    mesh: Mesh<J>,
    owner: PrincipalId,
    root: Root,
    nodes: Vec<Who>,
    ids: Vec<NodeId>,
    /// Each node's place in the order of node ids, which is its name on paper.
    rank: Vec<usize>,
    /// The writer whose key is removed, and a copy of its machine.
    writer: [Who; 2],
    chain: ChainId,
    wire: Vec<(usize, usize, Message)>,
    entries: Vec<Entry>,
    paper: Vec<Voter>,
    wishes: Vec<Wishes>,
    /// Whether a statement of its own is with others or on disk.
    stated_only_here: Vec<bool>,
    promises: BTreeMap<Term, Promise>,
    /// Who voted for what in which round, by the decision below the place.
    votes: BTreeMap<String, Ballots>,
    pages: BTreeMap<String, Page>,
    decisions: BTreeMap<String, Decision>,
    lists: BTreeMap<String, List>,
    /// What each voter receipted of the writer's chain, by list.
    receipts: BTreeMap<String, BTreeMap<usize, BTreeSet<EntryId>>>,
    before: BTreeMap<EntryId, Option<EntryId>>,
    backups: Vec<Option<J>>,
    readers: Readers,
    /// It is on some lists and only signs receipts.
    witness: Who,
    /// Every admission that each node had, in order. Its place is its number.
    admissions: Vec<Vec<Admission>>,
    /// Whether a message of each node holds a part of what it hands over.
    in_parts: Vec<bool>,
    /// The newest admission that each node told each other one since that was
    /// opened.
    heard: Vec<BTreeMap<NodeId, Admission>>,
    values: u64,
    disks_fail: bool,
    tally: Tally,
}

/// The level that `motion` sets.
fn major_of(motion: &Motion) -> Option<u32> {
    motion.levels()?.get().values().copied().max()
}

fn level(major: u32) -> Outcome<Motion> {
    let (ty, subject) = Control::levels();
    Ok(Motion {
        ty,
        subject,
        edit: Majors::new([(LAMPS.into(), major)].into())
            .and_then(|majors| majors.edit())
            .ok_or("a level")?,
        ready: Vec::new(),
    })
}

fn value_of(motion: &Motion) -> Outcome<Vec<u8>> {
    let myko_entry::Edit::Fields(edits) = &motion.edit else {
        return Err("a note is set field by field".into());
    };
    let value = edits.edits().first().and_then(|edit| edit.value.as_ref());
    Ok(value.ok_or("a value")?.as_bytes().to_vec())
}

const fn is_majority(count: usize, of: usize) -> bool {
    count * 2 > of
}

impl<J: Disk> History<J> {
    fn new(number: u64) -> Outcome<Self> {
        let mut dice = Dice(number.wrapping_mul(0x5851_f42d_4c95_7f2d));
        let size = [1, 2, 3, 3, 3, 4, 5, 5][dice.below(8)];
        let mut mesh = Mesh::<J>::default();
        mesh.unaudited = true;
        let nodes = (0..NODES)
            .map(|at| mesh.start(&format!("node {at}")))
            .collect::<Outcome<Vec<_>>>()?;
        let writer = mesh.start("writer")?;
        let witness = mesh.start("witness")?;
        let carrier = mesh.start("carrier")?;
        let mut members: Vec<_> = nodes[..size].iter().map(|who| (*who, EVERY_ROLE)).collect();
        members.extend([(witness, RECEIPTS), (carrier, RECEIPTS)]);
        let mut all = Vec::new();
        for (name, hears) in [
            ("reader", Hears::Truth),
            ("reader behind", Hears::TheStart),
            ("reader misled", Hears::Lies),
            ("reader of both", Hears::Both),
        ] {
            all.push(Reader::new(mesh.start(name)?, hears));
        }
        let (owner, first) = mesh.found_principal(nodes[0], &members)?;
        let (thing, second) = mesh.found_thing(nodes[0], owner, &note())?;
        let root = Root::Thing(thing);
        let grant = mesh.grant(nodes[0], root, writer, "job")?;
        let listeners = all.iter().map(|reader| reader.who);
        let listeners: Vec<_> = listeners.chain([witness, carrier, writer]).collect();
        for who in nodes.iter().skip(1).chain(&listeners) {
            for entry in [&first, &second, &grant] {
                mesh.deliver(*who, entry)?;
            }
        }
        let draft = relaxed("job", FIELD, b"first")?;
        let third = mesh.write_under(writer, &grant, root, &draft)?;
        let twin = mesh.clone_machine(writer)?;
        let ids = nodes
            .iter()
            .map(|who| Ok(mesh.node(*who)?.id()))
            .collect::<Outcome<Vec<_>>>()?;
        let rank: Vec<usize> = ids
            .iter()
            .map(|id| ids.iter().filter(|other| *other < id).count())
            .collect();
        let founding = named(DecisionId::founding(&owner));
        let list: List = rank[..size].iter().map(|rank| (*rank, 0)).collect();
        let paper = rank
            .iter()
            .map(|rank| Voter::new(*rank, (founding.clone(), list.clone())))
            .collect();
        let chain = ChainId::of(&mesh.node(writer)?.key(), &root);
        let mut in_parts = Vec::new();
        for who in &nodes {
            let part = [1, 2000, 1 << 20, 1 << 20][dice.below(4)];
            mesh.node_mut(*who)?.set_part(part);
            in_parts.push(part < 1 << 20);
        }
        let admissions = nodes
            .iter()
            .map(|who| Ok(vec![mesh.node(*who)?.admission()]))
            .collect::<Outcome<_>>()?;
        let mut history = Self {
            dice,
            admissions,
            owner,
            root,
            ids,
            rank,
            writer: [writer, twin],
            chain,
            wire: Vec::new(),
            entries: Vec::new(),
            paper,
            wishes: (0..NODES).map(|_| Wishes::default()).collect(),
            stated_only_here: vec![false; NODES],
            promises: BTreeMap::new(),
            votes: BTreeMap::new(),
            pages: BTreeMap::new(),
            decisions: BTreeMap::new(),
            lists: [(founding, list)].into(),
            receipts: BTreeMap::new(),
            before: BTreeMap::new(),
            backups: (0..NODES).map(|_| None).collect(),
            readers: Readers::new(owner, root, carrier, all),
            witness,
            in_parts,
            heard: vec![BTreeMap::new(); NODES],
            values: 0,
            disks_fail: true,
            tally: Tally::default(),
            nodes,
            mesh,
        };
        history.tally.one("histories");
        for entry in [first, second, grant, third] {
            history.keep_entry(entry)?;
        }
        for at in 0..NODES {
            let reads = u32::try_from(history.dice.below(7))?.min(LAST_LEVEL);
            history.runs(at, reads)?;
        }
        Ok(history)
    }

    // What the paper calls things.

    fn place(&self, id: &NodeId) -> Outcome<usize> {
        let at = self.ids.iter().position(|one| one == id);
        Ok(at.ok_or("a stranger")?)
    }

    fn round(&self, round: &Round) -> Outcome<(u64, usize)> {
        Ok((round.number, self.rank[self.place(&round.proposer)?]))
    }

    fn list_of(&self, nodes: &NodeList) -> Outcome<List> {
        nodes
            .members()
            .iter()
            .filter(|member| member.roles.votes())
            .map(|member| {
                let at = self.place(&member.node)?;
                let admission = self.admission_number(at, member.admission)?;
                Ok((self.rank[at], admission))
            })
            .collect()
    }

    fn admission_number(&self, at: usize, admission: Admission) -> Outcome<u32> {
        let number = self.admissions[at].iter().position(|one| *one == admission);
        Ok(u32::try_from(
            number.ok_or("an admission that nobody had")?,
        )?)
    }

    /// Writes `decision` on a page of its own, once.
    fn page(&mut self, decision: &Decision) -> Outcome<Page> {
        let name = named(decision.id());
        if let Some(page) = self.pages.get(&name) {
            return Ok(page.clone());
        }
        let list = decision
            .list()
            .map(|change| self.list_of(&change.nodes))
            .transpose()?;
        let mut changes = Vec::new();
        for leaf in decision.leaves() {
            if let Act::Change(change) = &leaf.act {
                changes.push(Change {
                    record: format!("{:?}", change.motion.record(leaf.root)),
                    version: change.version.0,
                    last: named(change.last),
                });
            }
        }
        let page = Page {
            name: name.clone(),
            below: named(decision.below()),
            list,
            changes,
        };
        if let Some(list) = &page.list {
            self.lists.insert(name.clone(), list.clone());
        }
        self.readers.follows(decision);
        self.decisions.insert(name.clone(), decision.clone());
        self.pages.insert(name, page.clone());
        Ok(page)
    }

    fn shown(&self, promise: &Promise) -> Outcome<Shown> {
        let kept = promise
            .kept
            .map(|kept| {
                Ok::<_, Box<dyn std::error::Error>>((
                    self.round(&kept.round)?,
                    named(kept.decision),
                ))
            })
            .transpose()?;
        Ok(Shown {
            finished: named(promise.finished),
            kept,
        })
    }

    // What was handed out.

    /// Writes a vote down. A voter that signs two decisions in one round
    /// contradicts itself.
    fn voted(&mut self, by: usize, list: &str, round: (u64, usize), page: &Page) -> Outcome {
        let votes = self.votes.entry(page.below.clone()).or_default();
        let signed = votes
            .entry((list.to_owned(), round))
            .or_default()
            .entry(by)
            .or_insert_with(|| page.name.clone());
        if *signed != page.name {
            return Err(format!("{by} voted twice in round {round:?}").into());
        }
        let decided = self.decided_above(&page.below);
        if decided.len() > 1 {
            return Err(format!("one place is decided two ways: {decided:?}").into());
        }
        Ok(())
    }

    /// Every decision right above `below` that a majority voted for in one
    /// round of its list.
    fn decided_above(&self, below: &str) -> BTreeSet<String> {
        let mut decided = BTreeSet::new();
        for ((list, _), by) in self.votes.get(below).into_iter().flatten() {
            let Some(on) = self.lists.get(list) else {
                continue;
            };
            let names: BTreeSet<&String> = by.values().collect();
            for name in names {
                let count = by
                    .iter()
                    .filter(|(by, voted)| on.contains_key(by) && *voted == name)
                    .count();
                if is_majority(count, on.len()) {
                    decided.insert(name.clone());
                }
            }
        }
        decided
    }

    /// The votes of `finished` were handed out, or its one voter decided it.
    fn is_true(&mut self, finished: &Finished) -> Outcome<Page> {
        let page = self.page(&finished.decision)?;
        let list = named(finished.decision.under());
        let round = self.round(&finished.proof.round)?;
        let voters = self.lists.get(&list).ok_or("an unknown list")?.len();
        for vote in finished.proof.votes() {
            let by = self.rank[self.place(&vote.voter)?];
            if voters == 1 {
                self.voted(by, &list, round, &page)?;
            }
            let term = (list.clone(), round);
            let ballots = self.votes.get(&page.below);
            let signed = ballots.and_then(|ballots| ballots.get(&term)?.get(&by));
            if signed != Some(&page.name) {
                return Err(format!("{by} is said to have voted for {}", page.name).into());
            }
        }
        if !self.decided_above(&page.below).contains(&page.name) {
            return Err("a decision is told that nobody made".into());
        }
        Ok(page)
    }

    /// Checks what `at` sends, and writes it down. `answers` holds what the
    /// page says to the message it was handed.
    fn sends(&mut self, at: usize, step: &Step) -> Outcome<Vec<Says>> {
        let mut says = Vec::new();
        let own = self.rank[at];
        for (to, message) in &step.send {
            let to = self.place(to)?;
            let bytes = message.encode();
            self.wire.push((at, to, Message::decode(&bytes)?));
            match message {
                Message::Promised {
                    term,
                    promise,
                    kept,
                } => {
                    let shown = self.shown(promise)?;
                    let whole = kept.as_ref().map(|kept| named(kept.id()));
                    if whole != shown.kept.as_ref().map(|(_, name)| name.clone()) {
                        return Err("a promise shows its vote without the decision".into());
                    }
                    let term = (own, named(term.list), self.round(&term.round)?);
                    if self.promises.insert(term, *promise).is_some() {
                        return Err(format!("{at} promised one round twice").into());
                    }
                    says.push(Says::Promises(shown));
                }
                Message::Voted { term, decision, .. } => {
                    let name = named(*decision);
                    let page = self.pages.get(&name).ok_or("a new decision")?.clone();
                    let round = self.round(&term.round)?;
                    self.voted(own, &named(term.list), round, &page)?;
                    says.push(Says::Votes(name));
                }
                Message::Outranked { own, .. } => {
                    says.push(Says::At(own.map(|own| self.round(&own)).transpose()?));
                }
                Message::Decisions { above, .. } => {
                    let mut names = Vec::new();
                    for finished in above {
                        names.push(self.is_true(finished)?.name);
                    }
                    says.push(Says::Hands(names));
                }
                Message::Behind { finished, .. } => {
                    says.push(Says::LacksAfter(named(*finished)));
                }
                Message::Stated { finished, said, .. } => {
                    if named(*finished) != self.paper[at].newest() {
                        return Err("a statement is above an older decision".into());
                    }
                    if said.receipts.is_some() {
                        self.paper[at].stated = Some(named(*finished));
                        self.stated_only_here[at] = false;
                        self.tally.one("statements of receipts");
                    }
                }
                Message::Lacks { .. }
                | Message::Entries { .. }
                | Message::Leads { .. }
                | Message::Way { .. } => {}
                Message::Prepare { .. } | Message::Propose(_) | Message::Ask { .. } => {
                    if self.wishes[at].sent.insert(bytes) {
                        self.proposes(at, message)?;
                    }
                }
            }
        }
        Ok(says)
    }

    /// Holds what a proposer sends for the first time to its own page.
    fn proposes(&mut self, at: usize, message: &Message) -> Outcome {
        match message {
            Message::Prepare { term, finished } => {
                let (list, round) = (named(term.list), self.round(&term.round)?);
                let page = &mut self.paper[at];
                let own = page.own_round().unwrap_or((0, 0));
                let is_own = round.1 == self.rank[at] && list == page.list().0;
                if !is_own || named(*finished) != page.newest() {
                    return Err(format!("{at} asks for a round that is not its own").into());
                }
                if round > own {
                    if round.0 != own.0 + 1 || !page.votes() {
                        return Err(format!("{at} skips a round").into());
                    }
                    // It promised the round to itself.
                    page.round = Some((list, round));
                    self.tally.one("rounds");
                }
            }
            Message::Propose(proposal) => {
                let page = self.page(&proposal.decision)?;
                let list = named(proposal.term.list);
                let round = self.round(&proposal.term.round)?;
                let asked = self.asked(proposal, page.clone())?;
                for (by, shown) in &asked.promises {
                    let term = (*by, list.clone(), round);
                    if *by != self.rank[at]
                        && self
                            .promises
                            .get(&term)
                            .map(|promise| self.shown(promise))
                            .transpose()?
                            .as_ref()
                            != Some(shown)
                    {
                        return Err(format!("{by} did not promise that").into());
                    }
                }
                let own = self.rank[at];
                let answer = self.paper[at].asked_to_vote(own, &asked);
                if answer != Some(Says::Votes(page.name.clone())) {
                    return Err(format!("{at} proposes what its page forbids: {answer:?}").into());
                }
                if asked.promises.values().any(|shown| {
                    shown
                        .kept
                        .as_ref()
                        .is_some_and(|(_, name)| *name == page.name)
                }) {
                    self.tally.one("half decided places taken up");
                } else {
                    self.leaves_no_list_that_it_knows_dead(at, &list, &proposal.decision)?;
                }
                if page.list.is_some() {
                    self.stated_only_here[at] = false;
                }
                self.voted(own, &list, round, &page)?;
            }
            Message::Ask { finished, .. } if named(*finished) != self.paper[at].newest() => {
                return Err("it asks above an older decision".into());
            }
            _ => {}
        }
        Ok(())
    }

    fn asked(&self, proposal: &myko_entry::Proposal, decision: Page) -> Outcome<Proposed> {
        let promises = proposal
            .promises
            .iter()
            .map(|promise| {
                let by = self.rank[self.place(&promise.voter)?];
                Ok((by, self.shown(promise)?))
            })
            .collect::<Outcome<_>>()?;
        Ok(Proposed {
            list: named(proposal.term.list),
            round: self.round(&proposal.term.round)?,
            decision,
            promises,
        })
    }

    /// Notes what `at` learned in a step.
    fn learned(&mut self, at: usize, step: &Step) -> Outcome {
        for outcome in &step.outcomes {
            match outcome {
                Learned::Decided { finished, entries } => {
                    let page = self.is_true(finished)?;
                    self.paper[at].told(std::slice::from_ref(&page));
                    if self.paper[at].place(&page.name).is_none() {
                        return Err("a decision does not follow the line".into());
                    }
                    self.alone(at, finished)?;
                    for entry in entries {
                        self.keep_entry(entry.clone())?;
                    }
                    self.tally.one(if page.list.is_some() {
                        "changes of the list told"
                    } else if page.changes.is_empty() {
                        "other decisions told"
                    } else {
                        "changes told"
                    });
                }
                Learned::Forgotten(mark) => {
                    return Err(format!("{at} is shown {mark:?} without the tool").into());
                }
                Learned::Refused(ProposalRefused::Decision(DecisionRefused::List(
                    ListRefused::AdmissionReplaced(_),
                ))) => {
                    self.wishes[at].list = None;
                    self.tally
                        .one("lists given up for a voter that was put back");
                }
                Learned::Refused(ProposalRefused::Decision(DecisionRefused::Removal(_))) => {
                    self.tally.one("removals that lacked an entry");
                }
                // Its own wish, which waited while a higher level was decided.
                Learned::Refused(ProposalRefused::Decision(DecisionRefused::LowersALevel))
                    if self.wishes[at].level.is_some()
                        && self.wishes[at].level < self.level_at(at)? =>
                {
                    self.tally.one("levels that others raised further");
                }
                Learned::Refused(why) => {
                    return Err(format!("{at} refuses what an honest node sent: {why}").into());
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// A proposer that is free counts nothing that a voter accepted under an
    /// admission that it replaced, as far as the proposer heard.
    fn leaves_no_list_that_it_knows_dead(
        &self,
        at: usize,
        list: &str,
        decision: &Decision,
    ) -> Outcome {
        let Some(change) = decision.list() else {
            return Ok(());
        };
        let before = self.lists.get(list).ok_or("an unknown list")?;
        let page = &self.pages[&named(decision.id())];
        let after = page.list.as_ref().ok_or("a list")?;
        let mut left = 0;
        for (rank, admission) in after {
            let place = self.rank.iter().position(|one| one == rank);
            let node = self.ids[place.ok_or("a node")?];
            let named = change.nodes.voter(&node).ok_or("a voter")?.admission;
            let is_replaced = self.heard[at].get(&node).is_some_and(|now| *now > named);
            left += usize::from(!is_replaced);
            if is_replaced && before.get(rank) != Some(admission) {
                return Err(format!("{at} adds {place:?}, which has another admission").into());
            }
            if is_replaced && change.accepted_by().any(|by| by == node) {
                return Err(format!("{at} counts what {place:?} accepted before").into());
            }
        }
        if !is_majority(left, after.len()) {
            return Err(format!("{at} decides on a list that it knows cannot decide").into());
        }
        Ok(())
    }

    /// A voter that decides alone takes its first round with the decision.
    fn alone(&mut self, at: usize, finished: &Finished) -> Outcome {
        let list = named(finished.decision.under());
        let voters = self.lists.get(&list).ok_or("an unknown list")?.len();
        let is_its_own = finished
            .proof
            .votes()
            .iter()
            .any(|vote| vote.voter == self.ids[at]);
        if voters > 1 || !is_its_own {
            return Ok(());
        }
        self.leaves_no_list_that_it_knows_dead(at, &list, &finished.decision)?;
        if self.paper[at]
            .round
            .as_ref()
            .is_none_or(|own| own.0 != list)
        {
            self.paper[at].round = Some((list, self.round(&finished.proof.round)?));
        }
        let states = |leaf: &Leaf| matches!(leaf.act, Act::List(_) | Act::Removal(_));
        let below = finished.decision.below();
        // Or it stated them for a removal that it could not judge, and decided
        // something else in the same step.
        let name = Keeps::Statement.name(self.owner);
        let on_disk = self.disk(at)?.note(&name)?;
        let was_for_nothing = on_disk.is_some_and(|note| note == below.encode());
        if finished.decision.leaves().iter().any(states) || was_for_nothing {
            // It stated its receipts to itself, in the same step.
            self.paper[at].stated = Some(named(finished.decision.below()));
        }
        Ok(())
    }

    // The disk against the page.

    /// What the journal of `at` holds, put on a page.
    fn on_disk(&mut self, at: usize) -> Outcome<Voter> {
        let journal = self.mesh.node(self.nodes[at])?.journal();
        let read = |keeps: Keeps| journal.note(&keeps.name(self.owner));
        let round = read(Keeps::Round)?
            .map(|note| OwnRound::decode(&note))
            .transpose()?;
        let vote = read(Keeps::Vote)?
            .map(|note| KeptVote::decode(&note))
            .transpose()?;
        let stated = read(Keeps::Statement)?
            .map(|note| DecisionId::decode(&note))
            .transpose()?;
        let mut finished = Vec::new();
        while let Some(note) = journal.note(&Finished::name(
            self.owner,
            u64::try_from(finished.len())? + 1,
        ))? {
            finished.push(Finished::decode(&note)?);
        }
        let mut page = Voter::new(self.rank[at], self.paper[at].founding.clone());
        page.admission = self.paper[at].admission;
        page.round = round
            .map(|own| {
                Ok::<_, Box<dyn std::error::Error>>((named(own.list), self.round(&own.round)?))
            })
            .transpose()?;
        page.stated = stated.map(named);
        if let Some(kept) = vote {
            page.vote = Some(Cast {
                list: named(kept.decision.under()),
                round: self.round(&kept.round)?,
                decision: self.page(&kept.decision)?,
            });
        }
        for finished in finished {
            page.line.push(self.is_true(&finished)?);
        }
        Ok(page)
    }

    fn holds_what_the_page_says(&mut self, at: usize) -> Outcome {
        // What it states to itself is stored with whatever leaves next.
        let node = self.mesh.node(self.nodes[at])?;
        let is_stating = node
            .waiting()?
            .iter()
            .any(|waiting| waiting.owner == self.owner && waiting.is_stating);
        if is_stating && !self.paper[at].is_stating() {
            let wishes = &self.wishes[at];
            if wishes.list.is_none() && !wishes.removes {
                return Err(format!("{at} states its receipts for nobody").into());
            }
            self.paper[at].stated = Some(self.paper[at].newest().to_owned());
            self.stated_only_here[at] = true;
        }
        if is_stating != self.paper[at].is_stating() {
            return Err(format!("{at} forgot that it stated its receipts").into());
        }
        let mut disk = self.on_disk(at)?;
        if self.stated_only_here[at] {
            disk.stated.clone_from(&self.paper[at].stated);
        }
        if disk != self.paper[at] {
            return Err(format!("{at} holds {disk:?}\nand not {:?}", self.paper[at]).into());
        }
        Ok(())
    }

    // Disks that fail, and starts.

    /// Now and then, makes a node's next commit fail.
    fn set_to_fail(&mut self, at: usize) -> Outcome<Option<Failure>> {
        if !self.disks_fail || !self.dice.chance(4) {
            return Ok(None);
        }
        let failure = if self.dice.chance(50) {
            Failure::Everything
        } else {
            Failure::Nothing
        };
        self.disk(at)?.fail_next(Some(failure));
        Ok(Some(failure))
    }

    fn cannot_fail(&self, at: usize) -> Outcome {
        self.disk(at)?.fail_next(None);
        Ok(())
    }

    fn disk(&self, at: usize) -> Outcome<&J> {
        Ok(self.mesh.node(self.nodes[at])?.journal())
    }

    /// A commit of `at` failed. The node says nothing more. Opened again, it
    /// holds what it held before, or the one commit that was whole after all.
    /// `after` is its page when that commit was all it had to do.
    fn failed(&mut self, at: usize, before: Voter, after: Option<Voter>, how: Failure) -> Outcome {
        let owner = self.owner;
        let other = self.ids[(at + 1) % NODES];
        let node = self.mesh.node_mut(self.nodes[at])?;
        let behind = Message::Behind {
            owner,
            finished: DecisionId::founding(&owner),
            admission: Admission {
                since: WallTime(1),
                id: [7; 16],
            },
        };
        if node.answer(other, behind).is_ok() || node.finish(owner).is_ok() {
            return Err(format!("{at} spoke after its disk failed").into());
        }
        let is_stored = matches!(how, Failure::Everything);
        self.tally.one(if is_stored {
            "failed commits that were whole"
        } else {
            "failed commits"
        });
        let was_only_here = self.stated_only_here[at];
        self.opens_again(at, None)?;
        let disk = self.on_disk(at)?;
        let mut held = before;
        if was_only_here {
            held.stated.clone_from(&disk.stated);
        }
        let fits = match (is_stored, after) {
            (false, _) => disk == held,
            (true, Some(after)) => disk == after,
            (true, None) => {
                disk.line.starts_with(&held.line)
                    && (disk.list().0 != held.list().0 || disk.own_round() >= held.own_round())
                    && (disk.vote == held.vote
                        || disk.vote.as_ref().map(|cast| cast.round) >= held.own_round())
            }
        };
        if !fits {
            return Err(format!("{at} finds {disk:?}\nafter {held:?}").into());
        }
        self.paper[at] = disk;
        self.takes_stored_entries(at)
    }

    fn takes_stored_entries(&mut self, at: usize) -> Outcome {
        let stored = self.disk(at)?.everything()?;
        for record in stored {
            if let Delivery::Full(entry) = record.delivery()
                && record.shelf == Shelf::Accepted
            {
                self.keep_entry(entry.clone())?;
            }
        }
        Ok(())
    }

    /// Stops `at` and opens it, on `disk` if that is another one.
    fn opens_again(&mut self, at: usize, disk: Option<J>) -> Outcome {
        match disk {
            Some(disk) => self.mesh.roll_back(self.nodes[at], disk)?,
            None => self.mesh.restart(self.nodes[at])?,
        }
        self.wishes[at] = Wishes::default();
        self.heard[at].clear();
        self.stated_only_here[at] = false;
        Ok(())
    }

    fn restart(&mut self, at: usize) -> Outcome {
        self.holds_what_the_page_says(at)?;
        let was_only_here = self.stated_only_here[at];
        self.opens_again(at, None)?;
        if was_only_here {
            self.paper[at].stated = self.on_disk(at)?.stated;
        }
        self.tally.one("restarts");
        self.holds_what_the_page_says(at)
    }

    /// Starts `at` as a build that reads the package up to this major.
    fn runs(&mut self, at: usize, reads: u32) -> Outcome {
        self.restart(at)?;
        let build = self.mesh.build(self.nodes[at])?.reading(LAMPS, reads);
        self.mesh.install(self.nodes[at], build)
    }

    /// The lists that may have to decide from here on: the newest that a node
    /// holds, each that is voted for above it or kept, and each that is wanted.
    fn lists_in_play(&self) -> Vec<List> {
        let mut lists = self.lists_voted_for();
        lists.extend(self.wishes.iter().filter_map(|wishes| wishes.list.clone()));
        lists
    }

    fn lists_voted_for(&self) -> Vec<List> {
        let newest = self.furthest();
        let mut lists = vec![newest.list().1.clone()];
        for (below, votes) in &self.votes {
            let place = newest.place(below);
            if place.is_none_or(|place| place == newest.line.len()) {
                let names = votes.values().flat_map(BTreeMap::values);
                lists.extend(names.filter_map(|name| self.lists.get(name).cloned()));
            }
        }
        // A vote may be on a disk and with nobody, when the commit failed.
        let kept = self.paper.iter().filter_map(Voter::kept);
        lists.extend(kept.filter_map(|cast| cast.decision.list.clone()));
        lists
    }

    /// The page of the node that holds the most decisions.
    fn furthest(&self) -> &Voter {
        let mut furthest = &self.paper[0];
        for page in &self.paper {
            if page.line.len() > furthest.line.len() {
                furthest = page;
            }
        }
        furthest
    }

    /// Whether every list in play still has a majority without `gone`, and
    /// somebody else holds the newest decision.
    fn can_go_on_without(&self, gone: &BTreeSet<usize>) -> bool {
        self.can_go_on_with(&self.lists_in_play(), gone)
    }

    fn can_go_on_with(&self, lists: &[List], gone: &BTreeSet<usize>) -> bool {
        let height = self.furthest().line.len();
        let is_held =
            (0..NODES).any(|at| !gone.contains(&at) && self.paper[at].line.len() == height);
        is_held
            && lists.iter().all(|list| {
                let left = list.iter().filter(|(rank, admission)| {
                    let at = self.rank.iter().position(|one| one == *rank);
                    at.is_some_and(|at| {
                        !gone.contains(&at) && self.paper[at].admission == **admission
                    })
                });
                is_majority(left.count(), list.len())
            })
    }

    /// The tool puts an older copy of the disk of `at` back. Now and then that
    /// is a node that a list needs which is wanted and not voted for yet.
    fn put_back(&mut self, at: usize) -> Outcome {
        let lists = if self.dice.chance(40) {
            self.lists_voted_for()
        } else {
            self.lists_in_play()
        };
        if self.backups[at].is_none() || !self.can_go_on_with(&lists, &BTreeSet::from([at])) {
            let disk = self.mesh.snapshot(self.nodes[at])?;
            self.backups[at] = Some(disk);
            return Ok(());
        }
        let disk = self.backups[at].take();
        self.opens_again(at, disk)?;
        self.mesh.advance(1);
        let admission = self.mesh.node_mut(self.nodes[at])?.renew_admission()?;
        self.admissions[at].push(admission);
        self.paper[at] = self.on_disk(at)?;
        self.paper[at].admission = self.admission_number(at, admission)?;
        self.tally.one("disks put back");
        // It tells the others of its admission.
        let step = self.mesh.node_mut(self.nodes[at])?.catch_up(self.owner)?;
        self.sends(at, &step)?;
        self.holds_what_the_page_says(at)
    }

    // Messages.

    fn deliver(&mut self, from: usize, to: usize, message: &Message) -> Outcome {
        let before = self.paper[to].clone();
        let mut after = before.clone();
        let sender = self.rank[from];
        // What the page says to it. `None` where only a proposer goes on.
        let expected: Option<Vec<Says>> = match message {
            Message::Prepare { term, finished } => Some(after.asked_to_promise(
                sender,
                &named(term.list),
                self.round(&term.round)?,
                &named(*finished),
            )),
            Message::Propose(proposal) => {
                let page = self.page(&proposal.decision)?;
                let asked = self.asked(proposal, page)?;
                Some(after.asked_to_vote(sender, &asked).into_iter().collect())
            }
            Message::Ask { finished, .. } => after.asked_to_state(sender, &named(*finished)),
            Message::Decisions { above, .. } => {
                let above = above
                    .iter()
                    .map(|finished| self.is_true(finished))
                    .collect::<Outcome<Vec<_>>>()?;
                after.told(&above);
                None
            }
            _ => None,
        };
        let is_a_voters = matches!(message, Message::Prepare { .. } | Message::Propose(_));
        let is_told = matches!(message, Message::Decisions { .. });
        let shown_after = match message {
            Message::Behind { finished, .. } => before.place(&named(*finished)),
            _ => None,
        };
        let failure = self.set_to_fail(to)?;
        let from_id = self.ids[from];
        match message {
            Message::Behind { admission, .. } | Message::Stated { admission, .. } => {
                let heard = self.heard[to].entry(from_id).or_insert(*admission);
                *heard = admission.max(heard).to_owned();
            }
            _ => {}
        }
        let answered = self
            .mesh
            .node_mut(self.nodes[to])?
            .answer(from_id, message.clone());
        let step = match (answered, failure) {
            (Ok(step), _) => step,
            (Err(_), Some(how)) => {
                return self.failed(to, before, is_a_voters.then_some(after), how);
            }
            (Err(error), None) => return Err(error.into()),
        };
        self.cannot_fail(to)?;
        // It judges a removal when it holds the entries of the cut, and is
        // asked again then.
        let lacks_a_cut = step
            .send
            .iter()
            .any(|(_, message)| matches!(message, Message::Lacks { .. }));
        let expected = expected.map(|says| if lacks_a_cut { Vec::new() } else { says });
        if lacks_a_cut {
            self.tally.one("voters that lacked an entry of a cut");
        } else if is_a_voters || is_told {
            self.paper[to] = after;
        }
        self.learned(to, &step)?;
        let says = self.sends(to, &step)?;
        if let Some(expected) = expected {
            let is_part = |(said, all): (&Says, &Says)| match (said, all) {
                (Says::Hands(some), Says::Hands(all)) => {
                    self.in_parts[to] && !some.is_empty() && all.starts_with(some)
                }
                _ => said == all,
            };
            if says.len() != expected.len()
                || says != expected && !says.iter().zip(&expected).all(is_part)
            {
                return Err(format!("{to} says {says:?}, not {expected:?}, to {message:?}").into());
            }
            for one in &says {
                self.tally.one(match one {
                    Says::Promises(shown) if shown.kept.is_some() => "promises that show a vote",
                    Says::Promises(_) => "promises",
                    Says::Votes(_) => "votes",
                    Says::At(_) => "outranked",
                    Says::Hands(_) => "handed over what is finished",
                    Says::LacksAfter(_) => "behind",
                    Says::No(_) => "refused",
                });
            }
        } else if let Some(known) = shown_after {
            self.hands_over(to, from, known, &says)?;
        }
        self.holds_what_the_page_says(to)
    }

    /// `at` hands over every decision above the `known` ones, or as many as
    /// `to` may have when that is on no list of its.
    fn hands_over(&self, at: usize, to: usize, known: usize, says: &[Says]) -> Outcome {
        let page = &self.paper[at];
        let above: Vec<_> = page
            .line
            .iter()
            .skip(known)
            .map(|one| one.name.clone())
            .collect();
        let handed: Vec<_> = says
            .iter()
            .filter_map(|one| match one {
                Says::Hands(names) => Some(names.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        let may_have_all = page.list().1.contains_key(&self.rank[to]) && !self.in_parts[at];
        if handed != above && (may_have_all || !above.starts_with(&handed)) {
            return Err(format!("{at} hands over {handed:?} of {above:?}").into());
        }
        Ok(())
    }

    // Entries and receipts.

    fn keep_entry(&mut self, entry: Entry) -> Outcome {
        let id = entry.header().id();
        if self.before.contains_key(&id) {
            return Ok(());
        }
        self.readers.reads(&entry)?;
        let before = match &entry.header().fields().place {
            Place::Next(link) => Some(link.previous()),
            Place::First { .. } | Place::Transient { .. } => None,
        };
        self.before.insert(id, before);
        self.entries.push(entry);
        Ok(())
    }

    /// `head` and every entry before it.
    fn up_to(&self, head: EntryId) -> BTreeSet<EntryId> {
        std::iter::successors(Some(head), |at| self.before.get(at).copied().flatten()).collect()
    }

    fn signs_a_receipt(&mut self, at: usize) -> Outcome {
        let failure = self.set_to_fail(at)?;
        let signed = self.mesh.node_mut(self.nodes[at])?.sign_receipt(self.root);
        let is_stating = self.paper[at].is_stating() && self.paper[at].votes();
        match (signed, failure) {
            (Ok(entry), _) => {
                self.cannot_fail(at)?;
                let Opened::Content(Content::Receipt(receipt)) = entry.open()? else {
                    return Err("a receipt".into());
                };
                let list = named(receipt.list);
                let rank = self.rank[at];
                if is_stating {
                    return Err(format!("{at} signs a receipt that it did not state").into());
                }
                let named = self.lists.get(&list).and_then(|list| list.get(&rank));
                if named != Some(&self.paper[at].admission) {
                    return Err(format!("{at} signs a receipt and is on no list").into());
                }
                let covered: BTreeSet<EntryId> = receipt
                    .heads()
                    .iter()
                    .filter(|head| head.chain == self.chain)
                    .flat_map(|head| self.up_to(head.entry))
                    .collect();
                let all = self
                    .receipts
                    .entry(list)
                    .or_default()
                    .entry(rank)
                    .or_default();
                all.extend(covered);
                self.keep_entry(entry)?;
                self.tally.one("receipts");
            }
            (Err(WriteError::ReceiptsStated), _) if is_stating => {
                self.cannot_fail(at)?;
                self.tally.one("receipts that wait for a decision");
            }
            (
                Err(
                    WriteError::NotAdmitted
                    | WriteError::NotAccepted(
                        Verdict::Refused(_)
                        | Verdict::Pending(Awaiting::List(_) | Awaiting::Decisions(_)),
                    ),
                ),
                _,
            ) => self.cannot_fail(at)?,
            (Err(WriteError::Journal(_)), Some(how)) => {
                let page = self.paper[at].clone();
                self.failed(at, page, None, how)?;
            }
            (Err(error), _) => return Err(error.into()),
        }
        self.holds_what_the_page_says(at)
    }

    /// Every entry of the writer that a majority of one list receipted.
    fn finished_rows(&self) -> BTreeSet<EntryId> {
        let mut finished = BTreeSet::new();
        for (list, by) in &self.receipts {
            let voters = self.lists.get(list).map_or(usize::MAX / 2, BTreeMap::len);
            let mut counts: BTreeMap<EntryId, usize> = BTreeMap::new();
            for entry in by.values().flatten() {
                *counts.entry(*entry).or_default() += 1;
            }
            let of_a_majority = counts
                .into_iter()
                .filter(|(_, count)| is_majority(*count, voters));
            finished.extend(of_a_majority.map(|(entry, _)| entry));
        }
        finished
    }

    fn hand(&mut self, to: usize, entry: &Entry) -> Outcome<Option<Verdict>> {
        let failure = self.set_to_fail(to)?;
        let bytes = Delivery::Full(entry.clone()).encode();
        let taken = self.mesh.node_mut(self.nodes[to])?.receive(&bytes);
        match (taken, failure) {
            (Ok(verdict), _) => {
                self.cannot_fail(to)?;
                if self.disks_fail {
                    self.holds_what_the_page_says(to)?;
                }
                if self.mesh.node(self.nodes[to])?.forgotten().is_some() {
                    return Err(
                        format!("{to} was put back by the tool, and is shown a vote").into(),
                    );
                }
                Ok(Some(verdict))
            }
            (Err(_), Some(how)) => {
                let page = self.paper[to].clone();
                self.failed(to, page, None, how)?;
                Ok(None)
            }
            (Err(error), None) => Err(error.into()),
        }
    }

    // What nodes are asked for.

    /// Has `at` ask for something. Answers nothing when it may not vote.
    fn asks(
        &mut self,
        at: usize,
        ask: impl FnOnce(&mut myko_node::Node<J, myko_entry::Keypair>) -> Result<Step, WriteError>,
    ) -> Outcome {
        let before = self.paper[at].clone();
        let failure = self.set_to_fail(at)?;
        let asked = ask(self.mesh.node_mut(self.nodes[at])?);
        let step = match (asked, failure) {
            (Ok(step), _) if before.votes() => step,
            (Ok(_), _) => return Err(format!("{at} does not vote, and asks").into()),
            (Err(WriteError::NotAVoter), _) if !before.votes() => {
                self.cannot_fail(at)?;
                return Ok(());
            }
            (Err(WriteError::Level(_)), _) => {
                self.cannot_fail(at)?;
                return Ok(());
            }
            (Err(WriteError::Journal(_)), Some(how)) => return self.failed(at, before, None, how),
            (Err(error), _) => return Err(format!("{at}: {error}").into()),
        };
        self.cannot_fail(at)?;
        self.learned(at, &step)?;
        self.sends(at, &step)?;
        self.holds_what_the_page_says(at)
    }

    fn motion(&mut self, record: usize) -> Outcome<Motion> {
        if record == NOTES {
            return level(u32::try_from(self.dice.below(4) + 1)?);
        }
        self.values += 1;
        let value = format!("value {}", self.values);
        let draft = relaxed(&format!("note {record}"), FIELD, value.as_bytes())?;
        Ok(Motion::from(&draft))
    }

    /// The level that `at` holds as decided.
    fn level_at(&self, at: usize) -> Outcome<Option<u32>> {
        let record = format!("{:?}", level(LAST_LEVEL)?.record(self.root));
        let (_, name) = self.paper[at].last(&record);
        let leaves = self
            .decisions
            .get(name)
            .into_iter()
            .flat_map(Decision::leaves);
        Ok(leaves
            .filter_map(|leaf| match &leaf.act {
                Act::Change(change) => major_of(&change.motion),
                _ => None,
            })
            .max())
    }

    fn asks_for(&mut self, at: usize, motion: Motion, off: u64) -> Outcome {
        if let Some(asked) = major_of(&motion) {
            let lowest = &mut self.wishes[at].level;
            *lowest = Some(lowest.map_or(asked, |level| level.min(asked)));
        }
        let root = self.root;
        let record = format!("{:?}", motion.record(root));
        let version = RecordVersion(self.paper[at].last(&record).0 + off);
        self.asks(at, |node| node.decide(root, motion, version))
    }

    fn members(&mut self, on: &BTreeSet<usize>) -> Outcome<NodeList> {
        let mut members = on
            .iter()
            .map(|at| self.mesh.member(self.nodes[*at], EVERY_ROLE))
            .collect::<Outcome<Vec<_>>>()?;
        if self.dice.chance(50) {
            members.push(self.mesh.member(self.witness, RECEIPTS)?);
        }
        Ok(NodeList::new(members)?)
    }

    fn asks_for_list(&mut self, at: usize, on: &BTreeSet<usize>, removes: bool) -> Outcome {
        let nodes = self.members(on)?;
        if self.paper[at].votes() {
            self.wishes[at].list = Some(self.list_of(&nodes)?);
            self.wishes[at].removes |= removes;
        }
        let (owner, root) = (self.owner, self.root);
        let key = self.mesh.node(self.writer[0])?.key();
        self.asks(at, |node| {
            if removes {
                let removal = [(root, key, Removing::KeepsFinished)];
                node.change_list_removing(owner, nodes, removal)
            } else {
                node.change_list(owner, nodes)
            }
        })
    }

    fn removes_the_key(&mut self, at: usize) -> Outcome {
        self.wishes[at].removes = true;
        let root = self.root;
        let key = self.mesh.node(self.writer[0])?.key();
        self.asks(at, |node| {
            node.remove_key(root, key, Removing::KeepsFinished)
        })
    }

    /// Has the key removed after a row that the owner chose.
    fn cuts_the_key(&mut self, at: usize) -> Outcome {
        let rows: Vec<ChainHead> = self
            .entries
            .iter()
            .map(Entry::header)
            .filter(|header| header.chain() == self.chain)
            .filter_map(|header| {
                Some(ChainHead {
                    chain: header.chain(),
                    number: header.number()?,
                    entry: header.id(),
                })
            })
            .collect();
        let row = rows[self.dice.below(rows.len())];
        if self.paper[at].votes() {
            self.wishes[at].removes = true;
        }
        let root = self.root;
        let key = self.mesh.node(self.writer[0])?.key();
        self.asks(at, |node| {
            node.remove_key(root, key, Removing::Here(vec![row]))
        })?;
        self.tally.one("removals at a chosen row asked for");
        Ok(())
    }

    // Readers, and voters that were taken off.

    /// The lists that ended, each with the change that ended it.
    fn ended_lists(&self) -> Vec<(DecisionId, DecisionId)> {
        let line = &self.furthest().line;
        let mut list = DecisionId::founding(&self.owner);
        let mut ended = Vec::new();
        for page in line.iter().filter(|page| page.list.is_some()) {
            let next = self.decisions[&page.name].id();
            ended.push((list, next));
            list = next;
        }
        ended
    }

    /// A majority of one list signs a true decision of another list again. The
    /// list that it signs under ended before the place of the decision, or came
    /// after it.
    fn voters_sign_what_is_true_again(&mut self) -> Outcome {
        let line = self.furthest().line.clone();
        // Each list, with how many decisions lie below it.
        let founding = named(DecisionId::founding(&self.owner));
        let mut lists = vec![(founding, 0)];
        for (at, page) in line.iter().enumerate() {
            if page.list.is_some() {
                lists.push((page.name.clone(), at + 1));
            }
        }
        // NOTE: what a majority of the list in force signs counts until that list
        // ends, and nobody can tell that it is a lie. So its list ended.
        let mut later = Vec::new();
        let mut ended = Vec::new();
        for (at, page) in line.iter().enumerate() {
            for pair in lists.windows(2) {
                let [(list, start), (_, end)] = pair else {
                    continue;
                };
                if at < *start {
                    later.push((page.clone(), list.clone()));
                } else if at >= *end {
                    ended.push((page.clone(), list.clone()));
                }
            }
        }
        let is_later = !later.is_empty() && (ended.is_empty() || self.dice.chance(60));
        let from = if is_later { later } else { ended };
        if from.is_empty() {
            return Ok(());
        }
        let (page, list) = from[self.dice.below(from.len())].clone();
        let voters = self.a_majority_of(&list)?;
        let signers: Vec<Who> = voters.iter().map(|at| self.nodes[*at]).collect();
        let list = self
            .decisions
            .get(&list)
            .map_or_else(|| DecisionId::founding(&self.owner), Decision::id);
        let decision = self.decisions[&page.name].clone();
        let lie = Lie {
            list,
            below: decision.below(),
            says: if self.dice.chance(33) {
                Untrue::Votes(decision)
            } else {
                Untrue::Again(decision)
            },
            voters: &signers,
        };
        let finished = self.readers.lie(&self.mesh, lie)?;
        self.tally.one(if is_later {
            "true decisions signed again under a later list"
        } else {
            "true decisions signed again under a list that ended"
        });
        self.tell_a_voter(list, voters, finished)
    }

    /// Any majority of the voters of `list`.
    fn a_majority_of(&mut self, list: &str) -> Outcome<Vec<usize>> {
        let on = self.lists.get(list).ok_or("a list")?.clone();
        let mut voters: Vec<usize> = (0..NODES)
            .filter(|at| on.contains_key(&self.rank[*at]))
            .collect();
        while voters.len() > on.len() / 2 + 1 {
            voters.swap_remove(self.dice.below(voters.len()));
        }
        Ok(voters)
    }

    /// A majority of a list that ended signs one more decision under it.
    fn voters_taken_off_sign(&mut self) -> Outcome {
        let ended = self.ended_lists();
        if ended.is_empty() {
            return Ok(());
        }
        let (list, end) = ended[self.dice.below(ended.len())];
        let voters = self.a_majority_of(&named(list))?;
        let signers: Vec<Who> = voters.iter().map(|at| self.nodes[*at]).collect();
        let mut places = vec![end, self.decisions[&named(end)].below()];
        places.push(DecisionId::founding(&self.owner));
        places.extend(self.readers.false_ones.iter().next_back());
        places.extend(self.decisions.values().map(Decision::id));
        let below = places[self.dice.below(places.len())];
        let says = match self.dice.below(10) {
            0..6 => {
                let record = self.dice.below(NOTES);
                let motion = self.motion(record)?;
                let version = RecordVersion(u64::try_from(self.dice.below(6))? + 1);
                Untrue::Version(Box::new(motion), version)
            }
            6..9 => {
                let mut on = signers.clone();
                on.truncate(self.dice.below(on.len()) + 1);
                Untrue::List(on)
            }
            _ => Untrue::Removal(self.nodes[self.dice.below(NODES)]),
        };
        let lie = Lie {
            list,
            below,
            says,
            voters: &signers,
        };
        let finished = self.readers.lie(&self.mesh, lie)?;
        self.tally.one("decisions of voters that were taken off");
        self.tell_a_voter(list, voters, finished)
    }

    /// One of `voters` hands `finished`, which they signed under `list`, to a
    /// voter that knows of the end of that list.
    fn tell_a_voter(
        &mut self,
        list: DecisionId,
        voters: Vec<usize>,
        finished: Finished,
    ) -> Outcome {
        let to = self.dice.below(NODES);
        let node = self.mesh.node(self.nodes[to])?;
        if voters.contains(&to) || !node.next_lists()?.contains_key(&list) {
            return Ok(());
        }
        let message = Message::Decisions {
            owner: self.owner,
            above: vec![finished],
            more: self.dice.chance(50),
        };
        let from = voters[0];
        let step = self
            .mesh
            .node_mut(self.nodes[to])?
            .answer(self.ids[from], message)?;
        if step
            .outcomes
            .iter()
            .any(|one| matches!(one, Learned::Decided { .. } | Learned::Learned(_)))
        {
            return Err(format!("{to} takes a decision of voters that were taken off").into());
        }
        self.tally.one("such decisions handed to a voter");
        self.sends(to, &step)?;
        self.holds_what_the_page_says(to)
    }

    fn a_reader_hears(&mut self) -> Outcome {
        let at = self.dice.below(self.readers.all.len());
        let hears = self.readers.all[at].hears;
        let is_true = match hears {
            Hears::Truth | Hears::TheStart => true,
            Hears::Lies => false,
            Hears::Both => self.dice.chance(60),
        };
        let from = if is_true {
            &self.entries
        } else {
            &self.readers.lies
        };
        let length = match hears {
            Hears::TheStart => from.len().div_ceil(2),
            _ => from.len(),
        };
        if length == 0 {
            return Ok(());
        }
        // One of them, or all in the order that they were written.
        let last = self.dice.below(length);
        let handed = if self.dice.chance(60) {
            vec![from[last].clone()]
        } else {
            from[..=last].to_vec()
        };
        for entry in &handed {
            self.readers.hand(&mut self.mesh, at, entry)?;
        }
        if self.dice.chance(10) {
            self.mesh.restart(self.readers.all[at].who)?;
        }
        if self.dice.chance(10) {
            self.says_what_the_rules_say(self.readers.all[at].who)?;
        }
        Ok(())
    }

    fn says_what_the_rules_say(&mut self, who: Who) -> Outcome {
        let disagreements = self.mesh.audit(who)?;
        if !disagreements.is_empty() {
            return Err(format!("{who:?}: {disagreements:#?}").into());
        }
        Ok(())
    }

    /// A voter that knows of the end of the list is handed such an entry.
    fn a_voter_hears_a_lie(&mut self, at: usize) -> Outcome {
        if self.readers.lies.is_empty() {
            return Ok(());
        }
        let lie = self.readers.lies[self.dice.below(self.readers.lies.len())].clone();
        self.hand_lie(at, &lie)
    }

    fn hand_lie(&mut self, at: usize, lie: &Entry) -> Outcome {
        let who = self.nodes[at];
        let list = self.readers.list_of(lie).ok_or("it carries a decision")?;
        let knows = self.mesh.node(who)?.next_lists()?.contains_key(&list);
        if knows && self.readers.is_for(who, lie) {
            self.hand(at, lie)?;
            self.readers.judges(&self.mesh, who)?;
        }
        Ok(())
    }

    /// The node that only signs receipts hears an entry, or signs.
    fn witness_acts(&mut self) -> Outcome {
        let entry = self.entries[self.dice.below(self.entries.len())].clone();
        self.mesh.deliver(self.witness, &entry)?;
        if self.dice.chance(20) {
            let root = self.root;
            match self.mesh.node_mut(self.witness)?.sign_receipt(root) {
                Ok(receipt) => {
                    self.keep_entry(receipt)?;
                    self.tally.one("receipts of a node that does not vote");
                }
                Err(WriteError::NotAdmitted | WriteError::NotAccepted(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Every node that heard everything says the same as `joiner` of every
    /// entry, or names the two lists that it holds.
    fn readers_agree(&mut self, joiner: Who, live: &BTreeSet<usize>) -> Outcome {
        for lie in self
            .readers
            .lies
            .clone()
            .iter()
            .cycle()
            .take(self.readers.lies.len() * 2)
        {
            self.mesh.deliver(joiner, lie)?;
        }
        if self.readers.was_misled(&self.mesh, joiner)? {
            return Err("the lists that came first are not kept".into());
        }
        for at in live {
            for lie in self.readers.lies.clone() {
                self.hand_lie(*at, &lie)?;
            }
        }
        let all: Vec<Entry> = self
            .entries
            .iter()
            .chain(&self.readers.lies)
            .cloned()
            .collect();
        for at in 0..self.readers.all.len() {
            let who = self.readers.all[at].who;
            let mut order: Vec<usize> = (0..all.len()).collect();
            for last in (1..order.len()).rev() {
                order.swap(last, self.dice.below(last + 1));
            }
            // The last pass is in the order of the chains.
            for next in order
                .into_iter()
                .chain((0..all.len()).cycle().take(all.len() * 2))
            {
                self.readers.hand(&mut self.mesh, at, &all[next])?;
            }
            if self.dice.chance(30) {
                self.says_what_the_rules_say(who)?;
            }
            if self.readers.was_misled(&self.mesh, who)? {
                if self.mesh.node(who)?.two_lists()?.is_empty() {
                    return Err(format!("{who:?} holds two lists and does not say so").into());
                }
                self.tally.one("readers that name two lists");
                continue;
            }
            self.tally.one("readers that say what everybody says");
            self.compare(who, joiner, &all)?;
        }
        for at in live {
            let mut heard = all.clone();
            heard.retain(|entry| self.readers.is_for(self.nodes[*at], entry));
            self.compare(self.nodes[*at], joiner, &heard)?;
        }
        Ok(())
    }

    fn compare(&self, who: Who, other: Who, entries: &[Entry]) -> Outcome {
        for entry in entries {
            let id = entry.header().id();
            let [one, two] = [who, other].map(|who| {
                let standing = self.mesh.node(who).ok()?.standing_of(&id)?;
                Some((Plain::of(&standing), standing.verdict.clone()))
            });
            // A chain ends for a voter before the first entry with a vote of its own
            // that it never gave.
            if one.as_ref().is_none_or(|one| one.0 == Plain::Waiting)
                && self.readers.list_of(entry).is_some()
                && self.nodes.contains(&who)
            {
                continue;
            }
            if one.as_ref().map(|one| one.0) != two.as_ref().map(|two| two.0) {
                return Err(format!("of {id} {who:?} says {one:?}, and {other:?} {two:?}").into());
            }
        }
        Ok(())
    }

    fn some_nodes(&mut self) -> BTreeSet<usize> {
        let size = self.dice.below(NODES) + 1;
        let mut on = BTreeSet::new();
        while on.len() < size {
            on.insert(self.dice.below(NODES));
        }
        on
    }

    fn writes(&mut self) -> Outcome {
        let which = self.dice.below(2);
        let who = self.writer[which];
        self.values += 1;
        let draft = relaxed(
            "job",
            FIELD,
            format!("by {which}, {}", self.values).as_bytes(),
        )?;
        let grant = self.entries[2].clone();
        let entry = self.mesh.write_under(who, &grant, self.root, &draft)?;
        self.keep_entry(entry)?;
        Ok(())
    }

    fn act(&mut self) -> Outcome {
        let at = self.dice.below(NODES);
        match self.dice.below(100) {
            0..12 => {
                let record = self.dice.below(NOTES + 1);
                let motion = self.motion(record)?;
                let off = if self.dice.chance(10) { 2 } else { 1 };
                self.asks_for(at, motion, off)?;
            }
            12..16 => {
                let on = self.some_nodes();
                let removes = self.dice.chance(15);
                self.asks_for_list(at, &on, removes)?;
            }
            16..17 if self.dice.chance(30) => self.cuts_the_key(at)?,
            16..17 => self.removes_the_key(at)?,
            17..19 => {
                let owner = self.owner;
                self.asks(at, |node| node.finish(owner))?;
            }
            19..20 => {
                let step = self.mesh.node_mut(self.nodes[at])?.catch_up(self.owner)?;
                self.sends(at, &step)?;
            }
            20..23 => self.restart(at)?,
            23..24 => {
                let reads = u32::try_from(self.dice.below(7))?.min(LAST_LEVEL);
                self.runs(at, reads)?;
            }
            24..26 => self.put_back(at)?,
            26..31 => self.signs_a_receipt(at)?,
            31..33 => self.writes()?,
            33..41 => {
                let entry = self.entries[self.dice.below(self.entries.len())].clone();
                self.hand(at, &entry)?;
            }
            41..43 => self.voters_taken_off_sign()?,
            43..46 => self.voters_sign_what_is_true_again()?,
            46..53 => self.a_reader_hears()?,
            53..54 => self.a_voter_hears_a_lie(at)?,
            54..56 => self.witness_acts()?,
            _ if !self.wire.is_empty() => {
                // Late in the wire is more likely, so that a try gets on.
                let length = self.wire.len();
                let next = if self.dice.chance(60) {
                    length - 1 - self.dice.below(length.min(4))
                } else {
                    self.dice.below(length)
                };
                if self.dice.chance(10) {
                    self.wire.swap_remove(next);
                    self.tally.one("lost");
                    return Ok(());
                }
                let (from, to, message) = if self.dice.chance(12) {
                    self.tally.one("repeated");
                    self.wire[next].clone()
                } else {
                    self.wire.swap_remove(next)
                };
                self.deliver(from, to, &message)?;
            }
            _ => {}
        }
        Ok(())
    }

    // The end, where a majority is up.

    /// Every message among `live` arrives, in any order.
    fn settle(&mut self, live: &BTreeSet<usize>) -> Outcome {
        while !self.wire.is_empty() {
            let next = self.dice.below(self.wire.len());
            let (from, to, message) = self.wire.swap_remove(next);
            if live.contains(&to) && live.contains(&from) {
                self.deliver(from, to, &message)?;
            }
        }
        Ok(())
    }

    /// Hands every entry that there is to each of `live`, twice, since a node
    /// refuses one whose place it cannot check yet and is offered it again.
    fn spread(&mut self, live: &BTreeSet<usize>) -> Outcome {
        for _ in 0..2 {
            for entry in self.entries.clone() {
                for at in live {
                    if !self.is_kept(self.nodes[*at], &entry)? {
                        self.hand(*at, &entry)?;
                    }
                }
            }
        }
        for at in live {
            self.holds_what_the_page_says(*at)?;
        }
        Ok(())
    }

    /// Whether `who` has `entry` and judged that it has its place.
    fn is_kept(&self, who: Who, entry: &Entry) -> Outcome<bool> {
        let standing = self.mesh.node(who)?.standing_of(&entry.header().id());
        Ok(standing.is_some_and(|standing| !matches!(standing.verdict, Verdict::Refused(_))))
    }

    /// Has one of `live` ask until `is_done` holds of its page.
    fn until(
        &mut self,
        what: &str,
        live: &BTreeSet<usize>,
        mut ask: impl FnMut(&mut Self, usize) -> Outcome,
        is_done: impl Fn(&Self, &Voter) -> bool,
    ) -> Outcome {
        let mut tries = 0;
        loop {
            let voters: Vec<usize> = live
                .iter()
                .copied()
                .filter(|at| self.paper[*at].votes())
                .collect();
            if voters.iter().any(|at| is_done(self, &self.paper[*at])) {
                self.tally.most("most tries", tries);
                return Ok(());
            }
            tries += 1;
            // A level can wait for an entry that is with somebody else. The
            // nodes hand their entries on all the time.
            if tries == 30 {
                self.carries(live)?;
                self.spread(live)?;
                self.tally.one("tries that waited for entries");
            }
            if tries > 60 {
                return Err(format!("{what} is stuck{}", self.pages_of(live)).into());
            }
            // The one that is furthest, so that all but its round is up to date.
            let furthest = voters.iter().map(|at| self.paper[*at].line.len()).max();
            let ready: Vec<usize> = voters
                .into_iter()
                .filter(|at| Some(self.paper[*at].line.len()) == furthest)
                .collect();
            let at = *ready
                .get(self.dice.below(ready.len()))
                .ok_or_else(|| format!("{what}: nobody votes{}", self.pages_of(live)))?;
            ask(self, at)?;
            self.settle(live)?;
        }
    }

    fn pages_of(&self, live: &BTreeSet<usize>) -> String {
        use std::fmt::Write as _;
        let mut text = String::new();
        for (at, page) in self.paper.iter().enumerate() {
            let held: Vec<_> = page.line.iter().map(|one| &one.name[..4]).collect();
            let kept = page
                .kept()
                .map(|cast| (cast.round, &cast.decision.name[..4]));
            let (list, on) = page.list();
            writeln!(
                text,
                "\n  {at}, {} on paper, up {}, admission {}, holds {held:?}, list {} {on:?}, \
                 round {:?}, kept {kept:?}, stating {}",
                page.node,
                live.contains(&at),
                page.admission,
                &list[..4],
                page.own_round(),
                page.is_stating()
            )
            .ok();
        }
        text
    }

    fn finish(&mut self) -> Outcome {
        self.disks_fail = false;
        self.wire.clear();
        let mut down = BTreeSet::new();
        for at in 0..NODES {
            let mut more = down.clone();
            more.insert(at);
            if self.dice.chance(50) && self.can_go_on_without(&more) {
                down = more;
            }
        }
        let live: BTreeSet<usize> = (0..NODES).filter(|at| !down.contains(at)).collect();
        self.tally
            .most("most down at the end", u64::try_from(down.len())?);
        for at in &live {
            if self.dice.chance(30) {
                self.restart(*at)?;
            }
            self.runs(*at, LAST_LEVEL)?;
        }
        let owner = self.owner;
        // A new voter may never have been told that it is one.
        for at in &live {
            let step = self.mesh.node_mut(self.nodes[*at])?.catch_up(owner)?;
            self.sends(*at, &step)?;
        }
        self.settle(&live)?;
        // An open place comes first, whatever is asked for.
        let height = self.furthest().line.len();
        self.until(
            "the open place",
            &live,
            |all, at| all.asks(at, |node| node.finish(owner)),
            // A voter alone knows that nothing is open.
            |_, page| page.line.len() > height || page.list().1.len() == 1,
        )?;
        // Everybody who is up comes onto the list, as it is now.
        let everybody: List = live
            .iter()
            .map(|at| (self.rank[*at], self.paper[*at].admission))
            .collect();
        self.until(
            "the list",
            &live,
            |all, at| all.asks_for_list(at, &live, false),
            move |_, page| *page.list().1 == everybody,
        )?;
        for record in 0..=NOTES {
            let motion = if record == NOTES {
                level(LAST_LEVEL)?
            } else {
                self.motion(record)?
            };
            let name = format!("{:?}", motion.record(self.root));
            let before = self.furthest().last(&name).0;
            self.until(
                "a version",
                &live,
                |all, at| all.asks_for(at, motion.clone(), 1),
                |_, page| page.last(&name).0 > before,
            )?;
        }
        self.carries(&live)?;
        self.spread(&live)?;
        for at in &live {
            self.signs_a_receipt(*at)?;
        }
        let root = self.root;
        let key = self.mesh.node(self.writer[0])?.key().to_string();
        let removes = |all: &Self, page: &Voter| {
            page.line.iter().any(|one| {
                all.decisions[&one.name].leaves().iter().any(|leaf| {
                    leaf.root == root
                        && matches!(&leaf.act, Act::Removal(gone) if gone.key.to_string() == key)
                })
            })
        };
        self.until("the removal", &live, Self::removes_the_key, removes)?;
        self.carries(&live)?;
        self.spread(&live)?;
        self.agree(&live)
    }

    /// Whatever no entry carries yet is written by somebody who can.
    fn carries(&mut self, live: &BTreeSet<usize>) -> Outcome {
        for at in live {
            self.spread(live)?;
            for decision in self.mesh.node_mut(self.nodes[*at])?.uncarried()? {
                match self.mesh.node_mut(self.nodes[*at])?.carry(&decision) {
                    Ok(entries) => {
                        for entry in entries {
                            self.keep_entry(entry)?;
                        }
                    }
                    // Its chain forked when its disk was put back.
                    Err(WriteError::NotAccepted(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }

    /// Every node that holds every entry, and one that was not there, says the
    /// same: the list, the versions, the level, and what the removal cut.
    fn agree(&mut self, live: &BTreeSet<usize>) -> Outcome {
        let joiner = self.mesh.start("joiner")?;
        let mut order: Vec<usize> = (0..self.entries.len()).collect();
        // A node takes nothing under a root whose founding it does not hold.
        for last in (3..order.len()).rev() {
            order.swap(last, self.dice.below(last - 1) + 2);
        }
        for next in order.repeat(3) {
            let entry = self.entries[next].clone();
            if !self.is_kept(joiner, &entry)? {
                self.mesh.deliver(joiner, &entry)?;
            }
        }
        let truth = self.furthest().clone();
        let finished = self.finished_rows();
        let cut = self.last_accepted(&truth)?;
        let was_cut_at_a_row = truth.line.iter().any(|one| {
            let leaves = self.decisions[&one.name].leaves().iter();
            leaves
                .map(|leaf| &leaf.act)
                .any(|act| matches!(act, Act::Removal(gone) if matches!(gone.cut, Cut::Here(_))))
        });
        if was_cut_at_a_row {
            self.tally.one("keys removed at a chosen row");
        } else if let Some(lost) = finished.difference(&cut).next() {
            return Err(format!("a removal cuts {lost}, which a majority receipted").into());
        }
        let everyone = live.iter().map(|at| self.nodes[*at]).chain([joiner]);
        for who in everyone {
            let node = self.mesh.node(who)?;
            let list = node.newest_list_of(&self.owner)?.ok_or("the owner")?.0;
            if named(list) != truth.list().0 {
                return Err(format!("{who:?} says that {list} is the list").into());
            }
            let lamps = TypeName::new(LAMPS, "Lamp", 1);
            let level = self.mesh.level(who, self.root, &lamps)?;
            if level != LevelReading::At(LAST_LEVEL) {
                return Err(format!("the level is {level:?}").into());
            }
            for record in 0..NOTES {
                let name = format!("note {record}");
                let shown = self.mesh.shown(who, self.root, &name, FIELD)?;
                let decided = self.newest_value(&truth, &name)?;
                if shown != Value::Value(decided.clone()) {
                    return Err(format!("{who:?} shows {shown:?}, not {decided:?}").into());
                }
            }
            let rows = self.entries.iter().map(Entry::header);
            for row in rows.filter(|row| row.chain() == self.chain) {
                let standing = self.mesh.node(who)?.standing_of(&row.id());
                let verdict = standing.ok_or("the entry is kept")?.verdict;
                let fits = if cut.contains(&row.id()) {
                    verdict == Verdict::Accepted
                } else {
                    matches!(verdict, Verdict::NotInForce(Lapse::KeyRemoved { .. }))
                };
                if !fits {
                    return Err(format!("{who:?} judges a row of the writer {verdict:?}").into());
                }
            }
            // It judges everything again, so most histories do it for one.
            if who != joiner && !self.dice.chance(20) {
                continue;
            }
            let disagreements = self.mesh.audit(who)?;
            if !disagreements.is_empty() {
                return Err(format!("{disagreements:#?}").into());
            }
        }
        self.readers_agree(joiner, live)?;
        self.tally
            .most("most finished rows", u64::try_from(finished.len())?);
        self.tally
            .most("most decisions", u64::try_from(truth.line.len())?);
        Ok(())
    }

    /// The rows of the writer that every removal of its key left standing. A
    /// second one, by a node that held less, may cut more than the first.
    fn last_accepted(&self, truth: &Voter) -> Outcome<BTreeSet<EntryId>> {
        let mut left: Option<BTreeSet<EntryId>> = None;
        for one in &truth.line {
            for leaf in self.decisions[&one.name].leaves() {
                if leaf.root == self.root
                    && let Act::Removal(removal) = &leaf.act
                {
                    let last = removal.last().iter();
                    let by_this = last.flat_map(|head| self.up_to(head.entry)).collect();
                    left = Some(left.map_or_else(
                        || BTreeSet::clone(&by_this),
                        |left| left.intersection(&by_this).copied().collect(),
                    ));
                }
            }
        }
        Ok(left.ok_or("the key is removed")?)
    }

    fn newest_value(&self, truth: &Voter, entity: &str) -> Outcome<Vec<u8>> {
        for one in truth.line.iter().rev() {
            for leaf in self.decisions[&one.name].leaves() {
                if let Act::Change(change) = &leaf.act
                    && change.motion.subject == myko_entry::Subject::Entity(entity.into())
                {
                    return value_of(&change.motion);
                }
            }
        }
        Err("a version of every note is decided".into())
    }

    fn run(mut self) -> Outcome<Tally> {
        for _ in 0..self.dice.below(300) + 10 {
            self.act()?;
            // The word of a voter that was put back came too late, or never.
            if !self.can_go_on_with(&self.lists_voted_for(), &BTreeSet::new()) {
                self.tally.one("lists that only a recovery key helps");
                return Ok(self.tally);
            }
        }
        self.finish()?;
        Ok(self.tally)
    }
}

fn setting(name: &str, otherwise: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(otherwise)
}

#[test]
fn every_answer_is_the_models_and_no_place_is_decided_two_ways() -> Outcome {
    let histories = setting("MYKO_SEQUENCES", DEFAULT_HISTORIES);
    let threads = setting("MYKO_SEQUENCES_THREADS", 2).max(1);
    let first = setting("MYKO_SEQUENCES_FROM", 0);
    let every = setting("MYKO_SEQUENCES_REDB", 10).max(1);
    let workers: Vec<_> = (0..threads)
        .map(|thread| {
            std::thread::spawn(move || {
                let mut tally = Tally::default();
                let mut failed = Vec::new();
                for number in (first..first + histories).filter(|one| one % threads == thread) {
                    let ran = if number % every == every - 1 {
                        tally.one("on redb");
                        History::<RedbDisk>::new(number).and_then(History::run)
                    } else {
                        History::<MemoryJournal>::new(number).and_then(History::run)
                    };
                    match ran {
                        Ok(counted) => tally.add(&counted),
                        Err(error) => failed.push(format!("history {number}: {error}")),
                    }
                }
                (tally, failed)
            })
        })
        .collect();
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for worker in workers {
        let (counted, failed) = worker.join().map_err(|_| "a worker stopped")?;
        tally.add(&counted);
        failures.extend(failed);
    }
    println!("{:#?}, mismatches {}", tally.0, failures.len());
    for failure in failures.iter().take(200) {
        println!("{failure:.3000}");
    }
    assert!(failures.is_empty());
    Ok(())
}
