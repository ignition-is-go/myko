use myko_entry::{
    FoundPrincipal, Keypair, ListChange, ListChangeRefused, ListProposal, ListVersion,
    MajorityRefused, Millis, NodeList, RecordVersion, Signer as _,
};
use myko_journal::Shelf;
use myko_node::{Draft, Refusal, Verdict};
use myko_proof_slice::{EVERY_ROLE, Mesh, Outcome, Shown, Who, World, note, relaxed};

/// A change of the node list signed by `old` voters and then by `new` ones.
fn signed(mesh: &Mesh, proposal: &ListProposal, old: &[Who], new: &[Who]) -> Outcome<ListChange> {
    let outgoing = old
        .iter()
        .map(|who| Ok(proposal.outgoing(mesh.node(*who)?.id(), Vec::new(), &mesh.key(*who)?)))
        .collect::<Outcome<Vec<_>>>()?;
    let incoming = new
        .iter()
        .map(|who| Ok(proposal.incoming(mesh.node(*who)?.id(), &outgoing, &mesh.key(*who)?)))
        .collect::<Outcome<Vec<_>>>()?;
    Ok(proposal.clone().signed(outgoing, incoming))
}

fn list(mesh: &Mesh, nodes: &[Who]) -> Outcome<NodeList> {
    let members = nodes
        .iter()
        .map(|who| mesh.member(*who, EVERY_ROLE))
        .collect::<Outcome<Vec<_>>>()?;
    Ok(NodeList::new(members)?)
}

/// Voters A, B and C. A is cut off. B and C move to a new term. After
/// healing, A’s delayed effects are refused. A voter is replaced, and a stale
/// voter rejoins without acting on its old view
#[test]
#[ignore = "needs strict commit: votes gathered between nodes; then node list change: replacing a voter"]
fn three_voter_handover() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let first = relaxed("resource", "holder", b"a")?;
    assert_eq!(
        w.mesh
            .commit_strict(a, w.project, &first, RecordVersion(1), &[a, b, c])?,
        Verdict::Accepted
    );

    // A is cut off, and goes on alone.
    let alone = relaxed("resource", "holder", b"a, again")?;
    let authority = w
        .mesh
        .decide(w.owner, w.project, &alone, RecordVersion(2), &[a])?;
    let delayed = w
        .mesh
        .forge(a, w.owner, w.project, Draft { authority, ..alone })?;
    let moved = relaxed("resource", "holder", b"b")?;
    assert_eq!(
        w.mesh
            .commit_strict(b, w.project, &moved, RecordVersion(2), &[b, c])?,
        Verdict::Accepted
    );
    for node in [b, c] {
        assert!(matches!(
            w.mesh.deliver(node, &delayed)?,
            Verdict::Refused(_)
        ));
    }

    // C is replaced by a new voter. A rejoins with its old view of the list.
    let joiner = w.mesh.start("d")?;
    w.join(joiner)?;
    let proposal = ListProposal {
        owner: w.owner,
        from: ListVersion::FIRST,
        nodes: list(&w.mesh, &[a, b, joiner])?,
    };
    let change = signed(&w.mesh, &proposal, &[b, c], &[b, joiner])?;
    let entry = w.mesh.change_nodes(b, &change)?;
    for node in [a, b, c, joiner] {
        w.mesh.deliver(node, &entry)?;
    }
    let stale = relaxed("resource", "holder", b"a, from its old view")?;
    let ballot = stale.edit.ballot(
        w.owner,
        w.project,
        &stale.ty,
        &stale.subject,
        RecordVersion(3),
        ListVersion::FIRST,
    );
    assert_eq!(w.mesh.vote(a, &ballot)?, None);
    Ok(())
}

/// Two groups of nodes, each close together and far from the other, cannot
/// both assign the same resource
#[test]
#[ignore = "needs strict commit: votes gathered between nodes, each voter keeping its promise"]
fn two_separate_groups() -> Outcome {
    let (mut w, [near, far_one, far_two]) = World::trio()?;
    let here = relaxed("resource", "holder", b"near")?;
    let there = relaxed("resource", "holder", b"far")?;
    let near_verdict = w
        .mesh
        .commit_strict(near, w.project, &here, RecordVersion(1), &[near])?;
    let far_verdict = w.mesh.commit_strict(
        far_one,
        w.project,
        &there,
        RecordVersion(1),
        &[far_one, far_two],
    )?;
    assert!(matches!(near_verdict, Verdict::Refused(_)));
    assert_eq!(far_verdict, Verdict::Accepted);
    for node in [near, far_one, far_two] {
        assert_eq!(
            w.mesh.shown(node, w.project, "resource", "holder")?,
            Shown::Value(b"far".to_vec())
        );
    }
    Ok(())
}

