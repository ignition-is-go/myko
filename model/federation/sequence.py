#!/usr/bin/env python3
"""Model checks of one sequence of decisions for each owner.

Standard library only. Run:  python3 sequence.py [-v] [--filter=TEXT] [--jobs=N] [--cap=STATES] [--slow] [group ...]
A scenario marked slow did not end within 40,000,000 states. Its rule breaks are run without --slow too.

The rules are stated in SEQUENCE.md beside this file, and RULES names every part of a sentence that a run can drop. A
message is never removed, so it may arrive late, twice or never, and every interleaving is explored breadth first. The
searches (safe and live) are in search.py, the time of a claim is in lease.py, and what a node believes that votes on
nothing is in reader.py.

A decision is a value: a tuple of changes, at most one of a kind. The empty tuple is an empty decision.
  ("x",), ("z",)          two ordinary changes
  ("J", what, last)       a job: claimed by worker 1 or 2 (c1, c2), taken over (t1, t2), its result (r1, r2). `last` is
                          the line that ends with the last change of the job that it names
  ("L", list, bound)      the next node list, with the receipts that its statements show. "B*" is B under the admission
                          that it wrote when its disk was put back
  ("K", cut, listed)      the removal of a key that forked after e1 into a2, a3 and b2. `listed` is None when it keeps
                          what was finished, and else the receipted entries that it says it cuts
  ("M", major)            the level of a package
  ("N",)                  a change in a form that old builds do not read
  ("R", rank, lost, named) signed by a recovery key and not by votes, with the receipts that it names
  ("U", key, signer)      recovery key `key` taken off the list, signed by recovery key `signer` as well (check `order`)
  ("A", key, at, signer)  recovery key `key` added with `at` keys below it, signed by recovery key `signer` (check `order`)
A line is the tuple of the decisions from place 1 on. It stands for the hash of its last decision, because each decision
holds the hash of the one below. A list is named by the line that ends with the decision that set it.
"""
import itertools
import multiprocessing
import resource
import sys
import time

import lease
import reader
import search
from search import Capped, bfs_live, bfs_safe, tag

VERBOSE = "-v" in sys.argv
FILTER = next((a[9:] for a in sys.argv if a.startswith("--filter=")), "")
JOBS = int(next((a[7:] for a in sys.argv if a.startswith("--jobs=")), "1"))

RULES = {
    "holds-only-the-top": (1, "a node keeps a finished decision only with every one below it"),
    "nobody-asks": (1, "a node that votes under no list that it holds asks for the decisions above its own"),
    "above-unfinished": (1, "a place is decided only on a finished one below"),
    "old-list-goes-on": (2, "the newest change of the list below a place says who decides it"),
    "list-names-no-admission": (2, "the list names each voter with its admission"),
    "list-outside-the-hash": (3, "the hash of a decision covers the list that it is made under"),
    "no-hash-below": (3, "a vote names the decision below by its hash"),
    "promises-outlive-list": (4, "a round belongs to one list"),
    "any-number": (4, "a voter promises a number at most one above its own"),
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
    "no-empty": (7, "a voter with an open statement proposes that place itself, an empty decision if it wants nothing"),
    "removal-waits": (7, "a removal of a key goes before every other change that is free to choose"),
    "sign-below-promise": (8, "a voter signs nothing below its own round"),
    "vote-no-promise": (8, "signing in a round raises the voter's own round"),
    "proposer-exempt": (8, "the proposer is bound like any voter"),
    "two-in-a-round": (8, "a voter signs one decision for a place in a round"),
    "refuse-second": (8, "a voter may sign another decision in a higher round"),
    "refuse-at-vote": (8, "a voter judges a decision by it and those below, not by what it alone knows"),
    "mixed-rounds": (9, "the votes are of one round"),
    "mix-rounds": (9, "the votes are of one round (receiver)"),
    "mix-hashes": (9, "the votes are of one decision (receiver)"),
    "other-list": (9, "the votes are of one list (receiver)"),
    "half-counts": (9, "a majority is more than half (receiver)"),
    "minority-decides": (9, "a majority signed"),
    "stale-change": (10, "a change is valid only while the change that it names is the last of its record"),
    "names-a-number": (10, "it names that change by the hash of its decision, not by a number"),
    "judges-by-own": (10, "a voter judges an ordinary change by record and named change, not by its content"),
    "form-by-majority": (11, "a later form is proposed only when every voter in force reads it, not a majority"),
    "no-acceptance": (12, "a change of the list carries acceptances"),
    "added-by-majority": (12, "each added voter accepted, not only a majority of the new list"),
    "only-added-accept": (12, "a majority of the new list accepted, not only the added voters"),
    "no-new-accept": (12, "the change carries acceptances (receiver)"),
    "added-missing": (12, "the change carries the acceptance of each added voter (receiver)"),
    "old-minority": (12, "a majority of the current list signed (receiver)"),
    "new-minority": (12, "the acceptances are from a majority (receiver)"),
    "accept-other-list": (12, "an acceptance names the new list (receiver)"),
    "accept-other-admission": (12, "an acceptance names the admission of its voter (receiver)"),
    "old-acceptance-counts": (12, "a proposer counts no acceptance under an admission that its voter replaced"),
    "change-without-statements": (12, "a change of the list carries statements of receipts"),
    "receipts-after-statement": (13, "a voter that stated its receipts signs none until it holds that place"),
    "statement-outlives-line": (13, "a statement of receipts ends when the voter takes another line"),
    "statement-ages": (13, "a statement of receipts counts for the one place that it names"),
    "minority-states": (13, "a majority stated its receipts"),
    "receipts-add": (14, "receipts under two lists do not add up"),
    "count-non-voter": (14, "a receipt counts only when its signer votes on the list it names"),
    "both-branches": (14, "a voter signs receipts for one branch only"),
    "bound-to-two-picks": (14, "a voter bound to receipts on two branches signs for neither"),
    "forgets-bound": (14, "a voter is bound by the receipts that a change of the list names"),
    "cut-ignores-statements": (15, "a cut that keeps what was finished covers every receipt stated"),
    "cut-ignores-bound": (15, "it covers the receipts that changes of the list below name"),
    "cut-lists-nothing": (15, "a removal that cuts receipted entries lists them"),
    "cut-stays-behind": (15, "a voter that lacks the entries of the cut gets them from one that signed the removal"),
    "last-removal-counts": (15, "an entry stands only when every removal of its key leaves it"),
    "level-without-majority": (16, "a majority of the current list stated that it reads the major"),
    "old-list-reads": (16, "it is a majority of the list that decides the place"),
    "readiness-ages": (16, "a statement of readiness counts for the change that follows the level it names"),
    "level-lowered": (16, "a level is never lowered"),
    "takeover-unstated": (17, "a takeover carries statements of silence from a majority"),
    "silence-in-memory": (17, "a statement of silence is on disk"),
    "acks-after-silence": (17, "a voter that stated its silence acknowledges no renewal of that claim"),
    "silence-by-minority": (17, "a majority stated its silence"),
    "silence-outlives-list": (17, "a statement of silence counts under the list that it names"),
    "waited-under-old-list": (17, "a voter waits the whole time from when it held the list in force"),
    "acks-by-minority": (17, "a holder works only while a majority acknowledged"),
    "acks-add": (17, "the acknowledgments are of one list's voters"),
    "acks-while-list-open": (17, "a voter that stated its receipts for a change of the list acknowledges no renewal"),
    "restart-counts-as-silence": (17, "a voter that starts waits the whole time"),
    "learned-late": (17, "a voter waits the whole time from when it learned of the claim"),
    "holder-counts-from-arrival": (17, "a holder counts from when it sent the renewal"),
    "holder-clock-stops": (17, "the holder's clock counts sleep"),
    "voter-clock-jumps": (17, "a voter's clock never jumps ahead"),
    "recovery-hides-vote": (18, "a recovery takes the highest kept vote in reach"),
    "recovery-hides-finished": (18, "a recovery follows the newest finished decision in reach"),
    "recovery-no-promise": (18, "a voter that was read for a recovery signs nothing more under the old list"),
    "recovery-old-promise": (18, "that promise is for the list in force where the recovery goes, not for an older one"),
    "recovery-not-bind": (18, "the receipts that a recovery names bind the new voters and later cuts"),
    "recovery-counts-unnamed": (18, "of the receipts under the lists below a recovery, only the named ones count"),
    "recovery-loses": (19, "where a recovery and votes decided one place, the recovery stands"),
    "recovery-by-place": (19, "the higher signature at or above the place decides, not the one at the place"),
    "unlisting-blocks": (19, "a line is not kept from standing because the other takes its key off the list"),
    "keys-unsigned": (19, "a change of the recovery keys carries the signature of a key no lower"),
    "rank-of-its-own-line": (19, "rank is read in the list in force at that place"),
    "adds-above-signer": (19, "a recovery key is added only below the signer's rank"),
    "restore-unnoticed": (20, "the tool that puts a disk back writes a new admission"),
    "restore-own-vote": (20, "a voter signs nothing under a list that does not name its present admission"),
    "last-word-counts": (12, "of two admissions of one voter the newer counts, in whatever order they are heard"),
    "word-beats-list": (12, "a list may name a newer admission than the proposer heard of"),
    "admission-counts-starts": (20, "the time orders the admissions of a voter, and nothing that is on its disk"),
    "shown-ignored": (20, "a voter that is shown a signature of its own that its journal lacks writes a new admission"),
    "any-known-list": (21, "a decision counts under the list in force at its place, not under any list that is known"),
    "place-unknown-counts": (21, "a decision waits while the node cannot tell whether the list had ended before it"),
    "turns-by-name": (21, "of two changes of one list a node keeps the first that it held"),
    "second-list-unsaid": (21, "it names both to the owner"),
    "late-receipts-count": (21, "after the end of a list a receipt counts up to what its signer stated"),
    "founds-after-leaving": (21, "a node that left the list founds nothing new"),
    "shown-any-admission": (20, "only a signature under its present admission makes it do so"),
}
FIELDS = "LINE P W ACC READ PROM VOTES PROPS RCPT STMT BUILD SAID GAP ADM COPY".split()
LINE, P, W, ACC, READ, PROM, VOTES, PROPS, RCPT, STMT, BUILD, SAID, GAP, ADM, COPY = range(15)
E = frozenset()
FRESH = ((), 0, None, 0, None, E, E, E, E, E, 1, E, False, 0, None)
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
    return "[" + ", ".join("+".join("".join(map(str, c[:2])) for c in v) or "empty" for v in line) + "]"


