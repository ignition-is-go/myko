//! What it takes to bring a node up to date that lacks much, and what waits
//! meanwhile.
//!
//! `behind make folder entries [bytes]` writes a journal with so many entries,
//! each with a value of so many bytes. `behind run folder [name=number]...`
//! copies it to an empty node. Each node is a process of its own, and they
//! talk over a line with `lag` milliseconds each way and `rate` bytes in a
//! second. `disk=0` keeps what is copied in memory and `disk=1` on the disk.
//! `reply`, `asks`, `ahead` and `round` set the options they are named after.
//! `probes=0` asks nothing meanwhile.

#![allow(clippy::print_stdout)]

#[path = "../tests/common/mod.rs"]
mod common;

use std::{
    collections::BTreeMap,
    io::{BufRead as _, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use common::{Lag, Line, Outcome, System, at, hear_only, keys};
use iroh::protocol::Router;
use myko_entry::{
    ChainId, EntryId, FoundPrincipal, Member, Millis, NodeId, NodeList, Part, Root, Sequence,
    Signer as _, Starts,
};
use myko_iroh::{ALPN, Options, Peering};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, NoteEdit, Record};
use myko_journal_redb::RedbJournal;
use myko_node::{Build, Env, Identity, Node};
use myko_peer::{About, Event, Hub, Limit, kind};
use myko_proof_slice::{EVERY_ROLE, note, relaxed};

const ECHO: &str = "test/echo/1";
/// What starts a line that the parent reads.
const MARK: &str = "=> ";

const BUILD: fn() -> Build = || Build::opaque().reading("proof-slice-notes", 9);

fn env() -> Env {
    Env {
        clock: Box::new(System),
        entropy: Box::new(System),
    }
}

/// Commits, records and microseconds so far.
#[derive(Default)]
struct Counts([AtomicU64; 3]);

/// A journal that counts what it stores.
struct Counted(Box<dyn Journal + Send>, Arc<Counts>);

impl Journal for Counted {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.0.start()
    }

    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        let (since, records) = (Instant::now(), batch.len());
        let stored = self.0.commit_noted(batch, notes);
        let micros = u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX);
        let Counts([commits, all, took]) = &*self.1;
        commits.fetch_add(1, Ordering::Relaxed);
        all.fetch_add(u64::try_from(records).unwrap_or(0), Ordering::Relaxed);
        took.fetch_add(micros, Ordering::Relaxed);
        stored
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.0.notes()
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.0.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.0.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.0.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.0.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.0.forks()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.0.set_aside()
    }
}

fn redb(path: &Path) -> Outcome<RedbJournal> {
    Ok(RedbJournal::open(
        path,
        myko_journal_redb::Options::default(),
    )?)
}

/// Writes the journal of the node that has everything, and the names of its
/// roots beside it.
fn make(folder: &Path, count: u32, bytes: usize) -> Outcome {
    std::fs::create_dir_all(folder)?;
    let mut node = Node::open(
        Identity::first(keys(0)),
        MemoryJournal::new(),
        BUILD(),
        env(),
    )?;
    let list = (0..2)
        .map(|number| {
            let key = keys(number).public();
            Member {
                node: NodeId::of_first_key(&key),
                key,
                roles: EVERY_ROLE,
            }
        })
        .collect();
    let (owner, _) = node.found_principal(FoundPrincipal {
        nodes: NodeList::new(list)?,
        recovery: Vec::new(),
        undo_window: Millis(0),
    })?;
    let (project, _) = node.found_thing(owner, note())?;
    let (owner, project) = (Root::Principal(owner), Root::Thing(project));
    node.want(owner, [Part::All])?;
    node.want(project, [Part::All])?;
    for number in 0..count {
        let draft = relaxed(&format!("note {number}"), "title", &vec![7; bytes])
            .map_err(|error| error.to_string())?;
        node.write_seen(project, draft)?;
    }
    let from = node.close();
    let mut to = redb(&folder.join("source.redb"))?;
    to.start()?;
    let notes = from.notes()?.into_iter().map(NoteEdit::from).collect();
    to.commit_noted(Vec::new(), notes)?;
    for chain in from.chains()? {
        let top = from.top(&chain)?.ok_or("no top")?;
        let mut batch = Vec::new();
        for number in (1..=top.get()).filter_map(Sequence::new) {
            batch.extend(from.at(&chain, number)?);
            if batch.len() >= 10_000 || number == top {
                to.commit_noted(std::mem::take(&mut batch), Vec::new())?;
            }
        }
    }
    std::fs::write(folder.join("roots"), format!("{owner} {project} {count}"))?;
    Ok(())
}

