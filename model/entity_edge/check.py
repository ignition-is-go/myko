#!/usr/bin/env python3
"""Exhaustive model checker for the entity/edge replication proposal.

Standard library only. Run:  python3 check.py [-v]
Exit status 0 iff the intended rules pass every scenario AND every negative
control is caught by at least one scenario.
"""
import sys
from collections import deque, namedtuple

PRESENT, ABSENT, DELETED = "Present", "Absent", "Deleted"
VERBOSE = "-v" in sys.argv

# One immutable history entry. prefix is only set on grant removals.
E = namedtuple("E", "tid eid author seq parents value auth prefix accepted")

# mode: "v1" contiguous prefix (round one); "union"/"inter" exact accepted sets (round two).
RULESETS = {
    "rules-v1": dict(mode="v1", arrival_order=False, holding_rule=True),
    "rules-v2": dict(mode="union", arrival_order=False, holding_rule=True),
    "rules-v3": dict(mode="union", arrival_order=False, holding_rule=True, removal_beats_grant=True),
    "v2-intersection": dict(mode="inter", arrival_order=False, holding_rule=True),
    "ctrl-arrival-order": dict(mode="union", arrival_order=True, stop_on_violation=True, holding_rule=True, removal_beats_grant=True),
    "ctrl-no-holding-rule": dict(mode="union", arrival_order=False, stop_on_violation=True, holding_rule=False, removal_beats_grant=True),
}
INTENDED = "rules-v3"
CONTROLS = ("ctrl-arrival-order", "ctrl-no-holding-rule")


def short(e):
    s = f"{e.eid}[{e.tid} {e.value} seq={e.seq} par={{{','.join(sorted(e.parents))}}}"
    if e.auth:
        s += f" auth={e.auth}"
    if e.prefix is not None:
        s += f" prefix={dict(e.prefix)} accepts={{{','.join(sorted(e.accepted))}}}"
    return s + "]"


