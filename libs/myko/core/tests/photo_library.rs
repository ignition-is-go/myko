//! One server holding the photo app's library: relationships, search, reports and undo.

#![allow(clippy::panic)]

use std::sync::{Arc, Mutex};

use myko::{
    command::CommandContext,
    prelude::*,
    request::RequestContext,
    search::SearchIndex,
    server::{
        HandlerRegistry, MykoServerContext, MykoServerRuntime, RelationshipManager,
        persister::PersisterRouter,
    },
    store::StoreRegistry,
};
use myko_photo_fixtures::{
    AddPhoto, Album, CountAllPhotos, CreateAlbum, DeleteAlbum, GetAllPhotos, Photo, SearchPhoto,
};

// NOTE(ts): hyphae's scheduler is process-wide, so tests that sample reactive
// state at an instant take this lock first.
static SCHEDULER: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SCHEDULER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn server() -> Arc<MykoServerContext> {
    Arc::new(MykoServerContext::new(
        uuid::Uuid::new_v4(),
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(PersisterRouter::default()),
        Arc::new(SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    ))
}

fn context(server: &Arc<MykoServerContext>) -> CommandContext {
    let req = Arc::new(RequestContext::from_client(
        "library-edit".into(),
        "library-client".into(),
        server.host_id,
    ));
    CommandContext::new("LibraryEdit".into(), req, server.clone())
}

fn run<C: CommandHandler>(server: &Arc<MykoServerContext>, command: C) -> C::Result {
    let output = context(server).execute_command(command);
    server.domain().flush();
    output.unwrap_or_else(|error| panic!("command failed: {}", error.message))
}

fn album(server: &Arc<MykoServerContext>, id: &str, title: &str) {
    run(
        server,
        CreateAlbum {
            album_id: id.into(),
            title: title.to_owned(),
        },
    );
}

fn photo(server: &Arc<MykoServerContext>, id: &str, album_id: &str, caption: &str) {
    run(
        server,
        AddPhoto {
            album_id: album_id.into(),
            photo_id: id.into(),
            caption: caption.to_owned(),
            width: 4,
            height: 3,
            original: vec![1, 2, 3],
        },
    );
}

fn photo_ids(server: &Arc<MykoServerContext>) -> Vec<String> {
    let mut ids: Vec<String> = context(server)
        .exec_query(GetAllPhotos {})
        .unwrap_or_else(|error| panic!("query failed: {}", error.message))
        .iter()
        .map(|photo| photo.id.to_string())
        .collect();
    ids.sort();
    ids
}

fn report<R>(server: &Arc<MykoServerContext>, report: R) -> <R as ReportHandler>::Output
where
    R: myko::report::ReportParams + Clone,
{
    context(server)
        .exec_report(report)
        .unwrap_or_else(|error| panic!("report failed: {}", error.message))
}

#[test]
fn the_count_report_follows_added_photos() {
    let _serial = serial();
    let server = server();
    album(&server, "summer", "Summer");
    assert_eq!(report(&server, CountAllPhotos {}).count, 0);
    photo(&server, "p1", "summer", "boat");
    photo(&server, "p2", "summer", "hills");
    assert_eq!(report(&server, CountAllPhotos {}).count, 2);
}

#[test]
fn deleting_an_album_deletes_its_photos() {
    let _serial = serial();
    let server = server();
    album(&server, "summer", "Summer");
    album(&server, "winter", "Winter");
    for id in ["p1", "p2", "p3"] {
        photo(&server, id, "summer", id);
    }
    photo(&server, "p4", "winter", "snow");
    assert!(
        run(
            &server,
            DeleteAlbum {
                id: "summer".into()
            }
        )
        .deleted
    );
    assert_eq!(photo_ids(&server), ["p4"]);
}

#[test]
fn search_finds_photos_by_caption() {
    let _serial = serial();
    let server = server();
    album(&server, "summer", "Summer");
    photo(&server, "p1", "summer", "a red boat at the harbour");
    photo(&server, "p2", "summer", "Mountain lake");
    let found = report(
        &server,
        SearchPhoto {
            query: "harbour".to_owned(),
            limit: 10,
        },
    );
    assert_eq!(found.ids, ["p1".into()]);
}

#[test]
fn photos_opt_in_to_undo_and_albums_do_not() {
    assert!(myko::item::is_undoable_entity(Photo::ENTITY_NAME_STATIC));
    assert!(!myko::item::is_undoable_entity(Album::ENTITY_NAME_STATIC));
}
