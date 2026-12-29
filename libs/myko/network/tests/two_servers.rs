//! Two server processes that share rows: what crosses, what a command of a
//! holder writes, and what a kill leaves. See `common` for the settings.

#![allow(
    clippy::panic,
    reason = "a test fails by a panic that says what was wrong"
)]

mod common;

use common::*;
use serde_json::{Value, json};

#[test]
fn a_write_grant_sends_the_holders_changes_back() {
    let run = Run::new("write");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    // On a whole root.
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.ask(&give(&run.second, "p1", false, None));
    second.until("the second shows the note", |second| {
        second.row("ConnectNote", "n1").is_some()
    });
    // Reading is not writing.
    let why = refusal(&mut second, "ConnectNote", &note("n1", "p1", "not allowed"));
    assert!(why.contains("another principal owns"), "{why}");
    assert_eq!(
        second.row("ConnectNote", "n1"),
        first.row("ConnectNote", "n1")
    );
    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second may write the note", |second| {
        if !knows(second, "p1") {
            return false;
        }
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("n1", "p1", "changed at the second") });
        second.try_ask(&ask).get("error").is_none()
    });
    let shown = same_row(&mut first, &mut second, "ConnectNote", "n1");
    assert_eq!(shown, note("n1", "p1", "changed at the second"));
    // A type of a package that only the holder links: the owner did not
    // open the project for it, and only the owner does that.
    let light = json!({ "id": "h1", "projectId": "p1", "name": "of the second alone" });
    let why = refusal(&mut second, "HouseLight", &light);
    assert!(
        why.contains("has not opened the root for the package"),
        "{why}"
    );
    assert_eq!(second.row("HouseLight", "h1"), None);
    // A row that the holder makes, the root row itself, and a removal.
    second.set("ConnectNote", &note("n2", "p1", "made at the second"));
    second.set("ConnectProject", &project("p1", "renamed at the second"));
    assert_eq!(
        same_row(&mut first, &mut second, "ConnectNote", "n2"),
        note("n2", "p1", "made at the second")
    );
    assert_eq!(
        same_row(&mut first, &mut second, "ConnectProject", "p1"),
        project("p1", "renamed at the second")
    );
    second.del("ConnectNote", "n2");
    first.until("the first shows the removal", |first| {
        first.row("ConnectNote", "n2").is_none()
    });
    // Both change one row at once, and end on the same one.
    first.set("ConnectNote", &note("n1", "p1", "at once, the first"));
    second.set("ConnectNote", &note("n1", "p1", "at once, the second"));
    first.set("ConnectNote", &note("n3", "p1", "after it"));
    second.until("the second shows what came after", |second| {
        second.row("ConnectNote", "n3").is_some()
    });
    second.set("ConnectNote", &note("n4", "p1", "and after that"));
    first.until("the first shows what came after", |first| {
        first.row("ConnectNote", "n4").is_some()
    });
    let shown = same_row(&mut first, &mut second, "ConnectNote", "n1");
    let text = shown
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(text.starts_with("at once, the "), "{shown}");

    // On one type of a root.
    first.set("ConnectProject", &project("p2", "of the first"));
    first.set("ConnectNote", &note("m1", "p2", "written at the first"));
    first.ask(&give(&run.second, "p2", false, None));
    first.ask(&give(&run.second, "p2", true, Some("ConnectNote")));
    second.until("the second may write a note of the project", |second| {
        if !knows(second, "p2") {
            return false;
        }
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("m1", "p2", "changed at the second") });
        second.row("ConnectNote", "m1").is_some() && second.try_ask(&ask).get("error").is_none()
    });
    assert_eq!(
        same_row(&mut first, &mut second, "ConnectNote", "m1"),
        note("m1", "p2", "changed at the second")
    );
    let renamed = project("p2", "renamed at the second");
    let why = refusal(&mut second, "ConnectProject", &renamed);
    assert!(why.contains("another principal owns"), "{why}");
    assert_eq!(
        first.row("ConnectProject", "p2"),
        Some(project("p2", "of the first"))
    );

    first.kill();
    second.kill();
    run.end();
}

