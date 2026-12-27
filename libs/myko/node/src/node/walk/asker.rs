//! What a node asks for, and what it does with a reply.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Bound,
};

use myko_entry::{
    Ask, Bookmark, ChainHead, ChainId, Content, Counts, Edit, EntityRef, EntryId, Extent, Listed,
    ListedCounts, LookBack, Next, Part, Placing, PublicKey, Reading, Root, Scope, Seen, Sequence,
    Signer, Spots, Stop, Subject, Told, encode_labels, newest_digest, note_name,
};
use myko_journal::{Journal, JournalError, NoteEdit};

use super::{
    BOOKMARK, CHARGED, EXTENT, End, Fault, GIVEN, Item, LABELS, LEFT_OUT, LeftOut, Limits, Owed,
    Pass, Passed, Stage, TOLD, Taken, Tally, WANTS, Walk, at_major, change_of,
    facts::{Labels, tell, told_upto},
    is_of, keep, merged, note_key, past,
};
use crate::{
    node::{Draft, Node, WriteError, checks::next_slice},
    standing::{
        Body, Kept,
        engine::{Engine, Right},
    },
    verdict::{Awaiting, Refusal, Verdict},
};

/// About the bytes an id takes in an ask, with its length.
const ID_BYTES: usize = 85;
/// The bytes a run of numbers takes in an ask.
const RUN_BYTES: usize = 16;
/// About the bytes that one label takes in memory besides its names.
const LABEL_BYTES: usize = 200;

type Run = (Sequence, Sequence);

/// What becomes of an entry that a source gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// It is kept, and takes no room.
    Free,
    /// It is kept, and takes room for what may change nothing here.
    Charged,
    /// There is no room for it.
    Unfit,
    /// Its signer has no right to write, so of its chain only a note is kept.
    LeftOut,
}

/// How far this node takes what a source says by number, of each chain.
#[derive(Default)]
struct Agreed {
    /// Up to this number.
    upto: BTreeMap<ChainId, Sequence>,
    /// The chains of which it said something of entries that are not held, with
    /// what was known of those before. It is of the branch that the source has.
    told: BTreeMap<ChainId, Told>,
    /// The chains of which the source has another branch than what was told is of.
    wrong: Vec<ChainId>,
}

/// What a source that is believed said is outside each part.
#[derive(Default)]
struct Outside {
    /// Whether that explains a header that is held.
    explains: bool,
    /// What it said of entries that are not held, of the chains in
    /// [`Agreed::told`].
    apart: BTreeMap<Part, Spots>,
    /// Whether the rest was not gone through, for want of [`Limits::reading`].
    is_cut: bool,
}

/// What the entries of one reply came to.
#[derive(Default)]
struct Brought {
    taken: Vec<Taken>,
    /// Every entry of the reply that can be read, in its order.
    given: Vec<(ChainId, EntryId)>,
    /// Whether this node holds more than before.
    is_new: bool,
    /// Whether any was not signed as it says, or has no place in its chain.
    is_bad: bool,
    /// The chains that there was no room for.
    unfit: BTreeSet<ChainId>,
    /// The chains that this node keeps no more of than a note, with the
    /// furthest entry that was given.
    left: BTreeMap<ChainId, LeftOut>,
    /// The chains that this node does not copy or cannot hold.
    untaken: BTreeSet<ChainId>,
    /// Whether the rest of the reply was not read, since what there is to note
    /// of it takes more than [`Limits::reading`].
    is_cut: bool,
}

