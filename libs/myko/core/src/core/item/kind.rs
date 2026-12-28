//! Which rows leave a node: the kind of a type.
//!
//! A type says its kind in `#[myko_item]`.
//!
//! | Form | Where a row sits | Leaves the node |
//! |---|---|---|
//! | `shared(root)` | Under a root that is the row itself. | To nodes that copy that root. |
//! | `shared(below = field)` | Under the root of the row that `field` names. | With that root. |
//! | `shared(below = field)`, the field empty | Under the private root of the node. | Never. |
//! | `local` | Under the private root of the node. | Never. |
//! | `transient` | Nowhere. No store gets it. | Never by a store. |
//!
//! **A type that says nothing is local.** So nothing is shared by accident. A
//! relation shares nothing by itself either: a type is only shared below a
//! parent when it names that relation.
//!
//! ```
//! # pub use myko::*;
//! mod plan {
//!     use myko::prelude::*;
//!
//!     #[myko_item(shared(root))]
//!     pub struct Plan {
//!         pub name: String,
//!     }
//! }
//! mod step {
//!     use super::plan::{Plan, PlanId};
//!     use myko::prelude::*;
//!
//!     #[myko_item(shared(below = plan_id))]
//!     pub struct Step {
//!         #[belongs_to(Plan)]
//!         pub plan_id: PlanId,
//!         // Another relation can name a row anywhere. It decides nothing.
//!         #[belongs_to(Step)]
//!         pub after: Option<StepId>,
//!     }
//! }
//! # fn main() {
//! assert_eq!(myko::item::root_type("Step"), Some("Plan"));
//! # }
//! ```
//!
//! # A parent that does not take the row along
//!
//! The field of `below` can be a relation, as above. Then the row is removed
//! with its parent, and the field is required. It can also be a plain field
//! whose type is the id type of the parent. Nothing removes the row with its
//! parent then, and the field can be an `Option`. A row whose field is empty
//! has no root that is shared: it stays with the node that wrote it.
//!
//! ```
//! # pub use myko::*;
//! mod plan {
//!     use myko::prelude::*;
//!
//!     #[myko_item(shared(root))]
//!     pub struct Plan {
//!         pub name: String,
//!     }
//! }
//! mod file {
//!     use super::plan::PlanId;
//!     use myko::prelude::*;
//!
//!     #[myko_item(shared(below = plan_id))]
//!     pub struct File {
//!         pub plan_id: Option<PlanId>,
//!     }
//! }
//! # fn main() {
//! assert_eq!(myko::item::root_type("File"), Some("Plan"));
//! # }
//! ```
//!
//! A row keeps the root that its first write gave it. A write that names
//! another parent under another root, a first parent, or none any more, is
//! refused.
//!
//! # What the compiler refuses
//!
//! A shared type below one that is not shared:
//!
//! ```compile_fail,E0080
//! # pub use myko::*;
//! mod plan {
//!     use myko::prelude::*;
//!
//!     #[myko_item]
//!     pub struct Plan {}
//! }
//! mod step {
//!     use super::plan::{Plan, PlanId};
//!     use myko::prelude::*;
//!
//!     #[myko_item(shared(below = plan_id))]
//!     pub struct Step {
//!         #[belongs_to(Plan)]
//!         pub plan_id: PlanId,
//!     }
//! }
//! # fn main() {}
//! ```
//!
//! Types that name each other and never reach a root:
//!
//! ```compile_fail,E0391
//! # pub use myko::*;
//! mod left {
//!     use super::right::{Right, RightId};
//!     use myko::prelude::*;
//!
//!     #[myko_item(shared(below = right_id))]
//!     pub struct Left {
//!         #[belongs_to(Right)]
//!         pub right_id: RightId,
//!     }
//! }
//! mod right {
//!     use super::left::{Left, LeftId};
//!     use myko::prelude::*;
//!
//!     #[myko_item(shared(below = left_id))]
//!     pub struct Right {
//!         #[belongs_to(Left)]
//!         pub left_id: LeftId,
//!     }
//! }
//! # fn main() {}
//! ```
//!
//! A shared edge with a unique pair of ends. Two nodes can each make the pair
//! before they hear of each other, and no node can say which of the two is
//! wrong:
//!
//! ```compile_fail,E0080
//! # pub use myko::*;
//! mod plan {
//!     use myko::prelude::*;
//!
//!     #[myko_item(shared(root))]
//!     pub struct Plan {}
//! }
//! mod link {
//!     use super::plan::{Plan, PlanId};
//!     use myko::{graph::*, prelude::*};
//!
//!     #[myko_item(shared(below = from))]
//!     pub struct Link {
//!         #[belongs_to(Plan)]
//!         pub from: PlanId,
//!         pub to: PlanId,
//!     }
//!
//!     #[myko_edge]
//!     impl GraphEdge for Link {
//!         type Ends = Directed<ConcreteEndpoint<Plan>, ConcreteEndpoint<Plan>>;
//!         fn ends(&self) -> <Self::Ends as EdgeEnds>::Values {
//!             (self.from.clone(), self.to.clone())
//!         }
//!         const PAIR_POLICY: PairPolicy = PairPolicy::Unique;
//!     }
//! }
//! # fn main() {}
//! ```
//!
//! The macro also refuses a relation that can be empty, one that is no
//! relation, a type below itself, and a transient type that is undoable.
//!
//! # What a removal takes along
//!
//! `#[belongs_to(..)]` and `#[owns_many(..)]` remove a row with its parent. A
//! relation that only names a row removes nothing, and decides nothing here.
//!
//! | The child | Its parent must be |
//! |---|---|
//! | shared | shared, under the same root. A node that copies the root then has both or neither. |
//! | stored, so shared or local | stored. No store has a transient row, so none would remove the child with it. |
//!
//! A type that says its kind does not compile otherwise, and the parent or the
//! child it names must be in scope for that:
//!
//! ```compile_fail,E0080
//! # pub use myko::*;
//! mod plan {
//!     use myko::prelude::*;
//!
//!     #[myko_item(shared(root))]
//!     pub struct Plan {}
//! }
//! mod folder {
//!     use myko::prelude::*;
//!
//!     #[myko_item(local)]
//!     pub struct Folder {}
//! }
//! mod step {
//!     use super::{
//!         folder::{Folder, FolderId},
//!         plan::{Plan, PlanId},
//!     };
//!     use myko::prelude::*;
//!
//!     /// Removed with its folder, which a node that copies the plan lacks.
//!     #[myko_item(shared(below = plan_id))]
//!     pub struct Step {
//!         #[belongs_to(Plan)]
//!         pub plan_id: PlanId,
//!         #[belongs_to(Folder)]
//!         pub folder_id: FolderId,
//!     }
//! }
//! # fn main() {}
//! ```
//!
//! An edge that goes with its end, which can be on this node only:
//!
//! ```compile_fail,E0080
//! # pub use myko::*;
//! mod plan {
//!     use myko::prelude::*;
//!
//!     #[myko_item(shared(root))]
//!     pub struct Plan {}
//! }
//! mod folder {
//!     use myko::prelude::*;
//!
//!     #[myko_item(local)]
//!     pub struct Folder {}
//! }
//! mod link {
//!     use super::{
//!         folder::{Folder, FolderId},
//!         plan::{Plan, PlanId},
//!     };
//!     use myko::{graph::*, prelude::*};
//!
//!     #[myko_item(shared(below = from))]
//!     pub struct Link {
//!         #[belongs_to(Plan)]
//!         pub from: PlanId,
//!         pub to: FolderId,
//!     }
//!
//!     #[myko_edge]
//!     impl GraphEdge for Link {
//!         type Ends = Directed<ConcreteEndpoint<Plan>, ConcreteEndpoint<Folder>>;
//!         fn ends(&self) -> <Self::Ends as EdgeEnds>::Values {
//!             (self.from.clone(), self.to.clone())
//!         }
//!     }
//! }
//! # fn main() {}
//! ```
//!
//! ```compile_fail,E0080
//! # pub use myko::*;
//! mod cursor {
//!     use myko::prelude::*;
//!
//!     #[myko_item(transient)]
//!     pub struct Cursor {}
//! }
//! mod mark {
//!     use super::cursor::{Cursor, CursorId};
//!     use myko::prelude::*;
//!
//!     /// Stored, and removed with a row that no store has.
//!     #[myko_item(local)]
//!     pub struct Mark {
//!         #[belongs_to(Cursor)]
//!         pub cursor_id: CursorId,
//!     }
//! }
//! # fn main() {}
//! ```
//!
//! The same is asked of `#[ensure_for(..)]` and of an end of an edge that
//! takes the edge along, which it does by default. An end with
//! [`RetainDangling`](crate::graph::EndpointDeletePolicy::RetainDangling) can
//! name a row anywhere.
//!
//! A type that says nothing is checked when a program starts.
//!
//! # What a store refuses
//!
//! Two roots of one type have rows of the same types under them. So only the
//! rows can tell whether a row and one that it goes with are under one root. A
//! store that keeps roots asks [`goes_with`] and refuses the write when they
//! are not.
//!
//! # What is checked when a program starts
//!
//! [`validate_type_kinds`] asks the same of all types that are linked, so a
//! registration written by hand, or one name with two meanings, does not pass.
//! A server and a client call it before they do anything.
//!
//! A service that joins a network calls [`validate_kinds_stated`], also in its
//! own tests. It refuses a type that says nothing.

