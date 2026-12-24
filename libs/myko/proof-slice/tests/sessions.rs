//! What a session is worth, who ends it, and what each node sees of that.
//! One test for each rule, with the statements made by hand so that each
//! differs from a good one in one thing.

#![allow(clippy::panic_in_result_fn)]

use std::sync::Arc;

use myko_entry::{
    Access, ActsBy, CONTROL, ChainId, Content, Entry, EntryId, Grant, Holder, IssuerKeys, Keypair,
    Login, Millis, NodeId, Place, PrincipalId, Receipt, Removal, Removed, Right, Roles, Root,
    Scope, Session, SessionTerms, SignIn, SignInPage, Signer as _, SignsInFor, Statement, Through,
    TypeName, WallTime,
};
use myko_node::{Lapse, Refusal, Verdict, WriteError};
use myko_proof_slice::{
    EVERY_ROLE, Outcome, Who, World, head_of, note,
    provider::{Provider, Said},
    relaxed,
};
use myko_sign_in::{
    talk::{Connection, NotBegun, Page, Said as Says, Unheard, Welcome, begin, read_only},
    token::{BadToken, check},
};
use serde_json::json;

const NOW: u64 = 100_000;
const LONGEST: u64 = 60_000;
const WITHIN: u64 = 5000;
const SLACK: Millis = Millis(1000);
const ACCOUNT: &str = "account-1";

/// An owner with three voters, a person with a node of their own and a grant
/// to write, and an edge the person signs in at.
struct Desk {
    w: World,
    voters: [Who; 3],
    edge: Who,
    device: Who,
    person: PrincipalId,
    providers: [Provider; 2],
    /// By provider: the login, the keys, the page for sessions and the page
    /// for proofs.
    login: [EntryId; 2],
    keys: [EntryId; 2],
    page: [EntryId; 2],
    proofs: [EntryId; 2],
    grant: EntryId,
}

fn browser(name: &str) -> Keypair {
    Keypair::from_seed(blake3::hash(name.as_bytes()).as_bytes())
}

impl Desk {
    fn new() -> Outcome<Self> {
        let no_page = Roles {
            hosts_proof_page: false,
            ..EVERY_ROLE
        };
        let (mut w, voters) = World::with([("a", EVERY_ROLE), ("b", EVERY_ROLE), ("c", no_page)])?;
        let edge = w.mesh.start("edge")?;
        let device = w.mesh.start("device")?;
        w.join(edge)?;
        w.join(device)?;
        let (person, founding) = w.mesh.found_principal(device, &[(device, EVERY_ROLE)])?;
        for who in voters.into_iter().chain([edge]) {
            assert_eq!(w.mesh.deliver(who, &founding)?, Verdict::Accepted);
        }
        w.mesh.set_now(NOW);
        let none = EntryId::parse(&format!("entry-blake3:{}", "0".repeat(64)))?;
        let mut desk = Self {
            w,
            voters,
            edge,
            device,
            person,
            providers: [
                Provider::new("https://one.example"),
                Provider::new("https://two.example"),
            ],
            login: [none; 2],
            keys: [none; 2],
            page: [none; 2],
            proofs: [none; 2],
            grant: none,
        };
        for at in 0..2 {
            let login = desk.account(at, person, ACCOUNT)?;
            let keys = desk.issuer_keys(at, 0, 1_000_000)?;
            let page = desk.a_page(at, edge, false)?;
            let proofs = desk.a_page(at, voters[0], true)?;
            for (into, id) in [
                (&mut desk.login, login),
                (&mut desk.keys, keys),
                (&mut desk.page, page),
                (&mut desk.proofs, proofs),
            ] {
                *into.get_mut(at).ok_or("a provider")? = id;
            }
        }
        desk.grant = desk.state(
            desk.w.project,
            Statement::Grant(Grant {
                holder: Holder::Principal(person),
                access: Access::Write,
                scope: Scope::Type(note()),
                not_before: None,
                not_after: None,
            }),
        )?;
        Ok(desk)
    }

    const fn home(&self) -> Root {
        Root::Principal(self.w.owner)
    }

    const fn everybody(&self) -> [Who; 5] {
        let [a, b, c] = self.voters;
        [a, b, c, self.edge, self.device]
    }

    fn state_at(&mut self, by: Who, root: Root, statement: Statement) -> Outcome<Entry> {
        Ok(self.w.mesh.node_mut(by)?.state(root, statement)?)
    }

    /// An owner's voter states this, and everybody hears it.
    fn state(&mut self, root: Root, statement: Statement) -> Outcome<EntryId> {
        let [voter, ..] = self.voters;
        let entry = self.state_at(voter, root, statement)?;
        self.hear(&entry, &self.everybody())?;
        Ok(entry.header().id())
    }

    fn hear(&mut self, entry: &Entry, at: &[Who]) -> Outcome {
        for who in at {
            let verdict = self.w.mesh.deliver(*who, entry)?;
            assert!(
                matches!(verdict, Verdict::Accepted | Verdict::Duplicate),
                "{verdict:?}"
            );
        }
        Ok(())
    }

    fn issuer(&self, at: usize) -> Outcome<Arc<str>> {
        Ok(Arc::clone(
            &self.providers.get(at).ok_or("a provider")?.issuer,
        ))
    }

    fn account(&mut self, at: usize, principal: PrincipalId, subject: &str) -> Outcome<EntryId> {
        let login = Statement::Login(Login {
            principal,
            issuer: self.issuer(at)?,
            subject: subject.into(),
        });
        self.state(self.home(), login)
    }

    fn issuer_keys(&mut self, at: usize, key: usize, end: u64) -> Outcome<EntryId> {
        let keys = IssuerKeys::new(self.issuer(at)?, vec![Provider::key(key)?], WallTime(end))
            .ok_or("one key")?;
        self.state(self.home(), Statement::IssuerKeys(keys))
    }

    fn a_page(&mut self, at: usize, node: Who, proofs: bool) -> Outcome<EntryId> {
        let page = Statement::SignInPage(SignInPage {
            node: self.w.mesh.node(node)?.id(),
            issuer: self.issuer(at)?,
            client: if proofs { "proofs" } else { "sessions" }.into(),
            signs_in_for: if proofs {
                SignsInFor::Proofs {
                    within: Millis(WITHIN),
                }
            } else {
                SignsInFor::Sessions {
                    longest: Millis(LONGEST),
                }
            },
        });
        self.state(self.home(), page)
    }

    fn terms(&self, name: &str) -> SessionTerms {
        let right = Right {
            root: self.w.project,
            ty: note(),
        };
        SessionTerms::new(
            self.page[0],
            browser(name).public(),
            vec![right],
            WallTime(NOW + 50_000),
        )
    }

