# Laine MCP server

Run `laine mcp` to give an MCP client read-only access to Laine reports over stdio. The server reads one JSON-RPC message per line and writes responses to stdout. It sends transport diagnostics to stderr and exits when stdin closes.

## Client setup

You can register a single global `laine mcp` server once and use it across any Git repository or multi-repo workspace, with or without a `laine.toml` file. For clients that use an `mcpServers` configuration, an example global entry is:

```json
{
  "mcpServers": {
    "laine": {
      "command": "laine",
      "args": ["mcp", "--no-cache", "--no-snippets"]
    }
  }
}
```

Use an absolute executable path if the client cannot find `laine` on its PATH. To pin the server to a specific configuration by default, pass `--config /path/to/laine.toml` or `--workspace <name>`. When both startup flags are omitted, Laine resolves the workspace per tool call from the tool's `cwd` (or the server's current working directory if `cwd` is omitted).

An explicit tool `config` or `workspace` overrides the server's selection for that call. When both are supplied, `config` takes precedence. For validation, the workspace selector is called `name`. Relative tool config paths are resolved from the supplied tool `cwd` or the server's current directory. Startup config paths are relative to the server's current directory.

The `initialize` reply carries `instructions` that tell the agent to check with Laine before judging an API change. A client that asks for an unsupported protocol version is offered `2025-06-18`.

