//! Reading a walk's entries out of the journal, and holding a batch of them.

use super::*;
use crate::{
    entity_store::{EntryHeader, TailEntry},
    entry::{Entry, EntryId, Subject},
    walk::{Walk, WalkAccess, WalkBatch},
};

/// Names every entry `events` made this node hold, in journal order.
fn tail_entries(local_node: NodeId, events: &[EventEnvelope]) -> Vec<TailEntry<'_>> {
    let mut tail = Vec::new();
    for envelope in events {
        match &envelope.event {
            // NOTE(ts): mirrors `apply_entries`: drafts become entries only on
            // their writer.
            NodeEvent::CommandCommitted { batch, .. } if envelope.origin.node_id == local_node => {
                tail.extend(
                    (0_u32..)
                        .zip(&batch.entries)
                        .map(|(index, draft)| TailEntry {
                            position: envelope.position,
                            id: EntryId {
                                node: envelope.origin.node_id,
                                sequence: envelope.origin.sequence,
                                index,
                            },
                            subject: &draft.subject,
                        }),
                );
            }
            NodeEvent::EntriesCopied { entries, .. } => {
                tail.extend(entries.iter().map(|entry| TailEntry {
                    position: envelope.position,
                    id: entry.id,
                    subject: &entry.subject,
                }));
            }
            NodeEvent::CommandCommitted { .. }
            | NodeEvent::CommandLifecycle(_)
            | NodeEvent::FrameworkControl(_) => {}
        }
    }
    tail
}

impl InMemoryBackend {
    /// Returns what a node following `walk` lacks, given that its last batch
    /// from this node ended at `after`.
    ///
    /// The batch holds every entry journaled after the cursor about a member
    /// of the walk, and every entry about a member the walk has come to reach
    /// since the cursor. Values are the buffers this node holds, not copies.
    ///
    /// With a cursor, the work is the journal's events after it, whatever
    /// they are about, plus the entities reached through edges set since it,
    /// plus the entries sent. It does not grow with the history or the number
    /// of members already sent, except in the first export after a followed
    /// edge inside the walk is removed, which walks the members once. With no
    /// cursor it is the walk's members and every entry held about them.
    ///
    /// # Errors
    ///
    /// Returns an error when the cursor is past the end of this journal, or
    /// when the journal no longer holds an entry the store has a header for.
    pub fn export_walk(
        &self,
        walk: &Walk,
        after: Option<LogPosition>,
    ) -> Result<WalkBatch, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let batch = Self::export_walk_locked(self.node_id, &mut state, walk, after);
        drop(state);
        batch
    }

    /// Returns what [`Self::export_walk`] would, shaped by a decision read
    /// from the same state.
    ///
    /// Denied, the batch is empty and still ends at the journal's end, which
    /// is what a walk whose start does not exist returns. Withdrawn, it holds
    /// only the entries about the notice journaled after the cursor. A walk
    /// that is never served is never tracked.
    ///
    /// # Errors
    ///
    /// Returns an error when the cursor is past the end of this journal or
    /// the journal no longer holds an entry the store has a header for.
    pub fn export_walk_for(
        &self,
        walk: &Walk,
        after: Option<LogPosition>,
        access: &dyn Fn(&EntityStore) -> WalkAccess,
    ) -> Result<WalkBatch, NodeError> {
        let mut state = self.state.lock().map_err(|_| NodeError::Poisoned)?;
        let through = state.events.last().map(|event| event.position);
        if let Some(requested) = after.filter(|after| Some(*after) > through) {
            return Err(NodeError::HistoryCutUnavailable {
                requested,
                available: through,
            });
        }
        let batch = match access(&state.entities) {
            WalkAccess::Denied => Ok(WalkBatch {
                source: self.node_id,
                through,
                groups: Vec::new(),
            }),
            WalkAccess::Granted { since } => Self::export_walk_locked(
                self.node_id,
                &mut state,
                walk,
                after.filter(|after| *after >= since),
            ),
            WalkAccess::Withdrawn { notice } => {
                let plan = state
                    .entities
                    .history(&notice)
                    .iter()
                    .filter(|header| after.is_none_or(|after| header.position > after))
                    .map(|header| (notice.clone(), *header))
                    .collect();
                Self::batch_of(self.node_id, &state, through, plan)
            }
        };
        drop(state);
        batch
    }

    fn export_walk_locked(
        node_id: NodeId,
        state: &mut MemoryState,
        walk: &Walk,
        after: Option<LogPosition>,
    ) -> Result<WalkBatch, NodeError> {
        let through = state.events.last().map(|event| event.position);
        let tail_events = match after {
            None => &[],
            Some(after) if Some(after) > through => {
                return Err(NodeError::HistoryCutUnavailable {
                    requested: after,
                    available: through,
                });
            }
            Some(after) => {
                let held = state
                    .events
                    .partition_point(|event| event.position <= after);
                state.events.get(held..).unwrap_or_default()
            }
        };
        let tail = tail_entries(node_id, tail_events);
        let plan = state.entities.plan_walk(walk, after, &tail);
        Self::batch_of(node_id, state, through, plan)
    }

    /// Reads the planned entries out of the journal, in journal order, each
    /// with the others of its commit.
    fn batch_of(
        node_id: NodeId,
        state: &MemoryState,
        through: Option<LogPosition>,
        mut plan: Vec<(Subject, EntryHeader)>,
    ) -> Result<WalkBatch, NodeError> {
        plan.sort_unstable_by_key(|(_, header)| (header.position, header.slot));

        let mut groups: Vec<Vec<Entry>> = Vec::new();
        let mut group_of = HashMap::new();
        for (subject, header) in &plan {
            let entry = Self::journaled_entry(state, subject, header).ok_or_else(|| {
                NodeError::CorruptHistory(format!(
                    "journal position {} does not hold entry {:?}",
                    header.position.get(),
                    header.id
                ))
            })?;
            let group = *group_of.entry(entry.group).or_insert(groups.len());
            match groups.get_mut(group) {
                Some(group) => group.push(entry),
                None => groups.push(vec![entry]),
            }
        }
        Ok(WalkBatch {
            source: node_id,
            through,
            groups,
        })
    }

    /// Holds the entries of a batch another node exported for a walk, as one
    /// record, so each group's entries take effect together.
    ///
    /// Returns the journaled record, or `None` when every entry was already
    /// held. Holding a batch twice, or batches in any order, changes nothing.
    ///
    /// # Errors
    ///
    /// Returns an error when the batch is malformed or cannot be journaled.
    pub fn ingest_walk_batch(&self, batch: WalkBatch) -> Result<Option<EventEnvelope>, NodeError> {
        let source = batch.source;
        self.copy_entries(source, batch.into_entries()?)
    }
}
