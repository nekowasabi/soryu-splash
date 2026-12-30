"""python3 roy_fit.py /path/to/environment/data

無位相の一項周期回帰 ν = a + b sin²θ を等重みで最小二乗推定する。
色は既知の色別の実測波数の平均に最も近いものを選ぶ。
"""

import csv
import math
import sys
from pathlib import Path
from statistics import linear_regression, mean


def dihedral(path):
    lines = path.read_text().splitlines()
    n, m = map(int, lines[3].split()[:2])
    atoms = [line.split() for line in lines[4 : 4 + n]]
    neighbors = [[] for _ in atoms]
    for line in lines[4 + n : 4 + n + m]:
        i, j = (int(v) - 1 for v in line.split()[:2])
        neighbors[i].append(j)
        neighbors[j].append(i)
    paths = [[i] for i, atom in enumerate(atoms) if atom[3] == "S"]
    for element in "CNC":
        paths = [
            p + [j]
            for p in paths
            for j in neighbors[p[-1]]
            if j not in p and atoms[j][3] == element
        ]
    (chain,) = paths
    s, c, n, terminal = [[float(x) for x in atoms[i][:3]] for i in chain]
    axis = [y - x for x, y in zip(c, n)]

    def project(point, origin):
        v = [x - y for x, y in zip(point, origin)]
        scale = sum(x * y for x, y in zip(v, axis)) / sum(y * y for y in axis)
        return [x - scale * y for x, y in zip(v, axis)]

    u, v = project(s, c), project(terminal, n)
    cosine = sum(x * y for x, y in zip(u, v)) / (math.hypot(*u) * math.hypot(*v))
    return math.acos(cosine)


data = Path(sys.argv[1])
with (data / "TB3_Conf_Properties.csv").open() as f:
    rows = list(csv.reader(f))[1:]
assert len(rows) == 12
angles = [dihedral(data / (name.lower() + ".mol")) for name, _, _ in rows]
waves = [float(value) for _, _, value in rows]
features = [math.sin(t) ** 2 for t in angles]
b, a = linear_regression(features, waves)
print("angles", [round(math.degrees(t), 3) for t in angles])
print(
    "a, b",
    a,
    b,
    "RMSE",
    math.sqrt(mean((a + b * x - y) ** 2 for x, y in zip(features, waves))),
)
predictions = [a + b * math.sin(math.radians(t)) ** 2 for t in (70, 140, 160)]
print("predictions", predictions)
centers = {
    color: mean(float(v) for _, c, v in rows if c == color)
    for _, color, _ in rows
    if color != "?"
}
(unknown,) = [float(v) for _, c, v in rows if c == "?"]
print("centers", centers)
extrema = (90, 0) if b > 0 else (0, 90)
color = min(centers, key=lambda c: abs(centers[c] - unknown)).lower()
print("answers", *extrema, *map(round, predictions), color)
