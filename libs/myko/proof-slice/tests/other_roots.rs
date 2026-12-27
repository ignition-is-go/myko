//! What a node holds under another root changes no answer under this one.
//!
//! An entry under a root can name any id. It does so as the last entry that
//! a removal leaves of a chain, as the entry before it, or as what it removes.
//! When that id is of an entry under another root, a node that holds it
//! answers as a node that does not. Otherwise how an entry stands here would
//! tell what its holder keeps elsewhere.
//!
//! Each test hands two nodes the same entries of one root. One of them holds
//! an entry of another root as well, and that is the id which is named. Both
//! give one answer, and it is the answer of [`mod@plain`], which shares no
//! code with the node.
//!
//! The first two are random histories shrunk to what they need, where the
//! plain rule and the node gave two answers.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    Access, ChainHead, ChainId, Content, Entry, Grant, Holder, Link, Opened, Place, PrincipalId,
    Removal, Removed, Root, Scope, Signer as _, Statement, WallTime,
};
use myko_journal::Record;
use myko_node::{Lapse, Standing, Verdict};
use myko_proof_slice::{
    EVERY_ROLE, Outcome, Who, World, head_of, note,
    plain::{Plain, plain_with},
    relaxed,
};

/// Three voters of an owner with a project, a node that is on no list, and
/// two readers. `both` holds `far` as well, an entry under a root of another
/// principal.
struct Case {
    w: World,
    voters: [Who; 3],
    guest: Who,
    both: Who,
    alone: Who,
    far: Entry,
}

fn case() -> Outcome<Case> {
    let (mut w, voters) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    let both = w.mesh.start("both")?;
    let alone = w.mesh.start("alone")?;
    for who in [guest, both, alone] {
        w.join(who)?;
    }
    let stranger = w.mesh.start("stranger")?;
    let (elsewhere, founding) = w
        .mesh
        .found_principal(stranger, &[(stranger, EVERY_ROLE)])?;
    let far = w.mesh.forge(
        stranger,
        elsewhere,
        Root::Principal(elsewhere),
        relaxed("far", "title", b"1")?,
    )?;
    for entry in [&founding, &far] {
        assert_eq!(w.mesh.deliver(both, entry)?, Verdict::Accepted);
    }
    Ok(Case {
        w,
        voters,
        guest,
        both,
        alone,
        far,
    })
}

impl Case {
    /// Hands both readers each of `entries`.
    fn give(&mut self, entries: &[&Entry]) -> Outcome {
        for who in [self.both, self.alone] {
            for entry in entries {
                self.w.mesh.deliver(who, entry)?;
            }
        }
        Ok(())
    }

    /// The head of the chain of `entry` at a number past it, with the id of the
    /// entry of the other root.
    fn past(&self, entry: &Entry) -> Outcome<ChainHead> {
        let head = head_of(entry)?;
        Ok(ChainHead {
            number: head.number.next().ok_or("a number")?,
            entry: self.far.header().id(),
            ..head
        })
    }

    /// Fails unless both readers answer `expected` for `entry`, and the plain
    /// rule gives `plainly` for what each holds.
    fn stands(&self, entry: &Entry, expected: &Standing, plainly: Plain) -> Outcome {
        let id = entry.header().id();
        assert_eq!(Plain::of(expected), plainly);
        for who in [self.both, self.alone] {
            assert_eq!(
                self.w.mesh.node(who)?.standing_of(&id)?.as_ref(),
                Some(expected)
            );
            let disk = self.w.mesh.snapshot(who)?;
            let answers = plain_with(
                disk.records().map(Record::durable),
                self.w.mesh.now(),
                std::slice::from_ref(self.w.mesh.provider()),
            );
            assert_eq!(answers.get(&id), Some(&plainly));
        }
        Ok(())
    }

