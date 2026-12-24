//! What a node asks for, and what it does with a reply.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, VecDeque},
};

use myko_entry::{
    Ask, Bookmark, ChainHead, ChainId, Counts, Edit, EntityRef, EntryId, Extent, Next, Part,
    Placing, PublicKey, Reply, Root, Scope, Seen, Sequence, Signer, Spots, Statement, Subject,
    Unverified, encode_labels, newest_digest, note_name,
};
use myko_journal::{Journal, JournalError, NoteEdit};

use super::{
    BOOKMARK, EXTENT, End, GIVEN, Item, LABELS, Pass, Stage, Taken, WANTS, Walk, at_major,
    change_of, facts::Labels, is_of, keep, note_key,
};
use crate::{
    node::{Draft, Node, WriteError},
    standing::Kept,
    verdict::{Awaiting, Refusal, Verdict},
};

/// About the bytes an id takes in an ask, with its length.
const ID_BYTES: usize = 85;
/// The bytes a run of numbers takes in an ask.
const RUN_BYTES: usize = 16;

type Run = (Sequence, Sequence);

impl<J: Journal, S: Signer> Node<J, S> {
    /// The parts of `root` this node copies.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn wants(&self, root: &Root) -> Result<impl Iterator<Item = &Part>, JournalError> {
        self.running()?;
        Ok(self.wanted(root))
    }

    fn wanted(&self, root: &Root) -> impl Iterator<Item = &Part> {
        self.walks.wants.get(root).into_iter().flatten()
    }

    /// Has this node copy these parts of `root` and no others. With no part
    /// it keeps what it is handed under `root` and asks for nothing. Before
    /// the first call it keeps nothing under a root that it did not found.
    ///
    /// The next walk fetches what a wider set lacks. A narrower one asks for
    /// less from now on, and keeps the content that is held. No node can tell
    /// yet whether another one would still have it.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails. The node is stopped then, as
    /// [`Node::failure`] says.
    pub fn want(
        &mut self,
        root: Root,
        parts: impl IntoIterator<Item = Part>,
    ) -> Result<(), JournalError> {
        self.running()?;
        let wants: BTreeSet<_> = parts
            .into_iter()
            .map(|part| part.plain())
            .filter(|part| !matches!(part, Part::Evidence | Part::Mine))
            .collect();
        let mut held = BTreeMap::new();
        let mut unlabeled = Spots::default();
        for part in wants.iter().chain([&Part::Evidence, &Part::Mine]) {
            let mut extent = Extent {
                walked: self.facts(&root, part).walked,
                ..Extent::default()
            };
            for (around, known) in self.walks.parts(&root) {
                if !part.is_within(around) {
                    continue;
                }
                // NOTE(ts): what is outside a part is outside every piece of
                // it. Of what is contained in an entity no entry is known to
                // be outside for good, but what changes no entity is.
                let into = if matches!(part, Part::Under(_)) {
                    &mut unlabeled
                } else {
                    &mut extent.outside
                };
                self.add_all(into, &known.outside);
            }
            held.insert(part.clone(), extent);
        }
        let was: BTreeSet<_> = self
            .walks
            .parts(&root)
            .map(|(part, _)| part.clone())
            .collect();
        for (part, extent) in self.walks.parts(&root) {
            if wants.iter().any(|want| part.is_within(want)) {
                held.entry(part.clone()).or_insert_with(|| extent.clone());
            }
        }
        let mut notes = vec![keep(note_key(&root, WANTS, None), Part::encode_all(&wants))];
        for part in was.iter().filter(|part| !held.contains_key(*part)) {
            notes.push(NoteEdit::Remove(note_key(&root, EXTENT, Some(part))));
        }
        for (part, extent) in &held {
            notes.push(keep(note_key(&root, EXTENT, Some(part)), extent.encode()));
        }
        let labels = if unlabeled.is_empty() {
            Vec::new()
        } else {
            vec![(None, unlabeled)]
        };
        notes.extend(label_note(&root, &labels));
        self.note(notes, |node| {
            node.walks.wants.insert(root, wants);
            node.walks.held.insert(root, held);
            node.keep_labels(root, &labels);
        })
    }

    /// Has this node copy nothing more of `root`, and take nothing that it is
    /// handed of it. It keeps what it holds, and still answers whoever asks.
    /// [`Node::want`] has it go on.
    ///
    /// Of a root that this node founded it goes on to take what it is handed,
    /// since there it may be the only one that does.
    ///
    /// # Errors
    ///
    /// As [`Node::want`].
    pub fn stop_copying(&mut self, root: Root) -> Result<(), JournalError> {
        let mut keys = vec![note_key(&root, WANTS, None)];
        for (part, _) in self.walks.parts(&root) {
            keys.push(note_key(&root, EXTENT, Some(part)));
        }
        for chain in self.walks.given.get(&root).into_iter().flatten() {
            keys.push(given_key(&root, *chain));
        }
        for source in self
            .walks
            .bookmarks
            .get(&root)
            .into_iter()
            .flat_map(BTreeMap::keys)
        {
            keys.push(bookmark_key(&root, source));
        }
        if let Some(labels) = self.walks.labels.get(&root) {
            keys.extend(labels.notes.iter().cloned());
        }
        let notes = keys.into_iter().map(NoteEdit::Remove).collect();
        self.note(notes, |node| {
            node.walks.wants.remove(&root);
            node.walks.held.remove(&root);
            node.walks.given.remove(&root);
            node.walks.labels.remove(&root);
            node.walks.bookmarks.remove(&root);
        })
    }

    /// One hash of the parts of `root` this node wants and of its newest
    /// entries there. Two nodes that give the same one have no newer entry
    /// for each other. One of them can still hold content that the other has
    /// a header of.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed. Two stopped nodes would
    /// give the same hash, and so seem to hold the same.
    pub fn newest_digest(&self, root: &Root) -> Result<[u8; 32], JournalError> {
        self.running()?;
        let tips: Vec<_> = self
            .told_chains(root)
            .into_iter()
            .flat_map(|chain| {
                self.engine
                    .tips(&chain)
                    .into_iter()
                    .map(move |id| (chain, id))
            })
            .collect();
        let none = BTreeSet::new();
        Ok(newest_digest(
            &tips,
            self.walks.wants.get(root).unwrap_or(&none),
        ))
    }

    /// Adds what `from` has to `into`.
    fn add_all(&self, into: &mut Spots, from: &Spots) {
        for (chain, first, last) in from.runs() {
            into.add_run(chain, first, last, |end, start| {
                self.joins(&chain, end, start)
            });
        }
        for id in from.ids() {
            into.add_id(*id);
        }
    }

    /// Starts a walk of what this node wants of `root` from the node that
    /// signs with `source`. The connection must have proved that key.
    ///
    /// When the last walk from there was cut, this one goes on after the last
    /// reply that was taken, also when this node was stopped since. From the
    /// end it goes through all of it once, so that [`End::Through`] says as
    /// much as it does of any other walk.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed. A stopped node does
    /// not know what it wants, and a walk of nothing would end at once as
    /// one that lacks nothing.
    pub fn walk(&self, root: Root, source: PublicKey) -> Result<Walk, JournalError> {
        self.running()?;
        let mut walk = Walk {
            root,
            source,
            stage: Stage::Entries,
            pass: Pass::Whole,
            after: None,
            is_bounded: false,
            until: None,
            bare: false,
            skipped: false,
            pace: None,
            known: BTreeMap::new(),
            shared: BTreeMap::new(),
            strange: BTreeSet::new(),
            tips: Vec::new(),
            parts: Vec::new(),
            walked: None,
            credit: self.engine.rooted(&root).count().saturating_add(1),
            queue: VecDeque::new(),
            asked: Vec::new(),
            labels: Labels::default(),
            placed: BTreeMap::new(),
            blind: Spots::default(),
            named: <(BTreeSet<_>, BTreeSet<_>)>::default(),
            followed: None,
        };
        if self.walks.wants.get(&root).is_none_or(BTreeSet::is_empty) {
            walk.stage = Stage::Done(End::Through);
        } else {
            self.resume(&mut walk);
        }
        Ok(walk)
    }

    /// The next thing to ask the source, for a reply of about `space` bytes.
    /// The ask itself takes about as many at the most, and always names
    /// something. `None` when the walk is done, and then [`Walk::end`] says
    /// why.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed. The walk is over then
    /// and has no end.
    pub fn ask(&self, walk: &mut Walk, space: usize) -> Result<Option<Vec<u8>>, JournalError> {
        self.running()?;
        self.advance(walk);
        Ok(match walk.stage {
            Stage::Done(_) => None,
            Stage::Entries => Some(self.ask_entries(walk, space).encode()),
            Stage::Headers | Stage::Follow | Stage::Rests => {
                Some(self.ask_named(walk, space).encode())
            }
        })
    }

    /// Brings a walk to a stage in which there is something to ask, or to its
    /// end.
    fn advance(&self, walk: &mut Walk) {
        loop {
            match walk.stage {
                Stage::Done(_) | Stage::Entries => return,
                _ if !walk.queue.is_empty() => return,
                Stage::Headers => {
                    // NOTE(ts): content that came for a header can be a
                    // receipt that names more, or a statement that lets one
                    // more node sign. Then there is more to ask about.
                    let named = self.named(&walk.root);
                    if walk.named == named {
                        walk.stage = Stage::Follow;
                        walk.followed = None;
                    } else {
                        walk.queue = self.unknown_headers(&walk.root);
                        walk.named = named;
                    }
                }
                Stage::Follow => {
                    // NOTE(ts): what an entity contained shows in the entries
                    // of what was contained there, so each time more is
                    // followed there is more to ask for.
                    let followed = self.followed(walk);
                    if walk.followed == Some(followed.len()) {
                        walk.stage = Stage::Rests;
                        walk.queue = self.rests(&walk.root, &followed);
                    } else {
                        walk.followed = Some(followed.len());
                        walk.queue = self.to_follow(walk, &followed);
                    }
                }
                Stage::Rests => walk.end_pass(),
            }
        }
    }

    /// Has a new walk go on where the last one from its source was cut.
    ///
    /// The first walk from a source goes on where one from another source
    /// was, since what that one gave need not be asked for again to come to
    /// the later chains. What it did not have shows when this walk goes
    /// through all of it, or the next one does.
    fn resume(&self, walk: &mut Walk) {
        let Some(bookmarks) = self.walks.bookmarks.get(&walk.root) else {
            return;
        };
        let own = bookmarks.get(&walk.source).cloned();
        let Some(bookmark) = own.or_else(|| {
            let (of, furthest) = bookmarks.iter().max_by_key(|(_, bookmark)| *bookmark)?;
            Some(self.borrowed(&walk.root, of, furthest))
        }) else {
            return;
        };
        if !matches!(bookmark, Bookmark::Entries { after: None, .. }) {
            walk.pass = Pass::Rest;
        }
        match bookmark {
            Bookmark::Entries {
                after,
                walked,
                known,
                shared,
                strange,
            } => {
                walk.after = after;
                walk.walked = walked;
                walk.known = known
                    .into_iter()
                    .map(|(chain, ids)| (chain, ids.into_iter().collect()))
                    .collect();
                walk.shared = shared;
                walk.strange = strange;
            }
            Bookmark::Headers(next) => {
                walk.stage = Stage::Headers;
                walk.named = self.named(&walk.root);
                walk.queue = from(next, self.unknown_headers(&walk.root));
            }
            Bookmark::Follow(next) => {
                let followed = self.followed(walk);
                walk.stage = Stage::Follow;
                walk.followed = Some(followed.len());
                walk.queue = from(next, self.to_follow(walk, &followed));
            }
            Bookmark::Rests(next) => {
                walk.stage = Stage::Rests;
                walk.queue = from(next, self.rests(&walk.root, &self.followed(walk)));
            }
        }
    }

    /// Where a source goes on after the walk of another one, `of`.
    fn borrowed(&self, root: &Root, of: &PublicKey, bookmark: &Bookmark) -> Bookmark {
        match bookmark {
            // No chain was passed, so this walk says for itself which parts
            // its source knows.
            Bookmark::Entries { after: None, .. } => Bookmark::START,
            Bookmark::Entries { after, walked, .. } => Bookmark::Entries {
                after: *after,
                // NOTE(ts): two sources that each gave some of the chains from
                // the founding on gave all of them between them. It takes one
                // that is believed.
                walked: if self.engine.lists(root, of) {
                    walked.clone()
                } else {
                    Some(BTreeSet::new())
                },
                known: BTreeMap::new(),
                shared: BTreeMap::new(),
                strange: BTreeSet::new(),
            },
            // What nothing explains yet is worth asking the next one about.
            _ => Bookmark::Headers(Next::FIRST),
        }
    }

    /// Where `walk` goes on when it is cut now. `None` when that is at the
    /// start.
    fn bookmark(&self, walk: &Walk) -> Option<Bookmark> {
        let is_ahead = |chain: &ChainId| Some(*chain) > walk.after;
        let next = walk.queue.front().map(Item::next);
        match walk.stage {
            Stage::Done(_) => None,
            Stage::Headers => next.map(Bookmark::Headers),
            Stage::Follow => next.map(Bookmark::Follow),
            Stage::Rests => next.map(Bookmark::Rests),
            Stage::Entries => {
                let known: BTreeMap<_, BTreeSet<_>> = walk
                    .known
                    .iter()
                    .filter(|(chain, _)| is_ahead(chain))
                    .map(|(chain, ids)| (*chain, ids.iter().copied().collect()))
                    .collect();
                let shared: BTreeMap<_, _> = walk
                    .shared
                    .keys()
                    .filter(|chain| is_ahead(chain))
                    .map(|chain| (*chain, self.newest_shared(walk, chain)))
                    .collect();
                let strange: BTreeSet<_> = walk.strange.iter().copied().filter(is_ahead).collect();
                let is_start = walk.after.is_none()
                    && known.is_empty()
                    && shared.is_empty()
                    && strange.is_empty();
                (!is_start).then(|| Bookmark::Entries {
                    after: walk.after,
                    walked: walk.walked.clone(),
                    known,
                    shared,
                    strange,
                })
            }
        }
    }

    /// Notes where `walk` goes on, so that the reply it just took counts
    /// whatever happens to the walk or to this node.
    fn note_bookmark(&mut self, walk: &Walk) -> Result<(), JournalError> {
        // A source that refuses now can answer later.
        if walk.stage == Stage::Done(End::Refused) {
            return Ok(());
        }
        let (root, source) = (walk.root, walk.source);
        let none = BTreeMap::new();
        let places = self.walks.bookmarks.get(&root).unwrap_or(&none);
        // NOTE(ts): the start is noted too while another source has a place.
        // Else a source that came to its end would go on from that place each
        // time, and one that is always cut never be asked for what is before.
        let is_shared = places
            .iter()
            .any(|(of, bookmark)| *of != source && *bookmark != Bookmark::START);
        let mut changed = BTreeMap::new();
        match self.bookmark(walk) {
            Some(bookmark) => drop(changed.insert(source, Some(bookmark))),
            None if is_shared => drop(changed.insert(source, Some(Bookmark::START))),
            // No source has a place any more.
            None => changed.extend(places.keys().map(|of| (*of, None))),
        }
        changed.retain(|of, bookmark| places.get(of) != bookmark.as_ref());
        let notes = changed
            .iter()
            .map(|(of, bookmark)| {
                let key = bookmark_key(&root, of);
                match bookmark {
                    Some(bookmark) => keep(key, bookmark.encode()),
                    None => NoteEdit::Remove(key),
                }
            })
            .collect();
        self.note(notes, |node| {
            let bookmarks = node.walks.bookmarks.entry(root).or_default();
            for (of, bookmark) in changed {
                match bookmark {
                    Some(bookmark) => drop(bookmarks.insert(of, bookmark)),
                    None => drop(bookmarks.remove(&of)),
                }
            }
            if bookmarks.is_empty() {
                node.walks.bookmarks.remove(&root);
            }
        })
    }

    fn ask_entries(&self, walk: &mut Walk, space: usize) -> Ask {
        let root = walk.root;
        let mut chains = self.told_chains(&root);
        chains.extend(&walk.strange);
        let mut tips = Vec::new();
        let mut size = 0_usize;
        let mut last = None;
        for chain in chains {
            if Some(chain) <= walk.after || walk.until.is_some_and(|until| chain > until) {
                continue;
            }
            let ids = self.to_list(walk, &chain);
            size = size.saturating_add(ids.len().saturating_mul(2).saturating_mul(ID_BYTES));
            // NOTE(ts): an ask that listed every chain could be too long to
            // send, so it is of as many as there is room for.
            let is_full = !tips.is_empty() && size > space;
            if is_full && !walk.is_bounded {
                walk.until = last;
                break;
            }
            tips.extend(ids.into_iter().map(|id| (chain, id)));
            last = Some(chain);
        }
        walk.is_bounded = true;
        walk.tips.clone_from(&tips);
        walk.parts = self.walks.asked_parts(&root);
        walk.bare = self.engine.owner(&root).is_err();
        Ask::Entries {
            root,
            bare: walk.bare,
            after: walk.after,
            until: walk.until,
            tips,
            parts: walk.parts.clone(),
        }
    }

    /// The entries of `chain` that this node says it has.
    fn to_list(&self, walk: &Walk, chain: &ChainId) -> BTreeSet<EntryId> {
        let mut ids: BTreeSet<_> = walk
            .known
            .get(chain)
            .map_or_else(|| self.engine.tips(chain), Vec::clone)
            .into_iter()
            .collect();
        ids.extend(self.newest_shared(walk, chain));
        ids
    }

    /// Whether the next ask lists other entries of `chain` than the last one.
    fn lists_anew(&self, walk: &Walk, chain: &ChainId) -> bool {
        let is_asked = Some(*chain) > walk.after && walk.until.is_none_or(|last| *chain <= last);
        let listed = walk.tips.iter().filter(|(of, _)| of == chain);
        is_asked && listed.map(|(_, id)| *id).collect::<BTreeSet<_>>() != self.to_list(walk, chain)
    }

    /// Asks about as much of the queue as there is room to name.
    fn ask_named(&self, walk: &mut Walk, space: usize) -> Ask {
        let root = walk.root;
        let mut size = 0_usize;
        let mut runs: Vec<(ChainId, Vec<Run>)> = Vec::new();
        let (mut lacks, mut rests) = (Vec::new(), Vec::new());
        walk.asked.clear();
        for item in &walk.queue {
            let is_new = match item {
                Item::Run(chain, ..) => runs.last().is_none_or(|(of, _)| of != chain),
                Item::Lacks(_) | Item::Rests(_) => true,
            };
            size = size.saturating_add(if is_new { ID_BYTES } else { RUN_BYTES });
            let is_enough = walk.pace.is_some_and(|pace| walk.asked.len() >= pace);
            if !walk.asked.is_empty() && (size > space || is_enough) {
                break;
            }
            match item {
                Item::Run(chain, from, to) => match runs.last_mut().filter(|(of, _)| of == chain) {
                    Some((_, runs)) => runs.push((*from, *to)),
                    None => runs.push((*chain, vec![(*from, *to)])),
                },
                Item::Lacks(id) => lacks.push(*id),
                Item::Rests(id) => rests.push(*id),
            }
            walk.asked.push(*item);
        }
        let mut parts = self.walks.asked_parts(&root);
        let is_under = parts.iter().any(|part| matches!(part, Part::Under(_)));
        match walk.stage {
            // NOTE(ts): these are known to be of what is followed, so the
            // asker asks for the entries themselves. It may read every entity
            // or it could not ask what one contains.
            Stage::Follow => parts = vec![Part::Of(Scope::Root)],
            Stage::Rests if is_under => parts.push(Part::Of(Scope::Root)),
            _ => {}
        }
        walk.parts = parts;
        Ask::Named {
            root,
            parts: walk.parts.clone(),
            places: is_under && walk.stage == Stage::Headers,
            runs,
            lacks,
            rests,
        }
    }

    /// The chains that count under `root`, and what receipts name.
    fn named(&self, root: &Root) -> (BTreeSet<ChainId>, BTreeSet<EntryId>) {
        let heads = self.engine.reported(root).map(|head| head.entry);
        (self.told_chains(root), heads.collect())
    }

    /// The headers that something wanted does not explain, and the numbers
    /// that a receipt names and this node does not hold.
    fn unknown_headers(&self, root: &Root) -> VecDeque<Item> {
        let parts = self.walks.asked_parts(root);
        let facts: Vec<_> = parts
            .iter()
            .map(|part| (part, self.facts(root, part)))
            .collect();
        let spots: Vec<_> = facts.iter().map(|(_, facts)| facts.spots()).collect();
        let mut headers = Headers::default();
        for chain in &self.told_chains(root) {
            let fork = self.engine.fork_point(chain);
            for spots in &spots {
                for (number, id) in self.unexplained(spots, chain) {
                    headers.add(*chain, fork, number, id);
                }
            }
        }
        // NOTE(ts): what is contained in an entity is asked for by itself,
        // once all that is followed is known.
        for (_, facts) in facts
            .iter()
            .filter(|(part, _)| !matches!(part, Part::Under(_)))
        {
            for (_, (chain, number, id)) in self.lacking_of(facts) {
                headers.add(chain, self.engine.fork_point(&chain), number, id);
            }
        }
        for head in self.engine.reported(root) {
            if let Some(from) = self.unheld(head)
                && !self.engine.is_linked(&head.entry)
                && !spots.iter().all(|spots| self.is_told_of(spots, head))
            {
                headers
                    .runs
                    .entry(head.chain)
                    .or_default()
                    .push((from, head.number));
            }
        }
        headers.items()
    }

    /// Every entity that was ever in a start this node wants, as far as it
    /// knows or this source said.
    fn followed(&self, walk: &Walk) -> BTreeSet<EntityRef> {
        let mut left: Vec<_> = self
            .wanted(&walk.root)
            .filter_map(|part| match part {
                Part::Under(start) => Some(start.clone()),
                _ => None,
            })
            .collect();
        let mut found = BTreeSet::new();
        while let Some(entity) = left.pop() {
            if found.contains(&entity) {
                continue;
            }
            left.extend(self.tree.ever_in(walk.root, &entity).cloned());
            left.extend(walk.placed.get(&entity).into_iter().flatten().cloned());
            found.insert(entity);
        }
        found
    }

    /// The headers this node holds of these entities, by all it was told, and
    /// those that only this node can read the place in.
    fn to_follow(&self, walk: &Walk, followed: &BTreeSet<EntityRef>) -> VecDeque<Item> {
        let labels = self.walks.labels.get(&walk.root);
        let known = followed.iter().flat_map(|entity| {
            labels
                .into_iter()
                .chain([&walk.labels])
                .flat_map(|labels| self.lacking(labels, entity))
        });
        let mut headers = Headers::default();
        for (chain, number, id) in known.chain(self.withheld_in(Some(&walk.blind))) {
            headers.add(chain, self.engine.fork_point(&chain), number, id);
        }
        headers.items()
    }

    /// The entries that wait for what a source gives with them: the changes
    /// that are wanted, the offers, and the grants to a principal whose nodes
    /// are not known.
    fn rests(&self, root: &Root, followed: &BTreeSet<EntityRef>) -> VecDeque<Item> {
        let parts = self.walks.asked_parts(root);
        let waits = |kept: &&Kept| {
            let is_offer = matches!(kept.statement(), Some(Statement::Lending(_)));
            (is_offer || change_of(kept).is_some())
                && self.engine.is_linked(&kept.id)
                && waits_for_basis(
                    self.engine
                        .standing(&kept.id)
                        .map(|now| now.verdict)
                        .as_ref(),
                )
                && (is_offer || parts.iter().any(|part| is_of(kept, part, followed)))
        };
        let waiting: BTreeSet<_> = self
            .engine
            .rooted(root)
            .flat_map(|chain| self.engine.unjudged(chain))
            .filter_map(|id| self.engine.kept(id))
            .filter(waits)
            .map(|kept| kept.id)
            .chain(self.engine.unlisted(root))
            .collect();
        waiting.into_iter().map(Item::Rests).collect()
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
        self.running()?;
        // NOTE(ts): a reply can arrive after this node was told to copy nothing
        // more. What it noted of it then nothing would remove.
        if !self.walks.wants.contains_key(&walk.root) {
            walk.stage = Stage::Done(End::BrokenOff);
            return Ok(Vec::new());
        }
        let taken = self.take_answer(walk, reply)?;
        self.advance(walk);
        self.note_bookmark(walk)?;
        Ok(taken)
    }

    fn take_answer(&mut self, walk: &mut Walk, reply: &[u8]) -> Result<Vec<Taken>, JournalError> {
        match (walk.stage, Reply::decode(reply)) {
            (
                Stage::Entries,
                Ok(Reply::Entries {
                    entries,
                    walked,
                    heads,
                    more,
                }),
            ) => self.take_page(walk, &entries, &walked, &heads, more),
            (
                Stage::Headers | Stage::Follow | Stage::Rests,
                Ok(Reply::Named {
                    entries,
                    by,
                    outside,
                    labels,
                    done,
                }),
            ) => {
                let (taken, _) = self.take_entries(walk, &entries)?;
                self.take_facts(walk, &by, &outside, &labels)?;
                walk.go_past(done);
                Ok(taken)
            }
            _ => {
                walk.stage = Stage::Done(End::Refused);
                Ok(Vec::new())
            }
        }
    }

    fn take_page(
        &mut self,
        walk: &mut Walk,
        entries: &[Vec<u8>],
        walked: &[u64],
        heads: &[ChainHead],
        more: bool,
    ) -> Result<Vec<Taken>, JournalError> {
        let (taken, new) = self.take_entries(walk, entries)?;
        let told = self.told_chains(&walk.root);
        self.note_shared(walk, &taken);
        // NOTE(ts): it can hold these and not have listed them, since nothing
        // it holds names their signer. Listed, they are not given again.
        let given: BTreeSet<_> = taken.iter().map(|one| one.chain).collect();
        walk.strange
            .extend(given.iter().filter(|chain| !told.contains(*chain)));
        // NOTE(ts): a reply with nothing new still gets the walk further when
        // the next ask lists more. Another source can have brought the same
        // since the last one.
        let anew: Vec<_> = given
            .iter()
            .filter(|chain| self.lists_anew(walk, chain))
            .collect();
        // NOTE(ts): anyone can sign entries under a root without end, and a
        // source can hand them on as it likes. So a reply with none from a
        // chain that counts here uses up a credit, and any other gives one.
        // What this node holds by now is not given again, and costs nothing.
        if new.iter().any(|chain| told.contains(chain)) {
            walk.credit = walk.credit.saturating_add(1);
        } else if more && !anew.iter().any(|chain| told.contains(chain)) {
            let Some(left) = walk.credit.checked_sub(1) else {
                walk.stage = Stage::Done(End::BrokenOff);
                return Ok(taken);
            };
            walk.credit = left;
        }
        if more {
            if new.is_empty() && anew.is_empty() {
                // It may be that this node takes none of what the source gave.
                // It goes on with the chains after that.
                let last = chains_of(entries).into_iter().next_back();
                let is_next = last > walk.after
                    && walk
                        .until
                        .is_none_or(|until| last.is_some_and(|last| last <= until));
                if is_next {
                    walk.skipped = true;
                    walk.after = last;
                    walk.count_walked(walked);
                } else {
                    walk.stage = Stage::Done(End::BrokenOff);
                }
            }
            self.go_past_given(walk, entries, walked, heads);
            return Ok(taken);
        }
        if self.look_back(walk, heads) {
            return Ok(taken);
        }
        walk.count_walked(walked);
        walk.is_bounded = false;
        walk.after = walk.until.take();
        if walk.after.is_none() {
            self.note_walked(walk)?;
            walk.stage = Stage::Headers;
        }
        Ok(taken)
    }

    /// Moves the walk past the chains of a page that is not the last one. A
    /// source gives them by their id, so of each before the one that the page
    /// ends in it gave all it has.
    fn go_past_given(
        &self,
        walk: &mut Walk,
        entries: &[Vec<u8>],
        walked: &[u64],
        heads: &[ChainHead],
    ) {
        if walk.bare {
            return;
        }
        let given: Vec<_> = entries
            .iter()
            .filter_map(|bytes| Unverified::decode(bytes).ok())
            .map(|unverified| (unverified.header().chain(), unverified.header().id()))
            .collect();
        let Some((open, _)) = given.last() else {
            return;
        };
        // NOTE(ts): it stays before a chain that it has to ask of again: one
        // with an entry that this node did not take, and one that the source
        // knows another branch of.
        let refused = given
            .iter()
            .filter(|(_, id)| self.engine.kept(id).is_none())
            .map(|(chain, _)| *chain);
        let apart = heads
            .iter()
            .filter(|head| !self.engine.is_linked(&head.entry))
            .map(|head| head.chain);
        let stop = refused.chain(apart).fold(*open, ChainId::min);
        let listed = walk.tips.iter().map(|(chain, _)| *chain);
        let past = listed
            .chain(given.iter().map(|(chain, _)| *chain))
            .filter(|chain| *chain < stop)
            .max();
        if past > walk.after {
            walk.after = past;
            walk.count_walked(walked);
        }
    }

    /// Goes further back in the chains of which the source knew no entry that
    /// was listed, when it has one that this node does not. Answers whether
    /// there is one to ask again for.
    fn look_back(&self, walk: &mut Walk, heads: &[ChainHead]) -> bool {
        let mut again = false;
        let mut of: BTreeMap<ChainId, bool> = BTreeMap::new();
        for head in heads {
            *of.entry(head.chain).or_default() |= !self.engine.is_linked(&head.entry);
        }
        let mut told = self.told_chains(&walk.root);
        told.extend(&walk.strange);
        // NOTE(ts): only of chains that were listed. The source could name
        // others without end.
        for chain in of
            .into_iter()
            .filter(|(chain, is_new)| *is_new && told.contains(chain))
            .map(|(chain, _)| chain)
        {
            let known = match walk.known.get(&chain) {
                None => self.further_back(&chain),
                // The two chains differ from their first entry on.
                Some(known) if !known.is_empty() => Vec::new(),
                Some(_) => continue,
            };
            walk.known.insert(chain, known);
            again = true;
        }
        again
    }

    /// Takes the entries of a reply. Answers how each stands, and the chains
    /// of those that were new.
    fn take_entries(
        &mut self,
        walk: &Walk,
        entries: &[Vec<u8>],
    ) -> Result<(Vec<Taken>, BTreeSet<ChainId>), JournalError> {
        let root = &walk.root;
        let mut all = Vec::new();
        let mut new = BTreeSet::new();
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
            // NOTE(ts): this note speaks of the chain and of what the source
            // did, and of no entry that this node holds. So it may come before
            // the entry. A node that stops in between knows too much of the
            // chain and never too little.
            if under == Some(*root) && self.engine.lists(root, &walk.source) {
                self.note_given(root, chain)?;
            }
            let was = self.engine.kept(&entry).map(Kept::is_full);
            let verdict = self.receive(bytes)?;
            if self.engine.kept(&entry).map(Kept::is_full) != was {
                new.insert(chain);
            }
            all.push(Taken {
                entry,
                chain,
                number,
                verdict,
            });
        }
        Ok((all, new))
    }

    /// Notes a chain that a source that is believed gives an entry of.
    fn note_given(&mut self, root: &Root, chain: ChainId) -> Result<(), JournalError> {
        let given = self.walks.given.get(root);
        if given.is_some_and(|given| given.contains(&chain)) {
            return Ok(());
        }
        let root = *root;
        self.note(vec![keep(given_key(&root, chain), Vec::new())], |node| {
            node.walks.given.entry(root).or_default().insert(chain);
        })
    }

    /// Notes that a source that is believed was asked for all it has. It knew
    /// the parts in `walked` from the founding on, so now this node does.
    fn note_walked(&mut self, walk: &Walk) -> Result<(), JournalError> {
        if !self.engine.lists(&walk.root, &walk.source) {
            return Ok(());
        }
        let changed: BTreeMap<Part, Extent> = self
            .walks
            .parts(&walk.root)
            .filter(|(part, extent)| {
                !extent.walked
                    && walk
                        .walked
                        .as_ref()
                        .is_some_and(|walked| walked.contains(*part))
            })
            .map(|(part, extent)| {
                let mut extent = extent.clone();
                extent.walked = true;
                (part.clone(), extent)
            })
            .collect();
        self.note_extents(walk.root, changed)
    }

    fn note_extents(
        &mut self,
        root: Root,
        changed: BTreeMap<Part, Extent>,
    ) -> Result<(), JournalError> {
        let notes = changed
            .iter()
            .map(|(part, extent)| keep(note_key(&root, EXTENT, Some(part)), extent.encode()))
            .collect();
        self.note(notes, |node| {
            node.walks.held.entry(root).or_default().extend(changed);
        })
    }

    /// Takes what a source says of the entries it was asked about. A source
    /// that is not believed only helps to ask it for more.
    fn take_facts(
        &mut self,
        walk: &mut Walk,
        by: &[ChainHead],
        outside: &[(u64, Counts)],
        labels: &[(Option<Placing>, Counts)],
    ) -> Result<(), JournalError> {
        let root = walk.root;
        let believed = self.engine.lists(&root, &walk.source);
        let mut agreed: BTreeMap<ChainId, Sequence> = BTreeMap::new();
        for head in by.iter().filter(|head| self.agrees(&root, head)) {
            let upto = agreed.entry(head.chain).or_insert(head.number);
            *upto = head.number.max(*upto);
        }
        let asked = Asked::new(&walk.asked, &agreed);
        if believed {
            let mut changed: BTreeMap<Part, Extent> = BTreeMap::new();
            for (place, counts) in outside {
                let part = usize::try_from(*place)
                    .ok()
                    .and_then(|place| walk.parts.get(place))
                    .filter(|part| !matches!(part, Part::Under(_)));
                let Some((part, extent)) =
                    part.and_then(|part| self.walks.held.get(&root)?.get_key_value(part))
                else {
                    continue;
                };
                let extent = changed
                    .entry(part.clone())
                    .or_insert_with(|| extent.clone());
                for item in asked.items(counts) {
                    match item {
                        Item::Run(chain, from, to) => {
                            extent.outside.add_run(chain, from, to, |end, start| {
                                self.joins(&chain, end, start)
                            });
                        }
                        Item::Lacks(id) => extent.outside.add_id(id),
                        Item::Rests(_) => {}
                    }
                }
            }
            changed.retain(|part, extent| {
                self.walks.held.get(&root).and_then(|held| held.get(part)) != Some(extent)
            });
            self.note_extents(root, changed)?;
        }
        let mut new = Vec::new();
        for (what, counts) in labels {
            let at = self.unlabeled(walk, believed, what.is_some(), asked.items(counts));
            if at.is_empty() {
                continue;
            }
            if self.is_blind(what.as_ref()) {
                self.add_all(&mut walk.blind, &at);
            } else {
                new.push((what.clone(), at));
            }
        }
        if believed {
            let notes = label_note(&root, &new).into_iter().collect();
            return self.note(notes, |node| node.keep_labels(root, &new));
        }
        for (what, at) in &new {
            walk.labels.take(what.as_ref(), at, |chain, end, start| {
                self.joins(chain, end, start)
            });
            if let Some(placing) = what {
                let by_id = self.placed_by_id(&placing.entity);
                for into in by_id.iter().chain(&placing.into) {
                    walk.placed
                        .entry(into.clone())
                        .or_default()
                        .insert(placing.entity.clone());
                }
            }
        }
        Ok(())
    }

    /// Whether what a source says by number, of a chain up to this entry,
    /// says something here: both hold the same one, or a receipt that this
    /// node holds names it.
    fn agrees(&self, root: &Root, head: &ChainHead) -> bool {
        let is_held = self.engine.is_linked(&head.entry)
            && self
                .engine
                .kept(&head.entry)
                .is_some_and(|kept| (kept.chain, kept.number) == (head.chain, head.number));
        is_held || self.engine.reported(root).any(|named| named == head)
    }

    /// Whether `what` was read by a build that does not know what the entity
    /// is contained in, and this one does. It says too little here then.
    pub(super) fn is_blind(&self, what: Option<&Placing>) -> bool {
        what.is_some_and(|placing| {
            !placing.is_known && self.build.container(&placing.entity.ty).is_some()
        })
    }

    /// Of these entries, those that nothing was said of before. For what
    /// changes an entity that is the headers alone, each by itself.
    fn unlabeled(&self, walk: &Walk, believed: bool, is_exact: bool, items: Vec<Item>) -> Spots {
        let labels = if believed {
            self.walks.labels.get(&walk.root)
        } else {
            Some(&walk.labels)
        };
        let is_known = |kept: &Kept| {
            let fork = self.engine.fork_point(&kept.chain);
            labels.is_some_and(|labels| labels.label(kept, fork).is_some())
        };
        let mut found = Spots::default();
        for item in items {
            match item {
                Item::Run(chain, from, to) if is_exact => {
                    let mut one = Spots::default();
                    one.add_run(chain, from, to, |_, _| false);
                    for (chain, number, id) in self.withheld_in(Some(&one)) {
                        if self.engine.kept(&id).is_some_and(|kept| !is_known(kept)) {
                            found.add_run(chain, number, number, |_, _| false);
                        }
                    }
                }
                Item::Run(chain, from, to) => found.add_run(chain, from, to, |_, _| false),
                Item::Lacks(id) => {
                    if self
                        .engine
                        .kept(&id)
                        .is_some_and(|kept| !kept.is_full() && !is_known(kept))
                    {
                        found.add_id(id);
                    }
                }
                Item::Rests(_) => {}
            }
        }
        found
    }

    /// Takes labels that are noted into memory.
    fn keep_labels(&mut self, root: Root, labels: &[(Option<Placing>, Spots)]) {
        if labels.is_empty() {
            return;
        }
        self.take_labels(root, labels);
        let key = label_key(&root, &encode_labels(labels));
        self.walks.labels.entry(root).or_default().notes.insert(key);
    }

    pub(super) fn take_labels(&mut self, root: Root, labels: &[(Option<Placing>, Spots)]) {
        let engine = &self.engine;
        let into = self.walks.labels.entry(root).or_default();
        for (what, at) in labels {
            into.take(what.as_ref(), at, |chain, end, start| {
                super::facts::joins(engine, chain, end, start)
            });
        }
        for placing in labels.iter().filter_map(|(what, _)| what.as_ref()) {
            self.follow(root, placing);
        }
    }

    /// Notes what a source gave of a chain that is forked or of which it knew
    /// none of the newest.
    ///
    /// A source that lacks the end of one branch gives that branch from the
    /// fork on, and one reply can hold only entries this node has. The next
    /// ask lists them, so the source goes on after them.
    fn note_shared(&self, walk: &mut Walk, taken: &[Taken]) {
        for one in taken {
            let is_apart =
                walk.known.contains_key(&one.chain) || self.engine.fork_point(&one.chain).is_some();
            if is_apart && self.engine.is_linked(&one.entry) {
                walk.shared.entry(one.chain).or_default().insert(one.entry);
            }
        }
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

impl<J: Journal, S: Signer> Node<J, S> {
    /// Removes every entity under `root` whose container was removed, at any
    /// depth, and answers with the entries that do.
    ///
    /// It acts only where this node knows both sides whole, and only on a
    /// node of the owner. A partial copy that sees a child without its
    /// container, or a container without its children, removes nothing.
    ///
    /// It leaves an entity with a value that the owner's voters decided, and
    /// all that is in it. Only they take that value away, so a removal here
    /// would change nothing, and each sweep would write one more.
    ///
    /// # Errors
    ///
    /// Returns an error if an entry could not be written. Those before it
    /// stand, and a second sweep goes on from there.
    pub fn sweep(&mut self, root: Root) -> Result<Vec<myko_entry::Entry>, WriteError> {
        self.running()?;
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
                if !self.state.is_live(root, &ty, &subject, at)
                    || self.state.has_decided(root, &ty, &subject, at)
                    || !self.is_whole(&root, &entity)
                {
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
        self.gaps_in(root, &one).is_empty()
    }

    fn is_removed(&self, root: Root, entity: &EntityRef) -> bool {
        self.levels.of(&root, &entity.ty.package).is_some_and(|at| {
            self.state
                .is_removed(root, &entity.ty, &Subject::Entity(entity.id.clone()), at)
        })
    }
}

impl Walk {
    /// Ends a walk that came to the end of what it asks. One that began in the
    /// middle goes through all of it first.
    fn end_pass(&mut self) {
        if self.pass == Pass::Rest {
            self.pass = Pass::Whole;
            self.stage = Stage::Entries;
            self.after = None;
            self.is_bounded = false;
            self.until = None;
            self.skipped = false;
            self.walked = None;
            self.pace = None;
            self.followed = None;
            self.named = Default::default();
        } else {
            self.stage = Stage::Done(if self.skipped {
                End::BrokenOff
            } else {
                End::Through
            });
        }
    }

    /// Keeps of the parts that the source knows from the founding on those
    /// that this reply says too.
    fn count_walked(&mut self, walked: &[u64]) {
        // NOTE(ts): what this node did not take of a chain can be of any part.
        let walked: BTreeSet<Part> = walked
            .iter()
            .filter(|_| !self.skipped)
            .filter_map(|place| self.parts.get(usize::try_from(*place).ok()?))
            .cloned()
            .collect();
        self.walked = Some(match self.walked.take() {
            Some(before) => before.intersection(&walked).cloned().collect(),
            None => walked,
        });
    }

    /// Drops the first `done` entries of what was asked, as the source counts
    /// them. The walk goes over each once, whatever the source says, so it
    /// ends.
    fn go_past(&mut self, done: u64) {
        if done == 0 {
            self.stage = Stage::Done(End::BrokenOff);
            return;
        }
        let was = self.queue.len();
        self.drop_done(done);
        // NOTE(ts): what a reply has no room for is named again in the next
        // ask. So that names about twice as much as this one got through.
        let past = was.saturating_sub(self.queue.len());
        self.pace = Some(past.saturating_add(1).saturating_mul(2));
    }

    fn drop_done(&mut self, done: u64) {
        let mut left = done;
        for _ in 0..self.asked.len() {
            let Some(item) = self.queue.front_mut() else {
                return;
            };
            let size = item.size();
            if left < size {
                if let Item::Run(_, from, _) = item {
                    *from = Sequence::new(from.get().saturating_add(left)).unwrap_or(*from);
                }
                return;
            }
            self.queue.pop_front();
            left = left.saturating_sub(size);
            if left == 0 {
                return;
            }
        }
    }
}

impl Item {
    /// The first entry it names.
    const fn next(&self) -> Next {
        match self {
            Self::Run(chain, from, _) => Next::Number(*chain, *from),
            Self::Lacks(id) | Self::Rests(id) => Next::Entry(*id),
        }
    }

    /// How many entries it names.
    const fn size(self) -> u64 {
        match self {
            Self::Run(_, from, to) => to.get().saturating_sub(from.get()).saturating_add(1),
            Self::Lacks(_) | Self::Rests(_) => 1,
        }
    }
}

/// What of `queue` is at `next` or after it.
fn from(next: Next, queue: VecDeque<Item>) -> VecDeque<Item> {
    queue
        .into_iter()
        .filter_map(|item| match (item, next) {
            (Item::Run(chain, from, to), Next::Number(of, number)) if chain == of => {
                (to >= number).then(|| Item::Run(chain, from.max(number), to))
            }
            _ => (item.next() >= next).then_some(item),
        })
        .collect()
}

/// What was asked, by the counts a reply speaks in.
struct Asked<'a> {
    /// Each item with the count of its first entry.
    items: Vec<(u64, Item)>,
    /// The last number of each chain that the source and this node agree on.
    agreed: &'a BTreeMap<ChainId, Sequence>,
}

impl<'a> Asked<'a> {
    fn new(asked: &[Item], agreed: &'a BTreeMap<ChainId, Sequence>) -> Self {
        let mut count = 0_u64;
        let items = asked
            .iter()
            .map(|item| {
                let first = count;
                count = count.saturating_add(item.size());
                (first, *item)
            })
            .collect();
        Self { items, agreed }
    }

    /// The entries with these counts, as far as they can be told.
    fn items(&self, counts: &[(u64, u64)]) -> Vec<Item> {
        let mut found = Vec::new();
        for (from, to) in counts {
            let start = self
                .items
                .partition_point(|(first, _)| first <= from)
                .saturating_sub(1);
            for (first, item) in self.items.iter().skip(start) {
                if first > to {
                    break;
                }
                let last = first.saturating_add(item.size().saturating_sub(1));
                let (one, other) = ((*from).max(*first), (*to).min(last));
                if one > other {
                    continue;
                }
                let Item::Run(chain, base, _) = item else {
                    found.push(*item);
                    continue;
                };
                let number = |count: u64| {
                    Sequence::new(base.get().saturating_add(count.saturating_sub(*first)))
                };
                if let (Some(from), Some(to), Some(agreed)) =
                    (number(one), number(other), self.agreed.get(chain))
                    && from <= *agreed
                {
                    found.push(Item::Run(*chain, from, to.min(*agreed)));
                }
            }
        }
        found
    }
}

/// Headers to ask about.
#[derive(Default)]
struct Headers {
    runs: BTreeMap<ChainId, Vec<Run>>,
    past: BTreeSet<EntryId>,
}

impl Headers {
    fn add(&mut self, chain: ChainId, fork: Option<Sequence>, number: Sequence, id: EntryId) {
        if fork.is_some_and(|fork| number >= fork) {
            self.past.insert(id);
        } else {
            push(self.runs.entry(chain).or_default(), number);
        }
    }

    /// All runs first, since a reply counts what an ask names in that order.
    fn items(self) -> VecDeque<Item> {
        self.runs
            .into_iter()
            .flat_map(|(chain, runs)| {
                joined(runs)
                    .into_iter()
                    .map(move |(from, to)| Item::Run(chain, from, to))
            })
            .chain(self.past.into_iter().map(Item::Lacks))
            .collect()
    }
}

/// Adds a number to runs that it mostly comes after.
fn push(runs: &mut Vec<Run>, number: Sequence) {
    match runs.last_mut() {
        Some((_, end)) if end.next() == Some(number) => *end = number,
        _ => runs.push((number, number)),
    }
}

/// These runs in order, with none that touches another.
fn joined(mut runs: Vec<Run>) -> Vec<Run> {
    runs.sort_unstable();
    let mut found: Vec<Run> = Vec::new();
    for (from, to) in runs {
        match found.last_mut() {
            Some((_, end)) if *end >= from || end.next() == Some(from) => *end = to.max(*end),
            _ => found.push((from, to)),
        }
    }
    found
}

/// The chains of these deliveries, whether or not they are taken.
fn chains_of(entries: &[Vec<u8>]) -> BTreeSet<ChainId> {
    entries
        .iter()
        .filter_map(|bytes| Unverified::decode(bytes).ok())
        .map(|unverified| unverified.header().chain())
        .collect()
}

fn given_key(root: &Root, chain: ChainId) -> Vec<u8> {
    let mut key = note_key(root, GIVEN, None);
    key.extend(chain.to_string().into_bytes());
    key
}

fn bookmark_key(root: &Root, source: &PublicKey) -> Vec<u8> {
    let mut key = note_key(root, BOOKMARK, None);
    key.extend(source.to_string().into_bytes());
    key
}

fn label_key(root: &Root, bytes: &[u8]) -> Vec<u8> {
    let mut key = note_key(root, LABELS, None);
    key.extend(note_name(bytes));
    key
}

fn label_note(root: &Root, labels: &[(Option<Placing>, Spots)]) -> Option<NoteEdit> {
    (!labels.is_empty()).then(|| {
        let bytes = encode_labels(labels);
        keep(label_key(root, &bytes), bytes)
    })
}
