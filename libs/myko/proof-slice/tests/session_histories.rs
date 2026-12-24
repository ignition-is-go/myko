//! Random histories of people who act through sessions.
//!
//! Each history is a set of entries: accounts at two providers, pages,
//! providers' keys, sessions, writes and statements made in them with and
//! without a proof, grants, removals, receipts, and forks, as a stolen key
//! makes them. About one in four things a history says is wrong in one way.
//! Three nodes take the set in orders of their own, with restarts and a
//! clock that moves both ways. A fourth never sees some of the content, and
//! a fifth is offline until the end.
//!
//! Each node's answer is compared with [`mod@plain`], which shares no code
//! with the node and never checks a token's signature: it asks the provider
//! whether it issued the token. Then pages talk to the nodes, and every
//! message is also said again, to another node and on another connection.
//!
//! `MYKO_HISTORIES` sets how many histories run, `MYKO_HISTORY_THREADS` on
//! how many threads, and `MYKO_HISTORY_FROM` the number of the first.

#![allow(clippy::panic_in_result_fn)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko_entry::{
    Access, ActsBy, ActsFor, CONTROL, ChainId, Content, Delivery, Durable, Entry, EntryId, Grant,
    Group, Holder, IssuerKeys, Keypair, Link, ListVersion, Login, Millis, NodeId, Opens, Place,
    Placed, PrincipalId, Receipt, Removal, Removed, Right, Roles, Root, Scope, Session,
    SessionTerms, SignIn, SignInPage, Signer as _, Signs, SignsInFor, Statement, Through, TypeName,
    Unverified, WallTime,
};
use myko_journal::Record;
use myko_node::{Lapse, Refusal, Standing, Verdict, standing};
use myko_proof_slice::{
    EVERY_ROLE, Mesh, Outcome, Who, World, head_of, note,
    plain::{Plain, plain_with, session_holds},
    provider::{Provider, Said},
    relaxed,
};
use myko_sign_in::talk::{Connection, Page, Said as Says, Unheard, Welcome};

const DEFAULT_HISTORIES: u64 = 120;

/// The signers, by place: two voters, a node that signs receipts, two edges,
/// the person's own node, and then the keys of four sessions.
const SIGNERS: usize = 6;
const SESSIONS: usize = 4;
const EDGES: [usize; 2] = [3, 4];
const DEVICE: usize = 5;

/// Whole seconds, since a token states no less. The dates of tokens and
/// receipts, the ends of sessions and keys, and the clock interleave.
const TIMES: [u64; 5] = [20_000, 60_000, 110_000, 150_000, 250_000];
const ENDS: [u64; 4] = [40_000, 100_000, 200_000, 400_000];
const CLOCKS: [u64; 7] = [0, 30_000, 70_000, 130_000, 180_000, 230_000, 1_000_000];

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

    fn pick<T: Clone>(&mut self, from: &[T]) -> Outcome<T> {
        Ok(from
            .get(self.below(from.len()))
            .ok_or("nothing to pick from")?
            .clone())
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for last in (1..items.len()).rev() {
            items.swap(last, self.below(last.saturating_add(1)));
        }
    }
}

#[derive(Clone)]
struct Made {
    name: String,
    entry: Entry,
    key: myko_entry::PublicKey,
}

struct History {
    w: World,
    keys: Vec<Keypair>,
    cast: Vec<Who>,
    receivers: Vec<Who>,
    person: PrincipalId,
    /// The owner's own root, two things of the owner, and one of the person.
    roots: Vec<Root>,
    providers: Vec<Provider>,
    lines: BTreeMap<(usize, usize), Vec<Vec<Entry>>>,
    made: Vec<Made>,
    logins: Vec<(EntryId, Login)>,
    pages: Vec<(EntryId, SignInPage)>,
    issuer_keys: Vec<(EntryId, IssuerKeys)>,
    /// The place of the session's key among the signers, and its terms.
    sessions: Vec<(EntryId, usize, SessionTerms, EntryId)>,
    grants: Vec<(EntryId, usize)>,
    /// Every statement, with the root it is under.
    stated: Vec<(EntryId, usize)>,
}

