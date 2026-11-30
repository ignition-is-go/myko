//! Entities as a command and a view reach them, and the node's own command log.

use std::collections::BTreeSet;

use hyphae::CellMap;
use myko_items::{
    edge::{EdgePreset, EdgeRow, MykoEdge},
    node_commands::NodeCommandLog,
};

use super::*;
use crate::{
    EdgeRowKey, Walk, WalkAccess, WalkBatch,
    entry::{EdgeRef, EntityRef, Entry},
};

fn subject_of<T: MykoItem>(id: &T::Id) -> Subject {
    Subject::Entity(EntityRef::new(T::TYPE_NAME, id.as_ref()))
}

fn decode<T: MykoItem>(subject: &Subject, change: &Change) -> Result<Option<Arc<T>>, NodeError> {
    let Change::Set { payload } = change else {
        return Ok(None);
    };
    serde_json::from_slice(payload.as_bytes())
        .map(|value| Some(Arc::new(value)))
        .map_err(|error| {
            NodeError::InvalidItemMutation(format!("{subject:?} does not decode: {error}"))
        })
}

fn decode_edge<E: MykoEdge>(
    edge: &EdgeRef,
    change: &Change,
) -> Result<Option<Arc<EdgeRow<E>>>, NodeError> {
    let Change::Set { payload } = change else {
        return Ok(None);
    };
    E::from_payload(payload)
        .map(|payload| Some(Arc::new(EdgeRow::new(&edge.from.id, &edge.to.id, payload))))
        .map_err(|error| {
            NodeError::InvalidItemMutation(format!("{edge:?} does not decode: {error}"))
        })
}

/// The end of an edge an entity is at.
#[derive(Clone, Copy)]
enum End {
    From,
    To,
}

impl End {
    const fn of(self, edge: &EdgeRef) -> &EntityRef {
        match self {
            Self::From => &edge.from,
            Self::To => &edge.to,
        }
    }
}

/// What a command's drafts so far did to a subject, if they touched it.
fn drafted<'a>(drafts: &'a [EntryDraft], subject: &Subject) -> Option<&'a Change> {
    drafts
        .iter()
        .rev()
        .find(|draft| &draft.subject == subject)
        .map(|draft| &draft.change)
}

impl ScopeId {
    /// Returns the log `node_id` records in when a command declares no scope.
    #[doc(hidden)]
    #[must_use]
    pub fn node_command_log(node_id: NodeId) -> Self {
        Self::for_item::<NodeCommandLog>(&node_id.to_string().into())
    }
}

impl CommandContext {
    /// Adds an entity's new value to this command's group of entries.
    ///
    /// # Errors
    ///
    /// Returns an error if the entity cannot be encoded.
    pub fn set_entity<T: MykoItem>(&self, item: &T) -> Result<(), NodeError> {
        // NOTE(ts): a payload is stored and copied as written and never
        // hashed in another form, so byte fields take the compact form.
        let payload = myko_items::bytes::compact(|| serde_json::to_vec(item))
            .map_err(|error| NodeError::InvalidItemMutation(error.to_string()))?;
        self.draft(EntryDraft {
            subject: subject_of::<T>(item.item_id()),
            change: Change::Set {
                payload: Payload::new(payload),
            },
        })
    }

