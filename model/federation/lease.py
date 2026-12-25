"""Who works on a claimed job, with time (sentence 17). Run through sequence.py, group `lease`.

A small model beside sequence.py. The claim is finished and names a time of T ticks. The decisions are left out: a
takeover may be finished once a majority of the list in force stated its silence. All clocks run at one rate, which
stands for the margin that the text asks for. No clock stops or jumps. Every time is kept as an age, so the runs have no last tick.

The holder sends renewals. An acknowledgment names the renewal that it answers and the list. The holder works while a
majority of one list acknowledged a renewal that it sent less than T ago. Its claim counts as the first renewal, sent
when it asked for the claim.

A voter has, in memory, how long it waits, and on disk under which list it stated its silence last and whether it
stated its receipts for a change of the list. The list `old` may be followed by `new` at any time after a majority of
`old` stated its receipts. A new voter learns of the claim then or later, and of a takeover that was finished before the change. Nobody
tells the old voters.
"""
T = 2


def check(m, old, new=(), restarts=1):
    """Returns (states, message, trace). `old` and `new` are the voters of the two lists, by letter."""
    names = "".join(sorted(set(old) | set(new)))
    lists = [frozenset(map(names.index, x)) for x in (old, new)]
    # voters (waited or None, list of its silence or None, stated for the list, list held), ages of the renewals sent,
    # acks (voter, age, list), whether the change of the list is finished, restarts left, silence as the
    # others hold it, and the list that finished the takeover or None
    first = ((None, None, False, 0),) * len(names), frozenset((0,)), frozenset(), False, restarts, frozenset(), None
    seen, todo = {first: None}, [first]

    def many(qs, k, minority):
        return bool(qs) if m == minority else 2 * len(qs) > len(lists[k])

    def works(s):
        for age in {a[1] for a in s[2]}:
            by = [{q for q, t, c in s[2] if t == age and c == k} for k in (0, 1)]
            if m == "acks-add":
                by = [by[0] | by[1], set()]
            if any(many(b, k, "acks-by-minority") for k, b in enumerate(by) if lists[k]):
                return True
        return False

    def steps(s):
        vs, sent, acks, moved, left, said, taken = s

        def voter(q, *v, acks=acks, left=left, said=said):
            return vs[:q] + (v,) + vs[q + 1:], sent, acks, moved, left, said, taken
        waited = tuple([(None if w is None else min(w + 1, T), *v) for w, *v in vs])
        late = frozenset(a + 1 for a in sent if a + 1 < T)
        older = frozenset((q, a + 1, k) for q, a, k in acks if a + 1 < T)
        yield "a tick", (waited, late, older, moved, left, said, taken)
        if m == "holder-counts-from-arrival":
            yield "a tick, and the answers are still on their way", (waited, late, acks, moved, left, said, taken)
        if m == "holder-clock-stops":
            yield "a tick, and the holder's machine sleeps with its clock", (waited, sent, acks, moved, left, said, taken)
        quiet = {q for q, k in said if q in lists[moved] and (k == moved or m == "silence-outlives-list")}
        if taken is None and many(quiet, moved, "silence-by-minority"):
            yield "the takeover is finished", (vs, sent, acks, moved, left, said, int(moved))
        if 0 not in sent:
            yield "the holder sends a renewal", (vs, sent | {0}, acks, moved, left, said, taken)
        if new and not moved and 2 * sum(vs[q][2] for q in lists[0]) > len(lists[0]):
            yield "the change of the list is finished", (vs, sent, acks, True, left, said, taken)
        for q, (waited, silent, stated, held) in enumerate(vs):
            name = names[q]
            if moved and held == 0:
                yield f"{name} holds the change of the list", voter(
                    q, waited if waited is None or m == "waited-under-old-list" else 0, silent, False, 1)
            if q not in lists[held]:
                continue
            if waited is None:
                yield f"{name} learns of the claim", voter(q, T if m == "learned-late" else 0, silent, stated, held)
                continue
            if held and taken == 0:
                continue                    # the claim is no longer the last change of its job
            if (silent is None or m == "acks-after-silence") and (not stated or m == "acks-while-list-open"):
                for age in sent:
                    if (q, age, held) not in acks or waited:
                        yield f"{name} acknowledges the renewal of {age} ticks ago", voter(
                            q, 0, silent, stated, held, acks=acks | {(q, age, held)})
            if m == "voter-clock-jumps" and waited < T:
                yield f"{name}'s clock jumps ahead", voter(q, T, silent, stated, held)
            if silent != held and waited == T:
                yield f"{name} states its silence", voter(q, waited, held, stated, held, said=said | {(q, held)})
            if new and held == 0 and not stated:
                yield f"{name} states its receipts for a change of the list", voter(q, waited, silent, True, held)
            if left:
                yield f"{name} starts again", voter(
                    q, T if m == "restart-counts-as-silence" else 0, None if m == "silence-in-memory" else silent, stated,
                    held, left=left - 1)
    both = [False, False]
    for s in todo:
        w, t = works(s), s[6] is not None
        both = [both[0] or w, both[1] or t]
        if w and t:
            trace, k = [], s
            while seen[k]:
                k, label = seen[k]
                trace.append(label)
            return len(seen), "TWO-HOLDERS: the job is taken over, and the holder still works on it", trace[::-1]
        for label, t in steps(s):
            if t not in seen:
                seen[t] = s, label
                todo.append(t)
    if m is None and not all(both):
        return len(seen), "IDLE: the holder never works, or the job is never taken over", []
    return len(seen), None, None