impl History {
    fn new() -> Outcome<Self> {
        let (mut w, listed) = World::with([
            ("a", EVERY_ROLE),
            (
                "b",
                Roles {
                    hosts_proof_page: false,
                    ..EVERY_ROLE
                },
            ),
            (
                "c",
                Roles {
                    signs: Signs::Receipts,
                    hosts_proof_page: true,
                },
            ),
        ])?;
        let [founder, ..] = listed;
        let mut cast = listed.to_vec();
        for name in ["edge-1", "edge-2", "device"] {
            let who = w.mesh.start(name)?;
            w.join(who)?;
            cast.push(who);
        }
        let device = *cast.get(DEVICE).ok_or("the device")?;
        let (person, person_founding) = w.mesh.found_principal(device, &[(device, EVERY_ROLE)])?;
        let (second, second_founding) = w.mesh.found_thing(founder, w.owner, &note())?;
        let (theirs, their_founding) = w.mesh.found_thing(device, person, &note())?;
        let mut receivers = Vec::new();
        for name in ["one", "two", "three", "headers", "late"] {
            let who = w.mesh.start(name)?;
            w.join(who)?;
            receivers.push(who);
        }
        let mut keys = Vec::new();
        for who in &cast {
            keys.push(w.mesh.key(*who)?);
        }
        for number in 0..SESSIONS {
            let seed = blake3::hash(format!("browser {number}").as_bytes());
            keys.push(Keypair::from_seed(seed.as_bytes()));
        }
        w.mesh.unaudited = true;
        let made = [
            (&person_founding, DEVICE),
            (&their_founding, DEVICE),
            (&second_founding, 0),
        ]
        .into_iter()
        .map(|(entry, by)| {
            Ok(Made {
                name: "a founding".to_owned(),
                entry: entry.clone(),
                key: keys.get(by).ok_or("a key")?.public(),
            })
        })
        .collect::<Outcome<_>>()?;
        let [owner_founding, project_founding] = w.foundings.clone();
        let lines = BTreeMap::from([
            ((0, 0), vec![vec![owner_founding]]),
            ((0, 1), vec![vec![project_founding]]),
            ((0, 2), vec![vec![second_founding]]),
            ((DEVICE, 3), vec![vec![their_founding]]),
        ]);
        Ok(Self {
            roots: vec![
                Root::Principal(w.owner),
                w.project,
                Root::Thing(second),
                Root::Thing(theirs),
            ],
            w,
            keys,
            cast,
            receivers,
            person,
            providers: vec![
                Provider::new("https://one.example"),
                Provider::new("https://two.example"),
            ],
            lines,
            made,
            logins: Vec::new(),
            pages: Vec::new(),
            issuer_keys: Vec::new(),
            sessions: Vec::new(),
            grants: Vec::new(),
            stated: Vec::new(),
        })
    }

    fn key(&self, by: usize) -> Outcome<&Keypair> {
        Ok(self.keys.get(by).ok_or("no such key")?)
    }

    fn node(&self, by: usize) -> Outcome<NodeId> {
        Ok(NodeId::of_first_key(&self.key(by)?.public()))
    }

    fn root(&self, at: usize) -> Outcome<Root> {
        Ok(*self.roots.get(at).ok_or("no such root")?)
    }

    /// Signs what `content` gives for a place at the end of one branch.
    fn sign(
        &mut self,
        dice: &mut Dice,
        (by, at): (usize, usize),
        name: &str,
        content: impl FnOnce(&mut Self, &mut Dice, &ChainId, Option<&EntryId>) -> Outcome<Content>,
    ) -> Outcome<EntryId> {
        let root = self.root(at)?;
        let key = self.key(by)?.public();
        let branches = self
            .lines
            .entry((by, at))
            .or_insert_with(|| vec![Vec::new()]);
        let chosen = dice.below(branches.len());
        let last = branches
            .get(chosen)
            .and_then(|branch| branch.last())
            .map(head_of)
            .transpose()?;
        let place = match &last {
            None => Place::First {
                key,
                opens: Opens::Under(root),
            },
            Some(last) => Place::Next(Link::after(last).ok_or("the chain is full")?),
        };
        let before = last.map(|last| last.entry);
        let content = content(self, dice, &ChainId::of(&key, &root), before.as_ref())?;
        let run = *self.cast.first().ok_or("a node")?;
        let entry = self
            .w
            .mesh
            .forge_with_key(self.key(by)?, run, place, &content)?;
        let id = entry.header().id();
        self.lines
            .get_mut(&(by, at))
            .and_then(|branches| branches.get_mut(chosen))
            .ok_or("a branch")?
            .push(entry.clone());
        self.made.push(Made {
            name: format!("{name}, by {by} under {at}"),
            entry,
            key,
        });
        Ok(id)
    }

    /// A stolen key and its owner write after the same entry.
    fn fork(&mut self, dice: &mut Dice) {
        let forkable: Vec<_> = self
            .lines
            .iter()
            .filter(|(_, branches)| {
                branches.len() < 2 && branches.first().is_some_and(|first| first.len() > 1)
            })
            .map(|(line, _)| *line)
            .collect();
        if let Ok(line) = dice.pick(&forkable)
            && let Some(branches) = self.lines.get_mut(&line)
            && let Some(first) = branches.first()
        {
            let cut = dice.below(first.len().saturating_sub(1)).saturating_add(1);
            branches.push(first.iter().take(cut).cloned().collect());
        }
    }

    fn state(
        &mut self,
        dice: &mut Dice,
        (by, at): (usize, usize),
        name: &str,
        statement: Statement,
    ) -> Outcome<EntryId> {
        let kept = statement.clone();
        let id = self.sign(dice, (by, at), name, |_, _, _, _| {
            Ok(Content::Statement(Box::new(statement)))
        })?;
        self.note_statement(id, at, kept);
        Ok(id)
    }

    fn note_statement(&mut self, id: EntryId, at: usize, statement: Statement) {
        self.stated.push((id, at));
        match statement {
            Statement::Login(login) => self.logins.push((id, login)),
            Statement::SignInPage(page) => self.pages.push((id, page)),
            Statement::IssuerKeys(keys) => self.issuer_keys.push((id, keys)),
            Statement::Grant(_) => self.grants.push((id, at)),
            _ => {}
        }
    }

