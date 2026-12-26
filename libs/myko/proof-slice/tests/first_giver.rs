//! The same header comes first from a node that is not believed or first from a
//! node of the owner, and before or after its signer lost the right to write. This
//! node comes to the same either way.

#![allow(clippy::panic_in_result_fn)]

mod writers;

use myko_entry::{
    Access, Ask, Delivery, EntityRef, Grant, Holder, Keypair, NodeId, Part, Removal, Removed,
    Reply, Scope, Signer as _, Statement, Subject, WallTime,
};
use myko_journal::Journal as _;
use myko_node::{Gap, Limits, Shown};
use myko_proof_slice::{Outcome, Who, World, note};
use writers::{Writer, guest};

/// `from` gives `to` these as the only page of a walk.
fn give(w: &mut World, from: Who, to: Who, entries: Vec<Vec<u8>>) -> Outcome {
    let source = w.mesh.node(from)?.key();
    let node = w.mesh.node_mut(to)?;
    let mut walk = node.walk_within(w.project, source, Limits::default())?;
    let mut page = Some(entries);
    while let Some(ask) = node.ask(&mut walk, 1 << 16)? {
        let reply = match Ask::decode(&ask)? {
            Ask::Entries { .. } => Reply::Entries {
                entries: page.take().unwrap_or_default(),
                walked: Vec::new(),
                heads: Vec::new(),
                more: false,
            },
            Ask::Named { .. } => Reply::Named {
                entries: Vec::new(),
                by: Vec::new(),
                outside: Vec::new(),
                labels: Vec::new(),
                done: u64::MAX,
            },
        };
        node.take_reply(&mut walk, &reply.encode())?;
    }
    Ok(())
}

/// A writer with a grant wrote to the note that `b` wants. `b` is told of the
/// header by a guest and of all else by the owner's node. The right of the writer
/// stands, or it was removed.
#[test]
fn a_header_that_a_stranger_gave_first_is_asked_for_all_the_same() -> Outcome {
    for is_removed in [false, true] {
        for id in ["a", "z"] {
            let mut came_to = Vec::new();
            for is_first in [true, false] {
                let (mut w, [a, b]) = World::pair()?;
                let liar = guest(&mut w, a, "liar")?;
                let one = Part::subject(&note(), &Subject::Entity("a".into()));
                w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
                let mut writer = Writer::new(&mut w, a, 9)?;
                writer.write(&mut w, &[a], id)?;
                let entry = writer.last.clone().ok_or("written")?;
                if is_removed {
                    let removal = Removal::new(Removed::Statement(writer.grant), Vec::new());
                    let removal = Statement::Removal(removal.ok_or("a removal")?);
                    w.mesh.node_mut(a)?.state(w.project, removal)?;
                }
                let header = vec![Delivery::Withheld(entry.header().clone()).encode()];
                if is_first {
                    give(&mut w, liar, b, header.clone())?;
                }
                w.mesh.walk(a, b, w.project)?;
                w.mesh.walk(a, b, w.project)?;
                if !is_first {
                    give(&mut w, liar, b, header)?;
                }
                let node = w.mesh.node(b)?;
                let list = node.list(w.project, &one)?;
                let shown = node.shown(w.project, &note(), &Subject::Entity("a".into()), "title");
                let whole = shown.value == Shown::Value(b"a".to_vec());
                came_to.push((list.gaps, list.left_out, whole));
            }
            let is_shown = !is_removed && id == "a";
            assert_eq!(came_to.first(), came_to.last(), "{is_removed} {id}");
            let same = (Vec::new(), Vec::new(), is_shown);
            assert_eq!(came_to.first(), Some(&same), "{is_removed} {id}");
        }
    }
    Ok(())
}

/// The owner's node said which entity a header changes, and then this node wants
/// that one. The header is a gap while its signer may write. Once the right is
/// removed it is left out, as one is of which nobody said anything.
#[test]
fn a_header_of_a_lost_right_is_left_out_though_its_entity_is_known() -> Outcome {
    for is_removed in [false, true] {
        let (mut w, [a, b]) = World::pair()?;
        let other = EntityRef {
            ty: note().plain(),
            id: "z".into(),
        };
        w.mesh.node_mut(b)?.want(w.project, [Part::Under(other)])?;
        let mut writer = Writer::new(&mut w, a, 9)?;
        writer.write(&mut w, &[a], "a")?;
        let grants = w.mesh.node(a)?.journal().entry(&writer.grant)?;
        let grant = grants.ok_or("the grant")?.delivery().encode();
        w.mesh.walk(a, b, w.project)?;
        if is_removed {
            let removal = Removal::new(Removed::Statement(writer.grant), Vec::new());
            let removal = Statement::Removal(removal.ok_or("a removal")?);
            w.mesh.node_mut(a)?.state(w.project, removal)?;
            w.mesh.walk(a, b, w.project)?;
        }
        let one = Part::subject(&note(), &Subject::Entity("a".into()));
        let node = w.mesh.node_mut(b)?;
        node.receive(&grant)?;
        node.want(w.project, [one.clone()])?;
        let list = node.list(w.project, &one)?;
        let chain = writer.last.as_ref().ok_or("written")?.header().chain();
        let is_gap = |gap: &Gap| matches!(gap, Gap::Withheld { chain: of, .. } if *of == chain);
        assert_eq!(list.gaps.iter().any(is_gap), !is_removed, "{list:?}");
        assert_eq!(list.left_out.contains(&chain), is_removed, "{list:?}");
    }
    Ok(())
}