    /// What the provider says when the person signs in for `nonce` now.
    fn said(&self, client: &str, nonce: String) -> Said {
        Said {
            client: client.into(),
            subject: ACCOUNT.into(),
            nonce,
            issued: self.w.mesh.now(),
            person_seen: Some(self.w.mesh.now()),
        }
    }

    fn signed_in(&mut self, terms: SessionTerms) -> Outcome<Session> {
        let said = self.said("sessions", terms.nonce().to_string());
        Ok(Session {
            token: self.providers[0].issue(0, said)?,
            login: self.login[0],
            keys: self.keys[0],
            terms,
        })
    }

    /// An entry of `by`'s with any statement, without any checks.
    fn forged(&self, by: Who, root: Root, statement: Statement) -> Outcome<Entry> {
        self.w
            .mesh
            .forge_content(by, root, &Content::Statement(Box::new(statement)))
    }

    /// A good session of the browser `name`, which everybody heard of.
    fn session(&mut self, name: &str) -> Outcome<EntryId> {
        let session = self.signed_in(self.terms(name))?;
        let entry = self.state_at(self.edge, self.home(), Statement::Session(session))?;
        self.hear(&entry, &self.everybody())?;
        Ok(entry.header().id())
    }

    /// What `at` makes of a session that differs from a good one.
    fn judged(&mut self, by: Who, session: Session) -> Outcome<Verdict> {
        let entry = self.forged(by, self.home(), Statement::Session(session))?;
        let [a, ..] = self.voters;
        self.w.mesh.deliver(a, &entry)
    }

    /// Any content signed by the browser `name`, after `last`.
    fn said_by(
        &self,
        name: &str,
        root: Root,
        last: Option<&Entry>,
        content: &Content,
    ) -> Outcome<Entry> {
        let key = browser(name);
        let place = match last {
            None => Place::First {
                key: key.public(),
                opens: myko_entry::Opens::Under(root),
            },
            Some(last) => {
                Place::Next(myko_entry::Link::after(&head_of(last)?).ok_or("a full chain")?)
            }
        };
        self.w.mesh.forge_with_key(&key, self.edge, place, content)
    }

    fn change(&self, name: &str, session: EntryId, field: &str) -> Outcome<myko_entry::Change> {
        let draft = relaxed("n", field, field.as_bytes())?;
        let mut change = self.w.mesh.change(self.edge, self.person, draft)?;
        change.writer = NodeId::of_first_key(&browser(name).public());
        change.by = ActsBy::Session {
            session,
            grant: Some(self.grant),
            proof: None,
        };
        Ok(change)
    }

    fn write(
        &self,
        name: &str,
        session: EntryId,
        last: Option<&Entry>,
        field: &str,
    ) -> Outcome<Entry> {
        let change = self.change(name, session, field)?;
        self.said_by(
            name,
            self.w.project,
            last,
            &Content::Change(Box::new(change)),
        )
    }

    /// `statement` as the person's own word in a session, with a proof that
    /// `spoil` may change.
    fn through(
        &mut self,
        (name, session): (&str, EntryId),
        (root, last): (Root, Option<&Entry>),
        statement: Statement,
        spoil: impl FnOnce(&mut SignIn, &mut Said),
    ) -> Outcome<Entry> {
        let mut through = Through {
            session,
            proof: None,
            statement,
        };
        let chain = ChainId::of(&browser(name).public(), &root);
        let before = last.map(|last| last.header().id());
        let nonce = Content::Through(Box::new(through.clone())).proof_nonce(
            &self.proofs[0],
            &chain,
            before.as_ref(),
        );
        let mut said = self.said("proofs", nonce.to_string());
        let mut proof = SignIn {
            page: self.proofs[0],
            login: self.login[0],
            keys: self.keys[0],
            token: "".into(),
        };
        spoil(&mut proof, &mut said);
        proof.token = self.providers[0].issue(0, said)?;
        through.proof = Some(Box::new(proof));
        self.said_by(name, root, last, &Content::Through(Box::new(through)))
    }

    fn removal(session: EntryId, last: &[&Entry]) -> Outcome<Statement> {
        let heads = last
            .iter()
            .map(|entry| head_of(entry))
            .collect::<Outcome<_>>()?;
        Ok(Statement::Removal(
            Removal::new(Removed::Statement(session), heads).ok_or("one head a chain")?,
        ))
    }

    fn verdict(&self, at: Who, entry: &Entry) -> Outcome<Verdict> {
        Ok(self
            .w
            .mesh
            .node(at)?
            .standing_of(&entry.header().id())
            .ok_or("the node does not keep the entry")?
            .verdict)
    }
}

const REFUSED_STATEMENT: Verdict = Verdict::Refused(Refusal::NotTheirStatement);
const UNPROVEN: Verdict = Verdict::Refused(Refusal::NoFreshProof);

const fn not_signed_in(bad: BadToken) -> Verdict {
    Verdict::Refused(Refusal::NotSignedIn(bad))
}

#[test]
fn a_browser_that_is_a_node_writes_in_its_own_session() -> Outcome {
    let mut desk = Desk::new()?;
    // The test node's key comes from its name, as the browser's does here.
    let tab = desk.w.mesh.start("tab")?;
    desk.w.join(tab)?;
    let founding = desk.w.mesh.snapshot(desk.device)?;
    for record in founding.records() {
        if let myko_entry::Delivery::Full(entry) = record.delivery() {
            desk.w.mesh.deliver(tab, entry)?;
        }
    }
    let mut terms = desk.terms("tab");
    let key = desk.w.mesh.key(tab)?.public();
    terms = SessionTerms::new(terms.page, key, terms.rights().to_vec(), terms.not_after);
    let session = desk.signed_in(terms)?;
    let home = desk.home();
    let edge = desk.edge;
    let stated = desk.state_at(edge, home, Statement::Session(session))?;
    let everybody = desk.everybody();
    desk.hear(&stated, &everybody)?;
    desk.hear(&stated, &[tab])?;
    let id = stated.header().id();
    let project = desk.w.project;
    let write = desk.w.mesh.node_mut(tab)?.write_in_session(
        project,
        id,
        relaxed("n", "title", b"from a browser")?,
    )?;
    desk.hear(&write, &everybody)?;

    // The browser's own node refuses what the session does not cover, and
    // everything once the session is over.
    let mut other = relaxed("t", "title", b"x")?;
    other.ty = TypeName::new(&note().package, "Task", 1);
    let refused = desk
        .w
        .mesh
        .node_mut(tab)?
        .write_in_session(project, id, other);
    assert!(refused.is_err(), "{refused:?}");
    desk.w.mesh.set_now(NOW + 50_001);
    let late =
        desk.w
            .mesh
            .node_mut(tab)?
            .write_in_session(project, id, relaxed("n", "title", b"late")?);
    assert!(matches!(late, Err(WriteError::NotAccepted(_))), "{late:?}");
    Ok(())
}