    /// Mostly a voter, now and then somebody whose word is not the owner's.
    fn stater(dice: &mut Dice) -> usize {
        if dice.chance(90) {
            dice.below(2)
        } else {
            dice.below(SIGNERS)
        }
    }

    fn home(dice: &mut Dice) -> usize {
        if dice.chance(96) { 0 } else { dice.below(4) }
    }

    fn a_login(&self, dice: &mut Dice) -> Outcome<Statement> {
        let provider = dice.below(2);
        let principal = if dice.chance(60) {
            self.person
        } else {
            self.w.owner
        };
        // Now and then a provider hands an account to somebody else.
        let subject = if dice.chance(90) {
            format!("{principal}")
        } else {
            format!("{}", self.person)
        };
        Ok(Statement::Login(Login {
            principal,
            issuer: self.issuer(provider)?,
            subject: subject.into(),
        }))
    }

    fn issuer(&self, provider: usize) -> Outcome<Arc<str>> {
        Ok(Arc::clone(
            &self.providers.get(provider).ok_or("a provider")?.issuer,
        ))
    }

    fn a_page(&self, dice: &mut Dice) -> Outcome<Statement> {
        let proofs = dice.chance(50);
        let node = match (proofs, dice.chance(85)) {
            (true, true) => dice.below(3),
            (false, true) => dice.pick(&EDGES)?,
            _ => dice.below(SIGNERS),
        };
        let issuer = self.issuer(dice.below(2))?;
        Ok(Statement::SignInPage(SignInPage {
            node: self.node(node)?,
            client: format!("{node} {proofs} {}", dice.below(2)).into(),
            issuer,
            signs_in_for: if proofs {
                SignsInFor::Proofs {
                    within: Millis(5000),
                }
            } else {
                SignsInFor::Sessions {
                    longest: Millis(150_000),
                }
            },
        }))
    }

    fn some_keys(&self, dice: &mut Dice) -> Outcome<Statement> {
        let keys = if dice.chance(50) {
            vec![Provider::key(0)?, Provider::key(1)?]
        } else {
            vec![Provider::key(dice.below(2))?]
        };
        let end = dice.pick(&ENDS)?;
        Ok(Statement::IssuerKeys(
            IssuerKeys::new(self.issuer(dice.below(2))?, keys, WallTime(end)).ok_or("keys")?,
        ))
    }

    /// A sign-in on a page of this kind for what `nonce` gives, mostly
    /// right.
    fn sign_in(
        &mut self,
        dice: &mut Dice,
        proofs: bool,
        person: Option<PrincipalId>,
        nonce: impl FnOnce(&EntryId) -> String,
    ) -> Outcome<(SignIn, WallTime)> {
        let of_kind: Vec<_> = self
            .pages
            .iter()
            .filter(|(_, page)| matches!(page.signs_in_for, SignsInFor::Proofs { .. }) == proofs)
            .cloned()
            .collect();
        let (page_id, page) = if dice.chance(95) {
            dice.pick(&of_kind)
        } else {
            dice.pick(&self.pages)
        }?;
        let fitting = |login: &Login| {
            login.issuer == page.issuer && person.is_none_or(|person| person == login.principal)
        };
        let logins: Vec<_> = self
            .logins
            .iter()
            .filter(|(_, login)| fitting(login))
            .cloned()
            .collect();
        let (login_id, login) = if dice.chance(93) {
            dice.pick(&logins)
        } else {
            dice.pick(&self.logins)
        }?;
        let keys: Vec<_> = self
            .issuer_keys
            .iter()
            .filter(|(_, keys)| keys.issuer == page.issuer)
            .cloned()
            .collect();
        let (keys_id, _) = if dice.chance(95) {
            dice.pick(&keys)
        } else {
            dice.pick(&self.issuer_keys)
        }?;
        let issued = WallTime(if dice.chance(70) {
            dice.pick(&[20_000, 60_000])?
        } else {
            dice.pick(&TIMES)?
        });
        let mut said = Said {
            client: Arc::clone(&page.client),
            subject: Arc::clone(&login.subject),
            nonce: nonce(&page_id),
            issued,
            person_seen: Some(WallTime(issued.0.saturating_sub(3000))),
        };
        match dice.below(40) {
            0 => said.client = "another page".into(),
            1 => said.subject = "nobody".into(),
            2 => "something else".clone_into(&mut said.nonce),
            3 | 4 => said.person_seen = None,
            5 | 6 => said.person_seen = Some(WallTime(issued.0.saturating_sub(9000))),
            7 => said.person_seen = Some(WallTime(issued.0.saturating_add(1000))),
            _ => {}
        }
        let provider = usize::from(*page.issuer != *self.issuer(0)?);
        let provider = if dice.chance(97) { provider } else { 0 };
        let token = self
            .providers
            .get_mut(provider)
            .ok_or("a provider")?
            .issue(dice.below(2), said)?;
        Ok((
            SignIn {
                page: page_id,
                login: login_id,
                keys: keys_id,
                token,
            },
            issued,
        ))
    }

