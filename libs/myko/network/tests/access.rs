//! Two server processes, and access that changes while they run or while
//! one of them is away. See `common` for the settings.

#![allow(
    clippy::panic,
    reason = "a test fails by a panic that says what was wrong"
)]

mod common;

use common::*;
use serde_json::{Value, json};

#[test]
fn a_holder_that_was_away_learns_that_its_grant_is_gone() {
    let run = Run::new("away");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    let of_p1 = [
        ("ConnectProject", "p1"),
        ("ConnectNote", "n1"),
        ("ConnectNote", "n2"),
        ("ConnectNote", "n3"),
        ("ConnectFile", "f1"),
    ];

    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "a file of the project"),
    );
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second may write", |second| {
        if !knows(second, "p1") {
            return false;
        }
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("n2", "p1", "made at the second") });
        second.row("ConnectFile", "f1").is_some() && second.try_ask(&ask).get("error").is_none()
    });
    first.until("the first shows what the second made", |first| {
        first.row("ConnectNote", "n2").is_some()
    });
    assert_eq!(withdrawn(&mut second), Vec::<Value>::new());

    // The access goes while the holder does not run.
    second.kill();
    first.ask(&take(&run.second, "p1", None));
    first.set("ConnectNote", &note("n4", "p1", "made after the removal"));

    // The holder runs where the owner does not find it. It knows of no
    // removal, so it shows the rows and writes below the project.
    let away = run.second.elsewhere();
    let mut second = away.start(&[]);
    assert!(second.row("ConnectNote", "n1").is_some());
    second.set("ConnectNote", &note("n3", "p1", "made while away"));
    second.set("ConnectNote", &note("n2", "p1", "changed while away"));
    second.kill();

    // It comes back and learns of the removal. It shows none of the rows,
    // the ones that it wrote while away included.
    let mut second = run.second.start(&[&run.first]);
    second.until("the second shows nothing of the project", |second| {
        of_p1.iter().all(|(ty, id)| second.row(ty, id).is_none())
    });
    let why = refusal(&mut second, "ConnectNote", &note("n5", "p1", "too late"));
    assert!(
        why.contains("another principal owns") || why.contains("no such row"),
        "{why}"
    );
    // Its health names the root and what nobody took.
    let mut health = Vec::new();
    second.until("the health of the second names the removal", |second| {
        health = withdrawn(second);
        !health.is_empty()
    });
    assert_eq!(not_counted(&health), ["ConnectNote n2", "ConnectNote n3"]);
    assert!(log_names(&run.second, "n3"));

    // Nothing comes later, and nobody takes what it wrote while away. A
    // later root, which the second may read, shows that there was the time.
    first.set(
        "ConnectNote",
        &note("n1", "p1", "changed after the removal"),
    );
    first.set("ConnectProject", &project("p2", "a later one"));
    first.set("ConnectNote", &note("m1", "p2", "of the later one"));
    first.ask(&give(&run.second, "p2", true, None));
    second.until("the second writes below the later project", |second| {
        if !knows(second, "p2") {
            return false;
        }
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("m2", "p2", "made at the second") });
        second.row("ConnectNote", "m1").is_some() && second.try_ask(&ask).get("error").is_none()
    });
    first.until("the first shows what the second made later", |first| {
        first.row("ConnectNote", "m2").is_some()
    });
    assert_eq!(
        second.rows("ConnectNote"),
        vec![
            note("m1", "p2", "of the later one"),
            note("m2", "p2", "made at the second"),
        ]
    );
    assert_eq!(first.row("ConnectNote", "n3"), None);
    assert_eq!(
        first.row("ConnectNote", "n2"),
        Some(note("n2", "p1", "made at the second"))
    );

    // The removal is known after another start as well.
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    second.until("the second shows the later project again", |second| {
        second.row("ConnectNote", "m2").is_some()
    });
    assert!(of_p1.iter().all(|(ty, id)| second.row(ty, id).is_none()));
    // The health names what did not count at once: it is kept in the store,
    // and no word of the owner is needed for it.
    assert_eq!(
        not_counted(&withdrawn(&mut second)),
        ["ConnectNote n2", "ConnectNote n3"]
    );
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    drop((first, second));
    run.end();
}

