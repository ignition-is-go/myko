//! Four builds of one program, each with other majors of the crates that
//! define its stored types, as processes that open one store in turn.
//!
//! | | `one` | `two` | `three` | `four` |
//! | --- | --- | --- | --- | --- |
//! | `Plain` | | same | same | same |
//! | `Ranked` | | changed | changed | same |
//! | `Dropped` | | same | gone | gone |
//! | `Draft` | | changed | changed, and named `Page` | same |
//! | `Tag` | | same | of `fixture-tags`, and changed | same |
//! | `Mark` | of `fixture-first` | same | of `fixture-tags`, and changed | same |
//! | `Loose` | | changed without a reader | with the reader | same |
//! | `Extra` | | | | new, in the major that `three` has |
//! | `Early` | not linked | in a crate at 0 without a file | with one | same |
//!
//! `mixed` is no release. It links `fixture-first` with `Mark`, a crate that
//! takes `Mark` and `Tag` under other names, and a child of `Page`.
//!
//! `base`, `trial`, `last` and `next` link one other crate, `fixture-forms`,
//! whose source is `forms.rs`. Two of them give one major two forms.
//!
//! Each is a workspace of its own, because a workspace holds one version of a
//! package. They share one target folder, where cargo tells a crate of one
//! from that of another by its version. So no two have a crate at one version.

#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Mutex, PoisonError},
};

use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Build {
    One,
    Two,
    Three,
    Four,
    Mixed,
    Base,
    Trial,
    Last,
    Next,
}

pub const BUILDS: [Build; 4] = [Build::One, Build::Two, Build::Three, Build::Four];
pub const FORMS: [Build; 4] = [Build::Base, Build::Trial, Build::Last, Build::Next];

impl Build {
    pub const fn name(self) -> &'static str {
        match self {
            Self::One => "one",
            Self::Two => "two",
            Self::Three => "three",
            Self::Four => "four",
            Self::Mixed => "mixed",
            Self::Base => "base",
            Self::Trial => "trial",
            Self::Last => "last",
            Self::Next => "next",
        }
    }

    pub fn folder(self) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/builds")
            .join(self.name())
    }
}

/// Where cargo puts what this test is built from. The builds go there too, so
/// they share what they have in common.
fn target() -> PathBuf {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    tmp.parent().unwrap().to_path_buf()
}

/// The program of `build`, built once for each run of a test.
fn program(build: Build) -> PathBuf {
    static PROGRAMS: Mutex<BTreeMap<Build, PathBuf>> = Mutex::new(BTreeMap::new());
    let mut programs = PROGRAMS.lock().unwrap_or_else(PoisonError::into_inner);
    programs
        .entry(build)
        .or_insert_with(|| compiled(build))
        .clone()
}

fn compiled(build: Build) -> PathBuf {
    let folder = build.folder();
    // The versions this repository is locked to, so nothing is resolved anew.
    let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../Cargo.lock");
    std::fs::copy(lock, folder.join("Cargo.lock")).unwrap();
    let out = Command::new(env!("CARGO"))
        .args(["build", "--offline", "--quiet", "--manifest-path"])
        .arg(folder.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(target())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}: {}",
        build.name(),
        String::from_utf8_lossy(&out.stderr)
    );
    target()
        .join("debug")
        .join(format!("fixture-build-{}", build.name()))
}

/// A process of one build.
pub struct Running {
    child: Child,
    asks: ChildStdin,
    answers: BufReader<ChildStdout>,
}

impl Running {
    pub fn start(build: Build) -> Self {
        Self::with(build, &[])
    }

    pub fn with(build: Build, env: &[(&str, &str)]) -> Self {
        let mut child = Command::new(program(build))
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self {
            asks: child.stdin.take().unwrap(),
            answers: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    /// Sends a command and does not wait for its answer.
    pub fn send(&mut self, command: &Value) {
        writeln!(self.asks, "{command}").unwrap();
    }

    pub fn ask(&mut self, command: &Value) -> Result<Value, String> {
        self.send(command);
        let mut line = String::new();
        self.answers.read_line(&mut line).unwrap();
        let mut answer: Value = serde_json::from_str(&line)
            .unwrap_or_else(|_| panic!("the build stopped at {command}: {line}"));
        match answer["error"].take() {
            Value::Null => Ok(answer["ok"].take()),
            error => Err(error.as_str().unwrap().to_owned()),
        }
    }

    /// Opens the store, and answers with what a server got from it.
    pub fn open(&mut self, folder: &Path) -> Value {
        self.ask(&json!({ "do": "open", "folder": folder }))
            .unwrap()
    }

    pub fn set(&mut self, ty: &str, row: &Value) -> Result<Value, String> {
        self.ask(&json!({ "do": "set", "type": ty, "row": row }))
    }

    pub fn del(&mut self, ty: &str, id: &str) -> Result<Value, String> {
        self.ask(&json!({ "do": "set", "del": true, "type": ty, "row": { "id": id } }))
    }

    /// Writes one row in a transaction of a user.
    pub fn edit(&mut self, tx: &str, ty: &str, row: &Value, del: bool) -> Result<Value, String> {
        self.ask(&json!({ "do": "edit", "tx": tx, "type": ty, "row": row, "del": del }))
    }

    /// Undoes the transaction `tx` in another one, `by`.
    pub fn undo(&mut self, tx: &str, by: &str) -> Result<Value, String> {
        self.ask(&json!({ "do": "undo", "tx": tx, "by": by }))
    }

    pub fn close(&mut self) {
        self.ask(&json!({ "do": "close" })).unwrap();
    }

    /// Ends the process as a power cut does.
    pub fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}