    fn begin(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let which = SIGNERS.saturating_add(dice.below(SESSIONS));
        let key = self.key(which)?.public();
        let mut rights = Vec::new();
        for at in 1..4 {
            if dice.chance(if at == 3 { 25 } else { 70 }) {
                rights.push(Right {
                    root: self.root(at)?,
                    ty: if dice.chance(80) { note() } else { task() },
                });
            }
        }
        let end = WallTime(if dice.chance(75) {
            200_000
        } else {
            dice.pick(&ENDS)?
        });
        let mut terms = None;
        let (sign_in, _) = self.sign_in(dice, false, None, |page| {
            let made = SessionTerms::new(*page, key, rights.clone(), end);
            let nonce = made.nonce().to_string();
            terms = Some(made);
            nonce
        })?;
        let terms = if dice.chance(5) {
            // An edge that gives itself more than the person signed in for.
            SessionTerms::new(sign_in.page, key, rights, WallTime(end.0.saturating_add(1)))
        } else {
            terms.ok_or("the terms")?
        };
        let page = self
            .pages
            .iter()
            .find(|(id, _)| *id == sign_in.page)
            .ok_or("the page")?;
        let host = (0..SIGNERS)
            .find(|by| self.node(*by).is_ok_and(|node| node == page.1.node))
            .ok_or("the host")?;
        let by = if dice.chance(95) {
            host
        } else {
            dice.below(SIGNERS)
        };
        let at = Self::home(dice);
        let session = Session {
            terms: terms.clone(),
            login: sign_in.login,
            keys: sign_in.keys,
            token: sign_in.token,
        };
        let name = format!("{step}: session of {which} until {}", terms.not_after.0);
        let id = self.state(dice, (by, at), &name, Statement::Session(session))?;
        self.sessions.push((id, which, terms, sign_in.login));
        Ok(())
    }

    fn person_of(&self, login: &EntryId) -> PrincipalId {
        self.logins
            .iter()
            .find(|(id, _)| id == login)
            .map_or(self.person, |(_, login)| login.principal)
    }

    fn write(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let Ok((session, which, _, login)) = dice.pick(&self.sessions) else {
            return Ok(());
        };
        let person = self.person_of(&login);
        let at = if dice.chance(90) { 1 } else { dice.below(4) };
        let control = dice.chance(15);
        let mut change = self.w.mesh.change(
            *self.cast.first().ok_or("a node")?,
            if dice.chance(96) {
                person
            } else {
                self.w.owner
            },
            relaxed("x", "title", &step.to_be_bytes())?,
        )?;
        if control {
            change.ty = TypeName::new(CONTROL, "Later", 1);
        } else if dice.chance(12) {
            change.ty = task();
        }
        let by = if dice.chance(94) {
            which
        } else {
            dice.below(self.keys.len())
        };
        change.writer = self.node(if dice.chance(97) { by } else { which })?;
        change.group = Group([0; 16]);
        let here: Vec<EntryId> = self
            .grants
            .iter()
            .filter(|(_, under)| *under == at)
            .map(|(id, _)| *id)
            .collect();
        let owns = person == self.w.owner;
        let grant = match dice.pick(&here) {
            Ok(grant) if !owns || dice.chance(10) => Some(grant),
            _ => None,
        };
        let proved = control && dice.chance(85) || dice.chance(3);
        change.by = ActsBy::Session {
            session,
            grant: grant.filter(|_| dice.chance(95)),
            proof: None,
        };
        self.sign(
            dice,
            (by, at),
            &format!("{step}: write in {session}, control {control}"),
            |history, dice, chain, before| {
                let bare = Content::Change(Box::new(change.clone()));
                if proved {
                    let proof = history.prove(dice, person, &bare, chain, before)?;
                    if let ActsBy::Session { proof: carried, .. } = &mut change.by {
                        *carried = Some(Box::new(proof));
                    }
                }
                Ok(Content::Change(Box::new(change)))
            },
        )?;
        Ok(())
    }

    fn prove(
        &mut self,
        dice: &mut Dice,
        person: PrincipalId,
        bare: &Content,
        chain: &ChainId,
        before: Option<&EntryId>,
    ) -> Outcome<SignIn> {
        let before = before.filter(|_| dice.chance(95));
        let (proof, _) = self.sign_in(dice, true, Some(person), |page| {
            bare.proof_nonce(page, chain, before).to_string()
        })?;
        Ok(proof)
    }

    /// A statement a person makes in a session, mostly with a proof.
    fn state_through(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let Ok((session, which, _, login)) = dice.pick(&self.sessions) else {
            return Ok(());
        };
        let person = self.person_of(&login);
        let (statement, at) = match dice.below(7) {
            0 => (self.a_login(dice)?, Self::home(dice)),
            1 => (self.a_page(dice)?, Self::home(dice)),
            2 | 3 => (self.a_grant(), dice.below(4)),
            4 => (
                Statement::ActsFor(ActsFor {
                    node: self.node(3)?,
                    principal: self.w.owner,
                    not_before: None,
                    not_after: None,
                }),
                dice.below(4),
            ),
            _ => match self.a_removal(dice)? {
                Some(removal) => removal,
                None => return Ok(()),
            },
        };
        let proved = dice.chance(92);
        let kept = statement.clone();
        let id = self.sign(
            dice,
            (which, at),
            &format!("{step}: through {session}, {}", kind(&statement)),
            |history, dice, chain, before| {
                let mut through = Through {
                    session,
                    proof: None,
                    statement,
                };
                if proved {
                    let bare = Content::Through(Box::new(through.clone()));
                    let proof = history.prove(dice, person, &bare, chain, before)?;
                    through.proof = Some(Box::new(proof));
                }
                Ok(Content::Through(Box::new(through)))
            },
        )?;
        self.note_statement(id, at, kept);
        Ok(())
    }