#[test]
fn a_grant_for_one_type_goes_while_the_one_for_another_stays() {
    let run = Run::new("one-type");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "a file of the project"),
    );
    first.ask(&give(&run.second, "p1", false, Some("ConnectProject")));
    first.ask(&give(&run.second, "p1", true, Some("ConnectNote")));
    first.ask(&give(&run.second, "p1", true, Some("ConnectFile")));
    second.until("the second writes a note and a file", |second| {
        if !knows(second, "p1") {
            return false;
        }
        let note = json!({ "do": "set", "type": "ConnectNote", "row": note("n2", "p1", "made at the second") });
        let file = json!({ "do": "set", "type": "ConnectFile", "row": file("f2", Some("p1"), "made at the second") });
        second.row("ConnectNote", "n1").is_some()
            && second.row("ConnectFile", "f1").is_some()
            && second.try_ask(&note).get("error").is_none()
            && second.try_ask(&file).get("error").is_none()
    });
    first.until("the first shows both", |first| {
        first.row("ConnectNote", "n2").is_some() && first.row("ConnectFile", "f2").is_some()
    });

    // The grant for the notes goes. The holder shows no note and writes
    // none. The files are as before.
    first.ask(&take(&run.second, "p1", Some("ConnectNote")));
    second.until("the second shows no note", |second| {
        second.rows("ConnectNote").is_empty()
    });
    let why = refusal(&mut second, "ConnectNote", &note("n3", "p1", "too late"));
    assert!(
        why.contains("another principal owns") || why.contains("no such row"),
        "{why}"
    );
    assert_eq!(second.rows("ConnectFile").len(), 2);
    assert_eq!(withdrawn(&mut second), Vec::<Value>::new());

    // A file still goes both ways, and no change of a note reaches the holder.
    first.set(
        "ConnectNote",
        &note("n1", "p1", "changed after the removal"),
    );
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "changed after the removal"),
    );
    second.until("the second shows the changed file", |second| {
        second.row("ConnectFile", "f1") == Some(file("f1", Some("p1"), "changed after the removal"))
    });
    second.set(
        "ConnectFile",
        &file("f3", Some("p1"), "made after the removal"),
    );
    first.until("the first shows the later file of the second", |first| {
        first.row("ConnectFile", "f3").is_some()
    });
    assert_eq!(second.rows("ConnectNote"), Vec::<Value>::new());
    assert_eq!(first.rows("ConnectNote").len(), 2);
    assert_eq!(first.row("ConnectNote", "n3"), None);
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_stored(&run.second), Vec::<String>::new());
    assert_eq!(not_answered(&run.first), Vec::<String>::new());
    drop((first, second));
    run.end();
}

#[test]
fn a_read_grant_over_a_write_grant_takes_the_writing_away() {
    let run = Run::new("read-over-write");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    let may_write = |second: &mut Server, id: &str| {
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note(id, "p1", "made at the second") });
        second.try_ask(&ask).get("error").is_none()
    };

    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second may write", |second| {
        if !knows(second, "p1") {
            return false;
        }
        second.row("ConnectNote", "n1").is_some() && may_write(second, "n2")
    });
    first.until("the first shows what the second made", |first| {
        first.row("ConnectNote", "n2").is_some()
    });

    // A holder has one grant for a scope, and the later one counts. The
    // holder reads on and writes no more.
    // The command is answered when the holder has stopped, so its next
    // write is refused at once.
    first.ask(&give(&run.second, "p1", false, None));
    let why = refusal(&mut second, "ConnectNote", &note("n3", "p1", "too late"));
    assert!(why.contains("another principal owns"), "{why}");
    first.set("ConnectNote", &note("n1", "p1", "changed after the change"));
    second.until("the second still reads", |second| {
        second.row("ConnectNote", "n1") == Some(note("n1", "p1", "changed after the change"))
    });
    assert_eq!(second.row("ConnectNote", "n3"), None);
    assert_eq!(first.row("ConnectNote", "n3"), None);
    assert_eq!(second.rows("ConnectNote").len(), 2);

    // A write grant over the read grant gives the writing back.
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second may write again", |second| {
        if !knows(second, "p1") {
            return false;
        }
        may_write(second, "n4")
    });
    first.until("the first shows what the second made then", |first| {
        first.row("ConnectNote", "n4").is_some()
    });
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_stored(&run.second), Vec::<String>::new());
    assert_eq!(not_answered(&run.first), Vec::<String>::new());
    drop((first, second));
    run.end();
}

