//! How soon a write shows on other nodes, and what connections cost.
//!
//! `measure` runs a node on a disk journal, and starts itself again as a
//! crowd: a process with 1, 10 or 50 nodes in memory that dial the first.
//! The first writes values that say when they were written. The crowd says
//! how old each was when it showed.
//!
//! `cargo run --release -p myko-iroh --example measure -- [folder]`
//!
//! `MYKO_BEHIND` has it only copy so many entries to a node that has none.

#![allow(clippy::print_stdout)]

#[path = "../tests/common/mod.rs"]
mod common;

use std::{
    io::{BufRead as _, BufReader, Write as _},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use common::{Outcome, System, at, endpoint, keys, station};
use myko_entry::{Keypair, Part, Root, Signer as _, Subject};
use myko_iroh::{Options, Peering};
use myko_journal::MemoryJournal;
use myko_node::{Build, Env, Identity, Shown};
use myko_peer::{About, Event, Hub};
use myko_proof_slice::note;

fn nanos() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    u64::try_from(since.map_or(0, |since| since.as_nanos())).unwrap_or(0)
}

fn millis(nanos: u64) -> String {
    let micros = nanos.checked_div(1000).unwrap_or(0);
    let (whole, rest) = (micros.checked_div(1000), micros.checked_rem(1000));
    format!("{}.{:03} ms", whole.unwrap_or(0), rest.unwrap_or(0))
}

fn spread(mut all: Vec<u64>) -> String {
    all.sort_unstable();
    let part = |of: usize| {
        let place = all.len().saturating_mul(of).checked_div(1000).unwrap_or(0);
        let last = all.len().saturating_sub(1);
        millis(all.get(place.min(last)).copied().unwrap_or(0))
    };
    format!(
        "{} seen, median {}, 99th {}, worst {}",
        all.len(),
        part(500),
        part(990),
        part(1000)
    )
}

/// The memory this process holds, and the time it ran, from `/proc`.
fn cost() -> Outcome<(u64, u64)> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let held = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|line| line.split_whitespace().next())
        .ok_or("no VmRSS")?
        .parse()?;
    let stat = std::fs::read_to_string("/proc/self/stat")?;
    let ticks = stat
        .split(' ')
        .skip(13)
        .take(2)
        .filter_map(|ticks| ticks.parse::<u64>().ok())
        .sum();
    Ok((held, ticks))
}

type Light = Peering<MemoryJournal, Keypair>;

async fn light(number: u8, center: u16, roots: [Root; 2]) -> Outcome<Light> {
    let handle: Light = Peering::start(
        endpoint(number, 0).await?,
        Options::default(),
        move |options, run| {
            Hub::open(
                Identity::first(keys(number)),
                MemoryJournal::new(),
                Build::opaque().reading("proof-slice-notes", 9),
                Env {
                    clock: Box::new(System),
                    entropy: Box::new(System),
                },
                options,
                run,
            )
        },
    )
    .await?;
    for root in roots {
        handle
            .with(move |node| node.want(root, [Part::All]))
            .await??;
    }
    handle
        .dial(keys(0).public(), at(0, center), About::Everything)
        .await?;
    Ok(handle)
}

