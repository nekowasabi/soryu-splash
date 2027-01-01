"""Feeds the same requests to the Rust and the Blood pure modules and compares the answers.
usage: pure.py REFERENCE CANDIDATE [SEED [CASES]]"""

import functools
import json
import operator
import os
import pathlib
import random
import re
import subprocess
import sys
import tempfile

reference, candidate = sys.argv[1:3]
seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
cases = int(sys.argv[4]) if len(sys.argv) > 4 else 400
rng = random.Random(seed)
scratch = tempfile.TemporaryDirectory()
here = pathlib.Path(__file__).resolve().parent
src = here.parent.parent / "src"


def ask(exe, requests):
    text = "".join(json.dumps(r, ensure_ascii=False) + "\n" for r in requests)
    done = subprocess.run([exe], input=text.encode(), capture_output=True, check=False)
    if done.returncode:
        sys.exit(
            f"{exe} exit {done.returncode}: {done.stderr.decode(errors='replace')[-3000:]}"
        )
    return [json.loads(line) for line in done.stdout.decode().split("\n") if line]


# Shell lines: the Rust test table, then random mixes of the tokens the policy looks at.
table = [
    json.loads(f'"{s}"')
    for s in re.findall(
        r'"((?:[^"\\]|\\[nt"\\])*)"',
        (src / "commands.rs").read_text().split("cfg(test)")[1],
    )
]
WORDS = [
    "git",
    "add",
    "commit",
    "-m",
    "-A",
    "--all",
    "-u",
    "--",
    "diff",
    "status",
    "--check",
    "--output=x",
    "--quiet",
    "rm",
    "/bin/rm",
    "r\\m",
    "'rm'",
    '"rm"',
    "echo",
    "printf",
    "head",
    "tail",
    "sed",
    "-n",
    "-20",
    "-n5",
    "20",
    "'1,5p'",
    "1p",
    "1,2,3p",
    "p",
    "+5",
    "grep",
    "rg",
    "--pre",
    "--pre=x",
    "--hostname-bin",
    "file",
    "a=b",
    "=",
    "env",
    "command",
    "!",
    "exit",
    "return",
    "0",
    "1",
    "+1",
    "256",
    "007",
    "if",
    "then",
    "else",
    "fi",
    "while",
    "do",
    "done",
    "case",
    "esac",
    "for",
    "cargo test",
    "true",
    "false",
    ":",
    "cd",
    "pwd",
    "set",
    "/",
    "a/",
    "#",
    "x#y",
    "日本",
    "　",
    "é",
    "'",
    '"',
    "\\",
    "\\\n",
    "$x",
    "`",
    "$(",
    ")",
    "''",
    '""',
    "\r",
    "\t",
    "\x0b",
]
SEPS = [
    " ",
    " ",
    " ",
    " ",
    ";",
    "&&",
    "||",
    "|",
    "&",
    "\n",
    " ; ",
    " && ",
    " || ",
    " | ",
    "\n",
    ">",
    "<",
    "(",
    ")",
    "",
    "  ",
]
lines = (
    table
    + ["", " ", "\n"]
    + [
        "".join(rng.choice(WORDS) + rng.choice(SEPS) for _ in range(rng.randint(1, 9)))
        for _ in range(cases * 20)
    ]
)
requests = [{"op": "commands", "line": line} for line in lines]

for text in [
    "",
    "\n",
    "# c\n",
    "deny: []\n",
    "deny: [rm, dd]\nallow_git_commit: true\n",
    "deny:\n  - rm\n  - 'a b'\n",
    "allow_git_commit: yes\n",
    "allow_git_commit: 'true'\n",
    "allow_git_commit: True\n",
    "deny: rm\n",
    "deny: [1]\n",
    "deny: [~]\n",
    "deny: ~\n",
    "x: 1\n",
    "- rm\n",
    "rm\n",
    "~\n",
    "{}\n",
    "deny: [rm]\ndeny: [dd]\n",
    "deny: [a: b]\n",
    "deny: [true]\n",
    "deny: ['1']\n",
    "---\ndeny: [a]\n",
    "deny: [a\n",
]:
    requests.append({"op": "config", "text": text})

