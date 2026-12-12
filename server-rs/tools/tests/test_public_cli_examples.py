"""Catch obsolete owner commands in installation and pairing guides without running them."""

from pathlib import Path
import re
import unittest


ROOT = Path(__file__).resolve().parents[3]
GUIDES = (
    "README.md",
    "CONTRIBUTING.md",
    "relay/README.md",
    "docs/security/relay-authentication.md",
    "docs/security/local-connections.md",
)


class PublicCommands(unittest.TestCase):
    def test_owner_commands_have_a_help_entry(self):
        lines = (ROOT / "server-rs/crates/clarp-host/src/admin_usage.tsv").read_text().splitlines()
        commands = {line.split("\t", 1)[0] for line in lines}
        self.assertIn("pair create", commands)
        groups = {path.split(" ", 1)[0] for path in commands if " " in path}
        example = re.compile(r"\bpod-admin[ \t]+([a-z-]+)(?:\s+([a-z-]+))?")
        checked = 0
        for filename in GUIDES:
            text = (ROOT / filename).read_text()
            for match in example.finditer(text):
                command, action = match.groups()
                if command in groups and action and not action.startswith("-"):
                    command += f" {action}"
                line = text.count("\n", 0, match.start()) + 1
                with self.subTest(guide=filename, line=line):
                    self.assertIn(command, commands, f"Unknown command in {filename}:{line}: {command}")
                checked += 1
        self.assertGreater(checked, 0)

    def test_update_guidance_matches_the_installer_only_host(self):
        docs = (ROOT / "docs/protocol.md").read_text()
        section = docs.split("### Saving a voice provider", 1)[1].split("### ", 1)[0]
        self.assertIn("restart_scheduled: false", section)
        self.assertIn("can_update_in_app: false", section)
        self.assertIn("update_method: installer", section)
        self.assertIn("409", section)


if __name__ == "__main__":
    unittest.main()
