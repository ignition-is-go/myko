//! Voters on disk, killed with SIGKILL before and after every commit.
//!
//! A child process runs the nodes of one owner, each on its own journal
//! file, through a random exchange. Rival proposers decide versions of a
//! record and change the list, so that voters state their receipts and one
//! node comes and goes as a voter. It prints every
//! message a node hands out, once the node handed it out. The parent runs it
//! again and again, and kills it at each commit in turn: when the node is
//! about to write, and when the write is done and nothing was sent yet. In
//! further runs it kills at a random moment, most of them inside a commit.
//!
//! The parent then opens the files. No voter may contradict what it sent: its
//! file still holds every round it promised, its last vote, its statement and
//! every decision that it told. The voters then go on until one more version
//! is decided. No voter promises or votes twice in one round, before and after
//! the kill together, and no place is decided two ways.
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
    ChainId, Decision, DecisionId, Delivery, EntryId, Finished, FoundPrincipal, Keeps, KeptVote,
    Keypair, Member, Message, Motion, NodeId, NodeList, OwnRound, PrincipalId, RecordId,
    RecordVersion, Root, Round, Sequence, Starts, ThingId, WallTime,
};
use myko_journal::{Journal, JournalError, Note, Record};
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

    fn commit_noted(&mut self, batch: Vec<Record>, notes: Vec<Note>) -> Result<(), JournalError> {
        self.commits.set(self.commits.get().map(|count| count + 1));
        self.reach("before");
        self.inner.commit_noted(batch, notes)?;
        self.reach("after");
        Ok(())
    }

    fn note(&self, name: &[u8]) -> Result<Option<Vec<u8>>, JournalError> {
        self.inner.note(name)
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
    /// Opens `count` voters, and one node that is on no list yet.
    fn open(folder: &Path, count: usize, stop: &str) -> Outcome<Self> {
        let commits = Rc::new(Cell::new(None));
        let nodes = (0..=count)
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

    fn list(&self, on: impl IntoIterator<Item = usize>) -> Outcome<NodeList> {
        use myko_entry::Signer as _;
        let members = on
            .into_iter()
            .map(|voter| Member {
                node: id(voter),
                key: key(voter).public(),
                roles: EVERY_ROLE,
                admission: self.nodes[voter].admission(),
            })
            .collect();
        Ok(NodeList::new(members)?)
    }

    /// One node asks for a version, for another list, or only to finish.
    /// `None` when it does not vote.
    fn ask(&mut self, at: usize, root: Root, value: &str, dice: &mut u64) -> Outcome<Option<Step>> {
        let owner = self.nodes[at].owner_of(&root)?.ok_or("the owner")?;
        let last = self.nodes.len() - 1;
        let asked = match below(dice, 8) {
            0 => {
                let from = below(dice, 2);
                let nodes = self.list(from..=last)?;
                self.nodes[at].change_list(owner, nodes)
            }
            1 => {
                let nodes = self.list(0..last)?;
                self.nodes[at].change_list(owner, nodes)
            }
            2 => self.nodes[at].finish(owner),
            _ => {
                let version = self.nodes[at].last_change(&record(root))?.version.0 + 1;
                self.nodes[at].decide(root, motion(value)?, RecordVersion(version))
            }
        };
        match asked {
            Ok(step) => Ok(Some(step)),
            // The founder of the thing left the list, and the entry that names
            // the thing in that change did not come here yet.
            Err(myko_node::WriteError::NotAVoter | myko_node::WriteError::Level(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn found(&mut self) -> Outcome<Root> {
        let nodes = self.list(0..self.nodes.len() - 1)?;
        let (owner, first) = self.nodes[0].found_principal(FoundPrincipal { nodes })?;
        let (thing, second) = self.nodes[0].found_thing(owner, note())?;
        for node in self.nodes.iter_mut().skip(1) {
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
        let (at, step) = if wire.is_empty() || below(&mut dice, 5) == 0 {
            let at = below(&mut dice, count + 1);
            let value = format!("{at} at {step}");
            let Some(step) = voters.ask(at, root, &value, &mut dice)? else {
                continue;
            };
            (at, step)
        } else {
            let next = below(&mut dice, wire.len());
            let (from, to, message) = wire.swap_remove(next);
            let at = (0..=count).find(|at| id(*at) == to).ok_or("a stranger")?;
            (at, voters.nodes[at].answer(id(from), message)?)
        };
        for (to, message) in step.send {
            tell(&format!("SENT {at} {}", hex(&message.encode())));
            wire.push((at, to, message));
        }
        for outcome in step.outcomes {
            let Learned::Decided { finished, entries } = outcome else {
                continue;
            };
            tell(&format!("DECIDED {at} {}", hex(&finished.encode())));
            for (other, node) in voters.nodes.iter_mut().enumerate() {
                for entry in &entries {
                    if other != at && below(&mut dice, 2) == 0 {
                        node.receive(&Delivery::Full(entry.clone()).encode())?;
                    }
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

type Place = (DecisionId, Round);

/// What the nodes said, before the kill and after it.
#[derive(Default)]
struct Said {
    root: Option<Root>,
    /// The rounds that each promised another node, by the list.
    promised: BTreeSet<(usize, Place)>,
    /// What each voted for, by the list, the round, and the decision below.
    votes: BTreeMap<(usize, Place, DecisionId), DecisionId>,
    proposed: BTreeMap<DecisionId, Decision>,
    /// The decisions that each stated its receipts above.
    stated: BTreeSet<(usize, DecisionId)>,
    /// Every finished decision that each told.
    told: BTreeSet<(usize, DecisionId)>,
    /// What is finished, by the decision below.
    decided: BTreeMap<DecisionId, DecisionId>,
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
                ["DECIDED", at, bytes] => {
                    said.finished(at.parse()?, &Finished::decode(&unhex(bytes)?)?);
                }
                _ => {}
            }
        }
        Ok(said)
    }

    fn finished(&mut self, by: usize, finished: &Finished) {
        let decision = finished.decision.id();
        self.told.insert((by, decision));
        let below = finished.decision.below();
        let first = *self.decided.entry(below).or_insert(decision);
        assert_eq!(first, decision, "a place is decided two ways");
    }

    fn votes(&mut self, by: usize, place: Place, decision: DecisionId) {
        let below = self.proposed[&decision].below();
        let first = *self.votes.entry((by, place, below)).or_insert(decision);
        assert_eq!(first, decision, "{by} voted twice in one round");
    }

    fn sent(&mut self, by: usize, message: &Message) {
        match message {
            Message::Promised { term, .. } => {
                let is_new = self.promised.insert((by, (term.list, term.round)));
                assert!(is_new, "{by} promised one round twice");
            }
            Message::Propose(proposal) => {
                let term = proposal.term;
                let decision = proposal.decision.id();
                self.proposed.insert(decision, proposal.decision.clone());
                self.votes(by, (term.list, term.round), decision);
            }
            Message::Voted { term, decision, .. } => {
                self.votes(by, (term.list, term.round), *decision);
            }
            Message::Stated { finished, said, .. } if said.receipts.is_some() => {
                self.stated.insert((by, *finished));
            }
            Message::Decisions { above, .. } => {
                for finished in above {
                    self.finished(by, finished);
                }
            }
            _ => {}
        }
    }

    /// Holds the file of `by` to all that it said.
    fn is_held_by(&self, by: usize, node: &Voter, owner: PrincipalId) -> Outcome {
        let journal = node.journal();
        let kept = |keeps: Keeps| journal.note(&keeps.name(owner));
        let mut line = vec![DecisionId::founding(&owner)];
        while let Some(note) = journal.note(&Finished::name(owner, u64::try_from(line.len())?))? {
            line.push(Finished::decode(&note)?.decision.id());
        }
        let is_past = |below: &DecisionId| {
            let place = line.iter().position(|one| one == below);
            place.is_some_and(|place| place + 1 < line.len())
        };
        for (_, decision) in self.told.iter().filter(|(at, _)| *at == by) {
            assert!(line.contains(decision), "{by} forgot what it told");
        }
        let list = node.newest_decision(owner)?.1;
        let round = kept(Keeps::Round)?
            .map(|note| OwnRound::decode(&note))
            .transpose()?;
        let promised = self.promised.iter().filter(|(at, _)| *at == by);
        let voted = self.votes.keys().filter(|(at, ..)| *at == by);
        let rounds = promised.map(|(_, place)| place);
        for (of, number) in rounds.chain(voted.map(|(_, place, _)| place)) {
            let holds = round.is_some_and(|own| own.list == *of && own.round >= *number);
            assert!(holds || *of != list, "{by} forgot round {number:?}");
        }
        let vote = kept(Keeps::Vote)?
            .map(|note| KeptVote::decode(&note))
            .transpose()?;
        for ((_, (_, number), below), decision) in
            self.votes.iter().filter(|((at, ..), _)| *at == by)
        {
            let holds = vote.as_ref().is_some_and(|vote| {
                vote.decision.below() == *below
                    && (vote.round > *number
                        || vote.round == *number && vote.decision.id() == *decision)
            });
            assert!(holds || is_past(below), "{by} forgot its vote");
        }
        let statement = kept(Keeps::Statement)?
            .map(|note| DecisionId::decode(&note))
            .transpose()?;
        for (_, above) in self.stated.iter().filter(|(at, _)| *at == by) {
            assert!(
                statement == Some(*above) || is_past(above),
                "{by} forgot that it stated its receipts"
            );
        }
        Ok(())
    }
}

/// Opens the files the child left, and holds each voter to what it said.
fn hold_to_it(folder: &Path, count: usize, said: &mut Said) -> Outcome {
    let mut voters = Voters::open(folder, count, "")?;
    let Some(root) = said.root else {
        return Ok(());
    };
    let owner = voters.nodes[0].owner_of(&root)?.ok_or("the owner")?;
    for (at, node) in voters.nodes.iter().enumerate() {
        said.is_held_by(at, node, owner)?;
    }
    let mut dice = 7;
    let mut wire = Vec::new();
    for (at, node) in voters.nodes.iter_mut().enumerate() {
        let step = node.catch_up(owner)?;
        wire.extend(step.send.into_iter().map(|(to, one)| (at, to, one)));
    }
    let before = said.decided.len();
    for number in 0..40 {
        let mut hops = 0;
        while let Some((from, to, message)) = wire.pop() {
            hops += 1;
            assert!(hops < 10_000, "the nodes never stop");
            let at = (0..=count).find(|one| id(*one) == to).ok_or("a stranger")?;
            let step = voters.nodes[at].answer(id(from), message)?;
            wire.extend(voters.says(said, at, step));
        }
        if number > 5 && said.decided.len() > before {
            return Ok(());
        }
        let at = below(&mut dice, count + 1);
        if let Some(step) = voters.ask(at, root, &format!("after {number}"), &mut dice)? {
            wire.extend(voters.says(said, at, step));
        }
    }
    Err("nothing more is decided after the kill".into())
}

impl Voters {
    fn says(&self, said: &mut Said, at: usize, step: Step) -> Vec<(usize, NodeId, Message)> {
        for outcome in &step.outcomes {
            if let Learned::Decided { finished, .. } = outcome {
                said.finished(at, finished);
            }
        }
        assert!(self.nodes[at].forgotten().is_none(), "{at} forgot a vote");
        let send = step.send.into_iter();
        send.map(|(to, message)| {
            said.sent(at, &message);
            (at, to, message)
        })
        .collect()
    }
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
    let (mut kills, mut votes, mut statements, mut decided) = (0, 0, 0, 0);
    let mut check = |folder: &Path, count, lines: &[String]| -> Outcome {
        let mut said = Said::read(lines)?;
        kills += 1;
        votes += said.votes.len();
        statements += said.stated.len();
        decided += said.decided.len();
        hold_to_it(folder, count, &mut said)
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
    println!(
        "kills {kills}, before them {votes} votes, {statements} statements of receipts, \
         {decided} decisions"
    );
    Ok(())
}
