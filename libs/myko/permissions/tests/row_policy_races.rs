//! A policy kept as rows, changed by the step that writes a row, while
//! other threads read.
//! A step that takes a grant away and writes a row: by the time an open
//! answer is told of the row, the policy without the grant is in force, so
//! whoever sends the answer on finds that its reader has changed.
#![allow(
    dead_code,
    unused_imports,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    clippy::cmp_owned,
    clippy::missing_const_for_fn,
    clippy::derive_partial_eq_without_eq,
    clippy::needless_range_loop,
    clippy::needless_collect,
    clippy::redundant_clone,
    clippy::option_if_let_else,
    clippy::format_push_string,
    clippy::unnested_or_patterns,
    clippy::significant_drop_tightening,
    clippy::or_fun_call,
    clippy::collapsible_if,
    clippy::redundant_closure,
    clippy::type_complexity,
    clippy::similar_names,
    clippy::match_wildcard_for_single_variants,
    clippy::clone_on_copy,
    clippy::panic_in_result_fn,
    clippy::items_after_statements
)]

use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use myko::{
    command::{CommandContext, CommandHandler},
    hyphae::{Gettable as _, MapDiff, Materialize as _, scheduler::Domain},
    item::{AnyItem, Eventable},
    prelude::ToValue as _,
    query::ReadAccess,
    report::{ReportContext, ReportHandler as _},
    request::RequestContext,
    server::MykoServerContext,
    wire::{MEvent, MEventType},
};
use myko_auth::{
    AuthSession, AuthenticatedIdentity, EntityAction, EntityScope, PermissionCatalog, Principal,
    PrincipalKind, ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, ApplyPermissionGrantChanges, CredentialScopeMode,
    GetPermissionResources, MemoryPermissionStorage, OperatorPrincipal, PermissionChange,
    PermissionEffect, PermissionGrant, PermissionGrantChange, PermissionGrantSubject,
    PermissionGrantee, PermissionInspectionStatus, PermissionPrincipal, PermissionPrincipalKind,
    PermissionResource, PermissionRole, PermissionRoleBinding, PermissionRule, Permissions,
    bootstrap,
};
use myko_server::MykoServer;
use serde_json::Value;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub mod shelf {
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;
    #[myko::myko_item(securable)]
    pub struct OrderShelf {
        pub name: String,
    }
}
pub mod book {
    use super::shelf::{OrderShelf, OrderShelfId};
    #[allow(clippy::wildcard_imports)]
    use myko::prelude::*;
    #[myko::myko_item]
    pub struct OrderBook {
        #[belongs_to(OrderShelf)]
        pub shelf_id: OrderShelfId,
        pub text: String,
    }
}
use book::{GetAllOrderBooks, OrderBook};
use shelf::OrderShelf;

fn session(subject: &str, authorizer: &Arc<ScopedAuthorizer>) -> TestResult<AuthSession> {
    let identity = AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "fixture".into(),
            subject: subject.into(),
            kind: PrincipalKind::User,
        },
        client_id: None,
        scopes: PermissionCatalog::registered()
            .scopes()
            .map(|scope| scope.to_string())
            .collect(),
        delegation: vec![],
        claims: Value::Null,
        expires_at: SystemTime::now()
            .checked_add(Duration::from_mins(1))
            .ok_or("expiry")?,
    };
    Ok(AuthSession::new(identity, authorizer.clone()))
}

fn request(ctx: &MykoServerContext, auth: AuthSession) -> Arc<RequestContext> {
    let request = RequestContext::from_client("tx".into(), "client".into(), ctx.host_id);
    Arc::new(request.with_auth(Some(auth)))
}

fn event(item: &dyn AnyItem, change: MEventType) -> MEvent {
    let mut event = MEvent::set_from_value(item.entity_type(), item.to_value(), "another-node");
    event.change_type = change;
    event
}

/// A server whose policy is rows, and `grant`, which lets alice read the
/// shelf `a` and what is on it.
struct World {
    _server: MykoServer,
    ctx: Arc<MykoServerContext>,
    _permissions: Arc<Permissions>,
    authorizer: Arc<ScopedAuthorizer>,
    grant: Arc<dyn AnyItem>,
}

fn book(text: &str) -> OrderBook {
    OrderBook {
        id: "1".into(),
        shelf_id: "a".into(),
        text: text.into(),
    }
}