def signers(value):
    """The recovery keys that signed this decision."""
    return [c[1] if c[0] == "R" else c[-1] for c in value if c[0] in "RUA"]


def keys_after(line):
    """The recovery keys on the list in force after `line`, the lowest first. The founding lists 1 and 2."""
    keys = [1, 2]
    for c in itertools.chain(*line):
        if c[0] == "U" and c[1] in keys:
            keys.remove(c[1])
        elif c[0] == "A":
            keys.insert(c[2], c[1])
    return keys


def stands(a, b, drop=E):
    """Whether line `a` stands over line `b` (19). None when nothing says so: two decisions by votes at one place."""
    def signed_by(value, line):
        """The highest rank that signed this decision, 0 for none. The rank is read in the list in force at the place
        where the lines differ. A key that is not listed there was added above it, by a key that ranks higher."""
        keys = at_fork if "rank-of-its-own-line" not in drop else keys_after(line)
        return max((keys.index(x) + 1 for x in signers(value) if x in keys), default=0)
    k = next((k for k, (x, y) in enumerate(zip(a, b)) if x != y), None)
    if k is None:
        return len(a) > len(b)
    x, y = part(a[k], "R"), part(b[k], "R")
    at_fork = keys_after(a[:k])
    if not x and not y:
        r, q = (max(signed_by(v, c) for v in c[k:]) for c in (a, b))
        return None if r == q or "recovery-loses" in drop else r > q
    if "recovery-loses" in drop:
        return None
    if "recovery-by-place" in drop:             # the text at 4196af8f
        return (x[1] if x else 0, repr(a[k])) > (y[1] if y else 0, repr(b[k]))
    if "unlisting-blocks" in drop:              # the wording of the review
        def wins(x, a, b):
            return bool(x) and not any(c[0] == "U" and c[1] == x[1] or c[0] == "R" and c[1] > x[1]
                                       for v in b[k:] for c in v)
        r, q = wins(x, a, b), wins(y, b, a)
        return r if r != q else None if not (r or q) and x and y else \
            not x if not r else (x[1], repr(a[k])) > (y[1], repr(b[k]))
    r, q = (max(signed_by(v, c) for v in c[k:]) for c in (a, b))
    return r > q if r != q else not x if not (x and y) else repr(a[k]) > repr(b[k])


