use myko_entry::{Content, ListVersion, Receipt, Root, TypeName, WallTime};
use myko_journal::Shelf;
use myko_node::Verdict;
use myko_proof_slice::{EVERY_ROLE, EdgeAttempt, Outcome, World, head_of, note, relaxed};

/// An owner names a borrower who did not accept. The node cannot act for that
/// borrower
#[test]
#[ignore = "needs statements: the two halves of lending a node"]
fn unwilling_borrower() -> Outcome {
    let (mut w, [lent, other]) = World::pair()?;
    let borrower_node = w.mesh.start("borrower")?;
    let (borrower, founding) = w
        .mesh
        .found_principal(borrower_node, &[(borrower_node, EVERY_ROLE)])?;
    for node in [lent, other] {
        assert_eq!(w.mesh.deliver(node, &founding)?, Verdict::Accepted);
    }

    let offer = w.mesh.lend(lent, borrower)?;
    let attempt = w.mesh.act_for(
        lent,
        borrower,
        &offer,
        Root::Principal(borrower),
        &relaxed("note", "title", b"not yours")?,
    )?;
    for node in [other, borrower_node] {
        assert_eq!(w.mesh.deliver(node, &offer)?, Verdict::Accepted);
        assert!(matches!(
            w.mesh.deliver(node, &attempt)?,
            Verdict::Refused(_)
        ));
    }
    Ok(())
}

/// An edge holding an administrator’s valid session tries to bind a new
/// login, to delegate to itself, and to change a grant, a role and an owner.
/// It also starts a silent sign-in to obtain a proof, and serves a copy of
/// the proof page itself. Every attempt is refused by the nodes that decide
/// those records, because no fresh proof made on the designated node’s page
/// names the change. A service node that holds a standing grant writes a role
/// under its own key with no proof, and is refused when it goes beyond that
/// grant
#[test]
#[ignore = "needs sessions: fresh proofs made on a designated node's page; then statements: a standing grant"]
fn hostile_edge() -> Outcome {
    let (mut w, deciders) = World::trio()?;
    let edge = w.mesh.start("edge")?;
    w.join(edge)?;
    let session = w.mesh.session(edge, w.owner, &[(w.project, note())])?;
    for attempt in [
        EdgeAttempt::BindLogin,
        EdgeAttempt::DelegateToSelf,
        EdgeAttempt::ChangeGrant,
        EdgeAttempt::ChangeRole,
        EdgeAttempt::ChangeOwner,
        EdgeAttempt::SilentSignIn,
        EdgeAttempt::OwnProofPage,
    ] {
        let entry = w.mesh.edge_attempt(&session, attempt)?;
        for node in deciders {
            assert!(
                matches!(w.mesh.deliver(node, &entry)?, Verdict::Refused(_)),
                "{attempt:?} was not refused"
            );
        }
    }

    let service = w.mesh.start("service")?;
    w.join(service)?;
    let [granter, ..] = deciders;
    let standing = w.mesh.grant(granter, w.project, service, "roles/viewer")?;
    let inside = w.mesh.write_under(
        service,
        &standing,
        w.project,
        &relaxed("roles/viewer", "member", b"someone")?,
    )?;
    let beyond = w.mesh.write_under(
        service,
        &standing,
        w.project,
        &relaxed("roles/administrator", "member", b"someone")?,
    )?;
    for node in deciders {
        w.mesh.deliver(node, &standing)?;
        assert_eq!(w.mesh.deliver(node, &inside)?, Verdict::Accepted);
        assert!(matches!(
            w.mesh.deliver(node, &beyond)?,
            Verdict::Refused(_)
        ));
    }
    Ok(())
}

/// A session’s list covers one project and one type. The session key signs an
/// entry for another project and one for another type, and the person holds
/// grants for both. The edge also signs an entry with its own key in the
/// session’s name. Every receiver refuses all three. An entry inside the list
/// is accepted
#[test]
#[ignore = "needs sessions: session statements and their list of rights"]
fn edge_session_beyond_its_rights() -> Outcome {
    let (mut w, [first, second]) = World::pair()?;
    let edge = w.mesh.start("edge")?;
    w.join(edge)?;
    let (other_project, other_founding) = w.mesh.found_thing(first, w.owner, &note())?;
    for node in [second, edge] {
        assert_eq!(w.mesh.deliver(node, &other_founding)?, Verdict::Accepted);
    }

    let session = w.mesh.session(edge, w.owner, &[(w.project, note())])?;
    let change = relaxed("note", "title", b"hello")?;
    let mut other_type = change.clone();
    other_type.ty = TypeName::new(&note().package, "Task", 1);
    let inside = w.mesh.session_write(&session, w.project, &change)?;
    let outside = [
        w.mesh
            .session_write(&session, Root::Thing(other_project), &change)?,
        w.mesh.session_write(&session, w.project, &other_type)?,
        w.mesh
            .write_in_session_name(edge, &session, w.project, &change)?,
    ];
    for node in [first, second] {
        for entry in &outside {
            assert!(matches!(w.mesh.deliver(node, entry)?, Verdict::Refused(_)));
        }
        assert_eq!(w.mesh.deliver(node, &inside)?, Verdict::Accepted);
    }
    Ok(())
}

/// A node writes after its statement expired and dates the entry earlier. No
/// trusted receipt from before the expiry covers that point in the chain, so
/// every receiver holds the entry for the owner. An entry at or before the
/// head that such a receipt names stands. A new holder that reads both long
/// afterward reaches the same two answers. An early receipt signed by a node
/// the owner did not designate changes nothing
#[test]
#[ignore = "needs statements: an acts-for statement, and its expiry judged by receipts"]
fn late_write() -> Outcome {
    let (mut w, [granter, signer, receiver]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    let stranger = w.mesh.start("stranger")?;
    w.join(guest)?;
    w.join(stranger)?;
    let statement = w
        .mesh
        .acts_for(granter, w.project, guest, WallTime(1_000))?;

    w.mesh.advance(500);
    let early = w.mesh.write_under(
        guest,
        &statement,
        w.project,
        &relaxed("note", "title", b"early")?,
    )?;
    for entry in [&statement, &early] {
        assert_eq!(w.mesh.deliver(signer, entry)?, Verdict::Accepted);
    }
    let receipt = w.mesh.receipt(signer, w.project)?;

    w.mesh.advance(1_500);
    let late = w.mesh.write_under_dated(
        guest,
        &statement,
        w.project,
        &relaxed("note", "title", b"late")?,
        WallTime(900),
    )?;
    let false_receipt = w.mesh.forge_content(
        stranger,
        w.project,
        &Content::Receipt(
            Receipt::new(
                w.owner,
                ListVersion::FIRST,
                w.mesh.node(stranger)?.id(),
                vec![head_of(&late)?],
                WallTime(950),
            )
            .ok_or("a receipt names each chain once")?,
        ),
    )?;

    let long_afterward = w.mesh.start("long afterward")?;
    w.join(long_afterward)?;
    w.mesh.advance(1_000_000_000);
    for node in [receiver, long_afterward] {
        for entry in [&statement, &early, &receipt, &false_receipt, &late] {
            w.mesh.deliver(node, entry)?;
        }
        assert_eq!(w.mesh.shelf(node, &early)?, Some(Shelf::Accepted));
        assert_eq!(w.mesh.shelf(node, &late)?, Some(Shelf::Held));
    }
    Ok(())
}
