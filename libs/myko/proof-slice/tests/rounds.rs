//! Random histories of strict records, between real voters on real nodes.
//!
//! One, three or five voters decide versions of three records: two notes, and
//! the levels of a package. Rival proposers ask at any time. A message is
//! lost, repeated, or arrives after many later ones. A node stops and starts
//! again between any two steps, with its open tries gone. A commit fails, with
//! all of it on disk or none, and the node then says nothing until it is
//! opened again. A node with a grant
//! writes relaxed changes to the same fields, and one voter's chain may fork.
//! In some histories one voter lies.
//!
//! Every answer of every voter, and every proposal, is compared with
//! [`plain_rounds`], which shares no code with the node. Every vote that was
//! signed is written down, and from those alone the test counts what is
//! decided. No version may be decided two ways.
//!
//! From wherever a history ends, a majority that is up decides one more
//! version of each record. Every node, and one that was not there, then holds
//! the same versions and shows the same values.
//!
//! The voters run builds that differ. Each reads the package up to its own
//! major, and is upgraded and rolled back. A proposer of a level gathers what
//! they read, and no voter signs a level without a majority's statements. A
//! voter also signs one that its own build does not read.
//!
//! A liar signs for one voter and sends proposals that follow no rule. It
//! says that it reads anything, drops statements, and makes some up. While
//! it signs one change in a round, no version is decided two ways. Once it
//! signs two, or promises a round and hides a vote, a version can be: every
//! majority assumes honest voters. The test then requires that two
//! signatures of the liar that contradict each other are there to be found,
//! and that no honest voter signed two.
//!
//! One history of ten runs on redb. A node that stops there finds what was
//! synced and nothing after it, as after a power cut.
//!
//! `MYKO_ROUNDS` sets how many histories run, `MYKO_ROUNDS_THREADS` on how
//! many threads, `MYKO_ROUNDS_FROM` the number of the first, and
//! `MYKO_ROUNDS_REDB` that one of this many runs on redb.

#![allow(
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod redb_disk;

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{Content, Control, Mark, Signature};
use myko_entry::{
    Decision, Declined, Delivery, Entry, Finished, Following, LatestVote, ListVersion, Majors,
    Message, Motion, NodeId, Opened, PrincipalId, Promise, Promised, Proposal, RecordId,
    RecordVersion, Root, Round, SignedReads, Subject, Term,
};
use myko_journal::{Failure, MemoryJournal, Shelf};
use myko_node::{LevelReading, Outcome as Learned, Shown, Step, WriteError};
use myko_proof_slice::{
    Disk, EVERY_ROLE, Mesh, Outcome, UNSEEN, Who, note,
    plain_rounds::{self as paper, Cast, Proposed, Says, Voter, choice},
    relaxed,
};
use redb_disk::RedbDisk;

/// Histories in an ordinary test run. The evidence run sets many more.
const DEFAULT_HISTORIES: u64 = 300;
const LAMPS: &str = "proof-slice-lamps";
const RECORDS: usize = 3;
const LEVELS: usize = 2;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lies {
    /// It sends proposals that no rule allows, and signs one change in a
    /// round.
    InProposals,
    /// As above, and it sends different changes to different voters in one
    /// round. It also signs whatever is proposed, and promises any round
    /// without a word of its votes.
    InSignatures,
}

/// A proposer's try, as the test follows it from the messages alone.
#[derive(Clone)]
struct Try {
    round: paper::Round,
    wish: Option<(u64, String)>,
    /// The version it tries to get decided.
    aims_at: u64,
    shown: BTreeMap<usize, (Option<Cast>, u64)>,
    proposed: Option<(u64, String)>,
    votes: BTreeSet<usize>,
}

/// What the lying voter keeps of one record.
#[derive(Default)]
struct Liar {
    term: Option<Term>,
    heard: BTreeMap<usize, Promised>,
    /// Its latest vote that some voter could follow. It shows this one.
    latest: Option<(LatestVote, Motion)>,
    newest: Option<Finished>,
    /// What it proposed in its round, while it signs one change in each.
    said: Option<(u64, Motion)>,
    /// What others said they read.
    reads: Vec<SignedReads>,
}

#[derive(Default, Clone, Debug)]
struct Tally {
    histories: u64,
    delivered: u64,
    lost: u64,
    repeated: u64,
    restarts: u64,
    decided: u64,
    votes: u64,
    half_decided_at_the_end: u64,
    finished_for_another: u64,
    forked: u64,
    lying: u64,
    refused_lies: u64,
    split_by_two_signatures: u64,
    failed_commits: [u64; 2],
    most_tries: u64,
    widest_gap: u64,
    on_redb: u64,
    /// Requests to a voter that was behind the round asked for.
    lifts: u64,
    /// New builds, upgrades and those put back.
    installs: [u64; 2],
    /// Levels decided.
    levels: u64,
    /// Votes for a level that the voter's own build does not read.
    unread_votes: u64,
    /// Proposals of a level without the statements it needs.
    unread_lies: u64,
    /// Voters that said they do not read the level asked for.
    not_ready: u64,
    /// Questions about a change that is no longer the next one.
    passed: u64,
    /// Levels that stopped half decided, finished by a node that does not
    /// read them.
    finished_unread: u64,
    /// Splits where the liar signed two changes in one round, and splits
    /// where it hid a vote from a promise.
    splits: [u64; 2],
}

impl Tally {
    fn add(&mut self, other: &Self) {
        self.histories += other.histories;
        self.delivered += other.delivered;
        self.lost += other.lost;
        self.repeated += other.repeated;
        self.restarts += other.restarts;
        self.decided += other.decided;
        self.votes += other.votes;
        self.half_decided_at_the_end += other.half_decided_at_the_end;
        self.finished_for_another += other.finished_for_another;
        self.forked += other.forked;
        self.lying += other.lying;
        self.refused_lies += other.refused_lies;
        self.split_by_two_signatures += other.split_by_two_signatures;
        for (sum, more) in self.failed_commits.iter_mut().zip(other.failed_commits) {
            *sum += more;
        }
        self.most_tries = self.most_tries.max(other.most_tries);
        self.widest_gap = self.widest_gap.max(other.widest_gap);
        self.lifts += other.lifts;
        self.on_redb += other.on_redb;
        for (sum, more) in self.installs.iter_mut().zip(other.installs) {
            *sum += more;
        }
        self.levels += other.levels;
        self.unread_votes += other.unread_votes;
        self.unread_lies += other.unread_lies;
        self.not_ready += other.not_ready;
        self.passed += other.passed;
        self.finished_unread += other.finished_unread;
        for (sum, more) in self.splits.iter_mut().zip(other.splits) {
            *sum += more;
        }
    }
}

/// Who signed which change of one version, in which round.
type Votes = BTreeMap<(paper::Round, String), BTreeSet<usize>>;

struct History<J> {
    dice: Dice,
    mesh: Mesh<J>,
    owner: PrincipalId,
    root: Root,
    /// The voters, by place.
    voters: Vec<Who>,
    ids: Vec<NodeId>,
    /// Each voter's place in the order of node ids.
    rank: Vec<usize>,
    holder: Who,
    grant: Entry,
    liar: Option<(usize, Lies)>,
    lies: Vec<Liar>,
    wire: Vec<(usize, usize, Message)>,
    entries: Vec<Entry>,
    paper: Vec<[Voter; RECORDS]>,
    tries: BTreeMap<(usize, usize), Try>,
    votes: BTreeMap<(usize, u64), Votes>,
    motions: BTreeMap<String, Motion>,
    records: Vec<RecordId>,
    values: u64,
    tally: Tally,
    is_split: bool,
    /// Disks fail while this holds.
    disks_fail: bool,
    /// The major each voter's build reads.
    reads: Vec<u32>,
    /// What each honest voter signed with each of its marks.
    marks: BTreeMap<(usize, Mark), Signature>,
    /// What each honest voter said it reads, for each version of the level.
    stated: BTreeMap<(usize, u64), BTreeSet<u32>>,
    /// The liar's promises: the record, the round, and the vote it showed.
    hidden: Vec<(usize, paper::Round, Option<Cast>)>,
}

fn level_of(motion: &Motion) -> Option<u32> {
    motion.levels()?.get().get(LAMPS).copied()
}

