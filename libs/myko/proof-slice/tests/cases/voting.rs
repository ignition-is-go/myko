use std::collections::{BTreeMap, BTreeSet, VecDeque};

use myko_entry::{
    Act, ChainId, Content, Decided, Decision, DecisionId, Entry, FoundPrincipal, Keypair, ListChange,
    MajorityRefused, Message, NodeId, NodeList, Opened, RecordVersion, Roles, Root, Signer as _,
    Signs,
};
use myko_journal::{Journal as _, Shelf};
use myko_node::{Draft, Refusal, Verdict, WriteError};
use myko_proof_slice::{EVERY_ROLE, Mesh, Outcome, Shown, Who, World, note, relaxed};

/// The decision of `draft` as version `record`, above what `at` holds.
fn next(w: &World, at: Who, draft: &Draft, record: u64) -> Outcome<Decision> {
    let leaf = w
        .mesh
        .leaf(at, w.owner, w.project, draft, RecordVersion(record))?;
    w.mesh.next_decision(at, w.owner, vec![leaf])
}

/// `at` asks the voters in `reachable` for what it lacks.
fn catch_up(w: &mut World, at: Who, reachable: &[Who]) -> Outcome {
    let owner = w.owner;
    let step = w.mesh.node_mut(at)?.catch_up(owner)?;
    w.mesh.carry_messages(at, step, reachable)?;
    Ok(())
}

fn sync(w: &mut World, from: Who, to: Who) -> Outcome {
    for chain in w.mesh.snapshot(from)?.chains()? {
        w.mesh.relay(from, to, &chain, None)?;
    }
    Ok(())
}

/// Voters A, B and C. A is cut off. B and C move to a new term. After
/// healing, A’s delayed effects are refused. A voter is replaced, and a stale
/// voter rejoins without acting on its old view
#[test]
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

    // C is replaced by a new voter. A is not asked, and has its old view.
    let joiner = w.mesh.start("d")?;
    w.join(joiner)?;
    let nodes = [a, b, joiner].map(|who| (who, EVERY_ROLE));
    let changed = w.mesh.change_list(b, w.owner, &nodes, &[c, joiner])?;
    assert!(!changed.is_empty());
    for node in [a, c, joiner] {
        sync(&mut w, b, node)?;
        for entry in &changed {
            assert_eq!(
                w.mesh
                    .node(node)?
                    .standing_of(&entry.header().id())
                    .map(|standing| standing.verdict),
                Some(Verdict::Accepted)
            );
        }
    }
    let second = w.mesh.list_known(b, w.owner)?;
    assert_ne!(second, DecisionId::founding(&w.owner));
    assert_eq!(w.mesh.list_known(a, w.owner)?, second);
    let stale = relaxed("resource", "holder", b"a, from its old view")?;
    // What A would decide above its old view, nobody on the new list signs.
    let old = next(&w, a, &stale, 3)?;
    for node in [b, joiner] {
        assert_eq!(w.mesh.vote(node, &old)?, None);
    }
    let fresh = next(&w, b, &stale, 3)?;
    assert_eq!(w.mesh.vote(a, &fresh)?, None, "it lacks the change");
    catch_up(&mut w, a, &[b])?;
    catch_up(&mut w, c, &[b])?;
    assert_eq!(w.mesh.vote(a, &old)?, None);
    assert_eq!(w.mesh.vote(c, &fresh)?, None, "it is a voter no more");
    assert!(w.mesh.vote(a, &fresh)?.is_some());
    assert!(w.mesh.vote(joiner, &fresh)?.is_some());
    Ok(())
}

/// Two groups of nodes, each close together and far from the other, cannot
/// both assign the same resource
#[test]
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
        let other = next(&w, late.0, late.1, 1)?;
        assert_eq!(w.mesh.vote(far_one, &other)?, None);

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

