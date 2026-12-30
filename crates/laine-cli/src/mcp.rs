use std::env;
use std::io::{self, BufRead, Write};
use std::path::{self, Path, PathBuf};

use laine_core::config::{PolicyConfig, WorkspaceConfig};
use laine_core::error::{LaineError, Result, toml_position};
use laine_core::git::{STAGED_REV, to_git_posix_path};
use laine_core::model::{AnalysisReport, EndpointId, HttpMethod};
use laine_core::policy::{evaluate_policy, matching_ignore_patterns};
use laine_core::routes::normalize_route_path;
use laine_core::workspace::{
    EphemeralWorkspaceKind, InferenceRevisions, ResolvedTarget, ResolvedWorkspace,
    WorkspaceRegistry, WorkspaceSource, inspect_repo_path, normalize_absolute_path,
    resolve_context_from_cwd, resolve_target_at, resolve_workspace_at, workspace_service_dir,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::engine::{
    CliSimulatedChangeKind, ConsumerRevision, SIMULATION_FIELDS, SimulateRequest,
    SimulationChangeArgs, catalog_workspace_routes, query_endpoint_consumers_resolved,
    resolve_native_calls, run_analysis_resolved, run_simulation_resolved,
};
use crate::report::{
    classify_laine_error, cli_error_report, omit_consumers_snippets, omit_snippets,
    render_consumers_markdown, render_markdown, render_workspace_validation_text,
    workspace_validation_report,
};

const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
// Offered to clients that ask for a version that is not supported.
const LATEST_PROTOCOL_VERSION: &str = PROTOCOL_VERSIONS[0];
// Clients put this in the model's context, so it says when to reach for the tools.
const INSTRUCTIONS: &str = "Laine finds which repositories break when an HTTP API changes. \
The code that calls an API usually lives in other repositories, which reading the current one does \
not show. Before saying whether an API or OpenAPI change is safe, and before removing or changing \
an endpoint or field, call laine_analyze (edits or branches that exist) or laine_simulate_change \
(planned edits). To list who uses an endpoint or field, call laine_consumers. Pass `cwd` with the \
repository or project folder. If coverage is incomplete, say so and do not call the change safe.";
const HTTP_METHODS: [&str; 8] = [
    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE",
];

#[derive(Debug, Default)]
pub struct ServerDefaults {
    pub config: Option<PathBuf>,
    pub workspace: Option<String>,
    pub no_snippets: bool,
    pub no_cache: bool,
}

#[derive(Deserialize)]
struct Selection {
    config: Option<PathBuf>,
    workspace: Option<String>,
    cwd: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase", remote = "ConsumerRevision")]
enum Revision {
    Head,
    Staged,
    Worktree,
}

#[derive(Deserialize)]
struct DiffOptions {
    base: Option<String>,
    head: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    method: HttpMethod,
    path: String,
}

#[derive(Deserialize)]
struct ConsumersArgs {
    #[serde(flatten)]
    selection: Selection,
    method: HttpMethod,
    path: String,
    service: Option<String>,
    field: Option<String>,
    producer_revision: Option<String>,
    #[serde(flatten)]
    options: ReportOptions,
}

#[derive(Deserialize)]
struct SimulateArgs {
    #[serde(flatten)]
    selection: Selection,
    method: HttpMethod,
    path: String,
    service: Option<String>,
    producer_revision: Option<String>,
    #[serde(flatten)]
    change: SimulationChangeArgs,
    #[serde(flatten)]
    options: ReportOptions,
}

#[derive(Deserialize)]
struct AnalyzeArgs {
    #[serde(flatten)]
    selection: Selection,
    #[serde(flatten)]
    diff: DiffOptions,
    repo: Option<String>,
    #[serde(default)]
    staged: bool,
    #[serde(flatten)]
    options: ReportOptions,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ReportOptions {
    #[serde(with = "Revision")]
    consumer_revision: ConsumerRevision,
    no_cache: bool,
    no_snippets: bool,
    include_repo_roots: bool,
}

#[derive(Deserialize)]
struct ExplainArgs {
    #[serde(flatten)]
    selection: Selection,
    #[serde(flatten)]
    diff: DiffOptions,
    repo: Option<String>,
    endpoint: Option<Endpoint>,
    #[serde(default, with = "Revision")]
    consumer_revision: ConsumerRevision,
    #[serde(default)]
    no_cache: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ValidateArgs {
    name: Option<String>,
    config: Option<PathBuf>,
    all: bool,
    strict: bool,
    cwd: Option<PathBuf>,
}

#[derive(Clone, Copy)]
enum Tool {
    Consumers,
    SimulateChange,
    Analyze,
    ExplainPolicy,
    WorkspaceValidate,
    WorkspaceDiscover,
}

impl Tool {
    const ALL: [Self; 6] = [
        Self::Consumers,
        Self::SimulateChange,
        Self::Analyze,
        Self::ExplainPolicy,
        Self::WorkspaceValidate,
        Self::WorkspaceDiscover,
    ];

    // Use the same tool names for discovery and dispatch.
    fn name(self) -> &'static str {
        match self {
            Self::Consumers => "laine_consumers",
            Self::SimulateChange => "laine_simulate_change",
            Self::Analyze => "laine_analyze",
            Self::ExplainPolicy => "laine_explain_policy",
            Self::WorkspaceValidate => "laine_workspace_validate",
            Self::WorkspaceDiscover => "laine_workspace_discover",
        }
    }

    // Describe each tool and the inputs it accepts.
    fn definition(self) -> Value {
        let mut properties = Map::new();
        let string = || json!({"type": "string"});
        let flag = || json!({"type": "boolean", "default": false});
        let method = || json!({"type": "string", "enum": HTTP_METHODS});
        let path = || json!({"type": "string", "minLength": 1});

        let cwd = json!({
            "type": "string",
            "description": "Any Git repository or folder of repositories, with or without laine.toml. Global servers should pass it."
        });
        properties.extend([("config".into(), string()), ("cwd".into(), cwd)]);
        if matches!(self, Self::WorkspaceDiscover) {
            properties.insert("workspace".into(), string());
        }
        if !matches!(self, Self::WorkspaceValidate | Self::WorkspaceDiscover) {
            properties.extend([
                ("workspace".into(), string()),
                (
                    "consumer_revision".into(),
                    json!({
                        "type": "string", "enum": ["head", "staged", "worktree"], "default": "head"
                    }),
                ),
                ("no_cache".into(), flag()),
            ]);
        }
        if matches!(self, Self::Analyze | Self::Consumers | Self::SimulateChange) {
            properties.extend([
                ("no_snippets".into(), flag()),
                ("include_repo_roots".into(), flag()),
            ]);
        }
        if matches!(self, Self::Analyze | Self::ExplainPolicy) {
            properties.extend([
                ("repo".into(), string()),
                ("base".into(), json!({"type": "string", "default": "HEAD"})),
                (
                    "head".into(),
                    json!({"type": "string", "default": "WORKTREE"}),
                ),
            ]);
        }

        let (description, required): (&str, &[&str]) = match self {
            Self::Consumers => {
                properties.extend([
                    ("method".into(), method()),
                    ("path".into(), path()),
                    ("service".into(), string()),
                    ("field".into(), string()),
                    (
                        "producer_revision".into(),
                        json!({"type": "string", "default": "HEAD"}),
                    ),
                ]);
                (
                    "Find direct and indirect consumers of an HTTP endpoint or response field.",
                    &["method", "path"],
                )
            }
            Self::SimulateChange => {
                let nonblank = || json!({"type": "string", "minLength": 1, "pattern": "\\S"});
                properties.extend([
                    ("method".into(), method()),
                    ("path".into(), nonblank()),
                    ("service".into(), string()),
                    (
                        "producer_revision".into(),
                        json!({"type": "string", "default": "HEAD"}),
                    ),
                    (
                        "change".into(),
                        json!({"type": "string", "enum": CliSimulatedChangeKind::ALL}),
                    ),
                ]);
                for key in SIMULATION_FIELDS {
                    properties.insert(key.into(), nonblank());
                }
                properties.insert(
                    "location".into(),
                    json!({"type": "string", "enum": ["query", "header"]}),
                );
                properties.insert(
                    "status_code".into(),
                    json!({
                        "type": "string", "minLength": 1, "pattern": "\\S",
                        "description": "Response status code. Defaults to 200 for response field changes."
                    }),
                );
                (
                    "Predict the consumer impact and policy result of a hypothetical contract change. Use it before editing, to check whether removing or changing an endpoint, field or parameter is safe: callers usually live in other repositories.",
                    &["method", "path", "change"],
                )
            }
            Self::Analyze => {
                properties.insert("staged".into(), flag());
                (
                    "Analyze breaking API changes between two Git revisions and evaluate workspace policy. Use it before judging whether edits or a branch that touch an HTTP API or OpenAPI document are safe: callers usually live in other repositories.",
                    &[],
                )
            }
            Self::ExplainPolicy => {
                properties.insert(
                    "endpoint".into(),
                    json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["method", "path"],
                        "properties": {"method": method(), "path": path()}
                    }),
                );
                (
                    "Inspect workspace policy, test ignore patterns for an endpoint, or explain the policy decision for a revision diff.",
                    &[],
                )
            }
            Self::WorkspaceValidate => {
                properties.extend([
                    ("name".into(), string()),
                    ("all".into(), json!({
                        "type": "boolean", "default": false,
                        "description": "Validate all registered workspaces. Cannot be combined with name or config."
                    })),
                    ("strict".into(), flag()),
                ]);
                (
                    "Validate Laine workspace configuration, Git checkouts, and producer sources.",
                    &[],
                )
            }
            Self::WorkspaceDiscover => (
                "Show which workspace and services Laine resolves for a directory and list registered workspaces. Call it first from a global server.",
                &[],
            ),
        };

        let mut definition = json!({
            "name": self.name(),
            "description": description,
            "inputSchema": {
                "type": "object", "properties": properties, "required": required,
                "additionalProperties": false
            },
            "annotations": {
                "readOnlyHint": true, "destructiveHint": false,
                "idempotentHint": true, "openWorldHint": false
            }
        });
        if matches!(self, Self::SimulateChange) {
            definition["inputSchema"]["oneOf"] =
                json!(CliSimulatedChangeKind::ALL.map(simulation_variant));
        }
        definition
    }

    // Validate optional fields before Serde applies defaults, then run the typed handler.
    fn call(self, arguments: Value, defaults: &ServerDefaults) -> Option<Value> {
        let definition = self.definition();
        let properties = definition["inputSchema"]["properties"].as_object()?;
        if arguments
            .as_object()?
            .iter()
            .any(|(key, value)| value.is_null() || !properties.contains_key(key))
        {
            return None;
        }
        // Kept to explain a failure after the arguments are consumed.
        let selection: Selection = parse_args(arguments.clone())?;
        let result = match self {
            Self::Consumers => {
                let args: ConsumersArgs = parse_args(arguments)?;
                if args.path.is_empty() {
                    return None;
                }
                consumers(args, defaults)
            }
            Self::SimulateChange => {
                let args: SimulateArgs = parse_args(arguments)?;
                let change = args.change.validate(&args.path).ok()?;
                let (config_path, workspace) = args.selection.target(defaults);
                simulate_change(
                    &SimulateRequest {
                        config_path,
                        workspace: workspace.map(str::to_owned),
                        service: args.service,
                        method: args.method,
                        path: args.path,
                        change,
                        producer_revision: args.producer_revision.unwrap_or_else(|| "HEAD".into()),
                    },
                    &args.selection,
                    args.options,
                    defaults,
                )
            }
            Self::Analyze => analyze(parse_args(arguments)?, defaults),
            Self::ExplainPolicy => {
                let args: ExplainArgs = parse_args(arguments)?;
                if args
                    .endpoint
                    .as_ref()
                    .is_some_and(|endpoint| endpoint.path.is_empty())
                {
                    return None;
                }
                explain_policy(args, defaults)
            }
            Self::WorkspaceValidate => {
                let args: ValidateArgs = parse_args(arguments)?;
                if args.all && (args.name.is_some() || args.config.is_some()) {
                    return None;
                }
                Ok(validate_workspace(args, defaults))
            }
            Self::WorkspaceDiscover => Ok(discover(&parse_args(arguments)?, defaults)),
        };
        Some(result.unwrap_or_else(|error| {
            let command = match self {
                Self::Consumers => "Consumers",
                Self::SimulateChange => "Simulate",
                _ => "Analysis",
            };
            let (code, remediation, message) =
                describe_error(command, &error, &selection, defaults);
            tool_result(
                message.clone(),
                json!(cli_error_report(1, code, remediation, &message)),
                true,
            )
        }))
    }
}

// Classify like the CLI, and add what an MCP client needs to act: it has no CLI flags to pass and
// cannot see where a broken configuration is.
fn describe_error(
    command: &str,
    error: &LaineError,
    selection: &Selection,
    defaults: &ServerDefaults,
) -> (&'static str, &'static str, String) {
    let (code, remediation, message) = classify_laine_error(command, error);
    let message = match error {
        LaineError::ProducerSelection { producers, .. } => {
            let argument = match command {
                "Consumers" | "Simulate" => "service",
                _ => "repo",
            };
            format!(
                "Several services publish an API ({}). Pass one of them in the `{argument}` argument.",
                producers.join(", ")
            )
        }
        LaineError::ConfigParse(_) => match selection.broken_config(defaults) {
            Some(location) => format!("{message} {location}"),
            None => message.to_owned(),
        },
        _ => message.to_owned(),
    };
    (code, remediation, message)
}

// Advertise the required and forbidden fields for each hypothetical change.
fn simulation_variant(change: CliSimulatedChangeKind) -> Value {
    let (required, optional) = change.fields();
    let mut properties = Map::from_iter([("change".into(), json!({"const": change}))]);
    for key in SIMULATION_FIELDS {
        if !required.contains(&key) && !optional.contains(&key) {
            properties.insert(key.into(), Value::Bool(false));
        }
    }
    json!({"required": required, "properties": properties})
}

// Discard parser diagnostics that may contain user input.
fn parse_args<T: DeserializeOwned>(arguments: Value) -> Option<T> {
    serde_json::from_value(arguments).ok()
}

/// Serve one JSON-RPC message per line, flushing responses before reading the next request.
pub fn serve(
    mut input: impl BufRead,
    mut output: impl Write,
    defaults: &ServerDefaults,
) -> io::Result<()> {
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? != 0 {
        let frame = line.strip_suffix(b"\n").unwrap_or(&line);
        let frame = frame.strip_suffix(b"\r").unwrap_or(frame);
        // A blank line is not a message.
        if !frame.iter().all(u8::is_ascii_whitespace)
            && let Some(response) = respond(frame, defaults)
        {
            writeln!(output, "{response}")?;
            output.flush()?;
        }
        line.clear();
    }
    Ok(())
}

// Validate the envelope before dispatching requests and silently discard notifications.
fn respond(frame: &[u8], defaults: &ServerDefaults) -> Option<Value> {
    let Ok(request) = serde_json::from_slice::<Value>(frame) else {
        return Some(rpc_error(&Value::Null, -32700, "Parse error"));
    };
    let id = request.get("id");
    let method = request.get("method").and_then(Value::as_str);
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || method.is_none()
        || id.is_some_and(|id| !(id.is_string() || id.is_number() || id.is_null()))
    {
        return Some(rpc_error(&Value::Null, -32600, "Invalid Request"));
    }
    let id = id?;
    let params = request.get("params");
    let result = match method? {
        "initialize" => params.and_then(initialize),
        "ping" => params.is_none_or(Value::is_object).then(|| json!({})),
        "tools/list" => params
            .is_none_or(Value::is_object)
            .then(|| json!({"tools": Tool::ALL.map(Tool::definition)})),
        "tools/call" => params.and_then(|params| call_tool(params, defaults)),
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };

    Some(match result {
        Some(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        None => rpc_error(id, -32602, "Invalid params"),
    })
}

// Negotiate the requested version or offer the latest one.
fn initialize(params: &Value) -> Option<Value> {
    let requested = params.get("protocolVersion")?.as_str()?;
    let version = if PROTOCOL_VERSIONS.contains(&requested) {
        requested
    } else {
        LATEST_PROTOCOL_VERSION
    };
    Some(json!({
        "protocolVersion": version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": "laine", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS
    }))
}

// Look up a published tool and allow omitted arguments for tools with optional inputs.
fn call_tool(params: &Value, defaults: &ServerDefaults) -> Option<Value> {
    let name = params.get("name")?.as_str()?;
    let tool = Tool::ALL.into_iter().find(|tool| tool.name() == name)?;
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    tool.call(arguments, defaults)
}

// Wrap a machine-readable report and its text representation in an MCP tool result.
fn tool_result(text: impl Into<String>, report: Value, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": text.into()}],
        "structuredContent": report,
        "isError": is_error
    })
}

