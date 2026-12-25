//! A removal is final. What it took away stays taken, whatever its signer's
//! chain does later, whoever covers which branch, and in whatever order the
//! entries arrive. Only a new statement gives access again.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    ActsBy, Content, DecisionId, Entry, Lending, LendingAccepted, Link, Opens, Place, PrincipalId,
    Receipt, Removal, Removed, Root, Signer as _, Statement, WallTime,
};
use myko_node::{Lapse, Refusal, Standing, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, relaxed};

const fn removed(statement: &Entry, removal: &Entry) -> Verdict {
    Verdict::NotInForce(Lapse::Removed {
        statement: statement.header().id(),
        removal: removal.header().id(),
    })
}

/// Content signed with `by`'s key right after `last`, whatever else follows
/// it.
fn after(w: &World, by: Who, last: &Entry, content: &Content) -> Outcome<Entry> {
    let place = Place::Next(Link::after(&head_of(last)?).ok_or("the chain is full")?);
    w.mesh.forge_at(by, place, content)
}

fn removal_of(statement: &Entry, last: &[&Entry]) -> Outcome<Content> {
    let last = last
        .iter()
        .map(|entry| head_of(entry))
        .collect::<Outcome<Vec<_>>>()?;
    let removal = Removal::new(Removed::Statement(statement.header().id()), last)
        .ok_or("a removal names each chain once")?;
    Ok(Content::Statement(Box::new(Statement::Removal(removal))))
}

fn receipt_of(w: &World, by: Who, owner: PrincipalId, heads: &[&Entry]) -> Outcome<Content> {
    let heads = heads
        .iter()
        .map(|entry| head_of(entry))
        .collect::<Outcome<Vec<_>>>()?;
    Ok(Content::Receipt(
        Receipt::new(
            owner,
            DecisionId::founding(&owner),
            w.mesh.node(by)?.id(),
            heads,
            WallTime(1),
        )
        .ok_or("a receipt names each chain once")?,
    ))
}

/// The receipt `content`, by a signer that says it holds `removals`.
fn knowing(content: &Content, removals: &[&Entry]) -> Outcome<Content> {
    let Content::Receipt(receipt) = content else {
        return Err("a receipt".into());
    };
    let named = removals.iter().map(|entry| entry.header().id()).collect();
    Ok(Content::Receipt(receipt.clone().naming(named)))
}

fn stands(w: &World, at: Who, entry: &Entry) -> Outcome<Standing> {
    Ok(w.mesh
        .node(at)?
        .standing_of(&entry.header().id())
        .ok_or("the node does not keep it")?)
}

fn every_order<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    let Some((first, rest)) = items.split_first() else {
        return vec![Vec::new()];
    };
    every_order(rest)
        .into_iter()
        .flat_map(|order| {
            (0..=order.len()).map(move |at| {
                let mut order = order.clone();
                order.insert(at, first.clone());
                order
            })
        })
        .collect()
}

/// Three voters and a guest that writes under a grant. The first voter
/// signs, in this order, an entry of its own, the grant, another entry, the
/// removal of the grant, and one more entry.
struct Withdrawn {
    w: World,
    voters: [Who; 3],
    guest: Who,
    line: [Entry; 5],
    write: Entry,
    started: usize,
}

impl Withdrawn {
    fn new() -> Outcome<Self> {
        let (mut w, voters) = World::trio()?;
        let guest = w.mesh.start("guest")?;
        w.join(guest)?;
        let [_, voter, _] = voters;
        let first = w.mesh.write(voter, w.project, "own", "title", b"1")?;
        let grant = w.mesh.grant(voter, w.project, guest, "note")?;
        let between = w.mesh.write(voter, w.project, "own", "title", b"2")?;
        let removal = after(&w, voter, &between, &removal_of(&grant, &[])?)?;
        let last = Content::Change(Box::new(w.mesh.change(
            voter,
            w.owner,
            relaxed("own", "title", b"3")?,
        )?));
        let last = after(&w, voter, &removal, &last)?;
        let write =
            w.mesh
                .write_under(guest, &grant, w.project, &relaxed("note", "title", b"g")?)?;
        Ok(Self {
            w,
            voters,
            guest,
            line: [first, grant, between, removal, last],
            write,
            started: 0,
        })
    }

