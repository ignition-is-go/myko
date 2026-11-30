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

    /// Sends one command and returns its reply, which must be a refusal.
    fn err(&mut self, line: &str) -> String {
        writeln!(self.stdin, "{line}").expect("write command");
        let mut reply = String::new();
        self.stdout.read_line(&mut reply).expect("read reply");
        let reply = reply.trim().to_owned();
        assert!(reply.starts_with("err "), "{line:?} answered {reply:?}");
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

/// The third word of a reply such as `ok album <id> "title"` or `ok added <id> ...`.
fn third(reply: &str) -> String {
    reply
        .split_whitespace()
        .nth(2)
        .expect("an id in the reply")
        .to_owned()
}

/// Polls `ls` on `node` until it contains `text`.
fn until_listed(node: &mut Headless, text: &str) -> String {
    let deadline = std::time::Instant::now()
        .checked_add(std::time::Duration::from_secs(30))
        .expect("deadline");
    loop {
        let listed = node.ok("ls");
        if listed.contains(text) {
            return listed;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never listed {text:?}: {listed}"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

#[test]
fn shared_album_travels_gets_a_thumbnail_changes_come_back_and_survive_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mesh = dir.path().join("mesh");
    let photos: PathBuf = dir.path().join("photos");
    std::fs::create_dir_all(&photos).expect("photos dir");
    std::fs::write(photos.join("gradient.png"), common::gradient_png(320, 200)).expect("write png");
    std::fs::write(photos.join("second.png"), common::gradient_png(200, 320)).expect("write png");

    let mut laptop = Headless::start("laptop", &mesh, &photos);
    let mut home = Headless::start("home-box", &mesh, &photos);
    // NOTE(ts): a node has published its `.peer` file once it answers its first command.
    home.ok("me new Grace");
    assert!(
        laptop.ok("who").contains("acts for nobody"),
        "a new node acts for nobody"
    );
    laptop.ok("me new Ada");

    let album = third(&laptop.ok("album new Holiday"));
    let added = laptop.ok(&format!("add {}", photos.join("gradient.png").display()));
    assert!(added.contains("320x200"), "{added}");
    let photo = third(&added);

    home.ok("link laptop");
    assert!(
        home.ok("offered").contains("nothing offered"),
        "a link alone shows nothing"
    );
    assert_eq!(home.ok("ls"), "ok no albums", "a link alone copies nothing");

    laptop.ok(&format!("share {album} home-box change"));
    home.ok("wait offered 1");
    let offered = home.ok("offered");
    assert!(
        offered.contains(&album) && offered.contains("\"Holiday\" from Ada not-watching"),
        "{offered}"
    );
    home.ok(&format!("watch {album}"));
    home.ok("wait complete 1");
    home.ok("wait thumbs 1");
    let listed = home.ok("ls");
    assert!(
        listed.contains(&photo) && listed.contains("thumb yes") && listed.contains("watching"),
        "{listed}"
    );

    // The laptop shared once and the home box watched once; nothing is shared back.
    home.ok(&format!("caption {photo} sunset"));
    until_listed(&mut laptop, "\"sunset\"");
    assert!(
        laptop.ok("peers").starts_with("ok Grace's node "),
        "the laptop lists the home box by whom it acts for"
    );

    laptop.quit();
    let mut laptop = Headless::start("laptop", &mesh, &photos);
    let listed = laptop.ok("ls");
    assert!(
        listed.contains(&album)
            && listed.contains("\"Holiday\"")
            && listed.contains(&photo)
            && listed.contains("thumb yes")
            && listed.contains("\"sunset\""),
        "laptop lost its data across restart: {listed}"
    );

    // NOTE(ts): the restarted laptop binds a new port; the home box must re-point at it from laptop.peer.
    laptop.ok(&format!("album use {album}"));
    laptop.ok("add next");
    home.ok("wait complete 2");
    home.ok("wait thumbs 2");

    laptop.quit();
    home.quit();
}

/// The same file added to two albums is one photo in both, and saves answer and travel quickly.
///
/// NOTE(ts): the time limits are loose so a busy machine still passes.
#[test]
fn one_photo_in_two_albums_is_one_photo_and_saves_are_prompt() {
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().expect("tempdir");
    let mesh = dir.path().join("mesh");
    let photos: PathBuf = dir.path().join("photos");
    std::fs::create_dir_all(&photos).expect("photos dir");
    std::fs::write(photos.join("gradient.png"), common::gradient_png(320, 200)).expect("write png");

    let mut laptop = Headless::start("laptop", &mesh, &photos);
    let mut home = Headless::start("home-box", &mesh, &photos);
    home.ok("me new Grace");
    laptop.ok("me new Ada");
    let first = third(&laptop.ok("album new First"));
    laptop.ok("add next");
    let started = Instant::now();
    let second = third(&laptop.ok("album new Second"));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a new album took {:?} to save",
        started.elapsed()
    );
    // The second album is now the current one, so the next add goes into it.
    let placed = laptop.ok("add next");
    assert!(placed.starts_with("ok placed "), "{placed}");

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
    laptop.ok(&format!("share {first} home-box watch"));
    laptop.ok(&format!("share {second} home-box watch"));
    home.ok("link laptop");
    home.ok("wait offered 2");
    home.ok(&format!("watch {first}"));
    home.ok(&format!("watch {second}"));
    home.ok("wait albums 2");
    home.ok("wait complete 1");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "two albums took {:?} to reach the home box",
        started.elapsed()
    );
    let copied = until_listed(&mut home, "Second");
    assert_eq!(copied.matches("\"gradient\"").count(), 2, "{copied}");
    assert!(home.ok("wait photos 1").contains("have 1 photos"));

    laptop.quit();
    home.quit();
}

/// A second node of the same person lists her albums with nothing shared, and keeps one when
/// it chooses to.
#[test]
fn my_own_node_lists_my_albums_with_nothing_shared() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mesh = dir.path().join("mesh");
    let photos: PathBuf = dir.path().join("photos");
    std::fs::create_dir_all(&photos).expect("photos dir");
    std::fs::write(photos.join("gradient.png"), common::gradient_png(320, 200)).expect("write png");

    let mut laptop = Headless::start("laptop", &mesh, &photos);
    let mut phone = Headless::start("phone", &mesh, &photos);
    phone.ok("peers");
    // An album made before the laptop acted for anyone is adopted when it starts.
    let album = third(&laptop.ok("album new Holiday"));
    laptop.ok("add next");
    laptop.ok("me new Ada");

    phone.ok("me join laptop");
    laptop.ok("vouch phone");
    phone.ok("wait nodes 2");
    let who = phone.ok("who");
    assert!(
        who.contains("me \"Ada\"") && who.contains("(this node)"),
        "{who}"
    );
    assert!(
        laptop
            .err(&format!("share {album} phone watch"))
            .contains("need no sharing"),
        "sharing with a node of your own is refused"
    );

    phone.ok("wait albums 1");
    let listed = phone.ok("ls");
    assert!(
        listed.contains(&album) && listed.contains("not-watching") && listed.ends_with("[]"),
        "the phone lists the album and keeps nothing of it yet: {listed}"
    );
    assert!(phone.ok("offered").contains("nothing offered"));
    phone.ok(&format!("watch {album}"));
    phone.ok("wait complete 1");

    let made_on_phone = third(&phone.ok("album new From the phone"));
    until_listed(&mut laptop, &made_on_phone);

    laptop.quit();
    phone.quit();
}