impl<J: Disk> History<J> {
    fn new(number: u64) -> Outcome<Self> {
        let mut dice = Dice(number.wrapping_mul(0x5851_f42d_4c95_7f2d));
        let size = [1, 3, 3, 3, 5, 5][dice.below(6)];
        let mut mesh = Mesh::<J>::default();
        mesh.unaudited = true;
        let voters = (0..size)
            .map(|at| mesh.start(&format!("voter {at}")))
            .collect::<Outcome<Vec<_>>>()?;
        let holder = mesh.start("holder")?;
        let members: Vec<_> = voters.iter().map(|who| (*who, EVERY_ROLE)).collect();
        let (owner, first) = mesh.found_principal(voters[0], &members)?;
        let (thing, second) = mesh.found_thing(voters[0], owner, &note())?;
        let root = Root::Thing(thing);
        let grant = mesh.grant(voters[0], root, holder, "note 0")?;
        for who in voters.iter().skip(1).chain([&holder]) {
            for entry in [&first, &second, &grant] {
                mesh.deliver(*who, entry)?;
            }
        }
        let ids = voters
            .iter()
            .map(|who| Ok(mesh.node(*who)?.id()))
            .collect::<Outcome<Vec<_>>>()?;
        let rank = ids
            .iter()
            .map(|id| ids.iter().filter(|other| *other < id).count())
            .collect();
        let (levels, one) = Control::levels();
        let records = vec![
            RecordId::new(root, &note(), &Subject::Entity("note 0".into())),
            RecordId::new(root, &note(), &Subject::Entity("note 1".into())),
            RecordId::new(root, &levels, &one),
        ];
        let liar = (size > 1 && dice.chance(40)).then(|| {
            let lies = if dice.chance(70) {
                Lies::InProposals
            } else {
                Lies::InSignatures
            };
            (dice.below(size), lies)
        });
        let tally = Tally {
            histories: 1,
            lying: u64::from(liar.is_some()),
            ..Tally::default()
        };
        let mut history = Self {
            reads: vec![0; size],
            stated: BTreeMap::new(),
            marks: BTreeMap::new(),
            hidden: Vec::new(),
            dice,
            mesh,
            owner,
            root,
            ids,
            rank,
            holder,
            liar,
            lies: (0..RECORDS).map(|_| Liar::default()).collect(),
            wire: Vec::new(),
            entries: vec![first, second, grant.clone()],
            grant,
            paper: vec![<[Voter; RECORDS]>::default(); size],
            tries: BTreeMap::new(),
            votes: BTreeMap::new(),
            motions: BTreeMap::new(),
            records,
            values: 0,
            tally,
            is_split: false,
            disks_fail: true,
            voters,
        };
        for at in 0..size {
            let reads = history.any_major()?;
            history.runs(at, reads)?;
        }
        Ok(history)
    }

    /// A major that a build reads, from none to one above every wish.
    fn any_major(&mut self) -> Outcome<u32> {
        Ok(u32::try_from(self.dice.below(7))?.min(LAST_LEVEL))
    }

    /// Stops a voter, and starts it as a build that reads the package up to
    /// this major.
    fn runs(&mut self, at: usize, reads: u32) -> Outcome {
        let who = self.voters[at];
        let build = self.mesh.build(who)?.reading(LAMPS, reads);
        self.mesh.install(who, build)?;
        self.tries.retain(|(of, _), _| *of != at);
        self.reads[at] = reads;
        Ok(())
    }

    fn place(&self, id: &NodeId) -> Outcome<usize> {
        Ok(self
            .ids
            .iter()
            .position(|one| one == id)
            .ok_or("a stranger")?)
    }

    fn record(&self, id: &RecordId) -> Outcome<usize> {
        Ok(self
            .records
            .iter()
            .position(|one| one == id)
            .ok_or("no such record")?)
    }

    fn round(&self, round: &Round) -> Outcome<paper::Round> {
        Ok((round.number, self.rank[self.place(&round.proposer)?]))
    }

    fn is_liar(&self, at: usize) -> bool {
        self.liar.is_some_and(|(liar, _)| liar == at)
    }

    fn honest(&self) -> Vec<usize> {
        (0..self.voters.len())
            .filter(|at| !self.is_liar(*at))
            .collect()
    }

    const fn is_majority(&self, count: usize) -> bool {
        count * 2 > self.voters.len()
    }

    fn label(&mut self, motion: &Motion) -> String {
        let label = motion.hash().to_string();
        self.motions
            .entry(label.clone())
            .or_insert_with(|| motion.clone());
        label
    }

    fn cast(&self, latest: Option<LatestVote>) -> Outcome<Option<Cast>> {
        latest
            .map(|latest| {
                Ok(Cast {
                    version: latest.record.0,
                    round: self.round(&latest.round)?,
                    change: latest.change.to_string(),
                })
            })
            .transpose()
    }

    /// A change that nobody asked for yet, or one of the levels.
    fn wish(&mut self, record: usize) -> Outcome<Motion> {
        if record == LEVELS {
            let major = u32::try_from(self.dice.below(4) + 1)?;
            return level(major);
        }
        self.values += 1;
        let value = format!("value {}", self.values);
        Ok(Motion::from(&relaxed(
            &format!("note {record}"),
            FIELD,
            value.as_bytes(),
        )?))
    }

    /// The labels that a majority signed in one round of this version.
    fn decided(&self, record: usize, version: u64) -> BTreeSet<String> {
        self.votes
            .get(&(record, version))
            .into_iter()
            .flatten()
            .filter(|(_, signers)| self.is_majority(signers.len()))
            .map(|((_, change), _)| change.clone())
            .collect()
    }

    fn highest_decided(&self, record: usize) -> u64 {
        self.votes
            .keys()
            .filter(|(of, version)| *of == record && !self.decided(record, *version).is_empty())
            .map(|(_, version)| *version)
            .max()
            .unwrap_or(0)
    }

    /// Writes down a vote that was signed, and counts.
    fn signed(
        &mut self,
        by: usize,
        record: usize,
        version: u64,
        round: paper::Round,
        change: &str,
    ) -> Outcome {
        let votes = self.votes.entry((record, version)).or_default();
        votes
            .entry((round, change.to_owned()))
            .or_default()
            .insert(by);
        self.tally.votes += 1;
        let signed = votes
            .iter()
            .filter(|((of, _), signers)| *of == round && signers.contains(&by))
            .count();
        if record == LEVELS
            && !self.is_liar(by)
            && self
                .motions
                .get(change)
                .and_then(level_of)
                .is_some_and(|to| to > self.reads[by])
        {
            self.tally.unread_votes += 1;
        }
        if signed > 1 && !matches!(self.liar, Some((liar, Lies::InSignatures)) if liar == by) {
            return Err(format!("voter {by} signed two changes in round {round:?}").into());
        }
        if self.decided(record, version).len() > 1 {
            // A split shows two signatures of one voter in one round.
            let evidence = self.votes.get(&(record, version)).is_some_and(|votes| {
                votes.iter().any(|((round, change), signers)| {
                    votes.iter().any(|((other, another), others)| {
                        round == other
                            && change != another
                            && signers.iter().any(|one| {
                                others.contains(one)
                                    && matches!(self.liar, Some((liar, Lies::InSignatures)) if liar == *one)
                            })
                    })
                })
            });
            let hides = self.hides_what_split(record, version);
            self.tally.splits[usize::from(!evidence)] += 1;
            if !evidence && !hides {
                return Err(
                    format!("version {version} of record {record} is decided two ways").into(),
                );
            }
            self.is_split = true;
        }
        Ok(())
    }

    /// Whether a vote that the liar hid is what let this version be decided
    /// two ways. It is one of the votes that decided the first change. The
    /// liar promised a later round, up to the one that decided the other
    /// change, and showed less than that vote.
    fn hides_what_split(&self, record: usize, version: u64) -> bool {
        let Some((liar, _)) = self.liar else {
            return false;
        };
        let Some(votes) = self.votes.get(&(record, version)) else {
            return false;
        };
        let decided = || {
            votes
                .iter()
                .filter(|(_, signers)| self.is_majority(signers.len()))
        };
        decided().any(|((first, change), signers)| {
            let cast = Cast {
                version,
                round: *first,
                change: change.clone(),
            };
            signers.contains(&liar)
                && decided().any(|((second, other), _)| {
                    other != change
                        && self.hidden.iter().any(|(of, promised, shown)| {
                            *of == record
                                && first < promised
                                && promised <= second
                                && shown.as_ref() < Some(&cast)
                        })
                })
        })
    }

