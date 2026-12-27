//! One test for each rule a node applies to a statement, and to a write
//! that rests on one. Each test fails when its rule is broken. The README
//! lists them with the rule each one holds.
//!
//! A refused entry is held and keeps its place. An entry signed without its
//! node's own checks is placed after the last one that node signed or holds.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    Access, ActsBy, ActsFor, Content, EntityRef, Entry, EntryId, Grant, Holder, Lending,
    LendingAccepted, Link, ListVersion, NodeKey, Opens, Place, PrincipalId, Receipt, Removal,
    Removed, Root, Scope, Statement, Subject, TypeName, WallTime,
};
use myko_journal::{Journal as _, Shelf};
use myko_node::{Awaiting, Draft, Lapse, Missing, Refusal, Verdict, WriteError};
use myko_proof_slice::{EVERY_ROLE, Mesh, Outcome, Who, World, head_of, note, relaxed};

/// A world of three designated nodes and a guest that holds the foundings.
fn with_guest() -> Outcome<(World, [Who; 3], Who)> {
    let (mut w, nodes) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    Ok((w, nodes, guest))
}

fn one(entity: &str) -> Scope {
    Scope::Subject {
        ty: note(),
        subject: Subject::Entity(entity.into()),
    }
}

fn grant_to(w: &World, node: Who, access: Access, scope: Scope) -> Outcome<Statement> {
    Ok(Statement::Grant(Grant {
        holder: Holder::Node(w.mesh.node(node)?.id()),
        access,
        scope,
        not_before: None,
        not_after: None,
    }))
}

fn state(mesh: &mut Mesh, by: Who, root: Root, statement: Statement) -> Outcome<Entry> {
    Ok(mesh.node_mut(by)?.state(root, statement)?)
}

/// A statement signed with `by`'s key without `by`'s own checks.
fn forged(w: &World, by: Who, root: Root, statement: Statement) -> Outcome<Entry> {
    w.mesh
        .forge_content(by, root, &Content::Statement(Box::new(statement)))
}

/// A write `by` signs for `made_for`, naming `statement`, without `by`'s
/// own checks.
fn under(
    w: &World,
    by: Who,
    made_for: PrincipalId,
    statement: EntryId,
    root: Root,
    draft: Draft,
) -> Outcome<Entry> {
    let mut change = w.mesh.change(by, made_for, draft)?;
    change.by = ActsBy::Statement(statement);
    w.mesh
        .forge_content(by, root, &Content::Change(Box::new(change)))
}

fn refused_to_write<T: std::fmt::Debug>(
    attempt: Result<T, WriteError>,
    verdict: &Verdict,
) -> Outcome {
    match attempt {
        Err(WriteError::NotAccepted(found)) if found == *verdict => Ok(()),
        other => {
            Err(format!("expected a refusal to write with {verdict:?}, found {other:?}").into())
        }
    }
}

fn removal_of(statement: &Entry, last: &[&Entry]) -> Outcome<Statement> {
    let heads = last
        .iter()
        .map(|entry| head_of(entry))
        .collect::<Outcome<Vec<_>>>()?;
    Ok(Statement::Removal(
        Removal::new(Removed::Statement(statement.header().id()), heads)
            .ok_or("a removal names each chain once")?,
    ))
}

/// A receipt signed with `by`'s key at a time the case sets.
fn receipt_at(w: &World, by: Who, heads: &[&Entry], time: u64) -> Outcome<Entry> {
    let heads = heads
        .iter()
        .map(|entry| head_of(entry))
        .collect::<Outcome<Vec<_>>>()?;
    let receipt = Receipt::new(
        w.owner,
        ListVersion::FIRST,
        w.mesh.node(by)?.id(),
        heads,
        WallTime(time),
    )
    .ok_or("a receipt names each chain once")?;
    w.mesh
        .forge_content(by, w.project, &Content::Receipt(receipt))
}

#[test]
fn a_statement_for_an_owner_is_signed_by_one_of_its_designated_nodes() -> Outcome {
    let (mut w, [granter, peer, _], guest) = with_guest()?;
    let acts = Statement::ActsFor(ActsFor {
        node: w.mesh.node(guest)?.id(),
        principal: w.owner,
        not_before: None,
        not_after: None,
    });
    let grant = grant_to(&w, guest, Access::Write, Scope::Root)?;
    for statement in [acts, grant] {
        let own = forged(&w, guest, w.project, statement.clone())?;
        assert_eq!(
            w.mesh.deliver(peer, &own)?,
            Verdict::Refused(Refusal::NotTheirStatement)
        );
        refused_to_write(
            w.mesh.node_mut(guest)?.state(w.project, statement.clone()),
            &Verdict::Refused(Refusal::NotTheirStatement),
        )?;
        let stated = state(&mut w.mesh, granter, w.project, statement)?;
        assert_eq!(w.mesh.deliver(peer, &stated)?, Verdict::Accepted);
    }
    assert!(w.mesh.node(guest)?.journal().set_aside()?.is_empty());
    Ok(())
}

#[test]
fn an_acts_for_statement_names_the_owner_of_the_root_it_sits_under() -> Outcome {
    let (mut w, [granter, peer, _], guest) = with_guest()?;
    let (other, _) = w.mesh.found_principal(granter, &[(granter, EVERY_ROLE)])?;
    let acts = Statement::ActsFor(ActsFor {
        node: w.mesh.node(guest)?.id(),
        principal: other,
        not_before: None,
        not_after: None,
    });
    let misplaced = forged(&w, granter, w.project, acts.clone())?;
    assert_eq!(
        w.mesh.deliver(peer, &misplaced)?,
        Verdict::Refused(Refusal::Misplaced)
    );
    refused_to_write(
        w.mesh.node_mut(granter)?.state(w.project, acts),
        &Verdict::Refused(Refusal::Misplaced),
    )
}

/// A lender's node, another node of the lender, and a borrower with one node
/// of its own. Every node holds every founding.
struct Loan {
    w: World,
    lent: Who,
    other: Who,
    borrower_node: Who,
    borrower: PrincipalId,
    borrower_founding: Entry,
}

fn loan() -> Outcome<Loan> {
    let (mut w, [lent, other]) = World::pair()?;
    let borrower_node = w.mesh.start("borrower")?;
    w.join(borrower_node)?;
    let (borrower, borrower_founding) = w
        .mesh
        .found_principal(borrower_node, &[(borrower_node, EVERY_ROLE)])?;
    for node in [lent, other] {
        assert_eq!(w.mesh.deliver(node, &borrower_founding)?, Verdict::Accepted);
    }
    Ok(Loan {
        w,
        lent,
        other,
        borrower_node,
        borrower,
        borrower_founding,
    })
}

/// A principal's own root names no level, so its owner decides one before
/// anybody writes a note there.
fn notes_at_1(w: &mut World, by: Who, root: Root, holders: &[Who]) -> Outcome {
    let decided = w.mesh.raise(by, root, &[(&note().package, 1)])?;
    for node in holders {
        assert_eq!(w.mesh.deliver(*node, &decided)?, Verdict::Accepted);
    }
    Ok(())
}

