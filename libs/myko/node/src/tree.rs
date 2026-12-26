//! What is contained in what, as this node's state shows it, and what any
//! entry it knows of ever placed in what.
//!
//! The build says what an entity is contained in, from the entity's own id
//! and fields. This keeps the answer the other way round, so a node finds
//! what an entity contains without reading everything it holds.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{EntityRef, Root};

type Contents = BTreeMap<(Root, EntityRef), BTreeSet<EntityRef>>;
/// What was found in an entity, itself included.
type Found = RefCell<BTreeMap<(Root, EntityRef), Arc<BTreeSet<EntityRef>>>>;

#[derive(Debug, Default)]
pub struct Tree {
    container: BTreeMap<(Root, EntityRef), EntityRef>,
    contents: Contents,
    /// What was placed in each entity by any entry, whether or not it stands.
    /// Nothing is taken out of it.
    ever: Contents,
    /// What [`Tree::under`] answered since anything last moved.
    found: Found,
    /// What [`Tree::followed`] answered since anything new was placed.
    all_found: Found,
}

impl Tree {
    /// Notes what `entity` is contained in now.
    pub fn put(&mut self, root: Root, entity: EntityRef, container: Option<EntityRef>) {
        let key = (root, entity);
        let was = self.container.get(&key);
        if was == container.as_ref() {
            return;
        }
        self.found.get_mut().clear();
        if let Some(was) = was.cloned() {
            let held = (root, was);
            if let Some(contents) = self.contents.get_mut(&held) {
                contents.remove(&key.1);
                if contents.is_empty() {
                    self.contents.remove(&held);
                }
            }
        }
        match container {
            Some(container) => {
                self.contents
                    .entry((root, container.clone()))
                    .or_default()
                    .insert(key.1.clone());
                self.container.insert(key, container);
            }
            None => {
                self.container.remove(&key);
            }
        }
    }

    pub fn contents(&self, root: Root, of: &EntityRef) -> impl Iterator<Item = &EntityRef> {
        self.contents.get(&(root, of.clone())).into_iter().flatten()
    }

    /// The entities under `root` that contain another.
    pub fn containers(&self, root: Root) -> impl Iterator<Item = &EntityRef> {
        self.contents
            .keys()
            .filter(move |(under, _)| *under == root)
            .map(|(_, entity)| entity)
    }

    /// `start` and everything contained in it, at any depth. Entities that
    /// contain each other are each listed once.
    pub fn under(&self, root: Root, start: &EntityRef) -> Arc<BTreeSet<EntityRef>> {
        closure(&self.contents, &self.found, root, start)
    }

    /// All that `entity` is contained in, at any depth. Those and the entity are
    /// what it is among [`Tree::under`] of.
    pub fn around(&self, root: Root, entity: EntityRef) -> Vec<&EntityRef> {
        let mut key = (root, entity);
        let mut around = Vec::new();
        let mut seen = BTreeSet::new();
        while let Some(container) = self.container.get(&key).filter(|one| seen.insert(*one)) {
            around.push(container);
            key.1 = container.clone();
        }
        around
    }

    /// Notes that an entry placed `entity` in `into`.
    pub fn place(&mut self, root: Root, entity: EntityRef, into: EntityRef) {
        if self.ever.entry((root, into)).or_default().insert(entity) {
            self.all_found.get_mut().clear();
        }
    }

    /// What any entry ever placed in `of` itself.
    pub fn ever_in(&self, root: Root, of: &EntityRef) -> impl Iterator<Item = &EntityRef> {
        self.ever.get(&(root, of.clone())).into_iter().flatten()
    }

    /// `start` and everything that any entry ever placed in it, at any depth.
    /// What [`Tree::under`] finds is always among it.
    pub fn followed(&self, root: Root, start: &EntityRef) -> Arc<BTreeSet<EntityRef>> {
        closure(&self.ever, &self.all_found, root, start)
    }
}

fn closure(
    contents: &Contents,
    found: &Found,
    root: Root,
    start: &EntityRef,
) -> Arc<BTreeSet<EntityRef>> {
    let key = (root, start.clone());
    if let Some(found) = found.borrow().get(&key) {
        return Arc::clone(found);
    }
    let mut these = BTreeSet::new();
    let mut left = vec![start.clone()];
    while let Some(entity) = left.pop() {
        if these.insert(entity.clone()) {
            left.extend(contents.get(&(root, entity)).into_iter().flatten().cloned());
        }
    }
    let these = Arc::new(these);
    // NOTE(ts): an entity with nothing in it costs nothing to look up, and an
    // asker may name any number of those.
    if these.len() > 1 {
        found.borrow_mut().insert(key, Arc::clone(&these));
    }
    these
}
