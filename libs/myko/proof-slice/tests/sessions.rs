//! What a session is worth, who ends it, and what each node sees of that.
//! One test for each rule, with the statements made by hand so that each
//! differs from a good one in one thing.

#![allow(clippy::panic_in_result_fn)]

use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use myko_entry::{
    Access, ActsBy, Began, CONTROL, ChainId, Commands, Content, Delivery, Durable, Edit, Entry,
    EntryId, FieldEdit, FieldEdits, Finish, FinishedTransactions, Grant, Group, Holder, IssuerKeys,
    Keypair, ListVersion, Login, Message, Millis, Motion, NodeId, Opened, Payload, Place, Placed,
    PrincipalId, ProofAccepted, Receipt, RecordVersion, Removal, Removed, Right, Roles, Root,
    Scope, Seen, Session, SessionTerms, SignIn, SignInPage, Signer as _, Signs, SignsInFor,
    Statement, Through, TypeName, Unverified, WallTime,
};
use myko_journal::Journal as _;
use myko_node::{
    Awaiting, Draft, Lapse, Outcome as Decided, Refusal, Shown, StoppedBy, Verdict, WriteError,
    standing,
};
use myko_proof_slice::{
    EVERY_ROLE, Outcome, Who, World, head_of, note,
    plain::{Plain, plain_with},
    provider::{Provider, Said},
    relaxed,
};
use myko_sign_in::{
    talk::{Connection, NotBegun, Page, Said as Says, Unheard, Welcome, begin, read_only},
    token::{BadToken, check, unexpected_claim},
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
        Self::with(Signs::Votes)
    }

    /// A desk where the third node signs this much.
    fn with(signs: Signs) -> Outcome<Self> {
        let third = Roles {
            hosts_proof_page: false,
            signs,
        };
        let (mut w, voters) = World::with([("a", EVERY_ROLE), ("b", EVERY_ROLE), ("c", third)])?;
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
            (self.page[0], self.login[0]),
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
            mail: None,
        }
    }

    fn signed_in(&mut self, terms: SessionTerms) -> Outcome<Session> {
        let said = self.said("sessions", terms.nonce().to_string());
        Ok(Session {
            token: self.providers[0].issue(0, said)?,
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

    /// The entry of `by`'s that follows `last`, without any checks.
    fn forged_next(&self, by: Who, last: &Entry, statement: Statement) -> Outcome<Entry> {
        let after = myko_entry::Link::after(&head_of(last)?).ok_or("a full chain")?;
        let content = Content::Statement(Box::new(statement));
        self.w.mesh.forge_at(by, Place::Next(after), &content)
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
            (&self.proofs[0], &self.login[0]),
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

    /// A voter's acceptance of the proof in `entry`, which every voter holds
    /// from now on.
    fn accept(&mut self, by: Who, entry: &Entry) -> Outcome<Entry> {
        self.w.mesh.deliver(by, entry)?;
        let id = entry.header().id();
        let accepted = self.w.mesh.node_mut(by)?.accept_proof(&id)?;
        self.hear(&accepted, &self.voters.clone())?;
        Ok(accepted)
    }

    /// Why the voter `by` does not accept the proof in `entry`.
    fn unaccepted(&mut self, by: Who, entry: &Entry) -> Outcome<Refusal> {
        self.w.mesh.deliver(by, entry)?;
        let id = entry.header().id();
        match self.w.mesh.node_mut(by)?.accept_proof(&id) {
            Err(WriteError::NotAccepted(Verdict::Refused(refusal))) => Ok(refusal),
            other => Err(format!("not a refusal: {other:?}").into()),
        }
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
            .standing_of(&entry.header().id())?
            .ok_or("the node does not keep the entry")?
            .verdict)
    }
}

const REFUSED_STATEMENT: Verdict = Verdict::Refused(Refusal::NotTheirStatement);
const UNPROVEN: Verdict = Verdict::Refused(Refusal::NoFreshProof);

const fn awaits_a_voter(entry: &Entry) -> Verdict {
    Verdict::Pending(Awaiting::ProofAcceptance(entry.header().id()))
}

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
    terms = SessionTerms::new(
        (terms.page, terms.login),
        key,
        terms.rights().to_vec(),
        terms.not_after,
    );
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
    let page = (good.terms.page, good.terms.login);
    let (key, end) = (good.terms.key, good.terms.not_after);
    // The edge's own key, one right more, and a later end.
    let edge_key = desk.w.mesh.key(edge)?.public();
    for terms in [
        SessionTerms::new(page, edge_key, rights.clone(), end),
        SessionTerms::new(page, key, more, end),
        SessionTerms::new(page, key, rights.clone(), WallTime(end.0 + 1)),
        SessionTerms::new((desk.page[0], desk.login[1]), key, rights.clone(), end),
        SessionTerms::new((desk.page[1], page.1), key, rights.clone(), end),
    ] {
        let elsewhere = terms.page != page.0;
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
    // A login at the other provider, where the account has the same name.
    let elsewhere = SessionTerms::new((page.0, desk.login[1]), key, rights.clone(), end);
    let elsewhere = desk.signed_in(elsewhere)?;
    let verdict = desk.judged(edge, elsewhere)?;
    assert_eq!(verdict, not_signed_in(BadToken::Account));
    // Another node than the page's, even a voter.
    let [_, voter, _] = desk.voters;
    assert_eq!(desk.judged(voter, good.clone())?, REFUSED_STATEMENT);
    // A page that signs people in for proofs begins no session.
    let terms = SessionTerms::new((desk.proofs[0], page.1), key, rights, end);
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
    assert!(desk.w.mesh.node(b)?.session(&session)?.is_none());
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
    let [a, b, c] = desk.voters;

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
        assert!(desk.w.mesh.node(a)?.session(&session)?.is_some());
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
    let proven = desk.through(("other-tab", elsewhere), (home, None), removal, |_, _| {})?;
    // The other key signed twice in one place, which only `a` heard of.
    desk.accept(c, &proven)?;
    enders.push(proven);
    let after = desk.write("tab", session, Some(&write), "two")?;
    for ender in enders {
        let node = desk.w.mesh.clone_machine(b)?;
        assert_eq!(desk.w.mesh.deliver(node, &after)?, Verdict::Accepted);
        assert_eq!(desk.w.mesh.deliver(node, &ender)?, Verdict::Accepted);
        assert!(desk.w.mesh.node(node)?.session(&session)?.is_none());
        assert_eq!(desk.verdict(node, &write)?, Verdict::Accepted);
        assert!(matches!(
            desk.verdict(node, &after)?,
            Verdict::NotInForce(Lapse::Removed { .. })
        ));
    }
    Ok(())
}

/// A node hears that somebody who may end the session said something, and not
/// what. A voter's receipt over the write settles it against all but the
/// owner's voters, as long as that voter had not heard the same.
#[test]
fn a_header_from_anybody_who_may_end_a_session_keeps_open_what_no_voter_confirmed() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let elsewhere = desk.session("other-tab")?;
    let write = desk.write("tab", session, None, "one")?;
    desk.hear(&write, &desk.everybody())?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, c] = desk.voters;
    let removal = Desk::removal(session, &[])?;
    let statement = Content::Statement(Box::new(removal.clone()));
    let said = [
        (desk.said_by("tab", home, None, &statement)?, false),
        (desk.forged(desk.edge, home, removal.clone())?, false),
        (desk.forged(c, home, removal.clone())?, true),
        (desk.forged(desk.device, home, removal.clone())?, false),
        (
            desk.through(("other-tab", elsewhere), (home, None), removal, |_, _| {})?,
            false,
        ),
    ];
    let is_sure = |desk: &Desk, at| -> Outcome<bool> {
        let id = write.header().id();
        let standing = desk.w.mesh.node(at)?.standing_of(&id)?.ok_or("the write")?;
        assert_eq!(standing.verdict, Verdict::Accepted);
        Ok(standing.is_settled())
    };
    let unaware = {
        let voter = desk.w.mesh.clone_machine(a)?;
        desk.w.mesh.receipt(voter, project)?
    };
    for (which, (entry, is_a_voters)) in said.iter().enumerate() {
        let node = desk.w.mesh.clone_machine(b)?;
        desk.hear(&unaware, &[node])?;
        assert!(is_sure(&desk, node)?);
        desk.w.mesh.deliver_header(node, entry)?;
        assert_eq!(is_sure(&desk, node)?, !is_a_voters, "ender {which}");

        // What another session says counts once a voter accepted the proof.
        let needs_a_voter = which == 4;
        for read in [false, true] {
            let voter = desk.w.mesh.clone_machine(a)?;
            if read {
                desk.w.mesh.deliver(voter, entry)?;
            } else {
                desk.w.mesh.deliver_header(voter, entry)?;
            }
            let receipt = desk.w.mesh.receipt(voter, project)?;
            let node = desk.w.mesh.clone_machine(b)?;
            desk.hear(&receipt, &[node])?;
            desk.w.mesh.deliver_header(node, entry)?;
            // A voter confirms until it learned of the end. It learns nothing
            // from a header, or from a statement that does not count yet.
            let is_confirmed = !read || needs_a_voter;
            let is_expected = is_confirmed && !is_a_voters;
            assert_eq!(is_sure(&desk, node)?, is_expected, "ender {which}, {read}");
            if needs_a_voter && read {
                let id = entry.header().id();
                let accepted = desk.w.mesh.node_mut(voter)?.accept_proof(&id)?;
                desk.hear(&accepted, &[node])?;
                assert!(is_sure(&desk, node)?);
                desk.w.mesh.deliver(node, entry)?;
                assert!(is_sure(&desk, node)?);
            }
        }
    }
    Ok(())
}

/// Each of these is one entry of somebody who may not cut what a voter
/// confirmed. None of them keeps such work open: the server where the session
/// began names an entry that nobody has, or one of another chain, or it has a
/// gap in its own chain, and
/// a stranger ends the session at a node that does not know the person.
#[test]
fn no_word_that_waits_for_good_opens_what_a_voter_confirmed() -> Outcome {
    type Says = fn(&Desk, EntryId, &Entry) -> Outcome<Entry>;
    let words: [Says; 4] = [
        |desk, session, write| {
            let mut nobodys = head_of(write)?;
            nobodys.number = nobodys.number.next().ok_or("a number")?;
            nobodys.entry = EntryId::parse(&format!("entry-blake3:{}", "0".repeat(64)))?;
            let removal = Removal::new(Removed::Statement(session), vec![nobodys]);
            let removal = Statement::Removal(removal.ok_or("one head")?);
            desk.forged(desk.edge, desk.home(), removal)
        },
        |desk, session, write| {
            let mut nowhere = head_of(write)?;
            nowhere.number = nowhere.number.next().ok_or("a number")?;
            nowhere.entry = session;
            let removal = Removal::new(Removed::Statement(session), vec![nowhere]);
            let removal = Statement::Removal(removal.ok_or("one head")?);
            desk.forged(desk.edge, desk.home(), removal)
        },
        |desk, session, _| {
            let out = Desk::removal(session, &[])?;
            let lost = desk.forged(desk.edge, desk.home(), a_grant_for(desk))?;
            desk.forged_next(desk.edge, &lost, out)
        },
        |desk, session, _| {
            let key = browser("a stranger");
            let place = Place::First {
                key: key.public(),
                opens: myko_entry::Opens::Under(desk.home()),
            };
            let out = Content::Statement(Box::new(Desk::removal(session, &[])?));
            desk.w.mesh.forge_with_key(&key, desk.edge, place, &out)
        },
    ];
    for (which, says) in words.into_iter().enumerate() {
        let mut desk = Desk::new()?;
        let session = desk.session("tab")?;
        let write = desk.write("tab", session, None, "one")?;
        let project = desk.w.project;
        let [a, b, _] = desk.voters;
        desk.hear(&write, &[a, b])?;
        let word = says(&desk, session, &write)?;
        let receipt = desk.w.mesh.receipt(a, project)?;
        // One node that never heard of the person's founding.
        let new = desk.w.mesh.start("new")?;
        desk.w.join(new)?;
        let records = desk.w.mesh.snapshot(b)?;
        for record in records.records() {
            let is_theirs =
                record.durable().header().founds() == Some(Root::Principal(desk.person));
            if let Delivery::Full(entry) = record.durable().delivery()
                && !is_theirs
            {
                desk.w.mesh.deliver(new, entry)?;
            }
        }
        for at in [b, new] {
            desk.hear(&receipt, &[at])?;
            let settled = |desk: &Desk| -> Outcome<bool> {
                let standing = desk.w.mesh.node(at)?.standing_of(&write.header().id());
                Ok(standing?.ok_or("the write")?.is_settled())
            };
            assert!(settled(&desk)?);
            desk.w.mesh.deliver(at, &word)?;
            assert!(settled(&desk)?, "word {which}");
        }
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

/// A session's id at the provider follows the person from page to page. It
/// cannot be hashed away afterward, because the provider signed it.
#[test]
fn a_token_with_a_hash_for_an_id_is_no_word_of_the_provider() -> Outcome {
    let mut desk = Desk::new()?;
    let home = desk.home();
    for (name, hashed) in [("tab", false), ("other-tab", true)] {
        let mut session = desk.signed_in(desk.terms(name))?;
        let claims = |sid: &str| {
            serde_json::json!({
                "iss": &*desk.providers[0].issuer,
                "sub": ACCOUNT,
                "aud": "sessions",
                "nonce": session.terms.nonce().to_string(),
                "iat": desk.w.mesh.now().0 / 1000,
                "exp": desk.w.mesh.now().0 / 1000 + 300,
                "sid": sid,
            })
        };
        let head = serde_json::json!({"alg": "RS256", "kid": "key-0"});
        let whole = Provider::sign(0, &head, &claims("0123456789"))?;
        let hash = blake3::hash(b"0123456789").to_hex().to_string();
        let other = Provider::sign(0, &head, &claims(&hash))?;
        let signature = whole.rsplit_once('.').ok_or("a signature")?.1;
        let (said, _) = other.rsplit_once('.').ok_or("a signature")?;
        session.token = if hashed {
            format!("{said}.{signature}").into()
        } else {
            Arc::clone(&whole)
        };
        let entry = desk.forged(desk.edge, home, Statement::Session(session))?;
        let verdict = desk.w.mesh.deliver(desk.voters[0], &entry)?;
        assert_eq!(verdict == Verdict::Accepted, !hashed, "{verdict:?}");
    }
    Ok(())
}

/// A server that serves the page holds the key too, when it wants. It keeps
/// the person's sign-out to itself and goes on writing. A voter of the owner
/// ends that, or the person from elsewhere, or the time.
#[test]
fn a_server_that_ignores_a_sign_out_writes_on_until_somebody_else_ends_it() -> Outcome {
    let mut desk = Desk::new()?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, c] = desk.voters;
    let session = desk.session("tab")?;
    let elsewhere = desk.session("other-tab")?;
    let first = desk.write("tab", session, None, "one")?;
    desk.hear(&first, &desk.everybody())?;
    let by_the_key = Content::Statement(Box::new(Desk::removal(session, &[&first])?));
    let signed_out = desk.said_by("tab", home, None, &by_the_key)?;
    assert_eq!(
        desk.w.mesh.deliver(desk.edge, &signed_out)?,
        Verdict::Accepted
    );
    assert!(desk.w.mesh.node(desk.edge)?.session(&session)?.is_none());

    // Its own node says that the session is over. The owner's nodes do not
    // hear of it, and nothing they hold shows that something is missing.
    let after = desk.write("tab", session, Some(&first), "two")?;
    for voter in desk.voters {
        assert_eq!(desk.w.mesh.deliver(voter, &after)?, Verdict::Accepted);
        assert!(desk.w.mesh.node(voter)?.session(&session)?.is_some());
    }

    let removal = Desk::removal(session, &[&first])?;
    let by_a_voter = desk.forged(a, home, removal.clone())?;
    let by_their_node = desk.forged(desk.device, home, removal.clone())?;
    let by_another_session =
        desk.through(("other-tab", elsewhere), (home, None), removal, |_, _| {})?;
    desk.accept(c, &by_another_session)?;
    let later = desk.write("tab", session, Some(&after), "three")?;
    let removed = |verdict| matches!(verdict, Verdict::NotInForce(Lapse::Removed { .. }));
    for ender in [by_a_voter, by_their_node, by_another_session, signed_out] {
        let node = desk.w.mesh.clone_machine(b)?;
        assert_eq!(desk.w.mesh.deliver(node, &ender)?, Verdict::Accepted);
        assert!(desk.w.mesh.node(node)?.session(&session)?.is_none());
        assert!(removed(desk.w.mesh.deliver(node, &later)?));
        assert!(removed(desk.verdict(node, &after)?));
        assert_eq!(desk.verdict(node, &first)?, Verdict::Accepted);
    }

    // Nobody says anything, and the time is over at every node by itself.
    let end = desk.terms("tab").not_after.0;
    desk.w.mesh.set_now(end);
    assert_eq!(desk.w.mesh.deliver(b, &later)?, Verdict::Accepted);
    desk.w.mesh.set_now(end + 1);
    desk.w.mesh.expire(b)?;
    assert!(desk.w.mesh.node(b)?.session(&session)?.is_none());
    let last = desk.write("tab", session, Some(&later), "four")?;
    assert!(matches!(
        desk.w.mesh.deliver(b, &last)?,
        Verdict::NotInForce(Lapse::Expired { .. })
    ));
    let receipt = desk.w.mesh.receipt(b, project)?;
    desk.w.mesh.deliver(a, &later)?;
    desk.w.mesh.deliver(a, &receipt)?;
    assert!(desk.w.mesh.node(a)?.session(&session)?.is_none());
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
        let two = desk.write("tab", session, Some(&write), "two")?;
        desk.hear(&two, &desk.everybody())?;
        let home = desk.home();
        desk.state(home, Desk::removal(under, &[&write])?)?;
        let [a, ..] = desk.voters;
        assert!(desk.w.mesh.node(a)?.session(&session)?.is_none());
        let ended = |verdict| matches!(verdict, Verdict::NotInForce(Lapse::Removed { .. }));
        // The write it held, and one that arrives later.
        assert!(ended(desk.verdict(a, &two)?));
        let three = desk.write("tab", session, Some(&two), "three")?;
        assert!(ended(desk.w.mesh.deliver(a, &three)?));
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
    assert_eq!(desk.w.mesh.deliver(a, &good)?, awaits_a_voter(&good));
    desk.accept(a, &good)?;
    assert_eq!(desk.verdict(a, &good)?, Verdict::Accepted);
    Ok(())
}

#[test]
fn a_proof_is_the_word_of_the_sessions_own_person() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let home = desk.home();
    // The owner signs in on the proof page, for a session of the person's.
    desk.login[0] = desk.account(0, desk.w.owner, "the owner")?;
    let entry = desk.through(
        ("tab", session),
        (home, None),
        Desk::removal(session, &[])?,
        |_, said| said.subject = "the owner".into(),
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
    let mut terms = desk.terms("their-tab");
    terms.login = login;
    let mut theirs = desk.signed_in(terms)?;
    let mut said = desk.said("sessions", theirs.terms.nonce().to_string());
    said.subject = "a stranger".into();
    theirs.token = desk.providers[0].issue(0, said)?;
    let home = desk.home();
    // They hold no grant, so an honest server gives them no session to write.
    let theirs = desk.forged(edge, home, Statement::Session(theirs))?;
    let [a, ..] = desk.voters;
    desk.hear(&theirs, &[a])?;
    desk.login[0] = login;
    let entry = desk.through(
        ("their-tab", theirs.header().id()),
        (home, None),
        Desk::removal(session, &[])?,
        |_, said| said.subject = "a stranger".into(),
    )?;
    assert_eq!(desk.w.mesh.deliver(a, &entry)?, REFUSED_STATEMENT);
    assert!(desk.w.mesh.node(a)?.session(&session)?.is_some());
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
    desk.accept(a, &first)?;
    assert_eq!(desk.verdict(a, &first)?, Verdict::Accepted);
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

/// Which commands of a node are stored in part, and which of its transactions
/// are at their end, only that node says. A browser that says it in the name of
/// the node is refused, and so is another node of the owner.
#[test]
fn a_browser_says_nothing_of_the_commands_of_a_node() -> Outcome {
    let mut desk = Desk::new()?;
    desk.session("tab")?;
    let (project, [a, b, _]) = (desk.w.project, desk.voters);
    let node = desk.w.mesh.node(a)?.id();
    let command = Group([7; 16]);
    let began = Began {
        command,
        name: "Write".into(),
        transaction: "t".into(),
        user: None,
        entries: Vec::new(),
    };
    let of_commands = |began, ended, seen| -> Outcome<Content> {
        let commands = Commands::new(node, began, ended, seen);
        Ok(Content::Commands(commands.ok_or("one command")?))
    };
    let finish = Finish {
        transaction: "t".into(),
        user: "ann".into(),
    };
    let finished = FinishedTransactions::new(node, vec![finish]).ok_or("one transaction")?;
    let said = [
        of_commands(vec![began], Vec::new(), Vec::new())?,
        of_commands(Vec::new(), vec![command], Vec::new())?,
        of_commands(Vec::new(), Vec::new(), vec![command])?,
        Content::FinishedTransactions(finished),
    ];
    // The node keeps none of them, so each takes the same place.
    let key = desk.w.mesh.node(b)?.key();
    let next = desk.w.mesh.next_place(b, &key, project)?;
    for content in said {
        let by_browser = desk.said_by("tab", project, None, &content)?;
        let by_other = desk.w.mesh.forge_at(b, next, &content)?;
        for (entry, key) in [
            (by_browser, browser("tab").public()),
            (by_other, desk.w.mesh.key(b)?.public()),
        ] {
            assert_eq!(
                desk.w.mesh.deliver(a, &entry)?,
                Verdict::Refused(Refusal::NotDesignated)
            );
            let records = desk.w.mesh.node(a)?.journal().records();
            let mut set: Vec<_> = records.map(|record| record.durable().clone()).collect();
            let whole = Unverified::from(Delivery::Full(entry.clone())).verify(&key);
            let Placed::Durable(whole) = whole.map_err(|bad| format!("{bad:?}"))?.placed() else {
                return Err("an entry in a chain".into());
            };
            set.push(whole);
            let plainly = plain_with(&set, desk.w.mesh.now(), &desk.providers);
            assert_eq!(plainly.get(&entry.header().id()), Some(&Plain::Refused));
        }
    }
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
    // Under a root the session does not list.
    let (theirs, _) = desk.w.mesh.found_thing(a, desk.w.owner, &note())?;
    let elsewhere = Content::Change(Box::new(control.clone()));
    let elsewhere = desk.said_by("tab", Root::Thing(theirs), None, &elsewhere)?;
    assert_eq!(
        desk.w.mesh.deliver(a, &elsewhere)?,
        Verdict::Refused(Refusal::OutsideSessionRights)
    );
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
            (desk.page[0], desk.login[0]),
            browser("next").public(),
            desk.terms("next").rights().to_vec(),
            WallTime(now.0 + 1000),
        );
        let said = desk.said("sessions", terms.nonce().to_string());
        let token = desk.providers[0].issue(key, said)?;
        let node = desk.w.mesh.node(edge)?;
        Ok(begin(
            node.sign_ins(&owner)?,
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
    assert!(desk.w.mesh.node(a)?.session(&session)?.is_some());
    Ok(())
}

#[test]
fn a_person_is_the_same_person_through_two_providers() -> Outcome {
    let mut desk = Desk::new()?;
    let first = desk.session("tab")?;
    let terms = desk.terms("second");
    let terms = SessionTerms::new(
        (desk.page[1], desk.login[1]),
        terms.key,
        terms.rights().to_vec(),
        terms.not_after,
    );
    let said = desk.said("sessions", terms.nonce().to_string());
    let token = desk.providers[1].issue(0, said)?;
    let node = desk.w.mesh.node(desk.edge)?;
    let session = begin(
        node.sign_ins(&desk.w.owner)?,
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
        assert_eq!(node.session(&id)?.map(|(_, who)| who), Some(desk.person));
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
            node.sign_ins(&owner)?,
            &node.id(),
            (terms, token),
            now,
            SLACK,
        ))
    };
    let next = desk.account(0, owner, ACCOUNT)?;
    assert_eq!(start(&mut desk)?, Err(NotBegun::SeveralByIt));
    let first = std::mem::replace(&mut desk.login[0], next);
    let withdrawn = Desk::removal(first, &[])?;
    desk.state(desk.home(), withdrawn)?;
    assert!(desk.w.mesh.node(edge)?.session(&old)?.is_none());
    assert_eq!(
        start(&mut desk)?.map(|session| session.terms.login),
        Ok(next)
    );
    // Terms for the login of the one before begin nothing.
    desk.login[0] = first;
    assert_eq!(start(&mut desk)?, Err(NotBegun::AnotherLogin));
    desk.login[0] = next;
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
            (desk.page[0], desk.login[0]),
            browser("tab").public(),
            desk.terms("tab").rights().to_vec(),
            WallTime(end),
        );
        let mut said = desk.said("sessions", terms.nonce().to_string());
        said.issued = WallTime(issued);
        let token = desk.providers[0].issue(0, said)?;
        let node = desk.w.mesh.node(at)?;
        Ok(begin(
            node.sign_ins(&owner)?,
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
        Ok(connection.hear(bytes, |id| {
            node.session(id).ok()?.map(|(terms, _)| terms.key)
        }))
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
    let sign_ins = node.sign_ins(&desk.w.owner)?;
    let read =
        |welcome: &Welcome| read_only(sign_ins.iter().copied(), welcome, &page, &token, now, SLACK);
    let reading = read(&here)?;
    assert_eq!(reading.person, desk.person);
    assert_eq!(reading.until, WallTime(NOW + LONGEST));
    assert_eq!(read(&elsewhere), Err(NotBegun::Token(BadToken::Nonce)));
    // The same token begins no session either.
    let session = Session {
        terms: desk.terms("tab"),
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
    let statement = session.header().id();
    assert_eq!(
        verdict,
        Verdict::Refused(Refusal::UnderAnotherRoot { statement })
    );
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
        assert!(desk.w.mesh.node(a)?.session(&session)?.is_some());
        let removal = Desk::removal(last, &[])?;
        let entry = desk.through(("tab", session), (home, None), removal, |_, said| {
            said.person_seen = None;
        })?;
        desk.w.mesh.deliver(a, &entry)?;
    }
    assert!(desk.w.mesh.node(a)?.session(&session)?.is_none());
    Ok(())
}

/// The session's key signs out, and then something else in the same place.
#[test]
fn a_sign_out_stands_though_the_key_forks_its_chain_there() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let home = desk.home();
    let write = desk.write("tab", session, None, "one")?;
    let out = Content::Statement(Box::new(Desk::removal(session, &[&write])?));
    let out = desk.said_by("tab", home, None, &out)?;
    let other = Content::Statement(Box::new(Desk::removal(desk.login[0], &[])?));
    let twin = desk.said_by("tab", home, None, &other)?;
    let after = desk.write("tab", session, Some(&write), "two")?;
    let [a, ..] = desk.voters;
    for order in [
        [&write, &out, &twin, &after],
        [&write, &after, &twin, &out],
        [&twin, &out, &after, &write],
    ] {
        let node = desk.w.mesh.clone_machine(a)?;
        for entry in order {
            desk.w.mesh.deliver(node, entry)?;
        }
        assert!(desk.w.mesh.node(node)?.session(&session)?.is_none());
        let stands = desk.verdict(node, &after)?;
        assert!(matches!(stands, Verdict::NotInForce(_)), "{stands:?}");
    }
    Ok(())
}

/// The edge states the terms and the token of an ended session again.
#[test]
fn an_ended_session_does_not_come_back_when_it_is_stated_again() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.signed_in(desk.terms("tab"))?;
    let (home, edge) = (desk.home(), desk.edge);
    let first = desk.state_at(edge, home, Statement::Session(session.clone()))?;
    let removal = Desk::removal(first.header().id(), &[])?;
    let [a, b, _] = desk.voters;
    desk.hear(&first, &[a, b])?;
    let ended = desk.state_at(a, home, removal)?;
    let again = desk.forged(edge, home, Statement::Session(session))?;
    let id = again.header().id();
    let write = desk.write("tab", id, None, "one")?;
    for order in [[&ended, &again, &write], [&again, &write, &ended]] {
        let node = desk.w.mesh.clone_machine(b)?;
        for entry in order {
            desk.w.mesh.deliver(node, entry)?;
        }
        assert!(desk.w.mesh.node(node)?.session(&id)?.is_none());
        let stands = desk.verdict(node, &write)?;
        assert!(matches!(stands, Verdict::NotInForce(_)), "{stands:?}");
    }
    Ok(())
}

