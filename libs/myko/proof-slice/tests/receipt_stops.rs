//! What a node says of the chains that its receipts do not cover to their end:
//! at which entry each stops, since when, and what is missing. And what a build
//! makes of entries that the build before it could not read.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    ActsBy, ActsFor, Content, Entry, Grant, Holder, Lending, Link, Opened, Opens, Place, Removal,
    Removed, Scope, Statement, Subject, WallTime,
};
use myko_journal::{Journal as _, Record, Shelf};
use myko_node::{Awaiting, ChainStop, Lapse, Refusal, StoppedBy, Verdict};
use myko_proof_slice::{
    EVERY_ROLE, Outcome, Rewrite, Who, World, edited, garble, head_of, note, relaxed, renew,
};

const YEAR: WallTime = WallTime(1_000_000);

fn stops(w: &World, at: Who) -> Outcome<Vec<ChainStop>> {
    Ok(w.mesh.node(at)?.receipt_stops(&w.project)?)
}

fn only(w: &World, at: Who) -> Outcome<ChainStop> {
    let stops = stops(w, at)?;
    let [stop] = stops.as_slice() else {
        return Err(format!("one chain stops, and not {stops:?}").into());
    };
    Ok(stop.clone())
}

fn stated(w: &World, by: Who, place: Place, statement: Statement) -> Outcome<Entry> {
    w.mesh
        .forge_at(by, place, &Content::Statement(Box::new(statement)))
}

fn after(entry: &Entry) -> Outcome<Place> {
    Ok(Place::Next(
        Link::after(&head_of(entry)?).ok_or("the chain is full")?,
    ))
}

/// A chain stops at an entry held as a header. The answer names the entry, says
/// since when, and how far the receipts came and when. A start moves the first
/// date and not the second. The content ends it.
#[test]
fn a_node_says_where_its_receipts_stop_and_since_when() -> Outcome {
    let (mut w, [a, _, c]) = World::trio()?;
    let project = w.project;
    let early = w.mesh.write(a, project, "x", "f", b"0")?;
    let first = w.mesh.write(a, project, "x", "f", b"1")?;
    let second = w.mesh.write(a, project, "x", "f", b"2")?;
    let third = w.mesh.write(a, project, "x", "f", b"3")?;
    w.mesh.set_now(50);
    w.mesh.deliver(c, &early)?;
    w.mesh.receipt(c, project)?;
    w.mesh.set_now(100);
    w.mesh.deliver(c, &first)?;
    assert_eq!(stops(&w, c)?, Vec::new());
    w.mesh.receipt(c, project)?;
    w.mesh.set_now(200);
    w.mesh.receipt(c, project)?;
    w.mesh.set_now(300);
    w.mesh.deliver_header(c, &second)?;
    w.mesh.set_now(400);
    w.mesh.deliver(c, &third)?;
    let expected = ChainStop {
        chain: second.header().chain(),
        key: w.mesh.node(a)?.key(),
        is_named: true,
        entry: second.header().id(),
        number: second.header().number().ok_or("a number")?,
        by: StoppedBy::Awaiting(Awaiting::Content(second.header().id())),
        since: WallTime(300),
        reached: Some((head_of(&first)?, WallTime(100))),
    };
    assert_eq!(only(&w, c)?, expected);
    // Asking changes nothing.
    assert_eq!(only(&w, c)?, expected);
    w.mesh.receipt(c, project)?;
    w.mesh.set_now(500);
    w.mesh.restart(c)?;
    assert_eq!(
        only(&w, c)?,
        ChainStop {
            since: WallTime(500),
            ..expected
        }
    );
    w.mesh.deliver(c, &second)?;
    assert_eq!(stops(&w, c)?, Vec::new());
    Ok(())
}

