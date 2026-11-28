# Myko federation design in one page

Status: the agreed design, recorded 2026-11-14 with the operator. Most of it is
not implemented. The "today" column says what `feat/federation` does now, from
reading source. Nothing was run.

The running example is a shared-notes application: a laptop, a phone, a
teammate's laptop, and an always-on team box, sharing notebooks.

## The design

### Saving and copying

| # | Rule | Today |
| --- | --- | --- |
| 1 | A save shows up right away. | Built. This is current behavior. |
| 2 | Every node watching something keeps a copy, according to its role (below). | Not built. Copying is a per-peer switch (`SetPeerReplication`), separate from watching. |
| 3 | A save is marked "not backed up" only while no other node has it. | Partly. `CommandState` has `Replicating` and `Replicated`, but nothing in production reports a copy back. |

### Roles

A node's role says how much of what it watches it keeps.

| Role | Keeps | Typical node |
| --- | --- | --- |
| Screen | Nothing. It shows what a node sends it. | A web page. |
| Cached | The current state, plus history back to some point. | A phone or laptop. |
| Archive | The current state and all history. | An always-on box. |

Every node states the span it has reliable information for: an archive from the
beginning, a cached node from the point it has kept history since. A node
answers only within its span. A node coming back that needs older history to
compare its saves asks a node whose span covers it.

How much history a cached node keeps is a policy: by age, by size, or anything
else it can measure. The application or the node supplies it. With no policy, a
cached node keeps everything.

Whatever the policy says, a cached node drops old history only once an archive
holds it. In a mesh with no archive, nothing is dropped.

### Work

| # | Rule | Today |
| --- | --- | --- |
| 4 | Nothing has a home node. A thing is data in the mesh, and any node holding a copy and able to do the work may do it. | Not built. Commands route to the node that advertises the service or holds an execution assignment. |
| 5 | Work is a view of what is missing, such as "notes with no search index". Every node holding a copy computes the same list. Doing an item saves a result, and the saved result removes the item from the list. | Not built as a pattern. Views, items, and commands exist. |
| 6 | Each item has a line of candidates. A candidate is a node together with one resource it would use, so a node holding two compatible resources appears twice. The line is computed from the item's ID, the candidates able to do it, and a cost. The application supplies the cost of a given candidate doing a given item; lower cost is earlier in line, and equal costs split evenly. The first candidate's node claims the item, naming the resource. Another steps in only if the claim is not made or expires. Work spreads across the mesh and rebalances as nodes and resources come and go, with nobody assigning it. | Not built. Nodes advertise services (`AdvertisedService`); resources, claims, expiry, and costs are not in the framework. |
| 7 | A save that collides is never applied over another without a person choosing. One version stays in effect, the other becomes a pending alternate, and anyone allowed to change the thing decides, from any device. | Not built. Concurrent edits to one item resolve by node ID with no signal. |

Every node must compute the same line, so a cost may only read data in the
mesh. Whatever it depends on, a node publishes as data, in coarse steps so the
line does not reshuffle on every small change. What a cost weighs is the
application's decision. With lowest cost first, the cheapest candidate takes
every item unless the application makes its cost rise with load.

Work is one of two kinds:

- **Repeatable** (the default). If the node holding the claim goes away,
  another steps in. A second result is dropped.
- **Not repeatable.** The application marks work that changes something outside
  the mesh, such as sending an email. Another node may step in only if the work
  never started. Once it has started, losing the node leaves the outcome
  uncertain, and a person decides.

A command a person issues needs no claim. It starts on exactly one node.

### When a node comes back

1. It reconnects and receives what the mesh did while it was away.
2. It compares its own saves that are not backed up with the mesh's. Each save
   records what it came after, so a collision is detectable.
3. Saves that do not collide go out at once. Changes to different fields of one
   thing do not collide. Most returns end here.
4. For a save that collides, the mesh's version stays in effect. The node sends
   its own version as a pending alternate: a question, not a change. Other
   nodes copy it, so it is backed up while it waits.
5. Everyone allowed to change the thing sees the question. Anyone of them
   decides, from any device. This is the same on every node, whether or not
   someone is at it.
6. Work done on both sides needs no decision. The mesh's result stands.

If two groups of nodes were both active, neither is the one coming back. The
shape is the same: one version stays in effect, chosen by a fixed rule, and the
other becomes a pending alternate. Nothing stops meanwhile. An application may
hold work that reads a thing with a pending alternate when redoing it is costly.

### Relaxed and strict