#[test]
fn a_lending_is_its_lenders_statement_about_its_own_node_and_sits_under_the_borrower() -> Outcome {
    let Loan {
        mut w,
        lent,
        other,
        borrower,
        borrower_founding,
        ..
    } = loan()?;
    let stranger = w.mesh.start("stranger")?;
    w.join(stranger)?;
    assert_eq!(
        w.mesh.deliver(stranger, &borrower_founding)?,
        Verdict::Accepted
    );
    let under_borrower = Root::Principal(borrower);
    let lending = |w: &World, node: Who| -> Outcome<Statement> {
        Ok(Statement::Lending(Lending {
            lender: w.owner,
            node: w.mesh.node(node)?.id(),
            borrower,
            not_before: None,
            not_after: None,
        }))
    };

    let misplaced = forged(&w, lent, w.project, lending(&w, lent)?)?;
    assert_eq!(
        w.mesh.deliver(other, &misplaced)?,
        Verdict::Refused(Refusal::Misplaced)
    );
    let not_the_lender = forged(&w, stranger, under_borrower, lending(&w, lent)?)?;
    // Nobody asked for an offer that no node of the lender signed. So it is not
    // kept, and what becomes of it does not tell that the lender is known.
    assert_eq!(
        w.mesh.deliver(other, &not_the_lender)?,
        Verdict::NotCopied(Root::Principal(w.owner))
    );
    let not_its_node = forged(&w, lent, under_borrower, lending(&w, stranger)?)?;
    // The lent node keeps what its key signed, so its next entry follows.
    w.mesh.deliver(lent, &not_its_node)?;
    assert_eq!(
        w.mesh.deliver(other, &not_its_node)?,
        Verdict::Refused(Refusal::NotTheirNode)
    );

    // The control: the same statement about the lender's own node, signed
    // by it under the borrower.
    let offer = w.mesh.lend(lent, borrower)?;
    assert_eq!(w.mesh.deliver(other, &offer)?, Verdict::Accepted);

    // A node that does not hold the lender's founding cannot tell whose offer
    // it is, and keeps nothing of it. It takes it once it has the founding.
    let late = w.mesh.start("late")?;
    assert_eq!(w.mesh.deliver(late, &borrower_founding)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.deliver(late, &not_its_node)?,
        Verdict::NotCopied(Root::Principal(w.owner))
    );
    // The first entry of that chain was not kept, so nothing tells whose it is.
    assert_eq!(
        w.mesh.deliver(late, &offer)?,
        Verdict::Refused(Refusal::UnknownChain(offer.header().chain()))
    );
    w.join(late)?;
    w.mesh.deliver(late, &not_its_node)?;
    assert_eq!(w.mesh.deliver(late, &offer)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(late, &offer)?, Some(Shelf::Accepted));
    Ok(())
}

#[test]
fn only_a_node_of_the_borrower_accepts_and_only_a_lending_it_holds() -> Outcome {
    let Loan {
        mut w,
        lent,
        other,
        borrower_node,
        borrower,
        borrower_founding,
    } = loan()?;
    let offer = w.mesh.lend(lent, borrower)?;
    for node in [other, borrower_node] {
        assert_eq!(w.mesh.deliver(node, &offer)?, Verdict::Accepted);
    }

    // The lender cannot write the borrower's half.
    let self_accepted = w.mesh.accept_lending(lent, &offer)?;
    for node in [other, borrower_node] {
        assert_eq!(
            w.mesh.deliver(node, &self_accepted)?,
            Verdict::Refused(Refusal::NotTheirStatement)
        );
    }

    // The borrower accepts a lending, and nothing else: no entry that is
    // not a statement, and no other kind of statement.
    let own_grant = grant_to(&w, lent, Access::Write, Scope::Root)?;
    let own_grant = state(
        &mut w.mesh,
        borrower_node,
        Root::Principal(borrower),
        own_grant,
    )?;
    for not_a_lending in [&borrower_founding, &own_grant] {
        refused_to_write(
            w.mesh.node_mut(borrower_node)?.state(
                Root::Principal(borrower),
                Statement::LendingAccepted(LendingAccepted {
                    lending: not_a_lending.header().id(),
                }),
            ),
            &Verdict::Refused(Refusal::NotAStatement),
        )?;
    }

    // An acceptance that arrives before the lending waits for it.
    let acceptance = w.mesh.accept_lending(borrower_node, &offer)?;
    let late = w.mesh.start("late")?;
    w.join(late)?;
    for entry in [&borrower_founding, &own_grant] {
        assert_eq!(w.mesh.deliver(late, entry)?, Verdict::Accepted);
    }
    assert_eq!(
        w.mesh.deliver(late, &acceptance)?,
        Verdict::Pending(Awaiting::Statement(offer.header().id()))
    );
    assert_eq!(w.mesh.deliver(late, &offer)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(late, &acceptance)?, Some(Shelf::Accepted));
    for entry in [&own_grant, &acceptance] {
        assert_eq!(w.mesh.deliver(other, entry)?, Verdict::Accepted);
    }
    Ok(())
}

#[test]
fn an_acceptance_of_one_lending_does_not_stand_for_another() -> Outcome {
    let Loan {
        mut w,
        lent,
        other,
        borrower_node,
        borrower,
        ..
    } = loan()?;
    let under_borrower = Root::Principal(borrower);
    notes_at_1(&mut w, borrower_node, under_borrower, &[lent, other])?;
    let accepted = w.mesh.lend(lent, borrower)?;
    let open = w.mesh.lend(lent, borrower)?;
    for offer in [&accepted, &open] {
        assert_eq!(w.mesh.deliver(borrower_node, offer)?, Verdict::Accepted);
        assert_eq!(w.mesh.deliver(other, offer)?, Verdict::Accepted);
    }
    let acceptance = w.mesh.accept_lending(borrower_node, &accepted)?;
    assert_eq!(w.mesh.deliver(other, &acceptance)?, Verdict::Accepted);

    let draft = relaxed("note", "title", b"lent")?;
    let unaccepted = under(
        &w,
        lent,
        borrower,
        open.header().id(),
        under_borrower,
        draft.clone(),
    )?;
    assert_eq!(
        w.mesh.deliver(other, &unaccepted)?,
        Verdict::Refused(Refusal::NoAcceptance)
    );
    // The lent node's own checks give the same two answers.
    w.mesh.deliver(lent, &unaccepted)?;
    refused_to_write(
        w.mesh
            .node_mut(lent)?
            .write_under(under_borrower, open.header().id(), draft.clone()),
        &Verdict::Refused(Refusal::NoAcceptance),
    )?;
    assert_eq!(w.mesh.deliver(lent, &acceptance)?, Verdict::Accepted);
    let stands =
        w.mesh
            .node_mut(lent)?
            .write_under(under_borrower, accepted.header().id(), draft)?;
    assert_eq!(w.mesh.deliver(other, &stands)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_write_waits_for_the_statement_it_names() -> Outcome {
    let (mut w, [granter, peer, _], guest) = with_guest()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &relaxed("note", "t", b"x")?)?;
    assert_eq!(
        w.mesh.deliver(peer, &write)?,
        Verdict::Pending(Awaiting::Statement(grant.header().id()))
    );
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Quarantined));
    assert_eq!(w.mesh.deliver(peer, &grant)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Accepted));
    Ok(())
}