class Sequence:
    """One scenario. `then` maps a list to those that may follow it. `later` is the number of rounds under every list
    but the first. Without `learn` nobody takes over a finished decision, which only leaves out states. The key is
    removed at place `key_from` or later. `extra` is what else may be decided: "both" for two changes in one decision,
    "K" for the removal that keeps what was finished, "here" for the one that cuts it, "again" for a second one, "M"
    for the level, "J" for a job, "N" for a form that the voters in `old` do not read. `accept` is True when every new voter must accept, and "back"
    when only one that was put back is looked at. `wants` are the only nodes with a wish of their own. `restores` are
    the nodes whose disk may be saved once and put back once. `start` makes the first state. `proposers` names who may
    propose at each place."""

    def __init__(self, nodes, base, V, K, then=None, extra=(), drop=(), ordinary=("x", "z"), accept=False, lost=(),
                 can=(), premise="reach", signers="", bad=None, reach=None, new=None, safety=True, ranks=(1,),
                 later=None, learn=True, key_from=1, proposers=None, old="", wants=None, goal="top", restores="",
                 start=None):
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
        self.old, self.restores = (frozenset(self.ix[c] for c in x) for x in (old, restores))
        self.wants = None if wants is None else frozenset(self.ix[c] for c in wants)
        self.goal, self.named, self.proposers = goal, {}, proposers
        names = [base] + sorted({c for cs in self.then.values() for c in cs} | ({new} if new else set()))
        sig = {}
        for i, c in enumerate(nodes):
            if i != self.bad:
                sig.setdefault((tuple(c in n for n in names), i in self.lost, i in self.signers, i in self.old,
                                c in restores, "ask" in extra and not i, tuple(c in p for p in proposers or ()),
                                wants is not None and c in wants, bool(reach and c in reach)),
                               []).append(i)
        self.classes = [g for g in sig.values() if len(g) > 1]
        self._list, self._q, self._lid, self._cmp, self._seen = {}, {}, {}, {}, {}
        self.entries = ((2, 0), (3, 0), (0, 2)) if "deep" in extra else ((2, 0), (0, 2))
        self.cuts = tuple((a, b) for a in sorted({0} | {e[0] for e in self.entries}) for b in (0, 2))
        self.init = start(self) if start else (FRESH,) * self.N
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
            self.named[line] = {self.ix[c]: int(text[k + 1:k + 2] == "*") for k, c in enumerate(text) if c in self.ix}
        return self._list[line][0]

    def admitted(self, i, me, line):
        """Whether the list in force after `line` names node i with the admission that its journal holds (20)."""
        if not self.restores or me[ADM] == self.names(line)[i]:
            return True
        if "restore-own-vote" in self.drop:
            return True
        # Without admissions a voter takes any change of the list that is new to its disk and has it for its return.
        return "list-names-no-admission" in self.drop and len(self.lid(line)) > len(me[COPY][1])

    def names(self, line):
        self.list(line)
        return self.named[line]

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
        """The receipts that the changes of the list and the recoveries below name (14, 15, 18)."""
        out = [part(v, "L")[2] for v in line if part(v, "L")]
        if "recovery-not-bind" not in self.drop:
            out += [e for v in line if part(v, "R") for _, _, e in part(v, "R")[3]]
        return join(out)

    @staticmethod
    def job(line):
        """(the last change of the job, the line that ends with it)."""
        for k in range(len(line), 0, -1):
            if part(line[k - 1], "J"):
                return part(line[k - 1], "J"), line[:k]
        return None, ()

    def level(self, line):
        """(the major in force, the line that set it)."""
        for k in range(len(line), 0, -1):
            if part(line[k - 1], "M"):
                return part(line[k - 1], "M")[1], line[:k]
        return 1, ()

    def beats(self, a, b):
        """Whether a node that holds line b takes line a (1, 19)."""
        k = (a, b)
        if k not in self._cmp:
            self._cmp[k] = bool(stands(a, b, self.drop))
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
        if "cut-stays-behind" in self.drop and not all(
                covers(self.own(me), part(v, "K")[1]) for v in line if part(v, "K")):
            kw.setdefault("GAP", True)
        return put(me, **{"LINE": line, "P": p, "W": w, **kw})

    def may_sign(self, v, w, i=None):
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
        if "judges-by-own" in self.drop and i and part(value, "x"):
            return False                    # only A finds this change in order
        if i in self.old and any(part(x, "N") for x in below + (value,)):
            return False                    # it signs no form that its build cannot read, and nothing above one (11)
        return w not in v[VOTES]

    def signed(self, v, w):
        p = v[P] if "vote-no-promise" in self.drop else max(v[P], w[1])
        return put(v, W=w, P=p, VOTES=v[VOTES] | {w})

    def stopped(self, v):
        """The lines that the voter's open statements of receipts name (13)."""
        line = v[LINE]
        return [at for at, _ in v[STMT] if at == line or
                "statement-outlives-line" in self.drop and line[:len(at)] != at]

    def own(self, v):
        """The receipts that the voter knows as its own. A disk that was put back forgot those from before (20)."""
        return join(e for at, e in v[RCPT] if not v[ADM] or "*" in (self.list(at) and self._list[at][1]))

    # ---- what may be proposed --------------------------------------------------------------------
    def stated(self, s, line):
        """Every bound that the statements of a majority show for the place after `line` (11)."""
        D, voters = self.drop, self.list(line)
        by = {q: [r for at, r in s[q][STMT] if at == line or "statement-ages" in D and line[:len(at)] == at]
              for q in voters}
        if "minority-states" in D:
            return {r for rs in by.values() for r in rs}
        return {join(rs) for Q in self.quorums(voters) for rs in itertools.product(*(by[q] for q in Q))}

    def free(self, s, line, i=None):
        """Every valid decision for the place after `line` that node i may choose when it is free to choose."""
        if self.wants is not None and i not in self.wants:      # it wants nothing itself (7)
            return [()] if any(at == line for at, _ in s[i][STMT]) and "no-empty" not in self.drop else []
        out = self.choices(s, line)
        if "ask" in self.extra and "removal-waits" not in self.drop and any(a[0] == "ask" for a in s[i][SAID]):
            out = [v for v in out if part(v, "K")]
        return out

    def choices(self, s, line):
        D, out, voters = self.drop, [], self.list(line)
        now = self._list[line][1]
        virgin = not any(v[VOTES] or v[LINE] for v in s)
        words = [(c,) for c in (self.ordinary[:1] if virgin else self.ordinary)]
        out += [(c,) for c in words]
        stated = self.stated(s, line) if self.receipts else {(0, 0)}
        for new in self.then.get(now, ()):
            group = frozenset(self.ix[c] for c in new if c in self.ix)
            if self.accept and "no-acceptance" not in D:
                now_named = self.names(line)
                named = {self.ix[c]: int(new[k + 1:k + 2] == "*") for k, c in enumerate(new) if c in self.ix}
                said = {i for i in group if s[i][ACC] >> named[i] & 1 and (
                    self.accept == "back" or "old-acceptance-counts" in D or s[i][ADM] == named[i])}
                added = {i for i in group if now_named.get(i) != named[i]}
                if self.accept == "back":
                    if not {i for i in added if named[i]} <= said:
                        continue
                elif 2 * len(said) <= len(group) and "only-added-accept" not in D or \
                        not added <= said and "added-by-majority" not in D:
                    continue
            for r in {(0, 0)} if "change-without-statements" in D else stated:
                out.append((("L", new, r),))
                if "both" in self.extra:
                    out += [(c, ("L", new, r)) for c in words]
        if self.receipts and len(line) + 1 >= self.key_from and \
                sum(1 for v in line if part(v, "K")) < 1 + ("again" in self.extra):
            for need in stated:
                if "cut-ignores-statements" in D:
                    need = (0, 0)
                if "cut-ignores-bound" not in D:
                    need = join((need, self.bound(line)))
                cuts = [("K", c, None) for c in self.cuts if covers(c, need)]
                if "here" in self.extra:
                    cuts += [("K", c, (0, 0) if "cut-lists-nothing" in D else need) for c in self.cuts
                             if not covers(c, need) or "cut-lists-nothing" in D]
                if "both" in self.extra:        # a voter and its key are removed in one decision
                    out += [(c, v[0]) for c in cuts for v in out if len(v) == 1 and v[0][0] == "L"]
                out += [(c,) for c in cuts]
        if "M" in self.extra:
            major, at = self.level(line)
            said = {i for i, v in enumerate(s) if any(a == at or "readiness-ages" in D for a in v[SAID])}
            lists = {self.list(line[:k]) for k in range(len(line) + 1)} if "old-list-reads" in D else {voters}
            if major < 3 and (
                    "level-without-majority" in D and said or any(2 * len(said & c) > len(c) for c in lists)):
                out.append((("M", major + 1),))
            if "level-lowered" in D and major > 1:
                out.append((("M", major - 1),))
        if "N" in self.extra and not any(part(v, "N") for v in line):
            if not voters & self.old or "form-by-majority" in D and 2 * len(voters - self.old) > len(voters):
                out.append((("N",),))
        if "J" in self.extra:
            out += [(c,) for c in self.jobs(s, line)]
        return list(dict.fromkeys(out))

    def jobs(self, s, line):
        """The valid changes of the job for the place after `line` (10, 17). Each names the change that it was made
        against, and whoever made it may have seen any line, also one that is void now."""
        D, voters, out = self.drop, self.list(line), []
        seen = {line[:k] for k in range(len(line) + 1)}
        if "names-a-number" in D:
            seen |= {v[LINE] for v in s} | self.decided(s).keys()
        now = self.job(line)[1]
        for drafted in seen:
            was, last = self.job(drafted)
            if last != now and not ("stale-change" in D and (was or "one-claim" not in self.can)) and not (
                    "names-a-number" in D and len(last) == len(now)):
                continue
            if was is None:
                out += [("J", "c1", last), ("J", "c2", last)]
            elif was[1][0] in "ct":
                out.append(("J", "r" + was[1][1], last))
                quiet = {i for i in voters if ("quiet", last, self.lid(line)) in s[i][SAID]}
                if 2 * len(quiet) > len(voters) or "takeover-unstated" in D:
                    out.append(("J", "t" + "21"[int(was[1][1]) - 1], last))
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
        return self.receipted(s, lines) or self.unread(s, lines) or self.worked(s, lines) or self.late(s, lines)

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
        """What stands of the fork, read by a node that holds one of the lines. Receipts from before a recovery count
        only when it names them (14, 18)."""
        if not self.receipts:
            return None
        D, by = self.drop, {}
        for i, v in enumerate(s):
            for at, e in v[RCPT]:
                if i in self.list(at) or "count-non-voter" in D:
                    by.setdefault(() if "receipts-add" in D else at, {}).setdefault(i, []).append(e)
        every = {self.list(x) for x in lines} | {self.list(())} if "receipts-add" in D else None
        recovered = {x for x in lines if any(part(v, "R") for v in x)} if self.reach else ()
        views = [(None, {}, lines)] if not recovered else [
            (x, {k: part(x[k], "R")[3] for k in range(len(x)) if part(x[k], "R")}, (x,)) for x in lines]
        for view, named, among in views:
            stand = set()
            for at, rs in by.items():
                if view is not None:
                    if view[:len(at)] != at:
                        continue
                    cut = [k for k in named if k >= len(at)]
                    if cut and "recovery-counts-unnamed" not in D:
                        rs = {i: [e for e in es if (i, at, e) in named[cut[0]]] for i, es in rs.items()}
                for voters in every or {self.list(at)}:
                    for e in self.entries:
                        n = sum(any(covers(r, e) for r in es) for es in rs.values())
                        if 2 * n > len(voters):
                            stand.add(e)
            if {e[0] > 0 for e in stand} == {True, False}:
                return "BOTH-STAND: both branches hold receipts from a majority of voters"
            for line in among:
                if self.returned(line):
                    return self.returned(line)
                for cut in (part(v, "K") for v in line):
                    for e in stand if cut else ():
                        if covers(cut[1], e):
                            continue
                        if cut[2] is None:
                            return f"MAJORITY-LOST: the cut {cut[1]} drops {e}, which a majority receipted"
                        if not covers(cut[2], e):
                            return (f"SILENT-CUT: the cut {cut[1]} drops {e}, which a majority receipted, and says "
                                    f"nothing")
        return None

    def returned(self, line):
        """What one removal of the key took stays away after the next one (15)."""
        left = None
        for cut in (part(v, "K")[1] for v in line if part(v, "K")):
            now = cut if left is None or "last-removal-counts" in self.drop else tuple(map(min, left, cut))
            if left and not covers(left, now):
                return f"RETURNED: {show(line)} left {left} standing, and then {now}"
            left = now
        return None

    def worked(self, s, lines):
        """The job as a node reads it from one line: one holder at a time, and a result of the holder alone."""
        if "J" not in self.extra:
            return None
        for line in lines:
            holder = None
            for k, v in enumerate(line):
                what = (part(v, "J") or ("J", ""))[1]
                if not what:
                    continue
                if holder == "done":
                    return f"AFTER-RESULT: {show(line)}"
                if what[0] == "c" and holder and what[1] != holder:
                    return f"TWO-CLAIMS: {show(line)}"
                if what[0] == "r" and holder != what[1]:
                    return f"STALE: {show(line)} takes the result of {what[1]}, and the job is held by {holder}"
                if what[0] == "t":
                    last = self.job(line[:k])[1]
                    at = self.lid(line[:k])
                    quiet = {i for i in self.list(at) if ("quiet", last, at) in s[i][SAID]}
                    if 2 * len(quiet) <= len(self.list(line[:k])):
                        return f"TAKEN-EARLY: {show(line)}, and only {self.name(quiet)} heard no renewal"
                holder = "done" if what[0] == "r" else what[1]
        return None

    def late(self, s, lines):
        """Only A proposes. A removal that it was asked for with n decisions finished is one of the next
        two. One may be open already."""
        for a in s[0][SAID] if "ask" in self.extra else ():
            for line in lines:
                if a[0] == "ask" and len(line) > a[1] + 1 and not any(part(v, "K") for v in line):
                    return f"LATE: the removal was asked for after place {a[1]}, and {show(line)} is decided"
        return None

    def unread(self, s, lines):
        """A level is decided only when a majority of the list that decided it read the major at some time since the
        level before. BUILD is 1, 2, or 3 for a build that was put back, and SAID has a statement for each time."""
        if "M" not in self.extra:
            return None
        for line in lines:
            now = part(line[-1], "M") if line else None
            if now and now[1] < self.level(line[:-1])[0]:
                return f"LOWERED: {show(line)}, and what was written at the level before is not read"
            if now:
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
                        w[0] == a[:-1] and w[2] == a[-1] for j in self.reach if not s[j][ADM] for w in s[j][VOTES]):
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
            line, w = v[LINE], v[W]
            on = [k for k, _ in itertools.groupby(i in self.list(line[:k]) for k in range(len(line) + 1))]
            if v[ADM]:
                role = "restored voter that returned" if self.names(line).get(i) == 1 else "restored voter"
            elif on[-1]:
                role = "voter" if on == [True] else "added voter" if len(on) == 2 else "voter that left and came back"
            else:
                role = "removed voter" if len(on) > 1 else "receipt signer" if i in self.signers else \
                    "node on no list yet"
            listed, last = w and part(w[2], "L"), self.job(line)
            for state, true in (
                    ("open vote", w), ("open vote for a change of the list", listed),
                    ("open vote for its own removal", listed and self.nodes[i] not in listed[1]),
                    ("promised and has no open vote", 0 < v[P] < NEVER and not w),
                    ("promised a recovery", v[P] == NEVER), ("behind", len(top) > len(line)),
                    ("does not know of the newest list", len(top) > len(line) and self.lid(top) != self.lid(line)),
                    ("stated its receipts for the open place", any(at == line for at, _ in v[STMT])),
                    ("its statement of receipts is over", any(at != line for at, _ in v[STMT])),
                    ("stated its silence", last[0] and any(a[:2] == ("quiet", last[1]) for a in v[SAID])),
                    ("after a recovery", any(part(x, "R") for x in line))):
                if true:
                    c.add(f"{role}, {state}")
            c.add(role)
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
                    go(f"{nm[i]} accepts the next list", 0, i, put(me, ACC=1))
                continue

            # Sentences 1 and 9: learn finished decisions, from a holder or from votes.
            deaf = "nobody-asks" in D and i not in self.list(line)
            for j, u in enumerate(s if (self.learn or top) and not deaf else ()):
                if not u[GAP] and (self.beats(u[LINE], line) or me[GAP] and u[LINE] == line):
                    go(f"{nm[i]} gets {show(u[LINE])} from {nm[j]}", 1 << j, i,
                       self.holds(me, u[LINE], i, GAP=False))
            tally = {}
            for q, u in enumerate(s):
                for below, n, value in ((u[W],) if u[W] else ()) if top else u[VOTES]:
                    if below == line or "no-hash-below" in D and len(below) == len(line) and \
                            len(self.lid(below)) == len(self.lid(line)):
                        tally.setdefault((0 if "mixed-rounds" in D else n, value), set()).add(q)
            for (n, value), qs in tally.items() if (self.learn or top) and not deaf else ():
                groups = [frozenset((q,)) for q in qs] if "minority-decides" in D else self.quorums(self.list(line))
                for Q in groups:
                    if Q <= qs:
                        go(f"{nm[i]} holds {show(line + (value,))} finished, signed {self.name(Q)}", mask(Q), i,
                           self.holds(me, line + (value,), i))

            if self.accept and not me[ACC] >> me[ADM] & 1 and (self.accept != "back" or me[ADM]) and any(
                    nm[i] in c for cs in self.then.values() for c in cs):
                go(f"{nm[i]} accepts the next list under its admission {me[ADM]}", 0, i,
                   put(me, ACC=me[ACC] | 1 << me[ADM]))
            if i in self.restores and not top:
                self.restore_steps(i, me, go)
            if self.receipts and not top:
                self.receipt_steps(i, me, go)
            if "M" in self.extra:
                self.level_steps(i, me, go)
            what, last = self.job(line)
            quiet = "quiet", last, self.lid(line)
            if "J" in self.extra and i in self.list(line) and what and what[1][0] in "ct" and \
                    self.admitted(i, me, line) and quiet not in me[SAID]:
                go(f"{nm[i]} states that it heard no renewal of {what[1]}", 0, i, put(me, SAID=me[SAID] | {quiet}))
            if "ask" in self.extra and i == 0 and not any(a[0] == "ask" for a in me[SAID]):
                go(f"{nm[i]} is asked for the removal", 0, i, put(me, SAID=me[SAID] | {("ask", len(line))}))
            if self.reach and i == self.reach[-1] and not any(part(v, "R") for v in line):
                self.recover(s, i, go, mask)

            at, voters = self.seat(i, line)
            if i not in voters or not self.admitted(i, me, line):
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
                    if i not in self.seat(i, w[0])[1] or not self.admitted(i, me, w[0]) or \
                            not self.may_sign(base, w, i):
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
                        if self.proposers and nm[i] not in self.proposers[len(line)]:
                            continue
                        votes = [r[3] for r in rs if r[3] and r[3][0] == line]
                        pick = min if "take-lowest" in D else max
                        high = pick(votes, key=lambda w: w[1], default=None)
                        bound = high and "free-choice" not in D
                        base = self.holds(me, line, i)
                        for value in (high[2],) if bound else self.free(s, line, i):
                            w = (line, n, value)
                            if w in me[PROPS] or any(a[:2] == w[:2] for a in me[PROPS]) and "two-in-a-round" not in D:
                                continue
                            if "proposer-exempt" in D:
                                if w in me[VOTES]:
                                    continue
                            elif not self.may_sign(base, w, i):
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
        if voter and not self.admitted(i, me, line):
            return
        if self.stopped(me) and "receipts-after-statement" not in D:
            return
        at = self.lid(line)
        held = self.own(me) if "forgets-bound" in D else join((self.own(me), self.bound(line)))
        for e in self.entries:
            if "both-branches" not in D and not covers(e, held) and not (
                    "bound-to-two-picks" in D and min(held) > 0):
                continue
            if any(a == at and covers(r, e) for a, r in me[RCPT]):
                continue
            go(f"{self.nodes[i]} receipts {e} under list {show(at)}", 0, i, put(me, RCPT=me[RCPT] | {(at, e)}))

    def level_steps(self, i, me, go):
        """Sentence 16. A new build reads majors to 3. A build is upgraded once and may be put back once."""
        line, (major, at) = me[LINE], self.level(me[LINE])
        if me[BUILD] == 1:
            go(f"{self.nodes[i]} upgrades its build", 0, i, put(me, BUILD=2))
        if me[BUILD] == 2:
            if i in self.list(line) and major < 3 and at not in me[SAID]:
                go(f"{self.nodes[i]} states that it reads up to 3, after {show(at)}", 0, i,
                   put(me, SAID=me[SAID] | {at}))
            if "back" in self.can:
                go(f"{self.nodes[i]} puts its old build back", 0, i, put(me, BUILD=3))

    def restore_steps(self, i, me, go):
        """Sentence 20. The disk goes back, and what was sent stays with the others. The tool writes a new admission."""
        nm = self.nodes[i]
        if me[COPY] is None:
            go(f"{nm}'s disk is saved", 0, i, put(me, COPY=("disk", me[LINE], me[P], me[W])))
        elif me[COPY][0] == "disk" and me[COPY][1:] != (me[LINE], me[P], me[W]):
            _, line, p, w = me[COPY]
            adm = 0 if "restore-unnoticed" in self.drop else 1
            go(f"{nm} is put back from the copy", 0, i, put(
                me, LINE=line, P=p, W=w, ADM=adm, COPY=("back", self.lid(line))))

    def recover(self, s, i, go, mask):
        """Sentence 18. The recovery key signs on the new node, on what the nodes in reach hold. Each voter among them
        first promised to sign nothing more under the old list. A voter whose admission the list does not name signs
        nothing there anyway."""
        D, held = self.drop, [s[j] for j in self.reach]
        line = ()
        for v in held:
            if self.beats(v[LINE], line):
                line = v[LINE]
        voters = self.list(line)
        waits = [j for j in self.reach if j in voters and self.admitted(j, s[j], line) and not (
            s[j][P] == NEVER and ("recovery-old-promise" in D or self.lid(s[j][LINE]) == self.lid(line)))]
        if waits and "recovery-no-promise" not in D:
            for j in waits:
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
        for named in self.in_reach(s, line):
            for rank in self.ranks:
                value = tuple(keep) + (("L", self.new, (0, 0)), ("R", rank, lost, named))
                go(f"the recovery key signs {show((value,))} at place {len(line) + 1}" + (
                    f", naming the receipts of {self.name({j for j, _, _ in named})}" if named else ""),
                   mask(self.reach), i, self.holds(s[i], line + (value,)))

    def in_reach(self, s, line):
        """The receipts that a recovery may name: those of the voters in reach, and of each lost voter all or none, as
        they came to a node in reach or did not. Each is (signer, list, entry)."""
        if not self.receipts:
            return [()]
        of = {j: tuple(sorted((j, at, e) for at, e in s[j][RCPT] if at == line[:len(at)] and j in self.list(at)))
              for j in range(self.N)}
        far = [j for j in range(self.N) if j not in self.reach and of[j]]
        return [tuple(sorted(sum((of[j] for j in tuple(self.reach) + more), ()))) for n in range(len(far) + 1)
                for more in itertools.combinations(far, n)]

    def lies(self, s, i, me, phase, go):
        """What the dishonest voter may do beyond the rules, whose names are in `can`."""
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
                for value in self.choices(s, w[0]) if w[0] == line else ():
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
                        for value in self.choices(s, line):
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

    def done(self, s, S):
        if self.goal == "receipts":         # every live voter may sign receipts again, up to the last place of the run
            return not any(S >> i & 1 and (len(v[LINE]) < self.V or at != v[LINE])
                           for i, v in enumerate(s) for at in self.stopped(v))
        return any(S >> i & 1 and i != self.bad and len(v[LINE]) >= self.V and not v[GAP] for i, v in enumerate(s))