#[test]
fn an_edge_begins_no_session_that_the_person_did_not_sign_in_for() -> Outcome {
    let mut desk = Desk::new()?;
    let edge = desk.edge;
    let good = desk.signed_in(desk.terms("tab"))?;
    let task = Right {
        root: desk.w.project,
        ty: TypeName::new(&note().package, "Task", 1),
    };
    let rights = good.terms.rights().to_vec();
    let more = [rights.clone(), vec![task]].concat();
    let (page, key, end) = (good.terms.page, good.terms.key, good.terms.not_after);
    // The edge's own key, one right more, and a later end.
    let edge_key = desk.w.mesh.key(edge)?.public();
    for terms in [
        SessionTerms::new(page, edge_key, rights.clone(), end),
        SessionTerms::new(page, key, more, end),
        SessionTerms::new(page, key, rights.clone(), WallTime(end.0 + 1)),
        SessionTerms::new(desk.page[1], key, rights.clone(), end),
    ] {
        let elsewhere = terms.page != page;
        let verdict = desk.judged(
            edge,
            Session {
                terms,
                ..good.clone()
            },
        )?;
        let expected = if elsewhere {
            BadToken::Issuer
        } else {
            BadToken::Nonce
        };
        assert_eq!(verdict, not_signed_in(expected));
    }
    // Another node than the page's, even a voter.
    let [_, voter, _] = desk.voters;
    assert_eq!(desk.judged(voter, good.clone())?, REFUSED_STATEMENT);
    // A page that signs people in for proofs begins no session.
    let terms = SessionTerms::new(desk.proofs[0], key, rights, end);
    let on_proofs = desk.signed_in(terms)?;
    assert_eq!(
        desk.judged(voter, on_proofs)?,
        Verdict::Refused(Refusal::NotAStatement)
    );
    // Under a thing of the owner's.
    let misplaced = desk.forged(edge, desk.w.project, Statement::Session(good.clone()))?;
    assert_eq!(
        desk.w.mesh.deliver(voter, &misplaced)?,
        Verdict::Refused(Refusal::Misplaced)
    );
    // Longer than the page allows, with a token that says so.
    let longer = SessionTerms::new(
        page,
        key,
        good.terms.rights().to_vec(),
        WallTime(NOW + LONGEST + 1),
    );
    let longer = desk.signed_in(longer)?;
    assert_eq!(
        desk.judged(edge, longer)?,
        Verdict::Refused(Refusal::SessionTooLong)
    );
    assert_eq!(desk.judged(edge, good)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_session_is_never_worth_more_than_its_list_or_than_the_person() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, ..] = desk.voters;
    let write = desk.write("tab", session, None, "one")?;
    desk.hear(&write, &desk.everybody())?;

    // Another type than the list names, though the grant would cover it.
    let mut change = desk.change("tab", session, "two")?;
    change.ty = TypeName::new(&note().package, "Task", 1);
    let project = desk.w.project;
    let said = |desk: &Desk, change| {
        desk.said_by(
            "tab",
            project,
            Some(&write),
            &Content::Change(Box::new(change)),
        )
    };
    let beyond = said(&desk, change)?;
    assert_eq!(
        desk.w.mesh.deliver(a, &beyond)?,
        Verdict::Refused(Refusal::OutsideSessionRights)
    );

    // In the list, and with no grant of the person's: none named, one for
    // reading, and one that somebody else holds.
    let grant = |holder, access| {
        Statement::Grant(Grant {
            holder,
            access,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        })
    };
    let read = desk.state(project, grant(Holder::Principal(desk.person), Access::Read))?;
    let owner = desk.w.owner;
    let theirs = desk.state(project, grant(Holder::Principal(owner), Access::Write))?;
    for (named, refusal) in [
        (None, Refusal::NamesNoGrant),
        (Some(read), Refusal::OutsideGrant),
        (Some(theirs), Refusal::NotTheStatedActor),
    ] {
        let mut change = desk.change("tab", session, "three")?;
        change.by = ActsBy::Session {
            session,
            grant: named,
            proof: None,
        };
        let entry = said(&desk, change)?;
        let [_, b, _] = desk.voters;
        let fresh = desk.w.mesh.clone_machine(b)?;
        desk.hear(&write, &[fresh])?;
        assert_eq!(
            desk.w.mesh.deliver(fresh, &entry)?,
            Verdict::Refused(refusal)
        );
    }

    // The grant is withdrawn, and the session is worth nothing under it.
    let withdrawn = Desk::removal(desk.grant, &[&write])?;
    desk.state(project, withdrawn)?;
    let after = desk.write("tab", session, Some(&write), "four")?;
    let [_, b, _] = desk.voters;
    assert!(matches!(
        desk.w.mesh.deliver(b, &after)?,
        Verdict::NotInForce(Lapse::Removed { .. })
    ));
    assert_eq!(desk.verdict(b, &write)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_session_ends_by_its_time_as_each_node_and_each_receipt_reads_it() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, b, _] = desk.voters;
    let first = desk.write("tab", session, None, "one")?;
    desk.hear(&first, &[a, b])?;
    // A signer dates what it held inside the time.
    let project = desk.w.project;
    let receipt = desk.w.mesh.receipt(a, project)?;
    let second = desk.write("tab", session, Some(&first), "two")?;
    desk.hear(&second, &[a, b])?;
    desk.hear(&receipt, &[b])?;

    // The clock of an offline node ends the session with no word from
    // anybody. What a receipt covers stands, and the rest is held.
    desk.w.mesh.set_now(NOW + 50_001);
    desk.w.mesh.expire(b)?;
    assert!(desk.w.mesh.node(b)?.session(&session).is_none());
    assert_eq!(desk.verdict(b, &first)?, Verdict::Accepted);
    assert!(matches!(
        desk.verdict(b, &second)?,
        Verdict::NotInForce(Lapse::Expired { .. })
    ));
    let third = desk.write("tab", session, Some(&second), "three")?;
    assert!(matches!(
        desk.w.mesh.deliver(b, &third)?,
        Verdict::NotInForce(Lapse::Expired { .. })
    ));
    Ok(())
}

