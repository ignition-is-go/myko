//! The level of each package under each root, and what this build reads.
//!
//! The level is one number for a whole package. Every read of every type of
//! the package takes it from here, so two types of one package cannot be at
//! different levels. It is the greatest of the majors that the root's
//! founding and its level decisions name. It is a function of the entries
//! the standing function permits, and of nothing else, so it is the same in
//! every order of arrival and after a restart.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

use myko_entry::{
    Content, Control, Delivery, Edit, EntityRef, Entry, EntryId, Majors, MigrationId, NodeId,
    Opened, RecordVersion, Root, TypeName,
};
use myko_journal::Record;

use crate::standing::Standing;

/// Reads one field's value of a type at one major and gives it as the next
/// major has it. `None` when the value is not one the type can hold.
///
/// It must be pure. Two nodes that migrate one value then write one value.
pub type Upgrade = Arc<dyn Fn(&TypeName, &str, &[u8]) -> Option<Vec<u8>> + Send + Sync>;

/// As [`Upgrade`], and says when the next major has no such field. The
/// migration then takes the value away.
///
/// It returns why a value is not read.
pub type Lift =
    Arc<dyn Fn(&TypeName, &str, &[u8]) -> Result<Option<Vec<u8>>, LevelRefused> + Send + Sync>;

/// Reads which entity one entity of a type is contained in, from its id and
/// from the value of one field, or `None` when the field has none.
///
/// It must be pure, and every node that follows the containment must answer
/// alike. An entity it gives `None` for is contained in nothing.
pub type ReadContainer = Arc<dyn Fn(&str, Option<&[u8]>) -> Option<EntityRef> + Send + Sync>;

/// How a build tells what an entity of one type is contained in.
///
/// It is one field and never two together, so one change says by itself where
/// it places its entity, whatever else a node holds.
#[derive(Clone)]
pub struct Container {
    field: Option<Arc<str>>,
    read: ReadContainer,
}

impl Container {
    pub(crate) fn field(&self) -> Option<&str> {
        self.field.as_deref()
    }

    /// What the entity is contained in when the field has this value.
    pub(crate) fn of(&self, id: &str, value: Option<&[u8]>) -> Option<EntityRef> {
        (self.read)(id, value).map(|container| container.plain())
    }