#[test]
fn a_row_below_an_optional_field_is_shared_only_with_a_parent() {
    let run = Run::new("below");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    // The first owns the projects. The second may read one, and write the
    // files of it and nothing else.
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectProject", &project("p2", "another of the first"));
    first.ask(&give(&run.second, "p1", false, None));
    first.ask(&give(&run.second, "p1", true, Some("ConnectFile")));
    first.ask(&give(&run.second, "p2", false, None));
    first.ask(&give(&run.second, "p2", true, Some("ConnectFile")));
    second.until("the second shows the projects", |second| {
        second.row("ConnectProject", "p1").is_some() && second.row("ConnectProject", "p2").is_some()
    });

    // A file with no project stays where it was made.
    second.set("ConnectFile", &file("f0", None, "of nobody"));
    // A file of the project, made by the side that does not own the project.
    second.until("the second may write a file of the project", |second| {
        if !knows(second, "p1") {
            return false;
        }
        let ask = json!({ "do": "set", "type": "ConnectFile", "row": file("f1", Some("p1"), "of the project") });
        second.try_ask(&ask).get("error").is_none()
    });
    assert_eq!(
        same_row(&mut first, &mut second, "ConnectFile", "f1"),
        file("f1", Some("p1"), "of the project")
    );
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "renamed by the owner"),
    );
    assert_eq!(
        same_row(&mut first, &mut second, "ConnectFile", "f1"),
        file("f1", Some("p1"), "renamed by the owner")
    );
    assert_eq!(first.row("ConnectFile", "f0"), None);
    assert_eq!(
        second.row("ConnectFile", "f0"),
        Some(file("f0", None, "of nobody"))
    );

    // A file under a root that both hold does not change its root in
    // silence: another project and no project any more are each refused at
    // the holder and at the owner, and say why.
    for moved in [
        file("f1", Some("p2"), "renamed by the owner"),
        file("f1", None, "renamed by the owner"),
    ] {
        for server in [&mut first, &mut second] {
            let why = refusal(server, "ConnectFile", &moved);
            assert!(why.contains("keeps the root"), "{moved}: {why}");
        }
    }
    // A file that stays with its server and names a project later is not
    // refused. It stays where it is, and the health of its server says so.
    let not_copied = |server: &mut Server| server.health().get("notCopied").cloned();
    assert_eq!(not_copied(&mut second), Some(json!([])));
    second.set("ConnectFile", &file("f0", Some("p1"), "of nobody"));
    let stays = not_copied(&mut second).unwrap_or_default();
    assert_eq!(stays.pointer("/0/itemType"), Some(&json!("ConnectFile")));
    assert_eq!(stays.pointer("/0/rows"), Some(&json!(1)), "{stays}");
    let reason = stays.pointer("/0/reason").and_then(Value::as_str);
    assert!(
        reason.unwrap_or_default().contains("keeps the root"),
        "{stays}"
    );
    second.set("ConnectFile", &file("f0", None, "of nobody"));
    assert_eq!(not_copied(&mut second), Some(json!([])));
    assert_eq!(first.row("ConnectFile", "f0"), None);
    assert_eq!(
        second.row("ConnectFile", "f1"),
        Some(file("f1", Some("p1"), "renamed by the owner"))
    );

    // The removal of the project removes no file.
    first.del("ConnectProject", "p1");
    second.until("the second shows the removal of the project", |second| {
        second.row("ConnectProject", "p1").is_none()
    });
    first.set("ConnectProject", &project("p3", "a later one"));
    first.ask(&give(&run.second, "p3", false, None));
    second.until("the second shows what came later", |second| {
        second.row("ConnectProject", "p3").is_some()
    });
    for server in [&mut first, &mut second] {
        assert_eq!(
            server.row("ConnectFile", "f1"),
            Some(file("f1", Some("p1"), "renamed by the owner"))
        );
    }

    first.kill();
    second.kill();
    run.end();
}

