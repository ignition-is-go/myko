//! Undo for a person who acts through sessions.
//!
//! The person has no node. They sign in at servers that they do not own, with
//! either of two accounts. Each session is held by a node of its own, as a
//! browser is one, and a test decides which entries reach which node.

#![allow(clippy::panic_in_result_fn)]

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::Arc,
};

use myko::item::item_origin;
use myko_entry::{
    Access, ActsBy, Authority, ChainId, Change, Content, Delivery, Edit, EntityRef, Entry, EntryId,
    FieldEdit, FieldEdits, Finish, FinishedInSession, FinishedParts, Grant, Height, Holder,
    IssuerKeys, Login, Millis, NodeId, Opened, Operation, Origin, Payload, PrincipalId,
    RecordVersion, Removal, Removed, Right, Root, Scope, Seen, SessionTerms, SignInPage,
    Signer as _, SignsInFor, Statement, Subject, TypeName, Undoes, WallTime,
};
use myko_journal::{Journal as _, Shelf};
use myko_node::{
    Awaiting, Build, Clock, Draft, Entropy, Env, Identity, Lapse, Node, Refusal as Refused, Shown,
    Verdict, WriteError,
};
use myko_node_store::reversal::{
    Asked, Did, Doer, Done, Histories, Older, Parts, Refusal, UndoRefused, Undone, done_by, undo,
};
use myko_proof_slice::{
    EVERY_ROLE, Outcome, Who, World, note,
    provider::{Provider, Said},
    relaxed,
};
use myko_sign_in::talk::{Welcome, begin, read_only};

const NOW: u64 = 100_000;
const LONGEST: u64 = 60_000;
const SLACK: Millis = Millis(1000);

/// One session, and the node that holds its key.
#[derive(Clone, Copy)]
struct Tab {
    node: Who,
    session: EntryId,
    person: PrincipalId,
}

impl Tab {
    fn did(&self, transaction: &str) -> Did {
        Did {
            transaction: transaction.into(),
            by: Doer::Person {
                person: self.person,
                session: self.session,
            },
        }
    }
}

/// An owner with two voters, two servers of strangers, and two people whom
/// the owner's first node invited.
struct Town {
    w: World,
    voter: Who,
    second: Who,
    servers: [Who; 2],
    guest: PrincipalId,
    friend: PrincipalId,
    providers: [Provider; 2],
    /// By server.
    pages: [EntryId; 2],
    /// The logins of the guest by provider, and those of the friend and of a
    /// third person.
    logins: Vec<(EntryId, PrincipalId)>,
    /// What each of the three may write.
    grants: BTreeMap<PrincipalId, EntryId>,
}

fn task() -> TypeName {
    TypeName::new(&note().package, "Task", 1)
}

fn set(ty: TypeName, id: &str, fields: &[(&str, &str)]) -> Outcome<Draft> {
    let edits = fields
        .iter()
        .map(|(field, value)| FieldEdit {
            field: (*field).into(),
            value: Some(Payload::new(value.as_bytes())),
            seen: Seen::default(),
        })
        .collect();
    Ok(Draft {
        ty,
        subject: Subject::Entity(id.into()),
        edit: Edit::Fields(FieldEdits::new(edits).ok_or("a field")?),
        authority: Authority::Relaxed,
    })
}

fn origin(transaction: &str, undoes: Option<Undoes>) -> Origin {
    Origin {
        transaction: transaction.into(),
        operation: Some(Operation {
            command: "Edit".into(),
            user: None,
            undoes,
            client: None,
            lineage: Vec::new(),
        }),
    }
}

fn ids(entries: &[Entry]) -> Vec<EntryId> {
    entries.iter().map(|entry| entry.header().id()).collect()
}

impl Town {
    fn new() -> Outcome<Self> {
        let (mut w, [voter, second]) = World::with([("a", EVERY_ROLE), ("b", EVERY_ROLE)])?;
        // The inviter founds each person, since they have no node to do it.
        let (guest, _) = w.mesh.found_principal(voter, &[(voter, EVERY_ROLE)])?;
        let (friend, _) = w.mesh.found_principal(voter, &[(voter, EVERY_ROLE)])?;
        let (third, _) = w.mesh.found_principal(voter, &[(voter, EVERY_ROLE)])?;
        let servers = [w.mesh.start("near")?, w.mesh.start("far")?];
        w.mesh.set_now(NOW);
        let providers = [
            Provider::new("https://one.example"),
            Provider::new("https://two.example"),
        ];
        let home = Root::Principal(w.owner);
        let state = |w: &mut World, root, statement| -> Outcome<EntryId> {
            let entry = w.mesh.node_mut(voter)?.state(root, statement)?;
            Ok(entry.header().id())
        };
        let mut logins = Vec::new();
        for (at, person) in [(0, guest), (1, guest), (0, friend), (1, third)] {
            let provider = providers.get(at).ok_or("a provider")?;
            let login = state(
                &mut w,
                home,
                Statement::Login(Login {
                    principal: person,
                    issuer: Arc::clone(&provider.issuer),
                    subject: Self::account(person),
                }),
            )?;
            logins.push((login, person));
        }
        let mut pages = Vec::new();
        for (provider, server) in providers.iter().zip(servers) {
            let keys = IssuerKeys::new(
                Arc::clone(&provider.issuer),
                vec![Provider::key(0)?],
                WallTime(1_000_000),
            );
            let keys = keys.ok_or("one key")?;
            state(&mut w, home, Statement::IssuerKeys(keys))?;
            let page = SignInPage {
                node: w.mesh.node(server)?.id(),
                issuer: Arc::clone(&provider.issuer),
                client: "sessions".into(),
                signs_in_for: SignsInFor::Sessions {
                    longest: Millis(LONGEST),
                },
            };
            pages.push(state(&mut w, home, Statement::SignInPage(page))?);
        }
        let project = w.project;
        let mut grants = BTreeMap::new();
        for person in [guest, friend, third] {
            let grant = state(
                &mut w,
                project,
                Statement::Grant(Grant {
                    holder: Holder::Principal(person),
                    access: Access::Write,
                    scope: Scope::Type(note()),
                    not_before: None,
                    not_after: None,
                }),
            )?;
            grants.insert(person, grant);
        }
        let mut town = Self {
            w,
            voter,
            second,
            servers,
            guest,
            friend,
            providers,
            pages: pages.try_into().map_err(|_| "two pages")?,
            logins,
            grants,
        };
        for to in [second, servers[0], servers[1]] {
            town.copy(voter, to)?;
        }
        Ok(town)
    }

    fn account(person: PrincipalId) -> Arc<str> {
        format!("the account of {person}").into()
    }

    /// Hands `to` every entry of `from`, until none is new.
    fn copy(&mut self, from: Who, to: Who) -> Outcome {
        self.copy_but(from, to, &[])
    }

    /// The same, where `to` gets the entries `hidden` as headers alone.
    fn copy_but(&mut self, from: Who, to: Who, hidden: &[EntryId]) -> Outcome {
        let mut entries = Vec::new();
        for record in self.w.mesh.snapshot(from)?.records() {
            if let Delivery::Full(entry) = record.delivery() {
                entries.push(entry.clone());
            }
        }
        for _ in 0..3 {
            for entry in &entries {
                if hidden.contains(&entry.header().id()) {
                    self.w.mesh.deliver_header(to, entry)?;
                } else {
                    self.w.mesh.deliver(to, entry)?;
                }
            }
        }
        Ok(())
    }

    /// Everybody named holds what each of the others holds.
    fn share(&mut self, all: &[Who]) -> Outcome {
        for from in all {
            for to in all {
                if from != to {
                    self.copy(*from, *to)?;
                }
            }
        }
        Ok(())
    }

    fn rights(&self) -> Vec<Right> {
        [note(), task()]
            .map(|ty| Right {
                root: self.w.project,
                ty,
            })
            .to_vec()
    }

    /// Signs the person of a login in at a server, with a new node for the
    /// browser. The server gives what the person holds of what its service
    /// declares.
    fn sign_in(&mut self, name: &str, server: usize, login: usize) -> Outcome<Tab> {
        self.sign_in_for(name, server, login, self.rights())
    }

    fn sign_in_for(
        &mut self,
        name: &str,
        server: usize,
        login: usize,
        declares: Vec<Right>,
    ) -> Outcome<Tab> {
        let at = *self.servers.get(server).ok_or("a server")?;
        let node = self.w.mesh.start(name)?;
        let key = self.w.mesh.key(node)?.public();
        let page = *self.pages.get(server).ok_or("a page")?;
        let (login_id, person) = *self.logins.get(login).ok_or("a login")?;
        let provider = self.providers.get_mut(server).ok_or("a provider")?;
        let login = Login {
            principal: person,
            issuer: Arc::clone(&provider.issuer),
            subject: Self::account(person),
        };
        let now = self.w.mesh.now();
        let host = self.w.mesh.node(at)?;
        let rights = host.session_rights(&login, &key, declares)?;
        let terms = SessionTerms::new(
            (page, login_id),
            key,
            rights,
            WallTime(now.0.saturating_add(LONGEST)),
        );
        let said = Said {
            client: "sessions".into(),
            subject: Self::account(person),
            nonce: terms.nonce().to_string(),
            issued: now,
            person_seen: Some(now),
            mail: None,
        };
        let token = provider.issue(0, said)?;
        let session = begin(
            host.sign_ins(&self.w.owner)?,
            &host.id(),
            (terms, token),
            now,
            SLACK,
        )?;
        let home = Root::Principal(self.w.owner);
        let stated = self
            .w
            .mesh
            .node_mut(at)?
            .state(home, Statement::Session(session))?;
        self.copy(at, node)?;
        Ok(Tab {
            node,
            session: stated.header().id(),
            person,
        })
    }

    /// A type of the same name in another package, and the guest's grant for it.
    fn lamp_note(&mut self) -> Outcome<(TypeName, EntryId)> {
        let ty = TypeName::new("proof-slice-lamps", "Note", 1);
        let granted = self.w.mesh.node_mut(self.voter)?.state(
            self.w.project,
            Statement::Grant(Grant {
                holder: Holder::Principal(self.guest),
                access: Access::Write,
                scope: Scope::Type(ty.clone()),
                not_before: None,
                not_after: None,
            }),
        )?;
        Ok((ty, granted.header().id()))
    }

    /// Writes in one transaction that is not at its end.
    fn write(&mut self, tab: Tab, transaction: &str, drafts: Vec<Draft>) -> Outcome<Vec<Entry>> {
        let drafts = drafts
            .into_iter()
            .map(|draft| (draft, origin(transaction, None)))
            .collect();
        let project = self.w.project;
        Ok(self
            .w
            .mesh
            .node_mut(tab.node)?
            .write_seen_in_session(project, tab.session, drafts)?)
    }

    fn finish(&mut self, tab: Tab, transaction: &str, parts: &[EntryId]) -> Outcome<Entry> {
        let project = self.w.project;
        let parts = FinishedParts::new(transaction.into(), parts.iter().copied());
        Ok(self.w.mesh.node_mut(tab.node)?.finish_in_session(
            project,
            tab.session,
            parts.into_iter().collect(),
        )?)
    }

    /// One whole transaction.
    fn edit(&mut self, tab: Tab, transaction: &str, drafts: Vec<Draft>) -> Outcome<Vec<Entry>> {
        let entries = self.write(tab, transaction, drafts)?;
        self.finish(tab, transaction, &ids(&entries))?;
        Ok(entries)
    }

    /// The note `n` with the field `title` set.
    fn title(&mut self, tab: Tab, transaction: &str, value: &str) -> Outcome<Vec<Entry>> {
        self.edit(
            tab,
            transaction,
            vec![set(note(), "n", &[("title", value)])?],
        )
    }

    fn shown(&self, at: Who, id: &str, field: &str) -> Outcome<Option<String>> {
        let shown = self.w.mesh.shown(at, self.w.project, id, field)?;
        Ok(match shown {
            Shown::Value(value) => Some(String::from_utf8(value)?),
            Shown::Unknown | Shown::Absent => None,
            other => return Err(format!("{other:?}").into()),
        })
    }

