#[path = "support/ir_schema.rs"]
#[allow(dead_code)]
mod ir_validation;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use laine_core::workspace::WorkspaceRegistry;
use serde_json::Value;

const SCHEMA: &str = include_str!("../../../schemas/ir-v1.schema.json");

const CUSTOMER_OPENAPI: &str = r#"openapi: 3.0.3
info:
  title: Customer API
  version: "1.0.0"
paths:
  /customers/{id}:
    get:
      responses:
        '200':
          description: Customer
          content:
            application/json:
              schema:
                type: object
                required: [id, fullName]
                properties:
                  id:
                    type: string
                  fullName:
                    type: string
  /ignored:
    get:
      responses:
        '200':
          description: Ignored health endpoint
"#;

const CUSTOMER_OPENAPI_BROKEN_FIELD: &str = r#"openapi: 3.0.3
info:
  title: Customer API
  version: "1.0.0"
paths:
  /customers/{id}:
    get:
      responses:
        '200':
          description: Customer
          content:
            application/json:
              schema:
                type: object
                required: [id]
                properties:
                  id:
                    type: string
  /ignored:
    get:
      responses:
        '200':
          description: Ignored health endpoint
"#;

const CUSTOMER_OPENAPI_IGNORED_REMOVED: &str = r#"openapi: 3.0.3
info:
  title: Customer API
  version: "1.0.0"
paths:
  /customers/{id}:
    get:
      responses:
        '200':
          description: Customer
          content:
            application/json:
              schema:
                type: object
                required: [id, fullName]
                properties:
                  id:
                    type: string
                  fullName:
                    type: string
"#;

const ORDERS_OPENAPI: &str = r#"openapi: 3.0.3
info:
  title: Orders API
  version: "1.0.0"
paths:
  /orders/{id}:
    get:
      responses:
        '200':
          description: Order
          content:
            application/json:
              schema:
                type: object
                required: [id, total]
                properties:
                  id:
                    type: string
                  total:
                    type: number
"#;

const ORDERS_OPENAPI_BROKEN: &str = r#"openapi: 3.0.3
info:
  title: Orders API
  version: "1.0.0"
paths:
  /orders/{id}:
    get:
      responses:
        '200':
          description: Order
          content:
            application/json:
              schema:
                type: object
                required: [id]
                properties:
                  id:
                    type: string
"#;

const INVOICES_OPENAPI: &str = r#"openapi: 3.0.3
info:
  title: Invoices API
  version: "1.0.0"
paths:
  /invoices/{id}:
    get:
      responses:
        '200':
          description: Invoice
          content:
            application/json:
              schema:
                type: object
                required: [id]
                properties:
                  id:
                    type: string
"#;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct ZeroConfigFixture {
    root: PathBuf,
    laine_home: PathBuf,
}

impl ZeroConfigFixture {
    // Allocate a collision-free temporary directory and isolated LAINE_HOME per test.
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "laine-zero-config-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let laine_home = root.join("laine-home");
        Self { root, laine_home }
    }

    // Create a Git repository with committed files under the requested relative path.
    fn init_repo(&self, relative: &str, files: &[(&str, &str)]) -> PathBuf {
        let repo = self.root.join(relative);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        for (file, contents) in files {
            let file_path = repo.join(file);
            fs::create_dir_all(file_path.parent().unwrap()).unwrap();
            fs::write(file_path, contents).unwrap();
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "initial snapshot"]);
        repo
    }

    // Build a CLI command with isolated LAINE_HOME and no interactive stdin.
    fn command(&self, cwd: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_laine"));
        command
            .current_dir(cwd)
            .env("LAINE_HOME", &self.laine_home)
            .stdin(Stdio::null());
        command
    }

    // Execute `laine` with the given arguments from `cwd`.
    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd).args(args).output().unwrap()
    }

    // List all `.sqlite3` cache files written under `LAINE_HOME/cache`.
    fn cache_files(&self) -> Vec<PathBuf> {
        let cache_dir = self.laine_home.join("cache");
        if !cache_dir.is_dir() {
            return Vec::new();
        }
        let mut files: Vec<PathBuf> = fs::read_dir(&cache_dir)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("sqlite3"))
            .collect();
        files.sort();
        files
    }
}

impl Drop for ZeroConfigFixture {
    // Clean up all fixture files and isolated LAINE_HOME state.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

// Run Git with a process-local identity and signing disabled.
fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Laine Test",
            "-c",
            "user.email=test@laine.local",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

// Assert exit code and return decoded UTF-8 stdout.
fn assert_exit_stdout(output: Output, expected_exit: i32) -> String {
    assert_eq!(
        output.status.code(),
        Some(expected_exit),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).unwrap()
}

// Assert exit code, empty stderr, and parse stdout as JSON.
fn assert_exit_json(output: Output, expected_exit: i32) -> Value {
    assert!(
        output.stderr.is_empty(),
        "expected empty stderr, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = assert_exit_stdout(output, expected_exit);
    serde_json::from_str(&stdout).unwrap_or_else(|err| {
        panic!("expected valid JSON stdout, got parse error {err}: {stdout:?}")
    })
}

// Parse the published IR v1 JSON schema.
fn ir_schema() -> Value {
    serde_json::from_str(SCHEMA).unwrap()
}

// Collect direct consumer repository names from a finding or consumers report.
fn consumer_repos(items: &Value) -> Vec<&str> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["repo"].as_str().unwrap())
        .collect()
}

