import zipfile

import numpy as np


def trajectory(gait):
    with np.load(f"results/{gait}.npz", allow_pickle=False) as data:
        t, state, u, forces, mode = (
            data[k] for k in ("t", "state", "u", "contact_forces", "mode")
        )
    if t.ndim != 1 or not t.size:
        raise ValueError("empty or malformed time axis")
    n = len(t)
    for a, shape in zip(
        (t, state, u, forces, mode), ((n,), (n, 14), (n, 4), (n, 4), (n,))
    ):
        if a.shape != shape or a.dtype.kind not in "iuf" or not np.isfinite(a).all():
            raise ValueError(f"expected finite real {shape}")
    return tuple(a.astype(float) for a in (t, state, u, forces, mode))


def check_limits():
    failures = {}
    passed = 0
    for gait in ("walk", "jump", "run"):
        before = len(failures)
        try:
            t, _, u, forces, mode = trajectory(gait)
        except (ValueError, KeyError, zipfile.BadZipFile) as error:
            failures[gait] = str(error)
            continue
        edges = np.r_[0, np.flatnonzero(np.diff(mode)) + 1, len(mode)]
        phases = mode[edges[:-1]]
        flights = np.diff(edges)[phases == 3]
        if gait == "walk":
            valid = len(phases) >= 3 and np.array_equal(
                phases, np.resize([0, 2, 1, 2], len(phases))
            )
        elif gait == "jump":
            valid = (
                mode[0] == mode[-1] == 2
                and np.isin(mode, [0, 1, 2, 3]).all()
                and flights.max(initial=0) >= 25
            )
        else:
            valid = (
                len(flights) >= 2
                and flights.min() >= 12
                and np.array_equal(phases, np.resize([0, 3, 1, 3], len(phases)))
            )
        if not valid:
            failures[gait + ".modes"] = phases[:24].tolist()
        if (np.diff(t) <= 0).any():
            failures[gait + ".time"] = "not strictly increasing"
        if np.abs(u).max() > 500:
            failures[gait + ".peak_torque"] = float(np.abs(u).max())
        if forces[:, 1::2].min() < 0:
            failures[gait + ".min_normal_force"] = float(forces[:, 1::2].min())
        passed += len(failures) == before
    compare(
        failures or "visible trajectories",
        "schema, modes, torque and vertical forces",
        expected,
        passed,
        unit="matches",
    )