/// The account passes to the owner, and the edge states the first person's
/// sign-in again beside the new login.
#[test]
fn a_sign_in_names_the_login_it_was_made_for() -> Outcome {
    let mut desk = Desk::new()?;
    let mut session = desk.signed_in(desk.terms("tab"))?;
    let edge = desk.edge;
    session.terms.login = desk.account(0, desk.w.owner, ACCOUNT)?;
    assert_eq!(desk.judged(edge, session)?, not_signed_in(BadToken::Nonce));
    Ok(())
}

/// The owner says that an account of its own provider is the lender's, and
/// lends itself the lender's node.
#[test]
fn an_owner_does_not_speak_for_another_principal() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let (home, owner) = (desk.home(), desk.w.owner);
    let lending = Statement::Lending(myko_entry::Lending {
        lender: desk.person,
        node: desk.w.mesh.node(desk.device)?.id(),
        borrower: owner,
        not_before: None,
        not_after: None,
    });
    let entry = desk.through(("tab", session), (home, None), lending, |_, _| {})?;
    let [a, ..] = desk.voters;
    // No voter of the lender signed it, so a node does not even keep it.
    let lender = Root::Principal(desk.person);
    assert_eq!(desk.w.mesh.deliver(a, &entry)?, Verdict::NotCopied(lender));
    // One that a walk gave it to refuses it.
    let mut set: Vec<_> = desk
        .w
        .mesh
        .node(a)?
        .journal()
        .records()
        .map(|record| record.durable().clone())
        .collect();
    let whole = Unverified::from(Delivery::Full(entry.clone()));
    let whole = whole.verify(&browser("tab").public());
    let Placed::Durable(whole) = whole.map_err(|bad| format!("{bad:?}"))?.placed() else {
        return Err("an entry in a chain".into());
    };
    set.push(whole);
    let said = standing(&set, desk.w.mesh.now());
    let said = said.get(&entry.header().id()).ok_or("the entry")?;
    assert_eq!(said.verdict, REFUSED_STATEMENT);
    Ok(())
}

