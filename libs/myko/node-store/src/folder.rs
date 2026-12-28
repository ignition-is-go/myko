//! The data folder: its lock, the node's secret key, and the check of that
//! key against the journal.
//!
//! The key file holds the node's secret key and, once the node's first entry
//! is on the disk, the id of the chain that entry opens: the node's "born"
//! mark. The first header of that chain names the key in signed bytes, and
//! the node id is the hash of that key. So the folder can say which chain in
//! the journal is the node's own without reading any other, and a journal
//! that lost the node's chain is told apart from a node that never wrote.
//!
//! | key file | journal | outcome |
//! | --- | --- | --- |
//! | none | empty | first start: a new key |
//! | none | has entries | refused |
//! | unmarked | empty | first start continues with that key |
//! | unmarked | a chain opened by this key | the mark is written |
//! | unmarked | no chain opened by this key | refused |
//! | marked | holds the marked chain, opened by this key | open |
//! | marked | empty or missing | refused: the journal is gone |
//! | marked | lacks the chain, or another key opened it | refused |
//!
//! No path makes a second key or a second id for a folder that has one.
//!
//! The key file is always replaced whole, at the first start as well. A
//! process killed while it writes one leaves no key file, or a whole one.

use std::{
    fs::{File, OpenOptions, TryLockError},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

use myko_entry::{ChainId, Keypair, PrincipalId, PublicKey, Root, Sequence, Signer as _};
use myko_journal::{Journal, JournalError};

const LOCK_FILE: &str = "lock";
const KEY_FILE: &str = "node.key";
const JOURNAL_FILE: &str = "journal.redb";
const KEY_TEMP_FILE: &str = "node.key.new";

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
        "the journal in {} has entries, and the key file {} is missing. The node's entries \
         were signed with the key that file held. Put it back. No new key was made.",
        folder.display(),
        key_file.display()
    )]
    KeyMissing { folder: PathBuf, key_file: PathBuf },
    #[error(
        "the key file {} says the node wrote its first entry in chain {chain}, and the \
         journal in {} is empty or missing. The journal is gone. The node will not restart \
         under the same id with nothing behind it. Restore the journal, or remove the whole \
         folder to start a new node with a new id.",
        key_file.display(),
        folder.display()
    )]
    JournalGone {
        folder: PathBuf,
        key_file: PathBuf,
        chain: ChainId,
    },
    #[error(
        "the key file {} says the node's chain is {chain}, and the journal in {} {problem}. \
         The key file and the journal do not belong together. Nothing was written.",
        key_file.display(),
        folder.display()
    )]
    KeyMismatch {
        folder: PathBuf,
        key_file: PathBuf,
        chain: ChainId,
        problem: String,
    },
    #[error(
        "the key file {} holds the key {file_key}, which opens no chain in the journal in {}, \
         and the journal has entries. The key file and the journal do not belong together. \
         Nothing was written.",
        key_file.display(),
        folder.display()
    )]
    KeyUnclaimed {
        folder: PathBuf,
        key_file: PathBuf,
        file_key: PublicKey,
    },
    #[error("the key file {} is not a node key: {reason}", path.display())]
    KeyUnreadable { path: PathBuf, reason: &'static str },
    #[error(
        "the key file {} can be read by others (mode {mode:o}). Make it readable by its owner \
         only, for example with chmod 600.",
        path.display()
    )]
    KeyExposed { path: PathBuf, mode: u32 },
    #[error("{0}")]
    Journal(#[from] JournalError),
    #[error("the journal {} did not open: {error}", path.display())]
    JournalOpen {
        path: PathBuf,
        error: myko_journal_redb::OpenError,
    },
    #[error(
        "the entity type {name} is defined by more than one package ({}). A store names each \
         type by the package that defines it, so it cannot tell these apart. Rename one.",
        packages.join(", ")
    )]
    TypeDefinedTwice { name: String, packages: Vec<String> },
    #[error(
        "entry {number} of the node's chain is a {kind}, which this build does not read. Another \
         build wrote the store. Nothing was written to it. Open it with that build, or give this one \
         a new folder."
    )]
    OtherBuild { number: u64, kind: String },
    #[error(
        "a newer build wrote this store. It says that it is {build}, its notes are of format \
         {format}, and this build reads formats up to {reads}. Nothing was written to the store, and \
         nothing is lost. Start the newer build. To go back to this one, use the copy of the folder \
         from before the newer build first opened it, or a new folder."
    )]
    LaterBuild {
        build: String,
        format: u32,
        reads: u32,
    },
    #[error("the node could not write its first entry: {0}")]
    Founding(String),
    #[error("the node's chain cannot be read into rows: {0}")]
    Chain(String),
    #[error(
        "the package {package} is linked at majors {majors:?}. A store keeps all rows of a \
         package at one major. Link one of them."
    )]
    PackageLinkedTwice {
        package: &'static str,
        majors: Vec<u32>,
    },
    #[error("the store could not settle the levels of its packages: {0}")]
    Level(String),
    #[error("the store could not read its history: {0}")]
    History(String),
    #[error("{0}")]
    TimeLimit(String),
    #[error("{0}")]
    Option(String),
    #[error("the operating system gave no random bytes: {0}")]
    NoEntropy(String),
    #[error("the store's thread could not start: {0}")]
    Thread(String),
}

