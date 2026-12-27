//! A crash left a command in parts, and the next start is of a build with a
//! newer major.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing
)]

mod builds;
mod common;

use std::path::{Path, PathBuf};

use builds::{Build, Running};
use myko_entry::{
    Authority, Began, Edit, FieldEdit, FieldEdits, Group, Operation, Origin, Payload, Seen,
    Subject, TypeName,
};
use myko_node::{Build as Reads, Draft};
use serde_json::{Value, json};

fn folder(name: &str) -> PathBuf {
    let root =
        std::env::var_os("MYKO_NODE_STORE_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let folder = root.join(format!("myko-cut-majors-{name}-{}", std::process::id()));
    if folder.exists() {
        std::fs::remove_dir_all(&folder).unwrap();
    }
    folder
}

/// A change of one field, or a removal.
type Write<'a> = (&'a str, &'a str, &'a str, Option<(&'a str, &'a str)>);

/// Leaves in `folder` what a crash in the middle of the command `tx` does:
/// `writes`, each of a package at `major`, and that they are of a command.
fn cut(folder: &Path, tx: &str, major: u32, writes: &[Write<'_>]) {
    let reads = Reads::opaque()
        .reading("fixture-notes", major)
        .reading("fixture-unread", major);
    let (mut node, root) = common::node_of(folder, reads);
    let mut group = [0; 16];
    group[..tx.len()].copy_from_slice(tx.as_bytes());
    let group = Group(group);
    let origin = Origin {
        transaction: tx.into(),
        operation: Some(Operation {
            command: "Cut".into(),
            user: Some("ann".into()),
            undoes: None,
            client: None,
            lineage: Vec::new(),
        }),
    };
    let mut entries = Vec::new();
    for (package, ty, id, field) in writes {
        let edit = field.map_or_else(
            || Edit::Remove(Seen::default()),
            |(field, value)| {
                let edit = FieldEdit {
                    field: field.into(),
                    value: Some(Payload::new(value.as_bytes().to_vec())),
                    seen: Seen::default(),
                };
                Edit::Fields(FieldEdits::new(vec![edit]).unwrap())
            },
        );
        let draft = Draft {
            ty: TypeName::new(package, ty, major),
            subject: Subject::Entity((*id).into()),
            edit,
            authority: Authority::Relaxed,
        };
        let entry = node
            .write_seen_from(root, draft, Some(origin.clone()), Some(group))
            .unwrap();
        let number = entry.header().head().unwrap().number.get();
        entries.push((number, number));
    }
    let began = Began {
        command: group,
        name: "Cut".into(),
        transaction: tx.into(),
        user: Some("ann".into()),
        entries,
    };
    node.state_commands(root, vec![began], Vec::new(), Vec::new())
        .unwrap();
}

fn health(found: &Value) -> &str {
    found["health"].as_str().unwrap()
}

fn begun(folder: &Path) -> (Value, Value) {
    let mut one = Running::start(Build::One);
    one.open(folder);
    let place = json!({ "x": 1, "y": null });
    let plain = json!({ "id": "a", "title": "t", "place": place });
    let ranked = json!({ "id": "a", "rank": 7, "note": "n" });
    one.edit("first", "Plain", &plain, false).unwrap();
    one.edit("second", "Ranked", &ranked, false).unwrap();
    one.set("Loose", &json!({ "id": "a", "size": 3 })).unwrap();
    one.close();
    (plain, ranked)
}

/// The start raises the level, lists the command, and one undo takes back what
/// it wrote in the older major.
#[test]
fn a_command_in_parts_is_listed_and_undone_after_a_raise() {
    let folder = folder("raise");
    let (plain, _) = begun(&folder);
    cut(
        &folder,
        "cut",
        1,
        &[
            ("fixture-notes", "Ranked", "a", Some(("rank", "8"))),
            ("fixture-notes", "Plain", "a", None),
        ],
    );
    let mut three = Running::start(Build::Three);
    let rank = |value: i64| json!({ "id": "a", "rank": { "value": value, "unit": "Steps" } });
    for _ in 0..2 {
        let found = three.open(&folder);
        assert_eq!(found["rows"]["Ranked"]["a"], rank(8));
        assert_eq!(found["rows"]["Plain"], Value::Null);
        assert!(
            health(&found).contains("a crash interrupted 1 command(s)")
                && health(&found).contains("Cut ("),
            "{found}"
        );
        let listed = three.ask(&json!({ "do": "interrupted" })).unwrap();
        assert_eq!(listed, json!({ "cut": ["Plain a", "Ranked a"] }));
        three.close();
    }
    three.open(&folder);
    three.undo("cut", "back").unwrap();
    three.close();
    let found = three.open(&folder);
    assert_eq!(found["rows"]["Ranked"]["a"], rank(7));
    assert_eq!(found["rows"]["Plain"]["a"], plain);
    three.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The type is of another package since. The row is listed under the name that
/// the history has for it, which is not that of the type here.
#[test]
fn a_command_in_parts_names_a_row_whose_type_moved() {
    let folder = folder("moved");
    let mut two = Running::start(Build::Two);
    two.open(&folder);
    two.edit("first", "Tag", &json!({ "id": "a", "label": "l" }), false)
        .unwrap();
    two.close();
    let label = ("label", "\"cut\"");
    cut(
        &folder,
        "cut",
        2,
        &[("fixture-notes", "Tag", "a", Some(label))],
    );
    let mut three = Running::start(Build::Three);
    let found = three.open(&folder);
    assert_eq!(found["rows"]["Tag"]["a"]["label"], "cut");
    let listed = three.ask(&json!({ "do": "interrupted" })).unwrap();
    assert_eq!(listed, json!({ "cut": ["fixture-notes/Tag a"] }));
    // As for any change from before the move.
    let why = three.undo("cut", "back").unwrap_err();
    assert!(why.contains("is fixture-tags/Tag now"), "{why}");
    three.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// What the health says of rows that are held and of a command in parts are
/// both there, also after the load said what it found.
#[test]
fn a_removed_row_that_this_build_does_not_read_stops_nothing_of_a_start() {
    let folder = folder("unread");
    let (plain, _) = begun(&folder);
    cut(
        &folder,
        "removes",
        1,
        &[("fixture-unread", "Loose", "a", None)],
    );
    let title = ("title", "\"cut\"");
    cut(
        &folder,
        "edits",
        1,
        &[("fixture-notes", "Plain", "a", Some(title))],
    );
    common::write_row(
        &folder,
        &TypeName::new("fixture-unread", "Loose", 1),
        "b",
        &[("id", "\"b\""), ("size", "4")],
    );
    // This build has no reader for `Loose`, and holds it.
    let mut two = Running::start(Build::Two);
    let found = two.open(&folder);
    assert_eq!(found["held"], json!({ "fixture-unread/Loose@1": 1 }));
    for part in ["fixture-unread", "a crash interrupted 2 command(s)"] {
        assert!(health(&found).contains(part), "{part}: {found}");
    }
    // The start went on to its end, so nothing more comes to the commands.
    two.undo("edits", "back").unwrap();
    two.close();
    let found = two.open(&folder);
    assert_eq!(found["rows"]["Plain"]["a"], plain);
    two.close();
    std::fs::remove_dir_all(&folder).unwrap();
}