    /// Adds an entity's removal to this command's group of entries, with the
    /// removal of every edge at it and of everything it contains.
    ///
    /// An edge of a type this build does not declare is removed and not
    /// followed, because only a declaration says what an edge contains.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's state or the command's entries are
    /// unavailable.
    pub fn remove_entity<T: MykoItem>(&self, id: &T::Id) -> Result<(), NodeError> {
        let mut drafts = self.entries.lock().map_err(|_| NodeError::Poisoned)?;
        let mut removals = Vec::new();
        let mut removed = BTreeSet::new();
        let mut parted = BTreeSet::new();
        let mut pending = vec![EntityRef::new(T::TYPE_NAME, id.as_ref())];
        while let Some(entity) = pending.pop() {
            if !removed.insert(entity.clone()) {
                continue;
            }
            for end in [End::From, End::To] {
                for edge in self.edges_at(&drafts, &entity, end)? {
                    if matches!(end, End::From)
                        && EdgePreset::declared(&edge.ty) == Some(EdgePreset::Contains)
                    {
                        pending.push(edge.to.clone());
                    }
                    if parted.insert(edge.clone()) {
                        removals.push(EntryDraft {
                            subject: Subject::Edge(edge),
                            change: Change::Removed,
                        });
                    }
                }
            }
            removals.push(EntryDraft {
                subject: Subject::Entity(entity),
                change: Change::Removed,
            });
        }
        drafts.extend(removals);
        drop(drafts);
        Ok(())
    }

    /// Returns the edges at one end of which `entity` is: those the node
    /// holds, as `drafts` changed them.
    fn edges_at(
        &self,
        drafts: &[EntryDraft],
        entity: &EntityRef,
        end: End,
    ) -> Result<BTreeSet<EdgeRef>, NodeError> {
        let mut edges = self.node.read_entities(|store| match end {
            End::From => store.edges_from(entity).collect::<BTreeSet<_>>(),
            End::To => store.edges_into(entity).collect(),
        })?;
        for draft in drafts {
            let Subject::Edge(edge) = &draft.subject else {
                continue;
            };
            if end.of(edge) != entity {
                continue;
            }
            match draft.change {
                Change::Set { .. } => edges.insert(edge.clone()),
                Change::Removed => edges.remove(edge),
            };
        }
        Ok(edges)
    }

    /// Connects two entities with an edge of type `E`, or replaces what the
    /// edge between them carries. Connecting a pair that is already connected
    /// with the same payload writes nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if `E` is a `contains` edge and the child already has
    /// a parent, or if the payload cannot be encoded.
    pub fn connect<E: MykoEdge>(
        &self,
        from: &<E::From as MykoItem>::Id,
        to: &<E::To as MykoItem>::Id,
        payload: &E,
    ) -> Result<(), NodeError> {
        let payload = payload
            .to_payload()
            .map_err(|error| NodeError::InvalidItemMutation(error.to_string()))?;
        self.connect_as(EdgeRef::of::<E>(from, to), E::PRESET, payload)
    }

    /// Connects two entities with an edge whose ends are named when it is
    /// written, as [`Self::connect`] does for an edge type that fixes them.
    ///
    /// # Errors
    ///
    /// Returns an error if this build does not declare the edge type, or if
    /// it is a `contains` edge and the child already has a parent.
    #[doc(hidden)]
    pub fn connect_named(&self, edge: EdgeRef, payload: Payload) -> Result<(), NodeError> {
        let preset = EdgePreset::declared(&edge.ty).ok_or_else(|| {
            NodeError::InvalidItemMutation(format!("{} is not a declared edge type", edge.ty))
        })?;
        self.connect_as(edge, preset, payload)
    }

    fn connect_as(
        &self,
        edge: EdgeRef,
        preset: EdgePreset,
        payload: Payload,
    ) -> Result<(), NodeError> {
        let mut drafts = self.entries.lock().map_err(|_| NodeError::Poisoned)?;
        if matches!(preset, EdgePreset::Contains) {
            let parent = self
                .edges_at(&drafts, &edge.to, End::To)?
                .into_iter()
                .find(|other| {
                    other != &edge && EdgePreset::declared(&other.ty) == Some(EdgePreset::Contains)
                });
            if let Some(parent) = parent {
                return Err(NodeError::InvalidItemMutation(format!(
                    "{:?} is already contained by {:?} through {}; a contained entity has one parent",
                    edge.to, parent.from, parent.ty
                )));
            }
        }
        let subject = Subject::Edge(edge);
        let change = Change::Set { payload };
        if self.change_of(&drafts, &subject)?.as_ref() != Some(&change) {
            drafts.push(EntryDraft { subject, change });
        }
        drop(drafts);
        Ok(())
    }