# Every role with every state. The intended runs must reach a pair exactly when it is not in FORBIDDEN.
VOTING = ("voter", "added voter", "voter that left and came back", "restored voter that returned")
OTHERS = ("removed voter", "receipt signer", "node on no list yet")
ROLES = VOTING + ("restored voter",) + OTHERS
STATES = ("open vote", "open vote for a change of the list", "open vote for its own removal",
          "promised and has no open vote", "promised a recovery", "behind", "does not know of the newest list",
          "stated its receipts for the open place", "its statement of receipts is over", "stated its silence",
          "after a recovery")
FORBIDDEN = {}
for role in OTHERS:         # a node drops its round and its vote when it takes a list that does not name it (5, 8)
    for state in STATES[:5] + STATES[7:8]:
        FORBIDDEN[role, state] = "it does not vote"
for role in OTHERS[1:]:
    for state in STATES[8:10]:
        FORBIDDEN[role, state] = "it never voted"
ALLOWED = {f"{r}, {s}" for r in ROLES for s in STATES if (r, s) not in FORBIDDEN} | set(ROLES) | {
    "a list and an ordinary change in one decision"}


# =============================================================================
# order: which of two lines stands (19)
# =============================================================================
def order_check(m):
    """Every pair and every triple of lines of one or two places. Key 1 is stolen and key 2, above it, is the owner's.
    Keys 8 and 9 are the thief's own. A decision is by votes, or signed by a key, and may take keys off the list or add
    them. A key that is off signs nothing above.

    PARTED: neither of two lines stands. LOOP: three stand in a ring. The rest is what the owner relies on, stated as
    single cases and not by the rule: a line that only votes made never stands over a recovery, a line of the thief's
    keys alone never stands over one that key 2 signed, nor over one of the voters that took key 1 off."""
    drop, thief = frozenset((m,)) if m else E, {0, 1, 8, 9}
    votes = [(("x",),), (("U", 1, 1),), (("U", 1, 2),), (("U", 2, 2),), (("A", 9, 0, 1),)]
    if m == "keys-unsigned":
        votes += [(("U", 1, 0),), (("U", 2, 0),)]
    r1, r2 = ("R", 1, (), ()), ("R", 2, (), ())
    keys = [(r1,), (r1, ("U", 1, 1)), (r1, ("A", 9, 0, 1)), (r1, ("A", 9, 0, 1), ("A", 8, 0, 1)), (r2,),
            (r2, ("U", 1, 2)), (r2, ("U", 2, 2)), (("R", 9, (), ()),)]
    if m in ("unlisting-blocks", "keys-unsigned"):          # nothing there says who may take which key off
        keys.append((r1, ("U", 2, 1 if m == "unlisting-blocks" else 0)))
    if m == "adds-above-signer":
        keys.append((r1, ("A", 9, 2, 1)))

    def valid(line):
        for k, v in enumerate(line):
            listed = keys_after(line[:k])
            if any(x and x not in listed for x in signers(v)) or any(c[0] == "U" and c[1] not in listed for c in v):
                return False
            if any(c[0] == "A" and (c[1] in listed or c[2] > listed.index(c[3]) and m != "adds-above-signer")
                   for c in v):
                return False
        return True
    lines = [x for n in (1, 2) for x in itertools.product(votes + keys, repeat=n) if valid(x)]
    n = 0
    over = {}
    for a, b in itertools.permutations(lines, 2):
        k = next((k for k, (x, y) in enumerate(zip(a, b)) if x != y), None)
        if k is not None and not part(a[k], "R") and not part(b[k], "R"):
            continue                                        # honest voters decide one of them
        n += 1
        over[a, b] = r = stands(a, b, drop)
        if r is None or r and k is not None and stands(b, a, drop):
            return n, f"PARTED: neither of {show(a)} and {show(b)} stands", []
        if not r or k is None:
            continue
        by = {x for v in a[k:] for x in signers(v)}
        if by <= {0} and part(b[k], "R"):
            return n, f"RECOVERY-UNDONE: {show(a)} is by votes alone and stands over the recovery {show(b)}", []
        if by <= thief and part(a[k], "R") and (("R", 2) in {c[:2] for v in b[k:] for c in v} or any(
                c[0] == "U" and c[1] == 1 for v in b[k:] for c in v) and not part(b[k], "R")):
            return n, f"THIEF-STANDS: {show(a)} is by the stolen key and stands over {show(b)}", []
    for a, b in over:
        for c in lines if over[a, b] else ():
            n += 1
            if over.get((b, c)) and over.get((c, a)):
                return n, f"LOOP: {show(a)}, {show(b)} and {show(c)} stand in a ring", []
    return n, None, None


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
scenario("AB to BC, 2 places, 3 rounds", "live", ("refuse-second", "nobody-asks"), live=True, V=2, K=3, **SMALL)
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

