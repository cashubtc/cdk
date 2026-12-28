"""Exercise the changelog CLI without touching the workspace's release notes."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "changelog.py"
HEADER = "# Changelog\n\n## [Unreleased]\n\n"
HISTORY = "## [1.0.0](old-link)\n\nOriginal notes.\n"


class ChangelogTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.changelog = self.root / "CHANGELOG.md"
        self.changelog.write_text(HEADER + HISTORY)
        self.fragments = self.root / "changelog.d"
        self.fragments.mkdir()
        (self.fragments / "README.md").write_text("Instructions")

    def cli(self, *args, success=True):
        result = subprocess.run(
            [sys.executable, SCRIPT, *args], cwd=self.root, capture_output=True, text=True
        )
        self.assertEqual(result.returncode, 0 if success else 2, result.stderr)
        return result.stdout

    def test_preview_and_release(self):
        original = HEADER + "### Fixed\n\n- cdk: Existing fix.\n\n" + HISTORY
        self.changelog.write_text(original)
        (self.fragments / "z.md").write_text("Fixed\n\n- cdk: Last fix.")
        (self.fragments / "a.md").write_text("Fixed\n\n- cdk: First fix.")
        (self.fragments / "api.md").write_text(
            "Changed\n\n- cdk/cdk-ffi: **BREAKING** - Renamed.\n  Update callers."
        )
        self.cli("check")
        preview = self.cli("preview")
        self.assertEqual(self.changelog.read_text(), original)
        self.assertEqual(preview.count("### Fixed"), 1)
        self.assertIn("Existing fix.\n- cdk: First fix.\n- cdk: Last fix.", preview)
        self.assertIn("### Changed\n\n- cdk/cdk-ffi: **BREAKING** - Renamed.\n  Update callers.", preview)

        self.cli("release", "1.1.0")
        result = self.changelog.read_text()
        self.assertTrue(result.startswith(HEADER + "## [1.1.0]"))
        self.assertRegex(result, r"/releases/tag/v1\.1\.0\) - \d{4}-\d{2}-\d{2}")
        self.assertTrue(result.endswith(preview.split("\n\n", 1)[1] + "\n" + HISTORY))
        self.assertEqual(list(self.fragments.iterdir()), [self.fragments / "README.md"])
        self.cli("release", "1.2.0", success=False)
        self.assertEqual(self.changelog.read_text(), result)

    def test_invalid_fragments_leave_everything_in_place(self):
        valid = self.fragments / "valid.md"
        valid.write_text("Fixed\n\n- cdk: Fix.")
        for name, body in [
            ("bad.txt", valid.read_text()),
            ("bad.md", "Unknown\n\n- cdk: Example."),
            ("bad.md", "Added"),
            ("bad.md", "Added\n- cdk: Example."),
            ("bad.md", "Fixed\n\n- Missing crate."),
            ("bad.md", "Added\n\n- cdk: Example.\n\nRemoved"),
        ]:
            with self.subTest(name=name, body=body):
                path = self.fragments / name
                path.write_text(body)
                self.cli("check", success=False)
                self.cli("release", "1.1.0", success=False)
                self.assertEqual(self.changelog.read_text(), HEADER + HISTORY)
                self.assertTrue(valid.exists())
                path.unlink()

    def test_invalid_or_duplicate_version(self):
        fragment = self.fragments / "feature.md"
        fragment.write_text("Added\n\n- cdk: Feature.")
        for version in ("v1.1.0", "1.0.0", "01.0.0"):
            self.cli("release", version, success=False)
            self.assertTrue(fragment.exists())
            self.assertEqual(self.changelog.read_text(), HEADER + HISTORY)
