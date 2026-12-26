//! What two hubs do for each other, one rule at a time.

#![allow(clippy::panic_in_result_fn)]

mod common;

use common::{Outcome, group, pair};
use myko_entry::Part;
use myko_node::Shown;
use myko_proof_slice::note;

#[test]
fn a_write_on_one_node_shows_on_every_other() -> Outcome {
    let (mut net, project) = group(5)?;
    for at in 0..5 {
        net.write(at, project, &format!("note {at}"), b"value")?;
    }
    net.settle()?;
    let all = net.stored(0)?;
    assert!(all.len() >= 7);
    for at in 0..5 {
        assert_eq!(net.stored(at)?, all, "node {at}");
        assert_eq!(net.node(at)?.gaps(&project, &Part::All)?, []);
        let shown = net.node(at)?.shown(
            project,
            &note(),
            &myko_entry::Subject::Entity("note 3".into()),
            "title",
        );
        assert_eq!(shown.value, Shown::Value(b"value".to_vec()));
    }
    Ok(())
}

#[test]
fn hubs_with_nothing_new_fall_silent() -> Outcome {
    let (mut net, project) = pair()?;
    net.write(0, project, "a", b"1")?;
    net.settle()?;
    let before = net.frames.clone();
    for _ in 0..50 {
        net.pass(100)?;
        net.settle()?;
    }
    assert_eq!(net.frames, before);
    println!("{before:?}");
    Ok(())
}
