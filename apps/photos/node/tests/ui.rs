//! Renders the screen from a known state to ratatui's `TestBackend` and checks what a person would read.
#![allow(clippy::expect_used, clippy::panic)]

mod common;

use myko::entities::node::KeepingRole;
use myko_photos::{
    app::{
        ActsFor, AlbumOwner, AlbumRow, Contact, OfferedRow, PeerRow, PhotoRow, Reach, Snapshot,
        Watching,
    },
    command::{Command, PeerName},
    images,
    ui::{self, Focus, KeyAction, View},
};
use myko_photos_core::{AlbumId, Device, Favorite, PhotoId};
use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    style::Color,
};

fn photo(id: &str, caption: &str, held: u64, total: u64) -> PhotoRow {
    PhotoRow {
        id: PhotoId::from(id),
        caption: caption.to_owned(),
        favorite: Favorite::NotMarked,
        width: 1600,
        height: 1067,
        thumbnail: None,
        original_held: held,
        original_size: total,
    }
}

fn snapshot() -> Snapshot {
    let thumb = images::make_thumbnail(&common::gradient_png(64, 48)).expect("thumbnail");
    Snapshot {
        me: None,
        nodes: Vec::new(),
        albums: vec![AlbumRow {
            id: AlbumId::from("a1"),
            title: "Holiday".to_owned(),
            owner: AlbumOwner::Me,
            watch: Watching::Watched,
            photos: vec![
                PhotoRow {
                    thumbnail: Some(std::sync::Arc::new(thumb)),
                    ..photo("p1", "beach", 3, 3)
                },
                PhotoRow {
                    favorite: Favorite::Marked,
                    ..photo("p2", "mountain", 1, 4)
                },
            ],
        }],
        offered: vec![OfferedRow {
            album: AlbumId::from("a2"),
            title: "Garden".to_owned(),
            from: "home-box".to_owned(),
            watch: Watching::NotWatched,
        }],
        peers: vec![PeerRow {
            name: "home-box".to_owned(),
            hostname: Some("box.local".to_owned()),
            model: Some("NUC".to_owned()),
            keeping: Some(KeepingRole::Archive),
            short: "3f9a2c1b0e".to_owned(),
            device: Some(Device::HomeBox),
            reach: Reach::Away,
            acts_for: ActsFor::Unknown,
            contact: Contact::Heard,
        }],
        ..Snapshot::default()
    }
}

const fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn screen_shows_album_photos_thumbnail_offer_and_peer() {
    let snapshot = snapshot();
    let mut view = View::new(Device::Laptop);
    view.focus = Focus::Photos;

    let mut terminal = Terminal::new(TestBackend::new(120, 24)).expect("terminal");
    terminal
        .draw(|frame| ui::render(frame, &snapshot, &view))
        .expect("draw");
    let buffer = terminal.backend().buffer().clone();
    let text: String = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer.cell((x, y)).map_or(" ", |cell| cell.symbol()))
                .collect::<String>()
                + "\n"
        })
        .collect();

    for expected in [
        "photos · laptop",
        "acts for nobody (m: start, j: join)",
        "makes thumbnails at cost 4",
        "Holiday (2)",
        "Garden from home-box (w)",
        "beach",
        "1600x1067",
        "thumb",
        "100%",
        "* mountain",
        "25%",
        "home-box@box.local away",
        "w watch",
        "q quit",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }
    let preview_cells = buffer
        .content()
        .iter()
        .filter(|cell| cell.symbol() == "▀" && matches!(cell.fg, Color::Rgb(..)))
        .count();
    assert!(
        preview_cells > 50,
        "thumbnail preview drew only {preview_cells} half-blocks\n{text}"
    );
}

#[test]
fn keys_watch_an_offer_share_with_a_peer_and_unwatch() {
    let snapshot = snapshot();
    let mut view = View::new(Device::Laptop);

    view.album = 1;
    assert_eq!(
        ui::on_key(&mut view, &snapshot, key(KeyCode::Char('w'))),
        KeyAction::Run(vec![Command::Watch(AlbumId::from("a2"))])
    );
    assert_eq!(
        ui::on_key(&mut view, &snapshot, key(KeyCode::Char('s'))),
        KeyAction::None,
        "an album this node does not hold cannot be shared"
    );

    view.album = 0;
    assert_eq!(
        ui::on_key(&mut view, &snapshot, key(KeyCode::Char('s'))),
        KeyAction::Run(vec![Command::Share {
            album: AlbumId::from("a1"),
            peer: PeerName::Endpoint("3f9a2c1b0e".to_owned()),
            role: myko_photos_harness::PermissionRole::Full,
        }])
    );
    assert_eq!(
        ui::on_key(&mut view, &snapshot, key(KeyCode::Char('w'))),
        KeyAction::Run(vec![Command::Unwatch(AlbumId::from("a1"))])
    );
    assert_eq!(
        ui::on_key(&mut view, &snapshot, key(KeyCode::Char('l'))),
        KeyAction::PickPeer
    );
}