#[test]
fn a_command_of_a_holder_writes_under_the_root_of_the_owner_and_its_own() {
    let run = Run::new("command");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    // The owner writes the root row and nothing else, and its own command.
    first.set("ConnectProject", &project("p1", "of the first"));
    first.ask(&give(&run.second, "p1", true, None));
    first.ask(&write_notes(
        "p1",
        &["a1", "a2"],
        "by the owner",
        "af",
        "as",
    ));
    second.until(
        "the second shows what the owner's command wrote",
        |second| has_written(second, "p1", &["a1", "a2"], "by the owner", "af"),
    );

    // The holder writes with a command: several rows under the root of the
    // owner, and one that stays under its own.
    let ask = write_notes("p1", &["b1", "b2", "b3"], "by the holder", "bf", "bs");
    second.until("the second may write under the project", |second| {
        if !knows(second, "p1") {
            return false;
        }
        second.try_ask(&ask).get("error").is_none()
    });
    assert!(has_written(
        &mut second,
        "p1",
        &["b1", "b2", "b3"],
        "by the holder",
        "bf"
    ));
    first.until("the first shows what the holder's command wrote", |first| {
        has_written(first, "p1", &["b1", "b2", "b3"], "by the holder", "bf")
    });
    let secret = json!({ "id": "bs", "text": "by the holder" });
    assert_eq!(second.row("ConnectSecret", "bs"), Some(secret.clone()));
    assert_eq!(first.row("ConnectSecret", "bs"), None);

    // What was answered is there after a kill, at the holder and the owner.
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    assert!(has_written(
        &mut second,
        "p1",
        &["b1", "b2", "b3"],
        "by the holder",
        "bf"
    ));
    assert_eq!(second.row("ConnectSecret", "bs"), Some(secret));
    first.kill();
    let mut first = run.first.start(&[&run.second]);
    assert!(has_written(
        &mut first,
        "p1",
        &["b1", "b2", "b3"],
        "by the holder",
        "bf"
    ));
    assert!(has_written(
        &mut first,
        "p1",
        &["a1", "a2"],
        "by the owner",
        "af"
    ));
    // And a command after the start is taken as before.
    let ask = write_notes("p1", &["b4"], "after the start", "bf", "bs");
    second.until("the second may write again", |second| {
        if !knows(second, "p1") {
            return false;
        }
        second.try_ask(&ask).get("error").is_none()
    });
    first.until("the first shows the later command", |first| {
        has_written(first, "p1", &["b4"], "after the start", "bf")
    });

    // No store said that it kept something back.
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_stored(&run.second), Vec::<String>::new());

    first.kill();
    second.kill();
    run.end();
}

#[test]
fn a_command_of_a_holder_that_is_stored_in_two_commits_is_stated_and_kept() {
    let run = Run::new("parts");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "of the first"));
    first.ask(&give(&run.second, "p1", true, None));
    let probe = write_notes("p1", &["c0"], "the grant is here", "cf", "cs");
    second.until("the second may write under the project", |second| {
        if !knows(second, "p1") {
            return false;
        }
        second.try_ask(&probe).get("error").is_none()
    });

    // A command whose writes fall into two commits of the store is named in
    // the journal as one that is stored in parts. The holder states that
    // under its own root, also for what it wrote under the owner's.
    let parts = Some(700);
    let ask = write_notes_in_parts("p1", &["c1", "c2"], "in two parts", ("cf", "cs"), parts);
    assert_eq!(second.try_ask(&ask).get("error"), None);
    assert!(has_written(
        &mut second,
        "p1",
        &["c1", "c2"],
        "in two parts",
        "cf"
    ));
    first.until("the first shows the command in two parts", |first| {
        has_written(first, "p1", &["c1", "c2"], "in two parts", "cf")
    });
    let secret = json!({ "id": "cs", "text": "in two parts" });
    assert_eq!(second.row("ConnectSecret", "cs"), Some(secret.clone()));
    // The owner does the same, where it states it under the project too.
    let ask = write_notes_in_parts("p1", &["d1"], "of the owner in parts", ("df", "ds"), parts);
    assert_eq!(first.try_ask(&ask).get("error"), None);
    second.until(
        "the second shows the owner's command in two parts",
        |second| has_written(second, "p1", &["d1"], "of the owner in parts", "df"),
    );
    // Both start again with all of it.
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    assert!(has_written(
        &mut second,
        "p1",
        &["c1", "c2"],
        "in two parts",
        "cf"
    ));
    assert_eq!(second.row("ConnectSecret", "cs"), Some(secret));
    first.kill();
    let mut first = run.first.start(&[&run.second]);
    assert!(has_written(
        &mut first,
        "p1",
        &["c1", "c2"],
        "in two parts",
        "cf"
    ));
    assert!(has_written(
        &mut first,
        "p1",
        &["d1"],
        "of the owner in parts",
        "df"
    ));

    // No store said that it kept something back.
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_stored(&run.second), Vec::<String>::new());

    first.kill();
    second.kill();
    run.end();
}