    const fn grant(&self) -> &Entry {
        let [_, grant, ..] = &self.line;
        grant
    }

    const fn removal(&self) -> &Entry {
        let [_, _, _, removal, _] = &self.line;
        removal
    }

    /// Another entry of the voter after the entry at `place` of its line.
    fn twin(&self, place: usize) -> Outcome<Entry> {
        let [_, voter, _] = self.voters;
        let draft = relaxed("own", "title", b"another")?;
        let change = Content::Change(Box::new(self.w.mesh.change(voter, self.w.owner, draft)?));
        after(
            &self.w,
            voter,
            self.line.get(place).ok_or("no such place")?,
            &change,
        )
    }

    fn reader(&mut self) -> Outcome<Who> {
        self.started = self.started.saturating_add(1);
        let reader = self.w.mesh.start(&format!("reader-{}", self.started))?;
        self.w.join(reader)?;
        Ok(reader)
    }

    fn hand(&mut self, to: Who, entries: &[Entry]) -> Outcome {
        for entry in entries {
            self.w.mesh.deliver(to, entry)?;
        }
        Ok(())
    }

    const fn cut(&self) -> Standing {
        Standing {
            in_chain: true,
            verdict: removed(self.grant(), self.removal()),
            provisional: false,
            lacks: None,
        }
    }
}

/// The history the reviewer found. The copy of a voter's disk signs anything
/// at the number of the removal.
#[test]
fn a_copy_of_a_voters_disk_brings_back_nothing_the_voter_took_away() -> Outcome {
    let (mut w, [_, voter, reader]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    let grant = w.mesh.grant(voter, w.project, guest, "note")?;
    let copy = w.mesh.clone_machine(voter)?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &relaxed("note", "title", b"g")?)?;
    let Content::Statement(removal) = removal_of(&grant, &[])? else {
        return Err("a removal is a statement".into());
    };
    let removal = w.mesh.node_mut(voter)?.state(w.project, *removal)?;
    let twin = w.mesh.write(copy, w.project, "own", "title", b"anything")?;
    assert_eq!(removal.header().number(), twin.header().number());
    for entry in [&grant, &write, &removal] {
        w.mesh.deliver(reader, entry)?;
    }
    let before = stands(&w, reader, &write)?;
    assert_eq!(before.verdict, removed(&grant, &removal));
    w.mesh.deliver(reader, &twin)?;
    assert_eq!(stands(&w, reader, &write)?, before);
    // The removal itself shows the fork. It cuts all the same.
    assert!(matches!(
        stands(&w, reader, &removal)?.verdict,
        Verdict::Forked(_)
    ));
    Ok(())
}

/// The fork lies after the removal, at it, before it and after the grant,
/// and at the grant itself. The answer is one in every order of arrival.
#[test]
fn a_fork_anywhere_in_the_voters_chain_brings_back_nothing() -> Outcome {
    let mut s = Withdrawn::new()?;
    for place in 0..4 {
        let twin = s.twin(place)?;
        let [first, grant, between, removal, last] = s.line.clone();
        let line = [grant, between, last];
        let moving = [s.write.clone(), removal, twin];
        for order in every_order(&moving) {
            for at in 0..=order.len() {
                let reader = s.reader()?;
                s.hand(reader, std::slice::from_ref(&first))?;
                let mut all = order.clone();
                for (step, entry) in line.iter().enumerate() {
                    all.insert(at.saturating_add(step), entry.clone());
                }
                // Twice, since a link may arrive before what it names.
                s.hand(reader, &all)?;
                s.hand(reader, &all)?;
                // A fork at the grant sets it aside, and receipts could undo
                // that. So the removal is the reason that is given.
                let write = stands(&s.w, reader, &s.write)?;
                assert_eq!(write, s.cut(), "a fork after place {place}");
            }
        }
    }
    Ok(())
}