/// The holder hangs when its last grant goes. It is away once its connection
/// is lost, which the idle time of the network decides, and from then on it
/// is waited for as a holder that is away. It learns of the removal when it
/// goes on.
#[test]
fn a_holder_that_hangs_is_away_once_its_connection_is_lost() {
    let run = Run::new("hangs");
    let (mut first, mut second) = shared(&run);
    signal(&second, "-STOP");
    let since = std::time::Instant::now();
    first.ask(&take(&run.second, "p1", None));
    // Longer than a holder that is away is waited for: the connection was
    // there for a while yet.
    assert!(since.elapsed() > std::time::Duration::from_secs(4));
    assert_eq!(not_answered(&run.first).len(), 1);
    signal(&second, "-CONT");
    second.until("the second shows nothing of the project", |second| {
        !shows(second, "n1") && !shows(second, "n2")
    });
    let wrote = try_set(&mut second, "ConnectNote", &note("n9", "p1", "too late"));
    assert!(wrote.is_err(), "{wrote:?}");
    assert!(!shows(&mut first, "n9"));
    drop((first, second));
    run.end();
}

/// The holder is down when a grant goes, and has one on another root.
#[test]
fn a_holder_with_another_root_learns_of_a_removal_while_it_was_down() {
    let run = Run::new("other-root");
    let (mut first, mut second) = shared(&run);
    first.set("ConnectProject", &project("p2", "stays"));
    first.ask(&give(&run.second, "p2", false, None));
    second.until("the second shows the other project", |second| {
        second.row("ConnectProject", "p2").is_some()
    });
    second.kill();
    first.ask(&take(&run.second, "p1", None));
    let mut second = run.second.start(&[&run.first]);
    second.until("the second shows nothing of the first project", |second| {
        !shows(second, "n1") && second.row("ConnectProject", "p1").is_none()
    });
    assert!(second.row("ConnectProject", "p2").is_some());
    drop((first, second));
    run.end();
}

/// The ids of the notes that a server shows.
fn notes_of(server: &mut Server) -> Vec<String> {
    let rows = server.rows("ConnectNote");
    let ids = rows.iter().filter_map(|row| row.get("id"));
    ids.filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect()
}

/// Writes notes at the holder until one is refused, while the owner changes
/// its access. Gives the ids that were answered, and the one that was not.
fn write_until_refused(second: &mut Server, round: usize) -> (Vec<String>, Option<String>) {
    let mut written = Vec::new();
    for at in 0..400 {
        let id = format!("r{round}-{at}");
        if try_set(second, "ConnectNote", &note(&id, "p1", "x")).is_err() {
            return (written, Some(id));
        }
        written.push(id);
    }
    (written, None)
}

/// What the holder was answered for before its last grant went is with the
/// owner: the owner takes it before it states the removal.
#[test]
fn what_a_holder_was_answered_for_before_a_removal_is_with_the_owner() {
    let run = Run::new("answered");
    let (mut first, mut second) = shared(&run);
    let mut answered = Vec::new();
    for round in 0..15 {
        first.ask(&give(&run.second, "p1", true, None));
        second.until("the second may write", |second| {
            if !knows(second, "p1") {
                return false;
            }
            try_set(
                second,
                "ConnectNote",
                &note(&format!("s{round}"), "p1", "s"),
            )
            .is_ok()
        });
        first.send(&take(&run.second, "p1", None));
        let (mut written, _) = write_until_refused(&mut second, round);
        // The first write of the round was answered too. It came right after
        // the grant, when the word of the owner can be ahead of the grant.
        written.push(format!("s{round}"));
        let taken = first.next();
        assert!(taken.get("error").is_none(), "{taken}");
        // The removal is stated after the owner has what the holder wrote,
        // so each of these rows counts and is shown there.
        first.until(
            "the first shows what the second was answered for",
            |first| {
                let there = notes_of(first);
                written.iter().all(|id| there.contains(id))
            },
        );
        answered.extend(written);
    }
    assert!(!answered.is_empty());
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_answered(&run.first), Vec::<String>::new());
    drop((first, second));
    run.end();
}

