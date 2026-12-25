//! A signer states what it knows. Its receipts name each removal it holds, so
//! what it covers from then on is not taken for work that was finished before.
//! The receipts here are signed by nodes, through their own checks.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    ActsBy, Content, Delivery, Entry, EntryId, Lending, LendingAccepted, Link, Opened, Place,
    PrincipalId, Removal, Removed, Root, Statement,
};
use myko_node::{Lapse, Standing, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, relaxed};

const fn removed(statement: &Entry, removal: &Entry) -> Verdict {
    Verdict::NotInForce(Lapse::Removed {
        statement: statement.header().id(),
        removal: removal.header().id(),
    })
}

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

fn stands(w: &World, at: Who, entry: &Entry) -> Outcome<Standing> {
    Ok(w.mesh
        .node(at)?
        .standing_of(&entry.header().id())
        .ok_or("the node does not keep it")?)
}

fn names(receipt: &Entry) -> Outcome<Vec<EntryId>> {
    match receipt.open()? {
        Opened::Content(Content::Receipt(receipt)) => Ok(receipt.removals().to_vec()),
        _ => Err("a receipt".into()),
    }
}

/// Whether `receipt` names `entry` or a later entry of its chain.
fn covers(receipt: &Entry, entry: &Entry) -> Outcome<bool> {
    let of = head_of(entry)?;
    match receipt.open()? {
        Opened::Content(Content::Receipt(receipt)) => Ok(receipt
            .head_in(&of.chain)
            .is_some_and(|head| head.number >= of.number)),
        _ => Err("a receipt".into()),
    }
}

/// A statement that lets a node write under a root, and that a voter may
/// remove: a grant of the owner, or a lending that a borrower accepted.
struct Allowed {
    w: World,
    root: Root,
    /// The principal whose voters sign the receipts.
    owner: PrincipalId,
    /// Signs the statement and its removal.
    remover: Who,
    /// The node that may write.
    writer: Who,
    /// A voter of the root's owner that has signed nothing under it.
    signer: Who,
    /// Everything up to the removal.
    base: Vec<Entry>,
    statement: Entry,
    started: usize,
}

impl Allowed {
    fn both() -> Outcome<[Self; 2]> {
        Ok([Self::by_a_grant()?, Self::by_a_lending()?])
    }

    fn by_a_grant() -> Outcome<Self> {
        let (mut w, [_, remover, signer]) = World::trio()?;
        let writer = w.mesh.start("guest")?;
        w.join(writer)?;
        let grant = w.mesh.grant(remover, w.project, writer, "note")?;
        Ok(Self {
            root: w.project,
            owner: w.owner,
            remover,
            writer,
            signer,
            base: vec![grant.clone()],
            statement: grant,
            started: 0,
            w,
        })
    }

    fn by_a_lending() -> Outcome<Self> {
        let (mut w, [remover, writer]) = World::pair()?;
        let voters = [w.mesh.start("voter-1")?, w.mesh.start("voter-2")?];
        let [first, signer] = voters;
        let (borrower, founding) = w
            .mesh
            .found_principal(first, &voters.map(|voter| (voter, EVERY_ROLE)))?;
        let root = Root::Principal(borrower);
        let lending = Statement::Lending(Lending {
            lender: w.owner,
            node: w.mesh.node(writer)?.id(),
            borrower,
            not_before: None,
            not_after: None,
        });
        let lending =
            w.mesh
                .forge_content(remover, root, &Content::Statement(Box::new(lending)))?;
        let accepted = Statement::LendingAccepted(LendingAccepted {
            lending: lending.header().id(),
        });
        let accepted =
            w.mesh
                .forge_content(first, root, &Content::Statement(Box::new(accepted)))?;
        // The signer knows who lends.
        w.join(signer)?;
        Ok(Self {
            root,
            owner: borrower,
            remover,
            writer,
            signer,
            base: vec![founding, lending.clone(), accepted],
            statement: lending,
            started: 0,
            w,
        })
    }

    fn write(&self, value: &[u8]) -> Outcome<Entry> {
        let draft = relaxed("note", "title", value)?;
        let mut change = self.w.mesh.change(self.writer, self.owner, draft)?;
        change.by = ActsBy::Statement(self.statement.header().id());
        self.w
            .mesh
            .forge_content(self.writer, self.root, &Content::Change(Box::new(change)))
    }

    fn hand(&mut self, to: Who, entries: &[Entry]) -> Outcome {
        for entry in entries {
            self.w.mesh.deliver(to, entry)?;
        }
        Ok(())
    }

    fn reader(&mut self) -> Outcome<Who> {
        self.started = self.started.saturating_add(1);
        let reader = self.w.mesh.start(&format!("reader-{}", self.started))?;
        self.w.join(reader)?;
        let base = self.base.clone();
        self.hand(reader, &base)?;
        Ok(reader)
    }
}

