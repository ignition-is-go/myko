//! How often each peer may ask and tell something of each kind.

use std::collections::BTreeMap;

use myko_entry::PublicKey;

use crate::options::Limit;

/// The peers of one kind. The value is the moment at which the peer has used
/// none of its room, on a clock that runs `count` times as fast as the hub's.
struct Meter {
    limit: Limit,
    peers: BTreeMap<PublicKey, u64>,
}

/// Every kind with a limit.
#[derive(Default)]
pub(super) struct Meters(BTreeMap<String, Meter>);

impl Meters {
    pub(super) fn new(limits: &BTreeMap<String, Limit>) -> Self {
        let mut meters = Self::default();
        for (kind, limit) in limits {
            meters.set(kind, *limit);
        }
        meters
    }

    /// Sets the limit of a kind that has none yet.
    pub(super) fn set(&mut self, kind: &str, limit: Limit) {
        self.0.entry(kind.to_owned()).or_insert(Meter {
            limit,
            peers: BTreeMap::new(),
        });
    }

    /// Counts one message. `Err` when it is one too many, with the
    /// milliseconds after which there is room again.
    pub(super) fn pass(&mut self, kind: &str, peer: &PublicKey, now: u64) -> Result<(), u64> {
        let Some(Meter { limit, peers }) = self.0.get_mut(kind) else {
            return Ok(());
        };
        if limit.every_ms == 0 || limit.count == 0 {
            return Ok(());
        }
        let count = u64::from(limit.count);
        let now = now.saturating_mul(count);
        let free = peers.get(peer).copied().unwrap_or(0).max(now);
        let after = free.saturating_add(limit.every_ms);
        let room = now.saturating_add(limit.every_ms.saturating_mul(count));
        if after > room {
            let wait = after.saturating_sub(room);
            return Err(wait.div_ceil(count).max(1));
        }
        peers.insert(*peer, after);
        Ok(())
    }

    /// Forgets what a peer used. For one that can come back with another key
    /// at no cost, so to remember it would hold up nobody.
    pub(super) fn forget(&mut self, peer: &PublicKey) {
        for meter in self.0.values_mut() {
            meter.peers.remove(peer);
        }
    }

    /// Forgets every peer that has all its room again.
    pub(super) fn tidy(&mut self, now: u64) {
        for Meter { limit, peers } in self.0.values_mut() {
            let now = now.saturating_mul(u64::from(limit.count));
            peers.retain(|_, free| *free > now);
        }
    }
}
