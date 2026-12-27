//! A second node that writes under the roots of a store.
//!
//! The store's node grants it the right, as a build of the same application
//! would between two runs. Its entries then reach the store as bytes, as a
//! transport would bring them.

use std::{
    collections::BTreeMap,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use myko_entry::{
    Access, Authority, ChainId, Content, Delivery, Edit, EntryId, FieldEdit, FieldEdits, Grant,
    Holder, Keypair, NodeId, Opened, Payload, PublicKey, Root, Scope, Seen, Sequence, Signer as _,
    Statement, Subject, TypeName, WallTime,
};
use myko_journal::{Journal, MemoryJournal, Ordered, Position, Record};
use myko_node::{Build, Clock, Draft, Env, Identity, Node};

use super::{Fixed, fixed_env, key_of};

/// The time of day, as the store's own node has it. A read of the rows at a
/// time goes by the times in the entries.
struct Wall;

impl Clock for Wall {
    fn now(&self) -> WallTime {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        WallTime(u64::try_from(now.as_millis()).unwrap())
    }
}

/// The key of the second node.
fn key() -> Keypair {
    Keypair::from_seed(&[9; 32])
}

/// Every record of `journal`, in the order in which its node stored them.
pub fn in_order(journal: &MemoryJournal) -> Vec<Record> {
    let mut ordered = Ordered::new(journal.clone());
    ordered.load().unwrap();
    let end = ordered.end().unwrap().map_or(0, Position::get);
    (1..=end)
        .map(|at| {
            let position = Position::new(at).unwrap();
            ordered.at_position(position).unwrap().unwrap()
        })
        .collect()
}

/// The entry that gave `field` of the row its value, as the newest change of
/// the field in the order of `records` says. `None` when the row is removed or
/// was never written.
pub fn current(records: &[Record], ty: &str, id: &str, field: &str) -> Option<EntryId> {
    let mut found = None;
    for record in records {
        let Delivery::Full(entry) = record.delivery() else {
            continue;
        };
        let Ok(Opened::Content(Content::Change(change))) = entry.open() else {
            continue;
        };
        if &*change.ty.name != ty || change.subject != Subject::Entity(id.into()) {
            continue;
        }
        match &change.edit {
            Edit::Fields(edits) => {
                if edits.edits().iter().any(|edit| &*edit.field == field) {
                    found = Some(record.header().id());
                }
            }
            Edit::Remove(_) => found = None,
        }
    }
    found
}

/// The root that the newest change of the row is under.
pub fn root_of(journal: &MemoryJournal, records: &[Record], ty: &str, id: &str) -> Option<Root> {
    let chains = chains(journal);
    let subject = Subject::Entity(id.into());
    records.iter().rev().find_map(|record| {
        let Delivery::Full(entry) = record.delivery() else {
            return None;
        };
        let Ok(Opened::Content(Content::Change(change))) = entry.open() else {
            return None;
        };
        if &*change.ty.name != ty || change.subject != subject {
            return None;
        }
        let chain = record.header().chain();
        let found = chains.iter().find(|(held, _, _)| *held == chain);
        found.map(|(_, _, root)| *root)
    })
}

/// Each root that `journal` holds a chain under, with the key that wrote the
/// chain.
fn chains(journal: &MemoryJournal) -> Vec<(ChainId, PublicKey, Root)> {
    let mut found = Vec::new();
    for chain in journal.chains().unwrap() {
        let first = journal.at(&chain, Sequence::FIRST).unwrap();
        if let Some((key, root)) = first.first().and_then(|first| first.header().opening()) {
            found.push((chain, key, root));
        }
    }
    found
}

pub struct Other {
    node: Node<MemoryJournal, Keypair>,
    /// The statement that lets it write under each root.
    grants: BTreeMap<Root, EntryId>,
}

impl Other {
    pub fn new(build: Build) -> Self {
        let journal = MemoryJournal::new();
        let env = Env {
            clock: Box::new(Wall),
            entropy: Box::new(Fixed(0)),
        };
        let node = Node::open(Identity::first(key()), journal, build, env).unwrap();
        Self {
            node,
            grants: BTreeMap::new(),
        }
    }

    /// Whether it may write under `root`.
    pub fn writes(&self, root: &Root) -> bool {
        self.grants.contains_key(root)
    }

    /// Has the node of a closed store, whose key is in `folder` and whose
    /// journal is `records`, let this node write under every root that the
    /// store writes. Returns the journal with what the store's node stated.
    pub fn meet(&mut self, folder: &Path, records: MemoryJournal, build: Build) -> MemoryJournal {
        let identity = Identity::first(key_of(folder));
        let mut mine = Node::open(identity, records, build, fixed_env()).unwrap();
        let own = mine.key();
        let roots: Vec<Root> = chains(mine.journal())
            .into_iter()
            .filter(|(_, key, _)| *key == own)
            .map(|(_, _, root)| root)
            .collect();
        for root in roots {
            if self.grants.contains_key(&root) {
                continue;
            }
            let grant = mine
                .state(
                    root,
                    Statement::Grant(Grant {
                        holder: Holder::Node(NodeId::of_first_key(&key().public())),
                        access: Access::Write,
                        scope: Scope::Root,
                        not_before: None,
                        not_after: None,
                    }),
                )
                .unwrap();
            self.node.want(root, []).unwrap();
            self.grants.insert(root, grant.header().id());
        }
        let records = mine.close();
        self.hear(&records);
        records
    }

    /// Takes in every entry of `records` that it does not have. The chains
    /// under a principal come first, since a thing is founded for one.
    pub fn hear(&mut self, records: &MemoryJournal) {
        let mut chains = chains(records);
        chains.sort_by_key(|(_, _, root)| matches!(root, Root::Thing(_)));
        let own = key().public();
        for (chain, writer, _) in chains {
            if writer == own {
                continue;
            }
            let top = records.top(&chain).unwrap();
            let mut at = Some(Sequence::FIRST);
            while let Some(number) = at.filter(|at| Some(*at) <= top) {
                for record in records.at(&chain, number).unwrap() {
                    self.node.receive(&record.delivery().encode()).unwrap();
                }
                at = number.next();
            }
        }
    }

    /// Writes `fields` of one row under `root`, each as JSON, and returns the
    /// entry as its bytes. A field replaces the value that `seen` names for
    /// it, and collides with every other.
    pub fn write(
        &mut self,
        root: Root,
        ty: &TypeName,
        id: &str,
        fields: &[(&str, &str, Option<EntryId>)],
    ) -> Vec<u8> {
        let edits = fields.iter().map(|(field, value, seen)| FieldEdit {
            field: (*field).into(),
            value: Some(Payload::new(value.as_bytes().to_vec())),
            seen: Seen::new(seen.iter().copied().collect()),
        });
        let draft = Draft {
            ty: ty.clone(),
            subject: Subject::Entity(id.into()),
            edit: Edit::Fields(FieldEdits::new(edits.collect()).unwrap()),
            authority: Authority::Relaxed,
        };
        let grant = *self.grants.get(&root).expect("a grant under the root");
        let written = self.node.write_under(root, grant, draft).unwrap();
        Delivery::Full(written).encode()
    }
}
