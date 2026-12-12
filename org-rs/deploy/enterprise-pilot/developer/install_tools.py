"""Install pinned native artifacts without running vendor installers or npm scripts."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile

LIB = Path(__file__).parent
BIN = Path("/usr/local/bin")
# The registry entries are the Linux dependencies named by the publishers' CLIs.
SOURCES = {
    "claude": "https://downloads.claude.ai/claude-code-releases/",
    "codex": "https://registry.npmjs.org/@openai/codex/-/codex-",
    "agy": "https://storage.googleapis.com/antigravity-public/antigravity-cli/",
    "grok": "https://x.ai/cli/unified/agent-host-",
    "muse": "https://lookaside.facebook.com/lookaside/muse/download/?channel=muse&",
    "opencode": "https://registry.npmjs.org/opencode-linux-",
}


def download(tool, version, artifact, path):
    url = artifact["url"]
    if not url.startswith(SOURCES[tool]) or version not in url:
        raise ValueError(f"{tool}: unexpected distribution")
    algorithm = "sha512" if "sha512" in artifact else "sha256"
    subprocess.run([
        "curl", "-q", "--fail", "--silent", "--show-error", "--location",
        "--proto", "=https", "--proto-redir", "=https", "--retry", "3",
        "--output", path, url,
    ], check=True)
    with path.open("rb") as source:
        actual = hashlib.file_digest(source, algorithm).hexdigest()
    if actual != artifact[algorithm]:
        raise ValueError(f"{tool}: {algorithm} mismatch")


def install(tool, arch, payload):
    target = BIN / tool
    if tool == "codex":
        # Preserve the published resource and sibling executable layout.
        cpu = {"amd64": "x86_64", "arm64": "aarch64"}[arch]
        root = Path("/opt/codex")
        root.mkdir()
        subprocess.run([
            "tar", "-xzf", payload, "-C", root, "--strip-components=3",
            "--no-same-owner", f"package/vendor/{cpu}-unknown-linux-musl",
        ], check=True)
        target.symlink_to(root / "bin/codex")
    elif tool in ("agy", "opencode"):
        member = "antigravity" if tool == "agy" else "package/bin/opencode"
        with target.open("xb") as out:
            subprocess.run(["tar", "-xOzf", payload, member], stdout=out, check=True)
    else:
        payload.replace(target)
    target.chmod(0o755)


def main(omit):
    pins = json.loads((LIB / "versions.json").read_text())
    if pins.keys() != SOURCES.keys() or not omit <= pins.keys():
        raise ValueError("unknown or missing tool")
    arch = subprocess.check_output(["dpkg", "--print-architecture"], text=True).strip()
    installed = {}
    for tool, spec in pins.items():
        artifact = spec.get(arch)
        if tool in omit or artifact is None:
            print(f"{tool}: omitted for {arch}", flush=True)
            continue
        version = spec["version"]
        print(f"{tool}: installing {version} for {arch}", flush=True)
        with tempfile.TemporaryDirectory() as directory:
            payload = Path(directory) / "payload"
            download(tool, version, artifact, payload)
            install(tool, arch, payload)
        installed[tool] = version
    (LIB / "installed.json").write_text(json.dumps(installed))


if __name__ == "__main__":
    main(set(filter(None, sys.argv[1].split(","))))
