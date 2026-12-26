//! How the node's thread shares its time, seen from the peers. One test at a
//! time, since each keeps a thread busy.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use common::{
    Outcome, STORE, Station, Stranger, scratch, slow_disk, station, stores_so_far, until,
};
use myko_iroh::Options;
use myko_peer::{About, kind};

const MOST: Duration = Duration::from_secs(60);

/// Peers that are named and tell live values without end, each of which keeps
/// the thread for some milliseconds.
struct Crowd {
    stations: Vec<Station>,
    tasks: tokio::task::JoinSet<()>,
}

impl Crowd {
    async fn new(folder: &Path, one: &Station, count: u8, millis: u8) -> Outcome<Self> {
        let (mut stations, mut tasks) = (Vec::new(), tokio::task::JoinSet::new());
        for number in 1..=count {
            let named = station(folder, number, 0, Options::default()).await?;
            one.handle.name(named.key(), About::Everything).await?;
            named
                .handle
                .dial(one.key(), one.address()?, About::Everything)
                .await?;
            let (from, to) = (named.handle.clone(), one.key());
            tasks.spawn(async move {
                while let Ok(is_taken) = from.tell(to, kind::LIVE, vec![millis; 100]).await {
                    if !is_taken {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }
            });
            stations.push(named);
        }
        Ok(Self { stations, tasks })
    }

    async fn stop(mut self) -> Outcome {
        self.tasks.shutdown().await;
        for station in self.stations {
            station.stop().await?;
        }
        Ok(())
    }
}

/// How many asks of a guest are answered in two seconds beside such a crowd.
async fn answered(folder: &Path, what: &'static str) -> Outcome<u64> {
    let one = station(folder, 0, 0, Options::default()).await?;
    one.found(1).await?;
    let count = Arc::new(AtomicU64::new(0));
    let (stranger, to, counted) = (Stranger::new(1).await?, one.address()?, Arc::clone(&count));
    let guest = tokio::spawn(async move {
        loop {
            stranger
                .pester_with(to.clone(), what, 5, &counted)
                .await
                .ok();
        }
    });
    until("the guest is in", MOST, || async {
        Ok(count.load(Ordering::Relaxed) > 0)
    })
    .await?;
    let crowd = Crowd::new(folder, &one, 6, 5).await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = count.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let answered = count.load(Ordering::Relaxed).saturating_sub(before);
    guest.abort();
    crowd.stop().await?;
    one.stop().await?;
    Ok(answered)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_thread_shares_its_time_and_not_its_turns() -> Outcome {
    // A guest has a ninth of the time beside named peers. That is some 44
    // turns of five milliseconds in two seconds.
    let folder = scratch()?;
    let turns = answered(folder.path(), common::SLOW).await?;
    println!("{turns} turns of a guest");
    assert!((10..=80).contains(&turns), "{turns}");
    // One that has something stored pays for the disk with its next turns. So
    // it has a few, and not one in every round.
    let folder = scratch()?;
    slow_disk(folder.path(), 30)?;
    let turns = answered(folder.path(), STORE).await?;
    println!("{turns} turns of a guest that writes");
    assert!(turns <= 20, "{turns}");
    // Without a limit a round takes all that had arrived, and stores it once.
    let folder = scratch()?;
    slow_disk(folder.path(), 50)?;
    let options = Options {
        round_ms: 0,
        ..Options::default()
    };
    let one = station(folder.path(), 0, 0, options).await?;
    one.found(1).await?;
    let mut writers = tokio::task::JoinSet::new();
    let count = Arc::new(AtomicU64::new(0));
    for number in 0..20 {
        let (stranger, to) = (Stranger::new(number).await?, one.address()?);
        let count = Arc::clone(&count);
        writers.spawn(async move {
            stranger.pester_with(to, STORE, 0, &count).await.ok();
        });
    }
    until("all write", MOST, || async {
        Ok(count.load(Ordering::Relaxed) > 40)
    })
    .await?;
    let (before, earlier) = (count.load(Ordering::Relaxed), stores_so_far());
    tokio::time::sleep(Duration::from_secs(2)).await;
    let done = count.load(Ordering::Relaxed).saturating_sub(before);
    let stores = stores_so_far().saturating_sub(earlier);
    println!("{done} writes in {stores} stores");
    // How often the disk stores in that time is up to the machine.
    assert!(
        stores > 0 && done > stores.saturating_mul(3),
        "{done} in {stores}"
    );
    writers.shutdown().await;
    one.stop().await?;
    // Each of six peers waits for the turns of the others, which is longer
    // than one may be silent. They are not.
    let folder = scratch()?;
    let mut options = Options {
        tick_ms: 20,
        ..Options::default()
    };
    options.peer.answer_ms = 500;
    let one = station(folder.path(), 0, 0, options).await?;
    let (_, project) = one.found(7).await?;
    let crowd = Crowd::new(folder.path(), &one, 6, 100).await?;
    let connected = async || {
        let peers = one.handle.peers().await?;
        Outcome::Ok(
            peers
                .iter()
                .filter_map(|peer| peer.link)
                .collect::<Vec<_>>(),
        )
    };
    until("all are in", MOST, async || {
        Ok(connected().await?.len() == 6)
    })
    .await?;
    let before = connected().await?;
    for write in 0..50 {
        one.write(project, &format!("{write}"), b"news").await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(connected().await?, before);
    crowd.stop().await?;
    one.stop().await
}