fn world() -> TestResult<World> {
    let seed = MemoryPermissionStorage::new();
    bootstrap(
        &seed,
        OperatorPrincipal {
            issuer: "fixture".into(),
            subject: "admin".into(),
            kind: PermissionPrincipalKind::User,
            name: "admin".into(),
        },
        "fixture-operator",
        "first administrator",
    )?;
    let server = MykoServer::builder().build();
    let ctx = Arc::new(server.ctx());
    let permissions = Arc::new(Permissions::from_entities(CredentialScopeMode::LocalGrants));
    permissions.attach(ctx.clone())?;
    assert!(permissions.import_from(&seed)?);
    let authorizer = Arc::new(ScopedAuthorizer::new(permissions.clone()));
    let admin = |name: &str| -> TestResult<CommandContext> {
        let request = request(&ctx, session("admin", &authorizer)?);
        Ok(CommandContext::new(name.into(), request, ctx.clone()))
    };
    let revision = || -> TestResult<u64> {
        Ok(permissions
            .snapshot()?
            .ok_or("no policy")?
            .authority
            .revision)
    };
    ApplyPermissionChanges {
        expected_revision: revision()?,
        changes: vec![
            PermissionChange::UpsertPrincipal(PermissionPrincipal {
                email: None,
                id: "alice".into(),
                authority_id: AUTHORITY_ID.into(),
                issuer: "fixture".into(),
                subject: "alice".into(),
                kind: PermissionPrincipalKind::User,
                enabled: true,
                name: "alice".into(),
            }),
            PermissionChange::UpsertRole(PermissionRole {
                id: "inspector".into(),
                authority_id: AUTHORITY_ID.into(),
                name: "inspector".into(),
                enabled: true,
                rules: PermissionCatalog::registered()
                    .scopes()
                    .map(|scope| scope.to_string())
                    .filter(|scope| !scope.contains("Order"))
                    .map(|scope| PermissionRule {
                        scope,
                        effect: PermissionEffect::Allow,
                    })
                    .collect(),
            }),
            PermissionChange::UpsertRoleBinding(PermissionRoleBinding {
                id: "alice-inspects".into(),
                authority_id: AUTHORITY_ID.into(),
                role_id: "inspector".into(),
                grantee: PermissionGrantee::Principal("alice".into()),
            }),
        ],
        reason: "fixture".into(),
    }
    .execute(admin("ApplyPermissionChanges")?)
    .map_err(|error| error.message)?;
    let subject = PermissionGrantSubject::Principal("alice".into());
    let shelf = PermissionResource {
        entity_type: OrderShelf::ENTITY_NAME_STATIC.into(),
        id: "a".into(),
    };
    let read = |entity_type| {
        EntityScope {
            entity_type,
            action: EntityAction::Read,
        }
        .to_string()
    };
    let id = PermissionGrant::id_for(&shelf, &subject);
    ApplyPermissionGrantChanges {
        expected_revision: revision()?,
        changes: vec![PermissionGrantChange::Upsert(PermissionGrant {
            id: id.clone(),
            authority_id: AUTHORITY_ID.into(),
            resource: shelf,
            subject,
            allow: vec![
                read(OrderBook::ENTITY_NAME_STATIC),
                read(OrderShelf::ENTITY_NAME_STATIC),
            ],
        })],
        reason: "fixture".into(),
    }
    .execute(admin("ApplyPermissionGrantChanges")?)
    .map_err(|error| error.message)?;

    ctx.set(&OrderShelf {
        id: "a".into(),
        name: "a".into(),
    })?;
    ctx.set(&book("open"))?;
    Domain::root().flush();

    let grant = ctx
        .registry
        .get(PermissionGrant::ENTITY_NAME_STATIC)
        .and_then(|grants| grants.get_value(&id.0))
        .ok_or("no grant")?;
    Ok(World {
        _server: server,
        ctx,
        _permissions: permissions,
        authorizer,
        grant,
    })
}

/// The list of rows that a grant can be given on has those that the caller
/// may read.
#[test]
fn the_list_of_grant_targets_has_what_the_caller_may_read() -> TestResult {
    let World {
        ctx,
        authorizer,
        grant,
        _server,
        _permissions,
    } = world()?;
    let labels = || -> TestResult<Vec<String>> {
        let request = request(&ctx, session("alice", &authorizer)?);
        let list = GetPermissionResources {
            entity_type: OrderShelf::ENTITY_NAME_STATIC.into(),
            search: String::new(),
        }
        .compute(ReportContext::new(request, ctx.clone()))
        .materialize()
        .get();
        assert_eq!(list.status, PermissionInspectionStatus::Ready, "{list:?}");
        Ok(list.rows.iter().map(|row| row.label.clone()).collect())
    };
    assert_eq!(labels()?, ["a"]);
    let step = [
        event(
            &OrderShelf {
                id: "a".into(),
                name: "SECRET".into(),
            },
            MEventType::SET,
        ),
        event(grant.as_ref(), MEventType::DEL),
    ];
    ctx.peer_rows().show(&step, |_, _| false)?;
    Domain::root().flush();
    assert_eq!(labels()?, Vec::<String>::new());
    Ok(())
}

