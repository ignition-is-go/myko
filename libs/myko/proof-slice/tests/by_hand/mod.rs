//! Decisions that no node was asked for, and the nodes that are shown them.

use myko_entry::{
    Act, ActsBy, Authority, Change, Content, Decided, Decision, DecisionId, Entry, Finished, Leaf,
    Salt, Strict,
};
use myko_journal::Journal as _;
use myko_node::{Draft, Verdict};
use myko_proof_slice::{Outcome, Who, World};

/// `leaves` as the decision above `below` under `list`, with votes of `by`.
pub fn signed(
    w: &World,
    list: DecisionId,
    below: DecisionId,
    leaves: Vec<Leaf>,
    by: &[Who],
) -> Outcome<Finished> {
    let decision =
        Decision::new(w.owner, list, below, Salt([9; 32]), leaves).ok_or("each thing once")?;
    let first = *by.first().ok_or("nobody votes")?;
    let proof = w.mesh.proof(first, &decision, list, by)?;
    Ok(Finished { decision, proof })
}

/// The entries of `by` that carry `finished`.
pub fn carried(w: &World, by: Who, finished: &Finished) -> Outcome<Vec<Entry>> {
    carried_by(w, &[by], finished)
}

/// The entries that carry `finished`, written by each of `all` in turn.
pub fn carried_by(w: &World, all: &[Who], finished: &Finished) -> Outcome<Vec<Entry>> {
    let mut entries = Vec::new();
    let shown = finished.decision.shown(&finished.proof);
    for ((leaf, backing), by) in shown.into_iter().zip(all.iter().copied().cycle()) {
        let root = leaf.root;
        let content = match leaf.act {
            Act::Change(change) => {
                let draft = Draft {
                    ty: change.motion.ty,
                    subject: change.motion.subject,
                    edit: change.motion.edit,
                    authority: Authority::Strict(Box::new(Strict {
                        last_in_root: leaf.last_in_root,
                        last: change.last,
                        version: change.version,
                        backing,
                    })),
                };
                let founding = DecisionId::founding(&w.owner);
                let change = w.mesh.change(by, w.owner, draft)?;
                Content::Change(Box::new(Change {
                    by: ActsBy::Designation(founding),
                    ..change
                }))
            }
            act => Content::Decided(Box::new(Decided {
                owner: w.owner,
                leaf: Leaf { act, ..leaf },
                backing,
            })),
        };
        entries.push(w.mesh.forge_content(by, root, &content)?);
    }
    Ok(entries)
}

/// Hands `to` all that `from` holds.
pub fn sync(w: &mut World, from: Who, to: Who) -> Outcome {
    for chain in w.mesh.snapshot(from)?.chains()? {
        w.mesh.relay(from, to, &chain, None)?;
    }
    w.mesh.audited(to)
}

pub fn newcomer(w: &mut World, name: &str) -> Outcome<Who> {
    let who = w.mesh.start(name)?;
    w.join(who)?;
    Ok(who)
}

pub fn verdict(w: &World, at: Who, entry: &Entry) -> Outcome<Verdict> {
    let standing = w.mesh.node(at)?.standing_of(&entry.header().id());
    Ok(standing.ok_or("it is held")?.verdict)
}
