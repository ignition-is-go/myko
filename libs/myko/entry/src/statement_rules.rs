//! One test for each rule of the statement kinds that a reader enforces,
//! and the bytes of one value of each kind. Each test fails when its rule is
//! broken. The proof slice's README lists them with the rule each one holds.

#![allow(clippy::panic_in_result_fn)]

use std::error::Error;

use crate::{
    bytes::{Malformed, Reader, Writer, hex},
    content::{Content, FinishedInSession, FinishedParts, Millis, Opened, Salt, Sealed, WallTime},
    header::{ChainHead, RootKind, Sequence},
    id::{ChainId, EntryId, NodeId, PrincipalId, Root},
    key::PublicKey,
    level::CONTROL,
    sign_in::{
        IssuerKey, IssuerKeys, Login, ProofAccepted, Right, Session, SessionTerms, SignIn,
        SignInPage, SignsInFor, Through,
    },
    statement::{
        Access, ActsFor, Grant, Holder, Lending, LendingAccepted, NodeKey, Removal, Removed, Scope,
        Span, Statement,
    },
    subject::{EntityRef, Subject, TypeName},
};

type Outcome<T = ()> = Result<T, Box<dyn Error>>;

// The first test key of RFC 8032 and the node id the id rules give it.
const KEY: &str = "ed25519:d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
const NODE: &str = "node-blake3:3b5ca63dbc3da44540f46843daf9052cf6b46b02ee778ded60ed4a7df6f83bd6";

fn digits(digit: char) -> String {
    std::iter::repeat_n(digit, 64).collect()
}

fn principal(digit: char) -> Outcome<PrincipalId> {
    let text = format!("principal-blake3:{}", digits(digit));
    Ok(PrincipalId::parse(&text)?)
}

fn entry(digit: char) -> Outcome<EntryId> {
    Ok(EntryId::parse(&format!("entry-blake3:{}", digits(digit)))?)
}

fn head(chain: char, number: u64, at: char) -> Outcome<ChainHead> {
    Ok(ChainHead {
        chain: ChainId::parse(&format!("chain-blake3:{}", digits(chain)))?,
        number: Sequence::new(number).ok_or("chain numbers start at 1")?,
        entry: entry(at)?,
    })
}

fn note() -> TypeName {
    TypeName::new("vectors", "Note", 1)
}

/// The bytes of a value, spelled field by field without the crate's own
/// writer: text and bytes after an 8-byte length, numbers big-endian.
#[derive(Default)]
struct Spelled(Vec<u8>);

impl Spelled {
    fn kind(kind: &str) -> Self {
        Self::default().text(kind)
    }

    fn text(mut self, text: &str) -> Self {
        self.0
            .extend_from_slice(&u64::try_from(text.len()).unwrap_or(u64::MAX).to_be_bytes());
        self.0.extend_from_slice(text.as_bytes());
        self
    }

    fn bytes(mut self, bytes: &[u8]) -> Self {
        self.0
            .extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
        self.0.extend_from_slice(bytes);
        self
    }

    fn tag(mut self, tag: u8) -> Self {
        self.0.push(tag);
        self
    }

    fn u32(mut self, value: u32) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    fn u64(mut self, value: u64) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    /// A type name: its package, its name and its major version.
    fn note(self) -> Self {
        self.text("vectors").text("Note").u32(1)
    }
}

struct Vector {
    statement: Statement,
    bytes: Spelled,
    /// The content hash of the bytes under a salt of 32 zero bytes.
    hash: &'static str,
}

/// One value of every statement kind, with the bytes it has.
fn vectors() -> Outcome<Vec<Vector>> {
    let mut vectors = acting_vectors()?;
    vectors.extend(grant_vectors()?);
    vectors.extend(session_vectors()?);
    Ok(vectors)
}

/// One value of each kind that says which node acts for whom.
fn acting_vectors() -> Outcome<Vec<Vector>> {
    let node = NodeId::parse(NODE)?;
    let (one, two, three) = (principal('1')?, principal('2')?, entry('3')?);
    Ok(vec![
        Vector {
            statement: Statement::NodeKey(NodeKey {
                node,
                key: PublicKey::parse(KEY)?,
                endpoint: Some("endpoint-1".into()),
            }),
            bytes: Spelled::kind("myko/node-key/1")
                .text(NODE)
                .text(KEY)
                .tag(1)
                .text("endpoint-1"),
            hash: "blake3:a12410124b70f8363aadb465137988f50bb1fa61c8bf8120d6177662c3f444e8",
        },
        Vector {
            statement: Statement::NodeKey(NodeKey {
                node,
                key: PublicKey::parse(KEY)?,
                endpoint: None,
            }),
            bytes: Spelled::kind("myko/node-key/1").text(NODE).text(KEY).tag(0),
            hash: "blake3:3b536e7a02711c6b2b8ebef30cabd1669eb9b737949ad12b3face2e81039042c",
        },
        Vector {
            statement: Statement::ActsFor(ActsFor {
                node,
                principal: one,
                not_before: Some(WallTime(500)),
                not_after: Some(WallTime(1_000)),
            }),
            bytes: Spelled::kind("myko/acts-for/1")
                .text(NODE)
                .text(&one.to_string())
                .tag(1)
                .u64(500)
                .tag(1)
                .u64(1_000),
            hash: "blake3:4d3315fb87a9fb909631f7cd988cfc711bd20e3c291a38b69f191b237406dd15",
        },
        Vector {
            statement: Statement::Lending(Lending {
                lender: two,
                node,
                borrower: one,
                not_before: Some(WallTime(700)),
                not_after: None,
            }),
            bytes: Spelled::kind("myko/lending/1")
                .text(&two.to_string())
                .text(NODE)
                .text(&one.to_string())
                .tag(1)
                .u64(700)
                .tag(0),
            hash: "blake3:c2a2068ed1f03dbabe4e871693bc7d27dd33404324b018ef989bf2c2b84c54b1",
        },
        Vector {
            statement: Statement::LendingAccepted(LendingAccepted { lending: three }),
            bytes: Spelled::kind("myko/lending-accepted/1").text(&three.to_string()),
            hash: "blake3:c2a5c4374d954535be7e19b12fe0fe54de672433bd97dc93a837c93ce0a7da5b",
        },
    ])
}