/// One node's data folder, held by this process until it is dropped.
pub struct DataFolder {
    path: PathBuf,
    lock: File,
}

impl Drop for DataFolder {
    /// Closing the lock file is not enough. A program that this process starts
    /// at that moment has a copy of every open file until it runs, and the lock
    /// would stay with the copy.
    fn drop(&mut self) {
        drop(self.lock.unlock());
    }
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
            Ok(()) => Ok(Self { path, lock }),
            Err(TryLockError::WouldBlock) => Err(StartError::InUse(path)),
            Err(TryLockError::Error(error)) => Err(folder(error)),
        }
    }

    /// Refuses a folder whose key file names a chain and whose journal file
    /// is not there. Opening the journal would make an empty one in its place.
    ///
    /// # Errors
    ///
    /// Returns [`StartError::JournalGone`] then, or an error if the folder
    /// cannot be read.
    pub(crate) fn journal_not_gone(&self) -> Result<(), StartError> {
        let journal = self.journal_file();
        let there = journal.try_exists().map_err(|error| StartError::Folder {
            path: journal,
            error,
        })?;
        match self.read_key()?.and_then(|file| file.born) {
            Some(chain) if !there => Err(StartError::JournalGone {
                folder: self.path.clone(),
                key_file: self.key_file(),
                chain,
            }),
            _ => Ok(()),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where the journal of this folder lives.
    #[must_use]
    pub fn journal_file(&self) -> PathBuf {
        self.path.join(JOURNAL_FILE)
    }

    #[must_use]
    pub fn key_file(&self) -> PathBuf {
        self.path.join(KEY_FILE)
    }

    /// The key of the node of this folder. It is made when the folder holds
    /// neither a key nor a journal, so that it can be handed out before the
    /// first start.
    ///
    /// # Errors
    ///
    /// Refuses a folder with a journal and no key, and a key file that does
    /// not read.
    pub fn key(&self) -> Result<PublicKey, StartError> {
        if let Some(file) = self.read_key()? {
            return Ok(file.key.public());
        }
        if self.journal_file().exists() {
            return Err(StartError::KeyMissing {
                folder: self.path.clone(),
                key_file: self.key_file(),
            });
        }
        Ok(self.make_key()?.public())
    }

    /// The node's key and where its chain stands, from the key file and
    /// `journal`, by the table at the top of this module.
    ///
    /// # Errors
    ///
    /// Every refusal in that table. None makes a key.
    pub(crate) fn identity<J: Journal>(&self, journal: &J) -> Result<(Keypair, Born), StartError> {
        let Some(file) = self.read_key()? else {
            if journal_is_empty(journal)? {
                return Ok((self.make_key()?, Born::Unborn));
            }
            return Err(StartError::KeyMissing {
                folder: self.path.clone(),
                key_file: self.key_file(),
            });
        };
        let born = match file.born {
            Some(chain) => self.marked_chain(journal, &file.key, chain)?,
            None if journal_is_empty(journal)? => Born::Unborn,
            None => self.unmarked_chain(journal, &file.key)?,
        };
        Ok((file.key, born))
    }

    /// Checks the marked chain: present, and opened by `key`. Reads that one
    /// chain only.
    fn marked_chain<J: Journal>(
        &self,
        journal: &J,
        key: &Keypair,
        chain: ChainId,
    ) -> Result<Born, StartError> {
        let mismatch = |problem: String| StartError::KeyMismatch {
            folder: self.path.clone(),
            key_file: self.key_file(),
            chain,
            problem,
        };
        let records = journal.at(&chain, Sequence::FIRST)?;
        let [record] = records.as_slice() else {
            if records.is_empty() {
                if journal_is_empty(journal)? {
                    return Err(StartError::JournalGone {
                        folder: self.path.clone(),
                        key_file: self.key_file(),
                        chain,
                    });
                }
                return Err(mismatch("does not hold that chain".to_owned()));
            }
            return Err(mismatch(
                "holds a fork at that chain's first entry".to_owned(),
            ));
        };
        let founded = founded_by(record.header(), &key.public())
            .filter(|(_, opened)| *opened == chain)
            .ok_or_else(|| {
                mismatch(format!(
                    "opened that chain with another key than {}",
                    key.public()
                ))
            })?;
        Ok(Born::Founded {
            chain,
            owner: founded.0,
            marked: true,
        })
    }

    /// Finds the chain `key` founded, for a node that wrote its first entry
    /// and stopped before it marked the key file. Only this crash path reads
    /// every chain's first entry, because before the mark nothing else says
    /// which chain is the node's.
    fn unmarked_chain<J: Journal>(&self, journal: &J, key: &Keypair) -> Result<Born, StartError> {
        let public = key.public();
        let mut found = Vec::new();
        for chain in journal.chains()? {
            for record in journal.at(&chain, Sequence::FIRST)? {
                if let Some((owner, opened)) = founded_by(record.header(), &public)
                    && opened == chain
                {
                    found.push((owner, chain));
                }
            }
        }
        match found.as_slice() {
            [(owner, chain)] => Ok(Born::Founded {
                chain: *chain,
                owner: *owner,
                marked: false,
            }),
            _ => Err(StartError::KeyUnclaimed {
                folder: self.path.clone(),
                key_file: self.key_file(),
                file_key: public,
            }),
        }
    }

    /// Writes the born mark: the key file again, with `chain`, by a new file
    /// that replaces the old one only once it is on the disk.
    ///
    /// # Errors
    ///
    /// Refuses when the key file no longer holds `key`.
    pub(crate) fn mark(&self, key: &PublicKey, chain: ChainId) -> Result<(), StartError> {
        let file = self
            .read_key()?
            .filter(|file| file.key.public() == *key)
            .ok_or_else(|| StartError::KeyUnreadable {
                path: self.key_file(),
                reason: "it no longer holds the key the node opened with",
            })?;
        self.write_key(&key_text(&file.seed, Some(chain)))
    }

    /// Puts a whole key file in place: a new file, flushed, renamed over the
    /// key file's name, and the folder flushed. A process killed at any point
    /// leaves the key file as it was or as it will be, never part of one. A
    /// new file it left behind is removed by the next write.
    fn write_key(&self, text: &str) -> Result<(), StartError> {
        let temp = self.path.join(KEY_TEMP_FILE);
        let folder = |error| StartError::Folder {
            path: temp.clone(),
            error,
        };
        match std::fs::remove_file(&temp) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(folder(error));
            }
            _ => {}
        }
        write_new_private(&temp, text).map_err(folder)?;
        std::fs::rename(&temp, self.key_file()).map_err(folder)?;
        reached("renamed");
        File::open(&self.path)
            .and_then(|folder| folder.sync_all())
            .map_err(folder)?;
        reached("folder flushed");
        Ok(())
    }

    fn read_key(&self) -> Result<Option<KeyFile>, StartError> {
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
        let mut lines = text.lines();
        let seed = lines
            .next()
            .and_then(unhex)
            .ok_or_else(|| StartError::KeyUnreadable {
                path: path.clone(),
                reason: "its first line is not 64 lowercase hexadecimal digits",
            })?;
        let born = match (lines.next(), lines.next()) {
            (None, None) => None,
            (Some(chain), None) => {
                Some(
                    ChainId::parse(chain).map_err(|_| StartError::KeyUnreadable {
                        path: path.clone(),
                        reason: "its second line is not a chain id",
                    })?,
                )
            }
            _ => {
                return Err(StartError::KeyUnreadable {
                    path,
                    reason: "it has more than two lines",
                });
            }
        };
        Ok(Some(KeyFile {
            seed,
            key: Keypair::from_seed(&seed),
            born,
        }))
    }

    fn make_key(&self) -> Result<Keypair, StartError> {
        let mut seed = [0_u8; 32];
        getrandom::fill(&mut seed).map_err(|error| StartError::NoEntropy(error.to_string()))?;
        self.write_key(&key_text(&seed, None))?;
        Ok(Keypair::from_seed(&seed))
    }
}

