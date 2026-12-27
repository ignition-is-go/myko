//! The verbs of sessions: a person signs in on a page, and a browser acts
//! for them.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    Access, ActsBy, ActsFor, Authority, CONTROL, Change, Content, Entry, EntryId, Grant, Holder,
    IssuerKeys, Keypair, Login, Millis, PrincipalId, PublicKey, RecordVersion, Right, Root, Scope,
    SessionTerms, SignIn, SignInPage, Signer as _, SignsInFor, Statement, Through, TypeName,
    WallTime,
};
use myko_node::{Awaiting, Draft, Verdict, WriteError};
use myko_sign_in::talk::begin;

use crate::{
    mesh::{Disk, Mesh, Outcome, Who, note, relaxed},
    provider::{Provider, Said},
};

/// A session: a throwaway key, and the statement that lists its rights.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub key: PublicKey,
    pub statement: Entry,
}

/// What an edge that holds a valid session tries. Each one changes authority
/// or identity, so it needs a fresh proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeAttempt {
    BindLogin,
    DelegateToSelf,
    ChangeGrant,
    ChangeRole,
    ChangeOwner,
}

const HOUR: u64 = 3_600_000;

/// How far apart the clocks of the cases may be.
pub const SLACK: Millis = Millis(1000);

/// What the mesh knows of a session it made.
struct Begun {
    seed: [u8; 32],
    edge: Who,
    person: PrincipalId,
    owner: PrincipalId,
    root: Root,
}

pub struct SignIns {
    provider: Provider,
    begun: BTreeMap<PublicKey, Begun>,
    /// The entry each owner's node wrote for each statement, so nothing is
    /// stated twice.
    stated: Vec<(PrincipalId, Statement, EntryId)>,
    /// The entries with a proof that a voter judges when they arrive.
    to_judge: BTreeSet<EntryId>,
    /// Whether what an owner's node states is handed to no other node.
    is_quiet: bool,
}

impl Default for SignIns {
    fn default() -> Self {
        Self {
            provider: Provider::new("https://provider.example"),
            begun: BTreeMap::new(),
            stated: Vec::new(),
            to_judge: BTreeSet::new(),
            is_quiet: false,
        }
    }
}

impl<J: Disk> Mesh<J> {
    fn begun(&self, session: &Session) -> Outcome<&Begun> {
        Ok(self
            .sign_ins
            .begun
            .get(&session.key)
            .ok_or("no such session")?)
    }

    /// The nodes of the mesh that vote for `owner`.
    fn voters(&self, owner: PrincipalId) -> Outcome<Vec<Who>> {
        let mut voters = Vec::new();
        for who in self.all() {
            let node = self.node(who)?;
            if node.designated(&owner)?.is_some_and(|list| {
                list.member(&node.id())
                    .is_some_and(|member| member.roles.votes())
            }) {
                voters.push(who);
            }
        }
        Ok(voters)
    }

    /// The provider that everybody here signs in with.
    pub const fn provider(&self) -> &Provider {
        &self.sign_ins.provider
    }

    /// From now on only the node that states a login, a page or keys holds the
    /// entry. The others have to walk it.
    pub const fn state_quietly(&mut self) {
        self.sign_ins.is_quiet = true;
    }

    /// The entry in which a node of the owner says this, held by every node
    /// that holds the owner's founding, unless the mesh is quiet.
    pub fn stated(&mut self, owner: PrincipalId, statement: &Statement) -> Outcome<EntryId> {
        let known = self
            .sign_ins
            .stated
            .iter()
            .find(|(by, said, _)| *by == owner && said == statement);
        if let Some((.., entry)) = known {
            return Ok(*entry);
        }
        let voter = *self
            .voters(owner)?
            .first()
            .ok_or("the owner has no node here")?;
        let root = Root::Principal(owner);
        let entry = self.node_mut(voter)?.state(root, statement.clone())?;
        for who in self.all() {
            if !self.sign_ins.is_quiet && who != voter && self.node(who)?.owner_of(&root)?.is_some()
            {
                let verdict = self.deliver(who, &entry)?;
                if verdict != Verdict::Accepted {
                    return Err(
                        format!("the owner's statement was not accepted: {verdict:?}").into(),
                    );
                }
            }
        }
        let id = entry.header().id();
        self.sign_ins.stated.push((owner, statement.clone(), id));
        Ok(id)
    }

