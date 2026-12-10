#!/usr/bin/env python3
"""Spawn sub-agents that survive the parent Pod session being restarted.

    pod-sub-agent start NAME WORKDIR PROMPT_FILE [--model M] [--effort E] [--backend B] [--title T] [--pod-agent|--clarp-agent]
    pod-sub-agent fork NAME --task T|--task-file F [--count N] [--worktree REPO:BRANCH] [--cwd D]
                         [--backend B] [--model M] [--effort E] [--title T]
    pod-sub-agent status [NAME]
    pod-sub-agent stop NAME [--reason R]

Default mode: each sub-agent runs as its own systemd user unit
(clarp-sub-agent-NAME), outside the parent session's cgroup, as a raw
`claude -p` / `codex exec` process.

--pod-agent (alias --clarp-agent): the sub-agent is a real Pod helper agent (role helper,
parent = the calling session, cwd = WORKDIR) that the owner can open and steer. It is
sent the prompt as an agent-origin message and reports back the same way. A
small watcher unit keeps the background job alive until the helper reports.

fork: like --pod-agent, but the helper starts from the calling agent's own
conversation (``pod-admin agent fork``), so the task can be short. With
--count N it forks NAME-1..NAME-N with the same task.

In default mode the unit registers a background job of kind "worker" on the
parent session: a background process, with its log registered and streamed so
the apps can show the live tail. With --clarp-agent the helper itself is the
sub-agent; its watcher's job (kind "sub-agent", detail = helper session) only
mirrors it and is not counted as a second one.
"""
from __future__ import annotations

import argparse
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import threading
import time

DIR = pathlib.Path(os.environ.get("CLARP_SUB_AGENT_DIR", "/var/tmp/clarp-sub-agents"))
DEFAULT_MODEL = "claude-opus-5-5"


def owner_default(backend: str) -> str:
    """The owner's default model for a tool ([agents] <tool>_model in ~/.config/clarp/config.toml), as
    the Host gives an agent made without a model; empty where none is set. A plain worker runs its tool
    itself, not through the Host, so it reads the same setting."""
    try:
        import tomllib
        path = pathlib.Path.home() / ".config" / "clarp" / "config.toml"
        model = tomllib.loads(path.read_text()).get("agents", {}).get(f"{backend}_model", "")
    except (OSError, ValueError):
        return ""
    return model.strip() if isinstance(model, str) else ""
HEARTBEAT_SEC = 90
PROGRESS_SEC = 20
PROGRESS_MAX = 200
POLL_SEC = 30
WATCH_HEARTBEAT_SEC = 180
WATCH_BACKOFF_MAX_SEC = 180
CLARP_BACKENDS = ("claude", "codex", "grok", "agy-acp", "opencode", "deepseek")


def _backend_alias(value: str) -> str:
    return "agy-acp" if value in ("agy", "antigravity") else value
# A prompt longer than this many bytes is not inlined into the message; the helper is
# told to read the copied prompt file instead (argv and chat rows stay small).
INLINE_PROMPT_MAX = 60_000
# helper_state -> the background job's end: reported and done are success. A Rust Host
# shows a helper that reported mid-turn as running until that turn is over, so the job is
# held through a progress message and ends with the reporting turn. Archiving a
# helper before it reports ends the watcher without marking the work complete.
JOB_END = {"reported": "finish", "done": "finish", "failed": "fail", "abandoned": "fail",
           "archived": "fail"}


def _parent() -> str:
    return (
        os.environ.get("POD_SESSION")
        or os.environ.get("CLARP_SESSION")
        or os.environ.get("CLAUDE_PWA_SESSION")
        or ""
    )


def _which_tool(*names: str) -> str | None:
    """Resolve the first matching tool in PATH directory order (prefers earlier names in the same dir)."""
    for entry in os.environ.get("PATH", "").split(os.pathsep):
        if not entry:
            continue
        for name in names:
            candidate = os.path.join(entry, name)
            if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
                return candidate
    return None


def _bg(*args: str) -> str:
    """pod-agent-bg (fallback clarp-agent-bg), best effort: a sub-agent must run even if the Host is down."""
    exe = _which_tool("pod-agent-bg", "clarp-agent-bg")
    if not exe:
        return ""
    try:
        out = subprocess.run([exe, *args], capture_output=True, text=True, timeout=30,
                             env={**os.environ, "CLARP_BACKGROUND_WORKER_PID": str(os.getpid())})
        return out.stdout.strip() if out.returncode == 0 else ""
    except (OSError, subprocess.SubprocessError):
        return ""


