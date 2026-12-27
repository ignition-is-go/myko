//! A store that builds with other majors of its type crates open in turn.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod builds;
mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use builds::{BUILDS, Build, Running};
use myko_entry::{Keypair, Sequence, Subject, TypeName};
use myko_journal::{Journal, MemoryJournal};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build as Reads, Identity, Node, Shown, Verdict};
use serde_json::{Value, json};

/// How many random histories to run.
const HISTORIES_ENV: &str = "MYKO_NODE_STORE_MAJOR_HISTORIES";
/// The first of them, to run one again.
const SEED_ENV: &str = "MYKO_NODE_STORE_MAJOR_SEED";

fn folder(name: &str) -> PathBuf {
    let root =
        std::env::var_os("MYKO_NODE_STORE_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let folder = root.join(format!("myko-old-majors-{name}-{}", std::process::id()));
    if folder.exists() {
        std::fs::remove_dir_all(&folder).unwrap();
    }
    folder
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |text| text.parse().unwrap())
}

/// The command every type crate has, over the crates of each build.
///
/// `MYKO_STORED_TYPES=write` writes their files, as for any crate.
#[test]
fn a_missing_reader_fails_the_check_and_is_named() {
    for build in BUILDS {
        for package in ["notes", "unread", "tags", "early", "first"] {
            let folder = build.folder().join(package);
            if !folder.join("stored-types.txt").exists() {
                continue;
            }
            let checked = Running::start(build).ask(&json!({
                "do": "check",
                "package": format!("fixture-{package}"),
                "folder": folder,
            }));
            if (build, package) == (Build::Two, "unread") {
                let why = checked.unwrap_err();
                assert!(why.contains("Loose changed from major 1 to 2"), "{why}");
                assert!(why.contains("#[myko_item(reads(1 = ...))]"), "{why}");
            } else {
                assert_eq!(checked, Ok(Value::Null), "{build:?} {package}");
            }
        }
    }
}

