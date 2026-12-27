//! What the store's tests share: rows defined here, a folder for each test,
//! and a disk a test can hold or fail.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::significant_drop_tightening,
    clippy::struct_excessive_bools
)]

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use myko_entry::{
    Access, Authority, CONTROL, ChainId, Content, Delivery, Edit, FieldEdit, FieldEdits,
    FoundPrincipal, Grant, Holder, Keypair, Member, Millis, Motion, NodeId, NodeList, Opened,
    Payload, RecordVersion, Roles, Root, Scope, Seen, Sequence, Signer as _, Signs, Statement,
    Subject, TypeName, WallTime,
};
use myko_journal::{Journal, MemoryJournal};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{
    Build, Clock, Draft, Entropy, Env, Identity, LevelReading, Node, Outcome, Shown, WriteError,
};

pub mod caller;
pub mod faults;
pub mod other;
pub mod user;

pub mod note {
    use myko::prelude::*;

    #[myko_item]
    pub struct StoreNote {
        pub title: String,
        pub body: String,
        pub rank: i64,
    }
}

pub mod edited {
    use myko::prelude::*;

    /// What a user edits, and can undo.
    #[myko_item(undoable)]
    pub struct EditedRow {
        pub value: i64,
    }
}

pub mod tag {
    use myko::prelude::*;

    #[myko_item]
    pub struct StoreTag {
        pub label: String,
    }
}

pub mod put {
    use std::sync::Arc;

    use myko::{
        command::{CommandContext, CommandError, CommandHandler},
        core::capability::ServerScoped as _,
        myko_command,
        prelude::EventPublishing as _,
        server::HistoryEntityKey,
        wire::QueryWindow,
    };

    use super::note::{GetAllStoreNotes, GetStoreNotesByIds, StoreNote, StoreNoteId};

    /// Reads the changes of a row, as a page that shows its history does.
    #[myko_command(usize)]
    pub struct ReadNoteHistory {
        pub id: String,
    }

    impl CommandHandler for ReadNoteHistory {
        fn execute(self, ctx: CommandContext) -> Result<usize, CommandError> {
            let key = HistoryEntityKey {
                item_type: "StoreNote".into(),
                item_id: self.id.as_str().into(),
            };
            let window = QueryWindow {
                offset: 0,
                limit: 10,
            };
            tracing::info!("reading the history of a row");
            let page = ctx
                .__server_ctx()
                .history_replay()
                .ok_or_else(|| "no history".to_owned())
                .and_then(|history| history.entity_history_page(&key, &window));
            tracing::info!("the read of the history ended");
            page.map(|page| page.total_count)
                .map_err(|error| CommandError::new("", "ReadNoteHistory", error))
        }
    }

    /// Writes one row, as an application's command does.
    #[myko_command]
    pub struct PutNote {
        pub id: String,
        pub title: String,
    }

    impl CommandHandler for PutNote {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.emit_set(&StoreNote {
                id: self.id.as_str().into(),
                title: self.title,
                body: "x".repeat(220),
                rank: 1,
            })
        }
    }

    /// Writes two rows, one after the other.
    #[myko_command]
    pub struct PutTwo {
        pub first: String,
        pub second: String,
    }

    impl CommandHandler for PutTwo {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            for id in [self.first, self.second] {
                ctx.emit_set(&StoreNote {
                    id: id.as_str().into(),
                    title: id,
                    body: String::new(),
                    rank: 1,
                })?;
            }
            Ok(())
        }
    }

    /// Says how many rows there are.
    #[myko_command(HowMany)]
    pub struct CountNotes {}

    #[myko::myko_subtype]
    #[derive(Eq)]
    pub struct HowMany {
        pub rows: usize,
    }

    impl CommandHandler for CountNotes {
        fn execute(self, ctx: CommandContext) -> Result<HowMany, CommandError> {
            let rows = ctx.exec_query(GetAllStoreNotes {})?.len();
            Ok(HowMany { rows })
        }
    }

    /// Writes a row, unless it is there.
    #[myko_command]
    pub struct PutNew {
        pub id: String,
    }

    impl CommandHandler for PutNew {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            let key = StoreNoteId::from(Arc::<str>::from(self.id.as_str()));
            if ctx
                .exec_query_first(GetStoreNotesByIds { ids: vec![key] })?
                .is_some()
            {
                return Err(CommandError::new("", "PutNew", "the row exists"));
            }
            PutNote {
                id: self.id,
                title: "new".into(),
            }
            .execute(ctx)
        }
    }

    /// Writes nothing, and fails when the row is not there.
    #[myko_command]
    pub struct Glance {
        pub id: String,
    }

    impl CommandHandler for Glance {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            let key = StoreNoteId::from(Arc::<str>::from(self.id.as_str()));
            ctx.exec_query_first(GetStoreNotesByIds { ids: vec![key] })?
                .map(drop)
                .ok_or_else(|| CommandError::new("", "Glance", "no such row"))
        }
    }
}