/// One value of each form of a grant and of a removal.
fn grant_vectors() -> Outcome<Vec<Vector>> {
    let node = NodeId::parse(NODE)?;
    let (two, three) = (principal('2')?, entry('3')?);
    let (low, high) = (head('4', 1, '7')?, head('5', 7, '6')?);
    Ok(vec![
        Vector {
            statement: Statement::Grant(Grant {
                holder: Holder::Principal(two),
                access: Access::Write,
                scope: Scope::Type(note()),
                not_before: None,
                not_after: None,
            }),
            bytes: Spelled::kind("myko/grant/1")
                .tag(1)
                .text(&two.to_string())
                .tag(2)
                .tag(2)
                .note()
                .tag(0)
                .tag(0),
            hash: "blake3:1848b0928a3d227e7713a29a440001c71927f272d1380846f28c120a127aac57",
        },
        Vector {
            statement: Statement::Grant(Grant {
                holder: Holder::Node(node),
                access: Access::Read,
                scope: Scope::Subject {
                    ty: note(),
                    subject: Subject::Entity("note-1".into()),
                },
                not_before: None,
                not_after: Some(WallTime(2_000)),
            }),
            // The subject is written as a change writes it: tag 1 and the
            // entity id.
            bytes: Spelled::kind("myko/grant/1")
                .tag(2)
                .text(NODE)
                .tag(1)
                .tag(3)
                .note()
                .tag(1)
                .text("note-1")
                .tag(0)
                .tag(1)
                .u64(2_000),
            hash: "blake3:f13e587e517e097cf0ffa8e1bc905ef408793dc6742bc4d887df3040236553d1",
        },
        Vector {
            statement: Statement::Grant(Grant {
                holder: Holder::Node(node),
                access: Access::Write,
                scope: Scope::Root,
                not_before: Some(WallTime(3_000)),
                not_after: Some(WallTime(3_000)),
            }),
            bytes: Spelled::kind("myko/grant/1")
                .tag(2)
                .text(NODE)
                .tag(2)
                .tag(1)
                .tag(1)
                .u64(3_000)
                .tag(1)
                .u64(3_000),
            hash: "blake3:7e1abb413a19cd0004e770f4cf2d650587cd6356b5f31b0cd45dcd81d4f4e2dc",
        },
        Vector {
            statement: Statement::Removal(
                Removal::new(Removed::Statement(three), vec![high, low])
                    .ok_or("two chains are two last entries")?,
            ),
            bytes: Spelled::kind("myko/removal/1")
                .tag(1)
                .text(&three.to_string())
                .u64(2)
                .text(&low.chain.to_string())
                .u64(1)
                .text(&low.entry.to_string())
                .text(&high.chain.to_string())
                .u64(7)
                .text(&high.entry.to_string()),
            hash: "blake3:7da2ab753495c82f6e15582c4a2818d7232981c116e744587d95b9bb35532149",
        },
    ])
}

fn right(root: char, name: &str) -> Outcome<Right> {
    Ok(Right {
        root: Root::Principal(principal(root)?),
        ty: TypeName::new("vectors", name, 1),
    })
}

fn issuer_key(id: &str) -> IssuerKey {
    IssuerKey {
        id: id.into(),
        modulus: [0xc1, 2].into(),
        exponent: [1, 0, 1].into(),
    }
}

/// The terms of one session, which end at 9000, and their bytes after
/// `before`.
fn terms(before: Spelled) -> Outcome<(SessionTerms, Spelled)> {
    let (note, task) = (right('1', "Note")?, right('1', "Task")?);
    let root = principal('1')?.to_string();
    let bytes = before
        .text(&entry('8')?.to_string())
        .text(&entry('3')?.to_string())
        .text(KEY)
        .u64(2)
        .text(&root)
        .note()
        .text(&root)
        .text("vectors")
        .text("Task")
        .u32(1)
        .u64(9_000);
    let terms = SessionTerms::new(
        (entry('8')?, entry('3')?),
        PublicKey::parse(KEY)?,
        vec![task, note.clone(), note],
        WallTime(9_000),
    );
    Ok((terms, bytes))
}

