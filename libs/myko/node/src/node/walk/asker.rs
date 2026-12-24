//! What a node asks for, and what it does with a reply.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use myko_entry::{
    Ask, ChainHead, ChainId, Content, Digest, Edit, EntityRef, EntryId, Extent, Part, PublicKey,
    Reply, Root, Seen, Sequence, Signer, Subject, Unverified, Wanted, encode_refs, members_digest,
};
use myko_journal::{Journal, JournalError, Note, Record};

use super::{
    BATCH, EXTENT, GIVEN, Held, ID_BYTES, MEMBERS, MISSED, Name, Stage, Taken, WANTS, Walk,
    at_major, change_of, extents_of, is_of, note_key, notes_of,
};
use crate::{
    node::{Draft, Node, WriteError},
    standing::Kept,
    verdict::{Awaiting, Refusal, Verdict},
};

/// One part an asker asks for, with how far it knows it.
struct Span<'a> {
    part: Part,
    extent: &'a Extent,
    members: Option<Digest>,
    joining: bool,
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// The parts of `root` this node copies.
    pub fn wants(&self, root: &Root) -> impl Iterator<Item = &Part> {
        self.walks.wants.get(root).into_iter().flatten()
    }

    /// Has this node copy these parts of `root` and no others. With no part
    /// it keeps what it is handed under `root` and asks for nothing. Before
    /// the first call it keeps nothing under a root that it did not found.
    ///
    /// The next walk fetches what a wider set lacks. A narrower one drops the
    /// content of what is outside, and keeps every header, so chains,
    /// receipts and forks are checked as before. It keeps the content of
    /// every entry that no source on the owner's list is known to hold.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails.
    pub fn want(
        &mut self,
        root: Root,
        parts: impl IntoIterator<Item = Part>,
    ) -> Result<(), JournalError> {
        let wants: BTreeSet<_> = parts
            .into_iter()
            .map(|part| part.plain())
            .filter(|part| *part != Part::Evidence)
            .collect();
        let mut new: BTreeMap<Part, Held> = BTreeMap::new();
        for part in wants.iter().chain([&Part::Evidence]) {
            if self.walks.parts(&root).any(|(held, _)| held == part) {
                continue;
            }
            // A piece of a part this node copies is known as far as that is.
            let wider = self
                .walks
                .parts(&root)
                .find(|(held, _)| part.is_within(held) && self.walks.is_wanted(&root, held));
            let held = wider.map_or_else(Held::default, |(_, wider)| Held {
                extent: wider.extent.clone(),
                members: match part {
                    Part::Under(start) => self.tree.under(root, start).these.clone(),
                    _ => BTreeSet::new(),
                },
                ..Held::default()
            });
            new.insert(part.clone(), held);
        }
        self.walks.held.entry(root).or_default().extend(new);
        self.walks.wants.insert(root, wants.clone());
        let mut notes = vec![(note_key(&root, WANTS, None), Some(Part::encode_all(&wants)))];
        for (part, held) in self.walks.parts(&root) {
            notes.extend(notes_of(&root, part, held));
        }
        self.journal.note(notes)?;
        self.narrow(root)
    }

    /// Finishes every narrowing that a stop cut short.
    pub(in crate::node) fn finish_narrowing(&mut self) -> Result<(), JournalError> {
        let roots: Vec<_> = self.walks.held.keys().copied().collect();
        for root in roots {
            self.narrow(root)?;
        }
        Ok(())
    }

    /// Drops the content this node copied under `root` and no longer wants.
    ///
    /// What is noted first is enough to go on after a stop: a part that is
    /// kept and not wanted, or an entity that is leaving, still has content
    /// to drop.
    fn narrow(&mut self, root: Root) -> Result<(), JournalError> {
        let mut dropped = Vec::new();
        let mut gone: BTreeSet<EntryId> = BTreeSet::new();
        let live = |part: &Part| self.walks.is_wanted(&root, part);
        let is_kept = |kept: &Kept| {
            self.walks
                .parts(&root)
                .filter(|(part, _)| live(part))
                .any(|(part, held)| {
                    let coming = held.batch.as_ref().map(|(these, _)| these);
                    is_of(kept, part, &held.members)
                        || [Some(&held.joining), coming]
                            .into_iter()
                            .flatten()
                            .any(|these| is_of(kept, &Part::These(these.clone()), these))
                })
        };
        for (part, held) in self.walks.parts(&root) {
            let going = if live(part) {
                if held.leaving.is_empty() {
                    continue;
                }
                Part::These(held.leaving.clone())
            } else {
                dropped.push(part.clone());
                part.clone()
            };
            for chain in self.engine.rooted(&root) {
                let Some(floor) = self.floor(chain, &held.extent) else {
                    continue;
                };
                gone.extend(
                    self.walks
                        .line_of(&self.engine, &root, &going, &held.members, *chain, None)
                        .take_while(|(number, _)| *number <= floor)
                        .filter_map(|(_, id)| self.engine.kept(&id))
                        .filter(|kept| {
                            !is_kept(kept)
                                && change_of(kept).is_some_and(|change| {
                                    !Content::Change(Box::new(change.clone())).is_open_evidence()
                                })
                        })
                        .map(|kept| kept.id),
                );
            }
        }
        if dropped.is_empty()
            && self
                .walks
                .parts(&root)
                .all(|(_, held)| held.leaving.is_empty())
        {
            return Ok(());
        }
        self.explain(&root, &gone)?;
        self.shed(&gone)?;
        let held = self.walks.held.entry(root).or_default();
        let mut notes = Vec::new();
        for part in &dropped {
            held.remove(part);
            notes.extend(
                [EXTENT, BATCH, MEMBERS].map(|kind| (note_key(&root, kind, Some(part)), None)),
            );
        }
        for (part, held) in held {
            if !held.leaving.is_empty() {
                held.leaving.clear();
                notes.extend(notes_of(&root, part, held));
            }
        }
        self.journal.note(notes)
    }

    /// Notes, for every part that stays, that these entries are outside. This
    /// node still holds them whole, so it knows.
    fn explain(&mut self, root: &Root, ids: &BTreeSet<EntryId>) -> Result<(), JournalError> {
        let mut found: Vec<(Part, bool, EntryId)> = Vec::new();
        for (part, held) in self.walks.parts(root) {
            for (batch, extent) in [
                (false, Some(&held.extent)),
                (true, held.batch.as_ref().map(|(_, extent)| extent)),
            ] {
                let Some(extent) = extent else { continue };
                found.extend(
                    ids.iter()
                        .filter_map(|id| self.engine.kept(id))
                        .filter(|kept| !self.explains(extent, &kept.chain, kept.number, &kept.id))
                        .map(|kept| (part.clone(), batch, kept.id)),
                );
            }
        }
        let held = self.walks.held.entry(*root).or_default();
        let mut changed = BTreeSet::new();
        for (part, batch, id) in found {
            if let Some(held) = held.get_mut(&part) {
                let extent = match held.batch.as_mut().filter(|_| batch) {
                    Some((_, extent)) => extent,
                    None => &mut held.extent,
                };
                extent.outside.insert(id);
                changed.insert(part);
            }
        }
        self.save(root, &changed, extents_of)
    }

    fn save(
        &mut self,
        root: &Root,
        parts: &BTreeSet<Part>,
        notes: fn(&Root, &Part, &Held) -> Vec<Note>,
    ) -> Result<(), JournalError> {
        let notes: Vec<_> = self
            .walks
            .parts(root)
            .filter(|(part, _)| parts.contains(*part))
            .flat_map(|(part, held)| notes(root, part, held))
            .collect();
        if notes.is_empty() {
            return Ok(());
        }
        self.journal.note(notes)
    }

    /// Drops the content of these changes and keeps their headers.
    fn shed(&mut self, ids: &BTreeSet<EntryId>) -> Result<(), JournalError> {
        let mut moves = Vec::new();
        for id in ids {
            if let Some(kept) = self.engine.kept(id) {
                self.walks.unlist(kept);
            }
            moves.extend(self.engine.shed(id));
            self.refused.remove(id);
        }
        let mut batch = Vec::new();
        for id in ids {
            if let (Some(record), Some(standing)) =
                (self.journal.entry(id)?, self.engine.standing(id))
            {
                batch.push(Record::new(record.durable().clone(), standing.shelf()).withhold());
            }
        }
        if !batch.is_empty() {
            self.journal.shed(batch.clone())?;
        }
        self.reindex(&batch);
        moves.retain(|(id, _)| !ids.contains(id));
        self.commit(None, moves)
    }

    /// Starts a walk of what this node wants of `root` from the node that
    /// signs with `source`. The connection must have proved that key.
    #[must_use]
    pub fn walk(&self, root: Root, source: PublicKey) -> Walk {
        Walk {
            root,
            source,
            stage: if self.walks.wants.get(&root).is_none_or(BTreeSet::is_empty) {
                Stage::Done
            } else {
                Stage::Entries
            },
            known: BTreeMap::new(),
            shared: BTreeMap::new(),
            missed: false,
            stored: false,
            refreshed: BTreeSet::new(),
            queue: Vec::new(),
            listing: BTreeSet::new(),
            named: Vec::new(),
            after: None,
            space: 0,
        }
    }

    /// The parts this node copies of `root`, with how far it knows each.
    fn spans(&self, root: &Root) -> Vec<Span<'_>> {
        self.walks
            .parts(root)
            .filter(|(part, _)| self.walks.is_wanted(root, part))
            .flat_map(|(part, held)| {
                held.spans(part).map(|(part, extent)| {
                    let is_under = matches!(part, Part::Under(_));
                    Span {
                        members: is_under.then(|| members_digest(&held.found())),
                        joining: is_under && !held.is_settled(),
                        part,
                        extent,
                    }
                })
            })
            .collect()
    }

    fn wanted(&self, root: &Root, span: Span<'_>) -> Wanted {
        let mut behind = Vec::new();
        let mut ahead = Vec::new();
        for chain in self.engine.rooted(root) {
            let front = self.front(chain, span.extent);
            if front < self.last_unforked(chain) {
                behind.push((*chain, front));
            }
            if front.is_some() {
                ahead.push((*chain, front));
            }
        }
        let rest = behind.len() <= ahead.len();
        Wanted {
            part: span.part,
            members: span.members,
            joining: span.joining,
            rest,
            upto: if rest { behind } else { ahead },
        }
    }

    /// The next thing to ask the source, for a reply of about `space` bytes of
    /// entries. `None` when the walk is done.
    pub fn ask(&self, walk: &mut Walk, space: usize) -> Option<Vec<u8>> {
        walk.space = space;
        let root = walk.root;
        let ask = match walk.stage {
            Stage::Done => return None,
            Stage::Entries => {
                let believed = self.engine.lists(&root, &walk.source);
                let bare = self.engine.owner(&root).is_err();
                let mut tips = Vec::new();
                for chain in self.engine.rooted(&root) {
                    let known = walk.known.get(chain);
                    let mut ids: BTreeSet<_> = known
                        .map_or_else(|| self.engine.tips(chain), Vec::clone)
                        .into_iter()
                        .collect();
                    ids.extend(self.newest_shared(walk, chain));
                    tips.extend(ids.into_iter().map(|id| (*chain, id)));
                }
                Ask::Entries {
                    root,
                    bare,
                    tips,
                    parts: self
                        .spans(&root)
                        .into_iter()
                        .map(|span| {
                            // NOTE(ts): what a source that is not believed
                            // gives leaves a part as unsure as it was, so it
                            // would give it again on every walk. It is asked
                            // by id for what is lacking instead.
                            if believed || bare {
                                self.wanted(&root, span)
                            } else {
                                Wanted {
                                    part: span.part,
                                    members: span.members,
                                    joining: span.joining,
                                    rest: true,
                                    upto: Vec::new(),
                                }
                            }
                        })
                        .collect(),
                }
            }
            Stage::Members => Ask::Members {
                root,
                start: walk.queue.last()?.clone(),
                after: walk.listing.last().cloned(),
            },
            Stage::Named => {
                walk.named = self.names(&root, walk.after, space);
                if walk.named.is_empty() {
                    walk.stage = Stage::Done;
                    return None;
                }
                let ids = |rests: bool| {
                    walk.named
                        .iter()
                        .filter(|name| name.rests == rests)
                        .map(|name| name.entry)
                        .collect()
                };
                Ask::Named {
                    root,
                    parts: self
                        .spans(&root)
                        .into_iter()
                        .map(|span| (span.part, span.members))
                        .collect(),
                    lacks: ids(false),
                    rests: ids(true),
                }
            }
        };
        Some(ask.encode())
    }

    /// The entries to name to a source, past `after`: the headers that some
    /// part does not explain, then the changes that wait for what they rest
    /// on.
    fn names(&self, root: &Root, after: Option<Name>, space: usize) -> Vec<Name> {
        let spans = self.spans(root);
        let limit = space.checked_div(ID_BYTES).unwrap_or(1).max(1);
        let lacks = self.engine.rooted(root).flat_map(|chain| {
            let least = spans
                .iter()
                .map(|span| self.floor(chain, span.extent))
                .min()
                .flatten();
            let spans = &spans;
            self.engine
                .withheld(chain, least)
                .filter(move |(number, id)| {
                    spans
                        .iter()
                        .any(|span| !self.explains(span.extent, chain, *number, id))
                })
                .map(|(number, entry)| Name {
                    rests: false,
                    chain: *chain,
                    number,
                    entry,
                })
        });
        let members: BTreeSet<_> = self
            .walks
            .parts(root)
            .flat_map(|(_, held)| &held.members)
            .cloned()
            .collect();
        let rests = self.engine.rooted(root).flat_map(|chain| {
            let mut waiting: Vec<_> = self
                .engine
                .unjudged(chain)
                .filter_map(|id| self.engine.kept(id))
                .filter(|kept| {
                    change_of(kept).is_some()
                        && self.engine.is_linked(&kept.id)
                        && waits_for_basis(
                            self.engine
                                .standing(&kept.id)
                                .map(|now| now.verdict)
                                .as_ref(),
                        )
                        && spans.iter().any(|span| is_of(kept, &span.part, &members))
                })
                .map(|kept| Name {
                    rests: true,
                    chain: *chain,
                    number: kept.number,
                    entry: kept.id,
                })
                .collect();
            waiting.sort_unstable();
            waiting
        });
        lacks
            .chain(rests)
            .filter(|name| Some(*name) > after)
            .take(limit)
            .collect()
    }

    /// Takes a reply to what [`Node::ask`] last gave for this walk.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails. A reply that is malformed, or
    /// that gets this node no further, ends the walk and is no error.
    pub fn take_reply(
        &mut self,
        walk: &mut Walk,
        reply: &[u8],
    ) -> Result<Vec<Taken>, JournalError> {
        match (walk.stage, Reply::decode(reply)) {
            (Stage::Entries, Ok(reply @ Reply::Entries { .. })) => self.take_page(walk, reply),
            (Stage::Members, Ok(Reply::Members { members, more })) => {
                self.take_members(walk, members, more)?;
                Ok(Vec::new())
            }
            (Stage::Named, Ok(reply @ Reply::Named { .. })) => self.take_named(walk, reply),
            _ => {
                walk.stage = Stage::Done;
                Ok(Vec::new())
            }
        }
    }

    fn take_page(&mut self, walk: &mut Walk, reply: Reply) -> Result<Vec<Taken>, JournalError> {
        let Reply::Entries {
            entries,
            whole,
            upto,
            moved,
            heads,
            more,
        } = reply
        else {
            return Ok(Vec::new());
        };
        let (taken, mut further) = self.take_entries(walk, &entries)?;
        further |= self.note_shared(walk, &taken);
        let believed = self.engine.lists(&walk.root, &walk.source);
        if believed {
            further |= self.note_upto(&walk.root, &whole, &upto)?;
            for start in moved {
                let part = Part::Under(start.clone());
                if self.walks.parts(&walk.root).any(|(held, _)| *held == part)
                    && walk.refreshed.insert(start.clone())
                {
                    walk.queue.push(start);
                }
            }
        }
        if !walk.queue.is_empty() {
            walk.listing.clear();
            walk.stage = Stage::Members;
            return Ok(taken);
        }
        if more {
            if !further {
                walk.stage = Stage::Done;
            }
            return Ok(taken);
        }
        let mut again = false;
        for head in heads {
            let known = match walk.known.get(&head.chain) {
                None if self.engine.is_linked(&head.entry) => {
                    let mut known = self.engine.tips(&head.chain);
                    known.push(head.entry);
                    known
                }
                None => self.further_back(&head.chain),
                // The two chains differ from their first entry on.
                Some(known) if !known.is_empty() => Vec::new(),
                Some(_) => continue,
            };
            walk.known.insert(head.chain, known);
            again = true;
        }
        // NOTE(ts): what was stored since may name the signer of an entry this
        // node did not keep. Every new round needs an entry newly stored.
        if std::mem::take(&mut walk.missed) && std::mem::take(&mut walk.stored) {
            again = true;
        }
        if !again && believed {
            again = self.settle(&walk.root, &whole, walk.space)?;
        }
        if !again {
            walk.stage = Stage::Named;
        }
        Ok(taken)
    }

    fn take_members(
        &mut self,
        walk: &mut Walk,
        members: Vec<EntityRef>,
        more: bool,
    ) -> Result<(), JournalError> {
        let last = walk.listing.last().cloned();
        let new: Vec<_> = members
            .into_iter()
            .map(|one| one.plain())
            .filter(|one| Some(one) > last.as_ref())
            .collect();
        let further = !new.is_empty();
        walk.listing.extend(new);
        if more && further {
            return Ok(());
        }
        if let Some(start) = walk.queue.pop() {
            let found = std::mem::take(&mut walk.listing);
            if !more {
                self.note_members(&walk.root, start, found, walk.space)?;
            }
        }
        if walk.queue.is_empty() {
            walk.stage = Stage::Entries;
        }
        Ok(())
    }

    fn take_named(&mut self, walk: &mut Walk, reply: Reply) -> Result<Vec<Taken>, JournalError> {
        let Reply::Named {
            entries,
            of,
            outside,
            done,
        } = reply
        else {
            return Ok(Vec::new());
        };
        let (taken, _) = self.take_entries(walk, &entries)?;
        if self.engine.lists(&walk.root, &walk.source) {
            let named: BTreeSet<_> = walk.named.iter().map(|name| name.entry).collect();
            let outside: Vec<_> = outside
                .into_iter()
                .filter(|id| named.contains(id))
                .collect();
            self.note_outside(&walk.root, &of, &outside)?;
        }
        // NOTE(ts): the walk goes over the names once, whatever the
        // source says, so it ends.
        let done = usize::try_from(done).unwrap_or(usize::MAX);
        let last = done.min(walk.named.len()).checked_sub(1);
        match last.and_then(|last| walk.named.get(last)) {
            Some(last) => walk.after = Some(*last),
            None => walk.stage = Stage::Done,
        }
        Ok(taken)
    }

    /// Takes the entries of a reply. Answers how each stands, and whether any
    /// was new.
    fn take_entries(
        &mut self,
        walk: &mut Walk,
        entries: &[Vec<u8>],
    ) -> Result<(Vec<Taken>, bool), JournalError> {
        let root = &walk.root.clone();
        let mut all = Vec::new();
        let mut further = false;
        for bytes in entries {
            let Ok(unverified) = Unverified::decode(bytes) else {
                continue;
            };
            let header = unverified.header();
            let (entry, chain, number) = (header.id(), header.chain(), header.number());
            let under = header
                .opening()
                .or_else(|| self.engine.opening(&chain))
                .map(|(_, under)| under);
            let believed = self.engine.lists(root, &walk.source);
            let head = number.map(|number| ChainHead {
                chain,
                number,
                entry,
            });
            if under.is_none()
                && believed
                && let Some(head) = head
            {
                // It comes after one that this node did not keep.
                self.note_missed(root, head)?;
                walk.missed = true;
            }
            // NOTE(ts): a source gives entries of the root asked for, and the
            // foundings that something held waits for. A node that took
            // anything else could be made to store what it never asked for.
            if under != Some(*root)
                && !header
                    .founds()
                    .is_some_and(|founded| self.engine.awaits_founding(&founded))
            {
                continue;
            }
            // NOTE(ts): noted before the entry is stored, so a node that stops
            // in between knows too much of the chain and never too little.
            if under == Some(*root) && believed {
                self.note_given(root, chain)?;
            }
            let was = self.engine.kept(&entry).map(Kept::is_full);
            let verdict = self.receive(bytes)?;
            let is = self.engine.kept(&entry).map(Kept::is_full);
            if is != was {
                further = true;
                walk.stored = true;
            }
            let is_sound = !matches!(
                verdict,
                Verdict::Refused(Refusal::Malformed(_) | Refusal::Unsound(_))
            );
            if is.is_none()
                && believed
                && is_sound
                && let Some(head) = head
            {
                self.note_missed(root, head)?;
                walk.missed = true;
            }
            all.push(Taken {
                entry,
                chain,
                number,
                verdict,
            });
        }
        Ok((all, further))
    }

    /// Notes a chain that a source that is believed gives an entry of.
    fn note_given(&mut self, root: &Root, chain: ChainId) -> Result<(), JournalError> {
        if self.walks.given.entry(*root).or_default().insert(chain) {
            let mut key = note_key(root, GIVEN, None);
            key.extend(chain.to_string().into_bytes());
            self.journal.note(vec![(key, Some(Vec::new()))])?;
        }
        Ok(())
    }

    /// Notes an entry that a source that is believed gave and that this node
    /// did not keep. A part is not whole until it is held.
    fn note_missed(&mut self, root: &Root, head: ChainHead) -> Result<(), JournalError> {
        let missed = self.walks.missed.entry(*root).or_default();
        if missed
            .get(&head.chain)
            .is_some_and(|was| was.number >= head.number)
        {
            return Ok(());
        }
        missed.insert(head.chain, head);
        let mut key = note_key(root, MISSED, None);
        key.extend(head.chain.to_string().into_bytes());
        let value = Extent {
            upto: BTreeMap::from([(head.chain, head.number)]),
            outside: BTreeSet::from([head.entry]),
            ..Extent::default()
        };
        self.journal.note(vec![(key, Some(value.encode()))])
    }

    /// Notes how far a source that is believed gave everything of the parts
    /// it holds whole. Answers whether that is further than before.
    fn note_upto(
        &mut self,
        root: &Root,
        whole: &[Part],
        upto: &[ChainHead],
    ) -> Result<bool, JournalError> {
        let sure: Vec<_> = upto
            .iter()
            .filter(|head| {
                let missed = self.walks.missed.get(root);
                self.engine.last(&head.chain).is_none()
                    && missed.is_none_or(|missed| !missed.contains_key(&head.chain))
                    || self.engine.is_linked(&head.entry)
                        && self.engine.kept(&head.entry).is_some_and(|kept| {
                            (kept.chain, kept.number) == (head.chain, head.number)
                        })
            })
            .collect();
        let mut changed = BTreeSet::new();
        for (part, held) in self.walks.held.entry(*root).or_default() {
            let whole_batch = |these: &BTreeSet<EntityRef>| {
                whole
                    .iter()
                    .any(|part| matches!(part, Part::These(one) if one == these))
            };
            let batch = held
                .batch
                .as_mut()
                .filter(|(these, _)| whole_batch(these))
                .map(|(_, extent)| extent);
            let extent = whole.contains(part).then_some(&mut held.extent);
            for extent in [extent, batch].into_iter().flatten() {
                for head in &sure {
                    let was = extent.upto.get(&head.chain).copied();
                    if was < Some(head.number) {
                        extent.upto.insert(head.chain, head.number);
                        changed.insert(part.clone());
                    }
                }
            }
        }
        self.save(root, &changed, extents_of)?;
        Ok(!changed.is_empty())
    }

    fn note_outside(
        &mut self,
        root: &Root,
        of: &[Part],
        outside: &[EntryId],
    ) -> Result<(), JournalError> {
        let mut changed = BTreeSet::new();
        for (part, held) in self.walks.held.entry(*root).or_default() {
            if of.contains(part) {
                held.extent.outside.extend(outside);
                changed.insert(part.clone());
            }
            if let Some((these, extent)) = &mut held.batch
                && of
                    .iter()
                    .any(|part| matches!(part, Part::These(one) if one == these))
            {
                extent.outside.extend(outside);
                changed.insert(part.clone());
            }
        }
        if outside.is_empty() {
            return Ok(());
        }
        self.tidy(root, &changed);
        self.save(root, &changed, extents_of)
    }

    /// Forgets the ids outside a part that its numbers explain as well.
    fn tidy(&mut self, root: &Root, parts: &BTreeSet<Part>) {
        let mut spare: Vec<(Part, EntryId)> = Vec::new();
        for (part, held) in self
            .walks
            .parts(root)
            .filter(|(part, _)| parts.contains(*part))
        {
            for id in &held.extent.outside {
                let explained = self.engine.kept(id).is_some_and(|kept| {
                    kept.is_full() || Some(kept.number) <= self.floor(&kept.chain, &held.extent)
                });
                if explained {
                    spare.push((part.clone(), *id));
                }
            }
        }
        let held = self.walks.held.entry(*root).or_default();
        for (part, id) in spare {
            if let Some(held) = held.get_mut(&part) {
                held.extent.outside.remove(&id);
            }
        }
    }

    /// Notes that a source that is believed was walked to its end. Answers
    /// whether there is more to ask it, for members that are still to come.
    fn settle(&mut self, root: &Root, whole: &[Part], space: usize) -> Result<bool, JournalError> {
        let mut changed = BTreeSet::new();
        let mut again = false;
        let wants = self.walks.wants.get(root).cloned().unwrap_or_default();
        let held = self.walks.held.entry(*root).or_default();
        for (part, held) in &mut *held {
            if !whole.contains(part) {
                continue;
            }
            if !held.extent.walked {
                held.extent.walked = true;
                changed.insert(part.clone());
            }
            let joined = held.batch.take_if(|(these, _)| {
                whole
                    .iter()
                    .any(|part| matches!(part, Part::These(one) if one == these))
            });
            if let Some((these, extent)) = joined {
                held.join(these, &extent);
                held.next_batch(space);
                again |= held.batch.is_some();
                changed.insert(part.clone());
            }
        }
        // A part that a wanted one covers is no longer of use on its own.
        let covered: Vec<_> = held
            .keys()
            .filter(|part| {
                **part != Part::Evidence
                    && !wants.contains(*part)
                    && whole
                        .iter()
                        .any(|whole| wants.contains(whole) && part.is_within(whole))
            })
            .cloned()
            .collect();
        for part in &covered {
            held.remove(part);
        }
        let gone: Vec<Note> = covered
            .iter()
            .flat_map(|part| {
                [EXTENT, BATCH, MEMBERS].map(|kind| (note_key(root, kind, Some(part)), None))
            })
            .collect();
        if !gone.is_empty() {
            self.journal.note(gone)?;
        }
        self.tidy(root, &changed);
        self.save(root, &changed, notes_of)?;
        Ok(again)
    }

    /// Notes what a source that is believed finds contained in `start`.
    fn note_members(
        &mut self,
        root: &Root,
        start: EntityRef,
        found: BTreeSet<EntityRef>,
        space: usize,
    ) -> Result<(), JournalError> {
        let part = Part::Under(start);
        let Some(held) = self.walks.held.entry(*root).or_default().get_mut(&part) else {
            return Ok(());
        };
        if held.members.is_empty() && held.is_settled() && !held.extent.walked {
            // NOTE(ts): what was noted as outside was outside of a part with
            // nothing in it.
            held.members = found;
            held.extent = Extent::default();
        } else {
            let mut old = std::mem::take(&mut held.members);
            held.members = old.intersection(&found).cloned().collect();
            if let Some((these, extent)) = held.batch.take() {
                let stay: BTreeSet<_> = these.intersection(&found).cloned().collect();
                old.extend(these);
                if !stay.is_empty() {
                    held.batch = Some((stay, extent));
                }
            }
            old.append(&mut held.joining);
            held.joining = found
                .iter()
                .filter(|one| {
                    let coming = held
                        .batch
                        .as_ref()
                        .is_some_and(|(these, _)| these.contains(*one));
                    !held.members.contains(*one) && !coming
                })
                .cloned()
                .collect();
            held.leaving.extend(old.difference(&found).cloned());
            held.leaving.retain(|one| !found.contains(one));
            held.next_batch(space);
        }
        self.save(root, &BTreeSet::from([part]), notes_of)?;
        self.narrow(*root)
    }

    /// Notes what a source gave of a chain that is forked or of which it knew
    /// none of the newest. Answers whether any was not noted before.
    ///
    /// A source that lacks the end of one branch gives that branch from the
    /// fork on, and one reply can hold only entries this node has. The next
    /// ask lists them, so the source goes on after them.
    fn note_shared(&self, walk: &mut Walk, taken: &[Taken]) -> bool {
        let mut further = false;
        for one in taken {
            let is_apart =
                walk.known.contains_key(&one.chain) || self.engine.fork_point(&one.chain).is_some();
            if is_apart && self.engine.is_linked(&one.entry) {
                further |= walk.shared.entry(one.chain).or_default().insert(one.entry);
            }
        }
        further
    }

    /// The shared entries of `chain` that no other shared one comes after.
    fn newest_shared(&self, walk: &Walk, chain: &ChainId) -> BTreeSet<EntryId> {
        let mut newest = walk.shared.get(chain).cloned().unwrap_or_default();
        for id in walk.shared.get(chain).into_iter().flatten() {
            if let Some(before) = self.engine.kept(id).and_then(|kept| kept.before) {
                newest.remove(&before);
            }
        }
        newest
    }

    /// Entries of `chain` further and further back, for a source that knows
    /// none of the newest. The steps double, so a source that shares any part
    /// of the chain gives at most about twice what is missing.
    fn further_back(&self, chain: &ChainId) -> Vec<EntryId> {
        let mut found = self.engine.tips(chain);
        let mut step = 1_u64;
        let mut at = self.engine.last(chain).map(|head| head.number);
        while let Some(number) = at {
            found.extend(self.engine.at(chain, number));
            at = number.get().checked_sub(step).and_then(Sequence::new);
            step = step.saturating_mul(2);
        }
        found.extend(self.engine.at(chain, Sequence::FIRST));
        found
    }
}