class Scenario:
    def __init__(self, name, nodes, targets, script, hold=None, note=""):
        self.name, self.note = name, note
        self.nodes = list(nodes)              # node -> principal (dict order)
        self.principal = dict(nodes)
        self.targets = targets                # tid -> dict(kind, owner, parent, of, to)
        self.script = script                  # node -> [step]
        self.hold = hold or {}                # node -> set of base targets (default all)
        self.grant_tid = {(t["principal"], t["of"]): tid
                          for tid, t in targets.items() if t["kind"] == "grant"}

    # ---- holding -----------------------------------------------------------
    def chain(self, tid):
        out, p = [], self.targets[tid].get("parent")
        while p:
            out.append(p)
            p = self.targets[p].get("parent")
        return out

    def grants_of(self, tid):
        return [g for (pr, of), g in self.grant_tid.items() if of == tid]

    def held_targets(self, node, rules):
        base = set(self.hold.get(node, self.targets.keys()))
        s = set(base)
        if rules["holding_rule"]:
            for t in base:
                s.update(self.chain(t))
        for t in list(s):
            s.update(self.grants_of(t))      # grants always travel with the entity
        return frozenset(s)

    def deps(self, tid):
        """Everything a target's derived state may depend on."""
        d = {tid, *self.grants_of(tid)}
        for p in self.chain(tid):
            d.add(p)
            d.update(self.grants_of(p))
        return d

    # ---- derivation --------------------------------------------------------
    def derive(self, held, rules, cache):
        key = held
        if key in cache:
            return cache[key]
        entries = list(held)
        byid = {e.eid: e for e in entries}
        order = {e.eid: i for i, e in enumerate(entries)}
        by_tid = {}
        for e in entries:
            by_tid.setdefault(e.tid, []).append(e)
        amemo = {}

        def anc(eid):
            if eid in amemo:
                return amemo[eid]
            out = set()
            for p in byid[eid].parents:
                if p in byid:
                    out.add(p)
                    out |= anc(p)
            amemo[eid] = frozenset(out)
            return amemo[eid]

        def valid(e):
            t = self.targets[e.tid]
            own, pr = t["owner"], self.principal[e.author]
            if t["kind"] == "grant" and pr == own and e.value == PRESENT and rules.get("removal_beats_grant"):
                # v3: a Present grant concurrent with any owner removal on the same grant target is void.
                for r in by_tid.get(e.tid, ()):
                    if (r.value == ABSENT and self.principal[r.author] == own
                            and e.eid not in anc(r.eid) and r.eid not in anc(e.eid)):
                        return False
            if own is None or pr == own:
                return True
            if t["kind"] == "grant":
                return False
            gt = self.grant_tid.get((pr, e.tid))
            g = byid.get(e.auth)
            if g is None or g.tid != gt or g.value != PRESENT or self.principal[g.author] != own:
                return False
            if rules.get("removal_beats_grant") and not valid(g):
                return False
            rems = [r for r in by_tid.get(gt, ())
                    if r.value == ABSENT and self.principal[r.author] == own and g.eid in anc(r.eid)]
            if rules["arrival_order"]:
                return not any(order[r.eid] < order[e.eid] for r in rems)
            if rules["mode"] == "v1":
                return not any(e.seq > dict(r.prefix).get(e.author, 0) for r in rems)
            # v2: only the first removal(s) after g judge it; later removals never reopen it.
            judges = [r for r in rems if not any(r2.eid in anc(r.eid) for r2 in rems)]
            if not judges:
                return True
            hits = [e.eid in r.accepted for r in judges]
            return any(hits) if rules["mode"] == "union" else all(hits)

        validity = {e.eid: valid(e) for e in entries}
        rows, heads_of = {}, {}
        for tid, es in by_tid.items():
            v = [e for e in es if validity[e.eid]]
            covered = set()
            for e in v:
                covered |= anc(e.eid)
            heads = sorted((e for e in v if e.eid not in covered), key=lambda e: e.eid)
            heads_of[tid] = heads
        def deleted(tid):
            return any(h.value == DELETED for h in heads_of.get(tid, ()))
        for tid, heads in heads_of.items():
            vals = sorted({h.value for h in heads})
            val = "none" if not vals else vals[0] if len(vals) == 1 else "CONFLICT{" + "|".join(vals) + "}"
            live = None
            if self.targets[tid]["kind"] == "entity":
                live = bool(heads) and not deleted(tid) and not any(deleted(p) for p in self.chain(tid))
            rows[tid] = (tuple(h.eid for h in heads), val, live)
        res = (rows, validity, by_tid, anc)
        cache[key] = res
        return res

    # ---- scripted step -----------------------------------------------------
    def perform(self, node, i, step, held, rules, cache):
        kind, tid = step["op"], step.get("tid")
        if kind in ("grant", "revoke"):
            tid = self.grant_tid[(step["to"], step["of"])]
        rows, validity, by_tid, anc = self.derive(held, rules, cache)
        parents = frozenset(rows.get(tid, ((),))[0])
        mine = [e for e in by_tid.get(tid, ()) if e.author == node]
        seq = len(mine) + 1
        value = {"grant": PRESENT, "revoke": ABSENT, "delete": DELETED}.get(kind, step.get("value"))
        auth, prefix, accepted = None, None, None
        own = self.targets[tid]["owner"]
        if own is not None and self.principal[node] != own and self.targets[tid]["kind"] != "grant":
            gt = self.grant_tid.get((self.principal[node], tid))
            cands = [g for g in by_tid.get(gt, ()) if g.value == PRESENT]
            if cands:
                cands.sort(key=lambda g: (len(anc(g.eid)), g.eid))
                auth = (cands[0] if step.get("cite") == "first" else cands[-1]).eid
        if kind == "revoke":
            prefix = []
            for m in self.nodes:
                if self.principal[m] != step["to"]:
                    continue
                seqs = {e.seq for e in by_tid.get(step["of"], ()) if e.author == m}
                if seqs:                                 # owner knows of m
                    k = 0
                    while k + 1 in seqs:
                        k += 1
                    prefix.append((m, k))
            prefix = tuple(prefix)
            new_anc = set(parents)
            for p_ in parents:
                new_anc |= anc(p_)
            judged = {g for g in new_anc if g in {x.eid for x in by_tid.get(tid, ()) if x.value == PRESENT}}
            accepted = frozenset(e.eid for e in by_tid.get(step["of"], ())
                                 if self.principal[e.author] == step["to"] and e.auth in judged)
        return E(tid, f"{node}{i + 1}", node, seq, parents, value, auth, prefix, accepted)


