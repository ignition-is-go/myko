//! Relations that remove a row, over several roots. Every row that such a
//! relation names is under the root of the row that names it.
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

    #[myko_item(shared(below = plan_id), undoable)]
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

    #[myko_item(local, undoable)]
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

    #[myko_item(shared(below = plan_id))]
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

    #[myko_item(shared(below = from))]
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
fn a_shared_row_is_made_for_each_pair_of_one_root() {
    let mut site = two_plans("re-pairs");
    over_starts(&mut site, |site| {
        assert_eq!(slots(site), ["a a1", "a a2", "b b1", "b b2"]);
        assert_eq!(marks(site), all(&["a", "b"], &["a1", "a2", "b1", "b2"]));
    });
    // A step comes to the second plan.
    site.run("ann", "t1", |run| {
        run.emit_set(&step("b3", "b", "n")).unwrap();
    });
    over_starts(&mut site, |site| {
        assert_eq!(slots(site), ["a a1", "a a2", "b b1", "b b2", "b b3"]);
        assert_eq!(marks(site).len(), 10);
    });
    // The core and the store found the same root.
    let rows = site.ctx().registry.get(Slot::ENTITY_NAME_STATIC).unwrap();
    for (id, row) in rows.snapshot() {
        let slot = row.as_any().downcast_ref::<Slot>().unwrap();
        let root = site.root_of("Slot", &id);
        assert_eq!(root, site.root_of("Plan", &slot.plan_id));
        assert_eq!(root, site.root_of("Step", &slot.step_id));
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
        assert_eq!(
            slots(site),
            ["a a1", "a a2", "a a3", "b b1", "b b2", "c c1"]
        );
        let steps = ["a1", "a2", "a3", "b1", "b2", "c1", "x1"];
        assert_eq!(marks(site), all(&["a", "b", "c", "x"], &steps));
        assert_eq!(site.store().persister().health().trouble(), None);
        assert_eq!(site.store().status().failure, None);
    });
}

#[test]
fn what_is_made_goes_with_the_rows_of_its_own_root_only() {
    let mut site = two_plans("re-gone");
    site.run("ann", "t1", |run| {
        run.emit_del(&step("a1", "a", "n")).unwrap();
    });
    over_starts(&mut site, |site| {
        assert_eq!(slots(site), ["a a2", "b b1", "b b2"]);
        assert_eq!(marks(site), all(&["a", "b"], &["a2", "b1", "b2"]));
    });
    site.run("ann", "t2", |run| run.emit_del(&plan("b", "n")).unwrap());
    over_starts(&mut site, |site| {
        assert_eq!(slots(site), ["a a2"]);
        assert_eq!(marks(site), ["a a2"]);
        assert!(!site.has("Step", "b1"));
    });
    // The plan, its two steps, and what was made for them.
    assert_eq!(site.undo("t2", "u"), Ok(1 + 2 + 2 + 5));
    over_starts(&mut site, |site| {
        assert_eq!(marks(site), all(&["a", "b"], &["a2", "b1", "b2"]));
        assert_eq!(slots(site), ["a a2", "b b1", "b b2"]);
    });
}

/// Which root a step is under only the rows say.
#[test]
fn a_row_that_would_go_with_one_of_another_root_is_refused() {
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
    let slot = |id: &str, plan: &str, step: &str| Slot {
        id: id.into(),
        plan_id: plan.into(),
        step_id: step.into(),
        count: 1,
    };
    let holds = |site: &Site| {
        for told in [
            site.persist(&tie("x", "a", "b1"), SET),
            site.persist(&link("x", "a", "b1"), SET),
            site.persist(&slot("x", "a", "b1"), SET),
        ] {
            let told = told.unwrap_err();
            assert!(told.contains("b1"), "{told}");
        }
        assert_eq!(site.persist(&tie("y", "a", "a1"), SET), Ok(()));
        assert_eq!(site.persist(&link("y", "a", "a1"), SET), Ok(()));
    };
    holds(&site);
    site.flush();
    site.restart();
    holds(&site);
    site.run("ann", "t1", |run| {
        run.emit_del(&step("b1", "b", "n")).unwrap();
    });
    assert_eq!(pairs(&site, |tie: &Tie| tie.id.to_string()), ["y"]);
    assert_eq!(pairs(&site, |link: &Link| link.id.to_string()), ["y"]);
    site.run("ann", "t2", |run| {
        run.emit_del(&step("a1", "a", "n")).unwrap();
    });
    over_starts(&mut site, |site| {
        assert!(pairs(site, |tie: &Tie| tie.id.to_string()).is_empty());
        assert!(pairs(site, |link: &Link| link.id.to_string()).is_empty());
    });
}

/// The row that names comes first, and the one that it names under another
/// root later.
#[test]
fn a_row_that_another_one_waits_for_comes_under_the_same_root() {
    let mut site = two_plans("re-waits");
    let tie = Tie {
        id: "x".into(),
        plan_id: "a".into(),
        step_id: "late".into(),
    };
    assert_eq!(site.persist(&tie, SET), Ok(()));
    let refused = |site: &Site| {
        let told = site.persist(&step("late", "b", "n"), SET).unwrap_err();
        assert!(told.contains("Tie x"), "{told}");
    };
    refused(&site);
    site.flush();
    site.restart();
    refused(&site);
    assert_eq!(site.persist(&step("late", "a", "n"), SET), Ok(()));
    site.flush();
    site.restart();
    assert_eq!(pairs(&site, |tie: &Tie| tie.id.to_string()), ["x"]);
}

/// A peer can write what this store refuses. It is served, since its root is
/// right, and no removal here goes over to another root because of it.
#[test]
fn a_removal_does_not_go_over_to_another_root() {
    let (mut site, mut peer, root) = shared_with_a_peer("re-over");
    site.run("ann", "t1", |run| {
        run.emit_set(&plan("q", "n")).unwrap();
        run.emit_set(&step("q1", "q", "n")).unwrap();
    });
    let fields = [("id", "\"x\""), ("planId", "\"p\""), ("stepId", "\"q1\"")];
    accepted(&site.receive(vec![peer.write(root, here("Tie"), "x", &fields)]));
    site.restart();
    let ties = |site: &Site| pairs(site, |tie: &Tie| tie.id.to_string());
    assert_eq!(ties(&site), ["x"]);
    site.run("ann", "t2", |run| {
        run.emit_del(&step("q1", "q", "n")).unwrap();
    });
    over_starts(&mut site, |site| assert_eq!(ties(site), ["x"]));
    site.run("ann", "t3", |run| run.emit_del(&plan("p", "n")).unwrap());
    over_starts(&mut site, |site| assert!(ties(site).is_empty()));
}

/// Linked for their types.
#[test]
fn the_types_here_pass_the_check_of_a_start() {
    myko::item::validate_type_kinds().unwrap();
    let _ = (Plan::ENTITY_NAME_STATIC, Step::ENTITY_NAME_STATIC);
}