// Group 1: Single-repo zero-config mode without `laine.toml`.
#[test]
fn single_repo_zero_config_supports_all_cli_commands_without_writing_to_repo() {
    let fixture = ZeroConfigFixture::new("single-repo");
    let repo = fixture.init_repo(
        "shop-api",
        &[
            ("openapi.yaml", CUSTOMER_OPENAPI),
            (
                "web/src/client.ts",
                r#"export async function loadCustomer() {
  const response = await fetch("http://shop-api/customers/42");
  const customer = await response.json();
  return customer.fullName;
}
"#,
            ),
            ("web/src/pages/index.ts", "export const ready = true;\n"),
        ],
    );
    let nested = repo.join("web/src/pages");

    // 1. `laine index` without `--config` prewarms cache under LAINE_HOME/cache/*.sqlite3.
    let first_index = assert_exit_stdout(fixture.run(&repo, &["index"]), 0);
    assert!(first_index.contains("Indexed 1 repo(s)"), "{first_index}");
    assert!(
        first_index.contains("0 cache hit(s), 1 cache miss(es)"),
        "{first_index}"
    );
    let caches_after_first = fixture.cache_files();
    assert_eq!(
        caches_after_first.len(),
        1,
        "expected one cache database under LAINE_HOME/cache"
    );

    // Running `laine index` from a nested subdirectory hits the exact same canonical-root cache.
    let second_index = assert_exit_stdout(fixture.run(&nested, &["index"]), 0);
    assert!(second_index.contains("Indexed 1 repo(s)"), "{second_index}");
    assert!(
        second_index.contains("1 cache hit(s), 0 cache miss(es)"),
        "{second_index}"
    );
    assert_eq!(fixture.cache_files(), caches_after_first);

    // 2. Clean `laine check` from nested subdirectory exits 0 and writes nothing into the repo.
    let clean_check = fixture.run(&nested, &["check"]);
    assert_eq!(clean_check.status.code(), Some(0), "{clean_check:?}");
    assert!(!repo.join("laine.toml").exists());
    assert!(
        git(&repo, &["status", "--porcelain"]).trim().is_empty(),
        "clean repo should have no new or untracked files"
    );

    // 3. `laine consumers` works without `--config` or `--service`.
    let consumers = assert_exit_json(
        fixture.run(
            &nested,
            &[
                "consumers",
                "--method",
                "GET",
                "--path",
                "/customers/:id",
                "--format",
                "json",
            ],
        ),
        0,
    );
    assert_eq!(consumers["schema_version"], 1);
    assert_eq!(consumers["in_catalog"], true);
    assert_eq!(consumer_repos(&consumers["consumers"]), ["shop-api"]);

    // 4. `laine simulate` works without `--config` or `--service` and produces valid IR v1.
    let simulated = assert_exit_json(
        fixture.run(
            &nested,
            &[
                "simulate",
                "--method",
                "GET",
                "--path",
                "/customers/:id",
                "--change",
                "remove-response-field",
                "--field",
                "fullName",
                "--format",
                "json",
            ],
        ),
        2,
    );
    ir_validation::assert_valid(&ir_schema(), &simulated);
    assert_eq!(simulated["exit_code"], 2);
    assert_eq!(
        consumer_repos(&simulated["findings"][0]["consumers"]),
        ["shop-api"]
    );

    // 5. `laine workspace validate --format json` reports ephemeral single-repo validation.
    let validation = assert_exit_json(
        fixture.run(&nested, &["workspace", "validate", "--format", "json"]),
        0,
    );
    assert_eq!(validation["valid"], true);
    assert_eq!(validation["summary"]["services_checked"], 1);
    assert_eq!(validation["workspaces"][0]["services_checked"], 1);
    assert_eq!(validation["workspaces"][0]["ephemeral"], "single_repo");

    // 6. Introduce a breaking change in WORKTREE: `laine check` from nested subdir exits 2.
    fs::write(repo.join("openapi.yaml"), CUSTOMER_OPENAPI_BROKEN_FIELD).unwrap();
    let breaking_check = assert_exit_stdout(fixture.run(&nested, &["check"]), 2);
    assert!(breaking_check.contains("fullName"), "{breaking_check}");
    assert!(!repo.join("laine.toml").exists());
    assert_eq!(
        fixture.cache_files(),
        caches_after_first,
        "cache must remain isolated to LAINE_HOME/cache/*.sqlite3"
    );
    let porcelain = git(&repo, &["status", "--porcelain"]);
    let status_lines: Vec<&str> = porcelain.lines().collect();
    assert_eq!(
        status_lines,
        vec![" M openapi.yaml"],
        "git status must not show any new or untracked files: {porcelain:?}"
    );

    // 7. `laine analyze` without `--config` validates cleanly as IR v1 JSON.
    let analyzed = assert_exit_json(
        fixture.run(
            &nested,
            &[
                "analyze", "--repo", "shop-api", "--base", "HEAD", "--head", "WORKTREE",
                "--format", "json",
            ],
        ),
        2,
    );
    ir_validation::assert_valid(&ir_schema(), &analyzed);
    assert_eq!(analyzed["target_repo"], "shop-api");
    assert_eq!(analyzed["exit_code"], 2);
    assert_eq!(analyzed["policy"]["should_fail"], true);
    assert_eq!(
        consumer_repos(&analyzed["findings"][0]["consumers"]),
        ["shop-api"]
    );

    // Passing a mismatched `--repo` in single-repo mode fails cleanly instead of ignoring it.
    let wrong_repo = fixture.run(&nested, &["check", "--repo", "other-service"]);
    assert_eq!(wrong_repo.status.code(), Some(1), "{wrong_repo:?}");
}

