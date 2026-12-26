"""Single-turn Pi and OpenCode workers, boxed by sandbox-exec (macOS) or bwrap (Linux)."""

import http.client
import json
import os
import select
import shutil
import signal
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import ExitStack, contextmanager, suppress
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib.parse import urlsplit

# Why: llama-swap swaps engines by model name, so the allowlist is the switch.
MUSE = "muse-glimmer"
MODELS = ("qwen4-swift-enpitsu", "nemochonk-nano-llamacpp", MUSE)
MODEL = MUSE
# Why: pi sends its thinking level as reasoning_effort. Splash takes all but max ("off" is none);
# NemoChonk's template takes only low/high/max and defaults to high, so pi rounds medium up to it.
LEVELS = {
    MODELS[0]: {"off": "none"},
    MODELS[1]: {"off": None, "minimal": None, "medium": None, "max": "max"},
    MUSE: {"off": None, "minimal": None, "xhigh": "xhigh"},
}
EFFORTS = ("none", "minimal", "low", "medium", "high", "max")
MUSE_EFFORTS = ("low", "medium", "high", "xhigh")
# Why: the owner's default (issue #5). Unasked, pi sends medium and Splash runs at low.
MUSE_EFFORT = "xhigh"
# Why: at 6000 tokens, 9 of 13 long tasks ended on an answer cut before any text (local-llm-hub PR #60).
MUSE_LIMITS = {"context": 65536, "output": 32768}
# Why: Splash closes the reasoning here, so the last quarter of the output is left for the answer or
# call. xhigh reasoned for up to 17006 tokens on the 14 practical tasks; 6000 would cut 7 of them.
MUSE_THINKING = 24576
# Why: one default upstream for every machine; Studio itself also reaches it (PR #5).
HUB = "https://mac-studio.tail942aaa.ts.net:8443"
PI_NPM = "@earendil-works/pi-coding-agent@1.10.0"
# Why: pi assumes 128K without it. Both are native 1M (Splash /v1/models, the NemoChonk GGUF), but
# NemoChonk's llama.cpp prefill of 786K tokens took 2979 s, near chat's 3600 s, and 893K 3593 s.
CONTEXT = {MODELS[0]: 1_048_576, MODELS[1]: 786_432, MUSE: MUSE_LIMITS["context"]}
MAX_TOKENS = 6000
# Why: an answer cut at max_tokens used to end pi's turn with a 400 (j20261219-5bf5fd: 6/6 on a
# 250-line CSV); the relay asks for the rest instead, a bounded number of times.
MORE = 3
CONTINUE = (
    "Continue exactly where you stopped. Do not repeat anything you already wrote."
)


def _upstream(target):
    """A loopback port, or an http(s) base URL such as the tailnet hub (https://host:8443)."""
    if type(target) is int:
        return ("http", "127.0.0.1", target, "") if 0 < target <= 65535 else None
    if not isinstance(target, str):
        return None
    url = urlsplit(target)
    try:
        port = url.port
    except ValueError:
        return None
    if (
        url.scheme not in ("http", "https")
        or not url.hostname
        or url.username
        or url.query
        or url.fragment
    ):
        return None
    return url.scheme, url.hostname, port, url.path.rstrip("/")


def _key_path():
    return Path(
        os.environ.get("LLM_HUB_KEY_FILE") or Path.home() / ".config/local-llm-hub/key"
    )


def _key():
    """LLM_HUB_KEY, else the key file local-llm-hub clients read. Never printed or logged."""
    key = os.environ.get("LLM_HUB_KEY", "").strip()
    if key:
        return key
    with suppress(OSError):
        return _key_path().read_text().strip()
    return ""


# Why: inside bwrap's empty network namespace, node forwards this port to the relay's Unix socket.
_FORWARD = """
const net = require("net"), cp = require("child_process");
const [sock, port, ...cmd] = process.argv.slice(1);
net.createServer(c => {
  const u = net.connect(sock);
  c.pipe(u); u.pipe(c);
  c.on("error", () => u.destroy()); u.on("error", () => c.destroy());
}).listen(+port, "127.0.0.1", () => {
  cp.spawn(cmd[0], cmd.slice(1), {stdio: "inherit"}).on("exit", code => process.exit(code ?? 1));
});
"""
_BOX_PORT = 8000