# ---- exploration --------------------------------------------------------------
class Result:
    def __init__(self):
        self.states = 0
        self.violation = None       # (msg, state, extra)
        self.flips_vv = 0           # valid -> void transitions
        self.flips_vv_example = None
        self.flips_v2v = 0          # void -> valid transitions
        self.late_flips = 0         # valid -> void at a node already holding every entry of that target
        self.finals = 0
        self.conflict_finals = 0
        self.coverage = set()
        self.dangling_states = 0
        self.outcomes = set()
        self.finals_map = None


def explore(sc, rules):
    cache = {}
    nodes = sc.nodes
    held_t = {n: sc.held_targets(n, rules) for n in nodes}
    ordered = rules["arrival_order"]
    empty = () if ordered else frozenset()
    init = (tuple(0 for _ in nodes), tuple(empty for _ in nodes))
    parent = {init: None}
    q = deque([init])
    R = Result()
    finals = {}

    def add(h, e):
        return h + (e,) if ordered else h | {e}

    def path(st):
        acts = []
        while parent[st] is not None:
            st, a = parent[st]
            acts.append(a)
        return acts[::-1]

    def fail(msg, st, extra=None):
        if R.violation is None:
            R.violation = (msg, st, extra)

    while q:
        if R.violation and rules.get("stop_on_violation"):
            break                       # controls: BFS already found the shortest counterexample
        st = q.popleft()
        R.states += 1
        pcs, held = st
        allents = set()
        for h in held:
            allents.update(h)
        views = [sc.derive(held[k], rules, cache) for k in range(len(nodes))]
        # successors
        succ = []
        for k, n in enumerate(nodes):
            scr = sc.script.get(n, [])
            if pcs[k] < len(scr):
                step = scr[pcs[k]]
                have = {e.eid for e in held[k]}
                if (all(g in have for g in step.get("after", ()))
                        and not any(g in have for g in step.get("unless", ()))):
                    e = sc.perform(n, pcs[k], step, held[k], rules, cache)
                    if step["op"] == "revoke":
                        seen = sorted(x.seq for x in held[k] if x.tid == step["of"]
                                      and sc.principal[x.author] == step["to"])
                        R.coverage.add(f"{n} revoke prefix={dict(e.prefix)} accepts={sorted(e.accepted)} "
                                       f"owner-held-seqs={seen}")
                    if e.auth:
                        gt = sc.grant_tid.get((sc.principal[n], e.tid))
                        rm = any(x.value == ABSENT and x.tid == gt for x in held[k])
                        R.coverage.add(f"{e.eid} written {'after seeing' if rm else 'before/without seeing'} a removal")
                    npcs = pcs[:k] + (pcs[k] + 1,) + pcs[k + 1:]
                    nheld = held[:k] + (add(held[k], e),) + held[k + 1:]
                    succ.append(((npcs, nheld), f"step  {n}: {step['op']} -> {short(e)}", k))
        pending = False
        for e in sorted(allents, key=lambda e: e.eid):
            for k, n in enumerate(nodes):
                if e.tid in held_t[n] and e not in held[k]:
                    pending = True
                    nheld = held[:k] + (add(held[k], e),) + held[k + 1:]
                    succ.append(((pcs, nheld), f"deliver {e.eid} -> {n}", k))

        # no stall: a target's state depends only on its deps
        for k, n in enumerate(nodes):
            rows, validity = views[k][0], views[k][1]
            for tid in rows:
                d = sc.deps(tid)
                sub = tuple(e for e in held[k] if e.tid in d) if ordered else frozenset(e for e in held[k] if e.tid in d)
                srows, sval = sc.derive(sub, rules, cache)[:2]
                if srows[tid] != rows[tid] or any(sval[e.eid] != validity[e.eid] for e in sub if e.tid == tid):
                    fail(f"NO-STALL: {n}'s state for {tid} changes when unrelated entries are removed", st)
            for tid, t in sc.targets.items():
                if t["kind"] == "edge" and t.get("to") and tid in rows and t["to"] not in rows:
                    R.dangling_states += 1

        if not pending:
            # convergence among nodes holding each target
            for tid in sc.targets:
                hs = [k for k, n in enumerate(nodes) if tid in held_t[n]]
                sig = set()
                for k in hs:
                    rows, validity, by_tid = views[k][:3]
                    sig.add((rows.get(tid), tuple(sorted((e.eid, validity[e.eid]) for e in by_tid.get(tid, ())))))
                if len(sig) > 1:
                    fail(f"CONVERGENCE: nodes holding {tid} disagree after all deliveries", st)
            if all(pcs[k] == len(sc.script.get(n, [])) for k, n in enumerate(nodes)):
                R.finals += 1
                if any(r[1].startswith("CONFLICT") for v in views for r in v[0].values()):
                    R.conflict_finals += 1
                key = frozenset(allents)
                canon = tuple((tuple(sorted(v[0].items())), tuple(sorted(v[1].items()))) for v in views)
                if key in finals and finals[key][0] != canon:
                    fail("ORDER-INDEPENDENCE: same entry set, different derived state", st, finals[key][1])
                finals.setdefault(key, (canon, st))
                v0 = views[0]
                R.outcomes.add(outcome(v0))
                # removal wins oracle, written independently of derive()
                for k, n in enumerate(nodes):
                    _, validity, by_tid, anc = views[k]
                    hk = {e.eid: e for e in held[k]}
                    for w in held[k]:
                        if not w.auth or w.auth not in hk:
                            continue
                        g = hk[w.auth]
                        rems = [r for r in by_tid.get(g.tid, ()) if r.value == ABSENT and g.eid in anc(r.eid)]
                        if rules["mode"] == "v1":
                            excluded = any(w.seq > dict(r.prefix).get(w.author, 0) for r in rems)
                        else:
                            first = [r for r in rems if not any(x.eid in anc(r.eid) for x in rems)]
                            ins = [w.eid in r.accepted for r in first]
                            excluded = bool(first) and not (any(ins) if rules["mode"] == "union" else all(ins))
                        if excluded and validity[w.eid]:
                            fail(f"REMOVAL-WINS: {n} treats {w.eid} valid but removal prefix excludes it", st)
                        if rems and not excluded and g.value == PRESENT and not validity[w.eid]:
                            fail(f"REMOVAL-WINS: {n} voids {w.eid} although removal prefix includes it", st)

        for nst, act, k in succ:
            # monotonic safety at the node whose view changed
            before, after = views[k][1], sc.derive(nst[1][k], rules, cache)[1]
            for eid, ok in before.items():
                if ok and not after[eid]:
                    R.flips_vv += 1
                    tid_ = next(e.tid for e in held[k] if e.eid == eid)
                    if all(x in held[k] for x in allents if x.tid == tid_):
                        R.late_flips += 1
                    if R.flips_vv_example is None:
                        R.flips_vv_example = (st, act, nodes[k], eid)
                elif not ok and after[eid]:
                    R.flips_v2v += 1
            if nst not in parent:
                parent[nst] = (st, act)
                q.append(nst)
    R.finals_map = {k: v[0] for k, v in finals.items()}
    R.path = path
    R.views = lambda st: [sc.derive(st[1][k], rules, cache) for k in range(len(nodes))]
    return R


