//! What the environment says about a store's limits. Each case is a process of
//! its own, because a process cannot change its environment safely.
#![allow(clippy::unwrap_used, clippy::print_stdout)]

use std::{process::Command, time::Duration};

use myko_node_store::{
    FLUSH_TIMEOUT_ENV, MAX_PENDING_ENV, RAISE_LOG_ENV, RETRY_DELAY_ENV, STALL_TIMEOUT_ENV,
    StoreOptions,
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
        RAISE_LOG_ENV,
        RETRY_DELAY_ENV,
        STALL_TIMEOUT_ENV,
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
    assert_eq!(or.raise_logged_every, ten);
    assert_eq!(read(&[]), format!("{or:?}"));
    let three = StoreOptions {
        stall_limit: Some(Duration::from_secs(3)),
        ..or
    };
    assert_eq!(read(&[(STALL_TIMEOUT_ENV, "3")]), format!("{three:?}"));
    let off = StoreOptions {
        stall_limit: None,
        flush_limit: None,
        raise_logged_every: None,
        ..or
    };
    let zero = [STALL_TIMEOUT_ENV, FLUSH_TIMEOUT_ENV, RAISE_LOG_ENV].map(|name| (name, "0"));
    assert_eq!(read(&zero), format!("{off:?}"));
    for name in [STALL_TIMEOUT_ENV, FLUSH_TIMEOUT_ENV, RAISE_LOG_ENV] {
        for text in ["-1", "ten", ""] {
            let refused = read(&[(name, text)]);
            assert!(refused.contains(name), "{name}={text}: {refused}");
        }
    }
}
