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
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
};

use myko::item::item_origin;
use myko_entry::{
    ActsFor, Authority, Change, Content, Delivery, Edit, EntryId, FieldEdit, FieldEdits, Finish,
    FoundPrincipal, Keypair, Member, Millis, Motion, NodeList, Opened, Operation, Origin, Part,
    Payload, RecordVersion, Removal, Removed, Roles, Root, Seen, Sequence, Signer as _, Signs,
    Statement, Subject, TypeName, Undoes, WallTime,
};
use myko_journal::{Journal as _, MemoryJournal, Record, Shelf};
use myko_node::{Build, Clock, Draft, Entropy, Env, Identity, Node, Outcome, Shown, Verdict};
use myko_node_store::reversal::{Histories, Refusal, RowPlan, Whose};

const RECEIPT: &str = "TransactionUndo";
const PACKAGE: &str = "reversal-test";

/// The package of the rows that the framework keeps for undo.
fn framework() -> &'static str {
    item_origin(RECEIPT).unwrap().package
}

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
    TypeName::new(framework(), RECEIPT, 1)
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
            let build = Build::opaque().reading(PACKAGE, 1).reading(framework(), 1);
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
            // A node takes entries only of a root that it copies.
            node.want(Root::Principal(owner), [Part::All]).unwrap();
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

    /// One more node, which is on nobody's list.
    fn guest(&mut self) -> usize {
        let at = self.nodes.len();
        let clock = Rc::new(Cell::new(1000));
        let env = Env {
            clock: Box::new(Hand(Rc::clone(&clock))),
            entropy: Box::new(Counted(u64::MAX << 32)),
        };
        let identity = Identity::first(Keypair::from_seed(&[200; 32]));
        let build = Build::opaque().reading(PACKAGE, 1).reading(framework(), 1);
        let mut node = Node::open(identity, MemoryJournal::new(), build, env).unwrap();
        node.want(self.root, [Part::All]).unwrap();
        self.nodes.push(node);
        self.clocks.push(clock);
        self.share();
        at
    }

    /// Writes the field `a` of the row `r`, knowing every change of the row.
    fn write_as_guest(&mut self, guest: usize, acts: EntryId, value: &str) {
        let changes = self.records(guest).into_iter().filter(|record| {
            matches!(record.delivery(), Delivery::Full(entry)
                if matches!(entry.open(), Ok(Opened::Content(Content::Change(change)))
                    if change.ty == row_type()))
        });
        let seen = Seen::new(changes.map(|record| record.header().id()).collect());
        let field = FieldEdit {
            field: "a".into(),
            value: Some(Payload::new(value.as_bytes().to_vec())),
            seen,
        };
        let draft = Draft {
            ty: row_type(),
            subject: entity("r"),
            edit: Edit::Fields(FieldEdits::new(vec![field]).unwrap()),
            authority: Authority::Relaxed,
        };
        self.nodes[guest]
            .write_under(self.root, acts, draft)
            .unwrap();
    }

    fn state(&mut self, at: usize, statement: Statement) -> EntryId {
        let stated = self.nodes[at].state(self.root, statement).unwrap();
        stated.header().id()
    }

    /// All nodes decide that the package is at major 1.
    fn decide_level(&mut self) {
        let raises = [PACKAGE, framework()]
            .into_iter()
            .map(|package| (package.into(), 1))
            .collect();
        let (draft, version) = self.nodes[0].draft_levels(self.root, &raises).unwrap();
        self.decide(0, Motion::from(&draft), version);
    }

    /// Has node `at` ask the voters for `motion`, until it is decided and in
    /// the chain of `at`.
    fn decide(&mut self, at: usize, motion: Motion, version: RecordVersion) {
        let step = self.nodes[at].decide(self.root, motion, version).unwrap();
        let mut decided = matches!(step.outcome, Some(Outcome::Decided { .. }));
        let mut sent: VecDeque<_> = step.send.into_iter().map(|send| (at, send)).collect();
        while let Some((from, (to, message))) = sent.pop_front() {
            let from = self.nodes[from].id();
            let to = self.nodes.iter().position(|node| node.id() == to).unwrap();
            let step = self.nodes[to].answer(from, message).unwrap();
            decided |= matches!(step.outcome, Some(Outcome::Decided { entry: Some(_), .. }));
            sent.extend(step.send.into_iter().map(|send| (to, send)));
        }
        assert!(decided, "the voters did not decide");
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
                undoes: by
                    .undoes
                    .as_deref()
                    .map(|id| Undoes::Transaction(id.into())),
                client: None,
                lineage: Vec::new(),
            }),
        };
        self.nodes[at]
            .write_seen_from(self.root, draft, Some(origin), None)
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
        self.nodes[at]
            .finish_transactions(self.root, vec![finish])
            .unwrap();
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
            .plan(whose(tx, user), &[], level)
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

