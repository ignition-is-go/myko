//! The one order of what a thread holds or waits for.
//!
//! A write, a removal, an undo, a delivery and a start take locks and wait
//! for other threads. Two threads that do so in different orders can wait
//! for each other for good. So there is one order, [`Place`], and every lock
//! and wait of the server has its place in it. A thread takes a place only
//! after every place that it holds.
//!
//! A lock gets its place by its type, [`Ordered`], and a wait says its place
//! with [`wait`]. A debug build, and a build with the feature `order-check`,
//! keeps the places that each thread holds. It panics when a thread takes a
//! place that comes before one it holds, and names both and where they were
//! taken. That happens on the first run of the path, whether or not another
//! thread is there to wait. A release build keeps nothing and checks nothing.
//!
//! A place that cannot follow the order is a fault of that place. Change the
//! place and not the order.

use std::ops::{Deref, DerefMut};

/// What a thread holds or waits for, first to last.
///
/// The waits come first. Work that a thread gives to another thread and then
/// waits for counts as held by the waiter: the other thread takes the places
/// from [`Place::AccessGate`] on, so the waiter holds none of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Place {
    /// The wait for an answer that another thread builds. That thread can
    /// wait at any place below, so whoever waits for it holds nothing. A
    /// build that waits for a build of the waiter is found by the gates
    /// themselves, see `server/compute_gate.rs`.
    Answer,
    /// The wait for the thread of a partition until it has applied what was
    /// sent to it, and the wait for a write that a writer did not wait for.
    Room,
    /// The turn of a partition's queue. Whoever runs the queue holds it, and
    /// who comes meanwhile waits for it.
    Turn,
    /// Root's delivery. The thread that closes its first batch of root, or
    /// flushes root, runs what every thread wrote, and waits for the pool
    /// when the wave is wide. A callback there can write.
    Delivery,
    /// The wait for a disk or a database.
    Disk,
    /// The edits of the policy of a server, one at a time, and then the
    /// commit of one to its storage.
    Policy,
    /// The access gate, one for a server.
    AccessGate,
    /// The transaction gate of root.
    Transactions,
    /// The graph authority of root.
    Authority,
    /// The topology of the partitions, when a shared write opens or closes
    /// one or moves rows between them.
    Topology,
    /// The list of the services that run in each partition.
    Services,
    /// The subscriptions that follow where a hook places them.
    Watches,
    /// Whether a partition still admits writes. A close takes it alone and
    /// waits for the writes that were let in. A write only reads it, and a
    /// reader waits for nobody who waits.
    Admitting,
    /// The transaction gate of a partition. An undo takes several, by key.
    PartitionTransactions,
    /// The graph authority of a partition.
    PartitionAuthority,
    /// The stripes of routed rows, by rising index.
    Stripes,
    /// The arrivals, when a row is new in a partition.
    Arrivals,
    /// The rows, by rising index. Every partition uses root's.
    Rows,
    /// The turn of the callbacks of one related watch.
    Watch,
    /// The step, around the calls that change the stores.
    Step,
    /// What is short and takes nothing else: the writes on their way to a
    /// partition, its queue, the state of its sequencer, its services, the
    /// partitions that are alive, the rows that wait for one, a writer's
    /// pending writes.
    Short,
}

/// How many of a place one thread can hold.
#[cfg(any(debug_assertions, feature = "order-check"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// One.
    One,
    /// Several, each after those with a lower number.
    Rising,
    /// As [`Rule::Rising`], and a thread takes again what it holds.
    Again,
}

#[cfg(any(debug_assertions, feature = "order-check"))]
impl Place {
    const fn rule(self) -> Rule {
        match self {
            Self::Policy | Self::PartitionTransactions | Self::Rows => Rule::Rising,
            Self::Topology | Self::Stripes | Self::Watch => Rule::Again,
            _ => Rule::One,
        }
    }
}

#[cfg(any(debug_assertions, feature = "order-check"))]
mod held {
    use std::{cell::RefCell, panic::Location};

    use super::{Place, Rule};

    #[derive(Clone, Copy)]
    struct Mark {
        id: u64,
        place: Place,
        nth: usize,
        at: &'static Location<'static>,
    }

