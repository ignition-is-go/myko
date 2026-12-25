"""The removal of a key, decided by the numbered rounds of rounds.py. Run through rounds.py, group `removal`.

One key forked after e1 into a2 (and a3 where a scenario asks for it) on one branch and b2 on the other. The removal is
a strict record with one version. Its value is the cut, the last accepted entry of each branch: (a, b) with 0 for none.
The property that rounds.py does not have is about receipts, so this model keeps them and leaves out what the runs
there cover: versions above 1, acceptances, and rounds of the change of the list (one candidate for each change, so
every round would carry the same value). With `fin` a node may hold the finished removal without having voted for it.
`signers` names nodes that sign receipts while they are on no list. The sentences on receipts bind voters, so such a
node signs any receipt.

Like rounds.py it does what a literal reader does. Promises, votes, receipts and list votes are messages that are never
removed. RULES names the sentence part each mutation drops.

Voter state: the list it holds, the highest round it promised there, its kept vote, the receipts that bind it with the
newest list version one of them was signed under, whether it stopped signing receipts for the key, its votes for
changes of the list, what each change it moved with carried (and whether it passed over that list), every message it
sent, and whether it holds the finished removal.
"""
import itertools

NONE = ((0, 0), 0)
L_, P, W, HELD, STOP, CHG, MOVED, READ, PROM, VOTES, PROPS, RCPT, FIN = range(13)
E = frozenset()
FRESH = (1, 0, None, NONE, False, None, (), None, E, E, E, E, False)

RULES = {
    "refuse-at-vote": (7, "a voter never refuses a cut for a receipt that only it knows"),
    "receipts-add": (12, "receipts under two list versions do not add up"),
    "receipts-not-carried": (10, "the vote for a change carries the receipts"),
    "carry-own-receipts": (10, "receipts taken over are carried on"),
    "ignore-taken-receipts": (12, "receipts taken over bind like its own"),
    "receipt-after-freeze": (10, "a voter that signed a change signs no receipt under the old list"),
    "receipt-other-branch": (12, "a voter receipts one branch only"),
    "receipts-not-shown": (13, "a promise for a removal shows the receipts"),
    "receipt-after-promise": (14, "receipts for the key stop at the promise"),
    "receipt-after-take-over": (14, "receipts for the key stop at a vote taken over"),
    "receipt-after-finished": (14, "receipts for the key stop at the finished removal, also without a vote"),
    "any-signer-voids": (15, "only the receipt of a voter of that list version voids an older vote"),
    "torn-receipts": (4, "nothing happens between reading the receipts and writing the promise"),
    "cut-ignores-receipts": (14, "a free cut covers every receipt shown"),
    "old-votes-count": (15, "a receipt under a newer list voids older votes"),
    "only-current-list": (15, "the receipt may be from any list newer than the vote, not the current one alone"),
    "free-choice": (6, "a shown vote binds the proposer"),
    "two-in-a-round": (7, "one cut for each round"),
    "vote-no-promise": (7, "signing in a round promises it"),
}


def join(xs):
    xs = list(xs)
    return (max((x[0] for x in xs), default=0), max((x[1] for x in xs), default=0))


def bind(hs):
    """Receipts put together: what they cover, and the newest list version one of them was signed under."""
    hs = list(hs)
    return join(h[0] for h in hs), max((h[1] for h in hs), default=0)


def covers(c, x):
    return c[0] >= x[0] and c[1] >= x[1]


def show(c):
    return " and ".join(filter(None, (c[0] and f"a{c[0]}", c[1] and f"b{c[1]}"))) or "e1"


def put(v, **kw):
    v = list(v)
    for k, x in kw.items():
        v[globals()[k]] = x
    return tuple(v)


