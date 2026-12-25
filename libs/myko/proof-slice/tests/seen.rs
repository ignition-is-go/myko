//! What a signer had seen, what a removed acceptance ends, and what a node
//! says when it holds an entry as a header alone.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    ActsBy, ChainHead, Content, DecisionId, Entry, EntryId, Grant, Holder, Lending,
    LendingAccepted, Link, Opens, Place, PrincipalId, Receipt, Removal, Removed, Roles, Root,
    Scope, Signer as _, Signs, Statement, WallTime,
};
use myko_journal::{Journal as _, Shelf};
use myko_node::{Awaiting, Lapse, Missing, Refusal, Standing, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, relaxed, unknown_list};

const RECEIPTS_ONLY: Roles = Roles {
    signs: Signs::Receipts,
    hosts_proof_page: false,
};

/// A lender's voter lends its other node to a borrower with two voters and a
/// node that signs receipts and has no vote. Nothing is signed through a
/// node's own checks, so a test signs what a careless signer would.
struct Loan {
    w: World,
    lender: Who,
    lent: Who,
    voters: [Who; 2],
    signer: Who,
    borrower: PrincipalId,
    lending: Entry,
    accepted: Entry,
    /// A node that takes what a test hands it.
    reader: Who,
}

impl Loan {
    fn new(not_after: Option<u64>) -> Outcome<Self> {
        let (mut w, [lender, lent]) = World::pair()?;
        let voters = [w.mesh.start("voter-1")?, w.mesh.start("voter-2")?];
        let signer = w.mesh.start("signer")?;
        let (borrower, founding) = w.mesh.found_principal(
            voters[0],
            &[
                (voters[0], EVERY_ROLE),
                (voters[1], EVERY_ROLE),
                (signer, RECEIPTS_ONLY),
            ],
        )?;
        let lending = Lending {
            lender: w.owner,
            node: w.mesh.node(lent)?.id(),
            borrower,
            not_before: None,
            not_after: not_after.map(WallTime),
        };
        let root = Root::Principal(borrower);
        let lending = w.mesh.forge_content(
            lender,
            root,
            &Content::Statement(Box::new(Statement::Lending(lending))),
        )?;
        let accepted = accept(&w, voters[0], root, &lending)?;
        let reader = w.mesh.start("reader")?;
        w.join(reader)?;
        w.mesh.deliver(reader, &founding)?;
        Ok(Self {
            w,
            lender,
            lent,
            voters,
            signer,
            borrower,
            lending,
            accepted,
            reader,
        })
    }

    const fn root(&self) -> Root {
        Root::Principal(self.borrower)
    }

    fn accept(&self, by: Who) -> Outcome<Entry> {
        accept(&self.w, by, self.root(), &self.lending)
    }

    fn write(&self, value: &[u8]) -> Outcome<Entry> {
        let draft = relaxed("note", "title", value)?;
        let mut change = self.w.mesh.change(self.lent, self.borrower, draft)?;
        change.by = ActsBy::Statement(self.lending.header().id());
        self.w
            .mesh
            .forge_content(self.lent, self.root(), &Content::Change(Box::new(change)))
    }

    /// A borrower's own write, which says nothing of the lending.
    fn data(&self, by: Who) -> Outcome<Entry> {
        self.w.mesh.forge(
            by,
            self.borrower,
            self.root(),
            relaxed("other", "title", b"data")?,
        )
    }

    fn remove(&self, by: Who, of: &Entry, last: &[&Entry]) -> Outcome<Entry> {
        let last = last
            .iter()
            .map(|entry| head_of(entry))
            .collect::<Outcome<Vec<_>>>()?;
        let removal = Removal::new(Removed::Statement(of.header().id()), last)
            .ok_or("a removal names each chain once")?;
        self.w.mesh.forge_content(
            by,
            self.root(),
            &Content::Statement(Box::new(Statement::Removal(removal))),
        )
    }

    fn receipt(&self, by: Who, heads: Vec<ChainHead>, time: u64) -> Outcome<Entry> {
        self.receipt_knowing(by, heads, &[], time)
    }

