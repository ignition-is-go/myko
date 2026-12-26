//! A type that says it came from a crate which its check does not link. Alone
//! in its process, because this test is a crate of that kind.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::process::Command;

use myko::{
    prelude::*,
    stored::{StoredTypes, check_crate},
};
use serde_json::Value;

fn read(_: &str, value: Value) -> Option<Value> {
    Some(value)
}

#[myko_item(was("elsewhere/Badge", until = 3, reads(1..=2 = read)))]
pub struct Label {
    pub text: String,
}

myko::submit! {
    StoredTypes {
        package: "myko-node-store",
        version: "1.0.0",
        text: "",
        gone: &[],
        optional: &[],
    }
}

#[test]
#[ignore = "the test below runs it in a process with its own environment"]
fn child() {
    let folder = std::env::var("CHECKED_FOLDER").unwrap();
    let said = check_crate(env!("CARGO_PKG_NAME"), &folder);
    println!(
        "\nSAID {}",
        said.err().unwrap_or_default().replace('\n', " ")
    );
}

#[test]
fn a_type_that_came_from_a_crate_which_nobody_shows_is_not_recorded() {
    let folder = common::folder("check-unnamed");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("stored-types.txt"), "").unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--ignored", "--nocapture"])
        .env("CHECKED_FOLDER", &folder)
        .env("MYKO_STORED_TYPES", "write")
        .output()
        .unwrap();
    let text = std::fs::read_to_string(folder.join("stored-types.txt")).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    let mut lines = said.lines();
    let said = lines.find_map(|line| line.strip_prefix("SAID ")).unwrap();
    assert!(said.contains("Label says it was elsewhere/Badge"), "{said}");
    assert!(said.contains("does not link elsewhere"), "{said}");
    assert_eq!(text, "", "it was recorded all the same");
}
