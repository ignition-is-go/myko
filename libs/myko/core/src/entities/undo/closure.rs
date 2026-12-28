//! What goes with a reversal, and whether it may.
//!
//! One rule. An undo is allowed when everything that goes with it is the work
//! that it undoes or was written by the server alone, and when it takes from
//! no row that stays what that row stands on: the ends of an edge, what a row
//! belongs to and refers to, and the list of an owner that has it. A row that
//! moves to another partition is gone from the one that it leaves. What a row
//! lacked before the undo is not taken by it.
//!
//! What goes is found as a deletion finds it: by what the relationships say
//! goes with a deleted row, by the edges at a deleted end and by the partition
//! that a deleted row closes. It is read from the rows as the reversal leaves
//! them, and asked again of every row found, until nothing is added. The
//! journal then says who wrote each row that goes.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use super::{UndoReadContext, failure};
use crate::{
    command::CommandError,
    graph::{EdgeRegistration, EntityRef, lacks_end},
    item::AnyItem,
    server::{
        EnsuredRow, HistoryEntityKey, Link, LiveRows, OwnsManyLookup, Replacement, RowLife, Rows,
        Stands, aside, is_taken, named,
    },
    store::transactions::Written,
};

pub(super) type Item = Arc<dyn AnyItem>;

pub(super) fn key(row: &Item) -> HistoryEntityKey {
    HistoryEntityKey::new(row.entity_type(), row.id())
}

fn key_of(named: &EntityRef) -> HistoryEntityKey {
    HistoryEntityKey::new(named.entity_type.clone(), named.id.clone())
}

/// What a reversal does with one row.
pub(super) struct Change {
    /// The row before the reversal.
    pub now: Option<Item>,
    pub after: Option<Item>,
}

/// What a reversal does, by row.
pub(super) type Changes = HashMap<HistoryEntityKey, Change>;

/// The rows as the reversal leaves them, before anything goes with what it
/// removes.
struct Planned<'a> {
    live: &'a LiveRows<'a>,
    changes: &'a Changes,
    /// Whether the rows that name a row are looked for in every partition,
    /// and not only where a deletion looks.
    anywhere: bool,
    /// The rows that it sets, by type.
    set: HashMap<&'static str, Vec<&'a Item>>,
    /// The edges among them, with what their type says.
    edges: Vec<(&'static EdgeRegistration, &'a Item)>,
}

impl<'a> Planned<'a> {
    fn new(live: &'a LiveRows<'a>, changes: &'a Changes, anywhere: bool) -> Self {
        let mut set: HashMap<_, Vec<_>> = HashMap::new();
        for row in changes.values().filter_map(|change| change.after.as_ref()) {
            set.entry(row.entity_type()).or_default().push(row);
        }
        let edges = inventory::iter::<EdgeRegistration>
            .into_iter()
            .flat_map(|edge| {
                let rows = set.get(edge.edge_type).into_iter().flatten();
                rows.map(move |row| (edge, *row))
            })
            .collect();
        Self {
            live,
            changes,
            anywhere,
            set,
            edges,
        }
    }

    /// `found` of the rows as they are, as the reversal leaves them: a row
    /// that it writes counts by what it sets, and that is in `set`.
    fn left(&self, mut found: Vec<Item>, set: impl Iterator<Item = &'a Item>) -> Vec<Item> {
        found.retain(|row| !self.changes.contains_key(&key(row)));
        found.extend(set.cloned());
        found
    }

    fn edges_at(&self, end: &Item) -> Result<Vec<Item>, String> {
        let at = EntityRef::new(end.entity_type(), end.id());
        let mut set = Vec::new();
        for (edge, row) in &self.edges {
            if is_taken(edge, row, &at)? {
                set.push(*row);
            }
        }
        Ok(self.left(self.live.edges_at(end)?, set.into_iter()))
    }

    fn living_in(&self, owner: &Item) -> Vec<Item> {
        let set = self.set.values().flatten().copied();
        let found = self.live.living_in(owner);
        self.left(found, set.filter(|row| self.live.is_in(owner, row)))
    }