/// The owner withdrew the session, the login and the provider's keys. Later
/// somebody with the old key of the provider dates a token before that.
#[test]
fn a_proof_dated_before_a_withdrawal_states_nothing_after_it() -> Outcome {
    let mut desk = Desk::new()?;
    desk.login[0] = desk.account(0, desk.w.owner, "the owner")?;
    let terms = desk.terms("tab");
    let mut said = desk.said("sessions", terms.nonce().to_string());
    said.subject = "the owner".into();
    let session = Session {
        token: desk.providers[0].issue(0, said)?,
        keys: desk.keys[0],
        terms,
    };
    let (home, project) = (desk.home(), desk.w.project);
    let session = desk.state_at(desk.edge, home, Statement::Session(session))?;
    desk.hear(&session, &desk.everybody())?;
    let session = session.header().id();
    for gone in [session, desk.login[0], desk.keys[0]] {
        desk.state(home, Desk::removal(gone, &[])?)?;
    }
    desk.w.mesh.set_now(NOW + 31_536_000_000);
    let grant = Statement::Grant(Grant {
        holder: Holder::Principal(desk.person),
        access: Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let entry = desk.through(("tab", session), (project, None), grant, |_, said| {
        said.subject = "the owner".into();
        said.issued = WallTime(NOW);
        said.person_seen = Some(WallTime(NOW));
    })?;
    let [a, ..] = desk.voters;
    let verdict = desk.w.mesh.deliver(a, &entry)?;
    assert_ne!(verdict, Verdict::Accepted);
    Ok(())
}

const fn a_grant_for(desk: &Desk) -> Statement {
    Statement::Grant(Grant {
        holder: Holder::Principal(desk.person),
        access: Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    })
}

/// A session of the owner itself, so it may state what the owner may.
fn owners_session(desk: &mut Desk, name: &str) -> Outcome<EntryId> {
    desk.login[0] = desk.account(0, desk.w.owner, "the owner")?;
    let terms = desk.terms(name);
    let mut said = desk.said("sessions", terms.nonce().to_string());
    said.subject = "the owner".into();
    let session = Session {
        token: desk.providers[0].issue(0, said)?,
        keys: desk.keys[0],
        terms,
    };
    let entry = desk.state_at(desk.edge, desk.home(), Statement::Session(session))?;
    desk.hear(&entry, &desk.everybody())?;
    Ok(entry.header().id())
}

/// A grant that the owner states in `session`, with the provider's word that
/// `spoil` may change.
fn proven_grant(
    desk: &mut Desk,
    session: (&str, EntryId),
    spoil: impl FnOnce(&mut Said),
) -> Outcome<Entry> {
    let grant = a_grant_for(desk);
    let project = desk.w.project;
    desk.through(session, (project, None), grant, |_, said| {
        said.subject = "the owner".into();
        spoil(said);
    })
}

#[test]
fn a_voter_accepts_a_proof_only_while_it_is_fresh_by_its_own_clock() -> Outcome {
    let mut desk = Desk::new()?;
    let session = ("tab", owners_session(&mut desk, "tab")?);
    let entry = proven_grant(&mut desk, session, |_| {})?;
    let [a, ..] = desk.voters;
    // The person was last asked at NOW. The limit runs both ways.
    for (now, fresh) in [
        (NOW + WITHIN, true),
        (NOW + WITHIN + 1, false),
        (NOW - WITHIN, true),
        (NOW - WITHIN - 1, false),
    ] {
        desk.w.mesh.set_now(now);
        let node = desk.w.mesh.clone_machine(a)?;
        assert_eq!(desk.w.mesh.deliver(node, &entry)?, awaits_a_voter(&entry));
        if fresh {
            desk.w
                .mesh
                .node_mut(node)?
                .accept_proof(&entry.header().id())?;
            assert_eq!(desk.verdict(node, &entry)?, Verdict::Accepted);
        } else {
            assert_eq!(desk.unaccepted(node, &entry)?, Refusal::StaleProof);
            assert_eq!(desk.verdict(node, &entry)?, awaits_a_voter(&entry));
        }
    }
    Ok(())
}

/// What is withdrawn before the proof arrives, and what the voter says then.
type Withdrawn = fn(&Desk, EntryId) -> (EntryId, Refusal);

#[test]
fn a_voter_accepts_no_proof_that_rests_on_what_was_withdrawn() -> Outcome {
    let rests_on: [Withdrawn; 4] = [
        |_, session| (session, Refusal::SessionOver),
        |desk, _| {
            let statement = desk.proofs[0];
            (statement, Refusal::SignInWithdrawn { statement })
        },
        // The session rests on these two as well.
        |desk, _| (desk.login[0], Refusal::SessionOver),
        |desk, _| (desk.keys[0], Refusal::SessionOver),
    ];
    for on in rests_on {
        let mut desk = Desk::new()?;
        let session = owners_session(&mut desk, "tab")?;
        let entry = proven_grant(&mut desk, ("tab", session), |_| {})?;
        let (gone, refusal) = on(&desk, session);
        let [a, b, _] = desk.voters;
        desk.w.mesh.deliver(b, &entry)?;
        desk.state(desk.home(), Desk::removal(gone, &[])?)?;
        assert_eq!(desk.unaccepted(a, &entry)?, refusal);
        // By the plain way to state something, no less.
        let project = desk.w.project;
        let by_hand = Statement::ProofAccepted(myko_entry::ProofAccepted {
            entry: entry.header().id(),
        });
        let refused = desk.w.mesh.node_mut(b)?.state(project, by_hand);
        assert!(
            matches!(&refused, Err(WriteError::NotAccepted(Verdict::Refused(why))) if *why == refusal),
            "{refused:?}"
        );
    }
    Ok(())
}

/// The proof was made with a second login and other keys than the session,
/// so the session goes on when those are withdrawn.
#[test]
fn a_voter_judges_the_login_and_the_keys_of_the_proof_itself() -> Outcome {
    for withdraw_login in [true, false] {
        let mut desk = Desk::new()?;
        let session = owners_session(&mut desk, "tab")?;
        desk.login[0] = desk.account(0, desk.w.owner, "a second account")?;
        desk.keys[0] = desk.issuer_keys(0, 1, 1_000_000)?;
        let project = desk.w.project;
        let grant = a_grant_for(&desk);
        let entry = {
            let keys = desk.keys[0];
            let nonce_of = |desk: &Desk, through: &Through| {
                Content::Through(Box::new(through.clone())).proof_nonce(
                    (&desk.proofs[0], &desk.login[0]),
                    &ChainId::of(&browser("tab").public(), &project),
                    None,
                )
            };
            let mut through = Through {
                session,
                proof: None,
                statement: grant,
            };
            let mut said = desk.said("proofs", nonce_of(&desk, &through).to_string());
            said.subject = "a second account".into();
            through.proof = Some(Box::new(SignIn {
                page: desk.proofs[0],
                login: desk.login[0],
                keys,
                token: desk.providers[0].issue(1, said)?,
            }));
            desk.said_by("tab", project, None, &Content::Through(Box::new(through)))?
        };
        let gone = if withdraw_login {
            desk.login[0]
        } else {
            desk.keys[0]
        };
        let [a, b, _] = desk.voters;
        let before = desk.w.mesh.clone_machine(b)?;
        desk.state(desk.home(), Desk::removal(gone, &[])?)?;
        assert!(desk.w.mesh.node(a)?.session(&session)?.is_some());
        let refusal = Refusal::SignInWithdrawn { statement: gone };
        assert_eq!(desk.unaccepted(a, &entry)?, refusal);
        // A voter that did not hear of it accepts, and what it accepted
        // stands though the withdrawal arrives later.
        desk.w.mesh.deliver(before, &entry)?;
        let accepted = desk
            .w
            .mesh
            .node_mut(before)?
            .accept_proof(&entry.header().id())?;
        desk.hear(&accepted, &[a])?;
        assert_eq!(desk.verdict(a, &entry)?, Verdict::Accepted);
    }
    Ok(())
}

#[test]
fn a_statement_waits_for_the_word_of_one_voter_in_any_order() -> Outcome {
    let mut desk = Desk::new()?;
    let session = ("tab", owners_session(&mut desk, "tab")?);
    let entry = proven_grant(&mut desk, session, |_| {})?;
    let project = desk.w.project;
    let [a, b, c] = desk.voters;
    let before = desk.w.mesh.clone_machine(b)?;
    let accepted = desk.accept(a, &entry)?;
    // The word first, and then what it is about.
    desk.hear(&accepted, &[before])?;
    assert_eq!(desk.w.mesh.deliver(before, &entry)?, Verdict::Accepted);

    // A grant in force carries a write, and only from then on.
    let by_grant = |desk: &Desk| -> Outcome<Entry> {
        let mut change =
            desk.w
                .mesh
                .change(desk.device, desk.person, relaxed("n", "x", b"by grant")?)?;
        change.by = ActsBy::Grant {
            grant: entry.header().id(),
            list: myko_entry::ListVersion::FIRST,
        };
        desk.w
            .mesh
            .forge_content(desk.device, project, &Content::Change(Box::new(change)))
    };
    let write = by_grant(&desk)?;
    let edge = desk.edge;
    desk.w.mesh.deliver(edge, &entry)?;
    assert!(matches!(
        desk.w.mesh.deliver(edge, &write)?,
        Verdict::Pending(_)
    ));
    desk.hear(&accepted, &[edge])?;
    assert_eq!(desk.verdict(edge, &write)?, Verdict::Accepted);

    // The word is a voter's own. An edge says it, and so does the session.
    let word = Statement::ProofAccepted(myko_entry::ProofAccepted {
        entry: entry.header().id(),
    });
    desk.hear(&entry, &[c])?;
    let by_edge = desk.forged(edge, project, word.clone())?;
    assert_eq!(desk.w.mesh.deliver(c, &by_edge)?, REFUSED_STATEMENT);
    let itself = desk.through(session, (project, Some(&entry)), word, |_, said| {
        said.subject = "the owner".into();
    })?;
    assert_eq!(desk.w.mesh.deliver(c, &itself)?, REFUSED_STATEMENT);
    // Nobody takes it back.
    let back = Desk::removal(accepted.header().id(), &[])?;
    let back = desk.forged(a, project, back)?;
    assert_eq!(
        desk.w.mesh.deliver(c, &back)?,
        Verdict::Refused(Refusal::NotAStatement)
    );
    assert_eq!(desk.verdict(c, &entry)?, Verdict::Accepted);
    Ok(())
}

/// An acceptance under one root says nothing of an entry under another.
#[test]
fn a_voter_accepts_under_the_root_of_the_entry() -> Outcome {
    let mut desk = Desk::new()?;
    let session = ("tab", owners_session(&mut desk, "tab")?);
    let entry = proven_grant(&mut desk, session, |_| {})?;
    let word = Statement::ProofAccepted(myko_entry::ProofAccepted {
        entry: entry.header().id(),
    });
    let [a, b, _] = desk.voters;
    let elsewhere = desk.forged(a, desk.home(), word)?;
    desk.hear(&elsewhere, &[b])?;
    assert_eq!(desk.w.mesh.deliver(b, &entry)?, awaits_a_voter(&entry));
    Ok(())
}

/// The end of a session waits for the word of a voter, and a node holds its
/// header alone. A word under another root is no word, so the node does not wait
/// for what the header says.
#[test]
fn a_word_under_another_root_vouches_for_no_hidden_end() -> Outcome {
    for is_under_its_root in [false, true] {
        let mut desk = Desk::new()?;
        let session = desk.session("tab")?;
        let elsewhere = desk.session("other-tab")?;
        let write = desk.write("tab", session, None, "one")?;
        desk.hear(&write, &desk.everybody())?;
        let (home, project) = (desk.home(), desk.w.project);
        let [a, b, _] = desk.voters;
        let end = Desk::removal(session, &[])?;
        let end = desk.through(("other-tab", elsewhere), (home, None), end, |_, _| {})?;
        let word = Statement::ProofAccepted(myko_entry::ProofAccepted {
            entry: end.header().id(),
        });
        let root = if is_under_its_root { home } else { project };
        let word = desk.forged(a, root, word)?;
        desk.w.mesh.deliver_header(b, &end)?;
        desk.hear(&word, &[b])?;
        let standing = desk.w.mesh.node(b)?.standing_of(&write.header().id());
        let lacks = standing?.ok_or("the write")?.lacks;
        assert_eq!(lacks, is_under_its_root.then(|| end.header().id()));
    }
    Ok(())
}

/// The voter signs its word and then something else in that place. Nobody
/// knows which was first until most voters say so.
#[test]
fn an_acceptance_past_a_fork_waits_for_a_majority() -> Outcome {
    let mut desk = Desk::new()?;
    let session = ("tab", owners_session(&mut desk, "tab")?);
    let entry = proven_grant(&mut desk, session, |_| {})?;
    let project = desk.w.project;
    let [a, b, c] = desk.voters;
    let twin = desk.w.mesh.clone_machine(a)?;
    let accepted = desk.accept(a, &entry)?;
    let before = desk.w.mesh.receipt(b, project)?;
    let other = desk.state_at(twin, project, a_grant_for(&desk))?;
    desk.w.mesh.deliver(c, &other)?;
    assert_eq!(
        desk.w.mesh.deliver(c, &entry)?,
        Verdict::NotInForce(Lapse::SetAside {
            statement: accepted.header().id()
        })
    );
    // One voter of three saw it before the fork.
    desk.hear(&before, &[a, c])?;
    assert!(matches!(desk.verdict(c, &entry)?, Verdict::NotInForce(_)));
    // What is written under the statement is set aside with it.
    let mut change = desk.w.mesh.change(
        desk.device,
        desk.person,
        relaxed("n", "title", b"under the grant")?,
    )?;
    let grant = entry.header().id();
    change.by = ActsBy::Grant {
        grant,
        list: ListVersion::FIRST,
    };
    let write = Content::Change(Box::new(change));
    let write = desk.w.mesh.forge_content(desk.device, project, &write)?;
    assert_eq!(
        desk.w.mesh.deliver(c, &write)?,
        Verdict::NotInForce(Lapse::SetAside { statement: grant })
    );
    // Another voter's word on a chain without a fork.
    let second = desk.accept(b, &entry);
    assert!(second.is_ok(), "{second:?}");
    assert_eq!(desk.verdict(c, &entry)?, Verdict::Accepted);
    assert_eq!(desk.verdict(c, &write)?, Verdict::Accepted);
    Ok(())
}

/// A node that serves sessions runs in the browser of whoever signs in.
#[test]
fn no_proof_is_made_where_sessions_begin_unless_the_owner_has_one_node() -> Outcome {
    // The voter begins the session and hosts the page for proofs.
    let mut desk = Desk::new()?;
    let [a, b, _] = desk.voters;
    let on_the_edge = desk.a_page(0, a, false)?;
    let began_elsewhere = owners_session(&mut desk, "other")?;
    let page = std::mem::replace(&mut desk.page[0], on_the_edge);
    let edge = std::mem::replace(&mut desk.edge, a);
    let session = owners_session(&mut desk, "tab")?;
    let entry = proven_grant(&mut desk, ("tab", session), |_| {})?;
    assert_eq!(desk.w.mesh.deliver(b, &entry)?, UNPROVEN);
    // The session began elsewhere, and the page is still on a node that
    // serves sessions. Each holder may know another set of pages, so a voter
    // refuses it and nobody else.
    desk.page[0] = page;
    desk.edge = edge;
    let entry = proven_grant(&mut desk, ("other", began_elsewhere), |_| {})?;
    assert_eq!(desk.w.mesh.deliver(b, &entry)?, awaits_a_voter(&entry));
    assert_eq!(desk.unaccepted(b, &entry)?, Refusal::NoFreshProof);
    Ok(())
}

#[test]
fn a_node_keeps_no_token_with_a_claim_that_is_not_listed() -> Outcome {
    let desk = Desk::new()?;
    let issuer = desk.issuer(0)?;
    let token = |name: &str, value: serde_json::Value| -> Outcome<Arc<str>> {
        let mut claims = json!({"iss": *issuer, "sub": "1", "aud": "page", "iat": 100, "exp": 400});
        if let Some(claims) = claims.as_object_mut() {
            claims.insert(name.to_owned(), value);
        }
        Provider::sign(0, &json!({"alg": "RS256"}), &claims)
    };
    for (claim, value) in [
        ("email", json!("someone@mail.example")),
        ("email_verified", json!(true)),
        ("name", json!("Someone")),
        ("given_name", json!("Someone")),
        ("phone_number", json!("+1 555 0100")),
        ("address", json!({"locality": "Here"})),
        ("picture", json!("https://pictures.example/1")),
        ("preferred_username", json!("someone")),
        ("https://one.example/Email", json!(null)),
        ("sub", json!("someone@mail.example")),
        // Names a list of the bad would have to guess.
        ("display_name", json!("Someone")),
        ("displayName", json!("Someone")),
        ("fullname", json!("Someone")),
        ("given-name", json!("Someone")),
        ("groups", json!(["someone@mail.example"])),
        ("user", json!({"name": "Someone"})),
        // A claim that is allowed, and holds what it should not.
        ("sub", json!("Söme")),
        ("sid", json!({"name": "Someone"})),
        ("sid", json!("Some One")),
        ("jti", json!("someone@mail.example")),
        ("acr", json!("Söme")),
        ("amr", json!("pwd")),
        ("amr", json!(["pwd", "someone@mail.example"])),
        ("at_hash", json!("Someone")),
        ("c_hash", json!(7)),
        ("nbf", json!("Someone")),
        ("auth_time", json!("Someone")),
        ("aud", json!({"name": "Someone"})),
        ("aud", json!([["Someone"]])),
    ] {
        assert_eq!(
            unexpected_claim(&token(claim, value)?),
            Ok(Some(claim.to_owned()))
        );
    }
    for (claim, value) in [
        ("auth_time", json!(100)),
        ("sid", json!("7")),
        ("aud", json!("page@clients.example")),
        ("aud", json!(["page"])),
        ("azp", json!("page")),
        ("nonce", json!("digest-blake3:00")),
        ("nbf", json!(100)),
        ("jti", json!("7f-1")),
        ("acr", json!("urn:one.example:silver")),
        ("amr", json!(["pwd", "otp"])),
        ("at_hash", json!("77QmUPtjPfzWtF2AnpK9RQ")),
        ("c_hash", json!("LDktKdoQak3Pk0cnXxCltA")),
    ] {
        assert_eq!(unexpected_claim(&token(claim, value)?), Ok(None), "{claim}");
    }
    // The head of a token is kept as well, and so is a claim written twice.
    let claims = json!({"iss": *issuer, "sub": "1"});
    let head = json!({"alg": "RS256", "typ": "JWT", "kid": "key-0", "x5t": "AbC_-9"});
    let good = Provider::sign(0, &head, &claims)?;
    assert_eq!(unexpected_claim(&good), Ok(None));
    let head = json!({"alg": "RS256", "email": "someone@mail.example"});
    let bad = Provider::sign(0, &head, &claims)?;
    assert_eq!(unexpected_claim(&bad), Ok(Some("email".to_owned())));
    let part = |text: &str| URL_SAFE_NO_PAD.encode(text);
    let twice = part(r#"{"sid":"Someone","sid":"7"}"#);
    let head = part(r#"{"alg":"RS256"}"#);
    for form in [
        format!("{head}.{twice}.AAAA"),
        format!("{head}.{}.Some One", part("{}")),
        format!("{head}.{}", part("{}")),
        format!("{head}.{}.AAAA.AAAA", part("{}")),
        "Some One".to_owned(),
    ] {
        assert_eq!(unexpected_claim(&form), Err(BadToken::Form), "{form}");
    }
    Ok(())
}

/// The provider adds a mail address to what the page asked for.
#[test]
fn no_session_and_no_acceptance_carries_a_name() -> Outcome {
    let mut desk = Desk::new()?;
    let owner = desk.w.owner;
    let terms = desk.terms("tab");
    let personal = |desk: &Desk, client: &str, nonce: String| -> Outcome<Arc<str>> {
        let seconds = NOW / 1000;
        let claims = json!({
            "iss": *desk.issuer(0)?, "sub": ACCOUNT, "aud": client, "nonce": nonce,
            "iat": seconds, "exp": seconds + 300, "auth_time": seconds,
            "email": "someone@mail.example",
        });
        let head = json!({"alg": "RS256", "kid": "key-0"});
        Provider::sign(0, &head, &claims)
    };
    let token = personal(&desk, "sessions", terms.nonce().to_string())?;
    let node = desk.w.mesh.node(desk.edge)?;
    let begun = begin(
        node.sign_ins(&owner)?,
        &node.id(),
        (terms.clone(), Arc::clone(&token)),
        WallTime(NOW),
        SLACK,
    );
    let claim = "email".to_owned();
    assert_eq!(begun, Err(NotBegun::UnexpectedClaim { claim }));
    let session = Session {
        terms,
        keys: desk.keys[0],
        token,
    };
    let (edge, home) = (desk.edge, desk.home());
    let named = |refused| {
        matches!(refused, Err(WriteError::NotAccepted(Verdict::Refused(
            Refusal::UnexpectedClaim { claim }))) if claim == "email")
    };
    let stated = desk
        .w
        .mesh
        .node_mut(edge)?
        .state(home, Statement::Session(session));
    assert!(named(stated));

    let good = desk.session("good")?;
    let mut through = Through {
        session: good,
        proof: None,
        statement: Desk::removal(good, &[])?,
    };
    let nonce = Content::Through(Box::new(through.clone())).proof_nonce(
        (&desk.proofs[0], &desk.login[0]),
        &ChainId::of(&browser("good").public(), &home),
        None,
    );
    through.proof = Some(Box::new(SignIn {
        page: desk.proofs[0],
        login: desk.login[0],
        keys: desk.keys[0],
        token: personal(&desk, "proofs", nonce.to_string())?,
    }));
    let entry = desk.said_by("good", home, None, &Content::Through(Box::new(through)))?;
    let [a, ..] = desk.voters;
    keeps_the_header_alone(&mut desk, a, &entry)?;
    let id = entry.header().id();
    assert!(desk.w.mesh.node_mut(a)?.accept_proof(&id).is_err());
    Ok(())
}

/// Hands `at` an entry whose token holds a mail address.
fn keeps_the_header_alone(desk: &mut Desk, at: Who, entry: &Entry) -> Outcome {
    let claim = "email".to_owned();
    let refused = Verdict::Refused(Refusal::UnexpectedClaim { claim });
    // The second time it holds the header, and still takes no content.
    for _ in 0..2 {
        assert_eq!(desk.w.mesh.deliver(at, entry)?, refused);
        let node = desk.w.mesh.node(at)?;
        let kept = node
            .journal()
            .entry(&entry.header().id())?
            .ok_or("the header")?;
        assert!(matches!(kept.durable().delivery(), Delivery::Withheld(_)));
        assert_eq!(desk.verdict(at, entry)?, Verdict::Withheld);
    }
    Ok(())
}

/// An edge that skips its own check hands out a session with a mail address,
/// and goes on in its chain. So does a session with a control change.
#[test]
fn a_node_keeps_the_header_alone_of_an_entry_that_carries_a_name() -> Outcome {
    let mut desk = Desk::new()?;
    let (edge, home) = (desk.edge, desk.home());
    let [a, ..] = desk.voters;
    let account = desk.login[0];
    let session = owners_session(&mut desk, "third-tab")?;
    let theirs = std::mem::replace(&mut desk.login[0], account);
    let terms = desk.terms("tab");
    let mut said = desk.said("sessions", terms.nonce().to_string());
    said.mail = Some("someone@mail.example".into());
    let named = Session {
        token: desk.providers[0].issue(0, said)?,
        keys: desk.keys[0],
        terms,
    };
    let entry = desk.forged(edge, home, Statement::Session(named))?;
    keeps_the_header_alone(&mut desk, a, &entry)?;
    desk.w.mesh.restart(a)?;
    assert_eq!(desk.verdict(a, &entry)?, Verdict::Withheld);
    // The rules read such an entry as a header, whoever kept it whole.
    let mut set: Vec<Durable> = desk
        .w
        .mesh
        .node(a)?
        .journal()
        .records()
        .map(|record| record.durable().clone())
        .collect();
    let whole = Unverified::from(Delivery::Full(entry.clone()));
    let key = desk.w.mesh.key(edge)?.public();
    let Placed::Durable(whole) = whole
        .verify(&key)
        .map_err(|bad| format!("{bad:?}"))?
        .placed()
    else {
        return Err("an entry in a chain".into());
    };
    set.retain(|one| one.header().id() != entry.header().id());
    set.push(whole);
    let said = standing(&set, desk.w.mesh.now());
    let said = said.get(&entry.header().id()).ok_or("the entry")?;
    assert_eq!(said.verdict, Verdict::Withheld);

    let good = desk.signed_in(desk.terms("other-tab"))?;
    let next = Content::Statement(Box::new(Statement::Session(good)));
    let after = Place::Next(myko_entry::Link::after(&head_of(&entry)?).ok_or("a full chain")?);
    let good = desk.w.mesh.forge_at(edge, after, &next)?;
    assert_eq!(desk.w.mesh.deliver(a, &good)?, Verdict::Accepted);

    desk.login[0] = theirs;
    let mut change = desk.change("third-tab", session, "one")?;
    let mail = |desk: &mut Desk| -> Outcome<SignIn> {
        let mut said = desk.said("proofs", "anything".into());
        said.mail = Some("someone@mail.example".into());
        Ok(SignIn {
            page: desk.proofs[0],
            login: desk.login[0],
            keys: desk.keys[0],
            token: desk.providers[0].issue(0, said)?,
        })
    };
    let proof = Some(Box::new(mail(&mut desk)?));
    change.by = ActsBy::Session {
        session,
        grant: None,
        proof,
    };
    let content = Content::Change(Box::new(change));
    let change = desk.said_by("third-tab", desk.w.project, None, &content)?;
    keeps_the_header_alone(&mut desk, a, &change)
}

/// The key signs twice in one place under one root. The session is over
/// under every other root too, and what most voters saw before stands.
#[test]
fn a_fork_of_the_key_ends_the_session_under_every_root() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, c] = desk.voters;
    let one = desk.write("tab", session, None, "one")?;
    desk.hear(&one, &[a, b, c])?;
    let seen = [
        desk.w.mesh.receipt(a, project)?,
        desk.w.mesh.receipt(b, project)?,
    ];
    let two = desk.write("tab", session, Some(&one), "two")?;
    desk.hear(&two, &[a, b, c])?;
    for on in [desk.login[0], desk.page[0]] {
        let twin = Content::Statement(Box::new(Desk::removal(on, &[])?));
        let twin = desk.said_by("tab", home, None, &twin)?;
        desk.w.mesh.deliver(c, &twin)?;
        desk.w.mesh.deliver(a, &twin)?;
    }
    assert!(desk.w.mesh.node(c)?.session(&session)?.is_none());
    let forked = Verdict::NotInForce(Lapse::KeyForked { session });
    assert_eq!(desk.verdict(c, &one)?, forked);
    desk.hear(&seen[0], &[c])?;
    assert_eq!(desk.verdict(c, &one)?, Verdict::Accepted);
    desk.hear(&seen[1], &[c])?;
    assert_eq!(desk.verdict(c, &one)?, Verdict::Accepted);
    assert_eq!(desk.verdict(c, &two)?, forked);
    // Two voters of three know, and vouch for nothing they had not named.
    let late = desk.w.mesh.receipt(a, project)?;
    desk.hear(&late, &[c])?;
    desk.w.mesh.receipt(c, project)?;
    assert_eq!(desk.verdict(c, &two)?, forked);
    Ok(())
}

/// Nothing arrives, and the clock alone ends the session.
#[test]
fn an_idle_node_holds_no_session_past_its_time() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, ..] = desk.voters;
    desk.w.mesh.set_now(NOW + 50_000);
    assert!(desk.w.mesh.node(a)?.session(&session)?.is_some());
    desk.w.mesh.set_now(NOW + 50_001);
    assert!(desk.w.mesh.node(a)?.session(&session)?.is_none());
    Ok(())
}