    /// A receipt whose signer says that it holds `removals`.
    fn receipt_knowing(
        &self,
        by: Who,
        heads: Vec<ChainHead>,
        removals: &[&Entry],
        time: u64,
    ) -> Outcome<Entry> {
        let receipt = Receipt::new(
            self.borrower,
            DecisionId::founding(&self.borrower),
            self.w.mesh.node(by)?.id(),
            heads,
            WallTime(time),
        )
        .ok_or("a receipt names each chain once")?
        .naming(removals.iter().map(|entry| entry.header().id()).collect());
        self.w
            .mesh
            .forge_content(by, self.root(), &Content::Receipt(receipt))
    }

    fn hand(&mut self, entries: &[&Entry]) -> Outcome {
        for entry in entries {
            self.w.mesh.deliver(self.reader, entry)?;
        }
        Ok(())
    }

    fn stands(&self, entry: &Entry) -> Outcome<Standing> {
        Ok(self
            .w
            .mesh
            .node(self.reader)?
            .standing_of(&entry.header().id())
            .ok_or("the reader does not keep it")?)
    }
}

fn accept(w: &World, by: Who, root: Root, lending: &Entry) -> Outcome<Entry> {
    let accepted = LendingAccepted {
        lending: lending.header().id(),
    };
    w.mesh.forge_content(
        by,
        root,
        &Content::Statement(Box::new(Statement::LendingAccepted(accepted))),
    )
}

const fn removed(statement: &Entry, removal: &Entry) -> Verdict {
    Verdict::NotInForce(Lapse::Removed {
        statement: statement.header().id(),
        removal: removal.header().id(),
    })
}

const fn standing(verdict: Verdict, provisional: bool, lacks: Option<EntryId>) -> Standing {
    Standing {
        in_chain: true,
        verdict,
        provisional,
        lacks,
    }
}

const FINAL: Standing = standing(Verdict::Accepted, false, None);

/// A signer that once named a removal knows of it. A later receipt that
/// leaves it out finishes no work, and the receipts it signed before do.
#[test]
fn a_signer_that_named_a_removal_knows_of_it_in_every_later_receipt() -> Outcome {
    for removal_last in [false, true] {
        named_removal(removal_last)?;
    }
    Ok(())
}

fn named_removal(removal_last: bool) -> Outcome {
    let mut l = Loan::new(None)?;
    let [granter, signer] = l.voters;
    let before = l.write(b"before")?;
    let first = l.receipt(signer, vec![head_of(&before)?], 1)?;
    let removal = l.remove(l.lender, &l.lending, &[])?;
    let honest = l.receipt_knowing(signer, vec![], &[&removal], 2)?;
    let after = l.write(b"after")?;
    let forgetful = l.receipt(signer, vec![head_of(&after)?], 3)?;
    let common = [
        l.lending.clone(),
        l.accepted.clone(),
        before.clone(),
        after.clone(),
        first,
    ];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    if !removal_last {
        l.hand(&[&removal])?;
    }
    // The receipt that named the removal is held as a header at first, so
    // the later one seems to come from a signer that knew of none.
    l.w.mesh.deliver_header(l.reader, &honest)?;
    l.hand(&[&forgetful, &removal])?;
    let beside = l.stands(&after)?;
    assert_eq!(beside.verdict, Verdict::Accepted);
    assert_eq!(beside.lacks, Some(honest.header().id()));
    assert!(!beside.is_settled());
    l.hand(&[&honest])?;
    assert_eq!(
        l.stands(&after)?,
        standing(removed(&l.lending, &removal), false, None)
    );
    assert_eq!(l.stands(&before)?, FINAL);
    // Another voter had not heard of it.
    let other = l.receipt(granter, vec![head_of(&after)?], 4)?;
    l.hand(&[&other])?;
    assert_eq!(l.stands(&after)?, FINAL);
    Ok(())
}

