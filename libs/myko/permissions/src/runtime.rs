use crate::{
    commands::PermissionAdminOperation,
    engine,
    error::{PermissionError, PermissionResult},
    model::{
        AUTHORITY_ID, PermissionAuditActor, PermissionAuthority, PermissionAuthorityId,
        PermissionChangeMode, PermissionChangeResult, PermissionGrant, PermissionGroup,
        PermissionMembership, PermissionOverride, PermissionPrincipal, PermissionRole,
        PermissionRoleBinding, PermissionRoleRule, PermissionSnapshot,
    },
    storage::PermissionStorage,
};
use hyphae::{MapExt, Materialize};
use myko::{
    common::with_id::WithId,
    item::{AnyItem, Eventable},
    query::{EntityHistory, QueryIdStatic as _},
    report::{ExportEntityTree, ReportIdStatic as _},
    request::RequestContext,
    search::EntitySearch,
    server::{MykoServerContext, history_storage_types},
    store::{
        StoreRegistry,
        order::{Kept, Ordered, Place},
    },
};
use myko_auth::{
    Access, AccessPolicy, AuthError, AuthenticatedIdentity, AuthorizationRequest, Authorizer,
    EntityAction, EntityScope, OperationKind, PermissionCatalog, Principal, PrincipalKind,
    ScopeDecision, ScopePolicy, ScopedAuthorizer, is_protected,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

mod host_grants;
pub use host_grants::{HostGrantSubject, HostGrantUser};
#[cfg(test)]
mod tests;

/// Select explicitly whether OAuth scopes constrain the local role grants.
#[derive(Clone, Copy, Debug)]
pub enum CredentialScopeMode {
    LocalGrants,
    TokenScopes,
}

/// Someone who signed in and is not recorded, and who waits for that.
struct Discovery {
    identity: AuthenticatedIdentity,
    told: flume::Sender<PermissionResult<()>>,
}

/// Whether an identity is recorded when it signs in. Services and those who
/// act for another are not.
fn is_discovered(identity: &AuthenticatedIdentity) -> bool {
    identity.principal.kind == PrincipalKind::User && identity.delegation.is_empty()
}

#[derive(Clone)]
pub struct Permissions(Arc<Inner>);
struct Inner {
    storage: Arc<dyn PermissionStorage>,
    mode: CredentialScopeMode,
    gate: Ordered<Mutex<()>>,
    state: RwLock<PolicyState>,
    context: Mutex<Option<Arc<MykoServerContext>>>,
    watcher_started: AtomicBool,
    access: Mutex<AccessMemo>,
    superadmin_email: RwLock<Option<crate::AdminEmail>>,
    discoveries: OnceLock<flume::Sender<Discovery>>,
}
/// Compiled access per caller, valid for one accepted policy. Under
/// `TokenScopes` two sessions of one principal can hold different tokens,
/// so the token's scopes are part of the key. Email rules read the verified
/// email, which can differ between two tokens of one principal too.
#[derive(Default)]
struct AccessMemo {
    /// The policy every entry was compiled from. Entries follow the policy
    /// itself rather than the revision: observers of the policy cell are told
    /// in no fixed order, so one of them can read access before the revision
    /// moves, and an entry kept under the old revision would then answer with
    /// the old grants.
    policy: Option<Arc<engine::IndexedPolicy>>,
    anonymous: Option<Arc<Access>>,
    by_principal: HashMap<(Principal, Vec<String>, Option<String>), Arc<Access>>,
}
impl AccessMemo {
    /// Follow `policy`, and return it with its records located. The index is
    /// built here once per accepted policy, not once per caller.
    fn refresh(&mut self, policy: Option<&Arc<PermissionSnapshot>>) -> Arc<engine::IndexedPolicy> {
        // The memo holds its policy, so that address is not reused while it is compared.
        let held = self
            .policy
            .as_ref()
            .map(|held| Arc::as_ptr(held.snapshot()));
        if held != policy.map(Arc::as_ptr) {
            self.policy = policy.map(|policy| Arc::new(engine::IndexedPolicy::new(policy.clone())));
            self.by_principal.clear();
            self.anonymous = None;
        }
        self.policy.clone().unwrap_or_else(no_policy)
    }
}
#[derive(Default)]
struct PolicyState {
    snapshot: Option<Arc<PermissionSnapshot>>,
    error: Option<PermissionError>,
    epoch: u64,
}
/// An empty policy at revision 0, read where none is stored yet so a configured
/// superadmin can act on an empty store.
fn no_policy() -> Arc<engine::IndexedPolicy> {
    Arc::new(engine::IndexedPolicy::new(Arc::new(PermissionSnapshot {
        authority: PermissionAuthority {
            id: PermissionAuthorityId::from(AUTHORITY_ID),
            revision: 0,
            change_id: String::new(),
            actor: PermissionAuditActor::Operator {
                identity: String::new(),
            },
            reason: String::new(),
            mode: PermissionChangeMode::Bootstrap,
        },
        document: crate::PermissionDocument::default(),
    })))
}
type AttachedRuntime = (Weak<StoreRegistry>, Weak<Inner>);
fn runtimes() -> &'static Mutex<Vec<AttachedRuntime>> {
    static RUNTIMES: OnceLock<Mutex<Vec<AttachedRuntime>>> = OnceLock::new();
    RUNTIMES.get_or_init(|| Mutex::new(Vec::new()))
}

