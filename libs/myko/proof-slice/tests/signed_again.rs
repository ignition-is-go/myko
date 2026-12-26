//! Voters of one list sign what is true under another one.
//!
//! A decision names its list in the bytes that name it. So their votes are for
//! another decision, or for none, and what is true stays as it is. That holds
//! for a list that ended before and for one that came after.

#![allow(
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod by_hand;

use std::collections::BTreeMap;

use by_hand::{carried, newcomer, signed, sync, verdict};
use myko_entry::{
    Act, Decision, DecisionId, Delivery, Entry, EntryId, Finished, Leaf, ListChange, Motion,
    NodeList, RecordChange, RecordVersion, Root,
};
use myko_node::{Awaiting, Refusal, Removing, Shown, Verdict};
use myko_proof_slice::{Disk as _, EVERY_ROLE, Outcome, Who, World, head_of, note, relaxed};

/// How voters of one list sign what another one decided.
#[derive(Debug, Clone, Copy)]
enum Again {
    /// The same changes at the same place, made under their own list.
    Made,
    /// Their votes, on the decision as it is.
    Voted,
}

const BOTH: [Again; 2] = [Again::Made, Again::Voted];

/// `truth` once more, with votes of `by` as voters of `list`.
fn again(
    w: &World,
    how: Again,
    truth: &Finished,
    list: DecisionId,
    by: &[Who],
) -> Outcome<Finished> {
    let one = &truth.decision;
    let decision = match how {
        Again::Voted => one.clone(),
        Again::Made => {
            let leaves = one.leaves().to_vec();
            Decision::new(w.owner, list, one.below(), one.seed(), leaves).ok_or("its changes")?
        }
    };
    assert_ne!(list, one.under());
    let first = *by.first().ok_or("nobody votes")?;
    let proof = w.mesh.proof(first, &decision, list, by)?;
    Ok(Finished { decision, proof })
}

/// The one entry of `by` that carries `finished`.
fn entry(w: &World, by: Who, finished: &Finished) -> Outcome<Entry> {
    let mut entries = carried(w, by, finished)?;
    let one = entries.pop().ok_or("one entry")?;
    assert!(entries.is_empty());
    Ok(one)
}

fn hands_over(w: &World, to: Who, last_in_root: DecisionId) -> Outcome<Leaf> {
    let nodes = NodeList::new(vec![w.mesh.member(to, EVERY_ROLE)?])?;
    Ok(Leaf {
        root: Root::Principal(w.owner),
        last_in_root,
        act: Act::List(Box::new(ListChange::new(nodes, Vec::new(), Vec::new()))),
    })
}

fn version(w: &World, number: u64, last: DecisionId, value: &[u8]) -> Outcome<Leaf> {
    sets(w, "job", (number, last), last, value)
}

/// The version `number` of one job, after `last`.
fn sets(
    w: &World,
    job: &str,
    (number, last): (u64, DecisionId),
    last_in_root: DecisionId,
    value: &[u8],
) -> Outcome<Leaf> {
    Ok(Leaf {
        root: w.project,
        last_in_root,
        act: Act::Change(Box::new(RecordChange {
            last,
            version: RecordVersion(number),
            motion: Motion::from(&relaxed(job, "holder", value)?),
        })),
    })
}

/// Hands a new node `entries` in this order, and answers what it says of
/// `asked`, before and after a restart.
fn read(
    w: &mut World,
    name: &str,
    entries: &[&Entry],
    asked: &[&Entry],
) -> Outcome<(Vec<Verdict>, Shown, DecisionId)> {
    let reader = newcomer(w, name)?;
    for entry in entries {
        w.mesh.deliver(reader, entry)?;
    }
    let says = |w: &World| -> Outcome<_> {
        let verdicts = asked.iter().map(|entry| verdict(w, reader, entry));
        Ok((
            verdicts.collect::<Outcome<Vec<_>>>()?,
            w.mesh.shown(reader, w.project, "job", "holder")?,
            w.mesh.list_known(reader, w.owner)?,
        ))
    };
    let said = says(w)?;
    w.mesh.audited(reader)?;
    w.mesh.restart(reader)?;
    assert_eq!(says(w)?, said, "{name}: a restart changes nothing");
    Ok(said)
}

