use super::*;

mod walk_export;

/// Reference backend used by embedded nodes and tests.
pub struct InMemoryBackend {
    node_id: NodeId,
    state: Arc<Mutex<MemoryState>>,
    /// Signalled, with `state` held, each time a row update has been published.
    rows_published: Arc<std::sync::Condvar>,
    journal: Option<Arc<dyn EventJournal>>,
}

#[derive(Default)]
pub(super) struct MemoryState {
    next_position: LogPosition,
    // Retained acceptance prevents re-execution even before its causal history is ready.
    commands: HashMap<CommandId, CommandSnapshot>,
    // Validate conflicts across all retained events, never use this to grant access.
    retained_scope_topology: ScopeTopology,
    scope_ids: BTreeMap<String, ScopeId>,
    pub(super) events: Vec<EventEnvelope>,
    service_scope_positions: HashMap<(ServiceId, ScopeId), LogPosition>,
    origin_indexes: HashMap<EventId, usize>,
    causal_index: crate::causal::CausalIndex,
    pub(super) entities: EntityStore,
    acting: Option<Arc<dyn crate::ActingFor>>,
    row_updates: RowPublication,
    pub(super) subscribers: Vec<flume::Sender<EventEnvelope>>,
    wakes: Vec<flume::Sender<()>>,
}

impl MemoryState {
    fn made_for(&self) -> crate::entry::MadeFor {
        self.acting
            .as_ref()
            .map_or(crate::entry::MadeFor::Nobody, |acting| {
                acting.made_for(&self.entities)
            })
    }
}

/// Row changes waiting to reach the applications watching them.
///
/// Updates are queued in journal order while the state is held and published
/// after it is released, by one caller at a time, so rows change in the order
/// the journal did and a subscriber may read this backend.
#[derive(Default)]
struct RowPublication {
    pending: VecDeque<RowUpdates>,
    publisher: RowPublisher,
    /// How many updates were ever queued, and how many of those are no
    /// longer being published.
    queued: u64,
    published: u64,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum RowPublisher {
    #[default]
    Idle,
    Publishing {
        by: std::thread::ThreadId,
    },
}

/// Counts one update as published when its subscribers have returned, or
/// have panicked, and wakes whoever waits for it.
struct PublishedUpdate<'a>(&'a InMemoryBackend);

impl Drop for PublishedUpdate<'_> {
    fn drop(&mut self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.row_updates.published = state.row_updates.published.saturating_add(1);
        drop(state);
        self.0.rows_published.notify_all();
    }
}

/// Returns the publisher's turn if a subscriber panics while it publishes.
struct PublishingTurn<'a>(&'a Mutex<MemoryState>);

impl Drop for PublishingTurn<'_> {
    fn drop(&mut self) {
        // NOTE(ts): a turn that ends normally was already handed back under the
        // lock that found the queue empty; another caller may hold it by now.
        if !std::thread::panicking() {
            return;
        }
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.row_updates.publisher = RowPublisher::Idle;
    }
}

impl InMemoryBackend {
    /// Publishes queued row updates in order, unless another caller already is.
    ///
    /// A caller that finds a publisher at work leaves its updates to it, which
    /// also covers a subscriber that writes from inside its own notification.
    fn publish_rows(&self) {
        {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if state.row_updates.pending.is_empty()
                || state.row_updates.publisher != RowPublisher::Idle
            {
                return;
            }
            state.row_updates.publisher = RowPublisher::Publishing {
                by: std::thread::current().id(),
            };
        }
        let _turn = PublishingTurn(&self.state);
        loop {
            let updates = {
                let Ok(mut state) = self.state.lock() else {
                    return;
                };
                let Some(updates) = state.row_updates.pending.pop_front() else {
                    state.row_updates.publisher = RowPublisher::Idle;
                    return;
                };
                updates
            };
            let _published = PublishedUpdate(self);
            updates.publish();
        }
    }

    /// Blocks until every row update queued before the call has been
    /// published, whichever thread publishes it.
    ///
    /// Returns at once on the thread that is publishing: it is inside one of
    /// its own notifications, and the rest of the queue is behind that.
    fn await_published_rows(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let through = state.row_updates.queued;
        let here = std::thread::current().id();
        while state.row_updates.published < through
            && state.row_updates.publisher != (RowPublisher::Publishing { by: here })
        {
            let Ok(woken) = self.rows_published.wait(state) else {
                return;
            };
            state = woken;
        }
    }

    /// Creates an empty backend with a stable node identity.
    #[must_use]
    pub fn new(node_id: NodeId) -> Self {
        Self {
            node_id,
            state: Arc::new(Mutex::new(MemoryState {
                next_position: LogPosition::FIRST,
                ..MemoryState::default()
            })),
            rows_published: Arc::new(std::sync::Condvar::new()),
            journal: None,
        }
    }

