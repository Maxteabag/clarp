"""Offline checks for the enterprise pilot. No Host or provider is started."""
import base64
from contextlib import redirect_stdout
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest.mock import patch

PILOT = Path(__file__).resolve().parents[1]
ROOT = PILOT.parents[2]
IMAGE = PILOT / "developer"


def load_script(name):
    loader = SourceFileLoader(name, str(IMAGE / name))
    module = module_from_spec(spec_from_loader(name, loader))
    loader.exec_module(module)
    return module


class DeveloperImage(unittest.TestCase):
    def test_cli_names_match_the_rust_host(self):
        source = (ROOT / "server-rs/crates/clarp-backend/src/lib.rs").read_text()
        programs = source.split("pub const PROGRAMS:", 1)[1].split("];", 1)[0]
        tools = dict(re.findall(r'\("([^"]+)", [^,]+, "([^"]+)"\)', programs))
        self.assertEqual(tools["agy-acp"], "agy")
        self.assertEqual(tools["deepseek"], "opencode")
        pins = IMAGE / "versions.json"
        self.assertTrue(pins.is_file(), "developer Host has no pinned CLI distributions")
        self.assertEqual(set(json.loads(pins.read_text())), set(tools.values()))

    def test_pins_name_linux_artifacts_from_the_publishers(self):
        installer = load_script("install_tools.py")
        for name, spec in json.loads((IMAGE / "versions.json").read_text()).items():
            version = spec["version"]
            self.assertRegex(version, r"^\d+\.\d+\.\d+(-R\d+\.\d+)?$")
            for arch in ("amd64", "arm64"):
                with self.subTest(name=name, arch=arch):
                    artifact = spec[arch]
                    url = artifact["url"]
                    self.assertTrue(url.startswith(installer.SOURCES[name]))
                    self.assertIn(version, url)
                    self.assertIn("linux", url)
                    algo = "sha512" if name in {"agy", "codex", "opencode"} else "sha256"
                    self.assertRegex(artifact[algo], r"^[a-f0-9]{%d}$" % (int(algo[3:]) // 4))
                    if name == "codex":
                        cpu = "x64" if arch == "amd64" else arch
                        self.assertTrue(url.endswith(f"codex-{version}-linux-{cpu}.tgz"))
                    if name == "opencode":
                        cpu = "x64-baseline" if arch == "amd64" else arch
                        pkg = f"opencode-linux-{cpu}"
                        self.assertTrue(url.endswith(f"/{pkg}/-/{pkg}-{version}.tgz"))

    def test_unrelated_package_and_tampered_download_are_refused(self):
        installer = load_script("install_tools.py")
        with tempfile.TemporaryDirectory() as directory, patch.object(subprocess, "run") as run:
            payload = Path(directory) / "payload"
            payload.write_bytes(b"not a release")
            unrelated = {"url": "https://registry.npmjs.org/muse/-/muse-1.2.3.tgz"}
            with self.assertRaisesRegex(ValueError, "distribution"):
                installer.download("muse", "1.2.3", unrelated, payload)
            run.assert_not_called()
            for tool in ("codex", "grok"):
                spec = json.loads((IMAGE / "versions.json").read_text())[tool]
                with self.assertRaisesRegex(ValueError, "mismatch"):
                    installer.download(tool, spec["version"], spec["amd64"], payload)

    def test_unsupported_architecture_and_intentional_omission_skip_only_absent_tools(self):
        installer = load_script("install_tools.py")
        with tempfile.TemporaryDirectory() as directory, redirect_stdout(io.StringIO()):
            installer.LIB = Path(directory)
            (installer.LIB / "versions.json").write_text((IMAGE / "versions.json").read_text())
            with (patch.object(installer, "download") as download,
                  patch.object(installer, "install") as install,
                  patch.object(subprocess, "check_output") as arch):
                arch.return_value = "unsupported"
                installer.main(set())
                download.assert_not_called()
                install.assert_not_called()
                arch.return_value = "amd64"
                installer.main({"muse"})
                expected = installer.SOURCES.keys() - {"muse"}
                self.assertEqual({call.args[0] for call in install.call_args_list}, expected)
                self.assertEqual(set(json.loads((installer.LIB / "installed.json").read_text())), expected)
                with self.assertRaises(ValueError):
                    installer.main({"typo"})

    def test_version_probe_rejects_shadowing_wrong_version_and_failed_exit(self):
        probe = load_script("check-tools")
        with (patch.object(probe.shutil, "which") as which,
              patch.object(subprocess, "run") as run, redirect_stdout(io.StringIO())):
            which.return_value = None
            probe.check("agy", "1.2.3", False)
            with self.assertRaises(SystemExit):
                probe.check("agy", "1.2.3", True)
            which.return_value = "/home/pod/agy"
            with self.assertRaises(SystemExit):
                probe.check("agy", "1.2.3", False)
            run.assert_not_called()
            which.return_value = "/usr/local/bin/agy"
            for code, output in [(1, "1.2.3"), (0, "11.2.3"), (0, "1.2.30"), (0, "1.2.3-rc1")]:
                run.return_value = subprocess.CompletedProcess([], code, stdout=output)
                with self.assertRaises(SystemExit):
                    probe.check("agy", "1.2.3", True)

    def test_build_context_excludes_local_state(self):
        allow = (IMAGE / ".dockerignore").read_text().splitlines()
        self.assertEqual(allow[0], "**")
        self.assertEqual(set(allow[1:]), {
            "!Dockerfile", "!versions.json", "!install_tools.py", "!check-tools", "!start-host",
        })
        dockerfile = (IMAGE / "Dockerfile").read_text()
        self.assertRegex(dockerfile, r"FROM debian:[\w-]+@sha256:[0-9a-f]{64}\n")
        self.assertNotRegex(dockerfile, r"(?m)^(ADD|COPY \.|VOLUME)\b")


class Runtime(unittest.TestCase):
    def setUp(self):
        self.host = load_script("start-host")
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.host.CONFIG = Path(folder.name)
        self.config = self.host.CONFIG / "config.toml"
        self.config.write_text((PILOT / "developer-config.example.toml").read_text())
        (self.host.CONFIG / "org-public-key").write_text(base64.b64encode(bytes(32)).decode())
        (self.host.CONFIG / "org-user-id").write_text("usr_first")
        (self.host.CONFIG / "org-token").write_text("synthetic-member")
        (self.host.CONFIG / "host-token").write_text("synthetic-local")
        self.enterContext(patch.dict(os.environ, {
            "POD_ORG_URL": "https://org.example.test", "POD_DEVELOPER_ID": "usr_first",
        }, clear=True))

    def test_boot_stays_managed_before_the_first_signed_bundle(self):
        settings = self.host.settings()
        self.assertEqual(settings["POD_ORG_TOKEN"], "synthetic-member")
        self.assertEqual(settings["CLARP_HOST_TOKEN"], "synthetic-local")
        for policy in ("", "allow_raw_models=true", "managed_mode=true\nallow_raw_models=true",
                       "managed_mode=false\nallow_raw_models=false",
                       'managed_mode=true\nallow_raw_models=false\nbase_url="https://example.test"'):
            self.config.write_text("[gateway]\n" + policy)
            with self.subTest(policy=policy), self.assertRaises(SystemExit):
                self.host.settings()

    def test_org_requires_https_a_key_pin_and_two_tokens(self):
        for url in ("http://org.example.test", "https://user@org.example.test",
                    "https://org.example.test/v1", ""):
            with patch.dict(os.environ, POD_ORG_URL=url), self.assertRaises(SystemExit):
                self.host.settings()
        for name in ("host-token", "org-token", "org-public-key"):
            path = self.host.CONFIG / name
            original = path.read_text()
            path.write_text("")
            with self.subTest(name=name), self.assertRaises(SystemExit):
                self.host.settings()
            path.write_text(original)

    def test_wrong_member_settings_and_reused_credential_are_refused(self):
        with patch.dict(os.environ, POD_DEVELOPER_ID="usr_second"):
            with self.assertRaisesRegex(SystemExit, "does not belong"):
                self.host.settings()
        (self.host.CONFIG / "org-token").write_text("synthetic-local")
        with self.assertRaisesRegex(SystemExit, "must be distinct"):
            self.host.settings()

    def test_rust_host_arguments_and_credentials_stay_separate(self):
        # Intercept exec. No release binary, credentials or running Host are used.
        self.host.RELEASE = self.host.HOME = self.host.CONFIG
        for name in ("clarp-host", "clarp-shim"):
            (self.host.RELEASE / name).touch(mode=0o700)
        with (patch.object(self.host, "check_home"), patch.object(os, "umask"),
              patch.object(os, "execv") as execute, patch.object(self.host.sys, "argv", ["start-host"])):
            self.host.main()
            binary, args = execute.call_args.args
        self.assertEqual(binary, self.host.RELEASE / "clarp-host")
        self.assertNotIn("synthetic-", str(args))
        options = dict(zip(args[1::2], args[2::2], strict=True))
        self.assertEqual(options["--launcher"], "direct")
        self.assertEqual(options["--shim"], self.host.RELEASE / "clarp-shim")
        self.assertEqual(options["--config"], self.host.CONFIG)
        self.assertTrue(options["--data"].is_relative_to(self.host.HOME))
        self.assertTrue(options["--cwd"].is_relative_to(self.host.HOME))
        source = (ROOT / "server-rs/crates/clarp-host/src/config/mod.rs").read_text()
        for flag in options:
            self.assertIn(f'"{flag}"', source)


class ManagedRouting(unittest.TestCase):
    def test_example_profiles_resolve_to_private_rules(self):
        policy = json.loads((PILOT / "routing.example.json").read_text())
        self.assertIs(policy["managed_mode"], True)
        self.assertIs(policy["allow_raw_models"], False)
        self.assertEqual(policy["dlp_fallback_profile"], "local")
        self.assertRegex(policy["gateway_url"], "^https://[^/]+$")
        profiles = policy["profiles"]
        self.assertEqual([p["id"] for p in profiles], ["local", "europe", "global"])
        self.assertEqual([p["label"] for p in profiles], ["Local", "Europe", "Global"])
        self.assertEqual([p["id"] for p in profiles if p["default"]], ["europe"])
        self.assertEqual([p["id"] for p in profiles if p["local_only"]], ["local"])
        self.assertNotIn("supports_effort", profiles[0])
        gateway = json.loads((PILOT / "bifrost-config.example.json").read_text())
        rules = gateway["governance"]["routing_rules"]
        self.assertEqual(len(rules), len(profiles))
        for profile in profiles:
            expression = f'model == "{profile["id"]}"'
            rule, = [r for r in rules if r["cel_expression"] == expression]
            self.assertTrue(rule["enabled"])
            self.assertEqual(rule["fallbacks"], [])
            target, = rule["targets"]
            self.assertEqual(f'{target["provider"]}/{target["model"]}', profile["upstream_model"])
            provider = gateway["providers"][target["provider"]]
            self.assertIn(target["model"], provider["keys"][0]["models"])


if __name__ == "__main__":
    unittest.main()
