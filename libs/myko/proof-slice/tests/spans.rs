//! The start and the end of a statement. Each kind that has an end has a
//! start, and one rule judges both.
//!
//! A write under a statement with a start or an end stands for good when a
//! receipt in force, from a receipt signer of the root's owner, covers it
//! and is dated from the start through the end. Failing that, it is held
//! as expired when such a receipt is dated after the end. Failing both, the
//! node's own clock answers: held before the start, held after the end,
//! and accepted for now between them.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    Access, ActsFor, Content, DecisionId, Entry, Grant, Holder, Lending, Link, Opens, Place,
    PrincipalId, Receipt, Roles, Root, Scope, Signer as _, Signs, Statement, WallTime,
};
use myko_journal::Shelf;
use myko_node::{Lapse, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, note, relaxed};

const START: u64 = 100;
const END: u64 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    NodeGrant,
    ActsFor,
    PersonGrant,
    Lending,
}

const KINDS: [Kind; 4] = [
    Kind::NodeGrant,
    Kind::ActsFor,
    Kind::PersonGrant,
    Kind::Lending,
];

/// One statement that starts at 100 and ends at 200, and one write that
/// rests on it. The receiver holds everything but the write.
struct Timed {
    w: World,
    receiver: Who,
    statement: Entry,
    write: Entry,
    /// A node that signs receipts for the owner of the write's root.
    signer: Who,
    owner: PrincipalId,
    root: Root,
}

