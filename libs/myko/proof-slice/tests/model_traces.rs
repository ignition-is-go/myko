//! Schedules of the model checker, run through real nodes.
//!
//! `model_traces/faults.txt` holds the shortest trace of each rule that the
//! model was broken by. In each of them a version is decided two ways, or a
//! record is stuck. A real node leaves the trace at the step that breaks the
//! rule, and the test names that step and what the node does instead.
//!
//! `model_traces/walks.txt` holds random schedules in which the model breaks
//! no rule. There a real node does what the model does at every step: it shows
//! the same vote, proposes the same change, and refuses what the model
//! refuses. `MYKO_MODEL_WALKS` names a file with more of them.
//!
//! After either, the voters decide more versions, and no version is decided
//! two ways. `model_traces/generate.py` writes both files and says what each
//! line means.
//!
//! The model lets a voter promise any higher round. A real voter goes up by
//! one number, so a promise that jumps takes one request for each number.

#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use myko_entry::{
    Decision, Declined, Entry, Finished, ListVersion, Message, Motion, NodeId, PrincipalId,
    RecordId, RecordVersion, Roles, Root, Round, Signs, Term, Vote,
};
use myko_node::{Outcome as Learned, Step};
use myko_proof_slice::{EVERY_ROLE, Mesh, Outcome, Who, note, relaxed};

const FAULTS: &str = include_str!("model_traces/faults.txt");
const WALKS: &str = include_str!("model_traces/walks.txt");

struct Trace<'a> {
    name: &'a str,
    voters: usize,
    /// The proposer of each round, by place.
    proposers: BTreeMap<u64, usize>,
    steps: Vec<Vec<&'a str>>,
}

fn place(name: &str) -> Outcome<usize> {
    Ok(usize::from(
        name.bytes().next().ok_or("no voter")?.wrapping_sub(b'A'),
    ))
}

fn read(text: &str) -> Outcome<Vec<Trace<'_>>> {
    let mut traces: Vec<Trace<'_>> = Vec::new();
    for line in text.lines() {
        let words: Vec<_> = line.split(' ').collect();
        if let ["trace", name, voters, rounds @ ..] = words.as_slice() {
            let proposers = rounds.iter().filter_map(|round| round.split_once('='));
            traces.push(Trace {
                name,
                voters: voters.len(),
                proposers: proposers
                    .map(|(number, by)| Ok((number.parse()?, place(by)?)))
                    .collect::<Outcome<_>>()?,
                steps: Vec::new(),
            });
        } else {
            traces
                .last_mut()
                .ok_or("a step of no trace")?
                .steps
                .push(words);
        }
    }
    Ok(traces)
}

fn motion(value: &str) -> Outcome<Motion> {
    Ok(Motion::from(&relaxed("job", "holder", value.as_bytes())?))
}

/// What a voter does at a step when it is not what the model does.
type Differs = Option<String>;

fn differs(what: impl Into<String>) -> Differs {
    Some(what.into())
}

/// The voters of one record, with every message any of them sent.
struct Run {
    mesh: Mesh,
    voters: Vec<Who>,
    ids: Vec<NodeId>,
    /// Two designated nodes that only write the entries that carry version 1
    /// and version 2.
    carriers: Vec<Who>,
    owner: PrincipalId,
    root: Root,
    proposers: BTreeMap<u64, usize>,
    wishes: BTreeMap<u64, (u64, String)>,
    /// The newest round each voter asked for as a proposer.
    asked: BTreeMap<usize, u64>,
    promises: BTreeMap<(u64, usize), Message>,
    proposals: BTreeMap<(u64, u64, String), Message>,
    votes: BTreeMap<(u64, u64, String), BTreeMap<usize, Vote>>,
    entries: BTreeMap<u64, Entry>,
    lifts: u64,
}