    const fn a_grant(&self) -> Statement {
        Statement::Grant(Grant {
            holder: Holder::Principal(self.person),
            access: Access::Write,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        })
    }

    /// A removal of any statement, with the root that statement is under.
    fn a_removal(&self, dice: &mut Dice) -> Outcome<Option<(Statement, usize)>> {
        let sessions: Vec<_> = self
            .stated
            .iter()
            .filter(|(id, _)| self.sessions.iter().any(|(session, ..)| session == id))
            .copied()
            .collect();
        let from = if dice.chance(50) {
            &sessions
        } else {
            &self.stated
        };
        let Ok((id, at)) = dice.pick(from) else {
            return Ok(None);
        };
        let mut last = BTreeMap::new();
        for (line, branches) in &self.lines {
            if (line.0 >= SIGNERS || dice.chance(15)) && dice.chance(65) {
                let branch = branches.get(dice.below(branches.len())).ok_or("a branch")?;
                if let Ok(entry) = dice.pick(branch) {
                    last.insert(*line, head_of(&entry)?);
                }
            }
        }
        Ok(
            Removal::new(Removed::Statement(id), last.into_values().collect())
                .map(|removal| (Statement::Removal(removal), at)),
        )
    }

    fn remove(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let Some((removal, at)) = self.a_removal(dice)? else {
            return Ok(());
        };
        let by = match dice.below(10) {
            0..=3 => dice.below(2),
            4 | 5 => dice.pick(&EDGES)?,
            6 => DEVICE,
            7 | 8 => SIGNERS.saturating_add(dice.below(SESSIONS)),
            _ => 2,
        };
        self.state(dice, (by, at), &format!("{step}: removal"), removal)?;
        Ok(())
    }

    fn receipt(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let at = dice.below(3);
        let by = dice.below(3);
        let mut heads = Vec::new();
        for ((_, under), branches) in &self.lines {
            if *under == at && dice.chance(85) {
                let branch = branches.get(dice.below(branches.len())).ok_or("a branch")?;
                let entry = if dice.chance(70) {
                    branch.last().cloned()
                } else {
                    dice.pick(branch).ok()
                };
                heads.extend(entry.as_ref().map(head_of).transpose()?);
            }
        }
        let time = WallTime(dice.pick(&TIMES)?);
        let receipt = Receipt::new(
            self.w.owner,
            ListVersion::FIRST,
            self.node(by)?,
            heads,
            time,
        )
        .ok_or("a receipt")?;
        self.sign(
            dice,
            (by, at),
            &format!("{step}: receipt at {}", time.0),
            |_, _, _, _| Ok(Content::Receipt(receipt)),
        )?;
        Ok(())
    }

    fn grow(&mut self, dice: &mut Dice, size: usize) -> Outcome {
        for (provider, principal) in [
            (0, self.person),
            (1, self.person),
            (0, self.w.owner),
            (1, self.w.owner),
        ] {
            let login = Statement::Login(Login {
                principal,
                issuer: self.issuer(provider)?,
                subject: format!("{principal}").into(),
            });
            self.state(dice, (0, 0), "login", login)?;
        }
        for provider in 0..2 {
            let issuer = self.issuer(provider)?;
            let end = dice.pick(&[100_000, 400_000, 400_000])?;
            let keys = IssuerKeys::new(
                Arc::clone(&issuer),
                vec![Provider::key(0)?, Provider::key(1)?],
                WallTime(end),
            )
            .ok_or("keys")?;
            self.state(dice, (1, 0), "keys", Statement::IssuerKeys(keys))?;
            for (node, signs_in_for) in [
                (
                    3,
                    SignsInFor::Sessions {
                        longest: Millis(200_000),
                    },
                ),
                (
                    dice.pick(&[0, 0, 2, 2, 1])?,
                    SignsInFor::Proofs {
                        within: Millis(5000),
                    },
                ),
            ] {
                let page = Statement::SignInPage(SignInPage {
                    node: self.node(node)?,
                    issuer: Arc::clone(&issuer),
                    client: format!("the page of {node}").into(),
                    signs_in_for,
                });
                self.state(dice, (0, 0), &format!("page of {node}"), page)?;
            }
        }
        let grant = self.a_grant();
        self.state(dice, (0, 1), "grant", grant)?;
        for step in 0..size {
            match dice.below(100) {
                0..=4 => {
                    let login = self.a_login(dice)?;
                    let place = (Self::stater(dice), Self::home(dice));
                    self.state(dice, place, &format!("{step}: login"), login)?;
                }
                5..=8 => {
                    let page = self.a_page(dice)?;
                    let place = (Self::stater(dice), Self::home(dice));
                    self.state(dice, place, &format!("{step}: page"), page)?;
                }
                9..=12 => {
                    let keys = self.some_keys(dice)?;
                    let place = (Self::stater(dice), Self::home(dice));
                    self.state(dice, place, &format!("{step}: keys"), keys)?;
                }
                13..=16 => {
                    let grant = self.a_grant();
                    let place = (Self::stater(dice), dice.below(4));
                    self.state(dice, place, &format!("{step}: grant"), grant)?;
                }
                17..=34 => self.begin(dice, step)?,
                35..=64 => self.write(dice, step)?,
                65..=76 => self.state_through(dice, step)?,
                77..=84 => self.remove(dice, step)?,
                85..=94 => self.receipt(dice, step)?,
                _ => self.fork(dice),
            }
        }
        Ok(())
    }
}