#[test]
fn a_statement_lets_only_the_node_and_the_principal_it_names_act() -> Outcome {
    let (mut w, [granter, peer, _], guest) = with_guest()?;
    let second = w.mesh.start("second guest")?;
    w.join(second)?;
    let (other, other_founding) = w.mesh.found_principal(granter, &[(granter, EVERY_ROLE)])?;
    assert_eq!(w.mesh.deliver(peer, &other_founding)?, Verdict::Accepted);
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let acts = w
        .mesh
        .acts_for(granter, w.project, guest, WallTime(u64::MAX))?;
    let draft = relaxed("note", "t", b"x")?;
    for statement in [&grant, &acts] {
        assert_eq!(w.mesh.deliver(peer, statement)?, Verdict::Accepted);
        let id = statement.header().id();
        let another_node = under(&w, second, w.owner, id, w.project, draft.clone())?;
        let another_principal = under(&w, guest, other, id, w.project, draft.clone())?;
        for wrong in [another_node, another_principal] {
            assert_eq!(
                w.mesh.deliver(peer, &wrong)?,
                Verdict::Refused(Refusal::NotTheStatedActor)
            );
        }
    }
    let named = under(&w, guest, w.owner, grant.header().id(), w.project, draft)?;
    assert_eq!(w.mesh.deliver(peer, &named)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_write_under_a_standing_grant_stays_inside_it() -> Outcome {
    let (mut w, [granter, peer, _], guest) = with_guest()?;
    let task = TypeName::new(&note().package, "Task", 1);
    let note_draft = relaxed("note", "t", b"x")?;
    let other_entity = relaxed("other", "t", b"x")?;
    let mut other_type = note_draft.clone();
    other_type.ty = task.clone();
    let edge = |ty: &TypeName| Draft {
        ty: ty.clone(),
        subject: Subject::Edge {
            from: EntityRef {
                ty: note(),
                id: "note".into(),
            },
            to: EntityRef {
                ty: note(),
                id: "other".into(),
            },
        },
        ..note_draft.clone()
    };

    // Each grant with the writes it does not cover, and one it does.
    let cases: [(Access, Scope, Vec<Draft>, Draft); 4] = [
        (
            Access::Write,
            one("note"),
            vec![other_entity.clone(), other_type.clone(), edge(&note())],
            note_draft.clone(),
        ),
        (
            Access::Write,
            Scope::Type(note()),
            vec![other_type.clone(), edge(&task)],
            edge(&note()),
        ),
        (Access::Write, Scope::Root, vec![edge(&note())], other_type),
        (
            Access::Read,
            Scope::Root,
            vec![note_draft.clone()],
            note_draft.clone(),
        ),
    ];
    for (number, (access, scope, beyond, inside)) in cases.into_iter().enumerate() {
        // A guest for each grant, so each chain starts with the write that
        // stands.
        let holder = w.mesh.start(&format!("holder {number}"))?;
        w.join(holder)?;
        let statement = grant_to(&w, holder, access, scope)?;
        let grant = state(&mut w.mesh, granter, w.project, statement)?;
        assert_eq!(w.mesh.deliver(peer, &grant)?, Verdict::Accepted);
        let id = grant.header().id();
        for draft in beyond {
            let write = under(&w, holder, w.owner, id, w.project, draft)?;
            assert_eq!(
                w.mesh.deliver(peer, &write)?,
                Verdict::Refused(Refusal::OutsideGrant)
            );
        }
        let write = under(&w, holder, w.owner, id, w.project, inside)?;
        let expected = if access == Access::Write {
            Verdict::Accepted
        } else {
            Verdict::Refused(Refusal::OutsideGrant)
        };
        assert_eq!(w.mesh.deliver(peer, &write)?, expected);
    }

    // The holder's own checks keep it inside its grant too.
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    w.mesh
        .relay(granter, guest, &grant.header().chain(), None)?;
    assert_eq!(w.mesh.shelf(guest, &grant)?, Some(Shelf::Accepted));
    refused_to_write(
        w.mesh
            .node_mut(guest)?
            .write_under(w.project, grant.header().id(), other_entity),
        &Verdict::Refused(Refusal::OutsideGrant),
    )?;
    let own = w
        .mesh
        .node_mut(guest)?
        .write_under(w.project, grant.header().id(), note_draft)?;
    assert_eq!(w.mesh.deliver(peer, &grant)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(peer, &own)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_write_names_a_statement_that_lets_a_node_act_under_its_root() -> Outcome {
    let (mut w, [granter, peer, _], guest) = with_guest()?;
    let (elsewhere, elsewhere_founding) = w.mesh.found_thing(granter, w.owner, &note())?;
    let elsewhere = Root::Thing(elsewhere);
    let (person, person_founding) = w.mesh.found_principal(granter, &[(granter, EVERY_ROLE)])?;
    for founding in [&elsewhere_founding, &person_founding] {
        assert_eq!(w.mesh.deliver(peer, founding)?, Verdict::Accepted);
    }
    let whole = grant_to(&w, guest, Access::Write, Scope::Root)?;

    let a_write = w.mesh.write(granter, w.project, "note", "t", b"x")?;
    let of_a_principal = w.mesh.grant_type(granter, w.project, person, &note())?;
    let under_another_root = state(&mut w.mesh, granter, elsewhere, whole.clone())?;
    let grant = state(&mut w.mesh, granter, w.project, whole)?;
    let a_removal = state(
        &mut w.mesh,
        granter,
        w.project,
        removal_of(&of_a_principal, &[])?,
    )?;
    for entry in [
        &a_write,
        &of_a_principal,
        &under_another_root,
        &grant,
        &a_removal,
    ] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    let draft = relaxed("note", "t", b"y")?;
    for not_one in [&a_write, &of_a_principal, &under_another_root, &a_removal] {
        let write = under(
            &w,
            guest,
            w.owner,
            not_one.header().id(),
            w.project,
            draft.clone(),
        )?;
        let statement = not_one.header().id();
        let expected = if statement == under_another_root.header().id() {
            Refusal::UnderAnotherRoot { statement }
        } else {
            Refusal::NotAStatement
        };
        assert_eq!(w.mesh.deliver(peer, &write)?, Verdict::Refused(expected));
    }
    let write = under(&w, guest, w.owner, grant.header().id(), w.project, draft)?;
    assert_eq!(w.mesh.deliver(peer, &write)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_writer_under_a_statement_signs_with_the_key_its_id_comes_from() -> Outcome {
    let (mut w, [granter, peer, _], guest) = with_guest()?;
    let thief = w.mesh.start("thief")?;
    w.join(thief)?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    assert_eq!(w.mesh.deliver(peer, &grant)?, Verdict::Accepted);
    // The thief signs with its own key and writes the guest's id.
    let mut change = w.mesh.change(guest, w.owner, relaxed("note", "t", b"x")?)?;
    change.by = ActsBy::Statement(grant.header().id());
    let stolen = w
        .mesh
        .forge_content(thief, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(peer, &stolen)?,
        Verdict::Unjudged(Missing::KeyReplacement)
    );
    assert_eq!(w.mesh.shelf(peer, &stolen)?, Some(Shelf::Quarantined));
    Ok(())
}

#[test]
fn a_change_for_a_principal_that_does_not_own_the_root_rests_on_its_grant() -> Outcome {
    let (mut w, [granter, peer]) = World::pair()?;
    let device = w.mesh.start("device")?;
    let stranger = w.mesh.start("stranger")?;
    w.join(device)?;
    w.join(stranger)?;
    let (person, person_founding) = w.mesh.found_principal(device, &[(device, EVERY_ROLE)])?;
    for node in [granter, peer] {
        assert_eq!(w.mesh.deliver(node, &person_founding)?, Verdict::Accepted);
    }
    let draft = relaxed("note", "t", b"x")?;
    let waiting = Verdict::Pending(Awaiting::Grant(person));

    // With no grant the person's node writes nothing.
    refused_to_write(
        w.mesh
            .node_mut(device)?
            .write_for(w.project, person, draft.clone()),
        &waiting,
    )?;

    // A grant of another type, a grant to read and a grant to a node do not
    // cover it, and a write that names one of them is refused.
    let as_person = |w: &World, by: Who, grant: &Entry| -> Outcome<Entry> {
        let change = w.mesh.change_as(by, person, grant, draft.clone())?;
        w.mesh
            .forge_content(by, w.project, &Content::Change(Box::new(change)))
    };
    let task = TypeName::new(&note().package, "Task", 1);
    let another_type = w.mesh.grant_type(granter, w.project, person, &task)?;
    let to_read = state(
        &mut w.mesh,
        granter,
        w.project,
        Statement::Grant(Grant {
            holder: Holder::Principal(person),
            access: Access::Read,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        }),
    )?;
    let whole = grant_to(&w, device, Access::Write, Scope::Root)?;
    let to_a_node = state(&mut w.mesh, granter, w.project, whole)?;
    for (grant, refusal) in [
        (&another_type, Refusal::OutsideGrant),
        (&to_read, Refusal::OutsideGrant),
        (&to_a_node, Refusal::NotTheStatedActor),
    ] {
        assert_eq!(w.mesh.deliver(peer, grant)?, Verdict::Accepted);
        let write = as_person(&w, device, grant)?;
        assert_eq!(w.mesh.deliver(peer, &write)?, Verdict::Refused(refusal));
    }

    // A write waits for the grant it names, since the two sit in two chains
    // and either may arrive first.
    let grant = w.mesh.grant_type(granter, w.project, person, &note())?;
    let write = as_person(&w, device, &grant)?;
    assert_eq!(
        w.mesh.deliver(peer, &write)?,
        Verdict::Pending(Awaiting::Statement(grant.header().id()))
    );
    assert_eq!(w.mesh.deliver(peer, &grant)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Accepted));

    // A node the person did not designate cannot use the person's grant.
    let not_its_node = as_person(&w, stranger, &grant)?;
    assert_eq!(
        w.mesh.deliver(peer, &not_its_node)?,
        Verdict::Refused(Refusal::NotDesignated)
    );
    Ok(())
}

#[test]
fn a_statement_is_removed_only_by_a_node_of_the_principal_it_speaks_for() -> Outcome {
    let (mut w, [granter, second, third], guest) = with_guest()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    assert_eq!(w.mesh.deliver(second, &grant)?, Verdict::Accepted);

    // The holder of a grant cannot withdraw it, and neither can a stranger.
    let by_the_holder = forged(&w, guest, w.project, removal_of(&grant, &[])?)?;
    assert_eq!(
        w.mesh.deliver(second, &by_the_holder)?,
        Verdict::Refused(Refusal::NotTheirStatement)
    );

    // Any designated node of the owner can, not only the one that signed
    // the grant. Its removal waits where the grant has not arrived.
    let removal = state(&mut w.mesh, second, w.project, removal_of(&grant, &[])?)?;
    assert_eq!(
        w.mesh.deliver(third, &removal)?,
        Verdict::Pending(Awaiting::Statement(grant.header().id()))
    );
    assert_eq!(w.mesh.deliver(third, &grant)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(third, &removal)?, Some(Shelf::Accepted));
    Ok(())
}

#[test]
fn each_half_of_a_lending_is_withdrawn_by_its_own_side() -> Outcome {
    let Loan {
        mut w,
        lent,
        other,
        borrower_node,
        borrower,
        ..
    } = loan()?;
    let under_borrower = Root::Principal(borrower);
    notes_at_1(&mut w, borrower_node, under_borrower, &[lent, other])?;
    let offer = w.mesh.lend(lent, borrower)?;
    assert_eq!(w.mesh.deliver(borrower_node, &offer)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(other, &offer)?, Verdict::Accepted);
    let acceptance = w.mesh.accept_lending(borrower_node, &offer)?;
    assert_eq!(w.mesh.deliver(other, &acceptance)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(lent, &acceptance)?, Verdict::Accepted);
    let draft = relaxed("note", "title", b"lent")?;
    let before =
        w.mesh
            .node_mut(lent)?
            .write_under(under_borrower, offer.header().id(), draft.clone())?;
    assert_eq!(w.mesh.deliver(other, &before)?, Verdict::Accepted);

    // The borrower cannot withdraw the lender's half, nor the lender the
    // borrower's.
    refused_to_write(
        w.mesh
            .node_mut(borrower_node)?
            .state(under_borrower, removal_of(&offer, &[&before])?),
        &Verdict::Refused(Refusal::NotTheirStatement),
    )?;
    refused_to_write(
        w.mesh
            .node_mut(other)?
            .state(under_borrower, removal_of(&acceptance, &[&before])?),
        &Verdict::Refused(Refusal::NotTheirStatement),
    )?;

    // The borrower withdraws its acceptance. What the node wrote up to the
    // named entry stands, and it acts for the borrower no further.
    let withdrawn = state(
        &mut w.mesh,
        borrower_node,
        under_borrower,
        removal_of(&acceptance, &[&before])?,
    )?;
    let after = w
        .mesh
        .act_for(lent, borrower, &offer, under_borrower, &draft)?;
    let lapse = Lapse::Removed {
        statement: acceptance.header().id(),
        removal: withdrawn.header().id(),
    };
    assert_eq!(w.mesh.deliver(other, &withdrawn)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(other, &before)?, Some(Shelf::Accepted));
    assert_eq!(w.mesh.deliver(other, &after)?, Verdict::NotInForce(lapse));
    assert_eq!(w.mesh.deliver(lent, &withdrawn)?, Verdict::Accepted);
    refused_to_write(
        w.mesh.node_mut(lent)?.write_under(
            under_borrower,
            offer.header().id(),
            relaxed("note", "title", b"again")?,
        ),
        &Verdict::NotInForce(lapse),
    )
}

#[test]
fn a_removal_is_never_withdrawn_and_a_key_is_not_retired_by_one() -> Outcome {
    let (mut w, [granter, ..], guest) = with_guest()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let removal = w.mesh.remove(granter, w.project, &grant, &grant)?;
    refused_to_write(
        w.mesh
            .node_mut(granter)?
            .state(w.project, removal_of(&removal, &[])?),
        &Verdict::Refused(Refusal::NotAStatement),
    )?;
    let [_, project_founding] = w.foundings.clone();
    refused_to_write(
        w.mesh
            .node_mut(granter)?
            .state(w.project, removal_of(&project_founding, &[])?),
        &Verdict::Refused(Refusal::NotAStatement),
    )?;

    let key = Statement::NodeKey(NodeKey {
        node: w.mesh.node(granter)?.id(),
        key: w.mesh.node(granter)?.key(),
        endpoint: None,
    });
    let stated = state(&mut w.mesh, granter, w.project, key)?;
    refused_to_write(
        w.mesh
            .node_mut(granter)?
            .state(w.project, removal_of(&stated, &[])?),
        &Verdict::Unjudged(Missing::KeyReplacement),
    )
}

#[test]
fn a_first_key_states_its_own_node_id_and_no_other() -> Outcome {
    let (mut w, [granter, peer, third], guest) = with_guest()?;
    let (guest_id, guest_key) = (w.mesh.node(guest)?.id(), w.mesh.node(guest)?.key());
    let (other_id, other_key) = (w.mesh.node(granter)?.id(), w.mesh.node(granter)?.key());
    let stated = |node, key| {
        Statement::NodeKey(NodeKey {
            node,
            key,
            endpoint: Some("endpoint".into()),
        })
    };
    // Each receiver keeps the statement it cannot judge, so each is handed
    // one.
    for (receiver, wrong) in [
        (peer, stated(other_id, guest_key)),
        (third, stated(guest_id, other_key)),
        // True of the other node, and signed by a key that is not its.
        (granter, stated(other_id, other_key)),
    ] {
        let first = Place::First {
            key: guest_key,
            opens: Opens::Under(w.project),
        };
        let entry = w
            .mesh
            .forge_at(guest, first, &Content::Statement(Box::new(wrong)))?;
        assert_eq!(
            w.mesh.deliver(receiver, &entry)?,
            Verdict::Unjudged(Missing::KeyReplacement)
        );
        assert_eq!(w.mesh.shelf(receiver, &entry)?, Some(Shelf::Quarantined));
    }
    // A node on the owner's list states its own key.
    let own = state(&mut w.mesh, granter, w.project, stated(other_id, other_key))?;
    assert_eq!(w.mesh.deliver(peer, &own)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(granter, &own)?, Some(Shelf::Accepted));
    Ok(())
}

#[test]
fn a_node_key_statement_waits_until_something_accepted_names_its_node() -> Outcome {
    let stated = |w: &World, node: Who| -> Outcome<Statement> {
        Ok(Statement::NodeKey(NodeKey {
            node: w.mesh.node(node)?.id(),
            key: w.mesh.node(node)?.key(),
            endpoint: None,
        }))
    };
    // Each way a statement under the root names a node: it acts for the
    // owner, it holds a grant, it is lent and accepted, or its principal
    // holds a grant.
    for way in 0..4 {
        let (mut w, [granter, peer, _], guest) = with_guest()?;
        let unnamed = Verdict::Pending(Awaiting::Naming(w.mesh.node(guest)?.id()));
        let statement = stated(&w, guest)?;
        // Well formed, and signed by the key it states. That alone lets it
        // into nobody's root.
        refused_to_write(
            w.mesh.node_mut(guest)?.state(w.project, statement.clone()),
            &unnamed,
        )?;
        let early = forged(&w, guest, w.project, statement)?;
        assert_eq!(w.mesh.deliver(peer, &early)?, unnamed);
        assert_eq!(w.mesh.shelf(peer, &early)?, Some(Shelf::Quarantined));

        let (root, naming) = match way {
            0 => (
                w.project,
                vec![
                    w.mesh
                        .acts_for(granter, w.project, guest, WallTime(9_000))?,
                ],
            ),
            1 => (
                w.project,
                vec![w.mesh.grant(granter, w.project, guest, "note")?],
            ),
            2 => {
                // The guest's own principal lends the guest to the owner,
                // under the owner's own root.
                let (_, founding) = w.mesh.found_principal(guest, &[(guest, EVERY_ROLE)])?;
                let lending = w.mesh.lend(guest, w.owner)?;
                w.mesh.deliver(granter, &founding)?;
                w.mesh.deliver(granter, &lending)?;
                let accepted = w.mesh.accept_lending(granter, &lending)?;
                (Root::Principal(w.owner), vec![founding, lending, accepted])
            }
            _ => {
                let (theirs, founding) = w.mesh.found_principal(guest, &[(guest, EVERY_ROLE)])?;
                let grant = w.mesh.grant_type(granter, w.project, theirs, &note())?;
                (w.project, vec![founding, grant])
            }
        };
        for entry in &naming {
            assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted, "way {way}");
        }
        // The statement that waited under that root left quarantine, with
        // no second delivery. A name under one root lets it into no other.
        let waited = w.mesh.shelf(peer, &early)?;
        if root == w.project {
            assert_eq!(waited, Some(Shelf::Accepted), "way {way}");
        } else {
            assert_eq!(waited, Some(Shelf::Quarantined), "way {way}");
            let there = forged(&w, guest, root, stated(&w, guest)?)?;
            assert_eq!(w.mesh.deliver(peer, &there)?, Verdict::Accepted);
        }
    }
    Ok(())
}

#[test]
fn a_removal_cuts_at_the_entry_it_names_and_at_no_other_statement() -> Outcome {
    let (mut w, [granter, peer, _], guest) = with_guest()?;
    let removed = w.mesh.grant(granter, w.project, guest, "note")?;
    let kept = w.mesh.grant(granter, w.project, guest, "note")?;
    let mut writes = Vec::new();
    for (grant, value) in [
        (&removed, b"one"),
        (&removed, b"two"),
        (&kept, b"3.."),
        (&removed, b"4.."),
        (&kept, b"5.."),
    ] {
        writes.push(
            w.mesh
                .write_under(guest, grant, w.project, &relaxed("note", "t", value)?)?,
        );
    }
    let [first, second, under_kept, past, past_under_kept] = writes.as_slice() else {
        return Err("five writes".into());
    };
    for entry in [&removed, &kept].into_iter().chain(&writes) {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }

    // The removal arrives last. In one step the node accepts it and stops
    // showing the write past the entry it names.
    let removal = w.mesh.remove(granter, w.project, &removed, second)?;
    assert_eq!(w.mesh.deliver(peer, &removal)?, Verdict::Accepted);
    for stands in [first, second, under_kept, past_under_kept] {
        assert_eq!(w.mesh.shelf(peer, stands)?, Some(Shelf::Accepted));
    }
    assert_eq!(w.mesh.shelf(peer, past)?, Some(Shelf::Held));
    assert_eq!(
        w.mesh.node(peer)?.verdict_of(&past.header().id())?,
        Some(Verdict::NotInForce(Lapse::Removed {
            statement: removed.header().id(),
            removal: removal.header().id(),
        }))
    );
    Ok(())
}

#[test]
fn nothing_stands_in_a_chain_a_removal_does_not_name() -> Outcome {
    let (mut w, [granter, peer, late], guest) = with_guest()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &relaxed("note", "t", b"x")?)?;
    for entry in [&grant, &write] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    let removal = state(&mut w.mesh, granter, w.project, removal_of(&grant, &[])?)?;
    let lapse = Verdict::NotInForce(Lapse::Removed {
        statement: grant.header().id(),
        removal: removal.header().id(),
    });
    assert_eq!(w.mesh.deliver(peer, &removal)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Held));
    // A node that holds the removal first gives the same answer.
    for entry in [&grant, &removal] {
        assert_eq!(w.mesh.deliver(late, entry)?, Verdict::Accepted);
    }
    assert_eq!(w.mesh.deliver(late, &write)?, lapse);
    assert_eq!(w.mesh.shelf(late, &write)?, Some(Shelf::Held));
    Ok(())
}

#[test]
fn an_entry_stands_for_now_until_the_entry_a_removal_names_arrives() -> Outcome {
    let (mut w, [granter, peer, _], guest) = with_guest()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let mut writes = Vec::new();
    for value in [b"1", b"2", b"3", b"4"] {
        writes.push(
            w.mesh
                .write_under(guest, &grant, w.project, &relaxed("note", "t", value)?)?,
        );
    }
    let [first, second, third, fourth] = writes.as_slice() else {
        return Err("four writes".into());
    };
    let removal = w.mesh.remove(granter, w.project, &grant, third)?;
    for entry in [&grant, &removal] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    // The node does not hold the named entry, so it cannot walk back from
    // it. An entry at or below the named number stands for now.
    for early in [first, second] {
        assert_eq!(w.mesh.deliver(peer, early)?, Verdict::Accepted);
        assert!(w.mesh.node(peer)?.is_provisional(&early.header().id())?);
        assert!(w.mesh.visible(peer, w.project, early)?);
    }
    assert_eq!(w.mesh.deliver(peer, third)?, Verdict::Accepted);
    for stands in [first, second, third] {
        assert_eq!(w.mesh.shelf(peer, stands)?, Some(Shelf::Accepted));
        assert!(!w.mesh.node(peer)?.is_provisional(&stands.header().id())?);
    }
    assert_eq!(
        w.mesh.deliver(peer, fourth)?,
        Verdict::NotInForce(Lapse::Removed {
            statement: grant.header().id(),
            removal: removal.header().id(),
        })
    );
    assert_eq!(w.mesh.shelf(peer, fourth)?, Some(Shelf::Held));
    assert_eq!(w.mesh.audit(peer)?, []);
    Ok(())
}

/// A guest that acts for the owner until 1,000, and one write it made at 400.
fn expiring() -> Outcome<(World, [Who; 3], Who, Entry, Entry)> {
    let (mut w, nodes, guest) = with_guest()?;
    let [granter, ..] = nodes;
    let statement = w
        .mesh
        .acts_for(granter, w.project, guest, WallTime(1_000))?;
    w.mesh.advance(400);
    let write = w
        .mesh
        .write_under(guest, &statement, w.project, &relaxed("note", "t", b"x")?)?;
    Ok((w, nodes, guest, statement, write))
}

const fn expired(statement: &Entry) -> Verdict {
    Verdict::NotInForce(Lapse::Expired {
        statement: statement.header().id(),
    })
}

#[test]
fn an_entry_is_provisional_until_a_trusted_receipt_covers_it() -> Outcome {
    let (mut w, [_, signer, peer], _, statement, write) = expiring()?;
    let id = write.header().id();
    for node in [signer, peer] {
        for entry in [&statement, &write] {
            assert_eq!(w.mesh.deliver(node, entry)?, Verdict::Accepted);
        }
        assert!(w.mesh.node(node)?.is_provisional(&id)?);
    }
    // The signer's own receipt makes the entry final on the signer, and
    // the same receipt makes it final on a node that receives it.
    let receipt = w.mesh.receipt(signer, w.project)?;
    assert!(!w.mesh.node(signer)?.is_provisional(&id)?);
    assert_eq!(w.mesh.deliver(peer, &receipt)?, Verdict::Accepted);
    assert!(!w.mesh.node(peer)?.is_provisional(&id)?);

    w.mesh.advance(1_000_000);
    for node in [signer, peer] {
        w.mesh.node_mut(node)?.expire()?;
        assert_eq!(w.mesh.shelf(node, &write)?, Some(Shelf::Accepted));
    }
    Ok(())
}

#[test]
fn a_provisional_entry_is_held_when_its_statement_expires_first() -> Outcome {
    let (mut w, [_, signer, peer], _, statement, write) = expiring()?;
    for node in [signer, peer] {
        for entry in [&statement, &write] {
            assert_eq!(w.mesh.deliver(node, entry)?, Verdict::Accepted);
        }
    }
    let receipt = w.mesh.receipt(signer, w.project)?;

    // The last moment of the statement is still inside it, for a node that
    // holds the entry and for one that receives it at that moment.
    w.mesh.advance(600);
    w.mesh.node_mut(peer)?.expire()?;
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Accepted));
    assert!(w.mesh.node(peer)?.is_provisional(&write.header().id())?);
    let on_time = w.mesh.start("on time")?;
    w.join(on_time)?;
    for entry in [&statement, &write] {
        assert_eq!(w.mesh.deliver(on_time, entry)?, Verdict::Accepted);
    }
    w.mesh.advance(1);
    w.mesh.node_mut(peer)?.expire()?;
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Held));
    assert!(!w.mesh.node(peer)?.is_provisional(&write.header().id())?);
    assert_eq!(
        w.mesh.node(peer)?.verdict_of(&write.header().id())?,
        Some(expired(&statement))
    );

    // The receipt from before the expiry arrives late, and the entry stands.
    assert_eq!(w.mesh.deliver(peer, &receipt)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Accepted));
    assert!(!w.mesh.node(peer)?.is_provisional(&write.header().id())?);
    Ok(())
}

