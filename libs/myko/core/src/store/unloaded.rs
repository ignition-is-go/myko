//! The rows that exist and are in no store.
//!
//! A server leaves a row in the log when it registers no such type or the row
//! does not decode into the current shape. That row is not absent: whatever
//! removes, creates or refuses something for want of a row asks here first.

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use dashmap::DashMap;

use crate::item::AnyItem;

/// The rows a server knows of and did not load, by type and id.
#[derive(Default)]
pub struct Unloaded {
    /// Set once anything is here, so that a server that loaded everything pays
    /// one read for each write.
    any: AtomicBool,
    /// An empty id stands for a row that does not state its id, and so could be
    /// any row of the type.
    rows: DashMap<Arc<str>, HashSet<Arc<str>>>,
}

impl Unloaded {
    pub(crate) fn note(&self, entity_type: &str, id: Option<&str>) {
        self.rows
            .entry(Arc::from(entity_type))
            .or_default()
            .insert(Arc::from(id.unwrap_or_default()));
        self.any.store(true, Ordering::Release);
    }

    pub(crate) fn forget(&self, entity_type: &str, id: &str) {
        if let Some(mut rows) = self.rows.get_mut(entity_type) {
            rows.remove(id);
        }
    }

    /// Forget the rows these items replace or remove.
    pub(crate) fn written<'a>(&self, items: impl IntoIterator<Item = &'a Arc<dyn AnyItem>>) {
        if self.any.load(Ordering::Acquire) {
            for item in items {
                self.forget(item.entity_type(), &item.id());
            }
        }
    }

    pub(crate) fn has(&self, entity_type: &str, id: &str) -> bool {
        self.any.load(Ordering::Acquire)
            && self
                .rows
                .get(entity_type)
                .is_some_and(|rows| rows.contains(id) || rows.contains(""))
    }

    pub(crate) fn has_any(&self, entity_type: &str) -> bool {
        self.any.load(Ordering::Acquire)
            && self
                .rows
                .get(entity_type)
                .is_some_and(|rows| !rows.is_empty())
    }
}