#[test]
fn the_browser_the_edge_the_owner_and_the_person_end_a_session_and_nobody_else() -> Outcome {
    let mut desk = Desk::new()?;
    let other_edge = desk.w.mesh.start("other-edge")?;
    desk.w.join(other_edge)?;
    desk.a_page(0, other_edge, false)?;
    let session = desk.session("tab")?;
    let elsewhere = desk.session("other-tab")?;
    let write = desk.write("tab", session, None, "one")?;
    desk.hear(&write, &desk.everybody())?;
    let home = desk.home();
    let removal = Desk::removal(session, &[&write])?;
    let [a, b, _] = desk.voters;

    let mut by_strangers = vec![desk.forged(other_edge, home, removal.clone())?];
    // Another session's key speaks for nobody by itself.
    by_strangers.push(desk.said_by(
        "other-tab",
        home,
        None,
        &Content::Statement(Box::new(removal.clone())),
    )?);
    for entry in by_strangers {
        assert_eq!(desk.w.mesh.deliver(a, &entry)?, REFUSED_STATEMENT);
        assert!(desk.w.mesh.node(a)?.session(&session).is_some());
    }

    let mut enders = vec![
        desk.said_by(
            "tab",
            home,
            None,
            &Content::Statement(Box::new(removal.clone())),
        )?,
        desk.forged(desk.edge, home, removal.clone())?,
        desk.forged(a, home, removal.clone())?,
        desk.forged(desk.device, home, removal.clone())?,
    ];
    // The person from another browser, by a proof.
    enders.push(desk.through(("other-tab", elsewhere), (home, None), removal, |_, _| {})?);
    let after = desk.write("tab", session, Some(&write), "two")?;
    for ender in enders {
        let node = desk.w.mesh.clone_machine(b)?;
        assert_eq!(desk.w.mesh.deliver(node, &after)?, Verdict::Accepted);
        assert_eq!(desk.w.mesh.deliver(node, &ender)?, Verdict::Accepted);
        assert!(desk.w.mesh.node(node)?.session(&session).is_none());
        assert_eq!(desk.verdict(node, &write)?, Verdict::Accepted);
        assert!(matches!(
            desk.verdict(node, &after)?,
            Verdict::NotInForce(Lapse::Removed { .. })
        ));
    }
    Ok(())
}

/// A receipt settled the write. Then a node hears that somebody who may end
/// the session said something, and not what.
#[test]
fn a_header_from_anybody_who_may_end_a_session_keeps_its_writes_provisional() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let elsewhere = desk.session("other-tab")?;
    let write = desk.write("tab", session, None, "one")?;
    desk.hear(&write, &desk.everybody())?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, _] = desk.voters;
    let receipt = desk.w.mesh.receipt(a, project)?;
    desk.hear(&receipt, &[b])?;
    let removal = Desk::removal(session, &[])?;
    let statement = Content::Statement(Box::new(removal.clone()));
    let said = [
        desk.said_by("tab", home, None, &statement)?,
        desk.forged(desk.edge, home, removal.clone())?,
        desk.forged(a, home, removal.clone())?,
        desk.forged(desk.device, home, removal.clone())?,
        desk.through(("other-tab", elsewhere), (home, None), removal, |_, _| {})?,
    ];
    let is_sure = |desk: &Desk, at| -> Outcome<bool> {
        let id = write.header().id();
        let standing = desk.w.mesh.node(at)?.standing_of(&id).ok_or("the write")?;
        assert_eq!(standing.verdict, Verdict::Accepted);
        Ok(!standing.provisional)
    };
    for (which, entry) in said.iter().enumerate() {
        let node = desk.w.mesh.clone_machine(b)?;
        assert!(is_sure(&desk, node)?);
        desk.w.mesh.deliver_header(node, entry)?;
        assert!(!is_sure(&desk, node)?, "after the header of ender {which}");
    }
    Ok(())
}

#[test]
fn an_offline_node_shows_a_stolen_sessions_writes_until_it_hears_of_the_end() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, offline, _] = desk.voters;
    let real = desk.write("tab", session, None, "one")?;
    desk.hear(&real, &[a, offline])?;
    let ended = desk.state_at(a, desk.home(), Desk::removal(session, &[&real])?)?;
    let stolen = desk.write("tab", session, Some(&real), "two")?;
    assert!(matches!(
        desk.w.mesh.deliver(a, &stolen)?,
        Verdict::NotInForce(_)
    ));
    assert_eq!(desk.w.mesh.deliver(offline, &stolen)?, Verdict::Accepted);
    desk.hear(&ended, &[offline])?;
    assert!(matches!(
        desk.verdict(offline, &stolen)?,
        Verdict::NotInForce(Lapse::Removed { .. })
    ));
    assert_eq!(desk.verdict(offline, &real)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_session_ends_with_the_login_the_page_or_the_keys_it_rests_on() -> Outcome {
    let rests_on: [fn(&Desk) -> EntryId; 3] = [
        |desk| desk.login[0],
        |desk| desk.page[0],
        |desk| desk.keys[0],
    ];
    for under in rests_on {
        let mut desk = Desk::new()?;
        let session = desk.session("tab")?;
        let under = under(&desk);
        let write = desk.write("tab", session, None, "one")?;
        desk.hear(&write, &desk.everybody())?;
        let home = desk.home();
        desk.state(home, Desk::removal(under, &[&write])?)?;
        let [a, ..] = desk.voters;
        assert!(desk.w.mesh.node(a)?.session(&session).is_none());
        let after = desk.write("tab", session, Some(&write), "two")?;
        assert!(matches!(
            desk.w.mesh.deliver(a, &after)?,
            Verdict::NotInForce(Lapse::Removed { .. })
        ));
        assert_eq!(desk.verdict(a, &write)?, Verdict::Accepted);
    }
    Ok(())
}

type Spoil = fn(&Desk, &mut SignIn, &mut Said);

#[test]
fn a_proof_is_the_persons_own_word_for_one_statement_at_one_place() -> Outcome {
    let spoils: [(&str, Spoil); 9] = [
        ("a silent sign-in that names the change", |_, _, said| {
            said.person_seen = Some(WallTime(NOW - WITHIN - 1000));
        }),
        ("a provider that does not say", |_, _, said| {
            said.person_seen = None;
        }),
        ("a person seen after the token", |_, _, said| {
            said.person_seen = Some(WallTime(NOW + 1000));
        }),
        ("another account", |_, _, said| said.subject = "2".into()),
        ("another nonce", |_, _, said| {
            "other".clone_into(&mut said.nonce);
        }),
        ("a page of an edge's", |desk, proof, said| {
            proof.page = desk.page[0];
            said.client = "sessions".into();
        }),
        ("another provider's keys", |desk, proof, _| {
            proof.keys = desk.keys[1];
        }),
        ("another provider's login", |desk, proof, _| {
            proof.login = desk.login[1];
        }),
        ("a sign-in after the session's end", |_, _, said| {
            said.issued = WallTime(NOW + 51_000);
            said.person_seen = Some(WallTime(NOW + 51_000));
        }),
    ];
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let home = desk.home();
    let removal = Desk::removal(session, &[])?;
    let [a, ..] = desk.voters;
    for (what, spoil) in spoils {
        let copy = Desk::new()?;
        let entry = desk.through(
            ("tab", session),
            (home, None),
            removal.clone(),
            |proof, said| spoil(&copy, proof, said),
        )?;
        let node = desk.w.mesh.clone_machine(a)?;
        assert_eq!(desk.w.mesh.deliver(node, &entry)?, UNPROVEN, "{what}");
    }
    let good = desk.through(("tab", session), (home, None), removal, |_, _| {})?;
    assert_eq!(desk.w.mesh.deliver(a, &good)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_proof_is_the_word_of_the_sessions_own_person() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let home = desk.home();
    // The owner signs in on the proof page, for a session of the person's.
    let login = desk.account(0, desk.w.owner, "the owner")?;
    let entry = desk.through(
        ("tab", session),
        (home, None),
        Desk::removal(session, &[])?,
        |proof, said| {
            proof.login = login;
            said.subject = "the owner".into();
        },
    )?;
    let [a, ..] = desk.voters;
    assert_eq!(desk.w.mesh.deliver(a, &entry)?, UNPROVEN);
    Ok(())
}

#[test]
fn a_person_does_not_end_the_session_of_another() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let edge = desk.edge;
    let (stranger, _) = desk.w.mesh.found_principal(edge, &[(edge, EVERY_ROLE)])?;
    let login = desk.account(0, stranger, "a stranger")?;
    let mut theirs = desk.signed_in(desk.terms("their-tab"))?;
    let mut said = desk.said("sessions", theirs.terms.nonce().to_string());
    said.subject = "a stranger".into();
    theirs.login = login;
    theirs.token = desk.providers[0].issue(0, said)?;
    let home = desk.home();
    let theirs = desk.state_at(edge, home, Statement::Session(theirs))?;
    let [a, ..] = desk.voters;
    desk.hear(&theirs, &[a])?;
    let entry = desk.through(
        ("their-tab", theirs.header().id()),
        (home, None),
        Desk::removal(session, &[])?,
        |proof, said| {
            proof.login = login;
            said.subject = "a stranger".into();
        },
    )?;
    assert_eq!(desk.w.mesh.deliver(a, &entry)?, REFUSED_STATEMENT);
    assert!(desk.w.mesh.node(a)?.session(&session).is_some());
    Ok(())
}

#[test]
fn a_proof_does_not_serve_twice() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let home = desk.home();
    let removal = Desk::removal(session, &[])?;
    let first = desk.through(("tab", session), (home, None), removal, |_, _| {})?;
    let [a, ..] = desk.voters;
    assert_eq!(desk.w.mesh.deliver(a, &first)?, Verdict::Accepted);
    let myko_entry::Opened::Content(again) = first.open()? else {
        return Err("the content".into());
    };
    let second = desk.said_by("tab", home, Some(&first), &again)?;
    assert_eq!(desk.w.mesh.deliver(a, &second)?, UNPROVEN);
    Ok(())
}