    fn undo_parts(
        &mut self,
        tab: Tab,
        undoes: &Did,
        transaction: &str,
        parts: Parts,
    ) -> Outcome<Result<Undone, UndoRefused>> {
        let project = self.w.project;
        let asked = Asked {
            undoes: undoes.clone(),
            transaction: transaction.into(),
            command: "Undo".into(),
            parts,
            older: Older::Refuse,
        };
        let node = self.w.mesh.node_mut(tab.node)?;
        Ok(undo(node, project, tab.session, &asked))
    }

    fn undo(
        &mut self,
        tab: Tab,
        undoes: &Did,
        transaction: &str,
    ) -> Outcome<Result<Undone, UndoRefused>> {
        self.undo_parts(tab, undoes, transaction, Parts::All)
    }

    /// The session's own key ends it, and names the last that it wrote.
    fn sign_out(&mut self, tab: Tab) -> Outcome<Entry> {
        let key = self.w.mesh.key(tab.node)?.public();
        let chain = ChainId::of(&key, &self.w.project);
        let node = self.w.mesh.node_mut(tab.node)?;
        let last: Vec<_> = node
            .records(&self.w.project)?
            .iter()
            .map(|record| record.durable().header())
            .filter(|header| header.chain() == chain)
            .filter_map(myko_entry::SignedHeader::head)
            .max_by_key(|head| head.number)
            .into_iter()
            .collect();
        let removal = Removal::new(Removed::Statement(tab.session), last);
        let removal = Statement::Removal(removal.ok_or("a removal")?);
        Ok(node.state(Root::Principal(self.w.owner), removal)?)
    }

    fn list(&self, at: Who, person: PrincipalId) -> Outcome<Vec<Done>> {
        let node = self.w.mesh.node(at)?;
        Ok(done_by(node, self.w.project, &person)?)
    }

    /// What can be undone at a node, the newest first.
    fn open(&self, at: Who, person: PrincipalId) -> Outcome<Vec<String>> {
        let list = self.list(at, person)?.into_iter();
        Ok(list
            .filter(|done| done.refused.is_none())
            .map(|done| done.did.transaction.to_string())
            .collect())
    }

    /// An entry signed with the key of `tab` that no check of its node saw.
    fn forge(&self, tab: Tab, content: &Content) -> Outcome<Entry> {
        self.w.mesh.forge_content(tab.node, self.w.project, content)
    }

    fn change(&self, tab: Tab, draft: Draft, origin: Option<Origin>) -> Outcome<Change> {
        let mut change = self.w.mesh.change(tab.node, tab.person, draft)?;
        change.by = ActsBy::Session {
            session: tab.session,
            grant: self.grants.get(&tab.person).copied(),
            proof: None,
        };
        change.origin = origin;
        Ok(change)
    }
}

const fn in_the_way(refused: &Result<Undone, UndoRefused>) -> Option<EntryId> {
    match refused {
        Err(UndoRefused::InTheWay(blocked)) => blocked.by,
        _ => None,
    }
}

const fn refusal(refused: Refusal) -> Result<Undone, UndoRefused> {
    Err(UndoRefused::Refusal(refused))
}

/// A person with no node of their own, from the invitation to the undo at
/// another server with another account.
#[test]
fn a_person_with_no_node_works_and_undoes_at_two_servers() -> Outcome {
    let mut town = Town::new()?;
    let [near, far] = town.servers;
    // They read before anything is signed for them.
    let welcome = Welcome {
        node: town.w.mesh.node(near)?.id(),
        challenge: [7; 32],
    };
    let page = town.pages[0];
    let token = town.providers[0].issue(
        0,
        Said {
            client: "sessions".into(),
            subject: Town::account(town.guest),
            nonce: welcome.nonce(&page).to_string(),
            issued: town.w.mesh.now(),
            person_seen: None,
            mail: None,
        },
    )?;
    let owner = town.w.owner;
    let reading = read_only(
        town.w.mesh.node(near)?.sign_ins(&owner)?,
        &welcome,
        &page,
        &token,
        town.w.mesh.now(),
        SLACK,
    )?;
    assert_eq!(reading.person, town.guest);

    let first = town.sign_in("first", 0, 0)?;
    town.edit(
        first,
        "made",
        vec![set(note(), "n", &[("id", "n"), ("title", "one")])?],
    )?;
    town.title(first, "renamed", "two")?;
    town.undo(first, &first.did("renamed"), "undone")??;
    assert_eq!(
        town.shown(first.node, "n", "title")?.as_deref(),
        Some("one")
    );
    town.title(first, "again", "three")?;
    let signed_out = town.sign_out(first)?;
    assert_eq!(town.w.mesh.deliver(near, &signed_out)?, Verdict::Accepted);
    let late = town.title(first, "late", "four");
    assert!(late.is_err(), "the session is over: {late:?}");
    town.share(&[first.node, near, far, town.voter])?;

    // The far server holds the data, and never served the first session.
    let second = town.sign_in("second", 1, 1)?;
    assert_ne!(first.session, second.session);
    assert_eq!(second.person, town.guest);
    let list = town.list(far, town.guest)?;
    let named: Vec<_> = list
        .iter()
        .map(|done| (&*done.did.transaction, done.is_undo, done.refused.clone()))
        .collect();
    assert_eq!(
        named,
        [
            ("again", false, None),
            ("undone", true, None),
            ("renamed", false, Some(Refusal::Undone)),
            ("made", false, None),
        ]
    );
    let done = town.undo(second, &first.did("again"), "back")??;
    town.share(&[second.node, near, far, town.voter])?;
    for at in [near, far, town.voter] {
        assert_eq!(town.shown(at, "n", "title")?.as_deref(), Some("one"));
        let change = done.changes.first().ok_or("a change")?;
        let standing = town.w.mesh.node(at)?.standing_of(change)?;
        assert_eq!(
            standing.map(|standing| standing.verdict),
            Some(Verdict::Accepted)
        );
        assert_eq!(
            town.open(at, town.guest)?,
            ["back", "undone", "made"],
            "every node gives the same list"
        );
    }
    // The row goes with the transaction that made it.
    town.undo(second, &first.did("made"), "gone")??;
    assert_eq!(town.shown(second.node, "n", "title")?, None);
    assert_eq!(town.shown(second.node, "n", "id")?, None);
    town.undo(second, &second.did("gone"), "restored")??;
    assert_eq!(
        town.shown(second.node, "n", "title")?.as_deref(),
        Some("one")
    );
    Ok(())
}

#[test]
fn of_two_sessions_that_write_one_field_the_later_is_undone_first() -> Outcome {
    let mut town = Town::new()?;
    let one = town.sign_in("one", 0, 0)?;
    let two = town.sign_in("two", 1, 1)?;
    town.title(one, "first", "1")?;
    town.copy(one.node, two.node)?;
    let later = town.title(two, "second", "2")?;
    town.share(&[one.node, two.node])?;
    let refused = town.undo(one, &one.did("first"), "u1")?;
    assert_eq!(in_the_way(&refused), ids(&later).first().copied());
    // Either session undoes both, the newest first.
    town.undo(one, &two.did("second"), "u2")??;
    assert_eq!(town.shown(one.node, "n", "title")?.as_deref(), Some("1"));
    town.undo(one, &one.did("first"), "u1")??;
    assert_eq!(town.shown(one.node, "n", "title")?, None);
    Ok(())
}

#[test]
fn of_two_values_written_at_once_the_undo_of_one_leaves_the_other() -> Outcome {
    let mut town = Town::new()?;
    let one = town.sign_in("one", 0, 0)?;
    town.title(one, "base", "0")?;
    let two = town.sign_in("two", 1, 1)?;
    town.copy(one.node, two.node)?;
    town.title(one, "here", "1")?;
    town.title(two, "there", "2")?;
    town.share(&[one.node, two.node])?;
    assert!(town.shown(one.node, "n", "title").is_err(), "a collision");
    town.undo(two, &one.did("here"), "u1")??;
    town.share(&[one.node, two.node])?;
    assert_eq!(town.shown(one.node, "n", "title")?.as_deref(), Some("2"));
    // What was taken back does not come back with the second undo.
    town.undo(one, &two.did("there"), "u2")??;
    assert_eq!(town.shown(one.node, "n", "title")?.as_deref(), Some("0"));
    Ok(())
}

#[test]
fn an_undo_is_undone_from_another_session_and_the_first_can_be_again() -> Outcome {
    let mut town = Town::new()?;
    let one = town.sign_in("one", 0, 0)?;
    town.title(one, "base", "0")?;
    town.title(one, "edit", "1")?;
    town.undo(one, &one.did("edit"), "undo")??;
    let two = town.sign_in("two", 1, 1)?;
    town.copy(one.node, two.node)?;
    assert_eq!(town.open(two.node, town.guest)?, ["undo", "base"]);
    town.undo(two, &one.did("undo"), "redo")??;
    assert_eq!(town.shown(two.node, "n", "title")?.as_deref(), Some("1"));
    assert_eq!(town.open(two.node, town.guest)?, ["redo", "edit", "base"]);
    town.copy(two.node, one.node)?;
    let refused = town.undo(one, &one.did("undo"), "x")?;
    assert_eq!(refused, refusal(Refusal::Undone));
    town.undo(one, &one.did("edit"), "undo again")??;
    assert_eq!(town.shown(one.node, "n", "title")?.as_deref(), Some("0"));
    // The other way round it goes as far: the redo of the second undo.
    town.undo(one, &one.did("undo again"), "redo again")??;
    assert_eq!(town.shown(one.node, "n", "title")?.as_deref(), Some("1"));
    Ok(())
}

#[test]
fn an_undo_made_in_two_sessions_at_once_is_one() -> Outcome {
    let mut town = Town::new()?;
    let one = town.sign_in("one", 0, 0)?;
    town.title(one, "base", "0")?;
    town.title(one, "edit", "1")?;
    let two = town.sign_in("two", 1, 1)?;
    town.copy(one.node, two.node)?;
    town.undo(one, &one.did("edit"), "here")??;
    town.undo(two, &one.did("edit"), "there")??;
    town.share(&[one.node, two.node])?;
    assert_eq!(town.shown(one.node, "n", "title")?.as_deref(), Some("0"));
    town.undo(one, &one.did("here"), "redo")??;
    assert_eq!(town.shown(one.node, "n", "title")?.as_deref(), Some("1"));
    assert_eq!(town.open(one.node, town.guest)?, ["redo", "edit", "base"]);
    let refused = town.undo(one, &two.did("there"), "x")?;
    assert_eq!(refused, refusal(Refusal::Undone));
    Ok(())
}

#[test]
fn nobody_undoes_what_another_person_did() -> Outcome {
    let mut town = Town::new()?;
    let mine = town.sign_in("mine", 0, 0)?;
    let theirs = town.sign_in("theirs", 0, 2)?;
    let parts = town.title(mine, "edit", "1")?;
    town.copy(mine.node, theirs.node)?;
    assert_eq!(town.list(theirs.node, town.friend)?, []);
    let refused = town.undo(theirs, &mine.did("edit"), "u")?;
    assert_eq!(
        refused,
        Err(UndoRefused::NotTheirs(Box::new(mine.did("edit"))))
    );
    // The id is no name of it, and a claim to be the same person is no proof.
    let refused = town.undo(theirs, &theirs.did("edit"), "u")?;
    assert_eq!(refused, refusal(Refusal::Unknown));
    let claimed = Did {
        by: Doer::Person {
            person: town.friend,
            session: mine.session,
        },
        ..mine.did("edit")
    };
    let refused = town.undo(theirs, &claimed, "u")?;
    assert_eq!(refused, refusal(Refusal::Unknown));

    // Their server signs an undo that names the entries all the same.
    let undoes = Undoes::entries(ids(&parts));
    let draft = set(note(), "n", &[("body", "x")])?;
    let project = town.w.project;
    town.w.mesh.node_mut(theirs.node)?.write_seen_in_session(
        project,
        theirs.session,
        vec![(draft, origin("claim", undoes))],
    )?;
    town.copy(theirs.node, mine.node)?;
    assert_eq!(town.open(mine.node, town.guest)?, ["edit"]);
    let list = town.list(mine.node, town.friend)?;
    assert!(list.iter().all(|done| !done.is_undo), "{list:?}");
    assert_eq!(town.shown(mine.node, "n", "title")?.as_deref(), Some("1"));
    Ok(())
}

