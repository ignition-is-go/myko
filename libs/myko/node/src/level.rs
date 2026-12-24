//! The level of each package under each root, and what this build reads.
//!
//! The level is one number for a whole package. Every read of every type of
//! the package takes it from here, so two types of one package cannot be at
//! different levels. It is the greatest of the majors that the root's
//! founding and its level decisions name. It is a function of the entries
//! held and of the shelf each is on, and of nothing else, so it is the same
//! in every order of arrival and after a restart.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

use myko_entry::{
    Authority, Content, Control, Delivery, Entry, EntryId, MigrationId, NodeId, Opened,
    PrincipalId, PublicKey, RecordVersion, Root, TypeName,
};
use myko_journal::{Record, Shelf};

use crate::checks::Owner;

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
    /// The newest major of each package. A build reads or does not read a
    /// package as a whole, so this holds for every type the package defines.
    packages: BTreeMap<Arc<str>, u32>,
    /// Whether every value is handed out as bytes, whatever its major.
    opaque: bool,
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
            packages: BTreeMap::new(),
            opaque: false,
            upgrades: BTreeMap::new(),
            fields: BTreeMap::new(),
            controls: BTreeSet::new(),
            requires: BTreeMap::new(),
        }
    }

    /// A build that hands values out as bytes and leaves reading them to its
    /// caller, so no level is above it.
    ///
    /// It drafts and signs no level until it states, with
    /// [`Build::reading`], which majors its caller reads.
    #[must_use]
    pub const fn opaque() -> Self {
        Self {
            packages: BTreeMap::new(),
            opaque: true,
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
        self.packages.insert(package.into(), newest);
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

    pub(crate) const fn packages(&self) -> &BTreeMap<Arc<str>, u32> {
        &self.packages
    }

    /// Whether this build reads values of `package` at `level`.
    pub(crate) fn reads(&self, package: &str, level: u32) -> Result<(), Option<u32>> {
        match self.packages.get(package).copied() {
            _ if self.opaque => Ok(()),
            Some(newest) if newest >= level => Ok(()),
            newest => Err(newest),
        }
    }

    /// Whether this node may draft or sign a decision that puts `package` at
    /// `level`. A build that hands out bytes may only up to what it states.
    pub(crate) fn may_sign(&self, package: &Arc<str>, level: u32) -> Result<(), LevelRefused> {
        match self.packages.get(package).copied() {
            Some(newest) if newest >= level => Ok(()),
            None if self.opaque => Err(LevelRefused::Unstated {
                package: Arc::clone(package),
                level,
            }),
            reads => Err(LevelRefused::NeedsNewer {
                package: Arc::clone(package),
                reads,
                level,
            }),
        }
    }

    /// Whether this build has a reader from `major` of `package`.
    #[must_use]
    pub fn upgrades(&self, package: &str, major: u32) -> bool {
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
    #[error(
        "this build hands {package} out as bytes and does not state that its caller reads {level}"
    )]
    Unstated { package: Arc<str>, level: u32 },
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
/// again, or another node that does, runs the same migration. Each of its
/// changes has an id of its own as well, [`MigrationId::group`], which also
/// covers every entry the change is made from.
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

/// Whether a package can rise under a root, and which nodes are in the way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub level: u32,
    /// The greatest major every designated node said it reads, when that is
    /// above the level.
    pub to: Option<u32>,
    /// The designated nodes that keep the level from the newest major any of
    /// them reads, with what each last said it reads. `None` for one that has
    /// said nothing.
    pub blocking: BTreeMap<NodeId, Option<u32>>,
}

impl Readiness {
    pub(crate) fn of(level: u32, said: BTreeMap<NodeId, Option<u32>>) -> Self {
        let newest = said.values().copied().max().flatten();
        Self {
            level,
            to: said
                .values()
                .copied()
                .min()
                .flatten()
                .filter(|least| *least > level),
            blocking: said
                .into_iter()
                .filter(|(_, reads)| reads.is_none() || *reads < newest)
                .collect(),
        }
    }
}

/// A level that state is read at.
#[derive(Debug, Clone, Copy)]
pub struct At<'a> {
    pub level: u32,
    /// Every major that the founding or a counted decision names for the
    /// package.
    pub published: &'a BTreeSet<u32>,
}