impl Brought {
    /// About the bytes that this takes.
    fn size(&self) -> usize {
        const EACH: usize = size_of::<(ChainId, EntryId)>();
        let chains = self.unfit.len().saturating_add(self.untaken.len());
        let left = self.left.len().saturating_mul(size_of::<LeftOut>());
        // NOTE(ts): a list that grows has room for twice what is in it.
        [
            self.given.len().saturating_mul(EACH),
            self.taken.len().saturating_mul(size_of::<Taken>()),
            chains.saturating_mul(size_of::<ChainId>()),
            left,
        ]
        .into_iter()
        .fold(0, usize::saturating_add)
        .saturating_mul(2)
    }
}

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

    /// The roots this node was told to copy, or holds an entry of.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn roots(&self) -> Result<BTreeSet<Root>, JournalError> {
        self.running()?;
        let wanted = self.walks.wants.keys();
        Ok(wanted.chain(self.engine.roots()).copied().collect())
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
                self.add_all(&root, into, &known.outside);
            }
            held.insert(part.clone(), extent);
        }
        let told: Vec<_> = self
            .walks
            .told
            .get(&root)
            .into_iter()
            .flat_map(BTreeMap::values)
            .map(|told| Self::told_for(told, held.keys()))
            .collect();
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
        let is_same = held.keys().eq(&was);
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
        notes.extend(told.iter().map(|told| told_note(&root, told)));
        self.note(notes, |node| {
            let by_chain = node.walks.told.entry(root).or_default();
            by_chain.extend(told.into_iter().map(|told| (told.head.chain, told)));
            node.walks.wants.insert(root, wants);
            // NOTE(ts): an answer that is worked on begins anew with a turn. So one
            // of a program that says the same again and again would have no end.
            if !is_same {
                node.walks.turn = node.walks.turn.wrapping_add(1);
            }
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
        for chain in self
            .walks
            .told
            .get(&root)
            .into_iter()
            .flat_map(BTreeMap::keys)
        {
            keys.push(told_key(&root, *chain));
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
        for (source, charges) in self.walks.charged.get(&root).into_iter().flatten() {
            keys.extend(charges.keys().map(|id| charge_key(&root, source, id)));
        }
        keys.extend(
            self.left_out(&root)
                .map(|left| left_key(&root, left.head.chain)),
        );
        if let Some(labels) = self.walks.labels.get(&root) {
            keys.extend(labels.notes.iter().cloned());
        }
        let notes = keys.into_iter().map(NoteEdit::Remove).collect();
        self.note(notes, |node| {
            node.walks.wants.remove(&root);
            node.walks.held.remove(&root);
            node.walks.turn = node.walks.turn.wrapping_add(1);
            node.walks.given.remove(&root);
            node.walks.told.remove(&root);
            node.walks.labels.remove(&root);
            node.walks.bookmarks.remove(&root);
            node.walks.charged.remove(&root);
            node.walks.left_out.remove(&root);
            node.walks.short.remove(&root);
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
        // NOTE(ts): of a chain that is left out the furthest entry that was seen.
        // Else no walk would make two nodes the same.
        let mut tips: BTreeMap<ChainId, Vec<EntryId>> = self
            .told_chains(root)
            .into_iter()
            .map(|chain| (chain, self.engine.tips(&chain)))
            .collect();
        tips.extend(
            self.left_out(root)
                .map(|left| (left.head.chain, vec![left.head.entry])),
        );
        let tips: Vec<_> = tips
            .into_iter()
            .flat_map(|(chain, ids)| ids.into_iter().map(move |id| (chain, id)))
            .collect();
        let none = BTreeSet::new();
        Ok(newest_digest(
            &tips,
            self.walks.wants.get(root).unwrap_or(&none),
        ))
    }

    /// Adds what `from` has to `into`.
    fn add_all(&self, root: &Root, into: &mut Spots, from: &Spots) {
        for (chain, first, last) in from.runs() {
            into.add_run(chain, first, last, |end, start| {
                self.joins(root, &chain, end, start)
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
    /// end it goes through all of it once. A walk that is cut in that last
    /// pass is gone on with as well, so walks that are always cut come to
    /// [`End::Through`] too.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed. A stopped node does
    /// not know what it wants, and a walk of nothing would end at once as
    /// one that lacks nothing.
    pub fn walk(&self, root: Root, source: PublicKey) -> Result<Walk, JournalError> {
        self.walk_within(root, source, Limits::default())
    }

    /// As [`Node::walk`], with what a source that is not believed yet may cost
    /// this node.
    ///
    /// # Errors
    ///
    /// As [`Node::walk`].
    pub fn walk_within(
        &self,
        root: Root,
        source: PublicKey,
        limits: Limits,
    ) -> Result<Walk, JournalError> {
        self.running()?;
        let mut walk = Walk {
            root,
            source,
            limits,
            stage: Stage::Entries,
            pass: Pass::First,
            after: None,
            until: None,
            bare: false,
            skipped: false,
            unfit: 0,
            unfit_entries: 0,
            pace: None,
            known: BTreeMap::new(),
            shared: BTreeMap::new(),
            strange: BTreeSet::new(),
            tips: BTreeMap::new(),
            parts: Vec::new(),
            digest: [0; 32],
            next: None,
            walked: None,
            spent: 0,
            slow: None,
            is_cramped: false,
            began: self.untold(&root),
            tally: Tally::default(),
            settled: Tally::default(),
            room: 0,
            owed: Owed::default(),
            says: limits.unproved,
            passed: BTreeMap::new(),
            queue: VecDeque::new(),
            queued: Spots::default(),
            asked: Vec::new(),
            labels: Labels::default(),
            placed: BTreeMap::new(),
            blind: Spots::default(),
            named: <(BTreeSet<_>, BTreeSet<_>)>::default(),
            followed: None,
            apart: self.told_apart(&root),
            names: (self.starts, self.engine.named_so_far()),
            heard: BTreeSet::new(),
        };
        if self.walks.wants.get(&root).is_none_or(BTreeSet::is_empty) {
            walk.stage = Stage::Done(End::Through);
        } else {
            walk.room = self.room(&walk);
            walk.strange = self
                .unbelieved(&walk)
                .filter_map(|(id, _)| Some(self.engine.kept(id)?.chain))
                .filter(|chain| !self.tells(&root, chain))
                .collect();
            self.resume(&mut walk);
            self.advance(&mut walk);
            // NOTE(ts): what the last walk had left to ask is settled by now. An
            // end without one reply would leave the place where it is, and each
            // walk from then on would end so.
            if walk.is_done() {
                walk.begin_again(Pass::Again);
            }
        }
        Ok(walk)
    }

    /// What this node keeps of the source of `walk` and still does not
    /// believe, with its bytes.
    fn unbelieved(&self, walk: &Walk) -> impl Iterator<Item = (&EntryId, usize)> {
        self.charges(&walk.root, &walk.source)
            .filter(|(id, _)| !self.is_settled(id))
    }

    fn charges(&self, root: &Root, source: &PublicKey) -> impl Iterator<Item = (&EntryId, usize)> {
        let charged = self.walks.charged.get(root);
        charged
            .and_then(|by| by.get(source))
            .into_iter()
            .flatten()
            .map(|(id, size)| (id, *size))
    }

    /// The bytes there are left for what the source gives and this node does
    /// not believe.
    fn room(&self, walk: &Walk) -> usize {
        self.unbelieved(walk)
            .fold(walk.limits.unproved, |room, (_, size)| {
                room.saturating_sub(size)
            })
    }

    /// The bytes that this node keeps of what `source` gave of `root` without
    /// believing it, which [`Limits::unproved`] limits.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn unbelieved_bytes(&self, root: &Root, source: &PublicKey) -> Result<usize, JournalError> {
        self.running()?;
        let kept = self.charges(root, source);
        let kept = kept.filter(|(id, _)| !self.is_settled(id));
        Ok(kept.fold(0, |sum, (_, size)| sum.saturating_add(size)))
    }

    /// Whether an entry that was charged takes no room any more: it counts by
    /// now, or was never stored.
    fn is_settled(&self, id: &EntryId) -> bool {
        self.engine.kept(id).is_none_or(|kept| {
            self.engine
                .standing(id)
                .is_some_and(|standing| self.counts(kept, &standing.verdict))
        })
    }

    /// Whether `kept`, which stands as `verdict` says, can change what this
    /// node shows or serves: its signer has the right to write there, and
    /// nothing speaks against it.
    fn counts(&self, kept: &Kept, verdict: &Verdict) -> bool {
        // NOTE(ts): what names a statement of another root, or a lender that is
        // known by another root, would wait if this node did not hold that one.
        // So it counts as if it did.
        let is_sound = matches!(
            verdict,
            Verdict::Accepted | Verdict::Withheld | Verdict::Pending(_) | Verdict::Unjudged(_)
        ) || self.engine.elsewhere(kept, verdict).is_some()
            || Engine::is_refused_by_lender(kept, verdict);
        is_sound && self.engine.right(kept) == Right::Yes
    }

    /// What becomes of an entry that the source of `walk` gives. All that a
    /// node of the owner gives is kept. The two entries that say who owns a
    /// root are taken always. Their ids are known before they come.
    fn place(&mut self, walk: &mut Walk, kept: &Kept, size: usize) -> Result<Place, JournalError> {
        // A founding comes here only when it is of the root, or when something
        // under the root waits for it.
        if kept.founds.is_some()
            || self.engine.lists(&walk.root, &walk.source)
            || self.counts(kept, &self.engine.would(kept).verdict)
        {
            return Ok(Place::Free);
        }
        if self.engine.right(kept) == Right::No {
            return Ok(Place::LeftOut);
        }
        if walk.room < size {
            walk.unfit = walk.unfit.saturating_add(size);
            walk.unfit_entries = walk.unfit_entries.saturating_add(size);
            return Ok(Place::Unfit);
        }
        walk.room = walk.room.saturating_sub(size);
        let (root, source, id) = (walk.root, walk.source, kept.id);
        let bytes = u64::try_from(size).unwrap_or(u64::MAX).to_be_bytes();
        // NOTE(ts): before the entry. A charge for one that was never stored
        // takes no room, and an entry without its charge would for good.
        let note = keep(charge_key(&root, &source, &id), bytes.to_vec());
        self.note(vec![note], |node| {
            let charged = node.walks.charged.entry(root).or_default();
            charged.entry(source).or_default().insert(id, size);
        })?;
        Ok(Place::Charged)
    }

    /// The key and the root of `chain`, also of one that is left out.
    pub(in crate::node) fn opening_of(&self, chain: &ChainId) -> Option<(PublicKey, Root)> {
        let noted = || {
            let mut roots = self.walks.left_out.iter();
            roots.find_map(|(root, left)| Some((left.get(chain)?.key, *root)))
        };
        self.engine.opening(chain).or_else(noted)
    }

    /// Notes these chains as left out, up to the furthest entry that was given.
    /// Answers whether any was not noted before.
    fn note_left_out(
        &mut self,
        root: Root,
        mut left: BTreeMap<ChainId, LeftOut>,
    ) -> Result<bool, JournalError> {
        let noted = self.walks.left_out.get(&root);
        let was = |chain: &ChainId| noted.and_then(|noted| noted.get(chain));
        left.retain(|chain, left| was(chain).is_none_or(|was| was.head.number < left.head.number));
        let is_new = left.keys().any(|chain| was(chain).is_none());
        let edits = left
            .iter()
            .map(|(chain, left)| keep(left_key(&root, *chain), left.encode()))
            .collect();
        self.note(edits, |node| {
            node.walks.left_out.entry(root).or_default().extend(left);
        })?;
        Ok(is_new)
    }

    /// Forgets that the chain of `id` is left out, once this node holds an entry
    /// as far on as was seen. Whatever is missing before that one is a gap by
    /// itself.
    pub(in crate::node) fn end_left_out(
        &mut self,
        root: Root,
        id: &EntryId,
    ) -> Result<(), JournalError> {
        let Some(kept) = self.engine.kept(id) else {
            return Ok(());
        };
        let (chain, number) = (kept.chain, kept.number);
        let noted = self.walks.left_out.get(&root);
        let noted = noted.and_then(|noted| noted.get(&chain));
        if noted.is_none_or(|left| left.head.number > number) {
            return Ok(());
        }
        self.note(vec![NoteEdit::Remove(left_key(&root, chain))], |node| {
            if let Some(noted) = node.walks.left_out.get_mut(&root) {
                noted.remove(&chain);
            }
        })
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
            Stage::Entries => {
                let ask = self.ask_entries(walk, space).encode();
                walk.digest = Ask::digest_of(&ask);
                Some(ask)
            }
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
                        walk.queued = Spots::default();
                        walk.followed = None;
                    } else {
                        let headers = self.unknown_headers(&walk.root);
                        walk.queue_new(headers);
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
                        let headers = self.to_follow(walk, &followed);
                        walk.queue_new(headers);
                    }
                }
                // NOTE(ts): what an entry rests on can be what names a signer,
                // as the sign-in of a browser does. Then a chain counts that
                // no header was asked about, and nothing asks after this.
                Stage::Rests if walk.named != self.named(&walk.root) => {
                    walk.stage = Stage::Headers;
                }
                Stage::Rests => self.end_pass(walk),
            }
        }
    }

    /// Ends a walk that came to the end of what it asks. One that began in the
    /// middle goes through all of it first. One for which more came to have its
    /// place in the last pass does that once.
    fn end_pass(&self, walk: &mut Walk) {
        walk.room = self.room(walk);
        // NOTE(ts): a signer can be named after the walk went past its chain. The
        // source gives all of a chain that it was not asked of by name, unless
        // the asker has no part in it. Then what came out of its place there is
        // asked for once the chain is listed.
        let apart = self.told_apart(&walk.root);
        let is_late = !apart.is_subset(&walk.apart) || self.is_passed_over(walk);
        walk.apart = apart;
        walk.names = (self.starts, self.engine.named_so_far());
        walk.heard.clear();
        if walk.pass == Pass::Rest {
            walk.begin_again(Pass::Again);
        } else if is_late && walk.pass != Pass::Last {
            walk.begin_again(Pass::Last);
        } else {
            walk.stage = Stage::Done(if walk.unfit > 0 {
                walk.too_small()
            } else if walk.skipped || is_late || self.is_owed(walk) {
                End::BrokenOff
            } else {
                End::Through
            });
        }
    }

    /// Whether a signer was named in this pass and the source gave nothing of its
    /// chain. The source can have held some of it all the time. It passes a
    /// chain over without a word until something it holds names the signer, and
    /// that can come to it after it went past, as a sign-in does to what was
    /// written in it.
    fn is_passed_over(&self, walk: &Walk) -> bool {
        let (starts, names) = walk.names;
        let before = if starts == self.starts { names } else { 0 };
        let mut named = self.engine.named_since(walk.root, before);
        named.any(|chain| !walk.heard.contains(&chain))
    }

    /// The chains that count and of which this node holds an entry without the
    /// one before it, or left something out that counts by now.
    fn told_apart(&self, root: &Root) -> BTreeSet<ChainId> {
        let is_apart = |chain: &ChainId| {
            let mut waiting = self.engine.unjudged(chain);
            waiting.any(|id| !self.engine.is_linked(id))
        };
        let left = self.left_out(root);
        let left = left.filter(|left| !self.is_left_out(root, left));
        self.told_after(root, None)
            .filter(is_apart)
            .chain(left.map(|left| left.head.chain))
            .collect()
    }

    /// Whether the source gave an entry that this node could not take, for want
    /// of the one before it or of room, and never gave it again.
    fn is_owed(&self, walk: &Walk) -> bool {
        walk.owed.is_more
            || walk.owed.named.iter().any(|(id, is_whole)| {
                !self.is_here(&walk.root, id)
                    || *is_whole && !self.engine.kept(id).is_some_and(Kept::is_full)
            })
    }

    /// Has a new walk go on where the last one from its source was cut.
    ///
    /// The first walk from a source goes on where one from a node of the owner
    /// was, since what that one gave need not be asked for again to come to
    /// the later chains. What it did not have shows when this walk goes
    /// through all of it, or the next one does.
    fn resume(&self, walk: &mut Walk) {
        let Some(bookmarks) = self.walks.bookmarks.get(&walk.root) else {
            return;
        };
        let own = bookmarks.get(&walk.source).cloned();
        let Some(bookmark) = own.or_else(|| {
            let (_, furthest) = bookmarks
                .iter()
                .filter(|(of, _)| self.engine.lists(&walk.root, of))
                .max_by_key(|(_, bookmark)| *bookmark)?;
            Some(Bookmark::at(self.borrowed(&walk.root, &furthest.place)))
        }) else {
            return;
        };
        walk.spent = bookmark.spent;
        walk.skipped = bookmark.skipped;
        walk.unfit = usize::try_from(bookmark.unfit).unwrap_or(usize::MAX);
        walk.unfit_entries = walk.unfit;
        if bookmark.again {
            walk.pass = Pass::Resumed;
        } else if !matches!(bookmark.place, Stop::Entries { after: None, .. }) {
            walk.pass = Pass::Rest;
        }
        match bookmark.place {
            Stop::Entries {
                after,
                walked,
                known,
                shared,
            } => {
                walk.after = after;
                walk.walked = walked;
                walk.known = known
                    .into_iter()
                    .map(|(chain, back)| {
                        let ids = match back {
                            LookBack::Older => self.further_back(&chain),
                            LookBack::Nothing => Vec::new(),
                        };
                        (chain, ids)
                    })
                    .collect();
                walk.shared = shared;
            }
            Stop::Headers(next) => {
                walk.stage = Stage::Headers;
                walk.named = self.named(&walk.root);
                let headers = self.unknown_headers(&walk.root);
                walk.queue_new(headers);
                walk.queue = from(next, std::mem::take(&mut walk.queue));
            }
            Stop::Follow(next) => {
                let followed = self.followed(walk);
                walk.stage = Stage::Follow;
                walk.followed = Some(followed.len());
                let headers = self.to_follow(walk, &followed);
                walk.queue_new(headers);
                walk.queue = from(next, std::mem::take(&mut walk.queue));
            }
            Stop::Rests(next) => {
                walk.stage = Stage::Rests;
                walk.queue = from(next, self.rests(&walk.root, &self.followed(walk)));
            }
        }
    }

    /// Where a source goes on after the walk of a node of the owner that came to
    /// `place`.
    fn borrowed(&self, root: &Root, place: &Stop) -> Stop {
        let Stop::Entries { after, walked, .. } = place else {
            // What nothing explains yet is worth asking the next one about.
            return Stop::Headers(Next::FIRST);
        };
        // NOTE(ts): the other source can have given a chain that this node keeps
        // nothing of, and this one is not told of it.
        let held = after.and_then(|after| {
            let mut upto = self.told_chains(root).into_iter().rev();
            upto.find(|chain| *chain <= after && self.engine.last(chain).is_some())
        });
        let Some(held) = held else {
            // No chain was passed, so this walk says for itself which parts its
            // source knows.
            return Bookmark::START.place;
        };
        // NOTE(ts): two sources that each gave some of the chains from the
        // founding on gave all of them between them.
        Stop::Entries {
            after: Some(held),
            walked: walked.clone(),
            known: BTreeMap::new(),
            shared: BTreeMap::new(),
        }
    }

    /// Where `walk` goes on when it is cut now. `None` when that is at the
    /// start.
    fn bookmark(&self, walk: &Walk) -> Option<Bookmark> {
        let is_ahead = |chain: &ChainId| Some(*chain) > walk.after;
        let next = walk.queue.front().map(Item::next);
        let place = match walk.stage {
            Stage::Done(_) => return None,
            Stage::Headers => Stop::Headers(next?),
            Stage::Follow => Stop::Follow(next?),
            Stage::Rests => Stop::Rests(next?),
            Stage::Entries => Stop::Entries {
                after: walk.after,
                // NOTE(ts): only a node of the owner knows that for another.
                walked: if self.engine.lists(&walk.root, &walk.source) {
                    walk.walked.clone()
                } else {
                    walk.walked.as_ref().map(|_| BTreeSet::new())
                },
                known: walk
                    .known
                    .iter()
                    .filter(|(chain, _)| is_ahead(chain))
                    .map(|(chain, ids)| {
                        let back = if ids.is_empty() {
                            LookBack::Nothing
                        } else {
                            LookBack::Older
                        };
                        (*chain, back)
                    })
                    .collect(),
                shared: walk
                    .shared
                    .iter()
                    .filter(|(chain, _)| is_ahead(chain))
                    .map(|(chain, ids)| (*chain, ids.clone()))
                    .collect(),
            },
        };
        let bookmark = Bookmark {
            place,
            again: matches!(walk.pass, Pass::Again | Pass::Resumed | Pass::Last),
            spent: walk.spent,
            skipped: walk.skipped || self.is_owed(walk),
            unfit: u64::try_from(walk.unfit).unwrap_or(u64::MAX),
        };
        (bookmark != Bookmark::START).then_some(bookmark)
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
        // At the end of a walk what is believed by now is no charge any more.
        let settled: Vec<EntryId> = if walk.is_done() {
            let is_listed = self.engine.lists(&root, &source);
            self.charges(&root, &source)
                .filter(|(id, _)| is_listed || self.is_settled(id))
                .map(|(id, _)| *id)
                .collect()
        } else {
            Vec::new()
        };
        let paid = settled
            .iter()
            .map(|id| NoteEdit::Remove(charge_key(&root, &source, id)));
        let notes = changed
            .iter()
            .map(|(of, bookmark)| {
                let key = bookmark_key(&root, of);
                match bookmark {
                    Some(bookmark) => keep(key, bookmark.encode()),
                    None => NoteEdit::Remove(key),
                }
            })
            .chain(paid)
            .collect();
        self.note(notes, |node| {
            if let Some(charged) = node.walks.charged.get_mut(&root)
                && let Some(charges) = charged.get_mut(&source)
            {
                for id in &settled {
                    charges.remove(id);
                }
                if charges.is_empty() {
                    charged.remove(&source);
                }
            }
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
        let chains = self.own_after(walk, walk.after);
        let mut tips = BTreeMap::new();
        let mut size = 0_usize;
        let mut last = None;
        let mut until = None;
        for chain in chains {
            // NOTE(ts): an ask names no chain that this node holds nothing of,
            // such as one that another source gave and it left out.
            let ids = self.to_list(walk, &chain);
            if ids.is_empty() {
                continue;
            }
            size = size.saturating_add(ids.len().saturating_mul(2).saturating_mul(ID_BYTES));
            // NOTE(ts): an ask that listed every chain could be too long to
            // send, so it is of as many as there is room for. It is counted
            // anew each time, since what a source gave can make it longer.
            if !tips.is_empty() && size > space {
                until = last;
                break;
            }
            tips.insert(chain, ids);
            last = Some(chain);
        }
        walk.until = until;
        walk.tips = tips;
        walk.parts = self.walks.asked_parts(&root);
        walk.bare = self.engine.owner(&root).is_err();
        walk.asked_entries()
    }

    /// The entries of `chain` that this node says it has.
    pub(super) fn to_list(&self, walk: &Walk, chain: &ChainId) -> BTreeSet<EntryId> {
        let mut ids: BTreeSet<_> = walk
            .known
            .get(chain)
            .map_or_else(|| self.engine.tips(chain), Vec::clone)
            .into_iter()
            .collect();
        ids.extend(walk.shared.get(chain).into_iter().flatten());
        ids
    }

    /// Whether the next ask lists other entries of `chain` than the last one.
    fn lists_anew(&self, walk: &Walk, chain: &ChainId) -> bool {
        let is_asked = Some(*chain) > walk.after && walk.until.is_none_or(|last| *chain <= last);
        let listed = walk.tips.get(chain).cloned().unwrap_or_default();
        is_asked && listed != self.to_list(walk, chain)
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
            // NOTE(ts): a source names one entry for all numbers of a chain. What
            // is not held here may be of another branch than what is, so it is
            // asked about apart.
            if let Item::Run(chain, from, _) = item
                && !is_new
                && self.is_past_held(&root, chain, *from)
            {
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
            Stage::Rests if is_under && !parts.contains(&Part::Of(Scope::Root)) => {
                parts.push(Part::Of(Scope::Root));
            }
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
        headers.past.extend(self.unheld_removals(root));
        for head in self.engine.reported(root) {
            // NOTE(ts): it goes on after what an owner's node said before. So a
            // long run that no walk gets through is behind this node all the same
            // after some.
            let told = self.told(root, &head.chain);
            if let Some(from) = self.first_untold(root, &parts, told, head) {
                // NOTE(ts): what was told is of a branch that ends earlier. The
                // source names its entry there, which shows whether the later one
                // is of the same.
                let end = told.map(|told| told.head.number);
                let runs = headers.unheld.entry(head.chain).or_default();
                match end.filter(|end| (from..head.number).contains(end)) {
                    Some(end) => {
                        runs.push((from, end));
                        runs.extend(end.next().map(|next| (next, head.number)));
                    }
                    None => runs.push((from, head.number)),
                }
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
    /// that are wanted, the offers, what was said through a session, and the
    /// grants and logins of a principal whose nodes are not known.
    fn rests(&self, root: &Root, followed: &BTreeSet<EntityRef>) -> VecDeque<Item> {
        let parts = self.walks.asked_parts(root);
        let waits = |kept: &&Kept| {
            let is_offer = self.is_wanted_offer(kept);
            // NOTE(ts): what was said through a session waits for how the
            // person signed in, and is given whole to who needs it.
            let is_through = matches!(&kept.body, Body::Read(Content::Through(_)));
            (is_offer || is_through || change_of(kept).is_some())
                && self.engine.is_linked(&kept.id)
                && self.engine.standing(&kept.id).is_some_and(|now| {
                    waits_for_basis(&now.verdict)
                        || self.engine.elsewhere(kept, &now.verdict).is_some()
                })
                && (is_offer || is_through || parts.iter().any(|part| is_of(kept, part, followed)))
        };
        let waiting: BTreeSet<_> = self
            .engine
            .rooted(root)
            .flat_map(|chain| self.engine.unjudged(chain))
            // NOTE(ts): what names a statement of another root is asked about as
            // if this node did not hold that one.
            .chain(self.engine.crossed(root))
            .filter_map(|id| self.engine.kept(id))
            .filter(waits)
            .map(|kept| kept.id)
            .chain(self.engine.unfounded(root))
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
        if walk.is_done() {
            return Ok(Vec::new());
        }
        // NOTE(ts): a reply can arrive after this node was told to copy nothing
        // more. What it noted of it then nothing would remove.
        if !self.walks.wants.contains_key(&walk.root) {
            walk.stage = Stage::Done(End::BrokenOff);
            return Ok(Vec::new());
        }
        let taken = self.take_answer(walk, reply)?;
        walk.settle();
        self.look_how_far(walk);
        self.advance(walk);
        self.note_bookmark(walk)?;
        self.note_short(walk);
        Ok(taken)
    }

    /// Of a walk that ended slow, looks whether the next one begins further on.
    ///
    /// NOTE(ts): once, at the end. A source can take back with one reply what it
    /// said with another.
    fn look_how_far(&self, walk: &mut Walk) {
        if let Stage::Done(End::Slow { is_noted, .. }) = &mut walk.stage {
            *is_noted = self.is_further(&walk.root, &walk.began);
        }
    }

    /// Notes in memory whether there was no room for what the source gave, once
    /// a walk from it is over.
    fn note_short(&mut self, walk: &Walk) {
        let short = self.walks.short.entry(walk.root).or_default();
        match walk.end() {
            Some(End::RoomTooSmall { needs }) => drop(short.insert(walk.source, needs)),
            // It gives nothing now, and what it gave is lacked as before.
            Some(End::Refused) | None => {}
            Some(_) => drop(short.remove(&walk.source)),
        }
        if short.is_empty() {
            self.walks.short.remove(&walk.root);
        }
    }

    fn take_answer(&mut self, walk: &mut Walk, reply: &[u8]) -> Result<Vec<Taken>, JournalError> {
        match (walk.stage, Reading::of(reply)) {
            (_, Ok(Reading::Nothing)) => {
                walk.stage = Stage::Done(End::Refused);
                Ok(Vec::new())
            }
            (
                Stage::Entries,
                Ok(Reading::Entries {
                    entries,
                    walked,
                    heads,
                    more,
                }),
            ) => self.take_page(walk, entries, &walked, &heads, more),
            (
                Stage::Headers | Stage::Follow | Stage::Rests,
                Ok(Reading::Named {
                    entries,
                    by,
                    outside,
                    labels,
                    done: done @ 1..,
                }),
            ) => {
                // NOTE(ts): what it says is of what was asked. A receipt that
                // it gives can name more of the same chain.
                let agreed = self.agreed(walk, &by);
                let brought = self.take_entries(walk, entries)?;
                if walk.is_done() {
                    return Ok(brought.taken);
                }
                if !brought.is_cut && self.take_facts(walk, agreed, outside, labels)? {
                    self.go_past(walk, done);
                } else {
                    walk.ask_less();
                }
                Ok(brought.taken)
            }
            _ => {
                walk.stage = Stage::Done(End::Fault(Fault::NoAnswer));
                Ok(Vec::new())
            }
        }
    }

    fn take_page(
        &mut self,
        walk: &mut Walk,
        entries: Listed<'_, &[u8]>,
        walked: &Listed<'_, u64>,
        heads: &Listed<'_, ChainHead>,
        more: bool,
    ) -> Result<Vec<Taken>, JournalError> {
        let brought = self.take_entries(walk, entries)?;
        if walk.is_done() {
            return Ok(brought.taken);
        }
        walk.next = (more && !brought.is_cut)
            .then(|| brought.given.iter().map(|(_, id)| *id).collect::<Vec<_>>())
            .and_then(|given| self.following(walk, &given));
        // NOTE(ts): what was not read is as good as not given.
        let more = more || brought.is_cut;
        self.note_shared(walk, &brought.taken);
        // NOTE(ts): it can hold these and not have listed them, since nothing
        // it holds names their signer. Listed, they are not given again.
        for (chain, id) in &brought.given {
            if self.is_here(&walk.root, id) && !self.tells(&walk.root, chain) {
                walk.strange.insert(*chain);
            }
        }
        walk.heard
            .extend(brought.given.iter().map(|(chain, _)| *chain));
        let before = walk.after;
        if more {
            self.go_on(walk, &brought, walked, heads);
        } else if !self.look_back(walk, heads) && !brought.is_bad {
            walk.count_walked(walked);
            // What it gave last, and this node cannot take.
            walk.skipped |= !brought.untaken.is_empty();
            walk.after = walk.until.take();
            if walk.after.is_none() {
                self.note_walked(walk)?;
                walk.stage = Stage::Headers;
                walk.tally.passed = walk.tally.passed.saturating_add(1);
            }
        }
        let next = self.own_after(walk, before).next();
        if next.is_some_and(|next| Some(next) <= walk.after) {
            walk.tally.passed = walk.tally.passed.saturating_add(1);
        }
        Ok(brought.taken)
    }

    /// The chains past `after` that this node knows of by itself, by their id.
    fn own_after(&self, walk: &Walk, after: Option<ChainId>) -> impl Iterator<Item = ChainId> {
        let from = after.map_or(Bound::Unbounded, Bound::Excluded);
        let left = self.walks.left_out.get(&walk.root).into_iter();
        let left = left.flat_map(move |left| left.range((from, Bound::Unbounded)));
        merged(
            merged(
                self.told_after(&walk.root, after),
                past(Some(&walk.strange), after),
            ),
            left.map(|(chain, _)| *chain),
        )
    }

    /// Goes on after a page that is not the last one of an ask.
    fn go_on(
        &self,
        walk: &mut Walk,
        brought: &Brought,
        walked: &Listed<'_, u64>,
        heads: &Listed<'_, ChainHead>,
    ) {
        // NOTE(ts): a reply with nothing new still gets the walk further when
        // the next ask lists more. Another source can have brought the same
        // since the last one.
        let given: BTreeSet<_> = brought.given.iter().map(|(chain, _)| chain).collect();
        let is_anew = given
            .into_iter()
            .any(|chain| self.tells(&walk.root, chain) && self.lists_anew(walk, chain));
        if is_anew {
            walk.tally.passed = walk.tally.passed.saturating_add(1);
        }
        let before = walk.after;
        if walk.bare {
            // The foundings came, and this build cannot tell from them who
            // owns the root. It would ask for them for ever.
            if !brought.is_new
                && !brought.given.is_empty()
                && self.engine.owner(&walk.root).is_err()
            {
                walk.stage = Stage::Done(End::BrokenOff);
            }
            return;
        }
        self.go_past_given(walk, brought, walked, heads);
        if walk.after == before && !brought.is_new && !is_anew {
            // It may be that this node takes none of what the source gave.
            // It goes on with the chains after that.
            let last = brought.given.iter().map(|(chain, _)| *chain).max();
            if last > walk.after {
                walk.skipped = true;
                walk.after = last;
                walk.count_walked(walked);
            }
        }
    }

    /// Moves the walk past the chains of a page that is not the last one. A
    /// source gives them by their id, so of each before the one that the page
    /// ends in it gave all it has.
    fn go_past_given(
        &self,
        walk: &mut Walk,
        brought: &Brought,
        walked: &Listed<'_, u64>,
        heads: &Listed<'_, ChainHead>,
    ) {
        let Some((open, _)) = brought.given.last() else {
            return;
        };
        // NOTE(ts): it stays before a chain that it has to ask of again: the
        // one that the page ends in, one with an entry that this node did not
        // take, and one that the source knows another branch of. One that is
        // left out it goes past, or a source would pay for each of them.
        let refused = brought
            .given
            .iter()
            .filter(|(_, id)| {
                let kept = self.engine.kept(id);
                kept.is_none_or(|kept| kept.root != walk.root)
            })
            .map(|(chain, _)| *chain);
        let apart = heads
            .clone()
            .filter(|head| !self.has_head(&walk.root, head))
            .map(|head| head.chain);
        let stop = refused
            .chain([*open])
            .filter(|chain| !brought.left.contains_key(chain))
            .chain(apart)
            .min();
        let past = walk
            .tips
            .keys()
            .chain(brought.given.iter().map(|(chain, _)| chain))
            .filter(|chain| *chain <= open && stop.is_none_or(|stop| **chain < stop))
            .max()
            .copied();
        if past > walk.after {
            walk.after = past;
            walk.count_walked(walked);
        }
    }

    /// Goes further back in the chains of which the source knew no entry that
    /// was listed, when it has one that this node does not. Answers whether
    /// there is one to ask again for.
    fn look_back(&self, walk: &mut Walk, heads: &Listed<'_, ChainHead>) -> bool {
        let mut again = false;
        let mut of: BTreeMap<ChainId, bool> = BTreeMap::new();
        // NOTE(ts): only of chains that were listed. The source could name
        // others without end.
        for head in heads
            .clone()
            .filter(|head| walk.tips.contains_key(&head.chain))
        {
            *of.entry(head.chain).or_default() |= !self.has_head(&walk.root, &head);
        }
        for (chain, _) in of.into_iter().filter(|(_, is_new)| *is_new) {
            let known = match walk.known.get(&chain) {
                None => self.further_back(&chain),
                // The two chains differ from their first entry on.
                Some(known) if !known.is_empty() => Vec::new(),
                Some(_) => continue,
            };
            walk.known.insert(chain, known);
            walk.tally.passed = walk.tally.passed.saturating_add(1);
            again = true;
        }
        again
    }

    /// Takes the entries of a reply, as many at once as [`Limits::reading`] has
    /// room for. The walk can be over after any of these pieces.
    fn take_entries(
        &mut self,
        walk: &mut Walk,
        entries: Listed<'_, &[u8]>,
    ) -> Result<Brought, JournalError> {
        let mut brought = Brought::default();
        // NOTE(ts): half of the room is for what is noted of the reply.
        let room = walk.limits.reading.checked_div(2).unwrap_or(0);
        let mut left = entries.peekable();
        let mut is_whole = true;
        loop {
            let slice = next_slice(&mut left, room);
            let (read, taken) = (brought.given.len(), brought.taken.len());
            self.take_slice(walk, &slice, &mut brought)?;
            is_whole &= left.peek().is_none();
            // NOTE(ts): a reply can hold any number of entries that are nothing.
            // So each piece of it counts as a reply does. A piece with an entry
            // that can be read is no fault by itself. Another source may have
            // given the same, or what it rests on is in another piece.
            walk.is_cramped |=
                !is_whole && brought.given.len() > read && walk.tally == walk.settled;
            if left.peek().is_none() {
                break;
            }
            // NOTE(ts): an answer about one header can hold more than there is
            // room for, and no ask is for less. The foundings come before all
            // else as long as one of them is lacking. So what this node had
            // before takes no room, or the walk would never come to the rest.
            let is_same = match walk.stage {
                Stage::Entries => walk.bare && brought.size() > room,
                _ => true,
            };
            if is_same && walk.tally == walk.settled {
                brought.given.truncate(read);
                brought.taken.truncate(taken);
            }
            brought.is_cut = brought.size() > room;
            // The last piece that is read counts at the end of the reply.
            if brought.is_cut {
                break;
            }
            walk.settle();
            if walk.is_done() {
                break;
            }
        }
        if !brought.left.is_empty() {
            brought.is_new |= self.note_left_out(walk.root, brought.left.clone())?;
        }
        Ok(brought)
    }

    fn take_slice(
        &mut self,
        walk: &mut Walk,
        entries: &[&[u8]],
        brought: &mut Brought,
    ) -> Result<(), JournalError> {
        let root = walk.root;
        for (bytes, arrived) in entries.iter().zip(self.read_page(&root, entries)) {
            let Some(arrived) = arrived else {
                brought.is_bad = true;
                continue;
            };
            let header = arrived.header();
            let (entry, chain, number) = (header.id(), header.chain(), header.number());
            // NOTE(ts): a chain that this node holds of another root is one that
            // it does not know here. Else the next asks would tell which ones it
            // holds there.
            let under = header
                .opening()
                .or_else(|| self.opening_of(&chain).filter(|(_, of)| *of == root))
                .map(|(_, under)| under);
            brought.given.push((chain, entry));
            let is_whole = arrived.is_full();
            if brought.unfit.contains(&chain) {
                walk.unfit = walk.unfit.saturating_add(bytes.len());
                walk.unfit_entries = walk.unfit_entries.saturating_add(bytes.len());
                walk.owe(entry, is_whole);
                continue;
            }
            // NOTE(ts): a source gives entries of the root asked for, and the
            // foundings that something held there waits for. A node that took
            // anything else could be made to store what it never asked for. If
            // it took what waits under another root, it would tell so.
            if under != Some(root)
                && !header
                    .founds()
                    .is_some_and(|founded| self.engine.awaits_founding(&founded, Some(&root)))
            {
                if under.is_none() && !brought.untaken.contains(&chain) {
                    brought.is_bad = true;
                    walk.owe(entry, is_whole);
                }
                continue;
            }
            // NOTE(ts): this note speaks of the chain and of what the source
            // did, and of no entry that this node holds. So it may come before
            // the entry. A node that stops in between knows too much of the
            // chain and never too little.
            let is_listed = self.engine.lists(&root, &walk.source);
            if under == Some(root) && is_listed {
                self.note_given(&root, chain)?;
            }
            let was = self.engine.kept(&entry).map(Kept::is_full);
            let mut place = Place::Free;
            let mut left = None;
            let Some(verdict) = self.admit(arrived, |node, kept| {
                place = node.place(walk, kept, bytes.len())?;
                left = Some(LeftOut {
                    key: kept.key,
                    head: kept.head(),
                });
                Ok(matches!(place, Place::Free | Place::Charged))
            })?
            else {
                if let Some(left) = left.filter(|_| place == Place::LeftOut) {
                    // The entries after the first one can be read only once
                    // the key is known.
                    if self.opening_of(&chain).is_none() {
                        brought.is_new |= self.note_left_out(root, [(chain, left)].into())?;
                    }
                    let furthest = brought.left.entry(chain).or_insert(left);
                    if furthest.head.number < left.head.number {
                        *furthest = left;
                    }
                } else {
                    brought.unfit.insert(chain);
                    walk.owe(entry, is_whole);
                }
                continue;
            };
            if let Some(kept) = self.engine.kept(&entry) {
                if Some(kept.is_full()) != was {
                    brought.is_new = true;
                    let count = if place == Place::Charged {
                        &mut walk.tally.kept
                    } else {
                        &mut walk.tally.gained
                    };
                    *count = count.saturating_add(1);
                }
            } else if matches!(verdict, Verdict::Refused(_)) {
                brought.is_bad = true;
                if matches!(verdict, Verdict::Refused(Refusal::BrokenLink)) {
                    walk.owe(entry, is_whole);
                }
            } else {
                brought.untaken.insert(chain);
            }
            brought.taken.push(Taken {
                entry,
                chain,
                number,
                verdict,
            });
        }
        Ok(())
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
            let held = node.walks.held.entry(root).or_default();
            if changed.keys().any(|part| !held.contains_key(part)) {
                node.walks.turn = node.walks.turn.wrapping_add(1);
            }
            held.extend(changed);
        })
    }

    /// Takes what a source says of the entries it was asked about. A source
    /// that is not believed only helps to ask it for more. Answers whether all
    /// of it was gone through. That is not so when it takes more than
    /// [`Limits::reading`] to keep apart what was said and what was not.
    fn take_facts(
        &mut self,
        walk: &mut Walk,
        agreed: Agreed,
        outside: Listed<'_, (u64, ListedCounts<'_>)>,
        labels: Listed<'_, (Option<Placing>, ListedCounts<'_>)>,
    ) -> Result<bool, JournalError> {
        let root = walk.root;
        let believed = self.engine.lists(&root, &walk.source);
        // NOTE(ts): a source can say the same thing any number of times. Each
        // entry is told once of each part, and once which entity it changes,
        // so the work follows what was asked and the length of the reply.
        let Agreed { upto, told, wrong } = agreed;
        let asked = Asked::new(&walk.asked, &upto);
        let reading = walk.limits.reading;
        let most = reading.checked_div(COUNT_BYTES).unwrap_or(0).max(1);
        let outside = if believed {
            self.take_outside(walk, &asked, &told, outside, most)?
        } else {
            Outside::default()
        };
        let mut explains = outside.explains;
        let mut no_entity = Spots::default();
        let (mut new, mut new_size) = (Vec::new(), 0_usize);
        // It is there as it was read, as a note, and once more in the journal.
        let batch = reading.div_euclid(4);
        let mut covered = Covered::new(most);
        // NOTE(ts): some counts of a label at a time, as if each had a label.
        let pieces = labels.flat_map(|(what, mut counts)| {
            std::iter::from_fn(move || {
                let piece: Vec<_> = counts.by_ref().take(most).collect();
                (!piece.is_empty()).then(|| (what.clone(), piece))
            })
        });
        for (what, counts) in pieces {
            // NOTE(ts): which entity one changes is noted of none that is not
            // held. A source gives every header of a chain with such a change to
            // who may be told of it.
            let items = asked.items(counts, &mut covered).filter(|item| match item {
                Item::Run(chain, from, to) if told.contains_key(chain) => {
                    if what.is_none() {
                        no_entity.add_run(*chain, *from, *to, |_, _| false);
                    }
                    false
                }
                _ => true,
            });
            let at = self.unlabeled(walk, believed, what.is_some(), items);
            if at.is_empty() {
                continue;
            }
            let size = label_size(what.as_ref(), &at);
            if !believed {
                let Some(left) = walk.says.checked_sub(size) else {
                    walk.unfit = walk.unfit.saturating_add(size);
                    continue;
                };
                walk.says = left;
            }
            if self.is_blind(what.as_ref()) {
                self.add_all(&root, &mut walk.blind, &at);
                continue;
            }
            if believed && !explains {
                let labels = self.walks.labels.get(&root);
                explains = self.has_header(&root, &at, |kept| {
                    let fork = self.engine.fork_point(&kept.chain);
                    labels.is_some_and(|labels| labels.label(kept, fork).is_some())
                });
            }
            new.push((what, at));
            new_size = new_size.saturating_add(size);
            if believed && new_size > batch {
                self.note_labels(root, &std::mem::take(&mut new))?;
                new_size = 0;
            }
        }
        let is_all = !covered.is_full && !outside.is_cut;
        if believed {
            // NOTE(ts): this node keeps what an owner's node says of an entry
            // for good. That pays for a reply only when it explains a header
            // that is held, since there are no more of those than were given. Of
            // the numbers that a receipt names there is always a new one.
            if explains {
                walk.tally.kept = walk.tally.kept.saturating_add(1);
            }
            self.note_labels(root, &new)?;
            self.note_told(root, told, &wrong, &outside.apart, &no_entity)?;
            return Ok(is_all);
        }
        for (what, at) in &new {
            walk.labels.take(what.as_ref(), at, |chain, end, start| {
                self.joins(&root, chain, end, start)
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
        Ok(is_all)
    }

    /// Keeps what a source that is believed said of headers.
    fn note_labels(
        &mut self,
        root: Root,
        labels: &[(Option<Placing>, Spots)],
    ) -> Result<(), JournalError> {
        let notes = label_note(&root, labels).into_iter().collect();
        self.note(notes, |node| node.keep_labels(root, labels))
    }

    /// Takes what a source that is believed says is outside each part. The
    /// entries of `told` are not held.
    fn take_outside(
        &mut self,
        walk: &Walk,
        asked: &Asked<'_>,
        told: &BTreeMap<ChainId, Told>,
        outside: Listed<'_, (u64, ListedCounts<'_>)>,
        most: usize,
    ) -> Result<Outside, JournalError> {
        let root = walk.root;
        let mut found = Outside::default();
        let mut changed: BTreeMap<Part, Extent> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for (place, counts) in outside {
            let part = usize::try_from(place)
                .ok()
                .and_then(|place| walk.parts.get(place))
                .filter(|part| !matches!(part, Part::Under(_)))
                .filter(|_| seen.insert(place));
            let Some((part, extent)) =
                part.and_then(|part| self.walks.held.get(&root)?.get_key_value(part))
            else {
                continue;
            };
            let extent = changed
                .entry(part.clone())
                .or_insert_with(|| extent.clone());
            let mut covered = Covered::new(most);
            for item in asked.items(counts, &mut covered) {
                if let Item::Run(chain, from, to) = item
                    && told.contains_key(&chain)
                {
                    let apart = found.apart.entry(part.clone()).or_default();
                    apart.add_run(chain, from, to, |_, _| false);
                    continue;
                }
                found.explains |= self.explains(&root, &extent.outside, &item);
                match item {
                    Item::Run(chain, from, to) => {
                        extent.outside.add_run(chain, from, to, |end, start| {
                            self.joins(&root, &chain, end, start)
                        });
                    }
                    Item::Lacks(id) => extent.outside.add_id(id),
                    Item::Rests(_) => {}
                }
            }
            found.is_cut |= covered.is_full;
        }
        changed.retain(|part, extent| {
            self.walks.held.get(&root).and_then(|held| held.get(part)) != Some(extent)
        });
        self.note_extents(root, changed)?;
        Ok(found)
    }

    /// Whether `item`, which is said to be outside a part, has a header that is
    /// held under `root` and that `outside` does not have.
    fn explains(&self, root: &Root, outside: &Spots, item: &Item) -> bool {
        let mut spots = Spots::default();
        match *item {
            Item::Run(chain, from, to) => {
                for (from, to) in outside.outside(&chain, from, to) {
                    spots.add_run(chain, from, to, |_, _| false);
                }
            }
            Item::Lacks(id) if !outside.has_id(&id) => spots.add_id(id),
            Item::Lacks(_) | Item::Rests(_) => {}
        }
        self.has_header(root, &spots, |_| false)
    }

    /// Whether one of these entries is a header that is held under `root` and
    /// is not `known` yet.
    fn has_header(&self, root: &Root, at: &Spots, known: impl Fn(&Kept) -> bool) -> bool {
        self.withheld_in(Some(at)).any(|(_, _, id)| {
            let kept = self.engine.kept(&id);
            kept.is_some_and(|kept| kept.root == *root && !known(kept))
        })
    }

    /// How far this node takes what the source says by number, of each chain.
    ///
    /// A number says something of the branch that the source has. Of what is held
    /// that is the same one up to an entry that both hold. What is not held is
    /// noted with the entry that a receipt names, once the source is known to
    /// have that one in the line that ends what this node has of the chain.
    fn agreed(&self, walk: &Walk, by: &Listed<'_, ChainHead>) -> Agreed {
        let root = &walk.root;
        let mut agreed = Agreed::default();
        let is_believed = self.engine.lists(root, &walk.source);
        for head in by.clone() {
            // NOTE(ts): what a source that is not believed says explains nothing.
            // It may serve to ask for more.
            let is_same = self.has_head(root, &head)
                || !is_believed && self.engine.reported_of(root, &head.chain) == Some(&head);
            if is_same {
                let upto = agreed.upto.entry(head.chain).or_insert(head.number);
                *upto = head.number.max(*upto);
            }
        }
        let mut unheld = BTreeMap::new();
        for item in walk.asked.iter().filter(|_| is_believed) {
            if let Item::Run(chain, from, _) = item
                && self.is_past_held(root, chain, *from)
            {
                agreed.upto.remove(chain);
                unheld.insert(*chain, (*from, BTreeSet::new()));
            }
        }
        let mut wrong = BTreeSet::new();
        for head in by.clone() {
            let Some((_, named)) = unheld.get_mut(&head.chain) else {
                continue;
            };
            let known = self.told(root, &head.chain).map(|told| told.head);
            if known.is_some_and(|known| head.number == known.number && head != known) {
                wrong.insert(head.chain);
            }
            // NOTE(ts): only what this node knows of, so the source cannot make
            // this list long.
            if known == Some(head)
                || self.engine.reported_of(root, &head.chain) == Some(&head)
                || self.has_head(root, &head)
            {
                named.insert(head);
            }
        }
        for (chain, (from, named)) in unheld {
            let known = self.told(root, &chain);
            let known = known.filter(|_| !wrong.contains(&chain));
            if let Some(told) = self.goes_on(root, known, from, &named) {
                agreed.upto.insert(chain, told.head.number);
                agreed.told.insert(chain, told);
            }
        }
        agreed.wrong = wrong.into_iter().collect();
        agreed
    }

    /// What is known of the entries that are not held, before those from `from`
    /// on, in the branch of a source that names these entries of the chain. `None`
    /// when this node cannot tell whether what it has is of that branch.
    fn goes_on(
        &self,
        root: &Root,
        known: Option<&Told>,
        from: Sequence,
        by: &BTreeSet<ChainHead>,
    ) -> Option<Told> {
        let is_named = |head: &ChainHead| {
            self.engine.reported_of(root, &head.chain) == Some(head)
                || known.is_some_and(|known| known.head == *head)
        };
        let named = by.iter().filter(|head| is_named(head));
        let head = *named.max_by_key(|head| head.number)?;
        let has_held = by
            .iter()
            .any(|head| head.number.next() == Some(from) && self.has_head(root, head));
        let mut told = match known {
            Some(known) if by.contains(&known.head) => Told {
                head,
                ..known.clone()
            },
            // Of a branch that may leave what is held earlier it says nothing of
            // the first numbers. So nothing is noted then.
            _ => Told::of(head),
        };
        if has_held {
            // What is held answers for itself.
            let before = from.previous();
            told.no_entity = told.no_entity.max(before);
            for (part, _) in self.walks.parts(root) {
                if let Some(before) = before.filter(|before| told_upto(&told, part) < Some(*before))
                {
                    told.outside.insert(part.clone(), before);
                }
            }
        }
        Some(told)
    }

    /// Notes what a node of the owner said of entries that are not held.
    fn note_told(
        &mut self,
        root: Root,
        told: BTreeMap<ChainId, Told>,
        wrong: &[ChainId],
        outside: &BTreeMap<Part, Spots>,
        no_entity: &Spots,
    ) -> Result<(), JournalError> {
        let held: Vec<Part> = self
            .walks
            .parts(&root)
            .map(|(part, _)| part.clone())
            .collect();
        let mut changed: BTreeMap<ChainId, Option<Told>> =
            wrong.iter().map(|chain| (*chain, None)).collect();
        for (chain, mut told) in told {
            tell(&mut told, &held, outside, no_entity);
            let is_some = told.no_entity.is_some() || !told.outside.is_empty();
            if is_some && self.told(&root, &chain) != Some(&told) {
                changed.insert(chain, Some(told));
            }
        }
        let notes = changed
            .iter()
            .map(|(chain, told)| {
                told.as_ref().map_or_else(
                    || NoteEdit::Remove(told_key(&root, *chain)),
                    |told| told_note(&root, told),
                )
            })
            .collect();
        self.note(notes, |node| {
            let by_chain = node.walks.told.entry(root).or_default();
            for (chain, told) in changed {
                match told {
                    Some(told) => drop(by_chain.insert(chain, told)),
                    None => drop(by_chain.remove(&chain)),
                }
            }
        })
    }

    /// What `told` says of these parts, before those it was of are given up.
    fn told_for<'a>(told: &Told, parts: impl Iterator<Item = &'a Part>) -> Told {
        // NOTE(ts): what is outside all changes is no change of an entity.
        let around = [Part::All, Part::Of(Scope::Root)];
        let around = around.iter().filter_map(|part| told.outside.get(part));
        Told {
            head: told.head,
            outside: parts
                .filter_map(|part| Some((part.clone(), told_upto(told, part)?)))
                .collect(),
            no_entity: around.copied().chain(told.no_entity).max(),
        }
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
    ///
    /// NOTE(ts): a run that was said to change nothing is not new when it is said
    /// again. Else a source that says it with each reply would never be left.
    fn unlabeled(
        &self,
        walk: &Walk,
        believed: bool,
        is_exact: bool,
        items: impl Iterator<Item = Item>,
    ) -> Spots {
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
                        let kept = self.engine.kept(&id);
                        if kept.is_some_and(|kept| kept.root == walk.root && !is_known(kept)) {
                            found.add_run(chain, number, number, |_, _| false);
                        }
                    }
                }
                Item::Run(chain, from, to) => {
                    if labels.is_none_or(|labels| !labels.has_run(&chain, from, to)) {
                        found.add_run(chain, from, to, |_, _| false);
                    }
                }
                Item::Lacks(id) => {
                    let kept = self.engine.kept(&id);
                    if kept.is_some_and(|kept| {
                        kept.root == walk.root && !kept.is_full() && !is_known(kept)
                    }) {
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
                super::facts::joins(engine, &root, chain, end, start)
            });
        }
        for placing in labels.iter().filter_map(|(what, _)| what.as_ref()) {
            self.follow(root, placing);
        }
    }

    /// Notes what a source gave of a chain that is forked or of which it knew
    /// none of the newest: the entries that no other one it gave comes after.
    ///
    /// A source that lacks the end of one branch gives that branch from the
    /// fork on, and one reply can hold only entries this node has. The next
    /// ask lists them, so the source goes on after them.
    fn note_shared(&self, walk: &mut Walk, taken: &[Taken]) {
        for one in taken {
            let is_apart =
                walk.known.contains_key(&one.chain) || self.engine.fork_point(&one.chain).is_some();
            if is_apart && self.engine.is_linked(&one.entry) {
                let ends = walk.shared.entry(one.chain).or_default();
                let passed = walk.passed.entry(one.chain).or_default();
                self.end_branch(ends, passed, &one.entry);
            }
        }
    }

    /// Adds `id` to the `ends` of the branches that a source gave, unless it
    /// comes before one of them.
    ///
    /// NOTE(ts): a source that gives the same entries again, in another order,
    /// must not change what the next ask lists. That would look like one that
    /// gets the walk further, for ever.
    fn end_branch(&self, ends: &mut BTreeSet<EntryId>, passed: &mut Passed, id: &EntryId) {
        let Some(new) = self.engine.kept(id) else {
            return;
        };
        for end in &*ends {
            self.pass_back(passed, end, new.number);
        }
        if passed.all.contains(id) {
            return;
        }
        let least = ends
            .iter()
            .filter_map(|end| self.engine.kept(end))
            .map(|kept| kept.number)
            .min();
        ends.insert(*id);
        if let Some(least) = least {
            self.pass_back(passed, id, least);
        }
        ends.retain(|end| !passed.all.contains(end));
        passed.upto.retain(|end, _| ends.contains(end));
    }

    /// Notes what comes before `end`, down to `number`. What was noted before
    /// is not looked at again.
    fn pass_back(&self, passed: &mut Passed, end: &EntryId, number: Sequence) {
        let mut at = passed.upto.get(end).copied().unwrap_or(*end);
        while let Some(kept) = self.engine.kept(&at).filter(|kept| kept.number > number)
            && let Some(before) = kept.before
        {
            passed.all.insert(before);
            // From an end that this one comes after it was looked at already.
            at = passed.upto.get(&before).copied().unwrap_or(before);
        }
        passed.upto.insert(*end, at);
    }

    /// Drops the first `done` entries of what was asked, as the source counts
    /// them. The walk goes over each once, whatever the source says, so it
    /// ends. To get past all of one item, or past a header that this node holds,
    /// gets it further. A receipt can name a number that is far ahead of what
    /// any node holds, and to go there one by one gets a walk nowhere.
    fn go_past(&self, walk: &mut Walk, done: u64) {
        let was = walk.queue.len();
        let first = walk.queue.front().copied();
        let size = |item: Option<&Item>| item.map_or(0, |item| item.size());
        let before = size(first.as_ref());
        walk.drop_done(done);
        // NOTE(ts): what a reply has no room for is named again in the next
        // ask. So that names about twice as much as this one got through.
        let past = was.saturating_sub(walk.queue.len());
        walk.pace = Some(past.saturating_add(1).saturating_mul(2));
        let is_held = match (first, walk.queue.front()) {
            (Some(Item::Run(chain, from, _)), Some(Item::Run(_, now, _))) => self
                .engine
                .withheld(&chain, from.previous())
                .next()
                .is_some_and(|(number, id)| number < *now && self.is_here(&walk.root, &id)),
            _ => false,
        };
        if past > 0 || is_held {
            walk.tally.passed = walk.tally.passed.saturating_add(1);
        } else {
            // NOTE(ts): a source that has all of the run and little room for a
            // reply goes no faster, and nothing tells one that lies from it.
            let further = before.saturating_sub(size(walk.queue.front()));
            walk.slow = Some(walk.slow.unwrap_or(0).saturating_add(further));
        }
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
const fn waits_for_basis(verdict: &Verdict) -> bool {
    matches!(
        verdict,
        Verdict::Pending(
            Awaiting::Statement(_)
                | Awaiting::Grant(_)
                | Awaiting::Founding(_)
                | Awaiting::Naming(_)
        ) | Verdict::Refused(Refusal::NoAcceptance)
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
    /// The ask for entries that this walk stands at, also when its source came
    /// to it by itself.
    #[must_use]
    pub fn asked_entries(&self) -> Ask {
        let tips = self.tips.iter();
        Ask::Entries {
            root: self.root,
            bare: self.bare,
            after: self.after,
            until: self.until,
            tips: tips
                .flat_map(|(chain, ids)| ids.iter().map(|id| (*chain, *id)))
                .collect(),
            parts: self.parts.clone(),
        }
    }

    /// Goes through all of it once more.
    fn begin_again(&mut self, pass: Pass) {
        self.pass = pass;
        self.stage = Stage::Entries;
        self.after = None;
        self.until = None;
        self.skipped = false;
        self.unfit = 0;
        self.unfit_entries = 0;
        self.walked = None;
        self.known.clear();
        self.shared.clear();
        self.passed.clear();
        self.pace = None;
        self.queued = Spots::default();
        self.followed = None;
        self.named = Default::default();
    }

    /// Asks about what of `items` was not asked about in this stage.
    fn queue_new(&mut self, items: VecDeque<Item>) {
        self.queue.clear();
        for item in items {
            match item {
                Item::Run(chain, from, to) => {
                    for (from, to) in self.queued.outside(&chain, from, to) {
                        self.queued.add_run(chain, from, to, |_, _| false);
                        self.queue.push_back(Item::Run(chain, from, to));
                    }
                }
                Item::Lacks(id) | Item::Rests(id) => {
                    if !self.queued.has_id(&id) {
                        self.queued.add_id(id);
                        self.queue.push_back(item);
                    }
                }
            }
        }
    }

    /// The one rule of what a walk may cost. Every reply comes through here, and
    /// every piece of one that is read in pieces.
    ///
    /// A reply costs one of [`Limits::idle`]. It gets that back when the node
    /// holds something new, or has one of its own questions behind it. One
    /// that brought an entry which counts pays for one other reply too. So a
    /// walk takes no more replies than `idle`, twice what was gained, what was
    /// kept in the room for the rest, and the questions of the node itself.
    fn settle(&mut self) {
        let before = std::mem::replace(&mut self.settled, self.tally);
        let back = if self.tally.gained > before.gained {
            2
        } else {
            u64::from(self.tally != before)
        };
        self.spent = self.spent.saturating_add(1).saturating_sub(back);
        if self.spent > self.limits.idle && !self.is_done() {
            // NOTE(ts): only an entry can pay for a reply. So a label that did not
            // fit is not why a slow source used the replies up.
            self.stage = Stage::Done(if self.unfit_entries > 0 {
                self.too_small()
            } else if let Some(passed) = self.slow {
                End::Slow {
                    passed,
                    is_noted: false,
                    left: self
                        .queue
                        .iter()
                        .fold(0, |left, item| item.size().saturating_add(left)),
                }
            } else if self.is_cramped {
                End::ReadingTooSmall {
                    needs: self.limits.reading.saturating_mul(2).saturating_add(1),
                }
            } else if self.unfit > 0 {
                self.too_small()
            } else {
                End::Fault(Fault::NothingBelieved)
            });
        }
    }

    /// The end of a walk that had no room for what the source gave.
    fn too_small(&self) -> End {
        let used = self
            .limits
            .unproved
            .saturating_sub(self.room.min(self.says));
        End::RoomTooSmall {
            needs: used
                .saturating_add(self.unfit)
                .max(self.limits.unproved.saturating_mul(2)),
        }
    }

    /// Notes an entry that was given and not taken, and whether it was given
    /// whole.
    fn owe(&mut self, id: EntryId, is_whole: bool) {
        if let Some(before) = self.owed.named.get_mut(&id) {
            *before |= is_whole;
            return;
        }
        if let Some(left) = self.says.checked_sub(LABEL_BYTES) {
            self.says = left;
            self.owed.named.insert(id, is_whole);
        } else {
            self.owed.is_more = true;
        }
    }

    /// Keeps of the parts that the source knows from the founding on those
    /// that this reply says too.
    fn count_walked(&mut self, walked: &Listed<'_, u64>) {
        // NOTE(ts): what this node did not take of a chain can be of any part.
        let walked: BTreeSet<Part> = walked
            .clone()
            .filter(|_| !self.skipped)
            .filter_map(|place| self.parts.get(usize::try_from(place).ok()?))
            .cloned()
            .collect();
        self.walked = Some(match self.walked.take() {
            Some(before) => before.intersection(&walked).cloned().collect(),
            None => walked,
        });
    }

    /// Has the next ask name half as much, since there was no room to read all
    /// of the reply. What was read of it is held by now.
    fn ask_less(&mut self) {
        self.pace = Some(self.asked.len().div_euclid(2).max(1));
        self.is_cramped = true;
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

    /// The entries with these counts, as far as they can be told, without
    /// those that are covered already.
    fn items(
        &self,
        counts: impl IntoIterator<Item = (u64, u64)>,
        covered: &mut Covered,
    ) -> impl Iterator<Item = Item> {
        let all = self.items.last().map_or(0, |(first, item)| {
            first.saturating_add(item.size().saturating_sub(1))
        });
        let new = counts
            .into_iter()
            .flat_map(move |(from, to)| covered.add(from, to.min(all)));
        new.flat_map(|(from, to)| self.between(from, to))
    }

    /// The entries with the counts `from` to `to`.
    fn between(&self, from: u64, to: u64) -> Vec<Item> {
        let mut found = Vec::new();
        {
            let start = self
                .items
                .partition_point(|(first, _)| *first <= from)
                .saturating_sub(1);
            for (first, item) in self.items.iter().skip(start) {
                if *first > to {
                    break;
                }
                let last = first.saturating_add(item.size().saturating_sub(1));
                let (one, other) = (from.max(*first), to.min(last));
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

/// Counts that something was said of, as runs that do not touch.
struct Covered {
    runs: BTreeMap<u64, u64>,
    /// How many of them there may be.
    most: usize,
    /// Whether there were more. Nothing is new from then on.
    is_full: bool,
}

/// About the bytes that one of them takes, and that a list of what is new
/// takes besides.
const COUNT_BYTES: usize = 64;

impl Covered {
    const fn new(most: usize) -> Self {
        Self {
            runs: BTreeMap::new(),
            most,
            is_full: false,
        }
    }

    /// Adds the counts `from` to `to`, and answers which of them are new.
    fn add(&mut self, from: u64, to: u64) -> Counts {
        self.is_full |= self.runs.len() >= self.most;
        if from > to || self.is_full {
            return Vec::new();
        }
        let before = self.runs.range(..from).next_back().map(|(a, b)| (*a, *b));
        let mut met: Vec<_> = before.filter(|(_, end)| *end >= from).into_iter().collect();
        met.extend(self.runs.range(from..=to).map(|(a, b)| (*a, *b)));
        let (mut start, mut last) = (from, to);
        let mut new = Vec::new();
        // The first count that is not looked at yet. `None` past the last.
        let mut at = Some(from);
        for (a, b) in met {
            if let Some(at) = at
                && at < a
            {
                new.push((at, a.saturating_sub(1)));
            }
            at = b.checked_add(1);
            self.runs.remove(&a);
            (start, last) = (start.min(a), last.max(b));
        }
        if let Some(at) = at.filter(|at| *at <= to) {
            new.push((at, to));
        }
        self.runs.insert(start, last);
        new
    }
}

/// Headers to ask about.
#[derive(Default)]
struct Headers {
    runs: BTreeMap<ChainId, Vec<Run>>,
    /// Numbers past all that is held of the chain.
    unheld: BTreeMap<ChainId, Vec<Run>>,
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
        let mut runs: BTreeMap<_, _> = self
            .runs
            .into_iter()
            .map(|(chain, runs)| (chain, joined(runs)))
            .collect();
        for (chain, unheld) in self.unheld {
            runs.entry(chain).or_default().extend(unheld);
        }
        runs.into_iter()
            .flat_map(|(chain, runs)| {
                runs.into_iter()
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

fn given_key(root: &Root, chain: ChainId) -> Vec<u8> {
    let mut key = note_key(root, GIVEN, None);
    key.extend(chain.to_string().into_bytes());
    key
}

fn told_key(root: &Root, chain: ChainId) -> Vec<u8> {
    let mut key = note_key(root, TOLD, None);
    key.extend(chain.to_string().into_bytes());
    key
}

fn told_note(root: &Root, told: &Told) -> NoteEdit {
    keep(told_key(root, told.head.chain), told.encode())
}

fn left_key(root: &Root, chain: ChainId) -> Vec<u8> {
    let mut key = note_key(root, LEFT_OUT, None);
    key.extend(chain.to_string().into_bytes());
    key
}

fn bookmark_key(root: &Root, source: &PublicKey) -> Vec<u8> {
    let mut key = note_key(root, BOOKMARK, None);
    key.extend(source.to_string().into_bytes());
    key
}

fn charge_key(root: &Root, source: &PublicKey, id: &EntryId) -> Vec<u8> {
    let mut key = note_key(root, CHARGED, None);
    key.extend(format!("{source} {id}").into_bytes());
    key
}

/// About the bytes that a label takes in memory.
fn label_size(what: Option<&Placing>, at: &Spots) -> usize {
    let names = what.map_or(0, |placing| {
        std::iter::once(&placing.entity)
            .chain(&placing.into)
            .map(|entity| {
                [&*entity.ty.package, &*entity.ty.name, &*entity.id]
                    .iter()
                    .map(|name| name.len())
                    .sum::<usize>()
            })
            .sum()
    });
    let spots = at.runs().count().saturating_add(at.ids().count());
    spots
        .saturating_add(1)
        .saturating_mul(LABEL_BYTES)
        .saturating_add(names)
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