/// A provider may change its keys. The edge states the session again with
/// the new set, and the end of the first is the end of both.
#[test]
fn an_end_reaches_a_session_stated_with_other_keys() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.signed_in(desk.terms("tab"))?;
    let (home, edge) = (desk.home(), desk.edge);
    let first = desk.state_at(edge, home, Statement::Session(session.clone()))?;
    desk.hear(&first, &desk.everybody())?;
    let keys = desk.issuer_keys(0, 0, 2_000_000)?;
    let again = desk.state_at(edge, home, Statement::Session(Session { keys, ..session }))?;
    let [a, b, _] = desk.voters;
    desk.hear(&again, &[a, b])?;
    let id = again.header().id();
    let write = desk.write("tab", id, None, "one")?;
    desk.hear(&write, &[a, b])?;
    // The keys of the first alone.
    let ended = desk.state_at(a, home, Desk::removal(desk.keys[0], &[])?)?;
    desk.hear(&ended, &[b])?;
    assert!(desk.w.mesh.node(b)?.session(&id)?.is_none());
    assert!(matches!(
        desk.verdict(b, &write)?,
        Verdict::NotInForce(Lapse::Removed { .. })
    ));
    Ok(())
}

/// A control change is a statement in all but form, so old keys prove none.
#[test]
fn a_control_change_waits_for_a_voter_too() -> Outcome {
    let (mut w, deciders) = World::trio()?;
    let [page, second, _] = deciders;
    let edge = w.mesh.start("edge")?;
    w.join(edge)?;
    let session = w.mesh.session(edge, w.owner, &[(w.project, note())])?;
    for node in deciders {
        w.mesh.deliver(node, &session.statement)?;
    }
    let attempt = myko_proof_slice::EdgeAttempt::ChangeRole;
    let proof = w.mesh.fresh_proof(page, &session, attempt)?;
    let entry = w.mesh.edge_attempt(&session, attempt, Some(&proof))?;
    let bytes = myko_entry::Delivery::Full(entry.clone()).encode();
    let verdict = w.mesh.deliver_bytes(second, &bytes)?;
    assert_eq!(verdict, awaits_a_voter(&entry));
    let now = w.mesh.now();
    w.mesh.set_now(now.0 + 60_001);
    let refused = w.mesh.node_mut(second)?.accept_proof(&entry.header().id());
    assert!(matches!(
        refused,
        Err(WriteError::NotAccepted(Verdict::Refused(
            Refusal::StaleProof
        )))
    ));
    Ok(())
}

/// The terms of a session name any key. Here somebody signs in and names the
/// key of a voter that was once copied, and other voters go on vouching for
/// what it writes.
#[test]
fn nobody_freezes_a_voter_by_naming_its_key_in_a_session() -> Outcome {
    let mut desk = Desk::new()?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, c] = desk.voters;
    // The voter forked its chain under the owner's root, and not the other.
    let twin = desk.w.mesh.clone_machine(a)?;
    let removals = [
        Desk::removal(desk.keys[1], &[])?,
        Desk::removal(desk.login[1], &[])?,
    ];
    for (at, removal) in [a, twin].into_iter().zip(removals) {
        let entry = desk.state_at(at, home, removal)?;
        desk.w.mesh.deliver(b, &entry)?;
    }
    let key = desk.w.mesh.key(a)?.public();
    let mut terms = desk.terms("tab");
    terms = SessionTerms::new(
        (terms.page, terms.login),
        key,
        terms.rights().to_vec(),
        terms.not_after,
    );
    let session = desk.signed_in(terms)?;
    let session = desk.forged(desk.edge, home, Statement::Session(session))?;
    desk.hear(&session, &[b, c])?;
    let write = desk.w.mesh.write(a, project, "n", "title", b"later")?;
    desk.hear(&write, &[b, c])?;
    let receipt = desk.w.mesh.receipt(b, project)?;
    let myko_entry::Opened::Content(Content::Receipt(receipt)) = receipt.open()? else {
        return Err("a receipt".into());
    };
    assert_eq!(
        receipt
            .heads()
            .iter()
            .find(|head| head.chain == write.header().chain()),
        Some(&head_of(&write)?)
    );
    Ok(())
}

/// The last moment that is still in time, at each of the limits.
#[test]
fn every_limit_of_a_session_includes_its_last_moment() -> Outcome {
    let mut desk = Desk::new()?;
    let (edge, owner) = (desk.edge, desk.w.owner);
    let proving = desk.session("proving")?;
    // The token is dated at the end of the keys, and the session lasts the
    // longest that the page allows.
    let keys = desk.issuer_keys(0, 1, NOW)?;
    let good = desk.terms("tab");
    let until = |end: u64, key: &str| {
        SessionTerms::new(
            (good.page, good.login),
            browser(key).public(),
            good.rights().to_vec(),
            WallTime(end),
        )
    };
    let signed = |desk: &mut Desk, terms: SessionTerms| -> Outcome<(SessionTerms, Arc<str>)> {
        let said = desk.said("sessions", terms.nonce().to_string());
        Ok((terms, desk.providers[0].issue(1, said)?))
    };
    let (terms, token) = signed(&mut desk, until(NOW + LONGEST, "tab"))?;
    let session = Session { terms, keys, token };
    assert_eq!(desk.judged(edge, session)?, Verdict::Accepted);
    // The edge begins one at the end of the keys, that ends at this moment.
    let signed_in = signed(&mut desk, until(NOW, "next"))?;
    let node = desk.w.mesh.node(edge)?;
    let begun = begin(
        node.sign_ins(&owner)?,
        &node.id(),
        signed_in,
        WallTime(NOW),
        SLACK,
    );
    assert_eq!(begun.map(|session| session.keys), Ok(keys));

    // A proof dated at the end of its session.
    desk.w.mesh.set_now(NOW + 50_000);
    let removal = Desk::removal(proving, &[])?;
    let home = desk.home();
    let entry = desk.through(("proving", proving), (home, None), removal, |_, _| {})?;
    let [a, ..] = desk.voters;
    desk.accept(a, &entry)?;
    assert_eq!(desk.verdict(a, &entry)?, Verdict::Accepted);
    Ok(())
}

/// One node serves two pages with the same client at the provider.
#[test]
fn a_sign_in_for_reading_is_good_for_its_own_page() -> Outcome {
    let mut desk = Desk::new()?;
    let one = desk.page[0];
    let page = Statement::SignInPage(SignInPage {
        node: desk.w.mesh.node(desk.edge)?.id(),
        issuer: desk.issuer(0)?,
        client: "sessions".into(),
        signs_in_for: SignsInFor::Sessions {
            longest: Millis(10 * LONGEST),
        },
    });
    let other = desk.state(desk.home(), page)?;
    let welcome = Welcome {
        node: desk.w.mesh.node(desk.edge)?.id(),
        challenge: [1; 32],
    };
    let said = desk.said("sessions", welcome.nonce(&one).to_string());
    let token = desk.providers[0].issue(0, said)?;
    let node = desk.w.mesh.node(desk.edge)?;
    let owner = desk.w.owner;
    let sign_ins = node.sign_ins(&owner)?;
    let read = |page: &EntryId| {
        read_only(
            sign_ins.iter().copied(),
            &welcome,
            page,
            &token,
            WallTime(NOW),
            SLACK,
        )
        .map(|reading| reading.until)
    };
    assert_eq!(read(&one), Ok(WallTime(NOW + LONGEST)));
    assert_eq!(read(&other), Err(NotBegun::Token(BadToken::Nonce)));
    Ok(())
}

/// Another browser of the same person has a session of its own, and writes
/// under its own name in the session of the first.
#[test]
fn a_session_is_used_by_its_own_key_alone() -> Outcome {
    let mut desk = Desk::new()?;
    let first = desk.session("tab")?;
    desk.session("other-tab")?;
    let write = desk.write("other-tab", first, None, "one")?;
    let [a, ..] = desk.voters;
    assert_eq!(
        desk.w.mesh.deliver(a, &write)?,
        Verdict::Refused(Refusal::NotTheSessionKey)
    );
    Ok(())
}

/// The one node of an owner serves sessions, takes proofs and votes.
#[test]
fn a_sole_node_accepts_the_proofs_made_on_its_own_page() -> Outcome {
    let (mut w, [sole]) = World::with([("sole", EVERY_ROLE)])?;
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    let session = w.mesh.session(sole, w.owner, &[(w.project, note())])?;
    w.mesh.deliver(reader, &session.statement)?;
    let attempt = myko_proof_slice::EdgeAttempt::ChangeGrant;
    let proof = w.mesh.fresh_proof(sole, &session, attempt)?;
    let entry = w.mesh.edge_attempt(&session, attempt, Some(&proof))?;
    assert_eq!(w.mesh.deliver(sole, &entry)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(reader, &entry)?, Verdict::Accepted);
    Ok(())
}

/// A copy of a voter signed something else in the place of the page.
#[test]
fn a_voter_accepts_no_proof_on_a_page_that_is_set_aside() -> Outcome {
    let mut desk = Desk::new()?;
    let session = owners_session(&mut desk, "tab")?;
    let [a, b, c] = desk.voters;
    let (home, twin) = (desk.home(), desk.w.mesh.clone_machine(b)?);
    let page = Statement::SignInPage(SignInPage {
        node: desk.w.mesh.node(a)?.id(),
        issuer: desk.issuer(0)?,
        client: "proofs".into(),
        signs_in_for: SignsInFor::Proofs {
            within: Millis(WITHIN),
        },
    });
    let page = desk.state_at(b, home, page)?;
    let other = desk.state_at(twin, home, Desk::removal(desk.keys[1], &[])?)?;
    desk.proofs[0] = page.header().id();
    let entry = proven_grant(&mut desk, ("tab", session), |_| {})?;
    for heard in [&page, &other] {
        desk.w.mesh.deliver(c, heard)?;
    }
    let statement = page.header().id();
    assert_eq!(
        desk.unaccepted(c, &entry)?,
        Refusal::SignInWithdrawn { statement }
    );
    Ok(())
}

/// The entry before it did not arrive, so it may not have its place.
#[test]
fn a_voter_accepts_no_proof_of_an_entry_with_no_place_yet() -> Outcome {
    let mut desk = Desk::new()?;
    let session = owners_session(&mut desk, "tab")?;
    let project = desk.w.project;
    let first = proven_grant(&mut desk, ("tab", session), |_| {})?;
    let grant = a_grant_for(&desk);
    let second = desk.through(
        ("tab", session),
        (project, Some(&first)),
        grant,
        |_, said| said.subject = "the owner".into(),
    )?;
    let [a, ..] = desk.voters;
    desk.w.mesh.deliver(a, &second)?;
    let early = desk.w.mesh.node_mut(a)?.accept_proof(&second.header().id());
    assert!(
        matches!(
            early,
            Err(WriteError::NotAccepted(Verdict::Pending(
                Awaiting::Predecessor { .. }
            )))
        ),
        "{early:?}"
    );
    desk.accept(a, &first)?;
    desk.accept(a, &second)?;
    assert_eq!(desk.verdict(a, &second)?, Verdict::Accepted);
    Ok(())
}

/// A voter ends the session, and a copy of the voter signs something else in
/// that place. Any other removal would count for nothing then.
#[test]
fn an_end_counts_past_a_fork_of_the_chain_of_whoever_made_it() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, c] = desk.voters;
    let write = desk.write("tab", session, None, "one")?;
    desk.hear(&write, &[c])?;
    let twin = desk.w.mesh.clone_machine(b)?;
    let ended = desk.state_at(b, home, Desk::removal(session, &[])?)?;
    let other = desk.state_at(twin, home, Desk::removal(desk.keys[1], &[])?)?;
    for order in [[&ended, &other], [&other, &ended]] {
        let node = desk.w.mesh.clone_machine(c)?;
        for entry in order {
            desk.w.mesh.deliver(node, entry)?;
        }
        assert!(desk.w.mesh.node(node)?.session(&session)?.is_none());
        assert!(matches!(
            desk.verdict(node, &write)?,
            Verdict::NotInForce(Lapse::Removed { .. })
        ));
    }

    // The removal of the grant is final too.
    let twin = desk.w.mesh.clone_machine(a)?;
    let withdrawn = desk.state_at(a, project, Desk::removal(desk.grant, &[])?)?;
    let more = desk.state_at(twin, project, a_grant_for(&desk))?;
    for entry in [&withdrawn, &more] {
        desk.w.mesh.deliver(c, entry)?;
    }
    assert!(desk.w.mesh.node(c)?.session(&session)?.is_some());
    assert_eq!(removed_statement(&desk, c, &write)?, desk.grant);
    Ok(())
}

/// The statement whose removal cut `entry`.
fn removed_statement(desk: &Desk, at: Who, entry: &Entry) -> Outcome<EntryId> {
    match desk.verdict(at, entry)? {
        Verdict::NotInForce(Lapse::Removed { statement, .. }) => Ok(statement),
        other => Err(format!("not cut by a removal: {other:?}").into()),
    }
}

/// The end names an entry that the node does not hold, above the write.
#[test]
fn a_write_below_an_end_not_held_stands_for_now() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, b, _] = desk.voters;
    let one = desk.write("tab", session, None, "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    desk.hear(&one, &[a, b])?;
    // Dated inside the time, so nothing but the end leaves it open.
    let project = desk.w.project;
    let receipt = desk.w.mesh.receipt(a, project)?;
    desk.hear(&receipt, &[b])?;
    let ended = desk.forged(a, desk.home(), Desk::removal(session, &[&two])?)?;
    let is_provisional = |desk: &Desk| -> Outcome<bool> {
        let standing = desk.w.mesh.node(b)?.standing_of(&one.header().id());
        let standing = standing?.ok_or("the write")?;
        assert_eq!(standing.verdict, Verdict::Accepted);
        Ok(standing.provisional)
    };
    assert!(!is_provisional(&desk)?);
    desk.hear(&ended, &[b])?;
    assert!(is_provisional(&desk)?);
    desk.hear(&two, &[b])?;
    assert!(!is_provisional(&desk)?);
    Ok(())
}

/// A copy of the edge signs something else where the session is stated.
#[test]
fn a_server_that_forks_its_chain_takes_back_no_session() -> Outcome {
    let mut desk = Desk::new()?;
    let (edge, home) = (desk.edge, desk.home());
    let twin = desk.w.mesh.clone_machine(edge)?;
    let session = desk.session("tab")?;
    let other = desk.signed_in(desk.terms("other-tab"))?;
    let other = desk.state_at(twin, home, Statement::Session(other))?;
    let write = desk.write("tab", session, None, "one")?;
    let [a, ..] = desk.voters;
    desk.hear(&write, &[a])?;
    desk.w.mesh.deliver(a, &other)?;
    for session in [session, other.header().id()] {
        assert!(desk.w.mesh.node(a)?.session(&session)?.is_some());
    }
    assert_eq!(desk.verdict(a, &write)?, Verdict::Accepted);
    // An end counts past the fork too.
    let end = desk.state_at(edge, home, Desk::removal(session, &[])?)?;
    desk.w.mesh.deliver(a, &end)?;
    assert_eq!(removed_statement(&desk, a, &write)?, session);
    Ok(())
}

/// A node holds the word of a voter as a header alone.
#[test]
fn a_header_from_a_voter_may_be_the_acceptance_a_proof_waits_for() -> Outcome {
    let mut desk = Desk::new()?;
    let session = owners_session(&mut desk, "tab")?;
    let entry = proven_grant(&mut desk, ("tab", session), |_| {})?;
    let [a, _, c] = desk.voters;
    desk.w.mesh.deliver(a, &entry)?;
    let id = entry.header().id();
    let accepted = desk.w.mesh.node_mut(a)?.accept_proof(&id)?;
    assert_eq!(desk.w.mesh.deliver(c, &entry)?, awaits_a_voter(&entry));
    desk.w.mesh.deliver_header(c, &accepted)?;
    let hidden = Verdict::Pending(Awaiting::Content(accepted.header().id()));
    assert_eq!(desk.verdict(c, &entry)?, hidden);
    desk.w.mesh.deliver(c, &accepted)?;
    assert_eq!(desk.verdict(c, &entry)?, Verdict::Accepted);
    Ok(())
}

/// The owner withdraws a grant in a session, and the voter that accepted the
/// proof signed something else in that place. What was taken away stays away.
#[test]
fn a_removal_cuts_though_the_acceptance_of_its_proof_lies_past_a_fork() -> Outcome {
    let mut desk = Desk::new()?;
    let write_in = desk.session("other-tab")?;
    let session = owners_session(&mut desk, "tab")?;
    let project = desk.w.project;
    let [a, _, c] = desk.voters;
    let write = desk.write("other-tab", write_in, None, "one")?;
    desk.hear(&write, &[c])?;
    let withdrawn = Desk::removal(desk.grant, &[])?;
    let withdrawn = desk.through(("tab", session), (project, None), withdrawn, |_, said| {
        said.subject = "the owner".into();
    })?;
    let twin = desk.w.mesh.clone_machine(a)?;
    desk.accept(a, &withdrawn)?;
    desk.w.mesh.deliver(c, &withdrawn)?;
    assert!(matches!(
        desk.verdict(c, &write)?,
        Verdict::NotInForce(Lapse::Removed { .. })
    ));
    let other = desk.state_at(twin, project, a_grant_for(&desk))?;
    desk.w.mesh.deliver(c, &other)?;
    assert_eq!(removed_statement(&desk, c, &write)?, desk.grant);
    Ok(())
}

/// The session is set aside, and its key signed two things in one place. A
/// header of somebody who could undo only the first leaves the answer.
#[test]
fn a_write_lost_twice_waits_for_nobody_who_could_undo_one() -> Outcome {
    let mut desk = Desk::new()?;
    let (home, project) = (desk.home(), desk.w.project);
    let session = desk.session("tab")?;
    let write = desk.write("tab", session, None, "one")?;
    let [a, b, _] = desk.voters;
    desk.hear(&write, &[a])?;
    for on in [desk.login[0], desk.page[0]] {
        let one = Content::Statement(Box::new(Desk::removal(on, &[])?));
        let one = desk.said_by("tab", home, None, &one)?;
        desk.w.mesh.deliver(a, &one)?;
    }
    let lacks = |desk: &Desk| -> Outcome<Option<EntryId>> {
        let standing = desk.w.mesh.node(a)?.standing_of(&write.header().id());
        let standing = standing?.ok_or("the write")?;
        assert!(matches!(standing.verdict, Verdict::NotInForce(_)));
        Ok(standing.lacks)
    };
    assert_eq!(lacks(&desk)?, None);
    let by_the_person = desk.forged(desk.device, home, Desk::removal(session, &[])?)?;
    desk.w.mesh.deliver_header(a, &by_the_person)?;
    assert_eq!(lacks(&desk)?, None);
    let by_a_voter = desk.w.mesh.receipt(b, project)?;
    desk.w.mesh.deliver_header(a, &by_a_voter)?;
    assert!(lacks(&desk)?.is_some());
    Ok(())
}

