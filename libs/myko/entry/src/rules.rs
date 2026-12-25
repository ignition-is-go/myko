//! One test for each rule of the signed format that a reader or a check
//! enforces. Each test fails when its rule is broken. The proof slice's
//! README lists them with the rule each one holds.
//!
//! Bad bytes are made the way an attacker makes them: a valid value is
//! encoded, and its bytes are edited.

#![allow(clippy::panic_in_result_fn)]

use std::{collections::BTreeMap, error::Error};

use crate::{
    bytes::{Malformed, Writer},
    content::{
        ActsBy, Authority, Change, Content, Edit, FieldEdit, FieldEdits, Finish,
        FinishedTransactions, FoundPrincipal, Group, Height, Millis, Opened, Operation, Origin,
        Receipt, Salt, Sealed, Seen, Undoes, WallTime,
    },
    hash::Digest,
    header::{ChainHead, Link, Opens, Place, RootKind, RuleSet, Sequence, SignedHeader, Starts},
    id::{ChainId, EntryId, MigrationId, NodeId, PrincipalId, Root, ThingId},
    key::{Keypair, PublicKey, Signature, Signer as _},
    level::{CONTROL, Control, Majors},
    mark::{Mark, StartId},
    rounds::{
        Declined, Finished, LatestVote, Memory, Message, Motion, OwnRound, Promise, Promised,
        Proposal, RecordId, Term,
    },
    sign_in::SignIn,
    strict::{
        Ballot, Cast, Decision, InvalidList, ListChangeRefused, ListProposal, ListVersion,
        MajorityRefused, Member, NodeList, Outgoing, RecordVersion, Roles, Round, Signs, Vote,
    },
    subject::{EntityRef, Payload, Subject, TypeName},
};

type Outcome = Result<(), Box<dyn Error>>;

const VOTER: Roles = Roles {
    signs: Signs::Votes,
    hosts_proof_page: false,
};

const RECEIPTS_ONLY: Roles = Roles {
    signs: Signs::Receipts,
    hosts_proof_page: false,
};

/// Marks of another start, and of another count.
fn other_marks() -> [Mark; 2] {
    [
        Mark {
            start: StartId([8; 16]),
            ..MARK
        },
        Mark {
            count: MARK.count.saturating_add(1),
            ..MARK
        },
    ]
}

/// A signature whose voter nobody asks what it signed.
const MARK: Mark = Mark {
    start: StartId([7; 16]),
    count: std::num::NonZeroU64::MIN,
};

fn key(seed: u8) -> Keypair {
    Keypair::from_seed(&[seed; 32])
}

fn node(seed: u8) -> NodeId {
    NodeId::of_first_key(&key(seed).public())
}

fn member(seed: u8, roles: Roles) -> Member {
    Member {
        node: node(seed),
        key: key(seed).public(),
        roles,
    }
}

fn voters(seeds: &[u8]) -> Result<NodeList, InvalidList> {
    NodeList::new(seeds.iter().map(|seed| member(*seed, VOTER)).collect())
}

/// `bytes` with every place that holds `from` changed to `to`.
fn replace(bytes: &[u8], from: &[u8], to: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut out = Vec::new();
    let mut rest = bytes;
    let mut found = false;
    while let Some(at) = rest.windows(from.len()).position(|window| window == from) {
        let (before, after) = rest.split_at(at);
        out.extend_from_slice(before);
        out.extend_from_slice(to);
        rest = after
            .get(from.len()..)
            .ok_or("the match runs past the end")?;
        found = true;
    }
    out.extend_from_slice(rest);
    if found {
        Ok(out)
    } else {
        Err("the bytes do not hold the value to replace".into())
    }
}

/// The bytes a writer appends for `write`, without a kind.
fn raw(write: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut writer = Writer::new("");
    write(&mut writer);
    writer.finish().split_off(8)
}

fn digest(text: &str) -> Digest {
    Digest::of("rules-test", text.as_bytes())
}

/// Content as its bytes are after `edit`, opened.
fn open_edited(
    content: &Content,
    edit: impl FnOnce(&[u8]) -> Result<Vec<u8>, Box<dyn Error>>,
) -> Result<Result<Opened, Malformed>, Box<dyn Error>> {
    let sealed = Sealed::seal(content, Salt([0; 32]));
    assert!(sealed.open().is_ok(), "the unedited content does not open");
    Ok(Sealed {
        salt: sealed.salt,
        bytes: edit(&sealed.bytes)?.into(),
    }
    .open())
}

fn change(edit: Edit, authority: Authority) -> Content {
    Content::Change(Box::new(Change {
        writer: node(1),
        made_for: PrincipalId(digest("owner")),
        by: ActsBy::Designation(ListVersion::FIRST),
        group: Group([0xab; 16]),
        origin: None,
        ty: TypeName::new("rules-test", "Note", 1),
        subject: Subject::Entity("note".into()),
        edit,
        authority,
        time: WallTime(0),
    }))
}

fn field(name: &str, seen: Seen) -> FieldEdit {
    FieldEdit {
        field: name.into(),
        value: Some(Payload::new(b"value".as_slice())),
        seen,
    }
}

fn fields(edits: Vec<FieldEdit>) -> Result<Edit, Box<dyn Error>> {
    Ok(Edit::Fields(
        FieldEdits::new(edits).ok_or("the fields are not distinct")?,
    ))
}

fn founding(nodes: NodeList, recovery: Vec<PublicKey>) -> Content {
    Content::FoundPrincipal(FoundPrincipal {
        nodes,
        recovery,
        undo_window: Millis(0),
    })
}

fn header(place: Place) -> Result<Vec<u8>, Box<dyn Error>> {
    Ok(crate::Unsigned::new(
        RuleSet::CURRENT,
        Starts(1),
        place,
        &founding(voters(&[1])?, Vec::new()),
        Salt([0; 32]),
    )
    .signing_bytes()
    .to_vec())
}

fn read_header(bytes: Vec<u8>) -> Result<SignedHeader, Malformed> {
    SignedHeader::new(bytes, Signature::Ed25519([0; 64]))
}

fn first() -> Place {
    Place::First {
        key: key(1).public(),
        opens: Opens::Founding(RootKind::Principal),
    }
}

// Where fields sit in a header: the kind text `myko/entry/1` is an 8-byte
// length and 12 bytes, then the format, the rule set and the start count at
// 4 bytes each, then the place tag.
const FORMAT_AT: usize = 20;
const RULES_AT: usize = 24;
const PLACE_AT: usize = 32;

fn set_u32(mut bytes: Vec<u8>, at: usize, value: u32) -> Result<Vec<u8>, Box<dyn Error>> {
    bytes
        .get_mut(at..at.saturating_add(4))
        .ok_or("the header is short")?
        .copy_from_slice(&value.to_be_bytes());
    Ok(bytes)
}

#[test]
fn an_unknown_entry_format_is_refused() -> Outcome {
    assert!(read_header(header(first())?).is_ok());
    let bytes = set_u32(header(first())?, FORMAT_AT, 2)?;
    assert_eq!(read_header(bytes), Err(Malformed::UnknownFormat(2)));
    Ok(())
}

#[test]
fn rule_sets_start_at_1() -> Outcome {
    let bytes = set_u32(header(first())?, RULES_AT, 0)?;
    assert!(matches!(read_header(bytes), Err(Malformed::Invalid(_))));
    Ok(())
}

#[test]
fn a_linked_entry_is_numbered_2_or_more() -> Outcome {
    let head = ChainHead {
        chain: ChainId(digest("chain")),
        number: Sequence::FIRST,
        entry: EntryId(digest("entry")),
    };
    let link = Link::after(&head).ok_or("the chain has a second number")?;
    let bytes = header(Place::Next(link))?;
    assert!(read_header(bytes.clone()).is_ok());
    let two = raw(|writer| {
        writer.text(&head.chain.to_string()).u64(2);
    });
    for number in [0, 1] {
        let edited = replace(
            &bytes,
            &two,
            &raw(|writer| {
                writer.text(&head.chain.to_string()).u64(number);
            }),
        )?;
        assert!(matches!(read_header(edited), Err(Malformed::Invalid(_))));
    }
    Ok(())
}