/// The history the reviewer found. The statement is removed, and the entry of
/// a copied disk takes the number of the removal. The node then writes, and a
/// voter that holds all of it signs. It cannot name the head of the forked
/// chain, and it names the removal. So the write was not finished.
#[test]
fn a_signer_that_holds_a_removal_on_a_forked_chain_finishes_nothing_after_it() -> Outcome {
    for mut s in Allowed::both()? {
        let signer = s.signer;
        let base = s.base.clone();
        s.hand(signer, &base)?;
        // It named the head of the remover's chain before the fork, and it
        // names it again from then on.
        let early = s.w.mesh.receipt(signer, s.root)?;
        let removal = after(
            &s.w,
            s.remover,
            &s.statement,
            &removal_of(&s.statement, &[])?,
        )?;
        let twin = after(&s.w, s.remover, &s.statement, &removal_of(&early, &[])?)?;
        let write = s.write(b"after the removal")?;
        let late = [removal.clone(), twin, write.clone()];
        s.hand(signer, &late)?;
        assert!(matches!(
            stands(&s.w, signer, &removal)?.verdict,
            Verdict::Forked(_)
        ));
        let receipt = s.w.mesh.receipt(signer, s.root)?;
        let mut all = late.to_vec();
        all.extend([early, receipt]);
        for turn in 0..all.len() {
            all.rotate_left(1);
            let reader = s.reader()?;
            // Twice, since a link may arrive before what it names.
            s.hand(reader, &all)?;
            s.hand(reader, &all)?;
            let standing = stands(&s.w, reader, &write)?;
            assert_eq!(standing.verdict, removed(&s.statement, &removal), "{turn}");
            assert_eq!(standing.lacks, None);
        }
    }
    Ok(())
}

/// A removal that names no last entry leaves what a voter covered before it
/// heard, for a grant as for a lending. One that names the last entry cuts
/// what comes after, whatever receipts say.
#[test]
fn only_a_removal_that_names_no_entry_leaves_finished_work() -> Outcome {
    for naming in [false, true] {
        for mut s in Allowed::both()? {
            let signer = s.signer;
            let [one, two, three] = [s.write(b"1")?, s.write(b"2")?, s.write(b"3")?];
            let mut all = s.base.clone();
            all.extend([one.clone(), two.clone()]);
            s.hand(signer, &all)?;
            let before = s.w.mesh.receipt(signer, s.root)?;
            let last: &[&Entry] = if naming { &[&one] } else { &[] };
            let removal = after(
                &s.w,
                s.remover,
                &s.statement,
                &removal_of(&s.statement, last)?,
            )?;
            s.hand(signer, &[removal.clone(), three.clone()])?;
            let later = s.w.mesh.receipt(signer, s.root)?;
            let reader = s.reader()?;
            s.hand(
                reader,
                &[one.clone(), two.clone(), three.clone(), removal.clone()],
            )?;
            s.hand(reader, &[later.clone(), before, later])?;
            let cut = removed(&s.statement, &removal);
            assert_eq!(stands(&s.w, reader, &one)?.verdict, Verdict::Accepted);
            let second = stands(&s.w, reader, &two)?;
            if naming {
                assert_eq!(second.verdict, cut);
            } else {
                assert!(second.is_settled());
            }
            assert_eq!(stands(&s.w, reader, &three)?.verdict, cut);
        }
    }
    Ok(())
}

/// The borrower's own removal of its acceptance follows the same rule.
#[test]
fn a_removed_acceptance_leaves_finished_work() -> Outcome {
    let mut s = Allowed::by_a_lending()?;
    let signer = s.signer;
    let [_, _, accepted] = s.base.as_slice() else {
        return Err("a founding, a lending and an acceptance".into());
    };
    let accepted = accepted.clone();
    let [one, two] = [s.write(b"1")?, s.write(b"2")?];
    let mut all = s.base.clone();
    all.push(one.clone());
    s.hand(signer, &all)?;
    let before = s.w.mesh.receipt(signer, s.root)?;
    let removal = removal_of(&accepted, &[])?;
    let removal = s.w.mesh.forge_content(signer, s.root, &removal)?;
    s.hand(signer, &[removal.clone(), two.clone()])?;
    let later = s.w.mesh.receipt(signer, s.root)?;
    let reader = s.reader()?;
    s.hand(reader, &[one.clone(), two.clone(), before, removal.clone()])?;
    s.hand(reader, &[later])?;
    assert!(stands(&s.w, reader, &one)?.is_settled());
    assert_eq!(
        stands(&s.w, reader, &two)?.verdict,
        removed(&accepted, &removal)
    );
    Ok(())
}

