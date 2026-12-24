//! Undo when the changes are of several nodes.
//!
//! Each node writes its own chain of one owner's root, and a test decides
//! which entries reach which node, and when. The random part compares every
//! answer with one that is worked out from sets of entries, with no numbers
//! and no clocks.
//!
//! `MYKO_NODE_STORE_REVERSAL_HISTORIES` sets how many random histories are
//! played, and `MYKO_NODE_STORE_REVERSAL_SEED` the first seed.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::print_stdout
)]

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use myko_entry::{
    Authority, Change, Content, Decision, Delivery, Edit, EntryId, FieldEdit, FieldEdits, Finish,
    FoundPrincipal, Keypair, ListVersion, Member, Millis, NodeList, Opened, Operation, Origin,
    Payload, Roles, Root, Seen, Sequence, Signer as _, Signs, Subject, TypeName, WallTime,
};
use myko_journal::{Journal as _, MemoryJournal, Record, Shelf};
use myko_node::{Build, Clock, Draft, Entropy, Env, Identity, Node, Shown, Verdict};
use myko_node_store::reversal::{Histories, Refusal, RowPlan};

const RECEIPT: &str = "TransactionUndo";
const PACKAGE: &str = "reversal-test";

struct Hand(Rc<Cell<u64>>);

impl Clock for Hand {
    fn now(&self) -> WallTime {
        WallTime(self.0.get())
    }
}

struct Counted(u64);

impl Entropy for Counted {
    fn fill(&mut self, bytes: &mut [u8]) {
        self.0 += 1;
        for (byte, drawn) in bytes.iter_mut().zip(self.0.to_le_bytes().iter().cycle()) {
            *byte = *drawn;
        }
    }
}

fn row_type() -> TypeName {
    TypeName::new(PACKAGE, "Row", 1)
}

fn receipt_type() -> TypeName {
    TypeName::new(PACKAGE, RECEIPT, 1)
}

fn entity(id: &str) -> Subject {
    Subject::Entity(id.into())
}

fn level(_: &TypeName) -> (u32, BTreeSet<u32>) {
    (1, BTreeSet::from([1]))
}

/// Nodes of one owner, each with its own chain and its own clock.
struct Mesh {
    root: Root,
    clocks: Vec<Rc<Cell<u64>>>,
    nodes: Vec<Node<MemoryJournal, Keypair>>,
}

impl Mesh {
    fn new(count: u8) -> Self {
        let mut clocks = Vec::new();
        let mut nodes = Vec::new();
        for at in 0..count {
            let clock = Rc::new(Cell::new(1000));
            let env = Env {
                clock: Box::new(Hand(Rc::clone(&clock))),
                entropy: Box::new(Counted(u64::from(at) << 32)),
            };
            let key = Keypair::from_seed(&[at + 1; 32]);
            let build = Build::opaque().reading(PACKAGE, 1);
            let journal = MemoryJournal::new();
            nodes.push(Node::open(Identity::first(key), journal, build, env).unwrap());
            clocks.push(clock);
        }
        let members = (0..count)
            .zip(&nodes)
            .map(|(at, node)| Member {
                node: node.id(),
                key: Keypair::from_seed(&[at + 1; 32]).public(),
                roles: Roles {
                    signs: Signs::Votes,
                    hosts_proof_page: false,
                },
            })
            .collect();
        let (owner, founding) = nodes[0]
            .found_principal(FoundPrincipal {
                nodes: NodeList::new(members).unwrap(),
                recovery: Vec::new(),
                undo_window: Millis(0),
            })
            .unwrap();
        for node in &mut nodes[1..] {
            let verdict = node
                .receive(&Delivery::Full(founding.clone()).encode())
                .unwrap();
            assert_eq!(verdict, Verdict::Accepted);
        }
        let mut mesh = Self {
            root: Root::Principal(owner),
            clocks,
            nodes,
        };
        mesh.decide_level();
        mesh.share();
        mesh
    }

    /// All nodes decide that the package is at major 1.
    fn decide_level(&mut self) {
        let raises = std::iter::once((PACKAGE.into(), 1)).collect();
        let (mut draft, record) = self.nodes[0].draft_levels(self.root, &raises).unwrap();
        let votes = self
            .nodes
            .iter()
            .map(|node| node.vote(self.root, &draft, record).unwrap())
            .collect();
        draft.authority = Authority::Strict(Decision::new(record, ListVersion::FIRST, votes));
        self.nodes[0].write(self.root, draft).unwrap();
    }

