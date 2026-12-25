#!/usr/bin/env python3
"""Model checks of strict commit by numbered rounds, with changes of the node list.

Standard library only, one thread. Run:  python3 rounds.py [-v] [--filter=TEXT] [group ...]

The protocol is stated in ROUNDS.md beside this file. This model does what a
literal reader of those sentences does, and nothing else. RULES names every
sentence part that can be dropped, with the number of its sentence. A run with
a name dropped does what a reader of the text without that part may do.

One owner has a node list (a strict record whose version is the list version)
and one other strict record R with versions 1..V. A voter is what it keeps on
disk plus every message it ever sent. A message is never removed, so it may
arrive late, twice, after the voter moved on, or never. A restart changes
nothing, because nothing is kept off disk (dropping that is a mutation).
Every interleaving is explored breadth first.

Kinds of run:
  safe   every state. SPLIT and LIST-SPLIT.
  live   from every state reached without the reserved highest round, and for
         every set S of live nodes that meets the premise, some continuation
         in which only S acts ends with a member of S holding the finished
         top version of R. S may use only what its members keep on disk and
         messages of the reserved round. A failure is STUCK. The states counted
         are the starts and the states on the continuations found.
  bad    one voter signs anything. SPLIT is expected, and must be provable.
  record every candidate finished record against a literal table.
"""
import itertools
import resource
import sys
import time
from array import array

import level
import removal

VERBOSE = "-v" in sys.argv
FILTER = next((a[9:] for a in sys.argv if a.startswith("--filter=")), "")

# What each droppable rule says, and the sentence of ROUNDS.md that says it.
RULES = {
    "restart-rounds": (5, "a promise counts only under the list version it names"),
    "promise-in-memory": (3, "the promised round is on disk"),
    "vote-in-memory": (3, "the kept vote is on disk"),
    "round-before-list": (3, "the list version is compared before the round"),
    "torn-promise": (4, "nothing happens between reading the kept vote and writing the promise"),
    "torn-vote": (4, "nothing happens between checking a vote and writing it"),
    "torn-carry": (4, "nothing happens between reading what a list vote carries and writing that vote"),
    "sign-below-promise": (5, "a voter signs nothing below its promise"),
    "show-own-only": (5, "a promise shows a vote that was taken over"),
    "hash-only": (5, "a vote is shown with the whole change"),
    "below-missing": (3, "a vote is shown, carried and proposed with the finished version below it"),
    "minority-promises": (6, "a majority promised"),
    "free-choice": (6, "a shown vote for the version binds the proposer"),
    "take-lowest": (6, "it is the highest shown vote that binds"),
    "proposer-exempt": (7, "the proposer's own vote obeys the voter's rules"),
    "two-in-a-round": (7, "a voter signs one change for each version in a round"),
    "vote-no-promise": (7, "signing in a round promises it"),
    "refuse-second": (7, "a voter may sign again in a higher round"),
    "mixed-rounds": (8, "the votes of a decision are of one round"),
    "sole-voter-skips": (6, "a sole voter is no exception to sentence 6"),
    "list-free-choice": (9, "a change of the list obeys sentence 6"),
    "list-below-promise": (9, "a change of the list obeys sentence 5"),
    "list-no-rounds": (9, "a change of the list has rounds"),
    "list-refuse-second": (9, "a voter may sign a change of the list again in a higher round"),
    "no-acceptance": (9, "the new list answered first"),
    "added-by-majority": (9, "each added voter answered, not only a majority of the new list"),
    "no-freeze": (10, "a voter that signed a change signs nothing else under the old list"),
    "carry-nothing": (10, "the vote for a change carries the kept votes"),
    "carry-own": (10, "a vote taken over is carried like its own"),
    "no-names": (10, "finished versions are named"),
    "frozen-no-promise": (10, "a voter that signed a change still promises rounds of the change"),
    "version-first": (11, "votes are ordered by version before list version and round"),
    "serves-old-list": (11, "a voter that moved signs nothing under an older list"),
    "tables-dropped": (11, "the tables are kept until every voter of the new list signed under it"),
    "tables-dropped-early": (11, "a node that only holds a newer change, and has not moved with it, keeps the tables"),
    "held-not-signed": (11, "a voter that holds a finished change and has not moved signs that change again"),
    "above-held": (11, "a voter signs a list version only under the list version just below it"),
    "first-form": (11, "a node may move with any finished form of the change, not only the first it was given"),
    "minority-change": (11, "a voter moves only with a finished change"),
    "move-again": (11, "a voter moves once to each list version"),
    "names-not-held": (11, "a voter moves only once it holds what the change names"),
    "removed-not-held": (11, "a node that is not on the new list moves only once it holds what the change names"),
    "take-lower": (11, "a voter takes over the highest carried vote"),
}
# Not in the text. "replace-own" is the earlier wording, by which the carried vote replaces the voter's own one, "even
# when none is carried". Both wordings pass, so the text has the one that never loses a vote.
VARIANTS = {"replace-own"}
CAP = int(next((a[6:] for a in sys.argv if a.startswith("--cap=")), "0"))
PATH, P, W, FIN, LP, LW, ACC, READ, PROM, VOTES, PROPS, LPROM, LVOTES, LPROPS, HOLDS = range(15)
E = frozenset()
FRESH = ((), 0, None, 0, 0, None, False, None, E, E, E, E, E, E, E)


class Capped(Exception):
    pass


def tag(msg):
    return msg.split(":")[0] if msg else ""


def put(v, **kw):
    v = list(v)
    for k, x in kw.items():
        v[globals()[k]] = x
    return tuple(v)


