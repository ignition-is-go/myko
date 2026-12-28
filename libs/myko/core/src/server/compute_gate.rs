//! One thread builds an answer, the others wait for it.
//!
//! The wait saves work and is never needed: who does not wait builds the
//! answer too. So nobody waits who could wait forever. A build delivers what
//! other threads wrote whenever a batch in it closes. What runs there can ask
//! for the answer that is being built, on the same thread or on a thread of
//! the pool that the build waits for.

use std::{
    collections::HashMap,
    sync::Arc,
    thread::{self, ThreadId},
};

use parking_lot::{Condvar, Mutex};

/// The gate of each answer that is being built. Clones share them.
#[derive(Clone, Debug, Default)]
pub struct ComputeGates {
    shared: Arc<Shared>,
    /// Apart from the gates of the other partitions, whose answers have the
    /// same keys.
    scope: Option<Arc<str>>,
}

type Key = (Option<Arc<str>>, Arc<str>);

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    freed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    /// Who builds what.
    building: HashMap<Key, ThreadId>,
    /// Who waits for what.
    waiting: HashMap<ThreadId, Key>,
}

impl State {
    /// Whether the thread that builds `key` waits, through any number of
    /// others, for a build of `thread`.
    fn needs(&self, key: &Key, thread: ThreadId) -> bool {
        let mut key = key;
        // No thread waits in a circle, so this ends.
        while let Some(builder) = self.building.get(key) {
            if *builder == thread {
                return true;
            }
            let Some(next) = self.waiting.get(builder) else {
                return false;
            };
            key = next;
        }
        false
    }
}

/// Held while an answer is built.
pub struct Building<'a> {
    gates: &'a Shared,
    key: Key,
}

impl Drop for Building<'_> {
    fn drop(&mut self) {
        self.gates.state.lock().building.remove(&self.key);
        self.gates.freed.notify_all();
    }
}

impl ComputeGates {
    /// The gates of the partition `key`. A build in one partition can wait for
    /// a build in another, so all of them are known in one place.
    pub fn of_partition(&self, key: &str) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            scope: Some(key.into()),
        }
    }

    /// Waits until nobody builds `key`, and keeps the others waiting until the
    /// returned guard drops. `None` when this thread must not wait: it builds
    /// the answer beside the one that is being built.
    pub fn enter(&self, key: &str) -> Option<Building<'_>> {
        let key = (self.scope.clone(), Arc::from(key));
        let this = thread::current().id();
        if !delivers() {
            // It waits when another thread builds the same answer.
            crate::store::order::wait(crate::store::order::Place::Answer);
        }
        let mut state = self.shared.state.lock();
        while state.building.contains_key(&key) {
            if delivers() || state.needs(&key, this) {
                return None;
            }
            state.waiting.insert(this, key.clone());
            self.shared.freed.wait(&mut state);
            state.waiting.remove(&this);
        }
        state.building.insert(key.clone(), this);
        drop(state);
        Some(Building {
            gates: &self.shared,
            key,
        })
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.shared.state.lock().building.is_empty()
    }
}

/// Whether a build on another thread can be waiting for what this thread runs
/// now: a part of a wave on the pool, or a propagation of a server with
/// partitions, whose builds wait for a partition.
fn delivers() -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    if rayon::current_thread_index().is_some() {
        return true;
    }
    hyphae::scheduler::Domain::propagating().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_waits_for_a_build_that_does_not_wait_for_it() {
        let gates = ComputeGates::default();
        let built = Mutex::new(false);
        let mine = gates.enter("a");
        assert!(mine.is_some());
        thread::scope(|threads| {
            threads.spawn(|| {
                let turn = gates.enter("a");
                assert!(turn.is_some() && *built.lock(), "it came before its turn");
            });
            while gates.shared.state.lock().waiting.is_empty() {
                thread::yield_now();
            }
            *built.lock() = true;
            drop(mine);
        });
        assert!(gates.is_empty());
    }

    #[test]
    fn no_two_threads_wait_for_each_other() {
        let gates = ComputeGates::default();
        let other = gates.of_partition("p");
        let mine = gates.enter("a");
        assert!(gates.enter("a").is_none(), "a thread waits for itself");
        thread::scope(|threads| {
            threads.spawn(|| {
                let _theirs = other.enter("a");
                assert!(gates.enter("a").is_some());
            });
            while gates.shared.state.lock().waiting.is_empty() {
                thread::yield_now();
            }
            assert!(other.enter("a").is_none(), "two threads wait in a circle");
            drop(mine);
        });
        assert!(gates.is_empty());
    }
}