fn task() -> TypeName {
    TypeName::new(&note().package, "Task", 1)
}

const fn kind(statement: &Statement) -> &'static str {
    match statement {
        Statement::Login(_) => "a login",
        Statement::SignInPage(_) => "a page",
        Statement::Grant(_) => "a grant",
        Statement::Removal(_) => "a removal",
        _ => "another statement",
    }
}

#[derive(Default)]
struct Tally {
    histories: u64,
    deliveries: u64,
    restarts: u64,
    audits: u64,
    said: u64,
    endings: BTreeMap<&'static str, u64>,
}

impl Tally {
    fn count(&mut self, ending: &'static str) {
        let seen = self.endings.entry(ending).or_default();
        *seen = seen.saturating_add(1);
    }

    fn add(&mut self, other: Self) {
        for (into, from) in [
            (&mut self.histories, other.histories),
            (&mut self.deliveries, other.deliveries),
            (&mut self.restarts, other.restarts),
            (&mut self.audits, other.audits),
            (&mut self.said, other.said),
        ] {
            *into = into.saturating_add(from);
        }
        for (ending, seen) in other.endings {
            let count = self.endings.entry(ending).or_default();
            *count = count.saturating_add(seen);
        }
    }
}

/// How an entry of a session ended.
const fn ending(standing: &Standing) -> &'static str {
    match &standing.verdict {
        Verdict::Accepted if standing.provisional => "accepted for now",
        Verdict::Accepted => "accepted",
        Verdict::Pending(_) => "waiting",
        Verdict::Held | Verdict::Forked(_) => "past a fork",
        Verdict::NotInForce(Lapse::Expired { .. }) => "after the end",
        Verdict::NotInForce(Lapse::Removed { .. }) => "after a removal",
        Verdict::NotInForce(_) => "under a statement set aside",
        Verdict::Refused(Refusal::NoFreshProof) => "without a proof",
        Verdict::Refused(Refusal::NotTheSessionKey) => "by another key",
        Verdict::Refused(Refusal::OutsideSessionRights) => "outside the rights",
        Verdict::Refused(Refusal::NotSignedIn(_)) => "with no sign-in",
        Verdict::Refused(Refusal::SessionTooLong) => "too long",
        Verdict::Refused(Refusal::OutsideGrant | Refusal::NamesNoGrant) => "with no grant",
        Verdict::Refused(Refusal::NotTheirStatement) => "not theirs to say",
        Verdict::Refused(Refusal::Misplaced) => "misplaced",
        Verdict::Refused(_) => "refused",
        _ => "other",
    }
}

fn disk(mesh: &Mesh, at: Who) -> Outcome<Vec<Durable>> {
    Ok(mesh
        .node(at)?
        .journal()
        .records()
        .map(|record: &Record| record.durable().clone())
        .collect())
}

/// Fails unless the node says what the plain function says of its disk.
fn against_plain(
    mesh: &mut Mesh,
    at: Who,
    providers: &[Provider],
    sessions: &[EntryId],
) -> Outcome<Vec<String>> {
    let mut failures = Vec::new();
    for found in mesh.audit(at)? {
        failures.push(format!("audit: {found:?}"));
    }
    let set = disk(mesh, at)?;
    for (id, plainly) in plain_with(&set, mesh.now(), providers) {
        let node = mesh.node(at)?.standing_of(&id);
        if node.as_ref().map(Plain::of) != Some(plainly) {
            failures.push(format!("{id}: plainly {plainly:?}, the node {node:?}"));
        }
    }
    for id in sessions {
        let plainly = session_holds(&set, mesh.now(), providers, *id);
        if mesh.node(at)?.session(id).is_some() != plainly {
            failures.push(format!("session {id}: plainly holds {plainly}"));
        }
    }
    Ok(failures)
}

