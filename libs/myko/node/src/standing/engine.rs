//! The node's own answer: the standing of every kept entry, kept up to date
//! as entries arrive.
//!
//! It answers [`View`] from indexes, so judging one entry reads what that
//! entry rests on and not the whole set. An arrival is handled in two steps,
//! as the function is written. First the entries that waited for it are
//! tried again, each waking those that waited for it in turn. What is linked,
//! named and permitted only grows, whatever arrives and as header or whole,
//! so the order plays no part and nothing is ever made again from the start.
//! Then every entry whose force the arrival can change is judged again.
//! Force reads permission and never another entry's force, so one pass is
//! enough, in any order.
//!
//! What an arrival can change is found through the dependents of what
//! changed: the changes that rest on a statement, the entries past a fork
//! that a receipt may cover, the entries whose time a receipt may settle.
//! The list errs on the wide side. A wide list costs a judgment that
//! changes nothing, and a narrow one would leave an old answer in place.
//!
//! An entry whose signer nothing permitted names waits for that name and for
//! nothing else, so it costs one try when it arrives and one when the name
//! does.

use std::{
    cell::{Cell, RefCell},
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

use myko_entry::{
    Access, ActsBy, ChainHead, ChainId, Content, Digest, EntryId, FoundPrincipal, Grant, Holder,
    NodeId, PrincipalId, PublicKey, Removed, Root, Sequence, Session, SignsInFor, Statement,
    Subject, TypeName, WallTime,
};
use myko_journal::Shelf;

use super::{
    Admission, Awaiting, Body, Dating, Judged, Kept, Owner, Reads, Standing, Verdict, View, admit,
    answer, judge, judge_force, link, owner, session, under, unlinked,
};

/// A question linking and permission ask whose answer can change. An entry
/// that is not permitted is tried again when the answer to one it asked
/// changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Asked {
    /// Whether an entry is kept, linked and permitted.
    Entry(EntryId),
    Founding(Root),
    /// Whether a list, or a lender's vote, names a key under a root.
    Key(Root, PublicKey),
    /// Whether a statement under a root names a node itself.
    Node(Root, NodeId),
    Acceptances(EntryId),
    /// Whether a voter accepts the proof in an entry.
    Proof(EntryId),
}

/// A session, by the root it is stated under and the hash of its terms.
type Terms = (Root, Digest);

/// What a newly linked entry does to the shape of its chain.
#[derive(Clone, Copy)]
enum Reshaped {
    Nothing,
    /// It is the second entry with its number, at or past an earlier fork.
    /// The first is a twin now.
    Twinned,
    /// It forks its chain at its number. The entries from there to before
    /// the earlier fork, if there was one, are past a fork now.
    Forked {
        was: Option<Sequence>,
    },
}

/// The kept set, what is linked and permitted, and indexes over both.
#[derive(Default)]
struct Facts {
    kept: BTreeMap<EntryId, Kept>,
    linked: BTreeSet<EntryId>,
    /// The linked entries of each chain by number. A number with two is a
    /// fork.
    lines: BTreeMap<ChainId, BTreeMap<Sequence, BTreeSet<EntryId>>>,
    /// The lowest forked number of each forked chain.
    forks: BTreeMap<ChainId, Sequence>,
    /// The linked entries whose signer is named.
    in_chain: BTreeSet<EntryId>,
    /// The entry of each chain with the highest number that is in it.
    tops: BTreeMap<ChainId, ChainHead>,
    /// The chains under each root whose key is named there.
    named_chains: BTreeMap<Root, BTreeSet<ChainId>>,
    /// The entries in the chain of a key under a root that this node cannot
    /// read.
    hidden: BTreeMap<(Root, PublicKey), BTreeSet<(Sequence, EntryId)>>,
    permitted: BTreeSet<EntryId>,
    /// The founding of each root.
    roots: BTreeMap<Root, EntryId>,
    keys: BTreeSet<(Root, PublicKey)>,
    nodes: BTreeSet<(Root, NodeId)>,
    /// The roots where a grant or a login names a principal.
    naming: BTreeMap<PrincipalId, BTreeSet<Root>>,
    /// The grants a principal holds under a root.
    grants: BTreeMap<(Root, PrincipalId), BTreeSet<EntryId>>,
    acceptances: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The sessions that reach a root, whoever owns it.
    reaching: BTreeMap<Root, BTreeSet<EntryId>>,
    /// The keys of a person's sessions under an owner, the owner first.
    session_keys: BTreeMap<(PrincipalId, PrincipalId), BTreeSet<PublicKey>>,
    /// The sessions of a key, whoever owns the root they are stated under.
    keyed: BTreeMap<PublicKey, BTreeSet<EntryId>>,
    /// The acceptances of the proof in an entry.
    proofs: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The session each statement of one states.
    terms: BTreeMap<EntryId, Terms>,
    /// The statements of each session.
    stating: BTreeMap<Terms, BTreeSet<EntryId>>,
    /// The sessions that rest on a statement.
    sessions_on: BTreeMap<EntryId, BTreeSet<Terms>>,
    /// The keys with a fork in any chain.
    forked_keys: BTreeSet<PublicKey>,
    /// What an owner stated of how people sign in.
    sign_ins: BTreeMap<PrincipalId, BTreeSet<EntryId>>,
    removals: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The removals of a statement in any state, those that wait among them.
    said_removals: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The receipts that name a head for a chain, by the head's number.
    receipts: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// The receipts in a signer's chain that name a head for a chain, by
    /// their number in the signer's chain.
    signed: BTreeMap<(ChainId, ChainId), BTreeMap<Sequence, BTreeSet<EntryId>>>,
    /// The questions asked since tracing began, while it is on.
    asked: RefCell<Vec<Asked>>,
    tracing: Cell<bool>,
}