/// The right to write goes and the right to read stays, while the holder
/// writes. What it was answered for is with the owner, and a row whose write
/// was refused is not shown.
#[test]
fn a_right_to_write_goes_while_the_holder_writes_and_reads_on() {
    let run = Run::new("write-goes");
    let (mut first, mut second) = shared(&run);
    for ty in ["ConnectProject", "ConnectFile", "ConnectNote"] {
        first.ask(&give(&run.second, "p1", false, Some(ty)));
    }
    let (mut answered, mut refused) = (Vec::new(), Vec::new());
    for round in 0..10 {
        first.ask(&give(&run.second, "p1", true, None));
        second.until("the second may write", |second| {
            if !knows(second, "p1") {
                return false;
            }
            try_set(
                second,
                "ConnectNote",
                &note(&format!("s{round}"), "p1", "s"),
            )
            .is_ok()
        });
        first.send(&take(&run.second, "p1", None));
        let (written, last) = write_until_refused(&mut second, round);
        let taken = first.next();
        assert!(taken.get("error").is_none(), "{taken}");
        answered.extend(written);
        refused.extend(last);
    }
    assert_eq!(refused.len(), 10);
    assert_eq!(not_answered(&run.first), Vec::<String>::new());
    first.set("ConnectNote", &note("n1", "p1", "the last of the first"));
    second.until("the second still reads", |second| {
        second.row("ConnectNote", "n1") == Some(note("n1", "p1", "the last of the first"))
    });
    let (at_first, at_second) = (notes_of(&mut first), notes_of(&mut second));
    let lost: Vec<_> = answered
        .iter()
        .filter(|id| !at_first.contains(id))
        .collect();
    assert!(lost.is_empty(), "{lost:?}");
    let ghosts: Vec<_> = refused.iter().filter(|id| at_second.contains(id)).collect();
    assert!(ghosts.is_empty(), "{ghosts:?}");
    assert_eq!(at_first, at_second);
    // Both show the same after a start as well.
    let shown = all_rows(&mut first);
    first.kill();
    second.kill();
    let mut first = run.first.start(&[]);
    let mut second = run.second.start(&[]);
    assert_eq!(all_rows(&mut first), shown);
    assert_eq!(all_rows(&mut second), shown);
    drop((first, second));
    run.end();
}

/// A grant on one type goes while the holder is down, and one on another
/// type stays.
#[test]
fn a_grant_for_one_type_goes_while_the_holder_is_down() {
    let run = Run::new("one-type-down");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "a note"));
    first.set("ConnectFile", &file("f1", Some("p1"), "a file"));
    first.ask(&give(&run.second, "p1", false, Some("ConnectProject")));
    first.ask(&give(&run.second, "p1", true, Some("ConnectNote")));
    first.ask(&give(&run.second, "p1", true, Some("ConnectFile")));
    second.until("the second shows both", |second| {
        shows(second, "n1") && second.row("ConnectFile", "f1").is_some()
    });
    second.kill();
    first.ask(&take(&run.second, "p1", Some("ConnectNote")));
    let mut second = run.second.start(&[&run.first]);
    second.until("the second shows no note", |second| !shows(second, "n1"));
    second.until("the second writes no note", |second| {
        try_set(second, "ConnectNote", &note("n9", "p1", "x")).is_err()
    });
    second.set("ConnectFile", &file("f2", Some("p1"), "x"));
    first.set("ConnectNote", &note("n1", "p1", "later"));
    first.set("ConnectFile", &file("f3", Some("p1"), "later"));
    second.until("the second shows the later file", |second| {
        second.row("ConnectFile", "f3").is_some()
    });
    first.until("the first shows the file of the second", |first| {
        first.row("ConnectFile", "f2").is_some()
    });
    assert!(!shows(&mut second, "n1"));
    assert!(!shows(&mut first, "n9"));
    drop((first, second));
    run.end();
}