#[test]
fn readers_on_other_threads_while_a_step_takes_a_grant_away() -> TestResult {
    let World {
        ctx,
        authorizer,
        grant,
        _server,
        _permissions,
    } = world()?;
    let rounds: u64 = std::env::var("ROW_POLICY_ROUNDS_P")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5000);
    let fill: usize = std::env::var("ROW_POLICY_FILL_P")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let one_shot_secret = std::sync::atomic::AtomicU64::new(0);
    let first_secret = std::sync::atomic::AtomicU64::new(0);
    let frame_secret_bound = std::sync::atomic::AtomicU64::new(0);
    let first_unchecked = std::sync::atomic::AtomicU64::new(0);
    let reads = std::sync::atomic::AtomicU64::new(0);
    let serial_secret = std::sync::atomic::AtomicU64::new(0);
    let readers_on: u64 = std::env::var("ROW_POLICY_READERS_P")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    use std::sync::atomic::Ordering::Relaxed;
    std::thread::scope(|scope| -> TestResult {
        let reader = |kind: u8| {
            let (ctx, authorizer, stop) = (ctx.clone(), authorizer.clone(), &stop);
            let (one_shot_secret, first_secret, frame_secret_bound, reads) =
                (&one_shot_secret, &first_secret, &frame_secret_bound, &reads);
            let first_unchecked = &first_unchecked;
            move || {
                while !stop.load(Relaxed) {
                    let alice = session("alice", &authorizer).expect("session");
                    reads.fetch_add(1, Relaxed);
                    if kind == 0 {
                        let rows = ctx.query_snapshot(GetAllOrderBooks {}, request(&ctx, alice));
                        if rows.iter().any(|row| row.text.starts_with("SECRET")) {
                            one_shot_secret.fetch_add(1, Relaxed);
                        }
                    } else {
                        // What a connection does: bind the access, open the
                        // answer, and drop each frame whose access moved.
                        let bound = ReadAccess::of(Some(&alice)).partition();
                        let books = ctx
                            .query_map_untyped(GetAllOrderBooks {}, request(&ctx, alice.clone()));
                        let seen = Arc::new(Mutex::new(Vec::new()));
                        let to = seen.clone();
                        let who = alice.clone();
                        let at = bound.clone();
                        let _guard = books.subscribe_diffs(move |diff| {
                            let same = ReadAccess::of(Some(&who)).partition() == at;
                            let texts: Vec<String> = match diff {
                                MapDiff::Initial { entries } => entries
                                    .iter()
                                    .map(|(_, row)| row.to_value().to_string())
                                    .collect(),
                                MapDiff::Insert { value, .. } => vec![value.to_value().to_string()],
                                MapDiff::Update { new_value, .. } => {
                                    vec![new_value.to_value().to_string()]
                                }
                                MapDiff::Batch { changes } => changes
                                    .iter()
                                    .filter_map(|change| match change {
                                        MapDiff::Insert { value, .. } => {
                                            Some(value.to_value().to_string())
                                        }
                                        MapDiff::Update { new_value, .. } => {
                                            Some(new_value.to_value().to_string())
                                        }
                                        _ => None,
                                    })
                                    .collect(),
                                _ => vec![],
                            };
                            if let Ok(mut seen) = to.lock() {
                                seen.push((matches!(diff, MapDiff::Initial { .. }), same, texts));
                            }
                        });
                        std::thread::yield_now();
                        for (initial, same, texts) in seen.lock().expect("seen").iter() {
                            if texts.iter().any(|text| text.contains("SECRET")) {
                                if *initial {
                                    first_unchecked.fetch_add(1, Relaxed);
                                }
                                if *initial && *same {
                                    first_secret.fetch_add(1, Relaxed);
                                } else if *same {
                                    frame_secret_bound.fetch_add(1, Relaxed);
                                }
                            }
                        }
                    }
                }
            }
        };
        if readers_on & 1 != 0 {
            scope.spawn(reader(0));
        }
        if readers_on & 2 != 0 {
            scope.spawn(reader(1));
        }
        for round in 0..rounds {
            // Fillers of a type that is stored between the book and the grant.
            let mut step = vec![event(&book(&format!("SECRET{round}")), MEventType::SET)];
            for n in 0..fill {
                step.push(event(
                    &OrderShelf {
                        id: format!("z{n}").into(),
                        name: format!("{round}"),
                    },
                    MEventType::SET,
                ));
            }
            step.push(event(grant.as_ref(), MEventType::DEL));
            ctx.peer_rows().show(&step, |_, _| false)?;
            Domain::root().flush();
            {
                let alice = session("alice", &authorizer)?;
                let rows = ctx.query_snapshot(GetAllOrderBooks {}, request(&ctx, alice));
                if rows.iter().any(|row| row.text.starts_with("SECRET")) {
                    serial_secret.fetch_add(1, Relaxed);
                }
            }
            let step = [
                event(&book(&format!("open{round}")), MEventType::SET),
                event(grant.as_ref(), MEventType::SET),
            ];
            ctx.peer_rows().show(&step, |_, _| false)?;
            Domain::root().flush();
        }
        stop.store(true, Relaxed);
        Ok(())
    })?;
    println!(
        "probe P: {rounds} rounds, serial one-shot after the step gave SECRET {}, {} reads, one-shot gave SECRET {}, first answer gave SECRET {} under unchanged access and {} before the reader checked its access, later frame with SECRET under unchanged access {}",
        serial_secret.load(Relaxed),
        reads.load(Relaxed),
        one_shot_secret.load(Relaxed),
        first_secret.load(Relaxed),
        first_unchecked.load(Relaxed),
        frame_secret_bound.load(Relaxed)
    );
    assert_eq!(
        one_shot_secret.load(Relaxed)
            + first_secret.load(Relaxed)
            + frame_secret_bound.load(Relaxed),
        0
    );
    Ok(())
}
