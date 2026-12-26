//! Keeps one peer connected.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use iroh::EndpointAddr;
use myko_entry::{PublicKey, Signer};
use myko_journal::Journal;
use tokio::sync::watch;

use crate::{
    ALPN, Options, Shared,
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

/// How long to wait, and how long to try.
struct Pace {
    first: (u64, u64),
    most: (u64, u64),
    wait: u64,
    /// 0 is as long as the endpoint allows.
    tries: u64,
}

impl Pace {
    fn new(options: &Options) -> Self {
        let wait = options.dial_first_ms.max(1);
        let tries = options.dial_try_ms;
        Self {
            first: (wait, tries),
            most: (options.dial_most_ms.max(wait), options.dial_ms),
            wait,
            tries,
        }
    }

    const fn begin_anew(&mut self) {
        (self.wait, self.tries) = self.first;
    }

    fn slow_down(&mut self) {
        let (wait, tries) = self.most;
        self.wait = self.wait.saturating_mul(2).min(wait);
        // NOTE(ts): 0 stays 0. A limit that is none is not reached by
        // doubling, and need not be.
        self.tries = self.tries.saturating_mul(2);
        if tries > 0 {
            self.tries = self.tries.min(tries);
        }
    }

    /// How long the next dial may take.
    const fn limit(&self) -> u64 {
        let (_, most) = self.most;
        if self.tries == 0 || most > 0 && most < self.tries {
            most
        } else {
            self.tries
        }
    }
}

/// Waits until the peer is connected. Answers false when the node is gone.
async fn is_open(open: &mut watch::Receiver<BTreeSet<PublicKey>>, peer: &PublicKey) -> bool {
    open.wait_for(|open| open.contains(peer)).await.is_ok()
}

/// Dials the peer whenever it is not connected, whoever dialed last.
pub async fn keep<J: Journal, S: Signer>(
    shared: Arc<Shared<J, S>>,
    peer: PublicKey,
    mut to: watch::Receiver<EndpointAddr>,
) {
    let mut open = shared.inbox.open.subscribe();
    let mut nudges = shared.nudges.subscribe();
    let mut pace = Pace::new(&shared.options);
    loop {
        // NOTE(ts): the node may have learned since that this peer is to be
        // sent nothing more.
        let Ok(is_withdrawn) = shared.hub(move |hub| hub.is_withdrawn(&peer)).await else {
            return;
        };
        let is_lost = if open.borrow_and_update().contains(&peer) {
            let gone = open.wait_for(|open| !open.contains(&peer));
            if gone.await.is_err() {
                return;
            }
            true
        } else if is_withdrawn == Ok(false) {
            let address = to.borrow_and_update().clone();
            let connect = shared.endpoint.connect(address, ALPN);
            let dialed = tokio::select! {
                dialed = within(pace.limit(), connect) => dialed,
                // It called, so this dial is not needed.
                called = is_open(&mut open, &peer) => {
                    if !called {
                        return;
                    }
                    continue;
                }
            };
            match dialed {
                Some(Ok(connection)) => link::run(&shared, connection, Some(peer)).await,
                Some(Err(_)) | None => false,
            }
        } else {
            false
        };
        if is_lost {
            pace.begin_anew();
            // What was to end a wait while it was connected ends none now.
            nudges.mark_unchanged();
        }
        let wait = tokio::time::sleep(part_of(pace.wait));
        if !is_lost {
            pace.slow_down();
        }
        let is_changed = tokio::select! {
            () = wait => continue,
            // It called, so it can be reached.
            called = is_open(&mut open, &peer) => called,
            changed = nudges.changed() => changed.is_ok(),
            changed = to.changed() => changed.is_ok(),
        };
        if !is_changed {
            return;
        }
        pace.begin_anew();
    }
}

#[cfg(test)]
mod tests {
    use super::Pace;
    use crate::Options;

    fn first(options: &Options, count: usize) -> Vec<(u64, u64)> {
        let mut pace = Pace::new(options);
        let mut seen = Vec::new();
        for _ in 0..count {
            seen.push((pace.wait, pace.limit()));
            pace.slow_down();
        }
        pace.begin_anew();
        assert_eq!(seen.first(), Some(&(pace.wait, pace.limit())));
        seen
    }

    #[test]
    fn the_waits_grow_up_to_their_limits_and_nothing_is_no_limit() {
        let mut options = Options {
            dial_first_ms: 100,
            dial_most_ms: 300,
            dial_try_ms: 1000,
            dial_ms: 3000,
            ..Options::default()
        };
        let expected = [(100, 1000), (200, 2000), (300, 3000), (300, 3000)];
        assert_eq!(first(&options, 4), expected);
        options.dial_most_ms = 0;
        options.dial_ms = 0;
        let options = options.without_zeros();
        assert_eq!(first(&options, 70).last(), Some(&(u64::MAX, u64::MAX)));
        let options = Options {
            dial_first_ms: 0,
            dial_try_ms: 0,
            ..options
        };
        assert_eq!(first(&options, 3), [(1, 0), (2, 0), (4, 0)]);
        let options = Options {
            dial_ms: 700,
            ..options
        };
        assert_eq!(first(&options, 2), [(1, 700), (2, 700)]);
    }
}