impl At<'_> {
    /// A control type is read at its own form, and no migration writes one.
    pub const fn form(level: u32) -> Self {
        static NONE: BTreeSet<u32> = BTreeSet::new();
        Self {
            level,
            published: &NONE,
        }
    }

    /// The same root, read as if its level were `level`.
    pub const fn ahead(self, level: u32) -> Self {
        Self { level, ..self }
    }

    /// Whether a change written at `major` takes part. What a migration wrote
    /// takes part only if its major was published. So a migration that never
    /// was leaves nothing behind when a later one is, whether or not the
    /// later one's node held what the earlier one wrote.
    pub fn takes(&self, major: u32, migrated: bool) -> bool {
        major <= self.level && (!migrated || major == self.level || self.published.contains(&major))
    }
}

/// One held entry that bears on levels: a founding, or a strict change of a
/// control type.
#[derive(Debug, Clone)]
struct Said {
    content: Content,
    key: PublicKey,
    /// Whether the owner's founding allows it.
    counts: bool,
}

#[derive(Debug, Default, Clone)]
struct RootLevels {
    /// Every major the founding and the counted decisions name.
    majors: BTreeMap<Arc<str>, BTreeSet<u32>>,
    /// The latest version of the level record.
    record: Option<RecordVersion>,
    /// Every control type a decision used that this crate does not define.
    others: BTreeSet<Arc<str>>,
}

/// The levels of each root, as a function of the entries held and the shelf
/// each is on, whatever their order.
///
/// An entry bears on levels while it is held in full and out of quarantine.
/// One whose key forked still does, since the voters made the decision and
/// not its carrier. Such an entry counts when the founding of the root's
/// owner, held the same way, allows it. So an entry that arrives before the
/// founding is kept here and judged again when the founding comes.
#[derive(Debug, Default, Clone)]
pub struct Levels {
    said: BTreeMap<Root, BTreeMap<EntryId, Said>>,
    roots: BTreeMap<Root, RootLevels>,
}

/// What `record` says of levels.
fn says(record: &Record) -> Option<Content> {
    let (true, Delivery::Full(entry)) = (record.shelf != Shelf::Quarantined, record.delivery())
    else {
        return None;
    };
    let Ok(Opened::Content(content)) = entry.open() else {
        return None;
    };
    let bears = match &content {
        Content::FoundPrincipal(_) | Content::FoundThing(_) => true,
        Content::Change(change) => {
            matches!(change.authority, Authority::Strict(_))
                && change.is_at_one_level()
                && matches!(Control::of(change), Ok(Some(_)))
        }
        _ => false,
    };
    bears.then_some(content)
}

impl Levels {
    /// Brings the levels in line with what `record` now is. `allows` is the
    /// node's own check of a content against the owner's founding.
    pub fn index(
        &mut self,
        root: Root,
        key: &PublicKey,
        record: &Record,
        allows: impl Fn(&Owner, &Content, &PublicKey, &Root) -> bool,
    ) {
        let id = record.header().id();
        let entries = self.said.entry(root).or_default();
        let was = entries.remove(&id);
        let is = says(record);
        // NOTE(ts): a founding decides who may write under its root, and a
        // principal's does so for every thing the principal owns.
        let (only, owned) = match is
            .as_ref()
            .or_else(|| was.as_ref().map(|said| &said.content))
        {
            None => return,
            Some(Content::Change(_)) => (Some(id), None),
            Some(Content::FoundPrincipal(_)) => (None, Some(root)),
            Some(_) => (None, None),
        };
        if let Some(content) = is {
            let said = Said {
                content,
                key: *key,
                counts: false,
            };
            entries.insert(id, said);
        }
        self.judge(root, only, &allows);
        if let Some(owner) = owned {
            let things: Vec<Root> = self
                .said
                .keys()
                .filter(|other| {
                    **other != root && self.owner_of(other).map(Root::Principal) == Some(owner)
                })
                .copied()
                .collect();
            for thing in things {
                self.judge(thing, None, &allows);
            }
        }
    }

    fn owner_of(&self, root: &Root) -> Option<PrincipalId> {
        match root {
            Root::Principal(id) => Some(*id),
            Root::Thing(_) => self
                .said
                .get(root)?
                .values()
                .find_map(|said| match &said.content {
                    Content::FoundThing(founding) => Some(founding.owner),
                    _ => None,
                }),
        }
    }

    fn owner(&self, root: &Root) -> Option<Owner> {
        let id = self.owner_of(root)?;
        self.said
            .get(&Root::Principal(id))?
            .values()
            .find_map(|said| match &said.content {
                Content::FoundPrincipal(founding) => Some(Owner {
                    id,
                    nodes: founding.nodes.clone(),
                }),
                _ => None,
            })
    }

