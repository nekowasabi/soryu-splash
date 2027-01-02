"""Install a checkpoint delta in the filesystem that owns the workspace."""

import ctypes
import errno
import fcntl
import hashlib
import json
import os
import shutil
import signal
import stat
import sys
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
from pathlib import Path

DIRECTORY = os.O_DIRECTORY | os.O_NOFOLLOW
LIBC = ctypes.CDLL(None, use_errno=True)
DARWIN = sys.platform == "darwin"
RENAME_EXCHANGE = 2
RENAME_EXCLUSIVE = 4 if DARWIN else 1
CANCELLED = False
XATTR_BUFFER = ctypes.create_string_buffer(65536)


class NotApplied(ValueError):
    pass


def cancel(*_):
    global CANCELLED
    CANCELLED = True


@contextmanager
def directory(path):
    if not path.is_absolute() or ".." in path.parts:
        raise ValueError(f"invalid path: {path!r}")
    fd = os.open("/", DIRECTORY)
    try:
        for part in path.parts[1:]:
            child = os.open(part, DIRECTORY, dir_fd=fd)
            os.close(fd)
            fd = child
        yield fd
    finally:
        os.close(fd)


@contextmanager
def opened(parent, name, flags=DIRECTORY):
    fd = os.open(name, flags, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


def metadata(fd, name):
    try:
        return os.stat(name, dir_fd=fd, follow_symlinks=False)
    except FileNotFoundError:
        return None


def darwin_attributes(fd, name=None):
    if name is None:
        size = LIBC.flistxattr(fd, XATTR_BUFFER, len(XATTR_BUFFER), 0)
    else:
        size = LIBC.fgetxattr(fd, name, XATTR_BUFFER, len(XATTR_BUFFER), 0, 0)
    if size < 0:
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code))
    return XATTR_BUFFER[:size]


def attributes(fd):
    # Why: The OS attaches provenance and SELinux labels to newly created files.
    if DARWIN:
        names = darwin_attributes(fd).split(b"\0")[:-1]
    else:
        names = [os.fsencode(name) for name in os.listxattr(fd)]
    values = []
    for name in sorted(names):
        if name == (b"com.apple.provenance" if DARWIN else b"security.selinux"):
            continue
        value = darwin_attributes(fd, name) if DARWIN else os.getxattr(fd, name)
        values.append((name, hashlib.sha256(value).digest()))
    return tuple(values)


@dataclass
class Image:
    mode: int
    data: object
    safe: bool
    attributes: tuple = ()


def image(fd, name):
    entry = metadata(fd, name)
    if entry is None:
        return None
    mode = entry.st_mode
    if stat.S_ISLNK(mode):
        return Image(mode, os.readlink(name, dir_fd=fd), False)
    if not (stat.S_ISDIR(mode) or stat.S_ISREG(mode)):
        return Image(mode, None, False)
    with opened(fd, name, os.O_NOFOLLOW | os.O_NONBLOCK) as child:
        if not os.path.samestat(entry, os.fstat(child)):
            raise ValueError(f"entry moved: {name!r}")
        if stat.S_ISDIR(mode):
            contents = {key: image(child, key) for key in os.listdir(child)}
            safe = all(item and item.safe for item in contents.values())
        else:
            digest = hashlib.sha256()
            while chunk := os.read(child, 1024 * 1024):
                digest.update(chunk)
            contents = digest.digest()
            safe = entry.st_nlink == 1
        attrs = attributes(child)
        if os.fstat(child).st_ctime_ns != entry.st_ctime_ns:
            raise ValueError(f"entry changed during comparison: {name!r}")
        return Image(
            mode,
            contents,
            safe and not attrs and entry.st_uid == os.geteuid() and not mode & 0o7000,
            attrs,
        )