/// What others say of the end of a transaction, and what the session itself
/// says falsely.
#[test]
fn a_false_word_on_the_end_of_a_transaction_says_nothing() -> Outcome {
    let mut town = Town::new()?;
    let mine = town.sign_in("mine", 0, 0)?;
    let theirs = town.sign_in("theirs", 0, 2)?;
    let project = town.w.project;
    let parts = town.write(mine, "edit", vec![set(note(), "n", &[("title", "1")])?])?;
    let named = ids(&parts);
    town.copy(mine.node, theirs.node)?;
    let finished = |session| -> Outcome<Content> {
        let parts = FinishedParts::new("edit".into(), named.iter().copied()).ok_or("a part")?;
        Ok(Content::FinishedInSession(
            FinishedInSession::new(session, vec![parts]).ok_or("one")?,
        ))
    };
    town.copy(theirs.node, mine.node)?;
    let hidden = town.write(theirs, "x", vec![set(note(), "x", &[("title", "1")])?])?;
    for entry in &hidden {
        town.w.mesh.deliver_header(mine.node, entry)?;
    }
    // Another session names its own key's transaction by that id.
    let own = town.forge(theirs, &finished(theirs.session)?)?;
    assert_eq!(town.w.mesh.deliver(mine.node, &own)?, Verdict::Accepted);
    // A node of the owner's says it of a user by that name.
    let voter = town.voter;
    let user = Finish {
        transaction: "edit".into(),
        user: town.guest.to_string().into(),
    };
    let user = town
        .w
        .mesh
        .node_mut(voter)?
        .finish_transactions(project, vec![user])?;
    assert_eq!(town.w.mesh.deliver(mine.node, &user)?, Verdict::Accepted);
    // Another key names the session: the server's, and a voter's.
    for by in [town.servers[0], town.voter] {
        let forged = town
            .w
            .mesh
            .forge_content(by, project, &finished(mine.session)?)?;
        assert_eq!(
            town.w.mesh.deliver(mine.node, &forged)?,
            Verdict::Refused(Refused::NotTheSessionKey)
        );
    }
    let refused = town.undo(mine, &mine.did("edit"), "u")?;
    assert_eq!(refused, refusal(Refusal::Unfinished));

    // The session ends it, and names an entry that nobody has and two of
    // somebody else's, one of them here as a header alone. Nobody waits for
    // them.
    let nobodys = EntryId::parse(&format!("entry-blake3:{}", "0".repeat(64)))?;
    let other = own.header().id();
    town.finish(
        mine,
        "edit",
        &[&*named, &[nobodys, other], &*ids(&hidden)].concat(),
    )?;
    assert_eq!(town.open(mine.node, town.guest)?, ["edit"]);
    // More of it comes later, so it is not at its end, until it is again.
    let more = town.write(mine, "edit", vec![set(note(), "m", &[("title", "1")])?])?;
    let refused = town.undo(mine, &mine.did("edit"), "u")?;
    assert_eq!(refused, refusal(Refusal::Unfinished));
    town.finish(mine, "edit", &ids(&more))?;
    let done = town.undo(mine, &mine.did("edit"), "u")??;
    assert_eq!(done.changes.len(), 2);
    Ok(())
}

#[test]
fn a_transaction_that_a_lost_session_left_open_can_be_undone() -> Outcome {
    let mut town = Town::new()?;
    let lost = town.sign_in("lost", 0, 0)?;
    town.write(lost, "edit", vec![set(note(), "n", &[("title", "1")])?])?;
    let project = town.w.project;
    // A change that names no transaction is one of its own.
    let alone = town.w.mesh.node_mut(lost.node)?.write_in_session(
        project,
        lost.session,
        relaxed("m", "title", b"1")?,
    )?;
    let alone = alone.header().id().to_string();
    town.w.mesh.set_now(NOW + LONGEST / 2);
    let next = town.sign_in("next", 1, 1)?;
    // Work that no voter confirmed in time ends with the session's time.
    let voter = town.voter;
    town.copy(lost.node, voter)?;
    town.w.mesh.receipt(voter, project)?;
    town.share(&[next.node, voter])?;
    assert_eq!(town.open(next.node, town.guest)?, [alone.as_str()]);
    town.w.mesh.set_now(NOW + LONGEST + 1);
    town.w.mesh.expire(next.node)?;
    assert_eq!(town.open(next.node, town.guest)?, [alone.as_str(), "edit"]);
    town.undo(next, &lost.did("edit"), "u")??;
    town.undo(next, &lost.did(&alone), "v")??;
    assert_eq!(town.shown(next.node, "n", "title")?, None);
    assert_eq!(town.shown(next.node, "m", "title")?, None);
    Ok(())
}

#[test]
fn a_node_that_lacks_a_part_says_which_and_undoes_the_rest_when_asked() -> Outcome {
    let mut town = Town::new()?;
    let one = town.sign_in("one", 0, 0)?;
    let parts = town.edit(
        one,
        "edit",
        vec![
            set(note(), "m", &[("title", "1")])?,
            set(note(), "n", &[("title", "1")])?,
        ],
    )?;
    let parts = ids(&parts);
    let (_, rest) = parts.split_first().ok_or("two parts")?;
    let two = town.sign_in("two", 1, 1)?;
    town.copy_but(one.node, two.node, rest)?;
    let refused = town.undo(two, &one.did("edit"), "u")?;
    assert_eq!(refused, refusal(Refusal::Lacks(rest.to_vec())));
    let list = town.list(two.node, town.guest)?;
    assert_eq!(
        list.first().and_then(|done| done.refused.clone()),
        Some(Refusal::Lacks(rest.to_vec()))
    );
    town.undo_parts(two, &one.did("edit"), "u", Parts::Held)??;
    assert_eq!(town.shown(two.node, "m", "title")?, None);
    let again = town.undo_parts(two, &one.did("edit"), "v", Parts::Held)?;
    assert_eq!(again, refusal(Refusal::Undone));

    // The rest arrives. It stays as it was written until it is undone too.
    town.share(&[one.node, two.node])?;
    assert_eq!(town.shown(two.node, "n", "title")?.as_deref(), Some("1"));
    assert_eq!(town.open(two.node, town.guest)?, ["u", "edit"]);
    let done = town.undo(one, &one.did("edit"), "rest")??;
    assert_eq!(done.changes.len(), 1, "one row was undone before");
    assert_eq!(town.shown(one.node, "n", "title")?, None);
    assert_eq!(town.open(one.node, town.guest)?, ["rest", "u"]);

    // A node that holds nothing of it whole knows that it lacks all of it.
    let three = town.sign_in("three", 1, 1)?;
    town.copy_but(one.node, three.node, &parts)?;
    let refused = town.undo(three, &one.did("edit"), "u")?;
    assert_eq!(refused, refusal(Refusal::Lacks(sorted(&parts))));
    // Without the statement that ends it, it knows of nothing at all.
    let four = town.sign_in("four", 1, 1)?;
    let refused = town.undo(four, &one.did("edit"), "u")?;
    assert_eq!(refused, refusal(Refusal::Unknown));
    Ok(())
}

fn sorted(entries: &[EntryId]) -> Vec<EntryId> {
    let mut entries = entries.to_vec();
    entries.sort_unstable();
    entries
}

/// A session with fewer rights undoes no more than it could write.
#[test]
fn an_undo_needs_the_right_to_every_row_and_writes_all_or_nothing() -> Outcome {
    let mut town = Town::new()?;
    let [near, far] = town.servers;
    let voter = town.voter;
    let project = town.w.project;
    let tasks = town.w.mesh.node_mut(voter)?.state(
        project,
        Statement::Grant(Grant {
            holder: Holder::Principal(town.guest),
            access: Access::Write,
            scope: Scope::Type(task()),
            not_before: None,
            not_after: None,
        }),
    )?;
    town.share(&[voter, near, far])?;
    let wide = town.sign_in("wide", 0, 0)?;
    let parts = town.edit(
        wide,
        "edit",
        vec![
            set(note(), "n", &[("title", "1")])?,
            set(task(), "t", &[("title", "1")])?,
        ],
    )?;
    let only = vec![Right {
        root: project,
        ty: note(),
    }];
    let small = town.sign_in_for("small", 1, 1, only)?;
    town.copy(wide.node, small.node)?;
    let before = town.w.mesh.snapshot(small.node)?.records().count();
    let refused = town.undo(small, &wide.did("edit"), "u")?;
    assert_eq!(refused, Err(UndoRefused::OutsideSession));
    let after = town.w.mesh.snapshot(small.node)?.records().count();
    assert_eq!(before, after, "the row that it may write is as it was");

    // It cannot say so either: an undo counts for the rows it changed.
    let undoes = Undoes::entries(ids(&parts));
    let draft = set(note(), "n", &[("title", "0")])?;
    town.w.mesh.node_mut(small.node)?.write_seen_in_session(
        project,
        small.session,
        vec![(draft, origin("claim", undoes))],
    )?;
    town.copy(small.node, wide.node)?;
    town.finish(small, "claim", &ids(&parts))?;
    // One that names nothing of its own row takes nothing back at all.
    let elsewhere = Undoes::entries(ids(&parts));
    let draft = set(note(), "another", &[("title", "0")])?;
    town.w.mesh.node_mut(small.node)?.write_seen_in_session(
        project,
        small.session,
        vec![(draft, origin("elsewhere", elsewhere))],
    )?;
    let list = town.list(small.node, town.guest)?;
    let claims: Vec<_> = list
        .iter()
        .filter(|done| done.did.by == small.did("claim").by)
        .map(|done| (&*done.did.transaction, done.is_undo))
        .collect();
    assert_eq!(claims, [("elsewhere", false), ("claim", true)]);
    assert_eq!(town.open(wide.node, town.guest)?, ["edit"]);
    let done = town.undo(wide, &wide.did("edit"), "rest")??;
    assert_eq!(done.changes.len(), 1);

    // The grant is withdrawn. What it gave can no longer be undone by them.
    town.edit(wide, "more", vec![set(task(), "t", &[("title", "2")])?])?;
    town.copy(wide.node, voter)?;
    let confirms = town.w.mesh.receipt(voter, project)?;
    town.w.mesh.deliver(wide.node, &confirms)?;
    let withdrawn = Removal::new(Removed::Statement(tasks.header().id()), Vec::new());
    let withdrawn = town
        .w
        .mesh
        .node_mut(voter)?
        .state(project, Statement::Removal(withdrawn.ok_or("a removal")?))?;
    town.w.mesh.deliver(wide.node, &withdrawn)?;
    let refused = town.undo(wide, &wide.did("more"), "u")?;
    assert_eq!(refused, Err(UndoRefused::AccessWithdrawn));
    Ok(())
}

