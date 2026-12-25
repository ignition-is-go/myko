//! The streams of a connection, played by hand from the other end.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use common::{Opened, Outcome, Station, Stranger, scratch, station, until};
use iroh::endpoint::{ConnectionError, SendStream};
use myko_entry::{Keypair, Signer as _};
use myko_iroh::{Error, Options};
use myko_peer::{About, Channel, Closing, Frame, kind};

const MOST: Duration = Duration::from_secs(20);

fn frame(frame: &Frame) -> Outcome<Vec<u8>> {
    let bytes = frame.encode();
    let mut whole = u32::try_from(bytes.len())?.to_be_bytes().to_vec();
    whole.extend(bytes);
    Ok(whole)
}

/// A guest that proved its key and said what it takes.
async fn guest(one: &Station, number: u32) -> Outcome<Opened> {
    let (stranger, to) = (Stranger::new(number).await?, one.address()?);
    let keys = Keypair::from_seed(&[u8::try_from(number)?; 32]);
    let mut opened = stranger.open(&to).await?;
    let hello = stranger.proof(&opened.connection, &to, &keys)?;
    opened.send(&Frame::Hello(hello)).await?;
    opened.take_channels().await?;
    opened.endpoint = Some(stranger.endpoint);
    Ok(opened)
}

async fn stream(opened: &Opened, number: u8) -> Outcome<SendStream> {
    let mut stream = opened.connection.open_uni().await?;
    stream.write_all(&[number]).await?;
    Ok(stream)
}

