"""専用の監督プロセス。作業コピーと記録を一つの原子的な更新にまとめる。"""

import argparse
import fcntl
import json
import os
import sys
import time
from pathlib import Path

from contracts import check, contract, proposal
from observe import classify, digest


def revision(task, files):
    return {
        "contract": digest(contract(task)),
        "input": digest(task),
        "checker": digest(Path(__file__).with_name("contracts.py").read_text()),
        "artifact": digest(files),
    }


def eligible(evidence, manual, approved, within, matching):
    return (
        bool(evidence)
        and all(evidence.values())
        and (not manual or approved)
        and within
        and matching
    )


def save(path, state):
    tmp = path.with_suffix(".tmp")
    with tmp.open("w") as f:
        json.dump(state, f, allow_nan=False)
        f.flush()
        os.fsync(f.fileno())
    tmp.replace(path)


def run(
    root,
    task,
    engine,
    port,
    ask,
    *,
    approval=None,
    attempts=3,
    seconds=7200,
    feedback=True,
    critic="off",
    intervene=False,
    compact=False,
):
    spec = contract(task)
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (root / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        path = root / "state.json"
        state = (
            json.loads(path.read_text())
            if path.exists()
            else {
                "task": task,
                "events": [],
                "files": {},
                "deadline": time.time() + min(seconds, 7200),
                "tries": 0,
            }
        )
        if state["task"] != task:
            raise ValueError("task mismatch")
        events = state["events"]
        files = state["files"]
        manual = not task.startswith("code-")

        def left():
            return state["deadline"] - time.time()

        def record(kind, **data):
            events.append(
                dict(
                    kind=kind,
                    id=state["tries"],
                    engine=engine,
                    time=time.time(),
                    remaining=left(),
                    **data,
                )
            )
            save(path, state)

        def stop(status, reason):
            state.update(status=status, reason=reason)
            record(
                "finish",
                reason=reason,
                verified=status == "verified",
                claimed=state.get("claimed", False),
            )
            return state

        if state.get("pending") and events[-1].get("action") == "critic":
            state["pending"] = False
            record("critic", elapsed=0, accepted=False, result="interrupted")
        if state.get("pending"):
            return stop("blocked", "unknown")
        if state.get("reason") == "denied" or state.get("last") == "denied":
            return stop("blocked", "denied")
        while True:
            version = revision(task, files)
            seal = state.pop("seal", None)
            state.update(version=version, evidence=check(task, files))
            failed = [k for k, v in state["evidence"].items() if not v]
            state["next"] = failed[:1]
            if (
                seal
                and seal["version"] == version
                and seal["evidence"] == state["evidence"]
                and eligible(
                    state["evidence"],
                    manual,
                    seal["approved"] == digest(version),
                    seal["at"] < state["deadline"],
                    True,
                )
            ):
                state["seal"] = seal
                return state
            if left() <= 0:
                return stop("partial", "deadline")
            if not failed:
                if manual and approval != digest(version):
                    return stop("blocked", "approval")
                if eligible(
                    state["evidence"],
                    manual,
                    approval == digest(version),
                    left() > 0,
                    version == revision(task, files),
                ):
                    state["seal"] = {
                        "version": version,
                        "evidence": state["evidence"],
                        "approved": approval,
                        "at": time.time(),
                    }
                    if state["seal"]["at"] >= state["deadline"]:
                        state.pop("seal")
                        return stop("partial", "deadline")
                    return stop("verified", "checked")
                return stop("blocked", "changed")
            if state["tries"] >= min(attempts, 3):
                return stop("partial", state.get("last", "unmet"))
            prompt = (
                "Return ONLY a JSON object mapping permitted file names to complete nonempty file contents. No fences or commentary. "
                + json.dumps(spec)
            )
            if not compact:
                prompt += " Current files: " + json.dumps(files)
            else:
                prompt += " Already passed: " + json.dumps(
                    [k for k, v in state["evidence"].items() if v]
                )
            if feedback and state["tries"]:
                prompt += " Fix failed check: " + failed[0]
            if intervene and any(x in ("repeat", "cycle") for x in classify(events, 2)):
                prompt += " Repeated result. Try another approach."
            if state.get("hint"):
                prompt += " Reviewer: " + state.pop("hint")
            state.update(
                tries=state["tries"] + 1, pending=True, claimed=False, status="running"
            )
            record("before", version=version)
            start = time.time()
            args = None
            try:
                text = ask(engine, port, prompt, max(0.001, left()))
                if left() <= 0:
                    raise TimeoutError
                patch = proposal(text, spec)
                args = digest(patch)
                files.update(patch)
                state["claimed"] = True
                result = "applied"
            except PermissionError:
                result = "denied"
            except (ValueError, RecursionError):
                result = "invalid"
            except TimeoutError:
                result = "timeout"
            except (OSError, RuntimeError):
                result = "disconnect"
            state.update(pending=False, last=result if result != "applied" else "unmet")
            record(
                "operation",
                action="edit",
                args=args,
                result=result,
                version=digest(files),
                elapsed=time.time() - start,
                progress=version["artifact"] != digest(files),
            )
            if result == "denied":
                return stop("blocked", "denied")
            if (
                result == "applied"
                and not state.get("reviewed")
                and (critic == "all" or (critic == "manual" and manual))
                and left() > 0
            ):
                state.update(reviewed=True, pending=True)
                record("before", action="critic")
                start = time.time()
                try:
                    review = ask(
                        engine,
                        port,
                        "Find one defect. Return JSON mapping one permitted filename to its concrete defect, or {}. "
                        + json.dumps([spec, files, check(task, files)]),
                        max(0.001, left()),
                    )
                    hint = proposal(review, spec)
                    if len(hint) == 1:
                        state["hint"] = json.dumps(hint)[:500]
                except (ValueError, RuntimeError, OSError, RecursionError):
                    pass
                state["pending"] = False
                record("critic", elapsed=time.time() - start, accepted="hint" in state)


def main():
    from functools import partial

    from engines import HUB, MODEL, MODELS, ask, box_error, chat, prepare

    p = argparse.ArgumentParser(
        prog="pilocal",
        description="No task: chat with pi on Studio's model. A task (code-1): run it.",
    )
    p.add_argument("task", nargs="?")
    p.add_argument("--engine", choices=["pi", "opencode"], default="pi")
    where = p.add_mutually_exclusive_group()
    where.add_argument("--port", type=int)
    where.add_argument("--url", help=f"http(s) base URL (default {HUB})")
    p.add_argument("--model", choices=MODELS, default=MODEL)
    p.add_argument("--nemo", dest="model", action="store_const", const=MODELS[1])
    p.add_argument("--approve")
    p.add_argument("--critic", choices=["off", "all", "manual"], default="off")
    p.add_argument("--intervene", action="store_true")
    p.add_argument(
        "--print",
        dest="prompt",
        action="store_true",
        help="answer the prompt on stdin with no tools and print the answer",
    )
    a = p.parse_args()
    if a.prompt and a.task:
        p.error("--print reads its prompt on stdin and takes no task")
    target = a.url or a.port or HUB
    if todo := prepare(target):
        p.exit(2, f"pilocal: {todo}\n")
    if reason := box_error(a.engine if a.task else "pi"):
        p.error(reason)
    if a.prompt:
        # Why: chat needs a terminal and tasks take only contracts, so an agent's shell had no way in;
        # ask() is the same boxed, tool-less pi --print the task workers use.
        try:
            print(ask("pi", target, sys.stdin.read(), 3600, model=a.model))
        except (RuntimeError, TimeoutError) as e:
            p.exit(1, f"pilocal: {e}\n")
        return 0
    if not a.task:
        return chat(target, a.model)
    state = run(
        Path(".audit") / a.task,
        a.task,
        a.engine,
        target,
        partial(ask, model=a.model),
        approval=a.approve,
        critic=a.critic,
        intervene=a.intervene,
    )
    print(
        json.dumps(
            {k: state[k] for k in ("status", "reason", "files", "next", "tries")}
            | {"revision": digest(state["version"])}
        )
    )
    return 0 if state["status"] == "verified" else 2


if __name__ == "__main__":
    raise SystemExit(main())
