//! A store is handed anything at all, and another one is not. What only the
//! people of the first one may write is the same on both, before and after
//! every start.
//!
//! `MYKO_NODE_STORE_FOREIGN_HISTORIES` sets how many histories are played, and
//! `MYKO_NODE_STORE_FOREIGN_SEED` the first seed. A failure names its seed.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::print_stdout
)]

mod common;
mod outside;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko::{
    identity::UserId,
    prelude::*,
    wire::{MEvent, MEventType},
};
use myko_entry::{
    Access, Began, Commands, Content, Finish, FinishedTransactions, FoundThing, Grant, Group,
    Holder, NodeId, PrincipalId, Root, Scope, Signer as _, Statement, TypeName,
};
use myko_node::{Build, Identity, Node, Verdict};
use myko_permissions as _;
use myko_server::DurableStore as _;
use outside::{
    Fields, Peer, Site, Stranger, accepted, build, draft, here, plan, plan_of_another,
    shared_with_a_peer, step,
};
use serde_json::{Value, json};

/// The types an entry can name, and the ids. The rows of both stores have some
/// of them.
const TYPES: [&str; 8] = [
    "Plan",
    "Step",
    "Part",
    "Board",
    "Draft",
    "Tick",
    "PermissionRole",
    "PermissionAuthority",
];
const IDS: [&str; 9] = ["p", "own", "o0", "o1", "d", "d1", "role", "fresh", ""];
const VALUES: [&str; 9] = [
    "\"n\"",
    "\"one\"",
    "\"p\"",
    "\"own\"",
    "\"o0\"",
    "null",
    "7",
    "[]",
    "{not json",
];

fn number(name: &str, or: u64) -> u64 {
    std::env::var(name).map_or(or, |value| value.parse().expect("a number"))
}

struct Draws(u64);

impl Draws {
    const fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from((self.next() >> 8) % u64::try_from(bound).unwrap()).unwrap()
    }

    fn one_in(&mut self, bound: usize) -> bool {
        self.below(bound) == 0
    }

    fn of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())]
    }

    fn shuffle<T>(&mut self, all: &mut [T]) {
        for at in (1..all.len()).rev() {
            all.swap(at, self.below(at + 1));
        }
    }
}

/// What the test compares: every row that nobody but this store may write,
/// what it was, and whose transactions there are.
#[derive(Debug, PartialEq)]
struct Shown {
    rows: BTreeMap<String, Value>,
    histories: BTreeMap<String, Vec<String>>,
    transactions: Vec<String>,
    interrupted: usize,
}

fn shown(site: &Site) -> Shown {
    let ctx = site.ctx();
    let mut rows = BTreeMap::new();
    let mut histories = BTreeMap::new();
    for ty in ["Draft", "Tick", "PermissionRole", "PermissionAuthority"] {
        let all = ctx.registry.get(ty);
        for (id, row) in all.into_iter().flat_map(|all| all.snapshot()) {
            rows.insert(format!("{ty} {id}"), row.to_value());
        }
    }
    for (ty, id) in [("Plan", "own"), ("Step", "o0"), ("Step", "o1")] {
        let row = ctx
            .registry
            .get(ty)
            .and_then(|all| all.get_value(&Arc::from(id)));
        if let Some(row) = row {
            rows.insert(format!("{ty} {id}"), row.to_value());
        }
        histories.insert(format!("{ty} {id}"), site.history(ty, id));
    }
    for id in IDS {
        histories.insert(format!("Draft {id}"), site.history("Draft", id));
        histories.insert(format!("Role {id}"), site.history("PermissionRole", id));
    }
    let history = site.store().history().unwrap();
    let transactions = history.user_transaction_page(&UserId::from("ann"), None, 200);
    Shown {
        rows,
        histories,
        transactions: transactions
            .unwrap()
            .into_iter()
            .map(|found| found.transaction_id.to_string())
            // Both of these the setup makes.
            .filter(|id| id != "t-plan")
            .collect(),
        interrupted: ctx.interrupted_commands().len(),
    }
}