/// A grant to read is none to write, for the list of a session and for a write.
#[test]
fn a_grant_to_read_gives_a_session_nothing_to_write() -> Outcome {
    let mut town = Town::new()?;
    let (voter, project, guest) = (town.voter, town.w.project, town.guest);
    let mut grant = |access, ty| -> Outcome<EntryId> {
        let grant = Statement::Grant(Grant {
            holder: Holder::Principal(guest),
            access,
            scope: Scope::Type(ty),
            not_before: None,
            not_after: None,
        });
        let entry = town.w.mesh.node_mut(voter)?.state(project, grant)?;
        Ok(entry.header().id())
    };
    let mut reads = vec![grant(Access::Read, task())?];
    // Of two grants a node takes the one with the smaller id. Some of these
    // come before the one to write.
    for _ in 0..8 {
        reads.push(grant(Access::Read, note())?);
    }
    let writes = *town.grants.get(&guest).ok_or("the grant")?;
    assert!(reads.iter().any(|read| *read < writes));
    town.share(&[voter, town.servers[0]])?;
    let tab = town.sign_in("tab", 0, 0)?;
    let node = town.w.mesh.node(tab.node)?;
    let (terms, _) = node.session(&tab.session)?.ok_or("the session")?;
    let listed: Vec<TypeName> = terms
        .rights()
        .iter()
        .map(|right| right.ty.clone())
        .collect();
    assert_eq!(listed, [note()]);
    let written = town.title(tab, "edit", "1")?;
    let written = written.first().ok_or("a change")?;
    let Opened::Content(Content::Change(change)) = written.open()? else {
        return Err("a change".into());
    };
    let ActsBy::Session { grant, .. } = change.by else {
        return Err("in a session".into());
    };
    assert_eq!(grant, Some(writes));
    Ok(())
}

/// A session says that a transaction is at its end and names a change of
/// somebody else's as a part. The node holds the header of that one, and lacks
/// nothing of the transaction.
#[test]
fn a_part_from_another_chain_is_no_part() -> Outcome {
    let mut town = Town::new()?;
    let mut done = Vec::new();
    for (name, login) in [("one", 0), ("other", 2)] {
        let tab = town.sign_in(name, 0, login)?;
        // A node reads no chain of which it holds nothing but a header.
        town.edit(tab, "first", vec![set(note(), name, &[("body", "0")])?])?;
        let parts = town.write(tab, "edit", vec![set(note(), name, &[("title", "1")])?])?;
        done.push((tab, parts));
    }
    // A node reads one of the two chains first, so each says it of the other.
    let [one, other] = &done[..] else {
        return Err("two people".into());
    };
    town.share(&[one.0.node, other.0.node])?;
    for ((tab, parts), (_, theirs)) in [(one, other), (other, one)] {
        let voter = town.w.mesh.clone_machine(town.voter)?;
        let theirs = theirs.first().ok_or("a change")?;
        town.copy_but(tab.node, voter, &[theirs.header().id()])?;
        let named = ids(parts).into_iter().chain([theirs.header().id()]);
        let parts = FinishedParts::new("edit".into(), named).ok_or("parts")?;
        let said = FinishedInSession::new(tab.session, vec![parts]).ok_or("one")?;
        let said = town.forge(*tab, &Content::FinishedInSession(said))?;
        town.w.mesh.deliver(voter, &said)?;
        let list = town.list(voter, tab.person)?;
        let refused: Vec<_> = list.iter().map(|done| &done.refused).collect();
        assert_eq!(refused, [&None, &None]);
    }
    Ok(())
}

/// Nobody can do anything with the id of an entry.
#[test]
fn an_undo_in_a_session_that_is_over_says_why() -> Outcome {
    let over = |ends: &dyn Fn(&mut Town, Tab) -> Outcome| -> Outcome<UndoRefused> {
        let mut town = Town::new()?;
        let tab = town.sign_in("tab", 0, 0)?;
        town.title(tab, "edit", "1")?;
        ends(&mut town, tab)?;
        let refused = town.undo(tab, &tab.did("edit"), "u")?;
        refused.err().ok_or_else(|| "it was undone".into())
    };
    let withdraw = |town: &mut Town, tab: Tab, on: EntryId| -> Outcome {
        town.copy(tab.node, town.voter)?;
        let removal = Removal::new(Removed::Statement(on), Vec::new()).ok_or("a removal")?;
        let home = Root::Principal(town.w.owner);
        let voter = town.w.mesh.node_mut(town.voter)?;
        let withdrawn = voter.state(home, Statement::Removal(removal))?;
        town.w.mesh.deliver(tab.node, &withdrawn)?;
        Ok(())
    };
    let signed_out = over(&|town, tab| town.sign_out(tab).map(|_| ()))?;
    assert_eq!(signed_out, UndoRefused::SignedOut);
    let late = over(&|town, _| {
        town.w.mesh.set_now(NOW + LONGEST + 1);
        Ok(())
    })?;
    assert_eq!(late, UndoRefused::SessionEnded);
    let by_the_owner = over(&|town, tab| withdraw(town, tab, tab.session))?;
    assert_eq!(by_the_owner, UndoRefused::AccessWithdrawn);
    let the_page = over(&|town, tab| {
        let page = *town.pages.first().ok_or("a page")?;
        withdraw(town, tab, page)
    })?;
    assert_eq!(the_page, UndoRefused::AccessWithdrawn);
    for why in [signed_out, late, by_the_owner, the_page] {
        let said = why.to_string();
        assert!(!said.contains("entry"), "{said}");
    }
    Ok(())
}

/// The same value again is a change all the same: whoever wrote it relies on
/// the row, and its writer can take it back.
#[test]
fn a_change_that_shows_nothing_new_is_undone_and_is_in_the_way() -> Outcome {
    let mut town = Town::new()?;
    let mine = town.sign_in("mine", 0, 0)?;
    let theirs = town.sign_in("theirs", 0, 2)?;
    town.title(mine, "base", "1")?;
    town.title(mine, "same", "1")?;
    town.undo(mine, &mine.did("same"), "u")??;
    assert_eq!(town.shown(mine.node, "n", "title")?.as_deref(), Some("1"));
    town.copy(mine.node, theirs.node)?;
    let since = town.title(theirs, "since", "1")?;
    town.copy(theirs.node, mine.node)?;
    let refused = town.undo(mine, &mine.did("base"), "v")?;
    assert_eq!(in_the_way(&refused), ids(&since).first().copied());
    Ok(())
}

#[test]
fn what_somebody_else_wrote_since_is_in_the_way() -> Outcome {
    let mut town = Town::new()?;
    let mine = town.sign_in("mine", 0, 0)?;
    let theirs = town.sign_in("theirs", 0, 2)?;
    town.title(mine, "edit", "1")?;
    town.copy(mine.node, theirs.node)?;
    let since = town.title(theirs, "since", "2")?;
    town.copy(theirs.node, mine.node)?;
    let refused = town.undo(mine, &mine.did("edit"), "u")?;
    assert_eq!(in_the_way(&refused), ids(&since).first().copied());
    // So is their undo of it, which wrote the row too.
    let undone = town.undo(theirs, &theirs.did("since"), "u")??;
    town.copy(theirs.node, mine.node)?;
    let refused = town.undo(mine, &mine.did("edit"), "u")?;
    assert_eq!(in_the_way(&refused), undone.changes.first().copied());
    assert_eq!(town.shown(mine.node, "n", "title")?.as_deref(), Some("1"));
    Ok(())
}

/// The values of a field that stand, and `None` for an absence among them.
fn values(town: &Town, at: Who, field: &str) -> Outcome<BTreeSet<Option<String>>> {
    let text = |value: Vec<u8>| String::from_utf8(value);
    let shown = town.w.mesh.shown(at, town.w.project, "n", field)?;
    Ok(match shown {
        Shown::Value(value) => [Some(text(value)?)].into(),
        Shown::Unknown | Shown::Absent => BTreeSet::new(),
        Shown::Collision(sides) => sides
            .into_iter()
            .map(|side| side.value.map(text).transpose())
            .collect::<Result<_, _>>()?,
        other => return Err(format!("{other:?}").into()),
    })
}

fn all_of(values: &[&str]) -> BTreeSet<Option<String>> {
    values.iter().map(|one| Some((*one).into())).collect()
}

/// Of two people who write one field at once each undoes their own value, and
/// the value of the other stays. It stays when it came from an undo too.
#[test]
fn an_undo_leaves_what_another_person_undid_at_the_same_time() -> Outcome {
    let mut town = Town::new()?;
    let mine = town.sign_in("mine", 0, 0)?;
    let theirs = town.sign_in("theirs", 0, 2)?;
    town.title(theirs, "edit", "theirs")?;
    town.undo(theirs, &theirs.did("edit"), "undo")??;
    town.copy(theirs.node, mine.node)?;
    town.title(mine, "first", "first")?;
    town.title(mine, "second", "second")?;
    town.undo(theirs, &theirs.did("undo"), "redo")??;
    town.share(&[mine.node, theirs.node])?;
    for at in [mine.node, theirs.node] {
        assert_eq!(values(&town, at, "title")?, all_of(&["second", "theirs"]));
    }
    town.undo(mine, &mine.did("second"), "u")??;
    town.share(&[mine.node, theirs.node])?;
    for at in [mine.node, theirs.node] {
        assert_eq!(values(&town, at, "title")?, all_of(&["first", "theirs"]));
        assert!(town.open(at, town.friend)?.contains(&"redo".to_owned()));
    }
    // It goes the other way too, and comes back.
    town.undo(theirs, &theirs.did("redo"), "u")??;
    town.share(&[mine.node, theirs.node])?;
    assert!(values(&town, mine.node, "title")?.contains(&Some("first".into())));
    town.undo(theirs, &theirs.did("u"), "u-2")??;
    assert_eq!(
        values(&town, theirs.node, "title")?,
        all_of(&["first", "theirs"])
    );
    Ok(())
}

/// Of a value alone beside mine nothing is left but it, and I can have mine
/// back. It is the other's to take away for as long as I did not write it.
#[test]
fn an_undo_leaves_a_value_that_another_person_wrote_at_the_same_time() -> Outcome {
    let mut town = Town::new()?;
    let mine = town.sign_in("mine", 0, 0)?;
    let theirs = town.sign_in("theirs", 0, 2)?;
    town.title(mine, "base", "base")?;
    town.copy(mine.node, theirs.node)?;
    town.title(mine, "edit", "mine")?;
    let edit = town.title(theirs, "edit", "theirs")?;
    town.share(&[mine.node, theirs.node])?;
    town.undo(mine, &mine.did("edit"), "u")??;
    assert_eq!(values(&town, mine.node, "title")?, all_of(&["theirs"]));
    town.copy(mine.node, theirs.node)?;
    // The undo wrote what was left, which is their value. So theirs cannot go
    // alone, and they are told what is in the way.
    let refused = town.undo(theirs, &theirs.did("edit"), "u")?;
    assert!(in_the_way(&refused).is_some(), "{refused:?}");
    assert_ne!(in_the_way(&refused), ids(&edit).first().copied());
    town.undo(mine, &mine.did("u"), "u-2")??;
    assert_eq!(
        values(&town, mine.node, "title")?,
        all_of(&["mine", "theirs"])
    );
    Ok(())
}

/// One person makes a row and another writes a field in it at the same time.
/// Without the first the row has no id, so the undo would leave a part of one.
#[test]
fn a_row_that_another_person_wrote_in_at_the_same_time_is_not_taken_from_under_it() -> Outcome {
    let mut town = Town::new()?;
    let mine = town.sign_in("mine", 0, 0)?;
    let theirs = town.sign_in("theirs", 0, 2)?;
    let row = set(note(), "n", &[("id", "n"), ("title", "mine")])?;
    town.edit(mine, "make", vec![row])?;
    let wrote = vec![set(note(), "n", &[("body", "theirs")])?];
    let wrote = ids(&town.edit(theirs, "edit", wrote)?);
    town.share(&[mine.node, theirs.node])?;
    let refused = town.undo(mine, &mine.did("make"), "u")?;
    assert_eq!(in_the_way(&refused), wrote.first().copied(), "{refused:?}");
    assert_eq!(values(&town, mine.node, "title")?, all_of(&["mine"]));
    // Once they take it back, nothing of theirs is left in the row.
    town.undo(theirs, &theirs.did("edit"), "u")??;
    town.copy(theirs.node, mine.node)?;
    town.undo(mine, &mine.did("make"), "u")??;
    assert_eq!(values(&town, mine.node, "id")?, BTreeSet::new());
    Ok(())
}

