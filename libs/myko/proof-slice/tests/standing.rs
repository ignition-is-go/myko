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

#[test]
fn a_grant_without_an_end_makes_final_what_another_left_open() -> Outcome {
    let Base {
        mut w,
        granter,
        guest: person_node,
        receivers: [one, other],
        ..
    } = base()?;
    let (person, founding) = w
        .mesh
        .found_principal(person_node, &[(person_node, EVERY_ROLE)])?;
    let granted = |not_after| {
        Statement::Grant(myko_entry::Grant {
            holder: myko_entry::Holder::Principal(person),
            access: myko_entry::Access::Write,
            scope: myko_entry::Scope::Root,
            not_before: None,
            not_after,
        })
    };
    let ending = w
        .mesh
        .node_mut(granter)?
        .state(w.project, granted(Some(WallTime(100))))?;
    let open = w.mesh.node_mut(granter)?.state(w.project, granted(None))?;
    let change = w.mesh.change(person_node, person, note_of(b"1")?)?;
    let write = w
        .mesh
        .forge_content(person_node, w.project, &Content::Change(Box::new(change)))?;
    hand(&mut w, one, &[&founding, &ending, &write])?;
    assert_eq!(stands(&w, one, &write)?, FOR_NOW);
    hand(&mut w, one, &[&open])?;
    hand(&mut w, other, &[&founding, &ending, &open, &write])?;
    for node in [one, other] {
        assert_eq!(stands(&w, node, &write)?, FINAL);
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
