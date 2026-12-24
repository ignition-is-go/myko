"""The removal of a key, decided by the numbered rounds of rounds.py. Run through rounds.py, group `removal`.

One key forked after e1 into a2, a3 on one branch and b2 on the other. The removal is a strict record with one
version. Its value is the cut, the last accepted entry of each branch: (a, b) with a in 0, 2, 3 and b in 0, 2.
Voters sign receipts for the key's entries until they first promise a round of its removal. The property that rounds.py
does not have is about those receipts, so this model keeps them and leaves out everything the runs there cover:
finished versions, versions above 1, and rounds of the list change (it has one round and one candidate list).

Voter state: the list it holds, the highest round it promised, its votes, its receipts under each list version,
the vote and the receipts it took over at the change, its vote for the change, which carries its latest vote
and its receipts, and whether it stopped signing receipts for the key.
"""
import itertools
from array import array
from collections import deque

CUTS = tuple((a, b) for a in (0, 2, 3) for b in (0, 2))
RECEIPTS = ((2, 0), (3, 0), (0, 2))
NONE = (0, 0)
LV, MB, VOTES, RCPT, TOOK, TRC, CHG, STOP = range(8)


def join(xs):
    xs = list(xs)
    return (max((x[0] for x in xs), default=0), max((x[1] for x in xs), default=0))


def covers(c, x):
    return c[0] >= x[0] and c[1] >= x[1]


def show(c):
    return " and ".join(filter(None, (c[0] and f"a{c[0]}", c[1] and f"b{c[1]}"))) or "e1"