    /// A lending of the first voter to a principal that the guest founds, its
    /// acceptance, and a write of the lent node under it. Both readers hold
    /// them.
    fn lent(&mut self) -> Outcome<Lent> {
        let [lent, ..] = self.voters;
        let guest = self.guest;
        let (borrower, founding) = self.w.mesh.found_principal(guest, &[(guest, EVERY_ROLE)])?;
        let root = Root::Principal(borrower);
        self.w.mesh.deliver(lent, &founding)?;
        let lending = self.w.mesh.lend(lent, borrower)?;
        self.w.mesh.deliver(guest, &lending)?;
        let accepted = self.w.mesh.accept_lending(guest, &lending)?;
        let write = self.w.mesh.act_for(
            lent,
            borrower,
            &lending,
            root,
            &relaxed("x", "title", b"1")?,
        )?;
        self.give(&[&founding, &lending, &accepted, &write])?;
        Ok(Lent {
            borrower,
            lending,
            write,
        })
    }
}

struct Lent {
    borrower: PrincipalId,
    lending: Entry,
    write: Entry,
}

/// A removal of `removed` that leaves `last`.
fn removal(removed: &Entry, last: Vec<ChainHead>) -> Outcome<Content> {
    let removal = Removal::new(Removed::Statement(removed.header().id()), last)
        .ok_or("a removal names each chain once")?;
    Ok(Content::Statement(Box::new(Statement::Removal(removal))))
}

fn standing(verdict: Verdict, provisional: bool, lacks: Option<&Entry>) -> Standing {
    Standing {
        in_chain: true,
        verdict,
        provisional,
        lacks: lacks.map(|entry| entry.header().id()),
    }
}

/// History 2700012867. A node is lent, and writes at number 2 of its chain.
/// A voter of the lender then withdraws the lending, and names as the last
/// entry it leaves of that chain number 3 with the id of an entry of another
/// root. Whether the write lies before that entry cannot be told without it,
/// so the write is shown for now. A node that holds the id elsewhere says the
/// same.
#[test]
fn a_removal_that_leaves_an_entry_of_another_root_leaves_a_write_for_now() -> Outcome {
    let mut c = case()?;
    let l = c.lent()?;
    let [lent, ..] = c.voters;
    let root = Root::Principal(l.borrower);
    let removal = removal(&l.lending, vec![c.past(&l.write)?])?;
    let removal = c.w.mesh.forge_content(lent, root, &removal)?;
    c.give(&[&removal])?;
    c.stands(
        &l.write,
        &standing(Verdict::Accepted, true, None),
        Plain::ForNow,
    )
}

/// History 2700001944. A grant to a node starts at 40, and the clock reads 0.
/// The node writes at number 1 of its chain. A voter withdraws the grant, and
/// names as the last entry it leaves of that chain number 2 with the id of an
/// entry of another root. So the removal cuts nothing that can be told, and
/// the write waits for its time. The reader holds an entry of another voter
/// as a header. That may be a receipt which dates the write, and the answer
/// names it.
#[test]
fn a_removal_that_leaves_an_entry_of_another_root_leaves_a_header_to_decide() -> Outcome {
    let mut c = case()?;
    let [granter, remover, third] = c.voters;
    c.w.mesh.set_now(0);
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(c.w.mesh.node(c.guest)?.id()),
        access: Access::Write,
        scope: Scope::Root,
        not_before: Some(WallTime(40)),
        not_after: None,
    });
    let project = c.w.project;
    let grant = c.w.mesh.node_mut(granter)?.state(project, grant)?;
    let write =
        c.w.mesh
            .write_under(c.guest, &grant, project, &relaxed("x", "title", b"1")?)?;
    let removal = removal(&grant, vec![c.past(&write)?])?;
    let removal = c.w.mesh.forge_content(remover, project, &removal)?;
    let hidden =
        c.w.mesh
            .forge(third, c.w.owner, project, relaxed("y", "title", b"1")?)?;
    c.give(&[&grant, &write, &removal])?;
    for who in [c.both, c.alone] {
        c.w.mesh.deliver_header(who, &hidden)?;
    }
    let not_yet = Verdict::NotInForce(Lapse::NotYet {
        statement: grant.header().id(),
    });
    c.stands(
        &write,
        &standing(not_yet, false, Some(&hidden)),
        Plain::Unproven,
    )
}

