//! The level of each package under the store's root.
//!
//! A level is the major of a package that rows are written at. The node keeps
//! it, and this module decides what the store does about it when it opens:
//!
//! | The root's level | The store |
//! | --- | --- |
//! | none | records the major this build defines the package at |
//! | that major | does nothing |
//! | below that major | rewrites the rows with this build's [`Readers`] and raises the level, in one decision |
//! | below it, and a reader is missing or refuses a value | holds the package |
//! | above that major | holds the package |
//! | none or below, and the owner has other voters too | holds the package |
//!
//! To hold a package is to keep its rows in the journal, hand none of them to
//! the server, and refuse every write of its types. Other packages go on.
//!
//! While the store's node is the one voter of its owner, it decides a level when
//! it opens. With others it cannot, and it must not wait for them, so it opens
//! and holds the package until the voters have decided. A level never goes down.

use std::{collections::BTreeMap, sync::Arc};

use myko_entry::{Act, Motion, Root, Signer, TypeName};
use myko_journal::Journal;
pub use myko_node::Upgrade;
use myko_node::{Build, LevelReading, Node, Outcome, WriteError};

use crate::{folder::StartError, grouped::Shared};

/// What reads the values of an older major: for each package and major, the
/// function that gives a value as the next major has it.
///
/// An application that takes a new major of a package whose rows it stores
/// states one for each major on the way. Where a type did not change, the
/// function returns its value as it is.
#[derive(Clone, Default)]
pub struct Readers(Vec<(String, u32, Upgrade)>);

impl Readers {
    /// These readers, and one for the values of `package` at `major`.
    #[must_use]
    pub fn reading(mut self, package: &str, major: u32, upgrade: Upgrade) -> Self {
        self.0.push((package.to_owned(), major, upgrade));
        self
    }

    /// What this program reads. The node hands values out as bytes, and the
    /// store reads them, so the store checks each level itself.
    pub(crate) fn build(self, packages: &BTreeMap<&'static str, u32>) -> Build {
        let build = packages
            .iter()
            .fold(Build::opaque(), |build, (package, major)| {
                build.reading(package, *major)
            });
        self.0
            .into_iter()
            .fold(build, |build, (package, major, upgrade)| {
                build.upgrading(&package, major, upgrade)
            })
    }
}

/// Every package that defines a type here, and its major.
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

/// Decides the levels, which a sole voter does at once.
fn raise<J: Journal, S: Signer>(
    node: &mut Node<Shared<J>, S>,
    root: Root,
    raises: &BTreeMap<Arc<str>, u32>,
) -> Result<(), StartError> {
    let failed = |error: WriteError| StartError::Level(error.to_string());
    let (draft, version) = node
        .draft_levels(root, raises)
        .map_err(|error| failed(error.into()))?;
    let motion = Motion::from(&draft);
    let wanted = motion.hash();
    let step = node.decide(root, motion, version).map_err(failed)?;
    let is_decided = step.outcomes.iter().any(|outcome| match outcome {
        Outcome::Decided { finished, entries } => {
            !entries.is_empty()
                && finished
                    .decision
                    .leaves()
                    .iter()
                    .any(|leaf| match &leaf.act {
                        Act::Change(change) => change.motion.hash() == wanted,
                        _ => false,
                    })
        }
        _ => false,
    });
    if !is_decided {
        return Err(StartError::Level(format!(
            "the store's node did not decide the level alone: {:?}",
            step.outcomes
        )));
    }
    Ok(())
}

/// Brings the level of each package to the major this build defines it at,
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
) -> Result<BTreeMap<&'static str, String>, StartError> {
    let failed = |error: WriteError| StartError::Level(error.to_string());
    let owner = node.owner_of(&root).map_err(|error| failed(error.into()))?;
    let is_alone = match owner {
        Some(owner) => node
            .list_of(owner)
            .map_err(|error| failed(error.into()))?
            .is_some_and(|list| list.voters() == 1 && list.voter(&node.id()).is_some()),
        None => false,
    };
    let mut raises = BTreeMap::new();
    let mut moved = Vec::new();
    let mut held = BTreeMap::new();
    for (package, reads) in packages {
        let level = node.level(&root, package);
        let is_lower = match level {
            LevelReading::Unrecorded => true,
            LevelReading::At(level) => level < *reads,
            _ => false,
        };
        if is_lower && !is_alone {
            held.insert(
                *package,
                format!(
                    "this build defines {package} at major {reads}, and the store's rows are not at \
                     it. The store's node cannot decide that without the other voters"
                ),
            );
            continue;
        }
        if let LevelReading::At(from) = level
            && from < *reads
        {
            // Said before anything is written, so that whoever finds a level
            // raised by a process that died finds the reason too.
            tracing::warn!(
                package,
                from,
                to = reads,
                "raising the package's level if every row can be read; this cannot be undone, \
                 and a build of the older major holds the package's rows from then on"
            );
        }
        match level {
            LevelReading::Unrecorded => {
                raises.insert(Arc::from(*package), *reads);
            }
            LevelReading::At(level) if level < *reads => {
                match node.migrate(root, package, *reads) {
                    Ok(migration) => {
                        moved.push((*package, level, *reads, migration.values.len()));
                        raises.insert(Arc::from(*package), *reads);
                    }
                    Err(WriteError::Level(why)) => {
                        held.insert(
                            *package,
                            format!(
                                "the store's rows of {package} are at major {level}, and this \
                                 build defines it at {reads} and cannot bring them there: {why}"
                            ),
                        );
                    }
                    Err(error) => return Err(failed(error)),
                }
            }
            LevelReading::At(level) if level > *reads => {
                held.insert(
                    *package,
                    format!(
                        "the store's rows of {package} are at major {level}, and this build \
                         defines it at {reads}. It needs a newer build"
                    ),
                );
            }
            LevelReading::Stopped => return Err(stopped(node)),
            LevelReading::At(_) | LevelReading::Held { .. } | LevelReading::NotLinked { .. } => {}
        }
    }
    if !raises.is_empty() {
        raise(node, root, &raises)?;
    }
    node.journal().flush()?;
    // Said only now that it is on the disk.
    for (package, from, to, changes) in moved {
        tracing::warn!(package, from, to, changes, "raised the package's level");
    }
    for why in held.values() {
        tracing::error!(
            %why,
            "holding a package: its rows stay in the journal, the server does not get them, and \
             writes of its types are refused"
        );
    }
    Ok(held)
}

/// Why a node that answers [`LevelReading::Stopped`] is stopped.
fn stopped<J: Journal, S: Signer>(node: &Node<Shared<J>, S>) -> StartError {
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