async fn is_cut(opened: &Opened, within: u64) -> bool {
    let closed = opened.connection.closed();
    tokio::time::timeout(Duration::from_millis(within), closed)
        .await
        .is_ok()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_has_the_streams_that_it_should_and_no_other() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, Options::default()).await?;
    // Before a proof there is one.
    let stranger = Stranger::new(1).await?;
    let mut opened = stranger.open(&one.address()?).await?;
    opened.send.write_all(&[0]).await?;
    assert!(!is_cut(&opened, 300).await);
    let early = stream(&opened, Channel::Live.number()).await;
    assert!(early.is_err() || is_cut(&opened, 3000).await, "too early");
    // After it there is one for each channel.
    let opened = guest(&one, 2).await?;
    let mut streams = Vec::new();
    for channel in [Channel::Live, Channel::Walk, Channel::Bulk] {
        streams.push(stream(&opened, channel.number()).await?);
    }
    assert!(!is_cut(&opened, 500).await);
    // One that ends takes the connection with it.
    streams.pop().ok_or("no stream")?.finish()?;
    assert!(is_cut(&opened, 3000).await, "a stream ended");
    // Neither the first channel, nor one twice, nor one that is none.
    for numbers in [vec![0], vec![1, 1], vec![9], vec![1, 2, 3, 1]] {
        let opened = guest(&one, 3).await?;
        let mut streams = Vec::new();
        for number in &numbers {
            streams.push(stream(&opened, *number).await?);
        }
        assert!(is_cut(&opened, 3000).await, "{numbers:?}");
        assert_eq!(streams.len(), numbers.len());
    }
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_frame_may_come_slowly_and_not_stop() -> Outcome {
    let folder = scratch()?;
    let options = Options {
        frame_ms: 400,
        tick_ms: 20,
        ..Options::default()
    };
    let one = station(folder.path(), 0, 0, options).await?;
    let mut opened = guest(&one, 4).await?;
    let mut live = stream(&opened, Channel::Live.number()).await?;
    let whole = frame(&Frame::Ask {
        id: 1,
        kind: "test/echo/1".into(),
        body: vec![1; 100],
    })?;
    // It takes four times as long as nothing may come for.
    for byte in whole.chunks(whole.len().div_ceil(16)) {
        live.write_all(byte).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(matches!(opened.hear().await?, Frame::Answer { id: 1, .. }));
    // What comes on another channel may have been in its way.
    let half = whole.get(..50).ok_or("no half")?;
    live.write_all(half).await?;
    let tell = Frame::Tell {
        kind: kind::VOTE.into(),
        body: vec![1],
    };
    for _ in 0..12 {
        opened.send(&tell).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!is_cut(&opened, 100).await);
    assert!(is_cut(&opened, 3000).await, "nothing came");
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_is_withdrawn_gets_nothing_more_on_any_channel() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, Options::default()).await?;
    let opened = guest(&one, 5).await?;
    let key = Keypair::from_seed(&[5; 32]).public();
    one.handle.name(key, About::Everything).await?;
    // Much waits for it on each of the streams, none of which it reads.
    let mut asks = Vec::new();
    for channel in [Channel::Live, Channel::Walk, Channel::Bulk] {
        let mut stream = stream(&opened, channel.number()).await?;
        for id in 0..2 {
            let ask = Frame::Ask {
                id: u64::from(channel.number()) * 10 + id,
                kind: "test/echo/1".into(),
                body: vec![1; 200_000],
            };
            stream.write_all(&frame(&ask)?).await?;
        }
        asks.push(stream);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    one.handle.forget(key).await?;
    until("it is cut off", MOST, || async {
        Ok(opened.connection.close_reason().is_some())
    })
    .await?;
    let before = opened.connection.stats().udp_rx.bytes;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let after = opened.connection.stats().udp_rx.bytes;
    assert_eq!((before, asks.len()), (after, 3));
    one.stop().await
}

/// How many frames of each of two peers are heard in a second, when one sends
/// on every channel and the other on one, and each frame takes so long.
async fn heard(one: &Station, micros: u16) -> Outcome<[u64; 2]> {
    let (all, single) = (guest(one, 6).await?, guest(one, 7).await?);
    let keys = [6, 7].map(|number| Keypair::from_seed(&[number; 32]).public());
    let mut tasks = tokio::task::JoinSet::new();
    let whole = frame(&Frame::Tell {
        kind: common::BUSY.into(),
        body: micros.to_be_bytes().to_vec(),
    })?;
    let mut streams = Vec::new();
    for channel in [Channel::Live, Channel::Walk, Channel::Bulk] {
        streams.push(stream(&all, channel.number()).await?);
    }
    streams.push(stream(&single, Channel::Live.number()).await?);
    let (all, single) = (all.split(), single.split());
    streams.push(all.0);
    for mut stream in streams {
        let whole = whole.clone();
        tasks.spawn(async move { while stream.write_all(&whole).await.is_ok() {} });
    }
    for key in keys {
        one.handle.name(key, About::Everything).await?;
    }
    let count = async || -> Outcome<[u64; 2]> {
        let peers = one.handle.peers().await?;
        Ok(keys.map(|key| {
            let peer = peers.iter().find(|peer| peer.key == key);
            peer.map_or(0, |peer| peer.received.0)
        }))
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = count().await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = count().await?;
    tasks.shutdown().await;
    drop((all.1, single));
    let [first, second] = after;
    Ok([
        first.saturating_sub(before[0]),
        second.saturating_sub(before[1]),
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_gains_no_turn_by_using_more_channels() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, Options::default()).await?;
    // Below that the thread waits for the peers, and there is nothing to share.
    for micros in [500, 2000] {
        let [all, single] = heard(&one, micros).await?;
        println!("{micros} us each: {all} of all channels, {single} of one");
        assert!(single > 20, "{single}");
        assert!(all < single.saturating_mul(3) / 2, "{all} beside {single}");
    }
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_channel_goes_ahead_and_the_others_take_turns() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, Options::default()).await?;
    let mut opened = guest(&one, 8).await?;
    let key = Keypair::from_seed(&[8; 32]).public();
    one.handle.name(key, About::Everything).await?;
    let asks = |from: u64, count: u64| -> Outcome<Vec<u8>> {
        let mut bytes = Vec::new();
        for id in from..from.saturating_add(count) {
            bytes.extend(frame(&Frame::Ask {
                id,
                kind: common::SLOW.into(),
                body: vec![100],
            })?);
        }
        Ok(bytes)
    };
    let mut streams = Vec::new();
    for channel in [Channel::Live, Channel::Walk, Channel::Bulk] {
        let mut stream = stream(&opened, channel.number()).await?;
        let from = u64::from(channel.number()) * 10;
        stream.write_all(&asks(from, 4)?).await?;
        streams.push(stream);
    }
    // All of them are here by now, and the second turn is not over.
    tokio::time::sleep(Duration::from_millis(150)).await;
    opened.send.write_all(&asks(0, 1)?).await?;
    // The answers leave in the order in which the asks had their turns.
    let mut order = Vec::new();
    while order.len() < 13 {
        if let Frame::Answer { id, .. } = opened.hear().await? {
            order.push(id);
        }
    }
    let first = order.iter().position(|id| *id == 0).ok_or("no answer")?;
    assert!(first <= 3, "{order:?}");
    let others: Vec<_> = order.iter().filter(|id| **id > 0).collect();
    for three in others.as_chunks::<3>().0 {
        let channels: BTreeSet<_> = three.iter().map(|id| *id / 10).collect();
        assert_eq!(channels.len(), 3, "{order:?}");
    }
    drop(streams);
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ask_ends_though_the_peer_never_falls_silent() -> Outcome {
    let folder = scratch()?;
    let mut options = Options {
        tick_ms: 20,
        ..Options::default()
    };
    options.peer.answer_ms = 500;
    let one = station(folder.path(), 0, 0, options).await?;
    let mut opened = guest(&one, 9).await?;
    let key = Keypair::from_seed(&[9; 32]).public();
    one.handle.name(key, About::Everything).await?;
    let asked = {
        let handle = one.handle.clone();
        tokio::spawn(async move { handle.ask(key, "test/echo/1", vec![1]).await })
    };
    let tell = Frame::Tell {
        kind: kind::VOTE.into(),
        body: vec![1],
    };
    let since = Instant::now();
    while !asked.is_finished() && since.elapsed() < MOST {
        opened.send(&tell).await.ok();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let took = since.elapsed();
    assert_eq!(asked.await??, None);
    assert!(
        took >= Duration::from_millis(400),
        "it was not asked: {took:?}"
    );
    assert!(took < Duration::from_secs(5), "{took:?}");
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_stopped_says_so_to_its_peers_and_its_program() -> Outcome {
    let folder = scratch()?;
    let one = station(folder.path(), 0, 0, Options::default()).await?;
    let (_, project) = one.found(1).await?;
    let opened = guest(&one, 10).await?;
    common::break_disk(folder.path())?;
    assert!(one.write(project, "a", b"lost").await.is_err());
    let error = tokio::time::timeout(MOST, opened.connection.closed()).await?;
    let ConnectionError::ApplicationClosed(closed) = error else {
        return Err(error.into());
    };
    assert_eq!(closed.reason, Closing::Stopped.to_string().as_bytes());
    let stopped = |error: Option<Error>| matches!(error, Some(Error::Stopped(_)));
    assert!(stopped(one.handle.peers().await.err()));
    assert!(stopped(one.handle.known_front(project).await.err()));
    assert!(stopped(one.handle.with(|_| ()).await.err()));
    one.stop().await
}
