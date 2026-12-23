use myko_entry::{
    Ballot, Cast, FoundPrincipal, Keypair, ListChange, ListChangeRefused, ListProposal,
    ListVersion, MajorityRefused, Millis, NodeList, RecordVersion, Roles, Root, Signer as _, Signs,
};
use myko_journal::Shelf;
use myko_node::{Draft, Refusal, Verdict};
use myko_proof_slice::{EVERY_ROLE, Mesh, Outcome, Shown, Who, World, note, relaxed};

/// A change of the node list signed by `old` voters, each naming the votes it
/// cast, and then by `new` ones.
fn signed(
    mesh: &Mesh,
    proposal: &ListProposal,
    old: &[(Who, Vec<Cast>)],
    new: &[Who],
) -> Outcome<ListChange> {
    let outgoing = old
        .iter()
        .map(|(who, casts)| {
            Ok(proposal.outgoing(mesh.node(*who)?.id(), casts.clone(), &mesh.key(*who)?))
        })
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

fn ballot(w: &World, draft: &Draft, record: u64, list: ListVersion) -> Ballot {
    draft.edit.ballot(
        w.owner,
        w.project,
        &draft.ty,
        &draft.subject,
        RecordVersion(record),
        list,
    )
}

fn cast(draft: &Draft, b: &Ballot) -> Cast {
    Cast {
        ty: draft.ty.clone(),
        subject: draft.subject.clone(),
        record: b.record,
        change: b.change,
    }
}

/// Voters A, B and C. A is cut off. B and C move to a new term. After
/// healing, A’s delayed effects are refused. A voter is replaced, and a stale
/// voter rejoins without acting on its old view
#[test]
#[ignore = "needs strict commit: votes gathered between nodes; then node list change: replacing a voter"]
fn three_voter_handover() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let first = relaxed("resource", "holder", b"a")?;
    let committed = w
        .mesh
        .commit_strict(a, w.project, &first, RecordVersion(1), &[a, b, c])?;
    assert_eq!(committed.verdict, Verdict::Accepted);
    let committed = committed.entry.ok_or("the commit wrote no entry")?;
    // B and C hold A's strict entry, so A's next entry finds its
    // predecessor and is judged on its record version alone.
    for node in [b, c] {
        assert!(matches!(
            w.mesh.deliver(node, &committed)?,
            Verdict::Accepted | Verdict::Duplicate
        ));
    }

    // A is cut off. B and C commit the next version without it.
    let moved = relaxed("resource", "holder", b"b")?;
    let term = w
        .mesh
        .commit_strict(b, w.project, &moved, RecordVersion(2), &[b, c])?;
    assert_eq!(term.verdict, Verdict::Accepted);
    let term = term.entry.ok_or("the commit wrote no entry")?;

    // A's delayed effect acts on version 1, which it did commit with a real
    // majority. Only its view is wrong.
    let authority = w
        .mesh
        .decide(w.owner, w.project, &first, RecordVersion(1), &[a, b, c])?;
    let delayed = w.mesh.forge(
        a,
        w.owner,
        w.project,
        Draft {
            authority,
            ..first.clone()
        },
    )?;
    for node in [b, c] {
        assert_eq!(
            w.mesh.deliver(node, &delayed)?,
            Verdict::Refused(Refusal::StaleRecordVersion)
        );
    }
    // The control: a node that holds neither version accepts it.
    let fresh = w.mesh.start("fresh")?;
    w.join(fresh)?;
    assert_eq!(w.mesh.deliver(fresh, &committed)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(fresh, &delayed)?, Verdict::Accepted);

    // Healing. A learns of the new term and shows it.
    assert_eq!(w.mesh.deliver(a, &term)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.shown(a, w.project, "resource", "holder")?,
        Shown::Value(b"b".to_vec())
    );

    // C is replaced by a new voter. A rejoins with its old view of the list.
    let joiner = w.mesh.start("d")?;
    w.join(joiner)?;
    let proposal = ListProposal {
        owner: w.owner,
        from: ListVersion::FIRST,
        nodes: list(&w.mesh, &[a, b, joiner])?,
    };
    let voted_first = ballot(&w, &first, 1, ListVersion::FIRST);
    let voted_moved = ballot(&w, &moved, 2, ListVersion::FIRST);
    let change = signed(
        &w.mesh,
        &proposal,
        &[
            (
                b,
                vec![cast(&first, &voted_first), cast(&moved, &voted_moved)],
            ),
            (
                c,
                vec![cast(&first, &voted_first), cast(&moved, &voted_moved)],
            ),
        ],
        &[b, joiner],
    )?;
    let entry = w.mesh.change_nodes(b, &change)?;
    for node in [a, b, c, joiner] {
        assert_eq!(w.mesh.deliver(node, &entry)?, Verdict::Accepted);
    }
    let second = ListVersion::FIRST.next().ok_or("no second list version")?;
    assert_eq!(w.mesh.list_version(a, w.owner)?, second);
    let stale = relaxed("resource", "holder", b"a, from its old view")?;
    assert_eq!(
        w.mesh.vote(a, &ballot(&w, &stale, 3, ListVersion::FIRST))?,
        None
    );
    assert_eq!(w.mesh.vote(c, &ballot(&w, &stale, 3, second))?, None);
    assert!(w.mesh.vote(a, &ballot(&w, &stale, 3, second))?.is_some());
    assert!(
        w.mesh
            .vote(joiner, &ballot(&w, &stale, 3, second))?
            .is_some()
    );
    Ok(())
}

