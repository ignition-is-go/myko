//! Terminal screen: a pure render of a [`Snapshot`] plus key handling that yields [`Command`]s.

use myko_photos_core::{Copying, Device, Favorite, PhotoId};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, List, ListItem, ListState, Paragraph, Row, Table, TableState},
};

use crate::{
    app::{PhotoRow, Snapshot, ThumbMode},
    command::{Command, PeerName, PhotoSource},
    images,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Albums,
    Photos,
    Peers,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextPurpose {
    NewAlbum,
    Caption(PhotoId),
    /// A peer's `myko1:` address line, pasted from another machine or a phone.
    FollowAddress,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Keys,
    Text {
        purpose: TextPurpose,
        buffer: String,
    },
    PickPeer {
        choices: Vec<Device>,
        index: usize,
    },
}

/// Selection and input state; everything else on screen comes from the node.
#[derive(Debug, Clone)]
pub struct View {
    pub device: Device,
    pub thumbs: ThumbMode,
    pub focus: Focus,
    pub album: usize,
    pub photo: usize,
    pub peer: usize,
    pub input: Input,
    pub status: String,
}

impl View {
    #[must_use]
    pub fn new(device: Device, thumbs: ThumbMode) -> Self {
        Self {
            device,
            thumbs,
            focus: Focus::Albums,
            album: 0,
            photo: 0,
            peer: 0,
            input: Input::Keys,
            status: "ready".to_owned(),
        }
    }

    fn selected_photo<'a>(&self, snapshot: &'a Snapshot) -> Option<&'a PhotoRow> {
        snapshot.albums.get(self.album)?.photos.get(self.photo)
    }

    /// Keeps selections inside the lists after data changes underneath them.
    pub fn clamp(&mut self, snapshot: &Snapshot) {
        let last = |len: usize| len.saturating_sub(1);
        self.album = self.album.min(last(snapshot.albums.len()));
        let photos = snapshot
            .albums
            .get(self.album)
            .map_or(0, |row| row.photos.len());
        self.photo = self.photo.min(last(photos));
        self.peer = self.peer.min(last(snapshot.peers.len()));
    }
}

/// What a key asks the event loop to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    None,
    Run(Vec<Command>),
    /// Open the peer picker; the loop fills it from the `.peer` files present.
    PickPeer,
}

pub const LEGEND: &str = "n new album · a add next photo · c caption · v favourite · t thumbs · f follow · w my address · p paste address · space copying · u unfollow · tab focus · q quit";
/// The same keys, short enough for a pane a third of a terminal wide.
pub const SHORT_LEGEND: &str =
    "n album · a add · c caption · v fav · t thumbs · f follow · w/p address · space copy · q quit";

