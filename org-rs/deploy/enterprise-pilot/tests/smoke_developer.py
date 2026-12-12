"""Manual smoke for a locally built image and a disposable directory on LUKS."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import uuid

PILOT = Path(__file__).resolve().parents[1]
TAG = os.environ.get("POD_SMOKE_IMAGE", "pod-developer-host:local")
PREFIX = os.environ.get("POD_SMOKE_PREFIX", f"pod-developer-{uuid.uuid4().hex}")
STATE = (
    ".claude/.credentials.json", ".claude.json", ".codex/auth.json",
    ".gemini/oauth_creds.json", ".gemini/antigravity-cli/antigravity-oauth-token",
    ".config/gcloud/application_default_credentials.json", ".grok/auth.json",
    ".config/muse/auth.json", ".local/share/muse/session", ".config/opencode/config.json",
    ".local/share/opencode/auth.json", ".cache/opencode/models.json",
    ".local/share/keyrings/test", ".local/state/test", "workspace/test",
)


def compose(config, env, *profiles):
    command = ["docker", "compose", "--project-name", PREFIX, "--env-file", env, "-f", config]
    for profile in profiles:
        command += ["--profile", profile]
    return json.loads(subprocess.check_output(
        [*command, "config", "--format", "json"], cwd=PILOT,
    ))["services"]


def bind(source, target):
    return ["--mount", f"type=bind,source={source},target={target}"]


def probe(options, *args, refusal=None):
    name = f"{PREFIX}-{uuid.uuid4().hex[:10]}"
    lookup = ["docker", "container", "inspect", "-f", "{{.Created}} {{.Config.Labels}}", name]
    if subprocess.run(lookup, capture_output=True).returncode == 0:
        raise RuntimeError(f"container name already exists: {name}")
    result = subprocess.run([
        "docker", "run", "--rm", "--pull=never", "--name", name, "--network", "none",
        "--read-only", "--tmpfs", "/tmp:rw,nodev,nosuid,mode=1777", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", *options, TAG, *args,
    ], capture_output=True, text=True)
    if subprocess.run(lookup, capture_output=True).returncode == 0:
        raise RuntimeError(f"container was not removed: {name}")
    if refusal is None and result.returncode == 0:
        return result.stdout
    if refusal and result.returncode == 1 and refusal in result.stderr:
        return
    raise RuntimeError(f"{name} exited {result.returncode}: {result.stdout} {result.stderr}")


class Smoke(unittest.TestCase):
    def test_default_and_managed_services_stay_separate(self):
        base = ("docker-compose.yml", ".env.example")
        self.assertEqual(set(compose(*base)), {"pod-org-server", "bifrost"})
        managed = compose(*base, "managed-hosts")["pod-host-user1"]
        self.assertEqual(managed["environment"]["POD_ALLOW_RAW_MODELS"], "false")
        self.assertNotIn("build", managed)
        project = compose("compose.developer.yml", "developer.env.example", "developer-host")
        self.assertEqual(list(project), ["pod-host-developer"])
        service = project["pod-host-developer"]
        self.assertNotEqual(service["image"], managed["image"])
        self.assertEqual(service["user"], "10001:10001")
        self.assertEqual(service["cap_drop"], ["ALL"])
        self.assertIn("no-new-privileges:true", service["security_opt"])
        self.assertTrue(service["read_only"])
        self.assertEqual(service["ports"][0]["host_ip"], "127.0.0.1")
        self.assertEqual(set(service["environment"]), {"POD_DEVELOPER_ID", "POD_ORG_URL"})
        volumes = {v["target"]: v for v in service["volumes"]}
        self.assertEqual(set(volumes), {"/home/pod", "/opt/pod", "/run/pod"})
        for path, volume in volumes.items():
            self.assertEqual(volume["type"], "bind")
            self.assertFalse(volume["bind"].get("create_host_path", False))
            self.assertEqual(volume.get("read_only", False), path != "/home/pod")

    def test_six_official_binaries_as_the_image_user(self):
        probe(["--entrypoint", "sh"], "-ec", """
            test "$(id -u):$(id -g)" = 10001:10001
            test "$HOME" = /home/pod
            test -z "$(ls -A "$HOME")"
            test ! -e /opt/pod/clarp-host
            test ! -e /run/pod/host-token
            test ! -e /var/run/docker.sock
        """)
        result = probe(["--entrypoint", "check-tools"])
        print(result, end="")
        pins = json.loads((PILOT / "developer/versions.json").read_text())
        expected = [f"/usr/local/bin/{tool} {pin['version']}" for tool, pin in pins.items()]
        self.assertCountEqual(result.strip().splitlines(), expected)

    def test_missing_and_plaintext_homes_are_refused(self):
        probe([], "--check-home", refusal="private 0700 home")
        probe(["--tmpfs", "/home/pod:uid=10001,gid=10001,mode=0700"],
              "--check-home", refusal="unlocked LUKS device")

    def test_private_encrypted_homes_survive_container_replacement(self):
        # The parent stays 0700. Only the inner directory is writable by the
        # container UID, which creates and removes both disposable homes.
        with tempfile.TemporaryDirectory(dir=os.environ["POD_SMOKE_LUKS_DIR"]) as parent:
            scratch = Path(parent).resolve() / "homes"
            scratch.mkdir()
            scratch.chmod(0o733)
            fixture = [*bind(scratch, "/fixture"), "--entrypoint", "sh"]
            try:
                probe(fixture, "-ec", """
                    umask 077
                    for member in first second; do
                        mkdir "/fixture/$member"
                        echo "$member" > "/fixture/$member/.pod-member"
                    done
                """)
                first = bind(scratch / "first", "/home/pod")
                probe([*first, "-e", "POD_DEVELOPER_ID=second"],
                      "--check-home", refusal="does not belong")
                for member in ("first", "second"):
                    home = [*bind(scratch / member, "/home/pod"), "-e", f"POD_DEVELOPER_ID={member}"]
                    probe(home, "--check-home")
                    probe([*home, "--entrypoint", "sh"], "-ec", """
                        umask 077
                        for file do
                            test ! -e "$HOME/$file"
                            mkdir -p "$(dirname "$HOME/$file")"
                            echo "$POD_DEVELOPER_ID" > "$HOME/$file"
                        done
                    """, "write", *STATE)
                for member in ("first", "second"):
                    probe([*bind(scratch / member, "/home/pod"), "--entrypoint", "sh"],
                          "-ec", 'for file do test "$(cat "$HOME/$file")" = "$0"; done',
                          member, *STATE)
            finally:
                probe(fixture, "-ec", "rm -rf -- /fixture/first /fixture/second")


if __name__ == "__main__":
    if not os.environ.get("POD_SMOKE_LUKS_DIR"):
        sys.exit("Set POD_SMOKE_LUKS_DIR to a writable scratch directory on direct LUKS storage")
    unittest.main()
