//! What strangers cost a node, and how long a peer that is named waits while
//! they come.
//!
//! `storm` runs a node on a disk journal with one peer, and starts itself
//! again as a crowd of strangers: endpoints with a key each, whose tasks
//! connect, do nothing or worse, and connect again when they are cut off.
//! Meanwhile named nodes that were never here dial it, one after another.
//!
//! `storm [folder] [keys] [tasks of each] [silent|guest|forged] [seconds] [places of strangers]`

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

use common::{Outcome, Stranger, Way, at, station};
use myko_iroh::Options;
use myko_peer::About;

/// The longest a named node is waited for.
const MOST: Duration = Duration::from_secs(120);

fn status(name: &str) -> Outcome<u64> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let line = status.lines().find_map(|line| line.strip_prefix(name));
    let number = line.and_then(|line| line.split_whitespace().next());
    Ok(number.ok_or("no such line")?.parse()?)
}

/// The strangers. Says how often one of them got through a handshake.
async fn crowd(keys: u32, tasks: u32, way: Way, port: u16, seconds: u64) -> Outcome {
    let count = Arc::new(AtomicU64::new(0));
    let mut strangers = Vec::new();
    for number in 0..keys {
        strangers.push(Stranger::new(number).await?);
    }
    println!("ready");
    for stranger in &strangers {
        for _ in 0..tasks {
            let (stranger, count) = (stranger.clone(), Arc::clone(&count));
            tokio::spawn(async move {
                loop {
                    if stranger.come(at(0, port), way).await.is_ok() {
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    }
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(seconds) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        println!("{}", count.load(Ordering::Relaxed));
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

async fn storm(folder: &Path, words: [&str; 4], places: Option<&str>) -> Outcome {
    let mut options = Options::default();
    if let Some(places) = places {
        options.peer.strangers = places.parse()?;
    }
    let one = station(folder, 0, 0, options).await?;
    let (owner, project) = one.found(100).await?;
    let port = one.address()?.ip_addrs().next().ok_or("no address")?.port();
    let friend = station(folder, 1, 0, Options::default()).await?;
    friend.want(&[owner, project]).await?;
    one.handle.name(friend.key(), About::Everything).await?;
    friend
        .handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (quiet, handles) = (status("VmRSS:")?, status("Threads:")?);
    let mut child = Command::new(std::env::current_exe()?)
        .arg("crowd")
        .args(words)
        .arg(port.to_string())
        .stdout(Stdio::piped())
        .spawn()?;
    let output = child.stdout.take().ok_or("no output")?;
    let _crowd = Crowd(child);
    let mut lines = BufReader::new(output).lines();
    lines.next().ok_or("no crowd")??;
    let seen = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&seen);
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            counter.store(line.parse().unwrap_or(0), Ordering::Relaxed);
        }
    });
    tokio::time::sleep(Duration::from_secs(3)).await;
    let started = Instant::now();
    let before = seen.load(Ordering::Relaxed);
    let most = Duration::from_secs(words[3].parse::<u64>()?.saturating_sub(10));
    let mut number = 10_u8;
    let mut peak = 0;
    while started.elapsed() < most && number < 250 {
        let named = station(folder, number, 0, Options::default()).await?;
        one.handle.name(named.key(), About::Everything).await?;
        // Of every second one the node knows where it will come from.
        let is_expected = number % 2 == 1;
        if is_expected {
            let endpoint = named.address()?.id;
            one.handle.expect(named.key(), endpoint).await?;
        }
        named.want(&[owner, project]).await?;
        let dialed = Instant::now();
        named
            .handle
            .dial(one.key(), one.address()?, About::Everything)
            .await?;
        let mut worst = Duration::ZERO;
        let mut got_in = false;
        while !got_in && dialed.elapsed() < MOST && started.elapsed() < most {
            let asked = Instant::now();
            let peers = one.handle.peers().await?;
            worst = worst.max(asked.elapsed());
            got_in = peers
                .iter()
                .any(|peer| peer.key == named.key() && peer.link.is_some());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let took = dialed.elapsed();
        let written = Instant::now();
        one.write(project, "clock", &[number]).await?;
        let stored = written.elapsed();
        peak = peak.max(status("VmRSS:")?);
        println!(
            "named node {number}, expected {is_expected}: got in {got_in} after {took:?}, a question took {worst:?} at \
             the most, a write {stored:?}"
        );
        number = number.saturating_add(1);
        named.stop().await?;
    }
    let came = seen.load(Ordering::Relaxed).saturating_sub(before);
    println!(
        "{came} handshakes of strangers in {:?}; {quiet} kB and {handles} threads before, \
         {peak} kB at the most, {} kB ever",
        started.elapsed(),
        status("VmHWM:")?
    );
    let peers = one.handle.peers().await?;
    let friend_is_here = peers
        .iter()
        .any(|peer| peer.key == friend.key() && peer.link.is_some());
    println!(
        "the longest steps of the node's thread: {:?}",
        one.handle.load()
    );
    println!("the friend is still connected: {friend_is_here}");
    friend.stop().await?;
    one.stop().await
}

fn main() -> Outcome {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(6)
        .enable_all()
        .build()?;
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["crowd", keys, tasks, way, seconds, port] => runtime.block_on(crowd(
            keys.parse()?,
            tasks.parse()?,
            Way::parse(way)?,
            port.parse()?,
            seconds.parse()?,
        )),
        [folder, keys, tasks, way, seconds, places @ ..] => {
            let folder = tempfile::tempdir_in(folder)?;
            let words = [*keys, *tasks, *way, *seconds];
            runtime.block_on(storm(folder.path(), words, places.first().copied()))
        }
        _ => Err("storm folder keys tasks silent|guest|forged seconds [places]".into()),
    }
}