/// An empty folder for one test, under `MYKO_NODE_STORE_TEST_DIR` when that
/// is set and under the system's temporary folder when it is not.
pub fn folder(name: &str) -> PathBuf {
    let root =
        std::env::var_os("MYKO_NODE_STORE_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    empty(&root, name)
}

/// As [`folder`], in memory where the system has a folder for that. It is for
/// a test that says itself what the disk does. A real one that is busy would
/// add waits of its own.
pub fn folder_in_memory(name: &str) -> PathBuf {
    let memory = PathBuf::from("/dev/shm");
    if memory.is_dir() {
        empty(&memory, name)
    } else {
        empty(&std::env::temp_dir(), name)
    }
}

fn empty(root: &Path, name: &str) -> PathBuf {
    let folder = root.join(format!("myko-node-store-{name}-{}", std::process::id()));
    if folder.exists() {
        std::fs::remove_dir_all(&folder).unwrap();
    }
    folder
}

/// The id of every row `journal` holds a change of, in chain order.
pub fn changed_ids(journal: &impl Journal) -> Vec<String> {
    let mut ids = Vec::new();
    for chain in journal.chains().unwrap() {
        let top = journal.top(&chain).unwrap().unwrap();
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at.filter(|number| *number <= top) {
            let records = journal.at(&chain, number).unwrap();
            let [record] = records.as_slice() else {
                panic!("{} entries at {}", records.len(), number.get());
            };
            if let Delivery::Full(entry) = record.delivery()
                && let Opened::Content(Content::Change(change)) = entry.open().unwrap()
                && &*change.ty.package != CONTROL
                && let Subject::Entity(id) = &change.subject
            {
                ids.push(id.to_string());
            }
            at = number.next();
        }
    }
    ids
}

/// As [`changed_ids`], from the journal file of a closed store.
pub fn ids_on_disk(folder: &Path) -> Vec<String> {
    changed_ids(&RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap())
}

/// Every field of every row that holds a collision, as a node that opens
/// `journal` shows it: `row.field`.
pub fn collisions(journal: impl Journal) -> Vec<String> {
    let reader = Identity::first(Keypair::from_seed(&[9; 32]));
    let node = Node::open(reader, journal, Build::opaque(), fixed_env()).unwrap();
    let mut found = Vec::new();
    for chain in node.journal().chains().unwrap() {
        let first = node.journal().at(&chain, Sequence::FIRST).unwrap();
        let (_, root) = first.first().unwrap().header().opening().unwrap();
        for (ty, subject) in node.subjects(root).unwrap() {
            let Subject::Entity(id) = subject else {
                panic!("a row is an entity");
            };
            for (field, shown) in node.fields(root, ty, subject).unwrap() {
                if matches!(shown, Shown::Collision(_)) {
                    found.push(format!("{id}.{field}"));
                }
            }
        }
    }
    found
}

/// As [`collisions`], from the journal file of a closed store.
pub fn collisions_on_disk(folder: &Path) -> Vec<String> {
    collisions(RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap())
}

/// A row's id, and the title it was given. `None` for a removal.
pub type Change = (String, Option<String>);

/// Every change in the store's chain, in order.
pub fn changes_on_disk(folder: &Path) -> Vec<Change> {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let [chain] = journal.chains().unwrap()[..] else {
        panic!("the journal holds more than the node's one chain");
    };
    let top = journal.top(&chain).unwrap().unwrap();
    let mut steps = Vec::new();
    let mut at = Some(Sequence::FIRST);
    while let Some(number) = at.filter(|number| *number <= top) {
        let records = journal.at(&chain, number).unwrap();
        let [record] = records.as_slice() else {
            panic!("{} entries at {}", records.len(), number.get());
        };
        if let Delivery::Full(entry) = record.delivery()
            && let Opened::Content(Content::Change(change)) = entry.open().unwrap()
            && &*change.ty.package != CONTROL
            && let Subject::Entity(id) = &change.subject
        {
            let title = match &change.edit {
                Edit::Remove(_) => None,
                Edit::Fields(fields) => fields
                    .edits()
                    .iter()
                    .find(|edit| &*edit.field == "title")
                    .and_then(|edit| edit.value.as_ref())
                    .map(|value| serde_json::from_slice(value.as_bytes()).unwrap()),
            };
            steps.push((id.to_string(), title));
        }
        at = number.next();
    }
    steps
}

/// The id of every entry in the journal file of a closed store.
pub fn entries_on_disk(folder: &Path) -> Vec<String> {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let mut entries = Vec::new();
    for chain in journal.chains().unwrap() {
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at {
            let records = journal.at(&chain, number).unwrap();
            if records.is_empty() {
                break;
            }
            entries.extend(
                records
                    .iter()
                    .map(|record| record.header().id().to_string()),
            );
            at = number.next();
        }
    }
    entries
}

#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// Takes what every thread of this process logs at WARN and above from
    /// now on, once in a process, and returns a way to read its lines.
    pub fn every_thread(self) -> impl Fn() -> Vec<String> {
        let lines = self.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
            .with_writer(move || self.clone())
            .init();
        move || {
            let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
            text.lines().map(str::to_owned).collect()
        }
    }
}