// Group 2: Multi-repo zero-config mode without `laine.toml` (single producer + wrapper consumer).
#[test]
fn multi_repo_zero_config_infers_wrapper_consumer_and_supports_all_commands() {
    let fixture = ZeroConfigFixture::new("multi-repo");
    let projects = fixture.root.join("projects");
    fs::create_dir_all(&projects).unwrap();

    let api = fixture.init_repo("projects/api", &[("openapi.yaml", CUSTOMER_OPENAPI)]);
    let _web = fixture.init_repo(
        "projects/web",
        &[(
            "src/client.ts",
            r#"export async function loadCustomer() {
  const customer = await apiClient.get('/customers/42');
  return customer.fullName;
}
"#,
        )],
    );

    // `laine index` without `--config` indexes both repositories under LAINE_HOME/cache.
    let indexed = assert_exit_stdout(fixture.run(&projects, &["index"]), 0);
    assert!(indexed.contains("Indexed 2 repo(s)"), "{indexed}");
    assert!(
        indexed.contains("0 cache hit(s), 2 cache miss(es)"),
        "{indexed}"
    );
    assert_eq!(fixture.cache_files().len(), 1);
    assert!(!projects.join("laine.toml").exists());

    // `laine workspace validate` recognizes ephemeral multi-repo mode across both repos.
    let validation = assert_exit_json(
        fixture.run(&projects, &["workspace", "validate", "--format", "json"]),
        0,
    );
    assert_eq!(validation["valid"], true);
    assert_eq!(validation["summary"]["services_checked"], 2);
    assert_eq!(validation["workspaces"][0]["ephemeral"], "multi_repo");

    // `laine consumers` auto-selects the unique producer and finds `web` via inferred `apiClient`.
    let consumers = assert_exit_json(
        fixture.run(
            &projects,
            &[
                "consumers",
                "--method",
                "GET",
                "--path",
                "/customers/:id",
                "--format",
                "json",
            ],
        ),
        0,
    );
    assert_eq!(consumers["in_catalog"], true);
    assert_eq!(consumer_repos(&consumers["consumers"]), ["web"]);

    // `laine simulate` predicts impact on `web` without `laine.toml`.
    let simulated = assert_exit_json(
        fixture.run(
            &projects,
            &[
                "simulate",
                "--method",
                "GET",
                "--path",
                "/customers/:id",
                "--change",
                "remove-response-field",
                "--field",
                "fullName",
                "--format",
                "json",
            ],
        ),
        2,
    );
    ir_validation::assert_valid(&ir_schema(), &simulated);
    assert_eq!(
        consumer_repos(&simulated["findings"][0]["consumers"]),
        ["web"]
    );

    // Breaking change in `api`: `laine check` auto-selects `api`, exits 2, detects `web`.
    fs::write(api.join("openapi.yaml"), CUSTOMER_OPENAPI_BROKEN_FIELD).unwrap();
    let check_report = assert_exit_json(fixture.run(&projects, &["check", "--format", "json"]), 2);
    ir_validation::assert_valid(&ir_schema(), &check_report);
    assert_eq!(check_report["target_repo"], "api");
    assert_eq!(
        consumer_repos(&check_report["findings"][0]["consumers"]),
        ["web"]
    );
    assert!(!projects.join("laine.toml").exists());

    // `laine analyze --repo api` detects `web` without `--config`.
    let analyze_report = assert_exit_json(
        fixture.run(
            &projects,
            &[
                "analyze", "--repo", "api", "--base", "HEAD", "--head", "WORKTREE", "--format",
                "json",
            ],
        ),
        2,
    );
    ir_validation::assert_valid(&ir_schema(), &analyze_report);
    assert_eq!(
        consumer_repos(&analyze_report["findings"][0]["consumers"]),
        ["web"]
    );
}

const NOTICE: &str = "Consumers were inferred";

// Check that a report of a folder says once that its consumers were inferred, and return the rest.
#[track_caller]
fn other_diagnostics(report: &Value) -> Vec<&Value> {
    assert_eq!(report["coverage"]["complete"], false, "{report:#}");
    let (notices, others): (Vec<_>, Vec<_>) = report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .partition(|item| item["remediation"].as_str().unwrap().contains(NOTICE));
    assert_eq!(notices.len(), 1, "{report:#}");
    assert!(notices[0].to_string().contains("[[clients]]"), "{report:#}");
    others
}

// Inference cannot prove that it saw every consumer, so no report of a folder says so.
#[test]
fn multi_repo_reports_always_say_that_consumers_were_inferred() {
    let fixture = ZeroConfigFixture::new("inferred-notice");
    let projects = wrapper_workspace(&fixture);
    let api = projects.join("api");
    let endpoint = ["--method", "GET", "--path", "/customers/:id"];
    let consumers = [&["consumers", "--service", "api"][..], &endpoint].concat();
    let simulate = [
        &["simulate"][..],
        &endpoint,
        &["--change", "remove-endpoint"],
    ]
    .concat();
    let analyze = ["analyze", "--repo", "api"];

    // Cold and warm cache; then a breaking change, with a consumer and without any.
    let mut runs: Vec<(&[&str], i32)> = Vec::new();
    for _ in 0..2 {
        runs.extend([
            (&["check"][..], 0),
            (&analyze, 0),
            (&consumers, 0),
            (&simulate, 2),
        ]);
    }
    let run = |args: &[&str], exit_code: i32| {
        let args = [args, &["--format", "json"]].concat();
        let report = assert_exit_json(fixture.run(&projects, &args), exit_code);
        assert!(other_diagnostics(&report).is_empty(), "{args:?} {report:#}");
        if args[0] != "consumers" {
            ir_validation::assert_valid(&ir_schema(), &report);
        }
    };
    for (args, exit_code) in runs {
        run(args, exit_code);
    }
    fs::write(api.join("openapi.yaml"), CUSTOMER_OPENAPI_BROKEN_FIELD).unwrap();
    run(&["check"], 2);
    run(&analyze, 2);

    // Every format says it once.
    for (args, formats, exit_code) in [
        (&["check"][..], &["terminal", "markdown", "sarif"][..], 2),
        (&analyze, &["terminal", "markdown", "sarif"], 2),
        (&simulate, &["terminal", "markdown"], 2),
        (&consumers, &["terminal", "markdown"], 0),
    ] {
        for format in formats {
            let args = [args, &["--format", format]].concat();
            let text = assert_exit_stdout(fixture.run(&projects, &args), exit_code);
            assert_eq!(text.matches(NOTICE).count(), 1, "{args:?} {text}");
        }
    }

    fs::remove_dir_all(projects.join("web")).unwrap();
    fixture.init_repo(
        "projects/web",
        &[("src/index.ts", "export const web = 1;\n")],
    );
    run(&["check"], 0);
    run(&consumers, 0);

    // An explicit file and a registered workspace declare their consumers.
    let config = fixture.root.join("explicit.toml");
    fs::write(
        &config,
        "version = 1\n[[services]]\nname = \"api\"\npath = \"projects/api\"\nopenapi = \"openapi.yaml\"\n[[services]]\nname = \"web\"\npath = \"projects/web\"\n",
    )
    .unwrap();
    let config = config.to_str().unwrap();
    assert_exit_stdout(
        fixture.run(&projects, &["workspace", "add", "shop", config]),
        0,
    );
    for (cwd, flags) in [
        (&projects, &["--config", config][..]),
        (&projects, &["--workspace", "shop"]),
    ] {
        let args = [&consumers[..], flags, &["--format", "json"]].concat();
        let report = assert_exit_json(fixture.run(cwd, &args), 0);
        assert_eq!(report["coverage"]["complete"], true, "{report:#}");
        assert!(report.get("diagnostics").is_none(), "{report:#}");
    }
    assert_exit_stdout(fixture.run(&projects, &["workspace", "remove", "shop"]), 0);
    let args = [&consumers[..], &["--format", "json"]].concat();
    let single = assert_exit_json(fixture.run(&api, &args), 0);
    assert_only_notice(&single, SINGLE_REPOSITORY_NOTICE);
}