/// A stolen lower recovery key replaces the designated nodes. A higher key
/// takes them back, whenever that is: no window closes. Every node ends on
/// the higher key's list, entries that relied on the other are held, and no
/// key is frozen as a fork. A lower or an equal key takes nothing back
#[test]
#[ignore = "needs recovery: ranked recovery keys"]
fn a_higher_recovery_key_takes_the_owner_back() -> Outcome {
    // Which key recovers, and which one then takes back.
    for (recovers_higher, voids_higher, is_taken_back) in [
        (false, true, true),
        (false, false, false),
        (true, true, false),
        (true, false, false),
    ] {
        let mut mesh = Mesh::new();
        let [honest, keeper, thief, witness] = [
            mesh.start("honest")?,
            mesh.start("keeper")?,
            mesh.start("thief")?,
            mesh.start("witness")?,
        ];
        let ranked = [Keypair::from_seed(&[1; 32]), Keypair::from_seed(&[2; 32])];
        let [higher, lower] = &ranked;
        let nodes = NodeList::new(vec![
            mesh.member(honest, EVERY_ROLE)?,
            mesh.member(keeper, RECEIPTS_ONLY)?,
        ])?
        .recovered_by(ranked.iter().map(Keypair::public).collect())?;
        let (owner, founding) = mesh
            .node_mut(honest)?
            .found_principal(FoundPrincipal { nodes })?;
        let original = mesh.node(honest)?.designated(&owner)?;
        for node in [keeper, thief, witness] {
            assert_eq!(mesh.deliver(node, &founding)?, Verdict::Accepted);
        }
        let (project, project_founding) = mesh.found_thing(honest, owner, &note())?;
        let project = Root::Thing(project);
        let stolen_list = [(thief, EVERY_ROLE), (keeper, RECEIPTS_ONLY)];
        let pick = |is_higher: bool| if is_higher { higher } else { lower };
        let theft = mesh.recover(pick(recovers_higher), owner, &stolen_list)?;
        assert_eq!(mesh.deliver(keeper, &theft)?, Verdict::Accepted);
        assert_eq!(mesh.deliver(thief, &theft)?, Verdict::Accepted);
        let receipt = mesh.receipt(keeper, Root::Principal(owner))?;
        let list = mesh.list_known(thief, owner)?;
        let draft = relaxed("note", "title", b"stolen")?;
        let relied = mesh.forge_on_list(thief, owner, project, draft, list)?;
        mesh.advance(YEAR);
        let void = mesh.void(pick(voids_higher), &theft)?;
        for node in [honest, keeper, thief, witness] {
            for entry in [&project_founding, &theft, &receipt, &relied, &void] {
                mesh.deliver(node, entry)?;
            }
            let is_original = mesh.node(node)?.designated(&owner)? == original;
            assert_eq!(is_original, is_taken_back);
            let shelf = mesh.shelf(node, &relied)?;
            assert_eq!(shelf == Some(Shelf::Held), is_taken_back);
            for key in [honest, keeper, thief, witness] {
                assert!(!mesh.node(node)?.is_frozen(&mesh.node(key)?.key()));
            }
            for key in &ranked {
                assert!(!mesh.node(node)?.is_frozen(&key.public()));
            }
        }
    }
    Ok(())
}

const YEAR: u64 = 365 * 24 * 60 * 60 * 1_000;

/// The entry that carries the change of the list among `entries`.
fn of_the_list(entries: &[Entry]) -> Outcome<(Entry, ListChange, Decided)> {
    for entry in entries {
        let Opened::Content(Content::Decided(decided)) = entry.open()? else {
            continue;
        };
        if let Act::List(change) = &decided.leaf.act {
            return Ok((entry.clone(), (**change).clone(), (*decided).clone()));
        }
    }
    Err("no entry changes the list".into())
}