/// What a signer knew is read from the removals it names and from nothing
/// else. Its receipt names a head that links back to the removal, and says
/// nothing of the removal. So the work counts as finished.
#[test]
fn a_head_that_a_receipt_names_tells_nothing_of_a_removal() -> Outcome {
    let mut l = Loan::new(None)?;
    let write = l.write(b"1")?;
    let removal = l.remove(l.lender, &l.lending, &[])?;
    let next = l.data(l.lender)?;
    let heads = vec![head_of(&write)?, head_of(&next)?];
    let covers = l.receipt(l.voters[1], heads, 1)?;
    let common = [
        l.lending.clone(),
        l.accepted.clone(),
        write.clone(),
        removal,
        next,
        covers,
    ];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    assert_eq!(l.stands(&write)?, FINAL);
    Ok(())
}

/// Only a voter of the borrower finishes work. A signer with no vote does not,
/// whatever it knows.
#[test]
fn a_signer_with_no_vote_finishes_no_work() -> Outcome {
    let mut l = Loan::new(None)?;
    let write = l.write(b"1")?;
    let removal = l.remove(l.lender, &l.lending, &[])?;
    let signed = l.receipt(l.signer, vec![head_of(&write)?], 1)?;
    let common = [
        l.lending.clone(),
        l.accepted.clone(),
        write.clone(),
        removal.clone(),
        signed,
    ];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    assert_eq!(l.stands(&write)?.verdict, removed(&l.lending, &removal));
    let voted = l.receipt(l.voters[1], vec![head_of(&write)?], 2)?;
    l.hand(&[&voted])?;
    assert_eq!(l.stands(&write)?, FINAL);
    Ok(())
}

/// Receipts cover the branch that holds a removal, and later ones name the
/// other branch. The first word of each signer counts, so the branch keeps its
/// cover. The write stays cut, and names a header that may say it was
/// finished.
#[test]
fn a_write_cut_past_a_fork_stays_cut_when_the_receipts_turn() -> Outcome {
    let (mut w, [granter, one, other, reader]) = World::of(["a", "b", "c", "d"])?;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let draft = relaxed("note", "title", b"1")?;
    let write = w.mesh.write_under(guest, &grant, w.project, &draft)?;
    let after = || -> Outcome<Place> {
        Ok(Place::Next(
            Link::after(&head_of(&grant)?).ok_or("the chain is full")?,
        ))
    };
    let removal = Removal::new(Removed::Statement(grant.header().id()), Vec::new())
        .ok_or("a removal names each chain once")?;
    let removal = Content::Statement(Box::new(Statement::Removal(removal)));
    let removal = w.mesh.forge_at(granter, after()?, &removal)?;
    let twin = Content::Change(Box::new(w.mesh.change(granter, w.owner, draft)?));
    let twin = w.mesh.forge_at(granter, after()?, &twin)?;
    let covers = |w: &World, by: Who, branch: &Entry| -> Outcome<Entry> {
        let receipt = Receipt::new(
            w.owner,
            DecisionId::founding(&w.owner),
            w.mesh.node(by)?.id(),
            vec![head_of(branch)?],
            WallTime(1),
        )
        .ok_or("a receipt names each chain once")?;
        w.mesh
            .forge_content(by, w.project, &Content::Receipt(receipt))
    };
    let mut all = vec![grant.clone(), write.clone(), removal.clone(), twin.clone()];
    for by in [one, other, reader] {
        all.push(covers(&w, by, &removal)?);
    }
    for entry in &all {
        w.mesh.deliver(reader, entry)?;
    }
    let stands = |w: &World| -> Outcome<Option<Standing>> {
        Ok(w.mesh.node(reader)?.standing_of(&write.header().id()))
    };
    let cut = removed(&grant, &removal);
    assert_eq!(stands(&w)?, Some(standing(cut.clone(), false, None)));
    let turned = [covers(&w, one, &twin)?, covers(&w, other, &twin)?];
    for entry in &turned {
        w.mesh.deliver_header(reader, entry)?;
    }
    let beside = stands(&w)?.ok_or("the reader keeps it")?;
    assert_eq!(beside.verdict, cut);
    assert!(
        turned
            .iter()
            .any(|entry| beside.lacks == Some(entry.header().id()))
    );
    for entry in &turned {
        w.mesh.deliver(reader, entry)?;
    }
    assert_eq!(
        w.mesh
            .node(reader)?
            .standing_of(&removal.header().id())
            .map(|removal| removal.verdict),
        Some(Verdict::Accepted)
    );
    assert_eq!(stands(&w)?, Some(standing(cut, false, None)));
    Ok(())
}

