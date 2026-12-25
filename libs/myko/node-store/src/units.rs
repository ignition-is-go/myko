//! Keeps the writes of one operation together until it is at its end.
//!
//! The writes of many operations arrive mixed. The entries of one operation
//! have to be in one commit, or a kill between two commits leaves half of it.
//! So its writes are held here until it ends, and then go on as one unit. The
//! others do not wait for it.
//!
//! An operation that writes a row after another one wrote it does wait for
//! that one. The writes of a row must stay in the order the server made them.
//! Two operations that each wrote a row after the other go on together. A
//! write that belongs to no operation waits as well when a row of it is held.
//!
//! A transaction counts as a row here. What says that it is at its end must
//! come after what it wrote.
//!
//! An operation that wrote nothing is held as well when it ends. What it read
//! can be of any other, so it follows all that is held then.
//!
//! What waits for an operation that does not end goes on without it once
//! [`Units::release_due`] says so. That operation can then be in two commits.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    hash::Hash,
    time::{Duration, Instant},
};

/// Writes that have to be in one commit.
#[derive(Debug)]
pub struct Unit<O, T> {
    /// The operations that are at their end with this unit.
    pub ended: Vec<O>,
    /// Those that still run, and are parted from what they write next.
    pub running: Vec<O>,
    /// In the order they arrived.
    pub items: Vec<T>,
}

/// One operation, or writes that belong to none and wait for one.
struct Held<O, K, T> {
    operation: Option<O>,
    running: bool,
    /// Each with its place among all that arrived.
    items: Vec<(u64, T)>,
    keys: HashSet<K>,
    /// Those that must go on before this, or with it.
    before: BTreeSet<u64>,
    after: BTreeSet<u64>,
    /// Since when something here is complete and waits.
    waits_since: Option<Instant>,
}

pub struct Units<O, K, T> {
    next: u64,
    arrived: u64,
    held: HashMap<u64, Held<O, K, T>>,
    by_operation: HashMap<O, u64>,
    /// Who wrote each row last, of what is held.
    by_key: HashMap<K, u64>,
}

