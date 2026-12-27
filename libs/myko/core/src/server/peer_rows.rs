//! Rows that another node wrote, shown here.
//!
//! The node judges such a row and stores it. Then it comes to memory with the
//! origin `Peer`: readers here see it, and nothing that follows from it is done
//! a second time. The node that wrote it did that, and what it did arrives as
//! rows of its own.
//!
//! # What each place does with such a row
//!
//! This is the list of all places in `core`, `server` and `permissions` that
//! look at the origin of a change or act on a changed row. A new one belongs
//! here, with a test in `tests/peer_rows.rs`.
//!
//! These act, because they show or read:
//!
//! | Place | What it does |
//! |---|---|
//! | Row store and `#[indexed]` indexes | Hold the row. A set of rows is one change for each type, and all types change in one step. |
//! | Relation index (`belongs_to`) and graph index | Follow the row, also an edge whose end is not here. |
//! | Graph watches | Tell their watchers. |
//! | Search index | Follows the row. |
//! | Queries, views, reports | Follow the stores. |
//! | Clients and MCP reads | Get what the query, view or report gives. |
//! | Rights of a reader | Checked for each reader. A row that moves to another parent shows or hides what is under it. |
//! | Rights of a writer | Not checked again. A write whose check reads such a row waits until it is shown, and the other way round. |
//! | Rows not loaded | The row counts as here when it is shown, and as existing when it cannot be. |
//! | `entity_set_stats` | Counts it as a change of its type. |
//! | Partitions | A shared row opens or closes the partition it stands for, and moves the rows whose route reads it. No ensured row is made for that, and what belongs to a removed row stays until a start. But the rows that a partition opens with are checked as by a start, so those whose parent is absent are removed, and that is written. A service that an application starts in each partition starts too, and what it writes is its own. |
//! | Policy rows of `myko-permissions` stored as entities | Change the policy, as they do from a shared log. Nothing here asks who may write them, so the node has to. |
//! | A checked undo | Keeps such rows out while it compares and writes. It reads the history before that, and reads it again when such a row came meanwhile. |
//!
//! These do not act, because the writer did it or the node did:
//!
//! | Place | Why |
//! |---|---|
//! | Rewriters, validators, edge validation, unique edge pairs, a delete that a graph policy restricts | The node judged the row. |
//! | Persisters, the group of a command, checked revisions, own rows of a shared log | It is stored. |
//! | History, undo records and previews, the end of a transaction | They belong to the writer. |
//! | `ensure_for` | The writer made the row, and it arrives. A local write of the parent makes one that is not here, as one command with it. |
//! | `belongs_to` and `owns_many` cascades, edges of a removed end | The writer removed what it links. The children that stand here stay. |
//! | The list of an `owns_many` parent when a child goes | The writer changed it. |
//! | The same relations inside partitions | As above. |
//! | Sagas | They run at the writer. One with [`PEER_ROWS`] takes the row all the same. |
//! | The buffer for bursts | It is for what clients send. |
//! | The limits and counts of derived writes | Nothing is derived. |
//! | The crash copy of a partition | It holds rows of partitioned types, and those are not shown. |
//!
//! These act on the state and not on the change, so they do not know who wrote
//! a row. They can write:
//!
//! | Place | What to know |
//! |---|---|
//! | `RelationshipManager::establish_relations`, at each start | Removes every child whose parent is absent and creates every ensured row, for rows of other nodes too. |
//! | `ServerOwnershipManager`, at a start and when a `Server` row goes | Takes over `#[server_owned]` rows whose `Server` row is absent. |
//! | The peer registry | Connects to every `Server` row it finds. |
//! | The parting of a client | Removes its `Client` row and what belongs to it, rows of other nodes too. |
//!
//! So a type that crosses must not belong to a type that stays, and `Server`
//! and `Client` rows must stay.
//!
//! # Local writes of the same row
//!
//! A local write that the node has not built yet is newer than what the node
//! shows. The caller of [`PeerRows::show`] knows these rows and says so. Local
//! writes change memory and go to their store while they hold the row, and a
//! peer's row asks while it holds it, so there is no moment between the two. A
//! local write goes over a peer's row only when it was made after it. All of
//! them take their locks in the order that `StoreRegistry::hold_rows` gives.
//!
//! The rows of one set are held together, so a local write of another row can
//! wait for them too. A set of 1,000 rows holds it for about 0.4 ms and one of
//! 10,000 for about 5 ms (measured, release build).
//!
//! A persister is called while the row is held. It must not write to the same
//! server from there, and it must not wait for the thread that shows rows.
//!
//! # What a reader can rely on
//!
//! [`PeerRows::show`] writes nothing of these rows, takes no place in the order
//! of the store for them and waits for no flush. So hand it only rows that are on the disk already.
//!
//! Everybody sees such a row at once. When a local command reads it and writes
//! something, everybody sees that too before it is stored, and only the answer
//! to the command waits for the disk. A crash in between leaves the peer's row
//! and takes back what the command wrote. It never leaves what the command
//! wrote without the peer's row.
//!
//! [`PEER_ROWS`]: crate::saga::SagaHandler::PEER_ROWS

