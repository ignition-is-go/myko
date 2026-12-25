//! The level of each package under the store's root.
//!
//! A level is the major of a package that rows are written at. The node keeps
//! it. The major a build writes and what it reads of older ones come from the
//! package's `stored-types.txt`, by way of [`myko::stored`]. This module
//! decides what the store does about a level when it opens:
//!
//! | The root's level | The store |
//! | --- | --- |
//! | none | records the major this build writes the package at |
//! | that major | rewrites what arrived in an older shape, where it can |
//! | below that major | rewrites the rows and raises the level, in one decision |
//! | below it, and a reader is missing or refuses a value | holds the package |
//! | above that major | holds the package |
//!
//! It also holds a package whose file does not describe its types as they
//! are, since the rows it would write name a major they are not of. And it
//! holds one whose newest major no release has. A later build can give that
//! major another shape, and would read the rows of this one wrong. Only a
//! store that is said to be for such builds takes them, by
//! [`UNRELEASED_ENV`](crate::UNRELEASED_ENV). A type that was added since the
//! last release is held in the same way, and the others of its package go on.
//!
//! To hold a package is to keep its rows in the journal, hand none of them to
//! the server, and refuse every write of its types. Other packages go on.
//!
//! The store's node is the one node its owner designates and nothing is sent
//! to another, so no other holder can be left behind by a raise. A level
//! never goes down.

use std::{collections::BTreeMap, sync::Arc};

use myko::stored::{self, Linked, Unread};
use myko_entry::{Motion, Root, Signer, TypeName};
use myko_journal::Journal;
pub use myko_node::Upgrade;
use myko_node::{Build, LevelReading, LevelRefused, Lift, Node, Outcome, WriteError};

use crate::{folder::StartError, grouped::Shared, moves};

/// What reads the values of an older major, for a package that has no
/// `stored-types.txt`: for each package and major, the function that gives a
/// value as the next major has it.
///
/// A package with that file brings its own readers, and one stated here takes
/// their place.
#[derive(Clone, Default)]
pub struct Readers(Vec<(String, u32, Upgrade)>);

/// A build that states the major it reads of each of `packages`, and the first
/// major of each package that types left. `left` has the packages that take
/// those types.
///
/// Whoever decides on a level believes what is stated here. So nothing is
/// stated of a package that this build would hold.
fn stating(
    packages: &BTreeMap<&'static str, u32>,
    left: Vec<(&'static str, u32, Vec<&'static str>)>,
    has_problems: impl Fn(&str) -> bool,
) -> Build {
    let written = packages
        .iter()
        .filter(|(package, _)| !has_problems(package))
        .map(|(package, major)| (*package, *major));
    let left = left
        .into_iter()
        .filter(|(_, _, takers)| !takers.iter().any(|taker| has_problems(taker)))
        .map(|(package, until, _)| (package, until));
    written
        .chain(left)
        .fold(Build::opaque(), |build, (package, major)| {
            build.reading(package, major)
        })
}

impl Readers {
    /// These readers, and one for the values of `package` at `major`.
    #[must_use]
    pub fn reading(mut self, package: &str, major: u32, upgrade: Upgrade) -> Self {
        self.0.push((package.to_owned(), major, upgrade));
        self
    }

    /// What this program reads. The node hands values out as bytes, and the
    /// store reads them, so the store checks each level itself.
    ///
    /// A package with problems is not stated, so this node signs no level of
    /// it and tells nobody that it reads one.
    pub(crate) fn build(
        self,
        packages: &BTreeMap<&'static str, u32>,
        takes_unreleased: bool,
    ) -> Build {
        let has_problems = |package: &str| unfit(package, takes_unreleased).is_some();
        let left = moves::left_behind(packages)
            .into_iter()
            .map(|(package, until)| {
                let takers = stored::sources().filter(|(_, source)| source.package == package);
                (package, until, takers.map(|(to, _)| to).collect())
            });
        let mut build = stating(packages, left.collect(), has_problems);
        for package in packages.keys().filter(|package| !has_problems(package)) {
            if let Some(linked) = stored::linked().get(package) {
                for older in linked.older() {
                    build = build.lifting(package, older, lift(linked));
                }
            }
        }
        self.0
            .into_iter()
            .fold(build, |build, (package, major, upgrade)| {
                build.upgrading(&package, major, upgrade)
            })
    }
}

fn lift(linked: &'static Linked) -> Lift {
    Arc::new(move |ty, field, value| {
        linked
            .read(&ty.name, ty.major, field, value)
            .map_err(|Unread| LevelRefused::Unreadable {
                ty: ty.clone(),
                field: field.to_owned(),
            })
    })
}

