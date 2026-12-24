//! What stands does not depend on the order entries arrive in.
//!
//! One fixed set of entries is handed to a node in many orders: a grant,
//! writes under it, its removal, a write past the removal, an acts-for
//! statement with a receipt from before its expiry and one from after, and
//! a lent node with and without the borrower's acceptance. In every order
//! the node gives each entry the same answer.
//!
//! A sender keeps what a receiver refused or could not place, and hands it
//! over again. So each order is repeated until the node keeps nothing new.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{Entry, Root, WallTime};
use myko_journal::{MemoryJournal, Shelf};
use myko_node::{Lapse, Refusal, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, relaxed};

/// The entries, each with the answer every node must give it, and a node
/// that holds the foundings and nothing else.
struct Fixture {
    w: World,
    receiver: Who,
    blank: MemoryJournal,
    entries: Vec<(&'static str, Entry, Verdict)>,
}

fn fixture() -> Outcome<Fixture> {
    let (mut w, [granter, lent, signer]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    let visitor = w.mesh.start("visitor")?;
    let borrower_node = w.mesh.start("borrower")?;
    let receiver = w.mesh.start("receiver")?;
    for node in [guest, visitor, borrower_node, receiver] {
        w.join(node)?;
    }
    let (borrower, borrower_founding) = w
        .mesh
        .found_principal(borrower_node, &[(borrower_node, EVERY_ROLE)])?;
    for node in [granter, lent, signer, receiver] {
        assert_eq!(w.mesh.deliver(node, &borrower_founding)?, Verdict::Accepted);
    }
    let blank = w.mesh.snapshot(receiver)?;

    // A grant, three writes under it, and its removal, which names the
    // second write as the last one accepted.
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let mut writes = Vec::new();
    for value in [b"1", b"2", b"3"] {
        let draft = relaxed("note", "title", value)?;
        writes.push(w.mesh.write_under(guest, &grant, w.project, &draft)?);
    }
    let [first, second, past] = writes.as_slice() else {
        return Err("three writes".into());
    };
    let removal = w.mesh.remove(granter, w.project, &grant, second)?;

    // A node that acts for the owner until 1,000. One write is covered by a
    // receipt signed at 500. The other is signed after the expiry, dated
    // before it, and covered only by a receipt signed at 2,000.
    let statement = w
        .mesh
        .acts_for(granter, w.project, visitor, WallTime(1_000))?;
    w.mesh.advance(400);
    let in_time = w.mesh.write_under(
        visitor,
        &statement,
        w.project,
        &relaxed("note", "body", b"in time")?,
    )?;
    for entry in [&grant, first, second, past, &removal, &statement, &in_time] {
        w.mesh.deliver(signer, entry)?;
    }
    w.mesh.advance(100);
    let before_expiry = w.mesh.receipt(signer, w.project)?;
    w.mesh.advance(1_500);
    let late = w.mesh.write_under_dated(
        visitor,
        &statement,
        w.project,
        &relaxed("note", "body", b"late")?,
        WallTime(900),
    )?;
    w.mesh.deliver(signer, &late)?;
    let after_expiry = w.mesh.receipt(signer, w.project)?;

    // Two offers of one node. The borrower accepts the first.
    let under_borrower = Root::Principal(borrower);
    let offer = w.mesh.lend(lent, borrower)?;
    let open_offer = w.mesh.lend(lent, borrower)?;
    assert_eq!(w.mesh.deliver(borrower_node, &offer)?, Verdict::Accepted);
    let acceptance = w.mesh.accept_lending(borrower_node, &offer)?;
    let draft = relaxed("note", "title", b"lent")?;
    let accepted_act = w
        .mesh
        .act_for(lent, borrower, &offer, under_borrower, &draft)?;
    let unaccepted_act = w
        .mesh
        .act_for(lent, borrower, &open_offer, under_borrower, &draft)?;

    // Long after every date above, so no clock decides anything.
    w.mesh.advance(1_000_000_000);
    let removed = Verdict::NotInForce(Lapse::Removed {
        statement: grant.header().id(),
        removal: removal.header().id(),
    });
    let expired = Verdict::NotInForce(Lapse::Expired {
        statement: statement.header().id(),
    });
    let stands = Verdict::Accepted;
    let entries = vec![
        ("grant", grant, stands.clone()),
        ("first write", first.clone(), stands.clone()),
        ("named write", second.clone(), stands.clone()),
        ("write past the removal", past.clone(), removed),
        ("removal", removal, stands.clone()),
        ("receipt before the expiry", before_expiry, stands.clone()),
        ("acts-for", statement, stands.clone()),
        ("write in time", in_time, stands.clone()),
        ("late write", late, expired),
        ("receipt after the expiry", after_expiry, stands.clone()),
        ("offer", offer, stands.clone()),
        ("open offer", open_offer, stands.clone()),
        ("acceptance", acceptance, stands.clone()),
        ("act under the accepted offer", accepted_act, stands),
        (
            "act under the open offer",
            unaccepted_act,
            Verdict::Refused(Refusal::NoAcceptance),
        ),
    ];
    Ok(Fixture {
        w,
        receiver,
        blank,
        entries,
    })
}

impl Fixture {
    fn entry(&self, index: usize) -> Outcome<&(&'static str, Entry, Verdict)> {
        Ok(self.entries.get(index).ok_or("no such entry")?)
    }

    /// Hands a fresh node `first` in the order written, then `order` again
    /// and again until the node keeps nothing new, and checks its answer for
    /// each of them.
    fn check(&mut self, first: &[usize], order: &[usize]) -> Outcome {
        let receiver = self.receiver;
        self.w.mesh.roll_back(receiver, self.blank.clone())?;
        for index in first {
            let entry = self.entry(*index)?.1.clone();
            self.w.mesh.deliver(receiver, &entry)?;
        }
        let mut kept = Vec::new();
        for pass in 0.. {
            if pass > order.len() {
                return Err(format!("the node never settled on {order:?}").into());
            }
            let mut now = Vec::new();
            for index in order {
                let entry = self.entry(*index)?.1.clone();
                self.w.mesh.deliver(receiver, &entry)?;
            }
            for index in order {
                now.push(self.w.mesh.shelf(receiver, &self.entry(*index)?.1)?);
            }
            if now == kept {
                break;
            }
            kept = now;
        }
        for index in first.iter().chain(order) {
            let (name, entry, expected) = self.entry(*index)?.clone();
            let onto = self.w.mesh.shelf(receiver, &entry)?;
            // The node's answer now: for an entry it holds, what its checks
            // say of it, and for one it does not, what it says when handed
            // it once more.
            let held_answer = self
                .w
                .mesh
                .node(receiver)?
                .verdict_of(&entry.header().id())?;
            let answer = match held_answer {
                Some(answer) => answer,
                None => self.w.mesh.deliver(receiver, &entry)?,
            };
            assert_eq!(answer, expected, "{name}, in the order {order:?}");
            // An entry is shown exactly when it stands. A refused one may
            // stay where the node put it before it could judge it, and is
            // never shown.
            let consistent = matches!(
                (&expected, onto),
                (Verdict::Accepted, Some(Shelf::Accepted))
                    | (Verdict::NotInForce(_), Some(Shelf::Held))
                    | (Verdict::Refused(_), None | Some(Shelf::Quarantined))
            );
            assert!(consistent, "{name} is on {onto:?}, in the order {order:?}");
        }
        Ok(())
    }

    fn named(&self, names: &[&str]) -> Outcome<Vec<usize>> {
        names
            .iter()
            .map(|name| {
                self.entries
                    .iter()
                    .position(|(entry, _, _)| entry == name)
                    .ok_or_else(|| format!("no entry named {name}").into())
            })
            .collect()
    }
}

/// Every order of `items`, by Heap's algorithm.
fn every_order(items: &[usize]) -> Vec<Vec<usize>> {
    fn permute(k: usize, items: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if k <= 1 {
            out.push(items.clone());
            return;
        }
        let last = k.saturating_sub(1);
        for i in 0..k {
            permute(last, items, out);
            if i < last {
                let swap = if k.is_multiple_of(2) { i } else { 0 };
                items.swap(swap, last);
            }
        }
    }
    let mut items = items.to_vec();
    let mut out = Vec::new();
    permute(items.len(), &mut items, &mut out);
    out
}

/// Numbers that are the same on every run. The seed is written in the test,
/// never read from a clock.
struct Seeded(u64);

impl Seeded {
    // SplitMix64.
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, bound: usize) -> Outcome<usize> {
        let bound = u64::try_from(bound)?;
        let drawn = self.next().checked_rem(bound).ok_or("an empty range")?;
        Ok(usize::try_from(drawn)?)
    }

    fn shuffled(&mut self, count: usize) -> Outcome<Vec<usize>> {
        let mut order: Vec<usize> = (0..count).collect();
        for last in (1..count).rev() {
            let other = self.below(last.saturating_add(1))?;
            order.swap(last, other);
        }
        Ok(order)
    }
}

#[test]
fn a_removal_cuts_at_the_same_entry_in_every_order() -> Outcome {
    let mut fixture = fixture()?;
    let set = fixture.named(&[
        "grant",
        "first write",
        "named write",
        "write past the removal",
        "removal",
        "receipt before the expiry",
    ])?;
    let orders = every_order(&set);
    assert_eq!(orders.len(), 720);
    for order in orders {
        fixture.check(&[], &order)?;
    }
    Ok(())
}

#[test]
fn an_expiry_is_judged_the_same_in_every_order() -> Outcome {
    let mut fixture = fixture()?;
    // The acts-for statement follows the grant and the removal in its
    // signer's chain, so the node holds those two first.
    let held = fixture.named(&["grant", "removal"])?;
    let set = fixture.named(&[
        "acts-for",
        "write in time",
        "late write",
        "receipt before the expiry",
        "receipt after the expiry",
    ])?;
    let orders = every_order(&set);
    assert_eq!(orders.len(), 120);
    for order in orders {
        fixture.check(&held, &order)?;
    }
    Ok(())
}

#[test]
fn a_lent_node_acts_only_under_the_accepted_offer_in_every_order() -> Outcome {
    let mut fixture = fixture()?;
    let set = fixture.named(&[
        "offer",
        "open offer",
        "acceptance",
        "act under the accepted offer",
        "act under the open offer",
    ])?;
    let orders = every_order(&set);
    assert_eq!(orders.len(), 120);
    for order in orders {
        fixture.check(&[], &order)?;
    }
    Ok(())
}

/// How many random orders of the whole set are tried.
const RANDOM_ORDERS: usize = 300;

#[test]
fn the_whole_set_stands_the_same_in_many_random_orders() -> Outcome {
    let mut fixture = fixture()?;
    let count = fixture.entries.len();
    assert_eq!(count, 15);
    let mut seeded = Seeded(0x5eed_0f57_47e4_e700);
    let mut tried = std::collections::BTreeSet::new();
    for _ in 0..RANDOM_ORDERS {
        let order = seeded.shuffled(count)?;
        fixture.check(&[], &order)?;
        tried.insert(order);
    }
    // The orders differ, so the run is not one order tried many times.
    assert_eq!(tried.len(), RANDOM_ORDERS);
    Ok(())
}