    /// Whether a row that is `named` is there. A start looks in every
    /// partition for what a row belongs to. The end of an edge has to be
    /// beside its edge, because a partition has a graph of its own.
    fn has(&self, named: &EntityRef, edge: Option<&Item>) -> bool {
        self.changes.get(&key_of(named)).map_or_else(
            || {
                let (kind, id) = (&named.entity_type, &named.id);
                let found = edge.map_or_else(
                    || self.live.anywhere(kind, id),
                    |edge| self.live.beside(edge, kind, id),
                );
                self.live.server().exists_unloaded(kind, id) || found.is_some()
            },
            |change| {
                let after = change.after.as_ref();
                after.is_some_and(|after| {
                    edge.is_none_or(|edge| self.live.is_beside((edge, false), (after, false)))
                })
            },
        )
    }

    /// The first of `above`, and of what those belong to, that is nowhere.
    fn missing_above(&self, mut above: Vec<EntityRef>) -> Option<EntityRef> {
        let relations = self.live.server().relations();
        let mut seen = HashSet::new();
        while let Some(named) = above.pop() {
            if !self.has(&named, None) {
                return Some(named);
            }
            let key = key_of(&named);
            let row = self.changes.get(&key).map_or_else(
                || self.live.anywhere(&named.entity_type, &named.id),
                |change| change.after.clone(),
            );
            if let Some(row) = row.filter(|_| seen.insert(key)) {
                above.extend(relations.belongs_to(row.as_ref()));
            }
        }
        None
    }

    /// Whether an owner lists `row` when the reversal is done, as a start
    /// looks for it.
    fn is_listed(&self, list: &OwnsManyLookup, row: &Item) -> bool {
        let is_written = |row: &Item| !self.changes.contains_key(&key(row));
        let owners = self.naming(&list.link, std::slice::from_ref(row));
        owners.iter().any(|owner| {
            let places = ((row, is_written(row)), (owner, is_written(owner)));
            self.live.is_beside(places.0, places.1)
        })
    }
}

impl Rows for Planned<'_> {
    fn keeps(&self, _kind: &str) -> bool {
        true
    }

    fn naming(&self, link: &Link, targets: &[Item]) -> Vec<Item> {
        let named = named(targets);
        let set = self.set.get(link.kind).into_iter().flatten().copied();
        let found = self.live.naming(link, targets, self.anywhere);
        self.left(
            found,
            set.filter(|row| link.names_any(row.as_ref(), &named)),
        )
    }

    fn owned(&self, owner: &Item, kind: &'static str, id: &Arc<str>) -> Option<Item> {
        let change = self.changes.get(&HistoryEntityKey::new(kind, id.clone()));
        change.map_or_else(
            || self.live.beside(owner, kind, id),
            |change| change.after.clone(),
        )
    }
}

/// What a reversal takes beyond what it says.
pub(super) struct Closure {
    /// Every row that goes with it, as it is when it goes.
    going: HashMap<HistoryEntityKey, Item>,
    /// The rows that stay and that no owner lists any more. The next start
    /// removes them.
    unlisted: Vec<Item>,
}

impl Closure {
    /// # Errors
    /// Returns the refusal of an edge that keeps its end.
    pub(super) fn of(live: &LiveRows<'_>, changes: &Changes) -> Result<Self, String> {
        let planned = Planned::new(live, changes, false);
        let relations = live.server().relations();
        let mut rows = HashMap::new();
        let mut found: Vec<Item> = changes
            .values()
            .filter(|change| change.after.is_none())
            .filter_map(|change| change.now.clone())
            .collect();
        while !found.is_empty() {
            let mut by_kind: BTreeMap<_, Vec<Item>> = BTreeMap::new();
            for row in std::mem::take(&mut found) {
                let key = key(&row);
                if rows.contains_key(&key) {
                    continue;
                }
                // A row that the reversal sets goes as it is now, and takes
                // what either value says is its own.
                let values = changes.get(&key).map_or_else(
                    || vec![Arc::clone(&row)],
                    |change| {
                        let values = [&change.now, &change.after];
                        values.into_iter().flatten().cloned().collect()
                    },
                );
                by_kind
                    .entry(row.entity_type())
                    .or_default()
                    .extend(values.iter().cloned());
                rows.insert(key, values.into_iter().next().unwrap_or(row));
            }
            for items in by_kind.values() {
                found.extend(relations.taken_with(items, &planned).flatten());
                for item in items {
                    found.extend(planned.edges_at(item)?);
                    found.extend(planned.living_in(item));
                }
            }
        }
        let unlisted = Self::unlisted(live, changes, &planned, &rows);
        Ok(Self {
            going: rows,
            unlisted,
        })
    }

