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
    ActsBy, ChainHead, ChainId, Content, DecisionId, Delivery, Entry, EntryId, Link, Opened, Opens,
    Place, PrincipalId, Receipt, RecordVersion, Removal, Removed, Roles, Root, Sequence,
    Signer as _, Signs, Starts, Statement, WallTime,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Record, Shelf};
use myko_node::{
    Awaiting, Clock, Entropy, Env, HeadReading, Identity, Lapse, Node, Refusal, Verdict, WriteError,
};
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
        DecisionId::founding(&owner),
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

    fn commit_noted(&mut self, batch: Vec<Record>, notes: Vec<Note>) -> Result<(), JournalError> {
        let Some(left) = self.commits_left.get().checked_sub(1) else {
            return Err(JournalError("the disk stopped".to_owned()));
        };
        self.commits_left.set(left);
        self.inner.commit_noted(batch, notes)
    }

    fn note(&self, name: &[u8]) -> Result<Option<Vec<u8>>, JournalError> {
        self.inner.note(name)
    }

    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.inner.notes()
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

fn write_for(b: &Base, by: &Person, grant: &Entry) -> Outcome<Entry> {
    let change = b.w.mesh.change_as(by.node, by.id, grant, note_of(b"1")?)?;
    b.w.mesh
        .forge_content(by.node, b.w.project, &Content::Change(Box::new(change)))
}

#[test]
fn a_write_stands_or_falls_with_the_grant_it_names() -> Outcome {
    let mut b = base()?;
    let [one, other] = b.receivers;
    let holder = person(&mut b)?;
    let ending = grant_all(&mut b, &holder, Some(100))?;
    let open = grant_all(&mut b, &holder, None)?;
    let under_ending = write_for(&b, &holder, &ending)?;
    let under_open = write_for(&b, &holder, &open)?;
    let granter = b.granter;
    let removal = remove(&mut b.w, granter, &open, Vec::new())?;
    let all = [
        &holder.founding,
        &ending,
        &open,
        &under_ending,
        &under_open,
        &removal,
    ];
    hand(&mut b.w, one, &all)?;
    hand(
        &mut b.w,
        other,
        &[all[0], all[5], all[2], all[1], all[3], all[4]],
    )?;
    let cut = Some(lapsed(Lapse::Removed {
        statement: open.header().id(),
        removal: removal.header().id(),
    }));
    for node in [one, other] {
        // Each grant covers both writes. The other one decides neither.
        assert_eq!(stands(&b.w, node, &under_ending)?, FOR_NOW);
        assert_eq!(stands(&b.w, node, &under_open)?, cut);
    }
    b.w.mesh.set_now(101);
    b.w.mesh.expire(one)?;
    assert_eq!(
        stands(&b.w, one, &under_ending)?,
        Some(lapsed(Lapse::Expired {
            statement: ending.header().id(),
        }))
    );
    Ok(())
}

/// A renewal is a new statement. It brings back no write made under the old
/// one, and the owner can list what stays held.
#[test]
fn a_renewal_brings_back_no_write_made_under_the_old_grant() -> Outcome {
    let mut b = base()?;
    let [one, _] = b.receivers;
    let (granter, root) = (b.granter, b.w.project);
    let holder = person(&mut b)?;
    let old = grant_all(&mut b, &holder, None)?;
    let before = write_for(&b, &holder, &old)?;
    let removal = remove(&mut b.w, granter, &old, Vec::new())?;
    let renewed = grant_all(&mut b, &holder, None)?;
    let after = write_for(&b, &holder, &renewed)?;
    hand(
        &mut b.w,
        one,
        &[&holder.founding, &old, &before, &removal, &renewed, &after],
    )?;
    let (cut, _) = lapsed(Lapse::Removed {
        statement: old.header().id(),
        removal: removal.header().id(),
    });
    assert_eq!(stands(&b.w, one, &before)?, Some((cut.clone(), false)));
    assert_eq!(stands(&b.w, one, &after)?, FINAL);
    assert_eq!(
        b.w.mesh
            .node(one)?
            .held(&root)?
            .into_iter()
            .map(|(id, standing)| (id, standing.verdict))
            .collect::<Vec<_>>(),
        [(before.header().id(), cut)]
    );
    Ok(())
}

