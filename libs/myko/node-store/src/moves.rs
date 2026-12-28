//! Rows of a type that has another name now, or that another package defined
//! before.
//!
//! A type states what it was, with `was(...)` in its `#[myko_item]`. The rows
//! under the old name are written under the new one when the store opens, and
//! then removed under the old one. An open that is stopped in between finds
//! both, and the next one goes on.
//!
//! A row can still arrive under the old name later, from a build that knows no
//! other. It is taken in as long as the row is not there. A deletion under the
//! new name counts for it too.
//!
//! When no type of the old package is linked any more, its level still rises
//! to the first major without the type. A build that knows the type under its
//! old name then holds the package and says so. It would otherwise show the
//! rows as gone.

use std::collections::BTreeMap;

use myko::stored::{self, Linked, Source, sources};
use myko_entry::{Authority, Edit, Root, Signer, Subject, TypeName};
use myko_journal::Journal;
use myko_node::{Draft, LevelReading, Node};
use myko_peer::Held as HubJournal;
use serde_json::{Map, Value};

use crate::{
    folder::StartError,
    forms::Kept,
    grouped::Shared,
    levels::{Held, at_level, failed, stopped},
    progress::Progress,
    rows::Row,
};

/// One row under a name its type had before, as this build reads the type.
pub struct Moved {
    package: &'static str,
    now: &'static str,
    from: TypeName,
    subject: Subject,
    row: Map<String, Value>,
    /// The major at which the type took the rows of that name.
    since: u32,
}

/// The type that rows of `package` and `name` are of now, and its package.
pub fn now(package: &str, name: &str) -> Option<(&'static str, &'static str)> {
    sources()
        .find(|(_, source)| source.package == package && source.name == name)
        .map(|(package, source)| (package, source.now))
}

