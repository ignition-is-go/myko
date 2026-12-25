//! The shape each stored type has, and what reads the shapes it had before.
//!
//! A row outlives the build that wrote it. A crate that defines stored types
//! keeps a file, `stored-types.txt`, beside its `Cargo.toml`. The file records
//! the shape of each type for each major at which one changed, so a build
//! knows whether an older row is in the shape it reads.
//!
//! The level that rows are written at is the major this file names, for a
//! release and for a build that is not one. A release that changes no stored
//! type therefore changes nothing: the file still names the major before, and
//! the rows are at it.
//!
//! # What a crate does once
//!
//! 1. It makes an empty `stored-types.txt`.
//! 2. It calls [`stored_types!`](crate::stored_types) at its root.
//! 3. It adds `tests/stored_types.rs` with
//!    `myko::check_stored_types!(the_crate);`.
//! 4. It runs `MYKO_STORED_TYPES=write cargo test --test stored_types`.
//!
//! After that the same command records every change. The test fails until it
//! was run, and it names each reader that is missing.
//!
//! # What a shape is
//!
//! It is what serde writes and reads: the name of each field on the wire, its
//! type, whether it may be missing, its default and its aliases, how an enum
//! is tagged, its variants, and the same for every type inside, whichever
//! crate defines it. `#[derive(Stored)]` takes it from the definition, and
//! `#[myko_item]` and `#[myko_subtype]` derive it.
//!
//! The Rust name of a type inside plays no part, nor does the order of fields.
//! A type whose serde is written by hand has no shape that can be known. Its
//! author states one, as `#[stored_as("...")]` on the field or with
//! [`stored_as!`](crate::stored_as), and changes that text when the form
//! changes. The check fails while one is not stated.
//!
//! Two equal shapes can still differ in meaning, as when a number changes its
//! unit. Nothing can tell that from the definition.

mod check;
mod file;
mod kinds;
mod lineage;
mod shape;

pub use check::{check_crate, problems, without_file};
pub use lineage::{Linked, Source, Unread, linked, read_row, sources};
use serde_json::Value;
pub use shape::{Body, Field, Probe, Probed, ProbedValue, Shapes, Stored};

/// Reads the value of one field as the next recorded shape has it. `None`
/// when it is not a value the older shape can hold.
///
/// It must be pure: two nodes that read one value then write one value.
///
/// A field that the next shape does not have is taken away without a call. A
/// field that it adds has no older value to read, so it needs a default or to
/// be optional. A field that changes its name keeps the old one as a serde
/// alias for good, since rows keep the name they were written with.
pub type ReadField = fn(field: &str, value: Value) -> Option<Value>;

/// The reader of a shape whose values the next one reads as they are, such as
/// one that only adds an optional field.
#[must_use]
pub const fn as_is(_field: &str, value: Value) -> Option<Value> {
    Some(value)
}

/// A reader, and the major that recorded the shape it reads.
#[derive(Clone, Copy)]
pub struct Reads {
    pub from: u32,
    pub read: ReadField,
}

/// A name that rows of a type were stored under before.
#[derive(Clone, Copy)]
pub struct Was {
    pub name: &'static str,
    /// The crate that defined it, when that is another one.
    pub moved: Option<MovedFrom>,
}

/// A type that another crate defined before.
#[derive(Clone, Copy)]
pub struct MovedFrom {
    pub package: &'static str,
    /// The first major of that crate that no longer defines the type.
    pub until: u32,
    /// Readers of the shapes it had there, by all the majors each reads. The
    /// last one gives the first shape the type has here.
    pub reads: &'static [ReadsThere],
}

/// A reader of a shape that a type had in another crate. The file here does
/// not say which majors had that shape, so the reader names each. A row of one
/// that none names is held.
#[derive(Clone, Copy)]
pub struct ReadsThere {
    pub from: u32,
    /// The last major with that shape.
    pub to: u32,
    pub read: ReadField,
}

/// A stored type as its definition states it. `#[myko_item]` submits one.
pub struct StoredItem {
    pub entity_type: &'static str,
    pub package: &'static str,
    pub shape: fn(&mut Shapes) -> String,
    pub reads: &'static [Reads],
    pub was: &'static [Was],
}
inventory::collect!(StoredItem);

/// A type that a crate no longer defines and whose rows may still exist.
#[derive(Clone, Copy)]
pub struct Gone {
    pub name: &'static str,
    pub reads: &'static [Reads],
}

/// A crate's file. [`stored_types!`](crate::stored_types) submits it.
pub struct StoredTypes {
    pub package: &'static str,
    pub version: &'static str,
    pub text: &'static str,
    pub gone: &'static [Gone],
}
inventory::collect!(StoredTypes);

/// Checks the stored types of `$crate_name` against its `stored-types.txt`.
///
/// It goes in an integration test, which links the crate as others do, so
/// types defined for the crate's own unit tests are not taken for stored ones.
#[macro_export]
macro_rules! check_stored_types {
    ($crate_name:ident) => {
        #[test]
        fn stored_types() -> Result<(), String> {
            use $crate_name as _;
            $crate::stored::check_crate(env!("CARGO_PKG_NAME"), env!("CARGO_MANIFEST_DIR"))
        }
    };
}

/// States the stored form of a type whose serde is written by hand, with one
/// or more values whose stored text the file records.
///
/// A change of the form that changes the text of one of these values shows by
/// itself. Change the words for one that does not. So give a value of each
/// form the type has.
///
/// ```ignore
/// myko::stored_as!(Span, "from and to with a dash", Span::new(1, 2));
/// ```
#[macro_export]
macro_rules! stored_as {
    ($ty:ty, $form:literal, $($sample:expr),+ $(,)?) => {
        impl $crate::stored::Stored for $ty {
            fn stored(_: &mut $crate::stored::Shapes) -> String {
                use $crate::stored::ProbedValue as _;
                $crate::stored::Shapes::stated($form, &[$({
                    $crate::stored::Shapes::text(|| {
                        let sample: $ty = $sample;
                        (&&<$crate::stored::Probe<$ty> as Default>::default()).value(&sample)
                    })
                }),+])
            }
        }
    };
}