use std::{
    collections::{BTreeMap, HashMap},
    sync::OnceLock,
};

use serde_json::Value;

use super::traits::{AnyItem, lookup_item_registration, registered_entity_types};
use crate::{
    graph::{
        EdgeRegistration, EndpointDeletePolicy, EndpointRequirement, EntityRef, PairPolicy,
        requirement_names,
    },
    relationship::{ArrayExtractor, FkExtractor, Relation, iter_relations},
};

/// Which rows of a type leave the node, see the [module](self).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeKind {
    Shared(SharedAt),
    Local,
    Transient,
}

/// Where the root of a shared row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedAt {
    /// The row is a root.
    Root,
    /// The row that a field names is under it, or is it.
    Below {
        parent: &'static str,
        /// The field that names the parent, as in JSON.
        field: &'static str,
        /// Whether a row can have no parent. Such a row is under no root that
        /// is shared: it stays under the private root of the node that wrote
        /// it. Only a field with no relation can be empty, so nothing removes
        /// the row with its parent.
        optional: bool,
    },
}

/// What a type says of its kind, generated by `#[myko_item]`. A type that says
/// nothing has none.
pub struct TypeKindRegistration {
    pub entity_type: &'static str,
    pub kind: TypeKind,
}
inventory::collect!(TypeKindRegistration);