#[test]
fn a_command_of_a_holder_that_a_kill_cuts_is_named_with_its_rows() {
    let run = Run::new("cut");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "of the first"));
    first.ask(&give(&run.second, "p1", true, None));
    let probe = write_notes("p1", &["e0"], "the grant is here", "ef", "es");
    second.until("the second may write under the project", |second| {
        if !knows(second, "p1") {
            return false;
        }
        second.try_ask(&probe).get("error").is_none()
    });

    // The command writes two notes under the root of the owner and rests.
    // The store commits them, and the holder is killed before the rest.
    let ask = write_notes_in_parts("p1", &["e1", "e2"], "cut", ("ef", "es"), Some(600_000));
    second.send(&ask);
    first.until("the first shows the part that was stored", |first| {
        ["e1", "e2"]
            .iter()
            .all(|id| first.row("ConnectNote", id) == Some(note(id, "p1", "cut")))
    });
    second.kill();

    // The holder names the command with the rows that it wrote under the
    // owner's root, which it could state only under its own.
    let mut second = run.second.start(&[&run.first]);
    let interrupted = second.ask(&json!({ "do": "interrupted" }));
    let expected = json!([{
        "command": "WriteConnectNotes",
        "rows": ["ConnectNote e1", "ConnectNote e2"],
    }]);
    assert_eq!(interrupted.get("interrupted"), Some(&expected));
    // The rows stay, here and at the owner, and what came after the rest was
    // never written.
    assert_eq!(
        second.row("ConnectNote", "e1"),
        Some(note("e1", "p1", "cut"))
    );
    assert_eq!(
        second.row("ConnectFile", "ef"),
        Some(file("ef", Some("p1"), "the grant is here"))
    );
    assert_eq!(
        first.row("ConnectNote", "e2"),
        Some(note("e2", "p1", "cut"))
    );
    assert_eq!(not_stored(&run.first), Vec::<String>::new());
    assert_eq!(not_stored(&run.second), Vec::<String>::new());

    first.kill();
    second.kill();
    run.end();
}

