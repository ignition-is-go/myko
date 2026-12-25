#!/usr/bin/env python3
"""Model checks of one sequence of decisions for each owner, the alternative to votes for each strict record.

Standard library only. Run:  python3 sequence.py [-v] [--filter=TEXT] [--jobs=N] [--cap=STATES] [--slow] [group ...]
A scenario marked slow has run to 40,000,000 states without an end. Its rule breaks are run without --slow too.

The rules are stated in SEQUENCE.md beside this file, and RULES names every part of a sentence that a run can drop. As
in rounds.py, a message is never removed, so it may arrive late, twice or never, and every interleaving is explored
breadth first. The searches (safe and live) are those of rounds.py.

A decision is a value: a tuple of changes, at most one of a kind.
  ("x",), ("z",)          two rival changes of ordinary records
  ("L", list, bound)      the next node list, with the receipts that its statements show
  ("K", cut)              the removal of a key that forked after e1 into a2, a3 and b2
  ("M", major)            the level of a package
  ("R", rank)             signed by a recovery key and not by votes
A line is the tuple of the decisions from place 1 on. It stands for the hash of its last decision, because each decision
holds the hash of the one below. A list is named by the line that ends with the decision that set it.
"""
import itertools
import multiprocessing
import resource
import sys
import time

import rounds
from rounds import Capped, bfs_live, bfs_safe, tag

VERBOSE = "-v" in sys.argv
FILTER = next((a[9:] for a in sys.argv if a.startswith("--filter=")), "")
JOBS = int(next((a[7:] for a in sys.argv if a.startswith("--jobs=")), "1"))

RULES = {
    "holds-only-the-top": (1, "a node keeps a finished decision only with every one below it"),
    "above-unfinished": (1, "a place is decided only on a finished one below"),
    "old-list-goes-on": (2, "the newest change of the list below a place says who decides it"),
    "no-hash-below": (3, "a vote names the decision below by its hash"),
    "promises-outlive-list": (4, "a round belongs to one list"),
    "promise-in-memory": (5, "the own round is on disk"),
    "vote-in-memory": (5, "the kept vote is on disk"),
    "torn-promise": (5, "nothing happens between reading the kept vote and writing the promise"),
    "torn-vote": (5, "nothing happens between checking a proposal and writing the vote"),
    "torn-statement": (5, "nothing happens between reading the receipts and writing the statement"),
    "hash-only": (6, "a promise shows the vote with the whole decision"),
    "hides-finished": (6, "a promise shows the finished decisions"),
    "minority-promises": (7, "a majority promised"),
    "free-choice": (7, "a shown vote for the place binds the proposer"),
    "take-lowest": (7, "it is the highest shown vote that binds"),
    "sole-voter-skips": (7, "a sole voter is no exception"),
    "sign-below-promise": (8, "a voter signs nothing below its own round"),
    "vote-no-promise": (8, "signing in a round raises the voter's own round"),
    "proposer-exempt": (8, "the proposer is bound like any voter"),
    "two-in-a-round": (8, "a voter signs one decision for a place in a round"),
    "refuse-second": (8, "a voter may sign another decision in a higher round"),
    "refuse-at-vote": (8, "a voter judges a decision by it and those below, not by what it alone knows"),
    "mixed-rounds": (9, "the votes are of one round"),
    "minority-decides": (9, "a majority signed"),
    "no-acceptance": (10, "a change of the list carries acceptances"),
    "added-by-majority": (10, "each added voter accepted, not only a majority of the new list"),
    "only-added-accept": (10, "a majority of the new list accepted, not only the added voters"),
    "change-without-statements": (10, "a change of the list carries statements of receipts"),
    "receipts-after-statement": (11, "a voter that stated its receipts signs none until it holds that place"),
    "statement-ages": (11, "a statement of receipts counts for the one place that it names"),
    "minority-states": (11, "a majority stated its receipts"),
    "receipts-add": (12, "receipts under two lists do not add up"),
    "count-non-voter": (12, "a receipt counts only when its signer votes on the list it names"),
    "both-branches": (12, "a voter signs receipts for one branch only"),
    "forgets-bound": (12, "a voter is bound by the receipts that a change of the list names"),
    "cut-ignores-statements": (13, "the cut covers every receipt stated"),
    "cut-ignores-bound": (13, "the cut covers the receipts that changes of the list below name"),
    "level-without-majority": (14, "a majority of the current list stated that it reads the major"),
    "old-list-reads": (14, "it is a majority of the list that decides the place"),
    "readiness-ages": (14, "a statement of readiness counts for the change that follows the level it names"),
    "recovery-hides-vote": (15, "a recovery takes the highest kept vote in reach"),
    "recovery-hides-finished": (15, "a recovery follows the newest finished decision in reach"),
    "recovery-loses": (15, "where a recovery and votes decided one place, the recovery stands"),
    "recovery-no-promise": (15, "a voter that was read for a recovery signs nothing more under the old list"),
    "restore-unnoticed": (16, "a voter shown its own signature that its journal lacks signs nothing more"),
    "restore-noticed-late": (16, "the peers that saw the lost signatures are reached before it signs"),
    "restore-own-vote": (16, "the change by which it returns is decided without it"),
}
FIELDS = "LINE P W ACC READ PROM VOTES PROPS RCPT STMT BUILD SAID GAP".split()
LINE, P, W, ACC, READ, PROM, VOTES, PROPS, RCPT, STMT, BUILD, SAID, GAP = range(13)
E = frozenset()
FRESH = ((), 0, None, False, None, E, E, E, E, E, 1, E, False)
NEVER = 99          # the round that a recovery asks for. Nothing is above it


def put(v, **kw):
    v = list(v)
    for k, x in kw.items():
        v[globals()[k]] = x
    return tuple(v)


def part(value, kind):
    return next((c for c in value if c[0] == kind), None)


def join(xs):
    xs = list(xs)
    return max((x[0] for x in xs), default=0), max((x[1] for x in xs), default=0)


def covers(c, x):
    return c[0] >= x[0] and c[1] >= x[1]


def show(line):
    return "[" + ", ".join("+".join("".join(map(str, c[:2])) for c in v) for v in line) + "]"