/// Every distinct statement of each type.
struct Kinds(BTreeMap<&'static str, Vec<TypeKind>>);

impl Kinds {
    fn of<'a>(registrations: impl IntoIterator<Item = &'a TypeKindRegistration>) -> Self {
        let mut kinds: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for registration in registrations {
            let stated = kinds.entry(registration.entity_type).or_default();
            if !stated.contains(&registration.kind) {
                stated.push(registration.kind);
            }
        }
        Self(kinds)
    }

    fn linked() -> &'static Self {
        static LINKED: OnceLock<Kinds> = OnceLock::new();
        LINKED.get_or_init(|| Self::of(inventory::iter::<TypeKindRegistration>))
    }

    fn stated(&self, entity_type: &str) -> Option<TypeKind> {
        match self.0.get(entity_type)?.as_slice() {
            [kind] => Some(*kind),
            _ => None,
        }
    }

    /// The root type above a shared type, or why there is none.
    fn root(&self, entity_type: &'static str) -> Result<&'static str, String> {
        let mut path = vec![entity_type];
        let mut at = entity_type;
        loop {
            let parent = match self.stated(at) {
                Some(TypeKind::Shared(SharedAt::Root)) => return Ok(at),
                Some(TypeKind::Shared(SharedAt::Below { parent, .. })) => parent,
                Some(TypeKind::Local | TypeKind::Transient) | None => {
                    return Err(format!(
                        "`{entity_type}` is shared and has no path to a root: {at} is not shared \
                         (path: {})",
                        path.join(" -> ")
                    ));
                }
            };
            let again = path.contains(&parent);
            path.push(parent);
            if again {
                return Err(format!(
                    "`{entity_type}` is shared and has no path to a root: its path goes in a \
                     circle (path: {})",
                    path.join(" -> ")
                ));
            }
            at = parent;
        }
    }

    /// Why a removal takes along a row that it must not, for each `child`
    /// that is removed with its `parent`.
    fn removal_faults(&self, removals: impl IntoIterator<Item = Removal>) -> Vec<String> {
        let mut faults = Vec::new();
        for Removal { child, parent, how } in removals {
            if child == parent {
                if self.stated(child) == Some(ROOT) {
                    faults.push(format!(
                        "each `{child}` is a root of its own, and one that {how} another \
                         `{parent}` would go with a row under another root"
                    ));
                }
                continue;
            }
            let (of_child, of_parent) = (self.stated(child), self.stated(parent));
            if matches!(of_child, Some(TypeKind::Shared(_))) {
                let roots = (self.root(child), self.root(parent));
                let same = matches!(&roots, (Ok(one), Ok(other)) if one == other);
                if same && of_child == Some(ROOT) {
                    faults.push(format!(
                        "each `{child}` is a root of its own, and one that {how} `{parent}` \
                         would go with a row under another root"
                    ));
                }
                // A shared type without a root is said by itself.
                if !same && roots.0.is_ok() {
                    faults.push(format!(
                        "`{child}` is shared and {how} `{parent}`, whose removal removes it. \
                         `{parent}` is not shared under the same root, so a node could hold one \
                         without the other"
                    ));
                }
            }
            let is_stored = of_child != Some(TypeKind::Transient);
            if is_stored && of_parent == Some(TypeKind::Transient) {
                faults.push(format!(
                    "`{child}` is stored and {how} `{parent}`, which is transient. No store has \
                     a `{parent}`, so none removes the `{child}` with it"
                ));
            }
        }
        faults.sort_unstable();
        faults.dedup();
        faults
    }

    fn faults(&self, unique_edges: impl IntoIterator<Item = &'static str>) -> Vec<String> {
        let mut faults = Vec::new();
        for (entity_type, stated) in &self.0 {
            match stated.as_slice() {
                [TypeKind::Shared(_)] => faults.extend(self.root(entity_type).err()),
                [_] => {}
                several => faults.push(format!(
                    "`{entity_type}` says that it is of more than one kind: {several:?}"
                )),
            }
        }
        for edge in unique_edges {
            if matches!(self.stated(edge), Some(TypeKind::Shared(_))) {
                faults.push(format!(
                    "`{edge}` is shared and has a unique pair of ends. Two nodes can each make \
                     the pair. Allow parallel edges, or make the type local"
                ));
            }
        }
        faults
    }
}