#[test]
fn an_unknown_place_is_refused() -> Outcome {
    let mut bytes = header(first())?;
    *bytes.get_mut(PLACE_AT).ok_or("the header is short")? = 4;
    assert!(matches!(
        read_header(bytes),
        Err(Malformed::UnknownTag { what: "place", .. })
    ));
    Ok(())
}

#[test]
fn a_salt_is_32_bytes() -> Outcome {
    let mut writer = Writer::new("salt-test");
    writer.bytes(&[0; 31]).bytes(b"content");
    let bytes = writer.finish();
    let mut reader = crate::bytes::Reader::new(&bytes, "salt-test")?;
    assert_eq!(
        Sealed::read(&mut reader),
        Err(Malformed::Invalid("a salt is 32 bytes"))
    );
    Ok(())
}

#[test]
fn a_group_is_16_bytes() -> Outcome {
    let content = change(
        fields(vec![field("field-one", Seen::default())])?,
        Authority::Relaxed,
    );
    let opened = open_edited(&content, |bytes| {
        replace(
            bytes,
            &raw(|writer| {
                writer.bytes(&[0xab; 16]);
            }),
            &raw(|writer| {
                writer.bytes(&[0xab; 15]);
            }),
        )
    })?;
    assert_eq!(opened, Err(Malformed::Invalid("a group is 16 bytes")));
    Ok(())
}

fn from(origin: Origin) -> Result<Content, Box<dyn Error>> {
    let Content::Change(mut content) = change(
        fields(vec![field("field-one", Seen::default())])?,
        Authority::Relaxed,
    ) else {
        return Err("a change is a change".into());
    };
    content.origin = Some(origin);
    Ok(Content::Change(content))
}

/// Vectors: the content hash of one change with everything an origin can
/// say, and of one statement of two finished transactions, each under a salt
/// of zeros.
#[test]
fn an_origin_and_a_finish_read_back_and_reproduce_their_vectors() -> Outcome {
    let operation = Operation {
        command: "Rename".into(),
        user: Some("user-one".into()),
        undoes: Some(Undoes::Transaction("transaction-zero".into())),
        client: Some("client-one".into()),
        lineage: vec!["First".into(), "Rename".into()],
    };
    let bare = Operation {
        user: None,
        undoes: None,
        client: None,
        lineage: Vec::new(),
        ..operation.clone()
    };
    let origin = |operation| Origin {
        transaction: "transaction-one".into(),
        operation,
    };
    for operation in [None, Some(bare)] {
        let content = from(origin(operation))?;
        assert_eq!(
            Sealed::seal(&content, Salt([0; 32])).open()?,
            Opened::Content(content)
        );
    }
    let finish = |transaction: &str| Finish {
        transaction: transaction.into(),
        user: "user-one".into(),
    };
    let finished =
        FinishedTransactions::new(node(1), vec![finish("two"), finish("one")]).ok_or("distinct")?;
    for (content, vector) in [
        (
            from(origin(Some(operation)))?,
            "blake3:7633dadae54ddb0290db6565f914a0bddff460184d7fd2f0d74d079d1a411429",
        ),
        (
            Content::FinishedTransactions(finished),
            "blake3:5e364339abf1acda5cf3880b6b78741c2309d8ce219273bdfee0daa86564f9d0",
        ),
    ] {
        let sealed = Sealed::seal(&content, Salt([0; 32]));
        assert_eq!(sealed.open()?, Opened::Content(content));
        assert_eq!(sealed.hash().0.to_string(), vector);
    }
    Ok(())
}

/// What an undo in a session says it takes back, as bytes, and the content
/// hash of the change.
#[test]
fn an_undo_in_a_session_names_its_entries_and_no_user() -> Outcome {
    let session = EntryId(digest("session"));
    let (mut one, mut two) = (EntryId(digest("one")), EntryId(digest("two")));
    if two < one {
        (one, two) = (two, one);
    }
    let made = |by: ActsBy, user: Option<&str>, undoes| -> Result<Content, Box<dyn Error>> {
        let Content::Change(mut content) = from(Origin {
            transaction: "transaction-one".into(),
            operation: Some(Operation {
                command: "Undo".into(),
                user: user.map(Into::into),
                undoes,
                client: None,
                lineage: Vec::new(),
            }),
        })?
        else {
            return Err("a change is a change".into());
        };
        content.by = by;
        Ok(Content::Change(content))
    };
    let inside = || ActsBy::Session {
        session,
        grant: None,
        proof: None,
    };
    let entries = Undoes::entries([two, one, two]);
    let content = made(inside(), None, entries.clone())?;
    let sealed = Sealed::seal(&content, Salt([0; 32]));
    assert_eq!(sealed.open()?, Opened::Content(content));
    let layout = raw(|writer| {
        writer
            .text("transaction-one")
            .tag(1)
            .text("Undo")
            .tag(0)
            .tag(2)
            .u64(2)
            .text(&one.to_string())
            .text(&two.to_string())
            .tag(0)
            .u64(0);
    });
    assert!(
        sealed
            .bytes
            .windows(layout.len())
            .any(|window| window == layout)
    );
    assert_eq!(
        sealed.hash().0.to_string(),
        "blake3:0b775e6c5c600108773509cdf64592ff56444e3ed8b1a35ea80a278b9a341a42"
    );
    let text = Some(Undoes::Transaction("transaction-zero".into()));
    let outside = ActsBy::Designation(ListVersion::FIRST);
    for content in [
        made(inside(), Some("somebody"), None)?,
        made(inside(), None, text.clone())?,
        made(outside.clone(), None, entries)?,
    ] {
        assert_eq!(
            Sealed::seal(&content, Salt([0; 32])).open(),
            Err(Malformed::Invalid(
                "a change in a session names no user, and only one there names the entries it undoes"
            ))
        );
    }
    let user = made(outside, Some("somebody"), text)?;
    assert!(Sealed::seal(&user, Salt([0; 32])).open().is_ok());
    assert_eq!(Undoes::entries([]), None);
    for wrong in [Vec::new(), vec![two, one], vec![one, one]] {
        let content = made(inside(), None, Some(Undoes::Entries(wrong)))?;
        assert!(Sealed::seal(&content, Salt([0; 32])).open().is_err());
    }
    Ok(())
}

#[test]
fn finished_transactions_are_named_once_in_order_and_never_none() -> Outcome {
    let finish = |transaction: &str| Finish {
        transaction: transaction.into(),
        user: "user".into(),
    };
    assert_eq!(FinishedTransactions::new(node(1), Vec::new()), None);
    assert_eq!(
        FinishedTransactions::new(node(1), vec![finish("one"), finish("one")]),
        None
    );
    // Two users can choose one id.
    let other = Finish {
        user: "other".into(),
        ..finish("one")
    };
    let two = FinishedTransactions::new(node(1), vec![finish("one"), other.clone()])
        .ok_or("two users")?;
    assert_eq!(two.transactions(), [other, finish("one")]);
    let two = Content::FinishedTransactions(two);
    assert_eq!(
        Sealed::seal(&two, Salt([0; 32])).open()?,
        Opened::Content(two)
    );
    let content = Content::FinishedTransactions(
        FinishedTransactions::new(node(1), vec![finish("aa"), finish("bb")]).ok_or("distinct")?,
    );
    assert_eq!(
        open_edited(&content, |bytes| replace(bytes, b"bb", b"aa"))?,
        Err(Malformed::Invalid("finished transactions are ordered"))
    );
    let one = Content::FinishedTransactions(
        FinishedTransactions::new(node(1), vec![finish("aa")]).ok_or("one")?,
    );
    let listed = raw(|writer| {
        writer.u64(1).text("aa").text("user");
    });
    let none = raw(|writer| {
        writer.u64(0);
    });
    assert_eq!(
        open_edited(&one, |bytes| replace(bytes, &listed, &none))?,
        Err(Malformed::Invalid(
            "a statement names at least one finished transaction"
        ))
    );
    Ok(())
}