    /// The rows that no owner lists after the reversal though they stay: the
    /// ones that one lists now, and the ones that come back.
    fn unlisted(
        live: &LiveRows<'_>,
        changes: &Changes,
        planned: &Planned<'_>,
        going: &HashMap<HistoryEntityKey, Item>,
    ) -> Vec<Item> {
        let server = live.server();
        let relations = server.relations();
        let mut unlisted: HashMap<HistoryEntityKey, Item> = HashMap::new();
        let mut look = |list: &OwnsManyLookup, row: Item| {
            let key = key(&row);
            let is_kept = going.contains_key(&key)
                || !server.persists_durably(row.entity_type())
                // An owner that this server did not load can list it.
                || server.registry.unloaded().has_any(list.local_type);
            if !is_kept && !planned.is_listed(list, &row) {
                unlisted.insert(key, row);
            }
        };
        for change in changes.values() {
            if let Some(now) = &change.now {
                for list in relations.lists_of(now.entity_type()) {
                    for id in (list.extract_ids)(now.as_any()).unwrap_or_default() {
                        if let Some(row) = planned.owned(now, list.foreign_type, &id) {
                            look(list, row);
                        }
                    }
                }
            }
            // A row that comes back, or that goes from beside its owner.
            if let Some(after) = &change.after {
                for list in relations.lists_with(after.entity_type()) {
                    let comes = change.now.as_ref().is_none_or(|now| {
                        let named = std::slice::from_ref(now);
                        live.moves(now, after) && !live.naming(&list.link, named, false).is_empty()
                    });
                    if comes {
                        look(list, Arc::clone(after));
                    }
                }
            }
        }
        unlisted.into_values().collect()
    }

    /// The rows that go and that the reversal did not make, and the ones that
    /// no list has any more, for the journal to say who wrote them. A row that
    /// nothing stores holds no edit.
    pub(super) fn asked(&self, live: &LiveRows<'_>, changes: &Changes) -> Vec<EnsuredRow> {
        let server = live.server();
        let is_made_by_it = |key: &HistoryEntityKey| {
            changes
                .get(key)
                .is_some_and(|change| change.after.is_none())
        };
        let going = self
            .going
            .values()
            .filter(|row| !is_made_by_it(&key(row)) && server.persists_durably(row.entity_type()));
        let mut asked: Vec<_> = going
            .chain(&self.unlisted)
            .map(|row| {
                let ensured_for = server.relations().ensured_for(row.as_ref());
                let parents = ensured_for.into_iter().flatten().chain(live.room_of(row));
                EnsuredRow {
                    key: key(row),
                    parents: parents.map(|parent| key_of(&parent)).collect(),
                    until: i64::MAX,
                }
            })
            .collect();
        asked.sort_by(|a, b| {
            (&a.key.item_type, &a.key.item_id).cmp(&(&b.key.item_type, &b.key.item_id))
        });
        asked
    }

