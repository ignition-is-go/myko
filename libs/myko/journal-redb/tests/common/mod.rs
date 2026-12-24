//! Helpers the tests share: a scratch folder and a chain of signed entries.

#![allow(dead_code)]

use std::path::PathBuf;

use myko_entry::{
    ActsBy, Authority, Change, Content, Delivery, Edit, Entry, FoundPrincipal, Group, Keypair,
    Link, ListVersion, Member, Millis, NodeId, NodeList, Opens, Place, Placed, PrincipalId,
    PublicKey, Roles, Root, RootKind, RuleSet, Salt, Seen, Signer as _, Signs, Starts, Subject,
    TypeName, Unsigned, Unverified, WallTime,
};
use myko_journal::{Record, Shelf};

/// A folder for test journals. `MYKO_JOURNAL_SCRATCH` moves it off the
/// target folder, for a run that must keep its data on another disk.
pub fn scratch() -> tempfile::TempDir {
    let base = std::env::var_os("MYKO_JOURNAL_SCRATCH")
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
    std::fs::create_dir_all(&base).ok();
    tempfile::Builder::new()
        .prefix("journal-redb-")
        .tempdir_in(base)
        .unwrap_or_else(|error| panic!("no scratch folder: {error}"))
}

/// One key's chain under the principal it founds.
pub struct Chain {
    key: Keypair,
    node: NodeId,
    owner: PrincipalId,
    pub founding: Entry,
}

impl Chain {
    pub fn new(seed: u8) -> Self {
        let key = Keypair::from_seed(&[seed; 32]);
        let node = NodeId::of_first_key(&key.public());
        let nodes = NodeList::new(vec![Member {
            node,
            key: key.public(),
            roles: Roles {
                signs: Signs::Votes,
                hosts_proof_page: false,
            },
        }])
        .unwrap_or_else(|error| panic!("{error}"));
        let founding = Unsigned::new(
            RuleSet::CURRENT,
            Starts(1),
            Place::First {
                key: key.public(),
                opens: Opens::Founding(RootKind::Principal),
            },
            &Content::FoundPrincipal(FoundPrincipal {
                nodes,
                recovery: Vec::new(),
                undo_window: Millis(0),
            }),
            Salt([0; 32]),
        )
        .sign(&key);
        let Some(Root::Principal(owner)) = founding.header().founds() else {
            panic!("a principal founding did not found a principal");
        };
        Self {
            key,
            node,
            owner,
            founding,
        }
    }

    pub fn record(&self, entry: &Entry, on: Shelf) -> Record {
        keyed(Delivery::Full(entry.clone()), &self.key.public(), on)
    }

    pub fn withheld(&self, entry: &Entry, on: Shelf) -> Record {
        keyed(
            Delivery::Withheld(entry.header().clone()),
            &self.key.public(),
            on,
        )
    }

    /// The entry after `previous`, told apart from its siblings by `salt`.
    pub fn after(&self, previous: &Entry, salt: u64) -> Entry {
        let head = previous
            .header()
            .head()
            .unwrap_or_else(|| panic!("a transient entry has no head"));
        let link = Link::after(&head).unwrap_or_else(|| panic!("the chain is full"));
        let mut bytes = [0; 32];
        bytes[..8].copy_from_slice(&salt.to_be_bytes());
        Unsigned::new(
            RuleSet::CURRENT,
            Starts(1),
            Place::Next(link),
            &Content::Change(Box::new(Change {
                writer: self.node,
                made_for: self.owner,
                by: ActsBy::Designation(ListVersion::FIRST),
                group: Group([0; 16]),
                origin: None,
                ty: TypeName::new("journal-redb-test", "Note", 1),
                subject: Subject::Entity("note".into()),
                edit: Edit::Remove(Seen::default()),
                authority: Authority::Relaxed,
                fresh_proof: None,
                time: WallTime(0),
            })),
            Salt(bytes),
        )
        .sign(&self.key)
    }
}

pub fn keyed(delivery: Delivery, key: &PublicKey, shelf: Shelf) -> Record {
    match Unverified::from(delivery)
        .verify(key)
        .unwrap_or_else(|error| panic!("{error}"))
        .placed()
    {
        Placed::Durable(durable) => Record::new(durable, shelf),
        Placed::Transient(_) => panic!("a chained entry was placed as transient"),
    }
}
