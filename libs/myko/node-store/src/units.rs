//! Keeps the writes of one operation together until it is at its end.
//!
//! The writes of many operations arrive mixed. The entries of one operation
//! have to be in one commit, or a kill between two commits leaves half of it.
//! So its writes are held here until it ends, and then go on as one unit.
//!
//! An operation follows another one that wrote a row before it, and one that
//! wrote something it can have read. It goes on with that one or after it. Two
//! that follow each other go on together. Nobody else waits for them. A write
//! that belongs to no operation waits as well when a row of it is held.
//!
//! A transaction counts as a row here. What says that it is at its end must
//! come after what it wrote.
//!
//! Nothing here ever parts an operation. Only its author can, by
//! [`Units::stands`]. What it wrote before that is a whole of its own.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    hash::Hash,
};

/// Writes that have to be in one commit.
#[derive(Debug)]
pub struct Unit<O, T> {
    /// The operations that are at their end with this unit.
    pub ended: Vec<O>,
    /// Those of which a part that stands on its own is in this unit.
    pub parts: Vec<O>,
    /// In the order they arrived.
    pub items: Vec<T>,
}

/// What an operation rests on, besides the rows it wrote.
#[derive(Debug)]
pub struct Rests<K, G> {
    /// Everything.
    pub everything: bool,
    /// The last write of each of these.
    pub keys: Vec<K>,
    /// Every write in one of these groups.
    pub groups: Vec<G>,
}

/// One operation, a part of one, or writes that belong to none and wait for
/// one.
struct Held<O, K, G, T> {
    operation: Option<O>,
    /// The operation this is a part of, which stands on its own.
    part_of: Option<O>,
    running: bool,
    /// Each with its place among all that arrived.
    items: Vec<(u64, T)>,
    keys: HashSet<K>,
    groups: HashSet<G>,
    /// Those that must go on before this, or with it.
    before: BTreeSet<u64>,
    after: BTreeSet<u64>,
}

pub struct Units<O, K, G, T> {
    next: u64,
    arrived: u64,
    held: HashMap<u64, Held<O, K, G, T>>,
    by_operation: HashMap<O, u64>,
    /// The last part of each operation that has one.
    last_part: HashMap<O, u64>,
    /// Who wrote each row last, of what is held.
    by_key: HashMap<K, u64>,
    /// All that wrote in each group, of what is held.
    by_group: HashMap<G, BTreeSet<u64>>,
}

