use myko_entry::{Content, ListVersion, Opened, Receipt, RecordVersion, Root, TypeName, WallTime};
use myko_journal::Shelf;
use myko_node::{Draft, Lapse, Refusal, Verdict};
use myko_proof_slice::{EVERY_ROLE, EdgeAttempt, Outcome, World, head_of, note, relaxed};

/// An owner names a borrower who did not accept. The node cannot act for that
/// borrower
#[test]
fn unwilling_borrower() -> Outcome {
    let (mut w, [lent, other]) = World::pair()?;
    let borrower_node = w.mesh.start("borrower")?;
    w.join(borrower_node)?;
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
        assert_eq!(
            w.mesh.deliver(node, &attempt)?,
            Verdict::Refused(Refusal::NoAcceptance)
        );
    }

    // The lent node cannot accept for the borrower. It is not one of the
    // borrower's designated nodes, so its acceptance changes nothing.
    let self_accepted = w.mesh.accept_lending(lent, &offer)?;
    for node in [other, borrower_node] {
        assert_ne!(w.mesh.deliver(node, &self_accepted)?, Verdict::Accepted);
        assert_eq!(
            w.mesh.deliver(node, &attempt)?,
            Verdict::Refused(Refusal::NoAcceptance)
        );
    }

    // The control: once the borrower accepts, the very same entry stands. So
    // the refusal above was for the missing acceptance and nothing else.
    // The borrower's node made the acceptance through its own checks, so it
    // holds it already.
    let acceptance = w.mesh.accept_lending(borrower_node, &offer)?;
    assert_eq!(w.mesh.deliver(other, &acceptance)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.deliver(borrower_node, &acceptance)?,
        Verdict::Duplicate
    );
    for node in [other, borrower_node] {
        assert_eq!(w.mesh.deliver(node, &attempt)?, Verdict::Accepted);
    }
    Ok(())
}

