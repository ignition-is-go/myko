//! Voters on disk, killed with SIGKILL before and after every commit.
//!
//! A child process runs the voters of one owner, each on its own journal
//! file, through a random exchange with rival proposers. It prints every
//! message a node hands out, once the node handed it out. The parent runs it
//! again and again, and kills it at each commit in turn: when the node is
//! about to write, and when the write is done and nothing was sent yet. In
//! further runs it kills at a random moment, most of them inside a commit.
//!
//! The parent then opens the files. No voter may contradict what it sent: it
//! still holds every promise, shows every vote, and knows every version it
//! called decided. The voters then decide the next version, and no version
//! has two changes with a majority, whoever signed before the kill.
//!
//! `MYKO_STRICT_KILL_SEEDS` sets how many exchanges are swept, and
//! `MYKO_STRICT_KILLS` how many kills at random moments follow.

#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    io::{BufRead, BufReader},
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};

use myko_entry::{
    ChainId, Delivery, EntryId, FoundPrincipal, Keypair, LatestVote, ListVersion, Member, Message,
    Millis, Motion, NodeId, NodeList, Proposal, RecordId, RecordVersion, Root, Round, Sequence,
    Starts, Term, ThingId, WallTime,
};
use myko_journal::{Journal, JournalError, Note, NoteEdit, Record};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Clock, Entropy, Env, Identity, Node, Outcome as Learned, Step};
use myko_proof_slice::{EVERY_ROLE, Outcome, note, relaxed};

const FOLDER: &str = "MYKO_STRICT_KILL_FOLDER";
const SEED: &str = "MYKO_STRICT_KILL_SEED";
const VOTERS: &str = "MYKO_STRICT_KILL_VOTERS";
/// The commit the child stops at, and on which side of it: `7 before`.
const STOP: &str = "MYKO_STRICT_KILL_STOP";
/// Starts every line the parent reads from a child.
const MARK: &str = "\u{1e}strict-kill-child:";
/// How long the parent waits for a child, and a child for its parent.
const PATIENCE: Duration = Duration::from_secs(60);
/// The steps of one exchange. A child ends by itself after them.
const STEPS: usize = 60;

fn tell(what: &str) {
    println!("{MARK}{what}");
}

const fn roll(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn below(state: &mut u64, bound: usize) -> usize {
    usize::try_from(roll(state) >> 8).unwrap_or(0) % bound.max(1)
}

struct Fixed(u64);

impl Clock for Fixed {
    fn now(&self) -> WallTime {
        WallTime(1)
    }
}

impl Entropy for Fixed {
    fn fill(&mut self, bytes: &mut [u8]) {
        for byte in bytes {
            *byte = roll(&mut self.0).to_le_bytes()[0];
        }
    }
}

/// A journal that stops the process at one commit, until it is killed.
struct Stopping {
    inner: RedbJournal,
    commits: Rc<Cell<Option<u64>>>,
    stop: String,
}

impl Stopping {
    fn reach(&self, side: &str) {
        if let Some(commits) = self.commits.get()
            && self.stop == format!("{commits} {side}")
        {
            tell("STOPPED");
            std::thread::sleep(PATIENCE);
            panic!("the parent never killed the child");
        }
    }
}

impl Journal for Stopping {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.inner.start()
    }

    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        self.commits.set(self.commits.get().map(|count| count + 1));
        self.reach("before");
        self.inner.commit_noted(batch, notes)?;
        self.reach("after");
        Ok(())
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.inner.notes()
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.inner.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.inner.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.inner.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.inner.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.inner.forks()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.inner.set_aside()
    }
}

type Voter = Node<Stopping, Keypair>;

/// The voters of one owner, each on its own file in `folder`.
struct Voters {
    nodes: Vec<Voter>,
    commits: Rc<Cell<Option<u64>>>,
}

fn key(voter: usize) -> Keypair {
    Keypair::from_seed(&[u8::try_from(voter + 1).unwrap_or(0); 32])
}

fn id(voter: usize) -> NodeId {
    use myko_entry::Signer as _;
    NodeId::of_first_key(&key(voter).public())
}

impl Voters {
    fn open(folder: &Path, count: usize, stop: &str) -> Outcome<Self> {
        let commits = Rc::new(Cell::new(None));
        let nodes = (0..count)
            .map(|voter| {
                let file = folder.join(format!("{voter}.redb"));
                // A start draws other bytes than the one before it, as from
                // the operating system. Else it would take that one's name.
                let start = if file.exists() { 1_000 } else { 77 };
                let inner = RedbJournal::open(file, Options::default())?;
                Ok(Node::open(
                    Identity::first(key(voter)),
                    Stopping {
                        inner,
                        commits: Rc::clone(&commits),
                        stop: stop.to_owned(),
                    },
                    Build::opaque().reading(&note().package, 1),
                    Env {
                        clock: Box::new(Fixed(1)),
                        entropy: Box::new(Fixed(start + u64::try_from(voter)?)),
                    },
                )?)
            })
            .collect::<Outcome<Vec<_>>>()?;
        Ok(Self { nodes, commits })
    }