// Preserve the request identifier in JSON-RPC errors when one is known.
fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

impl Selection {
    // Resolve per-call paths using the supplied cwd while keeping startup paths server-relative.
    fn target<'a>(&'a self, defaults: &'a ServerDefaults) -> (Option<PathBuf>, Option<&'a str>) {
        if self.config.is_some() || self.workspace.is_some() {
            (
                self.config.as_ref().map(|path| match &self.cwd {
                    Some(cwd) => cwd.join(path),
                    None => path.clone(),
                }),
                self.workspace.as_deref(),
            )
        } else {
            (defaults.config.clone(), defaults.workspace.as_deref())
        }
    }

    // Resolve a workspace and its producer exactly like the CLI, including zero-config modes.
    fn producer(
        &self,
        defaults: &ServerDefaults,
        repo: Option<&str>,
        revisions: &InferenceRevisions,
    ) -> Result<ResolvedTarget> {
        let (config, workspace) = self.target(defaults);
        resolve_target_at(
            &self.cwd()?,
            config.as_deref(),
            workspace,
            repo,
            &WorkspaceRegistry::default_path()?,
            revisions,
            catalog_workspace_routes,
            resolve_native_calls,
        )
    }

    // Name the configuration that failed to parse and the position, never its text. The path is
    // written as the client gave it where possible.
    fn broken_config(&self, defaults: &ServerDefaults) -> Option<String> {
        let path = match self.target(defaults) {
            (Some(config), _) => config,
            (None, Some(name)) => {
                WorkspaceRegistry::load_from_path(&WorkspaceRegistry::default_path().ok()?)
                    .ok()?
                    .workspaces
                    .remove(name)?
            }
            (None, None) => {
                let nearest = |cwd: &Path| {
                    cwd.ancestors()
                        .map(|dir| dir.join("laine.toml"))
                        .find(|path| path.symlink_metadata().is_ok())
                };
                let found = nearest(&self.cwd().ok()?)?;
                let given = self.cwd.as_deref().unwrap_or_else(|| Path::new("."));
                path::absolute(given)
                    .ok()
                    .and_then(|cwd| nearest(&cwd))
                    .filter(|given| {
                        normalize_absolute_path(given) == normalize_absolute_path(&found)
                    })
                    .unwrap_or(found)
            }
        };
        match WorkspaceConfig::load_from_path(&path) {
            Err(LaineError::ConfigParse(error)) => {
                Some(format!("{}: {}", path.display(), toml_position(&error)))
            }
            _ => None,
        }
    }

    // Select the directory to use for workspace discovery, absolute so ancestors are complete.
    fn cwd(&self) -> Result<PathBuf> {
        let cwd = self.cwd.clone().map_or_else(
            || {
                env::current_dir().map_err(|source| LaineError::Io {
                    path: ".".into(),
                    source,
                })
            },
            Ok,
        )?;
        Ok(normalize_absolute_path(&cwd))
    }

    // Resolve config-only policy queries even if cwd is outside a producer checkout.
    fn policy_workspace(&self, defaults: &ServerDefaults) -> Result<ResolvedPolicy> {
        let (config, workspace) = self.target(defaults);
        if let Some(path) = config {
            return ResolvedPolicy::load(&path);
        }
        let registry = WorkspaceRegistry::default_path()?;
        if let Some(name) = workspace {
            let path = WorkspaceRegistry::load_from_path(&registry)?
                .workspaces
                .remove(name)
                .ok_or_else(|| {
                    LaineError::ConfigInvalid("The selected workspace is not registered.".into())
                })?;
            return ResolvedPolicy::load(&path);
        }

        let cwd = self.cwd()?;
        let local = cwd.join("laine.toml");
        if local.is_file() {
            return ResolvedPolicy::load(&local);
        }
        match resolve_context_from_cwd(&cwd, None, None, None, &registry) {
            Ok(context) => ResolvedPolicy::load(&context.config_path),
            Err(LaineError::ConfigInvalid(_) | LaineError::ProducerSelection { .. }) => {
                let ancestor = cwd
                    .ancestors()
                    .skip(1)
                    .map(|dir| dir.join("laine.toml"))
                    .find(|path| path.is_file());
                match ancestor {
                    Some(path) => ResolvedPolicy::load(&path),
                    None => resolve_workspace_at(
                        &cwd,
                        None,
                        None,
                        &registry,
                        &InferenceRevisions::default(),
                        catalog_workspace_routes,
                        resolve_native_calls,
                    )
                    .map(ResolvedPolicy::from),
                }
            }
            Err(error) => Err(error),
        }
    }
}

