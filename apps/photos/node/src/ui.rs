//! Terminal screen: a pure render of a [`Snapshot`] plus key handling that yields [`Command`]s.

use myko_photos_core::{AlbumId, Device, Favorite, PhotoId};
use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, List, ListItem, ListState, Paragraph, Row, Table, TableState},
};

use crate::{
    app::{ActsFor, AlbumRow, OfferedRow, PhotoRow, Snapshot, Thumbnailing, Watching},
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
    LinkAddress,
    /// What to call the principal this node starts.
    MyName,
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
    pub focus: Focus,
    pub album: usize,
    pub photo: usize,
    pub peer: usize,
    pub input: Input,
    pub status: String,
}

impl View {
    #[must_use]
    pub fn new(device: Device) -> Self {
        Self {
            device,
            focus: Focus::Albums,
            album: 0,
            photo: 0,
            peer: 0,
            input: Input::Keys,
            status: "ready".to_owned(),
        }
    }

    fn selected_album<'a>(&self, snapshot: &'a Snapshot) -> Option<AlbumPick<'a>> {
        album_list(snapshot).into_iter().nth(self.album)
    }

    fn selected_photo<'a>(&self, snapshot: &'a Snapshot) -> Option<&'a PhotoRow> {
        match self.selected_album(snapshot)? {
            AlbumPick::Held(row) => row.photos.get(self.photo),
            AlbumPick::Offered(_) => None,
        }
    }

    /// Keeps selections inside the lists after data changes underneath them.
    pub fn clamp(&mut self, snapshot: &Snapshot) {
        let last = |len: usize| len.saturating_sub(1);
        self.album = self.album.min(last(album_list(snapshot).len()));
        let photos = match self.selected_album(snapshot) {
            Some(AlbumPick::Held(row)) => row.photos.len(),
            _ => 0,
        };
        self.photo = self.photo.min(last(photos));
        self.peer = self.peer.min(last(snapshot.peers.len()));
    }
}

/// One line of the albums panel: an album this node holds, or one a peer offers that it does not hold yet.
#[derive(Debug, Clone, Copy)]
pub enum AlbumPick<'a> {
    Held(&'a AlbumRow),
    Offered(&'a OfferedRow),
}

impl AlbumPick<'_> {
    fn id(self) -> AlbumId {
        match self {
            Self::Held(row) => row.id.clone(),
            Self::Offered(offer) => offer.album.clone(),
        }
    }

    const fn watch(self) -> Watching {
        match self {
            Self::Held(row) => row.watch,
            Self::Offered(offer) => offer.watch,
        }
    }
}

#[must_use]
pub fn album_list(snapshot: &Snapshot) -> Vec<AlbumPick<'_>> {
    snapshot
        .albums
        .iter()
        .map(AlbumPick::Held)
        .chain(
            snapshot
                .not_held_offers()
                .into_iter()
                .map(AlbumPick::Offered),
        )
        .collect()
}

/// What a key asks the event loop to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyAction {
    None,
    Run(Vec<Command>),
    /// Open the link picker; the loop fills it from the `.peer` files present.
    PickPeer,
}

