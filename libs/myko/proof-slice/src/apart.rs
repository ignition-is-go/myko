//! What is held under another root changes no answer under this one.
//!
//! Each root is judged beside all the others and then without them. How an
//! entry stands must be the same. Otherwise its verdict would tell what the
//! holder keeps elsewhere.
//!
//! The rules name what a root reads of another one, and this keeps that:
//!
//! - The foundings, since a root names its owner, a lender and a person by
//!   theirs.
//! - Where a chain of the root is of a key that a browser signs in with, the
//!   root of the owner. What states a sign-in lies there, and what ends it.
//! - Every chain of such a key, whatever its root. A fork of one says that the
//!   key was copied.

use std::collections::{BTreeMap, BTreeSet};

use myko_entry::{
    ChainId, Content, Delivery, Durable, EntryId, Opened, PrincipalId, PublicKey, Root, Statement,
    WallTime,
};
use myko_node::standing;

use crate::{
    plain::{Plain, plain_with},
    provider::Provider,
};

fn content(durable: &Durable) -> Option<Content> {
    let Delivery::Full(entry) = durable.delivery() else {
        return None;
    };
    match entry.open() {
        Ok(Opened::Content(content)) => Some(content),
        _ => None,
    }
}

/// Where each entry of a set is, and what the set says of owners and sign-ins.
struct Map {
    chains: BTreeMap<ChainId, (PublicKey, Root)>,
    owners: BTreeMap<Root, PrincipalId>,
    /// The keys that a statement under each root signs a browser in with.
    sign_ins: BTreeMap<Root, BTreeSet<PublicKey>>,
}

impl Map {
    fn of(set: &[Durable]) -> Self {
        let mut map = Self {
            chains: set
                .iter()
                .filter_map(|one| Some((one.header().chain(), one.header().opening()?)))
                .collect(),
            owners: BTreeMap::new(),
            sign_ins: BTreeMap::new(),
        };
        for one in set {
            match (content(one), one.header().founds(), map.under(one)) {
                (Some(Content::FoundThing(thing)), Some(root), _) => {
                    map.owners.insert(root, thing.owner);
                }
                (Some(Content::Statement(statement)), _, Some(root)) => {
                    if let Statement::Session(session) = *statement {
                        let keys = map.sign_ins.entry(root).or_default();
                        keys.insert(session.terms.key);
                    }
                }
                _ => {}
            }
        }
        map
    }

    fn under(&self, one: &Durable) -> Option<Root> {
        Some(self.chains.get(&one.header().chain())?.1)
    }

    /// Whether the rules let `root` read `one`. An entry of a chain whose first
    /// one is missing can be of any root, so it stays.
    fn is_read(&self, root: Root, one: &Durable) -> bool {
        if one.header().founds().is_some() || self.under(one).is_none_or(|under| under == root) {
            return true;
        }
        let home = match root {
            Root::Principal(_) => root,
            Root::Thing(_) => match self.owners.get(&root) {
                Some(owner) => Root::Principal(*owner),
                None => return false,
            },
        };
        let Some((key, under)) = self.chains.get(&one.header().chain()) else {
            return false;
        };
        let is_used = |key: &PublicKey| {
            self.sign_ins.get(&home).is_some_and(|keys| {
                keys.contains(key) && self.chains.values().any(|at| *at == (*key, root))
            })
        };
        is_used(key)
            || *under == home
                && self
                    .chains
                    .values()
                    .any(|(key, at)| *at == root && is_used(key))
    }
}

/// Where an entry of `set` stands otherwise beside other roots than without
/// them, or where the plain rule answers otherwise there.
///
/// The plain forms are compared. An entry that names a statement of another
/// root is refused where that is held and waits where it is not, and neither is
/// shown.
#[must_use]
pub fn apart(set: &[Durable], now: WallTime, providers: &[Provider]) -> Vec<String> {
    let map = Map::of(set);
    let together = standing(set.iter(), now);
    let roots: BTreeSet<Root> = map.chains.values().map(|(_, root)| *root).collect();
    let mut failures = Vec::new();
    for root in roots {
        let alone: Vec<Durable> = set
            .iter()
            .filter(|one| map.is_read(root, one))
            .cloned()
            .collect();
        let stands = standing(alone.iter(), now);
        let plainly = plain_with(alone.iter(), now, providers);
        for one in &alone {
            let id: EntryId = one.header().id();
            let apart = stands.get(&id).map(Plain::of);
            if plainly.get(&id).copied() != apart {
                failures.push(format!(
                    "{id}, without other roots than {root}: plainly {:?}, and the function {apart:?}",
                    plainly.get(&id)
                ));
            }
            let beside = together.get(&id).map(Plain::of);
            if map.under(one) == Some(root) && beside != apart {
                failures.push(format!(
                    "{id}: {beside:?} beside other roots, and {apart:?} without them"
                ));
            }
        }
    }
    failures
}
