//! Type versions for each root.
//!
//! A type's version is the major version of the package that defines it. A
//! root's level is one major for each package, so every type of a package is
//! at one level. The level is decided by a strict change of one record, and
//! one decision can raise several packages.
//!
//! None of this is a new kind of content. Each is a change of a control
//! type, so a node of any version reads, stores and passes it on with the
//! code it has for every change.

use std::{collections::BTreeMap, sync::Arc};

use crate::{
    bytes::{Malformed, Writer},
    content::{Authority, Change, Edit, FieldEdit, FieldEdits, Group, Seen},
    hash::Digest,
    id::{MigrationId, NodeId, Root},
    reads::{Following, verify_ready},
    rounds::Motion,
    strict::{MajorityRefused, NodeList},
    subject::{Payload, Subject, TypeName},
};

/// The package name of the control types. It is reserved, and no real package
/// takes it. The major of a control type is the number of its form, and no
/// level governs it.
pub const CONTROL: &str = "myko-control";

const LEVELS: &str = "Levels";
const READS: &str = "Reads";

/// A major version for each of some packages. In bytes, one field for each
/// package, named by it, whose value is the major as four big-endian bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Majors(BTreeMap<Arc<str>, u32>);

impl Majors {
    /// `None` when no package is named, or the control package is.
    #[must_use]
    pub fn new(majors: BTreeMap<Arc<str>, u32>) -> Option<Self> {
        (!majors.is_empty() && !majors.contains_key(CONTROL)).then_some(Self(majors))
    }

    #[must_use]
    pub const fn get(&self) -> &BTreeMap<Arc<str>, u32> {
        &self.0
    }

    /// The edit that states these majors, naming nothing as seen.
    #[must_use]
    pub fn edit(&self) -> Option<Edit> {
        FieldEdits::new(
            self.0
                .iter()
                .map(|(package, major)| FieldEdit {
                    field: Arc::clone(package),
                    value: Some(Payload::new(major.to_be_bytes().as_slice())),
                    seen: Seen::default(),
                })
                .collect(),
        )
        .map(Edit::Fields)
    }

    /// The majors that `edit` states.
    ///
    /// # Errors
    ///
    /// Refuses an edit that is not in the form [`Majors::edit`] gives.
    pub fn read(edit: &Edit) -> Result<Self, Malformed> {
        let Edit::Fields(edits) = edit else {
            return Err(Malformed::Invalid("a stated major is never removed"));
        };
        let majors = edits
            .edits()
            .iter()
            .map(|edit| {
                edit.value
                    .as_ref()
                    .and_then(|value| <[u8; 4]>::try_from(value.as_bytes()).ok())
                    .map(|major| (Arc::clone(&edit.field), u32::from_be_bytes(major)))
                    .ok_or(Malformed::Invalid("a stated major is four bytes"))
            })
            .collect::<Result<_, _>>()?;
        Self::new(majors).ok_or(Malformed::Invalid("no level governs the control types"))
    }
}

/// What a change of a control type says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// The owner's decision that these packages are at these majors. A
    /// package it does not name keeps its level.
    Levels(Majors),
    /// The newest major of each package that the writer's build reads.
    Reads(Majors),
    /// A control type this crate does not define.
    Other(Arc<str>),
}

impl Control {
    /// The type and subject of a root's one level record.
    #[must_use]
    pub fn levels() -> (TypeName, Subject) {
        (
            TypeName::new(CONTROL, LEVELS, 1),
            Subject::Entity("levels".into()),
        )
    }

    /// The type and subject of what `node` says its build reads.
    #[must_use]
    pub fn reads(node: &NodeId) -> (TypeName, Subject) {
        (
            TypeName::new(CONTROL, READS, 1),
            Subject::Entity(node.to_string().into()),
        )
    }

    /// Reads `change` when it is of a control type.
    ///
    /// # Errors
    ///
    /// Refuses a known control type that is not in its form: a level that is
    /// not a decision with what the voters read or not of the one record, and
    /// a statement of what another node reads. Refuses any other change that
    /// says what the voters read.
    pub fn of(change: &Change) -> Result<Option<Self>, Malformed> {
        let is_level = matches!(change.authority, Authority::Level { .. });
        if is_level && change.ty != Self::levels().0 {
            return Err(Malformed::Invalid(
                "only a level carries what the voters read",
            ));
        }
        if &*change.ty.package != CONTROL {
            return Ok(None);
        }
        let (levels, record) = Self::levels();
        let (reads, writer) = Self::reads(&change.writer);
        if change.ty == levels {
            if change.subject != record {
                return Err(Malformed::Invalid("a root has one level record"));
            }
            if !is_level {
                return Err(Malformed::Invalid(
                    "a level is a decision with what the voters read",
                ));
            }
            return Majors::read(&change.edit).map(|majors| Some(Self::Levels(majors)));
        }
        if change.ty == reads {
            if change.subject != writer {
                return Err(Malformed::Invalid("a node says only what it reads itself"));
            }
            return Majors::read(&change.edit).map(|majors| Some(Self::Reads(majors)));
        }
        Ok(Some(Self::Other(
            format!("{}@{}", change.ty.name, change.ty.major).into(),
        )))
    }
}

