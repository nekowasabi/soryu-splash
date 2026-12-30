from engine.apply import load_rules

problem = ""
try:
    with open("rules.json") as source:
        rules = json.load(source)
    fields = ("name", "src", "tgt", "left", "right")
    if not isinstance(rules, list):
        problem = "expected an array"
    else:
        for i, rule in enumerate(rules):
            if (
                not isinstance(rule, dict)
                or not all(isinstance(rule.get(k), str) for k in fields)
                or not rule["src"]
            ):
                problem = f"invalid rule at index {i}"
                break
    if not problem:
        ordered = load_rules("rules.json", "ordering.txt")
except (KeyError, ValueError) as error:
    problem = str(error)[:120] or "invalid rule or ordering"