# Streams.
TOOLS = ask(candidate, [{"op": "tools"}])[0]
if TOOLS[:-1] != functools.reduce(
    operator.iadd, ask(reference, [{"op": "tools"}])[0], []
):
    sys.exit("tool definitions differ")
PIECES = [
    "a",
    "日本",
    "the quick brown fox ",
    "\n",
    "line 12\n",
    "line 13 is rather long and has 77 numbers in it, padded to pass the limit\n",
    " ",
    "x" * 60,
    "ab" * 40,
    "0123456789",
]


def blob():
    kind = rng.randrange(6)
    if kind == 0:
        return rng.choice(PIECES) * rng.randint(1, 900)
    if kind == 1:
        return "".join(rng.choice(PIECES) for _ in range(rng.randint(1, 60)))
    if kind == 2:
        a = [f"step {i} does {rng.random()}" for i in range(rng.randint(2, 30))]
        return "\n".join((a * rng.randint(1, 60))[: rng.randint(1, 400)]) + "\n"
    if kind == 3:
        return "".join(chr(rng.randint(32, 0x2FF)) for _ in range(rng.randint(1, 9000)))
    if kind == 4:
        return "".join(rng.choice("abcde\n") for _ in range(rng.randint(1, 9000)))
    return (
        "  value " + str(rng.randint(0, 10 ** rng.randint(1, 20))) + "\t\r\n"
    ) * rng.randint(1, 80)


def cut(text):
    out = []
    while text:
        n = rng.choice([1, 7, 300, 2000, len(text)])
        out.append(text[:n])
        text = text[n:]
    return out[:200]


VALUES = [
    None,
    True,
    0,
    1,
    -1,
    1.0,
    1.5,
    600,
    601,
    1e30,
    "",
    "x",
    "low",
    "pending",
    [],
    {},
    ["a"],
    [{"oldText": "a", "newText": "b"}],
    [{"oldText": "a"}],
    [{"content": "c", "status": "pending"}],
    [{"content": "c", "status": "no", "extra": 1}],
    [{"oldText": "a", "newText": "b", "z": 1}],
]


def arguments():
    tool = rng.choice(TOOLS)["function"]
    props = list(tool["parameters"]["properties"]) + ["zzz", "Aaa"]
    args = {
        k: rng.choice(VALUES)
        for k in rng.sample(props, rng.randint(0, min(4, len(props))))
    }
    text = json.dumps(args, ensure_ascii=rng.random() < 0.5)
    if rng.random() < 0.08:
        text = rng.choice(
            [text[:-1], "", "null", "[]", "1", text + "x", '{"a":1,"a":2}', text + " "]
        )
    return (tool["name"] if rng.random() < 0.95 else "nope"), text


def finish(reason):
    usage = rng.choice(
        [{"prompt_tokens": 5, "completion_tokens": 3}] * 8
        + [
            {"prompt_tokens": 5},
            {"prompt_tokens": 5.0, "completion_tokens": 1},
            {"prompt_tokens": -1, "completion_tokens": 1},
        ]
    )
    e = {
        "choices": [{"delta": {}, "finish_reason": reason}],
        "usage": usage,
        "timings": {"prompt_ms": 1.25, "predicted_ms": 1e-5},
    }
    if rng.random() < 0.4:
        e["metrics"] = {
            "continuation": rng.choice([[1, 2, 3], [], [1, -1], [2**32], None, "x"]),
            "k": 1e30,
        }
    return e