// The policy in effect and where it came from.
struct ResolvedPolicy {
    label: String,
    policy: PolicyConfig,
    ephemeral: bool,
}

impl ResolvedPolicy {
    fn load(path: &Path) -> Result<Self> {
        Ok(Self {
            label: path.display().to_string(),
            policy: WorkspaceConfig::load_from_path(path)?.policy,
            ephemeral: false,
        })
    }
}

impl From<ResolvedWorkspace> for ResolvedPolicy {
    fn from(workspace: ResolvedWorkspace) -> Self {
        Self {
            label: workspace.source.display_label(),
            ephemeral: workspace.source.is_ephemeral(),
            policy: workspace.config.policy,
        }
    }
}

impl DiffOptions {
    // Apply the same revision defaults as the CLI.
    fn revisions(&self, staged: bool) -> (&str, &str) {
        let base = self.base.as_deref().unwrap_or("HEAD");
        let head = if staged {
            STAGED_REV
        } else {
            self.head.as_deref().unwrap_or("WORKTREE")
        };
        (base, head)
    }

    // What zero-config inference reads for the same comparison.
    fn inference(&self, staged: bool, consumer: ConsumerRevision) -> InferenceRevisions {
        let (base, head) = self.revisions(staged);
        InferenceRevisions::diff(base, head, consumer.git_revision())
    }
}

