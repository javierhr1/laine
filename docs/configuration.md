# Configuration Reference (`laine.toml`)

Laine can analyze repositories without a configuration file, or read an explicit `laine.toml` for definite consumer coverage, custom HTTP clients, monorepo scopes, and policy rules.

## Minimal Example

```toml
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

[[services]]
name = "storefront-web"
path = "./storefront-web"
```

## Configuration Keys

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `version` | integer | required | Configuration schema version. Must be `1`. |
| `cache_path` | string | `$LAINE_HOME/cache/<workspace-hash>.sqlite3` | Path to the SQLite extraction cache file. Relative paths resolve from the `laine.toml` directory. |
| `env.<NAME>` | string | `{}` | Static environment variable values used to resolve `process.env.*`, `import.meta.env.*`, Python `os.getenv`/`os.environ`, and PHP `env()`/`config()`. |
| `policy.fail_on` | string | `"low"` in `laine.toml` (`"HIGH"` in zero-config and `init --scan`) | Minimum finding severity that exits with code `2`: `low`, `medium`, `high`, or `critical` (case-insensitive). |
| `policy.ignore_endpoints` | array of strings | `[]` | Endpoint patterns filtered out before policy evaluation. |
| `policy.fail_on_unresolved` | boolean | `false` | When `true`, any `UNKNOWN` HTTP call exits with code `2`. |
| `services[].name` | string | required | Unique, non-empty service identifier used in reports, CLI flags, and `[[clients]]`. |
| `services[].path` | string | required | Path to the local Git checkout. Relative paths resolve from the `laine.toml` directory. |
| `services[].subdir` | string | none | Service directory relative to the Git checkout root, for monorepos. Must not contain `..`. |
| `services[].include` | array of strings | `[]` | Git-relative POSIX globs that replace the default `subdir` directory filter. Must not contain `..`. |
| `services[].openapi` | string | none | OpenAPI 3.0 or 3.1 YAML/JSON path relative to the service directory. |
| `services[].base_urls` | array of strings | `[]` | Absolute `http://` or `https://` base URLs owned by this service. |
| `services[].routes.framework` | string | required if `[services.routes]` is set | Backend route framework: `express`, `fastify`, `laravel`, `fastapi`, or `flask`. |
| `services[].routes.files` | array of strings | `[]` (Laravel defaults to `routes/api.php` and `routes/web.php`) | Route files relative to the service directory. |
| `services[].routes.prefix` | string | none | Mount prefix prepended to extracted routes (for example `"/api"`). |
| `clients[].callee` | string | required | Function or client object pattern (for example `getClient().fetch`, `$fetch`, or `apiClient`). |
| `clients[].consumer_service` | string | none (workspace-wide) | Restricts the mapping to one service declared in `[[services]]`. |
| `clients[].target_service` | string | required | Producer service name from `[[services]]` targeted by relative paths on this client. |
| `clients[].path_prefix` | string | none | Path prefix prepended to relative URLs passed to this client (for example `"/api"`). |

## Complete Example

```toml
version = 1
cache_path = ".cache/laine.sqlite"

[env]
VITE_API_URL = "https://api.example.internal"
ORDERS_API_URL = "http://orders-api"

[policy]
fail_on = "high"
ignore_endpoints = ["/health", "/internal/*", "GET /orders/:id/debug"]
fail_on_unresolved = false

[[services]]
name = "orders-api"
path = "./orders-api"
openapi = "openapi.yaml"
base_urls = [
  "http://orders-api",
  "https://api.example.internal/orders"
]

[services.routes]
framework = "express"   # express | fastify | laravel | fastapi | flask
files = ["src/routes/orders.ts"]
prefix = "/api"

[[services]]
name = "billing-api"
path = "./billing-api"

[[services]]
name = "storefront-web"
path = "./storefront-web"

[[clients]]
callee = "getClient().fetch"
consumer_service = "storefront-web"
target_service = "orders-api"
path_prefix = "/api"
```