/// Two groups of nodes, each close together and far from the other, cannot
/// both assign the same resource
#[test]
#[ignore = "needs strict commit: votes gathered between nodes, each voter keeping its promise"]
fn two_separate_groups() -> Outcome {
    for near_first in [true, false] {
        let (mut w, [near, far_one, far_two]) = World::trio()?;
        let here = relaxed("resource", "holder", b"near")?;
        let there = relaxed("resource", "holder", b"far")?;

        // A group of one is refused for its count.
        let alone = w
            .mesh
            .commit_strict(near, w.project, &here, RecordVersion(1), &[near])?;
        assert!(matches!(
            alone.verdict,
            Verdict::Refused(Refusal::NoMajority(MajorityRefused::Minority { .. }))
        ));

        // The two groups race for version 1, and far_one can reach both.
        let near_group = [near, far_one];
        let far_group = [far_one, far_two];
        let race = [
            (near, &here, &near_group[..]),
            (far_one, &there, &far_group[..]),
        ];
        let [early, late] = if near_first {
            race
        } else {
            let [x, y] = race;
            [y, x]
        };
        let won = w
            .mesh
            .commit_strict(early.0, w.project, early.1, RecordVersion(1), early.2)?;
        let lost = w
            .mesh
            .commit_strict(late.0, w.project, late.1, RecordVersion(1), late.2)?;
        assert_eq!(won.verdict, Verdict::Accepted);
        assert!(matches!(
            lost.verdict,
            Verdict::Refused(Refusal::NoMajority(_))
        ));
        assert_eq!(lost.entry, None);
        assert_eq!(
            w.mesh
                .vote(far_one, &ballot(&w, late.1, 1, ListVersion::FIRST))?,
            None
        );

        let winner = won.entry.ok_or("the commit wrote no entry")?;
        for node in [near, far_one, far_two] {
            w.mesh.deliver(node, &winner)?;
            assert_eq!(
                w.mesh.shown(node, w.project, "resource", "holder")?,
                Shown::Value(if near_first {
                    b"near".to_vec()
                } else {
                    b"far".to_vec()
                })
            );
        }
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

const RECEIPTS_ONLY: Roles = Roles {
    signs: Signs::Receipts,
    hosts_proof_page: false,
};

/// An owner founded with `voter` and the receipt signer `keeper`, two ranked
/// recovery keys and an undo window. Answers the owner, its founding, the
/// keys from highest to lowest, and the window.
fn founded(
    mesh: &mut Mesh,
    voter: Who,
    keeper: Who,
) -> Outcome<(
    myko_entry::PrincipalId,
    myko_entry::Entry,
    [Keypair; 2],
    Millis,
)> {
    founded_with(mesh, voter, &[keeper])
}

/// As `founded`, with every node in `keepers` a receipt signer.
fn founded_with(
    mesh: &mut Mesh,
    voter: Who,
    keepers: &[Who],
) -> Outcome<(
    myko_entry::PrincipalId,
    myko_entry::Entry,
    [Keypair; 2],
    Millis,
)> {
    let ranked = [Keypair::from_seed(&[1; 32]), Keypair::from_seed(&[2; 32])];
    let window = Millis(10_000);
    let mut members = vec![mesh.member(voter, EVERY_ROLE)?];
    for keeper in keepers {
        members.push(mesh.member(*keeper, RECEIPTS_ONLY)?);
    }
    let nodes = NodeList::new(members)?;
    let (owner, founding) = mesh.node_mut(voter)?.found_principal(FoundPrincipal {
        nodes,
        recovery: ranked.iter().map(Keypair::public).collect(),
        undo_window: window,
    })?;
    Ok((owner, founding, ranked, window))
}

/// A stolen lower recovery key replaces the designated nodes. A higher key
/// voids the change inside the window. Every node ends on the higher key’s
/// list, entries that relied on the voided change are held, and no key is
/// frozen as a fork. A void signed after the window has passed is refused.
/// The case runs again with the old voters gone, and the window is judged by
/// a receipt signer from the earlier list
#[test]
#[ignore = "needs recovery: ranked recovery keys and the undo window"]
fn recovery_inside_the_undo_window() -> Outcome {
    let mut mesh = Mesh::new();
    let [honest, keeper, thief, witness] = [
        mesh.start("honest")?,
        mesh.start("keeper")?,
        mesh.start("thief")?,
        mesh.start("witness")?,
    ];
    let (owner, founding, [higher, lower], window) = founded(&mut mesh, honest, keeper)?;
    let original = mesh.node(honest)?.designated(&owner)?;
    let at_owner = Root::Principal(owner);
    for node in [keeper, thief, witness] {
        assert_eq!(mesh.deliver(node, &founding)?, Verdict::Accepted);
    }
    let (project, project_founding) = mesh.found_thing(honest, owner, &note())?;
    let project = Root::Thing(project);
    // The theft replaces the voter. The keeper stays, so it is a receipt
    // signer on the earlier list who is not among the nodes replaced.
    let stolen_list = [(thief, EVERY_ROLE), (keeper, RECEIPTS_ONLY)];
    let second = ListVersion::FIRST.next().ok_or("no second list version")?;

    // Inside the window: the keeper's receipt starts it, and the void comes
    // before it closes.
    let theft = mesh.recover(&lower, owner, &stolen_list)?;
    assert_eq!(mesh.deliver(keeper, &theft)?, Verdict::Accepted);
    let started = mesh.receipt(keeper, at_owner)?;
    let relied = mesh.forge_on_list(
        thief,
        owner,
        project,
        relaxed("note", "title", b"stolen")?,
        second,
    )?;
    mesh.advance(window.0.saturating_div(2));
    let void = mesh.void(&higher, &theft)?;
    for node in [honest, keeper, thief, witness] {
        for entry in [&project_founding, &theft, &started, &relied, &void] {
            mesh.deliver(node, entry)?;
        }
        assert_eq!(mesh.node(node)?.designated(&owner)?, original);
        assert_eq!(mesh.shelf(node, &relied)?, Some(Shelf::Held));
        for key in [honest, keeper, thief, witness] {
            assert!(!mesh.node(node)?.is_frozen(&mesh.node(key)?.key()));
        }
        for key in [&higher, &lower] {
            assert!(!mesh.node(node)?.is_frozen(&key.public()));
        }
    }

    // After the window: the keeper's receipt started it, and it has closed.
    let second_theft = mesh.recover(&lower, owner, &stolen_list)?;
    assert_eq!(mesh.deliver(keeper, &second_theft)?, Verdict::Accepted);
    let covers = mesh.receipt(keeper, at_owner)?;
    mesh.advance(window.0.saturating_add(1));
    let too_late = mesh.void(&higher, &second_theft)?;
    for node in [honest, witness] {
        for entry in [&second_theft, &covers] {
            mesh.deliver(node, entry)?;
        }
        assert_eq!(
            mesh.deliver(node, &too_late)?,
            Verdict::Refused(Refusal::WindowClosed)
        );
    }

    // The control: with no receipt from the earlier list, the window never
    // starts, however much time passes. A receipt from the thief, who is on
    // the new list, does not start it.
    let (mut mesh, [voter, keeper, thief, witness]) = fresh_four()?;
    let (owner, founding, [higher, lower], window) = founded(&mut mesh, voter, keeper)?;
    let original = mesh.node(voter)?.designated(&owner)?;
    for node in [keeper, thief, witness] {
        assert_eq!(mesh.deliver(node, &founding)?, Verdict::Accepted);
    }
    let theft = mesh.recover(
        &lower,
        owner,
        &[(thief, EVERY_ROLE), (keeper, RECEIPTS_ONLY)],
    )?;
    assert_eq!(mesh.deliver(thief, &theft)?, Verdict::Accepted);
    let own_receipt = mesh.receipt(thief, Root::Principal(owner))?;
    mesh.advance(window.0.saturating_mul(3));
    let void = mesh.void(&higher, &theft)?;
    for entry in [&theft, &own_receipt] {
        mesh.deliver(witness, entry)?;
    }
    assert_eq!(mesh.deliver(witness, &void)?, Verdict::Accepted);
    assert_eq!(mesh.node(witness)?.designated(&owner)?, original);

    // Rank: a void signed by a lower or an equal key is refused. Each pair
    // runs on a mesh of its own, so the recovery and the void are the first
    // entries their keys sign and the receiver holds all that comes before.
    // The pairs are (recovery key, void key): lower by lower, higher by
    // higher, higher by lower.
    for (recovers_higher, voids_higher) in [(false, false), (true, true), (true, false)] {
        let (mut mesh, [voter, keeper, thief, _]) = fresh_four()?;
        let (owner, founding, [higher, lower], _) = founded(&mut mesh, voter, keeper)?;
        let stolen_list = [(thief, EVERY_ROLE), (keeper, RECEIPTS_ONLY)];
        let pick = |higher_key: bool| if higher_key { &higher } else { &lower };
        let recovery = mesh.recover(pick(recovers_higher), owner, &stolen_list)?;
        let void = mesh.void(pick(voids_higher), &recovery)?;
        let receiver = mesh.start("rank receiver")?;
        assert_eq!(mesh.deliver(receiver, &founding)?, Verdict::Accepted);
        assert_eq!(mesh.deliver(receiver, &recovery)?, Verdict::Accepted);
        assert_eq!(
            mesh.deliver(receiver, &void)?,
            Verdict::Refused(Refusal::NotOutranked)
        );
    }

    // The second run: the old voter and one receipt signer are gone, both
    // replaced by the recovery. The window is judged by the receipt signer
    // the recovery leaves in place. The replaced signer's earlier receipt
    // would have closed the window, and does not.
    let mut mesh = Mesh::new();
    let [gone, replaced, kept, thief, witness] = [
        mesh.start("gone voter")?,
        mesh.start("replaced keeper")?,
        mesh.start("kept keeper")?,
        mesh.start("thief")?,
        mesh.start("witness")?,
    ];
    let (owner, founding, [higher, lower], window) =
        founded_with(&mut mesh, gone, &[replaced, kept])?;
    let original = mesh.node(gone)?.designated(&owner)?;
    for node in [replaced, kept, thief, witness] {
        assert_eq!(mesh.deliver(node, &founding)?, Verdict::Accepted);
    }
    let stolen_list = [(thief, EVERY_ROLE), (kept, RECEIPTS_ONLY)];
    let theft = mesh.recover(&lower, owner, &stolen_list)?;
    for node in [replaced, kept] {
        assert_eq!(mesh.deliver(node, &theft)?, Verdict::Accepted);
    }
    let replaced_receipt = mesh.receipt(replaced, Root::Principal(owner))?;
    mesh.advance(window.0.saturating_mul(3).saturating_div(4));
    let kept_receipt = mesh.receipt(kept, Root::Principal(owner))?;
    // Past the window as the replaced signer started it, inside it as the
    // kept signer started it.
    mesh.advance(window.0.saturating_div(2));
    let void = mesh.void(&higher, &theft)?;
    for entry in [&theft, &replaced_receipt, &kept_receipt] {
        mesh.deliver(witness, entry)?;
    }
    assert_eq!(mesh.deliver(witness, &void)?, Verdict::Accepted);
    assert_eq!(mesh.node(witness)?.designated(&owner)?, original);
    for key in [&higher, &lower] {
        assert!(!mesh.node(witness)?.is_frozen(&key.public()));
    }

    // And past the window as the kept signer judged it.
    let later_theft = mesh.recover(&lower, owner, &stolen_list)?;
    assert_eq!(mesh.deliver(kept, &later_theft)?, Verdict::Accepted);
    let covers = mesh.receipt(kept, Root::Principal(owner))?;
    mesh.advance(window.0.saturating_add(1));
    let too_late = mesh.void(&higher, &later_theft)?;
    for entry in [&later_theft, &covers] {
        mesh.deliver(witness, entry)?;
    }
    assert_eq!(
        mesh.deliver(witness, &too_late)?,
        Verdict::Refused(Refusal::WindowClosed)
    );
    Ok(())
}

fn fresh_four() -> Outcome<(Mesh, [Who; 4])> {
    let mut mesh = Mesh::new();
    let nodes = [
        mesh.start("first voter")?,
        mesh.start("keeper")?,
        mesh.start("thief")?,
        mesh.start("witness")?,
    ];
    Ok((mesh, nodes))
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
    let voted = ballot(&w, &decided, 1, ListVersion::FIRST);
    let cast_votes = vec![cast(&decided, &voted)];

    let proposal = ListProposal {
        owner: w.owner,
        from: ListVersion::FIRST,
        nodes: list(&w.mesh, &[c, joiner, absent])?,
    };
    let old_signers = [(a, cast_votes.clone()), (b, cast_votes)];

    // A new voter that holds the entry a and b decided does not sign a
    // change in which they leave out their votes. Given their votes, it
    // signs.
    assert_eq!(w.mesh.deliver(joiner, &under_old_list)?, Verdict::Accepted);
    let silent = signed(&w.mesh, &proposal, &[(a, Vec::new()), (b, Vec::new())], &[])?;
    assert_eq!(
        w.mesh.sign_incoming(joiner, &proposal, silent.outgoing())?,
        None
    );
    let complete = signed(&w.mesh, &proposal, &old_signers, &[])?;
    assert!(
        w.mesh
            .sign_incoming(joiner, &proposal, complete.outgoing())?
            .is_some()
    );

    let old_only = signed(&w.mesh, &proposal, &old_signers, &[])?;
    let new_only = signed(&w.mesh, &proposal, &[], &[joiner, absent])?;
    let old_only_entry = w.mesh.change_nodes(a, &old_only)?;
    // NOTE(ts): written by a designated node, so the only fault is the
    // missing old majority.
    let new_only_entry = w.mesh.change_nodes(a, &new_only)?;
    for node in [b, c] {
        assert_eq!(
            w.mesh.deliver(node, &old_only_entry)?,
            Verdict::Refused(Refusal::ListChange(ListChangeRefused::New(
                MajorityRefused::Minority {
                    signed: 0,
                    voters: 3
                }
            )))
        );
        assert_eq!(
            w.mesh.deliver(node, &new_only_entry)?,
            Verdict::Refused(Refusal::ListChange(ListChangeRefused::Old(
                MajorityRefused::Minority {
                    signed: 0,
                    voters: 3
                }
            )))
        );
    }
    assert!(matches!(
        old_only.verify(&old),
        Err(ListChangeRefused::New(MajorityRefused::Minority { .. }))
    ));
    assert!(matches!(
        new_only.verify(&old),
        Err(ListChangeRefused::Old(MajorityRefused::Minority { .. }))
    ));
    let change = signed(&w.mesh, &proposal, &old_signers, &[joiner, absent])?;
    assert_eq!(change.verify(&old), Ok(()));

    // Signed, not learned: b signs the change itself and, before any entry
    // carrying it reaches b, votes on nothing under the old list. c has not
    // signed, and still votes under it.
    w.mesh.sign_outgoing(b, &proposal)?;
    let unrelated = relaxed("other", "holder", b"x")?;
    assert_eq!(
        w.mesh
            .vote(b, &ballot(&w, &unrelated, 1, ListVersion::FIRST))?,
        None
    );
    assert!(
        w.mesh
            .vote(c, &ballot(&w, &unrelated, 1, ListVersion::FIRST))?
            .is_some()
    );

    let entry = w.mesh.change_nodes(a, &change)?;
    let second = ListVersion::FIRST.next().ok_or("no second list version")?;
    for node in [a, b, c, joiner] {
        assert_eq!(w.mesh.deliver(node, &entry)?, Verdict::Accepted);
        assert_eq!(w.mesh.list_version(node, w.owner)?, second);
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
    assert_eq!(w.mesh.list_version(absent, w.owner)?, second);
    assert_eq!(w.mesh.shelf(absent, &later)?, Some(Shelf::Accepted));
    assert_eq!(w.mesh.deliver(absent, &under_old_list)?, Verdict::Accepted);

    // A signed the change, so it signs nothing more under the old list. It
    // is not on the new list either.
    assert_eq!(
        w.mesh
            .vote(a, &ballot(&w, &decided, 2, ListVersion::FIRST))?,
        None
    );
    let voted_second = ballot(&w, &decided, 2, second);
    assert!(w.mesh.vote(c, &voted_second)?.is_some());

    // A third list. A node that missed both changes walks through both,
    // in order, when an entry names the third list.
    let extra = w.mesh.start("f")?;
    w.join(extra)?;
    let onward = ListProposal {
        owner: w.owner,
        from: second,
        nodes: list(&w.mesh, &[c, absent, extra])?,
    };
    let next_change = signed(
        &w.mesh,
        &onward,
        &[
            (c, vec![cast(&decided, &voted_second)]),
            (joiner, Vec::new()),
        ],
        &[c, extra],
    )?;
    let next_entry = w.mesh.change_nodes(c, &next_change)?;
    let third = second.next().ok_or("no third list version")?;
    // The new node holds the second list before the third arrives. The
    // walker below holds neither, so the two show one entry accepted and
    // one waiting.
    assert_eq!(w.mesh.deliver(extra, &entry)?, Verdict::Accepted);
    for node in [c, joiner, absent, extra] {
        assert_eq!(w.mesh.deliver(node, &next_entry)?, Verdict::Accepted);
    }
    let walker = w.mesh.start("walker")?;
    w.join(walker)?;
    let newest = w
        .mesh
        .write(c, w.project, "note", "title", b"under the third list")?;
    assert!(matches!(
        w.mesh.deliver(walker, &newest)?,
        Verdict::Pending(_)
    ));
    assert!(matches!(
        w.mesh.deliver(walker, &next_entry)?,
        Verdict::Pending(_)
    ));
    assert_eq!(w.mesh.deliver(walker, &entry)?, Verdict::Accepted);
    assert_eq!(w.mesh.list_version(walker, w.owner)?, third);
    assert_eq!(w.mesh.shelf(walker, &next_entry)?, Some(Shelf::Accepted));
    // `later` comes before `newest` in its chain, so `newest` stands once it
    // arrives.
    assert_eq!(w.mesh.deliver(walker, &later)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(walker, &newest)?, Some(Shelf::Accepted));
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