impl Facts {
    fn ask(&self, asked: Asked) {
        if self.tracing.get() {
            self.asked.borrow_mut().push(asked);
        }
    }

    /// The answer `question` gives, with every question it asked in turn.
    fn trace<T>(&self, question: impl FnOnce(&Self) -> T) -> (T, Vec<Asked>) {
        self.asked.borrow_mut().clear();
        self.tracing.set(true);
        let answer = question(self);
        self.tracing.set(false);
        (answer, std::mem::take(&mut *self.asked.borrow_mut()))
    }

    /// Takes a newly linked entry into its chain's line.
    fn link(&mut self, id: EntryId) -> Reshaped {
        let Some(kept) = self.kept.get(&id) else {
            return Reshaped::Nothing;
        };
        self.linked.insert(id);
        let at = self
            .lines
            .entry(kept.chain)
            .or_default()
            .entry(kept.number)
            .or_default();
        at.insert(id);
        let was = self.forks.get(&kept.chain).copied();
        if at.len() != 2 {
            // Alone, or one more branch of a fork that is known.
            Reshaped::Nothing
        } else if was.is_none_or(|was| kept.number < was) {
            self.forks.insert(kept.chain, kept.number);
            self.forked_keys.insert(kept.key);
            Reshaped::Forked { was }
        } else {
            Reshaped::Twinned
        }
    }

    /// Notes that a linked entry is in its chain.
    fn place(&mut self, id: EntryId) {
        let Some(kept) = self.kept.get(&id) else {
            return;
        };
        if !self.in_chain.insert(id) {
            return;
        }
        let head = kept.head();
        self.tops
            .entry(kept.chain)
            .and_modify(|top| {
                if top.number < head.number {
                    *top = head;
                }
            })
            .or_insert(head);
        if self.is_named(&kept.root, &kept.key) {
            self.named_chains
                .entry(kept.root)
                .or_default()
                .insert(kept.chain);
        }
        if kept.is_hidden() {
            self.hidden
                .entry((kept.root, kept.key))
                .or_default()
                .insert((kept.number, id));
        }
    }

    /// Notes that content is about to take the place of a header.
    fn uncover(&mut self, id: &EntryId) {
        let Some(kept) = self.kept.get(id) else {
            return;
        };
        if let Some(hidden) = self.hidden.get_mut(&(kept.root, kept.key)) {
            hidden.remove(&(kept.number, *id));
        }
    }

    fn name_key(&mut self, root: Root, key: PublicKey, changed: &mut Vec<Asked>) {
        if self.keys.insert((root, key)) {
            changed.push(Asked::Key(root, key));
            // A lender's statements were in the chain before its name was.
            let chain = ChainId::of(&key, &root);
            if self.tops.contains_key(&chain) {
                self.named_chains.entry(root).or_default().insert(chain);
            }
        }
    }

    fn name_list(&mut self, root: Root, id: &PrincipalId, voters: bool, changed: &mut Vec<Asked>) {
        let keys: Vec<PublicKey> = super::principal(self, id)
            .into_iter()
            .flat_map(|founding| founding.nodes.members())
            .filter(|member| !voters || member.roles.votes())
            .map(|member| member.key)
            .collect();
        for key in keys {
            self.name_key(root, key, changed);
        }
    }

    fn name_node(&mut self, root: Root, node: NodeId, changed: &mut Vec<Asked>) {
        if self.nodes.insert((root, node)) {
            changed.push(Asked::Node(root, node));
        }
    }

    /// Takes a newly permitted entry into the indexes. Returns the questions
    /// whose answer changed.
    fn permit(&mut self, id: EntryId) -> Vec<Asked> {
        self.permitted.insert(id);
        let mut changed = vec![Asked::Entry(id)];
        let Some(kept) = self.kept.get(&id) else {
            return changed;
        };
        let (root, chain, number, founds) = (kept.root, kept.chain, kept.number, kept.founds);
        if let Some(root) = founds {
            self.roots.insert(root, id);
            changed.push(Asked::Founding(root));
        }
        let Body::Read(content) = &kept.body else {
            return changed;
        };
        match content {
            Content::FoundPrincipal(FoundPrincipal { .. }) => {
                if let Some(Root::Principal(principal)) = founds {
                    let mut under = self.naming.get(&principal).cloned().unwrap_or_default();
                    under.insert(root);
                    for root in under {
                        self.name_list(root, &principal, false, &mut changed);
                    }
                }
            }
            Content::FoundThing(founding) => {
                let owner = founding.owner;
                self.name_list(root, &owner, false, &mut changed);
                for session in Self::listed(self.reaching.get(&root)) {
                    self.name_session(root, &session, &mut changed);
                }
            }
            Content::Receipt(receipt) => {
                for head in receipt.heads() {
                    self.receipts
                        .entry(head.chain)
                        .or_default()
                        .insert((head.number, id));
                    self.signed
                        .entry((chain, head.chain))
                        .or_default()
                        .entry(number)
                        .or_default()
                        .insert(id);
                }
            }
            Content::Statement(statement) => {
                let statement = statement.clone();
                self.permit_statement(id, root, &statement, &mut changed);
            }
            Content::Through(through) => {
                let statement = through.statement.clone();
                self.permit_statement(id, root, &statement, &mut changed);
            }
            Content::Change(_) | Content::ChangeNodes(_) => {}
        }
        changed
    }