fn timed(kind: Kind) -> Outcome<Timed> {
    let (mut w, [granter, second, _]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    let receiver = w.mesh.start("receiver")?;
    for node in [guest, receiver] {
        w.join(node)?;
    }
    let (not_before, not_after) = (Some(WallTime(START)), Some(WallTime(END)));
    let draft = relaxed("note", "title", b"timed")?;
    let guest_id = w.mesh.node(guest)?.id();
    let mut held = Vec::new();
    let (statement, write, signer, owner, root) = match kind {
        Kind::NodeGrant | Kind::ActsFor => {
            let stated = if kind == Kind::NodeGrant {
                Statement::Grant(Grant {
                    holder: Holder::Node(guest_id),
                    access: Access::Write,
                    scope: Scope::Type(note()),
                    not_before,
                    not_after,
                })
            } else {
                Statement::ActsFor(ActsFor {
                    node: guest_id,
                    principal: w.owner,
                    not_before,
                    not_after,
                })
            };
            let statement = w.mesh.node_mut(granter)?.state(w.project, stated)?;
            let write = w.mesh.write_under(guest, &statement, w.project, &draft)?;
            (statement, write, second, w.owner, w.project)
        }
        Kind::PersonGrant => {
            let (person, founding) = w.mesh.found_principal(guest, &[(guest, EVERY_ROLE)])?;
            let stated = Statement::Grant(Grant {
                holder: Holder::Principal(person),
                access: Access::Write,
                scope: Scope::Root,
                not_before,
                not_after,
            });
            let statement = w.mesh.node_mut(granter)?.state(w.project, stated)?;
            let change = w.mesh.change_as(guest, person, &statement, draft)?;
            let write =
                w.mesh
                    .forge_content(guest, w.project, &Content::Change(Box::new(change)))?;
            held.push(founding);
            (statement, write, second, w.owner, w.project)
        }
        Kind::Lending => {
            // The owner lends its second node to the guest's principal.
            let (borrower, founding) = w.mesh.found_principal(guest, &[(guest, EVERY_ROLE)])?;
            let under_borrower = Root::Principal(borrower);
            w.mesh.deliver(second, &founding)?;
            let stated = Statement::Lending(Lending {
                lender: w.owner,
                node: w.mesh.node(second)?.id(),
                borrower,
                not_before,
                not_after,
            });
            let statement = w.mesh.node_mut(second)?.state(under_borrower, stated)?;
            w.mesh.deliver(guest, &statement)?;
            let acceptance = w.mesh.accept_lending(guest, &statement)?;
            let write = w
                .mesh
                .act_for(second, borrower, &statement, under_borrower, &draft)?;
            held.extend([founding, acceptance]);
            (statement, write, guest, borrower, under_borrower)
        }
    };
    // A lending comes after the borrower's founding and before its
    // acceptance.
    let (before, after) = held.split_at(1.min(held.len()));
    for entry in before.iter().chain([&statement]).chain(after) {
        assert_eq!(w.mesh.deliver(receiver, entry)?, Verdict::Accepted);
    }
    Ok(Timed {
        w,
        receiver,
        statement,
        write,
        signer,
        owner,
        root,
    })
}

impl Timed {
    fn stands(&self) -> Outcome<Option<(Verdict, bool)>> {
        Ok(self
            .w
            .mesh
            .node(self.receiver)?
            .standing_of(&self.write.header().id())
            .map(|standing| (standing.verdict, standing.provisional)))
    }

    fn at(&mut self, now: u64) -> Outcome<Option<(Verdict, bool)>> {
        self.w.mesh.set_now(now);
        self.w.mesh.expire(self.receiver)?;
        self.stands()
    }

    const fn not_yet(&self) -> Lapse {
        Lapse::NotYet {
            statement: self.statement.header().id(),
        }
    }

    const fn expired(&self) -> Lapse {
        Lapse::Expired {
            statement: self.statement.header().id(),
        }
    }

    /// A receipt that covers the write, dated `time`, handed to the
    /// receiver. The signer's own node takes it too, so its next one
    /// follows it.
    fn receipt(&mut self, time: u64) -> Outcome<Entry> {
        let receipt = Receipt::new(
            self.owner,
            DecisionId::founding(&self.owner),
            self.w.mesh.node(self.signer)?.id(),
            vec![head_of(&self.write)?],
            WallTime(time),
        )
        .ok_or("a receipt names each chain once")?;
        let entry =
            self.w
                .mesh
                .forge_content(self.signer, self.root, &Content::Receipt(receipt))?;
        self.w.mesh.deliver(self.signer, &self.write)?;
        self.w.mesh.deliver(self.signer, &entry)?;
        assert_eq!(
            self.w.mesh.deliver(self.receiver, &entry)?,
            Verdict::Accepted
        );
        Ok(entry)
    }
}

const FINAL: Option<(Verdict, bool)> = Some((Verdict::Accepted, false));
const FOR_NOW: Option<(Verdict, bool)> = Some((Verdict::Accepted, true));

const fn held(lapse: Lapse) -> (Verdict, bool) {
    (Verdict::NotInForce(lapse), false)
}

#[test]
fn the_clock_holds_a_write_before_the_start_and_after_the_end() -> Outcome {
    for kind in KINDS {
        let mut t = timed(kind)?;
        t.w.mesh.set_now(START - 1);
        assert_eq!(
            Some(t.w.mesh.deliver(t.receiver, &t.write)?),
            Some(Verdict::NotInForce(t.not_yet())),
            "{kind:?}"
        );
        assert_eq!(t.w.mesh.shelf(t.receiver, &t.write)?, Some(Shelf::Held));
        // The start and the end are both inside.
        assert_eq!(t.at(START)?, FOR_NOW, "{kind:?}");
        assert_eq!(t.w.mesh.shelf(t.receiver, &t.write)?, Some(Shelf::Accepted));
        assert_eq!(t.at(END)?, FOR_NOW, "{kind:?}");
        assert_eq!(t.at(END + 1)?, Some(held(t.expired())), "{kind:?}");
        assert_eq!(t.w.mesh.shelf(t.receiver, &t.write)?, Some(Shelf::Held));
        // A clock that moves back gives back what it took: the answer is
        // the clock's, and no memory of an earlier reading.
        assert_eq!(t.at(START + 1)?, FOR_NOW, "{kind:?}");
        assert_eq!(t.at(0)?, Some(held(t.not_yet())), "{kind:?}");
        // A node that opens after the end holds the write as it opens.
        t.w.mesh.set_now(END + 50);
        t.w.mesh.restart(t.receiver)?;
        assert_eq!(t.stands()?, Some(held(t.expired())), "{kind:?}");
    }
    Ok(())
}

#[test]
fn a_receipt_dated_inside_the_span_makes_the_write_final() -> Outcome {
    for kind in KINDS {
        for time in [START, START + 50, END] {
            let mut t = timed(kind)?;
            t.w.mesh.set_now(START + 50);
            assert_eq!(t.w.mesh.deliver(t.receiver, &t.write)?, Verdict::Accepted);
            assert_eq!(t.stands()?, FOR_NOW);
            t.receipt(time)?;
            assert_eq!(t.stands()?, FINAL, "{kind:?} at {time}");
            // No clock takes it back.
            assert_eq!(t.at(END + 1_000)?, FINAL, "{kind:?} at {time}");
            assert_eq!(t.at(0)?, FINAL, "{kind:?} at {time}");
        }
    }
    Ok(())
}

#[test]
fn a_receipt_dated_after_the_end_holds_the_write_whatever_the_clock_says() -> Outcome {
    for kind in KINDS {
        let mut t = timed(kind)?;
        t.w.mesh.set_now(START + 50);
        assert_eq!(t.w.mesh.deliver(t.receiver, &t.write)?, Verdict::Accepted);
        t.receipt(END + 1)?;
        assert_eq!(t.stands()?, Some(held(t.expired())), "{kind:?}");
        assert_eq!(t.at(START)?, Some(held(t.expired())), "{kind:?}");
    }
    Ok(())
}

#[test]
fn a_receipt_dated_before_the_start_decides_nothing() -> Outcome {
    for kind in KINDS {
        let mut t = timed(kind)?;
        t.w.mesh.set_now(START + 50);
        assert_eq!(t.w.mesh.deliver(t.receiver, &t.write)?, Verdict::Accepted);
        t.receipt(START - 1)?;
        // The clock still answers, each way.
        assert_eq!(t.stands()?, FOR_NOW, "{kind:?}");
        assert_eq!(t.at(START - 1)?, Some(held(t.not_yet())), "{kind:?}");
        assert_eq!(t.at(END + 1)?, Some(held(t.expired())), "{kind:?}");
    }
    Ok(())
}

#[test]
fn a_receipt_in_time_decides_beside_a_late_one() -> Outcome {
    // A signer that lies can let a write in. None can keep one out. So one
    // receipt in time is enough, whichever of the two a node reads first.
    let mut late_first = 0;
    let mut in_time_first = 0;
    for kind in [Kind::NodeGrant, Kind::Lending] {
        for shift in 0..4 {
            for late_delivered_first in [false, true] {
                let mut t = timed(kind)?;
                t.w.mesh.set_now(START + 50);
                t.w.mesh.deliver(t.receiver, &t.write)?;
                let (late, in_time) = if late_delivered_first {
                    let late = t.receipt(END + 1 + shift)?;
                    (late, t.receipt(START + shift)?)
                } else {
                    let in_time = t.receipt(START + shift)?;
                    (t.receipt(END + 1 + shift)?, in_time)
                };
                if late.header().id() < in_time.header().id() {
                    late_first += 1;
                } else {
                    in_time_first += 1;
                }
                assert_eq!(t.stands()?, FINAL, "{kind:?}");
                t.w.mesh.restart(t.receiver)?;
                assert_eq!(t.stands()?, FINAL, "{kind:?}");
            }
        }
    }
    // Both orders of the two ids were tried.
    assert!(late_first > 0 && in_time_first > 0);
    Ok(())
}

#[test]
fn a_receipt_under_another_root_decides_no_expiry() -> Outcome {
    let mut t = timed(Kind::NodeGrant)?;
    t.w.mesh.set_now(START + 50);
    t.w.mesh.deliver(t.receiver, &t.write)?;
    // The same signer, the same owner, the same head, dated in time. It
    // sits under the owner's own root, and the write under the project.
    let receipt = Receipt::new(
        t.owner,
        DecisionId::founding(&t.owner),
        t.w.mesh.node(t.signer)?.id(),
        vec![head_of(&t.write)?],
        WallTime(START + 50),
    )
    .ok_or("a receipt names each chain once")?;
    let elsewhere = t.w.mesh.forge_content(
        t.signer,
        Root::Principal(t.owner),
        &Content::Receipt(receipt),
    )?;
    assert_eq!(t.w.mesh.deliver(t.receiver, &elsewhere)?, Verdict::Accepted);
    assert_eq!(t.stands()?, FOR_NOW);
    assert_eq!(t.at(END + 1)?, Some(held(t.expired())));
    Ok(())
}

#[test]
fn a_statement_without_a_start_or_an_end_is_never_a_matter_of_time() -> Outcome {
    let (mut w, [granter, _, _]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    let receiver = w.mesh.start("receiver")?;
    for node in [guest, receiver] {
        w.join(node)?;
    }
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &relaxed("note", "title", b"x")?)?;
    w.mesh.set_now(u64::MAX);
    for entry in [&grant, &write] {
        assert_eq!(w.mesh.deliver(receiver, entry)?, Verdict::Accepted);
    }
    assert!(!w.mesh.node(receiver)?.is_provisional(&write.header().id()));
    Ok(())
}

fn every_order<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    let Some((first, rest)) = items.split_first() else {
        return vec![Vec::new()];
    };
    every_order(rest)
        .into_iter()
        .flat_map(|order| {
            (0..=order.len()).map(move |at| {
                let mut longer = order.clone();
                longer.insert(at, first.clone());
                longer
            })
        })
        .collect()
}

