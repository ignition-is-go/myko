//! How an entry stands is a function of the entries a node holds and of its
//! clock. Each test here hands two nodes the same entries in two orders, or
//! stops a node in between, and both give the same answer.
//!
//! Every delivery in this crate is followed by [`Mesh::audit`], which
//! compares the node with the standing function applied to its disk. So a
//! test that only delivers already checks that.

#![allow(clippy::panic_in_result_fn)]

use std::{cell::Cell, rc::Rc};

use myko_entry::{
    ActsBy, ChainHead, ChainId, Content, Delivery, Entry, EntryId, Link, ListVersion, Opens, Place,
    PrincipalId, Receipt, Removal, Removed, Roles, Root, Sequence, Signer as _, Signs, Starts,
    Statement, WallTime,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Record, Shelf};
use myko_node::{Clock, Entropy, Env, Identity, Lapse, Node, Refusal, Verdict, WriteError};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, note, relaxed};

/// Three designated nodes, a guest, and two nodes that only receive. All
/// hold the foundings.
struct Base {
    w: World,
    granter: Who,
    second: Who,
    third: Who,
    guest: Who,
    receivers: [Who; 2],
}

fn base() -> Outcome<Base> {
    let (mut w, [granter, second, third]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    let receivers = [w.mesh.start("receiver-1")?, w.mesh.start("receiver-2")?];
    for node in [guest, receivers[0], receivers[1]] {
        w.join(node)?;
    }
    Ok(Base {
        w,
        granter,
        second,
        third,
        guest,
        receivers,
    })
}

fn note_of(value: &[u8]) -> Outcome<myko_node::Draft> {
    relaxed("note", "title", value)
}

/// The verdict and whether it is provisional.
fn stands(w: &World, at: Who, entry: &Entry) -> Outcome<Option<(Verdict, bool)>> {
    Ok(w.mesh
        .node(at)?
        .standing_of(&entry.header().id())
        .map(|standing| (standing.verdict, standing.provisional)))
}

const FINAL: Option<(Verdict, bool)> = Some((Verdict::Accepted, false));
const FOR_NOW: Option<(Verdict, bool)> = Some((Verdict::Accepted, true));

const fn lapsed(lapse: Lapse) -> (Verdict, bool) {
    (Verdict::NotInForce(lapse), false)
}

fn hand(w: &mut World, to: Who, entries: &[&Entry]) -> Outcome {
    for entry in entries {
        w.mesh.deliver(to, entry)?;
    }
    Ok(())
}

/// A removal of `statement` by `by` that names `last`, signed with the
/// node's own checks.
fn remove(w: &mut World, by: Who, statement: &Entry, last: Vec<ChainHead>) -> Outcome<Entry> {
    let removal = Removal::new(Removed::Statement(statement.header().id()), last)
        .ok_or("a removal names each chain once")?;
    Ok(w.mesh
        .node_mut(by)?
        .state(w.project, Statement::Removal(removal))?)
}

/// A receipt for `owner` signed with `by`'s key under `root`, dated `time`,
/// without `by`'s own checks.
fn receipt(
    w: &World,
    by: Who,
    (owner, root): (PrincipalId, Root),
    heads: &[&Entry],
    time: u64,
) -> Outcome<Entry> {
    let heads = heads
        .iter()
        .map(|entry| head_of(entry))
        .collect::<Outcome<Vec<_>>>()?;
    let receipt = Receipt::new(
        owner,
        ListVersion::FIRST,
        w.mesh.node(by)?.id(),
        heads,
        WallTime(time),
    )
    .ok_or("a receipt names each chain once")?;
    w.mesh.forge_content(by, root, &Content::Receipt(receipt))
}

/// A second first entry of `by`'s chain under the project: a fork at 1.
fn twin_of_first(w: &World, by: Who, value: &[u8]) -> Outcome<Entry> {
    let change = w.mesh.change(by, w.owner, note_of(value)?)?;
    w.mesh.forge_at(
        by,
        Place::First {
            key: w.mesh.key(by)?.public(),
            opens: Opens::Under(w.project),
        },
        &Content::Change(Box::new(change)),
    )
}

#[test]
fn a_removal_that_names_an_entry_not_yet_held_splits_no_nodes() -> Outcome {
    let Base {
        mut w,
        granter,
        guest,
        receivers: [one, other],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let first = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
    let named = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"2")?)?;
    let past = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"3")?)?;
    let removal = remove(&mut w, granter, &grant, vec![head_of(&named)?])?;

    // Neither node holds the entry the removal names. The entry below its
    // number stands for now on both, whichever of the two came first.
    hand(&mut w, one, &[&grant, &first, &removal, &past])?;
    hand(&mut w, other, &[&first, &past, &removal, &grant])?;
    for node in [one, other] {
        assert_eq!(stands(&w, node, &first)?, FOR_NOW);
        // The entry past the named number waits for the named one, as any
        // entry waits for the one before it.
        assert_eq!(w.mesh.shelf(node, &past)?, Some(Shelf::Quarantined));
    }
    // The named entry arrives, and its branch decides.
    let cut = Some(lapsed(Lapse::Removed {
        statement: grant.header().id(),
        removal: removal.header().id(),
    }));
    for node in [one, other] {
        w.mesh.deliver(node, &named)?;
        assert_eq!(stands(&w, node, &first)?, FINAL);
        assert_eq!(stands(&w, node, &named)?, FINAL);
        assert_eq!(stands(&w, node, &past)?, cut);
    }
    Ok(())
}

