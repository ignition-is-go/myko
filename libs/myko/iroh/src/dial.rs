//! Keeps one peer connected.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use iroh::EndpointAddr;
use myko_entry::{PublicKey, Signer};
use myko_journal::Journal;
use tokio::sync::watch;

use crate::{
    ALPN, Shared,
    link::{self, within},
};

/// Between half of `millis` and all of it, so that peers that lost each
/// other at one moment do not all dial at another.
fn part_of(millis: u64) -> Duration {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).ok();
    let half = millis.div_ceil(2);
    let more = u64::from_be_bytes(bytes)
        .checked_rem(half.saturating_add(1))
        .unwrap_or(0);
    Duration::from_millis(millis.saturating_sub(half).saturating_add(more))
}

/// Dials the peer whenever it is not connected, whoever dialed last.
pub async fn keep<J: Journal, S: Signer>(
    shared: Arc<Shared<J, S>>,
    peer: PublicKey,
    mut to: watch::Receiver<EndpointAddr>,
) {
    let mut open = shared.inbox.open.subscribe();
    let mut nudges = shared.nudges.subscribe();
    let first = shared.options.dial_first_ms.max(1);
    let most = shared.options.dial_most_ms.max(first);
    let mut wait = first;
    loop {
        let mut since = None;
        // NOTE(ts): the node may have learned since that this peer is to be
        // sent nothing more.
        let Ok(is_withdrawn) = shared.hub(move |hub| hub.is_withdrawn(&peer)).await else {
            return;
        };
        if open.borrow_and_update().contains(&peer) {
            since = Some(Instant::now());
            let gone = open.wait_for(|open| !open.contains(&peer)).await;
            if gone.is_err() {
                return;
            }
        } else if is_withdrawn == Ok(false) {
            let address = to.borrow_and_update().clone();
            let connect = shared.endpoint.connect(address, ALPN);
            if let Some(Ok(connection)) = within(shared.options.dial_ms, connect).await {
                since = Some(Instant::now());
                link::run(&shared, connection, Some(peer)).await;
            }
        }
        // NOTE(ts): a peer that takes a connection and drops it at once is as
        // good as one that does not answer.
        if since.is_some_and(|since| since.elapsed() > Duration::from_millis(wait)) {
            wait = first;
        }
        tokio::select! {
            () = tokio::time::sleep(part_of(wait)) => wait = wait.saturating_mul(2).min(most),
            changed = nudges.changed() => {
                if changed.is_err() {
                    return;
                }
                wait = first;
            }
            changed = to.changed() => {
                if changed.is_err() {
                    return;
                }
                wait = first;
            }
        }
    }
}