def _command(backend: str, model: str, prompt: str) -> list[str]:
    if backend == "codex":
        return ["codex", "exec", "--dangerously-bypass-approvals-and-sandbox",
                *(["-m", model] if model else []), prompt]
    # stream-json so the log grows while the agent works; render() turns it
    # back into readable text.
    return ["claude", "-p", prompt, "--model", model or DEFAULT_MODEL,
            "--dangerously-skip-permissions", "--output-format", "stream-json", "--verbose",
            "--max-turns", "400"]


def _tool_summary(block: dict) -> str:
    args = block.get("input") if isinstance(block.get("input"), dict) else {}
    hint = next((str(args[k]) for k in ("command", "file_path", "path", "pattern",
                                         "description", "url", "query") if args.get(k)), "")
    hint = " ".join(hint.split())
    return f"→ {block.get('name') or 'tool'}" + (f": {hint[:160]}" if hint else "")


def render(backend: str, line: str) -> list[str]:
    """Readable log lines for one line of backend output.

    Claude's stream-json becomes its assistant text and one short line per
    tool call; anything that is not JSON (codex, errors) passes through.
    """
    line = line.rstrip("\n")
    if backend == "codex" or not line.startswith("{"):
        return [line] if line.strip() else []
    try:
        event = json.loads(line)
    except json.JSONDecodeError:
        return [line]
    if not isinstance(event, dict):
        return []
    if event.get("type") == "assistant":
        message = event.get("message") if isinstance(event.get("message"), dict) else {}
        out: list[str] = []
        for block in message.get("content") or []:
            if not isinstance(block, dict):
                continue
            if block.get("type") == "text" and str(block.get("text") or "").strip():
                out.append(str(block["text"]).rstrip())
            elif block.get("type") == "tool_use":
                out.append(_tool_summary(block))
        return out
    if event.get("type") == "result":
        status = "error" if event.get("is_error") else "done"
        return [f"[{status}] {event.get('num_turns', '?')} turns"]
    return []


def _progress_line(lines: list[str]) -> str:
    for text in reversed(lines):
        first = next((part.strip() for part in text.splitlines() if part.strip()), "")
        if first:
            return first[:PROGRESS_MAX]
    return ""


class AdminError(RuntimeError):
    pass


def _passthrough(identity: bool) -> list[str]:
    """What a unit this starts is given of this process's environment, as systemd-run options.

    The places it reads by value. The Host it reports to and the token of the agents' tools
    by name alone (``--setenv=NAME``: systemd-run takes the value from its own environment, so
    no token is on a command line), so that its tools present that token and never find the
    administrator's in the installer's file (#795). With ``identity``, also the turn that
    started it (CLARP_PROVIDER_TURN, or a Codex lane's turn file), so that the Host knows whose
    watcher it is; a worker that runs another agent's program is not given it.
    """
    by_value = ("PATH", "HOME", "CLARP_SHARE_DIR", "CLARP_CONFIG_DIR", "CLARP_CACHE_DIR",
                "CLAUDE_PWA_CONFIG", "CLAUDE_PWA_DB", "CLARP_SUB_AGENT_DIR")
    by_name = ("CLARP_HOST_ADDR", "CLARP_TOOL_TOKEN")
    if identity:
        by_name += ("CLARP_PROVIDER_TURN", "CLARP_PROVIDER_TURN_FILE")
    return ([f"--setenv={k}={os.environ[k]}" for k in by_value if os.environ.get(k)]
            + [f"--setenv={k}" for k in by_name if os.environ.get(k)])


def _admin(*args: str) -> dict:
    """Run pod-admin (fallback clarp-admin) and parse its JSON output."""
    exe = _which_tool("pod-admin", "clarp-admin")
    if not exe:
        raise AdminError("pod-admin is not on PATH")
    out = subprocess.run([exe, *args], capture_output=True, text=True,
                         timeout=360 if args[:2] == ("agent", "fork") else 60)
    if out.returncode != 0 and args[:2] == ("agent", "fork"):
        # A fork where some children failed still answers with every row.
        try:
            partial = json.loads(out.stdout or "")
            if isinstance(partial, dict) and isinstance(partial.get("children"), list):
                return partial
        except json.JSONDecodeError:
            pass
    if out.returncode != 0:
        detail = (out.stderr.strip().splitlines() or [f"exit {out.returncode}"])[-1]
        raise AdminError(f"pod-admin {args[0]} {args[1] if len(args) > 1 else ''}: {detail}")
    try:
        return json.loads(out.stdout or "{}")
    except json.JSONDecodeError as exc:
        raise AdminError(f"pod-admin returned no JSON: {out.stdout[:200]}") from exc