/// Translates one key into view changes and commands.
// NOTE(ts): some terminals and multiplexers deliver Enter as Ctrl+J or Ctrl+M,
// and other Ctrl chords must never be typed into a text prompt.
const fn normalize(key: KeyEvent) -> Option<KeyEvent> {
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return Some(key);
    }
    match key.code {
        KeyCode::Char('j' | 'm') => Some(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        KeyCode::Char('c') => Some(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
        KeyCode::Char(_) => None,
        _ => Some(key),
    }
}

#[allow(clippy::too_many_lines)]
pub fn on_key(view: &mut View, snapshot: &Snapshot, key: KeyEvent) -> KeyAction {
    let Some(key) = normalize(key) else {
        return KeyAction::None;
    };
    match &mut view.input {
        Input::Text { purpose, buffer } => {
            match key.code {
                KeyCode::Char(ch) => buffer.push(ch),
                KeyCode::Backspace => drop(buffer.pop()),
                KeyCode::Esc => view.input = Input::Keys,
                KeyCode::Enter => {
                    let text = buffer.trim().to_owned();
                    let command = match purpose.clone() {
                        TextPurpose::NewAlbum => Ok(Command::NewAlbum { title: text }),
                        TextPurpose::Caption(photo) => Ok(Command::Caption { photo, text }),
                        TextPurpose::FollowAddress => {
                            myko_photos_harness::parse_address(&text).map(Command::FollowAddress)
                        }
                    };
                    view.input = Input::Keys;
                    return match command {
                        Ok(command) => KeyAction::Run(vec![command]),
                        Err(error) => {
                            view.status = format!("error: {error}");
                            KeyAction::None
                        }
                    };
                }
                _ => {}
            }
            return KeyAction::None;
        }
        Input::PickPeer { choices, index } => {
            match key.code {
                KeyCode::Up => *index = index.saturating_sub(1),
                KeyCode::Down => {
                    *index = index.saturating_add(1).min(choices.len().saturating_sub(1));
                }
                KeyCode::Esc => view.input = Input::Keys,
                KeyCode::Enter => {
                    let choice = choices.get(*index).copied();
                    view.input = Input::Keys;
                    return choice.map_or(KeyAction::None, |device| {
                        KeyAction::Run(vec![Command::Follow(device)])
                    });
                }
                _ => {}
            }
            return KeyAction::None;
        }
        Input::Keys => {}
    }
    let selected_peer = snapshot.peers.get(view.peer);
    let peer_device = selected_peer.and_then(|peer| peer.name.parse::<PeerName>().ok());
    match key.code {
        KeyCode::Char('q') => KeyAction::Run(vec![Command::Quit]),
        KeyCode::Tab => {
            view.focus = match view.focus {
                Focus::Albums => Focus::Photos,
                Focus::Photos => Focus::Peers,
                Focus::Peers => Focus::Albums,
            };
            KeyAction::None
        }
        KeyCode::Up | KeyCode::Down => {
            let step = |at: usize| {
                if key.code == KeyCode::Up {
                    at.saturating_sub(1)
                } else {
                    at.saturating_add(1)
                }
            };
            match view.focus {
                Focus::Albums => {
                    view.album = step(view.album);
                    view.photo = 0;
                }
                Focus::Photos => view.photo = step(view.photo),
                Focus::Peers => view.peer = step(view.peer),
            }
            view.clamp(snapshot);
            KeyAction::None
        }
        KeyCode::Char('n') => {
            view.input = Input::Text {
                purpose: TextPurpose::NewAlbum,
                buffer: String::new(),
            };
            KeyAction::None
        }
        KeyCode::Char('a') => {
            if let Some(row) = snapshot.albums.get(view.album) {
                KeyAction::Run(vec![
                    Command::UseAlbum(row.album.id.clone()),
                    Command::Add(PhotoSource::NextFromFolder),
                ])
            } else {
                "make an album first (n)".clone_into(&mut view.status);
                KeyAction::None
            }
        }
        KeyCode::Char('c') => {
            if let Some(row) = view.selected_photo(snapshot) {
                view.input = Input::Text {
                    purpose: TextPurpose::Caption(row.photo.id.clone()),
                    buffer: row.photo.caption.clone(),
                };
            }
            KeyAction::None
        }
        KeyCode::Char('v') => view
            .selected_photo(snapshot)
            .map_or(KeyAction::None, |row| {
                let favorite = match row.photo.favorite {
                    Favorite::Marked => Favorite::NotMarked,
                    Favorite::NotMarked => Favorite::Marked,
                };
                KeyAction::Run(vec![Command::Favorite {
                    photo: row.photo.id.clone(),
                    favorite,
                }])
            }),
        KeyCode::Char('t') => KeyAction::Run(vec![Command::Thumbs]),
        KeyCode::Char('f') => KeyAction::PickPeer,
        KeyCode::Char('w') => KeyAction::Run(vec![Command::Whoami]),
        KeyCode::Char('p') => {
            view.input = Input::Text {
                purpose: TextPurpose::FollowAddress,
                buffer: String::new(),
            };
            KeyAction::None
        }
        KeyCode::Char(' ') => peer_device.map_or(KeyAction::None, |device| {
            let next = match selected_peer.map(|peer| peer.copying) {
                Some(Copying::On) => Copying::Off,
                _ => Copying::On,
            };
            KeyAction::Run(vec![Command::Copying(device, next)])
        }),
        KeyCode::Char('u') => peer_device.map_or(KeyAction::None, |device| {
            KeyAction::Run(vec![Command::Unfollow(device)])
        }),
        _ => KeyAction::None,
    }
}

fn panel(title: &str, focused: bool) -> Block<'_> {
    let style = if focused {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new()
    };
    Block::bordered().title(title).border_style(style)
}

