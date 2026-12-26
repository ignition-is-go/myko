//! Real processes, each with a journal on disk, that write while they are
//! killed, stopped, and cut from each other.
//!
//! Every datagram between two nodes passes a proxy of the parent, which
//! drops all or some of them. Each node dials each other one, so both ends
//! find each other again. The kernel gives a node only what comes from the
//! proxies, since two endpoints tell each other their addresses.
//!
//! It goes in rounds with one kind of trouble each. When the trouble is over
//! nobody writes, and it is measured how long it takes until all nodes are
//! equally far. A node looks up how far it is and works nothing out for the
//! test. Then every node must give the same answers, know of no gap and hold
//! every write that any node said was stored.
//!
//! `MYKO_SOAK_SECONDS`, `MYKO_SOAK_NODES` and `MYKO_SOAK_SEED` set how long,
//! with how many nodes and from which seed. `MYKO_SOAK_KIND` keeps to one kind
//! of trouble, by its place in [`KINDS`]. Children end when their input
//! ends and after a time limit, whatever becomes of the parent.

#![allow(clippy::panic_in_result_fn, clippy::panic)]

mod common;

use std::{
    collections::BTreeSet,
    io::{BufRead as _, BufReader, Write as _},
    net::{SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use common::{Outcome, Station, at, hear_only, keys, station};
use myko_entry::{Part, Root, Signer as _, Subject};
use myko_iroh::Options;
use myko_peer::About;

const FOLDER: &str = "MYKO_SOAK_FOLDER";
const NUMBER: &str = "MYKO_SOAK_NUMBER";
const PORT: &str = "MYKO_SOAK_PORT";
/// The ports of the proxies that a node hears.
const HEARS: &str = "MYKO_SOAK_HEARS";
const LIMIT: &str = "MYKO_SOAK_LIMIT";
/// What starts a line the parent reads, among those of the test harness.
const MARK: &str = "=> ";
/// What starts a line that says how far a node is, and since when.
const FAR: &str = "far ";

fn nanos() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    u64::try_from(since.map_or(0, |since| since.as_nanos())).unwrap_or(0)
}

/// Says each time how far the node is with a root, soon after that changed.
async fn say_how_far(node: common::Handle, root: Root) {
    let mut last = None;
    while let Ok(front) = node.known_front(root).await {
        if front.is_some() && front != last {
            last = front;
            if let Some(front) = front {
                let hash = blake3::Hash::from(front.hash);
                println!("{MARK}{FAR}{} {} {hash}", nanos(), front.whole);
            }
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// The child: one node that does what its input says.
#[test]
#[ignore = "a process of the soak"]
fn one_node() -> Outcome {
    let Some(folder) = std::env::var_os(FOLDER) else {
        return Ok(());
    };
    let limit = Duration::from_secs(setting(LIMIT, 60));
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        std::process::abort();
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let number = u8::try_from(setting(NUMBER, 0))?;
    let port = u16::try_from(setting(PORT, 0))?;
    let hears: Vec<u16> = std::env::var(HEARS)?
        .split(',')
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let one = runtime.block_on(async {
        let one = station(Path::new(&folder), number, port, Options::default()).await?;
        hear_only(one.router.endpoint(), &hears)?;
        Outcome::Ok(one)
    })?;
    println!("{MARK}up");
    for line in std::io::stdin().lines() {
        let line = line?;
        let said = runtime.block_on(obey(&one, &line))?;
        println!("{MARK}{said}");
    }
    runtime.block_on(one.stop())
}

async fn obey(one: &Station, line: &str) -> Outcome<String> {
    let mut words = line.split(' ');
    let mut word = || words.next().ok_or("a word is missing");
    match word()? {
        "found" => {
            let count = word()?.parse()?;
            let (owner, project) = one.found(count).await?;
            Ok(format!("{owner} {project}"))
        }
        "want" => {
            let roots = [Root::parse(word()?)?, Root::parse(word()?)?];
            one.want(&roots).await?;
            tokio::spawn(say_how_far(one.handle.clone(), roots[1]));
            Ok("wanted".into())
        }
        "dial" => {
            let (number, port) = (word()?.parse()?, word()?.parse()?);
            one.handle
                .dial(keys(number).public(), at(number, port), About::Everything)
                .await?;
            Ok("dialing".into())
        }
        "write" => {
            let root = Root::parse(word()?)?;
            let (id, size) = (word()?, word()?.parse()?);
            one.write(root, id, &vec![b'x'; size]).await?;
            Ok("wrote".into())
        }
        "answers" => {
            let (listed, gaps, hash) = one.answers(Root::parse(word()?)?).await?;
            Ok(format!("{listed} {gaps} {hash}"))
        }
        "missing" => {
            let root = Root::parse(word()?)?;
            let written = std::fs::read_to_string(word()?)?;
            let missing = one
                .handle
                .with(move |node| {
                    let listed: BTreeSet<_> = node
                        .list(root, &Part::All)?
                        .value
                        .into_iter()
                        .map(|(_, subject)| subject)
                        .collect();
                    let missing = written
                        .lines()
                        .filter(|id| !listed.contains(&Subject::Entity((*id).into())))
                        .count();
                    Ok::<_, myko_journal::JournalError>(missing)
                })
                .await??;
            Ok(format!("{missing}"))
        }
        "peers" => {
            let peers = one.handle.peers().await?;
            let open = peers.iter().filter(|peer| peer.link.is_some()).count();
            Ok(format!("{open}"))
        }
        other => Err(format!("no such order: {other}").into()),
    }
}

/// Passes datagrams between one dialer and the node it dials.
struct Proxy {
    port: u16,
    /// Where the node that is dialed sees it.
    back: u16,
    cut: Arc<AtomicBool>,
    loss: Arc<AtomicU8>,
    passed: Arc<AtomicU64>,
    over: Arc<AtomicBool>,
}

impl Proxy {
    fn new(target: u16) -> Outcome<Self> {
        let front = UdpSocket::bind("127.0.0.1:0")?;
        let back = UdpSocket::bind("127.0.0.1:0")?;
        back.connect(("127.0.0.1", target))?;
        let proxy = Self {
            port: front.local_addr()?.port(),
            back: back.local_addr()?.port(),
            cut: Arc::default(),
            loss: Arc::default(),
            passed: Arc::default(),
            over: Arc::default(),
        };
        let client: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
        for is_forth in [true, false] {
            let (front, back) = (front.try_clone()?, back.try_clone()?);
            let client = Arc::clone(&client);
            let (cut, loss) = (Arc::clone(&proxy.cut), Arc::clone(&proxy.loss));
            let (passed, over) = (Arc::clone(&proxy.passed), Arc::clone(&proxy.over));
            let from = if is_forth { &front } else { &back };
            from.set_read_timeout(Some(Duration::from_millis(100)))?;
            std::thread::spawn(move || {
                let mut dice = u64::from(is_forth).wrapping_add(1);
                let mut bytes = vec![0; 65536];
                let mut held: Vec<Vec<u8>> = Vec::new();
                while !over.load(Ordering::Relaxed) {
                    let got = if is_forth {
                        front.recv_from(&mut bytes).map(|(size, from)| {
                            if let Ok(mut client) = client.lock() {
                                *client = Some(from);
                            }
                            size
                        })
                    } else {
                        back.recv(&mut bytes)
                    };
                    let Some(datagram) = got.ok().and_then(|size| bytes.get(..size)) else {
                        continue;
                    };
                    dice = roll(dice);
                    let percent = u8::try_from(dice.checked_rem(100).unwrap_or(0)).unwrap_or(0);
                    if cut.load(Ordering::Relaxed) || percent < loss.load(Ordering::Relaxed) {
                        continue;
                    }
                    passed.fetch_add(1, Ordering::Relaxed);
                    // On a line that loses packets, others are overtaken and
                    // some come twice.
                    let mut go = vec![datagram.to_vec()];
                    if loss.load(Ordering::Relaxed) > 0 {
                        dice = roll(dice);
                        match dice.checked_rem(10) {
                            Some(0..3) => held.append(&mut go),
                            Some(3) => go.push(datagram.to_vec()),
                            _ => {}
                        }
                    }
                    if !go.is_empty() {
                        go.append(&mut held);
                    }
                    for datagram in go {
                        if is_forth {
                            back.send(&datagram).ok();
                        } else if let Ok(Some(to)) = client.lock().map(|client| *client) {
                            front.send_to(&datagram, to).ok();
                        }
                    }
                }
            });
        }
        Ok(proxy)
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Relaxed);
    }
}

const fn roll(from: u64) -> u64 {
    let mut mixed = from.wrapping_add(0x9e37_79b9_7f4a_7c15);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    mixed ^ (mixed >> 31)
}

/// A child and its lines. Dropping it kills it.
struct Running {
    child: Child,
    lines: mpsc::Receiver<String>,
    far: Arc<Mutex<Option<Far>>>,
}

/// How far a node is, and since when.
#[derive(Clone, PartialEq, Eq)]
struct Far {
    since: u64,
    is_whole: bool,
    hash: String,
}

impl Far {
    fn parse(line: &str) -> Option<Self> {
        let mut words = line.split(' ');
        Some(Self {
            since: words.next()?.parse().ok()?,
            is_whole: words.next()? == "true",
            hash: words.next()?.to_owned(),
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl Running {
    fn new(folder: &Path, number: usize, (port, hears): (u16, &str), limit: u64) -> Outcome<Self> {
        let errors = std::fs::File::create(folder.join(format!("node-{number}.errors")))?;
        let mut child = Command::new(std::env::current_exe()?)
            .args(["--exact", "one_node", "--ignored", "--nocapture"])
            .env(FOLDER, folder)
            .env(NUMBER, number.to_string())
            .env(PORT, port.to_string())
            .env(HEARS, hears)
            .env(LIMIT, limit.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(errors)
            .spawn()?;
        let output = child.stdout.take().ok_or("no output")?;
        let (send, lines) = mpsc::channel();
        let far = Arc::new(Mutex::new(None));
        let newest = Arc::clone(&far);
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let Some((_, text)) = line.split_once(MARK) else {
                    continue;
                };
                if let Some(text) = text.strip_prefix(FAR) {
                    if let Ok(mut newest) = newest.lock() {
                        *newest = Far::parse(text);
                    }
                } else if send.send(text.to_owned()).is_err() {
                    break;
                }
            }
        });
        let running = Self { child, lines, far };
        running.hear()?;
        Ok(running)
    }

    fn hear(&self) -> Outcome<String> {
        Ok(self.lines.recv_timeout(Duration::from_secs(60))?)
    }

    fn say(&mut self, line: &str) -> Outcome<String> {
        let input = self.child.stdin.as_mut().ok_or("no input")?;
        writeln!(input, "{line}")?;
        self.hear()
    }

    fn signal(&self, signal: &str) -> Outcome {
        Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()?;
        Ok(())
    }
}

/// What is wrong now and until when.
enum Trouble {
    Down(usize),
    Stopped(usize),
    Cut(usize),
    Loss(usize),
}

struct Soak {
    folder: PathBuf,
    ports: Vec<u16>,
    nodes: Vec<Option<Running>>,
    /// Each with who dials whom through it.
    proxies: Vec<(usize, usize, Proxy)>,
    troubles: Vec<(Instant, Trouble)>,
    roots: Option<(Root, Root)>,
    dice: u64,
    limit: u64,
    written: Vec<String>,
    counts: [u64; 5],
}

impl Soak {
    fn new(folder: PathBuf, count: usize, dice: u64, limit: u64) -> Outcome<Self> {
        let sockets = (0..count)
            .map(|_| UdpSocket::bind("127.0.0.1:0"))
            .collect::<Result<Vec<_>, _>>()?;
        let ports = sockets
            .iter()
            .map(|socket| Ok(socket.local_addr()?.port()))
            .collect::<Outcome<Vec<_>>>()?;
        drop(sockets);
        let mut proxies = Vec::new();
        for from in 0..count {
            for (to, port) in ports.iter().enumerate() {
                if from != to {
                    proxies.push((from, to, Proxy::new(*port)?));
                }
            }
        }
        let mut soak = Self {
            folder,
            ports,
            nodes: (0..count).map(|_| None).collect(),
            proxies,
            troubles: Vec::new(),
            roots: None,
            dice,
            limit,
            written: Vec::new(),
            counts: [0; 5],
        };
        soak.start(0)?;
        let roots = soak.say(0, &format!("found {count}"))?;
        let (owner, project) = roots.split_once(' ').ok_or("two roots")?;
        soak.roots = Some((Root::parse(owner)?, Root::parse(project)?));
        soak.say(0, &format!("want {owner} {project}"))?;
        for number in 1..count {
            soak.start(number)?;
        }
        Ok(soak)
    }

    fn below(&mut self, bound: usize) -> usize {
        self.dice = roll(self.dice);
        let bound = u64::try_from(bound).unwrap_or(1).max(1);
        usize::try_from(self.dice.checked_rem(bound).unwrap_or(0)).unwrap_or(0)
    }

    fn say(&mut self, number: usize, line: &str) -> Outcome<String> {
        let node = self.nodes.get_mut(number).and_then(Option::as_mut);
        node.ok_or("the node is down")?
            .say(line)
            .map_err(|error| format!("node {number}, {line}: {error}").into())
    }

    fn start(&mut self, number: usize) -> Outcome {
        let port = *self.ports.get(number).ok_or("no such node")?;
        let hears: Vec<_> = self
            .proxies
            .iter()
            .filter_map(|(from, to, proxy)| {
                if *from == number {
                    Some(proxy.port.to_string())
                } else {
                    (*to == number).then(|| proxy.back.to_string())
                }
            })
            .collect();
        let running = Running::new(&self.folder, number, (port, &hears.join(",")), self.limit)?;
        *self.nodes.get_mut(number).ok_or("no such node")? = Some(running);
        if let Some((owner, project)) = self.roots {
            self.say(number, &format!("want {owner} {project}"))?;
        }
        let dials: Vec<_> = self
            .proxies
            .iter()
            .filter(|(from, ..)| *from == number)
            .map(|(_, to, proxy)| format!("dial {to} {}", proxy.port))
            .collect();
        for dial in dials {
            self.say(number, &dial)?;
        }
        Ok(())
    }

    fn is_up(&self, number: usize) -> bool {
        self.nodes.get(number).is_some_and(Option::is_some)
            && !self
                .troubles
                .iter()
                .any(|(_, trouble)| matches!(trouble, Trouble::Stopped(at) if *at == number))
    }

    fn mend(&mut self, all: bool) -> Outcome {
        let now = Instant::now();
        let (over, left): (Vec<_>, Vec<_>) = std::mem::take(&mut self.troubles)
            .into_iter()
            .partition(|(until, _)| all || *until <= now);
        self.troubles = left;
        for (_, trouble) in over {
            match trouble {
                Trouble::Down(number) => {
                    let started = Instant::now();
                    self.start(number)?;
                    println!("node {number} was up after {:?}", started.elapsed());
                }
                Trouble::Stopped(number) => {
                    if let Some(Some(node)) = self.nodes.get(number) {
                        node.signal("-CONT")?;
                    }
                }
                Trouble::Cut(at) => {
                    if let Some((_, _, proxy)) = self.proxies.get(at) {
                        proxy.cut.store(false, Ordering::Relaxed);
                    }
                }
                Trouble::Loss(at) => {
                    if let Some((_, _, proxy)) = self.proxies.get(at) {
                        proxy.loss.store(0, Ordering::Relaxed);
                    }
                }
            }
        }
        Ok(())
    }

    /// Begins a trouble that lasts until a moment.
    fn trouble(&mut self, until: Instant, trouble: Trouble) -> Outcome {
        let what = match trouble {
            Trouble::Down(number) => {
                if let Some(node) = self.nodes.get_mut(number) {
                    // Dropping it sends SIGKILL.
                    *node = None;
                }
                1
            }
            Trouble::Stopped(number) => {
                if let Some(Some(node)) = self.nodes.get(number) {
                    node.signal("-STOP")?;
                }
                2
            }
            Trouble::Cut(at) => {
                if let Some((_, _, proxy)) = self.proxies.get(at) {
                    proxy.cut.store(true, Ordering::Relaxed);
                }
                3
            }
            Trouble::Loss(at) => {
                if let Some((_, _, proxy)) = self.proxies.get(at) {
                    proxy.loss.store(20, Ordering::Relaxed);
                }
                4
            }
        };
        self.count(what);
        self.troubles.push((until, trouble));
        Ok(())
    }

    /// Has some node that runs write something.
    fn write(&mut self) -> Outcome {
        let number = self.below(self.nodes.len());
        if !self.is_up(number) {
            return Ok(());
        }
        let (_, project) = self.roots.ok_or("no roots")?;
        let id = format!("{number}/{}", self.written.len());
        let size = 10_usize.saturating_pow(u32::try_from(self.below(4))?.saturating_add(1));
        self.say(number, &format!("write {project} {id} {size}"))?;
        self.written.push(id);
        self.count(0);
        Ok(())
    }

    fn act(&mut self) -> Outcome {
        let number = self.below(self.nodes.len());
        let millis = u64::try_from(self.below(8000))?;
        let until = Instant::now()
            .checked_add(Duration::from_millis(millis))
            .ok_or("no such time")?;
        match self.below(1000) {
            0..=9 if self.is_up(number) => self.trouble(until, Trouble::Down(number)),
            10..=13 if self.is_up(number) => self.trouble(until, Trouble::Stopped(number)),
            14..=33 => {
                let at = self.below(self.proxies.len());
                let twin = self.twin(at);
                for at in [Some(at), twin].into_iter().flatten() {
                    self.trouble(until, Trouble::Cut(at))?;
                }
                Ok(())
            }
            34..=43 => {
                let at = self.below(self.proxies.len());
                self.trouble(until, Trouble::Loss(at))
            }
            _ => self.write(),
        }
    }

    fn count(&mut self, what: usize) {
        if let Some(count) = self.counts.get_mut(what) {
            *count = count.saturating_add(1);
        }
    }

    /// The proxy between the same two nodes the other way.
    fn twin(&self, at: usize) -> Option<usize> {
        let (from, to, _) = self.proxies.get(at)?;
        self.proxies
            .iter()
            .position(|(other_from, other_to, _)| other_from == to && other_to == from)
    }

    /// How far all nodes are, when they are equally far, and since when.
    fn far(&self) -> Option<(String, u64)> {
        let mut all = Vec::new();
        for node in &self.nodes {
            all.push(node.as_ref()?.far.lock().ok()?.clone()?);
        }
        let since = all.iter().map(|far| far.since).max()?;
        let first = all.first()?;
        let are_equal = all.iter().all(|far| far.is_whole && far.hash == first.hash);
        are_equal.then(|| (first.hash.clone(), since))
    }

    /// Ends every trouble, and answers how long it takes from then on until
    /// all nodes are equally far. Fails when one lacks a write then.
    fn agree(&mut self) -> Outcome<Duration> {
        let started = (Instant::now(), nanos());
        self.mend(true)?;
        let since = loop {
            if let Some((hash, since)) = self.far() {
                // Whatever was on its way to this process is here by then.
                std::thread::sleep(Duration::from_millis(100));
                if self.far() == Some((hash, since)) {
                    break since;
                }
            }
            if started.0.elapsed() > Duration::from_secs(120) {
                return Err("the nodes do not get equally far".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        self.check()?;
        Ok(Duration::from_nanos(since.saturating_sub(started.1)))
    }

    /// Whether all nodes give the same answers and hold every write.
    fn check(&mut self) -> Outcome {
        let (_, project) = self.roots.ok_or("no roots")?;
        let all = (0..self.nodes.len())
            .map(|number| self.say(number, &format!("answers {project}")))
            .collect::<Outcome<Vec<_>>>()?;
        let first = all.first().ok_or("no nodes")?;
        let is_whole = first.split(' ').nth(1) == Some("0");
        if !is_whole || all.iter().any(|one| one != first) {
            return Err(format!("equally far, and other answers: {all:?}").into());
        }
        let list = self.folder.join("written");
        std::fs::write(&list, self.written.join("\n"))?;
        for number in 0..self.nodes.len() {
            let missing = self.say(number, &format!("missing {project} {}", list.display()))?;
            if missing != "0" {
                return Err(format!("node {number} lacks {missing} writes").into());
            }
        }
        Ok(())
    }

    /// One round with one kind of trouble. All of `act` in the last one.
    fn round(&mut self, kind: usize, longest: usize) -> Outcome<(Duration, Duration)> {
        let number = self.below(self.nodes.len());
        // Most are short, and some outlive a silent connection.
        let most = if self.below(3) == 0 { 40_000 } else { 8000 }.min(longest);
        let lasts = Duration::from_millis(u64::try_from(self.below(most))?);
        let until = Instant::now().checked_add(lasts).ok_or("no such time")?;
        let around = |soak: &Self| -> Vec<usize> {
            let proxies = soak.proxies.iter().enumerate();
            proxies
                .filter(|(_, (from, to, _))| [*from, *to].contains(&number))
                .map(|(at, _)| at)
                .collect()
        };
        match kind {
            0 => self.trouble(until, Trouble::Down(number))?,
            1 => {
                for at in around(self) {
                    self.trouble(until, Trouble::Cut(at))?;
                }
            }
            2 => self.trouble(until, Trouble::Stopped(number))?,
            3 => {
                for at in around(self) {
                    self.trouble(until, Trouble::Loss(at))?;
                }
            }
            _ => {}
        }
        while Instant::now() < until {
            if kind < 4 {
                self.write()?;
            } else {
                self.mend(false)?;
                self.act()?;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok((lasts, self.agree()?))
    }
}

const KINDS: [&str; 5] = ["kill", "cut", "freeze", "loss", "all at once"];

#[test]
fn nodes_agree_after_kills_and_cuts() -> Outcome {
    let seconds = setting("MYKO_SOAK_SECONDS", 15);
    let nodes = usize::try_from(setting("MYKO_SOAK_NODES", 3))?;
    let folder = common::scratch()?;
    let limit = seconds.saturating_add(300);
    let mut soak = Soak::new(
        folder.path().to_owned(),
        nodes,
        setting("MYKO_SOAK_SEED", 1),
        limit,
    )?;
    // A short run has a round of each kind too.
    let longest = usize::try_from(seconds.saturating_mul(200))?;
    // A node writes only under a root whose foundings it holds.
    soak.agree()?;
    let started = Instant::now();
    let mut waits: [Vec<(Duration, Duration)>; 5] = Default::default();
    let only = setting("MYKO_SOAK_KIND", u64::MAX);
    let kinds = 0..KINDS.len();
    let kinds: Vec<_> = match usize::try_from(only) {
        Ok(kind) if kinds.contains(&kind) => vec![kind],
        _ => kinds.collect(),
    };
    for kind in kinds.into_iter().cycle() {
        if started.elapsed() > Duration::from_secs(seconds) {
            break;
        }
        let (lasted, took) = soak.round(kind, longest)?;
        let name = KINDS.get(kind).ok_or("no such kind")?;
        println!("{name} of {lasted:?}: agreed after {took:?}");
        let waits = waits.get_mut(kind).ok_or("no such kind")?;
        waits.push((took, lasted));
    }
    for (kind, waits) in KINDS.iter().zip(&mut waits) {
        waits.sort_unstable();
        let middle = waits.len().checked_div(2).and_then(|at| waits.get(at));
        println!(
            "{kind}, {} rounds: agreed after {:?} (median), {:?} (worst, after a trouble of {:?})",
            waits.len(),
            middle.map(|(took, _)| took),
            waits.last().map(|(took, _)| took),
            waits.last().map(|(_, lasted)| lasted)
        );
    }
    let proxies = soak.proxies.iter();
    let passed: u64 = proxies
        .map(|(_, _, proxy)| proxy.passed.load(Ordering::Relaxed))
        .sum();
    println!(
        "{:?} with {nodes} nodes: [writes, kills, stops, cuts, losses] {:?}, {passed} datagrams",
        started.elapsed(),
        soak.counts
    );
    Ok(())
}

/// The proxies are of use only when no datagram finds a way past them.
#[test]
fn a_cut_proxy_cuts() -> Outcome {
    let folder = common::scratch()?;
    let mut soak = Soak::new(folder.path().to_owned(), 2, 1, 120)?;
    soak.agree()?;
    for (_, _, proxy) in &soak.proxies {
        proxy.cut.store(true, Ordering::Relaxed);
    }
    let (_, project) = soak.roots.ok_or("no roots")?;
    soak.say(0, &format!("write {project} hidden 10"))?;
    std::thread::sleep(Duration::from_secs(2));
    let other = soak.say(1, &format!("answers {project}"))?;
    assert!(other.starts_with("0 "), "it came past the proxy: {other}");
    // The silent connection is given up, and found again.
    let cut = Instant::now();
    while soak.say(0, "peers")? != "0" {
        assert!(cut.elapsed() < Duration::from_secs(40), "it never notices");
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("given up after {:?}", cut.elapsed());
    let other = soak.say(1, &format!("answers {project}"))?;
    assert!(other.starts_with("0 "), "it came past the proxy: {other}");
    for (_, _, proxy) in &soak.proxies {
        proxy.cut.store(false, Ordering::Relaxed);
    }
    soak.written.push("hidden".into());
    println!("found again after {:?}", soak.agree()?);
    Ok(())
}
