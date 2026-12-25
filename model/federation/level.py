"""Statements of readiness for a change of a package's level (sentence 16). Run through rounds.py, group `level`.

A small model beside rounds.py. The rounds are left out: a raise that one voter signed is taken as bound, and a change
of the list keeps it when one of the majority that signed the list had signed the raise (sentences 6, 10 and 11, which
rounds.py checks). List 1 is A, B, C and list 2 is B, C, D. Builds may be upgraded and put back at any time.

State: the list version, the newest finished version of the levels, whether it is raised, who reads the new major now,
who read it at some time since that version was finished, every statement (voter, version it follows), and the open
raise (voters that signed it under this list, statements that travel with it, whether it came from list 1) or None.
"""
import itertools

LISTS = {1: frozenset("ABC"), 2: frozenset("BCD")}
E = frozenset()
RULES = {
    "statement-ages": (16, "a statement counts for the one change that follows the version it names"),
    "old-list-majority": (16, "the statements are of a majority of the list that the vote names"),
    "carry-bare": (3, "a whole vote brings the statements that its change needs"),
    "new-voters-silent": (16, "voters of the new list add statements to a carried change"),
}


def half(L, xs):
    return 2 * len(LISTS[L] & xs) > len(LISTS[L])


class Level:
    def __init__(self, drop=(), top=3, all_read=True):
        """top: the last version. all_read: the premise that live voters of list 2 without a carried statement read the
        major."""
        self.drop, self.top, self.all_read = frozenset(drop), top, all_read
        assert self.drop <= RULES.keys()

    def enough(self, L, came, xs):
        return half(L, xs) or came and "old-list-majority" in self.drop and half(1, xs)

    def succ(self, s):
        L, ver, up, reads, since, said, raised = s
        out = []
        for i in "ABCD":
            now = reads ^ {i}
            out.append((f"{i} {'upgrades' if i in now else 'puts the old build back'}",
                        (L, ver, up, now, since | (now & {i}), said, raised)))
            if i in reads and i in LISTS[L] and (i, ver) not in said and not (
                    raised and raised[2] and "new-voters-silent" in self.drop):
                out.append((f"{i} states that it reads the new major, after version {ver}",
                            (L, ver, up, reads, since, said | {(i, ver)}, raised)))
        have = frozenset(i for i, v in said if v == ver or "statement-ages" in self.drop)
        if raised:
            signed, sent, came = raised
            sent = sent | have
            for i in LISTS[L] - signed:
                if self.enough(L, came, sent):
                    out.append((f"{i} signs the raise with the statements of {''.join(sorted(sent))}",
                                (L, ver, up, reads, since, said, (signed | {i}, sent, came))))
            if half(L, signed):
                out.append((f"the raise is decided by {''.join(sorted(signed))}",
                            (L, ver + 1, True, reads, reads, said, None)))
        elif ver < self.top:
            out.append(("the level of another package is raised", (L, ver + 1, up, reads, reads, said, None)))
            if not up and self.enough(L, False, have):
                for i in LISTS[L]:
                    out.append((f"{i} proposes and signs the raise with the statements of {''.join(sorted(have))}",
                                (L, ver, up, reads, since, said, (frozenset(i), have, False))))
        if L == 1:
            for Q in itertools.combinations("ABC", 2):
                kept = raised and raised[0] & set(Q)
                out.append((f"{''.join(Q)} change the list to BCD, {'with' if kept else 'without'} an open raise",
                            (2, ver, up, reads, since, said, (E, raised[1], True) if kept else None)))
        return out

    def wrong(self, s, t):
        """Judged at each step from s to t, and for liveness at t."""
        L, _, _, _, since, _, raised = s
        if raised and t[1] > s[1] and not half(L, since):
            return (f"UNREADABLE: decided under list {L}, and only {''.join(sorted(since & LISTS[L])) or 'nobody'} "
                    f"read the major since the version below")
        L, ver, _, reads, _, said, raised = t
        if raised:
            signed, sent, came = raised
            for M in itertools.combinations(sorted(LISTS[L]), 2):
                M = frozenset(M)
                own = {i for i in M if (i, ver) in said}
                sent2 = own if "carry-bare" in self.drop else sent
                if came and self.all_read and not M <= reads | sent2:
                    continue
                add = E if came and "new-voters-silent" in self.drop else M & reads
                if not self.enough(L, came, sent2 | own | add):
                    return f"STUCK: with only {''.join(sorted(M))} alive, the open raise lacks statements under list {L}"
        return None


def check(drop=(), **kw):
    m = Level(drop, **kw)
    first = (1, 0, False, E, E, E, None)
    seen, todo = {first: None}, [first]

    def trace(s):
        out = []
        while seen[s]:
            label, s = seen[s]
            out.append(label)
        return out[::-1]
    for s in todo:
        for label, t in m.succ(s):
            msg = m.wrong(s, t)
            if msg:
                return len(seen), msg, trace(s) + [label]
            if t not in seen:
                seen[t] = label, s
                todo.append(t)
    return len(seen), None, None


# name -> (arguments, wanted end, mutations)
SCENARIOS = {
    "ABC to BCD, two raises of two packages": ({}, "", tuple(RULES)),
    "ABC to BCD, the new voters do not read it": ({"all_read": False}, "STUCK", ()),
}
