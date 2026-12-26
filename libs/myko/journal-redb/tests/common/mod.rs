//! Helpers the tests share: a scratch folder and a chain of signed entries.

#![allow(dead_code)]

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use myko_entry::{
    ActsBy, Admission, Authority, Change, Content, DecisionId, Delivery, Edit, Entry, FieldEdit,
    FieldEdits, FoundPrincipal, Group, Keypair, Link, Member, NodeId, NodeList, Opens, Payload,
    Place, Placed, PrincipalId, PublicKey, Roles, Root, RootKind, RuleSet, Salt, Seen, Signer as _,
    Signs, Starts, Subject, TypeName, Unsigned, Unverified, WallTime,
};
use myko_journal::{Record, Shelf};
use myko_journal_redb::StorageBackend;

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
            admission: Admission {
                since: WallTime(1),
                id: [seed; 16],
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
            &Content::FoundPrincipal(FoundPrincipal { nodes }),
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
        self.edit_after(previous, salt, Edit::Remove(Seen::default()))
    }

    /// As [`Self::after`], with a field of `size` bytes.
    pub fn sized_after(&self, previous: &Entry, salt: u64, size: usize) -> Entry {
        let edits = FieldEdits::new(vec![FieldEdit {
            field: "text".into(),
            value: Some(Payload::new(vec![0x5a; size])),
            seen: Seen::default(),
        }])
        .unwrap_or_else(|| panic!("one field is not named twice"));
        self.edit_after(previous, salt, Edit::Fields(edits))
    }

    fn edit_after(&self, previous: &Entry, salt: u64, edit: Edit) -> Entry {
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
                by: ActsBy::Designation(DecisionId::founding(&self.owner)),
                group: Group([0; 16]),
                origin: None,
                ty: TypeName::new("journal-redb-test", "Note", 1),
                subject: Subject::Entity("note".into()),
                edit,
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

/// Every place `needle` sits in `haystack`.
pub fn find_all(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    haystack
        .windows(needle.len())
        .enumerate()
        .filter(|(_, window)| *window == needle)
        .map(|(at, _)| at)
        .collect()
}

/// Storage in memory that a test can look at after the journal is gone.
#[derive(Debug, Clone)]
pub struct Memory(Arc<Mutex<Vec<u8>>>);

impl Memory {
    pub fn of(bytes: Vec<u8>) -> Self {
        Self(Arc::new(Mutex::new(bytes)))
    }

    pub fn bytes(&self) -> MutexGuard<'_, Vec<u8>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn index(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

impl StorageBackend for Memory {
    fn len(&self) -> Result<u64, std::io::Error> {
        Ok(u64::try_from(self.bytes().len()).unwrap_or(u64::MAX))
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), std::io::Error> {
        let bytes = self.bytes();
        let from = bytes
            .get(index(offset)..index(offset).saturating_add(out.len()))
            .ok_or_else(|| std::io::Error::other("read past the end"))?;
        out.copy_from_slice(from);
        drop(bytes);
        Ok(())
    }

    fn set_len(&self, len: u64) -> Result<(), std::io::Error> {
        self.bytes().resize(index(len), 0);
        Ok(())
    }

    fn sync_data(&self) -> Result<(), std::io::Error> {
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), std::io::Error> {
        self.bytes()
            .get_mut(index(offset)..index(offset).saturating_add(data.len()))
            .ok_or_else(|| std::io::Error::other("write past the end"))?
            .copy_from_slice(data);
        Ok(())
    }
}