/// Draws the whole screen.
#[allow(clippy::too_many_lines)]
pub fn render(frame: &mut Frame<'_>, snapshot: &Snapshot, view: &View) {
    let [header, body, status, legend] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(6),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let thumbs = match view.thumbs {
        ThumbMode::Manual => "thumbs: manual",
        ThumbMode::Auto => "thumbs: auto (stand-in for claims, not built)",
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                format!("photos · {}", view.device),
                Style::new().add_modifier(Modifier::BOLD),
            ),
            Span::raw(if view.device == Device::Tv {
                " · screen stand-in: shows what it follows, temporary copy deleted on quit"
                    .to_owned()
            } else {
                format!(" · role {:?} (label only) · {thumbs}", view.device.role()).to_lowercase()
            }),
        ])),
        header,
    );

    // NOTE(ts): several nodes are usually tiled into one terminal, so the screen
    // gives up the preview and narrows the side panels before it hides anything else.
    let (left_width, preview_width) = match body.width {
        110.. => (28, 34),
        84..110 => (26, 20),
        _ => (22, 0),
    };
    let peers_height = if body.height >= 16 {
        8
    } else {
        let wanted = u16::try_from(snapshot.peers.len())
            .unwrap_or(u16::MAX)
            .saturating_add(2);
        wanted.clamp(3, (body.height / 2).max(3))
    };
    let [left, middle, right] = Layout::horizontal([
        Constraint::Length(left_width),
        Constraint::Min(20),
        Constraint::Length(preview_width),
    ])
    .areas(body);
    let [albums_area, peers_area] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(peers_height)]).areas(left);

    let albums: Vec<ListItem<'_>> = snapshot
        .albums
        .iter()
        .map(|row| ListItem::new(format!("{} ({})", row.album.title, row.photos.len())))
        .collect();
    let mut album_state =
        ListState::default().with_selected((!albums.is_empty()).then_some(view.album));
    frame.render_stateful_widget(
        List::new(albums)
            .block(panel("Albums", view.focus == Focus::Albums))
            .highlight_symbol("> "),
        albums_area,
        &mut album_state,
    );

    let peers: Vec<ListItem<'_>> = snapshot
        .peers
        .iter()
        .map(|peer| ListItem::new(format!("{} copying {}", peer.name, peer.copying)))
        .collect();
    let mut peer_state =
        ListState::default().with_selected((!peers.is_empty()).then_some(view.peer));
    frame.render_stateful_widget(
        List::new(peers)
            .block(panel("Peers (following)", view.focus == Focus::Peers))
            .highlight_symbol("> "),
        peers_area,
        &mut peer_state,
    );

    let photos = snapshot
        .albums
        .get(view.album)
        .map(|row| row.photos.as_slice())
        .unwrap_or_default();
    let rows: Vec<Row<'_>> = photos
        .iter()
        .map(|row| {
            Row::new(vec![
                Cell::from(match row.photo.favorite {
                    Favorite::Marked => format!("* {}", row.photo.caption),
                    Favorite::NotMarked => row.photo.caption.clone(),
                }),
                Cell::from(format!("{}x{}", row.photo.width, row.photo.height)),
                Cell::from(if row.thumbnail.is_some() {
                    "thumb"
                } else {
                    "-"
                }),
                Cell::from(format!("{}/{}", row.chunks_held, row.photo.original.len())),
            ])
        })
        .collect();
    let mut photo_state =
        TableState::default().with_selected((!rows.is_empty()).then_some(view.photo));
    frame.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Min(16),
                Constraint::Length(10),
                Constraint::Length(6),
                Constraint::Length(8),
            ],
        )
        .header(
            Row::new(vec!["caption", "size", "thumb", "chunks"])
                .style(Style::new().add_modifier(Modifier::BOLD)),
        )
        .block(panel("Photos", view.focus == Focus::Photos))
        .highlight_symbol("> "),
        middle,
        &mut photo_state,
    );

    render_preview(frame, right, view.selected_photo(snapshot));

    let status_line = match &view.input {
        Input::Keys => view.status.clone(),
        Input::Text {
            purpose: TextPurpose::NewAlbum,
            buffer,
        } => format!("album title: {buffer}_  (enter to save, esc to cancel)"),
        Input::Text {
            purpose: TextPurpose::Caption(_),
            buffer,
        } => format!("caption: {buffer}_  (enter to save, esc to cancel)"),
        Input::Text {
            purpose: TextPurpose::FollowAddress,
            buffer,
        } => format!(
            "paste a myko1: address ({} characters so far)  (enter to follow, esc to cancel)",
            buffer.len()
        ),
        Input::PickPeer { choices, index } if choices.is_empty() => {
            let _ = index;
            "no other .peer files in the mesh dir yet (esc)".to_owned()
        }
        Input::PickPeer { choices, index } => {
            let names: Vec<String> = choices
                .iter()
                .enumerate()
                .map(|(at, device)| {
                    if at == *index {
                        format!("[{device}]")
                    } else {
                        device.to_string()
                    }
                })
                .collect();
            format!("follow: {}  (up/down, enter, esc)", names.join(" "))
        }
    };
    frame.render_widget(
        Paragraph::new(status_line).style(Style::new().fg(Color::Yellow)),
        status,
    );
    frame.render_widget(
        Paragraph::new(if usize::from(legend.width) >= LEGEND.chars().count() {
            LEGEND
        } else {
            SHORT_LEGEND
        })
        .style(Style::new().fg(Color::DarkGray)),
        legend,
    );
}

fn render_preview(frame: &mut Frame<'_>, area: Rect, photo: Option<&PhotoRow>) {
    let block = panel("Preview", false);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let message = match photo {
        None => "no photo selected",
        Some(row) => match &row.thumbnail {
            None if row.complete() => "no thumbnail yet (t)",
            None => "waiting for chunks",
            Some(bytes) => match images::half_blocks(bytes, inner.width, inner.height) {
                Ok(cells) => {
                    let buffer = frame.buffer_mut();
                    for (dy, line) in (0_u16..).zip(&cells) {
                        for (dx, half) in (0_u16..).zip(line) {
                            let at = (inner.x.saturating_add(dx), inner.y.saturating_add(dy));
                            if let Some(cell) = buffer.cell_mut(at) {
                                let [r, g, b] = half.top;
                                let [br, bg, bb] = half.bottom;
                                cell.set_char('▀')
                                    .set_fg(Color::Rgb(r, g, b))
                                    .set_bg(Color::Rgb(br, bg, bb));
                            }
                        }
                    }
                    return;
                }
                Err(_) => "thumbnail does not decode",
            },
        },
    };
    frame.render_widget(Paragraph::new(message), inner);
}