    /// A finished record that any node hands out was decided by the votes
    /// that were signed.
    fn is_true(&mut self, record: usize, finished: &Finished) -> Outcome<(u64, String)> {
        let (version, change) = (finished.version().0, self.label(&finished.motion));
        if !self.decided(record, version).contains(&change) {
            return Err(format!("version {version} of record {record} was never decided").into());
        }
        finished.verify(
            self.owner,
            self.root,
            &self
                .mesh
                .node(self.voters[0])?
                .designated(&self.owner)?
                .ok_or("the owner")?,
            ListVersion::FIRST,
        )?;
        if self.is_unread(&finished.motion, version)? {
            return Err("a level is finished and no majority reads it".into());
        }
        Ok((version, change))
    }

    /// Whether a level lacks a majority that says it reads it, checked against
    /// each voter's key, for this version. Anything else needs no such word,
    /// and may carry none. An honest voter said only what its build read at
    /// some time while this version was the next one.
    fn is_unread(&self, motion: &Motion, version: u64) -> Outcome<bool> {
        let Some(level) = level_of(motion) else {
            return Ok(!motion.ready.is_empty());
        };
        let mut readers = BTreeSet::new();
        let mut is_sound = true;
        for stated in &motion.ready {
            let who = self.place(&stated.voter)?;
            let key = self.mesh.key(self.voters[who])?;
            let following = self.following(version);
            let again = SignedReads::sign(
                &following,
                stated.voter,
                stated.reads.clone(),
                stated.mark,
                &key,
            );
            let reads = stated.reads.get();
            let is_signed = again == *stated;
            let covers = reads.len() == 1 && reads.get(LAMPS).is_some_and(|to| *to >= level);
            is_sound &= is_signed && covers && readers.insert(who);
            let is_honest = self
                .stated
                .get(&(who, version))
                .is_some_and(|said| reads.values().all(|to| said.contains(to)));
            if is_signed && !self.is_liar(who) && !is_honest {
                return Err("an honest voter said it reads what it never did".into());
            }
        }
        Ok(!is_sound || !self.is_majority(readers.len()))
    }

    const fn following(&self, version: u64) -> Following {
        Following::below(self.owner, self.root, RecordVersion(version))
    }

    /// What a proposal asks, with its signatures checked against what was
    /// signed.
    fn on_paper(&mut self, proposal: &Proposal) -> Outcome<Proposed> {
        let record = self.record(&proposal.term.record)?;
        let round = self.round(&proposal.term.round)?;
        let change = self.label(&proposal.motion);
        let ballot =
            proposal
                .motion
                .ballot(self.owner, self.root, proposal.record, ListVersion::FIRST);
        let proposer = self.place(&proposal.term.round.proposer)?;
        let is_signed = proposal.vote
            == ballot.vote(
                &proposal.term.round,
                self.ids[proposer],
                proposal.vote.mark,
                &self.mesh.key(self.voters[proposer])?,
            );
        let mut shown = Vec::new();
        let mut has_a_bad_promise = false;
        for promise in &proposal.promises {
            let who = self.place(&promise.voter)?;
            let good = proposal.term.promise(
                promise.voter,
                promise.latest,
                promise.mark,
                &self.mesh.key(self.voters[who])?,
            );
            if good.signature != promise.signature || shown.iter().any(|(one, _)| *one == who) {
                has_a_bad_promise = true;
            }
            shown.push((who, self.cast(promise.latest)?));
        }
        let (mut below, mut below_is_proven) = (0, false);
        if let Some(finished) = &proposal.below {
            below = finished.version().0;
            below_is_proven = self.is_true(record, finished).is_ok();
        }
        let before = proposal
            .below
            .as_ref()
            .and_then(|below| level_of(&below.motion));
        Ok(Proposed {
            round,
            version: proposal.record.0,
            change,
            is_signed,
            below: (below, below_is_proven),
            shown,
            has_a_bad_promise,
            is_unsound: level_of(&proposal.motion) < before
                || self.is_unread(&proposal.motion, proposal.record.0)?,
        })
    }

    /// Whether a node would ask for this itself.
    fn is_willing(&self, at: usize, motion: Option<&Motion>) -> Outcome<bool> {
        let Some(wanted) = motion.and_then(level_of) else {
            return Ok(true);
        };
        let (ty, _) = Control::levels();
        let lamps = myko_entry::TypeName::new(LAMPS, "Lamp", 1);
        debug_assert_ne!(ty, lamps);
        Ok(match self.mesh.level(self.voters[at], self.root, &lamps)? {
            LevelReading::At(level) => wanted >= level && wanted <= self.reads[at],
            _ => wanted <= self.reads[at],
        })
    }

    /// Asks a voter to have a version decided, or to finish one.
    fn ask(
        &mut self,
        at: usize,
        record: usize,
        wish: Option<&(u64, Motion)>,
    ) -> Outcome<Option<Learned>> {
        let known = self.paper[at][record].clone();
        // A new try goes above the round of an open one, which becomes the
        // node's own first.
        let left = self
            .tries
            .get(&(at, record))
            .map(|open| open.round)
            .filter(|round| *round > known.promised);
        let label = wish.map(|(version, motion)| (*version, self.label(motion)));
        let aims_at = wish.map_or(known.newest + 1, |(version, _)| *version);
        let is_willing = self.is_willing(at, wish.map(|(_, motion)| motion))?;
        if let Some((version, _)) = wish
            && record == LEVELS
            && *version == known.newest + 1
        {
            self.states(at, *version);
        }
        let failure = self.set_to_fail(at)?;
        let node = self.mesh.node_mut(self.voters[at])?;
        let answered = match wish {
            Some((version, motion)) => {
                node.decide(self.root, motion.clone(), RecordVersion(*version))
            }
            None => node.finish(self.records[record].clone()),
        };
        let step = match answered {
            Err(WriteError::Level(_)) if !is_willing => {
                self.cannot_fail(at)?;
                return Ok(None);
            }
            Err(WriteError::Proposal(_)) if self.voters.len() == 1 && record == LEVELS => {
                self.cannot_fail(at)?;
                return Ok(None);
            }
            Err(WriteError::Journal(_)) if failure.is_some() => {
                if let Some(left) = left {
                    self.paper[at][record].promised = left;
                    self.failed(at, record, known, failure, None)?;
                    return Ok(None);
                }
                let proposes = self.tries.get(&(at, record)).map(|open| Try {
                    wish: label,
                    ..open.clone()
                });
                self.failed(at, record, known, failure, proposes.as_ref())?;
                return Ok(None);
            }
            other => other?,
        };
        self.cannot_fail(at)?;
        if !is_willing {
            return Err("it asks for what it would not vote for".into());
        }
        if let Some(left) = left {
            self.paper[at][record].promised = left;
        }
        if self.voters.len() == 1 {
            return self.alone(record, label.as_ref(), &known, step);
        }
        if let Some((_, _, Message::Prepare { term, .. })) =
            step.send.first().map(|(to, message)| (at, to, message))
        {
            let round = self.round(&term.round)?;
            if round
                != (
                    known.promised.max(left.unwrap_or_default()).0 + 1,
                    self.rank[at],
                )
            {
                return Err(format!("round {round:?} is not the next after {known:?}").into());
            }
            self.tries.insert(
                (at, record),
                Try {
                    round,
                    wish: label,
                    aims_at,
                    shown: BTreeMap::new(),
                    proposed: None,
                    votes: BTreeSet::new(),
                },
            );
        } else if let Some(open) = self.tries.get_mut(&(at, record))
            && label
                .as_ref()
                .is_none_or(|(version, _)| *version > known.newest)
        {
            // It goes on in the round it holds.
            let done = open
                .proposed
                .as_ref()
                .is_some_and(|(version, _)| *version <= known.newest);
            if !done || open.round != known.promised {
                return Err("it reuses a round it does not hold".into());
            }
            open.wish = label;
            open.aims_at = aims_at;
        }
        self.took(at, step, Some(record))
    }

    /// Writes down that a voter may say now what it reads, for this version.
    fn states(&mut self, at: usize, version: u64) {
        let said = self.stated.entry((at, version)).or_default();
        said.insert(self.reads[at]);
    }

