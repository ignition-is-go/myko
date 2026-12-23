#!/usr/bin/env python3
"""Exhaustive model checks of the federation target model's proof-slice cases.

Standard library only, one thread. Run:  python3 check.py [-v] [model ...]

Each model is explored breadth first over every interleaving of its actions,
deduplicating states. Every model has an intended rule set, which must pass,
and one or more deliberately broken rule sets, each of which must be caught.
BFS stops a broken run at its first violation, so the trace printed with -v
is the shortest counterexample. Exit status 0 iff every intended rule set
passes and every broken one is caught.
"""
import itertools
import sys
import time
from collections import deque

VERBOSE = "-v" in sys.argv


def bfs(init, succ, inv, final):
    """Explore all states. inv(s) runs on every state, final(s) on states with no successor."""
    parent = {init: None}
    q = deque([init])
    n = 0
    while q:
        s = q.popleft()
        n += 1
        msg = inv(s)
        nxt = succ(s)
        if msg is None and not nxt:
            msg = final(s)
        if msg:
            trace = []
            while parent[s] is not None:
                s, lab = parent[s]
                trace.append(lab)
            return n, msg, trace[::-1]
        for lab, t in nxt:
            if t not in parent:
                parent[t] = (s, lab)
                q.append(t)
    return n, None, None


def replace(tup, i, v):
    return tup[:i] + (v,) + tup[i + 1:]


# =============================================================================
# merge: per-field causal predecessors, collisions, pending entries
# Cases: reverse replay, concurrent offline edits, (different fields).
# =============================================================================
# Entry: (eid, field, value, preds, height). preds are the heads the writer held
# for that field. height = 1 + max height of preds. An entry whose preds are
# not all accepted is pending: kept, never shown.

def merge_accepted(held):
    acc, changed = {}, True
    byid = {e[0]: e for e in held}
    while changed:
        changed = False
        for e in held:
            if e[0] not in acc and all(p in acc for p in e[3]):
                acc[e[0]] = e
                changed = True
    return acc, byid


def merge_anc(acc):
    memo = {}

    def anc(eid):
        if eid not in memo:
            out = set()
            for p in acc[eid][3]:
                out.add(p)
                out |= anc(p)
            memo[eid] = frozenset(out)
        return memo[eid]
    return anc


def merge_heads(acc, field):
    anc = merge_anc(acc)
    es = [e for e in acc.values() if e[1] == field]
    covered = set()
    for e in es:
        covered |= anc(e[0])
    return [e for e in es if e[0] not in covered]


def merge_view(held, rules):
    """held is an arrival-ordered tuple. Returns {field: (shown eid, collision set)}."""
    acc, _ = merge_accepted(held)
    out = {}
    for f in sorted({e[1] for e in acc.values()}):
        if rules == "arrival-lww":
            last = [e for e in held if e[0] in acc and e[1] == f][-1]
            out[f] = (last[0], frozenset())
            continue
        heads = merge_heads(acc, f)
        if rules == "height-wins":
            es = [e for e in acc.values() if e[1] == f]
            top = max(es, key=lambda e: (e[4], e[0]))
            out[f] = (top[0], frozenset())
            continue
        shown = max(heads, key=lambda e: (e[4], e[0]))
        out[f] = (shown[0], frozenset(h[0] for h in heads) if len(heads) > 1 else frozenset())
    return out


