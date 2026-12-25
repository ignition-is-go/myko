//! Removals that go ahead of the walks.
//!
//! A walk brings a removal in its turn, and that can be behind much else. So
//! whoever makes one sends it to its peers at once, and so does each that
//! gets it that way and did not have it. The walks bring it to whoever was
//! not there. What the node makes of it does not depend on what came before.

use myko_entry::{Content, Delivery, Opened, Place, Root, Signer, Statement, Unverified};
use myko_journal::{Journal, JournalError, Record};
use myko_node::{Awaiting, Verdict};

use super::{Closing, Hub, LinkId, kind};

/// A removal, with its root and the bytes that a peer takes in.
pub(super) struct Going {
    root: Root,
    content: Content,
    bytes: Vec<u8>,
}

fn removal_in(delivery: &Delivery) -> Option<Content> {
    let Delivery::Full(entry) = delivery else {
        return None;
    };
    match entry.open().ok()? {
        Opened::Content(content @ Content::Statement(_)) => {
            let Content::Statement(statement) = &content else {
                return None;
            };
            matches!(**statement, Statement::Removal(_)).then_some(content)
        }
        _ => None,
    }
}

impl<J: Journal, S: Signer> Hub<J, S> {
    /// The removals among what was stored.
    pub(super) fn removals_in(&self, records: &[Record]) -> Result<Vec<Going>, JournalError> {
        let mut going = Vec::new();
        for record in records {
            if let Some(content) = removal_in(record.delivery())
                && let Some(root) = self.node.root_of(&record.header().chain())?
            {
                going.push(Going {
                    root,
                    content,
                    bytes: record.delivery().encode(),
                });
            }
        }
        Ok(going)
    }

    /// Sends removals to every peer that may read them. One that they came
    /// from holds them, and passes nothing on that it holds.
    pub(super) fn pass_on(&mut self, removals: &[Going]) {
        for removal in removals {
            let peers: Vec<_> = self.open.keys().copied().collect();
            for peer in peers {
                let Some(parts) = self.or_stop(self.reads(&removal.root, &peer)) else {
                    return;
                };
                let is_for = !parts.is_empty()
                    && self.or_stop(self.is_for(&removal.content, &peer, &parts)) == Some(true);
                if is_for {
                    self.tell(&peer, kind::REMOVAL, removal.bytes.clone());
                }
            }
        }
    }

    /// Takes a removal from a peer. It carries its own proof, as every entry
    /// does, and says nothing until the entries before it of its writer are
    /// here. So one that came before those is left to the walk that the news of
    /// it begins.
    pub(super) fn take_removal(&mut self, id: LinkId, bytes: &[u8]) {
        // NOTE(ts): what it says is not looked at. A peer could give any other
        // entry by a walk as well, and the node judges it the same.
        let Ok(entry) = Unverified::decode(bytes) else {
            return self.close(id, Closing::Garbage);
        };
        // NOTE(ts): checking a signature costs, and a guest is asked nothing.
        if !self.is_trusted(id) {
            return;
        }
        let header = entry.header();
        let Some(known) = self.or_stop(self.node.root_of(&header.chain())) else {
            return;
        };
        let Some(root) = known.or_else(|| header.opening().map(|(_, root)| root)) else {
            return;
        };
        if self.or_stop(self.is_wanted(&root)) != Some(true) {
            return;
        }
        let is_next = match &header.fields().place {
            Place::Next(before) => {
                let before = self.node.standing_of(&before.previous());
                let Some(before) = self.or_stop(before) else {
                    return;
                };
                before.is_some_and(|it| {
                    !matches!(it.verdict, Verdict::Pending(Awaiting::Predecessor { .. }))
                })
            }
            Place::First { .. } => true,
            Place::Transient { .. } => false,
        };
        if is_next {
            // The verdict changes nothing here, and a failed journal is seen
            // at the flush.
            let _: Result<Verdict, JournalError> = self.work(|node| node.receive(bytes));
        }
    }
}
