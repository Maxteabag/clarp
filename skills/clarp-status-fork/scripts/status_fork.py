#!/usr/bin/env python3
"""Ask a Clarp agent for its status through a throwaway fork of its conversation.

The fork reuses Clarp's exact launch argv so it hits the agent's own prompt
cache, is limited to reads by a PreToolUse guard (a tool-call boundary with the
limits listed in SKILL.md), and is not persisted, so the agent itself is never
interrupted, queued behind, or changed. Supports Claude and Rust Host Codex agents.

  clarp-status-fork pebble [hobbles ...] [--question TEXT] [--json]
"""
import argparse
import concurrent.futures
import importlib.util
import json
import os
import re
import shlex
import subprocess
import sys
import time
import tomllib
from pathlib import Path

GUARD = Path(__file__).resolve().with_name("read_only_guard.py")
_rust_spec = importlib.util.spec_from_file_location("status_fork_rust_host", GUARD.with_name("rust_host.py"))
rust_host = importlib.util.module_from_spec(_rust_spec)
_rust_spec.loader.exec_module(rust_host)
DEFAULT_QUESTION = (
    "STATUS SNAPSHOT REQUEST from the user, answered by a read-only fork of you. "
    "Do not continue any work and do not call tools. In max 8 short lines: what you "
    "are working on right now, how far along (done / remaining), what is blocking, "
    "anything waiting on the user's decision, and ETA. Use times from the conversation. "
    "If unsure, say so.")


def with_facts(question, facts):
    return (f"{question}\n\nLIVE FACTS read from Clarp just now. They override what you "
            f"remember; where they differ, say so briefly:\n{facts}")


# Turn-streaming flags that do not shape the model request; everything else in
# Clarp's argv (model, effort, thinking display, plugin, MCP scope, persona
# prompt) must match the agent's own turns, or the prompt cache is not reused
# and every fork reloads the whole context.
_STREAM_FLAGS = {"--include-partial-messages", "--verbose"}
_STREAM_OPTS = {"--input-format", "--output-format"}


def launch_dir(saved):
    """The one directory both the settings check and the launch use.

    The agent's saved cwd must be an absolute path to an existing directory; it is
    resolved through symlinks. There is no fallback: launching anywhere else would
    inherit project settings that preflight() never examined.
    """
    path = Path(saved or "").expanduser()
    if not saved or not path.is_absolute():
        raise Refused(f"the agent's working directory {saved!r} is not an absolute path")
    try:
        real = path.resolve(strict=True)
    except (OSError, RuntimeError) as exc:
        raise Refused(f"the agent's working directory {saved} does not exist ({exc})")
    if not real.is_dir():
        raise Refused(f"the agent's working directory {saved} is not a directory")
    return path, real


# Verified with this skill: PreToolUse JSON deny, exit-2 blocking, --settings precedence.
MIN_CLAUDE = (2, 1, 285)
# `onFailure: "block"` (a hook that fails or times out blocks the call) starts here.
ON_FAILURE_BLOCK = (2, 1, 295)
GUARD_TIMEOUT_S = 10
READ_TOOLS = ("Read", "Grep", "Glob", "LS", "NotebookRead")


class Refused(Exception):
    """The fork cannot be guaranteed read-only here; nothing was launched."""


def claude_version(binary, env=None):
    proc = subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=30, env=env)
    parts = proc.stdout.split()[0].split(".") if proc.stdout.split() else []
    try:
        return tuple(int(p) for p in parts[:3])
    except ValueError:
        raise Refused(f"cannot read the Claude Code version from {proc.stdout.strip()!r}")


def guard_settings(version):
    """Settings that deny every non-read tool call at call time, failing closed.

    Not deny rules: a bare-tool or `Tool(*)` deny removes the tool from the
    model's context, which changes the request and loses the agent's prompt
    cache (measured: 214k of 424k tokens billed anew). A PreToolUse hook leaves
    the tool list alone and its deny wins over inherited allow rules.

    - `disableAllHooks: false` here outranks a `true` in user, project or local
      settings (--settings precedence); managed policy is refused in preflight().
    - Shell form `... || exit 2`: a guard that cannot start or crashes exits 2,
      which blocks a PreToolUse call on every supported version.
    - From ON_FAILURE_BLOCK, `onFailure: block` also blocks on a hook timeout.
      Before it, a timeout falls back to dontAsk, so preflight() refuses when
      any inherited rule pre-approves a non-read tool.
    """
    hook = {"type": "command", "timeout": GUARD_TIMEOUT_S,
            "command": f"{shlex.quote(sys.executable)} {shlex.quote(str(GUARD))} || exit 2"}
    if version >= ON_FAILURE_BLOCK:
        hook["onFailure"] = "block"
    return json.dumps({"disableAllHooks": False,
                       "hooks": {"PreToolUse": [{"matcher": "*", "hooks": [hook]}]}})


