"""What a node believes that votes on nothing, checked for every order in which entries can reach it (21, 14).

The owner's line is x1, L1, y3, L2, z5. The first list is ABC. L1 leaves C alone, and L2 is CD. A and B were taken off by
L1 and go on signing under the first list: a rival of x1, a version above L1, two more changes of their list, and a
version under one of these. They also sign receipts for the other branch of a fork, and A founds one more thing. C signs
a version below L1 under L1, a list that came later. And the voters of one list sign what another one decided, y3, L2
and x1, once more. The node gets any of this in any order, and it may never get the rest.

A decision names its list in the bytes that name it. So votes of another list are for no decision, and an entry with
them shows nothing. Without that rule (`list-outside-the-hash`) they show the decision, and the first entry says which
list it is under.

A state is the set of what the node holds, for each list the change of it that it held first, and which decisions it
has under another list than theirs.
"""
FOUNDING = ()
# name: (the decision below, the list that signed it, whether it changes that list)
LINE = {"x1": (FOUNDING, FOUNDING, False), "L1": ("x1", FOUNDING, True), "y3": ("L1", "L1", False),
        "L2": ("y3", "L1", True), "z5": ("L2", "L2", False)}
LIES = {"rival of x1": (FOUNDING, FOUNDING, False), "above L1": ("L1", FOUNDING, False),
        "list beside L1": ("x1", FOUNDING, True), "list above L1": ("L1", FOUNDING, True),
        "under the list beside": ("list beside L1", "list beside L1", False),
        "x1 once more, by C": (FOUNDING, "L1", False)}
DECISIONS = {**LINE, **LIES}
VOTERS = {FOUNDING: "ABC", "L1": "C", "L2": "CD", "list beside L1": "A", "list above L1": "B"}
# Votes of another list for a true decision: the decision, and the list of the voters.
VOTES = {"votes of A, B for y3": ("y3", FOUNDING), "votes of A, B for L2": ("L2", FOUNDING),
         "votes of C for x1": ("x1", "L1")}
# Receipts of a voter for a branch under the first list. L1 says that A and B stated branch a and nothing else.
RECEIPTS = {"A for a": ("A", "a"), "B for a": ("B", "a"), "A for b, late": ("A", "b"), "B for b, late": ("B", "b")}
STATED = {"L1": {("A", "a"), ("B", "a")}}
# Things that A founded, and what the change of the list says was there.
THINGS = ("thing before", "thing after")
NAMED = {"L1": {"thing before"}}
ALL = tuple(DECISIONS) + tuple(VOTES) + tuple(RECEIPTS) + THINGS


def shows(held, filed):
    """The decisions that the entries show, as in DECISIONS, each under the list that the node has it under."""
    filed = dict(filed)
    return {d: (DECISIONS[d][0], filed.get(d, DECISIONS[d][1]), DECISIONS[d][2])
            for d in DECISIONS if d in held or d in filed}


def below(d, known=DECISIONS):
    """The decisions under `d`, as far as the known ones lead, and whether that is all of them."""
    out = []
    while d in known:
        d = known[d][0]
        out.append(d)
    return out, d == FOUNDING


def lists(first):
    """The lists on the line that the node holds, from the founding on."""
    out = [FOUNDING]
    while out[-1] in first:
        out.append(first[out[-1]])
    return out


def judge(d, known, first, drop):
    """True when the node counts `d`, False when it refuses it, None while it waits."""
    signed = known[d][1]
    if "any-known-list" in drop:
        return True if signed == FOUNDING or signed in known else None
    if signed not in lists(first):
        return False if signed in known and judge(signed, known, first, drop) is False else None
    end = first.get(signed)
    if end is None or d == end:
        return True
    under, whole = below(end, known)
    if "list-outside-the-hash" in drop:
        # What lies below the end was signed by the list that ended. A decision of another list ends the way.
        way = [end, *under]
        stop = next((i for i, x in enumerate(way) if x in known and known[x][1] != signed), None)
        under, whole = (under, whole) if stop is None else (way[:stop], True)
    if d in under:
        return True
    return False if whole else True if "place-unknown-counts" in drop else None


