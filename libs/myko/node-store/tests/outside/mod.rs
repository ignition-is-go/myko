//! A server and what other nodes send it: types of every kind, a store whose
//! disk is in memory, a peer that may write in a shared root, and a stranger
//! that signs what it likes.
#![allow(dead_code, reason = "each test file uses a part of it")]
#![allow(clippy::indexing_slicing, reason = "a test that finds nothing fails")]

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use myko::{
    command::{CommandContext, CommandHandler as _},
    entities::undo::UndoTransaction,
    item::{item_origin, registered_entity_types},
    prelude::*,
    server::{HistoryEntityKey, HistoryPage, MykoServerContext},
    wire::{MEvent, MEventType, QueryWindow},
};
use myko_entry::{
    Access, ActsBy, Authority, ChainHead, ChainId, Change, Content, Delivery, Edit, EntryId,
    FieldEdit, FieldEdits, FoundPrincipal, Grant, Group, Holder, Keypair, Link, ListVersion,
    Member, Millis, NodeId, NodeList, Opens, Payload, Place, PrincipalId, PublicKey, Roles, Root,
    RuleSet, Salt, Scope, Seen, Sequence, Signer as _, Signs, Starts, Statement, Subject, TypeName,
    Unsigned, WallTime,
};
use myko_journal::{Journal as _, MemoryJournal, Ordered};
use myko_node::{Build, Clock, Draft as NodeDraft, Entropy, Env, Identity, Node, Verdict};
use myko_node_store::{
    NodeStore, StoreOptions,
    net::{AccessChange, To},
};
use myko_server::{DurableStore as _, MykoServer};

use crate::common::{
    self,
    held::{self, Control},
    user::command,
};

pub mod plan {
    use myko::prelude::*;

    #[myko_item(securable, undoable)]
    pub struct Plan {
        pub name: String,
    }
}

pub mod step {
    use super::plan::{Plan, PlanId};
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct Step {
        #[belongs_to(Plan)]
        pub plan_id: PlanId,
        pub name: String,
    }
}

pub mod part {
    use super::step::{Step, StepId};
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct Part {
        #[belongs_to(Step)]
        pub step_id: StepId,
        pub name: String,
    }
}

/// Another root type.
pub mod board {
    use myko::prelude::*;

    #[myko_item(securable, undoable)]
    pub struct Board {
        pub name: String,
    }
}

pub mod draft {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct Draft {
        pub name: String,
    }
}

pub mod tick {
    use myko::prelude::*;

    #[myko_item(transient)]
    pub struct Tick {
        pub name: String,
    }
}

pub use draft::Draft;
pub use part::Part;
pub use plan::Plan;
pub use step::Step;

pub fn plan(id: &str, name: &str) -> Plan {
    Plan {
        id: id.into(),
        name: name.into(),
    }
}

pub fn step(id: &str, plan: &str, name: &str) -> Step {
    Step {
        id: id.into(),
        plan_id: plan.into(),
        name: name.into(),
    }
}

pub fn part(id: &str, step: &str, name: &str) -> Part {
    Part {
        id: id.into(),
        step_id: step.into(),
        name: name.into(),
    }
}

pub fn draft(id: &str, name: &str) -> Draft {
    Draft {
        id: id.into(),
        name: name.into(),
    }
}

/// The time of day. A read of the rows at a time goes by it.
struct Wall;

impl Clock for Wall {
    fn now(&self) -> WallTime {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        WallTime(u64::try_from(now.as_millis()).unwrap())
    }
}

/// Bytes that no two draws of a process share.
struct Counted;

impl Entropy for Counted {
    fn fill(&mut self, bytes: &mut [u8]) {
        static DRAWN: AtomicU64 = AtomicU64::new(1);
        for chunk in bytes.chunks_mut(8) {
            let next = DRAWN.fetch_add(1, Ordering::Relaxed);
            let next = next.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            for (byte, drawn) in chunk.iter_mut().zip(next.to_le_bytes()) {
                *byte = drawn;
            }
        }
    }
}

fn env() -> Env {
    Env {
        clock: Box::new(Wall),
        entropy: Box::new(Counted),
    }
}

/// The type of this build.
pub fn here(name: &str) -> TypeName {
    let origin = item_origin(name).unwrap();
    TypeName::new(origin.package, name, origin.major)
}

/// A node that reads every package that this binary links.
pub fn build() -> Build {
    let packages: BTreeMap<_, _> = registered_entity_types()
        .filter_map(item_origin)
        .map(|origin| (origin.package, origin.major))
        .collect();
    packages
        .into_iter()
        .fold(Build::opaque(), |build, (package, major)| {
            build.reading(package, major)
        })
}

