//! Row content derived from declared relations: Project is securable, Scene
//! belongs to it, Source is shared through the `ProjectSource` join, Machine
//! has no securable ancestor.
#![allow(clippy::expect_used)]

use std::sync::Arc;

use crate::{
    auth::{
        Access, Capability, Content, EntityAction, EntityScope, ResourceRef, RoleKey, SubjectRef,
        Who,
    },
    item::{AnyItem, Eventable},
    relationship::{AccessTree, AncestryIndex, content_of, row_allows},
    store::StoreRegistry,
};

pub mod project {
    #[allow(clippy::wildcard_imports)]
    use crate::prelude::*;
    #[myko_item(securable)]
    pub struct AncProject {
        pub name: String,
    }
}
pub mod scene {
    use super::project::{AncProject, AncProjectId};
    #[allow(clippy::wildcard_imports)]
    use crate::prelude::*;
    #[myko_item(row_rule = super::scene_rule)]
    pub struct AncScene {
        #[belongs_to(AncProject)]
        pub project_id: AncProjectId,
        pub locked: bool,
    }
}
pub mod source {
    #[allow(clippy::wildcard_imports)]
    use crate::prelude::*;
    #[myko_item]
    #[securable_via(super::join::AncProjectSource, source_id -> project_id)]
    pub struct AncSource {
        pub url: String,
    }
}
pub mod join {
    use super::{
        project::{AncProject, AncProjectId},
        source::{AncSource, AncSourceId},
    };
    #[allow(clippy::wildcard_imports)]
    use crate::prelude::*;
    #[myko_item]
    pub struct AncProjectSource {
        #[belongs_to(AncProject)]
        pub project_id: AncProjectId,
        #[belongs_to(AncSource)]
        pub source_id: AncSourceId,
    }
}
pub mod machine {
    #[allow(clippy::wildcard_imports)]
    use crate::prelude::*;
    #[myko_item]
    pub struct AncMachine {
        pub name: String,
    }
}
use join::AncProjectSource;
use machine::AncMachine;
use project::AncProject;
use scene::AncScene;
use source::AncSource;

fn scene_rule(row: &AncScene, action: EntityAction, _: &Who) -> bool {
    action == EntityAction::Read || !row.locked
}

fn put<T: AnyItem + Eventable>(registry: &StoreRegistry, item: T) -> Arc<dyn AnyItem> {
    let row: Arc<dyn AnyItem> = Arc::new(item);
    let store = registry.get_or_create(T::ENTITY_NAME_STATIC);
    registry.step([T::ENTITY_NAME_STATIC], || {
        store.insert(row.id(), row.clone());
    });
    row
}

/// Where `row` sits, read between steps.
fn sits(registry: &StoreRegistry, row: &dyn AnyItem) -> Content {
    registry.whole(|whole| content_of(row, whole))
}

/// Where the index has row `id`.
fn indexed(index: &AncestryIndex, registry: &StoreRegistry, id: &str) -> Option<Content> {
    index
        .current(registry, &id.into())
        .map(|it| it.content.as_ref().clone())
}

fn allows(
    access: &Access,
    action: EntityAction,
    row: &dyn AnyItem,
    registry: &StoreRegistry,
) -> bool {
    registry.whole(|whole| row_allows(access, action, row, whole))
}

fn project(registry: &StoreRegistry, id: &str) {
    put(
        registry,
        AncProject {
            id: id.into(),
            name: id.into(),
        },
    );
}

fn scene(id: &str, project_id: &str, locked: bool) -> AncScene {
    AncScene {
        id: id.into(),
        project_id: project_id.into(),
        locked,
    }
}

fn under(paths: &[&[&str]]) -> Content {
    Content::Under(
        paths
            .iter()
            .map(|path| {
                path.iter()
                    .map(|id| ResourceRef {
                        entity_type: AncProject::ENTITY_NAME_STATIC,
                        id: (*id).into(),
                    })
                    .collect()
            })
            .collect(),
    )
}

#[test]
fn types_are_protected_through_declared_relations_only() {
    let tree = AccessTree::registered();
    for protected in [
        AncProject::ENTITY_NAME_STATIC,
        AncScene::ENTITY_NAME_STATIC,
        AncSource::ENTITY_NAME_STATIC,
        AncProjectSource::ENTITY_NAME_STATIC,
    ] {
        assert!(tree.is_protected(protected), "{protected}");
    }
    assert!(!tree.is_protected(AncMachine::ENTITY_NAME_STATIC));
}