def merge_model(script, nodes, rules):
    # script: node -> [(field, value, after_eids)]
    def succ(s):
        pcs, held = s
        out = []
        for k, n in enumerate(nodes):
            steps = script.get(n, [])
            if pcs[k] < len(steps):
                f, v, after = steps[pcs[k]]
                acc, _ = merge_accepted(held[k])
                if all(a in acc for a in after):
                    heads = merge_heads(acc, f)
                    h = 1 + max((x[4] for x in heads), default=0)
                    e = (f"{n}{pcs[k] + 1}", f, v, frozenset(x[0] for x in heads), h)
                    out.append((f"{n} writes {f}={v} -> {e[0]} preds={sorted(e[3])} h={h}",
                                (replace(pcs, k, pcs[k] + 1), replace(held, k, held[k] + (e,)))))
        every = {e for h in held for e in h}
        for e in sorted(every):
            for k, n in enumerate(nodes):
                if e not in held[k]:
                    out.append((f"deliver {e[0]} -> {n}", (pcs, replace(held, k, held[k] + (e,)))))
        return out

    def inv(s):
        return None

    def final(s):
        pcs, held = s
        views = [merge_view(h, rules) for h in held]
        if any(v != views[0] for v in views):
            return "CONVERGENCE: " + " / ".join(f"{n}:{fmt_view(v)}" for n, v in zip(nodes, views))
        # oracle, written apart from merge_view: causally maximal entries per field
        acc, _ = merge_accepted(held[0])
        for f in {e[1] for e in acc.values()}:
            es = [e for e in acc.values() if e[1] == f]
            maximal = {e[0] for e in es
                       if not any(e[0] in closure(acc, x[0]) for x in es if x is not e)}
            got = views[0][f][1]
            if len(maximal) > 1 and got != maximal:
                return (f"SILENT-WIN: field {f} has concurrent heads {sorted(maximal)} "
                        f"but the view reports collision {sorted(got)} and shows {views[0][f][0]}")
            if len(maximal) == 1 and got:
                return f"FALSE-COLLISION on {f}: {sorted(got)}"
        return None

    init = (tuple(0 for _ in nodes), tuple(() for _ in nodes))
    return init, succ, inv, final


def closure(acc, eid):
    out, todo = set(), [eid]
    while todo:
        for p in acc[todo.pop()][3]:
            if p not in out:
                out.add(p)
                todo.append(p)
    return out


def fmt_view(v):
    return ",".join(f"{f}={s}" + (f"!{sorted(c)}" if c else "") for f, (s, c) in sorted(v.items()))


def merge_cases():
    return [
        ("reverse replay", ["N1", "N2", "N3"],
         {"N1": [("x", "a", ()), ("y", "c", ())], "N2": [("x", "b", ())]}),
        ("concurrent offline edits", ["N0", "N1", "N2"],
         {"N0": [("x", "0", ())],
          "N1": [("x", "1", ("N01",)), ("x", "11", ())],
          "N2": [("x", "2", ("N01",))]}),
        ("different fields both stand", ["N1", "N2"],
         {"N1": [("x", "a", ())], "N2": [("y", "b", ())]}),
    ]


# =============================================================================
# fork: two entries with one number in one chain; receipts; removal statement
# Case: forked chain. Ambiguity: "covered before the fork was first reported".
# =============================================================================
# Chain of key k1 for node W: e1 (seq 1) at every holder, then a2 at N1 and b2
# at N2, both seq 2. D is the owner's single designated node: it signs receipts
# and, when the owner decides, the removal statement R naming a2 and b2 as the
# last accepted entries of each branch and k2 as the new key. After R, W writes
# c1 under k2 with the same node id.
FORK_E = {
    "e1": ("k1", 1, None),
    "a2": ("k1", 2, "e1"),
    "b2": ("k1", 2, "e1"),
    "c1": ("k2", 1, None),
}
FORK_NODES = ("N1", "N2", "D")


def fork_view(node_state, rules):
    """node_state: (held entries, receipts, removal?, receipts held when the fork was first seen)."""
    held, receipts, removal, at_fork = node_state
    seqs = {}
    for e in held:
        k, n, _ = FORK_E[e]
        seqs.setdefault((k, n), set()).add(e)
    forks = {k: n for (k, n), es in seqs.items() if len(es) > 1}
    frozen = frozenset(forks)

    def chain(e):
        out = [e]
        while FORK_E[out[-1]][2]:
            out.append(FORK_E[out[-1]][2])
        return out

    def covered(e, rs):
        return any(r in held and e in chain(r) for r in rs)

    acc = set()
    for e in held:
        k, n, prev = FORK_E[e]
        if prev and prev not in held:
            continue                                  # pending: link not checkable yet
        if k == "k2":
            if removal:
                acc.add(e)                            # new key named by the removal
            continue
        if k not in forks or n < forks[k]:
            acc.add(e)
        elif removal and e in ("a2", "b2"):
            acc.add(e)                                # removal names both branch heads
        elif rules == "receipt-any" and covered(e, receipts):
            acc.add(e)
        elif rules == "receipt-before-report" and covered(e, at_fork):
            acc.add(e)
    return frozenset(acc), frozen