    fn found(&mut self) -> Outcome<Root> {
        use myko_entry::Signer as _;
        let members = (0..self.nodes.len())
            .map(|voter| Member {
                node: id(voter),
                key: key(voter).public(),
                roles: EVERY_ROLE,
            })
            .collect();
        let (owner, first) = self.nodes[0].found_principal(FoundPrincipal {
            nodes: NodeList::new(members)?,
            recovery: Vec::new(),
            undo_window: Millis(0),
        })?;
        let (thing, second) = self.nodes[0].found_thing(owner, note())?;
        for node in self.nodes.iter_mut().skip(1) {
            node.want(Root::Principal(owner), [])?;
            node.want(Root::Thing(thing), [])?;
            for entry in [&first, &second] {
                node.receive(&Delivery::Full(entry.clone()).encode())?;
            }
        }
        Ok(Root::Thing(thing))
    }
}

fn record(root: Root) -> RecordId {
    RecordId::new(root, &note(), &myko_entry::Subject::Entity("job".into()))
}

fn motion(value: &str) -> Outcome<Motion> {
    Ok(Motion::from(&relaxed("job", "holder", value.as_bytes())?))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").ok();
        text
    })
}

fn unhex(text: &str) -> Outcome<Vec<u8>> {
    (0..text.len() / 2)
        .map(|at| {
            let byte = text.get(2 * at..2 * at + 2).ok_or("not hexadecimal")?;
            Ok(u8::from_str_radix(byte, 16)?)
        })
        .collect()
}

/// The child. It does nothing unless the parent starts it.
#[test]
#[ignore = "run by a_killed_voter_never_contradicts_what_it_sent as a child process"]
fn child_votes_until_killed() -> Outcome {
    let Some(folder) = std::env::var_os(FOLDER) else {
        return Ok(());
    };
    let count = std::env::var(VOTERS)?.parse()?;
    let mut dice = std::env::var(SEED)?.parse::<u64>()? * 0x9e37_79b9 + 0x1234_5678_9abc;
    let mut voters = Voters::open(Path::new(&folder), count, &std::env::var(STOP)?)?;
    let root = voters.found()?;
    tell(&format!("ROOT {root}"));
    voters.commits.set(Some(0));
    let mut wire: Vec<(usize, NodeId, Message)> = Vec::new();
    for step in 0..STEPS {
        let (at, Step { send, outcome }) = if wire.is_empty() || below(&mut dice, 5) == 0 {
            let at = below(&mut dice, count);
            let version = voters.nodes[at]
                .newest(&record(root))?
                .map_or(1, |newest| newest.version().0 + 1);
            let wish = motion(&format!("{at} at {step}"))?;
            let step = voters.nodes[at].decide(root, wish, RecordVersion(version))?;
            (at, step)
        } else {
            let next = below(&mut dice, wire.len());
            let (from, to, message) = wire.swap_remove(next);
            let at = (0..count).find(|at| id(*at) == to).ok_or("a stranger")?;
            (at, voters.nodes[at].answer(id(from), message)?)
        };
        for (to, message) in send {
            tell(&format!("SENT {at} {}", hex(&message.encode())));
            wire.push((at, to, message));
        }
        if let Some(Learned::Decided { finished, entry }) = outcome {
            let change = finished.motion.hash();
            tell(&format!("DECIDED {at} {} {change}", finished.version().0));
            for (other, node) in voters.nodes.iter_mut().enumerate() {
                if let Some(entry) = &entry
                    && other != at
                    && below(&mut dice, 2) == 0
                {
                    node.receive(&Delivery::Full((**entry).clone()).encode())?;
                }
            }
        }
    }
    tell(&format!("COMMITS {}", voters.commits.get().unwrap_or(0)));
    Ok(())
}