    /// Removes the edge of type `E` between two entities and leaves both
    /// entities. Disconnecting a pair that is not connected writes nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's state or the command's entries are
    /// unavailable.
    pub fn disconnect<E: MykoEdge>(
        &self,
        from: &<E::From as MykoItem>::Id,
        to: &<E::To as MykoItem>::Id,
    ) -> Result<(), NodeError> {
        let subject = Subject::Edge(EdgeRef::of::<E>(from, to));
        let mut drafts = self.entries.lock().map_err(|_| NodeError::Poisoned)?;
        if matches!(self.change_of(&drafts, &subject)?, Some(Change::Set { .. })) {
            drafts.push(EntryDraft {
                subject,
                change: Change::Removed,
            });
        }
        drop(drafts);
        Ok(())
    }

    /// Reads the edge of type `E` between two entities: what this command
    /// wrote to it so far, or else what the node holds.
    ///
    /// # Errors
    ///
    /// Returns an error if the edge's payload does not decode as `E`.
    pub fn edge<E: MykoEdge>(
        &self,
        from: &<E::From as MykoItem>::Id,
        to: &<E::To as MykoItem>::Id,
    ) -> Result<Option<Arc<EdgeRow<E>>>, NodeError> {
        let edge = EdgeRef::of::<E>(from, to);
        let drafts = self.entries.lock().map_err(|_| NodeError::Poisoned)?;
        let change = self.change_of(&drafts, &Subject::Edge(edge.clone()))?;
        drop(drafts);
        change.map_or(Ok(None), |change| decode_edge(&edge, &change))
    }

    /// Reads every edge of type `E` leading from an entity, ordered by the
    /// entity each leads to: those the node holds, as this command changed
    /// them so far.
    ///
    /// # Errors
    ///
    /// Returns an error if an edge's payload does not decode as `E`.
    pub fn edges_from<E: MykoEdge>(
        &self,
        from: &<E::From as MykoItem>::Id,
    ) -> Result<Vec<Arc<EdgeRow<E>>>, NodeError> {
        let from = EntityRef::new(<E::From as MykoItem>::TYPE_NAME, from.as_ref());
        let edge_to = |to: &EntityRef| EdgeRef {
            ty: E::TYPE,
            from: from.clone(),
            to: to.clone(),
        };
        let mut edges = self.node.read_entities(|store| {
            store
                .reached_from(&from, &E::TYPE)
                .filter_map(|to| {
                    let edge = edge_to(to);
                    let current = store.current(&Subject::Edge(edge.clone()))?;
                    Some((edge, current.change.clone()))
                })
                .collect::<BTreeMap<_, _>>()
        })?;
        for draft in self.entries.lock().map_err(|_| NodeError::Poisoned)?.iter() {
            if let Subject::Edge(edge) = &draft.subject
                && edge.ty == E::TYPE
                && edge.from == from
            {
                edges.insert(edge.clone(), draft.change.clone());
            }
        }
        edges
            .iter()
            .filter_map(|(edge, change)| decode_edge(edge, change).transpose())
            .collect()
    }

    /// Returns whether an edge named by its type and ends stands: as this
    /// command connected or disconnected it so far, or else as the node
    /// holds it.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's state or the command's entries are
    /// unavailable.
    #[doc(hidden)]
    pub fn connected_named(&self, edge: EdgeRef) -> Result<bool, NodeError> {
        let drafts = self.entries.lock().map_err(|_| NodeError::Poisoned)?;
        let change = self.change_of(&drafts, &Subject::Edge(edge))?;
        drop(drafts);
        Ok(matches!(change, Some(Change::Set { .. })))
    }