const SINGLE_REPOSITORY_NOTICE: &str = "Laine read only this repository, so consumers in other repositories are not reported. Run it from the folder that holds them all, or declare them in a laine.toml.";
const ONLY_REPOSITORY_NOTICE: &str = "Laine read the only repository it found, so consumers in other repositories are not reported. Run it from the folder that holds them all, or declare them in a laine.toml.";

#[track_caller]
fn assert_only_notice(report: &Value, notice: &str) {
    assert_eq!(report["coverage"]["complete"], false, "{report:#}");
    let diagnostics = report["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1, "{report:#}");
    assert_eq!(diagnostics[0]["remediation"], notice, "{report:#}");
}

// One repository cannot show who calls it from other repositories, so every report says so.
#[test]
fn reports_that_read_one_repository_say_that_other_consumers_are_not_reported() {
    for (label, from_folder, notice) in [
        ("only-repository", false, SINGLE_REPOSITORY_NOTICE),
        ("only-repository-found", true, ONLY_REPOSITORY_NOTICE),
    ] {
        let fixture = ZeroConfigFixture::new(label);
        let projects = fixture.root.join("projects");
        let api = fixture.init_repo("projects/api", &[("openapi.yaml", CUSTOMER_OPENAPI)]);
        let cwd = if from_folder { &projects } else { &api };
        let endpoint = ["--method", "GET", "--path", "/customers/:id"];
        let consumers = [&["consumers", "--service", "api"][..], &endpoint].concat();
        let simulate = [
            &["simulate"][..],
            &endpoint,
            &["--change", "remove-endpoint"],
        ]
        .concat();
        let analyze = ["analyze", "--repo", "api"];
        let run = |args: &[&str], exit_code: i32| {
            let args = [args, &["--format", "json"]].concat();
            let report = assert_exit_json(fixture.run(cwd, &args), exit_code);
            assert_only_notice(&report, notice);
            if args[0] != "consumers" {
                ir_validation::assert_valid(&ir_schema(), &report);
            }
            report
        };
        let assert_every_format = |simulate_exit: i32, check_exit: i32| {
            for (args, formats, exit_code) in [
                (
                    &["check"][..],
                    &["terminal", "markdown", "sarif"][..],
                    check_exit,
                ),
                (&analyze, &["terminal", "markdown", "sarif"], check_exit),
                (&simulate, &["terminal", "markdown", "sarif"], simulate_exit),
                (&consumers, &["terminal", "markdown"], 0),
            ] {
                for format in formats {
                    let args = [args, &["--format", format]].concat();
                    let text = assert_exit_stdout(fixture.run(cwd, &args), exit_code);
                    assert_eq!(text.matches(notice).count(), 1, "{args:?} {text}");
                }
            }
        };

        // Without a consumer in the repository, with a cold and a warm cache.
        for _ in 0..2 {
            for args in [&["check"][..], &analyze, &consumers, &simulate] {
                run(args, 0);
            }
        }
        assert_every_format(0, 0);

        // With a consumer in the repository, before and after a breaking change.
        fs::create_dir_all(api.join("src")).unwrap();
        fs::write(
            api.join("src/client.ts"),
            "export async function load() {\n  const response = await fetch(\"http://api/customers/42\");\n  const customer = await response.json();\n  return customer.fullName;\n}\n",
        )
        .unwrap();
        git(&api, &["add", "."]);
        git(&api, &["commit", "-m", "add client"]);
        for _ in 0..2 {
            run(&["check"], 0);
            let found = run(&consumers, 0);
            assert_eq!(consumer_repos(&found["consumers"]), ["api"]);
            run(&simulate, 2);
        }
        fs::write(api.join("openapi.yaml"), CUSTOMER_OPENAPI_BROKEN_FIELD).unwrap();
        run(&["check"], 2);
        run(&analyze, 2);
        assert_every_format(2, 2);

        // An explicit file and a registered workspace declare their consumers.
        let config = fixture.root.join("explicit.toml");
        fs::write(
            &config,
            "version = 1\n[[services]]\nname = \"api\"\npath = \"projects/api\"\nopenapi = \"openapi.yaml\"\n",
        )
        .unwrap();
        let config = config.to_str().unwrap();
        assert_exit_stdout(fixture.run(cwd, &["workspace", "add", "shop", config]), 0);
        for flags in [&["--config", config][..], &["--workspace", "shop"]] {
            let args = [&consumers[..], flags, &["--format", "json"]].concat();
            let report = assert_exit_json(fixture.run(cwd, &args), 0);
            assert_eq!(report["coverage"]["complete"], true, "{report:#}");
            assert!(report.get("diagnostics").is_none(), "{report:#}");
        }
    }
}

// Group 2 (ambiguity): Multi-repo directory with two producers requires `--repo`.
#[test]
fn multi_repo_zero_config_requires_repo_when_multiple_producers_exist() {
    let fixture = ZeroConfigFixture::new("multi-producer");
    let projects = fixture.root.join("projects");
    fs::create_dir_all(&projects).unwrap();

    let api_a = fixture.init_repo("projects/api-a", &[("openapi.yaml", ORDERS_OPENAPI)]);
    let _api_b = fixture.init_repo("projects/api-b", &[("openapi.yaml", INVOICES_OPENAPI)]);
    let _web = fixture.init_repo(
        "projects/web",
        &[(
            "src/orders.ts",
            r#"export async function fetchOrder() {
  const response = await fetch("http://api-a/orders/1");
  const order = await response.json();
  return order.total;
}
"#,
        )],
    );

    fs::write(api_a.join("openapi.yaml"), ORDERS_OPENAPI_BROKEN).unwrap();

    // Without `--repo`, `laine check` exits 1 and lists both candidate producers.
    let ambiguous = fixture.run(&projects, &["check"]);
    assert_eq!(ambiguous.status.code(), Some(1), "{ambiguous:?}");
    let stderr = String::from_utf8_lossy(&ambiguous.stderr);
    assert!(
        stderr.contains("api-a") && stderr.contains("api-b"),
        "expected ambiguity error listing both producers, got stderr: {stderr:?}"
    );

    // Selecting `--repo api-a` resolves the target and detects the breaking change in `web`.
    let selected = assert_exit_json(
        fixture.run(&projects, &["check", "--repo", "api-a", "--format", "json"]),
        2,
    );
    ir_validation::assert_valid(&ir_schema(), &selected);
    assert_eq!(selected["target_repo"], "api-a");
    assert_eq!(
        consumer_repos(&selected["findings"][0]["consumers"]),
        ["web"]
    );
}

// Group 3: `--config ./missing.toml` regressions and explicit `laine.toml` precedence.
#[test]
fn explicit_config_missing_and_laine_toml_precedence_prevent_ephemeral_fallback() {
    let fixture = ZeroConfigFixture::new("precedence");
    let repo = fixture.init_repo(
        "api",
        &[
            ("openapi.yaml", CUSTOMER_OPENAPI),
            (
                "client.ts",
                r#"export async function loadCustomer() {
  const response = await fetch("http://api/customers/42");
  const customer = await response.json();
  return customer.fullName;
}
export function checkIgnored() {
  return fetch("http://api/ignored");
}
"#,
            ),
        ],
    );

    // 1. Explicit `--config ./missing.toml` inside a valid Git repo never falls back to ephemeral.
    let missing_analyze = assert_exit_json(
        fixture.run(
            &repo,
            &[
                "analyze",
                "--config",
                "./missing.toml",
                "--repo",
                "api",
                "--format",
                "json",
            ],
        ),
        1,
    );
    ir_validation::assert_valid(&ir_schema(), &missing_analyze);
    assert_eq!(missing_analyze["status"], "error");
    assert_eq!(missing_analyze["diagnostics"][0]["code"], "input_io_error");

    let missing_index = fixture.run(&repo, &["index", "--config", "./missing.toml"]);
    assert_eq!(missing_index.status.code(), Some(1), "{missing_index:?}");

    // 2. Explicit `laine.toml` policy (`fail_on = "critical"` and `ignore_endpoints`) takes priority.
    fs::write(
        repo.join("laine.toml"),
        r#"version = 1

[policy]
fail_on = "critical"
ignore_endpoints = ["GET /ignored"]

[[services]]
name = "api"
path = "."
base_urls = ["http://api"]
openapi = "openapi.yaml"
"#,
    )
    .unwrap();

    // Removing `fullName` is HIGH severity: ephemeral default (`high`) would exit 2,
    // while explicit `laine.toml` (`critical`) must exit 0.
    fs::write(repo.join("openapi.yaml"), CUSTOMER_OPENAPI_BROKEN_FIELD).unwrap();
    let policy_check = assert_exit_json(fixture.run(&repo, &["check", "--format", "json"]), 0);
    ir_validation::assert_valid(&ir_schema(), &policy_check);
    assert_eq!(policy_check["policy"]["should_fail"], false);
    assert_eq!(policy_check["findings"][0]["severity"], "HIGH");

    // Removing an ignored endpoint (`GET /ignored`) is filtered out by `laine.toml`.
    fs::write(repo.join("openapi.yaml"), CUSTOMER_OPENAPI_IGNORED_REMOVED).unwrap();
    let ignored_analyze = assert_exit_json(
        fixture.run(
            &repo,
            &[
                "analyze", "--repo", "api", "--base", "HEAD", "--head", "WORKTREE", "--format",
                "json",
            ],
        ),
        0,
    );
    ir_validation::assert_valid(&ir_schema(), &ignored_analyze);
    assert_eq!(ignored_analyze["findings"], serde_json::json!([]));

    // 3. Broken `laine.toml` in `cwd` returns `invalid_config_syntax` without ephemeral fallback.
    fs::write(repo.join("laine.toml"), "version = [").unwrap();
    for args in [
        &["check", "--format", "json"][..],
        &["analyze", "--repo", "api", "--format", "json"][..],
    ] {
        let broken = assert_exit_json(fixture.run(&repo, args), 1);
        ir_validation::assert_valid(&ir_schema(), &broken);
        assert_eq!(broken["status"], "error");
        assert_eq!(broken["diagnostics"][0]["code"], "invalid_config_syntax");
    }
}

