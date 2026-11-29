---
name: myko-modeling
description: Decide how to model data in a Myko application - what is an entity, what is a relationship between entities, and where a piece of data belongs. Use when adding or changing a #[myko_item], adding belongs_to / owns_many / a graph edge, modelling a many-to-many relationship, or when asked "should this be its own entity", "where does this field go", or "how do I relate X and Y".
---

# Modelling data in Myko

A model is entities and the relationships between them. Most modelling mistakes are a relationship
stored as a field on one end, or a relationship's data promoted to an entity nobody needed.

Work through the three sections in order for each new piece of data. State the answers in your
reply so the choice can be reviewed.

## 1. Entity, or data about a relationship?

Data belongs **on a relationship** when all four hold:

- it means nothing without both ends (a quantity of *this* product in *this* order);
- there is one of it per pair;
- nothing else will ever need to point at it;
- it ends when the relationship ends.

Make it **an entity** when the answer to any of these is yes:

- Would anything ever link to it or attach to it? (comments on an approval)
- Can there be several between the same two things, each meaning something different? (three
  separate loans of one book to one person)
- Does it outlive one of its ends, or have a life of its own? (an invitation that is sent, resent,
  expires and is audited)
- Does it need its own access rules, or is it large?

Worked example: photos in an album have an order. If position is only an order, it is data on the
membership. If a numbered slot keeps its comments whichever photo fills it, the slot is an entity
with a relationship to the photo currently in it.

Kinds of data that usually belong on a relationship: role (team member's role, an album's cover),
status (invited / accepted, approved / rejected), position and layout, amount (quantity, send
level, score), one person's view of a thing (rating, read marker, mute), when it applies (expiry),
how one thing was derived from another (crop, confidence), how two things are wired (channel,
range mapping).

Do not declare "created at" or "created by" as fields. History records them.

## 2. What kind of relationship?

Answer these for every relationship. They decide which mechanism to use.

| Question | Options |
|---|---|
| How many on each side? | one-to-many, many-to-many |
| Can the child exist without it? | required, optional |
| What happens when one end is deleted? | delete the other end, delete only the relationship, refuse the delete |
| Does it carry data? | none, a small struct |
| Does it carry access? | seeing one end lets you see the other, or not |
| Who may create it, and who may change its data? | often two different parties (a contributor proposes, an owner approves) |

## 3. Which mechanism, today

| Shape | Use |
|---|---|
| Required single parent, child dies with it | `#[belongs_to(Parent)]` on the child's parent-id field |
| Parent holds an id list it must keep in step | `#[owns_many(Child)]` |
| One of X must exist per Y | `#[ensure_for(Y)]` |
| Many-to-many, or a relationship with data, **not replicated between nodes** | a graph edge (`libs/myko/core/src/core/graph.rs`): an item with two endpoint fields, declared with `#[myko_edge]` |
| Many-to-many between **federated** items | not supported yet; see Limits |

## Limits to know before choosing

- Graph edges are not available to federated items. A federated item has one immutable parent
  (`scoped_by`), so one photo in two albums cannot be expressed; the photos app salts ids per
  album as a stopgap.
- A graph edge cannot delete the entity at its other end, cannot limit how many edges an entity
  has, and has no ordering.
- An indexed edge costs several times a plain child write. Do not replace a `belongs_to` with an
  edge for a plain one-to-many.
- Field-level write rules (one party proposes, another approves) are not built. Model each
  party's action as its own command and check authority in the handler.

## Where this is going

The proposal on the docs site (`apps/docs-site/content/guide.html`, sections "Entities and edges" and "Walks")
replaces declared scopes, `belongs_to` and `owns_many` with typed edges whose payload is the only
thing an application declares. It is not built. Model with section 3 today, and record the
answers to section 2 in a comment on the relationship so it can be moved to an edge type later.

## Rules that apply to every Myko model

- Options are enums, not bools.
- No hardcoded field or type name strings.
- Logic and types live in Rust; other languages are generated.
- Do not run apps or type generation; the user runs them in hot reload.