#[test]
fn a_name_with_another_number_or_another_chain_covers_nothing() -> Outcome {
    // The removal names the id of the first write at number 2, or the id of
    // an entry of another chain at number 1.
    for wrong_chain in [false, true] {
        let Base {
            mut w,
            granter,
            second,
            guest,
            receivers: [one, other],
            ..
        } = base()?;
        let grant = w.mesh.grant(granter, w.project, guest, "note")?;
        let write = w
            .mesh
            .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
        let elsewhere = w.mesh.write(second, w.project, "other", "title", b"x")?;
        let mut head = head_of(&write)?;
        if wrong_chain {
            head.entry = elsewhere.header().id();
        } else {
            head.number = Sequence::new(2).ok_or("two")?;
        }
        let removal = remove(&mut w, granter, &grant, vec![head])?;
        hand(&mut w, one, &[&elsewhere, &grant, &write, &removal])?;
        hand(&mut w, other, &[&elsewhere, &grant, &removal, &write])?;
        w.mesh.restart(one)?;
        let cut = Some(lapsed(Lapse::Removed {
            statement: grant.header().id(),
            removal: removal.header().id(),
        }));
        for node in [one, other] {
            assert_eq!(stands(&w, node, &write)?, cut, "wrong chain {wrong_chain}");
        }
    }
    Ok(())
}

#[test]
fn each_removal_of_one_statement_cuts() -> Outcome {
    // Two removals of one grant. One names the second write and the other
    // the first. Whichever a node reads first, the second write is cut.
    for swap in [false, true] {
        let Base {
            mut w,
            granter,
            second,
            guest,
            receivers: [one, other],
            ..
        } = base()?;
        let grant = w.mesh.grant(granter, w.project, guest, "note")?;
        let first = w
            .mesh
            .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
        let last = w
            .mesh
            .write_under(guest, &grant, w.project, &note_of(b"2")?)?;
        w.mesh.deliver(second, &grant)?;
        let (wide_by, narrow_by) = if swap {
            (second, granter)
        } else {
            (granter, second)
        };
        let wide = remove(&mut w, wide_by, &grant, vec![head_of(&last)?])?;
        let narrow = remove(&mut w, narrow_by, &grant, vec![head_of(&first)?])?;
        hand(&mut w, one, &[&grant, &first, &last, &wide, &narrow])?;
        hand(&mut w, other, &[&first, &narrow, &grant, &wide, &last])?;
        let cut = Some(lapsed(Lapse::Removed {
            statement: grant.header().id(),
            removal: narrow.header().id(),
        }));
        for node in [one, other] {
            assert_eq!(stands(&w, node, &first)?, FINAL);
            assert_eq!(stands(&w, node, &last)?, cut, "swap {swap}");
        }
    }
    Ok(())
}

#[test]
fn a_restart_keeps_what_a_receipt_has_yet_to_decide() -> Outcome {
    let Base {
        mut w,
        granter,
        second,
        guest,
        receivers: [one, other],
        ..
    } = base()?;
    let statement = w.mesh.acts_for(granter, w.project, guest, WallTime(100))?;
    w.mesh.advance(50);
    let first = w
        .mesh
        .write_under(guest, &statement, w.project, &note_of(b"1")?)?;
    let last = w
        .mesh
        .write_under(guest, &statement, w.project, &note_of(b"2")?)?;
    // A receipt signed after the end names the second write, which neither
    // node holds yet.
    let late = receipt(&w, second, (w.owner, w.project), &[&last], 101)?;
    for node in [one, other] {
        hand(&mut w, node, &[&statement, &first, &late])?;
        assert_eq!(stands(&w, node, &first)?, FOR_NOW);
    }
    w.mesh.restart(one)?;
    assert_eq!(stands(&w, one, &first)?, FOR_NOW);
    // The second write arrives while the clocks still read 50. The receipt
    // now covers both, and it was signed after the end.
    let expired = Some(lapsed(Lapse::Expired {
        statement: statement.header().id(),
    }));
    for node in [one, other] {
        w.mesh.deliver(node, &last)?;
        assert_eq!(stands(&w, node, &first)?, expired);
        assert_eq!(stands(&w, node, &last)?, expired);
    }
    Ok(())
}

#[test]
fn a_fork_of_a_statements_chain_holds_what_rests_on_it_in_any_order() -> Outcome {
    for restart in [false, true] {
        let Base {
            mut w,
            second: granter,
            third,
            guest,
            receivers: [one, other],
            ..
        } = base()?;
        let grant = w.mesh.grant(granter, w.project, guest, "note")?;
        let write = w
            .mesh
            .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
        let twin = twin_of_first(&w, granter, b"twin")?;
        // One voter's receipt covers the write. It is no majority, and it
        // names nothing of the granter's chain.
        let seen = receipt(&w, third, (w.owner, w.project), &[&write], 1)?;
        hand(&mut w, one, &[&grant, &write, &seen, &twin])?;
        hand(&mut w, other, &[&grant, &twin, &seen, &write])?;
        if restart {
            w.mesh.restart(one)?;
        }
        let set_aside = Some(lapsed(Lapse::SetAside {
            statement: grant.header().id(),
        }));
        for node in [one, other] {
            assert!(matches!(
                stands(&w, node, &grant)?,
                Some((Verdict::Forked(_), false))
            ));
            assert_eq!(stands(&w, node, &write)?, set_aside, "restart {restart}");
        }
    }
    Ok(())
}