/// Where a node's chain stands at open.
#[derive(Debug, Clone, Copy)]
pub enum Born {
    /// No entry yet. The node founds its owner first.
    Unborn,
    /// The node's first entry founded `owner` in `chain`. `marked` says
    /// whether the key file records it yet.
    Founded {
        chain: ChainId,
        owner: PrincipalId,
        marked: bool,
    },
}

struct KeyFile {
    seed: [u8; 32],
    key: Keypair,
    born: Option<ChainId>,
}

/// The owner a first header founds and the chain it opens, when `key`
/// signed it.
fn founded_by(
    header: &myko_entry::SignedHeader,
    key: &PublicKey,
) -> Option<(PrincipalId, ChainId)> {
    match (header.opening(), header.founds()) {
        (Some((opener, _)), Some(Root::Principal(owner))) if opener == *key => {
            Some((owner, header.chain()))
        }
        _ => None,
    }
}

fn journal_is_empty<J: Journal>(journal: &J) -> Result<bool, JournalError> {
    Ok(journal.chains()?.is_empty() && journal.set_aside()?.is_empty())
}

fn key_text(seed: &[u8; 32], born: Option<ChainId>) -> String {
    let seed = hex(seed);
    born.map_or_else(|| format!("{seed}\n"), |chain| format!("{seed}\n{chain}\n"))
}

