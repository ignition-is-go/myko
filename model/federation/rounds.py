#!/usr/bin/env python3
"""Model checks of strict commit by numbered rounds, with changes of the node list.

Standard library only, one thread. Run:  python3 rounds.py [-v] [--filter=TEXT] [group ...]

The protocol is stated in ROUNDS.md beside this file. One owner has a node
list (a strict record whose version is the list version) and one other strict
record R with versions 1..V. Every interleaving is explored breadth first.
A step that needs a message is enabled as soon as the message could exist and
is never forced, so a message may be delayed without limit or never arrive.
A voter's state here is exactly what it keeps on disk, so a restart changes
nothing and is not a step.

Voter state: the lists it holds (its path), the highest round it promised for
R, its signed votes on R, the vote it took over at each change of the list,
its promise and votes on the node list, and the highest finished version of R
it holds.

Promises are not stored as messages. A proposer's value is computed from the
votes its majority cast below the round. For a voter that promised the round
this equals what its promise carried, because it signs nothing lower later.
The model lets a majority that promised a higher round stand in for one that
promised this round. That adds behaviors and removes none, so a safety pass
here covers the protocol. The liveness check does not lean on it: there the
live voters promise the reserved round itself.

Kinds of run:
  safe   every action, every round. SPLIT and LIST-SPLIT on every state.
  live   from every state reached without the reserved highest round, and for
         every set S of live nodes that meets the premise, some continuation
         in which only S acts ends with a member of S holding the finished
         top version of R. S may use only its own promises, votes, records
         and the reserved round. A failure is STUCK with its shortest trace.
  bad    one voter of three signs anything. SPLIT is expected. The checks are
         what must still hold.
  record every candidate finished record against a literal table.
"""
import itertools
import resource
import sys
import time
from array import array
from collections import deque

import removal

VERBOSE = "-v" in sys.argv
FILTER = next((a[9:] for a in sys.argv if a.startswith("--filter=")), "")
STATE_CAP = int(next((a[6:] for a in sys.argv if a.startswith("--cap=")), "0"))
NEVER = 1 << 20
PATH, MB, VOTES, CMS, LMB, LVOTES, FIN = range(7)


class Capped(Exception):
    pass


def tag(msg):
    return msg.split(":")[0] if msg else ""