scenario("ABC to ABC to ABD, a list with the same voters", "return", V=3, K=1, ordinary=("x",), nodes="ABCD",
         base="ABC", then={"ABC": ("ABC", "ABD")})



def promised(m):
    """Every voter of the first list promised round 1, with nothing to show. With one round and one proposer for a
    place a promise given later says the same."""
    return tuple(put(FRESH, P=1, PROM=frozenset((((), 1, (), None),))) if i in m.list(()) else FRESH
                 for i in range(m.N))


ONE_KEY = dict(ordinary=("x",), extra=("K",))
BARE = dict(ordinary=(), extra=("K",))
scenario("ABC, 1 place, rounds 1-2, receipts to a3", "removal", (
    "receipts-after-statement", "minority-states", "cut-ignores-statements", "two-in-a-round", "torn-statement",
    "both-branches"), V=1, K=2, learn=False, nodes="ABC", base="ABC", ordinary=(), extra=("K", "deep"))
scenario("ABC, 1 place, rounds 1-2, a cut here", "removal", ("cut-lists-nothing", "receipts-after-statement"), V=1, K=2,
         learn=False, nodes="ABC", base="ABC", ordinary=(), extra=("K", "here"))
scenario("ABC, 2 places, round 1", "removal", ("statement-ages",), V=2, K=1, **ABC, **ONE_KEY)
scenario("ABC to BCD, 2 places, round 1", "removal", (
    "change-without-statements", "forgets-bound", "cut-ignores-bound", "receipts-add"), slow=True, V=2, K=1,
    key_from=2, **BARE, **SHIFT)