// Group 4: Guardrails for empty directories and protected `$HOME`/`USERPROFILE` roots.
#[test]
fn guardrails_reject_empty_directories_and_home_root_while_allowing_subdirectories() {
    let fixture = ZeroConfigFixture::new("guardrails");

    // 1. Empty non-Git directory fails cleanly across all workspace commands.
    let empty_dir = fixture.root.join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    for args in [
        &["check"][..],
        &["analyze", "--repo", "x"][..],
        &["index"][..],
    ] {
        let output = fixture.run(&empty_dir, args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "expected exit 1 for {args:?} in empty dir: {output:?}"
        );
    }
    let empty_validate = assert_exit_json(
        fixture.run(&empty_dir, &["workspace", "validate", "--format", "json"]),
        1,
    );
    assert_eq!(empty_validate["valid"], false);

    // 2. Simulated `$HOME` / `USERPROFILE` pointing to a temp dir with a child Git repo
    // rejects multi-repo scanning at the root, while working inside child directories.
    let fake_home = fixture.root.join("fake-home");
    fs::create_dir_all(&fake_home).unwrap();
    let child_repo = fixture.init_repo("fake-home/child-api", &[("openapi.yaml", ORDERS_OPENAPI)]);
    let projects_subdir = fake_home.join("projects");
    fs::create_dir_all(&projects_subdir).unwrap();
    let _sub_api = fixture.init_repo(
        "fake-home/projects/api",
        &[("openapi.yaml", CUSTOMER_OPENAPI)],
    );
    let _sub_web = fixture.init_repo(
        "fake-home/projects/web",
        &[(
            "client.ts",
            r#"export const run = () => fetch("http://api/customers/1");"#,
        )],
    );

    let run_as_home = |cwd: &Path, args: &[&str]| {
        fixture
            .command(cwd)
            .env("HOME", &fake_home)
            .env("USERPROFILE", &fake_home)
            .args(args)
            .output()
            .unwrap()
    };

    for args in [
        &["check"][..],
        &["analyze", "--repo", "child-api"][..],
        &["index"][..],
        &["workspace", "validate", "--format", "json"][..],
    ] {
        let blocked = run_as_home(&fake_home, args);
        assert_eq!(
            blocked.status.code(),
            Some(1),
            "expected guardrail exit 1 for {args:?} at simulated HOME: {blocked:?}"
        );
    }

    // Inside a child Git repository beneath `$HOME`, single-repo zero-config succeeds.
    let child_check = run_as_home(&child_repo, &["check"]);
    assert_eq!(child_check.status.code(), Some(0), "{child_check:?}");
    let child_validate = assert_exit_json(
        run_as_home(&child_repo, &["workspace", "validate", "--format", "json"]),
        0,
    );
    assert_eq!(child_validate["valid"], true);
    assert_eq!(child_validate["workspaces"][0]["ephemeral"], "single_repo");

    // Inside a non-Git subdirectory beneath `$HOME`, multi-repo zero-config succeeds.
    let sub_validate = assert_exit_json(
        run_as_home(
            &projects_subdir,
            &["workspace", "validate", "--format", "json"],
        ),
        0,
    );
    assert_eq!(sub_validate["valid"], true);
    assert_eq!(sub_validate["summary"]["services_checked"], 2);
    assert_eq!(sub_validate["workspaces"][0]["ephemeral"], "multi_repo");
}

