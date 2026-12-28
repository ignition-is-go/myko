//! The one rule of an undo: what goes with it is the work that it undoes or
//! the server's alone, and what it leaves still has what it stands on.
//!
//! Each case that must be refused stands beside one that must be allowed.
use super::*;

mod item {
    use super::UndoRoomId;
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoItem {
        #[myko_partition_key]
        pub room_id: UndoRoomId,
        pub name: String,
    }
}
pub use item::*;

mod pin {
    use super::{UndoItem, UndoItemId, UndoRoomId};
    use myko::prelude::*;
    /// An edge between two items of one room.
    #[myko_item(undoable)]
    pub struct UndoPin {
        #[myko_partition_key]
        pub room_id: UndoRoomId,
        pub from_id: UndoItemId,
        pub to_id: UndoItemId,
    }
    #[myko_edge]
    impl GraphEdge for UndoPin {
        type Ends = Directed<ConcreteEndpoint<UndoItem>, ConcreteEndpoint<UndoItem>>;
        fn ends(&self) -> (UndoItemId, UndoItemId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
pub use pin::*;

mod remark {
    use super::{UndoRoomId, UndoSetting, setting::UndoSettingId};
    use myko::prelude::*;
    /// What somebody says of a setting, which the server made.
    #[myko_item(undoable)]
    pub struct UndoRemark {
        #[myko_partition_key]
        pub room_id: UndoRoomId,
        #[belongs_to(UndoSetting)]
        pub setting_id: UndoSettingId,
    }
}
pub use remark::*;

mod piece {
    use super::UndoRoomId;
    use myko::prelude::*;
    #[myko_item(undoable)]
    pub struct UndoPiece {
        #[myko_partition_key]
        pub room_id: UndoRoomId,
    }
}
pub use piece::*;

mod set {
    use super::{UndoPieceId, UndoRoomId};
    use myko::prelude::*;
    /// It lists the pieces that are its own.
    #[myko_item(undoable)]
    pub struct UndoSet {
        #[myko_partition_key]
        pub room_id: UndoRoomId,
        #[owns_many(UndoPiece)]
        pub pieces: Vec<UndoPieceId>,
    }
}
pub use set::*;

mod label {
    use super::{UndoItem, UndoItemId, UndoRoomId};
    use myko::prelude::*;
    /// It belongs to an item, which can be in another room.
    #[myko_item(undoable)]
    pub struct UndoLabel {
        #[myko_partition_key]
        pub room_id: UndoRoomId,
        #[belongs_to(UndoItem)]
        pub item_id: UndoItemId,
    }
}
pub use label::*;

mod hint {
    use super::{UndoItemId, UndoRoomId};
    use myko::prelude::*;
    /// It refers to an item, which can be in another room.
    #[myko_item(undoable)]
    pub struct UndoHint {
        #[myko_partition_key]
        pub room_id: UndoRoomId,
        pub item_id: UndoItemId,
    }
}
pub use hint::*;
myko::submit! { myko::relationship::ReferenceRegistration {
    local_type: UndoHint::ENTITY_NAME_STATIC,
    extract_refs: |row| row.downcast_ref::<UndoHint>().map_or_else(Vec::new, |hint| {
        vec![EntityRef::new(UndoItem::ENTITY_NAME_STATIC, hint.item_id.0.clone())]
    }),
} }

fn item(id: &str, room: &str, name: &str) -> UndoItem {
    UndoItem {
        id: id.into(),
        room_id: room.into(),
        name: name.into(),
    }
}
fn pin(room: &str, at: &str) -> UndoPin {
    UndoPin {
        id: "pin".into(),
        room_id: room.into(),
        from_id: at.into(),
        to_id: at.into(),
    }
}
fn desk(room: &str) -> UndoDesk {
    UndoDesk {
        id: "desk".into(),
        room_id: room.into(),
    }
}

impl Rooms {
    fn delete<T: Eventable + serde::Serialize + Clone>(
        &self,
        user: &str,
        tx: &str,
        room: Option<&str>,
        row: &T,
    ) -> anyhow::Result<()> {
        self.command(user, tx, room)?
            .emit_del(row)
            .map_err(command_error)?;
        self.settled()
    }

    fn undone_range(&self, user: &str, ids: &[&str]) -> Result<Vec<String>, String> {
        let ctx = self
            .command(user, &format!("range-{}", uuid::Uuid::new_v4()), None)
            .map_err(|error| error.to_string())?;
        let undone = UndoTransactions {
            transaction_ids: ids.iter().map(|id| Arc::from(*id)).collect(),
        }
        .execute(ctx)
        .map_err(|error| error.message)?;
        self.server.settle();
        Ok(undone.lost.iter().map(|row| row.id.to_string()).collect())
    }

    /// The ids that an undo of `tx` says it could not bring back or keep.
    fn lost(&self, user: &str, tx: &str) -> Result<Vec<String>, String> {
        let ctx = self
            .command(user, &format!("undo-{tx}-{}", uuid::Uuid::new_v4()), None)
            .map_err(|error| error.to_string())?;
        let undo = UndoTransaction {
            transaction_id: tx.into(),
        };
        let undone = undo.execute(ctx).map_err(|error| error.message)?;
        self.server.settle();
        Ok(undone.lost.iter().map(|row| row.id.to_string()).collect())
    }

    fn count<T: Eventable>(&self, room: &str) -> usize {
        self.server
            .partition(&key(room))
            .and_then(|partition| partition.registry.get(T::ENTITY_NAME_STATIC))
            .map_or(0, |store| store.snapshot().len())
    }
}

/// The refusal names the row of another that would go.
fn names(result: &Result<Vec<String>, String>, row: &str) -> bool {
    matches!(result, Err(why) if why.contains(&format!("newer dependent {row}")))
}

/// Finding 1. Bob made an item, somebody pinned it, and Bob took the pin
/// off. A range over the unpinning and the item would write the pin back at
/// an item that the same undo removes, and no node starts on that.
pub fn a_range_does_not_bring_an_edge_back_to_a_row_that_it_removes() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("bob", "item", Some("red"), &item("i", "red", "his"))?;
    rooms.edit("alice", "pin", Some("red"), &pin("red", "i"))?;
    rooms.delete("bob", "unpin", Some("red"), &pin("red", "i"))?;
    let undone = rooms.undone_range("bob", &["unpin", "item"]);
    anyhow::ensure!(names(&undone, "UndoPin:pin"), "{undone:?}");
    anyhow::ensure!(rooms.count::<UndoItem>("red") == 1 && rooms.count::<UndoPin>("red") == 0);
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.count::<UndoItem>("red") == 1 && rooms.count::<UndoPin>("red") == 0);