def outcome(v):
    rows, validity = v[0], v[1]
    vals = " ".join(f"{t}={r[1]}" + ("" if r[2] is None else ("" if r[2] else "(dead)"))
                    for t, r in sorted(rows.items()))
    void = sorted(e for e, ok in validity.items() if not ok)
    return f"{vals} void={void}"


def print_trace(sc, R, st, title):
    print(f"    --- {title} ---")
    for a in R.path(st):
        print(f"      {a}")
    for n, v in zip(sc.nodes, R.views(st)):
        rows, validity = v[0], v[1]
        void = sorted(e for e, ok in validity.items() if not ok)
        rs = "; ".join(f"{t}: heads={list(r[0])} {r[1]}" + ("" if r[2] is None else f" live={r[2]}")
                       for t, r in sorted(rows.items()))
        print(f"      {n}: {rs}  void={void}")


# ---- scenarios ----------------------------------------------------------------
def ent(owner=None, parent=None):
    return dict(kind="entity", owner=owner, parent=parent)


def grant(principal, of, owner):
    return dict(kind="grant", owner=owner, principal=principal, of=of)


def W(tid, value, after=(), cite="latest", unless=()):
    return dict(op="write", tid=tid, value=value, after=after, cite=cite, unless=unless)


def scenarios():
    S = []
    S.append(Scenario("1 concurrent entity write", {"A": "al", "B": "al"},
                      {"X": ent("al")}, {"A": [W("X", "a")], "B": [W("X", "b")]}))
    S.append(Scenario("2a same edge, equal payload", {"A": "al", "B": "bo"},
                      {"e": dict(kind="edge", owner=None)},
                      {"A": [W("e", "P:1")], "B": [W("e", "P:1")]}))
    S.append(Scenario("2b same edge, different payload", {"A": "al", "B": "bo"},
                      {"e": dict(kind="edge", owner=None)},
                      {"A": [W("e", "P:1")], "B": [W("e", "P:2")]}))
    rv = dict(op="revoke", to="bo", of="X")
    gr = dict(op="grant", to="bo", of="X")
    g3 = {"X": ent("al"), "gX": grant("bo", "X", "al")}
    S.append(Scenario("3 revoke vs grantee writes", {"A": "al", "B": "bo", "C": "cy"}, g3,
                      {"A": [gr, dict(rv, after=("B1",))],
                       "B": [W("X", "b1", after=("A1",)), W("X", "b2"), W("X", "b3")]},
                      note="A revokes after seeing >=1 write; B's 3 writes race it"))
    S.append(Scenario("3b revoke, unguarded", {"A": "al", "B": "bo"}, g3,
                      {"A": [gr, rv], "B": [W("X", "b1", after=("A1",)), W("X", "b2"), W("X", "b3")]}))
    S.append(Scenario("4 grantee has two nodes", {"A": "al", "B1": "bo", "B2": "bo"}, g3,
                      {"A": [gr, rv], "B1": [W("X", "p", after=("A1",))], "B2": [W("X", "q", after=("A1",))]}))
    S.append(Scenario("5 third node builds on voidable write", {"A": "al", "B": "bo", "C": "al"}, g3,
                      {"A": [gr, rv], "B": [W("X", "b", after=("A1",))], "C": [W("X", "c", after=("B1",))]}))
    S.append(Scenario("6 edge before target", {"A": "al", "B": "bo", "C": "cy"},
                      {"Y": ent(None), "e": dict(kind="edge", owner=None, to="Y")},
                      {"A": [W("Y", "y")], "B": [W("e", "P:1")]}))
    pc = {"P": ent(None), "K": ent(None, parent="P")}
    S.append(Scenario("7 delete parent vs create child", {"A": "al", "B": "bo", "C": "cy"}, pc,
                      {"A": [W("P", "p"), dict(op="delete", tid="P")], "B": [W("K", "born", after=("A1",))]}))
    S.append(Scenario("7c three-level chain", {"A": "al", "B": "bo", "C": "cy"},
                      {"G": ent(None), "P": ent(None, parent="G"), "K": ent(None, parent="P")},
                      {"A": [W("G", "g"), dict(op="delete", tid="G")],
                       "B": [W("P", "born", after=("A1",)), W("K", "born")]}, hold={"C": {"K"}},
                      note="B creates P then K; C holds only K, so only the holding rule gives it G and P"))
    S.append(Scenario("8 revoke then re-grant", {"A": "al", "B": "bo"}, g3,
                      {"A": [gr, rv, dict(gr), dict(rv)],
                       "B": [W("X", "b1", after=("A1",)), W("X", "b2"), W("X", "b3", after=("A3",), cite="first"),
                             W("X", "b4", after=("A3",))]}))
    S.append(Scenario("9/1p concurrent write, partial holder", {"A": "al", "B": "al", "C": "al"},
                      {"X": ent("al"), "Y": ent("al")},
                      {"A": [W("X", "a")], "B": [W("X", "b")], "C": [W("Y", "c")]}, hold={"C": {"Y"}}))
    S.append(Scenario("9/3p revoke, partial holder", {"A": "al", "B": "bo", "C": "cy"},
                      {"X": ent("al"), "gX": grant("bo", "X", "al"), "Y": ent(None)},
                      {"A": [gr, rv], "B": [W("X", "b1", after=("A1",)), W("X", "b2")], "C": [W("Y", "c")]},
                      hold={"C": {"Y"}}))
    S.append(Scenario("9/7p child-only holder", {"A": "al", "B": "bo", "C": "cy"}, pc,
                      {"A": [W("P", "p"), dict(op="delete", tid="P")], "B": [W("K", "born", after=("A1",))]},
                      hold={"C": {"K"}}))
    S.append(Scenario("9/7q parent-only holder", {"A": "al", "B": "bo", "C": "cy"}, pc,
                      {"A": [W("P", "p"), dict(op="delete", tid="P")], "B": [W("K", "born", after=("A1",))]},
                      hold={"C": {"P"}}))
    # ---- owner with two nodes (A and O are both principal "al") ----
    two = {"A": "al", "O": "al", "B": "bo"}
    S.append(Scenario("O1 concurrent removals", two, g3,
                      {"A": [gr, dict(rv, after=("B1",))], "O": [dict(rv, after=("A1",))],
                       "B": [W("X", "b1", after=("A1",)), W("X", "b2")]},
                      note="A and O both remove A1; each accepts what it held"))
    S.append(Scenario("O2 removal vs concurrent fresh grant", two, g3,
                      {"A": [gr, rv], "O": [dict(gr, after=("A1",))],
                       "B": [W("X", "b1", after=("A1",)), W("X", "b2", after=("O1",))]},
                      note="O re-grants without having seen A's removal"))
    S.append(Scenario("O3 removal vs owner writes", two, g3,
                      {"A": [gr, rv, W("X", "a")], "O": [W("X", "o", after=("A1",))],
                       "B": [W("X", "b1", after=("A1",))]},
                      note="O writes X concurrently with A's removal and with A's own write"))
    S.append(Scenario("O4 sibling builds on unaccepted write", two, g3,
                      {"A": [gr, rv], "O": [W("X", "o", after=("B1",))], "B": [W("X", "b1", after=("A1",))]},
                      note="O builds on B1 possibly before seeing A's removal"))
    S.append(Scenario("O5 grant/remove/grant across owners", two, g3,
                      {"A": [gr, dict(gr, after=("O1",))], "O": [dict(rv, after=("A1",))],
                       "B": [W("X", "b1", after=("A1",)), W("X", "b2"), W("X", "b3", cite="first")]},
                      note="A grants, O removes, A grants again; B cites latest, latest, oldest"))
    S.append(Scenario("O5b grant/remove/grant, unguarded", two, g3,
                      {"A": [gr, dict(gr)], "O": [dict(rv, after=("A1",))],
                       "B": [W("X", "b1", after=("A1",)), W("X", "b2")]},
                      note="A's second grant may be concurrent with O's removal"))
    S.append(Scenario("R1 round-one defect: owner has #2 not #1", {"A": "al", "B": "bo"}, g3,
                      {"A": [gr, dict(rv, after=("B2",))], "B": [W("X", "b1", after=("A1",)), W("X", "b2")]},
                      note="A removes once it holds B2; includes the case where B1 has not arrived"))
    nO = ("O1",)
    S.append(Scenario("Va long-separated owner node", two, g3,
                      {"A": [gr, dict(gr, unless=nO), W("X", "a", after=("B3",), unless=nO)],
                       "O": [dict(rv, after=("A1",))],
                       "B": [W("X", "b1", after=("A2",), unless=nO), W("X", "b2", unless=nO),
                             W("X", "b3", unless=nO)]},
                      note="O removes; A re-grants unaware; B writes 3 under A2, A builds on them; O1 lands last"))
    S.append(Scenario("Vb two concurrent grants, one removal", two, g3,
                      {"A": [gr, dict(rv, unless=("O1",))], "O": [dict(gr, unless=("A1",))],
                       "B": [W("X", "b1", after=("A1",)), W("X", "b2", after=("O1",))]},
                      note="A1 and O1 concurrent grants; A2 removes A1 without having seen O1"))
    S.append(Scenario("Vc remove, re-grant, remove vs third grant", two, g3,
                      {"A": [gr, rv, dict(rv, after=("O1",))], "O": [dict(gr, after=("A2",)), dict(gr, unless=("A3",))],
                       "B": [W("X", "b1", after=("O1",)), W("X", "b2", after=("O2",))]},
                      note="O1 re-grants after A2; A3 removes it; O2 grants again without seeing A3"))
    S.append(Scenario("Vd removal vs grant to another principal", {"A": "al", "O": "al", "B": "bo", "C": "cy"},
                      {"X": ent("al"), "gX": grant("bo", "X", "al"), "gXc": grant("cy", "X", "al")},
                      {"A": [gr, dict(rv, unless=("O1",))], "O": [dict(op="grant", to="cy", of="X")],
                       "B": [W("X", "b1", after=("A1",))], "C": [W("X", "c1", after=("O1",))]},
                      note="grants are keyed per (principal, target), so this is structurally separate"))
    return S


