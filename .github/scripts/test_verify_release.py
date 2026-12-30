import hashlib
import unittest
from pathlib import Path
from subprocess import CalledProcessError
from tempfile import TemporaryDirectory
from unittest.mock import call, patch

from verify_release import resolve_commit, stable_version, verify_assets, verify_version


TAG = "v0.2.0"
ASSET_NAMES = {
    "x86_64-unknown-linux-gnu": "laine-v0.2.0-x86_64-unknown-linux-gnu.tar.gz",
    "aarch64-apple-darwin": "laine-v0.2.0-aarch64-apple-darwin.tar.gz",
    "x86_64-pc-windows-msvc": "laine-v0.2.0-x86_64-pc-windows-msvc.zip",
}


class TagTests(unittest.TestCase):
    def test_resolves_lightweight_and_annotated_tags(self):
        commit = {"type": "commit", "sha": "a" * 40}
        annotation = {"type": "tag", "sha": "b" * 40}
        ref_call = call(f"repos/example/laine/git/ref/tags/{TAG}")
        tag_call = call(f"repos/example/laine/git/tags/{annotation['sha']}")
        cases = (
            ([commit], [ref_call]),
            ([annotation, commit], [ref_call, tag_call]),
        )
        for objects, calls in cases:
            with patch("verify_release.read_git_object", side_effect=objects) as read:
                self.assertEqual(resolve_commit(TAG, "example/laine"), commit["sha"])
                self.assertEqual(read.call_args_list, calls)

    def test_missing_tag(self):
        with patch(
            "verify_release.read_git_object", side_effect=CalledProcessError(1, "gh")
        ):
            with self.assertRaises(CalledProcessError):
                resolve_commit(TAG, "example/laine")

    def test_rejects_tags_that_do_not_point_to_a_commit(self):
        with patch(
            "verify_release.read_git_object", return_value={"type": "tree", "sha": "a" * 40}
        ):
            with self.assertRaisesRegex(ValueError, "does not point to a commit"):
                resolve_commit(TAG, "example/laine")

    def test_matching_workspace_version(self):
        with TemporaryDirectory() as directory:
            manifest = Path(directory) / "Cargo.toml"
            manifest.write_text('[workspace.package]\nversion = "0.2.0"\n', encoding="ascii")
            verify_version(TAG, manifest)
            with self.assertRaisesRegex(ValueError, "does not match workspace version"):
                verify_version("v0.2.1", manifest)

    def test_rejects_invalid_tags(self):
        for tag in ("", "main", "0.2.0", "v00.2.0", "v0.2.0-rc.1", "v0.2.0\n"):
            with self.subTest(tag=tag), self.assertRaisesRegex(ValueError, "stable release tag"):
                stable_version(tag)


class AssetTests(unittest.TestCase):
    def setUp(self):
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.digest = hashlib.sha256(b"archive fixture").hexdigest()
        # Match the per-artifact directory layout used by download-artifact.
        for target, name in ASSET_NAMES.items():
            artifact = self.directory / f"release-{target}"
            artifact.mkdir()
            (artifact / name).write_bytes(b"archive fixture")
            (artifact / f"{name}.sha256").write_bytes(f"{self.digest}  {name}\n".encode("ascii"))
        self.linux_archive = (
            self.directory
            / "release-x86_64-unknown-linux-gnu"
            / ASSET_NAMES["x86_64-unknown-linux-gnu"]
        )
        self.linux_checksum = self.linux_archive.with_name(f"{self.linux_archive.name}.sha256")
        self.manifest = self.directory / "SHA256SUMS.txt"

    def test_complete_assets(self):
        verify_assets(TAG, self.directory)
        expected = "".join(f"{self.digest}  {name}\n" for name in sorted(ASSET_NAMES.values()))
        self.assertEqual(self.manifest.read_bytes(), expected.encode("ascii"))

    def test_missing_archive(self):
        self.linux_archive.unlink()
        with self.assertRaisesRegex(ValueError, "Missing:.*tar.gz"):
            verify_assets(TAG, self.directory)
        self.assertFalse(self.manifest.exists())

    def test_missing_checksum(self):
        self.linux_checksum.unlink()
        with self.assertRaisesRegex(ValueError, "Missing:.*sha256"):
            verify_assets(TAG, self.directory)

    def test_extra_archive(self):
        (self.linux_archive.parent / "extra.tar.gz").write_bytes(b"extra")
        with self.assertRaisesRegex(ValueError, "Unexpected:.*extra.tar.gz"):
            verify_assets(TAG, self.directory)

    def test_wrong_hash(self):
        self.linux_archive.write_bytes(b"changed archive")
        with self.assertRaisesRegex(ValueError, "SHA-256 mismatch"):
            verify_assets(TAG, self.directory)
        self.assertFalse(self.manifest.exists())

    def test_wrong_checksum_filename(self):
        self.linux_checksum.write_bytes(f"{self.digest}  other.tar.gz\n".encode("ascii"))
        with self.assertRaisesRegex(ValueError, "Invalid checksum file"):
            verify_assets(TAG, self.directory)