    fn permit_statement(
        &mut self,
        id: EntryId,
        root: Root,
        statement: &Statement,
        changed: &mut Vec<Asked>,
    ) {
        match statement {
            Statement::Grant(Grant { holder, .. }) => match holder {
                Holder::Node(node) => self.name_node(root, *node, changed),
                Holder::Principal(holder) => {
                    self.grants.entry((root, *holder)).or_default().insert(id);
                    self.name_principal(root, *holder, changed);
                }
            },
            Statement::ActsFor(acts) => self.name_node(root, acts.node, changed),
            Statement::LendingAccepted(accepted) => {
                self.acceptances
                    .entry(accepted.lending)
                    .or_default()
                    .insert(id);
                changed.push(Asked::Acceptances(accepted.lending));
                if let Some(Statement::Lending(lending)) =
                    self.kept.get(&accepted.lending).and_then(Kept::statement)
                {
                    let (node, lender) = (lending.node, lending.lender);
                    self.name_node(root, node, changed);
                    self.name_list(root, &lender, true, changed);
                }
            }
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                self.removals.entry(removed).or_default().insert(id);
            }
            // A lending names nobody until the borrower accepts it.
            Statement::Lending(_) | Statement::NodeKey(_) => {}
            // NOTE(ts): a person may end their sessions from a node of their
            // own, so a holder of its header alone must know whose it is.
            Statement::Login(login) => {
                self.sign_in_by(root, id);
                self.name_principal(root, login.principal, changed);
            }
            Statement::IssuerKeys(_) => self.sign_in_by(root, id),
            Statement::SignInPage(page) => {
                self.sign_in_by(root, id);
                self.name_node(root, page.node, changed);
            }
            Statement::Session(session) => self.permit_session(id, root, session, changed),
            Statement::ProofAccepted(accepted) => {
                self.proofs.entry(accepted.entry).or_default().insert(id);
                changed.push(Asked::Proof(accepted.entry));
            }
        }
    }

    /// Names the nodes of a principal, now or once its founding arrives.
    fn name_principal(&mut self, root: Root, id: PrincipalId, changed: &mut Vec<Asked>) {
        self.naming.entry(id).or_default().insert(root);
        self.name_list(root, &id, false, changed);
    }

    fn sign_in_by(&mut self, root: Root, id: EntryId) {
        if let Root::Principal(owner) = root {
            self.sign_ins.entry(owner).or_default().insert(id);
        }
    }

    fn permit_session(
        &mut self,
        id: EntryId,
        root: Root,
        session: &Session,
        changed: &mut Vec<Asked>,
    ) {
        if let (Root::Principal(owner), Some(person)) = (root, session::person_of(self, session)) {
            self.session_keys
                .entry((owner, person))
                .or_default()
                .insert(session.terms.key);
        }
        self.keyed.entry(session.terms.key).or_default().insert(id);
        let terms = (root, session.terms.nonce());
        self.terms.insert(id, terms);
        self.stating.entry(terms).or_default().insert(id);
        for on in session::rests_on(id, session) {
            self.sessions_on.entry(on).or_default().insert(terms);
        }
        self.name_key(root, session.terms.key, changed);
        for right in session.terms.rights() {
            self.reaching.entry(right.root).or_default().insert(id);
            self.name_session(right.root, &id, changed);
        }
    }

    /// Names the key of a session under a root it reaches, once the root's
    /// owner is known to be the one the session is under. Else a stranger
    /// could name keys under what it does not own.
    fn name_session(&mut self, root: Root, id: &EntryId, changed: &mut Vec<Asked>) {
        if let Some((began, Statement::Session(session))) = self
            .kept
            .get(id)
            .and_then(|kept| Some((kept, kept.statement()?)))
            && owner(self, &root).is_ok_and(|owner| began.root == Root::Principal(owner.id))
        {
            let key = session.terms.key;
            self.name_key(root, key, changed);
        }
    }

    fn listed<T: Copy>(set: Option<&BTreeSet<T>>) -> Vec<T> {
        set.into_iter().flatten().copied().collect()
    }
}

impl View for Facts {
    fn kept(&self, id: &EntryId) -> Option<&Kept> {
        self.ask(Asked::Entry(*id));
        self.kept.get(id)
    }

    fn is_linked(&self, id: &EntryId) -> bool {
        self.ask(Asked::Entry(*id));
        self.linked.contains(id)
    }

    fn fork_point(&self, chain: &ChainId) -> Option<Sequence> {
        self.forks.get(chain).copied()
    }

    fn has_twin(&self, kept: &Kept) -> bool {
        self.lines
            .get(&kept.chain)
            .and_then(|line| line.get(&kept.number))
            .is_some_and(|at| at.iter().any(|other| *other != kept.id))
    }

    fn is_permitted(&self, id: &EntryId) -> bool {
        self.ask(Asked::Entry(*id));
        self.permitted.contains(id)
    }

    fn founding(&self, root: &Root) -> Option<&Kept> {
        self.ask(Asked::Founding(*root));
        self.kept.get(self.roots.get(root)?)
    }

    fn is_named(&self, root: &Root, key: &PublicKey) -> bool {
        self.ask(Asked::Key(*root, *key));
        if self.keys.contains(&(*root, *key)) {
            return true;
        }
        let node = NodeId::of_first_key(key);
        self.ask(Asked::Node(*root, node));
        self.nodes.contains(&(*root, node))
    }

    fn acceptances_of(&self, lending: &EntryId) -> Vec<EntryId> {
        self.ask(Asked::Acceptances(*lending));
        Self::listed(self.acceptances.get(lending))
    }

    fn removals_of(&self, statement: &EntryId) -> Vec<EntryId> {
        Self::listed(self.removals.get(statement))
    }

    fn removals_said(&self, statement: &EntryId) -> Vec<EntryId> {
        Self::listed(self.said_removals.get(statement))
    }

    fn counted_head(&self, signer: &ChainId, chain: &ChainId) -> Option<ChainHead> {
        let receipts = self.signed.get(&(*signer, *chain))?;
        let (_, latest) = match self.forks.get(signer) {
            Some(fork) => receipts.range(..*fork).next_back()?,
            None => receipts.iter().next_back()?,
        };
        let receipt = self.kept.get(latest.first()?)?.receipt()?;
        receipt
            .heads()
            .iter()
            .find(|head| head.chain == *chain)
            .copied()
    }