/// The removal of one of two acceptances ends the lending past the entry it
/// names, in either order. Nothing tells an acceptance that was there all
/// along from one that is signed to bring the lending back.
#[test]
fn the_removal_of_one_of_two_acceptances_ends_the_lending() -> Outcome {
    let mut l = Loan::new(None)?;
    let write = l.write(b"1")?;
    let later = l.write(b"2")?;
    let duplicate = l.accept(l.voters[1])?;
    let removal = l.remove(l.voters[0], &l.accepted, &[&write])?;
    let common = [
        l.lending.clone(),
        l.accepted.clone(),
        write.clone(),
        later.clone(),
        removal.clone(),
    ];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    for entries in [&[][..], &[&duplicate]] {
        l.hand(entries)?;
        assert_eq!(l.stands(&write)?, FINAL);
        assert_eq!(
            l.stands(&later)?,
            standing(removed(&l.accepted, &removal), false, None)
        );
    }
    Ok(())
}

/// An acceptance whose signer had seen the removal of another accepts again,
/// and brings back nothing. That holds for another voter's too.
#[test]
fn an_acceptance_by_a_voter_that_saw_the_removal_brings_back_nothing() -> Outcome {
    let mut l = Loan::new(None)?;
    let write = l.write(b"1")?;
    let removal = l.remove(l.voters[0], &l.accepted, &[&write])?;
    let after = l.write(b"2")?;
    let saw = l.receipt(l.voters[1], vec![head_of(&removal)?], 1)?;
    let again = l.accept(l.voters[1])?;
    let common = [
        l.lending.clone(),
        l.accepted.clone(),
        write.clone(),
        after.clone(),
        removal.clone(),
        saw,
        again,
    ];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    assert_eq!(l.stands(&write)?, FINAL);
    assert_eq!(
        l.stands(&after)?,
        standing(removed(&l.accepted, &removal), false, None)
    );
    Ok(())
}

/// A write beside a header that may withdraw it is provisional until a
/// receipt of a voter covers it. It is then not provisional, and still names
/// the entry it lacks, whose content may show that it was withdrawn.
#[test]
fn a_voters_receipt_ends_the_wait_beside_a_header() -> Outcome {
    let mut l = Loan::new(None)?;
    let write = l.write(b"1")?;
    let removal = l.remove(l.lender, &l.lending, &[])?;
    let lacks = Some(removal.header().id());
    let common = [l.lending.clone(), l.accepted.clone(), write.clone()];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    l.w.mesh.deliver_header(l.reader, &removal)?;
    let waits = standing(Verdict::Accepted, true, lacks);
    assert_eq!(l.stands(&write)?, waits);
    // A signer with no vote dates an entry and ends no wait.
    let heads = vec![head_of(&write)?];
    let dated = l.receipt(l.signer, heads.clone(), 1)?;
    l.hand(&[&dated])?;
    assert_eq!(l.stands(&write)?, waits);
    let covered = l.receipt_knowing(l.voters[1], heads, &[&removal], 2)?;
    l.hand(&[&covered])?;
    assert_eq!(l.stands(&write)?, standing(Verdict::Accepted, false, lacks));
    assert!(!l.stands(&write)?.is_settled());
    l.w.mesh.restart(l.reader)?;
    assert_eq!(l.stands(&write)?, standing(Verdict::Accepted, false, lacks));
    // The removal decides, as it does for a node that held it whole.
    l.hand(&[&removal])?;
    assert_eq!(
        l.stands(&write)?,
        standing(removed(&l.lending, &removal), false, None)
    );
    Ok(())
}