    /// A sole voter decides at once, and sends nothing.
    fn alone(
        &mut self,
        record: usize,
        wish: Option<&(u64, String)>,
        known: &Voter,
        step: Step,
    ) -> Outcome<Option<Learned>> {
        let expected = choice(&[(None, known.newest)], wish);
        let Step { send, outcome } = step;
        if !send.is_empty() {
            return Err("a sole voter sent something".into());
        }
        match (&outcome, expected) {
            (
                Some(Learned::Decided {
                    finished,
                    entry: Some(entry),
                }),
                Some((version, change)),
            ) => {
                let decision: &Decision = &finished.decision;
                let round = self.round(&decision.round)?;
                if round.0 != self.paper[0][record].promised.0 + 1 {
                    return Err("a sole voter does not go on from its own round".into());
                }
                self.paper[0][record].promised = round;
                self.signed(0, record, version, round, &change)?;
                if self.is_true(record, finished)? != (version, change) {
                    return Err("a sole voter decided another change".into());
                }
                self.paper[0][record].newest = version;
                self.entries.push((**entry).clone());
                self.tally.decided += 1;
            }
            (Some(Learned::NotNext(_)), None) => {}
            (got, expected) => return Err(format!("{got:?}, not {expected:?}").into()),
        }
        Ok(outcome)
    }

    /// Checks what a voter sent and learned, and puts it on the wire.
    /// `proposes` is the record it acts on as a proposer.
    fn took(&mut self, at: usize, step: Step, proposes: Option<usize>) -> Outcome<Option<Learned>> {
        let Step { send, outcome } = step;
        if matches!(outcome, Some(Learned::Forgotten(_))) {
            return Err(format!("it was never put back, and hears {outcome:?}").into());
        }
        if let (Some(record), Some(Learned::NotNext(_) | Learned::Refused(_))) =
            (proposes, &outcome)
        {
            self.leaves(at, record);
        }
        match &outcome {
            Some(Learned::Decided { finished, entry }) => {
                let record = self.record(&finished.motion.record(self.root))?;
                let (version, change) = self.is_true(record, finished)?;
                let open = self.tries.get(&(at, record)).ok_or("no try is open")?;
                if open.proposed != Some((version, change.clone()))
                    || !self.is_majority(open.votes.len())
                {
                    return Err("it decided what it did not propose".into());
                }
                if open
                    .wish
                    .as_ref()
                    .is_some_and(|(_, wanted)| *wanted != change)
                {
                    self.tally.finished_for_another += 1;
                }
                let page = &mut self.paper[at][record];
                page.newest = page.newest.max(version);
                self.tally.decided += 1;
                self.tally.levels += u64::from(record == LEVELS);
                self.entries.extend(entry.as_deref().cloned());
            }
            Some(Learned::NotNext(Some(finished))) => {
                let record = self.record(&finished.motion.record(self.root))?;
                let (version, _) = self.is_true(record, finished)?;
                let page = &mut self.paper[at][record];
                if version < page.newest {
                    return Err("it learned of an older version than it knew".into());
                }
                page.newest = version;
            }
            _ => {}
        }
        for (to, message) in send {
            self.marks_hold(at, &message)?;
            if let Message::Propose(proposal) = &message {
                self.proposed(at, proposal)?;
            }
            if let Message::AskReads { below, .. } = &message {
                let below = match below {
                    Some(finished) => self.is_true(LEVELS, finished)?.0,
                    None => 0,
                };
                let open = self.tries.get(&(at, LEVELS)).ok_or("no try is open")?;
                if open.wish.as_ref().map(|(version, _)| *version) != Some(below + 1) {
                    return Err("it asks for a change that does not come next".into());
                }
                self.states(at, below + 1);
            }
            let to = self.place(&to)?;
            if let Message::Prepare { term, .. } = &message {
                let record = self.record(&term.record)?;
                let round = self.round(&term.round)?;
                let open = self.tries.get(&(at, record)).ok_or("no try is open")?;
                if round > open.round || round.1 != self.rank[at] {
                    return Err(format!("asks for {round:?} in {:?}", open.round).into());
                }
                self.tally.lifts += u64::from(round != open.round);
            }
            let message = Message::decode(&message.encode())?;
            self.wire.push((at, to, message));
        }
        Ok(outcome)
    }

    /// Every signature of its own that leaves a voter has a mark that no
    /// other one has, and that the voter's disk counts already.
    fn marks_hold(&mut self, at: usize, message: &Message) -> Outcome {
        let own = self.ids[at];
        let mut signed = Vec::new();
        match message {
            Message::Promised { promised, .. } => {
                signed.push((promised.promise.mark, promised.promise.signature));
            }
            Message::Voted { vote, .. } => signed.push((vote.mark, vote.signature)),
            Message::Reads { stated, .. } => {
                signed.extend(stated.iter().map(|one| (one.mark, one.signature)));
            }
            Message::Propose(proposal) => {
                signed.push((proposal.vote.mark, proposal.vote.signature));
                let promises = proposal.promises.iter().filter(|one| one.voter == own);
                signed.extend(promises.map(|one| (one.mark, one.signature)));
                let ready = proposal.motion.ready.iter().filter(|one| one.voter == own);
                signed.extend(ready.map(|one| (one.mark, one.signature)));
            }
            _ => {}
        }
        let notes = self.disk(at)?.notes()?;
        for (mark, signature) in signed {
            let kept = notes
                .iter()
                .find(|note| note.name == mark.name())
                .ok_or("its disk does not know the start")?;
            if Mark::decode(&kept.value)?.count < mark.count {
                return Err(format!("voter {at} sent {mark:?} before it was counted").into());
            }
            if *self.marks.entry((at, mark)).or_insert(signature) != signature {
                return Err(format!("voter {at} signed two things as {mark:?}").into());
            }
        }
        Ok(())
    }

    /// A try that is over leaves its round to the node as its own.
    fn leaves(&mut self, at: usize, record: usize) {
        if let Some(open) = self.tries.get(&(at, record)) {
            let page = &mut self.paper[at][record];
            page.promised = page.promised.max(open.round);
        }
    }

    /// Checks a proposal of an honest node against the page. The same one
    /// goes to every other voter.
    fn proposed(&mut self, at: usize, proposal: &Proposal) -> Outcome {
        let record = self.record(&proposal.term.record)?;
        let asked = self.on_paper(proposal)?;
        let open = self.tries.get(&(at, record)).ok_or("no try is open")?;
        let made = (asked.version, asked.change.clone());
        if open.proposed.as_ref() == Some(&made) {
            return Ok(());
        }
        let page = &self.paper[at][record];
        let shown: Vec<_> = open
            .shown
            .values()
            .cloned()
            .chain([(page.cast.clone(), page.newest)])
            .collect();
        let expected = choice(&shown, open.wish.as_ref());
        if open.round != asked.round || expected.as_ref() != Some(&made) {
            return Err(format!("proposed {asked:?}, not {expected:?}").into());
        }
        let voters = self.voters.len();
        let says = self.paper[at][record].asked_to_vote(&asked, voters);
        if says != Says::Votes {
            return Err(format!("proposed what it may not sign: {says:?}, {asked:?}").into());
        }
        let open = self.tries.get_mut(&(at, record)).ok_or("no try is open")?;
        open.proposed = Some(made);
        open.votes = BTreeSet::from([at]);
        self.signed(at, record, asked.version, asked.round, &asked.change)
    }

    /// Counts a proposal that breaks a rule, which only a liar makes.
    fn is_refused(&mut self, from: usize, proposal: &Proposal) -> Outcome {
        if !self.is_liar(from) {
            return Err("an honest proposal is refused".into());
        }
        self.tally.refused_lies += 1;
        self.tally.unread_lies += u64::from(self.is_unread(&proposal.motion, proposal.record.0)?);
        Ok(())
    }