def fork_model(rules, decide):
    def has_fork(held):
        return {"a2", "b2"} <= held

    def with_entry(ns, e):
        held, receipts, removal, at_fork = ns
        if rules == "first-seen" and any(FORK_E[x][:2] == FORK_E[e][:2] for x in held):
            return ns                                  # broken: drop the second branch
        held2 = held | {e}
        if at_fork is None and has_fork(held2):
            at_fork = receipts
        return (held2, receipts, removal, at_fork)

    def succ(s):
        nodes, w_wrote = s
        out = []
        for i, a in enumerate(FORK_NODES):
            for e in sorted(nodes[i][0]):
                for j, b in enumerate(FORK_NODES):
                    if e not in nodes[j][0] and i != j:
                        nb = with_entry(nodes[j], e)
                        if nb != nodes[j]:
                            out.append((f"{a} sends {e} to {b}", (replace(nodes, j, nb), w_wrote)))
            for r in sorted(nodes[i][1]):
                for j, b in enumerate(FORK_NODES):
                    if r not in nodes[j][1]:
                        held, rc, rm, af = nodes[j]
                        out.append((f"{a} sends receipt({r}) to {b}",
                                    (replace(nodes, j, (held, rc | {r}, rm, af)), w_wrote)))
            if nodes[i][2]:
                for j, b in enumerate(FORK_NODES):
                    if not nodes[j][2]:
                        held, rc, _, af = nodes[j]
                        out.append((f"{a} sends removal to {b}",
                                    (replace(nodes, j, (held, rc, True, af)), w_wrote)))
        held, rc, rm, af = nodes[2]
        k1 = {e for e in held if FORK_E[e][0] == "k1"}
        head = max(k1, key=lambda e: FORK_E[e][1]) if k1 else None
        if head and not has_fork(held) and head not in rc and rules != "no-receipts":
            out.append((f"D signs receipt({head})", (replace(nodes, 2, (held, rc | {head}, rm, af)), w_wrote)))
        if decide and has_fork(held) and not rm:
            out.append(("D signs removal: last accepted a2 and b2, new key k2, cause accident",
                        (replace(nodes, 2, (held, rc, True, af)), w_wrote)))
        if any(n[2] for n in nodes) and not w_wrote:
            # W learns the removal and writes c1 under k2 at N1.
            out.append(("W writes c1 under k2 (same node id) at N1",
                        (replace(nodes, 0, with_entry(nodes[0], "c1")), True)))
        return out

    def inv(s):
        nodes, _ = s
        for n, ns in zip(FORK_NODES, nodes):
            rc = ns[1]
            if {"a2", "b2"} <= set(rc):
                return f"RECEIPT: {n} holds receipts for two hashes at one number"
        return None

    def final(s):
        nodes, _ = s
        views = [fork_view(ns, rules) for ns in nodes]
        if any(v != views[0] for v in views):
            return "CONVERGENCE: " + " / ".join(
                f"{n} accepts {sorted(a)} frozen {sorted(f)}" for n, (a, f) in zip(FORK_NODES, views))
        for n, ns in zip(FORK_NODES, nodes):
            if not {"a2", "b2"} <= ns[0]:
                return f"KEEP-BOTH: {n} does not hold both branches"
        acc, frozen = views[0]
        if "k1" not in frozen:
            return "FREEZE: k1 not frozen"
        if decide and not {"e1", "a2", "b2", "c1"} <= acc:
            return f"REMOVAL: after the owner's removal nodes accept only {sorted(acc)}"
        return None

    init = ((frozenset({"e1", "a2"}), frozenset(), False, None),
            (frozenset({"e1", "b2"}), frozenset(), False, None),
            (frozenset({"e1"}), frozenset(), False, None))
    return (init, False), succ, inv, final