def _settings_files(cwd, alias=None, env=None):
    """Settings files the fork inherits, by layer: managed first.

    `cwd` is the resolved launch directory. Project settings are taken from every
    ancestor of it, and also of the unresolved `alias` path when it differs, so a
    symlinked path cannot hide settings on either side.
    """
    env = os.environ if env is None else env
    managed = Path(env.get("CLARP_STATUS_FORK_MANAGED_DIR", "/etc/claude-code"))
    files = [("managed", managed / "managed-settings.json"),
             *(("managed", p) for p in sorted((managed / "managed-settings.d").glob("*.json")))]
    user = Path(env.get("CLAUDE_CONFIG_DIR", Path.home() / ".claude")).expanduser()
    files += [("user", user / "settings.json"), ("user", user / "settings.local.json")]
    folders = []
    for start in (Path(cwd), Path(alias) if alias else None):
        if start is None:
            continue
        for folder in (start, *start.parents):
            for candidate in (folder, folder.resolve()):
                if candidate not in folders:
                    folders.append(candidate)
    for folder in folders:
        files += [("project", folder / ".claude/settings.json"),
                  ("project", folder / ".claude/settings.local.json")]
    return files


def preflight(binary, cwd, alias=None, env=None):
    """Refuse (raise Refused) unless the read-only guard is guaranteed to hold."""
    if not os.access(GUARD, os.R_OK):
        raise Refused(f"the read-only guard {GUARD} is missing or unreadable")
    version = claude_version(binary) if env is None else claude_version(binary, env)
    if version < MIN_CLAUDE:
        raise Refused(f"Claude Code {'.'.join(map(str, version))} is older than "
                      f"{'.'.join(map(str, MIN_CLAUDE))}, the oldest verified with the guard")
    for verdict, tool in (("deny", "Bash"), (None, "Read")):
        probe = subprocess.run([sys.executable, str(GUARD)], input=json.dumps({"tool_name": tool}),
                               capture_output=True, text=True, timeout=GUARD_TIMEOUT_S)
        out = probe.stdout.strip()
        got = json.loads(out)["hookSpecificOutput"]["permissionDecision"] if out else None
        if probe.returncode != 0 or got != verdict:
            raise Refused(f"the read-only guard failed its self-test on {tool}")
    for layer, path in _settings_files(cwd, alias, env):
        try:
            data = json.loads(path.read_text())
        except FileNotFoundError:
            continue
        except (OSError, json.JSONDecodeError) as exc:
            raise Refused(f"cannot read {layer} settings {path}: {exc}")
        if not isinstance(data, dict):
            raise Refused(f"{layer} settings {path} is not a JSON object")
        if layer == "managed" and (data.get("disableAllHooks") or data.get("allowManagedHooksOnly")):
            raise Refused(f"managed policy {path} disables or restricts hooks; the guard "
                          "would not run and managed settings cannot be overridden")
        allowed = (data.get("permissions") or {}).get("allow") or []
        writable = [r for r in allowed if not str(r).split("(")[0] in READ_TOOLS]
        if writable and version < ON_FAILURE_BLOCK:
            raise Refused(f"{layer} settings {path} pre-approve {writable[:3]}; before Claude "
                          f"Code {'.'.join(map(str, ON_FAILURE_BLOCK))} a timed-out guard "
                          "would let them run")
    return version


def fork_argv(cmd, question, version):
    """Turn an agent's turn argv into a one-shot, read-only, unsaved fork.

    The working directory stays the agent's: `--resume` finds the conversation
    by it, and it is part of the cached system prompt. The guard, not the
    directory, is what keeps the fork from changing anything.
    """
    out, skip = [], False
    for arg in cmd:
        if skip:
            skip = False
            continue
        if arg in _STREAM_OPTS:
            skip = True
            continue
        if arg in _STREAM_FLAGS:
            continue
        if arg == "--dangerously-skip-permissions":
            out += ["--permission-mode", "dontAsk"]
            continue
        out.append(arg)
    return out + ["--settings", guard_settings(version), "--fork-session",
                  "--no-session-persistence", "--output-format", "json", question]