    /// Returns what decides a subject for this command: its own latest draft,
    /// or else the node's state.
    fn change_of(
        &self,
        drafts: &[EntryDraft],
        subject: &Subject,
    ) -> Result<Option<Change>, NodeError> {
        if let Some(change) = drafted(drafts, subject) {
            return Ok(Some(change.clone()));
        }
        self.node
            .read_entities(|store| store.current(subject).map(|current| current.change.clone()))
    }

    fn draft(&self, draft: EntryDraft) -> Result<(), NodeError> {
        self.entries
            .lock()
            .map_err(|_| NodeError::Poisoned)?
            .push(draft);
        Ok(())
    }

    /// Reads one entity by id: what this command wrote to it so far, or else
    /// what the node holds.
    ///
    /// # Errors
    ///
    /// Returns an error if the entity's value does not decode as `T`.
    pub fn entity<T: MykoItem>(&self, id: &T::Id) -> Result<Option<Arc<T>>, NodeError> {
        let subject = subject_of::<T>(id);
        let drafts = self.entries.lock().map_err(|_| NodeError::Poisoned)?;
        let change = self.change_of(&drafts, &subject)?;
        drop(drafts);
        change.map_or(Ok(None), |change| decode(&subject, &change))
    }

    // NOTE(ts): only this node writes its command log, in order, so the command's
    // own admission is the whole causal context and no history is consulted.
    pub(super) fn commit_to_node_log(self, result: Vec<u8>) -> Result<CommandSnapshot, NodeError> {
        let batch = ChangeBatch {
            id: BatchId::new(),
            command_id: self.command.request.id,
            service_id: self.command.request.service_id.clone(),
            scope_id: self.command.request.scope_id.clone(),
            causal_parents: vec![self.command.updated_at],
            changes: self
                .changes
                .lock()
                .map_err(|_| NodeError::Poisoned)?
                .clone(),
            entries: self
                .entries
                .lock()
                .map_err(|_| NodeError::Poisoned)?
                .clone(),
        };
        self.node.commit(self.command.request.id, batch, result)
    }
}

impl NodeHandle {
    /// Returns the log this node records in when a command declares no scope.
    #[doc(hidden)]
    #[must_use]
    pub fn command_log(&self) -> ScopeId {
        ScopeId::node_command_log(self.node_id())
    }

    /// Reads one entity this node holds by id.
    ///
    /// # Errors
    ///
    /// Returns an error if the entity's value does not decode as `T`.
    pub fn entity<T: MykoItem>(&self, id: &T::Id) -> Result<Option<Arc<T>>, NodeError> {
        let subject = subject_of::<T>(id);
        let change = self.read_entities(|store| {
            store
                .current(&subject)
                .map(|current| current.change.clone())
        })?;
        change.map_or(Ok(None), |change| decode(&subject, &change))
    }

    /// Returns the live rows of one entity type, keyed by entity id.
    ///
    /// Each change to the type is one batch of row changes; rows of entities
    /// that did not change are left alone.
    ///
    /// # Errors
    ///
    /// Returns an error when the node's state cannot be read.
    pub fn entities<T: MykoItem>(
        &self,
    ) -> Result<CellMap<Arc<str>, Arc<T>, CellImmutable>, NodeError> {
        let mut rows = None;
        self.backend
            .with_entities_mut(&mut |store| rows = Some(store.rows::<T>(&T::TYPE_NAME)))?;
        rows.ok_or(NodeError::Poisoned)
    }

    /// Reads the edge of type `E` this node holds between two entities.
    ///
    /// # Errors
    ///
    /// Returns an error if the edge's payload does not decode as `E`.
    pub fn edge<E: MykoEdge>(
        &self,
        from: &<E::From as MykoItem>::Id,
        to: &<E::To as MykoItem>::Id,
    ) -> Result<Option<Arc<EdgeRow<E>>>, NodeError> {
        let edge = EdgeRef::of::<E>(from, to);
        let subject = Subject::Edge(edge.clone());
        let change = self.read_entities(|store| {
            store
                .current(&subject)
                .map(|current| current.change.clone())
        })?;
        change.map_or(Ok(None), |change| decode_edge(&edge, &change))
    }