#[test]
fn a_provisional_entry_is_held_at_the_next_delivery_after_its_statement_expired() -> Outcome {
    let (mut w, [granter, _, peer], _, statement, write) = expiring()?;
    for entry in [&statement, &write] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    w.mesh.advance(601);
    // Nothing asked the node to look. The next entry it is handed does.
    let unrelated = w.mesh.write(granter, w.project, "other", "t", b"y")?;
    assert_eq!(w.mesh.deliver(peer, &unrelated)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Held));
    Ok(())
}

#[test]
fn a_receipt_decides_expiry_by_its_own_time_whatever_the_clock_says() -> Outcome {
    let (mut w, [granter, signer, peer], _, statement, write) = expiring()?;
    for entry in [&statement, &write] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    // The node's clock is before the expiry. A trusted receipt signed after
    // it is the only one that covers the entry, so the entry is held, in the
    // step that accepts the receipt.
    let after = receipt_at(&w, signer, &[&write], 1_001)?;
    assert_eq!(w.mesh.deliver(peer, &after)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Held));
    assert!(!w.mesh.node(peer)?.is_provisional(&write.header().id())?);

    // A second signer's receipt, signed at the last moment of the statement,
    // covers it as well. One receipt from before the expiry is enough.
    let at_the_end = receipt_at(&w, granter, &[&write], 1_000)?;
    assert_eq!(w.mesh.deliver(peer, &at_the_end)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Accepted));

    // A node that reads all of it long afterward, in another order, agrees.
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    w.mesh.advance(1_000_000);
    for entry in [&at_the_end, &after, &statement] {
        w.mesh.deliver(reader, entry)?;
    }
    assert_eq!(w.mesh.deliver(reader, &write)?, Verdict::Accepted);
    assert!(!w.mesh.node(reader)?.is_provisional(&write.header().id())?);
    Ok(())
}