const PROOF_ATTEMPTS: [EdgeAttempt; 5] = [
    EdgeAttempt::BindLogin,
    EdgeAttempt::DelegateToSelf,
    EdgeAttempt::ChangeGrant,
    EdgeAttempt::ChangeRole,
    EdgeAttempt::ChangeOwner,
];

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
    let [page, ..] = deciders;
    let edge = w.mesh.start("edge")?;
    w.join(edge)?;
    let session = w.mesh.session(edge, w.owner, &[(w.project, note())])?;
    for node in deciders {
        assert_eq!(w.mesh.deliver(node, &session.statement)?, Verdict::Accepted);
    }
    for attempt in PROOF_ATTEMPTS {
        let entry = w.mesh.edge_attempt(&session, attempt, None)?;
        for node in deciders {
            assert_eq!(
                w.mesh.deliver(node, &entry)?,
                Verdict::Refused(Refusal::NoFreshProof),
                "{attempt:?} was not refused for its missing proof"
            );
        }
    }

    // The controls. Each of the five changes, carrying a fresh proof made on
    // a designated node's page for that change, is accepted. So the refusals
    // above were for the proof and for nothing else. A proof for one change
    // does not carry over to another.
    let [bind, delegate, grant, role, owner] = PROOF_ATTEMPTS;
    for attempt in [bind, delegate, grant, role, owner] {
        let proof = w.mesh.fresh_proof(page, &session, attempt)?;
        let entry = w.mesh.edge_attempt(&session, attempt, Some(&proof))?;
        for node in deciders {
            assert_eq!(
                w.mesh.deliver(node, &entry)?,
                Verdict::Accepted,
                "{attempt:?} with a fresh proof was not accepted"
            );
        }
    }
    // A proof that a silent sign-in obtained on the designated page, and a
    // proof made on the edge's own copy of the page, each attached to a
    // change of a grant. Both are refused with the proof attached.
    let silent = w.mesh.silent_proof(page, &session)?;
    let own_page = w.mesh.fresh_proof(edge, &session, grant)?;
    for proof in [&silent, &own_page] {
        let entry = w.mesh.edge_attempt(&session, grant, Some(proof))?;
        for node in deciders {
            assert_eq!(
                w.mesh.deliver(node, &entry)?,
                Verdict::Refused(Refusal::NoFreshProof)
            );
        }
    }
    let for_a_grant = w.mesh.fresh_proof(page, &session, grant)?;
    let moved = w.mesh.edge_attempt(&session, owner, Some(&for_a_grant))?;
    for node in deciders {
        assert_eq!(
            w.mesh.deliver(node, &moved)?,
            Verdict::Refused(Refusal::NoFreshProof)
        );
    }

    // A role is a strict record, so each write carries a majority of the
    // deciders. The only difference between the two is the grant.
    let service = w.mesh.start("service")?;
    w.join(service)?;
    let [granter, second, _] = deciders;
    let standing = w.mesh.grant(granter, w.project, service, "roles/viewer")?;
    let strict = |w: &World, entity: &str| -> Outcome<Draft> {
        let change = relaxed(entity, "member", b"someone")?;
        let authority = w.mesh.decide(
            w.owner,
            w.project,
            &change,
            RecordVersion(1),
            &[granter, second],
        )?;
        Ok(Draft {
            authority,
            ..change
        })
    };
    let inside = w
        .mesh
        .write_under(service, &standing, w.project, &strict(&w, "roles/viewer")?)?;
    let beyond = w.mesh.write_under(
        service,
        &standing,
        w.project,
        &strict(&w, "roles/administrator")?,
    )?;
    for node in deciders {
        // The granter made the grant through its own checks, so it holds it.
        let held = if node == granter {
            Verdict::Duplicate
        } else {
            Verdict::Accepted
        };
        assert_eq!(w.mesh.deliver(node, &standing)?, held);
        assert_eq!(w.mesh.deliver(node, &inside)?, Verdict::Accepted);
        assert_eq!(
            w.mesh.deliver(node, &beyond)?,
            Verdict::Refused(Refusal::OutsideGrant)
        );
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
    let other_project = Root::Thing(other_project);
    let device = w.mesh.start("the person's device")?;
    let (person, person_founding) = w.mesh.found_principal(device, &[(device, EVERY_ROLE)])?;
    for node in [second, edge] {
        assert_eq!(w.mesh.deliver(node, &other_founding)?, Verdict::Accepted);
    }

    let session = w.mesh.session(edge, person, &[(w.project, note())])?;
    let change = relaxed("note", "title", b"hello")?;
    let mut other_type = change.clone();
    other_type.ty = TypeName::new(&note().package, "Task", 1);
    // The person holds grants for both, so the list of rights is the only
    // thing that stops these.
    let grants = [
        w.mesh.grant_type(first, w.project, person, &note())?,
        w.mesh.grant_type(first, other_project, person, &note())?,
        w.mesh
            .grant_type(first, w.project, person, &other_type.ty)?,
    ];
    let inside = w.mesh.session_write(&session, w.project, &change)?;
    let other_root = w.mesh.session_write(&session, other_project, &change)?;
    let wrong_type = w.mesh.session_write(&session, w.project, &other_type)?;
    let own_key = w
        .mesh
        .write_in_session_name(edge, &session, w.project, &change)?;
    for node in [first, second] {
        for entry in [&person_founding, &session.statement]
            .into_iter()
            .chain(&grants)
        {
            w.mesh.deliver(node, entry)?;
        }
        assert_eq!(
            w.mesh.deliver(node, &other_root)?,
            Verdict::Refused(Refusal::OutsideSessionRights)
        );
        assert_eq!(
            w.mesh.deliver(node, &wrong_type)?,
            Verdict::Refused(Refusal::OutsideSessionRights)
        );
        assert_eq!(
            w.mesh.deliver(node, &own_key)?,
            Verdict::Refused(Refusal::NotTheSessionKey)
        );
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
fn late_write() -> Outcome {
    let (mut w, [granter, signer, receiver]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    let stranger = w.mesh.start("stranger")?;
    w.join(guest)?;
    w.join(stranger)?;
    let statement = w
        .mesh
        .acts_for(granter, w.project, guest, WallTime(1_000))?;

    w.mesh.advance(400);
    let earlier = w.mesh.write_under(
        guest,
        &statement,
        w.project,
        &relaxed("note", "body", b"earlier")?,
    )?;
    w.mesh.advance(100);
    let early = w.mesh.write_under(
        guest,
        &statement,
        w.project,
        &relaxed("note", "title", b"early")?,
    )?;
    for entry in [&statement, &earlier, &early] {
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
    let expired = Lapse::Expired {
        statement: statement.header().id(),
    };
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

    // The signer holds the late entry for the owner, and its next receipt
    // names it. That receipt is trusted and covers `late`, and it was signed
    // after the expiry. So the date of a receipt decides, not its being
    // there.
    assert_eq!(w.mesh.deliver(signer, &late)?, Verdict::NotInForce(expired));
    let after_expiry = w.mesh.receipt(signer, w.project)?;
    let named_late = match after_expiry.open()? {
        Opened::Content(Content::Receipt(receipt)) => receipt.heads().contains(&head_of(&late)?),
        _ => false,
    };
    assert!(
        named_late,
        "the later receipt does not cover the late entry"
    );

    let long_afterward = w.mesh.start("long afterward")?;
    w.join(long_afterward)?;
    w.mesh.advance(1_000_000_000);
    for node in [receiver, long_afterward] {
        for entry in [
            &statement,
            &earlier,
            &early,
            &receipt,
            &false_receipt,
            &late,
            &after_expiry,
        ] {
            w.mesh.deliver(node, entry)?;
        }
        assert_eq!(w.mesh.shelf(node, &after_expiry)?, Some(Shelf::Accepted));
        // Both entries at or before the receipt's head stand, not the head
        // alone.
        assert_eq!(w.mesh.shelf(node, &earlier)?, Some(Shelf::Accepted));
        assert_eq!(w.mesh.shelf(node, &early)?, Some(Shelf::Accepted));
        assert_eq!(w.mesh.shelf(node, &late)?, Some(Shelf::Held));
    }
    Ok(())
}