/// Two people remove a row while a third writes in it. The undo of one of the
/// two shows nothing new, and it is an entry all the same.
#[test]
fn a_removal_that_shows_nothing_can_be_undone() -> Outcome {
    let mut town = Town::new()?;
    let mine = town.sign_in("mine", 0, 0)?;
    let theirs = town.sign_in("theirs", 0, 2)?;
    let third = town.sign_in("third", 1, 3)?;
    for tab in [mine, theirs] {
        let removal = Draft {
            edit: Edit::Remove(Seen::default()),
            ..set(note(), "n", &[("title", "")])?
        };
        town.edit(tab, "remove", vec![removal])?;
    }
    town.title(third, "edit", "third")?;
    town.share(&[mine.node, theirs.node, third.node])?;
    let removed_and_written: BTreeSet<_> = [None, Some("third".into())].into();
    assert_eq!(values(&town, mine.node, "title")?, removed_and_written);
    town.undo(mine, &mine.did("remove"), "u")??;
    assert_eq!(values(&town, mine.node, "title")?, removed_and_written);
    let again = town.undo(mine, &mine.did("remove"), "u-2")?;
    assert_eq!(again, Err(UndoRefused::Refusal(Refusal::Undone)));
    Ok(())
}

/// The key of a session signs under the owner's rules. A finish is no way
/// around them.
#[test]
fn a_finish_is_signed_with_the_key_of_the_session_under_a_root_it_reaches() -> Outcome {
    let mut town = Town::new()?;
    let tab = town.sign_in("tab", 0, 0)?;
    let [near, _] = town.servers;
    let part = town.write(tab, "edit", vec![set(note(), "n", &[("title", "1")])?])?;
    let finished = |session| -> Outcome<Content> {
        let parts = FinishedParts::new("edit".into(), ids(&part)).ok_or("a part")?;
        Ok(Content::FinishedInSession(
            FinishedInSession::new(session, vec![parts]).ok_or("one")?,
        ))
    };
    let home = Root::Principal(town.w.owner);
    let outside = town
        .w
        .mesh
        .forge_content(tab.node, home, &finished(tab.session)?)?;
    assert_eq!(
        town.w.mesh.deliver(near, &outside)?,
        Verdict::Refused(Refused::OutsideSessionRights)
    );
    let unknown = EntryId::parse(&format!("entry-blake3:{}", "0".repeat(64)))?;
    let unknown = town.forge(tab, &finished(unknown)?)?;
    town.copy(tab.node, near)?;
    assert!(matches!(
        town.w.mesh.deliver(near, &unknown)?,
        Verdict::Pending(Awaiting::Statement(_))
    ));
    // The end takes the finish too, when no voter confirmed it.
    let mut other = Town::new()?;
    let tab_2 = other.sign_in("tab", 0, 0)?;
    let [near_2, _] = other.servers;
    let parts = other.write(tab_2, "edit", vec![set(note(), "n", &[("title", "1")])?])?;
    let said = other.finish(tab_2, "edit", &ids(&parts))?;
    for to in [near_2, other.voter] {
        other.copy(tab_2.node, to)?;
    }
    let standing = |town: &Town| -> Outcome<_> {
        let node = town.w.mesh.node(near_2)?;
        Ok(node
            .standing_of(&said.header().id())?
            .ok_or("the finish")?
            .verdict)
    };
    assert_eq!(standing(&other)?, Verdict::Accepted);
    let end = Removal::new(Removed::Statement(tab_2.session), Vec::new()).ok_or("an end")?;
    let owner = Root::Principal(other.w.owner);
    let end = other
        .w
        .mesh
        .node_mut(other.voter)?
        .state(owner, Statement::Removal(end))?;
    other.w.mesh.deliver(near_2, &end)?;
    assert!(matches!(
        standing(&other)?,
        Verdict::NotInForce(Lapse::Removed { .. })
    ));
    // A key whose session has ended says nothing more. What was open is at its
    // end by then.
    town.w.mesh.set_now(NOW + LONGEST + 1);
    let late = town.forge(tab, &finished(tab.session)?)?;
    assert!(matches!(
        town.w.mesh.deliver(near, &late)?,
        Verdict::NotInForce(Lapse::Expired { .. })
    ));
    for at in [near, tab.node] {
        town.w.mesh.audited(at)?;
    }
    Ok(())
}

/// A user's way and a person's way side by side: each sees their own.
#[test]
fn a_user_of_a_node_and_a_person_share_no_transaction() -> Outcome {
    let mut town = Town::new()?;
    let tab = town.sign_in("tab", 0, 0)?;
    let (voter, project) = (town.voter, town.w.project);
    town.title(tab, "edit", "1")?;
    town.copy(tab.node, voter)?;
    let by = Origin {
        operation: origin("edit", None).operation.map(|operation| Operation {
            user: Some("ann".into()),
            ..operation
        }),
        ..origin("edit", None)
    };
    let node = town.w.mesh.node_mut(voter)?;
    node.write_seen_from(
        project,
        set(note(), "m", &[("title", "1")])?,
        Some(by),
        None,
    )?;
    let user = Finish {
        transaction: "edit".into(),
        user: "ann".into(),
    };
    node.finish_transactions(project, vec![user])?;
    let histories = Histories::of(project, node.records(&project)?);
    assert_eq!(histories.undoable("ann"), ["edit".into()]);
    let ann = Did {
        transaction: "edit".into(),
        by: Doer::User("ann".into()),
    };
    let rows = histories.plan(ann.clone(), &[], |_| (1, [1].into()))?;
    assert_eq!(rows.len(), 1);
    town.copy(voter, tab.node)?;
    assert_eq!(town.open(tab.node, town.guest)?, ["edit"]);
    let refused = town.undo(tab, &ann, "u")?;
    assert_eq!(refused, Err(UndoRefused::NotTheirs(Box::new(ann))));
    Ok(())
}

/// A server gives a session what the person holds there now, and no more.
#[test]
fn a_session_lists_no_right_that_its_person_does_not_hold() -> Outcome {
    let mut town = Town::new()?;
    let [near, _] = town.servers;
    let voter = town.voter;
    let project = town.w.project;
    let right = |ty| Right { root: project, ty };
    let login = |town: &Town, person| Login {
        principal: person,
        issuer: Arc::clone(&town.providers[0].issuer),
        subject: Town::account(person),
    };
    let key = town.w.mesh.key(near)?.public();
    let control = right(TypeName::new(myko_entry::CONTROL, "Levels", 1));
    let elsewhere = Right {
        root: Root::Principal(town.friend),
        ty: note(),
    };
    let declared = [
        right(note()),
        right(task()),
        control.clone(),
        elsewhere.clone(),
    ];
    let given = |town: &Town, person| -> Outcome<Vec<Right>> {
        let login = login(town, person);
        let node = town.w.mesh.node(near)?;
        Ok(node.session_rights(&login, &key, declared.clone())?)
    };
    assert_eq!(given(&town, town.guest)?, [right(note())]);
    // The owner holds every type of their own but the control types.
    let owner = town.w.owner;
    assert_eq!(given(&town, owner)?, [right(note()), right(task())]);

    let theirs = elsewhere.clone();
    // The server states no session with more, whoever asks it to.
    for more in [right(task()), control, elsewhere] {
        let good = town.sign_in("good", 0, 0)?;
        let node = town.w.mesh.node(good.node)?;
        let Some((terms, _)) = node.session(&good.session)? else {
            return Err("a session".into());
        };
        let terms = SessionTerms::new(
            (terms.page, terms.login),
            terms.key,
            vec![right(note()), more.clone()],
            terms.not_after,
        );
        let now = town.w.mesh.now();
        let token = town.providers[0].issue(
            0,
            Said {
                client: "sessions".into(),
                subject: Town::account(town.guest),
                nonce: terms.nonce().to_string(),
                issued: now,
                person_seen: None,
                mail: None,
            },
        )?;
        let served = town.w.mesh.node(near)?;
        let session = begin(
            served.sign_ins(&owner)?,
            &served.id(),
            (terms, token),
            now,
            SLACK,
        )?;
        let refused = town
            .w
            .mesh
            .node_mut(near)?
            .state(Root::Principal(owner), Statement::Session(session));
        assert_eq!(refused, Err(WriteError::BeyondGrants(more)));
    }

    // A grant that has ended gives nothing, and one for a single row gives
    // its type. A person owns their own root.
    let one = Grant {
        holder: Holder::Principal(town.friend),
        access: Access::Write,
        scope: Scope::Subject {
            ty: task(),
            subject: Subject::Entity("t".into()),
        },
        not_before: None,
        not_after: Some(WallTime(NOW + 10)),
    };
    let stated = town
        .w
        .mesh
        .node_mut(voter)?
        .state(project, Statement::Grant(one))?;
    town.w.mesh.deliver(near, &stated)?;
    assert_eq!(
        given(&town, town.friend)?,
        [right(note()), right(task()), theirs.clone()]
    );
    town.w.mesh.set_now(NOW + 11);
    town.w.mesh.expire(near)?;
    assert_eq!(given(&town, town.friend)?, [right(note()), theirs]);
    Ok(())
}

/// The fixed words that a person's change may not say.
#[test]
fn a_change_in_a_session_that_names_a_user_is_kept_by_nobody() -> Outcome {
    let mut town = Town::new()?;
    let tab = town.sign_in("tab", 0, 0)?;
    let [near, _] = town.servers;
    let by_name = Origin {
        operation: origin("edit", None).operation.map(|operation| Operation {
            user: Some("somebody else".into()),
            ..operation
        }),
        ..origin("edit", None)
    };
    let change = town.change(tab, set(note(), "n", &[("title", "1")])?, Some(by_name))?;
    assert_eq!(
        change.writer,
        NodeId::of_first_key(&town.w.mesh.key(tab.node)?.public())
    );
    let forged = town.forge(tab, &Content::Change(Box::new(change)))?;
    assert!(matches!(
        town.w.mesh.deliver(near, &forged)?,
        Verdict::Refused(Refused::Malformed(_))
    ));
    Ok(())
}

/// The holder of a session's key gives a change the group of a migration,
/// which the undo of everybody passes over.
#[test]
fn a_change_in_a_session_with_the_group_of_a_migration_is_refused() -> Outcome {
    let mut town = Town::new()?;
    let [near, far] = town.servers;
    let voter = town.voter;
    let tab = town.sign_in("tab", 0, 0)?;
    let other = town.sign_in("other", 1, 1)?;
    let first = town.title(tab, "first", "one")?;
    town.share(&[tab.node, near, far, voter, other.node])?;
    let project = town.w.project;
    let seen = Seen::new(ids(&first));
    let hostile = |town: &Town, value: &str, marked: bool| -> Outcome<Entry> {
        let mut draft = set(note(), "n", &[("title", value)])?;
        draft.edit = draft.edit.map_seen(|_, _| seen.clone());
        let mut change = town.change(tab, draft, None)?;
        if marked {
            let Edit::Fields(edits) = &change.edit else {
                return Err("fields".into());
            };
            change.group =
                myko_entry::MigrationId::of(&project, &change.ty.package, change.ty.major)
                    .group(edits);
        }
        town.forge(tab, &Content::Change(Box::new(change)))
    };
    let marked = hostile(&town, "hostile", true)?;
    for who in [voter, far, near, other.node] {
        assert_eq!(
            town.w.mesh.deliver(who, &marked)?,
            Verdict::Refused(Refused::MigrationInSession)
        );
        assert_eq!(town.shown(who, "n", "title")?.as_deref(), Some("one"));
        assert_eq!(town.open(who, town.guest)?, ["first"]);
    }
    // The reader does not lean on that refusal.
    let mut records = town.w.mesh.node(voter)?.records(&project)?;
    for record in &mut records {
        if record.header().id() == marked.header().id() {
            record.shelf = Shelf::Accepted;
        }
    }
    let taken = Histories::of(project, records).done_by(&town.guest);
    let id = marked.header().id();
    assert!(taken.iter().any(|done| done.changes == [id]));
    town.undo(other, &tab.did("first"), "undo-1")??;
    assert_eq!(town.shown(other.node, "n", "title")?, None);
    // Without the group it is a transaction of the person's like any other.
    let plain = hostile(&town, "plain", false)?;
    assert_eq!(town.w.mesh.deliver(voter, &plain)?, Verdict::Accepted);
    assert_eq!(town.list(voter, town.guest)?.len(), 2);
    Ok(())
}