// Carry ambiguity warnings beside the report, which keeps the IR v1 document unchanged.
fn with_warnings(mut result: Value, warnings: &[String]) -> Value {
    if let Some(content) = result["content"].as_array_mut() {
        content.extend(
            warnings
                .iter()
                .map(|warning| json!({"type": "text", "text": format!("Warning: {warning}")})),
        );
    }
    result
}

// Query the selected producer snapshot and apply session privacy and cache settings.
fn consumers(args: ConsumersArgs, defaults: &ServerDefaults) -> Result<Value> {
    let producer_revision = args.producer_revision.as_deref().unwrap_or("HEAD");
    let target = args.selection.producer(
        defaults,
        args.service.as_deref(),
        &InferenceRevisions::snapshot(
            producer_revision,
            args.options.consumer_revision.git_revision(),
        ),
    )?;
    let mut report = query_endpoint_consumers_resolved(
        &target.workspace,
        &target.repo_name,
        args.method,
        &args.path,
        args.field.as_deref(),
        producer_revision,
        defaults.no_cache || args.options.no_cache,
        args.options.include_repo_roots,
        args.options.consumer_revision,
    )?;
    if defaults.no_snippets || args.options.no_snippets {
        omit_consumers_snippets(&mut report);
    }
    Ok(with_warnings(
        tool_result(render_consumers_markdown(&report), json!(report), false),
        &target.workspace.client_warnings(Some(&target.repo_name)),
    ))
}

