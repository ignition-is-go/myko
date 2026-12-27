//! Undo of rows that live in partitions, on any store.
//!
//! Every room is a partition. Kinds and desks are shared. A value names its
//! room, and a mark is where its desk is.
use super::*;
use myko::{
    entities::undo::{UndoLogPage, UndoTransactionResult},
    graph::EntityRef,
    hyphae::scheduler::Domain,
    prelude::Eventable,
    server::{
        EnsuredRow, EventRecord, GroupedWrite, HistoryEntityKey, MutationValidatorRegistration,
        NotLoaded, PartitionKey, PartitionSchema, PendingWrites, PersistError, ProposedState,
        StoresOperations, TransactionHistory, UserTransaction, set_step_aside,
    },
    wire::MEvent,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
};

mod rule;
pub use rule::*;

mod room {
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoRoom {
        pub name: String,
    }
}
pub use room::*;
impl myko::server::PartitionKeyField for UndoRoomId {
    fn partition_key(&self) -> Option<PartitionKey> {
        self.0.partition_key()
    }
}

mod kind {
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoKind {
        pub name: String,
    }
}
pub use kind::*;

mod desk {
    use super::UndoRoomId;
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoDesk {
        pub room_id: UndoRoomId,
    }
}
pub use desk::*;

mod setting {
    use super::{UndoKind, UndoKindId, UndoRoom, UndoRoomId};
    use myko::prelude::*;
    use std::sync::Arc;
    /// Another one each time it is made.
    #[myko_subtype(derive(Eq))]
    pub struct Tag {
        pub id: Uuid,
    }
    impl Default for Tag {
        fn default() -> Self {
            Self { id: Uuid::new_v4() }
        }
    }
    /// The moment at which it is made.
    #[myko_subtype(derive(Eq))]
    pub struct Moment {
        pub micros: i64,
    }
    impl Default for Moment {
        fn default() -> Self {
            Self {
                micros: chrono::Utc::now().timestamp_micros(),
            }
        }
    }
    /// One for each kind in each room. No two that are made are equal.
    #[myko_item(undoable)]
    pub struct UndoSetting {
        #[belongs_to(UndoKind)]
        #[ensure_for(UndoKind)]
        pub kind_id: UndoKindId,
        #[myko_partition_key]
        #[belongs_to(UndoRoom)]
        #[ensure_for(UndoRoom)]
        pub room_id: UndoRoomId,
        #[serde(default)]
        pub value: Option<i64>,
        #[serde(default)]
        pub tag: Tag,
        #[serde(default)]
        pub made: Moment,
        #[server_owned]
        pub kept_by: Arc<str>,
    }
}
pub use setting::UndoSetting;

mod note {
    use super::UndoRoomId;
    use myko::prelude::*;
    /// No two in one room have the same title.
    #[myko_item(undoable)]
    pub struct UndoNote {
        #[myko_partition_key]
        pub room_id: UndoRoomId,
        pub title: String,
    }
}
pub use note::*;

mod trace {
    use super::{UndoKind, UndoKindId, UndoRoomId};
    use myko::prelude::*;
    /// What a room runs with. Nobody undoes it.
    #[myko_item]
    pub struct UndoTrace {
        #[myko_partition_key]
        pub room_id: UndoRoomId,
        #[belongs_to(UndoKind)]
        pub kind_id: UndoKindId,
    }
}
pub use trace::*;

mod mark {
    use super::UndoDeskId;
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoMark {
        pub desk_id: UndoDeskId,
        pub text: String,
    }
}
pub use mark::*;

/// Reached when notes of a server are checked, by the server's id. An undo
/// holds what it writes at that moment.
static CHECKED: Mutex<BTreeMap<uuid::Uuid, Moment>> = Mutex::new(BTreeMap::new());

fn titles_differ(state: &ProposedState<'_>, _: bool) -> Result<(), String> {
    let checked = CHECKED
        .lock()
        .ok()
        .and_then(|all| all.get(&state.host_id).cloned());
    if let Some(checked) = checked {
        checked.reach();
    }
    let mut titles = std::collections::HashSet::new();
    for item in state.items(UndoNote::ENTITY_NAME_STATIC) {
        let Some(note) = item.as_any().downcast_ref::<UndoNote>() else {
            continue;
        };
        if !titles.insert(note.title.clone()) {
            return Err(format!("two notes have the title {}", note.title));
        }
    }
    Ok(())
}
myko::submit! {
    MutationValidatorRegistration {
        validate_reversal_deletes: false,
        entity_types: &["UndoNote"],
        validate: titles_differ,
    }
}

type Hook = Box<dyn FnOnce() + Send>;

/// Runs a hook once, when it is reached.
#[derive(Clone, Default)]
struct Moment(Arc<Mutex<Option<Hook>>>);
impl Moment {
    fn set(&self, hook: impl FnOnce() + Send + 'static) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(Box::new(hook));
        }
    }
    fn reach(&self) {
        let hook = self.0.lock().ok().and_then(|mut slot| slot.take());
        if let Some(hook) = hook {
            hook();
        }
    }
}

thread_local! {
    /// Reached when this thread next waits for the disk, once it holds no lock.
    static WAITS: RefCell<Option<Moment>> = const { RefCell::new(None) };
    /// Whether this thread said that it can wait for the disk.
    static IS_ASIDE: Cell<bool> = const { Cell::new(false) };
}

fn wait_aside(work: &mut dyn FnMut()) {
    if let Some(waits) = WAITS.take() {
        waits.reach();
    }
    let was_aside = IS_ASIDE.replace(true);
    work();
    IS_ASIDE.set(was_aside);
}

/// The history of a store. An undo has read what it undoes at `read`, where
/// the rows around it come from at `origin`, and who wrote in a partition that
/// it closes at `writers`. `asked` counts how often it asked about rows around
/// it.
struct Watched {
    inner: Arc<dyn HistoryReplayProvider>,
    read: Moment,
    origin: Moment,
    writers: Moment,
    asked: Arc<AtomicUsize>,
}
impl HistoryReplayProvider for Watched {
    fn history_identity(&self) -> Option<String> {
        self.inner.history_identity()
    }
    fn undo_boundary_exists(&self, id: &str) -> Result<bool, String> {
        self.inner.undo_boundary_exists(id)
    }
    fn transaction_exists(&self, tx: &str) -> Result<bool, String> {
        self.inner.transaction_exists(tx)
    }
    fn transaction_history(&self, tx: &str) -> Result<TransactionHistory, String> {
        self.inner.transaction_history(tx)
    }
    fn user_transaction_history(
        &self,
        user: &myko::identity::UserId,
        tx: &str,
        ignored: &[Arc<str>],
    ) -> Result<TransactionHistory, String> {
        let history = self.inner.user_transaction_history(user, tx, ignored);
        self.read.reach();
        history
    }
    fn user_transaction_page(
        &self,
        user: &myko::identity::UserId,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<UserTransaction>, String> {
        self.inner.user_transaction_page(user, before, limit)
    }
    fn entity_event_at(&self, key: &HistoryEntityKey, row: i64) -> Result<Option<MEvent>, String> {
        self.inner.entity_event_at(key, row)
    }
    fn lives(
        &self,
        rows: &[EnsuredRow],
        among: &[Arc<str>],
    ) -> Result<Vec<myko::server::RowLife>, String> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let lives = self.inner.lives(rows, among);
        self.origin.reach();
        self.writers.reach();
        lives
    }
    fn gone_without_command(
        &self,
        item_type: &str,
        after: i64,
        closed_at: Option<i64>,
    ) -> Result<Vec<myko::server::GoneRow>, String> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.inner.gone_without_command(item_type, after, closed_at)
    }
    fn replay_to_store(
        &self,
        until: &str,
        handlers: &HandlerRegistry,
    ) -> Result<Arc<StoreRegistry>, String> {
        self.inner.replay_to_store(until, handlers)
    }
}

/// A store that counts how the records of each transaction reach it. It gives a
/// write its place after `place`. An undo waits for the disk at `wait`. While `is_older`, the settings that it stores
/// lack the fields that a later version of the type makes a value for. It takes
/// no write of the row `refuses`, once. While `is_rowwise`, it takes no group
/// of writes as one.
struct Counted {
    inner: Arc<dyn Persister>,
    is_older: Arc<AtomicBool>,
    is_rowwise: Arc<AtomicBool>,
    refuses: Arc<Mutex<Option<Arc<str>>>>,
    place: Moment,
    wait: Moment,
    alone: Arc<Mutex<Vec<Arc<str>>>>,
    whole: Arc<Mutex<Vec<Vec<Arc<str>>>>>,
    /// What the whole that is not at its end holds.
    open: Mutex<Option<Vec<Arc<str>>>>,
}
impl Counted {
    fn accepts<'a>(
        &self,
        mut records: impl Iterator<Item = &'a EventRecord>,
    ) -> Result<(), PersistError> {
        let Ok(mut wanted) = self.refuses.lock() else {
            return Ok(());
        };
        let refused = records.find(|record| {
            let id = record.event.item.get("id").and_then(|id| id.as_str());
            id.is_some() && id == wanted.as_deref()
        });
        let Some(refused) = refused else {
            return Ok(());
        };
        *wanted = None;
        Err(PersistError {
            entity_type: refused.event.item_type.clone(),
            message: "the store takes no more".into(),
        })
    }
    fn as_written(&self, record: &mut EventRecord) {
        if self.is_older.load(Ordering::SeqCst)
            && &*record.event.item_type == UndoSetting::ENTITY_NAME_STATIC
            && let Some(fields) = record.event.item.as_object_mut()
        {
            fields.retain(|name, _| name != "tag" && name != "made");
        }
    }
    fn takes(&self, record: &mut EventRecord) {
        self.as_written(record);
        let tx = record.event.tx.clone();
        if let Ok(mut open) = self.open.lock()
            && let Some(open) = open.as_mut()
        {
            open.push(tx);
        } else if let Ok(mut alone) = self.alone.lock() {
            alone.push(tx);
        }
    }
}
impl Persister for Counted {
    fn persist(&self, event: MEvent) -> Result<(), PersistError> {
        self.inner.persist(event)
    }
    fn persist_record(&self, mut record: EventRecord) -> Result<(), PersistError> {
        self.accepts(std::iter::once(&record))?;
        self.takes(&mut record);
        self.place.reach();
        self.inner.persist_record(record)
    }
    fn persist_record_with_preview(
        &self,
        mut record: EventRecord,
        preview: Option<Arc<myko::entities::undo::UndoPreviewInput>>,
    ) -> Result<(), PersistError> {
        self.accepts(std::iter::once(&record))?;
        self.takes(&mut record);
        self.place.reach();
        self.inner.persist_record_with_preview(record, preview)
    }
    fn wants_undo_preview(&self) -> bool {
        self.inner.wants_undo_preview()
    }
    fn history_identity(&self) -> Option<String> {
        self.inner.history_identity()
    }
    fn supports_provenance(&self) -> bool {
        self.inner.supports_provenance()
    }
    fn complete_transaction(&self, tx: &str, user: &myko::identity::UserId) -> Result<(), String> {
        self.inner.complete_transaction(tx, user)
    }
    fn flush(&self) -> Result<(), String> {
        self.inner.flush()
    }
    fn persist_batch(&self, mut writes: Vec<GroupedWrite>) -> Result<(), PersistError> {
        self.accepts(writes.iter().map(|write| &write.record))?;
        for write in &mut writes {
            self.takes(&mut write.record);
        }
        self.place.reach();
        self.inner.persist_batch(writes)
    }
    fn begin_whole(&self) {
        if let Ok(mut open) = self.open.lock() {
            *open = Some(Vec::new());
        }
        self.inner.begin_whole();
    }
    fn end_whole(&self, finished: Option<(&str, &myko::identity::UserId)>) -> Result<(), String> {
        let held = self.open.lock().ok().and_then(|mut open| open.take());
        if let Ok(mut whole) = self.whole.lock() {
            whole.extend(held);
        }
        WAITS.set(Some(self.wait.clone()));
        self.inner.end_whole(finished)
    }
    fn operations(&self) -> Option<Arc<dyn StoresOperations>> {
        if self.is_rowwise.load(Ordering::SeqCst) {
            return None;
        }
        self.inner.operations()
    }
}

