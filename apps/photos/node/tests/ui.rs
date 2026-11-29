//! Renders the screen from a known state to ratatui's `TestBackend` and checks what a person would read.
#![allow(clippy::expect_used, clippy::panic)]

mod common;

use myko_photos::{
    app::{AlbumRow, PeerRow, PhotoRow, Snapshot, ThumbMode},
    images,
    ui::{self, Focus, View},
};
use myko_photos_core::{
    Album, AlbumId, Copying, Device, Favorite, OriginalChunkId, Photo, PhotoId,
};
use ratatui::{Terminal, backend::TestBackend, style::Color};

fn photo(album: &AlbumId, id: &str, caption: &str, chunks: usize) -> Photo {
    Photo {
        id: PhotoId::from(id),
        album_id: album.clone(),
        caption: caption.to_owned(),
        favorite: Favorite::NotMarked,
        width: 1600,
        height: 1067,
        original: (0..chunks)
            .map(|n| OriginalChunkId::from(format!("c{n}")))
            .collect(),
    }
}

#[test]
fn screen_shows_album_photos_thumbnail_and_peer() {
    let album_id = AlbumId::from("a1");
    let thumb = images::make_thumbnail(&common::gradient_png(64, 48)).expect("thumbnail");
    let snapshot = Snapshot {
        albums: vec![AlbumRow {
            album: Album {
                id: album_id.clone(),
                title: "Holiday".to_owned(),
            },
            photos: vec![
                PhotoRow {
                    photo: photo(&album_id, "p1", "beach", 3),
                    thumbnail: Some(thumb),
                    chunks_held: 3,
                },
                PhotoRow {
                    photo: Photo {
                        favorite: Favorite::Marked,
                        ..photo(&album_id, "p2", "mountain", 4)
                    },
                    thumbnail: None,
                    chunks_held: 1,
                },
            ],
        }],
        peers: vec![PeerRow {
            name: "home-box".to_owned(),
            copying: Copying::Off,
        }],
    };
    let mut view = View::new(Device::Laptop, ThumbMode::Manual);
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
        "Holiday (2)",
        "beach",
        "1600x1067",
        "thumb",
        "3/3",
        "* mountain",
        "1/4",
        "home-box copying off",
        "n album",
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
