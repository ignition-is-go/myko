//! How long a short ask that must not wait takes, while the same peer or
//! others keep the connection and the node busy.
//!
//! `votes folder [name=number]...`, where the names are those of [`Plan`].
//! With `rate`, `lag` and `loss` the two nodes are joined by such a line.

#![allow(clippy::print_stdout)]

#[path = "../tests/common/mod.rs"]
mod common;

use std::{
    path::Path,
    sync::{Arc, atomic::AtomicU64},
    time::{Duration, Instant},
};

use common::{Lag, Line, Outcome, Station, Stranger, at, hear_only, station, until};
use myko_entry::Root;
use myko_iroh::Options;
use myko_peer::{About, kind};
use myko_proof_slice::{note, relaxed};

const MOST: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Default)]
struct Plan {
    rate: u64,
    lag: u64,
    loss: u64,
    /// The bytes that wait for the line. 0 is without limit.
    queue: u64,
    /// Whether the peer that votes tells live values without end, each of
    /// 100 bytes, and how long one keeps the node's thread.
    live: u8,
    millis: u8,
    /// Megabytes in each root that the voting peer copies meanwhile.
    walk: u32,
    roots: u32,
    guests: u32,
    votes: usize,
}

impl Plan {
    fn parse(words: &[String]) -> Outcome<Self> {
        let mut plan = Self {
            millis: 1,
            roots: 1,
            votes: 100,
            ..Self::default()
        };
        for word in words {
            let (name, number) = word.split_once('=').ok_or("name=number")?;
            match name {
                "rate" => plan.rate = number.parse()?,
                "lag" => plan.lag = number.parse()?,
                "loss" => plan.loss = number.parse()?,
                "queue" => plan.queue = number.parse()?,
                "live" => plan.live = number.parse()?,
                "millis" => plan.millis = number.parse()?,
                "walk" => plan.walk = number.parse()?,
                "roots" => plan.roots = number.parse()?,
                "guests" => plan.guests = number.parse()?,
                "votes" => plan.votes = number.parse()?,
                _ => return Err(format!("no such name: {name}").into()),
            }
        }
        Ok(plan)
    }

    const fn line(&self) -> Line {
        Line {
            lag: Duration::from_millis(self.lag),
            rate: self.rate,
            loss: self.loss,
            queue: self.queue,
        }
    }
}

fn spread(mut all: Vec<Duration>, failed: usize) -> String {
    all.sort_unstable();
    let middle = all.len().checked_div(2).and_then(|middle| all.get(middle));
    format!(
        "{} answered, {failed} not, median {:?}, worst {:?}",
        all.len(),
        middle.copied().unwrap_or_default(),
        all.last().copied().unwrap_or_default()
    )
}

/// Asks `count` votes, one after another.
async fn votes(from: &Station, to: &Station, count: usize) -> Outcome<String> {
    let (mut took, mut failed) = (Vec::new(), 0_usize);
    let began = Instant::now();
    while took.len().saturating_add(failed) < count && began.elapsed() < MOST {
        let asked = Instant::now();
        match from.handle.ask(to.key(), kind::VOTE, vec![1; 100]).await? {
            Some(_) => took.push(asked.elapsed()),
            None => failed = failed.saturating_add(1),
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(spread(took, failed))
}

async fn join(one: &Station, other: &Station, line: Option<Line>) -> Outcome<Option<Lag>> {
    one.handle.name(other.key(), About::Everything).await?;
    let port = one.address()?.ip_addrs().next().ok_or("no address")?.port();
    let proxy = match line {
        Some(line) => {
            let proxy = Lag::over(port, line).await?;
            hear_only(other.router.endpoint(), &[proxy.port])?;
            Some(proxy)
        }
        None => None,
    };
    let to = at(0, proxy.as_ref().map_or(port, |proxy| proxy.port));
    other.handle.dial(one.key(), to, About::Everything).await?;
    until("a vote is answered", MOST, || async {
        let answer = other.handle.ask(one.key(), kind::VOTE, vec![1]).await?;
        Ok(answer.is_some())
    })
    .await?;
    Ok(proxy)
}

/// Roots with so many megabytes in each, in entries of 100 kB.
async fn fill(one: &Station, owner: Root, plan: &Plan) -> Outcome<Vec<Root>> {
    let Root::Principal(owner) = owner else {
        return Err("the owner is a principal".into());
    };
    let mut roots = Vec::new();
    for _ in 0..plan.roots {
        let (thing, _) = one
            .handle
            .with(move |node| node.found_thing(owner, note()))
            .await??;
        let root = Root::Thing(thing);
        for number in 0..plan.walk.saturating_mul(10) {
            let draft = relaxed(&format!("{number}"), "title", &vec![7; 100_000])
                .map_err(|error| error.to_string())?;
            one.handle
                .with(move |node| node.write(root, draft))
                .await??;
        }
        roots.push(root);
    }
    Ok(roots)
}

async fn run(folder: &Path, plan: Plan) -> Outcome {
    let one = station(folder, 0, 0, Options::default()).await?;
    let two = station(folder, 1, 0, Options::default()).await?;
    let three = station(folder, 2, 0, Options::default()).await?;
    let (owner, project) = one.found(3).await?;
    for other in [&two, &three] {
        other.want(&[owner, project]).await?;
    }
    let roots = if plan.walk > 0 {
        fill(&one, owner, &plan).await?
    } else {
        Vec::new()
    };
    let has_line = plan.rate > 0 || plan.lag > 0 || plan.loss > 0;
    let _line = join(&one, &two, has_line.then(|| plan.line())).await?;
    join(&one, &three, None).await?;
    println!("{plan:?}");
    println!("  quiet: {}", votes(&two, &one, 50).await?);
    let mut busy = tokio::task::JoinSet::new();
    let answered = Arc::new(AtomicU64::new(0));
    for number in 0..plan.guests {
        let (stranger, to) = (Stranger::new(number).await?, one.address()?);
        let answered = Arc::clone(&answered);
        busy.spawn(async move {
            loop {
                stranger.pester(to.clone(), 8, &answered).await.ok();
            }
        });
    }
    if plan.live > 0 {
        let (from, to, millis) = (two.handle.clone(), one.key(), plan.millis);
        busy.spawn(async move {
            loop {
                match from.tell(to, kind::LIVE, vec![millis; 100]).await {
                    Ok(true) => {}
                    Ok(false) => tokio::time::sleep(Duration::from_millis(1)).await,
                    Err(_) => return,
                }
            }
        });
    }
    two.want(&roots).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let _: myko_iroh::Load = one.handle.load();
    let (there, back, other) = tokio::try_join!(
        votes(&two, &one, plan.votes),
        votes(&one, &two, plan.votes),
        votes(&three, &one, plan.votes)
    )?;
    println!("  the busy peer asks: {there}");
    println!("  the busy peer is asked: {back}");
    println!("  another peer asks: {other}");
    let peers = two.handle.peers().await?;
    let bytes: u64 = peers.iter().map(|peer| peer.received.1).sum();
    println!(
        "  {bytes} bytes copied, longest steps {:?}",
        one.handle.load()
    );
    busy.shutdown().await;
    for station in [three, two, one] {
        station.stop().await?;
    }
    Ok(())
}

fn main() -> Outcome {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(6)
        .enable_all()
        .build()?;
    let words: Vec<String> = std::env::args().skip(1).collect();
    let (folder, words) = words.split_first().ok_or("votes folder [name=number]...")?;
    let folder = tempfile::tempdir_in(folder)?;
    runtime.block_on(run(folder.path(), Plan::parse(words)?))
}