def believed(held, known, first, drop):
    """What the node shows: the decisions, the branches with a majority, and the things."""
    out = {d for d in known if judge(d, known, first, drop)}
    end = first.get(FOUNDING)
    by = {}
    for r in held & RECEIPTS.keys():
        voter, branch = RECEIPTS[r]
        if end is None or "late-receipts-count" in drop or (voter, branch) in STATED.get(end, ()):
            by.setdefault(branch, set()).add(voter)
    out |= {f"branch {b}" for b, voters in by.items() if 2 * len(voters) > 3}
    out |= {t for t in held & set(THINGS) if end is None or t in NAMED.get(end, ()) or "founds-after-leaving" in drop}
    return out


def allowed(first):
    """What may count on the line that the node holds, by somebody who sees everything."""
    line, end = lists(first), first.get(FOUNDING)
    out = {d for d, (_, signed, _) in DECISIONS.items()
           if signed in line and (signed not in first or d == first[signed] or d in below(first[signed])[0])}
    if end is None:
        return out | {"branch a", "branch b", *THINGS}
    return out | NAMED.get(end, set()) | {"branch a" for _ in STATED.get(end, ())}


def take(known, first, new, drop):
    """The changes of a list that the node holds first, after `new` came."""
    first = dict(first)
    while True:
        ends = [d for d, (_, signed, change) in known.items() if change and signed in lists(first)]
        for d in sorted(ends, key=lambda d: d != new):
            signed = known[d][1]
            if signed not in first or "turns-by-name" in drop and d > first[signed]:
                first[signed] = d
                break
        else:
            return first


def check(m):
    """Every set in every order. Answers (states, message, trace)."""
    drop = {m} if m else set()
    start = frozenset(), (), ()
    seen, todo = {start: None}, [start]

    def trace(k):
        out = []
        while seen[k]:
            k, step = seen[k]
            out.append(step)
        return out[::-1]

    for k in todo:
        held, first, filed = k[0], dict(k[1]), k[2]
        known = shows(held, filed)
        shown, may = believed(held, known, first, drop), allowed(first)
        # The node may show a true decision before it can place it only when the rule is left out, and that is no harm.
        early = set(LINE) if "list-outside-the-hash" in drop else set()
        if shown - may - early:
            return len(seen), f"FOOLED: it believes {sorted(shown - may)} on the lists {lists(first)}", trace(k)
        two = {signed for d, (_, signed, change) in DECISIONS.items()
               if d in held and change and signed in first and first[signed] != d}
        if two and "second-list-unsaid" in drop:
            return len(seen), f"UNSAID: it holds two changes of {sorted(map(str, two))} and names one", trace(k)
        if held >= LINE.keys() and lists(first) == [FOUNDING, "L1", "L2"] and LINE.keys() - shown:
            return len(seen), f"LOST: it holds the line and does not believe {sorted(LINE.keys() - shown)}", trace(k)
        if len(held) == len(ALL) and may - shown:
            return len(seen), f"LOST: it holds everything and does not believe {sorted(may - shown)}", trace(k)
        for new in ALL:
            if new in held:
                continue
            more, now = held | {new}, filed
            if new in VOTES and "list-outside-the-hash" in drop and VOTES[new][0] not in known:
                now = tuple(sorted((*filed, VOTES[new]), key=str))
            then = take(shows(more, now), first, new, drop)
            if any(then[signed] != d for signed, d in first.items()):
                return len(seen), f"TURNED: it held {first} and now holds {then}", trace(k) + [f"it gets {new}"]
            n = more, tuple(sorted(then.items(), key=str)), now
            if n not in seen:
                seen[n] = k, f"it gets {new}"
                todo.append(n)
    return len(seen), None, []
