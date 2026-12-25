//! Which list is in force at a place, on the line of lists that a node holds.
//!
//! A decision counts only under the list in force at its own place. A voter
//! reads the place from its line. A reader of entries has no line: it holds
//! some of the decisions, each with the hash of the one below it and, for each
//! root, the hash of the last one there. So it asks the change of the list that
//! ended a list. What that change leads down to was decided before it. Nothing
//! else was decided under the list that it ended, whoever signed it.
//!
//! Of two changes that follow one list a node takes the first that it held, and
//! never the other. The line of lists therefore only grows.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{DecisionId, PrincipalId, Root};

use crate::node::TwoLists;

/// Whether a decision counts, given the list that its votes are under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// Its list is in force there, as far as this node holds the line.
    InForce,
    /// The node holds that this change ended the list, and not yet whether the
    /// decision is below it.
    Unknown(DecisionId),
    /// It is not below the change that ended its list.
    OffTheLine,
}

/// What entries show of one decision that a majority of its list signed.
#[derive(Debug, Clone)]
struct Made {
    pub owner: PrincipalId,
    /// The list that the votes name.
    pub list: DecisionId,
    pub below: DecisionId,
    /// Each root that an entry shows it for, with the last decision there
    /// before it.
    pub roots: BTreeMap<Root, DecisionId>,
}

/// One entry's word on a decision.
#[derive(Debug, Clone, Copy)]
pub struct Shows {
    pub decision: DecisionId,
    pub owner: PrincipalId,
    pub list: DecisionId,
    pub below: DecisionId,
    pub root: Root,
    pub last_in_root: DecisionId,
    pub changes_the_list: bool,
}

/// The way down from the end of a list to its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// The next decision on it is this one, and the node lacks it.
    At(DecisionId),
    /// Every decision on it is held. So one that is not on it is not below.
    Whole,
}

/// The decisions that entries show, and the changes of the list that this node
/// holds to.
#[derive(Default)]
pub struct Lines {
    /// The change that follows each list.
    next: BTreeMap<DecisionId, DecisionId>,
    /// Those of them that no journal has yet.
    unstored: Vec<(DecisionId, DecisionId)>,
    /// The other changes that follow a list, by the list.
    others: BTreeMap<DecisionId, (PrincipalId, BTreeSet<DecisionId>)>,
    made: BTreeMap<DecisionId, Made>,
    /// The decisions under each list, by the roots that entries show them for.
    under: BTreeMap<DecisionId, BTreeMap<Root, BTreeSet<DecisionId>>>,
    /// The decisions that a change of a list leads down to, by that list. One
    /// that turns out to name another list is not below.
    below: BTreeSet<(DecisionId, DecisionId)>,
    /// For each list that ended, the way down through every decision, and
    /// through those of one root.
    ways: BTreeMap<(DecisionId, Option<Root>), Way>,
}

impl Lines {
    /// Holds to these changes, which a journal has.
    pub fn holding(next: BTreeMap<DecisionId, DecisionId>) -> Self {
        let ways = next
            .iter()
            .map(|(list, next)| ((*list, None), Way::At(*next)))
            .collect();
        Self {
            below: next.iter().map(|(list, next)| (*list, *next)).collect(),
            next,
            ways,
            ..Self::default()
        }
    }

    /// The change that this node holds to follow `list`.
    pub fn next(&self, list: &DecisionId) -> Option<DecisionId> {
        self.next.get(list).copied()
    }

    /// Each list that two changes follow, with the one that this node holds to
    /// and another.
    pub fn others(&self) -> impl Iterator<Item = TwoLists> {
        self.others.iter().flat_map(|(list, (owner, others))| {
            let held = self.next(list);
            others.iter().filter_map(move |other| {
                Some(TwoLists {
                    owner: *owner,
                    list: *list,
                    held: held?,
                    other: *other,
                })
            })
        })
    }

    pub fn know_another(&mut self, owner: PrincipalId, list: DecisionId, other: DecisionId) {
        if self.next(&list).is_some_and(|held| held != other) {
            let (_, others) = self
                .others
                .entry(list)
                .or_insert_with(|| (owner, BTreeSet::new()));
            others.insert(other);
        }
    }

    /// Whether `decision` is below the change that ended `list`. `None` while
    /// that cannot be told.
    pub fn is_below_the_end(&self, list: &DecisionId, decision: &DecisionId) -> Option<bool> {
        if self.next(list).is_none() || self.below.contains(&(*list, *decision)) {
            return Some(true);
        }
        (self.ways.get(&(*list, None)) == Some(&Way::Whole)).then_some(false)
    }

    /// The first decision on the way down from the end of `list` that no entry
    /// shows.
    pub fn lowest(&self, list: &DecisionId) -> Option<DecisionId> {
        match self.ways.get(&(*list, None))? {
            Way::At(at) => Some(*at),
            Way::Whole => None,
        }
    }

    /// The choices that no journal has yet.
    pub fn take_unstored(&mut self) -> Vec<(DecisionId, DecisionId)> {
        std::mem::take(&mut self.unstored)
    }

    /// Every choice, by the list that it follows.
    pub const fn choices(&self) -> &BTreeMap<DecisionId, DecisionId> {
        &self.next
    }

    /// Where `decision` lies. One that no entry shows is of no interest to
    /// anybody, and counts.
    pub fn place(&self, decision: &DecisionId) -> Place {
        let Some(made) = self.made.get(decision) else {
            return Place::InForce;
        };
        let Some(next) = self.next(&made.list) else {
            return Place::InForce;
        };
        if self.below.contains(&(made.list, *decision)) {
            return Place::InForce;
        }
        let is_whole = std::iter::once(None)
            .chain(made.roots.keys().copied().map(Some))
            .any(|way| self.ways.get(&(made.list, way)) == Some(&Way::Whole));
        if is_whole {
            Place::OffTheLine
        } else {
            Place::Unknown(next)
        }
    }