    // The unpinning alone is undone, and the pin is at its item.
    let undone = rooms.undone_range("bob", &["unpin"]);
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    anyhow::ensure!(rooms.count::<UndoPin>("red") == 1);
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.count::<UndoItem>("red") == 1 && rooms.count::<UndoPin>("red") == 1);

    // All of it was his: the pin goes with the item.
    let rooms = Rooms::new()?;
    rooms.edit("bob", "item", Some("red"), &item("i", "red", "his"))?;
    rooms.edit("bob", "pin", Some("red"), &pin("red", "i"))?;
    rooms.delete("bob", "unpin", Some("red"), &pin("red", "i"))?;
    let undone = rooms.undone_range("bob", &["unpin", "pin", "item"]);
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.count::<UndoItem>("red") == 0 && rooms.count::<UndoPin>("red") == 0);
    Ok(())
}

/// Finding 2. Alice opened a room, Bob wrote an item in it, and Alice wrote
/// over his item. That her edit is undone too makes the item no less his.
pub fn a_range_over_an_edit_of_anothers_row_does_not_take_the_row() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "open", None, &room("green"))?;
    rooms.edit("bob", "his", Some("green"), &item("i", "green", "his"))?;
    rooms.edit("alice", "edit", Some("green"), &item("i", "green", "hers"))?;
    let undone = rooms.undone_range("alice", &["edit", "open"]);
    anyhow::ensure!(names(&undone, "UndoItem:i"), "{undone:?}");
    let kept = rooms.row::<UndoItem>("green", "i").map(|item| item.name);
    anyhow::ensure!(kept.as_deref() == Some("hers"), "{kept:?}");

    // Her own item, which she wrote over, goes with her room.
    rooms.edit("alice", "open-2", None, &room("white"))?;
    rooms.edit("alice", "hers", Some("white"), &item("j", "white", "one"))?;
    rooms.edit("alice", "edit-2", Some("white"), &item("j", "white", "two"))?;
    let undone = rooms.undone_range("alice", &["edit-2", "hers", "open-2"]);
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    anyhow::ensure!(rooms.server.partition(&key("white")).is_none());
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.server.partition(&key("white")).is_none());
    anyhow::ensure!(rooms.row::<UndoItem>("green", "i").is_some());
    Ok(())
}

