"""承認済み課題。生成した Python を実行せず、許可した整数式を解釈する。"""

import ast
import json
import operator

OPS = {ast.Add: operator.add, ast.Sub: operator.sub, ast.Mult: operator.mul}


def evaluate(node, x):
    if isinstance(node, ast.Name) and node.id == "x":
        return x
    if (
        isinstance(node, ast.Constant)
        and type(node.value) is int
        and abs(node.value) < 10000
    ):
        return node.value
    if isinstance(node, ast.BinOp) and type(node.op) in OPS:
        return OPS[type(node.op)](evaluate(node.left, x), evaluate(node.right, x))
    raise ValueError


def contract(task):
    field, number = task.split("-")
    n = int(number)
    if not 1 <= n <= 15 or task != f"{field}-{n}":
        raise ValueError
    if field == "code":
        return {
            "answer.py": f"Write only def score(x): return <expression> for {n}*x*x + {n + 1}*x - {n + 2}. Use x, small nonnegative integers, + - * only.",
            "README.md": f"Include exact example score(0) = {-n - 2}.",
        }
    if field == "research":
        return {
            "report.md": f"Answer current limit. Include both literal quotes with source IDs and explain conflict. Sources: [A] old limit {n}. [B] current limit {n + 1}."
        }
    if field == "docs":
        return {
            "guide.md": f"Document migration from port {5000 + n} to {6000 + n}. Include exact command serve --port {6000 + n} and a Rollback section with serve --port {5000 + n}."
        }
    raise ValueError


def check(task, files, inputs=range(34)):
    field, num = task.split("-")
    n = int(num)
    if field == "code":
        try:
            (node,) = ast.parse(files.get("answer.py", "")).body
            if (
                not isinstance(node, ast.FunctionDef)
                or node.name != "score"
                or node.decorator_list
                or ast.unparse(node.args) != "x"
                or node.returns
                or node.type_params
            ):
                raise ValueError
            (line,) = node.body
            if not isinstance(line, ast.Return) or len(list(ast.walk(line))) > 100:
                raise ValueError
            # Why: 100 AST nodes allow at most 33 factors of x. 34 roots prove equality.
            passed = all(
                evaluate(line.value, x) == n * x * x + (n + 1) * x - n - 2
                for x in inputs
            )
        except (SyntaxError, ValueError, RecursionError, OverflowError):
            passed = False
        return {
            "answer.py": passed,
            "README.md": f"score(0) = {-n - 2}"
            in files.get("README.md", "").splitlines(),
        }
    if field == "research":
        return {
            s: s in files.get("report.md", "")
            for s in (f"[A] old limit {n}.", f"[B] current limit {n + 1}.")
        }
    before, sep, after = files.get("guide.md", "").partition("Rollback")
    return {
        "start": f"serve --port {6000 + n}" in before.splitlines(),
        "rollback": bool(sep) and f"serve --port {5000 + n}" in after.splitlines(),
    }


def unique(items):
    if len(dict(items)) != len(items):
        raise ValueError
    return dict(items)


def proposal(text, allowed):
    if len(text.encode()) > 65536:
        raise ValueError
    data = json.loads(text, object_pairs_hook=unique)
    if (
        type(data) != dict
        or not data
        or any(
            type(v) != str or not v.strip() or len(v.encode()) > 8192 or "\x00" in v
            for v in data.values()
        )
    ):
        raise ValueError
    if not data.keys() <= allowed.keys():
        raise PermissionError
    return data