// Evaluate a hypothetical change and return the report even if policy blocks it.
fn simulate_change(
    request: &SimulateRequest,
    selection: &Selection,
    options: ReportOptions,
    defaults: &ServerDefaults,
) -> Result<Value> {
    let target = selection.producer(
        defaults,
        request.service.as_deref(),
        &InferenceRevisions::snapshot(
            &request.producer_revision,
            options.consumer_revision.git_revision(),
        ),
    )?;
    let mut report = run_simulation_resolved(
        &target,
        request,
        defaults.no_cache || options.no_cache,
        options.include_repo_roots,
        options.consumer_revision,
    )?;
    if defaults.no_snippets || options.no_snippets {
        omit_snippets(&mut report);
    }
    Ok(with_warnings(
        tool_result(render_markdown(&report), json!(report), false),
        &target.workspace.client_warnings(Some(&target.repo_name)),
    ))
}

// Treat a policy block as a completed analysis and return the canonical report.
fn analyze(args: AnalyzeArgs, defaults: &ServerDefaults) -> Result<Value> {
    let (base, head) = args.diff.revisions(args.staged);
    let target = args.selection.producer(
        defaults,
        args.repo.as_deref(),
        &args
            .diff
            .inference(args.staged, args.options.consumer_revision),
    )?;
    let mut report = run_analysis_resolved(
        &target.workspace,
        &target.repo_name,
        base,
        head,
        defaults.no_cache || args.options.no_cache,
        args.options.include_repo_roots,
        args.options.consumer_revision,
    )?;
    if defaults.no_snippets || args.options.no_snippets {
        omit_snippets(&mut report);
    }
    Ok(with_warnings(
        tool_result(render_markdown(&report), json!(report), false),
        &target.workspace.client_warnings(Some(&target.repo_name)),
    ))
}