    /// Reconstructs the reference backend from a durable immutable journal.
    ///
    /// # Errors
    ///
    /// Returns an error if history is corrupt, out of order, or cannot be read.
    pub fn from_journal(journal: Arc<dyn EventJournal>) -> Result<Self, NodeError> {
        let started = std::time::Instant::now();
        let node_id = journal.node_id()?;
        let mut state = MemoryState {
            next_position: LogPosition::FIRST,
            ..MemoryState::default()
        };
        let replay_started = std::time::Instant::now();
        let replay = journal.replay()?;
        tracing::debug!(
            node_id = %node_id,
            events = replay.len(),
            elapsed_ms = replay_started.elapsed().as_millis(),
            "durable history loaded"
        );
        for envelope in replay {
            if envelope.position != state.next_position {
                return Err(NodeError::CorruptHistory(format!(
                    "expected position {}, found {}",
                    state.next_position.get(),
                    envelope.position.get()
                )));
            }
            if state
                .origin_indexes
                .insert(envelope.origin, state.events.len())
                .is_some()
            {
                return Err(NodeError::CorruptHistory(format!(
                    "duplicate event origin {:?}",
                    envelope.origin
                )));
            }
            Self::validate_event(&state, &envelope.event)?;
            let causal_append = state.causal_index.prepare(&envelope)?;
            state
                .retained_scope_topology
                .observe_event(&envelope.event)?;
            Self::observe_scope_ids(&mut state, &envelope.event);
            Self::apply_event(&mut state, node_id, &envelope);
            Self::observe_service_scope_position(&mut state, node_id, &envelope);
            state.next_position = state.next_position.next()?;
            state.causal_index.apply(causal_append);
            state.events.push(envelope);
        }
        let backend = Self {
            node_id,
            state: Arc::new(Mutex::new(state)),
            rows_published: Arc::new(std::sync::Condvar::new()),
            journal: Some(journal),
        };
        backend.requeue_abandoned_local_claims()?;
        tracing::debug!(
            node_id = %node_id,
            elapsed_ms = started.elapsed().as_millis(),
            "durable in-memory projection restored"
        );
        Ok(backend)
    }

