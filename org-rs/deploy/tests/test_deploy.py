"""Check Compose without starting a service or loading an operator's .env."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


def render(path, *profiles):
    args = ["docker", "compose", "--env-file", os.devnull]
    for profile in profiles:
        args += ["--profile", profile]
    args += ["-f", str(path / "docker-compose.yml"), "config", "--format", "json"]
    return json.loads(subprocess.check_output(args, env={"PATH": os.environ["PATH"]}))


class DeployTests(unittest.TestCase):
    def test_minimal_by_default(self):
        for path, service in [(ROOT, "pod-org-host"), (ROOT / "enterprise-pilot", "pod-org-server")]:
            with self.subTest(path=path):
                config = render(path)
                self.assertEqual(list(config["services"]), [service])
                org = config["services"][service]
                self.assertEqual(org["ports"][0]["host_ip"], "127.0.0.1")
                self.assertNotIn("--bootstrap-token", org["command"])
                self.assertEqual(org["command"][-2:], ["--bootstrap-token-file", "/run/secrets/org_bootstrap"])
                self.assertEqual(org["secrets"][0]["source"], "org_bootstrap")
                self.assertTrue(config["secrets"]["org_bootstrap"]["file"].endswith("/secrets/bootstrap"))

    def test_gateway_is_internal_and_hosts_keep_their_own_storage(self):
        config = render(ROOT / "enterprise-pilot", "managed-hosts")
        services = config["services"]
        gateway = services["bifrost"]
        self.assertFalse(gateway.get("ports"))
        self.assertNotIn("org_ingress", gateway["networks"])
        self.assertTrue(config["networks"]["ai_gateway_internal"]["internal"])
        self.assertNotIn("ai_upstream_egress", services["pod-host-user1"]["networks"])
        self.assertEqual(services["pod-host-user1"]["ports"][0]["host_ip"], "127.0.0.1")
        self.assertFalse(any("container_name" in svc for svc in services.values()))

    def test_bootstrap_does_not_overwrite_a_pending_setup(self):
        with tempfile.TemporaryDirectory() as root:
            subprocess.run([ROOT / "prepare-bootstrap"], cwd=root, check=True, capture_output=True)
            path = Path(root) / "secrets" / "bootstrap"
            self.assertEqual(path.parent.stat().st_mode & 0o777, 0o700)
            first = path.read_bytes()
            self.assertEqual(len(first.strip()), 64)
            second = subprocess.run([ROOT / "prepare-bootstrap"], cwd=root, capture_output=True)
            self.assertNotEqual(second.returncode, 0)
            self.assertTrue(path.read_bytes() == first)


if __name__ == "__main__":
    unittest.main()
