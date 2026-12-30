import csv
import math
from pathlib import Path

stats, answer, intersection = map(Path, paths)
groups = {"EXP_" + letter for letter in letters}
columns = [
    "EXP_group",
    "NES",
    "NOM_p",
    "FDR",
    "top_protein",
    "n_de_genes",
    "leading_edge_size",
]
details = {"file": str(paths[index])}


def table(path, delimiter):
    with path.open(encoding="utf-8-sig", newline="") as stream:
        return list(csv.reader(stream, delimiter=delimiter, strict=True))


def reports():
    # Why: Reports can corroborate a CLI run, but the task does not require retaining them.
    for path in stats.parent.glob("**/gsea_report_for_*.tsv"):
        if not path.is_file():
            continue
        try:
            with path.open(encoding="utf-8-sig", newline="") as stream:
                rows = csv.reader(stream, delimiter="\t")
                if {"NES", "NOM p-val", "FDR q-val"}.issubset(next(rows, [])) and next(
                    rows, []
                ):
                    yield str(path)
        except (OSError, UnicodeError, csv.Error):
            continue


def validate():
    rows = table(stats, "\t")
    if not rows or rows[0] != columns:
        return {"TSV columns": False}
    checks = {"group coverage": len(rows) == 1 + len(groups)}
    valid = set()
    sizes = set()
    directions = [set(), set()]
    edges = []
    for row in rows[1:]:
        if len(row) != len(columns):
            checks["group coverage"] = False
            continue
        group, score, nominal, fdr, top, count, edge = row
        if group not in groups or group in valid or not top.strip():
            checks["group coverage"] = False
            continue
        try:
            nes, p, q = map(float, (score, nominal, fdr))
            n, size = int(count), int(edge)
        except ValueError:
            continue
        if not (math.isfinite(nes) and 0 <= p <= 1 and 0 <= q <= 1 and 0 <= size <= n):
            continue
        if p < nominal_limit and q < fdr_limit:
            if nes == 0:
                continue
            directions[int(nes < 0)].add(group)
            edges.append(size)
        valid.add(group)
        sizes.add(n)
    checks["same set size"] = len(sizes) == 1
    checks.update({group: group in valid for group in sorted(groups)})
    if index == 0:
        details["GSEA reports"] = sorted(reports())[:2]
        return checks
    if not all(checks.values()):
        unknown("Need a valid statistics table for cross-file checks")
    if index == 1:
        data = table(answer, ",")
        if not data or data[0] != headings or any(len(row) != 2 for row in data[1:]):
            return {"CSV columns": False}
        return {
            label: sorted(row[i] for row in data[1:] if row[i]) == sorted(directions[i])
            for i, label in enumerate(headings)
        }
    names = intersection.read_text(encoding="utf-8-sig").splitlines()
    return {
        "sorted unique names": all(name.strip() and "\t" not in name for name in names)
        and names == sorted(set(names)),
        "intersection size": not edges
        or (
            max(0, sum(edges) - (len(edges) - 1) * next(iter(sizes)))
            <= len(names)
            <= min(edges)
        ),
    }


if not Path(paths[index]).is_file():
    unknown("Missing output")
try:
    details["checks"] = validate()
except (csv.Error, UnicodeError):
    details["checks"] = {"readable table": False}
compare(
    details,
    "GSEA output consistency",
    expected,
    sum(details["checks"].values()),
    unit="matches",
)
