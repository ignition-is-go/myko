#!/usr/bin/env python3
"""Writes the traces that `model_traces.rs` runs through real nodes.

  python3 generate.py MODEL_FOLDER faults         the shortest trace of each broken rule
  python3 generate.py MODEL_FOLDER walks N SEED   N random schedules in which the model breaks no rule

MODEL_FOLDER holds rounds.py and removal.py. One line is one step:

  trace NAME VOTERS N=X ...   a schedule starts. X is the proposer of round N
  promise X N SHOWN FIN       X promises round N, showing its kept vote (version/round/value, or -) and version FIN
  propose X N V VALUE Q       X proposes and signs in round N on the promises of Q
  sign X N V VALUE            X signs that proposal
  hold X V VALUE Q            X gets the votes of Q for version V
  get X V                     X gets finished version V from another voter
  restart X                   X stops and is opened again
  stale X N                   X is asked for round N and must not promise it
  refuse X N V VALUE          X is handed that proposal and must not sign it
  again X N V VALUE           X is handed the proposal it signed last
  read X, check X N V VALUE   only in a fault: X reads, and writes in a later step
"""
import random
import re
import sys

args = sys.argv[1:]
sys.path.insert(0, args[0])
sys.argv = sys.argv[:1]
import rounds  # noqa: E402

FAULTS = [
    # rule left out, versions, rounds, kind of run
    ("promise-in-memory", 1, 3, "safe"),
    ("vote-in-memory", 1, 3, "safe"),
    ("torn-promise", 1, 3, "safe"),
    ("torn-vote", 1, 3, "safe"),
    ("sign-below-promise", 1, 3, "safe"),
    ("minority-promises", 1, 3, "safe"),
    ("free-choice", 1, 3, "safe"),
    ("free-choice", 2, 2, "safe"),
    ("take-lowest", 1, 3, "safe"),
    ("proposer-exempt", 1, 3, "safe"),
    ("two-in-a-round", 1, 3, "safe"),
    ("vote-no-promise", 1, 3, "safe"),
    ("mixed-rounds", 1, 4, "safe"),
    ("refuse-second", 1, 3, "live"),
    ("below-missing", 2, 2, "live"),
]
PROPOSAL = r"v(\d+)=(\w)"
FORMS = [
    (r"(\w) promises round (\d+) under list 1, showing (.*) and finished (\d+)",
     lambda m: f"promise {m[1]} {m[2]} {shown(m[3])} {m[4]}"),
    (rf"(\w) proposes and signs {PROPOSAL} in round (\d+) under list 1, on the promises of (\w+)",
     lambda m: f"propose {m[1]} {m[4]} {m[2]} {m[3]} {m[5]}"),
    (rf"(\w) signs {PROPOSAL} in round (\d+) under list 1", lambda m: f"sign {m[1]} {m[4]} {m[2]} {m[3]}"),
    (rf"(\w) writes and sends its vote for {PROPOSAL} in round (\d+)",
     lambda m: f"sign {m[1]} {m[4]} {m[2]} {m[3]}"),
    (rf"(\w) checks {PROPOSAL} in round (\d+) and has not signed yet",
     lambda m: f"check {m[1]} {m[4]} {m[2]} {m[3]}"),
    (r"(\w) reads its kept vote for a promise", lambda m: f"read {m[1]}"),
    (r"(\w) restarts without its .*", lambda m: f"restart {m[1]}"),
    (r"(\w) gets finished version (\d+) from \w", lambda m: f"get {m[1]} {m[2]}"),
    (r"(\w) holds finished version (\d+)=(\w) signed (\w+)", lambda m: f"hold {m[1]} {m[2]} {m[3]} {m[4]}"),
]


def shown(text):
    if text == "None":
        return "-"
    version, _, number, value = eval(text, {"__builtins__": {}})
    return f"{version}/{number}/{value}"


