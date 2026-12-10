#!/usr/bin/env python3
"""Small model-facing adapter to the installed, authenticated Janitor CLI."""
import os
import shutil
import sys


def main() -> None:
    if len(sys.argv) < 3 or sys.argv[1] not in {"context", "review", "outcome"}:
        raise SystemExit("usage: janitor_run.py context RUN_ID | review RUN_ID [review flags]"
                         " | outcome RUN_ID --status worked|idle|failed --summary TEXT")
    action = "run-context" if sys.argv[1] == "context" else sys.argv[1]
    exe = "pod-admin" if shutil.which("pod-admin") else "clarp-admin"
    os.execvp(exe, [exe, "janitor", action, *sys.argv[2:]])


if __name__ == "__main__":
    main()