const ROOT: TypeKind = TypeKind::Shared(SharedAt::Root);

/// What stands for the parent of an edge whose end can be any item.
const ANY_ITEM: &str = "any item";

/// A relation whose parent takes the child along when it is removed.
#[derive(Clone, Copy)]
struct Removal {
    child: &'static str,
    /// [`ANY_ITEM`] when it can be of any type.
    parent: &'static str,
    /// How the child stands to the parent, as a sentence has it.
    how: &'static str,
}

impl Removal {
    fn linked() -> impl Iterator<Item = Self> {
        let relations = iter_relations().flat_map(|registration| match registration.relation {
            Relation::BelongsTo {
                local_type,
                foreign_type,
                ..
            } => vec![Self {
                child: local_type,
                parent: foreign_type,
                how: "belongs to",
            }],
            Relation::OwnsMany {
                local_type,
                foreign_type,
                ..
            } => vec![Self {
                child: foreign_type,
                parent: local_type,
                how: "is owned by",
            }],
            Relation::EnsureFor {
                local_type,
                dependencies,
                ..
            } => dependencies
                .iter()
                .map(|dependency| Self {
                    child: local_type,
                    parent: dependency.foreign_type,
                    how: "is made for",
                })
                // NOTE(ts): only a shared row can go with one that another
                // node lacks. A local one is made again as this node needs it.
                .filter(|removal| {
                    matches!(stated_type_kind(removal.child), Some(TypeKind::Shared(_)))
                })
                .collect(),
        });
        let edges = inventory::iter::<EdgeRegistration>
            .into_iter()
            .filter(|edge| matches!(stated_type_kind(edge.edge_type), Some(TypeKind::Shared(_))))
            .flat_map(|edge| {
                cascading_ends(edge).flat_map(|end| {
                    let names = requirement_names(&end);
                    let names = names.unwrap_or_else(|| vec![ANY_ITEM]);
                    names.into_iter().map(|parent| Self {
                        child: edge.edge_type,
                        parent,
                        how: "is an edge that goes with an end that is",
                    })
                })
            });
        relations.chain(edges)
    }
}