/// Each reason has its name, and a statement that waits passes on what it waits
/// for. A chain of a key that nothing names is there as well, and says so.
#[test]
fn a_stop_says_what_is_missing() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let holder = w.mesh.start("holder")?;
    w.join(holder)?;
    let project = w.project;
    let id = |entry: &Entry| entry.header().id();

    // The entry before it is lost.
    let first = w.mesh.write(a, project, "x", "f", b"1")?;
    let lost = w.mesh.write(a, project, "x", "f", b"2")?;
    let late = w.mesh.write(a, project, "x", "f", b"3")?;
    w.mesh.deliver(c, &first)?;
    w.mesh.set_now(100);
    w.mesh.deliver(c, &late)?;
    w.mesh.set_now(200);
    // The node reads its clock at a call that can change it.
    w.mesh.deliver(c, &first)?;
    let stop = only(&w, c)?;
    assert_eq!((stop.entry, stop.since), (id(&late), WallTime(100)));
    assert!(matches!(
        stop.by,
        StoppedBy::Awaiting(Awaiting::Predecessor { .. })
    ));
    w.mesh.deliver(c, &lost)?;
    assert_eq!(stops(&w, c)?, Vec::new());

    // Nothing names the writer, since its statement is lost.
    let acts = w.mesh.acts_for(b, project, holder, YEAR)?;
    let write = w
        .mesh
        .write_under(holder, &acts, project, &relaxed("x", "f", b"h")?)?;
    w.mesh.deliver(c, &write)?;
    let stop = only(&w, c)?;
    assert_eq!((stop.entry, stop.is_named), (id(&write), false));
    assert_eq!(stop.by, StoppedBy::Awaiting(Awaiting::Statement(id(&acts))));
    assert_eq!(stop.reached, None);
    w.mesh.deliver(c, &acts)?;
    assert_eq!(stops(&w, c)?, Vec::new());

    // A form that this build does not read, and garbage, which stops nothing.
    let change = w.mesh.change(a, w.owner, relaxed("x", "f", b"4")?)?;
    let plain = w
        .mesh
        .forge_at(a, after(&late)?, &Content::Change(Box::new(change)))?;
    let forms: [(Rewrite, bool); 2] = [(garble, true), (renew, false)];
    for (edit, is_garbage) in forms {
        let disk = w.mesh.snapshot(c)?;
        let entry = edited(&plain, &w.mesh.key(a)?, edit)?;
        w.mesh.deliver(c, &entry)?;
        if is_garbage {
            assert_eq!(stops(&w, c)?, Vec::new());
        } else {
            let stop = only(&w, c)?;
            let StoppedBy::Awaiting(Awaiting::Reader(form)) = &stop.by else {
                return Err(format!("it waits for a reader: {stop:?}").into());
            };
            assert_eq!(form, "myko/change/6 with algorithm blake4");
            assert_eq!(stop.entry, id(&entry));
        }
        w.mesh.roll_back(c, disk)?;
    }

    // A fork.
    let change = w.mesh.change(a, w.owner, relaxed("x", "f", b"twin")?)?;
    let twin = w
        .mesh
        .forge_at(a, after(&first)?, &Content::Change(Box::new(change)))?;
    w.mesh.deliver(c, &twin)?;
    let stop = only(&w, c)?;
    assert!(matches!(stop.by, StoppedBy::Fork(_)));
    assert!([id(&twin), id(&lost)].contains(&stop.entry));
    Ok(())
}

/// A write names a removal that has no place in its chain yet. What it removes
/// is refused for good, so nothing that arrives permits the write or the
/// removal. The receipt covers the write, and neither stops a chain.
#[test]
fn a_right_that_is_refused_for_good_waits_for_no_place() -> Outcome {
    let (mut w, [a, _, c]) = World::trio()?;
    let stranger = w.mesh.start("stranger")?;
    w.join(stranger)?;
    let project = w.project;
    let (principal, _) = w
        .mesh
        .found_principal(stranger, &[(stranger, EVERY_ROLE)])?;
    let misplaced = stated(
        &w,
        stranger,
        Place::First {
            key: w.mesh.node(stranger)?.key(),
            opens: Opens::Under(project),
        },
        Statement::ActsFor(ActsFor {
            node: w.mesh.node(stranger)?.id(),
            principal,
            not_before: None,
            not_after: None,
        }),
    )?;
    // A grant names the key, so the chain is in the receipts.
    let naming = w.mesh.grant(a, project, stranger, "note")?;
    let lost = w.mesh.write(a, project, "x", "f", b"lost")?;
    let removal = Removal::new(Removed::Statement(misplaced.header().id()), Vec::new())
        .ok_or("a removal names each chain once")?;
    let removal = stated(&w, a, after(&lost)?, Statement::Removal(removal))?;
    let mut change = w
        .mesh
        .change(stranger, w.owner, relaxed("x", "f", b"no")?)?;
    change.by = ActsBy::Statement(removal.header().id());
    let change = Content::Change(Box::new(change));
    let write = w.mesh.forge_at(stranger, after(&misplaced)?, &change)?;
    for entry in [&naming, &misplaced, &removal, &write] {
        w.mesh.deliver(c, entry)?;
    }
    assert_eq!(stops(&w, c)?, Vec::new());
    let receipt = w.mesh.receipt(c, project)?;
    let Opened::Content(Content::Receipt(receipt)) = receipt.open()? else {
        return Err("a receipt".into());
    };
    assert!(receipt.heads().contains(&head_of(&write)?));
    Ok(())
}

