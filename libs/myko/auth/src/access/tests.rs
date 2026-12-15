use super::*;
use crate::scopes::{EntityScopeRegistration, ScopeInheritanceRegistration};

const PROJECT: &str = "UnitAccessProject";
const SCENE: &str = "UnitAccessScene";
inventory::submit! { EntityScopeRegistration { entity_type: PROJECT } }
inventory::submit! { EntityScopeRegistration { entity_type: SCENE } }
inventory::submit! { ScopeInheritanceRegistration { parent_entity: PROJECT, child_entity: SCENE } }

fn scope(entity_type: &'static str, action: EntityAction) -> EntityScope {
    EntityScope {
        entity_type,
        action,
    }
}
fn read(t: &'static str) -> EntityScope {
    scope(t, EntityAction::Read)
}
fn write(t: &'static str) -> EntityScope {
    scope(t, EntityAction::Write)
}
fn allow(scopes: &[EntityScope]) -> Capability {
    Capability::new(scopes.to_vec())
}
fn node(id: &str) -> ResourceRef {
    ResourceRef {
        entity_type: PROJECT,
        id: id.into(),
    }
}
fn role(name: &str) -> SubjectRef {
    SubjectRef::Role(RoleKey(name.into()))
}
fn everyone() -> SubjectRef {
    SubjectRef::Role(RoleKey::everyone())
}
fn user(name: &str) -> SubjectRef {
    SubjectRef::Principal(name.into())
}
fn under(paths: &[&[&str]]) -> Content {
    Content::Under(
        paths
            .iter()
            .map(|p| p.iter().map(|id| node(id)).collect::<AncestryPath>())
            .collect(),
    )
}
fn who(roles: &[&str]) -> Who {
    Who {
        principal: "alice".into(),
        roles: roles.iter().map(|r| RoleKey((*r).into())).collect(),
    }
}

struct Case {
    name: &'static str,
    roles: &'static [&'static str],
    root: Vec<(SubjectRef, Capability)>,
    grants: Vec<(&'static str, SubjectRef, Capability)>,
    scope: EntityScope,
    content: Content,
    allowed: bool,
}

#[allow(clippy::too_many_lines, reason = "one row per case")]
fn row_cases() -> Vec<Case> {
    vec![
        Case {
            name: "global role allow applies to every row",
            roles: &["editor"],
            root: vec![(role("editor"), allow(&[read(SCENE)]))],
            grants: vec![],
            scope: read(SCENE),
            content: under(&[&["s1", "p1"]]),
            allowed: true,
        },
        Case {
            name: "global allow follows catalog type inheritance",
            roles: &["editor"],
            root: vec![(role("editor"), allow(&[read(PROJECT)]))],
            grants: vec![],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: true,
        },
        Case {
            name: "no verdict anywhere denies",
            roles: &["editor"],
            root: vec![],
            grants: vec![],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: false,
        },
        Case {
            name: "scoped allow is inherited down the tree",
            roles: &["editor"],
            root: vec![],
            grants: vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["s1", "p1"]]),
            allowed: true,
        },
        Case {
            name: "scoped allow does not leak to a sibling",
            roles: &["editor"],
            root: vec![],
            grants: vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["s2", "p2"]]),
            allowed: false,
        },
        Case {
            name: "another user's grant is ignored",
            roles: &[],
            root: vec![],
            grants: vec![("p1", user("bob"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: false,
        },
        Case {
            name: "a grant on one node adds to a role allow on another",
            roles: &["editor"],
            root: vec![(role("editor"), allow(&[read(PROJECT)]))],
            grants: vec![("p1", user("alice"), allow(&[write(SCENE)]))],
            scope: write(SCENE),
            content: under(&[&["s1", "p1"]]),
            allowed: true,
        },
        Case {
            name: "@everyone grant reaches a caller with no roles",
            roles: &[],
            root: vec![],
            grants: vec![("p1", everyone(), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["s1", "p1"]]),
            allowed: true,
        },
        Case {
            name: "a grant on a child does not reach its parent",
            roles: &["editor"],
            root: vec![],
            grants: vec![("s1", role("editor"), allow(&[read(PROJECT)]))],
            scope: read(PROJECT),
            content: under(&[&["p1"]]),
            allowed: false,
        },
        Case {
            name: "read needs any path",
            roles: &["editor"],
            root: vec![],
            grants: vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["p1"], &["p2"]]),
            allowed: true,
        },
        Case {
            name: "write needs every path",
            roles: &["editor"],
            root: vec![],
            grants: vec![("p1", role("editor"), allow(&[write(SCENE)]))],
            scope: write(SCENE),
            content: under(&[&["p1"], &["p2"]]),
            allowed: false,
        },
        Case {
            name: "write allowed when every path grants",
            roles: &["editor"],
            root: vec![],
            grants: vec![
                ("p1", role("editor"), allow(&[write(SCENE)])),
                ("p2", role("editor"), allow(&[write(SCENE)])),
            ],
            scope: write(SCENE),
            content: under(&[&["p1"], &["p2"]]),
            allowed: true,
        },
        Case {
            name: "orphan row uses only Root and ignores grants",
            roles: &["editor"],
            root: vec![],
            grants: vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[]),
            allowed: false,
        },
        Case {
            name: "unprotected content uses Root",
            roles: &["editor"],
            root: vec![(role("editor"), allow(&[read(SCENE)]))],
            grants: vec![],
            scope: read(SCENE),
            content: Content::Unprotected,
            allowed: true,
        },
    ]
}

