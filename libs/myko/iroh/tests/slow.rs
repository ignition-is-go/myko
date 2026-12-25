//! Lines that are slow, lossy or far, and peers that do nothing wrong. A slow
//! line is slow and never broken.
//!
//! `MYKO_LINES_FULL=1` copies 4 MB in each of two roots with the time limits
//! that a node has by default. That takes minutes.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::time::Duration;

use common::{Lag, Line, Outcome, SLOW, at, hear_only, same, scratch, station, until};
use myko_entry::Root;
use myko_iroh::Options;
use myko_peer::{About, Channel, Closing, Event, kind};
use myko_proof_slice::note;

/// Copies one record of `size` bytes in each of two roots over a line, and
/// answers how long that took. Fails when a connection was closed.
async fn copy(line: Line, wait_ms: u64, size: usize) -> Outcome<Duration> {
    let is_full = std::env::var_os("MYKO_LINES_FULL").is_some();
    let size = if is_full { 4_000_000 } else { size };
    let folder = scratch()?;
    let mut options = Options::default();
    if !is_full {
        options.peer.answer_ms = wait_ms;
        options.frame_ms = wait_ms;
        options.tick_ms = 50;
    }
    let one = station(folder.path(), 0, 0, options.clone()).await?;
    let two = station(folder.path(), 1, 0, options).await?;
    let (owner, project) = one.found(2).await?;
    let Root::Principal(principal) = owner else {
        return Err("the owner is a principal".into());
    };
    let (thing, _) = one
        .handle
        .with(move |node| node.found_thing(principal, note()))
        .await??;
    let roots = [project, Root::Thing(thing)];
    for (root, byte) in roots.into_iter().zip(1..) {
        one.want(&[root]).await?;
        one.write(root, "long", &vec![byte; size]).await?;
    }
    two.want(&[owner, project, Root::Thing(thing)]).await?;
    one.handle.name(two.key(), About::Everything).await?;
    let port = one.address()?.ip_addrs().next().ok_or("no address")?.port();
    let proxy = Lag::over(port, line).await?;
    hear_only(two.router.endpoint(), &[proxy.port])?;
    let events = [one.handle.events(), two.handle.events()].map(std::sync::Mutex::new);
    two.handle
        .dial(one.key(), at(0, proxy.port), About::Everything)
        .await?;
    let most = if is_full { 1500 } else { 90 };
    let took = until("both hold both", Duration::from_secs(most), || async {
        for events in &events {
            let next = || events.lock().ok()?.try_recv();
            while let Some(event) = next() {
                if let Ok(Event::Closed { why, .. }) = event {
                    let why = why.map(|why: Closing| why.to_string());
                    return Err(format!("a connection was closed: {why:?}").into());
                }
            }
        }
        for root in roots {
            if !same([&one, &two], root, 1).await? {
                return Ok(false);
            }
        }
        Ok(true)
    })
    .await?;
    println!("{line:?}, {size} bytes in each root: {took:?}");
    two.stop().await?;
    one.stop().await?;
    Ok(took)
}

const QUEUE: u64 = 64 * 1024;

fn line(rate: u64) -> Line {
    Line {
        rate,
        queue: QUEUE,
        ..Line::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_long_records_come_over_20_kb_in_a_second() -> Outcome {
    copy(line(20_000), 4000, 120_000).await.map(|_| ())
}

#[tokio::test(flavor = "multi_thread")]
async fn two_long_records_come_over_100_kb_in_a_second() -> Outcome {
    copy(line(100_000), 1500, 500_000).await.map(|_| ())
}

#[tokio::test(flavor = "multi_thread")]
async fn two_long_records_come_over_1_mb_in_a_second() -> Outcome {
    copy(line(1_000_000), 1500, 4_000_000).await.map(|_| ())
}

#[tokio::test(flavor = "multi_thread")]
async fn two_long_records_come_over_a_line_that_loses_some() -> Outcome {
    let line = Line {
        loss: 5,
        ..line(100_000)
    };
    copy(line, 3000, 500_000).await.map(|_| ())
}

#[tokio::test(flavor = "multi_thread")]
async fn two_long_records_come_over_a_far_line() -> Outcome {
    let line = Line {
        lag: Duration::from_millis(300),
        ..line(100_000)
    };
    copy(line, 3000, 500_000).await.map(|_| ())
}

/// The line itself holds whatever is sent, so all comes late.
#[tokio::test(flavor = "multi_thread")]
async fn two_long_records_come_over_a_line_that_holds_much() -> Outcome {
    let line = Line {
        queue: 0,
        ..line(100_000)
    };
    copy(line, 3000, 500_000).await.map(|_| ())
}

/// Live values fill the line. What goes on the first channel does not share
/// it with them.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_channel_has_the_line_for_itself() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, Options::default()).await?;
    // Its answer is short.
    let mut options = Options::default();
    options.peer.channels = [(SLOW.to_owned(), Channel::First)].into();
    let two = station(folder.path(), 1, 0, options).await?;
    one.handle.name(two.key(), About::Everything).await?;
    let port = one.address()?.ip_addrs().next().ok_or("no address")?.port();
    let slow = Line {
        rate: 100_000,
        queue: 16 * 1024,
        ..Line::default()
    };
    let proxy = Lag::over(port, slow).await?;
    hear_only(two.router.endpoint(), &[proxy.port])?;
    two.handle
        .dial(one.key(), at(0, proxy.port), About::Everything)
        .await?;
    let ask = async |size| two.handle.ask(one.key(), SLOW, vec![0; size]).await;
    until("an ask is answered", Duration::from_secs(60), async || {
        Ok(ask(1).await?.is_some())
    })
    .await?;
    let (from, to) = (two.handle.clone(), one.key());
    let live = tokio::spawn(async move {
        loop {
            if from.tell(to, kind::LIVE, vec![0; 1000]).await != Ok(true) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut took = Vec::new();
    for _ in 0..5 {
        let asked = std::time::Instant::now();
        assert!(ask(60_000).await?.is_some());
        took.push(asked.elapsed());
    }
    live.abort();
    took.sort_unstable();
    println!("{took:?}");
    // The line needs 0.6 s for it, and twice that when it is shared.
    let median = *took.get(2).ok_or("no median")?;
    assert!(median < Duration::from_millis(1000), "{took:?}");
    two.stop().await?;
    one.stop().await
}
