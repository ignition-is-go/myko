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
//! are, since the rows it would write name a major they are not of. Whether a
//! release has the major plays no part. What two builds can disagree on then
//! is in [`crate::forms`].
//!
//! To hold a package is to keep its rows in the journal, hand none of them to
//! the server, and refuse every write of its types. Other packages go on.
//!
//! The store's node is the one node its owner designates and nothing is sent
//! to another, so no other holder can be left behind by a raise. A level
//! never goes down.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use myko::stored::{self, Linked, Unread};
use myko_entry::{Motion, Root, Signer, TypeName};
use myko_journal::Journal;
pub use myko_node::Upgrade;
use myko_node::{Build, LevelReading, LevelRefused, Lift, Node, Outcome, WriteError};
use myko_peer::Held as HubJournal;

use crate::{
    folder::StartError,
    forms::{Forms, Kept},
    grouped::Shared,
    moves,
    progress::Progress,
};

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
    pub(crate) fn build(self, packages: &BTreeMap<&'static str, u32>) -> Build {
        let has_problems = |package: &str| unfit(package).is_some();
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

/// Why each held package is held under one root.
pub type Held = BTreeMap<&'static str, String>;

/// Why each held package is held, under each root whose levels this node
/// decides.
pub struct HeldPackages {
    private: Root,
    /// What this build writes no row of, whatever the store has.
    unfit: Held,
    /// Roots that hold something more.
    roots: HashMap<Root, Held>,
    decided: HashSet<Root>,
}

impl HeldPackages {
    pub const fn private(&self) -> Root {
        self.private
    }

    /// Why the package is held under every root.
    pub fn anywhere(&self, package: &str) -> Option<&String> {
        self.unfit.get(package)
    }

    pub fn under(&self, root: &Root, package: &str) -> Option<&String> {
        self.of(root).get(package)
    }

    /// All that is held under the root.
    pub fn of(&self, root: &Root) -> &Held {
        self.roots.get(root).unwrap_or(&self.unfit)
    }

    /// Whether this node decided the levels of the root as it opened.
    pub fn decides(&self, root: &Root) -> bool {
        self.decided.contains(root)
    }

    /// Each reason once.
    pub fn reasons(&self) -> BTreeSet<&str> {
        let all = self
            .unfit
            .values()
            .chain(self.roots.values().flat_map(BTreeMap::values));
        all.map(String::as_str).collect()
    }
}

/// Why this build writes no row of `package`, whatever the store has.
fn unfit(package: &str) -> Option<String> {
    let problems = stored::linked().get(package)?.problems();
    (!problems.is_empty()).then(|| {
        format!(
            "this build's stored-types.txt of {package} does not say how to write its rows: {}",
            problems.join("; ")
        )
    })
}

/// A level that was raised: the package, its majors before and now, and how
/// many changes that took.
type Raised = (&'static str, u32, u32, usize);

/// Settles the levels under each of `roots`, the private one first, and stores
/// what that writes. See [`settle_one`].
///
/// # Errors
///
/// Returns an error if the journal fails or a decision is not accepted.
pub fn settle<J: Journal, S: Signer>(
    node: &mut Node<HubJournal<Shared<J>>, S>,
    roots: &[Root],
    packages: &BTreeMap<&'static str, u32>,
    (forms, kept): (&mut Forms, &Kept),
    logged_every: Option<Duration>,
) -> Result<HeldPackages, StartError> {
    let private = roots.first();
    let private = *private.ok_or_else(|| StartError::Level("the store has no root".to_owned()))?;
    let unfit: Held = packages
        .keys()
        .filter_map(|package| Some((*package, unfit(package)?)))
        .collect();
    let mut held = HeldPackages {
        private,
        unfit,
        roots: HashMap::new(),
        decided: roots.iter().copied().collect(),
    };
    let progress = Progress::start(logged_every)?;
    let mut raised = Vec::new();
    for root in roots {
        let of_root = settle_one(node, *root, packages, (forms, kept), &progress, &mut raised)?;
        if of_root != held.unfit {
            held.roots.insert(*root, of_root);
        }
    }
    progress.then("storing the rows and the levels");
    node.journal().below().flush()?;
    progress.pause();
    // Said only now that it is on the disk.
    let mut told: BTreeMap<(&str, u32, u32), (usize, usize)> = BTreeMap::new();
    for (package, from, to, changes) in raised {
        let (roots, all) = told.entry((package, from, to)).or_default();
        *roots = roots.saturating_add(1);
        *all = all.saturating_add(changes);
    }
    for ((package, from, to), (roots, changes)) in told {
        tracing::warn!(
            package,
            from,
            to,
            roots,
            changes,
            "raised the package's level"
        );
    }
    Ok(held)
}

/// Brings the level of each package to the major this build writes it at,
/// where it can, and returns why each other package is held. The rows that are
/// `kept` stay at the major they have.
///
/// What it wrote waits for a flush. It can be stopped at any point: the next
/// open goes on from there, and nothing of a rewrite shows before
/// the decision that raises the level.
///
/// A raise says how many rows are ahead and how far it is, and adds itself to
/// `done`.
///
/// # Errors
///
/// Returns an error if the journal fails or the decision is not accepted.
fn settle_one<J: Journal, S: Signer>(
    node: &mut Node<HubJournal<Shared<J>>, S>,
    root: Root,
    packages: &BTreeMap<&'static str, u32>,
    (forms, kept): (&mut Forms, &Kept),
    progress: &Progress,
    done: &mut Vec<Raised>,
) -> Result<Held, StartError> {
    let mut held = in_the_way(node, root, packages)?;
    // Found out before anything is written, so that a package whose rows
    // cannot all come along keeps the level it has.
    moves::find(node, root, packages, &mut held, kept)?;
    let next = node.journal().below().next_position()?.get();
    forms.begin(node, root, (packages, &held), next, kept)?;

    let mut raises = BTreeMap::new();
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
                    raises.insert(Arc::from(*package), *writes);
                    let tell = |done, rows| {
                        if done == 0 {
                            // Said before anything is written, so that whoever
                            // finds a level raised by a process that died finds
                            // the reason too.
                            tracing::warn!(
                                package,
                                from = level,
                                to = writes,
                                rows,
                                "raising the package's level; this cannot be undone, and a build \
                                 of the older major holds the package's rows from then on"
                            );
                        }
                        progress.at(package, "writing the rows", (done, rows));
                    };
                    let migration = node
                        .migrate_telling(root, package, *writes, tell)
                        .map_err(|error| failed(&error))?;
                    done.push((*package, level, *writes, migration.values.len()));
                } else if matches!(node.left_to_migrate(root, package, *writes), Ok(1..)) {
                    // A value that no reader takes stays as it is, and its row
                    // is one that does not decode.
                    let tell = |done, rows| {
                        if done == 0 {
                            tracing::warn!(
                                package,
                                to = writes,
                                rows,
                                "writing rows of an older major that came after the package's \
                                 level was raised"
                            );
                        }
                        progress.at(package, "writing the rows that came after", (done, rows));
                    };
                    node.migrate_telling(root, package, *writes, tell)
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
    let found = moves::find(node, root, packages, &mut held, kept)?;
    moves::write(node, root, packages, found, progress)?;
    Ok(held)
}

/// Gives a root that has just been founded the level of each package that
/// has none there, which is the major this build writes it at. The founding
/// gives the package of the root's type its level, and a row of another
/// package below it needs one too.
///
/// It changes nothing when every package has a level, so it can be called
/// again after a journal that failed.
///
/// # Errors
///
/// Returns an error if the journal fails or the decision is not accepted.
pub fn open_root<J: Journal, S: Signer>(
    node: &mut Node<HubJournal<Shared<J>>, S>,
    root: Root,
    packages: &BTreeMap<&'static str, u32>,
    held: &Held,
) -> Result<(), StartError> {
    let mut raises = BTreeMap::new();
    for (package, writes) in packages {
        match node.level(&root, package) {
            LevelReading::Unrecorded if !held.contains_key(package) => {
                raises.insert(Arc::from(*package), *writes);
            }
            LevelReading::Stopped => return Err(stopped(node)),
            _ => {}
        }
    }
    if raises.is_empty() {
        return Ok(());
    }
    raise(node, root, &raises)
}

/// Decides one change that raises each of these packages.
///
/// The node signs that this build reads each new major, and decides nothing
/// without that. So a package this build does not state, as one that is held,
/// cannot be raised from here, whoever asks.
fn raise<J: Journal, S: Signer>(
    node: &mut Node<HubJournal<Shared<J>>, S>,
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
    node: &Node<HubJournal<Shared<J>>, S>,
    root: Root,
    packages: &BTreeMap<&'static str, u32>,
) -> Result<Held, StartError> {
    let mut held = BTreeMap::new();
    for (package, writes) in packages {
        if let Some(why) = unfit(package) {
            held.insert(*package, why);
            continue;
        }
        match node.level(&root, package) {
            LevelReading::At(level) if level < *writes => {
                tracing::info!(
                    package,
                    from = level,
                    to = writes,
                    "looking whether this build reads every row of an older major"
                );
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
pub fn stopped<J: Journal, S: Signer>(node: &Node<HubJournal<Shared<J>>, S>) -> StartError {
    let why = node.failure().map(ToString::to_string).unwrap_or_default();
    StartError::Level(format!("the node is stopped: {why}"))
}

/// `ty` at the level its package has under `root`. `None` when it has none.
///
/// # Errors
///
/// Returns an error if the node is stopped, which says nothing of the level.
pub fn at_level<J: Journal, S: Signer>(
    node: &Node<HubJournal<Shared<J>>, S>,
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