def stream():
    events, t = [], 0
    mode = rng.randrange(4)
    if mode < 2:
        key = rng.choice(["content", "reasoning_content"])
        for part in cut(blob()):
            t += rng.choice([1, 1, 10, 30000 if rng.random() < 0.05 else 5])
            events.append([t, {"choices": [{"delta": {key: part}}]}])
        events.append(
            [
                t + rng.choice([1, 39999, 40000, 89999, 90000]),
                finish(rng.choice(["stop", "length", "length", "tool_calls", "other"])),
            ]
        )
    else:
        for i in range(rng.randint(1, 3)):
            name, args = arguments()
            index = i if rng.random() < 0.97 else rng.choice([0, 5, 127, 128, None])
            head = {
                "index": index,
                "id": f"c{i}" if rng.random() < 0.96 else "c0",
                "function": {"name": name, "arguments": ""},
            }
            events.append(
                [t, {"choices": [{"delta": {"content": None, "tool_calls": [head]}}]}]
            )
            t += rng.choice([1] * 9 + [39999, 40000])
            for part in cut(args):
                events.append(
                    [
                        t,
                        {
                            "choices": [
                                {
                                    "delta": {
                                        "tool_calls": [
                                            {
                                                "index": index,
                                                "function": {"arguments": part},
                                            }
                                        ]
                                    }
                                }
                            ]
                        },
                    ]
                )
        events.append([t, finish(rng.choice(["tool_calls"] * 9 + ["stop", "length"]))])
    if rng.random() < 0.1:
        odd = rng.choice(
            [
                {"error": {"type": "invalid_request_error", "message": "m"}},
                {"error": {"b": 1, "a": "x"}},
                {"error": None},
                {"choices": None},
                {"choices": [1, 2]},
                {"choices": []},
                {},
                {"choices": [{"delta": {"content": "late"}}]},
                {"choices": [{"finish_reason": "stop"}]},
            ]
        )
        events.insert(rng.randint(0, len(events)), [t, odd])
    last = 0
    for e in events:
        last = e[0] = max(last, e[0])
    return {"op": "stream", "events": events, "tools": TOOLS}


requests += [stream() for _ in range(cases * 5)]


def memory():
    steps = []
    for i in range(rng.randint(1, 5)):
        data = rng.choice(
            [
                blob(),
                blob(),
                "",
                "日本語😀é" * rng.randint(1, 3000),
                "a\0b" * rng.randint(1, 3000),
                "error: x\r\nok\nTraceback é\n" * rng.randint(1, 900),
            ]
        )
        steps.append({"do": "save", "data": data})
        for _ in range(4):
            args = {
                "id": rng.randint(0, i + 2),
                "offset": rng.choice(
                    [0, 1, 2, 3, 4, 5, 6000, rng.randint(0, 30000), len(data.encode())]
                ),
            }
            steps.append({"do": "mem_read", "args": args})
        args = {
            "query": rng.choice(
                ["a", "日本", "error", "\0", "", "zz", "a" * 1025, data[:3], "é"]
            )
        }
        if rng.random() < 0.5:
            args["id"] = rng.choice([0, 1, i + 1, i + 9, 2**32])
        steps.append({"do": "mem_grep", "args": args})
        steps.append(
            {
                "do": rng.choice(["mem_read", "mem_grep", "x"]),
                "args": rng.choice([{}, {"id": -1}, {"id": "1"}, {"offset": 3}]),
            }
        )
    return {"op": "memory", "steps": steps, "root": tempfile.mkdtemp(dir=scratch.name)}