/// A removal that waits for an entry cuts nothing yet, and leaves the write
/// unsettled. The write names the entry that is missing, and the arrival of
/// that one ends it.
#[test]
fn a_removal_that_waits_for_an_entry_leaves_the_write_unsettled() -> Outcome {
    // By a voter of the lender or of the borrower, held whole or as a header.
    // Then the removal of an acceptance that is not held, or waits itself.
    for case in 0..6 {
        let mut l = Loan::new(None)?;
        let write = l.write(b"1")?;
        let [first, second] = l.voters;
        let mut held = vec![l.lending.clone(), l.accepted.clone(), write.clone()];
        let (missing, removal) = match case {
            0..4 => {
                let (by, of) = if case < 2 {
                    (l.lender, l.lending.clone())
                } else {
                    (first, l.accepted.clone())
                };
                (l.data(by)?, l.remove(by, &of, &[])?)
            }
            4 => {
                let other = l.accept(second)?;
                let removal = l.remove(first, &other, &[])?;
                (other, removal)
            }
            _ => {
                held.push(l.data(second)?);
                let missing = l.data(second)?;
                let other = l.accept(second)?;
                held.push(other.clone());
                (missing, l.remove(first, &other, &[])?)
            }
        };
        l.hand(&held.iter().collect::<Vec<_>>())?;
        let as_header = matches!(case, 1 | 3);
        if case < 4 {
            assert_eq!(l.stands(&write)?, FINAL, "case {case}");
        }
        if as_header {
            l.w.mesh.deliver_header(l.reader, &removal)?;
        } else {
            l.hand(&[&removal])?;
        }
        let beside = l.stands(&write)?;
        assert_eq!(beside.verdict, Verdict::Accepted, "case {case}");
        assert_eq!(beside.lacks, Some(missing.header().id()), "case {case}");
        l.hand(&[&missing, &removal])?;
        assert!(
            matches!(
                l.stands(&write)?.verdict,
                Verdict::NotInForce(Lapse::Removed { .. })
            ),
            "case {case}"
        );
    }
    Ok(())
}

/// A lent write is not refused while the acceptance it needs may be an entry
/// held as a header.
#[test]
fn a_write_waits_for_an_acceptance_held_as_a_header() -> Outcome {
    let mut l = Loan::new(None)?;
    let write = l.write(b"1")?;
    let lacks = l.accepted.header().id();
    l.hand(&[&l.lending.clone()])?;
    assert_eq!(
        l.w.mesh.deliver(l.reader, &write)?,
        Verdict::Refused(Refusal::NoAcceptance)
    );
    l.w.mesh.deliver_header(l.reader, &l.accepted)?;
    let stands = l.stands(&write)?;
    assert_eq!(stands.verdict, Verdict::Pending(Awaiting::Content(lacks)));
    assert_eq!(stands.lacks, Some(lacks));
    assert_eq!(l.w.mesh.shelf(l.reader, &write)?, Some(Shelf::Quarantined));
    l.hand(&[&l.accepted.clone()])?;
    assert_eq!(l.stands(&write)?, FINAL);
    Ok(())
}