type Settings = BTreeMap<String, u64>;

fn settings(words: &[String]) -> Outcome<Settings> {
    words
        .iter()
        .map(|word| {
            let (name, number) = word.split_once('=').ok_or("name=number")?;
            Ok((name.to_owned(), number.parse()?))
        })
        .collect()
}

fn of(settings: &Settings, name: &str, default: u64) -> u64 {
    settings.get(name).copied().unwrap_or(default)
}

/// The memory held now and at the most, and the seconds of each thread that
/// ran for long.
fn cost() -> Outcome<String> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let megabytes = |name: &str| -> u64 {
        let line = status.lines().find_map(|line| line.strip_prefix(name));
        let held = line.and_then(|line| line.split_whitespace().next()?.parse().ok());
        held.unwrap_or(0_u64).checked_div(1024).unwrap_or(0)
    };
    let mut ran: BTreeMap<String, u64> = BTreeMap::new();
    for task in std::fs::read_dir("/proc/self/task")? {
        let Ok(stat) = std::fs::read_to_string(task?.path().join("stat")) else {
            continue;
        };
        let (name, rest) = stat.rsplit_once(')').ok_or("no name")?;
        let name = name.split_once('(').map_or("", |(_, name)| name);
        let ticks: u64 = rest
            .split_whitespace()
            .skip(11)
            .take(2)
            .filter_map(|ticks| ticks.parse::<u64>().ok())
            .sum();
        let all = ran.entry(name.to_owned()).or_default();
        *all = all.saturating_add(ticks);
    }
    ran.retain(|_, ticks| *ticks > 10);
    Ok(format!(
        "{} MB held, {} MB at the most, 10 ms ticks {ran:?}",
        megabytes("VmRSS:"),
        megabytes("VmHWM:")
    ))
}

fn spread(mut all: Vec<Duration>) -> String {
    all.sort_unstable();
    let last = all.len().saturating_sub(1);
    let part = |of: usize| {
        let place = all.len().saturating_mul(of).checked_div(100).unwrap_or(0);
        all.get(place.min(last)).copied().unwrap_or_default()
    };
    format!(
        "{} median {:?} 99th {:?} worst {:?}",
        all.len(),
        part(50),
        part(99),
        part(100)
    )
}

type One = Peering<Counted, myko_entry::Keypair>;