/// A holder gives nobody access to the root of the owner, and takes none
/// away.
#[test]
fn a_holder_gives_no_access_to_the_root_of_the_owner() {
    let run = Run::new("holder-gives");
    let (mut first, mut second) = shared(&run);
    let third = Place::new(run.first.program.clone(), run.folder.join("third"));
    let gave = second.try_ask(&give(&third, "p1", true, None));
    assert!(gave.get("error").is_some(), "{gave}");
    let removed = second.try_ask(&take(&run.second, "p1", None));
    assert!(removed.get("error").is_some(), "{removed}");
    // Also the grant that stands is not its own to give.
    let same = second.try_ask(&give(&run.second, "p1", true, None));
    for told in [&gave, &removed, &same] {
        let why = told
            .get("error")
            .map(ToString::to_string)
            .unwrap_or_default();
        assert!(why.contains("another principal owns"), "{told}");
    }
    second.set("ConnectNote", &note("n7", "p1", "still"));
    first.until("the first shows what the second wrote then", |first| {
        shows(first, "n7")
    });
    drop((first, second));
    run.end();
}

/// Three servers. One that has no grant is shown nothing, and the word of
/// another holder gives nothing back to one whose grant went.
#[test]
fn a_third_server_gives_nothing_to_a_holder_whose_grant_went() {
    let run = Run::new("three");
    let third_place = Place::new(run.first.program.clone(), run.folder.join("third"));
    let mut first = run.first.start(&[&run.second, &third_place]);
    let mut second = run.second.start(&[&run.first, &third_place]);
    let mut third = third_place.start(&[&run.first, &run.second]);
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second shows it", |second| shows(second, "n1"));
    // A root that the third may read later shows that it had the time.
    first.set("ConnectProject", &project("p0", "for the third alone"));
    first.ask(&give(&third_place, "p0", false, None));
    third.until("the third shows its own project", |third| {
        third.row("ConnectProject", "p0").is_some()
    });
    assert_eq!(third.row("ConnectProject", "p1"), None);
    assert!(!shows(&mut third, "n1"));

    first.ask(&give(&third_place, "p1", true, None));
    third.until("the third shows it", |third| shows(third, "n1"));
    first.ask(&take(&run.second, "p1", None));
    second.until("the second shows nothing of it", |second| {
        !shows(second, "n1")
    });
    let wrote = try_set(&mut second, "ConnectNote", &note("n9", "p1", "too late"));
    assert!(wrote.is_err(), "{wrote:?}");
    first.set("ConnectNote", &note("n5", "p1", "after the removal"));
    third.until("the third shows the later note", |third| shows(third, "n5"));
    third.set("ConnectNote", &note("n6", "p1", "of the third"));
    first.until("the first shows the note of the third", |first| {
        shows(first, "n6")
    });
    assert!(!shows(&mut second, "n5") && !shows(&mut second, "n6"));
    assert!(!shows(&mut first, "n9") && !shows(&mut third, "n9"));
    drop((first, second, third));
    run.end();
}

/// The owner is killed in the middle of giving and of removing. Whatever
/// stood, giving again brings both to the same.
#[test]
fn an_owner_that_is_killed_while_it_changes_access_gives_it_again() {
    let run = Run::new("owner-killed");
    let (mut first, mut second) = shared(&run);
    for round in 0..8_u64 {
        first.send(&take(&run.second, "p1", None));
        rest(round.saturating_mul(3));
        first.kill();
        first = run.first.start(&[&run.second]);
        assert!(shows(&mut first, "n1") && shows(&mut first, "n2"));
        first.ask(&give(&run.second, "p1", true, None));
        let text = format!("round {round}");
        first.set("ConnectNote", &note("n1", "p1", &text));
        second.until("the second shows the change of the first", |second| {
            second.row("ConnectNote", "n1") == Some(note("n1", "p1", &text))
        });
        second.until("the second writes", |second| {
            if !knows(second, "p1") {
                return false;
            }
            try_set(second, "ConnectNote", &note("n2", "p1", &text)).is_ok()
        });
        first.until("the first shows the change of the second", |first| {
            first.row("ConnectNote", "n2") == Some(note("n2", "p1", &text))
        });
        first.send(&give(&run.second, "p1", true, None));
        rest(round.saturating_mul(2));
        first.kill();
        first = run.first.start(&[&run.second]);
    }
    drop((first, second));
    run.end();
}