#[test]
fn a_node_list_is_read_in_node_order() -> Outcome {
    let (one, two) = (member(1, VOTER), member(2, VOTER));
    let content = founding(voters(&[1, 2])?, Vec::new());
    // Swapping the node ids leaves each key and role in place, so the
    // members are distinct and out of order.
    let opened = open_edited(&content, |bytes| {
        let placeholder = NodeId(digest("placeholder")).to_string();
        let bytes = replace(
            bytes,
            one.node.to_string().as_bytes(),
            placeholder.as_bytes(),
        )?;
        let bytes = replace(
            &bytes,
            two.node.to_string().as_bytes(),
            one.node.to_string().as_bytes(),
        )?;
        replace(
            &bytes,
            placeholder.as_bytes(),
            two.node.to_string().as_bytes(),
        )
    })?;
    assert!(matches!(opened, Err(Malformed::Invalid(_))));
    Ok(())
}

#[test]
fn a_node_list_names_each_node_and_each_key_once_and_has_a_voter() {
    let mut twice = member(2, VOTER);
    twice.node = node(1);
    assert_eq!(
        NodeList::new(vec![member(1, VOTER), twice]),
        Err(InvalidList::RepeatedNode)
    );
    let mut shared = member(2, VOTER);
    shared.key = key(1).public();
    assert_eq!(
        NodeList::new(vec![member(1, VOTER), shared]),
        Err(InvalidList::RepeatedKey)
    );
    assert_eq!(
        NodeList::new(vec![member(1, RECEIPTS_ONLY), member(2, Roles::default())]),
        Err(InvalidList::NoVoter)
    );
}

#[test]
fn a_recovery_key_is_named_once() -> Outcome {
    let nodes = voters(&[1])?;
    let ranked = founding(nodes.clone(), vec![key(3).public(), key(2).public()]);
    assert!(Sealed::seal(&ranked, Salt([0; 32])).open().is_ok());
    let repeated = founding(
        nodes,
        vec![key(2).public(), key(3).public(), key(2).public()],
    );
    assert!(matches!(
        Sealed::seal(&repeated, Salt([0; 32])).open(),
        Err(Malformed::Invalid(_))
    ));
    Ok(())
}

// Each set in the signed bytes is read only in ascending order with no
// member twice. Each test names two members, then names the first twice.

#[test]
fn entries_seen_are_named_once_in_order() -> Outcome {
    let (one, two) = (EntryId(digest("one")), EntryId(digest("two")));
    let seen = change(
        fields(vec![field("field-one", Seen::new(vec![one, two]))])?,
        Authority::Relaxed,
    );
    let opened = open_edited(&seen, |bytes| {
        replace(
            bytes,
            two.to_string().as_bytes(),
            one.to_string().as_bytes(),
        )
    })?;
    assert!(matches!(
        opened,
        Err(Malformed::Invalid("entries seen are ordered by id"))
    ));
    Ok(())
}

#[test]
fn fields_are_named_once_in_order() -> Outcome {
    let named = change(
        fields(vec![
            field("field-one", Seen::default()),
            field("field-two", Seen::default()),
        ])?,
        Authority::Relaxed,
    );
    let opened = open_edited(&named, |bytes| replace(bytes, b"field-two", b"field-one"))?;
    assert!(matches!(
        opened,
        Err(Malformed::Invalid("fields are ordered"))
    ));
    Ok(())
}

#[test]
fn votes_are_named_once_in_voter_order() -> Outcome {
    let ballot = Ballot {
        owner: PrincipalId(digest("owner")),
        root: Root::Thing(ThingId(digest("thing"))),
        ty: TypeName::new("rules-test", "Note", 1),
        subject: Subject::Entity("note".into()),
        record: RecordVersion(1),
        list: ListVersion::FIRST,
        change: digest("change"),
    };
    let votes = vec![
        ballot.vote(&round(), node(1), MARK, &key(1)),
        ballot.vote(&round(), node(2), MARK, &key(2)),
    ];
    let strict = change(
        fields(vec![field("field-one", Seen::default())])?,
        Authority::Strict(Decision::new(
            RecordVersion(1),
            ListVersion::FIRST,
            round(),
            votes,
        )),
    );
    let opened = open_edited(&strict, |bytes| {
        replace(
            bytes,
            node(2).to_string().as_bytes(),
            node(1).to_string().as_bytes(),
        )
    })?;
    assert!(matches!(
        opened,
        Err(Malformed::Invalid("votes are ordered by voter"))
    ));
    Ok(())
}

#[test]
fn receipt_heads_are_named_once_in_chain_order() -> Outcome {
    let heads = [ChainId(digest("left")), ChainId(digest("right"))].map(|chain| ChainHead {
        chain,
        number: Sequence::FIRST,
        entry: EntryId(digest("head")),
    });
    let receipt = Content::Receipt(
        Receipt::new(
            PrincipalId(digest("owner")),
            ListVersion::FIRST,
            node(1),
            heads.to_vec(),
            WallTime(0),
        )
        .ok_or("two chains are two heads")?,
    );
    let [left, right] = heads;
    let opened = open_edited(&receipt, |bytes| {
        replace(
            bytes,
            right.chain.to_string().as_bytes(),
            left.chain.to_string().as_bytes(),
        )
    })?;
    assert!(matches!(
        opened,
        Err(Malformed::Invalid("heads are ordered by chain"))
    ));
    Ok(())
}

#[test]
fn a_receipt_names_removals_and_ends_once_in_id_order() -> Outcome {
    let mut removals = ["one removal", "another"].map(|name| EntryId(digest(name)));
    let mut ends = ["one end", "another end"].map(|name| EntryId(digest(name)));
    let receipt = Receipt::new(
        PrincipalId(digest("owner")),
        ListVersion::FIRST,
        node(1),
        Vec::new(),
        WallTime(7),
    )
    .ok_or("no heads")?
    .naming([removals.as_slice(), &removals].concat())
    .ending([ends.as_slice(), &ends].concat());
    removals.sort_unstable();
    ends.sort_unstable();
    assert_eq!(receipt.removals(), removals);
    assert_eq!(receipt.ends(), ends);
    let named = [removals, ends].map(|names| names.map(|name| name.to_string()));
    let [[low, high], [first, last]] = &named;
    let receipt = Content::Receipt(receipt);
    // The heads, the removals, the ends and the time end the content.
    let layout = raw(|writer| {
        writer.u64(0).u64(2).text(low).text(high);
        writer.u64(2).text(first).text(last).u64(7);
    });
    let sealed = Sealed::seal(&receipt, Salt([0; 32]));
    assert!(sealed.bytes.ends_with(&layout));
    assert_eq!(
        sealed.hash().0.to_string(),
        "blake3:bf0936f06d8084b667a1e57db7a666776272000d3091f447a6615c577e9e7a55"
    );
    let refusals = ["removals are ordered by id", "ends are ordered by id"];
    for ([low, high], refusal) in named.iter().zip(refusals) {
        let pair = |one: &str, other: &str| {
            raw(|writer| {
                writer.text(one).text(other);
            })
        };
        for wrong in [pair(high, low), pair(low, low)] {
            let opened = open_edited(&receipt, |bytes| replace(bytes, &pair(low, high), &wrong))?;
            assert_eq!(opened, Err(Malformed::Invalid(refusal)));
        }
    }
    Ok(())
}

#[test]
fn old_signers_and_their_votes_are_named_once_in_order() -> Outcome {
    let proposal = ListProposal {
        owner: PrincipalId(digest("owner")),
        from: ListVersion::FIRST,
        nodes: voters(&[3])?,
    };
    let cast = |subject: &str| Cast {
        ty: TypeName::new("rules-test", "Note", 1),
        subject: Subject::Entity(subject.into()),
        record: RecordVersion(1),
        change: digest("change"),
    };
    let outgoing = vec![
        proposal.outgoing(
            node(1),
            vec![cast("subject-one"), cast("subject-two")],
            &key(1),
        ),
        proposal.outgoing(node(2), Vec::new(), &key(2)),
    ];
    let list_change = Content::ChangeNodes(proposal.signed(outgoing, Vec::new()));
    let opened = open_edited(&list_change, |bytes| {
        replace(
            bytes,
            node(2).to_string().as_bytes(),
            node(1).to_string().as_bytes(),
        )
    })?;
    assert!(matches!(
        opened,
        Err(Malformed::Invalid("old signers are ordered"))
    ));
    let opened = open_edited(&list_change, |bytes| {
        replace(bytes, b"subject-two", b"subject-one")
    })?;
    assert!(matches!(
        opened,
        Err(Malformed::Invalid("an old signer's votes are ordered"))
    ));
    Ok(())
}

