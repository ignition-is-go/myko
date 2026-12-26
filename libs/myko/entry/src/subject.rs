//! What a change is about: a type and an entity or edge of it.

use std::{fmt, sync::Arc};

use crate::{
    bytes::{Malformed, Reader, Writer},
    level::CONTROL,
};

/// A type's full name: the package that defines it, the type, and that
/// package's major version.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TypeName {
    pub package: Arc<str>,
    pub name: Arc<str>,
    pub major: u32,
}

impl TypeName {
    #[must_use]
    pub fn new(package: &str, name: &str, major: u32) -> Self {
        Self {
            package: package.into(),
            name: name.into(),
            major,
        }
    }

    /// Whether both name one type, whatever major each names it at. No level
    /// governs a control type, so each of its forms is a type of its own.
    #[must_use]
    pub fn is_same_type(&self, other: &Self) -> bool {
        self.package == other.package
            && self.name == other.name
            && (self.major == other.major || &*self.package != CONTROL)
    }

    /// The one name of this type at every major. Each form of a control type
    /// keeps its own.
    #[must_use]
    pub fn at_any_major(mut self) -> Self {
        if &*self.package != CONTROL {
            self.major = 0;
        }
        self
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        writer.text(&self.package).text(&self.name).u32(self.major);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            package: reader.text("the type's package")?.into(),
            name: reader.text("the type's name")?.into(),
            major: reader.u32("the type's major version")?,
        })
    }
}

impl fmt::Display for TypeName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}@{}", self.package, self.name, self.major)
    }
}

/// One entity, named by its type and id.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntityRef {
    pub ty: TypeName,
    pub id: Arc<str>,
}

impl EntityRef {
    fn is_same_entity(&self, other: &Self) -> bool {
        self.id == other.id && self.ty.is_same_type(&other.ty)
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        self.ty.write(writer);
        writer.text(&self.id);
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            ty: TypeName::read(reader)?,
            id: reader.text("an entity id")?.into(),
        })
    }
}

/// What a change is about, within the type the change names. An edge is named
/// by both ends, so two nodes that connect the same pair name the same edge.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Subject {
    Entity(Arc<str>),
    Edge { from: EntityRef, to: EntityRef },
}

impl Subject {
    /// Whether both name one entity or one edge, whatever major each names
    /// the types of an edge's ends at.
    #[must_use]
    pub fn is_same_subject(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Entity(one), Self::Entity(two)) => one == two,
            (Self::Edge { from, to }, Self::Edge { from: one, to: two }) => {
                from.is_same_entity(one) && to.is_same_entity(two)
            }
            _ => false,
        }
    }

    /// The one name of this subject, whatever major the ends of an edge are
    /// named at.
    #[must_use]
    pub fn at_any_major(mut self) -> Self {
        if let Self::Edge { from, to } = &mut self {
            for end in [from, to] {
                end.ty = end.ty.clone().at_any_major();
            }
        }
        self
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        match self {
            Self::Entity(id) => {
                writer.tag(1).text(id);
            }
            Self::Edge { from, to } => {
                writer.tag(2);
                from.write(writer);
                to.write(writer);
            }
        }
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        match reader.tag("the subject")? {
            1 => Ok(Self::Entity(reader.text("the entity id")?.into())),
            2 => Ok(Self::Edge {
                from: EntityRef::read(reader)?,
                to: EntityRef::read(reader)?,
            }),
            tag => Err(Malformed::UnknownTag {
                what: "subject",
                tag,
            }),
        }
    }
}

/// A field value as its writer encoded it. A node that only stores or passes
/// on an entry never decodes it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Payload(Arc<[u8]>);

impl Payload {
    #[must_use]
    pub fn new(bytes: impl Into<Arc<[u8]>>) -> Self {
        Self(bytes.into())
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Payload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Payload({} bytes)", self.0.len())
    }
}
