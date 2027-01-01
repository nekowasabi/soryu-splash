"""Scripted models for the arena and the Harbor trial: what each role of the search answers."""

import json


def check(id, tier, reference, python, **more):
    return dict(
        {
            "id": id,
            "tier": tier,
            "line": 1,
            "artifact": "answer.txt",
            "calculation": "total = sum(values)",
            "reference": reference,
            "python": python,
            "timeout_secs": 20,
        },
        **more,
    )


SUM = "expected=sum(map(int,open('numbers.txt').read().split()))"
READ = "compare('numbers.txt','sum',expected,int(open('answer.txt').read()),unit='1')"
HARD = check("sum", "HardInvariant", SUM, READ)
SOFT = check(
    "style",
    "GeneralizationProbe",
    "expected=1",
    "text=open('answer.txt').read()\ncompare('answer.txt','lines',expected,text.count('\\n'),unit='lines',score=0.5)",
)
TASK = "Write the sum of numbers.txt to answer.txt.\nUse an integer.\n"


def suite(*checks, **more):
    return json.dumps(dict({"checks": list(checks), "outputs": ["answer.txt"]}, **more))


def plans(*names, warm=()):
    return "Here are the plans:\n```json\n{}\n```".format(
        json.dumps(
            [
                {"family_id": n, "directive": "use method " + n, "warm": n in warm}
                for n in names
            ]
        )
    )


class Tools:
    """Builds the replies with the helpers of the harness that runs the story."""

    def __init__(self, say, call):
        self.say, self.call = say, call

    def put(self, text, verify=True):
        return self.call(
            (
                "bash",
                {
                    "command": f"printf '{text}' > answer.txt; cat answer.txt",
                    "verify": verify,
                },
            )
        )

    def solved(self, text, last="done"):
        return [self.put(text), self.say(last)]


STORIES = {}


def story(f):
    STORIES[f.__name__] = f
    return f


@story
def perfect(t):
    return {"primary": t.solved("6\\n"), "suite": [t.say(suite(HARD))]}


@story
def second_plan(t):
    return {
        "primary": t.solved("5\\n"),
        "suite": [t.say(suite(HARD))],
        "plan": [t.say(plans("alpha", "beta", "gamma"))],
        "alpha": t.solved("7\\n"),
        "beta": t.solved("6\\n"),
        "gamma": t.solved("6\\n"),
    }


@story
def shared_failure(t):
    wrong = check(
        "sum", "HardInvariant", "expected=len(open('numbers.txt').read())*100", READ
    )
    return {
        "primary": t.solved("6\\n"),
        "suite": [t.say(suite(wrong))],
        "plan": [t.say(plans("alpha", "beta", warm=("beta",)))],
        "alpha": t.solved("6\\n"),
        "beta": t.solved("6\\n"),
        "distinguish": [t.say(suite(HARD))],
    }


@story
def ranked(t):
    better = check(
        "ends",
        "HardInvariant",
        SUM,
        "raw=open('answer.txt').read()\ncompare('numbers.txt','sum',expected,int(raw) if raw.endswith('\\n') else 0,unit='1')",
    )
    return {
        "primary": t.solved("5\\n"),
        "suite": [t.say(suite(HARD, SOFT, complexity_cmd="wc -c < answer.txt"))],
        "plan": [t.say(plans("alpha", "Beta", "beta", "primary"))],
        "alpha": t.solved("6"),
        "Beta": t.solved("6\\n"),
        "distinguish": [t.say(suite(better))],
    }


@story
def repaired(t):
    broken = check("sum", "HardInvariant", "raise ValueError('bad shape')", READ)
    return {
        "primary": t.solved("6\\n"),
        "suite": [t.say(suite(broken, SOFT))],
        "repair": [t.say(json.dumps({"checks": [{"id": "sum", "reference": SUM}]}))],
        "plan": [t.say(plans("alpha"))],
        "alpha": t.solved("6\\n"),
        "distinguish": [t.say("no json")],
    }


@story
def invalid_suite(t):
    return {
        "primary": t.solved("6\\n"),
        "suite": [t.say(json.dumps(HARD))],
        "resuite": [t.say(suite(HARD))],
    }


@story
def no_suite(t):
    return {"primary": t.solved("6\\n"), "suite": [t.say("I cannot.")]}


@story
def literal(t):
    guess = check(
        "guess",
        "HardInvariant",
        "expected=6",
        READ,
        line=None,
        basis="nothing the task says",
    )
    return {
        "primary": t.solved("6\\n"),
        "suite": [t.say(suite(guess))],
        "repair": [t.say('{"checks":[]}')],
        "plan": [t.say(plans("alpha"))],
        "alpha": t.solved("6\\n"),
    }


@story
def missing(t):
    return {
        "primary": [
            t.call(("bash", {"command": "cat numbers.txt", "verify": True})),
            t.say("forgot"),
        ],
        "suite": [t.say(suite(HARD))],
        "plan": [t.say("nothing [")],
        "Finish": t.solved("6\\n"),
    }