fn is_at_one_level(ty: &TypeName, subject: &Subject) -> bool {
    let Subject::Edge { from, to } = subject else {
        return true;
    };
    [(ty, &from.ty), (ty, &to.ty), (&from.ty, &to.ty)]
        .into_iter()
        .all(|(left, right)| left.package != right.package || left.major == right.major)
}

impl Motion {
    /// Whether every node reads an entry that carries this motion as decided.
    /// It asks nothing that one voter knows and another may not.
    ///
    /// # Errors
    ///
    /// Refuses a motion that names a package at two majors, one of a control
    /// type that is not in its form, and one of what a node reads, which the
    /// node says alone.
    pub fn check(&self) -> Result<(), Malformed> {
        if !is_at_one_level(&self.ty, &self.subject) {
            return Err(Malformed::Invalid(
                "a change names each package at one major",
            ));
        }
        if &*self.ty.package != CONTROL {
            return Ok(());
        }
        let (levels, record) = Control::levels();
        if self.ty == levels {
            if self.subject != record {
                return Err(Malformed::Invalid("a root has one level record"));
            }
            return Majors::read(&self.edit).map(|_| ());
        }
        if &*self.ty.name == READS {
            return Err(Malformed::Invalid("a node says only what it reads itself"));
        }
        Ok(())
    }

    /// Checks what a change of a level needs beside its votes: a majority of
    /// the voters of `nodes`, the owner's list, said that they read it, for
    /// the change that `following` names. Any other change needs nothing, and
    /// carries nothing.
    ///
    /// # Errors
    ///
    /// As [`NodeList::verify_majority`], and refuses a statement that does
    /// not cover what the change names.
    pub fn verify_ready(
        &self,
        following: &Following,
        nodes: &NodeList,
    ) -> Result<(), MajorityRefused> {
        verify_ready(self.levels().as_ref(), &self.ready, following, nodes)
    }

    /// The majors this motion decides, when it is one of the level record.
    #[must_use]
    pub fn levels(&self) -> Option<Majors> {
        levels(&self.ty, &self.edit)
    }
}

fn levels(ty: &TypeName, edit: &Edit) -> Option<Majors> {
    (*ty == Control::levels().0)
        .then(|| Majors::read(edit).ok())
        .flatten()
}

impl Change {
    /// As [`Motion::verify_ready`].
    ///
    /// # Errors
    ///
    /// As [`Motion::verify_ready`].
    pub fn verify_ready(
        &self,
        following: &Following,
        nodes: &NodeList,
    ) -> Result<(), MajorityRefused> {
        let levels = levels(&self.ty, &self.edit);
        verify_ready(levels.as_ref(), self.authority.ready(), following, nodes)
    }

    /// Whether every type this change names is in one shape for each package.
    /// An edge names its own type and the types of its two ends.
    #[must_use]
    pub fn is_at_one_level(&self) -> bool {
        is_at_one_level(&self.ty, &self.subject)
    }

    /// The migration this change belongs to. `None` for a change that a
    /// person or a program made. It is read from the change alone.
    #[must_use]
    pub fn migration(&self, root: &Root) -> Option<MigrationId> {
        let Edit::Fields(edits) = &self.edit else {
            return None;
        };
        let id = MigrationId::of(root, &self.ty.package, self.ty.major);
        (id.group(edits) == self.group).then_some(id)
    }
}

impl MigrationId {
    /// The migration of everything `package` defines under `root` to `major`.
    /// There is one, whichever node runs it and however often.
    #[must_use]
    pub fn of(root: &Root, package: &str, major: u32) -> Self {
        Self(Digest::of(
            "myko/migration/1",
            format!("{root}\n{package}\n{major}").as_bytes(),
        ))
    }

    /// The id of one change of the migration, which the change carries as its
    /// group. It covers the migration, so the root, the package and the major
    /// it goes to, and for each field every entry the value is made from. It
    /// tells a migrated value from one that a person or a program wrote.
    #[must_use]
    pub fn group(&self, edits: &FieldEdits) -> Group {
        let mut writer = Writer::new("myko/migration-change/1");
        writer
            .text(&self.to_string())
            .list(edits.edits(), |writer, edit| {
                writer
                    .text(&edit.field)
                    .list(edit.seen.entries(), |writer, entry| {
                        writer.text(&entry.to_string());
                    });
            });
        let id = Digest::of("myko/migration-change-id/1", &writer.finish());
        let mut group = [0; 16];
        for (byte, hashed) in group.iter_mut().zip(id.as_bytes()) {
            *byte = *hashed;
        }
        Group(group)
    }
}
