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
//! `docs/stored-types.md` in the repository says what to do for each change.
//!
//! # A major is open until a release has it
//!
//! A change opens a major, and more changes go into it. The release closes it
//! with `MYKO_STORED_TYPES=release`, which runs before the version is stamped.
//! A closed major has a seal over its text and that of all before it, so what
//! a merge puts into one is refused.
//!
//! The release does not rest on that seal, since its commit need not come back
//! to the branch. It takes the file that the release before it has, from its
//! tag, and refuses one that does not go on from there. A canary goes through
//! the same comparison and closes nothing.
//!
//! A type that is new needs no major. It is added to the one that is out, as
//! `at 2, added 1`, and a build that does not have it leaves its rows as they
//! are.
//!
//! # A name is of one type for good
//!
//! The rows of a type that is gone, or that has another name now, can still be
//! in a store or arrive from an older build. So no other type gets the name.
//!
//! # What a shape is
//!
//! It is what serde writes and reads: the name of each field on the wire, its
//! type, whether it may be missing, the value it then has, its aliases, how an
//! enum is tagged, its variants, and the same for every type inside, whichever
//! crate defines it. `#[derive(Stored)]` takes it from the definition, and
//! `#[myko_item]` and `#[myko_subtype]` derive it.
//!
//! The Rust name of a type inside plays no part, nor does the order of fields
//! or the order in which the types are found. A type whose serde is written by
//! hand has no shape that can be known. Its author states one, as
//! `#[stored_as("...", sample = value)]` or with
//! [`stored_as!`](crate::stored_as), and the file records the stored text of
//! the sample.
//!
//! # What a definition does not show
//!
//! Each of these changes what is stored, or what it means, while the fields of
//! the type stay as they are.
//!
//! | Change | |
//! | --- | --- |
//! | the value of a default, by its attribute or in the function or `Default` it calls | recorded |
//! | a field is left out of a row at times, with `skip_serializing_if` | recorded |
//! | the tag or the name that serde writes for a struct or an enum | recorded |
//! | aliases, `flatten`, `deny_unknown_fields`, `transparent` | recorded |
//! | the text of a sample of a form that is stated by hand | recorded |
//! | a field that is left out and has no default | refused |
//! | a default that is another value each time | refused, until `#[stored_default("...")]` says what it is |
//! | a type or a field with its own serde functions, or `from` and `into` two types | refused, until its form is stated |
//! | a name that another type had | refused |
//! | two types that say they were the same one | refused, across the crates that a program links |
//! | an edit of a major that a release has | refused by the next release, and before that when the branch has the seal |
//! | a published release with an open major | does not compile |
//! | a reader whose values the type does not take | refused by the test, for the values it makes of each old shape |
//! | a `was` that names no type | refused |
//! | one reader for a moved type that had two shapes there | refused when the program links the old crate, and the test asks for that when the move is recorded |
//! | the unit or the meaning of a value | silent, state it with `stored_as` |
//! | a form that is stated by hand changes for values that are not its samples | silent |
//! | a hand-written `impl Stored` that says what is not so | silent |
//! | the code of a conversion with `from` and `into` one type | silent |
//! | the code of a deserializer, which reads the same text as another value | silent |
//! | what a default is that `#[stored_default]` states | silent |
//! | what is inside a field of any JSON | silent |
//! | a reader that a release has gives another value | silent, and rows that were raised keep the old one |
//! | the serde of a type of another crate that this one has a form for | silent, the tests of `kinds.rs` pin those of today |
//! | the file and its release are both taken back | silent |
//! | rows of a build of an open major, whose types change again | a store notes the form it was given, and keeps back each row that is not read exactly |
//! | a type that only some builds define, as with a feature | refused, until `optional("...")` says so |
//! | a field that only some builds have | refused, the builds without it hold the crate |
//! | the crate has another name | its rows are of no type that is known, which the store counts and logs |
//! | the order of two flattened types that have a field in common | silent |

mod check;
mod file;
mod fit;
mod form;
mod kinds;
mod lineage;
mod release;
mod same;
mod shape;

pub use check::{check_crate, problems, without_file};
pub use form::{Again, Between, Form};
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
    /// The types that only some builds of the crate define.
    pub optional: &'static [&'static str],
}
inventory::collect!(StoredTypes);

/// Checks the stored types of `$crate_name` against its `stored-types.txt`.
///
/// It goes in an integration test, which links the crate as others do, so
/// types defined for the crate's own unit tests are not taken for stored ones.
///
/// When types moved here from a crate that this one does not use, name that
/// crate too, as in `check_stored_types!(new_crate, old_crate)`. The check then
/// sees the shapes that the types had there.
#[macro_export]
macro_rules! check_stored_types {
    ($crate_name:ident $(, $other:ident)* $(,)?) => {
        #[test]
        fn stored_types() -> Result<(), String> {
            use $crate_name as _;
            $(use $other as _;)*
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
