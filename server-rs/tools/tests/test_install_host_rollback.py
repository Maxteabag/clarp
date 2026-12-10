"""install-host keeps the last release that ran steady and rolls back to it (issue 853).

Every run here installs into a disposable home of its own. systemctl, journalctl, curl and
coredumpctl are stand-ins on the front of the path, so no live install, unit or data is touched:
each test checks that before it runs install-host.
"""
import hashlib
import json
import os
import pathlib
import shutil
import sqlite3
import subprocess
import time

import pytest

ROOT = pathlib.Path(__file__).resolve().parents[3]
INSTALL_HOST = ROOT / "server-rs/tools/install-host"

SYSTEMCTL = """#!/bin/sh
# Stand-in systemctl: records each call, answers `show` from files in $STANDIN.
echo "$*" >> "$STANDIN/systemctl.log"
case "$*" in
    *"show clarp-host.service -p NRestarts --value"*) cat "$STANDIN/restarts" ;;
    *"show clarp-host.service -p ActiveState --value"*) echo active ;;
    *"-p LoadState"*) echo not-found ;;
    *is-active*) echo inactive ;;
    *is-enabled*) echo disabled ;;
esac
exit 0
"""
CURL = """#!/bin/sh
# Stand-in curl: the Host answers, and has opened every agent: as a Host from before issue 935
# answers /host/start once its start is done.
echo '{"agents": 0, "opening": 0, "broken": 0}'
"""
COREDUMPCTL = """#!/bin/sh
# Stand-in coredumpctl: lists what $STANDIN/cores holds.
echo "$*" >> "$STANDIN/coredumpctl.log"
[ -s "$STANDIN/cores" ] || exit 1
cat "$STANDIN/cores"
"""
CLAUDE = """#!/bin/sh
echo "--thinking-display: expected one of summarized, omitted"
"""


class Machine:
    """A disposable home with stand-ins for systemd, and builds to install from."""

    def __init__(self, base: pathlib.Path):
        self.base = base
        self.home = base / "home"
        self.standin = base / "standin"
        self.share = self.home / ".local/share/clarp-host"
        self.units = self.home / ".config/systemd/user"
        self.releases = self.share / "releases"
        for path in (self.home, self.standin):
            path.mkdir(parents=True)
        for name, text in (("systemctl", SYSTEMCTL), ("journalctl", "#!/bin/sh\nexit 0\n"),
                           ("curl", CURL), ("coredumpctl", COREDUMPCTL), ("claude", CLAUDE)):
            (self.standin / name).write_text(text)
            (self.standin / name).chmod(0o755)
        (self.standin / "restarts").write_text("0\n")
        skills = base / "skills"
        skills.mkdir()
        (skills / "manifest.json").write_text("{}\n")
        self.skills = skills
        self.env = {
            "HOME": str(self.home),
            "XDG_DATA_HOME": str(self.home / ".local/share"),
            "XDG_CONFIG_HOME": str(self.home / ".config"),
            "PATH": f"{self.standin}:/usr/local/bin:/usr/bin:/bin",
            "STANDIN": str(self.standin),
            "LANG": "C.UTF-8",
        }

    def build(self, letter: str) -> str:
        """A build whose binaries say which one they are; returns its version."""
        commit = letter * 40
        dist = self.base / f"dist-{letter}"
        dist.mkdir()
        sums = []
        for binary in ("clarp-host", "clarp-shim"):
            text = f"#!/bin/sh\necho {binary} {letter}\n".encode()
            (dist / binary).write_bytes(text)
            (dist / binary).chmod(0o755)
            sums.append(f"{hashlib.sha256(text).hexdigest()}  {binary}\n")
        (dist / "SHA256SUMS").write_text("".join(sums))
        (dist / "COMMIT").write_text(commit + "\n")
        return commit[:12]

    def run(self, *args: str, check: bool = True) -> subprocess.CompletedProcess:
        # Nothing runs unless every systemd command it can reach is a stand-in and every path is here.
        for name in ("systemctl", "journalctl", "curl", "coredumpctl"):
            assert shutil.which(name, path=self.env["PATH"]) == str(self.standin / name)
        for key in ("HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME"):
            assert self.env[key].startswith(str(self.base))
        done = subprocess.run(["bash", str(INSTALL_HOST), *args], env=self.env, capture_output=True,
                              text=True, timeout=120)
        if check:
            assert done.returncode == 0, done.stdout + done.stderr
        return done

    def install(self, letter: str) -> subprocess.CompletedProcess:
        return self.run("--from", str(self.base / f"dist-{letter}"), "--skills-from", str(self.skills),
                        "--claude", str(self.standin / "claude"),
                        "--seats-tool", "off", "--whisper", "off", "--speech-keys", "off",
                        "--push-keys", "off", "--push-relay", "off", "--start")

    def backdate(self, minutes: int):
        """The release installed now has been current for this many minutes."""
        current = self.releases / "current"
        lines = current.read_text().splitlines()
        since = int(time.time()) - minutes * 60
        current.write_text("\n".join(f"since={since}" if line.startswith("since=") else line
                                     for line in lines) + "\n")

    def kept(self):
        return sorted(p.name for p in self.releases.iterdir() if p.is_dir())

    def steady(self):
        record = self.releases / "steady"
        if not record.exists():
            return None
        return next(line[8:] for line in record.read_text().splitlines() if line.startswith("version="))

    def running_binary(self) -> str:
        return (self.share / "bin/clarp-host").read_text()