    fn records(&self, at: usize) -> Vec<Record> {
        let journal = self.nodes[at].journal();
        let mut records = Vec::new();
        for chain in journal.chains().unwrap() {
            let mut number = Some(Sequence::FIRST);
            while let Some(next) = number {
                let found = journal.at(&chain, next).unwrap();
                if found.is_empty() {
                    break;
                }
                records.extend(found);
                number = next.next();
            }
        }
        records
    }

    fn histories(&self, at: usize) -> Histories {
        Histories::of(self.root, self.records(at))
    }

    /// Hands `to` up to `count` entries of `from` that it lacks, chain by
    /// chain, each chain in its order.
    fn deliver(&mut self, from: usize, to: usize, mut count: usize) {
        let held: BTreeSet<EntryId> = self.ids(to);
        for record in self.records(from) {
            if held.contains(&record.header().id()) {
                continue;
            }
            if count == 0 {
                return;
            }
            count -= 1;
            let bytes = record.delivery().encode();
            // An entry that names one this node lacks waits for it.
            self.nodes[to].receive(&bytes).unwrap();
        }
    }

    fn ids(&self, at: usize) -> BTreeSet<EntryId> {
        self.records(at).iter().map(|r| r.header().id()).collect()
    }

    fn share(&mut self) {
        for _ in 0..self.nodes.len() {
            for from in 0..self.nodes.len() {
                for to in 0..self.nodes.len() {
                    if from != to {
                        self.deliver(from, to, usize::MAX);
                    }
                }
            }
        }
    }

    fn change(&mut self, at: usize, by: &By, ty: TypeName, id: &str, edit: Edit) {
        let draft = Draft {
            ty,
            subject: entity(id),
            edit,
            authority: Authority::Relaxed,
        };
        let origin = Origin {
            transaction: by.tx.as_str().into(),
            operation: Some(Operation {
                command: "Edit".into(),
                user: Some(by.user.into()),
                undoes: by.undoes.as_deref().map(Into::into),
                client: None,
                lineage: Vec::new(),
            }),
        };
        self.nodes[at]
            .write_seen_from(self.root, draft, Some(origin))
            .unwrap();
    }

    fn set(&mut self, at: usize, by: &By, id: &str, fields: &[(&str, &str)]) {
        // A node that shows no row makes it, and a row begins with its id.
        let makes = !self.shown(at, id).contains_key("id");
        let id_field = makes.then_some(("id", Some(id)));
        let fields = fields.iter().map(|(field, value)| (*field, Some(*value)));
        self.change(at, by, row_type(), id, values(fields.chain(id_field)));
    }

    fn finish(&mut self, at: usize, by: &By) {
        let finish = Finish {
            transaction: by.tx.as_str().into(),
            user: by.user.into(),
        };
        self.nodes[at].finish(self.root, vec![finish]).unwrap();
    }

    /// One finished transaction with one change.
    fn edit(&mut self, at: usize, by: &By, id: &str, fields: &[(&str, &str)]) {
        self.set(at, by, id, fields);
        self.finish(at, by);
    }

    fn shown(&self, at: usize, id: &str) -> BTreeMap<String, Shown> {
        let (ty, row) = (row_type(), entity(id));
        let fields = self.nodes[at].fields(self.root, &ty, &row).unwrap();
        present(fields.map(|(field, shown)| (field.to_owned(), shown)))
    }

    /// Undoes `tx` on node `at` for `user`, by new changes, as myko's undo
    /// does. It says why when it does not.
    fn undo(&mut self, at: usize, user: &'static str, tx: &str, by: &str) -> Result<(), String> {
        let plan = self
            .histories(at)
            .plan(tx, &[], level)
            .map_err(|refusal| refusal.to_string())?;
        for row in &plan {
            let id = id_of(row);
            if row.blocking.is_some() || self.shown(at, id) != present(row.last.clone()) {
                return Err(format!("somebody changed {id}"));
            }
        }
        let by = By {
            tx: by.to_owned(),
            user,
            undoes: Some(tx.to_owned()),
        };
        for row in &plan {
            let (before, last) = (present(row.before.clone()), present(row.last.clone()));
            let fields: BTreeSet<_> = before.keys().chain(last.keys()).collect();
            let edits: Vec<(&str, Option<&str>)> = fields
                .into_iter()
                .filter(|field| before.get(*field) != last.get(*field))
                .map(|field| (field.as_str(), before.get(field).and_then(text)))
                .collect();
            if !edits.is_empty() {
                self.change(at, &by, row_type(), id_of(row), values(edits.into_iter()));
            }
        }
        let receipt = values([("id", Some(tx))].into_iter());
        self.change(at, &by, receipt_type(), tx, receipt);
        self.finish(at, &by);
        Ok(())
    }
}