    fn receipts_from(&self, chain: &ChainId, number: Sequence) -> Vec<EntryId> {
        self.receipts
            .get(chain)
            .into_iter()
            .flatten()
            .rev()
            .take_while(|(head, _)| *head >= number)
            .map(|(_, id)| *id)
            .collect()
    }

    fn proofs_accepted(&self, entry: &EntryId) -> Vec<EntryId> {
        self.ask(Asked::Proof(*entry));
        Self::listed(self.proofs.get(entry))
    }

    fn same_session(&self, session: &EntryId) -> Vec<EntryId> {
        let stating = self
            .terms
            .get(session)
            .and_then(|terms| self.stating.get(terms));
        Self::listed(stating)
    }

    fn is_key_forked(&self, key: &PublicKey) -> bool {
        self.forked_keys.contains(key)
    }

    fn session_keys(&self, owner: &PrincipalId, person: &PrincipalId) -> Vec<PublicKey> {
        Self::listed(self.session_keys.get(&(*owner, *person)))
    }

    fn receipts_by(&self, signer: &ChainId, chain: &ChainId, number: Sequence) -> Vec<EntryId> {
        self.signed
            .get(&(*signer, *chain))
            .into_iter()
            // The latest first, since it is the likeliest to have seen more.
            .flat_map(|receipts| receipts.range(..=number).rev())
            .flat_map(|(_, ids)| ids)
            .copied()
            .collect()
    }

    fn hidden_in(&self, root: &Root, key: &PublicKey) -> Option<EntryId> {
        let hidden = self.hidden.get(&(*root, *key))?;
        hidden.first().map(|(_, id)| *id)
    }
}

/// Which entries to judge again when the standing of one may have changed.
#[derive(Default)]
struct Dependents {
    /// The changes that name a statement.
    users: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The changes made in a session, by the session and by its key.
    in_session: BTreeMap<Terms, BTreeSet<EntryId>>,
    by_session_key: BTreeMap<PublicKey, BTreeSet<EntryId>>,
    /// The receipts and removals that name an entry as a head.
    naming: BTreeMap<EntryId, BTreeSet<EntryId>>,
    /// The entries of a chain whose judgment read the receipts naming it.
    dated: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// Those of them that one more receipt can change.
    undecided: BTreeMap<ChainId, BTreeSet<(Sequence, EntryId)>>,
    /// The entries whose judgment asked what a signer had seen of a chain,
    /// by the signer's chain and that one, with the number it asked up to.
    seen: BTreeMap<(ChainId, ChainId), BTreeSet<(Sequence, EntryId)>>,
    /// The entries whose judgment read the clock, by the moment at which
    /// their answer can change.
    wakes: BTreeMap<u64, BTreeSet<EntryId>>,
}

pub struct Engine {
    facts: Facts,
    openings: BTreeMap<ChainId, (PublicKey, Root)>,
    judged: BTreeMap<EntryId, Judged>,
    now: WallTime,
    /// The entries that are not permitted, by a question they asked.
    waits: BTreeMap<Asked, BTreeSet<EntryId>>,
    waiting: BTreeMap<EntryId, Vec<Asked>>,
    dependents: Dependents,
    judgments: u64,
}

/// An id no entry has, short of a hash that is all zeros.
const NO_ENTRY: &str =
    "entry-blake3:0000000000000000000000000000000000000000000000000000000000000000";

/// The shelf of each entry that an arrival or the clock put on a new one.
pub type Moves = Vec<(EntryId, Shelf)>;

/// The shelf each touched entry lay on before, `None` for a new one.
type Before = BTreeMap<EntryId, Option<Shelf>>;

/// What an arrival made new, in the order it did.
#[derive(Default)]
struct Fresh {
    linked: Vec<(EntryId, Reshaped)>,
    /// The headers that are in their chain now.
    withheld: Vec<EntryId>,
    permitted: Vec<EntryId>,
}

impl Engine {
    pub(crate) fn new(now: WallTime) -> Self {
        Self {
            facts: Facts::default(),
            openings: BTreeMap::new(),
            judged: BTreeMap::new(),
            now,
            waits: BTreeMap::new(),
            waiting: BTreeMap::new(),
            dependents: Dependents::default(),
            judgments: 0,
        }
    }

    /// The key and the root of a chain, from its first entry.
    pub(crate) fn opening(&self, chain: &ChainId) -> Option<(PublicKey, Root)> {
        self.openings.get(chain).copied()
    }

    pub(crate) fn kept(&self, id: &EntryId) -> Option<&Kept> {
        self.facts.kept.get(id)
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = &EntryId> {
        self.facts.kept.keys()
    }

    pub(crate) fn standing(&self, id: &EntryId) -> Option<Standing> {
        let kept = self.facts.kept.get(id)?;
        Some(answer(&self.facts, kept, self.judged.get(id)?))
    }

    /// How many times an entry was tried or judged, since the engine was
    /// made. Tests measure the cost of an arrival by it.
    pub(crate) const fn judgments(&self) -> u64 {
        self.judgments
    }

    pub(crate) fn owner(&self, root: &Root) -> Result<Owner<'_>, Awaiting> {
        owner(&self.facts, root)
    }

    pub(crate) fn principal(&self, id: &PrincipalId) -> Option<&FoundPrincipal> {
        super::principal(&self.facts, id)
    }

    pub(crate) fn fork_point(&self, chain: &ChainId) -> Option<Sequence> {
        self.facts.fork_point(chain)
    }

    /// Whether the founding of `root` is permitted.
    pub(crate) fn holds_founding(&self, root: &Root) -> bool {
        self.facts.roots.contains_key(root)
    }