@pytest.fixture
def machine(tmp_path):
    return Machine(tmp_path)


def builds(machine, letters):
    return {letter: machine.build(letter) for letter in letters}


def test_the_steady_release_survives_two_installs_and_the_rollback_starts_it(machine):
    v = builds(machine, "abcd")
    machine.install("a")
    machine.backdate(31)
    said = machine.install("b").stdout
    assert f"{v['a']} ran steady for 31 minutes" in said
    assert machine.steady() == v["a"]

    # Two installs after it, neither of which ran long enough to be judged: a is kept all along.
    machine.install("c")
    assert machine.kept() == sorted([v["a"], v["b"], v["c"]])
    said = machine.install("d").stdout
    assert "not judged yet" in said
    assert machine.kept() == sorted([v["a"], v["c"], v["d"]]), "b is neither current, previous nor steady"
    assert machine.steady() == v["a"]
    assert "echo clarp-host d" in machine.running_binary()

    calls_before = (machine.standin / "systemctl.log").read_text().count("restart clarp-host.service")
    said = machine.run("--rollback").stdout
    assert f"rolled back: left {v['d']}, started {v['a']}" in said
    assert "echo clarp-host a" in machine.running_binary()
    assert "echo clarp-shim a" in (machine.share / "bin/clarp-shim").read_text()
    assert (machine.share / "data/DEPLOYED_VERSION").read_text().strip() == v["a"]
    unit = (machine.units / "clarp-host.service").read_text()
    assert unit == (machine.releases / v["a"] / "clarp-host.service").read_text()
    assert f"releases/{v['a']}/skills" in unit
    log = (machine.standin / "systemctl.log").read_text()
    assert log.count("restart clarp-host.service") == calls_before + 1
    # The release started is the one on record as current now.
    assert f"version={v['a']}" in (machine.releases / "current").read_text()

    # The copy every install leaves rolls back as well: here, a is installed and steady, so it refuses.
    copy = machine.share / "libexec/install-host"
    assert copy.exists()
    done = subprocess.run(["bash", str(copy), "--rollback"], env=machine.env, capture_output=True,
                          text=True, timeout=60)
    assert done.returncode == 1
    assert "is the one installed now" in done.stderr


def test_a_rollback_with_no_steady_release_refuses_and_changes_nothing(machine):
    builds(machine, "ab")
    machine.install("a")
    machine.install("b")
    before = machine.running_binary()
    restarts = (machine.standin / "systemctl.log").read_text().count("restart")
    done = machine.run("--rollback", check=False)
    assert done.returncode == 1
    assert "no release is known to have run steady" in done.stderr
    assert "Nothing was changed" in done.stderr
    assert machine.running_binary() == before
    assert (machine.standin / "systemctl.log").read_text().count("restart") == restarts


def test_a_release_that_restarted_is_not_steady(machine):
    v = builds(machine, "ab")
    machine.install("a")
    machine.backdate(45)
    (machine.standin / "restarts").write_text("3\n")
    said = machine.install("b").stdout
    assert f"{v['a']} did not run steady" in said
    assert "restarts 0 at its start and 3 now" in said
    assert machine.steady() is None


def test_a_release_with_a_core_dump_is_not_steady(machine):
    v = builds(machine, "ab")
    machine.install("a")
    machine.backdate(45)
    (machine.standin / "cores").write_text(
        "Wed 2026-11-25 16:55:25 CET 2867829 1000 1000 SIGBUS present /x/clarp-host 262.3M\n")
    said = machine.install("b").stdout
    assert f"{v['a']} did not run steady" in said
    assert "core dumps since: 1" in said
    assert "COREDUMP_USER_UNIT=clarp-host.service" in (machine.standin / "coredumpctl.log").read_text()
    assert machine.steady() is None


def test_judge_says_how_long_is_left(machine):
    v = builds(machine, "a")
    machine.install("a")
    machine.backdate(10)
    assert f"{v['a']} has run 10 of 30 minutes: not judged yet" in machine.run("--judge").stdout
    machine.backdate(30)
    assert f"{v['a']} ran steady for 30 minutes" in machine.run("--judge").stdout
    record = (machine.releases / "steady").read_text()
    assert "restarts_at_start=0" in record and "core_dumps=0" in record
    assert os.stat(machine.releases / "steady").st_mode & 0o077 == 0