/// A writer that holds two grants which cover its write names the one that
/// allows it now and ends last.
#[test]
fn a_writer_names_the_grant_in_force_that_ends_last() -> Outcome {
    let named = |entry: &Entry| match entry.content().open() {
        Ok(Opened::Content(Content::Change(change))) => match change.by {
            ActsBy::Grant { grant, .. } => Some(grant),
            _ => None,
        },
        _ => None,
    };
    let mut b = base()?;
    let (granter, root) = (b.granter, b.w.project);
    let holder = person(&mut b)?;
    let node = holder.node;
    let write = |b: &mut Base| {
        b.w.mesh
            .node_mut(node)?
            .write_for(root, holder.id, note_of(b"1")?)
            .map_err(Into::into)
    };
    let short = grant_all(&mut b, &holder, Some(100))?;
    let long = grant_all(&mut b, &holder, Some(200))?;
    hand(&mut b.w, node, &[&short, &long])?;
    let entry: Outcome<Entry> = write(&mut b);
    assert_eq!(named(&entry?), Some(long.header().id()));
    let open = grant_all(&mut b, &holder, None)?;
    hand(&mut b.w, node, &[&open])?;
    let entry: Outcome<Entry> = write(&mut b);
    assert_eq!(named(&entry?), Some(open.header().id()));
    // Its owner removes the last two. The first still allows the write.
    for grant in [&open, &long] {
        let removal = remove(&mut b.w, granter, grant, Vec::new())?;
        hand(&mut b.w, node, &[&removal])?;
    }
    let entry: Outcome<Entry> = write(&mut b);
    assert_eq!(named(&entry?), Some(short.header().id()));
    // Past its end no grant allows one, and the refusal says why.
    b.w.mesh.set_now(101);
    let entry: Outcome<Entry> = write(&mut b);
    assert!(entry.is_err());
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
    let mut change = w.mesh.change_as(helper, person, &theirs, note_of(b"3")?)?;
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
    let mut draft = note_of(b"1")?;
    let list = DecisionId::founding(&w.owner);
    let first = RecordVersion(1);
    draft.authority = w
        .mesh
        .decide_on(granter, list, w.project, &draft, first, &[])?;
    let mut change = w.mesh.change(guest, w.owner, draft)?;
    change.by = ActsBy::Statement(grant.header().id());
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
fn a_second_acceptance_brings_back_nothing_the_removal_of_the_first_cut() -> Outcome {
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
    let cut = Some(lapsed(Lapse::Removed {
        statement: first.header().id(),
        removal: removal.header().id(),
    }));
    assert_eq!(stands(&w, one, &write)?, cut);
    hand(&mut w, one, &[&again])?;
    hand(
        &mut w,
        other,
        &[&founding, &lending, &first, &removal, &again, &write],
    )?;
    for node in [one, other] {
        assert_eq!(stands(&w, node, &write)?, cut);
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

/// D1. The chain goes on past an entry whose content is refused. A node that
/// holds it whole and a node that holds its header say the same of every
/// other entry, whichever they held first.
#[test]
fn an_entry_after_a_refused_one_stands_the_same_beside_its_header() -> Outcome {
    let Base {
        mut w,
        granter,
        second,
        guest,
        receivers: [one, other],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    // The guest writes as a designated node, which it is not. Then it
    // writes under its grant.
    let refused = w.mesh.forge(guest, w.owner, w.project, note_of(b"1")?)?;
    let after = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"2")?)?;
    let not_designated = Verdict::Refused(Refusal::NotDesignated);

    hand(&mut w, one, &[&grant])?;
    assert_eq!(w.mesh.deliver_header(one, &refused)?, Verdict::Withheld);
    assert_eq!(w.mesh.deliver(one, &after)?, Verdict::Accepted);
    hand(&mut w, other, &[&grant])?;
    assert_eq!(w.mesh.deliver(other, &refused)?, not_designated);
    assert_eq!(w.mesh.deliver(other, &after)?, Verdict::Accepted);
    for node in [one, other] {
        assert_eq!(stands(&w, node, &after)?, FINAL);
    }

    // The content reaches the node that held the header. It shows nothing of
    // it, and what came after stands as it did.
    assert_eq!(w.mesh.deliver(one, &refused)?, not_designated);
    for node in [one, other] {
        w.mesh.restart(node)?;
        let refused = refused.header().id();
        let standing = w.mesh.node(node)?.standing_of(&refused).ok_or("kept")?;
        assert!(standing.in_chain && !standing.is_permitted());
        let kept = w
            .mesh
            .node(node)?
            .journal()
            .entry(&refused)?
            .ok_or("kept")?;
        assert_eq!(kept.shelf, Shelf::Held);
        assert_eq!(stands(&w, node, &after)?, FINAL);
    }
    // A receipt names the end of the chain at both.
    w.mesh.deliver(second, &grant)?;
    w.mesh.deliver(second, &refused)?;
    w.mesh.deliver(second, &after)?;
    let receipt = w.mesh.receipt(second, w.project)?;
    let Opened::Content(Content::Receipt(receipt)) = receipt.content().open()? else {
        return Err("a receipt".into());
    };
    assert!(receipt.heads().contains(&head_of(&after)?));
    Ok(())
}

/// D1. Two entries with one number fork their chain, though what one of them
/// says is refused. A header says no more, so a node that holds headers alone
/// finds the same fork.
#[test]
fn a_refused_entry_forks_its_chain_as_its_header_does() -> Outcome {
    let Base {
        mut w,
        granter,
        guest,
        receivers: [one, other],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
    let refused = twin_of_first(&w, guest, b"as a designated node")?;
    for (node, whole) in [(one, true), (other, false)] {
        hand(&mut w, node, &[&grant, &write])?;
        if whole {
            w.mesh.deliver(node, &refused)?;
        } else {
            w.mesh.deliver_header(node, &refused)?;
        }
        assert!(matches!(
            stands(&w, node, &write)?,
            Some((Verdict::Forked(_), false))
        ));
    }
    Ok(())
}

/// D1. What rests on a statement is not final beside a header that a voter
/// signed, since that entry may be a removal. When it is, the content says
/// so, and nothing final was taken back.
#[test]
fn a_voters_header_keeps_what_rests_on_a_statement_provisional() -> Outcome {
    let Base {
        mut w,
        granter,
        second,
        guest,
        receivers: [one, _],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &note_of(b"1")?)?;
    let own = w.mesh.write(second, w.project, "note", "title", b"own")?;
    let harmless = w.mesh.write(granter, w.project, "note", "title", b"2")?;
    let removal = remove(&mut w, granter, &grant, Vec::new())?;
    hand(&mut w, one, &[&grant, &write, &own])?;
    assert_eq!(stands(&w, one, &write)?, FINAL);
    // Content that removes nothing gives back what its header took.
    assert_eq!(w.mesh.deliver_header(one, &harmless)?, Verdict::Withheld);
    assert_eq!(stands(&w, one, &write)?, FOR_NOW);
    hand(&mut w, one, &[&harmless])?;
    assert_eq!(stands(&w, one, &write)?, FINAL);
    assert_eq!(w.mesh.deliver_header(one, &removal)?, Verdict::Withheld);
    assert_eq!(stands(&w, one, &write)?, FOR_NOW);
    // An owner's own write rests on no statement.
    assert_eq!(stands(&w, one, &own)?, FINAL);
    hand(&mut w, one, &[&removal])?;
    assert_eq!(
        stands(&w, one, &write)?,
        Some(lapsed(Lapse::Removed {
            statement: grant.header().id(),
            removal: removal.header().id(),
        }))
    );
    Ok(())
}

/// The owner lends its second node to the guest's principal.
struct Lent {
    b: Base,
    under: Root,
    founding: Entry,
    lending: Entry,
    accepted: Entry,
}

impl Lent {
    fn write(&mut self, value: &[u8]) -> Outcome<Entry> {
        let Root::Principal(borrower) = self.under else {
            return Err("a principal".into());
        };
        self.b.w.mesh.act_for(
            self.b.second,
            borrower,
            &self.lending,
            self.under,
            &note_of(value)?,
        )
    }

    /// The lender withdraws, naming `last`.
    fn withdraw(&mut self, last: Vec<ChainHead>) -> Outcome<Entry> {
        let removal = Removal::new(Removed::Statement(self.lending.header().id()), last)
            .ok_or("a removal names each chain once")?;
        let granter = self.b.granter;
        self.b.w.mesh.deliver(granter, &self.founding)?;
        self.b.w.mesh.deliver(granter, &self.lending)?;
        Ok(self
            .b
            .w
            .mesh
            .node_mut(granter)?
            .state(self.under, Statement::Removal(removal))?)
    }

    /// The borrower's receipt over `heads`.
    fn receipt(&self, heads: &[&Entry]) -> Outcome<Entry> {
        let Root::Principal(borrower) = self.under else {
            return Err("a principal".into());
        };
        receipt(&self.b.w, self.b.guest, (borrower, self.under), heads, 1)
    }

    /// The borrower's receipt over `heads`, by a signer that holds
    /// `removals`.
    fn receipt_knowing(&self, heads: &[&Entry], removals: &[&Entry]) -> Outcome<Entry> {
        let Root::Principal(borrower) = self.under else {
            return Err("a principal".into());
        };
        let heads = heads
            .iter()
            .map(|entry| head_of(entry))
            .collect::<Outcome<Vec<_>>>()?;
        let guest = self.b.guest;
        let signer = self.b.w.mesh.node(guest)?.id();
        let receipt = Receipt::new(
            borrower,
            DecisionId::founding(&borrower),
            signer,
            heads,
            WallTime(1),
        )
        .ok_or("a receipt names each chain once")?
        .naming(removals.iter().map(|entry| entry.header().id()).collect());
        self.b
            .w
            .mesh
            .forge_content(guest, self.under, &Content::Receipt(receipt))
    }
}

fn lent() -> Outcome<Lent> {
    let mut b = base()?;
    let (guest, second) = (b.guest, b.second);
    let (borrower, founding) =
        b.w.mesh
            .found_principal(guest, &[(guest, EVERY_ROLE), (b.third, EVERY_ROLE)])?;
    b.w.mesh.deliver(second, &founding)?;
    let lending = b.w.mesh.lend(second, borrower)?;
    b.w.mesh.deliver(guest, &lending)?;
    let accepted = b.w.mesh.accept_lending(guest, &lending)?;
    Ok(Lent {
        b,
        under: Root::Principal(borrower),
        founding,
        lending,
        accepted,
    })
}

/// D2. The lending, its acceptance and the write under it, each handed over
/// once, in every order.
#[test]
fn a_lent_write_ends_the_same_in_any_order_of_one_delivery_each() -> Outcome {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let mut l = lent()?;
        let write = l.write(b"1")?;
        // Another entry of the lent node's chain comes first, so the write
        // can arrive before the lending does.
        let three = [&l.lending, &l.accepted, &write];
        let one = l.b.receivers[0];
        l.b.w.mesh.deliver(one, &l.founding)?;
        l.b.w.mesh.deliver_header(one, &l.lending)?;
        for index in order {
            let next = three.get(index).ok_or("three entries")?;
            l.b.w.mesh.deliver(one, next)?;
        }
        for entry in three {
            assert_eq!(stands(&l.b.w, one, entry)?, FINAL, "{order:?}");
        }
    }
    Ok(())
}

/// D2. A write waits for the acceptance of the lending it names, though the
/// acceptance of another already named its signer.
#[test]
fn a_write_under_a_second_lending_waits_for_its_own_acceptance() -> Outcome {
    let mut l = lent()?;
    let one = l.b.receivers[0];
    let Root::Principal(borrower) = l.under else {
        return Err("a principal".into());
    };
    let (guest, second) = (l.b.guest, l.b.second);
    let again = l.b.w.mesh.lend(second, borrower)?;
    l.b.w.mesh.deliver(guest, &again)?;
    let accepted = l.b.w.mesh.accept_lending(guest, &again)?;
    let first = std::mem::replace(&mut l.lending, again.clone());
    let write = l.write(b"1")?;
    let w = &mut l.b.w;
    for entry in [&l.founding, &first, &l.accepted, &again] {
        w.mesh.deliver(one, entry)?;
    }
    assert_eq!(
        w.mesh.deliver(one, &write)?,
        Verdict::Refused(Refusal::NoAcceptance)
    );
    hand(w, one, &[&accepted])?;
    assert_eq!(stands(w, one, &write)?, FINAL);
    Ok(())
}

/// D1. A header from a voter of the lender may be the end of the lending.
#[test]
fn a_lenders_header_keeps_what_rests_on_the_lending_provisional() -> Outcome {
    let mut l = lent()?;
    let one = l.b.receivers[0];
    let write = l.write(b"1")?;
    for entry in [&l.founding, &l.lending, &l.accepted, &write] {
        l.b.w.mesh.deliver(one, entry)?;
    }
    assert_eq!(stands(&l.b.w, one, &write)?, FINAL);
    let removal = l.withdraw(Vec::new())?;
    assert_eq!(l.b.w.mesh.deliver_header(one, &removal)?, Verdict::Withheld);
    assert_eq!(stands(&l.b.w, one, &write)?, FOR_NOW);
    hand(&mut l.b.w, one, &[&removal])?;
    assert_eq!(
        stands(&l.b.w, one, &write)?,
        Some(lapsed(Lapse::Removed {
            statement: l.lending.header().id(),
            removal: removal.header().id(),
        }))
    );
    Ok(())
}

/// D2. An acceptance past an uncovered fork of its chain is in force for
/// nothing, so a lent node acts again once another voter accepts.
#[test]
fn an_acceptance_past_a_fork_lets_nobody_act() -> Outcome {
    let mut l = lent()?;
    let one = l.b.receivers[0];
    let guest = l.b.guest;
    let write = l.write(b"1")?;
    for entry in [&l.founding, &l.lending, &l.accepted, &write] {
        l.b.w.mesh.deliver(one, entry)?;
    }
    assert_eq!(stands(&l.b.w, one, &write)?, FINAL);
    let Root::Principal(borrower) = l.under else {
        return Err("a principal".into());
    };
    let twin = l.b.w.mesh.change(guest, borrower, note_of(b"twin")?)?;
    let twin = l.b.w.mesh.forge_at(
        guest,
        Place::Next(Link::after(&head_of(&l.founding)?).ok_or("the chain is full")?),
        &Content::Change(Box::new(twin)),
    )?;
    l.b.w.mesh.deliver(one, &twin)?;
    assert!(matches!(
        stands(&l.b.w, one, &l.accepted)?,
        Some((Verdict::Forked(_), false))
    ));
    assert_eq!(
        stands(&l.b.w, one, &write)?,
        Some(lapsed(Lapse::SetAside {
            statement: l.lending.header().id(),
        }))
    );
    let third = l.b.third;
    for entry in [&l.founding, &l.lending] {
        l.b.w.mesh.deliver(third, entry)?;
    }
    let again = l.b.w.mesh.accept_lending(third, &l.lending)?;
    hand(&mut l.b.w, one, &[&again])?;
    assert_eq!(stands(&l.b.w, one, &write)?, FINAL);
    Ok(())
}

/// D3. An accepted lending names the lender's voters, who may withdraw it.
/// A member with no vote has nothing to say there.
#[test]
fn an_accepted_lending_names_no_member_without_a_vote() -> Outcome {
    let Base {
        mut w,
        guest,
        receivers: [one, _],
        ..
    } = base()?;
    let [lender, voter, member] = [
        w.mesh.start("lender")?,
        w.mesh.start("voter")?,
        w.mesh.start("member")?,
    ];
    let no_vote = Roles {
        signs: Signs::Receipts,
        hosts_proof_page: false,
    };
    let (_, lending_owner) = w.mesh.found_principal(
        lender,
        &[(lender, EVERY_ROLE), (voter, EVERY_ROLE), (member, no_vote)],
    )?;
    let (borrower, founding) = w.mesh.found_principal(guest, &[(guest, EVERY_ROLE)])?;
    let root = Root::Principal(borrower);
    w.mesh.deliver(lender, &founding)?;
    let lending = w.mesh.lend(lender, borrower)?;
    w.mesh.deliver(guest, &lending_owner)?;
    w.mesh.deliver(guest, &lending)?;
    let accepted = w.mesh.accept_lending(guest, &lending)?;
    for entry in [&lending_owner, &founding, &lending, &accepted] {
        w.mesh.deliver(one, entry)?;
    }
    for (by, expected) in [
        (voter, Verdict::Withheld),
        (
            member,
            Verdict::Pending(Awaiting::Naming(w.mesh.node(member)?.id())),
        ),
    ] {
        let entry = w.mesh.forge(by, borrower, root, note_of(b"1")?)?;
        assert_eq!(w.mesh.deliver_header(one, &entry)?, expected);
    }
    Ok(())
}

/// D3. A node keeps the entries of a key that nothing accepted names, whole
/// or as headers, in quarantine. It names their chain in no receipt. A
/// statement that names the key has them judged then.
#[test]
fn an_unnamed_signers_entries_wait_until_something_accepted_names_it() -> Outcome {
    let Base {
        mut w,
        granter,
        second,
        guest,
        receivers: [one, _],
        ..
    } = base()?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let mut writes = Vec::new();
    for value in [b"1", b"2", b"3"] {
        writes.push(
            w.mesh
                .write_under(guest, &grant, w.project, &note_of(value)?)?,
        );
    }
    let [first, second_write, third] = writes.as_slice() else {
        return Err("three writes".into());
    };
    let waits = Verdict::Pending(Awaiting::Naming(w.mesh.node(guest)?.id()));
    for node in [one, second] {
        assert_eq!(w.mesh.deliver_header(node, first)?, waits);
        assert!(matches!(
            w.mesh.deliver(node, second_write)?,
            Verdict::Pending(Awaiting::Statement(_))
        ));
        assert_eq!(w.mesh.deliver_header(node, third)?, waits);
        for write in &writes {
            assert_eq!(w.mesh.shelf(node, write)?, Some(Shelf::Quarantined));
        }
    }
    let chain = first.header().chain();
    // The signer holds an entry of its own, so a receipt has one to name.
    w.mesh.write(second, w.project, "own", "title", b"own")?;
    assert!(!names(&w.mesh.receipt(second, w.project)?, chain)?);
    for node in [one, second] {
        assert_eq!(w.mesh.deliver(node, &grant)?, Verdict::Accepted);
        assert_eq!(stands(&w, node, first)?, Some((Verdict::Withheld, false)));
        assert_eq!(stands(&w, node, second_write)?, FINAL);
        assert_eq!(stands(&w, node, third)?, Some((Verdict::Withheld, false)));
    }
    // A receipt covers no entry that its signer holds as a header.
    assert!(!names(&w.mesh.receipt(second, w.project)?, chain)?);
    w.mesh.deliver(second, first)?;
    assert!(names(&w.mesh.receipt(second, w.project)?, chain)?);
    Ok(())
}

/// D3. An offer nobody accepted names nobody: its chain is in no receipt.
#[test]
fn a_lending_that_nobody_accepted_puts_its_chain_in_no_receipt() -> Outcome {
    let Base {
        mut w,
        second: lent,
        guest,
        ..
    } = base()?;
    let (borrower, founding) = w.mesh.found_principal(guest, &[(guest, EVERY_ROLE)])?;
    let root = Root::Principal(borrower);
    w.mesh.deliver(lent, &founding)?;
    let lending = w.mesh.lend(lent, borrower)?;
    assert_eq!(w.mesh.deliver(guest, &lending)?, Verdict::Accepted);
    let chain = lending.header().chain();
    let before = w.mesh.receipt(guest, root)?;
    assert!(!names(&before, chain)?);
    w.mesh.accept_lending(guest, &lending)?;
    let after = w.mesh.receipt(guest, root)?;
    assert!(names(&after, chain)?);
    Ok(())
}

/// Whether a receipt names a head of `chain`.
fn names(entry: &Entry, chain: ChainId) -> Outcome<bool> {
    let Opened::Content(Content::Receipt(receipt)) = entry.content().open()? else {
        return Err("a receipt".into());
    };
    Ok(receipt.heads().iter().any(|head| head.chain == chain))
}

/// D5. A lender withdraws and names no entry of the lent node's chain. What
/// the borrower's receipt covered before its signer saw the removal stands,
/// and nothing else does.
#[test]
fn a_lenders_removal_that_names_no_entry_leaves_finished_work() -> Outcome {
    let mut l = lent()?;
    let finished = l.write(b"finished")?;
    let open = l.write(b"open")?;
    let seen = l.receipt(&[&finished])?;
    let removal = l.withdraw(Vec::new())?;
    // The borrower's signer holds the removal, and covers all of the chain.
    let too_late = l.receipt_knowing(&[&open], &[&removal])?;
    let [one, other] = l.b.receivers;
    let cut = Some(lapsed(Lapse::Removed {
        statement: l.lending.header().id(),
        removal: removal.header().id(),
    }));
    let order = [
        &l.founding,
        &l.lending,
        &l.accepted,
        &finished,
        &open,
        &removal,
    ];
    hand(&mut l.b.w, one, &order)?;
    // No receipt says that any of it was finished.
    for entry in [&finished, &open] {
        assert_eq!(stands(&l.b.w, one, entry)?, cut);
    }
    hand(&mut l.b.w, one, &[&seen, &too_late])?;
    hand(
        &mut l.b.w,
        other,
        &[
            &l.founding,
            &l.lending,
            &l.accepted,
            &seen,
            &removal,
            &too_late,
            &finished,
            &open,
        ],
    )?;
    for node in [one, other] {
        assert_eq!(stands(&l.b.w, node, &finished)?, FINAL);
        assert_eq!(stands(&l.b.w, node, &open)?, cut);
    }
    Ok(())
}

/// D5. A removal that names an entry says itself where the work ends, and no
/// receipt carries a write past it.
#[test]
fn a_lenders_removal_that_names_an_entry_ends_the_work_there() -> Outcome {
    let mut l = lent()?;
    let first = l.write(b"1")?;
    let second = l.write(b"2")?;
    let seen = l.receipt(&[&second])?;
    let removal = l.withdraw(vec![head_of(&first)?])?;
    let one = l.b.receivers[0];
    hand(
        &mut l.b.w,
        one,
        &[
            &l.founding,
            &l.lending,
            &l.accepted,
            &first,
            &second,
            &seen,
            &removal,
        ],
    )?;
    assert_eq!(stands(&l.b.w, one, &first)?, FINAL);
    assert!(matches!(
        stands(&l.b.w, one, &second)?,
        Some((Verdict::NotInForce(Lapse::Removed { .. }), false))
    ));
    Ok(())
}

/// A receipt names its signer by node and by key. A voter's node named by
/// another key signs nothing.
#[test]
fn a_receipt_is_signed_with_the_key_the_list_gives_its_signer() -> Outcome {
    let Base {
        mut w,
        granter,
        second,
        third,
        receivers: [one, _],
        ..
    } = base()?;
    let write = w.mesh.write(granter, w.project, "note", "title", b"1")?;
    // The third node signs, and names the second as the signer. Both vote.
    let stolen = Receipt::new(
        w.owner,
        DecisionId::founding(&w.owner),
        w.mesh.node(second)?.id(),
        vec![head_of(&write)?],
        WallTime(1),
    )
    .ok_or("a receipt")?;
    let stolen = w
        .mesh
        .forge_content(third, w.project, &Content::Receipt(stolen))?;
    hand(&mut w, one, &[&write])?;
    assert_eq!(
        w.mesh.deliver(one, &stolen)?,
        Verdict::Refused(Refusal::NotAReceiptSigner)
    );
    Ok(())
}

/// A link names the entry before it in its own chain. One that names an
/// entry of another chain, with the right number, is broken.
#[test]
fn a_link_into_another_chain_is_broken() -> Outcome {
    let Base {
        mut w,
        granter,
        second,
        receivers: [one, other],
        ..
    } = base()?;
    let theirs = w.mesh.write(granter, w.project, "note", "title", b"1")?;
    let place = head_of(&theirs)?.number;
    let mut line = vec![w.mesh.write(second, w.project, "note", "title", b"own")?];
    while head_of(line.last().ok_or("an entry")?)?.number < place {
        line.push(w.mesh.write(second, w.project, "note", "title", b"own")?);
    }
    let own: Vec<&Entry> = line.iter().collect();
    let mut before = head_of(line.last().ok_or("an entry")?)?;
    assert_eq!(before.number, place);
    before.entry = theirs.header().id();
    let change = w.mesh.change(second, w.owner, note_of(b"2")?)?;
    let crossed = w.mesh.forge_at(
        second,
        Place::Next(Link::after(&before).ok_or("the chain is full")?),
        &Content::Change(Box::new(change)),
    )?;
    let broken = Verdict::Refused(Refusal::BrokenLink);
    hand(&mut w, one, &own)?;
    hand(&mut w, one, &[&theirs])?;
    assert_eq!(w.mesh.deliver(one, &crossed)?, broken);
    // Whichever comes first.
    hand(&mut w, other, &own)?;
    assert!(matches!(
        w.mesh.deliver(other, &crossed)?,
        Verdict::Pending(_)
    ));
    hand(&mut w, other, &[&theirs])?;
    assert_eq!(stands(&w, other, &crossed)?, Some((broken, false)));
    Ok(())
}

/// A head counts as known when a receipt signer of the owner named it. One
/// that any other key named moves nothing.
#[test]
fn a_head_that_no_receipt_signer_named_is_not_known() -> Outcome {
    let silent = Roles {
        signs: Signs::Nothing,
        hosts_proof_page: false,
    };
    let (mut w, [writer, signer, reader, member]) = World::with([
        ("a", EVERY_ROLE),
        ("b", EVERY_ROLE),
        ("c", EVERY_ROLE),
        ("silent", silent),
    ])?;
    let first = w.mesh.write(writer, w.project, "note", "title", b"1")?;
    let second = w.mesh.write(writer, w.project, "note", "title", b"2")?;
    hand(&mut w, reader, &[&first])?;
    let chain = first.header().chain();
    let current = HeadReading::Current(head_of(&first)?);
    let theirs = (w.owner, w.project);
    let claimed = receipt(&w, member, theirs, &[&second], 1)?;
    assert_eq!(
        w.mesh.deliver(reader, &claimed)?,
        Verdict::Refused(Refusal::NotAReceiptSigner)
    );
    assert_eq!(w.mesh.node(reader)?.head(&chain)?, current);
    let named = receipt(&w, signer, theirs, &[&second], 1)?;
    hand(&mut w, reader, &[&named])?;
    assert!(matches!(
        w.mesh.node(reader)?.head(&chain)?,
        HeadReading::Behind { .. }
    ));
    Ok(())
}
