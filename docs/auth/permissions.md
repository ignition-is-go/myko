# Persisted permissions

`myko-permissions` supplies permission entities, protected administration commands,
and a local `ScopePolicy`. Apps can use it with any `Authenticator`, including
`JwtAuthenticator` from `myko-auth-jwt`, or keep their own policy implementation.

## Connect an app

Create the policy before the server, then attach it after server initialization.
The fallible hook attaches after normal event replay and aborts startup if the
permission entities are invalid. Configure the normal Myko persister (for example
Postgres) on the server; permissions require no separate database or journal.

```rust,ignore
use std::sync::Arc;
use myko_permissions::{CredentialScopeMode, Permissions};
use myko_server::MykoServer;

let permissions = Arc::new(Permissions::from_entities(CredentialScopeMode::LocalGrants));
let provider = Arc::new(permissions.auth_provider(authenticator)
    .with_user_discovery()
    .with_live_permissions()
    .build());
let initialize = permissions.clone();
let server = MykoServer::builder()
    .with_auth_provider(Some(provider))
    .try_after_init(move |server| {
        initialize.attach(Arc::new(server.ctx()))?;
        Ok(())
    })
    .build();
server.run().await?;
```

Entity-backed authorization reads a materialized reactive value built from normal
queries over permission principals, groups, memberships, roles, bindings, email rules and
overrides. Edits use the server's normal mixed mutation batch, so the same
persister, event log, replay and subscription machinery apply. There is no polling
thread or separately loaded policy snapshot on this path. Revision checks
serialize administration, across hosts too when they share a PostgreSQL log (see
[Commands](#commands)). Other writes between servers follow Myko's ordinary
semantics.

For an existing standalone policy, call `permissions.import_from(&legacy_storage)`
after attaching and before accepting connections. It imports grants only into an
empty authority, preserves entity IDs and assignments, and leaves the source
untouched. Of two hosts that import into one shared PostgreSQL log at once, one
writes its policy; the other's call returns `false` and it reads that policy from
the log. Once entity state exists, the old store is never consulted. File and
memory storage adapters remain available for standalone/operator workflows and
legacy consumers; they are not needed by an entity-backed application.

`authenticator` verifies credentials and supplies an issuer, subject, principal
kind, and expiry. Users, services, and agents share the permission model. The
standard policy rejects delegated identity chains; apps needing delegation must
supply a policy that interprets its verified constraints.

Choose the credential mode explicitly. `LocalGrants` uses the verified token for
identity and uses local permissions for grants. `TokenScopes` additionally requires
the verified token to contain each candidate scope used to grant access. A token
cannot supply a local grant by itself.

Authentication does not call Auth0 for every command. Authorization reads an
in-memory snapshot. A background observer refreshes storage every 100 milliseconds;
permission administration also loads the latest accepted revision before editing.
Structure and principal-inspection reports follow the authority projection and
update on each accepted policy revision without requiring a new subscription.
By default, a policy change invalidates existing sessions. Applications can opt
into `MykoAuthProvider::with_live_permissions()` to keep connections across role
and grant edits. The WebSocket transport rechecks subscriptions on policy changes
and before delivering queued query, view, or report data. Subscriptions that lose
access stop and receive a typed error; permitted subscriptions stay active.
A permitted subscription is judged again. Its client receives only what differs
from what it holds, which is nothing when its rights are as they were.
New operations immediately use the latest grants. A denied subscription can be
requested again with a fresh transaction after access is restored. Credential
expiry, logout, and explicit session revocation still close the connection.
MCP query, view, and report reads are reauthorized before returning results.
Custom transports enabling this option must enforce equivalent delivery checks.

## Bootstrap and recover

An empty store denies access. It never makes the first client an administrator.
A host names its first superadmin by email instead:

```rust,ignore
use myko_permissions::AdminEmail;

let provider = permissions.auth_provider(authenticator)
    .with_superadmin_email(AdminEmail::new("owner@example.com")?)
    .with_user_discovery()
    .with_live_permissions()
    .build();
```

Without `.with_superadmin_email`, `build()` reads `MYKO_SUPERADMIN_EMAIL`. An
invalid value is logged and ignored. `Permissions::set_superadmin_email` sets or
clears the email directly.

The configured email acts as a built-in email rule that grants the
[superadmin](#superadmin) role. It matches exactly, ignoring ASCII case, and only
a verified email (see [Email rules](#email-rules)) of a non-delegated user. It is
never stored, so no command can edit or remove it. To change it, change the
configuration. It works on an empty store: the configured superadmin signs in,
adds people, and binds them to `superadmin` through the normal commands. The
first such edit creates the stored policy.

`with_admin_email` on the builder and on `PermissionAuthenticator` sets the same
email. Earlier releases persisted an `Admin` role on each matching sign-in. That
no longer happens, and roles persisted that way stay as ordinary roles.

### Discover signed-in users

Add `.with_user_discovery()` to `PermissionAuthenticator` to record authenticated,
non-delegated users in an initialized authority. Discovery does not bootstrap an
empty authority, grant roles, or re-enable an existing principal. The trusted
`verified_email` claim supplies the display name when present; otherwise the
provider subject is used. The attached runtime publishes the committed principal
before authentication returns.

A new principal's ID is a UUID v5 of its issuer and subject
(`derived_principal_id`). Discovery, bootstrap and recovery all use it, so
servers that share one event log and record the same user at the same time
write one principal, not two. Principals recorded earlier keep their IDs.

A log can still hold two principals for one issuer and subject: servers recorded
them that way before IDs were derived, and an administrator can record one under
an ID of their choosing. Such a policy loads as one principal. The one with the
derived ID is kept, or else the one with the lowest ID, and it stays enabled
only if every copy was. Bindings, overrides and grants of the others move to it;
grants on the same row combine their scopes, so no access is lost. The next
accepted edit stores the combined policy.

### Enforce administration separately from application policy

Applications adopting permissions in stages can compose their existing policy:

```rust,ignore
let authorizer = permissions.administration_authorizer(application_authorizer);
```

The same selection is available on the provider builder through
`.with_application_policy(application_authorizer)`. Without that explicit
fallback, the builder uses `ScopedAuthorizer` for all registered entity scopes.
`myko_auth::AuthenticatedAccess` is an opt-in fallback allowing authenticated
application operations and explicitly public anonymous operations; it is not a
role-enforcing policy.

This enforces persisted grants on operations whose registered requirements touch
permission entities, and on raw events for those entities. It also does so for
`EntityHistory`, `EntitySearch` and `ExportEntityTree` when their arguments name
a permission entity. All other requests
are delegated to the supplied application authorizer, including anonymous public
operations and command results. Anonymous callers cannot access administration
even if the fallback is permissive. Changes to either policy's revision are
visible to transport authorization checks. Use `ScopedAuthorizer` directly when
persisted grants should govern all application entity operations.

For host-only initialization without a configured email, run the operator CLI
before first startup, using the exact verified issuer, subject, and principal
kind.

```sh
cargo run -p myko-permissions --bin myko-permissions -- bootstrap \
  --store /var/lib/app/permissions/policy.jsonl \
  --issuer https://tenant.auth0.com/ --subject 'auth0|operator-id' \
  --kind user --operator deployment-admin --reason 'Initial administrator'
```

Use `recover` with the same options to restore a selected administrator in an
initialized store. Recovery works without application credentials. It enables the
selected principal, removes its memberships, direct role bindings, and direct
overrides, then binds it to `superadmin`. Repeated recovery reuses that binding.

Host access to the private journal is the recovery authority. The operator label
is an audit label supplied by that operator, not a separately authenticated user.
Keep this path available outside the app's normal authorization configuration.

`show --store PATH` prints the accepted snapshot. `replace` accepts a
`PermissionDocument` JSON file with `--document PATH --expected-revision N`, plus
`--operator` and `--reason`. Replacement normally preserves a superadmin.
Only host-only replacement accepts `--allow-lockout` for deliberate lockout.
Bootstrap, recovery, and replacement are library functions too. They are never
registered as WebSocket or MCP commands.

## Administer permissions

The canonical model contains principals, roles, role bindings, overrides,
row-level grants, and email rules. Principals match verified issuer,
subject, and user/service/agent kind. Bind roles to a principal. Permission
records belong to their authority; role and grantee references do not introduce
ownership or permission inheritance. Rules hold a generated scope such as
`Project:write` and an `Allow` effect.

Access is allow-only. A caller may use a scope when `@everyone`, a role they
hold, or an override on their principal allows it. Normal entity relationship
inheritance applies, so `Project:write` also grants `Camera:write`. Nothing
denies: the `Deny` effect is deprecated, and stored `Deny` rules and overrides
have no effect. These are type-level permissions. They apply to every row of
the type. [Row access](#row-access) adds grants on single rows.

Groups and memberships are deprecated and do nothing. A role bound to a group,
and an override granted to a group, affect no operation and no row. The records
still validate and persist so that existing data loads.

### Who manages what

| Change | Who may make it |
| --- | --- |
| Principals, roles, ordinary bindings, overrides, grants, email rules | A caller holding that entity's write or delete grant, or a superadmin |
| Binding or unbinding `superadmin`, directly or through an email rule | A superadmin only |
| One subject's grant on one row, by the application | The host, through `set_grant_as_host` ([Grant rows from the host](#grant-rows-from-the-host)) |
| The configured superadmin email | The host, through configuration |
| Any change while no superadmin can sign in | The host, through `recover` |

The engine enforces the superadmin row by comparing every edit's result with
the policy before it, so a batch command cannot bypass it. Principal management
does not authorize role assignment.

### Superadmin

`superadmin` (`SUPERADMIN_ROLE_ID`) is a built-in role, like `@everyone`. It
exists implicitly. No role record may use its id, so it cannot be renamed,
disabled, deleted, or given rules. A caller holds it through a binding, an email
rule, or the configured superadmin email.

A superadmin passes every operation check and every row check. Overrides,
`@everyone`, grants, and `row_rule` do not apply to them. Their row access is
unrestricted, so all superadmins share the unfiltered query graphs.
Credential token scopes still apply: under `CredentialScopeMode::TokenScopes`,
a superadmin's down-scoped token gets only the scopes it names, and its rows
are then checked like anyone else's. Delegated identities get nothing, superadmin included. Direct
client events on permission entities stay refused for everyone.

Ordinary edits must leave at least one enabled principal bound to `superadmin`,
unless a superadmin email is configured. A policy written before the built-in
role existed, with no such binding, stays editable until one is bound; from then
on the guard holds. The guard cannot prove that the external account still exists
or can authenticate; host recovery handles that failure.

### Email rules

A `PermissionRoleRule` grants a role to every caller whose verified email it
matches:

| `email` | Matches |
| --- | --- |
| `Exact("ada@example.com")` | That address |
| `Domain("example.com")` | Every address at that domain, not its subdomains |
| `Pattern("*@*.vendor.com")` | A glob: `*` is any run of characters, `?` one |

Domains compare without regard to ASCII case; local parts compare exactly. An
email counts as verified when the token's claims carry `email` with
`email_verified: true`, or the host-trusted `verified_email` claim. Only user
principals match, and a caller needs no principal record to be matched. A
disabled principal matches nothing.

Set and remove rules with `SetPermissionRoleRule` and `RemovePermissionRoleRule`.
They are protected permission entities like the others. A rule change moves the
policy revision, so open sessions recompile their access. A rule that grants
`superadmin` needs a superadmin to set or remove it.

### Commands

Use `UpsertPermissionPrincipal`, `UpsertPermissionRole`,
`UpsertPermissionRoleBinding`, `UpsertPermissionOverride`,
`SetPermissionGrant`, and `SetPermissionRoleRule`. Each has a matching
`RemovePermission…` command. Every command takes `expected_revision` and `reason`,
plus its row or ID. The default Leptos editors supply an audit description
automatically without asking users to type one. `ApplyPermissionChanges` accepts a
`changes` vector for an atomic edit involving several rows. Deletes do not cascade; remove references
in the same batch.

Each command requires its generated entity write or delete grant. Batch edits
require authority write and delete, plus every affected entity grant. All edits
are checked again against the latest policy, even for in-process command calls.
The app does not maintain a second command-to-scope list.

When hosts share a Postgres log, an edit is inserted there only if the log's
newest authority row still has `expected_revision`, and the command answers
after the insert commits. Of two hosts editing at one revision, one succeeds and
the other gets a revision conflict; it retries once it has read the new
revision. A grant has one id per row and subject, so editors on different hosts
that add a grant for the same pair edit one grant.

Direct client SET/DEL events and generated deletion commands cannot mutate
permission entities, even for superadmins. Use the protected commands.
Without live permission mode, a successful edit can invalidate the caller's
session before its response is sent. Reconnect and inspect the revision and change ID before retrying an edit.

## Row access

Operation permissions decide whether a caller may run `GetAllScenes`. Row
access decides which scene rows that query returns. A caller's query filter
never establishes access; the server derives every row's position from stored
data.

### The model

- Type-level grants live on roles. A role that allows `Project:read` reads
  every project.
- `securable` types add row-level grants. A grant allows scopes to one role,
  or to one principal, on one row and every row beneath it.
- A caller's access is the union of both: the type-level allows of
  `@everyone` and their roles, plus every grant naming `@everyone`, one of
  their roles, or them, on the row or any securable row above it.
- Everything else is denied. There are no deny rules.
- A [superadmin](#superadmin) bypasses all of this.

Every signed-in caller holds the built-in `@everyone` role, including one with
no principal record and no matching email rule. Delegated identities hold
nothing. A grant to `@everyone` needs a role record with that id.

Every signed-in caller may run the read operations (queries, views, reports)
of a protected type, whatever their grants. The rows come back filtered: a
caller whose only access to projects is a grant on project `a` runs
`GetAllProjects` and gets project `a` back, and a caller with no grant gets an
empty result. Delegated identities may not run them. A write or delete
operation needs a type-level allow or a grant of that action on some row, and
is then checked row by row at commit, so a grant reaches nothing else.

Declare which rows can carry grants, and how rows reach them, on the item:

```rust
#[myko_item(securable)]
pub struct Project { pub name: String }

#[myko_item]
pub struct Scene {
    #[belongs_to(Project)]
    pub project_id: ProjectId,
    pub name: String,
}

#[myko_item]
#[securable_via(ProjectSource, source_id -> project_id)]
pub struct Source { pub url: String }

#[myko_item]
pub struct ProjectSource {
    #[belongs_to(Project)]
    pub project_id: ProjectId,
    #[belongs_to(Source)]
    pub source_id: SourceId,
}
```

- `#[myko_item(securable)]` lets grants attach to rows of the type.
- `#[belongs_to(Parent)]` places a row under its parent. Rows of a type with a
  securable type above it are protected. Rows of other types are checked
  against Root only.
- `#[securable_via(Join, child_field -> parent_field)]` adds a parent through
  a join table. Each `ProjectSource` row puts its source under its project, so
  a source listed by two projects sits on two paths.
- `#[myko_item(row_rule = f)]`, with `fn f(&Self, EntityAction, &Who) -> bool`,
  runs after the grants. It can only narrow: it turns an allow into a deny.

With `myko-permissions`, edit grants with `SetPermissionGrant`,
`RemovePermissionGrant`, or `ApplyPermissionGrantChanges` for an
atomic batch. They take `expected_revision` and `reason` like the other
permission commands. A custom `Authorizer` supplies access through
`Authorizer::row_access`; returning `None` leaves every row readable once the
operation is authorized. An authorizer that wraps another must forward
`row_access`, as `ServiceClients::guard` does.

### Grant rows from the host

An application that creates a securable row has to give its creator access
before the creator's own write is checked, and no caller holds the permission
to edit grants. The host does it with `Permissions::set_grant_as_host`:

```rust,ignore
let row = PermissionResource { entity_type: "Project".into(), id: project_id };
let creator = HostGrantSubject::User(HostGrantUser {
    issuer, subject, email: Some(email), name: None,
});
permissions.set_grant_as_host(&row, &creator, &["Project:read".into(), "Project:write".into()], "create project")?;
// Then write the row through the normal gate, as the caller.
```

- The call sets what one subject may do on one row to exactly the given
  scopes. An empty set removes the grant. A subject is `Everyone`, a `Role` or
  `Principal` that already has a record, or a `User` named by issuer and subject.
- The grant's ID is a UUID v5 of the row and the subject
  (`PermissionGrant::id_for`). A grant an administrator already made keeps its
  ID, and stored IDs are never rewritten.
- A `User` with no principal record is recorded in the same edit, enabled, under
  `derived_principal_id`, with no roles. A principal recorded earlier under
  another ID is reused. `Everyone` creates the `@everyone` role record when it
  is missing. A removal records neither.
- The call waits for the permission lock and retries when another writer wins.
  Setting what is already set writes nothing and returns the current revision.
  Write the grant first and the row second: a lost row write leaves a grant on
  an unused ID, and repeating both steps completes it.
- The edit passes the checks a caller's edit does: validation, scopes the
  catalog knows, and the guard against leaving no
  administrator. It skips only the check of the caller's own authority. The
  audit actor is `Operator { identity: "host: <reason>" }`.
- `Permissions::grants_on(&row)` lists the grants on one row, ordered by ID.

Retries:

- A repeat writes nothing only while the grant still matches. If another edit
  has changed or removed the grant since, the repeat sets it again, which can
  restore a grant that was revoked in the meantime. Repeat a call only when
  that is what you want.
- A conflict is retried against the current policy, so a competing edit made in
  between is kept. The call retries until it commits; each conflict means
  another writer committed.
- On a shared PostgreSQL log, the edit is inserted only if the log's newest
  authority row still has the revision this host read, so of two hosts that
  write at the same moment one succeeds. The other retries until the winning
  edit reaches it through the log, then commits against the newer policy.

The host decides who may call this. It is not reachable by a client.

### How one decision is made

For one action on one row:

1. If the caller's type-level allows cover the action, it is allowed.
   Type inheritance applies: `Project:read` covers `Scene:read`.
2. Otherwise, each path from the row up through its securable ancestors is
   checked. A path allows the action when a grant on any row along it does.
3. Reading needs any one path to allow. Writing or deleting needs every path,
   so editing a source two projects list needs write on both projects. A
   write that moves a row needs write on its old and its new place.
4. A `row_rule` then narrows the result.

#### Example

A studio shares project `a` with a client firm, Acme. An email rule maps
`@acme.example` to the role `acme`, which has no type-level project access.
A grant on project `a` allows `acme` to read and write it. Acme's people then
see project `a` and every scene in it, and no other project. Studio staff hold
a role with type-level `Project:read` and see every project. A source listed
by both `a` and another project can be read by Acme, but not edited until Acme
also has write on the other project.

### Reads

Every request-scoped read is filtered: queries, views, reports, counts,
windows and their totals, full-text search, and graph reads, over WebSocket
and MCP. Graph reads see only edges whose row and both endpoints are readable,
and a traversal does not pass through an unreadable node. Callers whose
access makes the same decisions share one filtered graph. A caller who can
read every row of a type shares the unfiltered one.

`ctx.registry()` on a command, report or view context is deprecated. The
registry holds every row, so reads through it bypass row filtering. In a query
build it is the way to read rows. `ctx.query_context.registry()` in
`build_view` or `build_window` gives the rows that the caller may read.

A search report keeps the ids that it found when it was opened. An id leaves
the answer while the reader may not read its row. Rows that start to match
later are not added. A traversal report walks again when an edge changes at a
node that it reached, and when an edge or a node that it met can have come into
the reader's reach or left it. Other writes cost the open answers nothing.

Other built-in answers that name rows follow the same rule. The events of a
transaction and the rows of an interrupted command are those that the reader
may read. `Ensure` and `Sync` of an edge type return, count and delete only
edges that their caller may read. A pair that is taken by an edge out of reach
is refused, and the refusal does not name the edge.

Some answers tell of a row that the caller may not read, by decision:

- A refused write tells that an edge out of reach takes the pair, or that one
  keeps a row from being deleted. It names neither.
- `ExportEntityTree` fails when a row that belongs to the tree is out of the
  caller's reach, for the present and for the past. The error tells that there
  is such a row. The other choice is an export that lacks rows and does not say
  so.
- `ClientStatus` tells every caller who may ask it whether a client with the
  given ID is connected. It tells nothing else of the client.

`GetPersistHealth` gives its counts and its state to every caller who may ask.
The text of the last error can name rows, so it goes only to a caller without
row limits.

#### Queries that build their own answer

What `build_view` returns is judged too, when the item type of the query is
protected. What goes out depends on what the build read.

| the build read | the stores have the id | no store has the id |
| --- | --- | --- |
| only `registry()` and other queries | goes out as the build made it, while the caller may read the stored row | goes out as it is, unless the stores had the row while the build held it |
| also a report or the history | goes out while the caller may read the stored row and the two are equal | hidden |

This follows later moves, deletes and policy changes, also for a build that
keeps its rows. What a build reads after it returned counts from then on.

A one-shot read of a query (`exec_query`, `query_snapshot`) judges the rows that
the build gives by the same rules, with one difference. A live answer waits
until a row that a report or the history told of equals the stored one. A
one-shot read cannot wait. It gives the stored row in its place, when the
caller may read both. So a row that was written meanwhile is not missing.
Only a query that builds nothing is answered from the stored rows and
`test_entity`.

All rows of a one-shot answer are judged with the rights in force when the last
of them was judged. When the rights of the caller changed after a build began,
the build is made again. No number of tries ends this. A caller whose rights
change during every build gets its answer when they stop.

A report can read as the system, and the history has rows as they were and
rows that are gone. Nothing tells the server for whom such content was
readable. So a build over a report or the history may pick stored rows of a
protected type, and it may not change them or make up its own, such as a row
that holds a count. A build that has to give other rows has two ways:

- Read through `registry()`.
- Give rows of a type that nothing protects. They go out as they are, with
  whatever the report or the history told. Whoever writes the report and the
  query decides that.

#### History of a row

`EntityHistory` and `ctx.entity_history_page()` give the events of a row of a
protected type to who may read the row now. They give all of them or none.
Everybody else gets the answer for a row that never was, with a total of 0,
and no frame when the hidden history grows. The caller is judged first, by the
newest event and the newest stored state. The page is read only for who gets
it, so the time of the answer does not grow with a hidden history. A history
provider answers that first read through `entity_history_head()`.

| the row | who gets its history |
| --- | --- |
| is stored | who may read the stored row |
| is deleted | who could read it as it was last stored, under the parents that the stores have now |
| moved out of the reader's reach | the reader gets nothing any more |
| moved into the reader's reach | the reader gets all of it, also the events from before |

- The parents count as they are now. When the parent of a deleted row is gone
  too, a grant on that parent gives nothing. The history then goes to who
  reads every row of the type.
- The history and the stores do not take a write at one moment. Until both have
  it, the row has to be in reach in both. So a history can be hidden for that
  moment.
- A history is hidden when this server cannot tell where the row was last: it
  does not know the type, or it cannot read the last stored state.
- An error of the history goes to who may read the row as it is stored, and to
  who reads every row. A caller who could read a deleted row gets the answer
  for a row that never was.
- A page that a report or a query build reads is judged once. The WebSocket
  answer to `EntityHistory` follows the row and the policy.
- `committed_history_event()`, `replay_store()` and the history provider of the
  server give everything. Code that answers a caller from them has to judge.

`ExportEntityTree` with `as_of` exports rows of the past. Each one is judged
like a history: by the row as it is stored now, or as it was last stored. Where
the row sat at that time gives no right. A deleted row costs one look at the
history.

The stock policy has no scope for `EntityHistory`, since it serves every type.
`ScopedAuthorizer` refuses it to everybody. An application that offers it does
so through its own policy.

#### When rights change

One write stores one step: one row, or the rows of a batch. A read that
decides who may read a row sees whole steps only, rows stored and policy
taken. So a reader never receives content of a row that it may not read after
the step that changed the row, and once the writes stop it holds exactly the
rows that it may read.

- A live answer serves one revision of the policy. When the policy changes,
  the answer stops telling its reader anything. The WebSocket connection then
  opens the answer again under the policy in force and sends what differs
  from what the client holds. Code that holds a live answer of its own has to
  open it again when `ReadAccess::of(auth).partition()` differs from the
  partition it opened the answer with.
- A one-shot read does not miss a row that was readable before and after the
  read. The first frame of a live answer can miss a row that changes twice
  while the answer opens. The next frame has it.
- A row that links two rows is readable by its own place. It can name the id
  of a row that its reader may not read. The id is all that the reader gets.
- In a partition, a right that is gained through a shared row can arrive in
  two steps, the shared row first. The reader can then get the content from
  before the second step, which it may read, and then the newer content.
- `Authorizer::row_access` is called while a read keeps writers out for one
  run. It must not wait for a write, nor take a lock that is held around one.

### Writes

The write gate checks every write at commit, under the server's access gate:
custom commands, generated setters and deletes, and client `SET` and `DEL`
events, including buffered ones, each checked for its own writer. A write
needs access to the row as stored and to the row as the write leaves it, so
moving a row into a project the caller cannot edit is refused. A refused write
persists nothing. A refusal names the reason when the caller can read the
row. Otherwise it reports the row as not found, so it does not reveal the row.

A command handler that must act on the server's behalf uses
`ctx.as_system("reason")`. Writes through that context are not checked, and
its one-shot reads (`exec_query`, `exec_query_first`, `exec_report`) are not
filtered by the caller's row access, so a handler can find a row its caller
cannot read, such as one a claim code names. The handler decides what of such
a read it returns. A report handler has the same call:
every read through `ctx.as_system("reason")` in a report is unfiltered, which
suits a public report that answers from a secret in its arguments. The reason
is a static string so the call sites are easy to find. Sagas, startup,
replication, and relationship cascades also write as the system.

### Revocation

With `with_live_permissions()`, a permission edit moves the policy revision.
Open subscriptions are bound again to the caller's new access without the
client subscribing again. A query or view sends deletes for rows the caller
lost and upserts for rows it gained. A window recomputes its page and count,
and a report recomputes its output. Responses from the earlier binding that
are still queued are dropped. Losing the last grant is no different: the
subscription stays open and sends deletes, leaving an empty result. Each MCP read uses the access at the time of
the call.

### Known limits

- Worker cascades: a cascade a worker runs on a caller's behalf is not
  checked by the write gate.
- Partitioned ancestors can lag: a row whose ancestor lives in another
  partition is checked against that ancestor as the partition last reported
  it.
- Restricted writes to protected types hold the access gate exclusively.
  They are serialized across the whole server, not per project.
- Native and gateway paths enforce upstream: their writes enter as trusted
  and rely on the upstream server's checks.
- `AncestryIndex` derives again in O(n) for the rows under a changed
  ancestor.
- Deleting a resource does not delete its grants. Remove them in the same
  batch.
- `#[owns_many]` carries no access. Only `#[belongs_to]` and
  `#[securable_via]` place rows in the tree.
- Group to role migration is not written. Groups and memberships still load
  but grant nothing, at the operation level or on rows.

## Persistence and reactive stores

With `Permissions::from_entities`, permission records are ordinary Myko rows and
nothing else stores them. Each principal, role, binding, override, grant and
email rule is its own row. The one `PermissionAuthority` row holds what the
policy has one of: its revision, and the change ID, actor, reason and mode of
the latest edit. It holds no record.

An edit writes the rows it changed and the authority row at the next revision,
in one transaction. What an edit writes does not grow with the policy. The
write is conditional: it lands only if the log's newest authority row still has
the revision the edit was checked against. Every edit moves the authority row,
so that revision stands for every record the checks read, the
last-administrator check included. Of two edits made at one revision, one lands
and the other is refused whole with a revision conflict. That holds on one host
and on hosts that share a PostgreSQL log, where the comparison and the insert
are one database transaction.

Each host keeps the accepted policy in memory as a `PermissionSnapshot`: the
authority row and a `PermissionDocument` built from the rows. After an edit a
host rebuilds and validates that document, and the first request indexes it by
caller. Those steps take time in proportion to the number of records. Each
caller's access is then compiled again on their next request from that
caller's own records and the role grants. `tests/scale.rs` measures each.

### History

The event log is the history of the policy. Each edit is one transaction. Its
authority event carries the revision, the actor and the reason, and the record
events with the same transaction ID are what the edit changed. A delete event
carries the record as it was. From the log an operator can:

- list every edit in order, with who made it and why;
- see what each edit set or deleted;
- rebuild the policy as of any revision, by applying record events up to that
  revision's transaction.

The log holds no whole-policy copy per revision, so a past policy is rebuilt,
not read. History reaches back as far as the log is kept. One reason covers a
whole edit, not each record in it. An edit made after two hosts recorded one
identity twice also rewrites the duplicate rows, and those rewrites appear in
that edit's transaction.

### Rows written by 7.12 and earlier

Through 7.12 the authority row also carried the whole policy in a `document`
field, beside the same per-record rows. Such a log loads unchanged. The field
is not read: the rows are the policy, also where the embedded copy differs. The
next edit writes an authority row without it. Hosts that share a log must all
run a later release, because a 7.12 host cannot read an authority row that
has no `document`.

### Other storage

A `PermissionStorage` that is not the entity store keeps whole snapshots. It
requires an atomic, durable compare-and-swap. The supplied
`FilePermissionStorage` uses a private append-only journal and operating-system
file locks. Accepted writes synchronize the file and, on Unix, its directory.
Use a local filesystem with working locks. Existing files must be private;
symlinks, shared permissions, and hardlinks are rejected. Interrupted trailing
records are discarded; corruption in committed records fails closed.

The journal retains complete historical snapshots, so protect old permission
information too. Loading scans its history. `history()` collects every record;
`visit_history()` streams them one at a time. Neither the journal nor a record
has a size cap.
Plan a storage adapter or an operational retention strategy for large deployments.
`MemoryPermissionStorage` is explicitly ephemeral and suits tests.

Such a storage does not use Myko's ordinary event persister or PostgreSQL
configuration. A database adapter must implement a real atomic durable
conditional commit. Merely enqueueing Myko events does not satisfy the contract.
Storage failures deny authorization until a valid snapshot can be loaded again.

See [Render a server's permissions in Leptos](leptos-permissions.md) for reusable
components that discover entity scopes and permission records from the server.

## Entity scopes and helper types

Generated read, write, and delete scopes belong to `#[myko_item]` entities.
`#[myko_view_item]` computed rows and `#[myko_subtype]` helper types do not own
permission scopes. A computed view can declare `#[myko_scope(SourceEntity, read)]`
for each source entity it exposes. These explicit mappings use real entity scopes
instead of a synthetic scope for the output row. A view over an actual entity
retains its default entity-read mapping. Unmapped computed views remain denied
by scope-based authorization unless the application's authorizer handles them.