/// A majority covers the branch without the removal, or the one with it. The
/// first word of a voter counts, so a voter that turns to the other branch, or
/// back to an older head, changes neither the branch that stands nor the write.
#[test]
fn receipts_on_either_branch_bring_back_nothing() -> Outcome {
    // The fork is at the removal, and then before it.
    for (place, removal_first, covers_first) in [2, 1].into_iter().flat_map(|place| {
        [(false, false), (false, true), (true, false), (true, true)]
            .map(|(removal, covers)| (place, removal, covers))
    }) {
        let mut s = Withdrawn::new()?;
        let twin = s.twin(place)?;
        let (mut branch, mut other_branch) = (twin.clone(), s.removal().clone());
        if removal_first {
            std::mem::swap(&mut branch, &mut other_branch);
        }
        let [one, _, other] = s.voters;
        let mut words = Vec::new();
        // Last, the voters go back to a head below the fork.
        // After that they go on where they were.
        let [below, .., last] = &s.line;
        for named in [&branch, &other_branch, below, last] {
            let mut covers = Vec::new();
            for by in [one, other] {
                let receipt = receipt_of(&s.w, by, s.w.owner, &[named])?;
                covers.push(s.w.mesh.forge_content(by, s.w.project, &receipt)?);
            }
            words.push(covers);
        }
        let mut all = s.line.to_vec();
        all.extend([s.write.clone(), twin]);
        let reader = s.reader()?;
        if covers_first {
            for covers in &words {
                s.hand(reader, covers)?;
            }
        }
        s.hand(reader, &all)?;
        for covers in &words {
            s.hand(reader, covers)?;
            assert_eq!(stands(&s.w, reader, &s.write)?, s.cut());
            assert_eq!(
                stands(&s.w, reader, &branch)?.verdict,
                Verdict::Accepted,
                "the branch covered first stands"
            );
            assert_ne!(
                stands(&s.w, reader, &other_branch)?.verdict,
                Verdict::Accepted
            );
        }
        let [.., last] = s.line.clone();
        assert_eq!(
            stands(&s.w, reader, &last)?.verdict == Verdict::Accepted,
            removal_first,
            "the last entry follows the removal"
        );
    }
    Ok(())
}

/// An entry past a fork stands by the word of the voters, though it rests on
/// no statement. A voter's entry that the node cannot read leaves it
/// unsettled, from its arrival on and not only once it is linked.
#[test]
fn a_header_that_waits_leaves_an_entry_past_a_fork_unsettled() -> Outcome {
    let mut s = Withdrawn::new()?;
    let twin = s.twin(2)?;
    let [one, _, other] = s.voters;
    let [.., last] = s.line.clone();
    let mut all = s.line.to_vec();
    all.push(twin);
    for by in [one, other] {
        let receipt = receipt_of(&s.w, by, s.w.owner, &[&last])?;
        all.push(s.w.mesh.forge_content(by, s.w.project, &receipt)?);
    }
    let nothing = receipt_of(&s.w, one, s.w.owner, &[])?;
    let missing = s.w.mesh.forge_content(one, s.w.project, &nothing)?;
    let unread = s.w.mesh.forge_content(one, s.w.project, &nothing)?;
    let reader = s.reader()?;
    s.hand(reader, &all)?;
    let settled = stands(&s.w, reader, &last)?;
    assert!(settled.is_settled(), "{settled:?}");

    s.w.mesh.deliver_header(reader, &unread)?;
    let beside = stands(&s.w, reader, &last)?;
    assert_eq!(beside.verdict, Verdict::Accepted);
    assert_eq!(beside.lacks, Some(missing.header().id()));
    s.hand(reader, &[missing])?;
    let linked = stands(&s.w, reader, &last)?;
    assert_eq!(linked.verdict, Verdict::Accepted);
    assert_eq!(linked.lacks, Some(unread.header().id()));
    s.hand(reader, &[unread])?;
    assert_eq!(stands(&s.w, reader, &last)?, settled);
    Ok(())
}