struct Rooms {
    server: Arc<MykoServerContext>,
    backend: Arc<dyn Persister>,
    read: Moment,
    origin: Moment,
    writers: Moment,
    asked: Arc<AtomicUsize>,
    place: Moment,
    wait: Moment,
    is_older: Arc<AtomicBool>,
    is_rowwise: Arc<AtomicBool>,
    refuses: Arc<Mutex<Option<Arc<str>>>>,
    alone: Arc<Mutex<Vec<Arc<str>>>>,
    whole: Arc<Mutex<Vec<Vec<Arc<str>>>>>,
    store: Box<dyn Store>,
}

const LIMIT: Duration = Duration::from_secs(20);

fn key(room: &str) -> PartitionKey {
    PartitionKey::new(room)
}

impl Rooms {
    /// Two rooms, and one kind.
    fn new() -> anyhow::Result<Self> {
        let rooms = Self::over(crate::open_store()?);
        for room in ["red", "blue"] {
            rooms.server.set(&UndoRoom {
                id: room.into(),
                name: room.into(),
            })?;
        }
        rooms.server.set(&kind("heat"))?;
        rooms.settled()?;
        Ok(rooms)
    }

    fn over(store: Box<dyn Store>) -> Self {
        set_step_aside(wait_aside);
        let (read, wait) = (Moment::default(), Moment::default());
        let place = Moment::default();
        let (origin, writers) = (Moment::default(), Moment::default());
        let asked = Arc::<AtomicUsize>::default();
        let is_older = Arc::<AtomicBool>::default();
        let is_rowwise = Arc::<AtomicBool>::default();
        let refuses = Arc::<Mutex<Option<Arc<str>>>>::default();
        let (alone, whole) = (Arc::default(), Arc::default());
        let backend: Arc<dyn Persister> = Arc::new(Counted {
            inner: store.persister(),
            is_older: Arc::clone(&is_older),
            is_rowwise: Arc::clone(&is_rowwise),
            refuses: Arc::clone(&refuses),
            place: place.clone(),
            wait: wait.clone(),
            alone: Arc::clone(&alone),
            whole: Arc::clone(&whole),
            open: Mutex::default(),
        });
        let provider: Arc<dyn HistoryReplayProvider> = Arc::new(Watched {
            inner: store.history(),
            read: read.clone(),
            origin: origin.clone(),
            writers: writers.clone(),
            asked: Arc::clone(&asked),
        });
        let server = Fixture::server(
            store.host(),
            Arc::new(StoreRegistry::new()),
            backend.clone(),
            provider,
            None,
        );
        let server = server.as_ref().clone().with_partitions(
            PartitionSchema::new()
                .lifecycle::<UndoRoom>()
                .route::<UndoMark>(&[UndoDesk::ENTITY_NAME_STATIC], |root, mark| {
                    let desk = root.entity_snapshot::<UndoDesk>(&mark.desk_id)?;
                    Some(PartitionKey::new(desk.room_id.0.clone()))
                }),
        );
        Self {
            server: Arc::new(server),
            backend,
            read,
            origin,
            writers,
            asked,
            place,
            wait,
            is_older,
            is_rowwise,
            refuses,
            alone,
            whole,
            store,
        }
    }

    /// Stops the server and starts another on what is stored.
    fn restart(mut self) -> anyhow::Result<Self> {
        self.settled()?;
        self.store.restart()?;
        let rows = self
            .store
            .history()
            .replay_to_store(&chrono::Utc::now().to_rfc3339(), &HandlerRegistry::new())
            .map_err(anyhow::Error::msg)?;
        let Self { store, .. } = self;
        let rooms = Self::over(store);
        let mut load = rooms.server.load_log();
        for kind in rows.entity_types() {
            for (_, row) in rows
                .get(&kind)
                .into_iter()
                .flat_map(|store| store.snapshot())
            {
                load.push(&MEvent::set_from_value(&kind, row.to_value(), "store"));
            }
        }
        load.finish()?;
        // As a server does when it starts.
        myko::server::RelationshipManager::new().establish_relations(&rooms.server)?;
        rooms.settled()?;
        Ok(rooms)
    }

    /// Everything written until now is where it belongs, and stored.
    fn settled(&self) -> anyhow::Result<()> {
        self.server.settle();
        self.backend.flush().map_err(anyhow::Error::msg)
    }

    /// A command as a client sends it, in `room` when it names one.
    fn command(&self, user: &str, tx: &str, room: Option<&str>) -> anyhow::Result<CommandContext> {
        command_on(&self.server, user, tx, room)
    }

    fn edit<T: Eventable + serde::Serialize + Clone>(
        &self,
        user: &str,
        tx: &str,
        room: Option<&str>,
        row: &T,
    ) -> anyhow::Result<()> {
        self.command(user, tx, room)?
            .emit_set(row)
            .map_err(command_error)?;
        self.settled()
    }

    fn undo(&self, user: &str, tx: &str) -> Result<usize, String> {
        UndoTransaction {
            transaction_id: tx.into(),
        }
        .execute(
            self.command(user, &format!("undo-{tx}-{}", uuid::Uuid::new_v4()), None)
                .map_err(|error| error.to_string())?,
        )
        .map(|result| result.events_applied)
        .map_err(|error| error.message)
        .inspect(|_| self.server.settle())
    }

    /// [`undo`](Self::undo), with all that it answers.
    fn undone(&self, user: &str, tx: &str) -> anyhow::Result<UndoTransactionResult> {
        let ctx = self.command(user, &format!("undo-{tx}-{}", uuid::Uuid::new_v4()), None)?;
        let undo = UndoTransaction {
            transaction_id: tx.into(),
        };
        let undone = undo.execute(ctx).map_err(command_error)?;
        self.server.settle();
        Ok(undone)
    }

    fn undo_range(&self, user: &str, ids: &[&str]) -> Result<usize, String> {
        UndoTransactions {
            transaction_ids: ids.iter().map(|id| Arc::from(*id)).collect(),
        }
        .execute(
            self.command(user, &format!("range-{}", uuid::Uuid::new_v4()), None)
                .map_err(|error| error.to_string())?,
        )
        .map(|result| result.entities_changed)
        .map_err(|error| error.message)
        .inspect(|_| self.server.settle())
    }

    fn list(&self, user: &str) -> anyhow::Result<UndoLogPage> {
        GetUndoTransactions { limit: 50 }
            .execute(self.command(user, &format!("list-{}", uuid::Uuid::new_v4()), None)?)
            .map_err(command_error)
    }

    fn row<T: Eventable + Clone>(&self, room: &str, id: &str) -> Option<T> {
        let partition = self.server.partition(&key(room))?;
        let row = partition
            .registry
            .get(T::ENTITY_NAME_STATIC)?
            .get_value(&Arc::from(id))?;
        row.as_any().downcast_ref::<T>().cloned()
    }

    fn setting(&self, room: &str) -> anyhow::Result<UndoSetting> {
        let partition = self
            .server
            .partition(&key(room))
            .ok_or_else(|| anyhow::anyhow!("{room} is not open"))?;
        let settings: Vec<_> = partition
            .registry
            .get(UndoSetting::ENTITY_NAME_STATIC)
            .into_iter()
            .flat_map(|store| store.snapshot())
            .filter_map(|(_, row)| row.as_any().downcast_ref::<UndoSetting>().cloned())
            .filter(|setting| setting.kind_id.0.as_ref() == "heat")
            .collect();
        match settings.as_slice() {
            [setting] => Ok(setting.clone()),
            other => anyhow::bail!("{room} has {} settings of heat", other.len()),
        }
    }

    fn set_value(&self, user: &str, tx: &str, room: &str, value: i64) -> anyhow::Result<()> {
        let setting = UndoSetting {
            value: Some(value),
            ..self.setting(room)?
        };
        self.edit(user, tx, Some(room), &setting)
    }

    /// One command in both rooms and in what they share.
    fn everywhere(&self, user: &str, tx: &str, value: i64) -> anyhow::Result<()> {
        let ctx = self.command(user, tx, None)?;
        ctx.emit_set(&UndoDesk {
            id: "desk".into(),
            room_id: "red".into(),
        })
        .map_err(command_error)?;
        for room in ["red", "blue"] {
            ctx.emit_set(&UndoSetting {
                value: Some(value),
                ..self.setting(room)?
            })
            .map_err(command_error)?;
        }
        drop(ctx);
        self.settled()
    }
}

fn command_on(
    server: &Arc<MykoServerContext>,
    user: &str,
    tx: &str,
    room: Option<&str>,
) -> anyhow::Result<CommandContext> {
    let context = match room {
        Some(room) => Arc::new(
            server
                .partition(&key(room))
                .ok_or_else(|| anyhow::anyhow!("{room} is not open"))?,
        ),
        None => server.clone(),
    };
    let request =
        RequestContext::from_client(tx.into(), format!("socket:{user}").into(), server.host_id)
            .with_auth(Some(session(user)));
    Ok(CommandContext::new(
        "Edit".into(),
        Arc::new(request),
        context,
    ))
}

fn kind_named(id: &str, name: &str) -> UndoKind {
    UndoKind {
        id: id.into(),
        name: name.into(),
    }
}
fn kind(id: &str) -> UndoKind {
    UndoKind {
        id: id.into(),
        name: id.into(),
    }
}
fn note(id: &str, room: &str, title: &str) -> UndoNote {
    UndoNote {
        id: id.into(),
        room_id: room.into(),
        title: title.into(),
    }
}
fn mark(text: &str) -> UndoMark {
    UndoMark {
        id: "mark".into(),
        desk_id: "desk".into(),
        text: text.into(),
    }
}

/// Runs `work` on another thread, and says whether it ends in time.
fn ends(work: impl FnOnce() -> anyhow::Result<()> + Send + 'static) -> bool {
    let (done, ended) = mpsc::channel();
    std::thread::spawn(move || done.send(work().is_ok()));
    ended.recv_timeout(LIMIT) == Ok(true)
}

/// The refusal says a later edit is in the way.
fn is_conflict(result: &Result<usize, String>) -> bool {
    matches!(result, Err(why) if why.contains("conflicts with later edits"))
}
/// The refusal says that the value cannot be read, and claims no later edit.
fn is_unreadable(result: &Result<usize, String>) -> bool {
    matches!(result, Err(why) if why.contains("cannot be read") && !why.contains("later edit"))
}

pub fn a_change_of_a_row_in_a_partition_is_undone() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.set_value("alice", "warmer", "red", 7)?;
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "hello"))?;
    let listed = rooms.list("alice")?;
    anyhow::ensure!(listed.entries.len() == 2);
    anyhow::ensure!(
        listed
            .entries
            .iter()
            .all(|entry| entry.blocked_reason.is_none()),
        "{:?}",
        listed.entries
    );
    let undone = rooms.undo("alice", "warmer");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    anyhow::ensure!(rooms.setting("red")?.value.is_none());
    let undone = rooms.undo("alice", "write");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    anyhow::ensure!(rooms.row::<UndoNote>("red", "n").is_none());
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.setting("red")?.value.is_none());
    anyhow::ensure!(rooms.row::<UndoNote>("red", "n").is_none());
    Ok(())
}

