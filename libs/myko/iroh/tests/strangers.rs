//! Strangers that come in numbers, and two nodes on one endpoint key.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use common::{
    Outcome, Stranger, Way, endpoint_key, endpoint_of, same, scratch, start, station, until,
};
use iroh::protocol::Router;
use myko_iroh::{ALPN, Options};
use myko_peer::{About, Outcome as Given};

const MOST: Duration = Duration::from_secs(30);

fn quick() -> Options {
    Options {
        dial_first_ms: 20,
        dial_most_ms: 200,
        tick_ms: 20,
        ..Options::default()
    }
}

fn few(places: usize) -> Options {
    let mut options = quick();
    options.peer.strangers = places;
    options
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crowd_keeps_no_named_node_out() -> Outcome {
    let folder = scratch()?;
    for (keys, tasks) in [(1, 64), (100, 1)] {
        let folder = folder.path().join(keys.to_string());
        std::fs::create_dir(&folder)?;
        let one = station(&folder, 0, 0, few(16)).await?;
        let (owner, project) = one.found(4).await?;
        let known = station(&folder, 1, 0, quick()).await?;
        known.want(&[owner, project]).await?;
        one.handle.name(known.key(), About::Everything).await?;
        one.handle
            .expect(known.key(), endpoint_key(1).public())
            .await?;
        let came = Arc::new(AtomicU32::new(0));
        let mut crowd = tokio::task::JoinSet::new();
        for number in 0..keys {
            let stranger = Stranger::new(number).await?;
            for _ in 0..tasks {
                let (stranger, to) = (stranger.clone(), one.address()?);
                let came = Arc::clone(&came);
                crowd.spawn(async move {
                    loop {
                        if stranger.come(to.clone(), Way::Silent).await.is_ok() {
                            came.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        }
        until("the places are full", MOST, || async {
            Ok(came.load(Ordering::Relaxed) > keys * tasks)
        })
        .await?;
        // One whose endpoint this node was told, and one that it was not.
        let first = station(&folder, 2, 0, quick()).await?;
        first.want(&[owner, project]).await?;
        one.handle.name(first.key(), About::Everything).await?;
        for named in [&known, &first] {
            named
                .handle
                .dial(one.key(), one.address()?, About::Everything)
                .await?;
            until("the named node is in", MOST, || async {
                let peers = one.handle.peers().await?;
                Ok(peers
                    .iter()
                    .any(|peer| peer.key == named.key() && peer.link.is_some()))
            })
            .await?;
        }
        one.write(project, "a", b"1").await?;
        until("both are told", MOST, || {
            same([&one, &known, &first], project, 1)
        })
        .await?;
        crowd.shutdown().await;
        for station in [known, first, one] {
            station.stop().await?;
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_can_store_little_here_before_its_proof() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, quick()).await?;
    let stranger = Stranger::new(1).await?;
    let to = one.address()?;
    // Many streams at once, and one with a frame that is never whole.
    for streams in [50, 1] {
        let connection = stranger.endpoint.connect(to.clone(), ALPN).await?;
        let mut writers = tokio::task::JoinSet::new();
        for _ in 0..streams {
            let connection = connection.clone();
            writers.spawn(async move {
                let (mut send, _receive) = connection.open_bi().await?;
                send.write_all(&vec![0; 1024 * 1024]).await?;
                Outcome::Ok(())
            });
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let sent = connection.stats().udp_tx.bytes;
        assert!(sent < 100_000, "{sent} bytes on {streams} streams");
        connection.close(0_u32.into(), b"");
        writers.shutdown().await;
    }
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_is_named_sends_long_frames_at_once() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, quick()).await?;
    let two = station(folder.path(), 1, 0, quick()).await?;
    two.handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    until("it is a guest", MOST, || async {
        Ok(one
            .handle
            .peers()
            .await?
            .iter()
            .any(|peer| peer.link.is_some()))
    })
    .await?;
    let long = vec![7; 300_000];
    let ask = || two.handle.ask(one.key(), "test/echo/1", long.clone());
    let refused = tokio::time::timeout(MOST, ask()).await?;
    assert_ne!(refused, Ok(Some(Given::Body(long.clone()))));
    one.handle.name(two.key(), About::Everything).await?;
    until("it may send more", MOST, || async {
        Ok(ask()
            .await
            .is_ok_and(|given| given == Some(Given::Body(long.clone()))))
    })
    .await?;
    // On the connection that it had.
    let peers = two.handle.peers().await?;
    assert_eq!(peers.iter().filter(|peer| peer.link.is_some()).count(), 1);
    two.stop().await?;
    one.stop().await
}

/// `MYKO_SHARED_SECONDS` makes it longer than any time limit of a path.
#[tokio::test(flavor = "multi_thread")]
async fn two_nodes_on_one_endpoint_key_both_stay() -> Outcome {
    let folder = scratch()?;
    let seconds = std::env::var("MYKO_SHARED_SECONDS").map_or(Ok(5), |text| text.parse())?;
    let one = station(folder.path(), 0, 0, quick()).await?;
    let (owner, project) = one.found(3).await?;
    let mut others = Vec::new();
    for number in [1, 2] {
        // Two endpoints with one key, each with a node of its own.
        let endpoint = endpoint_of(endpoint_key(1), 0).await?;
        let handle = start(endpoint.clone(), folder.path(), number, quick()).await?;
        let router = Router::builder(endpoint)
            .accept(ALPN, handle.clone())
            .spawn();
        let other = common::Station {
            number,
            handle,
            router,
        };
        other.want(&[owner, project]).await?;
        one.handle.name(other.key(), About::Everything).await?;
        other
            .handle
            .dial(one.key(), one.address()?, About::Everything)
            .await?;
        others.push(other);
    }
    let [two, three] = others.as_slice() else {
        return Err("two others".into());
    };
    let started = Instant::now();
    let mut slowest = Duration::ZERO;
    let mut count = 0;
    let links = || async {
        let peers = one.handle.peers().await?;
        Outcome::Ok(peers.iter().map(|peer| peer.link).collect::<Vec<_>>())
    };
    until("both are in", MOST, || async {
        Ok(links().await?.iter().all(Option::is_some))
    })
    .await?;
    until("all know the project", MOST, || {
        same([&one, two, three], project, 0)
    })
    .await?;
    let first = links().await?;
    while started.elapsed() < Duration::from_secs(seconds) {
        for station in [&one, two, three] {
            count += 1;
            station.write(project, &format!("{count}"), b"1").await?;
        }
        let took = until("all agree", MOST, || {
            same([&one, two, three], project, count)
        })
        .await?;
        slowest = slowest.max(took);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    println!("{count} writes, the slowest was everywhere after {slowest:?}");
    // Neither took the place of the other.
    assert_eq!(links().await?, first);
    for other in others {
        other.stop().await?;
    }
    one.stop().await
}