#[test]
fn a_receipt_names_one_head_for_each_chain_and_numbers_from_1() -> Outcome {
    let chain = ChainId(digest("chain"));
    let head = |entry: &str| ChainHead {
        chain,
        number: Sequence::FIRST,
        entry: EntryId(digest(entry)),
    };
    let owner = PrincipalId(digest("owner"));
    assert_eq!(
        Receipt::new(
            owner,
            ListVersion::FIRST,
            node(1),
            vec![head("a"), head("b")],
            WallTime(0)
        ),
        None
    );
    let receipt = Content::Receipt(
        Receipt::new(
            owner,
            ListVersion::FIRST,
            node(1),
            vec![head("a")],
            WallTime(0),
        )
        .ok_or("one head is one chain")?,
    );
    let opened = open_edited(&receipt, |bytes| {
        replace(
            bytes,
            &raw(|writer| {
                writer.text(&chain.to_string()).u64(1);
            }),
            &raw(|writer| {
                writer.text(&chain.to_string()).u64(0);
            }),
        )
    })?;
    assert_eq!(opened, Err(Malformed::Invalid("chain numbers start at 1")));
    Ok(())
}

#[test]
fn an_edit_names_at_least_one_field() -> Outcome {
    let content = change(
        fields(vec![field("field-one", Seen::default())])?,
        Authority::Relaxed,
    );
    let one_field = raw(|writer| {
        writer
            .tag(1)
            .u64(1)
            .text("field-one")
            .tag(1)
            .bytes(b"value")
            .u64(0)
            .u64(1);
    });
    let opened = open_edited(&content, |bytes| {
        replace(
            bytes,
            &one_field,
            &raw(|writer| {
                writer.tag(1).u64(0);
            }),
        )
    })?;
    assert_eq!(
        opened,
        Err(Malformed::Invalid("an edit names at least one field"))
    );
    Ok(())
}

fn height(height: u64) -> Result<Height, Box<dyn Error>> {
    Ok(Height::new(height).ok_or("heights start at 1")?)
}

/// The bytes of names and the height stated beside them.
fn names_then_height(writer: &mut Writer, named: &[EntryId], height: u64) {
    writer
        .list(named, |writer, entry| {
            writer.text(&entry.to_string());
        })
        .u64(height);
}

/// The layout of the two forms of an edit, with the height as a big-endian
/// 64-bit number after the names.
#[test]
fn a_change_and_a_removal_state_a_height_beside_the_names() -> Outcome {
    let named = [EntryId(digest("one")), EntryId(digest("two"))];
    let seen = |at| -> Result<Seen, Box<dyn Error>> { Ok(Seen::new(named.into()).at(height(at)?)) };
    let mut ordered = named;
    ordered.sort();
    for stated in [1, 0x0102_0304_0506_0708, u64::MAX] {
        let set = change(
            fields(vec![field("field-one", seen(stated)?)])?,
            Authority::Relaxed,
        );
        let set_bytes = raw(|writer| {
            writer
                .tag(1)
                .u64(1)
                .text("field-one")
                .tag(1)
                .bytes(b"value");
            names_then_height(writer, &ordered, stated);
        });
        let removal = change(Edit::Remove(seen(stated)?), Authority::Relaxed);
        let removal_bytes = raw(|writer| {
            writer.tag(2);
            names_then_height(writer, &ordered, stated);
        });
        for (content, layout) in [(set, set_bytes), (removal, removal_bytes)] {
            let sealed = Sealed::seal(&content, Salt([0; 32]));
            assert_eq!(sealed.open()?, Opened::Content(content));
            assert!(
                sealed
                    .bytes
                    .windows(layout.len())
                    .any(|window| window == layout)
            );
        }
    }
    Ok(())
}

/// Vectors: the content hash of one change and of one removal, each under a
/// salt of zeros, stating height 7 above one named entry.
#[test]
fn a_change_and_a_removal_reproduce_their_vectors() -> Outcome {
    let seen = Seen::new(vec![EntryId(digest("one"))]).at(height(7)?);
    for (edit, vector) in [
        (
            fields(vec![field("field-one", seen.clone())])?,
            "blake3:8c2a9fd91e57ced41b7a4c37ea1d565b417fc17ab17735091625907b456ca41c",
        ),
        (
            Edit::Remove(seen),
            "blake3:0914fee041cc34eed6e481cfe717653c4e34452089eaa848dff77ac2dc4af1d3",
        ),
    ] {
        let content = change(edit, Authority::Relaxed);
        assert_eq!(
            Sealed::seal(&content, Salt([0; 32])).hash().0.to_string(),
            vector
        );
    }
    Ok(())
}

/// Vectors: what a change names as the statement it is written under, as
/// bytes, and the content hash of a change that names it.
#[test]
fn what_a_change_is_written_under_reproduces_its_vectors() -> Outcome {
    let statement = EntryId(digest("statement"));
    let second = ListVersion::FIRST.next().ok_or("a second list")?;
    let named = statement.to_string();
    for (by, layout, vector) in [
        (
            ActsBy::Designation(second),
            raw(|writer| {
                writer.tag(1).u64(2);
            }),
            "blake3:a66d9b83f9bc4f28e2ecf304b36113b50772dcdc3b4ec0ff628b98cf082895f8",
        ),
        (
            ActsBy::Statement(statement),
            raw(|writer| {
                writer.tag(2).text(&named);
            }),
            "blake3:4b9a62d0eeb6550cc711a1b5086da81b0de227d88548e2c47a81d5d647cbb24c",
        ),
        (
            ActsBy::Grant {
                grant: statement,
                list: second,
            },
            raw(|writer| {
                writer.tag(3).text(&named).u64(2);
            }),
            "blake3:9a80f6a4d974cdc36f21b5e46f470d631d1c8ef11721be47830aa292e97aa9d3",
        ),
        (
            ActsBy::Session {
                session: statement,
                grant: None,
                proof: None,
            },
            raw(|writer| {
                writer.tag(4).text(&named).tag(0).tag(0);
            }),
            "blake3:cd7dc6a763a4673fd65b9cc0442cc80f620d05062f2370becf18442d3545f59e",
        ),
        (
            ActsBy::Session {
                session: statement,
                grant: Some(statement),
                proof: Some(Box::new(SignIn {
                    page: statement,
                    login: statement,
                    keys: statement,
                    token: "a.b.c".into(),
                })),
            },
            raw(|writer| {
                writer.tag(4).text(&named).tag(1).text(&named).tag(1);
                writer.text(&named).text(&named).text(&named).text("a.b.c");
            }),
            "blake3:90ca50db636cdc2adb378685158bb545dc7ef199e6d1608749614d59949a5e72",
        ),
    ] {
        let Content::Change(mut change) = change(Edit::Remove(Seen::default()), Authority::Relaxed)
        else {
            return Err("a change".into());
        };
        change.by = by;
        // The writer, then whom it writes for, then the statement.
        let before = raw(|writer| {
            writer
                .text(&change.writer.to_string())
                .text(&change.made_for.to_string());
        });
        let content = Content::Change(change);
        let sealed = Sealed::seal(&content, Salt([0; 32]));
        let whole = [before, layout].concat();
        assert!(
            sealed
                .bytes
                .windows(whole.len())
                .any(|window| window == whole)
        );
        assert_eq!(sealed.hash().0.to_string(), vector);
        assert_eq!(sealed.open()?, Opened::Content(content));
    }
    Ok(())
}

