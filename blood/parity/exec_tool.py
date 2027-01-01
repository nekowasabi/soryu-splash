"""Runs the same exec-tool requests through two workers and compares answers and files.

usage: exec_tool.py REFERENCE CANDIDATE
"""

import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile

REF, NEW = (os.path.abspath(p) for p in sys.argv[1:3])
BASE = os.path.realpath(tempfile.mkdtemp(prefix="soryu-parity"))


def seed(root):
    """One workspace with every kind of entry the digest and the tools distinguish."""

    def put(path, data, mode=0o644):
        full = os.path.join(root, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "wb") as f:
            f.write(data)
        os.chmod(full, mode)

    put("a.txt", b"one\ntwo\nthree\n")
    put("no-newline.txt", b"one\ntwo")
    put("crlf.txt", b"one\r\ntwo\r\n")
    put("bad.txt", b"ok\xff\xfe\xe3\x81end\n")
    put("empty.txt", b"")
    put("run.sh", b"#!/bin/sh\necho hi\n", 0o755)
    put("ja/\u65e5\u672c.txt", "\u65e5\u672c\u65e5\u672c\n".encode())
    put("aaa.txt", b"aaa\n")
    put("locked.txt", b"secret\n", 0o000)
    put("node_modules/x.js", b"ignored")
    put("target/x", b"ignored")
    put("sub/target", b"a file, not a directory")
    put("linked/.git", b"gitdir: /x/.git/worktrees/linked\n")
    put("linked/f", b"ignored")
    put("module/.git", b"gitdir: ../.git/modules/module\n")
    put("module/f", b"counted")
    os.makedirs(os.path.join(root, "void"))
    os.symlink("a.txt", os.path.join(root, "link"))
    os.symlink("missing", os.path.join(root, "dangling"))
    os.symlink("sub", os.path.join(root, "dirlink"))
    put(
        ".agents/skills/good/SKILL.md",
        b"---\nname: good\ndescription: Does good\n---\nbody\n",
    )
    put(
        ".agents/skills/manual/SKILL.md",
        b'---\nname: "manual"\ndescription: >\n  two\n  lines\ndisable-model-invocation: true\nextra: [1, 2]\n---\n',
    )
    put(
        ".agents/skills/crlf/SKILL.md",
        b"---\r\nname: crlf\r\ndescription: d\r\n---\r\n",
    )
    put(
        ".agents/skills/nested/deep/SKILL.md", b"---\nname: deep\ndescription: d\n---\n"
    )
    put(".agents/skills/dup/SKILL.md", b"---\nname: good\ndescription: later\n---\n")
    put(".agents/skills/bad/SKILL.md", b"---\nname: bad\n---\n")
    put(".agents/skills/number/SKILL.md", b"---\nname: 12\ndescription: d\n---\n")
    put(
        ".agents/skills/hidden/.x/SKILL.md", b"---\nname: hidden\ndescription: d\n---\n"
    )
    git = [
        "git",
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "-c",
        "commit.gpgsign=false",
    ]
    quiet = {
        "cwd": root,
        "check": True,
        "stdout": subprocess.DEVNULL,
        "stderr": subprocess.DEVNULL,
    }
    subprocess.run(["git", "init", "-q"], **quiet)  # noqa: PLW1510 (quiet holds check)
    subprocess.run(["git", "add", "a.txt", "run.sh"], **quiet)  # noqa: PLW1510
    env = dict(
        os.environ,
        GIT_AUTHOR_DATE="2026-01-01T00:00:00Z",
        GIT_COMMITTER_DATE="2026-01-01T00:00:00Z",
    )
    subprocess.run(git + ["commit", "-qm", "seed"], env=env, **quiet)  # noqa: PLW1510


def tool(name, **arguments):
    return {"name": name, "arguments": arguments}


def edits(path, *pairs):
    return tool(
        "edit", path=path, edits=[{"oldText": a, "newText": b} for a, b in pairs]
    )