def box_error(engine):
    """Why the worker cannot be boxed here, or None. The worker never runs unconfined."""
    if sys.platform == "darwin":
        return (
            None
            if Path("/usr/bin/sandbox-exec").is_file()
            else "sandbox-exec not found"
        )
    if not sys.platform.startswith("linux"):
        return f"no worker sandbox for {sys.platform}"
    if engine != "pi":
        return "on Linux only --engine pi is boxed (opencode needs macOS sandbox-exec)"
    bwrap = shutil.which("bwrap")
    if not bwrap:
        return "bubblewrap not found (sudo apt install bubblewrap)"
    if not (shutil.which("pi") and shutil.which("node")):
        return "pi or node not found on PATH"
    for d in _tools()[2]:
        # Why: a bind over home or the key would hand the hub key to the worker.
        if any(p == d or p.is_relative_to(d) for p in (Path.home(), _key_path())):
            return (
                f"refusing to expose {d} to the worker; install node and pi outside it"
            )
    probe = [bwrap, "--unshare-all", "--ro-bind", "/", "/", "true"]
    if subprocess.run(probe, check=False, capture_output=True).returncode:
        return "bwrap cannot create namespaces; run: sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0"
    return None


def _fetch_key(host):
    """Copy the hub key from Studio over an ssh route that already works; never prompts or prints."""
    try:
        out = subprocess.run(
            ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", host]
            + ["cat .config/local-llm-hub/key"],
            capture_output=True,
            timeout=20,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    key = out.stdout.decode(errors="replace").strip()
    if out.returncode or not key or not key.isprintable() or len(key) > 4096:
        return False
    path = _key_path()
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    os.fchmod(fd, 0o600)
    with os.fdopen(fd, "w") as f:
        f.write(key + "\n")
    return True


def _npm_writable():
    with suppress(OSError, subprocess.CalledProcessError):
        prefix = subprocess.run(
            ["npm", "prefix", "-g"], capture_output=True, check=True, text=True
        ).stdout.strip()
        return os.access(Path(prefix, "lib"), os.W_OK)
    return False


def prepare(target):
    """First-run setup without questions. Installs what needs no sudo and fetches the key over ssh.
    Returns what the user must do (one sudo line, or why it stopped), or None when ready."""
    sudo = []
    if sys.platform == "darwin":
        if not shutil.which("pi"):
            if not shutil.which("brew"):
                return 'install Homebrew first: /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"'
            print("soryu: installing pi (brew)", file=sys.stderr)
            subprocess.run(["brew", "install", "pi-coding-agent"], check=False)
    elif sys.platform.startswith("linux"):
        if not shutil.which("node"):
            sudo += [
                "curl -fsSL https://deb.nodesource.com/setup_22.x | sudo -E bash -",
                "sudo apt-get install -y nodejs",
            ]
        if not shutil.which("bwrap"):
            sudo.append("sudo apt-get install -y bubblewrap")
        if not shutil.which("pi"):
            if shutil.which("node") and _npm_writable():
                print("soryu: installing pi (npm)", file=sys.stderr)
                subprocess.run(["npm", "install", "-g", PI_NPM], check=False)
            else:
                sudo.append(f"sudo npm install -g {PI_NPM}")
    if sudo:
        return "run this once, then soryu again:\n  " + " && ".join(sudo)
    if not shutil.which("pi"):
        return "pi was not installed; see the install output above"
    host = (_upstream(target) or ("", "127.0.0.1"))[1]
    if host == "127.0.0.1" or _key():
        return None
    try:
        socket.getaddrinfo(host, None)
    except OSError:
        return f"cannot resolve {host}: join the tailnet with Tailscale and enable MagicDNS"
    if not _fetch_key(host):
        return (
            f"no hub key and `ssh {host}` did not work without prompts. Run once:\n"
            f"  ssh {host} true\n(accept the host key; set User in ~/.ssh/config if your Studio login differs), then soryu again"
        )
    print(f"soryu: fetched the hub key from {host} into {_key_path()}", file=sys.stderr)
    return None


def _tools():
    """Resolved node and pi, and the install dirs the box must read."""
    node = Path(os.path.realpath(shutil.which("node")))
    pi = Path(os.path.realpath(shutil.which("pi")))
    modules = next((p for p in pi.parents if p.name == "node_modules"), pi.parent)
    return node, pi, (node.parents[1], modules)


def _exposable(path):
    """False for /, home and its parents, the key's dirs, and home's dot and Library dirs
    (ssh keys, tokens, keychains): the chat box never binds these."""
    path, home = path.resolve(), Path.home().resolve()
    if home.is_relative_to(path) or _key_path().resolve().is_relative_to(path):
        return False
    if path.is_relative_to(home):
        top = path.relative_to(home).parts[0]
        return not (top.startswith(".") or top == "Library")
    return True


def _git_dirs(work):
    """The repo's git dirs, read-only in the chat box: hooks and config there run on the host later."""
    for d in (work, *work.parents):
        dot = d / ".git"
        if dot.is_dir():
            return [dot] if _exposable(dot) else []
        if dot.is_file():
            # Why: a writable .git file could repoint git at a dir the agent controls.
            with suppress(OSError):
                git = (d / dot.read_text().removeprefix("gitdir:").strip()).resolve()
                common = git / "commondir"
                dirs = [git]
                if common.is_file():
                    dirs.append((git / common.read_text().strip()).resolve())
                # Why: the file's writer chose its target; never let it point at a secret.
                return [dot, *(g for g in dirs if g.is_dir() and _exposable(g))]
            return [dot]
    return []


def _skill_dirs():
    """~/.agents/skills and the real dirs its per-skill links point to, read-only in the chat box."""
    hub = Path.home() / ".agents" / "skills"
    if not hub.is_dir():
        return []
    # Why: grouping dirs such as capabilities/ hold their own links, so walk instead of iterdir.
    targets = {
        Path(top, n).resolve()
        for top, dirs, _ in os.walk(hub)
        for n in dirs
        if Path(top, n).is_symlink()
    }
    return [hub, *sorted({hub.resolve(), *targets} - {hub})]


def _bwrap(command, home, port, ro=(), work=None, frozen=()):
    """Empty root with read-only system dirs and node/pi, rw home (and the chat's work tree) only,
    no network but the relay."""
    node, _, dirs = _tools()
    args = ["bwrap", "--unshare-all", "--die-with-parent", "--new-session"]
    for d in (
        "/usr",
        "/bin",
        "/lib",
        "/lib64",
        "/sbin",
        "/etc/ld.so.cache",
        "/etc/alternatives",
    ):
        args += ["--ro-bind-try", d, d]
    for d in dirs:
        args += ["--ro-bind", str(d), str(d)]
    for d in ro:
        args += ["--ro-bind-try", str(d), str(d)]
    args += ["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]
    args += ["--bind", str(home), str(home)]
    if work:
        args += ["--bind", str(work), str(work)]
    for d in frozen:
        args += ["--ro-bind", str(d), str(d)]
    args += ["--chdir", str(work or home)]
    return [
        *args,
        "--",
        str(node),
        "-e",
        _FORWARD,
        str(home / "relay.sock"),
        str(port),
        *command,
    ]


class _Refused(Exception):
    """An upstream non-200. Its error message reaches pi so pi can react (e.g. compact on overflow)."""

    def __init__(self, status, body):
        message = f"upstream {status}"
        with suppress(ValueError, TypeError, AttributeError):
            text = json.loads(body)["error"]["message"]
            if isinstance(text, str) and text.isprintable():
                message = text[:300]
        super().__init__(message)
        self.status = status


def _record(row):
    """One line per upstream answer: counts, times and how it ended, never what was said."""
    path = Path(
        os.environ.get("SORYU_REQUEST_LOG")
        or Path.home() / ".local/state/soryu-splash/requests.jsonl"
    )
    # Why: a full disk must not cost the user an answer.
    with suppress(OSError):
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a") as f:
            f.write(json.dumps(row) + "\n")


def _json_object(text):
    with suppress(TypeError, ValueError):
        return isinstance(json.loads(text), dict)
    return False


class _Relay(BaseHTTPRequestHandler):
    def _complete(self, payload):
        """One upstream completion; returns its first choice, adds up its usage and measures it."""
        row = {
            "at": time.time(),
            "model": payload["model"],
            "effort": payload.get("reasoning_effort"),
            "max_tokens": payload["max_tokens"],
            "thinking_token_budget": payload.get("thinking_token_budget"),
            "part": len(self.rows),  # above 0: asked to continue a cut answer
            "prompt_tokens": 0,
            "completion_tokens": 0,
        }
        self.rows.append(row)
        try:
            result = self._post(payload)
            choice = result["choices"][0]
            usage = result.get("usage") or {}
            reuse = usage.get("prompt_tokens_details") or {}
            timings = result.get("timings") or {}
            row |= {
                "finish": choice["finish_reason"],
                "prompt_tokens": usage.get("prompt_tokens") or 0,
                "completion_tokens": usage.get("completion_tokens") or 0,
                "reasoning_tokens": (usage.get("completion_tokens_details") or {}).get(
                    "reasoning_tokens"
                ),
                **{
                    k: reuse.get(k)
                    for k in ("cached_tokens", "state_source", "reuse_end")
                },
                **{k: timings.get(k) for k in ("prompt_ms", "predicted_ms")},
                "text": bool(choice["message"].get("content")),
                "calls": len(choice["message"].get("tool_calls") or []),
            }
            return choice
        except Exception as e:
            row["error"] = f"{type(e).__name__}: {e}"[:300]
            raise
        finally:
            row["sec"] = round(time.time() - row["at"], 2)

    def _post(self, payload):
        scheme, host, port, prefix = self.server.upstream_url
        connect = (
            http.client.HTTPSConnection
            if scheme == "https"
            else http.client.HTTPConnection
        )
        conn = connect(host, port, timeout=self.server.timeout)
        headers = {"Content-Type": "application/json"}
        if self.server.key:
            headers["Authorization"] = "Bearer " + self.server.key
        try:
            conn.request("POST", prefix + self.path, json.dumps(payload), headers)
            self.server.upstream = conn.sock
            if self.server.closing:
                raise OSError("closing")
            response = conn.getresponse()
            if response.status != 200:
                raise _Refused(response.status, response.read(65536))
            result = json.loads(response.read(8_000_000))
        finally:
            conn.close()
        usage = result.get("usage") or {}
        self.server.prompt = usage.get("prompt_tokens")
        for k in ("prompt_tokens", "completion_tokens"):
            if type(usage.get(k)) is int and usage[k] >= 0:
                self.server.usage[k] = self.server.usage.get(k, 0) + usage[k]
        return result

    def setup(self):
        self.request.settimeout(2)
        super().setup()

    def log_message(self, *args):
        pass

    def do_POST(self):
        self.rows = []
        try:
            self._answer()
        finally:
            for row in self.rows:
                self.server.record(row)

    def _refuse(self, reason):
        self.rows[-1]["refused"] = reason
        self.send_error(400)

    def _answer(self):
        try:
            if (
                self.path != "/v1/chat/completions"
                or (self.server.used and not self.server.interactive)
                or self.headers.get("Authorization") != "Bearer " + self.server.token
            ):
                return self.send_error(403)
            size = int(self.headers["Content-Length"])
            # Why: a 1M-token prompt is ~3.3 MB of ASCII and more as CJK or escaped JSON.
            if not 0 < size < 32_000_000:
                return self.send_error(413)
            body = json.loads(self.rfile.read(size))
            model = body["model"]
            # Why: interactive pi may switch among MODELS (/model, Ctrl+P); a task keeps its one model.
            allowed = MODELS if self.server.interactive else (self.server.model,)
            effort = body.get("reasoning_effort")
            efforts = MUSE_EFFORTS if model == MUSE else EFFORTS
            if (
                model not in allowed
                or not body.get("stream")
                or (effort is not None and effort not in efforts)
            ):
                return self.send_error(403)
            self.server.used = True
            limit = MUSE_LIMITS["output"] if model == MUSE else MAX_TOKENS
            payload = {
                "model": model,
                "messages": body["messages"],
                "stream": False,
                "max_tokens": limit,
            }
            if model == MUSE:
                payload["thinking_token_budget"] = MUSE_THINKING
                effort = effort or MUSE_EFFORT
            if effort:
                payload["reasoning_effort"] = effort
            # Why: chat pi works through read/bash/edit calls. Without tools upstream, models write the
            # calls as text and pi's turn ends (j20261219-5bf5fd: 24/24). Task workers get no tools.
            names = set()
            if self.server.interactive and body.get("tools"):
                payload["tools"] = body["tools"]
                names = {t["function"]["name"] for t in body["tools"]}
                if "tool_choice" in body:
                    payload["tool_choice"] = body["tool_choice"]
            self.server.usage = {}
            content = ""
            for _ in range(1 + (MORE if self.server.interactive else 0)):
                choice = self._complete(payload)
                part = choice["message"].get("content") or ""
                calls = choice["message"].get("tool_calls") or []
                if not isinstance(part, str):
                    return self._refuse("content")
                content += part
                # Why: cut text is resumed. A cut call is unusable (Splash drops it), and an empty
                # reply asked again did not help NemoChonk (0/1, 1046 s), so both fail as before.
                if choice["finish_reason"] != "length" or calls or not part.strip():
                    break
                payload["messages"] = [
                    *body["messages"],
                    {"role": "assistant", "content": content},
                    {"role": "user", "content": CONTINUE},
                ]
            calls = [
                {
                    "index": i,
                    "id": c.get("id") or f"call_{i}",
                    "type": "function",
                    "function": {
                        "name": c["function"]["name"],
                        "arguments": c["function"]["arguments"],
                    },
                }
                for i, c in enumerate(calls)
            ]
            if choice["finish_reason"] == "length":
                prompt = self.server.prompt
                # Why: Splash cuts the output to what the window has left, so past this point the
                # window ended the answer, not max_tokens.
                if type(prompt) is int and prompt > CONTEXT[model] - limit:
                    # Why: upstream filled the window and wrote nothing; pi compacts only on
                    # overflow text (j20261219-edf748: 1,048,567 prompt tokens, empty reply).
                    self.rows[-1]["refused"] = "context"
                    message = f"prompt exceeds the context window: {prompt} tokens"
                    raise _Refused(400, json.dumps({"error": {"message": message}}))
                return self._refuse("length")
            if any(
                c["function"]["name"] not in names
                or not _json_object(c["function"]["arguments"])
                for c in calls
            ):
                return self._refuse("call")
            if choice["finish_reason"] not in ("stop", "tool_calls"):
                return self._refuse("finish")
            if not (calls or content.strip()):
                return self._refuse("empty")
            if "<think>" in content.lower() or "</think>" in content.lower():
                return self._refuse("think tag")
            # Why: Only forward final text and calls so CLI session stores never receive reasoning.
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            deltas = (
                [({"role": "assistant", "content": content}, None)] if content else []
            )
            deltas += [({"role": "assistant", "tool_calls": [c]}, None) for c in calls]
            deltas.append(({}, "tool_calls" if calls else "stop"))
            for delta, finish in deltas:
                event = {
                    "id": "chatcmpl-local",
                    "object": "chat.completion.chunk",
                    "created": int(time.time()),
                    "model": model,
                    "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
                }
                self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
            self.wfile.write(b"data: [DONE]\n\n")
            self.server.success = True
        except _Refused as refused:
            # Why: pi compacts only when it recognizes an overflow error (j20261219-edf748:
            # a bare 400 at 1,048,129 prompt tokens stopped a run for good).
            body = json.dumps({"error": {"message": str(refused)}}).encode()
            # Why: pi retries only 429/5xx; llama-swap's 500 sent on as 400 stopped a turn (edf748).
            # A task relay serves one request, so a retry there would only meet 403.
            status = (
                refused.status
                if self.server.interactive
                and (refused.status == 429 or refused.status >= 500)
                else 400
            )
            with suppress(OSError):
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
        except (
            OSError,
            http.client.HTTPException,
            ValueError,
            KeyError,
            IndexError,
            TypeError,
            AttributeError,
        ):
            with suppress(OSError):
                self.send_error(400)


def _launch(
    engine, home, port, token, deadline, stack, model, interactive=False, work=None
):
    env = {
        "OPENSSL_CONF": "/dev/null",
        "HOME": str(home),
        "PATH": "/opt/homebrew/bin:/usr/bin:/bin",
        "TMPDIR": str(home),
    }
    if interactive:
        env |= {
            k: os.environ[k] for k in ("TERM", "COLORTERM", "LANG") if k in os.environ
        }
    if sys.platform != "darwin":
        node = Path(os.path.realpath(shutil.which("node")))
        env["PATH"] = f"{node.parent}:/usr/bin:/bin"
    url = f"http://127.0.0.1:{port}/v1"
    # Why: chat is meant to run pstack and other shared skills, so it gets the hub and the read tool
    # to open SKILL.md; task workers keep no tools and no skills.
    skills = _skill_dirs() if interactive and engine == "pi" else []
    # Why: chat works on the tree it was started in (edit, bash), not on an empty temp dir.
    tools = ("read,bash,edit,write" if work else "read") if skills or work else ""
    frozen = _git_dirs(work) if work else []
    for key, role in (("user.name", "NAME"), ("user.email", "EMAIL")):
        # Why: the box's HOME is empty, so commits there would not carry the host's identity.
        value = (
            frozen
            and subprocess.run(
                ["git", "config", "--get", key],
                check=False,
                cwd=work,
                capture_output=True,
                text=True,
            ).stdout.strip()
        )
        if value:
            env |= {f"GIT_AUTHOR_{role}": value, f"GIT_COMMITTER_{role}": value}
    if engine == "pi":
        env["PI_CODING_AGENT_DIR"] = str(home)
        config = {
            "providers": {
                "local": {
                    "modelOverrides": {
                        m: {"contextWindow": n} for m, n in CONTEXT.items()
                    },
                    "baseUrl": url,
                    "api": "openai-completions",
                    "apiKey": token,
                    # Why: reasoning lets Shift+Tab pick a level; pi sends it as reasoning_effort.
                    "models": [
                        {
                            "id": m,
                            "reasoning": True,
                            "thinkingLevelMap": LEVELS[m],
                            **(
                                {
                                    "contextWindow": MUSE_LIMITS["context"],
                                    "maxTokens": MUSE_LIMITS["output"],
                                }
                                if m == MUSE
                                else {}
                            ),
                        }
                        for m in MODELS
                    ],
                }
            }
        }
        (home / "models.json").write_text(json.dumps(config))
        # Why: the relay answers only when upstream is done, so a long prefill outlasts pi's 300 s idle
        # and 600 s SDK limits; the relay's upstream timeout is the one limit.
        wait = max(1, int((deadline - time.monotonic()) * 1000))
        # Why: pi's default 3 retries from 2 s give up in ~14 s; llama-swap was down ~2 min (edf748).
        # 6 from 4 s wait 4+8+16+32+60+60 s (pi caps one wait at 60 s).
        retry = {"maxRetries": 6, "baseDelayMs": 4000, "provider": {"timeoutMs": wait}}
        settings = {
            "httpIdleTimeoutMs": 0,
            "retry": retry,
            # Why: without a default, pi carries muse's xhigh over to the next model on Ctrl+P.
            "defaultThinkingLevel": "medium",
            "modelThinkingLevels": {"local/" + MUSE: MUSE_EFFORT},
        }
        (home / "settings.json").write_text(json.dumps(settings))
        args = [
            "pi" if sys.platform == "darwin" else os.path.realpath(shutil.which("pi")),
            *(
                ["--models", ",".join("local/" + m for m in MODELS)]
                if interactive
                else ["--print"]
            ),
            "--no-session",
            "--offline",
            *(["--tools", tools] if tools else ["--no-tools"]),
            *(["--skill", str(skills[0])] if skills else ["--no-skills"]),
            "--no-extensions",
            "--no-mcp",
            "--no-context-files",
            "--no-prompt-templates",
            "--no-themes",
            "--no-approve",
            "--model",
            "local/" + model,
        ]
    else:
        config = {
            "enabled_providers": ["local"],
            "provider": {
                "local": {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "local",
                    "options": {"baseURL": url, "apiKey": token},
                    "models": {
                        model: {
                            "name": model,
                            **({"limit": MUSE_LIMITS} if model == MUSE else {}),
                        }
                    },
                }
            },
            "permission": {"*": "deny"},
            "autoupdate": False,
            "share": "disabled",
            "agent": {"title": {"disable": True}, "summary": {"disable": True}},
        }
        env.update(
            OPENCODE_PASSWORD=os.urandom(24).hex(),
            OPENCODE_CONFIG_CONTENT=json.dumps(config),
            OPENCODE_DISABLE_MODELS_FETCH="1",
            OPENCODE_DISABLE_AUTOUPDATE="1",
            OPENCODE_DISABLE_DEFAULT_PLUGINS="1",
            OPENCODE_DISABLE_PROJECT_CONFIG="1",
        )
        args = [
            "opencode",
            "run",
            "--format",
            "json",
            "--title",
            "local",
            "--model",
            "local/" + model,
        ]
    profile = f"""(version 1)
    (deny default)
    (allow process-exec process-fork sysctl-read file-read-metadata)
    (allow file-read* file-read-data
      (subpath "/private/var/db/dyld") (subpath "/private/var/db/icu")
      (subpath "/private/var/db/timezone") (literal "/private/etc/ssl/openssl.cnf")
      (subpath "/System/Library") (subpath "/usr") (subpath "/bin")
      (subpath "/opt/homebrew/Cellar") (subpath "/opt/homebrew/bin")
      (literal "/dev/urandom") (literal "/dev/random")
      (literal "/") (literal "/tmp") (literal "/var") (literal "/etc")
      (literal "/private") (literal "/private/tmp") (subpath "/Library/Apple"))
    (allow file-read* file-read-data file-write* (subpath {json.dumps(str(home))}) (literal "/dev/null"))
    (allow network-outbound (remote ip "localhost:{port}"))"""
    for d in skills:
        profile += f"(allow file-read* (subpath {json.dumps(str(d))}))"
    if work:
        # Why: Homebrew's git fails on an unreadable system config; that one file holds no secret.
        profile += f"(allow file-read* file-write* (subpath {json.dumps(str(work))}))"
        profile += '(allow file-read* (literal "/opt/homebrew/etc/gitconfig"))'
    for d in frozen:
        # Why: later rules win, so the work tree's own .git stays read-only too.
        profile += f"(allow file-read* (subpath {json.dumps(str(d))}))"
        profile += f"(deny file-write* (subpath {json.dumps(str(d))}))"
        if d.is_dir():
            # Why: commits need only these; hooks, config, worktrees/ and modules/ stay frozen.
            # shortcut: macOS only, bwrap cannot let a lock file into a read-only dir; Linux stays frozen.
            names = ("index", "HEAD", "ORIG_HEAD", "COMMIT_EDITMSG", "packed-refs")
            paths = [
                f"({kind} {json.dumps(str(d / n))})"
                for kind, ns in (
                    ("literal", [*names, *(n + ".lock" for n in names)]),
                    ("subpath", ("objects", "refs", "logs")),
                )
                for n in ns
            ]
            profile += f"(allow file-write* {' '.join(paths)})"
    if interactive and sys.platform == "darwin":
        # Why: the TUI needs raw mode on the caller's own terminal and nothing else under /dev.
        tty = json.dumps(os.ttyname(0))
        profile += f"(allow file-read-data file-write-data file-ioctl (literal {tty}))"

    def run(command, rules):
        boxed = (
            ["/usr/bin/sandbox-exec", "-p", rules, *command]
            if sys.platform == "darwin"
            else _bwrap(command, home, port, skills, work, frozen)
        )
        # Why: interactive pi keeps the terminal; bwrap --new-session still detaches it on Linux.
        pipe = None if interactive else subprocess.PIPE
        proc = stack.enter_context(
            subprocess.Popen(
                boxed,
                cwd=work or home,
                env=env,
                start_new_session=not interactive,
                stdin=pipe,
                stdout=pipe,
                stderr=None if interactive else subprocess.DEVNULL,
            )
        )

        def stop():
            if proc.poll() is None:
                with suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGKILL)

        stack.callback(stop)
        return proc

    if engine == "opencode":
        # Why: The private server chooses a port. Only its client needs that extra destination.
        service = run(
            ["opencode", "serve", "--stdio", "--port", "0"],
            profile + '(allow network-bind network-inbound (local ip "localhost:*"))',
        )
        if not select.select(
            [service.stdout], [], [], max(0, deadline - time.monotonic())
        )[0]:
            raise TimeoutError("worker deadline")
        url = json.loads(os.read(service.stdout.fileno(), 4096))["url"]
        local = urlsplit(url)
        if local.hostname != "127.0.0.1" or not local.port:
            raise RuntimeError("invalid private server")
        profile += f'(allow network-outbound (remote ip "localhost:{local.port}"))'
        args.extend(["--server", url])
    return run(args, profile)


@contextmanager
def _session(engine, target, timeout, model, interactive=False, work=None):
    """The boxed worker behind a relay that holds the hub key; yields (proc, relay)."""
    upstream = _upstream(target)
    if engine not in ("pi", "opencode") or model not in MODELS or not upstream:
        raise RuntimeError("invalid worker settings")
    if timeout <= 0:
        raise TimeoutError("worker deadline")
    if reason := box_error(engine):
        raise RuntimeError(reason)
    deadline = time.monotonic() + timeout
    darwin = sys.platform == "darwin"
    with (
        tempfile.TemporaryDirectory(
            dir="/private/tmp" if darwin else None
        ) as directory,
        (
            HTTPServer(("127.0.0.1", 0), _Relay)
            if darwin
            else socketserver.UnixStreamServer(
                str(Path(directory, "relay.sock")), _Relay
            )
        ) as server,
        ExitStack() as stack,
    ):
        server.upstream_url, server.key = upstream, _key()
        server.timeout, server.model = timeout, model
        server.success = server.used = server.closing = False
        server.interactive = interactive
        server.upstream = None
        server.record = _record
        server.usage = {}
        server.token = os.urandom(24).hex()
        threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True).start()
        try:
            proc = _launch(
                engine,
                Path(directory),
                server.server_port if darwin else _BOX_PORT,
                server.token,
                deadline,
                stack,
                model,
                interactive,
                work,
            )
            yield proc, server, deadline
        finally:
            server.closing = True
            if server.upstream:
                with suppress(OSError):
                    server.upstream.shutdown(socket.SHUT_RDWR)
            server.shutdown()