def _helper_message(name: str, helper: str, parent: str, workdir: pathlib.Path,
                    prompt_file: pathlib.Path) -> str:
    prompt = prompt_file.read_text()
    body = prompt if len(prompt.encode()) <= INLINE_PROMPT_MAX else (
        f"Your task is too long to inline. Read it in full from {prompt_file} first.")
    return (
        f"You are the Pod helper agent `{helper}` ({name}), working for `{parent}` "
        f"in {workdir}. Stay in that directory.\n\n{body}\n\n"
        "When you are finished (or blocked), send your final report to your parent "
        "in one message:\n"
        f"  pod-admin prompt --to {parent} --from {helper} --text \"<report>\"\n"
        "That message marks you reported. Do not message your parent for routine progress."
    )


def _live_helper(name: str) -> tuple[str, str] | None:
    """The session and backend of an earlier helper that is still live."""
    saved = DIR / f"{name}.session"
    if not saved.exists():
        return None
    session = saved.read_text().strip()
    try:
        row = _admin("agent", "helper-state", session)
    except AdminError:
        return None
    if row.get("role") != "helper" or row.get("archived_at"):
        return None
    return session, str(row.get("backend") or "")


def start_clarp_agent(a: argparse.Namespace, workdir: pathlib.Path, prompt: pathlib.Path,
                      model: str) -> int:
    """Create (or reuse) a Clarp helper agent, prompt it, and watch it."""
    parent = _parent()
    if not parent:
        sys.exit("--clarp-agent needs CLARP_SESSION (the parent session)")
    DIR.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(prompt, DIR / f"{a.name}.prompt.md")
    (DIR / f"{a.name}.title").write_text((a.title or f"Helper {a.name}") + "\n")
    (DIR / f"{a.name}.exit").unlink(missing_ok=True)
    try:
        existing = _live_helper(a.name)
        if existing:
            helper, backend = existing
            # The effort first: a refusal must leave the reused helper as it was, not 'running'.
            if a.effort:
                _check_effort(backend or _backend_of(helper), a.effort)
                _admin("model", "--effort", a.effort, "--session", helper)
            _admin("agent", "helper-state", helper, "running", "--from", parent)
        else:
            create = ["agent", "create", a.name, "--parent", parent, "--role", "helper",
                      "--cwd", str(workdir), "--backend", a.backend]
            if model:
                create += ["--model", model]
            if a.effort:
                create += ["--effort", a.effort]
            helper = str(_admin(*create).get("session") or "")
            if not helper:
                raise AdminError("agent create returned no session")
        (DIR / f"{a.name}.session").write_text(helper + "\n")
        _admin("prompt", "--to", helper, "--from", parent, "--text",
               _helper_message(a.name, helper, parent, workdir, DIR / f"{a.name}.prompt.md"))
    except AdminError as exc:
        print(f"pod-sub-agent: {exc}", file=sys.stderr)
        return 1
    _launch_watcher(a.name, helper, parent)
    return 0


def _launch_watcher(name: str, helper: str, parent: str) -> None:
    """The systemd unit that holds the sub-agent job until ``helper`` reports."""
    unit = f"clarp-sub-agent-{name}"
    log = DIR / f"{name}.log"
    if not shutil.which("systemd-run"):
        print(f"started helper {helper} (parent={parent}); no systemd, so no background job")
        return
    subprocess.run(["systemctl", "--user", "reset-failed", unit], capture_output=True)
    passthrough = _passthrough(identity=True)
    subprocess.run(["systemd-run", "--user", "--unit", unit, "--collect",
                    "-p", f"StandardOutput=file:{log}", "-p", f"StandardError=append:{log}",
                    *passthrough, sys.executable, str(pathlib.Path(__file__).resolve()),
                    "__watch", name, helper, parent], check=True)
    print(f"started helper {helper} (parent={parent}); open it in Clarp to steer it; "
          f"watcher {unit}; log: {log}")