/// Who a change is by.
#[derive(Clone)]
struct By {
    tx: String,
    user: &'static str,
    undoes: Option<String>,
}

fn by(tx: &str, user: &'static str) -> By {
    By {
        tx: tx.to_owned(),
        user,
        undoes: None,
    }
}

fn values<'a>(fields: impl Iterator<Item = (&'a str, Option<&'a str>)>) -> Edit {
    let edits = fields
        .map(|(field, value)| FieldEdit {
            field: field.into(),
            value: value.map(|value| Payload::new(value.as_bytes().to_vec())),
            seen: Seen::default(),
        })
        .collect();
    Edit::Fields(FieldEdits::new(edits).unwrap())
}

/// The value that a node displays.
fn text(shown: &Shown) -> Option<&str> {
    let value = match shown {
        Shown::Value(value) => value,
        Shown::Collision(sides) => sides.first()?.value.as_ref()?,
        _ => return None,
    };
    Some(std::str::from_utf8(value).unwrap())
}

fn id_of(row: &RowPlan) -> &str {
    let Subject::Entity(id) = &row.subject else {
        panic!("a row is an entity");
    };
    id
}

fn displayed(fields: &BTreeMap<String, Shown>) -> BTreeMap<&str, &str> {
    fields
        .iter()
        .filter_map(|(field, shown)| Some((field.as_str(), text(shown)?)))
        .collect()
}

/// The fields that have a value.
fn present<F: Into<String>>(
    fields: impl IntoIterator<Item = (F, Shown)>,
) -> BTreeMap<String, Shown> {
    fields
        .into_iter()
        .filter(|(_, shown)| !matches!(shown, Shown::Unknown | Shown::Absent))
        .map(|(field, shown)| (field.into(), shown))
        .collect()
}

/// The row `r` with `fields`.
fn row(fields: &[(&str, &str)]) -> BTreeMap<String, Shown> {
    fields
        .iter()
        .chain(&[("id", "r")])
        .map(|(field, value)| ((*field).to_owned(), Shown::Value(value.as_bytes().to_vec())))
        .collect()
}