def ask(engine: str, port: int, prompt: str, timeout: float, model: str = MODEL) -> str:
    ask.last_usage = {}
    server = None
    try:
        with _session(engine, port, timeout, model) as (proc, server, deadline):
            out, _ = proc.communicate(
                prompt.encode(), timeout=deadline - time.monotonic()
            )
            if proc.returncode or not server.success:
                raise RuntimeError("worker failed")
            text = (
                out.decode().strip()
                if engine == "pi"
                else "".join(
                    e["part"]["text"]
                    for e in map(json.loads, out.splitlines())
                    if e["type"] == "text"
                )
            )
            if not text.strip():
                raise RuntimeError("empty worker response")
            return text
    except (TimeoutError, subprocess.TimeoutExpired):
        raise TimeoutError("worker deadline") from None
    except (OSError, KeyError, TypeError, ValueError):
        raise RuntimeError("invalid worker response") from None
    finally:
        if server:
            ask.last_usage = server.usage


def chat(target, model=MODEL):
    """Interactive pi in the same box as ask; returns pi's exit code."""
    if not os.isatty(0):
        raise SystemExit("soryu: chat needs a terminal; give a task such as code-1")
    work = Path.cwd().resolve()
    if not _exposable(work):
        print(
            f"soryu: {work} is home, above it, or holds secrets; pi gets an empty dir instead",
            file=sys.stderr,
        )
        work = None
    # Why: one request's upstream timeout; a 1M-token prefill takes minutes (NemoChonk ~30 min).
    with _session("pi", target, 3600, model, True, work) as (proc, _, _):
        return proc.wait()