/// One value of each kind that a sign-in rests on, and a session.
fn session_vectors() -> Outcome<Vec<Vector>> {
    let node = NodeId::parse(NODE)?;
    let (one, keys) = (principal('1')?, entry('4')?);
    let (terms, session) = terms(Spelled::kind("myko/session/2"))?;
    let page = |signs_in_for| {
        Statement::SignInPage(SignInPage {
            node,
            issuer: "issuer".into(),
            client: "client".into(),
            signs_in_for,
        })
    };
    let page_bytes = || {
        Spelled::kind("myko/sign-in-page/1")
            .text(NODE)
            .text("issuer")
            .text("client")
    };
    Ok(vec![
        Vector {
            statement: Statement::Login(Login {
                principal: one,
                issuer: "issuer".into(),
                subject: "subject".into(),
            }),
            bytes: Spelled::kind("myko/login/1")
                .text(&one.to_string())
                .text("issuer")
                .text("subject"),
            hash: "blake3:5ff8f8a8261a6cddf8000386f95d9e33b924126859de7029d6033f9ad84f8496",
        },
        Vector {
            statement: page(SignsInFor::Sessions {
                longest: Millis(5_000),
            }),
            bytes: page_bytes().tag(1).u64(5_000),
            hash: "blake3:ffb78d5757d71218dddd6b169fae38ec8d4d802c965d0965594ab7ef6d46c4a1",
        },
        Vector {
            statement: page(SignsInFor::Proofs {
                within: Millis(6_000),
            }),
            bytes: page_bytes().tag(2).u64(6_000),
            hash: "blake3:2c6ec75dee33115415b344cbea3514bfaaa0bf2acdee0473751864cbdaab6046",
        },
        Vector {
            statement: Statement::IssuerKeys(
                IssuerKeys::new(
                    "issuer".into(),
                    vec![issuer_key("b"), issuer_key("a")],
                    WallTime(7_000),
                )
                .ok_or("two ids")?,
            ),
            bytes: ["a", "b"]
                .into_iter()
                .fold(
                    Spelled::kind("myko/issuer-keys/1").text("issuer").u64(2),
                    |bytes, id| bytes.text(id).bytes(&[0xc1, 2]).bytes(&[1, 0, 1]),
                )
                .u64(7_000),
            hash: "blake3:9a98577b4a453411a24bb8b7c2a813b7cca67670d5450216e329ab79029d14a5",
        },
        Vector {
            statement: Statement::Session(Session {
                terms,
                keys,
                token: "a.b.c".into(),
            }),
            bytes: session.text(&keys.to_string()).text("a.b.c"),
            hash: "blake3:de0d71e6f6a2e836553003814d83caeee8f8fdd424a09b3e22893ccfca94d983",
        },
        Vector {
            statement: Statement::ProofAccepted(ProofAccepted { entry: entry('6')? }),
            bytes: Spelled::kind("myko/proof-accepted/1").text(&entry('6')?.to_string()),
            hash: "blake3:d2e2aa9fea09fc8ab1c9d16b3d70a688c8874217b8e4bfd0b018205226bb5445",
        },
    ])
}

fn statements() -> Outcome<Vec<Statement>> {
    Ok(vectors()?
        .into_iter()
        .map(|vector| vector.statement)
        .collect())
}

fn seal(statement: &Statement) -> Sealed {
    Sealed::seal(
        &Content::Statement(Box::new(statement.clone())),
        Salt([0; 32]),
    )
}

fn open(bytes: &[u8]) -> Result<Opened, Malformed> {
    Sealed {
        salt: Salt([0; 32]),
        bytes: bytes.into(),
    }
    .open()
}

/// A value of `kind` whose fields are written by `fields`.
fn written(kind: &str, fields: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut writer = Writer::new(kind);
    fields(&mut writer);
    writer.finish()
}

/// `bytes` with the one place that holds `from` changed to `to`.
fn splice(bytes: &[u8], from: &[u8], to: &[u8]) -> Outcome<Vec<u8>> {
    let at = bytes
        .windows(from.len())
        .position(|window| window == from)
        .ok_or("the bytes do not hold the value")?;
    let mut spliced = bytes.to_vec();
    spliced.splice(at..at.saturating_add(from.len()), to.iter().copied());
    Ok(spliced)
}

#[test]
fn each_statement_kind_has_the_bytes_of_its_vector() -> Outcome {
    for vector in vectors()? {
        let sealed = seal(&vector.statement);
        assert_eq!(
            hex(&sealed.bytes),
            hex(&vector.bytes.0),
            "{:?}",
            vector.statement
        );
        assert_eq!(sealed.hash().0.to_string(), vector.hash);
        assert_eq!(
            sealed.open()?,
            Opened::Content(Content::Statement(Box::new(vector.statement)))
        );
    }
    Ok(())
}

#[test]
fn a_statement_with_bytes_after_its_last_field_is_refused() -> Outcome {
    for statement in statements()? {
        let mut bytes = seal(&statement).bytes.to_vec();
        bytes.push(0);
        assert_eq!(open(&bytes), Err(Malformed::Trailing(1)), "{statement:?}");
    }
    Ok(())
}

#[test]
fn a_statement_cut_short_is_refused() -> Outcome {
    for statement in statements()? {
        let bytes = seal(&statement).bytes;
        for len in 0..bytes.len() {
            let cut = bytes.get(..len).ok_or("the cut is inside the bytes")?;
            assert!(
                matches!(open(cut), Err(Malformed::Truncated(_))),
                "{statement:?} cut to {len} bytes"
            );
        }
    }
    Ok(())
}