The [agent skill](../skills/laine/SKILL.md) is optional. Copy the `skills/laine` folder to `~/.claude/skills/` or `.claude/skills/` for [Claude Code](https://code.claude.com/docs/en/skills), or to `~/.agents/skills/` or `.agents/skills/` for [Codex](https://learn.chatgpt.com/docs/build-skills).

## Zero-config workspace discovery

When neither `config` nor `workspace` is provided, Laine resolves the workspace in the following order:

1. The nearest `laine.toml` at or above `cwd`. If it cannot be loaded, every tool and command fails with that file's error; nothing else is tried. A valid `laine.toml` in `cwd` or an ancestor is used when it contains `cwd` or declares the requested `repo` or `service`.
2. A workspace registered in `$LAINE_HOME/workspaces.toml` (or `~/.laine/workspaces.toml`) that matches the same way. A directory that matches several registered workspaces is an error.
3. If a `laine.toml` exists at or above `cwd` but none of the above matched, Laine reports that it does not cover the request. It never falls back to a zero-config mode from there.
4. **Ephemeral single-repo mode:** if `cwd` is inside a Git repository, Laine synthesizes an in-memory workspace from the repository root (auto-detecting OpenAPI documents and supported route frameworks) without creating `laine.toml` or modifying the repository.
5. **Ephemeral multi-repo mode:** otherwise, if `cwd` is a directory with immediate child Git repositories, Laine synthesizes an in-memory workspace across them and infers HTTP wrapper clients.

Zero-config inference reads the Git revisions the request asks for: producer sources come from the producer revisions (`head` and `base`, or `producer_revision`), and wrapper clients and `.env.example` or `.env.development` hints come from `consumer_revision`. Each repository is resolved with its own hints only; two frontends can define `API_URL` differently. Only a `WORKTREE` revision reads the working tree, and symlinks and junctions are never followed.

The multi-repo scan is one level deep, does not follow directory symlinks, and skips hidden, `node_modules`, `target`, `vendor`, `dist`, and `build` directories. It stops with an error above 256 directory entries or 32 repositories. Filesystem roots, the home directory, the temporary directory itself, and operating system directories are never scanned.

Without a `laine.toml`, some consumers may be missing. In both ephemeral modes, every report that depends on finding consumers sets `coverage.complete` to `false` and says why in one diagnostic, even when it finds no consumer. The text depends on what was read: only the current repository (single-repo), the only repository found in the folder, or several repositories whose consumers were inferred. `laine_explain_policy` says it in a `Warning:` text block, and SARIF output in a tool notification. This notice does not change the exit code. When only one repository was read and a report with breaking changes passes, the policy reason says that consumers in other repositories were not checked. Declare the services and their `[[clients]]` in a `laine.toml` for a definite result.

Every repository can be a consumer, including one that publishes an API. Its calls to its own API are not reported as consumers. Laine attributes each call separately:

- A base URL that names a repository (`http://<repository>`) decides the target.
- A relative call through a wrapper such as `apiClient` goes to the only producer that publishes its route. When several do, it goes to the one that publishes every known route of that wrapper.
- A call stays unattributed when nothing tells its producers apart, when its base URL variable is undefined or names a host outside the workspace, or when a repository that publishes an API uses a client that looks like a router. A relative call through a wrapper whose base URL is undefined or a development address such as `http://localhost:3000` is still attributed by its route, with a diagnostic.
- A gateway that forwards a route it also publishes, such as `const createOrder = (payload) => client.post('/orders', payload)`, needs a base URL that names the backend. Without one it is not reported as a consumer, and a diagnostic names its file. Route registrations such as `router.post('/orders', handler)` are not calls.

Reports for the producers such a call may target add a diagnostic for it, as they also do when a file that decides detection, or another producer's spec or routes, cannot be read, decoded, or parsed. Laine also adds a `Warning:` text block to the tool result, a `warnings` list to the discovery report, and an `ambiguous_client_mapping` warning to workspace validation. To resolve it, declare the target in a `[[clients]]` entry of a workspace TOML, or set the base URL variable to `http://<repository>` in the consumer's `.env.example`.

`laine analyze` and `laine index` are stricter than the tools when `--config` and `--workspace` are omitted: the nearest `laine.toml` is the one used, so they fail when it lacks the requested service instead of falling back to a registered workspace. `index` also requires a parent file to cover the current directory.

For a single global MCP server, the recommended agent workflow is:

1. Call `laine_workspace_discover` with `cwd` set to the active repository or project folder. Its report always lists the registered workspaces, even when `cwd` resolves to nothing.
2. Check `resolved.mode` and `resolved.services` to confirm which producer services and resolution mode apply.
3. Pass `cwd` (plus `repo` or `service` when multiple producers exist, or `workspace`/`config` to target a specific configuration) to `laine_analyze`, `laine_consumers`, `laine_simulate_change`, `laine_explain_policy`, or `laine_workspace_validate`.

## Tools

| Tool | Inputs | Structured result |
| --- | --- | --- |
| `laine_workspace_discover` | Optional `cwd`, `config`, and `workspace`. | Workspace discovery report (`schema_version`, `registered_workspaces`, and `resolved` workspace details) without writing cache or workspace files. |
| `laine_consumers` | Required `method` and `path`. Optional `service`, response `field`, and `producer_revision` (default `HEAD`). | The same versioned endpoint report as `laine consumers --format json`. |
| `laine_simulate_change` | Required `method`, `path`, and `change`. Optional `service`, `producer_revision` (default `HEAD`), and change-specific fields below. | The same IR v1 impact report as `laine simulate --format json`, including policy and consumer evidence. Both producer revision fields identify the selected snapshot. |
| `laine_analyze` | Optional producer `repo`, `base` (default `HEAD`), `head` (default `WORKTREE`), and `staged` (sets head to `STAGED`). | The same versioned impact report as `laine analyze --format json` for equivalent revisions and options. |
| `laine_explain_policy` | Optional `endpoint` object with `method` and `path`. Pass `repo` to also evaluate a diff with optional `base` and `head`, using the analysis defaults. | Effective `fail_on`, `ignore_endpoints`, and `fail_on_unresolved`. Includes endpoint matches or the diff's policy decision, finding dispositions, unresolved calls, and coverage when requested. |
| `laine_workspace_validate` | Optional `config`, registered workspace `name`, or `all: true` for the entire registry. `all` is exclusive with `config` and `name`. Set `strict: true` to treat warnings as validation failures. | The same versioned validation report as `laine workspace validate --format json`. |

All tools accept `cwd` and `config`. All tools except `laine_workspace_validate` also accept `workspace`, and the analysis, consumer lookup, simulation, and policy tools additionally accept `consumer_revision` (`head` by default, or `staged` or `worktree`) and `no_cache`. When `repo` or `service` is omitted for analysis, simulation, or consumer lookup, Laine infers it from `cwd` as in `laine check` (including auto-selecting the unique producer in single-repo and multi-repo zero-config workspaces). If no tool directory is given, the server uses its process working directory. The supported HTTP methods are `GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`, `OPTIONS`, and `TRACE`.

### Discover a workspace

Call `laine_workspace_discover` to inspect what Laine resolves for a directory and which workspaces are registered locally. It advertises `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, and `openWorldHint: false`, and never writes to disk.

For example:

```json
{
  "cwd": "/path/to/my-repo"
}
```

Its `structuredContent` contains:

- `schema_version`: schema version (`1`).
- `registered_workspaces`: sorted entries from `$LAINE_HOME/workspaces.toml` (`name`, `config_path`, and `exists`), allowing agents to discover registered workspaces even when the server starts in `$HOME`.
- `resolved`: the effective resolution for `cwd`, `config`, or `workspace`, containing:
  - `mode`: one of `"file"`, `"registered"`, `"ephemeral_single_repo"`, `"ephemeral_multi_repo"`, or `"none"`.
  - `workspace_name`: registered workspace name when `mode` is `"registered"`.
  - `config_path`: path to `laine.toml` when resolved from a file or registry entry.
  - `root`: canonical base directory for the resolved workspace.
  - `services`: discovered services (`name`, `is_producer`, `openapi`, `framework`, and `detected_kind`), omitting URL credentials and `env` values.
  - `detected_clients_count`: number of configured or inferred HTTP wrapper clients.
  - `warnings`: ambiguous wrapper mappings, present only when there are any.
  - `code`, `reason`, and `hint`: returned when `mode` is `"none"` (for example, for the home directory, an empty folder, or a broken `laine.toml`). The call still succeeds.
- `registry_error`: present only when the workspace registry cannot be read.

`root`, `services`, and `detected_clients_count` are omitted when `mode` is `"none"`. A service's `detected_kind` is `null` when its directory does not exist.

### Query endpoint consumers

For example, call `laine_consumers` with:

```json
{
  "cwd": "/path/to/my-repo",
  "service": "customer-service",
  "method": "GET",
  "path": "/customers/:id",
  "field": "fullName"
}
```

### Simulate a contract change

Use a route template or concrete URL path, such as `/customers/:id` or `/customers/42`. When a concrete path matches multiple route patterns, provide an exact template. Laine can also simulate a change for an undocumented path.

| `change` | Required fields | Optional fields |
| --- | --- | --- |
| `remove-endpoint` | None | None |
| `remove-response-field` | `field` | `status_code` |
| `change-response-field-type` | `field`, `to` | `status_code` |
| `make-response-field-optional` | `field` | `status_code` |
| `add-required-request-field` | `field`, `type` | None |
| `add-required-param` | `location`, `name`, `type` | None |

Use a non-blank field path such as `address.city`. The `status_code` is a string and defaults to `"200"`. Use `query` or `header` for `location`. Missing required fields, unexpected fields, and invalid values return JSON-RPC error `-32602`.

For example, to preview changing the type of a customer's score, call `laine_simulate_change` with the following arguments.

```json
{
  "cwd": "/path/to/my-repo",
  "service": "customer-service",
  "method": "GET",
  "path": "/customers/42",
  "change": "change-response-field-type",
  "field": "score",
  "to": "string | null"
}
```

The simulation tool advertises `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, and `openWorldHint: false`. A completed simulation returns Markdown in `content` and the report in `structuredContent` with `isError: false`, including when policy blocks the change and the report has `exit_code: 2`.

### Policy and tool results

For policy explanations, `endpoint_check.matched_patterns` lists every matching ignore rule in configuration order. With a diff, `evaluation.finding_decisions` covers the findings retained by the engine after applying ignore rules. In zero-config mode, `laine_explain_policy` reports the built-in policy (`fail_on: HIGH`), describes the source in `config_path` as `ephemeral (single-repo): <root>` or `ephemeral (multi-repo): <root>`, and adds `"ephemeral": true`.

Each tool returns a text summary in `content` and a machine-readable report in `structuredContent`. An analysis with `exit_code: 2` and `policy.should_fail: true` is a completed analysis and has `isError: false`. Validation findings also remain in a completed validation report, including when `valid` is false. Runtime failures that prevent a report have `isError: true` and use Laine's structured CLI diagnostics. Two messages say more than the CLI's JSON report does: when several services publish an API, it names them and the `repo` or `service` argument that selects one; when a workspace TOML cannot be parsed, it gives the file, line and column, without quoting the file. Invalid tool names or input arguments produce JSON-RPC errors.

## Cache and source evidence

The server reads local Git snapshots and workspace configuration. By default, analysis, consumer lookup, and simulation can read and populate the SQLite extraction cache (stored under `$LAINE_HOME/cache/<hash>.sqlite3` or `~/.laine/cache/<hash>.sqlite3` when no `cache_path` is configured, including for ephemeral workspaces). Use `laine mcp --no-cache` for strict zero-write operation across the entire session: it bypasses both cache reads and writes, guarantees zero disk writes (never creating `$LAINE_HOME` or SQLite files), and takes precedence even if a tool call passes `no_cache: false`. When starting without that flag, set `no_cache: true` to bypass the cache for one analysis, consumer lookup, simulation, or policy explanation.

Use `--no-snippets` to suppress source evidence snippets in every tool response. The analysis, consumer lookup, and simulation tools also support per-call `no_snippets: true` and `include_repo_roots: true`. By default, their reports omit the local checkout-root map.