fn list(histories: &Histories, user: &str) -> Vec<String> {
    histories
        .undoable(user)
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn a_list_follows_what_was_known_and_not_the_clocks() {
    let mut mesh = Mesh::new(2);
    mesh.edit(0, &by("first", "ann"), "r", &[("a", "1")]);
    mesh.share();
    // The clock of the second node is behind by far.
    mesh.clocks[1].set(1);
    mesh.edit(1, &by("second", "ann"), "r", &[("a", "2")]);
    mesh.share();
    for at in 0..2 {
        let histories = mesh.histories(at);
        assert_eq!(list(&histories, "ann"), ["second", "first"]);
        let first = histories.plan("first", &[], level).unwrap();
        assert!(first[0].blocking.is_some(), "`second` came after it");
        let second = histories.plan("second", &[], level).unwrap();
        assert!(second[0].blocking.is_none());
        assert_eq!(present(second[0].before.clone()), row(&[("a", "1")]));
        let ignored = ["second".into()];
        let both = histories.plan("first", &ignored, level).unwrap();
        assert!(both[0].blocking.is_none(), "both are undone together");
    }
    // The undo is made on the node that did not make the change.
    mesh.undo(0, "ann", "second", "u").unwrap();
    mesh.share();
    for at in 0..2 {
        assert_eq!(mesh.shown(at, "r"), row(&[("a", "1")]));
        assert_eq!(list(&mesh.histories(at), "ann"), ["first"]);
        assert_eq!(
            mesh.histories(at).plan("second", &[], level),
            Err(Refusal::Undone)
        );
    }
}

#[test]
fn a_change_that_arrives_after_the_undo_of_another_stays() {
    let mut mesh = Mesh::new(2);
    mesh.edit(0, &by("made", "ann"), "r", &[("a", "1"), ("b", "1")]);
    mesh.share();
    mesh.edit(0, &by("mine", "ann"), "r", &[("a", "2")]);
    // Neither knew the other, and they wrote different fields.
    mesh.edit(1, &by("theirs", "ben"), "r", &[("b", "2")]);
    mesh.undo(0, "ann", "mine", "u").unwrap();
    mesh.share();
    for at in 0..2 {
        assert_eq!(mesh.shown(at, "r"), row(&[("a", "1"), ("b", "2")]));
        assert_eq!(list(&mesh.histories(at), "ben"), ["theirs"]);
    }
    mesh.undo(1, "ben", "theirs", "v").unwrap();
    assert_eq!(mesh.shown(1, "r"), row(&[("a", "1"), ("b", "1")]));
}

#[test]
fn a_concurrent_change_of_the_same_field_is_in_the_way() {
    let mut mesh = Mesh::new(2);
    mesh.edit(0, &by("made", "ann"), "r", &[("a", "1")]);
    mesh.share();
    mesh.edit(0, &by("mine", "ann"), "r", &[("a", "2")]);
    mesh.edit(1, &by("theirs", "ben"), "r", &[("a", "3")]);
    mesh.share();
    for (at, user, tx) in [(0, "ann", "mine"), (1, "ben", "theirs")] {
        assert!(mesh.undo(at, user, tx, "u").is_err());
    }
}

#[test]
fn a_row_is_not_taken_from_somebody_who_wrote_in_it() {
    let mut mesh = Mesh::new(2);
    mesh.edit(0, &by("made", "ann"), "r", &[("a", "1")]);
    mesh.share();
    // `made` made the row, so its undo removes the row, and `b` with it.
    mesh.edit(1, &by("theirs", "ben"), "r", &[("b", "1")]);
    mesh.share();
    assert!(mesh.undo(0, "ann", "made", "u").is_err());
    mesh.undo(1, "ben", "theirs", "v").unwrap();
    mesh.share();
    mesh.undo(0, "ann", "made", "w").unwrap();
    mesh.share();
    assert!(mesh.shown(1, "r").is_empty());
}

#[test]
fn a_transaction_of_two_nodes_ends_when_both_say_so() {
    let mut mesh = Mesh::new(2);
    let both = by("both", "ann");
    mesh.edit(0, &by("made", "ben"), "r", &[("a", "1"), ("b", "1")]);
    mesh.share();
    mesh.edit(0, &both, "r", &[("a", "2")]);
    mesh.set(1, &both, "r", &[("b", "2")]);
    mesh.share();
    assert_eq!(
        mesh.histories(0).plan("both", &[], level),
        Err(Refusal::Unfinished)
    );
    assert!(list(&mesh.histories(0), "ann").is_empty());
    mesh.finish(1, &both);
    mesh.share();
    mesh.undo(1, "ann", "both", "u").unwrap();
    mesh.share();
    for at in 0..2 {
        assert_eq!(mesh.shown(at, "r"), row(&[("a", "1"), ("b", "1")]));
        assert!(mesh.histories(at).is_undone("both"));
    }
}

#[test]
fn a_change_after_the_end_of_its_transaction_opens_it_again() {
    let mut mesh = Mesh::new(1);
    let ann = by("made", "ann");
    mesh.edit(0, &ann, "a", &[("title", "one")]);
    mesh.set(0, &ann, "a", &[("title", "two")]);
    let histories = mesh.histories(0);
    assert_eq!(histories.finished_for("made"), None);
    assert_eq!(histories.check("made"), Err(Refusal::Unfinished));
    mesh.finish(0, &ann);
    assert_eq!(mesh.histories(0).check("made"), Ok(()));
}

/// Two nodes that name different users say nothing that can be followed.
#[test]
fn a_transaction_that_two_nodes_finish_for_two_users_is_nobodys() {
    let mut mesh = Mesh::new(2);
    mesh.edit(0, &by("both", "ann"), "a", &[("title", "one")]);
    mesh.edit(1, &by("both", "ben"), "b", &[("title", "two")]);
    mesh.share();
    let histories = mesh.histories(0);
    assert_eq!(histories.check("both"), Err(Refusal::Unfinished));
    for user in ["ann", "ben"] {
        assert!(list(&histories, user).is_empty());
    }
}

/// A boundary ends the undo of what its writer knew. A change that it did not
/// know of can still be undone.
#[test]
fn a_boundary_ends_the_undo_of_what_came_before_it() {
    let mut mesh = Mesh::new(2);
    mesh.edit(0, &by("before", "ann"), "a", &[("title", "one")]);
    mesh.edit(1, &by("beside", "ann"), "b", &[("title", "two")]);
    let draft = Draft {
        ty: TypeName::new(PACKAGE, "UndoHistoryBoundary", 1),
        subject: entity("line"),
        edit: values([("id", Some("line"))].into_iter()),
        authority: Authority::Relaxed,
    };
    let origin = Origin {
        transaction: "line".into(),
        operation: Some(Operation {
            command: "myko:undo-history-boundary".into(),
            user: None,
            undoes: None,
            client: None,
            lineage: Vec::new(),
        }),
    };
    mesh.nodes[0]
        .write_seen_from(mesh.root, draft, Some(origin))
        .unwrap();
    mesh.edit(0, &by("after", "ann"), "a", &[("title", "three")]);
    mesh.share();
    let histories = mesh.histories(1);
    assert_eq!(histories.check("before"), Err(Refusal::BeforeBoundary));
    let mut listed = list(&histories, "ann");
    listed.sort();
    assert_eq!(listed, ["after", "beside"]);
}

/// An entry that the node does not accept makes no history.
#[test]
fn what_a_node_does_not_accept_is_not_there() {
    let mut mesh = Mesh::new(1);
    mesh.edit(0, &by("made", "ann"), "a", &[("title", "one")]);
    let of = |shelf: Option<Shelf>| {
        let records = mesh.records(0).into_iter().map(|mut record| {
            record.shelf = shelf.unwrap_or(record.shelf);
            record
        });
        Histories::of(mesh.root, records).check("made")
    };
    assert_eq!(of(None), Ok(()));
    for shelf in [Shelf::Quarantined, Shelf::Held] {
        assert_eq!(of(Some(shelf)), Err(Refusal::Unknown));
    }
}

#[test]
fn two_nodes_that_undo_one_transaction_at_once_agree() {
    let mut mesh = Mesh::new(2);
    mesh.edit(0, &by("made", "ann"), "r", &[("a", "1")]);
    mesh.edit(0, &by("moved", "ann"), "r", &[("a", "2")]);
    mesh.share();
    mesh.undo(0, "ann", "moved", "u").unwrap();
    mesh.undo(1, "ann", "moved", "v").unwrap();
    mesh.share();
    for at in 0..2 {
        let a = &mesh.shown(at, "r")["a"];
        let agreed = match a {
            Shown::Value(value) => value == b"1",
            Shown::Collision(sides) => sides.iter().all(|side| side.value == Some(b"1".to_vec())),
            _ => false,
        };
        assert!(agreed, "{a:?}");
        let histories = mesh.histories(at);
        assert_eq!(list(&histories, "ann"), ["made"]);
        let made = histories.plan("made", &[], level).unwrap();
        assert!(
            made[0].blocking.is_none(),
            "all that came after cancels out"
        );
    }
}

#[test]
fn what_a_node_has_not_heard_of_is_not_there() {
    let mut mesh = Mesh::new(2);
    mesh.edit(0, &by("made", "ann"), "r", &[("a", "1")]);
    assert_eq!(
        mesh.histories(1).plan("made", &[], level),
        Err(Refusal::Unknown)
    );
    assert!(list(&mesh.histories(1), "ann").is_empty());
}

struct Draws(u64);

impl Draws {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(bound).unwrap()).unwrap()
    }
}