/// A voter that lost its last entries goes on without knowing that it
/// removed the grant.
#[test]
fn a_voter_restored_from_a_backup_brings_back_nothing() -> Outcome {
    let (mut w, [_, voter, reader]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    let grant = w.mesh.grant(voter, w.project, guest, "note")?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &relaxed("note", "title", b"g")?)?;
    w.mesh.deliver(voter, &write)?;
    let backup = w.mesh.snapshot(voter)?;
    let Content::Statement(removal) = removal_of(&grant, &[])? else {
        return Err("a removal is a statement".into());
    };
    let removal = w.mesh.node_mut(voter)?.state(w.project, *removal)?;
    w.mesh.roll_back(voter, backup)?;
    let later = [
        w.mesh.write(voter, w.project, "own", "title", b"1")?,
        w.mesh.write(voter, w.project, "own", "title", b"2")?,
    ];
    for entry in [&grant, &write, &removal].into_iter().chain(&later) {
        w.mesh.deliver(reader, entry)?;
    }
    // The voter learns its own removal from another node.
    w.mesh.deliver(voter, &removal)?;
    for node in [reader, voter] {
        assert_eq!(stands(&w, node, &write)?.verdict, removed(&grant, &removal));
    }
    Ok(())
}

/// Whoever holds a branch as headers alone says what it lacks, and never
/// that a write is settled that a full holder sees cut.
#[test]
fn a_header_of_a_forked_removal_leaves_the_write_unsettled() -> Outcome {
    let mut s = Withdrawn::new()?;
    let twin = s.twin(2)?;
    let line = s.line.to_vec();
    let (removal, grant) = (s.removal().clone(), s.grant().clone());
    let reader = s.reader()?;
    for entry in line.iter().filter(|entry| **entry != removal) {
        s.w.mesh.deliver_header(reader, entry)?;
    }
    s.hand(reader, &[line.first().ok_or("a line")?.clone(), grant])?;
    s.w.mesh.deliver_header(reader, &removal)?;
    s.w.mesh.deliver_header(reader, &twin)?;
    let write = s.write.clone();
    s.hand(reader, std::slice::from_ref(&write))?;
    let beside = stands(&s.w, reader, &write)?;
    assert_eq!(beside.verdict, Verdict::Accepted);
    assert!(!beside.is_settled());
    // A header may still be a receipt that shows the write was finished.
    s.hand(reader, std::slice::from_ref(&removal))?;
    let beside = stands(&s.w, reader, &write)?;
    assert_eq!(beside.verdict, s.cut().verdict);
    assert!(beside.lacks.is_some());
    s.hand(reader, &line)?;
    s.hand(reader, &[twin])?;
    assert_eq!(stands(&s.w, reader, &write)?, s.cut());
    Ok(())
}

/// What the thief of a voter's key can do is take away. A removal on a branch
/// that nobody covers cuts, and another voter's new grant works.
#[test]
fn a_removal_on_a_branch_nobody_covers_cuts_until_a_new_grant() -> Outcome {
    let mut s = Withdrawn::new()?;
    let [one, voter, other] = s.voters;
    let project = s.w.project;
    let [first, grant, between, ..] = s.line.clone();
    // The voter never removed anything. The thief does, on a branch that
    // starts before the voter's last entry.
    let covered = s.twin(1)?;
    let stolen = after(&s.w, voter, &between, &removal_of(&grant, &[])?)?;
    let write = s.write.clone();
    let mut covers = Vec::new();
    for by in [one, other] {
        s.hand(by, &[first.clone(), grant.clone(), covered.clone()])?;
        covers.push(s.w.mesh.receipt(by, project)?);
    }
    let reader = s.reader()?;
    s.hand(
        reader,
        &[first, grant.clone(), covered.clone(), write.clone()],
    )?;
    s.hand(reader, &covers)?;
    assert_eq!(stands(&s.w, reader, &write)?.verdict, Verdict::Accepted);
    s.hand(reader, &[between, stolen.clone()])?;
    assert_eq!(stands(&s.w, reader, &covered)?.verdict, Verdict::Accepted);
    assert_eq!(stands(&s.w, reader, &stolen)?.verdict, Verdict::Held);
    let cut = removed(&grant, &stolen);
    assert_eq!(stands(&s.w, reader, &write)?.verdict, cut);
    let renewed = s.w.mesh.grant(one, project, s.guest, "note")?;
    let again = relaxed("note", "title", b"again")?;
    let again = s.w.mesh.write_under(s.guest, &renewed, project, &again)?;
    s.hand(reader, &[renewed, again.clone()])?;
    assert_eq!(stands(&s.w, reader, &again)?.verdict, Verdict::Accepted);
    assert_eq!(stands(&s.w, reader, &write)?.verdict, cut);
    Ok(())
}