def checkpoint(path):
    with directory(path) as fd:
        ready = metadata(fd, "ready")
        if not ready or not stat.S_ISREG(ready.st_mode):
            raise ValueError("incomplete checkpoint")
        work = image(fd, "work")
        results = image(fd, "results")
        if not work or not stat.S_ISDIR(work.mode):
            raise ValueError("invalid workspace directory")
        if results and not stat.S_ISDIR(results.mode):
            raise ValueError("invalid results directory")
        for tree in (work, results):
            if tree and any(
                name.casefold() in {".git", ".worktree", ".audit"} for name in tree.data
            ):
                raise ValueError("protected workspace path")
        return work, results


@dataclass
class Change:
    path: Path
    source: Path
    before: "Image | None"
    after: "Image | None"


def changes(path, source, before, after):
    if before == after:
        return
    if before and after and stat.S_ISDIR(before.mode) and stat.S_ISDIR(after.mode):
        if before.mode != after.mode or before.attributes != after.attributes:
            raise ValueError(f"unsupported directory metadata change: {path!r}")
        for name in sorted(before.data.keys() | after.data.keys()):
            yield from changes(
                path / name, source / name, before.data.get(name), after.data.get(name)
            )
        return
    if (before and not before.safe) or (after and not after.safe):
        raise ValueError(f"unsupported change: {path!r}")
    yield Change(path, source, before, after)


def inode(fd, name):
    entry = metadata(fd, name)
    return entry.st_ino if entry else None


# Why: Plain rename can overwrite a concurrent addition and loses the exchanged file.
def move(change, parent, stage, slot, reverse=False):
    rename = LIBC.renameatx_np if DARWIN else LIBC.renameat2
    flags = RENAME_EXCHANGE if change.before and change.after else RENAME_EXCLUSIVE
    src = parent, os.fsencode(change.path.name)
    dst = stage, os.fsencode(slot)
    if (change.after if reverse else change.before) is None:
        src, dst = dst, src
    if rename(*src, *dst, flags):
        code = ctypes.get_errno()
        raise OSError(code, os.strerror(code), change.path)


def verify(change, parent, expected):
    with directory(change.path.parent) as current:
        if not os.path.samestat(os.fstat(parent), os.fstat(current)) or (
            image(current, change.path.name) != expected
        ):
            raise NotApplied(f"conflict: {change.path!r}")
    if CANCELLED:
        raise InterruptedError("commit interrupted")


def prepare(stage, slot, source, entry):
    if stat.S_ISDIR(entry.mode):
        os.mkdir(slot, 0o700, dir_fd=stage)
        with opened(stage, slot) as child:
            for key, item in entry.data.items():
                prepare(child, key, source / key, item)
            os.fchmod(child, stat.S_IMODE(entry.mode))
    else:
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
        with (
            os.fdopen(os.open(source, os.O_NOFOLLOW), "rb") as src,
            os.fdopen(os.open(slot, flags, 0o600, dir_fd=stage), "wb") as dst,
        ):
            shutil.copyfileobj(src, dst)
            os.fchmod(dst.fileno(), stat.S_IMODE(entry.mode))


def discard(stage, slot, expected):
    entry = metadata(stage, slot)
    if entry and stat.S_ISDIR(entry.st_mode):
        with opened(stage, slot) as child:
            keys = os.listdir(child)
            if expected and (
                not stat.S_ISDIR(expected.mode)
                or stat.S_IMODE(entry.st_mode)
                not in (stat.S_IMODE(expected.mode), 0o700)
                or attributes(child) != expected.attributes
                or set(keys) - expected.data.keys()
            ):
                raise ValueError("concurrent directory edit retained")
            os.fchmod(child, 0o700)
            for key in keys:
                discard(child, key, expected.data[key] if expected else None)
        os.rmdir(slot, dir_fd=stage)
    elif entry:
        if expected and image(stage, slot) != expected:
            raise ValueError("concurrent file edit retained")
        os.unlink(slot, dir_fd=stage)


