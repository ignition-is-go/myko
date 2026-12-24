use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ActsBy, Authority, ChainHead, ChainId, Change, Content, Delivery, Durable, Edit, Entry,
    EntryId, FoundPrincipal, FoundThing, Group, Link, ListVersion, NodeId, NodeList, Opens, Place,
    Placed, PrincipalId, PublicKey, Receipt, Root, RootKind, RuleSet, Salt, Seen, Sequence, Signer,
    Starts, Statement, Subject, ThingId, TypeName, Unsigned, Unverified,
};
use myko_journal::{Journal, JournalError, Record, Shelf};

use crate::{
    env::Env,
    standing::{
        Kept, Standing,
        engine::{Engine, Moves},
        reference::standing,
    },
    state::{Shown, State},
    verdict::{Comparison, Fork, HeadReading, Missing, Refusal, Verdict},
};

/// Who a node is: its id and the key it signs with now.
///
/// The id comes from the node's first key and stays when the key is replaced,
/// so the two are held apart.
pub struct Identity<S> {
    pub node: NodeId,
    pub key: S,
}

impl<S: Signer> Identity<S> {
    /// The identity of a node that still signs with its first key.
    #[must_use]
    pub fn first(key: S) -> Self {
        Self {
            node: NodeId::of_first_key(&key.public()),
            key,
        }
    }
}

