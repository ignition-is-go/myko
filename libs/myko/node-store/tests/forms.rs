//! Builds that give one major of their types different forms open one store in
//! turn. `builds/forms.rs` has the types.
#![allow(
    clippy::unwrap_used,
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

use builds::{Build, FORMS, Running};
use serde_json::{Value, json};

const HISTORIES_ENV: &str = "MYKO_NODE_STORE_FORM_HISTORIES";
const SEED_ENV: &str = "MYKO_NODE_STORE_FORM_SEED";

fn folder(name: &str) -> PathBuf {
    let root =
        std::env::var_os("MYKO_NODE_STORE_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let folder = root.join(format!("myko-forms-{name}-{}", std::process::id()));
    if folder.exists() {
        std::fs::remove_dir_all(&folder).unwrap();
    }
    folder
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |text| text.parse().unwrap())
}

/// Opens the store with `build`, writes `rows`, and closes it.
fn write(build: Build, folder: &Path, rows: &[(&str, Value)]) -> Value {
    let mut running = Running::start(build);
    let found = running.open(folder);
    for (ty, row) in rows {
        running.set(ty, row).unwrap();
    }
    running.close();
    found
}

fn health(found: &Value) -> &str {
    found["health"].as_str().unwrap()
}

/// The types with rows whose form nothing says, as the health has them.
fn not_known(found: &Value) -> Vec<&str> {
    let Some(told) = found["not_known"].as_str() else {
        return Vec::new();
    };
    assert_eq!(told.matches("nothing says in which form").count(), 1);
    let (_, types) = told.split_once("wrote them: ").unwrap();
    types.split_once(". They").unwrap().0.split(", ").collect()
}