/// A child process. Dropping it kills it, so a test that fails leaves none.
struct Running {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl Running {
    fn start(folder: &Path, voters: usize, seed: u64, stop: &str) -> Outcome<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "child_votes_until_killed",
                "--ignored",
                "--nocapture",
            ])
            .env(FOLDER, folder)
            .env(VOTERS, voters.to_string())
            .env(SEED, seed.to_string())
            .env(STOP, stop)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("no output")?;
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(at) = line.find(MARK)
                    && let Some(said) = line.get(at + MARK.len()..)
                    && sender.send(said.to_owned()).is_err()
                {
                    break;
                }
            }
        });
        Ok(Self { child, lines })
    }

    /// Reads until a line starts with `word`, keeping every line.
    fn wait_for(&self, word: &str, kept: &mut Vec<String>) -> Outcome {
        let end = Instant::now() + PATIENCE;
        loop {
            let line = self
                .lines
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .map_err(|_| format!("the child never said {word}; it said {kept:?}"))?;
            let found = line.starts_with(word);
            kept.push(line);
            if found {
                return Ok(());
            }
        }
    }

    fn kill(mut self, kept: &mut Vec<String>) -> Outcome {
        self.child.kill()?;
        let status = self.child.wait()?;
        // The channel closes when the reader has read all there is.
        kept.extend(self.lines.iter());
        assert_eq!(status.signal(), Some(9), "not killed: {status}");
        Ok(())
    }
}

/// What the child's nodes said before it died.
#[derive(Default)]
struct Said {
    root: Option<Root>,
    promised: BTreeMap<usize, Round>,
    votes: BTreeMap<usize, BTreeSet<LatestVote>>,
    decided: BTreeMap<u64, BTreeSet<String>>,
    knows: BTreeMap<usize, u64>,
    proposals: Vec<Proposal>,
}

fn cast(proposal: &Proposal) -> LatestVote {
    LatestVote {
        record: proposal.record,
        list: proposal.term.list,
        round: proposal.term.round,
        change: proposal.motion.hash(),
    }
}

impl Said {
    fn read(lines: &[String]) -> Outcome<Self> {
        let mut said = Self::default();
        for line in lines {
            let words: Vec<_> = line.split(' ').collect();
            match words.as_slice() {
                ["ROOT", root] => said.root = Some(Root::Thing(ThingId::parse(root)?)),
                ["SENT", at, bytes] => {
                    said.sent(at.parse()?, &Message::decode(&unhex(bytes)?)?);
                }
                ["DECIDED", at, version, change] => {
                    let (at, version) = (at.parse()?, version.parse()?);
                    let changes = said.decided.entry(version).or_default();
                    changes.insert((*change).to_owned());
                    said.knows.insert(at, version);
                }
                _ => {}
            }
        }
        Ok(said)
    }

    fn sent(&mut self, by: usize, message: &Message) {
        let round = message.term().round;
        let mut raise = || {
            let promised = self.promised.entry(by).or_insert(round);
            *promised = (*promised).max(round);
        };
        match message {
            Message::Promised { .. } => raise(),
            Message::Propose(proposal) => {
                raise();
                self.votes.entry(by).or_default().insert(cast(proposal));
                self.proposals.push((**proposal).clone());
            }
            Message::Voted { term, vote } => {
                raise();
                // The proposal it is for is the one its signature covers.
                let voted = self.proposals.iter().find(|proposal| {
                    let ballot = proposal.motion.ballot(
                        term.owner,
                        term.record.root(),
                        proposal.record,
                        term.list,
                    );
                    proposal.term == *term
                        && ballot.vote(&round, id(by), vote.mark, &key(by)) == *vote
                });
                let voted = voted.unwrap_or_else(|| panic!("a vote for nothing proposed"));
                self.votes.entry(by).or_default().insert(cast(voted));
            }
            Message::Prepare { .. }
            | Message::Declined { .. }
            | Message::AskReads { .. }
            | Message::Reads { .. } => {}
        }
    }
}