/// One entry, as the sets have it.
struct Known {
    change: Option<Change>,
    finished: Vec<(String, String)>,
    /// Every entry its writer knew, itself left out.
    knew: BTreeSet<EntryId>,
    chain: String,
    number: u64,
}

/// The same answers, worked out the long way.
struct Sets(BTreeMap<EntryId, Known>);

impl Sets {
    fn of(records: &[Record]) -> Self {
        let mut chains: BTreeMap<String, BTreeMap<u64, EntryId>> = BTreeMap::new();
        let mut known = BTreeMap::new();
        for record in records {
            let (id, chain) = (record.header().id(), record.header().chain().to_string());
            let number = record.number().get();
            chains.entry(chain.clone()).or_default().insert(number, id);
            let Delivery::Full(entry) = record.delivery() else {
                panic!("a whole entry");
            };
            let (mut change, mut finished) = (None, Vec::new());
            match entry.open().unwrap() {
                Opened::Content(Content::Change(found)) => change = Some(*found),
                Opened::Content(Content::Finished(found)) => {
                    for finish in found.transactions() {
                        finished.push((finish.transaction.to_string(), finish.user.to_string()));
                    }
                }
                _ => {}
            }
            known.insert(
                id,
                Known {
                    change,
                    finished,
                    knew: BTreeSet::new(),
                    chain,
                    number,
                },
            );
        }
        let direct: BTreeMap<EntryId, Vec<EntryId>> = known
            .iter()
            .map(|(id, entry)| {
                let before = chains[&entry.chain].range(..entry.number).next_back();
                let mut direct: Vec<EntryId> = before.map(|(_, id)| *id).into_iter().collect();
                if let Some(change) = &entry.change {
                    direct.extend(seen(change, None));
                }
                (*id, direct)
            })
            .collect();
        for (id, entry) in &mut known {
            let mut left = direct[id].clone();
            while let Some(next) = left.pop() {
                if direct.contains_key(&next) && entry.knew.insert(next) {
                    left.extend(&direct[&next]);
                }
            }
        }
        Self(known)
    }

