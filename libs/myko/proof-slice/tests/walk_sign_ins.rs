//! What a node learns of browser sign-ins by walks, and what it says it lacks.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    Access, ChainId, Content, Delivery, Entry, EntryId, Grant, Holder, Login, NodeId, Opened, Part,
    Removal, Removed, Root, Scope, SignIn, Statement, Subject, Through,
};
use myko_journal::Journal as _;
use myko_node::{Awaiting, Gap, Lapse, Verdict};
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

/// Every entry that `who` holds whole, in the order in which it came.
fn whole_of(w: &World, who: Who) -> Outcome<Vec<Entry>> {
    let records = w.mesh.node(who)?.journal().records();
    let whole = records.filter_map(|record| match record.delivery() {
        Delivery::Full(entry) => Some(entry.clone()),
        Delivery::Withheld(_) => None,
    });
    Ok(whole.collect())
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
    let elsewhere = Statement::Login(Login {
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

/// The person withdraws `on` under `root` in their browser. Proofs are made at
/// `page`, which is not where the sign-in began.
fn withdraw(
    w: &mut World,
    session: &Session,
    page: Who,
    root: Root,
    on: EntryId,
) -> Outcome<(Entry, SignIn)> {
    // The first proof only makes the page's statement, so that its id is known.
    let blank = w.mesh.proof_with(page, session, |_| String::new(), None)?;
    let end = Removal::new(Removed::Statement(on), Vec::new()).ok_or("an end")?;
    let mut through = Through {
        session: session.statement.header().id(),
        proof: None,
        statement: Statement::Removal(end),
    };
    let names = (&blank.page, &blank.login);
    let nonce = Content::Through(Box::new(through.clone()))
        .proof_nonce(names, &ChainId::of(&session.key, &root), None)
        .to_string();
    let now = w.mesh.now();
    let proof = w.mesh.proof_with(page, session, |_| nonce, Some(now))?;
    through.proof = Some(Box::new(proof.clone()));
    let content = Content::Through(Box::new(through));
    let entry = w.mesh.forge_in_session(session, root, &content)?;
    Ok((entry, proof))
}

/// The person withdraws a right in their browser, with a fresh proof. A guest
/// that may read one note is given the withdrawal whole, the word of the voter
/// on its proof, and what the proof rests on. So it judges the withdrawal as
/// the owner's nodes do.
#[test]
fn a_guest_judges_a_withdrawal_that_was_made_in_a_browser() -> Outcome {
    let (mut w, [a, b, _]) = world()?;
    let home = Root::Principal(w.owner);
    w.mesh.raise(a, home, &[(&*note().package, 1)])?;
    let guest = w.mesh.start("guest")?;
    let right = w.mesh.grant(a, home, guest, "n")?;
    w.mesh.grant(a, home, guest, "n")?;
    let session = w.mesh.session(a, w.owner, &[(home, note())])?;
    let (withdrawn, proof) = withdraw(&mut w, &session, b, home, right.header().id())?;
    w.mesh.deliver(a, &withdrawn)?;
    let word = w.mesh.node_mut(a)?.accept_proof(&withdrawn.header().id())?;
    assert_eq!(verdict(&w, a, &withdrawn)?, Some(Verdict::Accepted));

    let part = Part::subject(&note(), &Subject::Entity("n".into()));
    w.mesh.node_mut(guest)?.want(home, [part.clone()])?;
    w.mesh.walk_in(a, guest, home, 3_000)?;
    for id in [
        withdrawn.header().id(),
        word.header().id(),
        proof.page,
        proof.login,
        proof.keys,
    ] {
        assert!(is_whole(&w, guest, &id)?, "{id}");
    }
    assert_eq!(verdict(&w, guest, &withdrawn)?, Some(Verdict::Accepted));
    assert_eq!(verdict(&w, guest, &right)?, verdict(&w, a, &right)?);
    assert_eq!(w.mesh.node(guest)?.gaps(&home, &part)?, []);
    Ok(())
}

/// The same under a thing. A node that copies the thing alone cannot judge
/// the withdrawal, and says so, since a right may have ended.
#[test]
fn a_withdrawal_under_a_thing_is_a_gap_without_the_owners_root() -> Outcome {
    let (mut w, [a, b, c]) = world()?;
    let (home, project) = (Root::Principal(w.owner), w.project);
    let guest = w.mesh.start("guest")?;
    let right = w.mesh.grant(a, project, guest, "n")?;
    let session = w.mesh.session(a, w.owner, &[(project, note())])?;
    let (withdrawn, _) = withdraw(&mut w, &session, b, project, right.header().id())?;
    w.mesh.deliver(a, &withdrawn)?;
    w.mesh.node_mut(a)?.accept_proof(&withdrawn.header().id())?;

    walk(&mut w, a, c, project)?;
    let lacks = gaps(&w, c, project)?;
    assert!(
        lacks.iter().any(|gap| matches!(gap, Gap::SignIn(_))),
        "{lacks:?}"
    );
    walk(&mut w, a, c, home)?;
    assert_eq!(verdict(&w, c, &withdrawn)?, Some(Verdict::Accepted));
    assert_eq!(gaps(&w, c, project)?, []);
    Ok(())
}

/// A guest gives another guest a write of a browser, and neither may see what
/// proves the sign-in. A receipt of the owner's names the write, so the second
/// guest keeps it and says what it lacks. It does not leave the chain out.
#[test]
fn a_write_that_a_voter_named_is_kept_from_a_source_that_is_not_believed() -> Outcome {
    let (mut w, [a, ..]) = world()?;
    let project = w.project;
    let guests = [w.mesh.start("one guest")?, w.mesh.start("another guest")?];
    let [one, other] = guests;
    let all = Statement::Grant(Grant {
        holder: Holder::Node(w.mesh.node(one)?.id()),
        access: Access::Read,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    w.mesh.node_mut(a)?.state(project, all)?;
    let right = w.mesh.grant(a, project, other, "n")?;
    let session = w.mesh.session(a, w.owner, &[(project, note())])?;
    let began = session.statement.header().id();
    let write = w
        .mesh
        .session_write(&session, project, &relaxed("n", "title", b"n")?)?;
    assert_eq!(w.mesh.deliver(a, &write)?, Verdict::Accepted);
    w.mesh.receipt(a, project)?;

    let part = Part::subject(&note(), &Subject::Entity("n".into()));
    for (from, to, part) in [(a, one, Part::Of(Scope::Root)), (one, other, part)] {
        w.mesh.node_mut(to)?.want(project, [part.clone()])?;
        w.mesh.walk_in(from, to, project, 3_000)?;
        // No walk tells the first guest of the other's right, and it gives
        // nothing to who has none. So the other shows it.
        w.mesh.deliver(one, &right)?;
        let waits = Verdict::Pending(Awaiting::Statement(began));
        assert_eq!(verdict(&w, to, &write)?, Some(waits), "{to:?}");
        let lacks = w.mesh.node(to)?.gaps(&project, &part)?;
        assert!(lacks.contains(&Gap::SignIn(began)), "{to:?} {lacks:?}");
    }
    Ok(())
}

/// A guest holds a write of a browser that nothing names here. Once a receipt
/// of the owner names it, the write counts for somebody, and the guest says
/// what it lacks to judge it.
#[test]
fn a_write_is_a_gap_once_a_receipt_names_it() -> Outcome {
    let (mut w, [a, ..]) = world()?;
    let project = w.project;
    let guest = w.mesh.start("guest")?;
    let all = Statement::Grant(Grant {
        holder: Holder::Node(w.mesh.node(guest)?.id()),
        access: Access::Read,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    w.mesh.node_mut(a)?.state(project, all)?;
    let part = Part::Of(Scope::Root);
    w.mesh.node_mut(guest)?.want(project, [part.clone()])?;
    w.mesh.walk_in(a, guest, project, 3_000)?;
    let session = w.mesh.session(a, w.owner, &[(project, note())])?;
    let began = session.statement.header().id();
    let write = w
        .mesh
        .session_write(&session, project, &relaxed("n", "title", b"n")?)?;
    for who in [a, guest] {
        w.mesh.deliver(who, &write)?;
    }
    assert_eq!(w.mesh.node(guest)?.gaps(&project, &part)?, []);
    let receipt = w.mesh.receipt(a, project)?;
    w.mesh.deliver(guest, &receipt)?;
    let lacks = w.mesh.node(guest)?.gaps(&project, &part)?;
    assert!(lacks.contains(&Gap::SignIn(began)), "{lacks:?}");
    Ok(())
}

/// A guest that is no node of the owner gives a write of a browser and what
/// proves its sign-in. The session lets its key write, so the write is taken
/// and counts. It is not left out as one of a signer without a right.
#[test]
fn a_guest_gives_another_what_counts_by_its_sign_in() -> Outcome {
    let (mut w, [a, ..]) = world()?;
    let home = Root::Principal(w.owner);
    w.mesh.raise(a, home, &[(&*note().package, 1)])?;
    let guests = [w.mesh.start("one guest")?, w.mesh.start("another guest")?];
    let [one, other] = guests;
    w.mesh.grant(a, home, one, "n")?;
    let right = w.mesh.grant(a, home, other, "n")?;
    let session = w.mesh.session(a, w.owner, &[(home, note())])?;
    let first = w
        .mesh
        .session_write(&session, home, &relaxed("n", "title", b"1")?)?;
    assert_eq!(w.mesh.deliver(a, &first)?, Verdict::Accepted);

    let part = Part::subject(&note(), &Subject::Entity("n".into()));
    for guest in guests {
        w.mesh.node_mut(guest)?.want(home, [part.clone()])?;
        w.mesh.walk_in(a, guest, home, 3_000)?;
    }
    w.mesh.deliver(one, &right)?;
    let second = w
        .mesh
        .session_write(&session, home, &relaxed("n", "title", b"2")?)?;
    assert_eq!(w.mesh.deliver(a, &second)?, Verdict::Accepted);
    w.mesh.walk_in(a, one, home, 3_000)?;
    w.mesh.walk_in(one, other, home, 3_000)?;
    assert_eq!(verdict(&w, other, &second)?, Some(Verdict::Accepted));
    assert_eq!(w.mesh.node(other)?.gaps(&home, &part)?, []);
    Ok(())
}

/// An owner says whose account it is, and names a person with nodes of their
/// own. A walker is given the person's founding too, since those nodes may end
/// what the person signs in for.
#[test]
fn a_login_comes_with_the_founding_of_its_person() -> Outcome {
    let (mut w, [a, _, c]) = world()?;
    let home = Root::Principal(w.owner);
    let away = w.mesh.start("away")?;
    let (person, founding) = w.mesh.found_principal(away, &[(away, EVERY_ROLE)])?;
    let login = Statement::Login(Login {
        principal: person,
        issuer: "https://another.example".into(),
        subject: "somebody".into(),
    });
    w.mesh.node_mut(a)?.state(home, login)?;
    // The source does not know the person. A login lets no node hold anything,
    // so who holds the root is known all the same.
    walk(&mut w, a, c, home)?;
    assert_eq!(gaps(&w, c, home)?, []);
    assert_eq!(w.mesh.node(c)?.ready(&home)?.gaps, []);
    assert!(!is_whole(&w, c, &founding.header().id())?);

    w.mesh.deliver(a, &founding)?;
    walk(&mut w, a, c, home)?;
    assert!(is_whole(&w, c, &founding.header().id())?);
    Ok(())
}

/// A grant that is over still says whose the entries are that were confirmed
/// while it stood. So a walk asks for the founding of its holder all the same.
#[test]
fn a_grant_that_is_over_comes_with_the_founding_of_its_holder() -> Outcome {
    let (mut w, [a, _, c]) = world()?;
    let home = Root::Principal(w.owner);
    let away = w.mesh.start("away")?;
    let (person, founding) = w.mesh.found_principal(away, &[(away, EVERY_ROLE)])?;
    let end = w.mesh.now();
    let grant = Statement::Grant(Grant {
        holder: Holder::Principal(person),
        access: Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: Some(end),
    });
    w.mesh.node_mut(a)?.state(home, grant)?;
    // The source does not know the holder yet, so the grant comes alone.
    walk(&mut w, a, c, home)?;
    assert!(!is_whole(&w, c, &founding.header().id())?);

    w.mesh.deliver(a, &founding)?;
    w.mesh.advance(1);
    w.mesh.expire(c)?;
    walk(&mut w, a, c, home)?;
    assert!(is_whole(&w, c, &founding.header().id())?);
    Ok(())
}

/// A key that signed two entries with one number ends its sign-in under every
/// root. That is so where the sign-in reaches nothing, and nothing names the
/// key. A walk brings those two all the same, also from a source that held
/// them before it knew of the sign-in.
#[test]
fn a_fork_of_a_browsers_key_is_given_where_its_sign_in_reaches_nothing() -> Outcome {
    for is_known_first in [true, false] {
        // Here the pages and logins reach every node by themselves.
        let (mut w, [a, b, c]) =
            World::with([("a", EVERY_ROLE), ("b", EVERY_ROLE), ("c", EVERY_ROLE)])?;
        let c = w.mesh.blank_twin(c)?;
        let (home, project) = (Root::Principal(w.owner), w.project);
        w.mesh.raise(b, home, &[(&*note().package, 1)])?;
        let session = w.mesh.session(b, w.owner, &[(home, note())])?;
        let write = w
            .mesh
            .session_write(&session, home, &relaxed("n", "title", b"n")?)?;
        assert_eq!(w.mesh.deliver(b, &write)?, Verdict::Accepted);
        if is_known_first {
            walk(&mut w, b, a, home)?;
        }
        let place = w.mesh.next_place(b, &session.key, project)?;
        let key = w.mesh.session_key(&session)?;
        for title in [b"1", b"2"] {
            let mut change = w.mesh.change(b, w.owner, relaxed("n", "title", title)?)?;
            change.writer = NodeId::of_first_key(&session.key);
            let content = Content::Change(Box::new(change));
            let twin = w.mesh.forge_with_key(&key, b, place, &content)?;
            w.mesh.deliver(a, &twin)?;
        }
        if !is_known_first {
            walk(&mut w, b, a, home)?;
        }
        for root in [home, project] {
            walk(&mut w, a, c, root)?;
        }
        let id = session.statement.header().id();
        let forked = Some(Verdict::NotInForce(Lapse::KeyForked { session: id }));
        for who in [a, c] {
            assert_eq!(verdict(&w, who, &write)?, forked);
        }
        for root in [home, project] {
            assert_eq!(gaps(&w, c, root)?, []);
        }
    }
    Ok(())
}

/// A receipt under the owner's root names an end that lies there too.
#[test]
fn an_end_beside_the_receipt_that_names_it_is_a_gap_until_it_comes() -> Outcome {
    let (mut w, [a, _, c]) = world()?;
    let home = Root::Principal(w.owner);
    w.mesh.raise(a, home, &[(&*note().package, 1)])?;
    let session = w.mesh.session(a, w.owner, &[(home, note())])?;
    let write = w
        .mesh
        .session_write(&session, home, &relaxed("n", "title", b"n")?)?;
    assert_eq!(w.mesh.deliver(a, &write)?, Verdict::Accepted);
    walk(&mut w, a, c, home)?;
    let out = sign_out(&w, &session, home)?;
    w.mesh.deliver(a, &out)?;
    let receipt = w.mesh.receipt(a, home)?;
    w.mesh.deliver(c, &receipt)?;
    let end = out.header().id();
    assert!(gaps(&w, c, home)?.contains(&Gap::Removal(end)));
    walk(&mut w, a, c, home)?;
    assert_eq!(gaps(&w, c, home)?, []);
    Ok(())
}

/// An end need not be a removal. Here the server states the sign-in again,
/// under keys of the provider that the owner withdrew, and a receipt names
/// that statement. A node that lacks it says so.
#[test]
fn a_sign_in_that_is_stated_again_is_a_gap_once_a_receipt_names_it() -> Outcome {
    let (mut w, [a, b, c]) = world()?;
    let home = Root::Principal(w.owner);
    w.mesh.raise(a, home, &[(&*note().package, 1)])?;
    let session = w.mesh.session(a, w.owner, &[(home, note())])?;
    let write = w
        .mesh
        .session_write(&session, home, &relaxed("n", "title", b"n")?)?;
    assert_eq!(w.mesh.deliver(a, &write)?, Verdict::Accepted);
    let Opened::Content(Content::Statement(began)) = session.statement.open()? else {
        return Err("a statement".into());
    };
    let Statement::Session(mut began) = *began else {
        return Err("a session".into());
    };
    let keys = w
        .mesh
        .node(a)?
        .journal()
        .entry(&began.keys)?
        .ok_or("keys")?;
    let Delivery::Full(keys) = keys.delivery() else {
        return Err("the keys are whole".into());
    };
    let Opened::Content(Content::Statement(keys)) = keys.open()? else {
        return Err("a statement".into());
    };
    let old = w.mesh.node_mut(a)?.state(home, *keys)?.header().id();
    let end = Removal::new(Removed::Statement(old), Vec::new()).ok_or("an end")?;
    w.mesh.node_mut(a)?.state(home, Statement::Removal(end))?;
    for to in [b, c] {
        walk(&mut w, a, to, home)?;
        assert_eq!(gaps(&w, to, home)?, []);
    }

    began.keys = old;
    let key = w.mesh.key(a)?;
    let place = w.mesh.next_place(a, &w.mesh.node(a)?.key(), home)?;
    let again = Content::Statement(Box::new(Statement::Session(began)));
    let again = w.mesh.forge_with_key(&key, a, place, &again)?;
    w.mesh.deliver(b, &again)?;
    let receipt = w.mesh.receipt(b, home)?;
    w.mesh.deliver(c, &receipt)?;
    let gap = Gap::Removal(again.header().id());
    assert!(gaps(&w, c, home)?.contains(&gap));
    walk(&mut w, b, c, home)?;
    assert!(!gaps(&w, c, home)?.contains(&gap));
    Ok(())
}

/// A node that wants the note `m` under the owner's root, and copied it once.
fn wants_one_note(w: &mut World, [a, c]: [Who; 2]) -> Outcome<Part> {
    let home = Root::Principal(w.owner);
    w.mesh.raise(a, home, &[(&*note().package, 1)])?;
    let part = Part::subject(&note(), &Subject::Entity("m".into()));
    w.mesh.node_mut(c)?.want(home, [part.clone()])?;
    w.mesh.walk_in(a, c, home, 3_000)?;
    assert_eq!(w.mesh.node(c)?.gaps(&home, &part)?, []);
    Ok(part)
}

/// The owner signs in with a new browser at `at` and writes to the note `id`.
fn write_in_a_browser(w: &mut World, at: Who, id: &str) -> Outcome<Entry> {
    let home = Root::Principal(w.owner);
    let session = w.mesh.session(at, w.owner, &[(home, note())])?;
    let draft = relaxed(id, "title", b"t")?;
    let entry = w.mesh.session_write(&session, home, &draft)?;
    assert_eq!(w.mesh.deliver(at, &entry)?, Verdict::Accepted);
    Ok(entry)
}

/// A header of a browser comes outside a walk, to a node that a receipt tells of
/// that chain and that nothing tells who signs it. A walk says that the header
/// is of another note. So the node is sure of its own.
#[test]
fn a_header_in_a_chain_that_only_a_receipt_names_is_asked_about() -> Outcome {
    let (mut w, [a, _, c]) = world()?;
    let home = Root::Principal(w.owner);
    let part = wants_one_note(&mut w, [a, c])?;
    let other = write_in_a_browser(&mut w, a, "n")?;
    w.mesh.deliver_header(c, &other)?;
    w.mesh.receipt(a, home)?;
    w.mesh.walk_in(a, c, home, 3_000)?;
    assert_eq!(w.mesh.node(c)?.gaps(&home, &part)?, []);
    assert!(!is_whole(&w, c, &other.header().id())?);
    Ok(())
}

/// The node holds a sign-in and a header that its browser signed. The header is
/// a gap while the sign-in stands. Once a voter ended that, no write of the
/// browser counts that no receipt dates, so the chain is left out.
#[test]
fn a_header_of_a_browser_that_is_signed_out_is_left_out() -> Outcome {
    for is_over in [false, true] {
        let (mut w, [a, _, c]) = world()?;
        let home = Root::Principal(w.owner);
        let part = wants_one_note(&mut w, [a, c])?;
        let session = w.mesh.session(a, w.owner, &[(home, note())])?;
        let draft = relaxed("n", "title", b"t")?;
        let written = w.mesh.session_write(&session, home, &draft)?;
        assert_eq!(w.mesh.deliver(a, &written)?, Verdict::Accepted);
        if is_over {
            let id = session.statement.header().id();
            let end = Removal::new(Removed::Statement(id), Vec::new()).ok_or("an end")?;
            w.mesh.node_mut(a)?.state(home, Statement::Removal(end))?;
        }
        for entry in whole_of(&w, a)? {
            if entry == written {
                w.mesh.deliver_header(c, &entry)?;
            } else {
                w.mesh.deliver(c, &entry)?;
            }
        }
        let list = w.mesh.node(c)?.list(home, &part)?;
        let chain = written.header().chain();
        let is_gap = |gap: &Gap| matches!(gap, Gap::Withheld { chain: of, .. } if *of == chain);
        assert_eq!(list.gaps.iter().any(is_gap), !is_over, "{list:?}");
        assert_eq!(list.left_out.contains(&chain), is_over, "{list:?}");
    }
    Ok(())
}

/// The same without a receipt. One browser wrote nothing that the node wants, so
/// no source tells of its chain. The node was handed its header and its sign-in,
/// and the keys of the provider as a header. A walk gives those keys last, for
/// a write of another browser. The first one counts from then on, and the same
/// walk asks about its header.
#[test]
fn a_header_of_a_browser_that_counts_at_the_end_of_a_walk_is_asked_about() -> Outcome {
    let (mut w, [a, _, c]) = world()?;
    let home = Root::Principal(w.owner);
    let part = wants_one_note(&mut w, [a, c])?;
    let other = write_in_a_browser(&mut w, a, "n")?;
    let wanted = write_in_a_browser(&mut w, a, "m")?;
    let held = whole_of(&w, a)?;
    for entry in &held {
        let is_keys = matches!(entry.open()?, Opened::Content(Content::Statement(statement))
            if matches!(*statement, Statement::IssuerKeys(_)));
        if is_keys || *entry == other {
            w.mesh.deliver_header(c, entry)?;
        } else {
            w.mesh.deliver(c, entry)?;
        }
    }
    assert_ne!(verdict(&w, c, &wanted)?, Some(Verdict::Accepted));

    w.mesh.walk_in(a, c, home, 3_000)?;
    assert_eq!(verdict(&w, c, &wanted)?, Some(Verdict::Accepted));
    assert_eq!(w.mesh.node(c)?.gaps(&home, &part)?, []);
    assert!(!is_whole(&w, c, &other.header().id())?);
    Ok(())
}