/// Whether an entry waits for what a source gives as its basis.
const fn waits_for_basis(verdict: Option<&Verdict>) -> bool {
    matches!(
        verdict,
        Some(
            Verdict::Pending(
                Awaiting::Statement(_)
                    | Awaiting::Grant(_)
                    | Awaiting::Founding(_)
                    | Awaiting::Naming(_)
            ) | Verdict::Refused(Refusal::NoAcceptance)
        )
    )
}

impl Held {
    /// Takes members whose history is held in. What is known of all members
    /// is what is known of both.
    fn join(&mut self, these: BTreeSet<EntityRef>, extent: &Extent) {
        self.members.extend(these);
        let mut upto = BTreeMap::new();
        for (chain, number) in &self.extent.upto {
            if let Some(other) = extent.upto.get(chain) {
                upto.insert(*chain, *number.min(other));
            }
        }
        self.extent.upto = upto;
        self.extent.outside.retain(|id| extent.outside.contains(id));
    }

    /// Takes as many of the members still to come as there is room to name,
    /// so an ask is no longer than the reply it wants.
    fn next_batch(&mut self, space: usize) {
        if self.batch.is_some() {
            return;
        }
        let mut left = space;
        let mut these = BTreeSet::new();
        while let Some(one) = self.joining.pop_first() {
            let size = encode_refs(&[&BTreeSet::from([one.clone()])]).len();
            if !these.is_empty() && size > left {
                self.joining.insert(one);
                break;
            }
            left = left.saturating_sub(size);
            these.insert(one);
        }
        if !these.is_empty() {
            self.batch = Some((these, Extent::default()));
        }
    }
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Removes every entity under `root` whose container was removed, at any
    /// depth, and answers with the entries that do.
    ///
    /// It acts only where this node knows both sides whole, and only on a
    /// node of the owner. A partial copy that sees a child without its
    /// container, or a container without its children, removes nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if an entry could not be written. Those before it
    /// stand, and a second sweep goes on from there.
    pub fn sweep(&mut self, root: Root) -> Result<Vec<myko_entry::Entry>, WriteError> {
        let mut swept = Vec::new();
        if !self.engine.lists(&root, &self.key()) {
            return Ok(swept);
        }
        let mut left: Vec<EntityRef> = self
            .tree
            .containers(root)
            .filter(|entity| self.is_removed(root, entity))
            .cloned()
            .collect();
        left.sort_by_key(|entity| Reverse(entity.clone()));
        while let Some(container) = left.pop() {
            if !self.is_whole(&root, &container) {
                continue;
            }
            let contents: Vec<_> = self.tree.contents(root, &container).cloned().collect();
            for entity in contents {
                let subject = Subject::Entity(entity.id.clone());
                let Some(at) = self.levels.of(&root, &entity.ty.package) else {
                    continue;
                };
                let ty = at_major(&entity.ty, at.level);
                if !self.state.is_live(root, &ty, &subject, at) || !self.is_whole(&root, &entity) {
                    continue;
                }
                swept.push(self.write_seen(
                    root,
                    Draft {
                        ty,
                        subject,
                        edit: Edit::Remove(Seen::default()),
                        authority: myko_entry::Authority::Relaxed,
                    },
                )?);
                left.push(entity);
            }
        }
        Ok(swept)
    }

    fn is_whole(&self, root: &Root, entity: &EntityRef) -> bool {
        let one = Part::subject(&entity.ty, &Subject::Entity(entity.id.clone()));
        self.gaps(root, &one).is_empty()
    }

    fn is_removed(&self, root: Root, entity: &EntityRef) -> bool {
        self.levels.of(&root, &entity.ty.package).is_some_and(|at| {
            self.state
                .is_removed(root, &entity.ty, &Subject::Entity(entity.id.clone()), at)
        })
    }
}
