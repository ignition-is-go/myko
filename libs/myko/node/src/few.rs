//! A sorted map that is small when it holds little.
//!
//! A subject has a few fields, and a field has one write or two in memory. A
//! `BTreeMap` takes room for eleven of each at once. This one takes room for
//! what it holds, and becomes a `BTreeMap` when it holds many.

use std::{borrow::Borrow, collections::BTreeMap};

/// How many members it keeps in a row before it changes form.
const MANY: usize = 32;

#[derive(Debug, Clone)]
pub struct Few<K, V> {
    /// Sorted, and empty when there are many.
    few: Vec<(K, V)>,
    // Boxed, since nearly every one holds none.
    many: Option<Box<BTreeMap<K, V>>>,
}

impl<K, V> Default for Few<K, V> {
    fn default() -> Self {
        Self {
            few: Vec::new(),
            many: None,
        }
    }
}

impl<K: Ord, V> Few<K, V> {
    fn place<Q: Ord + ?Sized>(&self, key: &Q) -> Result<usize, usize>
    where
        K: Borrow<Q>,
    {
        self.few
            .binary_search_by(|(held, _)| held.borrow().cmp(key))
    }

    pub fn get<Q: Ord + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        match &self.many {
            Some(many) => many.get(key),
            None => self.few.get(self.place(key).ok()?).map(|(_, value)| value),
        }
    }

    pub fn get_mut<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        let place = self.place(key);
        match &mut self.many {
            Some(many) => many.get_mut(key),
            None => self.few.get_mut(place.ok()?).map(|(_, value)| value),
        }
    }

    pub fn insert(&mut self, key: K, value: V) {
        if let Some(many) = &mut self.many {
            many.insert(key, value);
            return;
        }
        match self.place(&key) {
            Ok(at) => {
                if let Some(held) = self.few.get_mut(at) {
                    held.1 = value;
                }
            }
            Err(_) if self.few.len() >= MANY => {
                let mut many: BTreeMap<K, V> = std::mem::take(&mut self.few).into_iter().collect();
                many.insert(key, value);
                self.many = Some(Box::new(many));
            }
            Err(at) => {
                self.few.reserve_exact(1);
                self.few.insert(at, (key, value));
            }
        }
    }

    pub fn or_default(&mut self, key: K) -> Option<&mut V>
    where
        K: Clone,
        V: Default,
    {
        if self.get(&key).is_none() {
            self.insert(key.clone(), V::default());
        }
        self.get_mut(&key)
    }

    pub fn remove<Q: Ord + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        match &mut self.many {
            Some(many) => many.remove(key),
            None => {
                let at = self.place(key).ok()?;
                Some(self.few.remove(at).1)
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.few
            .iter()
            .map(|(key, value)| (key, value))
            .chain(self.many.iter().flat_map(|many| many.iter()))
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    pub fn len(&self) -> usize {
        self.many.as_ref().map_or(self.few.len(), |many| many.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