/// A session that may write one type says that it takes back what the person
/// did in a type of the same name in another package, with the same id.
#[test]
fn an_undo_reaches_no_row_of_the_same_name_in_another_package() -> Outcome {
    let mut town = Town::new()?;
    let [near, far] = town.servers;
    let voter = town.voter;
    let project = town.w.project;
    let (lamp_note, lamps) = town.lamp_note()?;
    town.share(&[voter, near, far])?;
    let wide = town.sign_in("wide", 0, 0)?;
    let parts = town.edit(wide, "edit", vec![set(note(), "n", &[("title", "1")])?])?;
    let only = vec![Right {
        root: project,
        ty: lamp_note.clone(),
    }];
    let small = town.sign_in_for("small", 1, 1, only)?;
    town.share(&[wide.node, small.node, voter, near, far])?;
    let draft = set(lamp_note, "n", &[("title", "x")])?;
    let mut change = town.change(
        small,
        draft,
        Some(origin("claim", Undoes::entries(ids(&parts)))),
    )?;
    change.by = ActsBy::Session {
        session: small.session,
        grant: Some(lamps),
        proof: None,
    };
    let claim = town.forge(small, &Content::Change(Box::new(change)))?;
    for who in [voter, far, wide.node] {
        assert_eq!(town.w.mesh.deliver(who, &claim)?, Verdict::Accepted);
        // So it is at a node that knows no level of the other package.
        let records = town.w.mesh.node(who)?.records(&project)?;
        let histories = Histories::of(project, records);
        assert!(!histories.is_undone(wide.did("edit")));
        let edit = town.list(who, town.guest)?;
        let edit = edit.iter().find(|done| done.did == wide.did("edit"));
        assert_eq!(edit.ok_or("the edit")?.refused, None);
    }
    town.undo(wide, &wide.did("edit"), "u")??;
    assert_eq!(town.shown(wide.node, "n", "title")?, None);
    Ok(())
}

/// What a session's key writes in the note `n` at another major, with `undoes`.
fn at_major(town: &mut Town, tab: Tab, major: u32, undoes: Option<Undoes>) -> Outcome<Entry> {
    let ty = TypeName { major, ..note() };
    let draft = set(ty, "n", &[("title", "x")])?;
    let change = town.change(tab, draft, Some(origin("claim", undoes)))?;
    let entry = town.forge(tab, &Content::Change(Box::new(change)))?;
    assert_eq!(town.w.mesh.deliver(tab.node, &entry)?, Verdict::Accepted);
    Ok(entry)
}

/// A change of a major above the level shows nothing, and one of an older major
/// replaces nothing at the level. So neither takes back what it names, and
/// neither is in the way.
#[test]
fn an_undo_at_a_major_that_replaces_nothing_takes_nothing_back() -> Outcome {
    for major in [0, 2, u32::MAX] {
        let mut town = Town::new()?;
        let tab = town.sign_in("tab", 0, 0)?;
        let edit = town.title(tab, "edit", "one")?;
        let undoes = Undoes::entries(ids(&edit));
        let claim = at_major(&mut town, tab, major, undoes)?;
        town.finish(tab, "claim", &ids(&[claim]))?;
        let list = town.list(tab.node, town.guest)?;
        let of = |name: &str| list.iter().find(|done| done.did == tab.did(name));
        assert_eq!(of("edit").ok_or("the edit")?.refused, None, "{major}");
        if major > 1 {
            let claim = of("claim").ok_or("the claim")?;
            assert_eq!(claim.refused, Some(Refusal::AboveLevel));
            assert_eq!(town.shown(tab.node, "n", "title")?.as_deref(), Some("one"));
        } else {
            town.undo(tab, &tab.did("claim"), "u1")??;
        }
        town.undo(tab, &tab.did("edit"), "u2")??;
        assert_eq!(town.shown(tab.node, "n", "title")?, None);
    }
    Ok(())
}

/// The value to put back is of an older major. The person is told, and may
/// leave the field empty.
#[test]
fn an_older_value_below_a_change_keeps_nobody_from_undoing_it() -> Outcome {
    let mut town = Town::new()?;
    let project = town.w.project;
    let tab = town.sign_in("tab", 0, 0)?;
    at_major(&mut town, tab, 0, None)?;
    town.title(tab, "edit", "one")?;
    let refused = town.undo(tab, &tab.did("edit"), "u")?;
    assert!(matches!(refused, Err(UndoRefused::OlderMajor(_))));
    let asked = Asked {
        undoes: tab.did("edit"),
        transaction: "u".into(),
        command: "Undo".into(),
        parts: Parts::All,
        older: Older::Empty,
    };
    let node = town.w.mesh.node_mut(tab.node)?;
    undo(node, project, tab.session, &asked)?;
    assert_eq!(town.shown(tab.node, "n", "title")?, None);
    Ok(())
}

/// Of two values that did not know each other the undo writes the one that was
/// displayed. When that one is of an older major, its bytes are of another
/// shape, so they are not written at the level.
#[test]
fn an_older_value_of_two_is_not_written_at_the_level() -> Outcome {
    let mut town = Town::new()?;
    let tab = town.sign_in("tab", 0, 0)?;
    let ty = TypeName { major: 0, ..note() };
    let draft = set(ty, "n", &[("title", "x")])?;
    let mut older = town.change(tab, draft, Some(origin("older", None)))?;
    let high = Height::new(9).ok_or("a height")?;
    older.edit = older.edit.map_seen(|_, seen| seen.clone().at(high));
    town.title(tab, "beside", "one")?;
    let older = town.forge(tab, &Content::Change(Box::new(older)))?;
    assert_eq!(town.w.mesh.deliver(tab.node, &older)?, Verdict::Accepted);
    assert!(town.shown(tab.node, "n", "title").is_err(), "a collision");
    town.title(tab, "edit", "two")?;
    let refused = town.undo(tab, &tab.did("edit"), "u")?;
    assert!(matches!(refused, Err(UndoRefused::OlderMajor(_))));
    assert_eq!(town.shown(tab.node, "n", "title")?.as_deref(), Some("two"));
    Ok(())
}

/// An undo that wrote more than it took back changed the row. The refusal
/// names it, and the person undoes it first.
#[test]
fn an_undo_that_wrote_more_than_it_took_back_is_named_when_it_is_in_the_way() -> Outcome {
    let mut town = Town::new()?;
    let tab = town.sign_in("tab", 0, 0)?;
    let first = town.edit(tab, "first", vec![set(note(), "n", &[("on", "1")])?])?;
    town.title(tab, "edit", "one")?;
    let project = town.w.project;
    let node = town.w.mesh.node_mut(tab.node)?;
    let undoes = Undoes::entries(ids(&first));
    let draft = set(note(), "n", &[("title", "x")])?;
    let made =
        node.write_seen_in_session(project, tab.session, vec![(draft, origin("claim", undoes))])?;
    town.finish(tab, "claim", &ids(&made))?;
    let refused = town.undo(tab, &tab.did("edit"), "u")?;
    let Err(UndoRefused::InTheWay(blocked)) = refused else {
        return Err(format!("{refused:?}").into());
    };
    assert_eq!(blocked.by, ids(&made).first().copied());
    town.undo(tab, &tab.did("claim"), "u1")??;
    town.undo(tab, &tab.did("edit"), "u2")??;
    assert_eq!(town.shown(tab.node, "n", "title")?, None);
    Ok(())
}

/// The person signed out. The holder of the old key shows a header and says
/// that it is a part of what the person did before.
#[test]
fn a_finish_by_a_key_whose_session_ended_counts_for_nothing() -> Outcome {
    let mut town = Town::new()?;
    let [near, far] = town.servers;
    let voter = town.voter;
    let tab = town.sign_in("tab", 0, 0)?;
    town.title(tab, "e1", "one")?;
    town.share(&[tab.node, voter, near, far])?;
    town.w.mesh.receipt(voter, town.w.project)?;
    town.sign_out(tab)?;
    town.share(&[tab.node, voter, near, far])?;
    assert_eq!(town.open(voter, town.guest)?, ["e1"]);
    let hidden = town.change(tab, set(note(), "zz", &[("title", "x")])?, None)?;
    let hidden = town.forge(tab, &Content::Change(Box::new(hidden)))?;
    let finish = FinishedParts::new("e1".into(), [hidden.header().id()]).ok_or("a part")?;
    let finish = FinishedInSession::new(tab.session, vec![finish]).ok_or("a finish")?;
    let finish = town.forge(tab, &Content::FinishedInSession(finish))?;
    for who in [voter, far] {
        town.w.mesh.deliver_header(who, &hidden)?;
        assert!(matches!(
            town.w.mesh.deliver(who, &finish)?,
            Verdict::NotInForce(_)
        ));
        assert_eq!(town.open(who, town.guest)?, ["e1"]);
    }
    let next = town.sign_in("next", 1, 1)?;
    town.copy(voter, next.node)?;
    town.undo(next, &tab.did("e1"), "u")??;
    Ok(())
}

/// A change that voters decided, in an entry of the session's own key.
fn carried(town: &Town, tab: Tab, draft: &Draft, named: &str) -> Outcome<Entry> {
    let mut change = town.change(tab, draft.clone(), Some(origin(named, None)))?;
    change.authority.clone_from(&draft.authority);
    town.forge(tab, &Content::Change(Box::new(change)))
}

fn decided(town: &Town, id: &str, value: &str) -> Outcome<Draft> {
    let mut draft = set(note(), id, &[("title", value)])?;
    draft.authority = town.w.mesh.decide(
        town.w.owner,
        town.w.project,
        &draft,
        RecordVersion(1),
        &[town.voter, town.second],
    )?;
    Ok(draft)
}

/// The holder of a session's key carries a decision and says that it is a part
/// of what the person did. The person sees it, and undoes the rest.
#[test]
fn what_a_session_carries_and_no_undo_takes_back_is_listed_on_its_own() -> Outcome {
    let mut town = Town::new()?;
    let [near, far] = town.servers;
    let tab = town.sign_in("tab", 0, 0)?;
    let parts = town.title(tab, "edit", "one")?;
    // A decision on the same row that says it takes the edit back.
    let on_the_row = decided(&town, "n", "decided")?;
    let claims = Some(origin("claims", Undoes::entries(ids(&parts))));
    let mut claims = town.change(tab, on_the_row.clone(), claims)?;
    claims.authority = on_the_row.authority;
    let claims = town.forge(tab, &Content::Change(Box::new(claims)))?;
    let verdict = town.w.mesh.deliver(tab.node, &claims)?;
    assert_eq!(verdict, Verdict::Accepted);
    let decision = carried(&town, tab, &decided(&town, "m", "decided")?, "edit")?;
    let id = decision.header().id();
    town.w.mesh.deliver(tab.node, &decision)?;
    // The person's own key says that it takes the decision back.
    let claim = Some(origin("claim", Undoes::entries([id])));
    let claim = town.change(tab, set(note(), "m", &[("other", "x")])?, claim)?;
    let claim = town.forge(tab, &Content::Change(Box::new(claim)))?;
    town.w.mesh.deliver(tab.node, &claim)?;
    town.share(&[tab.node, town.voter, town.second, near, far])?;
    for at in [town.voter, far] {
        let list = town.list(at, town.guest)?;
        let alone = list
            .iter()
            .find(|done| done.did == tab.did(&id.to_string()));
        let alone = alone.ok_or("the decision is not listed")?;
        assert_eq!(alone.refused, Some(Refusal::Fixed));
        assert_eq!(alone.changes, [id]);
        let claimed = list.iter().find(|done| done.did == tab.did("claim"));
        assert!(!claimed.ok_or("the claim")?.is_undo);
        assert!(town.open(at, town.guest)?.contains(&"edit".to_owned()));
    }
    let undone = town.undo(tab, &tab.did(&id.to_string()), "u-1")?;
    assert_eq!(undone, refusal(Refusal::Fixed));
    town.undo(tab, &tab.did("edit"), "u-2")??;
    assert_eq!(
        town.shown(tab.node, "n", "title")?.as_deref(),
        Some("decided")
    );
    Ok(())
}

