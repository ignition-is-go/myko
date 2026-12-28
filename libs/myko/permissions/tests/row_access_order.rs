//! A step that takes a grant away and writes a row: an answer that was
//! opened under the grant is an answer of the policy before the step. It
//! tells its reader nothing of the row.
#![allow(clippy::panic_in_result_fn, clippy::too_many_lines)]

use std::{
    sync::{Arc, Condvar, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use myko::{
    command::{CommandContext, CommandHandler},
    hyphae::{MapDiff, scheduler::Domain},
    item::{AnyItem, Eventable},
    prelude::ToValue as _,
    query::{ReadAccess, readable_id},
    request::RequestContext,
    server::MykoServerContext,
    store::hooks::{self, Place},
    wire::{MEvent, MEventType},
};
use myko_auth::{
    AuthSession, AuthenticatedIdentity, EntityAction, EntityScope, PermissionCatalog, Principal,
    PrincipalKind, ScopedAuthorizer,
};
use myko_permissions::{
    AUTHORITY_ID, ApplyPermissionChanges, ApplyPermissionGrantChanges, CredentialScopeMode,
    MemoryPermissionStorage, OperatorPrincipal, PermissionChange, PermissionGrant,
    PermissionGrantChange, PermissionGrantSubject, PermissionPrincipal, PermissionPrincipalKind,
    PermissionResource, Permissions, bootstrap,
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

fn book(text: &str) -> OrderBook {
    OrderBook {
        id: "1".into(),
        shelf_id: "a".into(),
        text: text.into(),
    }
}

/// alice may read the books of shelf `a` by one grant. The book there reads
/// `open`. `step` takes the grant away and writes `SECRET` into the book.
struct World {
    _server: MykoServer,
    ctx: Arc<MykoServerContext>,
    authorizer: Arc<ScopedAuthorizer>,
    step: [MEvent; 2],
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
        changes: vec![PermissionChange::UpsertPrincipal(PermissionPrincipal {
            email: None,
            id: "alice".into(),
            authority_id: AUTHORITY_ID.into(),
            issuer: "fixture".into(),
            subject: "alice".into(),
            kind: PermissionPrincipalKind::User,
            enabled: true,
            name: "alice".into(),
        })],
        reason: "fixture".into(),
    }
    .execute(admin("ApplyPermissionChanges")?)
    .map_err(|error| error.message)?;
    let subject = PermissionGrantSubject::Principal("alice".into());
    let shelf = PermissionResource {
        entity_type: OrderShelf::ENTITY_NAME_STATIC.into(),
        id: "a".into(),
    };
    let read = EntityScope {
        entity_type: OrderBook::ENTITY_NAME_STATIC,
        action: EntityAction::Read,
    };
    let id = PermissionGrant::id_for(&shelf, &subject);
    ApplyPermissionGrantChanges {
        expected_revision: revision()?,
        changes: vec![PermissionGrantChange::Upsert(PermissionGrant {
            id: id.clone(),
            authority_id: AUTHORITY_ID.into(),
            resource: shelf,
            subject,
            allow: vec![read.to_string()],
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
    let step = [
        event(grant.as_ref(), MEventType::DEL),
        event(&book("SECRET"), MEventType::SET),
    ];
    Ok(World {
        _server: server,
        ctx,
        authorizer,
        step,
    })
}

#[test]
fn a_row_is_not_told_under_the_grants_that_its_step_takes_away() -> TestResult {
    let World {
        _server,
        ctx,
        authorizer,
        step,
    } = world()?;
    let alice = session("alice", &authorizer)?;
    let books = ctx.query_map_untyped(GetAllOrderBooks {}, request(&ctx, alice.clone()));
    assert_eq!(books.snapshot().len(), 1);
    let bound = ReadAccess::of(Some(&alice)).partition();
    let told = Arc::new(Mutex::new(Vec::new()));
    let to = told.clone();
    let _guard = books.subscribe_diffs(move |diff| {
        if !matches!(diff, MapDiff::Initial { .. })
            && let Ok(mut told) = to.lock()
        {
            told.push(ReadAccess::of(Some(&alice)).partition() == bound);
        }
    });
    assert_eq!(ctx.peer_rows().show(&step, |_, _| false)?.shown, 2);
    Domain::root().flush();
    let told = told.lock().map_err(|_| "poisoned")?.clone();
    assert_eq!(
        told,
        Vec::<bool>::new(),
        "an answer of the policy before the step tells nothing after it"
    );
    assert_eq!(books.snapshot().len(), 1, "and it takes nothing back");
    // The caller binds again and gets the answer of the policy in force.
    let alice = session("alice", &authorizer)?;
    let again = ctx.query_map_untyped(GetAllOrderBooks {}, request(&ctx, alice));
    assert!(again.snapshot().is_empty());
    Ok(())
}

/// A read resolved its caller's access. Then a step takes the grant away and
/// writes the row. What the read judges after that, it judges by the policy
/// that the step left.
#[test]
fn a_read_begun_before_the_step_is_judged_by_the_policy_after_it() -> TestResult {
    let World {
        _server,
        ctx,
        authorizer,
        step,
    } = world()?;
    let alice = session("alice", &authorizer)?;
    let mut read = ReadAccess::of(Some(&alice));
    let name = OrderBook::ENTITY_NAME_STATIC;
    assert!(readable_id(name, "1", &mut read, &ctx.registry).is_some());
    assert_eq!(ctx.peer_rows().show(&step, |_, _| false)?.shown, 2);
    assert!(readable_id(name, "1", &mut read, &ctx.registry).is_none());
    Ok(())
}

/// The step is stored and nothing of it is delivered yet. A read that begins
/// now has the policy of the stored step, so it has no right to the row.
#[test]
fn a_read_before_the_delivery_of_a_step_has_the_policy_of_that_step() -> TestResult {
    let World {
        _server,
        ctx,
        authorizer,
        step,
    } = world()?;
    let alice = request(&ctx, session("alice", &authorizer)?);
    assert_eq!(
        ctx.query_snapshot(GetAllOrderBooks {}, alice.clone()).len(),
        1
    );
    // Whether the writer is at the place, and whether it may go on.
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let writer = Arc::new(Mutex::new(None));
    let (at, who) = (gate.clone(), writer.clone());
    let _hooked = hooks::set(move |place| {
        let here = Some(std::thread::current().id());
        if place != Place::Stored || *who.lock().unwrap_or_else(PoisonError::into_inner) != here {
            return;
        }
        let mut state = at.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.0 = true;
        at.1.notify_all();
        drop(
            at.1.wait_timeout_while(state, Duration::from_secs(20), |state| !state.1)
                .unwrap_or_else(PoisonError::into_inner),
        );
    });
    let shown = std::thread::scope(|scope| -> TestResult<usize> {
        let step = scope.spawn(|| {
            *writer.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(std::thread::current().id());
            ctx.peer_rows()
                .show(&step, |_, _| false)
                .map(|rows| rows.shown)
        });
        let late = {
            let state = gate.0.lock().map_err(|_| "poisoned")?;
            gate.1
                .wait_timeout_while(state, Duration::from_secs(20), |state| !state.0)
                .map_err(|_| "poisoned")?
                .1
        };
        let read = ctx.query_snapshot(GetAllOrderBooks {}, alice.clone());
        gate.0.lock().map_err(|_| "poisoned")?.1 = true;
        gate.1.notify_all();
        assert!(!late.timed_out(), "the step was not stored");
        assert!(read.is_empty(), "{:?}", read.first().map(|row| &row.text));
        Ok(step.join().map_err(|_| "the writer panicked")??)
    })?;
    assert_eq!(shown, 2);
    Ok(())
}

/// The access of a caller is being resolved, and its revision is read. Then
/// a step takes the grant away and writes the row. The access does not pass
/// for one of the policy after the step with the rights from before it.
#[test]
fn an_access_resolved_across_a_step_is_not_one_of_the_policy_after_it() -> TestResult {
    let World {
        _server,
        ctx,
        authorizer,
        step,
    } = world()?;
    let alice = session("alice", &authorizer)?;
    // Whether the reader is at the place, and whether it may go on.
    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let reader = Arc::new(Mutex::new(None));
    let (at, who) = (gate.clone(), reader.clone());
    let _hooked = hooks::set(move |place| {
        let here = Some(std::thread::current().id());
        if place != Place::RevisionRead
            || *who.lock().unwrap_or_else(PoisonError::into_inner) != here
        {
            return;
        }
        let mut state = at.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.0 = true;
        at.1.notify_all();
        drop(
            at.1.wait_timeout_while(state, Duration::from_secs(20), |state| !state.1)
                .unwrap_or_else(PoisonError::into_inner),
        );
    });
    let told = std::thread::scope(|scope| -> TestResult<bool> {
        let read = scope.spawn(|| {
            *reader.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(std::thread::current().id());
            let mut read = ReadAccess::of(Some(&alice));
            readable_id(OrderBook::ENTITY_NAME_STATIC, "1", &mut read, &ctx.registry).is_some()
        });
        let late = {
            let state = gate.0.lock().map_err(|_| "poisoned")?;
            gate.1
                .wait_timeout_while(state, Duration::from_secs(20), |state| !state.0)
                .map_err(|_| "poisoned")?
                .1
        };
        let shown = ctx
            .peer_rows()
            .show(&step, |_, _| false)
            .map(|rows| rows.shown);
        gate.0.lock().map_err(|_| "poisoned")?.1 = true;
        gate.1.notify_all();
        assert!(!late.timed_out(), "the revision was not read");
        assert_eq!(shown?, 2);
        Ok(read.join().map_err(|_| "the reader panicked")?)
    })?;
    assert!(
        !told,
        "the row was told under the rights from before the step"
    );
    Ok(())
}