class Sequence:
    """One scenario. `then` maps a list to those that may follow it. `later` is the number of rounds under every list
    but the first. Without `learn` nobody takes over a finished decision, which only leaves out states. The key is
    removed at place `key_from` or later. `extra` is what else may be decided: "both" for two changes in one decision,
    "K" for the removal, "M" for the level."""

    def __init__(self, nodes, base, V, K, then=None, extra=(), drop=(), ordinary=("x", "z"), accept=False, lost=(),
                 can=(), premise="reach", signers="", bad=None, reach=None, new=None, safety=True, ranks=(1,),
                 later=None, learn=True, key_from=1):
        self.nodes, self.N, self.V, self.K = nodes, len(nodes), V, K
        self.later, self.learn, self.key_from = later or K, learn, key_from
        self.ix = {c: i for i, c in enumerate(nodes)}
        self.base, self.then, self.extra, self.drop = base, then or {}, extra, frozenset(drop)
        assert self.drop <= RULES.keys(), self.drop - RULES.keys()
        self.ordinary, self.accept, self.prem, self.safety = ordinary, accept, premise, safety
        self.lost, self.can = frozenset(self.ix[c] for c in lost), frozenset(can)
        self.signers = frozenset(self.ix[c] for c in signers)
        self.bad = None if bad is None else self.ix[bad]
        self.reach = None if reach is None else tuple(self.ix[c] for c in reach)
        self.new, self.ranks = new, ranks
        self.receipts = "K" in extra
        names = [base] + sorted({c for cs in self.then.values() for c in cs} | ({new} if new else set()))
        sig = {}
        for i, c in enumerate(nodes):
            if i != self.bad:
                sig.setdefault((tuple(c in n for n in names), i in self.lost, i in self.signers,
                                bool(reach and c in reach)), []).append(i)
        self.classes = [g for g in sig.values() if len(g) > 1]
        self._list, self._q, self._lid, self._cmp, self._seen = {}, {}, {}, {}, {}
        self.entries = ((2, 0), (3, 0), (0, 2)) if "deep" in extra else ((2, 0), (0, 2))
        self.cuts = tuple((a, b) for a in sorted({0} | {e[0] for e in self.entries}) for b in (0, 2))
        self.init = (FRESH,) * self.N
        self.cover = set()

    # ---- the line --------------------------------------------------------------------------------
    def name(self, group):
        return "".join(self.nodes[i] for i in sorted(group))

    def lid(self, line):
        """The line up to the newest change of the list: the name of the list in force after `line` (2)."""
        if line not in self._lid:
            k = len(line)
            while k and not part(line[k - 1], "L"):
                k -= 1
            self._lid[line] = line[:k]
        return self._lid[line]

    def list(self, line):
        """The voters who decide the place after `line`."""
        if line not in self._list:
            at = self.lid(line)
            text = part(at[-1], "L")[1] if at else self.base
            self._list[line] = frozenset(self.ix[c] for c in text if c in self.ix), text
        return self._list[line][0]

    def seat(self, i, line):
        """(the list that node i acts under once it holds `line`, its voters). Without sentence 2 a voter that a
        change removed goes on under the list that it was on."""
        at = self.lid(line)
        if "old-list-goes-on" in self.drop:
            for k in range(len(at), -1, -1):
                if i in self.list(line[:k]) and self.lid(line[:k]) == line[:k]:
                    return line[:k], self.list(line[:k])
        return at, self.list(line)

    def quorums(self, voters):
        if voters not in self._q:
            self._q[voters] = [frozenset(q) for q in itertools.combinations(sorted(voters), len(voters) // 2 + 1)]
        return self._q[voters]

    def bound(self, line):
        """The receipts that the changes of the list below name (12, 13)."""
        return join(part(v, "L")[2] for v in line if part(v, "L"))

    def level(self, line):
        """(the major in force, the line that set it)."""
        for k in range(len(line), 0, -1):
            if part(line[k - 1], "M"):
                return part(line[k - 1], "M")[1], line[:k]
        return 1, ()

    def beats(self, a, b):
        """Whether a node that holds line b takes line a (1, 15)."""
        k = (a, b)
        if k not in self._cmp:
            out = len(a) > len(b)
            for x, y in zip(a, b):
                if x != y:
                    r, q = (part(v, "R") for v in (x, y))
                    out = bool(r and "recovery-loses" not in self.drop) and (not q or r > q or r == q and x > y)
                    break
            self._cmp[k] = out
        return self._cmp[k]

    def rounds(self, phase, at):
        k = self.later if at else self.K
        return (k,) if phase == "top" else range(1, k) if phase == "base" else range(1, k + 1)

    # ---- what a voter keeps ----------------------------------------------------------------------
    def holds(self, me, line, i=None, **kw):
        """The disk of `me` once it holds `line` finished. Its round starts again under another list."""
        if line == me[LINE]:
            return put(me, **kw) if kw else me
        p = me[P] if self.lid(line) == self.lid(me[LINE]) or (
            i is not None and self.seat(i, line)[0] == self.seat(i, me[LINE])[0]) else 0
        w = me[W] if me[W] and me[W][0][:len(line)] == line else None
        return put(me, **{"LINE": line, "P": p, "W": w, **kw})

    def may_sign(self, v, w):
        """Sentence 8, the part about the voter's own disk, once it holds what the proposal brings."""
        below, n, value = w
        if n < v[P] and "sign-below-promise" not in self.drop:
            return False
        kept = v[W]
        if kept and kept[0] == below:
            if "refuse-second" in self.drop:
                return False
            if kept[1] == n and "two-in-a-round" not in self.drop:
                return False
        if "refuse-at-vote" in self.drop and part(value, "K") and not covers(part(value, "K")[1], self.own(v)):
            return False
        return w not in v[VOTES]

    def signed(self, v, w):
        p = v[P] if "vote-no-promise" in self.drop else max(v[P], w[1])
        return put(v, W=w, P=p, VOTES=v[VOTES] | {w})

    @staticmethod
    def own(v):
        return join(e for _, e in v[RCPT])

    # ---- what may be proposed --------------------------------------------------------------------
    def stated(self, s, line):
        """Every bound that the statements of a majority show for the place after `line` (11)."""
        D, voters = self.drop, self.list(line)
        by = {q: [r for at, r in s[q][STMT] if at == line or "statement-ages" in D and line[:len(at)] == at]
              for q in voters}
        if "minority-states" in D:
            return {r for rs in by.values() for r in rs}
        return {join(rs) for Q in self.quorums(voters) for rs in itertools.product(*(by[q] for q in Q))}

    def free(self, s, line):
        """Every valid decision for the place after `line` that a free proposer may choose."""
        D, out, voters = self.drop, [], self.list(line)
        now = self._list[line][1]
        virgin = not any(v[VOTES] or v[LINE] for v in s)
        words = [(c,) for c in (self.ordinary[:1] if virgin else self.ordinary)]
        out += [(c,) for c in words]
        stated = self.stated(s, line) if self.receipts else {(0, 0)}
        for new in self.then.get(now, ()):
            group = frozenset(self.ix[c] for c in new)
            if self.accept and "no-acceptance" not in D:
                said = {i for i in group if s[i][ACC]}
                if 2 * len(said) <= len(group) and "only-added-accept" not in D:
                    continue
                if not group - voters <= said and "added-by-majority" not in D:
                    continue
            for r in {(0, 0)} if "change-without-statements" in D else stated:
                out.append((("L", new, r),))
                if "both" in self.extra:
                    out += [(c, ("L", new, r)) for c in words]
        if self.receipts and len(line) + 1 >= self.key_from and not any(part(v, "K") for v in line):
            for need in stated:
                if "cut-ignores-statements" in D:
                    need = (0, 0)
                if "cut-ignores-bound" not in D:
                    need = join((need, self.bound(line)))
                cuts = [("K", c) for c in self.cuts if covers(c, need)]
                if "both" in self.extra:        # a voter and its key are removed in one decision
                    out += [(c, v[0]) for c in cuts for v in out if len(v) == 1 and v[0][0] == "L"]
                out += [(c,) for c in cuts]
        if "M" in self.extra:
            major, at = self.level(line)
            if major == 2:
                out.append((("M", 1),))
            else:
                said = {i for i, v in enumerate(s) if any(a == at or "readiness-ages" in D for a in v[SAID])}
                lists = {self.list(line[:k]) for k in range(len(line) + 1)} if "old-list-reads" in D else {voters}
                if "level-without-majority" in D and said or any(2 * len(said & c) > len(c) for c in lists):
                    out.append((("M", 2),))
        return list(dict.fromkeys(out))

    # ---- what is decided -------------------------------------------------------------------------
    def decided(self, s):
        tally = {}
        for q, v in enumerate(s):
            for w in v[VOTES]:
                k = w
                if "mixed-rounds" in self.drop:
                    k = (w[0], 0, w[2])
                tally.setdefault(k, set()).add(q)
        out = {}
        for (below, n, value), qs in tally.items():
            groups = {self.list(below)}
            if "old-list-goes-on" in self.drop:
                groups |= {self.list(below[:k]) for k in range(len(below))}
            if any(2 * len(qs & c) > len(c) for c in groups) or "minority-decides" in self.drop:
                out[below + (value,)] = n, self.name(qs)
        for v in s:             # a decision of a recovery key has no votes
            for k in range(len(v[LINE])):
                if part(v[LINE][k], "R"):
                    out[v[LINE][:k + 1]] = "recovery key", ""
        return out

    def inv(self, s):
        self.note(s)
        if not self.safety:
            return None
        votes = tuple([v[VOTES] for v in s])
        if self.reach:
            votes += tuple([v[LINE] for v in s])
        if votes not in self._seen:
            lines = self.decided(s)
            self._seen[votes] = lines, self.split(lines) or self.recovered(s, lines)
        lines, msg = self._seen[votes]
        if msg:
            return msg
        for a, b in itertools.combinations({v[LINE] for v in s}, 2) if self.reach else ():
            if not self.beats(a, b) and not self.beats(b, a):
                return f"PARTED: one node holds {show(a)} and one holds {show(b)}, and neither ever takes the other's"
        for v in s if self.drop <= {"no-hash-below"} else ():
            if v[LINE] and v[LINE] not in lines:
                return f"HOLE: a node took {show(v[LINE])} for finished, and nobody decided it"
        return self.receipted(s, lines) or self.unread(s, lines)

    def split(self, lines):
        for a, b in itertools.combinations(sorted(lines, key=lambda x: (len(x), x)), 2):
            for k, (x, y) in enumerate(zip(a, b)):
                if x != y:
                    if part(x, "R") or part(y, "R"):
                        break
                    return (f"SPLIT: place {k + 1} is decided as {show((x,))} ({lines.get(a[:k + 1])}) and as "
                            f"{show((y,))} ({lines.get(b[:k + 1])})")
        for a in lines if not self.drop else ():
            if a[:-1] and a[:-1] not in lines:
                return f"HOLE: {show(a)} is decided and the place below is not"
        return None

    def receipted(self, s, lines):
        if not self.receipts:
            return None
        D, by = self.drop, {}
        for i, v in enumerate(s):
            for at, e in v[RCPT]:
                if i in self.list(at) or "count-non-voter" in D:
                    by.setdefault(() if "receipts-add" in D else at, {}).setdefault(i, []).append(e)
        stand = set()
        for at, rs in by.items():
            some = {self.list(x) for x in lines} | {self.list(())} if "receipts-add" in D else {self.list(at)}
            for voters in some:
                for e in self.entries:
                    n = sum(any(covers(r, e) for r in es) for es in rs.values())
                    if 2 * n > len(voters):
                        stand.add(e)
        if {e[0] > 0 for e in stand} == {True, False}:
            return "BOTH-STAND: both branches hold receipts from a majority of voters"
        for line in lines:
            cut = part(line[-1], "K")
            for e in stand if cut else ():
                if not covers(cut[1], e):
                    return f"MAJORITY-LOST: the cut {cut[1]} drops {e}, which a majority receipted"
        return None

    def unread(self, s, lines):
        """A level is decided only when a majority of the list that decided it read the major at some time since the
        level before. BUILD is 1, 2, or 3 for a build that was put back, and SAID has a statement for each time."""
        if "M" not in self.extra:
            return None
        for line in lines:
            if part(line[-1], "M") == ("M", 2):
                at, voters = self.level(line[:-1])[1], self.list(line[:-1])
                read = {i for i in voters if at in s[i][SAID]}
                if 2 * len(read) <= len(voters):
                    return f"UNREADABLE: {show(line)} is decided and only {self.name(read)} read the major"
        return None

    def recovered(self, s, lines):
        """What a recovery may not lose: a decision that a node in reach held finished when the key signed, and one
        that a voter in reach helped to decide, at any time. A change of the list alone is replaced."""
        for line in lines:
            r = part(line[-1], "R")
            if r and r[2]:
                return f"RECOVERY-LOST: {show(r[2])} was held in reach and {show(line)} drops it"
            for a in lines if r else ():
                if len(a) == len(line) and a[:-1] == line[:-1] and not part(a[-1], "R") and not {
                        c for c in a[-1] if c[0] != "L"} <= set(line[-1]) and any(
                        w[0] == a[:-1] and w[2] == a[-1] for j in self.reach for w in s[j][VOTES]):
                    return f"RECOVERY-LOST: {show(a)} was decided with a voter in reach and {show(line)} drops it"
        return None

    def note(self, s):
        """The roles and states that the runs reach. SEQUENCE.md lists what the text allows."""
        c = self.cover
        top = max([v[LINE] for v in s], key=len)
        for i, v in enumerate(s):
            if (i, v, len(top)) in c:
                continue
            c.add((i, v, len(top)))
            line = v[LINE]
            on = [k for k, _ in itertools.groupby(i in self.list(line[:k]) for k in range(len(line) + 1))]
            if on[-1]:
                role = "voter" if on == [True] else "added voter" if len(on) == 2 else "voter that left and came back"
            else:
                role = "removed voter" if len(on) > 1 else "receipt signer" if i in self.signers else \
                    "node on no list yet"
            c.add(role)
            w = v[W]
            if w:
                c.add(f"{role}, open vote")
                if part(w[2], "L"):
                    c.add(f"{role}, open vote for a change of the list")
                    if i not in {self.ix[x] for x in part(w[2], "L")[1]}:
                        c.add(f"{role}, votes for its own removal")
            if v[P] and not w:
                c.add(f"{role}, promised and has no open vote")
            if len(top) > len(line):
                c.add(f"{role}, behind by {len(top) - len(line)}")
                if self.lid(top) != self.lid(line):
                    c.add(f"{role}, does not know of the newest list")
            if any(at == line for at, _ in v[STMT]):
                c.add(f"{role}, stated its receipts for the open place")
            if any(line[:len(at)] == at and at != line for at, _ in v[STMT]):
                c.add(f"{role}, its statement lost to another decision or was used")
            if any(part(x, "R") for x in line):
                c.add(f"{role}, after a recovery")
            if any(part(x, "L") and len(x) > 1 for x in line):
                c.add("a list and an ordinary change in one decision")

    # ---- steps -----------------------------------------------------------------------------------
    def succ(self, s, phase="all"):
        """[(label, nodes that must be alive, state)]."""
        D, N, nm, out, top = self.drop, self.N, self.nodes, [], phase == "top"

        def go(label, need, i, v):
            out.append((label, need | 1 << i, s[:i] + (v,) + s[i + 1:]))

        def mask(Q):
            return sum(1 << q for q in Q)

        for i, me in enumerate(s):
            line = me[LINE]
            if i in self.lost:          # it answers once at most, and is then gone
                if "answer" in self.can and not me[ACC]:
                    go(f"{nm[i]} accepts the next list", 0, i, put(me, ACC=True))
                continue

            # Sentences 1 and 9: learn finished decisions, from a holder or from votes.
            for j, u in enumerate(s if self.learn or top else ()):
                if u[LINE] != line and not u[GAP] and self.beats(u[LINE], line):
                    go(f"{nm[i]} gets {show(u[LINE])} from {nm[j]}", 1 << j, i,
                       self.holds(me, u[LINE], i, GAP=False))
            tally = {}
            for q, u in enumerate(s):
                for below, n, value in ((u[W],) if u[W] else ()) if top else u[VOTES]:
                    if below == line or "no-hash-below" in D and len(below) == len(line) and \
                            len(self.lid(below)) == len(self.lid(line)):
                        tally.setdefault((0 if "mixed-rounds" in D else n, value), set()).add(q)
            for (n, value), qs in tally.items() if self.learn or top else ():
                groups = [frozenset((q,)) for q in qs] if "minority-decides" in D else self.quorums(self.list(line))
                for Q in groups:
                    if Q <= qs:
                        go(f"{nm[i]} holds {show(line + (value,))} finished, signed {self.name(Q)}", mask(Q), i,
                           self.holds(me, line + (value,), i))

            if self.accept and not me[ACC] and any(nm[i] in c for cs in self.then.values() for c in cs):
                go(f"{nm[i]} accepts the next list", 0, i, put(me, ACC=True))
            if self.receipts and not top:
                self.receipt_steps(i, me, go)
            if "M" in self.extra:
                self.level_steps(i, me, go)
            if self.reach and i == self.reach[-1] and not any(part(v, "R") for v in line):
                self.recover(s, i, go, mask)

            at, voters = self.seat(i, line)
            if i not in voters:
                continue
            if i == self.bad:
                self.lies(s, i, me, phase, go)
            if "promise-in-memory" in D and me[P]:
                go(f"{nm[i]} restarts without its own round", 0, i, put(me, P=0))
            if "vote-in-memory" in D and me[W]:
                go(f"{nm[i]} restarts without its kept vote", 0, i, put(me, W=None))
            if self.receipts and not any(at == line for at, _ in me[STMT]):
                shown = me[READ][1] if me[READ] and me[READ][0] == "r" else self.own(me)
                if "torn-statement" in D and me[READ] is None:
                    go(f"{nm[i]} reads its receipts for a statement", 0, i, put(me, READ=("r", self.own(me))))
                go(f"{nm[i]} states for place {len(line) + 1} that its receipts go to {shown}", 0, i,
                   put(me, STMT=me[STMT] | {(line, shown)}, READ=me[READ] if me[READ] and me[READ][0] != "r" else None))

            # Sentence 6: promise a round of the list in force.
            if "torn-promise" in D and me[READ] is None and me[W] is None:
                go(f"{nm[i]} reads its kept vote for a promise", 0, i, put(me, READ=("p", me[W])))
            for n in self.rounds(phase, at):
                if n > me[P]:
                    torn = me[READ] and me[READ][0] == "p"
                    w = me[READ][1] if torn else me[W]
                    held = at if "hides-finished" in D else line
                    go(f"{nm[i]} promises round {n} under list {show(at)}, showing {w and (w[1], show(w[2:]))} and "
                       f"finished {show(held)}", 0, i,
                       put(me, P=n, PROM=me[PROM] | {(at, n, held, w)}, READ=None if torn else me[READ]))

            # Sentence 8: sign a proposal. It brings the finished decisions that the voter lacks.
            if me[READ] and me[READ][0] == "v":
                w = me[READ][1]
                go(f"{nm[i]} writes and sends its vote for {show(w[2:])} in round {w[1]}", 0, i,
                   put(self.signed(me, w), P=max(me[P], w[1])))
            for o, u in enumerate(s):
                for w in u[PROPS] if o != i else ():
                    if w[1] not in self.rounds(phase, self.seat(i, w[0])[0]):
                        continue
                    if w[0] != line and not self.beats(w[0], line):
                        continue
                    base = self.holds(me, w[0], i)
                    if i not in self.seat(i, w[0])[1] or not self.may_sign(base, w):
                        continue
                    if "holds-only-the-top" in D and len(w[0]) > len(line) + 1:
                        base = put(base, GAP=True)
                    if "torn-vote" in D and me[READ] is None and base[LINE] == line:
                        go(f"{nm[i]} checks {show(w[2:])} in round {w[1]} and has not signed yet", 0, i,
                           put(me, READ=("v", w)))
                    go(f"{nm[i]} signs {show(w[2:])} at place {len(w[0]) + 1} in round {w[1]}", 1 << o, i,
                       self.signed(base, w))
            self.propose(s, i, me, at, voters, phase, go, mask)
        return out

    def propose(self, s, i, me, at, voters, phase, go, mask):
        D, nm = self.drop, self.nodes
        if me[GAP]:
            return
        for n in self.rounds(phase, at):
            if any(o != i and w[1] == n and self.seat(o, w[0])[0] == at for o, u in enumerate(s) for w in u[PROPS]):
                continue            # the round is another proposer's (4)
            older = "promises-outlive-list" in D
            by = {q: [r for r in s[q][PROM] if r[1] == n and (r[0] == at or older and at[:len(r[0])] == r[0])]
                  for q in voters}
            if "sole-voter-skips" in D and len(voters) == 1:
                by[i] = [(at, n, me[LINE], None)]
            if not by[i]:
                continue
            groups = [frozenset((i,))] if "minority-promises" in D else [Q for Q in self.quorums(voters) if i in Q]
            seen = set()
            for Q in groups:
                for rs in itertools.product(*(by[q] for q in sorted(Q))):
                    line = me[LINE]
                    for r in rs:
                        if self.beats(r[2], line):
                            line = r[2]
                    lines = [line]
                    if "above-unfinished" in D and me[W] and me[W][0] == line:
                        lines.append(line + (me[W][2],))
                    for line in lines:
                        if len(line) >= self.V or self.seat(i, line)[0] != at:
                            continue
                        votes = [r[3] for r in rs if r[3] and r[3][0] == line]
                        pick = min if "take-lowest" in D else max
                        high = pick(votes, key=lambda w: w[1], default=None)
                        bound = high and "free-choice" not in D
                        base = self.holds(me, line, i)
                        for value in (high[2],) if bound else self.free(s, line):
                            w = (line, n, value)
                            if w in me[PROPS] or any(a[:2] == w[:2] for a in me[PROPS]) and "two-in-a-round" not in D:
                                continue
                            if "proposer-exempt" in D:
                                if w in me[VOTES]:
                                    continue
                            elif not self.may_sign(base, w):
                                continue
                            need = [mask(Q)]
                            if bound and "hash-only" in D:
                                need = [mask(Q) | 1 << j for j, u in enumerate(s) if w[2] in [a[2] for a in u[PROPS]]]
                            t = self.signed(base, w)
                            t = put(t, PROPS=me[PROPS] | {w})
                            for m in need:
                                if (w, m) not in seen:
                                    seen.add((w, m))
                                    go(f"{nm[i]} proposes and signs {show((value,))} at place {len(line) + 1} in round "
                                       f"{n}, on the promises of {self.name(Q)}", m, i, t)

    def receipt_steps(self, i, me, go):
        """Sentences 11 and 12."""
        D, line = self.drop, me[LINE]
        voter = i in self.list(line)
        if not (voter or i in self.signers) or any(part(v, "K") for v in line):
            return
        if any(at == line for at, _ in me[STMT]) and "receipts-after-statement" not in D:
            return
        at = self.lid(line)
        held = self.own(me) if "forgets-bound" in D else join((self.own(me), self.bound(line)))
        for e in self.entries:
            if "both-branches" not in D and not covers(e, held):
                continue
            if any(a == at and covers(r, e) for a, r in me[RCPT]):
                continue
            go(f"{self.nodes[i]} receipts {e} under list {show(at)}", 0, i, put(me, RCPT=me[RCPT] | {(at, e)}))

    def level_steps(self, i, me, go):
        """Sentence 14. A build is upgraded once and may be put back once."""
        line, (major, at) = me[LINE], self.level(me[LINE])
        if me[BUILD] == 1:
            go(f"{self.nodes[i]} upgrades its build", 0, i, put(me, BUILD=2))
        if me[BUILD] == 2:
            if i in self.list(line) and major == 1 and at not in me[SAID]:
                go(f"{self.nodes[i]} states that it reads the major, after {show(at)}", 0, i,
                   put(me, SAID=me[SAID] | {at}))
            if "back" in self.can:
                go(f"{self.nodes[i]} puts its old build back", 0, i, put(me, BUILD=3))

    def recover(self, s, i, go, mask):
        """Sentence 15. The recovery key signs on the new node, on what the nodes in reach hold. Each voter among them
        first promised to sign nothing more under the old list."""
        D, held = self.drop, [s[j] for j in self.reach]
        line = ()
        for v in held:
            if self.beats(v[LINE], line):
                line = v[LINE]
        voters = self.list(line)
        ready = all(v[P] == NEVER for j, v in zip(self.reach, held) if j in voters)
        if not ready and "recovery-no-promise" not in D:
            for j in self.reach:
                if j in voters and s[j][P] != NEVER:
                    go(f"{self.nodes[j]} holds {show(line)} and promises the recovery to sign nothing more", mask(
                        self.reach), j, self.holds(s[j], line, P=NEVER))
            return
        if len(line) >= self.V:
            return
        votes = [v[W] for v in held if v[W] and v[W][0] == line]
        high = max(votes, key=lambda w: w[1], default=None)
        keep = [c for c in high[2] if c[0] != "L"] if high else []
        lost = ()
        if "recovery-hides-finished" in D and line:
            lost, line, keep = (line[-1],), line[:-1], []
        elif "recovery-hides-vote" in D:
            keep = []
        for rank in self.ranks:
            value = tuple(keep) + (("L", self.new, (0, 0)), ("R", rank, lost))
            go(f"the recovery key signs {show((value,))} at place {len(line) + 1}", mask(self.reach), i,
               self.holds(s[i], line + (value,)))

    def lies(self, s, i, me, phase, go):
        """What the dishonest voter may do beyond the rules, as in rounds.py."""
        nm, line, at = self.nodes[i] + " (dishonest)", me[LINE], self.lid(me[LINE])
        for u in s:
            for w in u[PROPS]:
                if w[0] == line and w[1] in self.rounds(phase, at) and w not in me[VOTES]:
                    if any(a[:2] == w[:2] for a in me[VOTES]) and "double" not in self.can:
                        continue
                    if w[1] < me[P] and "late" not in self.can:
                        continue
                    go(f"{nm} signs {show(w[2:])} in round {w[1]}", 0, i,
                       put(me, VOTES=me[VOTES] | {w}, W=w if not me[W] or w[1] >= me[W][1] else me[W],
                           P=max(me[P], w[1])))
        if "double" in self.can:
            for w in me[PROPS]:
                for value in self.free(s, w[0]) if w[0] == line else ():
                    a = w[:2] + (value,)
                    if a not in me[PROPS] and self.allowed(s, a):
                        go(f"{nm} proposes {show((value,))} too in its round {a[1]}", 0, i,
                           put(me, PROPS=me[PROPS] | {a}, VOTES=me[VOTES] | {a}))
        for n in self.rounds(phase, at):
            if n > me[P]:
                if "hide" in self.can and me[W]:
                    go(f"{nm} promises round {n} and hides its vote", 0, i,
                       put(me, P=n, PROM=me[PROM] | {(at, n, line, None)}))
                if "hide" in self.can and line:
                    go(f"{nm} promises round {n} and hides {show(line[-1:])}", 0, i,
                       put(me, P=n, PROM=me[PROM] | {(at, n, at, None)}))
                if "invent" in self.can:
                    for r in range(1, n):
                        for value in self.free(s, line):
                            go(f"{nm} promises round {n} and shows an invented vote for {show((value,))} in round {r}",
                               0, i, put(me, P=n, PROM=me[PROM] | {(at, n, line, (line, r, value))}))

    def allowed(self, s, a):
        at = self.lid(a[0])
        for Q in self.quorums(self.list(a[0])):
            for rs in itertools.product(*([r for r in s[q][PROM] if r[:2] == (at, a[1])] for q in sorted(Q))):
                votes = [r[3] for r in rs if r[3] and r[3][0] == a[0]]
                high = max(votes, key=lambda w: w[1], default=None)
                if not high or high[2] == a[2]:
                    return True
        return False

    def proof(self, s):
        b = s[self.bad]
        for a in b[VOTES]:
            for w in b[VOTES]:
                if a[:2] == w[:2] and a != w:
                    return f"its two votes at place {len(w[0]) + 1}, round {w[1]}"
            for at, n, held, shown in b[PROM]:
                if self.lid(a[0]) == at and a[1] < n and (len(a[0]), a[1]) > (
                        len(held), shown[1] if shown and shown[0] == held else 0) and len(a[0]) >= len(held):
                    return f"its promise of round {n} hides its vote of round {a[1]}"
        return None

    # ---- the liveness premise --------------------------------------------------------------------
    def premise(self, s, S):
        """A majority of the list after the newest finished decision that a live node holds, and of every list that
        somebody voted for above it."""
        alive = frozenset(i for i in range(self.N) if S >> i & 1)

        def many(voters):
            return 2 * len(alive & voters) > len(voters)
        if alive & self.lost:
            return False
        if self.prem == "new-lost":
            return self.list(()) <= alive
        if self.prem == "old-majority":
            return many(self.list(()))
        line = ()
        for i in alive:
            if not s[i][GAP] and self.beats(s[i][LINE], line):
                line = s[i][LINE]
        lists = {self.list(w[0] + (w[2],)) for v in s for w in v[VOTES] if len(w[0]) >= len(line) and part(w[2], "L")}
        if self.prem == "old-may-leave" and lists:
            return all(map(many, lists))
        return many(self.list(line)) and all(map(many, lists))

    def done(self, s):
        return sum(1 << i for i, v in enumerate(s) if i != self.bad and len(v[LINE]) >= self.V and not v[GAP])


class Restored(Sequence):
    """B's disk may be saved once and put back once, at any time. What B sent stays with the others. It returns by a
    change to the list "ABC*", which is the same voters with B under its new start id (16)."""
    SAVED, WHERE, SAW = 13, 14, 15

    def __init__(self, marked=False, **kw):
        super().__init__(nodes="ABC", base="ABC", then={"ABC": ("ABC*",)}, accept=True, **kw)
        self.marked, self.b = marked, 1
        self.classes = [[0, 2]]
        self.ix["*"] = 1
        self.init = (FRESH + (None, 0, False),) * 3

    def succ(self, s, phase="all"):
        b, out, sent = self.b, [], (PROM, VOTES, PROPS)
        B = s[b]
        for label, need, t in super().succ(s, phase):
            i = next(k for k in range(3) if t[k] is not s[k])
            v = t[i]
            if i != b:
                if need >> b & 1 and not B[self.WHERE]:
                    v = v[:self.SAW] + (True,)
            elif not B[self.WHERE]:
                if v[ACC] and not B[ACC]:       # the acceptance that names its new start id
                    continue
            elif B[self.WHERE] == 1:
                if len(self.lid(v[LINE])) > len(self.lid(B[LINE])):
                    v = v[:self.WHERE] + (2, v[self.SAW])
                elif any(v[f] != B[f] for f in sent) and not self.signs(s, need, v):
                    continue
            out.append((label, need, s[:i] + (v,) + s[i + 1:]))
        if not B[self.WHERE]:
            if B[self.SAVED] is None:
                out.append(("B's disk is saved", 1 << b, s[:b] + (B[:13] + (B[:13],) + B[14:],) + s[b + 1:]))
            elif self.marked or any(B[self.SAVED][f] != B[f] for f in sent):
                old = list(B[self.SAVED])
                for f in sent:
                    old[f] = B[f]
                out.append(("B is restored from the backup", 1 << b, s[:b] + (tuple(old) + (None, 1, False),) +
                            s[b + 1:]))
        return out

    def signs(self, s, need, v):
        if "restore-unnoticed" in self.drop:
            return True
        if "restore-noticed-late" in self.drop:
            others = [u[self.SAW] for i, u in enumerate(s) if i != self.b and (need == 1 << self.b or need >> i & 1)]
            return not (all if need == 1 << self.b else any)(others)
        if "restore-own-vote" in self.drop:     # it helps to decide the change by which it returns, and nothing else
            new = v[VOTES] - s[self.b][VOTES]
            return v[PROM] != s[self.b][PROM] or all(part(w[2], "L") for w in new)
        return False


# What the text allows a node to be, and the states it allows each to be in. The intended runs must reach all of them.
VOTING = ("voter", "added voter", "voter that left and came back")
ALLOWED = {"removed voter", "receipt signer", "node on no list yet", "a list and an ordinary change in one decision",
           "voter, votes for its own removal", "removed voter, behind by 1", "receipt signer, behind by 1",
           "node on no list yet, does not know of the newest list", "removed voter, does not know of the newest list",
           "added voter, after a recovery", "voter, after a recovery"} | set(VOTING) | {
    f"{role}, {state}" for role in VOTING for state in (
        "open vote", "promised and has no open vote", "behind by 1")} | {
    f"{role}, {state}" for role in VOTING[:2] for state in (
        "open vote for a change of the list", "does not know of the newest list",
        "stated its receipts for the open place", "its statement lost to another decision or was used")}


# =============================================================================
# registry
# =============================================================================
SCENARIOS = {}


def scenario(name, group, muts=(), cls=Sequence, **kw):
    assert (group, name) not in SCENARIOS, name
    SCENARIOS[group, name] = cls, kw, muts


ABC = dict(nodes="ABC", base="ABC")
SMALL = dict(nodes="ABC", base="AB", then={"AB": ("BC",)})
SHIFT = dict(nodes="ABCD", base="ABC", then={"ABC": ("BCD",)})
SWAP = dict(nodes="ABCD", base="ABC", then={"ABC": ("ABD",)})
RIVAL = dict(nodes="ABCD", base="ABC", then={"ABC": ("BCD", "ABD")})
TWO_NEW = dict(nodes="ABCDE", base="ABC", then={"ABC": ("ADE",)})

scenario("3 voters, 1 place, rounds 1-3", "fixed", (
    "promise-in-memory", "vote-in-memory", "torn-promise", "torn-vote", "sign-below-promise", "minority-promises",
    "free-choice", "take-lowest", "proposer-exempt", "two-in-a-round", "vote-no-promise", "minority-decides"),
    V=1, K=3, **ABC)
scenario("3 voters, 1 place, rounds 1-4", "fixed", ("mixed-rounds",), V=1, K=4, learn=False, **ABC)
scenario("3 voters, 2 places, rounds 1-2", "fixed", ("above-unfinished", "hides-finished", "free-choice"), V=2, K=2,
         **ABC)
scenario("4 voters, 1 place, rounds 1-2", "fixed", V=1, K=2, nodes="ABCD", base="ABCD")
scenario("5 voters, 1 place, rounds 1-2", "fixed", V=1, K=2, nodes="ABCDE", base="ABCDE")
scenario("1 voter, 3 places, rounds 1-2", "fixed", V=3, K=2, nodes="A", base="A")

scenario("ABC to BCD, 2 places, rounds 1-2, then 1", "change", V=2, K=2, later=1, **SHIFT)
scenario("ABC to BCD, 2 places, round 1, then 1-2", "change", V=2, K=1, later=2, extra=("both",), **SHIFT)
scenario("ABC to BCD, 3 places, round 1", "change", V=3, K=1, **SHIFT)
scenario("AB to BC, 3 places, rounds 1-2", "change", V=3, K=2, **SMALL)
scenario("ABC to C, 3 places, round 1", "change", V=3, K=1, nodes="ABC", base="ABC", then={"ABC": ("C",)})
scenario("ABC to C, 2 places, rounds 1-2", "change", ("old-list-goes-on",), V=2, K=2, nodes="ABC", base="ABC",
         then={"ABC": ("C",)})
scenario("ABC to D, 2 places, rounds 1-2", "change", V=2, K=2, nodes="ABCD", base="ABC", then={"ABC": ("D",)})
scenario("A to ABC, 2 places, rounds 1-2", "change", ("sole-voter-skips",), V=2, K=2, nodes="ABC", base="A",
         then={"A": ("ABC",)})
scenario("A to AB to ABC to AB to A, 5 places, round 1", "change", V=5, K=1, nodes="ABC", base="A", ordinary=("x",),
         then={"A": ("AB",), "AB": ("ABC", "A"), "ABC": ("AB",)})

scenario("ABC to BC or AB, 2 places, rounds 1-2", "rival", V=2, K=2, nodes="ABC", base="ABC",
         then={"ABC": ("BC", "AB")})
scenario("ABC to BCD or ABD, 1 place, rounds 1-3", "rival", ("free-choice", "sign-below-promise"), V=1, K=3,
         learn=False, **RIVAL)
scenario("ABC to BCD or ABD, then the other, 3 places", "rival", V=3, K=1, ordinary=("x",), nodes="ABCD", base="ABC",
         then={"ABC": ("BCD", "ABD"), "BCD": ("ABD",), "ABD": ("BCD",)})

scenario("A to B to C, 4 places, round 1", "chain", V=4, K=1, nodes="ABC", base="A",
         then={"A": ("B",), "B": ("C",)})
scenario("AB to B to BC, 3 places, rounds 1-2", "chain", V=3, K=2, nodes="ABC", base="AB",
         then={"AB": ("B",), "B": ("BC",)})
scenario("AB to BC to CD, 3 places, round 1", "chain", V=3, K=1, nodes="ABCD", base="AB",
         then={"AB": ("BC",), "BC": ("CD",)})
scenario("ABC to BCD to D, 3 places, round 1", "chain", V=3, K=1, nodes="ABCD", base="ABC",
         then={"ABC": ("BCD",), "BCD": ("D",)})

scenario("A stays, ABC to ABD, rounds 1-2, then 1", "return", V=2, K=2, later=1, **SWAP)
scenario("A leaves and returns, AB to B to AB", "return", ("promises-outlive-list",), V=3, K=2, nodes="AB", base="AB",
         then={"AB": ("B",), "B": ("AB",)})
scenario("A leaves and returns, ABC to BCD to ABC", "return", V=3, K=1, nodes="ABCD", base="ABC",
         then={"ABC": ("BCD",), "BCD": ("ABC",)})
scenario("A stays through two, ABC to ABD to ABC", "return", V=3, K=1, nodes="ABCD", base="ABC",
         then={"ABC": ("ABD",), "ABD": ("ABC",)})
scenario("live: AB to B to AB", "return", live=True, V=3, K=2, nodes="AB", base="AB",
         then={"AB": ("B",), "B": ("AB",)})
scenario("live: ABC to BCD to ABC", "return", live=True, V=3, K=2, nodes="ABCD", base="ABC", ordinary=("x",),
         then={"ABC": ("BCD",), "BCD": ("ABC",)})

scenario("3 voters, 1 place, 3 rounds", "live", ("refuse-second",), live=True, V=1, K=3, **ABC)
scenario("3 voters, 2 places, 2 rounds", "live", live=True, V=2, K=2, **ABC)
scenario("3 voters, 3 places, 2 rounds", "live", ("holds-only-the-top",), live=True, V=3, K=2, ordinary=("x",), **ABC)
scenario("5 voters, 1 place, 2 rounds", "live", live=True, V=1, K=2, nodes="ABCDE", base="ABCDE")
scenario("AB to BC, 2 places, 3 rounds", "live", ("refuse-second",), live=True, V=2, K=3, **SMALL)
scenario("ABC to ABD, 2 places, 2 rounds", "live", ("hash-only",), live=True, V=2, K=2, **SWAP)
scenario("ABC to ABD, 1 place, 3 rounds", "live", live=True, V=1, K=3, **SWAP)
scenario("ABC to BCD or ABD, 2 places, 2 rounds", "live", ("refuse-second",), live=True, V=2, K=2, **RIVAL)
scenario("AB to BC to C, 3 places, 2 rounds", "live", live=True, V=3, K=2, nodes="ABC", base="AB",
         then={"AB": ("BC",), "BC": ("C",)})
scenario("ABC to BCD, old voters leave early", "live", live=True, V=2, K=2, premise="old-may-leave", want="STUCK",
         **SHIFT)
scenario("ABC to ADE, D and E vanish", "live", live=True, V=2, K=2, accept=True, premise="new-lost", lost="DE",
         can=("answer",), want="STUCK", **TWO_NEW)
scenario("ABC to ADE, D and E never answered", "live", ("no-acceptance",), live=True, V=2, K=2, accept=True,
         premise="new-lost", lost="DE", **TWO_NEW)
scenario("ABC to ABD, D never answered", "live", ("no-acceptance", "added-by-majority"), live=True, V=2, K=2,
         accept=True, premise="old-majority", lost="D", **SWAP)
scenario("ABC to C, C never answered", "live", ("only-added-accept",), live=True, V=2, K=2, accept=True,
         premise="old-majority", lost="C", nodes="ABC", base="ABC", then={"ABC": ("C",)})
scenario("ABC to ABD, D accepts and is lost, A and B stay", "live", live=True, V=2, K=2, accept=True, lost="D",
         can=("answer",), **SWAP)
scenario("ABC to ABD, D accepts and is lost, A too", "live", live=True, V=2, K=2, accept=True, premise="old-majority",
         lost="D", can=("answer",), want="STUCK", **SWAP)

scenario("C signs or proposes twice in a round", "bad", V=1, K=2, bad="C", can=("double",), want="FOUND", **ABC)
scenario("C also signs late and hides", "bad", V=1, K=2, bad="C", can=("double", "late", "hide"), want="FOUND", **ABC)
scenario("C hides a finished decision or a vote, 2 places", "bad", V=2, K=2, bad="C", can=("hide", "late"),
         want="FOUND", **ABC)
scenario("C shows a vote it invented", "bad", V=1, K=2, bad="C", can=("invent",), want="NOT-FOUND", **ABC)
scenario("live: C dishonest, A and B finish", "bad", live=True, safety=False, V=1, K=2, bad="C",
         can=("double", "late", "hide", "invent"), **ABC)

ONE_KEY = dict(ordinary=("x",), extra=("K",))
scenario("ABC, 1 place, rounds 1-2, receipts to a3", "removal", (
    "receipts-after-statement", "minority-states", "cut-ignores-statements", "two-in-a-round", "torn-statement",
    "both-branches"), V=1, K=2, learn=False, nodes="ABC", base="ABC", ordinary=(), extra=("K", "deep"))
scenario("ABC, 2 places, round 1", "removal", ("statement-ages",), V=2, K=1, **ABC, **ONE_KEY)
scenario("ABC to BCD, 2 places, round 1", "removal", (
    "change-without-statements", "forgets-bound", "cut-ignores-bound", "receipts-add"), slow=True, V=2, K=1,
    key_from=2, ordinary=(), extra=("K",), **SHIFT)
scenario("AB to ABC, 2 places, round 1", "removal", V=2, K=1, nodes="ABC", base="AB", ordinary=(), extra=("K",),
         then={"AB": ("ABC",)})
scenario("ABC to BC, 2 places, round 1", "removal", V=2, K=1, nodes="ABC", base="ABC", ordinary=(), extra=("K",),
         then={"ABC": ("BC",)})
scenario("AB to B, the list and the key in one decision", "removal", ("cut-ignores-statements",), V=2, K=2, nodes="AB",
         base="AB", ordinary=(), extra=("K", "both"), then={"AB": ("B",)})
scenario("ABC to BC, the list and the key in one decision", "removal", ("cut-ignores-statements",), V=2, K=1,
         nodes="ABC", base="ABC", ordinary=(), extra=("K", "both"), then={"ABC": ("BC",)})
scenario("A to B to C, 3 places, rounds 1-2", "removal", (
    "change-without-statements", "forgets-bound", "cut-ignores-bound"), V=3, K=2, nodes="ABC", base="A", ordinary=(),
    extra=("K",), then={"A": ("B",), "B": ("C",)})
scenario("A to B to C, R signs receipts only, then votes", "removal", ("count-non-voter", "receipts-add"), V=3, K=1,
         nodes="ABR", base="A", signers="R", ordinary=(), extra=("K",), then={"A": ("AB",), "AB": ("ABR", "R")})
scenario("AB to AC to A, 3 places, rounds 1-2", "removal", V=3, K=2, nodes="ABC", base="AB", ordinary=(),
         extra=("K",), then={"AB": ("AC",), "AC": ("A",)})
scenario("live, ABC, 1 place, 3 rounds", "removal", ("refuse-at-vote",), live=True, V=1, K=3, learn=False,
         ordinary=(), extra=("K",), **ABC)
scenario("live, AB to BC, 2 places, 2 rounds", "removal", live=True, V=2, K=2, **{**SMALL, **ONE_KEY})

scenario("ABC to BCD, raise, lower, raise", "level", ("level-without-majority", "old-list-reads"), V=2, K=1,
         ordinary=(), extra=("M",), **SHIFT)
scenario("ABC, raise, lower, raise, builds put back", "level", ("readiness-ages",), V=3, K=1, ordinary=(),
         extra=("M",), can=("back",), **ABC)
scenario("live: ABC to BCD, raise", "level", live=True, V=2, K=2, ordinary=(), extra=("M",), **SHIFT)

scenario("ABC, B and C lost, A in reach, D new, 2 places", "recovery", (
    "recovery-hides-vote", "recovery-hides-finished", "recovery-no-promise"), V=2, K=2, later=1, nodes="ABCD",
    base="ABC", reach="AD", new="AD")
scenario("ABC to BCD unseen, A recovers to ACD, 2 places", "recovery", ("no-hash-below", "recovery-loses"), V=2, K=1,
         nodes="ABCD", base="ABC", reach="AD", new="ACD", then={"ABC": ("BCD",)})
scenario("ABC to BCD unseen, A recovers to ACD, 3 places", "recovery", V=3, K=1, ordinary=("x",), nodes="ABCD",
         base="ABC", reach="AD", new="ACD", then={"ABC": ("BCD",)})
scenario("sole voter A lost, D recovers", "recovery", V=3, K=2, nodes="AD", base="A", reach="D", new="D")
scenario("two recovery keys, ranks 1 and 2", "recovery", V=2, K=1, nodes="ABCD", base="ABC", reach="AD", new="AD",
         ranks=(1, 2))

for marked in (False, True):
    how = "marked by the tool" if marked else "shown its signatures"
    scenario(f"B restored, {how}, 1 place, rounds 1-2", "restore",
             () if marked else ("restore-unnoticed", "restore-noticed-late", "restore-own-vote"), cls=Restored,
             marked=marked, V=1, K=2)
    scenario(f"B restored, {how}, 2 places, round 1", "restore", cls=Restored, marked=marked, V=2, K=1)

# The two checks of rounds.py that do not change: the step of a round number (4), and what a receiver checks (9, 10).
scenario("3 voters, numbers to 9, 6 requests", "climb", ("any-number",), call=lambda m: rounds.climb(not m))
scenario("finished decisions, every signer subset", "record", (
    "mix-rounds", "mix-hashes", "other-list", "count-non-voter", "half-counts", "no-new-accept", "added-missing",
    "new-minority", "accept-other-list"), call=lambda m: rounds.record_check(m or "intended"))


def one(job):
    """Runs one job in a process of its own, so that its memory goes back."""
    group, name, mut = job
    cls, kw, _ = SCENARIOS[group, name]
    if "call" in kw:
        t = time.time()
        n, msg, trace = kw["call"](mut)
        return job, n, msg, trace, time.time() - t, 0, set()
    kw = dict(kw)
    search = bfs_live if kw.pop("live", False) else bfs_safe
    kw.pop("want", None)
    kw.pop("slow", None)
    model = cls(drop=(mut,) if mut else (), **kw)
    t = time.time()
    try:
        n, msg, trace = search(model)
    except Capped as e:
        n, msg, trace = e.args[0], "CAPPED: stopped at the state cap. This is not a pass", []
    rss = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1e6
    return job, n, msg, trace, time.time() - t, rss, {c for c in model.cover if isinstance(c, str)}


def main():
    only = [a for a in sys.argv[1:] if not a.startswith("-")]
    jobs = [(g, name, m) for (g, name), (_, kw, muts) in SCENARIOS.items()
            for m in (() if kw.get("slow") and "--slow" not in sys.argv else (None,)) + tuple(muts)
            if (not only or g in only) and FILTER in f"{name} {m}"]
    ok, caught, cover, t0 = True, {}, set(), time.time()
    with multiprocessing.Pool(JOBS, maxtasksperchild=1) as pool:
        for (g, name, m), n, msg, trace, dt, rss, seen in pool.imap_unordered(one, jobs):
            want, note = SCENARIOS[g, name][1].get("want", ""), ""
            if m:
                caught.setdefault((g, m), []).append(tag(msg) if msg else "")
            elif tag(msg) != want:
                ok, note = False, f"   <-- EXPECTED {want or 'pass'}"
            if not m:
                cover |= seen
            print(f"{g:8} {name[:50]:50} {m or 'intended':26} states={n:9} {dt:7.1f}s {rss:4.1f}GB "
                  f"{'ends on ' + tag(msg) if msg else 'pass'}{f' in {len(trace)} steps' if trace else ''}{note}",
                  flush=True)
            if msg and (VERBOSE or note):
                print(f"      {msg}")
                for a in trace:
                    print(f"        {a}")
    left = sorted(f"{g}/{m}" for (g, m), tags in caught.items() if not any(t and t != "CAPPED" for t in tags))
    unused = sorted(RULES.keys() - {m for _, m in caught}) if not only and not FILTER else []
    print(f"\n{len(caught) - len(left)} of {len(caught)} rule breaks caught." + (f" SURVIVED: {left}" if left else "")
          + (f" NEVER DROPPED: {unused}" if unused else ""))
    print("\nRoles and states that the intended runs reached:")
    for c in sorted(cover):
        print(f"  {c}")
    missing = sorted(ALLOWED - cover) if not only and not FILTER else []
    if missing:
        print(f"NOT REACHED: {missing}")
    ok = ok and not left and not unused and not missing
    print(f"\n{'PASS' if ok else 'FAIL'}   {time.time() - t0:.0f}s")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
