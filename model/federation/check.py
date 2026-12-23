#!/usr/bin/env python3
"""Exhaustive model checks of the federation target model's proof-slice cases.

Standard library only, one thread. Run:  python3 check.py [-v] [model ...]

Each model is explored breadth first over every interleaving of its actions,
deduplicating states. A model runs once with its intended rules, which must
pass, and once per mutation. A mutation breaks exactly one intended rule and
must be caught by some check. BFS stops a run at its first violation, so the
trace printed with -v is the shortest counterexample.

Checks are of three kinds:
  inv(s)        every explored state
  step(s, t)    every explored transition
  final(s)      states with no successor. Used only for properties that are
                about rest by nature (every message delivered).
  post(seen)    after the run, over the set of all states. Used only for
                "this outcome is reachable" properties.
Oracles are literal expected values or tables written apart from the rule
code. They never call the function under test.

The run ends with a table of every mutation and the check that caught it.
Exit status 0 iff every intended run passes and every mutation is caught.
"""
import functools
import itertools
import sys
import time
from collections import deque

VERBOSE = "-v" in sys.argv


def bfs(init, succ, inv, final=None, step=None, post=None):
    parent = {init: None}
    q = deque([init])
    n = 0

    def trace_of(s):
        out = []
        while parent[s] is not None:
            s, lab = parent[s]
            out.append(lab)
        return out[::-1]

    while q:
        s = q.popleft()
        n += 1
        msg = inv(s)
        nxt = succ(s)
        if msg is None and not nxt and final:
            msg = final(s)
        if msg is None and step:
            for lab, t in nxt:
                msg = step(s, t)
                if msg:
                    return n, msg, trace_of(s) + [lab]
        if msg:
            return n, msg, trace_of(s)
        for lab, t in nxt:
            if t not in parent:
                parent[t] = (s, lab)
                q.append(t)
    if post:
        msg = post(parent.keys())
        if msg:
            return n, msg, []
    return n, None, None


def replace(tup, i, v):
    return tup[:i] + (v,) + tup[i + 1:]


def tag(msg):
    return msg.split(":")[0] if msg else ""


# =============================================================================
# merge: per-field causal predecessors, collisions, pending entries
# Cases: reverse replay, concurrent offline edits.
# =============================================================================
# Entries are fixed: (field, value, preds, height). Nodes start holding their
# own entries; the exploration is every delivery order. An entry whose preds
# are not all accepted is pending: kept, never shown.
# Mutations:
#   height-wins     the shown value is the tallest entry, and no collision is reported
#   arrival-lww     the last arrival wins
#   show-replaced   an entry replaced by a later one in the same field can be shown
#   show-pending    an entry whose predecessor has not arrived is shown
#   no-collision    concurrent heads are shown without reporting a collision
MERGE_CASES = {
    "reverse replay": (
        {"N11": ("x", "a", (), 1), "N12": ("y", "c", (), 1), "N21": ("x", "b", (), 1)},
        {"N1": ("N11", "N12"), "N2": ("N21",), "N3": ()},
        {"x": ("N21", frozenset({"N11", "N21"})), "y": ("N12", frozenset())}),
    "concurrent offline edits": (
        {"N01": ("x", "0", (), 1), "N11": ("x", "1", ("N01",), 2), "N12": ("x", "11", ("N11",), 3),
         "N21": ("x", "2", ("N01",), 2)},
        {"N0": ("N01",), "N1": ("N01", "N11", "N12"), "N2": ("N01", "N21")},
        {"x": ("N12", frozenset({"N12", "N21"}))}),
    "replaced and pending entries": (
        {"N11": ("x", "a", (), 1), "N12": ("x", "b", ("N11",), 2)},
        {"N1": ("N11", "N12"), "N2": (), "N3": ()},
        {"x": ("N12", frozenset())}),
    "different fields both stand": (
        {"N11": ("x", "a", (), 1), "N21": ("y", "b", (), 1)},
        {"N1": ("N11",), "N2": ("N21",)},
        {"x": ("N11", frozenset()), "y": ("N21", frozenset())}),
}


def merge_view(E, held, m):
    """held: arrival-ordered tuple of eids. Returns {field: (shown eid, collision set)}."""
    acc = set()
    changed = True
    while changed:
        changed = False
        for e in held:
            if e not in acc and (m == "show-pending" or all(p in acc for p in E[e][2])):
                acc.add(e)
                changed = True

    def anc(e, seen=None):
        out = set()
        for p in E[e][2]:
            out.add(p)
            out |= anc(p)
        return out
    out = {}
    for f in sorted({E[e][0] for e in acc}):
        es = [e for e in acc if E[e][0] == f]
        if m == "arrival-lww":
            out[f] = ([e for e in held if e in acc and E[e][0] == f][-1], frozenset())
            continue
        if m == "height-wins":
            out[f] = (max(es, key=lambda e: (E[e][3], e)), frozenset())
            continue
        covered = set().union(*(anc(e) for e in es))
        heads = [e for e in es if e not in covered]
        if m == "show-replaced":
            shown = [e for e in held if e in acc and E[e][0] == f][0]
        else:
            shown = max(heads, key=lambda e: (E[e][3], e))
        coll = frozenset(heads) if len(heads) > 1 and m != "no-collision" else frozenset()
        out[f] = (shown, coll)
    return out


