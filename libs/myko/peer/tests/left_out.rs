//! What a node leaves out since its signer has no right to write: the peers hear
//! how far the node is all the same.

#![allow(clippy::panic_in_result_fn)]

mod common;

use common::{Net, Outcome, options};
use myko_entry::{
    Access, ChainId, EntryId, Grant, Holder, NodeId, Part, Removal, Removed, Root, Scope, Statement,
};
use myko_node::HeadReading;
use myko_peer::About;
use myko_proof_slice::relaxed;

const OWNER: usize = 0;
const WRITER: usize = 1;
const READER: usize = 2;

fn write(net: &mut Net, root: Root, grant: EntryId, value: &[u8]) -> Outcome<EntryId> {
    let draft = relaxed("a", "title", value)?;
    let entry = net.local(WRITER, |node| node.write_under(root, grant, draft))??;
    Ok(entry.header().id())
}

/// The reader holds all that the writer wrote. The owner removes the right of
/// the writer, and nobody hears of that yet.
fn case() -> Outcome<(Net, Root, EntryId)> {
    let mut net = Net::default();
    for name in ["owner", "writer", "reader"] {
        net.add(name, options())?;
    }
    let (_, root) = net.found(&[OWNER, READER])?;
    let mut grants = Vec::new();
    // It may go on reading once it may not write, and so stays connected.
    for access in [Access::Write, Access::Read] {
        let grant = Statement::Grant(Grant {
            holder: Holder::Node(NodeId::of_first_key(&net.key(WRITER)?)),
            access,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        });
        grants.push(net.local(OWNER, |node| node.state(root, grant))??);
    }
    net.local(WRITER, |node| node.want(root, [Part::Of(Scope::Root)]))??;
    for (one, other) in [(WRITER, OWNER), (READER, OWNER), (WRITER, READER)] {
        net.name(one, other, About::Everything)?;
        net.name(other, one, About::Everything)?;
    }
    let first = [net.dial(WRITER, OWNER)?, net.dial(READER, OWNER)?];
    net.settle()?;
    let grant = grants.first().ok_or("a grant")?.header().id();
    write(&mut net, root, grant, b"in time")?;
    net.settle()?;
    for link in first {
        net.cut(link)?;
    }
    let chain = ChainId::of(&net.key(WRITER)?, &root);
    let HeadReading::Current(last) = net.node(OWNER)?.head(&chain)? else {
        return Err("the owner holds the first write".into());
    };
    let removal = Removal::new(Removed::Statement(grant), vec![last]).ok_or("one head")?;
    net.local(OWNER, |node| node.state(root, Statement::Removal(removal)))??;
    Ok((net, root, grant))
}

/// How far a hub tells its peers that it is, and how far its node is.
fn told_and_true(net: &mut Net, at: usize, root: Root) -> Outcome<[[u8; 32]; 2]> {
    let front = net.hub(at)?.known_front(&root)?.ok_or("nobody was told")?;
    Ok([front.hash, net.node(at)?.newest_digest(&root)?])
}

#[test]
fn a_node_that_leaves_entries_out_tells_where_it_is_after_them() -> Outcome {
    let (mut net, root, grant) = case()?;
    let to_owner = net.dial(READER, OWNER)?;
    net.settle()?;
    net.cut(to_owner)?;
    let before = net.node(READER)?.newest_digest(&root)?;
    let late = write(&mut net, root, grant, b"too late")?;
    net.dial(WRITER, READER)?;
    net.settle()?;
    if net.stored(READER)?.contains(&(late, true)) {
        return Err("the reader took what it had to leave out".into());
    }
    let [told, is] = told_and_true(&mut net, READER, root)?;
    assert_ne!(is, before, "the reader saw no entry that it left out");
    assert_eq!(told, is, "the peers hear where the reader was before");
    Ok(())
}