requests += [memory() for _ in range(cases // 2)]


def action():
    steps, turn = [], 0
    for _ in range(rng.randint(1, 60)):
        turn += rng.choice([0, 1, 1, 1, 5, 12])
        steps.append(
            {
                "do": rng.choice(
                    ["check"] * 14 + ["share"] * 3 + ["undo", "begin", "save"]
                ),
                "turn": turn,
                "tool": rng.choice(["read", "bash"]),
                "args": rng.choice(
                    [{"b": 1, "a": [1.0, {"d": 1, "c": 2}]}, {"path": "x"}]
                ),
                "tree": rng.choice("ab")
                if rng.random() < 0.7
                else rng.choice("cdefghijkl"),
            }
        )
    return {"op": "action", "steps": steps}


requests += [action() for _ in range(cases)]


def message():
    kind = rng.randrange(8)
    text = rng.choice(
        [
            "",
            "short",
            "日本語" * rng.randint(1, 900),
            "x" * rng.randint(1, 7000),
            "a\n\n b\r\n　\nc",
        ]
    )
    if kind < 3:
        return {
            "role": "tool",
            "name": rng.choice(["read", "bash"]),
            "tool_call_id": "c",
            "content": text,
        }
    if kind < 5:
        m = {"role": "user", "content": text}
        if rng.random() < 0.2:
            m["numbered_task"] = rng.choice([True, False])
        return m
    if kind == 5:
        m = {"role": "user", "content": text, "internal": True}
        if rng.random() < 0.5:
            m["tool_notes"] = rng.choice(
                [
                    [],
                    ["old1", "old2"],
                    [str(i) for i in range(12)],
                    "bad",
                    [1, "z"],
                    [""],
                ]
            )
        if rng.random() < 0.5:
            m["handoff_note"] = rng.choice(["note", "日" * 4000, None])
        return m
    return {"role": "assistant", "content": text, "reasoning_content": "r"}


for _ in range(cases):
    ms = [message() for _ in range(rng.randint(0, 30))]
    requests.append(
        {
            "op": "rebuild",
            "messages": ms,
            "todos": rng.choice(
                [
                    None,
                    [{"content": "日" * 900, "status": "pending"}] * 3,
                    {"b": 1, "a": 2},
                ]
            ),
            "handoff": rng.choice([None, None, "h", "é" * 4000]),
        }
    )
    requests.append({"op": "request", "messages": ms, "penalty": rng.random() < 0.5})

INSTRUCTION = re.search(
    r'REPEAT_INSTRUCTION: &str = "([^"]*)"', (src / "agent/inspections.rs").read_text()
)[1]


def rounds(n, question="q", args='{"path":"x"}'):
    out = []
    for i in range(n):
        body = rng.choice(["text é", " padded \n"]) + str(i)
        size = len(body.encode()) + (1 if rng.random() < 0.01 else 0)
        out += [
            {"role": "user", "content": INSTRUCTION, "internal": True},
            {"role": "user", "content": question},
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {"id": f"c{i}", "function": {"name": "read", "arguments": args}}
                ],
            },
            {
                "role": "tool",
                "name": "read",
                "tool_call_id": f"c{i}",
                "content": f"#{i + 1} ({size} bytes)\n{body}",
            },
            {
                "role": "assistant",
                "content": body.strip() if rng.random() < 0.5 else body,
            },
        ]
    return out


for n in [0, 31, 32, 63, 64, 65, 95, 96, 97, 128, 200]:
    requests.append(
        {
            "op": "request",
            "messages": [
                {"role": "system", "content": "s"},
                {"role": "user", "content": "q"},
            ]
            + rounds(n)
            + [message()]
            + rounds(70, "other")
            + rounds(66, "other", "{}"),
        }
    )


# The solver's judgement of checks.
def words(all, most, seps=("", " ", "\n")):
    return "".join(
        rng.choice(all) + rng.choice(seps) for _ in range(rng.randint(0, most))
    )


SHELL = [
    "a",
    "Z9",
    "'",
    '"',
    "^",
    "\\",
    "$",
    "`",
    "!",
    " ",
    "日本",
    "-",
    "=",
    "~",
    "{",
    "%",
    ",",
    "@:/._+]",
    "[",
    "\n",
    "\t",
    "\x7f",
]
JSONS = [
    '{"a":1}',
    "[1, 2]",
    '{"a":"}"}',
    "{",
    "}",
    "[",
    "]",
    '"',
    '"x"',
    "```json\n",
    "```",
    "5",
    "true",
    "null",
    "text",
    "{'a'}",
    '[{"checks":[]}]',
    '{"a":1,"a":2}',
    "　",
]
PROSE = [
    "mean",
    "=",
    "=>",
    "→",
    "+",
    "a*b",
    "**",
    "`",
    "(",
    "日本",
    "1",
    "=n",
    "\u3000",
    "/",
    "x",
]
FACTS = [
    "6",
    "6.0",
    "1e5",
    "10^5",
    "10^{3}",
    "-2",
    "+6",
    "06",
    ".",
    "[1, 2]",
    "[1,2",
    "[[1, 2], [3]]",
    '"x y"',
    "x",
    "x_1",
    "日本",
    "日本x",
    "true",
    "false",
    "truex",
    "[1, 2] [3]",
    ",",
    "6.",
    "1.5e-3",
]
FACT_VALUES = [
    6,
    6.0,
    100000,
    1e5,
    1000.0,
    -2,
    [1, 2],
    [[1, 2], [3]],
    [3],
    [],
    "x y",
    "x",
    "x_1",
    "日本",
    "",
    "日",
    True,
    False,
    None,
    {"a": 1},
    0.0015,
    1.5,
    18446744073709551615,
]
for _ in range(cases * 4):
    requests.append(
        {
            "op": "gate",
            "do": "quote",
            "text": words(SHELL, 9, ("",)) + ("\0" if rng.random() < 0.02 else ""),
        }
    )
    requests.append({"op": "gate", "do": "review", "text": words(JSONS, 5)})
    requests.append({"op": "gate", "do": "words", "text": words(PROSE, 6)})
    requests.append(
        {
            "op": "gate",
            "do": "stated",
            "text": words(FACTS, 5),
            "value": rng.choice(FACT_VALUES),
        }
    )