/// Shows a reader `truth` with `lie` at every place in the order. It accepts
/// all that is true each time, shows `value`, follows `newest`, and refuses the
/// lie.
fn is_seen_through(
    w: &mut World,
    truth: &[Entry],
    lie: &Entry,
    (value, newest): (&[u8], DecisionId),
) -> Outcome {
    for at in 0..=truth.len() {
        let mut order: Vec<&Entry> = truth.iter().collect();
        order.insert(at, lie);
        let mut asked: Vec<&Entry> = truth.iter().collect();
        asked.push(lie);
        let (verdicts, shown, known) = read(w, &format!("reader {at}"), &order, &asked)?;
        let (of_the_lie, of_the_truth) = verdicts.split_last().ok_or("answers")?;
        assert!(
            of_the_truth.iter().all(|one| *one == Verdict::Accepted),
            "at {at}: {of_the_truth:?}"
        );
        assert_eq!(shown, Shown::Value(value.to_vec()), "at {at}");
        assert_eq!(known, newest, "at {at}");
        assert!(
            matches!(of_the_lie, Verdict::Refused(_)),
            "at {at}: {of_the_lie:?}"
        );
    }
    Ok(())
}

/// The founding list ends with c alone on the next one. c decides two versions
/// of a record, and changes the list once more. Then a and b, a majority of the
/// first list, sign one of these again. It takes away neither that decision nor
/// one below it, wherever in the order their entry comes.
#[test]
fn voters_that_left_take_no_true_decision_away() -> Outcome {
    // Made under the first list, the last one is a second change of that list.
    // A reader follows the first that it holds, and says that it holds two.
    let made = [(Again::Made, 0), (Again::Made, 1)];
    let voted = [0, 1, 2].map(|which| (Again::Voted, which));
    for (how, which) in made.into_iter().chain(voted) {
        let (mut w, [c, a, b]) = World::trio()?;
        let founding = DecisionId::founding(&w.owner);
        let hand = hands_over(&w, c, founding)?;
        let first = signed(&w, founding, founding, vec![hand], &[a, b])?;
        let list = first.decision.id();
        let one = vec![version(&w, 1, founding, b"one")?];
        let one = signed(&w, list, list, one, &[c])?;
        let two = vec![version(&w, 2, one.decision.id(), b"two")?];
        let two = signed(&w, list, one.decision.id(), two, &[c])?;
        let ends = vec![hands_over(&w, c, list)?];
        let ends = signed(&w, list, two.decision.id(), ends, &[c])?;
        let truth = [
            entry(&w, a, &first)?,
            entry(&w, c, &one)?,
            entry(&w, c, &two)?,
            entry(&w, c, &ends)?,
        ];
        let once_more = again(&w, how, [&one, &two, &ends][which], founding, &[a, b])?;
        let lie = entry(&w, b, &once_more)?;
        is_seen_through(&mut w, &truth, &lie, (b"two", ends.decision.id()))?;
    }
    Ok(())
}