#[test]
fn a_receipt_that_does_not_reach_the_entry_does_not_cover_it() -> Outcome {
    let (mut w, [_, signer, _], guest, statement, write) = expiring()?;
    let second = w
        .mesh
        .write_under(guest, &statement, w.project, &relaxed("note", "t", b"y")?)?;
    // The receipt names the first write as the head of the guest's chain.
    let receipt = receipt_at(&w, signer, &[&write], 500)?;
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    w.mesh.advance(1_000_000);
    for entry in [&statement, &receipt] {
        assert_eq!(w.mesh.deliver(reader, entry)?, Verdict::Accepted);
    }
    assert_eq!(w.mesh.deliver(reader, &write)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(reader, &second)?, expired(&statement));
    Ok(())
}

#[test]
fn a_provisional_entry_is_found_again_after_a_restart() -> Outcome {
    let (mut w, [_, signer, peer], _, statement, write) = expiring()?;
    for node in [signer, peer] {
        for entry in [&statement, &write] {
            assert_eq!(w.mesh.deliver(node, entry)?, Verdict::Accepted);
        }
    }
    w.mesh.receipt(signer, w.project)?;
    for node in [signer, peer] {
        w.mesh.restart(node)?;
    }
    // The signer's receipt covers the entry, so it is final there. On the
    // peer no receipt does, and the restart does not make it final.
    assert!(!w.mesh.node(signer)?.is_provisional(&write.header().id())?);
    assert!(w.mesh.node(peer)?.is_provisional(&write.header().id())?);
    w.mesh.advance(601);
    for node in [signer, peer] {
        w.mesh.node_mut(node)?.expire()?;
    }
    assert_eq!(w.mesh.shelf(signer, &write)?, Some(Shelf::Accepted));
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Held));
    Ok(())
}

