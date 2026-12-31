# Laine

Find which repositories break when an API changes, down to the file and line.

[![CI](https://github.com/javierhr1/laine/actions/workflows/ci.yml/badge.svg)](https://github.com/javierhr1/laine/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)

[Install](./docs/installation.md) · [Configuration](./docs/configuration.md) · [MCP](./docs/mcp.md) · [GitHub Action](./docs/github-action.md) · [Languages](./docs/languages.md) · [Architecture](./docs/architecture.md)

You change or remove a field in an API, and the code that uses it lives in other repositories. Laine compares the API change against your local repositories and reports the breaking calls by file, line, and commit in terminal, JSON, Markdown, or SARIF. It reads Git directly from disk, without starting services, installing dependencies, or running repository code.

## Example Output

Run `laine check` from a folder holding `orders-api`, `billing-api`, and `storefront-web` after removing `total` from `orders-api/openapi.yaml` (omitted lines marked `...`):

```bash
laine check
```

```text
Target: orders-api (41deb26 -> WORKTREE)
...
Coverage: INCOMPLETE | producer base: 1/1 analyzed, 1 read, 0 failed | producer head: 1/1 analyzed, 1 read, 0 failed | consumers: 2/2 analyzed, 2 read, 0 failed
  - Consumers were inferred without a laine.toml, so some may be missing. Declare the services and their [[clients]] in a laine.toml for a definite result.
BREAKING CHANGE [Confirmed | High] (LAINE-001)
  Endpoint: GET /orders/:id
  Change:   Removed response field `total` (number, HTTP 200)
  ...
  Affected consumers (2):
    1. billing-api [Confirmed]
       File: billing-api/src/invoice.ts:4 (commit fa4d541)
       ...
    2. storefront-web [Confirmed]
       File: storefront-web/src/summary.ts:5 (commit 90727f5)
       ...
RESULT: POLICY BLOCKED (exit code 2) — 1 finding(s) meet or exceed fail_on threshold (High)
```

## Install

Requires Rust `1.98.0+` and Git on `PATH`:

```bash
cargo install --locked --git https://github.com/javierhr1/laine laine-cli
```

Find prebuilt binaries on the [releases page](https://github.com/javierhr1/laine/releases). See [the installation guide](./docs/installation.md) for platform support and checksum verification.

<details>
<summary>Scoop and Homebrew for published releases</summary>

```bash
# Windows (Scoop)
scoop bucket add laine https://github.com/javierhr1/laine
scoop install laine/laine
# macOS ARM64 and Linux x64 (Homebrew)
brew tap javierhr1/laine https://github.com/javierhr1/laine
brew install javierhr1/laine/laine
```

</details>

## Quick Start

```text
projects/
├── orders-api/
├── billing-api/
└── storefront-web/
```

Without a `laine.toml`, where you run Laine decides what it reads:
- From `projects/`, it reads every Git repository directly inside it.
- From inside `orders-api/`, it reads only that repository and marks coverage `INCOMPLETE` so you know sibling consumers were not checked.

From the parent folder:

```bash
# Uncommitted API changes (add --staged for staged changes only)
laine check
# Committed revisions (formats: terminal, json, markdown, sarif)
laine analyze --repo orders-api --base main --head my-change --format json
# Preview a change before editing the API
laine simulate --service orders-api --method GET --path '/orders/:id' \
  --change remove-response-field --field total --format json
```

Each finding lists the changed endpoint, source location, confidence (`Confirmed`, `Likely`, `Possible`, `Unknown`), severity (`Critical`, `High`, `Medium`, `Low`), and affected consumer call sites.

Without a `laine.toml`, coverage is always `INCOMPLETE` because consumers are inferred or only one repository was read, so some consumers may be missing. Add a `laine.toml` for definite results (see [Tell Laine which repositories belong together](#tell-laine-which-repositories-belong-together)).

| Exit code | Meaning |
| --- | --- |
| `0` | Passed policy or command succeeded |
| `1` | Configuration, Git, OpenAPI, validation, or runtime error |
| `2` | Breaking change blocked by `[policy]` |
| `64` | Invalid usage of `analyze`, `check`, `consumers`, `simulate`, or `workspace validate` |

Other subcommands exit `2` on invalid usage; see [docs/configuration.md#cli-exit-codes](./docs/configuration.md#cli-exit-codes).

## AI Agents (MCP)

`laine mcp` runs a read-only stdio server so coding agents can discover workspaces, list endpoint consumers before editing routes, analyze diffs, simulate changes, explain policy rules, and validate configuration.

```bash
# Claude Code
claude mcp add --transport stdio --scope user laine -- laine mcp --no-cache --no-snippets
# Codex
codex mcp add laine -- laine mcp --no-cache --no-snippets
```

<details>
<summary>VS Code (Copilot)</summary>

Add to `~/.copilot/mcp-config.json` (user) or `.mcp.json` (workspace root):

```json
{ "mcpServers": { "laine": { "type": "stdio", "command": "laine", "args": ["mcp", "--no-cache", "--no-snippets"], "tools": ["*"] } } }
```

</details>

Give agents [`skills/laine/SKILL.md`](./skills/laine/SKILL.md) as their playbook; see [docs/mcp.md](./docs/mcp.md) for all tools and options.

To install the skill for all your projects, copy the `skills/laine` folder to `~/.claude/skills/` (Claude Code) or `~/.agents/skills/` (Codex).

## Check every pull request automatically

The composite GitHub Action posts or updates one sticky PR comment (with `--no-snippets`) and exits `2` when breaking changes violate `[policy]`:

> **Policy:** POLICY BLOCKED (exit code 2) — 1 finding(s) meet or exceed fail_on threshold (High) | **Target:** `orders-api` (`41deb26` -> `5e60cb1`)<br>
> **Summary:** 1 breaking change(s) | 2 direct consumer ref(s) | 0 indirect consumer(s) | 0 unresolved call(s)
>
> | ID | Severity | Confidence | Endpoint | Change | Consumers |
> | --- | --- | --- | --- | --- | --- |
> | `LAINE-001` | `HIGH` | `CONFIRMED` | `GET /orders/:id` | Removed response field `total` (number, HTTP 200) | 2 direct |

Minimal step (`fetch-depth: 0` on the API checkout, `pull-requests: write` for comments; defaults to `format: markdown`, `comment-pr: "true"`):

```yaml
- uses: javierhr1/laine@v0.3.0
  with:
    config: laine.toml
    repo: orders-api
    base: ${{ github.event.pull_request.base.sha }}
    head: ${{ github.event.pull_request.head.sha }}
    laine-version: v0.3.0
```

See [docs/github-action.md](./docs/github-action.md) for the complete workflow, inputs, outputs, private repo tokens, SARIF upload, and full comment sample.
Keep the Action ref and `laine-version` on the same published release tag to download the prebuilt binary. Set `laine-version: source` to compile with Cargo if no compatible binary is on `PATH`.

## Tell Laine which repositories belong together

`laine.toml` is an optional file next to your repositories that lists which repositories belong together and where each API is called (`base_urls`, `[env]`, `[[clients]]`). With it, complete coverage is possible, and `laine check` works from inside any listed API repository (from a consumer-only repository, it prints the command for each listed API). Run `laine init --scan` to write `laine.toml` in the current folder, or add `--workspace <name>` to save it at `~/.laine/configs/<name>.toml` (or `$LAINE_HOME/configs/<name>.toml`) and register it in `~/.laine/workspaces.toml`.

```toml
version = 1

[[services]]
name = "orders-api"
path = "./orders-api"
openapi = "openapi.yaml"
base_urls = ["http://orders-api"]

[[services]]
name = "billing-api"
path = "./billing-api"

[[services]]
name = "storefront-web"
path = "./storefront-web"
```

Omitting `[policy]` or `fail_on` in `laine.toml` defaults `fail_on` to `low` (any breaking finding blocks); zero-config runs and `laine init --scan` use `high`. See [docs/configuration.md](./docs/configuration.md) for all keys, monorepos, caching, and encoding/symlink rules.

## Supported Languages and Limits

- **APIs:** OpenAPI 3.0/3.1 (YAML/JSON, any backend language), Express, Fastify (with TypeBox, Zod, and JSON Schema contracts), Laravel, FastAPI, and Flask.
- **Consumers:** TypeScript, JavaScript, and Vue SFC (`fetch`, `axios`, custom `[[clients]]`, cross-file dataflow, return types, Zod), Python (`requests`, `httpx`), and PHP (Laravel `Http`, Guzzle).

Analysis is static-only: Laine never executes repository code or reads `node_modules`, bounds cross-file TypeScript propagation to 6 hops, skips symbolic links, and surfaces dynamic URLs as `UNKNOWN` rather than guessing. See [docs/languages.md](./docs/languages.md).

## Documentation

- [IR & JSON Spec (`schema_version: 1`)](./docs/ir-spec.md) and [JSON Schema](./schemas/ir-v1.schema.json) — report schema, confidence/severity matrix, and SARIF mapping
- [Benchmarks](./docs/benchmarks.md) — evaluation corpus and measured release timings
- ADRs: [001 Rust & Oxc](./docs/adr/001-rust-and-oxc.md), [002 Deterministic IR & Certainty](./docs/adr/002-deterministic-ir-and-certainty.md), [003 Multi-Language Architecture](./docs/adr/003-multi-language-architecture.md)
- [AI Agent Skill](./skills/laine/SKILL.md) — verified CLI workflow for coding agents

See [CONTRIBUTING.md](./CONTRIBUTING.md) to contribute. Released under the [MIT License](./LICENSE).