    /// Holds to `next` as what follows `list`, unless the node holds to another
    /// one. Answers the decisions whose place that changes.
    pub fn choose(
        &mut self,
        owner: PrincipalId,
        list: DecisionId,
        next: DecisionId,
    ) -> BTreeSet<DecisionId> {
        if self.next.contains_key(&list) {
            self.know_another(owner, list, next);
            return BTreeSet::new();
        }
        self.next.insert(list, next);
        self.unstored.push((list, next));
        self.lead_to(next, list);
        let roots: Vec<Root> = self
            .under
            .get(&list)
            .into_iter()
            .flat_map(BTreeMap::keys)
            .copied()
            .collect();
        for way in std::iter::once(None).chain(roots.into_iter().map(Some)) {
            self.go_down(list, way);
        }
        self.all_under(&list, None)
    }

    /// The decisions under `list` that entries show, for one root or for any.
    fn all_under(&self, list: &DecisionId, root: Option<Root>) -> BTreeSet<DecisionId> {
        self.under
            .get(list)
            .into_iter()
            .flatten()
            .filter(|(of, _)| root.is_none_or(|root| root == **of))
            .flat_map(|(_, decisions)| decisions)
            .copied()
            .collect()
    }

    /// Whether a decision under `list` that counts is shown for `root`.
    pub fn is_known_under(&self, list: &DecisionId, root: &Root) -> bool {
        self.under
            .get(list)
            .and_then(|roots| roots.get(root))
            .into_iter()
            .flatten()
            .any(|decision| self.place(decision) == Place::InForce)
    }

    /// Takes what an entry shows. Answers the decisions whose place that
    /// changes. One that this is the first entry of is not among them.
    pub fn take(&mut self, shows: &Shows) -> BTreeSet<DecisionId> {
        let Shows {
            decision,
            list,
            root,
            ..
        } = *shows;
        let was = self
            .made
            .contains_key(&decision)
            .then(|| self.place(&decision));
        let made = self.made.entry(decision).or_insert_with(|| Made {
            owner: shows.owner,
            list,
            below: shows.below,
            roots: BTreeMap::new(),
        });
        // NOTE(ts): one decision may change the list and more under the same
        // root. Another entry of it may have come first.
        if made.roots.insert(root, shows.last_in_root).is_some() && !shows.changes_the_list {
            return BTreeSet::new();
        }
        self.under
            .entry(list)
            .or_default()
            .entry(root)
            .or_default()
            .insert(decision);
        let mut moved = BTreeSet::new();
        if shows.changes_the_list {
            moved.extend(self.choose(shows.owner, list, decision));
        }
        if self.next.contains_key(&list) {
            if self.below.remove(&(list, decision)) {
                moved.extend(self.lead_to(decision, list));
            }
            for way in [None, Some(root)] {
                if self.go_down(list, way) {
                    let mut off = self.all_under(&list, way);
                    off.retain(|other| !self.below.contains(&(list, *other)));
                    moved.extend(off);
                }
            }
        }
        // NOTE(ts): an entry under one more root can place the decision, and
        // others that carry it are judged already.
        if was.is_some_and(|was| was != self.place(&decision)) {
            moved.insert(decision);
        } else {
            moved.remove(&decision);
        }
        moved
    }

    /// Notes that `decision`, made under `list`, is below the change that ended
    /// the list, and so is everything that it leads down to.
    fn lead_to(&mut self, decision: DecisionId, list: DecisionId) -> BTreeSet<DecisionId> {
        let mut new = BTreeSet::new();
        let mut stack = vec![decision];
        while let Some(at) = stack.pop() {
            if at == list || !self.below.insert((list, at)) {
                continue;
            }
            // NOTE(ts): a decision that is not held is noted all the same. What
            // it leads to is asked again when an entry shows it.
            let Some(made) = self.made.get(&at) else {
                continue;
            };
            if made.list != list {
                self.below.remove(&(list, at));
                continue;
            }
            new.insert(at);
            stack.push(made.below);
            stack.extend(made.roots.values());
        }
        new
    }

    /// Goes on down one way as far as entries show. Answers whether the node
    /// just came to the end of it.
    fn go_down(&mut self, list: DecisionId, way: Option<Root>) -> bool {
        let Some(next) = self.next(&list) else {
            return false;
        };
        let mut at = match self.ways.get(&(list, way)) {
            Some(Way::Whole) => return false,
            Some(Way::At(at)) => *at,
            None => next,
        };
        let is_whole = loop {
            if at == list {
                break true;
            }
            let Some(made) = self.made.get(&at) else {
                // NOTE(ts): the first decision under a root names the founding
                // as the last one there, and the founding is no decision.
                break at != next && self.is_the_founding_of(&at, &next);
            };
            if made.list != list {
                break true;
            }
            at = match way {
                None => made.below,
                Some(root) => match made.roots.get(&root) {
                    Some(below) => *below,
                    None => break false,
                },
            };
        };
        let reached = if is_whole { Way::Whole } else { Way::At(at) };
        self.ways.insert((list, way), reached);
        is_whole
    }

    fn is_the_founding_of(&self, at: &DecisionId, decision: &DecisionId) -> bool {
        self.made
            .get(decision)
            .is_some_and(|made| DecisionId::founding(&made.owner) == *at)
    }
}
