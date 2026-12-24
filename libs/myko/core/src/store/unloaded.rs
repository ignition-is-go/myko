//! The rows that exist and are not in the stores.
//!
//! A server can leave a row where it is durable: the row's package is held at
//! a level this build does not read, this server registers no such type, or
//! the row does not decode. Such a row is not in any [`EntityStore`], and it
//! is not absent either. Absent means that the durable store says there is no
//! such row.
//!
//! Whatever acts on a missing row asks here first: the relationship manager
//! before it removes an orphan or creates an ensured row, an edge before it is
//! refused for an endpoint, and a server before it claims a row whose owner is
//! gone. [`LogLoad`](crate::server::LogLoad) and the tail of a shared log are
//! what fill it.
//!
//! [`EntityStore`]: super::EntityStore

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use dashmap::{DashMap, DashSet};

use crate::server::NotLoaded;

/// What a server knows of the rows it did not load, by type and id. One for
/// a server: a partition's registry reads root's.
#[derive(Default)]
pub struct Unloaded {
    /// Set once anything is here, so a server that loaded everything pays one
    /// read for each write.
    any: AtomicBool,
    rows: DashMap<Arc<str>, HashMap<Arc<str>, Stays>>,
    /// Types whose writes the store refuses.
    held: DashSet<Arc<str>>,
}

/// Whether a write of this server leaves the durable row as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stays {
    /// The write is refused, or is of another type with the same name.
    ThroughAWrite,
    /// The write replaces or removes the row.
    UntilWritten,
}

impl Unloaded {
    /// Records that the row `id` exists and was not loaded.
    pub(crate) fn leave(&self, entity_type: &str, id: &str, why: &NotLoaded) {
        let stays = match why {
            NotLoaded::Held | NotLoaded::Unregistered => Stays::ThroughAWrite,
            NotLoaded::Undecodable(_) => Stays::UntilWritten,
        };
        let mut rows = self.rows.entry(Arc::from(entity_type)).or_default();
        // Two rows can share a name: one of this build's package that does not
        // decode, and one of another package. The one that outlasts a write
        // decides, in whatever order they are named.
        let known = rows.entry(Arc::from(id)).or_insert(stays);
        if stays == Stays::ThroughAWrite {
            *known = stays;
        }
        drop(rows);
        self.any.store(true, Ordering::Release);
    }

    /// Records that the store takes no write of `entity_type`.
    pub(crate) fn hold(&self, entity_type: &str) {
        self.held.insert(Arc::from(entity_type));
        self.any.store(true, Ordering::Release);
    }

    /// Whether the row exists and was not loaded.
    pub(crate) fn has(&self, entity_type: &str, id: &str) -> bool {
        self.any.load(Ordering::Acquire)
            && self
                .rows
                .get(entity_type)
                .is_some_and(|rows| rows.contains_key(id))
    }

    /// Whether any row of `entity_type` exists and was not loaded.
    pub(crate) fn has_any(&self, entity_type: &str) -> bool {
        self.any.load(Ordering::Acquire)
            && self
                .rows
                .get(entity_type)
                .is_some_and(|rows| !rows.is_empty())
    }

    /// Whether the store takes no write of `entity_type`.
    pub(crate) fn is_held(&self, entity_type: &str) -> bool {
        self.any.load(Ordering::Acquire) && self.held.contains(entity_type)
    }

    /// Records that a shared log removed the row. It has one row for a name, so
    /// none is left.
    pub(crate) fn removed(&self, entity_type: &str, id: &str) {
        if let Some(mut rows) = self.rows.get_mut(entity_type) {
            rows.remove(id);
        }
    }

    /// Records that a write replaced or removed the row, where it could.
    pub(crate) fn written(&self, entity_type: &str, id: &str) {
        if !self.any.load(Ordering::Acquire) {
            return;
        }
        if let Some(mut rows) = self.rows.get_mut(entity_type)
            && rows.get(id) == Some(&Stays::UntilWritten)
        {
            rows.remove(id);
        }
    }
}