/// The voters decided a field before the person wrote in the row. The holder of
/// a session's key signs the same decision again, after the person's change.
#[test]
fn an_old_decision_carried_again_keeps_nothing_from_being_undone() -> Outcome {
    let mut town = Town::new()?;
    let [near, far] = town.servers;
    let old = decided(&town, "n", "decided")?;
    let project = town.w.project;
    let first = town
        .w
        .mesh
        .node_mut(town.voter)?
        .write(project, old.clone())?;
    town.share(&[town.voter, town.second, near, far])?;
    let tab = town.sign_in("tab", 0, 0)?;
    let mine = set(note(), "n", &[("title", "mine"), ("body", "mine")])?;
    town.edit(tab, "edit", vec![mine])?;
    // Another person's session may carry it as well.
    let theirs = town.sign_in("theirs", 0, 2)?;
    town.copy(theirs.node, tab.node)?;
    for carrier in [tab, theirs] {
        let again = carried(&town, carrier, &old, "again")?;
        assert_ne!(again.header().id(), first.header().id());
        assert_eq!(town.w.mesh.deliver(tab.node, &again)?, Verdict::Accepted);
    }
    town.undo(tab, &tab.did("edit"), "u")??;
    assert_eq!(town.shown(tab.node, "n", "body")?, None);
    Ok(())
}

/// The voters decided another field of the row and did not know of the person's
/// change. The holder of a session's key carries the decision afterwards.
#[test]
fn a_decision_follows_what_it_names_and_not_what_its_carrier_knew() -> Outcome {
    let mut town = Town::new()?;
    let decision = decided(&town, "n", "decided")?;
    let tab = town.sign_in("tab", 0, 0)?;
    let mine = set(note(), "n", &[("body", "mine")])?;
    town.edit(tab, "edit", vec![mine])?;
    let carried = carried(&town, tab, &decision, "carried")?;
    let verdict = town.w.mesh.deliver(tab.node, &carried)?;
    assert_eq!(verdict, Verdict::Accepted);
    town.undo(tab, &tab.did("edit"), "u")??;
    assert_eq!(town.shown(tab.node, "n", "body")?, None);
    assert_eq!(
        town.shown(tab.node, "n", "title")?.as_deref(),
        Some("decided")
    );
    Ok(())
}

/// A change that names no transaction has its entry's id for one. The holder of
/// the key names that id afterwards, and leaves it open.
#[test]
fn a_change_that_names_another_entry_joins_nothing() -> Outcome {
    let mut town = Town::new()?;
    let tab = town.sign_in("tab", 0, 0)?;
    town.share(&[town.servers[0], town.voter])?;
    let alone = town.change(tab, set(note(), "n", &[("title", "1")])?, None)?;
    let alone = town.forge(tab, &Content::Change(Box::new(alone)))?;
    town.w.mesh.deliver(town.voter, &alone)?;
    let name = alone.header().id().to_string();
    let joins = Some(origin(&name, None));
    let joins = town.change(tab, set(note(), "m", &[("title", "2")])?, joins)?;
    let joins = town.forge(tab, &Content::Change(Box::new(joins)))?;
    town.w.mesh.deliver(town.voter, &joins)?;
    let list = town.list(town.voter, town.guest)?;
    assert_eq!(list.len(), 2);
    for entry in [&alone, &joins] {
        let id = entry.header().id();
        let done = list.iter().find(|done| done.changes == [id]);
        let done = done.ok_or("a change that is not listed on its own")?;
        assert_eq!(done.did, tab.did(&id.to_string()));
        assert_eq!(done.refused, None);
    }
    Ok(())
}

/// Two sessions of one person make the same row, and neither knew the other.
/// Each can be undone, and neither waits for the other.
#[test]
fn of_two_rows_made_at_once_by_one_person_each_can_be_undone() -> Outcome {
    let mut town = Town::new()?;
    let one = town.sign_in("one", 0, 0)?;
    let two = town.sign_in("two", 1, 1)?;
    for (tab, value) in [(one, "1"), (two, "2")] {
        let row = set(note(), "n", &[("id", "n"), ("title", value)])?;
        town.edit(tab, "make", vec![row])?;
    }
    let [near, far] = town.servers;
    town.share(&[one.node, two.node, near, far])?;
    town.undo(one, &one.did("make"), "u-1")??;
    assert_eq!(town.shown(one.node, "n", "title")?.as_deref(), Some("2"));
    town.undo(one, &two.did("make"), "u-2")??;
    assert_eq!(town.shown(one.node, "n", "title")?, None);
    Ok(())
}

/// The framework's boundary ends the undo of what users did before it. A
/// session that may write anything there makes none.
#[test]
fn a_session_draws_no_boundary() -> Outcome {
    let mut town = Town::new()?;
    let (voter, project) = (town.voter, town.w.project);
    let package = item_origin("UndoHistoryBoundary")
        .ok_or("the type")?
        .package;
    let boundary = TypeName::new(package, "UndoHistoryBoundary", 1);
    let whole = town.w.mesh.node_mut(voter)?.state(
        project,
        Statement::Grant(Grant {
            holder: Holder::Principal(town.guest),
            access: Access::Write,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        }),
    )?;
    town.share(&[voter, town.servers[0]])?;
    let right = Right {
        root: project,
        ty: boundary.clone(),
    };
    let tab = town.sign_in_for("tab", 0, 0, vec![right])?;
    let by = Origin {
        operation: origin("edit", None).operation.map(|operation| Operation {
            user: Some("ann".into()),
            ..operation
        }),
        ..origin("edit", None)
    };
    let node = town.w.mesh.node_mut(voter)?;
    let theirs = node.write_seen_from(
        project,
        set(note(), "m", &[("title", "1")])?,
        Some(by),
        None,
    )?;
    let user = Finish {
        transaction: "edit".into(),
        user: "ann".into(),
    };
    node.finish_transactions(project, vec![user])?;
    let mut drawn = origin("boundary", None);
    if let Some(operation) = &mut drawn.operation {
        operation.command = "myko:undo-history-boundary".into();
    }
    let mut draft = set(boundary, "b", &[("id", "b")])?;
    draft.edit = draft
        .edit
        .map_seen(|_, _| Seen::new(vec![theirs.header().id()]));
    let mut change = town.change(tab, draft, Some(drawn))?;
    change.by = ActsBy::Session {
        session: tab.session,
        grant: Some(whole.header().id()),
        proof: None,
    };
    let drawn = town.forge(tab, &Content::Change(Box::new(change)))?;
    town.copy(tab.node, voter)?;
    assert_eq!(town.w.mesh.deliver(voter, &drawn)?, Verdict::Accepted);
    let histories = Histories::of(project, town.w.mesh.node(voter)?.records(&project)?);
    assert_eq!(histories.undoable("ann"), ["edit".into()]);
    assert_eq!(town.list(voter, town.guest)?.len(), 1);
    Ok(())
}

/// Two builds name the ends of an edge at the majors that each reads. It is one
/// edge, for the node and for undo.
#[test]
fn an_edge_is_one_row_whatever_major_its_ends_are_named_at() -> Outcome {
    let mut town = Town::new()?;
    let (ty, lamps) = town.lamp_note()?;
    let (near, project) = (town.servers[0], town.w.project);
    town.copy(town.voter, near)?;
    let right = Right {
        root: project,
        ty: ty.clone(),
    };
    let tab = town.sign_in_for("tab", 0, 0, vec![right])?;
    let mut before = Seen::default();
    for (major, name) in [(1, "first"), (2, "second")] {
        let end = |id: &str| EntityRef {
            ty: TypeName { major, ..note() },
            id: id.into(),
        };
        let mut draft = set(ty.clone(), "n", &[("title", name)])?;
        draft.subject = Subject::Edge {
            from: end("a"),
            to: end("b"),
        };
        draft.edit = draft.edit.map_seen(|_, _| before.clone());
        let mut change = town.change(tab, draft, Some(origin(name, None)))?;
        change.by = ActsBy::Session {
            session: tab.session,
            grant: Some(lamps),
            proof: None,
        };
        let entry = town.forge(tab, &Content::Change(Box::new(change)))?;
        assert_eq!(town.w.mesh.deliver(near, &entry)?, Verdict::Accepted);
        before = Seen::new(vec![entry.header().id()]);
    }
    let records = town.w.mesh.node(near)?.records(&project)?;
    let histories = Histories::of(project, records).with_sessions(|_| true);
    let blocking = |name: &str| -> Outcome<Vec<Option<EntryId>>> {
        let rows = histories.plan(tab.did(name), &[], |_| (1, [1].into()))?;
        Ok(rows.into_iter().map(|row| row.blocking).collect())
    };
    assert_eq!(
        Seen::new(blocking("first")?.into_iter().flatten().collect()),
        before
    );
    assert_eq!(blocking("second")?, [None]);
    Ok(())
}

struct Dice(u64);

impl Dice {
    const fn roll(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        let bound = u64::try_from(bound).unwrap_or(u64::MAX).max(1);
        usize::try_from(self.roll().checked_rem(bound).unwrap_or(0)).unwrap_or(0)
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> Option<T> {
        from.get(self.below(from.len())).cloned()
    }
}

/// The histories of a town, and what came of them.
type Tally = BTreeMap<String, usize>;

fn count(tally: &mut Tally, what: &str) {
    let held = tally.entry(what.to_owned()).or_default();
    *held = held.saturating_add(1);
}

const FIELDS: [&str; 3] = ["id", "title", "body"];
/// The histories that share a town. Each has a row of its own.
const IN_A_TOWN: u64 = 20;

/// Hands `to` an entry that it may lack. The node answers for itself, and other
/// histories check its answers.
fn hand(town: &mut Town, to: Who, entry: &Entry) -> Outcome {
    let node = town.w.mesh.node_mut(to)?;
    let held = node.standing_of(&entry.header().id());
    if held?.is_none_or(|held| held.verdict != Verdict::Accepted) {
        node.receive(&Delivery::Full(entry.clone()).encode())?;
    }
    Ok(())
}

/// One row that two or three people write and undo, each at a node that hears
/// of the others late.
struct Shared<'a> {
    town: &'a mut Town,
    tabs: Vec<Tab>,
    row: String,
    /// Who wrote each entry, and the entries in the order they were made.
    by: BTreeMap<EntryId, PrincipalId>,
    made: Vec<Entry>,
    /// The value that a transaction wrote, by its name.
    wrote: BTreeMap<String, String>,
}

