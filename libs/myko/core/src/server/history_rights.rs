//! Who may have the durable history of a row.
//!
//! The events of a history are the row as it was, so they go to who may read
//! the row now, all of them or none. The row is judged where the stores have
//! it. A row that they no longer have is judged as its last stored state,
//! under the parents that the stores have now. The history and the stores do
//! not take a step at one moment, so both count: the row has to be in reach
//! as it is stored and in the newest state that the history knows. What
//! cannot be judged is answered like the history of a row that never was.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use super::{
    HandlerRegistry, HistoryEntityKey, HistoryPage, HistoryReplayProvider, MykoServerContext,
    PartitionError, aside, history_storage_types,
};
use crate::{
    item::AnyItem,
    query::{ReadAccess, has_entity_source},
    relationship::{AncestryIndex, Placed, content_of},
    store::{StoreRegistry, Whole},
    wire::{MEvent, MEventType, QueryWindow},
};

/// Reads the history of one row for one caller.
pub struct HistoryReader {
    provider: Arc<dyn HistoryReplayProvider>,
    registry: Arc<StoreRegistry>,
    handlers: Arc<HandlerRegistry>,
    key: HistoryEntityKey,
    /// The types whose events make up this history.
    kinds: Vec<String>,
}

/// One page as the history has it, and what it takes to judge it.
pub(super) struct Loaded {
    pub(super) page: HistoryPage,
    newest: Newest,
}

/// The newest state that a history knows.
enum Newest {
    /// It has no event.
    Nothing,
    /// It has no state, or one that this server cannot read as the row.
    Unknown,
    State {
        row: Arc<dyn AnyItem>,
        deleted: bool,
    },
}

/// Events of many rows, each for who may have the history of its row.
pub(crate) struct EventsByRow {
    events: Vec<(MEvent, Option<HistoryEntityKey>)>,
    rows: HashMap<HistoryEntityKey, (HistoryReader, Loaded)>,
}

const NEWEST: QueryWindow = QueryWindow {
    offset: 0,
    limit: 1,
};

const NO_EVENTS: HistoryPage = HistoryPage {
    events: Vec::new(),
    total_count: 0,
};

impl EventsByRow {
    /// Reads from the history of `server` what it takes to judge `events`.
    pub(crate) fn new(server: &MykoServerContext, events: Vec<MEvent>, read: &ReadAccess) -> Self {
        let events: Vec<_> = events
            .into_iter()
            .map(|event| {
                let id = event.item.get("id").and_then(serde_json::Value::as_str);
                let key = id.map(|id| HistoryEntityKey::new(event.item_type.clone(), id));
                (event, key)
            })
            .collect();
        let mut rows = HashMap::new();
        for key in events.iter().filter_map(|(_, key)| key.as_ref()) {
            if rows.contains_key(key) {
                continue;
            }
            let row = HistoryReader::new(Some(server), server.registry.clone(), key.clone(), read)
                .and_then(|reader| {
                    let loaded = reader.load(&NEWEST, &mut read.clone())?;
                    Ok((reader, loaded))
                });
            match row {
                Ok(row) => {
                    rows.insert(key.clone(), row);
                }
                Err(error) => tracing::warn!(%error, "could not judge the events of a row"),
            }
        }
        Self { events, rows }
    }

    /// The types whose rows decide who may have the events.
    pub(crate) fn judged_types(&self, read: &ReadAccess) -> Vec<String> {
        let types: BTreeSet<_> = self
            .rows
            .values()
            .flat_map(|(reader, _)| reader.kinds())
            .filter(|kind| read.filtering(kind).is_some())
            .cloned()
            .collect();
        types.into_iter().collect()
    }

    pub(crate) fn readable(&self, read: &mut ReadAccess) -> Vec<MEvent> {
        let allowed: HashSet<_> = self
            .rows
            .iter()
            .filter(|(_, (reader, loaded))| reader.allows(loaded, read))
            .map(|(key, _)| key)
            .collect();
        self.events
            .iter()
            .filter(|(_, key)| key.as_ref().is_some_and(|key| allowed.contains(key)))
            .map(|(event, _)| event.clone())
            .collect()
    }
}

