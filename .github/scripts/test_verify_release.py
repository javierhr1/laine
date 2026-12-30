import hashlib
import io
import tarfile
import unittest
import zipfile
from pathlib import Path
from subprocess import CalledProcessError
from tempfile import TemporaryDirectory
from unittest.mock import call, patch

from verify_release import NOTICES, resolve_commit, stable_version, verify_assets, verify_version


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
            self.assertEqual(verify_version(TAG, manifest), TAG)
            self.assertEqual(verify_version("", manifest), TAG)
            with self.assertRaisesRegex(ValueError, "does not match workspace version"):
                verify_version("v0.2.1", manifest)

    def test_rehearsal_requires_stable_workspace_version(self):
        # A prerelease version cannot generate names for the stable release assets.
        with TemporaryDirectory() as directory:
            manifest = Path(directory) / "Cargo.toml"
            manifest.write_text('[workspace.package]\nversion = "0.2.0-rc.1"\n', encoding="ascii")
            with self.assertRaisesRegex(ValueError, "stable release tag"):
                verify_version("", manifest)

    def test_rejects_invalid_tags(self):
        for tag in ("", "main", "0.2.0", "v00.2.0", "v0.2.0-rc.1", "v0.2.0\n"):
            with self.subTest(tag=tag), self.assertRaisesRegex(ValueError, "stable release tag"):
                stable_version(tag)


class AssetTests(unittest.TestCase):
    def setUp(self):
        # Build small but real archives in the layout used by download-artifact.
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        for target, name in ASSET_NAMES.items():
            artifact = self.directory / f"release-{target}"
            artifact.mkdir()
            self.write_archive(artifact / name)
        self.linux_archive = (
            self.directory
            / "release-x86_64-unknown-linux-gnu"
            / ASSET_NAMES["x86_64-unknown-linux-gnu"]
        )
        self.linux_checksum = self.linux_archive.with_name(f"{self.linux_archive.name}.sha256")
        self.manifest = self.directory / "SHA256SUMS.txt"

    def write_archive(self, path, notices=b"Copyright (c) Example Contributors\n"):
        # Regenerate the sidecar so content failures exercise archive validation.
        is_zip = path.suffix == ".zip"
        binary = "laine.exe" if is_zip else "laine"
        files = {binary: b"binary", "README.md": b"readme", "LICENSE": b"license"}
        if notices is not None:
            files[NOTICES] = notices
        if is_zip:
            with zipfile.ZipFile(path, "w") as archive:
                for name, content in files.items():
                    archive.writestr(name, content)
        else:
            with tarfile.open(path, "w:gz") as archive:
                for name, content in files.items():
                    info = tarfile.TarInfo(name)
                    info.size = len(content)
                    archive.addfile(info, io.BytesIO(content))
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        path.with_name(f"{path.name}.sha256").write_bytes(f"{digest}  {path.name}\n".encode("ascii"))

    def test_complete_assets(self):
        # The aggregate checksum file lists the same archives in sorted order.
        verify_assets(TAG, self.directory)
        sidecars = sorted(self.directory.glob("release-*/*.sha256"), key=lambda path: path.name)
        self.assertEqual(self.manifest.read_bytes(), b"".join(path.read_bytes() for path in sidecars))

    def test_missing_empty_or_different_notices(self):
        # Check invalid archive contents independently of checksums.
        cases = [(None, "Unexpected archive contents"), (b" \n", "Empty"), (b"other", "Mismatched")]
        for notices, error in cases:
            with self.subTest(error=error), self.assertRaisesRegex(ValueError, error):
                self.write_archive(self.linux_archive, notices)
                verify_assets(TAG, self.directory)
        self.assertFalse(self.manifest.exists())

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
        # A sidecar must name the archive it describes.
        digest = hashlib.sha256(self.linux_archive.read_bytes()).hexdigest()
        self.linux_checksum.write_bytes(f"{digest}  other.tar.gz\n".encode("ascii"))
        with self.assertRaisesRegex(ValueError, "Invalid checksum file"):
            verify_assets(TAG, self.directory)
