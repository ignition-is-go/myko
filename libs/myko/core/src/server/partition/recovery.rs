//! Rebuild a failed domain from its latest admissions, not its partially
//! propagated graphs. Routed rows already retain that snapshot in placements.
//! Keyed rows keep one Arc per live row, including log loads and admissions
//! ahead of async delivery. Rereading an async backend alone could lose these
//! admissions. Rebuilding never emits new durable events.

use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use super::{Arc, Derivation, Mutex, Opened, Ordering, Partition, Partitions, Placement};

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
    state: Mutex<RetryState>,
    running: AtomicBool,
}

struct RetryState {
    attempts: u32,
    next: Instant,
    healthy_since: Instant,
}

impl Recovery {
    pub(super) fn new() -> Self {
        let now = Instant::now();
        Self {
            state: Mutex::new(RetryState {
                attempts: 0,
                next: now,
                healthy_since: now,
            }),
            running: AtomicBool::new(false),
        }
    }
}

impl Partition {
    pub(crate) fn recovery_status(&self) -> PartitionRecovery {
        let state = self.recovery.state.lock();
        PartitionRecovery {
            attempts: state.attempts,
            max_attempts: MAX_ATTEMPTS,
            recovering: self.recovery.running.load(Ordering::Acquire),
            exhausted: state.attempts >= MAX_ATTEMPTS && self.domain.failure().is_some(),
        }
    }

    pub(crate) fn retry_recovery(&self) -> bool {
        let mut state = self.recovery.state.lock();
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
                    partitions.drop_failed_closing();
                    for partition in partitions.all() {
                        partitions.consider_recovery(&partition);
                    }
                }
            })
        {
            tracing::error!(%error, "could not start partition recovery supervisor");
        }
    }

    /// A partition that failed while it closed applies nothing more. Its rows
    /// are known without it, and an opening removes what its derivations would
    /// have.
    fn drop_failed_closing(&self) {
        let mut closing = self.closing.lock();
        let keys: Vec<_> = closing
            .iter()
            .filter(|(_, partition)| partition.domain.failure().is_some())
            .map(|(key, _)| key.clone())
            .collect();
        let failed: Vec<_> = keys.iter().filter_map(|key| closing.remove(key)).collect();
        drop(closing);
        for partition in failed {
            partition.end();
        }
    }

    fn consider_recovery(self: &Arc<Self>, partition: &Arc<Partition>) {
        let recovery = &partition.recovery;
        let mut state = recovery.state.lock();
        if partition.domain.failure().is_none() {
            if state.healthy_since.elapsed() >= STABLE {
                state.attempts = 0;
            }
            return;
        }
        // Nothing runs in its domain any more.
        partition.let_go();
        if state.attempts >= MAX_ATTEMPTS {
            partition.answer_derivations();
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
        let Some(topology) = self.topology.try_lock() else {
            return false;
        };
        if !self
            .get(&old.key)
            .is_some_and(|current| Arc::ptr_eq(&current, old))
        {
            return false;
        }
        let Some(admitting) = old.admitting.try_write() else {
            return false;
        };
        let services = std::mem::take(&mut *old.services.lock());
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

        let Some(_topology) = self.topology.try_lock() else {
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
            for stripe in &placements.stripes {
                let Some(guard) = stripe.try_lock() else {
                    return;
                };
                stripes.push(guard);
            }
        }
        let Some(mut admitting) = old.admitting.try_write() else {
            return;
        };
        let attempt = {
            let mut state = old.recovery.state.lock();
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
        let named = Some(old.key.clone());
        let mut brought = self.whereabouts.rows(&named).0;
        brought.extend(self.routed_to(&old.key));
        let removals = self.removals.load(Ordering::Acquire);
        self.check(&brought, true);
        let (mut rows, version) = self.whereabouts.rows(&named);
        rows.extend(self.routed_to(&old.key));
        fresh.restore(rows.clone(), false);
        if let Some(error) = fresh.domain.failure() {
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
            let mut alive = self.alive.lock();
            alive.retain(|member| member.strong_count() > 0);
            alive.push(Arc::downgrade(&fresh));
        }
        self.open.insert(old.key.clone(), Arc::clone(&fresh));
        self.take_out_departed(&fresh, &rows, version);
        old.recovery.state.lock().healthy_since = Instant::now();
        drop(admitting);
        drop(stripes);
        // What was to be derived in the old one is derived here.
        for derivation in old.take_derivations() {
            fresh.derive_later(derivation);
        }
        self.check_landed(&fresh, rows, removals);
        if self
            .root
            .ensures_into(&|entity_type| self.is_partitioned(entity_type))
        {
            fresh.derive_later(Derivation::opening());
        }
        for (id, starter) in self.services.lock().iter() {
            self.start_service(&fresh, *id, Arc::clone(starter));
        }
        for watch in self.watches.lock().values() {
            let covers = match &watch.opened {
                Opened::At(key) => key.as_ref() == Some(&old.key),
                Opened::Span(_, keys) => keys.contains(&old.key),
                Opened::Everywhere => true,
            };
            if covers {
                (watch.moved)();
            }
        }
        tracing::info!(partition = %old.key, attempt, "partition rebuilt after crash");
        old.let_go();
    }
}