/// Finding 3. A mark is in the room of its desk and does not name the room.
/// It is hidden when the room closes, as a row that names the room goes.
pub fn a_routed_row_of_another_keeps_its_room_open() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("alice", "open", None, &room("green"))?;
    rooms.server.set(&desk("green"))?;
    rooms.edit("bob", "his", None, &mark("his"))?;
    let undone = rooms.lost("alice", "open");
    anyhow::ensure!(names(&undone, "UndoMark:mark"), "{undone:?}");
    anyhow::ensure!(rooms.row::<UndoMark>("green", "mark").is_some());

    // One that only the server wrote goes, and the undo says so.
    let rooms = Rooms::new()?;
    rooms.edit("alice", "open", None, &room("green"))?;
    rooms.server.set(&desk("green"))?;
    rooms.server.set(&mark("the server's"))?;
    rooms.settled()?;
    let undone = rooms.lost("alice", "open");
    anyhow::ensure!(undone == Ok(vec!["mark".into()]), "{undone:?}");
    anyhow::ensure!(rooms.server.partition(&key("green")).is_none());
    Ok(())
}

/// Finding 4. The server made a setting for the kind that Alice made, and
/// nobody wrote the setting. What Bob put under it is his all the same.
pub fn what_another_put_under_an_ensured_row_stays() -> anyhow::Result<()> {
    let remark = |rooms: &Rooms| -> anyhow::Result<UndoRemark> {
        Ok(UndoRemark {
            id: "remark".into(),
            room_id: "red".into(),
            setting_id: rooms.setting_of("light", "red")?.id,
        })
    };
    let rooms = Rooms::new()?;
    rooms.edit("alice", "kind", None, &kind("light"))?;
    rooms.edit("bob", "his", Some("red"), &remark(&rooms)?)?;
    let undone = rooms.lost("alice", "kind");
    anyhow::ensure!(names(&undone, "UndoRemark:remark"), "{undone:?}");
    let blocked = rooms.list("alice")?.entries;
    let blocked = blocked
        .first()
        .and_then(|entry| entry.blocked_reason.as_ref());
    anyhow::ensure!(blocked.is_some_and(|why| why.contains("UndoRemark:remark")));
    let rooms = rooms.restart()?;
    anyhow::ensure!(rooms.has_kind("light") && rooms.count::<UndoRemark>("red") == 1);

    // With nothing under them the settings go, and nothing is lost: the
    // server makes them again as they were when the kind is made again.
    let rooms = Rooms::new()?;
    rooms.edit("alice", "kind", None, &kind("light"))?;
    let undone = rooms.lost("alice", "kind");
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    anyhow::ensure!(!rooms.has_kind("light") && rooms.settings_of("light").is_empty());

    // What only the server put under one goes, and the undo says so.
    let rooms = Rooms::new()?;
    rooms.edit("alice", "kind", None, &kind("light"))?;
    rooms.server.set(&remark(&rooms)?)?;
    rooms.settled()?;
    let undone = rooms.lost("alice", "kind");
    anyhow::ensure!(undone == Ok(vec!["remark".into()]), "{undone:?}");
    let rooms = rooms.restart()?;
    anyhow::ensure!(!rooms.has_kind("light") && rooms.count::<UndoRemark>("red") == 0);
    Ok(())
}

fn set_of(pieces: &[&str]) -> UndoSet {
    UndoSet {
        id: "set".into(),
        room_id: "red".into(),
        pieces: pieces.iter().map(|id| (*id).into()).collect(),
    }
}
fn piece(id: &str) -> UndoPiece {
    UndoPiece {
        id: id.into(),
        room_id: "red".into(),
    }
}