/// What can be at each end of an edge whose removal removes the edge.
fn cascading_ends(edge: &EdgeRegistration) -> impl Iterator<Item = EndpointRequirement> {
    edge.endpoints
        .iter()
        .zip([edge.a_delete, edge.b_delete])
        .filter(|(_, policy)| *policy == EndpointDeletePolicy::CascadeEdge)
        .map(|(end, _)| (end.requirement)())
}

/// One way in which a row of a shared type names rows that go with it, or that
/// it goes with.
#[derive(Clone, Copy)]
enum Naming {
    One(&'static str, FkExtractor),
    Many(&'static str, ArrayExtractor),
    Ends(&'static EdgeRegistration),
}

impl Naming {
    /// Each naming of a shared type but the one that leads to its root.
    fn linked() -> HashMap<&'static str, Vec<Self>> {
        let mut found: HashMap<&'static str, Vec<Self>> = HashMap::new();
        for registration in iter_relations() {
            match &registration.relation {
                Relation::BelongsTo {
                    local_type,
                    foreign_type,
                    fk_field_json,
                    extract_fk,
                    ..
                } => {
                    let leads = matches!(
                        stated_type_kind(local_type),
                        Some(TypeKind::Shared(SharedAt::Below { field, .. })) if field == *fk_field_json
                    );
                    if !leads {
                        let naming = Self::One(foreign_type, *extract_fk);
                        found.entry(local_type).or_default().push(naming);
                    }
                }
                Relation::OwnsMany {
                    local_type,
                    foreign_type,
                    extract_ids,
                    ..
                } => {
                    let naming = Self::Many(foreign_type, *extract_ids);
                    found.entry(local_type).or_default().push(naming);
                }
                Relation::EnsureFor {
                    local_type,
                    dependencies,
                    ..
                } => {
                    let namings = dependencies.iter().map(|dependency| {
                        Self::One(dependency.foreign_type, dependency.extract_fk)
                    });
                    found.entry(local_type).or_default().extend(namings);
                }
            }
        }
        for edge in inventory::iter::<EdgeRegistration> {
            if cascading_ends(edge).next().is_some() {
                let namings = found.entry(edge.edge_type).or_default();
                namings.push(Self::Ends(edge));
            }
        }
        found.retain(|name, _| matches!(stated_type_kind(name), Some(TypeKind::Shared(_))));
        found
    }

    fn rows(self, item: &dyn AnyItem) -> Vec<EntityRef> {
        match self {
            Self::One(ty, id) => id(item.as_any())
                .map(|id| EntityRef::new(ty, id))
                .into_iter()
                .collect(),
            Self::Many(ty, ids) => ids(item.as_any())
                .into_iter()
                .flatten()
                .map(|id| EntityRef::new(ty, id))
                .collect(),
            Self::Ends(edge) => {
                let Ok(ends) = (edge.extract)(item) else {
                    return Vec::new();
                };
                [(ends.a, edge.a_delete), (ends.b, edge.b_delete)]
                    .into_iter()
                    .filter(|(_, policy)| *policy == EndpointDeletePolicy::CascadeEdge)
                    .map(|(end, _)| end.entity)
                    .collect()
            }
        }
    }
}

fn namings(entity_type: &str) -> &'static [Naming] {
    static LINKED: OnceLock<HashMap<&'static str, Vec<Naming>>> = OnceLock::new();
    let linked = LINKED.get_or_init(Naming::linked);
    linked.get(entity_type).map_or(&[], Vec::as_slice)
}

/// Whether [`goes_with`] can name a row for `entity_type`.
#[must_use]
pub fn goes_with_others(entity_type: &str) -> bool {
    !namings(entity_type).is_empty()
}

/// The rows that a row of a shared type names in a relation that removes one
/// with the other. All of them have to be under its root. The parent that
/// leads to its root is not among them.
///
/// Nothing is named by a row that does not decode, since no relation reads it.
#[must_use]
pub fn goes_with(entity_type: &str, row: &Value) -> Vec<EntityRef> {
    let namings = namings(entity_type);
    if namings.is_empty() {
        return Vec::new();
    }
    let item =
        lookup_item_registration(entity_type).and_then(|item| (item.parse)(row.clone()).ok());
    item.map_or_else(Vec::new, |item| {
        namings
            .iter()
            .flat_map(|naming| naming.rows(&*item))
            .collect()
    })
}

/// Whether an edge can go with an end of the type that `end` tells of, see
/// [`EndpointSpec::SHARED_ROOT`](crate::graph::EndpointSpec::SHARED_ROOT). For
/// a check in a constant.
#[doc(hidden)]
#[must_use]
pub const fn edge_goes_with(
    edge: Option<&'static str>,
    policy: EndpointDeletePolicy,
    end: Option<Option<&'static str>>,
) -> bool {
    match (edge, policy, end) {
        (Some(_), EndpointDeletePolicy::CascadeEdge, Some(end)) => same_root(edge, end),
        _ => true,
    }
}

/// Whether two types are under the same root. For a check in a constant: a
/// type that is not shared has `None`, and is under no root.
#[must_use]
pub const fn same_root(one: Option<&'static str>, other: Option<&'static str>) -> bool {
    let (Some(one), Some(other)) = (one, other) else {
        return false;
    };
    let (mut one, mut other) = (one.as_bytes(), other.as_bytes());
    loop {
        match (one, other) {
            ([], []) => return true,
            ([first, rest @ ..], [second, others @ ..]) if *first == *second => {
                one = rest;
                other = others;
            }
            _ => return false,
        }
    }
}

/// The kind of `entity_type`. One that says nothing is [`TypeKind::Local`],
/// and so is one whose statements disagree.
#[must_use]
pub fn type_kind(entity_type: &str) -> TypeKind {
    stated_type_kind(entity_type).unwrap_or(TypeKind::Local)
}

/// What `entity_type` says of its kind.
#[must_use]
pub fn stated_type_kind(entity_type: &str) -> Option<TypeKind> {
    // Asked for each write, so it is one look in a map.
    static STATED: OnceLock<HashMap<&'static str, TypeKind, ahash::RandomState>> = OnceLock::new();
    let stated = STATED.get_or_init(|| {
        let kinds = Kinds::linked();
        kinds
            .0
            .keys()
            .filter_map(|name| Some((*name, kinds.stated(name)?)))
            .collect()
    });
    stated.get(entity_type).copied()
}

/// The type of the root that a row of `entity_type` is under. `None` for a type
/// that is not shared.
#[must_use]
pub fn root_type(entity_type: &str) -> Option<&'static str> {
    let kinds = Kinds::linked();
    let (name, _) = kinds.0.get_key_value(entity_type)?;
    kinds.root(name).ok()
}