    /// Judges what is held of `root`, or `only` one entry of it, and works
    /// the root's levels out again.
    fn judge(
        &mut self,
        root: Root,
        only: Option<EntryId>,
        allows: impl Fn(&Owner, &Content, &PublicKey, &Root) -> bool,
    ) {
        let owner = self.owner(&root);
        let mut levels = RootLevels::default();
        for (id, said) in self.said.entry(root).or_default() {
            if only.is_none_or(|only| only == *id) {
                said.counts = owner
                    .as_ref()
                    .is_some_and(|owner| allows(owner, &said.content, &said.key, &root));
            }
            if said.counts {
                levels.take(&said.content);
            }
        }
        self.roots.insert(root, levels);
    }

    pub fn of(&self, root: &Root, package: &str) -> Option<At<'_>> {
        let published = self.roots.get(root)?.majors.get(package)?;
        Some(At {
            level: *published.last()?,
            published,
        })
    }

    pub fn all(&self, root: &Root) -> BTreeMap<Arc<str>, u32> {
        self.roots
            .get(root)
            .into_iter()
            .flat_map(|levels| &levels.majors)
            .filter_map(|(package, majors)| Some((Arc::clone(package), *majors.last()?)))
            .collect()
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

impl RootLevels {
    fn take(&mut self, content: &Content) {
        match content {
            Content::FoundThing(founding) => self.name(&founding.ty.package, founding.ty.major),
            Content::Change(change) => match (Control::of(change), &change.authority) {
                (Ok(Some(Control::Levels(majors))), Authority::Strict(decision)) => {
                    for (package, major) in majors.get() {
                        self.name(package, *major);
                    }
                    self.record = self.record.max(Some(decision.record));
                }
                (Ok(Some(Control::Other(name))), _) => {
                    self.others.insert(name);
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn name(&mut self, package: &Arc<str>, major: u32) {
        self.majors
            .entry(Arc::clone(package))
            .or_default()
            .insert(major);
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

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use std::error::Error;

    use myko_entry::{
        Durable, FoundPrincipal, FoundThing, Keypair, Member, Millis, NodeList, Opens, Place,
        Placed, Roles, RootKind, RuleSet, Salt, Signer as _, Signs, Starts, Unsigned, Unverified,
    };

    use super::*;

    fn founding(kind: RootKind, content: &Content) -> Result<(Root, Durable), Box<dyn Error>> {
        let key = Keypair::from_seed(&[1; 32]);
        let place = Place::First {
            key: key.public(),
            opens: Opens::Founding(kind),
        };
        let entry =
            Unsigned::new(RuleSet::CURRENT, Starts(1), place, content, Salt([0; 32])).sign(&key);
        let root = entry.header().founds().ok_or("it founds a root")?;
        let verified = Unverified::from(Delivery::Full(entry))
            .verify(&key.public())
            .map_err(|_| "its own key signed it")?;
        match verified.placed() {
            Placed::Durable(durable) => Ok((root, durable)),
            Placed::Transient(_) => Err("a founding is durable".into()),
        }
    }

    /// The checks decide the shelf, and it can change either way. The levels
    /// follow it, and keep nothing of what they said before.
    #[test]
    fn a_level_follows_the_shelf_of_each_entry_it_rests_on() -> Result<(), Box<dyn Error>> {
        let key = Keypair::from_seed(&[1; 32]).public();
        let (principal, first) = founding(
            RootKind::Principal,
            &Content::FoundPrincipal(FoundPrincipal {
                nodes: NodeList::new(vec![Member {
                    node: NodeId::of_first_key(&key),
                    key,
                    roles: Roles {
                        signs: Signs::Votes,
                        hosts_proof_page: false,
                    },
                }])?,
                recovery: Vec::new(),
                undo_window: Millis(0),
            }),
        )?;
        let Root::Principal(id) = principal else {
            return Err("it founds a principal".into());
        };
        let (thing, second) = founding(
            RootKind::Thing,
            &Content::FoundThing(FoundThing {
                owner: id,
                ty: TypeName::new("package", "Type", 4),
            }),
        )?;
        let mut levels = Levels::default();
        let shelves = [Shelf::Quarantined, Shelf::Held, Shelf::Accepted];
        for by_owner in shelves.into_iter().chain(shelves.into_iter().rev()) {
            for by_thing in shelves.into_iter().chain(shelves.into_iter().rev()) {
                for (root, durable, shelf) in
                    [(principal, &first, by_owner), (thing, &second, by_thing)]
                {
                    let record = Record::new(durable.clone(), shelf);
                    levels.index(root, &key, &record, |_, _, _, _| true);
                }
                let counts = ![by_owner, by_thing].contains(&Shelf::Quarantined);
                assert_eq!(
                    levels.of(&thing, "package").map(|at| at.level),
                    counts.then_some(4),
                    "{by_owner:?} {by_thing:?}"
                );
            }
        }
        Ok(())
    }
}
