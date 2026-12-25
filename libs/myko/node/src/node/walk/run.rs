//! What an asker asks after a page, so that a source can go on without it.
//!
//! Both ends work it out, each from the ask before and from what the page gave.
//! So an asker that took all of a page has asked for the next one already, and
//! one that did not finds out before it takes another.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{Ask, ChainId, EntryId, Signer};
use myko_journal::{Journal, JournalError};

use super::{Stage, Walk};
use crate::node::Node;

/// The entries to list of each chain.
type Tips = BTreeMap<ChainId, BTreeSet<EntryId>>;

/// The ask that follows on a page, and the chains that the page gave of.
#[derive(Debug, Clone)]
pub(super) struct Next {
    ask: Ask,
    given: BTreeSet<ChainId>,
}

impl Next {
    pub(super) fn into_ask(self) -> Ask {
        self.ask
    }
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// The ask that comes after `ask` once all of `given` is held, which is
    /// what a page with more behind it gave, in its order. `None` when no ask
    /// follows on it by itself.
    pub(super) fn following(&self, ask: &Ask, given: &[EntryId]) -> Option<Next> {
        let Ask::Entries {
            root,
            bare,
            after,
            until,
            tips,
            parts,
        } = ask
        else {
            return None;
        };
        let mut listed = Tips::new();
        for (chain, id) in tips {
            listed.entry(*chain).or_default().insert(*id);
        }
        let mut chains = BTreeSet::new();
        let mut open = None;
        for id in given {
            // NOTE(ts): the foundings of an owner are of another root.
            let Some(kept) = self.engine.kept(id).filter(|kept| kept.root == *root) else {
                continue;
            };
            let ends = listed.entry(kept.chain).or_default();
            if let Some(before) = kept.before {
                ends.remove(&before);
            }
            ends.insert(kept.id);
            chains.insert(kept.chain);
            open = Some(kept.chain);
        }
        let open = open?;
        // NOTE(ts): an asker that lacked the foundings goes past no chain.
        let past = if *bare {
            None
        } else {
            listed.range(..open).next_back().map(|(chain, _)| *chain)
        };
        let after = past.max(*after);
        listed.retain(|chain, _| Some(*chain) > after);
        Some(Next {
            ask: Ask::Entries {
                root: *root,
                bare: false,
                after,
                until: *until,
                tips: listed
                    .iter()
                    .flat_map(|(chain, ids)| ids.iter().map(|id| (*chain, *id)))
                    .collect(),
                parts: parts.clone(),
            },
            given: chains,
        })
    }

    /// What this walk asks next when its source goes on by itself after the
    /// reply that was taken last. From now on the walk stands as if it had
    /// asked that. `None` when it has to ask for itself: it is somewhere else,
    /// or holds something else than what the source takes it to hold.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn ask_on(&self, walk: &mut Walk) -> Result<Option<Ask>, JournalError> {
        self.running()?;
        let Some(Next { ask, given }) = walk.next.take() else {
            return Ok(None);
        };
        let Ask::Entries {
            after, tips, parts, ..
        } = &ask
        else {
            return Ok(None);
        };
        let mut listed = Tips::new();
        for (chain, id) in tips {
            listed.entry(*chain).or_default().insert(*id);
        }
        // NOTE(ts): of a chain that it gives a source must have been told all
        // that is held. Else it could give the same again and again, and each
        // time the next ask would look like one that lists more.
        let is_told = |chain: &ChainId| {
            Some(*chain) <= *after
                || listed.get(chain).cloned().unwrap_or_default() == self.to_list(walk, chain)
        };
        let is_so = walk.stage == Stage::Entries
            && walk.after == *after
            && self.engine.owner(&walk.root).is_ok()
            && *parts == self.walks.asked_parts(&walk.root)
            && given.iter().all(is_told);
        if !is_so {
            return Ok(None);
        }
        walk.bare = false;
        walk.tips = listed;
        Ok(Some(ask))
    }
}