/// A new node stands the first of `entries` as `verdict` for good, whatever
/// order they come in. Of more than five, each seventh order is tried.
fn stands_in_each_order(
    w: &mut World,
    case: &str,
    grant: &Entry,
    entries: &[Entry],
    verdict: &Verdict,
) -> Outcome {
    let write = entries.first().ok_or("the write")?.header().id();
    for (turn, order) in every_order(entries).iter().enumerate() {
        if entries.len() > 5 && turn % 7 != 0 {
            continue;
        }
        let reader = w.mesh.start(&format!("reader of {case}, {turn}"))?;
        w.join(reader)?;
        w.mesh.deliver(reader, grant)?;
        // Twice, since the start of a chain may come after the rest.
        for entry in order.iter().chain(order) {
            w.mesh.deliver(reader, entry)?;
        }
        let standing = w
            .mesh
            .node(reader)?
            .standing_of(&write)
            .ok_or("the write is kept")?;
        assert_eq!(&standing.verdict, verdict, "{case}, order {turn}");
        assert_eq!(standing.lacks, None);
        assert!(!standing.provisional);
    }
    Ok(())
}

/// A signer with no vote dates a write and then forks its chain, below the
/// receipt that dated it. As soon as one voter named that receipt, the fork
/// takes nothing back, in any order. The word of a voter on its own fork still
/// goes, since a voter may withdraw the statement as well.
#[test]
fn a_signer_with_no_vote_expires_nothing_by_a_fork_once_a_voter_named_its_receipt() -> Outcome {
    let receipts = Roles {
        signs: Signs::Receipts,
        hosts_proof_page: false,
    };
    let (mut w, [granter, first, second, signer]) = World::with([
        ("granter", EVERY_ROLE),
        ("first", EVERY_ROLE),
        ("second", EVERY_ROLE),
        ("signer", receipts),
    ])?;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(w.mesh.node(guest)?.id()),
        access: Access::Write,
        scope: Scope::Type(note()),
        not_before: None,
        not_after: Some(WallTime(END)),
    });
    let grant = w.mesh.node_mut(granter)?.state(w.project, grant)?;
    let draft = relaxed("note", "title", b"timed")?;
    let write = w.mesh.write_under(guest, &grant, w.project, &draft)?;
    let receipt = |by: Who, heads: &[&Entry], time: u64| -> Outcome<Content> {
        let heads = heads
            .iter()
            .map(|entry| head_of(entry))
            .collect::<Outcome<Vec<_>>>()?;
        let node = w.mesh.node(by)?.id();
        let receipt = Receipt::new(
            w.owner,
            DecisionId::founding(&w.owner),
            node,
            heads,
            WallTime(time),
        )
        .ok_or("a receipt names each chain once")?;
        Ok(Content::Receipt(receipt))
    };
    let after = |by: Who, last: &Entry, content: &Content| -> Outcome<Entry> {
        let place = Place::Next(Link::after(&head_of(last)?).ok_or("the chain is full")?);
        w.mesh.forge_at(by, place, content)
    };
    // The chain of the one that dates: a start, the receipt in time, and a twin
    // of that one which says that the write came late.
    let chain = |by: Who| -> Outcome<[Entry; 3]> {
        let start = w
            .mesh
            .forge_content(by, w.project, &receipt(by, &[], START)?)?;
        let in_time = after(by, &start, &receipt(by, &[&write], START)?)?;
        let late = after(by, &start, &receipt(by, &[&write], END + 1)?)?;
        Ok([start, in_time, late])
    };
    // The first entry of the voter's chain in each case.
    let names = |by: Who, head: &Entry| -> Outcome<Entry> {
        let place = Place::First {
            key: w.mesh.key(by)?.public(),
            opens: Opens::Under(w.project),
        };
        w.mesh.forge_at(by, place, &receipt(by, &[head], END + 1)?)
    };
    // The grant is in the granter's chain, so its receipt follows the grant.
    let by_the_granter = |head: &Entry| -> Outcome<Entry> {
        after(granter, &grant, &receipt(granter, &[head], END + 1)?)
    };
    let of_signer = chain(signer)?;
    let of_voter = chain(second)?;
    let [_, in_time, late] = &of_signer;
    let expired = Verdict::NotInForce(Lapse::Expired {
        statement: grant.header().id(),
    });
    let mut cases = vec![
        (of_signer.to_vec(), Vec::new(), &expired),
        (
            of_signer.to_vec(),
            vec![names(first, in_time)?],
            &Verdict::Accepted,
        ),
        (of_signer.to_vec(), vec![names(first, late)?], &expired),
        (
            of_signer.to_vec(),
            vec![names(first, late)?, by_the_granter(in_time)?],
            &Verdict::Accepted,
        ),
    ];
    let [_, voters_word, _] = &of_voter;
    cases.push((
        of_voter.to_vec(),
        vec![names(first, voters_word)?],
        &expired,
    ));
    // Both other voters are a majority, and what they name is in force.
    cases.push((
        of_voter.to_vec(),
        vec![names(first, voters_word)?, by_the_granter(voters_word)?],
        &Verdict::Accepted,
    ));
    let mut w = w;
    w.mesh.set_now(END + 50);
    for (case, (dating, words, verdict)) in cases.iter().enumerate() {
        let mut entries = vec![write.clone()];
        entries.extend(dating.iter().chain(words).cloned());
        stands_in_each_order(&mut w, &format!("case {case}"), &grant, &entries, verdict)?;
    }
    Ok(())
}
