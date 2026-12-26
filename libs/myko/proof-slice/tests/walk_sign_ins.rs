//! What a node learns of browser sign-ins by walks, and what it says it lacks.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    Access, Content, Delivery, Entry, EntryId, Grant, Holder, Part, Removal, Removed, Root, Scope,
    Statement, Subject,
};
use myko_journal::Journal as _;
use myko_node::{Awaiting, Gap, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Session, Who, World, note, relaxed};

/// Three nodes of the owner, where the third starts with nothing and is
/// handed nothing.
fn world() -> Outcome<(World, [Who; 3])> {
    let (mut w, [a, b, c]) =
        World::with([("a", EVERY_ROLE), ("b", EVERY_ROLE), ("c", EVERY_ROLE)])?;
    w.mesh.state_quietly();
    let blank = w.mesh.blank_twin(c)?;
    Ok((w, [a, b, blank]))
}

fn walk(w: &mut World, from: Who, to: Who, root: Root) -> Outcome {
    w.mesh.node_mut(to)?.want(root, [Part::All])?;
    w.mesh.walk_in(from, to, root, 3_000)?;
    Ok(())
}

fn gaps(w: &World, who: Who, root: Root) -> Outcome<Vec<Gap>> {
    Ok(w.mesh.node(who)?.gaps(&root, &Part::All)?)
}

fn verdict(w: &World, who: Who, entry: &Entry) -> Outcome<Option<Verdict>> {
    let standing = w.mesh.node(who)?.standing_of(&entry.header().id())?;
    Ok(standing.map(|standing| standing.verdict))
}

fn is_whole(w: &World, who: Who, id: &EntryId) -> Outcome<bool> {
    let record = w.mesh.node(who)?.journal().entry(id)?;
    Ok(record.is_some_and(|record| matches!(record.delivery(), Delivery::Full(_))))
}

/// The person of the browser signs out in it.
fn sign_out(w: &World, session: &Session, home: Root) -> Outcome<Entry> {
    let id = session.statement.header().id();
    let end = Removal::new(Removed::Statement(id), Vec::new()).ok_or("an end")?;
    let content = Content::Statement(Box::new(Statement::Removal(end)));
    w.mesh.forge_in_session(session, home, &content)
}

/// The write lies under a thing and what proves its sign-in under the owner.
/// A node that copies the thing alone keeps the write, does not take it, and
/// says which entry it lacks. A walk of the owner's root ends that.
#[test]
fn a_write_waits_for_its_sign_in_until_the_owners_root_is_walked() -> Outcome {
    let (mut w, [a, _, c]) = world()?;
    let (home, project) = (Root::Principal(w.owner), w.project);
    let session = w.mesh.session(a, w.owner, &[(project, note())])?;
    let began = session.statement.header().id();
    let write = w
        .mesh
        .session_write(&session, project, &relaxed("n", "title", b"n")?)?;
    assert_eq!(w.mesh.deliver(a, &write)?, Verdict::Accepted);

    walk(&mut w, a, c, project)?;
    let waits = Verdict::Pending(Awaiting::Statement(began));
    assert_eq!(verdict(&w, c, &write)?, Some(waits));
    assert!(gaps(&w, c, project)?.contains(&Gap::SignIn(began)));

    walk(&mut w, a, c, home)?;
    assert_eq!(verdict(&w, c, &write)?, Some(Verdict::Accepted));
    assert_eq!(gaps(&w, c, home)?, []);
    assert_eq!(gaps(&w, c, project)?, []);
    Ok(())
}

