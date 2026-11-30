// Shared native/Wasm photo library. Styling remains consumer-owned.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use gpui::{
    App, Bounds, Context, Entity, SharedString, WindowBounds, WindowOptions, div, prelude::*, px,
    rgb, size,
};
use myko::entities::node::{GetLocalNode, GetPeerPresences, Node, NodePresence};
use myko_gpui::{
    CommandSlot, CommandState, CrudCommands, CrudController, CrudRowActions, FineQueryList,
    LoadState, MapEntry, QueryStore, Remote, command, connection_status,
    fine_query_list_from_store_with_key, live_query, live_query_store, live_view_store,
    observe_crud_store, observe_remote, provide_myko,
};
use myko_photo_fixtures::{
    AddPhoto, Album, CreateAlbum, DeleteAlbum, DeleteAlbumResult, DeletePhoto, DeletePhotoResult,
    Favorite, GetAllAlbums, GetPhotosWithAlbum, Photo, PhotoWithAlbum, SetCaption, SetFavorite,
};

type PhotoCrud = CrudController<PhotoWithAlbum, AddPhoto, String, Photo, Photo, DeletePhotoResult>;
// NOTE(ts): albums have no rename command, so the rename slot is never configured.
type AlbumCrud = CrudController<Album, CreateAlbum, (), Album, (), DeleteAlbumResult>;

struct NodeStatusWindow {
    connection: Entity<Remote<myko::client::ConnectionStatus>>,
    connected: Entity<Remote<Vec<Arc<Node>>>>,
    peers: Entity<Remote<Vec<Arc<NodePresence>>>>,
    photos: Entity<FineQueryList<PhotoWithAlbum, PhotoRow>>,
    albums: Entity<FineQueryList<Album, AlbumRow>>,
    photo_crud: Entity<PhotoCrud>,
    album_crud: Entity<AlbumCrud>,
    _subscriptions: Vec<gpui::Subscription>,
}

const fn load_label<T>(state: &LoadState<T>) -> &'static str {
    match state {
        LoadState::Loading { .. } => "loading",
        LoadState::Ready(_) => "ready",
        LoadState::Error { .. } => "error",
    }
}

const fn command_label<R: myko::hyphae::CellValue>(
    state: Option<&CommandState<R>>,
) -> &'static str {
    match state {
        None => "idle",
        Some(CommandState::Pending) => "pending",
        Some(CommandState::Success(_)) => "success",
        Some(CommandState::Failed(_)) => "failed",
    }
}

struct PhotoRow {
    key: Arc<str>,
    entry: Entity<MapEntry<Arc<PhotoWithAlbum>>>,
    crud: Entity<PhotoCrud>,
    actions: Entity<CrudRowActions<Photo, DeletePhotoResult>>,
    _action_observation: gpui::Subscription,
    set_favorite: CommandSlot<Photo>,
    _entry_observation: gpui::Subscription,
}

impl PhotoRow {
    fn new(
        key: Arc<str>,
        entry: Entity<MapEntry<Arc<PhotoWithAlbum>>>,
        crud: Entity<PhotoCrud>,
        cx: &mut Context<Self>,
    ) -> Self {
        let entry_observation = cx.observe(&entry, |_row, _entry, cx| cx.notify());
        let actions = crud.update(cx, |crud, cx| crud.row_actions_for(key.clone(), cx));
        let action_observation = cx.observe(&actions, |_row, _actions, cx| cx.notify());
        Self {
            key,
            entry,
            crud,
            actions,
            _action_observation: action_observation,
            set_favorite: CommandSlot::new(),
            _entry_observation: entry_observation,
        }
    }

    fn rename(&self, cx: &mut Context<Self>) {
        let Some(photo) = self.entry.read(cx).value().cloned() else {
            return;
        };
        let caption = format!("{} (renamed)", photo.caption);
        self.crud.update(cx, |crud, cx| {
            crud.rename(self.key.clone(), photo, caption, cx);
        });
    }

    fn delete(&self, cx: &mut Context<Self>) {
        let Some(photo) = self.entry.read(cx).value().cloned() else {
            return;
        };
        self.crud.update(cx, |crud, cx| {
            crud.delete(self.key.clone(), photo, cx);
        });
    }

