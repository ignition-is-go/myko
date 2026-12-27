//! What comes after a page, so that a source can go on without being asked.
//!
//! Both ends work it out, each from the ask before and from what the page gave.
//! So an asker that took all of a page has asked for the next one already, and
//! one that did not finds out before it takes another.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{Ask, AskCursor, ChainId, EntryId, Root, Sequence, Signer};
use myko_journal::{Journal, JournalError};

use super::{Stage, Walk};
use crate::node::Node;

/// The entries that an asker listed of each chain.
pub(super) type Tips = BTreeMap<ChainId, BTreeSet<EntryId>>;

/// The same while they are read.
#[derive(Debug, Default)]
pub(super) struct Listing {
    pub(super) tips: Tips,
    /// The last one before a fork of each chain.
    last: BTreeMap<ChainId, (Sequence, EntryId)>,
}

/// What an asker asks next, if its source goes on by itself.
#[derive(Debug)]
pub(super) struct Next {
    after: Option<ChainId>,
    tips: Tips,
    /// The chains that the page gave of.
    given: BTreeSet<ChainId>,
    digest: [u8; 32],
}

/// What a source keeps of an ask, to go on with its answer by itself.
///
/// Of what the asker listed it is only what this node holds, and of a chain
/// without a fork only the last entry. So it takes no more than what this node
/// has and the bytes of the parts, and to go on costs what the next page is
/// about, however long the ask was.
#[derive(Debug, Clone)]
pub struct Onward {
    pub(super) root: Root,
    /// The asker lacks the foundings of the root.
    pub(super) bare: bool,
    pub(super) after: Option<ChainId>,
    pub(super) until: Option<ChainId>,
    /// A chain without an entry here is one that the asker listed only unknown
    /// ones of.
    pub(super) tips: Tips,
    /// Bytes of the ask that hold the parts.
    pub(super) body: Vec<u8>,
    /// Where they begin in it.
    pub(super) parts: AskCursor,
    /// The bytes that the parts take.
    pub(super) parts_size: usize,
    pub(super) digest: [u8; 32],
}

impl Onward {
    #[must_use]
    pub const fn root(&self) -> &Root {
        &self.root
    }

    /// What names the ask that is answered next. It is the same as
    /// [`Node::ask_on`] gives an asker that has the same in mind.
    #[must_use]
    pub const fn digest(&self) -> [u8; 32] {
        self.digest
    }
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Lists the entries of a page that this node holds under `root` in place of
    /// those before them. Answers the ends that they have by themselves, and the
    /// chain of the last one. `None` when there is none.
    fn list_given(
        &self,
        root: &Root,
        given: &[EntryId],
        listed: &mut Tips,
    ) -> Option<(Tips, ChainId)> {
        let mut ends = Tips::new();
        let mut open = None;
        for id in given {
            // NOTE(ts): the foundings of an owner are of another root.
            let Some(kept) = self.engine.kept(id).filter(|kept| kept.root == *root) else {
                continue;
            };
            for all in [&mut *listed, &mut ends] {
                let of = all.entry(kept.chain).or_default();
                if let Some(before) = kept.before {
                    of.remove(&before);
                }
                of.insert(kept.id);
            }
            open = Some(kept.chain);
        }
        open.map(|open| (ends, open))
    }

    /// What `walk` asks once all of `given` is held, which is what a page with
    /// more behind it gave, in its order. `None` when nothing follows on it by
    /// itself.
    pub(super) fn following(&self, walk: &Walk, given: &[EntryId]) -> Option<Next> {
        let mut tips = walk.tips.clone();
        let (ends, open) = self.list_given(&walk.root, given, &mut tips)?;
        // NOTE(ts): an asker that lacked the foundings goes past no chain.
        let past = if walk.bare {
            None
        } else {
            tips.range(..open).next_back().map(|(chain, _)| *chain)
        };
        let after = past.max(walk.after);
        tips.retain(|chain, _| Some(*chain) > after);
        Some(Next {
            after,
            tips,
            digest: Ask::digest_after(&walk.digest, &ends),
            given: ends.into_keys().collect(),
        })
    }

    /// The same at the source. The page gave all that there is of the chains up
    /// to `passed`, and took `sent` bytes. What was listed of those is still to
    /// be dropped.
    pub(super) fn onward(
        &self,
        mut on: Onward,
        given: &[EntryId],
        passed: Option<ChainId>,
        sent: usize,
    ) -> Option<Onward> {
        // NOTE(ts): each page is judged by all of the parts. Whoever names more
        // of them than a page has bytes asks for each page.
        if on.parts_size > sent {
            return None;
        }
        let (ends, _) = self.list_given(&on.root, given, &mut on.tips)?;
        on.digest = Ask::digest_after(&on.digest, &ends);
        on.bare = false;
        on.after = passed.max(on.after);
        Some(on)
    }

    /// Notes that an asker listed `id` of `chain`, as far as that says something
    /// here: when this node speaks of the chain, and holds the entry past a fork
    /// or as the last one before it.
    ///
    /// `own` is its own chain, as far as it is one that it speaks of.
    pub(super) fn note_listed(
        &self,
        (root, own): (&Root, Option<ChainId>),
        listed: &mut Listing,
        chain: ChainId,
        id: EntryId,
    ) {
        if !self.tells(root, &chain) && Some(chain) != own {
            return;
        }
        let ids = listed.tips.entry(chain).or_default();
        let Some(kept) = self.engine.kept(&id).filter(|_| self.holds(&chain, &id)) else {
            return;
        };
        let fork = self.engine.fork_point(&chain);
        if fork.is_none_or(|fork| kept.number < fork) {
            let last = listed.last.entry(chain).or_insert((kept.number, id));
            if last.0 > kept.number {
                return;
            }
            ids.remove(&last.1);
            *last = (kept.number, id);
        }
        ids.insert(id);
    }

    /// Whether this walk asks something next that its source can answer by
    /// itself after the reply that was taken last, and what names that. From
    /// now on the walk stands as if it had asked it. `None` when it has to ask
    /// for itself: it is somewhere else, or holds something else than what the
    /// source takes it to hold.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn ask_on(&self, walk: &mut Walk) -> Result<Option<[u8; 32]>, JournalError> {
        self.running()?;
        let Some(next) = walk.next.take() else {
            return Ok(None);
        };
        // NOTE(ts): of a chain that it gives a source must have been told all
        // that is held. Else it could give the same again and again, and each
        // time the next ask would look like one that lists more.
        let is_told = |chain: &ChainId| {
            Some(*chain) <= next.after
                || next.tips.get(chain).cloned().unwrap_or_default() == self.to_list(walk, chain)
        };
        let is_so = walk.stage == Stage::Entries
            && walk.after == next.after
            && self.engine.owner(&walk.root).is_ok()
            && walk.parts == self.walks.asked_parts(&walk.root)
            && next.given.iter().all(is_told);
        if !is_so {
            return Ok(None);
        }
        walk.bare = false;
        walk.tips = next.tips;
        walk.digest = next.digest;
        Ok(Some(next.digest))
    }
}