/// A node takes over from a holder that died, before it has the last
/// committed state. It serves “unknown” and never empty state as current.
/// Once it has that state, it serves it
#[test]
#[ignore = "needs leases: a holder, and a new holder that knows what it lacks"]
fn new_holder() -> Outcome {
    let (mut w, [granter, dying, successor]) = World::trio()?;
    let lease = w.mesh.lease(dying, w.project, "resource")?;
    let last = w
        .mesh
        .write(dying, w.project, "resource", "value", b"last")?;
    for entry in [&lease, &last] {
        assert_eq!(w.mesh.deliver(granter, entry)?, Verdict::Accepted);
    }

    assert_eq!(w.mesh.deliver(successor, &lease)?, Verdict::Accepted);
    let taken = w.mesh.take_over(successor, w.project, "resource")?;
    assert_eq!(w.mesh.deliver(granter, &taken)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.served(successor, w.project, "resource", "value")?,
        Shown::Unknown
    );
    assert_eq!(w.mesh.deliver(successor, &last)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.served(successor, w.project, "resource", "value")?,
        Shown::Value(b"last".to_vec())
    );
    Ok(())
}

/// A stolen lower recovery key replaces the designated nodes. A higher key
/// voids the change inside the window. Every node ends on the higher key’s
/// list, entries that relied on the voided change are held, and no key is
/// frozen as a fork. A void signed after the window has passed is refused
#[test]
#[ignore = "needs recovery: ranked recovery keys and the undo window"]
fn recovery_inside_the_undo_window() -> Outcome {
    let mut mesh = Mesh::new();
    let [honest, thief, witness] = [
        mesh.start("honest")?,
        mesh.start("thief")?,
        mesh.start("witness")?,
    ];
    let ranked = [Keypair::from_seed(&[1; 32]), Keypair::from_seed(&[2; 32])];
    let window = Millis(10_000);
    let nodes = list(&mesh, &[honest])?;
    let (owner, founding) = mesh.node_mut(honest)?.found_principal(FoundPrincipal {
        nodes,
        recovery: ranked.iter().map(Keypair::public).collect(),
        undo_window: window,
    })?;
    for node in [thief, witness] {
        assert_eq!(mesh.deliver(node, &founding)?, Verdict::Accepted);
    }
    let (project, project_founding) = mesh.found_thing(honest, owner, &note())?;
    let project = myko_entry::Root::Thing(project);

    // The lower key is rank 1. The thief holds it.
    let theft = mesh.recover(1, owner, &[(thief, EVERY_ROLE)])?;
    let relied = mesh.forge(thief, owner, project, relaxed("note", "title", b"stolen")?)?;
    let void = mesh.void(0, &theft)?;
    for node in [honest, thief, witness] {
        for entry in [&project_founding, &theft, &relied, &void] {
            mesh.deliver(node, entry)?;
        }
        let designated = mesh.node(node)?.designated(&owner)?;
        assert_eq!(designated, Some(list(&mesh, &[honest])?));
        assert_eq!(mesh.shelf(node, &relied)?, Some(Shelf::Held));
        assert!(!mesh.node(node)?.is_frozen(&mesh.node(thief)?.key()));
    }

    let second_theft = mesh.recover(1, owner, &[(thief, EVERY_ROLE)])?;
    mesh.advance(window.0.saturating_add(1));
    let too_late = mesh.void(0, &second_theft)?;
    for node in [honest, witness] {
        mesh.deliver(node, &second_theft)?;
        assert!(matches!(
            mesh.deliver(node, &too_late)?,
            Verdict::Refused(_)
        ));
    }
    Ok(())
}