// `--no-cache` leaves LAINE_HOME untouched, and ephemeral errors never cite a missing `laine.toml`.
#[test]
fn zero_config_no_cache_creates_no_state_and_non_producer_error_is_actionable() {
    let fixture = ZeroConfigFixture::new("no-cache");
    let api = fixture.init_repo("api", &[("openapi.yaml", CUSTOMER_OPENAPI)]);
    let web = fixture.init_repo("web", &[("client.ts", "export const ready = true;\n")]);

    for args in [
        &["check", "--no-cache"][..],
        &["analyze", "--repo", "api", "--no-cache"][..],
        &[
            "consumers",
            "--method",
            "GET",
            "--path",
            "/ignored",
            "--no-cache",
        ][..],
        &["workspace", "validate"][..],
    ] {
        let output = fixture.run(&api, args);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
    }
    assert!(
        !fixture.laine_home.exists(),
        "LAINE_HOME must not be created"
    );

    let non_producer = fixture.run(&web, &["check", "--no-cache"]);
    assert_eq!(non_producer.status.code(), Some(1), "{non_producer:?}");
    let stderr = String::from_utf8_lossy(&non_producer.stderr);
    assert!(
        stderr.contains("no OpenAPI document or supported route framework"),
        "{stderr}"
    );
    assert!(!stderr.contains("laine.toml"), "{stderr}");
}

// A local `laine.toml` that cannot serve `analyze` fails it, even if the registry could answer.
#[test]
fn analyze_never_skips_the_local_laine_toml_for_a_registered_workspace() {
    let fixture = ZeroConfigFixture::new("local-toml");
    let repo = fixture.init_repo(
        "api",
        &[
            ("openapi.yaml", CUSTOMER_OPENAPI),
            ("docs/notes.md", "notes\n"),
        ],
    );
    let registered = fixture.root.join("registered.toml");
    fs::write(
        &registered,
        "version = 1\n\n[[services]]\nname = \"api\"\npath = \"api\"\nopenapi = \"openapi.yaml\"\n",
    )
    .unwrap();
    let mut registry = WorkspaceRegistry::empty();
    registry.register("shop", registered, false).unwrap();
    registry
        .save_to_path(&fixture.laine_home.join("workspaces.toml"))
        .unwrap();

    let analyze = ["analyze", "--repo", "api", "--format", "json"];
    let code_from = |cwd: &Path| {
        let report = assert_exit_json(fixture.run(cwd, &analyze), 1);
        report["diagnostics"][0]["code"].clone()
    };

    let docs = repo.join("docs");
    // A broken file fails every command, from its directory or below it.
    fs::write(repo.join("laine.toml"), "version = [").unwrap();
    for cwd in [&repo, &docs] {
        assert_eq!(code_from(cwd), "invalid_config_syntax");
        for args in [
            &["check"][..],
            &["index"][..],
            &["consumers", "--method", "GET", "--path", "/ignored"][..],
            &[
                "simulate",
                "--method",
                "GET",
                "--path",
                "/ignored",
                "--change",
                "remove-endpoint",
            ][..],
            &["workspace", "validate"][..],
        ] {
            let output = fixture.run(cwd, args);
            assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        }
    }

    // A valid file without the requested service still fails `analyze` and `index`,
    // while `check` keeps falling back to the registry.
    fs::write(repo.join("laine.toml"), "version = 1\n").unwrap();
    assert_eq!(code_from(&repo), "invalid_workspace_config");
    assert_eq!(code_from(&docs), "invalid_workspace_config");
    let index = fixture.run(&docs, &["index"]);
    assert_eq!(index.status.code(), Some(1), "{index:?}");
    let check = fixture.run(&docs, &["check"]);
    assert_eq!(check.status.code(), Some(0), "{check:?}");

    fs::remove_file(repo.join("laine.toml")).unwrap();
    let report = assert_exit_json(fixture.run(&repo, &analyze), 0);
    assert_eq!(report["target_repo"], "api");
}

// Two producers sharing a route make a wrapper unattributable, which must not pass silently.
#[test]
fn multi_repo_zero_config_warns_about_ambiguous_wrappers() {
    let fixture = ZeroConfigFixture::new("ambiguous-wrapper");
    let projects = fixture.root.join("projects");
    fs::create_dir_all(&projects).unwrap();
    for name in ["billing-api", "shipping-api"] {
        fixture.init_repo(
            &format!("projects/{name}"),
            &[("openapi.yaml", ORDERS_OPENAPI)],
        );
    }
    fixture.init_repo(
        "projects/web",
        &[(
            "src/orders.ts",
            "export async function total() {\n  const order = await apiClient.get('/orders/1');\n  return order.total;\n}\n",
        )],
    );
    fs::write(
        projects.join("billing-api/openapi.yaml"),
        ORDERS_OPENAPI_BROKEN,
    )
    .unwrap();

    for args in [
        &["check", "--repo", "billing-api"][..],
        &["analyze", "--repo", "billing-api"][..],
        &[
            "consumers",
            "--service",
            "billing-api",
            "--method",
            "GET",
            "--path",
            "/orders/:id",
        ][..],
        &[
            "simulate",
            "--service",
            "billing-api",
            "--method",
            "GET",
            "--path",
            "/orders/:id",
            "--change",
            "remove-endpoint",
        ][..],
        &["index"][..],
    ] {
        let output = fixture.run(&projects, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Warning: ") && stderr.contains("apiClient"),
            "{args:?}: {stderr}"
        );
    }

    // The unattributed calls make the producer's report incomplete, not silently clean.
    let check = ["check", "--repo", "billing-api", "--format", "json"];
    let output = fixture.run(&projects, &check);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        other_diagnostics(&report)[0]["file"],
        "src/orders.ts",
        "{report}"
    );

    let validate = ["workspace", "validate", "--format", "json"];
    let report = assert_exit_json(fixture.run(&projects, &validate), 0);
    assert_eq!(
        report["workspaces"][0]["issues"][0]["code"],
        "ambiguous_client_mapping"
    );
    let strict = ["workspace", "validate", "--strict", "--format", "json"];
    assert_exit_json(fixture.run(&projects, &strict), 1);
}