# =============================================================================
# founding: ids derived from the founding entry
# Case: second founding.
# =============================================================================
FOUNDINGS = {
    "fO": ("owner", "acme", "D1", None),     # (kind, name, designated, owner founding)
    "fS": ("owner", "acme", "S1", None),     # stranger, same claimed name
    "pO": ("project", "show", None, "fO"),
    "pS": ("project", "show", None, "fS"),
}


def found_id(f, rules):
    kind, name, des, owner = FOUNDINGS[f]
    if rules == "claimed-id":
        return f"{kind}:{name}"
    return f"h({f})"                           # a hash of the founding entry


def found_view(arrived, rules):
    ids = {}
    for f in arrived:                          # arrival order matters only to a broken rule
        i = found_id(f, rules)
        ids.setdefault(i, f)                   # first founding for an id is kept
    out = {}
    for i, f in ids.items():
        kind, name, des, owner = FOUNDINGS[f]
        if kind == "owner":
            out[i] = des
    for i, f in ids.items():
        kind, name, des, owner = FOUNDINGS[f]
        if kind == "project":
            oid = found_id(owner, rules)
            out[i] = out.get(oid, "?")         # designated nodes deciding the project
    return out


def found_model(rules):
    nodes = ("N1", "N2", "N3")

    def succ(s):
        out = []
        every = {f for h in s for f in h}
        for f in sorted(every):
            for k, n in enumerate(nodes):
                if f not in s[k]:
                    out.append((f"deliver {f} -> {n}", replace(s, k, s[k] + (f,))))
        return out

    def inv(s):
        for n, h in zip(nodes, s):
            v = found_view(h, rules)
            for f, want in (("fO", "D1"), ("pO", "D1")):
                i = found_id(f, rules)
                if f in h and v.get(i) not in (want, "?"):
                    return f"STRANGER: {n} takes {v.get(i)} as designated for {f}"
        return None

    def final(s):
        views = [found_view(h, rules) for h in s]
        if any(v != views[0] for v in views):
            return f"CONVERGENCE: {views}"
        return None

    return (("fO", "pO"), ("fS", "pS"), ()), succ, inv, final


# =============================================================================
# verify: the receiver's check of a strict proof (combinatorial, every subset)
# Cases: designated-node change, minority strict write.
# =============================================================================
LISTS = {1: frozenset("ABC"), 2: frozenset("CDE"), 3: frozenset("DEF")}


def majority(signers, voters):
    return len(signers & voters) * 2 > len(voters)


def verify_change(signers, frm, rules):
    """Accept a change of the designated list from version frm to frm + 1."""
    old, new = LISTS[frm], LISTS[frm + 1]
    if rules == "new-only":
        return majority(signers, new)
    if rules == "old-only":
        return majority(signers, old)
    if rules == "any-two":
        return len(signers & (old | new)) >= 2
    return majority(signers, old) and majority(signers, new)


def verify_strict(signers, listver, rules):
    if rules == "any-two":
        return len(signers & LISTS[listver]) >= 2 or len(signers) >= 2
    if rules == "one-designated":
        return bool(signers & LISTS[listver])
    return majority(signers, LISTS[listver])


def verify_walk(order, rules):
    """A receiver given changes 1->2 and 2->3 in some order, plus a strict entry made under list 1.
    Returns the list version it ends on and whether the old-list entry still verifies."""
    have, pending = 1, list(order)
    progressed = True
    while progressed:
        progressed = False
        for frm in list(pending):
            if frm == have or rules == "skip-walk":
                have = max(have, frm + 1)
                pending.remove(frm)
                progressed = True
    return have, verify_strict(frozenset("AB"), 1, "intended")