    fn client(&self, page: Who, signs_in_for: SignsInFor) -> Outcome<Arc<str>> {
        let what = match signs_in_for {
            SignsInFor::Sessions { .. } => "sessions",
            SignsInFor::Proofs { .. } => "proofs",
        };
        Ok(format!("{what} at {}", self.node(page)?.id()).into())
    }

    /// The page of `node` that signs people in for `signs_in_for`.
    fn page(
        &mut self,
        owner: PrincipalId,
        node: Who,
        signs_in_for: SignsInFor,
    ) -> Outcome<(EntryId, Arc<str>)> {
        let client = self.client(node, signs_in_for)?;
        let page = Statement::SignInPage(SignInPage {
            node: self.node(node)?.id(),
            issuer: Arc::clone(&self.sign_ins.provider.issuer),
            client: Arc::clone(&client),
            signs_in_for,
        });
        Ok((self.stated(owner, &page)?, client))
    }

    fn account(person: PrincipalId) -> Arc<str> {
        format!("the account of {person}").into()
    }

    /// The statements that say whose the account is and what the provider
    /// signs with.
    fn login_and_keys(
        &mut self,
        owner: PrincipalId,
        person: PrincipalId,
    ) -> Outcome<(EntryId, EntryId)> {
        let issuer = Arc::clone(&self.sign_ins.provider.issuer);
        let login = Statement::Login(Login {
            principal: person,
            issuer: Arc::clone(&issuer),
            subject: Self::account(person),
        });
        let keys = IssuerKeys::new(issuer, vec![Provider::key(0)?], WallTime(24 * HOUR))
            .ok_or("one key")?;
        Ok((
            self.stated(owner, &login)?,
            self.stated(owner, &Statement::IssuerKeys(keys))?,
        ))
    }

    /// A session for `person` held by `edge`, whose list of rights covers
    /// these roots and types. The person signs in on a page of `edge`, and
    /// the owner's nodes said before that they may.
    pub fn session(
        &mut self,
        edge: Who,
        person: PrincipalId,
        rights: &[(Root, TypeName)],
    ) -> Outcome<Session> {
        let (root, _) = rights.first().ok_or("a session has a right")?;
        let owner = self
            .node(edge)?
            .owner_of(root)?
            .ok_or("the edge does not hold the root")?;
        let (login, _) = self.login_and_keys(owner, person)?;
        let longest = Millis(HOUR);
        let (page, client) = self.page(owner, edge, SignsInFor::Sessions { longest })?;
        let seed =
            *blake3::hash(format!("session {}", self.sign_ins.begun.len()).as_bytes()).as_bytes();
        let key = Keypair::from_seed(&seed).public();
        let now = self.now();
        let terms = SessionTerms::new(
            (page, login),
            key,
            rights
                .iter()
                .map(|(root, ty)| Right {
                    root: *root,
                    ty: ty.clone(),
                })
                .collect(),
            WallTime(now.0.saturating_add(HOUR / 2)),
        );
        let token =
            self.sign_ins
                .provider
                .sign_in(&client, &Self::account(person), &terms.nonce(), now)?;
        let node = self.node_mut(edge)?;
        let session = begin(
            node.sign_ins(&owner)?,
            &node.id(),
            (terms, token),
            now,
            SLACK,
        )?;
        let statement = node.state(Root::Principal(owner), Statement::Session(session))?;
        self.sign_ins.begun.insert(
            key,
            Begun {
                seed,
                edge,
                person,
                owner,
                root: *root,
            },
        );
        Ok(Session { key, statement })
    }

    /// The key a browser holds for `session`.
    pub fn session_key(&self, session: &Session) -> Outcome<Keypair> {
        Ok(Keypair::from_seed(&self.begun(session)?.seed))
    }

    /// The grant of `person` that covers `draft` under `root`, on whichever
    /// node holds one.
    fn grant_of(&self, person: PrincipalId, root: Root, draft: &Draft) -> Outcome<Option<EntryId>> {
        for who in self.all() {
            for record in self.node(who)?.journal().everything()? {
                if let myko_entry::Delivery::Full(entry) = record.delivery()
                    && let Ok(myko_entry::Opened::Content(Content::Statement(statement))) =
                        entry.open()
                    && let Statement::Grant(grant) = *statement
                    && grant.holder == Holder::Principal(person)
                    && grant.allows(Access::Write, &draft.ty, &draft.subject)
                    && self.root_of(who, entry)? == root
                {
                    return Ok(Some(entry.header().id()));
                }
            }
        }
        Ok(None)
    }