// A folder with one producer and one `apiClient` consumer of `/customers/:id`.
fn wrapper_workspace(fixture: &ZeroConfigFixture) -> PathBuf {
    let projects = fixture.root.join("projects");
    fixture.init_repo("projects/api", &[("openapi.yaml", CUSTOMER_OPENAPI)]);
    fixture.init_repo(
        "projects/web",
        &[(
            "src/client.ts",
            "export async function load() {\n  const customer = await apiClient.get('/customers/42');\n  return customer.fullName;\n}\n",
        )],
    );
    projects
}

fn consumers_of_customer(fixture: &ZeroConfigFixture, cwd: &Path, revision: &str) -> Value {
    assert_exit_json(
        fixture.run(
            cwd,
            &[
                "consumers",
                "--service",
                "api",
                "--method",
                "GET",
                "--path",
                "/customers/:id",
                "--consumer-revision",
                revision,
                "--no-cache",
                "--format",
                "json",
            ],
        ),
        0,
    )
}

#[test]
fn zero_config_infers_consumers_from_the_requested_revision() {
    let fixture = ZeroConfigFixture::new("revision-consumers");
    let projects = wrapper_workspace(&fixture);
    fs::remove_file(projects.join("web/src/client.ts")).unwrap();

    let committed = consumers_of_customer(&fixture, &projects, "head");
    assert_eq!(consumer_repos(&committed["consumers"]), ["web"]);
    assert!(other_diagnostics(&committed).is_empty(), "{committed:#}");
    let local = consumers_of_customer(&fixture, &projects, "worktree");
    assert_eq!(local["consumers"], serde_json::json!([]));
}

// Point a directory entry at another location without requiring elevated rights on Windows.
fn link_directory(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([link, target])
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[test]
fn zero_config_never_infers_wrappers_from_linked_directories() {
    let fixture = ZeroConfigFixture::new("linked-wrappers");
    let projects = wrapper_workspace(&fixture);
    fixture.init_repo("projects/billing", &[("openapi.yaml", INVOICES_OPENAPI)]);
    let outside = fixture.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        outside.join("extra.ts"),
        "export const invoice = () => apiClient.get('/invoices/1');\n",
    )
    .unwrap();
    let source = projects.join("web").join("src");
    assert!(link_directory(&outside, &source.join("linked")));
    // Linked files are covered too where the platform allows creating them.
    link_file(&outside.join("extra.ts"), &source.join("linked.ts"));

    for revision in ["head", "worktree"] {
        let report = consumers_of_customer(&fixture, &projects, revision);
        assert_eq!(consumer_repos(&report["consumers"]), ["web"], "{revision}");
    }
}