pub fn one_undo_spans_partitions_and_shared_rows_as_one_whole() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.everywhere("alice", "all", 5)?;
    let count = |held: &Arc<Mutex<Vec<Vec<Arc<str>>>>>| held.lock().map_or(0, |held| held.len());
    let before = count(&rooms.whole);
    let undone = rooms.undo("alice", "all");
    anyhow::ensure!(undone == Ok(3), "{undone:?}");
    for room in ["red", "blue"] {
        anyhow::ensure!(rooms.setting(room)?.value.is_none());
    }
    // Three rows and the receipt, in one group, and nothing besides it.
    let whole = rooms
        .whole
        .lock()
        .map_or_else(|_| Vec::new(), |whole| whole.clone());
    anyhow::ensure!(whole.len() == before.saturating_add(1));
    let last = whole.last().cloned().unwrap_or_default();
    anyhow::ensure!(last.len() == 4 && last.iter().all(|tx| tx.starts_with("undo-all")));
    let alone = rooms
        .alone
        .lock()
        .map_or_else(|_| Vec::new(), |alone| alone.clone());
    anyhow::ensure!(!alone.iter().any(|tx| tx.starts_with("undo-all")));
    let rooms = rooms.restart()?;
    for room in ["red", "blue"] {
        anyhow::ensure!(rooms.setting(room)?.value.is_none());
    }
    anyhow::ensure!(
        rooms
            .server
            .entity_snapshot::<UndoDesk>(&"desk".into())
            .is_none()
    );
    Ok(())
}

pub fn a_command_on_root_that_writes_only_partitions_can_be_undone() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let red = UndoSetting {
        value: Some(1),
        ..rooms.setting("red")?
    };
    rooms.edit("alice", "from-root", None, &red)?;
    let latest = UndoLastTransaction {}
        .execute(rooms.command("alice", "undo-latest", None)?)
        .map_err(command_error)?;
    anyhow::ensure!(latest.is_some_and(|undone| undone.transaction_id.as_ref() == "from-root"));
    rooms.settled()?;
    anyhow::ensure!(rooms.setting("red")?.value.is_none());
    Ok(())
}

pub fn an_undo_asked_for_in_a_partition_reaches_every_row() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.everywhere("alice", "all", 5)?;
    let undone = UndoTransaction {
        transaction_id: "all".into(),
    }
    .execute(rooms.command("alice", "undo-in-red", Some("red"))?)
    .map_err(command_error)?;
    anyhow::ensure!(undone.events_applied == 3);
    rooms.settled()?;
    anyhow::ensure!(rooms.setting("blue")?.value.is_none());
    anyhow::ensure!(
        rooms
            .server
            .entity_snapshot::<UndoDesk>(&"desk".into())
            .is_none()
    );
    Ok(())
}

pub fn a_later_edit_in_one_partition_refuses_the_whole_undo() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.everywhere("alice", "all", 5)?;
    rooms.set_value("bob", "bob", "red", 6)?;
    let listed = rooms.list("alice")?;
    anyhow::ensure!(listed.entries.first().is_some_and(|entry| {
        entry
            .blocked_reason
            .as_ref()
            .is_some_and(|why| why.contains("later edits"))
    }));
    let undone = rooms.undo("alice", "all");
    anyhow::ensure!(is_conflict(&undone), "{undone:?}");
    anyhow::ensure!(rooms.setting("red")?.value == Some(6));
    anyhow::ensure!(rooms.setting("blue")?.value == Some(5));
    anyhow::ensure!(
        rooms
            .server
            .entity_snapshot::<UndoDesk>(&"desk".into())
            .is_some()
    );
    Ok(())
}

pub fn an_edit_in_another_partition_blocks_nothing() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.set_value("alice", "red", "red", 5)?;
    rooms.set_value("bob", "blue", "blue", 6)?;
    let undone = rooms.undo("alice", "red");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    anyhow::ensure!(rooms.setting("red")?.value.is_none());
    anyhow::ensure!(rooms.setting("blue")?.value == Some(6));
    Ok(())
}

pub fn a_row_of_a_partition_that_is_gone_is_not_called_edited() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "hello"))?;
    let room = UndoRoom {
        id: "red".into(),
        name: "red".into(),
    };
    rooms.server.del(&room)?;
    rooms.settled()?;
    let undone = rooms.undo("alice", "write");
    anyhow::ensure!(is_unreadable(&undone), "{undone:?}");
    let listed = rooms.list("alice")?;
    let why = listed
        .entries
        .first()
        .and_then(|entry| entry.blocked_reason.clone());
    anyhow::ensure!(is_unreadable(&Err(why.unwrap_or_default())));
    // Opened again, it is without the row, and no edit removed that.
    rooms.server.set(&room)?;
    rooms.settled()?;
    let undone = rooms.undo("alice", "write");
    anyhow::ensure!(
        matches!(&undone, Err(why) if why.contains("no recorded edit") && !why.contains("later")),
        "{undone:?}"
    );
    Ok(())
}

pub fn a_row_that_was_not_loaded_is_not_called_edited() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.set_value("alice", "warmer", "red", 7)?;
    let id = rooms.setting("red")?.id.0;
    rooms
        .server
        .load_log()
        .leave("UndoSetting", &id, &NotLoaded::Unregistered);
    let undone = rooms.undo("alice", "warmer");
    anyhow::ensure!(is_unreadable(&undone), "{undone:?}");
    Ok(())
}

pub fn a_row_that_changed_its_partition_goes_back() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "hello"))?;
    rooms.edit("alice", "carry", None, &note("n", "blue", "hello"))?;
    let undone = rooms.undo("alice", "carry");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    let is_in_red = |rooms: &Rooms| {
        rooms.row::<UndoNote>("red", "n").is_some() && rooms.row::<UndoNote>("blue", "n").is_none()
    };
    anyhow::ensure!(is_in_red(&rooms));
    let rooms = rooms.restart()?;
    anyhow::ensure!(is_in_red(&rooms));
    // Both at once: it was made in one, and is in the other.
    rooms.edit("alice", "carry-again", None, &note("n", "blue", "hello"))?;
    let undone = rooms.undo_range("alice", &["carry-again", "write"]);
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    for room in ["red", "blue"] {
        anyhow::ensure!(rooms.row::<UndoNote>(room, "n").is_none());
    }
    Ok(())
}

pub fn a_row_that_was_routed_elsewhere_is_undone_where_it_is() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let desk = |room: &str| UndoDesk {
        id: "desk".into(),
        room_id: room.into(),
    };
    rooms.server.set(&desk("red"))?;
    rooms.edit("alice", "make", None, &mark("one"))?;
    rooms.edit("alice", "change", None, &mark("two"))?;
    rooms.edit("bob", "move", None, &desk("blue"))?;
    let undone = rooms.undo("alice", "change");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    rooms.settled()?;
    let text = rooms.row::<UndoMark>("blue", "mark").map(|mark| mark.text);
    anyhow::ensure!(text.as_deref() == Some("one"));
    anyhow::ensure!(rooms.row::<UndoMark>("red", "mark").is_none());
    // No partition takes it now, and it is known all the same.
    rooms.edit("bob", "away", None, &desk("nowhere"))?;
    let undone = rooms.undo("alice", "make");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    rooms.edit("bob", "back", None, &desk("red"))?;
    anyhow::ensure!(rooms.row::<UndoMark>("red", "mark").is_none());
    Ok(())
}

pub fn an_edit_that_arrives_while_the_undo_reads_is_kept() -> anyhow::Result<()> {
    // Also one that leaves the same value: it is somebody's edit.
    for value in [7, 8] {
        let rooms = Rooms::new()?;
        rooms.set_value("alice", "warmer", "red", 7)?;
        let setting = UndoSetting {
            value: Some(value),
            ..rooms.setting("red")?
        };
        let server = rooms.server.clone();
        let edited = Arc::new(Mutex::new(false));
        let outcome = edited.clone();
        rooms.read.set(move || {
            let edited = ends(move || {
                command_on(&server, "bob", "bob", Some("red"))?
                    .emit_set(&setting)
                    .map_err(command_error)
            });
            if let Ok(mut outcome) = outcome.lock() {
                *outcome = edited;
            }
        });
        let undone = rooms.undo("alice", "warmer");
        anyhow::ensure!(
            edited.lock().is_ok_and(|edited| *edited),
            "the edit had to wait"
        );
        anyhow::ensure!(is_conflict(&undone), "{undone:?}");
        anyhow::ensure!(rooms.setting("red")?.value == Some(value));
    }
    Ok(())
}

pub fn an_edit_that_arrives_while_the_undo_writes_comes_after_it() -> anyhow::Result<()> {
    edit_while_the_undo_writes(None)?;
    edit_while_the_undo_writes(Some("red"))
}

fn edit_while_the_undo_writes(asked_in: Option<&str>) -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let checked = Moment::default();
    if let Ok(mut all) = CHECKED.lock() {
        all.insert(rooms.server.host_id, checked.clone());
    }
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "first"))?;
    rooms.server.set(&UndoDesk {
        id: "desk".into(),
        room_id: "red".into(),
    })?;
    rooms.server.set(&mark("first"))?;
    for round in 0..20 {
        let tx = format!("alice-{round}");
        let hers = rooms.command("alice", &tx, None)?;
        hers.emit_set(&note("n", "red", "hers"))
            .map_err(command_error)?;
        hers.emit_set(&kind_named("heat", "hers"))
            .map_err(command_error)?;
        hers.emit_set(&mark("hers")).map_err(command_error)?;
        drop(hers);
        rooms.settled()?;
        let (server, title) = (rooms.server.clone(), format!("his {round}"));
        let edits = Arc::new(Mutex::new(Vec::new()));
        let started = edits.clone();
        let his = (
            note("n", "red", &title),
            kind_named("heat", &title),
            mark(&title),
        );
        let command =
            |what: &str, room| command_on(&server, "bob", &format!("bob-{round}-{what}"), room);
        let (of_note, of_kind, of_mark) = (
            command("note", (round % 2 == 0).then_some("red"))?,
            command("kind", None)?,
            command("mark", None)?,
        );
        checked.set(move || {
            let edits = [
                std::thread::spawn(move || {
                    // From root and in a batch, it is applied after the batch.
                    Domain::root()
                        .batch(|| of_note.emit_set(&his.0))
                        .map_err(command_error)
                }),
                std::thread::spawn(move || of_kind.emit_set(&his.1).map_err(command_error)),
                std::thread::spawn(move || of_mark.emit_set(&his.2).map_err(command_error)),
            ];
            // Long enough for an edit that does not wait to be made.
            std::thread::sleep(std::time::Duration::from_millis(30));
            if let Ok(mut started) = started.lock() {
                started.extend(edits);
            }
        });
        let undone = UndoTransaction { transaction_id: tx }
            .execute(rooms.command("alice", &format!("undo-{round}"), asked_in)?)
            .map_err(command_error)?;
        anyhow::ensure!(undone.events_applied == 3);
        let edits = edits
            .lock()
            .map_or_else(|_| Vec::new(), |mut edits| std::mem::take(&mut *edits));
        anyhow::ensure!(edits.len() == 3);
        for edit in edits {
            edit.join()
                .map_err(|_| anyhow::anyhow!("the edit panicked"))??;
        }
        rooms.settled()?;
        let left = rooms.row::<UndoNote>("red", "n").map(|note| note.title);
        anyhow::ensure!(
            left.as_deref() == Some(title.as_str()),
            "note {round}: {left:?}"
        );
        let heat = rooms.server.entity_snapshot::<UndoKind>(&"heat".into());
        let left = heat.map(|kind| kind.name.clone());
        anyhow::ensure!(
            left.as_deref() == Some(title.as_str()),
            "kind {round}: {left:?}"
        );
        let left = rooms.row::<UndoMark>("red", "mark").map(|mark| mark.text);
        anyhow::ensure!(
            left.as_deref() == Some(title.as_str()),
            "mark {round}: {left:?}"
        );
    }
    Ok(())
}

