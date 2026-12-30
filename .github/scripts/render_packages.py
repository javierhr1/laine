"""Render the Scoop manifest and the Homebrew formula from a release's SHA256SUMS.txt."""

import argparse
import json
import re
from pathlib import Path

from verify_release import ARCHIVES, stable_version


REPOSITORY_URL = "https://github.com/javierhr1/laine"
DESCRIPTION = "Cross-repository API change impact analyzer"
LICENSE = "MIT"
SCOOP_MANIFEST = Path("bucket") / "laine.json"
HOMEBREW_FORMULA = Path("Formula") / "laine.rb"


def asset_name(tag, target):
    return f"laine-{tag}-{target}.{ARCHIVES[target]}"


def download_url(tag, name):
    return f"{REPOSITORY_URL}/releases/download/{tag}/{name}"


def parse_checksums(tag, text):
    """Return {target: digest} for a manifest listing each release archive exactly once."""
    targets = {asset_name(tag, target): target for target in ARCHIVES}
    digests = {}
    for line in text.splitlines():
        entry = re.fullmatch(r"([0-9a-f]{64})  (\S+)", line)
        if entry is None:
            raise ValueError(f"Malformed checksum line: {line!r}.")
        digest, name = entry.groups()
        target = targets.get(name)
        if target is None:
            raise ValueError(f"Unexpected asset in checksums: {name}.")
        if target in digests:
            raise ValueError(f"Duplicated checksum for {name}.")
        digests[target] = digest
    missing = sorted(name for name, target in targets.items() if target not in digests)
    if missing:
        raise ValueError(f"Missing checksum for: {', '.join(missing)}.")
    return digests


def render_scoop(tag, digests):
    # Scoop retains the notices alongside the executable when it extracts the ZIP.
    version = stable_version(tag)
    target = "x86_64-pc-windows-msvc"
    manifest = {
        "version": version,
        "description": DESCRIPTION,
        "homepage": REPOSITORY_URL,
        "license": LICENSE,
        "architecture": {
            "64bit": {
                "url": download_url(tag, asset_name(tag, target)),
                "hash": digests[target],
            }
        },
        "bin": "laine.exe",
        "checkver": {"github": REPOSITORY_URL},
        "autoupdate": {
            "architecture": {
                "64bit": {"url": download_url("v$version", asset_name("v$version", target))}
            },
            "hash": {"url": "$baseurl/SHA256SUMS.txt"},
        },
    }
    return json.dumps(manifest, indent=4) + "\n"


def render_homebrew(tag, digests):
    # Keep the notices with the installed formula so Homebrew retains them.
    stable_version(tag)
    macos = "aarch64-apple-darwin"
    linux = "x86_64-unknown-linux-gnu"
    # Homebrew reads the version from the URL. It does not allow url directly inside
    # on_macos, so the macOS archive is the default and Linux x64 overrides it. An
    # unsupported CPU then gets the architecture requirement message before any download.
    return f"""class Laine < Formula
  desc "{DESCRIPTION}"
  homepage "{REPOSITORY_URL}"
  url "{download_url(tag, asset_name(tag, macos))}"
  sha256 "{digests[macos]}"
  license "{LICENSE}"

  on_macos do
    depends_on arch: :arm64
  end

  on_linux do
    depends_on arch: :x86_64

    on_intel do
      url "{download_url(tag, asset_name(tag, linux))}"
      sha256 "{digests[linux]}"
    end
  end

  def install
    bin.install "laine"
    pkgshare.install "THIRD-PARTY-LICENSES"
  end

  test do
    assert_equal "laine #{{version}}", shell_output("#{{bin}}/laine --version").strip
  end
end
"""


def published_version(path, content):
    if path == SCOOP_MANIFEST:
        version = json.loads(content).get("version")
    else:
        found = re.search(r"/releases/download/v([^/\"]+)/", content)
        version = found[1] if found else None
    if not isinstance(version, str):
        raise ValueError(f"Cannot read the version in {path.as_posix()}.")
    stable_version(f"v{version}")
    return version


def version_key(version):
    return tuple(int(part) for part in version.split("."))


def write_packages(tag, checksums, root):
    """Write both package files under root, skipping any that already has a newer version."""
    version = stable_version(tag)
    digests = parse_checksums(tag, checksums.read_bytes().decode("ascii"))
    outputs = {
        SCOOP_MANIFEST: render_scoop(tag, digests),
        HOMEBREW_FORMULA: render_homebrew(tag, digests),
    }

    # Read every existing file before writing, so a bad one leaves both untouched.
    pending = {}
    for path, content in outputs.items():
        destination = root / path
        if destination.exists():
            current = published_version(path, destination.read_text(encoding="utf-8"))
            if version_key(current) > version_key(version):
                print(f"Keeping {path.as_posix()}: {current} is newer than {version}.")
                continue
        pending[destination] = content

    for destination, content in pending.items():
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_text(content, encoding="utf-8", newline="\n")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("tag")
    parser.add_argument("checksums", type=Path)
    parser.add_argument("root", type=Path)
    args = parser.parse_args()
    try:
        write_packages(args.tag, args.checksums, args.root)
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