    /// Whether a chain of `key` that something permitted names has a fork.
    pub(crate) fn is_frozen(&self, key: &PublicKey) -> bool {
        self.facts.forks.keys().any(|chain| {
            self.facts.tops.contains_key(chain)
                && self.openings.get(chain).is_some_and(|(of, _)| of == key)
        })
    }

    /// The entry with the highest number that is in `chain`.
    pub(crate) fn tip(&self, chain: &ChainId) -> Option<ChainHead> {
        self.facts.tops.get(chain).copied()
    }

    /// The linked entry of `chain` with the highest number, whether or not
    /// anything names its signer. The next entry of the node's own chain
    /// follows it.
    pub(crate) fn last(&self, chain: &ChainId) -> Option<ChainHead> {
        let (_, at) = self.facts.lines.get(chain)?.last_key_value()?;
        Some(self.facts.kept.get(at.first()?)?.head())
    }

    /// The chains under `root` whose key something permitted names, and that
    /// have an entry. A lender's offer alone does not list its chain.
    pub(crate) fn chains_under(&self, root: &Root) -> Vec<ChainId> {
        Facts::listed(self.facts.named_chains.get(root))
    }

    pub(crate) fn counted_head(&self, signer: &ChainId, chain: &ChainId) -> Option<ChainHead> {
        self.facts.counted_head(signer, chain)
    }

    /// The last entry of `chain`, up to `head`, that the signer of the chain
    /// `own` may confirm: it is `head`, or lies before the first entry past
    /// an end of its session.
    ///
    /// NOTE(ts): an end lies under the owner's root and the writes under
    /// others, so nobody can read from a receipt which its signer heard of
    /// first. The signer knows, and confirms nothing past an end.
    pub(crate) fn before_an_end(
        &self,
        own: &ChainId,
        chain: &ChainId,
        head: ChainHead,
    ) -> Option<ChainHead> {
        let (key, _) = self.openings.get(chain)?;
        let mut last = self.counted_head(own, chain);
        let Some(sessions) = self
            .facts
            .keyed
            .get(key)
            .filter(|_| last.is_none_or(|last| last.number < head.number))
        else {
            return Some(head);
        };
        let after = last.map_or(Bound::Unbounded, |last| Bound::Excluded(last.number));
        let line = self.facts.lines.get(chain)?;
        for (_, at) in line.range((after, Bound::Included(head.number))) {
            let kept = self.facts.kept.get(at.first()?)?;
            if session::is_past_an_end(&self.facts, kept, sessions) {
                break;
            }
            last = Some(kept.head());
        }
        last
    }

    /// The grant that `key` names when it writes one more change of `ty` and
    /// `subject` under `root` for `holder`: of those that allow the write,
    /// the one that ends last. When none does, one that covers it, so the
    /// refusal says why. `None` when no grant covers it.
    pub(crate) fn grant_for(
        &self,
        root: &Root,
        holder: &PrincipalId,
        key: &PublicKey,
        ty: &TypeName,
        subject: &Subject,
    ) -> Option<EntryId> {
        let next = self.next(key, root)?;
        self.facts
            .grants
            .get(&(*root, *holder))
            .into_iter()
            .flatten()
            .filter_map(|id| match self.facts.kept.get(id)?.statement()? {
                Statement::Grant(grant) if grant.allows(Access::Write, ty, subject) => {
                    let force = under(&self.facts, &next, id, self.now, &mut Reads::default());
                    let allows = force.lapse.is_none();
                    let end = grant.not_after.map_or(u64::MAX, |end| end.0);
                    Some((allows, end, Reverse(*id)))
                }
                _ => None,
            })
            .max()
            .map(|(_, _, Reverse(id))| id)
    }

    /// The next entry of the chain of `key` under `root`. Nothing holds it,
    /// so its id is of no entry, and its content is not known.
    fn next(&self, key: &PublicKey, root: &Root) -> Option<Kept> {
        let chain = ChainId::of(key, root);
        let after = self.last(&chain);
        Some(Kept {
            id: EntryId::parse(NO_ENTRY).ok()?,
            chain,
            number: after.map_or(Some(Sequence::FIRST), |head| head.number.next())?,
            key: *key,
            root: *root,
            rules: myko_entry::RuleSet::CURRENT,
            before: after.map(|head| head.entry),
            founds: None,
            body: Body::Withheld,
        })
    }

    /// The session `id` and its person, while it holds at `now`.
    pub(crate) fn session(&self, id: &EntryId, now: WallTime) -> Option<(&Session, PrincipalId)> {
        let Statement::Session(session) = self.facts.kept.get(id)?.statement()? else {
            return None;
        };
        session::holds_now(&self.facts, id, now)
            .then(|| Some((session, session::person_of(&self.facts, session)?)))?
    }

    /// Whether this node, as a voter, accepts the proof in the entry `id` at
    /// `now`, and the root the entry is under.
    pub(crate) fn acceptable(&self, id: &EntryId, now: WallTime) -> Result<Root, Verdict> {
        let kept = self
            .facts
            .kept
            .get(id)
            .ok_or(Verdict::Pending(Awaiting::Statement(*id)))?;
        let owner = owner(&self.facts, &kept.root).map_err(Verdict::Pending)?;
        let pages = self.sign_ins(&owner.id);
        let serves_sessions = |node: &NodeId| {
            pages.iter().any(|(_, statement)| {
                matches!(statement, Statement::SignInPage(page)
                    if page.node == *node
                        && matches!(page.signs_in_for, SignsInFor::Sessions { .. }))
            })
        };
        session::acceptable(&self.facts, kept, serves_sessions, now).map(|()| kept.root)
    }