/// Checks what the linked types say of their kinds.
///
/// # Errors
/// Names each shared type that has no path to a root or has a unique pair of
/// ends, each type of more than one kind, and each parent whose removal takes
/// along a row that it must not, see the [module](self).
pub fn validate_type_kinds() -> anyhow::Result<()> {
    let unique = inventory::iter::<EdgeRegistration>
        .into_iter()
        .filter(|edge| edge.pair_policy == PairPolicy::Unique)
        .map(|edge| edge.edge_type);
    let kinds = Kinds::linked();
    let mut faults = kinds.faults(unique);
    faults.extend(kinds.removal_faults(Removal::linked()));
    refuse(&faults)
}

/// As [`validate_type_kinds`], and every linked type says its kind. A service
/// that joins a network checks this before it joins, and in its own tests.
///
/// # Errors
/// As [`validate_type_kinds`], and names each type that says nothing.
pub fn validate_kinds_stated() -> anyhow::Result<()> {
    validate_type_kinds()?;
    let mut silent: Vec<_> = registered_entity_types()
        .filter(|entity_type| stated_type_kind(entity_type).is_none())
        .map(|entity_type| {
            format!(
                "`{entity_type}` does not say whether its rows are shared. Write \
                 `#[myko_item(local)]`, `shared(..)` or `transient`"
            )
        })
        .collect();
    silent.sort_unstable();
    refuse(&silent)
}