def rust_fork_argv(agent, question, binary, env):
    saved, cwd = launch_dir(agent["cwd"])
    native = agent.get("native_id") or ""
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", native):
        raise Refused("the agent has no usable native conversation ID")
    model, effort = agent.get("model"), agent.get("effort")
    if agent["backend"] == "claude":
        cmd = [binary, "-p", "--dangerously-skip-permissions", "--strict-mcp-config"]
        if model:
            cmd += ["--model", model]
        if effort:
            cmd += ["--effort", effort]
        if persona := (agent.get("persona") or "").strip():
            cmd += ["--append-system-prompt", f"You are {persona}."]
        cmd += ["--resume", native]
        version = preflight(binary, cwd, alias=saved, env=env)
        return fork_argv(cmd, question, version), cwd

    # Codex has a native ephemeral fork. Keep the filesystem sandbox read-only
    # and remove shell, plugins and configured MCP tools at the request boundary.
    # An agent bound to a model provider of its own forks on that provider only:
    # its own Codex home (whose config.toml defines the provider, so it is read)
    # and the provider named on the command line.
    bound = own_provider(agent, env)
    cmd = [binary, "-a", "never", "exec", "--sandbox", "read-only", "fork",
           "--ephemeral", *([] if bound else ["--ignore-user-config"]), "--ignore-rules",
           "--disable", "shell_tool", "--disable", "plugins",
           "-c", "mcp_servers={}", "-c", 'web_search="disabled"',
           *(["-c", "model_provider=" + json.dumps(bound)] if bound else []),
           "--skip-git-repo-check", "--json"]
    if model:
        cmd += ["--model", model]
    if effort:
        cmd += ["-c", "model_reasoning_effort=" + json.dumps(effort)]
    return cmd + [native, "-"], cwd


def own_provider(agent, env):
    """The provider of an agent bound to one of its own, with CODEX_HOME set to its
    home in `env`; None for an agent that is not bound. Refused where the home's
    config.toml does not define that provider: the fork would run elsewhere."""
    home, provider = agent.get("codex_home") or "", agent.get("codex_provider") or ""
    if not home and not provider:
        return None
    if not home or not provider:
        raise Refused("the agent's binding to a provider of its own is incomplete")
    try:
        config = tomllib.loads((Path(home) / "config.toml").read_text())
    except (OSError, tomllib.TOMLDecodeError):
        raise Refused("the agent's Codex home has no readable config.toml") from None
    if provider not in (config.get("model_providers") or {}):
        raise Refused(f"the agent's Codex home does not define the provider {provider}")
    env["CODEX_HOME"] = home
    return provider


def fork_status(agent, question):
    if agent.get("words_withheld"):
        return {**agent, "ok": False, "seconds": 0.0,
                "error": f"refused, nothing launched: {agent.get('persona') or agent['session']} "
                         "is bound to a model provider of its own, and its words are not read "
                         "by other agents (feature bound_privacy). Its owner can let an agent "
                         "read it: clarp-admin agent provider --session <its session> "
                         "--reader <the agent>."}
    if agent["backend"] not in {"claude", "codex"}:
        return {**agent, "ok": False, "error": f"unsupported fork backend {agent['backend']}"}
    started = time.monotonic()
    env = {k: v for k, v in os.environ.items() if k not in (
        "CLAUDE_PWA_SESSION", "CLARP_SESSION", "CLAUDE_CODE_SESSION_ID",
        "CLAUDECODE", "CLAUDE_CODE_CHILD_SESSION", "CLARP_PROVIDER_TURN",
        "CLARP_PROVIDER_TURN_FILE",
        "CLARP_HOST_TOKEN", "CLARP_PUSH_CREDENTIAL", "CLARP_SOURCE_TOKEN", "CLARP_PEER_TOKEN")}
    codex = agent["backend"] == "codex"
    try:
        binary, turn_environment = rust_host.program_for(agent["backend"])
        env.update(turn_environment)
        argv, cwd = rust_fork_argv(agent, question, binary, env)
    except (Refused, rust_host.HostError, OSError, subprocess.SubprocessError) as exc:
        return {**agent, "ok": False, "seconds": 0.0, "error": f"refused, nothing launched: {exc}"}
    try:
        proc = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True,
                              input=question if codex else None, timeout=300)
    except subprocess.TimeoutExpired:
        return {**agent, "ok": False, "seconds": round(time.monotonic() - started, 1),
                "error": "the fork did not answer within 300 s"}
    except OSError as exc:
        return {**agent, "ok": False, "error": f"could not start the fork: {exc}"}
    result = codex_result(proc) if codex else fork_result(proc)
    return {**agent, **result, "seconds": round(time.monotonic() - started, 1)}