/// Asks the other end something short again and again. Gives how long each
/// answer took.
fn probe(
    one: &One,
    to: myko_entry::PublicKey,
    kind: &'static str,
) -> tokio::task::JoinHandle<Vec<Duration>> {
    let one = one.clone();
    tokio::spawn(async move {
        let mut took = Vec::new();
        while !OVER.load(Ordering::Relaxed) {
            let asked = Instant::now();
            match one.ask(to, kind, vec![1; 100]).await {
                Ok(Some(_)) => took.push(asked.elapsed()),
                Ok(None) => {}
                Err(_) => break,
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        took
    })
}

static OVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn options(settings: &Settings) -> Outcome<Options> {
    let mut options = Options::default();
    for (name, option) in [
        ("reply", &mut options.peer.reply_bytes),
        ("run", &mut options.peer.run_bytes),
        ("asks", &mut options.peer.asks),
        ("ahead", &mut options.peer.ahead_bytes),
    ] {
        if let Some(value) = settings.get(name) {
            *option = usize::try_from(*value)?;
        }
    }
    options.peer.run_wait_ms = of(settings, "wait", options.peer.run_wait_ms);
    options.rest_part =
        u32::try_from(of(settings, "rest", u64::from(options.rest_part))).unwrap_or(4);
    options.round_ms = of(settings, "round", options.round_ms);
    options.window_bytes = u32::try_from(of(settings, "window", options.window_bytes.into()))?;
    Ok(options)
}

/// Waits until the node has the project, and counts the replies and entries
/// that it took.
async fn is_whole(
    one: &One,
    events: &mut myko_iroh::Events,
    project: Root,
    settings: &Settings,
) -> Outcome<(u64, usize)> {
    let (mut replies, mut taken) = (0_u64, 0_usize);
    loop {
        while let Some(event) = events.try_recv() {
            match event? {
                Event::Took { taken: these, .. } => {
                    replies = replies.saturating_add(1);
                    taken = taken.saturating_add(these.len());
                }
                Event::Closed { why, .. } => println!("  closed: {why:?}"),
                _ => {}
            }
        }
        // It costs next to nothing, so it takes nothing from the walk.
        let front = one.known_front(project).await?;
        if front.is_some_and(|front| front.whole) {
            return Ok((replies, taken));
        }
        if of(settings, "poll", 0) > 0 {
            // What it costs to ask for all that there is again and again.
            one.with(move |node| {
                drop(node.gaps(&project, &Part::All));
                drop(node.list(project, &Part::All));
            })
            .await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Prints what it cost a node since `before`.
async fn report(number: u8, one: &One, before: [u64; 3], counts: &Counts) -> Outcome {
    let bytes: Vec<_> = one
        .peers()
        .await?
        .iter()
        .map(|peer| peer.received)
        .collect();
    let after = counts.0.each_ref().map(|one| one.load(Ordering::Relaxed));
    let [commits, records, micros] = std::array::from_fn(|place| {
        let of = |all: &[u64; 3]| all.get(place).copied().unwrap_or(0);
        of(&after).saturating_sub(of(&before))
    });
    println!("  {number} at last: {}", cost()?);
    println!("  {number} got {bytes:?} frames and bytes");
    println!("  {number} stored {records} records in {commits} commits, {micros} us");
    println!("  {number} longest steps {:?}", one.load());
    Ok(())
}

/// The child: node 0 has everything and node 1 nothing.
async fn node(number: u8, folder: &Path, own: &Path, settings: &Settings) -> Outcome {
    let roots = std::fs::read_to_string(folder.join("roots"))?;
    let words: Vec<&str> = roots.split(' ').collect();
    let [owner, project, count] = words.as_slice() else {
        return Err("no roots".into());
    };
    let (owner, project) = (Root::parse(owner)?, Root::parse(project)?);
    let count: usize = count.trim().parse()?;
    let options = options(settings)?;
    let path = own.join(format!("node-{number}.redb"));
    if number == 0 {
        std::fs::copy(folder.join("source.redb"), &path)?;
    }
    let on_disk = number == 0 || of(settings, "disk", 1) == 1;
    let counts = Arc::new(Counts::default());
    let counted = Arc::clone(&counts);
    let endpoint = common::endpoint_with(number, 0, &options).await?;
    let open = move |options, run| {
        let failed = |error: common::Failure| JournalError(error.to_string());
        let journal: Box<dyn Journal + Send> = if on_disk {
            Box::new(redb(&path).map_err(failed)?)
        } else {
            Box::new(MemoryJournal::new())
        };
        let mut hub = Hub::open(
            Identity::first(keys(number)),
            Counted(journal, counted),
            BUILD(),
            env(),
            options,
            run,
        )?;
        for kind in [kind::VOTE, ECHO] {
            hub.on(
                kind,
                Limit::NONE,
                Box::new(|_, _, body: &[u8]| Ok(body.to_vec())),
            );
        }
        Ok(hub)
    };
    let one: One = Peering::start(endpoint.clone(), options, open).await?;
    let other = keys(u8::from(number == 0)).public();
    if number == 1 {
        for root in [owner, project] {
            one.with(move |node| node.want(root, [Part::All])).await??;
        }
    } else {
        one.name(other, About::Everything).await?;
    }
    let router = Router::builder(endpoint.clone())
        .accept(ALPN, one.clone())
        .spawn();
    let socket = *endpoint.bound_sockets().first().ok_or("no socket")?;
    println!("{MARK}{}", socket.port());
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    println!("  {number} at first: {}", cost()?);
    let _: myko_iroh::Load = one.load();
    let before = counts.0.each_ref().map(|one| one.load(Ordering::Relaxed));
    let mut events = one.events();
    let started = Instant::now();
    if number == 1 {
        let port = line.trim().parse()?;
        if ["lag", "rate"].iter().any(|name| of(settings, name, 0) > 0) {
            hear_only(&endpoint, &[port])?;
        }
        one.dial(other, at(0, port), About::Everything).await?;
    }
    let probes = (of(settings, "probes", 1) > 0)
        .then(|| [kind::VOTE, ECHO].map(|kind| (kind, probe(&one, other, kind))));
    if number == 1 {
        let (replies, taken) = is_whole(&one, &mut events, project, settings).await?;
        let whole = started.elapsed();
        let listed = one
            .with(move |node| node.list(project, &Part::All))
            .await??;
        println!(
            "WHOLE after {whole:?}, {} of {count} listed, {} gaps, {taken} entries in {replies} replies",
            listed.value.len(),
            listed.gaps.len()
        );
    } else {
        std::io::stdin().read_line(&mut line)?;
    }
    OVER.store(true, Ordering::Relaxed);
    report(number, &one, before, &counts).await?;
    for (kind, probe) in probes.into_iter().flatten() {
        println!("  {number} asks {kind}: {}", spread(probe.await?));
    }
    println!("{MARK}over");
    std::io::stdin().read_line(&mut line)?;
    router.shutdown().await?;
    Ok(())
}

struct Process(Child, BufReader<std::process::ChildStdout>);

impl Drop for Process {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

impl Process {
    fn new(number: u8, words: &[&str]) -> Outcome<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .args(["node", &number.to_string()])
            .args(words)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let output = child.stdout.take().ok_or("no output")?;
        Ok(Self(child, BufReader::new(output)))
    }

    fn say(&self, line: &str) -> Outcome {
        use std::io::Write as _;
        let mut input = self.0.stdin.as_ref().ok_or("no input")?;
        Ok(writeln!(input, "{line}")?)
    }

    /// Prints what it says up to the next line for the parent.
    fn hear(&mut self) -> Outcome<String> {
        loop {
            let mut line = String::new();
            if self.1.read_line(&mut line)? == 0 {
                return Err("a node ended".into());
            }
            match line.strip_prefix(MARK) {
                Some(line) => return Ok(line.trim().to_owned()),
                None => print!("{line}"),
            }
        }
    }
}

fn run(folder: &Path, words: &[String]) -> Outcome {
    let settings = settings(words)?;
    let own = tempfile::tempdir_in(folder)?;
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let (from, to) = (text(folder), text(own.path()));
    let mut all = vec![from.as_str(), to.as_str()];
    all.extend(words.iter().map(String::as_str));
    let runtime = tokio::runtime::Runtime::new()?;
    let mut nodes = [Process::new(0, &all)?, Process::new(1, &all)?];
    let [one, two] = &mut nodes;
    let mut port: u16 = one.hear()?.parse()?;
    two.hear()?;
    let line = Line {
        lag: Duration::from_millis(of(&settings, "lag", 0)),
        rate: of(&settings, "rate", 0),
        queue: of(&settings, "queue", 0),
        loss: 0,
    };
    let proxy = if line.rate > 0 || !line.lag.is_zero() {
        Some(runtime.block_on(Lag::over(port, line))?)
    } else {
        None
    };
    port = proxy.as_ref().map_or(port, |proxy| proxy.port);
    println!("{words:?}, nodes {} and {}", one.0.id(), two.0.id());
    one.say("")?;
    two.say(&port.to_string())?;
    two.hear()?;
    one.say("")?;
    one.hear()?;
    two.say("")?;
    one.say("")?;
    Ok(())
}

fn main() -> Outcome {
    let words: Vec<String> = std::env::args().skip(1).collect();
    match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["make", folder, count] => make(Path::new(folder), count.parse()?, 100),
        ["make", folder, count, bytes] => make(Path::new(folder), count.parse()?, bytes.parse()?),
        ["run", folder, ..] => run(Path::new(folder), words.get(2..).unwrap_or_default()),
        ["node", number, folder, own, ..] => tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()?
            .block_on(node(
                number.parse()?,
                Path::new(folder),
                Path::new(own),
                &settings(words.get(4..).unwrap_or_default())?,
            )),
        _ => {
            Err("behind make folder entries [bytes], or behind run folder [name=number]...".into())
        }
    }
}