/// The list of an owner changes when one of its rows goes. A start reads the
/// list as it was left, among shared rows and in a room.
pub fn the_list_of_an_owner_without_a_row_that_went_is_stored() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.seed()?;
    let group = |fixture: &Fixture| fixture.item::<UndoGroup>("UndoGroup", "group");
    fixture
        .context("alice", "own")
        .emit_set(&UndoGroup {
            id: "group".into(),
            nodes: vec!["a".into(), "b".into()],
        })
        .map_err(command_error)?;
    fixture
        .context("bob", "drop")
        .emit_del(&fixture.node("a")?)
        .map_err(command_error)?;
    anyhow::ensure!(group(&fixture)?.nodes == vec![UndoNodeId::from("b")]);
    fixture.restart()?;
    let nodes = group(&fixture)?.nodes;
    anyhow::ensure!(nodes == vec![UndoNodeId::from("b")], "{nodes:?}");

    let rooms = Rooms::new()?;
    let pieces = |rooms: &Rooms| rooms.row::<UndoSet>("red", "set").map(|set| set.pieces);
    rooms.edit("alice", "one", Some("red"), &piece("p"))?;
    rooms.edit("alice", "two", Some("red"), &piece("q"))?;
    rooms.edit("alice", "own", Some("red"), &set_of(&["p", "q"]))?;
    rooms.delete("bob", "drop", Some("red"), &piece("p"))?;
    anyhow::ensure!(pieces(&rooms) == Some(vec!["q".into()]));
    let rooms = rooms.restart()?;
    let left = pieces(&rooms);
    anyhow::ensure!(left == Some(vec!["q".into()]), "{left:?}");
    anyhow::ensure!(rooms.count::<UndoPiece>("red") == 1);

    // The change of the list is a part of the deletion, and is undone with
    // it: the row is back, and in the list where it was.
    let undo = UndoTransaction {
        transaction_id: "drop".into(),
    };
    undo.execute(fixture.context("bob", "undo-drop"))
        .map_err(command_error)?;
    fixture.restart()?;
    let nodes = group(&fixture)?.nodes;
    anyhow::ensure!(
        nodes == vec![UndoNodeId::from("a"), "b".into()],
        "{nodes:?}"
    );
    anyhow::ensure!(fixture.node("a").is_ok());
    let undone = rooms.lost("bob", "drop");
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    let rooms = rooms.restart()?;
    let left = pieces(&rooms);
    anyhow::ensure!(left == Some(vec!["p".into(), "q".into()]), "{left:?}");
    anyhow::ensure!(rooms.count::<UndoPiece>("red") == 2);

    // A list that somebody wrote since keeps that, and gets the row back.
    rooms.delete("bob", "drop-2", Some("red"), &piece("p"))?;
    rooms.edit("alice", "three", Some("red"), &piece("r"))?;
    rooms.edit("alice", "own-2", Some("red"), &set_of(&["q", "r"]))?;
    let undone = rooms.lost("bob", "drop-2");
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    let left = pieces(&rooms);
    anyhow::ensure!(
        left == Some(vec!["p".into(), "q".into(), "r".into()]),
        "{left:?}"
    );
    Ok(())
}

/// A row can refer to a row of another room. An undo does not take that row
/// from under it. An undo that brings the first back finds what it refers to
/// there, and when that is gone, the undo is refused.
pub fn a_row_that_refers_into_another_room_comes_back() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let hint = UndoHint {
        id: "hint".into(),
        room_id: "red".into(),
        item_id: "i".into(),
    };
    rooms.edit("bob", "his", Some("blue"), &item("i", "blue", "his"))?;
    rooms.edit("alice", "hers", Some("red"), &hint)?;
    let undone = rooms.lost("bob", "his");
    anyhow::ensure!(names(&undone, "UndoHint:hint"), "{undone:?}");
    rooms.delete("alice", "drop", Some("red"), &hint)?;
    let undone = rooms.lost("alice", "drop");
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    rooms.settled()?;
    anyhow::ensure!(rooms.row::<UndoHint>("red", "hint").is_some());

    rooms.delete("alice", "drop-2", Some("red"), &hint)?;
    rooms.delete("bob", "gone", Some("blue"), &item("i", "blue", "his"))?;
    let undone = rooms.lost("alice", "drop-2");
    anyhow::ensure!(
        matches!(&undone, Err(why) if why.contains("missing reference UndoItem:i")),
        "{undone:?}"
    );
    anyhow::ensure!(rooms.row::<UndoHint>("red", "hint").is_none());
    Ok(())
}