def merge_model(case, m):
    E, start, expected = MERGE_CASES[case]
    nodes = tuple(start)

    # Oracle, written apart: accepted is the recursive definition, replacement is
    # reachability through the literal preds.
    def o_accepted(held):
        hs = set(held)

        def ok(e):
            return e in hs and all(ok(p) for p in E[e][2])
        return {e for e in hs if ok(e)}

    def o_before(a, b):          # a is a causal ancestor of b
        return any(p == a or o_before(a, p) for p in E[b][2])

    def succ(s):
        out = []
        every = sorted({e for h in s for e in h})
        for e in every:
            for k, n in enumerate(nodes):
                if e not in s[k]:
                    out.append((f"deliver {e} -> {n}", replace(s, k, s[k] + (e,))))
        return out

    def inv(s):
        views = [merge_view(E, h, m) for h in s]
        for n, h, v in zip(nodes, s, views):
            acc = o_accepted(h)
            fields = {E[e][0] for e in acc}
            if set(v) != fields:
                return f"PENDING-SHOWN: {n} shows fields {sorted(v)} but has accepted entries for {sorted(fields)}"
            for f, (shown, coll) in v.items():
                if shown not in acc:
                    return f"PENDING-SHOWN: {n} shows {shown} whose predecessor has not arrived"
                same = [e for e in acc if E[e][0] == f]
                if any(o_before(shown, e) for e in same):
                    return f"REPLACED-SHOWN: {n} shows {shown} on {f}, which a later entry replaced"
                maximal = {e for e in same if not any(o_before(e, x) for x in same)}
                if len(maximal) > 1 and coll != maximal:
                    return (f"SILENT-WIN: {n} field {f} has concurrent heads {sorted(maximal)} "
                            f"but reports collision {sorted(coll)}")
                if len(maximal) == 1 and coll:
                    return f"FALSE-COLLISION: {n} field {f} reports {sorted(coll)}"
        for i, j in itertools.combinations(range(len(nodes)), 2):
            if set(s[i]) == set(s[j]) and views[i] != views[j]:
                return f"ORDER-DEPENDENT: {nodes[i]} and {nodes[j]} hold the same entries and show different views"
        return None

    def final(s):
        # Final by nature: the expected view is the one after every entry is delivered.
        for n, h in zip(nodes, s):
            v = merge_view(E, h, m)
            if v != expected:
                return f"EXPECTED-VIEW: {n} ends on {v}, expected {expected}"
        return None

    return tuple(start[n] for n in nodes), succ, inv, final, None, None


# =============================================================================
# fork: two entries with one number in one chain; receipts; removal statement
# Case: forked chain. Rule (adopted): a post-fork entry stands only if receipts
# from a majority of the designated nodes cover it.
# =============================================================================
# Key k1 of node W: e1 (seq 1) everywhere, then a2, a3 on one branch at N1 and
# b2 on the other at N2. Designated nodes D1..Dk start with e1 only. Each signs
# a receipt for the head of its k1 chain while it has not seen the fork. When
# the owner decides, a designated majority signs the removal statement R that
# names a2 and b2 as the last accepted entries and k2 as the new key. Then W
# writes c1 under k2 at N1. Every node, designated or not, is a holder whose
# view is checked.
FORK_E = {"e1": ("k1", 1, None), "a2": ("k1", 2, "e1"), "a3": ("k1", 3, "a2"),
          "b2": ("k1", 2, "e1"), "c1": ("k2", 1, None)}
# Literal coverage table, the oracle's own: a receipt for r covers these post-fork entries.
COVER = {"a2": {"a2"}, "a3": {"a2", "a3"}, "b2": {"b2"}}
BRANCH = {"a2": "a", "a3": "a", "b2": "b"}
REMOVAL_NAMES = {"a2", "b2"}
# Mutations:
#   first-seen            the second branch to arrive is dropped
#   receipt-before-report a receipt counts only if held when the fork was first seen
#   one-receipt           one designated node's receipt is enough
#   half-counts           receipts from exactly half the designated nodes are enough
#   accept-both           both branches stand with no receipt and no removal (verifier A, line 235)
#   new-key-early         the new key's entry is accepted before the removal arrives (verifier A, line 232)
#   old-key-after-fork    a post-fork entry under the old key stands without receipts
#   no-freeze             a node holding both branches does not report the key frozen
#   dishonest-receipt     a designated node signs receipts after it has seen the fork
#   removal-ignored       the removal does not make the named entries stand
#   removal-one-branch    the removal is applied to one branch only
#   count-non-voter       a receipt from a signer that does not vote counts toward a fork
# Alternative, reported and not a mutation:
#   alt-hold-both         the verifier's proposal: one receipt suffices unless receipts cover two branches


