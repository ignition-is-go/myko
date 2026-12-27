//! What peers get of the thread while its rounds are long, and what the
//! program's own work gets while peers ask for much.
//!
//! With `MYKO_LONG_ROUNDS=5,20,50,200` the first test says how long an ask of 60 MiB
//! takes beside rounds of so many milliseconds, run by hand in release.

#![allow(clippy::panic_in_result_fn, clippy::print_stdout)]

mod common;

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use common::{Outcome, STORE, Station, scratch, slow_disk, station, until};
use myko_entry::{Ask, Part, Root, Subject};
use myko_iroh::Options;
use myko_peer::{About, kind};
use myko_proof_slice::{note, relaxed};

const MOST: Duration = Duration::from_secs(120);

/// An ask for `len` bytes of notes that nobody has.
fn long_ask(root: Root, len: usize) -> Vec<u8> {
    let one = |at: usize| Part::subject(&note(), &Subject::Entity(format!("other {at:07}").into()));
    let each = Part::size_all(&[one(1)]).max(1);
    Ask::Entries {
        root,
        bare: false,
        after: None,
        until: None,
        tips: Vec::new(),
        parts: (0..len.checked_div(each).unwrap_or(0)).map(one).collect(),
    }
    .encode()
}

/// A node with some notes.
async fn source(folder: &Path, options: Options) -> Outcome<(Station, Root)> {
    let one = station(folder, 0, 0, options).await?;
    let (_, project) = one.found(13).await?;
    one.handle
        .with(move |node| -> Outcome {
            for at in 0..20 {
                let draft = relaxed(&format!("note {at}"), "title", &[7; 200]);
                node.write(project, draft.map_err(|error| error.to_string())?)?;
            }
            Ok(())
        })
        .await??;
    Ok((one, project))
}

async fn peer_of(folder: &Path, one: &Station, number: u8) -> Outcome<Station> {
    let peer = station(folder, number, 0, Options::default()).await?;
    one.handle.name(peer.key(), About::Everything).await?;
    peer.handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    until("they are connected", MOST, || async {
        let peers = peer.handle.peers().await?;
        Ok(peers.iter().any(|peer| peer.link.is_some()))
    })
    .await?;
    Ok(peer)
}