#[test]
fn row_decisions() {
    for case in row_cases() {
        let access = Access::compile(
            who(case.roles),
            case.root,
            case.grants
                .into_iter()
                .map(|(id, subject, cap)| (node(id), subject, cap)),
        );
        assert_eq!(
            access.allows(case.scope, &case.content),
            case.allowed,
            "{}",
            case.name
        );
    }
}

type AttemptCase = (
    &'static str,
    Vec<(SubjectRef, Capability)>,
    Vec<(&'static str, SubjectRef, Capability)>,
    bool,
);

#[test]
fn may_attempt_finds_any_granting_content() {
    let cases: Vec<AttemptCase> = vec![
        (
            "root allow",
            vec![(role("editor"), allow(&[read(SCENE)]))],
            vec![],
            true,
        ),
        (
            "scoped allow only",
            vec![],
            vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            true,
        ),
        ("nothing", vec![], vec![], false),
    ];
    for (name, root, grants, expected) in cases {
        let access = Access::compile(
            who(&["editor"]),
            root,
            grants.into_iter().map(|(id, s, c)| (node(id), s, c)),
        );
        assert_eq!(access.may_attempt(read(SCENE)), expected, "{name}");
    }
}

#[test]
fn may_attempt_on_an_unprotected_type_consults_only_root() {
    let catalog = PermissionCatalog::registered();
    let scoped = Access::compile(
        who(&["editor"]),
        [],
        [(node("p1"), role("editor"), allow(&[read(SCENE)]))],
    );
    assert!(scoped.may_attempt_in(catalog, read(SCENE), true));
    assert!(!scoped.may_attempt_in(catalog, read(SCENE), false));

    let global = Access::compile(
        who(&["editor"]),
        [(role("editor"), allow(&[read(SCENE)]))],
        [],
    );
    assert!(global.may_attempt_in(catalog, read(SCENE), false));
}

#[test]
fn reads_every_row_only_from_root() {
    let admin = || [(role("admin"), allow(&[read(PROJECT)]))];
    assert!(Access::compile(who(&["admin"]), admin(), []).reads_every_row(SCENE));
    // A grant can only add, so a node grant never makes every row readable.
    assert!(
        !Access::compile(
            who(&["admin"]),
            [],
            [(node("p"), role("admin"), allow(&[read(PROJECT)]))]
        )
        .reads_every_row(SCENE)
    );
    assert!(!Access::compile(who(&["admin"]), [], []).reads_every_row(SCENE));
}

#[test]
fn equal_unions_share_a_fingerprint() {
    let split = Access::compile(
        who(&["a", "b"]),
        [
            (role("a"), allow(&[read(SCENE)])),
            (role("b"), allow(&[write(SCENE)])),
        ],
        [],
    );
    let joined = Access::compile(
        who(&["c"]),
        [(role("c"), allow(&[read(SCENE), write(SCENE)]))],
        [],
    );
    assert_eq!(split.fingerprint(), joined.fingerprint());
}