/// The voters of a later list sign a version again that the list before
/// decided. As long as their list is in force they are believed about the place
/// as well. Its end shows that it is not one of theirs. The true one stays all
/// the time.
#[test]
fn voters_to_come_take_no_true_decision_away() -> Outcome {
    for how in BOTH {
        let (mut w, [c, a, b]) = World::trio()?;
        let founding = DecisionId::founding(&w.owner);
        let one = vec![version(&w, 1, founding, b"one")?];
        let one = signed(&w, founding, founding, one, &[a, b])?;
        let hand = vec![hands_over(&w, c, founding)?];
        let first = signed(&w, founding, one.decision.id(), hand, &[a, b])?;
        let list = first.decision.id();
        let ends = vec![hands_over(&w, c, list)?];
        let ends = signed(&w, list, list, ends, &[c])?;
        let truth = [
            entry(&w, a, &one)?,
            entry(&w, a, &first)?,
            entry(&w, c, &ends)?,
        ];
        let lie = entry(&w, b, &again(&w, how, &one, list, &[c])?)?;
        is_seen_through(&mut w, &truth, &lie, (b"one", ends.decision.id()))?;
    }
    Ok(())
}

/// c, alone on the list, removes the key of b. a and b sign that removal again
/// under the list that ended. A reader that hears them first refuses what b
/// writes afterwards, as one does that hears the truth first.
#[test]
fn a_removed_key_does_not_take_its_removal_away() -> Outcome {
    for how in BOTH {
        let (mut w, [a, b, c]) = World::trio()?;
        let (owner, project) = (w.owner, w.project);
        let founding = DecisionId::founding(&owner);
        w.mesh.change_list(a, owner, &[(c, EVERY_ROLE)], &[b, c])?;
        let second = w.mesh.list_known(c, owner)?;
        let key = w.mesh.node(b)?.key();
        let removing = Removing::Here(Vec::new());
        let removed = w.mesh.remove_key(c, project, key, removing, &[])?;
        assert!(!removed.is_empty());
        let (removal, list) = w.mesh.node(c)?.newest_decision(owner)?;
        assert_eq!(list, second);
        let truth = w.mesh.node(c)?.finished(owner, &removal)?;
        let truth = truth.ok_or("c holds its decision")?;
        let by_a = carried(&w, a, &again(&w, how, &truth, founding, &[a, b])?)?;
        let row = relaxed("note", "title", b"by the removed key")?;
        let late = w.mesh.forge_on_list(b, owner, project, row, founding)?;

        let honest = newcomer(&mut w, "hears the truth first")?;
        sync(&mut w, c, honest)?;
        sync(&mut w, a, honest)?;
        let misled = newcomer(&mut w, "hears the others first")?;
        sync(&mut w, a, misled)?;
        for reader in [honest, misled] {
            for entry in &by_a {
                w.mesh.deliver(reader, entry)?;
            }
        }
        sync(&mut w, c, misled)?;
        for reader in [honest, misled] {
            assert_eq!(w.mesh.list_known(reader, owner)?, second);
            let said = w.mesh.deliver(reader, &late)?;
            assert!(matches!(said, Verdict::NotInForce(_)), "{how:?}: {said:?}");
            w.mesh.audited(reader)?;
        }
    }
    Ok(())
}