def line(label):
    for form, write in FORMS:
        m = re.fullmatch(form, label)
        if m:
            return write(m)
    raise ValueError(label)


def proposers(steps, voters):
    """Who may use each round: whoever proposes in it, or somebody who does not promise it."""
    by, promised, last = {}, {}, 0
    for step in steps:
        word, *rest = step.split()
        if word == "propose":
            by.setdefault(int(rest[1]), rest[0])
        if word == "promise":
            promised.setdefault(int(rest[1]), []).append(rest[0])
        if word in ("promise", "propose", "stale"):
            last = max(last, int(rest[1]))
    for number in range(1, last + 1):
        others = [v for v in voters if v not in promised.get(number, [])]
        by.setdefault(number, (others or promised[number])[0])
    return by


def show(name, voters, steps):
    by = proposers(steps, voters)
    print(f"trace {name} {voters} " + " ".join(f"{n}={by[n]}" for n in sorted(by)))
    print("\n".join(steps))


def faults():
    for rule, V, K, kind in FAULTS:
        model = rounds.Rounds(nodes="ABC", base="ABC", V=V, K=K, drop=(rule,), fin=K < 4)
        _, message, labels = (rounds.bfs_live if kind == "live" else rounds.bfs_safe)(model)
        assert message, rule
        show(f"{rule}/{V}", "ABC", [line(label) for label in labels])


def walk(dice, number):
    voters = dice.choice(["ABC", "ABC", "ABC", "ABCD", "ABCDE"])
    K, V = dice.choice([3, 4, 5]), dice.choice([1, 2, 2])
    model = rounds.Rounds(nodes=voters, base=voters, V=V, K=K)
    state, steps, probes = model.init, [], []
    for _ in range(dice.randrange(6, 30)):
        by_kind = {}
        for label, _, after in model.succ(state):
            step = line(label)
            by_kind.setdefault(step.split()[0], []).append((step, after))
        if not by_kind:
            break
        weights = {"promise": 4, "propose": 6, "sign": 6, "hold": 2, "get": 1}
        kinds = sorted(by_kind)
        kind = dice.choices(kinds, [weights[k] for k in kinds])[0]
        step, state = dice.choice(by_kind[kind])
        steps.append(step)
        if dice.random() < 0.3:
            probes.append((len(steps), state))
    assert model.inv(state) is None
    by = proposers(steps, voters)
    out = []
    at_probe = dict(probes)
    for at, step in enumerate(steps, 1):
        out.append(step)
        if at in at_probe:
            probe = ask_what_is_refused(dice, model, at_probe[at], by, steps[at:])
            if probe:
                out.append(probe)
    show(f"walk-{number}", voters, out)


def ask_what_is_refused(dice, model, state, by, later):
    """One thing that the model does not let some voter do now, or that changes nothing."""
    found = []
    for i, me in enumerate(state):
        x, own = model.nodes[i], me[rounds.P]
        # A real proposer keeps the round it asks for once it signs in it or leaves it, not when it asks.
        if by.get(own) == x and not any(w[2] == own for w in me[rounds.PROPS]):
            continue
        found += [f"stale {x} {n}" for n in range(1, own + 1) if n in by and by[n] != x]
        for o, other in enumerate(state):
            for w in other[rounds.PROPS] if o != i else ():
                step = f"{x} {w[2]} {w[0]} {w[3]}"
                if w == me[rounds.W] and me[rounds.FIN] < w[0] and own == w[2]:
                    found.append(f"again {step}")
                elif not model.may_sign(me, w):
                    found.append(f"refuse {step}")
        # A restart forgets a proposer's open try, which the model keeps.
        if not any(step.startswith(f"propose {x}") for step in later):
            found.append(f"restart {x}")
    return dice.choice(found) if found else None


if args[1] == "faults":
    faults()
else:
    for number in range(int(args[2])):
        walk(random.Random(int(args[3]) * 1_000_003 + number), number)