pub const QUICK: StoreOptions = StoreOptions {
    max_pending: None,
    retry_delay: Duration::from_millis(5),
    flush_limit: Some(Duration::from_secs(60)),
    stall_limit: None,
    raise_logged_every: None,
    gap: Duration::ZERO,
};

/// Each chain with its key and its root, those under a principal first,
/// because a thing is founded for one.
pub fn chains(journal: &MemoryJournal) -> Vec<(ChainId, PublicKey, Root)> {
    let mut found: Vec<_> = journal
        .chains()
        .unwrap()
        .into_iter()
        .filter_map(|chain| {
            let first = journal.at(&chain, Sequence::FIRST).unwrap();
            let (key, root) = first.first()?.header().opening()?;
            Some((chain, key, root))
        })
        .collect();
    found.sort_by_key(|(_, _, root)| matches!(root, Root::Thing(_)));
    found
}

/// The entries of `chain`, as bytes.
fn entries_of(journal: &MemoryJournal, chain: &ChainId) -> Vec<Vec<u8>> {
    let top = journal.top(chain).unwrap().map_or(0, Sequence::get);
    (1..=top)
        .flat_map(|number| journal.at(chain, Sequence::new(number).unwrap()).unwrap())
        .map(|record| record.delivery().encode())
        .collect()
}

/// The fields of a row as JSON.
pub type Fields<'a> = &'a [(&'a str, &'a str)];

pub fn accepted(verdicts: &[Verdict]) {
    let all = verdicts.iter().all(|it| matches!(it, Verdict::Accepted));
    assert!(all, "{verdicts:?}");
}

/// The node of a store, on the journal of its disk.
pub type SiteNode = Node<Ordered<MemoryJournal>, Keypair>;

/// A server on a store.
pub struct Site {
    pub disk: Arc<Control>,
    pub path: PathBuf,
    store: Option<Arc<NodeStore>>,
    server: Option<MykoServer>,
}

impl Site {
    pub fn new(name: &str) -> Self {
        let (store, disk, path) = held::open(name, QUICK);
        let mut site = Self {
            disk,
            path,
            store: Some(store),
            server: None,
        };
        site.serve();
        site
    }

    fn serve(&mut self) {
        let store = Arc::clone(self.store());
        let server = MykoServer::builder().with_store(store).build();
        server.load_store().unwrap();
        server.establish_relations();
        self.server = Some(server);
    }

    pub const fn store(&self) -> &Arc<NodeStore> {
        self.store.as_ref().unwrap()
    }

    pub fn ctx(&self) -> Arc<MykoServerContext> {
        Arc::new(self.server.as_ref().unwrap().ctx())
    }

    pub fn stop(&mut self) {
        drop(self.server.take());
        if let Some(store) = self.store.take() {
            store.close().unwrap();
        }
    }

    pub fn start(&mut self) {
        self.store = Some(held::open_again(&self.disk, &self.path, QUICK));
        self.serve();
    }

    pub fn restart(&mut self) {
        self.stop();
        self.start();
    }

    /// As [`Self::restart`], with the index made again from the journal.
    pub fn restart_without_the_index(&mut self) {
        self.stop();
        std::fs::remove_file(self.path.join("history.redb")).unwrap();
        self.start();
    }

    pub fn flush(&self) {
        self.store().flush().unwrap();
    }

    /// Asks the store to let the node of `to` read the row and what is below
    /// it, as a server of the owner of the row does.
    pub fn give(&self, ty: &str, id: &str, to: &Peer) -> Result<(), String> {
        self.store().change_access(AccessChange {
            root: (ty.into(), id.into()),
            to: To::Node(to.key.public()),
            access: Some(Access::Read),
            only: None,
        })
    }

    /// Runs `work` as one command of `user`, and waits until it is stored.
    pub fn run(&self, user: &str, tx: &str, work: impl FnOnce(&CommandContext)) {
        let ctx = self.ctx();
        let run = command(&ctx, user, tx);
        work(&run);
        drop(run);
        self.flush();
    }

    pub fn undo(&self, tx: &str, by: &str) -> Result<u32, String> {
        let undo = UndoTransaction {
            transaction_id: tx.into(),
        };
        undo.execute(command(&self.ctx(), "ann", by))
            .map(|done| u32::try_from(done.events_applied).unwrap())
            .map_err(|error| error.message)
    }

    /// Hands one row to the store, past the server.
    pub fn persist<T: Eventable + AnyItem>(
        &self,
        row: &T,
        change: MEventType,
    ) -> Result<(), String> {
        let event = MEvent::from_item(row, change, "h");
        let persisted = self.store().persister().persist(event);
        persisted.map_err(|error| error.message)
    }