/// A signer names what it holds in any state: the header of an entry that may
/// be a removal, and a removal that waits for the entry before it.
#[test]
fn a_signer_names_a_removal_that_it_cannot_read_or_place_yet() -> Outcome {
    for as_header in [true, false] {
        for mut s in Allowed::both()? {
            let signer = s.signer;
            let between = after(
                &s.w,
                s.remover,
                &s.statement,
                &removal_of(&s.statement, &[])?,
            )?;
            let removal = after(&s.w, s.remover, &between, &removal_of(&s.statement, &[])?)?;
            let write = s.write(b"1")?;
            let base = s.base.clone();
            s.hand(signer, &base)?;
            s.hand(signer, std::slice::from_ref(&write))?;
            if as_header {
                s.w.mesh.deliver_header(signer, &between)?;
                s.w.mesh.deliver_header(signer, &removal)?;
            } else {
                // The entry before it is missing.
                s.w.mesh.deliver(signer, &removal)?;
                let beside = stands(&s.w, signer, &write)?;
                assert_eq!(beside.verdict, Verdict::Accepted);
                assert_eq!(beside.lacks, Some(between.header().id()));
            }
            let receipt = s.w.mesh.receipt(signer, s.root)?;
            let named = names(&receipt)?;
            assert!(named.contains(&removal.header().id()));
            assert_eq!(named.contains(&between.header().id()), as_header);
            if as_header {
                // The content arrives. Its name is not repeated.
                let reader = s.reader()?;
                s.hand(
                    reader,
                    &[write.clone(), between.clone(), removal.clone(), receipt],
                )?;
                assert!(matches!(
                    stands(&s.w, reader, &write)?.verdict,
                    Verdict::NotInForce(Lapse::Removed { .. })
                ));
                s.hand(signer, &[between, removal])?;
                assert_eq!(names(&s.w.mesh.receipt(signer, s.root)?)?, Vec::new());
            }
        }
    }
    Ok(())
}

/// The signer holds a lent write and the lender's removal, and no acceptance.
/// A grant puts the writer's chain in its receipts all the same. So it names
/// what the lender signed, whom nothing else it holds names.
#[test]
fn a_signer_names_the_removal_of_a_lending_whose_acceptance_it_lacks() -> Outcome {
    for as_header in [true, false] {
        let mut s = Allowed::by_a_lending()?;
        let signer = s.signer;
        let [founding, lending, _] = s.base.as_slice() else {
            return Err("a founding, a lending and an acceptance".into());
        };
        let known = [founding.clone(), lending.clone()];
        s.hand(signer, &known)?;
        let grant = s.w.mesh.grant(signer, s.root, s.writer, "note")?;
        let removal = after(
            &s.w,
            s.remover,
            &s.statement,
            &removal_of(&s.statement, &[])?,
        )?;
        let write = s.write(b"1")?;
        s.hand(signer, std::slice::from_ref(&write))?;
        if as_header {
            s.w.mesh.deliver_header(signer, &removal)?;
        } else {
            s.w.mesh.deliver(signer, &removal)?;
        }
        let receipt = s.w.mesh.receipt(signer, s.root)?;
        let reader = s.reader()?;
        s.hand(reader, &[write.clone(), removal.clone(), grant, receipt])?;
        assert_eq!(
            stands(&s.w, reader, &write)?.verdict,
            removed(&s.statement, &removal),
            "as a header: {as_header}"
        );
    }
    Ok(())
}

/// How a signer holds an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Not,
    Header,
    Whole,
}

impl Allowed {
    fn hand_as(&mut self, to: Who, entry: &Entry, held: Held) -> Outcome {
        match held {
            Held::Not => {}
            Held::Header => {
                self.w.mesh.deliver_header(to, entry)?;
            }
            Held::Whole => {
                self.w.mesh.deliver(to, entry)?;
            }
        }
        Ok(())
    }
}