impl<O: Copy + Eq + Hash, K: Clone + Eq + Hash, G: Clone + Eq + Hash, T> Units<O, K, G, T> {
    pub fn new() -> Self {
        Self {
            next: 0,
            arrived: 0,
            held: HashMap::new(),
            by_operation: HashMap::new(),
            last_part: HashMap::new(),
            by_key: HashMap::new(),
            by_group: HashMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    fn begin(&mut self, operation: Option<O>) -> u64 {
        self.next = self.next.wrapping_add(1);
        let id = self.next;
        self.held.insert(
            id,
            Held {
                operation,
                part_of: None,
                running: operation.is_some(),
                items: Vec::new(),
                keys: HashSet::new(),
                groups: HashSet::new(),
                before: BTreeSet::new(),
                after: BTreeSet::new(),
            },
        );
        if let Some(operation) = operation {
            self.by_operation.insert(operation, id);
            let last_part = self.last_part.get(&operation).copied();
            self.follow(id, last_part);
        }
        id
    }

    /// Has `id` go on with or after each of `earlier` that is held.
    fn follow(&mut self, id: u64, earlier: impl IntoIterator<Item = u64>) {
        for earlier in earlier {
            if earlier != id
                && let Some(held) = self.held.get_mut(&earlier)
            {
                held.after.insert(id);
                if let Some(held) = self.held.get_mut(&id) {
                    held.before.insert(earlier);
                }
            }
        }
    }

    /// Takes in what `operation` wrote to the rows `keys`, which are in
    /// `groups`. Gives it back when it need not wait: it belongs to no
    /// operation, and none of its rows is held.
    pub fn add(
        &mut self,
        operation: Option<O>,
        keys: Vec<K>,
        groups: Vec<G>,
        items: Vec<T>,
    ) -> Option<Vec<T>> {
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
        self.follow(into, before);
        let Some(held) = self.held.get_mut(&into) else {
            return Some(items);
        };
        for item in items {
            held.items.push((self.arrived, item));
            self.arrived = self.arrived.wrapping_add(1);
        }
        for key in keys {
            self.by_key.insert(key.clone(), into);
            held.keys.insert(key);
        }
        for group in groups {
            if held.groups.insert(group.clone()) {
                self.by_group.entry(group).or_default().insert(into);
            }
        }
        None
    }

    /// Who holds something that `rests` names, except readers.
    fn named(&self, rests: &Rests<K, G>) -> BTreeSet<u64> {
        if rests.everything {
            // Those that only read wrote nothing that one could see.
            let wrote = self.held.iter().filter(|(_, held)| !held.keys.is_empty());
            return wrote.map(|(id, _)| *id).collect();
        }
        let rows = rests.keys.iter().filter_map(|key| self.by_key.get(key));
        let groups = rests.groups.iter().filter_map(|key| self.by_group.get(key));
        rows.chain(groups.flatten()).copied().collect()
    }

    /// Whether `operation` still runs and wrote something that `rests` names.
    pub fn is_named(&self, operation: O, rests: &Rests<K, G>) -> bool {
        let id = self.by_operation.get(&operation);
        id.is_some_and(|id| self.named(rests).contains(id))
    }

    /// The operation writes nothing more, and rests on `rests`. Gives what can
    /// go on now, or `None` while it waits for an operation that still runs.
    /// One that wrote nothing waits as well. Nothing here makes it wait for
    /// `except`.
    pub fn end(
        &mut self,
        operation: O,
        rests: &Rests<K, G>,
        except: Option<O>,
    ) -> Option<Unit<O, T>> {
        let mut before = self.named(rests);
        if let Some(except) = except.and_then(|except| self.by_operation.get(&except)) {
            before.remove(except);
        }
        let id = if let Some(id) = self.by_operation.remove(&operation) {
            id
        } else {
            before.extend(self.last_part.get(&operation));
            before.retain(|earlier| self.held.contains_key(earlier));
            if before.is_empty() {
                self.last_part.remove(&operation);
                return Some(Unit {
                    ended: vec![operation],
                    parts: Vec::new(),
                    items: Vec::new(),
                });
            }
            let id = self.begin(None);
            if let Some(held) = self.held.get_mut(&id) {
                held.operation = Some(operation);
            }
            id
        };
        self.last_part.remove(&operation);
        self.complete(id, before)
    }

    /// What `operation` wrote so far is a whole of its own, which rests on
    /// `rests`. What it writes from now on goes on after it. Gives what can go
    /// on now.
    pub fn stands(&mut self, operation: O, rests: &Rests<K, G>) -> Option<Unit<O, T>> {
        let before = self.named(rests);
        let id = self.by_operation.remove(&operation)?;
        self.last_part.insert(operation, id);
        if let Some(held) = self.held.get_mut(&id) {
            held.operation = None;
            held.part_of = Some(operation);
        }
        self.complete(id, before)
    }

    /// Nothing more comes to `id`, which rests on `before`.
    fn complete(&mut self, id: u64, before: BTreeSet<u64>) -> Option<Unit<O, T>> {
        self.follow(id, before);
        let held = self.held.get_mut(&id)?;
        held.running = false;
        if held.before.is_empty() && held.after.is_empty() {
            return Some(self.take(&BTreeSet::from([id])));
        }
        let along = self.reached(vec![id], |held| &held.before);
        if along.iter().any(|id| self.runs(*id)) {
            return None;
        }
        // All that follows them and nobody else goes along.
        let with_them = self.reached(along.into_iter().collect(), |held| &held.after);
        let stay = with_them.iter().filter(|id| {
            let waits_for_others = |held: &Held<O, K, G, T>| {
                held.running || held.before.iter().any(|id| !with_them.contains(id))
            };
            self.held.get(id).is_some_and(waits_for_others)
        });
        let stay = self.reached(stay.copied().collect(), |held| &held.after);
        Some(self.take(&with_them.difference(&stay).copied().collect()))
    }

    fn runs(&self, id: u64) -> bool {
        self.held.get(&id).is_some_and(|held| held.running)
    }

    /// `from`, and all that `next` leads to from there.
    fn reached(
        &self,
        mut from: Vec<u64>,
        next: impl Fn(&Held<O, K, G, T>) -> &BTreeSet<u64>,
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

    /// The operations that still run and that `operation`, which is at its end
    /// and held, waits for.
    pub fn running_before(&self, operation: O) -> Vec<O> {
        let its = |held: &Held<O, K, G, T>| !held.running && held.operation == Some(operation);
        let id = self.held.iter().find(|(_, held)| its(held));
        let Some((id, _)) = id else {
            return Vec::new();
        };
        let along = self.reached(vec![*id], |held| &held.before);
        let running = along.iter().filter_map(|id| self.held.get(id));
        running
            .filter(|held| held.running)
            .filter_map(|held| held.operation)
            .collect()
    }

    /// All that is held is written to these rows, except for what `operation`
    /// waits for.
    pub fn keys_not_before(&self, operation: O) -> impl Iterator<Item = &K> {
        let its = |held: &Held<O, K, G, T>| held.operation == Some(operation);
        let id = self.held.iter().find(|(_, held)| its(held));
        let along = id.map_or_else(BTreeSet::new, |(id, _)| {
            self.reached(vec![*id], |held| &held.before)
        });
        let others = self.held.iter().filter(move |(id, _)| !along.contains(id));
        others.flat_map(|(_, held)| &held.keys)
    }

    /// Takes `ids` out as one unit. All they follow must be among them.
    fn take(&mut self, ids: &BTreeSet<u64>) -> Unit<O, T> {
        let mut unit = Unit {
            ended: Vec::new(),
            parts: Vec::new(),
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
            for group in &held.groups {
                if let Some(all) = self.by_group.get_mut(group) {
                    all.remove(id);
                    if all.is_empty() {
                        self.by_group.remove(group);
                    }
                }
            }
            for after in &held.after {
                if let Some(after) = self.held.get_mut(after) {
                    after.before.remove(id);
                }
            }
            unit.ended.extend(held.operation);
            unit.parts.extend(held.part_of);
            items.extend(held.items);
        }
        items.sort_by_key(|(place, _)| *place);
        unit.items = items.into_iter().map(|(_, item)| item).collect();
        unit
    }

    /// Takes out all that is left, also what still runs. None of it is to be
    /// stored.
    pub fn give_up(&mut self) -> Unit<O, T> {
        self.by_operation.clear();
        self.last_part.clear();
        self.take(&self.held.keys().copied().collect())
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects
    )]

    use super::*;

    type Test = Units<u32, char, bool, u32>;

    fn items(unit: Option<Unit<u32, u32>>) -> (Vec<u32>, Vec<u32>) {
        let mut unit = unit.unwrap();
        unit.ended.sort_unstable();
        (unit.ended, unit.items)
    }

    /// Rows with an upper-case name are in the group `true`.
    fn write(units: &mut Test, operation: Option<u32>, keys: &str, item: u32) -> bool {
        let groups = keys.chars().map(char::is_uppercase).collect();
        units
            .add(operation, keys.chars().collect(), groups, vec![item])
            .is_none()
    }

    fn rests(keys: &str) -> Rests<char, bool> {
        Rests {
            everything: false,
            keys: keys.chars().collect(),
            groups: Vec::new(),
        }
    }

    fn end(units: &mut Test, operation: u32, read: &str) -> Option<Unit<u32, u32>> {
        units.end(operation, &rests(read), None)
    }

    fn assert_empty(units: &Test) {
        assert!(units.is_empty() && units.by_key.is_empty() && units.by_group.is_empty());
        assert!(units.by_operation.is_empty() && units.last_part.is_empty());
    }

    #[test]
    fn an_operation_waits_for_nobody_whose_rows_it_did_not_see() {
        let mut units = Test::new();
        assert!(write(&mut units, Some(1), "a", 10));
        assert!(write(&mut units, Some(2), "b", 20));
        assert!(!write(&mut units, None, "c", 30));
        assert!(write(&mut units, Some(1), "d", 11));
        assert_eq!(items(end(&mut units, 2, "c")), (vec![2], vec![20]));
        assert_eq!(items(end(&mut units, 7, "bz")), (vec![7], vec![]));
        assert_eq!(items(end(&mut units, 1, "")), (vec![1], vec![10, 11]));
        assert_empty(&units);
    }

    #[test]
    fn one_that_wrote_or_read_the_row_waits_for_its_writer_and_not_the_other_way() {
        let mut units = Test::new();
        write(&mut units, Some(1), "a", 1);
        write(&mut units, Some(2), "a", 2);
        write(&mut units, Some(3), "a", 3);
        write(&mut units, Some(4), "b", 4);
        assert!(end(&mut units, 2, "").is_none(), "the first still runs");
        assert!(end(&mut units, 4, "a").is_none(), "it read what 3 wrote");
        assert!(end(&mut units, 5, "b").is_none(), "and 5 what 4 wrote");
        assert_eq!(units.running_before(2), [1]);
        let mut before = units.running_before(5);
        before.sort_unstable();
        assert_eq!(before, [1, 3]);
        assert_eq!(items(end(&mut units, 1, "")), (vec![1, 2], vec![1, 2]));
        assert_eq!(items(end(&mut units, 3, "")), (vec![3, 4, 5], vec![3, 4]));
        assert_empty(&units);
    }

    #[test]
    fn a_group_is_every_row_of_it_and_everything_is_all_that_was_written() {
        let mut units = Test::new();
        write(&mut units, Some(1), "A", 1);
        write(&mut units, Some(2), "B", 2);
        write(&mut units, Some(3), "c", 3);
        let mut upper = rests("");
        upper.groups.push(true);
        assert!(units.end(4, &upper, None).is_none());
        let mut all = rests("");
        all.everything = true;
        assert!(units.end(5, &all, None).is_none());
        assert_eq!(items(end(&mut units, 1, "")), (vec![1], vec![1]));
        assert_eq!(items(end(&mut units, 2, "")), (vec![2, 4], vec![2]));
        assert_eq!(items(end(&mut units, 3, "")), (vec![3, 5], vec![3]));
        assert_empty(&units);
    }

    #[test]
    fn two_that_follow_each_other_go_on_together() {
        let mut units = Test::new();
        write(&mut units, Some(1), "a", 1);
        write(&mut units, Some(2), "b", 2);
        assert!(end(&mut units, 1, "b").is_none());
        assert!(write(&mut units, None, "b", 3));
        assert!(write(&mut units, None, "za", 4));
        assert_eq!(
            items(end(&mut units, 2, "a")),
            (vec![1, 2], vec![1, 2, 3, 4])
        );
        assert_empty(&units);
    }

    #[test]
    fn a_part_that_stands_goes_on_alone_and_the_next_one_after_it() {
        let mut units = Test::new();
        write(&mut units, Some(1), "a", 1);
        let unit = units.stands(1, &rests("")).unwrap();
        assert_eq!(
            (unit.parts, unit.ended, unit.items),
            (vec![1], vec![], vec![1])
        );
        assert!(units.stands(1, &rests("")).is_none(), "nothing is new");
        write(&mut units, Some(2), "b", 2);
        write(&mut units, Some(1), "c", 3);
        assert!(units.stands(1, &rests("b")).is_none(), "2 still runs");
        write(&mut units, Some(1), "d", 4);
        assert!(end(&mut units, 1, "").is_none(), "its part waits");
        let unit = end(&mut units, 2, "").unwrap();
        assert_eq!((unit.parts, unit.items), (vec![1], vec![2, 3, 4]));
        write(&mut units, Some(3), "a", 5);
        write(&mut units, Some(4), "b", 6);
        assert!(units.stands(3, &rests("b")).is_none());
        assert!(end(&mut units, 3, "").is_none(), "it wrote nothing since");
        assert_eq!(items(end(&mut units, 4, "")), (vec![3, 4], vec![5, 6]));
        assert_empty(&units);
    }

    #[test]
    fn who_asks_does_not_wait_for_itself_and_hears_what_else_is_held() {
        let mut units = Test::new();
        write(&mut units, Some(1), "a", 1);
        write(&mut units, Some(2), "b", 2);
        write(&mut units, Some(3), "c", 3);
        assert!(units.is_named(1, &rests("a")) && !units.is_named(1, &rests("b")));
        assert!(units.end(9, &rests("ab"), Some(1)).is_none());
        let mut others: Vec<_> = units.keys_not_before(9).copied().collect();
        others.sort_unstable();
        assert_eq!(others, ['a', 'c']);
        assert_eq!(items(end(&mut units, 2, "")), (vec![2, 9], vec![2]));
        assert_eq!(units.give_up().items, [1, 3]);
        assert_empty(&units);
    }

    /// Its operation with the number of the part, its row, and its place among
    /// the writes.
    type Item = (Option<(u64, u64)>, u64, u64);

    /// Whatever arrives, each write goes on once, those of a row in their
    /// order, those of a part of an operation in one unit, and none before
    /// what it rests on.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn random_arrivals_keep_every_rule() {
        let mut state = 7_u64;
        let mut roll = |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % below
        };
        for _ in 0..4000 {
            let mut units: Units<u64, u64, u64, Item> = Units::new();
            let mut gone: Vec<(usize, Item)> = Vec::new();
            let mut answered: Vec<(usize, u64)> = Vec::new();
            let mut number = 0;
            let mut go = |unit: Unit<u64, _>, answered: &mut Vec<(usize, u64)>| {
                number += 1;
                gone.extend(unit.items.into_iter().map(|item| (number, item)));
                answered.extend(unit.ended.into_iter().map(|ended| (number, ended)));
            };
            let mut parts = [0_u64; 5];
            let mut running: Vec<u64> = (0..5).collect();
            let mut writes: Vec<(Option<u64>, u64, u64)> = Vec::new();
            let mut saw: Vec<(u64, Vec<u64>)> = Vec::new();
            for place in 0..60 {
                let last = place >= 50;
                let operation = match roll(6) {
                    _ if last => running.first().copied(),
                    0 => None,
                    by => running.get(usize::try_from(by - 1).unwrap()).copied(),
                };
                if let Some(operation) = operation
                    && (last || roll(4) == 0)
                {
                    let read = roll(9);
                    let everything = roll(8) == 0;
                    let whole_group = roll(3) == 0;
                    let rests = Rests {
                        everything,
                        keys: vec![read],
                        groups: whole_group.then_some(read % 3).into_iter().collect(),
                    };
                    let seen = writes.iter().filter(|(_, row, _)| {
                        everything || *row == read || whole_group && row % 3 == read % 3
                    });
                    let seen = seen.map(|(_, _, place)| *place).collect();
                    let unit = if !last && roll(3) == 0 {
                        parts[usize::try_from(operation).unwrap()] += 1;
                        units.stands(operation, &rests)
                    } else {
                        saw.push((operation, seen));
                        running.retain(|other| *other != operation);
                        units.end(operation, &rests, None)
                    };
                    if let Some(unit) = unit {
                        go(unit, &mut answered);
                    }
                    continue;
                }
                if last {
                    break;
                }
                let row = roll(9);
                writes.push((operation, row, place));
                let part = operation.map(|by| (by, parts[usize::try_from(by).unwrap()]));
                if let Some(items) = units.add(
                    operation,
                    vec![row],
                    vec![row % 3],
                    vec![(part, row, place)],
                ) {
                    let (ended, parts) = (vec![], vec![]);
                    go(
                        Unit {
                            ended,
                            parts,
                            items,
                        },
                        &mut answered,
                    );
                }
            }
            assert_eq!(answered.len(), 5, "everybody is answered once");
            assert!(units.is_empty() && units.by_key.is_empty() && units.by_group.is_empty());
            assert_eq!(gone.len(), writes.len());
            for (operation, seen) in &saw {
                let (at, _) = answered.iter().find(|(_, by)| by == operation).unwrap();
                for (unit, (by, row, place)) in &gone {
                    assert!(
                        !seen.contains(place) || unit <= at,
                        "{operation} was answered before row {row} of {by:?}, which it saw"
                    );
                    assert!(by.is_none_or(|(by, _)| by != *operation) || unit <= at);
                }
            }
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
