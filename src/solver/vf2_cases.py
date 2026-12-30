# Why: Freeze the small NetworkX 3.4.2 mapping sets for public environments without NetworkX.
# Each mapping lists destination indices in source node order.
cases = [
    ("empty", False, 0, [], [], None, None, []),
    ("mixed isolated nodes", False, 2, [], [], None, None, [(0, 1), (1, 0)]),
    (
        "path",
        False,
        3,
        [(0, 1), (1, 2)],
        [(0, 2), (1, 2)],
        None,
        None,
        [(0, 2, 1), (1, 2, 0)],
    ),
    ("self-loop", False, 2, [(0, 0)], [(1, 1)], None, None, [(1, 0)]),
    ("missing loop", True, 2, [(0, 0)], [], None, None, []),
    (
        "directed path",
        True,
        3,
        [(0, 1), (1, 2)],
        [(2, 1), (1, 0)],
        None,
        None,
        [(2, 1, 0)],
    ),
    ("directed fork", True, 3, [(0, 1), (0, 2)], [(1, 0), (2, 0)], None, None, []),
    (
        "default label",
        False,
        2,
        [(0, 1)],
        [(0, 1)],
        {1: "red"},
        {1: "blue", 0: "red"},
        [(1, 0)],
    ),
    ("label mismatch", True, 2, [(0, 1)], [(0, 1)], {1: "red"}, {0: "red"}, []),
]


def graphs(module, case):
    _, directed, size, left, right, a, b, mappings = case
    src = (1, "s", ("k", 0))[:size]
    dst = ("t", 9, ("k", 1))[:size]
    pair = []
    for keys, edges, labels in ((src, left, a), (dst, right, b)):
        graph = module.DiGraph() if directed else module.Graph()
        for i, key in enumerate(keys):
            graph.add_node(
                key, **({"color": labels[i]} if labels and i in labels else {})
            )
        for i, j in edges:
            graph.add_edge(keys[i], keys[j])
        pair.append(graph)
    kwargs = {} if a is None else {"node_label": "color", "default_label": "blue"}
    allowed = [
        dict(zip(src, (dst[i] for i in permutation))) for permutation in mappings
    ]
    return pair, kwargs, allowed