#[test]
fn a_height_of_0_or_a_missing_height_is_refused() -> Outcome {
    let seen = Seen::new(vec![EntryId(digest("one"))]).at(height(7)?);
    let named = [EntryId(digest("one"))];
    let stated = raw(|writer| names_then_height(writer, &named, 7));
    let zero = raw(|writer| names_then_height(writer, &named, 0));
    let missing = stated
        .get(..stated.len().saturating_sub(8))
        .ok_or("a height is 8 bytes")?;
    for edit in [
        fields(vec![field("field-one", seen.clone())])?,
        Edit::Remove(seen),
    ] {
        let content = change(edit, Authority::Relaxed);
        assert_eq!(
            open_edited(&content, |bytes| replace(bytes, &stated, &zero))?,
            Err(Malformed::Invalid("heights start at 1"))
        );
        assert!(open_edited(&content, |bytes| replace(bytes, &stated, missing))?.is_err());
    }
    Ok(())
}

#[test]
fn a_height_is_one_more_than_the_greatest_below_it_and_never_overflows() -> Outcome {
    assert_eq!(Height::above([]), Height::FIRST);
    assert_eq!(
        Height::above([height(3)?, height(7)?, height(2)?]),
        height(8)?
    );
    assert_eq!(
        Height::above([height(u64::MAX)?, height(1)?]),
        height(u64::MAX)?
    );
    Ok(())
}

/// A signature that `verify` accepts and `verify_strict` refuses: its R is
/// the identity point, which has small order. Made outside this crate from
/// the secret of seed `[1; 32]` as S = k * a, so [S]B - [k]A is the identity.
#[test]
fn a_signature_is_checked_strictly() -> Outcome {
    let signer = key(1);
    let public = signer.public();
    assert_eq!(
        public.to_string(),
        "ed25519:8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"
    );
    let bytes: [u8; 64] = crate::bytes::unhex(concat!(
        "0100000000000000000000000000000000000000000000000000000000000000",
        "4f8ccc002d340c0c5601f66c60479bf55c2ba4ac7e63d958026062464a3c3b0a"
    ))
    .ok_or("the signature is 64 bytes")?;
    let PublicKey::Ed25519(key_bytes) = public;
    let lenient = ed25519_dalek::VerifyingKey::from_bytes(&key_bytes)?;
    assert!(
        lenient
            .verify_strict(b"strict", &ed25519_dalek::Signature::from_bytes(&bytes))
            .is_err()
    );
    #[allow(deprecated)]
    let accepted = {
        use ed25519_dalek::Verifier as _;
        lenient.verify(b"strict", &ed25519_dalek::Signature::from_bytes(&bytes))
    };
    assert!(
        accepted.is_ok(),
        "the vector is not a valid lenient signature"
    );
    assert!(
        public
            .verify(b"strict", &Signature::Ed25519(bytes))
            .is_err()
    );
    Ok(())
}

#[test]
fn a_content_hash_covers_the_salt_and_the_content() -> Outcome {
    let content = founding(voters(&[1])?, Vec::new());
    let other = founding(voters(&[2])?, Vec::new());
    let hash = Sealed::seal(&content, Salt([0; 32])).hash();
    assert_ne!(hash, Sealed::seal(&content, Salt([1; 32])).hash());
    assert_ne!(hash, Sealed::seal(&other, Salt([0; 32])).hash());
    Ok(())
}

/// An entry id covers the header and the signature. A founded id covers the
/// header and not the signature.
#[test]
fn an_entry_id_covers_the_signature_and_a_founded_id_does_not() -> Outcome {
    let nodes = voters(&[1])?;
    let unsigned = |salt: u8| {
        crate::Unsigned::new(
            RuleSet::CURRENT,
            Starts(1),
            Place::First {
                key: key(1).public(),
                opens: Opens::Founding(RootKind::Thing),
            },
            &founding(nodes.clone(), Vec::new()),
            Salt([salt; 32]),
        )
    };
    let mine = unsigned(0).sign(&key(1));
    let other_signature = unsigned(0).sign(&key(2));
    let other_header = unsigned(1).sign(&key(1));
    assert_eq!(mine.header().founds(), other_signature.header().founds());
    assert_ne!(mine.header().id(), other_signature.header().id());
    assert_ne!(mine.header().founds(), other_header.header().founds());
    assert_ne!(mine.header().id(), other_header.header().id());
    Ok(())
}

fn round() -> Round {
    Round {
        number: 1,
        proposer: node(1),
    }
}

fn ballot() -> Ballot {
    Ballot {
        owner: PrincipalId(digest("owner")),
        root: Root::Thing(ThingId(digest("thing"))),
        ty: TypeName::new("rules-test", "Note", 1),
        subject: Subject::Entity("note".into()),
        record: RecordVersion(1),
        list: ListVersion::FIRST,
        change: digest("change"),
    }
}

/// A ballot's bytes change with each of its fields, so a vote holds only for
/// the ballot it was cast on.
#[test]
fn a_ballot_covers_every_field() -> Outcome {
    let base = ballot();
    let edit =
        |name: &str| -> Result<Edit, Box<dyn Error>> { fields(vec![field(name, Seen::default())]) };
    let changed: Vec<(&str, Ballot)> = vec![
        (
            "owner",
            Ballot {
                owner: PrincipalId(digest("other")),
                ..base.clone()
            },
        ),
        (
            "root",
            Ballot {
                root: Root::Thing(ThingId(digest("other"))),
                ..base.clone()
            },
        ),
        (
            "type",
            Ballot {
                ty: TypeName::new("rules-test", "Other", 1),
                ..base.clone()
            },
        ),
        (
            "subject",
            Ballot {
                subject: Subject::Entity("other".into()),
                ..base.clone()
            },
        ),
        (
            "record",
            Ballot {
                record: RecordVersion(2),
                ..base.clone()
            },
        ),
        (
            "list",
            Ballot {
                list: ListVersion::FIRST.next().ok_or("a second list version")?,
                ..base.clone()
            },
        ),
        (
            "change",
            Ballot {
                change: digest("other"),
                ..base.clone()
            },
        ),
    ];
    for (field, ballot) in &changed {
        assert_ne!(
            ballot.signing_bytes(&round(), &MARK),
            base.signing_bytes(&round(), &MARK),
            "the ballot does not cover its {field}"
        );
    }
    let (owner, root, ty, subject) = (base.owner, base.root, base.ty.clone(), base.subject.clone());
    let one = edit("field-one")?.ballot(owner, root, &ty, &subject, base.record, base.list);
    let two = edit("field-two")?.ballot(owner, root, &ty, &subject, base.record, base.list);
    assert_ne!(one.change, two.change, "the ballot does not cover the edit");
    let higher = fields(vec![field("field-one", Seen::default().at(height(2)?))])?.ballot(
        owner,
        root,
        &ty,
        &subject,
        base.record,
        base.list,
    );
    assert_ne!(
        one.change, higher.change,
        "the ballot does not cover the height"
    );

    let list = voters(&[1])?;
    let vote = base.vote(&round(), node(1), MARK, &key(1));
    assert_eq!(list.verify_majority(&base, &round(), &[vote]), Ok(()));
    for (field, ballot) in &changed {
        assert_eq!(
            list.verify_majority(ballot, &round(), &[vote]),
            Err(MajorityRefused::BadSignature(node(1))),
            "a vote held for a ballot with another {field}"
        );
    }
    for mark in other_marks() {
        let altered = Vote { mark, ..vote };
        assert!(!base.is_voted(&round(), &altered, &key(1).public()));
        assert_eq!(
            list.verify_majority(&base, &round(), &[altered]),
            Err(MajorityRefused::BadSignature(node(1)))
        );
    }
    Ok(())
}

/// A vote cast in one round proves nothing in another, so votes from two
/// rounds never make one majority.
#[test]
fn a_majority_votes_in_one_round() -> Outcome {
    let list = voters(&[1, 2, 3])?;
    let ballot = ballot();
    let two = Round {
        number: 2,
        ..round()
    };
    let other_proposer = Round {
        proposer: node(2),
        ..round()
    };
    let one = ballot.vote(&round(), node(1), MARK, &key(1));
    for other in [two, other_proposer] {
        let votes = [one, ballot.vote(&other, node(2), MARK, &key(2))];
        assert_eq!(
            list.verify_majority(&ballot, &round(), &votes),
            Err(MajorityRefused::BadSignature(node(2)))
        );
        assert_eq!(
            list.verify_majority(&ballot, &other, &votes),
            Err(MajorityRefused::BadSignature(node(1)))
        );
    }
    Ok(())
}

