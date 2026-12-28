//! Random histories of people who act through sessions.
//!
//! Each history is a set of entries: accounts at two providers, pages,
//! providers' keys, sessions, writes and statements made in them with and
//! without a proof, grants, removals, receipts, and forks, as a stolen key
//! makes them. About one in four things a history says is wrong in one way.
//! Three nodes take the set in orders of their own, with restarts and a
//! clock that moves both ways. A fourth never sees some of the content, and
//! a fifth is offline until the end. In some histories a sixth keeps its
//! journal in redb, on storage that fails now and then, and opens again
//! after each failure.
//!
//! Among what the histories hold: sessions stated twice, with the same or
//! another login and keys, acceptances of proofs by voters and by others,
//! before and after what they accept, accounts that pass on, logins in which
//! an owner names somebody else, and lendings said through them.
//!
//! Each node's answer is compared with [`mod@plain`], which shares no code
//! with the node and never checks a token's signature: it asks the provider
//! whether it issued the token. Each node is also asked to accept proofs,
//! as a voter that reads its clock would. Then pages talk to the nodes, and every
//! message is also said again, to another node and on another connection.
//!
//! `MYKO_HISTORIES` sets how many histories run, `MYKO_HISTORY_THREADS` on
//! how many threads, and `MYKO_HISTORY_FROM` the number of the first.

#![allow(clippy::panic_in_result_fn)]

mod walked;

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    io::Error,
    ops::Range,
    rc::Rc,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use myko_entry::{
    Access, ActsBy, ActsFor, CONTROL, ChainHead, ChainId, Content, Delivery, Durable, Edit, Entry,
    EntryId, FinishedInSession, FinishedParts, Grant, Group, Holder, IssuerKeys, Keypair, Lending,
    LendingAccepted, Link, ListVersion, Login, MigrationId, Millis, NodeId, Opened, Opens,
    Operation, Origin, Place, Placed, PrincipalId, ProofAccepted, Receipt, Removal, Removed, Right,
    Roles, Root, Scope, Seen, Sequence, Session, SessionTerms, SignIn, SignInPage, Signer, Signs,
    SignsInFor, Statement, Subject, Through, TypeName, Undoes, Unverified, WallTime,
};
use myko_journal::{Journal, JournalError, Record};
use myko_journal_redb::{Options, RedbJournal, StorageBackend};
use myko_node::{
    Awaiting, Build, Clock, Entropy, Env, Identity, Lapse, Node, Refusal, Standing, Verdict,
    WriteError, standing,
};
use myko_node_store::reversal::{
    Asked, Did, Doer, Done, Older, Parts, Refusal as NotUndone, UndoRefused, Undone, done_by, undo,
};
use myko_proof_slice::{
    EVERY_ROLE, Mesh, Outcome, Who, World,
    apart::apart,
    finality::{Grown, grow},
    head_of, note,
    plain::{
        Plain, accepted_on_withdrawn, kept_by_one_voter, next_receipt_with, plain_with,
        says_too_much, session_holds, voter_accepts,
    },
    plain_undo::{PlainUndo, State},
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
    /// The owner's own root, two things of the owner, a thing of the
    /// person's, and the person's own root.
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
    begun: Vec<Session>,
    /// Whether what is signed in for next is right in all things.
    careful: bool,
    /// The entries with a proof, and the roots they are under.
    proven: Vec<(EntryId, usize)>,
    /// Every statement, with the root it is under.
    stated: Vec<(EntryId, usize)>,
    /// The writes in sessions: the entry, its session, its root, its row and
    /// its transaction.
    wrote: Vec<Wrote>,
    /// Draws the times of grants. None in the histories that were found before
    /// grants had any, so that these stay what they were.
    times: Option<Dice>,
    /// Draws where a history names an entry of another root in place of one of
    /// its own. None in the histories from before they did.
    crossed: Option<Dice>,
}

/// Which histories a number gives. The later ones draw more, and those that
/// disagreed once stay what they were.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Drawn {
    First,
    Timed,
    Crossed,
}

#[derive(Clone)]
struct Wrote {
    entry: EntryId,
    session: EntryId,
    which: usize,
    at: usize,
    row: &'static str,
    transaction: Arc<str>,
}