#[test]
fn a_receipt_past_the_fork_of_its_signers_chain_decides_no_expiry() -> Outcome {
    let Base {
        mut w,
        granter,
        second: signer,
        guest,
        receivers: [one, other],
        ..
    } = base()?;
    let statement = w.mesh.acts_for(granter, w.project, guest, WallTime(100))?;
    let write = w
        .mesh
        .write_under(guest, &statement, w.project, &note_of(b"1")?)?;
    // Signed in time, and covering the write.
    let seen = receipt(&w, signer, (w.owner, w.project), &[&write], 50)?;
    let twin = twin_of_first(&w, signer, b"twin")?;
    w.mesh.advance(1_000);
    hand(&mut w, one, &[&statement, &seen, &write, &twin])?;
    hand(&mut w, other, &[&statement, &twin, &write, &seen])?;
    // The receipt's chain forked at the receipt, so it says nothing. The
    // clock is past the end.
    let expired = Some(lapsed(Lapse::Expired {
        statement: statement.header().id(),
    }));
    for node in [one, other] {
        assert_eq!(stands(&w, node, &write)?, expired);
    }
    Ok(())
}

#[test]
fn an_entry_below_a_fork_stands_whenever_its_grant_arrives() -> Outcome {
    let Base {
        mut w,
        granter,
        guest,
        receivers: [one, other],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let below = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
    let at_fork = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"2")?)?;
    let mut change = w.mesh.change(guest, w.owner, note_of(b"2, again")?)?;
    change.by = ActsBy::Statement(grant.header().id());
    let twin = w.mesh.forge_at(
        guest,
        Place::Next(Link::after(&head_of(&below)?).ok_or("the chain is full")?),
        &Content::Change(Box::new(change)),
    )?;
    hand(&mut w, one, &[&grant, &below, &at_fork, &twin])?;
    // The grant arrives last, after the chain forked.
    hand(&mut w, other, &[&below, &at_fork, &twin, &grant])?;
    for node in [one, other] {
        assert_eq!(stands(&w, node, &below)?, FINAL);
        for branch in [&at_fork, &twin] {
            assert!(matches!(
                stands(&w, node, branch)?,
                Some((Verdict::Forked(_), false))
            ));
        }
    }
    Ok(())
}

#[test]
fn only_a_voter_states_or_removes_for_its_principal() -> Outcome {
    let receipts = Roles {
        signs: Signs::Receipts,
        hosts_proof_page: false,
    };
    let page = Roles {
        signs: Signs::Nothing,
        hosts_proof_page: true,
    };
    let (mut w, [voter, signer, host]) =
        World::with([("a", EVERY_ROLE), ("signer", receipts), ("page", page)])?;
    let guest = w.mesh.start("guest")?;
    let receiver = w.mesh.start("receiver")?;
    for node in [guest, receiver] {
        w.join(node)?;
    }
    let honest = w.mesh.grant(voter, w.project, guest, "note")?;
    assert_eq!(w.mesh.deliver(receiver, &honest)?, Verdict::Accepted);
    let not_theirs = Verdict::Refused(Refusal::NotTheirStatement);
    for member in [signer, host] {
        w.mesh.deliver(member, &honest)?;
        // Its own node writes no grant and no removal.
        let own = w.mesh.grant(member, w.project, guest, "note");
        assert!(own.is_err(), "a member without a vote wrote a grant");
        let removal = Removal::new(Removed::Statement(honest.header().id()), Vec::new())
            .ok_or("a removal")?;
        let attempt = w
            .mesh
            .node_mut(member)?
            .state(w.project, Statement::Removal(removal.clone()));
        assert!(
            matches!(&attempt, Err(WriteError::NotAccepted(found)) if *found == not_theirs),
            "{attempt:?}"
        );
        // Signed without its node's checks, each is refused.
        let grant = Statement::Grant(myko_entry::Grant {
            holder: myko_entry::Holder::Node(w.mesh.node(guest)?.id()),
            access: myko_entry::Access::Write,
            scope: myko_entry::Scope::Type(note()),
            not_before: None,
            not_after: None,
        });
        for statement in [grant, Statement::Removal(removal)] {
            let forged = w.mesh.forge_content(
                member,
                w.project,
                &Content::Statement(Box::new(statement)),
            )?;
            assert_eq!(w.mesh.deliver(receiver, &forged)?, not_theirs);
        }
    }
    // The voter's grant still lets the guest write.
    let write = w
        .mesh
        .write_under(guest, &honest, w.project, &note_of(b"1")?)?;
    assert_eq!(w.mesh.deliver(receiver, &write)?, Verdict::Accepted);
    Ok(())
}