def pick(**options):
    return {
        k: v for k, v in ((k, rng.choice(o)) for k, o in options.items()) if v != "omit"
    }


O = ["omit"]
TASK = "Write out.txt with the **mean** of the values.\n\nUse `a ** b` where 日本 is 6.\nLimit: 8 bytes\n"


def a_check(i):
    return pick(
        id=[f"c{i}"] * 9 + ["c0", " ", None, 5],
        tier=["HardInvariant", "HardInvariant", "GeneralizationProbe"] * 5
        + ["Hard", None]
        + O,
        line=O * 6 + [None, 1, 2, 3, 4, 5, 99, 0, -1, 1.0, "1"],
        basis=O
        + [
            "the mean",
            "calc:mean=sum/n",
            'verbatim: "the mean of"',
            "verbatim requirement: Use `a ** b`; calc: x => y",
            "nothing here",
            "** **",
            "a",
            "8 bytes\ncalc: 1+1",
            '"Limit: 8"',
            "Use `ab`",
        ]
        + ([None, 5] if rng.random() < 0.1 else []),
        calculation=O * 4 + ["", "m = a/b", "m = a"],
        artifact=O + ["out.txt", ""],
        python=["compare('a','b',expected,1)"] * 8 + O * 3 + [None, " ", 5],
        reference=["expected=1", "calc: x"] + O + [None],
        command=O * 8 + ["", "run it", None],
        timeout_secs=O * 9 + [1, 600, 601, 0, "5", None],
        extra=O * 5 + [1],
    )


def a_suite():
    s = pick(
        checks=[[a_check(i) for i in range(rng.choice([1, 1, 2, 3, 3, 4]))]] * 20
        + [None, []]
        + O,
        outputs=O
        + [["out.txt", "x"], ["日本", "out.txt", "out.txt", " "], None, "x", [1]],
        complexity_cmd=O + [None, "wc", 5],
    )
    return s if rng.random() < 0.98 else rng.choice([[], None, "x"])


def a_patch():
    one = lambda: pick(
        id=["c0", "c0", "c1", "c9", 5] + O,
        reference=O + ["expected=2"],
        python=O * 2 + ["p2", None],
        command=O * 3 + ["c2"],
        basis=O * 2 + ["the mean"],
        line=O * 3 + [2],
        tier=O * 2 + ["GeneralizationProbe", "x"],
        bad=O * 12 + [1],
    )
    return rng.choice(
        [{"checks": [one() for _ in range(rng.randint(0, 2))]}] * 9
        + [{}, None, [], {"checks": [5]}, {"checks": None}]
    )


NUMBERS = [
    6,
    6.0,
    7,
    -1,
    0,
    1.5,
    1e300,
    18446744073709551615,
    -9223372036854775808,
    9007199254740993,
    9007199254740992.0,
]
SEEN = NUMBERS + ["x", "", True, None, [], [1], [None], {"a": 1}, {"a": 1.0}, {}]


def a_report():
    same = rng.choice(SEEN)
    return pick(
        input=["in"] * 9 + [None, " ", 5] + O,
        target=["t"] * 9 + ["", 5] + O,
        expected=[same] * 3 + [rng.choice(SEEN)] + (O if rng.random() < 0.1 else []),
        actual=[same, rng.choice(NUMBERS), rng.choice(SEEN)],
        relation=O * 3 + ["eq", "eq", "le", "ge", "lt", 5, None],
        unit=["n"] * 4 + ["matches", " ", None] + O,
        tolerance=[0] * 5 + [0.0, 1, 0.5, -1, "0", None] + O,
        tolerance_basis=O * 4 + [None, "calc: 1/2", "calc: ", "mean", "nowhere", 5],
        score=O * 4 + [None, 0.5, 1, 2, -0.5, "x"],
    )


