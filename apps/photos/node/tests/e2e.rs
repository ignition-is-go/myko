//! Two real `photos --headless` processes on one mesh dir, driven line by line.
#![allow(clippy::expect_used, clippy::panic)]

mod common;

use std::{
    io::{BufRead as _, BufReader, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

struct Headless {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Headless {
    fn start(device: &str, mesh: &Path, photos: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_photos"))
            .args(["run", "--device", device, "--headless", "--mesh-dir"])
            .arg(mesh)
            .arg("--photos-dir")
            .arg(photos)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn photos");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    /// Sends one command and returns its reply, which must start with `ok `.
    fn ok(&mut self, line: &str) -> String {
        writeln!(self.stdin, "{line}").expect("write command");
        let mut reply = String::new();
        self.stdout.read_line(&mut reply).expect("read reply");
        let reply = reply.trim().to_owned();
        assert!(reply.starts_with("ok "), "{line:?} answered {reply:?}");
        reply
    }

    fn quit(mut self) {
        assert_eq!(self.ok("quit"), "ok bye");
        assert!(self.child.wait().expect("wait").success());
    }
}

impl Drop for Headless {
    fn drop(&mut self) {
        // NOTE(ts): a failed assertion must not leave a node process running.
        let _ = self.child.kill();
    }
}

#[test]
fn photo_travels_gets_a_thumbnail_comes_back_and_survives_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mesh = dir.path().join("mesh");
    let photos: PathBuf = dir.path().join("photos");
    std::fs::create_dir_all(&photos).expect("photos dir");
    std::fs::write(photos.join("gradient.png"), common::gradient_png(320, 200)).expect("write png");
    std::fs::write(photos.join("second.png"), common::gradient_png(200, 320)).expect("write png");

    let mut laptop = Headless::start("laptop", &mesh, &photos);
    let mut home = Headless::start("home-box", &mesh, &photos);

    let album = laptop.ok("album new Holiday");
    let album_id = album
        .split_whitespace()
        .nth(2)
        .expect("album id")
        .to_owned();
    let added = laptop.ok(&format!("add {}", photos.join("gradient.png").display()));
    assert!(added.contains("320x200"), "{added}");
    let photo_id = added
        .split_whitespace()
        .nth(2)
        .expect("photo id")
        .to_owned();

    home.ok("follow laptop");
    home.ok("wait complete 1");
    let listed = home.ok("ls");
    assert!(
        listed.contains(&photo_id) && listed.contains("thumb no"),
        "{listed}"
    );
    assert_eq!(home.ok("thumbs"), "ok thumbs made 1 waiting 0");

    laptop.ok("follow home-box");
    laptop.ok("wait thumbs 1");
    assert_eq!(laptop.ok("peers"), "ok home-box copying on");

    laptop.quit();
    let mut laptop = Headless::start("laptop", &mesh, &photos);
    let listed = laptop.ok("ls");
    assert!(
        listed.contains(&album_id) && listed.contains("\"Holiday\"") && listed.contains(&photo_id),
        "laptop lost its data across restart: {listed}"
    );
    assert!(listed.contains("thumb yes"), "{listed}");

    // NOTE(ts): the restarted laptop binds a new port; the home box must re-point at it from laptop.peer.
    laptop.ok(&format!("album use {album_id}"));
    laptop.ok("add next");
    home.ok("wait complete 2");

    laptop.quit();
    home.quit();
}

/// The same file added to two albums stays in both, and saves answer and travel quickly.
///
/// NOTE(ts): item ids are unique across a node, so a photo id that ignored its album moved the
/// photo out of the first album; and the screen's refresh used to replay the whole history, which
/// made a save take seconds to show. The time limits are loose so a busy machine still passes.
#[test]
fn one_photo_in_two_albums_stays_in_both_and_saves_are_prompt() {
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().expect("tempdir");
    let mesh = dir.path().join("mesh");
    let photos: PathBuf = dir.path().join("photos");
    std::fs::create_dir_all(&photos).expect("photos dir");
    std::fs::write(photos.join("gradient.png"), common::gradient_png(320, 200)).expect("write png");

    let mut laptop = Headless::start("laptop", &mesh, &photos);
    let mut home = Headless::start("home-box", &mesh, &photos);
    // The laptop has published its `.peer` file once it answers its first command.
    laptop.ok("album new First");
    home.ok("follow laptop");
    laptop.ok("add next");
    let started = Instant::now();
    laptop.ok("album new Second");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a new album took {:?} to save",
        started.elapsed()
    );
    // The second album is now the current one, so the next add goes into it.
    laptop.ok("add next");

    let listing = laptop.ok("ls");
    let albums: Vec<&str> = listing.split(" | ").collect();
    assert_eq!(albums.len(), 2, "{listing}");
    for album in &albums {
        assert!(
            album.contains("\"gradient\""),
            "an album lost its photo: {listing}"
        );
    }

    let started = Instant::now();
    home.ok("wait albums 2");
    home.ok("wait complete 2");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "two albums took {:?} to reach the home box",
        started.elapsed()
    );
    let copied = home.ok("ls");
    assert_eq!(copied.matches("\"gradient\"").count(), 2, "{copied}");

    laptop.quit();
    home.quit();
}