@story
def resumed(t):
    return {
        "primary": [
            t.call(("bash", {"command": "echo note > notes.txt", "verify": True})),
            t.say("forgot"),
        ],
        "suite": [t.say(suite(HARD))],
        "plan": [t.say("nothing [")],
        "Finish": t.solved("6\n"),
    }


@story
def deeper(t):
    return {
        "primary": t.solved("5\n"),
        "suite": [t.say(suite(HARD, SOFT))],
        "plan": [t.say(plans("alpha", "beta", warm=("alpha", "beta")))],
        "Locally": t.solved("7\n") + t.solved("6\n"),
    }


@story
def inspected(t):
    look = t.call(
        ("read", {"path": "numbers.txt"}),
        ("bash", {"command": "touch hacked"}),
        ("read", {"path": "Sheet.PDF"}),
        ("grep", {"pattern": "2", "path": "."}),
        ("ls", {}),
    )
    return {"primary": t.solved("6\\n"), "suite": [look, t.say(suite(HARD))]}


@story
def edited(t):
    return {
        "primary": [
            t.call(("write", {"path": "answer.txt", "content": "5 it's\n"})),
            t.call(
                ("read", {"path": "answer.txt", "limit": 1}),
                (
                    "edit",
                    {
                        "path": "answer.txt",
                        "edits": [{"oldText": "5 it's", "newText": "6"}],
                    },
                ),
            ),
            t.call(
                (
                    "edit",
                    {"path": "answer.txt", "edits": [{"oldText": "9", "newText": "6"}]},
                ),
                ("glob", {"pattern": "*.txt"}),
                ("grep", {"pattern": "zzz", "path": "."}),
                ("todolist", {"todos": [{"text": "x"}]}),
            ),
            t.call(("bash", {"command": "cat answer.txt", "verify": True})),
            t.say("done"),
        ],
        "suite": [t.say(suite(HARD))],
    }


@story
def three_checks(t):
    raw = {
        "id": "raw",
        "tier": "HardInvariant",
        "basis": 'verbatim: "Use an **integer**."',
        "artifact": "answer.txt",
        "command": "echo not json; exit 1",
    }
    upper = check(
        "upper",
        "HardInvariant",
        "expected=10",
        "compare('answer.txt','size',expected,len(open('answer.txt').read()),unit='bytes',relation='le')",
    )
    return {
        "primary": t.solved("6\\n"),
        "suite": [t.say(suite(HARD, raw, upper))],
        "repair": [
            t.say(
                json.dumps(
                    {
                        "checks": [
                            {"id": "raw", "python": READ, "reference": SUM},
                            {"id": "upper", "tier": "GeneralizationProbe"},
                        ]
                    }
                )
            )
        ],
        "plan": [t.say(plans("alpha"))],
        "alpha": t.solved("6\\n"),
    }


@story
def unverified(t):
    return {
        "primary": [t.say("just an answer")] * 6,
        "suite": [t.say(suite(HARD))],
        "plan": [t.say(plans("alpha"))],
        "alpha": t.solved("6\\n"),
    }


@story
def built_in(t):
    return {
        "primary": t.solved("6\\n"),
        "plan": [t.say(plans("alpha", "beta"))],
        "alpha": t.solved("6\\n"),
        "beta": t.solved("6\\n"),
        "Finish": t.solved("6\\n"),
    }


# The next two need binaries with a short time limit, see limits.sh.
@story
def frozen(t):
    return {"primary": t.solved("6\n"), "suite": ["hang"]}


@story
def late(t):
    return {"primary": [t.put("6\n"), "hang"]}


GSEA = """Use the GSEA CLI on EXP_A to EXP_H.
Write /nowhere/stats.tsv with `EXP_group`, `NES`, `NOM_p`, `FDR`, `top_protein`, `n_de_genes`, `leading_edge_size`.
Write `/nowhere/corr.csv` with a nominal p-value < 1% and a FDR < 25%: Positive correlation with TAR, Negative correlation with TAR.
Write /nowhere/both.txt, one protein per line in alphabetical order.
"""
TASKS = {"built_in": GSEA}


def script(name, say, call):
    """Answers a request by the last thing the search asked of it."""
    steps = {k: list(v) for k, v in STORIES[name](Tools(say, call)).items()}
    roles = [
        ("TEST DESIGNER REPAIR", "repair"),
        ("Correct the invalid suite", "resuite"),
        ("Find an input distinguishing", "distinguish"),
        ("TEST DESIGNER. Design", "suite"),
        ("mutually orthogonal plans", "plan"),
    ]

    def role(body):
        for m in reversed(body["messages"]):
            text = m.get("content") or ""
            if m["role"] != "user" or not isinstance(text, str):
                continue
            for mark, found in roles:
                if mark in text:
                    return found
            if "original request. Plan: " in text:
                plan = text.split("original request. Plan: ")[1].split("Prior failure")[
                    0
                ]
                return next((k for k in steps if k in plan), "none")
        return "primary"

    def answer(body):
        left = steps.get(role(body))
        return left.pop(0) if left else say("nothing left to say")

    return answer