/// A journal whose commits fail once it has stored as many as it was
/// given.
struct Failing {
    inner: MemoryJournal,
    commits_left: Rc<Cell<u64>>,
}

impl Journal for Failing {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.inner.start()
    }

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        let Some(left) = self.commits_left.get().checked_sub(1) else {
            return Err(JournalError("the disk stopped".to_owned()));
        };
        self.commits_left.set(left);
        self.inner.commit(batch)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.inner.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.inner.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.inner.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.inner.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.inner.forks()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.inner.set_aside()
    }
}

struct Still(u64);

impl Clock for Still {
    fn now(&self) -> WallTime {
        WallTime(self.0)
    }
}

impl Entropy for Still {
    fn fill(&mut self, bytes: &mut [u8]) {
        bytes.fill(7);
    }
}

#[test]
fn an_arrival_and_what_it_moves_are_stored_together_or_not_at_all() -> Outcome {
    let Base {
        mut w,
        granter,
        guest,
        receivers: [one, _],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
    // The write waits for its grant.
    assert!(matches!(w.mesh.deliver(one, &write)?, Verdict::Pending(_)));
    let waiting = w.mesh.snapshot(one)?;
    let bytes = Delivery::Full(grant.clone()).encode();
    for commits in [0, 1] {
        let commits_left = Rc::new(Cell::new(commits));
        let mut node = Node::open(
            Identity::first(w.mesh.key(one)?),
            Failing {
                inner: waiting.clone(),
                commits_left: Rc::clone(&commits_left),
            },
            w.mesh.build(one)?,
            Env {
                clock: Box::new(Still(0)),
                entropy: Box::new(Still(0)),
            },
        )?;
        // The grant arrives. It moves the write out of quarantine.
        let taken = node.receive(&bytes);
        assert_eq!(taken.is_ok(), commits == 1);
        // The node stops. Its disk holds the grant and the moved write, or
        // neither: one commit stored both.
        let disk = node.close().inner;
        let shelf = |entry: &Entry| -> Outcome<Option<Shelf>> {
            Ok(disk.entry(&entry.header().id())?.map(|record| record.shelf))
        };
        if commits == 1 {
            assert_eq!(shelf(&grant)?, Some(Shelf::Accepted));
            assert_eq!(shelf(&write)?, Some(Shelf::Accepted));
        } else {
            assert_eq!(shelf(&grant)?, None);
            assert_eq!(shelf(&write)?, Some(Shelf::Quarantined));
        }
        // It opens on that disk as a node that never stopped, and takes
        // the grant again where it has to.
        w.mesh.roll_back(one, disk)?;
        w.mesh.deliver(one, &grant)?;
        assert_eq!(stands(&w, one, &write)?, FINAL);
    }
    Ok(())
}

#[test]
fn a_node_opens_on_stale_shelves_as_if_it_never_stopped() -> Outcome {
    let Base {
        mut w,
        granter,
        guest,
        receivers: [one, _],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let kept = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
    let cut = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"2")?)?;
    let removal = w.mesh.remove(granter, w.project, &grant, &kept)?;
    hand(&mut w, one, &[&grant, &kept, &cut])?;
    // The disk of a node that stored the removal and stopped before it
    // moved the write past it: the write still lies on the accepted shelf.
    let mut stale = w.mesh.snapshot(one)?;
    w.mesh.deliver(one, &removal)?;
    let moved = w.mesh.snapshot(one)?;
    let stored = moved
        .entry(&removal.header().id())?
        .ok_or("the removal is stored")?;
    stale.commit(vec![stored])?;
    assert_eq!(
        stale.entry(&cut.header().id())?.map(|record| record.shelf),
        Some(Shelf::Accepted)
    );
    w.mesh.roll_back(one, stale)?;
    assert_eq!(w.mesh.shelf(one, &cut)?, Some(Shelf::Held));
    assert_eq!(w.mesh.shelf(one, &kept)?, Some(Shelf::Accepted));
    Ok(())
}

/// A principal with a node, and a way to grant it the whole project.
struct Person {
    node: Who,
    id: PrincipalId,
    founding: Entry,
}

fn person(b: &mut Base) -> Outcome<Person> {
    let node = b.guest;
    let (id, founding) = b.w.mesh.found_principal(node, &[(node, EVERY_ROLE)])?;
    Ok(Person { node, id, founding })
}

fn grant_all(b: &mut Base, to: &Person, not_after: Option<u64>) -> Outcome<Entry> {
    let grant = Statement::Grant(myko_entry::Grant {
        holder: myko_entry::Holder::Principal(to.id),
        access: myko_entry::Access::Write,
        scope: myko_entry::Scope::Root,
        not_before: None,
        not_after: not_after.map(WallTime),
    });
    Ok(b.w.mesh.node_mut(b.granter)?.state(b.w.project, grant)?)
}

fn write_for(b: &Base, by: &Person) -> Outcome<Entry> {
    let change = b.w.mesh.change(by.node, by.id, note_of(b"1")?)?;
    b.w.mesh
        .forge_content(by.node, b.w.project, &Content::Change(Box::new(change)))
}