#[test]
fn a_node_writes_nothing_under_a_statement_that_expired_by_its_clock() -> Outcome {
    let (mut w, [_, _, peer], guest, statement, _) = expiring()?;
    assert_eq!(w.mesh.deliver(guest, &statement)?, Verdict::Accepted);
    let draft = relaxed("note", "t", b"own")?;
    let id = statement.header().id();
    let in_time = w
        .mesh
        .node_mut(guest)?
        .write_under(w.project, id, draft.clone())?;
    assert!(w.mesh.node(guest)?.is_provisional(&in_time.header().id())?);
    assert_eq!(w.mesh.deliver(peer, &statement)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(peer, &in_time)?, Verdict::Accepted);

    w.mesh.advance(601);
    let chain = in_time.header().chain();
    refused_to_write(
        w.mesh.node_mut(guest)?.write_under(w.project, id, draft),
        &expired(&statement),
    )?;
    let journal = w.mesh.node(guest)?.journal();
    assert_eq!(journal.top(&chain)?, Some(head_of(&in_time)?.number));
    Ok(())
}

#[test]
fn a_node_that_starts_after_the_expiry_holds_what_no_receipt_covers() -> Outcome {
    let (mut w, [_, _, peer], _, statement, write) = expiring()?;
    for entry in [&statement, &write] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    // The node was stopped while the entry was provisional, and starts
    // again after the statement expired. Nothing is delivered to it.
    w.mesh.advance(601);
    w.mesh.restart(peer)?;
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Held));
    assert!(!w.mesh.node(peer)?.is_provisional(&write.header().id())?);
    Ok(())
}