# The run above in five parts, one for each pair of proposers. B and C are alike before and after the change.
for a, b in ("AB", "AD", "BB", "BC", "BD"):
    scenario(f"ABC to BCD, {a} proposes, then {b}, promised before", "removal", V=2, K=1, key_from=2, proposers=(a, b),
             start=promised, **BARE, **SHIFT)
scenario("ABC to C, receipts on two branches below", "removal", ("bound-to-two-picks",), V=2, K=1, key_from=2,
         nodes="ABC", base="ABC", then={"ABC": ("C",)}, **BARE)
scenario("AB to ABC, 2 places, round 1", "removal", V=2, K=1, nodes="ABC", base="AB", then={"AB": ("ABC",)}, **BARE)
scenario("ABC to BC, 2 places, round 1", "removal", V=2, K=1, nodes="ABC", base="ABC", then={"ABC": ("BC",)}, **BARE)
scenario("AB to B, the list and the key in one decision", "removal", ("cut-ignores-statements",), V=2, K=2, nodes="AB",
         base="AB", ordinary=(), extra=("K", "both"), then={"AB": ("B",)})
scenario("ABC to BC, the list and the key in one decision", "removal", ("cut-ignores-statements",), V=2, K=1,
         nodes="ABC", base="ABC", ordinary=(), extra=("K", "both"), then={"ABC": ("BC",)})