/// His value is hers, so only the history can tell. His write began before the
/// undo did, and it gets its place after the undo has read.
pub fn an_edit_that_gets_its_place_while_the_undo_reads_is_seen() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "first"))?;
    rooms.edit("alice", "change", Some("red"), &note("n", "red", "hers"))?;
    let (began, begins) = mpsc::channel();
    let (read, is_read) = mpsc::channel();
    rooms.place.set(move || {
        let _ = began.send(());
        let _ = is_read.recv_timeout(LIMIT);
    });
    rooms.read.set(move || {
        let _ = read.send(());
    });
    let his = rooms.command("bob", "same", Some("red"))?;
    let edit = std::thread::spawn(move || {
        his.emit_set(&note("n", "red", "hers"))
            .map_err(command_error)
    });
    begins.recv_timeout(LIMIT)?;
    let undone = rooms.undo("alice", "change");
    edit.join()
        .map_err(|_| anyhow::anyhow!("the edit panicked"))??;
    anyhow::ensure!(is_conflict(&undone), "{undone:?}");
    let left = rooms.row::<UndoNote>("red", "n").map(|note| note.title);
    anyhow::ensure!(left.as_deref() == Some("hers"), "{left:?}");
    Ok(())
}

/// A read can take as long as the disk does, and a server has few threads.
pub fn an_undo_steps_aside_to_read() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.set_value("alice", "warmer", "red", 7)?;
    let (tell, is_aside) = mpsc::channel();
    let reads = |tell: mpsc::Sender<bool>| {
        rooms.read.set(move || {
            let _ = tell.send(IS_ASIDE.get());
        });
    };
    reads(tell.clone());
    rooms.list("alice")?;
    anyhow::ensure!(is_aside.recv_timeout(LIMIT)?);
    reads(tell);
    let undone = rooms.undo("alice", "warmer");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    anyhow::ensure!(is_aside.recv_timeout(LIMIT)?);
    Ok(())
}

pub fn an_undo_whose_id_is_taken_while_it_reads_is_refused() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.set_value("alice", "warmer", "red", 7)?;
    let server = rooms.server.clone();
    let (taken, is_taken) = mpsc::channel();
    rooms.read.set(move || {
        let _ = taken.send(
            command_on(&server, "bob", "undo", Some("blue")).and_then(|bob| {
                bob.emit_set(&note("b", "blue", "his"))
                    .map_err(command_error)
            }),
        );
    });
    let undone = UndoTransaction {
        transaction_id: "warmer".into(),
    }
    .execute(rooms.command("alice", "undo", None)?);
    is_taken.recv_timeout(LIMIT)??;
    anyhow::ensure!(undone.is_err_and(|error| error.message.contains("fresh transaction ID")));
    anyhow::ensure!(rooms.setting("red")?.value == Some(7));
    Ok(())
}

/// Makes a kind, and has the red room busy with it until the sender says so.
/// What is written there from now on is queued.
fn keep_red_busy(rooms: &Rooms) -> anyhow::Result<(mpsc::Sender<()>, impl Sized + use<>)> {
    let busy = Moment::default();
    let reached = busy.clone();
    let services = rooms.server.in_each_partition(move |ctx| {
        let reached = reached.clone();
        let is_red = ctx.partition_key() == Some(&key("red"));
        ctx.registry
            .get_or_create(UndoSetting::ENTITY_NAME_STATIC)
            .subscribe_diffs(move |_| {
                if is_red {
                    reached.reach();
                }
            })
    });
    let (free, freed) = mpsc::channel::<()>();
    let (stuck, is_stuck) = mpsc::channel();
    busy.set(move || {
        let _ = stuck.send(());
        let _ = freed.recv_timeout(LIMIT);
    });
    rooms.server.set(&kind("light"))?;
    is_stuck.recv_timeout(LIMIT)?;
    Ok((free, services))
}

pub fn an_edit_queued_behind_others_comes_after_the_undo_too() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let checked = Moment::default();
    if let Ok(mut all) = CHECKED.lock() {
        all.insert(rooms.server.host_id, checked.clone());
    }
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "first"))?;
    rooms.edit("alice", "change", Some("red"), &note("n", "red", "hers"))?;

    let (free, _services) = keep_red_busy(&rooms)?;

    let his = command_on(&rooms.server, "bob", "bob", Some("red"))?;
    let edit = Arc::new(Mutex::new(None));
    let started = edit.clone();
    checked.set(move || {
        let edit = std::thread::spawn(move || {
            PendingWrites::capture(|| his.emit_set(&note("n", "red", "his"))).0
        });
        std::thread::sleep(std::time::Duration::from_millis(30));
        if let Ok(mut started) = started.lock() {
            *started = Some(edit);
        }
    });
    let undone = UndoTransaction {
        transaction_id: "change".into(),
    }
    .execute(rooms.command("alice", "undo", None)?)
    .map_err(command_error)?;
    anyhow::ensure!(undone.events_applied == 1);
    let edit = edit.lock().ok().and_then(|mut edit| edit.take());
    edit.ok_or_else(|| anyhow::anyhow!("no edit was made"))?
        .join()
        .map_err(|_| anyhow::anyhow!("the edit panicked"))?
        .map_err(command_error)?;
    let _ = free.send(());
    rooms.settled()?;
    let is_his = |rooms: &Rooms| {
        rooms
            .row::<UndoNote>("red", "n")
            .is_some_and(|note| note.title == "his")
    };
    anyhow::ensure!(is_his(&rooms));
    anyhow::ensure!(is_his(&rooms.restart()?));
    Ok(())
}

pub fn an_undo_that_waits_for_the_disk_keeps_no_partition_waiting() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.everywhere("alice", "all", 5)?;
    let server = rooms.server.clone();
    let edited = Arc::new(Mutex::new(false));
    let outcome = edited.clone();
    rooms.wait.set(move || {
        let edited = ends(move || {
            for room in ["red", "blue"] {
                command_on(&server, "bob", &format!("bob-{room}"), Some(room))?
                    .emit_set(&note(room, room, "hello"))
                    .map_err(command_error)?;
            }
            server.set(&kind("light"))?;
            Ok(())
        });
        if let Ok(mut outcome) = outcome.lock() {
            *outcome = edited;
        }
    });
    let undone = rooms.undo("alice", "all");
    anyhow::ensure!(undone == Ok(3), "{undone:?}");
    anyhow::ensure!(edited.lock().is_ok_and(|edited| *edited));
    anyhow::ensure!(rooms.row::<UndoNote>("red", "red").is_some());
    Ok(())
}

pub fn an_edit_right_after_an_undo_is_the_last_one() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    for round in 0..40_i64 {
        let tx = format!("alice-{round}");
        rooms.set_value("alice", &tx, "red", round)?;
        let setting = UndoSetting {
            value: Some(-1),
            ..rooms.setting("red")?
        };
        UndoTransaction { transaction_id: tx }
            .execute(rooms.command("alice", &format!("undo-{round}"), None)?)
            .map_err(command_error)?;
        rooms
            .command("bob", &format!("bob-{round}"), Some("red"))?
            .emit_set(&setting)
            .map_err(command_error)?;
        rooms.settled()?;
        anyhow::ensure!(rooms.setting("red")?.value == Some(-1), "round {round}");
    }
    Ok(())
}

pub fn memory_and_log_agree_after_undos_among_edits() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let setting = rooms.setting("red")?;
    let server = &rooms.server;
    let undone = std::thread::scope(|scope| {
        let editing = scope.spawn(|| -> anyhow::Result<()> {
            for round in -150..0_i64 {
                command_on(server, "bob", &format!("bob-{round}"), Some("red"))?
                    .emit_set(&UndoSetting {
                        value: Some(round),
                        ..setting.clone()
                    })
                    .map_err(command_error)?;
            }
            Ok(())
        });
        let mut undone = 0_usize;
        for round in 0..60_i64 {
            let tx = format!("alice-{round}");
            let written = rooms
                .command("alice", &tx, Some("red"))?
                .emit_set(&UndoSetting {
                    value: Some(round),
                    ..setting.clone()
                });
            written.map_err(command_error)?;
            match rooms.undo("alice", &tx) {
                Ok(_) => undone = undone.saturating_add(1),
                refused => anyhow::ensure!(is_conflict(&refused), "{refused:?}"),
            }
        }
        editing
            .join()
            .map_err(|_| anyhow::anyhow!("an edit panicked"))??;
        Ok(undone)
    })?;
    anyhow::ensure!(undone > 0);
    rooms.settled()?;
    let held = rooms.setting("red")?.value;
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.setting("red")?.value == held);
    Ok(())
}

pub fn a_rule_over_the_rows_of_one_partition_is_checked_there() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "first"))?;
    rooms.edit("alice", "rename", Some("red"), &note("n", "red", "second"))?;
    // The same title in another room is no fault.
    rooms.edit("bob", "blue", Some("blue"), &note("b", "blue", "first"))?;
    let taken = note("r", "red", "first");
    rooms.edit("bob", "red", Some("red"), &taken)?;
    let undone = rooms.undo("alice", "rename");
    anyhow::ensure!(
        matches!(&undone, Err(why) if why.contains("have the title first")),
        "{undone:?}"
    );
    anyhow::ensure!(
        rooms
            .row::<UndoNote>("red", "n")
            .is_some_and(|n| n.title == "second")
    );
    rooms
        .command("bob", "free", Some("red"))?
        .emit_del(&taken)
        .map_err(command_error)?;
    rooms.settled()?;
    let undone = rooms.undo("alice", "rename");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    anyhow::ensure!(
        rooms
            .row::<UndoNote>("red", "n")
            .is_some_and(|n| n.title == "first")
    );
    Ok(())
}

pub fn a_row_in_a_partition_keeps_what_it_belongs_to() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    // Every room made a setting for it, and nobody touched one.
    rooms.edit("alice", "light", None, &kind("light"))?;
    let undone = rooms.undo("alice", "light");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    rooms.edit("alice", "light-2", None, &kind("light"))?;
    let trace = UndoTrace {
        id: "t".into(),
        room_id: "blue".into(),
        kind_id: "light".into(),
    };
    rooms.edit("bob", "trace", Some("blue"), &trace)?;
    let undone = rooms.undo("alice", "light-2");
    anyhow::ensure!(
        matches!(&undone, Err(why) if why.contains("newer dependent UndoTrace:t")),
        "{undone:?}"
    );
    rooms
        .command("bob", "erase", Some("blue"))?
        .emit_del(&trace)
        .map_err(command_error)?;
    rooms.settled()?;
    let of_light = |rooms: &Rooms| {
        rooms
            .server
            .partitioned_snapshot("UndoSetting")
            .into_iter()
            .filter(|(key, _)| *key == PartitionKey::new("red"))
            .flat_map(|(_, rows)| rows)
            .filter_map(|row| row.as_any().downcast_ref::<UndoSetting>().cloned())
            .find(|setting| setting.kind_id.0.as_ref() == "light")
    };
    let light = of_light(&rooms).ok_or_else(|| anyhow::anyhow!("no setting of light"))?;
    let set = |value| UndoSetting {
        value,
        ..light.clone()
    };
    rooms.edit("bob", "bright", Some("red"), &set(Some(3)))?;
    let undone = rooms.undo("alice", "light-2");
    anyhow::ensure!(
        matches!(&undone, Err(why) if why.contains("newer dependent UndoSetting")),
        "{undone:?}"
    );
    let undone = rooms.undo("bob", "bright");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    // The creation and an edit of what came with it, at once.
    rooms.edit("alice", "dim", Some("red"), &set(Some(1)))?;
    let undone = rooms.undo_range("alice", &["dim", "light-2"]);
    anyhow::ensure!(undone == Ok(2), "{undone:?}");
    rooms.settled()?;
    anyhow::ensure!(of_light(&rooms).is_none());
    anyhow::ensure!(
        rooms
            .server
            .entity_snapshot::<UndoKind>(&"light".into())
            .is_none()
    );
    Ok(())
}