/// A write that ended, or that is past a fork, names the header that may be
/// the receipt it needs.
#[test]
fn a_write_names_the_receipt_it_may_need() -> Outcome {
    let mut l = Loan::new(Some(100))?;
    let write = l.write(b"1")?;
    let dated = l.receipt(l.signer, vec![head_of(&write)?], 50)?;
    l.w.mesh.set_now(500);
    let common = [l.lending.clone(), l.accepted.clone(), write.clone()];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    let expired = Verdict::NotInForce(Lapse::Expired {
        statement: l.lending.header().id(),
    });
    assert_eq!(l.stands(&write)?, standing(expired.clone(), false, None));
    l.w.mesh.deliver_header(l.reader, &dated)?;
    let lacks = Some(dated.header().id());
    assert_eq!(l.stands(&write)?, standing(expired, false, lacks));
    let root = l.root();
    let listed = l.w.mesh.node(l.reader)?.held(&root)?;
    assert!(
        listed
            .iter()
            .any(|(id, standing)| *id == write.header().id() && standing.lacks == lacks)
    );
    l.hand(&[&dated])?;
    assert_eq!(l.stands(&write)?, FINAL);

    // A fork of the lent node's chain, at its first entry.
    let mut l = Loan::new(None)?;
    let write = l.write(b"1")?;
    let draft = relaxed("note", "title", b"twin")?;
    let mut change = l.w.mesh.change(l.lent, l.borrower, draft)?;
    change.by = ActsBy::Statement(l.lending.header().id());
    let place = Place::First {
        key: l.w.mesh.key(l.lent)?.public(),
        opens: Opens::Under(l.root()),
    };
    let twin =
        l.w.mesh
            .forge_at(l.lent, place, &Content::Change(Box::new(change)))?;
    let covers = l
        .voters
        .map(|voter| head_of(&write).and_then(|head| l.receipt(voter, vec![head], 1)));
    let common = [l.lending.clone(), l.accepted.clone(), write.clone(), twin];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    let forked = l.stands(&write)?;
    assert!(matches!(forked.verdict, Verdict::Forked(_)));
    assert_eq!(forked.lacks, None);
    let [one, other] = covers;
    let (one, other) = (one?, other?);
    // Half the voters are no majority.
    l.hand(&[&one])?;
    assert_eq!(l.stands(&write)?, forked);
    l.w.mesh.deliver_header(l.reader, &other)?;
    let lacking = l.stands(&write)?;
    assert_eq!(lacking.verdict, forked.verdict);
    assert_eq!(lacking.lacks, Some(other.header().id()));
    l.hand(&[&other])?;
    assert_eq!(l.stands(&write)?, FINAL);
    Ok(())
}

/// An expired write whose acceptance is past a fork is held for the
/// acceptance. A header that may only date it could not help, so it is not
/// named. One that may cover the acceptance is.
#[test]
fn an_acceptance_past_a_fork_is_the_reason_before_the_time() -> Outcome {
    let mut l = Loan::new(Some(100))?;
    let write = l.write(b"1")?;
    let [first, second] = l.voters;
    let place = l.accepted.header().fields().place;
    let own =
        l.w.mesh
            .change(first, l.borrower, relaxed("other", "title", b"twin")?)?;
    let twin =
        l.w.mesh
            .forge_at(first, place, &Content::Change(Box::new(own)))?;
    let dated = l.receipt(l.signer, vec![head_of(&write)?], 50)?;
    let covers = l.receipt(second, vec![head_of(&l.accepted)?], 50)?;
    l.w.mesh.set_now(500);
    let common = [l.lending.clone(), l.accepted.clone(), twin, write.clone()];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    let set_aside = Verdict::NotInForce(Lapse::SetAside {
        statement: l.lending.header().id(),
    });
    assert_eq!(l.stands(&write)?, standing(set_aside.clone(), false, None));
    l.w.mesh.deliver_header(l.reader, &dated)?;
    assert_eq!(l.stands(&write)?, standing(set_aside.clone(), false, None));
    l.w.mesh.deliver_header(l.reader, &covers)?;
    let lacks = Some(covers.header().id());
    assert_eq!(l.stands(&write)?, standing(set_aside, false, lacks));
    Ok(())
}