impl Run {
    fn new(trace: &Trace<'_>) -> Outcome<Self> {
        let receipts = Roles {
            signs: Signs::Receipts,
            hosts_proof_page: false,
        };
        let mut mesh = Mesh::new();
        mesh.unaudited = true;
        let mut start = |name: &str, count: usize| -> Outcome<Vec<Who>> {
            (0..count)
                .map(|at| mesh.start(&format!("{name} {at}")))
                .collect()
        };
        let (voters, carriers) = (start("voter", trace.voters)?, start("carrier", 2)?);
        let members: Vec<_> = voters
            .iter()
            .map(|who| (*who, EVERY_ROLE))
            .chain(carriers.iter().map(|who| (*who, receipts)))
            .collect();
        let (owner, first) = mesh.found_principal(voters[0], &members)?;
        let (thing, second) = mesh.found_thing(voters[0], owner, &note())?;
        for who in voters.iter().skip(1).chain(&carriers) {
            for entry in [&first, &second] {
                mesh.deliver(*who, entry)?;
            }
        }
        let ids = voters
            .iter()
            .map(|who| Ok(mesh.node(*who)?.id()))
            .collect::<Outcome<_>>()?;
        let mut wishes = BTreeMap::new();
        for step in &trace.steps {
            if let ["propose", _, number, version, value, _] = step.as_slice() {
                wishes
                    .entry(number.parse()?)
                    .or_insert((version.parse()?, (*value).to_owned()));
            }
        }
        Ok(Self {
            mesh,
            voters,
            ids,
            carriers,
            owner,
            root: Root::Thing(thing),
            proposers: trace.proposers.clone(),
            wishes,
            asked: BTreeMap::new(),
            promises: BTreeMap::new(),
            proposals: BTreeMap::new(),
            votes: BTreeMap::new(),
            entries: BTreeMap::new(),
            lifts: 0,
        })
    }

    fn record(&self) -> Outcome<RecordId> {
        Ok(motion("")?.record(self.root))
    }

    fn answer(&mut self, from: usize, to: usize, message: &Message) -> Outcome<Step> {
        let message = Message::decode(&message.encode())?;
        Ok(self
            .mesh
            .node_mut(self.voters[to])?
            .answer(self.ids[from], message)?)
    }

    fn newest(&self, at: usize) -> Outcome<u64> {
        let newest = self.mesh.node(self.voters[at])?.newest(&self.record()?);
        Ok(newest.map_or(0, |finished| finished.version().0))
    }

    fn proposer(&self, number: u64) -> Outcome<usize> {
        Ok(*self.proposers.get(&number).ok_or("nobody's round")?)
    }

    /// Asks `voter` for the round with this number. Answers its promise, or
    /// its own round.
    fn ask(
        &mut self,
        voter: usize,
        number: u64,
        by: usize,
    ) -> Outcome<Result<Message, Option<Round>>> {
        let term = Term {
            owner: self.owner,
            record: self.record()?,
            list: ListVersion::FIRST,
            round: Round {
                number,
                proposer: self.ids[by],
            },
        };
        let step = self.answer(by, voter, &Message::Prepare { term, motion: None })?;
        match step.send.into_iter().next() {
            Some((_, promised @ Message::Promised { .. })) => Ok(Ok(promised)),
            Some((
                _,
                Message::Declined {
                    why: Declined::At(own),
                    ..
                },
            )) => Ok(Err(own)),
            other => Err(format!("neither a promise nor its own round: {other:?}").into()),
        }
    }