pub fn a_restored_row_is_there_before_another_is_made_for_it() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.set_value("alice", "warmer", "red", 7)?;
    let setting = rooms.setting("red")?;
    let ctx = rooms.command("alice", "drop", None)?;
    ctx.emit_del(&setting).map_err(command_error)?;
    ctx.emit_del(&kind("heat")).map_err(command_error)?;
    drop(ctx);
    rooms.settled()?;
    anyhow::ensure!(rooms.setting("red").is_err());
    let undone = rooms.undo("alice", "drop");
    anyhow::ensure!(undone == Ok(2), "{undone:?}");
    let restored = rooms.setting("red")?;
    anyhow::ensure!(restored.id == setting.id && restored.value == Some(7));
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.setting("red")?.value == Some(7));
    Ok(())
}

pub fn an_undo_can_close_the_partition_it_writes_in() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let ctx = rooms.command("alice", "build", None)?;
    ctx.emit_set(&UndoRoom {
        id: "green".into(),
        name: "green".into(),
    })
    .map_err(command_error)?;
    ctx.emit_set(&note("g", "green", "hello"))
        .map_err(command_error)?;
    drop(ctx);
    rooms.settled()?;
    let undone = rooms.undo("alice", "build");
    anyhow::ensure!(undone == Ok(2), "{undone:?}");
    anyhow::ensure!(rooms.server.partition(&key("green")).is_none());
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.server.partition(&key("green")).is_none());
    anyhow::ensure!(rooms.setting("red").is_ok() && rooms.setting("blue").is_ok());
    Ok(())
}

mod gauge {
    use super::{UndoKind, UndoKindId, UndoRoom, UndoRoomId};
    use myko::prelude::*;
    /// What a room measures of a kind. Nothing stores it.
    #[myko_item]
    pub struct UndoGauge {
        #[belongs_to(UndoKind)]
        #[ensure_for(UndoKind)]
        pub kind_id: UndoKindId,
        #[myko_partition_key]
        #[belongs_to(UndoRoom)]
        #[ensure_for(UndoRoom)]
        pub room_id: UndoRoomId,
        #[serde(default)]
        pub level: i64,
    }
}
pub use gauge::UndoGauge;

mod glance {
    use super::{UndoKind, UndoKindId};
    use myko::prelude::*;
    /// Who looks at a kind now. Rooms share it, and nothing stores it.
    #[myko_item]
    pub struct UndoGlance {
        #[belongs_to(UndoKind)]
        pub kind_id: UndoKindId,
    }
}
pub use glance::UndoGlance;

fn trace(kind: &str) -> UndoTrace {
    UndoTrace {
        id: "t".into(),
        room_id: "red".into(),
        kind_id: kind.into(),
    }
}
fn room(id: &str) -> UndoRoom {
    UndoRoom {
        id: id.into(),
        name: id.into(),
    }
}
fn is_dependent(result: &Result<usize, String>) -> bool {
    matches!(result, Err(why) if why.contains("newer dependent"))
}

impl Rooms {
    /// The settings of `kind`, by room.
    fn settings_of(&self, kind: &str) -> BTreeMap<String, UndoSetting> {
        self.server
            .partitioned_snapshot(UndoSetting::ENTITY_NAME_STATIC)
            .into_iter()
            .flat_map(|(room, rows)| rows.into_iter().map(move |row| (room.to_string(), row)))
            .filter_map(|(room, row)| {
                let row = row.as_any().downcast_ref::<UndoSetting>()?.clone();
                (row.kind_id.0.as_ref() == kind).then_some((room, row))
            })
            .collect()
    }
    fn setting_of(&self, kind: &str, room: &str) -> anyhow::Result<UndoSetting> {
        self.settings_of(kind)
            .remove(room)
            .ok_or_else(|| anyhow::anyhow!("{room} has no setting of {kind}"))
    }
    /// Nothing is blocked, and one undo after the other takes back all of it.
    fn undo_one_by_one(&self, user: &str) -> anyhow::Result<()> {
        loop {
            let entries = self.list(user)?.entries;
            let Some(newest) = entries.first() else {
                return Ok(());
            };
            for entry in &entries {
                anyhow::ensure!(entry.blocked_reason.is_none(), "{:?}", entry.blocked_reason);
            }
            let undone = self.undo(user, &newest.transaction_id);
            anyhow::ensure!(undone.is_ok(), "{}: {undone:?}", newest.transaction_id);
        }
    }
    fn has_kind(&self, id: &str) -> bool {
        self.server
            .entity_snapshot::<UndoKind>(&id.into())
            .is_some()
    }
}

pub fn what_a_creation_made_in_partitions_goes_with_it() -> anyhow::Result<()> {
    for in_one in [false, true] {
        for restarts in [false, true] {
            let mut rooms = Rooms::new()?;
            rooms.edit("alice", "before", Some("red"), &note("n", "red", "first"))?;
            rooms.edit("alice", "light", None, &kind("light"))?;
            // One room more, which makes a setting of its own for it.
            rooms.edit("bob", "green", None, &room("green"))?;
            let set = UndoSetting {
                value: Some(3),
                ..rooms.setting_of("light", "blue")?
            };
            rooms.edit("alice", "bright", Some("blue"), &set)?;
            rooms.edit("alice", "after", Some("red"), &note("n", "red", "second"))?;
            if restarts {
                rooms = rooms.restart()?;
            }
            anyhow::ensure!(rooms.settings_of("light").len() == 3);
            if in_one {
                let undone = rooms.undo_range("alice", &["after", "bright", "light", "before"]);
                anyhow::ensure!(undone.is_ok(), "{undone:?}");
            } else {
                rooms.undo_one_by_one("alice")?;
            }
            rooms.settled()?;
            let is_as_before = |rooms: &Rooms| {
                !rooms.has_kind("light")
                    && rooms.settings_of("light").is_empty()
                    && rooms.settings_of("heat").len() == 3
                    && rooms.row::<UndoNote>("red", "n").is_none()
            };
            anyhow::ensure!(is_as_before(&rooms));
            anyhow::ensure!(is_as_before(&rooms.restart()?));
        }
    }
    Ok(())
}

pub fn a_creation_made_again_or_in_a_closed_partition_is_undone() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    // Undone and made again, under the same ids.
    for tx in ["light", "light-2"] {
        rooms.edit("alice", tx, None, &kind("light"))?;
        let undone = rooms.undo("alice", tx);
        anyhow::ensure!(undone == Ok(1), "{undone:?}");
        rooms.settled()?;
        anyhow::ensure!(rooms.settings_of("light").is_empty());
    }
    rooms.edit("alice", "light-3", None, &kind("light"))?;
    rooms.server.del(&room("blue"))?;
    rooms.settled()?;
    let blocked = |rooms: &Rooms| -> anyhow::Result<Option<String>> {
        let entries = rooms.list("alice")?.entries;
        let entry = entries.first().ok_or_else(|| anyhow::anyhow!("no entry"))?;
        Ok(entry.blocked_reason.clone())
    };
    anyhow::ensure!(blocked(&rooms)?.is_none());
    // Opened again, the room makes its settings again.
    rooms.server.set(&room("blue"))?;
    rooms.settled()?;
    anyhow::ensure!(rooms.settings_of("light").len() == 2);
    anyhow::ensure!(blocked(&rooms)?.is_none());
    rooms.server.del(&room("blue"))?;
    rooms.settled()?;
    let undone = rooms.undo("alice", "light-3");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    rooms.server.set(&room("blue"))?;
    rooms.settled()?;
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.settings_of("light").is_empty());
    Ok(())
}

pub fn a_creation_and_a_change_of_what_it_made_in_one_command_are_undone() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let ctx = rooms.command("alice", "both", None)?;
    ctx.emit_set(&kind("light")).map_err(command_error)?;
    rooms.server.settle();
    ctx.emit_set(&UndoSetting {
        value: Some(3),
        ..rooms.setting_of("light", "red")?
    })
    .map_err(command_error)?;
    drop(ctx);
    rooms.settled()?;
    rooms.undo_one_by_one("alice")?;
    rooms.settled()?;
    anyhow::ensure!(!rooms.has_kind("light") && rooms.settings_of("light").is_empty());
    Ok(())
}

pub fn what_only_the_server_wrote_later_goes_and_is_named() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "light", None, &kind("light"))?;
    let made = rooms.setting_of("light", "red")?;
    // The server's own write, and then the value as it was made. Two writes
    // came later, whatever the row contains now.
    rooms.server.set(&UndoSetting {
        value: Some(3),
        ..made.clone()
    })?;
    rooms.server.set(&made)?;
    rooms.settled()?;
    let listed = rooms.list("alice")?;
    let first = listed.entries.first();
    anyhow::ensure!(first.is_some_and(|entry| entry.blocked_reason.is_none()));
    // No person wrote it, so it goes. It is not as it was made, so the undo
    // says that it went.
    let undone = rooms.undone("alice", "light")?;
    let lost = [EntityRef::new(
        UndoSetting::ENTITY_NAME_STATIC,
        made.id.0.clone(),
    )];
    anyhow::ensure!(undone.lost == lost, "{:?}", undone.lost);
    rooms.settled()?;
    anyhow::ensure!(rooms.settings_of("light").is_empty());
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.settings_of("light").is_empty());
    Ok(())
}

pub fn what_happens_while_an_undo_reads_where_rows_come_from_counts() -> anyhow::Result<()> {
    // Somebody changes a row that the creation made.
    let rooms = Rooms::new()?;
    rooms.edit("alice", "light", None, &kind("light"))?;
    let his = UndoSetting {
        value: Some(8),
        ..rooms.setting_of("light", "red")?
    };
    let server = rooms.server.clone();
    let set = his.clone();
    rooms.origin.set(move || {
        // What it read is older than this, for each row that it read of.
        ends(move || {
            command_on(&server, "bob", "bob", Some("red"))?
                .emit_set(&set)
                .map_err(command_error)
        });
    });
    let undone = rooms.undo("alice", "light");
    anyhow::ensure!(is_dependent(&undone), "{undone:?}");
    anyhow::ensure!(rooms.setting_of("light", "red")? == his);

    // A room opens, and makes one more.
    let rooms = Rooms::new()?;
    rooms.edit("alice", "light", None, &kind("light"))?;
    let server = rooms.server.clone();
    rooms.origin.set(move || {
        ends(move || {
            server.set(&room("green"))?;
            server.settle();
            Ok(())
        });
    });
    let undone = rooms.undo("alice", "light");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    rooms.settled()?;
    anyhow::ensure!(rooms.settings_of("light").is_empty());
    anyhow::ensure!(rooms.settings_of("heat").len() == 3);
    Ok(())
}

pub fn a_row_on_its_way_to_a_partition_counts() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "cool", None, &kind("cool"))?;
    let (free, _services) = keep_red_busy(&rooms)?;
    // It is written and not there yet.
    let ctx = rooms.command("bob", "trace", None)?;
    PendingWrites::capture(|| ctx.emit_set(&trace("cool")))
        .0
        .map_err(command_error)?;
    anyhow::ensure!(rooms.row::<UndoTrace>("red", "t").is_none());
    let undone = rooms_undo_without_waiting(&rooms, "cool");
    anyhow::ensure!(is_dependent(&undone), "{undone:?}");
    let _ = free.send(());
    drop(ctx);
    rooms.settled()?;

    // It is deleted and still there.
    let rooms = Rooms::new()?;
    rooms.edit("alice", "cool", None, &kind("cool"))?;
    rooms.edit("bob", "trace", None, &trace("cool"))?;
    let (free, _services) = keep_red_busy(&rooms)?;
    let ctx = rooms.command("bob", "erase", None)?;
    PendingWrites::capture(|| ctx.emit_del(&trace("cool")))
        .0
        .map_err(command_error)?;
    anyhow::ensure!(rooms.row::<UndoTrace>("red", "t").is_some());
    let undone = rooms_undo_without_waiting(&rooms, "cool");
    let _ = free.send(());
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    drop(ctx);
    rooms.settled()?;
    anyhow::ensure!(!rooms.has_kind("cool") && rooms.settings_of("cool").is_empty());
    Ok(())
}