// Read effective policy and optionally explain an endpoint match and an analyzed diff.
fn explain_policy(args: ExplainArgs, defaults: &ServerDefaults) -> Result<Value> {
    let target = args
        .repo
        .as_deref()
        .map(|repo| {
            let revisions = args.diff.inference(false, args.consumer_revision);
            args.selection.producer(defaults, Some(repo), &revisions)
        })
        .transpose()?;
    let ResolvedPolicy {
        label,
        policy,
        ephemeral,
    } = match &target {
        Some(target) => ResolvedPolicy::from(target.workspace.clone()),
        None => args.selection.policy_workspace(defaults)?,
    };
    let mut explanation = json!({
        "schema_version": 1,
        "config_path": label,
        "policy": policy,
    });
    if ephemeral {
        explanation["ephemeral"] = json!(true);
    }

    if let Some(endpoint) = args.endpoint {
        let endpoint = EndpointId {
            // Ignore patterns are scoped by HTTP method and path.
            service: String::new(),
            method: endpoint.method,
            normalized_path: normalize_route_path(&[], &endpoint.path),
        };
        let patterns = matching_ignore_patterns(&endpoint, &policy);
        explanation["endpoint_check"] = json!({
            "method": endpoint.method,
            "normalized_path": endpoint.normalized_path,
            "ignored": !patterns.is_empty(),
            "matched_patterns": patterns,
        });
    }

    let mut warnings = Vec::new();
    if let Some(target) = target {
        let (base, head) = args.diff.revisions(false);
        let mut report = run_analysis_resolved(
            &target.workspace,
            &target.repo_name,
            base,
            head,
            defaults.no_cache || args.no_cache,
            false,
            args.consumer_revision,
        )?;
        if defaults.no_snippets {
            omit_snippets(&mut report);
        }
        explanation["evaluation"] = policy_evaluation(&report, &policy);
        warnings = target.workspace.client_warnings(Some(&target.repo_name));
        // The explanation carries no diagnostics.
        warnings.extend(target.workspace.inference_notice().map(str::to_owned));
    }
    let text = serde_json::to_string_pretty(&explanation).expect("Policy explanation is JSON");
    Ok(with_warnings(
        tool_result(text, explanation, false),
        &warnings,
    ))
}

