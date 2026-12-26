//! What strangers cost a node, and how long a peer that is named waits while
//! they come.
//!
//! `storm` runs a node on a disk journal with two peers, and starts itself
//! again as a crowd of strangers: endpoints with a key each, whose tasks
//! connect, do nothing or worse, and connect again when they are cut off.
//! Meanwhile named nodes that were never here dial it, one after another. In
//! the end the node is started again while the crowd goes on.
//!
//! `storm folder [name=number]...`, where the names are those of [`Plan`].

#![allow(clippy::print_stdout)]

#[path = "../tests/common/mod.rs"]
mod common;

use std::{
    io::{BufRead as _, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use common::{Lag, Outcome, Station, Stranger, Way, at, hear_only, station, until};
use myko_entry::Root;
use myko_iroh::Options;
use myko_peer::About;

/// The longest a named node is waited for.
const MOST: Duration = Duration::from_secs(120);

/// What strangers do, and who dials meanwhile.
#[derive(Debug, Clone, Copy)]
struct Plan {
    /// Endpoints of strangers, and how many tasks each has.
    keys: u32,
    tasks: u32,
    /// 0 is silent, 1 proves a key, 2 sends a proof that is none, and 3
    /// proves a key and asks without end.
    way: u8,
    /// How long the node's thread is kept by one such ask.
    millis: u8,
    /// How late every datagram of a named node is, each way.
    lag: u64,
    /// How many named nodes dial, one after another.
    named: u8,
    /// Places of strangers.
    places: usize,
}

impl Plan {
    fn parse(words: &[&str]) -> Outcome<Self> {
        let mut plan = Self {
            keys: 1,
            tasks: 1,
            way: 0,
            millis: 8,
            lag: 0,
            named: 20,
            places: Options::default().peer.strangers,
        };
        for word in words {
            let (name, number) = word.split_once('=').ok_or("name=number")?;
            match name {
                "keys" => plan.keys = number.parse()?,
                "tasks" => plan.tasks = number.parse()?,
                "way" => plan.way = number.parse()?,
                "millis" => plan.millis = number.parse()?,
                "lag" => plan.lag = number.parse()?,
                "named" => plan.named = number.parse()?,
                "places" => plan.places = number.parse()?,
                _ => return Err(format!("no such name: {name}").into()),
            }
        }
        Ok(plan)
    }

    fn options(&self) -> Options {
        let mut options = Options::default();
        options.peer.strangers = self.places;
        options
    }
}

fn status(name: &str) -> Outcome<u64> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let line = status.lines().find_map(|line| line.strip_prefix(name));
    let number = line.and_then(|line| line.split_whitespace().next());
    Ok(number.ok_or("no such line")?.parse()?)
}

/// How many datagrams the kernel dropped since the socket of a port had no
/// room for them.
fn dropped(port: u16) -> Outcome<u64> {
    let sockets = std::fs::read_to_string("/proc/net/udp")?;
    let end = format!(":{port:04X}");
    let of_port = |line: &&str| {
        let local = line.split_whitespace().nth(1);
        local.is_some_and(|local| local.ends_with(&end))
    };
    let line = sockets.lines().find(of_port).ok_or("no such socket")?;
    Ok(line.split_whitespace().last().ok_or("no count")?.parse()?)
}

/// The strangers. Says each second how often one of them was cut off or
/// answered.
async fn crowd(plan: Plan, port: u16) -> Outcome {
    let count = Arc::new(AtomicU64::new(0));
    let mut strangers = Vec::new();
    for number in 0..plan.keys {
        strangers.push(Stranger::new(number).await?);
    }
    println!("ready");
    for stranger in &strangers {
        for _ in 0..plan.tasks {
            let (stranger, count) = (stranger.clone(), Arc::clone(&count));
            tokio::spawn(async move {
                loop {
                    let to = at(0, port);
                    let way = match plan.way {
                        0 => Way::Silent,
                        1 => Way::Guest,
                        2 => Way::Forged,
                        _ => {
                            stranger.pester(to, plan.millis, &count).await.ok();
                            continue;
                        }
                    };
                    if stranger.come(to, way).await.is_ok() {
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    }
    let started = Instant::now();
    // It ends when nobody reads it, and after this long whatever happens.
    while started.elapsed() < Duration::from_mins(15) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        println!("{} {}", count.load(Ordering::Relaxed), status("Threads:")?);
    }
    Ok(())
}

struct Crowd(Child);

impl Drop for Crowd {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

/// Where a node dials the one under attack, over a line with lag or not.
async fn way_to(named: &Station, port: u16, lag: u64) -> Outcome<(u16, Option<Lag>)> {
    if lag == 0 {
        return Ok((port, None));
    }
    let lag = Lag::new(port, Duration::from_millis(lag)).await?;
    hear_only(named.router.endpoint(), &[lag.port])?;
    Ok((lag.port, Some(lag)))
}

async fn is_in(one: &Station, peer: &Station) -> Outcome<bool> {
    let peers = one.handle.peers().await?;
    let mut here = peers.iter().filter(|here| here.key == peer.key());
    Ok(here.any(|peer| peer.link.is_some()))
}

fn spread(all: &mut [Duration]) -> String {
    let in_turn: Vec<_> = all.iter().map(Duration::as_millis).collect();
    all.sort_unstable();
    let middle = all.len().checked_div(2).and_then(|middle| all.get(middle));
    format!(
        "median {middle:?}, worst {:?}, in ms {in_turn:?}",
        all.last()
    )
}

async fn storm(folder: &Path, plan: Plan, words: &[&str]) -> Outcome {
    let one = station(folder, 0, 0, plan.options()).await?;
    let (owner, project) = one.found(100).await?;
    let port = one.address()?.ip_addrs().next().ok_or("no address")?.port();
    let mut friends = Vec::new();
    for number in [1, 2] {
        let friend = station(folder, number, 0, Options::default()).await?;
        friend.want(&[owner, project]).await?;
        one.handle.name(friend.key(), About::Everything).await?;
        let (port, lag) = way_to(&friend, port, plan.lag).await?;
        friend
            .handle
            .dial(one.key(), at(0, port), About::Everything)
            .await?;
        until("a friend is in", MOST, || is_in(&one, &friend)).await?;
        friends.push((friend, lag));
    }
    let (quiet, handles) = (status("VmRSS:")?, status("Threads:")?);
    let mut child = Command::new(std::env::current_exe()?)
        .arg("crowd")
        .arg(port.to_string())
        .args(words)
        .stdout(Stdio::piped())
        .spawn()?;
    let output = child.stdout.take().ok_or("no output")?;
    let _crowd = Crowd(child);
    let mut lines = BufReader::new(output).lines();
    lines.next().ok_or("no crowd")??;
    let seen = Arc::new(AtomicU64::new(0));
    let threads = Arc::new(AtomicU64::new(0));
    let (counter, theirs) = (Arc::clone(&seen), Arc::clone(&threads));
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            let mut words = line.split(' ').map(|word| word.parse().unwrap_or(0));
            counter.store(words.next().unwrap_or(0), Ordering::Relaxed);
            theirs.fetch_max(words.next().unwrap_or(0), Ordering::Relaxed);
        }
    });
    tokio::time::sleep(Duration::from_secs(5)).await;
    let started = Instant::now();
    let before = seen.load(Ordering::Relaxed);
    let (mut known, mut unknown, mut writes) = (Vec::new(), Vec::new(), Vec::new());
    let mut peak = 0;
    for number in (10..).take(plan.named.into()) {
        let named = station(folder, number, 0, Options::default()).await?;
        one.handle.name(named.key(), About::Everything).await?;
        // Of every second one the node knows where it will come from.
        let is_expected = number % 2 == 1;
        if is_expected {
            let endpoint = named.address()?.id;
            one.handle.expect(named.key(), endpoint).await?;
        }
        named.want(&[owner, project]).await?;
        let (port, _lag) = way_to(&named, port, plan.lag).await?;
        let dialed = Instant::now();
        named
            .handle
            .dial(one.key(), at(0, port), About::Everything)
            .await?;
        until("a named node is in", MOST, || is_in(&one, &named)).await?;
        let took = dialed.elapsed();
        if is_expected {
            known.push(took);
        } else {
            unknown.push(took);
        }
        let written = Instant::now();
        one.write(project, "clock", &[number]).await?;
        writes.push(written.elapsed());
        peak = peak.max(status("VmRSS:")?);
        named.stop().await?;
    }
    let came = seen.load(Ordering::Relaxed).saturating_sub(before);
    println!("{plan:?}");
    println!("  known endpoint: {}", spread(&mut known));
    println!("  unknown endpoint: {}", spread(&mut unknown));
    println!("  a write here: {}", spread(&mut writes));
    println!(
        "  strangers cut off or answered: {came} in {:?}",
        started.elapsed()
    );
    println!(
        "  {quiet} kB and {handles} threads before, {peak} kB at the most; {} threads of the crowd",
        threads.load(Ordering::Relaxed)
    );
    println!("  longest steps: {:?}", one.handle.load());
    println!(
        "  dropped by the kernel before the endpoint: {}",
        dropped(port)?
    );
    let mut are_here = Vec::new();
    for (friend, _) in &friends {
        are_here.push(is_in(&one, friend).await?);
    }
    println!("  the friends are still connected: {are_here:?}");
    let one = again(folder, one, plan, &friends, project).await?;
    for (friend, _) in friends {
        friend.stop().await?;
    }
    one.stop().await
}

/// Starts the node again, and says how long its peers were gone.
async fn again(
    folder: &Path,
    one: Station,
    plan: Plan,
    friends: &[(Station, Option<Lag>)],
    project: Root,
) -> Outcome<Station> {
    let port = one.address()?.ip_addrs().next().ok_or("no address")?.port();
    let count = one.answers(project).await?.0;
    one.stop().await?;
    let stopped = Instant::now();
    let one = loop {
        match station(folder, 0, port, plan.options()).await {
            Ok(one) => break one,
            Err(error) if stopped.elapsed() > MOST => return Err(error),
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    };
    let up = Instant::now();
    for (number, (friend, _)) in friends.iter().enumerate() {
        one.handle.name(friend.key(), About::Everything).await?;
        // The node knows where the first of them comes from.
        if number == 0 {
            let endpoint = friend.address()?.id;
            one.handle.expect(friend.key(), endpoint).await?;
        }
    }
    let mut took = Vec::new();
    while took.len() < friends.len() && up.elapsed() < MOST {
        for (number, (friend, _)) in friends.iter().enumerate() {
            let is_new = !took.iter().any(|(other, _)| *other == number);
            if is_new && is_in(&one, friend).await? {
                took.push((number, up.elapsed()));
            }
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    println!(
        "  started again in {:?}, the friends (the first from a known endpoint) were back after {took:?}, longest \
         steps {:?}",
        up.duration_since(stopped),
        one.handle.load()
    );
    println!("  dropped by the kernel since: {}", dropped(port)?);
    assert_eq!(one.answers(project).await?.0, count);
    Ok(one)
}

fn main() -> Outcome {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(6)
        .enable_all()
        .build()?;
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["crowd", port, words @ ..] => runtime.block_on(crowd(Plan::parse(words)?, port.parse()?)),
        [folder, words @ ..] => {
            let folder = tempfile::tempdir_in(folder)?;
            runtime.block_on(storm(folder.path(), Plan::parse(words)?, words))
        }
        [] => Err("storm folder [name=number]...".into()),
    }
}