/// How long an ask of so many bytes takes, and how many rounds, when the
/// program's work takes `busy` in each, or the disk does with what another peer
/// has stored.
async fn beside(
    busy: Duration,
    is_disk: bool,
    len: usize,
    options: Options,
) -> Outcome<(Duration, u32)> {
    let folder = scratch()?;
    if is_disk {
        slow_disk(folder.path(), u64::try_from(busy.as_millis())?)?;
    }
    let (one, project) = source(folder.path(), options).await?;
    let peer = peer_of(folder.path(), &one, 1).await?;
    let other = peer_of(folder.path(), &one, 2).await?;
    let (writer, to) = (other.handle.clone(), one.key());
    let is_over = Arc::new(AtomicBool::new(false));
    let rounds = Arc::new(AtomicU32::new(0));
    let program = {
        let (handle, is_over, rounds) = (
            one.handle.clone(),
            Arc::clone(&is_over),
            Arc::clone(&rounds),
        );
        tokio::spawn(async move {
            while !is_over.load(Ordering::Relaxed) {
                if is_disk {
                    writer.ask(to, STORE, Vec::new()).await.ok();
                } else {
                    handle.with(move |_| std::thread::sleep(busy)).await.ok();
                }
                rounds.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    let begun = Instant::now();
    let asked = peer
        .handle
        .ask(one.key(), kind::WALK, long_ask(project, len));
    let given = tokio::time::timeout(MOST, asked).await;
    let took = begun.elapsed();
    is_over.store(true, Ordering::Relaxed);
    program.await?;
    for station in [peer, other, one] {
        station.stop().await?;
    }
    assert!(given??.is_some(), "no answer beside rounds of {busy:?}");
    Ok((took, rounds.load(Ordering::Relaxed)))
}

/// It is worked on for a part of each round, and not once in each. Every one of
/// its slices would else wait for the program's work again.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_ask_takes_few_rounds_however_long_they_are() -> Outcome {
    if let Ok(rounds) = std::env::var("MYKO_LONG_ROUNDS") {
        for millis in rounds.split(',') {
            let millis = millis.parse()?;
            let (took, rounds) = beside(
                Duration::from_millis(millis),
                false,
                60 << 20,
                Options::default(),
            )
            .await?;
            println!("60 MiB, rounds of {millis} ms: {took:?}, {rounds} rounds");
        }
        return Ok(());
    }
    // It has some thousand slices, and what it comes in has eight parts.
    for (busy, is_disk, most) in [(400, false, 20), (40, true, 60)] {
        let mut options = Options::default();
        options.peer.serve_work = 20;
        let busy = Duration::from_millis(busy);
        let (took, rounds) = beside(busy, is_disk, 2 << 20, options).await?;
        println!("disk {is_disk}: {took:?}, {rounds} rounds");
        assert!(rounds < most, "disk {is_disk}: {rounds} rounds");
    }
    Ok(())
}

/// Two peers ask for much, ten for little, and the program has work of its own.
#[tokio::test(flavor = "multi_thread")]
async fn small_asks_and_the_programs_work_go_on_beside_two_long_ones() -> Outcome {
    let folder = scratch()?;
    let (one, project) = source(folder.path(), Options::default()).await?;
    let is_over = Arc::new(AtomicBool::new(false));
    let long = Arc::new(long_ask(project, 6 << 20));
    let small = Arc::new(long_ask(project, 100));
    let mut stations = Vec::new();
    let mut tasks = tokio::task::JoinSet::new();
    for number in 1..=12_u8 {
        let peer = peer_of(folder.path(), &one, number).await?;
        let (from, to) = (peer.handle.clone(), one.key());
        let is_long = number <= 2;
        let ask = Arc::clone(if is_long { &long } else { &small });
        let is_over = Arc::clone(&is_over);
        tasks.spawn(async move {
            let (mut count, mut longest) = (0_u32, Duration::ZERO);
            while !is_over.load(Ordering::Relaxed) {
                let since = Instant::now();
                let given = from.ask(to, kind::WALK, ask.to_vec()).await?;
                if given.is_some() {
                    count = count.saturating_add(1);
                    longest = longest.max(since.elapsed());
                }
            }
            Outcome::Ok((number, count, longest))
        });
        stations.push(peer);
    }
    let mut waited = Vec::new();
    let begun = Instant::now();
    while begun.elapsed() < Duration::from_secs(4) {
        let since = Instant::now();
        one.handle.with(|_| ()).await?;
        waited.push(since.elapsed());
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    is_over.store(true, Ordering::Relaxed);
    waited.sort_unstable();
    let half = waited.get(waited.len() / 2).ok_or("no work")?;
    let longest = waited.last().ok_or("no work")?;
    println!(
        "{} pieces of work, half within {half:?}, all within {longest:?}",
        waited.len()
    );
    let (mut longs, mut smalls) = (Vec::new(), Vec::new());
    while let Some(ran) = tasks.join_next().await {
        let (number, count, longest) = ran??;
        let is_long = number <= 2;
        println!("peer {number}: {count} answers, each within {longest:?}");
        if is_long { &mut longs } else { &mut smalls }.push(count);
    }
    for station in stations {
        station.stop().await?;
    }
    one.stop().await?;
    // The program's work waits for the rest of one round.
    assert!(*half < Duration::from_millis(50), "{half:?}");
    let least = |of: &[u32]| of.iter().copied().min().unwrap_or(0);
    let most = |of: &[u32]| of.iter().copied().max().unwrap_or(0);
    assert!(least(&longs) > 0, "{longs:?}");
    // Whoever asks for little is not behind who asks for much, nor behind
    // each other.
    assert!(least(&smalls) > most(&longs), "{smalls:?} {longs:?}");
    assert!(least(&smalls) * 3 > most(&smalls), "{smalls:?}");
    Ok(())
}