fn rooms_undo_without_waiting(rooms: &Rooms, tx: &str) -> Result<usize, String> {
    let ctx = rooms
        .command("alice", &format!("undo-{tx}"), None)
        .map_err(|error| error.to_string())?;
    UndoTransaction {
        transaction_id: tx.into(),
    }
    .execute(ctx)
    .map(|result| result.events_applied)
    .map_err(|error| error.message)
}

pub fn an_undo_of_a_deletion_names_what_it_cannot_bring_back() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "older", Some("blue"), &note("n", "blue", "hello"))?;
    rooms.set_value("bob", "his", "red", 5)?;
    let his = rooms.setting("red")?;
    let undo = |rooms: &Rooms, tx: &str| -> anyhow::Result<Vec<String>> {
        let undone = UndoTransaction {
            transaction_id: tx.into(),
        }
        .execute(rooms.command("alice", &format!("undo-{tx}"), None)?)
        .map_err(command_error)?;
        Ok(undone.lost.iter().map(|row| row.id.to_string()).collect())
    };
    let delete = |rooms: &Rooms, tx: &str, row: &dyn Fn(&CommandContext) -> anyhow::Result<()>| {
        let ctx = rooms.command("alice", tx, None)?;
        row(&ctx)?;
        // An undo that comes at once knows of it too.
        drop(ctx);
        anyhow::Ok(())
    };
    delete(&rooms, "drop", &|ctx| {
        ctx.emit_del(&kind("heat")).map_err(command_error)
    })?;
    // His value is gone. Nobody had touched the setting of the blue room.
    let lost = undo(&rooms, "drop")?;
    anyhow::ensure!(lost == [his.id.to_string()], "{lost:?}");
    rooms.settled()?;
    anyhow::ensure!(rooms.setting("red")?.value.is_none());

    // All of it is as it was made now, so nothing is lost. What went with
    // another kind is not lost with this one.
    rooms.edit("bob", "light", None, &kind("light"))?;
    let set = UndoSetting {
        value: Some(5),
        ..rooms.setting_of("light", "red")?
    };
    rooms.edit("bob", "bright", Some("red"), &set)?;
    delete(&rooms, "drop-2", &|ctx| {
        ctx.emit_del(&kind("heat")).map_err(command_error)
    })?;
    rooms.server.del(&kind("light"))?;
    let lost = undo(&rooms, "drop-2")?;
    anyhow::ensure!(lost.is_empty(), "{lost:?}");
    rooms.settled()?;

    // A row that nothing makes again is lost, whoever wrote it.
    rooms.edit("bob", "trace", None, &trace("heat"))?;
    delete(&rooms, "drop-3", &|ctx| {
        ctx.emit_del(&kind("heat")).map_err(command_error)
    })?;
    let ids = ["drop-3".into(), "older".into()];
    let undone = UndoTransactions {
        transaction_ids: ids.to_vec(),
    }
    .execute(rooms.command("alice", "range", None)?)
    .map_err(command_error)?;
    anyhow::ensure!(undone.transactions_undone == 2);
    let lost: Vec<_> = undone.lost.iter().map(|row| &*row.id).collect();
    anyhow::ensure!(lost == ["t"], "{lost:?}");
    rooms.settled()?;

    // A room takes its settings with it.
    rooms.set_value("bob", "his-2", "red", 6)?;
    let red = room("red");
    delete(&rooms, "close", &|ctx| {
        ctx.emit_del(&red).map_err(command_error)
    })?;
    let lost = undo(&rooms, "close")?;
    anyhow::ensure!(lost == [his.id.to_string()], "{lost:?}");
    Ok(())
}

pub fn an_edit_from_before_a_type_grew_fields_is_undone() -> anyhow::Result<()> {
    for in_one in [false, true] {
        let rooms = Rooms::new()?;
        rooms.is_older.store(true, Ordering::SeqCst);
        rooms.set_value("alice", "one", "red", 1)?;
        rooms.set_value("alice", "two", "red", 2)?;
        // The new version makes a value for the fields that no record has, and
        // makes another each time that it reads one.
        let rooms = rooms.restart()?;
        anyhow::ensure!(rooms.setting("red")?.value == Some(2));
        if in_one {
            let undone = rooms.undo_range("alice", &["two", "one"]);
            anyhow::ensure!(undone.is_ok(), "{undone:?}");
        } else {
            rooms.undo_one_by_one("alice")?;
        }
        anyhow::ensure!(rooms.setting("red")?.value.is_none());
    }
    Ok(())
}

pub fn a_row_that_somebody_made_does_not_go_with_a_creation() -> anyhow::Result<()> {
    // Under the id of the row that is made for a kind, before there is one,
    // and under an id of its own.
    let made = myko::relationship::ensure_for_id(
        UndoSetting::ENTITY_NAME_STATIC,
        &["light".into(), "red".into()],
    );
    for (id, comes_first) in [(made, true), ("his".into(), false)] {
        let rooms = Rooms::new()?;
        let his = UndoSetting {
            id: id.clone().into(),
            kind_id: "light".into(),
            ..rooms.setting("red")?
        };
        if comes_first {
            rooms.edit("bob", "his", Some("red"), &his)?;
        }
        rooms.edit("alice", "light", None, &kind("light"))?;
        if !comes_first {
            rooms.edit("bob", "his", Some("red"), &his)?;
        }
        let undone = rooms.undo("alice", "light");
        anyhow::ensure!(is_dependent(&undone), "{undone:?}");
        anyhow::ensure!(rooms.row::<UndoSetting>("red", &id).is_some());
    }
    Ok(())
}

pub fn an_edit_that_began_before_a_creation_is_not_undone_with_it() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    // It is listed beneath the creation, and changed what that made.
    let ctx = rooms.command("alice", "long", None)?;
    ctx.emit_set(&note("n", "red", "hers"))
        .map_err(command_error)?;
    rooms.edit("alice", "light", None, &kind("light"))?;
    ctx.emit_set(&UndoSetting {
        value: Some(3),
        ..rooms.setting_of("light", "red")?
    })
    .map_err(command_error)?;
    drop(ctx);
    rooms.settled()?;
    let listed: Vec<_> = rooms
        .list("alice")?
        .entries
        .iter()
        .map(|entry| {
            (
                entry.transaction_id.to_string(),
                entry.blocked_reason.is_some(),
            )
        })
        .collect();
    anyhow::ensure!(
        listed == [("light".into(), true), ("long".into(), false)],
        "{listed:?}"
    );
    let undone = rooms.undo("alice", "light");
    anyhow::ensure!(is_dependent(&undone), "{undone:?}");
    let undone = rooms.undo_range("alice", &["light", "long"]);
    anyhow::ensure!(undone.is_ok(), "{undone:?}");
    rooms.settled()?;
    anyhow::ensure!(!rooms.has_kind("light") && rooms.settings_of("light").is_empty());
    Ok(())
}

pub fn a_value_that_no_edit_left_is_not_undone() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.set_value("alice", "warmer", "red", 7)?;
    let other = UndoSetting {
        value: Some(8),
        ..rooms.setting("red")?
    };
    let red = rooms
        .server
        .partition(&key("red"))
        .ok_or_else(|| anyhow::anyhow!("red is not open"))?;
    red.registry
        .get_or_create(UndoSetting::ENTITY_NAME_STATIC)
        .insert(other.id.0.clone(), Arc::new(other.clone()));
    let undone = rooms.undo("alice", "warmer");
    anyhow::ensure!(
        matches!(&undone, Err(why) if why.contains("no recorded edit")),
        "{undone:?}"
    );
    anyhow::ensure!(rooms.setting("red")? == other);
    Ok(())
}

pub fn rows_that_nothing_stores_go_with_a_creation() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "light", None, &kind("light"))?;
    let is_light = |gauge: &UndoGauge| gauge.kind_id.0.as_ref() == "light";
    let gauges = |rooms: &Rooms| -> Vec<UndoGauge> {
        rooms
            .server
            .partitioned_snapshot(UndoGauge::ENTITY_NAME_STATIC)
            .into_iter()
            .flat_map(|(_, rows)| rows)
            .filter_map(|row| row.as_any().downcast_ref::<UndoGauge>().cloned())
            .filter(is_light)
            .collect()
    };
    let made = gauges(&rooms);
    anyhow::ensure!(made.len() == 2, "{made:?}");
    for gauge in made {
        rooms.server.set(&UndoGauge { level: 3, ..gauge })?;
    }
    rooms.server.set(&UndoGlance {
        id: "bob".into(),
        kind_id: "light".into(),
    })?;
    let is_looked_at = |rooms: &Rooms| {
        rooms
            .server
            .entity_snapshot::<UndoGlance>(&"bob".into())
            .is_some()
    };
    anyhow::ensure!(is_looked_at(&rooms));
    rooms.settled()?;
    rooms.undo_one_by_one("alice")?;
    rooms.settled()?;
    anyhow::ensure!(!rooms.has_kind("light") && gauges(&rooms).is_empty());
    anyhow::ensure!(!is_looked_at(&rooms));
    Ok(())
}

pub fn a_deletion_that_takes_a_row_that_nothing_stores_is_undone() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.server.set(&UndoGlance {
        id: "bob".into(),
        kind_id: "heat".into(),
    })?;
    rooms
        .command("alice", "drop", None)?
        .emit_del(&kind("heat"))
        .map_err(command_error)?;
    rooms.settled()?;
    anyhow::ensure!(!rooms.has_kind("heat"));
    anyhow::ensure!(rooms.list("alice")?.entries.len() == 1);
    rooms.undo_one_by_one("alice")?;
    anyhow::ensure!(rooms.has_kind("heat"));
    Ok(())
}