impl<O: Copy + Eq + Hash, K: Clone + Eq + Hash, T> Units<O, K, T> {
    pub fn new() -> Self {
        Self {
            next: 0,
            arrived: 0,
            held: HashMap::new(),
            by_operation: HashMap::new(),
            by_key: HashMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    fn begin(&mut self, operation: Option<O>) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.held.insert(
            self.next,
            Held {
                operation,
                running: operation.is_some(),
                items: Vec::new(),
                keys: HashSet::new(),
                before: BTreeSet::new(),
                after: BTreeSet::new(),
                waits_since: None,
            },
        );
        if let Some(operation) = operation {
            self.by_operation.insert(operation, self.next);
        }
        self.next
    }

    /// Takes in what `operation` wrote to the rows `keys`. Gives it back when
    /// it need not wait: it belongs to no operation, and none of its rows is
    /// held.
    pub fn add(&mut self, operation: Option<O>, keys: Vec<K>, items: Vec<T>) -> Option<Vec<T>> {
        let before: BTreeSet<u64> = keys
            .iter()
            .filter_map(|key| self.by_key.get(key).copied())
            .collect();
        let known = operation.and_then(|operation| self.by_operation.get(&operation).copied());
        let into = match (known, operation, before.first()) {
            (Some(known), _, _) => known,
            (None, None, None) => return Some(items),
            // One row, and it is held: this follows its last write.
            (None, None, Some(&last)) if keys.len() == 1 => last,
            _ => self.begin(operation),
        };
        for &earlier in before.iter().filter(|&&earlier| earlier != into) {
            if let Some(held) = self.held.get_mut(&earlier) {
                held.after.insert(into);
            }
        }
        let Some(held) = self.held.get_mut(&into) else {
            return Some(items);
        };
        held.before
            .extend(before.iter().filter(|&&earlier| earlier != into));
        for item in items {
            held.items.push((self.arrived, item));
            self.arrived = self.arrived.wrapping_add(1);
        }
        if operation.is_none() {
            held.waits_since.get_or_insert_with(Instant::now);
        }
        for key in keys {
            self.by_key.insert(key.clone(), into);
            held.keys.insert(key);
        }
        None
    }

    /// The operation writes nothing more. Gives what can go on now, or `None`
    /// while it waits for an operation that still runs.
    pub fn end(&mut self, operation: O) -> Option<Unit<O, T>> {
        let Some(id) = self.by_operation.remove(&operation) else {
            // All it wrote went on before.
            return Some(Unit {
                ended: vec![operation],
                running: Vec::new(),
                items: Vec::new(),
            });
        };
        let held = self.held.get_mut(&id)?;
        held.running = false;
        held.waits_since.get_or_insert_with(Instant::now);
        if held.before.is_empty() && held.after.is_empty() {
            return Some(self.take(&BTreeSet::from([id])));
        }
        let free = self.with_freed(BTreeSet::new());
        (!free.is_empty()).then(|| self.take(&free))
    }

    /// Holds `items` until all that is held now has gone on, and `operation`
    /// with them, which is at its end and wrote nothing. Gives them back when
    /// nothing is held. `hurries` says whether they are ever due.
    pub fn follow(
        &mut self,
        operation: Option<O>,
        items: Vec<T>,
        hurries: bool,
    ) -> Option<Unit<O, T>> {
        // Those that only follow wrote nothing themselves.
        let before: BTreeSet<u64> = self
            .held
            .iter()
            .filter(|(_, held)| held.running || !held.keys.is_empty())
            .map(|(id, _)| *id)
            .collect();
        if before.is_empty() {
            return Some(Unit {
                ended: operation.into_iter().collect(),
                running: Vec::new(),
                items,
            });
        }
        let into = self.begin(None);
        for earlier in &before {
            if let Some(held) = self.held.get_mut(earlier) {
                held.after.insert(into);
            }
        }
        if let Some(held) = self.held.get_mut(&into) {
            held.operation = operation;
            held.before = before;
            held.waits_since = hurries.then(Instant::now);
            for item in items {
                held.items.push((self.arrived, item));
                self.arrived = self.arrived.wrapping_add(1);
            }
        }
        None
    }

    /// `ids`, and all that waits for nothing else once they are gone.
    fn with_freed(&self, mut ids: BTreeSet<u64>) -> BTreeSet<u64> {
        let running = self
            .held
            .iter()
            .filter(|(id, held)| held.running && !ids.contains(id));
        let blocked = self.reached(running.map(|(id, _)| *id).collect(), |held| &held.after);
        ids.extend(self.held.keys().filter(|id| !blocked.contains(id)));
        ids
    }

    /// `from`, and all that `next` leads to from there.
    fn reached(
        &self,
        mut from: Vec<u64>,
        next: impl Fn(&Held<O, K, T>) -> &BTreeSet<u64>,
    ) -> BTreeSet<u64> {
        let mut reached = BTreeSet::new();
        while let Some(id) = from.pop() {
            if reached.insert(id)
                && let Some(held) = self.held.get(&id)
            {
                from.extend(next(held));
            }
        }
        reached
    }

    /// Takes `ids` out as one unit. All they follow must be among them.
    fn take(&mut self, ids: &BTreeSet<u64>) -> Unit<O, T> {
        let mut unit = Unit {
            ended: Vec::new(),
            running: Vec::new(),
            items: Vec::new(),
        };
        let mut items = Vec::new();
        for id in ids {
            let Some(held) = self.held.remove(id) else {
                continue;
            };
            for key in &held.keys {
                if self.by_key.get(key) == Some(id) {
                    self.by_key.remove(key);
                }
            }
            for after in &held.after {
                if let Some(after) = self.held.get_mut(after) {
                    after.before.remove(id);
                }
            }
            if let Some(operation) = held.operation {
                if held.running {
                    self.by_operation.remove(&operation);
                    unit.running.push(operation);
                } else {
                    unit.ended.push(operation);
                }
            }
            items.extend(held.items);
        }
        items.sort_by_key(|(place, _)| *place);
        unit.items = items.into_iter().map(|(_, item)| item).collect();
        unit
    }

    /// Gives what holds one of `keys`, also when an operation of it runs.
    pub fn release_of(&mut self, keys: &[K]) -> Option<Unit<O, T>> {
        let holders = keys.iter().filter_map(|key| self.by_key.get(key).copied());
        let ids = self.reached(holders.collect(), |held| &held.before);
        (!ids.is_empty()).then(|| self.take(&self.with_freed(ids)))
    }

    /// Gives what `operation` wrote, which still runs, with all it follows.
    pub fn release_operation(&mut self, operation: O) -> Option<Unit<O, T>> {
        let id = *self.by_operation.get(&operation)?;
        let ids = self.reached(vec![id], |held| &held.before);
        Some(self.take(&self.with_freed(ids)))
    }

    /// Gives everything, also when an operation of it runs.
    pub fn release(&mut self) -> Option<Unit<O, T>> {
        let ids: BTreeSet<_> = self.held.keys().copied().collect();
        (!ids.is_empty()).then(|| self.take(&ids))
    }

    /// When the first of those that wait has waited for `limit`.
    pub fn due(&self, limit: Duration) -> Option<Instant> {
        self.held
            .values()
            .filter_map(|held| held.waits_since?.checked_add(limit))
            .min()
    }

    /// Gives what has waited for `limit`, with all that it follows, also when
    /// an operation of that runs.
    pub fn release_due(&mut self, limit: Duration, now: Instant) -> Option<Unit<O, T>> {
        let due = self.held.iter().filter(|(_, held)| {
            let until = held.waits_since.and_then(|since| since.checked_add(limit));
            until.is_some_and(|until| until <= now)
        });
        let ids = self.reached(due.map(|(id, _)| *id).collect(), |held| &held.before);
        (!ids.is_empty()).then(|| self.take(&self.with_freed(ids)))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]

    use super::*;

    /// Its operation, its row, and its place among the writes.
    type Item = (Option<u64>, u64, u64);

    type Test = Units<u32, char, u32>;

    fn items(unit: Option<Unit<u32, u32>>) -> (Vec<u32>, Vec<u32>) {
        let mut unit = unit.unwrap();
        unit.ended.sort_unstable();
        (unit.ended, unit.items)
    }

    #[test]
    fn an_operation_waits_for_nobody_who_wrote_other_rows() {
        let mut units = Test::new();
        assert!(units.add(Some(1), vec!['a'], vec![10]).is_none());
        assert!(units.add(Some(2), vec!['b'], vec![20]).is_none());
        assert_eq!(units.add(None, vec!['c'], vec![30]), Some(vec![30]));
        assert!(units.add(Some(1), vec!['d'], vec![11]).is_none());
        assert_eq!(items(units.end(2)), (vec![2], vec![20]));
        assert_eq!(items(units.end(1)), (vec![1], vec![10, 11]));
        assert!(units.is_empty() && units.by_key.is_empty() && units.by_operation.is_empty());
    }

    #[test]
    fn a_later_writer_of_a_row_waits_for_the_first_and_not_the_other_way() {
        let mut units = Test::new();
        units.add(Some(1), vec!['a'], vec![1]);
        units.add(Some(2), vec!['a'], vec![2]);
        units.add(Some(3), vec!['a'], vec![3]);
        assert!(units.end(2).is_none(), "the first still runs");
        assert_eq!(items(units.end(1)), (vec![1, 2], vec![1, 2]));
        assert_eq!(items(units.end(3)), (vec![3], vec![3]));
        assert!(units.is_empty() && units.by_key.is_empty());
    }

    #[test]
    fn two_that_follow_each_other_go_on_together() {
        let mut units = Test::new();
        units.add(Some(1), vec!['a'], vec![1]);
        units.add(Some(2), vec!['b'], vec![2]);
        units.add(Some(2), vec!['a'], vec![3]);
        assert!(units.add(None, vec!['b'], vec![4]).is_none());
        units.add(Some(1), vec!['b'], vec![5]);
        assert!(units.add(None, vec!['z', 'a'], vec![6]).is_none());
        assert!(units.end(2).is_none(), "the first still runs");
        assert_eq!(items(units.end(1)), (vec![1, 2], vec![1, 2, 3, 4, 5, 6]));
        assert!(units.is_empty() && units.by_key.is_empty());
    }

    #[test]
    fn what_is_released_early_leaves_the_operation_to_end() {
        let mut units = Test::new();
        units.add(Some(1), vec!['a'], vec![1]);
        units.add(Some(2), vec!['b'], vec![2]);
        assert_eq!(items(units.release_of(&['a', 'a'])), (vec![], vec![1]));
        assert!(units.release_of(&['a']).is_none());
        units.add(Some(1), vec!['c'], vec![3]);
        assert_eq!(items(units.release()), (vec![], vec![2, 3]));
        assert_eq!(items(units.end(1)), (vec![1], vec![]));
        assert_eq!(items(units.end(2)), (vec![2], vec![]));
    }

    #[test]
    fn what_is_released_takes_what_it_follows_along() {
        let mut units = Test::new();
        units.add(Some(1), vec!['a'], vec![1]);
        units.add(Some(2), vec!['a', 'b'], vec![2]);
        units.add(Some(3), vec!['c'], vec![3]);
        assert_eq!(items(units.release_of(&['b'])), (vec![], vec![1, 2]));
        assert_eq!(items(units.end(3)), (vec![3], vec![3]));
    }

    #[test]
    fn only_what_waits_for_an_operation_is_ever_due() {
        let mut units = Test::new();
        let limit = Duration::from_secs(5);
        let late = Instant::now() + Duration::from_secs(60);
        units.add(Some(1), vec!['a'], vec![1]);
        units.add(Some(3), vec!['c'], vec![3]);
        assert!(units.due(limit).is_none(), "nobody waits for a running one");
        assert!(units.release_due(limit, late).is_none());
        units.add(Some(2), vec!['a'], vec![2]);
        assert!(units.end(2).is_none());
        assert!(units.due(limit).unwrap() > Instant::now());
        assert!(units.release_due(limit, Instant::now()).is_none());
        assert_eq!(items(units.release_due(limit, late)), (vec![2], vec![1, 2]));
        assert_eq!(items(units.end(1)), (vec![1], vec![]));
        // A write of nobody that follows a running one waits too.
        units.add(None, vec!['c'], vec![4]);
        assert_eq!(items(units.release_due(limit, late)), (vec![], vec![3, 4]));
        assert!(units.is_empty() && units.by_key.is_empty());
    }

    #[test]
    fn one_that_wrote_nothing_goes_after_all_that_is_held_and_no_later() {
        let mut units = Test::new();
        assert_eq!(
            items(units.follow(Some(9), vec![], true)),
            (vec![9], vec![])
        );
        units.add(Some(1), vec!['a'], vec![1]);
        units.add(Some(2), vec!['b'], vec![2]);
        assert!(units.follow(Some(3), vec![], true).is_none());
        assert!(units.follow(None, vec![90], false).is_none());
        units.add(Some(4), vec!['c'], vec![4]);
        assert_eq!(items(units.end(2)), (vec![2], vec![2]));
        assert_eq!(items(units.end(1)), (vec![1, 3], vec![1, 90]));
        assert_eq!(items(units.end(4)), (vec![4], vec![4]));
        assert!(units.is_empty() && units.by_key.is_empty() && units.by_operation.is_empty());

        // One that hurries has the others go on without their end, and one
        // that does not goes with them.
        let limit = Duration::from_secs(5);
        let late = Instant::now() + Duration::from_secs(60);
        units.add(Some(1), vec!['a'], vec![1]);
        assert!(units.follow(None, vec![90], false).is_none());
        assert!(units.due(limit).is_none());
        assert!(units.follow(Some(3), vec![], true).is_none());
        assert_eq!(
            items(units.release_due(limit, late)),
            (vec![3], vec![1, 90])
        );
        assert!(units.is_empty());
        units.add(Some(5), vec!['a'], vec![5]);
        units.add(Some(6), vec!['b'], vec![6]);
        assert!(units.follow(Some(7), vec![], true).is_none());
        assert_eq!(items(units.release_operation(5)), (vec![], vec![5]));
        assert!(units.release_operation(5).is_none());
        assert_eq!(items(units.end(6)), (vec![6, 7], vec![6]));
        assert!(units.is_empty());
    }

    /// Whatever arrives, each write goes on once, those of a row in their
    /// order, and those of an operation in one unit.
    #[test]
    fn random_arrivals_keep_both_rules() {
        let mut state = 7_u64;
        let mut roll = |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % below
        };
        for _ in 0..2000 {
            let mut units: Units<u64, u64, Item> = Units::new();
            let mut gone: Vec<(usize, Item)> = Vec::new();
            let mut answered = Vec::new();
            let mut number = 0;
            let mut go = |unit: Unit<u64, _>, answered: &mut Vec<u64>| {
                number += 1;
                gone.extend(unit.items.into_iter().map(|item| (number, item)));
                answered.extend(unit.ended);
            };
            let mut running: Vec<u64> = (0..5).collect();
            for place in 0..40 {
                let operation = match roll(6) {
                    0 => None,
                    by => running.get(usize::try_from(by - 1).unwrap()).copied(),
                };
                if roll(5) == 0
                    && let Some(operation) = operation
                {
                    running.retain(|other| *other != operation);
                    if let Some(unit) = units.end(operation) {
                        go(unit, &mut answered);
                    }
                    continue;
                }
                let row = roll(9);
                if let Some(items) = units.add(operation, vec![row], vec![(operation, row, place)])
                {
                    go(
                        Unit {
                            ended: vec![],
                            running: vec![],
                            items,
                        },
                        &mut answered,
                    );
                }
            }
            for operation in running {
                if let Some(unit) = units.end(operation) {
                    go(unit, &mut answered);
                }
            }
            answered.sort_unstable();
            assert_eq!(answered, [0, 1, 2, 3, 4]);
            assert!(units.is_empty() && units.by_key.is_empty() && units.by_operation.is_empty());
            for (index, (unit, (operation, row, place))) in gone.iter().enumerate() {
                for (later, (by, same, after)) in gone.iter().skip(index + 1) {
                    assert!(row != same || place < after, "row {row} is out of order");
                    assert!(
                        operation.is_none() || operation != by || unit == later,
                        "{operation:?} is in two units"
                    );
                }
            }
        }
    }
}