    /// The entries that a voter accepted on a person's proof, each with what
    /// was withdrawn since of what the proof and its session rest on.
    pub(crate) fn accepted_on_withdrawn(&self) -> Vec<(EntryId, Vec<EntryId>)> {
        self.facts
            .proofs
            .keys()
            .filter_map(|id| {
                let kept = self
                    .facts
                    .kept
                    .get(id)
                    .filter(|_| self.facts.permitted.contains(id))?;
                let withdrawn = session::withdrawn_since(&self.facts, kept);
                (!withdrawn.is_empty()).then_some((*id, withdrawn))
            })
            .collect()
    }

    /// Whether `chain` is of a key that forked any of its chains and signed
    /// something in a session.
    ///
    // NOTE(ts): the terms of a session name any key, with no word of its
    // holder. So it is what a key signed that counts, or anybody who signs in
    // could name the key of a voter that was once copied.
    pub(crate) fn is_session_forked(&self, chain: &ChainId) -> bool {
        self.openings.get(chain).is_some_and(|(key, _)| {
            self.facts.is_key_forked(key) && self.dependents.by_session_key.contains_key(key)
        })
    }

    /// The pages, logins and provider's keys that `owner` stated and did not
    /// withdraw.
    pub(crate) fn sign_ins(&self, owner: &PrincipalId) -> Vec<(EntryId, &Statement)> {
        self.facts
            .sign_ins
            .get(owner)
            .into_iter()
            .flatten()
            .filter(|id| session::is_current(&self.facts, id))
            .filter_map(|id| Some((*id, self.facts.kept.get(id)?.statement()?)))
            .collect()
    }

    /// How `kept` would stand if it arrived now. Nothing changes.
    pub(crate) fn would(&self, kept: &Kept) -> Standing {
        answer(&self.facts, kept, &judge(&self.facts, kept, self.now))
    }

    /// The lowest number of `chain` at which an entry is linked and held as a
    /// header alone.
    pub(crate) fn first_withheld(&self, chain: &ChainId) -> Option<Sequence> {
        let line = self.facts.lines.get(chain)?;
        let withheld = |id| self.facts.kept.get(id).is_some_and(|kept| !kept.is_full());
        line.iter()
            .find(|(_, at)| at.iter().any(withheld))
            .map(|(number, _)| *number)
    }

    /// Takes one entry into the kept set, or its content when the node held
    /// its header alone.
    pub(crate) fn arrive(&mut self, kept: Kept) -> Moves {
        let id = kept.id;
        self.openings.extend(kept.openings());
        self.facts.uncover(&id);
        // The entry is placed again, now with what it says.
        self.facts.in_chain.remove(&id);
        if let Some(removed) = kept.removes() {
            let said = &mut self.facts.said_removals;
            said.entry(removed).or_default().insert(id);
        }
        self.facts.kept.insert(id, kept);
        let mut queue = self.woken(&[Asked::Entry(id)]);
        queue.push(id);
        self.settle(queue)
    }

    /// Moves the clock, and judges again what read it across a moment at
    /// which its answer can change. The clock may move either way.
    pub(crate) fn tick(&mut self, now: WallTime) -> Moves {
        if now == self.now {
            return Vec::new();
        }
        let (low, high) = (now.0.min(self.now.0), now.0.max(self.now.0));
        self.now = now;
        let due: BTreeSet<EntryId> = self
            .dependents
            .wakes
            .range((Bound::Excluded(low), Bound::Included(high)))
            .flat_map(|(_, ids)| ids)
            .copied()
            .collect();
        let mut before = Before::new();
        for id in due {
            self.rejudge(id, &mut before);
        }
        self.moves(before)
    }

    fn moves(&self, before: Before) -> Moves {
        before
            .into_iter()
            .filter_map(|(id, before)| {
                let now = self.judged.get(&id)?.standing.shelf();
                (before != Some(now)).then_some((id, now))
            })
            .collect()
    }

    /// The entries that wait for an answer to one of `changed`.
    fn woken(&self, changed: &[Asked]) -> Vec<EntryId> {
        changed
            .iter()
            .filter_map(|asked| self.waits.get(asked))
            .flatten()
            .copied()
            .collect()
    }

    /// Tries `queue` until nothing more is linked, named or permitted, then
    /// judges again what the entries that are new so can change.
    fn settle(&mut self, mut queue: Vec<EntryId>) -> Moves {
        let mut before = Before::new();
        let mut fresh = Fresh::default();
        while let Some(id) = queue.pop() {
            if !self.facts.permitted.contains(&id) {
                let changed = self.attempt(id, &mut fresh, &mut before);
                queue.extend(self.woken(&changed));
            }
        }
        let mut dirty = BTreeSet::new();
        for id in &fresh.permitted {
            self.register(id);
        }
        for (id, reshaped) in &fresh.linked {
            self.mark_linked(id, *reshaped, &mut dirty);
        }
        dirty.extend(fresh.withheld);
        for id in &fresh.permitted {
            self.mark_permitted(id, &mut dirty);
        }
        for id in dirty {
            self.rejudge(id, &mut before);
        }
        self.moves(before)
    }

    /// Tries one entry that is not permitted. Returns the questions whose
    /// answer it changed.
    fn attempt(&mut self, id: EntryId, fresh: &mut Fresh, before: &mut Before) -> Vec<Asked> {
        let Some(kept) = self.facts.kept.get(&id) else {
            return Vec::new();
        };
        self.judgments = self.judgments.saturating_add(1);
        let mut changed = Vec::new();
        if !self.facts.linked.contains(&id) {
            let (linked, asked) = self
                .facts
                .trace(|facts| link(facts, kept).map_err(|verdict| unlinked(facts, kept, verdict)));
            if let Err(verdict) = linked {
                self.wait(id, asked);
                self.set(id, Judged::of(false, verdict), before);
                return changed;
            }
            let reshaped = self.facts.link(id);
            fresh.linked.push((id, reshaped));
            changed.push(Asked::Entry(id));
        }
        let Some(kept) = self.facts.kept.get(&id) else {
            return changed;
        };
        let (admission, asked) = self.facts.trace(|facts| admit(facts, kept));
        match admission {
            Admission::Permitted => {
                self.wait(id, Vec::new());
                self.facts.place(id);
                changed.extend(self.facts.permit(id));
                fresh.permitted.push(id);
            }
            Admission::Not(Verdict::Withheld) => {
                self.wait(id, Vec::new());
                self.facts.place(id);
                fresh.withheld.push(id);
            }
            Admission::Not(verdict) => {
                self.wait(id, asked);
                self.facts.place(id);
                self.set(id, Judged::of(true, verdict), before);
            }
            Admission::Unnamed(verdict) => {
                self.wait(id, asked);
                self.set(id, Judged::of(false, verdict), before);
            }
        }
        changed
    }