| # | Rule | Today |
| --- | --- | --- |
| 8 | Each kind of thing picks a policy. Relaxed (the default): show now, anyone may act, splits are kept and shown. Strict: one node acts, and the action is refused if that can't be guaranteed. | The voting primitive is built (`control_quorum`, `control_chain`). A general strict command is not. |

None of Myko's own records is strict. What a node says about itself (role, span,
abilities) is written only by that node. Claims are relaxed. Slips and member
lists merge by one rule: removal wins. A removal beats anything the removed
party did at the same time, and what they signed after it is void. Strict is
for applications that ask for it; nothing in Myko waits on it.

### Ownership and sharing

| # | Rule | Today |
| --- | --- | --- |
| 9 | People and teams own things. Devices hold copies. | Not built as such. Grants name a principal; ownership by a person across devices is not modeled. |
| 10 | Every device has its own identity. A personal device carries a slip saying it acts as one person. A team device acts as the team. | Partly. Nodes have identities and `DelegationRecord` exists. Myko 6 has people, services, and agents as principals. |
| 11 | Sharing is a signed slip saying what the other party may do: watch, change, pass it on. It cannot be unsent. Taking it back stops anything newer: a node applies a removal before it serves newer data. | Largely built (`ScopeGrant` with read, subscribe, write, reshare; exact or subtree). |
| 12 | A team is an identity. It can own things, sign slips, and be given slips. Its members can be people, devices, or other teams. Each team publishes its own signed member list. | Not built on this branch. Myko 6 has groups, roles, and memberships, stored outside the event log. |

### Sign-in, and lost or stolen devices

A person's identity is a sign-in, not any one device. The application chooses
how people sign in. Myko itself needs no outside service; if an application's
sign-in needs the internet, that application needs the internet to sign in.

- A device becomes a person's when they sign in on it. It then holds a signed
  note saying who they are, which any node can check on its own.
- Removing a device needs a fresh sign-in. Holding a device is not proof of
  being its owner.
- A stolen device can read what it could already read. It cannot remove the
  person's other devices, and if it removes one, the owner signs in again.
- A team's member list is changed the same way: by an admin who has just
  signed in.

Partly built. Myko 6 has app-supplied sign-in and identifies a person by who
issued the sign-in plus who they are. On this branch each node has only its own
key, and nothing ties devices to a person.

### Connections

| # | Rule | Today |
| --- | --- | --- |
| 13 | Devices that share anything connect directly. An introduction can come through anyone; after that nobody is in the middle. | Not built. Peers are added one at a time (`AddPeer`); LAN discovery exists. |

A node is a login on a machine, not the machine. Several people with their own
logins on one computer are several personal nodes. A computer where everyone
shares one login is deferred.

## What changes from today

- **Storage follows watching.** Today copying is switched on per peer.
- **Commands stop routing to an owning node.** Work lists and claims (rules 4
  to 6) replace routing by advertised service or execution assignment.
- **Voting serves strict things only** (rule 8). It is already optional per
  node.
- **Sagas stay single-server.** In a mesh, work lists take their place.

## Where the existing work goes

- **Keeps its place:** the typed wire messages, Iroh and local transports,
  reactive handles and their liveness states, per-scope grants, Redb journals.
- **Becomes the base for strict:** majority voting, the control chain, certified
  authority, execution assignment, the failover startup boundary.
- **Comes in from Myko 6:** people, services, agents, groups, and roles, moved
  into the event log so they replicate like everything else.
- **Deferred:** drain plans, operator placement, the storage-only binary,
  schema-rollout activation. None is ruled out.

## What the code says today

From reading source on `feat/federation`. Nothing was run.

- **Copying (rule 2).** The unit exists: `ReplicationSelection::Scopes` copies
  exact scopes or whole subtrees, filtered by grants. Opening a watch does not
  yet add a scope to the selection. Dropping history, spans, and the archive
  check are not built; every node keeps everything.
- **Collisions (rule 7).** Merging is sound: every node replays saves in the
  same order (causal height, then node ID, then sequence), so histories
  converge. Detecting a collision from the parent links is not built, and
  neither are pending alternates. A save replaces the whole item
  (`MutationOperation::Set`), so telling which fields changed means comparing
  both versions with the one they came after.
- **Strict (rule 8).** The voting engine is optional per node: `NativeNode`
  takes its access policy as a parameter and `certified_authority` defaults to
  `None`. It votes on control decisions and authority decisions. A general
  "only one node may run this command" does not exist, so strict is new work on
  top of an existing primitive (`ControlTransition`).
- **Removals (rules 11 and 12).** Ordering removals ahead of data is not built.
  Grants and delegations carry `expires_at` for an application that wants a
  time limit.