    /// Hands entries to the store, and waits until they are on the disk.
    pub fn receive(&self, entries: Vec<Vec<u8>>) -> Vec<Verdict> {
        let verdicts = self.store().receive(entries).unwrap();
        self.flush();
        verdicts
    }

    /// The field `name` of the row that the server shows.
    pub fn name(&self, ty: &str, id: &str) -> Option<String> {
        let rows = self.ctx().registry.get(ty)?;
        let row = rows.get_value(&Arc::from(id))?.to_value();
        Some(row["name"].as_str().unwrap_or_default().to_owned())
    }

    pub fn has(&self, ty: &str, id: &str) -> bool {
        self.name(ty, id).is_some()
    }

    pub fn page(&self, ty: &str, id: &str) -> Result<HistoryPage, String> {
        let key = HistoryEntityKey::new(ty, id);
        let window = QueryWindow {
            offset: 0,
            limit: 100,
        };
        let history = self.store().history().unwrap();
        history.entity_history_page(&key, &window)
    }

    /// The names that the changes of the row gave it, the newest first.
    pub fn history(&self, ty: &str, id: &str) -> Vec<String> {
        let page = self.page(ty, id).unwrap();
        assert_eq!(page.total_count, page.events.len());
        let events = page.events.into_iter();
        let names = events.map(|event| event.event.item["name"].as_str().map(str::to_owned));
        names.map(Option::unwrap_or_default).collect()
    }

    pub fn owner(&self) -> PrincipalId {
        self.store().owner()
    }

    /// The roots that this store's own entries of the row are under.
    pub fn roots_of(&self, ty: &str, id: &str) -> BTreeSet<Root> {
        let journal = self.disk.records();
        let own = common::key_of(&self.path).public();
        let mut found = BTreeSet::new();
        for (chain, key, root) in chains(&journal) {
            if key == own && !changes_of(&journal, &chain, ty, id).is_empty() {
                found.insert(root);
            }
        }
        found
    }

    pub fn root_of(&self, ty: &str, id: &str) -> Root {
        let roots = self.roots_of(ty, id);
        assert_eq!(roots.len(), 1, "{ty} {id} is under {roots:?}");
        roots.into_iter().next().unwrap()
    }

    /// Runs `work` on the node of the store, which is stopped for it.
    pub fn as_node<T>(&mut self, work: impl FnOnce(&mut SiteNode) -> T) -> T {
        self.as_node_of(build(), work)
    }

    /// As [`Self::as_node`], with another build. The entries keep the order in
    /// which the node writes them.
    pub fn as_node_of<T>(&mut self, build: Build, work: impl FnOnce(&mut SiteNode) -> T) -> T {
        self.stop();
        let identity = Identity::first(common::key_of(&self.path));
        let journal = Ordered::new(self.disk.swap_journal());
        let mut node = Node::open(identity, journal, build, env()).unwrap();
        let made = work(&mut node);
        self.disk.put_journal(node.close().into_inner());
        self.start();
        made
    }

    /// Has the store copy what is under these roots.
    pub fn wants(&mut self, roots: &[Root]) {
        self.as_node(|node| {
            for root in roots {
                node.want(*root, []).unwrap();
            }
        });
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        drop(self.server.take());
        if let Some(store) = self.store.take() {
            drop(store.close());
        }
        drop(std::fs::remove_dir_all(&self.path));
    }
}

/// The entries of `chain` that change the row.
fn changes_of(journal: &MemoryJournal, chain: &ChainId, ty: &str, id: &str) -> Vec<EntryId> {
    let mut found = Vec::new();
    let top = journal.top(chain).unwrap().map_or(0, Sequence::get);
    for number in 1..=top {
        for record in journal.at(chain, Sequence::new(number).unwrap()).unwrap() {
            if let Delivery::Full(entry) = record.delivery()
                && let Ok(myko_entry::Opened::Content(Content::Change(change))) = entry.open()
                && &*change.ty.name == ty
                && change.subject == Subject::Entity(id.into())
            {
                found.push(record.header().id());
            }
        }
    }
    found
}

fn edits(fields: Fields<'_>, seen: &[EntryId]) -> Edit {
    let edits = fields.iter().map(|(field, value)| FieldEdit {
        field: (*field).into(),
        value: Some(Payload::new(value.as_bytes().to_vec())),
        seen: Seen::new(seen.to_vec()),
    });
    Edit::Fields(FieldEdits::new(edits.collect()).unwrap())
}