pub struct PermissionEdit {
    pub expected_revision: u64,
    pub changes: Vec<engine::Change>,
    pub reason: String,
}

/// Runs `edit`, and lets go of `gate` before what it wrote is delivered. What
/// is delivered can edit the policy too, here or on a thread that this one
/// waits for.
#[track_caller]
pub fn exclusively<T>(gate: Kept<MutexGuard<'_, ()>>, edit: impl FnOnce() -> T) -> T {
    myko::store::order::batch(move || {
        let edited = edit();
        drop(gate);
        edited
    })
}

impl Permissions {
    /// Use normal Myko entity persistence and reactive query reads.
    /// Attach after replay and before accepting authenticated requests.
    #[must_use]
    pub fn from_entities(mode: CredentialScopeMode) -> Self {
        Self::new(
            Arc::new(crate::storage::entities::EntityPermissionStorage::default()),
            mode,
        )
    }

    /// Import an existing policy only while this authority is empty. The source
    /// remains untouched and is never consulted again once entity state exists.
    /// Returns `false` when the authority already holds a policy, including one
    /// another host sharing the log wrote first.
    /// # Errors
    /// Rejects invalid source grants, a missing administrator, or persistence failures.
    pub fn import_from(&self, source: &dyn PermissionStorage) -> PermissionResult<bool> {
        crate::storage::once_stored(self.context().as_deref(), || self.import(source))
    }

    fn import(&self, source: &dyn PermissionStorage) -> PermissionResult<bool> {
        let gate = self
            .0
            .gate
            .take_or(0, Mutex::lock)
            .map_err(|_| PermissionError::Detached)?;
        exclusively(gate, || self.import_gated(source))
    }

    fn import_gated(&self, source: &dyn PermissionStorage) -> PermissionResult<bool> {
        if self.0.storage.load_shared()?.is_some() {
            return Ok(false);
        }
        let Some(mut snapshot) = source.load()? else {
            return Ok(false);
        };
        engine::validate(&snapshot.document, true)?;
        if engine::locks_out(None, &snapshot.document, self.superadmin_email().is_some()) {
            return Err(PermissionError::LockedOut);
        }
        let authority = &mut snapshot.authority;
        let source_revision = authority.revision;
        authority.revision = 1;
        authority.change_id = uuid::Uuid::new_v4().to_string();
        authority.actor = PermissionAuditActor::Operator {
            identity: "permission storage migration".into(),
        };
        authority.reason =
            format!("Import existing grants from permission revision {source_revision}");
        authority.mode = PermissionChangeMode::Bootstrap;
        // On a shared log another host can import between the emptiness check
        // above and this write. Its policy then reaches this host through the
        // log, as if it had been there before the call.
        match self.0.storage.compare_and_swap(None, &snapshot) {
            Err(PermissionError::Conflict { expected: None, .. }) => return Ok(false),
            result => result?,
        }
        self.publish(Some(snapshot))?;
        Ok(true)
    }

    pub fn new(storage: Arc<dyn PermissionStorage>, mode: CredentialScopeMode) -> Self {
        Self(Arc::new(Inner {
            storage,
            mode,
            gate: Ordered::new(Place::Policy, Mutex::new(())),
            state: RwLock::new(PolicyState::default()),
            context: Mutex::new(None),
            watcher_started: AtomicBool::new(false),
            access: Mutex::new(AccessMemo::default()),
            superadmin_email: RwLock::new(None),
            discoveries: OnceLock::new(),
        }))
    }

    /// Make the verified holder of `email` superadmin, as a built-in email
    /// rule that is never stored. `None` removes it.
    pub fn set_superadmin_email(&self, email: Option<crate::AdminEmail>) {
        if let Ok(mut configured) = self.0.superadmin_email.write() {
            *configured = email;
        }
        if let Ok(mut memo) = self.0.access.lock() {
            memo.by_principal.clear();
        }
    }

    pub(crate) fn superadmin_email(&self) -> Option<crate::AdminEmail> {
        self.0
            .superadmin_email
            .read()
            .map_or(None, |configured| configured.clone())
    }

