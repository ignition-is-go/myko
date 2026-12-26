//! One test for each rule of the signed format that a reader or a check
//! enforces. Each test fails when its rule is broken. The proof slice's
//! README lists them with the rule each one holds.
//!
//! Bad bytes are made the way an attacker makes them: a valid value is
//! encoded, and its bytes are edited.

#![allow(clippy::panic_in_result_fn, clippy::panic)]

use std::{collections::BTreeMap, error::Error};

use crate::{
    bytes::{Malformed, Writer},
    content::{
        ActsBy, Authority, Change, Content, Edit, FieldEdit, FieldEdits, Finish,
        FinishedTransactions, FoundPrincipal, Group, Height, Opened, Operation, Origin, Receipt,
        Salt, Sealed, Seen, WallTime,
    },
    hash::Digest,
    header::{ChainHead, Link, Opens, Place, RootKind, RuleSet, Sequence, SignedHeader, Starts},
    id::{ChainId, DecisionId, EntryId, MigrationId, NodeId, PrincipalId, Root, ThingId},
    key::{Keypair, PublicKey, Signature, Signer as _},
    level::{CONTROL, Control, Majors},
    mark::{Mark, StartId},
    rounds::{Motion, RecordId},
    strict::{
        Admission, InvalidList, MajorityRefused, Member, NodeList, RecordVersion, Roles, Signs,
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
        admission: Admission {
            since: WallTime(1),
            id: [seed; 16],
        },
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
        by: ActsBy::Designation(first_list()),
        group: Group([0xab; 16]),
        origin: None,
        ty: TypeName::new("rules-test", "Note", 1),
        subject: Subject::Entity("note".into()),
        edit,
        authority,
        fresh_proof: None,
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

const fn founding(nodes: NodeList) -> Content {
    Content::FoundPrincipal(FoundPrincipal { nodes })
}

/// The name of the list that a founding makes.
fn first_list() -> DecisionId {
    DecisionId::founding(&PrincipalId(digest("owner")))
}

fn header(place: Place) -> Result<Vec<u8>, Box<dyn Error>> {
    Ok(crate::Unsigned::new(
        RuleSet::CURRENT,
        Starts(1),
        place,
        &founding(voters(&[1])?),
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
        undoes: Some("transaction-zero".into()),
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
            "blake3:dbccc98c9ae0cab539d1bec41b57f0b6664d7a9c21ff6dec043fdacd99583855",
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
    let content = founding(voters(&[1, 2])?);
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
fn receipt_heads_are_named_once_in_chain_order() -> Outcome {
    let heads = [ChainId(digest("left")), ChainId(digest("right"))].map(|chain| ChainHead {
        chain,
        number: Sequence::FIRST,
        entry: EntryId(digest("head")),
    });
    let receipt = Content::Receipt(
        Receipt::new(
            PrincipalId(digest("owner")),
            first_list(),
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
fn a_receipt_names_removals_once_in_id_order() -> Outcome {
    let mut removals = ["one removal", "another"].map(|name| EntryId(digest(name)));
    let receipt = Receipt::new(
        PrincipalId(digest("owner")),
        first_list(),
        node(1),
        Vec::new(),
        WallTime(7),
    )
    .ok_or("no heads")?
    .naming([removals.as_slice(), &removals].concat());
    removals.sort_unstable();
    assert_eq!(receipt.removals(), removals);
    let [low, high] = removals.map(|removal| removal.to_string());
    let receipt = Content::Receipt(receipt);
    // The heads, the removals and the time end the content.
    let layout = raw(|writer| {
        writer.u64(0).u64(2).text(&low).text(&high).u64(7);
    });
    let sealed = Sealed::seal(&receipt, Salt([0; 32]));
    assert!(sealed.bytes.ends_with(&layout));
    assert_eq!(
        sealed.hash().0.to_string(),
        "blake3:b8e5ed4ab156d304c7377e8ce8fff893fbbbe8d7c78255aea81505213ee494df"
    );
    let swapped = raw(|writer| {
        writer.text(&high).text(&low);
    });
    let twice = raw(|writer| {
        writer.text(&low).text(&low);
    });
    let in_order = raw(|writer| {
        writer.text(&low).text(&high);
    });
    for wrong in [swapped, twice] {
        let opened = open_edited(&receipt, |bytes| replace(bytes, &in_order, &wrong))?;
        assert_eq!(
            opened,
            Err(Malformed::Invalid("removals are ordered by id"))
        );
    }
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
            first_list(),
            node(1),
            vec![head("a"), head("b")],
            WallTime(0)
        ),
        None
    );
    let receipt = Content::Receipt(
        Receipt::new(owner, first_list(), node(1), vec![head("a")], WallTime(0))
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
            "blake3:f5252fe02c75f91d336560b20eca1626f623a3440c277b198248b8bfffe28d73",
        ),
        (
            Edit::Remove(seen),
            "blake3:26d636e13f81c51043fade8c35ee3786bb1f745f7e155a99f413d266796d24b6",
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
    let second = DecisionId(digest("second list"));
    let named = statement.to_string();
    for (by, layout, vector) in [
        (
            ActsBy::Designation(second),
            raw(|writer| {
                writer.tag(1).text(&second.to_string());
            }),
            "blake3:13eeeb080061add6b4d3b7eb0e33a38bc4a6bfa53d9be3a400750712cc9bbc3d",
        ),
        (
            ActsBy::Statement(statement),
            raw(|writer| {
                writer.tag(2).text(&named);
            }),
            "blake3:bd06ac82c75d39541d915df555688b50c4c90a0f26433f2354dfe14cb102f5d6",
        ),
        (
            ActsBy::Grant {
                grant: statement,
                list: second,
            },
            raw(|writer| {
                writer.tag(3).text(&named).text(&second.to_string());
            }),
            "blake3:b8488df71a26e56466396bd59d12e9d49341dd47c786b73d90f71963bb7e0274",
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
    let content = founding(voters(&[1])?);
    let other = founding(voters(&[2])?);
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
            &founding(nodes.clone()),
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

/// One record has one line of versions, whatever major a change names it at.
/// The forms of a control type are records apart.
#[test]
fn a_record_has_one_name_at_every_major() {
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
    assert_ne!(id("rules-test", 1).to_bytes(), id("other", 1).to_bytes());
}

#[test]
fn every_voter_signs_receipts() {
    assert!(VOTER.signs_receipts());
    assert!(RECEIPTS_ONLY.signs_receipts());
    assert!(!Roles::default().signs_receipts());
    assert!(!RECEIPTS_ONLY.votes());
}

fn a_level() -> Authority {
    Authority::Level {
        decision: Box::new(unproved()),
        ready: Vec::new(),
    }
}

/// A change of a control type by `node(1)`.
fn control((ty, subject): (TypeName, Subject), edit: Edit, authority: Authority) -> Change {
    Change {
        writer: node(1),
        made_for: PrincipalId(digest("owner")),
        by: ActsBy::Designation(first_list()),
        group: Group([0xab; 16]),
        origin: None,
        ty,
        subject,
        edit,
        authority,
        fresh_proof: None,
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
        "blake3:375f11783b9dcc51a596b1e16475c976ac1bd6e72c776e54b80ae857d8802772"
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
mod sequence;

use sequence::unproved;