#[test]
fn a_proof_page_is_on_a_node_of_the_owner_with_that_role() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, _, without] = desk.voters;
    let home = desk.home();
    for host in [without, desk.edge] {
        desk.proofs[0] = desk.a_page(0, host, true)?;
        let entry = desk.through(
            ("tab", session),
            (home, None),
            Desk::removal(session, &[])?,
            |_, _| {},
        )?;
        let node = desk.w.mesh.clone_machine(a)?;
        assert_eq!(desk.w.mesh.deliver(node, &entry)?, UNPROVEN);
    }
    // The right node, with a page for sessions. Its provider's client asks
    // for the person less often.
    desk.proofs[0] = desk.a_page(0, a, false)?;
    let entry = desk.through(
        ("tab", session),
        (home, None),
        Desk::removal(session, &[])?,
        |_, said| said.client = "sessions".into(),
    )?;
    assert_eq!(desk.w.mesh.deliver(a, &entry)?, UNPROVEN);
    Ok(())
}

#[test]
fn a_person_says_in_a_session_only_what_is_theirs_to_say() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, ..] = desk.voters;
    // The person proves it, and grants are the owner's.
    let grant = Statement::Grant(Grant {
        holder: Holder::Principal(desk.person),
        access: Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let entry = desk.through(("tab", session), (project, None), grant.clone(), |_, _| {})?;
    assert_eq!(desk.w.mesh.deliver(a, &entry)?, REFUSED_STATEMENT);
    let login = Statement::Login(Login {
        principal: desk.person,
        issuer: "https://three.example".into(),
        subject: "3".into(),
    });
    let entry = desk.through(("tab", session), (home, None), login, |_, _| {})?;
    assert_eq!(desk.w.mesh.deliver(a, &entry)?, REFUSED_STATEMENT);
    // Under a root that the session does not reach.
    let (theirs, _) = desk.w.mesh.found_thing(a, desk.w.owner, &note())?;
    let entry = desk.through(
        ("tab", session),
        (Root::Thing(theirs), None),
        grant,
        |_, _| {},
    )?;
    assert_eq!(
        desk.w.mesh.deliver(a, &entry)?,
        Verdict::Refused(Refusal::OutsideSessionRights)
    );
    Ok(())
}

#[test]
fn a_control_change_needs_a_proof_though_the_person_owns_the_root() -> Outcome {
    let mut desk = Desk::new()?;
    // The owner signs in like anybody else.
    desk.login[0] = desk.account(0, desk.w.owner, "the owner")?;
    let mut session = desk.signed_in(desk.terms("tab"))?;
    let mut said = desk.said("sessions", session.terms.nonce().to_string());
    said.subject = "the owner".into();
    session.token = desk.providers[0].issue(0, said)?;
    let entry = desk.state_at(desk.edge, desk.home(), Statement::Session(session))?;
    let [a, ..] = desk.voters;
    desk.hear(&entry, &[a])?;
    let mut change = desk.change("tab", entry.header().id(), "one")?;
    change.made_for = desk.w.owner;
    change.by = ActsBy::Session {
        session: entry.header().id(),
        grant: None,
        proof: None,
    };
    let mut control = change.clone();
    control.ty = TypeName::new(CONTROL, "Later", 1);
    let project = desk.w.project;
    let control = desk.said_by("tab", project, None, &Content::Change(Box::new(control)))?;
    assert_eq!(desk.w.mesh.deliver(a, &control)?, UNPROVEN);
    let [_, b, _] = desk.voters;
    desk.hear(&entry, &[b])?;
    let plain = desk.said_by("tab", project, None, &Content::Change(Box::new(change)))?;
    assert_eq!(desk.w.mesh.deliver(b, &plain)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_provider_that_changes_its_keys_ends_no_session_and_old_keys_begin_none() -> Outcome {
    let mut desk = Desk::new()?;
    // Keys known until ten seconds from now, and the provider's next key.
    let old = desk.issuer_keys(0, 0, NOW + 10_000)?;
    let withdrawn = Desk::removal(desk.keys[0], &[])?;
    desk.state(desk.home(), withdrawn)?;
    desk.keys[0] = old;
    let session = desk.session("tab")?;
    let edge = desk.edge;
    let owner = desk.w.owner;
    let start = |desk: &mut Desk, key: usize| -> Outcome<Result<Session, NotBegun>> {
        let now = desk.w.mesh.now();
        let terms = SessionTerms::new(
            desk.page[0],
            browser("next").public(),
            desk.terms("next").rights().to_vec(),
            WallTime(now.0 + 1000),
        );
        let said = desk.said("sessions", terms.nonce().to_string());
        let token = desk.providers[0].issue(key, said)?;
        let node = desk.w.mesh.node(edge)?;
        Ok(begin(
            node.sign_ins(&owner),
            &node.id(),
            (terms, token),
            now,
            SLACK,
        ))
    };
    assert_eq!(start(&mut desk, 0)?.map(|session| session.keys), Ok(old));
    let unknown = Err(NotBegun::Token(BadToken::UnknownKey));
    assert_eq!(start(&mut desk, 1)?, unknown);
    let new = desk.issuer_keys(0, 1, NOW + 1_000_000)?;
    assert_eq!(start(&mut desk, 1)?.map(|session| session.keys), Ok(new));

    // Later the old keys are too old, for the edge and for every receiver.
    desk.w.mesh.set_now(NOW + 11_000);
    assert_eq!(start(&mut desk, 0)?, unknown);
    let late = desk.signed_in(desk.terms("late"))?;
    let verdict = desk.judged(edge, late)?;
    assert_eq!(verdict, not_signed_in(BadToken::StaleKeys));
    // A session from before stands on.
    let [a, ..] = desk.voters;
    assert!(desk.w.mesh.node(a)?.session(&session).is_some());
    Ok(())
}

#[test]
fn a_person_is_the_same_person_through_two_providers() -> Outcome {
    let mut desk = Desk::new()?;
    let first = desk.session("tab")?;
    let terms = desk.terms("second");
    let terms = SessionTerms::new(
        desk.page[1],
        terms.key,
        terms.rights().to_vec(),
        terms.not_after,
    );
    let said = desk.said("sessions", terms.nonce().to_string());
    let token = desk.providers[1].issue(0, said)?;
    let node = desk.w.mesh.node(desk.edge)?;
    let session = begin(
        node.sign_ins(&desk.w.owner),
        &node.id(),
        (terms, token),
        desk.w.mesh.now(),
        SLACK,
    )?;
    let home = desk.home();
    let entry = desk.state_at(desk.edge, home, Statement::Session(session))?;
    desk.hear(&entry, &desk.everybody())?;
    let [a, ..] = desk.voters;
    for id in [first, entry.header().id()] {
        let node = desk.w.mesh.node(a)?;
        assert_eq!(node.session(&id).map(|(_, who)| who), Some(desk.person));
    }
    let write = desk.write("second", entry.header().id(), None, "one")?;
    desk.hear(&write, &desk.everybody())?;
    Ok(())
}

#[test]
fn an_account_that_passes_to_somebody_else_lets_nobody_in_until_the_owner_says_whose() -> Outcome {
    let mut desk = Desk::new()?;
    let old = desk.session("tab")?;
    let edge = desk.edge;
    let owner = desk.w.owner;
    let start = |desk: &mut Desk| -> Outcome<Result<Session, NotBegun>> {
        let terms = desk.terms("next");
        let said = desk.said("sessions", terms.nonce().to_string());
        let token = desk.providers[0].issue(0, said)?;
        let node = desk.w.mesh.node(edge)?;
        let now = desk.w.mesh.now();
        Ok(begin(
            node.sign_ins(&owner),
            &node.id(),
            (terms, token),
            now,
            SLACK,
        ))
    };
    let next = desk.account(0, owner, ACCOUNT)?;
    assert_eq!(start(&mut desk)?, Err(NotBegun::SeveralByIt));
    let withdrawn = Desk::removal(desk.login[0], &[])?;
    desk.state(desk.home(), withdrawn)?;
    assert!(desk.w.mesh.node(edge)?.session(&old).is_none());
    assert_eq!(start(&mut desk)?.map(|session| session.login), Ok(next));
    let withdrawn = Desk::removal(next, &[])?;
    desk.state(desk.home(), withdrawn)?;
    assert!(matches!(
        start(&mut desk)?,
        Err(NotBegun::NobodyByIt { .. })
    ));
    Ok(())
}

#[test]
fn an_edge_begins_only_what_is_in_time_and_on_its_own_page() -> Outcome {
    let mut desk = Desk::new()?;
    let owner = desk.w.owner;
    let start = |desk: &mut Desk, at: Who, issued: u64, now: u64, end: u64| -> Outcome<_> {
        let terms = SessionTerms::new(
            desk.page[0],
            browser("tab").public(),
            desk.terms("tab").rights().to_vec(),
            WallTime(end),
        );
        let mut said = desk.said("sessions", terms.nonce().to_string());
        said.issued = WallTime(issued);
        let token = desk.providers[0].issue(0, said)?;
        let node = desk.w.mesh.node(at)?;
        Ok(begin(
            node.sign_ins(&owner),
            &node.id(),
            (terms, token),
            WallTime(now),
            SLACK,
        )
        .map(|_| ()))
    };
    let edge = desk.edge;
    let [a, ..] = desk.voters;
    // A token of the test provider is good for 300 seconds.
    let old = NOW + 301_000;
    for (at, issued, now, end, expected) in [
        (edge, NOW, NOW, NOW + LONGEST, Ok(())),
        (a, NOW, NOW, NOW + LONGEST, Err(NotBegun::NoPage)),
        (edge, NOW, NOW, NOW + LONGEST + 1, Err(NotBegun::TooLong)),
        (edge, NOW, NOW, NOW - 1, Err(NotBegun::TooLong)),
        (edge, NOW, old, old + 1, Err(NotBegun::TooLong)),
        (edge, NOW, old + 1, old + 2, Err(NotBegun::OutOfTime)),
        (edge, NOW + 1000, NOW, NOW + 10, Ok(())),
        (edge, NOW + 2000, NOW, NOW + 10, Err(NotBegun::OutOfTime)),
        (edge, NOW, 1_000_001, 1_000_002, Err(NotBegun::NoKeys)),
    ] {
        assert_eq!(start(&mut desk, at, issued, now, end)?, expected);
    }
    Ok(())
}

#[test]
fn a_copied_request_is_worth_nothing_again_elsewhere_or_after_the_end() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, b, _] = desk.voters;
    let welcome = |desk: &Desk, at, challenge| -> Outcome<Welcome> {
        Ok(Welcome {
            node: desk.w.mesh.node(at)?.id(),
            challenge: [challenge; 32],
        })
    };
    let here = welcome(&desk, a, 1)?;
    let mut page = Page::new(here.clone());
    let mut connection = Connection::new(here);
    let ask = Says::Ask {
        session,
        body: b"read".to_vec(),
    };
    let mut say = |name: &str| {
        let message = page.say(&ask);
        message.signed(&browser(name).sign(message.signing_bytes()))
    };
    let first = say("tab");
    let hear = |desk: &Desk, connection: &mut Connection, bytes: &[u8]| -> Outcome<_> {
        let node = desk.w.mesh.node(a)?;
        Ok(connection.hear(bytes, |id| node.session(id).map(|(terms, _)| terms.key)))
    };
    assert_eq!(hear(&desk, &mut connection, &first)?, Ok(ask.clone()));
    assert_eq!(
        hear(&desk, &mut connection, &first)?,
        Err(Unheard::Repeated)
    );
    for other in [welcome(&desk, a, 2)?, welcome(&desk, b, 1)?] {
        assert_eq!(
            hear(&desk, &mut Connection::new(other), &first)?,
            Err(Unheard::Elsewhere)
        );
    }
    let by_another = say("other");
    assert_eq!(
        hear(&desk, &mut connection, &by_another)?,
        Err(Unheard::Signature)
    );
    // A message not heard uses up no number.
    let third = say("tab");
    let at = third
        .windows(4)
        .position(|bytes| bytes == b"read")
        .ok_or("the request")?;
    let mut altered = third.clone();
    altered.splice(at..at + 4, *b"lead");
    assert_eq!(
        hear(&desk, &mut connection, &altered)?,
        Err(Unheard::Signature)
    );
    assert_eq!(hear(&desk, &mut connection, &third)?, Ok(ask.clone()));
    desk.w.mesh.set_now(NOW + 50_001);
    desk.w.mesh.expire(a)?;
    let late = say("tab");
    assert_eq!(
        hear(&desk, &mut connection, &late)?,
        Err(Unheard::NoSession)
    );
    Ok(())
}

#[test]
fn the_key_in_the_terms_signs_their_beginning() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.signed_in(desk.terms("tab"))?;
    let welcome = Welcome {
        node: desk.w.mesh.node(desk.edge)?.id(),
        challenge: [1; 32],
    };
    let mut page = Page::new(welcome.clone());
    let mut connection = Connection::new(welcome);
    let start = Says::Begin {
        terms: session.terms,
        token: session.token,
    };
    // Whoever copied the token has no key to begin with.
    for (name, expected) in [
        ("other", Err(Unheard::Signature)),
        ("tab", Ok(start.clone())),
    ] {
        let message = page.say(&start);
        let bytes = message.signed(&browser(name).sign(message.signing_bytes()));
        assert_eq!(connection.hear(&bytes, |_| None), expected);
    }
    Ok(())
}