def test_pre_upgrade_db_backup_snapshots_stores_and_retains_last_three(machine):
    builds(machine, "abcd")
    data = machine.share / "data"
    (data / "agents/a1").mkdir(parents=True)
    manual = data / "backups/backup-manual"
    manual.mkdir(parents=True)
    (manual / "keep.txt").write_text("manual")

    def seed(rel: str, val: str):
        conn = sqlite3.connect(str(data / rel))
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("CREATE TABLE IF NOT EXISTS t (k TEXT PRIMARY KEY, v TEXT)")
        conn.execute("INSERT OR REPLACE INTO t (k, v) VALUES ('ver', ?)", (val,))
        conn.commit()
        conn.close()

    for rel in ("fleet.db", "playback-receipts.sqlite", "accepted.db", "agents/a1/log.db"):
        seed(rel, "v0")

    paths = []
    for idx, letter in enumerate("abcd", start=1):
        seed("fleet.db", f"before-{letter}")
        out = machine.install(letter).stdout
        line = next((l for l in out.splitlines() if l.startswith("pre-upgrade backup: ")), None)
        assert line is not None, out
        snap = pathlib.Path(line.split("pre-upgrade backup: ", 1)[1].strip())
        assert snap.is_dir(), snap
        paths.append(snap)
        time.sleep(0.01)

    backups = data / "backups"
    pre_upgrades = sorted(p for p in backups.iterdir() if p.is_dir() and p.name.startswith("pre-upgrade-"))
    assert len(pre_upgrades) == 3, pre_upgrades
    assert not paths[0].exists(), "oldest pre-upgrade snapshot should be pruned"
    assert pre_upgrades == paths[1:], (pre_upgrades, paths)
    assert (manual / "keep.txt").read_text() == "manual"

    latest = pre_upgrades[-1]
    assert os.stat(latest).st_mode & 0o777 == 0o700
    manifest_path = latest / "manifest.json"
    assert os.stat(manifest_path).st_mode & 0o777 == 0o600
    manifest = json.loads(manifest_path.read_text())
    assert manifest["format"] == 2
    assert manifest["includes_files"] is False
    rels = {entry["relpath"]: entry for entry in manifest["databases"]}
    assert set(rels) == {"fleet.db", "playback-receipts.sqlite", "accepted.db", "agents/a1/log.db"}
    for rel, entry in rels.items():
        fp = latest / rel
        assert os.stat(fp).st_mode & 0o777 == 0o600
        raw = fp.read_bytes()
        assert len(raw) == entry["bytes"]
        assert hashlib.sha256(raw).hexdigest() == entry["sha256"]
        assert entry["integrity"] == "ok"

    conn = sqlite3.connect(str(latest / "fleet.db"))
    assert conn.execute("SELECT v FROM t WHERE k = 'ver'").fetchone()[0] == "before-d"
    conn.close()


def test_install_host_writes_primary_pod_cli_wrappers_and_silent_clarp_aliases(machine):
    builds(machine, "a")
    # Seed an unrelated user binary in ~/.local/bin to prove install-host never clobbers it.
    local_bin = machine.home / ".local/bin"
    local_bin.mkdir(parents=True, exist_ok=True)
    custom = local_bin / "pod-memory"
    custom.write_text("#!/bin/sh\necho custom-user-tool\n")
    custom.chmod(0o755)

    out = machine.run(
        "--from", str(machine.base / "dist-a"),
        "--skills-from", str(machine.skills),
        "--claude", str(machine.standin / "claude"),
        "--seats-tool", "off", "--whisper", "off", "--speech-keys", "off",
        "--push-keys", "off", "--push-relay", "off", "--files-only",
    ).stdout
    assert "the agents' own tools: 15 names" in out

    suffixes = (
        "admin", "goal", "sub-agent", "agent-artifacts", "agent-bg", "agent-tasks",
        "media-publish", "story", "memory", "status-fork", "adopt", "tui",
        "message-watch", "podcast-history", "github-workflow-artifact",
    )
    tools = machine.share / "tools"
    assert not (tools / "pod").exists(), "never install a bare `pod` binary (CocoaPods collision)"
    assert not (local_bin / "pod").exists(), "never install a bare `pod` binary (CocoaPods collision)"

    for suffix in suffixes:
        pod_tool = tools / f"pod-{suffix}"
        clarp_tool = tools / f"clarp-{suffix}"
        assert pod_tool.is_file() and os.access(pod_tool, os.X_OK), pod_tool
        assert clarp_tool.is_symlink() and os.readlink(clarp_tool) == f"pod-{suffix}", clarp_tool

        clarp_bin = local_bin / f"clarp-{suffix}"
        assert clarp_bin.is_file() and os.access(clarp_bin, os.X_OK), clarp_bin
        assert "# managed-by-clarp" in clarp_bin.read_text()

        pod_bin = local_bin / f"pod-{suffix}"
        if suffix == "memory":
            assert pod_bin.read_text() == "#!/bin/sh\necho custom-user-tool\n"
        else:
            assert pod_bin.is_file() and os.access(pod_bin, os.X_OK), pod_bin
            assert "# managed-by-clarp" in pod_bin.read_text()
