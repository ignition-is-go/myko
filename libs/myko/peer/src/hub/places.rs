//! Which connections may be open before their peer proved a key.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{PublicKey, Signer};
use myko_journal::Journal;

use super::{Closing, Hub, LinkId, Origin};

/// Nothing here is searched through, since strangers decide how often it is
/// asked.
#[derive(Default)]
pub(super) struct Places {
    /// Where the named peers come from. Each has room for two: the one the
    /// program gave, and the one it last proved its key from. So a named peer
    /// that lies takes no more.
    origins: BTreeMap<PublicKey, [Option<Origin>; 2]>,
    /// How often each origin is in there. Peers may share an endpoint.
    known: BTreeMap<Origin, usize>,
    /// The unproved connection of each origin.
    unproved: BTreeMap<Origin, LinkId>,
    /// The unproved connections of strangers. The driver counts connections
    /// up, so the first is the oldest.
    strangers: BTreeSet<LinkId>,
}

impl Places {
    pub(super) fn give(&mut self, peer: PublicKey, origin: Origin) {
        let [_, proved] = self.of(&peer);
        self.set(peer, [Some(origin), proved]);
    }

    pub(super) fn prove(&mut self, peer: PublicKey, origin: Origin) {
        let [given, _] = self.of(&peer);
        self.set(peer, [given, Some(origin)]);
    }

    pub(super) fn forget(&mut self, peer: &PublicKey) {
        for origin in self.origins.remove(peer).into_iter().flatten().flatten() {
            if let Some(count) = self.known.get_mut(&origin) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.known.remove(&origin);
                }
            }
        }
    }

    /// The one it last proved its key from.
    pub(super) fn proved(&self, peer: &PublicKey) -> Option<Origin> {
        let [_, proved] = self.of(peer);
        proved
    }

    fn of(&self, peer: &PublicKey) -> [Option<Origin>; 2] {
        self.origins.get(peer).copied().unwrap_or_default()
    }

    fn set(&mut self, peer: PublicKey, origins: [Option<Origin>; 2]) {
        self.forget(&peer);
        for origin in origins.into_iter().flatten() {
            let count = self.known.entry(origin).or_default();
            *count = count.saturating_add(1);
        }
        self.origins.insert(peer, origins);
    }

    fn has(&self, origin: Origin) -> bool {
        self.known.contains_key(&origin)
    }

    pub(super) fn is_stranger(&self, id: LinkId) -> bool {
        self.strangers.contains(&id)
    }

    /// A connection is gone or its peer proved a key.
    pub(super) fn leave(&mut self, id: LinkId, origin: Option<Origin>) {
        self.strangers.remove(&id);
        if let Some(origin) = origin
            && self.unproved.get(&origin) == Some(&id)
        {
            self.unproved.remove(&origin);
        }
    }
}

impl<J: Journal, S: Signer> Hub<J, S> {
    /// Makes room for a connection that somebody opened to this node, by the
    /// rules that no stranger costs a named peer its place: one unproved
    /// connection for each origin, a place of its own for the origin of a
    /// named peer, and of all others the newest ones stay.
    pub(super) fn seat(&mut self, id: LinkId, origin: Option<Origin>) {
        if let Some(origin) = origin {
            if let Some(older) = self.places.unproved.insert(origin, id) {
                self.close(older, Closing::Again);
            }
            if self.places.has(origin) {
                return;
            }
        }
        self.places.strangers.insert(id);
        while self.places.strangers.len() > self.options.strangers
            && let Some(oldest) = self.places.strangers.pop_first()
        {
            // NOTE(ts): its peer may have been named since it came.
            let from = self.links.get(&oldest).and_then(|link| link.origin);
            if from.is_none_or(|from| !self.places.has(from)) {
                self.close(oldest, Closing::Busy);
            }
        }
    }
}