## Services (`[[services]]`)

Every repository participating in the dependency graph is declared in `[[services]]`. Service names must be non-empty and unique.

- **Producer contract sources:** Set `openapi`, `[services.routes]`, or both. When both are configured, Laine also reports OpenAPI-vs-code discrepancies (`undocumented_in_open_api` and `missing_in_code`).
- **Route file scanning:**
  - For `laravel`, an empty `routes.files` defaults to `["routes/api.php", "routes/web.php"]`.
  - For `express`, `fastify`, and `fastapi`, Laine also scans other source files in the service scope for router mounts and plugin registrations. A listed router with no mount chain, or a listed mount exposing an unlisted operation, marks route extraction incomplete.
  - For `flask`, an empty `routes.files` scans all Python files in the service scope.
- **OpenAPI rename tracking:** When Git detects a rename of the configured OpenAPI file between `base` and `head` (`git diff -M`), `analyze` and `check` compare both paths and cite each revision's filename. Stage a local rename so Git can detect it.

See [Supported Languages and Frameworks](./languages.md) for what each extractor reads.

## Base URLs (`base_urls`) and Environment Variables (`[env]`)

Consumer HTTP calls match a producer by comparing resolved absolute URLs against each service's `base_urls`.

- `base_urls` entries must be absolute `http://` or `https://` URLs with a host.
- Laine strips userinfo credentials, query strings, and fragments when matching URLs and when saving configs with CLI commands.
- **Longest-prefix precedence:** When a URL matches multiple `base_urls` on path segment boundaries, Laine picks the longest normalized base URL prefix.
- **Base URL ties:** If two different services claim the same longest matching base URL, `laine workspace validate` reports `ambiguous_base_url` and extraction rejects the call as ambiguous instead of guessing.
- `[env]` provides static values for environment variables referenced in consumer URLs (such as `process.env.ORDERS_API_URL`, `import.meta.env.VITE_API_URL`, `os.getenv("ORDERS_API_URL")`, or Laravel `env()`/`config()`). Unmapped variables produce `UNKNOWN` unresolved calls.

## Custom HTTP Clients (`[[clients]]`)

Use `[[clients]]` for thin wrappers or preconfigured HTTP clients that accept relative paths:

- `callee` can match a direct call (`getClient().fetch`, `$fetch`, `fetchApi`) or a client object (`apiClient`, matching `.get`, `.post`, `.put`, `.patch`, `.delete`, `.fetch`).
- Passing an absolute `http://` or `https://` URL to a custom client still resolves against `base_urls` rather than `target_service`.
- `consumer_service` scopes the entry to one service from `[[services]]`. The same `callee` can target different producers in different repositories. Entries without `consumer_service` act as workspace-wide fallbacks.
- **Precedence:** For a given `callee`, a consumer's own `consumer_service` entry overrides any workspace-wide entry.
- **Rescans and renames:** `laine init --scan`, `laine workspace edit`, and `laine repo add` preserve existing `[[clients]]` mappings. Remove a global entry if you want Laine to infer per-consumer mappings for that `callee`. If you rename a service manually in `laine.toml`, update every `consumer_service` and `target_service` that references it.
- **Tie rules:** During `init --scan`, `workspace edit`, and `repo add`, Laine matches wrapper paths against producer OpenAPI specs and supported framework routes. When multiple producers tie at the highest positive match score, Laine prints the candidate service names to stderr and leaves the wrapper unmapped. Add a `[[clients]]` entry with `consumer_service` and `target_service` to resolve the tie.

## Policy (`[policy]`)

`[policy]` controls which findings cause `laine analyze`, `laine check`, and `laine simulate` to exit with code `2`.

### `fail_on` Defaults

The default value of `fail_on` depends on how the workspace is loaded:

| Mode | Default `fail_on` | Notes |
| --- | --- | --- |
| `laine.toml` with `[policy]` or `fail_on` omitted | `low` | Any breaking contract finding exits with code `2`. This also applies to starter files written by `laine init` without `--scan`. |
| `laine init --scan` | `HIGH` | Writes `[policy]` with `fail_on = "HIGH"` explicitly. |
| Zero-config ephemeral mode (no `laine.toml`) | `HIGH` | Uses an in-memory policy with `fail_on = HIGH`. |

Severity names in `laine.toml` are case-insensitive (`low`, `medium`, `high`, `critical`). See [IR & JSON Report Specification](./ir-spec.md) for how severity levels are assigned.

### `ignore_endpoints`

`ignore_endpoints` removes matching findings before `fail_on` is evaluated. Supported patterns:

- Exact paths: `"/health"`, `"/orders/me"`
- Parameter patterns and single-segment wildcards: `"/orders/:id"`, `"/internal/*"`
- Recursive prefix globs: `"/internal/**"` (matches `/internal` and any path beneath it)
- Method-qualified patterns: `"GET /orders/:id"`, `"POST /internal/**"`

Patterns match only when they cover the endpoint. A literal rule such as `"GET /orders/me"` ignores `GET /orders/me` without hiding `GET /orders/:id`.

### `fail_on_unresolved`

When `fail_on_unresolved = true`, any `UNKNOWN` call in `unresolved_calls` blocks the policy with exit code `2`, even when there are zero findings.

### CLI Exit Codes

| Exit Code | Commands | Meaning |
| --- | --- | --- |
| `0` | All commands | Success, or policy passed. |
| `2` | `analyze`, `check`, `simulate` | Policy blocked (`fail_on` threshold met or `fail_on_unresolved` triggered). |
| `1` | All commands | Configuration, Git, OpenAPI, validation, or runtime error. |
| `64` | `analyze`, `check`, `consumers`, `simulate`, `workspace validate` | Invalid command-line arguments or flags. In `--format json`, emits a `CliErrorReport` on stdout. |
| `2` | Top-level `laine`, `init`, `workspace` (`add`, `edit`, `list`, `remove`), `repo` (`add`, `remove`), `index`, `mcp` | Invalid command-line arguments or flags (Clap default). |

## Cache (`cache_path`)

Laine caches extracted per-repository and per-blob consumer facts in SQLite.

