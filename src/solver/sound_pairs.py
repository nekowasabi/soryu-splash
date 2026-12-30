from engine.apply import apply_cascade

if problem:
    unknown(problem)
matches = 0
example = None
with open("data/train.tsv") as data:
    for row in data:
        if not row.strip():
            continue
        proto, reflex = row.rstrip("\n").split("\t")
        result = apply_cascade(proto, ordered)
        if result == reflex:
            matches += 1
        elif example is None or len(proto) < len(example["proto"]):
            example = {"proto": proto, "wanted": reflex, "observed": result[:80]}
compare(example or "train.tsv", "exact public pairs", expected, matches, unit="matches")