#[test]
fn only_the_lent_node_acts_under_a_lending_and_only_for_the_borrower() -> Outcome {
    let Loan {
        mut w,
        lent,
        other,
        borrower_node,
        borrower,
        ..
    } = loan()?;
    let under_borrower = Root::Principal(borrower);
    let offer = w.mesh.lend(lent, borrower)?;
    assert_eq!(w.mesh.deliver(borrower_node, &offer)?, Verdict::Accepted);
    w.mesh.accept_lending(borrower_node, &offer)?;
    let draft = relaxed("note", "title", b"lent")?;
    let id = offer.header().id();
    // Another node of the lender was not lent, and the lent node does not
    // act for its lender under the borrower.
    let another_node = under(&w, other, borrower, id, under_borrower, draft.clone())?;
    let another_principal = under(&w, lent, w.owner, id, under_borrower, draft.clone())?;
    for wrong in [another_node, another_principal] {
        assert_eq!(
            w.mesh.deliver(borrower_node, &wrong)?,
            Verdict::Refused(Refusal::NotTheStatedActor)
        );
    }
    let named = w
        .mesh
        .act_for(lent, borrower, &offer, under_borrower, &draft)?;
    assert_eq!(w.mesh.deliver(borrower_node, &named)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_statement_that_is_set_aside_allows_nothing_and_cuts_nothing() -> Outcome {
    let (mut w, [granter, peer, late], guest) = with_guest()?;
    let gap = w.mesh.write(granter, w.project, "gap", "t", b"1")?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &relaxed("note", "t", b"x")?)?;
    let second_gap = w.mesh.write(granter, w.project, "gap", "t", b"2")?;
    let removal = state(&mut w.mesh, granter, w.project, removal_of(&grant, &[])?)?;

    // The grant waits for the entry before it. Until then it allows nothing.
    w.mesh.deliver(peer, &grant)?;
    assert_eq!(w.mesh.shelf(peer, &grant)?, Some(Shelf::Quarantined));
    assert_eq!(
        w.mesh.deliver(peer, &write)?,
        Verdict::Pending(Awaiting::Statement(grant.header().id()))
    );
    assert_eq!(w.mesh.deliver(peer, &gap)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Accepted));

    // The removal waits for the entry before it. Until then it cuts nothing.
    for entry in [&gap, &grant] {
        assert_eq!(w.mesh.deliver(late, entry)?, Verdict::Accepted);
    }
    w.mesh.deliver(late, &removal)?;
    assert_eq!(w.mesh.shelf(late, &removal)?, Some(Shelf::Quarantined));
    assert_eq!(w.mesh.deliver(late, &write)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(late, &second_gap)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(late, &removal)?, Some(Shelf::Accepted));
    assert_eq!(w.mesh.shelf(late, &write)?, Some(Shelf::Held));
    Ok(())
}