    fn parts(&self, tx: &str) -> Vec<EntryId> {
        self.0
            .iter()
            .filter(|(_, entry)| {
                entry
                    .change
                    .as_ref()
                    .is_some_and(|change| tx_of(change) == tx)
            })
            .map(|(id, _)| *id)
            .collect()
    }

    fn user(&self, tx: &str) -> Option<&str> {
        let mut user = None;
        for part in self.parts(tx) {
            let part = &self.0[&part];
            let ends = self.0.values().any(|entry| {
                let says = entry.finished.iter().find(|(ended, _)| ended == tx);
                if let Some((_, by)) = says {
                    user = Some(by.as_str());
                }
                says.is_some() && entry.chain == part.chain && entry.number > part.number
            });
            if !ends {
                return None;
            }
        }
        user
    }

    /// Each finished undo, with what it undid.
    fn undos(&self) -> BTreeSet<(String, String)> {
        self.0
            .values()
            .filter_map(|entry| entry.change.as_ref())
            .filter(|change| &*change.ty.name == RECEIPT && self.user(tx_of(change)).is_some())
            .map(|change| {
                let Subject::Entity(id) = &change.subject else {
                    panic!("a receipt is a row");
                };
                (id.to_string(), tx_of(change).to_owned())
            })
            .collect()
    }

    /// What the row `id` shows when only the entries `kept` were written.
    fn shown(
        &self,
        id: &str,
        kept: &dyn Fn(&EntryId) -> bool,
    ) -> BTreeMap<String, BTreeSet<String>> {
        let mut fields: BTreeMap<String, BTreeMap<EntryId, Option<String>>> = BTreeMap::new();
        for (entry, change) in self.changes(id).filter(|(entry, _)| kept(entry)) {
            let Edit::Fields(edits) = &change.edit else {
                panic!("nobody removes a row here");
            };
            for edit in edits.edits() {
                let value = edit
                    .value
                    .as_ref()
                    .map(|value| String::from_utf8(value.as_bytes().to_vec()).unwrap());
                fields
                    .entry(edit.field.to_string())
                    .or_default()
                    .insert(*entry, value);
            }
        }
        let mut shown = BTreeMap::new();
        for (field, writes) in fields {
            let replaced: BTreeSet<EntryId> = writes
                .keys()
                .flat_map(|by| seen(self.0[by].change.as_ref().unwrap(), Some(&field)))
                .collect();
            let standing: BTreeSet<String> = writes
                .into_iter()
                .filter(|(entry, _)| !replaced.contains(entry))
                .map(|(_, value)| value.unwrap_or_else(|| "none".to_owned()))
                .collect();
            if standing != BTreeSet::from(["none".to_owned()]) {
                shown.insert(field, standing);
            }
        }
        shown
    }