/// The holder is killed right after each answer. What it was answered for
/// is there after its start, and reaches the owner.
#[test]
fn a_holder_that_is_killed_after_an_answer_has_what_it_answered_for() {
    let run = Run::new("holder-killed");
    let (mut first, mut second) = shared(&run);
    for round in 0..8 {
        let id = format!("k{round}");
        second.until("the second may write", |second| {
            if !knows(second, "p1") {
                return false;
            }
            try_set(second, "ConnectNote", &note(&id, "p1", "answered")).is_ok()
        });
        second.kill();
        second = run.second.start(&[&run.first]);
        assert!(shows(&mut second, &id));
        first.until("the first shows it", |first| shows(first, &id));
    }
    drop((first, second));
    run.end();
}

/// Both change one row at once, many times. They end with the same row, and
/// show it after a start.
#[test]
fn both_change_one_row_at_once_and_end_the_same() {
    let run = Run::new("one-row");
    let (mut first, mut second) = shared(&run);
    for round in 0..60 {
        for at in 0..3 {
            let ask = |who: &str| {
                let text = format!("{who} {round} {at}");
                json!({ "do": "set", "type": "ConnectNote", "row": note("n1", "p1", &text) })
            };
            first.send(&ask("first"));
            second.send(&ask("second"));
        }
        for _ in 0..3 {
            let (one, two) = (first.next(), second.next());
            assert!(one.get("error").is_none(), "{one}");
            assert!(two.get("error").is_none(), "{two}");
        }
        first.until("both show the same row and keep it", |first| {
            let row = first.row("ConnectNote", "n1");
            row == second.row("ConnectNote", "n1") && {
                rest(60);
                first.row("ConnectNote", "n1") == row && second.row("ConnectNote", "n1") == row
            }
        });
    }
    let shown = all_rows(&mut first);
    first.kill();
    second.kill();
    let mut first = run.first.start(&[]);
    let mut second = run.second.start(&[]);
    assert_eq!(all_rows(&mut first), shown);
    assert_eq!(all_rows(&mut second), shown);
    drop((first, second));
    run.end();
}

/// A holder wrote while it could not be reached and its grant went. Access
/// that is given again does not bring that change back: it does not count,
/// and the health of the holder names it, also after a start.
#[test]
fn what_a_holder_wrote_in_vain_stays_out_when_access_is_given_again() {
    let run = Run::new("again");
    let (mut first, second) = shared(&run);
    second.kill();
    first.ask(&take(&run.second, "p1", None));
    let mut second = run.second.elsewhere().start(&[]);
    second.set("ConnectNote", &note("n9", "p1", "made while away"));
    second.set("ConnectNote", &note("n2", "p1", "changed while away"));
    second.kill();

    let mut second = run.second.start(&[&run.first]);
    second.until("the second shows nothing of the project", |second| {
        !shows(second, "n1") && !shows(second, "n9")
    });
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second writes again", |second| {
        if !knows(second, "p1") {
            return false;
        }
        shows(second, "n1") && try_set(second, "ConnectNote", &note("n10", "p1", "after")).is_ok()
    });
    first.until("the first shows the later note", |first| {
        shows(first, "n10")
    });
    first.set("ConnectNote", &note("n11", "p1", "of the owner"));
    second.until("the second shows the note of the owner", |second| {
        shows(second, "n11")
    });
    // The rows are as they count: the one that was made in vain is not
    // shown, and the one that was changed in vain is as the owner has it.
    let counted = |server: &mut Server| {
        !shows(server, "n9")
            && server.row("ConnectNote", "n2") == Some(note("n2", "p1", "of the second"))
    };
    second.until("the second shows the rows as they count", counted);
    assert!(counted(&mut first));
    assert_eq!(all_rows(&mut first), all_rows(&mut second));
    let named = |second: &mut Server| {
        let health = second.health();
        let roots = health.get("roots").and_then(Value::as_array).cloned();
        not_counted(&roots.unwrap_or_default())
    };
    second.until(
        "the health of the second names what did not count",
        |second| named(second) == ["ConnectNote n2", "ConnectNote n9"],
    );
    assert!(log_names(&run.second, "n9"));

    second.kill();
    let mut second = run.second.start(&[&run.first]);
    assert_eq!(named(&mut second), ["ConnectNote n2", "ConnectNote n9"]);
    second.until("the second shows the project after a start", |second| {
        shows(second, "n11")
    });
    assert_eq!(all_rows(&mut first), all_rows(&mut second));
    drop((first, second));
    run.end();
}