class Removal:
    def __init__(self, nodes, lists, K, drop=(), deep=False, signers="", fin=False):
        self.nodes, self.N, self.K, self.drop = nodes, len(nodes), K, frozenset(drop)
        assert self.drop <= RULES.keys(), self.drop
        self.signers, self.fin = frozenset(nodes.index(c) for c in signers), fin
        self.lists = tuple(frozenset(nodes.index(c) for c in cs) for cs in lists)
        a = (2, 3) if deep else (2,)
        self.entries = tuple((x, 0) for x in a) + ((0, 2),)
        self.cuts = tuple((x, y) for x in (0,) + a for y in (0, 2))
        sig = {}
        for i in range(self.N):
            sig.setdefault(tuple(i in c for c in self.lists), []).append(i)
        self.classes = [g for g in sig.values() if len(g) > 1]
        self.bad = None
        self.init = (FRESH,) * self.N

    def quorums(self, L):
        c = sorted(self.lists[L - 1])
        return [frozenset(q) for q in itertools.combinations(c, len(c) // 2 + 1)]

    def name(self, Q):
        return "".join(self.nodes[i] for i in sorted(Q))

    def rounds(self, L, phase):
        k = self.K.get(L, 1) if isinstance(self.K, dict) else self.K
        return (k,) if phase == "top" else range(1, k) if phase == "base" else range(1, k + 1)

    def decided(self, s):
        return {w[2] for L in range(1, len(self.lists) + 1) for Q in self.quorums(L)
                for w in frozenset.intersection(*(s[q][VOTES] for q in Q)) if w[0] == L}

    def receipted(self, s):
        """Entries that the receipts of a majority of one list's voters cover."""
        any_list = "receipts-add" in self.drop
        return {e for L in range(1, len(self.lists) + 1) for Q in self.quorums(L) for e in self.entries
                if all(any((r[0] == L or any_list) and covers(r[1], e) for r in s[q][RCPT]) for q in Q)}

    def inv(self, s):
        cuts, rec = self.decided(s), self.receipted(s)
        if len(cuts) > 1:
            return "SPLIT: the removal is decided with the cut at " + " and at ".join(map(show, sorted(cuts)))
        if {e[0] > 0 for e in rec} == {True, False}:
            return "BOTH-STAND: both branches hold receipts from a majority of voters"
        for c in cuts:
            for e in rec:
                if not covers(c, e):
                    return f"MAJORITY-LOST: the cut at {show(c)} drops {show(e)}, which a majority receipted"
        return None

    def succ(self, s, phase="all"):
        D, nm, out, top = self.drop, self.nodes, [], phase == "top"

        def go(label, need, i, v):
            out.append((label, need | 1 << i, s[:i] + (v,) + s[i + 1:]))

        def mask(Q):
            return sum(1 << q for q in Q)

        for i, me in enumerate(s):
            L = me[L_]
            held = me[HELD]
            if self.fin and not me[FIN]:
                for j, u in enumerate(s):
                    if u[FIN]:
                        go(f"{nm[i]} gets the finished removal from {nm[j]}", 1 << j, i, put(me, FIN=True))
                for LL in range(1, len(self.lists) + 1):
                    for Q in self.quorums(LL):
                        if any(w[0] == LL for w in frozenset.intersection(*(s[q][VOTES] for q in Q))):
                            go(f"{nm[i]} holds the removal finished, signed {self.name(Q)}", mask(Q), i,
                               put(me, FIN=True))
            if L < len(self.lists) and any(i in c for c in self.lists[L:]):
                found = {}
                for Q in self.quorums(L):
                    if all(s[q][CHG] and s[q][L_] == L or len(s[q][MOVED]) >= L and s[q][MOVED][L - 1][2]
                           for q in Q if not top) and all(s[q][CHG] and s[q][L_] == L for q in Q if top):
                        cs = [s[q][CHG] if s[q][L_] == L else s[q][MOVED][L - 1][2] for q in Q]
                        w = max((c[0] for c in cs if c[0]), default=None)
                        found[w, bind(c[1] for c in cs), any(c[2] for c in cs), mask(Q)] = f"signed {self.name(Q)}"
                if top:
                    for j, u in enumerate(s):
                        if u[L_] > L:
                            found[u[MOVED][L - 1][:2] + (u[FIN], 1 << j)] = f"from {nm[j]}"
                for (w, r, named, need), how in found.items():
                    if "receipts-not-carried" in D:
                        r = NONE
                    if i not in self.lists[L] or self.signers:
                        # It may pass over this list. It then learns nothing from the change and never acts under it.
                        go(f"{nm[i]} passes over list {L + 1}", need, i,
                           put(me, L_=L + 1, P=0, CHG=None, MOVED=me[MOVED] + ((w, r, me[CHG], True),), READ=None))
                    if named and not me[FIN]:
                        continue
                    keep = max((x for x in (me[W], w) if x), default=None)
                    go(f"{nm[i]} moves to list {L + 1} {how}, which carries the vote {w} and receipts up to "
                       f"{show(r[0])} of list {r[1]}", need, i,
                       put(me, L_=L + 1, P=0, W=keep, HELD=bind((held, r)), CHG=None,
                           MOVED=me[MOVED] + ((w, r, me[CHG], False),), READ=None))
            if me[MOVED] and me[MOVED][-1][3]:
                continue
            if i in self.signers and i not in self.lists[L - 1] and any(i in c for c in self.lists[L:]) and not top:
                for e in self.entries:
                    if not any(r[0] == L and covers(r[1], e) for r in me[RCPT]):
                        go(f"{nm[i]}, no voter, receipts {show(e)} under list {L}", 0, i, put(
                            me, HELD=bind((held, (e, L if "any-signer-voids" in D else 0))), RCPT=me[RCPT] | {(L, e)}))
            if i not in self.lists[L - 1] or me[CHG] and "receipt-after-freeze" not in D:
                continue

            # Receipts. They stop for good at the first promise for the removal, or at a vote, own or taken over.
            stopped = me[STOP] and "receipt-after-promise" not in D
            if me[W] and not ("receipt-after-take-over" in D and me[W] not in me[VOTES]):
                stopped = True
            if me[FIN] and "receipt-after-finished" not in D:
                stopped = True
            if not top and not stopped:
                bound = held[0]
                if "ignore-taken-receipts" in D:
                    bound = join(r[1] for r in me[RCPT])
                if "receipt-other-branch" in D:
                    bound = (0, 0)
                for e in self.entries:
                    if covers(e, bound) and (L, e) not in me[RCPT] and not any(
                            r[0] == L and covers(r[1], e) for r in me[RCPT]):
                        go(f"{nm[i]} receipts {show(e)} under list {L}", 0, i,
                           put(me, HELD=bind((held, (e, L))), RCPT=me[RCPT] | {(L, e)}))
            if me[CHG]:
                continue

            if "torn-receipts" in D and me[READ] is None:
                go(f"{nm[i]} reads its receipts for a promise", 0, i, put(me, READ=held))
            for n in self.rounds(L, phase):
                if n > me[P]:
                    r = NONE if "receipts-not-shown" in D else me[READ] or held
                    go(f"{nm[i]} promises round {n} under list {L}, showing {me[W]} and receipts up to {show(r[0])} of "
                       f"list {r[1]}", 0, i, put(
                           me, P=n, STOP=True, PROM=me[PROM] | {(L, n, me[W], r, me[FIN])}, READ=None))

            for o, u in enumerate(s):
                for w in u[PROPS]:
                    if o != i and w[0] == L and w[1] in self.rounds(L, phase) and self.may_sign(me, w):
                        go(f"{nm[i]} signs the cut at {show(w[2])} in round {w[1]} under list {L}", 1 << o, i,
                           self.signed(me, w))
            self.propose(s, i, me, L, phase, go, mask)

            if L < len(self.lists):
                r, open_vote = held, None if me[FIN] else me[W]
                if "carry-own-receipts" in D:
                    r = bind((e, LL) for LL, e in me[RCPT])
                go(f"{nm[i]} signs the change to list {L + 1}, carrying {open_vote} and receipts up to {show(r[0])} of "
                   f"list {r[1]}{' and naming the finished removal' if me[FIN] else ''}", 0, i,
                   put(me, CHG=(open_vote, r, me[FIN]), READ=None))
        return out

    def may_sign(self, v, w):
        kept = v[W]
        if v[FIN] or w[1] < v[P] or w in v[VOTES]:
            return False
        if "refuse-at-vote" in self.drop and not covers(w[2], v[HELD][0]):
            return False
        return not kept or w[:2] != kept[:2] or "two-in-a-round" in self.drop

    def signed(self, v, w):
        p = v[P] if "vote-no-promise" in self.drop else max(v[P], w[1])
        return put(v, W=w, P=p, STOP=True, VOTES=v[VOTES] | {w}, READ=None)

    def propose(self, s, i, me, L, phase, go, mask):
        D = self.drop
        for n in self.rounds(L, phase):
            if any(o != i and w[:2] == (L, n) for o, u in enumerate(s) for w in u[PROPS]):
                continue
            for Q in self.quorums(L):
                rs = [r for q in Q for r in s[q][PROM] if r[:2] == (L, n)]
                if i not in Q or len(rs) < len(Q) or any(r[4] for r in rs):
                    continue
                need, newest = bind(r[3] for r in rs)
                votes = [r[2] for r in rs if r[2]]
                if "only-current-list" in D and newest < L:
                    newest = 0
                if "old-votes-count" not in D:
                    votes = [w for w in votes if w[0] >= newest]
                if votes and "free-choice" not in D:
                    cuts = (max(votes)[2],)
                elif "cut-ignores-receipts" in D:
                    cuts = self.cuts
                else:
                    cuts = [c for c in self.cuts if covers(c, need)]
                for c in cuts:
                    w = (L, n, c)
                    if self.may_sign(me, w):
                        go(f"{self.nodes[i]} proposes and signs the cut at {show(c)} in round {n} under list {L}, on "
                           f"the promises of {self.name(Q)}, which show receipts up to {show(need)}", mask(Q), i,
                           put(self.signed(me, w), PROPS=me[PROPS] | {w}))

    def premise(self, s, S):
        """As in rounds.py: a majority of the list that a majority in S works under, and of every later list that
        somebody voted for."""
        alive = [i for i in range(self.N) if S >> i & 1]
        newest = max(v[L_] + bool(v[CHG]) for v in s)

        def many(L, of):
            return 2 * len([i for i in of if i in self.lists[L - 1]]) > len(self.lists[L - 1])
        at = [L for L in range(1, newest + 1) if many(L, [i for i in alive if s[i][L_] >= L])]
        return bool(at) and all(many(L, alive) for L in range(max(at) + 1, newest + 1))

    def done(self, s):
        return (1 << self.N) - 1 if self.decided(s) else 0


ONE = dict(nodes="ABC", lists=("ABC",))
SMALL = dict(nodes="ABC", lists=("AB", "BC"))
TWO = dict(nodes="ABCD", lists=("ABC", "BCD"))
JOIN = dict(nodes="AR", lists=("A", "A", "R"), signers="R")
DEMOTED = dict(nodes="AR", lists=("AR", "A", "AR"), signers="R")
JOIN3 = dict(nodes="ABR", lists=("AB", "AB", "BR"), signers="R")
CHAIN = dict(nodes="ABC", lists=("A", "B", "C"))
BACK = dict(nodes="ABCD", lists=("ABC", "ACD", "A"))
# name -> (arguments, live, mutations)
SCENARIOS = {
    "removal: ABC, rounds 1-2, receipts to a3": (dict(K=2, deep=True, **ONE), False, (
        "receipt-after-promise", "receipts-not-shown", "cut-ignores-receipts", "two-in-a-round", "torn-receipts",
        "receipt-other-branch")),
    "removal: ABC, rounds 1-3": (dict(K=3, **ONE), False, ("free-choice", "vote-no-promise")),
    "removal: live, ABC, rounds 1-3": (dict(K=3, **ONE), True, ("refuse-at-vote",)),
    "removal: live, AB to BC, rounds 1-2": (dict(K=2, **SMALL), True, ()),
    "removal: ABC to BCD, round 1": (dict(K=1, **TWO), False, (
        "receipts-not-carried", "ignore-taken-receipts", "receipt-after-take-over", "old-votes-count", "receipts-add",
        "receipt-after-freeze")),
    "removal: A to B to C, rounds 1-2": (dict(K=2, **CHAIN), False, ("carry-own-receipts", "receipts-not-carried")),
    "removal: R signs receipts, then votes, A to A to R": (dict(K=2, fin=True, **JOIN), False, ("any-signer-voids",)),
    "removal: R signs receipts, then votes, AB to AB to BR": (dict(K={1: 1, 2: 1, 3: 1}, fin=True, **JOIN3), False, (
        "any-signer-voids",)),
    "removal: R votes, signs receipts, votes, AR to A to AR": (dict(K=1, fin=True, **DEMOTED), False, ()),
    "removal: the finished removal held, AB to C": (dict(
        K=2, fin=True, nodes="ABC", lists=("AB", "C")), False, ("receipt-after-finished",)),
    "removal: the finished removal held, ABC to BCD": (dict(K={1: 1, 2: 0}, fin=True, **TWO), False, (
        "receipt-after-finished",)),
    # No round of the removal under the second list. Such a round only adds votes that bind (inferred).
    "removal: ABC to ACD to A, no round under ACD": (dict(K={2: 0}, **BACK), False, (
        "only-current-list", "old-votes-count")),
}