    fn promise(&mut self, voter: usize, number: u64, shown: &str, newest: u64) -> Outcome<Differs> {
        let by = self.proposer(number)?;
        if by == voter {
            return self.open(voter, number);
        }
        let mut next = number;
        let promised = loop {
            match self.ask(voter, next, by)? {
                Ok(promised) if next == number => break promised,
                Ok(_) => next += 1,
                Err(own) => {
                    let own = own.map_or(0, |own| own.number);
                    if own >= number || own >= next {
                        return Ok(differs(format!("its own round is {own}")));
                    }
                    next = own + 1;
                    self.lifts += 1;
                }
            }
        };
        let Message::Promised { promised: kept, .. } = &promised else {
            return Err("a promise".into());
        };
        let vote = match (&kept.promise.latest, &kept.motion) {
            (Some(latest), Some(kept)) => {
                let value = ["x", "z"]
                    .into_iter()
                    .find(|value| motion(value).is_ok_and(|motion| motion == *kept))
                    .ok_or("a change of the trace")?;
                format!("{}/{}/{value}", latest.record.0, latest.round.number)
            }
            _ => "-".to_owned(),
        };
        let finished = kept.finished.as_ref().map_or(0, |one| one.version().0);
        self.promises.insert((number, voter), promised);
        Ok(if (vote.as_str(), finished) == (shown, newest) {
            None
        } else {
            differs(format!("shows {vote} and {finished}"))
        })
    }

    /// Has `voter` ask for its own round with this number.
    fn open(&mut self, voter: usize, number: u64) -> Outcome<Differs> {
        // A node proposes on in a round it holds. The model asks for another.
        self.mesh.restart(self.voters[voter])?;
        loop {
            let step = match self.wishes.get(&number).cloned() {
                Some((version, value)) => self.mesh.node_mut(self.voters[voter])?.decide(
                    self.root,
                    motion(&value)?,
                    RecordVersion(version),
                )?,
                None => {
                    let record = self.record()?;
                    self.mesh.node_mut(self.voters[voter])?.finish(record)?
                }
            };
            let Some((_, Message::Prepare { term, .. })) = step.send.first() else {
                return Ok(differs(format!("asks nobody: {:?}", step.outcome)));
            };
            if term.round.number >= number {
                self.asked.insert(voter, term.round.number);
                return Ok((term.round.number > number)
                    .then(|| format!("asks for round {}", term.round.number)));
            }
        }
    }

    fn propose(
        &mut self,
        by: usize,
        number: u64,
        version: u64,
        value: &str,
        on: &str,
    ) -> Outcome<Differs> {
        // A node that was opened again holds no round, and asks for one.
        let goes_on = self.asked.get(&by) != Some(&number)
            || self.proposals.keys().any(|(round, ..)| *round == number);
        let mut step = Step::default();
        if goes_on {
            // It knows the version below from a promise, in the model.
            if self.newest(by)? + 1 < version {
                self.learn(by, version - 1, None)?;
            }
            step = self.mesh.node_mut(self.voters[by])?.decide(
                self.root,
                motion(value)?,
                RecordVersion(version),
            )?;
        } else {
            for voter in on.chars().map(|name| place(&name.to_string())) {
                let voter = voter?;
                if voter == by {
                    continue;
                }
                let Some(promise) = self.promises.get(&(number, voter)).cloned() else {
                    return Ok(differs("has no such promise"));
                };
                step = self.answer(voter, by, &promise)?;
            }
        }
        let Some((_, message)) = step.send.into_iter().next() else {
            return Ok(differs(match step.outcome {
                Some(Learned::Outranked(own)) => format!("its own round is {}", own.number),
                Some(outcome) => format!("proposes nothing: {outcome:?}"),
                None => "proposes nothing".to_owned(),
            }));
        };
        let Message::Propose(proposal) = &message else {
            return Ok(differs(format!(
                "asks for round {}",
                message.term().round.number
            )));
        };
        let (does, vote) = (proposal.record.0, proposal.vote);
        let other = ["x", "z"]
            .into_iter()
            .find(|value| motion(value).is_ok_and(|motion| motion == proposal.motion))
            .ok_or("a change of the trace")?;
        let key = (number, does, other.to_owned());
        self.voted(by, &key, vote)?;
        self.proposals.insert(key, message);
        Ok(((does, other) != (version, value)).then(|| format!("proposes {does} {other}")))
    }