/// The crowd: says when all are up to date, then the age of every write of
/// the entity `clock` that showed.
async fn crowd(count: u8, center: u16, roots: [Root; 2]) -> Outcome {
    let [_, project] = roots;
    let mut nodes = Vec::new();
    for number in 1..=count {
        nodes.push(light(number, center, roots).await?);
    }
    for node in &nodes {
        while !node
            .with(move |node| node.gaps(&project, &Part::All))
            .await??
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    let watchers: Vec<_> = nodes
        .iter()
        .cloned()
        .map(|node| {
            let mut events = node.events();
            tokio::spawn(async move {
                let mut ages = Vec::new();
                let mut last = 0;
                while let Ok(event) = events.recv().await {
                    if event != Event::Changed(project) {
                        continue;
                    }
                    let subject = Subject::Entity("clock".into());
                    let shown = node
                        .with(move |node| node.shown(project, &note(), &subject, "title").value)
                        .await;
                    let now = nanos();
                    let Ok(Shown::Value(value)) = shown else {
                        continue;
                    };
                    let Ok(value) = <[u8; 8]>::try_from(value) else {
                        continue;
                    };
                    let written = u64::from_be_bytes(value);
                    if written == 0 {
                        break;
                    }
                    if written != last {
                        last = written;
                        ages.push(now.saturating_sub(written));
                    }
                }
                ages
            })
        })
        .collect();
    println!("ready");
    let mut all = Vec::new();
    for watcher in watchers {
        all.extend(watcher.await?);
    }
    println!("{}", spread(all));
    Ok(())
}

struct Crowd(Child, BufReader<std::process::ChildStdout>);

impl Drop for Crowd {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

impl Crowd {
    fn new(count: u8, center: u16, roots: [Root; 2]) -> Outcome<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .args(["crowd", &count.to_string(), &center.to_string()])
            .args(roots.map(|root| root.to_string()))
            .stdout(Stdio::piped())
            .spawn()?;
        let output = child.stdout.take().ok_or("no output")?;
        Ok(Self(child, BufReader::new(output)))
    }

    fn line(&mut self) -> Outcome<String> {
        let mut line = String::new();
        self.1.read_line(&mut line)?;
        Ok(line.trim().to_owned())
    }
}

async fn tell(one: &common::Station, project: Root, moment: u64) -> Outcome {
    one.write(project, "clock", &moment.to_be_bytes()).await
}

async fn with_peers(folder: &Path, count: u8) -> Outcome {
    let one = station(folder, 0, 0, Options::default()).await?;
    let (owner, project) = one.found(count.saturating_add(1)).await?;
    let port = one.address()?.ip_addrs().next().ok_or("no address")?.port();
    for number in 1..=count {
        one.handle
            .name(keys(number).public(), About::Everything)
            .await?;
    }
    tell(&one, project, 1).await?;
    let (before, _) = cost()?;
    let mut crowd = Crowd::new(count, port, [owner, project])?;
    crowd.line()?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (held, ticks) = cost()?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (_, idle) = cost()?;
    println!(
        "{count} peers: {before} kB before, {held} kB with them; {} ticks of 10 ms in 5 s at rest",
        idle.saturating_sub(ticks)
    );
    let mut stored = Vec::new();
    for _ in 0..1000 {
        let written = nanos();
        tell(&one, project, written).await?;
        stored.push(nanos().saturating_sub(written));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (after, busy) = cost()?;
    tell(&one, project, 0).await?;
    println!("  stored here: {}", spread(stored));
    println!("  shown there: {}", crowd.line()?);
    println!(
        "  {after} kB after 1000 writes, {} ticks of 10 ms for them",
        busy.saturating_sub(idle)
    );
    drop(crowd);
    one.stop().await
}

/// A node with many entries, and one that joins it.
async fn catch_up(folder: &Path, count: u32) -> Outcome {
    let one = station(folder, 0, 0, Options::default()).await?;
    let two = station(folder, 1, 0, Options::default()).await?;
    let (owner, project) = one.found(2).await?;
    two.want(&[owner, project]).await?;
    one.handle.name(two.key(), About::Everything).await?;
    let started = Instant::now();
    for number in 0..count {
        one.write(project, &format!("note {number}"), &[7; 100])
            .await?;
    }
    println!(
        "{count} entries written one by one in {:?}",
        started.elapsed()
    );
    let (before, _) = cost()?;
    let started = Instant::now();
    two.handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    let whole = usize::try_from(count)?;
    loop {
        let (listed, gaps) = two
            .handle
            .with(move |node| {
                let gaps = node.gaps(&project, &Part::All)?.len();
                let listed = node.list(project, &Part::All)?.value.len();
                Ok::<_, myko_journal::JournalError>((listed, gaps))
            })
            .await??;
        if listed == whole && gaps == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let took = started.elapsed();
    let (held, _) = cost()?;
    let bytes: u64 = two
        .handle
        .peers()
        .await?
        .iter()
        .map(|peer| peer.received.1)
        .sum();
    println!(
        "  copied in {took:?}, {bytes} bytes received; {before} kB held before, {held} kB after"
    );
    // Both write as fast as they can.
    let started = Instant::now();
    for number in 0..500 {
        let (mine, theirs) = (format!("one {number}"), format!("two {number}"));
        tokio::try_join!(
            one.write(project, &mine, &[7; 100]),
            two.write(project, &theirs, &[7; 100])
        )?;
    }
    let written = started.elapsed();
    let whole = whole.saturating_add(1000);
    while !common::same([&one, &two], project, whole).await? {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    println!(
        "  500 writes on each in {written:?}, the same on both after {:?}",
        started.elapsed()
    );
    two.stop().await?;
    one.stop().await
}

fn main() -> Outcome {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    if let ["crowd", count, port, owner, project] = words.as_slice() {
        let roots = [Root::parse(owner)?, Root::parse(project)?];
        return runtime.block_on(crowd(count.parse()?, port.parse()?, roots));
    }
    let folder = match words.first() {
        Some(folder) => tempfile::tempdir_in(folder)?,
        None => common::scratch()?,
    };
    if let Ok(behind) = std::env::var("MYKO_BEHIND") {
        return runtime.block_on(catch_up(folder.path(), behind.parse()?));
    }
    for count in [1, 10, 50] {
        let own = folder.path().join(count.to_string());
        std::fs::create_dir(&own)?;
        runtime.block_on(with_peers(&own, count))?;
        std::io::stdout().flush()?;
    }
    let own = folder.path().join("many");
    std::fs::create_dir(&own)?;
    runtime.block_on(catch_up(&own, 20_000))
}