/// Each package that types moved from and that this program does not link,
/// with the first major that has none of them.
pub fn left_behind(packages: &BTreeMap<&'static str, u32>) -> BTreeMap<&'static str, u32> {
    let mut left = BTreeMap::new();
    for (_, source) in sources() {
        if let (Some(from), Some(until)) = (source.moved_from(), source.until)
            && !packages.contains_key(from)
        {
            let least = left.entry(from).or_insert(until);
            *least = until.max(*least);
        }
    }
    left
}

/// Every row under an earlier name. A package that cannot take all of its own
/// is put in `held`. The rows that are `kept` stay where they are.
///
/// # Errors
///
/// Returns an error if the node is stopped.
pub fn find<J: Journal, S: Signer>(
    node: &Node<HubJournal<Shared<J>>, S>,
    root: Root,
    packages: &BTreeMap<&'static str, u32>,
    held: &mut Held,
    kept: &Kept,
) -> Result<Vec<Moved>, StartError> {
    let earlier: BTreeMap<_, _> = sources()
        .map(|(package, source)| {
            (
                (source.package.clone(), source.name.clone()),
                (package, source),
            )
        })
        .collect();
    let mut found = Vec::new();
    if earlier.is_empty() {
        return Ok(found);
    }
    // For each package, the packages it takes rows of.
    let mut taken: BTreeMap<&'static str, Vec<Source>> = BTreeMap::new();
    for (plain, subject) in node.subjects(root)? {
        let key = (plain.package.to_string(), plain.name.to_string());
        let (Some((package, source)), Subject::Entity(id)) = (earlier.get(&key), subject) else {
            continue;
        };
        if kept.has(plain, id) {
            continue;
        }
        let (Some(from), Some(linked)) =
            (at_level(node, &root, plain)?, stored::linked().get(package))
        else {
            continue;
        };
        let shown = Row::of(node.fields(root, &from, subject)?, from.major);
        if shown.is_empty() {
            continue;
        }
        let known = taken.entry(package).or_default();
        if !known
            .iter()
            .any(|known| known.name == source.name && known.package == source.package)
        {
            known.push(source.clone());
        }
        if held.contains_key(package) {
            continue;
        }
        let since = linked.took(source).unwrap_or_default();
        match brought(&shown, linked, source) {
            Ok(row) => found.push(Moved {
                since,
                package,
                now: source.now,
                from,
                subject: subject.clone(),
                row,
            }),
            Err(why) => {
                held.insert(
                    package,
                    format!(
                        "{package}/{} cannot take the row {id} of {from}: {why}",
                        source.now
                    ),
                );
            }
        }
    }
    for (package, sources) in &taken {
        for source in sources {
            let still = packages
                .get(&*source.package)
                .filter(|writes| source.until.is_some_and(|until| **writes < until));
            if let Some(writes) = still {
                held.entry(package).or_insert_with(|| {
                    format!(
                        "{package} takes the rows of {}/{}, and this build links the major \
                         {writes} of that package, which still defines them",
                        source.package, source.name
                    )
                });
            }
        }
    }
    // A package waits for each one it takes rows of, however long the line.
    while let Some((package, from)) = taken.iter().find_map(|(package, sources)| {
        let from = sources
            .iter()
            .find(|source| held.contains_key(&*source.package))?;
        (!held.contains_key(package)).then_some((*package, from))
    }) {
        held.insert(
            package,
            format!(
                "{package} takes the rows of {}/{}, and that package is held",
                from.package, from.name
            ),
        );
    }
    found.retain(|moved| !held.contains_key(moved.package));
    Ok(found)
}

/// The row as its type has it now.
fn brought(
    shown: &Row<'_>,
    linked: &Linked,
    source: &Source,
) -> Result<Map<String, Value>, String> {
    let mut row = Map::new();
    for (field, value, major) in shown.values() {
        if let Some(value) = linked.bring(source, major, field, value)? {
            let value = serde_json::from_slice(&value)
                .map_err(|error| format!("field {field} is not JSON: {error}"))?;
            row.insert(field.to_owned(), value);
        }
    }
    Ok(row)
}

/// The raise of each package that types left and that this program does not
/// link, to the first major without them.
///
/// # Errors
///
/// Returns an error if the node is stopped.
pub fn to_leave<J: Journal, S: Signer>(
    node: &Node<HubJournal<Shared<J>>, S>,
    root: Root,
    packages: &BTreeMap<&'static str, u32>,
    held: &Held,
) -> Result<Vec<(&'static str, u32)>, StartError> {
    let mut raises = Vec::new();
    for (package, until) in left_behind(packages) {
        let waits =
            sources().any(|(to, source)| source.package == package && held.contains_key(to));
        match node.level(&root, package) {
            LevelReading::Stopped => return Err(stopped(node)),
            LevelReading::At(level) if level < until && !waits => raises.push((package, until)),
            // A store that this build began. An older one would otherwise
            // write rows under the old name beside those it does not see.
            LevelReading::Unrecorded if !waits => raises.push((package, until)),
            _ => {}
        }
    }
    Ok(raises)
}

/// Writes each row under its type's name now, and removes it under the one
/// before.
///
/// # Errors
///
/// Returns an error if an entry could not be written. What was written stands,
/// and the next open goes on from there.
pub fn write<J: Journal, S: Signer>(
    node: &mut Node<HubJournal<Shared<J>>, S>,
    root: Root,
    packages: &BTreeMap<&'static str, u32>,
    found: Vec<Moved>,
    progress: &Progress,
) -> Result<(), StartError> {
    let mut count: BTreeMap<(String, &str), u64> = BTreeMap::new();
    let total = found.len();
    for (done, moved) in found.into_iter().enumerate() {
        progress.at(
            moved.package,
            "writing rows under the new name of their type",
            (done, total),
        );
        let Some(level) = packages.get(moved.package) else {
            continue;
        };
        let to = TypeName::new(moved.package, moved.now, *level);
        let there = Row::of(node.fields(root, &to, &moved.subject)?, to.major);
        let is_new = there.is_empty();
        let edit = there
            .set(&moved.row)
            .map_err(|error| StartError::Level(format!("{to}: {error}")))?;
        // The row was here, and somebody deleted it. An older build does not
        // know of that, and what it wrote does not bring the row back.
        let is_deleted = is_new
            && node
                .removed_at(root, &to, &moved.subject)?
                .is_some_and(|major| major >= moved.since);
        if is_deleted {
            tracing::warn!(
                from = %moved.from,
                to = %to,
                row = ?moved.subject,
                "removed a row under the old name of its type; it was deleted under the new one"
            );
        } else if let Some(edit) = edit {
            if !is_new {
                tracing::error!(
                    from = %moved.from,
                    to = %to,
                    row = ?moved.subject,
                    "a row exists under both names of its type and they differ; the one under \
                     the old name was not loaded and stays in the journal"
                );
                continue;
            }
            put(node, root, to, moved.subject.clone(), edit)?;
        }
        let old = Row::of(
            node.fields(root, &moved.from, &moved.subject)?,
            moved.from.major,
        );
        if let Some(edit) = old.remove() {
            put(node, root, moved.from.clone(), moved.subject, edit)?;
        }
        let count = count
            .entry((moved.from.to_string(), moved.now))
            .or_default();
        *count = count.saturating_add(1);
    }
    for ((from, now), rows) in count {
        tracing::warn!(
            from,
            now,
            rows,
            "wrote the rows of a type under its new name"
        );
    }
    Ok(())
}

fn put<J: Journal, S: Signer>(
    node: &mut Node<HubJournal<Shared<J>>, S>,
    root: Root,
    ty: TypeName,
    subject: Subject,
    edit: Edit,
) -> Result<(), StartError> {
    let draft = Draft {
        ty,
        subject,
        edit,
        authority: Authority::Relaxed,
    };
    node.write_seen(root, draft)
        .map(drop)
        .map_err(|error| failed(&error))
}