#[test]
fn a_page_without_a_key_reads_on_the_one_connection_it_signed_in_for() -> Outcome {
    let mut desk = Desk::new()?;
    let welcome = |desk: &Desk, challenge| -> Outcome<Welcome> {
        Ok(Welcome {
            node: desk.w.mesh.node(desk.edge)?.id(),
            challenge: [challenge; 32],
        })
    };
    let (here, elsewhere) = (welcome(&desk, 1)?, welcome(&desk, 2)?);
    let page = desk.page[0];
    let said = desk.said("sessions", here.nonce(&page).to_string());
    let token = desk.providers[0].issue(0, said)?;
    let node = desk.w.mesh.node(desk.edge)?;
    let now = desk.w.mesh.now();
    let read = |welcome: &Welcome| {
        read_only(
            node.sign_ins(&desk.w.owner),
            welcome,
            &page,
            &token,
            now,
            SLACK,
        )
    };
    let reading = read(&here)?;
    assert_eq!(reading.person, desk.person);
    assert_eq!(reading.until, WallTime(NOW + LONGEST));
    assert_eq!(read(&elsewhere), Err(NotBegun::Token(BadToken::Nonce)));
    // The same token begins no session either.
    let session = Session {
        terms: desk.terms("tab"),
        login: desk.login[0],
        keys: desk.keys[0],
        token,
    };
    assert_eq!(
        desk.judged(desk.edge, session)?,
        not_signed_in(BadToken::Nonce)
    );
    Ok(())
}