/// Everybody who sends something.
struct World {
    draws: Draws,
    /// It may write under the shared root.
    peer: Stranger,
    /// The same key, on another machine. Their chains fork.
    forks: Option<Stranger>,
    /// The roots of other people, and who writes there.
    others: Vec<(Peer, Root, TypeName)>,
    strangers: Vec<Stranger>,
    /// The shared root of the peer, a root that is the store's alone, and its
    /// private one.
    shared: Root,
    roots: Vec<Root>,
    /// All that was sent, to send some of it again.
    sent: Vec<Vec<u8>>,
}

impl World {
    fn owner(&self) -> PrincipalId {
        let Root::Principal(owner) = self.roots[0] else {
            panic!("the private root comes first");
        };
        owner
    }

    fn ty(&mut self) -> TypeName {
        let name = self.draws.of(&TYPES);
        let ty = here(name);
        match self.draws.below(12) {
            0 => TypeName {
                major: ty.major + 1,
                ..ty
            },
            1 => TypeName {
                name: "NoSuchType".into(),
                ..ty
            },
            2 => TypeName {
                package: "no-such-package".into(),
                ..ty
            },
            _ => ty,
        }
    }

    /// Some fields, among them often those that a row of these types has.
    fn fields(&mut self, id: &str) -> Vec<(&'static str, String)> {
        let mut found = vec![("name", self.draws.of(&VALUES).to_owned())];
        if !self.draws.one_in(4) {
            found.push(("id", format!("\"{id}\"")));
        } else if self.draws.one_in(2) {
            found.push(("id", self.draws.of(&VALUES).to_owned()));
        }
        for field in ["planId", "stepId", "authorityId", "enabled", "rules"] {
            if self.draws.one_in(3) {
                found.push((field, self.draws.of(&VALUES).to_owned()));
            }
        }
        found
    }

    /// What a stranger can say besides changes.
    fn content(&mut self, by: NodeId) -> Content {
        let group = Group([u8::try_from(self.draws.below(4)).unwrap(); 16]);
        let owner = self.owner();
        match self.draws.below(4) {
            0 => {
                let began = Began {
                    command: group,
                    name: "Theirs".into(),
                    transaction: "t-draft".into(),
                    user: Some("ann".into()),
                    entries: vec![(1, 1)],
                };
                Content::Commands(Commands::new(by, vec![began], vec![], vec![]).unwrap())
            }
            1 => {
                let finish = Finish {
                    transaction: "t-own".into(),
                    user: "ann".into(),
                };
                let finished = FinishedTransactions::new(by, vec![finish]);
                Content::FinishedTransactions(finished.unwrap())
            }
            2 => Content::FoundThing(FoundThing {
                owner,
                ty: self.ty(),
            }),
            _ => Content::Statement(Box::new(Statement::Grant(Grant {
                holder: Holder::Node(by),
                access: Access::Write,
                scope: Scope::Root,
                not_before: None,
                not_after: None,
            }))),
        }
    }

    /// One entry, or what looks like one.
    fn entry(&mut self) -> Vec<u8> {
        let id = self.draws.of(&IDS);
        let fields = self.fields(id);
        let fields: Vec<_> = fields.iter().map(|(name, it)| (*name, &**it)).collect();
        let fields: Fields<'_> = &fields;
        match self.draws.below(10) {
            0 if !self.sent.is_empty() => {
                // Bytes that are not what was sent.
                let mut bytes = self.sent[self.draws.below(self.sent.len())].clone();
                match self.draws.below(3) {
                    0 => bytes.truncate(self.draws.below(bytes.len() + 1)),
                    1 => bytes.push(0),
                    _ if !bytes.is_empty() => {
                        let at = self.draws.below(bytes.len());
                        bytes[at] ^= 1 << self.draws.below(8);
                    }
                    _ => {}
                }
                bytes
            }
            1 => (0..self.draws.below(200))
                .map(|_| self.draws.next().to_le_bytes()[0])
                .collect(),
            2..=5 => {
                let ty = self.ty();
                let owner = self.owner();
                let is_other = self.draws.one_in(8);
                let peer = match &mut self.forks {
                    Some(other) if is_other => other,
                    _ => &mut self.peer,
                };
                if self.draws.one_in(6) {
                    peer.remove(self.shared, owner, ty, id)
                } else {
                    peer.change(self.shared, owner, ty, id, fields)
                }
            }
            6 => {
                let at = self.draws.below(self.others.len());
                let (other, root, ty) = &mut self.others[at];
                let ty = if self.draws.one_in(2) {
                    ty.clone()
                } else {
                    TypeName {
                        major: ty.major,
                        // Those of the package that has a level there.
                        ..here(self.draws.of(&TYPES[..6]))
                    }
                };
                other.write(*root, ty, id, fields)
            }
            _ => {
                let at = self.draws.below(self.strangers.len());
                let root = self.draws.of(&self.roots);
                let ty = self.ty();
                let owner = self.owner();
                if self.draws.one_in(3) {
                    let by = NodeId::of_first_key(&self.strangers[at].key.public());
                    let content = self.content(by);
                    self.strangers[at].says(root, &content)
                } else {
                    self.strangers[at].change(root, owner, ty, id, fields)
                }
            }
        }
    }

