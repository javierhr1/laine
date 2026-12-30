#!/usr/bin/env bash
set -euo pipefail

# Regenerate the audited notices with the pinned tool and compare them to the release copy.
version=0.9.3
if [[ "$(cargo about --version 2>/dev/null || true)" != "cargo-about ${version}" ]]; then
  cargo install cargo-about --locked --version "=${version}" --features cli --bin cargo-about
fi

generated="$(mktemp)"
trap 'rm -f "${generated}"' EXIT
cargo about generate --locked --fail --config about.toml \
  --manifest-path crates/laine-cli/Cargo.toml --output-file "${generated}" about.hbs
test -s THIRD-PARTY-LICENSES
sed 's/[[:blank:]\r]*$//' "${generated}" | diff -u --strip-trailing-cr THIRD-PARTY-LICENSES -