/// Nothing removes a removal, on its own branch or on another.
#[test]
fn a_removal_of_a_removal_says_nothing() -> Outcome {
    let mut s = Withdrawn::new()?;
    let [one, voter, _] = s.voters;
    let [first, grant, between, removal, _] = s.line.clone();
    let undo = removal_of(&removal, &[])?;
    let on_its_branch = after(&s.w, voter, &removal, &undo)?;
    let on_another = after(&s.w, voter, &between, &undo)?;
    let by_another = s.w.mesh.forge_content(one, s.w.project, &undo)?;
    let reader = s.reader()?;
    let write = s.write.clone();
    s.hand(reader, &[first, grant, between, removal, write.clone()])?;
    for entry in [on_its_branch, on_another, by_another] {
        s.hand(reader, std::slice::from_ref(&entry))?;
        assert_eq!(
            stands(&s.w, reader, &entry)?.verdict,
            Verdict::Refused(Refusal::NotAStatement)
        );
        assert_eq!(stands(&s.w, reader, &write)?, s.cut());
    }
    Ok(())
}

/// A removal leaves the entries it names, and a fork does not widen that. Two
/// removals on two branches leave what both leave.
#[test]
fn a_fork_leaves_the_last_entry_of_each_removal() -> Outcome {
    let mut s = Withdrawn::new()?;
    let [_, voter, _] = s.voters;
    let [first, grant, between, ..] = s.line.clone();
    let project = s.w.project;
    let mut writes = vec![s.write.clone()];
    for value in [b"2", b"3"] {
        let draft = relaxed("note", "title", value)?;
        writes.push(s.w.mesh.write_under(s.guest, &grant, project, &draft)?);
    }
    let [one, two, three] = writes.as_slice() else {
        return Err("three writes".into());
    };
    let longer = after(&s.w, voter, &between, &removal_of(&grant, &[two])?)?;
    let shorter = after(&s.w, voter, &between, &removal_of(&grant, &[one])?)?;
    for removals in [[&longer, &shorter], [&shorter, &longer]] {
        let reader = s.reader()?;
        s.hand(reader, &[first.clone(), grant.clone(), between.clone()])?;
        s.hand(reader, &writes)?;
        let [here, there] = removals;
        s.w.mesh.deliver(reader, here)?;
        assert_eq!(stands(&s.w, reader, one)?.verdict, Verdict::Accepted);
        assert_eq!(stands(&s.w, reader, three)?.verdict, removed(&grant, here));
        s.w.mesh.deliver(reader, there)?;
        assert_eq!(stands(&s.w, reader, one)?.verdict, Verdict::Accepted);
        assert_eq!(
            stands(&s.w, reader, two)?.verdict,
            removed(&grant, &shorter)
        );
        assert!(matches!(
            stands(&s.w, reader, three)?.verdict,
            Verdict::NotInForce(Lapse::Removed { .. })
        ));
    }
    Ok(())
}

/// A borrower with three voters, a lender with two nodes, and a write of the
/// lent node.
struct Loan {
    w: World,
    lender: Who,
    lent: Who,
    voters: [Who; 3],
    borrower: PrincipalId,
    lending: Entry,
    accepted: Entry,
    write: Entry,
    reader: Who,
}

impl Loan {
    fn new() -> Outcome<Self> {
        Self::until(None)
    }