    /// Returns the live rows of one edge type, keyed by the ids of both ends.
    ///
    /// Each change to the type is one batch of row changes; rows of edges
    /// that did not change are left alone.
    ///
    /// # Errors
    ///
    /// Returns an error when the node's state cannot be read.
    pub fn edges<E: MykoEdge>(
        &self,
    ) -> Result<CellMap<EdgeRowKey, Arc<EdgeRow<E>>, CellImmutable>, NodeError> {
        let mut rows = None;
        self.backend
            .with_entities_mut(&mut |store| rows = Some(store.edge_rows::<E>()))?;
        rows.ok_or(NodeError::Poisoned)
    }

    /// Blocks until every row change this node made before the call has
    /// reached every view built from its rows.
    ///
    /// A row change is published by whichever thread is publishing when it
    /// is made, and then delivered by whichever thread is propagating, so a
    /// write can return before either. This waits for both, and does the
    /// propagation itself when no other thread is.
    ///
    /// It waits for nothing on a thread that is running a command of this
    /// node or a view's notification, because what it would wait for may be
    /// waiting for that thread. A caller must not hold a lock that a view's
    /// subscriber takes, for the same reason. Inside the caller's own
    /// `hyphae::batch` it waits for publication only: that batch's writes
    /// are delivered when it closes.
    pub fn settle(&self) {
        if self.command_dispatch.is_owned_by_current_thread() || hyphae::scheduler::delivering() {
            return;
        }
        self.backend.await_published_rows();
        // NOTE(ts): refused only inside the caller's own batch, which the
        // doc comment covers. A delivering thread returned above.
        let _: Result<(), hyphae::scheduler::SettleError> = hyphae::scheduler::settle();
    }

    /// Reads the entities and edges this node holds.
    ///
    /// # Errors
    ///
    /// Returns an error when the node's state cannot be read.
    pub fn read_entities<R>(&self, read: impl FnOnce(&EntityStore) -> R) -> Result<R, NodeError> {
        let mut read = Some(read);
        let mut result = None;
        self.backend.with_entities(&mut |store| {
            if let Some(read) = read.take() {
                result = Some(read(store));
            }
        })?;
        result.ok_or(NodeError::Poisoned)
    }

    /// Records entries copied from `source` and holds them.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be journaled.
    pub fn copy_entries(
        &self,
        source: NodeId,
        entries: Vec<Entry>,
    ) -> Result<Option<EventEnvelope>, NodeError> {
        self.backend.copy_entries(source, entries)
    }

    /// Returns what a node following `walk` lacks, given that its last batch
    /// from this node ended at `after`: every entry since then about what the
    /// walk reaches, and every entry about what it has come to reach.
    ///
    /// Pass the batch's `through` as the next `after` once the batch is held.
    ///
    /// # Errors
    ///
    /// Returns an error when the cursor is past the end of this node's
    /// journal or the journal cannot be read.
    pub fn export_walk(
        &self,
        walk: &Walk,
        after: Option<LogPosition>,
    ) -> Result<WalkBatch, NodeError> {
        self.backend.export_walk(walk, after)
    }

    /// Returns what [`Self::export_walk`] would for a caller whose access is
    /// decided by `access`, read from the same state as the batch.
    ///
    /// # Errors
    ///
    /// Returns an error when the cursor is past the end of this node's
    /// journal or the journal cannot be read.
    pub fn export_walk_for(
        &self,
        walk: &Walk,
        after: Option<LogPosition>,
        access: &dyn Fn(&EntityStore) -> WalkAccess,
    ) -> Result<WalkBatch, NodeError> {
        self.backend.export_walk_for(walk, after, access)
    }