/// A row can belong to a row of another room. A deletion leaves it, and the
/// next start removes it. So an undo that removes what it belongs to is
/// refused, and an undo that brings it back finds what it belongs to there.
pub fn what_stays_in_another_room_keeps_what_it_belongs_to() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let label = UndoLabel {
        id: "label".into(),
        room_id: "blue".into(),
        item_id: "i".into(),
    };
    rooms.edit("alice", "hers", Some("red"), &item("i", "red", "hers"))?;
    rooms.edit("bob", "his", Some("blue"), &label)?;
    let undone = rooms.lost("alice", "hers");
    anyhow::ensure!(names(&undone, "UndoLabel:label"), "{undone:?}");
    anyhow::ensure!(rooms.row::<UndoItem>("red", "i").is_some());

    rooms.delete("bob", "drop", Some("blue"), &label)?;
    let undone = rooms.lost("bob", "drop");
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    rooms.settled()?;
    anyhow::ensure!(rooms.row::<UndoLabel>("blue", "label").is_some());

    rooms.delete("bob", "drop-2", Some("blue"), &label)?;
    let undone = rooms.lost("alice", "hers");
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    rooms.settled()?;
    anyhow::ensure!(rooms.row::<UndoItem>("red", "i").is_none());
    Ok(())
}

/// The graph of a room has the rows of that room. When the end of an edge
/// was made again in another room, an undo does not bring the edge back, and
/// the node starts.
pub fn an_edge_comes_back_only_beside_its_end() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.edit("bob", "his", Some("red"), &item("i", "red", "his"))?;
    rooms.edit("alice", "hers", Some("red"), &pin("red", "i"))?;
    rooms.delete("alice", "drop", Some("red"), &pin("red", "i"))?;
    let undone = rooms.lost("alice", "drop");
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    rooms.settled()?;
    anyhow::ensure!(rooms.row::<UndoPin>("red", "pin").is_some());

    rooms.delete("alice", "drop-2", Some("red"), &pin("red", "i"))?;
    rooms.delete("bob", "gone", Some("red"), &item("i", "red", "his"))?;
    rooms.edit("bob", "again", Some("blue"), &item("i", "blue", "his"))?;
    let undone = rooms.lost("alice", "drop-2");
    anyhow::ensure!(
        matches!(&undone, Err(why) if why.contains("missing dependency UndoItem:i")),
        "{undone:?}"
    );
    anyhow::ensure!(rooms.row::<UndoPin>("red", "pin").is_none());
    Ok(())
}

/// Runs `hook` when the notes of the server of `rooms` are next checked. An
/// undo holds what it read at that moment.
fn when_checked(rooms: &Rooms, hook: impl FnOnce() + Send + 'static) {
    let checked = Moment::default();
    checked.set(hook);
    if let Ok(mut all) = CHECKED.lock() {
        all.insert(rooms.server.host_id, checked);
    }
}