    /// Hands a voter one message, and compares its answer with the page's.
    fn deliver(&mut self, from: usize, to: usize, message: Message) -> Outcome<Option<Learned>> {
        self.tally.delivered += 1;
        if self.is_liar(to) {
            self.liar_hears(from, message)?;
            return Ok(None);
        }
        let record = self.record(&message.term().record)?;
        let round = self.round(&message.term().round)?;
        let before = self.paper[to][record].clone();
        let mut vote = None;
        let expected = match &message {
            Message::Prepare { .. } => Some(self.paper[to][record].asked_to_promise(round)),
            Message::Propose(proposal) => {
                let asked = self.on_paper(proposal)?;
                let voters = self.voters.len();
                let says = self.paper[to][record].asked_to_vote(&asked, voters);
                if says == Says::Votes {
                    vote = Some((asked.version, asked.change));
                }
                if says == Says::No {
                    self.is_refused(from, proposal)?;
                }
                Some(says)
            }
            Message::Promised { promised, .. } => {
                let shown = (
                    self.cast(promised.promise.latest)?,
                    promised.finished.as_ref().map_or(0, |one| one.version().0),
                );
                if let Some(open) = self.tries.get_mut(&(to, record))
                    && open.round == round
                    && open.proposed.is_none()
                {
                    open.shown.entry(from).or_insert(shown);
                }
                None
            }
            Message::Voted { vote, .. } => {
                // It counts only for the change the proposer has open.
                if let Some(open) = self.tries.get_mut(&(to, record))
                    && open.round == round
                    && let Some((version, change)) = &open.proposed
                    && let Some(motion) = self.motions.get(change)
                {
                    let ballot = motion.ballot(
                        self.owner,
                        self.root,
                        RecordVersion(*version),
                        ListVersion::FIRST,
                    );
                    let key = self.mesh.key(self.voters[from])?;
                    if *vote == ballot.vote(&message.term().round, self.ids[from], vote.mark, &key)
                    {
                        open.votes.insert(from);
                    }
                }
                None
            }
            Message::Declined { .. } | Message::AskReads { .. } | Message::Reads { .. } => None,
        };
        let asks_what_it_reads = match &message {
            Message::AskReads { below, .. } => Some(match below {
                Some(finished) => self.is_true(LEVELS, finished)?.0,
                None => 0,
            }),
            _ => None,
        };
        let sender = self.ids[from];
        let may_propose = matches!(message, Message::Promised { .. } | Message::Reads { .. });
        let is_for_a_proposer = !matches!(
            message,
            Message::Prepare { .. } | Message::Propose(_) | Message::AskReads { .. }
        );
        let failure = self.set_to_fail(to)?;
        let answered = self.mesh.node_mut(self.voters[to])?.answer(sender, message);
        if let (Err(WriteError::Journal(_)), true) = (&answered, failure.is_some()) {
            let open = self.tries.get(&(to, record)).cloned();
            let proposes = open.filter(|_| may_propose);
            if is_for_a_proposer {
                self.leaves(to, record);
            }
            self.failed(to, record, before, failure, proposes.as_ref())?;
            return Ok(None);
        }
        let step = answered?;
        self.cannot_fail(to)?;
        if let Some((version, change)) = vote {
            self.signed(to, record, version, round, &change)?;
        }
        if let Some(below) = asks_what_it_reads {
            self.says_what_it_reads(to, below, before.newest, &step)?;
        }
        self.tally.not_ready += u64::from(matches!(step.outcome, Some(Learned::NotReady { .. })));
        if let Some(expected) = expected {
            let said = self.said(from, &step)?;
            if said != expected {
                return Err(format!("voter {to} says {said:?}, not {expected:?}").into());
            }
        }
        self.took(to, step, is_for_a_proposer.then_some(record))
    }

    /// Checks what a voter answers when it is asked what it reads for the
    /// change after version `below`. It knows `newest_known` to be finished.
    fn says_what_it_reads(
        &mut self,
        to: usize,
        below: u64,
        newest_known: u64,
        step: &Step,
    ) -> Outcome {
        match step.send.as_slice() {
            [(_, Message::Reads { stated, .. })] if newest_known <= below => {
                self.states(to, below + 1);
                let reads = level(self.reads[to])?.levels().ok_or("a level")?;
                let key = self.mesh.key(self.voters[to])?;
                let following = self.following(below + 1);
                let own = stated.as_ref().map(|stated| {
                    SignedReads::sign(&following, self.ids[to], reads, stated.mark, &key)
                });
                if own.is_none() || *stated != own {
                    return Err(format!("voter {to} says it reads {stated:?}").into());
                }
            }
            [
                (
                    _,
                    Message::Declined {
                        why: Declined::Finished(newest),
                        ..
                    },
                ),
            ] if newest.version().0 == newest_known && newest_known > below => {
                self.tally.passed += 1;
            }
            _ => return Err(format!("it does not say what it reads: {step:?}").into()),
        }
        Ok(())
    }

    /// A voter's answer in the page's words.
    fn said(&self, to: usize, step: &Step) -> Outcome<Says> {
        if matches!(step.outcome, Some(Learned::Refused(_))) && step.send.is_empty() {
            return Ok(Says::No);
        }
        let [(receiver, message)] = step.send.as_slice() else {
            return Err(format!("not one answer: {step:?}").into());
        };
        if self.place(receiver)? != to {
            return Err("it answers somebody else".into());
        }
        Ok(match message {
            Message::Promised { promised, .. } => Says::Promises(
                self.cast(promised.promise.latest)?,
                promised.finished.as_ref().map_or(0, |one| one.version().0),
            ),
            Message::Voted { .. } => Says::Votes,
            Message::Declined { why, .. } => match why {
                Declined::At(None) => Says::At(paper::Round::default()),
                Declined::At(Some(own)) => Says::At(self.round(own)?),
                Declined::Finished(finished) => Says::Newest(finished.version().0),
            },
            _ => return Err("a voter asked instead of answering".into()),
        })
    }

    fn liar_hears(&mut self, from: usize, message: Message) -> Outcome {
        let record = self.record(&message.term().record)?;
        self.liar_answers(from, record, &message)?;
        let lies = &mut self.lies[record];
        if let Message::Reads {
            stated: Some(stated),
            ..
        } = &message
        {
            lies.reads.retain(|known| known.voter != stated.voter);
            lies.reads.push(stated.clone());
        }
        if let Message::Promised { term, promised } = message
            && lies.term.as_ref() == Some(&term)
        {
            if let Some(finished) = &promised.finished
                && lies
                    .newest
                    .as_ref()
                    .is_none_or(|known| known.version() < finished.version())
            {
                lies.newest = Some(finished.clone());
            }
            lies.heard.insert(from, *promised);
        }
        Ok(())
    }

    /// What a liar tells a proposer. It says it reads whatever it likes. One
    /// that signs twice promises any round and hides its votes, and votes for
    /// all it is shown.
    fn liar_answers(&mut self, from: usize, record: usize, message: &Message) -> Outcome {
        let Some((liar, lies)) = self.liar else {
            return Ok(());
        };
        let key = self.mesh.key(self.voters[liar])?;
        let term = message.term().clone();
        let answer = match message {
            Message::AskReads { below, .. } if self.dice.chance(80) => {
                let reads = level(self.any_major()?)?.levels().ok_or("a level")?;
                let below = below.as_ref().map_or(0, |one| one.version().0);
                let following = self.following(below + 1);
                Message::Reads {
                    term,
                    stated: Some(SignedReads::sign(
                        &following,
                        self.ids[liar],
                        reads,
                        UNSEEN,
                        &key,
                    )),
                }
            }
            Message::Prepare { .. } if lies == Lies::InSignatures => {
                let round = self.round(&term.round)?;
                let shown = self.lies[record]
                    .latest
                    .clone()
                    .filter(|(vote, _)| vote.round < term.round && self.dice.chance(30));
                let latest = shown.as_ref().map(|(vote, _)| *vote);
                self.hidden.push((record, round, self.cast(latest)?));
                Message::Promised {
                    promised: Box::new(Promised {
                        promise: term.promise(self.ids[liar], latest, UNSEEN, &key),
                        motion: shown.map(|(_, motion)| motion),
                        finished: None,
                    }),
                    term,
                }
            }
            Message::Propose(proposal) if lies == Lies::InSignatures => {
                let Proposal {
                    record: at, motion, ..
                } = &**proposal;
                let ballot = motion.ballot(self.owner, self.root, *at, term.list);
                let vote = ballot.vote(&term.round, self.ids[liar], UNSEEN, &key);
                let (round, change) = (self.round(&term.round)?, self.label(motion));
                self.signed(liar, record, at.0, round, &change)?;
                Message::Voted { term, vote }
            }
            _ => return Ok(()),
        };
        self.wire.push((liar, from, answer));
        Ok(())
    }