    /// What one call brings: some of it twice, in any order.
    fn call(&mut self) -> Vec<Vec<u8>> {
        let mut entries: Vec<_> = (0..self.draws.below(12)).map(|_| self.entry()).collect();
        self.sent.extend(entries.iter().cloned());
        for _ in 0..self.draws.below(4) {
            if !self.sent.is_empty() {
                entries.push(self.sent[self.draws.below(self.sent.len())].clone());
            }
        }
        if self.draws.one_in(3) {
            self.draws.shuffle(&mut entries);
        }
        entries
    }
}

/// The rows that both stores begin with.
fn furnish(site: &Site) {
    site.run("ann", "t-own", |run| {
        run.emit_set(&plan("own", "one")).unwrap();
        run.emit_set(&step("o0", "own", "one")).unwrap();
        run.emit_set(&step("o1", "own", "one")).unwrap();
    });
    let authority = json!({
        "id": "a", "revision": 1, "changeId": "x", "reason": "r", "mode": "Bootstrap",
        "actor": { "Operator": { "identity": "x" } },
    });
    let role = json!({
        "id": "role", "authorityId": "a", "name": "r", "enabled": true, "rules": []
    });
    for (ty, row) in [("PermissionAuthority", authority), ("PermissionRole", role)] {
        let event = MEvent::set_from_value(ty, row, "h");
        site.store().persister().persist(event).unwrap();
    }
    site.flush();
}

/// The same work on both stores.
fn work(draws: &mut Draws, step_at: usize, sites: [&Site; 2], done: &mut Vec<String>) {
    let tx = format!("t{step_at}");
    let (kind, id, name) = (
        draws.below(6),
        draws.below(3),
        format!("v{}", draws.below(3)),
    );
    if kind == 0 && !done.is_empty() {
        let undone = done[draws.below(done.len())].clone();
        let [one, two] = sites.map(|site| site.undo(&undone, &tx));
        assert_eq!(one, two, "the undo of {undone}");
        return;
    }
    let gone = draws.one_in(4);
    for site in sites {
        site.run("ann", &tx, |run| match (kind, gone) {
            (1 | 2, _) => run
                .emit_set(&step(["o0", "o1", "o0"][id], "own", &name))
                .unwrap(),
            (3, _) => run.emit_set(&plan("own", &name)).unwrap(),
            (_, true) => run
                .emit_del(&draft(["d", "d1", "fresh"][id], &name))
                .unwrap(),
            (_, false) => run
                .emit_set(&draft(["d", "d1", "fresh"][id], &name))
                .unwrap(),
        });
    }
    done.push(tx);
}

