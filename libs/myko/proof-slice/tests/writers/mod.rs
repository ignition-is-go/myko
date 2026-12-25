//! Writers with a chain of their own, for tests of walks with many chains.

#![allow(dead_code, clippy::panic_in_result_fn)]

use myko_entry::{
    Access, ActsBy, Authority, Change, Content, Delivery, Edit, EntryId, FieldEdit, FieldEdits,
    Grant, Group, Holder, Keypair, Link, NodeId, Opens, Payload, Place, Scope, Seen, Signer as _,
    Statement, Subject, WallTime,
};
use myko_node::Verdict;
use myko_proof_slice::{Outcome, Who, World, head_of, note};

/// Someone with a grant who writes in a chain of their own.
pub struct Writer {
    pub key: Keypair,
    pub grant: EntryId,
    pub last: Option<myko_entry::Entry>,
}

impl Writer {
    pub fn new(w: &mut World, at: Who, number: u16) -> Outcome<Self> {
        let mut seed = [77; 32];
        for (to, from) in seed.iter_mut().zip(number.to_be_bytes()) {
            *to = from;
        }
        let key = Keypair::from_seed(&seed);
        let grant = Statement::Grant(Grant {
            holder: Holder::Node(NodeId::of_first_key(&key.public())),
            access: Access::Write,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        });
        let grant = w.mesh.node_mut(at)?.state(w.project, grant)?;
        Ok(Self {
            key,
            grant: grant.header().id(),
            last: None,
        })
    }

    /// One more entry of this chain, which each of `to` holds afterwards.
    pub fn write(&mut self, w: &mut World, to: &[Who], id: &str) -> Outcome {
        let by = *to.first().ok_or("nobody to write to")?;
        let place = match &self.last {
            None => Place::First {
                key: self.key.public(),
                opens: Opens::Under(w.project),
            },
            Some(last) => Place::Next(Link::after(&head_of(last)?).ok_or("the chain is full")?),
        };
        let change = Change {
            writer: NodeId::of_first_key(&self.key.public()),
            made_for: w.owner,
            by: ActsBy::Statement(self.grant),
            group: Group([0; 16]),
            origin: None,
            ty: note(),
            subject: Subject::Entity(id.into()),
            edit: Edit::Fields(
                FieldEdits::new(vec![FieldEdit {
                    field: "title".into(),
                    value: Some(Payload::new(id.as_bytes().to_vec())),
                    seen: Seen::default(),
                }])
                .ok_or("an edit has a field")?,
            ),
            authority: Authority::Relaxed,
            fresh_proof: None,
            time: WallTime(0),
        };
        let content = Content::Change(Box::new(change));
        let entry = w.mesh.forge_with_key(&self.key, by, place, &content)?;
        let bytes = Delivery::Full(entry.clone()).encode();
        for who in to {
            let verdict = w.mesh.node_mut(*who)?.receive(&bytes)?;
            assert_eq!(verdict, Verdict::Accepted);
        }
        self.last = Some(entry);
        Ok(())
    }
}

/// A node of no owner here that may read all of the root.
pub fn guest(w: &mut World, signer: Who, name: &str) -> Outcome<Who> {
    let who = w.mesh.start(name)?;
    w.join(who)?;
    let read = Statement::Grant(Grant {
        holder: Holder::Node(w.mesh.node(who)?.id()),
        access: Access::Read,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    w.mesh.node_mut(signer)?.state(w.project, read)?;
    Ok(who)
}