    fn toggle_favorite(&mut self, cx: &mut Context<Self>) {
        let Some(photo) = self.entry.read(cx).value().cloned() else {
            return;
        };
        let request = SetFavorite {
            album_id: photo.album_id.clone(),
            photo_id: photo.id.as_ref().into(),
            favorite: match photo.favorite {
                Favorite::Marked => Favorite::NotMarked,
                Favorite::NotMarked => Favorite::Marked,
            },
        };
        self.set_favorite
            .try_start(cx, move |cx| command(&request, cx));
    }
}

impl Render for PhotoRow {
    fn render(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(photo) = self.entry.read(cx).value().cloned() else {
            return div();
        };
        let (rename_state, delete_state) = self.actions.read_with(cx, |actions, cx| {
            (
                command_label(actions.rename_state(cx)),
                command_label(actions.delete_state(cx)),
            )
        });
        let favorite_state = command_label(self.set_favorite.state(cx));
        div()
            .flex()
            .gap(px(10.))
            .p(px(10.))
            .border_1()
            .border_color(rgb(0x40_40_4a))
            .rounded(px(6.))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "favorite-library-photo-{}",
                        self.key
                    )))
                    .cursor_pointer()
                    .on_click(cx.listener(|row, _, _window, cx| row.toggle_favorite(cx)))
                    .child(match photo.favorite {
                        Favorite::Marked => "✓",
                        Favorite::NotMarked => "○",
                    }),
            )
            .child(photo.caption.clone())
            .child(photo.album_title.clone())
            .child(format!("favorite: {favorite_state}"))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "rename-library-photo-{}",
                        self.key
                    )))
                    .cursor_pointer()
                    .on_click(cx.listener(|row, _, _window, cx| row.rename(cx)))
                    .child("Rename"),
            )
            .child(rename_state.to_owned())
            .child(
                div()
                    .id(SharedString::from(format!(
                        "delete-library-photo-{}",
                        self.key
                    )))
                    .cursor_pointer()
                    .on_click(cx.listener(|row, _, _window, cx| row.delete(cx)))
                    .child("Delete"),
            )
            .child(delete_state.to_owned())
    }
}

struct AlbumRow {
    key: Arc<str>,
    entry: Entity<MapEntry<Arc<Album>>>,
    crud: Entity<AlbumCrud>,
    actions: Entity<CrudRowActions<(), DeleteAlbumResult>>,
    _action_observation: gpui::Subscription,
    _entry_observation: gpui::Subscription,
}

impl AlbumRow {
    fn new(
        key: Arc<str>,
        entry: Entity<MapEntry<Arc<Album>>>,
        crud: Entity<AlbumCrud>,
        cx: &mut Context<Self>,
    ) -> Self {
        let entry_observation = cx.observe(&entry, |_row, _entry, cx| cx.notify());
        let actions = crud.update(cx, |crud, cx| crud.row_actions_for(key.clone(), cx));
        let action_observation = cx.observe(&actions, |_row, _actions, cx| cx.notify());
        Self {
            key,
            entry,
            crud,
            actions,
            _action_observation: action_observation,
            _entry_observation: entry_observation,
        }
    }

    fn delete(&self, cx: &mut Context<Self>) {
        let Some(album) = self.entry.read(cx).value().cloned() else {
            return;
        };
        self.crud.update(cx, |crud, cx| {
            crud.delete(self.key.clone(), album, cx);
        });
    }
}

impl Render for AlbumRow {
    fn render(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(album) = self.entry.read(cx).value() else {
            return div();
        };
        let delete_state = self
            .actions
            .read_with(cx, |actions, cx| command_label(actions.delete_state(cx)));
        div()
            .flex()
            .gap(px(10.))
            .p(px(10.))
            .border_1()
            .border_color(rgb(0x40_40_4a))
            .rounded(px(6.))
            .child(album.title.clone())
            .child(
                div()
                    .id(SharedString::from(format!(
                        "delete-library-album-{}",
                        self.key
                    )))
                    .cursor_pointer()
                    .on_click(cx.listener(|row, _, _window, cx| row.delete(cx)))
                    .child("Delete with its photos"),
            )
            .child(format!("delete: {delete_state}"))
    }
}

fn row(text: String) -> impl IntoElement {
    div()
        .p(px(8.))
        .border_1()
        .border_color(rgb(0x40_40_4a))
        .rounded(px(6.))
        .child(text)
}