    /// What `edit` places the entity in. A change that takes the value away
    /// places it where its id alone does.
    pub(crate) fn set_by(&self, id: &str, edit: &Edit) -> Option<EntityRef> {
        let Edit::Fields(fields) = edit else {
            return None;
        };
        let value = fields
            .edits()
            .iter()
            .find(|edit| Some(&*edit.field) == self.field())?
            .value
            .as_ref()?;
        self.of(id, Some(value.as_bytes()))
    }
}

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
    upgrades: BTreeMap<(Arc<str>, u32), Lift>,
    /// The fields each type has in this build, by package and name.
    fields: BTreeMap<TypeKey, BTreeSet<Arc<str>>>,
    controls: BTreeSet<Arc<str>>,
    requires: BTreeMap<(Arc<str>, u32), BTreeMap<Arc<str>, u32>>,
    containers: BTreeMap<TypeKey, Container>,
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
            containers: BTreeMap::new(),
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
            containers: BTreeMap::new(),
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
    pub fn upgrading(self, package: &str, major: u32, upgrade: Upgrade) -> Self {
        self.lifting(
            package,
            major,
            Arc::new(move |ty, field, value| {
                upgrade(ty, field, value)
                    .map(Some)
                    .ok_or_else(|| LevelRefused::Unreadable {
                        ty: ty.clone(),
                        field: field.to_owned(),
                    })
            }),
        )
    }

    /// As [`Build::upgrading`], with a function that can take a field away.
    #[must_use]
    pub fn lifting(mut self, package: &str, major: u32, lift: Lift) -> Self {
        self.upgrades.insert((package.into(), major), lift);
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

    /// This build with the function that says what an entity of `ty` is
    /// contained in, from its id and from the value of `field` if it goes by
    /// one. It goes to a copy with the entity it is contained in, and is
    /// removed when that entity is.
    #[must_use]
    pub fn contained(mut self, ty: &TypeName, field: Option<&str>, read: ReadContainer) -> Self {
        let container = Container {
            field: field.map(Into::into),
            read,
        };
        self.containers
            .insert((Arc::clone(&ty.package), Arc::clone(&ty.name)), container);
        self
    }

    pub(crate) fn container(&self, ty: &TypeName) -> Option<&Container> {
        self.containers
            .get(&(Arc::clone(&ty.package), Arc::clone(&ty.name)))
    }

    pub(crate) fn has_containers(&self) -> bool {
        !self.containers.is_empty()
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

    /// The newest major this build reads of each of `packages` it states.
    /// `None` when it states none of them.
    pub(crate) fn states(&self, packages: &[Arc<str>]) -> Option<Majors> {
        Majors::new(
            packages
                .iter()
                .filter_map(|package| self.packages.get_key_value(package))
                .map(|(package, newest)| (Arc::clone(package), *newest))
                .collect(),
        )
    }

    /// Whether this build has a reader from `major` of `package`.
    #[must_use]
    pub fn upgrades(&self, package: &str, major: u32) -> bool {
        self.upgrades.contains_key(&(package.into(), major))
    }

    /// `value`, written at `ty`'s major, as `to` has it. `None` when a major
    /// on the way has no such field.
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
    ) -> Result<Option<Vec<u8>>, LevelRefused> {
        let mut at = ty.clone();
        let mut value = value.to_vec();
        // NOTE(ts): each step takes a reader this build links, so a major
        // that an entry claims bounds nothing.
        while at.major < to {
            let lift = self
                .upgrades
                .get(&(Arc::clone(&at.package), at.major))
                .ok_or_else(|| LevelRefused::NoReader(at.clone()))?;
            let Some(lifted) = lift(&at, field, &value)? else {
                return Ok(None);
            };
            value = lifted;
            at.major = at.major.saturating_add(1);
        }
        Ok(Some(value))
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
    /// The node's journal failed, so the node answers nothing until it is
    /// opened again.
    Stopped,
}

/// Why a node did not write a value, a migration or a level.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LevelRefused {
    #[error("the node's journal failed. Open the node again first")]
    Stopped,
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
    /// The greatest major every holder said it reads, when that is
    /// above the level.
    pub to: Option<u32>,
    /// The holders that keep the level from the newest major any of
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
    /// Every major that the founding or a decision that stands names for
    /// the package.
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

#[derive(Debug, Default, Clone)]
struct RootLevels {
    /// Every major the founding and the decisions that stand name.
    majors: BTreeMap<Arc<str>, BTreeSet<u32>>,
    /// The latest version of the level record.
    record: Option<RecordVersion>,
    /// Every control type a decision used that this crate does not define.
    others: BTreeSet<Arc<str>>,
}

/// The levels of each root, as a function of the entries that the standing
/// function permits, whatever their order.
///
/// This index judges nothing. An entry bears on levels while it is kept
/// with its content and the standing function permits it. The shelf does not
/// tell, since a refused entry is held for the chain that goes on past it.
/// So who may
/// found a thing, who may carry a decision and whose votes decide one are
/// asked in one place, the standing rules. A permitted entry that is held,
/// because its carrier's chain forked or the statement its carrier wrote
/// under lapsed, still bears: the owner's voters made the decision, their
/// votes are in it, and permission checked them.
#[derive(Debug, Default, Clone)]
pub struct Levels {
    said: BTreeMap<Root, BTreeMap<EntryId, Content>>,
    roots: BTreeMap<Root, RootLevels>,
}

/// What `record` says of levels.
fn says(record: &Record, standing: &Standing) -> Option<Content> {
    let (true, Delivery::Full(entry)) = (standing.is_permitted(), record.delivery()) else {
        return None;
    };
    let Ok(Opened::Content(content)) = entry.open() else {
        return None;
    };
    let bears = match &content {
        Content::FoundThing(_) => true,
        Content::Change(change) => {
            change.authority.decision().is_some() && matches!(Control::of(change), Ok(Some(_)))
        }
        _ => false,
    };
    bears.then_some(content)
}

impl Levels {
    /// Brings the levels of `root` in line with what `record` now is.
    pub fn index(&mut self, root: Root, record: &Record, standing: &Standing) {
        let id = record.header().id();
        let entries = self.said.entry(root).or_default();
        let was = entries.remove(&id).is_some();
        let is = says(record, standing);
        if !was && is.is_none() {
            return;
        }
        if let Some(content) = is {
            entries.insert(id, content);
        }
        let mut levels = RootLevels::default();
        for content in entries.values() {
            levels.take(content);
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
            Content::Change(change) => match (Control::of(change), change.authority.decision()) {
                (Ok(Some(Control::Levels(majors))), Some(decision)) => {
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
    use crate::verdict::{Awaiting, Refusal, Verdict};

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

    /// The standing function decides what counts, and the levels follow it
    /// either way. A refused founding is held like one past a fork, and
    /// names no level.
    #[test]
    fn a_level_follows_the_standing_of_each_entry_it_rests_on() -> Result<(), Box<dyn Error>> {
        let key = Keypair::from_seed(&[1; 32]).public();
        let (principal, _) = founding(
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
        let verdicts = [
            (Verdict::Pending(Awaiting::Founding(principal)), false),
            (Verdict::Refused(Refusal::NotDesignated), false),
            (Verdict::Held, true),
            (Verdict::Accepted, true),
        ];
        for (verdict, counts) in verdicts.iter().chain(verdicts.iter().rev()) {
            let standing = Standing {
                in_chain: true,
                verdict: verdict.clone(),
                provisional: false,
                lacks: None,
            };
            let record = Record::new(second.clone(), standing.shelf());
            levels.index(thing, &record, &standing);
            assert_eq!(
                levels.of(&thing, "package").map(|at| at.level),
                counts.then_some(4),
                "{verdict:?}"
            );
        }
        Ok(())
    }
}
