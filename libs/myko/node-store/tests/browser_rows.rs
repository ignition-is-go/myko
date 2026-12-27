//! Rows that a person wrote in a browser, in a store whose types change.
//!
//! The person has no node. The server that holds the store signed them in, took
//! what they wrote and confirmed it with a receipt. Their sign-in is over by
//! the time that a later build opens the store.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod builds;
mod common;

use std::path::Path;

use builds::{Build, Running};
use myko_entry::{
    Access, Authority, Delivery, Edit, EntryId, FieldEdit, FieldEdits, FoundPrincipal, Grant,
    Holder, IssuerKeys, Keypair, Login, Member, Millis, NodeList, Payload, PrincipalId, Right,
    Roles, Root, Scope, Seen, SessionTerms, SignInPage, Signer as _, SignsInFor, Statement,
    Subject, TypeName, WallTime,
};
use myko_journal::{Journal, MemoryJournal};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build as Reads, Clock, Draft, Entropy, Env, Identity, Node, SessionOver, Verdict};
use myko_proof_slice::provider::Provider;
use myko_sign_in::talk::begin;
use serde_json::{Value, json};

/// The notes come along to a later major, and nothing brings `Loose` along to
/// the second.
const NOTES: &str = "fixture-notes";
const UNREAD: &str = "fixture-unread";
const SERVICE: &str = "https://people.example";

fn entries(journal: &impl Journal) -> Vec<Vec<u8>> {
    let mut all = Vec::new();
    for chain in journal.chains().unwrap() {
        let mut number = Some(myko_entry::Sequence::FIRST);
        while let Some(at) = number {
            let found = journal.at(&chain, at).unwrap();
            all.extend(found.iter().map(|record| record.delivery().encode()));
            number = at.next().filter(|_| !found.is_empty());
        }
    }
    all
}

