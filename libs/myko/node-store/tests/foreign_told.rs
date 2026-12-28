//! What a store keeps and does not count is in its status, by the reason.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;
mod outside;

use std::collections::BTreeMap;

use myko_entry::TypeName;
use myko_permissions as _;
use myko_server::DurableStore as _;
use outside::{Peer, Site, Stranger, build, here, plan_of_another, shared_with_a_peer};

#[test]
fn each_entry_that_does_not_count_is_counted_once_with_its_reason() {
    let (mut site, mut peer, root) = shared_with_a_peer("ft-status");
    assert_eq!(site.store().status().outside, BTreeMap::new());
    let (mut other, theirs) = plan_of_another(&mut site, build(), here("Plan"));
    other.row(theirs, "Plan", "p", "theirs", &[]);
    let owner = site.owner();
    let fields = [("name", "\"n\"")];
    let mut entries = vec![
        Stranger::new(1).change(root, owner, here("Plan"), "p", &fields),
        Stranger::new(2).change(
            site.root_of("Draft", "d"),
            owner,
            here("Draft"),
            "d",
            &fields,
        ),
        peer.row(root, "Draft", "d", "n", &[]),
        peer.row(root, "Tick", "t", "n", &[]),
        peer.row(root, "Board", "b", "n", &[]),
        peer.row(root, "Step", "s", "n", &[("planId", "\"nobody\"")]),
        peer.write(root, here("Plan"), "q", &[("id", "\"p\"")]),
        // No row has this as its parent.
        peer.write(root, here("Step"), "r", &[("planId", "17")]),
        // This one counts.
        peer.row(root, "Step", "good", "n", &[("planId", "\"p\"")]),
    ];
    let mut second = Peer::new(12);
    second.is_let_in(&mut site, &[root]);
    let unknown = TypeName::new("a-package-of-others", "Thing", 1);
    entries.push(Stranger::granted(&second, root).change(root, owner, unknown, "u", &fields));
    entries.extend(other.entries());
    site.receive(entries);
    let expected = BTreeMap::from([
        ("the node did not accept it", 2),
        ("its type is not shared", 2),
        ("it gives the row the id of another", 1),
        ("its root is of another type", 1),
        ("the parent that it names is not under its root", 2),
        ("this build does not have its type", 1),
        ("the row is under another root", 1),
    ]);
    let told = |site: &Site| site.store().status().outside;
    assert_eq!(told(&site), expected);
    site.restart();
    assert_eq!(told(&site), expected);
    site.restart_without_the_index();
    assert_eq!(told(&site), expected);
    assert_eq!(site.store().persister().health().trouble(), None);
}

/// A parent that comes later makes its children count.
#[test]
fn a_child_counts_once_its_parent_is_there() {
    let (mut site, mut peer, root) = shared_with_a_peer("ft-late");
    let child = peer.row(root, "Step", "s", "n", &[("planId", "\"late\"")]);
    let below = peer.row(root, "Part", "q", "n", &[("stepId", "\"s\"")]);
    let parent = peer.row(root, "Plan", "late", "n", &[]);
    site.receive(vec![child]);
    site.receive(vec![below]);
    assert_eq!(site.store().status().outside.values().sum::<u64>(), 2);
    assert!(site.history("Part", "q").is_empty());
    site.receive(vec![parent]);
    assert_eq!(site.store().status().outside, BTreeMap::new());
    assert_eq!(site.history("Part", "q"), ["n"]);
    site.restart();
    assert!(site.has("Part", "q"));
}