    /// The accepted policy with its records located, or an empty one at
    /// revision 0 before any exists.
    fn effective(&self) -> PermissionResult<Arc<engine::IndexedPolicy>> {
        let snapshot = self.snapshot()?;
        let mut memo = self
            .0
            .access
            .lock()
            .map_err(|_| PermissionError::Detached)?;
        Ok(memo.refresh(snapshot.as_ref()))
    }

    fn policy(&self, policy: Arc<engine::IndexedPolicy>) -> SnapshotPolicy {
        SnapshotPolicy {
            policy,
            mode: self.0.mode,
            superadmin: self.superadmin_email(),
        }
    }

    /// Apply persisted grants to permission administration while delegating all
    /// application operations and anonymous access to the host's policy.
    #[must_use]
    pub fn administration_authorizer(
        &self,
        application: Arc<dyn Authorizer>,
    ) -> Arc<dyn Authorizer> {
        Arc::new(AdministrationAuthorizer {
            permissions: self.clone(),
            application,
        })
    }

    /// The server this policy is attached to.
    fn context(&self) -> Option<Arc<MykoServerContext>> {
        self.0
            .context
            .lock()
            .map_or(None, |context| context.clone())
    }

    /// Records who signed in, and returns once that is on the disk. The caller
    /// runs on a thread that others need, so nothing here blocks it: whoever
    /// is recorded already is found in memory, and a record is made on a
    /// thread of its own, one after the other.
    pub(crate) async fn discover(&self, identity: AuthenticatedIdentity) -> PermissionResult<()> {
        let (told, stored) = flume::bounded(1);
        if self.is_recorded(&identity) {
            // Their record can still be on its way to the disk.
            if let Some(server) = self.context() {
                let ((), unstored) = server.operate(|| ());
                unstored.when_stored(move |stored| {
                    drop(told.send(stored.map_err(crate::storage::storage_error)));
                });
            } else {
                drop(told.send(Ok(())));
            }
        } else {
            self.discoveries()?
                .send(Discovery { identity, told })
                .map_err(|_| PermissionError::Detached)?;
        }
        stored
            .recv_async()
            .await
            .unwrap_or(Err(PermissionError::Detached))
    }

    /// Whether signing in would record nothing new.
    fn is_recorded(&self, identity: &AuthenticatedIdentity) -> bool {
        if !is_discovered(identity) {
            return true;
        }
        let Ok(Some(snapshot)) = self.snapshot() else {
            return false;
        };
        let email = crate::engine::verified_email(&identity.claims);
        snapshot.document.principals.iter().any(|principal| {
            principal.issuer == identity.principal.issuer
                && principal.subject == identity.principal.subject
                && (email.is_none() || principal.email == email)
        })
    }

    /// Where the thread that records identities takes them from. It is started
    /// by the first one, and ends with this policy.
    fn discoveries(&self) -> PermissionResult<&flume::Sender<Discovery>> {
        if let Some(discoveries) = self.0.discoveries.get() {
            return Ok(discoveries);
        }
        let (discoveries, waiting) = flume::unbounded::<Discovery>();
        let policy = Arc::downgrade(&self.0);
        std::thread::Builder::new()
            .name("myko-discovery".into())
            .spawn(move || {
                while let Ok(Discovery { identity, told }) = waiting.recv() {
                    let Some(policy) = policy.upgrade().map(Self) else {
                        break;
                    };
                    // One that panics must not leave the others without an answer.
                    let record = || {
                        let record =
                            std::panic::AssertUnwindSafe(|| policy.register_identity(&identity));
                        std::panic::catch_unwind(record).unwrap_or(Err(PermissionError::Detached))
                    };
                    let (recorded, unstored) = policy.context().map_or_else(
                        || myko::server::Operation::run(record),
                        |server| server.operate(record),
                    );
                    unstored.when_stored(move |stored| {
                        let stored = stored.map_err(crate::storage::storage_error);
                        drop(told.send(recorded.and(stored)));
                    });
                }
            })
            .map_err(|error| PermissionError::Storage(error.to_string()))?;
        // The thread of one that came second ends at once.
        Ok(self.0.discoveries.get_or_init(|| discoveries))
    }

    fn register_identity(&self, identity: &AuthenticatedIdentity) -> PermissionResult<()> {
        if !is_discovered(identity) {
            return Ok(());
        }
        let gate = self
            .0
            .gate
            .take_or(0, Mutex::lock)
            .map_err(|_| PermissionError::Detached)?;
        exclusively(gate, || self.record_identity(identity))
    }