@functools.lru_cache(maxsize=None)
def fork_view(ns, k, m):
    held, receipts, removal, at_fork = ns
    seqs = {}
    for e in held:
        seqs.setdefault(FORK_E[e][:2], set()).add(e)
    fork_at = min((n for (kk, n), es in seqs.items() if kk == "k1" and len(es) > 1), default=None)
    frozen = fork_at is not None and m != "no-freeze"
    counted = at_fork if m == "receipt-before-report" else receipts
    counted = counted or frozenset()

    def signers(e):
        return {d for d, r in counted if r in held and e in COVER[r]
                and (d.startswith("D") or m == "count-non-voter")}

    acc = set()
    for e in held:
        kk, n, prev = FORK_E[e]
        if prev and prev not in held:
            continue
        if kk == "k2":
            if removal or m == "new-key-early":
                acc.add(e)
            continue
        if not frozen or n < fork_at:
            acc.add(e)
            continue
        if removal and m != "removal-ignored":
            if e in REMOVAL_NAMES and not (m == "removal-one-branch" and e == "b2"):
                acc.add(e)
            continue
        c = len(signers(e))
        if m == "accept-both" or (m == "old-key-after-fork" and e == "a3"):
            acc.add(e)
        elif m == "alt-hold-both":
            other = {x for x in COVER if BRANCH[x] != BRANCH[e]}
            if c >= 1 and not any(signers(x) for x in other):
                acc.add(e)
        elif m in ("one-receipt", "receipt-before-report"):
            if c >= 1 if m == "one-receipt" else c * 2 > k:
                acc.add(e)
        elif m == "half-counts":
            if c * 2 >= k:
                acc.add(e)
        elif c * 2 > k:
            acc.add(e)
    return frozenset(acc), frozen


def fork_model(k, decide, m, signer=False, a3=True):
    D = tuple(f"D{i + 1}" for i in range(k))          # voters; every voter signs receipts
    S = ("S1",) if signer else ()                      # a receipt signer that does not vote
    SIG = D + S
    NODES = ("N1", "N2")                               # the holders whose views are checked
    # A signer's state is the post-fork entries it has seen. It sees them from the network in chain order
    # and signs a receipt for its chain head while it has not seen the fork. Signers are holders too, but
    # their own views are not checked here: N1 and N2 are the checked holders. Receipts are published by
    # their signer to each checked holder.

    def has_fork(held):
        return {"a2", "b2"} <= held

    def with_entry(ns, e):
        held, receipts, removal, at_fork = ns
        if m == "first-seen" and any(FORK_E[x][:2] == FORK_E[e][:2] for x in held):
            return ns
        held2 = held | {e}
        if m == "receipt-before-report" and at_fork is None and has_fork(held2):
            at_fork = receipts
        return (held2, receipts, removal, at_fork)

    def signed(seen, d):
        # the receipts an honest signer has signed, given what it has seen, in chain order
        return seen

    def succ(s):
        nodes, sigs, removal_out, w_wrote = s
        out = []
        for i, a in enumerate(NODES):
            j = 1 - i
            held, rc, rm, af = nodes[j]
            for e in sorted(e for e in nodes[i][0] - held if FORK_E[e][2] in held or FORK_E[e][2] is None):
                nb = with_entry(nodes[j], e)
                if nb != nodes[j]:
                    out.append((f"{a} sends {e} to {NODES[j]}", ((replace(nodes, j, nb)), sigs, removal_out,
                                                                   w_wrote)))
            if nodes[i][2] and not rm:
                out.append((f"{a} sends removal to {NODES[j]}", (replace(nodes, j, (held, rc, True, af)), sigs,
                                                                   removal_out, w_wrote)))
        for x, d in enumerate(SIG):
            seen, rcpt = sigs[x]
            for e in ("a2", "a3", "b2"):
                if (e != "a3" or a3) and e not in seen and FORK_E[e][2] in seen | {"e1"}:
                    seen2 = seen | {e}
                    out.append((f"{d} sees {e}", (nodes, replace(sigs, x, (seen2, rcpt)), removal_out, w_wrote)))
            heads = [e for e in seen if not any(FORK_E[y][2] == e for y in seen)]
            if m == "dishonest-receipt":
                cands = seen
            else:
                cands = [] if has_fork(seen) else heads
            for h in sorted(cands):
                if h not in rcpt:
                    out.append((f"{d} signs receipt for {h}", (nodes, replace(sigs, x, (seen, rcpt | {h})),
                                                               removal_out, w_wrote)))
            for r in sorted(rcpt):
                for j, b in enumerate(NODES):
                    held, rc, rm, af = nodes[j]
                    if (d, r) not in rc and not rm:      # a holder of the removal ignores receipts
                        out.append((f"{d} publishes receipt for {r} to {b}",
                                    (replace(nodes, j, (held, rc | {(d, r)}, rm, af)), sigs, removal_out, w_wrote)))
        if decide and not removal_out:
            voters_seen = sum(has_fork(sigs[x][0]) for x in range(k))
            if voters_seen * 2 > k:
                for j, b in enumerate(NODES):
                    held, rc, rm, af = nodes[j]
                    out.append((f"a voter majority signs the removal (last accepted a2 and b2, new key k2) and "
                                f"sends it to {b}", (replace(nodes, j, (held, rc, True, af)), sigs, True, w_wrote)))
        if nodes[0][2] and not w_wrote:
            out.append(("W writes c1 under k2 (same node id) at N1",
                        (replace(nodes, 0, with_entry(nodes[0], "c1")), sigs, removal_out, True)))
        return out

    def o_signers(ns, e):
        held, receipts, _, _ = ns
        return {d for d, r in receipts if r in held and e in COVER[r] and d in D}

    def inv(s):
        nodes, sigs, _, _ = s
        for d, (seen, rcpt) in zip(SIG, sigs):
            if len({BRANCH[r] for r in rcpt}) > 1:
                return f"RECEIPT: {d} signed receipts on both branches"
        for n, ns in zip(NODES, nodes):
            held, receipts, removal, _ = ns
            acc, frozen = fork_view(ns, k, m)
            if frozen != has_fork(held):
                return f"FREEZE: {n} holds both={has_fork(held)} but reports frozen={frozen}"
            if "c1" in acc and not removal:
                return f"NEW-KEY: {n} accepts c1 under k2 before it holds the removal"
            if has_fork(held) and not removal:
                for e in ("a2", "a3", "b2"):
                    if m.startswith("alt-"):
                        break                            # an alternative rule is judged on rule-neutral checks
                    if e in acc and len(o_signers(ns, e)) * 2 <= k:
                        return (f"HOLD: {n} lets post-fork {e} stand with receipts from voters "
                                f"{sorted(o_signers(ns, e))} of {k}")
                if {"a2", "b2"} <= acc:
                    return f"AT-MOST-ONE: {n} lets both branches stand before the removal"
            if removal and has_fork(held):
                want = {e for e in ("e1", "a2", "b2", "c1") if e in held}
                if acc != want:
                    return f"REMOVAL: {n} holds the removal and accepts {sorted(acc)}, expected {sorted(want)}"
        return None

    def step(s, t):
        # An entry that stands at a holder after it has seen the fork is never held again, until the removal.
        for n, a, b in zip(NODES, s[0], t[0]):
            if a != b and has_fork(a[0]) and not b[2]:
                lost = fork_view(a, k, m)[0] - fork_view(b, k, m)[0]
                if lost:
                    return f"FLIP: {n} had {sorted(lost)} standing and then held it"
        return None

    def final(s):
        # Final by nature: agreement and completeness hold once every message is delivered.
        nodes = s[0]
        for n, ns in zip(NODES, nodes):
            if not {"a2", "b2"} <= ns[0]:
                return f"KEEP-BOTH: {n} does not hold both branches"
        views = [fork_view(ns, k, m) for ns in nodes]
        if views[0] != views[1]:
            return "CONVERGENCE: " + " / ".join(f"{n} accepts {sorted(a)}" for n, (a, f) in zip(NODES, views))
        if decide and views[0][0] != {"e1", "a2", "b2", "c1"}:
            return f"REMOVAL: at rest holders accept {sorted(views[0][0])}"
        return None

    def canon(s):
        # Symmetry reduction: voters are interchangeable, so they are renamed in an order fixed by their own
        # state. Every check counts voters and never names one, so this is sound; traces show the new names.
        nodes, sigs, ro, w = s
        order = sorted(range(k), key=lambda i: (tuple(sorted(sigs[i][0])), tuple(sorted(sigs[i][1])),
                                                tuple(sorted(r for d, r in nodes[0][1] if d == D[i])),
                                                tuple(sorted(r for d, r in nodes[1][1] if d == D[i]))))
        ren = {D[old]: D[new] for new, old in enumerate(order)}

        def rr(x):
            return None if x is None else frozenset((ren.get(d, d), r) for d, r in x)
        nn = tuple((h, rr(rc), rm, rr(af)) for h, rc, rm, af in nodes)
        return (nn, tuple(sigs[old] for old in order) + sigs[k:], ro, w)

    def succ_c(s):
        return [(lab, canon(t)) for lab, t in succ(s)]

    init = (((frozenset({"e1", "a2", "a3"} if a3 else {"e1", "a2"}), frozenset(), False, None),
             (frozenset({"e1", "b2"}), frozenset(), False, None)),
            tuple((frozenset(), frozenset()) for _ in SIG), False, False)
    return canon(init), succ_c, inv, final, step, None