const fn whose<'a>(transaction: &'a str, user: &'a str) -> Whose<'a> {
    Whose { transaction, user }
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
        let first = histories.plan(whose("first", "ann"), &[], level).unwrap();
        assert!(first[0].blocking.is_some(), "`second` came after it");
        let second = histories.plan(whose("second", "ann"), &[], level).unwrap();
        assert!(second[0].blocking.is_none());
        assert_eq!(present(second[0].before.clone()), row(&[("a", "1")]));
        let ignored = [whose("second", "ann").into()];
        let both = histories
            .plan(whose("first", "ann"), &ignored, level)
            .unwrap();
        assert!(both[0].blocking.is_none(), "both are undone together");
    }
    // The undo is made on the node that did not make the change.
    mesh.undo(0, "ann", "second", "u").unwrap();
    mesh.share();
    for at in 0..2 {
        assert_eq!(mesh.shown(at, "r"), row(&[("a", "1")]));
        assert_eq!(list(&mesh.histories(at), "ann"), ["first"]);
        assert_eq!(
            mesh.histories(at).plan(whose("second", "ann"), &[], level),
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

fn decide_field(mesh: &mut Mesh, at: usize, field: &str, value: &str, version: u64) {
    let motion = Motion {
        ty: row_type(),
        subject: entity("r"),
        edit: values([(field, Some(value))].into_iter()),
        ready: Vec::new(),
    };
    mesh.decide(at, motion, RecordVersion(version));
}

#[test]
fn what_the_voters_decided_is_in_the_way_and_is_never_undone() {
    let mut mesh = Mesh::new(2);
    mesh.edit(0, &by("made", "ann"), "r", &[("a", "1"), ("b", "1")]);
    mesh.edit(0, &by("mine", "ann"), "r", &[("a", "2")]);
    mesh.share();
    decide_field(&mut mesh, 1, "a", "7", 1);
    mesh.share();
    for at in 0..2 {
        assert_eq!(list(&mesh.histories(at), "ann"), ["mine", "made"]);
        assert!(mesh.undo(at, "ann", "mine", "u").is_err());
        assert_eq!(mesh.shown(at, "r"), row(&[("a", "7"), ("b", "1")]));
    }
    // What came after the decision is undone around it.
    mesh.edit(0, &by("later", "ann"), "r", &[("a", "3"), ("b", "3")]);
    mesh.share();
    assert_eq!(mesh.shown(1, "r"), row(&[("a", "7"), ("b", "3")]));
    mesh.undo(1, "ann", "later", "v").unwrap();
    mesh.share();
    for at in 0..2 {
        assert_eq!(mesh.shown(at, "r"), row(&[("a", "7"), ("b", "1")]));
    }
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
        mesh.histories(0).plan(whose("both", "ann"), &[], level),
        Err(Refusal::Unfinished)
    );
    assert!(list(&mesh.histories(0), "ann").is_empty());
    mesh.finish(1, &both);
    mesh.share();
    mesh.undo(1, "ann", "both", "u").unwrap();
    mesh.share();
    for at in 0..2 {
        assert_eq!(mesh.shown(at, "r"), row(&[("a", "1"), ("b", "1")]));
        assert!(mesh.histories(at).is_undone(whose("both", "ann")));
    }
}

#[test]
fn a_change_after_the_end_of_its_transaction_is_no_part_of_it() {
    let mut mesh = Mesh::new(1);
    let ann = by("made", "ann");
    mesh.edit(0, &ann, "a", &[("title", "one")]);
    mesh.set(0, &ann, "b", &[("title", "two")]);
    let first = whose("made", "ann");
    for _ in 0..2 {
        let histories = mesh.histories(0);
        assert_eq!(histories.check(first), Ok(()));
        let plan = histories.plan(first, &[], level).unwrap();
        assert_eq!(plan.iter().map(id_of).collect::<Vec<_>>(), ["a"]);
        assert_eq!(plan[0].blocking, None);
        mesh.finish(0, &ann);
    }
    // On a row of the transaction it is in the way.
    mesh.set(0, &ann, "a", &[("title", "three")]);
    let plan = mesh.histories(0).plan(first, &[], level).unwrap();
    assert!(plan[0].blocking.is_some());
}

/// Two users who choose one id make two transactions.
#[test]
fn two_users_with_one_id_have_a_transaction_each() {
    let mut mesh = Mesh::new(2);
    mesh.edit(0, &by("both", "ann"), "a", &[("title", "one")]);
    mesh.edit(1, &by("both", "ben"), "b", &[("title", "two")]);
    mesh.share();
    for user in ["ann", "ben"] {
        assert_eq!(list(&mesh.histories(0), user), ["both"]);
    }
    mesh.undo(0, "ann", "both", "undo").unwrap();
    mesh.share();
    let histories = mesh.histories(1);
    assert!(list(&histories, "ann").is_empty());
    assert_eq!(list(&histories, "ben"), ["both"]);
    assert_eq!(displayed(&mesh.shown(1, "b"))["title"], "two");
}

/// What the same user did between two changes of a transaction is not in its
/// way, and what another user did is.
#[test]
fn a_change_between_two_of_a_transaction_is_in_the_way_when_it_is_another_users() {
    for (other, blocks) in [("ann", false), ("ben", true)] {
        let mut mesh = Mesh::new(1);
        let long = by("long", "ann");
        mesh.set(0, &long, "a", &[("title", "one")]);
        mesh.edit(0, &by("quick", other), "a", &[("title", "two")]);
        mesh.edit(0, &long, "a", &[("title", "three")]);
        let histories = mesh.histories(0);
        let plan = histories.plan(whose("long", "ann"), &[], level).unwrap();
        assert_eq!(plan[0].blocking.is_some(), blocks, "{other}");
        let plan = histories.plan(whose("quick", other), &[], level).unwrap();
        assert!(plan[0].blocking.is_some());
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
        ty: TypeName::new(framework(), "UndoHistoryBoundary", 1),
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
        .write_seen_from(mesh.root, draft, Some(origin), None)
        .unwrap();
    mesh.edit(0, &by("after", "ann"), "a", &[("title", "three")]);
    mesh.share();
    let histories = mesh.histories(1);
    assert_eq!(
        histories.check(whose("before", "ann")),
        Err(Refusal::BeforeBoundary)
    );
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
        Histories::of(mesh.root, records).check(whose("made", "ann"))
    };
    assert_eq!(of(None), Ok(()));
    for shelf in [Shelf::Quarantined, Shelf::Held] {
        assert_eq!(of(Some(shelf)), Err(Refusal::Unknown));
    }
}

/// Two nodes of the owner, a guest that may act for the owner by a statement,
/// and a row that the owner made.
fn with_a_guest() -> (Mesh, usize, EntryId) {
    let mut mesh = Mesh::new(2);
    let guest = mesh.guest();
    let Root::Principal(principal) = mesh.root else {
        panic!("the root is the owner");
    };
    mesh.edit(0, &by("made", "ann"), "r", &[("a", "1")]);
    let acts = ActsFor {
        node: mesh.nodes[guest].id(),
        principal,
        not_before: None,
        not_after: None,
    };
    let acts = mesh.state(0, Statement::ActsFor(acts));
    mesh.share();
    (mesh, guest, acts)
}

/// A guest writes under a statement for as long as nobody withdraws it, and its
/// writes are part of no transaction. A transaction of the owner's writes over
/// one of them.
///
/// Once the statement is withdrawn, the guest's write is not there. The
/// owner's knew the value below it only through that write, so the two are a
/// collision, and the undo is refused. An undo that was made before stands,
/// and so does the guest's value, which it put back as a change of its own.
/// The same collision shows beside it.
#[test]
fn an_undo_over_withdrawn_work_is_refused_and_one_made_before_stands() {
    for withdrawn_first in [true, false] {
        let (mut mesh, guest, acts) = with_a_guest();
        mesh.write_as_guest(guest, acts, "2");
        // A guest says of no transaction that it is at its end.
        let finish = Finish {
            transaction: "mine".into(),
            user: "ann".into(),
        };
        let refused = mesh.nodes[guest].finish_transactions(mesh.root, vec![finish]);
        assert!(refused.is_err());
        mesh.share();
        assert_eq!(mesh.shown(1, "r"), row(&[("a", "2")]));
        mesh.edit(1, &by("mine", "ann"), "r", &[("a", "3")]);
        mesh.share();

        let removal = Removal::new(Removed::Statement(acts), Vec::new()).unwrap();
        let left = if withdrawn_first { "3" } else { "2" };
        if !withdrawn_first {
            mesh.undo(1, "ann", "mine", "u").unwrap();
            mesh.share();
            assert_eq!(mesh.shown(0, "r"), row(&[("a", "2")]));
        }
        mesh.state(0, Statement::Removal(removal));
        mesh.share();
        for at in 0..2 {
            let shown = mesh.shown(at, "r");
            let Shown::Collision(sides) = &shown["a"] else {
                panic!("a collision, and not {shown:?}");
            };
            let sides: Vec<_> = sides.iter().map(|side| side.value.as_deref()).collect();
            assert_eq!(sides, [Some(left.as_bytes()), Some(b"1")]);
            if withdrawn_first {
                assert!(mesh.undo(at, "ann", "mine", "v").is_err());
                assert_eq!(mesh.shown(at, "r"), shown);
            }
        }
    }
}

/// A guest's write that nobody wrote over is in the way of an undo until the
/// guest's right is withdrawn.
#[test]
fn withdrawn_work_is_in_the_way_of_no_undo() {
    let (mut mesh, guest, acts) = with_a_guest();
    mesh.edit(1, &by("mine", "ann"), "r", &[("a", "3")]);
    mesh.share();
    mesh.write_as_guest(guest, acts, "2");
    mesh.share();
    assert!(mesh.undo(1, "ann", "mine", "u").is_err());
    let removal = Removal::new(Removed::Statement(acts), Vec::new()).unwrap();
    mesh.state(0, Statement::Removal(removal));
    mesh.share();
    mesh.undo(1, "ann", "mine", "v").unwrap();
    mesh.share();
    for at in 0..2 {
        assert_eq!(mesh.shown(at, "r"), row(&[("a", "1")]));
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
        let made = histories.plan(whose("made", "ann"), &[], level).unwrap();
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
        mesh.histories(1).plan(whose("made", "ann"), &[], level),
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
                Opened::Content(Content::FinishedTransactions(found)) => {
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

    /// Whether `id` is a change with the id and the user of `whose`.
    fn has_id_of(&self, id: &EntryId, whose: Whose<'_>) -> bool {
        self.0[id].change.as_ref().is_some_and(|change| {
            tx_of(change) == whose.transaction && user_of(change) == whose.user
        })
    }

    /// Whether the statement in entry `end` is one that `whose` is at its end,
    /// with a change of it before.
    fn ends(&self, end: &Known, whose: Whose<'_>) -> bool {
        end.finished
            .iter()
            .any(|(tx, user)| tx == whose.transaction && user == whose.user)
            && self.0.iter().any(|(id, entry)| {
                entry.chain == end.chain && entry.number < end.number && self.has_id_of(id, whose)
            })
    }

    fn is_part(&self, id: &EntryId, whose: Whose<'_>) -> bool {
        let part = &self.0[id];
        self.has_id_of(id, whose)
            && !self.0.values().any(|end| {
                end.chain == part.chain && end.number < part.number && self.ends(end, whose)
            })
    }

    fn parts(&self, whose: Whose<'_>) -> Vec<EntryId> {
        let ids = self.0.keys().copied();
        ids.filter(|id| self.is_part(id, whose)).collect()
    }

    fn is_complete(&self, whose: Whose<'_>) -> bool {
        self.parts(whose).iter().all(|part| {
            let part = &self.0[part];
            self.0.values().any(|end| {
                end.chain == part.chain && end.number > part.number && self.ends(end, whose)
            })
        })
    }

    /// Each finished undo and its user, with what it undid.
    fn undos(&self) -> BTreeSet<(String, String, String)> {
        self.0
            .iter()
            .filter_map(|(id, entry)| Some((id, entry.change.as_ref()?)))
            .filter(|(id, change)| {
                let by = whose(tx_of(change), user_of(change));
                &*change.ty.name == RECEIPT
                    && undoes(change)
                    && self.is_part(id, by)
                    && self.is_complete(by)
            })
            .map(|(_, change)| {
                let Subject::Entity(id) = &change.subject else {
                    panic!("a receipt is a row");
                };
                let by = (tx_of(change).to_owned(), user_of(change).to_owned());
                (id.to_string(), by.0, by.1)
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

    fn check(&self, histories: &Histories, users: &[&str], names: &[String]) {
        let undos = self.undos();
        let mut open: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (tx, user) in names
            .iter()
            .flat_map(|tx| users.iter().map(move |user| (tx, *user)))
        {
            let of = whose(tx, user);
            let parts = self.parts(of);
            let expected = if parts.is_empty() {
                Err(Refusal::Unknown)
            } else if parts
                .iter()
                .any(|part| undoes(self.0[part].change.as_ref().unwrap()))
            {
                Err(Refusal::Undo)
            } else if !self.is_complete(of) {
                Err(Refusal::Unfinished)
            } else if undos
                .iter()
                .any(|(undone, _, by)| undone == tx && by == user)
            {
                Err(Refusal::Undone)
            } else {
                open.entry(user).or_default().insert(tx.clone());
                Ok(())
            };
            assert_eq!(histories.check(of), expected, "{of:?}");
            let Ok(plan) = histories.plan(of, &[], level) else {
                continue;
            };
            for row in plan {
                self.check_row(of, &row, &undos);
            }
        }
        for user in users {
            let listed = list(histories, user);
            let expected = open.remove(user).unwrap_or_default();
            assert_eq!(listed.iter().cloned().collect::<BTreeSet<_>>(), expected);
            for (at, newer) in listed.iter().enumerate() {
                for older in &listed[at + 1..] {
                    let after = |one: &str, other: &str| {
                        self.parts(whose(one, user)).iter().all(|part| {
                            self.parts(whose(other, user))
                                .iter()
                                .all(|other| self.0[part].knew.contains(other))
                        })
                    };
                    assert!(!after(older, newer), "{older} came after {newer}");
                }
            }
        }
    }

    fn check_row(&self, of: Whose<'_>, row: &RowPlan, undos: &BTreeSet<(String, String, String)>) {
        let id = id_of(row);
        let parts: Vec<(&EntryId, &Change)> = self
            .changes(id)
            .filter(|(entry, _)| self.is_part(entry, of))
            .collect();
        let is_part = |entry: &EntryId| parts.iter().any(|(part, _)| *part == entry);
        let follows = |entry: &EntryId| parts.iter().any(|(p, _)| self.0[entry].knew.contains(p));
        let precedes = |entry: &EntryId| parts.iter().any(|(p, _)| self.0[p].knew.contains(entry));
        let before = self.shown(id, &|entry| !is_part(entry) && !follows(entry));
        let last = self.shown(id, &|entry| {
            is_part(entry) || !follows(entry) || precedes(entry)
        });
        assert_eq!(sides(&row.before), before, "{of:?} {id} before");
        assert_eq!(sides(&row.last), last, "{of:?} {id} last");
        let fields: BTreeSet<String> = parts.iter().flat_map(|(_, c)| fields_of(c)).collect();
        let made = fields.contains("id")
            && !self
                .shown(id, &|e| !is_part(e) && precedes(e) && !follows(e))
                .contains_key("id");
        let blocked = self.changes(id).any(|(entry, change)| {
            let meets = made || fields_of(change).iter().any(|f| fields.contains(f));
            let by = whose(tx_of(change), user_of(change));
            let is_in = self.is_part(entry, by);
            let cancels = undos.iter().any(|(undone, undo, user)| {
                user == by.user
                    && ((undone == by.transaction && is_in)
                        || (undo == by.transaction && (is_in || undoes(change))))
            });
            let in_the_way = match (follows(entry), precedes(entry)) {
                (true, true) => by.user != of.user,
                (follows, precedes) => follows || (!precedes && meets),
            };
            !is_part(entry) && !cancels && in_the_way
        });
        assert_eq!(row.blocking.is_some(), blocked, "{of:?} {id}");
    }
}

fn user_of(change: &Change) -> &str {
    let operation = change
        .origin
        .as_ref()
        .and_then(|origin| origin.operation.as_ref());
    operation
        .and_then(|operation| operation.user.as_deref())
        .unwrap_or_default()
}

fn undoes(change: &Change) -> bool {
    let operation = change
        .origin
        .as_ref()
        .and_then(|origin| origin.operation.as_ref());
    operation.is_some_and(|operation| operation.undoes.is_some())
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
    let mut names: Vec<String> = Vec::new();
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
                // Some choose an id that is taken, also that of an undo.
                let fresh = names.is_empty() || draws.below(4) > 0;
                if fresh {
                    names.push(format!("t{}", names.len()));
                }
                let name = if fresh {
                    names.len() - 1
                } else {
                    draws.below(names.len())
                };
                running.push((by(&names[name], users[draws.below(2)]), BTreeSet::new()));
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
                        .plan(whose(tx, user), &[], level)
                        .unwrap()
                        .into_iter()
                        .map(|row| (id_of(&row).to_owned(), present(row.before)))
                        .collect();
                    if mesh.undo(at, user, tx, &format!("u{step}")).is_ok() {
                        undone += 1;
                        names.push(format!("u{step}"));
                        for (id, before) in wanted {
                            assert_eq!(displayed(&mesh.shown(at, &id)), displayed(&before));
                        }
                        assert!(mesh.histories(at).is_undone(whose(tx, user)));
                    }
                }
            }
        }
        if draws.below(6) == 0 {
            Sets::of(&mesh.records(at)).check(&mesh.histories(at), &users, &names);
        }
    }
    mesh.share();
    let sets = Sets::of(&mesh.records(0));
    for at in 0..3 {
        assert_eq!(mesh.ids(at), mesh.ids(0));
        let mut records = mesh.records(at);
        shuffle(&mut draws, &mut records);
        sets.check(&Histories::of(mesh.root, records), &users, &names);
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