    /// Refuses a reversal that takes what a person wrote, or that leaves a
    /// row without what it stands on. `undone` are the transactions that it
    /// reverses.
    ///
    /// # Errors
    /// Returns the refusal, with the row.
    pub(super) fn allow(
        &self,
        live: &LiveRows<'_>,
        changes: &Changes,
        lives: &Lives,
        undone: &[Arc<str>],
    ) -> Result<(), String> {
        let newer = |key: &HistoryEntityKey| {
            format!(
                "undo would change a newer dependent {}:{}",
                key.item_type, key.item_id
            )
        };
        let is_of_a_person = |key: &_| lives.stands(key, undone) == Stands::Person;
        for row in self.asked(live, changes) {
            if self.going.contains_key(&row.key) && is_of_a_person(&row.key) {
                return Err(newer(&row.key));
            }
        }
        let mut unlisted: Vec<_> = self.unlisted.iter().map(key).collect();
        unlisted.sort_by(|a, b| (&a.item_type, &a.item_id).cmp(&(&b.item_type, &b.item_id)));
        if let Some(row) = unlisted.iter().find(|key| is_of_a_person(key)) {
            return Err(format!(
                "undo would leave {}:{} in the list of no owner",
                row.item_type, row.item_id
            ));
        }
        self.edges_left(live, changes)?;
        // What stays is looked for where a start looks, in every partition.
        let planned = Planned::new(live, changes, true);
        let relations = live.server().relations();
        let is_there =
            |key: &HistoryEntityKey| changes.get(key).is_none_or(|change| change.now.is_some());
        // A deletion does not take these along. It rewrites a list, it leaves
        // a reference as it is, and it does not look in another partition.
        let mut going: BTreeMap<_, Vec<Item>> = BTreeMap::new();
        for (_, row) in self.going.iter().filter(|(key, _)| is_there(key)) {
            going
                .entry(row.entity_type())
                .or_default()
                .push(row.clone());
        }
        for rows in going.values() {
            for leaning in relations.leaning_on(rows, &planned) {
                let key = key(&leaning);
                if !self.going.contains_key(&key) && live.server().persists_durably(&key.item_type)
                {
                    return Err(newer(&key));
                }
            }
        }
        let stays = |named: &EntityRef, edge: Option<&Item>| {
            !self.going.contains_key(&key_of(named)) && planned.has(named, edge)
        };
        // What a row lacked before is not taken by the undo.
        let takes = |named: &EntityRef| {
            let key = key_of(named);
            changes.get(&key).map_or_else(
                || self.going.contains_key(&key),
                |change| change.now.is_some(),
            )
        };
        let set = changes.iter().filter_map(|(key, change)| {
            let row = change.after.as_ref()?;
            (!self.going.contains_key(key)).then_some((row, change.now.as_ref()))
        });
        for (row, now) in set {
            let stood_on = now.map(|now| relations.stands_on(now.as_ref()));
            let stood_on = stood_on.unwrap_or_default();
            let did_name = |named: &EntityRef| stood_on.iter().any(|(stood, _)| stood == named);
            let stands_on = relations.stands_on(row.as_ref()).into_iter();
            let mut missing = stands_on
                .filter(|(named, _)| !stays(named, None))
                .filter(|(named, _)| takes(named) || !did_name(named))
                .collect::<Vec<_>>();
            // A start removes what is under a row that it removes.
            if missing.is_empty() {
                let mut above = relations.belongs_to(row.as_ref());
                above.retain(|named| !did_name(named));
                missing.extend(planned.missing_above(above).map(|named| (named, false)));
            }
            for (edge, _) in planned
                .edges
                .iter()
                .filter(|(_, edge)| Arc::ptr_eq(edge, row))
            {
                let ends = |row: &Item| edge.ends_of(row.as_ref()).map_err(|e| e.to_string());
                let before = now.map(ends).transpose()?;
                let had = |end: &EntityRef| before.iter().flatten().any(|(_, had, _)| had == end);
                for (_, end, outlives) in ends(row)? {
                    // It goes on without an end that it outlives.
                    if !(stays(&end, Some(row)) || outlives && had(&end)) {
                        missing.push((end, false));
                    }
                }
            }
            if let Some((missing, only_refers)) = missing.first() {
                let what = if *only_refers {
                    "reference"
                } else {
                    "dependency"
                };
                return Err(format!(
                    "undo has a missing {what} {}:{}",
                    missing.entity_type, missing.id
                ));
            }
        }
        Ok(())
    }

