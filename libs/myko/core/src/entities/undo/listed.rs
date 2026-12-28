//! Lists from which a deletion took rows.
//!
//! Who deletes a row that an owner lists does not write the list. The deletion
//! takes the id out, whatever else the list has. So its undo puts the id into
//! the list as it is now, and needs nothing of the list to be as it was. A list
//! that a person wrote is undone like every other row.
use std::sync::Arc;

use super::{closure::Item, is_as_recorded};
use crate::{
    server::{MykoServerContext, OwnsManyLookup, TransactionChange, TransactionHistory},
    wire::MEventType,
};

/// A row whose lists lost the ids of rows that the same transaction deleted,
/// and to which nothing else was done.
pub(super) struct Taken<'a> {
    /// The row with the ids.
    before: Item,
    lists: Vec<(&'a OwnsManyLookup, Vec<Arc<str>>)>,
}

impl<'a> Taken<'a> {
    pub(super) fn of(
        server: &'a MykoServerContext,
        history: &TransactionHistory,
        change: &TransactionChange,
    ) -> Option<Self> {
        let is_set = |event: &&crate::wire::MEvent| event.change_type == MEventType::SET;
        let kind = &change.key.item_type;
        let first = change.before.as_ref().filter(is_set)?;
        let last = Some(&change.last).filter(is_set)?;
        let deleted = |kind: &str, id: &Arc<str>| {
            history.changes.iter().any(|change| {
                change.last.change_type == MEventType::DEL
                    && change.key.item_type.as_ref() == kind
                    && change.key.item_id == *id
            })
        };
        let mut lists = Vec::new();
        for list in server.relations().lists_of(kind) {
            // Most changes of an owner have no part in a deletion, so the row
            // is read only for the others.
            let has_deletion = history.changes.iter().any(|change| {
                change.last.change_type == MEventType::DEL
                    && change.key.item_type.as_ref() == list.foreign_type
            });
            if has_deletion {
                lists.push(list);
            }
        }
        if lists.is_empty() {
            return None;
        }
        let before = server.parse_item(kind, first.item.clone())?;
        let mut without = Arc::clone(&before);
        let mut taken = Vec::new();
        for list in lists {
            let mut ids = (list.extract_ids)(before.as_any()).unwrap_or_default();
            ids.retain(|id| deleted(list.foreign_type, id));
            for id in &ids {
                without = (list.remove_id)(without.as_any(), id).unwrap_or(without);
            }
            if !ids.is_empty() {
                taken.push((list, ids));
            }
        }
        let after = server.parse_item(kind, last.item.clone())?;
        let is_all = !taken.is_empty() && is_as_recorded(&without, after.as_ref(), &last.item);
        is_all.then_some(Self {
            before,
            lists: taken,
        })
    }

    /// `now` with the ids, each beside the neighbor that it had.
    pub(super) fn give_back(&self, now: &Item) -> Item {
        let mut given = Arc::clone(now);
        for (list, ids) in &self.lists {
            let had = (list.extract_ids)(self.before.as_any()).unwrap_or_default();
            let mut has = (list.extract_ids)(given.as_any()).unwrap_or_default();
            for id in ids {
                put_back(&mut has, &had, id);
            }
            given = (list.give_ids)(given.as_any(), self.before.as_any(), &has).unwrap_or(given);
        }
        given
    }
}

/// Puts `id` after the nearest one that it stood behind in `had`, or before
/// the nearest one that stood behind it, or at the end.
fn put_back(has: &mut Vec<Arc<str>>, had: &[Arc<str>], id: &Arc<str>) {
    if has.contains(id) {
        return;
    }
    let mut parts = had.splitn(2, |other| other == id);
    let (ahead, behind) = (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    );
    let place = |other: &Arc<str>| has.iter().position(|listed| listed == other);
    let after = ahead.iter().rev().find_map(place);
    let at = after
        .map(|place| place.saturating_add(1))
        .or_else(|| behind.iter().find_map(place))
        .unwrap_or(has.len());
    has.insert(at, Arc::clone(id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_comes_back_beside_its_neighbor() {
        let ids = |ids: &str| {
            ids.chars()
                .map(|id| id.to_string().into())
                .collect::<Vec<_>>()
        };
        for (has, id, expected) in [
            ("ac", "b", "abc"),
            ("cxa", "b", "cxab"),
            ("xc", "b", "xbc"),
            ("xy", "b", "xyb"),
            ("", "b", "b"),
            ("xb", "b", "xb"),
        ] {
            let mut list = ids(has);
            put_back(&mut list, &ids("abc"), &Arc::from(id));
            assert_eq!(list, ids(expected), "{id} into {has}");
        }
    }
}