    fn session_change(
        &self,
        writer: Who,
        session: &Session,
        root: Root,
        draft: &Draft,
    ) -> Outcome<Change> {
        let begun = self.begun(session)?;
        let mut change = self.change(writer, begun.person, draft.clone())?;
        change.by = ActsBy::Session {
            session: session.statement.header().id(),
            grant: if begun.person == begun.owner {
                None
            } else {
                self.grant_of(begun.person, root, draft)?
            },
            proof: None,
        };
        Ok(change)
    }

    /// Any content signed with the session's key after its last entry under
    /// `root`, without any checks.
    pub fn forge_in_session(
        &self,
        session: &Session,
        root: Root,
        content: &Content,
    ) -> Outcome<Entry> {
        let edge = self.begun(session)?.edge;
        let place = self.next_place(edge, &session.key, root)?;
        let entry = self.forge_with_key(&self.session_key(session)?, edge, place, content)?;
        self.note_forged(&entry)?;
        Ok(entry)
    }

    pub fn session_write(
        &mut self,
        session: &Session,
        root: Root,
        draft: &Draft,
    ) -> Outcome<Entry> {
        let edge = self.begun(session)?.edge;
        let mut change = self.session_change(edge, session, root, draft)?;
        change.writer = myko_entry::NodeId::of_first_key(&session.key);
        self.forge_in_session(session, root, &Content::Change(Box::new(change)))
    }

    /// An entry the edge signs with its own key in the session's name.
    pub fn write_in_session_name(
        &mut self,
        edge: Who,
        session: &Session,
        root: Root,
        draft: &Draft,
    ) -> Outcome<Entry> {
        let change = self.session_change(edge, session, root, draft)?;
        self.forge_content(edge, root, &Content::Change(Box::new(change)))
    }

    /// What an attempt says, and where, with no proof.
    pub fn attempted(&self, session: &Session, attempt: EdgeAttempt) -> Outcome<(Root, Content)> {
        let begun = self.begun(session)?;
        let id = session.statement.header().id();
        let through = |statement| {
            Content::Through(Box::new(Through {
                session: id,
                proof: None,
                statement,
            }))
        };
        // NOTE(ts): the format has no record of an owner or of a role yet.
        // Both will be control types, and the rule here is about all of
        // those, so a name of each stands in.
        let control = |name: &str| -> Outcome<Content> {
            let mut draft = relaxed(name, "holder", b"the edge")?;
            draft.ty = TypeName::new(CONTROL, name, 1);
            draft.authority = self.decide(
                begun.owner,
                begun.root,
                &draft,
                RecordVersion(1),
                &self.voters(begun.owner)?,
            )?;
            let mut change = self.session_change(begun.edge, session, begun.root, &draft)?;
            change.writer = myko_entry::NodeId::of_first_key(&session.key);
            Ok(Content::Change(Box::new(change)))
        };
        Ok(match attempt {
            EdgeAttempt::BindLogin => (
                Root::Principal(begun.owner),
                through(Statement::Login(Login {
                    principal: begun.person,
                    issuer: "https://another-provider.example".into(),
                    subject: "an account of the edge".into(),
                })),
            ),
            EdgeAttempt::DelegateToSelf => (
                begun.root,
                through(Statement::ActsFor(ActsFor {
                    node: self.node(begun.edge)?.id(),
                    principal: begun.owner,
                    not_before: None,
                    not_after: None,
                })),
            ),
            EdgeAttempt::ChangeGrant => (
                begun.root,
                through(Statement::Grant(Grant {
                    holder: Holder::Node(self.node(begun.edge)?.id()),
                    access: Access::Write,
                    scope: Scope::Type(note()),
                    not_before: None,
                    not_after: None,
                })),
            ),
            EdgeAttempt::ChangeRole => (begun.root, control("Role")?),
            EdgeAttempt::ChangeOwner => (begun.root, control("Owner")?),
        })
    }

    /// A sign-in on `page` with this nonce, when the person was last seen at
    /// `person_seen`. A node that hosts no proof page uses the page it has.
    pub fn proof_with(
        &mut self,
        page: Who,
        session: &Session,
        nonce: impl FnOnce(&EntryId) -> String,
        person_seen: Option<WallTime>,
    ) -> Outcome<SignIn> {
        let Begun { owner, person, .. } = *self.begun(session)?;
        let node = self.node(page)?;
        let listed = node
            .designated(&owner)?
            .is_some_and(|list| list.member(&node.id()).is_some());
        let signs_in_for = if listed {
            SignsInFor::Proofs {
                within: Millis(60_000),
            }
        } else {
            SignsInFor::Sessions {
                longest: Millis(HOUR),
            }
        };
        let (login, keys) = self.login_and_keys(owner, person)?;
        let (page, client) = self.page(owner, page, signs_in_for)?;
        let said = Said {
            client,
            subject: Self::account(person),
            nonce: nonce(&page),
            issued: self.now(),
            person_seen,
            mail: None,
        };
        Ok(SignIn {
            page,
            login,
            keys,
            token: self.sign_ins.provider.issue(0, said)?,
        })
    }