def undo(change, parent, stage, slot, staged):
    if inode(stage, slot) == staged:
        if image(stage, slot) != change.after:
            raise ValueError(f"edit retained during rollback: {change.path!r}")
        return
    name = change.path.name
    if inode(parent, name) == staged and image(parent, name) == change.after:
        move(change, parent, stage, slot, reverse=True)
        if image(stage, slot) == change.after:
            return
        move(change, parent, stage, slot)
    if image(stage, slot) != change.before:
        raise ValueError(f"both revisions edited: {change.path!r}")


def record(path, value):
    temporary = path.parent / "writing"
    temporary.write_text(json.dumps(value))
    temporary.rename(path)


def identity(fd):
    info = os.fstat(fd)
    return f"{info.st_dev}:{info.st_ino}"


def finish(steps, stages, label, pending, scratch):
    if pending.exists():
        staged = json.loads(pending.read_text())
        failure = None
        for i in reversed(range(len(steps))):
            change, parent = steps[i]
            try:
                if parent not in stages:
                    raise ValueError(
                        f"restore {change.path.parent!r} and retry recover"
                    )
                undo(change, parent, stages[parent], str(i), staged[i])
            except (OSError, ValueError) as error:
                failure = error
        if failure:
            raise ValueError(f"backup retained in {label}: {failure}")
        pending.unlink()
    committed = (pending.parent / "committed").exists()
    for i, (change, parent) in enumerate(steps):
        if parent in stages:
            try:
                discard(stages[parent], str(i), change.before if committed else None)
            except ValueError as error:
                raise ValueError(
                    f"{error}: {change.path.parent / label / str(i)}"
                ) from error
    for parent, stage in stages.items():
        if inode(parent, label) != os.fstat(stage).st_ino:
            raise ValueError("staging directory moved")
        os.rmdir(label, dir_fd=parent)
    scratch.unlink()


def resume(stack, parents, scratch, pending):
    label, owners = json.loads(scratch.read_text())
    if not label.startswith(".soryu-cas-") or "/" in label:
        raise ValueError("invalid staging directory")
    stages = {}
    for parent in parents:
        if parent is None:
            continue
        try:
            if not metadata(parent, label):
                continue
            if not owners:
                os.rmdir(label, dir_fd=parent)
                continue
            stage = stack.enter_context(opened(parent, label))
            if owners.get(identity(parent)) != identity(stage):
                raise ValueError("staging directory replaced")
        except (OSError, ValueError):
            if not pending.exists():
                raise
            continue
        stages[parent] = stage
    return label, stages


def version(fd, name):
    entry = metadata(fd, name)
    if entry is None:
        return None
    children = None
    if stat.S_ISDIR(entry.st_mode):
        with opened(fd, name) as child:
            children = {key: version(child, key) for key in os.listdir(child)}
    return entry.st_ino, entry.st_ctime_ns, entry.st_mtime_ns, entry.st_size, children


def apply(steps, stages, pending, committed):
    staged = []
    for i, (change, parent) in enumerate(steps):
        stage, slot = stages[parent], str(i)
        if change.after:
            prepare(stage, slot, change.source, change.after)
        staged.append(inode(stage, slot))
    # Why: Inodes identify completed exchanges even if SIGKILL lands inside rename.
    record(pending, staged)
    for i, (change, parent) in enumerate(steps):
        stage, slot = stages[parent], str(i)
        if inode(stage, slot) != staged[i] or image(stage, slot) != change.after:
            raise ValueError(f"invalid staged entry: {change.path!r}")
        verify(change, parent, change.before)
        move(change, parent, stage, slot)
    checked = []
    for i, (change, parent) in enumerate(steps):
        for fd, name in ((stages[parent], str(i)), (parent, change.path.name)):
            checked.append((fd, name, version(fd, name)))
        if image(stages[parent], str(i)) != change.before:
            raise ValueError(f"conflict: {change.path!r}")
        verify(change, parent, change.after)
    # Why: Writers can still hold the displaced inode while later paths are checked.
    if any(version(fd, name) != expected for fd, name, expected in checked):
        raise ValueError("concurrent edit during verification")
    if CANCELLED:
        raise InterruptedError("commit interrupted")
    pending.rename(committed)


