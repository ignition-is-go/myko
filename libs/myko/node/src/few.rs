//! A sorted map that is small when it holds little.
//!
//! A subject has a few fields, and a field has one write or two in memory. A
//! `BTreeMap` takes room for eleven of each at once. This one takes room for
//! what it holds, and becomes a `BTreeMap` when it holds many.

use std::{borrow::Borrow, collections::BTreeMap};

/// How many members it keeps in a row before it changes form.
const MANY: usize = 32;

#[derive(Debug, Clone)]
pub enum Few<K, V> {
    /// Sorted by key.
    Row(Vec<(K, V)>),
    Many(BTreeMap<K, V>),
}

impl<K, V> Default for Few<K, V> {
    fn default() -> Self {
        Self::Row(Vec::new())
    }
}

fn place<K: Borrow<Q>, V, Q: Ord + ?Sized>(row: &[(K, V)], key: &Q) -> Result<usize, usize> {
    row.binary_search_by(|(held, _)| held.borrow().cmp(key))
}

impl<K: Ord, V> Few<K, V> {
    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        match self {
            Self::Row(row) => row.get(place(row, key).ok()?).map(|(_, value)| value),
            Self::Many(many) => many.get(key),
        }
    }

    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        match self {
            Self::Row(row) => {
                let at = place(row, key).ok()?;
                row.get_mut(at).map(|(_, value)| value)
            }
            Self::Many(many) => many.get_mut(key),
        }
    }

    pub fn insert(&mut self, key: K, value: V) {
        match self {
            Self::Many(many) => {
                many.insert(key, value);
            }
            Self::Row(row) => match place(row, &key) {
                Ok(at) => {
                    if let Some(held) = row.get_mut(at) {
                        held.1 = value;
                    }
                }
                Err(_) if row.len() >= MANY => {
                    let mut many: BTreeMap<K, V> = std::mem::take(row).into_iter().collect();
                    many.insert(key, value);
                    *self = Self::Many(many);
                }
                Err(at) => {
                    row.reserve_exact(1);
                    row.insert(at, (key, value));
                }
            },
        }
    }

    pub fn or_default(&mut self, key: &K) -> Option<&mut V>
    where
        K: Clone,
        V: Default,
    {
        if self.get(key).is_none() {
            self.insert(key.clone(), V::default());
        }
        self.get_mut(key)
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        match self {
            Self::Row(row) => {
                let at = place(row, key).ok()?;
                Some(row.remove(at).1)
            }
            Self::Many(many) => many.remove(key),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        let (row, many) = match self {
            Self::Row(row) => (Some(row), None),
            Self::Many(many) => (None, Some(many)),
        };
        row.into_iter()
            .flatten()
            .map(|(key, value)| (key, value))
            .chain(many.into_iter().flatten())
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Row(row) => row.len(),
            Self::Many(many) => many.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