    fn voted(&mut self, by: usize, key: &(u64, u64, String), vote: Vote) -> Outcome {
        let (number, version, value) = key;
        let round = Round {
            number: *number,
            proposer: self.ids[self.proposer(*number)?],
        };
        let ballot = motion(value)?.ballot(
            self.owner,
            self.root,
            RecordVersion(*version),
            ListVersion::FIRST,
        );
        if vote != ballot.vote(&round, self.ids[by], &self.mesh.key(self.voters[by])?) {
            return Err("a vote for something else".into());
        }
        let key = (*version, *number, value.clone());
        self.votes.entry(key).or_default().insert(by, vote);
        Ok(())
    }

    fn sign(&mut self, voter: usize, number: u64, version: u64, value: &str) -> Outcome<Differs> {
        let key = (number, version, value.to_owned());
        let Some(proposal) = self.proposals.get(&key).cloned() else {
            return Ok(differs("there is no such proposal"));
        };
        let step = self.answer(self.proposer(number)?, voter, &proposal)?;
        match step.send.into_iter().next() {
            Some((_, Message::Voted { vote, .. })) => {
                self.voted(voter, &key, vote)?;
                Ok(None)
            }
            Some((_, Message::Declined { why, .. })) => Ok(differs(match why {
                Declined::At(own) => {
                    format!("its own round is {}", own.map_or(0, |own| own.number))
                }
                Declined::Finished(finished) => format!("holds {}", finished.version().0),
                Declined::Unwilling => "is unwilling".to_owned(),
            })),
            _ => Ok(differs(format!("{:?}", step.outcome))),
        }
    }

    /// Votes of a majority in one round for this version.
    fn decided(&self, version: u64) -> Vec<(u64, String)> {
        self.votes
            .iter()
            .filter(|((of, ..), signers)| *of == version && signers.len() * 2 > self.voters.len())
            .map(|((_, number, value), _)| (*number, value.clone()))
            .collect()
    }

    /// `voter` comes to hold this version, from the votes in `of` when it
    /// proposed it, or from an entry.
    fn learn(&mut self, voter: usize, version: u64, of: Option<&str>) -> Outcome<Differs> {
        let Some((number, value)) = self.decided(version).into_iter().next() else {
            return Ok(differs("nothing is decided"));
        };
        let votes = self.votes[&(version, number, value.clone())].clone();
        if let Some(of) = of
            && self.asked.get(&voter) == Some(&number)
        {
            for name in of.chars() {
                let from = place(&name.to_string())?;
                if let (true, Some(vote)) = (from != voter, votes.get(&from)) {
                    let term = self.proposals[&(number, version, value.clone())]
                        .term()
                        .clone();
                    let _ = self.answer(from, voter, &Message::Voted { term, vote: *vote })?;
                }
            }
        }
        if self.newest(voter)? < version {
            let entry = if let Some(entry) = self.entries.get(&version) {
                entry.clone()
            } else {
                let round = Round {
                    number,
                    proposer: self.ids[self.proposer(number)?],
                };
                let finished = Finished {
                    motion: motion(&value)?,
                    decision: Decision::new(
                        RecordVersion(version),
                        ListVersion::FIRST,
                        round,
                        votes.into_values().collect(),
                    ),
                };
                let carrier = self.carriers[usize::try_from(version - 1)?];
                let entry = self.mesh.node_mut(carrier)?.carry(self.root, &finished)?;
                self.entries.insert(version, entry.clone());
                entry
            };
            self.mesh.deliver(self.voters[voter], &entry)?;
        }
        let newest = self.newest(voter)?;
        Ok((newest < version).then(|| format!("holds {newest}")))
    }