- **Default path:** `$LAINE_HOME/cache/<workspace-hash>.sqlite3`, or `~/.laine/cache/<workspace-hash>.sqlite3` when `LAINE_HOME` is unset (`%USERPROFILE%\.laine\cache\` on Windows).
- **Explicit path:** Set `cache_path` in `laine.toml`. Relative paths resolve from the directory containing `laine.toml`.
- **Cache keys:** Repository snapshots are keyed by repository name, revision (commit SHA, or revision plus content fingerprint for `STAGED` and `WORKTREE`), a configuration hash (`base_urls`, `subdir`/`include`, `clients`, `env`), and the cache schema version.
- **Compatibility and retention:** Laine rebuilds older or damaged derived cache tables while preserving external tables. If the database uses a newer physical cache schema version (`version > 2`), opening the cache returns an error. Retention pruning runs on open and write: entries older than 30 days expire, and storage is capped at 16 snapshots per `(repo, config_hash)` bucket, 256 total repository snapshots, and 20,000 blob entries.
- **Availability:** `analyze`, `check`, `consumers`, and `simulate` continue without persisted snapshots if the cache cannot be opened, or when `--no-cache` is passed. `laine index` requires a writable cache.

## Monorepos, `subdir`, and `include`

Multiple `[[services]]` entries can point to the same Git checkout `path` by setting distinct `subdir` values relative to the checkout root. Laine resolves `openapi` and `routes.files` relative to each service's `subdir`.

Optional `include` globs are Git-relative POSIX patterns (`*`, `?`, `**`) that replace the default `subdir` directory filter so a service can also scan shared packages:

```toml
[[services]]
name = "orders-api"
path = "./monorepo"
subdir = "apps/orders-api"
base_urls = ["http://orders-api"]

[services.routes]
framework = "fastify"
files = ["src/routes.ts"]

[[services]]
name = "storefront-web"
path = "./monorepo"
subdir = "apps/storefront-web"
include = ["apps/storefront-web/**", "packages/orders-client/**"]
```

You can also register monorepo services with `laine repo add`:

```bash
laine repo add ./monorepo --name orders-api --subdir apps/orders-api \
  --framework fastify --base-url http://orders-api
laine repo add ./monorepo --name storefront-web --subdir apps/storefront-web
```

Validation rules for shared checkouts:

- Two services sharing a checkout and `subdir` with overlapping `include` patterns fail validation (`duplicate_service_path`).
- Nested `subdir` paths within the same checkout emit a validation warning (`overlapping_service_scope`).
- Neither `subdir` nor `include` may be absolute or contain `..`.

## Workspaces and the Registry

Named workspaces are stored in `$LAINE_HOME/workspaces.toml` (default `~/.laine/workspaces.toml`), mapping a portable workspace name to a `laine.toml` path. Managed configs created by `laine init --workspace <name>` are saved at `$LAINE_HOME/configs/<name>.toml`.

```bash
# Discover Git repos and register a managed workspace
laine init --scan --workspace commerce
laine init --scan ./projects --select orders-api,storefront-web --workspace commerce

# Register an existing laine.toml (use --replace to overwrite an existing name)
laine workspace add commerce ./laine.commerce.toml
laine workspace add commerce ./laine.commerce.toml --replace

# List, edit, validate, or unregister workspaces
laine workspace list
laine workspace edit commerce
laine workspace validate commerce --format json
laine workspace validate --all --strict
laine workspace remove commerce
```

- `laine workspace remove <name>` unregisters the workspace without deleting its `laine.toml`.
- `laine init --workspace <name> --force` overwrites an existing managed config and updates its registration.
- **Interactive picker:** `laine init --scan` and `laine workspace edit` open a terminal multi-select picker when neither `--select` nor `--all` is given (`Up`/`Down`, `j`/`k`, or `w`/`s` to move; `Space` to toggle; `a` to toggle all; `Enter` to confirm; `Esc`/`q` to cancel). In CI or when stdin or stderr is redirected, pass `--select <repo1,repo2>` or `--all`.
- **Workspace edits:** `laine workspace edit` pre-checks current repositories and preserves `policy`, `cache_path`, manual `[env]`/`[[clients]]` entries, and configured service names and overrides for repositories at the same path.

### Workspace Resolution Precedence

When `--config` and `--workspace` are omitted, `check`, `consumers`, `simulate`, and `workspace validate` resolve the workspace in this order:

1. Explicit `--config <path>` or `--workspace <name>` (never falls back to zero-config).
2. The nearest `laine.toml` in the current directory or an ancestor that covers the current directory or requested service. If the nearest `laine.toml` cannot be loaded, the command fails with that error.
3. A matching workspace registered in `$LAINE_HOME/workspaces.toml`. Matching more than one registered workspace fails and asks for `--workspace <name>`.
4. If an ancestor `laine.toml` exists but does not cover the current directory or service, Laine fails rather than falling back to zero-config.
5. **Ephemeral single-repo mode:** inside a Git repository, Laine synthesizes an in-memory workspace for that repository alone.
6. **Ephemeral multi-repo mode:** in a folder holding immediate child Git repositories (up to 256 directory entries and 32 repos; skips hidden, `node_modules`, `target`, `vendor`, `dist`, `build`, and unsafe OS/home/temp roots), Laine synthesizes an in-memory workspace and infers consumers.

Without a `laine.toml`, coverage is never reported as complete (`coverage.complete` is `false`). Every report that depends on finding consumers adds one diagnostic explaining whether Laine read only the current repository, read the only repository in the folder, or inferred consumers across several repositories. This notice does not change the exit code. Declare the services and their `[[clients]]` in a `laine.toml` for definite results.

`laine analyze` and `laine index` are stricter when `--config` and `--workspace` are omitted: they always load the nearest `laine.toml` instead of falling back to the registry (`index` also requires a parent `laine.toml` to cover the current directory). See [MCP Server](./mcp.md#zero-config-workspace-discovery) for zero-config attribution details.

### Consumer-Only Checkouts and Consumer Revisions

- Running `laine check` from a configured service that has neither `openapi` nor `routes` exits with code `1` and prints `laine check --config "<path>" --repo "<producer>"` for each configured producer. You can also pass `--workspace <name> --repo <producer>`.
- Consumer scans read `HEAD` by default. Pass `--consumer-revision staged` to read the Git index or `--consumer-revision worktree` to read local files (including client code inside the producer checkout). For example: `laine check --staged --consumer-revision staged`.

## Initializing and Managing Repositories (`init --scan`, `repo add`)

### `laine init` and `laine init --scan`

- `laine init` creates a starter `laine.toml` in the current directory (or `--path <path>`, or `~/.laine/configs/<name>.toml` when `--workspace <name>` is given). Pass `--force` to overwrite.
- `laine init --scan [<dir>]` scans immediate child directories for Git repositories (default `.`), detects OpenAPI files, backend route frameworks, non-secret HTTP URLs in `.env.example` and `.env.development`, and custom `[[clients]]` wrappers, and writes `[policy]` with `fail_on = "HIGH"`.

### `laine repo add` and `laine repo remove`

```bash
laine init
laine repo add ./orders-api
laine repo add ./billing-api --openapi spec/billing.yaml --base-url http://billing-api
laine repo add ./laravel-api --framework laravel --base-url https://api.example.internal
laine index --config laine.toml
```

- `repo add` resolves `<path>` from your current directory and stores the Git checkout root (relative if inside the config directory, otherwise absolute). If `<path>` points to a subdirectory inside a checkout and `--subdir` is omitted, Laine sets `subdir` automatically.
- Use `--workspace <name>` to update a registered workspace instead of `--config laine.toml`.
- **Detection:** without `--openapi` and `--framework`, `repo add` detects the OpenAPI file and backend framework with the same code as `init --scan`, inside the service directory, and writes the same `openapi`, `routes` (including `files` and `prefix`), and `base_urls = ["http://<name>"]`. `--base-url` replaces that default. It prints one line with what it wrote. As with `init --scan`, only the first OpenAPI file and the first framework found are used, and a manifest that cannot be used is reported as a warning.
- **Consumer only:** when nothing is detected, the service is still added, without `openapi` or `routes`, and Laine does not treat it as an API. To change that, run `laine repo remove <name>` and add it again with `--openapi` or `--framework`.
- **Explicit flags:** `--openapi` or `--framework` turns detection off; only the values you pass are written.
- `--framework` accepts `express`, `fastify`, `laravel`, `fastapi` (alias `fast-api`), or `flask`.
- `laine repo remove <name>` removes the service and any `[[clients]]` entry whose `target_service` or `consumer_service` matches `<name>`.

## Encoding and Symlink Rules

- **UTF-8:** Source files in commits, the index, and the worktree are decoded as strict UTF-8. Invalid UTF-8 bytes cause the file to be skipped and reported as incomplete coverage (`file_read_failed`).
- **UTF-8 BOM:** OpenAPI documents (and PHP consumer source files) accept an optional leading UTF-8 byte order mark (`U+FEFF`).
- **Symbolic links:** Laine never reads or follows symbolic links (Git mode `120000`, Unix symlinks, or Windows reparse points and junctions) in commits, the index, or the worktree. Worktree reads are also confined to the canonical checkout root. Skipped candidate files are recorded as `file_read_failed` and mark coverage incomplete.