use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};

use super::{MykoServerContext, NotLoaded, PersistError};
use crate::{
    core::item::AnyItem,
    graph::EntityRef,
    wire::{MEvent, MEventType},
};

/// A change on its way to the sagas of this server.
#[derive(Debug, Clone)]
pub struct SagaEvent {
    pub event: MEvent,
    /// Another node wrote it, so only a saga with [`PEER_ROWS`] takes it.
    ///
    /// [`PEER_ROWS`]: crate::saga::SagaHandler::PEER_ROWS
    pub from_peer: bool,
}

impl std::ops::Deref for SagaEvent {
    type Target = MEvent;

    fn deref(&self) -> &MEvent {
        &self.event
    }
}

/// Shows rows that another node wrote. Made by
/// [`MykoServerContext::peer_rows`].
#[derive(Clone)]
pub struct PeerRows {
    ctx: MykoServerContext,
}

/// What [`PeerRows::show`] did with a set of rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerRowsShown {
    /// Rows that changed in memory.
    pub shown: usize,
    /// Rows that memory had like that already.
    pub unchanged: usize,
    /// Rows with a newer local write. Show each again once the node has it.
    pub passed_over: Vec<EntityRef>,
    /// Rows this server cannot show. [`MykoServerContext::not_loaded`] has
    /// them by type and by cause. A row that was here before stays as it was.
    pub not_loaded: usize,
}

impl MykoServerContext {
    /// The way in for rows that another node wrote.
    ///
    /// From this call on, local writes hold their rows, so that the two never
    /// cross. Make it before the server takes writes.
    #[must_use]
    pub fn peer_rows(&self) -> PeerRows {
        let ctx = self
            .partitions()
            .map_or_else(|| self.clone(), |partitions| partitions.root().clone());
        ctx.registry.share_with_peers();
        PeerRows { ctx }
    }
}