# =============================================================================
# founding: ids derived from the founding entry
# Case: second founding.
# =============================================================================
FOUNDINGS = {
    "fO": ("owner", "acme", "D1", None),
    "fS": ("owner", "acme", "S1", None),
    "pO": ("project", "show", None, "fO"),
    "pS": ("project", "show", None, "fS"),
}
# Literal ids the intended rule must give: four distinct ids.
# Mutations:
#   claimed-id      an id is the claimed kind and name
#   owner-by-name   a project finds its owner by the owner's claimed name, not its founding


def found_id(f, m):
    kind, name, _, _ = FOUNDINGS[f]
    return f"{kind}:{name}" if m == "claimed-id" else f"h({f})"


def found_view(arrived, m):
    ids = {}
    for f in arrived:
        ids.setdefault(found_id(f, m), f)
    out = {}
    for i, f in ids.items():
        if FOUNDINGS[f][0] == "owner":
            out[i] = FOUNDINGS[f][2]
    for i, f in ids.items():
        kind, _, _, owner = FOUNDINGS[f]
        if kind == "project":
            if m == "owner-by-name":
                cands = [x for x in arrived if FOUNDINGS[x][0] == "owner"]
                out[i] = FOUNDINGS[cands[0]][2] if cands else "?"
            else:
                out[i] = out.get(found_id(owner, m), "?")
    return out