def compare(sc, ra, rb, na, nb):
    common = [k for k in ra.finals_map if k in rb.finals_map]
    diff = [k for k in common if ra.finals_map[k] != rb.finals_map[k]]
    only_a, only_b = ra.outcomes - rb.outcomes, rb.outcomes - ra.outcomes
    print(f"  {na} vs {nb}: {len(diff)}/{len(common)} shared entry sets derive differently; "
          f"outcomes only under {na}: {len(only_a)}, only under {nb}: {len(only_b)}")
    for k in diff[:1]:
        es = ", ".join(short(e) for e in sorted(k, key=lambda e: e.eid))
        print(f"      e.g. entries: {es}")
        for nm, r in ((na, ra), (nb, rb)):
            v = r.finals_map[k][0]
            void = sorted(e for e, ok in v[1] if not ok)
            print(f"        {nm}: " + " ".join(f"{t}={row[1]}" for t, row in v[0]) + f" void={void}")


def main():
    import time
    t0 = time.time()
    intended_ok, caught = True, {k: [] for k in CONTROLS}
    for sc in scenarios():
        print(f"\n== {sc.name}" + (f"  ({sc.note})" if sc.note else ""))
        res = {}
        for rname, rules in RULESETS.items():
            R = res[rname] = explore(sc, rules)
            if R.violation:
                msg, st, extra = R.violation
                print(f"  {rname:22} states={R.states:6}  FAIL  {msg}")
                if rname == INTENDED:
                    intended_ok = False
                if rname in caught:
                    caught[rname].append(sc.name)
                if rname not in caught or len(caught[rname]) == 1 or VERBOSE:
                    print_trace(sc, R, st, "counterexample (shortest)")
                    if extra is not None:
                        print_trace(sc, R, extra, "earlier interleaving, same entry set")
            else:
                print(f"  {rname:22} states={R.states:6}  pass  finals={R.finals} "
                      f"conflict-finals={R.conflict_finals} valid->void={R.flips_vv} (late {R.late_flips}) "
                      f"void->valid={R.flips_v2v}"
                      + (f" dangling-edge-states={R.dangling_states}" if R.dangling_states else ""))
            if rname == INTENDED:
                if VERBOSE or sc.name.startswith("O"):
                    for c in sorted(R.coverage):
                        print(f"      coverage: {c}")
                outs = sorted(R.outcomes)
                print(f"      {len(outs)} distinct final outcomes (node {sc.nodes[0]}):")
                for o in outs[:8 if not VERBOSE else None]:
                    print(f"        {o}")
                if len(outs) > 8 and not VERBOSE:
                    print(f"        ... {len(outs) - 8} more (-v)")
                if R.flips_vv_example:
                    st, act, n, eid = R.flips_vv_example
                    print(f"      first valid->void: at {n}, {eid} after: {' / '.join(R.path(st)[-3:])} / {act}")
        if any(st.get("op") == "revoke" for steps in sc.script.values() for st in steps):
            compare(sc, res["rules-v1"], res["rules-v2"], "v1", "v2")
            compare(sc, res["rules-v2"], res["v2-intersection"], "union", "inter")
            compare(sc, res["rules-v2"], res["rules-v3"], "v2", "v3")
    print("\nnegative controls (under rules-v3) caught in:")
    for k, v in caught.items():
        print(f"  {k}: {v or 'NOT CAUGHT'}")
    print(f"\n{INTENDED}: {'PASS' if intended_ok else 'FAIL'}   runtime {time.time() - t0:.1f}s")
    sys.exit(0 if intended_ok and all(caught.values()) else 1)


if __name__ == "__main__":
    main()