/// A field, the entry of a value in it, and the value.
type Standing = (&'static str, EntryId, Option<Vec<u8>>);

impl Shared<'_> {
    /// What stands in each field at `tab`, as its writer and its value.
    fn standing(&self, tab: Tab) -> Outcome<BTreeSet<Standing>> {
        let node = self.town.w.mesh.node(tab.node)?;
        let row = Subject::Entity(self.row.as_str().into());
        let mut standing = BTreeSet::new();
        for field in FIELDS {
            let sides = node.current(self.town.w.project, &note(), &row, field)?;
            let sides = sides.into_iter();
            standing.extend(sides.map(|side| (field, side.entry, side.value)));
        }
        Ok(standing)
    }

    /// Takes in what the node of `tab` wrote since.
    fn note(&mut self, tab: Tab) -> Outcome {
        let project = self.town.w.project;
        let chain = ChainId::of(&self.town.w.mesh.key(tab.node)?.public(), &project);
        for record in self.town.w.mesh.node(tab.node)?.records(&project)? {
            let id = record.header().id();
            if let Delivery::Full(entry) = record.durable().delivery()
                && record.header().chain() == chain
                && !self.by.contains_key(&id)
            {
                self.by.insert(id, tab.person);
                self.made.push(entry.clone());
            }
        }
        Ok(())
    }

    fn write(&mut self, tab: Tab, name: &str, dice: &mut Dice) -> Outcome {
        let draft = if dice.chance(12) {
            Draft {
                edit: Edit::Remove(Seen::default()),
                ..set(note(), &self.row, &[("title", "")])?
            }
        } else {
            let mut fields = Vec::new();
            if dice.chance(25) {
                fields.push(("id", self.row.as_str()));
            }
            if dice.chance(30) {
                fields.push(("body", name));
            }
            if fields.is_empty() || dice.chance(80) {
                fields.push(("title", name));
            }
            set(note(), &self.row, &fields)?
        };
        self.town.edit(tab, name, vec![draft])?;
        self.wrote.insert(name.to_owned(), name.to_owned());
        self.note(tab)
    }

    fn undo(&mut self, tab: Tab, name: &str, dice: &mut Dice, tally: &mut Tally) -> Outcome {
        let list = self.town.list(tab.node, tab.person)?;
        let open: Vec<Done> = list
            .into_iter()
            .filter(|done| done.refused.is_none())
            .filter(|done| done.changes.iter().any(|id| self.by.contains_key(id)))
            .collect();
        let Some(chosen) = dice.pick(&open) else {
            return Ok(());
        };
        let before = self.standing(tab)?;
        let done = self.town.undo(tab, &chosen.did, name)?;
        self.note(tab)?;
        let after = self.standing(tab)?;
        let says =
            |what: &str| format!("{what} by {:?}: {before:?} and then {after:?}", chosen.did);
        match done {
            Err(UndoRefused::InTheWay(blocked)) => {
                count(tally, "in the way");
                if before != after || blocked.by.is_none() {
                    return Err(says("a refusal").into());
                }
                return Ok(());
            }
            Err(other) => return Err(other.into()),
            Ok(_) if chosen.is_undo => count(tally, "an undo undone"),
            Ok(_) => count(tally, "undone"),
        }
        let is_mine = |id: &EntryId| self.by.get(id) == Some(&tab.person);
        // What another person wrote stands as it did.
        for theirs in before.iter().filter(|(_, id, _)| !is_mine(id)) {
            count(tally, "a value of another person beside an undo");
            if !after.contains(theirs) {
                return Err(says("a value is lost").into());
            }
        }
        // What was undone does not.
        for (_, id, value) in after.iter().filter(|(_, id, _)| is_mine(id)) {
            let wrote = self.wrote.get(&*chosen.did.transaction);
            let is_it = wrote.is_some_and(|wrote| Some(wrote.as_bytes()) == value.as_deref());
            // An absence that nothing took the place of shows nothing.
            if value.is_some() && chosen.changes.contains(id) || is_it {
                return Err(says("it still stands").into());
            }
        }
        if before.iter().filter(|(_, id, _)| !is_mine(id)).count() > 1 {
            count(tally, "more than one value beside an undo");
        }
        Ok(())
    }

    /// Hands `to` some of what was made, in any order when it is late.
    fn hear(&mut self, to: Tab, percent: usize, dice: &mut Dice) -> Outcome {
        for entry in &self.made {
            if dice.chance(percent) {
                hand(self.town, to.node, entry)?;
            }
        }
        Ok(())
    }

    fn run(&mut self, dice: &mut Dice, tally: &mut Tally) -> Outcome {
        let steps = dice.below(12).saturating_add(4);
        for step in 0..steps {
            let tab = dice.pick(&self.tabs).ok_or("a tab")?;
            let name = format!("{}-{step}", self.row);
            match dice.below(10) {
                0..=3 => self.write(tab, &name, dice)?,
                4..=6 => self.undo(tab, &name, dice, tally)?,
                _ => {
                    let percent = dice.pick(&[50, 90, 100]).ok_or("a share")?;
                    self.hear(tab, percent, dice)?;
                }
            }
        }
        let mut all = BTreeSet::new();
        for tab in self.tabs.clone() {
            for _ in 0..2 {
                self.hear(tab, 100, dice)?;
            }
            all.insert(self.standing(tab)?);
        }
        if all.len() != 1 {
            return Err(format!("the nodes do not agree: {all:?}").into());
        }
        count(tally, "histories");
        Ok(())
    }
}

/// The histories of one town, and the first that failed.
fn town_of_histories(first: u64, tally: &mut Tally) -> Outcome {
    let mut town = Town::new()?;
    let mut tabs = Vec::new();
    for (login, server) in [(0, 0), (2, 0), (3, 1), (1, 1)] {
        tabs.push(town.sign_in(&format!("tab {login}"), server, login)?);
    }
    let nodes: Vec<Who> = tabs.iter().map(|tab| tab.node).collect();
    town.share(&nodes)?;
    for history in first..first.saturating_add(IN_A_TOWN) {
        let mut dice = Dice(history.wrapping_mul(0x9e6c_63d0_876a_9a47));
        // Two people, three, or three with one of them in two sessions.
        let people = dice.below(3).saturating_add(2);
        let mut shared = Shared {
            town: &mut town,
            tabs: tabs.iter().copied().take(people).collect(),
            row: format!("h{history}"),
            by: BTreeMap::new(),
            made: Vec::new(),
            wrote: BTreeMap::new(),
        };
        // What came before is no part of this one.
        for tab in &tabs {
            for record in shared
                .town
                .w
                .mesh
                .node(tab.node)?
                .records(&shared.town.w.project)?
            {
                shared.by.insert(record.header().id(), tab.person);
            }
        }
        let done = shared.run(&mut dice, tally);
        if let Err(error) = done {
            return Err(format!("history {history}: {error}").into());
        }
        let made = std::mem::take(&mut shared.made);
        for tab in tabs.iter().skip(people) {
            for entry in made.iter().chain(&made) {
                hand(&mut town, tab.node, entry)?;
            }
        }
    }
    Ok(())
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// `MYKO_UNDO_HISTORIES` sets how many histories run, `MYKO_HISTORY_THREADS` on
/// how many threads, and `MYKO_UNDO_HISTORY_FROM` the number of the first.
#[test]
fn no_undo_takes_away_what_another_person_wrote() -> Outcome {
    let histories = setting("MYKO_UNDO_HISTORIES", 400);
    let threads = setting("MYKO_HISTORY_THREADS", 2).max(1);
    let first = setting("MYKO_UNDO_HISTORY_FROM", 0);
    let towns = histories.div_ceil(IN_A_TOWN);
    let workers: Vec<_> = (0..threads)
        .map(|thread| {
            std::thread::spawn(move || {
                let (mut tally, mut failures) = (Tally::new(), Vec::new());
                for town in (0..towns).filter(|town| town.checked_rem(threads) == Some(thread)) {
                    let from = first.saturating_add(town.saturating_mul(IN_A_TOWN));
                    if let Err(error) = town_of_histories(from, &mut tally) {
                        failures.push(error.to_string());
                    }
                }
                (tally, failures)
            })
        })
        .collect();
    let (mut tally, mut failures) = (Tally::new(), Vec::new());
    for worker in workers {
        let (counted, failed) = worker.join().map_err(|_| "a worker")?;
        for (what, times) in counted {
            let held = tally.entry(what).or_default();
            *held = held.saturating_add(times);
        }
        failures.extend(failed);
    }
    for (what, times) in &tally {
        println!("  {what}: {times}");
    }
    let shown: Vec<_> = failures.iter().take(5).collect();
    assert!(failures.is_empty(), "{} failed: {shown:#?}", failures.len());
    Ok(())
}

/// A whole second at which a session is over.
const OVER: u64 = NOW + LONGEST + 1000;

/// A clock that says a session is over once it was read so many times.
struct Ticks {
    left: Rc<Cell<u64>>,
}

impl Clock for Ticks {
    fn now(&self) -> WallTime {
        let left = self.left.get();
        self.left.set(left.saturating_sub(1));
        WallTime(if left == 0 { OVER } else { NOW })
    }
}

struct Salts(u64);

impl Entropy for Salts {
    fn fill(&mut self, into: &mut [u8]) {
        self.0 = self.0.wrapping_add(1);
        for (byte, from) in into.iter_mut().zip(self.0.to_be_bytes().iter().cycle()) {
            *byte = *from;
        }
    }
}

/// The time of a session runs out at each moment of an undo of three rows. The
/// person is told that nothing was written only when nothing was, and else
/// which changes were. In the next session they undo what is left.
#[test]
fn an_undo_whose_session_ends_on_the_way_says_what_it_wrote() -> Outcome {
    let rows = ["n", "m", "o"];
    let mut seen = BTreeSet::new();
    for reads in 0.. {
        let mut town = Town::new()?;
        let tab = town.sign_in("tab", 0, 0)?;
        let drafts = rows.map(|row| set(note(), row, &[("title", "1")]));
        let drafts = drafts.into_iter().collect::<Outcome<Vec<_>>>()?;
        town.edit(tab, "edit", drafts)?;
        let (voter, project) = (town.voter, town.w.project);
        town.copy(tab.node, voter)?;
        town.w.mesh.receipt(voter, project)?;
        town.copy(voter, tab.node)?;

        let left = Rc::new(Cell::new(u64::MAX));
        let mut browser = Node::open(
            Identity::first(town.w.mesh.key(tab.node)?),
            town.w.mesh.snapshot(tab.node)?,
            Build::storing().reading(&note().package, 1),
            Env {
                clock: Box::new(Ticks {
                    left: Rc::clone(&left),
                }),
                entropy: Box::new(Salts(0)),
            },
        )?;
        let chain = ChainId::of(&browser.key(), &project);
        let top = browser.journal().top(&chain)?.ok_or("an edit")?;
        left.set(reads);
        let asked = Asked {
            undoes: tab.did("edit"),
            transaction: "u".into(),
            command: "Undo".into(),
            parts: Parts::All,
            older: Older::Refuse,
        };
        let done = undo(&mut browser, project, tab.session, &asked);
        let mut written = Vec::new();
        let mut at = top.next();
        while let Some(number) = at {
            let found = browser.journal().at(&chain, number)?;
            at = number.next().filter(|_| !found.is_empty());
            for record in &found {
                written.push(record.header().id());
                let bytes = record.delivery().encode();
                town.w.mesh.node_mut(voter)?.receive(&bytes)?;
            }
        }
        seen.insert(written.len());
        match done {
            Ok(done) => {
                assert_eq!(written.len(), rows.len() + 1, "the changes and the finish");
                written.pop();
                assert_eq!(done.changes, written);
                break;
            }
            Err(UndoRefused::SessionEnded) => assert_eq!(written, []),
            Err(UndoRefused::Partly { changes, why }) => {
                assert_eq!(changes, written);
                assert_eq!(*why, UndoRefused::SessionEnded);
                assert!(!changes.is_empty());
            }
            Err(other) => return Err(format!("after {reads}: {other:?}").into()),
        }

        // The voter had them in time and confirms them.
        town.w.mesh.receipt(voter, project)?;
        town.w.mesh.set_now(OVER);
        for who in [voter, town.servers[1]] {
            town.w.mesh.expire(who)?;
        }
        town.copy(voter, town.servers[1])?;
        let next = town.sign_in("next", 1, 1)?;
        town.copy(voter, next.node)?;
        let is_all_back = written.len() == rows.len();
        match town.undo(next, &tab.did("edit"), "v")? {
            Ok(done) => assert!(!is_all_back && !done.changes.is_empty(), "{written:?}"),
            Err(UndoRefused::Refusal(Refusal::Undone)) => assert!(is_all_back, "{written:?}"),
            Err(other) => return Err(format!("{} written: {other:?}", written.len()).into()),
        }
        for row in rows {
            assert_eq!(town.shown(next.node, row, "title")?, None, "after {reads}");
        }
    }
    assert_eq!(seen, BTreeSet::from([0, 1, 2, 3, 4]));
    Ok(())
}