/// A statement is signed by a voter of any list, and a list to come may name
/// the signer. So one from somebody who is on none stops the receipts of its
/// chain, until a list names that node. Nobody else's chain waits for it.
#[test]
fn a_statement_of_somebody_on_no_list_waits_for_a_list() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let stranger = w.mesh.start("stranger")?;
    w.join(stranger)?;
    let project = w.project;
    let first = Place::First {
        key: w.mesh.node(stranger)?.key(),
        opens: Opens::Under(project),
    };
    let grant = stated(
        &w,
        stranger,
        first,
        Statement::Grant(Grant {
            holder: Holder::Node(w.mesh.node(stranger)?.id()),
            access: myko_entry::Access::Write,
            scope: Scope::Subject {
                ty: note(),
                subject: Subject::Entity("x".into()),
            },
            not_before: None,
            not_after: None,
        }),
    )?;
    let naming = w.mesh.grant(a, project, stranger, "note")?;
    for entry in [&naming, &grant] {
        w.mesh.deliver(c, entry)?;
    }
    let stop = only(&w, c)?;
    assert_eq!(stop.entry, grant.header().id());
    assert_eq!(stop.by, StoppedBy::Refused(Refusal::NotTheirStatement));
    let heads = |receipt: &Entry| -> Outcome<Vec<_>> {
        let Opened::Content(Content::Receipt(receipt)) = receipt.open()? else {
            return Err("a receipt".into());
        };
        Ok(receipt.heads().to_vec())
    };
    let receipt = heads(&w.mesh.receipt(c, project)?)?;
    assert!(receipt.contains(&head_of(&naming)?));
    assert!(!receipt.contains(&head_of(&grant)?));
    let nodes = [
        (a, EVERY_ROLE),
        (b, EVERY_ROLE),
        (c, EVERY_ROLE),
        (stranger, EVERY_ROLE),
    ];
    w.mesh.change_list(a, w.owner, &nodes, &[b, c, stranger])?;
    assert_eq!(stops(&w, c)?, Vec::new());
    let receipt = heads(&w.mesh.receipt(c, project)?)?;
    assert!(receipt.contains(&head_of(&grant)?));
    Ok(())
}

/// A write under a lending that nobody accepted, and one under a lending whose
/// lender this node does not know.
#[test]
fn a_stop_follows_a_statement_to_what_that_waits_for() -> Outcome {
    let (mut w, [a, _, c]) = World::trio()?;
    let lender = w.mesh.start("lender")?;
    w.join(lender)?;
    let project = w.project;
    let (principal, founding) = w.mesh.found_principal(lender, &[(lender, EVERY_ROLE)])?;
    let lending = stated(
        &w,
        lender,
        Place::First {
            key: w.mesh.node(lender)?.key(),
            opens: Opens::Under(project),
        },
        Statement::Lending(Lending {
            lender: principal,
            node: w.mesh.node(lender)?.id(),
            borrower: w.owner,
            not_before: None,
            not_after: None,
        }),
    )?;
    let mut change = w
        .mesh
        .change(lender, w.owner, relaxed("x", "f", b"lent")?)?;
    change.by = ActsBy::Statement(lending.header().id());
    let write = w
        .mesh
        .forge_at(lender, after(&lending)?, &Content::Change(Box::new(change)))?;
    // A grant names the key, so the chain is in the receipts.
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(w.mesh.node(lender)?.id()),
        access: myko_entry::Access::Write,
        scope: Scope::Subject {
            ty: note(),
            subject: Subject::Entity("y".into()),
        },
        not_before: None,
        not_after: None,
    });
    let grant = w.mesh.node_mut(a)?.state(project, grant)?;
    for entry in [&grant, &lending, &write] {
        w.mesh.deliver(c, entry)?;
    }
    let stop = only(&w, c)?;
    assert_eq!(stop.entry, lending.header().id());
    assert_eq!(
        stop.by,
        StoppedBy::Awaiting(Awaiting::Founding(myko_entry::Root::Principal(principal)))
    );
    // The lender is known now, and the lending is judged. The write waits.
    w.mesh.deliver(c, &founding)?;
    let stop = only(&w, c)?;
    assert_eq!(stop.entry, write.header().id());
    assert_eq!(stop.by, StoppedBy::Acceptance(lending.header().id()));
    assert!(stop.is_named);
    for who in [a, c] {
        w.mesh.deliver(who, &founding)?;
        w.mesh.deliver(who, &lending)?;
    }
    let accepted = w.mesh.accept_lending(a, &lending)?;
    w.mesh.deliver(c, &accepted)?;
    assert_eq!(stops(&w, c)?, Vec::new());
    Ok(())
}

