import json
import shutil
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from render_packages import HOMEBREW_FORMULA, SCOOP_MANIFEST, write_packages


BASE_URL = "https://github.com/javierhr1/laine/releases/download"
LINUX = "a" * 64
MACOS = "b" * 64
WINDOWS = "c" * 64


def checksum_lines(tag):
    return [
        f"{MACOS}  laine-{tag}-aarch64-apple-darwin.tar.gz\n",
        f"{WINDOWS}  laine-{tag}-x86_64-pc-windows-msvc.zip\n",
        f"{LINUX}  laine-{tag}-x86_64-unknown-linux-gnu.tar.gz\n",
    ]


class RenderTests(unittest.TestCase):
    def setUp(self):
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.checksums = self.root / "SHA256SUMS.txt"
        self.scoop = self.root / SCOOP_MANIFEST
        self.formula = self.root / HOMEBREW_FORMULA

    def render(self, tag, lines=None):
        content = "".join(checksum_lines(tag) if lines is None else lines)
        self.checksums.write_bytes(content.encode("ascii"))
        write_packages(tag, self.checksums, self.root)

    def assert_nothing_written(self):
        self.assertFalse(self.scoop.exists())
        self.assertFalse(self.formula.exists())

    def test_scoop_manifest(self):
        self.render("v0.3.0")
        manifest = json.loads(self.scoop.read_bytes())
        self.assertEqual(manifest["version"], "0.3.0")
        self.assertEqual(manifest["license"], "MIT")
        self.assertEqual(manifest["bin"], "laine.exe")
        self.assertEqual(
            manifest["architecture"],
            {
                "64bit": {
                    "url": f"{BASE_URL}/v0.3.0/laine-v0.3.0-x86_64-pc-windows-msvc.zip",
                    "hash": WINDOWS,
                }
            },
        )
        self.assertEqual(manifest["checkver"], {"github": "https://github.com/javierhr1/laine"})
        self.assertEqual(
            manifest["autoupdate"],
            {
                "architecture": {
                    "64bit": {
                        "url": f"{BASE_URL}/v$version/laine-v$version-x86_64-pc-windows-msvc.zip"
                    }
                },
                "hash": {"url": "$baseurl/SHA256SUMS.txt"},
            },
        )

    def test_homebrew_formula(self):
        # Check both platform downloads and the installed notices.
        self.render("v0.3.0")
        formula = self.formula.read_text(encoding="utf-8")
        macos = f"{BASE_URL}/v0.3.0/laine-v0.3.0-aarch64-apple-darwin.tar.gz"
        linux = f"{BASE_URL}/v0.3.0/laine-v0.3.0-x86_64-unknown-linux-gnu.tar.gz"
        self.assertIn(f'  url "{macos}"\n  sha256 "{MACOS}"\n', formula)
        self.assertIn(f'      url "{linux}"\n      sha256 "{LINUX}"\n', formula)
        self.assertIn("  on_macos do\n    depends_on arch: :arm64\n", formula)
        self.assertIn("  on_linux do\n    depends_on arch: :x86_64\n", formula)
        self.assertIn('shell_output("#{bin}/laine --version")', formula)
        self.assertIn('pkgshare.install "THIRD-PARTY-LICENSES"', formula)
        self.assertNotIn(WINDOWS, formula)

    @unittest.skipUnless(shutil.which("ruby"), "ruby is not installed")
    def test_formula_is_valid_ruby(self):
        self.render("v0.3.0")
        subprocess.run(["ruby", "-c", str(self.formula)], check=True, capture_output=True)

    def test_missing_hash(self):
        for index in range(3):
            lines = checksum_lines("v0.3.0")
            del lines[index]
            with self.subTest(index=index), self.assertRaisesRegex(ValueError, "Missing checksum"):
                self.render("v0.3.0", lines)
            self.assert_nothing_written()

    def test_duplicated_hash(self):
        lines = checksum_lines("v0.3.0")
        with self.assertRaisesRegex(ValueError, "Duplicated checksum"):
            self.render("v0.3.0", lines + lines[:1])
        self.assert_nothing_written()

    def test_malformed_hash(self):
        lines = checksum_lines("v0.3.0")
        for digest in ("b" * 63, "b" * 65, "g" * 64, "B" * 64, ""):
            broken = [lines[0].replace(MACOS, digest), *lines[1:]]
            with self.subTest(digest=digest), self.assertRaisesRegex(ValueError, "Malformed"):
                self.render("v0.3.0", broken)
            self.assert_nothing_written()

    def test_checksums_from_another_release(self):
        with self.assertRaisesRegex(ValueError, "Unexpected asset"):
            self.render("v0.3.0", checksum_lines("v0.2.0"))
        self.assert_nothing_written()

    def test_bad_tag(self):
        for tag in ("", "main", "0.3.0", "v0.3.0-rc.1", 'v0.3.0"'):
            with self.subTest(tag=tag), self.assertRaisesRegex(ValueError, "stable release tag"):
                self.render(tag, checksum_lines("v0.3.0"))
            self.assert_nothing_written()

    def test_older_version_never_replaces_a_newer_one(self):
        # Compare numerically: 0.10.0 is newer than 0.9.0.
        self.render("v0.10.0")
        before = self.scoop.read_bytes(), self.formula.read_bytes()
        self.render("v0.9.0")
        self.assertEqual((self.scoop.read_bytes(), self.formula.read_bytes()), before)

    def test_newer_version_replaces_an_older_one(self):
        self.render("v0.9.0")
        self.render("v0.10.0")
        self.assertEqual(json.loads(self.scoop.read_bytes())["version"], "0.10.0")
        self.assertIn("/v0.10.0/", self.formula.read_text(encoding="utf-8"))

    def test_rerun_changes_nothing(self):
        self.render("v0.3.0")
        before = self.scoop.read_bytes(), self.formula.read_bytes()
        self.render("v0.3.0")
        self.assertEqual((self.scoop.read_bytes(), self.formula.read_bytes()), before)

    def test_unreadable_existing_version_leaves_both_files_alone(self):
        self.render("v0.3.0")
        scoop = self.scoop.read_bytes()
        self.formula.write_text("class Laine < Formula\nend\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "Cannot read the version"):
            self.render("v0.4.0")
        self.assertEqual(self.scoop.read_bytes(), scoop)


if __name__ == "__main__":
    unittest.main()