#[test]
fn rows_come_along_over_three_majors_and_a_build_without_a_reader_holds_them() {
    let folder = folder("chain");
    let mut one = Running::start(Build::One);
    one.open(&folder);
    let place = json!({ "x": 1, "y": null });
    let plain = json!({ "id": "a", "title": "t", "place": place });
    for (ty, row) in [
        ("Plain", &plain),
        ("Ranked", &json!({ "id": "a", "rank": 7, "note": "n" })),
        ("Dropped", &json!({ "id": "a", "text": "x" })),
        ("Draft", &json!({ "id": "a", "body": "b" })),
        ("Tag", &json!({ "id": "a", "label": "l" })),
        ("Loose", &json!({ "id": "a", "size": 3 })),
        ("Mark", &json!({ "id": "a", "at": 9 })),
    ] {
        one.set(ty, row).unwrap();
    }
    one.close();

    let mut two = Running::start(Build::Two);
    let found = two.open(&folder);
    assert_eq!(
        found["rows"],
        json!({
            "Plain": { "a": plain },
            "Ranked": { "a": { "id": "a", "rank": "7", "note": "n" } },
            "Dropped": { "a": { "id": "a", "text": "x" } },
            "Draft": { "a": { "id": "a", "body": "b", "pinned": null } },
            "Tag": { "a": { "id": "a", "label": "l" } },
            "Mark": { "a": { "id": "a", "at": 9 } },
        })
    );
    assert_eq!(found["held"], json!({ "fixture-unread/Loose@1": 1 }));
    let health = found["health"].as_str().unwrap();
    assert!(health.contains("1 of fixture-unread/Loose@1"), "{health}");
    let why = two
        .set("Loose", &json!({ "id": "a", "size": "4" }))
        .unwrap_err();
    assert!(why.contains("Loose changed from major 1 to 2"), "{why}");
    two.set("Early", &json!({ "id": "a", "count": 5 })).unwrap();
    two.close();

    // An older build holds what a newer one raised, and loses nothing of it.
    let found = one.open(&folder);
    assert_eq!(
        found["rows"],
        json!({
            "Loose": { "a": { "id": "a", "size": 3 } },
            "Mark": { "a": { "id": "a", "at": 9 } },
        })
    );
    assert_eq!(found["held"].as_object().unwrap().len(), 5, "{found}");
    let why = one.set("Plain", &plain).unwrap_err();
    assert!(why.contains("It needs a newer build"), "{why}");
    one.close();

    let newest = json!({
        "Plain": { "a": plain },
        "Ranked": { "a": { "id": "a", "rank": { "value": 7, "unit": "Steps" } } },
        "Page": { "a": { "id": "a", "body": "b", "pinned": false } },
        "Tag": { "a": { "id": "a", "label": "l", "weight": 0 } },
        "Loose": { "a": { "id": "a", "size": "3" } },
        "Early": { "a": { "id": "a", "count": 5 } },
        "Mark": { "a": { "id": "a", "at": "9" } },
    });
    // A release that changed nothing and the one before it take turns.
    for build in [Build::Three, Build::Four, Build::Three] {
        let mut running = Running::start(build);
        let found = running.open(&folder);
        assert_eq!(found["rows"], newest, "{build:?}");
        assert_eq!(found["held"], json!({}));
        assert_eq!(
            found["unregistered"],
            json!({ "fixture-notes/Dropped@3": 1 })
        );
        // The build that wrote `Early` had no file for it, so it noted nothing.
        assert_eq!(found["health"], "None");
        assert_eq!(without_form(&found), ["fixture-early/Early"]);
        running.close();
    }
    // `note` is gone at major 3. A later major may take the name again, and
    // must not find what an older one meant by it.
    {
        let reads = Reads::opaque().reading("fixture-notes", 3);
        let (node, root) = common::node_of(&folder, reads);
        let ty = TypeName::new("fixture-notes", "Ranked", 3);
        let subject = myko_entry::Subject::Entity("a".into());
        let shown = node.shown(root, &ty, &subject, "note");
        assert_eq!(shown.value, Shown::Absent);
    }
    // The crate that `Mark` left is not linked any more, and a build that
    // knows it there says so all the same.
    let found = one.open(&folder);
    let health = found["health"].as_str().unwrap();
    assert!(
        health.contains("rows of fixture-first are at major 2"),
        "{health}"
    );
    one.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// `Extra` is new in the fourth build, and the major is the same.
#[test]
fn rows_of_a_type_that_a_newer_build_added_stay_as_they_are() {
    let folder = folder("added");
    let extra = |text: &str| json!({ "id": "a", "text": text });
    let ranked = |rank: i64| json!({ "id": "a", "rank": { "value": rank, "unit": "Steps" } });
    let mut four = Running::start(Build::Four);
    four.open(&folder);
    four.edit("e1", "Extra", &extra("one"), false).unwrap();
    four.edit("e2", "Extra", &extra("two"), false).unwrap();
    four.edit("r1", "Ranked", &ranked(1), false).unwrap();
    four.close();

    let mut three = Running::start(Build::Three);
    let entries = common::entries_on_disk(&folder);
    for _ in 0..2 {
        // The types it has are as always.
        let found = three.open(&folder);
        assert_eq!(found["rows"], json!({ "Ranked": { "a": ranked(1) } }));
        assert_eq!(found["held"], json!({}));
        let count = json!({ "fixture-notes/Extra@3": 1 });
        assert_eq!(found["unregistered"], count);
        let health = found["health"].as_str().unwrap();
        assert!(
            health.contains("a newer build wrote rows of types")
                && health.contains("1 of fixture-notes/Extra@3"),
            "{health}"
        );
        // It neither offers nor does what it cannot show.
        let offered = three.ask(&json!({ "do": "offered" }));
        assert_eq!(offered, Ok(json!(["r1"])));
        let why = three.undo("e2", "u-e2").unwrap_err();
        assert!(why.contains("does not define"), "{why}");
        assert!(three.set("Extra", &extra("three")).is_err());
        three.close();
    }
    let after = common::entries_on_disk(&folder);
    let more = after.len() - entries.len();
    assert_eq!(after[..entries.len()], entries[..], "and {more} more");
    three.open(&folder);
    three.edit("r2", "Ranked", &ranked(2), false).unwrap();
    three.undo("r2", "u-r2").unwrap();
    three.close();

    let found = four.open(&folder);
    assert_eq!(found["rows"]["Extra"], json!({ "a": extra("two") }));
    assert_eq!(found["health"], "None");
    four.undo("e2", "u-e2").unwrap();
    four.close();
    let found = four.open(&folder);
    assert_eq!(found["rows"]["Extra"], json!({ "a": extra("one") }));
    four.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The build that raises has never heard of the type.
#[test]
fn a_raise_leaves_rows_of_a_type_that_the_build_does_not_know() {
    let folder = folder("added-raise");
    let mut one = Running::start(Build::One);
    one.open(&folder);
    let row = json!({ "id": "a", "rank": 7, "note": "n" });
    one.set("Ranked", &row).unwrap();
    one.close();
    let ty = TypeName::new("fixture-notes", "Extra", 1);
    let fields = [("id", "\"a\""), ("text", "\"kept\"")];
    common::write_row(&folder, &ty, "a", &fields);

    let mut three = Running::start(Build::Three);
    let found = three.open(&folder);
    assert_eq!(found["held"], json!({}));
    assert_eq!(found["rows"]["Ranked"]["a"]["rank"]["value"], json!(7));
    let count = json!({ "fixture-notes/Extra@3": 1 });
    assert_eq!(found["unregistered"], count);
    three.close();
    let mut four = Running::start(Build::Four);
    let kept = json!({ "a": { "id": "a", "text": "kept" } });
    assert_eq!(four.open(&folder)["rows"]["Extra"], kept);
    four.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Everything a node holds, chain by chain, as it hands it to another.
fn all_of(journal: &impl Journal) -> Vec<Vec<u8>> {
    let mut all = Vec::new();
    for chain in journal.chains().unwrap() {
        let mut number = Some(Sequence::FIRST);
        while let Some(at) = number {
            let found = journal.at(&chain, at).unwrap();
            if found.is_empty() {
                break;
            }
            all.extend(found.iter().map(|record| record.delivery().encode()));
            number = at.next();
        }
    }
    all
}

fn take(node: &mut Node<impl Journal, Keypair>, all: &[Vec<u8>]) {
    for bytes in all {
        let verdict = node.receive(bytes).unwrap();
        assert!(
            matches!(verdict, Verdict::Accepted | Verdict::Duplicate),
            "{verdict:?}"
        );
    }
}

/// The node in the middle is of the third build. It takes what the fourth
/// wrote and serves it to one that has nothing else, over a restart and over a
/// major that it does not read.
#[test]
fn a_node_serves_on_rows_of_a_type_that_its_build_does_not_know() {
    const PACKAGE: &str = "fixture-notes";
    let source = folder("served");
    let mut four = Running::start(Build::Four);
    four.open(&source);
    for text in ["one", "two"] {
        four.set("Extra", &json!({ "id": "a", "text": text }))
            .unwrap();
    }
    four.close();

    let relay = folder("relay");
    std::fs::create_dir_all(&relay).unwrap();
    let open = || {
        let journal = RedbJournal::open(relay.join("journal.redb"), Options::default()).unwrap();
        let key = Identity::first(Keypair::from_seed(&[7; 32]));
        let reads = Reads::opaque().reading(PACKAGE, 3);
        Node::open(key, journal, reads, common::fixed_env()).unwrap()
    };
    let subject = Subject::Entity("a".into());
    for major in [3, 4] {
        let sent = {
            let reads = Reads::opaque().reading(PACKAGE, major);
            let (mut node, root) = common::node_of(&source, reads);
            if major == 4 {
                common::raise(&mut node, root, PACKAGE, major);
            }
            all_of(node.journal())
        };
        // A node takes nothing of a root that it was not told to copy.
        let (_, root) = common::node_of(&source, Reads::opaque());
        let mut node = open();
        node.want(root, []).unwrap();
        take(&mut node, &sent);
        drop(node);
        let served = all_of(open().journal());
        for bytes in &sent {
            assert!(served.contains(bytes), "at major {major}");
        }

        let key = Identity::first(Keypair::from_seed(&[8; 32]));
        let reads = Reads::opaque().reading(PACKAGE, major);
        let journal = MemoryJournal::new();
        let mut third = Node::open(key, journal, reads, common::fixed_env()).unwrap();
        third.want(root, []).unwrap();
        take(&mut third, &served);
        assert_eq!(all_of(third.journal()), served);
        let ty = TypeName::new(PACKAGE, "Extra", major);
        let shown = third.shown(root, &ty, &subject, "text");
        let value = b"\"two\"".to_vec();
        // The raise here rewrote nothing, so the row is of major 3 after it.
        let expected = match major {
            3 => Shown::Value(value),
            _ => Shown::Older { value, major: 3 },
        };
        assert_eq!(shown.value, expected);
    }
    for folder in [source, relay] {
        std::fs::remove_dir_all(&folder).unwrap();
    }
}

/// Another node can write what this one never would.
#[test]
fn a_row_that_arrives_at_an_older_major_or_under_an_older_name_is_taken_in() {
    let folder = folder("late");
    let mut one = Running::start(Build::One);
    one.open(&folder);
    one.set("Ranked", &json!({ "id": "a", "rank": 7, "note": "n" }))
        .unwrap();
    one.close();
    {
        // Raised by hand, so the row stays as the first major has it.
        let reads = Reads::opaque().reading("fixture-notes", 3);
        let (mut node, root) = common::node_of(&folder, reads);
        common::raise(&mut node, root, "fixture-notes", 3);
    }
    let mut three = Running::start(Build::Three);
    let ranked = json!({ "a": { "id": "a", "rank": { "value": 7, "unit": "Steps" } } });
    let found = three.open(&folder);
    assert_eq!(found["rows"], json!({ "Ranked": ranked }));
    let tag = |label: &str| json!({ "id": "a", "label": label, "weight": 0 });
    three.set("Tag", &tag("new")).unwrap();
    three.close();

    let old = TypeName::new("fixture-notes", "Tag", 3);
    for (id, label) in [("a", "\"old\""), ("b", "\"new\"")] {
        let quoted = format!("\"{id}\"");
        common::write_row(&folder, &old, id, &[("id", &quoted), ("label", label)]);
    }
    for _ in 0..2 {
        let found = three.open(&folder);
        // Of two rows that differ, the one under the type's name now stands.
        let other = json!({ "id": "b", "label": "new", "weight": 0 });
        let tags = json!({ "a": tag("new"), "b": other });
        assert_eq!(found["rows"], json!({ "Ranked": &ranked, "Tag": &tags }));
        assert_eq!(
            found["unregistered"],
            json!({ "fixture-notes/Tag@3": 1 }),
            "the other one stays in the journal"
        );
        let then = json!({ "do": "replay", "type": "Tag", "until": "2999-01-01T00:00:00Z" });
        // It finds the names in another order each time.
        for _ in 0..32 {
            let replayed = three.ask(&then).unwrap();
            assert_eq!(replayed, tags, "a replay takes the same one");
        }
        three.close();
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A row can arrive under the old name after the new one was deleted.
#[test]
fn a_row_that_was_deleted_under_its_new_name_does_not_come_back() {
    let folder = folder("deleted");
    let mut one = Running::start(Build::One);
    one.open(&folder);
    one.set("Tag", &json!({ "id": "a", "label": "l" })).unwrap();
    one.set("Draft", &json!({ "id": "a", "body": "b" }))
        .unwrap();
    one.close();
    let mut three = Running::start(Build::Three);
    three.open(&folder);
    for ty in ["Tag", "Page"] {
        three.del(ty, "a").unwrap();
    }
    three.close();

    for (ty, field) in [("Tag", "label"), ("Draft", "body")] {
        let old = TypeName::new("fixture-notes", ty, 3);
        for (id, quoted) in [("a", "\"a\""), ("b", "\"b\"")] {
            common::write_over_row(&folder, &old, id, &[("id", quoted), (field, "\"late\"")]);
        }
    }
    let rows = json!({
        "Tag": { "b": { "id": "b", "label": "late", "weight": 0 } },
        "Page": { "b": { "id": "b", "body": "late", "pinned": false } },
    });
    for _ in 0..2 {
        let found = three.open(&folder);
        assert_eq!(found["rows"], rows, "only what nobody deleted");
        assert_eq!(found["unregistered"], json!({}));
        assert_eq!(found["health"], "None");
        three.close();
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Nothing holds the package, and still somebody has to know.
/// `Page` was another type's name once, and its row was deleted then. That
/// says nothing of the `Draft` that is a `Page` now.
#[test]
fn a_row_deleted_before_its_type_took_the_name_is_no_deletion_of_it() {
    let folder = folder("deleted-before");
    let mut one = Running::start(Build::One);
    one.open(&folder);
    one.set("Draft", &json!({ "id": "a", "body": "b" }))
        .unwrap();
    one.close();
    let old = TypeName::new("fixture-notes", "Page", 1);
    common::write_row(&folder, &old, "a", &[("id", "\"a\"")]);
    {
        let (mut node, root) =
            common::node_of(&folder, Reads::opaque().reading("fixture-notes", 1));
        let draft = myko_node::Draft {
            ty: old,
            subject: myko_entry::Subject::Entity("a".into()),
            edit: myko_entry::Edit::Remove(myko_entry::Seen::default()),
            authority: myko_entry::Authority::Relaxed,
        };
        node.write_seen(root, draft).unwrap();
    }
    let mut three = Running::start(Build::Three);
    let found = three.open(&folder);
    assert_eq!(
        found["rows"]["Page"],
        json!({ "a": { "id": "a", "body": "b", "pinned": false } })
    );
    three.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_row_that_does_not_decode_is_counted_in_the_health() {
    let folder = folder("undecodable");
    let mut three = Running::start(Build::Three);
    three.open(&folder);
    three.close();
    let ty = TypeName::new("fixture-unread", "Loose", 2);
    for id in ["a", "b"] {
        let quoted = format!("\"{id}\"");
        common::write_row(&folder, &ty, id, &[("id", &quoted), ("size", "5")]);
    }
    let found = three.open(&folder);
    assert_eq!(found["held"], json!({}));
    assert_eq!(found["undecodable"], json!({ "fixture-unread/Loose@2": 2 }));
    let health = found["health"].as_str().unwrap();
    assert!(
        health.contains("2 of fixture-unread/Loose@2") && health.contains("expected a string"),
        "{health}"
    );
    three.close();

    // One that this build holds besides is there too.
    let mut one = Running::start(Build::One);
    let mark = TypeName::new("fixture-tags", "Mark", 1);
    common::write_row(&folder, &mark, "a", &[("id", "\"a\""), ("at", "5")]);
    let found = one.open(&folder);
    let health = found["health"].as_str().unwrap();
    assert!(health.contains("holds rows back"), "{health}");
    one.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The history has rows under an earlier name, of an older major and of a type
/// that is gone. Whoever reads it while the store closes gets all of it or
/// hears that the store is closed.
#[test]
fn older_rows_are_read_whole_or_not_at_all_while_a_store_closes() {
    let folder = folder("close-while-read");
    let mut two = Running::start(Build::Two);
    two.open(&folder);
    for number in 0..60 {
        let id = format!("r{number}");
        for (ty, row) in [
            ("Draft", json!({ "id": id, "body": "b", "pinned": null })),
            ("Ranked", json!({ "id": id, "rank": "7", "note": "n" })),
            ("Dropped", json!({ "id": id, "text": "x" })),
        ] {
            two.edit(&format!("{ty}-{number}"), ty, &row, false)
                .unwrap();
        }
    }
    two.ask(&json!({ "do": "flush" })).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let until = chrono::Utc::now().to_rfc3339();
    std::thread::sleep(std::time::Duration::from_millis(20));
    two.close();

    let mut cut = 0;
    for round in 0..number("MYKO_NODE_STORE_CLOSE_READ_ROUNDS", 40) {
        let mut three = Running::start(Build::Three);
        three.open(&folder);
        let micros = round * 37_000 % 400_000;
        let asks = json!({ "do": "close while read", "until": until, "micros": micros });
        let found = three.ask(&asks).unwrap();
        let whole = &found["whole"];
        let rows: Value = serde_json::from_str(whole["replay"].as_str().unwrap()).unwrap();
        for ty in ["Page", "Ranked"] {
            assert_eq!(rows[ty].as_object().unwrap().len(), 60, "{ty}");
        }
        for kind in ["replay", "offered", "feed"] {
            let error = found[kind]["error"].as_str().unwrap();
            assert!(error.contains("is closed"), "{kind}: {error}");
        }
        for kind in ["replay", "offered"] {
            for said in found[kind]["said"].as_array().unwrap() {
                assert_eq!(said, &whole[kind], "{kind}");
            }
        }
        let fed = found["feed"]["said"].as_array().unwrap();
        let all = whole["feed"].as_array().unwrap();
        assert_eq!(Some(&fed[..]), all.get(..fed.len()));
        cut += usize::from(found["replay"]["said"] == json!([]));
    }
    println!("the close cut the first replay short in {cut} rounds");
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_undo_reaches_over_a_new_major_and_not_over_a_rename() {
    let folder = folder("undo");
    let mut one = Running::start(Build::One);
    one.open(&folder);
    let ranked = |rank: i64| json!({ "id": "a", "rank": rank, "note": "n" });
    for (tx, ty, row) in [
        ("made", "Ranked", ranked(7)),
        ("moved", "Ranked", ranked(9)),
        ("draft", "Draft", json!({ "id": "a", "body": "b" })),
        ("tag", "Tag", json!({ "id": "a", "label": "l" })),
        ("mark", "Mark", json!({ "id": "a", "at": 9 })),
    ] {
        assert_eq!(one.edit(tx, ty, &row, false), Ok(json!(1)));
    }
    let all = json!(["mark", "tag", "draft", "moved", "made"]);
    assert_eq!(one.ask(&json!({ "do": "offered" })), Ok(all));
    one.close();
    let before = chrono::Utc::now().to_rfc3339();
    std::thread::sleep(std::time::Duration::from_millis(20));

    let mut three = Running::start(Build::Three);
    three.open(&folder);
    // What was made under another name is not offered, and whoever asks for it
    // is told.
    let offered = three.ask(&json!({ "do": "offered" }));
    assert_eq!(offered, Ok(json!(["moved", "made"])));
    for (tx, name) in [
        ("draft", "fixture-notes/Draft is fixture-notes/Page now"),
        ("tag", "fixture-notes/Tag is fixture-tags/Tag now"),
        ("mark", "fixture-first/Mark is fixture-tags/Mark now"),
    ] {
        let why = three.undo(tx, &format!("u-{tx}")).unwrap_err();
        assert!(why.contains(name), "{why}");
    }
    // The field that is gone since is not in the row.
    three.undo("moved", "u1").unwrap();
    let was = json!({ "id": "a", "rank": { "value": 7, "unit": "Steps" } });
    let history = three.ask(&json!({ "do": "history", "type": "Ranked", "id": "a" }));
    assert_eq!(history.unwrap()[0], was);
    // What came after the rename goes back to the row that was taken in.
    for (tx, ty, row, was) in [
        (
            "tag2",
            "Tag",
            json!({ "id": "a", "label": "new", "weight": 4 }),
            json!({ "a": { "id": "a", "label": "l", "weight": 0 } }),
        ),
        (
            "page2",
            "Page",
            json!({ "id": "a", "body": "new", "pinned": true }),
            json!({ "a": { "id": "a", "body": "b", "pinned": false } }),
        ),
    ] {
        three.edit(tx, ty, &row, false).unwrap();
        three.undo(tx, &format!("u-{tx}")).unwrap();
        let now = chrono::Utc::now() + chrono::Duration::seconds(1);
        let now = now.to_rfc3339();
        let rows = three.ask(&json!({ "do": "replay", "type": ty, "until": now }));
        assert_eq!(rows, Ok(was), "{ty}");
    }
    // The rows of a time before the rename are there under the name now.
    for (ty, was) in [
        (
            "Page",
            json!({ "a": { "id": "a", "body": "b", "pinned": false } }),
        ),
        (
            "Tag",
            json!({ "a": { "id": "a", "label": "l", "weight": 0 } }),
        ),
        ("Mark", json!({ "a": { "id": "a", "at": "9" } })),
        (
            "Ranked",
            json!({ "a": { "id": "a", "rank": { "value": 9, "unit": "Steps" } } }),
        ),
    ] {
        let rows = three.ask(&json!({ "do": "replay", "type": ty, "until": before }));
        assert_eq!(rows, Ok(was), "{ty}");
    }
    three.close();

    let found = three.open(&folder);
    assert_eq!(
        found["rows"],
        json!({
            "Ranked": { "a": was },
            "Page": { "a": { "id": "a", "body": "b", "pinned": false } },
            "Tag": { "a": { "id": "a", "label": "l", "weight": 0 } },
            "Mark": { "a": { "id": "a", "at": "9" } },
        })
    );
    three.undo("made", "u2").unwrap();
    three.close();
    let found = three.open(&folder);
    assert_eq!(found["rows"]["Ranked"], Value::Null);
    three.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// `Ranked` b holds a value that no reader takes, so its crate is held, and
/// `Draft` a is not loaded as the `Page` it is.
#[test]
fn a_row_under_an_old_name_that_is_not_loaded_still_has_its_children() {
    let folder = folder("held-old-name");
    let mut mixed = Running::start(Build::Mixed);
    let mut one = Running::start(Build::One);
    one.open(&folder);
    one.set("Draft", &json!({ "id": "a", "body": "b" }))
        .unwrap();
    one.set("Tag", &json!({ "id": "a", "label": "l" })).unwrap();
    one.close();
    let ranked = TypeName::new("fixture-notes", "Ranked", 1);
    let fields = [("id", "\"b\""), ("rank", "\"no number\"")];
    common::write_row(&folder, &ranked, "b", &fields);

    let found = mixed.open(&folder);
    // What takes rows of a crate waits for it.
    assert_eq!(
        found["held"],
        json!({
            "fixture-notes/Draft@1": 1,
            "fixture-notes/Ranked@1": 1,
            "fixture-notes/Tag@1": 1,
        })
    );
    let why = mixed
        .set("Badge", &json!({ "id": "b", "label": "l" }))
        .unwrap_err();
    assert!(
        why.contains("takes the rows of fixture-notes/Tag, and that package is held"),
        "{why}"
    );
    let slips = json!({ "a": { "id": "a", "pageId": "a" } });
    mixed.set("Slip", &slips["a"]).unwrap();
    mixed
        .set("Slip", &json!({ "id": "b", "pageId": "none" }))
        .unwrap();
    mixed.close();

    // The one without a parent goes, and the other has one.
    let found = mixed.open(&folder);
    assert_eq!(found["rows"]["Slip"], slips);
    mixed.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The build links `Mark` and what says it was `Mark`.
#[test]
fn a_type_is_not_taken_from_a_crate_that_still_defines_it() {
    let folder = folder("twice");
    let mut mixed = Running::start(Build::Mixed);
    let mut one = Running::start(Build::One);
    one.open(&folder);
    one.set("Mark", &json!({ "id": "a", "at": 9 })).unwrap();
    one.close();
    let found = mixed.open(&folder);
    let health = found["health"].as_str().unwrap();
    assert!(
        health
            .contains("fixture-stamps takes the rows of fixture-first/Mark, and this build links"),
        "{health}"
    );
    assert_eq!(found["rows"]["Stamp"], Value::Null);
    assert_eq!(found["held"], json!({ "fixture-first/Mark@1": 1 }));
    mixed.close();
    // Nothing was moved.
    assert_eq!(
        one.open(&folder)["rows"]["Mark"]["a"],
        json!({ "id": "a", "at": 9 })
    );
    one.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The crate the row is under is not linked, and the one that takes it is held.
#[test]
fn a_row_that_cannot_be_moved_is_held_and_told() {
    let folder = folder("stuck");
    let mut one = Running::start(Build::One);
    one.open(&folder);
    one.close();
    let old = TypeName::new("fixture-first", "Mark", 1);
    let fields = [("id", "\"a\""), ("at", "\"no number\"")];
    common::write_row(&folder, &old, "a", &fields);

    let mut three = Running::start(Build::Three);
    let found = three.open(&folder);
    assert_eq!(found["rows"], json!({}));
    assert_eq!(found["held"], json!({ "fixture-first/Mark@1": 1 }));
    assert_eq!(found["unregistered"], json!({}));
    let health = found["health"].as_str().unwrap();
    assert!(health.contains("1 of fixture-first/Mark@1"), "{health}");
    let why = three
        .set("Mark", &json!({ "id": "a", "at": "9" }))
        .unwrap_err();
    assert!(why.contains("cannot take the row a"), "{why}");
    three.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_old_export_goes_through_the_same_readers() {
    let entity = |ty: &str, data: Value| json!({ "entityType": ty, "data": data });
    let export = |written_at: Value| {
        json!({ "do": "read", "export": {
            "version": 1, "rootType": "Plain", "rootId": "a", "exportedAt": "",
            "writtenAt": written_at,
            "entities": [
                entity("Ranked", json!({ "id": "a", "rank": 7, "note": "n" })),
                entity("Draft", json!({ "id": "a", "body": "b" })),
                entity("Tag", json!({ "id": "a", "label": "l" })),
                entity("Loose", json!({ "id": "a", "size": 3 })),
                entity("Elsewhere", json!({ "id": "a" })),
            ],
        }})
    };
    let now = json!([
        entity(
            "Ranked",
            json!({ "id": "a", "rank": { "value": 7, "unit": "Steps" } })
        ),
        entity("Page", json!({ "id": "a", "body": "b" })),
        entity("Tag", json!({ "id": "a", "label": "l" })),
        entity("Loose", json!({ "id": "a", "size": "3" })),
        entity("Elsewhere", json!({ "id": "a" })),
    ]);
    let notes = json!({ "package": "fixture-notes", "major": 1 });
    let said = json!({
        "Ranked": notes, "Draft": notes, "Tag": notes,
        "Loose": { "package": "fixture-unread", "major": 1 },
    });
    let mut three = Running::start(Build::Three);
    assert_eq!(three.ask(&export(said)), Ok(now.clone()));
    // One that does not say is of the first shapes that were recorded.
    assert_eq!(three.ask(&export(json!({}))), Ok(now));
    let newer = json!({ "Ranked": { "package": "fixture-notes", "major": 4 } });
    let why = three.ask(&export(newer)).unwrap_err();
    assert!(why.contains("reads up to 3"), "{why}");
    let why = Running::start(Build::Two)
        .ask(&export(json!({})))
        .unwrap_err();
    assert!(why.contains("of Loose@1"), "{why}");
}

/// Splitmix64.
struct Dice(u64);

impl Dice {
    const fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (mixed ^ (mixed >> 31)) % limit
    }
}

/// What a row says, whatever the shape it is in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Said {
    number: i64,
    /// The second value of a type, which some shapes do not have.
    more: Option<i64>,
    /// Whether its shape had no field for that. The row reads as one that has
    /// the default there, and is not the same.
    is_short: bool,
}

/// A type and the id of a row.
type Key = (&'static str, String);

/// The transaction of a change, and the row from before it.
type Change = Option<(String, Option<Said>)>;

/// The rows of one type as the store has them: under which name, and at which
/// major of its package.
#[derive(Debug, Default, Clone)]
struct Model {
    levels: BTreeMap<&'static str, u32>,
    /// Whether a build opened it that has other names.
    is_split: bool,
    rows: BTreeMap<(&'static str, String), Said>,
    /// The changes of each row since it has the name it has, the newest last.
    /// One in a transaction has the row from before it.
    changes: BTreeMap<Key, Vec<Change>>,
    /// The rows that were deleted under a name that their type took later.
    deleted: BTreeSet<(&'static str, String)>,
    /// Rows that arrived under an old name, by that and the name now, and that
    /// are in the journal still.
    late: BTreeMap<(&'static str, &'static str, String), Said>,
    /// The types under whose name one arrived.
    by_hand: BTreeSet<String>,
}

/// The rows are under the new name. The line names the old one for as long as
/// one of them is there.
#[test]
fn rows_without_a_note_whose_type_got_another_name_are_told_of() {
    let folder = folder("renamed-without-notes");
    let mut two = Running::start(Build::Two);
    two.open(&folder);
    two.set("Draft", &json!({ "id": "a", "body": "b" }))
        .unwrap();
    two.set("Tag", &json!({ "id": "a", "label": "l" })).unwrap();
    two.close();
    common::without_notes(&folder);
    for _ in 0..3 {
        let mut three = Running::start(Build::Three);
        let found = three.open(&folder);
        assert_eq!(found["rows"]["Page"]["a"]["body"], "b");
        assert_eq!(found["health"], "None");
        assert_eq!(
            without_form(&found),
            ["fixture-notes/Draft", "fixture-notes/Tag"]
        );
        three.close();
    }
    let mut three = Running::start(Build::Three);
    three.open(&folder);
    three.del("Tag", "a").unwrap();
    three
        .set("Tag", &json!({ "id": "b", "label": "l" }))
        .unwrap();
    three.close();
    assert_eq!(without_form(&three.open(&folder)), ["fixture-notes/Draft"]);
    three.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// This node wrote the row of another one under the new name of its type. It
/// is still that of the other, until it is removed.
#[test]
fn a_row_of_another_node_whose_type_got_another_name_is_told_until_it_is_gone() {
    let folder = folder("renamed-of-others");
    let mut two = Running::start(Build::Two);
    two.open(&folder);
    two.set("Tag", &json!({ "id": "a", "label": "l" })).unwrap();
    two.close();
    let ty = TypeName::new("fixture-notes", "Tag", 2);
    common::others_write(&folder, &ty, &[("x", &[("label", "\"l\"")])]);
    let mut three = Running::start(Build::Three);
    for _ in 0..3 {
        let found = three.open(&folder);
        assert_eq!(found["rows"]["Tag"]["x"]["label"], "l");
        assert_eq!(without_form(&found), ["fixture-notes/Tag"]);
        three.close();
    }
    three.open(&folder);
    three.del("Tag", "x").unwrap();
    three.close();
    let found = three.open(&folder);
    assert_eq!(found["rows"]["Tag"].as_object().unwrap().len(), 1);
    assert_eq!(found["not_known"], Value::Null, "{found}");
    three.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A server knows the type of a kept row by its name now, and a write under
/// that name would go over the row.
#[test]
fn a_kept_row_whose_type_got_another_name_takes_no_write() {
    let folder = folder("renamed-kept");
    let mut two = Running::start(Build::Two);
    two.open(&folder);
    two.close();
    let ty = TypeName::new("fixture-notes", "Draft", 2);
    let fields = [("body", "\"b\""), ("color", "\"red\"")];
    common::others_write(&folder, &ty, &[("x", &fields)]);
    let mut three = Running::start(Build::Three);
    for _ in 0..2 {
        let found = three.open(&folder);
        assert_eq!(found["rows"]["Page"]["x"], Value::Null);
        let health = found["health"].as_str().unwrap();
        assert!(health.contains("1 of fixture-notes/Draft ("), "{health}");
        let row = json!({ "id": "x", "body": "mine" });
        let why = three.set("Page", &row).unwrap_err();
        assert!(why.contains("does not read exactly"), "{why}");
        let other = json!({ "id": "y", "body": "mine" });
        three.set("Page", &other).unwrap();
        three.close();
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Rows of two older majors came from other nodes, and an operator saw what is
/// said of those of the first.
#[test]
fn rows_of_another_older_major_are_told_of_after_the_first_were_seen() {
    let folder = folder("seen-other-major");
    let mut one = Running::start(Build::One);
    one.open(&folder);
    one.close();
    let theirs = |major: u32, id: &str| {
        let ty = TypeName::new("fixture-notes", "Plain", major);
        let place = "{\"x\":1,\"y\":null}";
        common::others_write(
            &folder,
            &ty,
            &[(id, &[("title", "\"t\""), ("place", place)])],
        );
    };
    theirs(1, "x");
    let mut two = Running::start(Build::Two);
    assert_eq!(without_form(&two.open(&folder)), ["fixture-notes/Plain"]);
    let see = json!({ "do": "see", "type": "fixture-notes/Plain" });
    two.ask(&see).unwrap();
    two.close();
    assert_eq!(two.open(&folder)["not_known"], Value::Null);
    two.close();
    theirs(2, "y");
    // They are of the major that this build writes.
    assert_eq!(two.open(&folder)["not_known"], Value::Null);
    two.close();
    let mut three = Running::start(Build::Three);
    let found = three.open(&folder);
    assert_eq!(found["rows"]["Plain"].as_object().unwrap().len(), 2);
    assert_eq!(without_form(&found), ["fixture-notes/Plain"]);
    three.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The types of whose rows the health says that nothing says their form.
fn without_form(found: &Value) -> Vec<&str> {
    let Some(told) = found["not_known"].as_str() else {
        return Vec::new();
    };
    let (_, types) = told.split_once("wrote them: ").unwrap();
    types.split_once(". They").unwrap().0.split(", ").collect()
}

/// `said` of the row `ty` as the third build has it.
fn of_three(ty: &str, said: &mut Said) {
    match ty {
        "Draft" | "Tag" | "Page" => said.more = Some(said.more.unwrap_or_default()),
        "Ranked" => said.more = None,
        _ => {}
    }
}

/// Every type of the four builds.
const TYPES: [&str; 10] = [
    "Plain", "Ranked", "Dropped", "Draft", "Page", "Tag", "Loose", "Early", "Mark", "Extra",
];

/// The package of a type, and its major in `build`.
fn home(build: Build, ty: &str) -> Option<(&'static str, u32)> {
    let notes = match build {
        Build::One => 1,
        Build::Two => 2,
        Build::Three | Build::Four | Build::Mixed => 3,
        Build::Base | Build::Trial | Build::Last | Build::Next => return None,
    };
    match ty {
        "Loose" => Some(("fixture-unread", notes.min(2))),
        "Early" => (notes > 1).then_some(("fixture-early", u32::from(notes == 3))),
        "Page" => (notes == 3).then_some(("fixture-notes", 3)),
        "Mark" if notes < 3 => Some(("fixture-first", 1)),
        "Tag" | "Mark" if notes == 3 => Some(("fixture-tags", 1)),
        "Draft" | "Dropped" if notes == 3 => None,
        "Extra" if build != Build::Four => None,
        _ => Some(("fixture-notes", notes)),
    }
}

impl Model {
    /// The packages `build` holds.
    fn held(&self, build: Build) -> BTreeSet<&'static str> {
        let mut held = BTreeSet::new();
        for ty in TYPES {
            if let Some((package, major)) = home(build, ty)
                && (self.levels.get(package).is_some_and(|level| *level > major)
                    || (build, package) == (Build::Two, "fixture-unread"))
            {
                held.insert(package);
            }
        }
        held
    }

    /// What an open by `build` makes of the store.
    fn open(&mut self, build: Build) {
        let held = self.held(build);
        for ty in TYPES {
            let Some((package, major)) = home(build, ty).filter(|(home, _)| !held.contains(home))
            else {
                continue;
            };
            self.levels.insert(package, major);
        }
        if build >= Build::Three && !self.is_split {
            // No change from before a rename is offered.
            self.is_split = true;
            self.deleted.clear();
            self.changes
                .retain(|(ty, _), _| !["Draft", "Tag", "Mark"].contains(ty));
            for ((ty, _), all) in &mut self.changes {
                for (_, before) in all.iter_mut().flatten() {
                    for said in before.iter_mut() {
                        of_three(ty, said);
                    }
                }
            }
        }
        if build >= Build::Three {
            self.levels.insert("fixture-first", 2);
            self.rows = std::mem::take(&mut self.rows)
                .into_iter()
                .map(|((ty, id), mut said)| {
                    of_three(ty, &mut said);
                    let ty = if ty == "Draft" { "Page" } else { ty };
                    ((ty, id), said)
                })
                .collect();
            for ((_, now, id), said) in std::mem::take(&mut self.late) {
                let key = (now, id.clone());
                match self.rows.get(&key) {
                    Some(there) if *there != said => {
                        let old = if now == "Page" { "Draft" } else { now };
                        self.late.insert((old, now, id), said);
                    }
                    None if !self.deleted.contains(&key) => {
                        self.changes.entry(key.clone()).or_default().push(None);
                        self.rows.insert(key, said);
                    }
                    _ => {}
                }
            }
        }
    }

    /// The package that the rows of `ty` are under.
    fn stored(&self, ty: &str) -> &'static str {
        match ty {
            "Loose" => "fixture-unread",
            "Early" => "fixture-early",
            "Mark" if !self.levels.contains_key("fixture-tags") => "fixture-first",
            "Mark" => "fixture-tags",
            "Tag" if self.levels.contains_key("fixture-tags") => "fixture-tags",
            _ => "fixture-notes",
        }
    }

    /// Checks what `build` found.
    fn check(&self, build: Build, found: &Value) {
        let held = self.held(build);
        let mut rows: BTreeMap<&str, BTreeMap<&str, Value>> = BTreeMap::new();
        let mut kept: BTreeMap<String, u64> = BTreeMap::new();
        let mut unregistered: BTreeMap<String, u64> = BTreeMap::new();
        for ((ty, id), said) in &self.rows {
            let package = self.stored(ty);
            let name = format!("{package}/{ty}@{}", self.levels[package]);
            if held.contains(package) {
                *kept.entry(name).or_default() += 1;
            } else if home(build, ty).is_some_and(|(home, _)| home == package) {
                rows.entry(ty)
                    .or_default()
                    .insert(id, row(build, ty, id, said));
            } else {
                *unregistered.entry(name).or_default() += 1;
            }
        }
        for (old, ..) in self.late.keys() {
            let name = format!("fixture-notes/{old}@{}", self.levels["fixture-notes"]);
            let counts = if held.contains("fixture-notes") {
                &mut kept
            } else {
                &mut unregistered
            };
            *counts.entry(name).or_default() += 1;
        }
        assert_eq!(found["rows"], json!(rows));
        assert_eq!(found["held"], json!(kept));
        assert_eq!(found["unregistered"], json!(unregistered));
        assert_eq!(found["undecodable"], json!({}));
        let health = found["health"].as_str().unwrap();
        let extra = unregistered.iter().find(|(ty, _)| ty.contains("/Extra@"));
        let is_well = held.is_empty() && extra.is_none();
        assert_eq!(health == "None", is_well, "{health}");
        // Only what a build without a file wrote, and what came in by hand.
        for ty in without_form(found) {
            assert!(
                ty == "fixture-early/Early" || self.by_hand.contains(ty),
                "{found}"
            );
        }
        if let Some((ty, count)) = extra {
            assert!(health.contains("a newer build wrote"), "{health}");
            assert!(health.contains(&format!("{count} of {ty}")), "{health}");
        }
        for (ty, count) in kept {
            assert!(health.contains(&format!("{count} of {ty}")), "{health}");
        }
    }
}

/// A row as `build` writes and reads it.
fn row(build: Build, ty: &str, id: &str, said: &Said) -> Value {
    let Said { number, more, .. } = said;
    match (ty, build) {
        ("Plain", _) => {
            json!({ "id": id, "title": number.to_string(), "place": { "x": number, "y": more } })
        }
        ("Ranked", Build::One) => {
            json!({ "id": id, "rank": number, "note": format!("{more:?}") })
        }
        ("Ranked", Build::Two) => {
            json!({ "id": id, "rank": number.to_string(), "note": format!("{more:?}") })
        }
        ("Ranked", _) => {
            json!({ "id": id, "rank": { "value": number, "unit": "Steps" } })
        }
        ("Dropped" | "Extra", _) => json!({ "id": id, "text": number.to_string() }),
        ("Draft", Build::One) => json!({ "id": id, "body": number.to_string() }),
        ("Draft", _) => {
            json!({ "id": id, "body": number.to_string(), "pinned": more.map(|more| more == 1) })
        }
        ("Page", _) => {
            json!({ "id": id, "body": number.to_string(), "pinned": *more == Some(1) })
        }
        ("Tag", Build::One | Build::Two) => json!({ "id": id, "label": number.to_string() }),
        ("Tag", _) => {
            json!({ "id": id, "label": number.to_string(), "weight": more.unwrap_or_default() })
        }
        ("Mark", Build::One | Build::Two) => json!({ "id": id, "at": number }),
        ("Mark", _) => json!({ "id": id, "at": number.to_string() }),
        ("Early", _) => json!({ "id": id, "count": number }),
        ("Loose", Build::One) => json!({ "id": id, "size": number }),
        ("Loose", _) => json!({ "id": id, "size": number.to_string() }),
        _ => panic!("{ty} in {build:?}"),
    }
}

/// What of a new value `ty` can hold in `build`.
fn kept(build: Build, ty: &str, number: i64, more: Option<i64>) -> Said {
    let more = match (ty, build) {
        ("Plain", _) | ("Ranked", Build::One | Build::Two) | ("Draft", Build::Two) => more,
        ("Tag" | "Page", Build::Three | Build::Four) => Some(more.unwrap_or_default()),
        _ => None,
    };
    let is_short = matches!(
        (ty, build),
        ("Draft", Build::One) | ("Tag", Build::One | Build::Two)
    );
    Said {
        number,
        more,
        is_short,
    }
}

fn history(seed: u64, running: &mut [Running; 4], tally: &mut BTreeMap<&'static str, u64>) {
    let mut dice = Dice(seed);
    let folder = folder("random");
    let mut model = Model::default();
    let opens = 2 + dice.below(5);
    let mut step = 0;
    for _ in 0..opens {
        let at = usize::try_from(dice.below(4)).unwrap();
        let build = BUILDS[at];
        if dice.below(12) == 0 {
            // Killed somewhere in its start. The same build then goes on.
            let mut killed = Running::start(build);
            killed.send(&json!({ "do": "open", "folder": folder }));
            std::thread::sleep(std::time::Duration::from_micros(dice.below(30_000)));
            killed.kill();
            *tally.entry("starts killed").or_default() += 1;
        }
        let before = model.levels.clone();
        model.open(build);
        let found = running[at].open(&folder);
        model.check(build, &found);
        *tally.entry("opens").or_default() += 1;
        if before
            .iter()
            .any(|(package, level)| model.levels[package] > *level)
        {
            *tally.entry("raises").or_default() += 1;
        }
        let held = model.held(build);
        if !held.is_empty() {
            *tally.entry("opens that held").or_default() += 1;
        }
        for _ in 0..dice.below(8) {
            let ty = TYPES[usize::try_from(dice.below(10)).unwrap()];
            if dice.below(3) == 0 {
                step += 1;
                if let Some(key) = changed(build, &model, &held, &mut dice) {
                    let by = format!("undo-{step}");
                    undo(&mut running[at], build, &mut model, &key, &by, tally);
                }
                continue;
            }
            let Some((package, major)) = home(build, ty) else {
                continue;
            };
            let id = format!("r{}", dice.below(4));
            let key = (ty, id.clone());
            let more = match dice.below(3) {
                0 => None,
                more => Some(i64::try_from(more).unwrap() - 1),
            };
            let said = kept(build, ty, i64::try_from(dice.below(1000)).unwrap(), more);
            let is_del = dice.below(4) == 0;
            step += 1;
            // It says at which major the row was.
            let tx = format!("{major}-{step}");
            let is_edit = dice.below(2) == 0;
            let answer = match (is_edit, is_del) {
                (true, _) => running[at].edit(&tx, ty, &row(build, ty, &id, &said), is_del),
                (false, true) => running[at].del(ty, &id),
                (false, false) => running[at].set(ty, &row(build, ty, &id, &said)),
            };
            if held.contains(package) {
                let why = answer.unwrap_err();
                assert!(why.contains(package), "{why}");
                *tally.entry("writes refused").or_default() += 1;
                continue;
            }
            answer.unwrap();
            *tally.entry("writes").or_default() += 1;
            let before = if is_del {
                model.rows.remove(&key)
            } else {
                model.rows.insert(key.clone(), said.clone())
            };
            if before == (!is_del).then_some(said) {
                continue;
            }
            if is_del {
                model.deleted.insert(key.clone());
            }
            let change = is_edit.then_some((tx, before));
            model.changes.entry(key).or_default().push(change);
        }
        if dice.below(6) == 0 {
            // What was stored is there after a kill.
            running[at].ask(&json!({ "do": "flush" })).unwrap();
            std::mem::replace(&mut running[at], Running::start(build)).kill();
            *tally.entry("killed after a flush").or_default() += 1;
        } else {
            running[at].close();
        }
        if model.is_split && dice.below(3) == 0 {
            late(&folder, &mut model, &mut dice);
            *tally.entry("late rows").or_default() += 1;
        }
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A row that has changes and that `build` does not hold.
fn changed(
    build: Build,
    model: &Model,
    held: &BTreeSet<&'static str>,
    dice: &mut Dice,
) -> Option<Key> {
    let mut rows: Vec<_> = model.changes.keys().cloned().collect();
    rows.retain(|(ty, _)| home(build, ty).is_some_and(|(package, _)| !held.contains(package)));
    if rows.is_empty() {
        return None;
    }
    let below = u64::try_from(rows.len()).unwrap();
    Some(rows.swap_remove(usize::try_from(dice.below(below)).unwrap()))
}

/// Undoes the newest change of a row, when it is one of a transaction.
fn undo(
    running: &mut Running,
    build: Build,
    model: &mut Model,
    key: &Key,
    by: &str,
    tally: &mut BTreeMap<&'static str, u64>,
) {
    let Some(changes) = model.changes.get_mut(key) else {
        return;
    };
    match changes.last() {
        Some(Some((tx, before))) => {
            running.undo(tx, by).unwrap();
            if let Some(before) = before {
                model.rows.insert(key.clone(), before.clone());
            } else {
                model.rows.remove(key);
                model.deleted.insert(key.clone());
            }
            let (_, major) = home(build, key.0).unwrap();
            if !tx.starts_with(&format!("{major}-")) {
                *tally.entry("undone over a raise").or_default() += 1;
            }
            changes.pop();
            *tally.entry("undone").or_default() += 1;
        }
        Some(None) => {
            // Somebody wrote after it.
            let Some((tx, _)) = changes.iter().flatten().next_back() else {
                return;
            };
            running.undo(tx, by).unwrap_err();
            *tally.entry("undos refused").or_default() += 1;
        }
        None => {}
    }
}

/// Writes a row as an older build on another node does, which knows only the
/// old name of its type.
fn late(folder: &Path, model: &mut Model, dice: &mut Dice) {
    let (old, now, field) =
        [("Draft", "Page", "body"), ("Tag", "Tag", "label")][usize::from(dice.below(2) == 0)];
    let id = format!("r{}", dice.below(4));
    let number = i64::try_from(dice.below(3)).unwrap();
    let ty = TypeName::new("fixture-notes", old, model.levels["fixture-notes"]);
    let (quoted, text) = (format!("\"{id}\""), format!("\"{number}\""));
    common::write_over_row(folder, &ty, &id, &[("id", &quoted), (field, &text)]);
    let more = Some(0);
    let said = Said {
        number,
        more,
        is_short: true,
    };
    model.late.insert((old, now, id), said);
    model.by_hand.insert(format!("fixture-notes/{old}"));
}

#[test]
fn no_row_is_lost_or_misread_in_any_order_of_builds() {
    let histories = number(HISTORIES_ENV, 60);
    let first = number(SEED_ENV, 0);
    let mut running = BUILDS.map(Running::start);
    let mut tally = BTreeMap::new();
    for seed in first..first + histories {
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            history(seed, &mut running, &mut tally);
        }));
        assert!(
            done.is_ok(),
            "{SEED_ENV}={seed} {HISTORIES_ENV}=1 runs it again"
        );
    }
    println!("{histories} histories: {tally:?}");
}
