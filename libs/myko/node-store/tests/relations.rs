//! Relations that make and remove rows, over several roots. A row is under
//! the root that its own fields lead to, wherever the rows are that a
//! relation ties it to.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;
mod outside;

use std::collections::BTreeSet;

use link::Link;
use mark::Mark;
use myko::{prelude::*, wire::MEventType};
use myko_entry::Root;
use myko_permissions as _;
use myko_server::DurableStore as _;
use outside::{
    Plan, Site, Step, accepted, build, here, plan, plan_of_another, shared_with_a_peer, step,
};
use slot::Slot;
use tie::Tie;

/// One for each step of a plan.
mod slot {
    use super::outside::{Plan, Step, plan::PlanId, step::StepId};
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct Slot {
        #[belongs_to(Plan)]
        #[ensure_for(Plan)]
        pub plan_id: PlanId,
        #[ensure_for(Step)]
        pub step_id: StepId,
        pub count: u64,
    }
}

/// One for each plan and each step, wherever they are.
mod mark {
    use super::outside::{Plan, Step, plan::PlanId, step::StepId};
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct Mark {
        #[ensure_for(Plan)]
        pub plan_id: PlanId,
        #[ensure_for(Step)]
        pub step_id: StepId,
        pub count: u64,
    }
}

/// It is under its plan, and goes with a step.
mod tie {
    use super::outside::{Plan, Step, plan::PlanId, step::StepId};
    use myko::prelude::*;

    #[myko_item]
    pub struct Tie {
        #[belongs_to(Plan)]
        pub plan_id: PlanId,
        #[belongs_to(Step)]
        pub step_id: StepId,
    }
}

/// An edge that goes with both of its ends.
mod link {
    use super::outside::{Plan, Step, plan::PlanId, step::StepId};
    use myko::{graph::ConcreteEndpoint, prelude::*};

    #[myko_item]
    pub struct Link {
        #[belongs_to(Plan)]
        pub from: PlanId,
        pub to: StepId,
    }

    #[myko_edge]
    impl GraphEdge for Link {
        type Ends = Directed<ConcreteEndpoint<Plan>, ConcreteEndpoint<Step>>;

        fn ends(&self) -> (PlanId, StepId) {
            (self.from.clone(), self.to.clone())
        }
    }
}

const SET: MEventType = MEventType::SET;

fn pairs<T: Eventable + AnyItem + 'static>(
    site: &Site,
    pair: impl Fn(&T) -> String,
) -> Vec<String> {
    let rows = site.ctx().registry.get(T::ENTITY_NAME_STATIC);
    let rows = rows.into_iter().flat_map(|rows| rows.snapshot());
    let mut found: Vec<_> = rows
        .map(|(_, row)| pair(row.as_any().downcast_ref::<T>().unwrap()))
        .collect();
    found.sort();
    found
}

fn slots(site: &Site) -> Vec<String> {
    pairs(site, |slot: &Slot| {
        format!("{} {}", slot.plan_id, slot.step_id)
    })
}

fn marks(site: &Site) -> Vec<String> {
    pairs(site, |mark: &Mark| {
        format!("{} {}", mark.plan_id, mark.step_id)
    })
}

/// Every pair of these plans and these steps.
fn all(plans: &[&str], steps: &[&str]) -> Vec<String> {
    let each = plans
        .iter()
        .flat_map(|plan| steps.iter().map(move |step| format!("{plan} {step}")));
    let all: BTreeSet<_> = each.collect();
    all.into_iter().collect()
}

/// Two plans of this server with two steps each.
fn two_plans(name: &str) -> Site {
    let site = Site::new(name);
    site.run("ann", "t0", |run| {
        for plan_id in ["a", "b"] {
            run.emit_set(&plan(plan_id, "n")).unwrap();
        }
        for (id, plan_id) in [("a1", "a"), ("a2", "a"), ("b1", "b"), ("b2", "b")] {
            run.emit_set(&step(id, plan_id, "n")).unwrap();
        }
    });
    site
}

/// The same before a start, after one, and after a second, which finds what
/// the first one made.
fn over_starts(site: &mut Site, holds: impl Fn(&Site)) {
    holds(site);
    for _ in 0..2 {
        site.restart();
        site.flush();
        holds(site);
    }
}