def fork(a: argparse.Namespace) -> int:
    """Fork the calling agent into helper(s) that start from its conversation."""
    if not re.fullmatch(r"[A-Za-z0-9._-]+", a.name):
        sys.exit("name must be [A-Za-z0-9._-]")
    parent = _parent()
    if not parent:
        sys.exit("fork needs CLARP_SESSION (the agent to fork)")
    args = ["agent", "fork", a.name, "--from", parent]
    if a.task_file:
        args += ["--task-file", str(pathlib.Path(a.task_file).expanduser().resolve())]
    elif a.task:
        args += ["--task", a.task]
    else:
        sys.exit("fork needs --task or --task-file")
    # Without --backend the children take the parent's backend, so that is the one to check.
    _check_effort(a.backend or (_backend_of(parent) if a.effort else ""), a.effort)
    for flag, value in (("--count", a.count), ("--worktree", a.worktree), ("--cwd", a.cwd),
                        ("--backend", a.backend), ("--model", a.model), ("--effort", a.effort)):
        if value:
            args += [flag, str(value)]
    try:
        result = _admin(*args)
    except AdminError as exc:
        print(f"pod-sub-agent: {exc}", file=sys.stderr)
        return 1
    DIR.mkdir(parents=True, exist_ok=True)
    failed = 0
    for child in result.get("children") or []:
        name, helper = str(child.get("name") or ""), str(child.get("session") or "")
        if not helper:
            failed += 1
            print(f"pod-sub-agent: fork {name}: {child.get('error')} "
                  f"{child.get('message') or ''}".rstrip(), file=sys.stderr)
            continue
        (DIR / f"{name}.session").write_text(helper + "\n")
        # status lists sub-agents by their prompt file.
        (DIR / f"{name}.prompt.md").write_text(
            (pathlib.Path(a.task_file).expanduser().read_text() if a.task_file else a.task)
            + "\n")
        (DIR / f"{name}.title").write_text((a.title or f"Fork {name}") + "\n")
        (DIR / f"{name}.exit").unlink(missing_ok=True)
        print(f"forked {name} -> {helper} ({child.get('fork')}, cwd {child.get('cwd')})")
        _launch_watcher(name, helper, parent)
    return 1 if failed else 0


def _host_sse_config() -> tuple[str, str] | None:
    """Return `(base_url, bearer_token)` for Host SSE when configured via tool env."""
    addr = os.environ.get("CLARP_HOST_ADDR", "").strip()
    url = f"http://{addr}" if addr else os.environ.get("CLARP_SERVER_URL", "").strip()
    if not url:
        return None
    token = (os.environ.get("CLARP_TOOL_TOKEN") or os.environ.get("CLARP_AUTH_TOKEN") or "").strip()
    return url.rstrip("/"), token


