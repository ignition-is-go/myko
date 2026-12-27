//! Walks over a line that is slow, far and lossy, while either end is killed
//! at any time. What is copied so is what a copy without any of that holds.
//!
//! `MYKO_WALK_KILLS`, `MYKO_WALK_ENTRIES` and `MYKO_WALK_SEED` set how often,
//! how much and from which seed. Children end when their input ends and after
//! a time limit, whatever becomes of the parent.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::{
    collections::BTreeMap,
    io::{BufRead as _, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use common::{
    Lag, Line, Outcome, at, hear_only, keys, port_of_its_own, same, scratch, station, until,
};
use myko_entry::{EntryId, Root, Sequence, Signer as _};
use myko_iroh::Options;
use myko_journal::{Journal, Shelf};
use myko_journal_redb::RedbJournal;
use myko_peer::About;

const FOLDER: &str = "MYKO_WALK_FOLDER";
const NUMBER: &str = "MYKO_WALK_NUMBER";
const PORT: &str = "MYKO_WALK_PORT";
const PROXY: &str = "MYKO_WALK_PROXY";
const PROJECT: &str = "MYKO_WALK_PROJECT";
const LIMIT: u64 = 1200;
/// What starts a line the parent reads, among those of the test harness.
const MARK: &str = "=> ";

fn setting(name: &str, default: u64) -> u64 {
    let value = std::env::var(name).ok();
    value
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// The child: one of the two nodes. Says how many entities it lists, and `-1`
/// once it knows of no gap in as many as there are.
#[test]
#[ignore = "a process of the walks"]
fn one_node() -> Outcome {
    let Some(folder) = std::env::var_os(FOLDER) else {
        return Ok(());
    };
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(LIMIT));
        std::process::abort();
    });
    // The input ends with the parent.
    std::thread::spawn(|| {
        std::io::stdin().lines().for_each(drop);
        std::process::abort();
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let number = u8::try_from(setting(NUMBER, 0))?;
    let port = u16::try_from(setting(PORT, 0))?;
    let proxy = u16::try_from(setting(PROXY, 0))?;
    let project = Root::parse(&std::env::var(PROJECT)?)?;
    runtime.block_on(async {
        // A line this slow needs half a minute for a reply of the usual size,
        // and one that is cut brings nothing. These take a second or two.
        let mut options = Options::default();
        options.peer.reply_bytes = usize::try_from(setting("MYKO_WALK_REPLY", 8 * 1024))?;
        let one = station(Path::new(&folder), number, port, options).await?;
        let other = keys(1 - number).public();
        if number == 0 {
            one.handle.name(other, About::Everything).await?;
        } else {
            hear_only(one.router.endpoint(), &[proxy])?;
            one.handle
                .dial(other, at(0, proxy), About::Everything)
                .await?;
        }
        loop {
            let (listed, gaps, _) = one.answers(project).await?;
            println!("{MARK}{listed} {gaps}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
}

struct Process(Child, std::sync::mpsc::Receiver<String>);

impl Drop for Process {
    fn drop(&mut self) {
        // SIGKILL: it has no say in it.
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

impl Process {
    fn new(folder: &Path, number: usize, ports: [u16; 2], project: Root) -> Outcome<Self> {
        let [port, proxy] = ports;
        let mut child = Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", "one_node", "--nocapture"])
            .env(FOLDER, folder)
            .env(NUMBER, number.to_string())
            .env(PORT, if number == 0 { port } else { 0 }.to_string())
            .env(PROXY, proxy.to_string())
            .env(PROJECT, project.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let output = child.stdout.take().ok_or("no output")?;
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if let Some(line) = line.strip_prefix(MARK) {
                    sender.send(line.to_owned()).ok();
                }
            }
        });
        Ok(Self(child, lines))
    }
}

type Entries = BTreeMap<EntryId, (Vec<u8>, Shelf)>;

/// Every entry of a journal, and how many of its chains fork.
fn entries(folder: &Path, number: u8) -> Outcome<(Entries, usize)> {
    let path = folder.join(format!("node-{number}.redb"));
    let mut journal = RedbJournal::open(&path, myko_journal_redb::Options::default())?;
    journal.start()?;
    let mut all = Entries::new();
    let mut add = |records: Vec<myko_journal::Record>| {
        for record in records {
            let (id, bytes) = (record.header().id(), record.durable().stored_bytes());
            all.insert(id, (bytes, record.shelf));
        }
    };
    for chain in journal.chains()? {
        let top = journal.top(&chain)?.ok_or("no top")?;
        for number in (1..=top.get()).filter_map(Sequence::new) {
            add(journal.at(&chain, number)?);
        }
    }
    add(journal.set_aside()?);
    let forks = journal.forks()?.len();
    Ok((all, forks))
}

/// How many entries the second node has, read from a copy of its journal.
fn copied_so_far(folder: &Path) -> Outcome<usize> {
    let file = |number: u8| folder.join(format!("node-{number}.redb"));
    std::fs::copy(file(1), file(9))?;
    Ok(entries(folder, 9)?.0.len())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_walk_that_is_cut_at_any_time_copies_the_same() -> Outcome {
    let folder = scratch()?;
    let count = usize::try_from(setting("MYKO_WALK_ENTRIES", 60))?;
    let kills = setting("MYKO_WALK_KILLS", 4);
    let mut dice = setting("MYKO_WALK_SEED", 1);
    let mut roll = |of: u64| {
        dice = dice
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (dice >> 33) % of
    };
    // Two holds the wants, and nothing yet of what it wants. The third copies
    // it all at once.
    let port = port_of_its_own()?;
    let one = station(folder.path(), 0, port, Options::default()).await?;
    let (owner, project) = one.found(3).await?;
    for number in 0..count {
        let value = vec![u8::try_from(number % 251)?; 100 + number * 37 % 900];
        one.write(project, &format!("note {number}"), &value)
            .await?;
    }
    let two = station(folder.path(), 1, 0, Options::default()).await?;
    two.want(&[owner, project]).await?;
    two.stop().await?;
    let third = station(folder.path(), 2, 0, Options::default()).await?;
    third.want(&[owner, project]).await?;
    one.handle.name(third.key(), About::Everything).await?;
    third
        .handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    until("the uncut copy", Duration::from_secs(60), async || {
        same([&one, &third], project, count).await
    })
    .await?;
    third.stop().await?;
    one.stop().await?;

    let line = Line {
        rate: 100_000,
        loss: 10,
        lag: Duration::from_millis(300),
        queue: 64 * 1024,
    };
    let proxy = Lag::over(port, line).await?;
    let start = |number| Process::new(folder.path(), number, [port, proxy.port], project);
    let mut nodes = [start(0)?, start(1)?];
    let since = Instant::now();
    let mut held = Vec::new();
    // What the journal of the second had at each of its kills.
    let mut copied = Vec::new();
    let mut left = kills;
    let mut next = Duration::from_millis(roll(12_000));
    loop {
        tokio::time::sleep(Duration::from_millis(20)).await;
        for (number, node) in nodes.iter_mut().enumerate() {
            if let Some(status) = node.0.try_wait()? {
                return Err(format!("node {number} ended: {status}").into());
            }
        }
        let last = nodes[1].1.try_iter().last();
        if last == Some(format!("{count} 0")) {
            break;
        }
        if let Some((listed, _)) = last.as_deref().and_then(|last| last.split_once(' ')) {
            held.push(listed.parse::<usize>()?);
        }
        if left > 0 && since.elapsed() >= next {
            let which = usize::try_from(roll(2))?;
            let node = nodes.get_mut(which).ok_or("no such node")?;
            node.0.kill()?;
            node.0.wait()?;
            if which == 1 {
                copied.push(copied_so_far(folder.path())?);
            }
            *node = start(which)?;
            left -= 1;
            println!(
                "{:?}: killed {which}, the second had {copied:?}",
                since.elapsed()
            );
            next = since.elapsed() + Duration::from_millis(roll(12_000));
        }
        if since.elapsed() > Duration::from_secs(LIMIT - 60) {
            return Err(format!("not within {:?}: {held:?}", since.elapsed()).into());
        }
    }
    println!(
        "whole after {:?} and {} kills",
        since.elapsed(),
        kills - left
    );
    // What it once held it holds after every kill.
    assert!(held.is_sorted(), "{held:?}");
    assert!(copied.is_sorted(), "{copied:?}");
    drop(nodes);
    let [source, cut, uncut] = [0, 1, 2].map(|number| entries(folder.path(), number));
    let (source, cut, uncut) = (source?, cut?, uncut?);
    assert!(source.0.len() > count, "{}", source.0.len());
    let halfway = copied.iter().filter(|had| (11..count).contains(had));
    assert!(kills < 10 || halfway.count() >= 2, "{copied:?}");
    assert!(cut == uncut, "{} and {}", cut.0.len(), uncut.0.len());
    assert!(cut == source, "{} and {}", cut.0.len(), source.0.len());
    Ok(())
}
