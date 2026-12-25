//! Nodes that find each other on real endpoints of this machine.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::time::{Duration, Instant};

use common::{Outcome, Station, at, endpoint, keys, same, scratch, station, until};
use iroh::endpoint::VarInt;
use myko_entry::{Root, Signer as _};
use myko_iroh::{ALPN, Error, Options};
use myko_peer::{About, Admit, Closing, Event, Outcome as Given};

const MOST: Duration = Duration::from_secs(20);

fn quick() -> Options {
    Options {
        dial_first_ms: 20,
        dial_most_ms: 500,
        ..Options::default()
    }
}

/// Two nodes of one owner. The second dials the first.
async fn pair(folder: &std::path::Path) -> Outcome<(Station, Station, Root)> {
    let one = station(folder, 0, 0, quick()).await?;
    let two = station(folder, 1, 0, quick()).await?;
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
async fn two_nodes_keep_each_other_up_to_date() -> Outcome {
    let folder = scratch()?;
    let (one, two, project) = pair(folder.path()).await?;
    for number in 0..20 {
        one.write(project, &format!("one {number}"), b"1").await?;
        two.write(project, &format!("two {number}"), b"2").await?;
    }
    until("both show all", MOST, || same([&one, &two], project, 40)).await?;
    let peers = two.handle.peers().await?;
    assert_eq!(peers.len(), 1);
    assert!(
        peers
            .iter()
            .all(|peer| peer.link.is_some() && peer.last_seen.is_some())
    );
    let answer = two.handle.ask(one.key(), "test/echo/1", vec![5]).await?;
    assert_eq!(answer, Some(Given::Body(vec![5])));
    assert_eq!(
        two.handle.ask(one.key(), "test/other/1", vec![5]).await?,
        None
    );
    two.stop().await?;
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_starts_again_catches_up() -> Outcome {
    let folder = scratch()?;
    let (one, two, project) = pair(folder.path()).await?;
    let address = one.address()?;
    let port = address.ip_addrs().next().ok_or("no address")?.port();
    one.stop().await?;
    for number in 0..10 {
        two.write(project, &format!("two {number}"), b"2").await?;
    }
    let one = station(folder.path(), 0, port, quick()).await?;
    one.handle.name(two.key(), About::Everything).await?;
    until("the node caught up", MOST, || {
        same([&one, &two], project, 10)
    })
    .await?;
    // At another address, which the other node is told.
    one.stop().await?;
    let one = station(folder.path(), 0, 0, quick()).await?;
    one.handle.name(two.key(), About::Everything).await?;
    two.handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    one.write(project, "one", b"1").await?;
    until("the node was found", MOST, || {
        same([&one, &two], project, 11)
    })
    .await?;
    two.stop().await?;
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn nodes_that_dial_each_other_keep_one_connection() -> Outcome {
    let folder = scratch()?;
    let (one, two, project) = pair(folder.path()).await?;
    let mut events = one.handle.events();
    one.handle
        .dial(two.key(), two.address()?, About::Everything)
        .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        events.try_recv().is_none(),
        "it dialed a peer that is connected"
    );
    // Both lose it and dial at once, again and again.
    for number in 1..=20 {
        one.handle.forget(two.key()).await?;
        one.handle
            .dial(two.key(), two.address()?, About::Everything)
            .await?;
        one.write(project, &format!("one {number}"), b"1").await?;
        until("it goes on", MOST, || same([&one, &two], project, number)).await?;
    }
    until("one connection is left", MOST, || async {
        let (ones, twos) = (one.handle.peers().await?, two.handle.peers().await?);
        Ok(ones.iter().chain(&twos).all(|peer| peer.link.is_some()))
    })
    .await?;
    two.stop().await?;
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_with_another_key_learns_nothing() -> Outcome {
    let folder = scratch()?;
    let options = Options {
        peer: myko_peer::Options {
            admit: Admit::Only([keys(1).public()].into()),
            ..myko_peer::Options::default()
        },
        ..quick()
    };
    let one = station(folder.path(), 0, 0, options).await?;
    let stranger = station(folder.path(), 7, 0, quick()).await?;
    let mut events = one.handle.events();
    let mut theirs = stranger.handle.events();
    stranger
        .handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    for events in [&mut events, &mut theirs] {
        let event = tokio::time::timeout(MOST, events.recv()).await??;
        assert!(
            matches!(
                event,
                Event::Closed { peer: None, .. } | Event::TurnedAway { .. }
            ),
            "{event:?}"
        );
    }
    // One that is let in, but dialed for another node's key.
    let two = station(folder.path(), 1, 0, quick()).await?;
    let mut events = two.handle.events();
    two.handle
        .dial(keys(5).public(), one.address()?, About::Everything)
        .await?;
    let event = tokio::time::timeout(MOST, events.recv()).await??;
    assert!(
        matches!(
            event,
            Event::Closed {
                peer: None,
                why: Some(Closing::Refused),
                ..
            }
        ),
        "{event:?}"
    );
    two.stop().await?;
    stranger.stop().await?;
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proof_is_of_no_use_to_who_passes_it_on() -> Outcome {
    // A node in the middle has a connection with each end, and hands every
    // byte from one to the other. Both ends draw another secret.
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, quick()).await?;
    let two = station(folder.path(), 1, 0, quick()).await?;
    let middle = endpoint(9, 0).await?;
    middle.set_alpns(vec![ALPN.to_vec()]);
    let port = middle.bound_sockets().first().ok_or("no socket")?.port();
    let target = one.address()?;
    let task = tokio::spawn(async move {
        let incoming = middle.accept().await.ok_or("closed")?;
        let from = incoming.await?;
        let to = middle.connect(target, ALPN).await?;
        let (mut back, mut read) = from.accept_bi().await?;
        let (mut forth, mut answer) = to.open_bi().await?;
        tokio::select! {
            sent = tokio::io::copy(&mut read, &mut forth) => { sent?; }
            sent = tokio::io::copy(&mut answer, &mut back) => { sent?; }
        }
        Outcome::Ok(())
    });
    let mut events = one.handle.events();
    two.handle
        .dial(one.key(), at(9, port), About::Everything)
        .await?;
    let event = tokio::time::timeout(MOST, events.recv()).await??;
    assert!(
        matches!(
            event,
            Event::TurnedAway {
                why: Some(Closing::Refused),
                ..
            }
        ),
        "{event:?}"
    );
    task.abort();
    two.stop().await?;
    one.stop().await
}

/// Opens a connection by hand and sends `bytes` on it.
async fn throw(number: u8, to: &Station, bytes: &[u8]) -> Outcome<iroh::endpoint::Connection> {
    let mine = endpoint(number, 0).await?;
    let connection = mine.connect(to.address()?, ALPN).await?;
    let (mut send, _receive) = connection.open_bi().await?;
    send.write_all(bytes).await?;
    let kept = connection.clone();
    tokio::spawn(async move {
        kept.closed().await;
        // Whoever waits for the end is to read its cause first, which is lost
        // with the endpoint.
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop((send, mine));
    });
    Ok(connection)
}

fn reason(error: &iroh::endpoint::ConnectionError) -> String {
    match error {
        iroh::endpoint::ConnectionError::ApplicationClosed(closed) => {
            assert_eq!(closed.error_code, VarInt::from_u32(1));
            String::from_utf8_lossy(&closed.reason).into_owned()
        }
        other => format!("{other:?}"),
    }
}

/// The next connection that somebody dials to the end. A dial can be given up
/// just as it is taken.
async fn next_of(endpoint: &iroh::Endpoint) -> Outcome<iroh::endpoint::Connection> {
    loop {
        let incoming = endpoint.accept().await.ok_or("closed")?;
        if let Ok(connection) = incoming.await {
            return Ok(connection);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_drops_each_connection_is_dialed_ever_less() -> Outcome {
    let folder = scratch()?;
    let options = Options {
        dial_first_ms: 20,
        dial_most_ms: 60_000,
        ..Options::default()
    };
    let one = station(folder.path(), 0, 0, options).await?;
    let rude = endpoint(9, 0).await?;
    rude.set_alpns(vec![ALPN.to_vec()]);
    let port = rude.bound_sockets().first().ok_or("no socket")?.port();
    let next = async || {
        let connection = next_of(&rude).await?;
        Outcome::Ok((connection, Instant::now()))
    };
    one.handle
        .dial(keys(9).public(), at(9, port), About::Everything)
        .await?;
    let started = Instant::now();
    for _ in 0..9 {
        let (connection, _) = tokio::time::timeout(MOST, next()).await??;
        connection.close(VarInt::from_u32(1), b"");
    }
    // Eight waits of 20 ms and twice as long each time, each up to a half
    // shorter: 5100 ms at the most and 2550 ms at the least.
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(2550), "{took:?}");
    // The key of that endpoint moves to a node that calls. It was in, so when
    // it is gone it is dialed as soon as at first.
    rude.close().await;
    drop(rude);
    let two = station(folder.path(), 9, 0, quick()).await?;
    two.handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    let is_in = async || {
        let peers = one.handle.peers().await?;
        Outcome::Ok(peers.iter().any(|peer| peer.link.is_some()))
    };
    until("it called", MOST, &is_in).await?;
    two.stop().await?;
    until("it is gone", MOST, async || Ok(!is_in().await?)).await?;
    let gone = Instant::now();
    let rude = loop {
        // The socket is closed a moment after the endpoint.
        match endpoint(9, port).await {
            Ok(rude) => break rude,
            Err(error) if gone.elapsed() > Duration::from_millis(500) => return Err(error),
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    };
    rude.set_alpns(vec![ALPN.to_vec()]);
    tokio::time::timeout(MOST, next_of(&rude)).await??;
    let took = gone.elapsed();
    // A first packet that came before the socket is sent again after 1000 ms.
    // The next wait would be of 5120 ms, or half of that.
    assert!(took < Duration::from_millis(2000), "{took:?}");
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dial_that_got_through_makes_the_next_ones_quick_again() -> Outcome {
    let folder = scratch()?;
    let options = Options {
        dial_first_ms: 20,
        dial_most_ms: 60_000,
        ..Options::default()
    };
    let one = station(folder.path(), 0, 0, options).await?;
    let bind = async |port| {
        // The socket is closed a moment after the endpoint.
        let started = Instant::now();
        loop {
            match endpoint(9, port).await {
                Ok(rude) => {
                    rude.set_alpns(vec![ALPN.to_vec()]);
                    return Outcome::Ok(rude);
                }
                Err(error) if started.elapsed() > MOST => return Err(error),
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    };
    let rude = bind(0).await?;
    let port = rude.bound_sockets().first().ok_or("no socket")?.port();
    one.handle
        .dial(keys(9).public(), at(9, port), About::Everything)
        .await?;
    for _ in 0..7 {
        let connection = tokio::time::timeout(MOST, next_of(&rude)).await??;
        connection.close(VarInt::from_u32(1), b"");
    }
    rude.close().await;
    drop(rude);
    // The next wait is of 2560 ms, or half of that. Then it is let in.
    drop(bind(port).await?);
    let two = loop {
        if let Ok(two) = station(folder.path(), 9, port, quick()).await {
            break two;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let is_in = async || {
        let peers = one.handle.peers().await?;
        Outcome::Ok(peers.iter().any(|peer| peer.link.is_some()))
    };
    until("it is dialed", MOST, &is_in).await?;
    two.stop().await?;
    until("it is gone", MOST, async || Ok(!is_in().await?)).await?;
    let gone = Instant::now();
    let rude = bind(port).await?;
    tokio::time::timeout(MOST, next_of(&rude)).await??;
    let took = gone.elapsed();
    // The next wait would be of 5120 ms, or half of that.
    assert!(took < Duration::from_millis(2000), "{took:?}");
    one.stop().await
}

/// Waits until the program is told that a stranger was turned away for `cause`.
async fn turned_away(events: &mut myko_iroh::Events, cause: Closing) -> Outcome {
    loop {
        let event = tokio::time::timeout(MOST, events.recv()).await??;
        if let Event::TurnedAway { why, count } = event {
            assert_eq!((why, count), (Some(cause), 1));
            return Ok(());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_peers_are_cut_off_and_others_go_on() -> Outcome {
    let folder = scratch()?;
    let options = Options {
        frame_ms: 300,
        peer: myko_peer::Options {
            hello_ms: 600,
            ..myko_peer::Options::default()
        },
        ..quick()
    };
    let one = station(folder.path(), 0, 0, options).await?;
    let two = station(folder.path(), 1, 0, quick()).await?;
    let (owner, project) = one.found(2).await?;
    two.want(&[owner, project]).await?;
    one.handle.name(two.key(), About::Everything).await?;
    two.handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    let mut events = one.handle.events();
    let cases: [(&[u8], Closing); 5] = [
        // Longer than a stranger may send.
        (&[0xff, 0xff, 0xff, 0xff], Closing::TooLong),
        (&[0, 0, 0, 3, 1, 2, 3], Closing::Refused),
        // A frame that never ends.
        (&[0, 0, 0, 9, 1], Closing::Silent),
        (&[0], Closing::Silent),
        (&[0, 0, 0, 0], Closing::Refused),
    ];
    for (number, (bytes, expected)) in (20..).zip(cases) {
        let connection = throw(number, &one, bytes).await?;
        one.write(project, &format!("one {number}"), b"1").await?;
        let error = tokio::time::timeout(MOST, connection.closed()).await?;
        // It is told nothing of the cause, which only this node's program
        // hears.
        assert_eq!(reason(&error), "refused");
        turned_away(&mut events, expected).await?;
    }
    // One that opens no stream at all.
    let silent = endpoint(30, 0).await?;
    let connection = silent.connect(one.address()?, ALPN).await?;
    let error = tokio::time::timeout(MOST, connection.closed()).await?;
    assert_eq!(reason(&error), "refused");
    turned_away(&mut events, Closing::Silent).await?;
    until("the good peer has all", MOST, || {
        same([&one, &two], project, 5)
    })
    .await?;
    two.stop().await?;
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_frame_has_its_own_time_limit() -> Outcome {
    let folder = scratch()?;
    let options = Options {
        frame_ms: 300,
        peer: myko_peer::Options {
            hello_ms: 0,
            ..myko_peer::Options::default()
        },
        ..quick()
    };
    let one = station(folder.path(), 0, 0, options).await?;
    let mut events = one.handle.events();
    let connection = throw(20, &one, &[0, 0, 0, 9, 1]).await?;
    let error = tokio::time::timeout(MOST, connection.closed()).await?;
    assert_eq!(reason(&error), "refused");
    turned_away(&mut events, Closing::Silent).await?;
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_node_says_so_and_frees_its_journal() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, quick()).await?;
    let handle = one.handle.clone();
    one.stop().await?;
    assert_eq!(handle.with(|_| ()).await, Err(Error::Closed));
    assert_eq!(handle.peers().await, Err(Error::Closed));
    // The file is free, though a handle is left.
    let again = station(folder.path(), 0, 0, quick()).await?;
    // Dropping every handle closes the node as well.
    let Station { handle, router, .. } = again;
    drop(handle);
    router.shutdown().await?;
    drop(router);
    let again = station(folder.path(), 0, 0, quick()).await?;
    again.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_journal_that_does_not_open_is_an_error() -> Outcome {
    let folder = scratch()?;
    std::fs::write(folder.path().join("node-0.redb"), b"no journal")?;
    let failed = station(folder.path(), 0, 0, quick()).await;
    assert!(failed.is_err());
    Ok(())
}