/// Two readers get the entries of a decision that names two earlier ones under
/// one root. No voter that keeps the rules signs that. They answer the same of
/// what lies below, whichever entry comes first.
#[test]
fn a_decision_that_names_two_before_it_leads_everybody_the_same_way() -> Outcome {
    let (mut w, [c, a, b]) = World::trio()?;
    let founding = DecisionId::founding(&w.owner);
    let sets =
        |w: &World, job: &str, last: DecisionId| sets(w, job, (1, founding), last, job.as_bytes());
    let one = vec![sets(&w, "one", founding)?];
    let one = signed(&w, founding, founding, one, &[a, b])?;
    let beside = vec![sets(&w, "beside", founding)?];
    let beside = signed(&w, founding, founding, beside, &[a, b])?;
    let torn = vec![
        sets(&w, "job", one.decision.id())?,
        sets(&w, "two", founding)?,
    ];
    let torn = signed(&w, founding, one.decision.id(), torn, &[a, b])?;
    let ends = vec![
        hands_over(&w, c, founding)?,
        sets(&w, "last", torn.decision.id())?,
    ];
    let ends = signed(&w, founding, torn.decision.id(), ends, &[a, b])?;
    let mut entries = vec![entry(&w, a, &one)?, entry(&w, a, &beside)?];
    entries.extend(carried(&w, a, &torn)?);
    entries.extend(carried(&w, a, &ends)?);
    assert_eq!(entries.len(), 6);
    let asked: Vec<&Entry> = entries.iter().collect();
    // Each part of the entries as well, so that a way stops at every place.
    let mut said: BTreeMap<usize, (Vec<Option<Verdict>>, Shown)> = BTreeMap::new();
    let mut dice = Dice(7);
    for round in 0..160 {
        let part = 1 + dice.below(63);
        let mut order: Vec<&Entry> = (0..6)
            .filter(|at| part & (1 << at) != 0)
            .map(|at| asked[at])
            .collect();
        for at in (1..order.len()).rev() {
            order.swap(at, dice.below(at + 1));
        }
        let reader = newcomer(&mut w, &format!("reader {round}"))?;
        // The first entry of a chain makes it known. The others wait for it.
        for _ in 0..order.len() {
            for entry in &order {
                w.mesh.deliver(reader, entry)?;
            }
        }
        let node = w.mesh.node(reader)?;
        let verdicts = asked
            .iter()
            .map(|entry| node.standing_of(&entry.header().id()))
            .map(|standing| standing.map(|standing| standing.verdict))
            .collect();
        let answer = (verdicts, w.mesh.shown(reader, w.project, "job", "holder")?);
        let first = said.entry(part).or_insert_with(|| answer.clone());
        assert_eq!(*first, answer, "{part:b}");
    }
    Ok(())
}

/// Shows a new reader each order of `entries`, and answers what each of them is
/// then. It is the same in every order.
fn in_every_order(w: &mut World, entries: &[&Entry]) -> Outcome<Vec<Verdict>> {
    let mut orders: Vec<Vec<usize>> = vec![Vec::new()];
    for next in 0..entries.len() {
        orders = orders
            .iter()
            .flat_map(|order| {
                (0..=order.len()).map(move |at| {
                    let mut order = order.clone();
                    order.insert(at, next);
                    order
                })
            })
            .collect();
    }
    let mut said = None;
    for order in &orders {
        let order: Vec<&Entry> = order.iter().map(|at| entries[*at]).collect();
        let (verdicts, ..) = read(w, "reader", &order, entries)?;
        assert_eq!(*said.get_or_insert_with(|| verdicts.clone()), verdicts);
    }
    Ok(said.ok_or("an order")?)
}

/// The change that ends the list of c names a decision of the list before as the
/// one below it. No voter that keeps the rules signs that. It says nothing of
/// what c decided, so that waits for everybody and is not refused.
#[test]
fn an_end_that_skips_the_start_of_its_list_places_nothing() -> Outcome {
    let (mut w, [c, a, b]) = World::trio()?;
    let founding = DecisionId::founding(&w.owner);
    let one = vec![version(&w, 1, founding, b"one")?];
    let one = signed(&w, founding, founding, one, &[a, b])?;
    let hand = vec![hands_over(&w, c, founding)?];
    let first = signed(&w, founding, one.decision.id(), hand, &[a, b])?;
    let list = first.decision.id();
    let two = vec![version(&w, 2, one.decision.id(), b"two")?];
    let two = signed(&w, list, list, two, &[c])?;
    let ends = vec![hands_over(&w, c, one.decision.id())?];
    let ends = signed(&w, list, one.decision.id(), ends, &[c])?;
    let entries = [
        entry(&w, a, &one)?,
        entry(&w, b, &first)?,
        entry(&w, c, &two)?,
        entry(&w, c, &ends)?,
    ];
    let said = in_every_order(&mut w, &entries.each_ref())?;
    assert_eq!(said[0], Verdict::Accepted);
    assert!(
        matches!(said[2], Verdict::Pending(Awaiting::Decisions(_))),
        "{said:?}"
    );
    Ok(())
}