/// A node was handed what proves a sign-in and never walked the owner's root.
/// The write counts there, and an end of the sign-in may be missing.
#[test]
fn a_node_that_never_walked_the_owners_root_may_lack_an_end() -> Outcome {
    let (mut w, [a, _, c]) = world()?;
    let (home, project) = (Root::Principal(w.owner), w.project);
    let session = w.mesh.session(a, w.owner, &[(project, note())])?;
    let write = w
        .mesh
        .session_write(&session, project, &relaxed("n", "title", b"n")?)?;
    w.mesh.deliver(a, &write)?;
    walk(&mut w, a, c, project)?;
    let evidence: Vec<Entry> = w
        .mesh
        .node(a)?
        .journal()
        .records()
        .filter_map(|record| match record.delivery() {
            Delivery::Full(entry) => Some(entry.clone()),
            Delivery::Withheld(_) => None,
        })
        .collect();
    for entry in &evidence {
        w.mesh.deliver(c, entry)?;
    }
    assert_eq!(verdict(&w, c, &write)?, Some(Verdict::Accepted));
    assert_eq!(gaps(&w, c, project)?, [Gap::SignIns(home)]);
    walk(&mut w, a, c, home)?;
    assert_eq!(gaps(&w, c, project)?, []);
    Ok(())
}

/// A receipt under the thing names the end of a sign-in, which lies under the
/// owner. The node lacks that end by name until it walks there again.
#[test]
fn an_end_that_a_receipt_names_is_lacked_by_name() -> Outcome {
    let (mut w, [a, _, c]) = world()?;
    let (home, project) = (Root::Principal(w.owner), w.project);
    let session = w.mesh.session(a, w.owner, &[(project, note())])?;
    let write = w
        .mesh
        .session_write(&session, project, &relaxed("n", "title", b"n")?)?;
    w.mesh.deliver(a, &write)?;
    walk(&mut w, a, c, home)?;
    let out = sign_out(&w, &session, home)?;
    assert_eq!(w.mesh.deliver(a, &out)?, Verdict::Accepted);
    // The voter names the end and confirms nothing against it.
    w.mesh.receipt(a, project)?;

    walk(&mut w, a, c, project)?;
    let end = out.header().id();
    assert!(gaps(&w, c, project)?.contains(&Gap::SignIn(end)));
    walk(&mut w, a, c, home)?;
    assert_eq!(gaps(&w, c, project)?, []);
    assert_eq!(verdict(&w, c, &write)?, verdict(&w, a, &write)?);
    Ok(())
}

/// Under the owner's own root a guest may read one note. A write there in a
/// sign-in comes with what proves it, and with nothing of another account.
#[test]
fn a_guest_is_given_what_proves_the_writes_it_may_read() -> Outcome {
    let (mut w, [a, ..]) = world()?;
    let home = Root::Principal(w.owner);
    w.mesh.raise(a, home, &[(&*note().package, 1)])?;
    let guest = w.mesh.start("guest")?;
    let (person, _) = w.mesh.found_principal(guest, &[(guest, EVERY_ROLE)])?;
    let may_read = Statement::Grant(Grant {
        holder: Holder::Node(w.mesh.node(guest)?.id()),
        access: Access::Read,
        scope: Scope::Subject {
            ty: note(),
            subject: Subject::Entity("n".into()),
        },
        not_before: None,
        not_after: None,
    });
    w.mesh.node_mut(a)?.state(home, may_read)?;
    let session = w.mesh.session(a, w.owner, &[(home, note())])?;
    let read = w
        .mesh
        .session_write(&session, home, &relaxed("n", "title", b"n")?)?;
    let hidden = w
        .mesh
        .session_write(&session, home, &relaxed("m", "title", b"m")?)?;
    for entry in [&read, &hidden] {
        assert_eq!(w.mesh.deliver(a, entry)?, Verdict::Accepted);
    }
    let elsewhere = Statement::Login(myko_entry::Login {
        principal: person,
        issuer: "https://another.example".into(),
        subject: "somebody".into(),
    });
    let elsewhere = w.mesh.node_mut(a)?.state(home, elsewhere)?.header().id();

    let part = Part::subject(&note(), &Subject::Entity("n".into()));
    w.mesh.node_mut(guest)?.want(home, [part.clone()])?;
    w.mesh.walk_in(a, guest, home, 3_000)?;
    assert_eq!(verdict(&w, guest, &read)?, Some(Verdict::Accepted));
    assert_eq!(w.mesh.node(guest)?.gaps(&home, &part)?, []);
    assert!(is_whole(&w, guest, &session.statement.header().id())?);
    assert!(!is_whole(&w, guest, &hidden.header().id())?);
    assert!(!is_whole(&w, guest, &elsewhere)?);
    Ok(())
}