fn refuse(faults: &[String]) -> anyhow::Result<()> {
    if faults.is_empty() {
        return Ok(());
    }
    anyhow::bail!("{}", faults.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::{
        ANY_ITEM, Kinds, ROOT, Removal, SharedAt, TypeKind, TypeKindRegistration, same_root,
    };

    const fn below(parent: &'static str) -> TypeKind {
        TypeKind::Shared(SharedAt::Below {
            parent,
            field: "parentId",
            optional: false,
        })
    }

    fn kinds(stated: &[(&'static str, TypeKind)]) -> Kinds {
        let stated: Vec<_> = stated
            .iter()
            .map(|(entity_type, kind)| TypeKindRegistration {
                entity_type,
                kind: *kind,
            })
            .collect();
        Kinds::of(&stated)
    }

    #[test]
    fn a_path_that_ends_at_a_root_is_followed() {
        let kinds = kinds(&[
            ("Plan", ROOT),
            ("Step", below("Plan")),
            ("Note", below("Step")),
        ]);
        assert_eq!(kinds.root("Note"), Ok("Plan"));
        assert_eq!(kinds.faults([]), Vec::<String>::new());
    }

    #[test]
    fn a_shared_type_without_a_root_is_refused() {
        for (parent, stated) in [
            ("a silent type", None),
            ("a local type", Some(TypeKind::Local)),
            ("a transient type", Some(TypeKind::Transient)),
        ] {
            let mut all = vec![("Note", below("Step")), ("Step", below("Plan"))];
            all.extend(stated.map(|kind| ("Plan", kind)));
            let faults = kinds(&all).faults([]);
            assert_eq!(faults.len(), 2, "{parent}: {faults:?}");
            assert!(
                faults
                    .iter()
                    .all(|fault| fault.contains("Plan is not shared")),
                "{parent}: {faults:?}"
            );
        }
    }

    #[test]
    fn a_circle_is_refused_and_ends() {
        let faults = kinds(&[
            ("Left", below("Right")),
            ("Right", below("Left")),
            ("Under", below("Left")),
            ("Alone", below("Alone")),
        ])
        .faults([]);
        assert_eq!(faults.len(), 4, "{faults:?}");
        assert!(
            faults.iter().all(|fault| fault.contains("circle")),
            "{faults:?}"
        );
    }

    #[test]
    fn two_statements_that_disagree_are_refused_and_share_nothing() {
        let kinds = kinds(&[
            ("Plan", ROOT),
            ("Plan", TypeKind::Local),
            ("Step", below("Plan")),
        ]);
        assert_eq!(kinds.stated("Plan"), None);
        let faults = kinds.faults([]);
        assert_eq!(faults.len(), 2, "{faults:?}");
        assert!(
            faults
                .iter()
                .any(|fault| fault.contains("more than one kind"))
        );
    }

    const fn removal(child: &'static str, how: &'static str, parent: &'static str) -> Removal {
        Removal { child, parent, how }
    }

    #[test]
    fn a_shared_row_goes_only_with_a_parent_under_its_root() {
        let kinds = kinds(&[
            ("Plan", ROOT),
            ("Board", ROOT),
            ("Step", below("Plan")),
            ("Card", below("Board")),
            ("Folder", TypeKind::Local),
            ("Draft", TypeKind::Local),
        ]);
        // Under the same root, and a local child of anything stored.
        let fine = [
            removal("Step", "belongs to", "Plan"),
            removal("Draft", "belongs to", "Step"),
            removal("Draft", "is owned by", "Folder"),
            removal("Draft", "belongs to", "Silent"),
            removal("Step", "belongs to", "Step"),
        ];
        assert_eq!(kinds.removal_faults(fine), Vec::<String>::new());
        for (broken, says) in [
            (
                removal("Step", "belongs to", "Folder"),
                "`Step` is shared and belongs to `Folder`",
            ),
            (
                removal("Step", "is owned by", "Card"),
                "`Step` is shared and is owned by `Card`",
            ),
            (
                removal("Step", "belongs to", "Silent"),
                "`Step` is shared and belongs to `Silent`",
            ),
            (
                removal("Plan", "belongs to", "Board"),
                "`Plan` is shared and belongs to `Board`",
            ),
            (
                removal("Step", "is made for", "Folder"),
                "`Step` is shared and is made for `Folder`",
            ),
            (
                removal("Step", "goes with", ANY_ITEM),
                "`Step` is shared and goes with `any item`",
            ),
            (
                removal("Plan", "belongs to", "Plan"),
                "each `Plan` is a root of its own",
            ),
            (
                removal("Plan", "belongs to", "Step"),
                "each `Plan` is a root of its own",
            ),
        ] {
            let faults = kinds.removal_faults([broken]);
            assert!(
                matches!(faults.as_slice(), [fault] if fault.contains(says)),
                "{says}: {faults:?}"
            );
        }
    }

    #[test]
    fn a_stored_row_does_not_go_with_a_transient_parent() {
        let kinds = kinds(&[
            ("Cursor", TypeKind::Transient),
            ("Trail", TypeKind::Transient),
            ("Mark", TypeKind::Local),
            ("Plan", ROOT),
        ]);
        let fine = [
            removal("Trail", "belongs to", "Cursor"),
            removal("Trail", "belongs to", "Mark"),
        ];
        assert_eq!(kinds.removal_faults(fine), Vec::<String>::new());
        for child in ["Mark", "Silent", "Plan"] {
            for how in ["belongs to", "is owned by"] {
                let faults = kinds.removal_faults([removal(child, how, "Cursor")]);
                let says = format!("`{child}` is stored and {how} `Cursor`, which is transient");
                assert!(
                    faults.iter().any(|fault| fault.contains(&says)),
                    "{faults:?}"
                );
            }
        }
    }

    #[test]
    fn roots_are_the_same_by_their_names() {
        assert!(same_root(Some("Plan"), Some("Plan")));
        assert!(!same_root(Some("Plan"), Some("Plane")));
        assert!(!same_root(Some("Plan"), Some("Flan")));
        assert!(!same_root(None, Some("Plan")));
        assert!(!same_root(Some("Plan"), None));
        assert!(!same_root(None, None));
    }

    #[test]
    fn a_unique_pair_is_refused_only_where_it_is_shared() {
        let kinds = kinds(&[
            ("Plan", ROOT),
            ("SharedPair", below("Plan")),
            ("LocalPair", TypeKind::Local),
        ]);
        let faults = kinds.faults(["SharedPair", "LocalPair", "SilentPair"]);
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert!(faults.iter().all(|fault| fault.contains("`SharedPair`")));
    }
}