/// Many browsers of one person each signed something a node cannot read. The
/// engine and the slow reference name the same one.
#[test]
fn of_several_hidden_entries_every_node_names_the_same() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let write = desk.write("tab", session, None, "one")?;
    let [a, ..] = desk.voters;
    desk.hear(&write, &[a])?;
    let home = desk.home();
    for name in ["red", "green", "blue", "white", "black", "gray"] {
        let other = desk.session(name)?;
        let out = Content::Statement(Box::new(Desk::removal(other, &[])?));
        let out = desk.said_by(name, home, None, &out)?;
        desk.w.mesh.deliver_header(a, &out)?;
        desk.w.mesh.audited(a)?;
    }
    Ok(())
}

/// The owner withdraws a grant in a session. The page of the edge holds the
/// key of that session, and signs something else in the same place.
#[test]
fn a_fork_of_a_sessions_key_gives_back_nothing_the_session_took_away() -> Outcome {
    let mut desk = Desk::new()?;
    let guest = desk.session("other-tab")?;
    let session = owners_session(&mut desk, "tab")?;
    let project = desk.w.project;
    let [a, _, c] = desk.voters;
    let write = desk.write("other-tab", guest, None, "one")?;
    desk.hear(&write, &[c])?;
    let withdrawn = Desk::removal(desk.grant, &[])?;
    let withdrawn = desk.through(("tab", session), (project, None), withdrawn, |_, said| {
        said.subject = "the owner".into();
    })?;
    let accepted = desk.accept(a, &withdrawn)?;
    let twin = proven_grant(&mut desk, ("tab", session), |_| {})?;
    for order in [
        [&withdrawn, &accepted, &twin],
        [&twin, &withdrawn, &accepted],
        [&accepted, &twin, &withdrawn],
    ] {
        let node = desk.w.mesh.clone_machine(c)?;
        for entry in order {
            desk.w.mesh.deliver(node, entry)?;
        }
        assert_eq!(removed_statement(&desk, node, &write)?, desk.grant);
    }
    Ok(())
}

/// Who ends the session, most of them a year later, and what is left of a
/// write that one voter confirmed while the session was alive. Each end names
/// an entry above it in that chain, and last a voter's names none.
#[test]
fn only_a_voter_of_the_owner_ends_what_a_voter_confirmed() -> Outcome {
    type Ending = fn(&mut Desk, Statement) -> Outcome<Entry>;
    const VOTER: Ending = |desk, out| desk.forged(desk.voters[1], desk.home(), out);
    let endings: [(Ending, bool, bool); 6] = [
        (
            |desk, out| {
                let out = Content::Statement(Box::new(out));
                desk.said_by("tab", desk.home(), None, &out)
            },
            true,
            true,
        ),
        (
            |desk, out| desk.forged(desk.edge, desk.home(), out),
            true,
            true,
        ),
        (
            |desk, out| desk.forged(desk.device, desk.home(), out),
            true,
            true,
        ),
        (
            |desk, out| {
                desk.w.mesh.set_now(NOW);
                let other = desk.session("other-tab")?;
                let out =
                    desk.through(("other-tab", other), (desk.home(), None), out, |_, _| {})?;
                desk.accept(desk.voters[0], &out)?;
                Ok(out)
            },
            true,
            true,
        ),
        (VOTER, true, false),
        (VOTER, false, true),
    ];
    for (ending, names_one, stays) in endings {
        let mut desk = Desk::new()?;
        let session = desk.session("tab")?;
        let project = desk.w.project;
        let [a, _, c] = desk.voters;
        let first = desk.write("tab", session, None, "first")?;
        let one = desk.write("tab", session, Some(&first), "one")?;
        let two = desk.write("tab", session, Some(&one), "two")?;
        desk.hear(&first, &[a, c])?;
        desk.hear(&one, &[a, c])?;
        let seen = desk.w.mesh.receipt(a, project)?;
        desk.w.mesh.set_now(NOW + 31_536_000_000);
        let ended = if names_one {
            Desk::removal(session, &[&first])?
        } else {
            Desk::removal(session, &[])?
        };
        let ended = ending(&mut desk, ended)?;
        for order in [
            [&first, &one, &two, &seen, &ended],
            [&ended, &seen, &first, &two, &one],
        ] {
            let node = desk.w.mesh.clone_machine(c)?;
            for entry in order {
                desk.w.mesh.deliver(node, entry)?;
            }
            assert!(desk.w.mesh.node(node)?.session(&session)?.is_none());
            if stays {
                assert_eq!(desk.verdict(node, &one)?, Verdict::Accepted);
            } else {
                assert_eq!(removed_statement(&desk, node, &one)?, session);
            }
            assert_eq!(removed_statement(&desk, node, &two)?, session);
        }
    }
    Ok(())
}

/// A thief goes on writing after the sign-out. A voter names the last entry of
/// every chain it holds, so its receipts cover those writes too.
#[test]
fn a_voter_that_heard_of_the_end_confirms_nothing_past_it() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, c] = desk.voters;
    let one = desk.write("tab", session, None, "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    let out = Content::Statement(Box::new(Desk::removal(session, &[&one])?));
    let out = desk.said_by("tab", home, None, &out)?;
    // The end lies under the owner's root and the writes under the thing's,
    // so no receipt shows which its signer heard of first.
    for entry in [&out, &one, &two] {
        desk.w.mesh.deliver(a, entry)?;
    }
    let late = desk.w.mesh.receipt(a, project)?;
    for entry in [&one, &two, &late, &out] {
        desk.w.mesh.deliver(c, entry)?;
    }
    assert_eq!(desk.verdict(c, &one)?, Verdict::Accepted);
    assert_eq!(removed_statement(&desk, c, &two)?, session);
    // One that did not hear of it confirms what it holds.
    for entry in [&one, &two] {
        desk.w.mesh.deliver(b, entry)?;
    }
    let unheard = desk.w.mesh.receipt(b, project)?;
    desk.w.mesh.deliver(c, &unheard)?;
    assert_eq!(desk.verdict(c, &two)?, Verdict::Accepted);
    Ok(())
}

/// The withdrawal arrives before the entry it links to, or before a voter
/// accepts its own proof. The voter holds it, and accepts nothing on it.
#[test]
fn a_voter_counts_a_withdrawal_that_still_waits() -> Outcome {
    for through in [false, true] {
        for gone in 0..4 {
            let mut desk = Desk::new()?;
            let session = owners_session(&mut desk, "tab")?;
            let other = owners_session(&mut desk, "other-tab")?;
            let withdrawn = |statement| (statement, Refusal::SignInWithdrawn { statement });
            let (gone, refusal) = match gone {
                0 => (session, Refusal::SessionOver),
                1 => (desk.keys[0], Refusal::SessionOver),
                // The login of the proof, which the session does not name.
                2 => withdrawn(desk.login[0]),
                _ => withdrawn(desk.proofs[0]),
            };
            let entry = proven_grant(&mut desk, ("tab", session), |_| {})?;
            let [a, b, _] = desk.voters;
            let home = desk.home();
            let withdrawal = Desk::removal(gone, &[])?;
            let waiting = if through {
                desk.through(("other-tab", other), (home, None), withdrawal, |_, said| {
                    said.subject = "the owner".into();
                })?
            } else {
                let heard = desk.state_at(b, home, a_grant_for(&desk))?;
                desk.hear(&heard, &[a])?;
                desk.state_at(b, home, a_grant_for(&desk))?;
                desk.state_at(b, home, withdrawal)?
            };
            let before = desk.w.mesh.clone_machine(a)?;
            assert!(matches!(
                desk.w.mesh.deliver(a, &waiting)?,
                Verdict::Pending(_)
            ));
            assert_eq!(desk.unaccepted(a, &entry)?, refusal);
            // The same voter without it accepts.
            desk.accept(before, &entry)?;
        }
    }
    Ok(())
}

/// Anybody can sign a withdrawal that waits for good.
#[test]
fn a_withdrawal_by_a_stranger_stops_no_voter() -> Outcome {
    let mut desk = Desk::new()?;
    let session = owners_session(&mut desk, "tab")?;
    let entry = proven_grant(&mut desk, ("tab", session), |_| {})?;
    let [a, ..] = desk.voters;
    let home = desk.home();
    let stranger = desk.w.mesh.start("stranger")?;
    let plain = Desk::removal(desk.login[0], &[])?;
    let plain = Content::Statement(Box::new(plain));
    let through = Content::Through(Box::new(Through {
        session: entry.header().id(),
        proof: None,
        statement: Desk::removal(desk.login[0], &[])?,
    }));
    let mut last: Option<Entry> = None;
    for content in [&plain, &through] {
        let next = match &last {
            None => desk.w.mesh.forge_content(stranger, home, content)?,
            Some(last) => {
                let after = myko_entry::Link::after(&head_of(last)?).ok_or("a full chain")?;
                desk.w
                    .mesh
                    .forge_at(stranger, Place::Next(after), content)?
            }
        };
        desk.w.mesh.deliver(a, &next)?;
        last = Some(next);
    }
    desk.accept(a, &entry)?;
    assert_eq!(desk.verdict(a, &entry)?, Verdict::Accepted);
    Ok(())
}

/// One voter that had not heard is enough, so a grant stands on a sign-in
/// that was withdrawn. The owner finds it.
#[test]
fn a_node_lists_what_was_accepted_on_a_sign_in_that_is_withdrawn() -> Outcome {
    for gone in 0..4 {
        let mut desk = Desk::new()?;
        let session = owners_session(&mut desk, "tab")?;
        let entry = proven_grant(&mut desk, ("tab", session), |_| {})?;
        let id = entry.header().id();
        let gone = match gone {
            0 => session,
            1 => desk.login[0],
            2 => desk.keys[0],
            _ => desk.proofs[0],
        };
        let [a, _, c] = desk.voters;
        desk.accept(a, &entry)?;
        desk.w.mesh.deliver(c, &entry)?;
        let listed =
            |desk: &Desk| -> Outcome<_> { Ok(desk.w.mesh.node(c)?.accepted_on_withdrawn()?) };
        assert_eq!(listed(&desk)?, []);
        desk.state(desk.home(), Desk::removal(gone, &[])?)?;
        assert_eq!(listed(&desk)?, [(id, vec![gone])]);
        assert_eq!(desk.verdict(c, &entry)?, Verdict::Accepted);
    }
    Ok(())
}

/// The key of a session signs out after every visit. That is no reason to
/// look at what the person said in it.
#[test]
fn a_sign_out_puts_nothing_on_the_list() -> Outcome {
    let mut desk = Desk::new()?;
    let session = owners_session(&mut desk, "tab")?;
    let entry = proven_grant(&mut desk, ("tab", session), |_| {})?;
    let [a, ..] = desk.voters;
    desk.accept(a, &entry)?;
    let out = Content::Statement(Box::new(Desk::removal(session, &[])?));
    let out = desk.said_by("tab", desk.home(), None, &out)?;
    desk.w.mesh.deliver(a, &out)?;
    assert!(desk.w.mesh.node(a)?.session(&session)?.is_none());
    assert_eq!(desk.w.mesh.node(a)?.accepted_on_withdrawn()?, []);
    Ok(())
}

/// A guest holds a grant to write the whole root, and proves that they were
/// there. A control type decides who decides, so the grant must name it.
#[test]
fn a_grant_of_a_whole_root_reaches_no_control_type() -> Outcome {
    let control = TypeName::new(CONTROL, "Later", 1);
    let subject = myko_entry::Subject::Entity("n".into());
    for (scope, reaches) in [
        (Scope::Root, false),
        (Scope::Type(control.clone()), true),
        (
            Scope::Subject {
                ty: control.clone(),
                subject,
            },
            true,
        ),
    ] {
        let mut desk = Desk::new()?;
        let session = desk.session("tab")?;
        let (project, person) = (desk.w.project, desk.person);
        let grant = Statement::Grant(Grant {
            holder: Holder::Principal(person),
            access: Access::Write,
            scope,
            not_before: None,
            not_after: None,
        });
        desk.grant = desk.state(project, grant)?;
        let mut change = desk.change("tab", session, "one")?;
        change.ty = control.clone();
        let nonce = Content::Change(Box::new(change.clone())).proof_nonce(
            (&desk.proofs[0], &desk.login[0]),
            &ChainId::of(&browser("tab").public(), &project),
            None,
        );
        let said = desk.said("proofs", nonce.to_string());
        change.by = ActsBy::Session {
            session,
            grant: Some(desk.grant),
            proof: Some(Box::new(SignIn {
                page: desk.proofs[0],
                login: desk.login[0],
                keys: desk.keys[0],
                token: desk.providers[0].issue(0, said)?,
            })),
        };
        let entry = desk.said_by("tab", project, None, &Content::Change(Box::new(change)))?;
        let [a, ..] = desk.voters;
        let expected = if reaches {
            awaits_a_voter(&entry)
        } else {
            Verdict::Refused(Refusal::OutsideGrant)
        };
        assert_eq!(desk.w.mesh.deliver(a, &entry)?, expected);
    }
    Ok(())
}

/// A person withdraws the login and the provider's keys through one session,
/// before any voter is in reach. Neither keeps the other waiting.
#[test]
fn two_withdrawals_that_wait_do_not_stop_each_other() -> Outcome {
    let mut desk = Desk::new()?;
    let session = owners_session(&mut desk, "tab")?;
    let home = desk.home();
    let mut said = Vec::new();
    for gone in [desk.keys[1], desk.proofs[0], session] {
        let withdrawal = Desk::removal(gone, &[])?;
        let last = said.last().cloned();
        let entry = desk.through(
            ("tab", session),
            (home, last.as_ref()),
            withdrawal,
            |_, said| {
                said.subject = "the owner".into();
            },
        )?;
        said.push(entry);
    }
    let [a, ..] = desk.voters;
    for entry in &said {
        desk.w.mesh.deliver(a, entry)?;
    }
    let grant = {
        let last = said.last().cloned();
        let (project, grant) = (home, a_grant_for(&desk));
        desk.through(
            ("tab", session),
            (project, last.as_ref()),
            grant,
            |_, said| {
                said.subject = "the owner".into();
            },
        )?
    };
    assert_eq!(desk.unaccepted(a, &grant)?, Refusal::SessionOver);
    let [keys, proofs, session] = said.as_slice() else {
        return Err("three withdrawals".into());
    };
    desk.accept(a, keys)?;
    desk.accept(a, session)?;
    // The session is over now, by an accepted word.
    assert_eq!(desk.unaccepted(a, proofs)?, Refusal::SessionOver);
    Ok(())
}

/// A node that signs receipts and has no vote says that the write was there.
/// That does not keep it past a sign-out. The word of a voter does.
#[test]
fn a_receipt_signer_with_no_vote_confirms_nothing_against_an_end() -> Outcome {
    let mut desk = Desk::with(Signs::Receipts)?;
    let session = desk.session("tab")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, c] = desk.voters;
    let write = desk.write("tab", session, None, "one")?;
    desk.hear(&write, &[a, b, c])?;
    let signer = desk.w.mesh.receipt(c, project)?;
    let voter = desk.w.mesh.receipt(b, project)?;
    let out = Content::Statement(Box::new(Desk::removal(session, &[])?));
    let out = desk.said_by("tab", home, None, &out)?;
    desk.hear(&signer, &[a])?;
    desk.w.mesh.deliver(a, &out)?;
    assert_eq!(removed_statement(&desk, a, &write)?, session);
    desk.hear(&voter, &[a])?;
    assert_eq!(desk.verdict(a, &write)?, Verdict::Accepted);
    Ok(())
}

/// The owner withdrew a set of the provider's keys that no session named. The
/// edge states a session again with that set. That ends it, and the edge made
/// the end, though the withdrawal is a voter's.
#[test]
fn an_edge_cuts_no_confirmed_work_with_keys_the_owner_withdrew() -> Outcome {
    for in_the_owners_root in [false, true] {
        let mut desk = Desk::new()?;
        let (home, edge) = (desk.home(), desk.edge);
        let root = if in_the_owners_root {
            home
        } else {
            desk.w.project
        };
        let [a, _, c] = desk.voters;
        let old = desk.issuer_keys(0, 0, 2_000_000)?;
        let withdrawn = desk.state(home, Desk::removal(old, &[])?)?;
        let grant = Statement::Grant(Grant {
            holder: Holder::Principal(desk.person),
            access: Access::Write,
            scope: Scope::Type(note()),
            not_before: None,
            not_after: None,
        });
        desk.grant = desk.state(root, grant)?;
        let right = Right { root, ty: note() };
        let terms = SessionTerms::new(
            (desk.page[0], desk.login[0]),
            browser("tab").public(),
            vec![right],
            WallTime(NOW + 50_000),
        );
        let begun = desk.signed_in(terms)?;
        let first = desk.state_at(edge, home, Statement::Session(begun.clone()))?;
        desk.hear(&first, &desk.everybody())?;
        let session = first.header().id();
        let mut writes: Vec<Entry> = Vec::new();
        for field in ["one", "two"] {
            let change = Content::Change(Box::new(desk.change("tab", session, field)?));
            writes.push(desk.said_by("tab", root, writes.last(), &change)?);
        }
        let [one, two] = writes.as_slice() else {
            return Err("two writes".into());
        };
        desk.hear(one, &[a])?;
        let confirms = desk.w.mesh.receipt(a, root)?;
        let again = Session { keys: old, ..begun };
        let again = desk.forged_next(edge, &first, Statement::Session(again))?;
        for order in [[one, two, &confirms, &again], [&again, &confirms, two, one]] {
            let node = desk.w.mesh.clone_machine(c)?;
            for entry in order {
                desk.w.mesh.deliver(node, entry)?;
            }
            assert!(desk.w.mesh.node(node)?.session(&session)?.is_none());
            assert_eq!(desk.verdict(node, one)?, Verdict::Accepted);
            assert_eq!(
                desk.verdict(node, two)?,
                Verdict::NotInForce(Lapse::Removed {
                    statement: old,
                    removal: withdrawn,
                })
            );
        }
    }
    Ok(())
}

/// A copy of the key made a fork. A receipt of a node with no vote does not
/// say that the write came before it.
#[test]
fn a_receipt_signer_with_no_vote_confirms_nothing_against_a_fork() -> Outcome {
    let mut desk = Desk::with(Signs::Receipts)?;
    let session = desk.session("tab")?;
    let project = desk.w.project;
    let [a, b, c] = desk.voters;
    let one = desk.write("tab", session, None, "one")?;
    desk.hear(&one, &[b, c])?;
    let signer = desk.w.mesh.receipt(c, project)?;
    let voter = desk.w.mesh.receipt(b, project)?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    let twin = desk.write("tab", session, Some(&one), "twin")?;
    for entry in [&one, &two, &twin, &signer] {
        desk.w.mesh.deliver(a, entry)?;
    }
    assert_eq!(
        desk.verdict(a, &one)?,
        Verdict::NotInForce(Lapse::KeyForked { session })
    );
    desk.w.mesh.deliver(a, &voter)?;
    assert_eq!(desk.verdict(a, &one)?, Verdict::Accepted);
    Ok(())
}