#[test]
fn a_row_is_made_for_each_pair_and_is_under_the_root_of_its_plan() {
    let mut site = two_plans("re-pairs");
    over_starts(&mut site, |site| {
        assert_eq!(slots(site), all(&["a", "b"], &["a1", "a2", "b1", "b2"]));
        assert_eq!(marks(site), all(&["a", "b"], &["a1", "a2", "b1", "b2"]));
    });
    // A step comes to the second plan.
    site.run("ann", "t1", |run| {
        run.emit_set(&step("b3", "b", "n")).unwrap();
    });
    over_starts(&mut site, |site| {
        assert_eq!(slots(site).len(), 10);
        assert_eq!(marks(site).len(), 10);
    });
    // The field that leads to the plan says where a slot is. Its step can be
    // under another root.
    let rows = site.ctx().registry.get(Slot::ENTITY_NAME_STATIC).unwrap();
    for (id, row) in rows.snapshot() {
        let slot = row.as_any().downcast_ref::<Slot>().unwrap();
        assert_eq!(
            site.root_of("Slot", &id),
            site.root_of("Plan", &slot.plan_id)
        );
    }
    let rows = site.ctx().registry.get(Mark::ENTITY_NAME_STATIC).unwrap();
    for (id, _) in rows.snapshot() {
        assert_eq!(site.root_of("Mark", &id), Root::Principal(site.owner()));
    }
}

/// Nothing is made under a root where this node may not write, and no command
/// and no start fails for it.
#[test]
fn nothing_is_made_under_the_root_of_somebody_else() {
    let mut site = two_plans("re-another");
    let (mut other, root) = plan_of_another(&mut site, build(), here("Plan"));
    other.row(root, "Plan", "x", "n", &[]);
    other.row(root, "Step", "x1", "n", &[("planId", "\"x\"")]);
    accepted(&site.receive(other.entries()));
    site.restart();
    assert!(site.has("Step", "x1"));
    site.run("ann", "t1", |run| {
        run.emit_set(&step("a3", "a", "n")).unwrap();
        run.emit_set(&plan("c", "n")).unwrap();
        run.emit_set(&step("c1", "c", "n")).unwrap();
    });
    over_starts(&mut site, |site| {
        let steps = ["a1", "a2", "a3", "b1", "b2", "c1", "x1"];
        // A slot of the plan `x` would be under the root of the other one.
        assert_eq!(slots(site), all(&["a", "b", "c"], &steps));
        assert_eq!(marks(site), all(&["a", "b", "c", "x"], &steps));
        assert_eq!(site.store().persister().health().trouble(), None);
        assert_eq!(site.store().status().failure, None);
    });
}

#[test]
fn what_is_made_goes_with_each_row_that_it_was_made_for() {
    let mut site = two_plans("re-gone");
    site.run("ann", "t1", |run| {
        run.emit_del(&step("a1", "a", "n")).unwrap();
    });
    over_starts(&mut site, |site| {
        assert_eq!(slots(site), all(&["a", "b"], &["a2", "b1", "b2"]));
        assert_eq!(marks(site), all(&["a", "b"], &["a2", "b1", "b2"]));
    });
    site.run("ann", "t2", |run| run.emit_del(&plan("b", "n")).unwrap());
    over_starts(&mut site, |site| {
        assert_eq!(slots(site), ["a a2"]);
        assert_eq!(marks(site), ["a a2"]);
        assert!(!site.has("Step", "b1"));
    });
    // The plan, its two steps, and what was made for them.
    assert_eq!(site.undo("t2", "u"), Ok(1 + 2 + 5 + 5));
    over_starts(&mut site, |site| {
        assert_eq!(marks(site), all(&["a", "b"], &["a2", "b1", "b2"]));
        assert_eq!(slots(site), all(&["a", "b"], &["a2", "b1", "b2"]));
    });
}