/// What `work` returns, and the lines it logged at WARN and above on this
/// thread.
pub fn logged<T>(work: impl FnOnce() -> T) -> (T, Vec<String>) {
    let log = Log::default();
    let lines = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_writer(move || log.clone())
        .finish();
    let done = tracing::subscriber::with_default(subscriber, work);
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    (done, text.lines().map(str::to_owned).collect())
}

struct Fixed(u64);

impl Clock for Fixed {
    fn now(&self) -> WallTime {
        WallTime(1)
    }
}

impl Entropy for Fixed {
    fn fill(&mut self, bytes: &mut [u8]) {
        self.0 += 1;
        for (byte, drawn) in bytes.iter_mut().zip(self.0.to_le_bytes().iter().cycle()) {
            *byte = *drawn;
        }
    }
}

/// A clock that stands still, and bytes that are not random.
pub fn fixed_env() -> Env {
    Env {
        clock: Box::new(Fixed(0)),
        entropy: Box::new(Fixed(0)),
    }
}

/// Makes `folder` with the key file of the node whose key is of the seed
/// `[5; 32]`, before its first start.
pub fn write_key(folder: &Path) {
    std::fs::create_dir_all(folder).unwrap();
    let file = folder.join("node.key");
    std::fs::write(&file, format!("{}\n", "05".repeat(32))).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// A folder as a build that defines the package at `major` leaves it after
/// its first start.
pub fn founded_at(name: &str, major: u32) -> PathBuf {
    let folder = folder(name);
    write_key(&folder);
    // The build starts with this build's founding, and with its own level.
    let key = Keypair::from_seed(&[5; 32]);
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let build = Build::opaque().reading(env!("CARGO_PKG_NAME"), major);
    let env = fixed_env();
    let mut node = Node::open(Identity::first(key), journal, build, env).unwrap();
    let (owner, _) = node
        .found_principal(FoundPrincipal {
            nodes: NodeList::new(vec![Member {
                node: node.id(),
                key: node.key(),
                roles: Roles {
                    signs: Signs::Votes,
                    hosts_proof_page: false,
                },
            }])
            .unwrap(),
            recovery: Vec::new(),
            undo_window: Millis(0),
        })
        .unwrap();
    raise(
        &mut node,
        Root::Principal(owner),
        env!("CARGO_PKG_NAME"),
        major,
    );
    folder
}

/// Checks that the node in a closed store's folder accepts every entry the
/// journal holds and that none is held, refused or past a fork, by the node's
/// own answer and by the standing function applied to the journal.
pub fn assert_all_stand(folder: &Path) {
    let (mut node, root) = node_of(folder, Build::opaque());
    assert_eq!(node.audit().unwrap(), Vec::new());
    assert_eq!(node.held(&root).unwrap(), Vec::new());
    assert_eq!(node.journal().set_aside().unwrap(), Vec::new());
    assert_eq!(node.journal().forks().unwrap(), Vec::new());
}

/// The key of the node whose data folder is `folder`.
pub fn key_of(folder: &Path) -> Keypair {
    let text = std::fs::read_to_string(folder.join("node.key")).unwrap();
    let digits = text.lines().next().unwrap();
    let mut seed = [0_u8; 32];
    for (index, byte) in seed.iter_mut().enumerate() {
        let pair = digits.get(index * 2..index * 2 + 2).unwrap();
        *byte = u8::from_str_radix(pair, 16).unwrap();
    }
    Keypair::from_seed(&seed)
}

/// The node of a closed store, as another build of the same application opens
/// it, and the root its rows sit under.
pub fn node_of(folder: &Path, build: Build) -> (Node<RedbJournal, Keypair>, Root) {
    let journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let key = key_of(folder);
    let node = Node::open(Identity::first(key), journal, build, fixed_env()).unwrap();
    let chains = node.journal().chains().unwrap();
    let root = chains
        .iter()
        .find_map(|chain| {
            let first = node.journal().at(chain, Sequence::FIRST).unwrap();
            // A thing is a root too, and the rows that are not shared are
            // under the principal.
            let founds = first.first()?.header().founds();
            founds.filter(|root| matches!(root, Root::Principal(_)))
        })
        .unwrap();
    (node, root)
}

/// Decides under `root` that `package` is at `major`.
pub fn raise<J: Journal>(node: &mut Node<J, Keypair>, root: Root, package: &str, major: u32) {
    let raises = std::iter::once((package.into(), major)).collect();
    let (draft, version) = node.draft_levels(root, &raises).unwrap();
    let step = node.decide(root, Motion::from(&draft), version).unwrap();
    assert!(
        matches!(step.outcome, Some(Outcome::Decided { entry: Some(_), .. })),
        "{step:?}"
    );
}

/// Has the node of a closed store, which is the only voter, decide `fields` of
/// one row as `version` of it.
pub fn decide_row(folder: &Path, ty: &TypeName, id: &str, fields: &[(&str, &str)], version: u64) {
    let build = Build::opaque().reading(&ty.package, ty.major);
    let (mut node, root) = node_of(folder, build);
    let edits = fields
        .iter()
        .map(|(field, value)| FieldEdit {
            field: (*field).into(),
            value: Some(Payload::new(value.as_bytes().to_vec())),
            seen: Seen::new(Vec::new()),
        })
        .collect();
    let motion = Motion {
        ty: ty.clone(),
        subject: Subject::Entity(id.into()),
        edit: Edit::Fields(FieldEdits::new(edits).unwrap()),
        ready: Vec::new(),
    };
    let step = node.decide(root, motion, RecordVersion(version)).unwrap();
    assert!(
        matches!(step.outcome, Some(Outcome::Decided { entry: Some(_), .. })),
        "{step:?}"
    );
}

/// Takes the notes of the forms out of the journal, as in a store of a build
/// from before them.
pub fn without_notes(folder: &Path) {
    let mut journal = RedbJournal::open(folder.join("journal.redb"), Options::default()).unwrap();
    let notes = journal.notes().unwrap().into_iter();
    let of_forms = notes.filter(|note| note.name.first() == Some(&myko_node::OWNER_NOTE));
    let edits: Vec<_> = of_forms
        .map(|note| myko_journal::NoteEdit::Remove(note.name))
        .collect();
    assert!(!edits.is_empty());
    journal.commit_noted(Vec::new(), edits).unwrap();
}

/// How many entries of the chain of a closed store carry a decision of a row.
pub fn decisions(folder: &Path) -> usize {
    let (node, _) = node_of(folder, Build::opaque());
    let chain = *node.journal().chains().unwrap().first().unwrap();
    let mut found = 0;
    let mut number = Some(Sequence::FIRST);
    while let Some(at) = number {
        let records = node.journal().at(&chain, at).unwrap();
        let Some(record) = records.first() else {
            return found;
        };
        if let Delivery::Full(entry) = record.delivery()
            && let Ok(Opened::Content(Content::Change(change))) = entry.open()
            && &*change.ty.package != CONTROL
            && change.authority.decision().is_some()
        {
            found += 1;
        }
        number = at.next();
    }
    found
}

/// Writes one row into the chain of a closed store's node, as another build
/// of the same application could have: any type, any fields. A package with no
/// level gets the major of `ty`. It is written without sight of what the row
/// holds, so a field that is there collides.
pub fn write_row(folder: &Path, ty: &TypeName, id: &str, fields: &[(&str, &str)]) {
    write_draft(folder, ty, id, fields, Node::write);
}

/// As [`write_row`], over what the row holds.
pub fn write_over_row(folder: &Path, ty: &TypeName, id: &str, fields: &[(&str, &str)]) {
    write_draft(folder, ty, id, fields, Node::write_seen);
}

fn write_draft<T>(
    folder: &Path,
    ty: &TypeName,
    id: &str,
    fields: &[(&str, &str)],
    write: impl FnOnce(&mut Node<RedbJournal, Keypair>, Root, Draft) -> Result<T, WriteError>,
) {
    let build = Build::opaque().reading(&ty.package, ty.major);
    let (mut node, root) = node_of(folder, build);
    if node.level(&root, &ty.package) == LevelReading::Unrecorded {
        raise(&mut node, root, &ty.package, ty.major);
    }
    let edits = fields
        .iter()
        .map(|(field, value)| FieldEdit {
            field: (*field).into(),
            value: Some(Payload::new(value.as_bytes().to_vec())),
            seen: Seen::new(Vec::new()),
        })
        .collect();
    write(
        &mut node,
        root,
        Draft {
            ty: ty.clone(),
            subject: Subject::Entity(id.into()),
            edit: Edit::Fields(FieldEdits::new(edits).unwrap()),
            authority: Authority::Relaxed,
        },
    )
    .unwrap();
}

/// Another node writes these rows of `ty`, each with its id, and the closed
/// store in `folder` has them. It is another one for each major. They are under
/// a thing of the store's owner, so `ty` is of a root type.
pub fn others_write(folder: &Path, ty: &TypeName, rows: &[(&str, &[(&str, &str)])]) {
    let key = Keypair::from_seed(&[u8::try_from(ty.major).unwrap() + 7; 32]);
    let build = || Build::opaque().reading(&ty.package, ty.major);
    let (mut mine, private) = node_of(folder, build());
    let Root::Principal(owner) = private else {
        panic!("the private root is a principal");
    };
    let root = Root::Thing(mine.found_thing(owner, ty.clone()).unwrap().0);
    if mine.level(&root, &ty.package) == LevelReading::Unrecorded {
        raise(&mut mine, root, &ty.package, ty.major);
    }
    let grant = mine
        .state(
            root,
            Statement::Grant(Grant {
                holder: Holder::Node(NodeId::of_first_key(&key.public())),
                access: Access::Write,
                scope: Scope::Root,
                not_before: None,
                not_after: None,
            }),
        )
        .unwrap();
    let journal = MemoryJournal::new();
    let mut other = Node::open(Identity::first(key), journal, build(), fixed_env()).unwrap();
    // A thing is founded for a principal, so that one's root comes first.
    for from in [private, root] {
        other.want(from, []).unwrap();
        let chain = ChainId::of(&mine.key(), &from);
        let top = mine.journal().top(&chain).unwrap();
        let mut at = Some(Sequence::FIRST);
        while let Some(number) = at.filter(|at| Some(*at) <= top) {
            for record in mine.journal().at(&chain, number).unwrap() {
                other.receive(&record.delivery().encode()).unwrap();
            }
            at = number.next();
        }
    }
    for (id, more) in rows {
        let id_text = format!("\"{id}\"");
        let fields = std::iter::once(("id", &*id_text)).chain(more.iter().copied());
        let edits = fields.map(|(field, value)| FieldEdit {
            field: field.into(),
            value: Some(Payload::new(value.as_bytes().to_vec())),
            seen: Seen::default(),
        });
        let draft = Draft {
            ty: ty.clone(),
            subject: Subject::Entity((*id).into()),
            edit: Edit::Fields(FieldEdits::new(edits.collect()).unwrap()),
            authority: Authority::Relaxed,
        };
        let written = other.write_under(root, grant.header().id(), draft).unwrap();
        mine.receive(&Delivery::Full(written).encode()).unwrap();
    }
    assert_eq!(mine.held(&root).unwrap(), Vec::new());
}

/// A disk that holds its commits, or refuses them.
pub mod held {
    use std::{
        collections::BTreeSet,
        path::PathBuf,
        sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
        time::Duration,
    };

    use myko::{prelude::*, wire::MEvent};
    use myko_entry::{ChainId, EntryId, Sequence, Starts};
    use myko_journal::{Journal, JournalError, MemoryJournal, Note, NoteEdit, Ordered, Record};
    use myko_node::OWNER_NOTE;
    use myko_node_store::{DataFolder, NodeStore, StoreOptions};

    use super::note::StoreNote;

    /// The longest a test waits for something that must happen.
    pub const LIMIT: Duration = Duration::from_secs(120);

    #[derive(Default)]
    pub struct Disk {
        pub hold: bool,
        /// How long each commit takes.
        pub delay: Duration,
        /// Held commits that may pass anyway, one each.
        pub passes: u32,
        /// Times a commit began to wait on the hold.
        holds: u64,
        pub fail: bool,
        /// The next commit takes the thread down that asked for it.
        pub breaks: bool,
        /// The next commit is stored, and says that it failed.
        pub lands_and_fails: bool,
        /// Commits that failed.
        failures: u64,
        /// A call failed, so every later one does until the journal is reopened,
        /// as redb does.
        latched: bool,
        /// Reads that still work before one fails.
        pub reads_left: Option<u32>,
        /// What `reads_left` is each time the journal opens again.
        pub reads_each_open: Option<u32>,
        /// The journal does not open again.
        pub away: bool,
        /// Times the journal opened again.
        opens: u64,
        /// The journal does not end when it is let go of.
        pub hold_end: bool,
        /// Reads in all.
        pub reads: u64,
        /// Records the disk took in.
        committed: usize,
        /// Records of the largest commit.
        largest: usize,
        /// How many records there were after each commit.
        ends: Vec<usize>,
        /// Whether the last commit failed.
        failed: bool,
        /// The commits that came after one that failed, from 1.
        retried: BTreeSet<usize>,
        records: MemoryJournal,
    }

    #[derive(Default)]
    pub struct Control {
        disk: Mutex<Disk>,
        moved: Condvar,
    }

    impl Control {
        /// The disk, also after a test failed while it held the lock.
        fn lock(&self) -> MutexGuard<'_, Disk> {
            self.disk.lock().unwrap_or_else(PoisonError::into_inner)
        }

        pub fn set(&self, change: impl FnOnce(&mut Disk)) {
            change(&mut self.lock());
            self.moved.notify_all();
        }

        /// Waits until the hold has stopped `count` commits in all.
        pub fn until_holds(&self, count: u64) {
            self.until("holds", |disk| disk.holds >= count);
        }

        /// Waits until `count` commits have failed in all.
        pub fn until_failures(&self, count: u64) {
            self.until("failures", |disk| disk.failures >= count);
        }

        /// Waits until the disk has taken in `count` records in all.
        pub fn until_committed(&self, count: usize) {
            self.until("commits", |disk| disk.committed >= count);
        }

        fn until(&self, what: &str, done: impl Fn(&Disk) -> bool) {
            let disk = self.lock();
            let (_disk, waited) = self
                .moved
                .wait_timeout_while(disk, LIMIT, |disk| !done(disk))
                .unwrap();
            assert!(!waited.timed_out(), "the {what} did not come");
        }

        /// Puts an empty journal in the disk's place, and returns the old one.
        pub fn swap_journal(&self) -> MemoryJournal {
            std::mem::take(&mut self.lock().records)
        }

        pub fn put_journal(&self, records: MemoryJournal) {
            self.lock().records = records;
        }

        /// The id of every row the disk holds a change of, in chain order.
        pub fn ids(&self) -> Vec<String> {
            super::changed_ids(&self.lock().records)
        }

        pub fn committed(&self) -> usize {
            self.lock().committed
        }

        /// How many records there were after each commit.
        pub fn ends(&self) -> Vec<usize> {
            self.lock().ends.clone()
        }

        /// Records of the largest commit.
        pub fn largest(&self) -> usize {
            self.lock().largest
        }

        /// [`Self::largest`] counts from here on.
        pub fn forget_largest(&self) {
            self.lock().largest = 0;
        }

        /// Commits that failed.
        pub fn failures(&self) -> u64 {
            self.lock().failures
        }

        /// Times the journal opened again.
        pub fn opens(&self) -> u64 {
            self.lock().opens
        }

        /// The commits that came after one that failed, from 1.
        pub fn retried(&self) -> BTreeSet<usize> {
            self.lock().retried.clone()
        }

        pub fn reads(&self) -> u64 {
            self.lock().reads
        }

        /// A copy of what the disk holds.
        pub fn records(&self) -> MemoryJournal {
            self.lock().records.clone()
        }
    }

    /// Lets every held commit through when dropped, so a failed assertion
    /// does not leave the store's close waiting on the hold.
    pub struct Release(pub Arc<Control>);

    impl Drop for Release {
        fn drop(&mut self) {
            self.0.set(|disk| {
                disk.hold = false;
                disk.fail = false;
                disk.reads_each_open = None;
                disk.away = false;
                disk.hold_end = false;
            });
        }
    }

    /// A journal in memory whose commits a test can hold or make fail. After a
    /// failure every call fails until it is opened again.
    struct HeldJournal {
        control: Arc<Control>,
    }

    impl HeldJournal {
        fn read<T>(
            &self,
            call: impl FnOnce(&MemoryJournal) -> Result<T, JournalError>,
        ) -> Result<T, JournalError> {
            let mut disk = self.control.lock();
            disk.reads += 1;
            match &mut disk.reads_left {
                None => {}
                Some(0) => {
                    disk.latched = true;
                    disk.reads_left = None;
                }
                Some(left) => *left -= 1,
            }
            if disk.latched {
                return Err(JournalError("an earlier call failed".to_owned()));
            }
            call(&disk.records)
        }
    }

    impl Drop for HeldJournal {
        fn drop(&mut self) {
            let mut disk = self.control.lock();
            while disk.hold_end {
                disk = self
                    .control
                    .moved
                    .wait(disk)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
    }

    impl Journal for HeldJournal {
        fn start(&mut self) -> Result<Starts, JournalError> {
            self.control.lock().records.start()
        }

        fn commit_noted(
            &mut self,
            batch: Vec<Record>,
            notes: Vec<NoteEdit>,
        ) -> Result<(), JournalError> {
            let delay = self.control.lock().delay;
            std::thread::sleep(delay);
            let mut disk = self.control.lock();
            if disk.hold && disk.passes == 0 {
                disk.holds += 1;
                self.control.moved.notify_all();
            }
            while disk.hold && disk.passes == 0 {
                disk = self.control.moved.wait(disk).unwrap();
            }
            if disk.hold {
                disk.passes -= 1;
            }
            if disk.breaks {
                drop(disk);
                panic!("the journal broke");
            }
            if disk.fail || disk.latched {
                disk.latched = true;
                disk.failures += 1;
                disk.failed = true;
                self.control.moved.notify_all();
                return Err(JournalError("the disk refused the commit".to_owned()));
            }
            let count = batch.len();
            // One that failed and was stored all the same comes again.
            let is_new = |record: &&Record| {
                let held = disk.records.entry(&record.header().id());
                held.is_ok_and(|held| held.is_none())
            };
            let new = batch.iter().filter(is_new).count();
            disk.records.commit_noted(batch, notes)?;
            disk.committed += count;
            let end = disk.ends.last().map_or(0, |end| *end) + new;
            disk.ends.push(end);
            if std::mem::take(&mut disk.failed) {
                let commit = disk.ends.len();
                disk.retried.insert(commit);
            }
            disk.largest = disk.largest.max(count);
            let fails = std::mem::take(&mut disk.lands_and_fails);
            if fails {
                disk.latched = true;
                disk.failures += 1;
                disk.failed = true;
            }
            self.control.moved.notify_all();
            if fails {
                return Err(JournalError("the disk said nothing more".to_owned()));
            }
            Ok(())
        }

        /// A commit that is held lets readers through, as redb does.
        fn reader(&self) -> Option<Self> {
            Some(Self {
                control: Arc::clone(&self.control),
            })
        }

        fn notes(&self) -> Result<Vec<Note>, JournalError> {
            self.read(MemoryJournal::notes)
        }

        fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
            self.read(|records| records.entry(id))
        }

        fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
            self.read(|records| records.at(chain, number))
        }

        fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
            self.read(|records| records.top(chain))
        }

        fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
            self.read(MemoryJournal::chains)
        }

        fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
            self.read(MemoryJournal::forks)
        }

        fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
            self.read(MemoryJournal::set_aside)
        }
    }

    pub fn open(name: &str, options: StoreOptions) -> (Arc<NodeStore>, Arc<Control>, PathBuf) {
        let path = super::folder_in_memory(name);
        let control = Arc::new(Control::default());
        let store = open_again(&control, &path, options);
        (store, control, path)
    }

    /// Opens a store on a disk an earlier store left, as a restart does.
    pub fn open_again(
        control: &Arc<Control>,
        path: &std::path::Path,
        options: StoreOptions,
    ) -> Arc<NodeStore> {
        control.lock().latched = false;
        let journal = HeldJournal {
            control: Arc::clone(control),
        };
        let reopened = Arc::clone(control);
        let store = NodeStore::start_reopening(
            DataFolder::open(path).unwrap(),
            journal,
            options,
            Box::new(move || {
                let mut disk = reopened.lock();
                if disk.away {
                    return Err(JournalError("an earlier call failed".to_owned()));
                }
                disk.opens += 1;
                disk.latched = false;
                disk.reads_left = disk.reads_each_open;
                drop(disk);
                Ok(HeldJournal {
                    control: Arc::clone(&reopened),
                })
            }),
        )
        .unwrap();
        Arc::new(store)
    }

    /// The first `end` records of `control` in the order in which they were
    /// stored, as a kill at that commit leaves them, with the folder that
    /// belongs to them.
    pub fn cut(
        control: &Control,
        path: &std::path::Path,
        end: usize,
        name: &str,
    ) -> (Arc<Control>, PathBuf) {
        let records = control.records();
        // The order is written with the entries, so what is cut takes its
        // part of the order along. A journal that keeps the order writes the
        // same notes again for the entries that stay.
        let mut kept = Ordered::new(MemoryJournal::default());
        for record in super::other::in_order(&records).into_iter().take(end) {
            kept.commit(vec![record]).unwrap();
        }
        // A store notes the forms of its types before its first row.
        let notes = records.notes().unwrap().into_iter();
        let notes = notes.filter(|note| note.name.first() == Some(&OWNER_NOTE));
        let notes = notes.filter(|note| !myko_journal::is_order_note(&note.name));
        let notes = notes.map(NoteEdit::Keep).collect();
        kept.commit_noted(Vec::new(), notes).unwrap();
        let kept = kept.into_inner();
        let cut = Arc::new(Control::default());
        cut.put_journal(kept);
        // The key of the node is in its folder.
        let folder = super::folder(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::copy(path.join("node.key"), folder.join("node.key")).unwrap();
        (cut, folder)
    }

    pub fn note(id: &str) -> MEvent {
        titled(id, id)
    }

    pub fn titled(id: &str, title: &str) -> MEvent {
        let row = StoreNote {
            id: id.into(),
            title: title.into(),
            body: String::new(),
            rank: 1,
        };
        MEvent::set_from_value(
            StoreNote::entity_name_static(),
            serde_json::to_value(row).unwrap(),
            "test",
        )
    }

    /// Runs `work` on a thread, and returns a receiver for its result.
    pub fn spawn<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> flume::Receiver<T> {
        let (done, result) = flume::bounded(1);
        std::thread::spawn(move || drop(done.send(work())));
        result
    }

    pub fn close(store: Arc<NodeStore>, path: &std::path::Path) {
        store.close().unwrap();
        drop(store);
        std::fs::remove_dir_all(path).unwrap();
    }
}
