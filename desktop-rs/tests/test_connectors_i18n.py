"""Check all connector copy, including shared keys and browser responses."""

import re
import sys
import unittest
from collections import Counter
from pathlib import Path

DESKTOP = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(DESKTOP / "tools"))
import i18n_catalog as catalog  # noqa: E402


class ConnectorTranslations(unittest.TestCase):
    def test_all_six_locales(self):
        keys = set()
        for path in ("slint-app/src/connectors.rs", "net/src/api/connectors/callback.rs",
                     "slint-app/ui/org/connectors.slint", "slint-app/ui/org.slint"):
            source = (DESKTOP / path).read_text(encoding="utf-8")
            messages, errors = catalog.scan_text(source, path)
            self.assertFalse(errors, errors)
            for message in messages:
                if path != "slint-app/ui/org.slint" or message.text == "Connectors":
                    keys.add(message.key)
        self.assertTrue({"Connectors", "MCP Connectors", "Connect", "Disconnect",
                         "Require approval for writes to {}"} <= keys)
        self.assertEqual(set(catalog.LANGUAGES), {"nb", "zh-Hans", "hi", "es", "fr"})
        for lang in catalog.LANGUAGES:
            with self.subTest(language=lang):
                path = catalog.po_path(lang)
                entries = [e for e in catalog.read_po(path) if e.key in keys]
                self.assertEqual(Counter(e.key for e in entries), Counter(keys))
                fragment = catalog.read_po(path.with_name("connectors.part.po"))
                self.assertFalse({e.key for e in fragment} - keys)
                for entry in entries:
                    self.assertFalse(entry.fuzzy, entry.key)
                    self.assertTrue(entry.msgstr.strip(), entry.key)
                    self.assertEqual(Counter(re.findall(r"\{[^{}]*\}", entry.text)),
                                     Counter(re.findall(r"\{[^{}]*\}", entry.msgstr)), entry.key)


if __name__ == "__main__":
    unittest.main()
