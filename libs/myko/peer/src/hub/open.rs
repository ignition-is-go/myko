//! How two nodes prove their keys, and which of two connections stays.

use myko_entry::{PublicKey, Signer};
use myko_journal::Journal;

use super::{
    Closing, Event, Hub, LinkId, Origin,
    link::{Link, Open, Stage},
};
use crate::{
    frame::{End, Frame, Hello, Proved},
    options::Admit,
};

impl<J: Journal, S: Signer> Hub<J, S> {
    /// Proves this node's key on a connection.
    pub(super) fn greet(&mut self, id: LinkId, end: End, peer: Option<&PublicKey>) {
        let Some(link) = self.links.get(&id) else {
            return;
        };
        let key = self.node.key();
        let lost = peer.and_then(|peer| self.lost.get(peer)).copied();
        let message = Hello::signing_bytes(end, &link.binding, &key, &self.run, lost.as_ref());
        let hello = Hello {
            key,
            run: self.run,
            lost,
            signature: self.node.signer().sign(&message),
        };
        self.hand(id, &Frame::Hello(hello));
    }

    fn admits(&self, key: &PublicKey) -> bool {
        self.named.contains_key(key)
            || match &self.options.admit {
                Admit::Anyone => true,
                Admit::Only(keys) => keys.contains(key),
            }
    }

    /// Whether this is the key that is to be at the other end.
    pub(super) fn expects(&self, id: LinkId, hello: &Hello) -> bool {
        let is_right = match self.links.get(&id).map(|link| &link.stage) {
            Some(Stage::Dialed(expected)) => hello.key == *expected,
            Some(Stage::Listening) => self.admits(&hello.key),
            Some(Stage::Open(_)) | None => false,
        };
        is_right && hello.key != self.node.key()
    }

    /// Takes the first frame of a connection, which was read already. As
    /// [`Hub::received`] with that frame, but for the work.
    pub fn proved(&mut self, id: LinkId, proof: Proved, now: u64) {
        self.now = now;
        let Some(link) = self.links.get_mut(&id) else {
            return;
        };
        if self.stopped.is_some() {
            return;
        }
        let proof = proof.of(link.end.other(), &link.binding);
        match proof {
            Some((hello, bytes)) if self.expects(id, &hello) => {
                if let Some(link) = self.links.get_mut(&id) {
                    link.count(bytes);
                }
                self.journal.hold();
                self.meet(id, &hello);
            }
            _ => self.close(id, Closing::Refused),
        }
    }

    /// Lets in a peer that proved its key. The end that dialed proves its key
    /// first, and the other end says nothing before it did.
    fn meet(&mut self, id: LinkId, hello: &Hello) {
        let Some(link) = self.links.get(&id) else {
            return;
        };
        let (end, origin) = (link.end, link.origin);
        match self.or_stop(self.is_shut_out(&hello.key)) {
            Some(false) => {}
            Some(true) => return self.close(id, Closing::Withdrawn),
            None => return,
        }
        if let Some(other) = self.open.get(&hello.key).copied() {
            if self.stays(other, id, hello) {
                return self.end(id, Closing::Twice, Closing::Twice);
            }
            self.close(other, Closing::Replaced);
        }
        let mut open = Open::new(hello.key, hello.run);
        let Some(roots) = self.or_stop(self.node.roots()) else {
            return;
        };
        for root in roots {
            let Some(reads) = self.or_stop(self.reads(&root, &hello.key)) else {
                return;
            };
            if !reads.is_empty() {
                open.reads.insert(root, reads);
            }
        }
        let is_named = self.named.contains_key(&hello.key);
        if open.reads.is_empty() && !is_named && !self.has_room_for_guest(origin) {
            return self.end(id, Closing::Busy, Closing::Busy);
        }
        if is_named && let Some(origin) = origin {
            self.places.prove(hello.key, origin);
        }
        if end == End::Listener {
            self.greet(id, end, Some(&hello.key));
        }
        if let Some(link) = self.links.get_mut(&id) {
            link.stage = Stage::Open(Box::new(open));
        }
        self.places.leave(id, origin);
        self.open.insert(hello.key, id);
        self.see(hello.key, id);
        self.events.push(Event::Opened {
            link: id,
            peer: hello.key,
        });
        self.state_terms(id);
        self.walk_all_of(&hello.key);
    }

    /// Whether one more guest may come, and one more from there.
    fn has_room_for_guest(&self, origin: Option<Origin>) -> bool {
        let (mut all, mut from_there) = (0_usize, 0_usize);
        for link in self.open.values().filter(|link| !self.is_trusted(**link)) {
            all = all.saturating_add(1);
            let from = self.links.get(link).and_then(|link| link.origin);
            if origin.is_some() && from == origin {
                from_there = from_there.saturating_add(1);
            }
        }
        all < self.options.guests && from_there < self.options.guests_each
    }

    /// Whether the connection `old` stays when `new` comes with `hello`.
    ///
    /// A node dials no peer that it is connected to. So a second connection
    /// from the same end means that the first is gone there. One from the
    /// other end means that, or that both dialed at once. The peer says what
    /// it lost and which run it is, and otherwise both ends keep the one
    /// that the smaller key dialed.
    fn stays(&self, old: LinkId, new: LinkId, hello: &Hello) -> bool {
        let (
            Some(Link {
                stage: Stage::Open(open),
                end,
                binding,
                ..
            }),
            Some(new),
        ) = (self.links.get(&old), self.links.get(&new))
        else {
            return false;
        };
        if *end == new.end || open.run != hello.run || hello.lost == Some(*binding) {
            return false;
        }
        let is_smaller = self.node.key() < hello.key;
        (*end == End::Dialer) == is_smaller
    }
}