    fn until(end: Option<WallTime>) -> Outcome<Self> {
        let (mut w, [lender, lent]) = World::pair()?;
        let voters = [
            w.mesh.start("voter-1")?,
            w.mesh.start("voter-2")?,
            w.mesh.start("voter-3")?,
        ];
        let [first, ..] = voters;
        let (borrower, founding) = w
            .mesh
            .found_principal(first, &voters.map(|voter| (voter, EVERY_ROLE)))?;
        let root = Root::Principal(borrower);
        let lending = Statement::Lending(Lending {
            lender: w.owner,
            node: w.mesh.node(lent)?.id(),
            borrower,
            not_before: None,
            not_after: end,
        });
        let lending = w
            .mesh
            .forge_content(lender, root, &Content::Statement(Box::new(lending)))?;
        let accepted = accepts(&lending);
        let accepted = w.mesh.forge_content(first, root, &accepted)?;
        let reader = w.mesh.start("reader")?;
        w.join(reader)?;
        w.mesh.deliver(reader, &founding)?;
        let mut change = w
            .mesh
            .change(lent, borrower, relaxed("note", "title", b"1")?)?;
        change.by = ActsBy::Statement(lending.header().id());
        let write = w
            .mesh
            .forge_content(lent, root, &Content::Change(Box::new(change)))?;
        for entry in [&lending, &accepted, &write] {
            w.mesh.deliver(reader, entry)?;
        }
        Ok(Self {
            w,
            lender,
            lent,
            voters,
            borrower,
            lending,
            accepted,
            write,
            reader,
        })
    }

    fn sign(&self, by: Who, content: &Content) -> Outcome<Entry> {
        self.w
            .mesh
            .forge_content(by, Root::Principal(self.borrower), content)
    }

    /// The first entry of `by`'s chain, beside the one it signed already.
    fn first(&self, by: Who, content: &Content) -> Outcome<Entry> {
        let place = Place::First {
            key: self.w.mesh.key(by)?.public(),
            opens: Opens::Under(Root::Principal(self.borrower)),
        };
        self.w.mesh.forge_at(by, place, content)
    }

    fn verdict_after(&mut self, entries: &[&Entry]) -> Outcome<Verdict> {
        for entry in entries {
            self.w.mesh.deliver(self.reader, entry)?;
        }
        Ok(stands(&self.w, self.reader, &self.write)?.verdict)
    }
}

fn accepts(lending: &Entry) -> Content {
    Content::Statement(Box::new(Statement::LendingAccepted(LendingAccepted {
        lending: lending.header().id(),
    })))
}

/// The lender takes its node back, and forks its chain there.
#[test]
fn a_lenders_fork_brings_back_no_lent_node() -> Outcome {
    for names in [false, true] {
        let mut l = Loan::new()?;
        let draft = relaxed("note", "title", b"2")?;
        let mut change = l.w.mesh.change(l.lent, l.borrower, draft)?;
        change.by = ActsBy::Statement(l.lending.header().id());
        let later = l.sign(l.lent, &Content::Change(Box::new(change)))?;
        let last: &[&Entry] = if names { &[&l.write] } else { &[] };
        let removal = after(&l.w, l.lender, &l.lending, &removal_of(&l.lending, last)?)?;
        let twin = after(&l.w, l.lender, &l.lending, &accepts(&l.lending))?;
        let lending = l.lending.clone();
        for entries in [vec![&later], vec![&removal], vec![&twin]] {
            l.verdict_after(&entries)?;
        }
        assert!(matches!(
            stands(&l.w, l.reader, &removal)?.verdict,
            Verdict::Forked(_)
        ));
        assert_eq!(
            stands(&l.w, l.reader, &later)?.verdict,
            removed(&lending, &removal)
        );
        assert_eq!(
            l.verdict_after(&[])?,
            if names {
                Verdict::Accepted
            } else {
                removed(&lending, &removal)
            }
        );
    }
    Ok(())
}

