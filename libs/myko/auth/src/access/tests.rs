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
    Capability {
        allow: scopes.into(),
        deny: Box::default(),
    }
}
fn deny(scopes: &[EntityScope]) -> Capability {
    Capability {
        allow: Box::default(),
        deny: scopes.into(),
    }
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
    overwrites: Vec<(&'static str, SubjectRef, Capability)>,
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
            overwrites: vec![],
            scope: read(SCENE),
            content: under(&[&["s1", "p1"]]),
            allowed: true,
        },
        Case {
            name: "global allow follows catalog type inheritance",
            roles: &["editor"],
            root: vec![(role("editor"), allow(&[read(PROJECT)]))],
            overwrites: vec![],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: true,
        },
        Case {
            name: "no verdict anywhere denies",
            roles: &["editor"],
            root: vec![],
            overwrites: vec![],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: false,
        },
        Case {
            name: "scoped allow is inherited down the tree",
            roles: &["editor"],
            root: vec![],
            overwrites: vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["s1", "p1"]]),
            allowed: true,
        },
        Case {
            name: "scoped allow does not leak to a sibling",
            roles: &["editor"],
            root: vec![],
            overwrites: vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["s2", "p2"]]),
            allowed: false,
        },
        Case {
            name: "nearer deny overrides farther allow",
            roles: &["editor"],
            root: vec![(role("editor"), allow(&[read(SCENE)]))],
            overwrites: vec![("p1", role("editor"), deny(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["s1", "p1"]]),
            allowed: false,
        },
        Case {
            name: "nearer allow overrides farther deny",
            roles: &["editor"],
            root: vec![(role("editor"), deny(&[read(SCENE)]))],
            overwrites: vec![("s1", role("editor"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["s1", "p1"]]),
            allowed: true,
        },
        Case {
            name: "user overwrite deny beats a role allow at the same node",
            roles: &["editor"],
            root: vec![],
            overwrites: vec![
                ("p1", role("editor"), allow(&[read(SCENE)])),
                ("p1", user("alice"), deny(&[read(SCENE)])),
            ],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: false,
        },
        Case {
            name: "nearer role allow beats a farther user deny",
            roles: &["editor"],
            root: vec![(user("alice"), deny(&[read(SCENE)]))],
            overwrites: vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: true,
        },
        Case {
            name: "user overwrite allow beats role denies",
            roles: &["editor"],
            root: vec![(role("editor"), deny(&[read(SCENE)]))],
            overwrites: vec![("p1", user("alice"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: true,
        },
        Case {
            name: "another user's overwrite is ignored",
            roles: &[],
            root: vec![],
            overwrites: vec![("p1", user("bob"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: false,
        },
        Case {
            name: "@everyone deny with a role allow at the node allows",
            roles: &["crew"],
            root: vec![(everyone(), allow(&[read(SCENE)]))],
            overwrites: vec![
                ("p1", everyone(), deny(&[read(SCENE)])),
                ("p1", role("crew"), allow(&[read(SCENE)])),
            ],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: true,
        },
        Case {
            name: "@everyone deny without the role denies",
            roles: &[],
            root: vec![(everyone(), allow(&[read(SCENE)]))],
            overwrites: vec![
                ("p1", everyone(), deny(&[read(SCENE)])),
                ("p1", role("crew"), allow(&[read(SCENE)])),
            ],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: false,
        },
        Case {
            name: "@everyone deny at a node overrides a global role allow",
            roles: &["editor"],
            root: vec![(role("editor"), allow(&[read(SCENE)]))],
            overwrites: vec![("p1", everyone(), deny(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["s1", "p1"]]),
            allowed: false,
        },
        Case {
            name: "role allow at the @everyone-denied node lifts it",
            roles: &["editor"],
            root: vec![(role("editor"), allow(&[read(SCENE)]))],
            overwrites: vec![
                ("p1", everyone(), deny(&[read(SCENE)])),
                ("p1", role("editor"), allow(&[read(SCENE)])),
            ],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: true,
        },
        Case {
            name: "role deny and another role allow at one node allow",
            roles: &["crew", "guest"],
            root: vec![],
            overwrites: vec![
                ("p1", role("guest"), deny(&[read(SCENE)])),
                ("p1", role("crew"), allow(&[read(SCENE)])),
            ],
            scope: read(SCENE),
            content: under(&[&["p1"]]),
            allowed: true,
        },
        Case {
            name: "child @everyone allow reopens after a parent deny",
            roles: &[],
            root: vec![],
            overwrites: vec![
                ("p1", everyone(), deny(&[read(SCENE)])),
                ("s1", everyone(), allow(&[read(SCENE)])),
            ],
            scope: read(SCENE),
            content: under(&[&["s1", "p1"]]),
            allowed: true,
        },
        Case {
            name: "read needs any path",
            roles: &["editor"],
            root: vec![],
            overwrites: vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[&["p1"], &["p2"]]),
            allowed: true,
        },
        Case {
            name: "write needs every path",
            roles: &["editor"],
            root: vec![],
            overwrites: vec![("p1", role("editor"), allow(&[write(SCENE)]))],
            scope: write(SCENE),
            content: under(&[&["p1"], &["p2"]]),
            allowed: false,
        },
        Case {
            name: "write allowed when every path grants",
            roles: &["editor"],
            root: vec![],
            overwrites: vec![
                ("p1", role("editor"), allow(&[write(SCENE)])),
                ("p2", role("editor"), allow(&[write(SCENE)])),
            ],
            scope: write(SCENE),
            content: under(&[&["p1"], &["p2"]]),
            allowed: true,
        },
        Case {
            name: "orphan row uses only Root and ignores overwrites",
            roles: &["editor"],
            root: vec![],
            overwrites: vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            scope: read(SCENE),
            content: under(&[]),
            allowed: false,
        },
        Case {
            name: "unprotected content uses Root",
            roles: &["editor"],
            root: vec![(role("editor"), allow(&[read(SCENE)]))],
            overwrites: vec![],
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
            case.overwrites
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
        (
            "scoped role allow lifts a user root deny",
            vec![(user("alice"), deny(&[read(SCENE)]))],
            vec![("p1", role("editor"), allow(&[read(SCENE)]))],
            true,
        ),
        (
            "scoped user allow under a user root deny",
            vec![(user("alice"), deny(&[read(SCENE)]))],
            vec![("p1", user("alice"), allow(&[read(SCENE)]))],
            true,
        ),
    ];
    for (name, root, overwrites, expected) in cases {
        let access = Access::compile(
            who(&["editor"]),
            root,
            overwrites.into_iter().map(|(id, s, c)| (node(id), s, c)),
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
fn capability_rejects_contradiction() {
    assert_eq!(
        Capability::new(vec![read(SCENE)], vec![read(SCENE)]),
        Err(CapabilityError::Contradiction(read(SCENE)))
    );
}

#[test]
fn reads_every_row_only_when_no_overwrite_narrows_a_root_read() {
    let admin = || [(role("admin"), allow(&[read(PROJECT)]))];
    let compile = |overwrites: Vec<(ResourceRef, SubjectRef, Capability)>| {
        Access::compile(who(&["admin"]), admin(), overwrites)
    };
    assert!(compile(vec![]).reads_every_row(SCENE));
    assert!(
        compile(vec![(node("p"), role("admin"), allow(&[write(PROJECT)]))]).reads_every_row(SCENE)
    );
    assert!(!compile(vec![(node("p"), everyone(), deny(&[read(PROJECT)]))]).reads_every_row(SCENE));
    // A role deny lifted by the user's own allow at the same node still reads.
    assert!(
        compile(vec![
            (node("p"), role("admin"), deny(&[read(PROJECT)])),
            (node("p"), user("alice"), allow(&[read(PROJECT)])),
        ])
        .reads_every_row(SCENE)
    );
    assert!(!Access::compile(who(&["admin"]), [], []).reads_every_row(SCENE));
}