/// No write is refused for the roots of the rows that it names. A row
/// whose fields lead to two roots is under the private root, and a relation
/// removes it with either of the rows all the same.
#[test]
fn a_row_between_two_roots_is_stored_and_goes_with_either_end() {
    let mut site = two_plans("re-cross");
    let tie = |id: &str, plan: &str, step: &str| Tie {
        id: id.into(),
        plan_id: plan.into(),
        step_id: step.into(),
    };
    let link = |id: &str, from: &str, to: &str| Link {
        id: id.into(),
        from: from.into(),
        to: to.into(),
    };
    for id in ["x", "z"] {
        assert_eq!(site.persist(&tie(id, "a", "b1"), SET), Ok(()));
        assert_eq!(site.persist(&link(id, "a", "b1"), SET), Ok(()));
    }
    assert_eq!(site.persist(&tie("y", "a", "a1"), SET), Ok(()));
    assert_eq!(site.persist(&link("y", "a", "a1"), SET), Ok(()));
    site.flush();
    let (private, a) = (Root::Principal(site.owner()), site.root_of("Plan", "a"));
    assert_eq!(site.root_of("Tie", "x"), private);
    assert_eq!(site.root_of("Tie", "y"), a);
    // Only the field `from` of a link leads to a root.
    assert_eq!(site.root_of("Link", "x"), a);
    assert_eq!(site.root_of("Link", "y"), a);
    site.restart();
    let ties = |site: &Site| pairs(site, |tie: &Tie| tie.id.to_string());
    let links = |site: &Site| pairs(site, |link: &Link| link.id.to_string());
    assert_eq!(ties(&site), ["x", "y", "z"]);
    assert_eq!(links(&site), ["x", "y", "z"]);
    site.run("ann", "t1", |run| {
        run.emit_del(&step("b1", "b", "n")).unwrap();
    });
    assert_eq!(ties(&site), ["y"]);
    assert_eq!(links(&site), ["y"]);
    site.run("ann", "t2", |run| {
        run.emit_del(&step("a1", "a", "n")).unwrap();
    });
    over_starts(&mut site, |site| {
        assert!(ties(site).is_empty());
        assert!(links(site).is_empty());
    });
}

/// The row that names comes first, and the one that it names comes under
/// another root later. Each stays where it is.
#[test]
fn a_row_that_is_named_before_it_is_there_comes_under_its_own_root() {
    let mut site = two_plans("re-waits");
    let tie = Tie {
        id: "x".into(),
        plan_id: "a".into(),
        step_id: "late".into(),
    };
    assert_eq!(site.persist(&tie, SET), Ok(()));
    assert_eq!(site.persist(&step("late", "b", "n"), SET), Ok(()));
    site.flush();
    site.restart();
    assert_eq!(site.root_of("Tie", "x"), site.root_of("Plan", "a"));
    assert_eq!(site.root_of("Step", "late"), site.root_of("Plan", "b"));
    assert_eq!(pairs(&site, |tie: &Tie| tie.id.to_string()), ["x"]);
    site.run("ann", "t1", |run| {
        run.emit_del(&step("late", "b", "n")).unwrap();
    });
    over_starts(&mut site, |site| {
        assert!(pairs(site, |tie: &Tie| tie.id.to_string()).is_empty());
    });
}

/// A node that holds a root puts no row under it that names a row under
/// another root. The owner would not put it there either.
#[test]
fn what_a_holder_writes_between_two_roots_does_not_count() {
    let (mut site, mut peer, root) = shared_with_a_peer("re-over");
    site.run("ann", "t1", |run| {
        run.emit_set(&plan("q", "n")).unwrap();
        run.emit_set(&step("p1", "p", "n")).unwrap();
        run.emit_set(&step("q1", "q", "n")).unwrap();
    });
    let across = [("id", "\"x\""), ("planId", "\"p\""), ("stepId", "\"q1\"")];
    let within = [("id", "\"y\""), ("planId", "\"p\""), ("stepId", "\"p1\"")];
    accepted(&site.receive(vec![
        peer.write(root, here("Tie"), "x", &across),
        peer.write(root, here("Tie"), "y", &within),
    ]));
    // Nobody shows the rows of a peer here. A start loads them.
    site.restart();
    let ties = |site: &Site| pairs(site, |tie: &Tie| tie.id.to_string());
    over_starts(&mut site, |site| assert_eq!(ties(site), ["y"]));
    site.run("ann", "t3", |run| run.emit_del(&plan("p", "n")).unwrap());
    over_starts(&mut site, |site| assert!(ties(site).is_empty()));
}

/// Linked for their types.
#[test]
fn the_types_here_pass_the_check_of_a_start() {
    myko::item::validate_type_kinds().unwrap();
    let _ = (Plan::ENTITY_NAME_STATIC, Step::ENTITY_NAME_STATIC);
}
