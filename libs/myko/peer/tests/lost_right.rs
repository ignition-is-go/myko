//! A header of a signer whose right was removed. A node that is sure of an
//! answer can hold one: what it hides changes nothing, by all that the node
//! holds. When a receipt comes that says otherwise, the node is not sure any
//! more until it has the content.

#![allow(clippy::panic_in_result_fn)]

mod common;

use common::{Net, Outcome, options};
use myko_entry::{
    Access, ActsFor, ChainId, Delivery, EntityRef, Entry, Grant, Holder, NodeId, Part, Removal,
    Removed, Root, Scope, Statement, Subject,
};
use myko_node::{Answer, Gap, Shown, Verdict};
use myko_peer::About;
use myko_proof_slice::{note, relaxed};

const OWNER: usize = 0;
const SPARE: usize = 1;
/// It acts for the owner and wants what one note contains, so it holds headers
/// of the rest.
const PHONE: usize = 2;
const GUEST: usize = 3;

struct Case {
    net: Net,
    root: Root,
    /// What the guest wrote. The spare holds it, and the owner its header.
    late: Entry,
}

impl Case {
    /// The guest writes at the spare, and the phone copies the header from
    /// there. The owner removes the right of the guest, hears of the write from
    /// the phone alone, and did not speak with the spare since. When `is_early`,
    /// it hears of the write before it removes the right.
    fn new(signs_receipt: bool, is_early: bool) -> Outcome<Self> {
        let mut net = Net::default();
        for name in ["owner", "spare", "phone", "guest"] {
            net.add(name, options())?;
        }
        let (owner, root) = net.found(&[OWNER, SPARE])?;
        let Root::Principal(principal) = owner else {
            return Err("an owner is a principal".into());
        };
        let [phone, guest] = [
            NodeId::of_first_key(&net.key(PHONE)?),
            NodeId::of_first_key(&net.key(GUEST)?),
        ];
        let acts = Statement::ActsFor(ActsFor {
            node: phone,
            principal,
            not_before: None,
            not_after: None,
        });
        net.local(OWNER, |node| node.state(root, acts))??;
        let grant = Statement::Grant(Grant {
            holder: Holder::Node(guest),
            access: Access::Write,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        });
        let grant = net.local(OWNER, |node| node.state(root, grant))??;
        let grant = grant.header().id();
        let other = Part::Under(EntityRef {
            ty: note(),
            id: "y".into(),
        });
        net.local(PHONE, |node| node.want(root, [other]))??;
        net.local(GUEST, |node| node.want(root, [Part::Of(Scope::Root)]))??;
        for (one, other) in [
            (OWNER, SPARE),
            (PHONE, OWNER),
            (PHONE, SPARE),
            (GUEST, SPARE),
        ] {
            net.name(one, other, About::Everything)?;
            net.name(other, one, About::Everything)?;
        }
        let first = net.dial(OWNER, SPARE)?;
        net.settle()?;
        net.cut(first)?;

        let to_guest = net.dial(GUEST, SPARE)?;
        net.settle()?;
        let draft = relaxed("x", "title", b"late")?;
        let late = net.local(GUEST, |node| node.write_under(root, grant, draft))??;
        net.settle()?;
        let to_phone = net.dial(PHONE, SPARE)?;
        net.settle()?;
        for link in [to_guest, to_phone] {
            net.cut(link)?;
        }
        if signs_receipt {
            net.local(SPARE, |node| node.sign_receipt(root))??;
        }

        if is_early {
            net.dial(PHONE, OWNER)?;
            net.settle()?;
        }
        let removal = Removal::new(Removed::Statement(grant), Vec::new()).ok_or("a removal")?;
        net.local(OWNER, |node| node.state(root, Statement::Removal(removal)))??;
        if !is_early {
            net.dial(PHONE, OWNER)?;
        }
        net.settle()?;
        let case = Self { net, root, late };
        assert_eq!(case.holds_late()?, Some(false), "the header came alone");
        Ok(case)
    }

    /// Whether the owner holds what the guest wrote, and whether it is whole.
    fn holds_late(&self) -> Outcome<Option<bool>> {
        let id = self.late.header().id();
        let stored = self.net.stored(OWNER)?;
        Ok(stored.iter().find(|(of, _)| *of == id).map(|(_, is)| *is))
    }

    fn shown(&self) -> Outcome<Answer<Shown>> {
        let node = self.net.node(OWNER)?;
        Ok(node.shown(self.root, &note(), &Subject::Entity("x".into()), "title"))
    }

    fn gaps(&self) -> Outcome<Vec<Gap>> {
        Ok(self.net.node(OWNER)?.gaps(&self.root, &Part::All)?)
    }
}

#[test]
fn a_header_of_a_lost_right_hides_nothing_that_counts() -> Outcome {
    // The same entries say the same, whichever of them came first.
    for is_early in [false, true] {
        let case = Case::new(false, is_early)?;
        let chain = ChainId::of(&case.net.key(GUEST)?, &case.root);
        let all = case.net.node(OWNER)?.list(case.root, &Part::All)?;
        assert_eq!(all.gaps, [], "{is_early}");
        assert_eq!(all.left_out, [chain], "the answer names what is not in it");

        let mut whole = case.net.copy_of(OWNER)?;
        whole.receive(&Delivery::Full(case.late.clone()).encode())?;
        let verdict = whole.verdict_of(&case.late.header().id())?;
        assert!(
            matches!(verdict, Some(Verdict::NotInForce(_))),
            "{verdict:?}"
        );
        assert_eq!(whole.list(case.root, &Part::All)?.value, all.value);
    }
    Ok(())
}

#[test]
fn a_receipt_that_gives_the_right_back_makes_the_header_a_gap() -> Outcome {
    for is_early in [false, true] {
        let mut case = Case::new(true, is_early)?;
        assert_eq!(case.gaps()?, []);
        case.net.dial(OWNER, SPARE)?;
        let mut was_unsure = false;
        loop {
            let ready = case.net.ready();
            if ready.is_empty() {
                break;
            }
            for (link, end) in ready {
                case.net.step(link, end)?;
                let is_whole = case.holds_late()? == Some(true);
                let mut whole = case.net.copy_of(OWNER)?;
                whole.receive(&Delivery::Full(case.late.clone()).encode())?;
                let counts = whole.verdict_of(&case.late.header().id())? == Some(Verdict::Accepted);
                if counts && !is_whole {
                    was_unsure = true;
                    assert_ne!(case.gaps()?, [], "it lacks what counts and is sure");
                }
            }
        }
        assert!(was_unsure, "the receipt came before the content");
        assert_eq!(case.gaps()?, []);
        assert_eq!(case.holds_late()?, Some(true));
        assert_eq!(case.shown()?.value, Shown::Value(b"late".to_vec()));
    }
    Ok(())
}