#[test]
fn zero_config_detects_the_producer_source_in_the_requested_revisions() {
    let fixture = ZeroConfigFixture::new("historical-spec");
    let repo = fixture.init_repo("api", &[("openapi.yaml", CUSTOMER_OPENAPI)]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("openapi.yaml"), CUSTOMER_OPENAPI_BROKEN_FIELD).unwrap();
    git(&repo, &["commit", "-am", "drop field"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["rm", "-q", "openapi.yaml"]);
    git(&repo, &["commit", "-m", "remove spec"]);

    let report = assert_exit_json(
        fixture.run(
            &repo,
            &[
                "analyze",
                "--repo",
                "api",
                "--base",
                base.trim(),
                "--head",
                head.trim(),
                "--format",
                "json",
            ],
        ),
        0,
    );
    assert_eq!(
        report["findings"][0]["change"]["field_path"], "fullName",
        "{report}"
    );
}

#[test]
fn multi_repo_scan_ignores_folders_that_are_not_git_checkouts() {
    let fixture = ZeroConfigFixture::new("stray-git-file");
    let projects = wrapper_workspace(&fixture);
    let stray = projects.join("stray");
    fs::create_dir_all(&stray).unwrap();
    fs::write(stray.join(".git"), "not a gitdir pointer\n").unwrap();

    // A linked worktree keeps its `.git` as a file and stays part of the workspace.
    let source = fixture.init_repo("source", &[("README.md", "tool\n")]);
    let linked = projects.join("tool");
    git(
        &source,
        &["worktree", "add", "-q", linked.to_str().unwrap()],
    );

    let indexed = assert_exit_stdout(fixture.run(&projects, &["index"]), 0);
    assert!(indexed.contains("Indexed 3 repo(s)"), "{indexed}");
}

fn link_file(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
}

#[test]
fn explicit_symlinked_config_keeps_the_base_directory_of_each_command() {
    let fixture = ZeroConfigFixture::new("symlinked-config");
    fixture.init_repo("real/api", &[("openapi.yaml", CUSTOMER_OPENAPI)]);
    let config = fixture.root.join("real/laine.toml");
    fs::write(
        &config,
        "version = 1\n\n[[services]]\nname = \"api\"\npath = \"api\"\nopenapi = \"openapi.yaml\"\n",
    )
    .unwrap();
    let links = fixture.root.join("links");
    fs::create_dir_all(&links).unwrap();
    let link = links.join("laine.toml");
    if !link_file(&config, &link) {
        return;
    }
    let link = link.to_str().unwrap();

    // `check`, `consumers`, and `simulate` resolve service paths from the target's directory.
    // Removing the endpoint is breaking, so a resolved `simulate` exits with the policy code.
    let endpoint = [
        "--service",
        "api",
        "--method",
        "GET",
        "--path",
        "/customers/:id",
    ];
    for (args, expected) in [
        (vec!["check", "--repo", "api"], 0),
        ([&["consumers"][..], &endpoint].concat(), 0),
        (
            [
                &["simulate"][..],
                &endpoint,
                &["--change", "remove-endpoint"],
            ]
            .concat(),
            2,
        ),
    ] {
        let args = [args, vec!["--config", link]].concat();
        let output = fixture.run(&fixture.root, &args);
        assert_eq!(output.status.code(), Some(expected), "{args:?}: {output:?}");
    }
    // `analyze` and `index` keep resolving them from the link's directory.
    for args in [&["analyze", "--repo", "api"][..], &["index"][..]] {
        let mut args = args.to_vec();
        args.extend(["--config", link]);
        let output = fixture.run(&fixture.root, &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("links"), "{args:?}: {stderr}");
    }
    // Without `--repo`, the service is picked by `cwd` below the link, then read from the target.
    let beside_link = links.join("api");
    fs::create_dir_all(&beside_link).unwrap();
    let endpoint = ["--method", "GET", "--path", "/customers/:id"];
    for (args, expected) in [
        (vec!["check"], 0),
        ([&["consumers"][..], &endpoint].concat(), 0),
        (
            [
                &["simulate"][..],
                &endpoint,
                &["--change", "remove-endpoint"],
            ]
            .concat(),
            2,
        ),
    ] {
        let args = [args, vec!["--config", link]].concat();
        let output = fixture.run(&beside_link, &args);
        assert_eq!(output.status.code(), Some(expected), "{args:?}: {output:?}");
    }
}

#[test]
fn zero_config_explains_repositories_without_commits_or_working_tree() {
    let fixture = ZeroConfigFixture::new("no-commits");
    let empty = fixture.root.join("empty-api");
    fs::create_dir_all(&empty).unwrap();
    git(&empty, &["init", "-q"]);
    fs::write(empty.join("openapi.yaml"), CUSTOMER_OPENAPI).unwrap();
    let bare = fixture.root.join("bare.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);

    for (cwd, expected) in [(&empty, "has no commits yet"), (&bare, "bare repository")] {
        let output = fixture.run(cwd, &["check"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{stderr}");
    }
}

#[test]
fn zero_config_reports_a_producer_catalogue_it_could_not_read() {
    let fixture = ZeroConfigFixture::new("broken-catalogue");
    let projects = wrapper_workspace(&fixture);
    fixture.init_repo("projects/billing", &[("openapi.yaml", "openapi: [")]);

    let report = consumers_of_customer(&fixture, &projects, "head");
    assert_eq!(other_diagnostics(&report)[0]["repo"], "billing");
}

#[test]
fn zero_config_marks_coverage_incomplete_for_producer_sources_it_cannot_decode() {
    // A spec and a manifest in encodings Laine cannot read, next to a readable producer.
    let utf16 = [0xff, 0xfe, 0x6f, 0x00];
    for (label, file) in [("spec", "openapi.yaml"), ("manifest", "requirements.txt")] {
        let fixture = ZeroConfigFixture::new(label);
        let projects = wrapper_workspace(&fixture);
        let rival = fixture.init_repo("projects/billing", &[("README.md", "billing\n")]);
        fs::write(rival.join(file), utf16).unwrap();
        git(&rival, &["add", "-A"]);
        git(&rival, &["commit", "-qm", "add source"]);

        let report = consumers_of_customer(&fixture, &projects, "head");
        let gap = other_diagnostics(&report)[0];
        assert_eq!(gap["repo"], "billing", "{report}");
        assert_eq!(gap["file"], file, "{report}");
    }
}

#[test]
fn workspace_edit_detects_sources_of_a_nested_service_path() {
    let fixture = ZeroConfigFixture::new("nested-edit");
    let repo = fixture.init_repo(
        "projects/repo",
        &[
            ("openapi.yaml", CUSTOMER_OPENAPI),
            (".env.example", "API_URL=http://unrelated.example\n"),
            (
                "nested/package.json",
                r#"{"dependencies":{"express":"^5"}}"#,
            ),
        ],
    );
    let config = fixture.root.join("edit.toml");
    fs::write(
        &config,
        "version = 1\n\n[[services]]\nname = \"nested\"\npath = \"projects/repo/nested\"\n",
    )
    .unwrap();
    assert!(repo.join("nested").is_dir());
    let add = fixture.run(
        &fixture.root,
        &["workspace", "add", "shop", config.to_str().unwrap()],
    );
    assert_eq!(add.status.code(), Some(0), "{add:?}");
    assert_exit_stdout(
        fixture.run(&fixture.root, &["workspace", "edit", "shop", "--all"]),
        0,
    );

    let written = fs::read_to_string(&config).unwrap();
    let nested = written
        .split("[[services]]")
        .find(|block| block.contains("name = \"nested\""))
        .unwrap();
    assert!(nested.contains("express"), "{written}");
    assert!(!nested.contains("openapi"), "{written}");
    assert!(!written.contains("unrelated.example"), "{written}");
}

#[test]
fn analyze_keeps_the_git_error_code_for_a_checkout_without_commits() {
    let fixture = ZeroConfigFixture::new("unborn-config");
    let repo = fixture.root.join("api");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(
        repo.join("laine.toml"),
        "version = 1\n\n[[services]]\nname = \"api\"\npath = \".\"\nopenapi = \"openapi.yaml\"\n",
    )
    .unwrap();
    let output = fixture.run(&repo, &["analyze", "--repo", "api", "--format", "json"]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["diagnostics"][0]["code"], "git_snapshot_error",
        "{report}"
    );
}

#[test]
fn init_and_edit_keep_env_example_ahead_of_env_development() {
    let fixture = ZeroConfigFixture::new("env-order");
    let repo = fixture.init_repo(
        "projects/web",
        &[
            (".env.example", "API_URL=http://example.test\n"),
            (".env.development", "API_URL=http://development.test\n"),
        ],
    );
    let config = fixture.root.join("edit.toml");
    let projects = fixture.root.join("projects");
    assert_exit_stdout(
        fixture.run(
            &fixture.root,
            &[
                "init",
                "--path",
                config.to_str().unwrap(),
                "--scan",
                projects.to_str().unwrap(),
                "--all",
            ],
        ),
        0,
    );
    let written = fs::read_to_string(&config).unwrap();
    assert!(written.contains("http://example.test"), "{written}");

    // A variable that appears later is discovered by `workspace edit` in the same order.
    for (file, host) in [
        (".env.example", "example"),
        (".env.development", "development"),
    ] {
        let path = repo.join(file);
        let mut raw = fs::read_to_string(&path).unwrap();
        raw.push_str(&format!("AUTH_URL=http://auth.{host}.test\n"));
        fs::write(path, raw).unwrap();
    }
    let add = fixture.run(
        &fixture.root,
        &["workspace", "add", "shop", config.to_str().unwrap()],
    );
    assert_eq!(add.status.code(), Some(0), "{add:?}");
    assert_exit_stdout(
        fixture.run(&fixture.root, &["workspace", "edit", "shop", "--all"]),
        0,
    );
    let written = fs::read_to_string(&config).unwrap();
    assert!(written.contains("http://auth.example.test"), "{written}");
    assert!(!written.contains("development.test"), "{written}");
}
