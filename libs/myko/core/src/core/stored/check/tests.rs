#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::unnecessary_wraps,
    clippy::trivially_copy_pass_by_ref,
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
        pub(super) struct $name { $($(#[$on])* $field: $ty),* })+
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

#[derive(Serialize)]
struct ByHand;

#[derive(Stored)]
struct HoldsByHand {
    #[expect(dead_code, reason = "only its form is asked")]
    part: ByHand,
}

#[derive(Stored)]
struct States {
    #[stored_as("two numbers with a dash", sample = ByHand)]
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

/// `file` as the release `version` of the crate leaves it.
fn released(version: &str, items: Vec<StoredItem>, file: &File) -> Result<File, Vec<String>> {
    let file = code(version, items, &[]).release(file)?;
    assert_eq!(File::parse(&file.to_string()).as_ref(), Ok(&file));
    Ok(file)
}

fn written(code: &Code, file: &File) -> Result<File, Vec<String>> {
    let file = code.record(file)?;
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
    // After it, it is a major of its own, and each needs its reader. The
    // version says nothing of it: only the file does.
    const FIRST: &[Reads] = &[reads(1)];
    let changed = released(
        "2.0.0",
        vec![item::<Two>("Note", FIRST, &[])],
        &written(
            &code("1.2.0", vec![item::<Two>("Note", FIRST, &[])], &[]),
            &base,
        )?,
    )?;
    let after = written(&three("1.2.0", &[]), &changed)?;
    assert_eq!(after.major(), Some(3));
    assert_eq!(three("1.2.0", &[]).problems(&after).len(), 2);
    const BOTH: &[Reads] = &[reads(1), reads(2)];
    assert_eq!(three("1.2.0", BOTH).problems(&after), Vec::<String>::new());
    const MORE: &[Reads] = &[reads(1), reads(2), reads(3)];
    let needless = three("1.2.0", MORE).problems(&after).concat();
    assert!(needless.contains("no change starts there"), "{needless}");
    Ok(())
}

#[test]
fn a_major_is_above_the_newest_whatever_the_version_scheme() -> Checked {
    const FIRST: &[Reads] = &[reads(1), reads(4)];
    for (made, changed, closed, expected) in [
        ("0.9.0", "0.9.0", "0.10.0", [1, 2, 3]),
        (
            "4.0.0-canary.1",
            "4.0.0-canary.1",
            "4.0.0-canary.2",
            [4, 5, 6],
        ),
        ("4.2.0", "4.2.0", "5.0.0", [4, 5, 6]),
        ("0.0.0", "0.0.0", "0.0.0", [1, 2, 3]),
        ("0.0.0-dev", "0.0.0-dev", "0.0.0-dev", [1, 2, 3]),
        ("4.2.0", "8.0.0", "9.0.0", [4, 9, 10]),
    ] {
        let first = written(
            &code(made, vec![item::<One>("Note", &[], &[])], &[]),
            &File::default(),
        )?;
        let reads = &FIRST[usize::from(expected[0] == 4)..][..1];
        let two = || vec![item::<Two>("Note", reads, &[])];
        let second = written(&code(changed, two(), &[]), &first)?;
        assert!(second.open_since().is_some());
        let second = released(closed, two(), &second)?;
        assert!(second.open_since().is_none());
        let third = written(
            &code(closed, vec![item::<Three>("Note", &[], &[])], &[]),
            &second,
        )?;
        let majors: Vec<u32> = third.sections.into_keys().collect();
        assert_eq!(majors, expected, "{made} {changed} {closed}");
    }
    Ok(())
}

/// A crate that no release stamps is at 0.0.0-dev for ever. Its majors grow
/// with its releases, and not with each write of the file.
#[test]
fn a_crate_without_versions_follows_the_file() -> Checked {
    const FIRST: &[Reads] = &[reads(1)];
    let version = "0.0.0-dev";
    let mut file = written(
        &code(version, vec![item::<One>("Note", &[], &[])], &[]),
        &File::default(),
    )?;
    file = written(
        &code(version, vec![item::<Two>("Note", FIRST, &[])], &[]),
        &file,
    )?;
    let three = || vec![item::<Three>("Note", FIRST, &[])];
    file = written(&code(version, three(), &[]), &file)?;
    assert_eq!(file.major(), Some(2), "both are of the release to come");
    let file = released(version, three(), &file)?;
    assert_eq!(released(version, three(), &file)?, file);
    let later = written(
        &code(version, vec![item::<Two>("Note", &[], &[])], &[]),
        &file,
    )?;
    assert_eq!(later.major(), Some(3));
    Ok(())
}

#[test]
fn a_release_of_a_change_says_that_it_breaks() -> Checked {
    const FIRST: &[Reads] = &[reads(1), reads(4)];
    for (made, now, may) in [
        ("4.2.0", "5.0.0", true),
        ("4.2.0", "4.3.0", false),
        ("4.2.0", "4.2.0", false),
        ("0.9.0", "0.10.0", true),
        ("0.9.0", "0.9.1", false),
        ("0.9.0", "1.0.0", true),
        ("4.0.0-canary.1", "4.0.0-canary.2", true),
        ("4.0.0-canary.1", "4.0.0-canary.1", false),
        ("4.0.0-canary.1", "4.0.0", true),
        ("0.0.0-dev", "0.0.0-dev", true),
        ("0.0.0", "1.0.0", true),
    ] {
        let first = written(
            &code(made, vec![item::<One>("Note", &[], &[])], &[]),
            &File::default(),
        )?;
        let reads = &FIRST[usize::from(made.starts_with('4'))..][..1];
        let two = || vec![item::<Two>("Note", reads, &[])];
        let file = written(&code(made, two(), &[]), &first)?;
        assert_eq!(released(now, two(), &file).is_ok(), may, "{made} {now}");
        // What did not change goes out in any release.
        assert_eq!(
            released(now, vec![item::<One>("Note", &[], &[])], &first)?,
            first
        );
        // Nor does one go out whose file is not up to date.
        let old = vec![item::<One>("Note", &[], &[])];
        assert!(released("9.0.0", old, &file).is_err());
    }
    Ok(())
}

/// A branch that was cut before a release changes a type and writes its file.
/// The merge puts its change into the major that is out.
#[test]
fn a_change_of_a_released_major_is_refused() -> Checked {
    const FIRST: &[Reads] = &[reads(1)];
    let two = || vec![item::<Two>("Note", FIRST, &[])];
    let first = written(
        &code("1.0.0", vec![item::<One>("Note", &[], &[])], &[]),
        &File::default(),
    )?;
    let open = written(&code("1.0.0", two(), &[]), &first)?;
    let out = released("2.0.0", two(), &open)?.to_string();
    let branch = written(
        &code("1.0.0", vec![item::<Three>("Note", FIRST, &[])], &[]),
        &open,
    )?
    .to_string();
    let released_line = out.lines().find(|line| line.starts_with("released in"));
    let merged = branch.replace("not released, since 1.0.0", released_line.unwrap_or("none"));
    assert_ne!(merged, branch);
    let wrong = File::parse(&merged).unwrap_err();
    assert!(wrong.contains("changed at major 2"), "{wrong}");
    // So is one of an older major, and one of what is said of 0.
    for (from, to) in [
        ("  rank: i64", "  rank: i32"),
        ("released before this file, ", ""),
        ("at 2\n", "at 2\nstored More\n  a: i64\n"),
    ] {
        let edited = out.replace(from, to);
        assert_ne!(edited, out, "{from}");
        assert!(File::parse(&edited).is_err(), "{edited}");
    }
    let file = written(
        &code("0.0.0-dev", vec![item::<One>("Note", &[], &[])], &[]),
        &File::default(),
    )?;
    let edited = file.to_string().replace("0 is the first major\n", "");
    assert!(File::parse(&edited).is_err(), "{edited}");
    Ok(())
}

#[test]
fn rows_from_before_the_first_major_are_read_only_at_zero() -> Checked {
    const NOTE: &[Was] = &[was("Note")];
    let first = |version| {
        let code = code(version, vec![item::<One>("Note", &[], &[])], &[]);
        written(&code, &File::default())
    };
    // The crate had no version, so its rows were at 0. They still come along
    // after a rename.
    let page = code("0.0.0-dev", vec![item::<One>("Page", &[], NOTE)], &[]);
    let linked = Linked::new(written(&page, &first("0.0.0-dev")?)?, &page, Vec::new());
    let sources = linked.sources("notes");
    let brought = linked.bring(sources.first().unwrap(), 0, "rank", b"3");
    assert_eq!(brought, Ok(Some(b"3".to_vec())));

    // Another crate starts at 3. No build says what 2 was, or 0.
    let note = code("3.0.0", vec![item::<One>("Note", &[], &[])], &[]);
    let linked = Linked::new(first("3.0.0")?, &note, Vec::new());
    assert_eq!(linked.older(), 3..3);
    for major in [0, 2] {
        assert_eq!(linked.read("Note", major, "rank", b"3"), Err(Unread));
    }
    assert_eq!(
        linked.read("Note", 3, "rank", b"3"),
        Ok(Some(b"3".to_vec()))
    );
    Ok(())
}

/// A release commits the file, so the version it was written on tells whether
/// a release was made since without closing it.
#[test]
fn an_open_major_from_before_a_release_is_written_again() -> Checked {
    const FIRST: &[Reads] = &[reads(1)];
    let one = code("1.0.0", vec![item::<One>("Note", &[], &[])], &[]);
    let at = |version| code(version, vec![item::<Two>("Note", FIRST, &[])], &[]);
    let open = written(&at("1.0.0"), &written(&one, &File::default())?)?;
    assert_eq!(at("1.0.0").is_behind(&open), None);
    let why = at("2.0.0").is_behind(&open).unwrap_or_default();
    assert!(why.contains("since 1.0.0"), "{why}");
    let out = released("2.0.0", vec![item::<Two>("Note", FIRST, &[])], &open)?;
    assert_eq!(at("2.1.0").is_behind(&out), None);
    Ok(())
}

/// Two versions of one crate have types of one path.
#[test]
fn types_of_one_path_are_named_by_where_they_are() {
    let named = |places: [&'static str; 2]| {
        let mut shapes = Shapes::default();
        for place in places {
            shapes.define("other::Part", place, "Part", |_| Body::new(place));
        }
        shapes.named().0
    };
    assert_eq!(named(["1", "2"]), named(["2", "1"]));
}

/// A store in use has rows from before the file, and its author knows of
/// which major.
#[test]
fn the_first_major_can_be_set_by_hand() -> Checked {
    let one = code("12.1.0", vec![item::<One>("Note", &[], &[])], &[]);
    let file = written(&one, &File::parse("first major 7\n").unwrap())?;
    assert_eq!((file.major(), file.takes_zero), (Some(7), false));
    let dev = code("0.0.0-dev", vec![item::<One>("Note", &[], &[])], &[]);
    let file = written(&dev, &File::parse("first major 3\n").unwrap())?;
    assert_eq!((file.major(), file.takes_zero), (Some(3), false));
    let file = written(&dev, &File::default())?;
    assert_eq!((file.major(), file.takes_zero), (Some(1), true));
    for text in ["first major 0\n", "first major x\n", "first 3\n"] {
        assert!(File::parse(text).is_err(), "{text}");
    }
    let both = format!("first major 3\n{file}");
    assert!(File::parse(&both).is_err(), "{both}");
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

const fn was(name: &'static str) -> Was {
    Was { name, moved: None }
}

/// The file after each of these releases, or why one of them is refused.
fn releases(all: Vec<(Vec<StoredItem>, &'static [Gone])>) -> Result<File, Vec<String>> {
    let mut file = File::default();
    for (items, gone) in all {
        let code = code("0.0.0-dev", items, gone);
        file = written(&code, &file)?;
        file = code.release(&file)?;
    }
    Ok(file)
}

/// The builds of one crate do not all have the same features.
#[test]
fn a_type_that_only_some_builds_define_is_kept_in_the_file() -> Checked {
    let with = |items: Vec<StoredItem>| Code {
        optional: &["Label"],
        ..code("1.0.0", items, &[])
    };
    let note = || item::<One>("Note", &[], &[]);
    let label = || item::<Tag>("Label", &[], &[]);
    let file = written(&with(vec![note(), label()]), &File::default())?;
    let few = with(vec![note()]);
    assert_eq!(few.problems(&file), Vec::<String>::new());
    assert_eq!(written(&few, &file)?, file);
    assert!(!code("1.0.0", vec![note()], &[]).problems(&file).is_empty());

    // Its change is seen, its reader is asked for where it is defined, and no
    // build without it writes it away.
    const FIRST: &[Reads] = &[reads(1)];
    let changed = |reads| with(vec![note(), item::<SomeRank>("Label", reads, &[])]);
    let file = written(&changed(FIRST), &file)?;
    assert_eq!(file.major(), Some(2));
    assert!(!changed(&[]).problems(&file).is_empty());
    assert_eq!(few.problems(&file), Vec::<String>::new());
    assert_eq!(written(&few, &file)?, file);
    let wrong = written(&with(vec![item::<Two>("Note", FIRST, &[])]), &file).unwrap_err();
    assert!(wrong.concat().contains("Label changed since"), "{wrong:?}");
    Ok(())
}

const GONE_NOTE: &[Gone] = &[Gone {
    name: "Note",
    reads: &[],
}];

/// A row of the first type would be read as one of the second.
#[test]
fn a_name_is_never_given_to_another_type() -> Checked {
    const WAS_NOTE: &[Was] = &[was("Note")];
    let note = || vec![item::<One>("Note", &[], &[])];
    let entry = || vec![item::<One>("Entry", &[], WAS_NOTE)];

    // The name is free after a rename, later or at once.
    let mut both = entry();
    both.extend(note());
    let wrong = releases(vec![(note(), &[]), (entry(), &[]), (both, &[])]).unwrap_err();
    assert!(wrong.concat().contains("Take another name"), "{wrong:?}");
    let mut both = entry();
    both.push(item::<Two>("Note", &[], &[]));
    let wrong = releases(vec![(note(), &[]), (both, &[])]).unwrap_err();
    assert!(wrong.concat().contains("still defined"), "{wrong:?}");

    // And after the type is gone.
    let label = || vec![item::<Tag>("Label", &[], &[])];
    let wrong = releases(vec![(note(), &[]), (label(), GONE_NOTE), (note(), &[])]).unwrap_err();
    assert!(wrong.concat().contains("a type that is gone"), "{wrong:?}");

    // Nor do two types take the rows of one.
    let two = vec![
        item::<One>("Entry", &[], WAS_NOTE),
        item::<One>("Page", &[], WAS_NOTE),
    ];
    let wrong = releases(vec![(note(), &[]), (two, &[])]).unwrap_err();
    assert!(
        wrong.concat().contains("both say they were Note"),
        "{wrong:?}"
    );
    // One that was taken is not taken again.
    let later = vec![
        item::<One>("Entry", &[], &[]),
        item::<One>("Page", &[], WAS_NOTE),
    ];
    let wrong = releases(vec![(note(), &[]), (entry(), &[]), (later, &[])]).unwrap_err();
    assert!(wrong.concat().contains("is now Entry"), "{wrong:?}");
    Ok(())
}

#[test]
fn a_type_has_its_own_name_again() -> Checked {
    const WAS_NOTE: &[Was] = &[was("Note")];
    const WAS_ENTRY: &[Was] = &[was("Entry")];
    const FIRST: &[Reads] = &[Reads {
        from: 1,
        read: doubled,
    }];
    let note = |reads, was| vec![item::<Two>("Note", reads, was)];
    let entry = |reads| vec![item::<Two>("Entry", reads, WAS_NOTE)];
    let file = releases(vec![
        (vec![item::<One>("Note", &[], &[])], &[]),
        (entry(FIRST), &[]),
        (note(FIRST, WAS_ENTRY), &[]),
    ])?;
    let now = code("0.0.0-dev", note(FIRST, WAS_ENTRY), &[]);
    let linked = Linked::new(file, &now, Vec::new());
    assert_eq!(linked.named_since("Note"), Some(3));
    // A row that stayed under its name goes through the change made while the
    // type had another one.
    let steps = |major| linked.read("Note", major, "rank", b"3");
    assert_eq!(steps(1), Ok(Some(b"3".to_vec())));
    assert_eq!(steps(2), Ok(Some(b"6".to_vec())));
    let sources = linked.sources("notes");
    let [source] = sources.as_slice() else {
        return Err(vec![format!("{} sources", sources.len())]);
    };
    assert_eq!((source.name.as_str(), source.now), ("Entry", "Note"));
    assert_eq!(linked.took(source), Some(3));
    assert_eq!(
        linked.bring(source, 2, "rank", b"3"),
        Ok(Some(b"3".to_vec()))
    );

    // One that was gone comes back only as itself.
    let label = || vec![item::<Tag>("Label", &[], &[])];
    let file = releases(vec![
        (vec![item::<One>("Note", &[], &[])], &[]),
        (label(), GONE_NOTE),
        (
            note(FIRST, WAS_NOTE).into_iter().chain(label()).collect(),
            &[],
        ),
    ])?;
    assert_eq!(file.major(), Some(3));
    let now = code("0.0.0-dev", note(FIRST, WAS_NOTE), &[]);
    let linked = Linked::new(file, &now, Vec::new());
    assert_eq!(
        linked.read("Note", 2, "rank", b"3"),
        Ok(Some(b"6".to_vec()))
    );
    assert!(linked.sources("notes").is_empty());
    Ok(())
}

/// Each name in a line of them brings its rows to the last one.
#[test]
fn a_type_that_had_two_names_before_takes_the_rows_of_both() -> Checked {
    const FIRST: &[Reads] = &[Reads {
        from: 1,
        read: doubled,
    }];
    const NOTE: &[Was] = &[was("Note")];
    const BOTH: &[Was] = &[was("Entry"), was("Note")];
    let last = || vec![item::<Two>("Page", FIRST, BOTH)];
    let file = releases(vec![
        (vec![item::<One>("Note", &[], &[])], &[]),
        (vec![item::<Two>("Entry", FIRST, NOTE)], &[]),
        (last(), &[]),
    ])?;
    let linked = Linked::new(file, &code("0.0.0-dev", last(), &[]), Vec::new());
    let sources = linked.sources("notes");
    let mut found: Vec<_> = sources
        .iter()
        .map(|source| {
            let first = linked.bring(source, 1, "rank", b"3").ok().flatten();
            let first = first.map(|value| String::from_utf8_lossy(&value).into_owned());
            (source.name.as_str(), linked.took(source), first)
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            ("Entry", Some(3), None),
            ("Note", Some(3), Some("6".to_owned())),
        ]
    );
    Ok(())
}

shapes! {
    Plainly { id: String, #[serde(default)] rank: i64 }
    ByValue { id: String, #[serde(default = "five")] rank: i64 }
    LeftOut { id: String, #[serde(default, skip_serializing_if = "is_zero")] rank: i64 }
    LeftOutBare { id: String, #[serde(skip_serializing_if = "is_zero")] rank: i64 }
    #[serde(tag = "kind")]
    Marked { id: String, rank: i64 }
    #[serde(tag = "kind", rename = "Other")]
    MarkedOther { id: String, rank: i64 }
    Newer { id: String, #[serde(default = "changing")] rank: u64 }
    Said { id: String, #[serde(default = "changing")] #[stored_default("a count")] rank: u64 }
    SomeRank { id: String, rank: Option<i64> }
    NoneLeftOut { id: String, #[serde(skip_serializing_if = "Option::is_none")] rank: Option<i64> }
}

#[derive(Serialize, Deserialize, Stored)]
#[serde(default)]
struct AllDefault {
    id: String,
    rank: i64,
}

impl Default for AllDefault {
    fn default() -> Self {
        Self {
            id: String::new(),
            rank: RANK.get(),
        }
    }
}

thread_local! {
    static RANK: std::cell::Cell<i64> = const { std::cell::Cell::new(5) };
}

fn five() -> i64 {
    RANK.get()
}

const fn is_zero(rank: &i64) -> bool {
    *rank == 0
}

fn changing() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Whether `new` in the place of `old` is a change of the type.
fn is_change(old: StoredItem, new: StoredItem) -> Result<bool, Vec<String>> {
    let file = written(&code("1.0.0", vec![old], &[]), &File::default())?;
    let file = written(&code("1.0.0", vec![new], &[]), &file)?;
    Ok(file.major() == Some(2))
}

/// Each of these reads or writes a row otherwise, with the same fields.
#[test]
fn what_changes_a_row_changes_the_shape() -> Checked {
    let one = || item::<One>("Note", &[], &[]);
    let plainly = || item::<Plainly>("Note", &[], &[]);
    for (what, old, new, is) in [
        ("a default", one(), plainly(), true),
        (
            "its value",
            plainly(),
            item::<ByValue>("Note", &[], &[]),
            true,
        ),
        (
            "left out",
            plainly(),
            item::<LeftOut>("Note", &[], &[]),
            true,
        ),
        ("a tag", one(), item::<Marked>("Note", &[], &[]), true),
        (
            "its name",
            item::<Marked>("Note", &[], &[]),
            item::<MarkedOther>("Note", &[], &[]),
            true,
        ),
        (
            "null left out",
            item::<SomeRank>("Note", &[], &[]),
            item::<NoneLeftOut>("Note", &[], &[]),
            false,
        ),
        ("nothing", one(), one(), false),
    ] {
        assert_eq!(is_change(old, new)?, is, "{what}");
    }
    let refused = |item| code("1.0.0", vec![item], &[]).record(&File::default());
    let wrong = refused(item::<LeftOutBare>("Note", &[], &[])).unwrap_err();
    assert!(wrong.concat().contains("Give it a default"), "{wrong:?}");
    let wrong = refused(item::<Newer>("Note", &[], &[])).unwrap_err();
    assert!(wrong.concat().contains("stored_default"), "{wrong:?}");
    let said = refused(item::<Said>("Note", &[], &[]))?.to_string();
    assert!(said.contains(r#"rank: u64 or varying "a count""#), "{said}");
    Ok(())
}

/// The text of the program is the same but for the body of a function.
#[test]
fn another_value_from_the_same_default_is_a_change() -> Checked {
    let items = || {
        vec![
            item::<ByValue>("Note", &[], &[]),
            item::<AllDefault>("Page", &[], &[]),
        ]
    };
    let file = written(&code("1.0.0", items(), &[]), &File::default())?;
    RANK.set(6);
    let wrong = code("1.0.0", items(), &[]).problems(&file).concat();
    RANK.set(5);
    assert!(wrong.contains("as they are: Note, Page"), "{wrong}");
    Ok(())
}

mod left {
    use super::*;
    shapes! { Part { a: i64 } }
}

mod right {
    use super::*;
    shapes! { Part { b: i64 } }
}

shapes! {
    Both { #[serde(flatten)] left: left::Part, #[serde(flatten)] right: right::Part }
    HoldsLeft { part: left::Part }
    HoldsRight { part: right::Part }
}

/// The linker decides which type is found first.
#[test]
fn the_file_does_not_depend_on_the_order_of_the_types() -> Checked {
    type Make = fn() -> StoredItem;
    let all: [Make; 3] = [
        || item::<Both>("Both", &[], &[]),
        || item::<HoldsLeft>("HoldsLeft", &[], &[]),
        || item::<HoldsRight>("HoldsRight", &[], &[]),
    ];
    let mut texts = BTreeSet::new();
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let items = order.into_iter().map(|at: usize| all[at]()).collect();
        let file = written(&code("1.0.0", items, &[]), &File::default())?;
        texts.insert(file.to_string());
    }
    assert_eq!(texts.len(), 1, "{texts:#?}");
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
    let file = released("2.0.0", vec![item::<Grade>("Note", FIRST, &[])], &file)?;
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
    assert!(file.contains(r#"  part: custom "two numbers with a dash" as null"#));
    Ok(())
}

#[test]
fn the_types_inside_are_part_of_a_shape() -> Checked {
    let wrapped = code("1.0.0", vec![item::<Wrapped>("Note", &[], &[])], &[]);
    let file = written(&wrapped, &File::default())?.to_string();
    let types = file.split_once("\nstored ").map(|(_, types)| types);
    assert_eq!(
        types,
        Some(
            "Note\n  inner: @Kind\n\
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
        "major 1\n\nat 1\nstored Note\n",
        "major 1\n\nat 1\nreleased in 1.0.0\nstored Note\n",
        "major 2\n\nat 2\nnot released, since 1.0.0\n\nat 1\nnot released, since 1.0.0\n",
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
    const FIRST: &[Reads] = &[reads(1)];
    let two = || vec![item::<Two>("Note", FIRST, &[])];
    file = written(&code("3.0.0", two(), &[]), &file)?;
    file = released("4.0.0", two(), &file)?;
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
                ReadsThere {
                    from: 1,
                    to: 2,
                    read: doubled,
                },
                ReadsThere {
                    from: 3,
                    to: 4,
                    read: as_is,
                },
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
    assert_eq!(read(5), read(4), "written again after the type was gone");
    assert!(read(0).is_err());
    assert_eq!(
        linked.bring(source, 1, "color", b"3"),
        Ok(None),
        "the type has no such field here"
    );
    assert_eq!(linked.took(source), Some(1));
    Ok(())
}

/// The other crate is linked, so what a reader says can be compared.
#[test]
fn a_reader_of_a_moved_type_takes_one_shape() -> Checked {
    const FIRST: &[Reads] = &[reads(1)];
    const ALL: &[Was] = &[Was {
        name: "Note",
        moved: Some(MovedFrom {
            package: "before",
            until: 3,
            reads: &[ReadsThere {
                from: 1,
                to: 2,
                read: as_is,
            }],
        }),
    }];
    const EACH: &[Was] = &[Was {
        name: "Note",
        moved: Some(MovedFrom {
            package: "before",
            until: 3,
            reads: &[
                ReadsThere {
                    from: 1,
                    to: 1,
                    read: as_is,
                },
                ReadsThere {
                    from: 2,
                    to: 2,
                    read: as_is,
                },
            ],
        }),
    }];
    let label = || vec![item::<Tag>("Label", &[], &[])];
    let changed = releases(vec![
        (vec![item::<One>("Note", &[], &[])], &[]),
        (vec![item::<Two>("Note", FIRST, &[])], &[]),
        (
            label(),
            &[Gone {
                name: "Note",
                reads: FIRST,
            }],
        ),
    ])?;
    let before = code("0.0.0-dev", label(), &[]);
    let odds = |was, second: &'static [Was]| {
        let now = code("1.0.0", vec![item::<Two>("Page", &[], was)], &[]);
        let other = code("1.0.0", vec![item::<Two>("Entry", &[], second)], &[]);
        let linked = BTreeMap::from([
            ("before", Linked::new(changed.clone(), &before, Vec::new())),
            (
                "now",
                Linked::new(written(&now, &File::default())?, &now, Vec::new()),
            ),
            (
                "other",
                Linked::new(written(&other, &File::default())?, &other, Vec::new()),
            ),
        ]);
        Ok::<_, Vec<String>>(super::super::lineage::at_odds(&linked))
    };
    assert_eq!(odds(EACH, &[])?, []);
    let wrong = odds(ALL, &[])?;
    assert_eq!(wrong.len(), 1);
    assert!(wrong[0].1.contains("changed there at 2"), "{wrong:?}");
    let crates: Vec<_> = odds(EACH, EACH)?.iter().map(|(name, _)| *name).collect();
    assert_eq!(crates, ["other", "now"], "both take its rows");
    Ok(())
}

#[test]
fn a_type_keeps_saying_which_crate_it_was_of() -> Checked {
    const WAS: &[Was] = &[Was {
        name: "Note",
        moved: Some(MovedFrom {
            package: "before",
            until: 2,
            reads: &[ReadsThere {
                from: 1,
                to: 1,
                read: as_is,
            }],
        }),
    }];
    let with = code("1.0.0", vec![item::<One>("Note", &[], WAS)], &[]);
    let file = written(&with, &File::default())?;
    let without = code("1.0.0", vec![item::<One>("Note", &[], &[])], &[]);
    let wrong = without.problems(&file).concat();
    assert!(wrong.contains("Keep it in `was(...)`"), "{wrong}");
    Ok(())
}