/// Opens the files the child left, and holds each voter to what it said.
fn hold_to_it(folder: &Path, count: usize, said: &Said) -> Outcome {
    let mut voters = Voters::open(folder, count, "")?;
    let Some(root) = said.root else {
        return Ok(());
    };
    let owner = voters.nodes[0].owner_of(&root)?.ok_or("the owner")?;
    for (at, version) in &said.knows {
        let newest = voters.nodes[*at].newest(&record(root))?;
        assert!(newest.is_some_and(|newest| newest.version().0 >= *version));
    }
    if count > 1 {
        for (at, node) in voters.nodes.iter_mut().enumerate() {
            let from = id((at + 1) % count);
            let term = |number| Term {
                owner,
                record: record(root),
                list: ListVersion::FIRST,
                round: Round {
                    number,
                    proposer: from,
                },
            };
            let mut ask = |number| -> Outcome<Message> {
                let prepare = Message::Prepare { term: term(number) };
                let step = node.answer(from, prepare)?;
                let (_, message) = step.send.into_iter().next().ok_or("no answer")?;
                Ok(message)
            };
            // No round has the number 0, so the answer is the voter's own.
            let Message::Declined {
                why: myko_entry::Declined::At(own),
                ..
            } = ask(0)?
            else {
                return Err(format!("voter {at} promises round 0").into());
            };
            let promised = said.promised.get(&at).copied();
            assert!(own >= promised, "voter {at} forgot {promised:?}");
            let Message::Promised { promised, .. } = ask(own.map_or(0, |own| own.number) + 1)?
            else {
                return Err("a voter is free to promise a higher round".into());
            };
            for vote in said.votes.get(&at).into_iter().flatten() {
                let shown = promised.promise.latest.ok_or("a voter forgot its vote")?;
                assert!(shown >= *vote, "voter {at} shows {shown:?}, not {vote:?}");
                let is_the_same = LatestVote {
                    change: vote.change,
                    ..shown
                } == *vote;
                assert!(
                    !is_the_same || shown.change == vote.change,
                    "voter {at} changed its vote"
                );
            }
        }
    }
    let mut decided = said.decided.clone();
    let mut dice = 7;
    for _ in 0..6 {
        let at = below(&mut dice, count);
        let version = voters.nodes[at]
            .newest(&record(root))?
            .map_or(1, |newest| newest.version().0 + 1);
        let mut wire = Vec::new();
        let wish = motion("after the kill")?;
        let mut step = voters.nodes[at].decide(root, wish, RecordVersion(version))?;
        let mut from = at;
        loop {
            wire.extend(
                step.send
                    .into_iter()
                    .map(|(to, message)| (from, to, message)),
            );
            if let Some(Learned::Decided { finished, .. }) = step.outcome {
                let change = finished.motion.hash().to_string();
                decided
                    .entry(finished.version().0)
                    .or_default()
                    .insert(change);
            }
            let Some((sender, to, message)) = wire.pop() else {
                break;
            };
            from = (0..count).find(|one| id(*one) == to).ok_or("a stranger")?;
            step = voters.nodes[from].answer(id(sender), message)?;
        }
    }
    let most = decided.keys().next_back().copied().unwrap_or(0);
    let before = said.decided.keys().next_back().copied().unwrap_or(0);
    assert!(most > before, "nothing more is decided after the kill");
    for (version, changes) in &decided {
        assert_eq!(changes.len(), 1, "version {version} is decided two ways");
    }
    Ok(())
}

fn scratch() -> Outcome<tempfile::TempDir> {
    let base = std::env::var_os("MYKO_JOURNAL_SCRATCH")
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
    std::fs::create_dir_all(&base)?;
    Ok(tempfile::Builder::new()
        .prefix("strict-kill-")
        .tempdir_in(base)?)
}

fn setting(name: &str, otherwise: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(otherwise)
}

#[test]
fn a_killed_voter_never_contradicts_what_it_sent() -> Outcome {
    let (mut kills, mut votes, mut decided) = (0, 0, 0);
    let mut check = |folder: &Path, count, lines: &[String]| -> Outcome {
        let said = Said::read(lines)?;
        kills += 1;
        votes += said.votes.values().map(BTreeSet::len).sum::<usize>();
        decided += said.decided.len();
        hold_to_it(folder, count, &said)
    };
    for seed in 0..setting("MYKO_STRICT_KILL_SEEDS", 1) {
        for count in [1, 3] {
            let whole = scratch()?;
            let mut lines = Vec::new();
            Running::start(whole.path(), count, seed, "")?.wait_for("COMMITS", &mut lines)?;
            let commits: u64 = lines
                .last()
                .and_then(|line| line.strip_prefix("COMMITS "))
                .ok_or("no count")?
                .parse()?;
            assert!(commits > 10, "the exchange wrote little: {commits}");
            for commit in 1..=commits {
                for side in ["before", "after"] {
                    let folder = scratch()?;
                    let mut lines = Vec::new();
                    let stop = format!("{commit} {side}");
                    let child = Running::start(folder.path(), count, seed, &stop)?;
                    child.wait_for("STOPPED", &mut lines)?;
                    child.kill(&mut lines)?;
                    check(folder.path(), count, &lines)
                        .map_err(|error| format!("{count} voters, seed {seed}, {stop}: {error}"))?;
                }
            }
        }
    }
    let swept = setting("MYKO_STRICT_KILLS", 10);
    let mut dice = 99;
    for number in 0..swept {
        let folder = scratch()?;
        let mut lines = Vec::new();
        let child = Running::start(folder.path(), 3, 1_000 + number, "")?;
        for _ in 0..below(&mut dice, 40) {
            child.wait_for("", &mut lines)?;
        }
        std::thread::sleep(Duration::from_micros(roll(&mut dice) % 3_000));
        if lines.iter().any(|line| line.starts_with("COMMITS")) {
            continue;
        }
        child.kill(&mut lines)?;
        check(folder.path(), 3, &lines).map_err(|error| format!("random {number}: {error}"))?;
    }
    println!("kills {kills}, votes sent before {votes}, versions decided before {decided}");
    Ok(())
}