pub fn an_undo_of_a_deletion_waits_for_what_goes_with_it() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.set_value("bob", "his", "red", 5)?;
    let (free, _services) = keep_red_busy(&rooms)?;
    let ctx = rooms.command("alice", "drop", None)?;
    PendingWrites::capture(|| ctx.emit_del(&kind("heat")))
        .0
        .map_err(command_error)?;
    drop(ctx);
    // The red room has not heard of it yet.
    anyhow::ensure!(rooms.setting("red")?.value == Some(5));
    let undo = rooms.command("alice", "undo", None)?;
    let undone = std::thread::spawn(move || {
        UndoTransaction {
            transaction_id: "drop".into(),
        }
        .execute(undo)
        .map_err(command_error)
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    let _ = free.send(());
    let undone = undone
        .join()
        .map_err(|_| anyhow::anyhow!("the undo panicked"))??;
    anyhow::ensure!(undone.lost.len() == 1, "{:?}", undone.lost);
    Ok(())
}

pub fn an_undo_asks_the_history_as_often_for_many_rows_as_for_one() -> anyhow::Result<()> {
    // How often an undo and then a list and a range ask, for `count` deleted
    // kinds that each took a trace and an edited setting with it.
    let asked = |count: usize| -> anyhow::Result<[usize; 3]> {
        let rooms = Rooms::new()?;
        let kinds: Vec<_> = (0..count).map(|at| kind(&format!("k{at}"))).collect();
        for kind in &kinds {
            rooms.server.set(kind)?;
            rooms.server.set(&UndoTrace {
                id: kind.id.0.clone().into(),
                ..trace(&kind.id.0)
            })?;
        }
        rooms.settled()?;
        let edit = rooms.command("bob", "his", Some("red"))?;
        let settings = rooms
            .server
            .partitioned_snapshot(UndoSetting::ENTITY_NAME_STATIC);
        for setting in settings
            .iter()
            .filter(|(room, _)| *room == key("red"))
            .flat_map(|(_, rows)| rows)
            .filter_map(|row| row.as_any().downcast_ref::<UndoSetting>())
            .filter(|setting| setting.kind_id.0.as_ref() != "heat")
        {
            edit.emit_set(&UndoSetting {
                value: Some(5),
                ..setting.clone()
            })
            .map_err(command_error)?;
        }
        drop(edit);
        rooms.settled()?;
        let wipe = |tx: &str| -> anyhow::Result<()> {
            let ctx = rooms.command("alice", tx, None)?;
            for kind in &kinds {
                ctx.emit_del(kind).map_err(command_error)?;
            }
            drop(ctx);
            rooms.settled()
        };
        let since = |before: usize| rooms.asked.load(Ordering::SeqCst).saturating_sub(before);
        let now = || rooms.asked.load(Ordering::SeqCst);

        wipe("wipe")?;
        let before = now();
        let undone = UndoTransaction {
            transaction_id: "wipe".into(),
        }
        .execute(rooms.command("alice", "undo", None)?)
        .map_err(command_error)?;
        let undo = since(before);
        // Every trace, and every setting that had his value.
        let lost = count.saturating_mul(2);
        anyhow::ensure!(undone.lost.len() == lost, "{}", undone.lost.len());
        rooms.settled()?;

        // Two more, one for each half of the kinds, and one that makes some.
        for (at, kind) in kinds.iter().enumerate() {
            let tx = if at % 2 == 0 { "even" } else { "odd" };
            rooms
                .command("alice", tx, None)?
                .emit_del(kind)
                .map_err(command_error)?;
        }
        let made = rooms.command("alice", "made", None)?;
        for at in 0..count {
            made.emit_set(&kind(&format!("m{at}")))
                .map_err(command_error)?;
        }
        drop(made);
        rooms.settled()?;
        let before = now();
        let entries = rooms.list("alice")?.entries;
        let listing = since(before);
        anyhow::ensure!(entries.iter().all(|entry| entry.blocked_reason.is_none()));
        let ids: Vec<_> = entries.iter().map(|entry| &*entry.transaction_id).collect();
        let before = now();
        let undone = rooms.undo_range("alice", &ids);
        anyhow::ensure!(undone.is_ok(), "{undone:?}");
        Ok([undo, listing, since(before)])
    };
    let one = asked(1)?;
    let many = asked(200)?;
    anyhow::ensure!(one == many, "{one:?} for one, {many:?} for 200");
    // Each type that goes with a kind once: its settings, its traces and what
    // is under a setting. Then whose the rows are that went, and whose the
    // rows are that go now.
    anyhow::ensure!(many.iter().all(|asked| *asked <= 5), "{many:?}");
    Ok(())
}

pub fn a_row_of_another_node_that_comes_while_an_undo_reads_stays() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let scene = UndoScene {
        id: "new".into(),
        name: "new".into(),
    };
    rooms.edit("alice", "make", None, &scene)?;
    let theirs = UndoNode {
        id: "theirs".into(),
        scene_id: "new".into(),
        name: "theirs".into(),
    };
    let peers = rooms.server.peer_rows();
    let event = MEvent::from_item(&theirs, MEventType::SET, "peer");
    let (shown, is_shown) = std::sync::mpsc::channel();
    rooms.read.set(move || {
        let _ = shown.send(ends(move || {
            let shown = peers.show(&[event], |_, _| false)?;
            anyhow::ensure!(shown.shown == 1, "{shown:?}");
            Ok(())
        }));
    });
    let undone = rooms.undo("alice", "make");
    anyhow::ensure!(is_shown.recv_timeout(LIMIT)?, "the row did not come");
    anyhow::ensure!(
        matches!(&undone, Err(why) if why.contains("newer dependent UndoNode:theirs")),
        "{undone:?}"
    );
    let left = rooms.server.entity_snapshot::<UndoNode>(&theirs.id);
    anyhow::ensure!(left.is_some_and(|left| *left == theirs));
    Ok(())
}

pub fn a_deletion_in_a_range_loses_only_what_went_with_it() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let note = |id: &str, room: &str| note(id, room, id);
    // His notes closed with the room, and one that he removed before did not.
    rooms.edit("bob", "green", None, &room("green"))?;
    rooms.edit("bob", "n1", Some("green"), &note("n1", "green"))?;
    rooms.edit("bob", "n2", Some("green"), &note("n2", "green"))?;
    rooms.edit("bob", "n3", Some("blue"), &note("n3", "blue"))?;
    rooms.edit("bob", "n5", Some("blue"), &note("n5", "blue"))?;
    rooms.edit("bob", "t", None, &trace("heat"))?;
    rooms.server.del(&note("n2", "green"))?;
    rooms.settled()?;
    let delete = |tx: &str, row: &UndoRoom| -> anyhow::Result<()> {
        let ctx = rooms.command("alice", tx, None)?;
        ctx.emit_del(row).map_err(command_error)?;
        drop(ctx);
        rooms.settled()
    };
    delete("close-green", &room("green"))?;
    // It went after that room and with the other one.
    rooms.edit("bob", "n4", Some("blue"), &note("n4", "blue"))?;
    // This one went between the two, with neither.
    rooms.server.del(&note("n5", "blue"))?;
    rooms.settled()?;
    delete("close-blue", &room("blue"))?;
    rooms
        .command("alice", "drop", None)?
        .emit_del(&kind("heat"))
        .map_err(command_error)?;
    rooms.settled()?;
    let lost = |ids: &[&str], tx: &str| -> anyhow::Result<Vec<String>> {
        let undone = UndoTransactions {
            transaction_ids: ids.iter().map(|id| Arc::from(*id)).collect(),
        }
        .execute(rooms.command("alice", tx, None)?)
        .map_err(command_error)?;
        rooms.settled()?;
        let mut lost: Vec<_> = undone.lost.iter().map(|row| row.id.to_string()).collect();
        lost.sort();
        Ok(lost)
    };
    let all = lost(&["drop", "close-blue", "close-green"], "range")?;
    anyhow::ensure!(all == ["n1", "n3", "n4", "t"], "{all:?}");
    Ok(())
}

pub fn a_room_that_a_person_wrote_in_is_not_closed_by_an_undo() -> anyhow::Result<()> {
    for restarts in [false, true] {
        let mut rooms = Rooms::new()?;
        rooms.edit("alice", "open", None, &room("green"))?;
        rooms.edit("bob", "his", Some("green"), &note("n", "green", "his"))?;
        // The server wrote it again, and it is still his.
        rooms.server.set(&note("n", "green", "tidied"))?;
        rooms.settled()?;
        if restarts {
            rooms = rooms.restart()?;
        }
        let blocked = |rooms: &Rooms| -> anyhow::Result<Option<String>> {
            let entries = rooms.list("alice")?.entries;
            let entry = entries
                .iter()
                .find(|entry| &*entry.transaction_id == "open");
            let entry = entry.ok_or_else(|| anyhow::anyhow!("no entry"))?;
            Ok(entry.blocked_reason.clone())
        };
        let undone = rooms.undo("alice", "open");
        anyhow::ensure!(
            matches!(&undone, Err(why) if why.contains("newer dependent UndoNote:n")),
            "{undone:?}"
        );
        anyhow::ensure!(is_dependent(&Err(blocked(&rooms)?.unwrap_or_default())));
        anyhow::ensure!(rooms.row::<UndoNote>("green", "n").is_some());

        // Hers is in the way of the creation alone, and goes in one with it.
        rooms
            .command("bob", "erase", Some("green"))?
            .emit_del(&note("n", "green", "tidied"))
            .map_err(command_error)?;
        rooms.settled()?;
        rooms.edit("alice", "hers", Some("green"), &note("m", "green", "hers"))?;
        let undone = rooms.undo("alice", "open");
        anyhow::ensure!(is_dependent(&undone), "{undone:?}");
        if restarts {
            rooms = rooms.restart()?;
        }
        let undone = rooms.undo_range("alice", &["hers", "open"]);
        anyhow::ensure!(undone == Ok(2), "{undone:?}");
        anyhow::ensure!(rooms.server.partition(&key("green")).is_none());
    }
    Ok(())
}

pub fn a_room_that_only_the_server_wrote_in_goes_with_its_creation() -> anyhow::Result<()> {
    for restarts in [false, true] {
        let mut rooms = Rooms::new()?;
        rooms.edit("alice", "open", None, &room("green"))?;
        // His note of the same name was undone, and another in an older room
        // went with that.
        rooms.edit("bob", "his", Some("green"), &note("n", "green", "his"))?;
        let undone = rooms.undo("bob", "his");
        anyhow::ensure!(undone == Ok(1), "{undone:?}");
        rooms.edit("bob", "his-m", Some("green"), &note("m", "green", "his"))?;
        rooms.server.del(&room("green"))?;
        rooms.settled()?;
        rooms.edit("alice", "open-2", None, &room("green"))?;
        for id in ["n", "m"] {
            for title in ["made", "made again"] {
                let title = format!("{id} {title}");
                rooms.server.set(&note(id, "green", &title))?;
                rooms.settled()?;
            }
        }
        if restarts {
            rooms = rooms.restart()?;
        }
        let entries = rooms.list("alice")?.entries;
        let newest = entries.first().map(|entry| &entry.blocked_reason);
        anyhow::ensure!(newest == Some(&None), "{newest:?}");
        let undone = rooms.undo("alice", "open-2");
        anyhow::ensure!(undone == Ok(1), "{undone:?}");
        anyhow::ensure!(rooms.server.partition(&key("green")).is_none());
    }
    Ok(())
}

pub fn what_a_person_writes_in_a_room_while_its_undo_reads_is_kept() -> anyhow::Result<()> {
    // Over a row of the server that was read, and beside it.
    for id in ["made", "his"] {
        let rooms = Rooms::new()?;
        rooms.edit("alice", "open", None, &room("green"))?;
        rooms.server.set(&note("made", "green", "made"))?;
        rooms.settled()?;
        let (server, id) = (rooms.server.clone(), id.to_owned());
        let row = note(&id, "green", "his");
        rooms.writers.set(move || {
            ends(move || {
                command_on(&server, "bob", "bob", Some("green"))?
                    .emit_set(&row)
                    .map_err(command_error)
            });
        });
        let undone = rooms.undo("alice", "open");
        anyhow::ensure!(is_dependent(&undone), "{id}: {undone:?}");
        let title = rooms.row::<UndoNote>("green", &id).map(|note| note.title);
        anyhow::ensure!(title.as_deref() == Some("his"), "{id}: {title:?}");
    }
    Ok(())
}

pub fn a_write_in_a_room_that_an_undo_is_closing_is_refused() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    // Without a kind, nothing is made in the room, so it holds no row.
    rooms.server.del(&kind("heat"))?;
    rooms.settled()?;
    let checked = Moment::default();
    if let Ok(mut all) = CHECKED.lock() {
        all.insert(rooms.server.host_id, checked.clone());
    }
    let ctx = rooms.command("alice", "open", None)?;
    ctx.emit_set(&room("green")).map_err(command_error)?;
    ctx.emit_set(&note("hers", "red", "hers"))
        .map_err(command_error)?;
    drop(ctx);
    rooms.settled()?;
    let his = command_on(&rooms.server, "bob", "bob", Some("green"))?;
    let edit = Arc::new(Mutex::new(None));
    let started = edit.clone();
    // The undo has looked who wrote there, and writes next.
    checked.set(move || {
        let edit = std::thread::spawn(move || {
            his.emit_set(&note("his", "green", "his"))
                .map_err(command_error)
        });
        std::thread::sleep(std::time::Duration::from_millis(30));
        if let Ok(mut started) = started.lock() {
            *started = Some(edit);
        }
    });
    let undone = rooms.undo("alice", "open");
    anyhow::ensure!(undone == Ok(2), "{undone:?}");
    let edit = edit.lock().ok().and_then(|mut edit| edit.take());
    let edited = edit
        .ok_or_else(|| anyhow::anyhow!("no edit was made"))?
        .join()
        .map_err(|_| anyhow::anyhow!("the edit panicked"))?;
    anyhow::ensure!(edited.is_err(), "it was told that its note is there");
    Ok(())
}