/// Every package that defines a type here, and the major its rows are written
/// at.
///
/// # Errors
///
/// Refuses a package linked at two majors. A root has one level for each
/// package, so the types of one of the two could not be written.
pub fn packages() -> Result<BTreeMap<&'static str, u32>, StartError> {
    myko::item::item_packages()
        .into_iter()
        .map(|(package, majors)| {
            let mut all = majors.iter();
            match (all.next(), all.next()) {
                (Some(major), None) => Ok((package, *major)),
                _ => Err(StartError::PackageLinkedTwice {
                    package,
                    majors: majors.into_iter().collect(),
                }),
            }
        })
        .collect()
}

/// Why each held package is held.
pub type HeldPackages = BTreeMap<&'static str, String>;

/// What the store holds, and why.
#[derive(Debug, Default)]
pub struct Holding {
    pub packages: HeldPackages,
    /// Types of packages that are not held, by package and name.
    pub types: BTreeMap<&'static str, BTreeMap<&'static str, String>>,
}

impl Holding {
    /// Why no row of the type `name` of `package` is written.
    pub fn why(&self, package: &str, name: &str) -> Option<&str> {
        self.packages
            .get(package)
            .or_else(|| self.types.get(package)?.get(name))
            .map(String::as_str)
    }

    /// Every reason, each once.
    pub fn reasons(&self) -> impl Iterator<Item = &str> {
        self.packages
            .values()
            .chain(self.types.values().flat_map(BTreeMap::values))
            .map(String::as_str)
    }
}

/// `packages`, and each type that was added since the last release.
pub fn holding(packages: HeldPackages, takes_unreleased: bool) -> Holding {
    let mut types = BTreeMap::new();
    for (package, linked) in stored::linked() {
        if takes_unreleased || packages.contains_key(package) {
            continue;
        }
        let open = linked.open_types();
        let open: BTreeMap<_, _> = open
            .map(|name| (name, unreleased(&format!("{package}/{name}"))))
            .collect();
        types.insert(*package, open);
    }
    Holding { packages, types }
}

fn unreleased(what: &str) -> String {
    format!(
        "no release has {what} yet, so a later build can store it in another shape. Set {}=1 for \
         a store that only builds before a release open, as in development",
        crate::UNRELEASED_ENV
    )
}

/// Why this build writes no row of `package`, whatever the store has.
fn unfit(package: &str, takes_unreleased: bool) -> Option<String> {
    let linked = stored::linked().get(package)?;
    let problems = linked.problems();
    if !problems.is_empty() {
        return Some(format!(
            "this build's stored-types.txt of {package} does not say how to write its rows: {}",
            problems.join("; ")
        ));
    }
    let major = linked.major().filter(|_| linked.is_open())?;
    (!takes_unreleased).then(|| unreleased(&format!("major {major} of {package}")))
}

/// Brings the level of each package to the major this build writes it at,
/// where it can, and returns why each other package is held.
///
/// What it wrote is durable when it returns. It can be stopped at any point:
/// the next open goes on from there, and nothing of a rewrite shows before
/// the decision that raises the level.
///
/// # Errors
///
/// Returns an error if the journal fails or the decision is not accepted.
pub fn settle<J: Journal, S: Signer>(
    node: &mut Node<Shared<J>, S>,
    root: Root,
    packages: &BTreeMap<&'static str, u32>,
    takes_unreleased: bool,
) -> Result<HeldPackages, StartError> {
    let mut held = in_the_way(node, root, packages, takes_unreleased)?;
    // Found out before anything is written, so that a package whose rows
    // cannot all come along keeps the level it has.
    moves::find(node, root, packages, &mut held)?;

    let mut raises = BTreeMap::new();
    let mut done = Vec::new();
    for (package, writes) in packages
        .iter()
        .filter(|(package, _)| !held.contains_key(*package))
    {
        match node.level(&root, package) {
            LevelReading::Unrecorded => {
                raises.insert(Arc::from(*package), *writes);
            }
            LevelReading::At(level) => {
                if level < *writes {
                    // Said before anything is written, so that whoever finds
                    // a level raised by a process that died finds the reason
                    // too.
                    tracing::warn!(
                        package,
                        from = level,
                        to = writes,
                        "raising the package's level; this cannot be undone, and a build of the \
                         older major holds the package's rows from then on"
                    );
                    raises.insert(Arc::from(*package), *writes);
                    let migration = node
                        .migrate(root, package, *writes)
                        .map_err(|error| failed(&error))?;
                    done.push((*package, level, *writes, migration.values.len()));
                } else if matches!(node.left_to_migrate(root, package, *writes), Ok(1..)) {
                    // A value that no reader takes stays as it is, and its row
                    // is one that does not decode.
                    node.migrate(root, package, *writes)
                        .map_err(|error| failed(&error))?;
                }
            }
            LevelReading::Stopped => return Err(stopped(node)),
            LevelReading::Held { .. } | LevelReading::NotLinked { .. } => {}
        }
    }
    for (package, until) in moves::to_leave(node, root, packages, &held)? {
        tracing::warn!(
            package,
            to = until,
            "raising the level of a package whose types another one has now; this cannot be undone"
        );
        raises.insert(Arc::from(package), until);
    }
    if !raises.is_empty() {
        raise(node, root, &raises)?;
    }
    node.journal().flush()?;
    // Said only now that it is on the disk.
    for (package, from, to, changes) in done {
        tracing::warn!(package, from, to, changes, "raised the package's level");
    }

    let found = moves::find(node, root, packages, &mut held)?;
    moves::write(node, root, packages, found)?;
    node.journal().flush()?;
    Ok(held)
}