    /// The motion with what a liar says that the voters read: what they said,
    /// or less, or what it made up.
    fn with_readers(&mut self, liar: usize, motion: Motion, version: u64) -> Outcome<Motion> {
        let Some(levels) = motion.levels() else {
            return Ok(motion);
        };
        let key = self.mesh.key(self.voters[liar])?;
        let following = self.following(version);
        let sign = |voter, reads| SignedReads::sign(&following, voter, reads, UNSEEN, &key);
        let mut ready = self.lies[LEVELS].reads.clone();
        match self.dice.below(10) {
            0 => ready.clear(),
            1 => {
                let other = self.honest()[0];
                ready.retain(|stated| stated.voter != self.ids[other]);
                ready.push(sign(self.ids[other], levels.clone()));
            }
            2 => {}
            3 => ready.extend(ready.first().cloned()),
            _ => ready.retain(|stated| stated.reads.cover(&levels)),
        }
        ready.push(sign(self.ids[liar], levels));
        ready.sort_by_key(|stated| stated.voter);
        Ok(Motion { ready, ..motion })
    }

    fn lie_in_a_new_round(&mut self, liar: usize, record: usize) {
        let highest = self
            .honest()
            .iter()
            .map(|at| self.paper[*at][record].promised.0)
            .chain(self.lies[record].term.iter().map(|term| term.round.number))
            .max()
            .unwrap_or(0);
        let term = Term {
            owner: self.owner,
            record: self.records[record].clone(),
            list: ListVersion::FIRST,
            round: Round {
                number: highest + 1,
                proposer: self.ids[liar],
            },
        };
        // It takes each voter up number by number, since no voter jumps. Now
        // and then it asks for the highest number there is.
        for to in self.honest() {
            let own = self.paper[to][record].promised.0;
            let mut numbers: Vec<u64> = (own + 1..=highest + 1).rev().collect();
            if self.dice.chance(20) {
                numbers.push(u64::MAX);
            }
            for number in numbers {
                let mut term = term.clone();
                term.round.number = number;
                let prepare = Message::Prepare { term };
                self.wire.push((liar, to, prepare));
            }
            if record == LEVELS {
                let ask = Message::AskReads {
                    term: term.clone(),
                    packages: vec![LAMPS.into()],
                    below: self.lies[record].newest.clone().map(Box::new),
                };
                self.wire.push((liar, to, ask));
            }
        }
        let open = &mut self.lies[record];
        open.term = Some(term);
        open.heard.clear();
        open.said = None;
    }

    /// The liar asks for a round, or proposes something in the one it has.
    fn lie(&mut self, liar: usize, lies: Lies, record: usize) -> Outcome {
        let others = self.honest();
        let key = self.mesh.key(self.voters[liar])?;
        if self.lies[record].term.is_none() || self.dice.chance(25) {
            self.lie_in_a_new_round(liar, record);
            return Ok(());
        }
        let open = &self.lies[record];
        let term = open.term.clone().ok_or("no round")?;
        let own = term.promise(
            self.ids[liar],
            open.latest.as_ref().map(|(latest, _)| *latest),
            UNSEEN,
            &key,
        );
        let shown = own.latest;
        let mut promises: Vec<Promise> = open.heard.values().map(|heard| heard.promise).collect();
        promises.push(own);
        let obliged = open
            .heard
            .values()
            .filter_map(|heard| heard.promise.latest.zip(heard.motion.clone()))
            .chain(open.latest.clone())
            .max_by_key(|(latest, _)| *latest)
            .map(|(_, motion)| motion);
        let newest = open.newest.clone();
        let mut below = newest.clone();
        let mut version = newest.map_or(0, |finished| finished.version().0) + 1;
        if self.dice.chance(10) {
            version += 1;
        }
        if self.dice.chance(10) {
            below = None;
        }
        if self.dice.chance(15) {
            promises.remove(self.dice.below(promises.len()));
        }
        if self.dice.chance(10) {
            promises.push(own);
        }
        // It keeps no count of the votes it cast for others, so its own
        // promise may hide one as well.
        if lies == Lies::InSignatures {
            let said = (record, self.round(&term.round)?, self.cast(shown)?);
            self.hidden.push(said);
        }
        for to in others {
            if self.dice.chance(25) {
                continue;
            }
            let open = &self.lies[record];
            let motion = match (&open.said, lies) {
                (Some((said, motion)), Lies::InProposals) if *said == version => motion.clone(),
                // It signed for another version in this round. That is
                // allowed, and a fresh change is what it signs here.
                _ => match &obliged {
                    Some(motion) if self.dice.chance(60) => motion.clone(),
                    _ => self.wish(record)?,
                },
            };
            if lies == Lies::InProposals {
                if self.lies[record]
                    .said
                    .as_ref()
                    .is_some_and(|(said, _)| *said != version)
                {
                    return Ok(());
                }
                self.lies[record].said = Some((version, motion.clone()));
            }
            let motion = self.with_readers(liar, motion, version)?;
            let ballot = motion.ballot(self.owner, self.root, RecordVersion(version), term.list);
            let proposal = Proposal {
                term: term.clone(),
                record: RecordVersion(version),
                motion: motion.clone(),
                below: below.clone(),
                promises: promises.clone(),
                vote: ballot.vote(&term.round, self.ids[liar], UNSEEN, &key),
            };
            let asked = self.on_paper(&proposal)?;
            self.signed(liar, record, version, asked.round, &asked.change)?;
            // Nobody signs after it what a voter with an empty page refuses.
            let voters = self.voters.len();
            if Voter::default().asked_to_vote(&asked, voters) == Says::Votes {
                let vote = LatestVote {
                    record: RecordVersion(version),
                    list: term.list,
                    round: term.round,
                    change: motion.hash(),
                };
                let open = &mut self.lies[record];
                if open
                    .latest
                    .as_ref()
                    .is_none_or(|(latest, _)| *latest < vote)
                {
                    open.latest = Some((vote, motion));
                }
            }
            self.wire
                .push((liar, to, Message::Propose(Box::new(proposal))));
        }
        Ok(())
    }

    /// Hands a node an entry, and notes what it knows to be finished after.
    fn hand(&mut self, to: usize, entry: &Entry) -> Outcome {
        let failure = self.set_to_fail(to)?;
        let bytes = Delivery::Full(entry.clone()).encode();
        let is_new = self.disk(to)?.entry(&entry.header().id())?.is_none();
        let taken = self.mesh.node_mut(self.voters[to])?.receive(&bytes);
        if taken.is_err() && failure.is_some() {
            let page = self.paper[to][0].clone();
            return self.failed(to, 0, page, failure, None);
        }
        taken?;
        self.cannot_fail(to)?;
        self.knows(to)?;
        if is_new {
            self.is_overtaken(to)?;
        }
        Ok(())
    }

    /// Ends the tries of a node for versions that an entry on its disk carries
    /// by now, but for one in a round that is still its own and that led to a
    /// finished version. The next version may come in the same round.
    fn is_overtaken(&mut self, at: usize) -> Outcome {
        for record in 0..RECORDS {
            let Some(open) = self.tries.get(&(at, record)) else {
                continue;
            };
            let page = &self.paper[at][record];
            let goes_on = open.round == page.promised
                && open
                    .proposed
                    .as_ref()
                    .is_some_and(|(version, _)| *version <= page.newest);
            let aims_at = open.aims_at;
            if !goes_on && self.stored(at, record)? >= Some(aims_at) {
                self.leaves(at, record);
                self.tries.remove(&(at, record));
            }
        }
        Ok(())
    }

    /// The highest decided version of a record that an entry on the disk of a
    /// node carries. One that waits for the entry before it does not count.
    fn stored(&mut self, at: usize, record: usize) -> Outcome<Option<u64>> {
        let mut highest = None;
        let on_disk = self.disk(at)?.everything()?;
        for stored in on_disk {
            let (Delivery::Full(entry), true) =
                (stored.delivery(), stored.shelf != Shelf::Quarantined)
            else {
                continue;
            };
            let Ok(Opened::Content(Content::Change(change))) = entry.open() else {
                continue;
            };
            let Some(decision) = change.authority.decision() else {
                continue;
            };
            let (motion, version) = (Motion::of(&change), decision.record.0);
            if motion.record(self.root) == self.records[record]
                && self.decided(record, version).contains(&self.label(&motion))
            {
                highest = highest.max(Some(version));
            }
        }
        Ok(highest)
    }