fn motion(subject: &str, value: &str) -> Result<Motion, Box<dyn Error>> {
    Ok(Motion {
        ty: TypeName::new("rules-test", "Note", 1),
        subject: Subject::Entity(subject.into()),
        edit: fields(vec![FieldEdit {
            value: Some(Payload::new(value.as_bytes().to_vec())),
            ..field("field-one", Seen::default())
        }])?,
        ready: Vec::new(),
    })
}

fn term(motion: &Motion) -> Term {
    Term {
        owner: PrincipalId(digest("owner")),
        record: motion.record(Root::Thing(ThingId(digest("thing")))),
        list: ListVersion::FIRST,
        round: round(),
    }
}

fn finished(motion: &Motion, version: u64, signers: &[u8]) -> Finished {
    let term = term(motion);
    let version = RecordVersion(version);
    let ballot = motion.ballot(term.owner, term.record.root(), version, term.list);
    let votes = signers
        .iter()
        .map(|seed| ballot.vote(&term.round, node(*seed), MARK, &key(*seed)))
        .collect();
    Finished {
        motion: motion.clone(),
        decision: Decision::new(version, term.list, term.round, votes),
    }
}

/// A finished record is checked from itself and the list it names.
#[test]
fn a_finished_record_proves_itself_to_one_list() -> Outcome {
    let nodes = voters(&[1, 2, 3])?;
    let motion = motion("note", "x")?;
    let Term {
        owner,
        record,
        list,
        ..
    } = term(&motion);
    let second = list.next().ok_or("a second list")?;
    let whole = finished(&motion, 1, &[1, 2]);
    assert_eq!(whole.verify(owner, record.root(), &nodes, list), Ok(()));
    assert_eq!(
        whole.verify(owner, record.root(), &nodes, second),
        Err(MajorityRefused::OtherList(list))
    );
    assert_eq!(
        finished(&motion, 1, &[1]).verify(owner, record.root(), &nodes, list),
        Err(MajorityRefused::Minority {
            signed: 1,
            voters: 3
        })
    );
    Ok(())
}

/// A promise is signed over the whole term and the vote it shows.
#[test]
fn a_promise_covers_every_field() -> Outcome {
    let base = term(&motion("note", "x")?);
    let vote = LatestVote {
        record: RecordVersion(1),
        list: base.list,
        round: base.round,
        change: digest("change"),
    };
    let promise = base.promise(node(1), Some(vote), MARK, &key(1));
    assert!(base.is_promised(&promise, &key(1).public()));
    let second = base.list.next().ok_or("a second list")?;
    let raised = Round {
        number: 2,
        ..base.round
    };
    let terms = [
        Term {
            owner: PrincipalId(digest("other")),
            ..base.clone()
        },
        Term {
            record: motion("other", "x")?.record(base.record.root()),
            ..base.clone()
        },
        Term {
            list: second,
            ..base.clone()
        },
        Term {
            round: raised,
            ..base.clone()
        },
    ];
    for other in terms {
        assert!(!other.is_promised(&promise, &key(1).public()), "{other:?}");
    }
    let shown = [
        None,
        Some(LatestVote {
            record: RecordVersion(2),
            ..vote
        }),
        Some(LatestVote {
            list: second,
            ..vote
        }),
        Some(LatestVote {
            round: raised,
            ..vote
        }),
        Some(LatestVote {
            change: digest("other"),
            ..vote
        }),
    ];
    for latest in shown {
        let altered = Promise { latest, ..promise };
        assert!(!base.is_promised(&altered, &key(1).public()), "{altered:?}");
    }
    for mark in other_marks() {
        let altered = Promise { mark, ..promise };
        assert!(!base.is_promised(&altered, &key(1).public()), "{altered:?}");
    }
    let lent = Promise {
        voter: node(2),
        ..promise
    };
    assert!(!base.is_promised(&lent, &key(1).public()));

    let nodes = voters(&[1, 2, 3])?;
    let two = base.promise(node(2), None, MARK, &key(2));
    assert_eq!(base.verify_promises(&nodes, &[promise, two]), Ok(()));
    assert_eq!(
        base.verify_promises(&nodes, &[promise, promise]),
        Err(MajorityRefused::VotedTwice(node(1)))
    );
    assert_eq!(
        base.verify_promises(&nodes, &[two]),
        Err(MajorityRefused::Minority {
            signed: 1,
            voters: 3
        })
    );
    Ok(())
}

/// One record has one line of versions, whatever major a change names it at.
/// The forms of a control type are records apart.
#[test]
fn a_record_has_one_name_at_every_major() -> Outcome {
    let root = Root::Thing(ThingId(digest("thing")));
    let id = |package: &str, major| {
        let ty = TypeName::new(package, "Type", major);
        let end = EntityRef {
            ty: ty.clone(),
            id: "end".into(),
        };
        let subject = Subject::Edge {
            from: end.clone(),
            to: end,
        };
        RecordId::new(root, &ty, &subject)
    };
    assert_eq!(id("rules-test", 1), id("rules-test", 2));
    assert_ne!(id("rules-test", 1), id("other", 1));
    assert_ne!(id(CONTROL, 1), id(CONTROL, 2));
    let one = id("rules-test", 7);
    assert_eq!(RecordId::from_bytes(&one.to_bytes())?, one);
    let named = raw(|writer| {
        writer
            .text(&root.to_string())
            .text("rules-test")
            .text("Type")
            .u32(0);
    });
    let mut wrong = one.to_bytes();
    let at = wrong
        .windows(named.len())
        .position(|window| window == named)
        .ok_or("the record names its type")?;
    let major = at + named.len() - 1;
    *wrong.get_mut(major).ok_or("a major")? = 1;
    assert!(matches!(
        RecordId::from_bytes(&wrong),
        Err(Malformed::Invalid("a record is named at no major"))
    ));
    Ok(())
}

fn messages() -> Result<Vec<Message>, Box<dyn Error>> {
    let (x, y) = (motion("note", "x")?, motion("note", "y")?);
    let term = term(&x);
    let latest = LatestVote {
        record: RecordVersion(2),
        list: term.list,
        round: term.round,
        change: x.hash(),
    };
    let below = finished(&y, 1, &[1, 2]);
    let promise = term.promise(node(2), Some(latest), MARK, &key(2));
    let vote = x
        .ballot(term.owner, term.record.root(), RecordVersion(2), term.list)
        .vote(&term.round, node(1), MARK, &key(1));
    let declined = [
        Declined::At(Some(term.round)),
        Declined::At(None),
        Declined::Finished(Box::new(below.clone())),
    ];
    let level = reads::level(&[("package-one", 2), ("package-two", 3)], &[1, 2])?;
    let mut all = vec![
        Message::Prepare { term: term.clone() },
        Message::Promised {
            term: term.clone(),
            promised: Box::new(Promised {
                promise,
                motion: Some(x.clone()),
                finished: Some(below.clone()),
            }),
        },
        Message::Propose(Box::new(Proposal {
            term: term.clone(),
            record: RecordVersion(2),
            motion: x,
            below: Some(below),
            promises: vec![promise, term.promise(node(1), None, MARK, &key(1))],
            vote,
        })),
        Message::Voted {
            term: term.clone(),
            vote,
        },
    ];
    all.extend(declined.into_iter().map(|why| Message::Declined {
        term: term.clone(),
        why,
    }));
    let vote = LatestVote {
        change: level.hash(),
        ..latest
    };
    all.extend([
        Message::Promised {
            term: term.clone(),
            promised: Box::new(Promised {
                promise: term.promise(node(2), Some(vote), MARK, &key(2)),
                motion: Some(level.clone()),
                finished: None,
            }),
        },
        Message::AskReads {
            term: term.clone(),
            packages: vec!["package-one".into(), "package-two".into()],
            below: None,
        },
        Message::AskReads {
            term: term.clone(),
            packages: vec!["package-one".into()],
            below: Some(Box::new(finished(&level, 1, &[1, 2]))),
        },
        Message::Reads {
            term: term.clone(),
            stated: level.ready.first().cloned(),
        },
        Message::Reads { term, stated: None },
    ]);
    Ok(all)
}