def codex_result(proc):
    answer, usage = "", None
    for line in proc.stdout.splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        item = event.get("item", {})
        if event.get("type") == "item.completed" and item.get("type") == "agent_message":
            answer = item.get("text", "")
        elif event.get("type") == "turn.completed":
            usage = event.get("usage", {})
        elif event.get("type") == "turn.failed":
            usage = None
    if proc.returncode != 0 or usage is None or not answer.strip():
        return {"ok": False, "error": f"Codex fork ended without an answer (exit {proc.returncode})"}
    reused = usage.get("cached_input_tokens", 0)
    return {"ok": True, "status": answer, "reused_tokens": reused,
            "new_tokens": max(0, usage.get("input_tokens", 0) - reused)}


def fork_result(proc):
    """ok only for exit 0 with a non-error, non-empty JSON result; failures carry 'error'."""
    detail = (proc.stderr or proc.stdout or "").strip()[-500:]
    try:
        data = json.loads(proc.stdout)
    except (json.JSONDecodeError, TypeError):
        return {"ok": False, "error": f"exit {proc.returncode}: {detail or 'no output'}"}
    if not isinstance(data, dict):
        return {"ok": False, "error": f"exit {proc.returncode}: unexpected output {detail[:200]}"}
    usage = data.get("usage") if isinstance(data.get("usage"), dict) else {}
    result = data.get("result") if isinstance(data.get("result"), str) else ""
    tokens = {"reused_tokens": usage.get("cache_read_input_tokens", 0),
              "new_tokens": usage.get("input_tokens", 0)
              + usage.get("cache_creation_input_tokens", 0)}
    if proc.returncode != 0 or data.get("is_error") or not result.strip():
        reason = result or data.get("subtype") or detail or "no answer"
        return {"ok": False, "error": f"exit {proc.returncode}: {reason}", **tokens}
    return {"ok": True, "status": result, **tokens}


def report(results):
    lines = []
    for r in results:
        head = f"## {r['persona']} ({r['session']})"
        if r["ok"]:
            lines.append(f"{head} · {r['seconds']}s · {r['reused_tokens'] // 1000}k reused,"
                         f" {r['new_tokens'] // 1000}k new\n{r['status']}\n")
        else:
            lines.append(f"{head}\nERROR: {r.get('error', 'unknown error')}\n")
    return "\n".join(lines)


def main(argv=None):
    ap = argparse.ArgumentParser(prog="clarp-status-fork", description=__doc__.splitlines()[0])
    ap.add_argument("agents", nargs="+", help="Clarp session slug or persona name")
    ap.add_argument("--question", default=DEFAULT_QUESTION)
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--no-facts", action="store_true", help="skip the live fact sheet")
    ap.add_argument("--show-facts", action="store_true", help="print the fact sheet only")
    args = ap.parse_args(argv)
    try:
        host, roster = rust_host.RustHost.discover()
        agents = []
        for name in args.agents:
            agent = rust_host.resolve(name, roster)
            if agent is None:
                raise rust_host.HostError(f"no local Rust Host agent matches {name!r}")
            if agent.get("words_withheld"):
                # Its facts are its words too: the Host refuses them to this turn.
                agent["facts"] = ""
            elif args.show_facts or not args.no_facts:
                agent["facts"] = rust_host.live_facts(host, roster, agent)
            else:
                agent["facts"] = ""
            agents.append(agent)
    except (rust_host.HostError, KeyError, OSError, subprocess.SubprocessError) as exc:
        ap.exit(2, f"clarp-status-fork: {exc}\n")
    if args.show_facts:
        for a in agents:
            print(f"## {a['persona']}\n{a['facts']}\n")
        return 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(agents)) as pool:
        results = list(pool.map(
            lambda a: fork_status(a, with_facts(args.question, a["facts"]) if a["facts"]
                                  else args.question), agents))
    print(json.dumps(results, ensure_ascii=False, indent=2) if args.json else report(results))
    return 0 if all(r["ok"] for r in results) else 1


if __name__ == "__main__":
    sys.exit(main())