    fn record_identity(&self, identity: &AuthenticatedIdentity) -> PermissionResult<()> {
        // Each conflict means another writer committed, so retrying always makes progress.
        loop {
            let Some(snapshot) = self.0.storage.load_shared()? else {
                return Ok(());
            };
            let email = crate::engine::verified_email(&identity.claims);
            let recorded = snapshot.document.principals.iter().position(|principal| {
                principal.issuer == identity.principal.issuer
                    && principal.subject == identity.principal.subject
            });
            // A sign-in that records nothing new, which is most of them, copies nothing.
            if let Some(existing) = recorded.and_then(|at| snapshot.document.principals.get(at))
                && (email.is_none() || existing.email == email)
            {
                return Ok(());
            }
            let mut document = snapshot.document.clone();
            if let Some(existing) = recorded.and_then(|at| document.principals.get_mut(at)) {
                existing.email = email;
            } else {
                document.principals.push(PermissionPrincipal {
                    id: crate::model::derived_principal_id(
                        &identity.principal.issuer,
                        &identity.principal.subject,
                    ),
                    authority_id: PermissionAuthorityId::from(AUTHORITY_ID),
                    issuer: identity.principal.issuer.clone(),
                    subject: identity.principal.subject.clone(),
                    kind: crate::PermissionPrincipalKind::User,
                    enabled: true,
                    name: email
                        .clone()
                        .unwrap_or_else(|| identity.principal.subject.clone()),
                    email,
                });
            }
            match crate::replace_as_operator(
                self.0.storage.as_ref(),
                snapshot.authority.revision,
                document,
                "authenticated identity discovery",
                "Record signed-in user without granting permissions",
                false,
            ) {
                Ok(_) => return self.refresh_locked(),
                Err(PermissionError::Conflict { .. }) => std::thread::yield_now(),
                Err(error) => return Err(error),
            }
        }
    }