// Explain the disposition of findings retained by the engine's ignore filter.
fn policy_evaluation(report: &AnalysisReport, policy: &PolicyConfig) -> Value {
    // The analysis already decided, knowing what it could not read.
    let evaluation = report
        .policy
        .clone()
        .unwrap_or_else(|| evaluate_policy(report, policy));
    let threshold = json!(policy.fail_on);
    let decisions: Vec<_> = report.findings.iter().map(|finding| {
        let endpoint = finding.change.endpoint();
        let blocking = finding.severity >= policy.fail_on;
        let status = if blocking { "blocking" } else { "non_blocking" };
        let comparison = if blocking { ">=" } else { "<" };
        let severity = json!(finding.severity);
        json!({
            "id": finding.id,
            "endpoint": format!("{} {}", endpoint.method.as_str(), endpoint.normalized_path),
            "severity": severity,
            "status": status,
            "reason": format!("severity {} {comparison} fail_on {}", severity.as_str().unwrap_or_default(), threshold.as_str().unwrap_or_default()),
        })
    }).collect();

    json!({
        "should_fail": evaluation.should_fail,
        "exit_code": evaluation.exit_code,
        "blocking_findings": evaluation.blocking_findings,
        "non_blocking_findings": decisions.len() - evaluation.blocking_findings,
        "blocking_unresolved_calls": evaluation.blocking_unresolved_calls,
        "unresolved_calls": report.unresolved_calls,
        "coverage_complete": report.coverage.as_ref().map(|coverage| coverage.complete),
        "reason": evaluation.reason,
        "finding_decisions": decisions,
    })
}

