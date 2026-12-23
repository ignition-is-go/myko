//! The level of each package under each root, and what this build reads.
//!
//! The level is one number for a whole package. Every read of every type of
//! the package takes it from here, so two types of one package cannot be at
//! different levels. It is the greatest of the majors that the root's
//! founding and its accepted level decisions name, so it is the same in
//! every order of arrival and it never goes down.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

use myko_entry::{Control, Entry, EntryId, MigrationId, RecordVersion, Root, TypeName};

/// Reads one field's value of a type at one major and gives it as the next
/// major has it. `None` when the value is not one the type can hold.
///
/// It must be pure. Two nodes that migrate one value then write one value.
pub type Upgrade = Arc<dyn Fn(&TypeName, &str, &[u8]) -> Option<Vec<u8>> + Send + Sync>;

/// A type by its package and its name, whatever its major.
type TypeKey = (Arc<str>, Arc<str>);

/// What the program a node runs in was built to read.
#[derive(Clone)]
pub struct Build {
    /// The newest major of each package. `None` for a build that hands every
    /// value out as bytes.
    packages: Option<BTreeMap<Arc<str>, u32>>,
    upgrades: BTreeMap<(Arc<str>, u32), Upgrade>,
    /// The fields each type has in this build, by package and name.
    fields: BTreeMap<TypeKey, BTreeSet<Arc<str>>>,
    controls: BTreeSet<Arc<str>>,
    requires: BTreeMap<(Arc<str>, u32), BTreeMap<Arc<str>, u32>>,
}

impl fmt::Debug for Build {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Build")
            .field("packages", &self.packages)
            .field("controls", &self.controls)
            .finish_non_exhaustive()
    }
}

impl Build {
    /// A build that links no type. It stores and passes on what it is given.
    #[must_use]
    pub const fn storing() -> Self {
        Self {
            packages: Some(BTreeMap::new()),
            upgrades: BTreeMap::new(),
            fields: BTreeMap::new(),
            controls: BTreeSet::new(),
            requires: BTreeMap::new(),
        }
    }

    /// A build that hands values out as bytes and leaves reading them to its
    /// caller, so no level is above it.
    #[must_use]
    pub const fn opaque() -> Self {
        Self {
            packages: None,
            upgrades: BTreeMap::new(),
            fields: BTreeMap::new(),
            controls: BTreeSet::new(),
            requires: BTreeMap::new(),
        }
    }

    /// This build with `package` linked, up to and including `newest`. A
    /// build reads every major before the newest it links.
    #[must_use]
    pub fn reading(mut self, package: &str, newest: u32) -> Self {
        self.packages
            .get_or_insert_with(BTreeMap::new)
            .insert(package.into(), newest);
        self
    }

    /// This build with the function that takes a value of `package` from
    /// `major` to the one after it.
    #[must_use]
    pub fn upgrading(mut self, package: &str, major: u32, upgrade: Upgrade) -> Self {
        self.upgrades.insert((package.into(), major), upgrade);
        self
    }

    /// This build with the fields it knows of `ty`.
    #[must_use]
    pub fn knowing(mut self, ty: &TypeName, fields: &[&str]) -> Self {
        self.fields.insert(
            (Arc::clone(&ty.package), Arc::clone(&ty.name)),
            fields.iter().map(|field| (*field).into()).collect(),
        );
        self
    }

    /// This build with a reader for one more control type, written as its
    /// name, `@` and its form number.
    #[must_use]
    pub fn controlled_by(mut self, control: &str) -> Self {
        self.controls.insert(control.into());
        self
    }

    /// This build with what its package manager says of `package` at
    /// `major`: it needs `other` at `at_least` or later.
    #[must_use]
    pub fn requiring(mut self, package: &str, major: u32, other: &str, at_least: u32) -> Self {
        self.requires
            .entry((package.into(), major))
            .or_default()
            .insert(other.into(), at_least);
        self
    }

    pub(crate) const fn packages(&self) -> Option<&BTreeMap<Arc<str>, u32>> {
        self.packages.as_ref()
    }

    /// Whether this build reads values of `package` at `level`.
    pub(crate) fn reads(&self, package: &str, level: u32) -> Result<(), Option<u32>> {
        let Some(packages) = &self.packages else {
            return Ok(());
        };
        match packages.get(package).copied() {
            Some(newest) if newest >= level => Ok(()),
            newest => Err(newest),
        }
    }

    /// Whether this build has a reader from `major` of `package`.
    pub(crate) fn upgrades(&self, package: &str, major: u32) -> bool {
        self.upgrades.contains_key(&(package.into(), major))
    }

    /// `value`, written at `ty`'s major, as `to` has it.
    ///
    /// # Errors
    ///
    /// Returns an error when a major on the way has no reader here, or a
    /// reader does not take the value.
    pub fn upgrade(
        &self,
        ty: &TypeName,
        field: &str,
        value: &[u8],
        to: u32,
    ) -> Result<Vec<u8>, LevelRefused> {
        let mut at = ty.clone();
        let mut value = value.to_vec();
        // NOTE(ts): each step takes a reader this build links, so a major
        // that an entry claims bounds nothing.
        while at.major < to {
            let upgrade = self
                .upgrades
                .get(&(Arc::clone(&at.package), at.major))
                .ok_or_else(|| LevelRefused::NoReader(at.clone()))?;
            value = upgrade(&at, field, &value).ok_or_else(|| LevelRefused::Unreadable {
                ty: at.clone(),
                field: field.to_owned(),
            })?;
            at.major = at.major.saturating_add(1);
        }
        Ok(value)
    }

    pub(crate) fn fields_of(&self, ty: &TypeName) -> Option<&BTreeSet<Arc<str>>> {
        self.fields
            .get(&(Arc::clone(&ty.package), Arc::clone(&ty.name)))
    }