    /// Attach after server initialization and before accepting connections.
    /// # Errors
    /// Returns an error for invalid storage or a different policy already attached to this registry.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "one attaches at a time, until the policy is read"
    )]
    pub fn attach(&self, context: Arc<MykoServerContext>) -> PermissionResult<()> {
        let gate = self
            .0
            .gate
            .try_hold(|gate| gate.try_lock().ok())
            .ok_or(PermissionError::Busy)?;
        let mut attached = self
            .0
            .context
            .lock()
            .map_err(|_| PermissionError::Detached)?;
        if let Some(existing) = &*attached {
            if !Arc::ptr_eq(&existing.registry, &context.registry) {
                return Err(PermissionError::Invalid(
                    "a permission runtime cannot serve two registries".into(),
                ));
            }
        } else {
            let mut entries = runtimes().lock().map_err(|_| PermissionError::Detached)?;
            entries.retain(|(registry, runtime)| {
                registry.strong_count() != 0 && runtime.strong_count() != 0
            });
            if entries.iter().any(|(registry, _)| {
                registry
                    .upgrade()
                    .is_some_and(|registry| Arc::ptr_eq(&registry, &context.registry))
            }) {
                return Err(PermissionError::Invalid(
                    "a permission runtime is already attached".into(),
                ));
            }
            entries.push((Arc::downgrade(&context.registry), Arc::downgrade(&self.0)));
            drop(entries);
            *attached = Some(context);
        }
        drop(attached);
        self.0.storage.attach(
            self.0
                .context
                .lock()
                .map_err(|_| PermissionError::Detached)?
                .clone()
                .ok_or(PermissionError::Detached)?,
        )?;
        let initial = exclusively(gate, || self.refresh_locked());
        if self.0.storage.reactive_revision().is_some() {
            return initial;
        }
        if self.0.watcher_started.swap(true, Ordering::AcqRel) {
            return initial;
        }
        let weak = Arc::downgrade(&self.0);
        let spawn = std::thread::Builder::new()
            .name("myko-permissions".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(100));
                    let Some(inner) = weak.upgrade() else {
                        break;
                    };
                    let _ = Self(inner).refresh();
                }
            });
        if let Err(error) = spawn {
            self.0.watcher_started.store(false, Ordering::Release);
            let error = PermissionError::Storage(error.to_string());
            self.fail(error.clone());
            return Err(error);
        }
        initial
    }

    /// Refresh local grants after a commit made by another process or operator.
    /// # Errors
    /// Returns an error when storage or the persisted document is invalid. Authorization then denies access.
    pub fn refresh(&self) -> PermissionResult<()> {
        let Some(gate) = self.0.gate.try_hold(|gate| gate.try_lock().ok()) else {
            return Ok(());
        };
        exclusively(gate, || self.refresh_locked())
    }
    fn refresh_locked(&self) -> PermissionResult<()> {
        if self.0.storage.reactive_revision().is_some() {
            self.0.storage.load_shared()?;
            return Ok(());
        }
        let result = self.0.storage.load().and_then(|snapshot| {
            if let Some(snapshot) = &snapshot {
                engine::validate(&snapshot.document, false)?;
            }
            Ok(snapshot)
        });
        match result {
            Ok(snapshot) => {
                let changed = {
                    let state = self.0.state.read().map_err(|_| PermissionError::Detached)?;
                    if let (Some(old), Some(new)) = (&state.snapshot, &snapshot) {
                        if new.authority.revision < old.authority.revision
                            || (new.authority.revision == old.authority.revision
                                && old.as_ref() != new)
                        {
                            drop(state);
                            let error = PermissionError::Invalid("permission history moved backwards or changed an accepted revision".into());
                            self.fail(error.clone());
                            return Err(error);
                        }
                    } else if state.snapshot.is_some() && snapshot.is_none() {
                        drop(state);
                        let error = PermissionError::Invalid(
                            "initialized permission history disappeared".into(),
                        );
                        self.fail(error.clone());
                        return Err(error);
                    }
                    state.error.is_some() || state.snapshot.as_deref() != snapshot.as_ref()
                };
                if changed {
                    self.publish(snapshot)?;
                }
                Ok(())
            }
            Err(error) => {
                self.fail(error.clone());
                Err(error)
            }
        }
    }
    fn fail(&self, error: PermissionError) {
        let mut state = self
            .0
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.error.as_ref() != Some(&error) {
            tracing::error!(%error, "Permission authority unavailable; authorization denied");
            state.error = Some(error);
            state.epoch = state.epoch.wrapping_add(1);
        }
    }
    fn publish(&self, snapshot: Option<PermissionSnapshot>) -> PermissionResult<()> {
        if self.0.storage.reactive_revision().is_some() {
            return Ok(());
        }
        let context = self
            .0
            .context
            .lock()
            .map_err(|_| PermissionError::Detached)?
            .clone()
            .ok_or(PermissionError::Detached)?;
        let snapshot = snapshot.map(Arc::new);
        {
            let mut state = self
                .0
                .state
                .write()
                .map_err(|_| PermissionError::Detached)?;
            state.snapshot.clone_from(&snapshot);
            state.error = None;
            state.epoch = state.epoch.wrapping_add(1);
        }
        myko::store::order::batch(|| {
            let document = snapshot.as_ref().map(|snapshot| &snapshot.document);
            project::<PermissionPrincipal>(
                &context,
                document.map_or(&[], |document| &document.principals),
            );
            project::<PermissionGroup>(&context, document.map_or(&[], |document| &document.groups));
            project::<PermissionMembership>(
                &context,
                document.map_or(&[], |document| &document.memberships),
            );
            project::<PermissionRole>(&context, document.map_or(&[], |document| &document.roles));
            project::<PermissionRoleBinding>(
                &context,
                document.map_or(&[], |document| &document.bindings),
            );
            project::<PermissionOverride>(
                &context,
                document.map_or(&[], |document| &document.overrides),
            );
            project::<PermissionGrant>(&context, document.map_or(&[], |document| &document.grants));
            project::<PermissionRoleRule>(
                &context,
                document.map_or(&[], |document| &document.role_rules),
            );
            let authority = context
                .registry
                .get_or_create(PermissionAuthority::ENTITY_NAME_STATIC);
            authority.replace_all(
                snapshot
                    .iter()
                    .map(|snapshot| {
                        let erased: Arc<dyn AnyItem> = Arc::new(snapshot.authority.clone());
                        (snapshot.authority.id(), erased)
                    })
                    .collect(),
            );
        });
        Ok(())
    }
    pub(crate) fn permits_administration(&self, request: &RequestContext, operation: &str) -> bool {
        let Some(session) = &request.auth else {
            return false;
        };
        let Some(identity) = session.identity() else {
            return false;
        };
        let input = AuthorizationRequest::Discover {
            kind: OperationKind::Command,
            operation,
        };
        if session.authorize(input).is_err() {
            return false;
        }
        let Ok(snapshot) = self.effective() else {
            return false;
        };
        ScopedAuthorizer::new(Arc::new(self.policy(snapshot)))
            .authorize(identity, input)
            .is_ok()
    }

    pub(crate) fn authorize_inspection(
        &self,
        request: &RequestContext,
        operation: &str,
        arguments: &Value,
    ) -> PermissionResult<Arc<engine::IndexedPolicy>> {
        let session = request.auth.as_ref().ok_or(PermissionError::Unauthorized)?;
        let identity = session.identity().ok_or(PermissionError::Unauthorized)?;
        let input = AuthorizationRequest::Execute {
            kind: OperationKind::Report,
            operation,
            arguments,
        };
        session
            .authorize(input)
            .map_err(|_| PermissionError::Unauthorized)?;
        let policy = self.effective()?;
        ScopedAuthorizer::new(Arc::new(self.policy(policy.clone())))
            .authorize(identity, input)
            .map_err(|_| PermissionError::Unauthorized)?;
        Ok(policy)
    }

    /// The effective policy from live entity queries or the configured external storage.
    /// # Errors
    /// Returns an error while storage is unavailable or invalid.
    pub fn snapshot(&self) -> PermissionResult<Option<Arc<PermissionSnapshot>>> {
        if self.0.storage.reactive_revision().is_some() {
            return self.0.storage.load_shared();
        }
        let state = self.0.state.read().map_err(|_| PermissionError::Detached)?;
        if let Some(error) = &state.error {
            return Err(error.clone());
        }
        Ok(state.snapshot.clone())
    }
    /// A cell that changes once the accepted policy has changed. Reactive
    /// storage provides its own; otherwise `publish` writes the authority row
    /// after updating the snapshot, so that store is the signal.
    pub(crate) fn watch(context: &MykoServerContext) -> crate::storage::PolicyCell {
        let runtime = Self::for_context(context);
        if let Some(cell) = runtime
            .as_ref()
            .ok()
            .and_then(|runtime| runtime.0.storage.watch())
        {
            return cell;
        }
        context
            .registry
            .get_or_create(PermissionAuthority::ENTITY_NAME_STATIC)
            .entries()
            .map(move |_| runtime.as_ref().map_err(Clone::clone)?.snapshot())
            .materialize()
    }
    pub(crate) fn for_context(context: &MykoServerContext) -> PermissionResult<Self> {
        runtimes()
            .lock()
            .map_err(|_| PermissionError::Detached)?
            .iter()
            .find_map(|(registry, runtime)| {
                registry
                    .upgrade()
                    .filter(|registry| Arc::ptr_eq(registry, &context.registry))
                    .and_then(|_| runtime.upgrade())
                    .map(Self)
            })
            .ok_or(PermissionError::Detached)
    }
    pub(crate) fn apply(
        &self,
        request: &RequestContext,
        operation: &str,
        arguments: &Value,
        edit: PermissionEdit,
    ) -> PermissionResult<PermissionChangeResult> {
        let gate = self
            .0
            .gate
            .try_hold(|gate| gate.try_lock().ok())
            .ok_or(PermissionError::Busy)?;
        exclusively(gate, || {
            self.apply_gated(request, operation, arguments, edit)
        })
    }

    fn apply_gated(
        &self,
        request: &RequestContext,
        operation: &str,
        arguments: &Value,
        edit: PermissionEdit,
    ) -> PermissionResult<PermissionChangeResult> {
        self.refresh_locked()?;
        let current = self.effective()?;
        let revision = current.authority.revision;
        let stored = (revision != 0).then_some(revision);
        if revision != edit.expected_revision {
            return Err(PermissionError::Conflict {
                expected: Some(edit.expected_revision),
                actual: Some(revision),
            });
        }
        if edit.changes.is_empty() || edit.reason.trim().is_empty() {
            return Err(PermissionError::Invalid(
                "provide at least one change and a nonempty reason".into(),
            ));
        }
        let session = request.auth.as_ref().ok_or(PermissionError::Unauthorized)?;
        let identity = session.identity().ok_or(PermissionError::Unauthorized)?;
        session.check().map_err(|_| PermissionError::Unauthorized)?;
        let policy = self.policy(current.clone());
        let authorizer = ScopedAuthorizer::new(Arc::new(policy.clone()));
        let input = AuthorizationRequest::Execute {
            kind: OperationKind::Command,
            operation,
            arguments,
        };
        authorizer
            .authorize(identity, input)
            .map_err(|_| PermissionError::Unauthorized)?;
        for change in &edit.changes {
            myko_auth::PermissionCatalog::registered()
                .authorize_scope(engine::required_scope(change), |scope| {
                    policy.decision(identity, scope, input)
                })
                .map_err(|_| PermissionError::Unauthorized)?;
        }
        let mut document = current.document.clone();
        engine::apply_changes(&mut document, &edit.changes);
        engine::validate_edit(&current.document, &document)?;
        if !engine::superadmin_grants_unchanged(&current.document, &document)
            && !engine::is_superadmin(&current, identity, policy.superadmin.as_ref())
        {
            return Err(PermissionError::Unauthorized);
        }
        if engine::locks_out(
            stored.map(|_| &current.document),
            &document,
            policy.superadmin.is_some(),
        ) {
            return Err(PermissionError::LockedOut);
        }
        let next = PermissionSnapshot {
            authority: PermissionAuthority {
                id: PermissionAuthorityId::from(AUTHORITY_ID),
                revision: revision.checked_add(1).ok_or_else(|| {
                    PermissionError::Invalid("permission revision exhausted".into())
                })?,
                change_id: uuid::Uuid::new_v4().to_string(),
                actor: PermissionAuditActor::Principal {
                    issuer: identity.principal.issuer.clone(),
                    subject: identity.principal.subject.clone(),
                },
                reason: edit.reason,
                mode: PermissionChangeMode::Administration,
            },
            document,
        };
        if let Err(error) = self.0.storage.compare_and_swap(stored, &next) {
            // A lost race leaves the accepted policy untouched; failing the
            // runtime would deny everyone until restart.
            if !matches!(error, PermissionError::Conflict { .. }) {
                self.fail(error.clone());
            }
            return Err(error);
        }
        let result = PermissionChangeResult {
            revision: next.authority.revision,
            change_id: next.authority.change_id.clone(),
        };
        self.publish(Some(next))?;
        Ok(result)
    }
}

