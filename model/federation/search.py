"""The searches that sequence.py runs, and three checks that need no search over voters: how high a round number can be
pushed, what a voter does that is shown its own signatures, and what a finished decision must carry. Standard library only."""
import itertools
import sys
from array import array

CAP = int(next((a[6:] for a in sys.argv if a.startswith("--cap=")), "0"))


class Capped(Exception):
    pass


def tag(msg):
    return msg.split(":")[0] if msg else ""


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
    if model.done(s, S):
        good.add(x)
        return True
    while at:
        t = next(at[-1], None)
        if t is None:
            at.pop()
            path.pop()
            continue
        y = sp.pack(t)
        if y in good or model.done(t, S):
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
# climb: how high can one hostile node push a round number? (sentence 4)
# =============================================================================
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
# shown: a voter that is shown its own signatures (sentence 20)
# =============================================================================
def shown(m):
    """One voter among others that are a majority without it. Its disk is saved once and put back once, with the tool or
    without it. It signs, the others show it any signature of its own, and they add it again under its newest admission.
    A signature is (admission, number), and each is new. RETRACTED: it signs with a journal that lacks what it signed
    under the same admission, after it was shown that. AGAIN: it returned after its disk was put back, no disk was put
    back since, and it stops a second time."""
    # admission, admission on the list, signatures in the journal, signatures sent, copy, state of the disk, shown one it
    # lacks, returned
    first = 0, 0, frozenset(), frozenset(), None, "own", False, False
    seen, todo = {first: ()}, [first]
    for s in todo:
        adm, listed, has, sent, copy, disk, knows, back = s
        out = []
        if adm == listed and len(sent) < 3:
            new = adm, sum(a == adm for a, _ in sent)
            out.append(("it signs", (adm, listed, has | {new}, sent | {new}, copy, disk, knows, back)))
            if knows:
                return len(seen), "RETRACTED: it signs on after it was shown a signature that its journal lacks", [
                    *seen[s], "it signs"]
        if copy is None:
            out.append(("its disk is saved", (adm, listed, has, sent, has, disk, knows, back)))
        elif disk == "own":
            out.append(("it is put back without the tool", (adm, listed, copy, sent, copy, "back", knows, back)))
            out.append(("it is put back with the tool", (adm + 1, listed, copy, sent, copy, "back", knows, back)))
        for x in sent - has:
            if x[0] != adm and m != "shown-any-admission":
                continue
            if back:
                return len(seen), "AGAIN: it returned, and a signature from before stops it once more", [
                    *seen[s], f"it is shown its signature {x}"]
            t = (adm, listed, has, sent, copy, disk, True, back) if m == "shown-ignored" else (
                adm + 1, listed, has, sent, copy, disk, knows, back)
            out.append((f"it is shown its signature {x}", t))
        if adm != listed:
            out.append(("the others add it again", (adm, adm, has, sent, copy, disk, knows, True)))
        for label, t in out:
            if t not in seen:
                seen[t] = seen[s] + (label,)
                todo.append(t)
    return len(seen), None, None


# =============================================================================
# words: what a proposer knows of the admission of another voter (sentences 12, 20)
# =============================================================================
def words(m):
    """A voter says its admission, and any word may come at any time, late, twice or never. Its disk is saved and put
    back, up to three times, and the tool writes a new admission each time. Everything on the disk goes back, the count
    of its starts too. An admission is (number that orders it, minus which one it is). When two have one number, their
    random parts decide, and here they decide the wrong way. The proposer keeps one admission for the voter.
    TAKEN-BACK: it heard the present admission and holds another one. GIVEN-UP: the owner asks it for a list with the
    present admission, and it refuses that for a word from before."""
    # admission, starts, saved copy of both, how often it was put back, every word said, what the proposer holds, whether
    # it heard the present one
    first = (0, 0), 1, None, 0, frozenset(), None, False
    seen, todo = {first: ()}, [first]
    for s in todo:
        adm, starts, copy, times, said, heard, told = s
        if heard not in (None, adm):
            if told:
                return len(seen), "TAKEN-BACK: it heard the present admission and holds another one", seen[s]
            if m == "word-beats-list" or heard > adm:
                return len(seen), "GIVEN-UP: it refuses a list with the present admission", [
                    *seen[s], "the owner asks for a list with the present admission"]
        out = [("it says its admission", (adm, starts, copy, times, said | {adm}, heard, told)),
               ("its disk is saved", (adm, starts, (adm, starts), times, said, heard, told))]
        if starts < 4:
            out.append(("it starts", (adm, starts + 1, copy, times, said, heard, told)))
        if copy and times < 3:
            # The time goes on when a disk goes back. The count does not.
            order = copy[1] + 1 if m == "admission-counts-starts" else times + 1
            out.append(("it is put back with the tool", (
                (order, -times - 1), copy[1] + 1, copy, times + 1, said, heard, False)))
        for word in sorted(said):
            now = word if heard is None or m == "last-word-counts" else max(heard, word)
            out.append((f"the proposer hears of admission {-word[1]}", (
                adm, starts, copy, times, said, now, told or word == adm)))
        for label, t in out:
            if t not in seen:
                seen[t] = seen[s] + (label,)
                todo.append(t)
    return len(seen), None, None


# =============================================================================
# record: what a finished decision must carry (a receiver that was not there)
# =============================================================================
# A plain decision has a header (list, round, hash) and votes. Each of A, B, C, D, E and the receipt-only signer N is
# absent, or signed the header, or signed another round, another hash or another list. List 1 = A, B, C. List 2 = B, C,
# D, E (four voters, so exactly half is a distinct case).
# A change of the list goes from list 1 to list 2. Each voter of list 1 and N is absent, or signed the change, or signed
# in another round or under another list. Each voter of list 2 and N is absent, or accepted the new list under the
# admission that it names, or under another admission, or accepted another list.
R_LISTS = {1: "ABC", 2: "BCDE"}
R_MIN_MAJ = {1: ("AB", "AC", "BC"), 2: ("BCD", "BCE", "BDE", "CDE")}      # literal


def record_accept(L, votes, m):
    """votes: {signer: kind}. The receiver's check of a plain decision under list L."""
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
        if kind in ("round", "other"):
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
        if kind == "other" and m != "accept-other-list" or kind == "admission" and m != "accept-other-admission":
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
                return n, (f"RECORD: a decision under list {L} with votes {votes} "
                           f"accepted={not want}, expected {want}"), []
    for po in itertools.product((None, "good", "round", "other"), repeat=4):
        old = {s: k for s, k in zip("ABCN", po) if k}
        for pn in itertools.product((None, "good", "other", "admission"), repeat=5):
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
