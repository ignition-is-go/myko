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
use myko_entry::{Access, Grant, Holder, NodeId, Removal, Removed, Scope, Signer as _, Statement};
use myko_iroh::{ALPN, Options};
use myko_peer::{About, Event, Outcome as Given};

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

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_that_is_dialed_keeps_the_connection_it_has() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, quick()).await?;
    let two = station(folder.path(), 1, 0, quick()).await?;
    two.handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    let links = async || {
        let peers = one.handle.peers().await?;
        Outcome::Ok(peers.iter().map(|peer| peer.link).collect::<Vec<_>>())
    };
    until(
        "it is a guest",
        MOST,
        async || Ok(links().await?.len() == 1),
    )
    .await?;
    let before = links().await?;
    let mut events = one.handle.events();
    one.handle
        .dial(two.key(), two.address()?, About::Everything)
        .await?;
    tokio::time::sleep(Duration::from_millis(700)).await;
    while let Some(event) = events.try_recv() {
        let is_new = matches!(event, Ok(Event::Opened { .. } | Event::Closed { .. }));
        assert!(!is_new, "{event:?}");
    }
    assert_eq!(links().await?, before);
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

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_is_dialed_has_a_place_when_it_comes_itself() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, few(1)).await?;
    // Nobody answers there, so that this node learns its endpoint from the
    // address alone.
    let nobody = common::at(1, 9);
    one.handle
        .dial(common::keys(1).public(), nobody, About::Everything)
        .await?;
    let to = one.address()?;
    let known = Stranger::with_key(1, endpoint_key(1)).await?;
    let place = known.open(&to).await?;
    let mut others = Vec::new();
    for number in 2..5 {
        let stranger = Stranger::new(number).await?;
        let mut opened = stranger.open(&to).await?;
        // The first bytes show the stream, and the frame is never whole.
        opened.send.write_all(&[0, 0, 0, 9]).await?;
        others.push((stranger, opened));
    }
    until("the older strangers made room", MOST, || async {
        let gone = |opened: &common::Opened| opened.connection.close_reason().is_some();
        Ok(others.iter().filter(|(_, opened)| gone(opened)).count() == 2)
    })
    .await?;
    assert_eq!(place.connection.close_reason(), None);
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_was_shut_out_is_dialed_no_more() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, quick()).await?;
    let (_, project) = one.found(1).await?;
    let guest = common::keys(1).public();
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(NodeId::of_first_key(&guest)),
        access: Access::Read,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let given = one
        .handle
        .with(move |node| node.state(project, grant))
        .await??
        .header()
        .id();
    // An endpoint that counts who comes and takes nobody.
    let endpoint = common::endpoint(1, 0).await?;
    endpoint.set_alpns(vec![ALPN.to_vec()]);
    let port = endpoint.bound_sockets().first().ok_or("no socket")?.port();
    let came = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&came);
    let accepts = tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            counter.fetch_add(1, Ordering::Relaxed);
            incoming.refuse();
        }
    });
    one.handle
        .dial(guest, common::at(1, port), About::Everything)
        .await?;
    until("it is dialed", MOST, || async {
        Ok(came.load(Ordering::Relaxed) > 2)
    })
    .await?;
    let removal = Removal::new(Removed::Statement(given), Vec::new()).ok_or("no removal")?;
    one.handle
        .with(move |node| node.state(project, Statement::Removal(removal)))
        .await??;
    // One dial may be under way. The longest wait between two is 200 ms.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = came.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(came.load(Ordering::Relaxed), before);
    accepts.abort();
    one.stop().await
}