#[test]
fn a_removed_grant_stops_the_copying_and_hides_the_rows() {
    let run = Run::new("removed");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    let of_p1 = [
        ("ConnectProject", "p1"),
        ("ConnectNote", "n1"),
        ("ConnectFile", "f1"),
    ];

    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "a file of the project"),
    );
    first.ask(&give(&run.second, "p1", true, None));
    second.until(
        "the second shows the project and what is below it",
        |second| of_p1.iter().all(|(ty, id)| second.row(ty, id).is_some()),
    );
    second.until("the second may write", |second| {
        if !knows(second, "p1") {
            return false;
        }
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("n2", "p1", "made at the second") });
        second.try_ask(&ask).get("error").is_none()
    });
    first.until("the first shows what the second made", |first| {
        first.row("ConnectNote", "n2").is_some()
    });

    // The access goes while both run. The holder shows none of the rows, the
    // file below the project included, and writes none.
    first.ask(&take(&run.second, "p1", None));
    second.until("the second shows nothing of the project", |second| {
        of_p1.iter().all(|(ty, id)| second.row(ty, id).is_none())
            && second.row("ConnectNote", "n2").is_none()
    });
    let why = refusal(&mut second, "ConnectNote", &note("n3", "p1", "too late"));
    assert!(
        why.contains("another principal owns") || why.contains("no such row"),
        "{why}"
    );

    // What comes later is not copied. A later root, which the second may
    // read, shows that it had the time to.
    first.set(
        "ConnectNote",
        &note("n1", "p1", "changed after the removal"),
    );
    first.set("ConnectNote", &note("n4", "p1", "made after the removal"));
    first.set(
        "ConnectFile",
        &file("f2", Some("p1"), "a file after the removal"),
    );
    first.set("ConnectProject", &project("p2", "a later one"));
    first.set("ConnectNote", &note("m1", "p2", "of the later one"));
    first.ask(&give(&run.second, "p2", false, None));
    second.until("the second shows the later project", |second| {
        second.row("ConnectNote", "m1").is_some()
    });
    assert_eq!(
        second.rows("ConnectProject"),
        vec![project("p2", "a later one")]
    );
    assert_eq!(
        second.rows("ConnectNote"),
        vec![note("m1", "p2", "of the later one")]
    );
    assert_eq!(second.rows("ConnectFile"), Vec::<Value>::new());
    // What the holder wrote while it could stays with the owner.
    assert_eq!(
        first.row("ConnectNote", "n2"),
        Some(note("n2", "p1", "made at the second"))
    );

    // Access that is given again brings the rows back as they are now.
    first.ask(&give(&run.second, "p1", false, None));
    second.until("the second shows the project again", |second| {
        second.row("ConnectNote", "n1") == Some(note("n1", "p1", "changed after the removal"))
            && second.row("ConnectNote", "n4").is_some()
            && second.row("ConnectFile", "f2").is_some()
    });
    assert_eq!(all_rows(&mut second), all_rows(&mut first));

    first.kill();
    second.kill();
    run.end();
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one course of kills and starts, read from top to bottom"
)]
fn both_catch_up_after_a_kill_and_a_restart() {
    let run = Run::new("restart");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    // The first owns `p1` and lets the second write it. The second owns `p2`
    // and lets the first read it.
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.ask(&give(&run.second, "p1", true, None));
    second.set("ConnectProject", &project("p2", "of the second"));
    second.set("ConnectNote", &note("m1", "p2", "written at the second"));
    second.ask(&give(&run.first, "p2", false, None));
    second.until("the second may write under the first's project", |second| {
        if !knows(second, "p1") {
            return false;
        }
        let ask = json!({ "do": "set", "type": "ConnectNote", "row": note("n2", "p1", "made at the second") });
        second.row("ConnectNote", "n1").is_some() && second.try_ask(&ask).get("error").is_none()
    });
    first.until("the first shows all of it", |first| {
        first.row("ConnectNote", "m1").is_some() && first.row("ConnectNote", "n2").is_some()
    });

    // The second is killed. The first goes on writing.
    second.kill();
    first.set(
        "ConnectNote",
        &note("n1", "p1", "changed while the second was down"),
    );
    first.set(
        "ConnectNote",
        &note("n3", "p1", "made while the second was down"),
    );
    first.del("ConnectNote", "n2");
    first.set(
        "ConnectFile",
        &file("f1", Some("p1"), "made while the second was down"),
    );
    let mut second = run.second.start(&[&run.first]);
    // What it held is there at once, its own rows and those of the first.
    assert_eq!(
        second.row("ConnectNote", "m1"),
        Some(note("m1", "p2", "written at the second"))
    );
    assert_eq!(
        second.row("ConnectProject", "p1"),
        Some(project("p1", "of the first"))
    );
    second.until("the second caught up", |second| {
        second.row("ConnectNote", "n3").is_some()
            && second.row("ConnectNote", "n2").is_none()
            && second.row("ConnectFile", "f1").is_some()
            && second.row("ConnectNote", "n1")
                == Some(note("n1", "p1", "changed while the second was down"))
    });
    first.until("the first says that the second is back", |first| {
        is_connected(first, &run.second)
    });

    // The first is killed. The second goes on writing, under its own root and
    // under the one of the first.
    first.kill();
    second.set(
        "ConnectNote",
        &note("m2", "p2", "made while the first was down"),
    );
    second.set(
        "ConnectNote",
        &note("m1", "p2", "changed while the first was down"),
    );
    second.set(
        "ConnectNote",
        &note("n4", "p1", "made under the first's root"),
    );
    second.set(
        "ConnectNote",
        &note("n3", "p1", "changed under the first's root"),
    );
    second.del("ConnectFile", "f1");
    let mut first = run.first.start(&[&run.second]);
    assert_eq!(
        first.row("ConnectNote", "n1"),
        Some(note("n1", "p1", "changed while the second was down"))
    );
    assert_eq!(
        first.row("ConnectProject", "p2"),
        Some(project("p2", "of the second"))
    );
    first.until("the first caught up", |first| {
        first.row("ConnectNote", "m2").is_some()
            && first.row("ConnectNote", "n4").is_some()
            && first.row("ConnectFile", "f1").is_none()
            && first.row("ConnectNote", "m1")
                == Some(note("m1", "p2", "changed while the first was down"))
            && first.row("ConnectNote", "n3")
                == Some(note("n3", "p1", "changed under the first's root"))
    });
    second.until("the second says that the first is back", |second| {
        is_connected(second, &run.first)
    });

    // Nothing that was answered is missing, and both show the same.
    let expected = vec![
        vec![
            project("p1", "of the first"),
            project("p2", "of the second"),
        ],
        vec![
            note("m1", "p2", "changed while the first was down"),
            note("m2", "p2", "made while the first was down"),
            note("n1", "p1", "changed while the second was down"),
            note("n3", "p1", "changed under the first's root"),
            note("n4", "p1", "made under the first's root"),
        ],
        vec![],
    ];
    assert_eq!(all_rows(&mut first), expected);
    assert_eq!(all_rows(&mut second), expected);

    // Both are killed, and each starts alone with what it held.
    first.kill();
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    assert_eq!(all_rows(&mut second), expected);
    second.kill();
    let mut first = run.first.start(&[&run.second]);
    assert_eq!(all_rows(&mut first), expected);
    first.kill();
    run.end();
}