/// A whole row for a node to write.
pub fn row_draft(ty: &str, id: &str, name: &str) -> NodeDraft {
    let (id_text, name) = (format!("\"{id}\""), format!("\"{name}\""));
    NodeDraft {
        ty: here(ty),
        subject: Subject::Entity(id.into()),
        edit: edits(&[("id", &id_text), ("name", &name)], &[]),
        authority: Authority::Relaxed,
    }
}

/// A node that is no store.
pub struct Peer {
    pub node: Node<MemoryJournal, Keypair>,
    pub key: Keypair,
    pub grants: BTreeMap<Root, EntryId>,
    seed: u8,
}

impl Peer {
    pub fn new(seed: u8) -> Self {
        Self::reading(seed, build())
    }

    pub fn reading(seed: u8, build: Build) -> Self {
        let key = || Keypair::from_seed(&[seed; 32]);
        let journal = MemoryJournal::new();
        Self {
            node: Node::open(Identity::first(key()), journal, build, env()).unwrap(),
            key: key(),
            grants: BTreeMap::new(),
            seed,
        }
    }

    /// The same node, started with another build.
    pub fn restarted(self, build: Build) -> Self {
        let identity = Identity::first(Keypair::from_seed(&[self.seed; 32]));
        Self {
            node: Node::open(identity, self.node.close(), build, env()).unwrap(),
            ..self
        }
    }

    /// Lets this node write under `roots` of the site.
    pub fn is_let_in(&mut self, site: &mut Site, roots: &[Root]) {
        let holder = NodeId::of_first_key(&self.key.public());
        for root in roots {
            let grant = Statement::Grant(Grant {
                holder: Holder::Node(holder),
                access: Access::Write,
                scope: Scope::Root,
                not_before: None,
                not_after: None,
            });
            let grant = site.as_node(|node| node.state(*root, grant).unwrap());
            self.grants.insert(*root, grant.header().id());
        }
        self.hear(&site.disk.records());
    }

    pub fn hear(&mut self, journal: &MemoryJournal) {
        let chains = chains(journal);
        for (_, _, root) in &chains {
            self.node.want(*root, []).unwrap();
        }
        for (chain, key, _) in chains {
            if key == self.key.public() {
                continue;
            }
            for entry in entries_of(journal, &chain) {
                self.node.receive(&entry).unwrap();
            }
        }
    }

    /// Founds a person of its own.
    pub fn person(&mut self) -> PrincipalId {
        let key = self.node.key();
        let member = Member {
            node: NodeId::of_first_key(&key),
            key,
            roles: Roles {
                signs: Signs::Votes,
                hosts_proof_page: false,
            },
        };
        let founded = self.node.found_principal(FoundPrincipal {
            nodes: NodeList::new(vec![member]).unwrap(),
            recovery: Vec::new(),
            undo_window: Millis(0),
        });
        founded.unwrap().0
    }

    fn put(&mut self, root: Root, draft: NodeDraft) -> Vec<u8> {
        let entry = match self.grants.get(&root) {
            Some(grant) => self.node.write_under(root, *grant, draft),
            None => self.node.write(root, draft),
        };
        Delivery::Full(entry.unwrap()).encode()
    }

    pub fn write_seen(
        &mut self,
        root: Root,
        ty: TypeName,
        id: &str,
        fields: Fields<'_>,
        seen: &[EntryId],
    ) -> Vec<u8> {
        let draft = NodeDraft {
            ty,
            subject: Subject::Entity(id.into()),
            edit: edits(fields, seen),
            authority: Authority::Relaxed,
        };
        self.put(root, draft)
    }

    /// The entries that this node shows of the row.
    pub fn shown(&self, root: Root, ty: &str, id: &str) -> Vec<EntryId> {
        let row = Subject::Entity(id.into());
        let all = self.node.changes().unwrap();
        all.filter(|change| change.root() == root && &*change.ty().name == ty)
            .filter(|change| *change.subject() == row)
            .map(|change| change.entry())
            .collect()
    }

    pub fn write(&mut self, root: Root, ty: TypeName, id: &str, fields: Fields<'_>) -> Vec<u8> {
        self.write_seen(root, ty, id, fields, &[])
    }

    /// A whole row, with its id. `more` can name its parent.
    pub fn row(&mut self, root: Root, ty: &str, id: &str, name: &str, more: Fields<'_>) -> Vec<u8> {
        let (id_text, name) = (format!("\"{id}\""), format!("\"{name}\""));
        let fields = [("id", &*id_text), ("name", &*name)];
        let fields: Vec<_> = fields.into_iter().chain(more.iter().copied()).collect();
        self.write(root, here(ty), id, &fields)
    }

