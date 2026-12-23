//! The data folder: its lock, the node's secret key, and the check of that
//! key against the journal.
//!
//! The journal says who the node is. The first header of a node's own chain
//! names the node's first key in signed bytes, and the node id is the hash of
//! that key. The folder holds the secret half of the key and nothing else
//! that states identity, so the two can never disagree in silence.

use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions, TryLockError},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

use myko_entry::{Keypair, NodeId, PublicKey, Sequence, Signer as _};
use myko_journal::{Journal, JournalError};
use myko_node::Identity;

const LOCK_FILE: &str = "lock";
const KEY_FILE: &str = "node.key";
const JOURNAL_FILE: &str = "journal.log";

/// Why a node could not start on its data folder.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("cannot use {}: {error}", path.display())]
    Folder {
        path: PathBuf,
        error: std::io::Error,
    },
    #[error(
        "another process holds the data folder {}. One folder is one node. Stop the other \
         process, or give this one its own folder.",
        .0.display()
    )]
    InUse(PathBuf),
    #[error(
        "the journal in {} has entries, and the key file {} is missing. The node's id comes \
         from the journal, and its entries were signed with the key {journal_key}. Put that \
         key file back. No new key was made.",
        folder.display(),
        key_file.display()
    )]
    KeyMissing {
        folder: PathBuf,
        key_file: PathBuf,
        journal_key: PublicKey,
    },
    #[error(
        "the key file {} holds the key {file_key}, and the journal in {} was written with the \
         key {journal_key}. The node's id comes from the journal. Put back the key file that \
         belongs to this journal. Nothing was written.",
        key_file.display(),
        folder.display()
    )]
    KeyMismatch {
        folder: PathBuf,
        key_file: PathBuf,
        file_key: PublicKey,
        journal_key: PublicKey,
    },
    #[error("the key file {} is not a node key: {reason}", path.display())]
    KeyUnreadable { path: PathBuf, reason: &'static str },
    #[error(
        "the key file {} can be read by others (mode {mode:o}). Make it readable by its owner \
         only, for example with chmod 600.",
        path.display()
    )]
    KeyExposed { path: PathBuf, mode: u32 },
    #[error(
        "the journal in {} holds chains signed with {count} keys. This build takes the one key \
         a journal names as the node's own, and cannot tell which of several is. That needs \
         the journal to say which entry it committed first.",
        folder.display()
    )]
    ManyKeys { folder: PathBuf, count: usize },
    #[error("the journal names the node {journal}, and the node opened as {opened}")]
    IdentityMoved { journal: NodeId, opened: NodeId },
    #[error("{0}")]
    Journal(#[from] JournalError),
    #[error("the node could not write its first entry: {0}")]
    Founding(String),
    #[error("the node's chain cannot be read into rows: {0}")]
    Chain(String),
    #[error(
        "the journal holds rows of {journal}, and this build defines that type as \
         {package}/{name}@{major}. Moving rows between major versions of a type is not built."
    )]
    TypeMoved {
        journal: myko_entry::TypeName,
        package: &'static str,
        name: String,
        major: u32,
    },
    #[error("{0}")]
    TimeLimit(String),
    #[error("the operating system gave no random bytes: {0}")]
    NoEntropy(String),
    #[error("the store's thread could not start: {0}")]
    Thread(String),
}

/// One node's data folder, held by this process until it is dropped.
pub struct DataFolder {
    path: PathBuf,
    _lock: File,
}