    /// Returns a signal that fires after this node's journal grows. One wake
    /// may stand for many records.
    ///
    /// # Errors
    ///
    /// Returns an error when the node's state cannot be reached.
    pub fn journal_wakes(&self) -> Result<flume::Receiver<()>, NodeError> {
        self.backend.journal_wakes()
    }

    /// Holds the entries of a batch another node exported for a walk, as one
    /// record. Returns the record, or `None` when every entry was already
    /// held.
    ///
    /// # Errors
    ///
    /// Returns an error when the batch is malformed or cannot be journaled.
    pub fn ingest_walk_batch(&self, batch: WalkBatch) -> Result<Option<EventEnvelope>, NodeError> {
        let source = batch.source;
        self.backend.copy_entries(source, batch.into_entries()?)
    }

    /// Stops tracking a walk no node follows any more.
    ///
    /// # Errors
    ///
    /// Returns an error when the node's state cannot be read.
    pub fn forget_walk(&self, walk: &Walk) -> Result<(), NodeError> {
        self.backend
            .with_entities_mut(&mut |store| store.forget_walk(walk))
    }

    /// Sets what says whom this node acts for. Each command that commits from
    /// then on records, for its whole group, what it says at the commit.
    /// Without it every command is made for nobody.
    ///
    /// # Errors
    ///
    /// Returns an error when the node's state cannot be written.
    pub fn act_for(&self, acting: Arc<dyn crate::ActingFor>) -> Result<(), NodeError> {
        self.backend.act_for(acting)
    }

    /// Returns every entry this node holds about a subject, values included.
    ///
    /// # Errors
    ///
    /// Returns an error when the journal cannot be read.
    pub fn held_entries(&self, subject: &Subject) -> Result<Vec<HeldEntry>, NodeError> {
        self.backend.held_entries(subject)
    }

    /// Admits, runs and commits a command of this node's own, in its command
    /// log, as one step.
    ///
    /// The cost does not depend on how much history the node holds: nothing
    /// else writes this log, so admission consults no policy and no history.
    ///
    /// # Errors
    ///
    /// Returns an error when the request is not this node's own command in
    /// its own log, or when admission or commit fails.
    #[doc(hidden)]
    pub fn run_node_command<C, F>(
        &self,
        request: CommandRequest,
        handle: F,
    ) -> Result<CommandDispatchResult, NodeError>
    where
        C: MykoCommand,
        F: FnOnce(&mut DeclaredCommandContext<C>) -> Result<C::Output, CommandHandlerError>,
    {
        let owner = PrincipalId::for_node(self.node_id());
        if request.scope_id != self.command_log()
            || request.principal_id != owner
            || request.authority != AuthorityPresentation::direct_node(owner)
        {
            return Err(NodeError::AuthorizationDenied(
                "only the node itself runs a command in its command log unchecked".to_owned(),
            ));
        }
        let body = decode_declared_body::<C>(&request)?;
        let _dispatch = self.command_dispatch.lock();
        let command = match self.backend.admit(request)? {
            CommandAdmission::Execute(command) => command,
            CommandAdmission::Resume(command) => {
                let disposition = CommandDispatchDisposition::for_resumed_state(&command.state);
                return Ok(CommandDispatchResult {
                    command,
                    disposition,
                });
            }
        };
        let mut context = DeclaredCommandContext {
            inner: CommandContext::executing(
                self.clone(),
                command,
                CommandAuthorization::NodeOwner,
            ),
            body,
        };
        let (command, disposition) = match handle(&mut context) {
            Ok(output) => (
                context.commit(&output)?,
                CommandDispatchDisposition::Committed,
            ),
            Err(CommandHandlerError::Reject(reason)) => (
                context.reject(format!("declared command handler failed: {reason}"))?,
                CommandDispatchDisposition::Rejected,
            ),
            Err(CommandHandlerError::Retry(reason)) => {
                (context.retry(reason)?, CommandDispatchDisposition::Retrying)
            }
        };
        Ok(CommandDispatchResult {
            command,
            disposition,
        })
    }
}
