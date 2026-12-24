//! What a signer had seen, what a removed acceptance ends, and what a node
//! says when it holds an entry as a header alone.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    ActsBy, ChainHead, Content, Entry, EntryId, Grant, Holder, Lending, LendingAccepted, Link,
    ListVersion, Opens, Place, PrincipalId, Receipt, Removal, Removed, Roles, Root, Scope,
    Signer as _, Signs, Statement, WallTime,
};
use myko_journal::{Journal as _, Shelf};
use myko_node::{Awaiting, Lapse, Missing, Refusal, Standing, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, relaxed};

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
        let receipt = Receipt::new(
            self.borrower,
            ListVersion::FIRST,
            self.w.mesh.node(by)?.id(),
            heads,
            WallTime(time),
        )
        .ok_or("a receipt names each chain once")?;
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

/// A signer that once named a removal has seen it. A later receipt that
/// leaves it out finishes no work, and the receipts it signed before do.
#[test]
fn a_signer_that_named_a_removal_has_seen_it_in_every_later_receipt() -> Outcome {
    let mut l = Loan::new(None)?;
    let before = l.write(b"before")?;
    let first = l.receipt(l.signer, vec![head_of(&before)?], 1)?;
    let removal = l.remove(l.lender, &l.lending, &[])?;
    let honest = l.receipt(l.signer, vec![head_of(&removal)?], 2)?;
    let after = l.write(b"after")?;
    let forgetful = l.receipt(l.signer, vec![head_of(&after)?], 3)?;
    let common = [
        l.lending.clone(),
        l.accepted.clone(),
        before.clone(),
        after.clone(),
        removal.clone(),
        first,
    ];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    // The receipt that named the removal is held as a header at first, so
    // the later one seems to come from a signer that had not seen it.
    l.w.mesh.deliver_header(l.reader, &honest)?;
    l.hand(&[&forgetful])?;
    let beside = l.stands(&after)?;
    assert_eq!(beside.verdict, Verdict::Accepted);
    assert_eq!(beside.lacks, Some(honest.header().id()));
    assert!(beside.provisional);
    l.hand(&[&honest])?;
    assert_eq!(
        l.stands(&after)?,
        standing(removed(&l.lending, &removal), false, None)
    );
    assert_eq!(l.stands(&before)?, FINAL);
    // Another signer had not seen it.
    let other = l.receipt(l.voters[1], vec![head_of(&after)?], 4)?;
    l.hand(&[&other])?;
    assert_eq!(l.stands(&after)?, FINAL);
    Ok(())
}

/// A receipt that names a head this node does not hold may have been signed
/// after the removal. It finishes work only once the head shows otherwise.
#[test]
fn a_receipt_that_names_a_head_not_held_may_have_seen_the_removal() -> Outcome {
    let mut l = Loan::new(None)?;
    let write = l.write(b"1")?;
    let removal = l.remove(l.lender, &l.lending, &[])?;
    let next = l.remove(l.lender, &l.lending, &[&write])?;
    let ahead = l.receipt(l.signer, vec![head_of(&write)?, head_of(&next)?], 1)?;
    let cut = standing(removed(&l.lending, &removal), false, None);
    let common = [l.lending.clone(), l.accepted.clone(), write.clone(), ahead];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    l.hand(&[&removal])?;
    assert_eq!(l.stands(&write)?, cut);
    l.hand(&[&next])?;
    assert_eq!(l.stands(&write)?, cut);
    // The head names an entry of another chain, so it reaches no removal.
    let mut elsewhere = head_of(&next)?;
    let data = l.data(l.voters[1])?;
    elsewhere.entry = data.header().id();
    let unaware = l.receipt(l.signer, vec![], 2)?;
    let named = l.receipt(l.voters[0], vec![head_of(&write)?, elsewhere], 3)?;
    l.hand(&[&unaware, &named])?;
    assert_eq!(l.stands(&write)?, cut);
    l.hand(&[&data])?;
    assert_eq!(l.stands(&write)?, FINAL);
    Ok(())
}

/// A signer whose chain forked saw on one branch what it did not see on the
/// other. A majority may cover the branch that did not, and the receipt on it
/// finishes nothing all the same.
#[test]
fn a_signer_with_two_branches_finishes_no_work_a_removal_cut() -> Outcome {
    let mut l = Loan::new(None)?;
    let write = l.write(b"1")?;
    let removal = l.remove(l.lender, &l.lending, &[])?;
    let start = l.receipt(l.signer, vec![], 1)?;
    let branch = |heads: Vec<ChainHead>| -> Outcome<Entry> {
        let receipt = Receipt::new(
            l.borrower,
            ListVersion::FIRST,
            l.w.mesh.node(l.signer)?.id(),
            heads,
            WallTime(2),
        )
        .ok_or("a receipt names each chain once")?;
        let place = Place::Next(Link::after(&head_of(&start)?).ok_or("the chain is full")?);
        l.w.mesh
            .forge_at(l.signer, place, &Content::Receipt(receipt))
    };
    let saw = branch(vec![head_of(&removal)?])?;
    let unaware = branch(vec![head_of(&write)?])?;
    let covers = [
        l.receipt(l.voters[0], vec![head_of(&unaware)?], 3)?,
        l.receipt(l.voters[1], vec![head_of(&unaware)?], 3)?,
    ];
    let common = [
        l.lending.clone(),
        l.accepted.clone(),
        write.clone(),
        removal.clone(),
        start.clone(),
        saw,
        unaware,
    ];
    l.hand(&common.iter().collect::<Vec<_>>())?;
    assert_eq!(l.stands(&write)?.verdict, removed(&l.lending, &removal));
    l.hand(&covers.iter().collect::<Vec<_>>())?;
    assert_eq!(l.stands(&write)?.verdict, removed(&l.lending, &removal));
    Ok(())
}

/// Receipts cover the branch that holds a removal, and later ones cover the
/// other branch. The write stays cut, and no header it lacks could change
/// that.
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
            ListVersion::FIRST,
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
    assert_eq!(stands(&w)?, Some(standing(cut.clone(), false, None)));
    for entry in &turned {
        w.mesh.deliver(reader, entry)?;
    }
    assert!(matches!(
        w.mesh
            .node(reader)?
            .standing_of(&removal.header().id())
            .map(|removal| removal.verdict),
        Some(Verdict::Forked(_))
    ));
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
    let heads = vec![head_of(&write)?, head_of(&removal)?];
    let dated = l.receipt(l.signer, heads.clone(), 1)?;
    l.hand(&[&dated])?;
    assert_eq!(l.stands(&write)?, waits);
    let covered = l.receipt(l.voters[1], heads, 2)?;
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
        list: ListVersion::FIRST.next().ok_or("a second list")?,
    };
    let write = w
        .mesh
        .forge_content(person, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(reader, &write)?,
        Verdict::Unjudged(Missing::ListChange)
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