/// A receipt vouches for nothing by silence. A grant puts the lent node's
/// chain in the receipts of a voter that lacks what the lent write rests on,
/// so it cannot tell whose removal it holds. Whatever it lacks, a reader that
/// holds everything shows the write as withdrawn. When what it lacked arrives,
/// its next receipt covers the write and names the removal.
#[test]
fn a_signer_covers_no_write_whose_right_it_cannot_judge() -> Outcome {
    use Held::{Header, Not, Whole};
    for removal_held in [Header, Whole] {
        for lending_held in [Not, Header, Whole] {
            for acceptance_held in [Not, Header, Whole] {
                for write_held in [Header, Whole] {
                    let case = format!(
                        "removal {removal_held:?}, lending {lending_held:?}, acceptance \
                         {acceptance_held:?}, write {write_held:?}"
                    );
                    let mut s = Allowed::by_a_lending()?;
                    let signer = s.signer;
                    let [founding, lending, accepted] = s.base.as_slice() else {
                        return Err("a founding, a lending and an acceptance".into());
                    };
                    let [founding, lending, accepted] =
                        [founding.clone(), lending.clone(), accepted.clone()];
                    let removal = after(&s.w, s.remover, &lending, &removal_of(&lending, &[])?)?;
                    let write = s.write(b"after the removal")?;
                    s.hand(signer, &[founding])?;
                    let grant = s.w.mesh.grant(signer, s.root, s.writer, "note")?;
                    s.hand_as(signer, &lending, lending_held)?;
                    s.hand_as(signer, &accepted, acceptance_held)?;
                    s.hand_as(signer, &removal, removal_held)?;
                    s.hand_as(signer, &write, write_held)?;
                    let receipt = s.w.mesh.receipt(signer, s.root)?;
                    let reader = s.reader()?;
                    let all = [write.clone(), removal.clone(), grant, receipt.clone()];
                    s.hand(reader, &all)?;
                    let cut = removed(&lending, &removal);
                    assert_eq!(stands(&s.w, reader, &write)?.verdict, cut, "{case}");

                    let judges = [lending_held, acceptance_held, write_held] == [Whole; 3];
                    assert_eq!(covers(&receipt, &write)?, judges, "{case}");
                    s.hand(signer, &[lending, accepted, removal.clone(), write.clone()])?;
                    let later = s.w.mesh.receipt(signer, s.root)?;
                    assert!(covers(&later, &write)?, "{case}");
                    s.hand(reader, &[later])?;
                    assert_eq!(stands(&s.w, reader, &write)?.verdict, cut, "{case}");
                }
            }
        }
    }
    Ok(())
}

/// Any key can sign an entry under any root. What a stranger signs costs the
/// owner's receipts nothing.
#[test]
fn a_strangers_removal_is_in_no_receipt() -> Outcome {
    let mut s = Allowed::by_a_grant()?;
    let signer = s.signer;
    let base = s.base.clone();
    s.hand(signer, &base)?;
    let stranger = s.w.mesh.start("stranger")?;
    let (principal, founding) =
        s.w.mesh
            .found_principal(stranger, &[(stranger, EVERY_ROLE)])?;
    s.w.mesh.deliver(signer, &founding)?;
    let sign = |s: &Allowed, content: &Content| s.w.mesh.forge_content(stranger, s.root, content);
    let removal = sign(&s, &removal_of(&s.statement, &[])?)?;
    // Its own lending, which nobody accepted, and the removal of that.
    let lending = Statement::Lending(Lending {
        lender: principal,
        node: s.w.mesh.node(stranger)?.id(),
        borrower: s.owner,
        not_before: None,
        not_after: None,
    });
    let lending = sign(&s, &Content::Statement(Box::new(lending)))?;
    let own = sign(&s, &removal_of(&lending, &[])?)?;
    let hidden = sign(&s, &removal_of(&lending, &[])?)?;
    s.hand(signer, &[removal, lending, own])?;
    s.w.mesh.deliver_header(signer, &hidden)?;
    let receipt = s.w.mesh.receipt(signer, s.root)?;
    assert_eq!(names(&receipt)?, Vec::new());
    Ok(())
}

/// A signer names a removal once in its chain. So a receipt over a root where
/// 1,000 statements were removed costs that once, and the next one nothing.
#[test]
fn a_removal_is_named_once_in_a_signers_chain() -> Outcome {
    let mut s = Allowed::by_a_grant()?;
    s.w.mesh.unaudited = true;
    let signer = s.signer;
    let base = s.base.clone();
    s.hand(signer, &base)?;
    let size = |entry: &Entry| Delivery::Full(entry.clone()).encode().len();
    let empty = size(&s.w.mesh.receipt(signer, s.root)?);
    let mut removals = Vec::new();
    for _ in 0..1_000 {
        let removal = removal_of(&s.statement, &[])?;
        let removal = s.w.mesh.forge_content(s.remover, s.root, &removal)?;
        s.w.mesh.deliver(signer, &removal)?;
        removals.push(removal.header().id());
    }
    removals.sort_unstable();
    let first = s.w.mesh.receipt(signer, s.root)?;
    assert_eq!(names(&first)?, removals);
    let next = s.w.mesh.receipt(signer, s.root)?;
    assert_eq!(names(&next)?, Vec::new());
    println!(
        "a receipt of {empty} bytes, {} with 1,000 removals, {} after that",
        size(&first),
        size(&next)
    );
    assert_eq!(size(&first).checked_sub(size(&next)), Some(1_000 * 85));
    Ok(())
}