def overlap(a, b):
    return a.is_relative_to(b) or b.is_relative_to(a)


def plan(root, base, winner, results):
    roots = [root]
    work, artifacts = checkpoint(base)
    candidate, output = checkpoint(winner)
    delta = list(changes(root, winner / "work", work, candidate))
    if artifacts != output:
        target = Path(results)
        if (
            not target.is_absolute()
            or ".." in target.parts
            or any(overlap(target, path) for path in (root, base, winner))
        ):
            raise ValueError("invalid results location")
        if artifacts:
            roots.append(target)
        delta.extend(changes(target, winner / "results", artifacts, output))
    return delta, roots


def commit(base, winner, results, recover):
    root = Path.cwd()
    if base.parent != winner.parent or overlap(root, base) or overlap(root, winner):
        raise ValueError("invalid workspace location")
    journal = base.parent / f".cas-{base.name}-{winner.name}"
    with directory(base.parent) as store:
        try:
            os.mkdir(journal.name, 0o700, dir_fd=store)
        except FileExistsError:
            pass
    scratch = journal / "scratch"
    pending = journal / "pending"
    committed = journal / "committed"
    cancelled = journal / "cancelled"
    with ExitStack() as stack:
        lock = stack.enter_context(directory(journal))
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if cancelled.exists():
            raise NotApplied("commit cancelled")
        # Why: Recovery can win the lock before a delayed request starts.
        if recover and not (scratch.exists() or pending.exists() or committed.exists()):
            cancelled.touch(exist_ok=False)
            raise NotApplied("commit cancelled")
        delta, roots = plan(root, base, winner, results)
        parents = {}
        for path in {c.path.parent for c in delta}:
            try:
                parents[path] = stack.enter_context(directory(path))
            except OSError as error:
                if pending.exists():
                    parents[path] = None
                elif (
                    committed.exists()
                    and not scratch.exists()
                    and error.errno in (errno.ENOENT, errno.ENOTDIR, errno.ELOOP)
                ):
                    raise NotApplied(f"parent changed: {path!r}") from error
                else:
                    raise
        origins = (base.parent / f".origin-{base.name}").read_text().splitlines()
        for i, path in enumerate(roots):
            with directory(path) as fd:
                if len(origins) <= i or identity(fd) != origins[i]:
                    raise ValueError(f"workspace replaced: {path!r}")
        steps = [(c, parents[c.path.parent]) for c in delta]
        if scratch.exists():
            label, stages = resume(stack, parents.values(), scratch, pending)
            finish(steps, stages, label, pending, scratch)
        elif pending.exists():
            raise ValueError("missing recovery record")
        if committed.exists():
            for change, parent in steps:
                verify(change, parent, change.after)
            return
        if recover:
            cancelled.touch(exist_ok=False)
            raise NotApplied("commit cancelled")

        for change, parent in steps:
            verify(change, parent, change.before)
        # Why: Harbor mounts work, results and the checkpoint store on separate devices.
        label = ".soryu-cas-" + os.urandom(16).hex()
        record(scratch, [label, {}])
        stages = {}
        try:
            for parent in parents.values():
                os.mkdir(label, 0o700, dir_fd=parent)
                stages[parent] = stack.enter_context(opened(parent, label))
            owners = {identity(p): identity(s) for p, s in stages.items()}
            record(scratch, [label, owners])
            apply(steps, stages, pending, committed)
        finally:
            finish(steps, stages, label, pending, scratch)


for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
    signal.signal(sig, cancel)
recover = sys.argv[4:] == ["recover"]
try:
    if len(sys.argv) < 4 or sys.argv[4:] not in ([], ["recover"]):
        raise ValueError("invalid commit action")
    commit(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3], recover)
except NotApplied as error:
    print(f"workspace commit failed: {error}", file=sys.stderr)
    sys.exit(3 if recover else 1)
except (OSError, ValueError, AttributeError, RecursionError) as error:
    sys.exit(f"workspace commit failed: {error}")