/// A removal of a grant says that it comes after an entry of another root. It
/// has no place in its chain until the entry before it is held under this
/// root. So a write under the grant names that entry as what it lacks, also
/// at a node that holds it elsewhere.
#[test]
fn a_removal_that_links_into_another_root_waits_for_the_entry_before_it() -> Outcome {
    let mut c = case()?;
    // The founder removes. Its chain under the project is open, so a reader
    // has the key that checks the removal.
    let [remover, granter, _] = c.voters;
    let project = c.w.project;
    let grant = c.w.mesh.grant(granter, project, c.guest, "x")?;
    let write =
        c.w.mesh
            .write_under(c.guest, &grant, project, &relaxed("x", "title", b"1")?)?;
    let chain = ChainId::of(&c.w.mesh.key(remover)?.public(), &project);
    let crossed = Link::after(&ChainHead {
        chain,
        ..head_of(&c.far)?
    });
    let removal = removal(&grant, Vec::new())?;
    let removal = c.w.mesh.forge_at(
        remover,
        Place::Next(crossed.ok_or("the chain is full")?),
        &removal,
    )?;
    c.give(&[&grant, &write, &removal])?;
    c.stands(
        &write,
        &standing(Verdict::Accepted, true, Some(&c.far)),
        Plain::ForNow,
    )
}

/// A voter of a borrower removes an entry of another root. Under the
/// borrower's root that is an entry which is not held, and it may be an
/// acceptance. So a write under a lending names it as what it lacks, also at
/// a node that holds it elsewhere.
#[test]
fn a_removal_of_an_entry_of_another_root_waits_for_it() -> Outcome {
    let mut c = case()?;
    let l = c.lent()?;
    let root = Root::Principal(l.borrower);
    let removal = removal(&c.far, Vec::new())?;
    let removal = c.w.mesh.forge_content(c.guest, root, &removal)?;
    c.give(&[&removal])?;
    c.stands(
        &l.write,
        &standing(Verdict::Accepted, true, Some(&c.far)),
        Plain::ForNow,
    )
}

/// A voter of the owner removes an entry of another root. Under the owner's
/// root that is an entry which is not held, and it may state a sign-in once
/// more. So a write in the browser names it as what it lacks, also at a node
/// that holds it elsewhere.
#[test]
fn a_removal_of_an_entry_of_another_root_may_end_a_sign_in() -> Outcome {
    let mut c = case()?;
    let [edge, voter, _] = c.voters;
    let (home, project) = (Root::Principal(c.w.owner), c.w.project);
    let session = c.w.mesh.session(edge, c.w.owner, &[(project, note())])?;
    let write =
        c.w.mesh
            .session_write(&session, project, &relaxed("x", "title", b"1")?)?;
    c.give(&[&session.statement, &write])?;
    let removal = removal(&c.far, Vec::new())?;
    let removal = c.w.mesh.forge_content(voter, home, &removal)?;
    c.give(&[&removal])?;
    c.stands(
        &write,
        &standing(Verdict::Accepted, true, Some(&c.far)),
        Plain::ForNow,
    )
}

/// A sign-in is stated once more, with the keys of the provider taken from an
/// entry of another root. A node that holds that entry refuses the statement for
/// good, and one that does not waits for it. A removal of the statement would
/// end the sign-in if it held, so both say that a write in the browser lacks the
/// entry of the other root.
#[test]
fn a_removal_of_a_sign_in_with_keys_of_another_root_may_end_it() -> Outcome {
    let mut c = case()?;
    let [edge, voter, _] = c.voters;
    let (home, project) = (Root::Principal(c.w.owner), c.w.project);
    let session = c.w.mesh.session(edge, c.w.owner, &[(project, note())])?;
    let write =
        c.w.mesh
            .session_write(&session, project, &relaxed("x", "title", b"1")?)?;
    c.give(&[&session.statement, &write])?;
    let Opened::Content(Content::Statement(mut again)) = session.statement.open()? else {
        return Err("a statement".into());
    };
    let Statement::Session(stated) = &mut *again else {
        return Err("a sign-in".into());
    };
    stated.keys = c.far.header().id();
    let again = Content::Statement(again);
    let again = c.w.mesh.forge_content(edge, home, &again)?;
    let removal = removal(&again, Vec::new())?;
    let removal = c.w.mesh.forge_content(voter, home, &removal)?;
    c.give(&[&again, &removal])?;
    c.stands(
        &write,
        &standing(Verdict::Accepted, true, Some(&c.far)),
        Plain::ForNow,
    )
}