CASES = [
    tool("read", path="a.txt"),
    tool("read", path="a.txt", offset=2),
    tool("read", path="a.txt", offset=2, limit=1),
    tool("read", path="a.txt", offset=0, limit=2),
    tool("read", path="a.txt", limit=0),
    tool("read", path="a.txt", offset=99),
    tool("read", path="a.txt", offset="2"),
    tool("read", path="a.txt", offset=-1),
    tool("read", path="no-newline.txt", offset=2, limit=5),
    tool("read", path="crlf.txt", limit=1),
    tool("read", path="bad.txt"),
    tool("read", path="empty.txt"),
    tool("read", path="ja/\u65e5\u672c.txt"),
    tool("read", path="missing"),
    tool("read", path="sub"),
    tool("read", path="locked.txt"),
    tool("read"),
    tool("write", path="new/dir/f.txt", content="hello\n"),
    tool("write", path="a.txt", content=""),
    tool("write", path="run.sh", content="\u65e5\u672c"),
    tool("write", path="link", content="x"),
    tool("write", path="void", content="x"),
    tool("write", path="a.txt/f", content="x"),
    tool("write", path="f"),
    tool("write", content="x"),
    edits("a.txt", ("two", "2"), ("2\nthree", "done")),
    edits("run.sh", ("hi", "there")),
    edits("a.txt", ("", "x")),
    edits("a.txt", ("four", "x")),
    edits("a.txt", ("e", "x")),
    edits("aaa.txt", ("aa", "x")),
    edits("ja/\u65e5\u672c.txt", ("\u65e5\u672c", "x")),
    edits("ja/\u65e5\u672c.txt", ("\u672c\u65e5", "\U0001f600")),
    edits("a.txt", ("one", "1"), ("one", "2")),
    edits("bad.txt", ("ok", "x")),
    edits("missing", ("ok", "x")),
    edits("link", ("one", "x")),
    tool("edit", path="a.txt"),
    tool("edit", path="a.txt", edits=[]),
    tool("edit", path="a.txt", edits=[{"oldText": "one"}]),
    tool("ls"),
    tool("ls", path="sub"),
    tool("ls", path="void"),
    tool("ls", path="missing"),
    tool("ls", path="a.txt"),
    tool("grep", pattern="two", path="a.txt"),
    tool("grep", pattern="-x", path="a.txt"),
    tool("grep", pattern="(", path="a.txt"),
    tool("grep"),
    tool("glob", pattern="*.sh"),
    tool("glob", pattern="*.none"),
    tool("bash", command="echo out; echo err >&2; exit 3"),
    tool("bash", command="false; echo after"),
    tool("bash", command="false; echo after", verify=True),
    tool("bash", command="false | true; echo after", verify=True),
    tool(
        "bash", command="printf partial; printf half >&2; sleep 3; echo late", timeout=1
    ),
    tool("bash", command="sleep 2 & echo done"),
    tool("bash", command="kill -9 $$"),
    tool("bash", command="cat; echo end"),
    tool("bash", command="printf '\\377x'"),
    tool("bash", command="umask; pwd"),
    tool("bash", command="head -c 70000000 /dev/zero"),
    tool("bash"),
    tool("todolist", todos=[{"b": 1, "a": "x", "c": 1.0, "d": 1e30, "e": -0.0}]),
    tool(
        "todolist",
        todos=[
            1e15,
            1e16,
            1.5e16,
            1.5e17,
            123456789012345680.0,
            1e-4,
            1e-5,
            1.5e-5,
            -2.25e-5,
            1e-6,
            1.5e-6,
            1e-7,
            1.25e-10,
            5e-324,
            1.7976931348623157e308,
            0.1,
            100.0,
            -1e21,
            18446744073709551615,
            18446744073709551616,
            -9223372036854775808,
            -9223372036854775809,
        ],
    ),
    tool(
        "todolist",
        todos={
            "\u65e5": '\u0001\u007f\u2028"\\/\b\f\n\r\t',
            "A": None,
            "a": [True, {}, []],
        },
    ),
    tool("todolist"),
    tool("_digest"),
    tool("_snapshot"),
    tool("_apply", patch="!!"),
    tool("_apply", patch="bm90IGEgcGF0Y2g="),
    tool("_apply"),
    tool("_project_skills"),
    tool("nope"),
    {"name": "ls"},
    {"arguments": {}},
    {"git": ["status", "--short"]},
    {"git": ["log", "--format=%s"]},
    {"git": ["nope"]},
    {"git": [1]},
]