/// The borrower takes its acceptance back. No fork, no acceptance by another
/// voter, whenever it was signed, and no acceptance on another branch lets
/// the lent node act again. A new lending does.
#[test]
fn a_removed_acceptance_is_not_given_again() -> Outcome {
    let mut l = Loan::new()?;
    let [first, second, third] = l.voters;
    let founding_line = l.accepted.clone();
    let cuts = removal_of(&l.accepted, &[])?;
    let removal = after(&l.w, first, &founding_line, &cuts)?;
    let cut = removed(&l.accepted, &removal);
    assert_eq!(l.verdict_after(&[&removal])?, cut);
    let twin = after(&l.w, first, &founding_line, &accepts(&l.lending))?;
    assert_eq!(l.verdict_after(&[&twin])?, cut);
    let mut covers = Vec::new();
    for by in [second, third] {
        covers.push(l.sign(by, &receipt_of(&l.w, by, l.borrower, &[&twin])?)?);
    }
    assert_eq!(l.verdict_after(&covers.iter().collect::<Vec<_>>())?, cut);
    // A voter that had not seen the removal accepts the same lending.
    let late = l.first(second, &accepts(&l.lending))?;
    let other = l.sign(third, &accepts(&l.lending))?;
    assert_eq!(l.verdict_after(&[&late, &other])?, cut);

    let renewed = Statement::Lending(Lending {
        lender: l.w.owner,
        node: l.w.mesh.node(l.lent)?.id(),
        borrower: l.borrower,
        not_before: None,
        not_after: None,
    });
    let renewed = l.sign(l.lender, &Content::Statement(Box::new(renewed)))?;
    let accepted = l.sign(third, &accepts(&renewed))?;
    let draft = relaxed("note", "title", b"2")?;
    let mut change = l.w.mesh.change(l.lent, l.borrower, draft)?;
    change.by = ActsBy::Statement(renewed.header().id());
    let again = l.sign(l.lent, &Content::Change(Box::new(change)))?;
    assert_eq!(l.verdict_after(&[&renewed, &accepted, &again])?, cut);
    assert_eq!(stands(&l.w, l.reader, &again)?.verdict, Verdict::Accepted);
    Ok(())
}

/// A signer named the lender's removal, and a copy of its disk covers the
/// write on a branch that never did. The copy is a voter that has not heard, so
/// the work is finished, whoever covers that branch. A removal that names the
/// last entry leaves no such window.
#[test]
fn a_voter_that_has_not_heard_finishes_work_beside_its_fork() -> Outcome {
    for (names, covered) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut l = Loan::new()?;
        let [first, second, third] = l.voters;
        let start = l.accepted.clone();
        let early = l.write.clone();
        let mut change =
            l.w.mesh
                .change(l.lent, l.borrower, relaxed("note", "title", b"2")?)?;
        change.by = ActsBy::Statement(l.lending.header().id());
        let late = l.sign(l.lent, &Content::Change(Box::new(change)))?;
        let last: &[&Entry] = if names { &[&early] } else { &[] };
        let removal = after(&l.w, l.lender, &l.lending, &removal_of(&l.lending, last)?)?;
        let knows = knowing(&receipt_of(&l.w, first, l.borrower, &[])?, &[&removal])?;
        let knows = after(&l.w, first, &start, &knows)?;
        let unaware = receipt_of(&l.w, first, l.borrower, &[&late])?;
        let unaware = after(&l.w, first, &start, &unaware)?;
        let mut all = vec![late.clone(), removal.clone(), knows, unaware.clone()];
        if covered {
            for by in [second, third] {
                all.push(l.sign(by, &receipt_of(&l.w, by, l.borrower, &[&unaware])?)?);
            }
        }
        l.verdict_after(&all.iter().collect::<Vec<_>>())?;
        let expected = if names {
            removed(&l.lending, &removal)
        } else {
            Verdict::Accepted
        };
        assert_eq!(stands(&l.w, l.reader, &late)?.verdict, expected);
        assert_eq!(l.verdict_after(&[])?, Verdict::Accepted);
        assert_eq!(
            stands(&l.w, l.reader, &unaware)?.verdict == Verdict::Accepted,
            covered
        );
    }
    Ok(())
}

/// The clock ended the lending, and the borrower took its acceptance back. A
/// receipt could still date the write. So the removal is what is said.
#[test]
fn an_expired_lending_shows_that_its_acceptance_was_removed() -> Outcome {
    let mut l = Loan::until(Some(WallTime(1_000)))?;
    l.w.mesh.set_now(1_001);
    l.w.mesh.node_mut(l.reader)?.expire()?;
    assert!(matches!(
        l.verdict_after(&[])?,
        Verdict::NotInForce(Lapse::Expired { .. })
    ));
    let [first, ..] = l.voters;
    let removal = after(&l.w, first, &l.accepted, &removal_of(&l.accepted, &[])?)?;
    let cut = removed(&l.accepted, &removal);
    assert_eq!(l.verdict_after(&[&removal])?, cut);
    Ok(())
}