/// The voter holds the header of what the thief wrote after the sign-out. In
/// another turn the sign-out waits for the entry before it.
#[test]
fn a_voter_confirms_nothing_past_an_end_that_counts() -> Outcome {
    for waits in [false, true] {
        let mut desk = Desk::new()?;
        let session = desk.session("tab")?;
        let (home, project) = (desk.home(), desk.w.project);
        let [a, _, c] = desk.voters;
        let one = desk.write("tab", session, None, "one")?;
        let two = desk.write("tab", session, Some(&one), "two")?;
        let before = Content::Change(Box::new(desk.change("tab", session, "before")?));
        let before = desk.said_by("tab", home, None, &before)?;
        let out = Content::Statement(Box::new(Desk::removal(session, &[&one])?));
        let out = desk.said_by("tab", home, waits.then_some(&before), &out)?;
        desk.w.mesh.deliver(a, &out)?;
        desk.hear(&one, &[a])?;
        desk.w.mesh.deliver(a, &two)?;
        let late = desk.w.mesh.receipt(a, project)?;
        for entry in [&one, &two, &late, &before, &out] {
            desk.w.mesh.deliver(c, entry)?;
        }
        assert_eq!(desk.verdict(c, &one)?, Verdict::Accepted);
        if waits {
            // The voter had not learned of the end when it signed.
            assert_eq!(desk.verdict(c, &two)?, Verdict::Accepted);
        } else {
            assert_eq!(removed_statement(&desk, c, &two)?, session);
        }
    }
    Ok(())
}

/// An owner withdraws the login of the session they say it in. That is what
/// they meant, so it is no reason to look at the withdrawal itself.
#[test]
fn a_withdrawal_is_not_listed_for_what_it_withdrew() -> Outcome {
    let mut desk = Desk::new()?;
    let session = owners_session(&mut desk, "tab")?;
    let gone = desk.login[0];
    let withdrawal = Desk::removal(gone, &[])?;
    let entry = desk.through(
        ("tab", session),
        (desk.home(), None),
        withdrawal,
        |_, said| {
            said.subject = "the owner".into();
        },
    )?;
    let [a, ..] = desk.voters;
    desk.accept(a, &entry)?;
    assert_eq!(desk.verdict(a, &entry)?, Verdict::Accepted);
    assert_eq!(desk.w.mesh.node(a)?.accepted_on_withdrawn()?, []);
    Ok(())
}

/// Nobody accepted the statement, so it says nothing and there is nothing to
/// look at.
#[test]
fn a_statement_that_waits_for_a_voter_is_not_listed() -> Outcome {
    let mut desk = Desk::new()?;
    let session = owners_session(&mut desk, "tab")?;
    let entry = proven_grant(&mut desk, ("tab", session), |_| {})?;
    let [_, _, c] = desk.voters;
    desk.w.mesh.deliver(c, &entry)?;
    desk.state(desk.home(), Desk::removal(desk.keys[0], &[])?)?;
    assert_eq!(desk.verdict(c, &entry)?, awaits_a_voter(&entry));
    assert_eq!(desk.w.mesh.node(c)?.accepted_on_withdrawn()?, []);
    Ok(())
}

/// A voter that lies accepts what a guest may not say. The statement is
/// refused all the same, so the owner has nothing to withdraw.
#[test]
fn a_refused_statement_is_not_listed_though_a_voter_accepted_it() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let project = desk.w.project;
    let grant = a_grant_for(&desk);
    let entry = desk.through(("tab", session), (project, None), grant, |_, _| {})?;
    let [a, b, _] = desk.voters;
    let accepted = Statement::ProofAccepted(ProofAccepted {
        entry: entry.header().id(),
    });
    let accepted = desk.forged(b, project, accepted)?;
    for one in [&entry, &accepted] {
        desk.w.mesh.deliver(a, one)?;
    }
    desk.state(desk.home(), Desk::removal(desk.login[0], &[])?)?;
    assert!(matches!(desk.verdict(a, &entry)?, Verdict::Refused(_)));
    assert_eq!(desk.w.mesh.node(a)?.accepted_on_withdrawn()?, []);
    Ok(())
}

/// Runs a round of `proposer`'s for `draft`. Once the voters promised, and
/// before any of them is asked to vote, `between` happens.
fn decided_across(
    desk: &mut Desk,
    draft: &Draft,
    mut between: impl FnMut(&mut Desk) -> Outcome,
) -> Outcome<Entry> {
    let [a, ..] = desk.voters;
    let project = desk.w.project;
    let ids = desk
        .voters
        .iter()
        .map(|who| Ok((desk.w.mesh.node(*who)?.id(), *who)))
        .collect::<Outcome<BTreeMap<NodeId, Who>>>()?;
    let own = desk.w.mesh.node(a)?.id();
    let step = desk
        .w
        .mesh
        .node_mut(a)?
        .decide(project, Motion::from(draft), RecordVersion(1))?;
    let mut sent: VecDeque<_> = step.send.into_iter().map(|send| (own, send)).collect();
    let mut is_over = false;
    while let Some((from, (to, message))) = sent.pop_front() {
        if matches!(message, Message::Propose(_)) && !is_over {
            is_over = true;
            between(desk)?;
        }
        let who = *ids.get(&to).ok_or("a voter")?;
        let step = desk.w.mesh.node_mut(who)?.answer(from, message)?;
        if let Some(Decided::Decided {
            entry: Some(entry), ..
        }) = step.outcome
        {
            assert!(is_over, "the end came before the votes");
            return Ok(*entry);
        }
        sent.extend(step.send.into_iter().map(|send| (to, send)));
    }
    Err("nobody decided".into())
}

/// The voters decide a motion, and a motion names no person. So a session that
/// ends between the promise and the vote stops nothing. The entry that carries
/// the decision is the voter's own, and stands. A server that wants the end to
/// count asks [`myko_node::Node::session`] before it proposes.
#[test]
fn a_decision_goes_on_when_the_session_that_asked_for_it_ends() -> Outcome {
    type End = fn(&mut Desk, EntryId) -> Outcome;
    let ends: [End; 3] = [
        |desk, session| {
            let out = Content::Statement(Box::new(Desk::removal(session, &[])?));
            let out = desk.said_by("tab", desk.home(), None, &out)?;
            desk.hear(&out, &desk.everybody())
        },
        |desk, _| {
            let gone = Desk::removal(desk.login[0], &[])?;
            desk.state(desk.home(), gone).map(drop)
        },
        |desk, _| {
            desk.w.mesh.set_now(NOW + 50_001);
            Ok(())
        },
    ];
    for end in ends {
        let mut desk = Desk::new()?;
        let session = desk.session("tab")?;
        let [a, ..] = desk.voters;
        assert!(desk.w.mesh.node(a)?.session(&session)?.is_some());
        let draft = relaxed("n", "title", b"decided")?;
        let entry = decided_across(&mut desk, &draft, |desk| {
            end(desk, session)?;
            for who in desk.voters {
                assert!(desk.w.mesh.node(who)?.session(&session)?.is_none());
            }
            Ok(())
        })?;
        desk.hear(&entry, &desk.everybody())?;
        for who in desk.everybody() {
            assert_eq!(desk.verdict(who, &entry)?, Verdict::Accepted);
        }
        let Opened::Content(Content::Change(change)) = entry.open()? else {
            return Err("a change".into());
        };
        assert_eq!(change.made_for, desk.w.owner);
    }
    Ok(())
}

/// A browser may carry a decision in an entry of its own. That entry is work
/// in the session like any other, and goes with it. The decision does not. A
/// voter carries it again.
#[test]
fn a_decision_outlives_the_session_whose_entry_carried_it() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let project = desk.w.project;
    let [a, ..] = desk.voters;
    let mut draft = relaxed("n", "title", b"decided")?;
    draft.authority = desk.w.mesh.decide(
        desk.w.owner,
        project,
        &draft,
        RecordVersion(1),
        &desk.voters,
    )?;
    let mut change = desk.change("tab", session, "title")?;
    change.edit = draft.edit.clone();
    change.authority = draft.authority.clone();
    let carried = Content::Change(Box::new(change));
    let carried = desk.said_by("tab", project, None, &carried)?;
    desk.hear(&carried, &desk.everybody())?;
    let record = Motion::from(&draft).record(project);
    let finished = desk.w.mesh.node(a)?.newest(&record)?;
    let finished = finished.ok_or("a decided version")?;

    desk.state(desk.home(), Desk::removal(session, &[])?)?;
    assert_eq!(removed_statement(&desk, a, &carried)?, session);
    let again = desk.w.mesh.node_mut(a)?.carry(project, &finished)?;
    desk.hear(&again, &desk.everybody())?;
    for who in desk.everybody() {
        assert_eq!(
            desk.w.mesh.shown(who, project, "n", "title")?,
            Shown::Value(b"decided".to_vec())
        );
    }
    Ok(())
}

/// Nobody but a designated node says that a transaction is at its end, so a
/// change made in a session is part of none and the undo of transactions does
/// not list it. Its person takes it back by writing what was there, over the
/// entry it names. That works from another session at another server, also
/// after the first session ended, and whatever the end left of the change.
#[test]
fn the_person_takes_back_a_change_from_another_session_on_another_server() -> Outcome {
    for (ends_first, is_cut) in [(false, false), (true, false), (true, true), (false, true)] {
        let mut desk = Desk::new()?;
        let (home, project) = (desk.home(), desk.w.project);
        let [a, b, _] = desk.voters;
        let before = desk.w.mesh.write(a, project, "n", "title", b"before")?;
        desk.hear(&before, &desk.everybody())?;
        let first = desk.session("tab")?;
        let mut change = desk.change("tab", first, "title")?;
        change.edit = over(&before, b"mistake")?;
        let mistake = Content::Change(Box::new(change));
        let mistake = desk.said_by("tab", project, None, &mistake)?;
        desk.hear(&mistake, &desk.everybody())?;

        let finished = FinishedTransactions::new(
            NodeId::of_first_key(&browser("tab").public()),
            vec![Finish {
                transaction: "t".into(),
                user: "the person".into(),
            }],
        );
        let finished = Content::FinishedTransactions(finished.ok_or("one transaction")?);
        let finished = desk.said_by("tab", project, Some(&mistake), &finished)?;
        assert_eq!(
            desk.w.mesh.deliver(a, &finished)?,
            Verdict::Refused(Refusal::NotDesignated)
        );

        // The second server serves a page of its own.
        let page = desk.a_page(0, b, false)?;
        let terms = desk.terms("other-tab");
        let terms = SessionTerms::new(
            (page, terms.login),
            terms.key,
            terms.rights().to_vec(),
            terms.not_after,
        );
        let signed_in = desk.signed_in(terms)?;
        let second = desk.state_at(b, home, Statement::Session(signed_in))?;
        desk.hear(&second, &desk.everybody())?;
        let second = second.header().id();

        let last: &[&Entry] = if is_cut { &[] } else { &[&mistake] };
        let out = Content::Statement(Box::new(Desk::removal(first, last)?));
        let out = desk.said_by("tab", home, None, &out)?;
        if ends_first {
            desk.hear(&out, &desk.everybody())?;
        }
        let mut change = desk.change("other-tab", second, "title")?;
        change.edit = over(&mistake, b"before")?;
        let undo = desk.said_by(
            "other-tab",
            project,
            None,
            &Content::Change(Box::new(change)),
        )?;
        desk.hear(&undo, &desk.everybody())?;
        desk.hear(&out, &desk.everybody())?;
        let left = desk.verdict(a, &mistake)?;
        assert_eq!(left == Verdict::Accepted, !is_cut);
        for who in desk.everybody() {
            assert_eq!(desk.verdict(who, &undo)?, Verdict::Accepted);
            // Both sides of a collision hold what was there.
            match desk.w.mesh.shown(who, project, "n", "title")? {
                Shown::Value(value) => assert_eq!(value, b"before"),
                Shown::Collision(sides) if is_cut => assert!(
                    sides
                        .iter()
                        .all(|side| side.value.as_deref() == Some(b"before"))
                ),
                other => return Err(format!("{other:?}").into()),
            }
        }
    }
    Ok(())
}

/// The title as `value`, written by somebody who saw `seen`.
fn over(seen: &Entry, value: &[u8]) -> Outcome<Edit> {
    Ok(Edit::Fields(
        FieldEdits::new(vec![FieldEdit {
            field: "title".into(),
            value: Some(Payload::new(value)),
            seen: Seen::new(vec![seen.header().id()]),
        }])
        .ok_or("one field")?,
    ))
}

/// The owner withdraws the page of a server whose key was taken. It ends every
/// session that began there, and none that began at another server. What a
/// voter confirmed stays. The key begins no session again, dated before or
/// not, and the owner needs no list of the sessions.
#[test]
fn a_server_that_is_withdrawn_takes_its_open_sessions_with_it() -> Outcome {
    let mut desk = Desk::new()?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, _] = desk.voters;
    let elsewhere = desk.a_page(0, b, false)?;
    let sessions = [desk.session("one")?, desk.session("two")?];
    let terms = desk.terms("three");
    let terms = SessionTerms::new(
        (elsewhere, terms.login),
        terms.key,
        terms.rights().to_vec(),
        terms.not_after,
    );
    let signed_in = desk.signed_in(terms)?;
    let other = desk.state_at(b, home, Statement::Session(signed_in))?;
    desk.hear(&other, &desk.everybody())?;
    let other = other.header().id();

    let confirmed = desk.write("one", sessions[0], None, "one")?;
    desk.hear(&confirmed, &desk.everybody())?;
    let receipt = desk.w.mesh.receipt(a, project)?;
    desk.hear(&receipt, &desk.everybody())?;
    let open = [
        desk.write("one", sessions[0], Some(&confirmed), "late")?,
        desk.write("two", sessions[1], None, "two")?,
    ];
    for entry in &open {
        desk.hear(entry, &desk.everybody())?;
    }
    let kept = desk.write("three", other, None, "three")?;
    desk.hear(&kept, &desk.everybody())?;

    let page = desk.page[0];
    desk.state(home, Desk::removal(page, &[])?)?;
    for who in desk.everybody() {
        for session in sessions {
            assert!(desk.w.mesh.node(who)?.session(&session)?.is_none());
        }
        assert!(desk.w.mesh.node(who)?.session(&other)?.is_some());
        assert_eq!(desk.verdict(who, &confirmed)?, Verdict::Accepted);
        assert_eq!(desk.verdict(who, &kept)?, Verdict::Accepted);
        for entry in &open {
            assert_eq!(removed_statement(&desk, who, entry)?, page);
        }
    }
    // The statement is held, and it is no session.
    let signed_in = desk.signed_in(desk.terms("four"))?;
    let stated = desk.forged(desk.edge, home, Statement::Session(signed_in))?;
    let four = stated.header().id();
    let write = desk.write("four", four, None, "four")?;
    for entry in [&stated, &write] {
        desk.w.mesh.deliver(a, entry)?;
    }
    assert!(desk.w.mesh.node(a)?.session(&four)?.is_none());
    assert_eq!(removed_statement(&desk, a, &write)?, page);
    Ok(())
}

/// A voter that had not heard of the end confirms a write, and it stands for
/// good. From the receipt that names the end on, the voter's word finishes
/// nothing more of the session, though it still covers the chain.
/// The ends that a receipt names.
fn ends_named(entry: &Entry) -> Outcome<Vec<EntryId>> {
    match entry.open()? {
        Opened::Content(Content::Receipt(receipt)) => Ok(receipt.ends().to_vec()),
        other => Err(format!("{other:?}").into()),
    }
}

#[test]
fn a_receipt_counts_until_its_signer_names_the_end() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [_, b, c] = desk.voters;
    let one = desk.write("tab", session, None, "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    let out = Content::Statement(Box::new(Desk::removal(session, &[])?));
    let out = desk.said_by("tab", home, None, &out)?;
    desk.w.mesh.deliver(c, &out)?;

    desk.w.mesh.deliver(b, &one)?;
    let unheard = desk.w.mesh.receipt(b, project)?;
    desk.w.mesh.deliver(b, &out)?;
    desk.w.mesh.deliver(b, &two)?;
    let named = desk.w.mesh.receipt(b, project)?;
    assert!(ends_named(&unheard)?.is_empty());
    assert_eq!(ends_named(&named)?, [out.header().id()]);
    for entry in [&one, &two, &unheard, &named] {
        desk.w.mesh.deliver(c, entry)?;
    }
    for who in [b, c] {
        assert_eq!(desk.verdict(who, &one)?, Verdict::Accepted);
        assert_eq!(removed_statement(&desk, who, &two)?, session);
    }
    Ok(())
}

/// The provider still remembers the person and asks nothing. That begins a
/// session, and it proves no statement.
#[test]
fn a_silent_sign_in_begins_a_session_and_proves_nothing() -> Outcome {
    let mut desk = Desk::new()?;
    let terms = desk.terms("tab");
    let mut said = desk.said("sessions", terms.nonce().to_string());
    said.person_seen = None;
    let session = Session {
        token: desk.providers[0].issue(0, said)?,
        keys: desk.keys[0],
        terms,
    };
    let stated = desk.state_at(desk.edge, desk.home(), Statement::Session(session))?;
    desk.hear(&stated, &desk.everybody())?;
    let id = stated.header().id();
    let out = Desk::removal(id, &[])?;
    let silent = desk.through(("tab", id), (desk.home(), None), out, |_, said| {
        said.person_seen = None;
    })?;
    let [a, ..] = desk.voters;
    assert_eq!(desk.w.mesh.deliver(a, &silent)?, UNPROVEN);
    Ok(())
}

/// A server that holds the key of a session can keep a write to itself. It
/// cannot show what came later and leave the gap out.
#[test]
fn a_server_hides_the_end_of_a_chain_and_no_gap_in_it() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let [a, ..] = desk.voters;
    let one = desk.write("tab", session, None, "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    let three = desk.write("tab", session, Some(&two), "three")?;
    desk.hear(&one, &[a])?;
    assert_eq!(desk.verdict(a, &one)?, Verdict::Accepted);
    let verdict = desk.w.mesh.deliver(a, &three)?;
    assert!(matches!(verdict, Verdict::Pending(_)), "{verdict:?}");
    desk.hear(&two, &[a])?;
    assert_eq!(desk.verdict(a, &three)?, Verdict::Accepted);
    Ok(())
}

