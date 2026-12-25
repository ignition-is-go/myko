//! What the environment says about a store's limits. Each case is a process of
//! its own, because a process cannot change its environment safely.
#![allow(clippy::unwrap_used, clippy::print_stdout)]

use std::{process::Command, time::Duration};

use myko_node_store::{
    FLUSH_TIMEOUT_ENV, MAX_PENDING_ENV, RETRY_DELAY_ENV, STALL_TIMEOUT_ENV, StoreOptions,
    TOGETHER_ENV,
};

#[test]
#[ignore = "runs as the process whose environment is read"]
fn child() {
    match StoreOptions::from_env() {
        Ok(options) => println!("\nREAD {options:?}"),
        Err(error) => println!("\nREAD {error}"),
    }
}

/// What a process with only these of the variables reads.
fn read(set: &[(&str, &str)]) -> String {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["child", "--exact", "--ignored", "--nocapture"]);
    for name in [
        FLUSH_TIMEOUT_ENV,
        MAX_PENDING_ENV,
        RETRY_DELAY_ENV,
        STALL_TIMEOUT_ENV,
        TOGETHER_ENV,
    ] {
        child.env_remove(name);
    }
    let out = child.envs(set.iter().copied()).output().unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("READ ").map(str::to_owned))
        .unwrap()
}

#[test]
fn the_limits_come_from_the_environment_and_0_turns_each_off() {
    let ten = Some(Duration::from_secs(10));
    let or = StoreOptions::default();
    assert_eq!((or.flush_limit, or.stall_limit), (ten, ten));
    assert_eq!(read(&[]), format!("{or:?}"));
    let three = StoreOptions {
        stall_limit: Some(Duration::from_secs(3)),
        ..or
    };
    assert_eq!(read(&[(STALL_TIMEOUT_ENV, "3")]), format!("{three:?}"));
    let half = StoreOptions {
        together_limit: Some(Duration::from_millis(500)),
        ..or
    };
    assert_eq!(read(&[(TOGETHER_ENV, "500")]), format!("{half:?}"));
    let off = StoreOptions {
        stall_limit: None,
        flush_limit: None,
        together_limit: None,
        ..or
    };
    let zero = [
        (STALL_TIMEOUT_ENV, "0"),
        (FLUSH_TIMEOUT_ENV, "0"),
        (TOGETHER_ENV, "0"),
    ];
    assert_eq!(read(&zero), format!("{off:?}"));
    for name in [STALL_TIMEOUT_ENV, FLUSH_TIMEOUT_ENV, TOGETHER_ENV] {
        for text in ["-1", "ten", ""] {
            let refused = read(&[(name, text)]);
            assert!(refused.contains(name), "{name}={text}: {refused}");
        }
    }
}
