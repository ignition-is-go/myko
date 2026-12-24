//! What is contained in what, as this node's state shows it.
//!
//! The build says what an entity is contained in, from the entity's own id
//! and fields. This keeps the answer the other way round, so a node finds
//! what an entity contains without reading everything it holds.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{Digest, EntityRef, Root, members_digest};

/// What is contained in one entity, itself included.
#[derive(Debug)]
pub struct Members {
    pub these: BTreeSet<EntityRef>,
    pub digest: Digest,
}

#[derive(Debug, Default)]
pub struct Tree {
    container: BTreeMap<(Root, EntityRef), EntityRef>,
    contents: BTreeMap<(Root, EntityRef), BTreeSet<EntityRef>>,
    /// What [`Tree::under`] answered since anything last moved.
    found: RefCell<BTreeMap<(Root, EntityRef), Arc<Members>>>,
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
    pub fn under(&self, root: Root, start: &EntityRef) -> Arc<Members> {
        let key = (root, start.clone());
        if let Some(found) = self.found.borrow().get(&key) {
            return Arc::clone(found);
        }
        let mut these = BTreeSet::new();
        let mut left = vec![start.clone()];
        while let Some(entity) = left.pop() {
            if these.insert(entity.clone()) {
                left.extend(self.contents(root, &entity).cloned());
            }
        }
        let found = Arc::new(Members {
            digest: members_digest(&these),
            these,
        });
        // NOTE(ts): an entity with nothing in it costs nothing to look up, and
        // an asker may name any number of those.
        if found.these.len() > 1 {
            self.found.borrow_mut().insert(key, Arc::clone(&found));
        }
        found
    }
}
