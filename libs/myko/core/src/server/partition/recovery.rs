//! Rebuild a failed domain from its latest admissions, not its partially
//! propagated graphs. Routed rows already retain that snapshot in placements.
//! Keyed rows keep one Arc per live row, including log loads and admissions
//! ahead of async delivery. Rereading an async backend alone could lose these
//! admissions. Rebuilding never emits new durable events.

use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use super::{
    Arc, BTreeMap, EdgeApplyMode, Item, MEventType, Mutex, Opened, Ordered, Ordering, Origin,
    Partition, PartitionKey, Partitions, Place, Placement, Queued, ReentrantMutex, Route, RwLock,
};

const MAX_ATTEMPTS: u32 = 3;
const POLL: Duration = Duration::from_millis(50);
const BACKOFF: Duration = Duration::from_millis(100);
const STABLE: Duration = Duration::from_secs(30);

/// Retry budget shared across rebuilt generations of an open partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionRecovery {
    /// Rebuilds since the last stable period or manual retry.
    pub attempts: u32,
    pub max_attempts: u32,
    /// A rebuild is being prepared off the propagation thread.
    pub recovering: bool,
    /// Automatic retries stopped; `MykoServerContext::retry_partition` can start another cycle.
    pub exhausted: bool,
}

pub(super) struct Recovery {
    rows: Ordered<Mutex<BTreeMap<(&'static str, Arc<str>), Item>>>,
    state: Ordered<Mutex<RetryState>>,
    running: AtomicBool,
}

struct RetryState {
    attempts: u32,
    next: Instant,
    healthy_since: Instant,
}

impl Default for Recovery {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            rows: Ordered::new(Place::Short, Mutex::new(BTreeMap::new())),
            state: Ordered::new(
                Place::Short,
                Mutex::new(RetryState {
                    attempts: 0,
                    next: now,
                    healthy_since: now,
                }),
            ),
            running: AtomicBool::new(false),
        }
    }
}

impl Partition {
    pub(crate) fn remember(&self, item: &Item, change: MEventType) {
        if !self.ctx.partitions().is_some_and(|p| {
            matches!(
                p.schema.routes.get(item.entity_type()),
                Some(Route::Keyed(_))
            )
        }) {
            return;
        }
        let key = (item.entity_type(), item.id());
        let mut rows = self.recovery.rows.take(Mutex::lock);
        match change {
            MEventType::SET => {
                rows.insert(key, Arc::clone(item));
            }
            MEventType::DEL => {
                rows.remove(&key);
            }
        }
    }

    pub(crate) fn recovery_status(&self) -> PartitionRecovery {
        let state = self.recovery.state.take(Mutex::lock);
        PartitionRecovery {
            attempts: state.attempts,
            max_attempts: MAX_ATTEMPTS,
            recovering: self.recovery.running.load(Ordering::Acquire),
            exhausted: state.attempts >= MAX_ATTEMPTS && self.domain.failure().is_some(),
        }
    }

    pub(crate) fn retry_recovery(&self) -> bool {
        let mut state = self.recovery.state.take(Mutex::lock);
        if self.domain.failure().is_none()
            || state.attempts < MAX_ATTEMPTS
            || self.recovery.running.load(Ordering::Acquire)
        {
            return false;
        }
        state.attempts = 0;
        state.next = Instant::now();
        true
    }
}