impl HistoryReader {
    /// The history of `key` as `server` has it, judged by the stores of
    /// `registry`.
    ///
    /// # Errors
    ///
    /// Returns an error when the server has no history, and when `registry`
    /// does not have the rows that would judge this one.
    pub(crate) fn new(
        server: Option<&MykoServerContext>,
        registry: Arc<StoreRegistry>,
        key: HistoryEntityKey,
        read: &ReadAccess,
    ) -> Result<Self, String> {
        let server = server.ok_or_else(|| "No history replay provider configured".to_string())?;
        let provider = server
            .history_replay()
            .cloned()
            .ok_or_else(|| "No history replay provider configured".to_string())?;
        let kinds = history_storage_types(&key.item_type);
        if let Some(kind) = kinds
            .iter()
            .find(|kind| read.filtering(kind).is_some() && registry.requires_partition(kind))
        {
            return Err(PartitionError::RootRead {
                entity_type: kind.as_str().into(),
            }
            .to_string());
        }
        Ok(Self {
            provider,
            registry,
            handlers: server.handler_registry.clone(),
            kinds,
            key,
        })
    }

    /// Where the rows that judge this history sit. What moves one of them
    /// can change who may have it.
    pub(super) fn places(&self, read: &ReadAccess) -> Vec<Arc<AncestryIndex>> {
        self.kinds
            .iter()
            .filter(|kind| read.filtering(kind).is_some())
            .filter_map(|kind| AncestryIndex::of(&self.registry, kind))
            .collect()
    }

    pub(super) const fn key(&self) -> &HistoryEntityKey {
        &self.key
    }

    pub(super) fn kinds(&self) -> &[String] {
        &self.kinds
    }

    /// Whether the caller gets this history only when it may read the row. A
    /// type that this server does not know can be protected where it is
    /// known.
    pub(super) fn is_judged(&self, read: &ReadAccess) -> bool {
        read.partition().is_some()
            && self.kinds.iter().any(|kind| {
                read.filtering(kind).is_some() || self.handlers.item_parser(kind).is_none()
            })
    }

    /// The page at `window` if the caller may have it, else the page of a row
    /// that never was.
    ///
    /// # Errors
    ///
    /// The error of the history, for who may read the row.
    pub(crate) fn page(
        &self,
        window: &QueryWindow,
        read: &mut ReadAccess,
    ) -> Result<HistoryPage, String> {
        let loaded = self.load(window, read)?;
        Ok(if self.allows(&loaded, read) {
            loaded.page
        } else {
            NO_EVENTS
        })
    }

    /// Read the page at `window` from the history. It judges nothing.
    ///
    /// # Errors
    ///
    /// The error of the history, for who may read the row. It can name an
    /// event.
    pub(super) fn load(
        &self,
        window: &QueryWindow,
        read: &mut ReadAccess,
    ) -> Result<Loaded, String> {
        let unknown = Loaded {
            page: NO_EVENTS,
            newest: Newest::Unknown,
        };
        let judged = self.is_judged(read);
        aside(|| {
            let page = self.provider.entity_history_page(&self.key, window)?;
            let newest = if judged {
                // After the page, so that it knows every event of the page.
                self.newest(&page, window)?
            } else {
                Newest::Unknown
            };
            Ok(Loaded { page, newest })
        })
        .or_else(|error: String| {
            if !judged || self.stored_in_reach(read) == Some(true) {
                return Err(error);
            }
            tracing::warn!(%error, "could not read a history that its reader may not have");
            Ok(unknown)
        })
    }