class Rounds:
    """One scenario. `drop` is the set of rules left out."""
    returns = frozenset()       # a voter that returns as an added voter, though the list has it already (Restored)
    accept_from = 2             # the first list version whose change needs acceptances in this run

    def __init__(self, nodes, base, cands=None, V=1, K=2, KL=1, vals=("x", "z"), drop=(), fin=True, accept=False,
                 premise="majorities", bad=None, can=(), safety=True, lost=(), hold=0):
        """hold: how many finished changes, or forms of one, a node may hold for any time before it moves."""
        self.nodes, self.N = nodes, len(nodes)
        ix = {c: i for i, c in enumerate(nodes)}
        self.base = frozenset(ix[c] for c in base)
        self.cands = {L: tuple(frozenset(ix[c] for c in c1) for c1 in cs) for L, cs in (cands or {}).items()}
        self.V, self.K, self.KL, self.vals, self.drop = V, K, KL, vals, frozenset(drop)
        assert self.drop <= RULES.keys() | VARIANTS, self.drop - RULES.keys()
        self.fin, self.accept, self.prem, self.safety = fin, accept, premise, safety
        self.bad = None if bad is None else ix[bad]
        self.can = frozenset(can)
        self.lost, self.hold = frozenset(ix[c] for c in lost), hold
        assert not (hold and len(self.cands) > 1 and any(len(c) > 1 for L, c in self.cands.items() if L == 2))
        sig = {}
        for i in range(self.N):
            if i != self.bad:
                sig.setdefault((i in self.base,) + tuple(i in c for L in sorted(self.cands) for c in self.cands[L]),
                               []).append(i)
        self.classes = [g for g in sig.values() if len(g) > 1]
        self.later = {L: frozenset().union(*(c for LL, cs in self.cands.items() if LL > L for c in cs))
                      for L in range(1, len(self.cands) + 2)}
        self._q = {}
        self.init = (FRESH,) * self.N

    def name(self, group):
        return "".join(self.nodes[i] for i in sorted(group))

    def content(self, path, L):
        return self.base if L == 1 else self.cands[L][path[L - 2][0]]

    def quorums(self, content):
        if content not in self._q:
            c = sorted(content)
            self._q[content] = [frozenset(q) for q in itertools.combinations(c, len(c) // 2 + 1)]
        return self._q[content]

    def rounds(self, K, L, phase):
        k = K.get(L, 1) if isinstance(K, dict) else K
        if isinstance(k, tuple):            # these rounds only
            return k
        return (k,) if phase == "top" else range(1, k) if phase == "base" else range(1, k + 1)

    # ---- sentence 11: the order of votes ---------------------------------------------------------
    def pos(self, w):
        if w is None:
            return (0, 0, 0)
        if "version-first" in self.drop:
            return w[1:3]
        if "round-before-list" in self.drop:
            return (w[0], w[2], w[1])
        return w[:3]

    def high(self, ws):
        """The highest of some votes. Two values at one place exist only when a rule is broken or a voter lies.
        Either may then be taken, so the caller gets all of them."""
        ws = {w for w in ws if w is not None}
        if not ws:
            return [None]
        pick = min if "take-lowest" in self.drop else max
        top = self.pos(pick(ws, key=self.pos))
        return sorted(w for w in ws if self.pos(w) == top)

    def may_sign(self, v, w):
        """Sentence 7, the part about the voter's own disk."""
        _, L, n, _ = w
        kept = v[W]
        if n < v[P] and "sign-below-promise" not in self.drop:
            return False
        if v[FIN] >= w[0]:
            return False
        if "refuse-second" in self.drop and kept and kept[0] == w[0]:
            return False
        if "two-in-a-round" in self.drop:
            return w not in v[VOTES]
        return not kept or w[:3] != kept[:3]

    def signed(self, v, w):
        """The voter's disk after it signed w. The finished version below came with the proposal (sentence 7)."""
        fin = max(v[FIN], w[0] - 1) if self.fin and "below-missing" not in self.drop else v[FIN]
        p = v[P] if "vote-no-promise" in self.drop else max(v[P], w[2])
        return put(v, W=w, P=p, FIN=fin, VOTES=v[VOTES] | {w})

    def shows(self, v):
        """Sentence 5: the kept vote."""
        if "show-own-only" in self.drop and v[W] and v[W] not in v[VOTES]:
            return None
        return v[W]

    def carries(self, v):
        """Sentence 10: the kept vote if its version is not finished here, and the newest finished version."""
        w = v[W]
        if "carry-nothing" in self.drop:
            return None, 0
        if "carry-own" in self.drop and w and w not in v[VOTES]:
            w = max(v[VOTES], key=self.pos, default=None)
        return w if w and v[FIN] < w[0] else None, 0 if "no-names" in self.drop else v[FIN]

    def below(self, w):
        """Sentence 3: a whole vote brings the finished version below it."""
        return w[0] - 1 if w and self.fin and "below-missing" not in self.drop else 0

    def changes(self, s, path, L, top):
        """{(candidate, vote carried, version named, nodes that must be alive): how} for every finished change from
        list L, seen by a node that knows the lists in path. Each majority that signed it is one way."""
        found, tally, here = {}, {}, self.content(path, L)
        lists = [e[0] for e in path[:L - 1]]
        moved = {c: sum(len(v[PATH]) >= L and [e[0] for e in v[PATH][:L]] == lists + [c] for i, v in enumerate(s)
                        if i in new) for c, new in enumerate(self.cands[L + 1])}
        early = "tables-dropped-early" in self.drop
        for q in here:
            if early and top and any(h[0] == L + 1 for h in s[q][HOLDS]):
                continue
            for w in ((s[q][LW],) if top else s[q][LVOTES]):
                if w and w[0] == L:
                    tally.setdefault(w[1:3], {}).setdefault(q, []).append(w[3:])
        for (n, c), by in tally.items():
            for Q in ([frozenset((q,)) for q in by] if "minority-change" in self.drop else self.change_quorums(here)):
                if Q <= by.keys():
                    for pick in itertools.product(*(by[q] for q in sorted(Q))):
                        named = max(p[1] for p in pick)
                        took = [p[0] for p in pick]
                        for w in took if "take-lower" in self.drop else self.high(took):
                            found[c, w, named, sum(1 << q for q in Q)] = f"signed {self.name(Q)} in round {n}"
        if top:
            for j, u in enumerate(s):
                if [e[0] for e in u[PATH][:L - 1]] != lists[:len(u[PATH])] or early and any(
                        h[0] == L + 1 for h in u[HOLDS]):
                    continue
                have = [h[1:] for h in u[HOLDS] if h[0] == L]
                if len(u[PATH]) == L:       # a node that moved on to a newer list dropped the tables of this one
                    have.append(u[PATH][L - 1])
                for h in have:
                    if not all(self.signed_above(s[i], L) for i in self.cands[L + 1][h[0]]):
                        found[h + (1 << j,)] = f"from {self.nodes[j]}"
        if "tables-dropped" in self.drop:
            found = {k: h for k, h in found.items() if 2 * moved[k[0]] <= len(self.cands[L + 1][k[0]])}
        return found

    def signed_above(self, v, L):
        """Everybody can see that this voter moved past list L: it signed something under a newer list."""
        return (any(r[0] > L for r in v[PROM]) or any(w[1] > L for w in v[VOTES])
                or any(r[0] > L for r in v[LPROM]) or any(w[0] > L for w in v[LVOTES]))

    def change_quorums(self, content):
        return self.quorums(content)

    # ---- what is decided -------------------------------------------------------------------------
    def decided(self, s):
        """({list version: {candidate}}, {(version, value): (list version, round, signers)})."""
        lists, contents = {}, {1: {self.base}}
        for L in sorted(self.cands):
            tally = {}
            for q, v in enumerate(s):
                for w in v[LVOTES]:
                    if w[0] == L - 1:       # only a vote of `above-held` names the list it was signed under
                        tally.setdefault((w[1:3], w[5] if len(w) > 5 else L - 1), set()).add(q)
            for ((n, c), under), qs in tally.items():
                if any(Q <= qs for cont in contents.get(under, ()) for Q in self.change_quorums(cont)):
                    lists.setdefault(L, set()).add(c)
            here = set(lists.get(L, ()))
            if "minority-change" in self.drop:
                here |= {v[PATH][L - 2][0] for v in s if len(v[PATH]) >= L - 1}
            contents[L] = {self.cands[L][c] for c in here}
        tally = {}
        for q, v in enumerate(s):
            for w in v[VOTES]:
                k = ((w[0], w[1], 0, w[3]) if "mixed-rounds" in self.drop else w)
                tally.setdefault(k, set()).add(q)
        out = {}
        for (v, L, n, x), qs in tally.items():
            for cont in contents.get(L, ()):
                if 2 * len(qs & cont) > len(cont):
                    out[v, x] = (L, n, qs & cont)
        return lists, out

    def inv(self, s):
        if not self.safety:
            return None
        lists, recs = self.decided(s)
        for L, cs in lists.items():
            if len(cs) > 1:
                return f"LIST-SPLIT: list version {L} is decided as " + " and as ".join(
                    self.name(self.cands[L][c]) for c in sorted(cs))
        seen = {}
        for (v, x), (L, n, qs) in sorted(recs.items()):
            if v in seen:
                y, L1, n1, q1 = seen[v]
                return (f"SPLIT: version {v} is decided as {y} (list {L1} round {n1} signed {self.name(q1)}) and as "
                        f"{x} (list {L} round {n} signed {self.name(qs)})")
            seen[v] = (x, L, n, qs)
        return None

    def proof(self, s):
        """Signatures that prove the dishonest voter's fault, whoever holds them."""
        b = s[self.bad]
        for a in b[VOTES]:
            for w in b[VOTES]:
                if a[:3] == w[:3] and a != w:
                    return f"its two votes at version {w[0]}, list {w[1]}, round {w[2]}"
            for L, n, shown, _ in b[PROM]:
                if a[1] == L and a[2] < n and self.pos(a) > self.pos(shown):
                    return f"its promise of round {n} hides its vote of round {a[2]}"
            for L, _, _, opened, named in b[LVOTES]:
                if a[1] == L and self.pos(a) > self.pos(opened) and named < a[0]:
                    return f"its vote for the change of list {L} hides its vote of round {a[2]}"
        return None

    # ---- steps -----------------------------------------------------------------------------------
    def succ(self, s, phase="all"):
        """[(label, nodes that must be alive, state)]."""
        D, N, nm, out, top = self.drop, self.N, self.nodes, [], phase == "top"
        lv = [len(v[PATH]) + 1 for v in s]

        def go(label, need, i, v):
            out.append((label, need | 1 << i, s[:i] + (v,) + s[i + 1:]))

        def mask(Q):
            return sum(1 << q for q in Q)

        virgin = not any(v[VOTES] for v in s)
        free = self.vals[:1] if virgin else self.vals
        for i, me in enumerate(s):
            if i in self.lost:              # it answers once at most, and is then gone
                if "answer" in self.can and not me[ACC]:
                    go(f"{nm[i]} accepts the next list", 0, i, put(me, ACC=True))
                continue
            L = lv[i]
            mine = self.content(me[PATH], L)

            # Any node learns a finished version, from its votes or from a holder.
            if self.fin:
                for v in range(me[FIN] + 1, self.V + 1):
                    for j in range(N):
                        if s[j][FIN] == v:
                            go(f"{nm[i]} gets finished version {v} from {nm[j]}", 1 << j, i, put(me, FIN=v))
                    tally = {}
                    for q, u in enumerate(s):
                        for w in ((u[W],) if top else u[VOTES]):
                            if w and w[0] == v:
                                tally.setdefault(w, set()).add(q)
                    for w, qs in tally.items():
                        conts = {self.content(u[PATH], w[1]) for u in s if len(u[PATH]) >= w[1] - 1}
                        for Q in {Q for c in conts for Q in self.quorums(c) if Q <= qs}:
                            go(f"{nm[i]} holds finished version {v}={w[3]} signed {self.name(Q)}", mask(Q), i,
                               put(me, FIN=v))

            # Sentence 11: move to the next list version.
            for LL in {L, L - 1} if "move-again" in D and L > 1 else {L}:
                if LL + 1 not in self.cands or phase == "all" and i not in self.later[LL]:
                    continue        # in a safe run a node that is on no later list never signs again, moved or not
                found = self.changes(s, me[PATH], LL, top)
                if self.hold and LL == L and not top:
                    for c, w, named, need in found:
                        h = (L, c, w, named)
                        if h not in me[HOLDS] and len(me[HOLDS]) < (1 if "first-form" in D else self.hold):
                            go(f"{nm[i]} holds the finished change to list {L + 1}, which carries {w} and names "
                               f"version {named}, and has not moved", need, i, put(me, HOLDS=me[HOLDS] | {h}))
                    for c in {h[1] for h in me[HOLDS] if h[0] == L} if L + 2 in self.cands else ():
                        for c2, w, named, need in self.changes(s, me[PATH] + ((c, None, -1),), L + 1, top):
                            if (L + 1, c2, w, named) not in me[HOLDS] and len(me[HOLDS]) < self.hold:
                                go(f"{nm[i]} holds the finished change to list {L + 2}, which carries {w} and names "
                                   f"version {named}, and has not moved", need, i,
                                   put(me, HOLDS=me[HOLDS] | {(L + 1, c2, w, named)}))
                if "first-form" in D and me[HOLDS]:
                    found = {k: how for k, how in found.items() if (L,) + k[:3] in me[HOLDS]}
                for (c, w, named, need), how in found.items():
                    member = i in self.cands[LL + 1][c]
                    if max(me[FIN], self.below(w)) < named and "names-not-held" not in D and (
                            member or "removed-not-held" not in D):
                        continue
                    if LL < L:
                        if me[PATH][LL - 1] != (c, w, named):
                            continue
                        go(f"{nm[i]} gets the change to list {L} again and applies it again", need, i,
                           put(me, P=0, W=w, LP=0, LW=None))
                        continue
                    keep = w if "replace-own" in D else max((me[W], w), key=self.pos)
                    fin = max(me[FIN], self.below(w))
                    go(f"{nm[i]} moves to list {L + 1} = {self.name(self.cands[L + 1][c])} {how}, which carries {w} "
                       f"and names version {named}", need, i,
                       put(me, PATH=me[PATH] + ((c, w, named),), P=0, W=keep, FIN=fin, LP=0, LW=None, READ=None,
                           HOLDS=frozenset(h for h in me[HOLDS] if h[0] > L)))
                # The newest list it holds may be two versions on. It then moves there with that change alone.
                # The change between is needed to know its voters. It is kept in history, and only its tables go.
                known = {(k[0], 0) for k in found} if not top else {(k[0], k[3]) for k in found} | {
                    (u[PATH][L - 1][0], 1 << j) for j, u in enumerate(s) if len(u[PATH]) > L
                    and [e[0] for e in u[PATH][:L - 1]] == [e[0] for e in me[PATH]]}
                for c, by in known if LL == L and L + 2 in self.cands else ():
                    path = me[PATH] + ((c, None, -1),)
                    for (c2, w, named, need), how in self.changes(s, path, L + 1, top).items():
                        need |= by
                        if max(me[FIN], self.below(w)) >= named:
                            go(f"{nm[i]} moves past list {L + 1} to list {L + 2} = {self.name(self.cands[L + 2][c2])} "
                               f"{how}, which carries {w} and names version {named}", need, i,
                               put(me, PATH=path + ((c2, w, named),), P=0, W=max((me[W], w), key=self.pos),
                                   FIN=max(me[FIN], self.below(w)), LP=0, LW=None, READ=None, HOLDS=E))

            if self.accept and i in self.later[L] and not me[ACC]:
                go(f"{nm[i]} accepts the next list", 0, i, put(me, ACC=True))
            if i not in mine:
                continue
            if i == self.bad:
                self.lies(s, i, me, L, phase, go, free)
            frozen = me[LW] is not None and "no-freeze" not in D

            if "promise-in-memory" in D and me[P]:
                go(f"{nm[i]} restarts without its promise", 0, i, put(me, P=0))
            if "vote-in-memory" in D and me[W]:
                go(f"{nm[i]} restarts without its kept vote", 0, i, put(me, W=None))

            if not frozen:
                # Sentences 4 and 5: promise a round and show the kept vote.
                if "torn-promise" in D and me[READ] is None and self.shows(me) is None:
                    go(f"{nm[i]} reads its kept vote for a promise", 0, i, put(me, READ=("p", self.shows(me))))
                for n in self.rounds(self.K, L, phase):
                    if n > me[P]:
                        shown = self.shows(me)
                        keep = me[READ]
                        if keep and keep[0] == "p":
                            shown, keep = keep[1], None
                        go(f"{nm[i]} promises round {n} under list {L}, showing {shown} and finished {me[FIN]}", 0, i,
                           put(me, P=n, PROM=me[PROM] | {(L, n, shown, me[FIN])}, READ=keep))

                # Sentence 7: sign a proposal. The proposer signed it first.
                if me[READ] and me[READ][0] == "v":
                    w = me[READ][1]
                    go(f"{nm[i]} writes and sends its vote for v{w[0]}={w[3]} in round {w[2]}", 0, i,
                       put(self.signed(me, w), P=max(me[P], w[2]), READ=None))
                for o, u in enumerate(s):
                    if o == i:
                        continue
                    for w in u[PROPS]:
                        if w[1] != L or w[2] not in self.rounds(self.K, L, phase) or not self.may_sign(me, w):
                            continue
                        if "torn-vote" in D and me[READ] is None:
                            go(f"{nm[i]} checks v{w[0]}={w[3]} in round {w[2]} and has not signed yet", 0, i,
                               put(me, READ=("v", w)))
                        go(f"{nm[i]} signs v{w[0]}={w[3]} in round {w[2]} under list {L}", 1 << o, i,
                           self.signed(me, w))
                    for w in u[PROPS] if "serves-old-list" in D else ():
                        if w[1] < L and i in self.content(me[PATH], w[1]) and self.may_sign(put(me, P=0), w):
                            go(f"{nm[i]}, at list {L}, signs v{w[0]}={w[3]} in round {w[2]} under list {w[1]}", 1 << o,
                               i, put(me, VOTES=me[VOTES] | {w}))

                # Sentence 6: propose, with its own vote.
                self.propose(s, i, me, L, mine, phase, go, free, mask)

            # Sentences 9 and 10: the change of the list.
            if "above-held" in D and len(mine) == 1 and any(h[0] == L for h in me[HOLDS]):
                # A sole voter's own promise is a majority, so no other promise is left out here.
                for c in range(len(self.cands.get(L + 2, ()))):
                    if not any(len(w) > 5 for w in me[LVOTES]):
                        go(f"{nm[i]} signs list version {L + 2} = {self.name(self.cands[L + 2][c])} under list {L}, "
                           f"after the list version {L + 1} that it holds", 0, i,
                           put(me, LVOTES=me[LVOTES] | {(L + 1, 1, c, None, 0, L)}))
            if L + 1 in self.cands and not ("held-not-signed" in D and any(h[0] == L for h in me[HOLDS])):
                self.change(s, i, me, L, mine, phase, go, mask)
        return out

    def propose(self, s, i, me, L, mine, phase, go, free, mask):
        D, nm = self.drop, self.nodes
        for n in self.rounds(self.K, L, phase):
            if any(o != i and w[1:3] == (L, n) for o, u in enumerate(s) for w in u[PROPS]):
                continue            # the round is another proposer's (sentence 2)
            by = {q: [r for r in s[q][PROM] if r[1] == n and (r[0] == L or "restart-rounds" in D and r[0] < L)]
                  for q in mine}
            if "sole-voter-skips" in D and len(mine) == 1:
                by[i] = [(L, n, None, me[FIN])]
            if not by[i]:
                continue
            groups = [frozenset((i,))] if "minority-promises" in D else [Q for Q in self.quorums(mine) if i in Q]
            seen = set()
            for Q in groups:
                for rs in itertools.product(*(by[q] for q in sorted(Q))):
                    fin = max(me[FIN], *(r[3] for r in rs))
                    v = fin + 1
                    if v > self.V:
                        continue
                    for h in self.high(r[2] for r in rs if r[2] and r[2][0] == v):
                        bound = h and "free-choice" not in D
                        for x in (h[3],) if bound else free:
                            w = (v, L, n, x)
                            base = put(me, FIN=fin)
                            if w in me[PROPS]:
                                continue
                            if "proposer-exempt" in D:
                                if w in me[VOTES] or any(a[:3] == w[:3] for a in me[VOTES]):
                                    continue
                            elif not self.may_sign(base, w):
                                continue
                            need = [mask(Q)]
                            if bound and "hash-only" in D:
                                need = [mask(Q) | 1 << j for j, u in enumerate(s)
                                        if u[W] and (u[W][0], u[W][3]) == (v, x) and u[W] in u[VOTES]]
                            t = self.signed(base, w)
                            t = put(t, PROPS=me[PROPS] | {w})
                            for m in need:
                                if (w, m) not in seen:
                                    seen.add((w, m))
                                    go(f"{nm[i]} proposes and signs v{v}={x} in round {n} under list {L}, on the "
                                       f"promises of {self.name(Q)}", m, i, t)

    def change(self, s, i, me, L, mine, phase, go, mask):
        D, nm, cs = self.drop, self.nodes, self.cands[L + 1]
        rounds = self.rounds(self.KL, L, phase)
        if "torn-carry" in D and me[LW] is None and me[READ] is None:
            go(f"{nm[i]} reads what its vote for a change will carry", 0, i, put(me, READ=("c",) + self.carries(me)))

        def sign(n, c, label, need, props=E):
            if n < me[LP] and "list-below-promise" not in D or any(w[:2] == (L, n) for w in me[LVOTES]):
                return
            if me[LW] and (n <= me[LW][1] and "list-below-promise" not in D or "list-refuse-second" in D):
                return
            if self.accept and L + 1 >= self.accept_from and "no-acceptance" not in D and (
                    2 * sum(s[q][ACC] for q in cs[c]) <= len(cs[c])
                    or "added-by-majority" not in D and not all(s[q][ACC] for q in cs[c] - mine | self.returns)):
                return
            opened, named = me[READ][1:] if me[READ] and me[READ][0] == "c" else self.carries(me)
            w = (L, n, c, opened, named)
            go(f"{nm[i]} {label} {self.name(cs[c])} in round {n}, carrying {opened} and naming {named}", need, i,
               put(me, LP=max(me[LP], n), LW=w, LVOTES=me[LVOTES] | {w}, LPROPS=me[LPROPS] | props, READ=None))

        if len(cs) == 1 or "list-no-rounds" in D:
            # With one candidate every proposal has the same value, so the promises could only forbid.
            for n in (1,) if "list-no-rounds" in D else rounds:
                if "list-no-rounds" in D and (me[LW] or phase == "top"):
                    continue
                for c in range(len(cs)):
                    sign(n, c, "signs the change to", 0)
            return
        for n in rounds:
            if n > me[LP] and not (me[LW] and "frozen-no-promise" in D):
                go(f"{nm[i]} promises round {n} of the change of list {L}, showing {me[LW] and me[LW][1:3]}", 0, i,
                   put(me, LP=n, LPROM=me[LPROM] | {(L, n, me[LW] and me[LW][1:3])}))
            owners = [o for o, u in enumerate(s) for w in u[LPROPS] if w[:2] == (L, n)]
            for o in owners:
                for w in s[o][LPROPS]:
                    if w[:2] == (L, n) and o != i:
                        sign(n, w[2], "signs the change to", 1 << o)
            if owners:
                continue
            done = set()
            for Q in self.quorums(mine):
                rs = [r for q in Q for r in s[q][LPROM] if r[:2] == (L, n)]
                if i not in Q or len(rs) < len(Q):
                    continue
                h = max((r[2] for r in rs if r[2]), default=None)
                for c in (h[1],) if h and "list-free-choice" not in D else range(len(cs)):
                    if (c, mask(Q)) not in done:
                        done.add((c, mask(Q)))
                        sign(n, c, f"proposes, on the promises of {self.name(Q)}, and signs the change to", mask(Q),
                             frozenset(((L, n, c),)))

    def lies(self, s, i, me, L, phase, go, free):
        """What the dishonest voter may do beyond the rules. double: sign two changes in one round, as voter and as
        proposer. late: sign below its promise or after it signed a change of the list. hide: show or carry
        nothing. invent: show a vote it never had a right to."""
        nm = self.nodes[i] + " (dishonest)"
        rounds = self.rounds(self.K, L, phase)
        for o, u in enumerate(s):
            for w in u[PROPS]:
                if w[1] == L and w[2] in rounds and w not in me[VOTES]:
                    if any(a[:3] == w[:3] for a in me[VOTES]) and "double" not in self.can:
                        continue
                    if (w[2] < me[P] or me[LW]) and "late" not in self.can:
                        continue
                    go(f"{nm} signs v{w[0]}={w[3]} in round {w[2]}", 0, i,
                       put(me, VOTES=me[VOTES] | {w}, W=max(w, me[W] or (0,)), P=max(me[P], w[2])))
        if "double" in self.can:
            for w in me[PROPS]:
                for x in self.vals:
                    a = w[:3] + (x,)
                    if a not in me[PROPS] and a[1] == L and self.allowed(s, i, L, a):
                        go(f"{nm} proposes v{a[0]}={x} too in its round {a[2]}", 0, i,
                           put(me, PROPS=me[PROPS] | {a}, VOTES=me[VOTES] | {a}))
        if "hide" in self.can and me[W]:
            for n in rounds:
                if n > me[P]:
                    go(f"{nm} promises round {n} and hides its vote", 0, i,
                       put(me, P=n, PROM=me[PROM] | {(L, n, None, 0)}))
            if L + 1 in self.cands and not me[LW]:
                w = (L, 1, 0, None, 0)
                go(f"{nm} signs the change of the list and hides its vote", 0, i,
                   put(me, LW=w, LVOTES=me[LVOTES] | {w}))
        if "invent" in self.can:
            for n in rounds:
                if n > me[P]:
                    for r in range(1, n):
                        for x in free:
                            go(f"{nm} promises round {n} and shows an invented vote for {x} in round {r}", 0, i,
                               put(me, P=n, PROM=me[PROM] | {(L, n, (1, L, r, x), 0)}))
        if "false-name" in self.can and L + 1 in self.cands and not me[LW]:
            w = (L, 1, 0, None, self.V + 1)
            go(f"{nm} signs the change of the list and names a version that does not exist", 0, i,
               put(me, LW=w, LVOTES=me[LVOTES] | {w}))

    def allowed(self, s, i, L, a):
        """Do some promises for this round bear out this proposal? Every voter checks that (sentence 7)."""
        for Q in self.quorums(self.content(s[i][PATH], L)):
            for rs in itertools.product(*([r for r in s[q][PROM] if r[:2] == (L, a[2])] for q in sorted(Q))):
                for h in self.high(r[2] for r in rs):
                    if not h or h[0] < a[0] or h[0] == a[0] and h[3] == a[3]:
                        return True
        return False

    # ---- the liveness premise --------------------------------------------------------------------
    def premise(self, s, S):
        alive = frozenset(i for i in range(self.N) if S >> i & 1)

        def holds(c):
            return 2 * len(alive & c) > len(c)
        if alive & self.lost:
            return False
        if self.prem == "new-lost":             # the old list alone, whatever was signed
            return self.base <= alive
        if self.prem == "old-majority":         # any majority of the old list, whatever was signed
            return holds(self.base)
        if self.prem == "old-may-leave":        # a majority of the newest list anyone voted for, only
            newest = max([1] + [w[0] + 1 for v in s for w in v[LVOTES]])
            return holds(self.base if newest == 1 else self.cands[newest][0])
        # A majority of every list somebody voted for, from the newest list that a majority of its voters moved to.
        # Those that moved need not be alive.
        conts = {1: {self.base}}
        for v in s:
            for w in v[LVOTES]:
                conts.setdefault(w[0] + 1, set()).add(self.cands[w[0] + 1][w[2]])
        at = [L for L, cs in conts.items() for c in cs
              if 2 * len([i for i in c if len(s[i][PATH]) >= L - 1 and self.content(s[i][PATH], L) == c]) > len(c)]
        return all(holds(c) for L, cs in conts.items() if L >= max(at) for c in cs)

    def done(self, s):
        """The nodes that hold the finished top version, as a bit set."""
        return sum(1 << i for i, v in enumerate(s) if i != self.bad and v[FIN] >= self.V)


# =============================================================================
# restore: a voter put back to an older backup (ROUNDS.md, "A voter restored from a backup"; not in the sentences)
# =============================================================================
RESTORE_RULES = {
    "restore-unnoticed": ("restore", "a voter shown its own signature that its journal lacks signs nothing more"),
    "restore-noticed-late": ("restore", "the peers that saw the lost signatures are reached before it signs"),
    "restore-own-vote": ("restore", "the change by which it returns is decided without it"),
    "restore-any-change": ("restore", "it returns with the change that names its new admission, not with any change"),
    "restore-key-alone": ("restore", "of two voters the one that is left signs beside the recovery key"),
}


class Restored(Rounds):
    """B's disk may be saved once and put back once, at any time. What B sent stays with the others. Then B is shown
    at once every signature that the backup lacks (`marked` False), or the restore tool marked its journal (`marked`
    True), and it signs nothing until it moves with a change that the others signed after its new acceptance. In
    `restore-noticed-late` only a peer that B answers shows what that peer received itself. The list version `back` is
    the one that names B's new admission. `key`: a recovery key signs that change in the place of B."""

    def __init__(self, marked=False, drop=(), back=2, key=False, **kw):
        super().__init__(accept=True, **kw)
        self.accept_from, self.key = back, key
        self.rule, self.marked, self.b = frozenset(drop), marked, self.nodes.index("B")
        assert self.rule <= RESTORE_RULES.keys()
        self.returns = frozenset((self.b,))
        self.classes = [[i for i in g if i != self.b] for g in self.classes]
        self.init = (FRESH + (None, 0, False),) * self.N    # the backup, 1 restored and 2 returned, saw B's signature

    def succ(self, s, phase="all"):
        b, out, sent = self.b, [], (PROM, VOTES, PROPS, LPROM, LVOTES, LPROPS)
        B = s[b]
        for label, need, t in super().succ(s, phase):
            i = next(k for k in range(self.N) if t[k] is not s[k])
            v = t[i]
            if i != b:
                if need >> b & 1 and not B[16]:
                    v = v[:17] + (True,)
            elif not B[16]:
                if v[ACC] and not B[ACC]:       # the acceptance that names its new start id
                    continue
            elif B[16] == 1:
                if len(v[PATH]) > len(B[PATH]) and (
                        len(v[PATH]) >= self.accept_from - 1 or "restore-any-change" in self.rule):
                    v = v[:16] + (2, v[17])
                elif any(v[f] != B[f] for f in sent) and not self.signs(s, need, v[LVOTES] != B[LVOTES]):
                    continue
            out.append((label, need, s[:i] + (v,) + s[i + 1:]))
        if not B[16]:
            if B[15] is None:
                out.append(("B's disk is saved", 1 << b, s[:b] + (B[:15] + (B[:15],) + B[16:],) + s[b + 1:]))
            elif self.marked or any(B[15][f] != B[f] for f in sent):
                old = B[15][:PROM] + B[PROM:HOLDS] + (B[15][HOLDS], None, 1, False)
                out.append(("B is restored from the backup", 1 << b, s[:b] + (old,) + s[b + 1:]))
        return out

    def change_quorums(self, content):
        if self.key:
            return [frozenset((self.b,)) if "restore-key-alone" in self.rule else content - {self.b}]
        return super().change_quorums(content)

    def signs(self, s, need, change):
        if "restore-unnoticed" in self.rule:
            return True
        if "restore-noticed-late" in self.rule:
            others = [u[17] for i, u in enumerate(s) if i != self.b and (need == 1 << self.b or need >> i & 1)]
            return not (all if need == 1 << self.b else any)(others)
        return change and bool(self.rule & {"restore-own-vote", "restore-key-alone"})


RESTORES = {
    "B restored, shown its signatures": (
        dict(V=1, K={1: 2, 2: 1}, fin=False, nodes="ABC", base="ABC", cands={2: ("ABC",)}),
        ("restore-unnoticed", "restore-noticed-late", "restore-own-vote")),
    "B restored, marked by the tool": (
        dict(marked=True, V=1, K={1: 2, 2: 1}, fin=False, nodes="ABC", base="ABC", cands={2: ("ABC",)}), ()),
    "B restored to before a change of the list": (
        dict(marked=True, back=3, V=1, K={1: 0, 2: 2, 3: 1}, fin=False, nodes="ABC", base="ABC",
             cands={2: ("ABC",), 3: ("ABC",)}), ("restore-any-change",)),
    "B of two restored, A and a recovery key, AB to BC": (
        dict(marked=True, key=True, hold=9, V=1, K={1: 2, 2: 1}, nodes="ABC", base="AB", cands={2: ("BC",)}),
        ("restore-key-alone",)),
}


class Space:
    """The states of one run. A voter is numbered once and a state is one integer, so nothing is compared by hash
    alone."""
    BITS = 24

    def __init__(self, model, sort):
        self.m, self.sort, self.ids, self.voters = model, sort, {}, []
        self.index, self.order, self.parent = {}, [], array("i")
        self.add(model.init, -1)

    def pack(self, s):
        ids = []
        for v in s:
            k = self.ids.get(v)
            if k is None:
                k = self.ids[v] = len(self.voters)
                self.voters.append(v)
            ids.append(k)
        if self.sort:
            for g in self.m.classes:
                for i, k in zip(g, sorted(ids[i] for i in g)):
                    ids[i] = k
        out = 0
        for k in ids:
            out = out << self.BITS | k
        return out

    def state(self, k):
        x, out = self.order[k], []
        for _ in range(self.m.N):
            out.append(self.voters[x & (1 << self.BITS) - 1])
            x >>= self.BITS
        return tuple(out[::-1])

    def add(self, s, parent):
        """(number, new)."""
        x = self.pack(s)
        k = self.index.get(x)
        if k is not None:
            return k, False
        k = self.index[x] = len(self.order)
        self.order.append(x)
        self.parent.append(parent)
        if CAP and k > CAP:
            raise Capped(k)
        return k, True

    def trace(self, k, phase=lambda k: "all"):
        """The path to state k, walked again without sorting, so that names stay fixed. (labels, state)."""
        path = [k]
        while self.parent[path[-1]] >= 0:
            path.append(self.parent[path[-1]])
        cur, labels = self.m.init, []
        for at, want in zip(path[:0:-1], path[-2::-1]):
            label, cur = next((a, t) for a, _, t in self.m.succ(cur, phase(at)) if self.pack(t) == self.order[want])
            labels.append(label)
        return labels, cur


def bfs_safe(model):
    sp = Space(model, True)
    found, i = None, 0
    while i < len(sp.order):
        s = sp.state(i)
        for _, _, t in model.succ(s):
            k, new = sp.add(t, i)
            if not new:
                continue
            msg = model.inv(t)
            if msg and model.bad is None:
                labels, real = sp.trace(k)
                return len(sp.order), model.inv(real), labels
            if msg:
                if not model.proof(t):
                    return len(sp.order), "NOT-FOUND: " + msg[7:] + ", and no signatures prove a fault", sp.trace(k)[0]
                if found is None:
                    labels, real = sp.trace(k)
                    found = f"FOUND: {model.inv(real)[7:]}. Proof of fault: {model.proof(real)}", labels
        i += 1
    if model.bad is not None:
        return (len(sp.order), *(found or ("NO-SPLIT: the dishonest voter never split a version", [])))
    return len(sp.order), None, None


def bfs_live(model):
    """Every state reached without the reserved rounds is a start. For each start and each live set that meets the
    premise, search what the live nodes can do alone until one holds the finished version. The search stops at the
    first way that works, and is exhaustive when there is none. Starts are taken in breadth-first order, so the first
    failure has the shortest trace."""
    sp = Space(model, False)
    i = 0
    while i < len(sp.order):
        for _, _, t in model.succ(sp.state(i), "base"):
            k, new = sp.add(t, i)
            msg = model.inv(t) if new else None
            if msg:
                return len(sp.order), msg, trace_live(sp, k)
        i += 1
    good = [set() for _ in range(1 << model.N)]
    for k, x in enumerate(sp.order):
        s = sp.state(k)
        for S in range(1, 1 << model.N):
            if x in good[S] or not model.premise(s, S):
                continue
            if not finishes(model, sp, s, x, S, good[S]):
                live = model.name(i for i in range(model.N) if S >> i & 1)
                return len(sp.order), (f"STUCK: with only {live} alive, no continuation finishes the "
                                       f"version"), trace_live(sp, k)
    return len(sp.order) + sum(map(len, good)), None, None


def finishes(model, sp, s, x, S, good):
    """Can the live set S alone finish from s? Every state on the way that works is added to good."""
    def steps(s):
        return iter([t for _, need, t in model.succ(s, "top") if need & ~S == 0])
    path, at, seen = [x], [steps(s)], {x}
    if model.done(s) & S:
        good.add(x)
        return True
    while at:
        t = next(at[-1], None)
        if t is None:
            at.pop()
            path.pop()
            continue
        y = sp.pack(t)
        if y in good or model.done(t) & S:
            good.add(y)
            good.update(path)
            return True
        if y not in seen:
            seen.add(y)
            path.append(y)
            at.append(steps(t))
    return False


def trace_live(sp, k):
    path = [k]
    while sp.parent[path[-1]] >= 0:
        path.append(sp.parent[path[-1]])
    return [next(a for a, _, t in sp.m.succ(sp.state(at), "base") if sp.pack(t) == sp.order[want])
            for at, want in zip(path[:0:-1], path[-2::-1])]


# =============================================================================
# climb: how high can one hostile node push a round number? (sentence 2)
# =============================================================================
CLIMB_RULES = {"any-number": (2, "a voter refuses a number more than one above its own")}


def climb(rule, voters=3, top=9, requests=6):
    """Each voter keeps the highest number it promised. A hostile node may send `requests` requests with any number up
    to `top`, the last one there is. LOCKED: no majority is left that could promise a higher number to an honest
    proposer. Under the sentence every request raises one voter by at most one."""
    first = (0,) * voters
    seen, todo = {first: ()}, [first]
    for s in todo:
        free = sum(n < top for n in s)
        if 2 * free <= voters:
            return len(seen), f"LOCKED: the voters are at {s}, and {top} is the last number", list(seen[s])
        if len(seen[s]) == requests:
            continue
        for q in range(voters):
            for n in range(s[q] + 1, (s[q] + 1 if rule else top) + 1):
                t = tuple(sorted(s[:q] + (n,) + s[q + 1:]))
                if t not in seen:
                    seen[t] = seen[s] + (f"a voter at {s[q]} promises number {n}",)
                    todo.append(t)
    return len(seen), None, None


# =============================================================================
# record: what a finished record must carry (a receiver that was not there)
# =============================================================================
# Plain record: a header (list version, round, hash) and votes. Each of A, B,
# C, D, E and the receipt-only signer N is absent, or signed the header, or
# signed another round, another hash or another list version. List 1 = A, B, C.
# List 2 = B, C, D, E (four voters, so exactly half is a distinct case).
# Change record: from list 1 to list 2. Each list-1 voter and N is absent, or
# signed the change with its carried votes, or without them, or in another
# round, or for another list. Each list-2 voter and N is absent, or accepted
# the new list, or accepted another list.
R_LISTS = {1: "ABC", 2: "BCDE"}
R_MIN_MAJ = {1: ("AB", "AC", "BC"), 2: ("BCD", "BCE", "BDE", "CDE")}      # literal
RECORD_MUT = {
    "mix-rounds": (8, "the votes are of one round"),
    "mix-hashes": (8, "the votes are of one hash"),
    "other-list": (8, "the votes are of one list version"),
    "count-non-voter": (8, "only voters of that list count"),
    "half-counts": (8, "a majority is more than half"),
    "no-carried": (1, "the signature of a list vote covers what it carries"),
    "no-new-accept": (9, "the change carries acceptances"),
    "added-missing": (9, "the change carries the acceptance of each added voter"),
    "old-minority": (9, "a majority of the current list signed"),
    "new-minority": (9, "the acceptances are from a majority"),
    "accept-other-list": (9, "an acceptance names the list"),
}


def record_accept(L, votes, m):
    """votes: {signer: kind}. The receiver's check of a plain record under list version L."""
    voters = R_LISTS[L]
    ok = 0
    for signer, kind in votes.items():
        if signer not in voters and m != "count-non-voter":
            return False
        if kind == "round" and m != "mix-rounds" or kind == "hash" and m != "mix-hashes" \
                or kind == "list" and m != "other-list":
            return False
        ok += 1
    return ok * 2 >= len(voters) if m == "half-counts" else ok * 2 > len(voters)


def change_accept(old, new, m):
    """old: {signer: kind} votes of list 1. new: {signer: kind} acceptances of list 2."""
    ok = 0
    for signer, kind in old.items():
        if signer not in R_LISTS[1]:
            return False
        if kind == "bare" and m != "no-carried" or kind in ("round", "other"):
            return False
        ok += 1
    if ok * 2 <= len(R_LISTS[1]) and m != "old-minority":
        return False
    if m == "no-new-accept":
        return True
    ok = 0
    for signer, kind in new.items():
        if signer not in R_LISTS[2]:
            return False
        if kind == "other" and m != "accept-other-list":
            return False
        ok += 1
    if m != "added-missing" and not set(R_LISTS[2]) - set(R_LISTS[1]) <= set(new):
        return False
    return ok * 2 > len(R_LISTS[2]) or m == "new-minority"


def record_check(m):
    n = 0
    kinds = (None, "good", "round", "hash", "list")
    for L in (1, 2):
        for pick in itertools.product(kinds, repeat=6):
            votes = {s: k for s, k in zip("ABCDEN", pick) if k}
            n += 1
            want = (all(k == "good" for k in votes.values()) and set(votes) <= set(R_LISTS[L])
                    and any(set(x) <= set(votes) for x in R_MIN_MAJ[L]))
            if record_accept(L, votes, m) != want:
                return n, (f"RECORD: a record under list {L} with votes {votes} "
                           f"accepted={not want}, expected {want}"), []
    for po in itertools.product((None, "good", "bare", "round", "other"), repeat=4):
        old = {s: k for s, k in zip("ABCN", po) if k}
        for pn in itertools.product((None, "good", "other"), repeat=5):
            new = {s: k for s, k in zip("BCDEN", pn) if k}
            n += 1
            want = (all(k == "good" for k in old.values()) and set(old) <= set("ABC")
                    and any(set(x) <= set(old) for x in R_MIN_MAJ[1])
                    and all(k == "good" for k in new.values()) and set(new) <= set("BCDE")
                    and any(set(x) <= set(new) for x in ("BDE", "CDE")))      # D and E are added
            if change_accept(old, new, m) != want:
                return n, (f"CHANGE-RECORD: a change with old votes {old} and acceptances {new} "
                           f"accepted={not want}, expected {want}"), []
    # A one-voter owner: one signature is the whole proof.
    n += 1
    if not (len("A") * 2 > 1):
        return n, "ONE-VOTER: one signature of a one-voter list is refused", []
    return n, None, None


# =============================================================================
# registry
# =============================================================================
SCENARIOS = {}


def scenario(name, group, muts=(), **kw):
    """muts are rule names, each dropped alone. want is the tag a run must end with, when it is not a pass."""
    assert (group, name) not in SCENARIOS, name
    SCENARIOS[group, name] = (kw, muts)


def runs():
    """(group, scenario, rules, kind, thunk). kind: intended, mutation, or expect:<TAG>."""
    out = []
    for (group, name), (kw, muts) in SCENARIOS.items():
        kw = dict(kw)
        search = bfs_live if kw.pop("live", False) else bfs_safe
        want, drop = kw.pop("want", ""), kw.pop("drop", ())

        def thunk(d, kw=kw, search=search):
            return search(Rounds(drop=d, **kw))
        out.append((group, name, "intended" if not drop else drop[0] if len(drop) == 1 else "as written",
                    f"expect:{want}" if want or drop else "intended", lambda thunk=thunk, drop=drop: thunk(drop)))
        out += [(group, name, m, "mutation", lambda thunk=thunk, m=m: thunk((m,))) for m in muts]
    for name, (kw, live, muts) in removal.SCENARIOS.items():
        search = bfs_live if live else bfs_safe
        for m in (None,) + muts:
            out.append(("removal", name, m or "intended", "mutation" if m else "intended", lambda kw=kw, search=search,
                        m=m: search(removal.Removal(drop=(m,) if m else (), **kw))))
    for case, (kw, muts) in RESTORES.items():
        for m in (None,) + muts:
            out.append(("restore", case, m or "intended", "mutation" if m else "intended", lambda m=m, kw=kw:
                        bfs_safe(Restored(drop=(m,) if m else (), **kw))))
    for name, (kw, want, muts) in level.SCENARIOS.items():
        for m in (None,) + muts:
            out.append(("level", name, m or "intended", "mutation" if m else f"expect:{want}" if want else "intended",
                        lambda kw=kw, m=m: level.check((m,) if m else (), **kw)))
    out.append(("climb", "3 voters, numbers to 9, 6 requests", "intended", "intended", lambda: climb(True)))
    out.append(("climb", "3 voters, numbers to 9, 6 requests", "any-number", "mutation", lambda: climb(False)))
    case = "finished records, every signer subset"
    out.append(("record", case, "intended", "intended", lambda: record_check("intended")))
    out += [("record", case, m, "mutation", lambda m=m: record_check(m)) for m in RECORD_MUT]
    return out


def main():
    only = [a for a in sys.argv[1:] if not a.startswith("-")]
    t0, ok, caught, times = time.time(), True, {}, {}
    for group, case, rules, kind, run in runs():
        if only and group not in only or FILTER and FILTER not in f"{case} {rules}":
            continue
        t = time.time()
        try:
            n, msg, trace = run()
        except Capped as e:
            n, msg, trace = e.args[0], "CAPPED: stopped at the state cap. This is not a pass", []
            ok = False
        dt = time.time() - t
        times[group] = times.get(group, 0) + dt
        note = ""
        if kind == "intended" and msg:
            ok, note = False, "   <-- INTENDED RULE FAILS"
        if kind == "mutation":
            caught.setdefault((group, rules), []).append(tag(msg))
        if kind.startswith("expect:") and tag(msg) != kind[7:]:
            ok, note = False, f"   <-- EXPECTED {kind[7:]}"
        rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1e6
        print(f"{group:8} {case[:48]:48} {rules:24} states={n:8} {dt:6.1f}s peak={rss:4.1f}GB "
              f"{'ends on ' + tag(msg) if msg else 'pass'}{f' in {len(trace)} steps' if trace else ''}{note}",
              flush=True)
        if msg and (VERBOSE or kind != "mutation"):
            print(f"      {msg}")
            for a in trace:
                print(f"        {a}")
    print("\nMutations. One is caught if the check fails in any scenario of its group.")
    survived = []
    for (group, m), tags in caught.items():
        hit = [t for t in tags if t and t != "CAPPED"]
        if not hit:
            survived.append(f"{group}/{m}")
        table = {"removal": removal.RULES, "record": RECORD_MUT, "climb": CLIMB_RULES,
                 "restore": RESTORE_RULES, "level": level.RULES}.get(group, RULES)
        rule = table.get(m)
        print(f"{group:8} {m:24} {', '.join(sorted(set(hit))) or 'SURVIVED':28} {len(hit)}/{len(tags)}  "
              + (f"sentence {rule[0]}, {rule[1]}" if rule else ""))
    if not only and not FILTER:
        for rules, group in ((RULES, "rounds"), (removal.RULES, "removal")):
            dropped = {m for g, m in caught if (g == "removal") == (group == "removal")}
            unused = sorted(rules.keys() - dropped)
            if unused:
                ok = False
                print(f"!!! NEVER DROPPED in {group}: {', '.join(unused)}")
    print("\nRun time per group: " + ", ".join(f"{k} {v:.1f}s" for k, v in times.items()))
    print(f"Mutations: {len(caught) - len(survived)} of {len(caught)} caught.")
    if survived:
        ok = False
        print("!!! MUTATIONS SURVIVED: " + ", ".join(survived))
    print(f"\n{'PASS' if ok else 'FAIL'}   runtime {time.time() - t0:.1f}s")
    sys.exit(0 if ok else 1)


# ---- scenarios -----------------------------------------------------------------------------------
# K is the number of rounds of R under each list, KL the number of rounds of each change of the list. In a live run the
# highest of each is the reserved round. fin=False leaves out finished versions, so every carried vote travels whole.
ABC = dict(nodes="ABC", base="ABC")
SAME = dict(nodes="ABC", base="ABC", cands={2: ("ABC",)})       # a change that keeps the voters, as for a new key
SMALL = dict(nodes="ABC", base="AB", cands={2: ("BC",)})
SHIFT = dict(nodes="ABCD", base="ABC", cands={2: ("BCD",)})
SWAP = dict(nodes="ABCD", base="ABC", cands={2: ("ABD",)})
TWO_NEW = dict(nodes="ABCDE", base="ABC", cands={2: ("ADE",)})
RIVAL = dict(nodes="ABCD", base="ABC", cands={2: ("BCD", "ABD")})

# What the text at 92c80b90 let a literal reader do, all at once. It carried every vote and named nothing.
OLD = ("vote-no-promise", "two-in-a-round", "proposer-exempt", "torn-promise", "torn-vote", "torn-carry", "move-again",
       "sole-voter-skips", "restart-rounds")
scenario("the old text, ABC", "literal", V=1, K=2, fin=False, drop=OLD, want="SPLIT", **ABC)
scenario("the old text, ABC to BCD", "literal", V=1, K=1, fin=False, drop=OLD, want="SPLIT", **SHIFT)
scenario("the old text, ABC to D", "literal", V=1, K=1, fin=False, drop=OLD, want="SPLIT", nodes="ABCD", base="ABC",
         cands={2: ("D",)})

scenario("3 voters, 1 version, rounds 1-3", "rounds", (
    "promise-in-memory", "vote-in-memory", "torn-promise", "torn-vote", "sign-below-promise", "minority-promises",
    "free-choice", "take-lowest", "proposer-exempt", "two-in-a-round", "vote-no-promise"),
    V=1, K=3, **ABC)
scenario("3 voters, 1 version, rounds 1-4", "rounds", ("mixed-rounds",), V=1, K=4, fin=False, **ABC)
scenario("3 voters, 2 versions, rounds 1-2", "rounds", ("free-choice", "below-missing"), V=2, K=2, **ABC)
scenario("4 voters, 1 version, rounds 1-2", "rounds", V=1, K=2, nodes="ABCD", base="ABCD")
scenario("5 voters, 1 version, rounds 1-2", "rounds", V=1, K=2, nodes="ABCDE", base="ABCDE")
scenario("1 voter, 2 versions, rounds 1-2", "rounds", V=2, K=2, nodes="A", base="A")

scenario("ABC to BCD, 1 version", "change", (
    "restart-rounds", "torn-carry", "show-own-only", "no-freeze", "carry-nothing", "no-names", "names-not-held",
    "minority-change", "move-again", "serves-old-list"), V=1, K=1, **SHIFT)
scenario("ABC to ABC, 1 version", "change", ("round-before-list",), V=1, K={1: (2,), 2: 2}, fin=False, **SAME)
scenario("ABC to BCD, own vote replaced", "change", V=1, K=1, drop=("replace-own",), **SHIFT)
scenario("ABC to ABC, own vote replaced", "change", V=1, K={1: (2,), 2: 2}, fin=False,
         drop=("replace-own",), **SAME)
scenario("AB to BC, 1 version, rounds 1-2", "change", V=1, K=2, **SMALL)
scenario("AB to BC, 2 versions", "change", ("no-names", "carry-nothing"), V=2, K=1, **SMALL)
scenario("ABC to C, 2 versions", "change", ("version-first",), V=2, K=1, nodes="ABC", base="ABC", cands={2: ("C",)})
scenario("ABC to BCD, 2 versions", "change", ("version-first",), V=2, K=1, **SHIFT)
scenario("ABC to D", "change", ("sole-voter-skips", "take-lower"), V=1, K={1: 2, 2: 1}, nodes="ABCD", base="ABC",
         cands={2: ("D",)})
scenario("A to ABC", "change", ("sole-voter-skips",), V=1, K=2, nodes="ABC", base="A", cands={2: ("ABC",)})

scenario("ABC to BC or AB, change rounds 1-2", "rival", V=1, K=1, KL=2, fin=False, nodes="ABC", base="ABC",
         cands={2: ("BC", "AB")})
scenario("ABC to BCD or ABD, 1-3, the list alone", "rival", ("list-free-choice", "list-below-promise"), V=1, K=0, KL=3,
         fin=False, **RIVAL)

scenario("A to B to C", "chain", ("carry-own", "carry-nothing"), V=2, K=1, nodes="ABC", base="A",
         cands={2: ("B",), 3: ("C",)})
scenario("A to B to A or AB, changes are held", "chain", ("above-held",), V=1, K=1, hold=9, nodes="AB", base="A",
         cands={2: ("B",), 3: ("A", "AB")})
scenario("AB to B to BC", "chain", V=1, K=1, nodes="ABC", base="AB", cands={2: ("B",), 3: ("BC",)})
scenario("AB to BC to CD", "chain", ("no-names",), V=1, K=1, nodes="ABCD", base="AB", cands={2: ("BC",), 3: ("CD",)})
scenario("ABC to BCD to D", "chain", ("no-names",), V=1, K=1, nodes="ABCD", base="ABC", cands={2: ("BCD",), 3: ("D",)})

# A was away for all the changes of the list and comes back with its old promises, its own and the ones it collected.
# Every interleaving is searched, so A may also be away for a part of them. `change` has the runs where A leaves.
BACK2 = dict(nodes="AB", base="AB", cands={2: ("B",), 3: ("AB",)})
BACK3 = dict(nodes="ABCD", base="ABC", cands={2: ("BCD",), 3: ("ABC",)})
STAY3 = dict(nodes="ABCD", base="ABC", cands={2: ("ABD",), 3: ("ABC",)})
scenario("A stays, ABC to ABD", "return", ("restart-rounds", "serves-old-list"), V=1, K=1, **SWAP)
scenario("A leaves and returns, AB to B to AB", "return", ("restart-rounds",), V=1, K=2, **BACK2)
scenario("A leaves and returns, ABC to BCD to ABC", "return", ("restart-rounds",), V=1, K=1, fin=False, **BACK3)
scenario("A stays through two, ABC to ABD to ABC", "return", ("restart-rounds",), V=1, K=1, fin=False, **STAY3)
scenario("live: A leaves and returns, AB to B to AB", "return", live=True, V=1, K=2, KL=2, **BACK2)
scenario("live: A leaves and returns, ABC to BCD to ABC", "return", live=True, V=1, K={1: 2, 2: 1, 3: 1},
         KL={1: 2, 2: 1}, **BACK3)

scenario("3 voters, 1 version", "live", ("refuse-second",), live=True, V=1, K=3, **ABC)
scenario("3 voters, 2 versions", "live", live=True, V=2, K=2, **ABC)
scenario("5 voters, 1 version", "live", live=True, V=1, K=2, nodes="ABCDE", base="ABCDE")
scenario("AB to BC, 1 version", "live", ("hash-only", "list-refuse-second"), live=True, V=1, K=2, KL=2, **SMALL)
scenario("AB to BC, 2 versions", "live", live=True, V=2, K={1: 2, 2: 1}, KL=2, **SMALL)
# Any three of A, B, C, D hold a majority of ABC and of ABD, so this run covers the loss of any one machine.
scenario("ABC to ABD, majorities stay", "live", ("tables-dropped", "removed-not-held"), live=True, V=1,
         K={1: 2, 2: 1}, KL=2, **SWAP)
scenario("ABC to BCD or ABD, majorities stay", "live", ("list-no-rounds", "frozen-no-promise"), live=True, V=1,
         K=1, KL=3, **RIVAL)
scenario("ABC to ABD, the change is held before the move", "live", ("held-not-signed", "first-form"), live=True, V=1,
         K={1: 2, 2: 1}, KL=2, hold=1, **SWAP)
scenario("AB to ABC to C, changes are held", "live", ("tables-dropped-early",), live=True, V=1, K={1: 0, 2: 2, 3: 1},
         KL=2, hold=9, nodes="ABC", base="AB", cands={2: ("ABC",), 3: ("C",)})
scenario("AB to BC to C, majorities stay", "live", live=True, V=1, K=2, KL=2, nodes="ABC", base="AB",
         cands={2: ("BC",), 3: ("C",)})
scenario("ABC to BCD, old voters leave early", "live", live=True, V=1, K=1, KL=2, premise="old-may-leave",
         want="STUCK", **SHIFT)
scenario("ABC to ADE, D and E vanish", "live", live=True, V=1, K=1, KL=2, accept=True, premise="new-lost", lost="DE",
         can=("answer",), want="STUCK", **TWO_NEW)
scenario("ABC to ADE, D and E never answered", "live", ("no-acceptance",), live=True, V=1, K=1, KL=2, accept=True,
         premise="new-lost", lost="DE", **TWO_NEW)
scenario("ABC to ABD, D never answered", "live", ("no-acceptance", "added-by-majority"), live=True, V=1, K=1, KL=2,
         accept=True, premise="old-majority", lost="D", **SWAP)
scenario("ABC to ABD, D accepts and is lost, A and B stay", "live", live=True, V=1, K=1, KL=2, accept=True, lost="D",
         can=("answer",), **SWAP)
scenario("ABC to ABD, D accepts and is lost, A too", "live", live=True, V=1, K=1, KL=2, accept=True,
         premise="old-majority", lost="D", can=("answer",), want="STUCK", **SWAP)

# One dishonest voter. Every voter checks the promises behind a proposal.
scenario("C signs or proposes twice in a round", "bad", V=1, K=2, bad="C", can=("double",), want="FOUND", **ABC)
scenario("C also signs late and hides", "bad", V=1, K=2, bad="C", can=("double", "late", "hide"), want="FOUND", **ABC)
scenario("C shows a vote it invented", "bad", V=1, K=2, bad="C", can=("invent",), want="NOT-FOUND", **ABC)
scenario("B hides votes across ABC to BCD", "bad", V=1, K=1, bad="B", can=("hide",), want="FOUND", **SHIFT)
scenario("live: C dishonest, A and B finish", "bad", live=True, safety=False, V=1, K=2, bad="C",
         can=("double", "late", "hide", "invent"), **ABC)
scenario("live: A names a version that is not there", "bad", live=True, safety=False, V=1, K=1, KL=2, bad="A",
         can=("false-name",), **SHIFT)

if __name__ == "__main__":
    main()