// Validate the requested target, allowing explicit calls to override session defaults.
fn validate_workspace(args: ValidateArgs, defaults: &ServerDefaults) -> Value {
    let selection = Selection {
        config: args.config,
        workspace: args.name,
        cwd: args.cwd,
    };
    let (config, name) = if args.all {
        (None, None)
    } else {
        selection.target(defaults)
    };
    let report = workspace_validation_report(
        config.as_deref(),
        name,
        args.all,
        selection.cwd().ok().as_deref(),
        WorkspaceRegistry::default_path().ok().as_deref(),
        args.strict,
    );
    tool_result(
        render_workspace_validation_text(&report, true),
        json!(report),
        false,
    )
}

// Report what resolves for a directory. An unresolved workspace is an answer, not a failure.
fn discover(selection: &Selection, defaults: &ServerDefaults) -> Value {
    let registry_path = WorkspaceRegistry::default_path().ok();
    let registry = registry_path
        .as_deref()
        .map(WorkspaceRegistry::load_from_path)
        .transpose();
    let registry_unreadable = registry.is_err();
    let registered: Vec<_> = registry
        .ok()
        .flatten()
        .map(|registry| registry.workspaces)
        .unwrap_or_default()
        .into_iter()
        .map(|(name, path)| {
            json!({"name": name, "config_path": path.display().to_string(), "exists": path.is_file()})
        })
        .collect();

    let (config, workspace) = selection.target(defaults);
    let resolution = selection.cwd().and_then(|cwd| {
        resolve_workspace_at(
            &cwd,
            config.as_deref(),
            workspace,
            // An empty registry path reads as "no registered workspaces".
            registry_path.as_deref().unwrap_or_else(|| Path::new("")),
            &InferenceRevisions::default(),
            catalog_workspace_routes,
            resolve_native_calls,
        )
    });
    let resolved = match resolution {
        Ok(workspace) => describe_workspace(&workspace),
        Err(error) => {
            let (code, _, message) = describe_error("Analysis", &error, selection, defaults);
            // `ConfigInvalid` is Laine's own diagnostic; other errors may quote file contents.
            let reason = match &error {
                LaineError::ConfigInvalid(detail) => detail.as_str(),
                _ => &message,
            };
            json!({
                "mode": "none",
                "code": code,
                "reason": reason,
                "hint": "Pass `cwd` pointing to a repository or project folder, or select a registered `workspace`."
            })
        }
    };

    let mut report = json!({
        "schema_version": 1,
        "registered_workspaces": registered,
        "resolved": resolved,
    });
    if registry_unreadable {
        report["registry_error"] = json!("The workspace registry could not be read.");
    }
    let text = serde_json::to_string_pretty(&report).expect("Discovery report is JSON");
    tool_result(text, report, false)
}

// List services without base URLs or environment values, which may carry private hosts.
fn describe_workspace(workspace: &ResolvedWorkspace) -> Value {
    let (mode, config_path) = match &workspace.source {
        WorkspaceSource::File {
            config_path,
            workspace_name,
        } => (
            if workspace_name.is_some() {
                "registered"
            } else {
                "file"
            },
            Some(config_path.display().to_string()),
        ),
        WorkspaceSource::Ephemeral { kind, .. } => (
            match kind {
                EphemeralWorkspaceKind::SingleRepo => "ephemeral_single_repo",
                EphemeralWorkspaceKind::MultiRepo => "ephemeral_multi_repo",
            },
            None,
        ),
    };
    let services: Vec<_> = workspace
        .config
        .services
        .iter()
        .map(|service| {
            let directory = workspace_service_dir(&workspace.config_dir, service);
            json!({
                "name": service.name,
                "is_producer": service.openapi.is_some() || service.routes.is_some(),
                "openapi": service.openapi.as_deref().map(to_git_posix_path),
                "framework": service.routes.as_ref().map(|routes| routes.framework),
                "detected_kind": directory
                    .is_dir()
                    .then(|| inspect_repo_path(&directory).detected_kind),
            })
        })
        .collect();

    let mut resolved = json!({
        "mode": mode,
        "root": workspace.config_dir.display().to_string(),
        "services": services,
        "detected_clients_count": workspace.config.clients.len(),
    });
    if let Some(path) = config_path {
        resolved["config_path"] = json!(path);
    }
    if let Some(name) = workspace.source.workspace_name() {
        resolved["workspace_name"] = json!(name);
    }
    let warnings = workspace.client_warnings(None);
    if !warnings.is_empty() {
        resolved["warnings"] = json!(warnings);
    }
    resolved
}