/// The right to write goes while the holder cannot be reached, and the
/// right to read stays. What the holder writes before it hears of that does
/// not count. Nothing of it is lost in silence: the rows are as the owner
/// has them, and the health and the log of the holder name each of them,
/// also after a start.
#[test]
fn what_a_holder_wrote_before_it_heard_that_its_writing_went_is_named() {
    let run = Run::new("unheard");
    let (mut first, second) = shared(&run);
    second.kill();
    first.ask(&give(&run.second, "p1", false, None));
    let mut second = run.second.elsewhere().start(&[]);
    second.set("ConnectNote", &note("n9", "p1", "made while away"));
    second.set("ConnectNote", &note("n2", "p1", "changed while away"));
    second.kill();

    let mut second = run.second.start(&[&run.first]);
    let counted = |server: &mut Server| {
        !shows(server, "n9")
            && server.row("ConnectNote", "n2") == Some(note("n2", "p1", "of the second"))
    };
    second.until("the second shows the rows as they count", counted);
    let named = |second: &mut Server| {
        let health = second.health();
        let roots = health.get("roots").and_then(Value::as_array).cloned();
        not_counted(&roots.unwrap_or_default())
    };
    second.until(
        "the health of the second names what did not count",
        |second| named(second) == ["ConnectNote n2", "ConnectNote n9"],
    );
    assert!(log_names(&run.second, "n9"));
    assert!(log_names(&run.second, "n2"));
    let why = refusal(&mut second, "ConnectNote", &note("n3", "p1", "too late"));
    assert!(why.contains("another principal owns"), "{why}");
    first.set("ConnectNote", &note("n1", "p1", "of the owner, later"));
    second.until("the second reads on", |second| {
        second.row("ConnectNote", "n1") == Some(note("n1", "p1", "of the owner, later"))
    });
    assert!(counted(&mut first));
    assert_eq!(all_rows(&mut first), all_rows(&mut second));

    second.kill();
    let mut second = run.second.start(&[&run.first]);
    assert_eq!(named(&mut second), ["ConnectNote n2", "ConnectNote n9"]);
    second.until("the second shows the project after a start", |second| {
        shows(second, "n1") && counted(second)
    });
    assert_eq!(all_rows(&mut first), all_rows(&mut second));
    drop((first, second));
    run.end();
}

/// Access is given on the topmost securable row, and on nothing below it.
#[test]
fn a_grant_on_a_row_below_a_securable_one_is_refused() {
    let run = Run::new("inner");
    let (mut first, second) = shared(&run);
    for (ty, id) in [("ConnectNote", "n1"), ("ConnectSecret", "s1")] {
        let gave = first.try_ask(&json!({
            "do": "give",
            "rootType": ty,
            "rootId": id,
            "to": run.second.key,
            "write": true,
            "itemType": null,
        }));
        let why = gave
            .get("error")
            .map(ToString::to_string)
            .unwrap_or_default();
        assert!(why.contains("is no root type"), "{ty}: {gave}");
    }
    drop((first, second));
    run.end();
}

/// A grant to a principal is refused in plain words until it works.
#[test]
fn a_grant_to_a_principal_is_refused() {
    let run = Run::new("principal");
    let store = myko_node_store::NodeStore::open(run.second.folder.join("data"));
    let store = store.unwrap_or_else(|error| panic!("no store: {error}"));
    let owner = store.owner().to_string();
    drop(store);
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    let gave = first.try_ask(&json!({
        "do": "give",
        "rootType": "ConnectProject",
        "rootId": "p1",
        "to": owner,
        "write": true,
        "itemType": null,
    }));
    let why = gave
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(why.contains("a principal is not built yet"), "{gave}");
    // The node of that principal can be given it.
    first.ask(&give(&run.second, "p1", false, None));
    second.until("the second shows the project", |second| shows(second, "n1"));
    drop((first, second));
    run.end();
}

