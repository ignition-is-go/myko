//! When a peer that is gone is dialed again.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::time::{Duration, Instant};

use common::{Outcome, Station, at, scratch, station, until};
use myko_iroh::Options;
use myko_peer::About;

const MOST: Duration = Duration::from_secs(30);
/// More than a dial after a short wait takes, and less than a long wait.
const SOON: Duration = Duration::from_millis(1500);

async fn is_in(from: &Station, to: &Station) -> Outcome<Duration> {
    let since = Instant::now();
    until("it is connected", MOST, || async {
        let peers = from.handle.peers().await?;
        Ok(peers
            .iter()
            .any(|peer| peer.key == to.key() && peer.link.is_some()))
    })
    .await?;
    Ok(since.elapsed())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wait_before_a_dial_begins_anew_when_there_is_cause() -> Outcome {
    let folder = scratch()?;
    let options = Options {
        dial_first_ms: 50,
        dial_most_ms: 20_000,
        dial_try_ms: 100,
        dial_ms: 100,
        ..Options::default()
    };
    let one = station(folder.path(), 0, 0, options).await?;
    let quiet = Options::default;
    // An address where the other will be.
    let first = station(folder.path(), 1, 0, quiet()).await?;
    let to = first.address()?;
    let port = to.ip_addrs().next().ok_or("no address")?.port();
    let key = first.key();
    first.handle.name(one.key(), About::Everything).await?;
    first.stop().await?;
    one.handle.dial(key, at(1, port), About::Everything).await?;
    // By now it waits for some seconds after each dial.
    tokio::time::sleep(Duration::from_secs(7)).await;
    // It is told to dial now, and does so again soon when that fails.
    one.handle.dial(key, at(1, port), About::Everything).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let two = station(folder.path(), 1, port, quiet()).await?;
    let took = is_in(&one, &two).await?;
    assert!(took < SOON, "after a call to dial: {took:?}");
    two.stop().await?;
    until("it is gone", MOST, || async {
        Ok(one
            .handle
            .peers()
            .await?
            .iter()
            .all(|peer| peer.link.is_none()))
    })
    .await?;
    tokio::time::sleep(Duration::from_secs(7)).await;
    // It calls. Once it is lost it is dialed soon, and not after the wait
    // that the dials before had grown to.
    let two = station(folder.path(), 1, port, quiet()).await?;
    two.handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    is_in(&one, &two).await?;
    two.stop().await?;
    let two = station(folder.path(), 1, port, quiet()).await?;
    let took = is_in(&one, &two).await?;
    assert!(took < SOON, "after a loss: {took:?}");
    two.stop().await?;
    one.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wait_before_a_dial_begins_anew_when_the_peer_called_during_one() -> Outcome {
    let folder = scratch()?;
    let options = Options {
        dial_first_ms: 200,
        dial_most_ms: 20_000,
        dial_try_ms: 400,
        dial_ms: 60_000,
        ..Options::default()
    };
    let one = station(folder.path(), 0, 0, options).await?;
    let two = station(folder.path(), 1, 0, Options::default()).await?;
    let to = two.address()?;
    let port = to.ip_addrs().next().ok_or("no address")?.port();
    let key = two.key();
    two.handle.name(one.key(), About::Everything).await?;
    two.stop().await?;
    // After ten seconds it is in the fifth dial, which lasts for more than
    // six, and would wait for one and a half to three after it.
    let nowhere = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    let silent = at(1, nowhere.local_addr()?.port());
    one.handle
        .dial(key, silent.clone(), About::Everything)
        .await?;
    tokio::time::sleep(Duration::from_secs(10)).await;
    let two = station(folder.path(), 1, port, Options::default()).await?;
    two.handle
        .dial(one.key(), one.address()?, About::Everything)
        .await?;
    is_in(&one, &two).await?;
    drop(nowhere);
    two.stop().await?;
    // The endpoint of the one that is to be dialed is where the dials go now.
    let port = silent.ip_addrs().next().ok_or("no address")?.port();
    let two = station(folder.path(), 1, port, Options::default()).await?;
    let took = is_in(&two, &one).await?;
    assert!(took < SOON, "after a loss: {took:?}");
    two.stop().await?;
    one.stop().await
}
