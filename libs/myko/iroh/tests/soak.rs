//! Real processes, each with a journal on disk, that write while they are
//! killed, stopped, and cut from each other.
//!
//! Every datagram between two nodes passes a proxy of the parent, which
//! drops all or some of them. Each node dials each other one, so both ends
//! find each other again. From time to time everything is let run, and then
//! every node must give the same answers, know of no gap and hold every
//! write that any node said was stored.
//!
//! `MYKO_SOAK_SECONDS`, `MYKO_SOAK_NODES` and `MYKO_SOAK_SEED` set how long,
//! with how many nodes and from which seed. Children end when their input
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
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use common::{Outcome, Station, at, keys, station};
use myko_entry::{Part, Root, Signer as _, Subject};
use myko_iroh::Options;
use myko_peer::About;

const FOLDER: &str = "MYKO_SOAK_FOLDER";
const NUMBER: &str = "MYKO_SOAK_NUMBER";
const PORT: &str = "MYKO_SOAK_PORT";
const LIMIT: &str = "MYKO_SOAK_LIMIT";
/// What starts a line the parent reads, among those of the test harness.
const MARK: &str = "=> ";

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
    let options = Options {
        dial_most_ms: 2000,
        ..Options::default()
    };
    let one = runtime.block_on(station(Path::new(&folder), number, port, options))?;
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
            cut: Arc::default(),
            loss: Arc::default(),
            passed: Arc::default(),
            over: Arc::default(),
        };
        let client: Arc<std::sync::Mutex<Option<SocketAddr>>> = Arc::default();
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
}

impl Drop for Running {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl Running {
    fn new(folder: &Path, number: usize, port: u16, limit: u64) -> Outcome<Self> {
        let errors = std::fs::File::create(folder.join(format!("node-{number}.errors")))?;
        let mut child = Command::new(std::env::current_exe()?)
            .args(["--exact", "one_node", "--ignored", "--nocapture"])
            .env(FOLDER, folder)
            .env(NUMBER, number.to_string())
            .env(PORT, port.to_string())
            .env(LIMIT, limit.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(errors)
            .spawn()?;
        let output = child.stdout.take().ok_or("no output")?;
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let marked = line.split_once(MARK).map(|(_, text)| text.to_owned());
                if marked.is_some_and(|text| send.send(text).is_err()) {
                    break;
                }
            }
        });
        let running = Self { child, lines };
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
        let running = Running::new(&self.folder, number, port, self.limit)?;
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
                Trouble::Down(number) => self.start(number)?,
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

    fn act(&mut self) -> Outcome {
        let count = self.nodes.len();
        let number = self.below(count);
        let millis = u64::try_from(self.below(8000))?;
        let until = Instant::now()
            .checked_add(Duration::from_millis(millis))
            .ok_or("no such time")?;
        match self.below(1000) {
            0..=9 if self.is_up(number) => {
                if let Some(node) = self.nodes.get_mut(number) {
                    // Dropping it sends SIGKILL.
                    *node = None;
                }
                self.troubles.push((until, Trouble::Down(number)));
                self.count(1);
            }
            10..=13 if self.is_up(number) => {
                if let Some(Some(node)) = self.nodes.get(number) {
                    node.signal("-STOP")?;
                }
                // Longer than a silent connection lives, at times.
                let more = Duration::from_secs(u64::try_from(self.below(20))?);
                let until = until.checked_add(more).ok_or("no such time")?;
                self.troubles.push((until, Trouble::Stopped(number)));
                self.count(2);
            }
            14..=33 => {
                let at = self.below(self.proxies.len());
                let twin = self.twin(at);
                for at in [Some(at), twin].into_iter().flatten() {
                    if let Some((_, _, proxy)) = self.proxies.get(at) {
                        proxy.cut.store(true, Ordering::Relaxed);
                        self.troubles.push((until, Trouble::Cut(at)));
                    }
                }
                self.count(3);
            }
            34..=43 => {
                let at = self.below(self.proxies.len());
                if let Some((_, _, proxy)) = self.proxies.get(at) {
                    proxy.loss.store(20, Ordering::Relaxed);
                    self.troubles.push((until, Trouble::Loss(at)));
                }
                self.count(4);
            }
            _ if self.is_up(number) => {
                let (_, project) = self.roots.ok_or("no roots")?;
                let id = format!("{number}/{}", self.written.len());
                let size = 10_usize.saturating_pow(u32::try_from(self.below(4))?.saturating_add(1));
                self.say(number, &format!("write {project} {id} {size}"))?;
                self.written.push(id);
                self.count(0);
            }
            _ => {}
        }
        Ok(())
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

    /// Lets everything run, and waits until all nodes agree.
    fn agree(&mut self) -> Outcome<Duration> {
        self.mend(true)?;
        let started = Instant::now();
        let (_, project) = self.roots.ok_or("no roots")?;
        let list = self.folder.join("written");
        std::fs::write(&list, self.written.join("\n"))?;
        loop {
            let all = (0..self.nodes.len())
                .map(|number| self.say(number, &format!("answers {project}")))
                .collect::<Outcome<Vec<_>>>()?;
            let first = all.first().ok_or("no nodes")?;
            let is_whole = first.split(' ').nth(1) == Some("0");
            if is_whole && all.iter().all(|one| one == first) {
                let took = started.elapsed();
                for number in 0..self.nodes.len() {
                    let missing =
                        self.say(number, &format!("missing {project} {}", list.display()))?;
                    if missing != "0" {
                        return Err(format!("node {number} lacks {missing} writes").into());
                    }
                }
                return Ok(took);
            }
            if started.elapsed() > Duration::from_secs(120) {
                return Err(format!("the nodes do not agree: {all:?}").into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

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
    // A node writes only under a root whose foundings it holds.
    soak.agree()?;
    let started = Instant::now();
    let mut checked = Instant::now();
    let mut waits = Vec::new();
    while started.elapsed() < Duration::from_secs(seconds) {
        soak.mend(false)?;
        soak.act()?;
        std::thread::sleep(Duration::from_millis(10));
        if checked.elapsed() > Duration::from_secs(45) {
            waits.push(soak.agree()?);
            checked = Instant::now();
            let [writes, kills, stops, cuts, losses] = soak.counts;
            println!(
                "{:?}: {writes} writes, {kills} kills, {stops} stops, {cuts} cuts, \
                 {losses} losses, agreed after {:?}",
                started.elapsed(),
                waits.last()
            );
        }
    }
    waits.push(soak.agree()?);
    waits.sort_unstable();
    let passed: u64 = soak
        .proxies
        .iter()
        .map(|(_, _, proxy)| proxy.passed.load(Ordering::Relaxed))
        .sum();
    println!(
        "{:?} with {nodes} nodes: [writes, kills, stops, cuts, losses] {:?}, {passed} datagrams \
         through the proxies, agreed {} times after {waits:?}",
        started.elapsed(),
        soak.counts,
        waits.len()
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