class Rounds:
    """One scenario. `m` names the one rule that is broken, or "intended"."""

    def __init__(self, nodes, base, cands=None, V=1, K=2, KL=2, vals=("x", "z"), m="intended",
                 bad=None, bad_rounds=(), bad_can=("double", "hide", "late"), signed_promises=True,
                 checked_proposals=True, fin=None, sym=True, safety=True):
        self.nodes = nodes
        self.N = len(nodes)
        ix = {c: i for i, c in enumerate(nodes)}
        self.base = frozenset(ix[c] for c in base)
        self.cands = {L: tuple(frozenset(ix[c] for c in cand) for cand in cs) for L, cs in (cands or {}).items()}
        self.V, self.K, self.KL, self.vals, self.m = V, K, KL, vals, m
        self.bad = None if bad is None else ix[bad]
        self.bad_rounds = frozenset(bad_rounds)
        self.signed_promises, self.checked_proposals = signed_promises, checked_proposals
        # What the dishonest voter does. double: it signs two values in one round, as voter or as proposer.
        # late: it signs in a round below one it promised, or under a list it signed a change of.
        # hide: its promise, or its vote for a change of the list, leaves out a vote it cast.
        # invent: it signs a value in a round it owns with no promises behind it, and shows it in a promise.
        self.bad_can = frozenset(bad_can)
        self.safety = safety
        self.maxL = 1 + len(self.cands)
        # Without `fin` no node tracks finished versions: voters go on signing a finished version, which adds
        # behaviors. Used for one-version safety runs, where finished versions gate nothing else.
        self.fin = V > 1 if fin is None else fin
        # Nodes that sit on exactly the same lists are interchangeable. A safety run sorts them.
        sig = {}
        for i in range(self.N):
            if i != self.bad and not (m in ("forgot-vote", "forgot-promise") and i == 0):
                sig.setdefault((i in self.base,) + tuple(i in c for L in sorted(self.cands) for c in self.cands[L]),
                               []).append(i)
        self.classes = [g for g in sig.values() if len(g) > 1] if sym else []
        # later[L]: nodes named by any candidate list above version L. Others need not learn a change.
        self.later = {L: frozenset().union(*(c for LL, cs in self.cands.items() if LL > L for c in cs))
                      for L in range(1, self.maxL + 1)}
        self._q = {}
        self._chosen = (None, None)
        self.init = (tuple(((), (1, 0), frozenset(), (), 0, frozenset(), 0) for _ in range(self.N)),
                     frozenset(), frozenset(), frozenset())

    # ---- small helpers -------------------------------------------------------------------------
    def canon(self, s):
        """Sort interchangeable nodes. Every check counts signers and never names one."""
        if not self.classes:
            return s
        voters = list(s[0])
        for g in self.classes:
            for i, vs in zip(g, sorted((voters[i] for i in g), key=hash)):
                voters[i] = vs
        return (tuple(voters),) + s[1:]

    def name(self, group):
        return "".join(self.nodes[i] for i in sorted(group))

    def content(self, path, L):
        return self.base if L == 1 else self.cands[L][path[L - 2]]

    def quorums(self, content):
        got = self._q.get(content)
        if got is None:
            members = sorted(content)
            got = [frozenset(c) for c in itertools.combinations(members, len(members) // 2 + 1)]
            self._q[content] = got
        return got

    def kr(self, L):
        return self.K[L] if isinstance(self.K, dict) else self.K

    def rr(self, L, phase):
        k = self.kr(L)
        return (k,) if phase == "top" else range(1, k) if phase == "base" else range(1, k + 1)

    def rl(self, phase):
        k = self.KL
        return (k,) if phase == "top" else range(1, k) if phase == "base" else range(1, k + 1)

    def key(self, w):
        """Order of two votes on one record: version, then list version, then round."""
        if self.m == "round-before-list":
            return (w[0], w[2], w[1])
        return (w[0], w[1], w[2])

    def best(self, ws):
        ws = [w for w in ws if w is not None]
        if not ws:
            return None
        if self.m == "adopt-lowest":
            return min(ws, key=lambda w: (self.key(w), w[3]))
        return max(ws, key=lambda w: (self.key(w), w[3]))

    def top(self, ws):
        """The highest vote. Two values in one round only exist when a rule is broken or a voter is
        dishonest. The tie is then settled by the value's name, so that the result does not depend on
        which node is listed first."""
        ws = [w for w in ws if w is not None]
        return max(ws, key=lambda w: (self.key(w), w[3])) if ws else None

    def latest(self, vs):
        """A voter's latest vote on R. The vote it took over at a change of the list replaces its own older one."""
        if self.m == "carry-own-only":
            return self.top(vs[VOTES])
        return self.top([w for w in vs[VOTES] if w[1] == len(vs[PATH]) + 1] + list(vs[CMS][-1:]))

    def snap(self, vs):
        """What a vote for a change of the list carries."""
        w = self.latest(vs)
        if self.m == "carry-open-only" and w is not None and vs[FIN] >= w[0]:
            return None
        return w

    def report(self, vs, L, n):
        """What a promise for round n under list L carries: the latest vote below that round."""
        if self.m == "report-own-only":
            return self.top([w for w in vs[VOTES] if (w[1], w[2]) < (L, n)])
        return self.top([w for w in vs[VOTES] if w[1] == L and w[2] < n] + list(vs[CMS][L - 2:L - 1] if L > 1 else ()))

    def below(self, w, fin):
        """A vote is always shown together with the finished version below it, so whoever signs or takes over a
        vote for version v holds the versions under v."""
        if w is None or not self.fin or self.m == "below-not-carried":
            return fin
        return max(fin, w[0] - 1)

    def mask(self, group):
        out = 0
        for i in group:
            out |= 1 << i
        return out

    # ---- what is decided -----------------------------------------------------------------------
    def chosen(self, voters):
        """(lists, records). lists: {list version: {candidate: [signer sets]}}.
        records: [(version, list version, round, value, signers, content)]."""
        if self._chosen[0] is voters:
            return self._chosen[1]
        lists = {}
        records = []
        contents = {1: {self.base}}
        for L in range(1, self.maxL + 1):
            here = set(contents.get(L, ()))
            for vs in voters:
                if len(vs[PATH]) >= L - 1 and L > 1:
                    here.add(self.content(vs[PATH], L))
            for content in here:
                tally = {}
                for q in content:
                    for w in voters[q][LVOTES]:
                        if w[0] == L:
                            tally.setdefault((w[1], w[2]), set()).add(q)
                for (n, c), signers in tally.items():
                    if len(signers) * 2 > len(content):
                        lists.setdefault(L + 1, {}).setdefault(c, []).append((n, frozenset(signers)))
                        contents.setdefault(L + 1, set()).add(self.cands[L + 1][c])
                tally = {}
                for q in content:
                    for w in voters[q][VOTES]:
                        if w[1] == L:
                            k = (w[0], 0, w[3]) if self.m == "mixed-rounds-decide" else (w[0], w[2], w[3])
                            tally.setdefault(k, set()).add(q)
                for (v, n, x), signers in tally.items():
                    if len(signers) * 2 > len(content):
                        records.append((v, L, n, x, frozenset(signers), content))
        self._chosen = (voters, (lists, records))
        return lists, records

    def split(self, s):
        lists, records = self.chosen(s[0])
        for L, cs in lists.items():
            if len(cs) > 1:
                a, b = sorted(cs)[:2]
                return (f"LIST-SPLIT: list version {L} is decided as {self.name(self.cands[L][a])} signed "
                        f"{self.name(cs[a][0][1])} and as {self.name(self.cands[L][b])} signed {self.name(cs[b][0][1])}")
        seen = {}
        for v, L, n, x, signers, _ in records:
            a = seen.setdefault(v, (x, L, n, signers))
            if a[0] != x:
                return (f"SPLIT: version {v} is decided as {a[0]} (list {a[1]} round {a[2]} signed {self.name(a[3])}) "
                        f"and as {x} (list {L} round {n} signed {self.name(signers)})")
        return None

    def inv(self, s):
        if not self.safety:
            return None
        msg = self.split(s)
        if self.bad is None or msg is None:
            return msg
        # A dishonest voter: a split is expected. What must still hold is checked here.
        for vs in voters_honest(self, s):
            seen = {}
            for w in vs[VOTES]:
                if seen.setdefault(w[:3], w[3]) != w[3]:
                    return "HONEST-DOUBLE: an honest voter signed two values in one round"
        if not self.proof(s):
            return "NOT-FOUND: " + msg[7:] + ", and no set of signatures proves who was at fault"
        return None

    def proof(self, s):
        """Signatures that prove the dishonest voter's fault, whoever holds them."""
        voters, _, _, dprom = s
        mine = voters[self.bad]
        seen = {}
        for w in mine[VOTES]:
            if seen.setdefault(w[:3], w[3]) != w[3]:
                return f"its two votes in round {w[2]} of version {w[0]}"
        for L, n, rep in dprom:
            for w in mine[VOTES]:
                if w[1] == L and w[2] < n and (rep is None or self.key(w) > self.key(rep)):
                    return (f"its promise for round {n} under list {L} does not show its vote in round {w[2]} "
                            f"under list {w[1]}")
        for L, n, c, snap in mine[LVOTES]:
            for w in mine[VOTES]:
                if w[1] == L and (snap is None or self.key(w) > self.key(snap)):
                    return f"its vote for the change of list {L} does not carry its vote in round {w[2]}"
        return None

    # ---- steps -----------------------------------------------------------------------------------
    def succ(self, s, phase="all"):
        """[(label, needs, state)]. `needs` is the bit set of nodes that must be alive for the step."""
        voters, pr, pl, dprom = s
        m, N, V, nm = self.m, self.N, self.V, self.nodes
        out = []
        lv = [len(vs[PATH]) + 1 for vs in voters]
        lists, records = self.chosen(voters)
        prd, pld = {}, {}
        for L, n, v, x in pr:
            prd.setdefault((L, n, v), set()).add(x)
        for L, n, c in pl:
            pld.setdefault((L, n), set()).add(c)

        def put(i, vs):
            return (voters[:i] + (vs,) + voters[i + 1:], pr, pl, dprom)

        for i in range(N):
            path, mb, votes, cms, lmb, lvotes, fin = voters[i]
            L = lv[i]
            bit = 1 << i
            mine = self.content(path, L)
            frozen = any(w[0] == L for w in lvotes)
            # A node learns a finished change of the list. If it votes on the new list it takes over the
            # carried votes. A node that does not vote there keeps none, so a voter that joins later depends
            # on the newest change alone.
            if L + 1 in self.cands and i in self.later[L]:
                tally = {}
                for q in mine:
                    here = [w for w in voters[q][LVOTES] if w[0] == L]
                    if phase == "top":         # a voter keeps its latest vote only
                        here = [w for w in here if w[1] == max(u[1] for u in here)]
                    for w in here:
                        tally.setdefault((w[1], w[2]), {})[q] = w[3]
                for (n, c), snaps in tally.items():
                    groups = ([frozenset((q,)) for q in snaps] if m == "act-on-minority-change"
                              else [Q for Q in self.quorums(mine) if Q <= snaps.keys()])
                    for Q in groups:
                        cm = self.best(snaps[q] for q in Q)
                        if m == "no-carry" or i not in self.cands[L + 1][c]:
                            cm = None
                        out.append((f"{nm[i]} holds the change to list {L + 1} = {self.name(self.cands[L + 1][c])} "
                                    f"signed {self.name(Q)} in round {n}, takes over {cm}", bit | self.mask(Q),
                                    put(i, (path + (c,), max(mb, (L + 1, 0)), votes, cms + (cm,), 0, lvotes,
                                            self.below(cm, fin)))))
                for j in range(N):
                    pj = voters[j][PATH]
                    if j != i and len(pj) >= L and pj[:L - 1] == path and (
                            i not in self.cands[L + 1][pj[L - 1]] or j in self.cands[L + 1][pj[L - 1]]):
                        cm = voters[j][CMS][L - 1] if i in self.cands[L + 1][pj[L - 1]] else None
                        out.append((f"{nm[i]} gets the change to list {L + 1} from {nm[j]}", bit | 1 << j,
                                    put(i, (path + (pj[L - 1],), max(mb, (L + 1, 0)), votes, cms + (cm,), 0, lvotes,
                                            self.below(cm, fin)))))
            # A node learns a finished version of R, and every version below it. Live nodes can hand over only
            # what they still keep: their latest vote and the finished versions they hold.
            for v in range(fin + 1, V + 1 if self.fin else 0):
                needs = set()
                for rv, rL, rn, rx, signers, content in records:
                    if rv == v:
                        if phase == "top":
                            signers = {q for q in signers if rL == lv[q] and self.latest(voters[q])[:3] == (rv, rL, rn)}
                        for Q in self.quorums(content):
                            if Q <= signers:
                                needs.update(bit | self.mask(Q) | 1 << k for k in range(N)
                                             if voters[k][FIN] >= v - 1)
                if needs:
                    needs.update(bit | 1 << j for j in range(N) if voters[j][FIN] >= v)
                    t = put(i, (path, mb, votes, cms, lmb, lvotes, v))
                    out.extend((f"{nm[i]} holds finished version {v}", need, t) for need in needs)
            if i not in mine:
                continue
            if m == "forgot-promise" and i == 0 and not frozen and mb > (L, 0):
                out.append((f"{nm[i]} restarts and has lost its promise", bit,
                            put(i, (path, (L, 0), votes, cms, lmb, lvotes, fin))))
            if i == self.bad:
                # It signs in any round of any list it is on, whatever it promised or signed before.
                virgin = not pr and not any(vs[VOTES] for vs in voters)
                for LL in range(1, L + 1):
                    if i not in self.content(path, LL):
                        continue
                    todo = [(v, LL, n, x) for pL, n, v, x in pr if pL == LL and n in self.rr(LL, phase)]
                    if "invent" in self.bad_can:
                        # A vote nobody else sees until a promise shows it. A proposal is the proposer's own
                        # vote, so it can only invent one in a round it owns.
                        todo += [(v, LL, n, x) for n in self.rr(LL, phase) if n in self.bad_rounds
                                 for v in range(1, V + 1) for x in (self.vals[:1] if virgin else self.vals)]
                    for w in todo:
                        if w in votes or "double" not in self.bad_can and any(u[:3] == w[:3] for u in votes):
                            continue
                        if "late" not in self.bad_can and ((LL, w[2]) < mb or frozen):
                            continue
                        out.append((f"{nm[i]} (dishonest) signs v{w[0]}={w[3]} in round {w[2]} under list {LL}",
                                    bit, put(i, (path, max(mb, (LL, w[2])), votes | {w}, cms, lmb, lvotes, fin))))
            # Sign a proposed value of R. Never at a version below its latest vote: it keeps only that vote,
            # so it could not tell a second value in a round it already signed in.
            if (not frozen or m == "no-freeze") and i != self.bad:
                mine_latest = self.latest(voters[i])
                floor = mine_latest[0] if mine_latest else 0
                for pL, n, v, x in pr:
                    if pL != L or n not in self.rr(L, phase) or fin >= v or v < floor:
                        continue
                    if (L, n) < mb and m != "vote-below-promise":
                        continue
                    if any(w[0] == v and w[1] == L and w[2] == n for w in votes):
                        continue
                    if m == "one-vote-per-version" and any(w[0] == v for w in votes):
                        continue
                    out.append((f"{nm[i]} signs v{v}={x} in round {n} under list {L}", bit,
                                put(i, (path, max(mb, (L, n)), votes | {(v, L, n, x)}, cms, lmb, lvotes,
                                        self.below((v, L, n, x), fin)))))
            if L + 1 not in self.cands:
                continue
            # Promise a round of the list change, and sign a proposed list.
            if m == "list-no-rounds":
                if not frozen and phase != "top":
                    for c in range(len(self.cands[L + 1])):
                        out.append((f"{nm[i]} signs the change to {self.name(self.cands[L + 1][c])}", bit,
                                    put(i, (path, max(mb, (L + 1, 0)), votes, cms, lmb,
                                            lvotes | {(L, 1, c, self.snap(voters[i]))}, fin))))
                continue
            for pL, n, c in pl:
                if pL != L or n not in self.rl(phase):
                    continue
                if n < lmb and m != "list-vote-below-promise":
                    continue
                if any(w[0] == L and w[1] == n for w in lvotes):
                    continue
                if m == "no-revote-list" and frozen:
                    continue
                snaps = [self.snap(voters[i])]
                if i == self.bad and "hide" in self.bad_can:
                    snaps = {None} | set(votes) | set(snaps)
                for snap in snaps:
                    out.append((f"{nm[i]} signs the change to {self.name(self.cands[L + 1][c])} in round {n}, "
                                f"carrying {snap}", bit,
                                put(i, (path, mb if m == "no-freeze" else max(mb, (L + 1, 0)), votes, cms,
                                        max(lmb, n), lvotes | {(L, n, c, snap)}, fin))))

        # A proposer collects the promises of a majority for its round and fixes the round's value.
        # The promises and the proposal are one step. A promise alone only makes a voter refuse lower
        # rounds, which any voter may do unasked, so a run with separate promises has the same votes.
        fixes = {}

        def fix(t, label, *need):
            fixes.setdefault(t, (label, set()))[1].update(need)

        def bodies(Q, v, x, shown):
            """Who must be alive to propose x. A vote travels with the change it names, so its voters suffice.
            With votes that carry the hash alone, somebody who signed that change must still be there."""
            if m != "hash-without-change" or not shown:
                return [self.mask(Q)]
            return [self.mask(Q) | 1 << h for h in range(N) if any((w[0], w[3]) == (v, x) for w in voters[h][VOTES])]

        def promise(Q, L, n, slot):
            vs2 = list(voters)
            for q in Q:
                if lv[q] == L and voters[q][slot] < n:
                    vs2[q] = voters[q][:slot] + (n,) + voters[q][slot + 1:]
            return tuple(vs2)

        def own(vs2, w):
            """A proposal is the proposer's own vote. In a round the dishonest voter owns, that is its vote.
            None if it may not sign it."""
            b = vs2[self.bad]
            if w in b[VOTES]:
                return vs2
            if "double" not in self.bad_can and any(u[:3] == w[:3] for u in b[VOTES]):
                return None
            if "late" not in self.bad_can and (w[1], w[2]) < b[MB]:
                return None
            return vs2[:self.bad] + (b[:VOTES] + (b[VOTES] | {w},) + b[VOTES + 1:],) + vs2[self.bad + 1:]

        # Values are interchangeable until one is named, so the first one named is the first in the list.
        free = self.vals[:1] if not pr and not any(vs[VOTES] for vs in voters) else self.vals
        for L in range(1, max(lv) + 1):
            contents = {self.content(voters[q][PATH], L) for q in range(N) if lv[q] >= L}
            for content in contents:
                elig = {q for q in content if lv[q] >= L and self.content(voters[q][PATH], L) == content}
                for n in self.rr(L, phase):
                    owned = n in self.bad_rounds and self.bad is not None
                    # The proposer's round decided a version. It proposes the next one with the same promises.
                    for v in range(2, V + 1):
                        if (L, n, v) in prd or (L, n, v - 1) not in prd:
                            continue
                        for x0 in prd[(L, n, v - 1)]:
                            signers = {q for q in content if (v - 1, L, n, x0) in voters[q][VOTES]}
                            for Q in self.quorums(content):
                                if Q <= signers:
                                    for x in self.vals:
                                        fix((voters, pr | {(L, n, v, x)}, pl, dprom),
                                            f"round {n} under list {L} goes on to propose v{v}={x}", self.mask(Q))
                    if owned and not self.checked_proposals:
                        for v in range(1, V + 1):
                            for x in free:
                                vs2 = own(voters, (v, L, n, x))
                                if x not in prd.get((L, n, v), ()) and vs2:
                                    fix((vs2, pr | {(L, n, v, x)}, pl, dprom),
                                        f"{nm[self.bad]} (dishonest) proposes v{v}={x} in its round {n} under list {L}, "
                                        f"whatever the promises say", 0)
                        continue
                    for Q in self.quorums(content):
                        if not Q <= elig:
                            continue
                        told = [self.report(voters[q], L, n) for q in Q if q != self.bad]
                        lies = [None]
                        if self.bad in Q:
                            lies = [self.report(voters[self.bad], L, n)]
                            if "hide" in self.bad_can:
                                lies = {None} | {w for w in voters[self.bad][VOTES] if (w[1], w[2]) < (L, n)}
                        if m == "forgot-vote" and 0 in Q:       # node 0 restarted and lost its latest vote
                            told = [self.report(voters[q], L, n) for q in Q if q != 0]
                            lies = [None, self.report(voters[0], L, n)]
                        for lie in lies:
                            reps = [r for r in told + [lie] if r is not None]
                            vq = max([1] + [voters[q][FIN] + 1 for q in Q] + [r[0] for r in reps])
                            if vq > V:
                                continue
                            have = prd.get((L, n, vq), ())
                            if have and m != "round-two-values" and not (owned and "double" in self.bad_can):
                                continue
                            at = [r for r in reps if r[0] == vq]
                            if at and m != "round-free":
                                # Two votes in one round with two values: the proposer may take either.
                                high = max(self.key(r) for r in at)
                                choices = sorted({r[3] for r in at if self.key(r) == high})
                            else:
                                choices = free
                            for x in choices:
                                if x not in have:
                                    note = (L, n, lie) if self.bad in Q and self.signed_promises else None
                                    vs2 = promise(Q, L, (L, n), MB)
                                    if owned:
                                        vs2 = own(vs2, (vq, L, n, x))
                                        if vs2 is None:
                                            continue
                                    fix((vs2, pr | {(L, n, vq, x)}, pl, dprom | {note} if note else dprom),
                                        f"{self.name(Q)} promise round {n} under list {L}"
                                        + (f" to {nm[self.bad]} (dishonest)" if owned else "")
                                        + f", which proposes v{vq}={x}"
                                        + (f" ({nm[self.bad]}'s promise carried {lie})" if self.bad in Q else ""),
                                        *bodies(Q, vq, x, at))
        if m != "list-no-rounds":
            for L in range(1, max(lv) + 1):
                if L + 1 not in self.cands:
                    continue
                contents = {self.content(voters[q][PATH], L) for q in range(N) if lv[q] >= L}
                for content in contents:
                    elig = {q for q in content if lv[q] >= L and self.content(voters[q][PATH], L) == content}
                    for n in self.rl(phase):
                        have = pld.get((L, n), ())
                        if have and m != "list-two-values":
                            continue
                        for Q in self.quorums(content):
                            if not Q <= elig:
                                continue
                            prior = [w for q in Q for w in voters[q][LVOTES] if w[0] == L and w[1] < n]
                            if prior and m != "list-round-free":
                                choices = (max(prior, key=lambda w: w[1])[2],)
                            else:
                                choices = range(len(self.cands[L + 1]))
                            for c in choices:
                                if c not in have:
                                    fix((promise(Q, L, n, LMB), pr, pl | {(L, n, c)}, dprom),
                                        f"{self.name(Q)} promise round {n} of the change from list {L}, which "
                                        f"proposes {self.name(self.cands[L + 1][c])}", self.mask(Q))
        for t, (label, needs) in fixes.items():
            out.extend((label, need if phase == "top" else NEVER, t) for need in needs)
        return out

    # ---- the liveness premise ------------------------------------------------------------------
    def premise(self, s, S, literal):
        """Does the live set S hold the majorities the property asks for?"""
        voters = s[0]
        lists, _ = self.chosen(voters)

        def holds(content):
            return len([q for q in content if S >> q & 1]) * 2 > len(content)

        cur, L = self.base, 1
        chain = [self.base]
        while L + 1 in lists:
            cur = self.cands[L + 1][sorted(lists[L + 1])[0]]
            chain.append(cur)
            L += 1
        if literal:
            return holds(cur)
        held = max(len(voters[i][PATH]) + 1 for i in range(self.N) if S >> i & 1)
        need = chain[held - 1:]
        for i in range(self.N):
            if S >> i & 1:
                li = len(voters[i][PATH]) + 1
                if li == len(chain):        # a change it signed that is not decided yet
                    need += [self.cands[li + 1][w[2]] for w in voters[i][LVOTES] if w[0] == li]
        return all(holds(c) for c in need)

    def done(self, s, S):
        return any(S >> i & 1 and s[0][i][FIN] >= self.V for i in range(self.N))


def voters_honest(model, s):
    return [vs for i, vs in enumerate(s[0]) if i != model.bad]


def bfs_safe(model, post=None):
    """Every state. Returns (states, message, shortest trace)."""
    init = model.init
    parent = {init: None}
    q = deque([init])
    n = 0
    first_split = None

    def replay(s):
        """The path to s, walked again from the start without sorting interchangeable nodes, so that the
        names in the trace stay fixed. Returns (labels, the state reached)."""
        path = [s]
        while parent[path[-1]] is not None:
            path.append(parent[path[-1]])
        path.reverse()
        cur, labels = init, []
        for want in path[1:]:
            lab, cur = next((lab, t) for lab, _, t in model.succ(cur) if model.canon(t) == want)
            labels.append(lab)
        return labels, cur

    while q:
        s = q.popleft()
        n += 1
        if STATE_CAP and n > STATE_CAP:
            raise Capped(n)
        msg = model.inv(s)
        if msg:
            labels, real = replay(s)
            return n, model.inv(real), labels
        if model.bad is not None and model.split(s):
            if first_split is None:
                first_split = s
            continue        # a split by a dishonest voter was checked above. Nothing after it matters.
        for lab, _, t in model.succ(s):
            t = model.canon(t)
            if t not in parent:
                parent[t] = s
                q.append(t)
    if post == "split-reachable":
        if first_split is None:
            return n, "NO-SPLIT: the dishonest voter never split a version", []
        labels, real = replay(first_split)
        return n, f"FOUND: {model.split(real)[7:]}. Proof of fault: {model.proof(real)}", labels
    return n, None, None


def bfs_live(model, literal=False):
    """Safety on every state, then the liveness property. See the module text."""
    init = model.init
    ids = {init: 0}
    order = [init]
    parent = [None]
    i = 0
    while i < len(order):              # states reached without the reserved rounds
        s = order[i]
        msg = model.inv(s)
        if msg:
            return len(order), msg, trace_of(parent, i)
        for lab, _, t in model.succ(s, "base"):
            if t not in ids:
                ids[t] = len(order)
                order.append(t)
                parent.append((i, lab))
        i += 1
        if STATE_CAP and len(order) > STATE_CAP:
            raise Capped(len(order))
    nbase = len(order)
    src, dst, need = array("i"), array("i"), array("i")
    i = 0
    while i < len(order):              # what live nodes can do alone: the reserved rounds and learning
        s = order[i]
        if i >= nbase:
            msg = model.inv(s)
            if msg:
                return len(order), msg, trace_of(parent, i)
        for lab, mask, t in model.succ(s, "top"):
            j = ids.get(t)
            if j is None:
                j = ids[t] = len(order)
                order.append(t)
                parent.append((i, lab))
            if mask != NEVER:
                src.append(i)
                dst.append(j)
                need.append(mask)
        i += 1
        if STATE_CAP and len(order) > STATE_CAP:
            raise Capped(len(order))
    total = len(order)
    start = array("i", bytes(4 * (total + 1)))
    for j in dst:
        start[j + 1] += 1
    for k in range(total):
        start[k + 1] += start[k]
    fill = array("i", start)
    rsrc, rneed = array("i", bytes(4 * len(src))), array("i", bytes(4 * len(src)))
    for k in range(len(src)):
        p = fill[dst[k]]
        rsrc[p], rneed[p] = src[k], need[k]
        fill[dst[k]] = p + 1
    del src, dst, need, fill
    worst = None
    for S in range(1, 1 << model.N):
        good = bytearray(total)
        stack = [k for k in range(total) if model.done(order[k], S)]
        for k in stack:
            good[k] = 1
        while stack:
            k = stack.pop()
            for p in range(start[k], start[k + 1]):
                a = rsrc[p]
                if not good[a] and rneed[p] & ~S == 0:
                    good[a] = 1
                    stack.append(a)
        for k in range(nbase):
            if not good[k] and (worst is None or k < worst[0]) and model.premise(order[k], S, literal):
                worst = (k, S)
                break
    if worst:
        k, S = worst
        live = model.name(i for i in range(model.N) if S >> i & 1)
        return total, f"STUCK: with only {live} alive, no continuation finishes the version", trace_of(parent, k)
    return total, None, None


def trace_of(parent, k):
    out = []
    while parent[k] is not None:
        k, lab = parent[k]
        out.append(lab)
    return out[::-1]


def old_rounds_stuck():
    """The rounds rule adopted before this work (check.py, rounds_model): round 1 is free for every voter.
    The same liveness property: with one voter of three down, can the other two always finish?"""
    from check import rounds_model, bfs_stuck, RD_V
    worst = (None, None, None)
    total = 0
    for dead in RD_V:
        init, succ, inv, decided = rounds_model("intended", stuck=True)

        def live_succ(s, dead=dead):
            return [(lab, t) for lab, t in succ(s) if not lab.startswith(dead)]

        # Reachable states come from all three voters. The continuation uses the two live ones only.
        seen = {init}
        q = deque([init])
        states = [init]
        par = {init: None}
        while q:
            s = q.popleft()
            for lab, t in succ(s):
                if t not in seen:
                    seen.add(t)
                    par[t] = (s, lab)
                    q.append(t)
                    states.append(t)
        total = max(total, len(states))
        memo = {}

        def can(s):
            if s in memo:
                return memo[s]
            sub = {s}
            dq = deque([s])
            ok = False
            while dq and not ok:
                u = dq.popleft()
                if decided(u):
                    ok = True
                    break
                for _, t in live_succ(u):
                    if t not in sub:
                        sub.add(t)
                        dq.append(t)
            memo[s] = ok
            return ok
        for s in states:          # BFS order: the first failure has the shortest trace
            if not can(s):
                out = []
                u = s
                while par[u] is not None:
                    u, lab = par[u]
                    out.append(lab)
                if worst[0] is None or len(out) < len(worst[2]):
                    worst = (s, dead, out[::-1])
                break
    if worst[0] is not None:
        return total, f"STUCK: with {worst[1]} down, no continuation of the other two decides", worst[2]
    return total, None, None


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
RECORD_MUT = ("mix-rounds", "mix-hashes", "other-list", "count-non-voter", "half-counts", "no-carried",
              "no-new-accept", "old-minority", "new-minority", "accept-other-list")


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
    return ok * 2 > len(R_LISTS[2]) or m == "new-minority" and ok >= 1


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
                    and any(set(x) <= set(new) for x in R_MIN_MAJ[2]))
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

# name -> (group, keyword arguments of Rounds, mutations run on it)
SCENARIOS = {}


def scenario(name, group, muts=(), **kw):
    SCENARIOS[name] = (group, kw, muts)


def runs():
    """(group, scenario, rules, kind, thunk). kind: intended, mutation, or expect:<TAG>."""
    R = []
    for name, (group, kw, muts) in SCENARIOS.items():
        kw = dict(kw)
        kind = kw.pop("kind", "safe")
        literal = kw.pop("literal", False)
        want = kw.pop("want", None)
        base_m = kw.pop("m", "intended")

        def thunk(m, kw=kw, kind=kind, literal=literal):
            model = Rounds(m=m, **kw)
            if kind == "live":
                return bfs_live(model, literal)
            return bfs_safe(model, "split-reachable" if kind == "bad" else None)
        R.append((group, name, base_m, "intended" if want is None else f"expect:{want}",
                  lambda thunk=thunk, base_m=base_m: thunk(base_m)))
        for m in muts:
            R.append((group, name, m, "mutation", lambda thunk=thunk, m=m: thunk(m)))
    for name, (kw, live, muts) in removal.SCENARIOS.items():
        for m in ("intended",) + muts:
            R.append(("removal", name, m, "intended" if m == "intended" else "mutation", lambda kw=kw, live=live, m=m:
                      removal.check(removal.Removal(m=m, **kw), STATE_CAP, Capped, live)))
    R.append(("record", "finished records, every signer subset", "intended", "intended", lambda: record_check("intended")))
    for m in RECORD_MUT:
        R.append(("record", "finished records, every signer subset", m, "mutation", lambda m=m: record_check(m)))
    R.append(("old", "check.py rounds, one voter down", "first-round-free", "expect:STUCK", old_rounds_stuck))
    return R


def main():
    only = [a for a in sys.argv[1:] if not a.startswith("-")]
    t0 = time.time()
    ok = True
    caught = {}
    times = {}
    finds = []
    for group, case, rules, kind, run in runs():
        if only and group not in only:
            continue
        if FILTER and FILTER not in f"{case} {rules}":
            continue
        t = time.time()
        try:
            n, msg, trace = run()
        except Capped as e:
            n, msg, trace = e.args[0], "CAPPED: stopped at the state cap. This is not a pass", []
            ok = False
        dt = time.time() - t
        times[group] = times.get(group, 0) + dt
        status = "pass" if msg is None else "ends on"
        note = ""
        if kind == "intended" and msg:
            ok = False
            note = "   <-- INTENDED RULE FAILS"
        if kind == "mutation":
            caught.setdefault((group, rules), []).append((case, tag(msg)))
        if kind.startswith("expect:"):
            want = kind[7:]
            finds.append((group, case, rules, f"{tag(msg) or 'passes'} (expected {want or 'passes'})"))
            if tag(msg) != want:
                ok = False
                note = f"   <-- EXPECTED {want or 'pass'}"
        rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1e6
        steps = f" in {len(trace)} steps" if trace else ""
        print(f"{group:7} {case[:46]:46} {rules:26} states={n:8} {dt:6.1f}s peak={rss:4.1f}GB "
              f"{status}{' ' + tag(msg) if msg else ''}{steps}{note}", flush=True)
        if msg and (VERBOSE or kind == "intended" or kind.startswith("expect:")):
            print(f"      {msg}")
            for a in trace:
                print(f"        {a}")
    print("\nMutation table (a mutation is caught if any scenario's check fails on it)")
    print(f"{'group':7} {'mutation':26} {'caught by':32} {'scenarios caught'}")
    survived = []
    for (group, mut), res in caught.items():
        tags = sorted({t for _, t in res if t})
        hit = sum(1 for _, t in res if t)
        if not tags or tags == ["CAPPED"]:
            survived.append((group, mut))
        print(f"{group:7} {mut:26} {', '.join(tags) or 'NOTHING -- SURVIVED':32} {hit}/{len(res)}")
    if finds:
        print("\nFindings (gated on the expected result)")
        for group, case, rules, res in finds:
            print(f"{group:7} {case[:46]:46} {rules:26} {res}")
    print("\nRun time per group: " + ", ".join(f"{k} {v:.1f}s" for k, v in times.items()))
    nm = len(caught)
    print(f"Mutations: {nm - len(survived)} of {nm} caught.")
    if survived:
        ok = False
        print("!!! MUTATIONS SURVIVED: " + ", ".join(f"{a}/{b}" for a, b in survived))
    print(f"\n{'PASS' if ok else 'FAIL'}   runtime {time.time() - t0:.1f}s")
    sys.exit(0 if ok else 1)


# ---- scenarios -----------------------------------------------------------------------------------
# K is the number of rounds of R under each list, KL the number of rounds of each change of the list.
# In a live run the highest of each is the reserved round.
ROUND_MUT = ("vote-below-promise", "round-free", "round-two-values", "forgot-vote", "forgot-promise")
ABCD = dict(nodes="ABCD", base="ABC", cands={2: ("BCD",)})
RIVAL = dict(nodes="ABCD", base="ABC", cands={2: ("BCD", "ABD")})

scenario("3 voters, 1 version, rounds 1-4", "rounds", ROUND_MUT + ("mixed-rounds-decide",),
         nodes="ABC", base="ABC", V=1, K=4)
scenario("3 voters, 2 versions, rounds 1-3", "rounds", ROUND_MUT, nodes="ABC", base="ABC", V=2, K=3)
scenario("4 voters, 1 version, rounds 1-3", "rounds", ROUND_MUT, nodes="ABCD", base="ABCD", V=1, K=3)
scenario("5 voters, 1 version, rounds 1-3", "rounds", ROUND_MUT, nodes="ABCDE", base="ABCDE", V=1, K=3)
scenario("1 voter, 2 versions, rounds 1-2", "rounds", (), nodes="A", base="A", V=2, K=2)

scenario("ABC to BCD, R rounds 2 and 2", "change",
         ("no-freeze", "no-carry", "adopt-lowest", "report-own-only", "round-before-list", "act-on-minority-change"),
         V=1, K=2, KL=1, **ABCD)
scenario("ABC to BCD, finished versions tracked", "change", ("carry-open-only",),
         V=1, K={1: 2, 2: 1}, KL=1, fin=True, **ABCD)
scenario("ABC to BCD, 2 versions", "change", ("no-freeze", "no-carry", "adopt-lowest", "carry-open-only"),
         V=2, K=1, KL=1, **ABCD)
scenario("ABC to ABCD", "change", ("no-carry",), nodes="ABCD", base="ABC", cands={2: ("ABCD",)},
         V=1, K={1: 2, 2: 1}, KL=1)
scenario("ABCD to ABC", "change", ("no-carry",), nodes="ABCD", base="ABCD", cands={2: ("ABC",)},
         V=1, K={1: 2, 2: 1}, KL=1)
scenario("A to ABC", "change", ("no-carry",), nodes="ABC", base="A", cands={2: ("ABC",)}, V=1, K=2, KL=1)
scenario("ABC to D", "change", ("no-carry",), nodes="ABCD", base="ABC", cands={2: ("D",)}, V=1, K=2, KL=1)

scenario("ABC to BCD or ABD, change rounds 1-2", "rival",
         ("list-round-free", "list-vote-below-promise", "list-two-values", "no-freeze", "no-carry"),
         V=1, K=1, KL=2, **RIVAL)
scenario("ABC to BCD or ABD, R rounds 2 and 1", "rival", (), V=1, K={1: 2, 2: 1}, KL=2, **RIVAL)

scenario("ABC to BCD to E", "chain", ("carry-own-only", "no-carry", "no-freeze"),
         nodes="ABCDE", base="ABC", cands={2: ("BCD",), 3: ("E",)}, V=1, K=1, KL=1)
scenario("ABC to BCD to CDE", "chain", (), nodes="ABCDE", base="ABC", cands={2: ("BCD",), 3: ("CDE",)},
         V=1, K=1, KL=1)

scenario("ABC to BC to BCD, one voter at a time", "chain", ("no-carry",), nodes="ABCD", base="ABC",
         cands={2: ("BC",), 3: ("BCD",)}, V=1, K=1, KL=1)

scenario("live: 3 voters, 1 version", "live", ("one-vote-per-version",),
         kind="live", nodes="ABC", base="ABC", V=1, K=3, fin=True)
scenario("live: 3 voters, 2 versions", "live", ("below-not-carried",), kind="live", nodes="ABC", base="ABC", V=2, K=2)
scenario("live: 5 voters, 1 version", "live", (), kind="live", nodes="ABCDE", base="ABCDE", V=1, K=2, fin=True)
scenario("live: ABC to BCD", "live", ("no-revote-list", "hash-without-change"), kind="live", V=1, K={1: 2, 2: 1}, KL=2, fin=True, **ABCD)
scenario("live: ABC to BCD, 2 versions", "live", ("below-not-carried",), kind="live", V=2, K={1: 2, 2: 1}, KL=1,
         **ABCD)
scenario("live: ABC to BCD or ABD", "live", ("list-no-rounds",), kind="live", V=1, K={1: 2, 2: 1}, KL=3, fin=True,
         **RIVAL)
scenario("live: AB to BC, both lists half decided", "live", ("hash-without-change",), kind="live", nodes="ABC",
         base="AB", cands={2: ("BC",)}, V=1, K=2, KL=2, fin=True)
scenario("live: A to ABC, both lists half decided", "live", (), kind="live", nodes="ABC", base="A",
         cands={2: ("ABC",)}, V=1, K=2, KL=2, fin=True)
scenario("live: AB to BC, 2 versions", "live", ("below-not-carried",), kind="live", nodes="ABC", base="AB",
         cands={2: ("BC",)}, V=2, K=2, KL=1)
scenario("live: AB to BC to C, two changes", "live", (), kind="live", nodes="ABC", base="AB",
         cands={2: ("BC",), 3: ("C",)}, V=1, K=2, KL=2, fin=True)
scenario("live: ABC to BCD, premise as first written", "live", (), kind="live", literal=True, want="STUCK",
         V=1, K={1: 2, 2: 1}, KL=2, fin=True, **ABCD)

# A proposal is the proposer's own vote in every bad run. Round 2 belongs to the dishonest voter C.
BAD = dict(kind="bad", nodes="ABC", base="ABC", V=1, K=3, bad="C", bad_rounds=(2,))
scenario("C signs twice in a round, nothing else", "bad", (), want="FOUND",
         bad_can=("double",), signed_promises=False, **BAD)
scenario("C hides or signs late, promises not signed", "bad", (), want="NOT-FOUND", signed_promises=False,
         bad_can=("hide", "late"), **BAD)
scenario("C proposes against the promises, not checked", "bad", (), want="NOT-FOUND",
         bad_can=(), signed_promises=False, checked_proposals=False, **BAD)
scenario("C signs twice, late, hides; promises signed", "bad", (), want="FOUND", **BAD)
scenario("C also invents a vote; promises signed", "bad", (), want="NOT-FOUND",
         bad_can=("double", "hide", "late", "invent"), **BAD)
scenario("B hides votes across ABC to BCD", "bad", (), want="FOUND", kind="bad", V=1, K=1, KL=1, bad="B",
         bad_rounds=(), **ABCD)
scenario("live: C dishonest, A and B finish", "bad", (), kind="live", safety=False, nodes="ABC", base="ABC",
         V=1, K=3, bad="C", bad_rounds=(2,), bad_can=("double", "hide", "late", "invent"), fin=True)

if __name__ == "__main__":
    main()