#[test]
fn rows_cross_both_ways_while_both_run() {
    let run = Run::new("cross");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);

    // The first server founds a root and lets the second one read it.
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectNote", &note("n1", "p1", "written at the first"));
    first.set("ConnectSecret", &json!({ "id": "s1", "text": "stays" }));
    first.ask(&give(&run.second, "p1", false, None));
    second.until("the second shows the project and its note", |second| {
        second.row("ConnectProject", "p1").is_some() && second.row("ConnectNote", "n1").is_some()
    });
    assert_eq!(
        second.row("ConnectNote", "n1"),
        first.row("ConnectNote", "n1")
    );

    // And the other way round, with a root that the second one founds.
    second.set("ConnectProject", &project("p2", "of the second"));
    second.set("ConnectNote", &note("n2", "p2", "written at the second"));
    second.ask(&give(&run.first, "p2", false, None));
    first.until("the first shows the project and its note", |first| {
        first.row("ConnectProject", "p2").is_some() && first.row("ConnectNote", "n2").is_some()
    });
    assert_eq!(
        first.row("ConnectNote", "n2"),
        second.row("ConnectNote", "n2")
    );

    // A later change and a removal arrive while both run.
    first.set("ConnectNote", &note("n1", "p1", "changed at the first"));
    first.set("ConnectNote", &note("n3", "p1", "a second note"));
    second.until("the second shows the change", |second| {
        second.row("ConnectNote", "n1") == Some(note("n1", "p1", "changed at the first"))
            && second.row("ConnectNote", "n3").is_some()
    });
    first.del("ConnectNote", "n3");
    second.until("the second shows the removal", |second| {
        second.row("ConnectNote", "n3").is_none()
    });

    // A row of a type with no path to a root never leaves.
    assert_eq!(second.rows("ConnectSecret"), Vec::<Value>::new());
    assert_eq!(first.rows("ConnectSecret").len(), 1);

    // Each says that the other is connected.
    assert!(is_connected(&mut first, &run.second), "{}", first.health());
    assert!(is_connected(&mut second, &run.first), "{}", second.health());

    first.kill();
    second.kill();
    run.end();
}

/// What a server says of the rows that stay with it, as the type and the
/// count of each.
fn not_copied(server: &mut Server) -> Value {
    let health = server.health();
    let told = health.get("notCopied").and_then(Value::as_array);
    let counted = told.into_iter().flatten();
    counted
        .map(|told| json!([told.get("itemType"), told.get("rows")]))
        .collect()
}

/// How often the log of a server says of a type that its rows stay with it.
fn said_to_stay(place: &Place, ty: &str) -> usize {
    let log = std::fs::read_to_string(place.folder.join("log")).unwrap_or_default();
    let of_type = format!("type={ty}");
    let said = |line: &&str| line.contains("stay with this server") && line.contains(&of_type);
    log.lines().filter(said).count()
}

/// Whoever is given a project gets every change under its root. So a
/// project is not given while a row under its root has a change from a time
/// when it named another project, or none. The other server gets nothing of
/// it, also when the rows are back, and after a start of the owner.
#[test]
fn a_project_is_not_given_while_a_row_below_it_was_outside() {
    let run = Run::new("left");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "public"));
    first.set("ConnectProject", &project("p2", "secret"));
    first.set("ConnectProject", &project("p3", "nothing left it"));
    first.set("ConnectFile", &file("f1", Some("p1"), "draft"));
    first.set("ConnectFile", &file("f2", Some("p1"), "draft"));
    first.set("ConnectNote", &note("n1", "p1", "draft"));
    first.set("ConnectFile", &file("f3", Some("p3"), "draft"));
    // Nobody else holds p1, so each of these is taken.
    first.set("ConnectFile", &file("f1", Some("p2"), "secret of p2"));
    first.set("ConnectFile", &file("f2", None, "private again"));
    first.set("ConnectNote", &note("n1", "p2", "secret of p2"));

    let refused = |first: &mut Server| {
        let told = first.try_ask(&give(&run.second, "p1", false, None));
        let why = told.get("error").map(ToString::to_string);
        let why = why.unwrap_or_else(|| panic!("the project was given: {told}"));
        assert!(why.contains("ConnectProject p1 is not given"), "{why}");
        assert!(why.contains("3 rows under its root"), "{why}");
        assert!(why.contains("(2 ConnectFile, 1 ConnectNote)"), "{why}");
    };
    let has_none = |second: &mut Server| {
        let files = ["f1", "f2"].map(|id| second.row("ConnectFile", id));
        assert_eq!(files, [None, None]);
        assert!(!shows(second, "n1") && !knows(second, "p1") && !knows(second, "p2"));
    };
    refused(&mut first);
    // A project that no row left is given. Its file shows that the second
    // had the time to get what it is given.
    first.ask(&give(&run.second, "p3", false, None));
    second.until("the second shows the file of the third project", |second| {
        second.row("ConnectFile", "f3").is_some()
    });
    has_none(&mut second);

    // Back below the project, the changes from before are still under it.
    first.set("ConnectFile", &file("f1", Some("p1"), "back"));
    first.set("ConnectFile", &file("f2", Some("p1"), "back"));
    first.set("ConnectNote", &note("n1", "p1", "back"));
    refused(&mut first);
    first.kill();
    let mut first = run.first.start(&[&run.second]);
    refused(&mut first);
    first.set("ConnectFile", &file("f3", Some("p3"), "after the start"));
    second.until("the second shows the file as it is now", |second| {
        second.row("ConnectFile", "f3") == Some(file("f3", Some("p3"), "after the start"))
    });
    has_none(&mut second);

    first.kill();
    second.kill();
    run.end();
}