/// A workflow builds its binary first and closes the file after. Its store
/// holds nothing, and says nothing, at any start.
#[test]
fn a_release_built_before_its_file_is_closed_works_like_any_other() {
    let folder = folder("before-the-seal");
    let rows = [
        ("Same", json!({ "id": "a", "note": "n" })),
        ("Typed", json!({ "id": "a", "size": 7 })),
        ("Grown", json!({ "id": "a", "name": "g" })),
        ("Timed", json!({ "id": "a", "wait": 2 })),
        ("First", json!({ "id": "a", "text": "f" })),
    ];
    write(Build::Base, &folder, &rows);
    let typed = json!({ "id": "b", "size": 0.5 });
    for opens in 0..2 {
        let found = write(Build::Last, &folder, &[("Typed", typed.clone())]);
        assert_eq!(health(&found), "None");
        assert_eq!(found["held"], json!({}));
        assert_eq!(
            found["rows"]["Typed"]["a"],
            json!({ "id": "a", "size": 7.0 })
        );
        assert_eq!(
            found["rows"]["Timed"]["a"],
            json!({ "id": "a", "wait": 2_000_000 })
        );
        let count = found["rows"]["Typed"].as_object().unwrap().len();
        assert_eq!(count, 1 + opens);
    }
    let found = write(Build::Next, &folder, &[]);
    assert_eq!(health(&found), "None");
    assert_eq!(found["rows"]["Typed"]["b"], typed);
    let grown = json!({ "id": "a", "name": "g", "other": null, "third": null });
    assert_eq!(found["rows"]["Grown"]["a"], grown);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A build that nobody released changes types. Then a release has the same
/// major with other forms, and the first one comes back.
#[test]
fn rows_of_another_form_are_kept_and_named_and_the_others_go_on() {
    let folder = folder("back-and-forth");
    write(
        Build::Base,
        &folder,
        &[("Typed", json!({ "id": "old", "size": 7 }))],
    );
    let extra = json!({ "id": "a", "name": "g", "extra": "more" });
    let plain = json!({ "id": "b", "name": "g", "extra": null });
    let trial = [
        ("Same", json!({ "id": "a", "note": "n" })),
        ("Typed", json!({ "id": "a", "size": "9" })),
        ("Grown", extra.clone()),
        ("Grown", plain.clone()),
        ("Timed", json!({ "id": "a", "wait": 5 })),
    ];
    write(Build::Trial, &folder, &trial);

    let mut last = Running::start(Build::Last);
    let found = last.open(&folder);
    assert_eq!(
        found["rows"],
        json!({
            "Same": { "a": { "id": "a", "note": "n" } },
            "Grown": { "b": { "id": "b", "name": "g", "other": null } },
        })
    );
    assert_eq!(
        found["held"],
        json!({ "fixture-forms/Typed@2": 2, "fixture-forms/Grown@2": 1, "fixture-forms/Timed@2": 1 })
    );
    let told = health(&found);
    for part in [
        "2 of fixture-forms/Typed",
        "stored with `size: string`, read with `size: f64`",
        "1 of fixture-forms/Grown",
        "stored with `extra: string?`, read with `other: string?`",
        "1 of fixture-forms/Timed",
        "milliseconds",
        "microseconds",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    assert!(!told.contains("fixture-forms/Same"), "{told}");
    // A kept row takes no write. A new one of its type does.
    let double = json!({ "id": "a", "size": 1.5 });
    let why = last.set("Typed", &double).unwrap_err();
    assert!(why.contains("does not read exactly"), "{why}");
    assert!(last.del("Timed", "a").is_err());
    last.set("Typed", &json!({ "id": "c", "size": 1.5 }))
        .unwrap();
    last.close();

    // Each build has its own rows, and those of neither are lost.
    let found = write(Build::Trial, &folder, &[]);
    assert_eq!(
        found["rows"]["Typed"],
        json!({ "a": { "id": "a", "size": "9" }, "old": { "id": "old", "size": "7" } })
    );
    assert_eq!(found["rows"]["Grown"], json!({ "a": extra, "b": plain }));
    assert_eq!(
        found["rows"]["Timed"],
        json!({ "a": { "id": "a", "wait": 5 } })
    );
    assert_eq!(found["held"], json!({ "fixture-forms/Typed@2": 1 }));

    // The major after both leaves the rows of the first where they are.
    let found = write(Build::Next, &folder, &[]);
    assert_eq!(
        found["rows"]["Typed"],
        json!({ "c": { "id": "c", "size": 1.5 } })
    );
    assert!(found["rows"]["Grown"]["a"].is_null() && found["rows"]["Grown"]["b"].is_object());
    assert!(
        health(&found).contains("2 of fixture-forms/Typed"),
        "{found}"
    );
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A build reads what another one stored, and its server writes the rows back
/// as it has them, as any change of another field does.
#[test]
fn a_row_that_is_served_and_written_back_is_as_it_was() {
    let folder = folder("written-back");
    let rows = [
        ("Measured", json!({ "id": "long", "size": 0.1 })),
        ("Measured", json!({ "id": "short", "size": 0.5 })),
        (
            "Planned",
            json!({ "id": "any", "plan": { "steps": ["zoom", "cut", "fade"] } }),
        ),
        (
            "Planned",
            json!({ "id": "sorted", "plan": { "steps": ["cut", "fade", "zoom"] } }),
        ),
        // A null that is taken away is read as 5.
        ("Filled", json!({ "id": "null", "size": null })),
    ];
    write(Build::Trial, &folder, &rows);
    let mut last = Running::start(Build::Last);
    let found = last.open(&folder);
    for (ty, all) in found["rows"].as_object().unwrap() {
        for row in all.as_object().unwrap().values() {
            last.set(ty, row).unwrap();
        }
    }
    last.close();
    let served = |ty: &str| -> Vec<String> {
        let rows = found["rows"][ty].as_object();
        rows.into_iter()
            .flatten()
            .map(|(id, _)| id.clone())
            .collect()
    };
    let back = write(Build::Trial, &folder, &[]);
    for (ty, row) in &rows {
        assert_eq!(back["rows"][ty][row["id"].as_str().unwrap()], *row, "{ty}");
    }
    assert_eq!(health(&back), "None");
    assert_eq!(served("Measured"), ["short"]);
    assert_eq!(served("Planned"), ["sorted"]);
    assert_eq!(served("Filled"), Vec::<String>::new());
    let told = health(&found);
    for part in [
        "1 of fixture-forms/Measured",
        "1 of fixture-forms/Planned",
        "1 of fixture-forms/Filled",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A default of 5 is gone and milliseconds are microseconds now. Nothing in
/// such a store says so, and that is said once for each type with such rows.
#[test]
fn a_store_from_before_the_notes_says_that_a_change_of_meaning_cannot_be_told() {
    let folder = folder("before-the-notes");
    let rows = [
        ("Filled", json!({ "id": "a" })),
        ("Filled", json!({ "id": "b" })),
        ("Timed", json!({ "id": "a", "wait": 5_000 })),
    ];
    let found = write(Build::Trial, &folder, &rows);
    assert_eq!(health(&found), "None", "a new store");
    let found = write(Build::Trial, &folder, &[]);
    assert_eq!(health(&found), "None", "every row has a note");
    common::without_notes(&folder);
    let before = folder.with_extension("before");
    std::fs::create_dir(&before).unwrap();
    for file in ["journal.redb", "node.key"] {
        std::fs::copy(folder.join(file), before.join(file)).unwrap();
    }

    let same = ("Same", json!({ "id": "a", "note": "n" }));
    for rows in [&[same][..], &[], &[]] {
        let found = write(Build::Last, &folder, rows);
        assert_eq!(found["rows"]["Timed"]["a"]["wait"], 5_000);
        // Nothing is wrong, as far as anybody can tell.
        assert_eq!(health(&found), "None");
        assert_eq!(
            not_known(&found),
            ["fixture-forms/Filled", "fixture-forms/Timed"]
        );
        let told = found["not_known"].as_str().unwrap();
        assert_eq!(told.matches("only a copy from before the raise").count(), 1);
    }

    // A raise writes the values again, and their form is known no more than it
    // was. The type that is gone has no rows here.
    let late = ("Timed", json!({ "id": "late", "wait": 1 }));
    for rows in [&[late][..], &[]] {
        let found = write(Build::Next, &folder, rows);
        assert_eq!(not_known(&found), ["fixture-forms/Timed"]);
    }
    // The last row from before is gone, and the one that is left has a note.
    let mut next = Running::start(Build::Next);
    assert_eq!(not_known(&next.open(&folder)), ["fixture-forms/Timed"]);
    next.del("Timed", "a").unwrap();
    next.close();
    let found = write(Build::Next, &folder, &[]);
    assert_eq!(found["rows"]["Timed"].as_object().unwrap().len(), 1);
    assert_eq!(found["not_known"], Value::Null, "{found}");
    // The remedy: the build from before does not have the rows after a raise,
    // and has them on a copy from before it.
    let found = write(Build::Trial, &folder, &[]);
    assert_eq!(found["rows"], json!({}));
    let found = write(Build::Trial, &before, &[]);
    assert_eq!(found["rows"]["Filled"]["a"]["size"], 5);
    std::fs::remove_dir_all(&before).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Builds that write nothing leave notes that count from one entry. The last
/// of them is that of the rows which come after it.
#[test]
fn a_form_in_which_nothing_was_written_says_nothing_of_the_rows_after_it() {
    let folder = folder("nothing-written");
    for build in [Build::Trial, Build::Last, Build::Trial] {
        write(build, &folder, &[]);
    }
    let row = json!({ "id": "a", "wait": 5 });
    write(Build::Last, &folder, &[("Timed", row.clone())]);
    let found = write(Build::Last, &folder, &[]);
    assert_eq!(health(&found), "None");
    assert_eq!(found["rows"]["Timed"], json!({ "a": row }));
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The rows went to a name that the release does not have.
#[test]
fn rows_under_a_name_that_only_a_test_build_has_are_told() {
    let folder = folder("renamed");
    let text = json!({ "id": "a", "text": "f" });
    write(Build::Base, &folder, &[("First", text.clone())]);
    write(Build::Trial, &folder, &[]);
    let found = write(Build::Last, &folder, &[]);
    assert!(found["rows"]["First"].is_null());
    assert!(
        health(&found).contains("1 of fixture-forms/Second@2"),
        "{found}"
    );
    let found = write(Build::Trial, &folder, &[]);
    assert_eq!(found["rows"]["Second"], json!({ "a": text }));
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn an_undo_and_the_history_stop_at_a_change_of_another_form() {
    let folder = folder("undo");
    write(Build::Base, &folder, &[]);
    let mut trial = Running::start(Build::Trial);
    trial.open(&folder);
    let grown =
        |id: &str, name: &str, extra: Value| json!({ "id": id, "name": name, "extra": extra });
    trial
        .edit("same-1", "Same", &json!({ "id": "a", "note": "1" }), false)
        .unwrap();
    trial
        .edit("same-2", "Same", &json!({ "id": "a", "note": "2" }), false)
        .unwrap();
    trial
        .edit("lost-1", "Grown", &grown("a", "1", json!("more")), false)
        .unwrap();
    trial
        .edit("lost-2", "Grown", &grown("a", "2", Value::Null), false)
        .unwrap();
    trial
        .edit("read-1", "Grown", &grown("b", "1", Value::Null), false)
        .unwrap();
    trial
        .edit("read-2", "Grown", &grown("b", "2", Value::Null), false)
        .unwrap();
    trial.ask(&json!({ "do": "flush" })).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let then = json!({ "do": "replay", "type": "Grown", "until": "2999-01-01T00:00:00Z" });
    trial.close();

    let mut last = Running::start(Build::Last);
    let found = last.open(&folder);
    // Its last change left the row as this build reads it.
    assert_eq!(
        found["rows"]["Grown"].as_object().unwrap().len(),
        2,
        "{found}"
    );
    assert_eq!(health(&found), "None");
    let offered = last.ask(&json!({ "do": "offered" })).unwrap();
    assert_eq!(offered, json!(["read-2", "read-1", "same-2", "same-1"]));
    for tx in ["lost-1", "lost-2"] {
        let why = last.undo(tx, "no").unwrap_err();
        assert!(why.contains("had another form"), "{why}");
    }
    last.undo("read-2", "undo-1").unwrap();
    last.undo("same-2", "undo-2").unwrap();
    assert!(
        last.ask(&json!({ "do": "history", "type": "Grown", "id": "a" }))
            .is_err()
    );
    assert_eq!(last.ask(&then).unwrap().as_object().unwrap().len(), 2);
    last.close();
    let found = last.open(&folder);
    assert_eq!(found["rows"]["Same"]["a"]["note"], "1");
    assert_eq!(found["rows"]["Grown"]["b"]["name"], "1");
    last.close();

    // The build whose form it is undoes them all.
    let found = trial.open(&folder);
    assert_eq!(health(&found), "None");
    trial.undo("lost-2", "undo-3").unwrap();
    trial.close();
    let found = trial.open(&folder);
    assert_eq!(found["rows"]["Grown"]["a"], grown("a", "1", json!("more")));
    trial.close();
    // Now the row is one that the other build does not read.
    let found = last.open(&folder);
    assert!(
        health(&found).contains("1 of fixture-forms/Grown"),
        "{found}"
    );
    assert_eq!(last.ask(&then).unwrap().as_object().unwrap().len(), 1);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A row that a build does not read exactly is kept, and not served. It is there
/// all the same, so an undo neither makes the row that was there before it nor
/// removes it.
#[test]
fn an_undo_writes_over_no_kept_row() {
    let folder = folder("undo-kept");
    write(Build::Base, &folder, &[]);
    let row = |name: &str| json!({ "id": "a", "name": name });
    let mut last = Running::start(Build::Last);
    last.open(&folder);
    last.edit("made", "Grown", &row("1"), false).unwrap();
    last.edit("gone", "Grown", &row("1"), true).unwrap();
    last.close();

    let theirs = json!({ "id": "a", "name": "2", "extra": "more" });
    let mut trial = Running::start(Build::Trial);
    trial.open(&folder);
    trial.set("Grown", &theirs).unwrap();
    trial.close();

    let found = last.open(&folder);
    assert!(
        health(&found).contains("1 of fixture-forms/Grown"),
        "{found}"
    );
    for tx in ["gone", "made"] {
        let why = last.undo(tx, &format!("undo-{tx}")).unwrap_err();
        assert!(why.contains("had another form"), "{why}");
    }
    last.close();
    let found = trial.open(&folder);
    assert_eq!(found["rows"]["Grown"], json!({ "a": theirs }));
    trial.close();
    std::fs::remove_dir_all(&folder).unwrap();
}

/// A form of a major.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    One,
    Trial,
    Last,
    Next,
}

const fn form_of(build: Build) -> (Form, u32) {
    match build {
        Build::Trial => (Form::Trial, 2),
        Build::Last => (Form::Last, 2),
        Build::Next => (Form::Next, 3),
        _ => (Form::One, 1),
    }
}

/// What a row says, whatever its form: a number, and a word that only the
/// forms after the first have.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Said {
    form: Form,
    number: i64,
    /// In milliseconds or in any other unit, as the form has it.
    more: Option<String>,
}

const TYPES: [&str; 4] = ["Same", "Typed", "Grown", "Timed"];

/// `said` as `to` has it. `None` when it does not read it exactly.
fn read(ty: &str, said: &Said, to: Form) -> Option<Said> {
    let mut read = said.clone();
    read.form = to;
    if said.form == to || ty == "Same" {
        return Some(read);
    }
    if ty == "Timed" && said.form == Form::One {
        read.number *= if to == Form::Trial { 1_000 } else { 1_000_000 };
    }
    let is_trial = |form| form == Form::Trial;
    if said.form == Form::One || is_trial(said.form) == is_trial(to) {
        return Some(read);
    }
    (ty == "Grown" && said.more.is_none()).then_some(read)
}

fn row(ty: &str, id: &str, said: &Said) -> Value {
    let number = said.number;
    match (ty, said.form) {
        ("Same", _) => json!({ "id": id, "note": number.to_string() }),
        ("Typed", Form::One) => json!({ "id": id, "size": number }),
        ("Typed", Form::Trial) => json!({ "id": id, "size": number.to_string() }),
        ("Typed", _) => json!({ "id": id, "size": f64::from(i32::try_from(number).unwrap()) }),
        ("Grown", Form::One) => json!({ "id": id, "name": number.to_string() }),
        ("Grown", Form::Trial) => {
            json!({ "id": id, "name": number.to_string(), "extra": said.more })
        }
        ("Grown", Form::Last) => {
            json!({ "id": id, "name": number.to_string(), "other": said.more })
        }
        ("Grown", Form::Next) => {
            json!({ "id": id, "name": number.to_string(), "other": said.more, "third": null })
        }
        _ => json!({ "id": id, "wait": number }),
    }
}

type Key = (&'static str, String);

/// The last change of a row that a user made, as an undo needs it.
#[derive(Debug, Clone)]
struct Edit {
    tx: String,
    before: Option<Said>,
    after: Option<Said>,
}

#[derive(Debug, Default)]
struct Model {
    level: u32,
    rows: BTreeMap<Key, Said>,
    edits: BTreeMap<Key, Edit>,
}

impl Model {
    /// The rows that `build` keeps back.
    fn kept(&self, build: Build) -> BTreeSet<Key> {
        let (form, _) = form_of(build);
        let rows = self.rows.iter();
        rows.filter(|((ty, _), said)| read(ty, said, form).is_none())
            .map(|(key, _)| key.clone())
            .collect()
    }

    fn open(&mut self, build: Build) {
        let (form, major) = form_of(build);
        if major <= self.level {
            return;
        }
        self.level = major;
        for ((ty, _), said) in &mut self.rows {
            if let Some(read) = read(ty, said, form) {
                *said = read;
            }
        }
    }

    fn check(&self, build: Build, found: &Value) {
        let (form, major) = form_of(build);
        if major < self.level {
            assert_eq!(found["rows"], json!({}), "{build:?}");
            return;
        }
        let kept = self.kept(build);
        let mut rows: BTreeMap<&str, BTreeMap<&str, Value>> = BTreeMap::new();
        for ((ty, id), said) in &self.rows {
            if let Some(said) = read(ty, said, form) {
                rows.entry(ty).or_default().insert(id, row(ty, id, &said));
            }
        }
        assert_eq!(found["rows"], json!(rows), "{build:?} {self:#?}");
        let mut held: BTreeMap<String, u64> = BTreeMap::new();
        for (ty, _) in &kept {
            *held
                .entry(format!("fixture-forms/{ty}@{}", self.level))
                .or_default() += 1;
        }
        assert_eq!(found["held"], json!(held), "{build:?}");
        assert_eq!(found["not_known"], Value::Null, "{build:?}");
        if kept.is_empty() {
            assert_eq!(health(found), "None", "{build:?}");
        }
        for (ty, rows) in held {
            let (ty, _) = ty.split_once('@').unwrap();
            let told = format!("{rows} of {ty} (");
            assert!(health(found).contains(&told), "{told} {found}");
        }
    }
}

struct Dice(u64);

impl Dice {
    const fn below(&mut self, end: u64) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (mixed ^ (mixed >> 31)) % end
    }
}

type Tally = BTreeMap<&'static str, u64>;

/// Starts of `build` that a power cut ends. Only one can have raised the level
/// before the next, and nothing tells which, so the same build goes on, or one
/// that leaves nothing of what a stopped raise wrote.
fn kill_starts(build: Build, folder: &Path, dice: &mut Dice, tally: &mut Tally) {
    for _ in 0..dice.below(3) {
        let mut killed = Running::start(build);
        killed.send(&json!({ "do": "open", "folder": folder }));
        std::thread::sleep(std::time::Duration::from_micros(dice.below(40_000)));
        killed.kill();
        *tally.entry("starts killed").or_default() += 1;
    }
}

fn history(seed: u64, running: &mut [Running; 4], tally: &mut Tally) {
    let mut dice = Dice(seed);
    let folder = folder("random");
    let mut model = Model::default();
    let mut step = 0_i64;
    for _ in 0..3 + dice.below(5) {
        // The newest build ends most of what can happen, so it is rare.
        let mut at = [0, 0, 1, 1, 1, 2, 2, 2, 3][usize::try_from(dice.below(9)).unwrap()];
        // A store that only releases opened keeps nothing back, ever.
        let is_released = seed.is_multiple_of(4);
        if is_released && at == 1 {
            at = 2;
        }
        let build = FORMS[at];
        let (form, major) = form_of(build);
        kill_starts(build, &folder, &mut dice, tally);
        let found = running[at].open(&folder);
        model.open(build);
        model.check(build, &found);
        *tally.entry("opens").or_default() += 1;
        let kept = model.kept(build);
        assert!(!is_released || kept.is_empty(), "{kept:?}");
        let is_held = major < model.level;
        let rows = if is_held { 0 } else { kept.len() };
        *tally.entry("rows kept").or_default() += u64::try_from(rows).unwrap();
        for _ in 0..dice.below(12) {
            step += 1;
            let ty = TYPES[usize::try_from(dice.below(4)).unwrap()];
            let key: Key = (ty, format!("r{}", dice.below(4)));
            if dice.below(4) == 0 {
                undo(
                    &mut running[at],
                    (build, is_held),
                    &mut model,
                    &key,
                    step,
                    tally,
                );
                continue;
            }
            let has_more = ty == "Grown" && form != Form::One && dice.below(2) == 0;
            let said = Said {
                form,
                number: i64::try_from(dice.below(1000)).unwrap(),
                more: has_more.then(|| format!("m{step}")),
            };
            let is_del = dice.below(5) == 0;
            let is_edit = dice.below(2) == 0;
            let value = row(ty, &key.1, &said);
            let tx = format!("tx-{step}");
            let answer = match (is_edit, is_del) {
                (true, _) => running[at].edit(&tx, ty, &value, is_del),
                (false, true) => running[at].del(ty, &key.1),
                (false, false) => running[at].set(ty, &value),
            };
            if is_held || kept.contains(&key) {
                let why = answer.unwrap_err();
                assert!(is_held || why.contains("does not read exactly"), "{why}");
                *tally.entry("writes refused").or_default() += 1;
                continue;
            }
            answer.unwrap();
            *tally.entry("writes").or_default() += 1;
            let after = (!is_del).then_some(said);
            let before = match &after {
                Some(said) => model.rows.insert(key.clone(), said.clone()),
                None => model.rows.remove(&key),
            };
            model.edits.remove(&key);
            if is_edit && before.is_some() {
                model.edits.insert(key, Edit { tx, before, after });
            }
        }
        if dice.below(2) == 0 {
            running[at].ask(&json!({ "do": "flush" })).unwrap();
            std::mem::replace(&mut running[at], Running::start(build)).kill();
            *tally.entry("killed after a flush").or_default() += 1;
        } else {
            running[at].close();
        }
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Undoes the last change of a row, which works when the build reads what the
/// row was before it and after it.
fn undo(
    running: &mut Running,
    (build, is_held): (Build, bool),
    model: &mut Model,
    key: &Key,
    step: i64,
    tally: &mut Tally,
) {
    let Some(edit) = model.edits.get(key).cloned() else {
        return;
    };
    let (form, _) = form_of(build);
    let reads = |said: &Option<Said>| {
        said.as_ref()
            .is_none_or(|said| read(key.0, said, form).is_some())
    };
    let is_offered = !is_held && reads(&edit.before) && reads(&edit.after);
    let offered = running.ask(&json!({ "do": "offered" })).unwrap();
    let offered = offered.as_array().unwrap().contains(&json!(edit.tx));
    assert_eq!(offered, is_offered, "{build:?} {key:?} {edit:?}");
    let undone = running.undo(&edit.tx, &format!("undo-{step}"));
    assert_eq!(
        undone.is_ok(),
        is_offered,
        "{build:?} {key:?} {edit:?} {undone:?}"
    );
    if !is_offered {
        *tally.entry("undos refused").or_default() += 1;
        return;
    }
    *tally.entry("undos").or_default() += 1;
    model.edits.remove(key);
    match edit.before.and_then(|said| read(key.0, &said, form)) {
        Some(said) => drop(model.rows.insert(key.clone(), said)),
        None => drop(model.rows.remove(key)),
    }
}

/// A stopped raise of one form is followed by the raise of another. Nothing
/// that the first one wrote shows.
#[test]
fn a_raise_that_was_stopped_leaves_nothing_of_its_form() {
    let folder = folder("stopped-raise");
    let mut rows = Vec::new();
    for number in 0..40 {
        rows.push((
            "Timed",
            json!({ "id": format!("t{number}"), "wait": number }),
        ));
        rows.push((
            "Typed",
            json!({ "id": format!("t{number}"), "size": number }),
        ));
    }
    write(Build::Base, &folder, &rows);
    let mut stopped = 0;
    for step in 0..30 {
        let trial = folder.with_extension("trial");
        drop(std::fs::remove_dir_all(&trial));
        copy(&folder, &trial);
        let mut killed = Running::start(Build::Trial);
        killed.send(&json!({ "do": "open", "folder": trial }));
        std::thread::sleep(std::time::Duration::from_millis(step * 8));
        killed.kill();
        let mut last = Running::start(Build::Last);
        let found = last.open(&trial);
        last.close();
        // Either the first raise was decided, and then it stands whole.
        if found["held"] == json!({}) {
            stopped += 1;
            for number in 0..40 {
                let id = format!("t{number}");
                assert_eq!(found["rows"]["Timed"][&id]["wait"], number * 1_000_000);
                assert_eq!(found["rows"]["Typed"][&id]["size"], f64::from(number));
            }
            assert_eq!(health(&found), "None");
        } else {
            let all = json!({ "fixture-forms/Timed@2": 40, "fixture-forms/Typed@2": 40 });
            assert_eq!(found["held"], all);
        }
        std::fs::remove_dir_all(&trial).unwrap();
    }
    println!("{stopped} of 30 raises were stopped before they were decided");
    std::fs::remove_dir_all(&folder).unwrap();
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for file in std::fs::read_dir(from).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
    }
}

#[test]
fn no_row_is_lost_or_misread_whatever_form_a_build_has() {
    let histories = number(HISTORIES_ENV, 60);
    let first = number(SEED_ENV, 0);
    let mut running = FORMS.map(Running::start);
    let mut tally = Tally::new();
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

/// A reader of `Grown` that gives a number where the type has a text.
#[test]
fn a_reader_that_gives_a_value_which_the_type_does_not_take_fails_the_check() {
    let folder = folder("misfit");
    std::fs::create_dir_all(&folder).unwrap();
    let check = |build: Build, text: &str| {
        std::fs::write(folder.join("stored-types.txt"), text).unwrap();
        Running::start(build).ask(&json!({
            "do": "check", "package": "fixture-forms", "folder": folder,
        }))
    };
    for build in FORMS {
        let file = build.folder().join("forms/stored-types.txt");
        let text = std::fs::read_to_string(file).unwrap();
        assert_eq!(check(build, &text), Ok(Value::Null), "{build:?}");
        if build == Build::Last {
            let (new, old) = text.split_once("\nat 1\n").unwrap();
            let old = old.replacen("name: string", "name: i64", 1).replace(
                "41f7b777-669a-560c-bf9a-2c374160f4c6",
                "5b01c646-a928-5696-907a-ffe3fb368785",
            );
            let why = check(build, &format!("{new}\nat 1\n{old}")).unwrap_err();
            assert!(
                why.contains("Grown") && why.contains("invalid type"),
                "{why}"
            );
        }
    }
    std::fs::remove_dir_all(&folder).unwrap();
}
