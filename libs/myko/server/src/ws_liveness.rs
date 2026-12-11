//! Detects WebSocket peers that went silent without closing (cable pulled,
//! power lost). The server pings every [`PING_INTERVAL`]; every compliant
//! client answers with a pong, so any connection that delivers no frame for
//! [`SILENCE_LIMIT`] is dead. Protocol-level pings travel inside the
//! WebSocket stream, so this holds through byte-forwarding proxies that keep
//! the TCP leg to the server alive.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

pub const PING_INTERVAL: Duration = Duration::from_secs(1);
pub const SILENCE_LIMIT: Duration = Duration::from_secs(5);

/// A check that runs this late means this server, not the peer, stopped
/// running; frames may be sitting unread in the socket buffer.
const STALL_THRESHOLD: Duration = Duration::from_secs(2);

static LIVENESS_DISCONNECTS: AtomicU64 = AtomicU64::new(0);

/// Connections closed because the peer sent nothing for [`SILENCE_LIMIT`],
/// since the process started.
#[must_use]
pub fn ws_liveness_disconnects() -> u64 {
    LIVENESS_DISCONNECTS.load(Ordering::Relaxed)
}

pub fn record_liveness_disconnect() {
    LIVENESS_DISCONNECTS.fetch_add(1, Ordering::Relaxed);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Alive,
    Dead { silent_for: Duration },
}

#[derive(Debug)]
pub struct Liveness {
    last_inbound: Instant,
    last_check: Instant,
}

impl Liveness {
    pub const fn new(now: Instant) -> Self {
        Self {
            last_inbound: now,
            last_check: now,
        }
    }

    pub const fn on_frame(&mut self, now: Instant) {
        self.last_inbound = now;
    }

    pub fn check(&mut self, now: Instant) -> Verdict {
        let stalled = now.duration_since(self.last_check) > STALL_THRESHOLD;
        self.last_check = now;
        if stalled {
            self.last_inbound = now;
            return Verdict::Alive;
        }
        let silent_for = now.duration_since(self.last_inbound);
        if silent_for > SILENCE_LIMIT {
            Verdict::Dead { silent_for }
        } else {
            Verdict::Alive
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn at(start: Instant, seconds: u64) -> Instant {
        start
            .checked_add(Duration::from_secs(seconds))
            .expect("instant in range")
    }

    #[test]
    fn silent_peer_is_dead_after_the_limit() {
        let start = Instant::now();
        let mut liveness = Liveness::new(start);
        for s in 1..=5 {
            assert_eq!(liveness.check(at(start, s)), Verdict::Alive, "second {s}");
        }
        assert_eq!(
            liveness.check(at(start, 6)),
            Verdict::Dead {
                silent_for: Duration::from_secs(6)
            }
        );
    }

    #[test]
    fn any_frame_restarts_the_window() {
        let start = Instant::now();
        let mut liveness = Liveness::new(start);
        liveness.on_frame(at(start, 4));
        for s in 1..=9 {
            assert_eq!(liveness.check(at(start, s)), Verdict::Alive, "second {s}");
        }
    }

    #[test]
    fn a_late_check_restarts_the_window_instead_of_dropping() {
        let start = Instant::now();
        let mut liveness = Liveness::new(start);
        for s in [30, 31, 35] {
            assert_eq!(liveness.check(at(start, s)), Verdict::Alive, "second {s}");
        }
    }
}
