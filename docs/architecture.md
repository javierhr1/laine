# Architecture

Laine reads Git snapshots directly from local object databases (`git cat-file --batch`, never mutating working trees or installing dependencies), normalizes producer contracts and consumer HTTP calls into a language-agnostic Intermediate Representation (IR), and evaluates breaking changes over a directed `petgraph` dependency graph.

```mermaid
flowchart LR
    GIT["Local Git Repositories\n(read-only object snapshots)"] --> PRODUCERS
    GIT --> CONSUMERS

    subgraph PRODUCERS["Producer Extractors"]
        OAS["OpenAPI 3.0 / 3.1\n(YAML / JSON)"]
        EXP["Express & Fastify Routes\n(laine-ts / oxc)"]
        LAR["Laravel PHP Routes\n(laine-core::laravel)"]
        PYR["FastAPI & Flask Routes\n(laine-py)"]
    end

    subgraph CONSUMERS["Consumer Extractors"]
        TSC["TS / JS / Vue SFC\nfetch, axios, [[clients]]\n(laine-ts / oxc)"]
        PYC["Python .py\nrequests, httpx, [[clients]]\n(laine-py)"]
        PHC["PHP .php\nLaravel Http, Guzzle\n(laine-core)"]
    end

    PRODUCERS --> GRAPH["DependencyGraph\n(petgraph + SQLite cache)"]
    CONSUMERS --> GRAPH
    GRAPH --> ENGINE["Impact & Policy Engine\n(Direct, Indirect BFS, Discrepancies)"]
    ENGINE --> OUT["Terminal | JSON v1 | Markdown | SARIF\nExit codes: 0 / 2 / 1 / 64"]
```

## Crate Layout

- [`crates/laine-core`](../crates/laine-core) — Domain model, normalized IR, `laine.toml` parsing, workspace discovery and validation, policy engine, Git batch reader (`git cat-file --batch`), OpenAPI 3.0/3.1 parsing and diffing, Laravel route and PHP consumer scanners (`Http` facade and Guzzle), `petgraph` dependency graph, SQLite cache, and impact engine.
- [`crates/laine-ts`](../crates/laine-ts) — TypeScript, JavaScript, Vue SFC, Express, and Fastify analyzers built on `oxc`, including `tsconfig`/`jsconfig` resolution, Zod and TypeScript type contracts, and 3-pass cross-file dataflow.
- [`crates/laine-py`](../crates/laine-py) — Python FastAPI/Flask route extractor and `requests`/`httpx` consumer analyzer.
- [`crates/laine-cli`](../crates/laine-cli) — `laine` binary, analysis/indexing/simulation/consumer orchestration engine, read-only MCP stdio server, and terminal, JSON v1, Markdown, and SARIF 2.1.0 reporters.

## Performance and Determinism

- **Batched Git object reads:** Committed and staged snapshots are read through a single `git cat-file --batch` process per batch rather than spawning `git` per file. Working-tree (`WORKTREE`) reads stay confined to the checkout root and never follow symlinks or junctions.
- **Parallel extraction and incremental caching:** `laine analyze`, `check`, `consumers`, and `simulate` process cache misses in batches of up to two consumer repositories using Rayon, and run file-level extraction passes on the same Rayon pool. SQLite reads, writes, and report assembly run in configured service order. `laine index` precomputes snapshots one repository at a time.
- **Snapshot and blob cache keying:** Repository snapshots are keyed by repository name, revision (with a content fingerprint for `STAGED` and `WORKTREE`), configuration hash, and cache schema version. Per-blob extraction stages reuse unchanged file facts across commits. See [Configuration Reference](./configuration.md#cache-cache_path) for cache retention and migration rules.
- **Measured benchmarks:** On the medium benchmark corpus (4 repositories, 200 tracked files, release build), `warm_full_cache_hit` runs in 550.30 ms median versus 909.34 ms median for `cold_no_cache` (1.65x speedup), and `index_warm` runs in 143.62 ms median versus 637.32 ms median for `index_cold` (4.44x speedup). See [Evaluation Corpus and Benchmarks](./benchmarks.md) for full methodology, memory tracking, and commands.
- **Byte-for-byte deterministic JSON and SARIF:** Ordered collections (`BTreeMap`, `BTreeSet`) and stable sorting make repeated runs on identical revisions reproducible across uncached, cold-cache, and warm-cache runs. Neither JSON v1 nor SARIF 2.1.0 includes wall-clock timestamps or durations; elapsed time appears only in terminal output.

## Related Documentation

- [ADR-001: Choosing Rust + Oxc](./adr/001-rust-and-oxc.md)
- [ADR-002: Deterministic IR and Certainty vs. Severity Model](./adr/002-deterministic-ir-and-certainty.md)
- [ADR-003: Multi-Language Architecture](./adr/003-multi-language-architecture.md)
- [Evaluation Corpus and Benchmarks](./benchmarks.md)
- [IR & JSON Report Specification (`schema_version: 1`)](./ir-spec.md)
- [Supported Languages and Frameworks](./languages.md)
- [Configuration Reference](./configuration.md)
- [MCP Server](./mcp.md)
