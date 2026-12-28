//! Whether an open answer has everything that is stored.
//!
//! A write stores its rows and returns. The answers that are open hear of it
//! when it is delivered, which can be later: one thread at a time delivers,
//! and it can be busy with the changes of others. An open answer that is
//! behind still has rows that its reader may not read any more. Whoever has
//! it open got them while it could read them. Whoever asks now did not, so an
//! open answer is given to another caller only while it is not behind.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
};

use hyphae::{Cell, Mutable as _, Watchable as _, scheduler::Domain};

use super::StoreRegistry;
use crate::query::has_any_entity_source;

/// The steps that one open answer is known to have, as
/// [`StoreRegistry::stamp`] counts them.
pub struct TakenUp(AtomicU64);

impl TakenUp {
    /// For an answer that was built before anybody asked what it has.
    pub(crate) const fn unknown() -> Self {
        Self(AtomicU64::new(u64::MAX))
    }
}

impl StoreRegistry {
    /// For an answer that is built from now on, and judges what it is built
    /// of. It has every step that is stored by now.
    pub(crate) fn taken_up_now(&self) -> TakenUp {
        TakenUp(AtomicU64::new(self.stamp()))
    }

    /// Whether the answer that `taken_up` is about has every change that is
    /// stored by now. Waits for nothing. It says no when it cannot tell.
    pub(crate) fn is_taken_up(&self, taken_up: &TakenUp) -> bool {
        let now = self.stamp();
        // The rows of a registered source change without a step.
        if taken_up.0.load(Ordering::SeqCst) == now && !has_any_entity_source() {
            return true;
        }
        // After the stamp: a step holds its batch open from before it is
        // stored until its changes are to be delivered.
        let delivered = self.all_is_delivered();
        if delivered {
            taken_up.0.store(now, Ordering::SeqCst);
        }
        delivered
    }

    /// Whether no change is on its way to what follows the stores.
    fn all_is_delivered(&self) -> bool {
        // What this thread delivers is on its way.
        Domain::propagating().is_none()
            && is_idle(&Domain::root())
            // Root hands its changes to the partition before it is idle.
            && self.partition_domain().is_none_or(|partition| {
                !partition.is_closed()
                    && partition.failure().is_none()
                    && partition.pending_hand_offs() == 0
                    && is_idle(partition)
            })
    }
}

/// Whether no batch of `domain` is open and nothing of it is being
/// delivered. Only then is a change told to its subscribers at once, on the
/// thread that makes it.
fn is_idle(domain: &Domain) -> bool {
    // All of it in the domain: a subscriber from another one is told by a
    // thread of that one.
    domain.enter(|| {
        let probe = Cell::new(());
        let (told, here) = (Arc::new(AtomicBool::new(false)), thread::current().id());
        let to = told.clone();
        let _guard = probe.subscribe(move |_| {
            if thread::current().id() == here {
                to.store(true, Ordering::SeqCst);
            }
        });
        // The subscription itself tells the first value.
        told.store(false, Ordering::SeqCst);
        probe.set(());
        told.load(Ordering::SeqCst)
    })
}