    fn requeue_abandoned_local_claims(&self) -> Result<(), NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let mut abandoned = state
            .commands
            .values()
            .filter(|snapshot| {
                matches!(snapshot.state, CommandState::Executing)
                    && snapshot.updated_at.node_id == self.node_id
            })
            .map(|snapshot| (snapshot.updated_at.sequence, snapshot.request.clone()))
            .collect::<Vec<_>>();
        abandoned.sort_by_key(|(position, _)| *position);
        for (_, request) in abandoned {
            let position = state.next_position;
            let snapshot = CommandSnapshot {
                request,
                state: CommandState::Submitted,
                result: None,
                updated_at: EventId::new(self.node_id, position),
            };
            self.append_locked(&mut state, NodeEvent::CommandLifecycle(snapshot))?;
        }
        drop(state);
        Ok(())
    }

    fn append_locked(
        &self,
        state: &mut MemoryState,
        event: NodeEvent,
    ) -> Result<EventEnvelope, NodeError> {
        let position = state.next_position;
        let next_position = position.next()?;
        Self::validate_event(state, &event)?;
        let envelope = EventEnvelope {
            position,
            origin: EventId::new(self.node_id, position),
            recorded_at: Utc::now(),
            event,
        };
        let causal_append = state.causal_index.prepare(&envelope)?;
        if let Some(journal) = &self.journal {
            journal.append(&envelope)?;
        }
        state
            .retained_scope_topology
            .observe_event(&envelope.event)?;
        Self::observe_scope_ids(state, &envelope.event);
        Self::apply_event(state, self.node_id, &envelope);
        Self::observe_service_scope_position(state, self.node_id, &envelope);
        state.next_position = next_position;
        state
            .origin_indexes
            .insert(envelope.origin, state.events.len());
        state.causal_index.apply(causal_append);
        state.events.push(envelope.clone());
        Ok(envelope)
    }

    fn observe_service_scope_position(
        state: &mut MemoryState,
        local_node: NodeId,
        envelope: &EventEnvelope,
    ) {
        if envelope.origin.node_id != local_node {
            return;
        }
        let NodeEvent::CommandCommitted { command, .. } = &envelope.event else {
            return;
        };
        state.service_scope_positions.insert(
            (
                command.request.service_id.clone(),
                command.request.scope_id.clone(),
            ),
            envelope.position,
        );
    }

    fn observe_scope_ids(state: &mut MemoryState, event: &NodeEvent) {
        for scope_id in event.affected_scope_ids() {
            state
                .scope_ids
                .insert(scope_id.as_str().to_owned(), scope_id);
        }
    }

    fn validate_prepared_effect(
        command_id: CommandId,
        request: &CommandRequest,
        effect: &PreparedCommandEffect,
    ) -> Result<(), NodeError> {
        effect.validate_digest()?;
        let batch = effect.batch();
        if batch.command_id != command_id
            || batch.service_id != request.service_id
            || batch.scope_id != request.scope_id
        {
            return Err(NodeError::BatchMismatch(command_id));
        }
        validate_change_batch(batch)
    }

    fn retained_prepared_effect(
        state: &MemoryState,
        command_id: CommandId,
    ) -> Option<&PreparedCommandEffect> {
        state.events.iter().rev().find_map(|event| {
            let NodeEvent::CommandLifecycle(command) = &event.event else {
                return None;
            };
            if command.request.id != command_id {
                return None;
            }
            match &command.state {
                CommandState::AuthorizationPrepared { effect } => Some(effect.as_ref()),
                _ => None,
            }
        })
    }

    fn validate_command_batch(
        command_id: CommandId,
        request: &CommandRequest,
        batch: &ChangeBatch,
    ) -> Result<(), NodeError> {
        if batch.command_id != command_id
            || batch.service_id != request.service_id
            || batch.scope_id != request.scope_id
        {
            return Err(NodeError::BatchMismatch(command_id));
        }
        validate_change_batch(batch)
    }

    fn validate_pending_effect(
        state: &MemoryState,
        command_id: CommandId,
        request: &CommandRequest,
        batch: &ChangeBatch,
        result: &[u8],
    ) -> Result<(), NodeError> {
        Self::validate_command_batch(command_id, request, batch)?;
        if let Some(prepared) = Self::retained_prepared_effect(state, command_id)
            && (prepared.batch() != batch || prepared.result() != result)
        {
            return Err(NodeError::CommandConflict(command_id));
        }
        Ok(())
    }

    fn append_prepared_locked(
        &self,
        state: &mut MemoryState,
        request: CommandRequest,
        effect: PreparedCommandEffect,
    ) -> Result<CommandSnapshot, NodeError> {
        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request,
            state: CommandState::AuthorizationPrepared {
                effect: Box::new(effect),
            },
            result: None,
            updated_at: origin,
        };
        let envelope = self.append_locked(state, NodeEvent::CommandLifecycle(snapshot.clone()))?;
        Self::broadcast_locked(state, &envelope);
        Ok(snapshot)
    }

    fn append_committed_effect_locked(
        &self,
        state: &mut MemoryState,
        request: CommandRequest,
        effect: PreparedCommandEffect,
    ) -> Result<CommandSnapshot, NodeError> {
        let (batch, result) = effect.into_batch_result();
        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request,
            state: CommandState::CommittedLocally {
                batch_id: batch.id,
                position: origin,
            },
            result: Some(result),
            updated_at: origin,
        };
        let envelope = self.append_locked(
            state,
            NodeEvent::CommandCommitted {
                command: snapshot.clone(),
                batch,
                made_for: state.made_for(),
            },
        )?;
        Self::broadcast_locked(state, &envelope);
        Ok(snapshot)
    }

    fn validate_event(state: &MemoryState, event: &NodeEvent) -> Result<(), NodeError> {
        let mut scope_topology = state.retained_scope_topology.clone();
        scope_topology.observe_event(event)?;
        match event {
            NodeEvent::CommandLifecycle(snapshot) => {
                if let Some(existing) = state.commands.get(&snapshot.request.id)
                    && existing.request != snapshot.request
                {
                    return Err(NodeError::CommandConflict(snapshot.request.id));
                }
                if let CommandState::AuthorizationPrepared { effect } = &snapshot.state {
                    Self::validate_prepared_effect(snapshot.request.id, &snapshot.request, effect)?;
                } else if let CommandState::AuthorizationPending { batch, result, .. } =
                    &snapshot.state
                {
                    Self::validate_pending_effect(
                        state,
                        snapshot.request.id,
                        &snapshot.request,
                        batch,
                        result,
                    )?;
                }
            }
            NodeEvent::CommandCommitted { command, batch, .. } => {
                if batch.command_id != command.request.id
                    || batch.service_id != command.request.service_id
                    || batch.scope_id != command.request.scope_id
                {
                    return Err(NodeError::BatchMismatch(command.request.id));
                }
                validate_change_batch(batch)?;
                if let Some(existing) = state.commands.get(&command.request.id)
                    && existing.request != command.request
                {
                    return Err(NodeError::CommandConflict(command.request.id));
                }
            }
            NodeEvent::FrameworkControl(FrameworkControlEvent::ControlVote(signed)) => {
                signed.verify_signature()?;
            }
            NodeEvent::FrameworkControl(FrameworkControlEvent::ControlProposal(signed)) => {
                signed.verify_signature()?;
            }
            NodeEvent::FrameworkControl(FrameworkControlEvent::RetainedHistoryStatement(_))
            | NodeEvent::EntriesCopied { .. } => {}
        }
        Ok(())
    }

    fn apply_event(state: &mut MemoryState, local_node: NodeId, envelope: &EventEnvelope) {
        Self::apply_entries(state, local_node, envelope);
        let Some(snapshot) = command_from_event(&envelope.event) else {
            return;
        };
        if state
            .commands
            .get(&snapshot.request.id)
            .is_none_or(|existing| command_snapshot_supersedes(existing, snapshot))
        {
            state.commands.insert(snapshot.request.id, snapshot.clone());
        }
    }

    fn apply_entries(state: &mut MemoryState, local_node: NodeId, envelope: &EventEnvelope) {
        // NOTE(ts): a draft's height is the writer's, so only the writer turns
        // drafts into entries. Every other node receives the finished entries.
        if envelope.origin.node_id != local_node {
            return;
        }
        let updates = match &envelope.event {
            NodeEvent::CommandCommitted {
                batch, made_for, ..
            } if !batch.entries.is_empty() => {
                state
                    .entities
                    .write(envelope.origin, made_for, &batch.entries)
            }
            NodeEvent::EntriesCopied { entries, .. } => {
                state.entities.apply(envelope.position, entries)
            }
            NodeEvent::CommandCommitted { .. }
            | NodeEvent::CommandLifecycle(_)
            | NodeEvent::FrameworkControl(_) => return,
        };
        if !updates.is_empty() {
            state.row_updates.pending.push_back(updates);
            state.row_updates.queued = state.row_updates.queued.saturating_add(1);
        }
    }

    fn broadcast_locked(state: &mut MemoryState, envelope: &EventEnvelope) {
        // NOTE(ts): never wait here. A subscriber may need this state to handle
        // the event it already has, so a full queue is closed instead, and its
        // subscriber reads on from the journal.
        state
            .subscribers
            .retain(|subscriber| subscriber.try_send(envelope.clone()).is_ok());
        state.wakes.retain(|wake| {
            !matches!(
                wake.try_send(()),
                Err(flume::TrySendError::Disconnected(()))
            )
        });
    }

    fn visible_command(
        state: &MemoryState,
        command_id: CommandId,
    ) -> Result<Option<CommandSnapshot>, NodeError> {
        let origins = state.causal_index.ordered_origins(None);
        let history = origins
            .iter()
            .map(|origin| {
                state
                    .origin_indexes
                    .get(origin)
                    .and_then(|index| state.events.get(*index))
                    .ok_or_else(|| {
                        NodeError::CorruptHistory(
                            "causal index references absent history".to_owned(),
                        )
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(materialize_command_snapshot(history, command_id))
    }

    fn resume_visible_command(
        state: &MemoryState,
        command_id: CommandId,
    ) -> Result<CommandSnapshot, NodeError> {
        let visible = Self::visible_command(state, command_id)?
            .ok_or(NodeError::CommandHistoryIncomplete(command_id))?;
        if state
            .commands
            .get(&command_id)
            .is_some_and(|accepted| accepted.state.is_committed())
            && !visible.state.is_committed()
        {
            return Err(NodeError::CommandHistoryIncomplete(command_id));
        }
        Ok(visible)
    }

    fn require_command_history(
        state: &MemoryState,
        request: &CommandRequest,
    ) -> Result<(), NodeError> {
        if state.causal_index.is_complete() {
            return Ok(());
        }
        let origins = state.causal_index.ordered_origins(None);
        if origins.len() == state.events.len() {
            return Ok(());
        }
        let ready = origins
            .iter()
            .map(|origin| {
                state
                    .origin_indexes
                    .get(origin)
                    .and_then(|index| state.events.get(*index))
                    .cloned()
                    .ok_or_else(|| {
                        NodeError::CorruptHistory(
                            "causal index references absent history".to_owned(),
                        )
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        SelectedHistorySnapshot::from_history(
            state.events.last().map(|event| event.position),
            ready,
            &state.events,
        )?
        .require_command_history(request)
    }

    /// Records entries copied from `source` and holds them.
    ///
    /// Entries this node already holds are left out, so repeating a delivery
    /// records nothing. Returns the journaled record, or `None` when every
    /// entry was already held.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be journaled.
    pub fn copy_entries(
        &self,
        source: NodeId,
        entries: Vec<crate::entry::Entry>,
    ) -> Result<Option<EventEnvelope>, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let mut offered = HashSet::new();
        let entries = entries
            .into_iter()
            .filter(|entry| !state.entities.holds(&entry.id) && offered.insert(entry.id))
            .collect::<Vec<_>>();
        if entries.is_empty() {
            return Ok(None);
        }
        let envelope =
            self.append_locked(&mut state, NodeEvent::EntriesCopied { source, entries })?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        self.publish_rows();
        Ok(Some(envelope))
    }

    /// Reads the entities and edges this node holds.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend state is poisoned.
    pub fn read_entities<R>(&self, read: impl FnOnce(&EntityStore) -> R) -> Result<R, NodeError> {
        let state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        Ok(read(&state.entities))
    }

    /// Returns every entry this node holds about a subject, each read whole
    /// from the journal at the position its header names.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend state is poisoned or the journal no
    /// longer holds an entry the store has a header for.
    pub fn held_entries(&self, subject: &Subject) -> Result<Vec<HeldEntry>, NodeError> {
        let state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        state
            .entities
            .history(subject)
            .iter()
            .map(|header| {
                Self::journaled_entry(&state, subject, header)
                    .map(|entry| HeldEntry {
                        position: header.position,
                        entry,
                    })
                    .ok_or_else(|| {
                        NodeError::CorruptHistory(format!(
                            "journal position {} does not hold entry {:?}",
                            header.position.get(),
                            header.id
                        ))
                    })
            })
            .collect()
    }

    fn journaled_entry(
        state: &MemoryState,
        subject: &Subject,
        header: &EntryHeader,
    ) -> Option<crate::entry::Entry> {
        let index = state
            .events
            .binary_search_by_key(&header.position, |event| event.position)
            .ok()?;
        let envelope = state.events.get(index)?;
        let slot = usize::try_from(header.slot).ok()?;
        match &envelope.event {
            NodeEvent::CommandCommitted {
                batch, made_for, ..
            } => {
                let draft = batch.entries.get(slot)?;
                (&draft.subject == subject).then(|| crate::entry::Entry {
                    id: header.id,
                    group: envelope.origin,
                    height: header.height,
                    made_for: made_for.clone(),
                    subject: draft.subject.clone(),
                    change: draft.change.clone(),
                })
            }
            NodeEvent::EntriesCopied { entries, .. } => entries
                .get(slot)
                .filter(|entry| entry.id == header.id)
                .cloned(),
            NodeEvent::CommandLifecycle(_) | NodeEvent::FrameworkControl(_) => None,
        }
    }

    /// Returns the live rows of one entity type, decoded as `T`.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend state is poisoned.
    pub fn entity_rows<T>(
        &self,
        ty: &TypeName,
    ) -> Result<hyphae::CellMap<Arc<str>, Arc<T>, hyphae::CellImmutable>, NodeError>
    where
        T: serde::de::DeserializeOwned + fmt::Debug + PartialEq + Send + Sync + 'static,
    {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        Ok(state.entities.rows(ty))
    }

    /// Returns the live rows of one edge type, keyed by the ids of both ends.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend state is poisoned.
    pub fn edge_rows<E: crate::MykoEdge>(
        &self,
    ) -> Result<
        hyphae::CellMap<crate::EdgeRowKey, Arc<crate::EdgeRow<E>>, hyphae::CellImmutable>,
        NodeError,
    > {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        Ok(state.entities.edge_rows::<E>())
    }

    pub(super) fn matches_cursor(event: &EventEnvelope, after: Option<LogPosition>) -> bool {
        after.is_none_or(|cursor| event.position > cursor)
    }
}

impl NodeBackend for InMemoryBackend {
    fn propose_control(
        &self,
        request: &crate::control_quorum::ControlProposalRequest<'_>,
        key: &ed25519_dalek::SigningKey,
    ) -> Result<crate::control_quorum::SignedControlProposal, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let journal = self
            .journal
            .as_ref()
            .ok_or(NodeError::DurableJournalRequired)?;
        if journal.replay()? != state.events {
            return Err(NodeError::DurableHistoryChanged);
        }
        let response = request.retained_response(&state.events, key)?;
        if state.events.iter().any(|event| matches!(
            &event.event,
            NodeEvent::FrameworkControl(FrameworkControlEvent::ControlProposal(existing)) if existing == &response
        )) {
            return Ok(response);
        }
        let envelope = self.append_locked(
            &mut state,
            NodeEvent::FrameworkControl(FrameworkControlEvent::ControlProposal(response.clone())),
        )?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(response)
    }

    fn vote_control(
        &self,
        request: &crate::control_quorum::ControlVoteRequest<'_>,
        key: &ed25519_dalek::SigningKey,
    ) -> Result<crate::control_quorum::SignedControlVote, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let journal = self
            .journal
            .as_ref()
            .ok_or(NodeError::DurableJournalRequired)?;
        if journal.replay()? != state.events {
            return Err(NodeError::DurableHistoryChanged);
        }
        let response = request.retained_response(&state.events, key)?;
        if state.events.iter().any(|event| matches!(
            &event.event,
            NodeEvent::FrameworkControl(FrameworkControlEvent::ControlVote(existing)) if existing == &response
        )) {
            return Ok(response);
        }
        let envelope = self.append_locked(
            &mut state,
            NodeEvent::FrameworkControl(FrameworkControlEvent::ControlVote(response.clone())),
        )?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(response)
    }

    fn node_id(&self) -> NodeId {
        self.node_id
    }

    fn storage_incarnation(&self) -> Result<Option<StorageIncarnationId>, NodeError> {
        self.journal
            .as_ref()
            .map(|journal| journal.storage_incarnation())
            .transpose()
    }

    fn record_retained_history_statement(
        &self,
        signed: SignedRetainedHistoryStatement,
        manifest: &SelectedHistoryManifest,
    ) -> Result<EventEnvelope, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let journal = self
            .journal
            .as_ref()
            .ok_or(NodeError::DurableJournalRequired)?;
        let statement = signed.statement();
        if statement.holder() != self.node_id
            || statement.storage_incarnation() != journal.storage_incarnation()?
            || statement.selection() != manifest.selection()
            || statement.commitment()
                != &manifest.commitment().map_err(|error| {
                    NodeError::InvalidRetainedHistoryStatement(error.to_string())
                })?
        {
            return Err(NodeError::InvalidRetainedHistoryStatement(
                "statement holder, storage incarnation, selection, or commitment does not match the local store and manifest"
                    .to_owned(),
            ));
        }
        journal.verify_retained_history(manifest.events())?;
        if let Some(existing) = state.events.iter().find(|event| {
            event.origin.node_id == self.node_id
                && matches!(
                    &event.event,
                    NodeEvent::FrameworkControl(
                        FrameworkControlEvent::RetainedHistoryStatement(existing)
                    ) if existing == &signed
                )
        }) {
            return Ok(existing.clone());
        }
        let envelope = self.append_locked(
            &mut state,
            NodeEvent::FrameworkControl(FrameworkControlEvent::RetainedHistoryStatement(signed)),
        )?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(envelope)
    }

    fn submit(&self, request: CommandRequest) -> Result<CommandSnapshot, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        if let Some(existing) = state.commands.get(&request.id) {
            if existing.request != request {
                return Err(NodeError::CommandConflict(request.id));
            }
            return Self::resume_visible_command(&state, request.id);
        }

        Self::require_command_history(&state, &request)?;

        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request,
            state: CommandState::Submitted,
            result: None,
            updated_at: origin,
        };
        let envelope =
            self.append_locked(&mut state, NodeEvent::CommandLifecycle(snapshot.clone()))?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(snapshot)
    }

    fn claim(&self, command_id: CommandId) -> Result<CommandAdmission, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let existing = state
            .commands
            .get(&command_id)
            .cloned()
            .ok_or(NodeError::UnknownCommand(command_id))?;
        if !matches!(
            existing.state,
            CommandState::Submitted | CommandState::Retrying { .. }
        ) {
            return Self::resume_visible_command(&state, command_id).map(CommandAdmission::Resume);
        }

        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request: existing.request,
            state: CommandState::Executing,
            result: None,
            updated_at: origin,
        };
        let envelope =
            self.append_locked(&mut state, NodeEvent::CommandLifecycle(snapshot.clone()))?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(CommandAdmission::Execute(snapshot))
    }

    fn admit(&self, request: CommandRequest) -> Result<CommandAdmission, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        if let Some(existing) = state.commands.get(&request.id) {
            if existing.request != request {
                return Err(NodeError::CommandConflict(request.id));
            }
            return Self::resume_visible_command(&state, request.id).map(CommandAdmission::Resume);
        }

        Self::require_command_history(&state, &request)?;

        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request,
            state: CommandState::Executing,
            result: None,
            updated_at: origin,
        };
        let envelope =
            self.append_locked(&mut state, NodeEvent::CommandLifecycle(snapshot.clone()))?;
        debug_assert_eq!(envelope.position, position);
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(CommandAdmission::Execute(snapshot))
    }

    fn commit(
        &self,
        command_id: CommandId,
        batch: ChangeBatch,
        result: Vec<u8>,
    ) -> Result<CommandSnapshot, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let existing = state
            .commands
            .get(&command_id)
            .cloned()
            .ok_or(NodeError::UnknownCommand(command_id))?;

        if existing.state.is_committed() {
            return Self::resume_visible_command(&state, command_id);
        }
        if !matches!(existing.state, CommandState::Executing) {
            return Err(NodeError::CommandNotExecuting(command_id));
        }
        if batch.command_id != command_id
            || batch.service_id != existing.request.service_id
            || batch.scope_id != existing.request.scope_id
        {
            return Err(NodeError::BatchMismatch(command_id));
        }
        validate_change_batch(&batch)?;

        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request: existing.request,
            state: CommandState::CommittedLocally {
                batch_id: batch.id,
                position: origin,
            },
            result: Some(result),
            updated_at: origin,
        };
        let made_for = state.made_for();
        let envelope = self.append_locked(
            &mut state,
            NodeEvent::CommandCommitted {
                command: snapshot.clone(),
                batch,
                made_for,
            },
        )?;
        debug_assert_eq!(envelope.position, position);
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        self.publish_rows();
        Ok(snapshot)
    }

    fn prepare_authorization(
        &self,
        command_id: CommandId,
        effect: PreparedCommandEffect,
    ) -> Result<CommandSnapshot, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let existing = state
            .commands
            .get(&command_id)
            .cloned()
            .ok_or(NodeError::UnknownCommand(command_id))?;
        if existing.state.is_committed() {
            let Some(retained) = Self::retained_prepared_effect(&state, command_id) else {
                return Err(NodeError::CommandNotExecuting(command_id));
            };
            if retained != &effect {
                return Err(NodeError::CommandConflict(command_id));
            }
            return Self::resume_visible_command(&state, command_id);
        }
        match existing.state {
            CommandState::Executing => {
                if effect.command_updated_at() != existing.updated_at {
                    return Err(NodeError::CommandConflict(command_id));
                }
                Self::validate_prepared_effect(command_id, &existing.request, &effect)?;
                let snapshot = self.append_prepared_locked(&mut state, existing.request, effect)?;
                drop(state);
                Ok(snapshot)
            }
            CommandState::AuthorizationPrepared { effect: retained } => {
                if *retained != effect {
                    return Err(NodeError::CommandConflict(command_id));
                }
                Self::resume_visible_command(&state, command_id)
            }
            CommandState::AuthorizationPending { .. } => {
                let Some(retained) = Self::retained_prepared_effect(&state, command_id) else {
                    return Err(NodeError::CommandNotExecuting(command_id));
                };
                if retained != &effect {
                    return Err(NodeError::CommandConflict(command_id));
                }
                Self::resume_visible_command(&state, command_id)
            }
            _ => Err(NodeError::CommandNotExecuting(command_id)),
        }
    }

    fn commit_prepared_authorization(
        &self,
        command_id: CommandId,
        effect_digest: &str,
    ) -> Result<CommandSnapshot, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let existing = state
            .commands
            .get(&command_id)
            .cloned()
            .ok_or(NodeError::UnknownCommand(command_id))?;
        if existing.state.is_committed() {
            let Some(retained) = Self::retained_prepared_effect(&state, command_id) else {
                return Err(NodeError::CommandNotExecuting(command_id));
            };
            if retained.effect_digest() != effect_digest {
                return Err(NodeError::CommandConflict(command_id));
            }
            return Self::resume_visible_command(&state, command_id);
        }
        let effect = match existing.state {
            CommandState::AuthorizationPrepared { effect } => effect,
            CommandState::AuthorizationPending { batch, result, .. } => {
                let retained = Self::retained_prepared_effect(&state, command_id)
                    .ok_or(NodeError::CommandNotExecuting(command_id))?;
                if retained.batch() != batch.as_ref() || retained.result() != result {
                    return Err(NodeError::CommandConflict(command_id));
                }
                Box::new(retained.clone())
            }
            _ => return Err(NodeError::CommandNotExecuting(command_id)),
        };
        if effect.effect_digest() != effect_digest {
            return Err(NodeError::CommandConflict(command_id));
        }
        Self::validate_prepared_effect(command_id, &existing.request, &effect)?;
        let snapshot =
            self.append_committed_effect_locked(&mut state, existing.request, *effect)?;
        drop(state);
        self.publish_rows();
        Ok(snapshot)
    }

    fn await_prepared_authorization(
        &self,
        command_id: CommandId,
        effect_digest: &str,
        challenge_id: ChallengeId,
    ) -> Result<CommandSnapshot, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let existing = state
            .commands
            .get(&command_id)
            .cloned()
            .ok_or(NodeError::UnknownCommand(command_id))?;
        let effect = match existing.state {
            CommandState::AuthorizationPrepared { effect } => effect,
            CommandState::AuthorizationPending {
                challenge_id: retained_challenge,
                batch,
                result,
                ..
            } => {
                let Some(prepared) = Self::retained_prepared_effect(&state, command_id) else {
                    return Err(NodeError::CommandNotExecuting(command_id));
                };
                if prepared.effect_digest() != effect_digest
                    || prepared.batch() != batch.as_ref()
                    || prepared.result() != result
                    || retained_challenge != challenge_id
                {
                    return Err(NodeError::CommandConflict(command_id));
                }
                return Self::resume_visible_command(&state, command_id);
            }
            _ => return Err(NodeError::CommandNotExecuting(command_id)),
        };
        if effect.effect_digest() != effect_digest {
            return Err(NodeError::CommandConflict(command_id));
        }
        Self::validate_prepared_effect(command_id, &existing.request, &effect)?;
        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request: existing.request,
            state: CommandState::AuthorizationPending {
                challenge_id,
                batch: Box::new(effect.batch().clone()),
                result: effect.result().to_vec(),
                approvals: Vec::new(),
            },
            result: None,
            updated_at: origin,
        };
        let envelope =
            self.append_locked(&mut state, NodeEvent::CommandLifecycle(snapshot.clone()))?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(snapshot)
    }

    fn reject(&self, command_id: CommandId, reason: String) -> Result<CommandSnapshot, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let existing = state
            .commands
            .get(&command_id)
            .cloned()
            .ok_or(NodeError::UnknownCommand(command_id))?;
        if !matches!(
            existing.state,
            CommandState::Executing
                | CommandState::AuthorizationPrepared { .. }
                | CommandState::AuthorizationPending { .. }
        ) {
            return Err(NodeError::CommandNotExecuting(command_id));
        }

        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request: existing.request,
            state: CommandState::Rejected { reason },
            result: None,
            updated_at: origin,
        };
        let envelope =
            self.append_locked(&mut state, NodeEvent::CommandLifecycle(snapshot.clone()))?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(snapshot)
    }

    fn retry(&self, command_id: CommandId, reason: String) -> Result<CommandSnapshot, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let existing = state
            .commands
            .get(&command_id)
            .cloned()
            .ok_or(NodeError::UnknownCommand(command_id))?;
        if !matches!(existing.state, CommandState::Executing) {
            return Err(NodeError::CommandNotExecuting(command_id));
        }

        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request: existing.request,
            state: CommandState::Retrying { reason },
            result: None,
            updated_at: origin,
        };
        let envelope =
            self.append_locked(&mut state, NodeEvent::CommandLifecycle(snapshot.clone()))?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(snapshot)
    }

    fn resume_authorization(
        &self,
        command_id: CommandId,
        challenge_id: &ChallengeId,
        approval_id: ApprovalId,
    ) -> Result<CommandSnapshot, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let existing = state
            .commands
            .get(&command_id)
            .cloned()
            .ok_or(NodeError::UnknownCommand(command_id))?;
        let CommandState::AuthorizationPending {
            challenge_id: expected,
            batch,
            result,
            mut approvals,
        } = existing.state
        else {
            return Err(NodeError::CommandNotExecuting(command_id));
        };
        if &expected != challenge_id {
            return Err(NodeError::CommandNotExecuting(command_id));
        }
        if !approvals.contains(&approval_id) {
            approvals.push(approval_id);
        }
        Self::validate_pending_effect(&state, command_id, &existing.request, &batch, &result)?;
        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request: existing.request,
            state: CommandState::CommittedLocally {
                batch_id: batch.id,
                position: origin,
            },
            result: Some(result),
            updated_at: origin,
        };
        let made_for = state.made_for();
        let envelope = self.append_locked(
            &mut state,
            NodeEvent::CommandCommitted {
                command: snapshot.clone(),
                batch: *batch,
                made_for,
            },
        )?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        self.publish_rows();
        Ok(snapshot)
    }

    fn advance_authorization(
        &self,
        command_id: CommandId,
        challenge_id: &ChallengeId,
        next_challenge_id: ChallengeId,
        approval_id: ApprovalId,
    ) -> Result<CommandSnapshot, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let existing = state
            .commands
            .get(&command_id)
            .cloned()
            .ok_or(NodeError::UnknownCommand(command_id))?;
        let CommandState::AuthorizationPending {
            challenge_id: expected,
            batch,
            result,
            mut approvals,
        } = existing.state
        else {
            return Err(NodeError::CommandNotExecuting(command_id));
        };
        if &expected != challenge_id {
            return Err(NodeError::CommandNotExecuting(command_id));
        }
        if !approvals.contains(&approval_id) {
            approvals.push(approval_id);
        }
        Self::validate_pending_effect(&state, command_id, &existing.request, &batch, &result)?;
        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request: existing.request,
            state: CommandState::AuthorizationPending {
                challenge_id: next_challenge_id,
                batch,
                result,
                approvals,
            },
            result: None,
            updated_at: origin,
        };
        let envelope =
            self.append_locked(&mut state, NodeEvent::CommandLifecycle(snapshot.clone()))?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(snapshot)
    }

    fn cancel(&self, command_id: CommandId, reason: String) -> Result<CommandSnapshot, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let existing = state
            .commands
            .get(&command_id)
            .cloned()
            .ok_or(NodeError::UnknownCommand(command_id))?;
        if existing.state.is_terminal_locally() {
            return Self::resume_visible_command(&state, command_id);
        }

        let position = state.next_position;
        let origin = EventId::new(self.node_id, position);
        let snapshot = CommandSnapshot {
            request: existing.request,
            state: CommandState::Cancelled { reason },
            result: None,
            updated_at: origin,
        };
        let envelope =
            self.append_locked(&mut state, NodeEvent::CommandLifecycle(snapshot.clone()))?;
        Self::broadcast_locked(&mut state, &envelope);
        drop(state);
        Ok(snapshot)
    }

    fn command(&self, command_id: CommandId) -> Result<Option<CommandSnapshot>, NodeError> {
        let state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        Self::visible_command(&state, command_id)
    }

    fn events_after(&self, after: Option<LogPosition>) -> Result<Vec<EventEnvelope>, NodeError> {
        let state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        Ok(state
            .events
            .iter()
            .filter(|event| Self::matches_cursor(event, after))
            .cloned()
            .collect())
    }

    fn causal_events_through(&self, through: LogPosition) -> Result<Vec<EventEnvelope>, NodeError> {
        let state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        state
            .causal_index
            .ordered_origins(Some(through))
            .into_iter()
            .map(|origin| {
                state
                    .origin_indexes
                    .get(&origin)
                    .and_then(|index| state.events.get(*index))
                    .cloned()
                    .ok_or_else(|| {
                        NodeError::CorruptHistory(
                            "causal index references absent history".to_owned(),
                        )
                    })
            })
            .collect()
    }

    fn events_page(
        &self,
        after: Option<LogPosition>,
        limit: NonZeroUsize,
    ) -> Result<Vec<EventEnvelope>, NodeError> {
        let state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        Ok(state
            .events
            .iter()
            .filter(|event| Self::matches_cursor(event, after))
            .take(limit.get())
            .cloned()
            .collect())
    }

    fn latest_position(&self) -> Result<Option<LogPosition>, NodeError> {
        let state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        Ok(state.events.last().map(|event| event.position))
    }

    fn scope_ids_page(
        &self,
        after: Option<&ScopeId>,
        limit: NonZeroUsize,
    ) -> Result<Vec<ScopeId>, NodeError> {
        let state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        Ok(state
            .scope_ids
            .iter()
            .filter(|(key, _)| after.is_none_or(|after| key.as_str() > after.as_str()))
            .take(limit.get())
            .map(|(_, scope_id)| scope_id.clone())
            .collect())
    }

    fn service_scope_position(
        &self,
        service_id: &ServiceId,
        scope_id: &ScopeId,
    ) -> Result<Option<LogPosition>, NodeError> {
        let state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        Ok(state
            .service_scope_positions
            .get(&(service_id.clone(), scope_id.clone()))
            .copied())
    }

    fn subscribe(&self, after: Option<LogPosition>) -> Result<EventSubscription, NodeError> {
        let state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        drop(state);
        Ok(EventSubscription {
            replay: Some(DurableReplay {
                state: Arc::clone(&self.state),
                after,
                buffered: VecDeque::new(),
            }),
            live: None,
        })
    }

    fn ingest(&self, event: EventEnvelope) -> Result<IngestStatus, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        if let Some(index) = state.origin_indexes.get(&event.origin) {
            let existing = state.events.get(*index).ok_or_else(|| {
                NodeError::CorruptHistory("event origin index exceeds retained history".to_owned())
            })?;
            if existing.recorded_at != event.recorded_at || existing.event != event.event {
                return Err(NodeError::EventConflict(event.origin));
            }
            return Ok(IngestStatus::Duplicate);
        }
        if matches!(event.event, NodeEvent::EntriesCopied { .. }) {
            return Err(NodeError::InvalidReplicationBatch(
                "a record of copied entries stays on the node that made it".to_owned(),
            ));
        }

        let local_position = state.next_position;
        let next_position = local_position.next()?;
        let imported = EventEnvelope {
            position: local_position,
            origin: event.origin,
            recorded_at: event.recorded_at,
            event: event.event,
        };
        Self::validate_event(&state, &imported.event)?;
        let causal_append = state.causal_index.prepare(&imported)?;
        if let Some(journal) = &self.journal {
            journal.append(&imported)?;
        }
        state
            .retained_scope_topology
            .observe_event(&imported.event)?;
        Self::observe_scope_ids(&mut state, &imported.event);
        Self::apply_event(&mut state, self.node_id, &imported);
        Self::observe_service_scope_position(&mut state, self.node_id, &imported);
        state.next_position = next_position;
        let index = state.events.len();
        state.origin_indexes.insert(imported.origin, index);
        state.causal_index.apply(causal_append);
        state.events.push(imported.clone());
        Self::broadcast_locked(&mut state, &imported);
        drop(state);
        self.publish_rows();
        Ok(IngestStatus::Applied {
            position: local_position,
        })
    }

    fn copy_entries(
        &self,
        source: NodeId,
        entries: Vec<crate::entry::Entry>,
    ) -> Result<Option<EventEnvelope>, NodeError> {
        Self::copy_entries(self, source, entries)
    }

    fn held_entries(&self, subject: &Subject) -> Result<Vec<HeldEntry>, NodeError> {
        Self::held_entries(self, subject)
    }

    fn with_entities(&self, read: &mut dyn FnMut(&EntityStore)) -> Result<(), NodeError> {
        self.read_entities(|store| read(store))
    }

    fn act_for(&self, acting: Arc<dyn crate::ActingFor>) -> Result<(), NodeError> {
        self.state.lock().map_err(|_| NodeError::Poisoned)?.acting = Some(acting);
        Ok(())
    }

    fn with_entities_mut(&self, open: &mut dyn FnMut(&mut EntityStore)) -> Result<(), NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        open(&mut state.entities);
        drop(state);
        Ok(())
    }

    fn await_published_rows(&self) {
        Self::await_published_rows(self);
    }

    fn export_walk(
        &self,
        walk: &crate::Walk,
        after: Option<LogPosition>,
    ) -> Result<crate::WalkBatch, NodeError> {
        Self::export_walk(self, walk, after)
    }

    fn export_walk_for(
        &self,
        walk: &crate::Walk,
        after: Option<LogPosition>,
        access: &dyn Fn(&EntityStore) -> crate::WalkAccess,
    ) -> Result<crate::WalkBatch, NodeError> {
        Self::export_walk_for(self, walk, after, access)
    }

    fn journal_wakes(&self) -> Result<flume::Receiver<()>, NodeError> {
        let (wake, wakes) = flume::bounded(1);
        self.state
            .lock()
            .map_err(|_| NodeError::Poisoned)?
            .wakes
            .push(wake);
        Ok(wakes)
    }
}