fn node_row(node: &Node) -> impl IntoElement {
    row(format!("{} · {:?} · {:?}", node.name, node.keeping, node.writing))
}

fn presence_row(presence: &NodePresence) -> impl IntoElement {
    let address = presence
        .listener()
        .map_or_else(String::new, |(host, port)| format!("{host}:{port}"));
    let version = presence.version.as_deref().unwrap_or("unknown");
    row(format!("{address} · version {version}"))
}

impl Render for NodeStatusWindow {
    fn render(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connection = self.connection.read(cx);
        let connected = self.connected.read(cx);
        let peers = self.peers.read(cx);
        let connection_text: SharedString = connection.value().map_or_else(
            || load_label(connection.state()).into(),
            |value| format!("{value:?}").into(),
        );
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(20.))
            .bg(rgb(0x18_18_1e))
            .text_color(rgb(0xf0_f0_f2))
            .child(div().text_size(px(24.)).child("Myko GPUI"))
            .child(format!(
                "Connection: {connection_text} · connected: {} · peers: {}",
                load_label(connected.state()),
                load_label(peers.state())
            ))
            .child(
                div()
                    .text_size(px(18.))
                    .child("Photos · click the mark to toggle favourite"),
            )
            .child(
                div()
                    .id("create-library-photo")
                    .cursor_pointer()
                    .on_click(cx.listener(|album, _, window, cx| {
                        album.photo_crud.update(cx, |crud, cx| {
                            crud.create_from_provider(window, cx);
                        });
                    }))
                    .child(format!(
                        "Add photo · {}",
                        command_label(self.photo_crud.read(cx).create_state(cx))
                    )),
            )
            .child(self.photos.clone())
            .child(div().text_size(px(18.)).child("Albums"))
            .child(
                div()
                    .id("create-library-album")
                    .cursor_pointer()
                    .on_click(cx.listener(|album, _, window, cx| {
                        album.album_crud.update(cx, |crud, cx| {
                            crud.create_from_provider(window, cx);
                        });
                    }))
                    .child(format!(
                        "Create album · {}",
                        command_label(self.album_crud.read(cx).create_state(cx))
                    )),
            )
            .child(self.albums.clone())
            .child(div().text_size(px(18.)).child("Connected server"))
            .children(
                connected
                    .value()
                    .into_iter()
                    .flatten()
                    .map(|node| node_row(node)),
            )
            .when(peers.value().is_some_and(Vec::is_empty), |view| {
                view.child(
                    div()
                        .text_color(rgb(0x9b_9b_a7))
                        .child("No peers advertised"),
                )
            })
            .children(
                peers
                    .value()
                    .into_iter()
                    .flatten()
                    .map(|presence| presence_row(presence)),
            )
    }
}

#[cfg(not(target_family = "wasm"))]
fn server_address() -> String {
    std::env::var("MYKO_DEMO_URL").unwrap_or_else(|_| "ws://127.0.0.1:5155/myko".to_owned())
}

#[cfg(target_family = "wasm")]
fn server_address() -> String {
    "ws://127.0.0.1:5155/myko".to_owned()
}

fn photo_crud(album_store: Entity<QueryStore<Album>>, cx: &mut App) -> Entity<PhotoCrud> {
    let next_photo = Arc::new(AtomicUsize::new(1));
    let commands = CrudCommands::new()
        .with_create(|input: AddPhoto, cx| command(&input, cx))
        .with_create_input(move |_window, cx| {
            let mut keys = album_store.read(cx).keys().to_vec();
            keys.sort();
            let album_id = keys.first()?.as_ref().into();
            let number = next_photo.fetch_add(1, Ordering::Relaxed);
            Some(AddPhoto {
                album_id,
                photo_id: format!("gpui-photo-{number}").into(),
                caption: format!("Photo {number}"),
                width: 4,
                height: 3,
                original: Vec::new(),
            })
        })
        .with_rename(|photo: Arc<PhotoWithAlbum>, caption: String, cx| {
            command(
                &SetCaption {
                    album_id: photo.album_id.clone(),
                    photo_id: photo.id.as_ref().into(),
                    caption,
                },
                cx,
            )
        })
        .with_delete(|photo: Arc<PhotoWithAlbum>, cx| {
            command(
                &DeletePhoto {
                    id: photo.id.as_ref().into(),
                },
                cx,
            )
        });
    cx.new(|_| CrudController::new(commands))
}