/// Access is taken and given again, round after round. The first write that
/// the holder is answered for after that, and the next one, are with the
/// owner: a write rests on the grant that the owner's word names, and never
/// on the one that went before.
#[test]
fn the_first_write_after_access_is_given_again_is_with_the_owner() {
    let run = Run::new("regive");
    let (mut first, mut second) = shared(&run);
    for round in 0..12 {
        first.ask(&take(&run.second, "p1", None));
        first.ask(&give(&run.second, "p1", true, None));
        let ids = [format!("g{round}-0"), format!("g{round}-1")];
        for id in &ids {
            second.until("the second may write", |second| {
                if !knows(second, "p1") {
                    return false;
                }
                try_set(second, "ConnectNote", &note(id, "p1", "s")).is_ok()
            });
        }
        first.until(
            "the first shows what the second was answered for",
            |first| {
                let there = notes_of(first);
                ids.iter().all(|id| there.contains(id))
            },
        );
    }
    assert_eq!(not_answered(&run.first), Vec::<String>::new());
    drop((first, second));
    run.end();
}

/// A grant is given while the removal before it still waits for the holder,
/// which is away. The later change counts: the holder has the grant when it
/// is back, and whoever asked for the removal is told that it was not made.
#[test]
fn a_grant_given_while_a_removal_waits_takes_its_place() {
    let run = Run::new("place");
    let (mut first, second) = shared(&run);
    second.kill();
    first.ask(&beside(&take(&run.second, "p1", None)));
    rest(200);
    assert_eq!(besides(&mut first), Vec::<Value>::new());
    first.ask(&give(&run.second, "p1", true, None));
    let mut answers = Vec::new();
    first.until("the removal that waited is answered", |first| {
        answers = besides(first);
        !answers.is_empty()
    });
    let why = answers.first().and_then(|answer| answer.get("error"));
    let why = why.and_then(Value::as_str).unwrap_or_default();
    assert!(why.contains("a later change"), "{answers:?}");

    let mut second = run.second.start(&[&run.first]);
    second.until("the second may write", |second| {
        if !knows(second, "p1") {
            return false;
        }
        try_set(second, "ConnectNote", &note("n8", "p1", "after both")).is_ok()
    });
    first.until("the first shows it", |first| shows(first, "n8"));
    // Long after the time that the removal would have waited, it still does.
    rest(2500);
    second.set("ConnectNote", &note("n9", "p1", "still"));
    first.until("the first shows it", |first| shows(first, "n9"));
    assert_eq!(not_answered(&run.first), Vec::<String>::new());
    drop((first, second));
    run.end();
}

/// A holder that is connected and does not answer is waited for, longer than
/// a holder that is away would be. Nothing that it was answered for is cut,
/// and the removal is made when it goes on.
#[test]
fn a_connected_holder_that_is_slow_is_waited_for() {
    let run = Run::new("slow");
    let (mut first, mut second) = shared(&run);
    second.set("ConnectNote", &note("n3", "p1", "answered before"));
    signal(&second, "-STOP");
    first.ask(&beside(&take(&run.second, "p1", None)));
    // Twice the time that a holder that is away is waited for, and less than
    // the time after which a silent connection counts as lost.
    rest(4500);
    assert_eq!(besides(&mut first), Vec::<Value>::new());
    signal(&second, "-CONT");
    first.until("the removal is answered", |first| {
        !besides(first).is_empty()
    });
    assert_eq!(besides(&mut first), [json!({})]);
    first.until(
        "the first shows what the second was answered for",
        |first| shows(first, "n3"),
    );
    assert_eq!(not_answered(&run.first), Vec::<String>::new());
    second.until("the second writes no more", |second| {
        try_set(second, "ConnectNote", &note("n4", "p1", "late")).is_err()
    });
    drop((first, second));
    run.end();
}
