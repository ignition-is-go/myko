//! Which connections may be open before their peer proved a key.

use std::collections::BTreeMap;

use myko_entry::{PublicKey, Signer};
use myko_journal::Journal;

use super::{Closing, Hub, LinkId, Origin, link::Stage};

/// Where the named peers come from. Each has room for two: the one the
/// program gave, and the one it last proved its key from. So a named peer
/// that lies takes no more.
#[derive(Default)]
pub(super) struct Known(BTreeMap<PublicKey, [Option<Origin>; 2]>);

impl Known {
    pub(super) fn give(&mut self, peer: PublicKey, origin: Origin) {
        self.0.entry(peer).or_default()[0] = Some(origin);
    }

    pub(super) fn prove(&mut self, peer: PublicKey, origin: Origin) {
        self.0.entry(peer).or_default()[1] = Some(origin);
    }

    pub(super) fn forget(&mut self, peer: &PublicKey) {
        self.0.remove(peer);
    }

    /// The one it last proved its key from.
    pub(super) fn proved(&self, peer: &PublicKey) -> Option<Origin> {
        self.0.get(peer).and_then(|[_, proved]| *proved)
    }

    fn has(&self, origin: &Origin) -> bool {
        self.0
            .values()
            .any(|origins| origins.contains(&Some(*origin)))
    }
}

impl<J: Journal, S: Signer> Hub<J, S> {
    /// Makes room for a connection that somebody opened to this node, by the
    /// rules that no stranger costs a named peer its place: one unproved
    /// connection for each origin, a place of its own for the origin of a
    /// named peer, and of all others the newest ones stay.
    pub(super) fn seat(&mut self, id: LinkId) {
        let Some(origin) = self.links.get(&id).map(|link| link.origin) else {
            return;
        };
        let unproved = |hub: &Self| -> Vec<(LinkId, Option<Origin>)> {
            hub.links
                .iter()
                .filter(|(_, link)| matches!(link.stage, Stage::Listening))
                .map(|(id, link)| (*id, link.origin))
                .collect()
        };
        for (other, from) in unproved(self) {
            if other != id && origin.is_some() && from == origin {
                self.close(other, Closing::Again);
            }
        }
        let is_known = |origin: &Option<Origin>| origin.is_some_and(|one| self.known.has(&one));
        if is_known(&origin) {
            return;
        }
        // NOTE(ts): the driver counts connections up, so the first is the
        // oldest.
        let strangers: Vec<_> = unproved(self)
            .into_iter()
            .filter(|(_, origin)| !is_known(origin))
            .map(|(id, _)| id)
            .collect();
        let over = strangers.len().saturating_sub(self.options.strangers);
        for oldest in strangers.into_iter().take(over) {
            self.close(oldest, Closing::Busy);
        }
    }
}