def found_model(m):
    nodes = ("N1", "N2", "N3")
    want = {"h(fO)": "D1", "h(pO)": "D1", "h(fS)": "S1", "h(pS)": "S1"}

    def succ(s):
        out = []
        for f in sorted({f for h in s for f in h}):
            for k, n in enumerate(nodes):
                if f not in s[k]:
                    out.append((f"deliver {f} -> {n}", replace(s, k, s[k] + (f,))))
        return out

    def inv(s):
        views = [found_view(h, m) for h in s]
        for n, h, v in zip(nodes, s, views):
            for i, d in v.items():
                if d != "?" and want.get(i) != d:
                    return f"STRANGER: {n} takes {d} as designated for {i}"
        for i, j in itertools.combinations(range(3), 2):
            if set(s[i]) == set(s[j]) and views[i] != views[j]:
                return f"ORDER-DEPENDENT: {nodes[i]} and {nodes[j]} hold the same foundings and disagree"
        return None

    def final(s):
        for n, h in zip(nodes, s):
            if found_view(h, m) != want:
                return f"EXPECTED-VIEW: {n} ends on {found_view(h, m)}"
        return None

    return (("fO", "pO"), ("fS", "pS"), ()), succ, inv, final, None, None


# =============================================================================
# verify: the receiver's check of a strict proof (combinatorial, every subset)
# Cases: designated-node change, minority strict write.
# =============================================================================
# List 1 has four voters so that exactly half is a distinct case.
LISTS = {1: frozenset("ABCD"), 2: frozenset("CDEFG"), 3: frozenset("FGH")}
# Literal oracle: the minimal signer sets that are a majority of each list.
MIN_MAJ = {1: ["ABC", "ABD", "ACD", "BCD"],
           2: ["CDE", "CDF", "CDG", "CEF", "CEG", "CFG", "DEF", "DEG", "DFG", "EFG"],
           3: ["FG", "FH", "GH"]}
# Literal oracle for the walk: (changes held, in order) -> list version the receiver ends on.
WALK_WANT = {(1, 2): 3, (2, 1): 3, (2,): 1, (1,): 2, (): 1}
# Mutations:
#   half-counts      exactly half a list counts as a majority
#   new-only         a change needs only the new list's majority
#   old-only         a change needs only the old list's majority
#   any-two          any two listed signers suffice
#   one-designated   one designated signer suffices for a strict write
#   skip-walk        a receiver applies a change whose base version it does not hold
#   reverify-current an old-list strict entry is checked against the receiver's current list
#   double-step      an accepted change raises the list version by two


def maj(signers, L, m):
    voters = LISTS[L]
    c = len(signers & voters)
    return c * 2 >= len(voters) if m == "half-counts" else c * 2 > len(voters)


def verify_change(signers, frm, m):
    if m == "new-only":
        return maj(signers, frm + 1, m)
    if m == "old-only":
        return maj(signers, frm, m)
    if m == "any-two":
        return len(signers & (LISTS[frm] | LISTS[frm + 1])) >= 2
    return maj(signers, frm, m) and maj(signers, frm + 1, m)


def verify_strict(signers, listver, have, m):
    L = have if m == "reverify-current" else listver
    if m == "any-two":
        return len(signers & LISTS[L]) >= 2
    if m == "one-designated":
        return bool(signers & LISTS[L])
    return maj(signers, L, m)


def verify_walk(order, m):
    have, pending = 1, list(order)
    progressed = True
    while progressed:
        progressed = False
        for frm in list(pending):
            if frm == have or (m == "skip-walk" and frm > have):
                have = frm + (2 if m == "double-step" else 1)
                pending.remove(frm)
                progressed = True
    return have


def o_majority(signers, L):
    return any(set(x) <= signers for x in MIN_MAJ[L])


def verify_check(m):
    n = 0
    everyone = sorted(set().union(*LISTS.values()))
    for r in range(len(everyone) + 1):
        for s in itertools.combinations(everyone, r):
            s = frozenset(s)
            n += 1
            for frm in (1, 2):
                want = o_majority(s, frm) and o_majority(s, frm + 1)
                if verify_change(s, frm, m) != want:
                    return n, (f"CHANGE: change {frm}->{frm + 1} signed by {''.join(sorted(s))} "
                               f"accepted={not want}, expected {want}"), []
            for L in (1, 2, 3):
                want = o_majority(s, L)
                for have in (L, 3):
                    if verify_strict(s, L, have, m) != want:
                        return n, (f"MINORITY: strict entry under list {L} signed by {''.join(sorted(s))} "
                                   f"at a receiver on list {have} accepted={not want}, expected {want}"), []
    for order, want in WALK_WANT.items():
        n += 1
        if verify_walk(order, m) != want:
            return n, f"WALK: changes {order} end on list {verify_walk(order, m)}, expected {want}", []
    return n, None, None


# =============================================================================
# handover: honest voters signing one at a time, change of the designated list
# Cases: three-voter handover, designated-node change (safety).
# =============================================================================
# One strict record with versions 1 and 2. List 1 = A,B,C and list 2 = B,C,D.
# Every signature is its own step. A voter signs (rv, value) under list L when
# it is on L, knows the commit of rv - 1, and has signed no other value at rv.
# Under list 1 the proposal is x; it may sign only while it has not signed the
# change (rule 3). Under list 2 it must hold the committed change, and the
# proposal is the value the change carries for rv, else y (rule 2). Each voter
# signs the change on its own; its signature carries its own votes. The change
# commits when a majority of each list has signed it; the votes it carries are
# those of the old-list voters that had signed by then. A version commits when
# a majority of a list in force signed it. A list-1 proof still verifies after
# the change.
# Mutations:
#   carry-committed  the change carries only the commits its signers knew (verifier D)
#   no-carry         list-2 voters ignore what the change carries
#   no-freeze        a voter that signed the change goes on signing under list 1
#   change-new-only  the change commits on a majority of the new list alone
# Not mutations here, because this model shows they are not needed for SPLIT
# (measured): a change committed on the old majority alone, and a voter signing
# a second value at one version. The first is caught by the verify model, where
# the receiver refuses it. The second cannot split because each list offers one
# value per version and rules 2 and 3 already hold.
# Alternative, reported: freeze-on-learn also freezes voters that only learned the change.
HV = "ABCD"
HL = {1: frozenset("ABC"), 2: frozenset("BCD")}


