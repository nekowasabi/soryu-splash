"""検査で観測した値を比較し、判定器へ厳密な JSON を一件返す。"""

import ast
import builtins
import datetime as _datetime
import json
import os
import sys
from builtins import print as _print
from collections import Counter
from symtable import symtable


def unknown(reason):
    print(reason, file=sys.stderr)
    raise SystemExit(2)


def _iso(value):
    if type(value) in (_datetime.date, _datetime.datetime):
        return value.isoformat()
    raise TypeError("Unsupported measurement type")


def _serialize(value):
    return json.dumps(value, default=_iso, allow_nan=False)


def _literal_reference(source):
    statements = [
        node
        for node in ast.parse(source).body
        if not isinstance(node, (ast.Import, ast.ImportFrom))
    ]
    if len(statements) != 1:
        return False
    statement = statements[0]
    if isinstance(statement, ast.Assign):
        value = statement.value
    elif isinstance(statement, ast.Expr) and isinstance(statement.value, ast.Call):
        call = statement.value
        if len(call.args) != 1 or ast.get_source_segment(source, call.func) not in (
            "print",
            "sys.stdout.write",
        ):
            return False
        value = call.args[0]
        if (
            isinstance(value, ast.Call)
            and len(value.args) == 1
            and ast.get_source_segment(source, value.func) == "json.dumps"
        ):
            value = value.args[0]
    else:
        return False
    try:
        ast.literal_eval(value)
    except (ValueError, TypeError):
        return False
    return True


def _shared_inputs(reference, observation):
    # Why: Never run candidate imports or dynamic setup to recover a synthetic input.
    names = {
        symbol.get_name()
        for symbol in symtable(reference, "<reference>", "exec").get_symbols()
        if symbol.is_referenced()
        and not symbol.is_assigned()
        and not symbol.is_imported()
    }
    names.difference_update(globals(), vars(builtins))
    tree = ast.parse(observation)
    if not names:
        return {}
    stores = Counter(
        node.id
        for node in ast.walk(tree)
        if isinstance(node, ast.Name) and isinstance(node.ctx, ast.Store)
    )
    private = {
        "actual",
        "expected",
        "observed",
        "measured",
        "measurement",
        "result",
        "results",
        "output",
        "out",
        "candidate",
        "answer",
        "score",
    }
    inputs = {}
    for node in tree.body:
        if (
            not isinstance(node, ast.Assign)
            or len(node.targets) != 1
            or not isinstance(node.targets[0], ast.Name)
        ):
            continue
        name = node.targets[0].id
        if (
            name not in names
            or stores[name] != 1
            or name.startswith("_")
            or private.intersection(name.lower().split("_"))
        ):
            continue
        try:
            inputs[name] = ast.literal_eval(node.value)
        except (ValueError, TypeError):
            continue
    return inputs


def _reference_print(*args, **kwargs):
    # Why: Python repr of a string array uses single quotes. Keep pre-serialized JSON untouched.
    if len(args) == 1 and type(args[0]) in (
        list,
        tuple,
        dict,
        bool,
        _datetime.date,
        _datetime.datetime,
    ):
        args = (_serialize(args[0]),)
    _print(*args, **kwargs)


def _has_observation(value):
    if isinstance(value, dict):
        return any(_has_observation(item) for item in value.values())
    if isinstance(value, list):
        return any(_has_observation(item) for item in value)
    if isinstance(value, str):
        return bool(value.strip())
    return value is not None


def _exact(left, right):
    # Why: Python treats True == 1 and 1 == 1.0, but the JSON verifier distinguishes their types.
    if type(left) is not type(right):
        return False
    if isinstance(left, list):
        return len(left) == len(right) and all(
            _exact(value, right[i]) for i, value in enumerate(left)
        )
    if isinstance(left, dict):
        return left.keys() == right.keys() and all(
            _exact(left[k], right[k]) for k in left
        )
    return left == right


def compare(
    input,
    target,
    expected,
    actual,
    unit=None,
    tolerance=0,
    tolerance_basis=None,
    score=None,
    relation="eq",
):
    # Why: The reference crosses a JSON boundary before the observation is evaluated.
    expected = json.loads(_serialize(expected))
    actual = json.loads(_serialize(actual))
    if not _has_observation(expected) or not _has_observation(actual):
        unknown("Missing reference or observation")
    report = {
        "input": input,
        "target": target,
        "expected": expected,
        "actual": actual,
        "relation": relation,
    }
    if relation not in ("eq", "le", "ge"):
        unknown("Unsupported comparison relation")
    if unit is not None:
        report["unit"] = unit
        if relation == "eq":
            report.update(tolerance=tolerance, tolerance_basis=tolerance_basis)
    if score is not None:
        report["score"] = score
    numeric = type(expected) in (int, float) and type(actual) in (int, float)
    if not numeric and type(expected) is not type(actual):
        unknown("Expected and actual must have comparable types")
    if not numeric and (tolerance != 0 or tolerance_basis is not None):
        unknown("Only numeric scalars support absolute tolerance")
    if numeric and (not isinstance(unit, str) or not unit.strip()):
        unknown("Declare a measurement unit, or 1 for dimensionless values")
    if relation != "eq":
        if not numeric or tolerance != 0 or tolerance_basis is not None:
            unknown("Bounds require numeric scalars without an absolute tolerance")
        passed = actual <= expected if relation == "le" else actual >= expected
    else:
        passed = (
            abs(expected - actual) <= tolerance if numeric else _exact(expected, actual)
        )
    print(_serialize(report), file=sys.__stdout__)
    raise SystemExit(0 if passed else 42)


# Why: Load the serializer before making the submitted modules importable.
sys.path.insert(0, os.getcwd())
sys.stdout = sys.stderr
