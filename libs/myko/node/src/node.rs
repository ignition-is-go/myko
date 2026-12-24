use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    ActsBy, Authority, CONTROL, ChainHead, ChainId, Change, Content, Control, Delivery, Durable,
    Edit, Entry, EntryId, FieldEdit, FieldEdits, Finish, Finished, FoundPrincipal, FoundThing,
    Group, Link, ListVersion, Majors, MigrationId, NodeId, NodeList, Opens, Origin, Payload, Place,
    Placed, PrincipalId, PublicKey, Receipt, RecordVersion, Root, RootKind, RuleSet, Salt, Seen,
    Sequence, SignedHeader, Signer, Starts, Subject, ThingId, TypeName, Unsigned, Unverified, Vote,
};
use myko_journal::{Journal, JournalError, Record, Shelf};

use crate::{
    checks::Owner,
    env::Env,
    level::{At, Build, LevelReading, LevelRefused, Levels, Migration, Readiness},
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
    /// The root's level does not let this build write it. A guard on the
    /// writer, never a receiver's verdict.
    #[error(transparent)]
    Level(#[from] LevelRefused),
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
    /// What this program reads.
    build: Build,
    /// The level of each package, rebuilt from the journal at open.
    levels: Levels,
}

impl<J: Journal, S: Signer> Node<J, S> {
    /// Opens a node on its journal, and counts the start durably.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read or the start counted.
    pub fn open(
        identity: Identity<S>,
        mut journal: J,
        build: Build,
        env: Env,
    ) -> Result<Self, JournalError> {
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
            build,
            levels: Levels::default(),
        };
        for chain in node.journal.chains()? {
            // NOTE(ts): an entry leaves quarantine only after the one before
            // it, so nothing past the first empty number is in the state.
            // The journal's top is no bound: a quarantined entry can claim
            // any number. Checkpoints (unit 8) let a chain start later than
            // 1, and then this walk starts at the cut the chain links to.
            let opening = node.opening(&chain)?;
            let mut at = Some(Sequence::FIRST);
            while let Some(number) = at {
                let records = node.journal.at(&chain, number)?;
                if records.is_empty() {
                    break;
                }
                for record in records {
                    node.reindex(opening, &record);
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

    /// The owner of `root`, when this node holds its founding.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn owner_of(&self, root: &Root) -> Result<Option<PrincipalId>, JournalError> {
        Ok(self.owner(root)?.ok().map(|owner| owner.id))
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
    /// The draft's type names the major its values are in, and that must be
    /// the root's level. The node never relabels a value.
    ///
    /// # Errors
    ///
    /// Returns an error if this node would not accept the entry from another,
    /// or could not make it durable. Nothing is written then, with one
    /// exception. The journal is read once more after it took the entry, and
    /// when that read fails the entry is in the journal and in the state, and
    /// the error is [`WriteError::Journal`].
    pub fn write(&mut self, root: Root, draft: Draft) -> Result<Entry, WriteError> {
        self.write_from(root, draft, None)
    }

    fn write_from(
        &mut self,
        root: Root,
        draft: Draft,
        origin: Option<Origin>,
    ) -> Result<Entry, WriteError> {
        if &*draft.ty.package != CONTROL {
            let level = self.readable_level(&root, &draft.ty.package)?.level;
            if draft.ty.major != level {
                return Err(LevelRefused::NotAtLevel {
                    ty: draft.ty,
                    level,
                }
                .into());
            }
        }
        let group = self.group();
        self.change(root, draft, group, origin)
    }

    fn change(
        &mut self,
        root: Root,
        draft: Draft,
        group: Group,
        origin: Option<Origin>,
    ) -> Result<Entry, WriteError> {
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
            group,
            origin,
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
    pub fn write_seen(&mut self, root: Root, draft: Draft) -> Result<Entry, WriteError> {
        self.write_seen_from(root, draft, None)
    }

    /// As [`Node::write_seen`], for a change that is part of the transaction
    /// `origin` names. The node signs for what it says there.
    ///
    /// # Errors
    ///
    /// As [`Node::write`].
    pub fn write_seen_from(
        &mut self,
        root: Root,
        mut draft: Draft,
        origin: Option<Origin>,
    ) -> Result<Entry, WriteError> {
        let Draft {
            ty, subject, edit, ..
        } = &draft;
        let at = self.state_level(&root, ty);
        draft.edit = edit.clone().map_seen(|field, _| match (field, at) {
            (_, None) => Seen::default(),
            (Some(field), Some(at)) => Seen::new(
                self.state
                    .current(root, ty, subject, field, at)
                    .into_iter()
                    .flatten()
                    .map(|alternate| alternate.entry)
                    .collect(),
            ),
            (None, Some(at)) => self.state.seen_by_removal(root, ty, subject, at),
        });
        self.write_from(root, draft, origin)
    }

    /// States under `root` that `transactions` are at their end: every entry
    /// of them before this one in this node's chain is all there is.
    ///
    /// # Errors
    ///
    /// As [`Node::write`], and when `transactions` is empty or names one
    /// twice.
    pub fn finish(&mut self, root: Root, transactions: Vec<Finish>) -> Result<Entry, WriteError> {
        let finished = Finished::new(self.identity.node, transactions).ok_or(
            WriteError::Unbuildable("a statement names each finished transaction once"),
        )?;
        self.append(&Target::Under(root), &Content::Finished(finished))
    }

    /// What this node shows for one field of one subject under `root`, at
    /// the root's level. The major in `ty` plays no part.
    #[must_use]
    pub fn shown(&self, root: Root, ty: &TypeName, subject: &Subject, field: &str) -> Shown {
        let Some(at) = self.state_level(&root, ty) else {
            return Shown::Unknown;
        };
        self.above(ty, at.level)
            .unwrap_or_else(|| self.state.shown(root, ty, subject, field, at))
    }

    /// What is shown for every field of `ty` when this build does not read
    /// `level`.
    fn above(&self, ty: &TypeName, level: u32) -> Option<Shown> {
        if &*ty.package == CONTROL {
            return None;
        }
        let reads = self.build.reads(&ty.package, level).err()?;
        Some(Shown::NeedsNewer { reads, level })
    }

    /// The level state of `ty` is read at. No level governs a control type,
    /// and each of its forms is a type of its own.
    fn state_level(&self, root: &Root, ty: &TypeName) -> Option<At<'_>> {
        if &*ty.package == CONTROL {
            Some(At::form(ty.major))
        } else {
            self.levels.of(root, &ty.package)
        }
    }

    /// The root's level for `package`, when this build can write there.
    fn readable_level(&self, root: &Root, package: &Arc<str>) -> Result<At<'_>, LevelRefused> {
        let at = self
            .levels
            .of(root, package)
            .ok_or_else(|| LevelRefused::Unrecorded(Arc::clone(package)))?;
        self.can_read(package, at.level)?;
        Ok(at)
    }

    fn can_read(&self, package: &Arc<str>, level: u32) -> Result<(), LevelRefused> {
        self.build
            .reads(package, level)
            .map_err(|reads| LevelRefused::NeedsNewer {
                package: Arc::clone(package),
                reads,
                level,
            })
    }

    /// Where `package` stands under `root`: one answer for every type it
    /// defines.
    #[must_use]
    pub fn level(&self, root: &Root, package: &str) -> LevelReading {
        let Some(At { level, .. }) = self.levels.of(root, package) else {
            return LevelReading::Unrecorded;
        };
        match self.build.reads(package, level) {
            Ok(()) => LevelReading::At(level),
            Err(Some(reads)) => LevelReading::Held { reads, root: level },
            Err(None) => LevelReading::NotLinked { root: level },
        }
    }

    /// The control types that a decision under `root` used and this build
    /// does not read. A node must judge by every control type, so while there
    /// is one it serves nothing of the root.
    #[must_use]
    pub fn unread(&self, root: &Root) -> Vec<&str> {
        self.levels.unread(root, &self.build)
    }

    /// Whether this node may serve what it holds of `root`. A node that holds
    /// a package because the level is above what it reads still serves.
    #[must_use]
    pub fn serves(&self, root: &Root) -> bool {
        self.roots.contains_key(root) && self.unread(root).is_empty()
    }

    /// The fields this node holds of a subject that its build does not know.
    /// It keeps them and passes them on. Empty when the build states no
    /// fields for the type.
    #[must_use]
    pub fn unknown_fields(&self, root: Root, ty: &TypeName, subject: &Subject) -> Vec<&str> {
        let Some(known) = self.build.fields_of(ty) else {
            return Vec::new();
        };
        self.state
            .fields_of(root, ty, subject)
            .filter(|field| !known.contains(*field))
            .collect()
    }

    /// Says under `root` which majors this build reads, when that is not
    /// what the node said last. `None` when there is nothing to say.
    ///
    /// # Errors
    ///
    /// As [`Node::write`].
    pub fn state_reads(&mut self, root: Root) -> Result<Option<Entry>, WriteError> {
        let id = self.identity.node;
        let unsaid: BTreeMap<_, _> = self
            .build
            .packages()
            .iter()
            .filter(|(package, newest)| self.said_reads(root, &id, package) != Some(**newest))
            .map(|(package, newest)| (Arc::clone(package), *newest))
            .collect();
        let Some(edit) = Majors::new(unsaid).and_then(|majors| majors.edit()) else {
            return Ok(None);
        };
        let (ty, subject) = Control::reads(&id);
        self.write_seen(
            root,
            Draft {
                ty,
                subject,
                edit,
                authority: Authority::Relaxed,
            },
        )
        .map(Some)
    }

    /// The newest major of `package` that `node` said it reads. The least
    /// when it said several at once, as two copies of one node can.
    fn said_reads(&self, root: Root, node: &NodeId, package: &str) -> Option<u32> {
        let (ty, subject) = Control::reads(node);
        self.state
            .current(root, &ty, &subject, package, At::form(ty.major))?
            .into_iter()
            .filter_map(|said| <[u8; 4]>::try_from(said.value?).ok())
            .map(u32::from_be_bytes)
            .min()
    }

    /// For each package with a level under `root`, whether it can rise and
    /// which designated nodes are in the way. A node that has not said what
    /// it reads is in the way.
    ///
    /// It counts designated nodes and no other holder.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn ready(&self, root: &Root) -> Result<BTreeMap<Arc<str>, Readiness>, JournalError> {
        let Ok(owner) = self.owner(root)? else {
            return Ok(BTreeMap::new());
        };
        Ok(self
            .levels
            .all(root)
            .into_iter()
            .map(|(package, level)| {
                let said = owner
                    .nodes
                    .members()
                    .iter()
                    .map(|member| {
                        let reads = self.said_reads(*root, &member.node, &package);
                        (member.node, reads)
                    })
                    .collect();
                (package, Readiness::of(level, said))
            })
            .collect())
    }

    /// Writes every value of `package` under `root` as `to` has it. Nobody
    /// reads them until the level is `to`.
    ///
    /// It can stop at any point and be run again, by this node or another
    /// that holds what it wrote. It then writes what is left, and answers
    /// with the same migration.
    ///
    /// Once the level is `to`, it writes the values that arrived since in an
    /// older shape, each in a field that has no value in the new one. One that
    /// arrived beside a value in the new shape is left for a person to settle.
    ///
    /// # Errors
    ///
    /// Returns an error, with nothing written, when this build cannot read
    /// `to` or cannot bring a value to it. Returns an error if an entry could
    /// not be written. Those before it stand.
    pub fn migrate(&mut self, root: Root, package: &str, to: u32) -> Result<Migration, WriteError> {
        let package: Arc<str> = package.into();
        let at = self.readable_level(&root, &package)?;
        self.can_read(&package, to)?;
        let id = MigrationId::of(&root, &package, to);
        if to >= at.level {
            for (draft, group) in self.rewrites(root, &package, at, to)? {
                self.change(root, draft, group, None)?;
            }
        }
        let mut values = Vec::new();
        for entry in self.state.of_migration(root, &package, to) {
            if let Some(record) = self.journal.entry(&entry)?
                && let Delivery::Full(entry) = record.delivery()
            {
                values.push(entry.clone());
            }
        }
        Ok(Migration {
            id,
            root,
            package,
            to,
            values,
        })
    }

    /// The changes a migration has left to write, each with its id. One change
    /// holds one value for each field of a subject. A field with several
    /// concurrent values takes several.
    fn rewrites(
        &self,
        root: Root,
        package: &Arc<str>,
        at: At<'_>,
        to: u32,
    ) -> Result<Vec<(Draft, Group)>, LevelRefused> {
        let id = MigrationId::of(&root, package, to);
        let mut drafts = Vec::new();
        for (ty, subject, rewrites) in self.state.unmigrated(root, package, at, to) {
            let subject = self.subject_at(&root, subject, package, to);
            let mut rounds: Vec<(BTreeSet<Box<str>>, Vec<FieldEdit>)> = Vec::new();
            for rewrite in rewrites {
                let value = rewrite
                    .value
                    .map(|value| self.build.upgrade(&rewrite.ty, &rewrite.field, &value, to))
                    .transpose()?;
                let edit = FieldEdit {
                    field: (*rewrite.field).into(),
                    value: value.map(Payload::new),
                    seen: Seen::new(rewrite.names),
                };
                match rounds
                    .iter_mut()
                    .find(|(fields, _)| !fields.contains(&rewrite.field))
                {
                    Some((fields, edits)) => {
                        fields.insert(rewrite.field);
                        edits.push(edit);
                    }
                    None => rounds.push((BTreeSet::from([rewrite.field]), vec![edit])),
                }
            }
            drafts.extend(
                rounds
                    .into_iter()
                    .filter_map(|(_, edits)| FieldEdits::new(edits))
                    .map(|edits| {
                        let group = id.group(&edits);
                        let draft = Draft {
                            ty: TypeName {
                                major: to,
                                ..ty.clone()
                            },
                            subject: subject.clone(),
                            edit: Edit::Fields(edits),
                            authority: Authority::Relaxed,
                        };
                        (draft, group)
                    }),
            );
        }
        Ok(drafts)
    }

    /// `subject` with the types of an edge's ends at `to` for `package` and
    /// at the root's level for any other.
    fn subject_at(&self, root: &Root, subject: Subject, package: &str, to: u32) -> Subject {
        let Subject::Edge {
            mut from,
            to: mut end,
        } = subject
        else {
            return subject;
        };
        for ty in [&mut from.ty, &mut end.ty] {
            ty.major = if &*ty.package == package {
                to
            } else {
                self.levels
                    .of(root, &ty.package)
                    .map_or(ty.major, |at| at.level)
            };
        }
        Subject::Edge { from, to: end }
    }

    /// The migrations under `root` that wrote values and whose level is not
    /// published, as the package and the major each goes to.
    #[must_use]
    pub fn unpublished(&self, root: Root) -> Vec<(Arc<str>, u32)> {
        self.state
            .migrations(root)
            .into_iter()
            .filter(|(package, major)| {
                self.levels
                    .of(&root, package)
                    .is_some_and(|at| *major > at.level)
            })
            .collect()
    }

    /// The one change that raises each of these packages, and the version of
    /// the level record it takes. The owner's voters vote on it, and
    /// [`Node::write`] writes it with their votes.
    ///
    /// # Errors
    ///
    /// Refuses a level that is not a raise, that this build does not read,
    /// or that breaks what a package needs of another. Refuses while a
    /// migration to the new level has begun, or this build could run one,
    /// and values are left.
    pub fn draft_levels(
        &self,
        root: Root,
        raises: &BTreeMap<Arc<str>, u32>,
    ) -> Result<(Draft, RecordVersion), LevelRefused> {
        let mut after = self.levels.all(&root);
        for (package, to) in raises {
            self.build.may_sign(package, *to)?;
            after.insert(Arc::clone(package), *to);
            if let Some(at) = self.levels.of(&root, package) {
                if *to <= at.level {
                    return Err(LevelRefused::NotARaise {
                        package: Arc::clone(package),
                        level: at.level,
                    });
                }
                let migrates = self.build.upgrades(package, at.level)
                    || !self.state.of_migration(root, package, *to).is_empty();
                if migrates && !self.state.unmigrated(root, package, at, *to).is_empty() {
                    return Err(LevelRefused::Unmigrated {
                        package: Arc::clone(package),
                        to: *to,
                    });
                }
            }
        }
        if let Some(broken) = self.build.broken_by(&after) {
            return Err(broken);
        }
        let edit = Majors::new(raises.clone())
            .and_then(|majors| majors.edit())
            .ok_or(LevelRefused::NothingToRaise)?;
        let (ty, subject) = Control::levels();
        Ok((
            Draft {
                ty,
                subject,
                edit,
                authority: Authority::Relaxed,
            },
            self.levels.next_record(&root),
        ))
    }

    /// This node's vote for `draft` as `record` of its subject. It counts when
    /// the node is a voter of the root's owner.
    ///
    /// # Errors
    ///
    /// Refuses a level that this build does not read, or does not state that
    /// it reads. A receiver cannot check what a voter's build reads, so this
    /// is the only place that can.
    pub fn vote(
        &self,
        root: Root,
        draft: &Draft,
        record: RecordVersion,
    ) -> Result<Vote, WriteError> {
        let owner = self.owner_or_refuse(&root)?;
        if draft.ty == Control::levels().0 {
            let majors = Majors::read(&draft.edit).map_err(|_| LevelRefused::NothingToRaise)?;
            for (package, major) in majors.get() {
                self.build.may_sign(package, *major)?;
            }
        }
        Ok(draft
            .edit
            .ballot(
                owner.id,
                root,
                &draft.ty,
                &draft.subject,
                record,
                ListVersion::FIRST,
            )
            .vote(self.identity.node, &self.identity.key))
    }

    /// Every field of one subject that this node holds an accepted change of,
    /// ordered by name, with what it shows for each. A field that was deleted
    /// is there, and so is one whose subject was removed. Nothing is there
    /// while the package has no level.
    pub fn fields(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> impl Iterator<Item = (&str, Shown)> {
        let at = self.state_level(&root, ty);
        let held = at.and_then(|at| self.above(ty, at.level));
        at.into_iter()
            .flat_map(move |at| self.state.fields(root, ty, subject, at))
            .map(move |(field, shown)| (field, held.clone().unwrap_or(shown)))
    }

    /// Every subject under `root` that this node holds an accepted change
    /// of, ordered by type. A removed subject is there. The major in a type
    /// is 0, since a subject is the same at every major.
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
        let opening = self.opening_of(&header)?;
        self.journal.commit(vec![record.clone()])?;
        self.reindex(opening, &record);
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

    /// The key and root of the chain an entry sits in, when its first entry
    /// is held or is this one.
    fn opening_of(&self, header: &SignedHeader) -> Result<Option<(PublicKey, Root)>, JournalError> {
        header.opening().map_or_else(
            || self.opening(&header.chain()),
            |opening| Ok(Some(opening)),
        )
    }

    /// Brings the indexes in memory in line with what `record` now is.
    fn reindex(&mut self, opening: Option<(PublicKey, Root)>, record: &Record) {
        if record.shelf != Shelf::Quarantined {
            let number = record.number();
            self.reached
                .entry(record.header().chain())
                .and_modify(|reached| *reached = number.max(*reached))
                .or_insert(number);
        }
        if let Some((key, root)) = opening {
            self.state.index(root, record);
            self.levels
                .index(root, &key, record, |owner, content, key, root| {
                    Self::judge_for(owner, content, key, root) == Verdict::Accepted
                });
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
        let opening = self.opening_of(&header)?;
        self.journal.commit(vec![moved.clone()])?;
        self.reindex(opening, &moved);
        if let (Shelf::Accepted, Some(root)) = (onto, header.founds()) {
            self.roots.insert(root, header.id());
        }
        Ok(true)
    }
}
