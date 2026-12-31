# Releasing Laine

## Rehearse

Push a branch with the proposed version and run `gh workflow run release.yml --ref <branch>` with the tag input blank. Add `-f commit=<full-sha>` to rehearse a specific commit. The workflow uses that commit's workspace version in archive names and runs the same build, checksum, smoke test, and manifest rendering steps as a tagged release. Download the `release-*` artifacts and `package-plan` with `gh run download <run-id>`. Both write jobs should be skipped.

## Publish

1. Land the release preparation on `main` after CI and rehearsal pass. Check that the workspace version, lockfile, and `THIRD-PARTY-LICENSES` are current. The pinned license check is `bash .github/scripts/check_licenses.sh`.
2. From the exact reviewed commit on `main`, create and push an annotated tag matching the workspace version, such as `v0.3.0`. The tag ruleset makes this ref immutable.
3. Watch the Release workflow. Verify that GitHub Releases has the three archives, their checksum sidecars, and `SHA256SUMS.txt`. Confirm the Scoop and Homebrew files reach `main`.
4. Run `gh workflow run verify-install.yml` to test Scoop, Homebrew, and the composite action against the latest release. Add `-f tag=vX.Y.Z` to select a release. Older tags run only the composite action checks.
5. Update the Action ref and `laine-version` in the examples in `README.md`, `docs/github-action.md`, and the website when present to match the new release tag.

## Recover

- If a build or verification job fails transiently, rerun the failed jobs in the same run. For a publish failure, inspect the existing release first. If an incomplete draft remains, check its tag and replace its assets with the verified archives and checksums before publishing the draft. If the release is already public, verify its assets before recovering the manifests.
- If only the package update fails, rerun that job. If the push is rejected again, download the `package-manifests` artifact and submit the rendered files against current `main` in a PR. Keep any manifest that already points to a newer release.
- If the tagged source needs a fix, land the fix with a new version and release from a new tag. Use the existing tag for retries of the same source.