fn deliver(
    history: &mut History,
    at: Who,
    headers: &BTreeSet<EntryId>,
    dice: &mut Dice,
    tally: &mut Tally,
) -> Outcome<Vec<String>> {
    let made = history.made.clone();
    let sessions: Vec<EntryId> = history.sessions.iter().map(|(id, ..)| *id).collect();
    let mesh = &mut history.w.mesh;
    let mut order: Vec<&Made> = made.iter().collect();
    if dice.chance(50) {
        dice.shuffle(&mut order);
    } else {
        for _ in 0..order.len() / 3 {
            let (one, other) = (dice.below(order.len()), dice.below(order.len()));
            order.swap(one, other);
        }
    }
    mesh.set_now(dice.pick(&CLOCKS)?);
    let mut failures = Vec::new();
    for pass in 0_u32.. {
        let before = disk(mesh, at)?;
        for made in &order {
            let hidden = headers.contains(&made.entry.header().id());
            if hidden || pass == 0 && dice.chance(8) {
                mesh.deliver_header(at, &made.entry)?;
            } else {
                mesh.deliver(at, &made.entry)?;
            }
            tally.deliveries = tally.deliveries.saturating_add(1);
            if pass == 0 && dice.chance(3) {
                mesh.restart(at)?;
                tally.restarts = tally.restarts.saturating_add(1);
            }
            if pass == 0 && dice.chance(8) {
                mesh.set_now(dice.pick(&CLOCKS)?);
            }
            if pass == 0 && dice.chance(5) {
                failures.extend(against_plain(mesh, at, &history.providers, &sessions)?);
                tally.audits = tally.audits.saturating_add(1);
            }
        }
        if pass > 0 && before == disk(mesh, at)? {
            return Ok(failures);
        }
        dice.shuffle(&mut order);
    }
    Ok(failures)
}

fn durable(made: &Made) -> Outcome<Durable> {
    match Unverified::from(Delivery::Full(made.entry.clone()))
        .verify(&made.key)
        .map_err(|unsound| format!("{}: {unsound:?}", made.name))?
        .placed()
    {
        Placed::Durable(durable) => Ok(durable),
        Placed::Transient(_) => Err("a history holds no transient entry".into()),
    }
}

/// Pages say things to two nodes on three connections. Every message is also
/// a copy that somebody says again, anywhere. The model of a connection is a
/// list of what it was asked to hear.
fn talk(history: &History, dice: &mut Dice, tally: &mut Tally) -> Outcome<Vec<String>> {
    let mesh = &history.w.mesh;
    let mut failures = Vec::new();
    let mut ends = Vec::new();
    for (number, at) in [(1_u8, 0_usize), (2, 0), (3, 1)] {
        let at = *history.receivers.get(at).ok_or("a node")?;
        let welcome = Welcome {
            node: mesh.node(at)?.id(),
            challenge: [number; 32],
        };
        let welcome = Welcome::decode(&welcome.encode())?;
        ends.push((at, Page::new(welcome.clone()), Connection::new(welcome), 0));
    }
    let mut copies: Vec<(usize, u64, EntryId, bool, Vec<u8>)> = Vec::new();
    let mut said = [0_u64; 3];
    for _ in 0..12 {
        let Ok((session, which, _, _)) = dice.pick(&history.sessions) else {
            return Ok(failures);
        };
        let to = dice.below(3);
        let signer = if dice.chance(85) {
            which
        } else {
            SIGNERS.saturating_add(dice.below(SESSIONS))
        };
        let (_, page, ..) = ends.get_mut(to).ok_or("a connection")?;
        let message = page.say(&Says::Ask {
            session,
            body: vec![1, 2, 3],
        });
        let bytes = message.signed(&history.key(signer)?.sign(message.signing_bytes()));
        let count = said.get_mut(to).ok_or("a connection")?;
        *count = count.saturating_add(1);
        copies.push((to, *count, session, signer == which, bytes));

        // One message, new or old, arrives somewhere.
        let (meant_for, number, session, by_its_key, bytes) = dice.pick(&copies)?;
        let arrives = if dice.chance(75) {
            meant_for
        } else {
            dice.below(3)
        };
        let (at, _, connection, last) = ends.get_mut(arrives).ok_or("a connection")?;
        let node = mesh.node(*at)?;
        let holds = session_holds(&disk(mesh, *at)?, mesh.now(), &history.providers, session);
        let expected = if arrives != meant_for {
            Err(Unheard::Elsewhere)
        } else if number <= *last {
            Err(Unheard::Repeated)
        } else if !holds {
            Err(Unheard::NoSession)
        } else if !by_its_key {
            Err(Unheard::Signature)
        } else {
            Ok(())
        };
        let heard = connection.hear(&bytes, |id| node.session(id).map(|(terms, _)| terms.key));
        if heard.as_ref().err() != expected.as_ref().err() {
            failures.push(format!("said: expected {expected:?}, heard {heard:?}"));
        }
        if expected.is_ok() {
            *last = number;
            tally.count("a request heard");
        } else {
            tally.count("a request not heard");
        }
        tally.said = tally.said.saturating_add(1);
    }
    Ok(failures)
}