/// c, alone on the list in force, signs a version at a place of the list
/// before. It counts as long as that list is in force, since c could sign any
/// other as well. The end of the list takes it back.
#[test]
fn what_voters_in_force_make_up_is_taken_back_at_the_end() -> Outcome {
    let (mut w, [c, a, b]) = World::trio()?;
    let founding = DecisionId::founding(&w.owner);
    let first = vec![hands_over(&w, c, founding)?];
    let first = signed(&w, founding, founding, first, &[a, b])?;
    let list = first.decision.id();
    let made_up = vec![version(&w, 1, founding, b"made up")?];
    let made_up = signed(&w, list, founding, made_up, &[c])?;
    let ends = signed(&w, list, list, vec![hands_over(&w, c, list)?], &[c])?;
    let (first, made_up, ends) = (
        entry(&w, a, &first)?,
        entry(&w, b, &made_up)?,
        entry(&w, c, &ends)?,
    );
    let said = in_every_order(&mut w, &[&first, &made_up])?;
    assert_eq!(said, [Verdict::Accepted, Verdict::Accepted]);
    let said = in_every_order(&mut w, &[&first, &made_up, &ends])?;
    assert_eq!(said[0], Verdict::Accepted);
    assert!(matches!(said[1], Verdict::Refused(_)), "{said:?}");
    assert_eq!(said[2], Verdict::Accepted);
    Ok(())
}

struct Dice(u64);

impl Dice {
    const fn roll(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.roll()).unwrap_or(0) % bound.max(1)
    }
}

fn verdicts(w: &World, at: Who, ids: &[EntryId]) -> Outcome<BTreeMap<EntryId, Option<Verdict>>> {
    let node = w.mesh.node(at)?;
    Ok(ids
        .iter()
        .map(|id| (*id, node.standing_of(id).map(|standing| standing.verdict)))
        .collect())
}