#[test]
fn reparenting_a_scene_changes_its_content_and_the_index() {
    let registry = Arc::new(StoreRegistry::new());
    project(&registry, "a");
    project(&registry, "b");
    let row = put(&registry, scene("s", "a", false));
    assert_eq!(
        sits(&registry, row.as_ref()),
        under(&[&["a"]])
    );

    let index = AncestryIndex::of(&registry, AncScene::ENTITY_NAME_STATIC).expect("protected");
    assert_eq!(
        indexed(&index, &registry, "s"),
        Some(under(&[&["a"]]))
    );

    let moved = put(&registry, scene("s", "b", false));
    assert_eq!(
        sits(&registry, moved.as_ref()),
        under(&[&["b"]])
    );
    assert_eq!(
        indexed(&index, &registry, "s"),
        Some(under(&[&["b"]]))
    );

    // A dangling parent leaves only Root, for the function and the index.
    put(&registry, scene("s", "gone", false));
    assert_eq!(indexed(&index, &registry, "s"), Some(under(&[])));
}

#[test]
fn a_shared_source_has_one_path_per_owning_project() {
    let registry = Arc::new(StoreRegistry::new());
    project(&registry, "a");
    project(&registry, "b");
    let source = put(
        &registry,
        AncSource {
            id: "src".into(),
            url: "u".into(),
        },
    );
    let index = AncestryIndex::of(&registry, AncSource::ENTITY_NAME_STATIC).expect("protected");
    assert_eq!(indexed(&index, &registry, "src"), Some(under(&[])));

    for p in ["a", "b"] {
        put(
            &registry,
            AncProjectSource {
                id: format!("{p}-src").into(),
                project_id: p.into(),
                source_id: "src".into(),
            },
        );
    }
    let both = under(&[&["a"], &["b"]]);
    assert_eq!(sits(&registry, source.as_ref()), both);
    assert_eq!(indexed(&index, &registry, "src"), Some(both));

    let joins = registry.get_or_create(AncProjectSource::ENTITY_NAME_STATIC);
    registry.step([AncProjectSource::ENTITY_NAME_STATIC], || {
        joins.remove(&"b-src".into());
    });
    assert_eq!(
        indexed(&index, &registry, "src"),
        Some(under(&[&["a"]]))
    );
}

#[test]
fn an_unprotected_type_has_no_content_and_ignores_grants() {
    let registry = Arc::new(StoreRegistry::new());
    let machine = put(
        &registry,
        AncMachine {
            id: "m".into(),
            name: "m".into(),
        },
    );
    assert_eq!(
        sits(&registry, machine.as_ref()),
        Content::Unprotected
    );
    assert!(AncestryIndex::of(&registry, AncMachine::ENTITY_NAME_STATIC).is_none());

    let read = |entity_type| EntityScope {
        entity_type,
        action: EntityAction::Read,
    };
    let editor = SubjectRef::Role(RoleKey("editor".into()));
    let access = Access::compile(
        Who {
            principal: "alice".into(),
            roles: Arc::from([RoleKey("editor".into())]),
        },
        [],
        [(
            ResourceRef {
                entity_type: AncProject::ENTITY_NAME_STATIC,
                id: "a".into(),
            },
            editor,
            Capability::new(vec![
                read(AncMachine::ENTITY_NAME_STATIC),
                read(AncScene::ENTITY_NAME_STATIC),
            ]),
        )],
    );
    assert!(!access.may_attempt(read(AncMachine::ENTITY_NAME_STATIC)));
    assert!(access.may_attempt(read(AncScene::ENTITY_NAME_STATIC)));
}

#[test]
fn a_row_rule_narrows_but_never_grants() {
    let registry = Arc::new(StoreRegistry::new());
    project(&registry, "a");
    let open = put(&registry, scene("open", "a", false));
    let locked = put(&registry, scene("locked", "a", true));
    let scope = |action| EntityScope {
        entity_type: AncScene::ENTITY_NAME_STATIC,
        action,
    };
    let editor = || SubjectRef::Role(RoleKey("editor".into()));
    let who = Who {
        principal: "alice".into(),
        roles: Arc::from([RoleKey("editor".into())]),
    };
    let writer = Access::compile(
        who.clone(),
        [],
        [(
            ResourceRef {
                entity_type: AncProject::ENTITY_NAME_STATIC,
                id: "a".into(),
            },
            editor(),
            Capability::new(vec![scope(EntityAction::Read), scope(EntityAction::Write)]),
        )],
    );
    assert!(allows(
        &writer,
        EntityAction::Write,
        open.as_ref(),
        &registry
    ));
    assert!(!allows(
        &writer,
        EntityAction::Write,
        locked.as_ref(),
        &registry
    ));
    assert!(allows(
        &writer,
        EntityAction::Read,
        locked.as_ref(),
        &registry
    ));

    // The rule allows reads, yet a caller the policy denies stays denied.
    let nobody = Access::compile(who, [], []);
    assert!(!allows(
        &nobody,
        EntityAction::Read,
        open.as_ref(),
        &registry
    ));
}