/// Asserts that a later build may read `bytes`, for want of `form`.
fn assert_unread(bytes: &[u8], form: &str) {
    assert!(
        matches!(open(bytes), Ok(Opened::UnknownKind(kind)) if kind.ends_with(&format!(" with {form}"))),
        "{form}: {:?}",
        open(bytes)
    );
}

#[test]
fn an_unknown_tag_in_a_statement_is_a_later_form() -> Outcome {
    let entry = entry('3')?.to_string();
    let cases: [(Vec<u8>, &'static str, u8); 8] = [
        (
            written("myko/sign-in-page/1", |writer| {
                writer.text(NODE).text("issuer").text("client").tag(3);
            }),
            "sign-in page",
            3,
        ),
        (
            written("myko/node-key/1", |writer| {
                writer.text(NODE).text(KEY).tag(2);
            }),
            "endpoint",
            2,
        ),
        (
            written("myko/grant/1", |writer| {
                writer.tag(3).text(NODE);
            }),
            "holder",
            3,
        ),
        (
            written("myko/grant/1", |writer| {
                writer.tag(0).text(NODE);
            }),
            "holder",
            0,
        ),
        (
            written("myko/grant/1", |writer| {
                writer.tag(2).text(NODE).tag(3);
            }),
            "access",
            3,
        ),
        (
            written("myko/grant/1", |writer| {
                writer.tag(2).text(NODE).tag(0);
            }),
            "access",
            0,
        ),
        (
            written("myko/grant/1", |writer| {
                writer.tag(2).text(NODE).tag(1).tag(4);
            }),
            "scope",
            4,
        ),
        (
            written("myko/removal/1", |writer| {
                writer.tag(2).text(&entry).u64(0);
            }),
            "removal",
            2,
        ),
    ];
    for (bytes, what, tag) in cases {
        assert_unread(&bytes, &format!("{what} tag {tag}"));
    }
    Ok(())
}

#[test]
fn an_unknown_tag_in_a_start_or_an_end_is_a_later_form() -> Outcome {
    let principal = principal('1')?.to_string();
    let cases: [(Vec<u8>, &'static str, u8); 6] = [
        (
            written("myko/acts-for/1", |writer| {
                writer.text(NODE).text(&principal).tag(2);
            }),
            "start",
            2,
        ),
        (
            written("myko/acts-for/1", |writer| {
                writer.text(NODE).text(&principal).tag(0).tag(2);
            }),
            "end",
            2,
        ),
        (
            written("myko/lending/1", |writer| {
                writer.text(&principal).text(NODE).text(&principal).tag(9);
            }),
            "start",
            9,
        ),
        (
            written("myko/lending/1", |writer| {
                writer
                    .text(&principal)
                    .text(NODE)
                    .text(&principal)
                    .tag(1)
                    .u64(4)
                    .tag(9);
            }),
            "end",
            9,
        ),
        (
            written("myko/grant/1", |writer| {
                writer.tag(2).text(NODE).tag(1).tag(1).tag(2);
            }),
            "start",
            2,
        ),
        (
            written("myko/grant/1", |writer| {
                writer.tag(2).text(NODE).tag(1).tag(1).tag(0).tag(2);
            }),
            "end",
            2,
        ),
    ];
    for (bytes, what, tag) in cases {
        assert_unread(&bytes, &format!("{what} tag {tag}"));
    }
    Ok(())
}

#[test]
fn an_id_in_a_statement_is_the_text_of_its_own_kind_of_id() -> Outcome {
    let mut edited_any = 0_usize;
    for statement in statements()? {
        let bytes = seal(&statement).bytes;
        for (from, to) in [
            ("node-blake3:", "noed-blake3:"),
            ("principal-blake3:", "principal-blake4:"),
            ("entry-blake3:", "entri-blake3:"),
            ("chain-blake3:", "chain-blake2:"),
            ("ed25519:", "ed25518:"),
        ] {
            let Ok(edited) = splice(&bytes, from.as_bytes(), to.as_bytes()) else {
                continue;
            };
            edited_any = edited_any.saturating_add(1);
            // The text of an id of no kind is garbage. A hash or a key of
            // another algorithm may be a later one.
            match to.trim_end_matches(':').rsplit_once('-') {
                Some((_, "blake3")) => assert!(
                    matches!(open(&edited), Err(Malformed::UnknownAlgorithm(_))),
                    "{statement:?} with {to}"
                ),
                named => {
                    let algorithm = named.map_or("ed25518", |(_, algorithm)| algorithm);
                    assert_unread(&edited, &format!("algorithm {algorithm}"));
                }
            }
        }
    }
    assert!(edited_any >= 9, "every vector holds an id");

    // A principal id where a node id belongs.
    let principal = principal('1')?.to_string();
    let swapped = written("myko/acts-for/1", |writer| {
        writer.text(&principal).text(NODE).tag(0);
    });
    assert!(matches!(
        open(&swapped),
        Err(Malformed::UnknownAlgorithm(_))
    ));
    Ok(())
}

/// What separates a form that a later build may read from garbage: the bytes
/// are in order as far as a tag or an algorithm that this build does not know.
#[test]
fn garbage_in_a_known_kind_is_no_later_form() -> Outcome {
    let entry = entry('3')?.to_string();
    let removal = |tag: u8, entry: &str| {
        written("myko/removal/1", |writer| {
            writer.tag(tag).text(entry).u64(0);
        })
    };
    assert!(matches!(open(&removal(1, &entry)), Ok(Opened::Content(_))));
    assert_unread(
        &removal(9, "whatever a later build puts here"),
        "removal tag 9",
    );
    let digits = "0".repeat(64);
    assert_unread(
        &removal(1, &format!("entry-sha9:{digits}")),
        "algorithm sha9",
    );
    for garbage in [
        String::new(),
        "entry".to_owned(),
        "entry-".to_owned(),
        "entry-:".to_owned(),
        format!("entry-:{digits}"),
        "entry-sha9:".to_owned(),
        "entry-sha9:not hexadecimal".to_owned(),
        format!("entry-SHA9:{digits}"),
        format!("entry-sha 9:{digits}"),
        // A known algorithm with a value that is not its own.
        "entry-blake3:00".to_owned(),
        format!("entry-ed25519:{digits}"),
        format!("node-blake3:{digits}"),
    ] {
        assert!(open(&removal(1, &garbage)).is_err(), "{garbage}");
    }
    // What this build can check before the tag is checked.
    let mut early = written("myko/acts-for/1", |writer| {
        writer.text("node").text("principal").tag(9);
    });
    assert!(open(&early).is_err());
    early.truncate(4);
    assert!(open(&early).is_err());
    Ok(())
}

#[test]
fn a_removal_names_one_last_entry_for_each_chain_in_chain_order() -> Outcome {
    let statement = entry('3')?;
    let removes = Removed::Statement(statement);
    assert!(Removal::new(removes, vec![head('4', 1, '6')?, head('4', 2, '7')?]).is_none());

    let (low, high) = (head('4', 1, '7')?, head('5', 7, '6')?);
    let removal =
        Removal::new(removes, vec![high, low]).ok_or("two chains are two last entries")?;
    assert_eq!(removal.last(), [low, high]);
    assert_eq!(removal.last_in(&high.chain), Some(&high));
    assert_eq!(removal.last_in(&head('8', 1, '8')?.chain), None);

    let listed = |heads: &[(ChainHead, u64)]| {
        written("myko/removal/1", |writer| {
            writer.tag(1).text(&statement.to_string());
            writer.list(heads, |writer, (head, number)| {
                writer
                    .text(&head.chain.to_string())
                    .u64(*number)
                    .text(&head.entry.to_string());
            });
        })
    };
    assert_eq!(
        open(&listed(&[(low, 1), (high, 7)]))?,
        Opened::Content(Content::Statement(Box::new(Statement::Removal(removal))))
    );
    for unordered in [[(high, 7), (low, 1)], [(low, 1), (low, 1)]] {
        assert_eq!(
            open(&listed(&unordered)),
            Err(Malformed::Invalid("last entries are ordered by chain"))
        );
    }
    assert_eq!(
        open(&listed(&[(low, 0)])),
        Err(Malformed::Invalid("chain numbers start at 1"))
    );
    Ok(())
}

#[test]
fn a_later_version_of_a_statement_kind_is_an_unknown_kind() -> Outcome {
    for statement in statements()? {
        let bytes = seal(&statement).bytes;
        let version: &[u8] = if matches!(statement, Statement::Session(_)) {
            b"/2"
        } else {
            b"/1"
        };
        let edited = splice(&bytes, version, b"/9")?;
        assert!(
            matches!(open(&edited), Ok(Opened::UnknownKind(kind)) if kind.ends_with("/9")),
            "{statement:?}"
        );
    }
    Ok(())
}

#[test]
fn a_grant_covers_what_its_scope_names_and_no_more() {
    let entity = Subject::Entity("note-1".into());
    let other = Subject::Entity("note-1/child".into());
    let edge = Subject::Edge {
        from: EntityRef {
            ty: note(),
            id: "note-1".into(),
        },
        to: EntityRef {
            ty: note(),
            id: "note-2".into(),
        },
    };
    let task = TypeName::new("vectors", "Task", 1);
    let newer = TypeName::new("vectors", "Note", 2);

    // A grant on a root reaches every entity and no edge.
    assert!(Scope::Root.covers(&note(), &entity));
    assert!(Scope::Root.covers(&task, &other));
    assert!(!Scope::Root.covers(&note(), &edge));

    let of_type = Scope::Type(note());
    assert!(of_type.covers(&note(), &entity));
    assert!(of_type.covers(&note(), &edge));
    assert!(!of_type.covers(&task, &entity));
    assert!(of_type.covers(&newer, &entity));
    // Each form of a control type is a type of its own.
    let control = Scope::Type(TypeName::new(CONTROL, "Reads", 1));
    assert!(control.covers(&TypeName::new(CONTROL, "Reads", 1), &entity));
    assert!(!control.covers(&TypeName::new(CONTROL, "Reads", 2), &entity));

    let one = Scope::Subject {
        ty: note(),
        subject: entity.clone(),
    };
    assert!(one.covers(&note(), &entity));
    assert!(!one.covers(&note(), &other));
    assert!(!one.covers(&task, &entity));
    assert!(!one.covers(&note(), &edge));
    let one_edge = Scope::Subject {
        ty: note(),
        subject: edge.clone(),
    };
    assert!(one_edge.covers(&note(), &edge));
    let end = |id: &str, ty: &TypeName| EntityRef {
        ty: ty.clone(),
        id: id.into(),
    };
    let edge_at = |ty: &TypeName, to: &str| Subject::Edge {
        from: end("note-1", ty),
        to: end(to, ty),
    };
    assert!(one_edge.covers(&newer, &edge_at(&newer, "note-2")));
    assert!(!one_edge.covers(&newer, &edge_at(&newer, "note-3")));
    assert!(!one_edge.covers(&note(), &edge_at(&task, "note-2")));
    assert!(!one_edge.covers(&note(), &entity));
}

/// Reading a control type gives nobody a say.
#[test]
fn a_grant_of_a_whole_root_reads_a_control_type_and_writes_none() -> Outcome {
    let levels = TypeName::new(CONTROL, "Levels", 1);
    let subject = Subject::Entity("levels".into());
    let holder = Holder::Node(NodeId::of_first_key(&PublicKey::parse(KEY)?));
    let grant = |access, scope| Grant {
        holder,
        access,
        scope,
        not_before: None,
        not_after: None,
    };
    for access in [Access::Read, Access::Write] {
        let root = grant(access, Scope::Root);
        assert!(root.allows(Access::Read, &levels, &subject));
        assert!(!root.allows(Access::Write, &levels, &subject));
    }
    let named = grant(Access::Write, Scope::Type(levels.clone()));
    assert!(named.allows(Access::Write, &levels, &subject));
    Ok(())
}

#[test]
fn write_access_reads_and_read_access_does_not_write() -> Outcome {
    assert!(Access::Write.allows(Access::Write));
    assert!(Access::Write.allows(Access::Read));
    assert!(Access::Read.allows(Access::Read));
    assert!(!Access::Read.allows(Access::Write));

    let entity = Subject::Entity("note-1".into());
    let node = NodeId::parse(NODE)?;
    let grant = |access| Grant {
        holder: Holder::Node(node),
        access,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    };
    assert!(grant(Access::Write).allows(Access::Write, &note(), &entity));
    assert!(!grant(Access::Read).allows(Access::Write, &note(), &entity));
    assert!(grant(Access::Read).allows(Access::Read, &note(), &entity));
    Ok(())
}

#[test]
fn only_a_statement_with_a_start_or_an_end_has_one() -> Outcome {
    let spans: Vec<_> = statements()?
        .iter()
        .map(Statement::span)
        .filter(Span::is_bounded)
        .map(|span| (span.not_before, span.not_after))
        .collect();
    assert_eq!(
        spans,
        [
            (Some(WallTime(500)), Some(WallTime(1_000))),
            (Some(WallTime(700)), None),
            (None, Some(WallTime(2_000))),
            (Some(WallTime(3_000)), Some(WallTime(3_000))),
            (None, Some(WallTime(9_000))),
        ]
    );
    Ok(())
}

#[test]
fn a_span_includes_its_start_and_its_end() {
    let span = Span {
        not_before: Some(WallTime(10)),
        not_after: Some(WallTime(20)),
    };
    assert!(span.is_early(WallTime(9)));
    assert!(!span.is_early(WallTime(10)));
    assert!(!span.is_late(WallTime(20)));
    assert!(span.is_late(WallTime(21)));
    assert!(!Span::ALWAYS.is_early(WallTime(0)));
    assert!(!Span::ALWAYS.is_late(WallTime(u64::MAX)));
    assert!(!Span::ALWAYS.is_bounded());
}

#[test]
fn a_statement_that_ends_before_it_starts_is_refused() -> Outcome {
    let principal = principal('1')?.to_string();
    let spanned = |start: u64, end: u64| {
        written("myko/acts-for/1", |writer| {
            writer
                .text(NODE)
                .text(&principal)
                .tag(1)
                .u64(start)
                .tag(1)
                .u64(end);
        })
    };
    assert!(matches!(open(&spanned(5, 5)), Ok(Opened::Content(_))));
    assert_eq!(
        open(&spanned(6, 5)),
        Err(Malformed::Invalid(
            "a statement starts no later than it ends"
        ))
    );
    Ok(())
}

#[test]
fn the_terms_of_a_session_have_one_form_and_one_nonce() -> Outcome {
    let (terms, bytes) = terms(Spelled::kind("myko/session-terms/2"))?;
    assert_eq!(
        terms.nonce().to_string(),
        "blake3:6905fd66972e4134d597c6e8052cb91410c2daa7fff6728cf6a88951fc095cd0"
    );
    let unordered = |rights: [&str; 2]| -> Outcome<_> {
        let root = principal('1')?.to_string();
        let bytes = written("myko/session/2", |writer| {
            writer
                .text(&terms.page.to_string())
                .text(&terms.login.to_string())
                .text(KEY);
            writer.list(&rights, |writer, name| {
                writer.text(&root).text("vectors").text(name).u32(1);
            });
        });
        Ok(open(&bytes))
    };
    for rights in [["Task", "Note"], ["Note", "Note"]] {
        assert_eq!(
            unordered(rights)?,
            Err(Malformed::Invalid("rights are ordered"))
        );
    }
    let mut reader = Reader::new(&bytes.0, "myko/session-terms/2")?;
    assert_eq!(SessionTerms::read(&mut reader)?, terms);
    reader.finish()?;
    // Everything in the terms is in the nonce.
    let mut others = vec![terms.clone(); 4];
    if let [page, login, key, end] = others.as_mut_slice() {
        page.page = entry('9')?;
        login.login = entry('9')?;
        key.key = PublicKey::parse(
            "ed25519:3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        )?;
        end.not_after = WallTime(9_001);
    }
    others.push(SessionTerms::new(
        (terms.page, terms.login),
        terms.key,
        vec![right('1', "Note")?],
        terms.not_after,
    ));
    for other in others {
        assert_ne!(other.nonce(), terms.nonce(), "{other:?}");
    }
    Ok(())
}

#[test]
fn a_session_covers_a_type_under_a_root_at_any_major() -> Outcome {
    let (terms, _) = terms(Spelled::default())?;
    let (one, two) = (
        Root::Principal(principal('1')?),
        Root::Principal(principal('2')?),
    );
    assert!(terms.allows(&one, &note()));
    assert!(terms.allows(&one, &TypeName::new("vectors", "Note", 2)));
    assert!(!terms.allows(&one, &TypeName::new("vectors", "Other", 1)));
    assert!(!terms.allows(&two, &note()));
    assert!(terms.reaches(&one) && !terms.reaches(&two));
    Ok(())
}

#[test]
fn a_providers_keys_are_ordered_and_their_numbers_have_no_leading_zero() {
    assert!(
        IssuerKeys::new(
            "issuer".into(),
            vec![issuer_key("a"), issuer_key("a")],
            WallTime(1)
        )
        .is_none()
    );
    let listed = |keys: &[(&str, &[u8], &[u8])]| {
        open(&written("myko/issuer-keys/1", |writer| {
            writer
                .text("issuer")
                .list(keys, |writer, (id, modulus, exponent)| {
                    writer.text(id).bytes(modulus).bytes(exponent);
                })
                .u64(1);
        }))
    };
    assert!(listed(&[("a", &[1], &[3]), ("b", &[1], &[3])]).is_ok());
    for ids in [["b", "a"], ["a", "a"]] {
        assert_eq!(
            listed(&ids.map(|id| (id, &[1][..], &[3][..]))),
            Err(Malformed::Invalid("keys are ordered by id"))
        );
    }
    for (modulus, exponent) in [
        (&[0, 1][..], &[3][..]),
        (&[], &[3]),
        (&[1], &[0, 3]),
        (&[1], &[]),
    ] {
        assert_eq!(
            listed(&[("a", modulus, exponent)]),
            Err(Malformed::Invalid("a key's number has no leading zero"))
        );
    }
}

/// A statement a person makes through a session, with a proof and without.
#[test]
fn a_statement_through_a_session_has_the_bytes_of_its_vector() -> Outcome {
    let (session, page, login, keys) = (entry('5')?, entry('8')?, entry('3')?, entry('4')?);
    let statement = Statement::LendingAccepted(LendingAccepted {
        lending: entry('6')?,
    });
    let inner = Spelled::kind("myko/lending-accepted/1").text(&entry('6')?.to_string());
    let start = || Spelled::kind("myko/through-session/1").text(&session.to_string());
    let proof = SignIn {
        page,
        login,
        keys,
        token: "a.b.c".into(),
    };
    for (proof, bytes, hash) in [
        (
            None,
            start().tag(0).bytes(&inner.0),
            "blake3:f786e274f1f17ace8e77e0bc8ba56cc9381af5b3a030b662ee186173c0820575",
        ),
        (
            Some(Box::new(proof)),
            start()
                .tag(1)
                .text(&page.to_string())
                .text(&login.to_string())
                .text(&keys.to_string())
                .text("a.b.c")
                .bytes(&inner.0),
            "blake3:76ed8d10cdcd16c94edf428df7a7ae3b51a72746e81dfb32e4130841f3b7bd4a",
        ),
    ] {
        let content = Content::Through(Box::new(Through {
            session,
            proof,
            statement: statement.clone(),
        }));
        let sealed = Sealed::seal(&content, Salt([0; 32]));
        assert_eq!(hex(&sealed.bytes), hex(&bytes.0));
        assert_eq!(sealed.hash().0.to_string(), hash);
        assert_eq!(sealed.open()?, Opened::Content(content));
    }
    let with = |inner: &Spelled, tag| open(&start().tag(tag).bytes(&inner.0).0);
    assert_eq!(
        with(&inner, 2),
        Ok(Opened::UnknownKind(
            "myko/through-session/1 with fresh proof tag 2".to_owned()
        ))
    );
    assert_eq!(
        with(&Spelled::kind("myko/later/1"), 0),
        Ok(Opened::UnknownKind("myko/later/1".to_owned()))
    );
    assert_eq!(with(&inner.tag(0), 0), Err(Malformed::Trailing(1)));
    Ok(())
}

/// The end of transactions in a session, with the parts of each.
#[test]
fn a_finish_in_a_session_has_the_bytes_of_its_vector() -> Outcome {
    let session = entry('5')?;
    let parts = |transaction: &str, entries: &[EntryId]| {
        FinishedParts::new(transaction.into(), entries.iter().copied()).ok_or("a part")
    };
    let (one, two) = (entry('1')?, entry('2')?);
    let finished = FinishedInSession::new(
        session,
        vec![parts("second", &[one])?, parts("first", &[two, one, two])?],
    )
    .ok_or("two transactions")?;
    let start = |count| {
        Spelled::kind("myko/finished-in-session/1")
            .text(&session.to_string())
            .u64(count)
    };
    let named = |bytes: Spelled, transaction: &str, entries: &[EntryId]| {
        let count = u64::try_from(entries.len()).unwrap_or(u64::MAX);
        entries
            .iter()
            .fold(bytes.text(transaction).u64(count), |bytes, entry| {
                bytes.text(&entry.to_string())
            })
    };
    let first = |bytes| named(bytes, "first", &[one, two]);
    let content = Content::FinishedInSession(finished);
    let sealed = Sealed::seal(&content, Salt([0; 32]));
    assert_eq!(
        hex(&sealed.bytes),
        hex(&named(first(start(2)), "second", &[one]).0)
    );
    assert_eq!(
        sealed.hash().0.to_string(),
        "blake3:0af47ce551a9b5bbd65aee6fffc0a82292b8a5c474fbf986d8f106a8bb7956e6"
    );
    assert_eq!(sealed.open()?, Opened::Content(content));
    assert!(sealed.may_found(None) && !sealed.may_found(Some(RootKind::Thing)));

    assert_eq!(FinishedParts::new("first".into(), []), None);
    assert_eq!(FinishedInSession::new(session, Vec::new()), None);
    let twice = vec![parts("first", &[one])?, parts("first", &[two])?];
    assert_eq!(FinishedInSession::new(session, twice), None);
    let unordered = Err(Malformed::Invalid("finished transactions are ordered"));
    assert_eq!(open(&first(first(start(2))).0), unordered);
    let none = Malformed::Invalid("a statement names at least one finished transaction");
    assert_eq!(open(&start(0).0), Err(none));
    let empty = Malformed::Invalid("a list of entries names at least one");
    assert_eq!(open(&named(start(1), "first", &[]).0), Err(empty));
    let entries = Err(Malformed::Invalid("entries named are ordered"));
    assert_eq!(open(&named(start(1), "first", &[two, one]).0), entries);
    assert_eq!(open(&named(start(1), "first", &[one, one]).0), entries);
    Ok(())
}

/// The nonce of a proof covers the content without its proof, the page, and
/// the entry's place.
#[test]
fn a_proof_names_one_statement_at_one_place_on_one_page() -> Outcome {
    let said = |session, lending, token: Option<&str>| -> Outcome<Content> {
        Ok(Content::Through(Box::new(Through {
            session: entry(session)?,
            proof: token
                .map(|token| -> Outcome<_> {
                    Ok(Box::new(SignIn {
                        page: entry('8')?,
                        login: entry('3')?,
                        keys: entry('4')?,
                        token: token.into(),
                    }))
                })
                .transpose()?,
            statement: Statement::LendingAccepted(LendingAccepted {
                lending: entry(lending)?,
            }),
        })))
    };
    let chain = |digit| ChainId::parse(&format!("chain-blake3:{}", digits(digit)));
    let (page, login) = (entry('8')?, entry('3')?);
    let (here, before) = (chain('1')?, entry('7')?);
    let content = said('5', '6', None)?;
    let nonce = content.proof_nonce((&page, &login), &here, Some(&before));
    assert_eq!(
        nonce.to_string(),
        "blake3:064cf086cfa6a79077afe8430786d0fb0eba73cae0c3efdb7a306516822917fe"
    );
    assert_eq!(
        said('5', '6', Some("a.b.c"))?.proof_nonce((&page, &login), &here, Some(&before)),
        nonce
    );
    for other in [
        said('6', '6', None)?.proof_nonce((&page, &login), &here, Some(&before)),
        said('5', '7', None)?.proof_nonce((&page, &login), &here, Some(&before)),
        content.proof_nonce((&entry('9')?, &login), &here, Some(&before)),
        content.proof_nonce((&page, &entry('9')?), &here, Some(&before)),
        content.proof_nonce((&page, &login), &chain('2')?, Some(&before)),
        content.proof_nonce((&page, &login), &here, Some(&entry('9')?)),
        content.proof_nonce((&page, &login), &here, None),
    ] {
        assert_ne!(other, nonce);
    }
    Ok(())
}

/// Every kind of statement, by itself and through a session, sits in a place
/// that founds nothing. A build that forgot a kind here would pass it on as a
/// founding of a later form.
#[test]
fn no_statement_founds_a_root() -> Outcome {
    for statement in statements()? {
        let through = Content::Through(Box::new(Through {
            session: entry('5')?,
            proof: None,
            statement: statement.clone(),
        }));
        for content in [through, Content::Statement(Box::new(statement))] {
            let sealed = Sealed::seal(&content, Salt([7; 32]));
            assert!(sealed.may_found(None), "{content:?}");
            for kind in [RootKind::Principal, RootKind::Thing] {
                assert!(!sealed.may_found(Some(kind)), "{content:?}");
            }
        }
    }
    Ok(())
}