fn project<T: Eventable>(context: &MykoServerContext, items: &[T]) {
    context
        .registry
        .get_or_create(T::ENTITY_NAME_STATIC)
        .replace_all(
            items
                .iter()
                .map(|item| {
                    let erased: Arc<dyn AnyItem> = Arc::new(item.clone());
                    (item.id(), erased)
                })
                .collect(),
        );
}

#[derive(Clone)]
struct SnapshotPolicy {
    policy: Arc<engine::IndexedPolicy>,
    mode: CredentialScopeMode,
    superadmin: Option<crate::AdminEmail>,
}
impl ScopePolicy for SnapshotPolicy {
    fn decision(
        &self,
        identity: &AuthenticatedIdentity,
        scope: EntityScope,
        request: AuthorizationRequest<'_>,
    ) -> ScopeDecision {
        if !identity.delegation.is_empty() {
            return ScopeDecision::Deny;
        }
        let protected = engine::protected_entities();
        match request {
            AuthorizationRequest::ClientEvent { entity_type, .. }
                if protected.contains(&entity_type) =>
            {
                return ScopeDecision::Deny;
            }
            AuthorizationRequest::Execute {
                kind: OperationKind::Command,
                operation,
                ..
            }
            | AuthorizationRequest::Discover {
                kind: OperationKind::Command,
                operation,
            } if protected.contains(&scope.entity_type)
                && !inventory::iter::<PermissionAdminOperation>
                    .into_iter()
                    .any(|registration| registration.operation == operation) =>
            {
                return ScopeDecision::Deny;
            }
            _ => {}
        }
        // A superadmin is allowed everything its token names, so a down-scoped
        // token stays narrow.
        let decision =
            engine::explicit_decision(&self.policy, identity, scope, self.superadmin.as_ref());
        if decision == ScopeDecision::Allow
            && matches!(self.mode, CredentialScopeMode::TokenScopes)
            && !identity
                .scopes
                .iter()
                .any(|candidate| candidate == &scope.to_string())
        {
            ScopeDecision::Unset
        } else {
            decision
        }
    }
}
impl ScopePolicy for Permissions {
    fn decision(
        &self,
        identity: &AuthenticatedIdentity,
        scope: EntityScope,
        request: AuthorizationRequest<'_>,
    ) -> ScopeDecision {
        let decision = self.effective().map_or(ScopeDecision::Deny, |snapshot| {
            self.policy(snapshot).decision(identity, scope, request)
        });
        // Reads of a protected type are open to every signed-in caller: rows
        // are filtered, so a caller without grants reads an empty result and
        // losing the last grant reads as deletes, not a refusal. A write needs
        // a grant somewhere to be attempted, and is checked row by row at commit.
        // A token-scoped credential still needs the read scope on its token.
        let admitted = || match scope.action {
            EntityAction::Read => {
                is_protected(scope.entity_type)
                    && match self.0.mode {
                        CredentialScopeMode::LocalGrants => true,
                        CredentialScopeMode::TokenScopes => identity
                            .scopes
                            .iter()
                            .any(|candidate| candidate == &scope.to_string()),
                    }
            }
            EntityAction::Write | EntityAction::Delete => {
                AccessPolicy::access(self, identity).may_attempt(scope)
            }
        };
        if decision == ScopeDecision::Unset && identity.delegation.is_empty() && admitted() {
            ScopeDecision::Allow
        } else {
            decision
        }
    }
    fn inspects_proposed_events(&self) -> bool {
        false
    }
    fn row_access(&self, identity: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        if let Some(identity) = identity {
            return Some(AccessPolicy::access(self, identity));
        }
        // A missing credential cannot supply any required token scopes.
        if matches!(self.0.mode, CredentialScopeMode::TokenScopes) {
            return Some(engine::deny_all());
        }
        let Ok(Some(policy)) = self.snapshot() else {
            return Some(engine::deny_all());
        };
        let Ok(mut memo) = self.0.access.lock() else {
            return Some(engine::deny_all());
        };
        let policy = memo.refresh(Some(&policy));
        Some(
            memo.anonymous
                .get_or_insert_with(|| engine::anonymous_access(&policy))
                .clone(),
        )
    }
    fn revision(&self) -> u64 {
        self.0
            .storage
            .reactive_revision()
            .unwrap_or_else(|| self.0.state.read().map_or(u64::MAX, |state| state.epoch))
    }
}

