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

use common::{Lag, Outcome, Station, Stranger, at, hear_only, same, scratch, station, until};
use myko_entry::Root;
use myko_iroh::Options;
use myko_peer::{About, Event, Outcome as Given};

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

/// Two nodes of one owner of which the second dials the first.
async fn pair(folder: &Path, options: Options) -> Outcome<(Station, Station, Root)> {
    let one = station(folder, 0, 0, options.clone()).await?;
    let two = station(folder, 1, 0, options).await?;
    let (owner, project) = one.found(2).await?;
    two.want(&[owner, project]).await?;
    one.handle.name(two.key(), About::Everything).await?;
    two.handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    until("both hold the project", MOST, || {
        same([&one, &two], project, 0)
    })
    .await?;
    Ok((one, two, project))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_programs_own_work_keeps_no_peer_waiting_for_all_of_it() -> Outcome {
    let folder = scratch()?;
    let (one, two, _) = pair(folder.path(), Options::default()).await?;
    let mut works = tokio::task::JoinSet::new();
    // Two seconds of work wait at any time.
    for _ in 0..100 {
        let handle = one.handle.clone();
        works.spawn(async move {
            while handle
                .with(|_| std::thread::sleep(Duration::from_millis(20)))
                .await
                .is_ok()
            {}
        });
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    for _ in 0..5 {
        let asked = Instant::now();
        let answer = two.handle.ask(one.key(), "test/echo/1", vec![1]).await?;
        assert_eq!(answer, Some(Given::Body(vec![1])));
        let took = asked.elapsed();
        assert!(took < Duration::from_millis(500), "{took:?}");
    }
    works.shutdown().await;
    two.stop().await?;
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_no_limit_in_each_option_of_the_driver() -> Outcome {
    let changes: [fn(&mut Options); 10] = [
        |options| options.dial_first_ms = 0,
        |options| options.dial_most_ms = 0,
        |options| options.dial_try_ms = 0,
        |options| options.dial_ms = 0,
        |options| options.frame_ms = 0,
        |options| options.window_bytes = 0,
        |options| options.stranger_window_bytes = 0,
        |options| options.tick_ms = 0,
        |options| (options.work_ms, options.round_ms) = (0, 0),
        |options| options.events = 0,
    ];
    for (number, change) in changes.into_iter().enumerate() {
        let folder = scratch()?;
        let mut options = Options::default();
        change(&mut options);
        let (one, two, project) = pair(folder.path(), options).await?;
        let mut events = one.handle.events();
        for write in 0..20 {
            one.write(project, &format!("{write}"), &vec![7; 100_000])
                .await?;
        }
        until("all is copied", MOST, || same([&one, &two], project, 20))
            .await
            .map_err(|error| format!("change {number}: {error}"))?;
        assert!(matches!(events.recv().await, Ok(Event::Changed(_))));
        two.stop().await?;
        one.stop().await?;
    }
    Ok(())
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
        // One that is in waits for a few guests at the most, and not for a
        // turn of each. Those take half a second.
        if count == 64 && round_ms > 0 {
            let named = station(folder.path(), 9, 0, Options::default()).await?;
            one.handle.name(named.key(), About::Everything).await?;
            named
                .handle
                .dial(one.key(), one.address()?, About::Everything)
                .await?;
            let ask = || named.handle.ask(one.key(), "test/echo/1", vec![1]);
            until("the named node is answered", MOST, || async {
                Ok(ask().await?.is_some())
            })
            .await?;
            let mut waits = Vec::new();
            for _ in 0..11 {
                let asked = Instant::now();
                assert!(ask().await?.is_some());
                waits.push(asked.elapsed());
            }
            waits.sort_unstable();
            let median = *waits.get(5).ok_or("no median")?;
            assert!(median < Duration::from_millis(200), "{waits:?}");
            named.stop().await?;
        }
        drop(guests);
        one.stop().await?;
    }
    Ok(())
}
