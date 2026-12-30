import argparse
import hashlib
import json
import re
import subprocess
import tarfile
import tomllib
import zipfile
from pathlib import Path


ARCHIVES = {
    "x86_64-unknown-linux-gnu": "tar.gz",
    "aarch64-apple-darwin": "tar.gz",
    "x86_64-pc-windows-msvc": "zip",
}
NOTICES = "THIRD-PARTY-LICENSES"


def stable_version(tag):
    if not re.fullmatch(r"v(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", tag):
        raise ValueError(f"Expected a stable release tag (vX.Y.Z), got {tag!r}.")
    return tag[1:]


def read_git_object(endpoint):
    response = subprocess.check_output(["gh", "api", endpoint, "--jq", ".object"], text=True)
    return json.loads(response)


def resolve_commit(tag, repo):
    stable_version(tag)
    endpoint = f"repos/{repo}/git"
    reference = read_git_object(f"{endpoint}/ref/tags/{tag}")
    # Follow annotated tag objects until they resolve to the commit SHA.
    while reference["type"] == "tag":
        reference = read_git_object(f"{endpoint}/tags/{reference['sha']}")
    sha = reference["sha"]
    if reference["type"] != "commit" or not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise ValueError(f"Tag {tag} does not point to a commit.")
    return sha


def verify_version(tag, manifest):
    # Use the workspace version for rehearsal archive names.
    with manifest.open("rb") as source:
        version = tomllib.load(source)["workspace"]["package"]["version"]
    workspace_tag = f"v{version}"
    stable_version(workspace_tag)
    if tag and stable_version(tag) != version:
        raise ValueError(f"Tag {tag} does not match workspace version {version}.")
    return workspace_tag


def read_archive_notices(asset):
    # Check the root entries and read the notices without extracting files.
    binary = "laine.exe" if asset.suffix == ".zip" else "laine"
    expected = {binary, "README.md", "LICENSE", NOTICES}
    if asset.suffix == ".zip":
        with zipfile.ZipFile(asset) as archive:
            names = [entry.filename for entry in archive.infolist() if not entry.is_dir()]
            if len(archive.infolist()) == len(expected) and sorted(names) == sorted(expected):
                return archive.read(NOTICES)
    else:
        with tarfile.open(asset, "r:gz") as archive:
            entries = archive.getmembers()
            names = [entry.name for entry in entries if entry.isfile()]
            if len(entries) == len(expected) and sorted(names) == sorted(expected):
                with archive.extractfile(NOTICES) as notices:
                    return notices.read()
    raise ValueError(f"Unexpected archive contents in {asset.name}. Expected {sorted(expected)}.")


def verify_assets(tag, directory):
    # Require complete, matching archives before writing the checksum manifest.
    stable_version(tag)
    expected = {}
    for target, extension in ARCHIVES.items():
        asset = directory / f"release-{target}" / f"laine-{tag}-{target}.{extension}"
        expected[asset] = asset.with_name(f"{asset.name}.sha256")

    expected_files = set(expected) | set(expected.values())
    expected_paths = expected_files | {asset.parent for asset in expected}
    actual_paths = set(directory.rglob("*"))
    if actual_paths != expected_paths:
        missing = sorted(
            str(path.relative_to(directory)) for path in expected_paths - actual_paths
        )
        extra = sorted(str(path.relative_to(directory)) for path in actual_paths - expected_paths)
        raise ValueError(f"Incomplete release assets. Missing: {missing}. Unexpected: {extra}.")

    lines = []
    shared_notices = None
    for asset, sidecar in sorted(expected.items(), key=lambda pair: pair[0].name):
        checksum = re.fullmatch(
            rb"([0-9A-Fa-f]{64})  " + re.escape(asset.name.encode("ascii")) + rb"\r?\n",
            sidecar.read_bytes(),
        )
        if checksum is None:
            raise ValueError(f"Invalid checksum file for {asset.name}.")
        with asset.open("rb") as archive:
            digest = hashlib.file_digest(archive, "sha256").hexdigest()
        if digest != checksum[1].decode("ascii").lower():
            raise ValueError(f"SHA-256 mismatch for {asset.name}.")
        notices = read_archive_notices(asset)
        if not notices.strip():
            raise ValueError(f"Empty {NOTICES} in {asset.name}.")
        if shared_notices is not None and notices != shared_notices:
            raise ValueError(f"Mismatched {NOTICES} in {asset.name}.")
        shared_notices = notices
        lines.append(f"{digest}  {asset.name}\n")

    # Write the manifest only after every archive and checksum passes validation.
    (directory / "SHA256SUMS.txt").write_text(
        "".join(lines), encoding="ascii", newline="\n"
    )


def main():
    # Dispatch to the source or asset check requested by the workflow.
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    resolve = commands.add_parser("resolve")
    resolve.add_argument("tag")
    resolve.add_argument("repo")
    for command in ("version", "assets"):
        subparser = commands.add_parser(command)
        subparser.add_argument("tag")
        subparser.add_argument("path", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "resolve":
            print(resolve_commit(args.tag, args.repo))
        elif args.command == "version":
            print(verify_version(args.tag, args.path))
        else:
            verify_assets(args.tag, args.path)
    except (
        KeyError,
        OSError,
        ValueError,
        subprocess.CalledProcessError,
        tarfile.TarError,
        zipfile.BadZipFile,
    ) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
