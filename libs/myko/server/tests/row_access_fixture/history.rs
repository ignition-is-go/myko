//! A history kept in memory. A test writes it beside the stores, so that it
//! can also put the two in an order that a real one has only for a moment.

use std::sync::{Arc, Mutex, PoisonError};

use myko::{
    common::to_value::ToValue,
    hyphae::{Cell, CellImmutable, CellMutable, Mutable as _},
    item::Eventable,
    server::{
        CommittedHistoryEvent, HandlerRegistry, HistoryEntityKey, HistoryEvent, HistoryPage,
        HistoryReplayProvider, history_storage_types,
    },
    store::StoreRegistry,
    wire::{MEvent, MEventType, QueryWindow},
};

pub struct MemoryHistory {
    events: Mutex<Vec<HistoryEvent>>,
    committed: Cell<Option<Arc<CommittedHistoryEvent>>, CellMutable>,
}

impl Default for MemoryHistory {
    fn default() -> Self {
        Self {
            events: Mutex::default(),
            committed: Cell::new(None).no_coalesce(),
        }
    }
}

fn id_of(item: &serde_json::Value) -> Option<&str> {
    item.get("id").and_then(serde_json::Value::as_str)
}

impl MemoryHistory {
    pub fn record<T: Eventable + ToValue>(&self, row: &T, change: MEventType) -> i64 {
        self.record_value(T::ENTITY_NAME_STATIC, row.to_value(), change)
    }

    pub fn events(&self) -> Vec<MEvent> {
        let events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        events.iter().map(|event| event.event.clone()).collect()
    }

    /// Append one event and tell it. The id is in `item`.
    pub fn record_value(
        &self,
        item_type: &str,
        item: serde_json::Value,
        change: MEventType,
    ) -> i64 {
        let item_id = id_of(&item).unwrap_or_default().to_owned();
        let mut event = MEvent::set_from_value(item_type, item, "history");
        event.change_type = change;
        let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        let row_id = i64::try_from(events.len())
            .unwrap_or(i64::MAX)
            .saturating_add(1);
        events.push(HistoryEvent {
            id: row_id,
            created_at: chrono::Utc::now(),
            event,
        });
        drop(events);
        self.committed.set(Some(Arc::new(CommittedHistoryEvent {
            key: HistoryEntityKey::new(item_type, item_id),
            row_id,
        })));
        row_id
    }
}

impl HistoryReplayProvider for MemoryHistory {
    fn committed_history_event(&self) -> Cell<Option<Arc<CommittedHistoryEvent>>, CellImmutable> {
        self.committed.clone().lock()
    }

    fn entity_history_page(
        &self,
        key: &HistoryEntityKey,
        window: &QueryWindow,
    ) -> Result<HistoryPage, String> {
        let kinds = history_storage_types(&key.item_type);
        let events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        let of_row: Vec<&HistoryEvent> = events
            .iter()
            .rev()
            .filter(|event| {
                kinds.iter().any(|kind| **kind == *event.event.item_type)
                    && id_of(&event.event.item) == Some(&*key.item_id)
            })
            .collect();
        let page = HistoryPage {
            total_count: of_row.len(),
            events: of_row
                .into_iter()
                .skip(window.offset)
                .take(window.limit)
                .cloned()
                .collect(),
        };
        drop(events);
        Ok(page)
    }

    /// The rows as the last event of each has them. `until` is a row id.
    fn replay_to_store(
        &self,
        until: &str,
        handlers: &HandlerRegistry,
    ) -> Result<Arc<StoreRegistry>, String> {
        let until: i64 = until.parse().map_err(|_| "not a row id".to_owned())?;
        let registry = Arc::new(StoreRegistry::new());
        let events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        for event in events.iter().take_while(|event| event.id <= until) {
            let parse = handlers
                .item_parser(&event.event.item_type)
                .ok_or("a type without a parser")?;
            let row = parse(event.event.item.clone()).map_err(|error| error.to_string())?;
            let store = registry.get_or_create(&event.event.item_type);
            if event.event.change_type == MEventType::SET {
                drop(store.insert(row.id(), row));
            } else {
                drop(store.remove(&row.id()));
            }
        }
        drop(events);
        Ok(registry)
    }
}