/// Sets the tag that says what a removal removes. It follows the kind text.
fn set_tag(content: &mut [u8], tag: u8) {
    let kind = "myko/removal/1".len().saturating_add(8);
    if let Some(at) = content.get_mut(kind) {
        *at = tag;
    }
}

/// A form of a known kind that an older build stored unread is judged by the
/// build that reads it, with what comes after it. Until then the older build
/// holds its chain, passes on the same bytes, and vouches for nothing past it.
#[test]
fn a_form_that_an_older_build_could_not_read_is_judged_after_an_upgrade() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let holder = w.mesh.start("holder")?;
    w.join(holder)?;
    let project = w.project;
    let acts = w.mesh.acts_for(a, project, holder, YEAR)?;
    let write = w
        .mesh
        .write_under(holder, &acts, project, &relaxed("x", "f", b"h")?)?;
    let removal =
        Removal::new(Removed::Statement(acts.header().id()), Vec::new()).ok_or("a removal")?;
    let removal = w
        .mesh
        .node_mut(a)?
        .state(project, Statement::Removal(removal))?;

    // This build plays the older one with forms that it does not read.
    let mut left = Shelf::Held;
    let forms: [(Rewrite, &str); 2] = [
        (renew, "algorithm blake4"),
        (|content| set_tag(content, 9), "removal tag 9"),
    ];
    for (edit, form) in forms {
        let unread = edited(&removal, &w.mesh.key(a)?, edit)?;
        let disk = w.mesh.snapshot(c)?;
        for entry in [&acts, &write, &unread] {
            w.mesh.deliver(c, entry)?;
        }
        let id = unread.header().id();
        let stands = w.mesh.node(c)?.standing_of(&id).ok_or("kept")?;
        assert_eq!(
            stands.verdict,
            Verdict::Pending(Awaiting::Reader(format!("myko/removal/1 with {form}")))
        );
        let kept = w.mesh.node(c)?.journal().entry(&id)?.ok_or("kept")?;
        assert_eq!(
            kept.delivery().encode(),
            myko_entry::Delivery::Full(unread).encode()
        );
        left = kept.shelf;
        assert_eq!(only(&w, c)?.entry, id);
        // It may be a removal, so the write under the statement is for now, and
        // a receipt that covers the write names it.
        let stands = w
            .mesh
            .node(c)?
            .standing_of(&write.header().id())
            .ok_or("kept")?;
        assert!(stands.provisional);
        assert_eq!(stands.lacks, Some(id));
        let receipt = w.mesh.receipt(c, project)?;
        let Opened::Content(Content::Receipt(receipt)) = receipt.open()? else {
            return Err("a receipt".into());
        };
        assert_eq!(receipt.removals(), [id]);
        assert_eq!(
            receipt.head_in(&write.header().chain()),
            Some(&head_of(&write)?)
        );
        w.mesh.roll_back(c, disk)?;
    }

    // The same history with a form that this build reads, on the shelves that
    // the older build left.
    for entry in [&acts, &write, &removal] {
        w.mesh.deliver(c, entry)?;
    }
    let mut disk = w.mesh.snapshot(c)?;
    let old: Vec<Record> = disk
        .records()
        .filter_map(|record| {
            let id = record.header().id();
            let shelf = if id == removal.header().id() {
                left
            } else if id == write.header().id() {
                Shelf::Accepted
            } else {
                return None;
            };
            Some(Record::new(record.durable().clone(), shelf))
        })
        .collect();
    assert_eq!(old.len(), 2);
    disk.commit(old)?;
    w.mesh.roll_back(c, disk)?;
    let verdict = |w: &World, entry: &Entry| -> Outcome<Verdict> {
        let node = w.mesh.node(c)?;
        Ok(node
            .standing_of(&entry.header().id())
            .ok_or("kept")?
            .verdict)
    };
    assert_eq!(verdict(&w, &removal)?, Verdict::Accepted);
    assert!(matches!(
        verdict(&w, &write)?,
        Verdict::NotInForce(Lapse::Removed { .. })
    ));
    assert_eq!(stops(&w, c)?, Vec::new());
    let receipt = w.mesh.receipt(c, project)?;
    let Opened::Content(Content::Receipt(receipt)) = receipt.open()? else {
        return Err("a receipt".into());
    };
    assert!(receipt.removals().contains(&removal.header().id()));
    w.mesh.deliver(b, &acts)?;
    Ok(())
}
