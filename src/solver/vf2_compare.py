from itertools import islice
from multiprocessing import get_context

try:
    import fast_networkx as fnx
except (ImportError, SyntaxError) as error:
    compare(str(error), "fast_networkx import", expected, 0, unit="matches")


def mismatch(case):
    pair, kwargs, allowed = graphs(fnx, case)
    if fnx.vf2pp_is_isomorphic(*pair, **kwargs) is not bool(allowed):
        return "wrong isomorphism decision"
    one = fnx.vf2pp_isomorphism(*pair, **kwargs)
    if one is not None and not isinstance(one, dict):
        return "expected a dict or None"
    if one not in (allowed or [None]):
        return "invalid single mapping"
    iterator = fnx.vf2pp_all_graph_isomorphisms(*pair, **kwargs)
    if iter(iterator) is not iterator:
        return "expected an iterator"
    seen = list(islice(iterator, len(allowed) + 1))
    if not all(isinstance(m, dict) for m in seen):
        return "expected mapping dicts"
    if len(seen) != len(allowed) or any(m not in seen for m in allowed):
        return "missing, extra or duplicate mappings"


def evaluate(case, channel):
    try:
        reason = mismatch(case)
    except (
        ValueError,
        TypeError,
        KeyError,
        IndexError,
        AttributeError,
        RuntimeError,
        AssertionError,
    ) as error:
        reason = f"{type(error).__name__}: {str(error)[:80]}"
    channel.send(reason)


# Why: A native extension crash in one case must not erase independent observations.
ctx = get_context("fork")
failures = []
aborted = []
for case in cases:
    reader, writer = ctx.Pipe(duplex=False)
    process = ctx.Process(target=evaluate, args=(case, writer))
    with reader, writer:
        process.start()
        process.join(timeout=4)
        if process.is_alive():
            process.kill()
            process.join()
            unknown(f"{case[0]} timed out")
        if process.exitcode != 0 or not reader.poll():
            aborted.append(f"{case[0]}: exit {process.exitcode}")
        elif reason := reader.recv():
            failures.append(f"{case[0]}: {reason}")
if aborted and not failures:
    unknown(f"aborted cases: {aborted}")
compare(
    {"failures": failures[:2], "aborted": len(aborted), "example": aborted[:1]},
    "VF2++ mapping sets",
    expected,
    len(cases) - len(failures) - len(aborted),
    unit="matches",
)