/// Decides one change that raises each of these packages.
///
/// The node signs that this build reads each new major, and decides nothing
/// without that. So a package this build does not state, as one that is held,
/// cannot be raised from here, whoever asks.
fn raise<J: Journal, S: Signer>(
    node: &mut Node<Shared<J>, S>,
    root: Root,
    raises: &BTreeMap<Arc<str>, u32>,
) -> Result<(), StartError> {
    let (draft, version) = node
        .draft_levels(root, raises)
        .map_err(|error| failed(&error.into()))?;
    let motion = Motion::from(&draft);
    let wanted = motion.hash();
    // A store's node is the only voter of its owner, so this is decided when
    // it returns.
    let step = node
        .decide(root, motion, version)
        .map_err(|error| failed(&error))?;
    match step.outcome {
        Some(Outcome::Decided {
            finished,
            entry: Some(_),
        }) if finished.motion.hash() == wanted => Ok(()),
        other => Err(StartError::Level(format!(
            "the store's node did not decide the level alone: {other:?}"
        ))),
    }
}

/// Why each package that this build cannot write is held.
fn in_the_way<J: Journal, S: Signer>(
    node: &Node<Shared<J>, S>,
    root: Root,
    packages: &BTreeMap<&'static str, u32>,
    takes_unreleased: bool,
) -> Result<HeldPackages, StartError> {
    let mut held = BTreeMap::new();
    for (package, writes) in packages {
        if let Some(why) = unfit(package, takes_unreleased) {
            held.insert(*package, why);
            continue;
        }
        match node.level(&root, package) {
            LevelReading::At(level) if level < *writes => {
                match node.left_to_migrate(root, package, *writes) {
                    Ok(_) => {}
                    Err(WriteError::Level(why)) => {
                        held.insert(
                            *package,
                            format!(
                                "the store's rows of {package} are at major {level}, and this \
                                 build writes it at {writes} and cannot bring them there: {why}"
                            ),
                        );
                    }
                    Err(error) => return Err(failed(&error)),
                }
            }
            LevelReading::At(level) if level > *writes => {
                held.insert(
                    *package,
                    format!(
                        "the store's rows of {package} are at major {level}, and this build \
                         writes it at {writes}. It needs a newer build"
                    ),
                );
            }
            LevelReading::Stopped => return Err(stopped(node)),
            LevelReading::Unrecorded
            | LevelReading::At(_)
            | LevelReading::Held { .. }
            | LevelReading::NotLinked { .. } => {}
        }
    }
    Ok(held)
}

pub fn failed(error: &WriteError) -> StartError {
    StartError::Level(error.to_string())
}

/// Why a node that answers [`LevelReading::Stopped`] is stopped.
pub fn stopped<J: Journal, S: Signer>(node: &Node<Shared<J>, S>) -> StartError {
    let why = node.failure().map(ToString::to_string).unwrap_or_default();
    StartError::Level(format!("the node is stopped: {why}"))
}

/// `ty` at the level its package has under `root`. `None` when it has none.
///
/// # Errors
///
/// Returns an error if the node is stopped, which says nothing of the level.
pub fn at_level<J: Journal, S: Signer>(
    node: &Node<Shared<J>, S>,
    root: &Root,
    ty: &TypeName,
) -> Result<Option<TypeName>, StartError> {
    match node.level(root, &ty.package) {
        LevelReading::At(level) => Ok(Some(TypeName {
            major: level,
            ..ty.clone()
        })),
        LevelReading::Stopped => Err(stopped(node)),
        LevelReading::Unrecorded | LevelReading::Held { .. } | LevelReading::NotLinked { .. } => {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::stating;

    #[test]
    fn a_build_states_nothing_of_a_package_it_would_hold() {
        let packages = BTreeMap::from([("whole", 3), ("broken", 2)]);
        let left = vec![
            ("left", 5, vec!["whole"]),
            ("left-to-broken", 6, vec!["whole", "broken"]),
        ];
        let build = stating(&packages, left, |package| package == "broken");
        let stated = format!("{build:?}");
        assert!(
            stated.contains(r#"packages: {"left": 5, "whole": 3}"#),
            "{stated}"
        );
    }
}
