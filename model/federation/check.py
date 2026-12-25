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
Exit status 0 iff every intended run passes, every mutation is caught, every
finding ends as stated, and every check in a model ended at least one run.
"""
import functools
import inspect
import itertools
import re
import resource
import sys
import time
from collections import deque

VERBOSE = "-v" in sys.argv
FILTER = next((a[9:] for a in sys.argv if a.startswith("--filter=")), "")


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


def split_rules(m):
    """'name~CHECK' runs the rule set `name` with the named check off, to show what the others see."""
    name, *off = m.split("~")
    return name, frozenset(off)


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
#   shown-lowest    the shown value is the lowest head
#   show-pending    an entry whose predecessor has not arrived is shown
#   no-collision    concurrent heads are shown without reporting a collision
#   collision-all   the collision names every accepted entry of the field, replaced ones too
#   accept-on-held-pred  an entry is accepted when its predecessor is held, though that one is pending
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
    "chain with a missing root": (
        {"N11": ("x", "a", (), 1), "N12": ("x", "b", ("N11",), 2), "N13": ("x", "c", ("N12",), 3)},
        {"N1": ("N12", "N13"), "N2": (), "N3": ("N11",)},
        {"x": ("N13", frozenset())}),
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
            if e not in acc and (m == "show-pending" or all(p in (held if m == "accept-on-held-pred" else acc)
                                                              for p in E[e][2])):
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
            shown = (min if m == "shown-lowest" else max)(heads, key=lambda e: (E[e][3], e))
        named = es if m == "collision-all" else heads
        coll = frozenset(named) if len(named) > 1 and m != "no-collision" else frozenset()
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
# from a majority of the voters cover it.
# =============================================================================
# Key k1 of node W: e1 (seq 1) everywhere, then a2, a3 on one branch and b2 on
# the other. Voters D1..Dk start with e1 only. Each signs a receipt for the
# head of its k1 chain while it has not seen the fork. When the owner decides,
# the removal is a strict record with one fixed content: the last accepted
# entry of each branch (its cut) and the new key k2. The owner may offer any
# cut, one without b2 or with no entry at all included, because a key can be
# lost with no fork in sight. A cut covers the entries it names and those
# before them. A voter signs one cut for the key. It signs only a cut that
# names entries it holds and that covers every entry it receipted. From then
# on it signs no receipt for the key. Rounds are not modeled here, see the
# rounds model for the vote on the cut. A holder acts once a voter majority
# signed the same cut. Acting freezes the key whether or not the
# holder has seen a fork: old-key entries stand only if the cut covers them,
# and the new key's entry stands. W writes c1 under k2 at N1. The model has
# no node ids.
# Two holders: N1 starts with the a branch and N2 with b2. One holder: N1
# starts with e1 and every entry reaches it in any chain order. That checks
# every per-holder property at voter counts two holders cannot reach.
FORK_E = {"e1": ("k1", 1, None), "a2": ("k1", 2, "e1"), "a3": ("k1", 3, "a2"),
          "b2": ("k1", 2, "e1"), "c1": ("k2", 1, None)}
# Coverage used by the rule: a receipt for r covers these post-fork entries.
COVER = {"a2": {"a2"}, "a3": {"a2", "a3"}, "b2": {"b2"}}
BRANCH = {"a2": "a", "a3": "a", "b2": "b"}
CUTS = tuple(a + b for a in ((), ("a2",), ("a3",)) for b in ((), ("b2",)))


def covered(cut):
    return set().union(*(COVER[h] for h in cut))


# Literal oracle tables, written apart from the rule.
O_COVERS = {("a2", "a2"), ("a3", "a2"), ("a3", "a3"), ("b2", "b2")}     # (receipt, entry it covers)
O_MAJ = {1: 1, 2: 2, 3: 2, 4: 3}                                        # voters -> smallest majority
O_CUT = {(): set(), ("a2",): {"a2"}, ("a3",): {"a2", "a3"}, ("b2",): {"b2"},          # cut -> entries that stand
         ("a2", "b2"): {"a2", "b2"}, ("a3", "b2"): {"a2", "a3", "b2"}}
# Mutations:
#   first-seen            the second branch to arrive is dropped
#   receipt-before-report a receipt counts only if held when the fork was first seen
#   one-receipt           one voter's receipt is enough
#   half-counts           receipts from exactly half the voters are enough
#   accept-both           both branches stand with no receipt and no removal (verifier A, line 235)
#   new-key-early         the new key's entry is accepted before the removal arrives (verifier A, line 232)
#   old-key-after-fork    a post-fork entry under the old key stands without receipts
#   no-freeze             a node holding both branches does not report the key frozen
#   dishonest-receipt     a voter signs receipts after it has seen the fork
#   removal-ignored       the removal does not make the named entries stand
#   removal-one-branch    the removal is applied to one branch only
#   count-non-voter       a receipt from a signer that does not vote counts toward a fork
#   removal-non-voter     a removal signature from a signer that does not vote counts
#   removal-minority      a holder acts on removal signatures from one voter
#   removal-needs-both    a holder freezes on the removal only when it holds both branches
#   removal-below-receipt a voter signs a cut that does not cover an entry it receipted
#   receipt-after-cut     a voter that signed a cut goes on signing receipts
#   two-cuts              a voter signs a second cut for the key
#   cut-unheld            a voter signs a cut that names an entry it does not hold
#   removal-fork-only     a voter signs a removal only after it has seen both branches
#   refuse-empty-cut      a voter refuses a cut that names no entry
# Alternative, reported and not a mutation:
#   alt-hold-both         the verifier's proposal: one receipt suffices unless receipts cover two branches
# Findings:
#   receipt-under-cut     a voter that signed a cut receipts the entries the cut covers
#   receipt-same-branch   a voter that has seen the fork goes on receipting the branch it already receipted


@functools.lru_cache(maxsize=None)
def fork_view(ns, k, m):
    held, receipts, removal, at_fork = ns
    seqs = {}
    for e in held:
        seqs.setdefault(FORK_E[e][:2], set()).add(e)
    fork_at = min((n for (kk, n), es in seqs.items() if kk == "k1" and len(es) > 1), default=None)
    m, _ = split_rules(m)
    signed = [c for d, c in removal if d.startswith("D") or m == "removal-non-voter"]
    cut = next((c for c in CUTS if signed.count(c) * 2 > k or (m == "removal-minority" and c in signed)), None)
    acting = cut is not None
    names = covered(cut or ())
    frozen = (fork_at is not None or (acting and m != "removal-needs-both")) and m != "no-freeze"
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
            if acting or m == "new-key-early":
                acc.add(e)
            continue
        if not frozen or n < (fork_at or 2):
            acc.add(e)
            continue
        if acting and m != "removal-ignored":
            if e in names and not (m == "removal-one-branch" and e == "b2"):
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


def fork_model(k, decide, rules, signer=False, ENTRIES=("a2", "a3", "b2"), holders=2):
    fork_view.cache_clear()
    m, off = split_rules(rules)
    D = tuple(f"D{i + 1}" for i in range(k))          # voters; every voter signs receipts
    S = ("S1",) if signer else ()                      # a receipt signer that does not vote
    SIG = D + S
    NODES = ("N1", "N2")[:holders]                     # the holders whose views are checked
    OFFERED = [c for c in CUTS if set(c) <= set(ENTRIES)]
    # A signer's state is (post-fork entries seen, receipts signed, cut it signed or None). It sees entries
    # from the network in chain order and signs a receipt for its chain head while it has not seen the fork.
    # Signers' own views are not checked here.

    def has_fork(held):
        return {"a2", "b2"} <= held

    def o_acting(ns):
        return o_cut(ns) is not None

    def o_cut(ns):
        for c in O_CUT:
            if len({d for d, x in ns[2] if x == c and d in D}) >= O_MAJ[k]:
                return c
        return None

    def with_entry(ns, e):
        held, receipts, removal, at_fork = ns
        if m == "first-seen" and any(FORK_E[x][:2] == FORK_E[e][:2] for x in held):
            return ns
        held2 = held | {e}
        if m == "receipt-before-report" and at_fork is None and has_fork(held2):
            at_fork = receipts
        return (held2, receipts, removal, at_fork)

    def succ(s):
        nodes, sigs, _, w_wrote = s
        out = []
        if holders == 1:
            for e in ENTRIES:
                if e not in nodes[0][0] and FORK_E[e][2] in nodes[0][0]:
                    nb = with_entry(nodes[0], e)
                    if nb != nodes[0]:
                        out.append((f"{e} reaches N1", ((nb,), sigs, None, w_wrote)))
        for i, a in enumerate(NODES if holders == 2 else ()):
            j = 1 - i
            held, rc, rm, af = nodes[j]
            for e in sorted(e for e in nodes[i][0] - held if FORK_E[e][2] in held or FORK_E[e][2] is None):
                nb = with_entry(nodes[j], e)
                if nb != nodes[j]:
                    out.append((f"{a} sends {e} to {NODES[j]}", ((replace(nodes, j, nb)), sigs, None, w_wrote)))
            if not nodes[i][2] <= rm:
                out.append((f"{a} sends its removal signatures to {NODES[j]}",
                            (replace(nodes, j, (held, rc, rm | nodes[i][2], af)), sigs, None, w_wrote)))
        for x, d in enumerate(SIG):
            seen, rcpt, rsig = sigs[x]
            for e in ENTRIES:
                if e not in seen and FORK_E[e][2] in seen | {"e1"}:
                    out.append((f"{d} sees {e}", (nodes, replace(sigs, x, (seen | {e}, rcpt, rsig)), None, w_wrote)))
            heads = [e for e in seen if not any(FORK_E[y][2] == e for y in seen)]
            if m == "dishonest-receipt":
                cands = seen
            elif has_fork(seen):
                cands = ([h for h in heads if BRANCH[h] in {BRANCH[r] for r in rcpt}]
                         if m == "receipt-same-branch" else [])
            else:
                cands = heads
            for h in sorted(cands):
                if not (rsig is None or m == "receipt-after-cut" or (m == "receipt-under-cut" and h in covered(rsig))):
                    continue
                if h not in rcpt:
                    out.append((f"{d} signs receipt for {h}", (nodes, replace(sigs, x, (seen, rcpt | {h}, rsig)),
                                                               None, w_wrote)))
            for r in sorted(rcpt):
                for j, b in enumerate(NODES):
                    held, rc, rm, af = nodes[j]
                    if (d, r) not in rc and not o_acting(nodes[j]):   # receipts no longer matter once it acts
                        out.append((f"{d} publishes receipt for {r} to {b}",
                                    (replace(nodes, j, (held, rc | {(d, r)}, rm, af)), sigs, None, w_wrote)))
            if decide and (rsig is None or m == "two-cuts") and (has_fork(seen) or m != "removal-fork-only"):
                for c in OFFERED[m == "refuse-empty-cut":]:
                    if ((seen >= set(c) or m == "cut-unheld") and c != rsig
                            and (rcpt <= covered(c) or m == "removal-below-receipt")):
                        out.append((f"{d} signs the removal with the cut {'+'.join(c) or 'e1'}",
                                    (nodes, replace(sigs, x, (seen, rcpt, c)), None, w_wrote)))
            if rsig is not None:
                for j, b in enumerate(NODES):
                    held, rc, rm, af = nodes[j]
                    if (d, rsig) not in rm:
                        out.append((f"{d} sends its removal signature to {b}",
                                    (replace(nodes, j, (held, rc, rm | {(d, rsig)}, af)), sigs, None, w_wrote)))
        if nodes[0][2] and not w_wrote:
            out.append(("W writes c1 under k2 at N1",
                        (replace(nodes, 0, with_entry(nodes[0], "c1")), sigs, None, True)))
        return out

    def o_signers(ns, e):
        held, receipts, _, _ = ns
        return {d for d, r in receipts if r in held and (r, e) in O_COVERS and d in D}

    def o_want(ns):
        named = O_CUT[o_cut(ns)]
        return {e for e in ns[0] if e == "e1" or e == "c1" or e in named}

    def seen_fork(ns):
        return has_fork(ns[0]) or o_acting(ns)

    def inv(s):
        nodes, sigs, _, _ = s
        for d, (seen, rcpt, rsig) in zip(SIG, sigs):
            if len({BRANCH[r] for r in rcpt}) > 1:
                return f"RECEIPT: {d} signed receipts on both branches"
        for n, ns in zip(NODES, nodes):
            held, receipts, removal, _ = ns
            acc, frozen = fork_view(ns, k, m)
            if frozen != seen_fork(ns) and "FREEZE" not in off:
                return f"FREEZE: {n} holds both={has_fork(held)}, acting removal={o_acting(ns)}, frozen={frozen}"
            if "c1" in acc and not o_acting(ns):
                return f"NEW-KEY: {n} accepts c1 under k2 before it holds a voter majority's removal"
            if has_fork(held) and not o_acting(ns):
                for e in ("a2", "a3", "b2"):
                    if m.startswith("alt-"):
                        break                            # an alternative rule is judged on rule-neutral checks
                    if e in acc and len(o_signers(ns, e)) < O_MAJ[k] and "HOLD" not in off:
                        return (f"HOLD: {n} lets post-fork {e} stand with receipts from voters "
                                f"{sorted(o_signers(ns, e))} of {k}")
                if {"a2", "b2"} <= acc:
                    return f"AT-MOST-ONE: {n} lets both branches stand before the removal"
            if o_acting(ns):
                for e in sorted(held & {"a2", "a3", "b2"} - acc):
                    if sum(any((r, e) in O_COVERS for r in sigs[x][1]) for x in range(k)) >= O_MAJ[k]:
                        return f"MAJORITY-LOST: {n} acts on the removal and drops {e}, which a voter majority receipted"
                for e in o_cut(ns):
                    if sum(e in sigs[x][0] for x in range(k)) < O_MAJ[k] and "CUT-HELD" not in off:
                        return f"CUT-HELD: {n} acts on a removal that names {e}, which no voter majority holds"
            if o_acting(ns) and acc != o_want(ns):
                return f"REMOVAL: {n} acts on the removal and accepts {sorted(acc)}, expected {sorted(o_want(ns))}"
        return None

    def step(s, t):
        # An entry that stands at a holder that has seen the fork, or acts on the removal, is never held again.
        for n, a, b in zip(NODES, s[0], t[0]):
            if a != b and seen_fork(a) and "FLIP" not in off:
                lost = fork_view(a, k, m)[0] - fork_view(b, k, m)[0]
                if lost:
                    return f"FLIP: {n} had {sorted(lost)} standing and then held it"
        return None

    def final(s):
        # Final by nature: agreement and completeness hold once every message is delivered.
        nodes = s[0]
        for n, ns in zip(NODES, nodes):
            if not set(ENTRIES) <= ns[0]:
                return f"KEEP-BOTH: {n} does not hold every entry of both branches"
        views = [fork_view(ns, k, m) for ns in nodes]
        if len(views) == 2 and views[0] != views[1]:
            return "CONVERGENCE: " + " / ".join(f"{n} accepts {sorted(a)}" for n, (a, f) in zip(NODES, views))
        cuts = [s[1][x][2] for x in range(k)]
        if decide and any(cuts.count(c) >= O_MAJ[k] for c in O_CUT):
            if o_cut(nodes[0]) is None or views[0][0] != O_CUT[o_cut(nodes[0])] | {"e1", "c1"}:
                return f"REMOVAL: at rest holders accept {sorted(views[0][0])}"
        elif decide and len(set(cuts)) < 2:
            return f"REMOVAL: at rest no cut has a majority, though the voters did not split: {cuts}"
        return None

    def post(states):
        # Every cut can take effect: the rule on receipts must not block the removal.
        if decide:
            got = {o_cut(ns) for st in states for ns in st[0]} - {None}
            if got != {c for c, es in O_CUT.items() if es <= set(ENTRIES)}:
                return f"REMOVAL-LIVE: only the cuts {sorted(got)} ever take effect"
        return None

    def canon(s):
        # Symmetry reduction: voters are interchangeable, so they are renamed in an order fixed by their own
        # state. Every check counts voters and never names one, so this is sound; traces show the new names.
        nodes, sigs, ro, w = s
        per = [by_voter(ns) for ns in nodes]
        order = tuple(sorted(range(k), key=lambda i: (sig_key(sigs[i]), [p[i] for p in per])))
        return (tuple(renamed(ns, order) for ns in nodes),
                share(tuple(share(sigs[old]) for old in order) + sigs[k:]), ro, w)

    # The parts of a state repeat far more often than states do, so each is worked out and stored once.
    @functools.lru_cache(maxsize=None)
    def share(x):
        return x

    @functools.lru_cache(maxsize=None)
    def sig_key(sig):
        return tuple(sorted(sig[0])), tuple(sorted(sig[1])), sig[2] is not None, sig[2] or ()

    @functools.lru_cache(maxsize=None)
    def by_voter(ns):
        return [[sorted(r for d, r in part or () if d == v) for part in ns[1:]] for v in D]

    @functools.lru_cache(maxsize=None)
    def renamed(ns, order):
        ren = {D[old]: D[new] for new, old in enumerate(order)}

        def rr(x):
            return None if x is None else frozenset((ren.get(d, d), r) for d, r in x)
        return share((ns[0], rr(ns[1]), rr(ns[2]), rr(ns[3])))

    def succ_c(s):
        return [(lab, canon(t)) for lab, t in succ(s)]

    init = (((frozenset({"e1", *ENTRIES} - {"b2"}), frozenset(), frozenset(), None),
             (frozenset({"e1", "b2"}), frozenset(), frozenset(), None)),
            tuple((frozenset(), frozenset(), None) for _ in SIG), None, False)
    if holders == 1:
        init = (((frozenset({"e1"}), frozenset(), frozenset(), None),),) + init[1:]
    return canon(init), succ_c, inv, final, step, post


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
#   first-name-wins a second founding with a kind and name already seen is ignored
#   owner-unknown   a project never shows its owner's designated node


def found_id(f, m):
    kind, name, _, _ = FOUNDINGS[f]
    return f"{kind}:{name}" if m == "claimed-id" else f"h({f})"


def found_view(arrived, m):
    ids, names = {}, {}
    for f in arrived:
        if names.setdefault(FOUNDINGS[f][:2], f) == f or m != "first-name-wins":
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
                out[i] = out.get(found_id(owner, m), "?") if m != "owner-unknown" else "?"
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
# List 3 has four voters so that exactly half of a new list is a distinct case.
LISTS = {1: frozenset("ABCD"), 2: frozenset("CDEFG"), 3: frozenset("FGHI")}
# Literal oracle: the minimal signer sets that are a majority of each list.
MIN_MAJ = {1: ["ABC", "ABD", "ACD", "BCD"],
           2: ["CDE", "CDF", "CDG", "CEF", "CEG", "CFG", "DEF", "DEG", "DFG", "EFG"],
           3: ["FGH", "FGI", "FHI", "GHI"]}
# Literal oracle for the walk: (changes held, in order) -> list version the receiver ends on.
WALK_WANT = {(1, 2): 3, (2, 1): 3, (2,): 1, (1,): 2, (): 1, (1, 2, 1): 3, (1, 1): 2, (1, 2, 2, 1): 3, (2, 2): 1}
# Mutations:
#   half-counts      exactly half a list counts as a majority
#   new-only         a change needs only the new list's majority
#   old-only         a change needs only the old list's majority
#   any-two          any two listed signers suffice
#   one-designated   one designated signer suffices for a strict write
#   skip-walk        a receiver applies a change whose base version it does not hold
#   reverify-current an old-list strict entry is checked against the receiver's current list
#   skip-when-queued a receiver applies a change one version ahead once two changes wait
#   double-step      an accepted change raises the list version by two
#   replay-rollback  a replayed older change is applied again and sets the version back
#   half-new         a change counts exactly half of the new list as its majority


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
    if m == "half-new":
        return maj(signers, frm, m) and len(signers & LISTS[frm + 1]) * 2 >= len(LISTS[frm + 1])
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
            if (frm == have or (m == "skip-walk" and frm > have) or (m == "replay-rollback" and frm < have)
                    or (m == "skip-when-queued" and len(pending) > 1 and frm == have + 1)):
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
# Cases: three-voter handover, designated-node change (safety), split votes.
# =============================================================================
# One strict record with versions 1..RV. List 1 = A,B,C and list 2 = B,C,D.
# Every signature is its own step. Under list 1 a voter may sign any value of
# vals1 at version 1 (two by default, so two values compete) and of vals2 at
# later versions (one by default, to bound the state count). A voter
# signs at most one value per (record version, list version), and only when it
# knows the commit of rv - 1. A voter that signed the change signs nothing more
# under list 1 (rule 3). Each voter signs the change on its own and its
# signature carries its own votes (rule 2). The change commits when a majority
# of each list has signed; it carries the signer set and the votes of the
# old-list signers at that moment. List 2 exists once the change committed. A
# list-2 voter signs only a value the new-voter rule `pick` allows. When a
# voter learns the change is not a step, because a voter may always wait. With
# `stop`, old voter A may stop for good at any point.
#   any         any carried value, else the free value y (the roadmap's text, read literally)
#   unanimous   the carried value when every carried vote names it; none if they disagree; y if none
#   maj-free    the value a majority of list 1 carried; else y
#   maj-unan    the value a majority of list 1 carried; else unanimous
#   possible    a value "can commit" if its carried votes plus the list-1 voters whose change signature the
#               new voter does not hold make a list-1 majority. If one value can, sign only that one. If
#               two can, sign nothing until another change signature arrives. If none can, sign any value.
#               This is the intended rule. It counts signatures made after the change committed.
#   possible-at-commit  the same, using only the signatures the change committed with
#   possible-either     the same as possible-at-commit, but when two values can commit it signs either
# A version commits when a majority of a list in force signed one value at it.
# Mutations:
#   carry-committed  the change carries only the commits its signers knew (verifier D)
#   no-carry         list-2 voters ignore what the change carries
#   no-freeze        a voter that signed the change goes on signing under list 1
#   change-new-only  the change commits on a majority of the new list alone
#   change-old-only  the change commits on a majority of the old list alone
#   two-values       a voter signs a second value at one version under one list
#   one-per-version  (stuck runs) a voter that voted at a record version never votes at it again, even
#                    under the new list
#   wait-always      a new voter never signs at the last version
HV = "ABCD"
# Literal oracle: the minimal majorities of each list.
H_MIN_MAJ = {"ABC": ("AB", "AC", "BC"), "BCD": ("BC", "BD", "CD")}


def handover_model(rules, pick="possible", vals1=("x", "z"), rvs=(1, 2), change_on=True, stuck=False, hl2="BCD",
                   vals2=("x",), free=("y",), stop=False):
    m, off = split_rules(rules)
    HL = {1: frozenset("ABC"), 2: frozenset(hl2)}
    idx = {v: i for i, v in enumerate(HV)}
    n1 = len(HL[1])

    # voter: (votes frozenset (rv, val, L), known commits frozenset (rv, val), change signature or None, stopped)
    # global: (voters, change) with change None or (signers, carried frozenset (w, rv, val))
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

    def allowed2(voters, change, rv):
        """The values a list-2 voter may sign at rv."""
        anything = {f"{y}{rv}" for y in free}
        if m == "no-carry":
            return anything
        if m == "wait-always" and rv == max(rvs):
            return set()
        at_commit = pick_from(*change, rv, anything)
        if pick != "possible":
            return at_commit
        # A voter that signs the change after it committed is frozen like any other signer, and its signature
        # carries its votes. A new voter may or may not have received such late signatures.
        signers = frozenset(w for w in HV if voters[idx[w]][2] is not None)
        carried = frozenset((w, r, x) for w in HL[1] & signers for r, x in voters[idx[w]][2])
        return at_commit | pick_from(signers, carried, rv, anything)

    def pick_from(signers, carried, rv, anything):
        cv = [x for w, r, x in carried if r == rv]
        vals = set(cv)
        majv = {x for x in vals if cv.count(x) * 2 > n1}
        unanimous = vals if len(vals) == 1 else (set() if vals else anything)
        if pick == "any":
            return vals or anything
        if pick == "unanimous":
            return unanimous
        if pick == "maj-free":
            return majv or anything
        if pick == "maj-unan":
            return majv or unanimous
        unknown = len(HL[1] - signers)
        can = {x for x in (vals1 if rv == 1 else vals2) if (cv.count(x) + unknown) * 2 > n1}
        if len(can) > 1:
            return can if pick == "possible-either" else set()
        return can or anything

    def succ(s):
        voters, change = s
        out = []
        for i, v in enumerate(HV):
            votes, known, sig, stopped = voters[i]
            if stopped:
                continue
            if stop and v == "A":
                out.append((f"{v} stops for good", (replace(voters, i, (votes, known, sig, True)), change)))
            for L in (1, 2):
                if v not in HL[L]:
                    continue
                if L == 1 and sig is not None and m != "no-freeze":
                    continue
                if L == 2 and change is None:
                    continue
                for rv in rvs:
                    if known_rv(voters[i]) != rv - 1:
                        continue
                    for val in sorted((vals1 if rv == 1 else vals2) if L == 1 else allowed2(voters, change, rv)):
                        if (rv, val, L) in votes:
                            continue
                        if m != "two-values" and any(r == rv and (LL == L or m == "one-per-version")
                                                     for r, _, LL in votes):
                            continue
                        nv = replace(voters, i, (votes | {(rv, val, L)}, known, sig, stopped))
                        out.append((f"{v} signs v{rv}={val} under list {L}", (nv, change)))
            if change_on and sig is None and v in HL[1] | HL[2]:
                if m == "carry-committed":
                    snap = known
                else:
                    snap = frozenset((r, x) for r, x, LL in votes if LL == 1)
                nv = replace(voters, i, (votes, known, snap, stopped))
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
                        signers = frozenset(w for w in HV if nv[idx[w]][2] is not None)
                        nc = (signers, frozenset((w, r, x) for w in old for r, x in nv[idx[w]][2]))
                out.append((f"{v} signs the change to list 2 carrying {sorted(snap)}"
                            + (" (change commits)" if nc != change else ""), (nv, nc)))
        for rv, val, L, S in sorted(commits(voters, change), key=str):
            for i, v in enumerate(HV):
                votes, known, sig, stopped = voters[i]
                if not stopped and (rv, val) not in known and known_rv(voters[i]) == rv - 1:
                    out.append((f"{v} learns v{rv}={val}",
                                (replace(voters, i, (votes, known | {(rv, val)}, sig, stopped)), change)))
        return out

    def inv(s):
        voters, change = s
        if change is not None and "CHANGE-PROOF" not in off:
            signers = change[0]
            for L in (1, 2):
                if not any(set(x) <= signers for x in H_MIN_MAJ["ABC" if L == 1 else hl2]):
                    return f"CHANGE-PROOF: change signed by {''.join(sorted(signers))}, no majority of list {L}"
        seen = {}
        for rv, val, L, S in commits(*s):
            if seen.setdefault(rv, (val, L, S))[0] != val:
                a = seen[rv]
                return (f"SPLIT: record version {rv} has {a[0]} under list {a[1]} signed {''.join(sorted(a[2]))} "
                        f"and {val} under list {L} signed {''.join(sorted(S))}; both proofs verify")
        return None

    def post(states):
        if not change_on or stuck:
            return None
        top = max(rvs)
        if not any(rv == top and L == 2 for st in states for rv, _, L, _ in commits(*st)):
            return f"NO-PROGRESS: no run commits version {top} under list 2"
        return None

    def decided(s):
        return any(rv == rvs[0] for rv, _, _, _ in commits(*s))

    init = (tuple((frozenset(), frozenset(), None, False) for _ in HV), None)
    if stuck:
        return init, succ, inv, decided
    return init, succ, inv, None, None, post


def bfs_stuck(init, succ, inv, decided):
    """Explore every state, then report the shortest trace to a state from which no continuation decides."""
    ids = {init: 0}
    order = [init]
    parent = [None]
    rev = [[]]
    i = 0

    def trace_of(k):
        out = []
        while parent[k] is not None:
            k, lab = parent[k]
            out.append(lab)
        return out[::-1]

    while i < len(order):
        s = order[i]
        msg = inv(s)
        if msg:
            return len(order), msg, trace_of(i)
        for lab, t in succ(s):
            j = ids.get(t)
            if j is None:
                j = ids[t] = len(order)
                order.append(t)
                parent.append((i, lab))
                rev.append([])
            rev[j].append(i)
        i += 1
    good = [decided(s) for s in order]
    stack = [k for k, g in enumerate(good) if g]
    while stack:
        k = stack.pop()
        for p in rev[k]:
            if not good[p]:
                good[p] = True
                stack.append(p)
    for k, g in enumerate(good):        # BFS order: the first bad state has the shortest trace
        if not g:
            return len(order), "STUCK: from this state no continuation decides the version", trace_of(k)
    return len(order), None, None


# =============================================================================
# rounds: numbered rounds within one record version (the smallest addition that
# removes a stuck split vote), for a plain value and for the cut of a removal
# =============================================================================
# Three voters, one record version, rounds 1..R. A voter may promise a round,
# after which it signs nothing in a lower one. Voting in a round promises it.
# Every round, the first included, has one proposer and so one value. The
# value is fixed once a majority promised the round: the value of the highest
# earlier round they voted in, and a free choice when none of them voted. One
# voter, any one, may stop for good at any point. A proposer reads the
# promises it holds at one moment. That a round has one proposer is assumed.
# Cuts: the value is the cut of a removal. Voters also sign receipts, each on
# one branch. A promise shows the voter's receipts, and a free choice covers
# every receipt shown. A voter that promised or signed in any round signs no
# more receipts for the key. A voter signs the round's cut even if it does not
# cover its own receipt. Every voter holds every entry, and there is no holder.
# Mutations:
#   round-free          a new round's value is chosen freely, ignoring what a majority saw
#   fix-minority        a round's value is fixed on one voter's promise
#   lowest-vote         the value comes from the lowest earlier round voted in
#   vote-below-promise  a voter signs in a round below the one it promised
#   round-two-values    a round may carry more than one value, as if it had two proposers
#   forget-promise      a voter restarts and keeps its votes but not its promise
#   cut-over-receipts   (cuts) a free choice ignores the receipts shown
#   receipt-in-promise  (cuts) a voter receipts an entry after its promise and before it signs a cut
#   receipt-after-vote  (cuts) a voter receipts an entry that the cut it signed in its highest round covers
# Findings:
#   round1-open         no promises before round 1, and each voter signs any value in it. A later round takes
#                       the one round 1 value that could still have a majority, waits while two could, and
#                       is free when none could. For cuts a voter signs only one that covers its receipts.
#   refuse-own          (cuts) a voter refuses the round's cut when it does not cover its own receipt. Its run
#                       starts after six steps: B receipted a2, A and C promised round 1, its cut names no
#                       entry, C signed it, and A stopped.
RD_V = ("A", "B", "C")
RD_VALS = ("x", "z", "w")
RD_LATE = ((1, frozenset(), None, True), (0, frozenset(), "a2", False), (1, frozenset({(1, ())}), None, False))


def rounds_model(m, cuts=False, R=3, stuck=False, late=False):
    n = len(RD_V)
    vals = CUTS if cuts else RD_VALS

    # voter: (highest round promised, votes frozenset (round, value), newest entry receipted or None, stopped)
    def commits(s):
        tally = {}
        for v, (_, votes, _, _) in zip(RD_V, s[0]):
            for r, x in votes:
                tally.setdefault((r, x), set()).add(v)
        return {(r, x) for (r, x), S in tally.items() if len(S) * 2 > n}

    def covers(x, e):
        return not cuts or e is None or e in covered(x)

    def fixable(voters, r):
        P = [vs for vs in voters if vs[0] >= r and not vs[3]]
        if len(P) * 2 <= n and not (P and m == "fix-minority"):
            return set()
        free = {x for x in vals if m == "cut-over-receipts" or all(covers(x, vs[2]) for vs in P)}
        earlier = [(rr, x) for vs in P for rr, x in vs[1] if rr < r]
        if not earlier or m == "round-free":
            return free
        h = (min if m == "lowest-vote" else max)(rr for rr, _ in earlier)
        at = [x for rr, x in earlier if rr == h]
        if h == 1 and m == "round1-open":
            poss = {x for x in vals if (at.count(x) + n - len(P)) * 2 > n}
            return free if not poss else poss if len(poss) == 1 else set()
        return set(at)

    def succ(s):
        voters, props = s
        out = []
        for i, v in enumerate(RD_V):
            p, votes, rc, stopped = voters[i]
            if stopped:
                continue

            def go(lab, *vs):
                out.append((f"{v} {lab}", (replace(voters, i, vs), props)))
            for r in range(1, R + 1):
                if (r < p and m != "vote-below-promise") or any(rr == r for rr, _ in votes):
                    continue
                if m == "round-two-values" or (m == "round1-open" and r == 1):
                    cands = vals if m == "round1-open" else fixable(voters, r)
                else:
                    cands = props[r - 1]
                for x in sorted(cands):
                    if m in ("round1-open", "refuse-own") and not covers(x, rc):
                        continue
                    go(f"signs {'+'.join(x) or 'e1'} in round {r}", max(p, r), votes | {(r, x)}, rc, False)
            for r in range(p + 1, R + 1):
                go(f"promises round {r}", r, votes, rc, False)
            for e in ("a2", "a3", "b2") if cuts else ():
                if e == rc or (rc is not None and FORK_E[e][2] != rc):       # one branch, in order
                    continue
                now = [x for rr, x in votes if rr == p]
                if (p == 0 or (not now and m == "receipt-in-promise")
                        or (m == "receipt-after-vote" and any(covers(x, e) for x in now))):
                    go(f"signs receipt for {e}", p, votes, e, False)
            if m == "forget-promise" and p > max((rr for rr, _ in votes), default=0):
                go("restarts and forgets its promise", max((rr for rr, _ in votes), default=0), votes, rc, False)
            if not any(vs[3] for vs in voters):
                go("stops for good", p, votes, rc, True)
        for r in range(1, R + 1):
            if not props[r - 1] and m != "round-two-values" and not (r == 1 and m == "round1-open"):
                for x in sorted(fixable(voters, r)):
                    out.append((f"round {r} value fixed to {'+'.join(x) or 'e1'}",
                                (voters, replace(props, r - 1, (x,)))))
        return out

    def inv(s):
        got = {x for _, x in commits(s)}
        if len(got) > 1:
            return f"SPLIT: values {sorted(got)} both committed at one version"
        for x in got if cuts else ():
            for e in ("a2", "a3", "b2"):
                if e not in O_CUT[x] and sum((vs[2], e) in O_COVERS for vs in s[0]) >= O_MAJ[n]:
                    return f"MAJORITY-LOST: the cut {x} committed and drops {e}, which a voter majority receipted"
        return None

    def canon(s):
        # The voters are interchangeable, as in the fork model.
        return (tuple(sorted(s[0], key=lambda vs: (vs[0], sorted(vs[1]), vs[2] or "", vs[3]))), s[1])

    def succ_c(s):
        return [(lab, canon(t)) for lab, t in succ(s)]

    def decided(s):
        return bool(commits(s))

    init = (tuple((0, frozenset(), None, False) for _ in RD_V), tuple(() for _ in range(R)))
    if late:
        init = canon((RD_LATE, (((),),) + init[1][1:]))
    if stuck:
        return init, succ_c if cuts else succ, inv, decided
    return init, succ_c if cuts else succ, inv, None, None, None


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
# when the claim committed and its promise equals g. A voter that accepted a
# result promises no later generation (rule 1), so it never accepts a second. A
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
#   volatile-result      a restart forgets the result the voter accepted
#   no-result            voters never accept a result (verifier F: nothing required a result to stand)
#   result-without-claim a voter accepts a result whose claim has not committed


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
            if ((w, g) in history or m == "result-without-claim") and m != "no-result":
                for i, v in enumerate(C_VOTERS):
                    p, pr, rv = voters[i]
                    if (p == g if m != "once-valid" else (w, g) in pr):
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
                nvs = {"volatile-generation": (0, frozenset(), None),
                       "volatile-result": (p, pr, None)}.get(m, voters[i])
                out.append((f"{v} restarts" + (" and forgets" if nvs != voters[i] else ""),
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
            if (w, g) not in hist:
                return f"ORPHAN-RESULT: {w}'s result for g{g} stands, but its claim never committed"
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
MERGE_MUT = ("height-wins", "arrival-lww", "show-replaced", "shown-lowest", "show-pending", "no-collision",
             "collision-all", "accept-on-held-pred")
FORK_MUT = ("first-seen", "receipt-before-report", "one-receipt", "half-counts", "accept-both", "new-key-early",
            "old-key-after-fork", "no-freeze", "dishonest-receipt", "removal-ignored", "removal-one-branch",
            "count-non-voter", "removal-non-voter", "removal-minority", "removal-needs-both", "removal-below-receipt",
            "receipt-after-cut", "two-cuts", "cut-unheld", "removal-fork-only",
            "refuse-empty-cut")
FOUND_MUT = ("claimed-id", "owner-by-name", "first-name-wins", "owner-unknown")
VERIFY_MUT = ("half-counts", "new-only", "old-only", "any-two", "one-designated", "skip-walk",
              "skip-when-queued", "reverify-current",
              "double-step", "replay-rollback", "half-new")
HAND_MUT = ("carry-committed", "no-carry", "no-freeze", "change-new-only", "change-old-only", "two-values",
            "wait-always")
CLAIMS_MUT = ("separate-records", "group-local", "no-fence", "once-valid", "dest-no-proof", "dest-one-signature",
              "volatile-generation", "volatile-result", "no-result", "result-without-claim")
ROUNDS_MUT = ("round-free", "fix-minority", "lowest-vote", "vote-below-promise", "round-two-values", "forget-promise")
CUTS_MUT = ROUNDS_MUT + ("cut-over-receipts", "receipt-in-promise", "receipt-after-vote")
FULL, FORK, CHAIN = ("a2", "a3", "b2"), ("a2", "b2"), ("a2", "a3")      # CHAIN has no fork: a lost key
E_NAME = {FULL: "", FORK: " no-a3", CHAIN: " no-fork"}
# (voters, owner decides, receipt-only signer, entries, holders, run mutations). Four voters with FULL and every cut
# were stopped at 7.6 GB after 18 minutes without finishing, so they run with FORK and with CHAIN.
FORK_SCEN = ((1, True, False, FULL, 2, True), (2, True, False, FULL, 2, False), (2, True, False, FORK, 2, True),
             (1, False, False, FULL, 2, True), (2, False, False, FULL, 2, True), (3, False, False, FULL, 2, False),
             (3, False, False, FORK, 2, True), (4, False, False, FORK, 2, True), (3, True, False, FORK, 2, False),
             (2, False, True, FORK, 2, True), (2, True, True, FORK, 1, True), (3, True, False, CHAIN, 1, True),
             (3, True, False, FULL, 1, False), (4, True, False, CHAIN, 1, False), (4, True, False, FORK, 1, False))
# Findings: a rule set, some checks off, and the check the run must end on ("" means it must pass).
FORK_FIND = {(3, True, False, CHAIN, 1): (("receipt-under-cut", ""), ("removal-minority~FREEZE", "NEW-KEY"),
                                          ("removal-needs-both~FREEZE", "REMOVAL")),
             (2, True, False, FULL, 2): (("receipt-same-branch", ""),),
             (2, True, False, FORK, 2): (("cut-unheld~CUT-HELD", ""),),
             (2, False, False, FULL, 2): (("alt-hold-both~FLIP", ""), ("one-receipt~HOLD", "AT-MOST-ONE")),
             (3, False, False, FORK, 2): (("alt-hold-both~FLIP", ""),),
             (4, False, False, FORK, 2): (("alt-hold-both~FLIP", ""),)}
HAND_PICKS = (("any", "SPLIT"), ("maj-free", "SPLIT"), ("possible-either", "SPLIT"), ("unanimous", ""),
              ("maj-unan", ""), ("possible-at-commit", ""))


def runs():
    """(model, scenario, rules, kind, thunk). kind: intended, mutation, alternative, or expect:<TAG>
    (a finding: the run must end on that check, or pass when TAG is empty)."""
    R = []
    for case in MERGE_CASES:
        for m in ("intended",) + MERGE_MUT:
            R.append(("merge", case, m, "intended" if m == "intended" else "mutation",
                      lambda case=case, m=m: bfs(*merge_model(case, m))))
    for k, decide, signer, entries, holders, muts in FORK_SCEN:
        sc = (f"{k} voters" + (" +signer" if signer else "") + E_NAME[entries]
              + ("" if decide else " undecided") + {1: " one-holder"}.get(holders, ""))
        args = (k, decide, signer, entries, holders)
        todo = [("intended", "intended")] + [(m, "mutation") for m in (FORK_MUT if muts else ())]
        todo += [("alt-hold-both", "alternative")] + [(m, "expect:" + w) for m, w in FORK_FIND.get(args, ())]
        for m, kind in todo:
            R.append(("fork", sc, m, kind, lambda m=m, a=args: bfs(
                *fork_model(a[0], a[1], m, *a[2:]))))
    for m in ("intended",) + FOUND_MUT:
        R.append(("founding", "second founding", m, "intended" if m == "intended" else "mutation",
                  lambda m=m: bfs(*found_model(m))))
    for m in ("intended",) + VERIFY_MUT:
        R.append(("verify", "designated-node change, minority write", m, "intended" if m == "intended" else "mutation",
                  lambda m=m: verify_check(m)))
    hs = "handover v1 two values, v2 one value"
    for m in ("intended",) + HAND_MUT:
        R.append(("handover", hs, m, "intended" if m == "intended" else "mutation",
                  lambda m=m: bfs(*handover_model(m))))
    for pick, want in HAND_PICKS:
        R.append(("handover", hs, f"pick-{pick}", f"expect:{want}", lambda pick=pick: bfs(*handover_model("intended", pick))))
    # FINDINGS section 3: with the CHANGE-PROOF oracle off, neither one-list change splits.
    R.append(("handover", hs, "change-new-only~CHANGE-PROOF", "expect:",
              lambda: bfs(*handover_model("change-new-only~CHANGE-PROOF"))))
    R.append(("handover", hs, "change-old-only~CHANGE-PROOF", "expect:",
              lambda: bfs(*handover_model("change-old-only~CHANGE-PROOF"))))
    # Stuck checks: one record version, every continuation explored. (name, rules, pick, options, expected)
    two, three = ("x", "z"), ("x", "z", "w")
    for name, m, pick, opt, want in (
            ("no change, 3 values", "intended", "possible", {"vals1": three, "change_on": False}, "STUCK"),
            ("no change, 2 values", "intended", "possible", {"vals1": two, "change_on": False}, ""),
            ("change, 2 values", "intended", "unanimous", {"vals1": two}, "STUCK"),
            ("change, 2 values", "intended", "maj-unan", {"vals1": two}, "STUCK"),
            ("change, 2 values", "intended", "possible-at-commit", {"vals1": two}, "STUCK"),
            ("change, 2 values", "intended", "possible", {"vals1": two}, ""),
            ("change, 3 values", "intended", "possible", {"vals1": three}, ""),
            ("change, 2 values, one old voter stops", "intended", "possible", {"vals1": two, "stop": True}, "STUCK"),
            ("change, 3 values", "one-per-version", "possible", {"vals1": three}, "STUCK"),
            ("change, 2 values, 3 free values after", "intended", "possible",
             {"vals1": two, "free": ("p", "q", "y")}, "STUCK"),
            ("change to the same 3 voters, 3 values", "intended", "possible", {"vals1": three, "hl2": "ABC"}, "")):
        R.append(("stuck", name, f"{m}, {pick}", f"expect:{want}", lambda m=m, pick=pick, opt=opt: bfs_stuck(
            *handover_model(m, pick, rvs=(1,), stuck=True, **opt))))
    for sc, cuts, muts in (("3 values", False, ROUNDS_MUT), ("cuts of a removal", True, CUTS_MUT)):
        sc = f"3 voters, one may stop, {sc}"
        R.append(("rounds", sc, "intended", "intended",
                  lambda c=cuts: bfs_stuck(*rounds_model("intended", c, stuck=True))))
        for m in muts:
            R.append(("rounds", sc, m, "mutation", lambda m=m, c=cuts: bfs(*rounds_model(m, c))))
        R.append(("rounds", sc + (", one round" if cuts else ""), "round1-open", "expect:STUCK",
                  lambda c=cuts: bfs_stuck(*rounds_model("round1-open", c, 1 if c else 3, stuck=True))))
    for m, want in (("refuse-own", "STUCK"), ("intended", "")):
        R.append(("rounds", "cuts of a removal, from a half-signed cut", m, f"expect:{want}",
                  lambda m=m: bfs_stuck(*rounds_model(m, True, 4, True, True))))
    for m in ("intended",) + CLAIMS_MUT:
        R.append(("claims", "workers, stale completion, groups, restart", m,
                  "intended" if m == "intended" else "mutation", lambda m=m: bfs(*claims_model(m))))
    return R


MODEL_OF = {"merge": merge_model, "fork": fork_model, "founding": found_model, "verify": verify_check,
            "handover": handover_model, "rounds": rounds_model, "claims": claims_model}


def silent_checks(ended):
    """Checks written in a model that ended none of its runs. A check no run can fail shows nothing."""
    ran = {m for m, _ in ended}
    return [(m, t) for m, f in MODEL_OF.items() if m in ran
            for t in sorted(set(re.findall(r'"([A-Z]+(?:-[A-Z]+)*): ', inspect.getsource(f)))) if (m, t) not in ended]


def main():
    only = [a for a in sys.argv[1:] if not a.startswith("-")]
    t0 = time.time()
    ok = True
    caught = {}     # (model, mutation) -> list of (scenario, tag)
    times = {}
    alts = []
    ended = set()
    for model, case, rules, kind, run in runs():
        if only and model not in only:
            continue
        if FILTER and FILTER not in f"{case} {rules}":
            continue
        t = time.time()
        n, msg, trace = run()
        ended.add((model, tag(msg)))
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
        if kind.startswith("expect:"):
            want = kind[7:]
            alts.append((model, case, rules, f"{tag(msg) or 'passes'} (expected {want or 'passes'})"))
            if tag(msg) != want:
                ok = False
                note = f"   <-- EXPECTED {want or 'pass'}"
        rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1e6
        steps = f" in {len(trace)} steps" if trace else ""
        print(f"{model:9} {case[:52]:52} {rules:32} states={n:8} {dt:6.1f}s peak={rss:4.1f}GB "
              f"{status}{' ' + tag(msg) if msg else ''}{steps}{note}", flush=True)
        if msg and (VERBOSE or kind == "intended" or kind.startswith("expect:")):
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
        print("\nAlternatives (not gated) and findings (gated on the expected result)")
        for model, case, rules, res in alts:
            print(f"{model:9} {case[:52]:52} {rules:32} {res}")
    print("\nRun time per model: " + ", ".join(f"{k} {v:.1f}s" for k, v in times.items()))
    nm = len(caught)
    print(f"Mutations: {nm - len(survived)} of {nm} caught.")
    silent = [] if FILTER else silent_checks(ended)
    if silent:
        ok = False
        print("!!! CHECKS THAT ENDED NO RUN: " + ", ".join(f"{a}/{b}" for a, b in silent))
    if survived:
        ok = False
        print("!!! MUTATIONS SURVIVED: " + ", ".join(f"{a}/{b}" for a, b in survived))
    print(f"\n{'PASS' if ok else 'FAIL'}   runtime {time.time() - t0:.1f}s")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