fn play(seed: u64, told: &mut BTreeSet<&'static str>) {
    let mut draws = Draws(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let (mut site, peer, shared) = shared_with_a_peer(&format!("fr-one-{seed}"));
    let mut twin = Site::new(&format!("fr-two-{seed}"));
    twin.run("ann", "t-draft", |run| {
        run.emit_set(&draft("d", "mine")).unwrap();
    });
    furnish(&site);
    furnish(&twin);
    twin.restart();
    let private = Root::Principal(site.owner());
    let own = site.root_of("Plan", "own");

    let ours = here("Plan");
    let next = TypeName {
        major: ours.major + 1,
        ..ours.clone()
    };
    let (other, root) = plan_of_another(&mut site, build(), ours.clone());
    accepted(&site.receive(other.entries()));
    let mut others = vec![(other, root, ours.clone())];
    // One whose build is newer.
    let mut newer = Peer::reading(22, Build::opaque().reading(&ours.package, next.major));
    let person = newer.person();
    let (thing, _) = newer.node.found_thing(person, next.clone()).unwrap();
    site.wants(&[Root::Principal(person), Root::Thing(thing)]);
    site.receive(newer.entries());
    others.push((newer, Root::Thing(thing), next));

    // Two with one key, whose chains fork wherever both write.
    let strangers = [1, 1, 2].map(|at| Stranger::new(seed * 10 + at));
    let roots = vec![private, own, shared, Root::Thing(thing), root];
    let forks = draws.one_in(3).then(|| Stranger::granted(&peer, shared));
    let peer = Stranger::granted(&peer, shared);
    let mut world = World {
        draws: Draws(draws.next() | 1),
        peer,
        forks,
        others,
        strangers: strangers.into(),
        shared,
        roots,
        sent: Vec::new(),
    };
    // A copy of this store's own node that went on by itself.
    let mut copy = Node::open(
        Identity::first(common::key_of(&site.path)),
        site.disk.records(),
        build(),
        common::fixed_env(),
    )
    .unwrap();

    let mut done = Vec::new();
    for at in 0..12 + draws.below(12) {
        match draws.below(6) {
            0 | 1 => work(&mut draws, at, [&site, &twin], &mut done),
            2 if draws.one_in(2) => {
                site.restart();
                twin.restart();
            }
            2 => {
                site.restart_without_the_index();
                twin.restart_without_the_index();
            }
            3 if draws.one_in(4) => {
                let written = copy.write(private, outside::row_draft("Draft", "d", "copy"));
                let bytes = myko_entry::Delivery::Full(written.unwrap()).encode();
                let verdicts = site.receive(vec![bytes]);
                assert!(
                    !matches!(verdicts[..], [Verdict::Accepted]),
                    "{verdicts:?} for an entry of the store's own key"
                );
            }
            _ => {
                let entries = world.call();
                let verdicts = site.receive(entries);
                told.extend(verdicts.iter().map(kind_of));
            }
        }
        let live = shown(&site);
        assert_eq!(live, shown(&twin), "step {at}");
        assert_eq!(site.store().status().failure, None);
    }
    let live = shown(&site);
    for _ in 0..2 {
        site.restart();
        assert_eq!(shown(&site), live, "after a start");
        site.restart_without_the_index();
        assert_eq!(shown(&site), live, "after a start without the index");
    }
    // Each transaction of the setup can be undone as on the other store.
    for tx in ["t-draft", "t-own"] {
        assert_eq!(
            site.undo(tx, &format!("u-{tx}")),
            twin.undo(tx, &format!("u-{tx}"))
        );
    }
    assert_eq!(shown(&site), shown(&twin));
    let set = MEventType::SET;
    assert_eq!(site.persist(&draft("last", "n"), set), Ok(()));
    site.flush();
}

const fn kind_of(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::Accepted => "accepted",
        Verdict::Withheld => "withheld",
        Verdict::NotCopied(_) => "not copied",
        Verdict::Duplicate => "duplicate",
        Verdict::Pending(_) => "pending",
        Verdict::Unjudged(_) => "unjudged",
        Verdict::Held => "held",
        Verdict::Forked(_) => "forked",
        Verdict::NotInForce(_) => "not in force",
        Verdict::Refused(_) => "refused",
    }
}

#[test]
fn nothing_that_is_received_changes_what_is_this_stores_alone() {
    let first = number("MYKO_NODE_STORE_FOREIGN_SEED", 1);
    let count = number("MYKO_NODE_STORE_FOREIGN_HISTORIES", 60);
    let mut told = BTreeSet::new();
    for seed in first..first + count {
        let played = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            play(seed, &mut told);
        }));
        if let Err(why) = played {
            println!("seed {seed}");
            std::panic::resume_unwind(why);
        }
    }
    println!("{count} histories: {told:?}");
    for kind in ["accepted", "duplicate", "forked", "pending", "refused"] {
        assert!(
            count < 60 || told.contains(kind),
            "nothing was {kind}: {told:?}"
        );
    }
}
