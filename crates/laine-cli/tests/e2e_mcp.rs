use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use laine_core::config::WorkspaceConfig;
use laine_core::fixtures::{DemoWorkspacePaths, create_demo_workspace};
use laine_core::workspace::WorkspaceRegistry;
use serde_json::{Value, json};

const PRODUCER: &str = "customer-service";
const HEAD: &str = "feature/split-customer-name";
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    // Give each test an isolated workspace and registry.
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("laine-mcp-{}-{nonce}-{seq}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    // Materialize the committed fixture history shared with the CLI tests.
    fn demo(&self) -> DemoWorkspacePaths {
        create_demo_workspace(&self.0.join("workspace")).unwrap()
    }

    // Start the real binary with a private user-state directory.
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_laine"));
        command
            .current_dir(&self.0)
            .env("LAINE_HOME", self.0.join("state"));
        command
    }
}

impl Drop for TestDirectory {
    // Clean up workspace and registry files after the child has exited.
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct McpClient {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl McpClient {
    // Open both sides of the stdio transport for an interactive session.
    fn start(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
        }
    }

    // Send a raw CRLF frame to exercise cross-platform line framing.
    fn send(&mut self, frame: &str) {
        write!(self.input.as_mut().unwrap(), "{frame}\r\n").unwrap();
    }

    // Read the response before sending more requests, proving the server flushes it.
    fn receive(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(
            self.output.read_line(&mut line).unwrap(),
            0,
            "unexpected EOF"
        );
        let response: Value = serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("non-JSON-RPC stdout: {error}: {line:?}"));
        assert_eq!(response["jsonrpc"], "2.0");
        response
    }

    // Send an identified request and make sure the exact ID comes back.
    fn request(&mut self, id: Value, method: &str, params: Value) -> Value {
        self.send(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        );
        let response = self.receive();
        assert_eq!(response["id"], id);
        response
    }

    // Call a tool and preserve the outer JSON-RPC response for error assertions.
    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request(
            json!(5),
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
    }

    // Close stdin, verify that stdout is empty, and reap the server.
    fn finish(mut self) {
        self.input.take();
        let mut rest = String::new();
        self.output.read_to_string(&mut rest).unwrap();
        assert!(self.child.wait().unwrap().success());
        assert!(rest.is_empty(), "unexpected trailing stdout: {rest:?}");
    }
}