fn run(seed: u64, size: usize, tally: &mut Tally) -> Outcome {
    let mut dice = Dice(seed);
    let mut history = History::new()?;
    history.grow(&mut dice, size)?;
    if dice.chance(25) {
        // One entry reaches nobody.
        let lost = dice.below(history.made.len());
        history.made.remove(lost);
    }
    let [one, two, three, partial, late] = *history.receivers.as_slice() else {
        return Err("five receivers".into());
    };
    let percent = dice.pick(&[15, 40, 100])?;
    let headers: BTreeSet<EntryId> = history
        .made
        .iter()
        .filter(|_| dice.chance(percent))
        .map(|made| made.entry.header().id())
        .collect();
    let none = BTreeSet::new();
    let mut failures = Vec::new();
    for (at, headers) in [
        (one, &none),
        (two, &none),
        (three, &none),
        (partial, &headers),
        (late, &none),
    ] {
        failures.extend(deliver(&mut history, at, headers, &mut dice, tally)?);
    }
    history.w.mesh.set_now(dice.pick(&CLOCKS)?);
    let sessions: Vec<EntryId> = history.sessions.iter().map(|(id, ..)| *id).collect();
    for at in &history.receivers {
        history.w.mesh.node_mut(*at)?.expire()?;
        let found = against_plain(&mut history.w.mesh, *at, &history.providers, &sessions)?;
        failures.extend(found);
    }
    // The whole set, which no node computed.
    let mut set = history
        .made
        .iter()
        .map(durable)
        .collect::<Outcome<Vec<_>>>()?;
    let ours: BTreeSet<EntryId> = set.iter().map(|one| one.header().id()).collect();
    set.extend(
        disk(&history.w.mesh, one)?
            .into_iter()
            .filter(|one| !ours.contains(&one.header().id())),
    );
    let now = history.w.mesh.now();
    let plainly = plain_with(&set, now, &history.providers);
    let function = standing(&set, now);
    for made in &history.made {
        let id = made.entry.header().id();
        for at in [one, two, three, late] {
            let said = history.w.mesh.node(at)?.standing_of(&id);
            let broken = plainly.get(&id) == Some(&Plain::Waiting) && said.is_none();
            if !broken
                && (said.as_ref().map(Plain::of) != plainly.get(&id).copied()
                    || said.as_ref() != function.get(&id))
            {
                failures.push(format!(
                    "{}: plainly {:?}, the function {:?}, a node {said:?}",
                    made.name,
                    plainly.get(&id),
                    function.get(&id)
                ));
            }
        }
        // A holder of headers knows less. What it is sure of is so.
        let sure = history.w.mesh.node(partial)?.standing_of(&id);
        if sure.is_some_and(|sure| sure.verdict == Verdict::Accepted && !sure.provisional) {
            tally.count("sure beside headers");
            if function.get(&id).map(|whole| &whole.verdict) != Some(&Verdict::Accepted) {
                failures.push(format!("{}: sure beside headers, and wrong", made.name));
            }
        }
        if let Some(standing) = function.get(&id)
            && made.name.contains(':')
        {
            tally.count(ending(standing));
        }
    }
    failures.extend(talk(&history, &mut dice, tally)?);
    tally.histories = tally.histories.saturating_add(1);
    if failures.is_empty() {
        return Ok(());
    }
    let listed: Vec<String> = history
        .made
        .iter()
        .map(|made| format!("  {} = {}", made.name, made.entry.header().id()))
        .collect();
    Err(format!("{}\n{}", listed.join("\n"), failures.join("\n")).into())
}

fn span_of_histories(from: u64, to: u64) -> (Tally, Vec<String>) {
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for number in from..to {
        let size = [6, 12, 20, 30]
            .get(usize::try_from(number % 4).unwrap_or(0))
            .copied()
            .unwrap_or(12);
        let seed = number.wrapping_mul(6271).wrapping_add(41);
        if let Err(failure) = run(seed, size, &mut tally) {
            failures.push(format!("history {number}, size {size}\n{failure}"));
        }
    }
    (tally, failures)
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn every_node_judges_sessions_as_the_plain_function_does() -> Outcome {
    let histories = setting("MYKO_HISTORIES", DEFAULT_HISTORIES);
    let threads = setting("MYKO_HISTORY_THREADS", 2).max(1);
    let first = setting("MYKO_HISTORY_FROM", 0);
    let share = histories.div_ceil(threads);
    let workers: Vec<_> = (0..threads)
        .map(|thread| {
            let from = thread.saturating_mul(share).min(histories);
            let to = from.saturating_add(share).min(histories);
            std::thread::spawn(move || {
                span_of_histories(first.saturating_add(from), first.saturating_add(to))
            })
        })
        .collect();
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for worker in workers {
        let (counted, failed) = worker.join().map_err(|_| "a worker stopped")?;
        tally.add(counted);
        failures.extend(failed);
    }
    println!(
        "histories {}, deliveries {}, restarts {}, audits {}, messages {}, disagreements {}",
        tally.histories,
        tally.deliveries,
        tally.restarts,
        tally.audits,
        tally.said,
        failures.len()
    );
    for (ending, seen) in &tally.endings {
        println!("  {ending}: {seen}");
    }
    if let Some(shortest) = failures.iter().min_by_key(|failure| failure.len()) {
        println!("{shortest}");
        return Err(format!("{} histories disagree", failures.len()).into());
    }
    if histories >= DEFAULT_HISTORIES {
        for reached in [
            "accepted",
            "accepted for now",
            "past a fork",
            "after the end",
            "after a removal",
            "without a proof",
            "by another key",
            "outside the rights",
            "with no sign-in",
            "too long",
            "with no grant",
            "not theirs to say",
            "misplaced",
            "sure beside headers",
            "a request heard",
            "a request not heard",
        ] {
            assert!(
                tally.endings.contains_key(reached),
                "nothing ended as {reached}"
            );
        }
    }
    Ok(())
}