def handover_model(m):
    idx = {v: i for i, v in enumerate(HV)}

    # voter: (votes frozenset (rv, val, L), known commits frozenset (rv, val), change signature or None, learned)
    # global: (voters, change carried set or None)
    def commits(voters, change):
        out = set()
        for L in (1, 2):
            if L == 2 and change is None:
                continue
            tally = {}
            for v in HL[L]:
                for rv, val, LL in voters[idx[v]][0]:
                    if LL == L:
                        tally.setdefault((rv, val), set()).add(v)
            for (rv, val), S in tally.items():
                if len(S) * 2 > len(HL[L]):
                    out.add((rv, val, L, frozenset(S)))
        return out

    def known_rv(vs):
        return max((rv for rv, _ in vs[1]), default=0)

    def succ(s):
        voters, change = s
        out = []
        for i, v in enumerate(HV):
            votes, known, sig, learned = voters[i]
            for L in (1, 2):
                if v not in HL[L]:
                    continue
                if L == 1 and sig is not None and m != "no-freeze":
                    continue
                if L == 1 and m == "freeze-on-learn" and learned:
                    continue
                if L == 2 and not learned:
                    continue
                for rv in (1, 2):
                    if known_rv(voters[i]) != rv - 1:
                        continue
                    if L == 1:
                        val = f"x{rv}"
                    else:
                        carried = {x for r, x in change if r == rv} if m != "no-carry" else set()
                        val = min(carried) if carried else f"y{rv}"
                    if (rv, val, L) in votes:
                        continue
                    if m != "two-values" and any(r == rv and x != val for r, x, _ in votes):
                        continue
                    nv = replace(voters, i, (votes | {(rv, val, L)}, known, sig, learned))
                    out.append((f"{v} signs v{rv}={val} under list {L}", (nv, change)))
            if sig is None and v in HL[1] | HL[2]:
                snap = known if m == "carry-committed" else frozenset((r, x) for r, x, _ in votes)
                nv = replace(voters, i, (votes, known, snap, learned))
                nc = change
                if change is None:
                    old = [w for w in HL[1] if nv[idx[w]][2] is not None]
                    new = [w for w in HL[2] if nv[idx[w]][2] is not None]
                    ok_old, ok_new = len(old) * 2 > len(HL[1]), len(new) * 2 > len(HL[2])
                    if m == "change-new-only":
                        ok_old = True
                    if m == "change-old-only":
                        ok_new = True
                    if ok_old and ok_new:
                        nc = frozenset().union(*(nv[idx[w]][2] for w in old)) if old else frozenset()
                out.append((f"{v} signs the change to list 2 carrying {sorted(snap)}"
                            + (" (change commits)" if nc != change else ""), (nv, nc)))
            if change is not None and not learned:
                out.append((f"{v} learns the committed change", (replace(voters, i, (votes, known, sig, True)), change)))
        for rv, val, L, S in sorted(commits(voters, change), key=str):
            for i, v in enumerate(HV):
                votes, known, sig, learned = voters[i]
                if (rv, val) not in known and known_rv(voters[i]) == rv - 1:
                    out.append((f"{v} learns v{rv}={val}", (replace(voters, i, (votes, known | {(rv, val)}, sig,
                                                                                 learned)), change)))
        return out

    def inv(s):
        seen = {}
        for rv, val, L, S in commits(*s):
            if seen.setdefault(rv, (val, L, S))[0] != val:
                a = seen[rv]
                return (f"SPLIT: record version {rv} has {a[0]} under list {a[1]} signed {''.join(sorted(a[2]))} "
                        f"and {val} under list {L} signed {''.join(sorted(S))}; both proofs verify")
        return None

    def post(states):
        # The handover must be live: some run commits version 2 under list 2.
        if not any(rv == 2 and L == 2 for st in states for rv, _, L, _ in commits(*st)):
            return "NO-PROGRESS: no run commits version 2 under list 2"
        return None

    init = (tuple((frozenset(), frozenset(), None, False) for _ in HV), None)
    return init, succ, inv, None, None, post


