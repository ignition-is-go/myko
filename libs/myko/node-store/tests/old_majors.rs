//! A store that builds with other majors of its type crates open in turn.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod builds;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use builds::{BUILDS, Build, Running};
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
        for package in ["notes", "unread", "tags"] {
            let folder = build.folder().join(package);
            if !folder.exists() {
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
        })
    );
    assert_eq!(found["held"], json!({ "fixture-unread/Loose@1": 1 }));
    let health = found["health"].as_str().unwrap();
    assert!(health.contains("1 of fixture-unread/Loose@1"), "{health}");
    let why = two
        .set("Loose", &json!({ "id": "a", "size": "4" }))
        .unwrap_err();
    assert!(why.contains("Loose changed from major 1 to 2"), "{why}");
    two.close();

    // An older build holds what a newer one raised, and loses nothing of it.
    let found = one.open(&folder);
    assert_eq!(
        found["rows"],
        json!({ "Loose": { "a": { "id": "a", "size": 3 } } })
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
        assert_eq!(found["health"], "None");
        running.close();
    }
    std::fs::remove_dir_all(&folder).unwrap();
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
}

/// The rows of one type as the store has them: under which name, and at which
/// major of its package.
#[derive(Debug, Default, Clone)]
struct Model {
    levels: BTreeMap<&'static str, u32>,
    rows: BTreeMap<(&'static str, String), Said>,
}

const NOTES: [&str; 5] = ["Plain", "Ranked", "Dropped", "Draft", "Tag"];

/// The package of a type, and its major in `build`.
fn home(build: Build, ty: &str) -> Option<(&'static str, u32)> {
    let notes = match build {
        Build::One => 1,
        Build::Two => 2,
        Build::Three | Build::Four => 3,
    };
    match ty {
        "Loose" => Some(("fixture-unread", notes.min(2))),
        "Page" => (notes == 3).then_some(("fixture-notes", 3)),
        "Tag" if notes == 3 => Some(("fixture-tags", 1)),
        "Draft" | "Dropped" if notes == 3 => None,
        _ => Some(("fixture-notes", notes)),
    }
}

impl Model {
    /// The packages `build` holds.
    fn held(&self, build: Build) -> BTreeSet<&'static str> {
        let mut held = BTreeSet::new();
        for ty in NOTES.into_iter().chain(["Page", "Loose"]) {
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
        for ty in NOTES.into_iter().chain(["Page", "Loose"]) {
            let Some((package, major)) = home(build, ty).filter(|(home, _)| !held.contains(home))
            else {
                continue;
            };
            self.levels.insert(package, major);
        }
        if build >= Build::Three {
            self.rows = std::mem::take(&mut self.rows)
                .into_iter()
                .map(|((ty, id), mut said)| {
                    let ty = match ty {
                        "Draft" => {
                            said.more = Some(said.more.unwrap_or_default());
                            "Page"
                        }
                        "Tag" => {
                            said.more = Some(said.more.unwrap_or_default());
                            "Tag"
                        }
                        "Ranked" => {
                            said.more = None;
                            "Ranked"
                        }
                        ty => ty,
                    };
                    ((ty, id), said)
                })
                .collect();
        }
    }

    /// The package that the rows of `ty` are under.
    fn stored(&self, ty: &str) -> &'static str {
        match ty {
            "Loose" => "fixture-unread",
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
        assert_eq!(found["rows"], json!(rows));
        assert_eq!(found["held"], json!(kept));
        assert_eq!(found["unregistered"], json!(unregistered));
        assert_eq!(found["undecodable"], json!({}));
        let health = found["health"].as_str().unwrap();
        assert_eq!(health == "None", held.is_empty(), "{health}");
        for (ty, count) in kept {
            assert!(health.contains(&format!("{count} of {ty}")), "{health}");
        }
    }
}

/// A row as `build` writes and reads it.
fn row(build: Build, ty: &str, id: &str, said: &Said) -> Value {
    let Said { number, more } = said;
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
        ("Dropped", _) => json!({ "id": id, "text": number.to_string() }),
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
    Said { number, more }
}

fn history(seed: u64, running: &mut [Running; 4], tally: &mut BTreeMap<&'static str, u64>) {
    let mut dice = Dice(seed);
    let folder = folder("random");
    let mut model = Model::default();
    let opens = 2 + dice.below(5);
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
            let types = [
                "Plain", "Ranked", "Dropped", "Draft", "Page", "Tag", "Loose",
            ];
            let ty = types[usize::try_from(dice.below(7)).unwrap()];
            let Some((package, _)) = home(build, ty) else {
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
            let answer = if is_del {
                running[at].del(ty, &id)
            } else {
                running[at].set(ty, &row(build, ty, &id, &said))
            };
            if held.contains(package) {
                let why = answer.unwrap_err();
                assert!(why.contains(package), "{why}");
                *tally.entry("writes refused").or_default() += 1;
                continue;
            }
            answer.unwrap();
            *tally.entry("writes").or_default() += 1;
            if is_del {
                model.rows.remove(&key);
            } else {
                model.rows.insert(key, said);
            }
        }
        running[at].close();
    }
    std::fs::remove_dir_all(&folder).unwrap();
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