    thread_local! {
        /// What this thread holds, and the number of its next mark.
        static HELD: RefCell<(Vec<Mark>, u64)> = const { RefCell::new((Vec::new(), 0)) };
        /// The mark of root's delivery, while this thread runs a callback of
        /// it and has taken a place there.
        static DELIVERS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    }

    /// A callback of root's delivery holds [`Place::Delivery`], on the thread
    /// that closed the batch and on a thread of the pool alike. Nobody tells
    /// when a delivery begins, so it is marked when a callback first takes a
    /// place, against what the thread held before. A lock that is held
    /// while a bare write is delivered is found so. A process knows that it
    /// delivers once it has a partition, so a server without one is checked
    /// at [`super::batch`] alone.
    fn see_delivery(at: &'static Location<'static>) {
        let delivers = hyphae::scheduler::Domain::propagating().is_some_and(|wave| wave.is_root());
        let marked = DELIVERS.try_with(std::cell::Cell::get).ok().flatten();
        match (delivers, marked) {
            (true, None) => {
                check_against(Place::Delivery, 0, at);
                let id = push(Place::Delivery, 0, at);
                let _ended = DELIVERS.try_with(|mark| mark.set(Some(id)));
            }
            (false, Some(id)) => {
                pop(id);
                let _ended = DELIVERS.try_with(|mark| mark.set(None));
            }
            (true, Some(_)) | (false, None) => {}
        }
    }

    /// The first held place that `place` must not follow.
    fn against(held: &[Mark], place: Place, nth: usize) -> Option<Mark> {
        let again = place.rule() == Rule::Again
            && held
                .iter()
                .any(|mark| mark.place == place && mark.nth == nth);
        if again {
            return None;
        }
        held.iter().copied().find(|mark| {
            mark.place > place
                || mark.place == place && (place.rule() == Rule::One || mark.nth >= nth)
        })
    }

    pub(super) fn check(place: Place, nth: usize, at: &'static Location<'static>) {
        // A place that unwinding takes is let through: a second panic would
        // end the process and hide the first.
        if std::thread::panicking() {
            return;
        }
        see_delivery(at);
        check_against(place, nth, at);
    }

    /// Marks `place` as held without a check of its own, see [`super::hold`].
    pub(super) fn hold(place: Place, at: &'static Location<'static>) -> u64 {
        if !std::thread::panicking() {
            see_delivery(at);
        }
        push(place, 0, at)
    }

    fn check_against(place: Place, nth: usize, at: &'static Location<'static>) {
        let found = HELD
            .try_with(|held| against(&held.borrow().0, place, nth))
            .ok()
            .flatten();
        if let Some(mark) = found {
            panic!(
                "order of places: {place:?} is taken at {at} while {:?}, taken at {}, is held. \
                 {place:?} does not come after {:?} in store/order.rs",
                mark.place, mark.at, mark.place,
            );
        }
    }

    pub(super) fn push(place: Place, nth: usize, at: &'static Location<'static>) -> u64 {
        HELD.try_with(|held| {
            let mut held = held.borrow_mut();
            held.1 = held.1.wrapping_add(1);
            let id = held.1;
            held.0.push(Mark { id, place, nth, at });
            id
        })
        .unwrap_or(0)
    }

    pub(super) fn pop(id: u64) {
        // A thread that ends has no marks left to take away.
        let _ended = HELD.try_with(|held| {
            let marks = &mut held.borrow_mut().0;
            if let Some(index) = marks.iter().rposition(|mark| mark.id == id) {
                marks.remove(index);
            }
        });
    }

    /// Runs `during` without the mark `id`, and marks the place again after.
    pub(super) fn without<T>(id: &mut u64, during: impl FnOnce() -> T) -> T {
        let lifted = HELD
            .try_with(|held| {
                let marks = &mut held.borrow_mut().0;
                let index = marks.iter().rposition(|mark| mark.id == *id)?;
                Some(marks.remove(index))
            })
            .ok()
            .flatten();
        let done = during();
        if let Some(mark) = lifted {
            *id = push(mark.place, mark.nth, mark.at);
        }
        done
    }

    pub(super) fn holds(place: Place) -> bool {
        HELD.try_with(|held| held.borrow().0.iter().any(|mark| mark.place == place))
            .unwrap_or(false)
    }
}