#[test]
fn a_token_is_read_only_in_the_one_form_a_provider_must_offer() -> Outcome {
    let issuer: Arc<str> = "https://one.example".into();
    let end = WallTime(1_000_000);
    let one = IssuerKeys::new(Arc::clone(&issuer), vec![Provider::key(0)?], end).ok_or("a key")?;
    let two = IssuerKeys::new(
        Arc::clone(&issuer),
        vec![Provider::key(0)?, Provider::key(1)?],
        end,
    )
    .ok_or("two keys")?;
    let head = json!({"alg": "RS256", "kid": "key-0"});
    let claims = json!({
        "iss": *issuer, "sub": "1", "aud": "page", "nonce": "n", "iat": 100, "exp": 400,
    });
    let with = |name: &str, value: serde_json::Value| {
        let mut claims = claims.clone();
        if let Some(claims) = claims.as_object_mut() {
            claims.insert(name.to_owned(), value);
        }
        claims
    };
    let good = Provider::sign(0, &head, &claims)?;
    assert!(check(&good, &one, "page", "n").is_ok());
    let sole = Provider::sign(0, &head, &with("aud", json!(["page"])))?;
    assert!(check(&sole, &one, "page", "n").is_ok());

    for (claims, bad) in [
        (with("iss", json!("https://two.example")), BadToken::Issuer),
        (with("aud", json!("other")), BadToken::Client),
        (with("aud", json!(["page", "other"])), BadToken::Client),
        (with("azp", json!("other")), BadToken::Client),
        (with("nonce", json!("m")), BadToken::Nonce),
        (with("nonce", json!(null)), BadToken::Nonce),
        (with("iat", json!(1001)), BadToken::StaleKeys),
        (with("sub", json!(null)), BadToken::Form),
    ] {
        let token = Provider::sign(0, &head, &claims)?;
        assert_eq!(check(&token, &one, "page", "n"), Err(bad), "{claims}");
    }
    for (head, held, bad) in [
        (json!({"alg": "none"}), &one, BadToken::Algorithm),
        (
            json!({"alg": "HS256", "kid": "key-0"}),
            &one,
            BadToken::Algorithm,
        ),
        (
            json!({"alg": "RS256", "kid": "key-0", "crit": ["b64"]}),
            &one,
            BadToken::Algorithm,
        ),
        (json!({"alg": "RS256"}), &two, BadToken::UnknownKey),
        (
            json!({"alg": "RS256", "kid": "key-2"}),
            &two,
            BadToken::UnknownKey,
        ),
        // Signed with key 0, naming key 1.
        (
            json!({"alg": "RS256", "kid": "key-1"}),
            &two,
            BadToken::Signature,
        ),
    ] {
        let token = Provider::sign(0, &head, &claims)?;
        assert_eq!(check(&token, held, "page", "n"), Err(bad), "{head}");
    }
    // Another payload under a good signature.
    let other = Provider::sign(0, &head, &with("sub", json!("2")))?;
    let (body, _) = other.rsplit_once('.').ok_or("three parts")?;
    let (_, signature) = good.rsplit_once('.').ok_or("three parts")?;
    let mixed = format!("{body}.{signature}");
    assert_eq!(check(&mixed, &one, "page", "n"), Err(BadToken::Signature));
    // A good signature with a key of 1024 bits.
    let short = IssuerKeys::new(issuer, vec![Provider::key(3)?], end).ok_or("a key")?;
    let token = Provider::sign(3, &json!({"alg": "RS256"}), &claims)?;
    assert_eq!(
        check(&token, &short, "page", "n"),
        Err(BadToken::UnusableKey)
    );
    Ok(())
}