fn album_crud(cx: &mut App) -> Entity<AlbumCrud> {
    let next_album = Arc::new(AtomicUsize::new(1));
    let commands = CrudCommands::new()
        .with_create(|input: CreateAlbum, cx| command(&input, cx))
        .with_create_input(move |_window, _cx| {
            let number = next_album.fetch_add(1, Ordering::Relaxed);
            Some(CreateAlbum {
                album_id: format!("gpui-album-{number}").into(),
                title: format!("Album {number}"),
            })
        })
        .with_delete(|album: Arc<Album>, cx| {
            command(
                &DeleteAlbum {
                    id: album.id.clone(),
                },
                cx,
            )
        });
    cx.new(|_| CrudController::new(commands))
}

#[allow(clippy::too_many_lines)]
fn launch(cx: &mut App) {
    provide_myko(server_address(), cx);
    let bounds = Bounds::centered(None, size(px(1000.), px(820.)), cx);
    let window = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some("Myko GPUI Photos".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        |_window, cx| {
            let connection = connection_status(cx);
            let connected = live_query(GetLocalNode {}, cx);
            let peers = live_query(GetPeerPresences {}, cx);
            let album_store = live_query_store(GetAllAlbums {}, cx);

            let photo_crud = photo_crud(album_store.clone(), cx);
            let album_crud = album_crud(cx);

            let photo_store = live_view_store(GetPhotosWithAlbum {}, cx);
            let photos = fine_query_list_from_store_with_key(
                photo_store.clone(),
                {
                    let photo_crud = photo_crud.clone();
                    move |key, entry, cx| {
                        let photo_crud = photo_crud.clone();
                        cx.new(|cx| PhotoRow::new(key, entry, photo_crud, cx))
                    }
                },
                || div().text_color(rgb(0x9b_9b_a7)).child("Loading photos"),
                |message| div().text_color(rgb(0xe0_60_60)).child(message.to_owned()),
                || div().text_color(rgb(0x9b_9b_a7)).child("No photos"),
                |rows| div().flex().flex_col().gap(px(6.)).children(rows),
                cx,
            );
            let albums = fine_query_list_from_store_with_key(
                album_store.clone(),
                {
                    let album_crud = album_crud.clone();
                    move |key, entry, cx| {
                        let album_crud = album_crud.clone();
                        cx.new(|cx| AlbumRow::new(key, entry, album_crud, cx))
                    }
                },
                || div().text_color(rgb(0x9b_9b_a7)).child("Loading albums"),
                |message| div().text_color(rgb(0xe0_60_60)).child(message.to_owned()),
                || div().text_color(rgb(0x9b_9b_a7)).child("No albums"),
                |rows| div().flex().flex_col().gap(px(6.)).children(rows),
                cx,
            );
            cx.new(move |cx| {
                let subscriptions = vec![
                    observe_remote(&connection, cx),
                    observe_remote(&connected, cx),
                    observe_remote(&peers, cx),
                    cx.observe(&photo_crud, |_album, _crud, cx| cx.notify()),
                    cx.observe(&album_crud, |_album, _crud, cx| cx.notify()),
                    observe_crud_store(&photo_crud, &photo_store, cx),
                    observe_crud_store(&album_crud, &album_store, cx),
                ];
                NodeStatusWindow {
                    connection,
                    connected,
                    peers,
                    photos,
                    albums,
                    photo_crud,
                    album_crud,
                    _subscriptions: subscriptions,
                }
            })
        },
    );
    if let Err(error) = window {
        myko::tracing::error!(%error, "failed to open Myko GPUI photos window");
        cx.quit();
        return;
    }
    cx.activate(true);
}

#[cfg(not(target_family = "wasm"))]
fn main() {
    gpui_platform::application().run(launch);
}

#[cfg(target_family = "wasm")]
thread_local! {
    static APPLICATION: std::cell::RefCell<Option<gpui::ApplicationHandle>> = const { std::cell::RefCell::new(None) };
}

#[cfg(target_family = "wasm")]
fn main() {
    gpui_platform::web_init();
    let app = gpui_platform::application().run_embedded(launch);
    APPLICATION.with(|slot| *slot.borrow_mut() = Some(app));
}
