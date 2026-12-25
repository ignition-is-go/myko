#![allow(
    clippy::unwrap_used,
    clippy::panic_in_result_fn,
    clippy::items_after_statements,
    reason = "tests"
)]

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{super::*, *};
use crate::Stored;

macro_rules! shapes {
    ($($(#[$attr:meta])* $name:ident { $($(#[$on:meta])* $field:ident: $ty:ty),* })+) => {
        $(#[derive(Serialize, Deserialize, Stored)]
        $(#[$attr])*
        struct $name { $($(#[$on])* $field: $ty),* })+
    };
}

shapes! {
    One { id: String, rank: i64 }
    Two { id: String, rank: u32 }
    Three { id: String, rank: u32, #[serde(default)] note: Option<String> }
    Tag { id: String }
    Wrapped { inner: Kind }
    HoldsPlain { id: String, inner: Plain }
    HoldsTagged { id: String, inner: Tagged }
    Grade { id: String, #[serde(alias = "rank")] grade: i64 }
    GradeOnly { id: String, grade: i64 }
}

#[derive(Serialize, Deserialize, Stored)]
enum Plain {
    On { a: i64 },
}

#[derive(Serialize, Deserialize, Stored)]
#[serde(tag = "kind")]
enum Tagged {
    On { a: i64 },
}

#[derive(Serialize, Deserialize, Stored)]
#[serde(rename_all = "camelCase")]
enum Kind {
    Plain,
    Holds(One),
    Named { a: i64, wide_name: Box<Self> },
}

struct ByHand;

#[derive(Stored)]
struct HoldsByHand {
    #[expect(dead_code, reason = "only its form is asked")]
    part: ByHand,
}

#[derive(Stored)]
struct States {
    #[stored_as("two numbers with a dash")]
    #[expect(dead_code, reason = "only its form is asked")]
    part: ByHand,
}

const fn item<T: Stored>(
    name: &'static str,
    reads: &'static [Reads],
    was: &'static [Was],
) -> StoredItem {
    StoredItem {
        entity_type: name,
        package: "notes",
        shape: T::stored,
        reads,
        was,
    }
}

fn code(version: &str, items: Vec<StoredItem>, gone: &'static [Gone]) -> Code {
    let items = items.into_iter().map(|item| &*Box::leak(Box::new(item)));
    Code::new(version, items.collect(), gone)
}

const fn reads(from: u32) -> Reads {
    Reads { from, read: as_is }
}

fn written(code: &Code, file: &File) -> Result<File, Vec<String>> {
    let file = code.record(file, false)?;
    // What the file says is what was meant.
    assert_eq!(File::parse(&file.to_string()).as_ref(), Ok(&file));
    Ok(file)
}

type Checked = Result<(), Vec<String>>;

#[test]
fn a_release_without_a_change_leaves_the_file() -> Checked {
    let first = written(
        &code("1.2.0", vec![item::<One>("Note", &[], &[])], &[]),
        &File::default(),
    )?;
    assert_eq!(first.major(), Some(1));
    let later = code("7.0.0", vec![item::<One>("Note", &[], &[])], &[]);
    assert_eq!(written(&later, &first)?, first);
    assert_eq!(later.problems(&first), Vec::<String>::new());
    Ok(())
}

#[test]
fn a_change_opens_a_major_and_a_release_closes_it() -> Checked {
    let base = written(
        &code("1.2.0", vec![item::<One>("Note", &[], &[])], &[]),
        &File::default(),
    )?;
    let two = |version| code(version, vec![item::<Two>("Note", &[], &[])], &[]);
    assert!(two("1.2.0").problems(&base).concat().contains("Note"));
    let changed = written(&two("1.2.0"), &base)?;
    assert_eq!(changed.major(), Some(2));
    let wrong = two("1.2.0").problems(&changed).concat();
    assert!(wrong.contains("Note changed from major 1 to 2"), "{wrong}");
    assert!(wrong.contains("reads(1 = ...)"), "{wrong}");

    // Before its release, another change is part of the same major.
    let three = |version, reads| code(version, vec![item::<Three>("Note", reads, &[])], &[]);
    let again = written(&three("1.2.0", &[]), &changed)?;
    assert_eq!(again.major(), Some(2));
    // Taken back, nothing of it is left.
    let back = code("1.2.0", vec![item::<One>("Note", &[], &[])], &[]);
    assert_eq!(
        written(&back, &again)?.sections,
        base.sections,
        "a change that was taken back"
    );
    // After it, it is a major of its own, and each needs its reader.
    let after = written(&three("2.0.0", &[]), &changed)?;
    assert_eq!(after.major(), Some(3));
    assert_eq!(three("2.0.0", &[]).problems(&after).len(), 2);
    const BOTH: &[Reads] = &[reads(1), reads(2)];
    assert_eq!(three("2.0.0", BOTH).problems(&after), Vec::<String>::new());
    const MORE: &[Reads] = &[reads(1), reads(2), reads(3)];
    let needless = three("2.0.0", MORE).problems(&after).concat();
    assert!(needless.contains("no change starts there"), "{needless}");
    Ok(())
}

#[test]
fn a_major_is_above_the_newest_whatever_the_version_scheme() -> Checked {
    for (made, changed, released, expected) in [
        ("0.9.0", "0.9.0", "0.10.0", [1, 2, 3]),
        (
            "4.0.0-canary.1",
            "4.0.0-canary.1",
            "4.0.0-canary.2",
            [4, 5, 6],
        ),
        ("4.2.0", "4.2.0", "5.0.0", [4, 5, 6]),
        ("0.0.0", "0.0.0", "0.0.0", [1, 2, 3]),
        ("4.2.0", "8.0.0", "9.0.0", [4, 9, 10]),
    ] {
        let first = written(
            &code(made, vec![item::<One>("Note", &[], &[])], &[]),
            &File::default(),
        )?;
        let second = written(
            &code(changed, vec![item::<Two>("Note", &[], &[])], &[]),
            &first,
        )?;
        let third = written(
            &code(released, vec![item::<Three>("Note", &[], &[])], &[]),
            &second,
        )?;
        let majors: Vec<u32> = third.sections.into_keys().collect();
        assert_eq!(majors, expected, "{made} {changed} {released}");
    }
    Ok(())
}

#[test]
fn a_type_that_vanishes_is_accounted_for() -> Checked {
    const WAS: &[Was] = &[Was {
        name: "Note",
        moved: None,
    }];
    let both = || {
        vec![
            item::<One>("Note", &[], &[]),
            item::<Tag>("Label", &[], &[]),
        ]
    };
    let base = written(&code("1.0.0", both(), &[]), &File::default())?;
    let silent = code("1.0.0", vec![item::<Tag>("Label", &[], &[])], &[]);
    let wrong = written(&silent, &base).unwrap_err().concat();
    assert!(wrong.contains("Note is not defined any more"), "{wrong}");

    // Renamed as it is, no reader is needed. Renamed and changed, one is.
    let entry = |new| vec![new, item::<Tag>("Label", &[], &[])];
    let same = code("1.0.0", entry(item::<One>("Entry", &[], WAS)), &[]);
    let file = written(&same, &base)?;
    assert_eq!(same.problems(&file), Vec::<String>::new());
    let other = code("1.0.0", entry(item::<Two>("Entry", &[], WAS)), &[]);
    let file = written(&other, &base)?;
    let wrong = other.problems(&file).concat();
    assert!(wrong.contains("reads(1 = ...))]` on Entry"), "{wrong}");

    // The old name is taken for good.
    let mut reused = both();
    reused.push(item::<Two>("Entry", &[], &[]));
    let wrong = written(&code("2.0.0", reused, &[]), &file)
        .unwrap_err()
        .concat();
    assert!(wrong.contains("take another name"), "{wrong}");

    const GONE: &[Gone] = &[Gone {
        name: "Note",
        reads: &[],
    }];
    let gone = code("1.0.0", vec![item::<Tag>("Label", &[], &[])], GONE);
    let file = written(&gone, &base)?;
    assert_eq!(gone.problems(&file), Vec::<String>::new());
    assert_eq!(file.newest().len(), 1);
    Ok(())
}

#[test]
fn a_field_that_took_another_name_keeps_the_old_one_as_an_alias() -> Checked {
    const FIRST: &[Reads] = &[reads(1)];
    const READS: &[Reads] = &[reads(1), reads(2)];
    let one = code("1.0.0", vec![item::<One>("Note", &[], &[])], &[]);
    let base = written(&one, &File::default())?;
    let silent = code("1.0.0", vec![item::<GradeOnly>("Note", &[], &[])], &[]);
    let wrong = silent.problems(&written(&silent, &base)?).concat();
    assert!(wrong.contains("lose what they have in rank"), "{wrong}");
    assert!(wrong.contains("have no value for it"), "{wrong}");

    let both = code("1.0.0", vec![item::<Grade>("Note", FIRST, &[])], &[]);
    let file = written(&both, &base)?;
    assert_eq!(both.problems(&file), Vec::<String>::new());
    let later = code("2.0.0", vec![item::<GradeOnly>("Note", READS, &[])], &[]);
    let wrong = later.problems(&written(&later, &file)?).concat();
    assert!(wrong.contains("Keep the alias"), "{wrong}");
    Ok(())
}

#[test]
fn a_form_that_is_not_known_is_never_recorded() -> Checked {
    let by_hand = code("1.0.0", vec![item::<HoldsByHand>("Note", &[], &[])], &[]);
    let wrong = written(&by_hand, &File::default()).unwrap_err().concat();
    assert!(wrong.contains("ByHand"), "{wrong}");
    let states = code("1.0.0", vec![item::<States>("Note", &[], &[])], &[]);
    let file = written(&states, &File::default())?.to_string();
    assert!(file.contains(r#"  part: custom "two numbers with a dash""#));
    Ok(())
}

#[test]
fn the_types_inside_are_part_of_a_shape() -> Checked {
    let wrapped = code("1.0.0", vec![item::<Wrapped>("Note", &[], &[])], &[]);
    let file = written(&wrapped, &File::default())?.to_string();
    let types = file.split_once("at 1\n").map(|(_, types)| types);
    assert_eq!(
        types,
        Some(
            "stored Note\n  inner: @Kind\n\
             type Kind enum\n  holds: @One\n  named: {a: i64, wide_name: @Kind}\n  plain: nothing\n\
             type One\n  id: string\n  rank: i64\n"
        )
    );
    Ok(())
}

/// The variants are the same, and the values are not.
#[test]
fn how_an_enum_is_tagged_is_part_of_its_shape() -> Checked {
    let file = written(
        &code("1.0.0", vec![item::<HoldsPlain>("Note", &[], &[])], &[]),
        &File::default(),
    )?;
    let tagged = code("1.0.0", vec![item::<HoldsTagged>("Note", &[], &[])], &[]);
    let file = written(&tagged, &file)?;
    assert_eq!(file.major(), Some(2));
    let wrong = tagged.problems(&file).concat();
    assert!(wrong.contains("changed from major 1 to 2"), "{wrong}");
    Ok(())
}

#[test]
fn a_file_that_is_not_understood_is_refused() {
    for text in [
        "major 2\n\nat 1\n",
        "major 1\n\nat 1\nat 1\n",
        "major 1\n  a: i64\n",
        "major 1\n\nat 1\nstored Note\nstored Note\n",
        "major 1\n\nat 1\nkept Note\n",
        "<<<<<<< HEAD\nmajor 1\n",
    ] {
        assert!(File::parse(text).is_err(), "{text}");
    }
    assert_eq!(File::parse(""), Ok(File::default()));
}

fn doubled(field: &str, value: Value) -> Option<Value> {
    if field == "rank" {
        return Some(json!(value.as_i64()?.checked_mul(2)?));
    }
    Some(value)
}

#[test]
fn rows_go_through_the_reader_of_each_change() -> Checked {
    const READS: &[Reads] = &[
        Reads {
            from: 1,
            read: doubled,
        },
        reads(4),
    ];
    let mut file = written(
        &code("0.0.0", vec![item::<One>("Note", &[], &[])], &[]),
        &File::default(),
    )?;
    file = written(
        &code("3.0.0", vec![item::<Two>("Note", &[], &[])], &[]),
        &file,
    )?;
    let newest = code("4.0.0", vec![item::<Tag>("Note", READS, &[])], &[]);
    file = written(&newest, &file)?;
    assert_eq!(newest.problems(&file), Vec::<String>::new());
    let linked = Linked::new(file, &newest, Vec::new());
    let read = |major, field: &str| {
        let value = linked.read("Note", major, field, b"3")?;
        Ok(value.map(|value| String::from_utf8_lossy(&value).into_owned()))
    };
    let same = || Ok::<_, Unread>(Some("3".to_owned()));
    assert_eq!(read(0, "rank"), same(), "a development build");
    assert_eq!(read(2, "rank"), same(), "nothing changed at 3");
    assert_eq!(read(3, "rank"), Ok(Some("6".to_owned())));
    assert_eq!(read(4, "rank"), Ok(None), "the field is gone");
    assert_eq!(read(4, "id"), same());
    assert_eq!(linked.read("Note", 3, "rank", b"\"x\""), Err(Unread));
    assert_eq!(linked.older(), 0..5);
    Ok(())
}

/// Each row goes through the readers from the shape it has, and no other.
#[test]
fn rows_of_another_crate_start_at_their_own_shape() -> Checked {
    const WAS: &[Was] = &[Was {
        name: "Note",
        moved: Some(MovedFrom {
            package: "before",
            until: 5,
            reads: &[
                Reads {
                    from: 1,
                    read: doubled,
                },
                reads(3),
            ],
        }),
    }];
    let here = code("1.0.0", vec![item::<One>("Note", &[], WAS)], &[]);
    let file = written(&here, &File::default())?;
    assert_eq!(here.problems(&file), Vec::<String>::new());
    let linked = Linked::new(file, &here, Vec::new());
    let sources = linked.sources("notes");
    let [source] = sources.as_slice() else {
        return Err(vec![format!("{} sources", sources.len())]);
    };
    let read = |major| linked.bring(source, major, "rank", b"3");
    assert_eq!(read(1), Ok(Some(b"6".to_vec())));
    assert_eq!(read(2), Ok(Some(b"6".to_vec())), "nothing changed at 2");
    assert_eq!(read(3), Ok(Some(b"3".to_vec())));
    assert_eq!(read(4), Ok(Some(b"3".to_vec())));
    assert!(read(0).is_err());
    Ok(())
}