/// Every message has one form in bytes. The vector is the hash of all of
/// them, one after another.
#[test]
fn messages_reproduce_their_vector() -> Outcome {
    let mut all = Vec::new();
    for message in messages()? {
        let bytes = message.encode();
        assert_eq!(Message::decode(&bytes)?, message);
        for end in 0..bytes.len() {
            assert!(
                bytes
                    .get(..end)
                    .is_some_and(|part| Message::decode(part).is_err())
            );
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(Message::decode(&longer).is_err());
        all.extend(bytes);
    }
    assert_eq!(
        Digest::of("vector", &all).to_string(),
        "blake3:37dc3d4bccf8b9af9bfec2985d5fbeeb382889058a7574a7fbb9251d992ad622"
    );
    Ok(())
}

/// What a voter keeps is read back whole, or not at all.
#[test]
fn what_a_voter_keeps_survives_or_is_refused() -> Outcome {
    let x = motion("note", "x")?;
    let term = term(&x);
    let own = OwnRound {
        list: term.list,
        round: term.round,
    };
    let memory = Memory {
        promised: Some(own),
        latest: Some((
            LatestVote {
                record: RecordVersion(2),
                list: term.list,
                round: term.round,
                change: x.hash(),
            },
            x.clone(),
            WallTime(7),
        )),
        finished: Some(finished(&x, 1, &[1, 2])),
    };
    for memory in [memory.clone(), Memory::default()] {
        assert_eq!(Memory::decode(&memory.encode())?, memory);
    }
    let bytes = memory.encode();
    for at in 0..bytes.len() {
        let mut damaged = bytes.clone();
        *damaged.get_mut(at).ok_or("a byte")? ^= 1;
        assert!(Memory::decode(&damaged).is_err(), "byte {at}");
    }
    assert_eq!(
        Digest::of("vector", &bytes).to_string(),
        "blake3:5ad8cfb84f5c1a3aa37e6e4543c58f08b76d9aaf8a58388b67a747ca6e5dd816"
    );
    // So does the count of what it signed.
    let bytes = MARK.encode();
    assert_eq!(Mark::decode(&bytes)?, MARK);
    for at in 0..bytes.len() {
        let mut damaged = bytes.clone();
        *damaged.get_mut(at).ok_or("a byte")? ^= 1;
        assert!(Mark::decode(&damaged).is_err(), "byte {at}");
    }
    assert!(Mark::is_name(&MARK.name()));
    assert!(
        !Mark::is_name(&term.record.to_bytes()) && !Mark::is_name(&term.record.round_to_bytes())
    );
    let [other_start, later] = other_marks();
    assert_ne!(MARK.name(), other_start.name());
    assert_eq!(MARK.name(), later.name());
    // Its own round stands apart, under a name of its own.
    let bytes = own.encode();
    assert_eq!(OwnRound::decode(&bytes)?, own);
    for at in 0..bytes.len() {
        let mut damaged = bytes.clone();
        *damaged.get_mut(at).ok_or("a byte")? ^= 1;
        assert!(OwnRound::decode(&damaged).is_err(), "byte {at}");
    }
    assert!(Memory::decode(&bytes).is_err() && OwnRound::decode(&memory.encode()).is_err());
    let (memory_name, round_name) = (term.record.to_bytes(), term.record.round_to_bytes());
    assert_eq!(RecordId::round_from_bytes(&round_name)?, term.record);
    assert!(RecordId::from_bytes(&round_name).is_err());
    assert!(RecordId::round_from_bytes(&memory_name).is_err());
    Ok(())
}

/// Vectors: what a vote and a promise sign.
#[test]
fn a_vote_and_a_promise_reproduce_their_vectors() -> Outcome {
    let x = motion("note", "x")?;
    let term = term(&x);
    let vote = x
        .ballot(term.owner, term.record.root(), RecordVersion(1), term.list)
        .vote(&term.round, node(1), MARK, &key(1));
    assert_eq!(
        vote.signature.to_string(),
        "ed25519:1a18dccb9e4e539feb08190b9f219f77e358c96745ec8a56ff533b72117c4322774e27509098635f86258756f3f76e7de96357884d8549269c7d3e6ff901a50e"
    );
    let promise = term.promise(node(1), None, MARK, &key(1));
    assert_eq!(
        promise.signature.to_string(),
        "ed25519:f2f048812d37895fbaba844ca62187baf323c44442685045d7cfaf87de26704f560347212b2811f8278d416cc662f2e10551eded65c0b8dc5355f0581fd58e01"
    );
    Ok(())
}

#[test]
fn only_a_voter_on_the_list_votes() -> Outcome {
    let list = NodeList::new(vec![member(1, VOTER), member(2, RECEIPTS_ONLY)])?;
    let ballot = ballot();
    let votes = [
        ballot.vote(&round(), node(1), MARK, &key(1)),
        ballot.vote(&round(), node(2), MARK, &key(2)),
    ];
    assert_eq!(
        list.verify_majority(&ballot, &round(), &votes),
        Err(MajorityRefused::NotAVoter(node(2)))
    );
    let outsider = [
        ballot.vote(&round(), node(1), MARK, &key(1)),
        ballot.vote(&round(), node(3), MARK, &key(3)),
    ];
    assert_eq!(
        list.verify_majority(&ballot, &round(), &outsider),
        Err(MajorityRefused::NotAVoter(node(3)))
    );
    Ok(())
}

#[test]
fn a_voter_votes_once_and_with_its_own_key() -> Outcome {
    let list = voters(&[1, 2, 3])?;
    let ballot = ballot();
    let once = ballot.vote(&round(), node(1), MARK, &key(1));
    assert_eq!(
        list.verify_majority(&ballot, &round(), &[once, once]),
        Err(MajorityRefused::VotedTwice(node(1)))
    );
    let borrowed = Vote {
        voter: node(2),
        ..once
    };
    assert_eq!(
        list.verify_majority(&ballot, &round(), &[once, borrowed]),
        Err(MajorityRefused::BadSignature(node(2)))
    );
    Ok(())
}

/// A majority is more than half of the voters. Members that do not vote are
/// not counted.
#[test]
fn a_majority_is_more_than_half_of_the_voters() -> Outcome {
    let ballot = ballot();
    let vote = |seed: u8| ballot.vote(&round(), node(seed), MARK, &key(seed));

    let few_voters = NodeList::new(vec![
        member(1, VOTER),
        member(2, RECEIPTS_ONLY),
        member(3, RECEIPTS_ONLY),
    ])?;
    assert_eq!(few_voters.voters(), 1);
    assert_eq!(
        few_voters.verify_majority(&ballot, &round(), &[vote(1)]),
        Ok(())
    );

    let four = voters(&[1, 2, 3, 4])?;
    assert_eq!(
        four.verify_majority(&ballot, &round(), &[vote(1), vote(2)]),
        Err(MajorityRefused::Minority {
            signed: 2,
            voters: 4
        })
    );
    assert_eq!(
        four.verify_majority(&ballot, &round(), &[vote(1), vote(2), vote(3)]),
        Ok(())
    );
    Ok(())
}

/// An old voter's signature on a list change covers the votes it carried.
#[test]
fn an_old_voters_signature_covers_its_votes() -> Outcome {
    let old = voters(&[1, 2, 3])?;
    let proposal = ListProposal {
        owner: PrincipalId(digest("owner")),
        from: ListVersion::FIRST,
        nodes: voters(&[4])?,
    };
    let cast = |subject: &str| Cast {
        ty: TypeName::new("rules-test", "Note", 1),
        subject: Subject::Entity(subject.into()),
        record: RecordVersion(1),
        change: digest("change"),
    };
    let mut outgoing = vec![
        proposal.outgoing(node(1), vec![cast("carried")], &key(1)),
        proposal.outgoing(node(2), Vec::new(), &key(2)),
    ];
    let honest = proposal.clone().signed(
        outgoing.clone(),
        vec![proposal.incoming(node(4), &outgoing, &key(4))],
    );
    assert_eq!(honest.verify(&old), Ok(()));

    let first: &mut Outgoing = outgoing.first_mut().ok_or("two old signers")?;
    first.casts = vec![cast("hidden")];
    let incoming = vec![proposal.incoming(node(4), &outgoing, &key(4))];
    assert_eq!(
        proposal.signed(outgoing, incoming).verify(&old),
        Err(ListChangeRefused::Old(MajorityRefused::BadSignature(node(
            1
        ))))
    );
    Ok(())
}

#[test]
fn every_voter_signs_receipts() {
    assert!(VOTER.signs_receipts());
    assert!(RECEIPTS_ONLY.signs_receipts());
    assert!(!Roles::default().signs_receipts());
    assert!(!RECEIPTS_ONLY.votes());
}

fn no_votes() -> Decision {
    Decision::new(RecordVersion(1), ListVersion::FIRST, round(), Vec::new())
}

fn a_level() -> Authority {
    Authority::Level {
        decision: no_votes(),
        ready: Vec::new(),
    }
}

/// A change of a control type by `node(1)`.
fn control((ty, subject): (TypeName, Subject), edit: Edit, authority: Authority) -> Change {
    Change {
        writer: node(1),
        made_for: PrincipalId(digest("owner")),
        by: ActsBy::Designation(ListVersion::FIRST),
        group: Group([0xab; 16]),
        origin: None,
        ty,
        subject,
        edit,
        authority,
        time: WallTime(0),
    }
}

fn majors(all: &[(&str, u32)]) -> Result<Majors, Box<dyn Error>> {
    let majors: BTreeMap<_, _> = all
        .iter()
        .map(|(package, major)| ((*package).into(), *major))
        .collect();
    Ok(Majors::new(majors).ok_or("a package, and not the control package")?)
}

fn stating(all: &[(&str, u32)]) -> Result<Edit, Box<dyn Error>> {
    Ok(majors(all)?.edit().ok_or("an edit names a field")?)
}

#[test]
fn a_level_is_a_strict_decision_of_the_one_record() -> Outcome {
    let edit = stating(&[("rules-test", 2)])?;
    assert_eq!(
        Control::of(&control(Control::levels(), edit.clone(), a_level()))?,
        Some(Control::Levels(majors(&[("rules-test", 2)])?))
    );
    assert_eq!(
        Control::of(&control(
            Control::levels(),
            edit.clone(),
            Authority::Relaxed
        )),
        Err(Malformed::Invalid(
            "a level is a decision with what the voters read"
        ))
    );
    let (ty, _) = Control::levels();
    assert_eq!(
        Control::of(&control(
            (ty, Subject::Entity("other".into())),
            edit,
            a_level()
        )),
        Err(Malformed::Invalid("a root has one level record"))
    );
    Ok(())
}

#[test]
fn a_stated_major_is_four_bytes_and_is_never_taken_back() -> Outcome {
    let of = |edit| Control::of(&control(Control::levels(), edit, a_level()));
    for value in [None, Some(&b"\0\0\x02"[..]), Some(b"\0\0\0\0\x02")] {
        let edit = fields(vec![FieldEdit {
            field: "rules-test".into(),
            value: value.map(Payload::new),
            seen: Seen::default(),
        }])?;
        assert_eq!(
            of(edit),
            Err(Malformed::Invalid("a stated major is four bytes"))
        );
    }
    assert_eq!(
        of(Edit::Remove(Seen::default())),
        Err(Malformed::Invalid("a stated major is never removed"))
    );
    Ok(())
}

#[test]
fn no_level_governs_the_control_types() -> Outcome {
    assert_eq!(Majors::new(BTreeMap::from([(CONTROL.into(), 2)])), None);
    let edit = fields(vec![FieldEdit {
        field: CONTROL.into(),
        value: Some(Payload::new(2_u32.to_be_bytes().as_slice())),
        seen: Seen::default(),
    }])?;
    assert_eq!(
        Control::of(&control(Control::levels(), edit, a_level())),
        Err(Malformed::Invalid("no level governs the control types"))
    );
    Ok(())
}

#[test]
fn a_node_says_what_it_reads_for_itself_alone() -> Outcome {
    let edit = stating(&[("rules-test", 2)])?;
    let of = |who| {
        Control::of(&control(
            Control::reads(&node(who)),
            edit.clone(),
            Authority::Relaxed,
        ))
    };
    assert_eq!(of(1)?, Some(Control::Reads(majors(&[("rules-test", 2)])?)));
    assert_eq!(
        of(2),
        Err(Malformed::Invalid("a node says only what it reads itself"))
    );
    Ok(())
}

/// Every pair of the three types an edge names.
#[test]
fn an_edge_names_each_package_at_one_major() {
    let at = |[own, from, to]: [(&str, u32); 3]| {
        let ty = |(package, major)| TypeName::new(package, "Type", major);
        let end = |of| EntityRef {
            ty: ty(of),
            id: "end".into(),
        };
        control(
            (
                ty(own),
                Subject::Edge {
                    from: end(from),
                    to: end(to),
                },
            ),
            Edit::Remove(Seen::default()),
            Authority::Relaxed,
        )
        .is_at_one_level()
    };
    assert!(at([("a", 1), ("a", 1), ("a", 1)]));
    assert!(at([("a", 1), ("b", 2), ("c", 3)]));
    assert!(!at([("a", 1), ("a", 2), ("b", 1)]));
    assert!(!at([("a", 1), ("b", 1), ("a", 2)]));
    assert!(!at([("b", 1), ("a", 1), ("a", 2)]));
}

/// Vectors: the content hash of one level decision with no votes under a salt
/// of zeros, and the id and the group of one migration.
#[test]
fn a_level_and_a_migration_reproduce_their_vectors() -> Outcome {
    let level = control(
        Control::levels(),
        stating(&[("package-one", 2), ("package-two", 0x0102_0304)])?,
        a_level(),
    );
    assert_eq!(
        Sealed::seal(&Content::Change(Box::new(level)), Salt([0; 32]))
            .hash()
            .0
            .to_string(),
        "blake3:60600695e1f78fa3d860303be616f2de35d9040ecc94c20d8f9c7d1ed94016e5"
    );
    let root = Root::Thing(ThingId(digest("thing")));
    let id = MigrationId::of(&root, "package-one", 2);
    assert_eq!(
        id.to_string(),
        "migration-blake3:d2e85ba8770a0d037e4eb25be96caee5cdca37998c339241f0b368324c4a900d"
    );
    assert_eq!(MigrationId::parse(&id.to_string())?, id);
    let source = |name: &str| EntryId(digest(name));
    let made_from = |field: &str, sources: &[&str]| {
        FieldEdits::new(vec![FieldEdit {
            field: field.into(),
            value: Some(Payload::new(b"any".as_slice())),
            seen: Seen::new(sources.iter().map(|name| source(name)).collect()),
        }])
        .ok_or("one field")
    };
    let one = id.group(&made_from("title", &["first"])?);
    assert_eq!(
        crate::bytes::hex(&one.0),
        "d88c20cb034a853b167ca8a0695115a8"
    );
    let later = MigrationId::of(&root, "package-one", 3);
    for other in [
        later.group(&made_from("title", &["first"])?),
        id.group(&made_from("title", &["second"])?),
        id.group(&made_from("title", &["first", "second"])?),
        id.group(&made_from("body", &["first"])?),
    ] {
        assert_ne!(other, one);
    }
    for other in [
        MigrationId::of(&root, "package-one", 3),
        MigrationId::of(&root, "package-two", 2),
        MigrationId::of(&Root::Thing(ThingId(digest("other"))), "package-one", 2),
    ] {
        assert_ne!(other, id);
    }
    Ok(())
}

mod reads;
