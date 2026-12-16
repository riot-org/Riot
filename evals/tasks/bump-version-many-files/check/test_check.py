import importlib, re, unittest
from pathlib import Path

MODS = ["core", "io_utils", "net", "cli", "report", "auth"]


class T(unittest.TestCase):
    def test_versions(self):
        for m in MODS:
            mod = importlib.import_module(f"pkg.{m}")
            self.assertEqual(mod.VERSION, "1.5.0", m)

    def test_readme(self):
        text = Path("README.md").read_text(encoding="utf-8")
        self.assertIn("1.5.0", text)
        self.assertNotIn("1.4.2", text)

    def test_changelog(self):
        text = Path("CHANGELOG.md").read_text(encoding="utf-8")
        heads = re.findall(r"^## (\S+)", text, re.M)
        self.assertEqual(heads[:3], ["1.5.0", "1.4.2", "1.4.1"])
        top = text.split("## 1.5.0", 1)[1].split("## 1.4.2", 1)[0]
        self.assertIn("统一版本号", top)

    def test_behaviour_kept(self):
        self.assertEqual(importlib.import_module("pkg.core").run(), "core")
        self.assertEqual(importlib.import_module("pkg.net").ping("a"), "ping a")


if __name__ == "__main__":
    unittest.main()