    fn changes<'a>(&'a self, id: &'a str) -> impl Iterator<Item = (&'a EntryId, &'a Change)> {
        self.0
            .iter()
            .filter_map(|(entry, known)| Some((entry, known.change.as_ref()?)))
            .filter(move |(_, change)| &*change.ty.name == "Row" && change.subject == entity(id))
    }

    fn check(&self, histories: &Histories, users: &[&str], count: usize) {
        let undos = self.undos();
        let cancels = |tx: &str| undos.iter().any(|(undone, by)| undone == tx || by == tx);
        let undone = |tx: &str| undos.iter().any(|(undone, _)| undone == tx);
        let mut open: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for tx in (0..count).map(|name| format!("t{name}")) {
            let parts = self.parts(&tx);
            let expected = if parts.is_empty() {
                Err(Refusal::Unknown)
            } else if self.user(&tx).is_none() {
                Err(Refusal::Unfinished)
            } else if undone(&tx) {
                Err(Refusal::Undone)
            } else {
                open.entry(self.user(&tx).unwrap())
                    .or_default()
                    .insert(tx.clone());
                Ok(())
            };
            assert_eq!(histories.check(&tx), expected, "{tx}");
            let Ok(plan) = histories.plan(&tx, &[], level) else {
                continue;
            };
            for row in plan {
                self.check_row(&tx, &row, &cancels);
            }
        }
        for user in users {
            let listed = list(histories, user);
            let expected = open.remove(user).unwrap_or_default();
            assert_eq!(listed.iter().cloned().collect::<BTreeSet<_>>(), expected);
            for (at, newer) in listed.iter().enumerate() {
                for older in &listed[at + 1..] {
                    let after = |one: &str, other: &str| {
                        self.parts(one).iter().all(|part| {
                            self.parts(other)
                                .iter()
                                .all(|other| self.0[part].knew.contains(other))
                        })
                    };
                    assert!(!after(older, newer), "{older} came after {newer}");
                }
            }
        }
    }

    fn check_row(&self, tx: &str, row: &RowPlan, cancels: &dyn Fn(&str) -> bool) {
        let id = id_of(row);
        let parts: Vec<(&EntryId, &Change)> = self
            .changes(id)
            .filter(|(_, change)| tx_of(change) == tx)
            .collect();
        let is_part = |entry: &EntryId| parts.iter().any(|(part, _)| *part == entry);
        let follows = |entry: &EntryId| parts.iter().any(|(p, _)| self.0[entry].knew.contains(p));
        let precedes = |entry: &EntryId| parts.iter().any(|(p, _)| self.0[p].knew.contains(entry));
        let before = self.shown(id, &|entry| !is_part(entry) && !follows(entry));
        let last = self.shown(id, &|entry| {
            is_part(entry) || !follows(entry) || precedes(entry)
        });
        assert_eq!(sides(&row.before), before, "{tx} {id} before");
        assert_eq!(sides(&row.last), last, "{tx} {id} last");
        let fields: BTreeSet<String> = parts.iter().flat_map(|(_, c)| fields_of(c)).collect();
        let made = fields.contains("id")
            && !self
                .shown(id, &|e| !is_part(e) && precedes(e) && !follows(e))
                .contains_key("id");
        let blocked = self.changes(id).any(|(entry, change)| {
            let meets = made || fields_of(change).iter().any(|f| fields.contains(f));
            tx_of(change) != tx
                && !cancels(tx_of(change))
                && (follows(entry) || (!precedes(entry) && meets))
        });
        assert_eq!(row.blocking.is_some(), blocked, "{tx} {id}");
    }
}

fn tx_of(change: &Change) -> &str {
    change
        .origin
        .as_ref()
        .map_or("", |origin| &origin.transaction)
}

fn fields_of(change: &Change) -> Vec<String> {
    match &change.edit {
        Edit::Fields(edits) => edits.edits().iter().map(|e| e.field.to_string()).collect(),
        Edit::Remove(_) => Vec::new(),
    }
}

/// What `change` names, in one field or in all.
fn seen(change: &Change, field: Option<&str>) -> Vec<EntryId> {
    let Edit::Fields(edits) = &change.edit else {
        return Vec::new();
    };
    edits
        .edits()
        .iter()
        .filter(|edit| field.is_none_or(|field| *edit.field == *field))
        .flat_map(|edit| edit.seen.entries().iter().copied())
        .collect()
}