# =============================================================================
# claims: generations, fencing, strict acceptance of results
# Cases: competing workers, stale completion, two separate groups, minority
# strict write (at the destination), dead writer (generation survives restart).
# =============================================================================
# Voters V1..V3 hold a durable promise p (highest generation promised), the
# claims they promised, and a result vote. Worker W1 tries generation 1; W2
# tries 1 and 2 (it may think W1 expired at any moment). A claim (w, g)
# commits when a majority promised it. A worker that holds any promise may
# send its effect; the effect carries the promises it held. The destination
# applies an effect only if those promises are a majority and its generation
# is not below the highest it applied. A voter accepts a result for (w, g)
# when the claim committed, it has accepted no result, and its promise equals
# g. A voter that accepted a result promises no later generation (rule 1). A
# result stands with a majority. Each voter may restart once; its state is
# durable.
C_VOTERS = ("V1", "V2", "V3")
C_TRIES = (("W1", 1), ("W2", 1), ("W2", 2))
C_GROUP = {"W1": ("V1",), "W2": ("V2", "V3")}
C_RESULTS_WANT = {("W1", 1), ("W2", 1), ("W2", 2)}   # literal: each claim's result can stand
# Mutations:
#   separate-records     a voter that accepted a result still promises later generations (finding 1)
#   group-local          a claim commits on its near group's promises alone
#   no-fence             the destination applies an effect below the highest generation it applied
#   once-valid           a voter accepts a result for any generation it ever promised
#   dest-no-proof        the destination applies an effect without checking its promises (verifier F)
#   dest-one-signature   the destination accepts one promise as proof
#   volatile-generation  a restart forgets the voter's promise
#   no-result            voters never accept a result (verifier F: nothing required a result to stand)


def claims_model(m):
    def committed(voters, w, g):
        votes = frozenset(v for v, vs in zip(C_VOTERS, voters) if (w, g) in vs[1])
        if m == "group-local":
            return set(C_GROUP[w]) <= votes
        return len(votes) * 2 > len(C_VOTERS)

    def succ(s):
        voters, net, dest, results, sent, restarts, history = s
        out = []
        for w, g in C_TRIES:
            for i, v in enumerate(C_VOTERS):
                p, pr, rv = voters[i]
                if g > p and (w, g) not in pr and (rv is None or m == "separate-records"):
                    nv = replace(voters, i, (g, pr | {(w, g)}, rv))
                    nh = history | {(w, g)} if committed(nv, w, g) else history
                    out.append((f"{v} promises {w} generation {g}", (nv, net, dest, results, sent, restarts, nh)))
            held = frozenset(v for v, vs in zip(C_VOTERS, voters) if (w, g) in vs[1])
            if held and (w, g) not in sent:
                out.append((f"{w} sends its effect g{g} with promises {sorted(held)}",
                            (voters, net | {(w, g, held)}, dest, results, sent | {(w, g)}, restarts, history)))
            if (w, g) in history and m != "no-result":
                for i, v in enumerate(C_VOTERS):
                    p, pr, rv = voters[i]
                    if rv is None and (p == g if m != "once-valid" else (w, g) in pr):
                        nv = replace(voters, i, (p, pr, (w, g)))
                        nres = results
                        if sum(x[2] == (w, g) for x in nv) * 2 > len(C_VOTERS):
                            nres = results | {((w, g), frozenset(history))}
                        out.append((f"{v} accepts {w}'s result for generation {g}",
                                    (nv, net, dest, nres, sent, restarts, history)))
        for w, g, held in sorted(net, key=str):
            fence, applied = dest
            if m == "dest-no-proof":
                proof = True
            elif m == "dest-one-signature":
                proof = len(held) >= 1
            else:
                proof = len(held) * 2 > len(C_VOTERS)
            if proof and (g >= fence or m == "no-fence"):
                nd = (max(fence, g), applied + ((w, g),))
            else:
                nd = dest
            out.append((f"destination receives {w}'s effect g{g}" + ("" if nd != dest else " and refuses it"),
                        (voters, net - {(w, g, held)}, nd, results, sent, restarts, history)))
        if restarts == 0:
            for i, v in enumerate(C_VOTERS):
                p, pr, rv = voters[i]
                nvs = (0, frozenset(), None) if m == "volatile-generation" else voters[i]
                out.append((f"{v} restarts" + (" and forgets its generation" if nvs != voters[i] else ""),
                            (replace(voters, i, nvs), net, dest, results, sent, 1, history)))
        return out

    def inv(s):
        voters, net, dest, results, sent, restarts, history = s
        gens = {}
        for w, g in history:
            if gens.setdefault(g, w) != w:
                return f"TWO-HOLDERS: generation {g} committed for both {gens[g]} and {w}"
        _, applied = dest
        last = 0
        for w, g in applied:
            if (w, g) not in history:
                return f"MINORITY: destination applied {w}'s effect g{g} without a majority claim"
            if g < last:
                return f"STALE-EFFECT: destination applied g{g} after g{last}"
            last = g
        if len({r for r, _ in results}) > 1:
            return f"TWO-RESULTS: {sorted(r for r, _ in results)} both stand"
        for (w, g), hist in results:
            newer = [x for x in hist if x[1] > g]
            if newer:
                return f"STALE-COMPLETION: {w}'s result for g{g} stands after {newer} committed"
        return None

    def post(states):
        got = {r for st in states for r, _ in st[3]}
        if got != C_RESULTS_WANT:
            return f"RESULT-STANDS: reachable standing results {sorted(got)}, expected {sorted(C_RESULTS_WANT)}"
        return None

    init = (tuple((0, frozenset(), None) for _ in C_VOTERS), frozenset(), (0, ()), frozenset(),
            frozenset(), 0, frozenset())
    return init, succ, inv, None, None, post


# =============================================================================
# registry
# =============================================================================
MERGE_MUT = ("height-wins", "arrival-lww", "show-replaced", "show-pending", "no-collision")
FORK_MUT = ("first-seen", "receipt-before-report", "one-receipt", "half-counts", "accept-both", "new-key-early",
            "old-key-after-fork", "no-freeze", "dishonest-receipt", "removal-ignored", "removal-one-branch",
            "count-non-voter")
