"""Exercise the desktop translation CLI without modifying shipped catalogs."""
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import i18n_catalog


class TranslationImportTests(unittest.TestCase):
    def test_unicode_separators_are_translation_text(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tools = root / "tools"
            tools.mkdir()
            for name in ("i18n-import", "i18n_catalog.py"):
                shutil.copy(i18n_catalog.ROOT / "tools" / name, tools)
            source = root / "core/src"
            source.mkdir(parents=True)
            (source / "example.rs").write_text('// i18n: Start button\ntr!("Start");\n', encoding="utf-8")
            text = "Un\u2028Deux\u2029Trois\u0085Quatre"
            incoming = root / "fr.jsonl"
            incoming.write_text(json.dumps({"key": "Start", "text": text}, ensure_ascii=False), encoding="utf-8")
            subprocess.run([tools / "i18n-import", incoming], check=True)
            entries = i18n_catalog.read_po(root / "i18n/fr/LC_MESSAGES/clarp-slint.po")
            self.assertEqual([(entry.key, entry.msgstr) for entry in entries], [("Start", text)])


if __name__ == "__main__":
    unittest.main()