/// A change signed by the old majority alone is refused, and so is one signed
/// by the new majority alone. Signed by both, it is accepted, and the list
/// version rises by one. A receiver that missed a version walks through it. A
/// strict entry decided under the old list still verifies. The change carries
/// each old signer's own votes, and a new voter holds them before it signs. A
/// voter that signed the change signs nothing more under the older list
#[test]
#[ignore = "needs node list change: applying a change, and walking through list versions"]
fn designated_node_change() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let joiner = w.mesh.start("d")?;
    let absent = w.mesh.start("e")?;
    w.join(joiner)?;
    w.join(absent)?;
    let old = list(&w.mesh, &[a, b, c])?;
    let decided = relaxed("resource", "holder", b"a")?;
    let authority = w
        .mesh
        .decide(w.owner, w.project, &decided, RecordVersion(1), &[a, b])?;
    let under_old_list = w.mesh.node_mut(a)?.write(
        w.project,
        Draft {
            authority,
            ..decided.clone()
        },
    )?;

    let proposal = ListProposal {
        owner: w.owner,
        from: ListVersion::FIRST,
        nodes: list(&w.mesh, &[c, joiner, absent])?,
    };
    assert!(matches!(
        signed(&w.mesh, &proposal, &[a, b], &[])?.verify(&old),
        Err(ListChangeRefused::New(MajorityRefused::Minority { .. }))
    ));
    assert!(matches!(
        signed(&w.mesh, &proposal, &[], &[joiner, absent])?.verify(&old),
        Err(ListChangeRefused::Old(MajorityRefused::Minority { .. }))
    ));
    let change = signed(&w.mesh, &proposal, &[a, b], &[joiner, absent])?;
    assert_eq!(change.verify(&old), Ok(()));

    let entry = w.mesh.change_nodes(a, &change)?;
    for node in [a, b, c, joiner] {
        assert_eq!(w.mesh.deliver(node, &entry)?, Verdict::Accepted);
        assert_eq!(
            Some(w.mesh.list_version(node, w.owner)?),
            ListVersion::FIRST.next()
        );
    }

    // One new node missed the change. It walks through it when a later
    // entry names the new list.
    let later = w
        .mesh
        .write(c, w.project, "note", "title", b"under the new list")?;
    assert!(matches!(
        w.mesh.deliver(absent, &later)?,
        Verdict::Pending(_)
    ));
    assert_eq!(w.mesh.deliver(absent, &entry)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(absent, &later)?, Some(Shelf::Accepted));
    assert_eq!(w.mesh.deliver(absent, &under_old_list)?, Verdict::Accepted);

    let ballot = decided.edit.ballot(
        w.owner,
        w.project,
        &decided.ty,
        &decided.subject,
        RecordVersion(2),
        ListVersion::FIRST,
    );
    assert_eq!(w.mesh.vote(a, &ballot)?, None);
    Ok(())
}

/// Designated nodes without a majority sign a strict write and send it to a
/// node that cannot see the others. It is refused
#[test]
fn minority_strict_write() -> Outcome {
    let (mut w, [first, second, minority]) = World::trio()?;
    let isolated = w.mesh.start("isolated")?;
    w.join(isolated)?;
    let assign = relaxed("resource", "holder", b"the minority")?;
    let authority = w
        .mesh
        .decide(w.owner, w.project, &assign, RecordVersion(1), &[minority])?;
    let write = w.mesh.forge(
        minority,
        w.owner,
        w.project,
        Draft {
            authority,
            ..assign.clone()
        },
    )?;
    assert_eq!(
        w.mesh.deliver(isolated, &write)?,
        Verdict::Refused(Refusal::NoMajority(MajorityRefused::Minority {
            signed: 1,
            voters: 3,
        }))
    );
    assert_eq!(w.mesh.shelf(isolated, &write)?, None);

    // The same write with a majority behind it is accepted, so the refusal
    // above was for the votes and for nothing else.
    let authority = w.mesh.decide(
        w.owner,
        w.project,
        &assign,
        RecordVersion(1),
        &[first, second],
    )?;
    let decided = w.mesh.forge(
        minority,
        w.owner,
        w.project,
        Draft {
            authority,
            ..assign
        },
    )?;
    assert_eq!(w.mesh.deliver(isolated, &decided)?, Verdict::Accepted);
    Ok(())
}