impl Partitions {
    pub(super) fn supervise(partitions: &Arc<Self>) {
        // Only a Weak is kept between ticks: shutdown must release services.
        let weak = Arc::downgrade(partitions);
        if let Err(error) = std::thread::Builder::new()
            .name("myko-partition-recovery".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(POLL);
                    let Some(partitions) = weak.upgrade() else {
                        break;
                    };
                    for partition in partitions.all() {
                        partitions.consider_recovery(&partition);
                    }
                }
            })
        {
            tracing::error!(%error, "could not start partition recovery supervisor");
        }
    }

    fn consider_recovery(self: &Arc<Self>, partition: &Arc<Partition>) {
        let recovery = &partition.recovery;
        let mut state = recovery.state.take(Mutex::lock);
        if partition.domain.failure().is_none() {
            if state.healthy_since.elapsed() >= STABLE {
                state.attempts = 0;
            }
            return;
        }
        // A refused derived write is not a propagation crash. Replaying a
        // validation error as success could silently hide incomplete effects.
        if state.attempts >= MAX_ATTEMPTS
            || Instant::now() < state.next
            || recovery.running.swap(true, Ordering::AcqRel)
        {
            return;
        }
        drop(state);
        let weak = self.this.clone();
        let partition = Arc::clone(partition);
        crate::core::off_wave::off_wave(move || {
            let recovery = Arc::clone(&partition.recovery);
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(partitions) = weak.upgrade() {
                    partitions.recover(&partition);
                }
            }));
            if ran.is_err() {
                tracing::error!(partition = %partition.key, "partition recovery panicked");
            }
            recovery.running.store(false, Ordering::Release);
        });
    }

    fn stop_failed_services(&self, old: &Arc<Partition>) -> bool {
        let Some(topology) = self.topology.try_hold(ReentrantMutex::try_lock) else {
            return false;
        };
        if !self
            .get(&old.key)
            .is_some_and(|current| Arc::ptr_eq(&current, old))
        {
            return false;
        }
        let Some(admitting) = old.admitting.try_hold(RwLock::try_write) else {
            return false;
        };
        let services = std::mem::take(&mut *old.services.take(Mutex::lock));
        drop(admitting);
        drop(topology);
        // Stop old services before new ones start, outside topology and waves.
        drop(services);

        true
    }

    fn recover(self: &Arc<Self>, old: &Arc<Partition>) {
        // Never wait on topology or an active writer: the writer can need
        // topology/row stripes itself while finishing its unwinding.
        if !self.stop_failed_services(old) {
            return;
        }

        let Some(topology) = self.topology.try_hold(ReentrantMutex::try_lock) else {
            return;
        };
        if !self
            .get(&old.key)
            .is_some_and(|current| Arc::ptr_eq(&current, old))
        {
            return;
        }
        let mut stripes = Vec::new();
        for placements in self.placements.values() {
            let Some(held) = placements.try_lock_all() else {
                return;
            };
            stripes.push(held);
        }
        let Some(mut admitting) = old.admitting.try_hold(RwLock::try_write) else {
            return;
        };
        let attempt = {
            let mut state = old.recovery.state.take(Mutex::lock);
            let backoff = match state.attempts {
                0 => BACKOFF,
                1 => BACKOFF.saturating_mul(2),
                _ => BACKOFF.saturating_mul(4),
            };
            state.attempts = state.attempts.saturating_add(1);
            let now = Instant::now();
            state.next = now.checked_add(backoff).unwrap_or(now);
            state.attempts
        };
        let fresh = Partition::with_recovery(self, old.key.clone(), Arc::clone(&old.recovery));
        let mut rows: Vec<Item> = old
            .recovery
            .rows
            .take(Mutex::lock)
            .values()
            .cloned()
            .collect();
        for placements in self.placements.values() {
            for placement in &placements.rows {
                if placement.value().key() == Some(&old.key)
                    && let Some(row) = placement.row()
                {
                    rows.push(Arc::clone(row));
                }
            }
        }
        let restored = fresh.domain.enter(|| {
            fresh.ctx.submit_local(
                fresh.standing(rows),
                MEventType::SET,
                Origin::Replay,
                EdgeApplyMode::Replay,
            )
        });
        if let Err(error) = restored {
            fresh.domain.close();
            tracing::error!(partition = %old.key, attempt, %error, "partition recovery failed");
            return;
        }
        // Collapse in-transit writes to their latest admitted state. Replay
        // must not persist or deliver old side effects a second time.
        for placements in self.placements.values() {
            placements.rows.retain(|_, placement| {
                if placement.key() != Some(&old.key) {
                    return true;
                }
                placement.row().cloned().is_some_and(|row| {
                    *placement = Placement::In(old.key.clone(), row);
                    true
                })
            });
        }
        *admitting = false;
        {
            let mut alive = self.alive.take(Mutex::lock);
            alive.retain(|member| member.strong_count() > 0);
            alive.push(Arc::downgrade(&fresh));
        }
        self.open.insert(old.key.clone(), Arc::clone(&fresh));
        old.recovery.state.take(Mutex::lock).healthy_since = Instant::now();
        drop(admitting);
        drop(stripes);
        let mut queued = Vec::new();
        for (id, starter) in self.services.take(Mutex::lock).iter() {
            queued.push(self.start_service(&fresh, *id, Arc::clone(starter)));
        }
        self.tell_watches_of(&old.key);
        drop(topology);
        queued.into_iter().for_each(Queued::run);
        tracing::info!(partition = %old.key, attempt, "partition rebuilt after crash");
        let old = Arc::clone(old);
        crate::core::off_wave::off_wave(move || {
            old.waiting.take(Mutex::lock).clear();
            old.sequencer.state.take(Mutex::lock).queue.clear();
        });
    }

    /// The partition `key` is another one now.
    fn tell_watches_of(&self, key: &PartitionKey) {
        for watch in self.watches.take(Mutex::lock).values() {
            let covers = match &watch.opened {
                Opened::At(at) => at.as_ref() == Some(key),
                Opened::Span(_, keys) => keys.contains(key),
                Opened::Everywhere => true,
            };
            if covers {
                (watch.moved)();
            }
        }
    }
}