/// Every end that a signer holds, or that it cannot rule out: one that waits
/// for the entry before it, the header of one, one whose proof no voter
/// accepted, and a second statement of the session under withdrawn keys.
#[test]
fn a_receipt_names_an_end_once_it_counts() -> Outcome {
    // Each gives the end, and whether it counts at the voter.
    type Hears = fn(&mut Desk, &Session, EntryId) -> Outcome<(EntryId, bool)>;
    let ends: [Hears; 5] = [
        |desk, _, session| {
            let first = Content::Statement(Box::new(Desk::removal(desk.login[0], &[])?));
            let first = desk.said_by("tab", desk.home(), None, &first)?;
            let out = Content::Statement(Box::new(Desk::removal(session, &[])?));
            let out = desk.said_by("tab", desk.home(), Some(&first), &out)?;
            let verdict = desk.w.mesh.deliver(desk.voters[0], &out)?;
            assert!(matches!(verdict, Verdict::Pending(_)), "{verdict:?}");
            Ok((out.header().id(), false))
        },
        |desk, _, session| {
            let out = Content::Statement(Box::new(Desk::removal(session, &[])?));
            let out = desk.said_by("tab", desk.home(), None, &out)?;
            desk.w.mesh.deliver_header(desk.voters[0], &out)?;
            Ok((out.header().id(), false))
        },
        |desk, _, session| {
            let other = desk.session("other-tab")?;
            let out = Desk::removal(session, &[])?;
            let out = desk.through(("other-tab", other), (desk.home(), None), out, |_, _| {})?;
            let verdict = desk.w.mesh.deliver(desk.voters[0], &out)?;
            assert_eq!(verdict, awaits_a_voter(&out));
            Ok((out.header().id(), false))
        },
        // The owner withdraws the page through a session of their own.
        |desk, _, _| {
            let owners = owners_session(desk, "owner-tab")?;
            let out = Desk::removal(desk.page[0], &[])?;
            let place = (desk.home(), None);
            let out = desk.through(("owner-tab", owners), place, out, |_, said| {
                said.subject = "the owner".into();
            })?;
            let verdict = desk.w.mesh.deliver(desk.voters[0], &out)?;
            assert_eq!(verdict, awaits_a_voter(&out));
            Ok((out.header().id(), false))
        },
        |desk, begun, session| {
            let old = desk.issuer_keys(0, 0, 2_000_000)?;
            let withdrawn = desk.state(desk.home(), Desk::removal(old, &[])?)?;
            let first = desk.w.mesh.node(desk.edge)?.journal().entry(&session)?;
            let first = first.ok_or("the session")?;
            let Delivery::Full(first) = first.delivery().clone() else {
                return Err("the whole session".into());
            };
            let again = Session {
                keys: old,
                ..begun.clone()
            };
            let again = desk.forged_next(desk.edge, &first, Statement::Session(again))?;
            desk.w.mesh.deliver(desk.voters[0], &again)?;
            Ok((withdrawn, true))
        },
    ];
    for hears in ends {
        let mut desk = Desk::new()?;
        let project = desk.w.project;
        let [a, ..] = desk.voters;
        let begun = desk.signed_in(desk.terms("tab"))?;
        let stated = desk.state_at(desk.edge, desk.home(), Statement::Session(begun.clone()))?;
        desk.hear(&stated, &desk.everybody())?;
        let session = stated.header().id();
        let write = desk.write("tab", session, None, "one")?;
        desk.hear(&write, &[a])?;
        let (end, counts) = hears(&mut desk, &begun, session)?;
        let receipt = desk.w.mesh.receipt(a, project)?;
        assert_eq!(ends_named(&receipt)?.contains(&end), counts);
        // What the voter confirmed before the end counted, it confirmed.
        let stands = desk.verdict(a, &write)? == Verdict::Accepted;
        assert_eq!(stands, !counts);
    }
    Ok(())
}

/// One session is stated under two sets of keys, and something is written in
/// each statement. The owner withdraws either set. A receipt then names all
/// that ends a write in either statement.
#[test]
fn a_receipt_names_the_ends_of_every_statement_of_a_session() -> Outcome {
    for is_first in [true, false] {
        let mut desk = Desk::new()?;
        let project = desk.w.project;
        let [a, _, c] = desk.voters;
        let begun = desk.signed_in(desk.terms("tab"))?;
        let other = Session {
            keys: desk.issuer_keys(0, 0, 2_000_000)?,
            ..begun.clone()
        };
        let [old, new] = [begun.keys, other.keys];
        let mut stated = Vec::new();
        for session in [begun, other] {
            let said = Statement::Session(session);
            let said = desk.state_at(desk.edge, desk.home(), said)?;
            desk.hear(&said, &desk.everybody())?;
            stated.push(said.header().id());
        }
        let [one, two] = stated[..] else {
            return Err("two statements".into());
        };
        let (keys, ended) = if is_first { (old, one) } else { (new, two) };
        let first = desk.write("tab", one, None, "one")?;
        let second = desk.write("tab", two, Some(&first), "two")?;
        desk.hear(&first, &[a, c])?;
        desk.hear(&second, &[a, c])?;
        let end = desk.state(desk.home(), Desk::removal(keys, &[])?)?;
        let receipt = desk.w.mesh.receipt(a, project)?;
        let named = ends_named(&receipt)?;
        assert!(named.contains(&end));
        assert!(named.contains(&ended));
        desk.w.mesh.deliver(c, &receipt)?;
        for write in [&first, &second] {
            let verdict = desk.verdict(c, write)?;
            assert!(matches!(verdict, Verdict::NotInForce(_)), "{verdict:?}");
        }
    }
    Ok(())
}

/// A node holds the end of a session that a voter accepted, and not the provider's keys that the
/// proof of that end names. It can say which entry it lacks, so the write is
/// open until that entry is there.
#[test]
fn a_write_is_open_while_an_end_waits_for_the_keys_its_proof_names() -> Outcome {
    let mut desk = Desk::new()?;
    let [a, b, c] = desk.voters;
    let session = desk.session("tab")?;
    let other = desk.session("other-tab")?;
    let write = desk.write("tab", session, None, "one")?;
    desk.hear(&write, &[a])?;
    let standing = |desk: &Desk| -> Outcome<_> {
        let node = desk.w.mesh.node(a)?;
        Ok(node.standing_of(&write.header().id())?.ok_or("the write")?)
    };
    assert_eq!(standing(&desk)?.lacks, None);

    // Another voter states keys three times, and this node hears of the first.
    let mut keys = Vec::new();
    for end in [1_200_000, 1_500_000, 2_000_000] {
        let stated = IssuerKeys::new(desk.issuer(0)?, vec![Provider::key(0)?], WallTime(end))
            .ok_or("one key")?;
        keys.push(desk.state_at(b, desk.home(), Statement::IssuerKeys(stated))?);
    }
    let [heard, first, second] = &keys[..] else {
        return Err("three statements".into());
    };
    desk.hear(heard, &[a])?;
    let names = second.header().id();
    let end = Desk::removal(session, &[])?;
    let place = (desk.home(), None);
    let end = desk.through(("other-tab", other), place, end, |proof, _| {
        proof.keys = names;
    })?;
    let waits = Verdict::Pending(Awaiting::Statement(names));
    assert_eq!(desk.w.mesh.deliver(a, &end)?, waits);
    // Old keys of a provider could make one that no voter ever accepts.
    assert_eq!(standing(&desk)?.lacks, None);
    for entry in &keys {
        desk.w.mesh.deliver(c, entry)?;
    }
    desk.w.mesh.deliver(c, &end)?;
    let accepted = desk.w.mesh.node_mut(c)?.accept_proof(&end.header().id())?;
    desk.w.mesh.deliver(a, &accepted)?;
    let open = standing(&desk)?;
    assert_eq!((open.verdict, open.lacks), (Verdict::Accepted, Some(names)));

    // The keys are there and have no place yet. It lacks the entry before.
    desk.w.mesh.deliver(a, second)?;
    let open = standing(&desk)?;
    let before = Some(first.header().id());
    assert_eq!((open.verdict, open.lacks), (Verdict::Accepted, before));

    desk.hear(first, &[a])?;
    assert_eq!(removed_statement(&desk, a, &write)?, session);
    Ok(())
}

/// The write of an ended session stands by a voter's receipt. That voter's
/// receipt before it is held as a header. It may name the end, so the answer
/// is not final, and here the content takes the write away.
#[test]
fn a_confirmed_write_is_open_while_an_earlier_receipt_is_a_header() -> Outcome {
    let mut desk = Desk::new()?;
    // The owner's own, so the write needs no grant that could be withdrawn.
    let session = owners_session(&mut desk, "tab")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [_, b, c] = desk.voters;
    let zero = owners_write(&desk, "tab", session, None, "zero")?;
    let one = owners_write(&desk, "tab", session, Some(&zero), "one")?;
    let out = Content::Statement(Box::new(Desk::removal(session, &[])?));
    let out = desk.said_by("tab", home, None, &out)?;
    for entry in [&zero, &out] {
        desk.w.mesh.deliver(b, entry)?;
    }
    let names = desk.w.mesh.receipt(b, project)?;
    desk.w.mesh.deliver(b, &one)?;
    let covers = desk.w.mesh.receipt(b, project)?;

    for entry in [&zero, &one, &out] {
        desk.w.mesh.deliver(c, entry)?;
    }
    desk.w.mesh.deliver_header(c, &names)?;
    desk.w.mesh.deliver(c, &covers)?;
    let standing = desk.w.mesh.node(c)?.standing_of(&one.header().id());
    let standing = standing?.ok_or("the write")?;
    assert_eq!(standing.verdict, Verdict::Accepted);
    assert!(!standing.is_settled());
    assert_eq!(standing.lacks, Some(names.header().id()));
    desk.w.mesh.deliver(c, &names)?;
    assert_eq!(removed_statement(&desk, c, &one)?, session);

    // The end is the last to arrive, at a node that was sure until then.
    let c = desk.w.mesh.clone_machine(desk.edge)?;
    for entry in [&zero, &one] {
        desk.w.mesh.deliver(c, entry)?;
    }
    desk.w.mesh.deliver_header(c, &names)?;
    desk.w.mesh.deliver(c, &covers)?;
    assert_eq!(desk.verdict(c, &one)?, Verdict::Accepted);
    desk.w.mesh.deliver(c, &out)?;
    let standing = desk.w.mesh.node(c)?.standing_of(&one.header().id());
    let standing = standing?.ok_or("the write")?;
    assert_eq!(standing.verdict, Verdict::Accepted);
    assert_eq!(standing.lacks, Some(names.header().id()));
    desk.w.mesh.deliver(c, &names)?;
    assert_eq!(removed_statement(&desk, c, &one)?, session);

    // The end and the receipt that names it are both here as headers.
    let c = desk.w.mesh.clone_machine(desk.edge)?;
    for entry in [&zero, &one] {
        desk.w.mesh.deliver(c, entry)?;
    }
    desk.w.mesh.deliver_header(c, &out)?;
    desk.w.mesh.deliver_header(c, &names)?;
    desk.w.mesh.deliver(c, &covers)?;
    let standing = desk.w.mesh.node(c)?.standing_of(&one.header().id());
    let standing = standing?.ok_or("the write")?;
    assert_eq!(standing.verdict, Verdict::Accepted);
    assert!(!standing.is_settled());
    desk.w.mesh.deliver(c, &names)?;
    desk.w.mesh.deliver(c, &out)?;
    assert_eq!(removed_statement(&desk, c, &one)?, session);
    Ok(())
}

/// A statement whose proof no voter accepted waits for good. A receipt goes
/// past it, so a later write of the session is dated and confirmed.
#[test]
fn a_proof_that_nobody_accepts_keeps_no_later_write_from_being_confirmed() -> Outcome {
    let mut desk = Desk::new()?;
    let session = owners_session(&mut desk, "tab")?;
    let project = desk.w.project;
    let [a, b, _] = desk.voters;
    let waits = proven_grant(&mut desk, ("tab", session), |_| {})?;
    let write = owners_write(&desk, "tab", session, Some(&waits), "one")?;
    for who in [a, b] {
        assert_eq!(desk.w.mesh.deliver(who, &waits)?, awaits_a_voter(&waits));
        assert_eq!(desk.w.mesh.deliver(who, &write)?, Verdict::Accepted);
    }
    let receipt = desk.w.mesh.receipt(a, project)?;
    desk.w.mesh.deliver(b, &receipt)?;
    desk.w.mesh.set_now(NOW + 50_001);
    desk.w.mesh.node_mut(b)?.expire()?;
    assert_eq!(desk.verdict(b, &write)?, Verdict::Accepted);
    Ok(())
}

/// The owner withdraws keys that this session did not name, and names an entry
/// of its chain. The edge states the session again with those keys. The cut is
/// the edge's work, so it takes nothing that a voter confirmed.
#[test]
fn a_session_stated_again_cuts_no_confirmed_work_whatever_the_withdrawal_names() -> Outcome {
    let mut desk = Desk::new()?;
    let (home, project, edge) = (desk.home(), desk.w.project, desk.edge);
    let [a, _, c] = desk.voters;
    let begun = desk.signed_in(desk.terms("tab"))?;
    let first = desk.state_at(edge, home, Statement::Session(begun.clone()))?;
    desk.hear(&first, &desk.everybody())?;
    let session = first.header().id();
    let zero = desk.write("tab", session, None, "zero")?;
    let one = desk.write("tab", session, Some(&zero), "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    for entry in [&zero, &one] {
        desk.hear(entry, &[a])?;
    }
    let confirms = desk.w.mesh.receipt(a, project)?;
    let old = desk.issuer_keys(0, 0, 2_000_000)?;
    desk.state(home, Desk::removal(old, &[&zero])?)?;
    let again = Session { keys: old, ..begun };
    let again = desk.forged_next(edge, &first, Statement::Session(again))?;
    for entry in [&zero, &one, &two, &confirms, &again] {
        desk.w.mesh.deliver(c, entry)?;
    }
    assert_eq!(desk.verdict(c, &one)?, Verdict::Accepted);
    assert_eq!(removed_statement(&desk, c, &two)?, old);
    Ok(())
}

/// A copy of a session's key signs two things under the owner's root. No
/// receipt goes further in any chain of the key, and a node says why.
#[test]
fn a_stop_names_the_fork_in_another_chain_of_a_sessions_key() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, ..] = desk.voters;
    let one = desk.write("tab", session, None, "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    desk.w.mesh.deliver(a, &one)?;
    desk.w.mesh.receipt(a, project)?;
    for on in [desk.login[0], desk.page[0]] {
        let out = Content::Statement(Box::new(Desk::removal(on, &[])?));
        let out = desk.said_by("tab", home, None, &out)?;
        desk.w.mesh.deliver(a, &out)?;
    }
    desk.w.mesh.deliver(a, &two)?;
    let stops = desk.w.mesh.node(a)?.receipt_stops(&project)?;
    let [stop] = stops.as_slice() else {
        return Err(format!("one stop: {stops:?}").into());
    };
    assert_eq!(stop.entry, two.header().id());
    assert!(
        matches!(&stop.by, StoppedBy::Fork(fork) if fork.chain == ChainId::of(&browser("tab").public(), &home)),
        "{stop:?}"
    );
    let receipt = desk.w.mesh.receipt(a, project)?;
    let Opened::Content(Content::Receipt(receipt)) = receipt.open()? else {
        return Err("a receipt".into());
    };
    let chain = one.header().chain();
    let head = receipt.heads().iter().find(|head| head.chain == chain);
    assert_eq!(head.map(|head| head.entry), Some(one.header().id()));
    Ok(())
}

/// A write by the owner in person, who needs no grant.
fn owners_write(
    desk: &Desk,
    name: &str,
    session: EntryId,
    last: Option<&Entry>,
    field: &str,
) -> Outcome<Entry> {
    let mut change = desk.change(name, session, field)?;
    change.made_for = desk.w.owner;
    change.by = ActsBy::Session {
        session,
        grant: None,
        proof: None,
    };
    let change = Content::Change(Box::new(change));
    desk.said_by(name, desk.w.project, last, &change)
}

/// The key of a session writes after the end. A node that signs receipts and
/// has no vote dates that inside the time, whether its clock is wrong or it
/// lies. Only a voter says when something was there.
#[test]
fn a_receipt_signer_with_no_vote_gives_an_ended_session_no_time() -> Outcome {
    let mut desk = Desk::with(Signs::Receipts)?;
    let session = desk.session("tab")?;
    let project = desk.w.project;
    let [a, b, c] = desk.voters;
    let in_time = desk.write("tab", session, None, "one")?;
    desk.hear(&in_time, &[a, b, c])?;
    let by_the_signer = desk.w.mesh.receipt(c, project)?;
    desk.hear(&by_the_signer, &[a, b])?;
    // The word of that node leaves the write open, and the clock decides.
    let standing = |desk: &Desk, at: Who, entry: &Entry| -> Outcome<_> {
        let node = desk.w.mesh.node(at)?;
        Ok(node.standing_of(&entry.header().id())?.ok_or("the write")?)
    };
    assert!(standing(&desk, a, &in_time)?.provisional);

    desk.w.mesh.set_now(NOW + 50_001);
    let late = desk.write("tab", session, Some(&in_time), "late")?;
    let expired = Verdict::NotInForce(Lapse::Expired { statement: session });
    for who in [a, b] {
        desk.w.mesh.expire(who)?;
        assert_eq!(desk.w.mesh.deliver(who, &late)?, expired);
    }
    desk.w.mesh.set_now(NOW + 10);
    desk.w.mesh.deliver(c, &late)?;
    let dated_back = desk.w.mesh.receipt(c, project)?;
    desk.w.mesh.set_now(NOW + 50_001);
    for who in [a, b] {
        desk.hear(&dated_back, &[who])?;
        assert_eq!(desk.verdict(who, &late)?, expired);
        assert_eq!(desk.verdict(who, &in_time)?, expired);
    }

    // A voter that held the first write in time says so, and that settles it.
    let node = desk.w.mesh.clone_machine(a)?;
    desk.w.mesh.set_now(NOW + 20);
    let by_a_voter = desk.w.mesh.receipt(node, project)?;
    desk.w.mesh.set_now(NOW + 50_001);
    desk.hear(&by_a_voter, &[b])?;
    assert!(standing(&desk, b, &in_time)?.is_settled());
    Ok(())
}

/// A late write waits for no receipt of a signer with no vote. Its word would
/// change nothing, so a node that holds its header lacks nothing.
#[test]
fn a_late_write_lacks_the_receipt_of_a_voter_and_of_nobody_else() -> Outcome {
    let mut desk = Desk::with(Signs::Receipts)?;
    let session = desk.session("tab")?;
    let project = desk.w.project;
    let [a, b, c] = desk.voters;
    let write = desk.write("tab", session, None, "one")?;
    desk.hear(&write, &[a, b, c])?;
    let by_the_signer = desk.w.mesh.receipt(c, project)?;
    let by_a_voter = desk.w.mesh.receipt(b, project)?;
    desk.w.mesh.set_now(NOW + 50_001);
    desk.w.mesh.expire(a)?;
    for (receipt, is_a_voters) in [(by_the_signer, false), (by_a_voter, true)] {
        desk.w.mesh.deliver_header(a, &receipt)?;
        let standing = desk.w.mesh.node(a)?.standing_of(&write.header().id());
        let standing = standing?.ok_or("the write")?;
        assert_eq!(
            standing.verdict,
            Verdict::NotInForce(Lapse::Expired { statement: session })
        );
        assert_eq!(standing.lacks, is_a_voters.then(|| receipt.header().id()));
    }
    Ok(())
}