/// A holder writes below a project that it does not have yet. Each row is
/// answered Ok and stays with the holder: over a start before the project
/// comes, when the project comes, and over a start after the access to the
/// project was taken. The holder counts the rows once the project is there,
/// with one line in its log for each type, no start and no other write.
#[test]
fn a_holder_writes_below_a_project_before_it_comes() {
    let run = Run::new("early");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "of the first"));
    second.set("ConnectNote", &note("n5", "p1", "early"));
    second.set("ConnectFile", &file("f5", Some("p1"), "early"));
    let early = |second: &mut Server, when: &str| {
        assert!(shows(second, "n5"), "the note is gone {when}");
        let file = second.row("ConnectFile", "f5");
        assert!(file.is_some(), "the file is gone {when}");
    };

    // The project is not there. It was not removed.
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    early(&mut second, "after a start before the project came");
    assert_eq!(not_copied(&mut second), json!([]));

    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second has the project", |second| knows(second, "p1"));
    second.until("the second counts the rows that stay with it", |second| {
        not_copied(second) == json!([["ConnectFile", 1], ["ConnectNote", 1]])
    });
    for ty in ["ConnectFile", "ConnectNote"] {
        assert_eq!(said_to_stay(&run.second, ty), 1, "{ty}");
    }
    early(&mut second, "when the project came");
    // A note that is written now goes to the owner, the early ones do not.
    second.until("the second may write", |second| {
        try_set(second, "ConnectNote", &note("n6", "p1", "later")).is_ok()
    });
    first.until("the first shows the later note", |first| shows(first, "n6"));
    assert!(!shows(&mut first, "n5"));
    assert_eq!(first.row("ConnectFile", "f5"), None);

    // The project goes from the holder. Its own rows stay.
    first.ask(&take(&run.second, "p1", None));
    second.until("the second has the project no more", |second| {
        !knows(second, "p1")
    });
    early(&mut second, "when the access was taken");
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    early(&mut second, "after a start without the access");
    rest(500);
    early(&mut second, "a while after that start");

    first.kill();
    second.kill();
    run.end();
}

/// With the network on, a start still removes a row below a parent that the
/// store knows was removed. Only a parent that never came keeps its rows.
#[test]
fn a_start_removes_a_row_below_a_project_that_was_removed() {
    let run = Run::new("removed");
    let mut first = run.first.start(&[&run.second]);
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectProject", &project("p2", "stays"));
    first.set("ConnectNote", &note("n2", "p2", "stays"));
    first.set("ConnectPin", &pin("stays", "p2"));
    first.del("ConnectProject", "p1");
    // A write below a removed project is taken, and nothing removes it while
    // the server runs.
    first.set("ConnectNote", &note("n1", "p1", "below a removed project"));
    first.set("ConnectPin", &pin("late", "p1"));
    assert!(shows(&mut first, "n1"));
    assert!(has(&mut first, "ConnectPin", "late"));

    first.kill();
    let mut first = run.first.start(&[&run.second]);
    assert_eq!(first.health().get("on"), Some(&json!(true)));
    assert!(
        !shows(&mut first, "n1"),
        "a row below a removed project stayed"
    );
    assert!(shows(&mut first, "n2"));
    // The same for a row whose relation is out of the securable tree.
    let late = has(&mut first, "ConnectPin", "late");
    assert!(
        !late,
        "a row out of the tree below a removed project stayed"
    );
    assert!(has(&mut first, "ConnectPin", "stays"));

    first.kill();
    run.end();
}

fn has(server: &mut Server, ty: &str, id: &str) -> bool {
    server.row(ty, id).is_some()
}

fn pin(id: &str, project: &str) -> Value {
    json!({ "id": id, "projectId": project, "text": "a pin" })
}

fn leaf(id: &str) -> Value {
    json!({ "id": id, "text": "a leaf" })
}

fn set(id: &str, project: &str, leaves: &[&str]) -> Value {
    json!({ "id": id, "projectId": project, "leaves": leaves })
}