impl DataFolder {
    /// Takes the folder at `path`, and makes it if it is not there.
    ///
    /// # Errors
    ///
    /// Returns an error if the folder cannot be made, or if another process
    /// holds it.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StartError> {
        let path = path.into();
        let folder = |error| StartError::Folder {
            path: path.clone(),
            error,
        };
        std::fs::create_dir_all(&path).map_err(folder)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.join(LOCK_FILE))
            .map_err(folder)?;
        match lock.try_lock() {
            Ok(()) => Ok(Self { path, _lock: lock }),
            Err(TryLockError::WouldBlock) => Err(StartError::InUse(path)),
            Err(TryLockError::Error(error)) => Err(folder(error)),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where the log file journal of this folder lives.
    #[must_use]
    pub fn journal_file(&self) -> PathBuf {
        self.path.join(JOURNAL_FILE)
    }

    #[must_use]
    pub fn key_file(&self) -> PathBuf {
        self.path.join(KEY_FILE)
    }

    /// Who `journal` says the node is, with the secret key from this folder.
    ///
    /// A journal with no entry names no node yet. Then the key in the folder
    /// is used, or made if there is none, and the node's first entry will
    /// name it.
    ///
    /// # Errors
    ///
    /// Refuses a journal with entries beside a missing key file, and a key
    /// file that holds another key than the journal names. Neither makes a
    /// new key.
    pub fn identity<J: Journal>(&self, journal: &J) -> Result<Identity<Keypair>, StartError> {
        let named = named_keys(journal)?;
        let journal_key = match named.len() {
            0 | 1 => named.into_iter().next(),
            count => {
                return Err(StartError::ManyKeys {
                    folder: self.path.clone(),
                    count,
                });
            }
        };
        match (journal_key, self.read_key()?) {
            (None, None) => Ok(Identity::first(self.make_key()?)),
            (None, Some(key)) => {
                tracing::warn!(
                    folder = %self.path.display(),
                    "the data folder has a node key and an empty journal; the node starts its \
                     chain with that key"
                );
                Ok(Identity::first(key))
            }
            (Some(journal_key), None) => Err(StartError::KeyMissing {
                folder: self.path.clone(),
                key_file: self.key_file(),
                journal_key,
            }),
            (Some(journal_key), Some(key)) if key.public() == journal_key => Ok(Identity {
                node: NodeId::of_first_key(&journal_key),
                key,
            }),
            (Some(journal_key), Some(key)) => Err(StartError::KeyMismatch {
                folder: self.path.clone(),
                key_file: self.key_file(),
                file_key: key.public(),
                journal_key,
            }),
        }
    }

    fn read_key(&self) -> Result<Option<Keypair>, StartError> {
        let path = self.key_file();
        let folder = |error| StartError::Folder {
            path: path.clone(),
            error,
        };
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(folder(error)),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = file.metadata().map_err(folder)?.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(StartError::KeyExposed { path, mode });
            }
        }
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(folder)?;
        let seed = unhex(text.trim_end()).ok_or(StartError::KeyUnreadable {
            path,
            reason: "it does not hold 64 lowercase hexadecimal digits",
        })?;
        Ok(Some(Keypair::from_seed(&seed)))
    }

    fn make_key(&self) -> Result<Keypair, StartError> {
        let path = self.key_file();
        let folder = |error| StartError::Folder {
            path: path.clone(),
            error,
        };
        let mut seed = [0_u8; 32];
        getrandom::fill(&mut seed).map_err(|error| StartError::NoEntropy(error.to_string()))?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&path).map_err(folder)?;
        file.write_all(format!("{}\n", hex(&seed)).as_bytes())
            .and_then(|()| file.sync_all())
            .and_then(|()| File::open(&self.path)?.sync_all())
            .map_err(folder)?;
        Ok(Keypair::from_seed(&seed))
    }
}

/// Every key that the first header of a chain in `journal` names.
fn named_keys<J: Journal>(journal: &J) -> Result<BTreeSet<PublicKey>, JournalError> {
    let mut keys = BTreeSet::new();
    for chain in journal.chains()? {
        for record in journal.at(&chain, Sequence::FIRST)? {
            keys.extend(record.header().opening().map(|(key, _)| key));
        }
    }
    Ok(keys)
}

/// The node `journal` names: the hash of the one key its chains open with.
/// `None` while the journal has no entry.
///
/// # Errors
///
/// Returns an error if the journal cannot be read.
pub fn journal_node<J: Journal>(journal: &J) -> Result<Option<NodeId>, JournalError> {
    let keys = named_keys(journal)?;
    let mut keys = keys.iter();
    Ok(match (keys.next(), keys.next()) {
        (Some(key), None) => Some(NodeId::of_first_key(key)),
        _ => None,
    })
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        // Writing to a string does not fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte.wrapping_sub(b'0')),
        b'a'..=b'f' => Some(byte.wrapping_sub(b'a').wrapping_add(10)),
        _ => None,
    };
    let mut seed = [0_u8; 32];
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if pairs.len() != seed.len() || !rest.is_empty() {
        return None;
    }
    for (byte, [high, low]) in seed.iter_mut().zip(pairs) {
        *byte = digit(*high)?.wrapping_shl(4) | digit(*low)?;
    }
    Some(seed)
}