fn sides(fields: &[(Box<str>, Shown)]) -> BTreeMap<String, BTreeSet<String>> {
    let text = |value: &[u8]| String::from_utf8(value.to_vec()).unwrap();
    fields
        .iter()
        .filter_map(|(field, shown)| {
            let sides = match shown {
                Shown::Value(value) => BTreeSet::from([text(value)]),
                Shown::Collision(sides) => sides
                    .iter()
                    .map(|side| {
                        side.value
                            .as_deref()
                            .map_or_else(|| "none".to_owned(), text)
                    })
                    .collect(),
                _ => return None,
            };
            Some((field.to_string(), sides))
        })
        .collect()
}

fn shuffle(draws: &mut Draws, records: &mut [Record]) {
    for at in (1..records.len()).rev() {
        records.swap(at, draws.below(at + 1));
    }
}

/// Plays one history on three nodes, and gives how many undos were made.
fn play(seed: u64) -> usize {
    let mut draws = Draws(seed);
    let mut mesh = Mesh::new(3);
    let users = ["ann", "ben"];
    let mut names = 0;
    let mut undone = 0;
    let mut running: Vec<(By, BTreeSet<usize>)> = Vec::new();
    for step in 0..15 + draws.below(20) {
        let at = draws.below(3);
        let clock = mesh.clocks[at].get() + u64::try_from(draws.below(50)).unwrap();
        mesh.clocks[at].set(if draws.below(10) == 0 { 1 } else { clock });
        match draws.below(12) {
            0..=3 => {
                let (from, count) = (draws.below(3), 1 + draws.below(12));
                if from != at {
                    mesh.deliver(from, at, count);
                }
            }
            4 | 5 => {
                running.push((
                    by(&format!("t{names}"), users[draws.below(2)]),
                    BTreeSet::new(),
                ));
                names += 1;
            }
            6..=9 if !running.is_empty() => {
                let index = draws.below(running.len());
                let (by, nodes) = &mut running[index];
                let id = format!("r{}", draws.below(3));
                let field = ["a", "b", "c"][draws.below(3)];
                mesh.set(at, by, &id, &[(field, &format!("{}", draws.below(3)))]);
                nodes.insert(at);
                if draws.below(2) == 0 {
                    let (by, nodes) = running.swap_remove(index);
                    for at in nodes {
                        mesh.finish(at, &by);
                    }
                }
            }
            _ => {
                let user = users[draws.below(2)];
                let open = list(&mesh.histories(at), user);
                if !open.is_empty() {
                    let tx = &open[draws.below(open.len().min(3))];
                    let wanted: Vec<_> = mesh
                        .histories(at)
                        .plan(tx, &[], level)
                        .unwrap()
                        .into_iter()
                        .map(|row| (id_of(&row).to_owned(), present(row.before)))
                        .collect();
                    if mesh.undo(at, user, tx, &format!("u{step}")).is_ok() {
                        undone += 1;
                        for (id, before) in wanted {
                            assert_eq!(displayed(&mesh.shown(at, &id)), displayed(&before));
                        }
                        assert!(mesh.histories(at).is_undone(tx));
                    }
                }
            }
        }
        if draws.below(6) == 0 {
            Sets::of(&mesh.records(at)).check(&mesh.histories(at), &users, names);
        }
    }
    mesh.share();
    let sets = Sets::of(&mesh.records(0));
    for at in 0..3 {
        assert_eq!(mesh.ids(at), mesh.ids(0));
        let mut records = mesh.records(at);
        shuffle(&mut draws, &mut records);
        sets.check(&Histories::of(mesh.root, records), &users, names);
    }
    let lists = |at: usize| users.map(|user| list(&mesh.histories(at), user));
    assert_eq!(lists(0), lists(1));
    assert_eq!(lists(0), lists(2));
    undone
}

#[test]
fn random_histories_of_three_nodes_are_what_the_sets_say() {
    let number = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |text| text.parse().expect("a number"))
    };
    let count = number("MYKO_NODE_STORE_REVERSAL_HISTORIES", 40);
    let first = number("MYKO_NODE_STORE_REVERSAL_SEED", 1);
    let mut undone = 0;
    for seed in first..first + count {
        let played = std::panic::catch_unwind(|| play(seed));
        undone += played.unwrap_or_else(|failure| {
            println!("seed {seed} failed");
            std::panic::resume_unwind(failure);
        });
    }
    println!("{count} histories: {undone} undone");
    assert!(count < 40 || undone > 0);
}