    /// Has `id` wait for the questions in `asked` and for no other.
    fn wait(&mut self, id: EntryId, asked: Vec<Asked>) {
        for asked in self.waiting.remove(&id).into_iter().flatten() {
            if let Some(waiting) = self.waits.get_mut(&asked) {
                waiting.remove(&id);
                if waiting.is_empty() {
                    self.waits.remove(&asked);
                }
            }
        }
        if asked.is_empty() {
            return;
        }
        for asked in &asked {
            self.waits.entry(*asked).or_default().insert(id);
        }
        self.waiting.insert(id, asked);
    }

    /// Lists a newly permitted entry under the statement it names, or under
    /// the heads it names.
    fn register(&mut self, id: &EntryId) {
        let Some(kept) = self.facts.kept.get(id) else {
            return;
        };
        let heads = match (&kept.body, kept.statement()) {
            (Body::Read(Content::Change(change)), _) => {
                let named = match &change.by {
                    ActsBy::Designation(_) => None,
                    ActsBy::Statement(named) | ActsBy::Grant { grant: named, .. } => Some(*named),
                    ActsBy::Session { session, grant, .. } => {
                        if let Some(terms) = self.facts.terms.get(session) {
                            let written = &mut self.dependents.in_session;
                            written.entry(*terms).or_default().insert(*id);
                        }
                        let signed = &mut self.dependents.by_session_key;
                        signed.entry(kept.key).or_default().insert(*id);
                        *grant
                    }
                };
                if let Some(named) = named {
                    self.dependents.users.entry(named).or_default().insert(*id);
                }
                return;
            }
            (Body::Read(Content::Receipt(receipt)), _) => receipt.heads(),
            (_, Some(Statement::Removal(removal))) => removal.last(),
            _ => return,
        };
        for head in heads {
            self.dependents
                .naming
                .entry(head.entry)
                .or_default()
                .insert(*id);
        }
    }

    /// Marks what a newly linked entry can change.
    fn mark_linked(&self, id: &EntryId, reshaped: Reshaped, dirty: &mut BTreeSet<EntryId>) {
        let Some(kept) = self.facts.kept.get(id) else {
            return;
        };
        // NOTE(ts): every entry from a new fork up to an earlier one may now
        // need cover, and a receipt among them stops counting toward any.
        // Those past the earlier fork needed it before. So a key that signs
        // many entries with one number costs no more for the last of them.
        let line = self.facts.lines.get(&kept.chain);
        let newly_past = match reshaped {
            Reshaped::Nothing => None,
            Reshaped::Twinned => line.map(|line| line.range(kept.number..=kept.number)),
            Reshaped::Forked { was: Some(was) } => line.map(|line| line.range(kept.number..was)),
            Reshaped::Forked { was: None } => line.map(|line| line.range(kept.number..)),
        };
        for other in newly_past.into_iter().flatten().flat_map(|(_, at)| at) {
            self.mark(*other, dirty);
        }
        // NOTE(ts): a fork ends the sessions of its key under every root.
        if matches!(reshaped, Reshaped::Forked { was: None }) {
            let signed = self.dependents.by_session_key.get(&kept.key);
            for write in signed.into_iter().flatten() {
                self.mark(*write, dirty);
            }
        }
        // NOTE(ts): a receipt or a removal that named this entry before it
        // was linked reaches it only now.
        for naming in self.dependents.naming.get(id).into_iter().flatten() {
            self.mark_reached(naming, dirty);
        }
    }

    /// Marks what a newly permitted entry can change.
    fn mark_permitted(&self, id: &EntryId, dirty: &mut BTreeSet<EntryId>) {
        dirty.insert(*id);
        self.mark_reached(id, dirty);
    }

    /// Marks what may change when an entry counts for the first time, or
    /// reaches further than it did. A receipt then only adds to what receipts
    /// say of an entry's time, so an entry whose time is settled stays out.
    /// It takes something back only when it shows that its signer had seen a
    /// removal before a receipt that is held already.
    fn mark_reached(&self, id: &EntryId, dirty: &mut BTreeSet<EntryId>) {
        let Some(receipt) = self.facts.kept.get(id).and_then(Kept::receipt) else {
            for dependent in self.resting_on(id) {
                self.mark(dependent, dirty);
            }
            return;
        };
        let signed = self
            .facts
            .kept
            .get(id)
            .map(|kept| (kept.chain, kept.number));
        for head in receipt.heads() {
            if let Some((signer, number)) = signed
                && let Some(asked) = self.dependents.seen.get(&(signer, head.chain))
            {
                dirty.extend(
                    asked
                        .iter()
                        .rev()
                        .take_while(|(up_to, _)| *up_to >= number)
                        .map(|(_, id)| *id),
                );
            }
            for past in self.past_fork(&head.chain) {
                self.mark(past, dirty);
            }
            let undecided = self
                .dependents
                .undecided
                .get(&head.chain)
                .into_iter()
                .flatten()
                .take_while(|(number, _)| *number <= head.number)
                .map(|(_, id)| id)
                .filter(|id| {
                    self.judged.get(*id).is_none_or(|judged| {
                        !matches!(judged.reads.dating, Dating::Late(end) if receipt.time > end)
                    })
                });
            dirty.extend(undecided);
        }
    }