/// A place that the thread holds until this is dropped.
#[must_use = "the place is held until this is dropped"]
pub struct Taken {
    #[cfg(any(debug_assertions, feature = "order-check"))]
    id: u64,
    /// It belongs to the thread that took it.
    _here: std::marker::PhantomData<*const ()>,
}

#[cfg(any(debug_assertions, feature = "order-check"))]
impl Drop for Taken {
    fn drop(&mut self) {
        held::pop(self.id);
    }
}

/// Takes `place`, of which the thread holds none.
#[inline]
#[track_caller]
pub fn take(place: Place) -> Taken {
    take_nth(place, 0)
}

/// Takes the lock number `nth` of `place`.
#[inline]
#[track_caller]
#[cfg_attr(
    not(any(debug_assertions, feature = "order-check")),
    allow(unused_variables, reason = "a release build keeps nothing")
)]
pub fn take_nth(place: Place, nth: usize) -> Taken {
    #[cfg(any(debug_assertions, feature = "order-check"))]
    {
        let at = std::panic::Location::caller();
        held::check(place, nth, at);
        Taken {
            id: held::push(place, nth, at),
            _here: std::marker::PhantomData,
        }
    }
    #[cfg(not(any(debug_assertions, feature = "order-check")))]
    Taken {
        _here: std::marker::PhantomData,
    }
}

/// Holds `place` without having waited for it: a lock that was only tried,
/// or a read that waits for nobody who waits. What the thread takes next is
/// still held against it.
#[inline]
#[track_caller]
#[cfg_attr(
    not(any(debug_assertions, feature = "order-check")),
    allow(unused_variables, reason = "a release build keeps nothing")
)]
pub fn hold(place: Place) -> Taken {
    #[cfg(any(debug_assertions, feature = "order-check"))]
    {
        Taken {
            id: held::hold(place, std::panic::Location::caller()),
            _here: std::marker::PhantomData,
        }
    }
    #[cfg(not(any(debug_assertions, feature = "order-check")))]
    Taken {
        _here: std::marker::PhantomData,
    }
}

/// Says that the thread is about to wait at `place` for another thread. It
/// holds nothing that comes after.
#[inline]
#[track_caller]
#[cfg_attr(
    not(any(debug_assertions, feature = "order-check")),
    allow(unused_variables, reason = "a release build checks nothing")
)]
pub fn wait(place: Place) {
    #[cfg(any(debug_assertions, feature = "order-check"))]
    held::check(place, 0, std::panic::Location::caller());
}

/// Whether the thread holds `place`. Always `false` in a build that keeps
/// nothing, so it is for assertions only.
#[inline]
#[must_use]
#[cfg_attr(
    not(any(debug_assertions, feature = "order-check")),
    allow(unused_variables, reason = "a release build keeps nothing")
)]
pub fn holds(place: Place) -> bool {
    #[cfg(any(debug_assertions, feature = "order-check"))]
    {
        held::holds(place)
    }
    #[cfg(not(any(debug_assertions, feature = "order-check")))]
    false
}

/// `hyphae::batch` for code that takes places. The batch of root that a
/// thread closes first delivers, so it is a wait at [`Place::Delivery`].
#[inline]
#[track_caller]
pub fn batch<T>(work: impl FnOnce() -> T) -> T {
    #[cfg(any(debug_assertions, feature = "order-check"))]
    {
        use hyphae::scheduler::Domain;
        let at = std::panic::Location::caller();
        let delivers = Domain::current().is_root()
            && !Domain::root().holds_open_batch()
            && Domain::propagating().is_none();
        hyphae::batch(|| {
            let done = work();
            if delivers {
                held::check(Place::Delivery, 0, at);
            }
            done
        })
    }
    #[cfg(not(any(debug_assertions, feature = "order-check")))]
    hyphae::batch(work)
}

/// A lock with its place. It is taken through [`Ordered::take`] and in no
/// other way.
pub struct Ordered<L> {
    #[cfg(any(debug_assertions, feature = "order-check"))]
    place: Place,
    lock: L,
}