#[test]
fn a_grant_without_an_end_makes_final_what_another_left_open() -> Outcome {
    // A node reads a principal's grants in the order of their ids. Both
    // orders are tried, since the first grant in force ends the reading.
    let (mut ending_first, mut open_first) = (0, 0);
    for end in 100..108 {
        let mut b = base()?;
        let [one, other] = b.receivers;
        let holder = person(&mut b)?;
        let ending = grant_all(&mut b, &holder, Some(end))?;
        let open = grant_all(&mut b, &holder, None)?;
        let write = write_for(&b, &holder)?;
        if ending.header().id() < open.header().id() {
            ending_first += 1;
        } else {
            open_first += 1;
        }
        hand(&mut b.w, one, &[&holder.founding, &ending, &write])?;
        assert_eq!(stands(&b.w, one, &write)?, FOR_NOW);
        hand(&mut b.w, one, &[&open])?;
        hand(&mut b.w, other, &[&holder.founding, &ending, &open, &write])?;
        for node in [one, other] {
            assert_eq!(stands(&b.w, node, &write)?, FINAL);
        }
    }
    assert!(ending_first > 0 && open_first > 0);
    Ok(())
}

#[test]
fn a_grant_that_was_removed_hides_no_grant_that_still_runs() -> Outcome {
    for swap in [false, true] {
        let mut b = base()?;
        let [one, _] = b.receivers;
        let holder = person(&mut b)?;
        let (first, second) = if swap {
            (Some(100), None)
        } else {
            (None, Some(100))
        };
        let first = grant_all(&mut b, &holder, first)?;
        let second = grant_all(&mut b, &holder, second)?;
        // The grant with no end is removed, with nothing left standing.
        let removed = if swap { &second } else { &first };
        let granter = b.granter;
        let removal = remove(&mut b.w, granter, removed, Vec::new())?;
        let write = write_for(&b, &holder)?;
        b.w.mesh.set_now(50);
        hand(
            &mut b.w,
            one,
            &[&holder.founding, &first, &second, &removal, &write],
        )?;
        // The other grant runs to 100, and the clock reads 50.
        assert_eq!(stands(&b.w, one, &write)?, FOR_NOW, "swap {swap}");
        b.w.mesh.set_now(101);
        b.w.mesh.expire(one)?;
        // Past that end no grant runs. Which of the two lapses is named
        // follows the order of the grants' ids.
        assert!(
            matches!(
                stands(&b.w, one, &write)?,
                Some((Verdict::NotInForce(_), false))
            ),
            "swap {swap}"
        );
    }
    Ok(())
}

#[test]
fn an_entry_that_stands_for_now_by_a_removal_is_still_held_when_its_statement_ended() -> Outcome {
    let Base {
        mut w,
        granter,
        guest,
        receivers: [one, _],
        ..
    } = base()?;
    let statement = w.mesh.acts_for(granter, w.project, guest, WallTime(100))?;
    let write = w
        .mesh
        .write_under(guest, &statement, w.project, &note_of(b"1")?)?;
    // The removal names an entry at number 2 that nobody holds.
    let mut unheld = head_of(&write)?;
    unheld.number = Sequence::new(2).ok_or("two")?;
    unheld.entry = EntryId::parse(&format!("entry-blake3:{}", "2".repeat(64)))?;
    let removal = remove(&mut w, granter, &statement, vec![unheld])?;
    w.mesh.set_now(50);
    hand(&mut w, one, &[&statement, &write, &removal])?;
    assert_eq!(stands(&w, one, &write)?, FOR_NOW);
    // Waiting for the named entry does not carry the write past the end.
    w.mesh.set_now(500);
    w.mesh.expire(one)?;
    assert_eq!(
        stands(&w, one, &write)?,
        Some(lapsed(Lapse::Expired {
            statement: statement.header().id(),
        }))
    );
    Ok(())
}