/// Few rows and ids, so that transactions meet and are named alike.
const ROWS: [&str; 3] = ["x", "y", "z"];
const TRANSACTIONS: [&str; 3] = ["first", "second", "third"];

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
        let lone_founding = person_founding.clone();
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
            ((DEVICE, 4), vec![vec![lone_founding]]),
        ]);
        Ok(Self {
            roots: vec![
                Root::Principal(w.owner),
                w.project,
                Root::Thing(second),
                Root::Thing(theirs),
                Root::Principal(person),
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
            begun: Vec::new(),
            careful: false,
            proven: Vec::new(),
            stated: Vec::new(),
            wrote: Vec::new(),
            times: None,
            crossed: None,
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
            .filter(|((by, _), branches)| {
                let least = usize::from(*by < SIGNERS);
                branches.len() < 2 && branches.first().is_some_and(|first| first.len() > least)
            })
            .map(|(line, _)| *line)
            .collect();
        let browsers: Vec<_> = forkable
            .iter()
            .filter(|(by, _)| *by >= SIGNERS)
            .copied()
            .collect();
        let from = if dice.chance(50) && !browsers.is_empty() {
            &browsers
        } else {
            &forkable
        };
        if let Ok(line) = dice.pick(from)
            && let Some(branches) = self.lines.get_mut(&line)
            && let Some(first) = branches.first()
        {
            // A founding is one of a kind, and a browser's first entry is not.
            let least = usize::from(line.0 < SIGNERS);
            let cut = dice
                .below(first.len().saturating_sub(least))
                .saturating_add(least);
            branches.push(first.iter().take(cut).cloned().collect());
        }
    }

    /// Any entry under another root than the one at `at`.
    fn of_another_root(&self, dice: &mut Dice, at: usize) -> Outcome<ChainHead> {
        let others = self.lines.iter().filter(|((_, under), _)| *under != at);
        let others: Vec<&Entry> = others.flat_map(|(_, of)| of.iter().flatten()).collect();
        let other = dice.pick(&others)?;
        head_of(other)
    }

    /// Now and then one of `heads`, of chains under `at`, names an entry of
    /// another root as the one after it.
    fn cross_a_head(&mut self, heads: &mut [ChainHead], at: usize) -> Outcome {
        let Some(mut dice) = self.crossed.take_if(|crossed| crossed.chance(20)) else {
            return Ok(());
        };
        if !heads.is_empty() {
            let chosen = dice.below(heads.len());
            let other = self.of_another_root(&mut dice, at)?;
            if let Some(head) = heads.get_mut(chosen)
                && let Some(number) = head.number.next()
            {
                head.number = number;
                head.entry = other.entry;
            }
        }
        self.crossed = Some(dice);
        Ok(())
    }

    /// Now and then the statement says that it comes after an entry of another
    /// root. It never has a place in its chain, and the others go on without it.
    fn state_across(
        &mut self,
        (by, at): (usize, usize),
        name: &str,
        statement: &Statement,
    ) -> Outcome<Option<EntryId>> {
        let Some(mut dice) = self.crossed.take_if(|crossed| crossed.chance(4)) else {
            return Ok(None);
        };
        let other = self.of_another_root(&mut dice, at)?;
        self.crossed = Some(dice);
        let key = self.key(by)?.public();
        let chain = ChainId::of(&key, &self.root(at)?);
        let link = Link::after(&ChainHead { chain, ..other }).ok_or("the chain is full")?;
        let run = *self.cast.first().ok_or("a node")?;
        let content = Content::Statement(Box::new(statement.clone()));
        let mesh = &self.w.mesh;
        let entry = mesh.forge_with_key(self.key(by)?, run, Place::Next(link), &content)?;
        let id = entry.header().id();
        self.made.push(Made {
            name: format!("{name}, after an entry of another root, by {by} under {at}"),
            entry,
            key,
        });
        self.note_statement(id, at, statement.clone());
        Ok(Some(id))
    }

    fn state(
        &mut self,
        dice: &mut Dice,
        (by, at): (usize, usize),
        name: &str,
        statement: Statement,
    ) -> Outcome<EntryId> {
        if let Some(id) = self.state_across((by, at), name, &statement)? {
            return Ok(id);
        }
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

    fn under(&self, id: &EntryId) -> usize {
        self.stated
            .iter()
            .find(|(stated, _)| stated == id)
            .map_or(0, |(_, at)| *at)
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
        if dice.chance(96) { 0 } else { dice.below(5) }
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
        (home, proofs): (usize, bool),
        person: Option<PrincipalId>,
        nonce: impl FnOnce((&EntryId, &EntryId)) -> String,
    ) -> Outcome<(SignIn, WallTime)> {
        let of_kind: Vec<_> = self
            .pages
            .iter()
            .filter(|(id, page)| {
                self.under(id) == home
                    && matches!(page.signs_in_for, SignsInFor::Proofs { .. }) == proofs
            })
            .cloned()
            .collect();
        let careful = self.careful;
        let (page_id, page) = if careful {
            of_kind
                .first()
                .cloned()
                .map_or_else(|| dice.pick(&self.pages), Ok)
        } else if dice.chance(95) && !of_kind.is_empty() {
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
            .filter(|(id, login)| self.under(id) == home && fitting(login))
            .cloned()
            .collect();
        let (login_id, login) = if careful {
            logins
                .first()
                .cloned()
                .map_or_else(|| dice.pick(&self.logins), Ok)
        } else if dice.chance(93) && !logins.is_empty() {
            dice.pick(&logins)
        } else {
            dice.pick(&self.logins)
        }?;
        let keys: Vec<_> = self
            .issuer_keys
            .iter()
            .filter(|(id, keys)| self.under(id) == home && keys.issuer == page.issuer)
            .cloned()
            .collect();
        let (keys_id, _) = if careful {
            keys.first()
                .cloned()
                .map_or_else(|| dice.pick(&self.issuer_keys), Ok)
        } else if dice.chance(95) && !keys.is_empty() {
            dice.pick(&keys)
        } else {
            dice.pick(&self.issuer_keys)
        }?;
        let issued = WallTime(if careful || dice.chance(70) {
            dice.pick(&[20_000, 60_000])?
        } else {
            dice.pick(&TIMES)?
        });
        let mut said = Said {
            client: Arc::clone(&page.client),
            subject: Arc::clone(&login.subject),
            nonce: nonce((&page_id, &login_id)),
            issued,
            person_seen: Some(WallTime(issued.0.saturating_sub(3000))),
            mail: None,
        };
        match if careful { 40 } else { dice.below(40) } {
            0 => said.client = "another page".into(),
            1 => said.subject = "nobody".into(),
            2 => "something else".clone_into(&mut said.nonce),
            3 | 4 => said.person_seen = None,
            5 | 6 => said.person_seen = Some(WallTime(issued.0.saturating_sub(9000))),
            7 => said.person_seen = Some(WallTime(issued.0.saturating_add(1000))),
            8 => said.mail = Some("someone@mail.example".into()),
            _ => {}
        }
        let provider = usize::from(*page.issuer != *self.issuer(0)?);
        let provider = if careful || dice.chance(97) {
            provider
        } else {
            0
        };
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
        let home = if dice.chance(90) { 0 } else { 4 };
        let which = SIGNERS.saturating_add(dice.below(SESSIONS));
        let key = self.key(which)?.public();
        let mut rights = Vec::new();
        for at in 1..4 {
            if dice.chance(if (at == 3) == (home == 4) { 70 } else { 25 }) {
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
        let (sign_in, _) = self.sign_in(dice, (home, false), None, |(page, login)| {
            let made = SessionTerms::new((*page, *login), key, rights.clone(), end);
            let nonce = made.nonce().to_string();
            terms = Some(made);
            nonce
        })?;
        let terms = if dice.chance(5) {
            // An edge that gives itself more than the person signed in for.
            SessionTerms::new(
                (sign_in.page, sign_in.login),
                key,
                rights,
                WallTime(end.0.saturating_add(1)),
            )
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
        let at = if dice.chance(97) {
            home
        } else {
            dice.pick(&[0, 4])?
        };
        let session = Session {
            terms: terms.clone(),
            keys: sign_in.keys,
            token: sign_in.token,
        };
        let name = format!("{step}: session of {which} until {}", terms.not_after.0);
        self.begun.push(session.clone());
        let id = self.state(dice, (by, at), &name, Statement::Session(session))?;
        self.sessions.push((id, which, terms, sign_in.login));
        Ok(())
    }

    /// The same terms and token again, now and then with another login or
    /// with other keys, by whoever hosts the page and by others.
    fn restate(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let Ok(mut session) = dice.pick(&self.begun) else {
            return Ok(());
        };
        if dice.chance(30) {
            session.keys = dice.pick(&self.issuer_keys)?.0;
        }
        if dice.chance(10) {
            session.terms.login = dice.pick(&self.logins)?.0;
        }
        let of_page = self.pages.iter().find(|(id, _)| *id == session.terms.page);
        let host = (0..SIGNERS)
            .find(|by| {
                self.node(*by)
                    .is_ok_and(|node| of_page.is_some_and(|(_, page)| page.node == node))
            })
            .unwrap_or(3);
        let by = if dice.chance(90) {
            host
        } else {
            dice.below(SIGNERS)
        };
        let which = (SIGNERS..self.keys.len())
            .find(|at| {
                self.key(*at)
                    .is_ok_and(|key| key.public() == session.terms.key)
            })
            .ok_or("the browser")?;
        let at = self.under(&session.terms.page);
        let terms = session.terms.clone();
        let name = format!("{step}: session of {which} again");
        let id = self.state(dice, (by, at), &name, Statement::Session(session))?;
        self.sessions.push((id, which, terms.clone(), terms.login));
        Ok(())
    }

    /// A voter's word on a proof, or somebody else's, wherever it arrives.
    fn accept(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let Ok((entry, at)) = dice.pick(&self.proven) else {
            return Ok(());
        };
        self.accept_one(dice, step, (entry, at))
    }

    fn accept_one(
        &mut self,
        dice: &mut Dice,
        step: usize,
        (entry, at): (EntryId, usize),
    ) -> Outcome {
        let by = match dice.below(100) {
            0..=3 => dice.below(self.keys.len()),
            _ if at > 2 => DEVICE,
            _ => dice.below(2),
        };
        let at = if dice.chance(97) { at } else { dice.below(5) };
        let word = Statement::ProofAccepted(ProofAccepted { entry });
        self.state(dice, (by, at), &format!("{step}: acceptance"), word)?;
        Ok(())
    }

    /// The device lent to the owner, or taken by it.
    fn a_lending(&self) -> Outcome<Statement> {
        Ok(Statement::Lending(Lending {
            lender: self.person,
            node: self.node(DEVICE)?,
            borrower: self.w.owner,
            not_before: None,
            not_after: None,
        }))
    }

    /// Now and then a voter of the owner accepts an offer. From then on the
    /// root of the owner names the lender.
    fn take_up(&mut self, dice: &mut Dice, lending: EntryId, step: usize) -> Outcome {
        let Some(crossed) = self.crossed.as_mut() else {
            return Ok(());
        };
        if !crossed.chance(60) {
            return Ok(());
        }
        let by = crossed.below(2);
        let accepted = Statement::LendingAccepted(LendingAccepted { lending });
        self.state(
            dice,
            (by, 0),
            &format!("{step}: accepted lending"),
            accepted,
        )?;
        Ok(())
    }

    /// Two good sessions, one of the person and one of the owner.
    fn begin_well(&mut self, dice: &mut Dice) -> Outcome {
        self.careful = true;
        for (which, person) in [(SIGNERS, self.person), (SIGNERS + 1, self.w.owner)] {
            let key = self.key(which)?.public();
            let rights = [1, 2]
                .into_iter()
                .map(|at| {
                    Ok(Right {
                        root: self.root(at)?,
                        ty: note(),
                    })
                })
                .collect::<Outcome<Vec<_>>>()?;
            let mut terms = None;
            let (sign_in, _) = self.sign_in(dice, (0, false), Some(person), |(page, login)| {
                let made = SessionTerms::new((*page, *login), key, rights, WallTime(200_000));
                let nonce = made.nonce().to_string();
                terms = Some(made);
                nonce
            })?;
            let session = Session {
                terms: terms.ok_or("the terms")?,
                keys: sign_in.keys,
                token: sign_in.token,
            };
            let terms = session.terms.clone();
            self.begun.push(session.clone());
            let id = self.state(
                dice,
                (3, 0),
                "0: a good session",
                Statement::Session(session),
            )?;
            self.sessions.push((id, which, terms, sign_in.login));
        }
        self.careful = false;
        Ok(())
    }

    /// Any session, and mostly one of the good two.
    fn some_session(&self, dice: &mut Dice) -> Outcome<(EntryId, usize, SessionTerms, EntryId)> {
        if dice.chance(60) {
            let good: Vec<_> = self.sessions.iter().take(2).cloned().collect();
            dice.pick(&good)
        } else {
            dice.pick(&self.sessions)
        }
    }

    fn person_of(&self, login: &EntryId) -> PrincipalId {
        self.logins
            .iter()
            .find(|(id, _)| id == login)
            .map_or(self.person, |(_, login)| login.principal)
    }

    fn write(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let Ok((session, which, _, login)) = self.some_session(dice) else {
            return Ok(());
        };
        let person = self.person_of(&login);
        let home = self.under(&session);
        let at = if dice.chance(90) {
            if home == 4 { 3 } else { 1 }
        } else {
            dice.below(5)
        };
        let control = dice.chance(15);
        let mut change = self.w.mesh.change(
            *self.cast.first().ok_or("a node")?,
            if dice.chance(96) {
                person
            } else {
                self.w.owner
            },
            relaxed(dice.pick(&ROWS)?, "title", &step.to_be_bytes())?,
        )?;
        let (row, transaction) = self.name_transaction(dice, &mut change, (session, at))?;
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
        if dice.chance(20) {
            self.fill(dice, &mut change, at)?;
        }
        let here: Vec<EntryId> = self
            .grants
            .iter()
            .filter(|(_, under)| *under == at)
            .map(|(id, _)| *id)
            .collect();
        let owns = person == if at < 3 { self.w.owner } else { self.person };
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
        let id = self.sign(
            dice,
            (by, at),
            &format!("{step}: write in {session}, control {control}"),
            |history, dice, chain, before| {
                let bare = Content::Change(Box::new(change.clone()));
                if proved {
                    let proof = history.prove(dice, (home, person), &bare, chain, before)?;
                    if let ActsBy::Session { proof: carried, .. } = &mut change.by {
                        *carried = Some(Box::new(proof));
                    }
                }
                Ok(Content::Change(Box::new(change)))
            },
        )?;
        self.wrote.push(Wrote {
            entry: id,
            session,
            which,
            at,
            row,
            transaction,
        });
        if dice.chance(45) {
            self.finish(dice, step)?;
        }
        self.proved(dice, step, (id, at), proved)?;
        self.copy_a_key((by, at), step)
    }

    /// What the holder of a session's key writes in the fields that it chooses
    /// freely, to hide a change from the person or to keep it from being
    /// undone.
    fn fill(&self, dice: &mut Dice, change: &mut myko_entry::Change, at: usize) -> Outcome {
        let mut origin = change.origin.clone().unwrap_or_else(|| Origin {
            transaction: "filled".into(),
            operation: None,
        });
        let others: Vec<EntryId> = self.wrote.iter().map(|one| one.entry).collect();
        match dice.below(8) {
            0 => {
                if let Edit::Fields(edits) = &change.edit {
                    let to = MigrationId::of(&self.root(at)?, &change.ty.package, change.ty.major);
                    change.group = to.group(edits);
                }
            }
            1 => change.time = WallTime(dice.pick(&[0, 1, u64::MAX])?),
            // The name that another change has when it names nothing.
            2 => {
                let other = dice.pick(&others).or_else(|_| change_like(at))?;
                origin.transaction = other.to_string().into();
                change.origin = Some(origin);
            }
            3 => {
                origin.transaction = "".into();
                change.origin = Some(origin);
            }
            4 => change.ty = TypeName::new("another-package", &note().name, 1),
            5 => change.ty.major = dice.pick(&[0, 2, u32::MAX])?,
            6 => {
                change.edit = change
                    .edit
                    .clone()
                    .map_seen(|_, _| Seen::new(others.clone()));
            }
            _ => {
                origin.operation = Some(Operation {
                    command: "myko:undo-history-boundary".into(),
                    user: None,
                    undoes: Some(Undoes::Transaction("first".into())),
                    client: Some("another client".into()),
                    lineage: Vec::new(),
                });
                change.origin = Some(origin);
            }
        }
        Ok(())
    }

    /// Most changes are in a transaction, and some take back what was written
    /// before: of the same row and person, or not.
    fn name_transaction(
        &self,
        dice: &mut Dice,
        change: &mut myko_entry::Change,
        (session, at): (EntryId, usize),
    ) -> Outcome<(&'static str, Arc<str>)> {
        let mut row = ROWS[0];
        let mut undoes = Vec::new();
        if dice.chance(35) {
            let near: Vec<_> = self.wrote.iter().filter(|one| one.at == at).collect();
            for _ in 0..=dice.below(2) {
                if let Ok(one) = dice.pick(&near) {
                    undoes.push(one.entry);
                    row = one.row;
                }
            }
            if dice.chance(85) && !undoes.is_empty() {
                change.subject = Subject::Entity(row.into());
            }
        }
        let row = ROWS
            .into_iter()
            .find(|row| change.subject == Subject::Entity((*row).into()))
            .ok_or("a row")?;
        let undoes = Undoes::entries(undoes);
        // Most transactions have more than one part.
        let mut before = self.wrote.iter().rev();
        let open = before.find(|one| (one.session, one.at) == (session, at));
        let transaction = match open {
            Some(one) if dice.chance(60) => Arc::clone(&one.transaction),
            _ => dice.pick(&TRANSACTIONS)?.into(),
        };
        if undoes.is_some() || dice.chance(85) {
            change.origin = Some(Origin {
                transaction: Arc::clone(&transaction),
                operation: Some(Operation {
                    command: "Edit".into(),
                    // Nobody keeps a session change that names a user.
                    user: dice.chance(3).then(|| "somebody".into()),
                    undoes,
                    client: None,
                    lineage: Vec::new(),
                }),
            });
        }
        Ok((row, transaction))
    }

    /// A session says that a transaction is at its end, rightly or not, or
    /// somebody else says it.
    fn finish(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let Ok(of) = dice.pick(&self.wrote) else {
            return Ok(());
        };
        let of = if dice.chance(70) {
            self.wrote.last().cloned().ok_or("a write")?
        } else {
            of
        };
        let mut parts: Vec<EntryId> = Vec::new();
        for one in &self.wrote {
            let is_part =
                one.session == of.session && one.at == of.at && one.transaction == of.transaction;
            if (is_part && dice.chance(95)) || dice.chance(3) {
                parts.push(one.entry);
            }
        }
        let Some(parts) = FinishedParts::new(Arc::clone(&of.transaction), parts) else {
            return Ok(());
        };
        let finished = FinishedInSession::new(of.session, vec![parts]).ok_or("one")?;
        let by = if dice.chance(94) {
            of.which
        } else {
            dice.below(self.keys.len())
        };
        self.sign(
            dice,
            (by, of.at),
            &format!("{step}: end of {} in {}", of.transaction, of.session),
            |_, _, _, _| Ok(Content::FinishedInSession(finished)),
        )?;
        Ok(())
    }

    /// Most proofs find a voter at once. The rest wait, some of them for
    /// good.
    fn proved(
        &mut self,
        dice: &mut Dice,
        step: usize,
        entry: (EntryId, usize),
        proved: bool,
    ) -> Outcome {
        if proved || dice.chance(20) {
            self.proven.push(entry);
            if dice.chance(75) {
                self.accept_one(dice, step, entry)?;
            }
        }
        Ok(())
    }

    fn prove(
        &mut self,
        dice: &mut Dice,
        (home, person): (usize, PrincipalId),
        bare: &Content,
        chain: &ChainId,
        before: Option<&EntryId>,
    ) -> Outcome<SignIn> {
        self.careful = dice.chance(60);
        let before = before.filter(|_| self.careful || dice.chance(95));
        let proof = self.sign_in(dice, (home, true), Some(person), |names| {
            bare.proof_nonce(names, chain, before).to_string()
        });
        self.careful = false;
        Ok(proof?.0)
    }

    /// A statement a person makes in a session, mostly with a proof.
    fn state_through(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let Ok((session, which, _, login)) = self.some_session(dice) else {
            return Ok(());
        };
        let person = self.person_of(&login);
        let home = self.under(&session);
        let (statement, at) = match dice.below(8) {
            0 => (self.a_login(dice)?, Self::home(dice)),
            1 => (self.a_page(dice)?, Self::home(dice)),
            2 | 3 => (self.a_grant()?, dice.below(4)),
            7 => (self.a_lending()?, home),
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
                    let proof = history.prove(dice, (home, person), &bare, chain, before)?;
                    through.proof = Some(Box::new(proof));
                }
                Ok(Content::Through(Box::new(through)))
            },
        )?;
        self.note_statement(id, at, kept);
        self.proved(dice, step, (id, at), proved)
    }

    /// A grant for the person. Some begin after a session has ended, or end
    /// before one does.
    fn a_grant(&mut self) -> Outcome<Statement> {
        let mut bounds = (None, None);
        if let Some(times) = &mut self.times {
            if times.chance(35) {
                bounds.0 = Some(WallTime(times.pick(&TIMES)?));
            }
            if times.chance(20) {
                bounds.1 = Some(WallTime(times.pick(&ENDS)?));
            }
        }
        Ok(Statement::Grant(Grant {
            holder: Holder::Principal(self.person),
            access: Access::Write,
            scope: Scope::Root,
            not_before: bounds.0,
            not_after: bounds
                .1
                .filter(|end| bounds.0.is_none_or(|start| start <= *end)),
        }))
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

    /// Now and then a removal lies under another root than what it removes, or
    /// names an entry of another root as the last that it leaves.
    fn cross(&mut self, removal: Statement, at: usize) -> Outcome<(Statement, usize)> {
        let Statement::Removal(removal) = removal else {
            return Err("a removal".into());
        };
        let roots = self.roots.len();
        let crossed = self.crossed.as_mut();
        let to = crossed.and_then(|dice| dice.chance(20).then(|| dice.below(roots)));
        let at = to.unwrap_or(at);
        let mut last = removal.last().to_vec();
        self.cross_a_head(&mut last, at)?;
        let crossed = Removal::new(removal.removes, last).ok_or("a removal")?;
        Ok((Statement::Removal(crossed), at))
    }

    fn remove(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let Some((removal, at)) = self.a_removal(dice)? else {
            return Ok(());
        };
        let (removal, at) = self.cross(removal, at)?;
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

    /// A voter confirms the newest entry of a browser, and then somebody with
    /// a copy of its key signs another entry in the same place. Now and then a
    /// second voter confirms that one. Random receipts all but never do this.
    fn copy_a_key(&mut self, line: (usize, usize), step: usize) -> Outcome {
        let Some(mut dice) = self.times.take_if(|times| times.chance(30)) else {
            return Ok(());
        };
        let done = self.sign_beside(&mut dice, line, step);
        self.times = Some(dice);
        done
    }

    fn sign_beside(&mut self, dice: &mut Dice, (by, at): (usize, usize), step: usize) -> Outcome {
        let Some([branch]) = self.lines.get(&(by, at)).map(Vec::as_slice) else {
            return Ok(());
        };
        let Some((first, before)) = branch.split_last() else {
            return Ok(());
        };
        let (first, before) = (first.clone(), before.to_vec());
        // What was filled in badly does not open.
        let Ok(Opened::Content(Content::Change(mut change))) = first.open() else {
            return Ok(());
        };
        change.edit = relaxed("a", "title", b"beside")?.edit;
        let root = self.root(at)?;
        let key = self.key(by)?.public();
        let place = match before.last().map(head_of).transpose()? {
            None => Place::First {
                key,
                opens: Opens::Under(root),
            },
            Some(last) => Place::Next(Link::after(&last).ok_or("the chain is full")?),
        };
        let run = *self.cast.first().ok_or("a node")?;
        let content = Content::Change(change);
        let forge = &self.w.mesh;
        let twin = forge.forge_with_key(self.key(by)?, run, place, &content)?;
        self.confirm(dice, at, &first, step)?;
        let mut other = before;
        other.push(twin.clone());
        self.lines.entry((by, at)).or_default().push(other);
        self.made.push(Made {
            name: format!("{step}: a second entry, by {by} under {at}"),
            entry: twin.clone(),
            key,
        });
        if dice.chance(40) {
            self.confirm(dice, at, &twin, step)?;
        }
        Ok(())
    }

    /// A voter of the owner of the root `at` names `entry` and nothing else.
    fn confirm(&mut self, dice: &mut Dice, at: usize, entry: &Entry, step: usize) -> Outcome {
        let (by, owner) = if at < 3 {
            (dice.below(3), self.w.owner)
        } else {
            (DEVICE, self.person)
        };
        let time = WallTime(dice.pick(&TIMES)?);
        let heads = vec![head_of(entry)?];
        let receipt = Receipt::new(owner, ListVersion::FIRST, self.node(by)?, heads, time)
            .ok_or("a receipt")?;
        let name = format!("{step}: receipt for one entry at {}", time.0);
        self.sign(dice, (by, at), &name, |_, _, _, _| {
            Ok(Content::Receipt(receipt))
        })?;
        Ok(())
    }

    fn receipt(&mut self, dice: &mut Dice, step: usize) -> Outcome {
        let at = if dice.chance(85) {
            dice.below(3)
        } else {
            dice.pick(&[3, 4])?
        };
        let (by, owner) = if at < 3 {
            (dice.below(3), self.w.owner)
        } else {
            (DEVICE, self.person)
        };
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
        self.cross_a_head(&mut heads, at)?;
        // Some signers know every end, some know a few, and some name an entry
        // that ends nothing. An end lies under the owner's root, whatever root
        // the receipt is under.
        let share = dice.pick(&[0, 0, 50, 100, 100])?;
        let ends: Vec<EntryId> = self
            .made
            .iter()
            .filter(|made| {
                made.name.contains("removal") || made.name.contains("again") || dice.chance(2)
            })
            .map(|made| made.entry.header().id())
            .collect();
        let more: Vec<EntryId> = ends.iter().copied().filter(|_| dice.chance(10)).collect();
        let named: Vec<EntryId> = ends.into_iter().filter(|_| dice.chance(share)).collect();
        let time = WallTime(dice.pick(&TIMES)?);
        let receipt = Receipt::new(owner, ListVersion::FIRST, self.node(by)?, heads, time)
            .ok_or("a receipt")?
            .naming(named.clone())
            .ending(
                named
                    .into_iter()
                    .filter(|_| dice.chance(80))
                    .chain(more)
                    .collect(),
            );
        self.sign(
            dice,
            (by, at),
            &format!("{step}: receipt at {}", time.0),
            |_, _, _, _| Ok(Content::Receipt(receipt)),
        )?;
        Ok(())
    }

    /// The person's own root. Its one node serves both pages. It names the
    /// person, and the owner of the other roots as well.
    fn grow_the_persons_own(&mut self, dice: &mut Dice) -> Outcome {
        let issuer = self.issuer(0)?;
        let mut stated = vec![Statement::IssuerKeys(
            IssuerKeys::new(
                Arc::clone(&issuer),
                vec![Provider::key(0)?, Provider::key(1)?],
                WallTime(400_000),
            )
            .ok_or("keys")?,
        )];
        for principal in [self.person, self.w.owner] {
            stated.push(Statement::Login(Login {
                principal,
                issuer: Arc::clone(&issuer),
                subject: format!("{principal}").into(),
            }));
        }
        for signs_in_for in [
            SignsInFor::Sessions {
                longest: Millis(200_000),
            },
            SignsInFor::Proofs {
                within: Millis(5000),
            },
        ] {
            stated.push(Statement::SignInPage(SignInPage {
                node: self.node(DEVICE)?,
                issuer: Arc::clone(&issuer),
                client: format!("{signs_in_for:?}").into(),
                signs_in_for,
            }));
        }
        for statement in stated {
            self.state(dice, (DEVICE, 4), "the person's own", statement)?;
        }
        Ok(())
    }

    fn grow(&mut self, dice: &mut Dice, size: usize) -> Outcome {
        // What each history begins with is as it should be.
        let crossed = self.crossed.take();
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
        let grant = self.a_grant()?;
        self.state(dice, (0, 1), "grant", grant)?;
        self.grow_the_persons_own(dice)?;
        self.begin_well(dice)?;
        self.crossed = crossed;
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
                    let grant = self.a_grant()?;
                    let place = (Self::stater(dice), dice.below(4));
                    self.state(dice, place, &format!("{step}: grant"), grant)?;
                }
                17..=30 => self.begin(dice, step)?,
                31..=36 => self.restate(dice, step)?,
                37..=60 => self.write(dice, step)?,
                61..=73 => self.state_through(dice, step)?,
                74 => self.accept(dice, step)?,
                75 | 76 => {
                    let lending = self.a_lending()?;
                    let by = dice.pick(&[DEVICE, DEVICE, 0])?;
                    let id = self.state(dice, (by, 0), &format!("{step}: lending"), lending)?;
                    self.take_up(dice, id, step)?;
                }
                77..=84 => self.remove(dice, step)?,
                85..=94 => self.receipt(dice, step)?,
                _ => self.fork(dice),
            }
        }
        Ok(())
    }
}

/// An entry that no history holds.
fn change_like(number: usize) -> Outcome<EntryId> {
    let hash = blake3::hash(&number.to_be_bytes());
    Ok(EntryId::parse(&format!("entry-blake3:{hash}"))?)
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
    /// Histories on redb, and how many of its commits failed.
    on_disk: u64,
    failed: u64,
    endings: BTreeMap<&'static str, u64>,
    /// Why settled answers changed in a set that grew.
    changed: BTreeMap<&'static str, u64>,
    /// Receipts that a real voter signed at the end, and the entries they
    /// named as removals.
    receipts: u64,
    named: u64,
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
            (&mut self.on_disk, other.on_disk),
            (&mut self.failed, other.failed),
            (&mut self.receipts, other.receipts),
            (&mut self.named, other.named),
        ] {
            *into = into.saturating_add(from);
        }
        for (why, seen) in other.changed {
            let count = self.changed.entry(why).or_default();
            *count = count.saturating_add(seen);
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
        Verdict::Pending(Awaiting::ProofAcceptance(_)) => "waiting for a voter",
        Verdict::Pending(_) => "waiting",
        Verdict::Held | Verdict::Forked(_) => "past a fork",
        Verdict::NotInForce(Lapse::Expired { .. }) => "after the end",
        Verdict::NotInForce(Lapse::Removed { .. }) => "after a removal",
        Verdict::NotInForce(Lapse::KeyForked { .. }) => "after a fork of the key",
        Verdict::NotInForce(_) => "under a statement set aside",
        Verdict::Refused(Refusal::NoFreshProof) => "without a proof",
        Verdict::Refused(Refusal::NotTheSessionKey) => "by another key",
        Verdict::Refused(Refusal::OutsideSessionRights) => "outside the rights",
        Verdict::Refused(Refusal::NotSignedIn(_)) => "with no sign-in",
        Verdict::Refused(Refusal::SessionTooLong) => "too long",
        Verdict::Refused(Refusal::OutsideGrant | Refusal::NamesNoGrant) => "with no grant",
        Verdict::Refused(Refusal::NotTheirStatement) => "not theirs to say",
        Verdict::Refused(Refusal::Misplaced) => "misplaced",
        Verdict::Refused(Refusal::Malformed(_)) => "malformed",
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

/// Every change that the node shows and that a session's key signed in the name
/// of `person`, whatever else the change says of itself.
fn signed_for<J: Journal, S: Signer>(
    node: &Node<J, S>,
    set: &[Durable],
    root: Root,
    person: PrincipalId,
) -> Vec<EntryId> {
    let chains: BTreeSet<ChainId> = set
        .iter()
        .filter_map(|one| Some((one.header().chain(), one.header().opening()?.1)))
        .filter(|(_, under)| *under == root)
        .map(|(chain, _)| chain)
        .collect();
    let mut found: Vec<EntryId> = set
        .iter()
        .filter(|one| chains.contains(&one.header().chain()))
        .filter(|one| match one.delivery() {
            Delivery::Full(entry) => matches!(
                entry.open(),
                Ok(Opened::Content(Content::Change(change)))
                    if change.made_for == person && matches!(change.by, ActsBy::Session { .. })
            ),
            Delivery::Withheld(_) => false,
        })
        .map(|one| one.header().id())
        .filter(|id| {
            matches!(node.standing_of(id), Ok(Some(standing))
                if standing.verdict == Verdict::Accepted)
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// What a node says that people did and can undo, against the plain answer.
fn lists<J: Journal, S: Signer>(
    node: &Node<J, S>,
    set: &[Durable],
    (now, providers): (WallTime, &[Provider]),
    history: (&[Root], [PrincipalId; 2]),
    tally: &mut Tally,
) -> Outcome<Vec<String>> {
    let mut failures = Vec::new();
    let (roots, people) = history;
    for root in roots {
        let level = |package: &str| Some(node.majors(root, package).ok()??.0);
        let plain = PlainUndo::of(set, now, providers, *root, level);
        for person in people {
            let mut listed = BTreeMap::new();
            let mut changes = Vec::new();
            for done in done_by(node, *root, &person)? {
                changes.extend(done.changes);
                let Doer::Person {
                    person: by,
                    session,
                } = done.did.by
                else {
                    return Err("a user in a person's list".into());
                };
                if by != person {
                    failures.push(format!("{by} in the list of {person}"));
                }
                let state = match done.refused {
                    None => State::Open,
                    Some(NotUndone::Unfinished) => State::Unfinished,
                    Some(NotUndone::Undone) => State::Undone,
                    Some(NotUndone::Fixed) => State::Fixed,
                    Some(NotUndone::AboveLevel) => State::AboveLevel,
                    Some(NotUndone::Lacks(parts)) => State::Lacks(parts.into_iter().collect()),
                    Some(other) => return Err(format!("{other:?} for a person").into()),
                };
                tally.count(match (&state, done.is_undo) {
                    (State::Open, true) => "undo: an undo that can be undone",
                    (State::Open, false) => "undo: can be undone",
                    (State::Unfinished, _) => "undo: not at its end",
                    (State::Undone, _) => "undo: undone",
                    (State::Lacks(_), _) => "undo: lacks parts",
                    (State::Fixed, _) => "undo: what no undo takes back",
                    (State::AboveLevel, _) => "undo: of a major above the level",
                });
                let name = (session, done.did.transaction.to_string());
                if listed.insert(name, (done.is_undo, state)).is_some() {
                    failures.push("a transaction is listed twice".to_owned());
                }
            }
            changes.sort_unstable();
            let theirs = signed_for(node, set, *root, person);
            if changes != theirs {
                failures.push(format!(
                    "under {root}, the list of {person} shows {changes:?} of {theirs:?}"
                ));
            }
            let plainly = plain.done_by(person);
            if listed != plainly {
                failures.push(format!(
                    "under {root}, plainly {plainly:?}, listed {listed:?}"
                ));
            }
        }
    }
    Ok(failures)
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
        let node = mesh.node(at)?.standing_of(&id)?;
        if node.as_ref().map(Plain::of) != Some(plainly) {
            failures.push(format!("{id}: plainly {plainly:?}, the node {node:?}"));
        }
    }
    let listed: BTreeMap<_, _> = mesh
        .node(at)?
        .accepted_on_withdrawn()?
        .into_iter()
        .map(|(id, on)| (id, on.into_iter().collect::<BTreeSet<_>>()))
        .collect();
    let plainly = accepted_on_withdrawn(&set, mesh.now(), providers);
    if listed != plainly {
        failures.push(format!(
            "the list: plainly {plainly:?}, the node {listed:?}"
        ));
    }
    for id in sessions {
        let plainly = session_holds(&set, mesh.now(), providers, *id);
        if mesh.node(at)?.session(id)?.is_some() != plainly {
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

/// Asks a node to accept every proof, at the moment it was made and now. The
/// node is no voter, so what it would accept fails for that reason alone.
fn judge_proofs(history: &mut History, at: Who, tally: &mut Tally) -> Outcome<Vec<String>> {
    let mut failures = Vec::new();
    let set = disk(&history.w.mesh, at)?;
    let later = history.w.mesh.now();
    for now in [19_000, 58_000, later.0] {
        history.w.mesh.set_now(now);
        for (entry, _) in &history.proven {
            let plainly = voter_accepts(&set, WallTime(now), &history.providers, *entry);
            let stands = history.w.mesh.node(at)?.standing_of(entry)?;
            let said = history.w.mesh.node_mut(at)?.accept_proof(entry);
            let theirs = Verdict::Refused(Refusal::NotTheirStatement);
            let would = matches!(&said, Err(WriteError::NotAccepted(why)) if *why == theirs)
                && stands
                    .as_ref()
                    .is_none_or(|standing| standing.verdict != theirs);
            if would != plainly || said.is_ok() {
                failures.push(format!(
                    "proof in {entry} at {now}: plainly {plainly}, the node {said:?}, {stands:?}"
                ));
            }
            tally.count(if plainly {
                "a proof accepted"
            } else {
                "a proof not accepted"
            });
        }
    }
    history.w.mesh.set_now(later.0);
    Ok(failures)
}

/// A real voter takes the history and signs a receipt under each root of the
/// owner's. Each says what the rule says, read plainly from the voter's disk.
fn real_receipts(
    history: &mut History,
    dice: &mut Dice,
    tally: &mut Tally,
) -> Outcome<Vec<String>> {
    let by = dice.below(2);
    let who = *history.cast.get(by).ok_or("a voter")?;
    let none = BTreeSet::new();
    let few: BTreeSet<EntryId> = history
        .made
        .iter()
        .filter(|_| dice.chance(8))
        .map(|made| made.entry.header().id())
        .collect();
    let headers = if dice.chance(50) { &few } else { &none };
    let mut failures = deliver(history, who, headers, dice, tally)?;
    let key = history.key(by)?.public();
    let roots = history.roots.clone();
    for root in roots.into_iter().take(3) {
        // The founding of a thing may be the entry that reached nobody.
        if history.w.mesh.node(who)?.owner_of(&root)?.is_none() {
            continue;
        }
        // It names a removal once, and goes on from there in the second.
        for _ in 0..2 {
            let set = disk(&history.w.mesh, who)?;
            let rule = next_receipt_with(&set, key, root, &history.providers);
            let stops = history.w.mesh.node(who)?.receipt_stops(&root)?;
            let entry = match history.w.mesh.receipt(who, root) {
                Ok(entry) => entry,
                Err(_) if history.w.mesh.node(who)?.is_frozen(&key)? => return Ok(failures),
                Err(error) => return Err(error),
            };
            let Opened::Content(Content::Receipt(receipt)) = entry.open()? else {
                return Err("no receipt".into());
            };
            let heads: BTreeSet<_> = receipt.heads().iter().copied().collect();
            let removals: BTreeSet<_> = receipt.removals().iter().copied().collect();
            let ends: BTreeSet<_> = receipt.ends().iter().copied().collect();
            if heads != rule.heads || removals != rule.removals || ends != rule.ends {
                let voter = history.w.mesh.node(who)?;
                failures.push(format!(
                    "a receipt under {root} by {by}: heads beside the rule {:?}, ends {:?}, \
                     removals {:?}",
                    heads.symmetric_difference(&rule.heads).collect::<Vec<_>>(),
                    ends.symmetric_difference(&rule.ends).collect::<Vec<_>>(),
                    removals
                        .symmetric_difference(&rule.removals)
                        .map(|id| (id, removals.contains(id), voter.standing_of(id)))
                        .collect::<Vec<_>>()
                ));
            }
            for (chain, first) in &rule.left_out {
                let stop = stops.iter().find(|stop| stop.chain == *chain);
                if !stop.is_some_and(|stop| {
                    first.contains(&stop.entry) && stop.reached == rule.reached.get(chain).copied()
                }) {
                    let voter = history.w.mesh.node(who)?;
                    let stands: Vec<_> = first.iter().map(|id| voter.standing_of(id)).collect();
                    failures.push(format!(
                        "{chain} stops at {first:?}, which is {stands:?}, and {stop:?}"
                    ));
                }
            }
            tally.receipts = tally.receipts.saturating_add(1);
            let named = u64::try_from(removals.len()).unwrap_or(u64::MAX);
            tally.named = tally.named.saturating_add(named);
            for _ in &ends {
                tally.count("an end that a real receipt names");
            }
        }
    }
    Ok(failures)
}

/// Whether `removal` cuts what voters confirmed: a voter of the root's owner
/// signed it, and it names a last entry.
fn is_a_cut(history: &History, removal: &EntryId) -> Outcome<bool> {
    let Some(made) = history
        .made
        .iter()
        .find(|made| made.entry.header().id() == *removal)
    else {
        return Ok(false);
    };
    let by_a_voter = (0..2)
        .chain([DEVICE])
        .any(|by| history.key(by).is_ok_and(|key| key.public() == made.key));
    let Opened::Content(Content::Statement(statement)) = made.entry.open()? else {
        return Ok(false);
    };
    Ok(by_a_voter
        && matches!(*statement, Statement::Removal(removal) if !removal.last().is_empty()))
}

/// What a real voter confirmed: an entry that the voter showed as accepted when
/// it signed a receipt that covers it.
struct Confirmed {
    entry: EntryId,
    receipt: EntryId,
    /// The entry that the receipt names as the head of the change's chain.
    head: EntryId,
}

/// A server holds statements back, or shows their headers alone, and gives them
/// out when it likes. Voters sign receipts meanwhile. Once a voter confirmed a
/// change in a session, nothing that comes later takes it away, but a removal
/// that says where to cut, the withdrawal of a grant, or a second entry with one
/// number.
fn held_back(history: &mut History, dice: &mut Dice, tally: &mut Tally) -> Outcome<Vec<String>> {
    let held: BTreeSet<EntryId> = history
        .stated
        .iter()
        .filter(|_| dice.chance(45))
        .map(|(id, _)| *id)
        .collect();
    let as_headers = dice.chance(50);
    let mut nodes = Vec::new();
    for by in 0..2 {
        let who = *history.cast.get(by).ok_or("a voter")?;
        nodes.push(history.w.mesh.clone_machine(who)?);
    }
    let mut order: Vec<Made> = history.made.clone();
    // A voter has what it wrote itself. One that lost it forks its own chain,
    // and that takes back what rests on its own word.
    for (by, at) in nodes.iter().enumerate() {
        let key = history.key(by)?.public();
        for made in &order {
            if made.key == key {
                history.w.mesh.deliver(*at, &made.entry)?;
            }
        }
    }
    let mut confirmed: Vec<Confirmed> = Vec::new();
    let mut receipts: Vec<Entry> = Vec::new();
    let mut failures = BTreeSet::new();
    let rounds = 5_usize;
    for round in 0..rounds {
        let is_shown = round >= rounds.saturating_sub(2);
        history.w.mesh.set_now(dice.pick(&CLOCKS)?);
        dice.shuffle(&mut order);
        for at in &nodes {
            for _ in 0..if is_shown { 8 } else { 3 } {
                for made in &order {
                    let id = made.entry.header().id();
                    if !is_shown && held.contains(&id) {
                        if as_headers {
                            history.w.mesh.deliver_header(*at, &made.entry)?;
                        }
                    } else if is_shown || !dice.chance(25) {
                        history.w.mesh.deliver(*at, &made.entry)?;
                    }
                }
            }
            for receipt in receipts.iter().filter(|_| is_shown) {
                history.w.mesh.deliver(*at, receipt)?;
            }
            history.w.mesh.expire(*at)?;
        }
        failures.extend(still_there(history, &nodes, (&confirmed, is_shown), tally)?);
        for (at, signer) in nodes.iter().enumerate() {
            let key = history.key(at)?.public();
            if history.w.mesh.node(*signer)?.is_frozen(&key)? {
                continue;
            }
            for root in history.roots.clone().into_iter().take(3) {
                if history.w.mesh.node(*signer)?.owner_of(&root)?.is_none() {
                    continue;
                }
                let receipt = history.w.mesh.receipt(*signer, root)?;
                confirmed.extend(covered(history, *signer, &receipt)?);
                for other in &nodes {
                    history.w.mesh.deliver(*other, &receipt)?;
                }
                receipts.push(receipt);
            }
        }
        failures.extend(still_there(history, &nodes, (&confirmed, is_shown), tally)?);
    }
    for _ in &confirmed {
        tally.count("held back: a change that a real voter confirmed");
    }
    Ok(failures.into_iter().collect())
}

/// The changes in sessions that `signer` shows and that its `receipt` covers.
fn covered(history: &History, signer: Who, receipt: &Entry) -> Outcome<Vec<Confirmed>> {
    let node = history.w.mesh.node(signer)?;
    let Opened::Content(Content::Receipt(said)) = receipt.open()? else {
        return Err("no receipt".into());
    };
    let mut found = Vec::new();
    for wrote in &history.wrote {
        let Some(record) = node.journal().entry(&wrote.entry)? else {
            continue;
        };
        let header = record.header();
        let head = said
            .heads()
            .iter()
            .find(|head| head.chain == header.chain() && head.number >= record.number());
        let standing = node.standing_of(&wrote.entry);
        // One that waits for more than the receipt is not confirmed yet.
        if let Some(head) = head
            && standing?.is_some_and(|standing| standing.is_settled())
        {
            found.push(Confirmed {
                entry: wrote.entry,
                receipt: receipt.header().id(),
                head: head.entry,
            });
        }
    }
    Ok(found)
}

/// Whether a voter of the owner signed two entries with one number.
fn a_voter_forked(history: &History) -> bool {
    let mut places = BTreeSet::new();
    history.made.iter().any(|made| {
        let header = made.entry.header();
        let is_a_voter = (0..2)
            .chain([DEVICE])
            .any(|by| history.key(by).is_ok_and(|key| key.public() == made.key));
        is_a_voter && !places.insert((header.chain(), header.number()))
    })
}

/// Whether a receipt of a voter names an entry of the chain of `id` that the
/// node lacks. Such a receipt says nothing of that chain yet.
fn a_named_head_is_missing(history: &History, at: Who, id: &EntryId) -> Outcome<bool> {
    let node = history.w.mesh.node(at)?;
    let chain = node.journal().entry(id)?.ok_or("a held entry")?;
    let chain = chain.header().chain();
    let voters = [0, 1, DEVICE]
        .into_iter()
        .map(|by| Ok(history.key(by)?.public()))
        .collect::<Outcome<Vec<_>>>()?;
    let chains: BTreeSet<ChainId> = voters
        .iter()
        .flat_map(|key| history.roots.iter().map(|root| ChainId::of(key, root)))
        .collect();
    for held in disk(&history.w.mesh, at)? {
        if let Delivery::Full(entry) = held.delivery()
            && chains.contains(&entry.header().chain())
            && let Opened::Content(Content::Receipt(receipt)) = entry.open()?
            && let Some(head) = receipt.head_in(&chain)
            && node.journal().entry(&head.entry)?.is_none()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether voters of the root's owner named an entry of the chain of `id` that
/// `id` neither links back to nor is linked back to by. Read from the entries
/// that the node holds, wherever they lie.
fn voters_name_two_branches(history: &History, at: Who, id: &EntryId) -> Outcome<bool> {
    let node = history.w.mesh.node(at)?;
    let line = |from: &EntryId| -> Outcome<BTreeSet<EntryId>> {
        let mut line = BTreeSet::new();
        let mut at = Some(*from);
        while let Some(record) = at
            .map(|id| node.journal().entry(&id))
            .transpose()?
            .flatten()
        {
            line.insert(record.header().id());
            at = match &record.header().fields().place {
                Place::First { .. } | Place::Transient { .. } => None,
                Place::Next(after) => Some(after.previous()),
            };
        }
        Ok(line)
    };
    let chain = node.journal().entry(id)?.ok_or("a held entry")?;
    let chain = chain.header().chain();
    let ours = line(id)?;
    let voters = [0, 1, DEVICE]
        .into_iter()
        .map(|by| Ok(history.key(by)?.public()))
        .collect::<Outcome<Vec<_>>>()?;
    let chains: BTreeSet<ChainId> = voters
        .iter()
        .flat_map(|key| history.roots.iter().map(|root| ChainId::of(key, root)))
        .collect();
    for held in disk(&history.w.mesh, at)? {
        if let Delivery::Full(entry) = held.delivery()
            && chains.contains(&entry.header().chain())
            && let Opened::Content(Content::Receipt(receipt)) = entry.open()?
            && let Some(head) = receipt.head_in(&chain)
            && !ours.contains(&head.entry)
            && !line(&head.entry)?.contains(id)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the signer of `receipt` names `end` there or in an earlier one. Then
/// it confirms nothing against that end, though it lost the end itself.
fn named_before<J: Journal, S: Signer>(
    node: &Node<J, S>,
    receipt: &EntryId,
    end: &EntryId,
) -> Outcome<bool> {
    let signed = node.journal().entry(receipt)?.ok_or("a held receipt")?;
    let mut at = Some(Sequence::FIRST);
    while let Some(number) = at.filter(|number| *number <= signed.number()) {
        for record in node.journal().at(&signed.header().chain(), number)? {
            if let Delivery::Full(entry) = record.delivery()
                && let Opened::Content(Content::Receipt(said)) = entry.open()?
                && said.ends().contains(end)
            {
                return Ok(true);
            }
        }
        at = number.next();
    }
    Ok(false)
}

/// Fails for each change that a voter confirmed and that a node no longer
/// shows, though it holds the receipt.
fn still_there(
    history: &History,
    nodes: &[Who],
    (confirmed, is_shown): (&[Confirmed], bool),
    tally: &mut Tally,
) -> Outcome<BTreeSet<String>> {
    let mut failures = BTreeSet::new();
    for at in nodes {
        let node = history.w.mesh.node(*at)?;
        for one in confirmed {
            let holds = |id| -> Outcome<bool> {
                let record = node.journal().entry(id)?;
                Ok(record.is_some_and(|one| matches!(one.delivery(), Delivery::Full(_))))
            };
            if !holds(&one.receipt)? || !holds(&one.entry)? {
                continue;
            }
            // A receipt says nothing before every entry of its chain is here.
            let receipt = node.standing_of(&one.receipt)?.ok_or("a held receipt")?;
            if !receipt.in_chain {
                tally.count(if is_shown {
                    "held back: a receipt that waits for its chain at the end"
                } else {
                    "held back: a receipt that waits for its chain"
                });
                continue;
            }
            let standing = node.standing_of(&one.entry)?.ok_or("a held entry")?;
            // Nor does it say anything of a chain whose head it names and this
            // node lacks. The change is shown again when that head arrives.
            if !is_shown
                && standing.verdict != Verdict::Accepted
                && node.journal().entry(&one.head)?.is_none()
            {
                tally.count("held back: a receipt whose head is not here");
                continue;
            }
            match &standing.verdict {
                Verdict::Accepted => {
                    let session = history.wrote.iter().find(|made| made.entry == one.entry);
                    let is_over =
                        session.is_some_and(|made| matches!(node.session(&made.session), Ok(None)));
                    tally.count(if is_over {
                        "held back: still there, and the session is over"
                    } else {
                        "held back: still there"
                    });
                }
                Verdict::Forked(_) | Verdict::Held
                    if voters_name_two_branches(history, *at, &one.entry)? =>
                {
                    tally.count("held back: gone, since voters named two entries of its key");
                }
                Verdict::NotInForce(Lapse::Removed { statement, removal }) => {
                    let ends = history
                        .sessions
                        .iter()
                        .map(|(id, ..)| id)
                        .chain(history.logins.iter().map(|(id, _)| id))
                        .chain(history.pages.iter().map(|(id, _)| id))
                        .chain(history.issuer_keys.iter().map(|(id, _)| id))
                        .any(|id| id == statement);
                    if named_before(node, &one.receipt, removal)? {
                        tally.count("held back: its voter had named the end");
                    } else if !ends {
                        tally.count("held back: gone with a grant that was withdrawn");
                    } else if is_a_cut(history, removal)? {
                        tally.count("held back: gone by a removal that says where to cut");
                    } else {
                        failures.insert(format!(
                            "held back: {} was confirmed, and {removal} took it",
                            one.entry
                        ));
                    }
                }
                // This node lacks what the voter had. Nothing was taken.
                Verdict::Pending(_) if !is_shown => {
                    tally.count("held back: waits for what is held back");
                }
                // The voter confirmed it late, by a receipt with a time inside
                // the span. That one names a head that this node lacks.
                Verdict::NotInForce(Lapse::Expired { .. })
                    if !is_shown && a_named_head_is_missing(history, *at, &one.entry)? =>
                {
                    tally.count("held back: a receipt in time whose head is not here");
                }
                // The key of a voter is the owner's word, and a fork of it sets
                // aside what it said.
                Verdict::NotInForce(Lapse::SetAside { .. } | Lapse::Expired { .. })
                    if a_voter_forked(history) =>
                {
                    tally.count("held back: gone with the word of a voter that forked");
                }
                other => {
                    failures.insert(format!(
                        "held back: {} was confirmed by {}, and is {other:?}",
                        one.entry, one.receipt
                    ));
                }
            }
        }
    }
    Ok(failures)
}

/// Storage in memory that fails at one step, counted from when it is armed.
#[derive(Debug, Clone, Default)]
struct Faulty {
    bytes: Arc<Mutex<Vec<u8>>>,
    fails_in: Arc<Mutex<Option<usize>>>,
}

fn locked<T>(it: &Mutex<T>) -> MutexGuard<'_, T> {
    it.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Faulty {
    fn step(&self) -> Result<(), Error> {
        let mut left = locked(&self.fails_in);
        let fails = *left == Some(0);
        *left = left.and_then(|left| left.checked_sub(1));
        drop(left);
        if fails {
            Err(Error::other("the disk failed"))
        } else {
            Ok(())
        }
    }

    fn range(offset: u64, len: usize) -> Range<usize> {
        let from = usize::try_from(offset).unwrap_or(usize::MAX);
        from..from.saturating_add(len)
    }
}

impl StorageBackend for Faulty {
    fn len(&self) -> Result<u64, Error> {
        Ok(u64::try_from(locked(&self.bytes).len()).unwrap_or(u64::MAX))
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        let range = Self::range(offset, out.len());
        let bytes = locked(&self.bytes);
        out.copy_from_slice(bytes.get(range).ok_or_else(|| Error::other("the end"))?);
        drop(bytes);
        Ok(())
    }
    fn set_len(&self, len: u64) -> Result<(), Error> {
        self.step()?;
        locked(&self.bytes).resize(usize::try_from(len).unwrap_or(usize::MAX), 0);
        Ok(())
    }
    fn sync_data(&self) -> Result<(), Error> {
        self.step()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.step()?;
        locked(&self.bytes)
            .get_mut(Self::range(offset, data.len()))
            .ok_or_else(|| Error::other("the end"))?
            .copy_from_slice(data);
        Ok(())
    }
}

struct Told(Rc<Cell<u64>>);

impl Clock for Told {
    fn now(&self) -> WallTime {
        WallTime(self.0.get())
    }
}

/// The node writes nothing of its own here.
struct Nothing;

impl Entropy for Nothing {
    fn fill(&mut self, _: &mut [u8]) {}
}

/// Bytes that differ from one draw to the next.
struct Salts(u64);

impl Entropy for Salts {
    fn fill(&mut self, into: &mut [u8]) {
        self.0 = self.0.wrapping_add(1);
        let hash = blake3::hash(&self.0.to_be_bytes());
        for (byte, from) in into.iter_mut().zip(hash.as_bytes().iter().cycle()) {
            *byte = *from;
        }
    }
}

fn stored(journal: &RedbJournal) -> Result<Vec<Durable>, JournalError> {
    let mut found = Vec::new();
    for chain in journal.chains()? {
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at {
            let records = journal.at(&chain, number)?;
            at = number.next().filter(|_| !records.is_empty());
            found.extend(records.iter().map(|record| record.durable().clone()));
        }
    }
    for record in journal.set_aside()? {
        found.push(record.durable().clone());
    }
    found.sort_by_key(|one| one.header().id());
    found.dedup_by_key(|one| one.header().id());
    Ok(found)
}

/// Has the node take what it is handed of each root. It walks nobody.
fn take_all<J: Journal, S: Signer>(node: &mut Node<J, S>, roots: &[Root]) -> Outcome {
    for root in roots {
        node.want(*root, [])?;
    }
    Ok(())
}

/// One more node takes the history on redb, whose storage fails at any step
/// of a commit. After each failure it is stopped, says nothing of what it
/// held, and opens again. At the end it answers as a node that never failed.
fn on_redb(history: &History, dice: &mut Dice, tally: &mut Tally) -> Outcome<Vec<String>> {
    let storage = Faulty::default();
    let clock = Rc::new(Cell::new(0));
    let open = || -> Outcome<Node<RedbJournal, Keypair>> {
        let mut node = Node::open(
            Identity::first(Keypair::from_seed(&[9; 32])),
            RedbJournal::open_backend(storage.clone(), Options::default())?,
            Build::storing(),
            Env {
                clock: Box::new(Told(Rc::clone(&clock))),
                entropy: Box::new(Nothing),
            },
        )?;
        take_all(&mut node, &history.roots)?;
        Ok(node)
    };
    let mut entries: Vec<Entry> = history.w.foundings.to_vec();
    entries.extend(history.made.iter().map(|made| made.entry.clone()));
    let sessions: Vec<EntryId> = history.sessions.iter().map(|(id, ..)| *id).collect();
    let mut failures = Vec::new();
    let mut node = open()?;
    let mut compare = |node: &Node<RedbJournal, Keypair>, now: u64| -> Outcome<usize> {
        let set = stored(node.journal())?;
        for (id, plainly) in plain_with(&set, WallTime(now), &history.providers) {
            let said = node.standing_of(&id)?;
            if said.as_ref().map(Plain::of) != Some(plainly) {
                failures.push(format!("on redb {id}: plainly {plainly:?}, {said:?}"));
            }
        }
        for id in &sessions {
            let plainly = session_holds(&set, WallTime(now), &history.providers, *id);
            if node.session(id)?.is_some() != plainly {
                failures.push(format!("on redb, session {id}: plainly holds {plainly}"));
            }
        }
        Ok(set.len())
    };
    let mut held = None;
    for pass in 0_u32.. {
        let mut is_turned_away = false;
        dice.shuffle(&mut entries);
        for entry in &entries {
            if dice.chance(5) {
                clock.set(dice.pick(&CLOCKS)?);
            }
            let fails = pass == 0 && dice.chance(10);
            *locked(&storage.fails_in) = fails.then(|| dice.below(12));
            let taken = node.receive(&Delivery::Full(entry.clone()).encode());
            *locked(&storage.fails_in) = None;
            // An offer is taken once the founding of the lender is here.
            is_turned_away |= matches!(taken, Ok(Verdict::NotCopied(_)));
            if taken.is_err() {
                if sessions.iter().any(|id| node.session(id).is_ok())
                    || node.sign_ins(&history.w.owner).is_ok()
                {
                    return Err("a stopped node answered".into());
                }
                tally.failed = tally.failed.saturating_add(1);
                drop(node);
                node = open()?;
                compare(&node, clock.get())?;
            }
        }
        node.expire()?;
        let now_held = compare(&node, clock.get())?;
        if pass > 0 && held == Some(now_held) {
            if is_turned_away {
                return Err("the node on redb takes nothing of a root".into());
            }
            break;
        }
        held = Some(now_held);
    }
    if !node.audit()?.is_empty() {
        failures.push("the audit on redb".to_owned());
    }
    tally.on_disk = tally.on_disk.saturating_add(1);
    Ok(failures)
}

/// The node of a browser: its key is a session's. The person writes, undoes
/// what they did anywhere, and undoes that. Now and then a commit fails in
/// between, the node opens again and the person asks again.
struct Browser<'h> {
    history: &'h History,
    storage: Faulty,
    seed: [u8; 32],
    now: WallTime,
    node: Node<RedbJournal, Keypair>,
    session: EntryId,
    person: PrincipalId,
    root: Root,
    failures: Vec<String>,
}

impl<'h> Browser<'h> {
    fn open_node(
        storage: &Faulty,
        seed: &[u8; 32],
        now: WallTime,
    ) -> Outcome<Node<RedbJournal, Keypair>> {
        Ok(Node::open(
            Identity::first(Keypair::from_seed(seed)),
            RedbJournal::open_backend(storage.clone(), Options::default())?,
            Build::storing().reading(&note().package, 1),
            Env {
                clock: Box::new(Told(Rc::new(Cell::new(now.0)))),
                entropy: Box::new(Salts(0)),
            },
        )?)
    }

    /// Holds the whole history, and maybe some of what people wrote as
    /// headers alone.
    fn new(history: &'h History, dice: &mut Dice) -> Outcome<Self> {
        let of = history.some_session(dice)?;
        let now = WallTime(dice.pick(&[0, 30_000, 70_000])?);
        Self::with(history, dice, of, now)
    }

    fn with(
        history: &'h History,
        dice: &mut Dice,
        (session, which, _, login): (EntryId, usize, SessionTerms, EntryId),
        now: WallTime,
    ) -> Outcome<Self> {
        let number = which.saturating_sub(SIGNERS);
        let seed = *blake3::hash(format!("browser {number}").as_bytes()).as_bytes();
        let storage = Faulty::default();
        let mut node = Self::open_node(&storage, &seed, now)?;
        take_all(&mut node, &history.roots)?;
        let percent = dice.pick(&[0, 40, 60])?;
        let hidden: BTreeSet<EntryId> = history
            .wrote
            .iter()
            .filter(|_| dice.chance(percent))
            .map(|one| one.entry)
            .collect();
        let made = history.made.iter().map(|made| &made.entry);
        let entries: Vec<&Entry> = history.w.foundings.iter().chain(made).collect();
        for entry in entries.iter().cycle().take(entries.len().saturating_mul(3)) {
            let delivery = if hidden.contains(&entry.header().id()) {
                Delivery::Withheld(entry.header().clone())
            } else {
                Delivery::Full((*entry).clone())
            };
            if let Verdict::NotCopied(root) = node.receive(&delivery.encode())? {
                return Err(format!("the browser's node takes nothing of {root}").into());
            }
        }
        Ok(Self {
            history,
            storage,
            seed,
            now,
            node,
            session,
            person: history.person_of(&login),
            root: history.root(1)?,
            failures: Vec::new(),
        })
    }

    const fn people(&self) -> [PrincipalId; 2] {
        [self.history.person, self.history.w.owner]
    }

    fn plainly(&self) -> Outcome<PlainUndo> {
        let set = stored(self.node.journal())?;
        let providers = &self.history.providers;
        let level = |package: &str| Some(self.node.majors(&self.root, package).ok()??.0);
        Ok(PlainUndo::of(&set, self.now, providers, self.root, level))
    }

    fn compare(&mut self, tally: &mut Tally) -> Outcome {
        let set = stored(self.node.journal())?;
        let told = (self.now, &*self.history.providers);
        let asked: (&[Root], _) = (&[self.root], self.people());
        let found = lists(&self.node, &set, told, asked, tally)?;
        self.failures.extend(found);
        Ok(())
    }

    fn write(&mut self, dice: &mut Dice, id: &Arc<str>, tally: &mut Tally) -> Outcome {
        let mut drafts = Vec::new();
        for row in ROWS {
            if dice.chance(60) {
                let origin = Origin {
                    transaction: Arc::clone(id),
                    operation: None,
                };
                drafts.push((relaxed(row, "title", id.as_bytes())?, origin));
            }
        }
        let written = self
            .node
            .write_seen_in_session(self.root, self.session, drafts);
        let Ok(written) = written else {
            tally.count("real: a write is refused");
            return Ok(());
        };
        let parts = written.iter().map(|entry| entry.header().id());
        if let Some(parts) = FinishedParts::new(Arc::clone(id), parts) {
            self.node
                .finish_in_session(self.root, self.session, vec![parts])?;
        }
        Ok(())
    }

    fn undo(&mut self, dice: &mut Dice, id: &Arc<str>, tally: &mut Tally) -> Outcome {
        let whose = if dice.chance(10) {
            dice.pick(&self.people())?
        } else {
            self.person
        };
        let mut choices = done_by(&self.node, self.root, &whose)?;
        if dice.chance(60) {
            choices.truncate(1);
        }
        let Ok(chosen) = dice.pick(&choices) else {
            return Ok(());
        };
        let mut asked = Asked {
            undoes: chosen.did.clone(),
            transaction: Arc::clone(id),
            command: "Undo".into(),
            parts: dice.pick(&[Parts::All, Parts::Held])?,
            older: dice.pick(&[Older::Refuse, Older::Empty])?,
        };
        let before = self.plainly()?;
        let fails = dice.chance(40);
        *locked(&self.storage.fails_in) = fails.then(|| dice.below(30));
        let mut done = undo(&mut self.node, self.root, self.session, &asked);
        *locked(&self.storage.fails_in) = None;
        if self.node.failure().is_some() {
            tally.count("real: a commit failed");
            self.node = Self::open_node(&self.storage, &self.seed, self.now)?;
            self.node.expire()?;
            self.compare(tally)?;
            asked.transaction = format!("again {id}").into();
            done = undo(&mut self.node, self.root, self.session, &asked);
        }
        let after = self.plainly()?;
        self.judge((&before, &after), (&chosen, &asked), &done, tally)?;
        if done.is_err() && !fails && taken_between(&before, &after).next().is_some() {
            self.failures.push(format!("{done:?}, and took something"));
        }
        self.compare(tally)
    }

    /// Another node gets all that this one holds, and some of the changes as
    /// headers alone.
    fn elsewhere(&mut self, dice: &mut Dice, tally: &mut Tally) -> Outcome {
        let set = stored(self.node.journal())?;
        let changes: BTreeSet<EntryId> = self.plainly()?.all().collect();
        let mut told: Vec<Vec<u8>> = Vec::new();
        for one in &set {
            let is_hidden = changes.contains(&one.header().id()) && dice.chance(30);
            let one = if is_hidden {
                one.clone().withheld()
            } else {
                one.clone()
            };
            told.push(one.delivery().encode());
        }
        self.storage = Faulty::default();
        self.seed = [9; 32];
        self.node = Self::open_node(&self.storage, &self.seed, self.now)?;
        for _ in 0..4 {
            dice.shuffle(&mut told);
            for delivery in &told {
                self.node.receive(delivery)?;
            }
        }
        self.node.expire()?;
        self.compare(tally)
    }

    /// An undo takes back what was still there of the transaction, and nothing
    /// of anybody else's. One that is refused is refused for what the list
    /// says.
    fn judge(
        &mut self,
        (before, after): (&PlainUndo, &PlainUndo),
        (chosen, asked): (&Done, &Asked),
        done: &Result<Undone, UndoRefused>,
        tally: &mut Tally,
    ) -> Outcome {
        let Doer::Person { person, session } = chosen.did.by else {
            return Err("a person".into());
        };
        let is_theirs = person == self.person;
        match done {
            Ok(_) => {
                let name = (session, chosen.did.transaction.to_string());
                let mut parts: BTreeSet<EntryId> = before.parts(&name).into_iter().collect();
                parts.retain(|id| !before.is_undone(id) && !before.is_above(id));
                let changed: BTreeSet<EntryId> = taken_between(before, after).collect();
                let is_right = if chosen.is_undo {
                    tally.count("real: an undo is undone");
                    parts.is_subset(&changed)
                } else {
                    tally.count("real: undone");
                    parts == changed
                };
                if !is_theirs || !is_right {
                    self.failures
                        .push(format!("took back {changed:?} and not {parts:?}"));
                }
            }
            Err(UndoRefused::NotTheirs(_)) if !is_theirs => tally.count("real: not theirs"),
            Err(UndoRefused::Refusal(why))
                if chosen.refused.as_ref() == Some(why) || *why == NotUndone::Undone =>
            {
                tally.count("real: refused as the list says");
            }
            // The list asks for all parts. Without those that are missing, what
            // is here may be of a major above the level.
            Err(UndoRefused::Refusal(NotUndone::AboveLevel))
                if asked.parts == Parts::Held
                    && matches!(chosen.refused, Some(NotUndone::Lacks(_))) =>
            {
                tally.count("real: what is here is above the level");
            }
            Err(UndoRefused::InTheWay(blocked)) => {
                let Some(by) = blocked.by else {
                    self.failures.push("nothing is in the way".to_owned());
                    return Ok(());
                };
                tally.count("real: in the way");
                // What the person did later is undone first. So it can be.
                let own = done_by(&self.node, self.root, &self.person)?;
                let own = own.iter().find(|done| done.changes.contains(&by));
                if let Some(why) = own.and_then(|done| done.refused.as_ref()) {
                    match why {
                        NotUndone::Unfinished => tally.count("real: an open one is in the way"),
                        NotUndone::Lacks(_) => tally.count("real: one with a part away"),
                        NotUndone::Fixed => tally.count("real: a fixed one is in the way"),
                        _ => self
                            .failures
                            .push(format!("{by} is in the way, and {why:?}")),
                    }
                }
            }
            Err(UndoRefused::OlderMajor(_)) if asked.older == Older::Refuse => {
                tally.count("real: a value of an older major");
            }
            Err(UndoRefused::OutsideSession | UndoRefused::AccessWithdrawn) => {
                tally.count("real: no right to write it");
            }
            Err(other) => self
                .failures
                .push(format!("{other:?}, and the list says {:?}", chosen.refused)),
        }
        Ok(())
    }
}

/// The entries that are undone in one of the two and not in the other.
fn taken_between(before: &PlainUndo, after: &PlainUndo) -> impl Iterator<Item = EntryId> {
    after
        .all()
        .filter(|id| before.is_undone(id) != after.is_undone(id))
}

fn undone_for_real(history: &History, dice: &mut Dice, tally: &mut Tally) -> Outcome<Vec<String>> {
    if history.sessions.is_empty() {
        return Ok(Vec::new());
    }
    let mut browser = Browser::new(history, dice)?;
    for step in 0..5 {
        browser.node.expire()?;
        if browser.node.session(&browser.session)?.is_none() {
            tally.count("real: the session is over");
            break;
        }
        let id: Arc<str> = format!("real {step}").into();
        if step == 0 || dice.chance(35) {
            browser.write(dice, &id, tally)?;
        } else {
            browser.undo(dice, &id, tally)?;
        }
    }
    if !browser.node.audit()?.is_empty() {
        browser.failures.push("the browser's audit".to_owned());
    }
    browser.elsewhere(dice, tally)?;
    Ok(browser.failures)
}

/// Every receiver at the clock as it reads now, against the plain functions.
fn receivers_answer(history: &mut History, tally: &mut Tally) -> Outcome<Vec<String>> {
    let sessions: Vec<EntryId> = history.sessions.iter().map(|(id, ..)| *id).collect();
    let mut failures = Vec::new();
    for at in &history.receivers {
        history.w.mesh.node_mut(*at)?.expire()?;
        let found = against_plain(&mut history.w.mesh, *at, &history.providers, &sessions)?;
        failures.extend(found);
        let set = disk(&history.w.mesh, *at)?;
        failures.extend(lists(
            history.w.mesh.node(*at)?,
            &set,
            (history.w.mesh.now(), &history.providers),
            (&history.roots, [history.person, history.w.owner]),
            tally,
        )?);
    }
    Ok(failures)
}

/// Hands the rules the set by one entry at a time. Some come as headers first,
/// and some as headers alone.
fn grown(
    set: &[Durable],
    ours: &BTreeSet<EntryId>,
    dice: &mut Dice,
    (now, providers): (WallTime, &[Provider]),
) -> Grown {
    let (mut told, mut arrivals): (Vec<Durable>, Vec<Durable>) = set
        .iter()
        .cloned()
        .partition(|one| ours.contains(&one.header().id()));
    dice.shuffle(&mut told);
    arrivals.extend(
        told.iter()
            .filter(|_| dice.chance(30))
            .cloned()
            .map(Durable::withheld),
    );
    dice.shuffle(&mut told);
    for one in told {
        let alone = dice.chance(8);
        arrivals.push(if alone { one.withheld() } else { one });
    }
    grow(&arrivals, now, providers)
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
        let heard = connection.hear(&bytes, |id| {
            node.session(id).ok()?.map(|(terms, _)| terms.key)
        });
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

/// Every entry that was made or that the node `at` holds, each once, and which
/// of them were made.
fn everything(history: &History, at: Who) -> Outcome<(Vec<Durable>, BTreeSet<EntryId>)> {
    let mut set = history
        .made
        .iter()
        .map(durable)
        .collect::<Outcome<Vec<_>>>()?;
    // The same statement made twice at one place is one entry. Kept twice, it
    // could seem to lose its content when the second arrives as a header.
    let mut ours = BTreeSet::new();
    set.retain(|one| ours.insert(one.header().id()));
    set.extend(
        disk(&history.w.mesh, at)?
            .into_iter()
            .filter(|one| !ours.contains(&one.header().id())),
    );
    Ok((set, ours))
}

/// One entry may reach nobody.
fn lose_one(history: &mut History, dice: &mut Dice) {
    if dice.chance(25) {
        let lost = dice.below(history.made.len());
        history.made.remove(lost);
    }
}

/// Takes the offers out of the history that no voter of the lender signed. A
/// node refuses such an offer from everybody but a node of the owner in a walk,
/// and what follows it in its chain waits. Before that the rules judge the set
/// with them, since a walk can bring them.
///
/// Who the voters are the founding of the lender says. When that reached nobody,
/// every offer is refused. Of an offer with a token that says too much a node
/// keeps the header, as of any such entry. So that one stays.
fn refuse_offers(history: &mut History, tally: &mut Tally) -> Outcome<Vec<String>> {
    let lender = Root::Principal(history.person);
    let voter = history.key(DEVICE)?.public();
    let mut arrived = history.made.iter().map(|made| made.entry.header());
    let is_founded = arrived.any(|header| header.founds() == Some(lender));
    let is_refused = |made: &Made| {
        let Ok(Opened::Content(content)) = made.entry.open() else {
            return false;
        };
        let is_offer = match &content {
            Content::Statement(statement) => matches!(**statement, Statement::Lending(_)),
            Content::Through(through) => matches!(through.statement, Statement::Lending(_)),
            _ => false,
        };
        let is_theirs = is_founded && made.key == voter;
        is_offer && !is_theirs && !says_too_much(&content, &history.providers)
    };
    let mut refused = Vec::new();
    let mut kept = Vec::new();
    for made in &history.made {
        let to = if is_refused(made) {
            &mut refused
        } else {
            &mut kept
        };
        to.push(made.clone());
    }
    if refused.is_empty() {
        return Ok(Vec::new());
    }
    let at = *history.receivers.first().ok_or("a node")?;
    let (set, _) = everything(history, at)?;
    let now = history.w.mesh.now();
    let function = standing(&set, now);
    let mut failures = Vec::new();
    for (id, plainly) in plain_with(&set, now, &history.providers) {
        let said = function.get(&id);
        if said.map(Plain::of) != Some(plainly) {
            failures.push(format!(
                "with every offer, {id}: plainly {plainly:?}, the function {said:?}"
            ));
        }
    }
    for made in &refused {
        let said = history.w.mesh.deliver(at, &made.entry)?;
        // The first entry of its chain may be on its way.
        let is_early = matches!(said, Verdict::Refused(Refusal::UnknownChain(_)));
        if said != Verdict::NotCopied(lender) && !is_early {
            failures.push(format!("{}: a node answers {said:?}", made.name));
        }
        tally.count(if is_founded {
            "an offer that no voter of the lender signed"
        } else {
            "an offer of a lender whose founding is not here"
        });
    }
    history.made = kept;
    Ok(failures)
}

#[allow(clippy::too_many_lines)]
fn run(seed: u64, size: usize, drawn: Drawn, tally: &mut Tally) -> Outcome {
    let mut dice = Dice(seed);
    let mut history = History::new()?;
    history.times = (drawn >= Drawn::Timed).then_some(Dice(!seed));
    history.crossed = (drawn >= Drawn::Crossed).then_some(Dice(seed.rotate_left(32) ^ 0x5bd1));
    history.grow(&mut dice, size)?;
    lose_one(&mut history, &mut dice);
    let mut failures = refuse_offers(&mut history, tally)?;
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
    failures.extend(receivers_answer(&mut history, tally)?);
    // The whole set, which no node computed.
    let (set, ours) = everything(&history, one)?;
    let now = history.w.mesh.now();
    let plainly = plain_with(&set, now, &history.providers);
    let function = standing(&set, now);
    failures.extend(apart(&set, now, &history.providers));
    let held = disk(&history.w.mesh, partial)?;
    failures.extend(apart(&held, now, &history.providers));
    for _ in kept_by_one_voter(&set, now, &history.providers) {
        tally.count("past a fork, and kept by one voter");
    }
    for made in &history.made {
        let id = made.entry.header().id();
        for at in [one, two, three, late] {
            let said = history.w.mesh.node(at)?.standing_of(&id)?;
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
        if sure?.is_some_and(|sure| sure.is_settled()) {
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
    for at in [one, late, partial] {
        failures.extend(judge_proofs(&mut history, at, tally)?);
    }
    if dice.chance(50) {
        let grown = grown(&set, &ours, &mut dice, (now, &history.providers));
        failures.extend(grown.wrong);
        for (why, seen) in grown.changed {
            let count = tally.changed.entry(why).or_default();
            *count = count.saturating_add(seen);
        }
        tally.count("a history grown by one entry at a time");
    }
    if seed.is_multiple_of(10) {
        failures.extend(on_redb(&history, &mut dice, tally)?);
    }
    if seed.is_multiple_of(4) {
        failures.extend(undone_for_real(&history, &mut dice, tally)?);
    }
    failures.extend(talk(&history, &mut dice, tally)?);
    failures.extend(held_back(&mut history, &mut dice, tally)?);
    failures.extend(real_receipts(&mut history, &mut dice, tally)?);
    failures.extend(walked::by_walks(&mut history, &mut dice, tally)?);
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

fn span_of_histories(from: u64, to: u64, drawn: Drawn) -> (Tally, Vec<String>) {
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for number in from..to {
        let size = [6, 12, 20, 30]
            .get(usize::try_from(number % 4).unwrap_or(0))
            .copied()
            .unwrap_or(12);
        let seed = number.wrapping_mul(6271).wrapping_add(41);
        if let Err(failure) = run(seed, size, drawn, &mut tally) {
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

/// In 203397 a person asks for an undo in the session of another owner. In
/// 210783 a voter forks its chain, and a finish rests on a page it stated. In
/// 300312 a node lacks the head that a receipt names. In
/// 402465 the part that is here is above the level and another is missing.
///
/// In 57000518 an offer to lend has a token that says too much. In 57000519,
/// 57001553 and 57012046 the founding of the lender reached nobody. In 57006228
/// a key forks under a thing whose founding reached nobody. In 57025800 a guest
/// holds a write by a signer whose right is gone, which names a sign-in that it
/// may not read. In 407000486 two removals through a session wait, and a node
/// named another of them than the function did.
#[test]
fn histories_that_disagreed_before_agree() {
    for seed in [203_397, 210_783, 300_312, 402_465] {
        let (_, failures) = span_of_histories(seed, seed + 1, Drawn::First);
        assert_eq!(failures, Vec::<String>::new());
    }
    for seed in [
        57_000_518, 57_000_519, 57_001_553, 57_012_046, 57_006_228, 57_025_800,
    ] {
        let (_, failures) = span_of_histories(seed, seed + 1, Drawn::Timed);
        assert_eq!(failures, Vec::<String>::new());
    }
    let (_, failures) = span_of_histories(407_000_486, 407_000_487, Drawn::Crossed);
    assert_eq!(failures, Vec::<String>::new());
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
                let to = first.saturating_add(to);
                span_of_histories(first.saturating_add(from), to, Drawn::Crossed)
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
        "histories {}, deliveries {}, restarts {}, audits {}, messages {}, on redb {}, \
         failed commits {}, disagreements {}",
        tally.histories,
        tally.deliveries,
        tally.restarts,
        tally.audits,
        tally.said,
        tally.on_disk,
        tally.failed,
        failures.len()
    );
    println!("receipts {}, naming {}", tally.receipts, tally.named);
    for (ending, seen) in tally.endings.iter().chain(&tally.changed) {
        println!("  {ending}: {seen}");
    }
    for failure in &failures {
        let lines = failure.lines().filter(|line| !line.starts_with("  "));
        println!("{}", lines.take(4).collect::<Vec<_>>().join("\n"));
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
            "past a fork, and kept by one voter",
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
            "waiting for a voter",
            "after a fork of the key",
            "a proof accepted",
            "a proof not accepted",
            "a request heard",
            "a request not heard",
            "an end that a real receipt names",
            "held back: a change that a real voter confirmed",
            "held back: still there",
            "held back: still there, and the session is over",
            "walked: judged as by one that saw all",
            "walked: a guest waits for the proof of a sign-in",
            "real: undone",
            "real: a commit failed",
        ] {
            assert!(
                tally.endings.contains_key(reached),
                "nothing ended as {reached}"
            );
        }
    }
    Ok(())
}

/// Each step of each commit of a transaction and of its undo fails in turn.
/// The node stops, holds what is stored when it opens again and no more, and
/// the person asks again until all rows are back.
#[test]
fn an_undo_whose_commit_fails_at_any_step_goes_on_when_it_is_asked_for_again() -> Outcome {
    let mut tally = Tally::default();
    let mut dice = Dice(7);
    let mut history = History::new()?;
    history.grow(&mut dice, 0)?;
    let of = history.sessions.first().cloned().ok_or("a good session")?;
    let id: Arc<str> = "edit".into();
    let mut stopped = [0_u32; 2];
    for (is_undo, stopped) in [false, true].into_iter().zip(&mut stopped) {
        for step in 0.. {
            let mut browser = Browser::with(&history, &mut dice, of.clone(), WallTime(20_000))?;
            let (root, session) = (browser.root, browser.session);
            let drafts = |id: &Arc<str>| {
                ROWS.into_iter()
                    .map(|row| {
                        let origin = Origin {
                            transaction: Arc::clone(id),
                            operation: None,
                        };
                        Ok((relaxed(row, "title", b"new")?, origin))
                    })
                    .collect::<Outcome<Vec<_>>>()
            };
            let undoes = Did {
                transaction: Arc::clone(&id),
                by: Doer::Person {
                    person: browser.person,
                    session,
                },
            };
            let asked = |id: &str| Asked {
                undoes: undoes.clone(),
                transaction: id.into(),
                command: "Undo".into(),
                parts: Parts::All,
                older: Older::Refuse,
            };
            let finish = |browser: &mut Browser<'_>| -> Result<Entry, WriteError> {
                let plain = browser
                    .plainly()
                    .map_err(|_| WriteError::Unbuildable("a list"))?;
                let parts = plain.parts(&(session, id.to_string()));
                let parts = FinishedParts::new(Arc::clone(&id), parts);
                let node = &mut browser.node;
                node.finish_in_session(root, session, parts.into_iter().collect())
            };
            let arm = |browser: &Browser<'_>, on: bool| {
                *locked(&browser.storage.fails_in) = on.then_some(step);
            };
            arm(&browser, !is_undo);
            let written = browser
                .node
                .write_seen_in_session(root, session, drafts(&id)?)
                .and_then(|_| finish(&mut browser));
            arm(&browser, false);
            if browser.node.failure().is_none() {
                written?;
                arm(&browser, is_undo);
                let done = undo(&mut browser.node, root, session, &asked("undo"));
                arm(&browser, false);
                if browser.node.failure().is_none() {
                    assert_eq!(done?.changes.len(), ROWS.len());
                    break;
                }
            }
            *stopped = stopped.saturating_add(1);
            browser.node = Browser::open_node(&browser.storage, &browser.seed, browser.now)?;
            browser.compare(&mut tally)?;
            let plain = browser.plainly()?;
            let left = plain.parts(&(session, id.to_string()));
            if !left.is_empty() {
                finish(&mut browser)?;
                let done = undo(&mut browser.node, root, session, &asked("again"));
                if left.iter().all(|id| plain.is_undone(id)) {
                    let undone = UndoRefused::Refusal(NotUndone::Undone);
                    assert_eq!(done, Err(undone), "it was stored whole");
                } else {
                    done?;
                }
                for row in ROWS {
                    let shown = browser
                        .node
                        .shown(root, &note(), &Subject::Entity(row.into()), "title")
                        .value;
                    assert!(!matches!(shown, myko_node::Shown::Value(_)), "{shown:?}");
                }
            }
            browser.compare(&mut tally)?;
            assert_eq!(browser.failures, Vec::<String>::new());
            assert_eq!(browser.node.audit()?, []);
        }
    }
    assert!(stopped.iter().all(|steps| *steps > 8), "{stopped:?}");
    Ok(())
}