# Wording that comes from a library, where only the cause it reports has to agree.
LIBRARY_WORDING = [
    ("failed to persist temporary file: Is a directory (os error 21): ", ""),
    ("failed to persist temporary file: Invalid argument (os error 22): ", ""),
    ("Invalid symbol 33, offset 0.", "invalid patch encoding"),
    (
        "soryu: invalid type: integer `1`, expected a string",
        "soryu: invalid git arguments",
    ),
    (
        "soryu: EOF while parsing an object at line 1 column 1",
        "soryu: expected str, found Token.End at byte 1",
    ),
    (
        "soryu: EOF while parsing a value at line 1 column 0",
        "soryu: expected a JSON value, found Token.End at byte 0",
    ),
]


def reworded(text):
    for old, new in LIBRARY_WORDING:
        text = text.replace(old, new)
    return text


def tree(root):
    out = {}
    for at, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d != ".git"]
        for name in dirs + files:
            path = os.path.join(at, name)
            st = os.lstat(path)
            data = None
            if stat.S_ISLNK(st.st_mode):
                data = os.readlink(path)
            elif stat.S_ISREG(st.st_mode) and st.st_mode & 0o400:
                with open(path, "rb") as f:
                    data = f.read()
            out[os.path.relpath(path, root)] = (oct(st.st_mode), data)
    return out


def clear(root):
    subprocess.run(
        ["chmod", "-R", "u+rwX", root], check=False, stderr=subprocess.DEVNULL
    )
    shutil.rmtree(root, ignore_errors=True)


def run(worker, raw, boxed=True):
    # Both workers see the same path, so messages that name it can be compared.
    root = os.path.join(BASE, "ws")
    clear(root)
    os.makedirs(root)
    seed(root)
    env = {k: v for k, v in os.environ.items() if not k.startswith("SORYU")}
    if boxed:
        env["SORYU_BOXED"] = "1"
    done = subprocess.run(
        [worker, "exec-tool"],
        input=raw,
        cwd=root,
        env=env,
        capture_output=True,
        timeout=60,
        check=False,
    )
    try:
        answer = json.loads(done.stdout)
    except ValueError:
        answer = done.stdout
    return {
        "exit": done.returncode,
        "answer": answer,
        "stderr": done.stderr.decode("utf8", "replace"),
        "tree": tree(root),
    }


def short(value):
    text = repr(value)
    return text if len(text) < 400 else text[:400] + "..."


def main():
    failed = 0
    checks = [(json.dumps(c), json.dumps(c).encode(), True) for c in CASES]
    checks += [("not json", b"{", True), ("no box", b"{}", False), ("empty", b"", True)]
    for label, raw, boxed in checks:
        old, new = run(REF, raw, boxed), run(NEW, raw, boxed)
        old["stderr"] = reworded(old["stderr"])
        if isinstance(old["answer"], dict):
            old["answer"]["stderr"] = reworded(old["answer"]["stderr"])
        for part in old:
            if old[part] != new[part]:
                failed += 1
                print(f"DIFF {label[:110]} [{part}]")
                if part == "tree":
                    for k in sorted(set(old[part]) | set(new[part])):
                        if old[part].get(k) != new[part].get(k):
                            print(
                                "   ",
                                k,
                                short(old[part].get(k)),
                                "->",
                                short(new[part].get(k)),
                            )
                else:
                    print("    reference:", short(old[part]))
                    print("    candidate:", short(new[part]))
    clear(BASE)
    print(f"{len(checks)} requests, {failed} differences")
    return 1 if failed else 0


sys.exit(main())