#[test]
fn a_head_on_one_branch_reaches_nothing_on_the_other() -> Outcome {
    let Base {
        mut w,
        granter,
        second,
        third,
        guest,
        receivers: [one, other],
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let below = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
    // The guest's chain forks at 2. Each branch has two entries.
    let mut branches = Vec::new();
    for branch in [b"a", b"b"] {
        let mut before = below.clone();
        for step in [b"2", b"3"] {
            let value = [branch.as_slice(), step.as_slice()].concat();
            let mut change = w.mesh.change(guest, w.owner, note_of(&value)?)?;
            change.by = ActsBy::Statement(grant.header().id());
            before = w.mesh.forge_at(
                guest,
                Place::Next(Link::after(&head_of(&before)?).ok_or("the chain is full")?),
                &Content::Change(Box::new(change)),
            )?;
            branches.push(before.clone());
        }
    }
    let [covered_2, covered_3, other_2, other_3] = branches.as_slice() else {
        return Err("four entries".into());
    };
    // Two voters of three name the tip of the first branch.
    let receipts = [
        receipt(&w, second, (w.owner, w.project), &[covered_3], 1)?,
        receipt(&w, third, (w.owner, w.project), &[covered_3], 1)?,
    ];
    let all = [
        &grant,
        &below,
        covered_2,
        covered_3,
        other_2,
        other_3,
        &receipts[0],
        &receipts[1],
    ];
    hand(&mut w, one, &all)?;
    let mut reversed = all;
    reversed[2..].reverse();
    hand(&mut w, other, &reversed)?;
    hand(&mut w, other, &reversed)?;
    for node in [one, other] {
        for entry in [&below, covered_2, covered_3] {
            assert_eq!(stands(&w, node, entry)?, FINAL);
        }
        // The tip the receipts name has a higher number than this entry
        // of the other branch, and does not link back to it.
        for entry in [other_2, other_3] {
            assert!(matches!(
                stands(&w, node, entry)?,
                Some((Verdict::Forked(_), false))
            ));
        }
    }
    // A removal that names the tip of the branch that does not stand cuts
    // the branch that does, and leaves what both branches share.
    let removal = remove(&mut w, granter, &grant, vec![head_of(other_3)?])?;
    let cut = Some(lapsed(Lapse::Removed {
        statement: grant.header().id(),
        removal: removal.header().id(),
    }));
    for node in [one, other] {
        w.mesh.deliver(node, &removal)?;
        assert_eq!(stands(&w, node, &below)?, FINAL);
        assert_eq!(stands(&w, node, covered_2)?, cut);
        assert_eq!(stands(&w, node, covered_3)?, cut);
    }
    Ok(())
}

#[test]
fn a_listed_node_writes_under_no_other_nodes_id() -> Outcome {
    let Base {
        mut w,
        granter,
        second,
        guest,
        receivers: [one, _],
        ..
    } = base()?;
    // As a designated node: the id of another node on the list.
    let mut change = w.mesh.change(second, w.owner, note_of(b"1")?)?;
    change.writer = w.mesh.node(granter)?.id();
    let forged = w
        .mesh
        .forge_content(second, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(one, &forged)?,
        Verdict::Refused(Refusal::NotDesignated)
    );

    // Under a statement: a listed node names the id of the node the
    // statement is for.
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    w.mesh.deliver(one, &grant)?;
    let mut change = w.mesh.change(second, w.owner, note_of(b"2")?)?;
    change.writer = w.mesh.node(guest)?.id();
    change.by = ActsBy::Statement(grant.header().id());
    let forged = w
        .mesh
        .forge_content(second, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(one, &forged)?,
        Verdict::Unjudged(myko_node::Missing::KeyReplacement)
    );

    // For a principal that holds a grant: one of its nodes names the other.
    let helper = w.mesh.start("helper")?;
    w.join(helper)?;
    let (person, founding) = w
        .mesh
        .found_principal(guest, &[(guest, EVERY_ROLE), (helper, EVERY_ROLE)])?;
    let theirs = w.mesh.grant_type(granter, w.project, person, &note())?;
    hand(&mut w, one, &[&founding, &theirs])?;
    let mut change = w.mesh.change(helper, person, note_of(b"3")?)?;
    change.writer = w.mesh.node(guest)?.id();
    let forged = w
        .mesh
        .forge_content(helper, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(one, &forged)?,
        Verdict::Refused(Refusal::NotDesignated)
    );
    Ok(())
}

#[test]
fn a_write_under_a_statement_still_carries_its_strict_proof() -> Outcome {
    let Base {
        mut w,
        granter,
        guest,
        receivers: [one, _],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    w.mesh.deliver(one, &grant)?;
    let mut change = w.mesh.change(guest, w.owner, note_of(b"1")?)?;
    change.by = ActsBy::Statement(grant.header().id());
    change.authority = myko_entry::Authority::Strict(myko_entry::Decision::new(
        myko_entry::RecordVersion(1),
        ListVersion::FIRST,
        Vec::new(),
    ));
    let forged = w
        .mesh
        .forge_content(guest, w.project, &Content::Change(Box::new(change)))?;
    assert!(matches!(
        w.mesh.deliver(one, &forged)?,
        Verdict::Refused(Refusal::NoMajority(_))
    ));
    Ok(())
}

#[test]
fn a_second_acceptance_judges_again_what_the_removal_of_the_first_cut() -> Outcome {
    let Base {
        mut w,
        second: lent,
        guest,
        receivers: [one, other],
        ..
    } = base()?;
    let (borrower, founding) = w.mesh.found_principal(guest, &[(guest, EVERY_ROLE)])?;
    let under_borrower = Root::Principal(borrower);
    w.mesh.deliver(lent, &founding)?;
    let lending = w.mesh.lend(lent, borrower)?;
    w.mesh.deliver(guest, &lending)?;
    let first = w.mesh.accept_lending(guest, &lending)?;
    let write = w
        .mesh
        .act_for(lent, borrower, &lending, under_borrower, &note_of(b"1")?)?;
    // The borrower withdraws its half, and then accepts again.
    let withdrawn =
        Removal::new(Removed::Statement(first.header().id()), Vec::new()).ok_or("a removal")?;
    let removal = w
        .mesh
        .node_mut(guest)?
        .state(under_borrower, Statement::Removal(withdrawn))?;
    let again = w.mesh.accept_lending(guest, &lending)?;
    hand(
        &mut w,
        one,
        &[&founding, &lending, &first, &write, &removal],
    )?;
    assert_eq!(
        stands(&w, one, &write)?,
        Some(lapsed(Lapse::Removed {
            statement: first.header().id(),
            removal: removal.header().id(),
        }))
    );
    hand(&mut w, one, &[&again])?;
    hand(
        &mut w,
        other,
        &[&founding, &lending, &first, &removal, &again, &write],
    )?;
    for node in [one, other] {
        assert_eq!(stands(&w, node, &write)?, FINAL);
    }
    Ok(())
}

#[test]
fn a_second_fork_lower_in_a_chain_holds_the_entries_between() -> Outcome {
    let Base {
        mut w,
        granter,
        guest,
        receivers: [one, other],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let mut line = Vec::new();
    for value in [b"1", b"2", b"3", b"4"] {
        line.push(
            w.mesh
                .write_under(guest, &grant, w.project, &note_of(value)?)?,
        );
    }
    let [first, second, third, fourth] = line.as_slice() else {
        return Err("four writes".into());
    };
    let twin_after = |before: &Entry, value: &[u8]| -> Outcome<Entry> {
        let mut change = w.mesh.change(guest, w.owner, note_of(value)?)?;
        change.by = ActsBy::Statement(grant.header().id());
        w.mesh.forge_at(
            guest,
            Place::Next(Link::after(&head_of(before)?).ok_or("the chain is full")?),
            &Content::Change(Box::new(change)),
        )
    };
    let twin_of_fourth = twin_after(third, b"4, again")?;
    let twin_of_second = twin_after(first, b"2, again")?;
    // The chain forks at 4 and then at 2, or at 2 and then at 4.
    hand(
        &mut w,
        one,
        &[
            &grant,
            first,
            second,
            third,
            fourth,
            &twin_of_fourth,
            &twin_of_second,
        ],
    )?;
    hand(
        &mut w,
        other,
        &[
            &grant,
            first,
            &twin_of_second,
            second,
            third,
            fourth,
            &twin_of_fourth,
        ],
    )?;
    for node in [one, other] {
        assert_eq!(stands(&w, node, first)?, FINAL);
        // The third write shares its number with nothing. It sits past the
        // lower fork all the same.
        assert_eq!(stands(&w, node, third)?, Some((Verdict::Held, false)));
        for forked in [second, &twin_of_second, fourth, &twin_of_fourth] {
            assert!(matches!(
                stands(&w, node, forked)?,
                Some((Verdict::Forked(_), false))
            ));
        }
    }
    Ok(())
}

#[test]
fn a_receipt_past_the_fork_of_its_signers_chain_covers_no_fork() -> Outcome {
    let Base {
        mut w,
        granter,
        second,
        third,
        guest,
        receivers: [one, other],
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let below = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
    let covered = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"2")?)?;
    let mut change = w.mesh.change(guest, w.owner, note_of(b"2, again")?)?;
    change.by = ActsBy::Statement(grant.header().id());
    let twin = w.mesh.forge_at(
        guest,
        Place::Next(Link::after(&head_of(&below)?).ok_or("the chain is full")?),
        &Content::Change(Box::new(change)),
    )?;
    // Two voters of three cover one branch.
    let receipts = [
        receipt(&w, second, (w.owner, w.project), &[&covered], 1)?,
        receipt(&w, third, (w.owner, w.project), &[&covered], 1)?,
    ];
    hand(
        &mut w,
        one,
        &[&grant, &below, &covered, &twin, &receipts[0], &receipts[1]],
    )?;
    assert_eq!(stands(&w, one, &covered)?, FINAL);
    // One of the two signers forks its own chain at its receipt. The
    // receipt no longer counts, and one voter of three is no majority.
    let forks_signer = twin_of_first(&w, third, b"twin")?;
    hand(&mut w, one, &[&forks_signer])?;
    hand(
        &mut w,
        other,
        &[
            &forks_signer,
            &receipts[1],
            &receipts[0],
            &grant,
            &below,
            &twin,
            &covered,
        ],
    )?;
    for node in [one, other] {
        assert_eq!(stands(&w, node, &below)?, FINAL);
        for branch in [&covered, &twin] {
            assert!(matches!(
                stands(&w, node, branch)?,
                Some((Verdict::Forked(_), false))
            ));
        }
    }
    Ok(())
}

#[test]
fn a_node_whose_own_chain_forked_writes_nothing_more_in_it() -> Outcome {
    let Base { mut w, second, .. } = base()?;
    let own = w.mesh.write(second, w.project, "note", "title", b"1")?;
    let twin = twin_of_first(&w, second, b"twin")?;
    assert!(matches!(w.mesh.deliver(second, &twin)?, Verdict::Forked(_)));
    assert_eq!(w.mesh.shelf(second, &own)?, Some(Shelf::Held));
    let attempt = w.mesh.node_mut(second)?.write(w.project, note_of(b"2")?);
    assert!(
        matches!(&attempt, Err(WriteError::NotAccepted(Verdict::Held))),
        "{attempt:?}"
    );
    Ok(())
}

#[test]
fn refused_content_takes_back_what_its_header_stood_for() -> Outcome {
    let Base {
        mut w,
        granter,
        guest,
        receivers: [one, other],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    // The guest writes as a designated node, which it is not. Then it
    // writes under its grant.
    let change = w.mesh.change(guest, w.owner, note_of(b"1")?)?;
    let refused = w
        .mesh
        .forge_content(guest, w.project, &Content::Change(Box::new(change)))?;
    let mut change = w.mesh.change(guest, w.owner, note_of(b"2")?)?;
    change.by = ActsBy::Statement(grant.header().id());
    let after = w.mesh.forge_at(
        guest,
        Place::Next(Link::after(&head_of(&refused)?).ok_or("the chain is full")?),
        &Content::Change(Box::new(change)),
    )?;
    // A header alone continues its chain, and the next entry stands on it.
    w.mesh.deliver(one, &grant)?;
    assert_eq!(w.mesh.deliver_header(one, &refused)?, Verdict::Withheld);
    assert_eq!(w.mesh.deliver(one, &after)?, Verdict::Accepted);
    // The content arrives and is refused. The node keeps it, since it held
    // the header, and nothing stands on it any more.
    let not_designated = Verdict::Refused(Refusal::NotDesignated);
    assert_eq!(w.mesh.deliver(one, &refused)?, not_designated);
    assert_eq!(
        stands(&w, one, &refused)?,
        Some((not_designated.clone(), false))
    );
    assert_eq!(w.mesh.shelf(one, &refused)?, Some(Shelf::Quarantined));
    assert_eq!(w.mesh.shelf(one, &after)?, Some(Shelf::Quarantined));
    // A node that saw the content first keeps neither.
    w.mesh.deliver(other, &grant)?;
    assert_eq!(w.mesh.deliver(other, &refused)?, not_designated);
    assert!(matches!(
        w.mesh.deliver(other, &after)?,
        Verdict::Refused(Refusal::UnknownChain(_))
    ));
    Ok(())
}

#[test]
fn refused_content_of_a_header_that_nothing_rests_on_is_refused() -> Outcome {
    let Base {
        mut w,
        guest,
        receivers: [one, _],
        ..
    } = base()?;
    let change = w.mesh.change(guest, w.owner, note_of(b"1")?)?;
    let refused = w
        .mesh
        .forge_content(guest, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(w.mesh.deliver_header(one, &refused)?, Verdict::Withheld);
    let not_designated = Verdict::Refused(Refusal::NotDesignated);
    assert_eq!(w.mesh.deliver(one, &refused)?, not_designated);
    assert_eq!(stands(&w, one, &refused)?, Some((not_designated, false)));
    assert_eq!(w.mesh.shelf(one, &refused)?, Some(Shelf::Quarantined));
    Ok(())
}

#[test]
fn content_does_not_rest_on_what_its_own_header_let_in() -> Outcome {
    let Base {
        mut w,
        second: lent,
        guest,
        receivers: [one, other],
        ..
    } = base()?;
    let (borrower, founding) = w.mesh.found_principal(guest, &[(guest, EVERY_ROLE)])?;
    let under_borrower = Root::Principal(borrower);
    w.mesh.deliver(lent, &founding)?;
    // The lent node writes under its lending before any acceptance, and
    // then lends itself a second time.
    let lending = w.mesh.lend(lent, borrower)?;
    let write = w
        .mesh
        .act_for(lent, borrower, &lending, under_borrower, &note_of(b"1")?)?;
    let again = Statement::Lending(myko_entry::Lending {
        lender: w.owner,
        node: w.mesh.node(lent)?.id(),
        borrower,
        not_before: None,
        not_after: Some(WallTime(5_000)),
    });
    let second_lending = w.mesh.forge_at(
        lent,
        Place::Next(Link::after(&head_of(&write)?).ok_or("the chain is full")?),
        &Content::Statement(Box::new(again)),
    )?;
    // The borrower accepts the second lending, and after that the first.
    // So its acceptance of the first rests on the write, through the
    // second lending.
    let accepts = |lending: &Entry| {
        Content::Statement(Box::new(Statement::LendingAccepted(
            myko_entry::LendingAccepted {
                lending: lending.header().id(),
            },
        )))
    };
    let accepted_second = w
        .mesh
        .forge_content(guest, under_borrower, &accepts(&second_lending))?;
    let accepted_first = w.mesh.forge_at(
        guest,
        Place::Next(Link::after(&head_of(&accepted_second)?).ok_or("the chain is full")?),
        &accepts(&lending),
    )?;
    let after = [&second_lending, &accepted_second, &accepted_first];

    // The write's header alone lets the rest in.
    hand(&mut w, one, &[&founding, &lending])?;
    assert_eq!(w.mesh.deliver_header(one, &write)?, Verdict::Withheld);
    for entry in after {
        assert_eq!(w.mesh.deliver(one, entry)?, Verdict::Accepted);
    }
    // Its content needs the acceptance, which needs the write. Neither
    // stands, as on a node that held the write whole from the start.
    let no_acceptance = Verdict::Refused(Refusal::NoAcceptance);
    assert_eq!(w.mesh.deliver(one, &write)?, no_acceptance);
    for entry in after {
        assert_eq!(w.mesh.shelf(one, entry)?, Some(Shelf::Quarantined));
    }
    hand(&mut w, other, &[&founding, &lending])?;
    assert_eq!(w.mesh.deliver(other, &write)?, no_acceptance);
    for entry in after {
        assert!(matches!(w.mesh.deliver(other, entry)?, Verdict::Pending(_)));
    }
    Ok(())
}