    fn step(&mut self, step: &[&str]) -> Outcome<Differs> {
        match step {
            ["promise", voter, number, shown, newest] => {
                self.promise(place(voter)?, number.parse()?, shown, newest.parse()?)
            }
            ["propose", by, number, version, value, on] => {
                self.propose(place(by)?, number.parse()?, version.parse()?, value, on)
            }
            ["sign" | "again", voter, number, version, value] => {
                self.sign(place(voter)?, number.parse()?, version.parse()?, value)
            }
            ["refuse", voter, number, version, value] => {
                let signed = self.sign(place(voter)?, number.parse()?, version.parse()?, value)?;
                Ok(signed.is_none().then(|| "signs it".to_owned()))
            }
            ["stale", voter, number] => {
                let number = number.parse()?;
                let asked = self.ask(place(voter)?, number, self.proposer(number)?)?;
                Ok(asked.is_ok().then(|| "promises it".to_owned()))
            }
            ["hold", voter, version, _, of] => {
                self.learn(place(voter)?, version.parse()?, Some(of))
            }
            ["get", voter, version] => self.learn(place(voter)?, version.parse()?, None),
            ["restart", voter] => {
                let voter = place(voter)?;
                self.mesh.restart(self.voters[voter])?;
                self.asked.remove(&voter);
                Ok(None)
            }
            // The model writes what it read here in a later step.
            ["read" | "check", ..] => Ok(None),
            other => Err(format!("no such step: {other:?}").into()),
        }
    }

    /// From here on every message arrives. Each voter in turn has one more
    /// version decided, and all agree on every version there was.
    fn finish(&mut self) -> Outcome {
        let mut known: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
        for version in 1..=2 {
            for (_, value) in self.decided(version) {
                let change = motion(&value)?.hash().to_string();
                known.entry(version).or_default().insert(change);
            }
        }
        for by in 0..self.voters.len() {
            let wish = motion(&format!("after {by}"))?;
            let mut tries = 0;
            loop {
                tries += 1;
                if tries > 20 {
                    return Err("the record is stuck".into());
                }
                let version = RecordVersion(self.newest(by)? + 1);
                let step = self.mesh.node_mut(self.voters[by])?.decide(
                    self.root,
                    wish.clone(),
                    version,
                )?;
                let mut wire: VecDeque<_> = VecDeque::from([(by, step)]);
                let mut is_done = false;
                while let Some((from, step)) = wire.pop_front() {
                    if let Some(Learned::Decided { finished, .. }) = step.outcome {
                        is_done |= finished.motion == wish;
                        let change = finished.motion.hash().to_string();
                        known
                            .entry(finished.version().0)
                            .or_default()
                            .insert(change);
                    }
                    for (to, message) in step.send {
                        let to = self.ids.iter().position(|id| *id == to);
                        let to = to.ok_or("a stranger")?;
                        wire.push_back((to, self.answer(from, to, &message)?));
                    }
                }
                if is_done {
                    break;
                }
            }
        }
        match known.iter().find(|(_, changes)| changes.len() != 1) {
            Some((version, _)) => Err(format!("version {version} is decided two ways").into()),
            None => Ok(()),
        }
    }
}

/// Runs a trace. Answers every step at which a node did something else, by
/// its number.
fn run(trace: &Trace<'_>) -> Outcome<(Vec<(usize, String)>, u64)> {
    let mut run = Run::new(trace)?;
    let mut found = Vec::new();
    for (at, step) in trace.steps.iter().enumerate() {
        let differs = run
            .step(step)
            .map_err(|error| format!("{} step {}, {step:?}: {error}", trace.name, at + 1))?;
        found.extend(differs.map(|what| (at + 1, what)));
    }
    run.finish()
        .map_err(|error| format!("{}: {error}", trace.name))?;
    Ok((found, run.lifts))
}

