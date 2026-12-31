# GitHub Action

Laine ships a composite GitHub Action ([`action.yml`](../action.yml)) that runs cross-repository impact analysis on pull requests, posts or updates a single sticky PR comment, and gates the workflow with exit code `2` when breaking changes violate `[policy]`.

## What the Action Does

1. **Installs or resolves `laine`:**
   - With `laine-version: source` (default), the Action reuses a `laine` binary on `PATH` if its `analyze --help` output includes `--no-snippets` (and `sarif` when `format: sarif`). Otherwise it compiles `laine` from the Action checkout using `cargo build --locked --release`.
   - With a release tag (for example `vX.Y.Z`), the Action downloads the matching platform archive from GitHub Releases (Linux x64, macOS ARM64, or Windows x64) and verifies it against its `.sha256` file before extracting. Choose a tag listed on the [releases page](https://github.com/javierhr1/laine/releases), or use `laine-version: source`.
2. **Runs `laine analyze --no-snippets`:** Executes analysis with `--no-snippets` enabled automatically to omit evidence snippets/descriptions and suppress detailed non-JSON errors in shared CI output. A pinned release binary must support `--no-snippets` (and `sarif` when `format: sarif`). Writes output to `${RUNNER_TEMP}/laine-report.md` (or `${RUNNER_TEMP}/laine-report.sarif` for `format: sarif`).
3. **Posts or updates one PR comment:** On `pull_request` events when `comment-pr: "true"`, posts or updates the single `github-actions[bot]` comment whose first line is `<!-- laine-impact-report -->`. Long reports are truncated at 65,000 characters. `json` and `terminal` outputs are wrapped in fenced code blocks; `sarif` posts a short summary line.
4. **Propagates the exit code:** Exits with `laine analyze`'s exit code (`0` passed, `2` policy blocked, `1` runtime/config error, `64` invalid usage). The analysis exit code still applies even if the PR comment step fails with HTTP 403 or 404.

## Complete Workflow

This workflow checks out the producer (`orders-api`) and a consumer (`billing-api`), writes `laine.toml` beside both checkouts, runs the Action, and posts a Markdown PR comment.

```yaml
name: Cross-Repo Impact Check

on:
  pull_request:
    branches: [main]

permissions:
  contents: read
  pull-requests: write

jobs:
  laine:
    runs-on: ubuntu-latest
    steps:
      - name: Checkout producer repository
        uses: actions/checkout@v7
        with:
          path: orders-api
          fetch-depth: 0

      - name: Checkout consumer repository
        uses: actions/checkout@v7
        with:
          repository: your-org/billing-api
          path: billing-api
          # Required when billing-api is a private repository:
          # token: ${{ secrets.CROSS_REPO_READ_TOKEN }}

      - name: Write Laine workspace configuration
        shell: bash
        run: |
          cat > laine.toml <<'TOML'
          version = 1

          [policy]
          fail_on = "high"

          [[services]]
          name = "orders-api"
          path = "./orders-api"
          openapi = "openapi.yaml"
          base_urls = ["http://orders-api"]

          [[services]]
          name = "billing-api"
          path = "./billing-api"
          TOML

      - name: Run Laine impact analysis
        uses: javierhr1/laine@v0.3.0
        with:
          config: laine.toml
          repo: orders-api
          base: ${{ github.event.pull_request.base.sha }}
          head: ${{ github.event.pull_request.head.sha }}
          format: markdown
          comment-pr: "true"
          laine-version: v0.3.0
```

`fetch-depth: 0` is required on the producer checkout so both `base` and `head` commits exist locally. Keep the Action ref and `laine-version` on the same published release tag to download the prebuilt binary. Set `laine-version: source` to compile with Cargo if no compatible binary is on `PATH`.

See [Configuration Reference](./configuration.md) for all `laine.toml` options, including `fail_on` defaults.

## Inputs

Taken directly from [`action.yml`](../action.yml):

| Input | Required | Default | Description |
| --- | --- | --- | --- |
| `config` | No | `laine.toml` | Path to the `laine.toml` workspace configuration file. |
| `repo` | Yes | — | Target service repository name matching an entry in `[[services]]`. |
| `base` | Yes | — | Base Git revision before the change (for example `origin/main` or PR base SHA). |
| `head` | No | `HEAD` | Head Git revision after the change. |
| `format` | No | `markdown` | Output report format: `markdown`, `terminal`, `json`, or `sarif`. |
| `comment-pr` | No | `true` | Post or update a pull request comment with the impact report (`"true"` or `"false"`). |
| `laine-version` | No | `source` | Laine release tag to download, or `source` to reuse `PATH` / build from source with Cargo. |

## Outputs

Taken directly from [`action.yml`](../action.yml):

| Output | Description |
| --- | --- |
| `exit-code` | Exit code returned by `laine analyze` (`0` = policy passed, `2` = policy blocked, `1` = runtime or configuration error, `64` = invalid usage). |
| `report-path` | Filesystem path to the generated Laine report (`${RUNNER_TEMP}/laine-report.md` or `${RUNNER_TEMP}/laine-report.sarif`). |

## Permissions and Private Repositories

- **`contents: read`:** Required to check out the producer repository.
- **`pull-requests: write`:** Required to create or update the sticky PR comment. If missing or forbidden (for example on pull requests from forks), the comment step logs a warning and continues; the final step still propagates Laine's exit code.
- **Private consumer repositories:** The default `GITHUB_TOKEN` only accesses the repository running the workflow. Pass a fine-grained personal access token or GitHub App installation token with `contents: read` to `actions/checkout@v7`'s `token` input for each private consumer checkout.
- **Private repositories with SARIF upload:** Grant both `security-events: write` and `actions: read` at the workflow or job level.
- **Redacting snippets:** The Action always passes `--no-snippets`, keeping file paths, line numbers, and dependency paths while omitting source snippets and detailed non-JSON errors. Locally, `analyze`, `check`, `consumers`, `simulate`, and `mcp` also accept `--no-snippets` (see [MCP Server](./mcp.md)).

## Upload SARIF to GitHub Code Scanning

`laine analyze`, `laine check`, and `laine simulate` support `--format sarif`, emitting deterministic SARIF 2.1.0 (see [IR & JSON Report Specification](./ir-spec.md#9-sarif-210-output)). Locally, run:

```bash
laine check --format sarif --no-snippets > laine-report.sarif
```

Reports are written to stdout on exit codes `0` and `2`. Runtime and usage errors go to stderr and leave stdout empty.

To upload SARIF from the workflow above, grant `security-events: write` (and `actions: read` for private repositories), then replace the analysis step with:

```yaml
      - name: Run Laine impact analysis
        id: laine
        uses: javierhr1/laine@v0.3.0
        with:
          config: laine.toml
          repo: orders-api
          base: ${{ github.event.pull_request.base.sha }}
          head: ${{ github.event.pull_request.head.sha }}
          format: sarif
          comment-pr: "false"
          laine-version: v0.3.0

      - name: Upload Laine SARIF
        if: ${{ !cancelled() && (steps.laine.outputs.exit-code == '0' || steps.laine.outputs.exit-code == '2') }}
        uses: github/codeql-action/upload-sarif@v4
        with:
          sarif_file: ${{ steps.laine.outputs.report-path }}
          checkout_path: ${{ github.workspace }}/orders-api
          category: laine-impact
```

The `if` condition ensures SARIF is uploaded even when Laine blocks the pull request with exit code `2`. See the [GitHub Code Scanning upload documentation](https://docs.github.com/en/code-security/how-tos/find-and-fix-code-vulnerabilities/integrate-with-existing-tools/upload-sarif-file) for Code Scanning requirements.

## Sample Pull Request Comment

Below is an actual report generated by `laine analyze --format markdown --no-snippets` when removing the `total` response field from `GET /orders/{id}` in `orders-api` while `billing-api` and `storefront-web` read `total` (exit code `2`). When posted by the Action, the comment body begins with `<!-- laine-impact-report -->` on line 1.

````markdown
<!-- laine-impact-report -->
## Laine Impact Analysis

**Policy:** POLICY BLOCKED (exit code 2) — 1 finding(s) meet or exceed fail_on threshold (High) | **Target:** `orders-api` (`dece08b` -> `01604ec`)
**Summary:** 1 breaking change(s) | 2 direct consumer ref(s) | 0 indirect consumer(s) | 0 unresolved call(s)
**Analyzed:** 3 repos | 3 files | 8 graph nodes | 9 graph edges

**Coverage:** COMPLETE | producer base: 1/1 analyzed, 1 read, 0 failed | producer head: 1/1 analyzed, 1 read, 0 failed | consumers: 2/2 analyzed, 2 read, 0 failed

| ID | Severity | Confidence | Endpoint | Change | Consumers |
| --- | --- | --- | --- | --- | --- |
| `LAINE-001` | `HIGH` | `CONFIRMED` | `GET /orders/:id` | Removed response field `total` (number, HTTP 200) | 2 direct |

<details>
<summary><strong>LAINE-001</strong> [<code>HIGH</code> | <code>CONFIRMED</code>] <code>GET /orders/:id</code> — Removed response field `total` (number, HTTP 200)</summary>

- **Producer:** `orders-api/openapi.yaml:19:19 (/paths/~1orders~1{id}/get/responses/200/content/application~1json/schema/properties/total)` (revision `dece08b`)
- **Affected consumers (2):**
  - `billing-api` [`CONFIRMED`] — `billing-api/src/invoice.ts:4` (commit `c620ad4`)
    - Path: `GET /orders/:id -> HTTP call @ billing-api/src/invoice.ts:2 -> read `total` @ billing-api/src/invoice.ts:4`
  - `storefront-web` [`CONFIRMED`] — `storefront-web/src/summary.ts:4` (commit `2cb7d69`)
    - Path: `GET /orders/:id -> HTTP call @ storefront-web/src/summary.ts:2 -> read `total` @ storefront-web/src/summary.ts:4`

</details>
````