/// A row of another room can belong to a row that an undo removes. So the
/// undo holds the other rooms from its look to its write. A row that is there
/// already is written to belong to the going one only after the undo.
pub fn a_write_in_another_room_waits_for_an_undo_that_removes_a_row() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let label = |under: &str| UndoLabel {
        id: "label".into(),
        room_id: "blue".into(),
        item_id: under.into(),
    };
    rooms.edit("alice", "write", Some("red"), &note("n", "red", "first"))?;
    rooms.edit("bob", "k", Some("blue"), &item("k", "blue", "his"))?;
    rooms.edit("bob", "label", Some("blue"), &label("k"))?;
    let hers = rooms.command("alice", "hers", Some("red"))?;
    hers.emit_set(&note("n", "red", "hers"))
        .map_err(command_error)?;
    hers.emit_set(&item("i", "red", "hers"))
        .map_err(command_error)?;
    drop(hers);
    rooms.settled()?;
    let his = rooms.command("bob", "his", Some("blue"))?;
    let began = Arc::new(Mutex::new(None));
    let (begins, waited) = (began.clone(), Arc::new(AtomicBool::new(false)));
    let waits = waited.clone();
    when_checked(&rooms, move || {
        let write = move || his.emit_set(&label("i")).map_err(command_error);
        let write = std::thread::spawn(write);
        let since = std::time::Instant::now();
        while !write.is_finished() && since.elapsed() < Duration::from_millis(300) {
            std::thread::sleep(Duration::from_millis(1));
        }
        waits.store(!write.is_finished(), Ordering::SeqCst);
        if let Ok(mut begins) = begins.lock() {
            *begins = Some(write);
        }
    });
    let undone = rooms.lost("alice", "hers");
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    let write = began.lock().ok().and_then(|mut began| began.take());
    let write = write.ok_or_else(|| anyhow::anyhow!("the write never began"))?;
    write
        .join()
        .map_err(|_| anyhow::anyhow!("the write panicked"))??;
    rooms.settled()?;
    anyhow::ensure!(waited.load(Ordering::SeqCst), "the other room did not wait");
    anyhow::ensure!(rooms.row::<UndoItem>("red", "i").is_none());
    let under = rooms
        .row::<UndoLabel>("blue", "label")
        .map(|row| row.item_id);
    anyhow::ensure!(under == Some("i".into()), "{under:?}");
    Ok(())
}

/// A range is judged by the rows as it leaves them. It moves a label back to
/// the item that it was under and removes the item that it is under now. The
/// label does not go with that item.
pub fn a_row_that_a_range_moves_back_does_not_go_with_where_it_was() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    let label = |under: &str| UndoLabel {
        id: "label".into(),
        room_id: "red".into(),
        item_id: under.into(),
    };
    rooms.edit("alice", "old", Some("red"), &item("old", "red", "hers"))?;
    rooms.edit("alice", "label", Some("red"), &label("old"))?;
    rooms.edit("alice", "new", Some("red"), &item("new", "red", "hers"))?;
    rooms.edit("alice", "move", Some("red"), &label("new"))?;
    let undone = rooms.undone_range("alice", &["move", "new"]);
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    rooms.settled()?;
    anyhow::ensure!(rooms.row::<UndoItem>("red", "new").is_none());
    let under = rooms
        .row::<UndoLabel>("red", "label")
        .map(|row| row.item_id);
    anyhow::ensure!(under == Some("old".into()), "{under:?}");
    Ok(())
}

/// A range sets a row back to what the server made, and removes the room
/// that the row was made for. The row goes with the room. The journal says
/// that it went, and not that it was set again.
pub fn a_row_that_a_range_sets_back_and_takes_along_is_removed() -> anyhow::Result<()> {
    let rooms = Rooms::new()?;
    rooms.server.set(&kind("light"))?;
    rooms.settled()?;
    rooms.edit("alice", "open", None, &room("green"))?;
    let made = rooms.setting_of("light", "green")?;
    let tuned = UndoSetting {
        value: Some(3),
        ..made.clone()
    };
    rooms.edit("alice", "tune", Some("green"), &tuned)?;
    let undone = rooms.undone_range("alice", &["tune", "open"]);
    anyhow::ensure!(undone == Ok(vec![]), "{undone:?}");
    rooms.settled()?;
    anyhow::ensure!(rooms.server.partition(&key("green")).is_none());
    let row = HistoryEntityKey::new(UndoSetting::ENTITY_NAME_STATIC, made.id.0);
    let window = myko::wire::QueryWindow {
        offset: 0,
        limit: 50,
    };
    let page = rooms.store.history().entity_history_page(&row, &window);
    let page = page.map_err(anyhow::Error::msg)?;
    let last = page.events.iter().max_by_key(|event| event.id);
    let last = last.map(|event| event.event.change_type);
    anyhow::ensure!(matches!(last, Some(MEventType::DEL)), "{last:?}");
    Ok(())
}