/// Where a real node leaves each trace, and what it does there. The steps
/// after it lack a message then, and are not listed. A trace that is not here
/// is followed to its end.
const LEAVES: [(&str, usize, &str); 12] = [
    ("promise-in-memory/1", 8, "its own round is 2"),
    ("vote-in-memory/1", 6, "asks for round 2"),
    ("torn-promise/1", 7, "shows 1/1/x and 0"),
    ("torn-vote/1", 9, "its own round is 2"),
    ("sign-below-promise/1", 6, "its own round is 2"),
    ("minority-promises/1", 3, "proposes nothing"),
    ("free-choice/1", 7, "proposes 1 x"),
    ("free-choice/2", 7, "proposes 1 x"),
    ("take-lowest/1", 10, "proposes 1 z"),
    ("proposer-exempt/1", 7, "its own round is 2"),
    ("two-in-a-round/1", 5, "asks for round 2"),
    ("vote-no-promise/1", 8, "its own round is 2"),
];

/// The rules that no step breaks. The votes of two rounds are not a decision
/// (`mixed-rounds`), and what a voter may do next is what the model lost in
/// the other two.
const FOLLOWED: [&str; 3] = ["mixed-rounds/1", "refuse-second/1", "below-missing/2"];

#[test]
fn a_node_leaves_the_trace_of_a_broken_rule_where_the_rule_is_broken() -> Outcome {
    let mut left = Vec::new();
    let mut followed = Vec::new();
    for trace in read(FAULTS)? {
        match run(&trace)?.0.into_iter().next() {
            Some((step, what)) => left.push((trace.name, step, what)),
            None => followed.push(trace.name),
        }
    }
    let left: Vec<_> = left
        .iter()
        .map(|(name, step, what)| (*name, *step, what.as_str()))
        .collect();
    assert_eq!(left, LEAVES);
    assert_eq!(followed, FOLLOWED);
    Ok(())
}

/// The votes for x that this trace leaves behind are of a majority, and of
/// two rounds. They prove nothing under either.
#[test]
fn votes_of_two_rounds_are_no_decision() -> Outcome {
    let traces = read(FAULTS)?;
    let trace = traces
        .iter()
        .find(|trace| trace.name == "mixed-rounds/1")
        .ok_or("the trace")?;
    let mut run = Run::new(trace)?;
    for step in &trace.steps {
        assert_eq!(run.step(step)?, None);
    }
    let x: BTreeMap<u64, _> = run
        .votes
        .iter()
        .filter(|((_, _, value), _)| value == "x")
        .map(|((_, number, _), votes)| (*number, votes))
        .collect();
    let signers: BTreeSet<_> = x.values().flat_map(|votes| votes.keys()).collect();
    assert!(x.len() == 2 && signers.len() == 2);
    assert!(run.decided(1).is_empty());
    let votes: Vec<Vote> = x
        .values()
        .flat_map(|votes| votes.values())
        .copied()
        .collect();
    let list = run
        .mesh
        .node(run.voters[0])?
        .designated(&run.owner)?
        .ok_or("the list")?;
    for number in x.keys() {
        let round = Round {
            number: *number,
            proposer: run.ids[run.proposer(*number)?],
        };
        let finished = Finished {
            motion: motion("x")?,
            decision: Decision::new(RecordVersion(1), ListVersion::FIRST, round, votes.clone()),
        };
        let proof = finished.verify(run.owner, run.root, &list, ListVersion::FIRST);
        assert!(proof.is_err(), "round {number}");
    }
    Ok(())
}

/// Every schedule in which the model breaks no rule goes the same way.
#[test]
fn nodes_do_what_the_model_does() -> Outcome {
    let more = match std::env::var_os("MYKO_MODEL_WALKS") {
        Some(path) => std::fs::read_to_string(path)?,
        None => String::new(),
    };
    let (mut walks, mut steps, mut lifts) = (0, 0, 0);
    for trace in read(WALKS)?.into_iter().chain(read(&more)?) {
        let (found, lifted) = run(&trace)?;
        assert_eq!(found, [], "{}", trace.name);
        walks += 1;
        steps += trace.steps.len();
        lifts += lifted;
    }
    println!("walks {walks}, steps {steps}, voters lifted {lifts}, mismatches 0");
    Ok(())
}