impl<L> Ordered<L> {
    #[cfg_attr(
        not(any(debug_assertions, feature = "order-check")),
        allow(unused_variables, reason = "a release build keeps nothing")
    )]
    pub const fn new(place: Place, lock: L) -> Self {
        Self {
            #[cfg(any(debug_assertions, feature = "order-check"))]
            place,
            lock,
        }
    }

    /// Takes the lock with `how`, which can wait.
    #[inline]
    #[track_caller]
    pub fn take<'a, G>(&'a self, how: impl FnOnce(&'a L) -> G) -> Kept<G> {
        self.take_nth(0, how)
    }

    /// [`Self::take`] for lock number `nth` of its place.
    #[inline]
    #[track_caller]
    #[cfg_attr(
        not(any(debug_assertions, feature = "order-check")),
        allow(unused_variables, reason = "a release build keeps nothing")
    )]
    pub fn take_nth<'a, G>(&'a self, nth: usize, how: impl FnOnce(&'a L) -> G) -> Kept<G> {
        #[cfg(any(debug_assertions, feature = "order-check"))]
        let taken = take_nth(self.place, nth);
        #[cfg(not(any(debug_assertions, feature = "order-check")))]
        let taken = Taken {
            _here: std::marker::PhantomData,
        };
        Kept {
            guard: how(&self.lock),
            _taken: taken,
        }
    }

    /// Takes the lock with `how`, which waits for nobody who waits, see
    /// [`hold`].
    #[inline]
    #[track_caller]
    pub fn hold<'a, G>(&'a self, how: impl FnOnce(&'a L) -> G) -> Kept<G> {
        #[cfg(any(debug_assertions, feature = "order-check"))]
        let taken = hold(self.place);
        #[cfg(not(any(debug_assertions, feature = "order-check")))]
        let taken = Taken {
            _here: std::marker::PhantomData,
        };
        Kept {
            guard: how(&self.lock),
            _taken: taken,
        }
    }

    /// Takes the lock with `how`, which can wait and can fail. Nothing is held
    /// when it fails.
    ///
    /// # Errors
    /// What `how` gives.
    #[inline]
    #[track_caller]
    #[cfg_attr(
        not(any(debug_assertions, feature = "order-check")),
        allow(unused_variables, reason = "a release build keeps nothing")
    )]
    pub fn take_or<'a, G, E>(
        &'a self,
        nth: usize,
        how: impl FnOnce(&'a L) -> Result<G, E>,
    ) -> Result<Kept<G>, E> {
        #[cfg(any(debug_assertions, feature = "order-check"))]
        let taken = take_nth(self.place, nth);
        #[cfg(not(any(debug_assertions, feature = "order-check")))]
        let taken = Taken {
            _here: std::marker::PhantomData,
        };
        Ok(Kept {
            guard: how(&self.lock)?,
            _taken: taken,
        })
    }

    /// Tries the lock with `how`, which does not wait.
    #[inline]
    #[track_caller]
    pub fn try_hold<'a, G>(&'a self, how: impl FnOnce(&'a L) -> Option<G>) -> Option<Kept<G>> {
        let guard = how(&self.lock)?;
        #[cfg(any(debug_assertions, feature = "order-check"))]
        let taken = hold(self.place);
        #[cfg(not(any(debug_assertions, feature = "order-check")))]
        let taken = Taken {
            _here: std::marker::PhantomData,
        };
        Some(Kept {
            guard,
            _taken: taken,
        })
    }
}

/// The guard of a [`Ordered`] lock. The lock is let go first, then the place.
#[must_use = "the lock is let go when this is dropped"]
pub struct Kept<G> {
    guard: G,
    _taken: Taken,
}

impl<G> Kept<G> {
    /// Runs `during`, which lets the lock go and takes it again before it
    /// returns, as a wait at a condition variable does. The place is not held
    /// meanwhile.
    #[inline]
    pub fn let_go<T>(&mut self, during: impl FnOnce(&mut G) -> T) -> T {
        #[cfg(any(debug_assertions, feature = "order-check"))]
        {
            let guard = &mut self.guard;
            held::without(&mut self._taken.id, || during(guard))
        }
        #[cfg(not(any(debug_assertions, feature = "order-check")))]
        during(&mut self.guard)
    }
}

impl<G: Deref> Deref for Kept<G> {
    type Target = G::Target;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<G: DerefMut> DerefMut for Kept<G> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

#[cfg(test)]
mod tests {
    use super::{Ordered, Place, batch, hold, take, take_nth, wait};

    fn stops(work: impl FnOnce()) -> Option<String> {
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).err()?;
        stopped.downcast_ref::<String>().cloned()
    }