    /// Refuses a reversal that moves an end away from an edge that stays.
    fn edges_left(&self, live: &LiveRows<'_>, changes: &Changes) -> Result<(), String> {
        for change in changes.values() {
            let (Some(now), Some(after)) = (&change.now, &change.after) else {
                continue;
            };
            if !live.moves(now, after) {
                continue;
            }
            for (edge, position) in live.needing(now)? {
                let key = key(&edge);
                if !changes.contains_key(&key) && !self.going.contains_key(&key) {
                    let end = EntityRef::new(now.entity_type(), now.id());
                    let lacks = lacks_end(edge.as_ref(), position, &end);
                    return Err(format!("{lacks}, which the undo would move away"));
                }
            }
        }
        Ok(())
    }

    /// What the reversal writes: the rows that it sets and that stay, and the
    /// rows that it removes. A row that it would set and that goes is removed
    /// when it is there, because a deletion reads the row as it is and could
    /// leave it.
    pub(super) fn changes(&self, changes: &Changes) -> Replacement {
        let mut replacement = Replacement::default();
        for (key, change) in changes {
            match (&change.after, &change.now) {
                (Some(after), _) if !self.going.contains_key(key) => {
                    replacement.upserts.push(Arc::clone(after));
                }
                (_, Some(now)) => replacement.deletes.push(Arc::clone(now)),
                _ => {}
            }
        }
        replacement
    }

    /// The rows that go and that the reversal does not name, without the
    /// ones that are as `ensure_for` made them.
    pub(super) fn lost(
        &self,
        live: &LiveRows<'_>,
        changes: &Changes,
        lives: &Lives,
        undone: &[Arc<str>],
    ) -> Vec<EntityRef> {
        let relations = live.server().relations();
        let asked = self.asked(live, changes);
        let unnamed = asked.iter().filter(|row| !changes.contains_key(&row.key));
        unnamed
            .filter(|row| {
                let as_made = lives.stands(&row.key, undone) == Stands::Server { as_made: true };
                let ensured = self
                    .going
                    .get(&row.key)
                    .map(|row| relations.ensured_for(row.as_ref()));
                !(as_made && ensured.flatten().is_some())
            })
            .map(|row| EntityRef::new(row.key.item_type.clone(), row.key.item_id.clone()))
            .collect()
    }
}

/// Who wrote the rows that go with a reversal, as the journal has it.
#[derive(Default)]
pub(super) struct Lives(HashMap<HistoryEntityKey, RowLife>);

impl Lives {
    /// Asks the journal for the ones of `rows` that it was not asked for.
    /// `among` are the transactions that a reversal can take away.
    pub(super) fn read(
        &mut self,
        ctx: &impl UndoReadContext,
        mut rows: Vec<EnsuredRow>,
        among: &[Arc<str>],
    ) -> Result<(), CommandError> {
        rows.retain(|row| !self.0.contains_key(&row.key));
        if rows.is_empty() {
            return Ok(());
        }
        let history = ctx
            .__server_ctx()
            .history_replay()
            .ok_or_else(|| failure(ctx, "durable transaction history is unavailable"))?;
        let lives = aside(|| history.lives(&rows, among)).map_err(|error| failure(ctx, error))?;
        self.0
            .extend(rows.into_iter().map(|row| row.key).zip(lives));
        Ok(())
    }

    /// Whether the journal was asked for each of `rows`.
    pub(super) fn has_all(&self, rows: &[EnsuredRow]) -> bool {
        rows.iter().all(|row| self.0.contains_key(&row.key))
    }

    /// Whose the row is without the transactions `undone`. A row that the
    /// journal was not asked for is not known to be the server's.
    fn stands(&self, key: &HistoryEntityKey, undone: &[Arc<str>]) -> Stands {
        self.0
            .get(key)
            .map_or(Stands::Person, |life| life.without(undone))
    }

    /// Whether `written` can change what was read. A row that a person wrote
    /// stays that, whatever is written.
    pub(super) fn is_outdated(&self, written: &Written, among: &[Arc<str>]) -> bool {
        self.0
            .iter()
            .any(|(key, life)| life.without(among) != Stands::Person && written.rows.contains(key))
    }
}