    fn unread<'a>(&self, stated: &'a BTreeSet<Arc<str>>) -> Vec<&'a str> {
        stated
            .iter()
            .filter(|control| !self.controls.contains(*control))
            .map(|control| &**control)
            .collect()
    }

    /// The first requirement of this build that `levels` would break.
    pub(crate) fn broken_by(&self, levels: &BTreeMap<Arc<str>, u32>) -> Option<LevelRefused> {
        levels.iter().find_map(|(package, major)| {
            self.requires
                .get(&(Arc::clone(package), *major))?
                .iter()
                .find(|(other, at_least)| levels.get(*other).is_none_or(|at| at < *at_least))
                .map(|(other, at_least)| LevelRefused::BreaksRequirement {
                    package: Arc::clone(package),
                    major: *major,
                    needs: Arc::clone(other),
                    at_least: *at_least,
                })
        })
    }
}

/// Where a package stands under a root, for this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelReading {
    At(u32),
    /// The root's level is above what this node reads. The node holds: it
    /// keeps and passes on every entry, shows none of the package's values
    /// and writes none.
    Held {
        reads: u32,
        root: u32,
    },
    /// This build does not link the package. The node holds, as above.
    NotLinked {
        root: u32,
    },
    /// Neither the root's founding nor a decision names the package, so it
    /// has no level yet. Nothing of it is shown or written.
    Unrecorded,
}

/// Why a node did not write a value, a migration or a level.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LevelRefused {
    #[error("the root records no level for the package {0}. Decide one first")]
    Unrecorded(Arc<str>),
    #[error("the root is at level {level} and the change is of {ty}. A node writes at the level")]
    NotAtLevel { ty: TypeName, level: u32 },
    #[error("{package} is or goes to level {level}, and this build reads {reads:?}")]
    NeedsNewer {
        package: Arc<str>,
        reads: Option<u32>,
        level: u32,
    },
    #[error("this build has no reader from {0} to the next major")]
    NoReader(TypeName),
    #[error("the reader of {ty} does not take the value of its field {field}")]
    Unreadable { ty: TypeName, field: String },
    #[error("{package} is at level {level}. A level only goes up")]
    NotARaise { package: Arc<str>, level: u32 },
    #[error("values of {package} are not migrated to {to} yet")]
    Unmigrated { package: Arc<str>, to: u32 },
    #[error("{package} at {major} needs {needs} at {at_least} or later")]
    BreaksRequirement {
        package: Arc<str>,
        major: u32,
        needs: Arc<str>,
        at_least: u32,
    },
    #[error("a level decision names at least one package, and never the control package")]
    NothingToRaise,
}

/// A migration's values, written and not yet made current.
///
/// The id is one for each root, package and major. So a node that runs it
/// again, or another node that does, runs the same migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration {
    pub id: MigrationId,
    pub root: Root,
    pub package: Arc<str>,
    pub to: u32,
    /// The entries that carry the migrated values, by chain and number. They
    /// are those of every node that took part, as far as this node holds
    /// them.
    pub values: Vec<Entry>,
}

#[derive(Debug, Default, Clone)]
struct RootLevels {
    majors: BTreeMap<Arc<str>, u32>,
    /// The latest version of the level record.
    record: Option<RecordVersion>,
    /// Every control type a decision used that this crate does not define.
    others: BTreeSet<Arc<str>>,
}

/// What the founding and the decisions of each root say. It only grows.
#[derive(Debug, Default, Clone)]
pub struct Levels {
    roots: BTreeMap<Root, RootLevels>,
}

impl Levels {
    /// The founding of a thing gives the package of its type the first level.
    pub fn found(&mut self, root: Root, ty: &TypeName) {
        self.raise(root, &ty.package, ty.major);
    }

    /// Takes in what a majority decided.
    pub fn decide(&mut self, root: Root, control: &Control, record: RecordVersion) {
        match control {
            Control::Levels(majors) => {
                for (package, major) in majors.get() {
                    self.raise(root, package, *major);
                }
                let levels = self.roots.entry(root).or_default();
                levels.record = levels.record.max(Some(record));
            }
            Control::Other(name) => {
                self.roots
                    .entry(root)
                    .or_default()
                    .others
                    .insert(Arc::clone(name));
            }
            Control::Reads(_) => {}
        }
    }

    fn raise(&mut self, root: Root, package: &Arc<str>, major: u32) {
        self.roots
            .entry(root)
            .or_default()
            .majors
            .entry(Arc::clone(package))
            .and_modify(|level| *level = major.max(*level))
            .or_insert(major);
    }

    pub fn of(&self, root: &Root, package: &str) -> Option<u32> {
        self.roots.get(root)?.majors.get(package).copied()
    }

    pub fn all(&self, root: &Root) -> BTreeMap<Arc<str>, u32> {
        self.roots
            .get(root)
            .map(|levels| levels.majors.clone())
            .unwrap_or_default()
    }

    /// The version the next decision of the level record takes.
    pub fn next_record(&self, root: &Root) -> RecordVersion {
        let latest = self.roots.get(root).and_then(|levels| levels.record);
        RecordVersion(latest.map_or(1, |record| record.0.saturating_add(1)))
    }

    pub fn unread(&self, root: &Root, build: &Build) -> Vec<&str> {
        self.roots
            .get(root)
            .map(|levels| build.unread(&levels.others))
            .unwrap_or_default()
    }
}

/// One entry a migration still has to write for one field.
#[derive(Debug, Clone)]
pub struct Rewrite {
    /// The type at the major the value was written at.
    pub ty: TypeName,
    pub field: Box<str>,
    pub value: Option<Vec<u8>>,
    pub names: Vec<EntryId>,
}