for _ in range(cases * 10):
    requests.append(
        {
            "op": "gate",
            "do": "suite",
            "suite": a_suite(),
            "task": TASK,
            "patch": a_patch(),
            "root": scratch.name,
        }
    )
    report, k = (
        a_report(),
        pick(
            expected=[rng.choice(SEEN)],
            literal=[False, False, True],
            broken=[None] * 12 + [1],
            present=[True, True, False],
            passed=[False, False, True],
            measurement=O + [a_report()],
        ),
    )
    if rng.random() < 0.8 and "expected" in report:
        k["expected"] = report["expected"]
    text = (
        json.dumps(report)
        if rng.random() < 0.95
        else rng.choice(["", "x", "5", "[]", json.dumps(report) + " 1"])
    )
    requests.append(
        {
            "op": "gate",
            "do": "assess",
            "check": {
                "id": "a",
                "tier": rng.choice(["HardInvariant", "GeneralizationProbe"]),
                "line": rng.choice([None, 1]),
                "basis": rng.choice(["mean is 6", "x"]),
                "calculation": rng.choice(["", "nowhere"]),
                "artifact": rng.choice(["", "o"]),
                "reference": rng.choice([None, " calc: x"]),
            },
            "deterministic": rng.random() < 0.3,
            "quoted": rng.choice([None, "6 and x"]),
            "control": k,
            "exists": rng.random() < 0.9,
            "code": rng.choice([0, 0, 0, 42, 42, 1]),
            "stdout": text,
            "diagnostic": rng.choice(["", "SyntaxError", "_serialize"]),
        }
    )

import stories

TERMS = {}
for name in ("deterministic", "artifacts", "numerical"):
    TERMS[name] = [
        json.loads('"{}"'.format(s.replace("\\'", "'")))
        for s in re.findall(
            r'"((?:[^"\\\n]|\\[nt"\\])*)"',
            (src / "solver" / (name + ".rs")).read_text().split("#[cfg(test)]")[0],
        )
        if len(s) < 200
    ]
for name, terms in TERMS.items():
    everything = "\n".join(terms)
    paths = ["/x/model.FCStd", "`/x/make.py`,", "/a/s.tsv", "/a/c.csv", "/a/b.txt."]
    for extra in (
        [],
        paths,
        paths + ["XLength = 10 mm\n YLength=2.50mm\nZLength = -1 mm\nXLength = x mm"],
        paths + ["/other/model.FCStd /b/c.csv"],
    ):
        requests.append(
            {"op": "gate", "do": "fixed", "task": everything + "\n" + "\n".join(extra)}
        )
    for t in rng.sample(terms, min(8, len(terms))):
        requests.append(
            {"op": "gate", "do": "fixed", "task": everything.replace(t, "")}
        )
requests.append({"op": "gate", "do": "fixed", "task": stories.GSEA})
requests.append({"op": "gate", "do": "fixed", "task": stories.TASK})

want, got = ask(reference, requests), ask(candidate, requests)
bad = 0
for q, a, b in zip(requests, want, got):
    if q["op"] == "request":
        a = {k: a[k] for k in b}
    if a != b:
        bad += 1
        if bad <= int(os.environ.get("SHOW", "6")):
            print("DIFF", json.dumps(q, ensure_ascii=False)[:160])
            sa, sb = (
                json.dumps(a, ensure_ascii=False, sort_keys=True),
                json.dumps(b, ensure_ascii=False, sort_keys=True),
            )
            at = next(
                (i for i, (x, y) in enumerate(zip(sa, sb)) if x != y),
                min(len(sa), len(sb)),
            )
            print("  rust ", sa[max(0, at - 80) : at + 80])
            print("  blood", sb[max(0, at - 80) : at + 80])
print(f"{len(requests)} requests, {bad} differences (seed {seed})")
sys.exit(bad != 0 or len(want) != len(got))