pub fn a_removal_of_what_a_creation_made_is_a_later_change() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.server.set(&kind("light"))?;
    rooms.settled()?;
    let made = rooms.setting_of("light", "red")?;
    // The server took the kind away, and its settings with it. Then alice
    // wrote one herself.
    rooms.server.del(&kind("light"))?;
    rooms.settled()?;
    rooms.edit("alice", "hers", Some("red"), &made)?;
    let stands = |among: &[&str]| -> anyhow::Result<Vec<myko::server::Stands>> {
        let parents = [
            (UndoKind::ENTITY_NAME_STATIC, "light"),
            (UndoRoom::ENTITY_NAME_STATIC, "red"),
        ];
        let row = EnsuredRow {
            key: HistoryEntityKey::new(UndoSetting::ENTITY_NAME_STATIC, made.id.0.clone()),
            parents: parents
                .iter()
                .map(|(kind, id)| HistoryEntityKey::new(*kind, *id))
                .collect(),
            until: i64::MAX,
        };
        let among: Vec<Arc<str>> = among.iter().map(|tx| Arc::from(*tx)).collect();
        let lives = rooms.store.history().lives(&[row], &among);
        let lives = lives.map_err(anyhow::Error::msg)?;
        Ok(lives.iter().map(|life| life.without(&among)).collect())
    };
    // Without her write the row was gone, so no write of the server made it.
    let found = stands(&["hers"])?;
    anyhow::ensure!(found == [myko::server::Stands::Nothing], "{found:?}");
    let found = stands(&[])?;
    anyhow::ensure!(found == [myko::server::Stands::Person], "{found:?}");

    // One that somebody removed after the creation is not there to go.
    let rooms = Rooms::new()?;
    rooms.edit("alice", "light", None, &kind("light"))?;
    let made = rooms.setting_of("light", "red")?;
    rooms
        .command("bob", "erase", Some("red"))?
        .emit_del(&made)
        .map_err(command_error)?;
    rooms.settled()?;
    let undone = rooms.undo("alice", "light");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    rooms.settled()?;
    anyhow::ensure!(rooms.settings_of("light").is_empty());
    Ok(())
}

/// The next write of the row `id` is refused.
fn refuse(rooms: &Rooms, id: &str) {
    if let Ok(mut refuses) = rooms.refuses.lock() {
        *refuses = Some(id.into());
    }
}

/// A store that takes a group of writes as one takes all of an undo in a room
/// or none. Another one can take some. Memory has what the store has, and the
/// refusal names it.
pub fn an_undo_that_the_store_takes_in_part_says_so() -> anyhow::Result<()> {
    const NOTES: [&str; 3] = ["a", "b", "c"];
    let left = |rooms: &Rooms| {
        let mut left = NOTES.to_vec();
        left.retain(|id| rooms.row::<UndoNote>("red", id).is_some());
        left
    };
    for is_rowwise in [false, true] {
        for refused in NOTES {
            let rooms = Rooms::new()?;
            rooms.is_rowwise.store(is_rowwise, Ordering::SeqCst);
            let takes_groups = rooms.backend.operations().is_some();
            let ctx = rooms.command("alice", "three", Some("red"))?;
            for id in NOTES {
                ctx.emit_set(&note(id, "red", id)).map_err(command_error)?;
            }
            drop(ctx);
            rooms.settled()?;
            refuse(&rooms, refused);
            let why = match rooms.undo("alice", "three") {
                Err(why) => why,
                Ok(undone) => anyhow::bail!("{refused} was refused, and {undone} undone"),
            };
            rooms.settled()?;
            let in_memory = left(&rooms);
            anyhow::ensure!(in_memory.contains(&refused));
            anyhow::ensure!(!takes_groups || in_memory == NOTES, "{in_memory:?}");
            for id in NOTES {
                let is_named = why.contains(&format!("UndoNote:{id}"));
                anyhow::ensure!(is_named != in_memory.contains(&id), "{in_memory:?}: {why}");
            }
            let rooms = rooms.restart()?;
            anyhow::ensure!(
                left(&rooms) == in_memory,
                "{:?} {in_memory:?}",
                left(&rooms)
            );
            if takes_groups {
                let undone = rooms.undo("alice", "three");
                anyhow::ensure!(undone == Ok(3), "{undone:?}");
            }
        }
    }
    Ok(())
}

/// The rows in rooms have their place when the shared one is refused.
pub fn what_an_undo_wrote_before_a_refusal_is_in_memory_too() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.everywhere("alice", "all", 5)?;
    refuse(&rooms, "desk");
    let undone = rooms.undo("alice", "all");
    rooms.settled()?;
    let is_named =
        |why: &String| why.contains("is stored: UndoSetting:") && !why.contains("UndoDesk:desk");
    anyhow::ensure!(undone.as_ref().is_err_and(is_named), "{undone:?}");
    let values = |rooms: &Rooms| -> anyhow::Result<_> {
        Ok([rooms.setting("red")?.value, rooms.setting("blue")?.value])
    };
    let in_memory = values(&rooms)?;
    anyhow::ensure!(in_memory == [None, None], "{in_memory:?}");
    let rooms = rooms.restart()?;
    anyhow::ensure!(values(&rooms)? == in_memory);
    let desk = rooms.server.entity_snapshot::<UndoDesk>(&"desk".into());
    anyhow::ensure!(desk.is_some());
    Ok(())
}

/// The propagation of a room panics.
#[allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "this is what the test is about"
)]
fn crash(rooms: &Rooms, room: &str) -> anyhow::Result<()> {
    let room = rooms.server.partition(&key(room));
    let room = room.ok_or_else(|| anyhow::anyhow!("the room is not open"))?;
    room.domain()
        .hand_off(|| panic!("a crash that a test wants"));
    room.domain().flush();
    anyhow::ensure!(room.domain().failure().is_some());
    Ok(())
}

fn until(mut is_so: impl FnMut() -> bool) -> anyhow::Result<()> {
    let began = std::time::Instant::now();
    while !is_so() {
        anyhow::ensure!(began.elapsed() < LIMIT, "it did not come");
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

fn runs(rooms: &Rooms, room: &str) -> bool {
    let room = rooms.server.partition(&key(room));
    room.is_some_and(|room| room.domain().failure().is_none())
}

/// A room that is built again after a crash has what was remembered of it.
pub fn a_row_that_an_undo_took_out_of_a_room_stays_out_after_a_crash() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "hello"))?;
    rooms.edit("alice", "keep", Some("blue"), &note("k", "blue", "kept"))?;
    rooms.edit("alice", "carry", None, &note("n", "blue", "hello"))?;
    let undone = rooms.undo("alice", "carry");
    anyhow::ensure!(undone == Ok(1), "{undone:?}");
    crash(&rooms, "blue")?;
    until(|| runs(&rooms, "blue"))?;
    anyhow::ensure!(rooms.row::<UndoNote>("blue", "k").is_some());
    anyhow::ensure!(rooms.row::<UndoNote>("blue", "n").is_none());
    anyhow::ensure!(rooms.row::<UndoNote>("red", "n").is_some());
    Ok(())
}

pub fn an_undo_in_a_room_that_failed_is_refused() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "hello"))?;
    // It is built again after each crash, until it had too many.
    let is_over = || {
        let room = rooms.server.partition_recovery(&key("red"));
        room.is_some_and(|recovery| recovery.exhausted)
    };
    until(|| {
        if !is_over() && runs(&rooms, "red") {
            drop(crash(&rooms, "red"));
        }
        is_over()
    })?;
    let undone = rooms.undo("alice", "write");
    let says_so = |why: &String| why.contains("partition red failed");
    anyhow::ensure!(undone.as_ref().is_err_and(says_so), "{undone:?}");
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.row::<UndoNote>("red", "n").is_some());
    Ok(())
}

pub fn a_history_that_begins_while_an_undo_reads_counts() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "hello"))?;
    let server = rooms.server.clone();
    rooms.read.set(move || {
        ends(move || {
            let begins = myko::entities::undo::begin_undo_history(&server, "later");
            anyhow::ensure!(begins == Ok(true), "{begins:?}");
            Ok(())
        });
    });
    let undone = rooms.undo("alice", "write");
    anyhow::ensure!(undone.is_err(), "{undone:?}");
    anyhow::ensure!(rooms.row::<UndoNote>("red", "n").is_some());
    Ok(())
}

/// Nothing is left of the transaction, so only the receipt says that it was
/// undone.
pub fn a_transaction_that_left_nothing_is_undone_once() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let ctx = rooms.command("alice", "blink", Some("red"))?;
    ctx.emit_set(&note("n", "red", "hello"))
        .map_err(command_error)?;
    ctx.emit_del(&note("n", "red", "hello"))
        .map_err(command_error)?;
    drop(ctx);
    rooms.settled()?;
    let (server, first) = (rooms.server.clone(), Arc::<Mutex<Option<bool>>>::default());
    let tell = Arc::clone(&first);
    rooms.read.set(move || {
        let is_undone = ends(move || {
            let transaction_id = "blink".into();
            let ctx = command_on(&server, "alice", "undo-first", None)?;
            let undone = UndoTransaction { transaction_id }
                .execute(ctx)
                .map_err(command_error)?;
            anyhow::ensure!(undone.events_applied == 0);
            Ok(())
        });
        if let Ok(mut first) = tell.lock() {
            *first = Some(is_undone);
        }
    });
    let undone = rooms.undo("alice", "blink");
    anyhow::ensure!(first.lock().is_ok_and(|first| *first == Some(true)));
    anyhow::ensure!(undone.is_err(), "{undone:?}");
    Ok(())
}

/// The rows of a room that is not open wait for it, and land in the moment in
/// which an undo opens it. It puts a note back elsewhere, so it lets no row
/// arrive but those.
pub fn an_undo_opens_a_room_that_rows_wait_for() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("bob", "write", Some("red"), &note("n", "red", "hello"))?;
    rooms.set_value("bob", "warmer", "red", 7)?;
    rooms.edit("alice", "other", Some("blue"), &note("k", "blue", "kept"))?;
    let ctx = rooms.command("alice", "close", None)?;
    ctx.emit_del(&note("k", "blue", "kept"))
        .map_err(command_error)?;
    ctx.emit_del(&room("red")).map_err(command_error)?;
    drop(ctx);
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.server.partition(&key("red")).is_none());
    let (server, undone) = (rooms.server.clone(), Arc::<Mutex<usize>>::default());
    let tell = Arc::clone(&undone);
    let is_over = ends(move || {
        let transaction_id = "close".into();
        let result = UndoTransaction { transaction_id }
            .execute(command_on(&server, "alice", "undo-close", None)?)
            .map_err(command_error)?;
        if let Ok(mut undone) = tell.lock() {
            *undone = result.events_applied;
        }
        Ok(())
    });
    anyhow::ensure!(is_over, "the undo did not end");
    anyhow::ensure!(undone.lock().is_ok_and(|undone| *undone > 0));
    rooms.settled()?;
    let is_back = |rooms: &Rooms| {
        let title = rooms.row::<UndoNote>("red", "n").map(|note| note.title);
        title.as_deref() == Some("hello")
            && rooms.row::<UndoNote>("blue", "k").is_some()
            && rooms.setting("red").is_ok_and(|row| row.value == Some(7))
    };
    anyhow::ensure!(is_back(&rooms));
    anyhow::ensure!(is_back(&rooms.restart()?));
    Ok(())
}