impl PeerRows {
    /// Show the rows that one command wrote at another node, in one step.
    ///
    /// Each event is one row as the node here shows it now: a SET with all of
    /// its fields, or a DEL, which needs only the id. When a row comes twice
    /// the last one counts.
    ///
    /// `newer_here` says whether a local write of a row, by type and id, waits
    /// for the node. Such a row is passed over, and the others of the set are
    /// shown. It is asked while rows are held, so it must not write, and it
    /// must be true from the moment the persister took the write.
    ///
    /// Do not call this from inside a write or a subscriber.
    ///
    /// # Errors
    ///
    /// Returns an error when an edge names no usable ends. The set can then be
    /// shown in part.
    pub fn show(
        &self,
        rows: &[MEvent],
        newer_here: impl Fn(&str, &str) -> bool,
    ) -> Result<PeerRowsShown, PersistError> {
        let mut result = PeerRowsShown::default();
        let mut last: Vec<(EntityRef, &MEvent)> = Vec::with_capacity(rows.len());
        let mut places = HashMap::with_capacity(rows.len());
        for event in rows {
            let id = event.item.get("id").and_then(|id| id.as_str());
            let row = EntityRef::new(Arc::clone(&event.item_type), id.unwrap_or_default());
            if id.is_none() {
                self.leave(&row, &NotLoaded::Undecodable("the row names no id".into()));
                result.not_loaded = result.not_loaded.saturating_add(1);
                continue;
            }
            match places.entry(row.clone()) {
                Entry::Vacant(place) => {
                    place.insert(last.len());
                    last.push((row, event));
                }
                Entry::Occupied(place) => {
                    if let Some(slot) = last.get_mut(*place.get()) {
                        slot.1 = event;
                    }
                }
            }
        }

        let (mut upserts, mut deletes) = (Vec::new(), Vec::new());
        for (row, event) in &last {
            match self.read(row, event) {
                Ok(Some(item)) if event.change_type == MEventType::SET => upserts.push(item),
                Ok(Some(item)) => deletes.push(item),
                Ok(None) => result.unchanged = result.unchanged.saturating_add(1),
                Err(why) => {
                    if event.change_type == MEventType::SET {
                        self.leave(row, &why);
                    }
                    result.not_loaded = result.not_loaded.saturating_add(1);
                }
            }
        }

        let mut shown: HashMap<EntityRef, Option<Arc<dyn AnyItem>>> = HashMap::new();
        let events = last.iter().map(|(_, event)| *event);
        self.ctx
            .show_peer_rows(events, &upserts, &deletes, &mut |item, change, stored| {
                let row = EntityRef::new(item.entity_type(), item.id());
                if newer_here(&row.entity_type, &row.id) {
                    result.passed_over.push(row);
                    return false;
                }
                let same = match change {
                    MEventType::SET => stored.as_deref() == Some(item.as_ref()),
                    MEventType::DEL => stored.is_none(),
                };
                if same {
                    // One that could not be shown can have come in between.
                    let unloaded = self.ctx.registry.unloaded();
                    unloaded.written(&row.entity_type, &row.id);
                    result.unchanged = result.unchanged.saturating_add(1);
                    return false;
                }
                shown.insert(row, stored);
                true
            })?;
        result.shown = shown.len();
        for (row, event) in &last {
            if let Some(old) = shown.get(row) {
                self.ctx.tell_sagas_of_peer_row(event, old.as_ref());
            }
        }
        Ok(result)
    }

    /// The row to show for `event`, or `None` when it removes one that is not
    /// here. A removal needs no fields, so it also works for a row that no
    /// longer parses.
    fn read(&self, row: &EntityRef, event: &MEvent) -> Result<Option<Arc<dyn AnyItem>>, NotLoaded> {
        let ctx = &self.ctx;
        if event.change_type == MEventType::DEL {
            ctx.registry.unloaded().removed(&row.entity_type, &row.id);
        }
        if ctx.is_partitioned(&row.entity_type) {
            return Err(NotLoaded::Partitioned);
        }
        if event.change_type == MEventType::SET {
            return ctx.try_parse_logged(event).map(Some);
        }
        Ok(ctx
            .registry
            .get(&row.entity_type)
            .and_then(|store| store.get_value(&row.id)))
    }

    fn leave(&self, row: &EntityRef, why: &NotLoaded) {
        if let NotLoaded::Undecodable(reason) = why {
            tracing::warn!(entity_type = %row.entity_type, id = %row.id, %reason, "a row of another node does not parse");
        }
        let unloaded = self.ctx.registry.unloaded();
        unloaded.leave(&row.entity_type, &row.id, why);
    }
}