def _wait_helper_event(helper: str, timeout_sec: float) -> bool:
    """Wait on Host SSE `/events?compact=1` for a roster/helper change on `helper`, up to
    `timeout_sec`. Returns True if an event arrived or the quiet interval elapsed cleanly, or
    False if SSE could not connect / disconnected early (caller should apply backoff)."""
    cfg = _host_sse_config()
    if not cfg:
        return False
    import http.client
    import socket
    from urllib.parse import urlparse

    base_url, token = cfg
    parsed = urlparse(base_url)
    host = parsed.hostname
    if not host:
        return False
    port = parsed.port or (443 if parsed.scheme == "https" else 80)
    conn_cls = http.client.HTTPSConnection if parsed.scheme == "https" else http.client.HTTPConnection
    headers = {"Accept": "text/event-stream"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    deadline = time.monotonic() + max(1.0, timeout_sec)
    conn = None
    try:
        conn = conn_cls(host, port, timeout=min(10.0, max(1.0, timeout_sec)))
        conn.request("GET", "/events?compact=1", headers=headers)
        resp = conn.getresponse()
        if resp.status != 200:
            return False
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return True
            if resp.fp and hasattr(resp.fp, "raw") and hasattr(resp.fp.raw, "_sock"):
                resp.fp.raw._sock.settimeout(remaining)
            elif conn.sock:
                conn.sock.settimeout(remaining)
            raw = resp.readline()
            if not raw:
                return False
            if not raw.startswith(b"data:"):
                continue
            payload = raw[5:].strip()
            if not payload:
                continue
            try:
                event = json.loads(payload)
            except json.JSONDecodeError:
                continue
            if not isinstance(event, dict):
                continue
            if event.get("type") == "agent-roster" and event.get("session") == helper:
                if event.get("kind") in ("helper-state", "archive-changed", "deleted"):
                    return True
    except (TimeoutError, socket.timeout):
        return True
    except OSError:
        return False
    finally:
        if conn is not None:
            try:
                conn.close()
            except OSError:
                pass


def watch(name: str, helper: str, parent: str, *, poll_sec: float = POLL_SEC,
          sleep=time.sleep, heartbeat_sec: float = WATCH_HEARTBEAT_SEC,
          backoff_max_sec: float = WATCH_BACKOFF_MAX_SEC,
          wait_event=_wait_helper_event) -> int:
    """Hold the sub-agent job until the helper reports, ends, or is archived.

    Prefers waiting on the Host SSE `/events` stream (waking immediately on helper-state or
    archive changes and heartbeating at most once per `heartbeat_sec`), falling back to bounded
    exponential backoff polling when SSE is unavailable.
    """
    title = (DIR / f"{name}.title").read_text().strip()
    handle = _bg(parent, "job-upsert", f"sub-agent-{name}", "sub-agent", title, helper)
    if handle:
        _bg(parent, "job-active", handle)
    state, misses = "", 0
    backoff = float(poll_sec)
    last_beat = 0.0
    use_sse = sleep is time.sleep and wait_event is not None
    while True:
        try:
            row = _admin("agent", "helper-state", helper)
            state = str(row.get("helper_state") or "")
            if row.get("archived_at") and state not in JOB_END:
                state = "archived"
            misses = 0
        except AdminError as exc:
            # The Host restarting is normal; a helper that stays gone is not.
            misses += 1
            if misses >= 20:
                state = "abandoned"
                print(f"helper {helper} unreachable: {exc}", file=sys.stderr)
        if state in JOB_END:
            break
        now = time.monotonic()
        if handle and (last_beat == 0.0 or (now - last_beat) >= heartbeat_sec):
            _bg(parent, "job-heartbeat", handle)
            last_beat = now
        if use_sse and wait_event(helper, heartbeat_sec):
            backoff = float(poll_sec)
            continue
        sleep(backoff)
        backoff = min(backoff * 2.0, float(backoff_max_sec))
    ok = JOB_END[state] == "finish"
    if handle:
        if ok:
            _bg(parent, "job-finish", handle)
        else:
            _bg(parent, "job-fail", handle, f"helper {helper} {state}")
    (DIR / f"{name}.exit").write_text(f"{0 if ok else 1}\n")
    return 0 if ok else 1


def run(name: str, backend: str, model: str, parent: str) -> int:
    """Body of the systemd unit: register the job, heartbeat it, run, finish it.

    This is a background process, not a sub-agent: kind "worker". Its stdout
    is the log file, registered on the job so the apps can show the tail, and
    the backend's output is rendered into it line by line as it arrives.
    """
    title = (DIR / f"{name}.title").read_text().strip()
    handle = _bg(parent, "job-upsert", f"sub-agent-{name}", "worker", title, name) if parent else ""
    stop = threading.Event()
    latest = {"line": "", "sent": ""}
    if handle:
        _bg(parent, "job-active", handle)
        _bg(parent, "job-log", handle, str((DIR / f"{name}.log").resolve()))

        def beat() -> None:
            waited = 0
            while not stop.wait(PROGRESS_SEC):
                waited += PROGRESS_SEC
                line = latest["line"]
                if line and line != latest["sent"]:
                    latest["sent"] = line
                    _bg(parent, "job-progress", handle, line)
                if waited >= HEARTBEAT_SEC:
                    waited = 0
                    _bg(parent, "job-heartbeat", handle)
        threading.Thread(target=beat, daemon=True).start()
    prompt = (DIR / f"{name}.prompt.md").read_text()
    proc = subprocess.Popen(_command(backend, model, prompt), stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, text=True, bufsize=1, errors="replace")
    assert proc.stdout is not None
    for raw in proc.stdout:
        lines = render(backend, raw)
        if lines:
            print("\n".join(lines), flush=True)
            latest["line"] = _progress_line(lines) or latest["line"]
    rc = proc.wait()
    stop.set()
    if handle:
        if rc == 0:
            _bg(parent, "job-finish", handle)
        else:
            _bg(parent, "job-fail", handle, f"sub-agent exited {rc}")
    (DIR / f"{name}.exit").write_text(f"{rc}\n")
    return rc


def _backend_of(session: str) -> str:
    """An agent's backend, from `clarp-admin model --session` (its show form); '' when it
    cannot be read, and then the Host's own refusal of a separate effort still applies."""
    try:
        return str(_admin("model", "--session", session).get("backend") or "")
    except AdminError:
        return ""


def _check_effort(backend: str, effort) -> None:
    """--effort is a separate setting except on AGY, whose model id carries it."""
    if effort and backend == "agy":
        sys.exit("--effort is part of the model id on agy: pass e.g. --model claude-opus-5-5-high")


def start(a: argparse.Namespace) -> int:
    if not re.fullmatch(r"[A-Za-z0-9._-]+", a.name):
        sys.exit("name must be [A-Za-z0-9._-]")
    workdir, prompt = pathlib.Path(a.workdir).expanduser(), pathlib.Path(a.prompt_file).expanduser()
    if not workdir.is_dir():
        sys.exit(f"no such workdir: {workdir}")
    if not prompt.is_file() or not prompt.read_text().strip():
        sys.exit(f"empty prompt file: {prompt}")
    _check_effort(a.backend, a.effort)
    if a.effort and not a.clarp_agent:
        sys.exit("--effort needs --clarp-agent (it is set on the helper agent)")
    if a.clarp_agent:
        model = a.model if a.model is not None else ("" if a.backend != "claude" else DEFAULT_MODEL)
        return start_clarp_agent(a, workdir.resolve(), prompt, model)
    if a.backend not in ("claude", "codex"):
        sys.exit("without --clarp-agent, --backend must be claude or codex")
    if not shutil.which("systemd-run"):
        print("needs systemd (Linux); on macOS use launchctl submit", file=sys.stderr)
        return 3
    model = a.model if a.model is not None else (owner_default("codex") if a.backend == "codex" else DEFAULT_MODEL)
    DIR.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(prompt, DIR / f"{a.name}.prompt.md")
    (DIR / f"{a.name}.title").write_text((a.title or f"Sub-agent {a.name}") + "\n")
    (DIR / f"{a.name}.exit").unlink(missing_ok=True)
    (DIR / f"{a.name}.session").unlink(missing_ok=True)
    unit = f"clarp-sub-agent-{a.name}"
    subprocess.run(["systemctl", "--user", "reset-failed", unit], capture_output=True)
    log = DIR / f"{a.name}.log"
    passthrough = _passthrough(identity=False)
    subprocess.run(["systemd-run", "--user", "--unit", unit, "--collect",
                    "-p", f"WorkingDirectory={workdir}",
                    "-p", f"StandardOutput=file:{log}", "-p", f"StandardError=append:{log}",
                    *passthrough, sys.executable, str(pathlib.Path(__file__).resolve()),
                    "__run", a.name, a.backend, model, _parent()], check=True)
    print(f"started {unit} (parent={_parent() or 'none'}); log: {log}")
    return 0


def status(a: argparse.Namespace) -> int:
    rows = sorted(DIR.glob("*.prompt.md")) if DIR.is_dir() else []
    shown = 0
    for f in rows:
        n = f.name[: -len(".prompt.md")]
        if a.name and n != a.name:
            continue
        state = subprocess.run(["systemctl", "--user", "is-active", f"clarp-sub-agent-{n}"],
                               capture_output=True, text=True).stdout.strip()
        exit_file = DIR / f"{n}.exit"
        log = DIR / f"{n}.log"
        session = DIR / f"{n}.session"
        helper = f" helper={session.read_text().strip()}" if session.exists() else ""
        print(f"{n:<28} {state:<9} exit={exit_file.read_text().strip() if exit_file.exists() else '-':<4} "
              f"log={log.stat().st_size if log.exists() else 0}B{helper}")
        shown += 1
    if not shown:
        print("no sub-agents")
    return 0


def main(argv: list[str]) -> int:
    if argv[:1] == ["__run"]:
        return run(*argv[1:5])
    if argv[:1] == ["__watch"]:
        return watch(*argv[1:4])
    p = argparse.ArgumentParser(prog="pod-sub-agent", description=__doc__.splitlines()[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("start")
    s.add_argument("name"); s.add_argument("workdir"); s.add_argument("prompt_file")
    s.add_argument("--model")
    s.add_argument("--backend", type=_backend_alias, choices=CLARP_BACKENDS, default="claude")
    s.add_argument("--effort", help="reasoning effort where supported by the helper's backend")
    s.add_argument("--title")
    s.add_argument("--pod-agent", "--clarp-agent", dest="clarp_agent", action="store_true",
                   help="run as a Pod helper agent the owner can open and steer")
    f = sub.add_parser("fork", help="fork this agent: helpers that start from its conversation")
    f.add_argument("name"); f.add_argument("--task"); f.add_argument("--task-file")
    f.add_argument("--count", type=int); f.add_argument("--worktree", help="REPO:BRANCH")
    f.add_argument("--cwd")
    f.add_argument("--backend", type=_backend_alias, choices=CLARP_BACKENDS)
    f.add_argument("--model"); f.add_argument("--title")
    f.add_argument("--effort", help="reasoning effort for every child where supported")
    st = sub.add_parser("status"); st.add_argument("name", nargs="?")
    sp = sub.add_parser("stop", help="stop a sub-agent: a helper's running turn and its unit")
    sp.add_argument("name")
    sp.add_argument("--reason", help="why, recorded with a helper's Stop")
    a = p.parse_args(argv)
    if a.cmd == "start":
        return start(a)
    if a.cmd == "fork":
        return fork(a)
    if a.cmd == "status":
        return status(a)
    return stop(a)


def _stop_refused(helper: str, why: str) -> int:
    print(f"pod-sub-agent: the helper {helper or '(none)'} was not stopped: {why}; "
          "its watcher is left running", file=sys.stderr)
    return 1


def stop(a: argparse.Namespace) -> int:
    """Stop a sub-agent. A worker is stopped by its unit. A Clarp helper (``NAME.session``) is
    stopped through the Host first, as the caller's Stop with its reason, and its watcher only
    once the Host said the Stop held the helper's queue; otherwise nothing more is done."""
    unit = f"clarp-sub-agent-{a.name}"
    saved = DIR / f"{a.name}.session"
    if not saved.exists():
        return subprocess.run(["systemctl", "--user", "stop", unit]).returncode
    helper = saved.read_text().strip()
    if not helper:
        return _stop_refused("", f"{saved} names no helper")
    parent = _parent()
    if not parent:
        # Without the caller's session the Stop would be recorded as the user's.
        return _stop_refused(helper, "CLARP_SESSION (your own session) is not set")
    try:
        row = _admin("agent", "helper-state", helper)
        mine = _admin("agent", "helper-state", parent)
    except AdminError as exc:
        return _stop_refused(helper, str(exc))
    if row.get("role") != "helper" or row.get("archived_at"):
        return _stop_refused(helper, f"{saved} names no live helper (a stale name)")
    if not mine.get("agent_id") or row.get("parent_agent_id") != mine.get("agent_id"):
        return _stop_refused(helper, f"it is not a helper of {parent}")
    try:
        answer = _admin("stop", "--session", helper, "--reason",
                        a.reason or f"stopped by its parent (pod-sub-agent stop {a.name})",
                        "--from", parent)
    except AdminError as exc:
        return _stop_refused(helper, str(exc))
    if answer.get("ok") is not True or answer.get("queue_paused") is not True:
        return _stop_refused(helper, f"the Host's answer does not say its queue is held: "
                                     f"{json.dumps(answer, sort_keys=True)[:300]}")
    ended = "its turn was stopped" if answer.get("terminated") else "no turn of it was running"
    by = answer.get("stop_actor") or "?"
    if not answer.get("stop_actor_verified"):
        by += " (unverified)"
    print(f"stopped helper {helper} as {by}: {ended}; its queue is held until "
          f"pod-admin resume --session {helper} --from {parent}")
    out = subprocess.run(["systemctl", "--user", "stop", unit], capture_output=True, text=True)
    if out.returncode != 0 and "not loaded" not in out.stderr:
        print(out.stderr.strip(), file=sys.stderr)
        return out.returncode
    return 0

if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