FOUND_MUT = ("claimed-id", "owner-by-name")
VERIFY_MUT = ("half-counts", "new-only", "old-only", "any-two", "one-designated", "skip-walk", "reverify-current",
              "double-step")
HAND_MUT = ("carry-committed", "no-carry", "no-freeze", "change-new-only")
CLAIMS_MUT = ("separate-records", "group-local", "no-fence", "once-valid", "dest-no-proof", "dest-one-signature",
              "volatile-generation", "no-result")
# (voters, owner decides, receipt-only signer, a3 present, run mutations). Bounds were chosen by state count
# (measured): three voters with a3 is 0.4M states and 40 s, so it runs the intended rules only; four voters
# with a3 did not finish in two minutes; two voters, a signer and a3 is 1.2M states and 112 s.
FORK_SCEN = ((1, True, False, True, True), (2, True, False, True, True), (1, False, False, True, True),
             (2, False, False, True, True), (3, False, False, True, False), (3, False, False, False, True),
             (4, False, False, False, True), (4, True, False, False, True), (2, False, True, False, True))


def runs():
    """(model, scenario, rules, kind, thunk). kind: intended, mutation, alternative-pass, alternative-fail."""
    R = []
    for case in MERGE_CASES:
        for m in ("intended",) + MERGE_MUT:
            R.append(("merge", case, m, "intended" if m == "intended" else "mutation",
                      lambda case=case, m=m: bfs(*merge_model(case, m))))
    for k, decide, signer, a3, muts in FORK_SCEN:
        sc = (f"fork {k} voters" + (" +signer" if signer else "") + ("" if a3 else " no-a3")
              + ("" if decide else " undecided"))
        for m in ("intended",) + (FORK_MUT if muts else ()):
            R.append(("fork", sc, m, "intended" if m == "intended" else "mutation",
                      lambda k=k, decide=decide, m=m, signer=signer, a3=a3: bfs(*fork_model(k, decide, m, signer, a3))))
        R.append(("fork", sc, "alt-hold-both", "alternative", lambda k=k, decide=decide, signer=signer, a3=a3:
                  bfs(*fork_model(k, decide, "alt-hold-both", signer, a3))))
    for m in ("intended",) + FOUND_MUT:
        R.append(("founding", "second founding", m, "intended" if m == "intended" else "mutation",
                  lambda m=m: bfs(*found_model(m))))
    for m in ("intended",) + VERIFY_MUT:
        R.append(("verify", "designated-node change, minority write", m, "intended" if m == "intended" else "mutation",
                  lambda m=m: verify_check(m)))
    for m in ("intended",) + HAND_MUT:
        R.append(("handover", "three-voter handover", m, "intended" if m == "intended" else "mutation",
                  lambda m=m: bfs(*handover_model(m))))
    R.append(("handover", "three-voter handover", "freeze-on-learn", "alternative",
              lambda: bfs(*handover_model("freeze-on-learn"))))
    for m in ("intended",) + CLAIMS_MUT:
        R.append(("claims", "workers, stale completion, groups, restart", m,
                  "intended" if m == "intended" else "mutation", lambda m=m: bfs(*claims_model(m))))
    return R


def main():
    only = [a for a in sys.argv[1:] if not a.startswith("-")]
    t0 = time.time()
    ok = True
    caught = {}     # (model, mutation) -> list of (scenario, tag)
    times = {}
    alts = []
    for model, case, rules, kind, run in runs():
        if only and model not in only:
            continue
        t = time.time()
        n, msg, trace = run()
        dt = time.time() - t
        times[model] = times.get(model, 0) + dt
        status = "pass" if msg is None else "FAIL"
        note = ""
        if kind == "intended" and msg:
            ok = False
            note = "   <-- INTENDED RULE FAILS"
        if kind == "mutation":
            caught.setdefault((model, rules), []).append((case, tag(msg)))
        if kind == "alternative":
            alts.append((model, case, rules, tag(msg) or "passes"))
        print(f"{model:9} {case[:42]:42} {rules:22} states={n:8} {dt:6.1f}s {status}{note}")
        if msg and (VERBOSE or kind == "intended"):
            print(f"      {msg}")
            for a in trace:
                print(f"        {a}")
    print("\nMutation table (a mutation is caught if any scenario's check fails on it)")
    print(f"{'model':9} {'mutation':22} {'caught by':40} {'scenarios caught'}")
    survived = []
    for (model, mut), res in caught.items():
        tags = sorted({t for _, t in res if t})
        hit = sum(1 for _, t in res if t)
        if not tags:
            survived.append((model, mut))
        print(f"{model:9} {mut:22} {', '.join(tags) or 'NOTHING -- SURVIVED':40} {hit}/{len(res)}")
    if alts:
        print("\nAlternatives (reported, not gated)")
        for model, case, rules, res in alts:
            print(f"{model:9} {case[:42]:42} {rules:16} {res}")
    print("\nRun time per model: " + ", ".join(f"{k} {v:.1f}s" for k, v in times.items()))
    nm = len(caught)
    print(f"Mutations: {nm - len(survived)} of {nm} caught.")
    if survived:
        ok = False
        print("!!! MUTATIONS SURVIVED: " + ", ".join(f"{a}/{b}" for a, b in survived))
    print(f"\n{'PASS' if ok else 'FAIL'}   runtime {time.time() - t0:.1f}s")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