/// A voter leaves, writes on, and its key is removed twice. The list changes
/// twice. Then the voters of each list sign what the others decided. Readers get
/// all of it in many orders, with restarts, and agree with the last voter.
#[test]
fn readers_agree_in_every_order() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let founding = DecisionId::founding(&owner);
    let mut line = Vec::new();
    let mut note_newest = |w: &World, at: Who| -> Outcome {
        let newest = w.mesh.node(at)?.newest_decision(owner)?.0;
        line.push(w.mesh.node(at)?.finished(owner, &newest)?.ok_or("held")?);
        Ok(())
    };
    let first_row = w.mesh.write(a, project, "note", "first", b"early")?;
    for to in [b, c] {
        w.mesh.deliver(to, &first_row)?;
    }
    let draft = relaxed("job", "holder", b"one")?;
    w.mesh
        .commit_strict(a, project, &draft, RecordVersion(1), &[b, c])?;
    note_newest(&w, b)?;
    let stay = [(b, EVERY_ROLE), (c, EVERY_ROLE)];
    w.mesh.change_list(b, owner, &stay, &[c])?;
    let second = w.mesh.list_known(b, owner)?;
    let row = relaxed("note", "title", b"from a node that left")?;
    let row = w.mesh.forge_on_list(a, owner, project, row, founding)?;
    let thing = w.mesh.forge_founding(a, owner, &note())?;
    for to in [b, c] {
        w.mesh.deliver(to, &row)?;
        w.mesh.deliver(to, &thing)?;
    }
    let key = w.mesh.node(a)?.key();
    let removing = Removing::Here(vec![head_of(&row)?]);
    w.mesh.remove_key(b, project, key, removing, &[c])?;
    note_newest(&w, b)?;
    let draft = relaxed("job", "holder", b"two")?;
    w.mesh
        .commit_strict(b, project, &draft, RecordVersion(2), &[c])?;
    note_newest(&w, b)?;
    let lower = Removing::Here(vec![head_of(&first_row)?]);
    w.mesh.remove_key(b, project, key, lower, &[c])?;
    note_newest(&w, b)?;
    w.mesh.change_list(b, owner, &[(c, EVERY_ROLE)], &[c])?;
    let draft = relaxed("job", "holder", b"three")?;
    w.mesh
        .commit_strict(c, project, &draft, RecordVersion(3), &[])?;
    note_newest(&w, c)?;
    w.mesh.audited(c)?;

    let mut all: Vec<Delivery> = w
        .mesh
        .node(c)?
        .journal()
        .everything()?
        .iter()
        .map(|record| record.delivery().clone())
        .collect();
    let mut lies = Vec::new();
    for truth in &line {
        for (list, by) in [(founding, [a, b]), (second, [b, c])] {
            if list == truth.decision.under() {
                continue;
            }
            for how in BOTH {
                lies.extend(carried(&w, a, &again(&w, how, truth, list, &by)?)?);
            }
        }
    }
    assert!(lies.len() > 16);
    let ids: Vec<EntryId> = all.iter().map(|one| one.header().id()).collect();
    let truth = verdicts(&w, c, &ids)?;
    all.extend(lies.iter().cloned().map(Delivery::Full));
    let mut dice = Dice(0x5eed_37ac_2d09);
    let mut of_the_lies = None;
    let lies: Vec<EntryId> = lies.iter().map(|lie| lie.header().id()).collect();
    // The harness compares a node with the reference at every step. Here it does
    // so once for each order.
    w.mesh.unaudited = true;
    for order in 0..60 {
        let reader = w.mesh.start(&format!("reader {order}"))?;
        let mut left: Vec<&Delivery> = all.iter().collect();
        while !left.is_empty() {
            let next = left.swap_remove(dice.below(left.len()));
            // An entry of a chain that is not known yet is not kept, so it is
            // handed over again later.
            if let Verdict::Refused(Refusal::UnknownChain(_)) =
                w.mesh.deliver_bytes(reader, &next.encode())?
            {
                left.push(next);
            } else if dice.below(25) == 0 {
                w.mesh.restart(reader)?;
            }
        }
        for _ in 0..2 {
            assert_eq!(verdicts(&w, reader, &ids)?, truth, "order {order}");
            let said = verdicts(&w, reader, &lies)?;
            assert!(
                said.values()
                    .all(|said| matches!(said, Some(Verdict::Refused(_) | Verdict::NotInForce(_)))),
                "order {order}: {said:?}"
            );
            assert_eq!(*of_the_lies.get_or_insert_with(|| said.clone()), said);
            assert!(w.mesh.audit(reader)?.is_empty(), "order {order}");
            w.mesh.restart(reader)?;
        }
    }
    Ok(())
}

/// What an entry shows gives the name of the decision with its list. Another
/// list in the same entry is another decision, without votes.
#[test]
fn an_entry_cannot_name_another_list() -> Outcome {
    let (w, [a, b, _]) = World::trio()?;
    let founding = DecisionId::founding(&w.owner);
    let one = vec![version(&w, 1, founding, b"one")?];
    let one = signed(&w, founding, founding, one, &[a, b])?;
    let (leaf, backing) = one.decision.shown(&one.proof).pop().ok_or("one change")?;
    assert_eq!(backing.under, founding);
    assert_eq!(backing.decision(w.owner, &leaf), one.decision.id());
    let nodes = [a, b].map(|who| w.mesh.member(who, EVERY_ROLE));
    let nodes = NodeList::new(nodes.into_iter().collect::<Outcome<Vec<_>>>()?)?;
    assert!(backing.verify(w.owner, &leaf, &nodes).is_ok());
    let mut other = backing;
    other.under = one.decision.id();
    assert_ne!(other.decision(w.owner, &leaf), one.decision.id());
    assert!(other.verify(w.owner, &leaf, &nodes).is_err());
    Ok(())
}