    /// Notes on the page what a node knows to be finished.
    fn knows(&mut self, at: usize) -> Outcome {
        for record in 0..RECORDS {
            let Some(finished) = self.newest(self.voters[at], record)? else {
                continue;
            };
            let version = finished.version().0;
            if self.voters.len() == 1 && version > self.paper[at][record].newest {
                // Its commit failed and was whole on disk after all.
                let round = self.round(&finished.decision.round)?;
                let change = self.label(&finished.motion);
                self.signed(at, record, version, round, &change)?;
                self.paper[at][record].promised = round;
            }
            self.is_true(record, &finished)?;
            let page = &mut self.paper[at][record];
            if version < page.newest {
                return Err("a node forgot a finished version".into());
            }
            page.newest = version;
        }
        Ok(())
    }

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
        Ok(self.mesh.node(self.voters[at])?.journal())
    }

    /// A commit of `at` failed, and its page was `before`. The node says
    /// nothing more. Opened again, it knows what the disk holds: all of what
    /// it was about to say, or nothing. `open` is the try it was about to
    /// propose in.
    fn failed(
        &mut self,
        at: usize,
        record: usize,
        before: Voter,
        failure: Option<Failure>,
        open: Option<&Try>,
    ) -> Outcome {
        self.says_nothing(at, record)?;
        let is_stored = failure == Some(Failure::Everything);
        self.tally.failed_commits[usize::from(is_stored)] += 1;
        if !is_stored {
            self.paper[at][record] = before;
        } else if let Some(open) = open {
            let page = &self.paper[at][record];
            let shown: Vec<_> = open
                .shown
                .values()
                .cloned()
                .chain([(page.cast.clone(), page.newest)])
                .collect();
            let next = choice(&shown, open.wish.as_ref());
            // A level below the last one is refused, and only the round it
            // leaves was stored.
            let next = next.filter(|(version, change)| !self.lowers(record, *version, change));
            let page = &mut self.paper[at][record];
            if let Some((version, change)) = next {
                page.promised = open.round;
                page.cast = Some(Cast {
                    version,
                    round: open.round,
                    change,
                });
            }
        }
        let known = self.paper[at].clone();
        self.mesh.restart(self.voters[at])?;
        let stored: Vec<Entry> = self
            .disk(at)?
            .everything()?
            .into_iter()
            .filter(|record| record.shelf == Shelf::Accepted)
            .filter_map(|record| match record.delivery() {
                Delivery::Full(entry) => Some(entry.clone()),
                Delivery::Withheld(_) => None,
            })
            .collect();
        for entry in stored {
            let is_new = self
                .entries
                .iter()
                .all(|one| one.header().id() != entry.header().id());
            if is_new {
                self.entries.push(entry);
            }
        }
        self.tries.retain(|(of, _), _| *of != at);
        self.knows(at)?;
        if !is_stored && self.paper[at] != known {
            return Err("a node knows what was never stored".into());
        }
        self.waits_as_the_page_says(at)
    }

    /// Whether `change` is a level below the one decided just before.
    fn lowers(&self, record: usize, version: u64, change: &str) -> bool {
        let level = |change: &str| self.motions.get(change).and_then(level_of);
        self.decided(record, version - 1)
            .iter()
            .filter_map(|below| level(below))
            .any(|below| level(change).is_some_and(|to| to < below))
    }

    /// After a failed commit a node answers no voter and asks nothing.
    fn says_nothing(&mut self, at: usize, record: usize) -> Outcome {
        let motion = self.wish(record)?;
        let id = self.records[record].clone();
        let from = self.ids[(at + 1) % self.ids.len()];
        let prepare = Message::Prepare {
            term: Term {
                owner: self.owner,
                record: id.clone(),
                list: ListVersion::FIRST,
                round: Round {
                    number: u64::MAX,
                    proposer: from,
                },
            },
        };
        let version = RecordVersion(self.paper[at][record].newest + 1);
        let root = self.root;
        let node = self.mesh.node_mut(self.voters[at])?;
        let answers = [
            node.answer(from, prepare),
            node.finish(id),
            node.decide(root, motion, version),
        ];
        // It may also refuse a level before it asks anybody.
        if answers.iter().all(Result::is_err) {
            Ok(())
        } else {
            Err(format!("a node spoke after its disk failed: {answers:?}").into())
        }
    }

    fn newest(&self, at: Who, record: usize) -> Outcome<Option<Finished>> {
        Ok(self.mesh.node(at)?.newest(&self.records[record])?)
    }

    fn restart(&mut self, at: usize) -> Outcome {
        self.mesh.restart(self.voters[at])?;
        self.tries.retain(|(of, _), _| *of != at);
        self.tally.restarts += 1;
        self.waits_as_the_page_says(at)
    }

    /// What an operator reads names each version this node voted for that it
    /// does not know to be finished.
    fn waits_as_the_page_says(&self, at: usize) -> Outcome {
        let waiting = self.mesh.node(self.voters[at])?.waiting()?;
        for record in 0..RECORDS {
            let page = &self.paper[at][record];
            let shown = waiting
                .iter()
                .find(|one| one.record == self.records[record]);
            match page.cast.as_ref().filter(|cast| cast.version > page.newest) {
                Some(cast) => {
                    let shown = shown.ok_or("a version that waits is not shown")?;
                    let everyone = shown.answered.len() + shown.missing.len();
                    if shown.version.0 != cast.version
                        || self.round(&shown.round)? != cast.round
                        || shown
                            .motion
                            .as_ref()
                            .map(|motion| motion.hash().to_string())
                            != Some(cast.change.clone())
                        || everyone != self.voters.len()
                    {
                        return Err(format!("{shown:?} is shown, not {cast:?}").into());
                    }
                }
                None => {
                    if shown.is_some() && !self.tries.contains_key(&(at, record)) {
                        return Err("a version that is finished waits".into());
                    }
                }
            }
        }
        Ok(())
    }

    fn act(&mut self) -> Outcome {
        let honest = self.honest();
        let at = honest[self.dice.below(honest.len())];
        let record = self.dice.below(RECORDS);
        match self.dice.below(100) {
            0..12 => {
                let mut version = self.paper[at][record].newest + 1;
                if self.dice.chance(10) {
                    version = version + u64::try_from(self.dice.below(3))? - 1;
                }
                let motion = self.wish(record)?;
                self.ask(at, record, Some(&(version, motion)))?;
            }
            12..15 => {
                self.ask(at, record, None)?;
            }
            15..18 => self.restart(at)?,
            18..20 => {
                let reads = self.any_major()?;
                self.tally.installs[usize::from(reads < self.reads[at])] += 1;
                self.runs(at, reads)?;
                self.waits_as_the_page_says(at)?;
            }
            20..26 if !self.entries.is_empty() => {
                let entry = self.entries[self.dice.below(self.entries.len())].clone();
                self.hand(at, &entry)?;
            }
            26..28 => {
                let draft = relaxed("note 0", FIELD, b"relaxed")?;
                let entry = self
                    .mesh
                    .write_under(self.holder, &self.grant, self.root, &draft)?;
                self.entries.push(entry);
            }
            28..29 if self.voters.len() > 1 && self.tally.forked == 0 => {
                // One more entry with this voter's key, which it does not
                // hold. Its own next one takes the same number.
                let draft = relaxed("note 1", FIELD, b"from a copy")?;
                let change = self.mesh.change(self.voters[at], self.owner, draft)?;
                let entry = self.mesh.forge_content(
                    self.voters[at],
                    self.root,
                    &Content::Change(Box::new(change)),
                )?;
                self.entries.push(entry);
                self.tally.forked = 1;
            }
            29..36 => {
                if let Some((liar, lies)) = self.liar {
                    self.lie(liar, lies, record)?;
                }
            }
            _ if !self.wire.is_empty() => {
                // Late in the wire is more likely, so that a try gets on.
                let length = self.wire.len();
                let next = if self.dice.chance(60) {
                    length - 1 - self.dice.below(length.min(4))
                } else {
                    self.dice.below(length)
                };
                if self.dice.chance(12) {
                    self.wire.swap_remove(next);
                    self.tally.lost += 1;
                    return Ok(());
                }
                let (from, to, message) = if self.dice.chance(12) {
                    self.tally.repeated += 1;
                    self.wire[next].clone()
                } else {
                    self.wire.swap_remove(next)
                };
                self.deliver(from, to, message)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Every message among `live` arrives, in any order. Answers what
    /// `proposer` learned last that is news of `record`.
    fn settle(
        &mut self,
        live: &[usize],
        proposer: usize,
        mut learned: Option<Learned>,
    ) -> Outcome<Option<Learned>> {
        while !self.wire.is_empty() {
            let next = self.dice.below(self.wire.len());
            let (from, to, message) = self.wire.swap_remove(next);
            if live.contains(&to) && live.contains(&from) {
                let news = self.deliver(from, to, message)?;
                if to == proposer && news.is_some() {
                    learned = news;
                }
            }
        }
        Ok(learned)
    }

    /// From here on some majority is up and tells the truth. One of them asks
    /// for one more version of each record until it is decided.
    fn finish(&mut self) -> Outcome {
        self.disks_fail = false;
        self.wire.clear();
        let mut live = self.honest();
        while live.len() > self.voters.len() / 2 + 1 && self.dice.chance(50) {
            live.remove(self.dice.below(live.len()));
        }
        for at in live.clone() {
            if self.dice.chance(30) {
                self.restart(at)?;
            }
        }
        for record in 0..RECORDS {
            let half_decided = live.iter().any(|at| {
                let page = &self.paper[*at][record];
                page.cast
                    .as_ref()
                    .is_some_and(|cast| cast.version > page.newest)
            });
            self.tally.half_decided_at_the_end += u64::from(half_decided);
            let wish = if record == LEVELS {
                self.finish_a_level(&live)?;
                if self.is_split {
                    return Ok(());
                }
                // A level is decided once a majority reads it, so an operator
                // upgrades them.
                for at in &live {
                    self.runs(*at, LAST_LEVEL)?;
                }
                level(LAST_LEVEL)?
            } else {
                self.wish(record)?
            };
            // Each try takes a proposer that is behind up by one number.
            let own = live.iter().map(|at| self.paper[*at][record].promised.0);
            let gap = own.clone().max().unwrap_or(0) - own.min().unwrap_or(0);
            self.tally.widest_gap = self.tally.widest_gap.max(gap);
            let mut tries = 0;
            loop {
                tries += 1;
                if tries > 6 + gap * u64::try_from(live.len())? {
                    return Err(format!("record {record} is stuck: {:?}", self.paper).into());
                }
                let proposer = live[self.dice.below(live.len())];
                let version = self.paper[proposer][record].newest + 1;
                let learned = self.ask(proposer, record, Some(&(version, wish.clone())))?;
                let learned = self.settle(&live, proposer, learned)?;
                if self.is_split {
                    return Ok(());
                }
                if let Some(Learned::Decided { finished, entry }) = learned
                    && finished.motion.hash() == wish.hash()
                {
                    if entry.is_none() {
                        self.carry(&live, &finished)?;
                    }
                    break;
                }
            }
            self.tally.most_tries = self.tally.most_tries.max(tries);
        }
        self.agree(&live)
    }

    /// A level that is half decided is finished by nodes that need not read
    /// it. Now and then none of them reads anything. When a majority shows no
    /// vote for it, it binds nobody, and the version is open.
    fn finish_a_level(&mut self, live: &[usize]) -> Outcome {
        if self.dice.chance(50) {
            for at in live {
                self.runs(*at, 0)?;
            }
        }
        for _ in 0..200 {
            let waits = |at: &&usize| {
                let page = &self.paper[**at][LEVELS];
                page.cast
                    .as_ref()
                    .is_some_and(|cast| cast.version > page.newest)
            };
            let Some(at) = live.iter().find(waits).copied() else {
                return Ok(());
            };
            let proposer = live[self.dice.below(live.len())];
            let newest = self.paper[proposer][LEVELS].newest;
            let learned = self.ask(proposer, LEVELS, None)?;
            let learned = self.settle(live, proposer, learned)?;
            if self.is_split {
                return Ok(());
            }
            // It learned of no newer version, so a majority showed no vote.
            if let Some(Learned::NotNext(known)) = &learned
                && known.as_ref().map_or(0, |known| known.version().0) == newest
            {
                return if self.decided(LEVELS, newest + 1).is_empty() {
                    Ok(())
                } else {
                    Err("a decided level is taken for an open version".into())
                };
            }
            if let Some(Learned::Decided { finished, entry }) = learned {
                let is_unread = level_of(&finished.motion) > Some(self.reads[proposer]);
                self.tally.finished_unread += u64::from(is_unread);
                if entry.is_none() {
                    self.carry(live, &finished)?;
                }
            }
            // One that did not take part learns of it from the entry.
            for entry in self.entries.clone() {
                self.hand(at, &entry)?;
            }
        }
        Err("a level stays half decided".into())
    }

    /// A finished record whose proposer cannot write is carried by another.
    fn carry(&mut self, live: &[usize], finished: &Finished) -> Outcome {
        for at in live {
            match self
                .mesh
                .node_mut(self.voters[*at])?
                .carry(self.root, finished)
            {
                Ok(entry) => {
                    self.entries.push(entry);
                    return self.knows(*at);
                }
                Err(WriteError::NotAccepted(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err("nobody could carry it".into())
    }

    /// Every node that holds every entry holds the versions that were
    /// decided, and shows them. So does one that was not there.
    fn agree(&mut self, live: &[usize]) -> Outcome {
        let joiner = self.mesh.start("joiner")?;
        let mut order: Vec<usize> = (0..self.entries.len()).collect();
        // A node takes nothing under a root whose founding it does not hold.
        for last in (3..order.len()).rev() {
            order.swap(last, self.dice.below(last - 1) + 2);
        }
        // The second time is for an entry of a chain whose first one came
        // after it. A node refuses such an entry and is offered it again.
        for next in order.repeat(2) {
            let entry = self.entries[next].clone();
            self.mesh.deliver(joiner, &entry)?;
            for at in live {
                self.hand(*at, &entry)?;
            }
        }
        let mut everyone: Vec<Who> = live.iter().map(|at| self.voters[*at]).collect();
        everyone.push(joiner);
        for who in everyone {
            if let Some(mark) = self.mesh.node(who)?.forgotten()? {
                return Err(format!("it was never put back, and was shown {mark:?}").into());
            }
            for record in 0..RECORDS {
                let version = self.highest_decided(record);
                let finished = self
                    .newest(who, record)?
                    .ok_or("a node does not know what is decided")?;
                if self.is_true(record, &finished)?.0 != version {
                    return Err(format!("{:?} is not version {version}", finished.version()).into());
                }
                if record == LEVELS {
                    let lamps = myko_entry::TypeName::new(LAMPS, "Lamp", 1);
                    let level = self.mesh.level(who, self.root, &lamps)?;
                    if level != LevelReading::At(LAST_LEVEL) {
                        return Err(format!("the level is {level:?}").into());
                    }
                    continue;
                }
                let shown = self
                    .mesh
                    .shown(who, self.root, &format!("note {record}"), FIELD)?;
                if shown != Shown::Value(value_of(&finished.motion)?) {
                    return Err(format!("{shown:?} is shown, not {:?}", finished.motion).into());
                }
            }
            let disagreements = self.mesh.audit(who)?;
            if !disagreements.is_empty() {
                return Err(format!("{disagreements:#?}").into());
            }
        }
        Ok(())
    }

    fn run(mut self) -> Outcome<Tally> {
        for _ in 0..self.dice.below(150) + 10 {
            self.act()?;
            if self.is_split {
                break;
            }
        }
        if !self.is_split {
            self.finish()?;
        }
        self.tally.split_by_two_signatures = u64::from(self.is_split);
        Ok(self.tally)
    }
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

fn setting(name: &str, otherwise: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(otherwise)
}

#[test]
fn no_version_is_decided_two_ways_and_every_one_can_be_decided() -> Outcome {
    let histories = setting("MYKO_ROUNDS", DEFAULT_HISTORIES);
    let threads = setting("MYKO_ROUNDS_THREADS", 2).max(1);
    let first = setting("MYKO_ROUNDS_FROM", 0);
    let every = setting("MYKO_ROUNDS_REDB", 10).max(1);
    let workers: Vec<_> = (0..threads)
        .map(|thread| {
            std::thread::spawn(move || {
                let mut tally = Tally::default();
                let mut failed = Vec::new();
                for number in (first..first + histories).filter(|one| one % threads == thread) {
                    let is_on_redb = number % every == every - 1;
                    let ran = if is_on_redb {
                        History::<RedbDisk>::new(number).and_then(History::run)
                    } else {
                        History::<MemoryJournal>::new(number).and_then(History::run)
                    };
                    tally.on_redb += u64::from(is_on_redb);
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
    println!("{tally:?}, mismatches {}", failures.len());
    assert_eq!(
        failures.iter().take(20).collect::<Vec<_>>(),
        Vec::<&String>::new()
    );
    Ok(())
}