def verify_check(rules):
    """No state space; every signer subset is the exploration. Oracle is the case text."""
    n = 0
    everyone = sorted(set().union(*LISTS.values()))
    for r in range(len(everyone) + 1):
        for s in itertools.combinations(everyone, r):
            s = frozenset(s)
            n += 1
            old_maj, new_maj = majority(s, LISTS[1]), majority(s, LISTS[2])
            if verify_change(s, 1, rules) != (old_maj and new_maj):
                return n, (f"CHANGE: signers {sorted(s)} old-majority={old_maj} new-majority={new_maj} "
                           f"accepted={verify_change(s, 1, rules)}"), []
            if verify_strict(s, 1, rules) != old_maj:
                return n, f"MINORITY: strict write signed by {sorted(s)} accepted={verify_strict(s, 1, rules)}", []
    for order in ((1, 2), (2, 1)):
        n += 1
        have, ok = verify_walk(order, rules)
        if have != 3 or not ok:
            return n, f"WALK: order {order} ends on list {have}, old entry verifies={ok}", []
    # a receiver that holds only change 2->3 must not move
    have, _ = verify_walk((2,), rules)
    if have != 1:
        return n, "WALK: receiver skipped list version 2", []
    return n, None, None


# =============================================================================
# handover: honest voters, strict records, change of the designated list
# Cases: three-voter handover, designated-node change (safety), minority write.
# =============================================================================
# One strict record with versions 1, 2. List 1 = {A,B,C}, list 2 = {B,C,D}
# (D replaces A). A voter signs (record version rv, value) under list L only if
# it is on L, knows rv - 1, has signed no other value at rv, and, under rule
# "freeze", has not signed or learned a change of list past L. The change to
# list 2 needs a majority of each list. Under rule "carry", a voter that signs or
# learns the change learns the record state its old-list signers held.
H_VOTERS = "ABCD"
H_LISTS = {1: frozenset("ABC"), 2: frozenset("BCD")}
H_VALUES = {1: "x", 2: "y"}                    # the value each list's proposer offers


def minimal_majorities(voters):
    k = len(voters) // 2 + 1
    return [frozenset(c) for c in itertools.combinations(sorted(voters), k)]


def handover_model(rules):
    freeze, carry = "freeze" in rules, "carry" in rules
    # voter state: (list version, known record versions as frozenset of (rv, value), signed frozenset)
    # global: (voters, commits frozenset of (rv, value, L, signers), handover (old signers, new signers) or None)

    def known_rv(vs):
        return max((rv for rv, _ in vs[1]), default=0)

    def willing(vs, v, L, rv, val):
        if v not in H_LISTS[L]:
            return False
        if freeze and vs[0] > L:
            return False
        if L > vs[0]:
            return False                       # must hold the list it signs under
        if known_rv(vs) != rv - 1:
            return False
        return not any(r == rv and x != val for r, x in vs[2])

    def succ(s):
        voters, commits, ho = s
        idx = {v: i for i, v in enumerate(H_VOTERS)}
        out = []
        for L in (1, 2):
            if L == 2 and ho is None:
                continue
            for rv in (1, 2):
                val = f"{H_VALUES[L]}{rv}"
                for S in minimal_majorities(H_LISTS[L]):
                    if all(willing(voters[idx[v]], v, L, rv, val) for v in S):
                        nv = list(voters)
                        for v in S:
                            lv, kn, sg = nv[idx[v]]
                            nv[idx[v]] = (lv, kn | {(rv, val)}, sg | {(rv, val)})
                        c = (rv, val, L, S)
                        if c not in commits:
                            out.append((f"commit v{rv}={val} under list {L} signed {''.join(sorted(S))}",
                                        (tuple(nv), commits | {c}, ho)))
        # gossip: a voter learns a committed record version (in order)
        for rv, val, L, S in sorted(commits):
            for i, v in enumerate(H_VOTERS):
                lv, kn, sg = voters[i]
                if (rv, val) not in kn and known_rv(voters[i]) == rv - 1:
                    out.append((f"{v} learns v{rv}={val}", (replace(voters, i, (lv, kn | {(rv, val)}, sg)), commits, ho)))
        if ho is None:
            for So in minimal_majorities(H_LISTS[1]):
                for Sn in minimal_majorities(H_LISTS[2]):
                    nv = list(voters)
                    state = frozenset().union(*(voters[idx[v]][1] for v in So | Sn)) if carry else None
                    for v in So | Sn:
                        lv, kn, sg = nv[idx[v]]
                        nv[idx[v]] = (2, kn | state if carry else kn, sg)
                    out.append((f"change to list 2 signed old {''.join(sorted(So))} new {''.join(sorted(Sn))}",
                                (tuple(nv), commits, (So, Sn, state))))
        else:
            for i, v in enumerate(H_VOTERS):
                lv, kn, sg = voters[i]
                if lv < 2:
                    kn2 = kn | ho[2] if carry else kn
                    out.append((f"{v} learns the change to list 2",
                                (replace(voters, i, (2, kn2, sg)), commits, ho)))
        return out

    def inv(s):
        _, commits, _ = s
        seen = {}
        for rv, val, L, S in commits:
            if seen.setdefault(rv, (val, L, S))[0] != val:
                a = seen[rv]
                return (f"SPLIT: record version {rv} has {a[0]} under list {a[1]} signed {''.join(sorted(a[2]))} "
                        f"and {val} under list {L} signed {''.join(sorted(S))}; both proofs verify")
        return None

    init = (tuple((1, frozenset(), frozenset()) if v in "ABC" else (0, frozenset(), frozenset())
                  for v in H_VOTERS), frozenset(), None)
    return init, succ, inv, lambda s: None