class Removal:
    def __init__(self, nodes, lists, K, m="intended"):
        self.nodes, self.N, self.K, self.m = nodes, len(nodes), K, m
        self.lists = tuple(frozenset(nodes.index(c) for c in cs) for cs in lists)
        sig = {}
        for i in range(self.N):
            sig.setdefault(tuple(i in c for c in self.lists), []).append(i)
        self.classes = [g for g in sig.values() if len(g) > 1]
        self.init = (tuple((1, (1, 0), frozenset(), (NONE, NONE), None, NONE, None, False) for _ in nodes), frozenset())

    def canon(self, s):
        """Sort nodes that sit on the same lists. Every check counts signers and never names one."""
        voters = list(s[0])
        for g in self.classes:
            for i, v in zip(g, sorted((voters[i] for i in g), key=hash)):
                voters[i] = v
        return tuple(voters), s[1]

    def quorums(self, L):
        c = sorted(self.lists[L - 1])
        return [frozenset(q) for q in itertools.combinations(c, len(c) // 2 + 1)]

    def name(self, Q):
        return "".join(self.nodes[i] for i in sorted(Q))

    def latest(self, v):
        ws = [w for w in v[VOTES] if w[0] == v[LV]] + ([v[TOOK]] if v[TOOK] else [])
        return max(ws, default=None)

    def held(self, v):
        """Every receipt that binds this voter: the ones it signed and the ones it took over."""
        return join(v[RCPT] + (v[TRC],))

    def decided(self, s):
        out = set()
        for L in range(1, len(self.lists) + 1):
            for Q in self.quorums(L):
                common = frozenset.intersection(*(s[0][q][VOTES] for q in Q))
                out |= {w for w in common if w[0] == L}
        return out

    def receipted(self, s):
        """Entries covered by receipts of a majority of the voters of one list version."""
        return {(e, L) for L in range(1, len(self.lists) + 1) for Q in self.quorums(L) for e in RECEIPTS
                if all(covers(s[0][q][RCPT][L - 1], e) for q in Q)}

    def inv(self, s):
        cuts = {w[2] for w in self.decided(s)}
        if len(cuts) > 1:
            a, b = sorted(cuts)[:2]
            return f"SPLIT: the removal is decided with the cut at {show(a)} and with the cut at {show(b)}"
        rec = self.receipted(s)
        if {e[0] > 0 for e, _ in rec} == {True, False}:
            return "BOTH-STAND: both branches hold receipts from a majority of voters"
        for c in cuts:
            for e, L in rec:
                if not covers(c, e):
                    return (f"MAJORITY-LOST: the cut at {show(c)} drops {show(e)}, which a majority of list {L} "
                            f"receipted")
        return None

    def succ(self, s, phase="all"):
        voters, props = s
        m, out = self.m, []
        rounds = (self.K,) if phase == "top" else range(1, self.K) if phase == "base" else range(1, self.K + 1)
        top = len(self.lists)

        def put(i, **kw):
            v = list(voters[i])
            for k, x in kw.items():
                v[globals()[k]] = x
            return voters[:i] + (tuple(v),) + voters[i + 1:]

        for i, v in enumerate(voters):
            L, mb, votes, rcpt, took, trc, chg, stop = v
            bit = 1 << i
            if L == 1 and top > 1 and i in self.lists[1]:
                for Q in self.quorums(1):
                    if all(voters[q][CHG] for q in Q):
                        w = max((voters[q][CHG][0] for q in Q if voters[q][CHG][0]), default=None)
                        r = NONE if m == "receipts-not-carried" else join(voters[q][CHG][1] for q in Q)
                        out.append((f"{self.nodes[i]} holds the change signed {self.name(Q)}, takes over the vote {w} "
                                    f"and receipts up to {show(r)}", bit | sum(1 << q for q in Q),
                                    (put(i, LV=2, MB=max(mb, (2, 0)), TOOK=w, TRC=r), props)))
                for j, u in enumerate(voters):
                    if u[LV] == 2:
                        out.append((f"{self.nodes[i]} gets the change from {self.nodes[j]}", bit | 1 << j,
                                    (put(i, LV=2, MB=max(mb, (2, 0)), TOOK=u[TOOK], TRC=u[TRC]), props)))
            if i not in self.lists[L - 1] or chg and L == 1:
                continue
            # Receipts. They stop for good with the first promise for the removal, or with a vote.
            stopped = stop and m not in ("receipt-after-promise", "refuse-at-vote")
            if m == "receipt-after-take-over":
                stopped = mb > (L, 0)
            elif self.latest(v):
                stopped = True
            if phase != "top" and not stopped:
                bound = self.held(v) if m != "ignore-taken-receipts" else rcpt[L - 1]
                for e in RECEIPTS:
                    # One chain, one direction: never the other branch, never backward.
                    if covers(e, bound) and e != rcpt[L - 1]:
                        rc = rcpt[:L - 1] + (e,) + rcpt[L:]
                        out.append((f"{self.nodes[i]} receipts {show(e)} under list {L}", bit,
                                    (put(i, RCPT=rc), props)))
            for w in props:
                pL, n, c = w
                if pL != L or n not in rounds or (L, n) < mb or any(u[:2] == (L, n) for u in votes):
                    continue
                if m == "refuse-at-vote" and not covers(c, self.held(v)):
                    continue
                out.append((f"{self.nodes[i]} signs the cut at {show(c)} in round {n} under list {L}", bit,
                            (put(i, MB=(L, n), VOTES=votes | {w}, STOP=True), props)))
            if L == 1 and top > 1 and phase != "top":
                out.append((f"{self.nodes[i]} signs the change of the list", bit,
                            (put(i, CHG=(self.latest(v), self.held(v)), MB=max(mb, (2, 0))), props)))
        for L in range(1, top + 1):
            for n in rounds:
                if any(p[:2] == (L, n) for p in props) and m != "round-two-cuts":
                    continue
                for Q in self.quorums(L):
                    if not all(voters[q][LV] == L and not (L == 1 and voters[q][CHG]) for q in Q):
                        continue
                    seen = [w for q in Q for w in [u for u in voters[q][VOTES] if u[0] == L] + [voters[q][TOOK]]
                            if w and w[:2] < (L, n)]
                    if L > 1 and m != "old-vote-over-receipt" and any(voters[q][RCPT][L - 1] != NONE for q in Q):
                        # Its signer held a finished change that carried no vote for this removal.
                        seen = [w for w in seen if w[0] == L]
                    need = join(self.held(voters[q]) for q in Q)
                    if seen and m != "round-free":
                        cuts = (max(seen)[2],)
                    elif m in ("cut-ignores-receipts", "refuse-at-vote"):
                        cuts = CUTS
                    else:
                        cuts = [c for c in CUTS if covers(c, need)]
                    vs = list(voters)
                    for q in Q:
                        vs[q] = vs[q][:MB] + (max(vs[q][MB], (L, n)),) + vs[q][MB + 1:STOP] + (True,)
                    for c in cuts:
                        if (L, n, c) not in props:
                            out.append((f"{self.name(Q)} promise round {n} under list {L} and show receipts up to "
                                        f"{show(need)}, which proposes the cut at {show(c)}", sum(1 << q for q in Q),
                                        (tuple(vs), props | {(L, n, c)})))
        return out

    def premise(self, s, S):
        """The live set holds a majority of the newest list. If the change was signed, it must also be able to
        learn it: a live node holds it, or a majority of the old list that signed it is alive."""
        voters = s[0]
        alive = [i for i in range(self.N) if S >> i & 1]

        def maj(L):
            return any(all(S >> q & 1 for q in Q) for Q in self.quorums(L))
        if len(self.lists) == 1 or not any(v[CHG] for v in voters):
            return maj(1)
        return maj(2) and (any(voters[i][LV] == 2 for i in alive)
                           or any(all(S >> q & 1 and voters[q][CHG] for q in Q) for Q in self.quorums(1)))


def check(model, cap=0, capped=Exception, live=True):
    """Every state for safety. With `live`, the highest round is reserved for the live set, as in rounds.py.
    A run without `live` sorts interchangeable nodes, and walks a trace again without sorting."""
    order, parent, ids = [model.init], [None], {model.init: 0}

    def trace(k):
        out = []
        while parent[k]:
            k, lab = parent[k]
            out.append(lab)
        return out[::-1]

    def replay(k):
        path = [k]
        while parent[path[-1]]:
            path.append(parent[path[-1]][0])
        cur, labels = model.init, []
        for want in path[-2::-1]:
            lab, cur = next((lab, t) for lab, _, t in model.succ(cur) if model.canon(t) == order[want])
            labels.append(lab)
        return model.inv(cur), labels

    def add(t, i, lab):
        t = t if live else model.canon(t)
        if t not in ids:
            ids[t] = len(order)
            order.append(t)
            parent.append((i, lab))
            if cap and len(order) > cap:
                raise capped(len(order))
        return ids[t]
    i = 0
    while i < len(order):
        msg = model.inv(order[i])
        if msg:
            return (len(order), *((msg, trace(i)) if live else replay(i)))
        for lab, _, t in model.succ(order[i], "base" if live else "all"):
            add(t, i, lab)
        i += 1
    if not live:
        return len(order), None, None
    nbase, i = len(order), 0
    into = {}
    while i < len(order):
        if i >= nbase:
            msg = model.inv(order[i])
            if msg:
                return len(order), msg, trace(i)
        for lab, need, t in model.succ(order[i], "top"):
            j = add(t, i, lab)
            into.setdefault(j, array("q")).extend((i, need))
        i += 1
    done = [k for k in range(len(order)) if model.decided(order[k])]
    worst = None
    for S in range(1, 1 << model.N):
        good = bytearray(len(order))
        stack = list(done)
        for k in stack:
            good[k] = 1
        while stack:
            e = into.get(stack.pop(), ())
            for x in range(0, len(e), 2):
                if not good[e[x]] and e[x + 1] & ~S == 0:
                    good[e[x]] = 1
                    stack.append(e[x])
        for k in range(nbase):
            if worst and k >= worst[0]:
                break
            if not good[k] and model.premise(order[k], S):
                worst = (k, S)
                break
    if worst:
        k, S = worst
        return (len(order), f"STUCK: with only {model.name(i for i in range(model.N) if S >> i & 1)} alive, no "
                f"continuation decides the removal", trace(k))
    return len(order), None, None


ONE = dict(nodes="ABC", lists=("ABC",))
TWO = dict(nodes="ABCD", lists=("ABC", "BCD"))
SMALL = dict(nodes="ABC", lists=("AB", "BC"))
# name -> (arguments, live, mutations)
SCENARIOS = {
    "removal: ABC, rounds 1-3": (dict(K=3, **ONE), True, (
        "refuse-at-vote", "receipt-after-promise", "cut-ignores-receipts", "round-free", "round-two-cuts")),
    "removal: AB to BC, rounds 1-2": (dict(K=2, **SMALL), True, (
        "receipts-not-carried", "ignore-taken-receipts")),
    "removal: ABC to BCD, round 1": (dict(K=1, **TWO), False, ("receipts-not-carried", "ignore-taken-receipts",
                                                              "receipt-after-take-over", "old-vote-over-receipt")),
}