    /// Whether the caller may have what was loaded, judged by the stores and
    /// the policy of now. `read` is resolved again when the policy moved.
    pub(super) fn allows(&self, loaded: &Loaded, read: &mut ReadAccess) -> bool {
        if !read.is_current() {
            *read = read.again();
        }
        if !self.is_judged(read) {
            return true;
        }
        let newest = match &loaded.newest {
            Newest::Nothing => return loaded.page.total_count == 0,
            Newest::Unknown => None,
            Newest::State { row, .. } => Some(row),
        };
        let (stored, newest) = read.read_whole(&self.registry, |whole, _| {
            let newest = newest.map(|row| Placed {
                row: row.clone(),
                content: Arc::new(content_of(row.as_ref(), whole)),
            });
            (self.stored(whole), newest)
        });
        let allows = |placed: &Placed| read.allows(placed.row.as_ref(), &placed.content);
        if !self.is_judged(read) {
            return true;
        }
        let known = match &loaded.newest {
            Newest::State { row, deleted } => {
                *deleted || !stored.is_empty() || has_entity_source(row.entity_type())
            }
            Newest::Nothing | Newest::Unknown => false,
        };
        // A row that is gone from the stores and not from the history was
        // last stored in a state that the history does not know yet.
        known && newest.as_ref().is_some_and(allows) && stored.iter().all(allows)
    }

    /// Whether the caller may read the row: as it is stored, or as it was
    /// last stored when it is gone.
    ///
    /// # Errors
    ///
    /// The error of the history, which is asked only for a row that is gone.
    pub(crate) fn in_reach(&self, read: &mut ReadAccess) -> Result<bool, String> {
        if !self.is_judged(read) {
            return Ok(true);
        }
        if let Some(allowed) = self.stored_in_reach(read) {
            return Ok(allowed);
        }
        let loaded = self.load(&NEWEST, read)?;
        Ok(loaded.page.total_count > 0 && self.allows(&loaded, read))
    }

    /// `None` when the row is not stored.
    fn stored_in_reach(&self, read: &mut ReadAccess) -> Option<bool> {
        let stored = read.read_whole(&self.registry, |whole, _| self.stored(whole));
        (!stored.is_empty()).then(|| {
            stored
                .iter()
                .all(|placed| read.allows(placed.row.as_ref(), &placed.content))
        })
    }

    fn stored(&self, whole: &Whole<'_>) -> Vec<Placed> {
        self.kinds
            .iter()
            .filter_map(|kind| whole.placed(kind, &self.key.item_id))
            .collect()
    }

    /// The newest state, which is that of the newest event that stored one. A
    /// deletion carries only what its writer gave it.
    fn newest(&self, page: &HistoryPage, window: &QueryWindow) -> Result<Newest, String> {
        if window.offset == 0
            && let Some(newest) = self.newest_in(page, window.limit)
        {
            return Ok(newest);
        }
        let mut limit = 1_usize;
        loop {
            let page = self
                .provider
                .entity_history_page(&self.key, &QueryWindow { offset: 0, limit })?;
            if let Some(newest) = self.newest_in(&page, limit) {
                return Ok(newest);
            }
            limit = limit.saturating_mul(2);
        }
    }

    /// `None` when `page`, the first `limit` events, ends before the newest
    /// state.
    fn newest_in(&self, page: &HistoryPage, limit: usize) -> Option<Newest> {
        let mut events = page.events.iter().map(|event| &event.event);
        let Some(state) = events.find(|event| event.change_type == MEventType::SET) else {
            return if page.total_count == 0 {
                Some(Newest::Nothing)
            } else {
                (page.events.len() < limit).then_some(Newest::Unknown)
            };
        };
        let row = self
            .handlers
            .item_parser(&state.item_type)
            .and_then(|parse| parse(state.item.clone()).ok())
            .filter(|row| row.id() == self.key.item_id);
        Some(row.map_or(Newest::Unknown, |row| {
            Newest::State {
                row,
                deleted: page
                    .events
                    .first()
                    .is_some_and(|event| event.event.change_type == MEventType::DEL),
            }
        }))
    }
}