# =============================================================================
# claims: generations, fencing, strict acceptance of results
# Cases: competing workers, stale completion, two separate groups, minority
# strict write (at the place it acts), dead writer (generation survives restart).
# =============================================================================
# Voters V1..V3 hold a durable promise p (highest generation accepted) and a
# result vote. Worker W1 tries generation 1; W2 tries 1 and 2 (it may think W1
# expired at any moment). A claim (w, g) commits when a majority promised it.
# A committed holder sends one effect to the destination, which refuses a
# generation below the highest it has seen and checks the majority proof. It
# submits a result: a voter accepts it when it has accepted no result and its
# promise equals g. A result stands with a majority.
C_VOTERS = ("V1", "V2", "V3")
C_TRIES = (("W1", 1), ("W2", 1), ("W2", 2))
C_GROUP = {"W1": ("V1",), "W2": ("V2", "V3")}   # "near" voters, for the broken group-local rule


def claims_model(rules):
    # voters: tuple of (p, promised frozenset of (w,g), result vote or None)
    # net: frozenset of effects in flight (w, g); dest: (fence, applied tuple)
    # restarts: count of voter restarts used (bounded to 1)

    def committed(voters, w, g):
        votes = frozenset(v for v, vs in zip(C_VOTERS, voters) if (w, g) in vs[1])
        if rules == "group-local":
            return set(C_GROUP[w]) <= votes
        return len(votes) * 2 > len(C_VOTERS)

    def proof_ok(voters, w, g):
        votes = sum((w, g) in vs[1] for vs in voters)
        if rules == "one-signature":
            return votes >= 1
        return committed(voters, w, g)

    def succ(s):
        voters, net, dest, results, sent, restarts, history = s
        out = []
        for w, g in C_TRIES:
            for i, v in enumerate(C_VOTERS):
                p, pr, rv = voters[i]
                # linked: a voter that accepted a result for the job promises no later generation
                if g > p and (w, g) not in pr and (rv is None or rules == "separate-records"):
                    nv = replace(voters, i, (g, pr | {(w, g)}, rv))
                    nh = history | {(w, g)} if committed(nv, w, g) else history
                    out.append((f"{v} promises {w} generation {g}",
                                (nv, net, dest, results, sent, restarts, nh)))
            if proof_ok(voters, w, g) and (w, g) not in sent:
                out.append((f"{w} sends its effect with generation {g}",
                            (voters, net | {(w, g)}, dest, results, sent | {(w, g)}, restarts, history)))
            if (w, g) in history:
                for i, v in enumerate(C_VOTERS):
                    p, pr, rv = voters[i]
                    ok = rv is None and (p == g if rules != "once-valid" else (w, g) in pr)
                    if ok:
                        nv = replace(voters, i, (p, pr, (w, g)))
                        nres = results
                        if sum(x[2] == (w, g) for x in nv) * 2 > len(C_VOTERS):
                            nres = results | {((w, g), frozenset(history))}
                        out.append((f"{v} accepts {w}'s result for generation {g}",
                                    (nv, net, dest, nres, sent, restarts, history)))
        for w, g in sorted(net):
            fence, applied = dest
            if g >= fence or rules == "no-fence":
                nd = (max(fence, g), applied + ((w, g, proof_ok(voters, w, g)),))
            else:
                nd = dest
            out.append((f"destination receives {w}'s effect g{g}" + ("" if nd != dest else " and refuses it"),
                        (voters, net - {(w, g)}, nd, results, sent, restarts, history)))
        if restarts == 0:
            for i, v in enumerate(C_VOTERS):
                p, pr, rv = voters[i]
                if rules == "volatile-generation" and p:
                    out.append((f"{v} restarts and forgets its generation",
                                (replace(voters, i, (0, frozenset(), None)), net, dest, results, sent, 1, history)))
        return out

    def inv(s):
        voters, net, dest, results, sent, restarts, history = s
        gens = {}
        for w, g in history:
            if gens.setdefault(g, w) != w:
                return f"TWO-HOLDERS: generation {g} committed for both {gens[g]} and {w}"
        _, applied = dest
        last = 0
        for w, g, ok in applied:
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

    init = (tuple((0, frozenset(), None) for _ in C_VOTERS), frozenset(), (0, ()), frozenset(),
            frozenset(), 0, frozenset())
    return init, succ, inv, lambda s: None