/// A person whom somebody else founded, and what they may write here.
fn person(server: &mut Node<RedbJournal, Keypair>, root: Root) -> PrincipalId {
    let key = Keypair::from_seed(&[21; 32]);
    let journal = MemoryJournal::new();
    let env = common::fixed_env();
    let mut host = Node::open(Identity::first(key), journal, Reads::opaque(), env).unwrap();
    let roles = Roles {
        signs: myko_entry::Signs::Votes,
        hosts_proof_page: false,
    };
    let nodes = NodeList::new(vec![Member {
        node: host.id(),
        key: host.key(),
        roles,
    }]);
    let (person, founding) = host
        .found_principal(FoundPrincipal {
            nodes: nodes.unwrap(),
            recovery: Vec::new(),
            undo_window: Millis(0),
        })
        .unwrap();
    let grant = Statement::Grant(Grant {
        holder: Holder::Principal(person),
        access: Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    server.state(root, grant).unwrap();
    server.want(Root::Principal(person), []).unwrap();
    let taken = server.receive(&Delivery::Full(founding).encode()).unwrap();
    assert_eq!(taken, Verdict::Accepted);
    person
}

/// Signs `person` in at the server for all of `types`. The browser has the key
/// of the seed `[22; 32]`.
fn sign_in(
    server: &mut Node<RedbJournal, Keypair>,
    root: Root,
    person: PrincipalId,
    types: &[TypeName],
) -> EntryId {
    let mut provider = Provider::new(SERVICE);
    let login = Statement::Login(Login {
        principal: person,
        issuer: SERVICE.into(),
        subject: "them".into(),
    });
    let login = server.state(root, login).unwrap().header().id();
    let keys = vec![Provider::key(0).unwrap()];
    let keys = IssuerKeys::new(SERVICE.into(), keys, WallTime(100_000)).unwrap();
    server.state(root, Statement::IssuerKeys(keys)).unwrap();
    let page = Statement::SignInPage(SignInPage {
        node: server.id(),
        issuer: SERVICE.into(),
        client: "page".into(),
        signs_in_for: SignsInFor::Sessions {
            longest: Millis(10_000),
        },
    });
    let page = server.state(root, page).unwrap().header().id();
    let rights = types.iter().map(|ty| Right {
        root,
        ty: ty.clone(),
    });
    let key = Keypair::from_seed(&[22; 32]).public();
    let terms = SessionTerms::new((page, login), key, rights.collect(), WallTime(10_000));
    let now = WallTime(0);
    let token = provider
        .sign_in(&"page".into(), &"them".into(), &terms.nonce(), now)
        .unwrap();
    let Root::Principal(owner) = root else {
        panic!("the store is under its owner");
    };
    let stated = server.sign_ins(&owner).unwrap();
    let session = begin(stated, &server.id(), (terms, token), now, Millis(0)).unwrap();
    let session = server.state(root, Statement::Session(session)).unwrap();
    session.header().id()
}

fn draft(ty: &TypeName, row: &Value) -> Draft {
    let edits = row.as_object().unwrap().iter().map(|(field, value)| {
        let value = value.to_string().into_bytes();
        FieldEdit {
            field: field.as_str().into(),
            value: Some(Payload::new(value)),
            seen: Seen::default(),
        }
    });
    Draft {
        ty: ty.clone(),
        subject: Subject::Entity(row["id"].as_str().unwrap().into()),
        edit: Edit::Fields(FieldEdits::new(edits.collect()).unwrap()),
        authority: Authority::Relaxed,
    }
}

/// Has a person write `rows` in a browser, and the closed store in `folder`
/// take them. Answers their session and the entries.
fn written_in_a_browser(folder: &Path, rows: &[(TypeName, Value)]) -> (EntryId, Vec<EntryId>) {
    let reads = || {
        let reads = Reads::opaque().reading(NOTES, 1);
        reads.reading(UNREAD, 1)
    };
    let (mut server, root) = common::node_of(folder, reads());
    let person = person(&mut server, root);
    let types: Vec<TypeName> = rows.iter().map(|(ty, _)| ty.clone()).collect();
    let session = sign_in(&mut server, root, person, &types);

    let key = Identity::first(Keypair::from_seed(&[22; 32]));
    let journal = MemoryJournal::new();
    let mut browser = Node::open(key, journal, reads(), common::fixed_env()).unwrap();
    for of in [root, Root::Principal(person)] {
        browser.want(of, []).unwrap();
    }
    // The founding of the person comes before or after what names them.
    for _ in 0..2 {
        for entry in entries(server.journal()) {
            browser.receive(&entry).unwrap();
        }
    }
    let mut ids = Vec::new();
    for (ty, row) in rows {
        let entry = browser
            .write_in_session(root, session, draft(ty, row))
            .unwrap();
        ids.push(entry.header().id());
        let taken = server.receive(&Delivery::Full(entry).encode()).unwrap();
        assert_eq!(taken, Verdict::Accepted);
    }
    // The server confirms them while the sign-in holds.
    server.sign_receipt(root).unwrap();
    (session, ids)
}

/// A time at which the sign-in is over.
struct Later;

impl Clock for Later {
    fn now(&self) -> WallTime {
        WallTime(20_000)
    }
}

impl Entropy for Later {
    fn fill(&mut self, bytes: &mut [u8]) {
        bytes.fill(3);
    }
}

/// The entries stand, and the session that they were written in is over.
fn all_stand(folder: &Path, (session, ids): &(EntryId, Vec<EntryId>)) {
    let (node, root) = common::node_of(folder, Reads::opaque());
    drop(node);
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let env = Env {
        clock: Box::new(Later),
        entropy: Box::new(Later),
    };
    let key = Identity::first(Keypair::from_seed(&common::seed_of(folder)));
    let mut node = Node::open(key, journal, Reads::opaque(), env).unwrap();
    node.expire().unwrap();
    assert_eq!(node.audit().unwrap(), []);
    assert_eq!(node.held(&root).unwrap(), []);
    for id in ids {
        let standing = node.standing_of(id).unwrap().unwrap();
        assert_eq!(standing.verdict, Verdict::Accepted);
    }
    let over = node.session_over(session).unwrap();
    assert_eq!(over, Some(SessionOver::Expired));
}

/// The first build has the row, the second raises its type, and the third again.
/// The second has no reader for `Loose`, so it keeps that row and does not show
/// it, and the third does. Each build opens the store twice.
#[test]
fn a_row_of_a_browser_comes_along_to_a_later_major() {
    let folder = common::folder("browser-rows");
    let mut one = Running::start(Build::One);
    one.open(&folder);
    let theirs = json!({ "id": "own", "rank": 1, "note": "n" });
    one.set("Ranked", &theirs).unwrap();
    let loose = json!({ "id": "own", "size": 1 });
    one.set("Loose", &loose).unwrap();
    one.close();

    let ranked = json!({ "id": "a", "rank": 7, "note": "in a browser" });
    let kept = json!({ "id": "a", "size": 3 });
    let written = written_in_a_browser(
        &folder,
        &[
            (TypeName::new(NOTES, "Ranked", 1), ranked.clone()),
            (TypeName::new(UNREAD, "Loose", 1), kept.clone()),
        ],
    );
    for _ in 0..2 {
        let found = one.open(&folder);
        assert_eq!(
            found["rows"]["Ranked"],
            json!({ "own": theirs, "a": ranked })
        );
        assert_eq!(found["rows"]["Loose"], json!({ "own": loose, "a": kept }));
        one.close();
    }

    let mut two = Running::start(Build::Two);
    for _ in 0..2 {
        let found = two.open(&folder);
        let raised = json!({
            "own": { "id": "own", "rank": "1", "note": "n" },
            "a": { "id": "a", "rank": "7", "note": "in a browser" },
        });
        assert_eq!(found["rows"]["Ranked"], raised);
        assert_eq!(found["rows"].get("Loose"), None);
        assert_eq!(found["held"], json!({ "fixture-unread/Loose@1": 2 }));
        two.close();
        all_stand(&folder, &written);
    }

    let mut three = Running::start(Build::Three);
    for _ in 0..2 {
        let found = three.open(&folder);
        let steps = |value: i64| json!({ "value": value, "unit": "Steps" });
        let raised = json!({
            "own": { "id": "own", "rank": steps(1) },
            "a": { "id": "a", "rank": steps(7) },
        });
        assert_eq!(found["rows"]["Ranked"], raised);
        let raised = json!({
            "own": { "id": "own", "size": "1" },
            "a": { "id": "a", "size": "3" },
        });
        assert_eq!(found["rows"]["Loose"], raised);
        assert_eq!(found["held"], json!({}));
        three.close();
        all_stand(&folder, &written);
    }
    std::fs::remove_dir_all(&folder).unwrap();
}
