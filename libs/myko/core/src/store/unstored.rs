//! What the store was last given of the rows that memory has changed since
//! without it.
//!
//! A live value of an editor and a fix-up of a relation change memory alone.
//! The next write that is stored says what it changes, and it changes what the
//! store has, not what memory shows. The row of such a write is held whenever
//! this is read or changed for it.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use dashmap::DashMap;

use crate::server::Replaces;

/// One for a server: a partition's registry uses root's.
#[derive(Default)]
pub struct Unstored {
    /// Set once anything is here, so a server that stores every write pays one
    /// read for each.
    any: AtomicBool,
    rows: DashMap<(&'static str, Arc<str>), Replaces>,
}

impl Unstored {
    /// Records that memory leaves the store behind, which has `stored`.
    pub(crate) fn keep(&self, entity_type: &'static str, id: Arc<str>, stored: Replaces) {
        self.rows.entry((entity_type, id)).or_insert(stored);
        self.any.store(true, Ordering::Release);
    }

    /// What the store has, when that is not what memory shows.
    pub(crate) fn of(&self, entity_type: &'static str, id: &Arc<str>) -> Option<Replaces> {
        if !self.any.load(Ordering::Acquire) {
            return None;
        }
        let row = self.rows.get(&(entity_type, Arc::clone(id)))?;
        Some(row.value().clone())
    }

    /// Records that the store and memory have the same again.
    pub(crate) fn forget(&self, entity_type: &'static str, id: &Arc<str>) {
        if self.any.load(Ordering::Acquire) {
            self.rows.remove(&(entity_type, Arc::clone(id)));
        }
    }
}