# =============================================================================
# registry
# =============================================================================
def runs():
    R = []
    for name, nodes, script in merge_cases():
        variants = ("intended",) if name.startswith("different") else ("intended", "height-wins", "arrival-lww")
        for rules in variants:
            R.append(("merge", name, rules, rules == "intended",
                      lambda nodes=nodes, script=script, rules=rules: bfs(*merge_model(script, nodes, rules))))
    for decide in (True, False):
        nm = "forked chain" + ("" if decide else ", owner not yet decided")
        variants = ("receipt-any", "first-seen") + (() if decide else ("receipt-before-report",))
        for rules in variants:
            R.append(("fork", nm, rules, rules == "receipt-any",
                      lambda rules=rules, decide=decide: bfs(*fork_model(rules, decide))))
    for rules in ("intended", "claimed-id"):
        R.append(("founding", "second founding", rules, rules == "intended",
                  lambda rules=rules: bfs(*found_model(rules))))
    for rules in ("intended", "new-only", "old-only", "any-two", "one-designated", "skip-walk"):
        R.append(("verify", "designated-node change, minority strict write", rules, rules == "intended",
                  lambda rules=rules: verify_check(rules)))
    for rules in ("freeze+carry", "carry", "freeze"):
        R.append(("handover", "three-voter handover, designated-node change", rules, rules == "freeze+carry",
                  lambda rules=rules: bfs(*handover_model(rules))))
    for rules in ("intended", "separate-records", "group-local", "no-fence", "once-valid", "one-signature",
                  "volatile-generation"):
        R.append(("claims", "competing workers, stale completion, two groups, dead writer", rules,
                  rules == "intended", lambda rules=rules: bfs(*claims_model(rules))))
    return R


def main():
    only = [a for a in sys.argv[1:] if not a.startswith("-")]
    t0 = time.time()
    ok = True
    for model, case, rules, intended, run in runs():
        if only and model not in only:
            continue
        t = time.time()
        n, msg, trace = run()
        dt = time.time() - t
        status = "pass" if msg is None else "FAIL"
        good = (msg is None) == intended
        ok &= good
        tag = "" if good else ("   <-- intended rule fails" if intended else "   <-- broken rule NOT caught")
        print(f"{model:9} {case[:46]:46} {rules:22} states={n:7} {dt:6.1f}s {status}{tag}")
        if msg and (VERBOSE or intended):
            print(f"      {msg}")
            for a in trace:
                print(f"        {a}")
    print(f"\n{'PASS' if ok else 'FAIL'}   runtime {time.time() - t0:.1f}s")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