/// One change a node is asked to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub ty: TypeName,
    pub subject: Subject,
    pub edit: Edit,
    pub authority: Authority,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WriteError {
    #[error(transparent)]
    Journal(#[from] JournalError),
    /// The node's own checks did not accept the entry. Nothing was written.
    #[error("the node would not accept its own entry: {0:?}")]
    NotAccepted(Verdict),
    #[error("the chain has used every number")]
    ChainFull,
    #[error("the node built an entry it cannot use: {0}")]
    Unbuildable(&'static str),
    /// The node found at start that it was rolled back. It writes nothing
    /// under the old key. A guard on the writer, never a receiver's verdict.
    #[error("the node was rolled back and writes nothing under this key")]
    RolledBack,
}

enum Target {
    Found(RootKind),
    Under(Root),
}

pub struct Node<J, S> {
    identity: Identity<S>,
    journal: J,
    env: Env,
    starts: Starts,
    /// How every entry in the journal stands. The shelves in the journal
    /// are a durable copy of this answer, and it is made again from the
    /// journal at open.
    engine: Engine,
    /// State by field, rebuilt from the journal at open.
    state: State,
}

/// A kept entry whose standing in the node, or whose shelf in the journal,
/// is not what the standing function gives for the kept set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disagreement {
    pub entry: EntryId,
    /// What the standing function gives. `None` for an entry the node
    /// lists that the journal does not hold.
    pub reference: Option<Standing>,
    /// What the node answers. `None` when it does not list the entry.
    pub node: Option<Standing>,
    /// The shelf the entry lies on in the journal.
    pub shelf: Option<Shelf>,
}

/// Every record of `journal`.
fn load<J: Journal>(journal: &J) -> Result<Vec<Record>, JournalError> {
    let mut records = BTreeMap::new();
    for chain in journal.chains()? {
        // NOTE(ts): an entry leaves quarantine only after the one before
        // it, so nothing past the first empty number is off the set-aside
        // list. The journal's top is no bound: a quarantined entry can
        // claim any number. Checkpoints (unit 8) let a chain start later
        // than 1, and then this walk starts at the cut the chain links to.
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at {
            let found = journal.at(&chain, number)?;
            if found.is_empty() {
                break;
            }
            records.extend(
                found
                    .into_iter()
                    .map(|record| (record.header().id(), record)),
            );
            at = number.next();
        }
    }
    records.extend(
        journal
            .set_aside()?
            .into_iter()
            .map(|record| (record.header().id(), record)),
    );
    Ok(records.into_values().collect())
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Opens a node on its journal, and counts the start durably.
    ///
    /// The standing of every entry is made again from the entries the
    /// journal holds, and a shelf that differs is corrected. So a node that
    /// stopped at any point, or whose clock moved while it was stopped,
    /// opens as if it had never stopped.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read or written.
    pub fn open(identity: Identity<S>, mut journal: J, env: Env) -> Result<Self, JournalError> {
        let starts = journal.start()?;
        let records = load(&journal)?;
        let mut engine = Engine::new(env.clock.now());
        let openings: BTreeMap<ChainId, (PublicKey, Root)> = records
            .iter()
            .filter_map(|record| Some((record.header().chain(), record.header().opening()?)))
            .collect();
        for record in &records {
            if let Some(opening) = openings.get(&record.header().chain()) {
                engine.arrive(Kept::of(record.durable(), *opening));
            }
        }
        let mut state = State::default();
        let mut corrected = Vec::new();
        for mut record in records {
            let id = record.header().id();
            let Some(shelf) = engine.standing(&id).map(Standing::shelf) else {
                continue;
            };
            if record.shelf != shelf {
                record.shelf = shelf;
                corrected.push(record.clone());
            }
            if let Some((_, root)) = engine.opening(&record.header().chain()) {
                state.index(root, &record);
            }
        }
        if !corrected.is_empty() {
            journal.commit(corrected)?;
        }
        Ok(Self {
            identity,
            journal,
            env,
            starts,
            engine,
            state,
        })
    }

    /// Stops the node and hands back its journal.
    #[must_use]
    pub fn close(self) -> J {
        self.journal
    }

    #[must_use]
    pub const fn id(&self) -> NodeId {
        self.identity.node
    }

    #[must_use]
    pub fn key(&self) -> PublicKey {
        self.identity.key.public()
    }

    #[must_use]
    pub const fn starts(&self) -> Starts {
        self.starts
    }

    #[must_use]
    pub const fn journal(&self) -> &J {
        &self.journal
    }

    /// Whether this node has seen `key` sign two entries with one number,
    /// both off quarantine. It is a report. What a fork holds back is
    /// decided for each chain, from the forked number up.
    #[must_use]
    pub fn is_frozen(&self, key: &PublicKey) -> bool {
        self.engine.is_frozen(key)
    }

    /// Whether this node accepts `entry` for now: by its own clock alone,
    /// or while it does not hold the entry a removal names. Such an entry
    /// is shown as not yet final.
    #[must_use]
    pub fn is_provisional(&self, entry: &EntryId) -> bool {
        self.engine
            .standing(entry)
            .is_some_and(|standing| standing.provisional)
    }

    /// How this node's checks answer for an entry it holds, as of the last
    /// time the node read its clock. It says why a quarantined or a held
    /// entry is where it is.
    #[must_use]
    pub fn standing_of(&self, entry: &EntryId) -> Option<Standing> {
        self.engine.standing(entry).cloned()
    }

    /// The verdict of [`Node::standing_of`].
    ///
    /// # Errors
    ///
    /// None in this build, which answers from memory. A node that reads
    /// its journal for the answer returns the journal's error.
    pub fn verdict_of(&self, entry: &EntryId) -> Result<Option<Verdict>, JournalError> {
        Ok(self.standing_of(entry).map(|standing| standing.verdict))
    }

    /// How many times this node tried an entry for admission or judged
    /// one, since it opened. The cost of an arrival is counted by it.
    #[must_use]
    pub const fn judgments(&self) -> u64 {
        self.engine.judgments()
    }

    /// Compares what the node answers, and what its journal stores, with
    /// the standing function applied to the entries the journal holds.
    /// A correct node returns nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails.
    pub fn audit(&mut self) -> Result<Vec<Disagreement>, JournalError> {
        self.expire()?;
        let records = load(&self.journal)?;
        let reference = standing(records.iter().map(Record::durable), self.env.clock.now());
        let mut found = Vec::new();
        for record in &records {
            let id = record.header().id();
            let expected = reference.get(&id);
            let node = self.engine.standing(&id);
            let shelved = expected.is_some_and(|expected| expected.shelf() == record.shelf);
            if expected != node || !shelved {
                found.push(Disagreement {
                    entry: id,
                    reference: expected.cloned(),
                    node: node.cloned(),
                    shelf: Some(record.shelf),
                });
            }
        }
        let held: BTreeSet<EntryId> = records.iter().map(|record| record.header().id()).collect();
        for id in self.engine.ids().filter(|id| !held.contains(id)) {
            found.push(Disagreement {
                entry: *id,
                reference: None,
                node: self.engine.standing(id).cloned(),
                shelf: None,
            });
        }
        Ok(found)
    }

    /// The owner of `root`, when this node holds its founding.
    ///
    /// # Errors
    ///
    /// None in this build, which answers from memory. A node that reads
    /// its journal for the answer returns the journal's error.
    pub fn owner_of(&self, root: &Root) -> Result<Option<PrincipalId>, JournalError> {
        Ok(self.engine.owner(root).ok().map(|owner| owner.id))
    }

    /// The nodes this node takes as designated for `owner`.
    ///
    /// # Errors
    ///
    /// None in this build, which answers from memory. A node that reads
    /// its journal for the answer returns the journal's error.
    pub fn designated(&self, owner: &PrincipalId) -> Result<Option<NodeList>, JournalError> {
        Ok(self
            .engine
            .principal(owner)
            .map(|founding| founding.nodes.clone()))
    }

    /// Founds a principal. Its id is the hash of the entry's header.
    ///
    /// # Errors
    ///
    /// Returns an error if the entry could not be written.
    pub fn found_principal(
        &mut self,
        founding: FoundPrincipal,
    ) -> Result<(PrincipalId, Entry), WriteError> {
        let entry = self.append(
            &Target::Found(RootKind::Principal),
            &Content::FoundPrincipal(founding),
        )?;
        match entry.header().founds() {
            Some(Root::Principal(id)) => Ok((id, entry)),
            _ => Err(WriteError::Unbuildable(
                "a principal founding founds a principal",
            )),
        }
    }

    /// Founds a top-level thing for `owner`.
    ///
    /// # Errors
    ///
    /// Returns an error if the entry could not be written.
    pub fn found_thing(
        &mut self,
        owner: PrincipalId,
        ty: TypeName,
    ) -> Result<(ThingId, Entry), WriteError> {
        let entry = self.append(
            &Target::Found(RootKind::Thing),
            &Content::FoundThing(FoundThing { owner, ty }),
        )?;
        match entry.header().founds() {
            Some(Root::Thing(id)) => Ok((id, entry)),
            _ => Err(WriteError::Unbuildable("a thing founding founds a thing")),
        }
    }

    /// Writes one change under `root`, acting for the root's owner as one of
    /// its designated nodes. The entry is durable before this returns.
    ///
    /// The node states the height of each field, or of the removal, from the
    /// entries the draft names there. A height in the draft is replaced. The
    /// votes of a strict draft cover the edit with its heights.
    ///
    /// # Errors
    ///
    /// Returns an error if this node would not accept the entry from another,
    /// or could not make it durable. Nothing is written then.
    pub fn write(&mut self, root: Root, draft: Draft) -> Result<Entry, WriteError> {
        let owner = self.owner_or_refuse(&root)?;
        self.change(root, owner, ActsBy::Designation(ListVersion::FIRST), draft)
    }

    /// Writes one change under `root` for `made_for`, a principal that this
    /// node is designated by and that holds a grant under the root.
    ///
    /// # Errors
    ///
    /// As [`Node::write`].
    pub fn write_for(
        &mut self,
        root: Root,
        made_for: PrincipalId,
        draft: Draft,
    ) -> Result<Entry, WriteError> {
        self.change(
            root,
            made_for,
            ActsBy::Designation(ListVersion::FIRST),
            draft,
        )
    }

    /// Writes one change under `root` for the root's owner, resting on a
    /// statement that names this node: an acts-for statement, a standing
    /// grant, or a lending that the owner accepted.
    ///
    /// # Errors
    ///
    /// As [`Node::write`]. A node whose statement has not started or has
    /// ended by its own clock writes nothing.
    pub fn write_under(
        &mut self,
        root: Root,
        statement: EntryId,
        draft: Draft,
    ) -> Result<Entry, WriteError> {
        let owner = self.owner_or_refuse(&root)?;
        self.change(root, owner, ActsBy::Statement(statement), draft)
    }

    /// Writes a statement under `root`.
    ///
    /// # Errors
    ///
    /// Returns an error if this node may not state it, or could not make it
    /// durable. Nothing is written then.
    pub fn state(&mut self, root: Root, statement: Statement) -> Result<Entry, WriteError> {
        self.append(
            &Target::Under(root),
            &Content::Statement(Box::new(statement)),
        )
    }

    fn change(
        &mut self,
        root: Root,
        made_for: PrincipalId,
        by: ActsBy,
        draft: Draft,
    ) -> Result<Entry, WriteError> {
        let edit = draft.edit.map_seen(|field, seen| {
            let height = self
                .state
                .height_above(root, &draft.ty, &draft.subject, field, seen);
            seen.clone().at(height)
        });
        let content = Content::Change(Box::new(Change {
            writer: self.identity.node,
            made_for,
            by,
            group: self.group(),
            ty: draft.ty,
            subject: draft.subject,
            edit,
            authority: draft.authority,
            fresh_proof: None,
            time: self.env.clock.now(),
        }));
        self.append(&Target::Under(root), &content)
    }

    /// As [`Node::write`], with each field, or the removal, naming every
    /// entry this node shows as current for it. So the change replaces what
    /// its writer saw, and settles a collision it saw.
    ///
    /// # Errors
    ///
    /// As [`Node::write`].
    pub fn write_seen(&mut self, root: Root, mut draft: Draft) -> Result<Entry, WriteError> {
        let Draft {
            ty, subject, edit, ..
        } = &draft;
        draft.edit = edit.clone().map_seen(|field, _| match field {
            Some(field) => Seen::new(
                self.state
                    .current(root, ty, subject, field)
                    .into_iter()
                    .flatten()
                    .map(|alternate| alternate.entry)
                    .collect(),
            ),
            None => self.state.seen_by_removal(root, ty, subject),
        });
        self.write(root, draft)
    }

    /// What this node shows for one field of one subject under `root`.
    #[must_use]
    pub fn shown(&self, root: Root, ty: &TypeName, subject: &Subject, field: &str) -> Shown {
        self.state.shown(root, ty, subject, field)
    }

    /// Signs a receipt for every chain head this node holds under `root`.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is not a receipt signer for the root's
    /// owner, or could not make the receipt durable.
    pub fn sign_receipt(&mut self, root: Root) -> Result<Entry, WriteError> {
        let owner = self.owner_or_refuse(&root)?;
        let own = ChainId::of(&self.key(), &root);
        let heads = self
            .engine
            .chains_under(&root)
            .into_iter()
            .filter_map(|chain| match self.read_head(&chain) {
                HeadReading::Current(head) | HeadReading::Behind { copy: head, .. } => Some(head),
                // NOTE(ts): a signer names one entry at one number, so for a
                // forked chain it repeats what it named before the fork.
                HeadReading::Forked(_) => self.engine.counted_head(&own, &chain),
                HeadReading::Unknown => None,
            })
            .collect();
        let receipt = Receipt::new(
            owner,
            ListVersion::FIRST,
            self.identity.node,
            heads,
            self.env.clock.now(),
        )
        .ok_or(WriteError::Unbuildable("a receipt names each chain once"))?;
        self.append(&Target::Under(root), &Content::Receipt(receipt))
    }

    /// Takes an entry, or a withheld header, from another node.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails. A verdict is not an error.
    /// After an error the node's memory may be ahead of its journal, and
    /// the node is opened again.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<Verdict, JournalError> {
        self.expire()?;
        let unverified = match Unverified::decode(bytes) {
            Ok(unverified) => unverified,
            Err(malformed) => return Ok(Verdict::Refused(Refusal::Malformed(malformed))),
        };
        let header = unverified.header();
        let known = match header.opening() {
            Some(opening) => Some(opening),
            None => self.engine.opening(&header.chain()),
        };
        let Some(opening) = known else {
            return Ok(Verdict::Refused(Refusal::UnknownChain(header.chain())));
        };
        let verified = match unverified.verify(&opening.0) {
            Ok(verified) => verified,
            Err(unsound) => return Ok(Verdict::Refused(Refusal::Unsound(unsound))),
        };
        let durable = match verified.placed() {
            Placed::Durable(durable) => durable,
            // NOTE(ts): a transient entry is held in memory for its lifetime
            // and never journaled. This build has no such memory yet.
            Placed::Transient(_) => return Ok(Verdict::Unjudged(Missing::Transient)),
        };
        let id = durable.header().id();
        let held = self.engine.kept(&id).map(Kept::is_full);
        if held == Some(true)
            || (held.is_some() && matches!(durable.delivery(), Delivery::Withheld(_)))
        {
            return Ok(Verdict::Duplicate);
        }
        let kept = Kept::of(&durable, opening);
        // NOTE(ts): an entry that is refused on arrival is not kept. A kept
        // entry that is refused later stays, in quarantine, where it is
        // evidence of nothing. So a node that kept it and a node that
        // refused it show the same. The content of a header the node holds
        // is always taken. A header alone stands, and refused content must
        // take that back.
        let would = self.engine.would(&kept);
        if matches!(would.verdict, Verdict::Refused(_)) && held.is_none() {
            return Ok(would.verdict);
        }
        self.take(durable, kept)?;
        Ok(self
            .standing_of(&id)
            .map_or(would.verdict, |standing| standing.verdict))
    }

    /// Reads the clock, and judges again every entry whose standing the
    /// clock decides: held when its statement ended, shown when its
    /// statement started. A node calls it as often as it shows entries.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails.
    pub fn expire(&mut self) -> Result<(), JournalError> {
        let moves = self.engine.tick(self.env.clock.now());
        self.commit(None, moves)
    }

    /// The newest entry of `chain` in this node's copy, with its standing.
    ///
    /// # Errors
    ///
    /// None in this build, which answers from memory. A node that reads
    /// its journal for the answer returns the journal's error.
    pub fn head(&self, chain: &ChainId) -> Result<HeadReading, JournalError> {
        Ok(self.read_head(chain))
    }

    fn read_head(&self, chain: &ChainId) -> HeadReading {
        let Some((key, root)) = self.engine.opening(chain) else {
            return HeadReading::Unknown;
        };
        if let Some(number) = self.engine.fork_point(chain) {
            return HeadReading::Forked(Fork {
                key,
                chain: *chain,
                number,
            });
        }
        let Some(copy) = self.engine.tip(chain) else {
            return HeadReading::Unknown;
        };
        // NOTE(ts): the latest head each receipt signer of the root's owner
        // named, below the fork of the signer's own chain.
        let known = self.engine.owner(&root).ok().and_then(|owner| {
            owner
                .nodes
                .members()
                .iter()
                .filter(|member| member.roles.signs_receipts())
                .filter_map(|member| {
                    self.engine
                        .counted_head(&ChainId::of(&member.key, &root), chain)
                })
                .max_by_key(|head| head.number)
        });
        match known {
            Some(known) if known.number > copy.number => HeadReading::Behind { copy, known },
            _ => HeadReading::Current(copy),
        }
    }

    /// Compares another node's head of a chain with this node's copy.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn compare(&self, theirs: &ChainHead) -> Result<Comparison, JournalError> {
        let mine = match self.read_head(&theirs.chain) {
            HeadReading::Unknown => return Ok(Comparison::Unknown),
            HeadReading::Forked(_) => return Ok(Comparison::Diverged),
            HeadReading::Current(mine) | HeadReading::Behind { copy: mine, .. } => mine,
        };
        Ok(if mine.entry == theirs.entry {
            Comparison::Same
        } else if theirs.number > mine.number {
            Comparison::TheyAreAhead
        } else if self
            .journal
            .at(&theirs.chain, theirs.number)?
            .iter()
            .any(|record| record.header().id() == theirs.entry)
        {
            Comparison::WeAreAhead
        } else {
            Comparison::Diverged
        })
    }

    fn group(&mut self) -> Group {
        let mut group = [0; 16];
        self.env.entropy.fill(&mut group);
        Group(group)
    }

    fn owner_or_refuse(&self, root: &Root) -> Result<PrincipalId, WriteError> {
        self.engine
            .owner(root)
            .map(|owner| owner.id)
            .map_err(|awaiting| WriteError::NotAccepted(Verdict::Pending(awaiting)))
    }

    fn append(&mut self, target: &Target, content: &Content) -> Result<Entry, WriteError> {
        self.expire()?;
        let key = self.key();
        let place = match target {
            Target::Found(kind) => Place::First {
                key,
                opens: Opens::Founding(*kind),
            },
            Target::Under(root) => {
                let chain = ChainId::of(&key, root);
                // NOTE(ts): a node whose own chain forked writes nothing
                // more in it. Key replacement gives it a new key.
                if self.engine.fork_point(&chain).is_some() {
                    return Err(WriteError::NotAccepted(Verdict::Held));
                }
                match self.engine.tip(&chain) {
                    None => Place::First {
                        key,
                        opens: Opens::Under(*root),
                    },
                    Some(head) => Place::Next(Link::after(&head).ok_or(WriteError::ChainFull)?),
                }
            }
        };
        let mut salt = [0; 32];
        self.env.entropy.fill(&mut salt);
        let entry = Unsigned::new(RuleSet::CURRENT, self.starts, place, content, Salt(salt))
            .sign(&self.identity.key);
        let verified = Unverified::from(Delivery::Full(entry.clone()))
            .verify(&key)
            .map_err(|_| WriteError::Unbuildable("the node's key did not sign its own entry"))?;
        let Placed::Durable(durable) = verified.placed() else {
            return Err(WriteError::Unbuildable("a node's own write is numbered"));
        };
        let opening = match durable.header().opening() {
            Some(opening) => opening,
            None => self
                .engine
                .opening(&durable.header().chain())
                .ok_or(WriteError::Unbuildable("a later entry of a chain not held"))?,
        };
        // NOTE(ts): a node's own entry passes the checks a received one
        // does, and nothing is written unless it is accepted. A quarantined
        // entry in the node's own chain would fork it on the next write.
        let kept = Kept::of(&durable, opening);
        let would = self.engine.would(&kept);
        if would.verdict == Verdict::Accepted {
            self.take(durable, kept)?;
            Ok(entry)
        } else {
            Err(WriteError::NotAccepted(would.verdict))
        }
    }

    /// Takes `durable` into the kept set and stores it, with every entry
    /// it moves to another shelf, in one commit. So a node that stops in
    /// between never shows a write past a removal.
    fn take(&mut self, durable: Durable, kept: Kept) -> Result<(), JournalError> {
        let moves = self.engine.arrive(kept);
        self.commit(Some(durable), moves)
    }

    fn commit(&mut self, arrival: Option<Durable>, moves: Moves) -> Result<(), JournalError> {
        let mut batch = Vec::new();
        let new = arrival.as_ref().map(|durable| durable.header().id());
        if let Some(durable) = arrival {
            let onto = self
                .engine
                .standing(&durable.header().id())
                .map_or(Shelf::Quarantined, Standing::shelf);
            batch.push(Record::new(durable, onto));
        }
        for (id, onto) in moves {
            if Some(id) != new
                && let Some(mut record) = self.journal.entry(&id)?
            {
                record.shelf = onto;
                batch.push(record);
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        self.journal.commit(batch.clone())?;
        for record in &batch {
            if let Some((_, root)) = self.engine.opening(&record.header().chain()) {
                self.state.index(root, record);
            }
        }
        Ok(())
    }
}