    /// The entries of a chain that need cover: those from its fork up, and
    /// all of them where a session's key forked any of its chains.
    fn past_fork(&self, chain: &ChainId) -> Vec<EntryId> {
        let from = if self.is_session_forked(chain) {
            Some(Sequence::FIRST)
        } else {
            self.facts.forks.get(chain).copied()
        };
        match (from, self.facts.lines.get(chain)) {
            (Some(from), Some(line)) => {
                line.range(from..).flat_map(|(_, at)| at).copied().collect()
            }
            _ => Vec::new(),
        }
    }

    /// Marks an entry and everything whose standing rests on it, and on
    /// that in turn.
    fn mark(&self, id: EntryId, dirty: &mut BTreeSet<EntryId>) {
        let mut seen = BTreeSet::new();
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            if seen.insert(id) {
                dirty.insert(id);
                stack.extend(self.resting_on(&id));
            }
        }
    }

    /// The entries whose force reads whether `id` is in force, or what it
    /// says.
    fn resting_on(&self, id: &EntryId) -> Vec<EntryId> {
        if !self.facts.permitted.contains(id) {
            return Vec::new();
        }
        let Some(kept) = self.facts.kept.get(id) else {
            return Vec::new();
        };
        match (&kept.body, kept.statement()) {
            (Body::Read(Content::Receipt(receipt)), _) => {
                let mut resting = Vec::new();
                for head in receipt.heads() {
                    // The entries past the fork of a chain it names, which
                    // it may cover, and those whose time it may settle.
                    resting.extend(self.past_fork(&head.chain));
                    resting.extend(
                        self.dependents
                            .dated
                            .get(&head.chain)
                            .into_iter()
                            .flatten()
                            .map(|(_, id)| *id),
                    );
                }
                resting
            }
            (_, Some(statement)) => self.resting_on_statement(id, statement),
            _ => Vec::new(),
        }
    }

    fn resting_on_statement(&self, id: &EntryId, statement: &Statement) -> Vec<EntryId> {
        let users = |id: &EntryId| Facts::listed(self.dependents.users.get(id));
        match statement {
            Statement::Grant(_) | Statement::ActsFor(_) | Statement::Lending(_) => users(id),
            Statement::Login(_)
            | Statement::SignInPage(_)
            | Statement::IssuerKeys(_)
            | Statement::Session(_) => self.written_on(id),
            Statement::ProofAccepted(accepted) => vec![accepted.entry],
            Statement::LendingAccepted(accepted) => users(&accepted.lending),
            Statement::Removal(removal) => {
                let Removed::Statement(removed) = removal.removes;
                match self.facts.kept.get(&removed).and_then(Kept::statement) {
                    Some(Statement::LendingAccepted(accepted)) => users(&accepted.lending),
                    Some(
                        Statement::Login(_)
                        | Statement::SignInPage(_)
                        | Statement::IssuerKeys(_)
                        | Statement::Session(_),
                    ) => self.written_on(&removed),
                    _ => users(&removed),
                }
            }
            Statement::NodeKey(_) => Vec::new(),
        }
    }

    /// The changes made in every session that rests on the statement `id`.
    fn written_on(&self, id: &EntryId) -> Vec<EntryId> {
        let sessions = self.facts.sessions_on.get(id);
        sessions
            .into_iter()
            .flatten()
            .filter_map(|terms| self.dependents.in_session.get(terms))
            .flatten()
            .copied()
            .collect()
    }

    /// Judges again an entry whose force counts. The verdict of any other
    /// follows from what it waits for.
    fn rejudge(&mut self, id: EntryId, before: &mut Before) {
        self.judgments = self.judgments.saturating_add(1);
        let Some(kept) = self.facts.kept.get(&id) else {
            return;
        };
        let withheld = !kept.is_full() && self.facts.in_chain.contains(&id);
        if !withheld && !self.facts.permitted.contains(&id) {
            return;
        }
        let judged = judge_force(&self.facts, kept, self.now);
        self.set(id, judged, before);
    }

    /// Stores a judgment, and lists the entry under what the judgment read.
    fn set(&mut self, id: EntryId, judged: Judged, before: &mut Before) {
        let Some(kept) = self.facts.kept.get(&id) else {
            return;
        };
        let (chain, place) = (kept.chain, (kept.number, id));
        let old = self.judged.get(&id);
        before
            .entry(id)
            .or_insert_with(|| old.map(|old| old.standing.shelf()));
        for wake in old.into_iter().flat_map(|old| &old.reads.wakes) {
            if let Some(waking) = self.dependents.wakes.get_mut(wake) {
                waking.remove(&id);
                if waking.is_empty() {
                    self.dependents.wakes.remove(wake);
                }
            }
        }
        for wake in &judged.reads.wakes {
            self.dependents.wakes.entry(*wake).or_default().insert(id);
        }
        // NOTE(ts): an entry is never taken off this list. Listing one
        // that no longer reads receipts costs a judgment that changes
        // nothing.
        if judged.reads.dating != Dating::Unread {
            self.dependents
                .dated
                .entry(chain)
                .or_default()
                .insert(place);
        }
        for (signer, of, number) in &judged.reads.seen {
            self.dependents
                .seen
                .entry((*signer, *of))
                .or_default()
                .insert((*number, id));
        }
        if matches!(judged.reads.dating, Dating::Open | Dating::Late(_)) {
            self.dependents
                .undecided
                .entry(chain)
                .or_default()
                .insert(place);
        } else if let Some(undecided) = self.dependents.undecided.get_mut(&chain) {
            undecided.remove(&place);
        }
        self.judged.insert(id, judged);
    }
}