    #[test]
    fn a_place_is_taken_after_those_that_are_held() {
        let _gate = take(Place::AccessGate);
        let _gate_of_root = take(Place::Transactions);
        let _rows = take_nth(Place::Rows, 3);
        let _more_rows = take_nth(Place::Rows, 7);
        let _step = take(Place::Step);
    }

    #[test]
    fn a_place_before_a_held_one_stops_and_names_both() {
        let gate_of_root = take(Place::Transactions);
        let said = stops(|| drop(take(Place::AccessGate))).unwrap_or_default();
        assert!(said.contains("AccessGate is taken at"), "{said}");
        assert!(said.contains("while Transactions, taken at"), "{said}");
        assert!(said.contains("order.rs"), "{said}");
        drop(gate_of_root);
        drop(take(Place::AccessGate));
    }

    #[test]
    fn one_of_a_place_and_rising_numbers() {
        let authority = take(Place::Authority);
        assert!(stops(|| drop(take(Place::Authority))).is_some());
        drop(authority);
        let _row = take_nth(Place::Rows, 4);
        assert!(stops(|| drop(take_nth(Place::Rows, 4))).is_some());
        assert!(stops(|| drop(take_nth(Place::Rows, 2))).is_some());
    }

    #[test]
    fn a_thread_takes_again_what_it_holds() {
        let _topology = take(Place::Topology);
        let _stripe = take_nth(Place::Stripes, 9);
        let _rows = take_nth(Place::Rows, 1);
        drop(take(Place::Topology));
        drop(take_nth(Place::Stripes, 9));
        assert!(stops(|| drop(take_nth(Place::Stripes, 2))).is_some());
    }

    #[test]
    fn a_wait_holds_nothing_that_comes_after() {
        wait(Place::Room);
        let turn = take(Place::Turn);
        wait(Place::Delivery);
        assert!(stops(|| wait(Place::Room)).is_some());
        drop(turn);
        let _gate = take(Place::AccessGate);
        assert!(stops(|| wait(Place::Room)).is_some());
        assert!(stops(|| wait(Place::Disk)).is_some());
    }

    #[test]
    fn what_was_not_waited_for_is_held_against_what_comes_next() {
        let _rows = take_nth(Place::Rows, 0);
        let admitting = hold(Place::Admitting);
        assert!(stops(|| drop(take(Place::Topology))).is_some());
        drop(admitting);
    }

    #[test]
    fn the_first_batch_of_root_delivers_and_holds_nothing() {
        batch(|| batch(|| ()));
        let gate = Ordered::new(Place::AccessGate, parking_lot::Mutex::new(()));
        batch(|| drop(gate.take(parking_lot::Mutex::lock)));
        let held = gate.take(parking_lot::Mutex::lock);
        let said = stops(|| batch(|| ())).unwrap_or_default();
        assert!(said.contains("Delivery is taken at"), "{said}");
        drop(held);
    }

    #[test]
    fn a_callback_of_roots_delivery_holds_the_delivery() {
        use hyphae::{Mutable as _, Watchable as _, scheduler::Domain};

        // A thread knows that it delivers once there is a second domain.
        let _partition = Domain::child();
        let cell = hyphae::Cell::new(0_u64);
        let _guard = cell.subscribe(|_| {
            // Any place after the delivery.
            drop(take(Place::Rows));
            // A wait for a partition is not one.
            if Domain::propagating().is_some() {
                assert!(stops(|| wait(Place::Room)).is_some());
            }
        });
        cell.set(1);
        // The delivery is over, and so is its mark.
        wait(Place::Room);
        // A bare write is delivered where it is made. A lock that is held
        // there is held by the delivery.
        let gate = take(Place::AccessGate);
        let said = stops(|| cell.set(2)).unwrap_or_default();
        assert!(said.contains("Delivery is taken at"), "{said}");
        drop(gate);
    }

    #[test]
    fn a_guard_that_is_dropped_out_of_turn_lets_its_place_go() {
        let gate = take(Place::AccessGate);
        let rows = take_nth(Place::Rows, 0);
        drop(gate);
        assert!(stops(|| drop(take(Place::Transactions))).is_some());
        drop(rows);
        drop(take(Place::Transactions));
    }
}