/// The key of an ended session of the owner's signs one entry that nobody
/// keeps whole, here for the name in its token. Every node holds the header
/// for good, and it says nothing about what anybody else wrote.
#[test]
fn what_a_sessions_key_hides_keeps_nobody_elses_work_unsettled() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let owners = owners_session(&mut desk, "owner-tab")?;
    let write = desk.write("tab", session, None, "one")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, c] = desk.voters;
    desk.hear(&write, &[a, b, c])?;
    let confirmed = desk.w.mesh.receipt(a, project)?;
    desk.hear(&confirmed, &[b])?;
    let own = desk.w.mesh.write(a, project, "n", "own", b"own")?;
    desk.hear(&own, &[b])?;
    let is_sure = |desk: &Desk| -> Outcome<bool> {
        let mut sure = true;
        for entry in [&write, &own] {
            let standing = desk.w.mesh.node(b)?.standing_of(&entry.header().id());
            sure &= standing?.ok_or("the write")?.is_settled();
        }
        Ok(sure)
    };
    assert!(is_sure(&desk)?);
    let out = Content::Statement(Box::new(Desk::removal(owners, &[])?));
    let out = desk.said_by("owner-tab", home, None, &out)?;
    desk.hear(&out, &[a, b])?;
    for root in [project, home] {
        let after = (root == home).then_some(&out);
        let grant = a_grant_for(&desk);
        let named = desk.through(("owner-tab", owners), (root, after), grant, |_, said| {
            said.subject = "the owner".into();
            said.mail = Some("someone@mail.example".into());
        })?;
        assert!(matches!(
            desk.w.mesh.deliver(b, &named)?,
            Verdict::Refused(Refusal::UnexpectedClaim { .. })
        ));
        assert_eq!(desk.verdict(b, &named)?, Verdict::Withheld);
        assert!(is_sure(&desk)?, "after a header under {root}");
    }
    Ok(())
}

/// The grant of the person ends before the session does, and the key writes
/// after that. A signer of receipts that has no vote dates the write inside the
/// grant's time. No node goes by it.
#[test]
fn a_receipt_signer_with_no_vote_gives_a_sessions_write_no_time_in_an_ended_grant() -> Outcome {
    let mut desk = Desk::with(Signs::Receipts)?;
    let (project, person) = (desk.w.project, desk.person);
    let limited = desk.state(
        project,
        Statement::Grant(Grant {
            holder: Holder::Principal(person),
            access: Access::Write,
            scope: Scope::Type(note()),
            not_before: None,
            not_after: Some(WallTime(NOW + 1_000)),
        }),
    )?;
    desk.grant = limited;
    let session = desk.session("tab")?;
    let [a, b, c] = desk.voters;
    desk.w.mesh.set_now(NOW + 2_000);
    let late = desk.write("tab", session, None, "late")?;
    let expired = Verdict::NotInForce(Lapse::Expired { statement: limited });
    for who in [a, b] {
        desk.w.mesh.expire(who)?;
        assert_eq!(desk.w.mesh.deliver(who, &late)?, expired);
    }
    desk.w.mesh.set_now(NOW + 10);
    desk.w.mesh.deliver(c, &late)?;
    let dated_back = desk.w.mesh.receipt(c, project)?;
    desk.w.mesh.set_now(NOW + 2_000);
    desk.hear(&dated_back, &[a, b])?;
    for who in [a, b] {
        assert_eq!(desk.verdict(who, &late)?, expired);
    }
    // The receipt of a voter whose clock is right dates it past the grant.
    let by_a_voter = desk.w.mesh.receipt(a, project)?;
    desk.hear(&by_a_voter, &[b])?;
    for now in [NOW + 2_000, NOW + 60_000] {
        desk.w.mesh.set_now(now);
        for who in [a, b] {
            desk.w.mesh.expire(who)?;
            assert_eq!(desk.verdict(who, &late)?, expired);
        }
    }
    Ok(())
}

/// The server where the session began shows the voters a header first. The
/// person works and the voters sign receipts. Long after, the server shows
/// that the header ends the session.
#[test]
fn an_end_shown_as_a_header_first_takes_no_confirmed_work_later() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, c] = desk.voters;
    let end = desk.forged(desk.edge, home, Desk::removal(session, &[])?)?;
    for who in [a, b, c] {
        desk.w.mesh.deliver_header(who, &end)?;
    }
    let one = desk.write("tab", session, None, "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    desk.hear(&one, &[a, b, c])?;
    desk.hear(&two, &[a, b, c])?;
    for who in [a, b, c] {
        let receipt = desk.w.mesh.receipt(who, project)?;
        desk.hear(&receipt, &[a, b, c])?;
    }
    desk.w.mesh.set_now(NOW + 10_000_000);
    for who in [a, b, c] {
        desk.w.mesh.expire(who)?;
        assert_eq!(desk.w.mesh.deliver(who, &end)?, Verdict::Accepted);
        assert_eq!(desk.verdict(who, &one)?, Verdict::Accepted);
        assert_eq!(desk.verdict(who, &two)?, Verdict::Accepted);
    }
    // What comes after the end is not confirmed by a voter that read it.
    let three = desk.write("tab", session, Some(&two), "three")?;
    for who in [a, b] {
        desk.w.mesh.deliver(who, &three)?;
        desk.w.mesh.receipt(who, project)?;
        assert!(matches!(desk.verdict(who, &three)?, Verdict::NotInForce(_)));
    }
    Ok(())
}

/// One voter knew of the end when it signed, and two did not. What one of the
/// two confirmed stays at every node, in whatever order a node hears of it.
/// What only the first saw goes.
#[test]
fn a_write_stays_when_one_voter_confirmed_it_before_it_learned_of_the_end() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let (home, project) = (desk.home(), desk.w.project);
    let [a, b, c] = desk.voters;
    let fresh = desk.w.mesh.clone_machine(desk.device)?;
    let one = desk.write("tab", session, None, "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    let end = desk.forged(desk.edge, home, Desk::removal(session, &[])?)?;
    desk.hear(&end, &[a])?;
    let mut said = vec![one.clone(), two.clone(), end.clone()];
    for (who, heard) in [(a, vec![&one, &two]), (b, vec![&one]), (c, vec![&one])] {
        for entry in heard {
            desk.w.mesh.deliver(who, entry)?;
        }
        said.push(desk.w.mesh.receipt(who, project)?);
    }
    // One that did not know learns of it, and confirms no more.
    desk.hear(&end, &[b])?;
    desk.w.mesh.deliver(b, &two)?;
    said.push(desk.w.mesh.receipt(b, project)?);
    for turn in 0..said.len() {
        for backward in [false, true] {
            let node = desk.w.mesh.clone_machine(fresh)?;
            said.rotate_left(1);
            let mut order: Vec<&Entry> = said.iter().collect();
            if backward {
                order.reverse();
            }
            for entry in order.iter().chain(&order) {
                desk.w.mesh.deliver(node, entry)?;
            }
            assert_eq!(desk.verdict(node, &one)?, Verdict::Accepted, "{turn}");
            assert_eq!(removed_statement(&desk, node, &two)?, session);
        }
    }
    Ok(())
}

/// The owner granted something in a session. The holder of the session's key
/// signs a second entry in the same place, years later. What voters confirmed
/// under the grant stays, and so does the grant.
#[test]
fn a_forked_key_takes_back_no_grant_that_a_voter_accepted() -> Outcome {
    let mut desk = Desk::new()?;
    let owners = owners_session(&mut desk, "owner-tab")?;
    let project = desk.w.project;
    let [a, b, c] = desk.voters;
    let grant = a_grant_for(&desk);
    let place = (project, None);
    let grant = desk.through(("owner-tab", owners), place, grant, |_, said| {
        said.subject = "the owner".into();
    })?;
    desk.accept(a, &grant)?;
    for who in desk.everybody() {
        desk.w.mesh.deliver(who, &grant)?;
    }
    let mut change = desk.w.mesh.change(
        desk.device,
        desk.person,
        relaxed("n", "title", b"under the grant")?,
    )?;
    change.by = ActsBy::Grant {
        grant: grant.header().id(),
        list: ListVersion::FIRST,
    };
    let write =
        desk.w
            .mesh
            .forge_content(desk.device, project, &Content::Change(Box::new(change)))?;
    desk.hear(&write, &[a, b, c])?;
    let receipt = desk.w.mesh.receipt(b, project)?;
    desk.hear(&receipt, &[a, c])?;
    let twin = Content::Change(Box::new(desk.change("owner-tab", owners, "twin")?));
    let twin = desk.said_by("owner-tab", project, None, &twin)?;
    for who in [a, b, c] {
        desk.w.mesh.deliver(who, &twin)?;
        assert_eq!(desk.verdict(who, &write)?, Verdict::Accepted);
    }
    Ok(())
}

/// A grant for the person of the desk that begins at `begins`.
fn grant_from(desk: &Desk, begins: u64) -> Statement {
    Statement::Grant(Grant {
        holder: Holder::Principal(desk.person),
        access: Access::Write,
        scope: Scope::Type(note()),
        not_before: Some(WallTime(begins)),
        not_after: None,
    })
}

/// The session ends before the grant of the person begins. A voter covers the
/// write in the time of the session, and another in the time of the grant. No
/// receipt lies in both, so it never counts.
#[test]
fn a_write_does_not_count_when_the_session_ended_before_the_right_began() -> Outcome {
    for signs_out in [false, true] {
        let mut desk = Desk::new()?;
        let (home, project) = (desk.home(), desk.w.project);
        let begins = NOW + 100_000;
        let later = desk.state(project, grant_from(&desk, begins))?;
        desk.grant = later;
        let session = desk.session("tab")?;
        let [a, b, c] = desk.voters;
        let early = desk.write("tab", session, None, "early")?;
        for who in [a, b, c] {
            let verdict = desk.w.mesh.deliver(who, &early)?;
            let not_yet = Lapse::NotYet { statement: later };
            assert_eq!(verdict, Verdict::NotInForce(not_yet));
        }
        let in_session = desk.w.mesh.receipt(a, project)?;
        desk.hear(&in_session, &[b, c])?;
        if signs_out {
            let out = Content::Statement(Box::new(Desk::removal(session, &[])?));
            let out = desk.said_by("tab", home, None, &out)?;
            desk.hear(&out, &[a, b, c])?;
        }
        desk.w.mesh.set_now(begins + 1_000);
        for who in [a, b, c] {
            desk.w.mesh.expire(who)?;
        }
        let after = desk.w.mesh.receipt(b, project)?;
        desk.hear(&after, &[a, c])?;
        let expired = Verdict::NotInForce(Lapse::Expired { statement: session });
        for who in [a, b, c] {
            assert_eq!(desk.verdict(who, &early)?, expired, "{who:?}");
            desk.w.mesh.restart(who)?;
            assert_eq!(desk.verdict(who, &early)?, expired, "{who:?} restarted");
            assert_eq!(
                desk.w.mesh.shown(who, project, "n", "early")?,
                Shown::Unknown
            );
        }
    }
    Ok(())
}

/// The grant begins inside the time of the session. A receipt that lies in both
/// makes the write count, and it stays when both are over.
#[test]
fn a_write_counts_by_one_receipt_in_the_time_of_the_session_and_of_the_right() -> Outcome {
    let mut desk = Desk::new()?;
    let project = desk.w.project;
    let later = desk.state(project, grant_from(&desk, NOW + 10_000))?;
    desk.grant = later;
    let session = desk.session("tab")?;
    let [a, b, _] = desk.voters;
    let early = desk.write("tab", session, None, "early")?;
    for who in [a, b] {
        desk.w.mesh.deliver(who, &early)?;
    }
    let before = desk.w.mesh.receipt(a, project)?;
    desk.w.mesh.deliver(b, &before)?;
    let not_yet = Verdict::NotInForce(Lapse::NotYet { statement: later });
    assert_eq!(desk.verdict(b, &early)?, not_yet);
    desk.w.mesh.set_now(NOW + 20_000);
    let after = desk.w.mesh.receipt(b, project)?;
    desk.w.mesh.deliver(a, &after)?;
    desk.w.mesh.set_now(NOW + 1_000_000);
    for who in [a, b] {
        desk.w.mesh.expire(who)?;
        assert_eq!(desk.verdict(who, &early)?, Verdict::Accepted, "{who:?}");
    }
    Ok(())
}

/// What one voter confirmed of a session stays, though the key of the session
/// signs a second entry with an old number a year later. The second entry never
/// counts, whichever of the two a node hears first.
#[test]
fn a_late_second_entry_takes_nothing_that_one_voter_confirmed() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let project = desk.w.project;
    let [a, b, c] = desk.voters;
    let one = desk.write("tab", session, None, "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    let three = desk.write("tab", session, Some(&two), "three")?;
    let twin = desk.write("tab", session, Some(&one), "twin")?;
    desk.hear(&one, &[a])?;
    desk.hear(&two, &[a])?;
    let receipt = desk.w.mesh.receipt(a, project)?;
    desk.hear(&three, &[a])?;
    desk.w.mesh.set_now(NOW + 31_536_000_000);
    // The voter holds the third entry and signed no receipt for it.
    let in_order = [&one, &two, &three, &receipt, &twin];
    let twin_first = [&one, &twin, &two, &three, &receipt];
    let receipt_first = [&receipt, &twin, &three, &two, &one];
    for (who, order) in [(a, in_order), (b, twin_first), (c, receipt_first)] {
        for entry in order {
            desk.w.mesh.deliver(who, entry)?;
        }
        for again in [false, true] {
            if again {
                desk.w.mesh.restart(who)?;
            }
            assert_eq!(desk.verdict(who, &one)?, Verdict::Accepted, "{who:?}");
            assert_eq!(desk.verdict(who, &two)?, Verdict::Accepted, "{who:?}");
            assert_eq!(desk.verdict(who, &three)?, Verdict::Held, "{who:?}");
            let twin = desk.verdict(who, &twin)?;
            assert!(matches!(twin, Verdict::Forked(_)), "{who:?} {twin:?}");
        }
    }
    Ok(())
}

/// Two voters each confirmed another of the two entries. Then one voter is not
/// enough for either, in any order. The third voter decides by the majority.
#[test]
fn a_majority_decides_between_two_entries_that_voters_confirmed() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let project = desk.w.project;
    let [a, b, c] = desk.voters;
    let one = desk.write("tab", session, None, "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    let three = desk.write("tab", session, Some(&two), "three")?;
    let twin = desk.write("tab", session, Some(&one), "twin")?;
    desk.hear(&one, &[a, b])?;
    desk.hear(&two, &[a])?;
    desk.hear(&three, &[a])?;
    desk.hear(&twin, &[b])?;
    let for_two = desk.w.mesh.receipt(a, project)?;
    let for_twin = desk.w.mesh.receipt(b, project)?;
    let orders = [
        [&one, &two, &three, &for_two, &twin, &for_twin],
        [&for_twin, &twin, &one, &for_two, &three, &two],
        [&one, &twin, &two, &for_twin, &for_two, &three],
    ];
    for (who, order) in [a, b, desk.edge].into_iter().zip(orders) {
        for entry in order {
            desk.w.mesh.deliver(who, entry)?;
        }
        assert_eq!(desk.verdict(who, &one)?, Verdict::Accepted, "{who:?}");
        for entry in [&two, &three, &twin] {
            let verdict = desk.verdict(who, entry)?;
            let is_out = matches!(verdict, Verdict::Forked(_) | Verdict::Held);
            assert!(is_out, "{who:?} {verdict:?}");
        }
    }
    // The third voter saw one of them alone before it heard of the other.
    for entry in [&one, &two] {
        desk.w.mesh.deliver(c, entry)?;
    }
    let deciding = desk.w.mesh.receipt(c, project)?;
    for entry in [&three, &twin, &for_twin, &for_two] {
        desk.w.mesh.deliver(c, entry)?;
    }
    for who in [a, b, c, desk.edge] {
        desk.w.mesh.deliver(who, &deciding)?;
        assert_eq!(desk.verdict(who, &two)?, Verdict::Accepted, "{who:?}");
        let verdict = desk.verdict(who, &twin)?;
        assert!(matches!(verdict, Verdict::Forked(_)), "{who:?} {verdict:?}");
    }
    Ok(())
}

/// The word of one voter holds a whole branch of a browser, whatever a node can
/// read of it. A header in it is not held back while what follows it stands.
#[test]
fn one_voter_holds_the_headers_of_a_browsers_branch_too() -> Outcome {
    let mut desk = Desk::new()?;
    let session = desk.session("tab")?;
    let project = desk.w.project;
    let [a, _, c] = desk.voters;
    let one = desk.write("tab", session, None, "one")?;
    let two = desk.write("tab", session, Some(&one), "two")?;
    let three = desk.write("tab", session, Some(&two), "three")?;
    let twin = desk.write("tab", session, Some(&one), "twin")?;
    for entry in [&one, &two, &three] {
        desk.hear(entry, &[a])?;
    }
    let confirms = desk.w.mesh.receipt(a, project)?;
    for headers in [vec![&two], vec![&one, &two], vec![&one, &two, &three]] {
        let node = desk.w.mesh.clone_machine(c)?;
        for entry in [&twin, &one, &two, &three, &confirms] {
            if headers.contains(&entry) {
                desk.w.mesh.deliver_header(node, entry)?;
            } else {
                desk.w.mesh.deliver(node, entry)?;
            }
        }
        // Nothing here can be read but the second entry, which is of the chain
        // as well. So the node knows all the same whose chain it is.
        for entry in [&one, &two, &three] {
            let is_header = headers.contains(&entry);
            let stands = if is_header {
                Verdict::Withheld
            } else {
                Verdict::Accepted
            };
            assert_eq!(
                desk.verdict(node, entry)?,
                stands,
                "{} headers",
                headers.len()
            );
        }
        for entry in headers {
            desk.w.mesh.deliver(node, entry)?;
            assert_eq!(desk.verdict(node, entry)?, Verdict::Accepted);
        }
        let verdict = desk.verdict(node, &twin)?;
        assert!(matches!(verdict, Verdict::Forked(_)), "{verdict:?}");
    }
    // Here all are headers, and what says whose chain it is comes last.
    let node = desk.w.mesh.clone_machine(c)?;
    for entry in [&twin, &one, &two, &three] {
        desk.w.mesh.deliver_header(node, entry)?;
    }
    desk.w.mesh.deliver(node, &confirms)?;
    assert!(matches!(desk.verdict(node, &two)?, Verdict::Forked(_)));
    desk.w.mesh.deliver(node, &three)?;
    assert_eq!(desk.verdict(node, &two)?, Verdict::Withheld);
    assert_eq!(desk.verdict(node, &three)?, Verdict::Accepted);
    Ok(())
}

/// A voter signs in with its own key, and that key signs two entries with one
/// number. The chain is a voter's, so the word of one voter decides nothing.
#[test]
fn the_chain_of_a_voter_needs_a_majority_though_its_key_signs_in() -> Outcome {
    let mut desk = Desk::new()?;
    let project = desk.w.project;
    let [a, b, _] = desk.voters;
    let key = desk.w.mesh.key(b)?;
    let mut terms = desk.terms("tab");
    terms.key = key.public();
    let signed = desk.signed_in(terms)?;
    let session = desk.state_at(desk.edge, desk.home(), Statement::Session(signed))?;
    desk.hear(&session, &[a, b])?;
    let place = desk.w.mesh.next_place(b, &key.public(), project)?;
    let mut wrote = Vec::new();
    for field in ["one", "twin"] {
        let mut change = desk.change("tab", session.header().id(), field)?;
        change.writer = desk.w.mesh.node(b)?.id();
        let content = Content::Change(Box::new(change));
        wrote.push(desk.w.mesh.forge_with_key(&key, b, place, &content)?);
    }
    let [one, twin] = wrote.as_slice() else {
        return Err("two entries".into());
    };
    assert_eq!(desk.w.mesh.deliver(a, one)?, Verdict::Accepted);
    desk.w.mesh.receipt(a, project)?;
    desk.w.mesh.deliver(a, twin)?;
    let verdict = desk.verdict(a, one)?;
    assert!(matches!(verdict, Verdict::Forked(_)), "{verdict:?}");
    Ok(())
}