impl Drop for McpClient {
    // Reap the server even when an assertion fails before normal EOF.
    fn drop(&mut self) {
        if self.input.take().is_some() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// Run the CLI report producer and decode its canonical JSON document.
fn cli_json(mut command: Command, exit_code: i32) -> Value {
    let output = command.arg("--format=json").output().unwrap();
    assert_eq!(output.status.code(), Some(exit_code), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

// Assert the common result shape and return its structured report.
fn success(response: &Value) -> &Value {
    let result = &response["result"];
    assert_eq!(result["isError"], false, "{response:#}");
    assert_eq!(result["content"][0]["type"], "text");
    assert!(!result["content"][0]["text"].as_str().unwrap().is_empty());
    &result["structuredContent"]
}

// Confirm every serialized evidence snippet is blank or omitted.
fn assert_no_snippets(value: &Value) {
    match value {
        Value::Object(fields) => {
            if let Some(snippet) = fields.get("snippet") {
                assert_eq!(*snippet, "");
            }
            fields.values().for_each(assert_no_snippets);
        }
        Value::Array(items) => items.iter().for_each(assert_no_snippets),
        _ => {}
    }
}

// Exercise negotiation, notification handling, tool discovery, and graceful shutdown.
#[test]
fn negotiates_mcp_and_lists_read_only_tools() {
    let temp = TestDirectory::new();
    let mut command = temp.command();
    command.arg("mcp");
    let mut mcp = McpClient::start(command);

    for (offered, expected) in [
        ("2025-06-18", "2025-06-18"),
        ("2025-03-26", "2025-03-26"),
        ("2024-11-05", "2024-11-05"),
        ("2099-01-01", "2025-06-18"),
        ("2025-11-25", "2025-06-18"),
    ] {
        let response = mcp.request(
            json!(offered),
            "initialize",
            json!({"protocolVersion": offered, "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
        );
        assert_eq!(response["result"]["protocolVersion"], expected);
        assert_eq!(
            response["result"]["capabilities"],
            json!({"tools": {"listChanged": false}})
        );
        assert_eq!(
            response["result"]["serverInfo"],
            json!({"name": "laine", "version": env!("CARGO_PKG_VERSION")})
        );
        let instructions = response["result"]["instructions"]
            .as_str()
            .unwrap_or_default();
        for expected in [
            "other repositories",
            "laine_analyze",
            "laine_simulate_change",
            "laine_consumers",
            "do not call the change safe",
        ] {
            assert!(
                instructions.contains(expected),
                "{expected}: {instructions}"
            );
        }
    }

    mcp.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    mcp.send(r#"{"jsonrpc":"2.0","method":"unknown_notification"}"#);
    assert_eq!(
        mcp.request(json!(1), "ping", json!({}))["result"],
        json!({})
    );
    let response = mcp.request(json!(2), "tools/list", json!({}));
    let tools = response["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 6);
    for (tool, name) in tools.iter().zip([
        "laine_consumers",
        "laine_simulate_change",
        "laine_analyze",
        "laine_explain_policy",
        "laine_workspace_validate",
        "laine_workspace_discover",
    ]) {
        assert_eq!(tool["name"], name);
        assert_eq!(
            tool["annotations"],
            json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            })
        );
        let description = tool["description"].as_str().unwrap();
        assert!(!description.is_empty());
        if ["laine_analyze", "laine_simulate_change"].contains(&name) {
            assert!(description.contains("Use it "), "{description}");
        }
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }
    assert_eq!(
        tools[0]["inputSchema"]["required"],
        json!(["method", "path"])
    );
    let discover_inputs: Vec<_> = tools[5]["inputSchema"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(discover_inputs, ["config", "cwd", "workspace"]);
    mcp.finish();
}

// Verify CLI parity and prove that session privacy and cache flags override tool inputs.
#[test]
fn returns_canonical_reports_and_enforces_read_only_session_flags() {
    let temp = TestDirectory::new();
    let paths = temp.demo();
    let cache = paths.root.join("mcp-cache.sqlite3");
    let mut config = WorkspaceConfig::load_from_path(&paths.config_path).unwrap();
    config.cache_path = Some(cache.clone());
    config.policy.ignore_endpoints = vec!["GET /internal/*".into()];
    config.save_to_path(&paths.config_path).unwrap();

    let mut command = temp.command();
    command
        .args(["mcp", "--no-cache", "--no-snippets", "--config"])
        .arg(&paths.config_path);
    let mut mcp = McpClient::start(command);

    let mut cli = temp.command();
    cli.args(["analyze", "--config"])
        .arg(&paths.config_path)
        .args([
            "--repo",
            PRODUCER,
            "--base",
            "main",
            "--head",
            HEAD,
            "--no-cache",
            "--no-snippets",
            "--include-repo-roots",
            "--consumer-revision",
            "worktree",
        ]);
    let response = mcp.call("laine_analyze", json!({
        "repo": PRODUCER, "base": "main", "head": HEAD,
        "no_cache": false, "no_snippets": false, "include_repo_roots": true, "consumer_revision": "worktree"
    }));
    let analyzed = success(&response);
    assert_eq!(*analyzed, cli_json(cli, 2));
    assert_eq!(analyzed["exit_code"], 2);
    assert_eq!(analyzed["policy"]["should_fail"], true);
    assert!(!analyzed["findings"].as_array().unwrap().is_empty());
    assert_no_snippets(analyzed);

    let mut cli = temp.command();
    cli.args(["consumers", "--config"])
        .arg(&paths.config_path)
        .args([
            "--service",
            PRODUCER,
            "--method",
            "GET",
            "--path",
            "/customers/42",
            "--field",
            "fullName",
            "--producer-revision",
            "main",
            "--no-cache",
            "--no-snippets",
        ]);
    let response = mcp.call(
        "laine_consumers",
        json!({
            "service": PRODUCER, "method": "GET", "path": "/customers/42", "field": "fullName",
            "producer_revision": "main", "no_cache": false, "no_snippets": false
        }),
    );
    let consumers = success(&response);
    assert_eq!(*consumers, cli_json(cli, 0));
    assert_no_snippets(consumers);

    let mut cli = temp.command();
    cli.args(["workspace", "validate", "--config"])
        .arg(&paths.config_path);
    assert_eq!(
        *success(&mcp.call("laine_workspace_validate", json!({}))),
        cli_json(cli, 0)
    );

    let response = mcp.call(
        "laine_explain_policy",
        json!({
            "endpoint": {"method": "GET", "path": "internal/metrics/"},
            "repo": PRODUCER, "base": "main", "head": HEAD, "no_cache": false
        }),
    );
    let explanation = success(&response);
    assert_eq!(explanation["schema_version"], 1);
    assert_eq!(
        explanation["endpoint_check"],
        json!({
            "method": "GET", "normalized_path": "/internal/metrics", "ignored": true,
            "matched_patterns": ["GET /internal/*"]
        })
    );
    assert_eq!(
        explanation["policy"]["ignore_endpoints"],
        json!(["GET /internal/*"])
    );
    let evaluation = &explanation["evaluation"];
    assert_eq!(evaluation["exit_code"], 2);
    assert_eq!(evaluation["should_fail"], true);
    assert_eq!(evaluation["reason"], analyzed["policy"]["reason"]);
    assert_eq!(
        evaluation["coverage_complete"],
        analyzed["coverage"]["complete"]
    );
    assert_eq!(
        evaluation["blocking_findings"],
        analyzed["policy"]["blocking_findings"]
    );
    assert_eq!(
        evaluation["finding_decisions"][0]["id"],
        analyzed["findings"][0]["id"]
    );
    assert_eq!(evaluation["finding_decisions"][0]["status"], "blocking");
    assert!(
        !evaluation["unresolved_calls"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_no_snippets(evaluation);

    mcp.finish();
    for path in [
        &cache,
        &paths.root.join("mcp-cache.sqlite3-wal"),
        &paths.root.join("mcp-cache.sqlite3-shm"),
        &temp.0.join("state"),
    ] {
        assert!(!path.exists(), "MCP wrote {}", path.display());
    }
}

// Cover workspace selection from cwd, named registry entries, and explicit config overrides.
#[test]
fn resolves_per_call_workspace_selection_and_explains_thresholds() {
    let temp = TestDirectory::new();
    let paths = temp.demo();
    let state = temp.0.join("state");
    fs::create_dir(&state).unwrap();
    let registry_path = state.join("workspaces.toml");
    let mut registry = WorkspaceRegistry::empty();
    registry
        .register("demo", paths.config_path.clone(), false)
        .unwrap();
    registry.save_to_path(&registry_path).unwrap();
    let mut config = WorkspaceConfig::load_from_path(&paths.config_path).unwrap();
    config.policy.fail_on = laine_core::model::Severity::Critical;
    config.save_to_path(&paths.config_path).unwrap();

    let mut command = temp.command();
    command.args(["mcp", "--config", "nonexistent.toml", "--no-cache"]);
    let mut mcp = McpClient::start(command);
    let response = mcp.call(
        "laine_explain_policy",
        json!({
            "config": "laine.toml", "cwd": paths.root,
            "endpoint": {"method": "GET", "path": "/customers/{id}"}
        }),
    );
    let policy = success(&response);
    assert_eq!(policy["policy"]["fail_on"], "CRITICAL");
    assert_eq!(policy["endpoint_check"]["ignored"], false);
    assert!(policy.get("evaluation").is_none());

    let response = mcp.call(
        "laine_explain_policy",
        json!({
            "workspace": "demo", "repo": PRODUCER, "base": "main", "head": HEAD
        }),
    );
    let evaluation = &success(&response)["evaluation"];
    assert_eq!(evaluation["should_fail"], false);
    assert_eq!(evaluation["blocking_findings"], 0);
    assert_eq!(evaluation["finding_decisions"][0]["status"], "non_blocking");

    let mut cli = temp.command();
    cli.args(["workspace", "validate", "--all", "--strict"]);
    assert_eq!(
        *success(&mcp.call(
            "laine_workspace_validate",
            json!({"all": true, "strict": true})
        )),
        cli_json(cli, 0),
    );

    mcp.finish();

    let mut command = temp.command();
    command.args(["mcp", "--no-cache"]);
    let mut mcp = McpClient::start(command);
    let mut cli = temp.command();
    cli.current_dir(&paths.customer_service)
        .args(["check", "--staged", "--no-cache"]);
    let response = mcp.call(
        "laine_analyze",
        json!({"cwd": paths.customer_service, "staged": true}),
    );
    assert_eq!(*success(&response), cli_json(cli, 0));
    mcp.finish();
}

// Keep malformed messages, invalid parameters, and sanitized runtime errors distinct.
#[test]
fn reports_protocol_and_runtime_errors_without_echoing_raw_input() {
    let temp = TestDirectory::new();
    let config = temp.0.join("invalid.toml");
    let private_input = "private-marker";
    fs::write(&config, format!("version = [{private_input}")).unwrap();
    let mut command = temp.command();
    command.args(["mcp", "--config"]).arg(&config);
    let mut mcp = McpClient::start(command);

    // Blank lines are not messages, so the next response belongs to the next request.
    mcp.send("");
    mcp.send(" \t ");
    assert_eq!(
        mcp.request(json!(2), "ping", json!({}))["result"],
        json!({})
    );

    mcp.send("{ not JSON");
    let parse_error = mcp.receive();
    assert_eq!(parse_error["error"]["code"], -32700);
    assert_eq!(parse_error["id"], Value::Null);
    mcp.send(r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#);
    assert_eq!(mcp.receive()["error"]["code"], -32600);
    assert_eq!(
        mcp.request(json!(3), "missing", json!({}))["error"]["code"],
        -32601
    );
    assert_eq!(
        mcp.request(json!(4), "initialize", json!({"protocolVersion": 7}))["error"]["code"],
        -32602
    );
    for (name, args) in [
        ("missing", json!({})),
        ("laine_analyze", json!(null)),
        ("laine_analyze", json!({"staged": "true"})),
        ("laine_analyze", json!({"consumer_revision": "main"})),
        ("laine_consumers", json!({"method": "GET", "path": ""})),
        (
            "laine_consumers",
            json!({"method": "CONNECT", "path": "/x"}),
        ),
        ("laine_consumers", json!({"path": "/x"})),
        (
            "laine_consumers",
            json!({"method": "GET", "path": "/x", "extra": true}),
        ),
        (
            "laine_explain_policy",
            json!({"endpoint": {"method": "GET", "path": "/x", "extra": true}}),
        ),
        (
            "laine_workspace_validate",
            json!({"all": true, "name": "demo"}),
        ),
        (
            "laine_workspace_validate",
            json!({"all": true, "config": "laine.toml"}),
        ),
    ] {
        assert_eq!(mcp.call(name, args)["error"]["code"], -32602, "{name}");
    }

    let mut cli = temp.command();
    cli.args(["analyze", "--config"])
        .arg(&config)
        .args(["--repo", PRODUCER]);
    let reply = mcp.call("laine_analyze", json!({"repo": PRODUCER}));
    let result = &reply["result"];
    assert_eq!(result["isError"], true);
    // Only the message differs from the CLI report: it says where the file is broken.
    let mut expected = cli_json(cli, 1);
    let actual = result["structuredContent"]["diagnostics"][0]["message"]
        .as_str()
        .unwrap();
    let prefix = format!(
        "The workspace TOML could not be parsed. {}: TOML parse error at line 1, column ",
        config.display()
    );
    assert!(actual.starts_with(&prefix), "{actual}");
    assert_eq!(result["content"][0]["text"], actual);
    expected["diagnostics"][0]["message"] = json!(actual);
    assert_eq!(result["structuredContent"], expected);
    assert_eq!(
        result["structuredContent"]["diagnostics"][0]["code"],
        "invalid_config_syntax"
    );
    assert!(!result.to_string().contains(private_input));
    mcp.finish();
}

const PARCEL_OPENAPI: &str = r#"openapi: 3.0.3
info:
  title: Parcel API
  version: "1.0.0"
paths:
  /parcels/{id}:
    get:
      responses:
        '200':
          description: Parcel
          content:
            application/json:
              schema:
                type: object
                required: [id, recipient]
                properties:
                  id:
                    type: string
                  recipient:
                    type: string
"#;

// The same contract without the `recipient` response field.
fn parcel_openapi_without_recipient() -> String {
    PARCEL_OPENAPI.replace("[id, recipient]", "[id]").replace(
        "                  recipient:\n                    type: string\n",
        "",
    )
}

// Commit a small repository with a process-local identity.
fn init_repo(repo: &Path, files: &[(&str, &str)]) {
    fs::create_dir_all(repo).unwrap();
    for (file, contents) in files {
        let path = repo.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    for args in [
        &["init", "-b", "main"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=Laine Test",
            "-c",
            "user.email=test@laine.local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "initial",
        ],
    ] {
        let output = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

fn start_no_cache(temp: &TestDirectory) -> McpClient {
    let mut command = temp.command();
    command.args(["mcp", "--no-cache"]);
    McpClient::start(command)
}

// Drive every tool from a directory without `laine.toml` and compare against the CLI.
fn exercise_zero_config_tools(
    temp: &TestDirectory,
    cwd: &Path,
    producer: &str,
    consumer: &str,
    mode: &str,
    kind: &str,
) {
    let mut mcp = start_no_cache(temp);

    let response = mcp.call("laine_workspace_discover", json!({"cwd": cwd}));
    let discovered = success(&response);
    assert_eq!(discovered["schema_version"], 1);
    assert_eq!(discovered["registered_workspaces"], json!([]));
    assert_eq!(discovered["resolved"]["mode"], mode);
    assert!(discovered["resolved"].get("config_path").is_none());
    let services = discovered["resolved"]["services"].as_array().unwrap();
    let service = services.iter().find(|s| s["name"] == producer).unwrap();
    assert_eq!(service["is_producer"], true);
    assert_eq!(service["openapi"], "openapi.yaml");

    let mut cli = temp.command();
    cli.current_dir(cwd)
        .args(["analyze", "--repo", producer, "--no-cache"]);
    let response = mcp.call("laine_analyze", json!({"cwd": cwd}));
    let analyzed = success(&response);
    assert_eq!(*analyzed, cli_json(cli, 2));
    assert_eq!(analyzed["findings"][0]["consumers"][0]["repo"], consumer);

    let response = mcp.call(
        "laine_consumers",
        json!({"cwd": cwd, "method": "GET", "path": "/parcels/:id"}),
    );
    assert_eq!(success(&response)["consumers"][0]["repo"], consumer);

    let response = mcp.call(
        "laine_simulate_change",
        json!({
            "cwd": cwd, "method": "GET", "path": "/parcels/:id",
            "change": "remove-response-field", "field": "recipient"
        }),
    );
    assert_eq!(success(&response)["exit_code"], 2);

    let response = mcp.call("laine_explain_policy", json!({"cwd": cwd}));
    let policy = success(&response);
    assert_eq!(policy["ephemeral"], true);
    assert_eq!(policy["policy"]["fail_on"], "HIGH");
    assert!(
        policy["config_path"]
            .as_str()
            .unwrap()
            .starts_with("ephemeral (")
    );
    let response = mcp.call(
        "laine_explain_policy",
        json!({"cwd": cwd, "repo": producer}),
    );
    assert_eq!(success(&response)["evaluation"]["should_fail"], true);

    let response = mcp.call("laine_workspace_validate", json!({"cwd": cwd}));
    let validation = success(&response);
    assert_eq!(validation["valid"], true, "{validation:#}");
    assert_eq!(validation["workspaces"][0]["ephemeral"], kind);

    mcp.finish();
    assert!(
        !temp.0.join("state").exists(),
        "--no-cache created LAINE_HOME"
    );
}

#[test]
fn serves_every_tool_on_a_single_repository_without_laine_toml() {
    let temp = TestDirectory::new();
    let repo = temp.0.join("parcel-api");
    init_repo(
        &repo,
        &[
            ("openapi.yaml", PARCEL_OPENAPI),
            (
                "web/client.ts",
                "export async function load() {\n  const response = await fetch(\"http://parcel-api/parcels/42\");\n  const parcel = await response.json();\n  return parcel.recipient;\n}\n",
            ),
        ],
    );
    fs::write(
        repo.join("openapi.yaml"),
        parcel_openapi_without_recipient(),
    )
    .unwrap();

    exercise_zero_config_tools(
        &temp,
        &repo,
        "parcel-api",
        "parcel-api",
        "ephemeral_single_repo",
        "single_repo",
    );
    assert!(!repo.join("laine.toml").exists());
}

#[test]
fn serves_every_tool_on_a_folder_of_repositories_without_laine_toml() {
    let temp = TestDirectory::new();
    let projects = temp.0.join("projects");
    let api = projects.join("parcel-api");
    init_repo(&api, &[("openapi.yaml", PARCEL_OPENAPI)]);
    init_repo(
        &projects.join("parcel-web"),
        &[(
            "src/client.ts",
            "export async function load() {\n  const parcel = await apiClient.get('/parcels/42');\n  return parcel.recipient;\n}\n",
        )],
    );
    fs::write(api.join("openapi.yaml"), parcel_openapi_without_recipient()).unwrap();

    exercise_zero_config_tools(
        &temp,
        &projects,
        "parcel-api",
        "parcel-web",
        "ephemeral_multi_repo",
        "multi_repo",
    );
    assert!(!projects.join("laine.toml").exists());
}

#[test]
fn discovers_file_registered_and_unresolved_directories() {
    let temp = TestDirectory::new();
    let file_repo = temp.0.join("parcel-api");
    let registered_repo = temp.0.join("billing-api");
    let empty = temp.0.join("empty");
    let broken = temp.0.join("broken");
    init_repo(&file_repo, &[("openapi.yaml", PARCEL_OPENAPI)]);
    init_repo(&registered_repo, &[("openapi.yaml", PARCEL_OPENAPI)]);
    init_repo(&broken, &[("openapi.yaml", PARCEL_OPENAPI)]);
    fs::create_dir(&empty).unwrap();

    let config = |name: &str, path: &str| {
        format!(
            "version = 1\n\n[[services]]\nname = \"{name}\"\npath = \"{path}\"\nopenapi = \"openapi.yaml\"\n"
        )
    };
    fs::write(file_repo.join("laine.toml"), config("parcel-api", ".")).unwrap();
    let registered_config = temp.0.join("billing.toml");
    fs::write(&registered_config, config("billing-api", "billing-api")).unwrap();
    let private_input = "private-marker";
    fs::write(
        broken.join("laine.toml"),
        format!("version = [{private_input}"),
    )
    .unwrap();

    let state = temp.0.join("state");
    fs::create_dir(&state).unwrap();
    let mut registry = WorkspaceRegistry::empty();
    registry
        .register("billing", registered_config, false)
        .unwrap();
    registry
        .save_to_path(&state.join("workspaces.toml"))
        .unwrap();

    let mut mcp = start_no_cache(&temp);
    for (arguments, mode) in [
        (json!({"cwd": file_repo}), "file"),
        (json!({"cwd": registered_repo}), "registered"),
        (json!({"cwd": empty, "workspace": "billing"}), "registered"),
        (json!({"cwd": empty}), "none"),
        (json!({"cwd": empty, "workspace": "unknown"}), "none"),
        (json!({"cwd": empty, "config": "missing.toml"}), "none"),
        (json!({"cwd": broken}), "none"),
    ] {
        let response = mcp.call("laine_workspace_discover", arguments.clone());
        let report = success(&response);
        assert_eq!(report["resolved"]["mode"], mode, "{arguments}");
        assert_eq!(report["registered_workspaces"][0]["name"], "billing");
        assert_eq!(report["registered_workspaces"][0]["exists"], true);
        assert!(!response.to_string().contains(private_input));
        match mode {
            "file" => assert!(report["resolved"]["config_path"].is_string()),
            "registered" => assert_eq!(report["resolved"]["workspace_name"], "billing"),
            _ => {
                assert!(!report["resolved"]["reason"].as_str().unwrap().is_empty());
                assert!(!report["resolved"]["hint"].as_str().unwrap().is_empty());
            }
        }
    }

    // A broken local file is reported instead of being replaced by a zero-config workspace.
    for (name, arguments) in [
        ("laine_analyze", json!({"cwd": broken})),
        ("laine_explain_policy", json!({"cwd": broken})),
        (
            "laine_consumers",
            json!({"cwd": broken, "method": "GET", "path": "/parcels/:id"}),
        ),
    ] {
        let response = mcp.call(name, arguments);
        assert_eq!(response["result"]["isError"], true, "{name}");
        assert_eq!(
            response["result"]["structuredContent"]["diagnostics"][0]["code"],
            "invalid_config_syntax",
            "{name}"
        );
        assert!(!response.to_string().contains(private_input));
    }

    // A registered workspace that also matches never replaces a broken file above `cwd`.
    fs::create_dir(registered_repo.join("docs")).unwrap();
    fs::write(
        registered_repo.join("laine.toml"),
        format!("version = [{private_input}"),
    )
    .unwrap();
    let nested = registered_repo.join("docs");
    for (name, arguments) in [
        ("laine_analyze", json!({"cwd": nested})),
        ("laine_explain_policy", json!({"cwd": nested})),
        (
            "laine_explain_policy",
            json!({"cwd": nested, "repo": "billing-api"}),
        ),
        (
            "laine_consumers",
            json!({"cwd": nested, "method": "GET", "path": "/parcels/:id"}),
        ),
        (
            "laine_simulate_change",
            json!({"cwd": nested, "method": "GET", "path": "/parcels/:id", "change": "remove-endpoint"}),
        ),
    ] {
        let response = mcp.call(name, arguments);
        assert_eq!(response["result"]["isError"], true, "{name}");
        assert!(!response.to_string().contains(private_input));
    }
    let response = mcp.call("laine_workspace_discover", json!({"cwd": nested}));
    assert_eq!(
        success(&response)["resolved"]["code"],
        "invalid_config_syntax"
    );
    let response = mcp.call("laine_workspace_validate", json!({"cwd": nested}));
    assert_eq!(success(&response)["valid"], false);
    assert!(!response.to_string().contains(private_input));

    // An explicit file keeps its own policy report, without zero-config markers.
    let response = mcp.call("laine_explain_policy", json!({"cwd": file_repo}));
    let policy = success(&response);
    assert!(policy.get("ephemeral").is_none());
    assert_eq!(policy["policy"]["fail_on"], "LOW");
    mcp.finish();
}

#[test]
fn warns_when_a_wrapper_cannot_be_attributed_to_one_producer() {
    let temp = TestDirectory::new();
    let projects = temp.0.join("projects");
    for name in ["parcel-api", "billing-api"] {
        init_repo(&projects.join(name), &[("openapi.yaml", PARCEL_OPENAPI)]);
    }
    init_repo(
        &projects.join("parcel-web"),
        &[(
            "src/client.ts",
            "export async function load() {\n  const parcel = await apiClient.get('/parcels/42');\n  return parcel.recipient;\n}\n",
        )],
    );
    fs::write(
        projects.join("parcel-api/openapi.yaml"),
        parcel_openapi_without_recipient(),
    )
    .unwrap();

    let mut mcp = start_no_cache(&temp);
    let response = mcp.call(
        "laine_analyze",
        json!({"cwd": projects, "repo": "parcel-api"}),
    );
    success(&response);
    let warning = response["result"]["content"][1]["text"].as_str().unwrap();
    assert!(
        warning.starts_with("Warning: ") && warning.contains("apiClient"),
        "{warning}"
    );

    let response = mcp.call("laine_workspace_discover", json!({"cwd": projects}));
    assert_eq!(
        success(&response)["resolved"]["warnings"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let response = mcp.call("laine_workspace_validate", json!({"cwd": projects}));
    assert_eq!(
        success(&response)["workspaces"][0]["issues"][0]["code"],
        "ambiguous_client_mapping"
    );
    mcp.finish();
}

#[test]
fn never_echoes_the_contents_of_a_broken_workspace_registry() {
    let temp = TestDirectory::new();
    let empty = temp.0.join("empty");
    let state = temp.0.join("state");
    fs::create_dir(&empty).unwrap();
    fs::create_dir(&state).unwrap();
    fs::write(
        state.join("workspaces.toml"),
        "version = 1\n\n[workspaces]\nshop = \"private-marker\"\nshop = \"private-marker\"\n",
    )
    .unwrap();

    for format in ["terminal", "json"] {
        let output = temp
            .command()
            .current_dir(&empty)
            .args(["workspace", "validate", "--format", format])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("private-marker"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private-marker"));
    }

    let mut mcp = start_no_cache(&temp);
    for (name, arguments) in [
        ("laine_workspace_validate", json!({"cwd": empty})),
        ("laine_workspace_discover", json!({"cwd": empty})),
        (
            "laine_workspace_discover",
            json!({"cwd": empty, "workspace": "shop"}),
        ),
        ("laine_analyze", json!({"cwd": empty})),
        ("laine_explain_policy", json!({"cwd": empty})),
        (
            "laine_consumers",
            json!({"cwd": empty, "method": "GET", "path": "/x"}),
        ),
    ] {
        let response = mcp.call(name, arguments);
        assert!(
            !response.to_string().contains("private-marker"),
            "{name}: {response}"
        );
    }
    mcp.finish();
}

#[test]
fn never_quotes_a_broken_file_reached_through_a_relative_cwd() {
    let temp = TestDirectory::new();
    let start = temp.0.join("project/tools");
    let nested = start.join("docs");
    fs::create_dir_all(&nested).unwrap();
    fs::write(
        temp.0.join("project/laine.toml"),
        "version = \"private-marker\"\n",
    )
    .unwrap();
    // The broken file is above the directory the server starts in, so a relative `cwd` has no
    // textual ancestor that reaches it.
    let mut command = temp.command();
    command.current_dir(&start).args(["mcp", "--no-cache"]);
    let mut mcp = McpClient::start(command);
    for name in [
        "laine_workspace_validate",
        "laine_workspace_discover",
        "laine_explain_policy",
        "laine_analyze",
    ] {
        let response = mcp.call(name, json!({"cwd": "docs"})).to_string();
        assert!(!response.contains("private-marker"), "{name}: {response}");
    }
    let report = mcp.call("laine_workspace_validate", json!({"cwd": "docs"}));
    assert_eq!(
        success(&report)["workspaces"][0]["issues"][0]["code"],
        "invalid_workspace_config"
    );
    mcp.finish();

    // The command line never echoes the parser's quoted line either.
    let output = temp
        .command()
        .current_dir(&nested)
        .args(["check"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private-marker"));
}

const ORDERS_SPEC: &str = r#"openapi: 3.0.3
info:
  title: Orders API
  version: "1.0.0"
paths:
  /orders:
    get:
      responses:
        '200':
          description: Orders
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
                  id: { type: string }
                  total: { type: number }
  /health:
    get:
      responses:
        '200':
          description: Health
"#;
const ORDERS_CALLER: &str =
    "export async function list() {\n  return apiClient.get('/orders');\n}\n";

fn git_in(repo: &Path, args: &[&str]) -> String {
    // CI runners have no global identity.
    let output = Command::new("git")
        .current_dir(repo)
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
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

const NOTICE: &str = "Consumers were inferred";

// A folder with the `api` producer and its `web` consumer, plus the equivalent explicit config.
struct Parity {
    temp: TestDirectory,
    projects: PathBuf,
    config: PathBuf,
}

impl Parity {
    fn new() -> Self {
        let temp = TestDirectory::new();
        let projects = temp.0.join("projects");
        init_repo(&projects.join("api"), &[("openapi.yaml", ORDERS_SPEC)]);
        init_repo(&projects.join("web"), &[("src/client.ts", ORDERS_CALLER)]);
        let config = temp.0.join("explicit.toml");
        Self {
            temp,
            projects,
            config,
        }
    }

    fn api(&self) -> PathBuf {
        self.projects.join("api")
    }

    fn commit_api(&self, spec_name: &str, spec: &str) -> String {
        let api = self.api();
        if !api.join(spec_name).exists() {
            git_in(&api, &["mv", "openapi.yaml", spec_name]);
        }
        fs::write(api.join(spec_name), spec).unwrap();
        git_in(&api, &["commit", "-qam", "change"]);
        git_in(&api, &["rev-parse", "HEAD"])
    }

    // Both ways of naming the same workspace must produce the same report, over CLI and MCP.
    fn assert_parity(&self, spec_name: &str, flags: &[&str], arguments: Value, exit_code: i32) {
        let config = format!(
            "version = 1\n\n[policy]\nfail_on = \"high\"\n\n\
             [[services]]\nname = \"api\"\npath = \"projects/api\"\nopenapi = \"{spec_name}\"\nbase_urls = [\"http://api\"]\n\n\
             [[services]]\nname = \"web\"\npath = \"projects/web\"\n\n\
             [[clients]]\nconsumer_service = \"web\"\ncallee = \"apiClient\"\ntarget_service = \"api\"\n"
        );
        self.assert_same_reports(&config, "api", flags, arguments, exit_code);
    }

    // The notice about inferred consumers, and the incomplete coverage it brings, are the only
    // difference. Everything else of the coverage is compared.
    fn without_notice(mut report: Value) -> Value {
        assert_eq!(report["coverage"]["complete"], false, "{report:#}");
        let diagnostics = report["diagnostics"].as_array_mut().unwrap();
        let total = diagnostics.len();
        diagnostics.retain(|item| !item["remediation"].as_str().unwrap().contains(NOTICE));
        assert_eq!(total - diagnostics.len(), 1, "{report:#}");
        let complete = diagnostics.is_empty();
        report["coverage"]["complete"] = json!(complete);
        if complete {
            report.as_object_mut().unwrap().remove("diagnostics");
        }
        report
    }

    fn assert_same_reports(
        &self,
        config: &str,
        repo: &str,
        flags: &[&str],
        arguments: Value,
        exit_code: i32,
    ) -> Value {
        fs::write(&self.config, config).unwrap();
        let config = self.config.to_str().unwrap();

        let analyze = |explicit: bool| {
            let mut command = self.temp.command();
            command
                .current_dir(&self.projects)
                .args(["analyze", "--repo", repo, "--no-cache"])
                .args(flags);
            if explicit {
                command.args(["--config", config]);
            }
            cli_json(command, exit_code)
        };
        let (explicit, inferred) = (analyze(true), Self::without_notice(analyze(false)));
        for field in ["findings", "coverage", "diagnostics", "exit_code"] {
            assert_eq!(
                inferred[field], explicit[field],
                "CLI {field}: {inferred:#}"
            );
        }

        let mut mcp = start_no_cache(&self.temp);
        let mut call = |extra: Value| {
            let mut all = json!({"cwd": self.projects, "repo": repo});
            for source in [&arguments, &extra] {
                for (key, value) in source.as_object().unwrap() {
                    all[key] = value.clone();
                }
            }
            success(&mcp.call("laine_analyze", all)).clone()
        };
        let mcp_explicit = call(json!({"config": config}));
        let mcp_inferred = Self::without_notice(call(json!({})));
        for field in ["findings", "coverage", "diagnostics", "exit_code"] {
            assert_eq!(mcp_inferred[field], mcp_explicit[field], "MCP {field}");
            assert_eq!(mcp_inferred[field], inferred[field], "CLI and MCP {field}");
        }
        mcp.finish();
        inferred
    }

    // A folder with several producers, whose reports must name `consumers`, without other gaps, once
    // each producer loses `/orders`. `settings` holds the clients and variables of the explicit
    // configuration.
    fn assert_producers(
        repos: &[(&str, &[(&str, &str)])],
        settings: &str,
        expected: &[(&str, &[&str])],
    ) {
        let temp = TestDirectory::new();
        let parity = Self {
            projects: temp.0.join("projects"),
            config: temp.0.join("explicit.toml"),
            temp,
        };
        let mut config = "version = 1\n\n[policy]\nfail_on = \"high\"\n".to_owned();
        for (name, files) in repos {
            init_repo(&parity.projects.join(name), files);
            config.push_str(&format!(
                "\n[[services]]\nname = \"{name}\"\npath = \"projects/{name}\"\n"
            ));
            if files.iter().any(|(file, _)| *file == "openapi.yaml") {
                config.push_str(&format!(
                    "openapi = \"openapi.yaml\"\nbase_urls = [\"http://{name}\"]\n"
                ));
            }
        }
        config.push_str(settings);
        for (producer, consumers) in expected {
            let spec = parity.projects.join(producer).join("openapi.yaml");
            fs::write(&spec, without_list_endpoint()).unwrap();
            let exit_code = if consumers.is_empty() { 0 } else { 2 };
            let report = parity.assert_same_reports(&config, producer, &[], json!({}), exit_code);
            let found: Vec<_> = report["findings"][0]["consumers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|consumer| consumer["repo"].as_str().unwrap())
                .collect();
            assert_eq!(found, *consumers, "{producer}");
            assert_eq!(report["coverage"]["complete"], true, "{producer}");
            fs::write(&spec, ORDERS_SPEC).unwrap();
        }
    }
}

fn client(consumer: &str, callee: &str, target: &str) -> String {
    format!(
        "\n[[clients]]\nconsumer_service = \"{consumer}\"\ncallee = \"{callee}\"\ntarget_service = \"{target}\"\n"
    )
}

fn without_list_endpoint() -> String {
    ORDERS_SPEC.replace(
        "  /orders:\n    get:\n      responses:\n        '200':\n          description: Orders\n",
        "",
    )
}

#[test]
fn zero_config_matches_explicit_config_for_a_removed_endpoint() {
    let parity = Parity::new();
    fs::write(parity.api().join("openapi.yaml"), without_list_endpoint()).unwrap();
    parity.assert_parity("openapi.yaml", &[], json!({}), 2);
}

const OTHER_SPEC: &str = "openapi: 3.0.3\ninfo: { title: Billing, version: '1' }\npaths:\n  /invoices:\n    get:\n      responses:\n        '200': { description: Invoices }\n";

#[test]
fn zero_config_matches_explicit_config_when_a_producer_is_also_a_consumer() {
    Parity::assert_producers(
        &[
            ("api", &[("openapi.yaml", ORDERS_SPEC)]),
            (
                "billing",
                &[("openapi.yaml", OTHER_SPEC), ("src/sync.ts", ORDERS_CALLER)],
            ),
        ],
        &client("billing", "apiClient", "api"),
        &[("api", &["billing"])],
    );
}

// Both backends publish the same routes, and each frontend has its own `API_URL`.
#[test]
fn zero_config_matches_explicit_config_for_frontends_with_their_own_backend() {
    let source = "import axios from 'axios';\nconst api = axios.create({ baseURL: process.env.API_URL });\nexport async function list() {\n  return api.get('/orders');\n}\n";
    Parity::assert_producers(
        &[
            ("east", &[("openapi.yaml", ORDERS_SPEC)]),
            ("west", &[("openapi.yaml", ORDERS_SPEC)]),
            (
                "web-a",
                &[(".env.example", "API_URL=http://east\n"), ("a.ts", source)],
            ),
            (
                "web-b",
                &[(".env.example", "API_URL=http://west\n"), ("b.ts", source)],
            ),
        ],
        &(client("web-a", "api", "east") + &client("web-b", "api", "west")),
        &[("east", &["web-a"]), ("west", &["web-b"])],
    );
}

#[test]
fn zero_config_matches_explicit_config_for_one_consumer_of_two_backends() {
    let source = "export async function east() {\n  return fetch(`${process.env.EAST_URL}/orders`, { method: 'GET' });\n}\nexport async function west() {\n  return fetch(`${process.env.WEST_URL}/orders`, { method: 'GET' });\n}\n";
    Parity::assert_producers(
        &[
            ("east", &[("openapi.yaml", ORDERS_SPEC)]),
            ("west", &[("openapi.yaml", ORDERS_SPEC)]),
            ("north", &[("openapi.yaml", ORDERS_SPEC)]),
            (
                "web",
                &[
                    (
                        ".env.example",
                        "EAST_URL=http://east\nWEST_URL=http://west\n",
                    ),
                    ("src/client.ts", source),
                ],
            ),
        ],
        "\n[env]\nEAST_URL = \"http://east\"\nWEST_URL = \"http://west\"\n",
        &[("east", &["web"]), ("west", &["web"]), ("north", &[])],
    );
}

// The gateway publishes the operation that it forwards to the backend.
#[test]
fn zero_config_matches_explicit_config_for_a_gateway() {
    let spec = ORDERS_SPEC.replace("  /orders:\n    get:", "  /orders:\n    post:");
    let forward = "export const createOrder = (payload) => client.post('/orders', payload);\n";
    let with_url = format!(
        "import axios from 'axios';\nconst client = axios.create({{ baseURL: process.env.BACKEND_URL }});\n{forward}"
    );
    Parity::assert_producers(
        &[
            ("backend", &[("openapi.yaml", &spec)]),
            (
                "gateway",
                &[
                    ("openapi.yaml", &spec),
                    (".env.example", "BACKEND_URL=http://backend\n"),
                    ("src/orders.ts", &with_url),
                ],
            ),
        ],
        &client("gateway", "client", "backend"),
        &[("backend", &["gateway"])],
    );

    // Without a base URL the gateway may be calling itself, so the call is only diagnosed.
    let temp = TestDirectory::new();
    let backend = temp.0.join("backend");
    init_repo(&backend, &[("openapi.yaml", &spec)]);
    init_repo(
        &temp.0.join("gateway"),
        &[("openapi.yaml", &spec), ("src/orders.ts", forward)],
    );
    fs::write(backend.join("openapi.yaml"), without_list_endpoint()).unwrap();
    let mut mcp = start_no_cache(&temp);
    let response = mcp.call("laine_analyze", json!({"cwd": temp.0, "repo": "backend"}));
    let report = Parity::without_notice(success(&response).clone());
    assert_eq!(report["exit_code"], 0);
    assert_eq!(report["findings"][0]["consumers"], json!([]));
    let gaps = report["diagnostics"].as_array().unwrap();
    assert_eq!(gaps.len(), 1, "{report:#}");
    assert_eq!(gaps[0]["repo"], "gateway");
    assert_eq!(gaps[0]["file"], "src/orders.ts");
    mcp.finish();
}

#[test]
fn every_tool_says_that_consumers_were_inferred() {
    let parity = Parity::new();
    fs::write(parity.api().join("openapi.yaml"), without_list_endpoint()).unwrap();
    let endpoint =
        json!({"cwd": parity.projects, "service": "api", "method": "GET", "path": "/orders"});
    let mut change = endpoint.clone();
    change["change"] = json!("remove-endpoint");
    let diff = json!({"cwd": parity.projects, "repo": "api"});
    // The second round reads the cache of the first one.
    let mut command = parity.temp.command();
    command.arg("mcp");
    let mut mcp = McpClient::start(command);
    for _ in 0..2 {
        for (tool, arguments) in [
            ("laine_consumers", &endpoint),
            ("laine_simulate_change", &change),
            ("laine_analyze", &diff),
        ] {
            let response = mcp.call(tool, arguments.clone());
            Parity::without_notice(success(&response).clone());
            assert_eq!(response.to_string().matches(NOTICE).count(), 2, "{tool}");
        }
        let response = mcp.call("laine_explain_policy", diff.clone());
        let evaluation = &success(&response)["evaluation"];
        assert_eq!(evaluation["coverage_complete"], false);
        assert_eq!(response.to_string().matches(NOTICE).count(), 1);
    }
    mcp.finish();
}

#[test]
fn every_tool_says_that_only_one_repository_was_read() {
    let temp = TestDirectory::new();
    let projects = temp.0.join("projects");
    let api = projects.join("api");
    init_repo(&api, &[("openapi.yaml", ORDERS_SPEC)]);
    fs::write(api.join("openapi.yaml"), without_list_endpoint()).unwrap();
    let mut command = temp.command();
    command.arg("mcp");
    let mut mcp = McpClient::start(command);
    for (cwd, notice) in [
        (
            &api,
            "Laine read only this repository, so consumers in other repositories are not reported.",
        ),
        (
            &projects,
            "Laine read the only repository it found, so consumers in other repositories are not reported.",
        ),
    ] {
        let endpoint = json!({"cwd": cwd, "service": "api", "method": "GET", "path": "/orders"});
        let mut change = endpoint.clone();
        change["change"] = json!("remove-endpoint");
        let diff = json!({"cwd": cwd, "repo": "api"});
        // The second round reads the cache of the first one.
        for _ in 0..2 {
            for (tool, arguments) in [
                ("laine_consumers", &endpoint),
                ("laine_simulate_change", &change),
                ("laine_analyze", &diff),
            ] {
                let response = mcp.call(tool, arguments.clone());
                let report = success(&response);
                assert_eq!(report["coverage"]["complete"], false, "{tool}");
                assert_eq!(response.to_string().matches(notice).count(), 2, "{tool}");
                if tool != "laine_consumers" {
                    assert_eq!(report["policy"]["reason"], UNCHECKED, "{tool}");
                    assert_eq!(report["policy"]["should_fail"], false, "{tool}");
                    assert_eq!(report["exit_code"], 0, "{tool}");
                    let text = response["result"]["content"][0]["text"].as_str().unwrap();
                    assert!(text.contains(UNCHECKED), "{tool}: {text}");
                    assert!(!text.contains(NO_VIOLATIONS), "{tool}: {text}");
                }
            }
            let response = mcp.call("laine_explain_policy", diff.clone());
            let evaluation = &success(&response)["evaluation"];
            assert_eq!(evaluation["coverage_complete"], false);
            assert_eq!(evaluation["exit_code"], 0);
            assert_eq!(evaluation["reason"], UNCHECKED);
            assert_eq!(response.to_string().matches(notice).count(), 1);
        }
    }
    mcp.finish();

    for format in ["terminal", "markdown", "json"] {
        let output = temp
            .command()
            .current_dir(&api)
            .args(["check", "--no-cache", "--format", format])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(UNCHECKED), "{format}: {text}");
        assert!(!text.contains(NO_VIOLATIONS), "{format}: {text}");
    }
}

const NO_VIOLATIONS: &str = "No policy violations detected";
const UNCHECKED: &str =
    "Breaking change found, but consumers in other repositories were not checked";

#[test]
fn keeps_the_policy_text_when_other_repositories_were_read_or_nothing_broke() {
    let temp = TestDirectory::new();
    let projects = temp.0.join("projects");
    let api = projects.join("api");
    init_repo(&api, &[("openapi.yaml", ORDERS_SPEC)]);
    let mut mcp = start_no_cache(&temp);

    // Only one repository, but no breaking change.
    let response = mcp.call("laine_analyze", json!({"cwd": api}));
    assert_eq!(success(&response)["policy"]["reason"], NO_VIOLATIONS);

    // A breaking change that another repository was read for.
    init_repo(&projects.join("web"), &[("src/client.ts", ORDERS_CALLER)]);
    fs::write(
        api.join("openapi.yaml"),
        ORDERS_SPEC.replace("  /health:", "  /status:"),
    )
    .unwrap();
    let response = mcp.call("laine_analyze", json!({"cwd": projects, "repo": "api"}));
    let report = success(&response);
    assert_eq!(
        report["findings"].as_array().unwrap().len(),
        1,
        "{report:#}"
    );
    assert_eq!(report["policy"]["reason"], NO_VIOLATIONS);
    mcp.finish();
}

#[test]
fn names_the_producers_and_the_argument_that_selects_one() {
    let temp = TestDirectory::new();
    let projects = temp.0.join("projects");
    init_repo(
        &projects.join("orders-api"),
        &[("openapi.yaml", ORDERS_SPEC)],
    );
    init_repo(
        &projects.join("parcel-api"),
        &[("openapi.yaml", PARCEL_OPENAPI)],
    );
    init_repo(&projects.join("web"), &[("src/client.ts", ORDERS_CALLER)]);
    let config = temp.0.join("explicit.toml");
    let service = |name: &str, extra: &str| {
        format!("\n[[services]]\nname = \"{name}\"\npath = \"projects/{name}\"\n{extra}")
    };
    let openapi = "openapi = \"openapi.yaml\"\n";
    fs::write(
        &config,
        format!(
            "version = 1\n{}{}{}",
            service("orders-api", openapi),
            service("parcel-api", openapi),
            service("web", "")
        ),
    )
    .unwrap();
    let mut mcp = start_no_cache(&temp);

    let zero_config = json!({"cwd": projects});
    let explicit = json!({"cwd": temp.0, "config": config});
    let unknown = json!({"cwd": projects, "repo": "missing"});
    let not_a_producer = json!({"cwd": temp.0, "config": config, "repo": "web"});
    for (tool, argument, selection) in [
        ("laine_analyze", "repo", &zero_config),
        ("laine_analyze", "repo", &explicit),
        ("laine_analyze", "repo", &unknown),
        ("laine_analyze", "repo", &not_a_producer),
        ("laine_consumers", "service", &zero_config),
        ("laine_consumers", "service", &explicit),
        ("laine_simulate_change", "service", &zero_config),
        ("laine_simulate_change", "service", &explicit),
    ] {
        let mut arguments = selection.clone();
        if tool != "laine_analyze" {
            arguments["method"] = json!("GET");
            arguments["path"] = json!("/orders");
        }
        if tool == "laine_simulate_change" {
            arguments["change"] = json!("remove-endpoint");
        }
        let response = mcp.call(tool, arguments);
        let result = &response["result"];
        assert_eq!(result["isError"], true, "{response:#}");
        let expected = format!(
            "Several services publish an API (orders-api, parcel-api). Pass one of them in the `{argument}` argument."
        );
        assert_eq!(result["content"][0]["text"], expected, "{tool} {selection}");
        let diagnostic = &result["structuredContent"]["diagnostics"][0];
        assert_eq!(diagnostic["message"], expected);
        assert_eq!(diagnostic["code"], "invalid_workspace_config");
    }
    mcp.finish();
}

#[test]
fn locates_a_broken_config_without_quoting_it() {
    let temp = TestDirectory::new();
    let project = temp.0.join("project");
    let docs = project.join("docs");
    fs::create_dir_all(&docs).unwrap();
    let config = project.join("laine.toml");
    fs::write(&config, "version = 1\nname = private-marker\n").unwrap();
    let mut mcp = start_no_cache(&temp);
    let expected = format!("{}: TOML parse error at line 2, column 8", config.display());
    let endpoint = json!({"cwd": docs, "method": "GET", "path": "/x"});
    let mut change = endpoint.clone();
    change["change"] = json!("remove-endpoint");
    for (tool, arguments) in [
        ("laine_analyze", json!({"cwd": docs})),
        ("laine_consumers", endpoint),
        ("laine_simulate_change", change),
        ("laine_explain_policy", json!({"cwd": docs})),
        ("laine_workspace_discover", json!({"cwd": docs})),
        (
            "laine_analyze",
            json!({"cwd": project, "config": "laine.toml"}),
        ),
    ] {
        let response = mcp.call(tool, arguments);
        let message = if tool == "laine_workspace_discover" {
            &success(&response)["resolved"]["reason"]
        } else {
            &response["result"]["structuredContent"]["diagnostics"][0]["message"]
        };
        let message = message.as_str().unwrap();
        assert!(message.contains(&expected), "{tool}: {message}");
        assert!(!response.to_string().contains("private-marker"), "{tool}");
    }
    mcp.finish();
}

#[test]
fn zero_config_matches_explicit_config_for_a_renamed_spec() {
    let parity = Parity::new();
    let base = git_in(&parity.api(), &["rev-parse", "HEAD"]);
    let head = parity.commit_api("swagger.yaml", &without_list_endpoint());
    parity.assert_parity(
        "swagger.yaml",
        &["--base", &base, "--head", &head],
        json!({"base": base, "head": head}),
        2,
    );
}

#[test]
fn zero_config_matches_explicit_config_for_historical_revisions() {
    let parity = Parity::new();
    let base = git_in(&parity.api(), &["rev-parse", "HEAD"]);
    let head = parity.commit_api("openapi.yaml", &without_list_endpoint());
    git_in(&parity.api(), &["rm", "-q", "openapi.yaml"]);
    git_in(&parity.api(), &["commit", "-qm", "remove spec"]);
    parity.assert_parity(
        "openapi.yaml",
        &["--base", &base, "--head", &head],
        json!({"base": base, "head": head}),
        2,
    );
}

#[test]
fn zero_config_matches_explicit_config_when_consumer_revision_differs() {
    let parity = Parity::new();
    fs::write(parity.api().join("openapi.yaml"), without_list_endpoint()).unwrap();
    // The committed consumer no longer calls the route, but the local one does.
    let web = parity.projects.join("web");
    fs::write(web.join("src/client.ts"), "export const none = 1;\n").unwrap();
    git_in(&web, &["commit", "-qam", "drop call"]);
    fs::write(web.join("src/client.ts"), ORDERS_CALLER).unwrap();
    // A removal with no callers does not block.
    parity.assert_parity("openapi.yaml", &[], json!({}), 0);
    parity.assert_parity(
        "openapi.yaml",
        &["--consumer-revision", "worktree"],
        json!({"consumer_revision": "worktree"}),
        2,
    );
}

#[test]
fn zero_config_matches_explicit_config_for_a_locally_deleted_consumer_file() {
    let parity = Parity::new();
    fs::write(parity.api().join("openapi.yaml"), without_list_endpoint()).unwrap();
    fs::remove_file(parity.projects.join("web/src/client.ts")).unwrap();
    parity.assert_parity("openapi.yaml", &[], json!({}), 2);
}

#[test]
fn explain_policy_accepts_the_historical_revisions_analyze_accepts() {
    let parity = Parity::new();
    let base = git_in(&parity.api(), &["rev-parse", "HEAD"]);
    let head = parity.commit_api("openapi.yaml", &without_list_endpoint());
    git_in(&parity.api(), &["rm", "-q", "openapi.yaml"]);
    git_in(&parity.api(), &["commit", "-qm", "remove spec"]);
    let mut mcp = start_no_cache(&parity.temp);
    let arguments = json!({"cwd": parity.projects, "repo": "api", "base": base, "head": head});
    success(&mcp.call("laine_analyze", arguments.clone()));
    success(&mcp.call("laine_explain_policy", arguments));
    mcp.finish();
}

// Point a directory entry at another location without requiring elevated rights on Windows.
fn link_directory(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(
        Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([link, target])
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn zero_config_never_discovers_a_producer_outside_the_checkout() {
    let temp = TestDirectory::new();
    let repo = temp.0.join("web");
    init_repo(&repo, &[("src/index.ts", "export const web = 1;\n")]);
    let outside = temp.0.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("openapi.yaml"), ORDERS_SPEC).unwrap();
    link_directory(&outside, &repo.join("docs"));

    let mut mcp = start_no_cache(&temp);
    let response = mcp.call("laine_workspace_discover", json!({"cwd": repo}));
    let service = &success(&response)["resolved"]["services"][0];
    assert_eq!(service["is_producer"], false, "{response:#}");
    assert_eq!(service["openapi"], Value::Null);
    mcp.finish();
}

#[test]
fn an_outside_spec_path_answers_the_same_whether_or_not_the_file_exists() {
    let temp = TestDirectory::new();
    let repo = temp.0.join("api");
    init_repo(&repo, &[("docs/openapi.yaml", ORDERS_SPEC)]);
    let outside = temp.0.join("outside");
    fs::create_dir(&outside).unwrap();
    // A tracked directory later replaced by a link that leaves the checkout.
    fs::remove_dir_all(repo.join("docs")).unwrap();
    link_directory(&outside, &repo.join("docs"));

    let mut mcp = start_no_cache(&temp);
    for spec in ["docs/openapi.yaml", "../outside/openapi.yaml"] {
        let config = temp.0.join("laine.toml");
        fs::write(
            &config,
            format!(
                "version = 1\n\n[[services]]\nname = \"api\"\npath = \"api\"\nopenapi = \"{spec}\"\n"
            ),
        )
        .unwrap();
        let worktree = json!({"base": "WORKTREE", "head": "WORKTREE"});
        let endpoint = json!({"method": "GET", "path": "/orders"});
        let calls = [
            ("laine_analyze", json!({})),
            ("laine_analyze", worktree),
            ("laine_consumers", endpoint.clone()),
            (
                "laine_consumers",
                json!({"method": "GET", "path": "/orders", "producer_revision": "WORKTREE"}),
            ),
            (
                "laine_simulate_change",
                json!({"method": "GET", "path": "/orders", "change": "remove-endpoint", "producer_revision": "WORKTREE"}),
            ),
            ("laine_workspace_validate", json!({})),
        ];
        for (name, mut arguments) in calls {
            arguments["config"] = json!(config);
            match name {
                "laine_analyze" => arguments["repo"] = json!("api"),
                "laine_workspace_validate" => {}
                _ => arguments["service"] = json!("api"),
            }
            let file = outside.join("openapi.yaml");
            let _ = fs::remove_file(&file);
            let missing = mcp.call(name, arguments.clone());
            fs::write(&file, ORDERS_SPEC).unwrap();
            let existing = mcp.call(name, arguments.clone());
            assert_eq!(existing, missing, "{spec} {name} {arguments}");
        }
    }
    mcp.finish();
}