/// A write under a grant names the list its writer is on. This build judges
/// the first alone.
#[test]
fn a_write_under_a_grant_names_a_list_this_build_judges() -> Outcome {
    let (mut w, [granter, reader]) = World::pair()?;
    let person = w.mesh.start("person")?;
    w.join(person)?;
    let (id, founding) = w.mesh.found_principal(person, &[(person, EVERY_ROLE)])?;
    let grant = Statement::Grant(Grant {
        holder: Holder::Principal(id),
        access: myko_entry::Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let grant = w.mesh.node_mut(granter)?.state(w.project, grant)?;
    for entry in [&founding, &grant] {
        w.mesh.deliver(reader, entry)?;
    }
    let draft = relaxed("note", "title", b"1")?;
    let mut change = w.mesh.change_as(person, id, &grant, draft)?;
    change.by = ActsBy::Grant {
        grant: grant.header().id(),
        list: unknown_list()?,
    };
    let write = w
        .mesh
        .forge_content(person, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(reader, &write)?,
        Verdict::Pending(Awaiting::List(unknown_list()?))
    );
    Ok(())
}

/// A link into another chain is broken. Such an entry is not kept when the
/// node can tell as it arrives, and is judged again when the entry it names
/// arrives, though that one is not linked itself.
#[test]
fn an_entry_with_a_broken_link_is_not_kept() -> Outcome {
    let (mut w, [writer, liar, one, other]) = World::of(["a", "b", "c", "d"])?;
    let first = w.mesh.write(writer, w.project, "note", "title", b"1")?;
    let theirs = w.mesh.write(writer, w.project, "note", "title", b"2")?;
    let own = w.mesh.write(liar, w.project, "note", "title", b"own")?;
    let crossed = w.mesh.forge_at(
        liar,
        Place::Next(Link::after(&head_of(&theirs)?).ok_or("the chain is full")?),
        &Content::Change(Box::new(w.mesh.change(
            liar,
            w.owner,
            relaxed("note", "title", b"3")?,
        )?)),
    )?;
    // The harness signs it in the chain its place names, so it carries the
    // writer's chain and the liar's signature.
    assert!(matches!(
        w.mesh.deliver(one, &crossed)?,
        Verdict::Refused(_)
    ));
    assert_eq!(
        w.mesh.node(one)?.journal().entry(&crossed.header().id())?,
        None
    );
    let mut head = head_of(&own)?;
    head.number = head_of(&theirs)?.number;
    head.entry = theirs.header().id();
    let crossed = w.mesh.forge_at(
        liar,
        Place::Next(Link::after(&head).ok_or("the chain is full")?),
        &Content::Change(Box::new(w.mesh.change(
            liar,
            w.owner,
            relaxed("note", "title", b"3")?,
        )?)),
    )?;
    let broken = Verdict::Refused(Refusal::BrokenLink);
    for entry in [&own, &first, &theirs] {
        w.mesh.deliver(one, entry)?;
    }
    assert_eq!(w.mesh.deliver(one, &crossed)?, broken);
    let id = crossed.header().id();
    assert_eq!(w.mesh.node(one)?.standing_of(&id), None);
    assert_eq!(w.mesh.node(one)?.journal().entry(&id)?, None);
    // Here it comes first, and the entry it names has none before it.
    w.mesh.deliver(other, &own)?;
    assert!(matches!(
        w.mesh.deliver(other, &crossed)?,
        Verdict::Pending(Awaiting::Predecessor { .. })
    ));
    w.mesh.deliver(other, &theirs)?;
    assert_eq!(
        w.mesh
            .node(other)?
            .standing_of(&id)
            .map(|standing| standing.verdict),
        Some(broken)
    );
    Ok(())
}

/// The list for the owner holds what waits for the owner. What waits for
/// evidence is not on it.
#[test]
fn the_held_list_leaves_quarantine_out() -> Outcome {
    let (mut w, [reader]) = World::of(["a"])?;
    let stranger = w.mesh.start("stranger")?;
    w.join(stranger)?;
    let draft = relaxed("note", "title", b"1")?;
    let entry = w.mesh.forge(stranger, w.owner, w.project, draft)?;
    w.mesh.deliver(reader, &entry)?;
    assert_eq!(
        w.mesh
            .node(reader)?
            .journal()
            .entry(&entry.header().id())?
            .map(|record| record.shelf),
        Some(Shelf::Quarantined)
    );
    assert!(w.mesh.node(reader)?.held(&w.project)?.is_empty());
    Ok(())
}
