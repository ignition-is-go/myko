//! Who waits for whom on the node's thread, while guests send without end.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use common::{Lag, Outcome, Station, Stranger, at, hear_only, scratch, station, until};
use myko_iroh::Options;
use myko_peer::About;

const MOST: Duration = Duration::from_secs(60);
const LAG: Duration = Duration::from_millis(50);

/// Guests that keep a node busy until this is dropped.
struct Guests {
    _tasks: tokio::task::JoinSet<()>,
    answered: Arc<AtomicU64>,
}

impl Guests {
    async fn new(one: &Station, count: u32, millis: u8) -> Outcome<Self> {
        let mut tasks = tokio::task::JoinSet::new();
        let answered = Arc::new(AtomicU64::new(0));
        for number in 0..count {
            let (stranger, to) = (Stranger::new(number).await?, one.address()?);
            let answered = Arc::clone(&answered);
            tasks.spawn(async move {
                loop {
                    stranger.pester(to.clone(), millis, &answered).await.ok();
                }
            });
        }
        let most = u64::from(count) * 2;
        until("the guests are at it", MOST, || async {
            Ok(answered.load(Ordering::Relaxed) > most)
        })
        .await?;
        Ok(Self {
            _tasks: tasks,
            answered,
        })
    }
}

/// How long a named node waits that dials over a line with lag, from an
/// endpoint that the other was told of or not.
async fn wait_of(folder: &Path, one: &Station, number: u8, is_known: bool) -> Outcome<Duration> {
    let named = station(folder, number, 0, Options::default()).await?;
    one.handle.name(named.key(), About::Everything).await?;
    if is_known {
        let endpoint = named.address()?.id;
        one.handle.expect(named.key(), endpoint).await?;
    }
    let port = one.address()?.ip_addrs().next().ok_or("no address")?.port();
    let lag = Lag::new(port, LAG).await?;
    hear_only(named.router.endpoint(), &[lag.port])?;
    let started = Instant::now();
    named
        .handle
        .dial(one.key(), at(0, lag.port), About::Everything)
        .await?;
    until("the named node is in", MOST, || async {
        let peers = named.handle.peers().await?;
        Ok(peers.iter().any(|peer| peer.link.is_some()))
    })
    .await?;
    let took = started.elapsed();
    named.stop().await?;
    Ok(took)
}

#[tokio::test(flavor = "multi_thread")]
async fn guests_that_send_without_end_keep_no_newcomer_waiting() -> Outcome {
    for (count, round_ms) in [(16, 5), (64, 5), (64, 0)] {
        let folder = scratch()?;
        let options = Options {
            round_ms,
            ..Options::default()
        };
        let one = station(folder.path(), 0, 0, options).await?;
        let guests = Guests::new(&one, count, 8).await?;
        for number in 1..=4 {
            let is_known = number % 2 == 1;
            let took = wait_of(folder.path(), &one, number, is_known).await?;
            println!("{count} guests, a round of {round_ms}, known {is_known}: {took:?}");
            assert!(took < Duration::from_secs(3), "{count} guests: {took:?}");
        }
        assert!(guests.answered.load(Ordering::Relaxed) > 0);
        drop(guests);
        one.stop().await?;
    }
    Ok(())
}