scenario("A to B to C, 3 places, rounds 1-2", "removal", (
    "change-without-statements", "forgets-bound", "cut-ignores-bound"), V=3, K=2, nodes="ABC", base="A",
    then={"A": ("B",), "B": ("C",)}, **BARE)
scenario("A to B to C, R signs receipts only, then votes", "removal", ("count-non-voter", "receipts-add"), V=3, K=1,
         nodes="ABR", base="A", signers="R", then={"A": ("AB",), "AB": ("ABR", "R")}, **BARE)
scenario("A to B to A to B, 4 places, round 1", "removal", V=4, K=1, nodes="AB", base="A",
         then={"A": ("B",), "B": ("A",)}, **BARE)
scenario("AB to AC to A, 3 places, rounds 1-2", "removal", slow=True, V=3, K=2, nodes="ABC", base="AB",
         then={"AB": ("AC",), "AC": ("A",)}, **BARE)
scenario("AB to AC to A, 3 places, round 1", "removal", V=3, K=1, nodes="ABC", base="AB",
         then={"AB": ("AC",), "AC": ("A",)}, **BARE)
scenario("asked for, ABC, 2 places, round 1", "removal", ("removal-waits",), V=2, K=1, nodes="ABC", base="ABC",
         proposers=("A", "A"), start=promised, ordinary=("x",), extra=("K", "ask"))
scenario("A removes the key twice, 2 places, rounds 1-2", "removal", ("last-removal-counts",), V=2, K=2, nodes="A",
         base="A", ordinary=(), extra=("K", "here", "again"))
scenario("AB, the key twice, 2 places, round 1", "removal", ("last-removal-counts",), V=2, K=1, nodes="AB", base="AB",
         ordinary=(), extra=("K", "here", "again"))
scenario("AB to B, the key twice, 3 places, round 1", "removal", V=3, K=1, nodes="AB", base="AB", ordinary=(),
         then={"AB": ("B",)}, extra=("K", "here", "again"))
scenario("live, AB, the key twice, 2 places, 2 rounds", "removal", live=True, V=2, K=2, nodes="AB", base="AB",
         ordinary=(), extra=("K", "here", "again"))
scenario("live, ABC, 1 place, 3 rounds", "removal", ("refuse-at-vote", "cut-stays-behind"), live=True, V=1, K=3,
         learn=False, **BARE, **ABC)
scenario("live, AB to BC, 2 places, 2 rounds", "removal", live=True, V=2, K=2, **{**SMALL, **ONE_KEY})
scenario("live, ABC, only A wants the removal, receipts go on", "removal", ("no-empty",), live=True, V=1, K=2,
         wants="A", goal="receipts", premise="reach", **BARE, **ABC)

scenario("live, ABC, B and C do not know the content", "kinds", ("judges-by-own",), live=True, V=1, K=3, **ABC)
scenario("live, ABC, C has an old build", "kinds", ("form-by-majority",), live=True, V=2, K=2, old="C",
         ordinary=("x",), extra=("N",), **ABC)
scenario("live, ABC to AB, C has an old build and leaves", "kinds", live=True, V=2, K=2, old="C", ordinary=("x",),
         extra=("N",), nodes="ABC", base="ABC", then={"ABC": ("AB",)})

scenario("ABC to BCD, raise twice", "level", ("level-without-majority", "old-list-reads", "level-lowered"), V=2, K=1,
         ordinary=(), extra=("M",), **SHIFT)
scenario("ABC, raise twice, builds put back", "level", ("readiness-ages",), V=3, K=1, ordinary=(), extra=("M",),
         can=("back",), **ABC)
scenario("live: ABC to BCD, raise", "level", live=True, V=2, K=2, ordinary=(), extra=("M",), **SHIFT)

JOB = dict(ordinary=(), extra=("J",))
scenario("ABC, claim, takeover, the first comes back", "job", ("stale-change", "takeover-unstated"), V=3, K=1, **JOB,
         **ABC)
scenario("ABC, claimed once, takeover, the first comes back", "job", ("stale-change",), V=3, K=1, can=("one-claim",),
         **JOB, **ABC)
scenario("ABC, two claims at once, rounds 1-2", "job", ("stale-change",), V=2, K=2, **JOB, **ABC)
scenario("AB to BC, claim, takeover, result", "job", ("stale-change",), V=4, K=1, nodes="ABC", base="AB",
         then={"AB": ("BC",)}, **JOB)
scenario("a claim on each side of a recovery, then D proposes", "job", ("names-a-number",), V=2, K=2, later=1,
         nodes="ABCD", base="ABC", reach="AD", new="D", proposers=("ABC", "D"), **JOB)
scenario("live, ABC, 2 places, 2 rounds", "job", live=True, V=2, K=2, **JOB, **ABC)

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
scenario("receipts, ABC, B and C lost, new list AD", "recovery", ("recovery-not-bind", "recovery-counts-unnamed"),
         slow=True, V=2, K=1, nodes="ABCD", base="ABC", reach="AD", new="AD", **BARE)
# The run above in four parts. B and C are alike, and only A and D are on the new list.
for a, b in ("AA", "AD", "BA", "BD"):
    scenario(f"receipts, ABC, B and C lost, {a} proposes, then {b}", "recovery", V=2, K=1, nodes="ABCD", base="ABC",
             reach="AD", new="AD", proposers=(a, b), start=promised, **BARE)
scenario("receipts, AB, B lost, new list A", "recovery", V=2, K=2, nodes="AB", base="AB", reach="A", new="A", **BARE)