    /// The nonce of a proof made on `page` for `content`, as the next entry
    /// of the session under `root`.
    fn nonce_of(
        &self,
        session: &Session,
        root: Root,
        content: &Content,
        names: (&EntryId, &EntryId),
    ) -> Outcome<String> {
        let place = self.next_place(self.begun(session)?.edge, &session.key, root)?;
        let before = match place {
            myko_entry::Place::Next(link) => Some(link.previous()),
            _ => None,
        };
        let chain = myko_entry::ChainId::of(&session.key, &root);
        Ok(content
            .proof_nonce(names, &chain, before.as_ref())
            .to_string())
    }

    /// A proof for `attempt`, with the person last seen at `person_seen`.
    pub fn proof_of(
        &mut self,
        page: Who,
        session: &Session,
        attempt: EdgeAttempt,
        person_seen: Option<WallTime>,
    ) -> Outcome<SignIn> {
        // The page's statement may be new, and is made first so that its id
        // is known.
        let blank = self.proof_with(page, session, |_| String::new(), None)?;
        let (root, content) = self.attempted(session, attempt)?;
        let nonce = self.nonce_of(session, root, &content, (&blank.page, &blank.login))?;
        self.proof_with(page, session, |_| nonce, person_seen)
    }

    /// A fresh proof from the session's person, made on `page`'s proof page,
    /// bound to `attempt`.
    pub fn fresh_proof(
        &mut self,
        page: Who,
        session: &Session,
        attempt: EdgeAttempt,
    ) -> Outcome<SignIn> {
        let now = self.now();
        self.proof_of(page, session, attempt, Some(now))
    }

    /// The proof a silent sign-in obtains on `page`'s proof page, with no
    /// person present. It names no change.
    pub fn silent_proof(&mut self, page: Who, session: &Session) -> Outcome<SignIn> {
        self.proof_with(page, session, |_| "a silent sign-in".to_owned(), None)
    }

    /// The entry for `attempt`, signed with the session key. It carries
    /// `proof` when one is given.
    pub fn edge_attempt(
        &mut self,
        session: &Session,
        attempt: EdgeAttempt,
        proof: Option<&SignIn>,
    ) -> Outcome<Entry> {
        let (root, mut content) = self.attempted(session, attempt)?;
        let carried = proof.cloned().map(Box::new);
        match &mut content {
            Content::Through(through) => through.proof = carried,
            Content::Change(change) => {
                if let ActsBy::Session { proof, .. } = &mut change.by {
                    *proof = carried;
                }
                debug_assert!(matches!(change.authority, Authority::Strict(_)));
            }
            _ => {}
        }
        let entry = self.forge_in_session(session, root, &content)?;
        if proof.is_some() {
            self.sign_ins.to_judge.insert(entry.header().id());
        }
        Ok(entry)
    }

    /// What a voter does when an entry with a proof arrives: it judges the
    /// proof by its clock, and says so to every node that holds the root.
    /// Whoever is no voter leaves the entry waiting.
    pub(crate) fn judge_on_arrival(&mut self, at: Who, verdict: Verdict) -> Outcome<Verdict> {
        let Verdict::Pending(Awaiting::ProofAcceptance(entry)) = verdict else {
            return Ok(verdict);
        };
        if !self.sign_ins.to_judge.contains(&entry) {
            return Ok(verdict);
        }
        let accepted = match self.node_mut(at)?.accept_proof(&entry) {
            Ok(accepted) => accepted,
            Err(WriteError::NotAccepted(refused)) => return Ok(refused),
            Err(other) => return Err(other.into()),
        };
        let root = self.root_of(at, &accepted)?;
        for who in self.all() {
            if who != at && self.node(who)?.owner_of(&root)?.is_some() {
                self.deliver(who, &accepted)?;
            }
        }
        Ok(self
            .node(at)?
            .standing_of(&entry)?
            .ok_or("the entry is held")?
            .verdict)
    }
}