/// A row names a project with a relation that is out of the securable tree,
/// so the row stays with its server. The project is a row of another server.
/// No start removes the row while the project is only absent: before it came,
/// and after the access to it was taken.
#[test]
fn a_row_out_of_the_tree_stays_while_its_project_is_only_absent() {
    let run = Run::new("pin");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "of the first"));
    second.set("ConnectPin", &pin("early", "p1"));
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    let early = has(&mut second, "ConnectPin", "early");
    assert!(
        early,
        "the pin is gone after a start before the project came"
    );

    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second has the project", |second| knows(second, "p1"));
    second.set("ConnectPin", &pin("late", "p1"));
    let pins = |second: &mut Server, when: &str| {
        for id in ["early", "late"] {
            assert!(has(second, "ConnectPin", id), "the pin {id} is gone {when}");
        }
    };
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    pins(&mut second, "after a start with the project");

    first.ask(&take(&run.second, "p1", None));
    second.until("the second has the project no more", |second| {
        !knows(second, "p1")
    });
    pins(&mut second, "when the access was taken");
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    assert!(!knows(&mut second, "p1"));
    pins(&mut second, "after a start without the access");

    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second has the project again", |second| {
        knows(second, "p1")
    });
    pins(&mut second, "when the access was given again");

    first.kill();
    second.kill();
    run.end();
}

/// A set under a project of another server owns a row of this server. No
/// start removes the row while the set is only absent: before the set came,
/// and after the access to its project was taken.
#[test]
fn a_row_that_a_set_owns_stays_while_the_set_is_only_absent() {
    let run = Run::new("leaf");
    let mut first = run.first.start(&[&run.second]);
    let mut second = run.second.start(&[&run.first]);
    first.set("ConnectProject", &project("p1", "of the first"));
    first.set("ConnectSet", &set("s1", "p1", &[]));
    // No set at the second names these. One of them is named later.
    second.set("ConnectLeaf", &leaf("l0"));
    second.set("ConnectLeaf", &leaf("l1"));
    let leaves = |second: &mut Server, when: &str| {
        for id in ["l0", "l1"] {
            assert!(
                has(second, "ConnectLeaf", id),
                "the leaf {id} is gone {when}"
            );
        }
    };
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    leaves(&mut second, "after a start before the set came");

    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second has the set", |second| {
        has(second, "ConnectSet", "s1")
    });
    let owns = set("s1", "p1", &["l1"]);
    second.until("the second may write", |second| {
        try_set(second, "ConnectSet", &owns).is_ok()
    });
    first.until("the first has the set with its row", |first| {
        first.row("ConnectSet", "s1").as_ref() == Some(&owns)
    });
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    leaves(&mut second, "after a start with the set");

    first.ask(&take(&run.second, "p1", None));
    second.until("the second has the project no more", |second| {
        !knows(second, "p1")
    });
    leaves(&mut second, "when the access was taken");
    second.kill();
    let mut second = run.second.start(&[&run.first]);
    assert!(!has(&mut second, "ConnectSet", "s1"));
    leaves(&mut second, "after a start without the access");

    first.ask(&give(&run.second, "p1", true, None));
    second.until("the second has the set again", |second| {
        second.row("ConnectSet", "s1").as_ref() == Some(&owns)
    });
    leaves(&mut second, "when the access was given again");

    first.kill();
    second.kill();
    run.end();
}

/// With the network off a start is as on a server with no network: it removes
/// a row that names a project which is not there, and a row that no set
/// names. Both kinds stay with the network on, in the two tests above.
#[test]
fn with_the_network_off_a_start_removes_rows_without_their_parent() {
    let run = Run::new("off");
    let mut first = run.first.start_alone();
    assert_ne!(first.health().get("on"), Some(&json!(true)));
    first.set("ConnectProject", &project("p1", "here"));
    first.set("ConnectPin", &pin("stays", "p1"));
    first.set("ConnectPin", &pin("loose", "p9"));
    first.set("ConnectNote", &note("n9", "p9", "loose"));
    first.set("ConnectLeaf", &leaf("l0"));
    first.set("ConnectLeaf", &leaf("l1"));
    first.set("ConnectSet", &set("s1", "p1", &["l1"]));
    assert!(has(&mut first, "ConnectPin", "loose") && has(&mut first, "ConnectLeaf", "l0"));

    first.kill();
    let mut first = run.first.start_alone();
    assert!(!has(&mut first, "ConnectPin", "loose"));
    assert!(!shows(&mut first, "n9"));
    assert!(!has(&mut first, "ConnectLeaf", "l0"));
    assert!(has(&mut first, "ConnectPin", "stays"));
    assert!(has(&mut first, "ConnectLeaf", "l1"));

    first.kill();
    run.end();
}