#[test]
fn a_receipt_does_not_carry_a_write_past_a_removal() -> Outcome {
    let (mut w, [granter, signer, peer], guest, statement, write) = expiring()?;
    let second = w
        .mesh
        .write_under(guest, &statement, w.project, &relaxed("note", "t", b"y")?)?;
    for entry in [&statement, &write, &second] {
        assert_eq!(w.mesh.deliver(signer, entry)?, Verdict::Accepted);
    }
    w.mesh.advance(100);
    // The receipt is from before the expiry and covers both writes.
    let receipt = w.mesh.receipt(signer, w.project)?;
    let removal = w.mesh.remove(granter, w.project, &statement, &write)?;
    let lapse = Verdict::NotInForce(Lapse::Removed {
        statement: statement.header().id(),
        removal: removal.header().id(),
    });

    for entry in [&statement, &write, &second, &receipt] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    assert!(!w.mesh.node(peer)?.is_provisional(&second.header().id())?);
    assert_eq!(w.mesh.deliver(peer, &removal)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(peer, &write)?, Some(Shelf::Accepted));
    assert_eq!(
        w.mesh.node(peer)?.verdict_of(&second.header().id())?,
        Some(lapse.clone())
    );
    assert_eq!(w.mesh.shelf(peer, &second)?, Some(Shelf::Held));

    // A node that holds the removal first gives the same answer.
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    for entry in [&statement, &removal, &receipt, &write] {
        assert_eq!(w.mesh.deliver(reader, entry)?, Verdict::Accepted);
    }
    assert_eq!(w.mesh.deliver(reader, &second)?, lapse);
    Ok(())
}

#[test]
fn an_entry_on_another_branch_than_the_named_one_does_not_stand() -> Outcome {
    let (mut w, [granter, voter, _], guest) = with_guest()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let first = w
        .mesh
        .write_under(guest, &grant, w.project, &relaxed("note", "t", b"1")?)?;
    // The guest signs two entries after the first.
    let branch = |value: &[u8]| -> Outcome<Entry> {
        let mut change = w
            .mesh
            .change(guest, w.owner, relaxed("note", "t", value)?)?;
        change.by = ActsBy::Statement(grant.header().id());
        let after = Link::after(&head_of(&first)?).ok_or("the chain is full")?;
        w.mesh.forge_at(
            guest,
            Place::Next(after),
            &Content::Change(Box::new(change)),
        )
    };
    let covered = branch(b"left")?;
    let named = branch(b"right")?;
    // Two of the three voters saw one branch and sign for it, so the fork
    // rule lets that branch stand.
    let mut receipts = Vec::new();
    for signer in [granter, voter] {
        for entry in [&grant, &first, &covered] {
            w.mesh.deliver(signer, entry)?;
        }
        receipts.push(w.mesh.receipt(signer, w.project)?);
    }
    // The owner's removal names the other branch.
    let removal = w.mesh.remove(granter, w.project, &grant, &named)?;
    let lapse = Verdict::NotInForce(Lapse::Removed {
        statement: grant.header().id(),
        removal: removal.header().id(),
    });

    let removal_last = w.mesh.start("removal last")?;
    let removal_first = w.mesh.start("removal first")?;
    for reader in [removal_last, removal_first] {
        w.join(reader)?;
        for entry in [&grant, &first] {
            assert_eq!(w.mesh.deliver(reader, entry)?, Verdict::Accepted);
        }
    }
    for entry in [&covered, &named].into_iter().chain(&receipts) {
        w.mesh.deliver(removal_last, entry)?;
    }
    assert_eq!(w.mesh.shelf(removal_last, &covered)?, Some(Shelf::Accepted));
    assert_eq!(w.mesh.deliver(removal_last, &removal)?, Verdict::Accepted);
    for entry in [&removal, &named, &covered].into_iter().chain(&receipts) {
        w.mesh.deliver(removal_first, entry)?;
    }
    for reader in [removal_last, removal_first] {
        assert_eq!(w.mesh.shelf(reader, &first)?, Some(Shelf::Accepted));
        assert_eq!(w.mesh.shelf(reader, &covered)?, Some(Shelf::Held));
        assert_eq!(
            w.mesh.node(reader)?.verdict_of(&covered.header().id())?,
            Some(lapse.clone())
        );
    }
    Ok(())
}

#[test]
fn a_lender_withdraws_its_offer_and_the_node_acts_no_further() -> Outcome {
    let Loan {
        mut w,
        lent,
        other,
        borrower_node,
        borrower,
        ..
    } = loan()?;
    let under_borrower = Root::Principal(borrower);
    let offer = w.mesh.lend(lent, borrower)?;
    for node in [other, borrower_node] {
        assert_eq!(w.mesh.deliver(node, &offer)?, Verdict::Accepted);
    }
    let acceptance = w.mesh.accept_lending(borrower_node, &offer)?;
    let draft = relaxed("note", "title", b"lent")?;
    let before = w
        .mesh
        .act_for(lent, borrower, &offer, under_borrower, &draft)?;
    let after = w
        .mesh
        .act_for(lent, borrower, &offer, under_borrower, &draft)?;
    // Another node of the lender withdraws the offer. The borrower's
    // acceptance still stands, and alone it lets the node act no further.
    let withdrawn = state(
        &mut w.mesh,
        other,
        under_borrower,
        removal_of(&offer, &[&before])?,
    )?;
    for entry in [&withdrawn, &before] {
        assert_eq!(w.mesh.deliver(borrower_node, entry)?, Verdict::Accepted);
    }
    assert_eq!(
        w.mesh.deliver(borrower_node, &after)?,
        Verdict::NotInForce(Lapse::Removed {
            statement: offer.header().id(),
            removal: withdrawn.header().id(),
        })
    );
    assert_eq!(
        w.mesh.shelf(borrower_node, &acceptance)?,
        Some(Shelf::Accepted)
    );
    Ok(())
}

#[test]
fn a_removal_on_a_branch_that_does_not_stand_cuts_all_the_same() -> Outcome {
    let (mut w, [granter, peer, _], guest) = with_guest()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &relaxed("note", "t", b"x")?)?;
    // The granter's key signs two entries after the grant. One is a removal
    // of the grant that names no chain, so it would cut every write.
    let after = Link::after(&head_of(&grant)?).ok_or("the chain is full")?;
    let other = w
        .mesh
        .change(granter, w.owner, relaxed("other", "t", b"y")?)?;
    let shown = w.mesh.forge_at(
        granter,
        Place::Next(after),
        &Content::Change(Box::new(other)),
    )?;
    let removal = w.mesh.forge_at(
        granter,
        Place::Next(after),
        &Content::Statement(Box::new(removal_of(&grant, &[])?)),
    )?;
    for entry in [&grant, &shown] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    // The removal shares its number with an entry the node holds. No
    // receipts cover it, so it is held, and a held removal cuts all the
    // same. If it did not, a fork would undo any removal.
    assert!(matches!(
        w.mesh.deliver(peer, &removal)?,
        Verdict::Forked(_)
    ));
    assert_eq!(w.mesh.shelf(peer, &removal)?, Some(Shelf::Held));
    assert_eq!(w.mesh.shelf(peer, &grant)?, Some(Shelf::Accepted));
    assert_eq!(
        w.mesh.deliver(peer, &write)?,
        Verdict::NotInForce(Lapse::Removed {
            statement: grant.header().id(),
            removal: removal.header().id(),
        })
    );
    Ok(())
}