impl AccessPolicy for Permissions {
    fn access(&self, identity: &AuthenticatedIdentity) -> Arc<Access> {
        // Delegated credentials get nothing, as in `SnapshotPolicy`.
        if !identity.delegation.is_empty() {
            return engine::deny_all();
        }
        let Ok(policy) = self.snapshot() else {
            return engine::deny_all();
        };
        let Ok(mut memo) = self.0.access.lock() else {
            return engine::deny_all();
        };
        // No policy yet compiles as an empty one, as `effective` reads it.
        let policy = memo.refresh(policy.as_ref());
        let mut scopes = match self.0.mode {
            CredentialScopeMode::LocalGrants => Vec::new(),
            CredentialScopeMode::TokenScopes => identity.scopes.clone(),
        };
        scopes.sort_unstable();
        scopes.dedup();
        let key = (
            identity.principal.clone(),
            scopes,
            engine::access_email(identity),
        );
        if let Some(access) = memo.by_principal.get(&key) {
            return access.clone();
        }
        let access = engine::compile_access(
            &policy,
            identity,
            self.0.mode,
            self.superadmin_email().as_ref(),
        );
        memo.by_principal.insert(key, access.clone());
        access
    }
    fn revision(&self) -> u64 {
        ScopePolicy::revision(self)
    }
}