/// This node left a chain out, since its signer may only read. Then it learns
/// that the signer had the right to write and lost it. The chain stays left out
/// and is no gap, as when that was known before the entry came. While the right
/// stands, it is a gap.
#[test]
fn a_chain_that_was_left_out_stays_so_when_the_right_it_had_is_lost() -> Outcome {
    for (is_removed, comes_last) in [(false, false), (true, false), (true, true)] {
        let (mut w, [a, b]) = World::pair()?;
        let liar = guest(&mut w, a, "liar")?;
        w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
        // The key that the writer has below.
        let (mut other, [first, _]) = World::pair()?;
        let key = Writer::new(&mut other, first, 9)?.key.public();
        let reads = Statement::Grant(Grant {
            holder: Holder::Node(NodeId::of_first_key(&key)),
            access: Access::Read,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        });
        w.mesh.node_mut(a)?.state(w.project, reads)?;
        w.mesh.walk(a, b, w.project)?;
        let mut writer = Writer::new(&mut w, a, 9)?;
        writer.write(&mut w, &[a], "a")?;
        let entry = writer.last.clone().ok_or("written")?;
        let removal = Removal::new(Removed::Statement(writer.grant), Vec::new());
        let removal = Statement::Removal(removal.ok_or("a removal")?);
        let removal = w.mesh.node_mut(a)?.state(w.project, removal)?;
        let grant = w.mesh.node(a)?.journal().entry(&writer.grant)?;
        let grant = grant.ok_or("the grant")?.delivery().encode();
        let page = vec![Delivery::Withheld(entry.header().clone()).encode()];
        if !comes_last {
            give(&mut w, liar, b, page.clone())?;
        }
        w.mesh.node_mut(b)?.receive(&grant)?;
        if is_removed {
            w.mesh.deliver(b, &removal)?;
        }
        if comes_last {
            give(&mut w, liar, b, page)?;
        }
        let list = w.mesh.node(b)?.list(w.project, &Part::All)?;
        let chain = entry.header().chain();
        let is_of = |gap: &Gap| format!("{gap:?}").contains(&chain.to_string());
        assert_eq!(list.gaps.iter().any(is_of), !is_removed, "{list:?}");
        assert_eq!(list.left_out.contains(&chain), is_removed, "{list:?}");
    }
    Ok(())
}

/// The right of the writer ends by the clock, and no receipt says that the entry
/// was written before. The header is a gap while the right stands. After that it
/// is left out, whether it came before the end or after.
#[test]
fn a_header_of_a_right_that_ended_is_left_out_whenever_it_came() -> Outcome {
    for is_early in [true, false] {
        let (mut w, [a, b]) = World::pair()?;
        w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
        let key = Keypair::from_seed(&[31; 32]);
        let end = WallTime(w.mesh.now().0.saturating_add(1_000));
        let grant = Statement::Grant(Grant {
            holder: Holder::Node(NodeId::of_first_key(&key.public())),
            access: Access::Write,
            scope: Scope::Root,
            not_before: None,
            not_after: Some(end),
        });
        let grant = w.mesh.node_mut(a)?.state(w.project, grant)?;
        let mut writer = Writer {
            key,
            grant: grant.header().id(),
            last: None,
        };
        w.mesh.walk(a, b, w.project)?;
        writer.write(&mut w, &[a], "a")?;
        let entry = writer.last.clone().ok_or("written")?;
        let chain = entry.header().chain();
        if is_early {
            w.mesh.deliver_header(b, &entry)?;
            let list = w.mesh.node(b)?.list(w.project, &Part::All)?;
            assert!(
                !list.gaps.is_empty() && list.left_out.is_empty(),
                "{list:?}"
            );
        }
        w.mesh.advance(2_000);
        w.mesh.node_mut(b)?.expire()?;
        if !is_early {
            w.mesh.deliver_header(b, &entry)?;
        }
        let list = w.mesh.node(b)?.list(w.project, &Part::All)?;
        assert_eq!((list.gaps, list.left_out), (Vec::new(), vec![chain]));
    }
    Ok(())
}
