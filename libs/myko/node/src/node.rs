mod deciding;
mod handing;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    ActsBy, Admission, Authority, CONTROL, ChainHead, ChainId, Change, Content, Control,
    DecisionId, Delivery, Durable, Edit, Entry, EntryId, FieldEdit, FieldEdits, Finish,
    FinishedTransactions, FoundPrincipal, FoundThing, Group, Link, Majors, Marked, MigrationId,
    NextList, NodeId, NodeList, Opens, Origin, Payload, Place, Placed, PrincipalId, PublicKey,
    Receipt, RecordVersion, Root, RootKind, RuleSet, Salt, Seen, Sequence, Signer, StartId, Starts,
    Statement, Subject, ThingId, TypeName, Unsigned, Unverified,
};
use myko_journal::{Journal, JournalError, Note, Record, Shelf};

use crate::{
    env::Env,
    level::{At, Build, LevelReading, LevelRefused, Levels, Migration, Readiness},
    marks::Marks,
    standing::{
        Kept, Standing,
        engine::{Engine, Moves},
        reference::standing_on,
    },
    state::{Shown, State},
    strict::ProposalRefused,
    verdict::{Awaiting, ChainStop, Comparison, Fork, HeadReading, Missing, Refusal, Verdict},
};

pub use deciding::{Outcome, Removing, Step, Waiting};
pub use handing::TwoLists;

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
    #[error("only a voter of the root's owner proposes a strict change")]
    NotAVoter,
    /// The node stated its receipts for the next decision, and signs none
    /// until it holds that one. [`Node::finish`] finishes the place.
    #[error("the node signs no receipt until the next decision is finished")]
    ReceiptsStated,
    /// The list in force names this node with another admission than it has.
    #[error("the list names an earlier admission of this node")]
    NotAdmitted,
    #[error("a voter promised the highest round there is")]
    RoundsUsedUp,
    #[error(transparent)]
    Proposal(#[from] ProposalRefused),
}

/// Whom a write is made for, and what lets this node make it.
#[derive(Clone, Copy)]
struct Acting {
    made_for: PrincipalId,
    by: ActsBy,
}

/// What a commit of the node takes along.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Takes {
    /// What waits to be stored of decisions.
    Decisions,
    Nothing,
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
    /// What this program reads.
    build: Build,
    /// The level of each package, rebuilt from the journal at open. It
    /// reads the answer the standing function gave each entry, and judges
    /// nothing itself.
    levels: Levels,
    /// The entries this node keeps and last answered as refused. The sender
    /// of one is told how it stands when it hands it over again.
    refused: BTreeSet<EntryId>,
    /// What this node keeps of each owner's sequence, and what it tries to
    /// have decided.
    deciding: deciding::Deciding,
    /// What a list has to name so that this node signs as a member of it.
    admission: Admission,
    /// Which signatures toward decisions it made.
    marks: Marks,
    /// How many bytes it hands on in one message.
    part: usize,
    /// One that it was shown and did not know.
    forgotten: Option<Marked>,
    /// Why the journal failed, once it has. The node is stopped then.
    failure: Option<JournalError>,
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

/// Every record of `journal`, each once.
///
/// The records of a chain come in the order of their numbers. What stands
/// does not depend on the order, but the work does: an entry that arrives
/// before the one it links to waits and is tried again.
fn load<J: Journal>(journal: &J) -> Result<Vec<Record>, JournalError> {
    let mut records = Vec::new();
    let mut listed = BTreeSet::new();
    for chain in journal.chains()? {
        // NOTE(ts): an entry leaves quarantine only after every one before
        // it is stored, so nothing past the first empty number is off the
        // set-aside list. The journal's top is no bound: a quarantined entry can
        // claim any number. Checkpoints (unit 8) let a chain start later
        // than 1, and then this walk starts at the cut the chain links to.
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at {
            let found = journal.at(&chain, number)?;
            if found.is_empty() {
                break;
            }
            listed.extend(found.iter().map(|record| record.header().id()));
            records.extend(found);
            at = number.next();
        }
    }
    records.extend(
        journal
            .set_aside()?
            .into_iter()
            .filter(|record| !listed.contains(&record.header().id())),
    );
    Ok(records)
}