/// A change of the list needs the old majority, and every voter that it adds
/// accepts. A receiver that missed a list walks through it. A strict entry
/// decided under the old list still verifies. A voter that stated its receipts
/// for the change signs none until it is decided, and a voter that left
/// decides nothing more
#[test]
fn designated_node_change() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let [joiner, absent, extra, walker] = ["d", "e", "f", "walker"].map(|name| w.mesh.start(name));
    let (joiner, absent, extra, walker) = (joiner?, absent?, extra?, walker?);
    for node in [joiner, absent, extra, walker] {
        w.join(node)?;
    }
    let decided = relaxed("resource", "holder", b"a")?;
    let under_old_list = w
        .mesh
        .commit_strict(a, w.project, &decided, RecordVersion(1), &[b])?
        .entry
        .ok_or("version 1 is decided")?;

    // An added voter that does not answer keeps the list from changing, and
    // so does an old majority that does not.
    let nodes = [c, joiner, absent].map(|who| (who, EVERY_ROLE));
    let before = [a, b, c, joiner, absent].map(|who| w.mesh.snapshot(who));
    for reachable in [vec![b, c, joiner], vec![joiner, absent]] {
        assert_eq!(w.mesh.change_list(a, w.owner, &nodes, &reachable)?, []);
        for (who, disk) in [a, b, c, joiner, absent].into_iter().zip(&before) {
            let disk = disk.as_ref().map_err(ToString::to_string)?.clone();
            w.mesh.roll_back(who, disk)?;
        }
    }

    // b stated its receipts and signs none. c was not asked.
    let owner = w.owner;
    let project = w.project;
    let wanted = nodes
        .iter()
        .map(|(who, roles)| w.mesh.member(*who, *roles))
        .collect::<Outcome<Vec<_>>>()?;
    let step = w
        .mesh
        .node_mut(a)?
        .change_list(owner, NodeList::new(wanted)?)?;
    let from = w.mesh.node(a)?.id();
    let b_id = w.mesh.node(b)?.id();
    let up = [a, joiner, absent].map(|who| Ok((w.mesh.node(who)?.id(), who)));
    let up = up.into_iter().collect::<Outcome<BTreeMap<_, _>>>()?;
    let wants_receipts =
        |one: &Message| matches!(one, Message::Ask { wants, .. } if wants.receipts.is_some());
    let mut wire: VecDeque<_> = step
        .send
        .into_iter()
        .map(|(to, one)| (from, to, one))
        .collect();
    let mut to_b = None;
    while let Some((sender, to, one)) = wire.pop_front() {
        if to == b_id && wants_receipts(&one) {
            to_b = Some(one);
        } else if let Some(who) = up.get(&to) {
            let step = w.mesh.node_mut(*who)?.answer(sender, one)?;
            wire.extend(step.send.into_iter().map(|(next, one)| (to, next, one)));
        }
    }
    let ask = to_b.ok_or("b is asked for its receipts")?;
    let _ = w.mesh.node_mut(b)?.answer(from, ask)?;
    assert!(matches!(
        w.mesh.node_mut(b)?.sign_receipt(project),
        Err(WriteError::ReceiptsStated)
    ));
    w.mesh.receipt(c, project)?;

    // Asked again, everybody answers.
    let entries = w
        .mesh
        .change_list(a, owner, &nodes, &[b, c, joiner, absent])?;
    let (entry, change, proved) = of_the_list(&entries)?;
    let second = proved.decision();
    let old = w.mesh.node(walker)?.designated(&owner)?.ok_or("a list")?;
    let founding = DecisionId::founding(&owner);
    assert_eq!(proved.backing.verify(owner, &proved.leaf, &old), Ok(second));
    let by: BTreeSet<NodeId> = [joiner, absent]
        .iter()
        .map(|who| w.mesh.node(*who).map(myko_node::Node::id))
        .collect::<Outcome<_>>()?;
    assert!(ListChange::is_accepted(&old, &change.nodes, &by));
    for left_out in &by {
        let fewer = by.iter().filter(|id| *id != left_out).copied().collect();
        assert!(!ListChange::is_accepted(&old, &change.nodes, &fewer));
    }
    assert_eq!(proved.backing.proof.list, founding);
    for node in [a, b, c, joiner] {
        sync(&mut w, a, node)?;
        assert_eq!(w.mesh.list_known(node, owner)?, second);
    }

    // The walker missed the change. It walks through it when a later entry
    // names the new list.
    let later = w
        .mesh
        .write(c, project, "note", "title", b"under the new list")?;
    let first_of_c = w.mesh.snapshot(c)?;
    let chain = later.header().chain();
    w.mesh.relay(c, walker, &chain, None)?;
    assert_ne!(w.mesh.shelf(walker, &later)?, Some(Shelf::Accepted));
    let _ = first_of_c;
    w.mesh.relay(a, walker, &entry.header().chain(), None)?;
    assert_eq!(w.mesh.list_known(walker, owner)?, second);
    // The founder of the project left with that change. The part of it under
    // the project says that the project was there before.
    assert_ne!(w.mesh.shelf(walker, &later)?, Some(Shelf::Accepted));
    let of_a = ChainId::of(&w.mesh.node(a)?.key(), &project);
    w.mesh.relay(a, walker, &of_a, None)?;
    assert_eq!(w.mesh.shelf(walker, &later)?, Some(Shelf::Accepted));
    w.mesh
        .relay(a, walker, &under_old_list.header().chain(), None)?;
    assert_eq!(
        w.mesh.shelf(walker, &under_old_list)?,
        Some(Shelf::Accepted)
    );

    // a and b left. Neither signs for the new list, and c does.
    let unrelated = relaxed("other", "holder", b"x")?;
    let above = next(&w, c, &unrelated, 1)?;
    assert_eq!(w.mesh.vote(a, &above)?, None);
    assert_eq!(w.mesh.vote(b, &above)?, None);
    assert!(w.mesh.vote(c, &above)?.is_some());

    // A third list. A node that missed both changes walks through both, in
    // whatever order they come.
    let late = w.mesh.start("late")?;
    w.join(late)?;
    let onward = [c, absent, extra].map(|who| (who, EVERY_ROLE));
    let mut next_entries = Vec::new();
    for _ in 0..3 {
        next_entries = w
            .mesh
            .change_list(c, owner, &onward, &[joiner, absent, extra])?;
        if !next_entries.is_empty() {
            break;
        }
    }
    let (next_entry, _, next_proved) = of_the_list(&next_entries)?;
    let third = next_proved.decision();
    let newest = w
        .mesh
        .write(c, project, "note", "title", b"under the third list")?;
    w.mesh.relay(c, late, &next_entry.header().chain(), None)?;
    w.mesh.relay(c, late, &newest.header().chain(), None)?;
    assert_ne!(w.mesh.shelf(late, &newest)?, Some(Shelf::Accepted));
    assert_eq!(w.mesh.list_known(late, owner)?, founding);
    sync(&mut w, a, late)?;
    assert_eq!(w.mesh.list_known(late, owner)?, third);
    for entry in [&later, &newest, &next_entry] {
        assert_eq!(w.mesh.shelf(late, entry)?, Some(Shelf::Accepted));
    }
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
