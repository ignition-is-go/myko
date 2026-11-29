//! A person-usable node for the photos test application: a terminal UI and a line-oriented headless mode,
//! both driving one durable `myko_node::Node` through the same [`command::Command`] set.

pub mod app;
pub mod command;
pub mod images;
#[cfg(feature = "terminal")]
pub mod ui;

use std::time::Duration;

#[cfg(feature = "terminal")]
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use tokio::io::{AsyncBufReadExt as _, BufReader};

use app::{App, Reply, ThumbMode};
use command::Command;
#[cfg(feature = "terminal")]
use ui::{Input, KeyAction, View};

const TICK: Duration = Duration::from_millis(300);
const PEER_REFRESH_TICKS: u32 = 7;

/// Auto-thumbs pass, shared by both loops. Returns a status line when it did something.
#[cfg(feature = "terminal")]
fn select_current_album(app: &App, view: &mut View) {
    let Ok(snapshot) = app.snapshot() else {
        return;
    };
    let current = snapshot
        .albums
        .iter()
        .position(|row| Some(&row.album.id) == app.current_album());
    if let Some(index) = current {
        view.album = index;
        view.photo = 0;
    }
}

async fn auto_thumbs(app: &App) -> Option<String> {
    if app.thumbs != ThumbMode::Auto {
        return None;
    }
    match app.make_thumbnails().await {
        Ok((0, _)) => None,
        Ok((made, waiting)) => Some(format!("auto-thumbs made {made} waiting {waiting}")),
        Err(error) => Some(format!("auto-thumbs failed: {error}")),
    }
}

/// Reads one command per stdin line and prints one `ok ...` or `err ...` line per command.
///
/// # Errors
///
/// Returns an error if stdin cannot be read.
pub async fn run_headless(mut app: App) -> Result<(), String> {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut tick = tokio::time::interval(TICK);
    let mut ticks = 0_u32;
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line.map_err(|error| error.to_string())? else { break };
                if line.trim().is_empty() {
                    continue;
                }
                match Command::parse(&line) {
                    Err(error) => println!("err {error}"),
                    Ok(command) => match app.run(command).await {
                        Ok(Reply::Line(text)) => println!("ok {text}"),
                        Ok(Reply::Quit) => {
                            println!("ok bye");
                            break;
                        }
                        Err(error) => println!("err {error}"),
                    },
                }
            }
            _ = tick.tick() => {
                ticks = ticks.wrapping_add(1);
                // NOTE(ts): auto-thumbs and peer refresh report on stderr so stdout stays one reply per command.
                if let Some(text) = auto_thumbs(&app).await {
                    eprintln!("{text}");
                }
                if ticks.is_multiple_of(PEER_REFRESH_TICKS) && let Err(error) = app.refresh_peer_addresses().await {
                    eprintln!("peer refresh failed: {error}");
                }
            }
        }
    }
    app.shutdown().await
}

/// Runs the full-screen terminal UI until `q`.
///
/// # Errors
///
/// Returns an error if the terminal cannot be drawn or the node fails to shut down.
#[cfg(feature = "terminal")]
pub async fn run_terminal(mut app: App) -> Result<(), String> {
    let (keys_tx, mut keys) = tokio::sync::mpsc::unbounded_channel();
    // NOTE(ts): a detached thread, not spawn_blocking, so a pending `read` cannot hold up runtime shutdown.
    std::thread::spawn(move || {
        while let Ok(event) = event::read() {
            if keys_tx.send(event).is_err() {
                break;
            }
        }
    });
    let mut terminal = ratatui::init();
    let result = terminal_loop(&mut app, &mut terminal, &mut keys).await;
    ratatui::restore();
    let shutdown = app.shutdown().await;
    result.and(shutdown)
}

#[cfg(feature = "terminal")]
async fn terminal_loop(
    app: &mut App,
    terminal: &mut ratatui::DefaultTerminal,
    keys: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
) -> Result<(), String> {
    let mut view = View::new(app.device, app.thumbs);
    let mut tick = tokio::time::interval(TICK);
    let mut ticks = 0_u32;
    loop {
        // NOTE(ts): live updates come from re-reading the node's local copy every tick; incoming replicated
        // items land in that copy, so the next frame shows them without any UI-side store.
        let snapshot = app.snapshot()?;
        view.clamp(&snapshot);
        terminal
            .draw(|frame| ui::render(frame, &snapshot, &view))
            .map_err(|error| error.to_string())?;
        tokio::select! {
            event = keys.recv() => {
                let Some(event) = event else { return Ok(()) };
                let Event::Key(key) = event else { continue };
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match ui::on_key(&mut view, &snapshot, key) {
                    KeyAction::None => {}
                    KeyAction::PickPeer => {
                        view.input = Input::PickPeer { choices: app.published_peers(), index: 0 };
                    }
                    KeyAction::Run(commands) => {
                        let made_album = commands
                            .iter()
                            .any(|command| matches!(command, Command::NewAlbum { .. }));
                        for command in commands {
                            let shows_address = matches!(command, Command::Whoami);
                            match app.run(command).await {
                                // NOTE(ts): an address is far longer than the status line,
                                // so it is also written to a file that can be copied from.
                                Ok(Reply::Line(text)) if shows_address => {
                                    view.status = app.save_address(&text);
                                }
                                Ok(Reply::Line(text)) => view.status = text,
                                Ok(Reply::Quit) => return Ok(()),
                                Err(error) => {
                                    view.status = format!("error: {error}");
                                    break;
                                }
                            }
                        }
                        // NOTE(ts): a new album becomes the selected one, so the next
                        // "add photo" goes into it and not into whichever was selected before.
                        if made_album {
                            select_current_album(app, &mut view);
                        }
                    }
                }
            }
            _ = tick.tick() => {
                ticks = ticks.wrapping_add(1);
                if let Some(text) = auto_thumbs(app).await {
                    view.status = text;
                }
                if ticks.is_multiple_of(PEER_REFRESH_TICKS) && let Err(error) = app.refresh_peer_addresses().await {
                    view.status = format!("peer refresh failed: {error}");
                }
            }
        }
    }
}