pub const LEGEND: &str = "m me · j join · y vouch peer · n new album · a add next photo · c caption · v favourite · w watch/unwatch · s share with peer · l link · p paste address · i my address · u unlink · tab focus · q quit";
/// The same keys, short enough for a pane a third of a terminal wide.
pub const SHORT_LEGEND: &str =
    "m me · j join · y vouch · n album · a add · c caption · w watch · s share · l/p link · q quit";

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
                        TextPurpose::LinkAddress => myko_photos_harness::parse_address(&text)
                            .map(|descriptor| Command::Link(PeerName::Address(descriptor))),
                        TextPurpose::MyName => Ok(Command::MeNew { name: text }),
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
                        KeyAction::Run(vec![Command::Link(PeerName::Device(device))])
                    });
                }
                _ => {}
            }
            return KeyAction::None;
        }
        Input::Keys => {}
    }
    let selected_peer = snapshot
        .peers
        .get(view.peer)
        .map(|peer| PeerName::Endpoint(peer.short.clone()));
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
            if let Some(AlbumPick::Held(row)) = view.selected_album(snapshot) {
                KeyAction::Run(vec![
                    Command::UseAlbum(row.id.clone()),
                    Command::Add(PhotoSource::NextFromFolder),
                ])
            } else {
                "pick an album this node holds, or make one (n)".clone_into(&mut view.status);
                KeyAction::None
            }
        }
        KeyCode::Char('c') => {
            if let Some(row) = view.selected_photo(snapshot) {
                view.input = Input::Text {
                    purpose: TextPurpose::Caption(row.id.clone()),
                    buffer: row.caption.clone(),
                };
            }
            KeyAction::None
        }
        KeyCode::Char('v') => view
            .selected_photo(snapshot)
            .map_or(KeyAction::None, |row| {
                let favorite = match row.favorite {
                    Favorite::Marked => Favorite::NotMarked,
                    Favorite::NotMarked => Favorite::Marked,
                };
                KeyAction::Run(vec![Command::Favorite {
                    photo: row.id.clone(),
                    favorite,
                }])
            }),
        KeyCode::Char('w') => view
            .selected_album(snapshot)
            .map_or(KeyAction::None, |album| {
                KeyAction::Run(vec![match album.watch() {
                    Watching::Watched => Command::Unwatch(album.id()),
                    Watching::NotWatched => Command::Watch(album.id()),
                }])
            }),
        KeyCode::Char('s') => {
            if let (Some(AlbumPick::Held(row)), Some(peer)) =
                (view.selected_album(snapshot), selected_peer)
            {
                KeyAction::Run(vec![Command::Share {
                    album: row.id.clone(),
                    peer,
                    role: myko_photos_harness::PermissionRole::Full,
                }])
            } else {
                "select an album this node holds and a linked peer (tab) to share with"
                    .clone_into(&mut view.status);
                KeyAction::None
            }
        }
        KeyCode::Char('l') => KeyAction::PickPeer,
        KeyCode::Char('i') => KeyAction::Run(vec![Command::Whoami]),
        KeyCode::Char('p') => {
            view.input = Input::Text {
                purpose: TextPurpose::LinkAddress,
                buffer: String::new(),
            };
            KeyAction::None
        }
        KeyCode::Char('u') => selected_peer.map_or(KeyAction::None, |peer| {
            KeyAction::Run(vec![Command::Unlink(peer)])
        }),
        KeyCode::Char('m') => {
            view.input = Input::Text {
                purpose: TextPurpose::MyName,
                buffer: String::new(),
            };
            KeyAction::None
        }
        KeyCode::Char('j') => KeyAction::Run(vec![Command::MeJoin(None)]),
        KeyCode::Char('y') => selected_peer.map_or(KeyAction::None, |peer| {
            KeyAction::Run(vec![Command::Vouch(peer)])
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
    let thumbs = match Thumbnailing::of(view.device) {
        Thumbnailing::Offers { cost } => format!("makes thumbnails at cost {cost}"),
        Thumbnailing::Declines => "makes no thumbnails".to_owned(),
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                format!("photos · {}", view.device),
                Style::new().add_modifier(Modifier::BOLD),
            ),
            Span::raw(snapshot.me.as_ref().map_or_else(
                || " · acts for nobody (m: start, j: join)".to_owned(),
                |me| format!(" · {} ({} nodes)", me.name, snapshot.nodes.len()),
            )),
            Span::raw(if view.device == Device::Tv {
                " · screen stand-in: shows what it watches, temporary copy deleted on quit"
                    .to_owned()
            } else {
                format!(
                    " · keeps {:?} (label only) · {thumbs}",
                    view.device.keeping()
                )
                .to_lowercase()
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

    let albums: Vec<ListItem<'_>> = album_list(snapshot)
        .into_iter()
        .map(|album| match album {
            AlbumPick::Held(row) => ListItem::new(match row.watch {
                Watching::Watched => format!("{} ({})", row.title, row.photos.len()),
                Watching::NotWatched => format!("{} ({}) not watched", row.title, row.photos.len()),
            }),
            AlbumPick::Offered(offer) => {
                ListItem::new(format!("{} from {} (w)", offer.title, offer.from))
                    .style(Style::new().fg(Color::DarkGray))
            }
        })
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
        .map(|peer| {
            let on = peer
                .hostname
                .as_ref()
                .map(|hostname| format!("@{hostname}"))
                .unwrap_or_default();
            let whose = match &peer.acts_for {
                ActsFor::Unknown => String::new(),
                ActsFor::Me => " · mine".to_owned(),
                ActsFor::WaitingToAccept => " · mine, waiting to accept".to_owned(),
                ActsFor::Other { name, .. } => format!(" · {name}"),
            };
            ListItem::new(format!("{}{on} {}{whose}", peer.name, peer.reach))
        })
        .collect();
    let mut peer_state =
        ListState::default().with_selected((!peers.is_empty()).then_some(view.peer));
    frame.render_stateful_widget(
        List::new(peers)
            .block(panel("Linked", view.focus == Focus::Peers))
            .highlight_symbol("> "),
        peers_area,
        &mut peer_state,
    );

    let photos = match view.selected_album(snapshot) {
        Some(AlbumPick::Held(row)) => row.photos.as_slice(),
        _ => &[],
    };
    let rows: Vec<Row<'_>> = photos
        .iter()
        .map(|row| {
            Row::new(vec![
                Cell::from(match row.favorite {
                    Favorite::Marked => format!("* {}", row.caption),
                    Favorite::NotMarked => row.caption.clone(),
                }),
                Cell::from(format!("{}x{}", row.width, row.height)),
                Cell::from(if row.thumbnail.is_some() {
                    "thumb"
                } else {
                    "-"
                }),
                Cell::from(format!(
                    "{}%",
                    row.original_held
                        .saturating_mul(100)
                        .checked_div(row.original_size)
                        .unwrap_or(100)
                )),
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
            Row::new(vec!["caption", "size", "thumb", "original"])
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
            purpose: TextPurpose::MyName,
            buffer,
        } => format!("your name: {buffer}_  (enter to start, esc to cancel)"),
        Input::Text {
            purpose: TextPurpose::LinkAddress,
            buffer,
        } => format!(
            "paste a myko1: address ({} characters so far)  (enter to link, esc to cancel)",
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
            format!("link: {}  (up/down, enter, esc)", names.join(" "))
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
            None if row.complete() => "no thumbnail yet",
            None => "waiting for the original",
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