    pub fn remove(&mut self, root: Root, ty: TypeName, id: &str, seen: &[EntryId]) -> Vec<u8> {
        let draft = NodeDraft {
            ty,
            subject: Subject::Entity(id.into()),
            edit: Edit::Remove(Seen::new(seen.to_vec())),
            authority: Authority::Relaxed,
        };
        self.put(root, draft)
    }

    /// All that it wrote, in an order in which a store can take it.
    pub fn entries(&self) -> Vec<Vec<u8>> {
        let journal = self.node.journal();
        let own = chains(journal)
            .into_iter()
            .filter(|(_, key, _)| *key == self.key.public());
        own.flat_map(|(chain, ..)| entries_of(journal, &chain))
            .collect()
    }
}

/// A key that nobody named. It signs by hand, so no rule of a node is in its
/// way.
pub struct Stranger {
    pub key: Keypair,
    /// What it says that it may write by.
    by: ActsBy,
    last: BTreeMap<Root, ChainHead>,
}

impl Stranger {
    pub fn new(seed: u64) -> Self {
        let mut bytes = [0xaa; 32];
        bytes[..8].copy_from_slice(&seed.to_le_bytes());
        Self {
            key: Keypair::from_seed(&bytes),
            by: ActsBy::Designation(ListVersion::FIRST),
            last: BTreeMap::new(),
        }
    }

    /// One with the key and the grant of `peer`, which wrote nothing yet. Its
    /// changes are accepted, also those that a node would not write.
    pub fn granted(peer: &Peer, root: Root) -> Self {
        Self {
            key: Keypair::from_seed(&[peer.seed; 32]),
            by: ActsBy::Statement(peer.grants[&root]),
            last: BTreeMap::new(),
        }
    }

    pub fn says(&mut self, root: Root, content: &Content) -> Vec<u8> {
        let place = match self.last.get(&root) {
            None => Place::First {
                key: self.key.public(),
                opens: Opens::Under(root),
            },
            Some(head) => Place::Next(Link::after(head).unwrap()),
        };
        let mut salt = [0; 32];
        Counted.fill(&mut salt);
        let entry = Unsigned::new(RuleSet::CURRENT, Starts(1), place, content, Salt(salt));
        let entry = entry.sign(&self.key);
        self.last.insert(root, entry.header().head().unwrap());
        Delivery::Full(entry).encode()
    }

    pub fn change(
        &mut self,
        root: Root,
        owner: PrincipalId,
        ty: TypeName,
        id: &str,
        fields: Fields<'_>,
    ) -> Vec<u8> {
        self.edit(root, owner, ty, id, edits(fields, &[]))
    }

    pub fn remove(&mut self, root: Root, owner: PrincipalId, ty: TypeName, id: &str) -> Vec<u8> {
        self.edit(root, owner, ty, id, Edit::Remove(Seen::new(Vec::new())))
    }

    fn edit(
        &mut self,
        root: Root,
        owner: PrincipalId,
        ty: TypeName,
        id: &str,
        edit: Edit,
    ) -> Vec<u8> {
        let change = Change {
            writer: NodeId::of_first_key(&self.key.public()),
            made_for: owner,
            by: self.by,
            group: Group([1; 16]),
            origin: None,
            ty,
            subject: Subject::Entity(id.into()),
            edit,
            authority: Authority::Relaxed,
            fresh_proof: None,
            time: WallTime(1),
        };
        self.says(root, &Content::Change(Box::new(change)))
    }
}

/// A site with the plan `p` and the local draft `d`, and a peer that may write
/// under the root of the plan.
pub fn shared_with_a_peer(name: &str) -> (Site, Peer, Root) {
    let mut site = Site::new(name);
    site.run("ann", "t-plan", |run| {
        run.emit_set(&plan("p", "one")).unwrap();
    });
    site.run("ann", "t-draft", |run| {
        run.emit_set(&draft("d", "mine")).unwrap();
    });
    let root = site.root_of("Plan", "p");
    let mut peer = Peer::new(9);
    peer.is_let_in(&mut site, &[root]);
    (site, peer, root)
}

/// Another person with a plan of their own, whose root the site copies.
pub fn plan_of_another(site: &mut Site, build: Build, ty: TypeName) -> (Peer, Root) {
    let mut other = Peer::reading(21, build);
    let person = other.person();
    let (thing, _) = other.node.found_thing(person, ty).unwrap();
    let root = Root::Thing(thing);
    site.wants(&[Root::Principal(person), root]);
    (other, root)
}