scenario("AB to B to AB, then a recovery, 4 places", "recovery", V=4, K=1, nodes="AB", base="AB", reach="AB", new="AB",
         ordinary=("x",), then={"AB": ("B",), "B": ("AB",)})
scenario("a claim, A to B to A, then a recovery, 4 places", "recovery", ("recovery-old-promise",), V=4, K=1,
         nodes="AB", base="A", reach="AB",
         new="A", then={"A": ("B",), "B": ("A",)}, **JOB)
scenario("R signs receipts only, a recovery", "recovery", V=2, K=1, nodes="AR", base="A", signers="R", reach="AR",
         new="A", **BARE)

scenario("live, AB, a statement on a line that a recovery made void", "recovery", ("statement-outlives-line",),
         live=True, V=2, K=2, nodes="AB", base="AB", reach="B", new="AB", goal="receipts", ordinary=("x",),
         extra=("K",))

BACK = dict(restores="B", accept="back")
scenario("ABC, B put back, 1 place, rounds 1-2", "restore", ("restore-unnoticed", "restore-own-vote"), V=1, K=2,
         nodes="ABC", base="ABC", then={"ABC": ("AB*C",)}, **BACK)
scenario("ABC, B put back, 2 places, rounds 1-2, then 1", "restore", V=2, K=2, later=1, nodes="ABC", base="ABC",
         then={"ABC": ("AB*C",)}, **BACK)


scenario("receipts, ABC, B put back, 2 places, round 1", "restore", V=2, K=1, nodes="ABC", base="ABC",
         then={"ABC": ("AB*C",)}, **BARE, **BACK)
scenario("a claim, ABC, B put back, 2 places, round 1", "restore", V=2, K=1, nodes="ABC", base="ABC",
         then={"ABC": ("AB*C",)}, **JOB, **BACK)
scenario("AB, B put back, a recovery leaves it out", "restore", V=2, K=1, nodes="AB", base="AB", restores="B",
         reach="AB", new="A", then={"AB": ("A",)})
scenario("B returned, then leaves or is recovered", "restore", V=3, K=1, nodes="AB", base="AB", restores="B",
         reach="A", new="AB*", then={"AB*": ("A",)}, ordinary=("x",))


def older_change(m):
    """A and C decided an older change of the list, which names B with its first admission. B does not hold it yet."""
    line, w = ((("L", "ABC", (0, 0)),),), ((), 1, (("L", "ABC", (0, 0)),))
    held = put(FRESH, LINE=line, VOTES=frozenset((w,)))
    return put(held, PROPS=frozenset((w,)), PROM=frozenset((((), 1, (), None),))), FRESH, put(
        held, PROM=frozenset((((), 1, (), None),)))


scenario("ABC, an older change lists B, B put back", "restore", ("list-names-no-admission",), V=2, K=1, later=2,
         nodes="ABC", base="ABC", then={"ABC": ("AB*C",)}, start=older_change, **BACK)
scenario("ABC, an older change lists B, from the start", "restore", ("list-names-no-admission",), V=2, K=1, later=2,
         slow=True, nodes="ABC", base="ABC", then={"ABC": ("ABC", "AB*C")}, **BACK)
scenario("AB, B put back, the key and A bring it back", "restore", V=2, K=2, nodes="AB", base="AB", restores="B",
         reach="AB", new="AB*")
scenario("A alone, put back, the key brings it back", "restore", V=3, K=2, nodes="AD", base="A", restores="A",
         reach="AD", new="A*")


def put_back_after_accepting(m):
    """B accepted the next list, and then its disk was put back. It told the others of its new admission."""
    return tuple(put(FRESH, ACC=1, ADM=1, COPY=("back", ())) if c == "B" else FRESH for c in m.nodes)


AGAIN = dict(live=True, accept=True, restores="B")
scenario("live, A to B, B accepted and was put back", "restore", ("old-acceptance-counts",), V=2, K=2, nodes="AB",
         base="A", then={"A": ("B", "B*")}, start=put_back_after_accepting, **AGAIN)
scenario("live, A to AB, B accepted and was put back", "restore", ("old-acceptance-counts",), V=2, K=2, nodes="AB",
         base="A", then={"A": ("AB", "AB*")}, start=put_back_after_accepting, **AGAIN)
scenario("live, AC to BC, B accepted and was put back", "restore", ("old-acceptance-counts",), V=2, K=2, nodes="ABC",
         base="AC", then={"AC": ("BC", "B*C")}, start=put_back_after_accepting, **AGAIN)
scenario("live, A to B, B is put back at any time", "restore", V=2, K=2, nodes="AB", base="A",
         then={"A": ("B", "B*")}, want="STUCK", **AGAIN)

# Checks that are no search over voters.
scenario("two lines, every order of keys and votes", "order", (
    "recovery-by-place", "unlisting-blocks", "keys-unsigned", "rank-of-its-own-line", "adds-above-signer"),
    call=order_check)
scenario("one voter, put back with and without the tool", "restore", ("shown-ignored", "shown-any-admission"),
         call=search.shown)
scenario("what a proposer hears of an admission", "restore", (
    "last-word-counts", "word-beats-list", "admission-counts-starts"), call=search.words)
scenario("3 voters, numbers to 9, 6 requests", "climb", ("any-number",), call=lambda m: search.climb(not m))
scenario("finished decisions, every signer subset", "record", (
    "mix-rounds", "mix-hashes", "other-list", "count-non-voter", "half-counts", "no-new-accept", "added-missing",
    "old-minority", "new-minority", "accept-other-list", "accept-other-admission"),
    call=lambda m: search.record_check(m or "intended"))
scenario("a reader, everything in every order", "reader", (
    "any-known-list", "place-unknown-counts", "turns-by-name", "second-list-unsaid", "late-receipts-count",
    "founds-after-leaving", "list-outside-the-hash"), call=reader.check)
scenario("ABC, one restart", "lease", (
    "silence-in-memory", "acks-after-silence", "silence-by-minority", "acks-by-minority", "restart-counts-as-silence",
    "holder-counts-from-arrival", "holder-clock-stops", "voter-clock-jumps"), call=lambda m: lease.check(m, "ABC"))
scenario("A to B under the holder, one restart", "lease", ("acks-while-list-open", "learned-late"),
         call=lambda m: lease.check(m, "A", "B"))
scenario("ABC to A under the holder, one restart", "lease", ("silence-outlives-list", "waited-under-old-list"),
         call=lambda m: lease.check(m, "ABC", "A"))
scenario("ABC to AD under the holder, one restart", "lease",
         call=lambda m: lease.check(m, "ABC", "AD"))
scenario("AB to BC under the holder, one restart", "lease",
         call=lambda m: lease.check(m, "AB", "BC"))
scenario("ABC to CDE under the holder", "lease", ("acks-while-list-open", "acks-add"),
         call=lambda m: lease.check(m, "ABC", "CDE", 0))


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
    for a in missing:
        print(f"NOT REACHED: {a}")
    for a in sorted(cover - ALLOWED):
        print(f"NOT ALLOWED: {a}")
    ok = ok and not left and not unused and not missing and cover <= ALLOWED
    print(f"\n{'PASS' if ok else 'FAIL'}   {time.time() - t0:.0f}s")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