struct AdministrationAuthorizer {
    permissions: Permissions,
    application: Arc<dyn Authorizer>,
}
impl Authorizer for AdministrationAuthorizer {
    fn authorize(
        &self,
        identity: &AuthenticatedIdentity,
        request: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        if is_administration(request) {
            ScopedAuthorizer::new(Arc::new(self.permissions.clone())).authorize(identity, request)
        } else {
            self.application.authorize(identity, request)
        }
    }
    fn authorize_anonymous(&self, request: AuthorizationRequest<'_>) -> Result<(), AuthError> {
        // A permissive application policy must not expose permission administration.
        if is_administration(request) {
            Err(AuthError::Unauthenticated)
        } else {
            self.application.authorize_anonymous(request)
        }
    }
    fn revision(&self) -> u64 {
        // Both policies can invalidate active subscriptions or admission snapshots.
        ScopePolicy::revision(&self.permissions).wrapping_add(self.application.revision())
    }
    fn inspects_proposed_events(&self) -> bool {
        // Permission administration decisions never read the proposed item.
        self.application.inspects_proposed_events()
    }
    fn row_access(&self, identity: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        // Application rows follow the application's policy.
        self.application.row_access(identity)
    }
}

fn is_administration(request: AuthorizationRequest<'_>) -> bool {
    let entities = engine::protected_entities();
    let needs_them = |kind, operation| {
        PermissionCatalog::registered()
            .requirements(kind, operation)
            .is_some_and(|scopes| {
                scopes
                    .iter()
                    .any(|scope| entities.contains(&scope.entity_type))
            })
    };
    match request {
        AuthorizationRequest::ClientEvent { entity_type, .. } => entities.contains(&entity_type),
        AuthorizationRequest::Execute {
            kind,
            operation,
            arguments,
        } => {
            needs_them(kind, operation)
                || type_read_by(kind, operation, arguments).is_some_and(|entity_type| {
                    history_storage_types(entity_type)
                        .iter()
                        .any(|name| entities.contains(&name.as_str()))
                })
        }
        AuthorizationRequest::Discover { kind, operation } => needs_them(kind, operation),
        AuthorizationRequest::CommandResult { .. } => false,
    }
}

/// The type that a built-in operation reads, when its arguments name it.
fn type_read_by<'a>(kind: OperationKind, operation: &str, arguments: &'a Value) -> Option<&'a str> {
    let argument = match kind {
        OperationKind::Query if operation == EntityHistory::query_id_static().as_ref() => {
            "itemType"
        }
        OperationKind::Report if operation == EntitySearch::report_id_static() => "entityType",
        OperationKind::Report if operation == ExportEntityTree::report_id_static() => "rootType",
        _ => return None,
    };
    arguments.get(argument)?.as_str()
}