#[test]
fn a_receipt_does_not_carry_a_write_past_the_end_of_its_session() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, b, _] = desk.voters;
    let write = desk.write("tab", session, None, "one")?;
    desk.hear(&write, &[a, b])?;
    let receipt = Receipt::new(
        desk.w.owner,
        myko_entry::ListVersion::FIRST,
        desk.w.mesh.node(a)?.id(),
        vec![head_of(&write)?],
        WallTime(NOW + 50_001),
    )
    .ok_or("a receipt")?;
    let receipt = desk
        .w
        .mesh
        .forge_content(a, desk.w.project, &Content::Receipt(receipt))?;
    // By the clock of the node the session holds. The receipt says when the
    // write was first seen, and that is after the end.
    desk.hear(&receipt, &[b])?;
    assert!(matches!(
        desk.verdict(b, &write)?,
        Verdict::NotInForce(Lapse::Expired { .. })
    ));
    Ok(())
}

/// Anybody can found a principal and state under it that an account of their
/// own is the owner's.
#[test]
fn a_session_under_another_principal_is_worth_nothing_here() -> Outcome {
    let mut desk = Desk::new()?;
    let (device, person, owner) = (desk.device, desk.person, desk.w.owner);
    let theirs = Root::Principal(person);
    let issuer = desk.issuer(0)?;
    let node = desk.w.mesh.node(device)?.id();
    let keys = IssuerKeys::new(
        Arc::clone(&issuer),
        vec![Provider::key(0)?],
        WallTime(1_000_000),
    )
    .ok_or("one key")?;
    let mut stated = Vec::new();
    for statement in [
        Statement::Login(Login {
            principal: owner,
            issuer: Arc::clone(&issuer),
            subject: ACCOUNT.into(),
        }),
        Statement::IssuerKeys(keys),
        Statement::SignInPage(SignInPage {
            node,
            issuer,
            client: "sessions".into(),
            signs_in_for: SignsInFor::Sessions {
                longest: Millis(LONGEST),
            },
        }),
    ] {
        stated.push(desk.state_at(device, theirs, statement)?);
    }
    let [login, keys, page] = stated.as_slice() else {
        return Err("three statements".into());
    };
    desk.login[0] = login.header().id();
    desk.keys[0] = keys.header().id();
    desk.page[0] = page.header().id();
    let session = desk.signed_in(desk.terms("tab"))?;
    let session = desk.state_at(device, theirs, Statement::Session(session))?;
    let [a, ..] = desk.voters;
    for entry in stated.iter().chain([&session]) {
        desk.hear(entry, &[a])?;
    }
    let mut change = desk.change("tab", session.header().id(), "one")?;
    change.made_for = owner;
    change.by = ActsBy::Session {
        session: session.header().id(),
        grant: None,
        proof: None,
    };
    let write = desk.said_by(
        "tab",
        desk.w.project,
        None,
        &Content::Change(Box::new(change)),
    )?;
    let verdict = desk.w.mesh.deliver(a, &write)?;
    assert_eq!(verdict, Verdict::Refused(Refusal::NotAStatement));
    Ok(())
}

#[test]
fn a_change_in_a_session_names_the_browser_and_its_person() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, ..] = desk.voters;
    let project = desk.w.project;
    let edge = desk.w.mesh.node(desk.edge)?.id();
    let owner = desk.w.owner;
    let all = Statement::Grant(Grant {
        holder: Holder::Principal(owner),
        access: Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let owners = desk.state(project, all)?;
    let mut by_edge = desk.change("tab", session, "one")?;
    by_edge.writer = edge;
    let mut for_owner = desk.change("tab", session, "one")?;
    for_owner.made_for = owner;
    for_owner.by = ActsBy::Session {
        session,
        grant: Some(owners),
        proof: None,
    };
    for change in [by_edge, for_owner] {
        let entry = desk.said_by("tab", project, None, &Content::Change(Box::new(change)))?;
        let node = desk.w.mesh.clone_machine(a)?;
        assert_eq!(
            desk.w.mesh.deliver(node, &entry)?,
            Verdict::Refused(Refusal::NotTheStatedActor)
        );
    }
    Ok(())
}

/// The session says whose the chain is, so a holder checks its second entry
/// before the first arrives. What no session allows is refused then.
#[test]
fn a_session_opens_the_chains_of_its_key() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, b, _] = desk.voters;
    let first = desk.write("tab", session, None, "one")?;
    let second = desk.write("tab", session, Some(&first), "two")?;
    assert!(matches!(
        desk.w.mesh.deliver(a, &second)?,
        Verdict::Pending(_)
    ));
    desk.hear(&first, &[a])?;
    assert_eq!(desk.verdict(a, &second)?, Verdict::Accepted);

    let mut change = desk.change("tab", session, "two")?;
    change.ty = TypeName::new(&note().package, "Task", 1);
    let project = desk.w.project;
    let beyond = desk.said_by(
        "tab",
        project,
        Some(&first),
        &Content::Change(Box::new(change)),
    )?;
    assert_eq!(
        desk.w.mesh.deliver(b, &beyond)?,
        Verdict::Refused(Refusal::OutsideSessionRights)
    );
    Ok(())
}

#[test]
fn a_session_whose_key_signed_two_things_in_one_place_holds_no_more() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let home = desk.home();
    let [a, ..] = desk.voters;
    // A copy of the key and the browser each say something first. Neither
    // carries a good proof, and the fork shows all the same.
    for last in [desk.login[0], desk.page[0]] {
        assert!(desk.w.mesh.node(a)?.session(&session).is_some());
        let removal = Desk::removal(last, &[])?;
        let entry = desk.through(("tab", session), (home, None), removal, |_, said| {
            said.person_seen = None;
        })?;
        desk.w.mesh.deliver(a, &entry)?;
    }
    assert!(desk.w.mesh.node(a)?.session(&session).is_none());
    Ok(())
}
