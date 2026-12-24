use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ActsBy, Authority, ChainHead, ChainId, Change, Content, Delivery, Durable, Edit, Entry,
    EntryId, FoundPrincipal, FoundThing, Group, Link, ListVersion, NodeId, NodeList, Opens, Place,
    Placed, PrincipalId, PublicKey, Receipt, Root, RootKind, RuleSet, Salt, Seen, Sequence,
    SignedHeader, Signer, Starts, Subject, ThingId, TypeName, Unsigned, Unverified,
};
use myko_journal::{Journal, JournalError, Record, Shelf};

use crate::{
    checks::Owner,
    env::Env,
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
    pub(crate) journal: J,
    env: Env,
    starts: Starts,
    /// The founding entry of every root this node has accepted.
    pub(crate) roots: BTreeMap<Root, EntryId>,
    pub(crate) frozen: BTreeSet<PublicKey>,
    /// The highest number of each chain that was ever off the quarantined
    /// shelf since open. A backward walk starts here and not at the
    /// journal's top, which any key can push to any number.
    pub(crate) reached: BTreeMap<ChainId, Sequence>,
    /// State by field, rebuilt from the journal at open.
    state: State,
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Opens a node on its journal, and counts the start durably.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read or the start counted.
    pub fn open(identity: Identity<S>, mut journal: J, env: Env) -> Result<Self, JournalError> {
        let starts = journal.start()?;
        let mut roots = BTreeMap::new();
        for chain in journal.chains()? {
            for record in journal.at(&chain, Sequence::FIRST)? {
                if let (Shelf::Accepted, Some(root)) = (record.shelf, record.header().founds()) {
                    roots.insert(root, record.header().id());
                }
            }
        }
        let mut node = Self {
            identity,
            journal,
            env,
            starts,
            roots,
            frozen: BTreeSet::new(),
            reached: BTreeMap::new(),
            state: State::default(),
        };
        for chain in node.journal.chains()? {
            // NOTE(ts): an entry leaves quarantine only after the one before
            // it, so nothing past the first empty number is in the state.
            // The journal's top is no bound: a quarantined entry can claim
            // any number. Checkpoints (unit 8) let a chain start later than
            // 1, and then this walk starts at the cut the chain links to.
            let mut at = Some(Sequence::FIRST);
            while let Some(number) = at {
                let records = node.journal.at(&chain, number)?;
                if records.is_empty() {
                    break;
                }
                for record in records {
                    let root = node.root_of(record.header())?;
                    node.reindex(root, &record);
                }
                at = number.next();
            }
        }
        for (chain, _) in node.journal.forks()? {
            if let Some((key, _)) = node.opening(&chain)? {
                node.frozen.insert(key);
            }
        }
        Ok(node)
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

    /// Whether this node has seen `key` sign two entries with one number.
    #[must_use]
    pub fn is_frozen(&self, key: &PublicKey) -> bool {
        self.frozen.contains(key)
    }

    /// The nodes this node takes as designated for `owner`.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn designated(&self, owner: &PrincipalId) -> Result<Option<NodeList>, JournalError> {
        Ok(self.principal(owner)?.map(|founding| founding.nodes))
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
    /// or could not make it durable. Nothing is written then, with one
    /// exception. The journal is read once more after it took the entry, and
    /// when that read fails the entry is in the journal and in the state, and
    /// the error is [`WriteError::Journal`].
    pub fn write(&mut self, root: Root, draft: Draft) -> Result<Entry, WriteError> {
        let owner = self.owner_or_refuse(&root)?;
        let edit = draft.edit.map_seen(|field, seen| {
            let height = self
                .state
                .height_above(root, &draft.ty, &draft.subject, field, seen);
            seen.clone().at(height)
        });
        let content = Content::Change(Box::new(Change {
            writer: self.identity.node,
            made_for: owner.id,
            by: ActsBy::Designation(ListVersion::FIRST),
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

    /// Every field of one subject that this node holds an accepted change of,
    /// ordered by name, with what it shows for each. A field that was deleted
    /// is there, and so is one whose subject was removed.
    pub fn fields(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> impl Iterator<Item = (&str, Shown)> {
        self.state.fields(root, ty, subject)
    }

    /// Every subject under `root` that this node holds an accepted change
    /// of, ordered by type. A removed subject is there.
    pub fn subjects(&self, root: Root) -> impl Iterator<Item = (&TypeName, &Subject)> {
        self.state.subjects(root)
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
        let mut heads = Vec::new();
        for chain in self.journal.chains()? {
            if !matches!(self.opening(&chain)?, Some((_, under)) if under == root) {
                continue;
            }
            let head = match self.head(&chain)? {
                HeadReading::Current(head) | HeadReading::Behind { copy: head, .. } => Some(head),
                // NOTE(ts): a signer names one entry at one number, so for a
                // forked chain it repeats what it named before the fork.
                HeadReading::Forked(_) => self.last_named(&own, &chain)?,
                HeadReading::Unknown => None,
            };
            heads.extend(head);
        }
        let receipt = Receipt::new(
            owner.id,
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
    pub fn receive(&mut self, bytes: &[u8]) -> Result<Verdict, JournalError> {
        let unverified = match Unverified::decode(bytes) {
            Ok(unverified) => unverified,
            Err(malformed) => return Ok(Verdict::Refused(Refusal::Malformed(malformed))),
        };
        let header = unverified.header();
        let known = match header.opening() {
            Some(opening) => Some(opening),
            None => self.opening(&header.chain())?,
        };
        let Some((key, _)) = known else {
            return Ok(Verdict::Refused(Refusal::UnknownChain(header.chain())));
        };
        let verified = match unverified.verify(&key) {
            Ok(verified) => verified,
            Err(unsound) => return Ok(Verdict::Refused(Refusal::Unsound(unsound))),
        };
        let durable = match verified.placed() {
            Placed::Durable(durable) => durable,
            // NOTE(ts): a transient entry is held in memory for its lifetime
            // and never journaled. This build has no such memory yet.
            Placed::Transient(_) => return Ok(Verdict::Unjudged(Missing::Transient)),
        };
        if let Some(held) = self.journal.entry(&durable.header().id())?
            && (matches!(held.delivery(), Delivery::Full(_))
                || matches!(durable.delivery(), Delivery::Withheld(_)))
        {
            return Ok(Verdict::Duplicate);
        }
        let verdict = self.judge(&durable)?;
        self.keep(durable, &verdict)?;
        self.settle()?;
        Ok(verdict)
    }

    /// The newest entry of `chain` in this node's copy, with its standing.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn head(&self, chain: &ChainId) -> Result<HeadReading, JournalError> {
        let Some((key, root)) = self.opening(chain)? else {
            return Ok(HeadReading::Unknown);
        };
        let fork = self
            .journal
            .forks()?
            .into_iter()
            .find(|(forked, _)| forked == chain);
        if let Some((_, number)) = fork {
            return Ok(HeadReading::Forked(Fork {
                key,
                chain: *chain,
                number,
            }));
        }
        let Some(copy) = self.copy_head(chain)? else {
            return Ok(HeadReading::Unknown);
        };
        let known = self
            .receipted(&root, chain)?
            .into_iter()
            .map(|(_, head)| head)
            .max_by_key(|head| head.number);
        Ok(match known {
            Some(known) if known.number > copy.number => HeadReading::Behind { copy, known },
            _ => HeadReading::Current(copy),
        })
    }

    /// Compares another node's head of a chain with this node's copy.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn compare(&self, theirs: &ChainHead) -> Result<Comparison, JournalError> {
        let mine = match self.head(&theirs.chain)? {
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

    fn owner_or_refuse(&self, root: &Root) -> Result<Owner, WriteError> {
        self.owner(root)?
            .map_err(|awaiting| WriteError::NotAccepted(Verdict::Pending(awaiting)))
    }

    fn append(&mut self, target: &Target, content: &Content) -> Result<Entry, WriteError> {
        let key = self.key();
        let place = match target {
            Target::Found(kind) => Place::First {
                key,
                opens: Opens::Founding(*kind),
            },
            Target::Under(root) => {
                let chain = ChainId::of(&key, root);
                match self.journal.top(&chain)? {
                    None => Place::First {
                        key,
                        opens: Opens::Under(*root),
                    },
                    Some(top) => {
                        let records = self.journal.at(&chain, top)?;
                        let head = match records.as_slice() {
                            [only] => only.header().head(),
                            _ => None,
                        };
                        let head = head.ok_or(WriteError::NotAccepted(Verdict::Held))?;
                        Place::Next(Link::after(&head).ok_or(WriteError::ChainFull)?)
                    }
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
        // NOTE(ts): a node's own entry passes the checks a received one
        // does, and nothing is written unless it is accepted. A quarantined
        // entry in the node's own chain would fork it on the next write.
        match self.judge(&durable)? {
            Verdict::Accepted => {
                self.keep(durable, &Verdict::Accepted)?;
                self.settle()?;
                Ok(entry)
            }
            verdict => Err(WriteError::NotAccepted(verdict)),
        }
    }

    /// Stores `durable` on the shelf its verdict names, and freezes the key
    /// if the entry shares its number with another.
    fn keep(&mut self, durable: Durable, verdict: &Verdict) -> Result<(), JournalError> {
        let Some(onto) = verdict.shelf() else {
            return Ok(());
        };
        let header = durable.header().clone();
        let number = durable.number();
        let record = Record::new(durable, onto);
        // NOTE(ts): read before the commit, so nothing between the commit and
        // the index can fail and leave the state without a stored entry.
        let under = self.root_of(&header)?;
        self.journal.commit(vec![record.clone()])?;
        self.reindex(under, &record);
        if let (Shelf::Accepted, Some(root)) = (onto, header.founds()) {
            self.roots.insert(root, header.id());
        }
        let chain = header.chain();
        if self.journal.at(&chain, number)?.len() > 1 {
            if let Some((key, _)) = self.opening(&chain)? {
                self.frozen.insert(key);
            }
            // NOTE(ts): the entries this one forked from were accepted before
            // the fork was known, and stand now only if receipts cover them.
            let mut at = Some(number);
            while let Some(number) = at {
                let records = self.journal.at(&chain, number)?;
                if records.is_empty() {
                    break;
                }
                for record in records {
                    self.rejudge(&record)?;
                }
                at = number.next();
            }
        }
        Ok(())
    }

    /// Judges again every entry that was set aside, until nothing moves.
    fn settle(&mut self) -> Result<(), JournalError> {
        loop {
            let mut moved = false;
            for record in self.journal.set_aside()? {
                moved |= self.rejudge(&record)?;
            }
            if !moved {
                return Ok(());
            }
        }
    }

    /// The root of the chain an entry sits in, when its first entry is held
    /// or is this one.
    fn root_of(&self, header: &SignedHeader) -> Result<Option<Root>, JournalError> {
        let opening = match header.opening() {
            Some(opening) => Some(opening),
            None => self.opening(&header.chain())?,
        };
        Ok(opening.map(|(_, root)| root))
    }

    /// Brings the indexes in memory in line with what `record` now is.
    fn reindex(&mut self, under: Option<Root>, record: &Record) {
        if record.shelf != Shelf::Quarantined {
            let number = record.number();
            self.reached
                .entry(record.header().chain())
                .and_modify(|reached| *reached = number.max(*reached))
                .or_insert(number);
        }
        if let Some(root) = under {
            self.state.index(root, record);
        }
    }

    fn rejudge(&mut self, record: &Record) -> Result<bool, JournalError> {
        // NOTE(ts): an entry that was kept is never dropped by a later
        // judgment. It stays where it was for the owner to see.
        let Some(onto) = self.judge(record.durable())?.shelf() else {
            return Ok(false);
        };
        if onto == record.shelf {
            return Ok(false);
        }
        let mut moved = record.clone();
        moved.shelf = onto;
        let header = moved.header().clone();
        let under = self.root_of(&header)?;
        self.journal.commit(vec![moved.clone()])?;
        self.reindex(under, &moved);
        if let (Shelf::Accepted, Some(root)) = (onto, header.founds()) {
            self.roots.insert(root, header.id());
        }
        Ok(true)
    }
}