/// Makes `path`, readable by its owner only, writes `text` and flushes it.
fn write_new_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    reached("made");
    file.write_all(text.as_bytes())?;
    reached("written");
    file.sync_all()?;
    reached("flushed");
    Ok(())
}

/// Marks a step of a key file's write, where a test kills the process.
#[cfg(not(test))]
const fn reached(_step: &str) {}

#[cfg(test)]
use tests::reached;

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

#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::arithmetic_side_effects)]

    use std::{
        process::{Command, Stdio},
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };

    use crate::NodeStore;

    const FOLDER_ENV: &str = "MYKO_NODE_STORE_KEY_CHILD";
    const KILL_AT_ENV: &str = "MYKO_NODE_STORE_KEY_KILL_AT";
    /// The steps of one write of the key file, in order. A first start
    /// writes it twice: the key, then the mark.
    const STEPS: [&str; 5] = ["made", "written", "flushed", "renamed", "folder flushed"];

    /// Kills this process with SIGKILL at the step the environment names.
    pub fn reached(step: &str) {
        static REACHED: AtomicUsize = AtomicUsize::new(0);
        let Ok(kill_at) = std::env::var(KILL_AT_ENV) else {
            return;
        };
        let at = REACHED.fetch_add(1, Ordering::SeqCst);
        assert_eq!(STEPS.get(at % STEPS.len()), Some(&step));
        if kill_at == at.to_string() {
            Command::new("kill")
                .args(["-KILL", &std::process::id().to_string()])
                .status()
                .unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    #[test]
    #[ignore = "runs as the killed process of the key file test"]
    fn child() {
        if let Some(folder) = std::env::var_os(FOLDER_ENV) {
            NodeStore::open(folder).unwrap().close().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_first_start_killed_at_any_step_of_the_key_file_leaves_none_or_a_whole_one() {
        use std::os::unix::process::ExitStatusExt as _;

        for kill_at in 0..STEPS.len() * 2 {
            let folder = crate::test_folder(&format!("key-kill-{kill_at}")).unwrap();
            let mut child = Command::new("sh")
                .args(["-c", r#"ulimit -c 0; ulimit -f 65536; exec "$0" "$@""#])
                .arg(std::env::current_exe().unwrap())
                .args(["folder::tests::child", "--exact", "--ignored"])
                .env(FOLDER_ENV, &folder)
                .env(KILL_AT_ENV, kill_at.to_string())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(50);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() > deadline {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("step {kill_at}: the child did not end");
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(status.signal(), Some(9), "step {kill_at}");

            let left = std::fs::read_to_string(folder.join("node.key")).ok();
            // The rename is the fourth step of each write.
            let lines = match kill_at {
                0..3 => None,
                3..8 => Some(1),
                _ => Some(2),
            };
            assert_eq!(
                left.as_ref().map(|text| text.lines().count()),
                lines,
                "step {kill_at}: {left:?}"
            );
            if let Some(text) = &left {
                assert!(text.ends_with('\n'), "step {kill_at}: {text:?}");
                assert_eq!(text.lines().next().map(str::len), Some(64));
            }

            let store = NodeStore::open(&folder)
                .unwrap_or_else(|error| panic!("step {kill_at}: the next start: {error}"));
            store.close().unwrap();
            drop(store);
            let after = std::fs::read_to_string(folder.join("node.key")).unwrap();
            assert!(
                after.starts_with(left.as_deref().unwrap_or("")),
                "step {kill_at}: the key changed"
            );
            assert!(!folder.join("node.key.new").exists(), "step {kill_at}");
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }
}