/// The notes of which change follows each list, for those that no journal has.
fn chosen(engine: &mut Engine) -> Vec<Note> {
    engine
        .unstored_lists()
        .into_iter()
        .map(|(list, next)| Note {
            name: NextList { list, next }.name(),
            value: next.encode(),
        })
        .collect()
}

/// Whether the line of `voter` holds the list with this name.
fn nodes_known(voter: Option<&crate::strict::Voter>, list: &DecisionId) -> bool {
    voter.is_some_and(|voter| voter.line.list_named(list).is_some())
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
    pub fn open(
        identity: Identity<S>,
        mut journal: J,
        build: Build,
        mut env: Env,
    ) -> Result<Self, JournalError> {
        let starts = journal.start()?;
        let mut start = [0; 16];
        env.entropy.fill(&mut start);
        let mut notes = journal.notes()?;
        let marks = Marks::new(StartId(start), Marks::take_from(&mut notes)?);
        let mut loaded = deciding::Loaded::from_notes(notes)?;
        let admission = if let Some(admission) = loaded.admission.take() {
            admission
        } else {
            let mut id = [0; 16];
            env.entropy.fill(&mut id);
            let since = env.clock.now();
            let admission = Admission { since, id };
            journal.commit_noted(
                Vec::new(),
                vec![Note {
                    name: Admission::NAME.to_vec(),
                    value: admission.encode(),
                }],
            )?;
            admission
        };
        let records = load(&journal)?;
        let mut engine = Engine::holding(env.clock.now(), loaded.next_lists());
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
        let mut levels = Levels::default();
        let mut corrected = Vec::new();
        for mut record in records {
            let id = record.header().id();
            let Some(standing) = engine.standing(&id) else {
                continue;
            };
            let shelf = standing.shelf();
            if record.shelf != shelf {
                record.shelf = shelf;
                corrected.push(record.clone());
            }
            if let Some((_, root)) = engine.opening(&record.header().chain()) {
                state.index(root, &record, &standing);
                levels.index(root, &record, &standing);
            }
        }
        let chosen = chosen(&mut engine);
        if !corrected.is_empty() || !chosen.is_empty() {
            journal.commit_noted(corrected, chosen)?;
        }
        let deciding = loaded.over(&mut engine)?;
        Ok(Self {
            identity,
            journal,
            env,
            starts,
            engine,
            state,
            build,
            levels,
            refused: BTreeSet::new(),
            deciding,
            admission,
            marks,
            part: handing::PART,
            forgotten: None,
            failure: None,
        })
    }

    /// Why this node is stopped, or `None` while it runs.
    ///
    /// A commit that fails may still be stored, and the journal cannot say
    /// until it is read again. So a node whose journal failed forgets what
    /// it holds and answers nothing more. Every call that can fail returns
    /// the journal's error, and every other answers that it is stopped, or
    /// as a node that holds nothing. [`Node::close`] hands the journal back,
    /// and [`Node::open`] reads what it stored.
    #[must_use]
    pub const fn failure(&self) -> Option<&JournalError> {
        self.failure.as_ref()
    }

    fn running(&self) -> Result<(), JournalError> {
        self.failure.clone().map_or(Ok(()), Err)
    }

    /// Stops the node when the journal failed. Its memory may be ahead of
    /// the journal then, or behind it, so none of it is kept.
    fn or_stop<T>(&mut self, result: Result<T, JournalError>) -> Result<T, JournalError> {
        if let Err(error) = &result
            && self.failure.is_none()
        {
            self.failure = Some(JournalError(format!(
                "the node is stopped until its journal is opened again: {error}"
            )));
            self.engine = Engine::new(self.env.clock.now());
            self.state = State::default();
            self.levels = Levels::default();
            self.refused = BTreeSet::new();
            self.deciding = deciding::Deciding::default();
        }
        result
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

    /// Whether this node has seen `key`, which something permitted names,
    /// sign two entries with one number. It is a report. What a fork holds back is
    /// decided for each chain, from the forked number up.
    #[must_use]
    pub fn is_frozen(&self, key: &PublicKey) -> bool {
        self.engine.is_frozen(key)
    }

    /// Whether this node accepts `entry` for now: by its own clock alone,
    /// or while it does not hold an entry that could take it back: the one a
    /// removal names, or one held as a header alone while no receipt of a
    /// voter covers `entry`. Such an entry is shown as not yet final.
    ///
    /// An entry that is not provisional can still name in
    /// [`Standing::lacks`] what could show that it was withdrawn.
    /// [`Standing::is_settled`] asks for neither.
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
        self.engine.standing(entry)
    }

    /// The verdict of [`Node::standing_of`].
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn verdict_of(&self, entry: &EntryId) -> Result<Option<Verdict>, JournalError> {
        self.running()?;
        Ok(self.standing_of(entry).map(|standing| standing.verdict))
    }

    /// How many times this node tried an entry or judged one, since it
    /// opened. The cost of an arrival is counted by it.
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
        let reference = standing_on(
            records.iter().map(Record::durable),
            self.engine.list_choices(),
            self.env.clock.now(),
        );
        let mut found = Vec::new();
        for record in &records {
            let id = record.header().id();
            let expected = reference.get(&id);
            let node = self.engine.standing(&id);
            let shelved = expected.is_some_and(|expected| expected.shelf() == record.shelf);
            if expected != node.as_ref() || !shelved {
                found.push(Disagreement {
                    entry: id,
                    reference: expected.cloned(),
                    node,
                    shelf: Some(record.shelf),
                });
            }
        }
        let held: BTreeSet<EntryId> = records.iter().map(|record| record.header().id()).collect();
        for id in self.engine.ids().filter(|id| !held.contains(id)) {
            found.push(Disagreement {
                entry: *id,
                reference: None,
                node: self.engine.standing(id),
                shelf: None,
            });
        }
        Ok(found)
    }

    /// Which change of the list this node holds to follow each list. The
    /// standing of an entry rests on it, since of two the first that is held
    /// stays.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn next_lists(&self) -> Result<&BTreeMap<DecisionId, DecisionId>, JournalError> {
        self.running()?;
        Ok(self.engine.list_choices())
    }

    /// The owner of `root`, when this node holds its founding.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn owner_of(&self, root: &Root) -> Result<Option<PrincipalId>, JournalError> {
        self.running()?;
        Ok(self.engine.owner(root).ok().map(|owner| owner.id))
    }

    /// The newest list of `owner` that this node holds an entry of, and its
    /// name, which an entry gives as the list it rests on.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn newest_list_of(
        &self,
        owner: &PrincipalId,
    ) -> Result<Option<(DecisionId, NodeList)>, JournalError> {
        self.running()?;
        Ok(self
            .engine
            .newest_list(owner)
            .map(|(name, nodes)| (name, nodes.clone())))
    }

    /// The nodes this node takes as designated for `owner`: those on the
    /// newest list that it holds an entry of.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn designated(&self, owner: &PrincipalId) -> Result<Option<NodeList>, JournalError> {
        self.running()?;
        Ok(self
            .engine
            .newest_list(owner)
            .map(|(_, nodes)| nodes.clone()))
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
    /// entries the draft names there. A height in the draft is replaced. A
    /// strict draft is written as it was voted. [`Node::decide`] makes one.
    ///
    /// The draft's type names the major its values are in, and that must be
    /// the root's level. The node never relabels a value.
    ///
    /// # Errors
    ///
    /// Returns an error if this node would not accept the entry from another,
    /// or could not make it durable. Nothing is written then.
    pub fn write(&mut self, root: Root, draft: Draft) -> Result<Entry, WriteError> {
        self.write_from(root, draft, None)
    }

    fn write_from(
        &mut self,
        root: Root,
        draft: Draft,
        origin: Option<Origin>,
    ) -> Result<Entry, WriteError> {
        self.running()?;
        self.at_level(&root, &draft.ty)?;
        let acting = self.for_owner(&root)?;
        let group = self.group();
        self.change(root, acting, draft, group, origin)
    }

    /// Writes one change under `root` for `made_for`, a principal that this
    /// node is designated by and that holds a grant under the root.
    ///
    /// The entry names one grant, and stands or falls with it. When several
    /// cover the write, the node names one that allows it now, and of those
    /// the one that ends last.
    ///
    /// # Errors
    ///
    /// As [`Node::write`]. Refuses when this node holds no grant that covers
    /// the write. A grant does not lift the level: a build that
    /// does not read the root's level for the type's package writes nothing
    /// of it, whatever the grant covers.
    pub fn write_for(
        &mut self,
        root: Root,
        made_for: PrincipalId,
        draft: Draft,
    ) -> Result<Entry, WriteError> {
        self.running()?;
        self.at_level(&root, &draft.ty)?;
        let grant = self
            .engine
            .grant_for(&root, &made_for, &self.key(), &draft.ty, &draft.subject)
            .ok_or(WriteError::NotAccepted(Verdict::Pending(Awaiting::Grant(
                made_for,
            ))))?;
        let acting = Acting {
            made_for,
            by: ActsBy::Grant {
                grant,
                list: self.newest_list(&made_for)?.0,
            },
        };
        let group = self.group();
        self.change(root, acting, draft, group, None)
    }

    /// Writes one change under `root` for the root's owner, resting on a
    /// statement that names this node: an acts-for statement, a standing
    /// grant, or a lending that the owner accepted.
    ///
    /// # Errors
    ///
    /// As [`Node::write`]. A node whose statement has not started or has
    /// ended by its own clock writes nothing. A statement does not lift the
    /// level either, as for [`Node::write_for`].
    pub fn write_under(
        &mut self,
        root: Root,
        statement: EntryId,
        draft: Draft,
    ) -> Result<Entry, WriteError> {
        self.running()?;
        self.at_level(&root, &draft.ty)?;
        let acting = self.under(&root, statement)?;
        let group = self.group();
        self.change(root, acting, draft, group, None)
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

    /// Acting for the root's owner as one of its designated nodes.
    fn for_owner(&self, root: &Root) -> Result<Acting, WriteError> {
        let owner = self.owner_or_refuse(root)?;
        Ok(Acting {
            made_for: owner,
            by: ActsBy::Designation(self.newest_list(&owner)?.0),
        })
    }

    /// The newest list of `principal` that an entry held here makes, and its
    /// name.
    fn newest_list(&self, principal: &PrincipalId) -> Result<(DecisionId, &NodeList), WriteError> {
        self.engine
            .newest_list(principal)
            .ok_or(WriteError::NotAccepted(Verdict::Pending(
                Awaiting::Founding(Root::Principal(*principal)),
            )))
    }

    /// Acting for the root's owner under `statement`.
    fn under(&self, root: &Root, statement: EntryId) -> Result<Acting, WriteError> {
        Ok(Acting {
            made_for: self.owner_or_refuse(root)?,
            by: ActsBy::Statement(statement),
        })
    }

    /// Refuses a draft that is not in the shape of the root's level, or
    /// whose level this build does not read. No level governs a control
    /// type.
    fn at_level(&self, root: &Root, ty: &TypeName) -> Result<(), LevelRefused> {
        if &*ty.package == CONTROL {
            return Ok(());
        }
        let level = self.readable_level(root, &ty.package)?.level;
        if ty.major == level {
            Ok(())
        } else {
            Err(LevelRefused::NotAtLevel {
                ty: ty.clone(),
                level,
            })
        }
    }

    /// The content of the change that `draft` is, as `acting` writes it.
    fn content(
        &self,
        root: Root,
        acting: Acting,
        draft: Draft,
        group: Group,
        origin: Option<Origin>,
    ) -> Content {
        let edit = match draft.authority {
            // The votes cover the edit with its heights.
            Authority::Strict(_) | Authority::Level { .. } => draft.edit,
            Authority::Relaxed => draft.edit.map_seen(|field, seen| {
                let height = self
                    .state
                    .height_above(root, &draft.ty, &draft.subject, field, seen);
                seen.clone().at(height)
            }),
        };
        Content::Change(Box::new(Change {
            writer: self.identity.node,
            made_for: acting.made_for,
            by: acting.by,
            group,
            origin,
            ty: draft.ty,
            subject: draft.subject,
            edit,
            authority: draft.authority,
            fresh_proof: None,
            time: self.env.clock.now(),
        }))
    }

    fn change(
        &mut self,
        root: Root,
        acting: Acting,
        draft: Draft,
        group: Group,
        origin: Option<Origin>,
    ) -> Result<Entry, WriteError> {
        let content = self.content(root, acting, draft, group, origin);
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
        self.running()?;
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
    pub fn finish_transactions(
        &mut self,
        root: Root,
        transactions: Vec<Finish>,
    ) -> Result<Entry, WriteError> {
        let finished = FinishedTransactions::new(self.identity.node, transactions).ok_or(
            WriteError::Unbuildable("a statement names each finished transaction once"),
        )?;
        self.append(
            &Target::Under(root),
            &Content::FinishedTransactions(finished),
        )
    }

    /// What this node shows for one field of one subject under `root`, at
    /// the root's level. The major in `ty` plays no part.
    #[must_use]
    pub fn shown(&self, root: Root, ty: &TypeName, subject: &Subject, field: &str) -> Shown {
        if self.failure.is_some() {
            return Shown::Stopped;
        }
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
        if self.failure.is_some() {
            return LevelReading::Stopped;
        }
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
        self.engine.holds_founding(root) && self.unread(root).is_empty()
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
        self.running()?;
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
    /// Returns the journal's error once it has failed.
    pub fn ready(&self, root: &Root) -> Result<BTreeMap<Arc<str>, Readiness>, JournalError> {
        self.running()?;
        let nodes = self
            .engine
            .owner(root)
            .ok()
            .and_then(|owner| self.engine.newest_list(&owner.id));
        let Some((_, nodes)) = nodes else {
            return Ok(BTreeMap::new());
        };
        Ok(self
            .levels
            .all(root)
            .into_iter()
            .map(|(package, level)| {
                let said = nodes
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
        self.running()?;
        let package: Arc<str> = package.into();
        let at = self.readable_level(&root, &package)?;
        self.can_read(&package, to)?;
        let id = MigrationId::of(&root, &package, to);
        if to >= at.level {
            let acting = self.for_owner(&root)?;
            for (draft, group) in self.rewrites(root, &package, at, to)? {
                self.change(root, acting, draft, group, None)?;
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
    /// the level record it takes. [`Node::decide`] puts it to the
    /// owner's voters.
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
        if self.failure.is_some() {
            return Err(LevelRefused::Stopped);
        }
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

    /// Every field of one subject that this node holds an accepted change of,
    /// ordered by name, with what it shows for each. A field that was deleted
    /// is there, and so is one whose subject was removed. Nothing is there
    /// while the package has no level.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed. A stopped node holds
    /// nothing, and an empty answer would read as a subject that is not
    /// there.
    pub fn fields(
        &self,
        root: Root,
        ty: &TypeName,
        subject: &Subject,
    ) -> Result<impl Iterator<Item = (&str, Shown)>, JournalError> {
        self.running()?;
        let at = self.state_level(&root, ty);
        let held = at.and_then(|at| self.above(ty, at.level));
        Ok(at
            .into_iter()
            .flat_map(move |at| self.state.fields(root, ty, subject, at))
            .map(move |(field, shown)| (field, held.clone().unwrap_or(shown))))
    }

    /// Every subject under `root` that this node holds an accepted change
    /// of, ordered by type. A removed subject is there. The major in a type
    /// is 0, since a subject is the same at every major.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed, as for
    /// [`Node::fields`].
    pub fn subjects(
        &self,
        root: Root,
    ) -> Result<impl Iterator<Item = (&TypeName, &Subject)>, JournalError> {
        self.running()?;
        Ok(self.state.subjects(root))
    }

    /// Signs a receipt for every chain this node holds under `root`. A chain
    /// whose key nothing permitted names is left out.
    ///
    /// The receipt covers what this node can judge. The head of a chain ends
    /// before the first entry whose right it cannot judge yet, because it lacks
    /// the content or something that the right rests on. A later receipt goes
    /// on from there once that arrives.
    ///
    /// The receipt also names each removal under `root` that this node holds
    /// and that no earlier receipt in its chain names, so that what it covers
    /// from now on is not taken for work that was finished before.
    ///
    /// It names the list in force. A chain whose key is removed is left out, and
    /// so is one where a change of the list binds this voter to a branch that
    /// this node does not hold, or to two.
    ///
    /// # Errors
    ///
    /// Returns an error if this node is not a receipt signer for the root's
    /// owner, or could not make the receipt durable. A voter that stated its
    /// receipts for the next decision signs none until it holds that one, and
    /// a voter signs none while it lacks the decision that made the newest list
    /// ([`Node::catch_up`]).
    pub fn sign_receipt(&mut self, root: Root) -> Result<Entry, WriteError> {
        self.running()?;
        let owner = self.owner_or_refuse(&root)?;
        let list = self.list_for_receipts(&owner)?;
        let own = ChainId::of(&self.key(), &root);
        let heads = self
            .engine
            .chains_under(&root)
            .into_iter()
            .filter_map(|chain| {
                // NOTE(ts): the line may hold a removal that no entry brought
                // here yet.
                let line = self.deciding.known(&owner).map(|voter| &voter.line);
                let key = self.engine.opening(&chain).map(|(key, _)| key);
                if key.is_some_and(|key| line.is_some_and(|line| line.is_removed(&key))) {
                    return None;
                }
                let bound = line.map(|line| line.bound_in(&chain)).unwrap_or_default();
                self.engine.head_to_name(&own, &chain, &bound)
            })
            .collect();
        let receipt = Receipt::new(owner, list, self.identity.node, heads, self.env.clock.now())
            .ok_or(WriteError::Unbuildable("a receipt names each chain once"))?
            .naming(self.engine.removals_to_name(&root, &own));
        self.append(&Target::Under(root), &Content::Receipt(receipt))
    }

    /// The list that a receipt of this node names, when it may sign one.
    fn list_for_receipts(&self, owner: &PrincipalId) -> Result<DecisionId, WriteError> {
        let (list, nodes) = self.newest_list(owner)?;
        let Some(member) = nodes.member(&self.identity.node) else {
            // The checks of the entry say that it is no receipt signer.
            return Ok(list);
        };
        if member.admission != self.admission {
            return Err(WriteError::NotAdmitted);
        }
        if !member.roles.votes() {
            return Ok(list);
        }
        let founding = DecisionId::founding(owner);
        let voter = self.deciding.known(owner);
        if voter.is_some_and(crate::strict::Voter::is_stating) {
            return Err(WriteError::ReceiptsStated);
        }
        // NOTE(ts): the line and the entries come to a voter apart. While one
        // of them lacks a list that the other has, this voter waits.
        let of_the_line = voter.map_or(founding, |voter| voter.line.list().0);
        if of_the_line == list {
            Ok(list)
        } else {
            let lacked = if nodes_known(voter, &list) {
                of_the_line
            } else {
                list
            };
            Err(WriteError::NotAccepted(Verdict::Pending(Awaiting::List(
                lacked,
            ))))
        }
    }

    /// The chains under `root` that a receipt of this node does not cover to
    /// their end: at which entry each stops, since when, and what is missing.
    /// Work past such an entry is never finished by this node's word. An
    /// operator reads it. Nothing is logged for it. An entry that is refused for
    /// good stops nothing, with or without its place in its chain.
    ///
    /// It says the same on a node that signs no receipts, of the receipts that
    /// one would sign that holds what this node does. It looks at every chain
    /// the node holds.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed. A stopped node holds
    /// nothing, and an empty answer would read as nothing in the way.
    pub fn receipt_stops(&self, root: &Root) -> Result<Vec<ChainStop>, JournalError> {
        self.running()?;
        let own = ChainId::of(&self.key(), root);
        Ok(self.engine.stops(root, &own))
    }

    /// Takes an entry, or a withheld header, from another node.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails. A verdict is not an error.
    /// The node is stopped then, as [`Node::failure`] says.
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
            return Ok(self.again(&id));
        }
        let kept = Kept::of(&durable, opening);
        // NOTE(ts): an entry with no place in its chain is not kept. One
        // whose content is refused is, since the entries after it link to
        // it, and a node that holds its header alone keeps them.
        if held.is_none()
            && self.engine.would(&kept).verdict == Verdict::Refused(Refusal::BrokenLink)
        {
            return Ok(Verdict::Refused(Refusal::BrokenLink));
        }
        self.take(durable, kept)?;
        self.look_for_forgotten(&id)?;
        let verdict = self
            .standing_of(&id)
            .map_or(Verdict::Duplicate, |standing| standing.verdict);
        if matches!(verdict, Verdict::Refused(_)) {
            self.refused.insert(id);
        }
        Ok(verdict)
    }

    /// The answer to an entry this node already holds. A sender that was
    /// told an entry is refused hands it over again, and hears how it stands
    /// now.
    fn again(&mut self, id: &EntryId) -> Verdict {
        match self.engine.standing(id).map(|standing| standing.verdict) {
            Some(refused @ Verdict::Refused(_)) => {
                self.refused.insert(*id);
                refused
            }
            Some(verdict) if self.refused.remove(id) => verdict,
            _ => Verdict::Duplicate,
        }
    }

    /// The entries under `root` that this node keeps for the owner and does
    /// not show, each with the reason: those past a fork, those that the
    /// statement they name did not allow, and those that are refused. One
    /// that names an entry in [`Standing::lacks`] may stand once this node
    /// holds that entry whole.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn held(&self, root: &Root) -> Result<Vec<(EntryId, Standing)>, JournalError> {
        self.running()?;
        Ok(self
            .journal
            .set_aside()?
            .iter()
            .filter(|record| {
                record.shelf == Shelf::Held
                    && self
                        .engine
                        .opening(&record.header().chain())
                        .is_some_and(|(_, under)| under == *root)
            })
            .filter_map(|record| {
                let id = record.header().id();
                Some((id, self.engine.standing(&id)?))
            })
            .collect())
    }

    /// Reads the clock, and judges again every entry whose standing the
    /// clock decides: held when its statement ended, shown when its
    /// statement started. A node calls it as often as it shows entries.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails. The node is stopped then, as
    /// [`Node::failure`] says.
    pub fn expire(&mut self) -> Result<(), JournalError> {
        self.running()?;
        let moves = self.engine.tick(self.env.clock.now());
        let stored = self.commit(None, moves, Takes::Nothing);
        self.or_stop(stored)
    }

    /// The newest entry of `chain` in this node's copy, with its standing.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn head(&self, chain: &ChainId) -> Result<HeadReading, JournalError> {
        self.running()?;
        Ok(self.read_head(chain))
    }

    fn read_head(&self, chain: &ChainId) -> HeadReading {
        let Some((key, root)) = self.engine.opening(chain) else {
            return HeadReading::Unknown;
        };
        let Some(copy) = self.engine.tip(chain) else {
            return HeadReading::Unknown;
        };
        if let Some(number) = self.engine.fork_point(chain) {
            return HeadReading::Forked(Fork {
                key,
                chain: *chain,
                number,
            });
        }
        // NOTE(ts): the furthest head each receipt signer of the root's owner
        // named, below the fork of the signer's own chain.
        let known = self.engine.owner(&root).ok().and_then(|owner| {
            owner
                .members()
                .filter_map(|member| {
                    self.engine
                        .furthest_head(&ChainId::of(&member.key, &root), chain)
                })
                .max_by_key(|head| head.number)
        });
        match known {
            Some(known) if known.number > copy.number => HeadReading::Behind { copy, known },
            _ => HeadReading::Current(copy),
        }
    }

    /// The lowest number of `chain` whose content this node does not hold.
    /// `None` when it holds every entry of the chain whole.
    ///
    /// # Errors
    ///
    /// Returns the journal's error once it has failed.
    pub fn first_withheld(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.running()?;
        Ok(self.engine.first_withheld(chain))
    }

    /// Compares another node's head of a chain with this node's copy.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal cannot be read.
    pub fn compare(&self, theirs: &ChainHead) -> Result<Comparison, JournalError> {
        self.running()?;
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
                match self.engine.last(&chain) {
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
        let verified = Unsigned::new(RuleSet::CURRENT, self.starts, place, content, Salt(salt))
            .sign_own(&self.identity.key);
        let Placed::Durable(durable) = verified.placed() else {
            return Err(WriteError::Unbuildable("a node's own write is numbered"));
        };
        let Delivery::Full(entry) = durable.delivery().clone() else {
            return Err(WriteError::Unbuildable("a node writes what it says"));
        };
        let opening = match durable.header().opening() {
            Some(opening) => opening,
            None => self
                .engine
                .opening(&durable.header().chain())
                .ok_or(WriteError::Unbuildable("a later entry of a chain not held"))?,
        };
        // NOTE(ts): a node's own entry passes the checks a received one
        // does, but for the signatures that this call made. Nothing is
        // written unless it is accepted. A quarantined entry in the node's
        // own chain would fork it on the next write.
        let kept = Kept::of(&durable, opening);
        if let Some((owner, decision)) = self.deciding.decided_now {
            kept.is_proven_by(owner, decision);
        }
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
        let stored = self.commit(Some(durable), moves, Takes::Decisions);
        self.or_stop(stored)
    }

    /// Stores what the engine already answers. Its callers stop the node
    /// when this fails.
    fn commit(
        &mut self,
        arrival: Option<Durable>,
        moves: Moves,
        takes: Takes,
    ) -> Result<(), JournalError> {
        let mut batch = Vec::new();
        let new = arrival.as_ref().map(|durable| durable.header().id());
        if let Some(durable) = arrival {
            let onto = self
                .engine
                .standing(&durable.header().id())
                .map_or(Shelf::Quarantined, |standing| standing.shelf());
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
        // A sole voter signs its decision and writes it in one commit. The
        // clock moves entries as well, and that takes no decision along.
        let mut notes = chosen(&mut self.engine);
        if takes == Takes::Decisions {
            notes.extend(self.deciding.take_with_next());
            notes.extend(self.marks.unstored());
        }
        if batch.is_empty() && notes.is_empty() {
            return Ok(());
        }
        if takes == Takes::Nothing {
            notes.extend(self.marks.unstored());
        }
        self.journal.commit_noted(batch.clone(), notes)?;
        self.marks.are_stored();
        for record in &batch {
            if let Some((_, root)) = self.engine.opening(&record.header().chain())
                && let Some(standing) = self.engine.standing(&record.header().id())
            {
                self.state.index(root, record, &standing);
                self.levels.index(root, record, &standing);
            }
        }
        Ok(())
    }
}
